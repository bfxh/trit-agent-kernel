//! `session-archive` CLI：演练不动文件、`--apply` 搬移并写 manifest、失败退出 2。

use std::path::{Path, PathBuf};
use std::process::Command;

fn temp(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "trit-session-archive-cli-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn write_session(root: &Path, name: &str) {
    let mut log = trit_host::SessionLog::open(root.join(name)).unwrap();
    log.append(trit_host::SessionEvent::TurnStarted {
        task: name.into(),
        objective: "o".into(),
        max_steps: 1,
    })
    .unwrap();
    log.append(trit_host::SessionEvent::TurnFinished {
        steps: 1,
        complete: true,
        metrics: None,
    })
    .unwrap();
}

fn run(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn dry_run_apply_and_manifest() {
    let base = temp("dry-run");
    let sessions = base.join("sessions");
    let archive = base.join("archive");
    std::fs::create_dir_all(&sessions).unwrap();
    write_session(&sessions, "a.jsonl");

    let output = run(&[
        "session-archive",
        "--root",
        sessions.to_str().unwrap(),
        "--archive",
        archive.to_str().unwrap(),
        "--keep-days",
        "0",
        "--compact",
    ]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["candidates"].as_array().unwrap().len(), 1);
    assert_eq!(report["moved"].as_array().unwrap().len(), 0);
    assert!(sessions.join("a.jsonl").exists());
    assert!(!archive.join("a.jsonl").exists());

    let output = run(&[
        "session-archive",
        "--root",
        sessions.to_str().unwrap(),
        "--archive",
        archive.to_str().unwrap(),
        "--keep-days",
        "0",
        "--apply",
        "--compact",
    ]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["moved"].as_array().unwrap().len(), 1);
    assert!(!sessions.join("a.jsonl").exists());
    assert!(archive.join("a.jsonl").exists());
    let manifest = std::fs::read_to_string(archive.join("manifest.jsonl")).unwrap();
    assert_eq!(manifest.lines().count(), 1);

    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn apply_moves_meta_sidecar_with_the_session() {
    let base = temp("sidecar");
    let sessions = base.join("sessions");
    let archive = base.join("archive");
    std::fs::create_dir_all(&sessions).unwrap();
    write_session(&sessions, "a.jsonl");
    std::fs::write(
        sessions.join("a.jsonl.meta"),
        r#"{"schema":1,"project":"proj-a"}"#,
    )
    .unwrap();

    let output = run(&[
        "session-archive",
        "--root",
        sessions.to_str().unwrap(),
        "--archive",
        archive.to_str().unwrap(),
        "--keep-days",
        "0",
        "--apply",
        "--compact",
    ]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["moved"].as_array().unwrap().len(), 1);
    assert!(report["candidates"][0]["sidecar"].as_str().is_some());
    assert!(!sessions.join("a.jsonl").exists());
    assert!(!sessions.join("a.jsonl.meta").exists());
    assert!(archive.join("a.jsonl").exists());
    assert!(archive.join("a.jsonl.meta").exists());

    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn summary_only_counts_sessions() {
    let base = temp("summary");
    let sessions = base.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    write_session(&sessions, "a.jsonl");
    write_session(&sessions, "b.jsonl");

    let output = run(&[
        "session-archive",
        "--root",
        sessions.to_str().unwrap(),
        "--compact",
    ]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["summary"]["sessions"], 2);
    assert_eq!(report["summary"]["tasks"], 2);
    assert_eq!(report["candidates"].as_array().unwrap().len(), 0);

    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn apply_without_archive_fails() {
    let base = temp("apply-no-archive");
    let sessions = base.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    write_session(&sessions, "a.jsonl");

    let output = run(&[
        "session-archive",
        "--root",
        sessions.to_str().unwrap(),
        "--apply",
    ]);
    assert_ne!(output.status.code(), Some(0), "{output:?}");
    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn existing_target_is_not_overwritten() {
    let base = temp("overwrite");
    let sessions = base.join("sessions");
    let archive = base.join("archive");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::create_dir_all(&archive).unwrap();
    write_session(&sessions, "a.jsonl");
    std::fs::write(archive.join("a.jsonl"), "occupied").unwrap();

    let output = run(&[
        "session-archive",
        "--root",
        sessions.to_str().unwrap(),
        "--archive",
        archive.to_str().unwrap(),
        "--keep-days",
        "0",
        "--apply",
        "--compact",
    ]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["moved"].as_array().unwrap().len(), 0);
    assert_eq!(report["failures"].as_array().unwrap().len(), 1);
    assert!(sessions.join("a.jsonl").exists());
    assert_eq!(
        std::fs::read_to_string(archive.join("a.jsonl")).unwrap(),
        "occupied"
    );

    let _ = std::fs::remove_dir_all(base);
}
