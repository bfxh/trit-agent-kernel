//! `trit-host session-auto` 的进程级回归：扫描 → 截断 → dry-run / apply。

mod cli_support;
use cli_support::done_session as finish_session;
use cli_support::open_session;
use cli_support::session_dir as temp_dir;
use std::fs;
use std::path::Path;
use std::process::Command;

fn run(root: &Path, extra: &[&str]) -> serde_json::Value {
    cli_support::run_json_at_root(root, "session-auto", extra)
}

#[test]
fn dry_run_lists_resume_items_without_writing() {
    let dir = temp_dir("dry");
    open_session(&dir.join("alpha.jsonl"), "alpha work");
    open_session(&dir.join("beta.jsonl"), "beta work");

    let report = run(&dir, &[]);
    assert_eq!(report["dry_run"], true);
    assert_eq!(report["schema"], 1);
    let items = report["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let mut sources: Vec<_> = items
        .iter()
        .map(|item| item["source_session"].as_str().unwrap().to_owned())
        .collect();
    sources.sort();
    assert_eq!(sources, vec!["alpha", "beta"]);
    for item in items {
        assert_eq!(item["action"], "create_session");
        assert_eq!(item["applied"], false);
        let target = item["target_path"].as_str().unwrap();
        assert!(target.ends_with(".resume.jsonl"), "{target}");
        assert!(
            !Path::new(target).exists(),
            "dry-run must not create {target}"
        );
    }
}

#[test]
fn apply_writes_one_resume_session_per_task() {
    let dir = temp_dir("apply");
    open_session(&dir.join("alpha.jsonl"), "alpha work");
    open_session(&dir.join("beta.jsonl"), "beta work");

    let report = run(&dir, &["--apply"]);
    assert_eq!(report["dry_run"], false);
    let items = report["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    for item in items {
        assert_eq!(item["applied"], true);
        let target = Path::new(item["target_path"].as_str().unwrap());
        assert!(target.exists(), "{} missing", target.display());
        let text = fs::read_to_string(target).unwrap();
        let record: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(record["event"]["type"], "turn_started");
        assert_eq!(
            record["event"]["objective"],
            format!("resume {}", item["source_session"].as_str().unwrap())
        );
        assert_eq!(record["event"]["task"], item["task"]);
        assert_eq!(record["event"]["max_steps"], 16);
    }
}

#[test]
fn max_items_truncates_and_zero_means_unlimited() {
    let dir = temp_dir("limit");
    for name in ["one", "two", "three"] {
        open_session(&dir.join(format!("{name}.jsonl")), name);
    }

    let one = run(&dir, &["--max-items", "1"]);
    assert_eq!(one["items"].as_array().unwrap().len(), 1);

    let none = run(&dir, &["--max-items", "0"]);
    assert_eq!(none["items"].as_array().unwrap().len(), 3);

    let default = run(&dir, &[]);
    assert_eq!(default["items"].as_array().unwrap().len(), 3);
}

#[test]
fn finished_sessions_are_not_selected() {
    let dir = temp_dir("finished");
    finish_session(&dir.join("done.jsonl"), "done");
    let report = run(&dir, &["--apply"]);
    assert!(report["items"].as_array().unwrap().is_empty());
    assert!(!dir.join("done.resume.jsonl").exists());
}

#[test]
fn existing_target_rolls_to_next_suffix_without_overwriting() {
    let dir = temp_dir("blocked");
    open_session(&dir.join("alpha.jsonl"), "alpha");
    let target = dir.join("alpha.resume.jsonl");
    fs::write(&target, "sentinel").unwrap();

    let report = run(&dir, &["--apply"]);
    let items = report["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    // 目标被占用时派发器换一个后缀，而不是覆盖或标记 blocked。
    assert_eq!(items[0]["action"], "create_session");
    assert_eq!(items[0]["applied"], true);
    let chosen = items[0]["target_path"].as_str().unwrap();
    assert!(chosen.ends_with("alpha.resume.1.jsonl"), "{chosen}");
    assert_eq!(fs::read_to_string(&target).unwrap(), "sentinel");
}

#[test]
fn empty_root_reports_empty_plan() {
    let dir = temp_dir("empty");
    let report = run(&dir, &[]);
    assert_eq!(report["dry_run"], true);
    assert!(report["items"].as_array().unwrap().is_empty());
    assert!(report["skipped"].as_array().unwrap().is_empty());
}

#[test]
fn cache_round_trips_between_runs() {
    let dir = temp_dir("cache");
    open_session(&dir.join("alpha.jsonl"), "alpha");
    let cache = dir.join("scan-cache.json");

    let first = run(&dir, &["--cache", cache.to_str().unwrap()]);
    assert!(cache.exists());
    let second = run(&dir, &["--cache", cache.to_str().unwrap()]);
    assert_eq!(first, second);
}

#[test]
fn unknown_arguments_and_bad_limits_fail_closed() {
    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args(["session-auto", "--nope"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unknown session-auto argument"));

    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args(["session-auto", "--root", ".", "--max-items", "many"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("--max-items must be a non-negative integer")
    );
}
