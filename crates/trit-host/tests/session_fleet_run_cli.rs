//! `trit-host session-fleet-run` 的 dry-run 回归：只打印计划，不启动模型。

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
        "trit-session-fleet-run-cli-{tag}-{}-{nanos}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    path
}

fn open_session(path: &Path, task: &str) {
    let mut log = SessionLog::open(path).unwrap();
    log.append(SessionEvent::TurnStarted {
        task: task.into(),
        objective: "objective".into(),
        max_steps: 2,
    })
    .unwrap();
}

#[test]
fn dry_run_prints_the_fleet_without_calling_a_model() {
    let dir = temp_dir("dry");
    open_session(&dir.join("parent.jsonl"), "parent");
    let child = dir.join("child.jsonl");
    open_session(&child, "child");
    let mut meta_path = child.as_os_str().to_os_string();
    meta_path.push(".meta");
    fs::write(meta_path, r#"{"id":"child","parent":"parent"}"#).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args([
            "session-fleet-run",
            "--root",
            dir.to_str().unwrap(),
            "--workers",
            "2",
            "--max-steps",
            "5",
            "--compact",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["dry_run"], true);
    assert_eq!(report["workers"], 2);
    assert_eq!(report["max_steps"], 5);
    assert_eq!(report["layers"][0][0], "parent");
    assert_eq!(report["layers"][1][0], "child");
    assert!(report["cyclic"].as_array().unwrap().is_empty());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn unknown_arguments_fail_closed() {
    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args(["session-fleet-run", "--nope"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unknown session-fleet-run argument"),
        "{stderr}"
    );
}

#[test]
fn dry_run_reports_skill_scan_without_planning_per_task() {
    let dir = temp_dir("skills-dry");
    open_session(&dir.join("parent.jsonl"), "parent");
    let skills = dir.join("skills");
    fs::create_dir_all(&skills).unwrap();
    fs::write(
        skills.join("SKILL.md"),
        "---\nname: writer\ntriggers: [parent]\ntools: [write_file]\n---\nwriter body\n",
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args([
            "session-fleet-run",
            "--root",
            dir.to_str().unwrap(),
            "--skills-dir",
            skills.to_str().unwrap(),
            "--skill",
            "writer",
            "--compact",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["skills"]["count"], 1);
    assert_eq!(report["skills"]["requested"][0], "writer");
    assert_eq!(report["skills"]["errors"], 0);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn dry_run_reports_per_task_model_routes_and_rejects_unknown_tasks() {
    let dir = temp_dir("model-routes");
    open_session(&dir.join("parent.jsonl"), "parent");
    open_session(&dir.join("child.jsonl"), "child");
    let routes = dir.join("routes.json");
    fs::write(
        &routes,
        r#"{
          "default": {"model": "weak-default"},
          "tasks": {"child": {"provider": "provider.deepseek-chat", "model": "weak-child"}}
        }"#,
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args([
            "session-fleet-run",
            "--root",
            dir.to_str().unwrap(),
            "--model-routes",
            routes.to_str().unwrap(),
            "--compact",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["model_routes"]["default"]["model"], "weak-default");
    assert_eq!(
        report["model_routes"]["tasks"]["child"]["provider"],
        "provider.deepseek-chat"
    );
    assert_eq!(
        report["model_routes"]["tasks"]["child"]["model"],
        "weak-child"
    );

    let bad = dir.join("bad-routes.json");
    fs::write(&bad, r#"{"tasks": {"not-in-fleet": {"model": "weak"}}}"#).unwrap();
    let rejected = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args([
            "session-fleet-run",
            "--root",
            dir.to_str().unwrap(),
            "--model-routes",
            bad.to_str().unwrap(),
            "--compact",
        ])
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert!(
        String::from_utf8_lossy(&rejected.stderr).contains("unknown task id"),
        "{}",
        String::from_utf8_lossy(&rejected.stderr)
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn dry_run_accepts_task_model_and_provider_flags() {
    let dir = temp_dir("model-flags");
    open_session(&dir.join("parent.jsonl"), "parent");
    open_session(&dir.join("child.jsonl"), "child");

    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args([
            "session-fleet-run",
            "--root",
            dir.to_str().unwrap(),
            "--task-model",
            "child=weak-cli",
            "--task-provider",
            "child=provider.deepseek-chat",
            "--compact",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["model_routes"]["tasks"]["child"]["model"],
        "weak-cli"
    );
    assert_eq!(
        report["model_routes"]["tasks"]["child"]["provider"],
        "provider.deepseek-chat"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn explicit_model_does_not_require_provider_model_env() {
    let dir = temp_dir("provider-model-explicit");
    let mut command = Command::new(env!("CARGO_BIN_EXE_trit-host"));
    for key in [
        "TRIT_API_KEY",
        "TRIT_MODEL",
        "TRIT_PROTOCOL",
        "TRIT_BASE_URL",
        "DEEPSEEK_API_KEY",
        "DEEPSEEK_MODEL",
    ] {
        command.env_remove(key);
    }
    command.env("DEEPSEEK_API_KEY", "test-key").args([
        "session-fleet-run",
        "--root",
        dir.to_str().unwrap(),
        "--provider",
        "deepseek",
        "--model",
        "weak-base",
        "--compact",
    ]);
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["provider"], "deepseek");
    assert_eq!(report["model"], "weak-base");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn explicit_model_without_provider_does_not_require_model_env() {
    let dir = temp_dir("implicit-provider-model");
    let mut command = Command::new(env!("CARGO_BIN_EXE_trit-host"));
    for key in [
        "TRIT_API_KEY",
        "TRIT_MODEL",
        "TRIT_PROTOCOL",
        "TRIT_BASE_URL",
        "OPENAI_API_KEY",
        "OPENAI_MODEL",
        "OPENAI_BASE_URL",
    ] {
        command.env_remove(key);
    }
    command.env("OPENAI_API_KEY", "test-key").args([
        "session-fleet-run",
        "--root",
        dir.to_str().unwrap(),
        "--model",
        "weak-base",
        "--compact",
    ]);
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["model"], "weak-base");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn budget_usd_is_echoed_and_validated() {
    let dir = temp_dir("budget-usd");
    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args([
            "session-fleet-run",
            "--root",
            dir.to_str().unwrap(),
            "--budget-usd",
            "2.5",
            "--compact",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["budget_usd"], 2.5);

    let rejected = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args([
            "session-fleet-run",
            "--root",
            dir.to_str().unwrap(),
            "--budget-usd",
            "-1",
        ])
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("--budget-usd"));
    let _ = fs::remove_dir_all(dir);
}
