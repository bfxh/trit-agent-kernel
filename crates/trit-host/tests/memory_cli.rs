//! `trit-host memory` 进程级回归：CRUD、归档、只读无副作用、schema fail-closed。

use std::path::{Path, PathBuf};
use std::process::Command;

fn temp_workspace(tag: &str) -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "trit-memory-cli-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn run(workspace: &Path, args: &[&str]) -> (bool, String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("memory")
        .arg("--workspace")
        .arg(workspace)
        .args(args)
        .output()
        .expect("spawn trit-host memory");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn memory_file(workspace: &Path) -> PathBuf {
    workspace.join(".agent/memory/memory.json")
}

fn archive_file(workspace: &Path) -> PathBuf {
    workspace.join(".agent/memory/memory.archive.jsonl")
}

#[test]
fn add_list_search_round_trip() {
    let workspace = temp_workspace("roundtrip");
    let (ok, _, stderr) = run(
        &workspace,
        &[
            "add",
            "--id",
            "deploy",
            "--text",
            "deploy 到 staging 前跑 cargo test",
            "--tag",
            "ops",
            "--tag",
            "ci",
        ],
    );
    assert!(ok, "{stderr}");
    let (ok, _, stderr) = run(
        &workspace,
        &["add", "--id", "style", "--text", "日志用英文短句"],
    );
    assert!(ok, "{stderr}");

    let (ok, stdout, stderr) = run(&workspace, &["list"]);
    assert!(ok, "{stderr}");
    assert!(stdout.contains("deploy"), "{stdout}");
    assert!(stdout.contains("style"), "{stdout}");

    let (ok, stdout, stderr) = run(&workspace, &["search", "--query", "staging"]);
    assert!(ok, "{stderr}");
    assert!(stdout.contains("deploy"), "{stdout}");
    assert!(!stdout.contains("style"), "无关条目不应命中: {stdout}");
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn update_archives_previous_value_and_remove_archives_again() {
    let workspace = temp_workspace("archive");
    assert!(run(&workspace, &["add", "--id", "note", "--text", "v1"]).0);
    assert!(run(&workspace, &["update", "--id", "note", "--text", "v2"]).0);

    let main = std::fs::read_to_string(memory_file(&workspace)).unwrap();
    assert!(main.contains("\"v2\""), "{main}");
    assert!(main.contains("\"revision\": 2"), "{main}");
    let archive = std::fs::read_to_string(archive_file(&workspace)).unwrap();
    assert!(archive.contains("\"op\":\"update\""), "{archive}");
    assert!(archive.contains("\"v1\""), "{archive}");

    let (ok, _, stderr) = run(&workspace, &["remove", "--id", "note"]);
    assert!(ok, "{stderr}");
    let (ok, stdout, stderr) = run(&workspace, &["list"]);
    assert!(ok, "{stderr}");
    assert!(stdout.contains("memory is empty"), "{stdout}");
    let archive = std::fs::read_to_string(archive_file(&workspace)).unwrap();
    assert_eq!(archive.lines().count(), 2, "{archive}");
    assert!(archive.contains("\"op\":\"remove\""), "{archive}");
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn duplicate_add_and_missing_update_fail_closed() {
    let workspace = temp_workspace("failclosed");
    assert!(run(&workspace, &["add", "--id", "a", "--text", "x"]).0);

    let (ok, _, stderr) = run(&workspace, &["add", "--id", "a", "--text", "y"]);
    assert!(!ok, "重复 add 应失败");
    assert!(stderr.contains("already exists"), "{stderr}");

    let (ok, _, stderr) = run(&workspace, &["update", "--id", "missing", "--text", "y"]);
    assert!(!ok, "update 不存在的 id 应失败");
    assert!(stderr.contains("does not exist"), "{stderr}");
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn read_only_commands_create_nothing() {
    let workspace = temp_workspace("readonly");
    let (ok, stdout, stderr) = run(&workspace, &["list"]);
    assert!(ok, "{stderr}");
    assert!(stdout.contains("memory is empty"), "{stdout}");
    assert!(!workspace.join(".agent").exists(), "list 不应创建 .agent");

    let (ok, _, stderr) = run(&workspace, &["search", "--query", "anything"]);
    assert!(ok, "{stderr}");
    assert!(!workspace.join(".agent").exists(), "search 不应创建 .agent");

    let (ok, stdout, stderr) = run(&workspace, &["archive"]);
    assert!(ok, "{stderr}");
    assert!(stdout.contains("0 lines"), "{stdout}");
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn corrupt_schema_is_rejected_with_reason() {
    let workspace = temp_workspace("schema");
    let path = memory_file(&workspace);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        r#"{"schema":"trit.memory/0","entries":[],"digest":"x"}"#,
    )
    .unwrap();

    let (ok, _, stderr) = run(&workspace, &["list"]);
    assert!(!ok, "未知 schema 必须 fail-closed");
    assert!(stderr.contains("trit.memory/0"), "{stderr}");
    assert!(
        stderr.contains("trit.memory/2"),
        "报错应指出期望 schema: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn json_output_is_machine_readable() {
    let workspace = temp_workspace("json");
    let (ok, stdout, stderr) = run(
        &workspace,
        &[
            "add",
            "--id",
            "s",
            "--text",
            "prod token rotation",
            "--scope",
            "secret",
            "--json",
        ],
    );
    assert!(ok, "{stderr}");
    let added: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(added["revision"], 1);

    let (ok, stdout, stderr) = run(&workspace, &["search", "--query", "token", "--json"]);
    assert!(ok, "{stderr}");
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        report["hits"].as_array().unwrap().len(),
        0,
        "Secret 默认不参与检索"
    );

    let (ok, stdout, stderr) = run(
        &workspace,
        &["search", "--query", "token", "--allow-secret", "--json"],
    );
    assert!(ok, "{stderr}");
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["hits"].as_array().unwrap().len(), 1);
    assert_eq!(report["hits"][0]["entry"]["id"], "s");
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn update_changes_sensitivity_and_list_shows_it() {
    let workspace = temp_workspace("scope");
    assert!(run(&workspace, &["add", "--id", "a", "--text", "plain note"]).0);
    let (ok, _, stderr) = run(
        &workspace,
        &[
            "update",
            "--id",
            "a",
            "--text",
            "hidden note",
            "--scope",
            "secret",
        ],
    );
    assert!(ok, "{stderr}");

    let (ok, stdout, stderr) = run(&workspace, &["list"]);
    assert!(ok, "{stderr}");
    // secret 条目的正文默认不出现在 list 里：只报条数，要看正文得显式 --allow-secret。
    assert!(!stdout.contains("hidden note"), "{stdout}");
    assert!(stdout.contains("已隐藏 1 条 secret 条目"), "{stdout}");

    // 检索默认看不见，显式放行后可见。
    let (_, stdout, _) = run(&workspace, &["search", "--query", "hidden"]);
    assert!(stdout.contains("no memory matched"), "{stdout}");
    let (_, stdout, _) = run(
        &workspace,
        &["search", "--query", "hidden", "--allow-secret"],
    );
    assert!(stdout.contains("hidden note"), "{stdout}");
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn remove_of_a_missing_id_is_reported_but_not_fatal() {
    let workspace = temp_workspace("remove-missing");
    let (ok, stdout, stderr) = run(&workspace, &["remove", "--id", "ghost"]);
    assert!(ok, "{stderr}");
    assert!(stdout.contains("not found"), "{stdout}");
    assert!(!archive_file(&workspace).exists(), "无变更就不该建归档");
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn archive_counts_each_previous_value() {
    let workspace = temp_workspace("archive-count");
    assert!(run(&workspace, &["add", "--id", "a", "--text", "v1"]).0);
    assert!(run(&workspace, &["update", "--id", "a", "--text", "v2"]).0);
    assert!(run(&workspace, &["update", "--id", "a", "--text", "v3"]).0);

    let (ok, stdout, stderr) = run(&workspace, &["archive"]);
    assert!(ok, "{stderr}");
    assert!(stdout.contains("(2 lines)"), "{stdout}");

    let (ok, stdout, stderr) = run(&workspace, &["archive", "--json"]);
    assert!(ok, "{stderr}");
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["lines"], 2);
    assert_eq!(report["revision"], 3);
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn explicit_file_overrides_the_workspace_default() {
    let workspace = temp_workspace("explicit");
    let other = workspace.join("custom/memory.json");
    let other_string = other.to_string_lossy().into_owned();
    let (ok, _, stderr) = run(
        &workspace,
        &[
            "add",
            "--id",
            "a",
            "--text",
            "custom location",
            "--file",
            &other_string,
        ],
    );
    assert!(ok, "{stderr}");
    assert!(other.is_file(), "显式路径应生效");
    assert!(!memory_file(&workspace).exists(), "默认路径不应被创建");
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn blank_text_and_unknown_scope_fail_closed() {
    let workspace = temp_workspace("invalid");
    let (ok, _, stderr) = run(&workspace, &["add", "--id", "a", "--text", "   "]);
    assert!(!ok, "空白文本应被拒绝");
    assert!(stderr.contains("blank text"), "{stderr}");

    let (ok, _, stderr) = run(
        &workspace,
        &["add", "--id", "a", "--text", "x", "--scope", "private"],
    );
    assert!(!ok);
    assert!(stderr.contains("unknown --scope"), "{stderr}");
    assert!(!memory_file(&workspace).exists(), "失败不应留下快照");
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn list_json_is_sorted_and_carries_the_revision() {
    let workspace = temp_workspace("list-json");
    for id in ["c", "a", "b"] {
        assert!(run(&workspace, &["add", "--id", id, "--text", id]).0);
    }
    let (ok, stdout, stderr) = run(&workspace, &["list", "--json"]);
    assert!(ok, "{stderr}");
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["revision"], 3);
    let ids: Vec<&str> = report["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["a", "b", "c"]);
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn limit_bounds_the_number_of_hits() {
    let workspace = temp_workspace("limit");
    for id in ["a", "b", "c"] {
        assert!(run(&workspace, &["add", "--id", id, "--text", "shared token"]).0);
    }
    let (ok, stdout, stderr) = run(
        &workspace,
        &["search", "--query", "shared", "--limit", "2", "--json"],
    );
    assert!(ok, "{stderr}");
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["limit"], 2);
    assert_eq!(report["hits"].as_array().unwrap().len(), 2);
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn put_alias_creates_then_updates() {
    let workspace = temp_workspace("put");
    let (ok, _, stderr) = run(&workspace, &["put", "--id", "a", "--text", "first"]);
    assert!(ok, "put 应能新建: {stderr}");
    let (ok, _, stderr) = run(&workspace, &["put", "--id", "a", "--text", "second"]);
    assert!(ok, "put 应能覆盖: {stderr}");
    let (_, stdout, _) = run(&workspace, &["list"]);
    assert!(stdout.contains("second"), "{stdout}");
    let _ = std::fs::remove_dir_all(&workspace);
}
