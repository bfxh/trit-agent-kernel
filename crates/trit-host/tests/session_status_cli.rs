//! `trit-host session-status` 的进程级回归：session JSONL 只读、SQLite 投影可重建、
//! 退出码可判。
//!
//! `0` 最新门链未阻塞，`1` 最新门链阻塞，`2` 参数错误。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use trit_host::{GateChainPhase, SessionEvent, SessionLog};

fn root(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "trit-session-status-{tag}-{}-{nanos}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    path
}

fn event(phase: GateChainPhase, status: &str, exit: i32) -> SessionEvent {
    SessionEvent::GateChain {
        phase,
        status: status.into(),
        exit,
        failed_at: None,
        failures: 0,
        passed: 0,
        blocked: 0,
        unknown: 0,
        skipped: 0,
        report: None,
    }
}

fn run(session: &Path) -> (Option<i32>, Value) {
    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args(["session-status", "--session", session.to_str().unwrap()])
        .output()
        .unwrap();
    (
        output.status.code(),
        serde_json::from_slice(&output.stdout).unwrap(),
    )
}

#[test]
fn session_status_reports_latest_verdict_and_exit_code() {
    let root = root("verdict");
    let path = root.join("session.jsonl");
    let mut log = SessionLog::open(&path).unwrap();
    log.append(event(GateChainPhase::Pre, "passed", 0)).unwrap();

    let (code, value) = run(&path);
    assert_eq!(code, Some(0), "{value}");
    assert_eq!(value["gate_chains"]["blocked"], false);
    assert_eq!(value["gate_chains"]["history"], 1);
    assert_eq!(value["gate_chains"]["latest"]["status"], "passed");

    log.append(event(GateChainPhase::Post, "unaligned", 1))
        .unwrap();
    let (code, value) = run(&path);
    assert_eq!(code, Some(1), "{value}");
    assert_eq!(value["gate_chains"]["blocked"], true);
    assert_eq!(value["gate_chains"]["history"], 2);
    assert_eq!(value["gate_chains"]["latest"]["phase"], "post");
    assert_eq!(value["gate_chains"]["latest"]["status"], "unaligned");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn session_status_creates_projection_and_reuses_it_after_append() {
    let root = root("projection");
    let path = root.join("session.jsonl");
    let index = root.join("session.jsonl.index.db");
    let mut log = SessionLog::open(&path).unwrap();
    log.append(event(GateChainPhase::Pre, "passed", 0)).unwrap();
    drop(log);

    let (code, value) = run(&path);
    assert_eq!(code, Some(0), "{value}");
    assert!(index.is_file(), "session-status must create the projection");
    let summary = trit_host::SessionIndex::open(&index).summary().unwrap();
    assert_eq!(summary.schema, trit_host::INDEX_SCHEMA);
    assert_eq!(summary.gate_chains, 1);

    // 追加后仍然只消费新增段，投影与全量重建一致。
    let mut log = SessionLog::open(&path).unwrap();
    log.append(event(GateChainPhase::Post, "passed", 0))
        .unwrap();
    drop(log);
    let summary = trit_host::SessionIndex::sync(&path, &index).unwrap();
    assert_eq!(summary.gate_chains, 2);
    assert!(
        trit_host::SessionIndex::verify(&path, &index)
            .unwrap()
            .matches
    );

    // 删掉投影后 status 必须能冷启动重建，而不是报错或输出空状态。
    fs::remove_file(&index).unwrap();
    let (code, value) = run(&path);
    assert_eq!(code, Some(0), "{value}");
    assert_eq!(value["gate_chains"]["history"], 2);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn session_status_honors_explicit_db_path() {
    let root = root("db");
    let path = root.join("session.jsonl");
    let custom = root.join("custom-index.db");
    let mut log = SessionLog::open(&path).unwrap();
    log.append(event(GateChainPhase::Post, "unaligned", 1))
        .unwrap();
    drop(log);

    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args([
            "session-status",
            "--session",
            path.to_str().unwrap(),
            "--db",
            custom.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(custom.is_file());
    assert!(!root.join("session.jsonl.index.db").exists());
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["gate_chains"]["latest"]["status"], "unaligned");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn session_status_handles_missing_session_and_bad_args() {
    let root = root("missing");
    let missing = root.join("nope.jsonl");
    let (code, value) = run(&missing);
    // 不存在的 session 视为空日志：没有门链记录，不阻塞。
    assert_eq!(code, Some(0), "{value}");
    assert_eq!(value["gate_chains"]["history"], 0);
    assert_eq!(value["gate_chains"]["latest"], Value::Null);

    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args(["session-status"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("--session is required"),
        "{output:?}"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn session_status_counts_cancelled_turn_without_metrics() {
    let root = root("cancelled");
    let path = root.join("session.jsonl");
    let mut log = SessionLog::open(&path).unwrap();
    log.append(SessionEvent::TurnStarted {
        task: "headless".into(),
        objective: "write a file".into(),
        max_steps: 4,
    })
    .unwrap();
    log.append(SessionEvent::Proposal {
        step: 0,
        tool_calls: 0,
        completion: false,
        usage: Default::default(),
        text: None,
        reasoning: None,
        context: None,
    })
    .unwrap();
    log.append(SessionEvent::TurnCancelled {
        step: 0,
        reason: Some("ctrl-c".into()),
    })
    .unwrap();
    drop(log);

    let (code, value) = run(&path);
    assert_eq!(code, Some(0), "{value}");
    assert_eq!(value["turns"], 1);
    // 取消走错误路径，不产出 TurnOutcome，因此没有 metrics。
    assert_eq!(value["latest_metrics"], Value::Null);
    assert_eq!(value["gate_chains"]["blocked"], false);
    let _ = fs::remove_dir_all(root);
}
