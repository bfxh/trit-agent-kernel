//! `trit-host session-callback` 的进程级回归：dry-run、apply、幂等。

mod cli_support;
use cli_support::done_session;
use cli_support::session_dir as temp_dir;
use std::fs;
use std::path::Path;
use std::process::Command;

fn run(root: &Path, extra: &[&str]) -> serde_json::Value {
    cli_support::run_json_at_root(root, "session-callback", extra)
}

#[test]
fn dry_run_then_apply_then_idempotent() {
    let dir = temp_dir("callback");
    done_session(&dir.join("parent.jsonl"), "parent");
    let child = dir.join("child.jsonl");
    done_session(&child, "child work");
    let mut meta_path = child.as_os_str().to_os_string();
    meta_path.push(".meta");
    fs::write(meta_path, r#"{"id":"child","parent":"parent"}"#).unwrap();

    let dry = run(&dir, &[]);
    assert_eq!(dry["items"].as_array().unwrap().len(), 1);
    assert_eq!(dry["items"][0]["status"], "completed");
    assert_eq!(dry["items"][0]["written"], false);
    assert!(!dir.join("delegations.jsonl").exists());

    let applied = run(&dir, &["--apply"]);
    assert_eq!(applied["items"][0]["written"], true);
    let target = dir.join("delegations.jsonl");
    assert!(target.exists());
    assert_eq!(fs::read_to_string(&target).unwrap().lines().count(), 1);

    let again = run(&dir, &["--apply"]);
    assert_eq!(again["items"][0]["written"], false);
    assert!(again["skipped"].as_array().unwrap().iter().any(|line| {
        line.as_str()
            .unwrap_or_default()
            .contains("already recorded")
    }));
    assert_eq!(fs::read_to_string(&target).unwrap().lines().count(), 1);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn child_without_parent_link_is_skipped() {
    let dir = temp_dir("orphan");
    done_session(&dir.join("child.jsonl"), "child");
    let report = run(&dir, &["--apply"]);
    assert!(report["items"].as_array().unwrap().is_empty());
    assert!(!dir.join("delegations.jsonl").exists());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn unknown_arguments_fail_closed() {
    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args(["session-callback", "--nope"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unknown session-callback argument"),
        "{stderr}"
    );
}
