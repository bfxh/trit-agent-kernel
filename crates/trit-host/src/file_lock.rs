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

/// 尝试锁定 `[offset, offset + length)`；被占用返回 `Ok(false)`，其它错误原样返回。
///
/// Unix 的 `flock` 没有区间语义，按整文件锁处理；Windows 用 `LockFileEx` 锁指定区间。
/// `file_lock` 传整文件区间，`lease` 传 1 字节区间，两者复用同一套平台分支。
pub(crate) fn try_lock_range(file: &File, offset: u64, length: u64) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let _ = (offset, length);

        // SAFETY: fd 由 `file` 持有，且在调用期间有效。
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::WouldBlock {
            Ok(false)
        } else {
            Err(error)
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::Storage::FileSystem::{
            LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
        };
        use windows_sys::Win32::System::IO::OVERLAPPED;

        // SAFETY: zeroed OVERLAPPED 是 LockFileEx 的文档化初始值。
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.Anonymous.Anonymous.Offset = offset as u32;
        overlapped.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
        let handle = file.as_raw_handle() as HANDLE;
        // SAFETY: handle 在 `file` 生命周期内有效；overlapped 在栈上，调用同步返回。
        let ok = unsafe {
            LockFileEx(
                handle,
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0,
                length as u32,
                (length >> 32) as u32,
                &mut overlapped,
            )
        };
        if ok != 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        // ERROR_LOCK_VIOLATION (33)：另一个句柄已持有该区间。
        if error.raw_os_error() == Some(33) {
            Ok(false)
        } else {
            Err(error)
        }
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = (offset, length);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "当前平台未实现文件加锁",
        ))
    }
}

pub(crate) fn try_lock_file(file: &File) -> io::Result<()> {
    if try_lock_range(file, 0, u64::MAX)? {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::WouldBlock, "文件锁已被占用"))
    }
}
