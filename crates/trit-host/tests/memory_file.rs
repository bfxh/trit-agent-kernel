//! 记忆持久化：版本化快照、归档审计、原子替换与损坏文件 fail-closed。
//!
//! 这些用例只碰磁盘，不涉及 CLI；进程级行为在 `memory_cli.rs`。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use trit_host::{
    AgentError, MEMORY_PATH, MEMORY_SCHEMA, MemoryEntry, MemoryFile, Sensitivity, snapshot_digest,
};

static SEQ: AtomicUsize = AtomicUsize::new(0);

fn temp_path(tag: &str) -> PathBuf {
    let seq = SEQ.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!(
        "trit-memory-file-{tag}-{}-{seq}.json",
        std::process::id()
    ))
}

fn entry(id: &str, text: &str) -> MemoryEntry {
    MemoryEntry {
        id: id.into(),
        text: text.into(),
        tags: Vec::new(),
        sensitivity: Sensitivity::Public,
    }
}

/// 带正确摘要的快照 JSON；摘要覆盖 `revision` + `entries`。
fn snapshot(revision: u64, entries: serde_json::Value) -> String {
    let entries: Vec<MemoryEntry> = serde_json::from_value(entries).unwrap();
    let digest = snapshot_digest(revision, &entries).unwrap();
    serde_json::json!({
        "schema": MEMORY_SCHEMA,
        "revision": revision,
        "entries": entries,
        "digest": digest,
    })
    .to_string()
}

fn cleanup(path: &Path) {
    let _ = fs::remove_file(path);
    let _ = fs::remove_file(path.with_extension("archive.jsonl"));
}

#[test]
fn constants_match_documented_contract() {
    assert_eq!(MEMORY_SCHEMA, "trit.memory/2");
    assert_eq!(MEMORY_PATH, ".agent/memory/memory.json");
}

#[test]
fn missing_file_is_an_empty_library() {
    let path = temp_path("missing");
    let file = MemoryFile::load(&path).unwrap();
    assert_eq!(file.revision(), 0);
    assert_eq!(file.len(), 0);
    assert!(file.is_empty());
    assert_eq!(file.path(), path.as_path());
    // load 只读，不会顺手把目录建出来。
    assert!(!path.exists());
}

#[test]
fn blank_and_whitespace_only_files_are_empty() {
    for (tag, body) in [("empty", ""), ("spaces", "   \n\t\n")] {
        let path = temp_path(tag);
        fs::write(&path, body).unwrap();
        let file = MemoryFile::load(&path).unwrap();
        assert_eq!(file.len(), 0, "{tag}");
        assert_eq!(file.revision(), 0, "{tag}");
        cleanup(&path);
    }
}

#[test]
fn malformed_json_is_rejected_with_the_path() {
    let path = temp_path("badjson");
    fs::write(&path, "{not json").unwrap();
    let error = MemoryFile::load(&path).unwrap_err();
    assert!(matches!(error, AgentError::Memory { .. }), "{error:?}");
    let message = error.to_string();
    assert!(message.contains("parse"), "{message}");
    cleanup(&path);
}

#[test]
fn duplicate_ids_inside_snapshot_fail_closed() {
    let path = temp_path("dupids");
    fs::write(
        &path,
        snapshot(
            2,
            serde_json::json!([{"id":"a","text":"one"},{"id":"a","text":"two"}]),
        ),
    )
    .unwrap();
    let error = MemoryFile::load(&path).unwrap_err();
    assert!(error.to_string().contains("duplicate memory a"), "{error}");
    cleanup(&path);
}

#[test]
fn snapshot_with_blank_id_or_text_fails_closed() {
    for (tag, entries, needle) in [
        (
            "blankid",
            serde_json::json!([{"id":" ","text":"x"}]),
            "memory id is blank",
        ),
        (
            "blanktext",
            serde_json::json!([{"id":"a","text":"  "}]),
            "blank text",
        ),
    ] {
        let path = temp_path(tag);
        fs::write(&path, snapshot(0, entries)).unwrap();
        let error = MemoryFile::load(&path).unwrap_err();
        assert!(error.to_string().contains(needle), "{tag}: {error}");
        cleanup(&path);
    }
}

#[test]
fn revision_is_continuous_across_reloads() {
    let path = temp_path("revision");
    let mut file = MemoryFile::load(&path).unwrap();
    assert_eq!(file.put(entry("a", "one")).unwrap(), 1);
    assert_eq!(file.put(entry("b", "two")).unwrap(), 2);
    file.save().unwrap();
    drop(file);

    let mut file = MemoryFile::load(&path).unwrap();
    assert_eq!(file.revision(), 2);
    assert_eq!(file.put(entry("c", "three")).unwrap(), 3);
    file.save().unwrap();
    drop(file);

    let file = MemoryFile::load(&path).unwrap();
    assert_eq!(file.revision(), 3);
    assert_eq!(file.len(), 3);
    cleanup(&path);
}

#[test]
fn put_of_a_new_entry_archives_nothing() {
    let path = temp_path("new-no-archive");
    let mut file = MemoryFile::load(&path).unwrap();
    file.put(entry("a", "fresh")).unwrap();
    file.save().unwrap();
    assert_eq!(file.archive_len().unwrap(), 0);
    assert!(!file.archive_path().exists());
    cleanup(&path);
}

#[test]
fn repeated_updates_append_one_line_each() {
    let path = temp_path("append");
    let mut file = MemoryFile::load(&path).unwrap();
    file.put(entry("a", "v1")).unwrap();
    file.put(entry("a", "v2")).unwrap();
    file.put(entry("a", "v3")).unwrap();
    file.save().unwrap();
    assert_eq!(file.archive_len().unwrap(), 2);
    assert_eq!(file.revision(), 3);

    // 归档是只追加：再保存一次不会重写历史。
    file.save().unwrap();
    assert_eq!(file.archive_len().unwrap(), 2);

    file.put(entry("a", "v4")).unwrap();
    file.save().unwrap();
    assert_eq!(file.archive_len().unwrap(), 3);

    let archive = fs::read_to_string(file.archive_path()).unwrap();
    let lines: Vec<&str> = archive.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(lines.len(), 3);
    assert!(archive.contains("\"v1\""), "{archive}");
    assert!(archive.contains("\"v2\""), "{archive}");
    assert!(archive.contains("\"v3\""), "{archive}");
    cleanup(&path);
}

#[test]
fn remove_missing_id_does_not_bump_revision() {
    let path = temp_path("remove-missing");
    let mut file = MemoryFile::load(&path).unwrap();
    assert_eq!(file.remove("ghost").unwrap(), None);
    assert_eq!(file.revision(), 0);
    file.save().unwrap();
    assert_eq!(file.archive_len().unwrap(), 0);
    cleanup(&path);
}

#[test]
fn remove_then_readd_reuses_the_id_at_a_new_revision() {
    let path = temp_path("readd");
    let mut file = MemoryFile::load(&path).unwrap();
    file.put(entry("a", "v1")).unwrap();
    assert_eq!(file.remove("a").unwrap(), Some(2));
    assert_eq!(file.put(entry("a", "v2")).unwrap(), 3);
    file.save().unwrap();

    let reloaded = MemoryFile::load(&path).unwrap();
    assert_eq!(reloaded.get("a").unwrap().text, "v2");
    assert_eq!(reloaded.revision(), 3);
    // 删除留下 remove 记录；重新插入没有旧值可归档。
    assert_eq!(reloaded.archive_len().unwrap(), 1);
    let archive = fs::read_to_string(reloaded.archive_path()).unwrap();
    assert!(archive.contains("\"op\":\"remove\""), "{archive}");
    assert!(archive.contains("\"v1\""), "{archive}");
    assert!(!archive.contains("\"op\":\"update\""), "{archive}");
    cleanup(&path);
}

#[test]
fn snapshot_entries_are_sorted_by_id() {
    let path = temp_path("sorted");
    let mut file = MemoryFile::load(&path).unwrap();
    for id in ["c", "a", "b"] {
        file.put(entry(id, id)).unwrap();
    }
    file.save().unwrap();
    let raw = fs::read_to_string(&path).unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(snapshot["schema"], MEMORY_SCHEMA);
    let ids: Vec<&str> = snapshot["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["a", "b", "c"]);
    // 人类可读缩进：值得保留，方便直接 diff。
    assert!(raw.contains("\n  \"schema\""), "{raw}");
    cleanup(&path);
}

#[test]
fn archive_records_carry_op_revision_and_timestamp() {
    let path = temp_path("archive-shape");
    let mut file = MemoryFile::load(&path).unwrap();
    file.put(entry("a", "old")).unwrap();
    file.put(entry("a", "new")).unwrap();
    file.save().unwrap();

    let raw = fs::read_to_string(file.archive_path()).unwrap();
    let record: serde_json::Value = serde_json::from_str(raw.lines().next().unwrap()).unwrap();
    assert_eq!(record["op"], "update");
    assert_eq!(record["revision"], 2);
    assert!(record["at_ms"].as_u64().unwrap() > 0);
    assert_eq!(record["entry"]["id"], "a");
    assert_eq!(record["entry"]["text"], "old");
    cleanup(&path);
}

#[test]
fn archive_path_derives_from_the_main_file_name() {
    let dir = std::env::temp_dir();
    let path = dir.join(format!("trit-memory-derive-{}.json", std::process::id()));
    let file = MemoryFile::load(&path).unwrap();
    assert_eq!(
        file.archive_path(),
        dir.join(format!(
            "trit-memory-derive-{}.archive.jsonl",
            std::process::id()
        ))
    );
}

#[test]
fn save_creates_missing_parent_directories() {
    let root = std::env::temp_dir().join(format!(
        "trit-memory-mkdir-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    let path = root.join("nested/deeper/memory.json");
    let mut file = MemoryFile::load(&path).unwrap();
    file.put(entry("a", "x")).unwrap();
    file.save().unwrap();
    assert!(path.is_file());
    assert!(root.join("nested/deeper").is_dir());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn unsaved_changes_do_not_survive_reload() {
    let path = temp_path("unsaved");
    {
        let mut file = MemoryFile::load(&path).unwrap();
        file.put(entry("a", "not persisted")).unwrap();
        // 故意不 save。
    }
    let file = MemoryFile::load(&path).unwrap();
    assert_eq!(file.len(), 0);
    assert_eq!(file.revision(), 0);
    cleanup(&path);
}

#[test]
fn sensitivity_and_tags_round_trip() {
    let path = temp_path("sensitivity");
    let mut file = MemoryFile::load(&path).unwrap();
    let mut secret = entry("s", "internal token");
    secret.sensitivity = Sensitivity::Secret;
    secret.tags = vec!["ops".into(), "credential".into()];
    file.put(secret.clone()).unwrap();
    file.save().unwrap();

    let reloaded = MemoryFile::load(&path).unwrap();
    let stored = reloaded.get("s").unwrap();
    assert_eq!(stored.sensitivity, Sensitivity::Secret);
    assert_eq!(stored.tags, vec!["ops".to_owned(), "credential".to_owned()]);
    assert!(reloaded.search("internal", 5, false).is_empty());
    assert_eq!(reloaded.search("internal", 5, true).len(), 1);
    cleanup(&path);
}

#[test]
fn legacy_entry_without_optional_fields_loads() {
    let path = temp_path("legacy");
    fs::write(
        &path,
        snapshot(1, serde_json::json!([{"id":"a","text":"plain"}])),
    )
    .unwrap();
    let file = MemoryFile::load(&path).unwrap();
    assert_eq!(file.len(), 1);
    // 缺 sensitivity 的条目按 Secret 处理：工作区快照可写，缺字段不能变成放行。
    assert_eq!(file.get("a").unwrap().sensitivity, Sensitivity::Secret);
    assert!(file.get("a").unwrap().tags.is_empty());
    cleanup(&path);
}

#[test]
fn revision_defaults_to_zero_when_absent() {
    let path = temp_path("norev");
    fs::write(
        &path,
        snapshot(0, serde_json::json!([{"id":"a","text":"x"}])),
    )
    .unwrap();
    let mut file = MemoryFile::load(&path).unwrap();
    assert_eq!(file.revision(), 0);
    assert_eq!(file.put(entry("b", "y")).unwrap(), 1);
    cleanup(&path);
}

#[test]
fn search_after_persist_matches_in_memory_ordering() {
    let path = temp_path("search-order");
    let mut file = MemoryFile::load(&path).unwrap();
    file.put(entry("a", "rust ownership memory safety"))
        .unwrap();
    file.put(entry("b", "python garbage collection")).unwrap();
    let expected: Vec<String> = file
        .search("memory safety", 5, false)
        .iter()
        .map(|hit| hit.entry.id.clone())
        .collect();
    file.save().unwrap();
    let reloaded = MemoryFile::load(&path).unwrap();
    let actual: Vec<String> = reloaded
        .search("memory safety", 5, false)
        .iter()
        .map(|hit| hit.entry.id.clone())
        .collect();
    assert_eq!(actual, expected);
    assert_eq!(actual, vec!["a".to_owned()]);
    cleanup(&path);
}
