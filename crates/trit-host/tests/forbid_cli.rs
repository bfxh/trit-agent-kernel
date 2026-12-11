//! `trit-host run --forbid` 的进程级回归：CLI 标志必须真的接到 WorkspaceConfig。
//!
//! 不依赖模型：用 scripted 提案直接发 write_file，观察文件是否落盘与错误文本。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

fn root(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "trit-forbid-cli-{tag}-{}-{nanos}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    path
}

fn write_script(tag: &str, rel: &str) -> PathBuf {
    let file = std::env::temp_dir().join(format!(
        "trit-forbid-script-{tag}-{}-{}.json",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let body = format!(
        r#"[{{"tool_calls":[{{"call_id":"w1","tool":"write_file","read_only":false,"paths":["{rel}"],"content":"y"}}]}}]"#
    );
    fs::write(&file, body).unwrap();
    file
}

fn run(root: &Path, script: &Path, extra: &[&str]) -> Output {
    let mut args = vec![
        "run",
        "--task",
        "x",
        "--workspace",
        root.to_str().unwrap(),
        "--allow-write",
        "--provider",
        "scripted",
        "--script",
        script.to_str().unwrap(),
    ];
    args.extend_from_slice(extra);
    Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args(&args)
        .output()
        .expect("启动 trit-host run")
}

#[test]
fn forbid_flag_blocks_write_and_leaves_no_file() {
    let root = root("blocked");
    let script = write_script("blocked", "blocked/secret.txt");
    let output = run(&root, &script, &["--forbid", "blocked"]);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !root.join("blocked").join("secret.txt").exists(),
        "被 forbid 的写入不能落盘；输出={text}"
    );
    assert!(
        text.contains("forbidden") || text.contains("forbid"),
        "拒绝原因要能看见；输出={text}"
    );
    let _ = fs::remove_dir_all(root);
    let _ = fs::remove_file(script);
}

#[test]
fn same_write_without_forbid_lands() {
    let root = root("allowed");
    let script = write_script("allowed", "blocked/secret.txt");
    let output = run(&root, &script, &[]);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        root.join("blocked").join("secret.txt").exists(),
        "没有 --forbid 时同一发写入应落盘；输出={text}"
    );
    let _ = fs::remove_dir_all(root);
    let _ = fs::remove_file(script);
}
