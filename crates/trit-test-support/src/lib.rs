//! 测试专用工具：自动回收的临时目录。
//!
//! 只作为 `dev-dependencies` 使用。`TempDir` 在 `Drop` 时递归删除目录；需要保留
//! 失败现场时用 [`TempDir::keep`]，或给进程设置 `TRIT_KEEP_TEMP=1`。
//!
//! ```ignore
//! let dir = trit_test_support::TempDir::new("checkpoint")?;
//! std::fs::write(dir.join("a.txt"), b"x")?; // 通过 Deref 当 Path 用
//! // dir 在这里 drop，目录自动删除
//! ```

use std::env;
use std::fs;
use std::io;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// 创建一个可自动回收的临时目录。
#[derive(Debug)]
pub struct TempDir {
    path: PathBuf,
    keep: bool,
}

impl TempDir {
    /// 在 `std::env::temp_dir()` 下创建 `<trit-{prefix}-{pid}-{n}-{nanos}>`。
    ///
    /// 目录名保留 `trit-` 前缀，`clean_temp_dirs` 仍能识别并清理遗留。
    pub fn new(prefix: &str) -> io::Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let path = env::temp_dir().join(format!(
            "trit-{prefix}-{}-{sequence}-{nanos}",
            process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self { path, keep: false })
    }

    /// 目录路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 放弃自动删除并返回路径：用于失败现场、跨进程子命令等需要留档的场景。
    pub fn keep(mut self) -> PathBuf {
        self.keep = true;
        self.path.clone()
    }
}

impl Deref for TempDir {
    type Target = Path;

    fn deref(&self) -> &Self::Target {
        &self.path
    }
}

impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if self.keep || keep_on_exit() {
            return;
        }
        // 测试失败时也照删；需要现场就设置 TRIT_KEEP_TEMP=1。
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// `TRIT_KEEP_TEMP=1` 时所有 `TempDir` 都不删，便于排查。
fn keep_on_exit() -> bool {
    static KEEP: OnceLock<bool> = OnceLock::new();
    *KEEP.get_or_init(|| {
        env::var("TRIT_KEEP_TEMP")
            .map(|value| !value.is_empty() && value != "0")
            .unwrap_or(false)
    })
}

/// 一个可自动删除的临时文件路径（创建时只占位，不落文件）。
///
/// 用于 trace / JSONL 这类单文件产物；`Drop` 删除文件，`keep` 放弃删除。
#[derive(Debug)]
pub struct TempFile {
    path: PathBuf,
    keep: bool,
}

impl TempFile {
    /// 生成 `<trit-{prefix}-{pid}-{n}-{nanos}>.<extension>`；不创建文件。
    pub fn new(prefix: &str, extension: &str) -> io::Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let file_name = if extension.is_empty() {
            format!("trit-{prefix}-{}-{sequence}-{nanos}", process::id())
        } else {
            format!(
                "trit-{prefix}-{}-{sequence}-{nanos}.{extension}",
                process::id()
            )
        };
        Ok(Self {
            path: env::temp_dir().join(file_name),
            keep: false,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn keep(mut self) -> PathBuf {
        self.keep = true;
        self.path.clone()
    }
}

impl Deref for TempFile {
    type Target = Path;

    fn deref(&self) -> &Self::Target {
        &self.path
    }
}

impl AsRef<Path> for TempFile {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if self.keep || keep_on_exit() {
            return;
        }
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_the_directory() {
        let path = {
            let dir = TempDir::new("selftest-drop").unwrap();
            let path = dir.path().to_path_buf();
            fs::write(dir.join("file.txt"), b"x").unwrap();
            assert!(path.exists());
            path
        };
        assert!(!path.exists(), "TempDir 离开作用域后应删除目录");
    }

    #[test]
    fn keep_leaves_the_directory() {
        let path = {
            let dir = TempDir::new("selftest-keep").unwrap();
            dir.keep()
        };
        assert!(path.exists(), "keep 应保留目录");
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn names_are_unique() {
        let first = TempDir::new("selftest-unique").unwrap();
        let second = TempDir::new("selftest-unique").unwrap();
        assert_ne!(first.path(), second.path());
    }

    #[test]
    fn temp_file_is_removed_on_drop() {
        let path = {
            let file = TempFile::new("selftest-file", "jsonl").unwrap();
            fs::write(file.path(), b"{}").unwrap();
            file.path().to_path_buf()
        };
        assert!(!path.exists(), "TempFile 离开作用域后应删除文件");
    }

    #[test]
    fn temp_file_keep_preserves_it() {
        let file = TempFile::new("selftest-file-keep", "jsonl").unwrap();
        fs::write(file.path(), b"{}").unwrap();
        let path = file.keep();
        assert!(path.exists());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn paths_live_under_the_process_temp_dir_with_the_trit_prefix() {
        let dir = TempDir::new("selftest-layout").unwrap();
        assert!(dir.path().starts_with(env::temp_dir()));
        let name = dir
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(name.starts_with("trit-selftest-layout-"), "{name}");
        assert!(name.contains(&process::id().to_string()), "{name}");

        let file = TempFile::new("selftest-layout", "jsonl").unwrap();
        assert!(file.path().starts_with(env::temp_dir()));
        assert!(file.path().to_string_lossy().ends_with(".jsonl"));
    }

    #[test]
    fn deref_and_as_ref_expose_the_same_path() {
        let dir = TempDir::new("selftest-deref").unwrap();
        assert_eq!(dir.path(), dir.as_ref());
        assert_eq!(dir.path(), &*dir);

        let file = TempFile::new("selftest-deref", "tmp").unwrap();
        assert_eq!(file.path(), file.as_ref());
        assert_eq!(file.path(), &*file);
    }

    #[test]
    fn nested_files_are_removed_recursively() {
        let path = {
            let dir = TempDir::new("selftest-nested").unwrap();
            let nested = dir.join("a/b/c");
            fs::create_dir_all(&nested).unwrap();
            fs::write(nested.join("leaf.bin"), b"x").unwrap();
            dir.path().to_path_buf()
        };
        assert!(!path.exists(), "嵌套内容应随目录一起删除");
    }

    #[test]
    fn temp_file_placeholder_is_not_created() {
        let file = TempFile::new("selftest-placeholder", "jsonl").unwrap();
        assert!(!file.path().exists(), "TempFile::new 只占位，不落文件");
    }

    #[test]
    fn empty_extension_leaves_no_trailing_dot() {
        let file = TempFile::new("selftest-noext", "").unwrap();
        let name = file
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(!name.ends_with('.'), "{name}");
        assert!(name.starts_with("trit-selftest-noext-"), "{name}");
    }
}
