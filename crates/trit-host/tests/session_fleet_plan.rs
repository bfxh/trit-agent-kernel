//! 多会话调度计划：依赖分层、跳过规则、环检测与预算分配。

use trit_host::session_fleet::{SESSION_FLEET_SCHEMA, apply_budget, plan_fleet};
use trit_host::session_migration::SessionRole;
use trit_host::session_plan::{SessionAction, SessionPlanItem, SessionPlanReport};
use trit_host::session_scan::{
    LinkKind, SessionEntry, SessionFormat, SessionLink, SessionScanReport, SessionTask,
};

fn entry(id: &str) -> SessionEntry {
    SessionEntry {
        path: format!("{id}.jsonl"),
        session_id: id.into(),
        project: None,
        role: SessionRole::Primary,
        format: SessionFormat::Trit,
        meta: None,
        bytes: 1,
        modified_ms: 0,
        records: 1,
        corrupt_lines: 0,
        tasks: vec![SessionTask {
            index: 1,
            task: "work".into(),
            objective: String::new(),
            steps: 0,
            complete: false,
            finished: false,
        }],
        open_turn: true,
        in_doubt: 0,
        last_gate: None,
    }
}

fn item(id: &str) -> SessionPlanItem {
    SessionPlanItem {
        session_id: id.into(),
        path: format!("{id}.jsonl"),
        action: SessionAction::Resume,
        priority: 2,
        reason: "open turn".into(),
        task: Some(format!("task-{id}")),
        links: Vec::new(),
    }
}

fn report(ids: &[&str], links: Vec<SessionLink>) -> (SessionScanReport, SessionPlanReport) {
    let sessions: Vec<SessionEntry> = ids.iter().map(|id| entry(id)).collect();
    let scan = SessionScanReport {
        schema: 1,
        root: ".".into(),
        roots: vec![".".to_owned()],
        scanned: sessions.len(),
        sessions,
        links,
        warnings: Vec::new(),
    };
    let plan = SessionPlanReport {
        schema: 1,
        root: ".".into(),
        items: ids.iter().map(|id| item(id)).collect(),
        unassigned: Vec::new(),
    };
    (scan, plan)
}

fn link(kind: LinkKind, from: &str, to: &str) -> SessionLink {
    SessionLink {
        kind,
        from: from.into(),
        to: to.into(),
    }
}

#[test]
fn parent_child_chains_split_into_one_layer_per_hop() {
    let (scan, plan) = report(
        &["a", "b", "c"],
        vec![
            link(LinkKind::ParentChild, "a", "b"),
            link(LinkKind::ParentChild, "b", "c"),
        ],
    );
    let fleet = plan_fleet(&scan, &plan, 3);
    assert_eq!(fleet.schema, SESSION_FLEET_SCHEMA);
    assert_eq!(
        fleet.layers,
        vec![
            vec!["a".to_owned()],
            vec!["b".to_owned()],
            vec!["c".to_owned()]
        ]
    );
    let c = fleet.tasks.iter().find(|task| task.id == "c").unwrap();
    assert_eq!(c.deps, vec!["b".to_owned()]);
    assert_eq!(c.parent.as_deref(), Some("b"));
}

#[test]
fn planner_executor_links_use_the_same_direction() {
    let (scan, plan) = report(
        &["planner", "executor"],
        vec![link(LinkKind::PlannerExecutor, "planner", "executor")],
    );
    let fleet = plan_fleet(&scan, &plan, 1);
    assert_eq!(
        fleet.layers,
        vec![vec!["planner".to_owned()], vec!["executor".to_owned()]]
    );
    let executor = fleet.tasks.iter().find(|t| t.id == "executor").unwrap();
    assert_eq!(executor.deps, vec!["planner".to_owned()]);
    assert_eq!(executor.parent.as_deref(), Some("planner"));
}

#[test]
fn self_links_and_external_links_are_ignored() {
    let (scan, plan) = report(
        &["a", "b"],
        vec![
            link(LinkKind::ParentChild, "a", "a"),
            // 指向未调度的会话：不能把外部 id 当成依赖。
            link(LinkKind::ParentChild, "ghost", "b"),
            link(LinkKind::ParentChild, "b", "ghost"),
        ],
    );
    let fleet = plan_fleet(&scan, &plan, 1);
    assert_eq!(fleet.tasks.len(), 2);
    assert!(fleet.tasks.iter().all(|task| task.deps.is_empty()));
    assert!(fleet.tasks.iter().all(|task| task.parent.is_none()));
    assert_eq!(fleet.layers.len(), 1);
}

#[test]
fn duplicate_links_collapse_to_one_dependency() {
    let (scan, plan) = report(
        &["parent", "child"],
        vec![
            link(LinkKind::ParentChild, "parent", "child"),
            link(LinkKind::ParentChild, "parent", "child"),
        ],
    );
    let fleet = plan_fleet(&scan, &plan, 1);
    let child = fleet.tasks.iter().find(|t| t.id == "child").unwrap();
    assert_eq!(child.deps, vec!["parent".to_owned()]);
}

#[test]
fn multiple_parents_are_all_dependencies_but_only_the_first_is_the_parent() {
    let (scan, plan) = report(
        &["p1", "p2", "child"],
        vec![
            link(LinkKind::ParentChild, "p2", "child"),
            link(LinkKind::ParentChild, "p1", "child"),
        ],
    );
    let fleet = plan_fleet(&scan, &plan, 1);
    let child = fleet.tasks.iter().find(|t| t.id == "child").unwrap();
    assert_eq!(child.deps, vec!["p1".to_owned(), "p2".to_owned()]);
    assert_eq!(child.parent.as_deref(), Some("p2"), "先出现的链接占位");
    assert_eq!(
        fleet.layers,
        vec![
            vec!["p1".to_owned(), "p2".to_owned()],
            vec!["child".to_owned()]
        ]
    );
}

#[test]
fn workers_zero_is_clamped_to_one() {
    let (scan, plan) = report(&["a"], Vec::new());
    assert_eq!(plan_fleet(&scan, &plan, 0).workers, 1);
    assert_eq!(plan_fleet(&scan, &plan, 7).workers, 7);
}

#[test]
fn plan_items_without_a_source_session_are_skipped() {
    let scan = SessionScanReport {
        schema: 1,
        root: ".".into(),
        roots: vec![".".to_owned()],
        scanned: 0,
        sessions: Vec::new(),
        links: Vec::new(),
        warnings: Vec::new(),
    };
    let plan = SessionPlanReport {
        schema: 1,
        root: ".".into(),
        items: vec![item("ghost")],
        unassigned: Vec::new(),
    };
    let fleet = plan_fleet(&scan, &plan, 1);
    assert!(fleet.tasks.is_empty());
    assert_eq!(fleet.skipped.len(), 1);
    assert!(
        fleet.skipped[0].contains("source missing"),
        "{:?}",
        fleet.skipped
    );
}

#[test]
fn only_resume_items_are_scheduled() {
    let sessions: Vec<SessionEntry> = ["s1", "s2", "s3"].iter().map(|id| entry(id)).collect();
    let scan = SessionScanReport {
        schema: 1,
        root: ".".into(),
        roots: vec![".".to_owned()],
        scanned: 3,
        sessions,
        links: Vec::new(),
        warnings: Vec::new(),
    };
    let mut idle = item("s1");
    idle.action = SessionAction::Idle;
    let mut skip = item("s2");
    skip.action = SessionAction::Skip;
    let mut inspect = item("s3");
    inspect.action = SessionAction::Inspect;
    let plan = SessionPlanReport {
        schema: 1,
        root: ".".into(),
        items: vec![idle, skip, inspect],
        unassigned: Vec::new(),
    };
    let fleet = plan_fleet(&scan, &plan, 1);
    assert!(fleet.tasks.is_empty());
    assert!(fleet.skipped.is_empty(), "非 Resume 不算异常跳过");
}

#[test]
fn resume_items_without_a_task_are_skipped() {
    let mut missing = item("a");
    missing.task = None;
    let mut blank = item("b");
    blank.task = Some("   ".into());
    let scan = SessionScanReport {
        schema: 1,
        root: ".".into(),
        roots: vec![".".to_owned()],
        scanned: 2,
        sessions: vec![entry("a"), entry("b")],
        links: Vec::new(),
        warnings: Vec::new(),
    };
    let plan = SessionPlanReport {
        schema: 1,
        root: ".".into(),
        items: vec![missing, blank],
        unassigned: Vec::new(),
    };
    let fleet = plan_fleet(&scan, &plan, 1);
    assert_eq!(fleet.tasks.len(), 1, "空白任务名不是空串，会被保留");
    assert_eq!(fleet.tasks[0].id, "b");
    assert_eq!(fleet.tasks[0].task, "   ");
    assert_eq!(fleet.skipped.len(), 1, "{:?}", fleet.skipped);
    assert!(fleet.skipped[0].contains("no task"));
}

#[test]
fn non_trit_formats_are_skipped_with_a_reason() {
    let mut chat = entry("chat");
    chat.format = SessionFormat::Reasonix;
    let scan = SessionScanReport {
        schema: 1,
        root: ".".into(),
        roots: vec![".".to_owned()],
        scanned: 1,
        sessions: vec![chat],
        links: Vec::new(),
        warnings: Vec::new(),
    };
    let plan = SessionPlanReport {
        schema: 1,
        root: ".".into(),
        items: vec![item("chat")],
        unassigned: Vec::new(),
    };
    let fleet = plan_fleet(&scan, &plan, 1);
    assert!(fleet.tasks.is_empty());
    assert_eq!(fleet.skipped.len(), 1);
    assert!(fleet.skipped[0].contains("non-trit"));
}

#[test]
fn cycle_members_are_reported_but_acyclic_part_still_layers() {
    let (scan, plan) = report(
        &["a", "b", "solo"],
        vec![
            link(LinkKind::ParentChild, "a", "b"),
            link(LinkKind::ParentChild, "b", "a"),
        ],
    );
    let fleet = plan_fleet(&scan, &plan, 1);
    assert_eq!(fleet.cyclic, vec!["a".to_owned(), "b".to_owned()]);
    assert_eq!(fleet.layers, vec![vec!["solo".to_owned()]]);
    assert_eq!(fleet.tasks.len(), 3, "环成员留在 tasks 里交由上层处理");
}

#[test]
fn independent_tasks_split_the_total_and_distribute_the_remainder() {
    let (scan, plan) = report(&["a", "b", "c"], Vec::new());
    let mut fleet = plan_fleet(&scan, &plan, 3);
    apply_budget(&mut fleet, 100).unwrap();
    assert_eq!(
        fleet
            .tasks
            .iter()
            .map(|task| task.max_tokens)
            .collect::<Vec<_>>(),
        vec![34, 33, 33]
    );

    let mut exact = plan_fleet(&scan, &plan, 3);
    apply_budget(&mut exact, 9).unwrap();
    assert!(exact.tasks.iter().all(|task| task.max_tokens == 3));
}

#[test]
fn upstream_tasks_get_more_budget_than_their_dependents() {
    let (scan, plan) = report(
        &["a", "b", "c"],
        vec![
            link(LinkKind::ParentChild, "a", "b"),
            link(LinkKind::ParentChild, "b", "c"),
        ],
    );
    let mut fleet = plan_fleet(&scan, &plan, 3);
    apply_budget(&mut fleet, 60).unwrap();
    assert_eq!(fleet.tasks[0].max_tokens, 30);
    assert_eq!(fleet.tasks[1].max_tokens, 20);
    assert_eq!(fleet.tasks[2].max_tokens, 10);
}

#[test]
fn tight_budget_still_gives_every_runnable_task_one() {
    let (scan, plan) = report(
        &["a", "b", "c"],
        vec![
            link(LinkKind::ParentChild, "a", "b"),
            link(LinkKind::ParentChild, "b", "c"),
        ],
    );
    let mut fleet = plan_fleet(&scan, &plan, 3);
    apply_budget(&mut fleet, 3).unwrap();
    assert!(fleet.tasks.iter().all(|task| task.max_tokens == 1));
    assert_eq!(
        fleet.tasks.iter().map(|task| task.max_tokens).sum::<u64>(),
        3
    );
}

#[test]
fn cyclic_tasks_do_not_consume_budget() {
    let (scan, plan) = report(
        &["a", "b", "solo"],
        vec![
            link(LinkKind::ParentChild, "a", "b"),
            link(LinkKind::ParentChild, "b", "a"),
        ],
    );
    let mut fleet = plan_fleet(&scan, &plan, 2);
    assert_eq!(fleet.layers, vec![vec!["solo".to_owned()]]);
    apply_budget(&mut fleet, 50).unwrap();
    let by_id: std::collections::BTreeMap<_, _> = fleet
        .tasks
        .iter()
        .map(|task| (task.id.as_str(), task.max_tokens))
        .collect();
    assert_eq!(by_id["solo"], 50);
    assert_eq!(by_id["a"], 0);
    assert_eq!(by_id["b"], 0);
}

#[test]
fn zero_budget_and_empty_reports_are_no_ops() {
    let (scan, plan) = report(&["a"], Vec::new());
    let mut fleet = plan_fleet(&scan, &plan, 1);
    apply_budget(&mut fleet, 0).unwrap();
    assert_eq!(fleet.tasks[0].max_tokens, 0);

    let (scan, plan) = report(&[], Vec::new());
    let mut empty = plan_fleet(&scan, &plan, 1);
    assert!(apply_budget(&mut empty, 500).is_ok());
}

#[test]
fn budget_below_task_count_fails_with_the_numbers() {
    let (scan, plan) = report(&["a", "b", "c"], Vec::new());
    let mut fleet = plan_fleet(&scan, &plan, 1);
    let error = apply_budget(&mut fleet, 2).unwrap_err();
    assert!(error.contains("budget 2"), "{error}");
    assert!(error.contains("3 tasks"), "{error}");
    assert_eq!(fleet.tasks[0].max_tokens, 0, "失败时不得写入半截预算");
}

#[test]
fn project_meta_becomes_each_task_workspace() {
    let mut with_project = entry("a");
    with_project.project = Some("/repo/a".into());
    let mut without = entry("b");
    without.project = None;
    let scan = SessionScanReport {
        schema: 1,
        root: ".".into(),
        roots: vec![".".to_owned()],
        scanned: 2,
        sessions: vec![with_project, without],
        links: Vec::new(),
        warnings: Vec::new(),
    };
    let plan = SessionPlanReport {
        schema: 1,
        root: ".".into(),
        items: vec![item("a"), item("b")],
        unassigned: Vec::new(),
    };
    let fleet = plan_fleet(&scan, &plan, 1);
    let a = fleet.tasks.iter().find(|t| t.id == "a").unwrap();
    let b = fleet.tasks.iter().find(|t| t.id == "b").unwrap();
    assert_eq!(a.workspace.as_deref(), Some("/repo/a"));
    assert_eq!(b.workspace, None);
}
