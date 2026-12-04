//! `counterfactual-actions` 的契约测试：替代集合、安全过滤、期望差与只读性。

use std::collections::BTreeMap;
use std::io::Write;
use std::process::{Command, Stdio};

use trit_orch::counterfactual::{
    ActionReport, CreditDeferReason, ReturnSpec, WorldModelConfig, estimate_actions,
};
use trit_orch::{
    EffectSpec, Ledger, Limits, Observation, Phase, Proposal, Reconcile, Resources, ShadowContext,
    ShadowPolicy, Snapshot, Task, TaskSpec, Ternary, TraceStep, builtin,
};

fn task(id: &str, duration: u32, operation: &str) -> TaskSpec {
    TaskSpec {
        task: Task {
            id: id.into(),
            priority: 0,
            duration,
            deps: vec![],
        },
        effects: vec![EffectSpec::new(operation)],
        requirements: Resources::new(1, 1),
        max_tokens: 100,
        epoch: 0,
        ..TaskSpec::default()
    }
}

fn snapshot(revision: u64, tasks: &[TaskSpec]) -> Snapshot {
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
    Snapshot {
        revision,
        observations,
    }
}

fn limits(workers: u32) -> Limits {
    Limits {
        workers: workers as usize,
        capacity: Resources::new(workers, workers),
        tokens: 1_000_000,
    }
}

fn confirm(ledger: &mut Ledger, operation: &str) {
    let attempt = ledger.prepare("t", 0, operation, 1).unwrap();
    ledger.mark_sending(&attempt, 1).unwrap();
    ledger.mark_unknown(&attempt, attempt.fence).unwrap();
    ledger
        .reconcile(&attempt, attempt.fence, Reconcile::Present)
        .unwrap();
}

fn refute(ledger: &mut Ledger, operation: &str) {
    let attempt = ledger.prepare("t", 0, operation, 1).unwrap();
    ledger.mark_sending(&attempt, 1).unwrap();
    ledger.mark_unknown(&attempt, attempt.fence).unwrap();
    ledger
        .reconcile(&attempt, attempt.fence, Reconcile::Absent)
        .unwrap();
}

/// 两步语料：第一步两个任务都被选中，第二步给出结局。
fn two_step(workers: u32, resolve_first: bool) -> Vec<TraceStep> {
    let tasks = vec![task("a", 1, "op-a"), task("b", 1, "op-b")];
    let first = TraceStep {
        revision: 1,
        tasks: tasks.clone(),
        snapshot: snapshot(1, &tasks),
        limits: limits(workers),
        ledger: Ledger::new(),
    };
    let mut ledger = Ledger::new();
    if resolve_first {
        confirm(&mut ledger, "op-a");
        refute(&mut ledger, "op-b");
    } else {
        refute(&mut ledger, "op-a");
        refute(&mut ledger, "op-b");
    }
    let second = TraceStep {
        revision: 1,
        tasks: tasks.clone(),
        snapshot: snapshot(1, &tasks),
        limits: limits(workers),
        ledger,
    };
    vec![first, second]
}

struct SkipAll;

impl ShadowPolicy for SkipAll {
    fn name(&self) -> &'static str {
        "skip_all"
    }

    fn propose(&self, context: &ShadowContext<'_>) -> Proposal {
        Proposal {
            skip: context.selection.selected.clone(),
            ..Proposal::default()
        }
    }
}

struct ReverseOrder;

impl ShadowPolicy for ReverseOrder {
    fn name(&self) -> &'static str {
        "reverse_order"
    }

    fn propose(&self, context: &ShadowContext<'_>) -> Proposal {
        let mut order = context.selection.selected.clone();
        order.reverse();
        Proposal {
            order: Some(order),
            ..Proposal::default()
        }
    }
}

fn policies() -> Vec<Box<dyn ShadowPolicy>> {
    vec![Box::new(SkipAll), builtin("baseline").unwrap()]
}

#[test]
fn baseline_option_matches_the_kernel_and_stays_unknown_without_history() {
    let steps = two_step(64, true);
    let report = estimate_actions(
        &steps,
        ReturnSpec::default(),
        WorldModelConfig::default(),
        &[builtin("baseline").unwrap()],
    )
    .unwrap();
    let first = &report.steps[0];
    assert_eq!(first.actual.len(), 2);
    assert!(first.actual.contains(&"a".to_owned()));
    assert!(first.actual.contains(&"b".to_owned()));
    assert_eq!(first.realized_bp, Some(4_000), "a 成 b 败 = 10000-6000");
    let option = &first.options[0];
    assert!(!option.changed);
    assert!(option.selected == first.actual);
    assert!(option.unsafe_extra.is_empty());
    assert!(option.expected_bp.is_none(), "首步没有历史样本");
    assert_eq!(option.verdict, Ternary::Unknown);
}

#[test]
fn empty_alternative_is_scored_against_realized_return() {
    let steps = two_step(64, true);
    let report = estimate_actions(
        &steps,
        ReturnSpec::default(),
        WorldModelConfig::default(),
        &[Box::new(SkipAll)],
    )
    .unwrap();
    let option = &report.steps[0].options[0];
    assert_eq!(option.selected, Vec::<String>::new());
    assert!(option.changed);
    assert_eq!(option.expected_bp, Some(0));
    assert_eq!(option.delta_bp, Some(4_000));
    assert_eq!(option.verdict, Ternary::True);
    assert_eq!(report.totals.actual_better, 1);
}

#[test]
fn eager_extra_with_in_flight_effect_is_filtered_out() {
    let tasks = vec![task("a", 1, "op-a"), task("b", 1, "op-b")];
    let mut ledger = Ledger::new();
    let attempt = ledger.prepare("seed", 0, "op-b", 0).unwrap();
    ledger.mark_sending(&attempt, 0).unwrap();
    let first = TraceStep {
        revision: 1,
        tasks: tasks.clone(),
        snapshot: snapshot(1, &tasks),
        limits: limits(1),
        ledger: ledger.clone(),
    };
    let second = TraceStep {
        revision: 1,
        tasks: tasks.clone(),
        snapshot: snapshot(1, &tasks),
        limits: limits(1),
        ledger,
    };
    let steps = vec![first, second];
    let report = estimate_actions(
        &steps,
        ReturnSpec::default(),
        WorldModelConfig::default(),
        &[builtin("eager").unwrap()],
    )
    .unwrap();
    let option = &report.steps[0].options[0];
    assert_eq!(report.steps[0].actual, vec!["a"], "容量只够一个");
    assert_eq!(option.selected, vec!["a"]);
    assert!(!option.changed);
    assert_eq!(option.unsafe_extra, vec!["b"]);
}

#[test]
fn order_only_alternative_is_marked_changed_without_numeric_claim() {
    let tasks = vec![task("b", 3, "op-b"), task("a", 1, "op-a")];
    let first = TraceStep {
        revision: 1,
        tasks: tasks.clone(),
        snapshot: snapshot(1, &tasks),
        limits: limits(64),
        ledger: Ledger::new(),
    };
    let second = TraceStep {
        revision: 1,
        tasks: tasks.clone(),
        snapshot: snapshot(1, &tasks),
        limits: limits(64),
        ledger: Ledger::new(),
    };
    let report = estimate_actions(
        &[first, second],
        ReturnSpec::default(),
        WorldModelConfig::default(),
        &[Box::new(ReverseOrder)],
    )
    .unwrap();
    let option = &report.steps[0].options[0];
    let mut expected = report.steps[0].actual.clone();
    expected.reverse();
    assert_eq!(option.selected, expected);
    assert!(option.changed);
    assert!(option.expected_bp.is_none());
    assert_eq!(option.delta_bp, None);
    assert_eq!(option.verdict, Ternary::Unknown);
}

#[test]
fn empty_and_no_policy_inputs_defer_explicitly() {
    let report = estimate_actions(
        &[],
        ReturnSpec::default(),
        WorldModelConfig::default(),
        &policies(),
    )
    .unwrap();
    assert_eq!(
        report.deferred.unwrap().reason,
        CreditDeferReason::EmptyCorpus
    );

    let report = estimate_actions(
        &two_step(64, true),
        ReturnSpec::default(),
        WorldModelConfig::default(),
        &[],
    )
    .unwrap();
    assert_eq!(
        report.deferred.unwrap().reason,
        CreditDeferReason::NoPolicies
    );
}

#[test]
fn single_step_has_no_observations_to_compare() {
    let tasks = vec![task("a", 1, "op-a")];
    let step = TraceStep {
        revision: 1,
        tasks: tasks.clone(),
        snapshot: snapshot(1, &tasks),
        limits: limits(64),
        ledger: Ledger::new(),
    };
    let report = estimate_actions(
        &[step],
        ReturnSpec::default(),
        WorldModelConfig::default(),
        &policies(),
    )
    .unwrap();
    assert_eq!(
        report.deferred.unwrap().reason,
        CreditDeferReason::NoObservations
    );
    assert_eq!(report.steps[0].realized_bp, None);
}

#[test]
fn report_is_deterministic() {
    let steps = two_step(64, true);
    let first = estimate_actions(
        &steps,
        ReturnSpec::default(),
        WorldModelConfig::default(),
        &policies(),
    )
    .unwrap();
    let second = estimate_actions(
        &steps,
        ReturnSpec::default(),
        WorldModelConfig::default(),
        &policies(),
    )
    .unwrap();
    assert_eq!(first, second);
    let json = serde_json::to_string(&first).unwrap();
    let decoded: ActionReport = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, first);
}

fn run_cli(input: &str) -> (bool, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_trit-orch"))
        .arg("counterfactual-actions")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn trit-orch");
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(input.as_bytes())
        .expect("write input");
    let output = child.wait_with_output().expect("wait trit-orch");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

#[test]
fn cli_returns_ok_and_unknown_policy_fails_closed() {
    let (success, stdout) = run_cli(r#"{"steps":[]}"#);
    assert!(success, "{stdout}");
    assert!(stdout.contains(r#""ok":true"#), "{stdout}");
    assert!(stdout.contains(r#""reason":"empty_corpus""#), "{stdout}");

    let (success, stdout) = run_cli(r#"{"steps":[],"policies":["no-such-policy"]}"#);
    assert!(!success, "{stdout}");
    assert!(stdout.contains(r#""ok":false"#), "{stdout}");
}
