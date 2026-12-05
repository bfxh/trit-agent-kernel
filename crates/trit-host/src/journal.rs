//! 写入 mutation journal 与崩溃后对账。
//!
//! 每次经由 [`crate::permissions::ClaimingTools`] 放行的非只读调用都会追加两条
//! 记录：`begin` 与 `finish`。进程在两者之间崩溃时，`begin` 没有对应的 `finish`，
//! [`MutationJournal::report`] 会把它列为 `in_doubt`，供宿主决定重做、回滚或人工
//! 复核。
//!
//! 账本是 append-only JSONL：`<root>/.agent/write-journal.jsonl`。每条记录追加后立即
//! `sync_data`；崩溃仍可能留下半行，解析失败的行如果位于末尾会按“崩溃尾部”忽略，
//! 中间的坏行仍然报错。
//!
//! 自 schema 2 起每条记录带 `digest`：写入时对「去掉 `digest` 后的规范化 JSON」取
//! SHA-256，读取与尾部修复都重新校验，缺失或不匹配一律 fail-closed（记录可被改写，
//! 不能当对账依据）。摘要只能发现损坏与改动，不能防「有 workspace 写权限的一方重算
//! 摘要」——那需要把信任根移出 workspace，见审计 F3。防线另有两条：模型写不到
//! `.agent/`（`tools::is_reserved_relative`），以及 eval 侧拿 session 记录做的交叉对账
//! （`agent_eval::journal_contradiction`）。

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::lease::{LeaseError, OperationLease};
use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions as CapOpenOptions};

use serde::{Deserialize, Serialize};

use crate::checkpoint::check_ancestors;
use crate::{ToolOutcome, ToolRequest};
use trit_core::fingerprint::DIGEST_FIELD;

/// 账本 schema。v2 起每条记录必须带 `digest`（见 [`seal_line`]）；v1 记录无法校验，
/// 按 fail-closed 拒绝读取。
pub const JOURNAL_SCHEMA: u32 = 2;
/// 账本相对 root 的路径。
pub const JOURNAL_PATH: &str = ".agent/write-journal.jsonl";
/// journal 读取上限；超过时 fail closed，避免回滚时把巨型文件读进内存。
const MAX_JOURNAL_BYTES: u64 = 64 * 1024 * 1024;
/// 单条记录里保留的工具输出上限（字符）；账本不复制完整日志。
const MAX_OUTPUT: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalError {
    Io(String),
    Parse(String),
}

impl std::fmt::Display for JournalError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(message) => write!(formatter, "write journal io: {message}"),
            Self::Parse(message) => write!(formatter, "write journal parse: {message}"),
        }
    }
}

impl std::error::Error for JournalError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalPhase {
    Begin,
    Finish,
    Rollback,
}

/// 一次写操作涉及的文件快照；`backup` 指向 `.agent/journal-backups/<op_id>/` 下的副本。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BackupEntry {
    /// workspace 相对路径（`/` 分隔）。
    pub path: String,
    /// 操作前文件是否存在。
    pub existed: bool,
    /// 备份文件名；`None` 表示没有备份（超限或被跳过）。
    #[serde(default)]
    pub backup: Option<String>,
    /// 超过备份上限或路径不可归一化，回滚时无法恢复。
    #[serde(default)]
    pub skipped: bool,
    #[serde(default)]
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JournalRecord {
    pub schema: u32,
    pub seq: u64,
    pub op_id: u64,
    pub phase: JournalPhase,
    pub tool: String,
    #[serde(default)]
    pub call_id: String,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub lease_epoch: Option<u64>,
    /// `begin` 时实际持有的锁文件（相对 workspace）；恢复者据此判断租约是否仍被占。
    #[serde(default)]
    pub lease_locks: Vec<String>,
    #[serde(default)]
    pub passed: bool,
    #[serde(default)]
    pub in_doubt: bool,
    #[serde(default)]
    pub output: String,
    #[serde(default)]
    pub backups: Vec<BackupEntry>,
    pub at: u64,
}

/// `begin` 之后、`finish` 之前的操作句柄。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalEntry {
    pub op_id: u64,
}

/// 对账报告。
#[derive(Debug, Clone, Default, Serialize)]
pub struct JournalReport {
    pub total: usize,
    pub completed: usize,
    pub failed: usize,
    pub rolled_back: usize,
    pub orphans: usize,
    pub in_doubt: Vec<JournalRecord>,
}

impl JournalReport {
    /// 是否有未闭合的 `begin`。
    pub fn has_in_doubt(&self) -> bool {
        !self.in_doubt.is_empty()
    }
}

#[derive(Debug)]
pub struct MutationJournal {
    root: PathBuf,
    path: PathBuf,
    seq: u64,
    /// 本实例已分配的 `op_id` 计数；高位带进程身份，见 [`op_id_base`]。
    op_counter: u64,
}

impl MutationJournal {
    /// 打开（或创建）账本；已有记录会校验 schema 并续上 seq。
    pub fn open(root: impl AsRef<Path>) -> Result<Self, JournalError> {
        let root = root.as_ref().to_path_buf();
        let path = root.join(JOURNAL_PATH);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                JournalError::Io(format!("create {}: {error}", parent.display()))
            })?;
        }
        repair_incomplete_tail(&path)?;
        let records = read_records(&path)?;
        let seq = records.last().map_or(0, |record| record.seq);
        Ok(Self {
            root,
            path,
            seq,
            op_counter: 0,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 分配一个跨进程不会撞名的 `op_id`。
    fn next_op_id(&mut self) -> u64 {
        self.op_counter = self.op_counter.saturating_add(1);
        op_id_base() | (self.op_counter & u64::from(u32::MAX))
    }

    /// 记录一次写操作的开始；返回的 entry 必须传给 `record_finish`。
    pub fn record_begin(
        &mut self,
        request: &ToolRequest,
        lease_epoch: Option<u64>,
    ) -> Result<JournalEntry, JournalError> {
        self.record_begin_with_lease(request, lease_epoch, &[])
    }

    /// 同 [`Self::record_begin`]，额外记录本次实际持有的锁文件，供崩溃后判断
    /// 是否可以安全回滚（租约仍被活进程持有时不能动工作区）。
    pub fn record_begin_with_lease(
        &mut self,
        request: &ToolRequest,
        lease_epoch: Option<u64>,
        lease_locks: &[String],
    ) -> Result<JournalEntry, JournalError> {
        self.seq = self.seq.saturating_add(1);
        let op_id = self.next_op_id();
        let record = JournalRecord {
            schema: JOURNAL_SCHEMA,
            seq: self.seq,
            op_id,
            phase: JournalPhase::Begin,
            tool: request.tool.clone(),
            call_id: request.call_id.clone(),
            paths: request.paths.clone(),
            lease_epoch,
            lease_locks: lease_locks.to_vec(),
            passed: false,
            in_doubt: false,
            output: String::new(),
            backups: self.backup_paths(op_id, &request.paths)?,
            at: now_secs(),
        };
        self.append(&record)?;
        Ok(JournalEntry { op_id })
    }

    /// 记录一次写操作的结束（成功或失败）。
    pub fn record_finish(
        &mut self,
        entry: JournalEntry,
        outcome: &ToolOutcome,
    ) -> Result<(), JournalError> {
        self.seq = self.seq.saturating_add(1);
        let record = JournalRecord {
            schema: JOURNAL_SCHEMA,
            seq: self.seq,
            op_id: entry.op_id,
            phase: JournalPhase::Finish,
            tool: outcome.tool.clone(),
            call_id: outcome.call_id.clone(),
            paths: outcome.written_paths.clone(),
            lease_epoch: None,
            lease_locks: Vec::new(),
            passed: outcome.passed,
            in_doubt: outcome.in_doubt,
            output: truncate(&outcome.output, MAX_OUTPUT),
            backups: Vec::new(),
            at: now_secs(),
        };
        self.append(&record)?;
        // 成功的写已经把新内容落盘，pre-image 不再需要；失败/存疑保留给人工复核或回滚。
        if record.passed && !record.in_doubt {
            self.discard_backups(entry.op_id);
        }
        Ok(())
    }

    /// 记录一次工具错误（执行器返回 `Err`，没有 `ToolOutcome`）。
    pub fn record_error(
        &mut self,
        entry: JournalEntry,
        request: &ToolRequest,
        error: &str,
    ) -> Result<(), JournalError> {
        self.seq = self.seq.saturating_add(1);
        let record = JournalRecord {
            schema: JOURNAL_SCHEMA,
            seq: self.seq,
            op_id: entry.op_id,
            phase: JournalPhase::Finish,
            tool: request.tool.clone(),
            call_id: request.call_id.clone(),
            paths: request.paths.clone(),
            lease_epoch: None,
            lease_locks: Vec::new(),
            passed: false,
            in_doubt: true,
            output: truncate(error, MAX_OUTPUT),
            backups: Vec::new(),
            at: now_secs(),
        };
        self.append(&record)
    }

    /// 对账：找到没有 `finish` 的 `begin`。
    pub fn report(&self) -> Result<JournalReport, JournalError> {
        report_records(read_records(&self.path)?)
    }

    /// 记录一次回滚结果，闭合对应的 `begin`。
    pub fn record_rollback(
        &mut self,
        op_id: u64,
        outcome: &RollbackOutcome,
    ) -> Result<(), JournalError> {
        self.seq = self.seq.saturating_add(1);
        let record = JournalRecord {
            schema: JOURNAL_SCHEMA,
            seq: self.seq,
            op_id,
            phase: JournalPhase::Rollback,
            tool: String::new(),
            call_id: String::new(),
            paths: Vec::new(),
            lease_epoch: None,
            lease_locks: Vec::new(),
            passed: outcome.ok(),
            in_doubt: false,
            output: format!(
                "restored={} removed={} skipped={} failed={}",
                outcome.restored.len(),
                outcome.removed.len(),
                outcome.skipped.len(),
                outcome.failed.len()
            ),
            backups: Vec::new(),
            at: now_secs(),
        };
        self.append(&record)?;
        if outcome.ok() {
            self.discard_backups(op_id);
        }
        Ok(())
    }

    fn backup_dir(&self, op_id: u64) -> PathBuf {
        self.root
            .join(".agent/journal-backups")
            .join(op_id.to_string())
    }

    /// 尽力删除一次操作留下的 pre-image 备份；删不掉不影响主流程，
    /// 后续可用 [`Self::prune_backups`] 再清。
    fn discard_backups(&self, op_id: u64) {
        let _ = std::fs::remove_dir_all(self.backup_dir(op_id));
    }

    /// 清理没有任何未闭合/失败操作引用的备份目录。
    ///
    /// 保留：仍未闭合的 `begin`、`finish` 失败、`rollback` 失败（这些是复核证据）。
    /// 删除：成功闭合的操作、以及账本里完全没有记录的孤儿目录。
    pub fn prune_backups(&self) -> Result<PruneReport, JournalError> {
        let mut report = PruneReport::default();
        let mut keep = BTreeSet::new();
        for record in read_records(&self.path)? {
            match record.phase {
                JournalPhase::Begin => {
                    keep.insert(record.op_id);
                }
                JournalPhase::Finish | JournalPhase::Rollback => {
                    if record.passed {
                        keep.remove(&record.op_id);
                    } else {
                        keep.insert(record.op_id);
                    }
                }
            }
        }
        let dir = self.root.join(".agent/journal-backups");
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(report),
            Err(error) => {
                return Err(JournalError::Io(format!("read {}: {error}", dir.display())));
            }
        };
        for entry in entries {
            let entry = entry
                .map_err(|error| JournalError::Io(format!("read {}: {error}", dir.display())))?;
            let name = entry.file_name().to_string_lossy().to_string();
            let Ok(op_id) = name.parse::<u64>() else {
                // 不认识的目录不动，交给人工处理。
                report.kept += 1;
                continue;
            };
            if keep.contains(&op_id) {
                report.kept += 1;
                continue;
            }
            match std::fs::remove_dir_all(entry.path()) {
                Ok(()) => report.removed += 1,
                Err(error) => report.failures.push(format!("{name}: {error}")),
            }
        }
        Ok(report)
    }
    pub fn rollback(&self, record: &JournalRecord) -> RollbackOutcome {
        let mut outcome = RollbackOutcome {
            op_id: record.op_id,
            ..RollbackOutcome::default()
        };
        let dir = match workspace_dir(&self.root) {
            Ok(dir) => dir,
            Err(error) => {
                outcome
                    .failed
                    .push(format!("open workspace {}: {error}", self.root.display()));
                return outcome;
            }
        };
        let backup_root = Path::new(".agent/journal-backups").join(record.op_id.to_string());
        for entry in &record.backups {
            if entry.skipped {
                outcome.skipped.push(entry.path.clone());
                continue;
            }
            let Some(relative) = backup_relative(&entry.path) else {
                outcome.skipped.push(entry.path.clone());
                continue;
            };
            if let Err(error) = check_ancestors(&dir, Path::new(&relative), &entry.path) {
                outcome.failed.push(format!("{}: {error}", entry.path));
                continue;
            }
            if entry.existed {
                let Some(name) = entry
                    .backup
                    .as_deref()
                    .filter(|name| safe_backup_name(name))
                else {
                    outcome.skipped.push(entry.path.clone());
                    continue;
                };
                let backup_rel = backup_root.join(name);
                let restored = (|| -> Result<(), JournalError> {
                    check_ancestors(&dir, &backup_rel, &entry.path)
                        .map_err(|error| JournalError::Io(error.to_string()))?;
                    let mut options = CapOpenOptions::new();
                    options.read(true).follow(FollowSymlinks::No);
                    let mut source = dir.open_with(&backup_rel, &options).map_err(|error| {
                        JournalError::Io(format!("backup {}: {error}", backup_rel.display()))
                    })?;
                    // 先写临时文件再 rename：直接 create+truncate 目标时，中途崩溃会留下
                    // 半截恢复内容，而 pre-image 已被同一路径覆盖，无法重放。
                    let temporary = Path::new(&relative)
                        .parent()
                        .unwrap_or_else(|| Path::new(""))
                        .join(format!(".{}-{}.trit-restore", record.op_id, name));
                    // 上一次回滚若在 rename 前崩溃，会留下同名临时文件；先清掉再 create_new，
                    // 否则这条路径会永久恢复失败。
                    let _ = dir.remove_file(&temporary);
                    let written = (|| -> Result<(), JournalError> {
                        let mut write = CapOpenOptions::new();
                        write
                            .write(true)
                            .create_new(true)
                            .follow(FollowSymlinks::No);
                        let mut target = dir.open_with(&temporary, &write).map_err(|error| {
                            JournalError::Io(format!("restore {}: {error}", entry.path))
                        })?;
                        std::io::copy(&mut source, &mut target).map_err(|error| {
                            JournalError::Io(format!("restore {}: {error}", entry.path))
                        })?;
                        target.sync_all().map_err(|error| {
                            JournalError::Io(format!("restore {}: {error}", entry.path))
                        })?;
                        drop(target);
                        dir.rename(&temporary, &dir, &relative).map_err(|error| {
                            JournalError::Io(format!("restore {}: {error}", entry.path))
                        })
                    })();
                    if written.is_err() {
                        let _ = dir.remove_file(&temporary);
                    }
                    written
                })();
                match restored {
                    Ok(()) => outcome.restored.push(entry.path.clone()),
                    Err(error) => outcome.failed.push(format!("{}: {error}", entry.path)),
                }
            } else {
                match dir.remove_file(&relative) {
                    Ok(()) => outcome.removed.push(entry.path.clone()),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => outcome.failed.push(format!("{}: {error}", entry.path)),
                }
            }
        }
        outcome
    }

    fn backup_paths(&self, op_id: u64, paths: &[String]) -> Result<Vec<BackupEntry>, JournalError> {
        let dir = workspace_dir(&self.root)?;
        let backup_rel = Path::new(".agent/journal-backups").join(op_id.to_string());
        let mut entries = Vec::with_capacity(paths.len());
        for (index, raw) in paths.iter().enumerate() {
            let Some(relative) = backup_relative(raw) else {
                entries.push(BackupEntry {
                    path: raw.clone(),
                    skipped: true,
                    ..BackupEntry::default()
                });
                continue;
            };
            // 符号链接祖先无法在 workspace 内安全定位；跳过快照，交给写工具自己拒绝/处理。
            if check_ancestors(&dir, Path::new(&relative), raw).is_err() {
                entries.push(BackupEntry {
                    path: relative,
                    existed: true,
                    backup: None,
                    skipped: true,
                    bytes: 0,
                });
                continue;
            }
            let metadata = match dir.symlink_metadata(&relative) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    entries.push(BackupEntry {
                        path: relative,
                        existed: false,
                        backup: None,
                        skipped: false,
                        bytes: 0,
                    });
                    continue;
                }
                Err(_) => {
                    entries.push(BackupEntry {
                        path: relative,
                        existed: true,
                        backup: None,
                        skipped: true,
                        bytes: 0,
                    });
                    continue;
                }
            };
            if !metadata.is_file() || crate::tools::is_reparse_point(&metadata) {
                entries.push(BackupEntry {
                    path: relative,
                    existed: true,
                    backup: None,
                    skipped: true,
                    bytes: 0,
                });
                continue;
            }
            if metadata.len() > MAX_BACKUP_BYTES {
                entries.push(BackupEntry {
                    path: relative,
                    existed: true,
                    backup: None,
                    skipped: true,
                    bytes: metadata.len(),
                });
                continue;
            }
            check_ancestors(&dir, &backup_rel, raw)
                .map_err(|error| JournalError::Io(error.to_string()))?;
            dir.create_dir_all(&backup_rel).map_err(|error| {
                JournalError::Io(format!("create {}: {error}", backup_rel.display()))
            })?;
            let name = index.to_string();
            let backup_file = backup_rel.join(&name);
            let copied = (|| -> Result<(), JournalError> {
                let mut read = CapOpenOptions::new();
                read.read(true).follow(FollowSymlinks::No);
                let mut source = dir
                    .open_with(&relative, &read)
                    .map_err(|error| JournalError::Io(format!("backup {relative}: {error}")))?;
                let mut write = CapOpenOptions::new();
                write
                    .write(true)
                    .create_new(true)
                    .follow(FollowSymlinks::No);
                let mut target = dir.open_with(&backup_file, &write).map_err(|error| {
                    JournalError::Io(format!("create backup {}: {error}", backup_file.display()))
                })?;
                std::io::copy(&mut source, &mut target)
                    .map_err(|error| JournalError::Io(format!("backup {relative}: {error}")))?;
                Ok(())
            })();
            copied?;
            entries.push(BackupEntry {
                path: relative,
                existed: true,
                backup: Some(name),
                skipped: false,
                bytes: metadata.len(),
            });
        }
        Ok(entries)
    }

    fn append(&self, record: &JournalRecord) -> Result<(), JournalError> {
        let encoded = serde_json::to_string(record)
            .map_err(|error| JournalError::Io(format!("encode journal: {error}")))?;
        let mut line = seal_line(&encoded)?;
        line.push('\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|error| JournalError::Io(format!("open {}: {error}", self.path.display())))?;
        file.write_all(line.as_bytes())
            .map_err(|error| JournalError::Io(format!("write {}: {error}", self.path.display())))?;
        // 账本是崩溃后对账的唯一依据：记录必须落盘，否则崩溃会静默丢掉一条 begin/finish。
        file.sync_data()
            .map_err(|error| JournalError::Io(format!("账本落盘 {}：{error}", self.path.display())))
    }
}

/// 给一条已编码的记录行加上完整性摘要（`digest` 字段）。
///
/// 账本只有 [`MutationJournal`] 一个写入口；这个函数只供回放、迁移与测试构造记录行用。
pub fn seal_line(line: &str) -> Result<String, JournalError> {
    let mut value: serde_json::Value = serde_json::from_str(line)
        .map_err(|error| JournalError::Parse(format!("encode journal: {error}")))?;
    let canonical = {
        let object = value
            .as_object_mut()
            .ok_or_else(|| JournalError::Parse("journal record is not a JSON object".into()))?;
        object.remove(DIGEST_FIELD);
        serde_json::to_string(&value)
            .map_err(|error| JournalError::Parse(format!("encode journal: {error}")))?
    };
    let digest = trit_core::fingerprint::sha256_hex(canonical.as_bytes());
    if let Some(object) = value.as_object_mut() {
        object.insert(DIGEST_FIELD.to_owned(), serde_json::Value::String(digest));
    }
    serde_json::to_string(&value)
        .map_err(|error| JournalError::Parse(format!("encode journal: {error}")))
}

/// 校验记录行的摘要；缺失或不匹配都按「记录被改写」拒绝。
fn verify_line_digest(line: &str) -> Result<(), String> {
    let mut value: serde_json::Value =
        serde_json::from_str(line).map_err(|error| error.to_string())?;
    let digest = {
        let object = value
            .as_object_mut()
            .ok_or_else(|| "记录不是 JSON object".to_owned())?;
        object
            .remove(DIGEST_FIELD)
            .and_then(|value| value.as_str().map(str::to_owned))
            .ok_or_else(|| "缺少 digest 字段：记录无法校验".to_owned())?
    };
    let canonical = serde_json::to_string(&value).map_err(|error| error.to_string())?;
    if digest == trit_core::fingerprint::sha256_hex(canonical.as_bytes()) {
        Ok(())
    } else {
        Err("digest 不匹配：记录被改写".to_owned())
    }
}

/// `op_id` 的高位基座：把进程号与进程启动时刻混进高 32 位。
///
/// `seq` 是从文件快照读出来的共享计数器：两个进程从同一快照各自 `+1` 会拿到同一个
/// `op_id`，后写的 `finish` 会把前一个进程崩溃留下的未闭合 `begin` 整个抹掉，连它的
/// pre-image 备份目录一起删掉（fail-open）。高位带进程身份后，不同进程不会再共用
/// `op_id`；低 32 位留给进程内自增。
fn op_id_base() -> u64 {
    static BASE: OnceLock<u64> = OnceLock::new();
    *BASE.get_or_init(|| {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0);
        let mixed = nanos.rotate_left(17) ^ (u64::from(std::process::id()) << 32);
        (mixed & 0xffff_ffff_0000_0000) | 0x0000_0001_0000_0000
    })
}

/// 只读对账：账本不存在时返回空报告，也不创建 `.agent` 目录。
///
/// 完成裁决用它确认本轮声明路径上是否还压着上次崩溃留下的未闭合写操作。
pub fn inspect(root: impl AsRef<Path>) -> Result<JournalReport, JournalError> {
    let path = root.as_ref().join(JOURNAL_PATH);
    report_records(read_records(&path)?)
}

/// 只读取全部账本记录：账本不存在时返回空列表，也不创建 `.agent` 目录。
///
/// 归因要按 `op_id` / `call_id` 把写操作对回 session 里的工具步，`inspect` 的
/// 聚合计数不够用。
pub fn records(root: impl AsRef<Path>) -> Result<Vec<JournalRecord>, JournalError> {
    read_records(&root.as_ref().join(JOURNAL_PATH))
}

/// 安全回滚 `in_doubt` 记录：需要租约锁时先取锁；仍被他人持有的记录进 `blocked`。
pub fn rollback_in_doubt(
    journal: &mut MutationJournal,
    workspace: &Path,
    records: &[JournalRecord],
    owned: Option<&OperationLease>,
) -> Result<(Vec<RollbackOutcome>, Vec<serde_json::Value>), JournalError> {
    let owned_keys: Vec<String> = owned
        .map(|lease| {
            lease
                .lock_paths()
                .into_iter()
                .map(|path| lock_key(workspace, path))
                .collect()
        })
        .unwrap_or_default();
    let mut outcomes = Vec::new();
    let mut blocked = Vec::new();
    for record in records {
        let mut guard: Option<OperationLease> = None;
        if record.lease_locks.is_empty() {
            if record.lease_epoch.is_some() {
                blocked.push(serde_json::json!({
                    "op_id": record.op_id,
                    "reason": "lease epoch recorded without lock paths; refuse automatic rollback",
                }));
                continue;
            }
        } else {
            let missing: Vec<PathBuf> = record
                .lease_locks
                .iter()
                .filter(|lock| !owned_keys.contains(&lock_key(workspace, Path::new(lock))))
                .map(PathBuf::from)
                .collect();
            if !missing.is_empty() {
                match OperationLease::acquire_lock_files(workspace, "journal-rollback", &missing) {
                    Ok(lease) => guard = Some(lease),
                    Err(LeaseError::Busy { owner, epoch }) => {
                        blocked.push(serde_json::json!({
                            "op_id": record.op_id,
                            "reason": format!("lease still held: owner={owner} epoch={epoch}"),
                        }));
                        continue;
                    }
                    Err(error) => {
                        return Err(JournalError::Io(format!("journal rollback lease: {error}")));
                    }
                }
            }
        }
        let outcome = journal.rollback(record);
        journal.record_rollback(record.op_id, &outcome)?;
        drop(guard);
        outcomes.push(outcome);
    }
    Ok((outcomes, blocked))
}

fn lock_key(workspace: &Path, lock: &Path) -> String {
    let full = if lock.is_absolute() {
        lock.to_path_buf()
    } else {
        workspace.join(lock)
    };
    full.to_string_lossy().replace('\\', "/").to_lowercase()
}

fn report_records(records: Vec<JournalRecord>) -> Result<JournalReport, JournalError> {
    let mut report = JournalReport::default();
    let mut open: BTreeMap<u64, JournalRecord> = BTreeMap::new();
    for record in records {
        report.total += 1;
        match record.phase {
            JournalPhase::Begin => {
                // 同一个 op_id 出现第二条未闭合 begin：旧实现直接覆盖前一条，等于把别人
                // 崩溃留下的 in_doubt 记录连同 pre-image 一起抹掉。这里 fail closed。
                if open.contains_key(&record.op_id) {
                    return Err(JournalError::Parse(format!(
                        "重复的未闭合 begin：op_id {}",
                        record.op_id
                    )));
                }
                open.insert(record.op_id, record);
            }
            JournalPhase::Finish => match open.remove(&record.op_id) {
                Some(_) => {
                    if record.passed {
                        report.completed += 1;
                    } else {
                        report.failed += 1;
                    }
                }
                None => report.orphans += 1,
            },
            JournalPhase::Rollback => {
                if record.passed {
                    open.remove(&record.op_id);
                    report.rolled_back += 1;
                } else if open.contains_key(&record.op_id) {
                    // 回滚失败不能把 begin 从 in_doubt 里删掉；保留未闭合记录，
                    // 让启动/推进路径继续 fail closed。
                    report.failed += 1;
                } else {
                    report.orphans += 1;
                }
            }
        }
    }
    report.in_doubt = open.into_values().collect();
    Ok(report)
}

/// 备份目录清理结果。
#[derive(Debug, Clone, Default, Serialize)]
pub struct PruneReport {
    pub removed: usize,
    pub kept: usize,
    pub failures: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RollbackOutcome {
    pub op_id: u64,
    pub restored: Vec<String>,
    pub removed: Vec<String>,
    pub skipped: Vec<String>,
    pub failed: Vec<String>,
}

impl RollbackOutcome {
    pub fn ok(&self) -> bool {
        self.skipped.is_empty() && self.failed.is_empty()
    }
}

/// 单个文件备份上限；超过只记录、不回滚。
const MAX_BACKUP_BYTES: u64 = 8 * 1024 * 1024;

fn backup_relative(raw: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for component in Path::new(&raw.replace('\\', "/")).components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                parts.pop()?;
            }
            std::path::Component::Normal(part) => parts.push(part.to_string_lossy().to_string()),
            _ => return None,
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// 备份文件名只接受单段普通文件名；journal 是外部可读文本，不能让它做路径跳转。
fn safe_backup_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\'])
}

fn workspace_dir(root: &Path) -> Result<Dir, JournalError> {
    let root = std::fs::canonicalize(root)
        .map_err(|error| JournalError::Io(format!("workspace {}: {error}", root.display())))?;
    Dir::open_ambient_dir(&root, cap_std::ambient_authority())
        .map_err(|error| JournalError::Io(format!("workspace {}: {error}", root.display())))
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(limit).collect();
    out.push('…');
    out
}

/// 修复崩溃留下的残缺尾行：只处理「文件末尾没有换行」的未完成写入。
///
/// 带换行的完整行一律不动——中间行损坏或未来 schema 必须在读取阶段
/// fail closed，不能被静默截断。尾段本身能解析时只补一个换行（记录已
/// 写完，只差换行落盘）；否则截掉这段未提交的写入。
fn repair_incomplete_tail(path: &Path) -> Result<(), JournalError> {
    // 账本路径被换成符号链接或 junction 时，下面的写入会截断链接目标（任意文件）。
    if std::fs::symlink_metadata(path)
        .map(|metadata| crate::tools::is_reparse_point(&metadata))
        .unwrap_or(false)
    {
        return Err(JournalError::Io(format!(
            "refusing symlink or junction journal {}",
            path.display()
        )));
    }
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(JournalError::Io(format!(
                "read {}: {error}",
                path.display()
            )));
        }
    };
    if matches!(bytes.last(), None | Some(b'\n')) {
        return Ok(());
    }
    let tail_start = bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |index| index + 1);
    let complete = std::str::from_utf8(&bytes[tail_start..])
        .ok()
        .map(str::trim)
        .is_some_and(|text| {
            serde_json::from_str::<JournalRecord>(text)
                .is_ok_and(|record| record.schema == JOURNAL_SCHEMA)
                && verify_line_digest(text).is_ok()
        });
    if complete {
        let mut file = OpenOptions::new()
            .append(true)
            .open(path)
            .map_err(|error| JournalError::Io(format!("open {}: {error}", path.display())))?;
        return file
            .write_all(b"\n")
            .map_err(|error| JournalError::Io(format!("write {}: {error}", path.display())));
    }
    let file = OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|error| JournalError::Io(format!("open {}: {error}", path.display())))?;
    file.set_len(tail_start as u64)
        .map_err(|error| JournalError::Io(format!("truncate {}: {error}", path.display())))
}

fn read_records(path: &Path) -> Result<Vec<JournalRecord>, JournalError> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(JournalError::Io(format!(
                "open {}: {error}",
                path.display()
            )));
        }
    };
    if let Ok(metadata) = file.metadata()
        && metadata.len() > MAX_JOURNAL_BYTES
    {
        return Err(JournalError::Io(format!(
            "read {}: file too large",
            path.display()
        )));
    }
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|error| JournalError::Io(format!("read {}: {error}", path.display())))?;
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let mut records = Vec::with_capacity(lines.len());
    for (index, line) in lines.iter().enumerate() {
        match serde_json::from_str::<JournalRecord>(line) {
            Ok(record) => {
                if record.schema != JOURNAL_SCHEMA {
                    return Err(JournalError::Parse(format!(
                        "{}:{}: schema {} != {}",
                        path.display(),
                        index + 1,
                        record.schema,
                        JOURNAL_SCHEMA
                    )));
                }
                // 摘要缺失或不匹配是「被改写」，不是崩溃残尾：尾行也不容忍。
                if let Err(reason) = verify_line_digest(line) {
                    return Err(JournalError::Parse(format!(
                        "{}:{}: {reason}",
                        path.display(),
                        index + 1
                    )));
                }
                records.push(record);
            }
            Err(error) => {
                // 崩溃可能留下半行；只容忍最后一行。
                if index + 1 == lines.len() {
                    break;
                }
                return Err(JournalError::Parse(format!(
                    "{}:{}: {error}",
                    path.display(),
                    index + 1
                )));
            }
        }
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("trit-journal-{tag}-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn request() -> ToolRequest {
        ToolRequest::write("call-1", "write_file", "src/a.py", "x")
    }

    fn outcome(passed: bool) -> ToolOutcome {
        ToolOutcome {
            call_id: "call-1".into(),
            tool: "write_file".into(),
            command: None,
            passed,
            exit_code: None,
            assertions: 0,
            written_paths: vec!["src/a.py".into()],
            in_doubt: false,
            output: "ok".into(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn open_refuses_symlinked_journal() {
        use std::os::unix::fs::symlink;
        let root = root("symlink-journal");
        let target = root.join("target.txt");
        std::fs::write(&target, "keep").unwrap();
        std::fs::create_dir_all(root.join(".agent")).unwrap();
        symlink(&target, root.join(".agent/write-journal.jsonl")).unwrap();
        let error = match MutationJournal::open(&root) {
            Ok(_) => panic!("symlinked journal must be refused"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("symlink"), "{error}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn tampered_record_is_rejected() {
        let root = root("tamper");
        let mut journal = MutationJournal::open(&root).unwrap();
        let entry = journal.record_begin(&request(), None).unwrap();
        journal.record_finish(entry, &outcome(true)).unwrap();
        let path = journal.path().to_path_buf();
        drop(journal);

        // 把 begin 的 passed 改成 true：内容自洽，但摘要对不上。
        let text = std::fs::read_to_string(&path).unwrap();
        let tampered = text.replacen("\"passed\":false", "\"passed\":true", 1);
        assert_ne!(tampered, text, "fixture must contain a passed:false field");
        std::fs::write(&path, tampered).unwrap();
        let error = MutationJournal::open(&root).unwrap_err().to_string();
        assert!(error.contains("digest"), "{error}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn record_without_digest_is_rejected() {
        let root = root("nodigest");
        std::fs::create_dir_all(root.join(".agent")).unwrap();
        std::fs::write(
            root.join(JOURNAL_PATH),
            "{\"schema\":2,\"seq\":1,\"op_id\":1,\"phase\":\"begin\",\"tool\":\"write_file\",\"at\":1}\n",
        )
        .unwrap();
        let error = MutationJournal::open(&root).unwrap_err().to_string();
        assert!(error.contains("digest"), "{error}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn sealed_line_round_trips_and_detects_edits() {
        let raw = "{\"schema\":2,\"seq\":1,\"op_id\":1,\"phase\":\"begin\",\"tool\":\"write_file\",\"at\":1}";
        let sealed = seal_line(raw).unwrap();
        assert!(verify_line_digest(&sealed).is_ok());
        let edited = sealed.replace("write_file", "bash");
        assert!(verify_line_digest(&edited).is_err());
        // 幂等：重复加封不改语义。
        assert_eq!(seal_line(&sealed).unwrap(), sealed);
    }

    #[test]
    fn records_begin_and_finish() {
        let root = root("pair");
        let mut journal = MutationJournal::open(&root).unwrap();
        let entry = journal.record_begin(&request(), Some(3)).unwrap();
        journal.record_finish(entry, &outcome(true)).unwrap();
        let report = journal.report().unwrap();
        assert_eq!(report.total, 2);
        assert_eq!(report.completed, 1);
        assert_eq!(report.failed, 0);
        assert!(!report.has_in_doubt());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn unclosed_begin_is_in_doubt() {
        let root = root("doubt");
        let mut journal = MutationJournal::open(&root).unwrap();
        let _ = journal.record_begin(&request(), None).unwrap();
        let report = journal.report().unwrap();
        assert_eq!(report.in_doubt.len(), 1);
        assert!(report.has_in_doubt());
        assert_eq!(report.in_doubt[0].tool, "write_file");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn failed_finish_is_counted_and_seq_continues() {
        let root = root("failed");
        let mut journal = MutationJournal::open(&root).unwrap();
        let entry = journal.record_begin(&request(), None).unwrap();
        journal.record_finish(entry, &outcome(false)).unwrap();
        let report = journal.report().unwrap();
        assert_eq!(report.failed, 1);

        drop(journal);
        let mut reopened = MutationJournal::open(&root).unwrap();
        let entry = reopened.record_begin(&request(), None).unwrap();
        reopened.record_error(entry, &request(), "boom").unwrap();
        let report = reopened.report().unwrap();
        assert_eq!(report.total, 4);
        assert_eq!(report.failed, 2);
        assert!(!report.has_in_doubt());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn trailing_partial_line_is_ignored() {
        let root = root("partial");
        let mut journal = MutationJournal::open(&root).unwrap();
        let entry = journal.record_begin(&request(), None).unwrap();
        journal.record_finish(entry, &outcome(true)).unwrap();
        let path = journal.path().to_path_buf();
        drop(journal);
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("{\"schema\":1,\"seq\":");
        std::fs::write(&path, text).unwrap();

        let reopened = MutationJournal::open(&root).unwrap();
        let report = reopened.report().unwrap();
        assert_eq!(report.completed, 1);
        assert!(!report.has_in_doubt());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn rollback_restores_existing_file() {
        let root = root("rollback");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.py"), "old").unwrap();
        let mut journal = MutationJournal::open(&root).unwrap();
        let _ = journal.record_begin(&request(), None).unwrap();
        // 模拟半完成写。
        std::fs::write(root.join("src/a.py"), "new").unwrap();

        let report = journal.report().unwrap();
        assert_eq!(report.in_doubt.len(), 1);
        let record = report.in_doubt[0].clone();
        let outcome = journal.rollback(&record);
        assert_eq!(outcome.restored, ["src/a.py"]);
        assert!(outcome.ok(), "{outcome:?}");
        assert_eq!(
            std::fs::read_to_string(root.join("src/a.py")).unwrap(),
            "old"
        );

        journal.record_rollback(record.op_id, &outcome).unwrap();
        let report = journal.report().unwrap();
        assert_eq!(report.rolled_back, 1);
        assert!(!report.has_in_doubt());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn rollback_removes_new_file() {
        let root = root("rollback-new");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let mut journal = MutationJournal::open(&root).unwrap();
        let _ = journal.record_begin(&request(), None).unwrap();
        std::fs::write(root.join("src/a.py"), "new").unwrap();

        let report = journal.report().unwrap();
        let outcome = journal.rollback(&report.in_doubt[0]);
        assert_eq!(outcome.removed, ["src/a.py"]);
        assert!(outcome.ok(), "{outcome:?}");
        assert!(!root.join("src/a.py").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn successful_finish_discards_backups() {
        let root = root("discard-ok");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.py"), "old").unwrap();
        let mut journal = MutationJournal::open(&root).unwrap();
        let entry = journal.record_begin(&request(), None).unwrap();
        let backups = root
            .join(".agent/journal-backups")
            .join(entry.op_id.to_string());
        assert!(backups.is_dir());

        journal.record_finish(entry, &outcome(true)).unwrap();
        assert!(!backups.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn failed_finish_keeps_backups_and_prune_preserves_them() {
        let root = root("keep-failed");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.py"), "old").unwrap();
        let mut journal = MutationJournal::open(&root).unwrap();
        let entry = journal.record_begin(&request(), None).unwrap();
        let backups = root
            .join(".agent/journal-backups")
            .join(entry.op_id.to_string());

        journal.record_finish(entry, &outcome(false)).unwrap();
        assert!(backups.is_dir());

        let pruned = journal.prune_backups().unwrap();
        assert_eq!(pruned.removed, 0);
        assert_eq!(pruned.kept, 1);
        assert!(pruned.failures.is_empty());
        assert!(backups.is_dir());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn prune_removes_orphans_but_keeps_open_begins() {
        let root = root("prune");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.py"), "old").unwrap();
        let mut journal = MutationJournal::open(&root).unwrap();
        let entry = journal.record_begin(&request(), None).unwrap();
        let open_dir = root
            .join(".agent/journal-backups")
            .join(entry.op_id.to_string());
        let orphan = root.join(".agent/journal-backups/99");
        std::fs::create_dir_all(&orphan).unwrap();

        let pruned = journal.prune_backups().unwrap();
        assert_eq!(pruned.removed, 1);
        assert_eq!(pruned.kept, 1);
        assert!(open_dir.is_dir());
        assert!(!orphan.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn successful_rollback_discards_backups() {
        let root = root("discard-rollback");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.py"), "old").unwrap();
        let mut journal = MutationJournal::open(&root).unwrap();
        let entry = journal.record_begin(&request(), None).unwrap();
        let backups = root
            .join(".agent/journal-backups")
            .join(entry.op_id.to_string());
        std::fs::write(root.join("src/a.py"), "new").unwrap();

        let report = journal.report().unwrap();
        let outcome = journal.rollback(&report.in_doubt[0]);
        assert!(outcome.ok(), "{outcome:?}");
        journal.record_rollback(entry.op_id, &outcome).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("src/a.py")).unwrap(),
            "old"
        );
        assert!(!backups.exists());
        let _ = std::fs::remove_dir_all(root);
    }
}
