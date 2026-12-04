use trit_orch::{CheckReport, CheckResult, EvidenceClass, EvidenceSpec, Exit, Receipt, Ternary};

fn receipt(exit: Exit, passed: u32, failed: u32) -> Receipt {
    Receipt {
        epoch: 9,
        exit,
        assertions_passed: passed,
        assertions_failed: failed,
    }
}

fn spec() -> EvidenceSpec {
    EvidenceSpec {
        min_assertions: 2,
        ..EvidenceSpec::default()
    }
}

fn verdict(exit: Exit, passed: u32, failed: u32) -> Ternary {
    receipt(exit, passed, failed).report(&spec()).verdict(9)
}

#[test]
fn failed_assertions_refute_regardless_of_exit_code() {
    assert_eq!(
        verdict(Exit::Completed { code: 1 }, 2, 1),
        Ternary::False,
        "ORCH_RECEIPT_NEGATIVE_FIRST"
    );
    assert_eq!(
        verdict(Exit::Completed { code: 0 }, 2, 1),
        Ternary::False,
        "ORCH_RECEIPT_NEGATIVE_FIRST"
    );
}

#[test]
fn failed_assertion_refutes_even_after_timeout() {
    assert_eq!(
        verdict(Exit::TimedOut, 2, 1),
        Ternary::False,
        "ORCH_RECEIPT_NEGATIVE_FIRST"
    );
}

#[test]
fn crashes_timeouts_and_spawn_failures_are_inconclusive_not_refuted() {
    for exit in [Exit::Signalled, Exit::TimedOut, Exit::SpawnFailed] {
        assert_eq!(
            verdict(exit, 5, 0),
            Ternary::Unknown,
            "ORCH_RECEIPT_ABNORMAL_EXIT"
        );
    }
    assert_eq!(
        verdict(Exit::Completed { code: 101 }, 5, 0),
        Ternary::Unknown,
        "ORCH_RECEIPT_NONZERO_EXIT"
    );
    assert_eq!(verdict(Exit::Completed { code: 0 }, 5, 0), Ternary::True);
}

#[test]
fn zero_assertions_never_pass() {
    assert_eq!(
        verdict(Exit::Completed { code: 0 }, 0, 0),
        Ternary::Unknown,
        "ORCH_RECEIPT_ZERO_TESTS"
    );
}

#[test]
fn insufficient_assertions_never_pass() {
    assert_eq!(
        verdict(Exit::Completed { code: 0 }, 1, 0),
        Ternary::Unknown,
        "ORCH_RECEIPT_COVERAGE"
    );
    assert_eq!(verdict(Exit::Completed { code: 0 }, 2, 0), Ternary::True);
    assert_eq!(verdict(Exit::Completed { code: 0 }, 3, 0), Ternary::True);
}

#[test]
fn stale_revision_cannot_become_support() {
    let report: CheckReport = receipt(Exit::Completed { code: 0 }, 3, 0).report(&spec());
    assert_eq!(report.epoch, 9);
    assert_eq!(report.checks, 3);
    assert_eq!(report.result, CheckResult::Passed);
    assert_eq!(
        report.verdict(8),
        Ternary::Unknown,
        "ORCH_RECEIPT_STALE_REVISION"
    );
    assert_eq!(report.verdict(9), Ternary::True);
}

#[test]
fn assertion_count_saturates_instead_of_wrapping() {
    let report = receipt(Exit::Completed { code: 0 }, u32::MAX, 1).report(&spec());
    assert_eq!(report.checks, u32::MAX);
    assert_eq!(report.result, CheckResult::Refuted);
}

#[test]
fn required_class_defaults_to_hard_and_keeps_legacy_json() {
    let spec = EvidenceSpec {
        min_assertions: 2,
        ..EvidenceSpec::default()
    };
    assert_eq!(spec.required_class, EvidenceClass::Hard);
    assert_eq!(
        serde_json::to_string(&spec).unwrap(),
        r#"{"min_assertions":2}"#
    );
    let legacy: EvidenceSpec = serde_json::from_str(r#"{"min_assertions":2}"#).unwrap();
    assert_eq!(legacy.required_class, EvidenceClass::Hard);

    let soft = EvidenceSpec {
        required_class: EvidenceClass::Soft,
        min_assertions: 1,
    };
    assert_eq!(
        serde_json::to_string(&soft).unwrap(),
        r#"{"min_assertions":1,"required_class":"soft"}"#
    );
}
