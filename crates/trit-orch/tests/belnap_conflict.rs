//! Belnap B4 与证据判定的契约：`Conflicted` 既不能压成“证据不足”，
//! 也不能在已结算任务上静默消失——每次 B 都必须留下 Adjudicate 义务。

mod support;

use support::snapshot_rev7 as snapshot;
use support::task_priority_deps as task;

use trit_belnap::B4;
use trit_orch::{
    CheckReport, CheckResult, EvidenceRails, EvidenceVerdict, ObligationKind, Observation, Phase,
    Plan, Ternary,
};

fn limits() -> trit_orch::Limits {
    support::limits()
}

fn report(result: CheckResult) -> CheckReport {
    CheckReport {
        epoch: 0,
        checks: 1,
        result,
    }
}

#[test]
fn evidence_verdict_bridges_to_belnap_b4() {
    let pairs = [
        (EvidenceVerdict::Proved, B4::T),
        (EvidenceVerdict::Refuted, B4::F),
        (EvidenceVerdict::Neither, B4::N),
        (EvidenceVerdict::Conflicted, B4::B),
    ];
    for (verdict, b4) in pairs {
        assert_eq!(verdict.to_b4(), b4, "to_b4 {verdict:?}");
        assert_eq!(EvidenceVerdict::from_b4(b4), verdict, "from_b4 {b4:?}");
        assert_eq!(EvidenceVerdict::from(b4), verdict, "From<B4> {b4:?}");
    }
    // B 与 N 在三值口径下都折成 Unknown，四值口径必须分得开。
    assert_eq!(EvidenceVerdict::Conflicted.value(), Ternary::Unknown);
    assert_eq!(EvidenceVerdict::Neither.value(), Ternary::Unknown);
    assert_ne!(
        EvidenceVerdict::Conflicted.to_b4(),
        EvidenceVerdict::Neither.to_b4()
    );
    // Belnap 否定把 B 留在 B：有支持也有反对，取反后依然两边都有。
    assert_eq!(EvidenceVerdict::Conflicted.to_b4().not(), B4::B);
}

#[test]
fn settled_task_with_conflicted_evidence_gets_adjudicate_obligation() {
    let tasks = vec![task("solo", 0, vec![]), task("other", 0, vec![])];
    let mut state = snapshot(&tasks);
    let solo = state.observations.get_mut("solo").unwrap();
    solo.phase = Phase::Settled;
    solo.evidence = Some(CheckReport {
        epoch: 0,
        checks: 2,
        result: CheckResult::Conflicted,
    });

    let selection = Plan::new(7, tasks)
        .unwrap()
        .select(&state, &limits())
        .unwrap();
    let decision = selection
        .decisions
        .iter()
        .find(|decision| decision.task == "solo")
        .unwrap();

    assert_eq!(decision.admission, Ternary::Unknown);
    assert!(
        decision
            .reasons
            .iter()
            .any(|reason| matches!(reason, trit_orch::BlockReason::Settled)),
        "已结算本身仍是状态：{decision:#?}"
    );
    assert!(
        decision.reasons.iter().any(
            |reason| matches!(reason, trit_orch::BlockReason::Conflict { task } if task == "solo")
        ),
        "自身冲突必须出现在原因里：{decision:#?}"
    );
    let adjudicate: Vec<_> = decision
        .obligations
        .iter()
        .filter(|obligation| obligation.kind == ObligationKind::Adjudicate)
        .collect();
    assert_eq!(
        adjudicate.len(),
        1,
        "每次 B 恰有一条裁决义务：{decision:#?}"
    );
    assert_eq!(adjudicate[0].task, "solo");
    assert_eq!(adjudicate[0].subject, "solo");
    assert!(
        !decision
            .obligations
            .iter()
            .any(|obligation| obligation.kind == ObligationKind::Measure),
        "冲突不是补测：{decision:#?}"
    );
    assert!(
        selection
            .obligations()
            .iter()
            .any(|obligation| obligation.kind == ObligationKind::Adjudicate
                && obligation.task == "solo"),
        "选批汇总必须带上裁决义务"
    );
}

#[test]
fn settled_task_with_clean_evidence_stays_status_only() {
    let tasks = vec![task("solo", 0, vec![])];
    let mut state = snapshot(&tasks);
    let solo = state.observations.get_mut("solo").unwrap();
    solo.phase = Phase::Settled;
    solo.evidence = Some(report(CheckResult::Passed));

    let selection = Plan::new(7, tasks)
        .unwrap()
        .select(&state, &limits())
        .unwrap();
    let decision = &selection.decisions[0];
    assert_eq!(decision.reasons, [trit_orch::BlockReason::Settled]);
    assert!(
        decision.obligations.is_empty(),
        "正常结算不产出义务：{decision:#?}"
    );
}

#[test]
fn retesting_does_not_wash_out_conflict() {
    let mut rails = EvidenceRails::default();
    rails.push("alice", report(CheckResult::Passed));
    rails.push("bob", report(CheckResult::Refuted));
    rails.push("carol", report(CheckResult::Passed));
    assert_eq!(rails.judgment(0), EvidenceVerdict::Conflicted);

    let observation = Observation {
        phase: Phase::Settled,
        evidence_rails: rails,
        ..Observation::default()
    };
    assert_eq!(
        observation.judgment(0),
        EvidenceVerdict::Conflicted,
        "再补一条通过的报告也不能把支持下和反对下一起的事实抹掉"
    );
}
