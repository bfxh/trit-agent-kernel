//! 跨进程存储锁：目录原子抢占 + 持有者记录 + 陈旧锁恢复。
//!
//! 抢占靠 `create_dir` 的原子性；拿到锁后把 pid / 主机名 / 获取时间写进锁目录的
//! `owner.json`。进程被 kill、掉电或崩溃时 `Drop` 不会执行，锁会残留——所以
//! [`super::FileCheckpointStore::break_stale_lock`] 会用**平台自带命令**探测持有进程
//! 是否还活着，只清理确定已死的锁；探测失败一律当作活着（宁可超时，不误杀活锁）。
//!
//! 局限（如实记录）：
//! - pid 可能被系统复用，极端情况下会把死进程的 pid 认成活进程（保守方向，不会误杀）；
//! - 探测依赖 `ps`（unix）/ `tasklist`（Windows），命令缺失时不恢复，只能人工删锁目录；
//! - 跨主机共享目录上 pid 无意义，`host` 不同即视为占有，从不自动清理。

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use super::CheckpointError;

/// 锁目录里的持有者记录文件名。
pub(crate) const OWNER_FILE: &str = "owner.json";

/// 没有 `owner.json` 的锁目录至少这么旧才视为陈旧。
///
/// 覆盖 `create_dir` 成功、`owner.json` 还没落盘就被 kill 的窗口；短于此窗口的
/// 无主锁一律不碰，避免把刚开始初始化的新锁当成残留。
pub(crate) const OWNERLESS_STALE_AFTER: Duration = Duration::from_secs(30);

/// 锁目录内的持有者信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LockOwner {
    /// 持有进程 id。
    pub pid: u32,
    /// 持有主机名（拿不到时为空串）。
    pub host: String,
    /// 获取锁的时间（Unix 毫秒），仅供诊断。
    pub acquired_unix_ms: u64,
}

/// 跨进程存储锁；`Drop` 时删除锁目录。
#[derive(Debug)]
pub struct CheckpointLock {
    pub(super) path: PathBuf,
    pub(super) owner: LockOwner,
}

impl CheckpointLock {
    /// 锁目录路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 持有者 pid。
    pub fn owner_pid(&self) -> u32 {
        self.owner.pid
    }

    /// 持有主机名（空串表示取不到）。
    pub fn owner_host(&self) -> &str {
        &self.owner.host
    }
}

impl Drop for CheckpointLock {
    fn drop(&mut self) {
        // 只删仍是自己的那把：陈旧回收/人工删锁之后，同路径可能已是别人的锁目录。
        if read_owner(&self.path).as_ref() == Some(&self.owner) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// 尝试用 `path` 作为锁目录抢占；已被占用时返回 `None`。
///
/// 这是按任意路径加锁的入口，`FileCheckpointStore` 与 trace store 共用同一套
/// 目录抢占 / owner 记录 / 陈旧恢复语义。
pub fn try_lock_dir(path: &Path) -> Result<Option<CheckpointLock>, CheckpointError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| io_error_at("准备锁目录的父目录", error))?;
    }
    match fs::create_dir(path) {
        Ok(()) => {
            let owner = local_owner();
            match write_owner(path, &owner) {
                Ok(()) => {}
                Err(error) => {
                    // 目录是我们刚建的，但陈旧回收与抢锁是并发的：回收方可能已经把目录
                    // 改名让出，也可能正占着目录句柄在删子项——后一种实测 `exists()`
                    // 仍读成 `true`、目录里没有 `owner.json`、连新建探测文件都被拒
                    // （ACCESS_DENIED），而父目录一切正常（见 BUILD-ISSUES.md §6.1）。
                    let unclaimed = dir_is_unclaimed_and_parent_ok(path);
                    let _ = fs::remove_dir_all(path);
                    if owner_write_is_contended(&error) || unclaimed {
                        return Ok(None);
                    }
                    return Err(io_error_at("写持有者记录", error));
                }
            }
            if read_owner(path).as_ref() != Some(&owner) {
                return Ok(None);
            }
            Ok(Some(CheckpointLock {
                path: path.to_path_buf(),
                owner,
            }))
        }
        Err(error) if treats_as_occupied(&error, path) => Ok(None),
        Err(error) => Err(io_error_at("创建锁目录", error)),
    }
}

/// `write_owner` 失败时，哪些错误本来就只是"锁被并发回收"而不是故障。
///
/// `AlreadyExists`：目录被回收后立刻被别人重建，写下去会覆盖新持有者的记录；
/// `NotFound`：目录已被回收。两种都退让（`Ok(None)`），让调用方按超时重试。
pub(crate) fn owner_write_is_contended(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::NotFound
    )
}

/// 锁目录是不是「父目录健康，且目录没人认领」——也就是写不进去只能怪并发。
///
/// `create_dir` 刚成功过，所以目录本身不是权限问题；`write_owner` 失败只剩两种
/// 可能：目录已被回收让出（`!exists`），或目录正被并发的回收/重建占着句柄
/// （目录里没有 `owner.json`）。两种都要先确认父目录健康——父目录也建不动新目录
/// 时「目录不存在」只是因为路径根本不通，必须按故障上抛。
pub(crate) fn dir_is_unclaimed_and_parent_ok(dir: &Path) -> bool {
    parent_accepts_new_dir(dir) && (!dir.exists() || read_owner(dir).is_none())
}

/// `create_dir` 失败时，哪些情况其实只是"锁已被占"而不是故障。
///
/// Windows 上锁目录正被别的句柄打开（并发的 `remove_dir_all` / 陈旧探测）时，
/// `create_dir` 报的是 `ACCESS_DENIED` 而不是 `ALREADY_EXISTS`；把它当故障会让
/// 一次竞争立刻失败，绕过 [`lock_dir`] 的超时重试。
///
/// 判据分两档：`path` 确实存在 ⇒ 被占；`path` 读不到时**不能**直接判故障——回收
/// 窗口里目录进入 delete-pending，`Path::exists()` 已经是 `false`，而 `create_dir`
/// 仍报 `ACCESS_DENIED`（12 秒压力实测 13 例 error 5 里占 10 例，见
/// BUILD-ISSUES.md §6.1）。这时用「父目录还建不建得动新目录」区分：父目录探得通
/// ⇒ 是 `path` 上的瞬时竞争，按被占重试；探不通 ⇒ 父目录真没权限，仍按故障上抛。
pub(crate) fn treats_as_occupied(error: &std::io::Error, path: &Path) -> bool {
    match error.kind() {
        std::io::ErrorKind::AlreadyExists => true,
        std::io::ErrorKind::PermissionDenied => path.exists() || parent_accepts_new_dir(path),
        _ => false,
    }
}

/// 父目录里还能不能新建一个唯一名字的目录（探完立刻删掉）。
///
/// 只在 `create_dir` 报 `ACCESS_DENIED` 且 `path` 读不到时调用，用来区分
/// 「`path` 上的瞬时竞争」与「父目录真的没权限」。探针名字带 pid 与纳秒，不会与
/// 任何锁目录撞名；建完即删，不给 TMP 残留门留账。
fn parent_accepts_new_dir(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let probe = parent.join(format!(".lock-probe-{}-{nanos}", std::process::id()));
    match fs::create_dir(&probe) {
        Ok(()) => {
            let _ = fs::remove_dir(&probe);
            true
        }
        Err(_) => false,
    }
}

/// 带超时抢占 `path`；等待期间每秒探测一次陈旧锁。
///
/// 抢锁期间的错误按"先记下、继续等"处理：超时后把**最后一条错误**原样上抛，
/// 明确被占（`Ok(None)`）才返回 `LockBusy`。否则一次瞬时故障会立刻失败、
/// 超时语义形同虚设；同时也保证真坏了的路径不会被伪装成"锁被占"。
/// 代价是永久性故障要等满 `timeout`（调用方当前都传 ≤ 5 秒）才暴露。
pub fn lock_dir(path: &Path, timeout: Duration) -> Result<CheckpointLock, CheckpointError> {
    let start = Instant::now();
    let mut probed: Option<Instant> = None;
    // 每轮开头都会覆盖，所以不初始化；超时后上抛最后一条错误。
    let mut last_error: Option<CheckpointError>;
    loop {
        match try_lock_dir(path) {
            Ok(Some(lock)) => return Ok(lock),
            Ok(None) => last_error = None,
            Err(error) => last_error = Some(error),
        }
        if probed.is_none_or(|last| last.elapsed() >= Duration::from_secs(1)) {
            probed = Some(Instant::now());
            match break_stale_dir(path) {
                // 清掉陈旧锁后立刻重试；下一轮的 `try_lock_dir` 会覆盖 `last_error`。
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => last_error = Some(error),
            }
        }
        if start.elapsed() >= timeout {
            return Err(last_error.unwrap_or(CheckpointError::LockBusy));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 清理确定已死的持有者留下的锁目录；返回是否清掉了。
pub fn break_stale_dir(path: &Path) -> Result<bool, CheckpointError> {
    if !path.is_dir() {
        return Ok(false);
    }
    let owner = read_owner(path);
    let stale = match &owner {
        Some(owner) => {
            owner.host == local_owner().host && matches!(process_alive(owner.pid), Some(false))
        }
        None => dir_age(path).is_some_and(|age| age >= OWNERLESS_STALE_AFTER),
    };
    if !stale {
        return Ok(false);
    }
    let quarantine = path.with_file_name(format!(
        "{}.reap-{}-{}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("lock"),
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0)
    ));
    if fs::rename(path, &quarantine).is_err() {
        return Ok(false);
    }
    if read_owner(&quarantine) != owner {
        if !path.exists() {
            let _ = fs::rename(&quarantine, path);
        }
        return Ok(false);
    }
    // 锁已经改名让出，`path` 空出来了；这一步只是清隔离目录的垃圾。Windows 上隔离
    // 目录里还有别的句柄开着时 `remove_dir_all` 会报 ACCESS_DENIED，不能因此让整次
    // 抢锁失败——锁已经释放，清理失败只留一个 `.reap-*` 残留目录。
    let _ = fs::remove_dir_all(&quarantine);
    Ok(true)
}

/// 带操作名的 I/O 错误：光有「拒绝访问。 (os error 5)」定位不到是哪一步。
fn io_error_at(what: &str, error: std::io::Error) -> CheckpointError {
    CheckpointError::Io(format!("{what}失败：{error}"))
}

/// 当前进程的持有者记录。
pub(crate) fn local_owner() -> LockOwner {
    LockOwner {
        pid: std::process::id(),
        host: local_host(),
        acquired_unix_ms: SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64),
    }
}

/// 写持有者记录（`owner.json`）。
pub(crate) fn write_owner(dir: &Path, owner: &LockOwner) -> std::io::Result<()> {
    let bytes =
        serde_json::to_vec(owner).map_err(|error| std::io::Error::other(error.to_string()))?;
    // `create_new`：目录虽由我们创建，但可能已被判为陈旧并回收重建——
    // 这种情况下绝不能覆盖新持有者的记录，只能失败让调用方退让。
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join(OWNER_FILE))?;
    file.write_all(&bytes)
}

/// 读持有者记录；缺失或损坏返回 `None`（损坏按无主处理，由年龄兜底）。
pub(crate) fn read_owner(dir: &Path) -> Option<LockOwner> {
    let bytes = fs::read(dir.join(OWNER_FILE)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// 本机主机名；两个平台变量都缺时为空串（空串两两相等，仍按本机处理）。
fn local_host() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_default()
}

/// 探测进程是否存活：`Some(true/false)` 为确定结论，`None` 表示探测不可用。
pub(crate) fn process_alive(pid: u32) -> Option<bool> {
    #[cfg(unix)]
    {
        let output = std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "pid="])
            .output()
            .ok()?;
        if !output.status.success() {
            return Some(false);
        }
        let text = String::from_utf8_lossy(&output.stdout);
        Some(
            text.split_whitespace()
                .any(|token| token == pid.to_string()),
        )
    }
    #[cfg(windows)]
    {
        let output = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        // 找不到时输出是本地化提示文本，不会有等于 pid 的纯数字列。
        let text = String::from_utf8_lossy(&output.stdout);
        Some(
            text.split_whitespace()
                .any(|token| token == pid.to_string()),
        )
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        None
    }
}

/// 目录年龄（按 mtime）；取不到返回 `None`。
pub(crate) fn dir_age(dir: &Path) -> Option<Duration> {
    let modified = fs::metadata(dir).ok()?.modified().ok()?;
    SystemTime::now().duration_since(modified).ok()
}
