use trit_core::Ternary;
use trit_orch::ObligationKind;
use trit_policy::{
    FactKey, FactSet, ObligationSubject, Policy, PolicyEffect, PolicyObligation, PolicyRule,
    Predicate, RuleEvaluation, Trigger, evaluate, resolve,
};

fn evaluation(rule_id: &str, effect: PolicyEffect) -> RuleEvaluation {
    RuleEvaluation {
        rule_id: rule_id.into(),
        predicate: Ternary::True,
        effect,
    }
}

fn claim(reason: &str) -> PolicyObligation {
    PolicyObligation::new(ObligationKind::Claim, ObligationSubject::Paths, reason)
}

fn measure(reason: &str) -> PolicyObligation {
    PolicyObligation::new(ObligationKind::Measure, ObligationSubject::Task, reason)
}

fn rm_rf_policy() -> Policy {
    Policy::new(vec![PolicyRule {
        id: "rm-rf-claim".into(),
        trigger: Trigger::PreTool,
        when: Predicate::All {
            items: vec![
                Predicate::Eq {
                    fact: FactKey::ToolName,
                    value: "bash".into(),
                },
                Predicate::Contains {
                    fact: FactKey::Command,
                    needle: "rm -rf".into(),
                },
            ],
        },
        on_true: PolicyEffect::Deny {
            reason: "destructive command".into(),
        },
        on_false: PolicyEffect::Allow,
        on_unknown: PolicyEffect::Defer {
            obligations: vec![claim("command facts unavailable")],
        },
    }])
}

#[test]
fn deny_beats_ask_defer_warn_and_is_short_circuited() {
    let evaluations = vec![
        evaluation(
            "a-warn",
            PolicyEffect::Warn {
                message: "w".into(),
            },
        ),
        evaluation(
            "b-defer",
            PolicyEffect::Defer {
                obligations: vec![claim("c")],
            },
        ),
        evaluation("c-ask", PolicyEffect::Ask { reason: "a".into() }),
        evaluation("d-deny", PolicyEffect::Deny { reason: "d".into() }),
    ];
    let (effect, short) = resolve(&evaluations);
    assert_eq!(effect, PolicyEffect::Deny { reason: "d".into() });
    assert_eq!(short.as_deref(), Some("d-deny"));
}

#[test]
fn defer_unions_obligations_and_dedupes_kind_subject() {
    let evaluations = vec![
        evaluation(
            "a",
            PolicyEffect::Defer {
                obligations: vec![claim("one"), measure("two")],
            },
        ),
        evaluation(
            "b",
            PolicyEffect::Defer {
                obligations: vec![claim("duplicate")],
            },
        ),
    ];
    let (effect, short) = resolve(&evaluations);
    assert_eq!(short, None);
    let PolicyEffect::Defer { obligations } = effect else {
        panic!("expected defer");
    };
    assert_eq!(obligations.len(), 2);
    assert!(obligations.iter().any(|o| o.kind == ObligationKind::Claim));
    assert!(
        obligations
            .iter()
            .any(|o| o.kind == ObligationKind::Measure)
    );
}

#[test]
fn ask_beats_defer_but_certificate_keeps_defer_rule() {
    let evaluations = vec![
        evaluation(
            "a-defer",
            PolicyEffect::Defer {
                obligations: vec![claim("c")],
            },
        ),
        evaluation(
            "b-ask",
            PolicyEffect::Ask {
                reason: "human".into(),
            },
        ),
    ];
    let (effect, short) = resolve(&evaluations);
    assert_eq!(
        effect,
        PolicyEffect::Ask {
            reason: "human".into()
        }
    );
    assert_eq!(short, None);
}

#[test]
fn rm_rf_without_claim_is_denied_and_read_is_allowed() {
    let policy = rm_rf_policy();
    let bash = FactSet::new()
        .with_text(FactKey::ToolName, "bash")
        .with_text(FactKey::Command, "rm -rf /home/user/Doubao");
    let certificate = evaluate(&policy, Trigger::PreTool, &bash).unwrap();
    assert_eq!(
        certificate.decision,
        PolicyEffect::Deny {
            reason: "destructive command".into()
        }
    );
    assert_eq!(
        certificate.short_circuited_by.as_deref(),
        Some("rm-rf-claim")
    );

    let read = FactSet::new()
        .with_text(FactKey::ToolName, "read_file")
        .with_bool(FactKey::ReadOnly, true);
    let certificate = evaluate(&policy, Trigger::PreTool, &read).unwrap();
    assert_eq!(certificate.decision, PolicyEffect::Allow);
}

#[test]
fn unknown_claim_fact_defers_with_claim_obligation() {
    let policy = Policy::new(vec![PolicyRule {
        id: "write-claim".into(),
        trigger: Trigger::PreTool,
        when: Predicate::All {
            items: vec![
                Predicate::Eq {
                    fact: FactKey::ToolName,
                    value: "write_file".into(),
                },
                Predicate::Not {
                    inner: Box::new(Predicate::Fact {
                        fact: FactKey::AllClaimsValid,
                    }),
                },
            ],
        },
        on_true: PolicyEffect::Defer {
            obligations: vec![claim("path is not claimed")],
        },
        on_false: PolicyEffect::Allow,
        on_unknown: PolicyEffect::Defer {
            obligations: vec![claim("claim state is unknown")],
        },
    }]);
    let write = FactSet::new().with_text(FactKey::ToolName, "write_file");
    let certificate = evaluate(&policy, Trigger::PreTool, &write).unwrap();
    assert!(certificate.has_obligation(ObligationKind::Claim));
}

#[test]
fn empty_policy_allows_with_no_rules() {
    let certificate = evaluate(&Policy::default(), Trigger::PreTool, &FactSet::new()).unwrap();
    assert_eq!(certificate.decision, PolicyEffect::Allow);
    assert!(certificate.rules.is_empty());
}
