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
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

/// 宿主侧构造签名多为 `impl Into<PathBuf>`；缺这条 `AsRef<OsStr>`，
/// `&TempDir` 就进不去，夹具只能到处 `.to_path_buf()` 而把守卫的绑定顺序写散。
impl AsRef<std::ffi::OsStr> for TempDir {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.path.as_os_str()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if self.keep || keep_on_exit() {
            return;
        }
        // 测试失败时也照删；需要现场就设置 TRIT_KEEP_TEMP=1。
        if let Err(error) = remove_dir_with_retry(&self.path) {
            eprintln!("{}", removal_failure("目录", &self.path, &error));
        }
    }
}

/// 删不干净时短促重试一次再放弃。
///
/// 第一次失败往往是别的东西还压着这个目录（工作线程、子进程），几百毫秒后就松了；
/// 重试仍失败说明是硬占用（如进程级句柄缓存），那种情况只能靠调用方先释放。
fn remove_dir_with_retry(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        // 用例自己先删过（比如断言「这个目录该被清掉」）就是正常收尾，不算回收失败。
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(first) => {
            std::thread::sleep(Duration::from_millis(120));
            match fs::remove_dir_all(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(_) => Err(first),
            }
        }
    }
}

/// 回收失败时的点名文案：路径与系统错误码都要在，否则红了也查不到是谁留的。
fn removal_failure(what: &str, path: &Path, error: &io::Error) -> String {
    format!("临时{what}未回收：{}（{error}）", path.display())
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

/// 同 `TempDir`：`Session::open(impl Into<PathBuf>)` 这类签名要吃 `&TempFile`。
impl AsRef<std::ffi::OsStr> for TempFile {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.path.as_os_str()
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if self.keep || keep_on_exit() {
            return;
        }
        if let Err(error) = fs::remove_file(&self.path)
            && error.kind() != io::ErrorKind::NotFound
        {
            eprintln!("{}", removal_failure("文件", &self.path, &error));
        }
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
        let as_path: &Path = dir.as_ref();
        assert_eq!(dir.path(), as_path);
        assert_eq!(dir.path(), &*dir);
        // 夹具里大量签名是 `impl Into<PathBuf>`：缺 AsRef<OsStr> 时这条进不去，
        // 用例只能到处 .to_path_buf()，守卫的绑定顺序就被写散。
        assert_eq!(PathBuf::from(as_path), PathBuf::from(&dir));

        let file = TempFile::new("selftest-deref", "tmp").unwrap();
        let as_path: &Path = file.as_ref();
        assert_eq!(file.path(), as_path);
        assert_eq!(file.path(), &*file);
        assert_eq!(PathBuf::from(as_path), PathBuf::from(&file));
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

    #[test]
    fn already_removed_directory_is_not_reported_as_failure() {
        // 用例自己先删过（例如断言「这个目录该被清掉」）是正常收尾，
        // 守卫不许把它报成回收失败——否则真实失败会被这层噪音盖过去。
        let dir = TempDir::new("selftest-missing").unwrap();
        let path = dir.path().to_path_buf();
        fs::remove_dir_all(&path).unwrap();
        remove_dir_with_retry(&path).unwrap();
    }

    #[test]
    fn removal_failure_names_the_path_and_the_os_error() {
        // 文案本身也是契约：只有"没删掉"四个字等于没报——要能按名字找回是哪个夹具留的。
        let error = io::Error::from_raw_os_error(32);
        let text = removal_failure(
            "目录",
            Path::new("/tmp/trit-host-fleet-runner-ws-1"),
            &error,
        );
        assert!(text.contains("trit-host-fleet-runner-ws-1"), "{text}");
        assert!(text.contains("未回收"), "{text}");
        assert!(text.contains("32"), "{text}");
    }

    #[test]
    fn both_drops_report_instead_of_swallowing() {
        // 接线断言：本机造不出「稳定删不掉」的目录（实测：只读子项、开着的子文件句柄
        // 都挡不住 std 的 remove_dir_all，它在 Windows 上走 POSIX disposition 还会清只读位），
        // 所以这里盯代码而不是赌时序——真正「删不掉」的形态（目录自身被开句柄）由
        // crates/trit-host/tests/workspace_handle.rs 钉。
        // 锚点按 token 拆着认（"impl " 后面紧跟以 Drop 结尾的名字再跟 for）：写成整串字面量有两个
        // 毛病——本仓语言门会把它判成英文散文计进棘轮，而且这个测试自己也含那串字面量，数出来 4 条
        // 而不是 2 条（实测）。拆开后顺带把「实现少了一条」也变成拦得住的事。
        let src = include_str!("lib.rs");
        let bodies: Vec<&str> = src
            .split("impl ")
            .filter(|block| {
                let mut words = block.split_whitespace();
                matches!(words.next(), Some(head) if head.ends_with("Drop"))
                    && words.next() == Some("for")
            })
            .filter_map(|block| block.split("fn drop(").nth(1))
            .map(|body| body.split("\n}\n").next().unwrap_or(""))
            .collect();
        assert_eq!(bodies.len(), 2, "TempDir 与 TempFile 各应有一条 Drop 实现");
        for body in bodies {
            assert!(
                body.contains("removal_failure(") && body.contains("eprintln!"),
                "删除失败没点名到 stderr：{body}"
            );
            assert!(
                !body.contains("let _ ="),
                "不许把删除结果丢给 `let _ =`：失败要点名（路径 + os error）",
            );
        }
    }
}
