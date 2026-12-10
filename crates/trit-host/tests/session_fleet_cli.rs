//! `trit-host session-fleet` 的进程级回归：依赖分层、workers 上限、循环报告。

mod cli_support;
use cli_support::open_session;
use cli_support::session_dir as temp_dir;
use std::fs;
use std::path::Path;

fn run(root: &Path, extra: &[&str]) -> serde_json::Value {
    cli_support::run_json_at_root(root, "session-fleet", extra)
}

#[test]
fn parent_child_links_become_dependency_layers() {
    let dir = temp_dir("layers");
    open_session(&dir.join("parent.jsonl"), "parent");
    let child = dir.join("child.jsonl");
    open_session(&child, "child");
    let mut meta_path = child.as_os_str().to_os_string();
    meta_path.push(".meta");
    fs::write(meta_path, r#"{"id":"child","parent":"parent"}"#).unwrap();

    let report = run(&dir, &["--workers", "2"]);
    assert_eq!(report["workers"], 2);
    let layers = report["layers"].as_array().unwrap();
    assert_eq!(layers.len(), 2);
    assert_eq!(layers[0][0], "parent");
    assert_eq!(layers[1][0], "child");
    let child_task = report["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["id"] == "child")
        .unwrap();
    assert_eq!(child_task["deps"][0], "parent");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn independent_sessions_share_the_first_layer() {
    let dir = temp_dir("independent");
    open_session(&dir.join("a.jsonl"), "a");
    open_session(&dir.join("b.jsonl"), "b");
    let report = run(&dir, &["--workers", "1"]);
    assert_eq!(report["workers"], 1);
    let layers = report["layers"].as_array().unwrap();
    assert_eq!(layers.len(), 1);
    assert_eq!(layers[0].as_array().unwrap().len(), 2);
    let _ = fs::remove_dir_all(dir);
}
