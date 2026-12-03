//! 跨进程文件锁小工具。
//!
//! 只提供阻塞式独占锁：调用方打开锁文件后在这里阻塞，直到拿到锁；
//! 锁随 `File` 关闭自动释放。Windows 用 `LockFileEx`，Unix 用 `flock`，
//! 与 `remote_serve` 的状态文件锁语义一致，但允许等待而不是立即失败。

use std::fs::File;
use std::io;
use std::path::Path;

/// 打开（或创建）`path` 并阻塞取独占锁；返回的 `File` 必须活到临界区结束。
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

#[cfg(unix)]
fn lock_file(file: &File) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;

    // SAFETY: fd 由 `file` 持有，且在调用期间有效。
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    if result == 0 {
        return Ok(());
    }
    Err(io::Error::last_os_error())
}

#[cfg(windows)]
fn lock_file(file: &File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{LOCKFILE_EXCLUSIVE_LOCK, LockFileEx};
    use windows_sys::Win32::System::IO::OVERLAPPED;

    // SAFETY: zeroed OVERLAPPED 是 LockFileEx 的文档化初始值。
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    let handle = file.as_raw_handle() as HANDLE;
    // SAFETY: handle 在 `file` 生命周期内有效；overlapped 在栈上，调用同步返回。
    let ok = unsafe { LockFileEx(handle, LOCKFILE_EXCLUSIVE_LOCK, 0, 1, 0, &mut overlapped) };
    if ok != 0 {
        return Ok(());
    }
    Err(io::Error::last_os_error())
}

#[cfg(not(any(unix, windows)))]
fn lock_file(_file: &File) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "file locking is not implemented on this platform",
    ))
}
