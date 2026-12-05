//! 进程级 CLI 回归共用的脚手架；各测试文件只保留自己的用例与断言。
//!
//! 之前 `commands_cli.rs` 与 `hooks_cli.rs` 各自抄了一份 `temp_file` / `stdout` /
//! `stderr`；新增子命令不再抄第三份，统一走这里。

#![allow(dead_code)]

use std::path::PathBuf;
use std::process::{Command, Output};

/// 写一个带进程与线程标识的临时 JSON 文件，避免并行用例互相覆盖。
pub fn temp_file(tag: &str, content: &str) -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "trit-cli-{tag}-{}-{:?}.json",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::write(&path, content).unwrap();
    path
}

/// 建一个空的临时目录（带进程与线程标识，避免并行用例互相覆盖）。
pub fn temp_dir(tag: &str) -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "trit-cli-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

/// 跑 `trit-host <subcommand> [args...]`（不追加 `--file`，给 `--dir` 之类的用例用）。
pub fn run_subcommand_args(subcommand: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg(subcommand)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("spawn trit-host {subcommand}: {error}"))
}

/// 跑 `trit-host <subcommand> --file <file> [args...]`。
pub fn run_subcommand(subcommand: &str, file: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg(subcommand)
        .arg("--file")
        .arg(file)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("spawn trit-host {subcommand}: {error}"))
}

pub fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

pub fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}
