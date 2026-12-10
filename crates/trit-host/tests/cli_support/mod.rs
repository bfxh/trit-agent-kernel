//! 进程级 CLI 回归共用的脚手架；各测试文件只保留自己的用例与断言。
//!
//! 之前 `commands_cli.rs` 与 `hooks_cli.rs` 各自抄了一份 `temp_file` / `stdout` /
//! `stderr`；新增子命令不再抄第三份，统一走这里。

#![allow(dead_code)]

use std::path::Path;
use std::process::{Command, Output};
use trit_host::{SessionEvent, SessionLog};
use trit_test_support::{TempDir, TempFile};

/// 跑 `trit-host <command> --root <root> --compact [extra...]` 并解析 JSON。
pub fn run_json_at_root(root: &Path, command: &str, extra: &[&str]) -> serde_json::Value {
    let mut args = vec![command, "--root", root.to_str().unwrap(), "--compact"];
    args.extend_from_slice(extra);
    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args(&args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

/// 会话 CLI 回归的临时目录；名字带 `session-` 前缀便于残留清理。
pub fn session_dir(tag: &str) -> TempDir {
    TempDir::new(&format!("session-{tag}")).unwrap()
}

/// 追加一条已开始的轮次，供会话命令的 dry-run/apply 用例使用。
pub fn open_session(path: &Path, task: &str) {
    let mut log = SessionLog::open(path).unwrap();
    log.append(SessionEvent::TurnStarted {
        task: task.into(),
        objective: "objective".into(),
        max_steps: 2,
    })
    .unwrap();
}

/// 追加一条已完成的轮次。
pub fn done_session(path: &Path, task: &str) {
    let mut log = SessionLog::open(path).unwrap();
    log.append(SessionEvent::TurnStarted {
        task: task.into(),
        objective: "objective".into(),
        max_steps: 2,
    })
    .unwrap();
    log.append(SessionEvent::TurnFinished {
        steps: 1,
        complete: true,
        metrics: None,
    })
    .unwrap();
}

/// 写一个临时 JSON 文件；回收由守卫负责（口径见 `docs/TMP-POLICY.md`）。
///
/// 之前这里是 `std::env::temp_dir()` 手拼路径 + 调用方各自 `let _ = remove_dir_all`：
/// 删失败被 `let _` 吞掉，跑一次涨一批。名字仍带 `cli-<tag>` 前缀，残留台账才对得上。
pub fn temp_file(tag: &str, content: &str) -> TempFile {
    let file = TempFile::new(&format!("cli-{tag}"), "json").unwrap();
    std::fs::write(file.path(), content).unwrap();
    file
}

/// 建一个空临时目录，同样由守卫回收。
pub fn temp_dir(tag: &str) -> TempDir {
    TempDir::new(&format!("cli-{tag}")).unwrap()
}

/// 跑 `trit-host <subcommand> [args...]`（不追加 `--file`，给 `--dir` 之类的用例用）。
pub fn run_subcommand_args(subcommand: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg(subcommand)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("启动 trit-host {subcommand} 失败：{error}"))
}

/// 跑 `trit-host <subcommand> --file <file> [args...]`。
pub fn run_subcommand(subcommand: &str, file: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg(subcommand)
        .arg("--file")
        .arg(file)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("启动 trit-host {subcommand} 失败：{error}"))
}

pub fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

pub fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}
