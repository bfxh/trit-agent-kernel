//! 跨设备上下文落盘：投影、迁移 bundle/target/plan 的原子往返。

use std::collections::BTreeMap;

use trit_host::{
    ContextProjection, ContextStore, MigrationPolicy, MigrationTarget, SessionMigrationBundle,
    plan_migration,
};

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "trit-context-store-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn outcome(call_id: &str, tool: &str) -> trit_host::ToolOutcome {
    trit_host::ToolOutcome {
        call_id: call_id.into(),
        tool: tool.into(),
        passed: true,
        output: "ok".into(),
        ..trit_host::ToolOutcome::default()
    }
}

fn bundle() -> SessionMigrationBundle {
    SessionMigrationBundle {
        schema: trit_host::SESSION_MIGRATION_SCHEMA,
        session_id: "s1".into(),
        role: trit_host::SessionRole::Primary,
        project: "p1".into(),
        provider: "provider".into(),
        model: "model".into(),
        prefix_fingerprint: "fnv1a64:abc".into(),
        contexts: Vec::new(),
        hooks: Vec::new(),
        cache: trit_host::CacheLedger::default(),
        state: None,
        projection: None,
    }
}

#[test]
fn projection_store_roundtrips_across_directories() {
    let dir_a = temp_dir("a");
    let dir_b = temp_dir("b");
    let mut projection = ContextProjection::new();
    projection.begin_turn();
    projection.append(0, &outcome("c1", "read_file"));

    let store_a = ContextStore::new(&dir_a);
    store_a.save("s1", &projection).unwrap();
    assert_eq!(store_a.list().unwrap(), vec!["s1"]);

    // 模拟跨设备：把投影文件复制到另一个 store 目录。
    std::fs::create_dir_all(&dir_b).unwrap();
    std::fs::copy(dir_a.join("s1.json"), dir_b.join("s1.json")).unwrap();
    let store_b = ContextStore::new(&dir_b);
    let loaded = store_b.load("s1").unwrap();
    assert_eq!(loaded.canonical().len(), 1);
    assert_eq!(loaded.canonical()[0].call_id, "c1");
    assert_eq!(loaded.epoch(), projection.epoch());
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[test]
fn context_store_rejects_path_traversal_session_ids() {
    let dir = temp_dir("ids");
    let store = ContextStore::new(&dir);
    let projection = ContextProjection::new();
    for id in ["", ".", "..", "a/b", "a\\b"] {
        assert!(store.save(id, &projection).is_err(), "accepted {id:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn migration_bundle_target_and_plan_roundtrip() {
    let dir = temp_dir("migration");
    let bundle_path = dir.join("bundle.json");
    let target_path = dir.join("target.json");
    let plan_path = dir.join("plan.json");

    let source = bundle();
    source.save_to(&bundle_path).unwrap();
    let loaded = SessionMigrationBundle::load_from(&bundle_path).unwrap();
    assert_eq!(loaded.session_id, "s1");

    let target = MigrationTarget {
        provider: "provider".into(),
        model: "model".into(),
        prefix_fingerprint: "fnv1a64:abc".into(),
        contexts: BTreeMap::new(),
        hook_contracts: BTreeMap::new(),
    };
    target.save_to(&target_path).unwrap();
    let loaded_target = MigrationTarget::load_from(&target_path).unwrap();
    assert_eq!(loaded_target.provider, "provider");

    let plan = plan_migration(&loaded, &loaded_target, &MigrationPolicy::default());
    plan.save_to(&plan_path).unwrap();
    let loaded_plan = trit_host::MigrationPlan::load_from(&plan_path).unwrap();
    assert_eq!(loaded_plan.report.imported, plan.report.imported);

    let mut second = loaded.clone();
    second.session_id = "s2".into();
    let graph = trit_host::plan_task_graph(
        &[loaded, second],
        &loaded_target,
        &MigrationPolicy::default(),
    );
    let graph_path = dir.join("graph.json");
    graph.save_to(&graph_path).unwrap();
    let loaded_graph = trit_host::TaskGraphMigration::load_from(&graph_path).unwrap();
    assert_eq!(loaded_graph.tasks.len(), 2);
    assert_eq!(loaded_graph.tasks[1].session_id, "s2");
    let _ = std::fs::remove_dir_all(&dir);
}
