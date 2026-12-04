//! `counterfactual` 的契约测试：基线、三值裁决、样本不足、确定性与只读性。

use std::collections::BTreeMap;

use trit_orch::counterfactual::{
    CreditDeferReason, ReturnSpec, StepCost, TaskOutcome, WorldModelConfig, estimate_credit,
};
use trit_orch::{
    CheckReport, CheckResult, EffectSpec, Ledger, Limits, Observation, Phase, Reconcile, Resources,
    Snapshot, Task, TaskSpec, Ternary, TraceStep,
};

fn task(id: &str, operation: Option<&str>) -> TaskSpec {
    TaskSpec {
        task: Task {
            id: id.into(),
            priority: 0,
            duration: 1,
            deps: vec![],
        },
        effects: operation.map(EffectSpec::new).into_iter().collect(),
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

fn limits() -> Limits {
    Limits {
        workers: 64,
        capacity: Resources::new(64, 64),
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

/// 一段语料：同一 revision 的两步，第二步台账里给出解算 / 失败条数。
fn corpus(revision: u64, resolved: usize, failed: usize) -> Vec<TraceStep> {
    let total = resolved + failed;
    let tasks: Vec<TaskSpec> = (0..total)
        .map(|index| task(&format!("t{index}"), Some(&format!("op{index}"))))
        .collect();
    let snapshot = snapshot(revision, &tasks);
    let limits = limits();
    let first = TraceStep {
        revision,
        tasks: tasks.clone(),
        snapshot: snapshot.clone(),
        limits: limits.clone(),
        ledger: Ledger::new(),
    };
    let mut ledger = Ledger::new();
    for index in 0..resolved {
        confirm(&mut ledger, &format!("op{index}"));
    }
    for index in resolved..total {
        refute(&mut ledger, &format!("op{index}"));
    }
    let second = TraceStep {
        revision,
        tasks,
        snapshot,
        limits,
        ledger,
    };
    vec![first, second]
}

/// 在语料后追加一段探测：一个同形状的新任务，结局由 `resolved` 决定。
fn append_probe(steps: &mut Vec<TraceStep>, resolved: bool) {
    let revision = 2;
    let tasks = vec![task("probe", Some("probe-op"))];
    let snapshot = snapshot(revision, &tasks);
    let limits = limits();
    let first = TraceStep {
        revision,
        tasks: tasks.clone(),
        snapshot: snapshot.clone(),
        limits: limits.clone(),
        ledger: Ledger::new(),
    };
    let mut ledger = Ledger::new();
    if resolved {
        confirm(&mut ledger, "probe-op");
    } else {
        refute(&mut ledger, "probe-op");
    }
    let second = TraceStep {
        revision,
        tasks,
        snapshot,
        limits,
        ledger,
    };
    steps.push(first);
    steps.push(second);
}

fn run(steps: &[TraceStep]) -> trit_orch::counterfactual::CounterfactualReport {
    estimate_credit(
        steps,
        ReturnSpec::default(),
        WorldModelConfig::default(),
        &[],
    )
    .unwrap()
}

#[test]
fn empty_corpus_defers_without_guessing() {
    let report = run(&[]);
    assert!(report.steps.is_empty());
    assert_eq!(
        report.deferred.as_ref().map(|deferral| deferral.reason),
        Some(CreditDeferReason::EmptyCorpus)
    );
}

#[test]
fn a_single_step_has_no_follow_up_observation() {
    let tasks = vec![task("a", Some("op-a"))];
    let step = TraceStep {
        revision: 1,
        tasks: tasks.clone(),
        snapshot: snapshot(1, &tasks),
        limits: limits(),
        ledger: Ledger::new(),
    };
    let report = run(&[step]);
    assert_eq!(report.steps.len(), 1);
    assert_eq!(report.steps[0].verdict, Ternary::Unknown);
    assert_eq!(
        report.deferred.as_ref().map(|deferral| deferral.reason),
        Some(CreditDeferReason::NoObservations)
    );
}

#[test]
fn a_fifty_fifty_success_stays_unknown() {
    // 语料 10 成 10 败：解算率 50%，单次成功仍落在噪声带内。
    let mut steps = corpus(1, 10, 10);
    append_probe(&mut steps, true);
    let report = run(&steps);
    let credit = &report.steps[2];
    assert_eq!(credit.tasks[0].outcome, TaskOutcome::Resolved);
    assert_eq!(credit.advantage_bp, Some(6_000), "ORCH_CF_ADVANTAGE");
    assert_eq!(credit.verdict, Ternary::Unknown, "ORCH_CF_LUCK");
}

#[test]
fn a_high_base_rate_failure_is_false() {
    // 17 成 3 败：高确定性任务失败，必须判负。
    let mut steps = corpus(1, 17, 3);
    append_probe(&mut steps, false);
    let report = run(&steps);
    let credit = &report.steps[2];
    assert_eq!(credit.tasks[0].outcome, TaskOutcome::Failed);
    assert_eq!(credit.verdict, Ternary::False, "ORCH_CF_FALSE");
}

#[test]
fn a_low_base_rate_success_is_true() {
    // 3 成 17 败：低确定性任务成功，明显好于同类基线。
    let mut steps = corpus(1, 3, 17);
    append_probe(&mut steps, true);
    let report = run(&steps);
    let credit = &report.steps[2];
    assert_eq!(credit.tasks[0].outcome, TaskOutcome::Resolved);
    assert_eq!(credit.verdict, Ternary::True, "ORCH_CF_TRUE");
}

#[test]
fn insufficient_samples_defers_every_step() {
    let mut steps = corpus(1, 1, 0);
    append_probe(&mut steps, true);
    let report = run(&steps);
    assert_eq!(
        report.deferred.as_ref().map(|deferral| deferral.reason),
        Some(CreditDeferReason::InsufficientSamples)
    );
    assert!(
        report
            .steps
            .iter()
            .all(|step| step.verdict == Ternary::Unknown)
    );
}

#[test]
fn replay_is_deterministic_and_keeps_inputs() {
    let mut steps = corpus(1, 10, 10);
    append_probe(&mut steps, true);
    let before = steps.clone();
    let first = run(&steps);
    let second = run(&steps);
    assert_eq!(first, second, "ORCH_CF_DETERMINISTIC");
    assert_eq!(steps, before, "反事实估算不得改输入");
}

#[test]
fn evidence_outcome_is_read_when_there_is_no_effect() {
    // 无副作用任务：结果来自下一步快照里的验收报告。
    let tasks = vec![task("doc", None)];
    let first = TraceStep {
        revision: 1,
        tasks: tasks.clone(),
        snapshot: snapshot(1, &tasks),
        limits: limits(),
        ledger: Ledger::new(),
    };
    let mut observations = snapshot(1, &tasks).observations;
    observations.get_mut("doc").unwrap().evidence = Some(CheckReport {
        epoch: 0,
        checks: 1,
        result: CheckResult::Passed,
    });
    let second = TraceStep {
        revision: 1,
        tasks,
        snapshot: Snapshot {
            revision: 1,
            observations,
        },
        limits: limits(),
        ledger: Ledger::new(),
    };
    let report = run(&[first, second]);
    assert_eq!(report.steps[0].tasks[0].outcome, TaskOutcome::Resolved);
}

#[test]
fn corpus_round_trips_through_json() {
    // CLI 的输入就是语料的 JSON：先序列化再反序列化，口径必须一致。
    let mut steps = corpus(1, 10, 10);
    append_probe(&mut steps, true);
    let json = serde_json::to_string(&steps).expect("serialize steps");
    let decoded: Vec<TraceStep> = serde_json::from_str(&json).expect("deserialize steps");
    let report = run(&decoded);
    assert_eq!(report.steps[2].verdict, Ternary::Unknown, "ORCH_CF_JSON");
    assert_eq!(report.steps[2].advantage_bp, Some(6_000));
}

#[test]
fn extreme_costs_and_values_do_not_overflow() {
    let mut steps = corpus(1, 10, 10);
    append_probe(&mut steps, true);
    let spec = ReturnSpec {
        resolve_bp: 1_000_000,
        undecided_bp: 1_000_000,
        failed_bp: 1_000_000,
        cost_bp_per_kilo_token: 1_000_000,
        cost_bp_per_kilo_ms: 1_000_000,
        band_floor_bp: 0,
    };
    let costs = vec![StepCost {
        tokens: u64::MAX,
        wall_ms: u64::MAX,
    }];
    let report = estimate_credit(&steps, spec, WorldModelConfig::default(), &costs).unwrap();
    assert!(report.steps[2].net_bp.is_some());
}
