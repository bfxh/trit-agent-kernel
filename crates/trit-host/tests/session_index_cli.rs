//! `session-index` 与 `SessionIndex` 的进程级回归：丢弃投影后重建必须逐行一致，
//! 现有投影被篡改或缺失时 `--verify` 必须 fail-closed。

mod cli_support;
use cli_support::session_dir as temp_dir;
use std::fs;
use std::path::Path;
use std::process::Command;

use trit_host::SessionEvent;
use trit_host::SessionIndex;
use trit_host::session::SessionLog;

fn build_session(path: &Path) {
    let mut log = SessionLog::open(path).unwrap();
    for turn in 1..=2 {
        log.append(SessionEvent::TurnStarted {
            task: format!("task-{turn}"),
            objective: "index it".into(),
            max_steps: 3,
        })
        .unwrap();
        log.append(SessionEvent::PlanPatched {
            revision: turn as u64,
            task: format!("task-{turn}"),
            operation: "append-step".into(),
        })
        .unwrap();
        log.append(SessionEvent::TurnFinished {
            steps: 1,
            complete: true,
            metrics: None,
        })
        .unwrap();
    }
}

fn session_index(session: &Path, db: &Path, extra: &str) -> (Option<i32>, serde_json::Value) {
    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args([
            "session-index",
            "--session",
            session.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
            extra,
        ])
        .output()
        .unwrap();
    (
        output.status.code(),
        serde_json::from_slice(&output.stdout).unwrap_or(serde_json::Value::Null),
    )
}

fn sample_metrics() -> trit_host::TurnMetrics {
    trit_host::TurnMetrics {
        steps: 1,
        max_steps: 2,
        model_calls: 1,
        tool_calls: 0,
        verified_tools: 0,
        failed_tools: 0,
        in_doubt_tools: 0,
        step_budget_used_bp: 5_000,
        tool_success_bp: None,
        cache_hit_bp: None,
        tokens_total: 10,
        tokens_per_step: 10,
        tokens_per_second: None,
        tokens_estimated: false,
        verification_calls: 0,
        unique_verifications: 0,
        repeated_verifications: 0,
        elapsed_ms: 12,
        completed: true,
    }
}

fn append_bytes(path: &Path, bytes: &[u8]) {
    use std::io::Write;
    let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(bytes).unwrap();
}

#[test]
fn rebuild_is_repeatable_after_deleting_the_database() {
    let dir = temp_dir("repeat");
    let session = dir.join("session.jsonl");
    let db = dir.join("session.index.db");
    build_session(&session);

    let first = SessionIndex::rebuild(&session, &db).unwrap();
    assert!(!first.replaced);
    assert_eq!(first.summary.records, 6);
    assert_eq!(first.summary.turns, 2);
    assert_eq!(first.summary.tool_calls, 0);
    assert_eq!(first.summary.gate_chains, 0);
    assert_eq!(first.summary.last_seq, 6);
    let rows = SessionIndex::open(&db).dump().unwrap();

    // 覆盖已有投影重建：摘要与逐行转储都必须与第一次完全一致。
    let second = SessionIndex::rebuild(&session, &db).unwrap();
    assert!(second.replaced);
    assert_eq!(second.summary, first.summary);
    assert_eq!(SessionIndex::open(&db).dump().unwrap(), rows);

    // 删库后重建走同一条冷启动路径，结果仍然一致。
    fs::remove_file(&db).unwrap();
    let third = SessionIndex::rebuild(&session, &db).unwrap();
    assert!(!third.replaced);
    assert_eq!(third.summary, first.summary);
    assert_eq!(SessionIndex::open(&db).dump().unwrap(), rows);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn verify_detects_tampering_and_missing_projection() {
    let dir = temp_dir("verify");
    let session = dir.join("session.jsonl");
    let db = dir.join("session.index.db");
    build_session(&session);

    SessionIndex::rebuild(&session, &db).unwrap();
    let clean = SessionIndex::verify(&session, &db).unwrap();
    assert!(clean.matches, "{clean:?}");
    assert_eq!(clean.expected, clean.actual.unwrap());

    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute(
        "INSERT INTO records (seq, turn, kind) VALUES (99, 9, 'tampered')",
        [],
    )
    .unwrap();
    drop(conn);
    let tampered = SessionIndex::verify(&session, &db).unwrap();
    assert!(!tampered.matches, "{tampered:?}");

    fs::remove_file(&db).unwrap();
    let missing = SessionIndex::verify(&session, &db).unwrap();
    assert!(!missing.matches);
    assert!(missing.actual.is_none());
    assert!(missing.detail.contains("missing"), "{missing:?}");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn sync_consumes_appends_and_matches_full_rebuild() {
    let dir = temp_dir("sync");
    let session = dir.join("session.jsonl");
    let db = dir.join("session.index.db");
    build_session(&session);

    // 投影不存在时 sync 必须先冷启动建库，而不是报错。
    let first = SessionIndex::sync(&session, &db).unwrap();
    assert_eq!(first.records, 6);
    assert_eq!(first.turns, 2);

    let mut log = SessionLog::open(&session).unwrap();
    log.append(SessionEvent::GateChain {
        phase: trit_host::GateChainPhase::Post,
        status: "passed".into(),
        exit: 0,
        failed_at: None,
        failures: 0,
        passed: 0,
        blocked: 0,
        unknown: 0,
        skipped: 0,
        report: None,
    })
    .unwrap();
    log.append(SessionEvent::TurnStarted {
        task: "task-3".into(),
        objective: "append after projection".into(),
        max_steps: 3,
    })
    .unwrap();
    log.append(SessionEvent::TurnFinished {
        steps: 1,
        complete: true,
        metrics: Some(sample_metrics()),
    })
    .unwrap();
    drop(log);

    let second = SessionIndex::sync(&session, &db).unwrap();
    assert_eq!(second.records, 9);
    assert_eq!(second.turns, 3);
    assert_eq!(second.gate_chains, 1);
    assert_eq!(second.last_seq, 9);
    let status = SessionIndex::open(&db).status().unwrap();
    assert_eq!(status.turns, 3);
    assert_eq!(status.gate_chains, 1);
    assert_eq!(status.latest_metrics.unwrap().tokens_total, 10);
    assert_eq!(status.latest_gate.unwrap().status, "passed");
    assert!(!status.blocked);

    // 增量结果必须与“从头重建”逐行一致。
    let verified = SessionIndex::verify(&session, &db).unwrap();
    assert!(verified.matches, "{verified:?}");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn sync_ignores_a_trailing_partial_record_until_it_is_complete() {
    let dir = temp_dir("partial");
    let session = dir.join("session.jsonl");
    let db = dir.join("session.index.db");
    build_session(&session);
    SessionIndex::sync(&session, &db).unwrap();

    let partial = r#"{"schema":1,"seq":7,"event":{"type":"turn_started","task":"torn""#;
    append_bytes(&session, partial.as_bytes());
    let before = SessionIndex::sync(&session, &db).unwrap();
    assert_eq!(before.records, 6);
    assert_eq!(before.last_seq, 6);

    append_bytes(&session, b",\"objective\":\"finish\",\"max_steps\":2}}\n");
    let after = SessionIndex::sync(&session, &db).unwrap();
    assert_eq!(after.records, 7);
    assert_eq!(after.turns, 3);
    let verified = SessionIndex::verify(&session, &db).unwrap();
    assert!(verified.matches, "{verified:?}");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cli_rebuild_and_verify_cover_the_projection_lifecycle() {
    let dir = temp_dir("cli");
    let session = dir.join("session.jsonl");
    let db = dir.join("session.index.db");
    build_session(&session);

    let (code, report) = session_index(&session, &db, "--rebuild");
    assert_eq!(code, Some(0), "{report}");
    assert_eq!(report["replaced"], false);
    assert_eq!(report["summary"]["records"], 6);
    assert_eq!(report["summary"]["turns"], 2);

    let (code, report) = session_index(&session, &db, "--verify");
    assert_eq!(code, Some(0), "{report}");
    assert_eq!(report["matches"], true);

    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute(
        "INSERT INTO records (seq, turn, kind) VALUES (99, 9, 'tampered')",
        [],
    )
    .unwrap();
    drop(conn);
    let (code, report) = session_index(&session, &db, "--verify");
    assert_eq!(code, Some(1), "{report}");
    assert_eq!(report["matches"], false);
    let _ = fs::remove_dir_all(dir);
}
