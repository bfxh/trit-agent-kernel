//! 宿主侧信用接线的契约测试：一轮一观测、基线只在有历史时出裁决、学习器累计。

use std::collections::BTreeMap;

use trit_host::{
    AgentHost, CreditFeed, CreditFeedConfig, Proposal, ScriptedModel, ScriptedTools, ToolOutcome,
    ToolRequest, TurnObservation, TurnSnapshot,
};
use trit_orch::counterfactual::{ReturnSpec, WorldModelConfig};
use trit_orch::{
    CheckResult, Ledger, Limits, Observation, Phase, Resources, Snapshot, Task, TaskSpec, Ternary,
};
use trit_reasonix::{ClaimRequest, CriterionKind, CriterionRequest, HostUsage, TurnSpec};

fn task(id: &str) -> TaskSpec {
    TaskSpec {
        task: Task {
            id: id.into(),
            priority: 0,
            duration: 1,
            deps: vec![],
        },
        requirements: Resources::new(1, 1),
        max_tokens: 1_000,
        epoch: 0,
        ..TaskSpec::default()
    }
}

fn pre(tasks: &[TaskSpec]) -> TurnSnapshot {
    let observations = tasks
        .iter()
        .map(|task| {
            (
                task.task.id.clone(),
                Observation {
                    phase: Phase::Pending,
                    authorization: Ternary::True,
                    freshness: Ternary::True,
                    ..Observation::default()
                },
            )
        })
        .collect::<BTreeMap<_, _>>();
    TurnSnapshot {
        tasks: tasks.to_vec(),
        snapshot: Snapshot {
            revision: 0,
            observations,
        },
        limits: Limits {
            workers: 4,
            capacity: Resources::new(4, 4),
            tokens: 10_000,
        },
        ledger: Ledger::new(),
    }
}

fn after(result: CheckResult) -> TurnObservation {
    TurnObservation {
        result,
        epoch: 0,
        ledger: Ledger::new(),
        tokens: 0,
        wall_ms: 0,
    }
}

fn feed(min_samples: u32) -> CreditFeed {
    CreditFeed::new(CreditFeedConfig {
        spec: ReturnSpec::default(),
        model: WorldModelConfig {
            min_samples,
            ..WorldModelConfig::default()
        },
        policies: vec!["baseline".to_owned()],
        learner_window: None,
        max_turns: 4,
    })
    .unwrap()
}

#[test]
fn first_turn_has_no_baseline_and_stays_unknown() {
    let mut feed = feed(1);
    let tasks = vec![task("t1")];
    let turn = feed
        .observe(&pre(&tasks), &after(CheckResult::Passed))
        .unwrap()
        .expect("first turn should be recorded");
    assert_eq!(turn.verdict, Ternary::Unknown);
    assert!(turn.net_bp.is_none() || turn.band_bp > 0);
    assert_eq!(feed.turns(), 1);
}

#[test]
fn failed_then_resolved_beats_the_baseline() {
    let mut feed = feed(1);
    let tasks = vec![task("t1")];
    // 第一轮失败：给世界模型一条「同形状难解」的样本。
    feed.observe(&pre(&tasks), &after(CheckResult::Refuted))
        .unwrap();
    // 第二轮解算：真实回报 10000，基线按 1/2 的先验估 3333，净优势落在带外。
    let turn = feed
        .observe(&pre(&tasks), &after(CheckResult::Passed))
        .unwrap()
        .expect("second turn should be recorded");
    assert_eq!(turn.verdict, Ternary::True, "{turn:?}");
    assert!(turn.net_bp.unwrap() > 0);

    let evaluation = feed
        .evaluations()
        .into_iter()
        .find(|evaluation| evaluation.policy() == "baseline")
        .expect("baseline should be evaluated");
    assert_eq!(evaluation.report.steps, 2);
    assert!(evaluation.advantage_bp.is_some());
    assert_eq!(evaluation.advantage_bp, Some(10_000));
}

#[test]
fn trace_keeps_at_most_max_turns() {
    let mut feed = feed(1);
    let tasks = vec![task("t1")];
    for _ in 0..4 {
        feed.observe(&pre(&tasks), &after(CheckResult::Passed))
            .unwrap();
    }
    assert_eq!(feed.turns(), 4);
    assert_eq!(feed.retained_steps(), 8);
}

#[test]
fn unknown_policy_is_rejected_at_construction() {
    let error = CreditFeed::new(CreditFeedConfig {
        policies: vec!["no-such-policy".to_owned()],
        ..CreditFeedConfig::default()
    })
    .unwrap_err();
    assert!(error.to_string().contains("no-such-policy"), "{error}");
}

#[test]
fn empty_task_list_is_ignored() {
    let mut feed = feed(1);
    assert!(
        feed.observe(
            &TurnSnapshot {
                tasks: Vec::new(),
                ..pre(&[])
            },
            &after(CheckResult::Passed)
        )
        .unwrap()
        .is_none()
    );
    assert_eq!(feed.turns(), 0);
}

// ---- 宿主热路径：AgentHost 每轮把结局喂进接线 ----

fn turn_spec() -> TurnSpec {
    TurnSpec {
        task: "turn-1".into(),
        objective: "verify".into(),
        constraints: vec![],
        stop_when: vec![],
        min_assertions: 1,
        max_tokens: 1_000,
    }
}

fn proposal() -> Proposal {
    Proposal {
        tool_calls: vec![ToolRequest::verification("call-1", "cargo test")],
        completion: Some(ClaimRequest {
            criteria: vec![CriterionRequest {
                id: "c1".into(),
                kind: CriterionKind::Verification {
                    command: "cargo test".into(),
                    call_id: None,
                },
            }],
        }),
        usage: HostUsage {
            prompt_tokens: 10,
            completion_tokens: 1,
            cache_hit_tokens: 0,
            cache_miss_tokens: 10,
            estimated: false,
        },
        ..Proposal::default()
    }
}

fn outcome(call_id: &str, passed: bool) -> ToolOutcome {
    ToolOutcome {
        call_id: call_id.into(),
        tool: "bash".into(),
        command: Some("cargo test".into()),
        passed,
        exit_code: Some(if passed { 0 } else { 1 }),
        assertions: 1,
        written_paths: vec![],
        in_doubt: false,
        output: String::new(),
    }
}

#[test]
fn summary_counts_verdicts_and_policy_advantage() {
    let mut feed = feed(1);
    let tasks = vec![task("t1")];
    feed.observe(&pre(&tasks), &after(CheckResult::Refuted))
        .unwrap();
    feed.observe(&pre(&tasks), &after(CheckResult::Passed))
        .unwrap();

    let summary = feed.summary().unwrap();
    assert_eq!(summary.turns, 2);
    assert_eq!(summary.unknown_turns, 1);
    assert_eq!(summary.true_turns, 1);
    assert_eq!(summary.policies.len(), 1);
    assert_eq!(summary.policies[0].policy, "baseline");
    assert_eq!(summary.policies[0].advantage_bp, Some(10_000));
    assert_eq!(summary.policies[0].steps, 2);
}

#[test]
fn summary_from_records_aggregates_net_mean() {
    let records = vec![
        trit_host::CreditRecord {
            task: "a".into(),
            verdict: Ternary::True,
            net_bp: Some(4_000),
            band_bp: 500,
        },
        trit_host::CreditRecord {
            task: "a".into(),
            verdict: Ternary::False,
            net_bp: Some(-2_000),
            band_bp: 500,
        },
        trit_host::CreditRecord {
            task: "b".into(),
            verdict: Ternary::Unknown,
            net_bp: None,
            band_bp: 500,
        },
    ];
    let summary = trit_host::CreditSummary::from_records(&records);
    assert_eq!(summary.turns, 3);
    assert_eq!(summary.true_turns, 1);
    assert_eq!(summary.false_turns, 1);
    assert_eq!(summary.unknown_turns, 1);
    assert_eq!(summary.mean_net_bp, Some(1_000));
}

#[test]
fn host_writes_credit_events_and_recovery_carries_them() {
    let path = std::env::temp_dir().join(format!(
        "trit-credit-events-{}-{}.jsonl",
        std::process::id(),
        line!()
    ));
    let _ = std::fs::remove_file(&path);
    let mut log = trit_host::SessionLog::open(&path).unwrap();

    let model = ScriptedModel::new(vec![proposal(), proposal()]);
    let tools = ScriptedTools::new(vec![outcome("call-1", false), outcome("call-1", true)]);
    let mut host = AgentHost::new(model, tools).with_credit_feed(Some(feed(1)));

    host.run_turn_with_session(&turn_spec(), &mut log).unwrap();
    host.run_turn_with_session(&turn_spec(), &mut log).unwrap();

    let records = log.load().unwrap();
    let credits = trit_host::credit_records_from_records(&records);
    assert_eq!(credits.len(), 2, "每轮一条信用事件");
    assert_eq!(credits[1].verdict, Ternary::True);
    assert!(credits[1].net_bp.unwrap() > 0);

    let recovery = trit_host::recovery_context_for_session(&path).unwrap();
    assert_eq!(recovery.credits.len(), 2);
    assert_eq!(recovery.latest_credit().unwrap().verdict, Ternary::True);
    let summary = recovery.credit_summary();
    assert_eq!(summary.turns, 2);
    assert_eq!(summary.unknown_turns, 1);
    assert_eq!(summary.true_turns, 1);

    let _ = std::fs::remove_file(&path);
}

#[test]
fn host_feeds_each_turn_into_the_learner() {
    let model = ScriptedModel::new(vec![proposal(), proposal(), proposal()]);
    let tools = ScriptedTools::new(vec![
        outcome("call-1", false),
        outcome("call-1", true),
        outcome("call-1", true),
    ]);
    let mut host = AgentHost::new(model, tools).with_credit_feed(Some(feed(1)));

    let first = host.run_turn(&turn_spec()).unwrap();
    assert!(!first.judgment.is_complete());
    let second = host.run_turn(&turn_spec()).unwrap();
    assert!(second.judgment.is_complete());

    let credit = host.credit_feed().expect("feed should be wired");
    assert_eq!(credit.turns(), 2, "两轮都应进接线");
    assert_eq!(credit.last().unwrap().verdict, Ternary::True);
    assert_eq!(credit.evaluations().len(), 1);
    assert!(credit.last_error().is_none(), "{:?}", credit.last_error());
}
