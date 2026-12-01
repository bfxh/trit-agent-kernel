//! 记忆工具接线：写入、检索、Secret 过滤与重启持久化。

use std::path::PathBuf;

use trit_host::tools::{LocalTools, WorkspaceConfig};
use trit_host::{ToolExecutor, ToolRequest};

fn temp_root(tag: &str) -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "trit-memory-tools-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn request(tool: &str, call_id: &str, arguments: serde_json::Value) -> ToolRequest {
    ToolRequest {
        call_id: call_id.into(),
        tool: tool.into(),
        read_only: false,
        arguments: Some(arguments),
        ..ToolRequest::default()
    }
}

fn add(id: &str, text: &str, sensitivity: &str) -> ToolRequest {
    request(
        "memory_add",
        id,
        serde_json::json!({"id": id, "text": text, "tags": ["test"], "sensitivity": sensitivity}),
    )
}

#[test]
fn add_search_list_and_reload() {
    let root = temp_root("roundtrip");
    let mut tools = LocalTools::new(WorkspaceConfig {
        root: root.clone(),
        allow_write: true,
        ..WorkspaceConfig::new(&root)
    })
    .unwrap();

    let add = tools.execute(&add("alpha", "rust ownership and borrowing", "internal"));
    assert!(add.unwrap().passed);

    let search = tools
        .execute(&request(
            "memory_search",
            "s1",
            serde_json::json!({"query": "ownership"}),
        ))
        .unwrap();
    let report: serde_json::Value = serde_json::from_str(&search.output).unwrap();
    assert_eq!(report["count"], 1, "{}", search.output);
    assert_eq!(report["hits"][0]["id"], "alpha");

    let list = tools
        .execute(&request("memory_list", "l1", serde_json::json!({})))
        .unwrap();
    let report: serde_json::Value = serde_json::from_str(&list.output).unwrap();
    assert_eq!(report["count"], 1, "{}", list.output);

    drop(tools);
    let mut reopened = LocalTools::new(WorkspaceConfig {
        root: root.clone(),
        allow_write: false,
        ..WorkspaceConfig::new(&root)
    })
    .unwrap();
    let search = reopened
        .execute(&request(
            "memory_search",
            "s2",
            serde_json::json!({"query": "borrowing"}),
        ))
        .unwrap();
    let report: serde_json::Value = serde_json::from_str(&search.output).unwrap();
    assert_eq!(report["count"], 1, "{}", search.output);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn secret_is_hidden_without_explicit_allow() {
    let root = temp_root("secret");
    let mut tools = LocalTools::new(WorkspaceConfig {
        root: root.clone(),
        allow_write: true,
        ..WorkspaceConfig::new(&root)
    })
    .unwrap();
    assert!(
        tools
            .execute(&add("token", "secret deployment token", "secret"))
            .unwrap()
            .passed
    );

    let search = tools
        .execute(&request(
            "memory_search",
            "s1",
            serde_json::json!({"query": "deployment"}),
        ))
        .unwrap();
    let report: serde_json::Value = serde_json::from_str(&search.output).unwrap();
    assert_eq!(report["count"], 0, "{}", search.output);

    let search = tools
        .execute(&request(
            "memory_search",
            "s2",
            serde_json::json!({"query": "deployment", "allow_secret": true}),
        ))
        .unwrap();
    let report: serde_json::Value = serde_json::from_str(&search.output).unwrap();
    assert_eq!(report["count"], 1, "{}", search.output);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn add_requires_allow_write() {
    let root = temp_root("readonly");
    let mut tools = LocalTools::new(WorkspaceConfig::new(&root)).unwrap();
    let outcome = tools
        .execute(&add("alpha", "should not persist", "internal"))
        .unwrap();
    assert!(!outcome.passed, "{}", outcome.output);
    assert!(outcome.output.contains("allow-write"), "{}", outcome.output);
    assert!(!root.join(".agent/memory/memory.json").exists());
    let _ = std::fs::remove_dir_all(&root);
}
