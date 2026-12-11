//! agent-eval 进程级测试的共用脚手架：临时工作目录与写文件。
//!
//! `agent_eval_cli` 与 `agent_eval_trace` 都真起子进程；之前各自抄了一份
//! `temp_dir` / `write`，现在统一到这里，避免两条测试链的行为漂移。

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("系统时钟应晚于纪元")
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "trit-agent-eval-{tag}-{}-{nanos}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

pub fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, text).unwrap();
}
