//! `trit-host session-callback-verify` 的进程级对账回归。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use trit_host::{SessionEvent, SessionLog};

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "trit-session-verify-cli-{tag}-{}-{nanos}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    path
}

fn done_session(path: &Path, task: &str) {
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

fn link_child(child: &Path, parent: &str) {
    let mut meta_path = child.as_os_str().to_os_string();
    meta_path.push(".meta");
    fs::write(
        meta_path,
        format!(r#"{{"id":"{}","parent":"{parent}"}}"#, stem(child)),
    )
    .unwrap();
}

fn stem(path: &Path) -> String {
    path.file_stem().unwrap().to_str().unwrap().to_owned()
}

fn run(root: &Path, command: &str, extra: &[&str]) -> serde_json::Value {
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

fn fixture(tag: &str) -> (PathBuf, PathBuf) {
    let dir = temp_dir(tag);
    done_session(&dir.join("parent.jsonl"), "parent");
    let child = dir.join("child.jsonl");
    done_session(&child, "child work");
    link_child(&child, "parent");
    (dir, child)
}

#[test]
fn missing_delegation_is_reported_before_apply() {
    let (dir, child) = fixture("missing");
    let report = run(&dir, "session-callback-verify", &[]);
    assert_eq!(report["schema"], 1);
    let checks = report["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0]["parent"], "parent");
    assert_eq!(checks[0]["child"], "child");
    assert_eq!(checks[0]["verdict"], "missing_delegation");
    assert_eq!(checks[0]["recorded_status"], serde_json::Value::Null);
    assert_eq!(checks[0]["current_status"], "completed");
    assert_eq!(
        checks[0]["current_records"],
        fs::read_to_string(&child).unwrap().lines().count()
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn apply_then_verify_reports_ok() {
    let (dir, _child) = fixture("ok");
    let applied = run(&dir, "session-callback", &["--apply"]);
    assert_eq!(applied["items"][0]["written"], true);

    let report = run(&dir, "session-callback-verify", &[]);
    let checks = report["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0]["verdict"], "ok");
    assert_eq!(checks[0]["recorded_status"], "completed");
    assert_eq!(checks[0]["current_status"], "completed");
    assert_eq!(checks[0]["recorded_records"], checks[0]["current_records"]);
    assert!(
        checks[0]["reason"]
            .as_str()
            .unwrap()
            .contains("record matches")
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn reopened_child_mismatches_recorded_status() {
    let (dir, child) = fixture("mismatch");
    run(&dir, "session-callback", &["--apply"]);

    let mut log = SessionLog::open(&child).unwrap();
    log.append(SessionEvent::TurnStarted {
        task: "child work".into(),
        objective: "again".into(),
        max_steps: 2,
    })
    .unwrap();

    let report = run(&dir, "session-callback-verify", &[]);
    let checks = report["checks"].as_array().unwrap();
    assert_eq!(checks[0]["verdict"], "mismatch");
    assert_eq!(checks[0]["recorded_status"], "completed");
    assert_eq!(checks[0]["current_status"], "incomplete");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn missing_parent_only_warns() {
    let dir = temp_dir("orphan");
    let child = dir.join("child.jsonl");
    done_session(&child, "child");
    link_child(&child, "ghost");

    let report = run(&dir, "session-callback-verify", &[]);
    assert!(report["checks"].as_array().unwrap().is_empty());
    let warnings = report["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|line| line
            .as_str()
            .unwrap_or_default()
            .contains("ghost: parent missing")),
        "{warnings:?}"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cache_option_is_accepted() {
    let (dir, _child) = fixture("cache");
    run(&dir, "session-callback", &["--apply"]);
    let cache = dir.join("verify-cache.json");
    let report = run(
        &dir,
        "session-callback-verify",
        &["--cache", cache.to_str().unwrap()],
    );
    assert_eq!(report["checks"][0]["verdict"], "ok");
    assert!(cache.exists());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn pretty_output_is_default_and_parses() {
    let (dir, _child) = fixture("pretty");
    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args(["session-callback-verify", "--root", dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains('\n'), "pretty output should be multi-line");
    let value: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
    assert_eq!(value["checks"].as_array().unwrap().len(), 1);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn unknown_arguments_fail_closed() {
    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args(["session-callback-verify", "--nope"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("unknown session-callback-verify argument")
    );
}
