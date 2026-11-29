//! `temp_cleanup` 的边界行为：前缀匹配、时间阈值、只扫直接子项、dry-run、
//! 计数与 JSON 形状。真实故障来自“TEMP 指到大盘、测试目录长期累积”，
//! 这些用例锁住“只删该删的”。

use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, SystemTime};

use trit_host::temp_cleanup::{SweepOptions, sweep, sweep_at};
use trit_test_support::TempDir;

fn scratch() -> TempDir {
    TempDir::new("sweep").unwrap()
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).unwrap();
    }
    let mut file = fs::File::create(path).unwrap();
    file.write_all(content.as_bytes()).unwrap();
}

/// 造一个“当前时间已过去 hours 小时”的 now，让新条目也算“老”，
/// 避免依赖目录 mtime 的跨平台差异。
fn later(hours: u64) -> SystemTime {
    SystemTime::now() + Duration::from_secs(hours * 60 * 60)
}

#[test]
fn custom_prefix_only_matches_its_own_entries() {
    let root = scratch();
    write_file(&root.path().join("session-old"), "a");
    write_file(&root.path().join("trit-old"), "b");

    let options = SweepOptions::new(root.path()).with_prefix("session-");
    let report = sweep_at(&options, later(48)).unwrap();

    assert_eq!((report.scanned, report.matched, report.removed), (2, 1, 1));
    assert!(!root.path().join("session-old").exists());
    assert!(root.path().join("trit-old").exists(), "前缀不匹配必须保留");
}

#[test]
fn no_age_limit_matches_fresh_entries() {
    let root = scratch();
    write_file(&root.path().join("trit-fresh"), "x");

    let options = SweepOptions::new(root.path()).with_older_than(None);
    let report = sweep(&options).unwrap();

    assert_eq!(report.matched, 1, "None 表示不看时间");
    assert_eq!(report.removed, 1);
    assert!(!root.path().join("trit-fresh").exists());
}

#[test]
fn fresh_entries_survive_the_default_age_limit() {
    let root = scratch();
    write_file(&root.path().join("trit-just-made"), "x");

    let report = sweep(&SweepOptions::new(root.path())).unwrap();

    assert_eq!(report.scanned, 1);
    assert_eq!(report.matched, 0, "默认 24 小时内不得删除");
    assert!(root.path().join("trit-just-made").exists());
}

#[test]
fn nested_entries_are_not_scanned_or_removed() {
    let root = scratch();
    write_file(&root.path().join("keep/trit-inside"), "nested");

    let report = sweep_at(&SweepOptions::new(root.path()), later(72)).unwrap();

    assert_eq!(report.scanned, 1, "只数根目录的直接子项");
    assert_eq!(report.matched, 0);
    assert!(
        root.path().join("keep/trit-inside").exists(),
        "不递归进入前缀不匹配的目录"
    );
}

#[test]
fn matched_directories_are_removed_recursively() {
    let root = scratch();
    write_file(
        &root.path().join("trit-dir/nested/data.bin"),
        &"x".repeat(32),
    );

    let report = sweep_at(&SweepOptions::new(root.path()), later(48)).unwrap();

    assert_eq!((report.matched, report.removed), (1, 1));
    assert!(!root.path().join("trit-dir").exists());
    assert!(root.path().exists(), "根目录本身不得被删");
}

#[test]
fn files_and_directories_are_both_swept() {
    let root = scratch();
    write_file(&root.path().join("trit-file"), "file");
    write_file(&root.path().join("trit-dir/inner"), "dir");

    let report = sweep_at(&SweepOptions::new(root.path()), later(48)).unwrap();

    assert_eq!(report.scanned, 2);
    assert_eq!((report.matched, report.removed, report.failed), (2, 2, 0));
    assert!(!root.path().join("trit-file").exists());
    assert!(!root.path().join("trit-dir").exists());
}

#[test]
fn dry_run_reports_nested_bytes_and_deletes_nothing() {
    let root = scratch();
    write_file(&root.path().join("trit-dir/a.bin"), &"a".repeat(32));
    write_file(&root.path().join("trit-dir/sub/b.bin"), &"b".repeat(48));

    let options = SweepOptions::new(root.path()).with_dry_run(true);
    let report = sweep_at(&options, later(48)).unwrap();

    assert_eq!((report.matched, report.removed, report.failed), (1, 0, 0));
    assert_eq!(report.bytes, 80, "目录按递归文件长度求和");
    assert!(root.path().join("trit-dir/sub/b.bin").exists());
}

#[test]
fn dry_run_counts_a_single_file_length() {
    let root = scratch();
    write_file(&root.path().join("trit-blob"), &"z".repeat(100));

    let options = SweepOptions::new(root.path()).with_dry_run(true);
    let report = sweep_at(&options, later(48)).unwrap();

    assert_eq!(report.bytes, 100);
    assert_eq!(report.removed, 0);
    assert!(root.path().join("trit-blob").exists());
}

#[test]
fn scanned_counts_every_direct_child() {
    let root = scratch();
    write_file(&root.path().join("alpha"), "1");
    write_file(&root.path().join("beta/trit-hidden"), "2");
    write_file(&root.path().join("trit-target"), "3");

    let report = sweep_at(&SweepOptions::new(root.path()), later(48)).unwrap();

    assert_eq!(report.scanned, 3);
    assert_eq!(report.matched, 1);
}

/// 大小写敏感文件系统上两个名字才是两个条目；APFS/NTFS 默认不敏感，
/// 这种平台探测后跳过（前缀是字符串比较，语义已由
/// `name_shorter_than_prefix_is_not_matched` 等用例覆盖）。
#[test]
fn prefix_match_is_case_sensitive_on_case_sensitive_filesystems() {
    let root = scratch();
    let probe = root.path().join("probe-case");
    fs::write(&probe, "probe").unwrap();
    let case_insensitive = root.path().join("PROBE-CASE").exists();
    fs::remove_file(&probe).unwrap();
    if case_insensitive {
        return;
    }

    write_file(&root.path().join("TRIT-old"), "upper");
    write_file(&root.path().join("trit-old"), "lower");

    let report = sweep_at(&SweepOptions::new(root.path()), later(48)).unwrap();

    assert_eq!(report.matched, 1);
    assert!(root.path().join("TRIT-old").exists());
    assert!(!root.path().join("trit-old").exists());
}

#[test]
fn empty_prefix_matches_every_entry_in_dry_run() {
    let root = scratch();
    write_file(&root.path().join("anything"), "1");
    write_file(&root.path().join("other/nested"), "2");

    let options = SweepOptions::new(root.path())
        .with_prefix("")
        .with_dry_run(true);
    let report = sweep_at(&options, later(48)).unwrap();

    assert_eq!(report.scanned, 2);
    assert_eq!(report.matched, 2, "空前缀等价于全部匹配");
    assert_eq!(report.removed, 0);
    assert!(root.path().join("anything").exists());
}

#[test]
fn name_shorter_than_prefix_is_not_matched() {
    let root = scratch();
    write_file(&root.path().join("tri"), "short");

    let report = sweep_at(&SweepOptions::new(root.path()), later(48)).unwrap();

    assert_eq!(report.matched, 0);
    assert!(root.path().join("tri").exists());
}

#[test]
fn name_equal_to_prefix_is_matched() {
    let root = scratch();
    write_file(&root.path().join("trit-"), "exact");

    let report = sweep_at(&SweepOptions::new(root.path()), later(48)).unwrap();

    assert_eq!(report.matched, 1);
    assert!(!root.path().join("trit-").exists());
}

#[test]
fn missing_root_is_an_error_that_names_the_path() {
    let root = scratch();
    let missing = root.path().join("does-not-exist");

    let error = sweep(&SweepOptions::new(&missing)).unwrap_err();

    assert!(error.contains("cannot read"), "{error}");
    assert!(error.contains("does-not-exist"), "{error}");
}

#[test]
fn json_report_exposes_all_counters() {
    let root = scratch();
    write_file(&root.path().join("trit-one"), "1");

    let options = SweepOptions::new(root.path()).with_dry_run(true);
    let json = sweep_at(&options, later(48)).unwrap().to_json();

    assert_eq!(json["scanned"], 1);
    assert_eq!(json["matched"], 1);
    assert_eq!(json["removed"], 0);
    assert_eq!(json["failed"], 0);
    assert_eq!(json["bytes"], 1);
}

#[cfg(unix)]
#[test]
fn symlinked_target_bytes_are_not_counted() {
    let root = scratch();
    write_file(&root.path().join("trit-dir/real.bin"), &"r".repeat(16));
    std::os::unix::fs::symlink(
        root.path().join("trit-dir/real.bin"),
        root.path().join("trit-dir/link.bin"),
    )
    .unwrap();

    let options = SweepOptions::new(root.path()).with_dry_run(true);
    let report = sweep_at(&options, later(48)).unwrap();

    assert_eq!(report.bytes, 16, "符号链接不跟随、不计数");
}
