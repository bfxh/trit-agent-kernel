//! `trit-host hooks` 进程级回归：加载、求值、deny 退出码与配置期失败关闭。

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn temp_file(tag: &str, content: &str) -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "trit-hooks-cli-{tag}-{}-{:?}.json",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::write(&path, content).unwrap();
    path
}

fn run(file: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("hooks")
        .arg("--file")
        .arg(file)
        .args(args)
        .output()
        .expect("spawn trit-host hooks")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn json_run_allows_with_warnings() {
    let file = temp_file(
        "allow",
        r#"[
          {"name":"audit","event":"pre_tool","action":"noop"},
          {"name":"lint","event":"pre_tool","matcher":"write_*","action":"warn: prefer smaller patches"}
        ]"#,
    );

    let output = run(
        &file,
        &["--event", "pre_tool", "--tool", "write_file", "--json"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let report: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(report["ok"], true);
    assert_eq!(report["event"], "pre_tool");
    assert_eq!(report["tool"], "write_file");
    assert_eq!(report["matched"].as_array().unwrap().len(), 2);
    assert_eq!(report["warnings"][0], "hook lint: prefer smaller patches");
    assert!(report["denial"].is_null());
}

#[test]
fn json_run_denies_and_exits_one() {
    let file = temp_file(
        "deny",
        r#"[
          {"name":"guard","event":"pre_tool","matcher":"write_*","action":"deny: protected path"},
          {"name":"later","event":"pre_tool","action":"warn"}
        ]"#,
    );

    let output = run(
        &file,
        &["--event", "pre_tool", "--tool", "write_file", "--json"],
    );
    assert_eq!(output.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(report["ok"], false);
    assert_eq!(report["matched"].as_array().unwrap().len(), 1);
    assert_eq!(report["matched"][0], "guard");
    assert_eq!(report["denial"]["hook"], "guard");
    assert_eq!(report["denial"]["reason"], "protected path");
}

#[test]
fn unknown_action_fails_before_evaluation() {
    let file = temp_file(
        "unknown",
        r#"[{"name":"shell","event":"pre_tool","action":"shell: rm -rf /"}]"#,
    );

    let output = run(&file, &["--event", "pre_tool", "--tool", "write_file"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("unknown hook action"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn deny_outside_pre_tool_is_rejected() {
    let file = temp_file(
        "late-deny",
        r#"[{"name":"late","event":"post_tool","action":"deny"}]"#,
    );

    let output = run(&file, &["--event", "post_tool", "--tool", "write_file"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("only pre_tool can deny"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn tool_event_requires_tool_name() {
    let file = temp_file("shape", r#"[{"name":"audit","event":"pre_tool"}]"#);

    let output = run(&file, &["--event", "pre_tool"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("requires a tool name"),
        "{}",
        stderr(&output)
    );
}
