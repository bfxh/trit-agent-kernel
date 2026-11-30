//! 记忆库：CRUD、BM25 排序、确定性与隐私边界。

use trit_host::{AgentError, MemoryEntry, MemoryStore, Sensitivity};

fn entry(id: &str, text: &str, sensitivity: Sensitivity) -> MemoryEntry {
    MemoryEntry {
        id: id.into(),
        text: text.into(),
        tags: Vec::new(),
        sensitivity,
    }
}

#[test]
fn memory_crud_rejects_blank_and_duplicate() {
    let mut store = MemoryStore::new();
    assert!(matches!(
        store
            .insert(entry("", "x", Sensitivity::Public))
            .unwrap_err(),
        AgentError::Memory { .. }
    ));
    assert!(matches!(
        store
            .insert(entry("a", "  ", Sensitivity::Public))
            .unwrap_err(),
        AgentError::Memory { .. }
    ));

    store
        .insert(entry("a", "rust ownership", Sensitivity::Public))
        .unwrap();
    assert!(matches!(
        store
            .insert(entry("a", "other", Sensitivity::Public))
            .unwrap_err(),
        AgentError::Memory { .. }
    ));
    assert_eq!(store.len(), 1);
    assert!(store.get("a").is_some());
    assert!(store.remove("a"));
    assert!(!store.remove("a"));
    assert!(store.is_empty());
}

#[test]
fn bm25_ranks_matching_document_first() {
    let mut store = MemoryStore::new();
    store
        .insert(entry(
            "rust",
            "rust ownership and memory safety",
            Sensitivity::Public,
        ))
        .unwrap();
    store
        .insert(entry(
            "python",
            "python garbage collection",
            Sensitivity::Public,
        ))
        .unwrap();
    store
        .insert(entry(
            "go",
            "go channels and goroutines",
            Sensitivity::Public,
        ))
        .unwrap();

    let hits = store.search("memory", 10, false);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].entry.id, "rust");

    let hits = store.search("garbage", 10, false);
    assert_eq!(hits[0].entry.id, "python");
}

#[test]
fn bm25_prefers_shorter_document_on_equal_term() {
    let mut store = MemoryStore::new();
    store
        .insert(entry("a", "rust", Sensitivity::Public))
        .unwrap();
    store
        .insert(entry(
            "b",
            "rust rust rust extra extra extra",
            Sensitivity::Public,
        ))
        .unwrap();

    let hits = store.search("rust", 10, false);
    assert_eq!(hits[0].entry.id, "a");
}

#[test]
fn bm25_is_deterministic_and_respects_limit() {
    let mut store = MemoryStore::new();
    store
        .insert(entry("b", "same text", Sensitivity::Public))
        .unwrap();
    store
        .insert(entry("a", "same text", Sensitivity::Public))
        .unwrap();

    let first: Vec<&str> = store
        .search("same", 10, false)
        .iter()
        .map(|hit| hit.entry.id.as_str())
        .collect();
    let second: Vec<&str> = store
        .search("same", 10, false)
        .iter()
        .map(|hit| hit.entry.id.as_str())
        .collect();
    assert_eq!(first, second);
    // 同分按 id 升序。
    assert_eq!(first, vec!["a", "b"]);
    assert_eq!(store.search("same", 1, false).len(), 1);
}

#[test]
fn secret_memories_require_explicit_flag() {
    let mut store = MemoryStore::new();
    store
        .insert(entry("public", "rust", Sensitivity::Public))
        .unwrap();
    store
        .insert(entry("secret", "rust internal", Sensitivity::Secret))
        .unwrap();

    let hits = store.search("rust", 10, false);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].entry.id, "public");

    let hits = store.search("rust", 10, true);
    assert_eq!(hits.len(), 2);
    assert!(hits.iter().any(|hit| hit.entry.id == "secret"));
}

#[test]
fn empty_query_and_empty_store_return_nothing() {
    let store = MemoryStore::new();
    assert!(store.search("rust", 10, false).is_empty());

    let mut store = MemoryStore::new();
    store
        .insert(entry("a", "rust", Sensitivity::Public))
        .unwrap();
    assert!(store.search("", 10, false).is_empty());
    assert!(store.search("   ", 10, false).is_empty());
    assert!(store.search("rust", 0, false).is_empty());
    assert!(store.search("nonexistent", 10, false).is_empty());
    // 纯标点没有可检索 token。
    assert!(store.search("!!! ???", 10, false).is_empty());
}

#[test]
fn tokenizer_splits_punctuation_and_lowercases() {
    let mut store = MemoryStore::new();
    store
        .insert(entry("hyphen", "cargo-test pipeline", Sensitivity::Public))
        .unwrap();
    store
        .insert(entry(
            "plain",
            "cargo pipeline cleanup",
            Sensitivity::Public,
        ))
        .unwrap();

    // `cargo-test` 拆成两个 token；两段都命中的文档排在只命中一段的前面。
    let hits = store.search("cargo-test", 10, false);
    assert_eq!(hits[0].entry.id, "hyphen");
    assert_eq!(hits.len(), 2);

    // 大小写不影响匹配。
    assert_eq!(store.search("CARGO", 10, false).len(), 2);
    assert_eq!(store.search("Test", 10, false)[0].entry.id, "hyphen");
}

#[test]
fn underscore_is_part_of_the_token() {
    let mut store = MemoryStore::new();
    store
        .insert(entry("a", "script run_id here", Sensitivity::Public))
        .unwrap();

    // `run` 与 `run_id` 不是同一个 token。
    assert!(store.search("run", 10, false).is_empty());
    assert_eq!(store.search("run_id", 10, false).len(), 1);
}

#[test]
fn cjk_runs_are_single_tokens() {
    let mut store = MemoryStore::new();
    store
        .insert(entry("a", "部署 到 生产环境", Sensitivity::Public))
        .unwrap();

    assert_eq!(store.search("部署", 10, false).len(), 1);
    assert_eq!(store.search("生产环境", 10, false).len(), 1);
    // 前缀不是完整 token，不命中。
    assert!(store.search("生产", 10, false).is_empty());
}

#[test]
fn tags_are_not_searchable_text() {
    let mut store = MemoryStore::new();
    let mut tagged = entry("a", "nothing to see", Sensitivity::Public);
    tagged.tags = vec!["deploy".into()];
    store.insert(tagged).unwrap();
    assert!(store.search("deploy", 10, false).is_empty());
}

#[test]
fn repeated_query_terms_are_deduped() {
    let mut store = MemoryStore::new();
    store
        .insert(entry("a", "rust ownership", Sensitivity::Public))
        .unwrap();
    store
        .insert(entry("b", "python", Sensitivity::Public))
        .unwrap();
    let once: Vec<String> = store
        .search("rust", 10, false)
        .iter()
        .map(|hit| hit.entry.id.clone())
        .collect();
    let twice: Vec<String> = store
        .search("rust rust RUST", 10, false)
        .iter()
        .map(|hit| hit.entry.id.clone())
        .collect();
    assert_eq!(once, twice);
}

#[test]
fn multi_term_query_prefers_the_document_matching_more_terms() {
    let mut store = MemoryStore::new();
    store
        .insert(entry("both", "rust ownership", Sensitivity::Public))
        .unwrap();
    store
        .insert(entry("one", "rust ownership python", Sensitivity::Public))
        .unwrap();
    let hits = store.search("rust ownership", 10, false);
    assert_eq!(hits[0].entry.id, "both");
    assert!(hits[1].score <= hits[0].score);
}

#[test]
fn term_frequency_saturates_toward_the_stronger_document() {
    let mut store = MemoryStore::new();
    store
        .insert(entry("twice", "rust rust tail", Sensitivity::Public))
        .unwrap();
    store
        .insert(entry("once", "rust leaf node", Sensitivity::Public))
        .unwrap();
    let hits = store.search("rust", 10, false);
    assert_eq!(hits[0].entry.id, "twice");
}

#[test]
fn rare_terms_outweigh_common_ones() {
    let mut store = MemoryStore::new();
    store
        .insert(entry("rare", "alpha beta", Sensitivity::Public))
        .unwrap();
    store
        .insert(entry("common1", "beta gamma", Sensitivity::Public))
        .unwrap();
    store
        .insert(entry("common2", "beta gamma", Sensitivity::Public))
        .unwrap();

    let hits = store.search("alpha beta", 10, false);
    assert_eq!(hits[0].entry.id, "rare");
    assert_eq!(hits.len(), 3);
}

#[test]
fn limit_truncates_after_ordering() {
    let mut store = MemoryStore::new();
    for id in ["c", "b", "a"] {
        store
            .insert(entry(id, "same text", Sensitivity::Public))
            .unwrap();
    }
    let all = store.search("same", 10, false);
    assert_eq!(all.len(), 3);
    let top2: Vec<&str> = store
        .search("same", 2, false)
        .iter()
        .map(|hit| hit.entry.id.as_str())
        .collect();
    assert_eq!(top2, vec!["a", "b"]);
}

#[test]
fn every_hit_has_a_positive_score_in_descending_order() {
    let mut store = MemoryStore::new();
    store
        .insert(entry("a", "rust rust rust", Sensitivity::Public))
        .unwrap();
    store
        .insert(entry("b", "rust lang", Sensitivity::Public))
        .unwrap();
    store
        .insert(entry("c", "python", Sensitivity::Public))
        .unwrap();
    let hits = store.search("rust", 10, false);
    assert_eq!(hits.len(), 2);
    assert!(hits.iter().all(|hit| hit.score > 0.0));
    assert!(hits[0].score >= hits[1].score);
}

#[test]
fn upsert_reports_the_replaced_value_and_keeps_cardinality() {
    let mut store = MemoryStore::new();
    assert!(
        store
            .upsert(entry("a", "v1", Sensitivity::Public))
            .unwrap()
            .is_none()
    );
    let old = store
        .upsert(entry("a", "v2", Sensitivity::Public))
        .unwrap()
        .unwrap();
    assert_eq!(old.text, "v1");
    assert_eq!(store.len(), 1);
    assert_eq!(store.get("a").unwrap().text, "v2");
}

#[test]
fn upsert_validates_like_insert() {
    let mut store = MemoryStore::new();
    assert!(matches!(
        store
            .upsert(entry(" ", "x", Sensitivity::Public))
            .unwrap_err(),
        AgentError::Memory { .. }
    ));
    assert!(matches!(
        store
            .upsert(entry("a", "\t\n", Sensitivity::Public))
            .unwrap_err(),
        AgentError::Memory { .. }
    ));
    assert_eq!(store.len(), 0);
}

#[test]
fn secret_only_store_is_invisible_without_the_flag() {
    let mut store = MemoryStore::new();
    store
        .insert(entry("s", "internal rust notes", Sensitivity::Secret))
        .unwrap();
    assert!(store.search("rust", 10, false).is_empty());
    assert_eq!(store.search("rust", 10, true).len(), 1);
}

#[test]
fn removal_removes_the_entry_from_search() {
    let mut store = MemoryStore::new();
    store
        .insert(entry("a", "rust", Sensitivity::Public))
        .unwrap();
    assert_eq!(store.search("rust", 10, false).len(), 1);
    assert!(store.remove("a"));
    assert!(store.search("rust", 10, false).is_empty());

    // 删除后同 id 可以重新插入。
    store
        .insert(entry("a", "rust again", Sensitivity::Public))
        .unwrap();
    assert_eq!(store.search("rust", 10, false).len(), 1);
}

#[test]
fn iter_is_ordered_by_id() {
    let mut store = MemoryStore::new();
    for id in ["c", "a", "b"] {
        store.insert(entry(id, id, Sensitivity::Public)).unwrap();
    }
    let ids: Vec<&str> = store.iter().map(|entry| entry.id.as_str()).collect();
    assert_eq!(ids, vec!["a", "b", "c"]);
}
