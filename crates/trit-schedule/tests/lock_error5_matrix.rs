//! Windows 锁目录错误类别的实测矩阵，以及并发回收压力下的回归复现。
//!
//! 存在的理由：`docs/BUILD-ISSUES.md` §6.1 里「os error 5 从哪来」的几条结论
//! （别的句柄打开目录报的是 32、只读属性才是唯一确定性的 5、CWD 占着目录报 32）
//! 以前只有口头结论；这里把它们钉成可复算的断言，改判据时谁都能重跑一遍。
//!
//! 压力那条默认不跑（`#[ignore]`）：并发回收窗口要靠竞争造出来，跑一次几秒到
//! 二十秒。复算命令写在 `docs/BUILD-ISSUES.md` §6.1。

#![cfg(windows)]

use std::ffi::c_void;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use trit_schedule::checkpoint::{CheckpointError, try_lock_dir};

const GENERIC_READ: u32 = 0x8000_0000;
const SHARE_READ: u32 = 0x0000_0001;
const SHARE_WRITE: u32 = 0x0000_0002;
const SHARE_DELETE: u32 = 0x0000_0004;
const OPEN_EXISTING: u32 = 3;
const FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
const ATTRIBUTE_READONLY: u32 = 0x0000_0001;
/// `ERROR_ACCESS_DENIED`：判据里唯一要防的形状。
const ERROR_ACCESS_DENIED: u32 = 5;
/// `ERROR_SHARING_VIOLATION`：别的句柄开着且没让出删除权限。
const ERROR_SHARING_VIOLATION: u32 = 32;

unsafe extern "system" {
    fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        security: *mut c_void,
        disposition: u32,
        flags: u32,
        template: *mut c_void,
    ) -> *mut c_void;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn RemoveDirectoryW(name: *const u16) -> i32;
    fn SetFileAttributesW(name: *const u16, attributes: u32) -> i32;
    fn GetLastError() -> u32;
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

/// 以 `share` 共享模式打开目录句柄；失败返回空指针。
fn open_dir(path: &Path, share: u32) -> *mut c_void {
    // SAFETY：入参是 NUL 结尾的宽字符路径，`security` / `template` 按约定传空。
    unsafe {
        CreateFileW(
            wide(path).as_ptr(),
            GENERIC_READ,
            share,
            ptr::null_mut(),
            OPEN_EXISTING,
            FLAG_BACKUP_SEMANTICS,
            ptr::null_mut(),
        )
    }
}

fn open_file(path: &Path, share: u32) -> *mut c_void {
    // SAFETY：同上。
    unsafe {
        CreateFileW(
            wide(path).as_ptr(),
            GENERIC_READ,
            share,
            ptr::null_mut(),
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        )
    }
}

fn close(handle: *mut c_void) {
    // SAFETY：句柄由本文件的 `open_*` 取得，且只关闭一次。
    unsafe {
        CloseHandle(handle);
    }
}

/// 调 `RemoveDirectoryW`，返回 Win32 错误码（成功为 0）。
fn remove_directory(path: &Path) -> u32 {
    // SAFETY：入参是 NUL 结尾的宽字符路径。
    unsafe {
        if RemoveDirectoryW(wide(path).as_ptr()) == 0 {
            GetLastError()
        } else {
            0
        }
    }
}

fn set_attributes(path: &Path, attributes: u32) {
    // SAFETY：入参是 NUL 结尾的宽字符路径。
    unsafe {
        SetFileAttributesW(wide(path).as_ptr(), attributes);
    }
}

fn fresh_dir(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("夹具目录应能创建");
    dir
}

/// 确定性矩阵：每格一个独立目录，逐条钉住 §6.1 的结论。
#[test]
fn windows_lock_dir_error_classes_are_measured() {
    let root = trit_test_support::TempDir::new("lock-error5-matrix").unwrap();

    // 1. 目录已在 ⇒ ALREADY_EXISTS（183），不是 5。
    let taken = fresh_dir(root.path(), "taken");
    let error = fs::create_dir(&taken).expect_err("已存在的目录不能再建");
    assert_eq!(
        error.kind(),
        std::io::ErrorKind::AlreadyExists,
        "已存在必须报 AlreadyExists，得到 {error:?}"
    );

    // 2. 别的句柄开着目录但让出了删除权限 ⇒ 删得掉。
    let shared = fresh_dir(root.path(), "shared");
    let handle = open_dir(&shared, SHARE_READ | SHARE_WRITE | SHARE_DELETE);
    assert!(!handle.is_null(), "目录句柄应能打开");
    assert_eq!(
        remove_directory(&shared),
        0,
        "带 FILE_SHARE_DELETE 的句柄不该挡住删除"
    );
    close(handle);

    // 3. 别的句柄开着目录且没让出删除权限 ⇒ 32（SHARING_VIOLATION），不是 5。
    let exclusive = fresh_dir(root.path(), "exclusive");
    let handle = open_dir(&exclusive, SHARE_READ | SHARE_WRITE);
    assert!(!handle.is_null(), "目录句柄应能打开");
    assert_eq!(
        remove_directory(&exclusive),
        ERROR_SHARING_VIOLATION,
        "句柄占着目录时报的是共享冲突，不是拒绝访问"
    );
    close(handle);

    // 4. 子文件句柄让出删除权限 ⇒ `remove_dir_all` 照常成功。
    let child_shared = fresh_dir(root.path(), "child-shared");
    let child = child_shared.join("owner.json");
    fs::write(&child, b"{}").unwrap();
    let handle = open_file(&child, SHARE_READ | SHARE_WRITE | SHARE_DELETE);
    assert!(!handle.is_null(), "子文件句柄应能打开");
    fs::remove_dir_all(&child_shared).expect("子句柄让出删除权限时应能整棵删掉");
    close(handle);

    // 5. 子文件句柄没让出删除权限 ⇒ `remove_dir_all` 报 32。
    let child_exclusive = fresh_dir(root.path(), "child-exclusive");
    let child = child_exclusive.join("owner.json");
    fs::write(&child, b"{}").unwrap();
    let handle = open_file(&child, SHARE_READ | SHARE_WRITE);
    assert!(!handle.is_null(), "子文件句柄应能打开");
    let error = fs::remove_dir_all(&child_exclusive).expect_err("子句柄占着时应删不掉");
    assert_eq!(
        error.raw_os_error(),
        Some(ERROR_SHARING_VIOLATION as i32),
        "子句柄占着时报的是共享冲突，得到 {error:?}"
    );
    close(handle);

    // 6. 只读属性是唯一能确定造出 5 的形状——而锁目录从不设只读。
    let readonly = fresh_dir(root.path(), "readonly");
    set_attributes(&readonly, ATTRIBUTE_READONLY);
    assert_eq!(
        remove_directory(&readonly),
        ERROR_ACCESS_DENIED,
        "只读属性目录删除时报 ACCESS_DENIED"
    );
    set_attributes(&readonly, ATTRIBUTE_NORMAL);

    // 7. 进程 CWD 占着目录 ⇒ 32，「CWD 导致 os error 5」这个猜测由此排除。
    let cwd = fresh_dir(root.path(), "cwd");
    let previous = std::env::current_dir().expect("应能读当前目录");
    std::env::set_current_dir(&cwd).expect("应能切到夹具目录");
    let code = remove_directory(&cwd);
    std::env::set_current_dir(&previous).expect("应能切回原目录");
    assert_eq!(
        code, ERROR_SHARING_VIOLATION,
        "CWD 占着目录时报的是共享冲突，不是拒绝访问"
    );
}

/// 并发回收压力：锁目录被反复 `remove_dir_all` 时，`try_lock_dir` 不许把
/// ACCESS_DENIED 当故障上抛（修前这条会红，见 BUILD-ISSUES.md §6.1）。
#[ignore = "压力复现：并发回收窗口要靠竞争造出来，默认不跑；复算命令见 docs/BUILD-ISSUES.md §6.1"]
#[test]
fn reaper_contention_never_surfaces_access_denied_as_a_fault() {
    let root = trit_test_support::TempDir::new("lock-error5-stress").unwrap();
    let path = root.path().join("state.lock");
    let stop = Arc::new(AtomicBool::new(false));
    let denied = Arc::new(AtomicU64::new(0));
    let rounds = Arc::new(AtomicU64::new(0));
    let faults = Arc::new(AtomicU64::new(0));
    let samples = Arc::new(Mutex::new(Vec::new()));

    // 最多 60 秒，直到真的把 ACCESS_DENIED 造出来为止；一次都造不出来就判红
    // （夹具没复现缺陷类时，「没报错」不算绿）。本机 2 秒一轮就能造出几百次。
    let started = Instant::now();
    while denied.load(Ordering::Relaxed) == 0 && started.elapsed() < Duration::from_secs(60) {
        let locker = {
            let path = path.clone();
            let stop = Arc::clone(&stop);
            let rounds = Arc::clone(&rounds);
            let faults = Arc::clone(&faults);
            let samples = Arc::clone(&samples);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    rounds.fetch_add(1, Ordering::Relaxed);
                    match try_lock_dir(&path) {
                        Ok(Some(lock)) => drop(lock),
                        Ok(None) => {}
                        Err(CheckpointError::Io(text)) if text.contains("os error 5") => {
                            faults.fetch_add(1, Ordering::Relaxed);
                            let mut samples = samples.lock().unwrap();
                            if samples.len() < 8 {
                                samples.push(text);
                            }
                        }
                        Err(_) => {}
                    }
                }
            })
        };
        let reaper = {
            let path = path.clone();
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let _ = fs::remove_dir_all(&path);
                }
            })
        };
        let prober = {
            let path = path.clone();
            let stop = Arc::clone(&stop);
            let denied = Arc::clone(&denied);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match fs::create_dir(&path) {
                        Ok(()) => {
                            let _ = fs::remove_dir(&path);
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                            denied.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(_) => {}
                    }
                }
            })
        };
        std::thread::sleep(Duration::from_secs(2));
        stop.store(true, Ordering::Relaxed);
        locker.join().unwrap();
        reaper.join().unwrap();
        prober.join().unwrap();
    }

    let denied = denied.load(Ordering::Relaxed);
    let rounds = rounds.load(Ordering::Relaxed);
    let faults = faults.load(Ordering::Relaxed);
    let samples = samples.lock().unwrap().clone();
    assert!(
        denied > 0,
        "60 秒内一次 ACCESS_DENIED 都没造出来：夹具没复现缺陷类，这次判定不算数（抢锁 {rounds} 轮）"
    );
    assert_eq!(
        faults, 0,
        "并发回收窗口里的 ACCESS_DENIED 被当成了故障上抛（抢锁 {rounds} 轮、造出 {denied} 次 ACCESS_DENIED）；样本：{samples:?}"
    );
    assert!(rounds > 100, "抢锁只跑了 {rounds} 轮，样本太少不能下结论");
}
