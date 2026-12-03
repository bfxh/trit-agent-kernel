use trit_core::Ternary;
use trit_policy::{FactKey, FactSet, Predicate, evaluate_predicate};

fn facts(a: Option<bool>, b: Option<bool>) -> FactSet {
    let mut facts = FactSet::new();
    if let Some(value) = a {
        facts.insert(FactKey::ReadOnly, trit_policy::FactValue::Bool(value));
    }
    if let Some(value) = b {
        facts.insert(FactKey::AllClaimsValid, trit_policy::FactValue::Bool(value));
    }
    facts
}

fn tri(value: Option<bool>) -> Ternary {
    value.map_or(Ternary::Unknown, Ternary::from)
}

#[test]
fn k3_all_any_not_are_exhaustive() {
    for a in [Some(false), None, Some(true)] {
        for b in [Some(false), None, Some(true)] {
            let facts = facts(a, b);
            let all = Predicate::All {
                items: vec![
                    Predicate::Fact {
                        fact: FactKey::ReadOnly,
                    },
                    Predicate::Fact {
                        fact: FactKey::AllClaimsValid,
                    },
                ],
            };
            let any = Predicate::Any {
                items: vec![
                    Predicate::Fact {
                        fact: FactKey::ReadOnly,
                    },
                    Predicate::Fact {
                        fact: FactKey::AllClaimsValid,
                    },
                ],
            };
            assert_eq!(
                evaluate_predicate(&all, &facts).unwrap(),
                tri(a) & tri(b),
                "all({a:?}, {b:?})"
            );
            assert_eq!(
                evaluate_predicate(&any, &facts).unwrap(),
                tri(a) | tri(b),
                "any({a:?}, {b:?})"
            );
            assert_eq!(
                evaluate_predicate(
                    &Predicate::Not {
                        inner: Box::new(Predicate::Fact {
                            fact: FactKey::ReadOnly,
                        }),
                    },
                    &facts,
                )
                .unwrap(),
                !tri(a),
                "not({a:?})"
            );
        }
    }
}

#[test]
fn missing_fact_is_unknown_not_false() {
    let facts = FactSet::new();
    assert_eq!(
        evaluate_predicate(
            &Predicate::Fact {
                fact: FactKey::ReadOnly,
            },
            &facts,
        )
        .unwrap(),
        Ternary::Unknown
    );
    assert_eq!(
        evaluate_predicate(
            &Predicate::Eq {
                fact: FactKey::ToolName,
                value: "bash".into(),
            },
            &facts,
        )
        .unwrap(),
        Ternary::Unknown
    );
    assert_eq!(
        evaluate_predicate(
            &Predicate::Contains {
                fact: FactKey::Command,
                needle: "rm -rf".into(),
            },
            &facts,
        )
        .unwrap(),
        Ternary::Unknown
    );
}

#[test]
fn text_predicates_only_return_known_when_fact_is_present() {
    let facts = FactSet::new()
        .with_text(FactKey::ToolName, "bash")
        .with_text(FactKey::Command, "rm -rf /tmp/x");
    assert_eq!(
        evaluate_predicate(
            &Predicate::Eq {
                fact: FactKey::ToolName,
                value: "bash".into(),
            },
            &facts,
        )
        .unwrap(),
        Ternary::True
    );
    assert_eq!(
        evaluate_predicate(
            &Predicate::Eq {
                fact: FactKey::ToolName,
                value: "read_file".into(),
            },
            &facts,
        )
        .unwrap(),
        Ternary::False
    );
    assert_eq!(
        evaluate_predicate(
            &Predicate::Contains {
                fact: FactKey::Command,
                needle: "rm -rf".into(),
            },
            &facts,
        )
        .unwrap(),
        Ternary::True
    );
}

#[test]
fn wrong_fact_type_is_error_not_unknown() {
    let facts = FactSet::new().with_text(FactKey::ReadOnly, "true");
    let error = evaluate_predicate(
        &Predicate::Fact {
            fact: FactKey::ReadOnly,
        },
        &facts,
    )
    .unwrap_err();
    assert!(error.to_string().contains("expected bool"), "{error}");
}
