use trit_orch::{ObligationKind, RiskKey, RiskSignal};
use trit_policy::{
    DEFAULT_RISK_THRESHOLD_BP, ObligationSubject, PolicyEffect, risk_effect, risk_obligations,
};

fn signal(p_safe_bp: Option<u32>, samples: u64) -> RiskSignal {
    RiskSignal {
        key: RiskKey::new("action"),
        samples,
        min_samples: 8,
        p_safe_bp,
    }
}

#[test]
fn unknown_risk_defers_without_guessing() {
    let obligations = risk_obligations(&signal(None, 3), DEFAULT_RISK_THRESHOLD_BP);
    assert_eq!(obligations.len(), 1);
    assert_eq!(obligations[0].kind, ObligationKind::Defer);
    assert_eq!(obligations[0].subject, ObligationSubject::Task);
    assert!(obligations[0].reason.contains("below floor 8"));

    let effect = risk_effect(&signal(None, 3), DEFAULT_RISK_THRESHOLD_BP).unwrap();
    assert!(matches!(effect, PolicyEffect::Defer { .. }));
}

#[test]
fn unsafe_risk_escalates_instead_of_denying() {
    let obligations = risk_obligations(&signal(Some(8_000), 8), DEFAULT_RISK_THRESHOLD_BP);
    assert_eq!(obligations.len(), 1);
    assert_eq!(obligations[0].kind, ObligationKind::Escalate);
    assert_eq!(obligations[0].subject, ObligationSubject::Task);
    assert!(
        obligations[0]
            .reason
            .contains("8000bp below threshold 9000bp")
    );
}

#[test]
fn safe_risk_produces_no_obligation_and_no_allow() {
    assert!(risk_obligations(&signal(Some(9_500), 8), DEFAULT_RISK_THRESHOLD_BP).is_empty());
    assert!(risk_effect(&signal(Some(9_500), 8), DEFAULT_RISK_THRESHOLD_BP).is_none());
}

#[test]
fn threshold_is_bounded_to_basis_points() {
    assert!(risk_obligations(&signal(Some(10_000), 8), 20_000).is_empty());
    assert!(risk_obligations(&signal(Some(9_000), 8), 8_000).is_empty());
    assert_eq!(
        risk_obligations(&signal(Some(9_000), 8), 9_500)[0].kind,
        ObligationKind::Escalate
    );
}
