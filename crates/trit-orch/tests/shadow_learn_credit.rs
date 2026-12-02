//! 反事实优势接进影子选策的契约测试。
//!
//! 规则：安全过滤不变；优势分只做「安全之后」的第一排序键；没有已定步时退回旧排序。

use std::collections::BTreeMap;

use trit_orch::{
    Baseline, Eager, Ledger, Limits, Observation, Phase, PolicyEvaluation, PolicyLearning,
    PolicyRecommendation, Resources, ShadowLearner, ShadowPolicy, ShadowReport, Snapshot, Task,
    TaskSpec, Ternary, TraceStep, choose_policy, credit_score, evaluate_policies,
    evaluate_policies_with_credit, replay_with_flags,
};

fn task(id: &str, duration: u32) -> TaskSpec {
    TaskSpec {
        task: Task {
            id: id.into(),
            priority: 0,
            duration,
            deps: vec![],
        },
        requirements: Resources::new(1, 1),
        max_tokens: 100,
        epoch: 0,
        ..TaskSpec::default()
    }
}

fn step(ids: &[&str], workers: u32) -> TraceStep {
    let tasks: Vec<TaskSpec> = ids.iter().map(|id| task(id, 1)).collect();
    let observations = ids
        .iter()
        .map(|id| {
            (
                (*id).to_string(),
                Observation {
                    phase: Phase::Pending,
                    authorization: Ternary::True,
                    freshness: Ternary::True,
                    ..Observation::default()
                },
            )
        })
        .collect::<BTreeMap<_, _>>();
    TraceStep {
        revision: 1,
        tasks,
        snapshot: Snapshot {
            revision: 1,
            observations,
        },
        limits: Limits {
            workers: workers as usize,
            capacity: Resources::new(workers, workers),
            tokens: 10_000,
        },
        ledger: Ledger::new(),
    }
}

fn report(policy: &str, steps: usize, agreed: usize) -> ShadowReport {
    ShadowReport {
        policy: policy.into(),
        steps,
        agreed_steps: agreed,
        ..ShadowReport::default()
    }
}

fn evaluation(
    policy: &str,
    steps: usize,
    agreed: usize,
    advantage: Option<i64>,
) -> PolicyEvaluation {
    let mut evaluation = PolicyEvaluation::from_report(report(policy, steps, agreed));
    evaluation.advantage_bp = advantage;
    evaluation
}

fn recommended(learning: PolicyLearning) -> PolicyRecommendation {
    match learning {
        PolicyLearning::Recommended(recommendation) => recommendation,
        other => panic!("expected a recommendation, got {other:?}"),
    }
}

#[test]
fn credit_score_counts_signed_agreement() {
    let score = credit_score(
        &[true, false, true, true],
        &[
            Ternary::True,
            Ternary::False,
            Ternary::Unknown,
            Ternary::False,
        ],
    );
    assert_eq!(score.decided, 3, "Unknown 不进分母");
    assert_eq!(score.points, 1);
    assert_eq!(score.advantage_bp(), Some(3333), "整数截断");

    let short = credit_score(&[true], &[Ternary::True, Ternary::False]);
    assert_eq!((short.points, short.decided), (2, 2), "缺位按不一致处理");
    assert_eq!(short.advantage_bp(), Some(10_000));

    let empty = credit_score(&[], &[]);
    assert_eq!(empty.advantage_bp(), None, "没有已定步时弃权");
}

#[test]
fn advantage_breaks_agreement_order() {
    let evaluations = vec![
        evaluation("accurate", 10, 9, Some(-10_000)),
        evaluation("advantaged", 10, 7, Some(10_000)),
    ];
    let chosen = recommended(choose_policy(&evaluations)).chosen;
    assert_eq!(chosen.policy(), "advantaged", "优势优先于一致率");
}

#[test]
fn unsafe_best_advantage_is_still_excluded() {
    let mut unsafe_report = report("unsafe", 10, 9);
    unsafe_report.unsafe_extra = vec!["0:charge".into()];
    let evaluations = vec![
        PolicyEvaluation::from_report(unsafe_report).with_advantage(10_000),
        evaluation("safe", 10, 7, Some(5_000)),
    ];
    let recommendation = recommended(choose_policy(&evaluations));
    assert_eq!(recommendation.chosen.policy(), "safe", "安全红线优先");
    assert_eq!(recommendation.excluded_unsafe, ["unsafe"]);
}

#[test]
fn no_advantage_falls_back_to_agreement() {
    let evaluations = vec![
        evaluation("accurate", 10, 9, None),
        evaluation("sloppy", 10, 7, None),
    ];
    let chosen = recommended(choose_policy(&evaluations)).chosen;
    assert_eq!(chosen.policy(), "accurate", "没有信用语料时维持旧排序");
}

#[test]
fn credit_flips_the_choice_on_true_and_false_steps() {
    // workers=1：内核只选一个，Eager 必然多提一个 → 一致率 0；Baseline 恒一致。
    let steps = vec![step(&["a", "b"], 1)];
    let policies: [&dyn ShadowPolicy; 2] = [&Baseline, &Eager];

    let (_, flags) = replay_with_flags(&Baseline, &steps).unwrap();
    assert_eq!(flags, [true], "Baseline 恒与内核一致");
    let (_, eager_flags) = replay_with_flags(&Eager, &steps).unwrap();
    assert_eq!(eager_flags, [false], "Eager 多提任务");

    let true_steps = evaluate_policies_with_credit(&steps, &policies, &[Ternary::True]).unwrap();
    let baseline = true_steps
        .iter()
        .find(|e| e.policy() == "baseline")
        .unwrap();
    assert_eq!(baseline.advantage(), Some(10_000));
    let eager = true_steps.iter().find(|e| e.policy() == "eager").unwrap();
    assert_eq!(eager.advantage(), Some(-10_000));
    assert_eq!(
        recommended(choose_policy(&true_steps)).chosen.policy(),
        "baseline",
        "内核动作优于基线时，跟随内核的赢"
    );

    let false_steps = evaluate_policies_with_credit(&steps, &policies, &[Ternary::False]).unwrap();
    let baseline = false_steps
        .iter()
        .find(|e| e.policy() == "baseline")
        .unwrap();
    assert_eq!(baseline.advantage(), Some(-10_000));
    let eager = false_steps.iter().find(|e| e.policy() == "eager").unwrap();
    assert_eq!(eager.advantage(), Some(10_000), "反对失败动作得分");
    assert_eq!(
        recommended(choose_policy(&false_steps)).chosen.policy(),
        "eager",
        "内核动作输给基线时，唱反调的赢"
    );
}

#[test]
fn evaluate_without_credit_stays_neutral() {
    let steps = vec![step(&["a", "b"], 1)];
    let policies: [&dyn ShadowPolicy; 2] = [&Baseline, &Eager];
    let plain = evaluate_policies(&steps, &policies).unwrap();
    let credited = evaluate_policies_with_credit(&steps, &policies, &[]).unwrap();
    for evaluation in &credited {
        assert_eq!(evaluation.advantage(), None, "空裁决不出优势");
    }
    let names: Vec<&str> = plain.iter().map(|e| e.policy()).collect();
    for evaluation in &credited {
        assert!(names.contains(&evaluation.policy()));
    }
}

#[test]
fn learner_accumulates_credit_across_batches() {
    let policies: [&dyn ShadowPolicy; 1] = [&Baseline];
    let mut learner = ShadowLearner::new();
    learner
        .observe_with_credit(&[step(&["a"], 1)], &policies, &[Ternary::True])
        .unwrap();
    learner
        .observe_with_credit(&[step(&["a"], 1)], &policies, &[Ternary::False])
        .unwrap();

    let evaluations = learner.evaluations();
    let baseline = evaluations
        .iter()
        .find(|e| e.policy() == "baseline")
        .unwrap();
    assert_eq!(baseline.advantage(), Some(0), "一成（+1）一败（−1）归一");
    assert_eq!(baseline.report.steps, 2, "原来的报告累计不受影响");

    // 序列化要能带走信用分。
    let json = serde_json::to_string(&learner).unwrap();
    let restored: ShadowLearner = serde_json::from_str(&json).unwrap();
    assert_eq!(learner.learn(), restored.learn());
    let restored_advantage = restored
        .evaluations()
        .into_iter()
        .find(|e| e.policy() == "baseline")
        .and_then(|e| e.advantage());
    assert_eq!(restored_advantage, Some(0));
}

#[test]
fn windowed_learner_drops_old_credit() {
    let policies: [&dyn ShadowPolicy; 1] = [&Baseline];
    let mut learner = ShadowLearner::windowed(1).unwrap();
    learner
        .observe_with_credit(&[step(&["a"], 1)], &policies, &[Ternary::True])
        .unwrap();
    learner
        .observe_with_credit(&[step(&["a"], 1)], &policies, &[Ternary::False])
        .unwrap();
    let advantage = learner
        .evaluations()
        .into_iter()
        .find(|e| e.policy() == "baseline")
        .and_then(|e| e.advantage());
    assert_eq!(advantage, Some(-10_000), "窗口只留最后一批");
}

#[test]
fn reset_drops_accumulated_credit() {
    let policies: [&dyn ShadowPolicy; 1] = [&Baseline];
    let mut learner = ShadowLearner::new();
    learner
        .observe_with_credit(&[step(&["a"], 1)], &policies, &[Ternary::True])
        .unwrap();
    learner.reset();
    learner
        .observe_with_credit(&[step(&["a"], 1)], &policies, &[Ternary::Unknown])
        .unwrap();
    let advantage = learner
        .evaluations()
        .into_iter()
        .find(|e| e.policy() == "baseline")
        .and_then(|e| e.advantage());
    assert_eq!(advantage, None, "reset 必须丢掉旧信用分");
}

#[test]
fn merge_weighted_sums_credit() {
    let policies: [&dyn ShadowPolicy; 1] = [&Baseline];
    let mut left = ShadowLearner::new();
    left.observe_with_credit(&[step(&["a"], 1)], &policies, &[Ternary::True])
        .unwrap();
    let mut right = ShadowLearner::new();
    right
        .observe_with_credit(&[step(&["a"], 1)], &policies, &[Ternary::False])
        .unwrap();
    left.merge(&right).unwrap();
    let advantage = left
        .evaluations()
        .into_iter()
        .find(|e| e.policy() == "baseline")
        .and_then(|e| e.advantage());
    assert_eq!(advantage, Some(0));
}
