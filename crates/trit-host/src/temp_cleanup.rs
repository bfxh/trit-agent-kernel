//! 本地测试临时目录清理（运维工具，不参与回合执行）。
//!
//! 测试与示例把中间产物写进 `std::env::temp_dir()`；有些机器把 `TEMP` 指到大盘
//! （例如 `E:\tmp`），长期累积会撑满磁盘。`sweep` 只处理 `<root>` 的直接子项：
//! 名字带指定前缀、且修改时间早于阈值，才删除；不递归进入不匹配的子项，不跟随
//! 符号链接。

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// 清理参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepOptions {
    /// 扫描根目录，只看它的直接子项。
    pub root: PathBuf,
    /// 条目名前缀；默认 `trit-`。
    pub prefix: String,
    /// 只删除早于该时长的条目；`None` 表示不看时间。
    pub older_than: Option<Duration>,
    /// 只统计不删除。
    pub dry_run: bool,
}

impl SweepOptions {
    /// 默认：`trit-` 前缀、24 小时、真删除。
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            prefix: "trit-".into(),
            older_than: Some(Duration::from_secs(24 * 60 * 60)),
            dry_run: false,
        }
    }

    pub fn with_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = prefix.into();
        self
    }

    pub fn with_older_than(mut self, older_than: Option<Duration>) -> Self {
        self.older_than = older_than;
        self
    }

    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }
}

/// 一次清理的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// 根目录下看到的直接子项总数。
    pub scanned: usize,
    /// 前缀与时间都匹配、准备删除的条目数。
    pub matched: usize,
    /// 实际删除成功数（`dry_run` 时为 0）。
    pub removed: usize,
    /// 读元数据或删除失败的条目数。
    pub failed: usize,
    /// 匹配条目占用的字节数（目录递归统计，符号链接不计）。
    pub bytes: u64,
}

impl SweepReport {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "scanned": self.scanned,
            "matched": self.matched,
            "removed": self.removed,
            "failed": self.failed,
            "bytes": self.bytes,
        })
    }
}

/// 以当前时间扫描并清理。
pub fn sweep(options: &SweepOptions) -> Result<SweepReport, String> {
    sweep_at(options, SystemTime::now())
}

/// 以指定“当前时间”扫描并清理；测试用它把条目判成旧。
pub fn sweep_at(options: &SweepOptions, now: SystemTime) -> Result<SweepReport, String> {
    let entries = fs::read_dir(&options.root)
        .map_err(|error| format!("cannot read {}: {error}", options.root.display()))?;
    let mut report = SweepReport::default();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                report.failed = report.failed.saturating_add(1);
                continue;
            }
        };
        report.scanned = report.scanned.saturating_add(1);
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(&options.prefix) {
            continue;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(_) => {
                report.failed = report.failed.saturating_add(1);
                continue;
            }
        };
        if let Some(limit) = options.older_than {
            let old_enough = metadata
                .modified()
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age >= limit);
            if !old_enough {
                continue;
            }
        }
        report.matched = report.matched.saturating_add(1);
        let path = entry.path();
        let bytes = if metadata.is_dir() {
            directory_bytes(&path)
        } else {
            metadata.len()
        };
        report.bytes = report.bytes.saturating_add(bytes);
        if options.dry_run {
            continue;
        }
        let outcome = if metadata.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        match outcome {
            Ok(()) => report.removed = report.removed.saturating_add(1),
            Err(_) => report.failed = report.failed.saturating_add(1),
        }
    }
    Ok(report)
}

/// 递归统计目录字节数；符号链接不跟随、不计数。
fn directory_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(_) => return 0,
    };
    for entry in entries.flatten() {
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            total = total.saturating_add(directory_bytes(&entry.path()));
        } else if let Ok(metadata) = entry.metadata() {
            total = total.saturating_add(metadata.len());
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::Duration;

    fn scratch(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "trit-sweep-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn write_file(path: &Path, content: &str) {
        let mut file = fs::File::create(path).unwrap();
        file.write_all(content.as_bytes()).unwrap();
    }

    fn age_file(path: &Path, age: Duration) {
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - age).unwrap();
    }

    #[test]
    fn sweep_removes_only_old_prefixed_entries() {
        let root = scratch("prefix");
        write_file(&root.join("trit-old"), "old");
        write_file(&root.join("keep-old"), "keep");
        write_file(&root.join("trit-new"), "new");
        age_file(&root.join("trit-old"), Duration::from_secs(72 * 60 * 60));
        age_file(&root.join("keep-old"), Duration::from_secs(72 * 60 * 60));

        let options =
            SweepOptions::new(&root).with_older_than(Some(Duration::from_secs(24 * 60 * 60)));
        let report = sweep(&options).unwrap();
        assert_eq!(report.scanned, 3);
        assert_eq!(report.matched, 1);
        assert_eq!(report.removed, 1);
        assert_eq!(report.failed, 0);
        assert!(!root.join("trit-old").exists(), "旧前缀条目应被删除");
        assert!(root.join("keep-old").exists(), "前缀不匹配的条目必须保留");
        assert!(root.join("trit-new").exists(), "新条目必须保留");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn dry_run_counts_directories_without_removing_them() {
        let root = scratch("dry");
        let target = root.join("trit-dir");
        fs::create_dir_all(target.join("nested")).unwrap();
        write_file(&target.join("nested/data.bin"), &"x".repeat(64));

        let options = SweepOptions::new(&root).with_dry_run(true);
        let report = sweep_at(
            &options,
            SystemTime::now() + Duration::from_secs(48 * 60 * 60),
        )
        .unwrap();
        assert_eq!(report.matched, 1);
        assert_eq!(report.removed, 0);
        assert!(report.bytes >= 64);
        assert!(target.exists(), "dry-run 不得删除");
        fs::remove_dir_all(root).unwrap();
    }
}
