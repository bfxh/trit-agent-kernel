//! 跨进程文件锁小工具。
//!
//! 只提供独占锁：调用方打开锁文件后在这里等到拿到锁（最多 `LOCK_TIMEOUT`）；
//! 锁随 `File` 关闭自动释放。Windows 用 `LockFileEx` 锁整个文件，Unix 用 `flock`，
//! 与 `remote_serve` 的状态文件锁语义一致，但允许等待而不是立即失败。
//!
//! 等待带超时而不是无限阻塞：同进程重复取锁原本会永久自死锁，现在超时会报错。

use std::fs::File;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

/// 等锁的最长时间；超过按失败返回。
const LOCK_TIMEOUT: Duration = Duration::from_secs(30);
/// 抢锁轮询间隔。
const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(20);

/// 打开（或创建）`path` 并取独占锁；返回的 `File` 必须活到临界区结束。
pub fn lock_exclusive(path: &Path) -> io::Result<File> {
    let file = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    lock_file(&file)?;
    Ok(file)
}

/// 抢锁直到成功或超时；`EINTR` 与「锁被占用」都重试，其余错误直接返回。
fn lock_file(file: &File) -> io::Result<()> {
    let deadline = Instant::now() + LOCK_TIMEOUT;
    loop {
        match try_lock_file(file) {
            Ok(()) => return Ok(()),
            // 被信号打断：不是失败，重试。
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if lock_is_contended(&error) => {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "等待文件锁超时"));
                }
                std::thread::sleep(LOCK_RETRY_INTERVAL);
            }
            Err(error) => return Err(error),
        }
    }
}

/// 锁被别的持有者占用；Windows 的 `ERROR_LOCK_VIOLATION` 没有映射到 `WouldBlock`。
fn lock_is_contended(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::WouldBlock || error.raw_os_error() == Some(33)
}

#[cfg(unix)]
fn try_lock_file(file: &File) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;

    // SAFETY: fd 由 `file` 持有，且在调用期间有效。
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if result == 0 {
        return Ok(());
    }
    Err(io::Error::last_os_error())
}

#[cfg(windows)]
fn try_lock_file(file: &File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    // SAFETY: zeroed OVERLAPPED 是 LockFileEx 的文档化初始值。
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    let handle = file.as_raw_handle() as HANDLE;
    // 锁整个文件：只锁 offset 0 的 1 字节时，进程关闭该文件的任意句柄就会让锁失效，
    // 与 Unix `flock` 的整文件语义不一致。
    // SAFETY: handle 在 `file` 生命周期内有效；overlapped 在栈上，调用同步返回。
    let ok = unsafe {
        LockFileEx(
            handle,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            u32::MAX,
            u32::MAX,
            &mut overlapped,
        )
    };
    if ok != 0 {
        return Ok(());
    }
    Err(io::Error::last_os_error())
}

#[cfg(not(any(unix, windows)))]
fn try_lock_file(_file: &File) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "当前平台未实现文件加锁",
    ))
}
