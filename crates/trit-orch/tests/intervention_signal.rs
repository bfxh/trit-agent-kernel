//! 反事实信号参与干预排序的契约测试。
//!
//! 只允许「同桶内前移」：动作分级、`held` 集合与义务优先级都不随信号变化；
//! 无信号时输出必须与旧实现逐字节一致。

use trit_orch::counterfactual::{
    CounterfactualReport, CreditTotals, ReturnSpec, StepCredit, TaskCredit, TaskOutcome,
    WorldModelConfig,
};
use trit_orch::{
    AdherenceReport, AdherenceViolation, CounterfactualSignal, InterventionAction,
    InterventionPolicy, ObligationKind, Ternary, plan_interventions,
    plan_interventions_with_signal,
};

fn report(task: &str, violations: Vec<AdherenceViolation>) -> AdherenceReport {
    AdherenceReport {
        task: task.into(),
        violations,
        escalations: Vec::new(),
    }
}

fn credit(task: &str) -> TaskCredit {
    TaskCredit {
        task: task.into(),
        outcome: TaskOutcome::Resolved,
        realized_bp: 1000,
        expected_bp: Some(500),
        credit_bp: Some(500),
        samples: 3,
        group: "global".into(),
    }
}

fn step(index: usize, verdict: Ternary, net_bp: Option<i64>, tasks: &[&str]) -> StepCredit {
    StepCredit {
        step: index,
        realized_bp: 1000,
        expected_bp: Some(500),
        advantage_bp: Some(500),
        cost_bp: 0,
        net_bp,
        band_bp: 300,
        verdict,
        tasks: tasks.iter().map(|task| credit(task)).collect(),
    }
}

fn signal(steps: Vec<StepCredit>) -> CounterfactualSignal {
    CounterfactualSignal::from_report(&CounterfactualReport {
        spec: ReturnSpec::default(),
        config: WorldModelConfig::default(),
        steps,
        totals: CreditTotals::default(),
        deferred: None,
    })
}

fn below(task: &str) -> AdherenceReport {
    report(
        task,
        vec![AdherenceViolation::EvidenceBelowSpec {
            required: 2,
            observed: 1,
        }],
    )
}

fn acted(task: &str) -> AdherenceReport {
    report(
        task,
        vec![AdherenceViolation::ActedWhileBlocked {
            admission: Ternary::Unknown,
        }],
    )
}

#[test]
fn absent_signal_is_byte_identical() {
    let reports = vec![
        acted("a"),
        report(
            "b",
            vec![AdherenceViolation::ObligationsIgnored {
                outstanding: vec!["o1".into()],
            }],
        ),
        below("c"),
    ];
    let policy = InterventionPolicy::default();
    let base = plan_interventions(&reports, &policy);
    let again = plan_interventions(&reports, &policy);
    let with_none = plan_interventions_with_signal(&reports, &policy, None);
    assert_eq!(base, again, "旧实现自身必须可复现");
    assert_eq!(base, with_none, "无信号时必须逐字节一致");
    assert_eq!(base.obligations[0].priority, 100, "Escalate 默认优先级不变");
    assert_eq!(base.obligations.len(), 3, "隔离 / 未履行 / 补证各一条");
    assert_eq!(base.obligations[2].kind, ObligationKind::Measure);
    assert_eq!(base.obligations[2].priority, 60, "Measure 默认优先级不变");
}

#[test]
fn mostly_false_moves_first_within_bucket() {
    let reports = vec![below("a"), below("z")];
    let signal = signal(vec![
        step(0, Ternary::False, Some(-200), &["z"]),
        step(1, Ternary::False, Some(-100), &["z"]),
        step(2, Ternary::True, Some(50), &["z"]),
    ]);
    assert!(signal.is_mostly_false("z"), "两败一成才前移");
    assert!(!signal.is_mostly_false("a"), "没有样本不前移");

    let plan =
        plan_interventions_with_signal(&reports, &InterventionPolicy::default(), Some(&signal));
    assert_eq!(plan.interventions.len(), 2);
    assert_eq!(plan.interventions[0].tasks, ["z"], "同桶内前移");
    assert_eq!(plan.interventions[1].tasks, ["a"]);
    assert_eq!(
        plan.interventions[0].action,
        InterventionAction::RequireEvidence
    );
    assert!(plan.held.is_empty(), "补证桶不产生 held");
}

#[test]
fn unknown_only_does_not_move() {
    let reports = vec![below("a"), below("z")];
    let signal = signal(vec![
        step(0, Ternary::Unknown, None, &["z"]),
        step(1, Ternary::Unknown, None, &["z"]),
    ]);
    let plan =
        plan_interventions_with_signal(&reports, &InterventionPolicy::default(), Some(&signal));
    assert_eq!(plan.interventions[0].tasks, ["a"], "Unknown 一律不动");
    assert_eq!(plan.interventions[1].tasks, ["z"]);
}

#[test]
fn tie_is_not_promoted() {
    let reports = vec![below("a"), below("z")];
    let signal = signal(vec![
        step(0, Ternary::False, Some(-100), &["z"]),
        step(1, Ternary::True, Some(100), &["z"]),
    ]);
    let plan =
        plan_interventions_with_signal(&reports, &InterventionPolicy::default(), Some(&signal));
    assert_eq!(plan.interventions[0].tasks, ["a"], "一败一成平票，不前移");
}

#[test]
fn false_does_not_change_bucket_or_held() {
    let reports = vec![acted("a"), acted("z")];
    let policy = InterventionPolicy::default();
    let base = plan_interventions(&reports, &policy);
    let signal = signal(vec![step(0, Ternary::False, Some(-300), &["z"])]);
    let plan = plan_interventions_with_signal(&reports, &policy, Some(&signal));

    assert_eq!(plan.interventions[0].action, InterventionAction::Quarantine);
    assert_eq!(plan.interventions[0].tasks, ["z", "a"], "只改顺序");
    assert_eq!(plan.obligations[0].kind, ObligationKind::Escalate);
    assert_eq!(
        plan.obligations[0].priority,
        ObligationKind::Escalate.default_priority(),
        "优先级数值不受信号影响"
    );

    let mut base_held = base.held.clone();
    let mut held = plan.held.clone();
    base_held.sort();
    held.sort();
    assert_eq!(held, base_held, "held 集合不变，只可能换顺序");
}

#[test]
fn signal_never_reorders_across_buckets() {
    let reports = vec![acted("a"), below("z")];
    let signal = signal(vec![step(0, Ternary::False, Some(-300), &["z"])]);
    let plan =
        plan_interventions_with_signal(&reports, &InterventionPolicy::default(), Some(&signal));
    assert_eq!(plan.interventions[0].action, InterventionAction::Quarantine);
    assert_eq!(plan.interventions[0].tasks, ["a"]);
    assert_eq!(
        plan.interventions[1].action,
        InterventionAction::RequireEvidence
    );
    assert_eq!(plan.interventions[1].tasks, ["z"], "跨桶不重排");
}

#[test]
fn from_report_aggregates_per_task() {
    let signal = signal(vec![
        step(0, Ternary::False, Some(-200), &["a"]),
        step(1, Ternary::False, Some(-100), &["a"]),
        step(2, Ternary::Unknown, None, &["a"]),
        step(3, Ternary::True, Some(50), &["b"]),
    ]);
    let a = signal.task("a").expect("a 有样本");
    assert_eq!((a.true_steps, a.unknown_steps, a.false_steps), (0, 1, 2));
    assert_eq!(a.median_net_bp, Some(-200), "偶数取偏小一侧");
    assert!(signal.is_mostly_false("a"));
    let b = signal.task("b").expect("b 有样本");
    assert_eq!((b.true_steps, b.unknown_steps, b.false_steps), (1, 0, 0));
    assert_eq!(b.median_net_bp, Some(50));
    assert!(!signal.is_mostly_false("b"));
    assert!(signal.task("missing").is_none());
}

#[test]
fn signal_is_deterministic() {
    let reports = vec![below("a"), below("z")];
    let signal = signal(vec![step(0, Ternary::False, Some(-200), &["z"])]);
    let first =
        plan_interventions_with_signal(&reports, &InterventionPolicy::default(), Some(&signal));
    let second =
        plan_interventions_with_signal(&reports, &InterventionPolicy::default(), Some(&signal));
    assert_eq!(first, second);
}
