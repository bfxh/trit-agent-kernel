use trit_core::Ternary;
use trit_orch::ObligationKind;
use trit_policy::{
    FactKey, FactSet, Policy, PolicyEffect, PolicyRule, Predicate, Trigger, evaluate,
};

fn simple_rule(id: &str, tool: &str) -> PolicyRule {
    PolicyRule {
        id: id.into(),
        trigger: Trigger::PreTool,
        when: Predicate::Eq {
            fact: FactKey::ToolName,
            value: tool.into(),
        },
        on_true: PolicyEffect::Deny {
            reason: format!("deny {tool}"),
        },
        on_false: PolicyEffect::Allow,
        on_unknown: PolicyEffect::Defer {
            obligations: vec![trit_policy::PolicyObligation::new(
                ObligationKind::Defer,
                trit_policy::ObligationSubject::Task,
                "unknown",
            )],
        },
    }
}

fn bash_facts(command: &str) -> FactSet {
    FactSet::new()
        .with_text(FactKey::ToolName, "bash")
        .with_text(FactKey::Command, command)
        .with_bool(FactKey::ReadOnly, false)
}

#[test]
fn certificate_is_deterministic_and_verifiable() {
    let policy = Policy::new(vec![simple_rule("r1", "bash")]);
    let facts = bash_facts("rm -rf /tmp/x");
    let first = evaluate(&policy, Trigger::PreTool, &facts).unwrap();
    let second = evaluate(&policy, Trigger::PreTool, &facts).unwrap();
    assert_eq!(
        first.canonical_json().unwrap(),
        second.canonical_json().unwrap()
    );
    assert!(first.verify_id());
    assert!(first.certificate_id.starts_with("sha256:"));
}

#[test]
fn rule_order_does_not_change_policy_hash_or_certificate() {
    let facts = bash_facts("rm -rf /tmp/x");
    let left = Policy::new(vec![simple_rule("b", "bash"), simple_rule("a", "bash")]);
    let right = Policy::new(vec![simple_rule("a", "bash"), simple_rule("b", "bash")]);
    assert_eq!(left.hash().unwrap(), right.hash().unwrap());
    let left_cert = evaluate(&left, Trigger::PreTool, &facts).unwrap();
    let right_cert = evaluate(&right, Trigger::PreTool, &facts).unwrap();
    assert_eq!(
        left_cert.canonical_json().unwrap(),
        right_cert.canonical_json().unwrap()
    );
    assert_eq!(left_cert.short_circuited_by.as_deref(), Some("a"));
}

#[test]
fn certificate_redacts_command_and_reseals() {
    let policy = Policy::new(vec![simple_rule("r1", "bash")]);
    let command = "rm -rf /home/user/secret";
    let mut certificate = evaluate(&policy, Trigger::PreTool, &bash_facts(command)).unwrap();
    assert!(certificate.canonical_json().unwrap().contains(command));
    let digest = certificate.redact_command().expect("command redacted");
    assert!(digest.starts_with("sha256:"));
    let json = certificate.canonical_json().unwrap();
    assert!(!json.contains(command), "{json}");
    assert!(json.contains(&digest), "{json}");
    assert!(certificate.verify_id());
}

#[test]
fn unknown_fact_name_fails_at_load_time() {
    let json = r#"{
        "schema": "trit.policy/1",
        "rules": [{
            "id": "bad",
            "trigger": "pre_tool",
            "when": {"op": "fact", "fact": "no_such_fact"},
            "on_true": {"kind": "allow"},
            "on_false": {"kind": "allow"}
        }]
    }"#;
    let error = Policy::from_json_str(json).unwrap_err();
    assert!(error.to_string().contains("no_such_fact"), "{error}");
}

#[test]
fn omitted_on_false_fails_at_load_time() {
    let json = r#"{
        "schema": "trit.policy/1",
        "rules": [{
            "id": "silent-allow",
            "trigger": "pre_tool",
            "when": {"op": "fact", "fact": "tool_name"},
            "on_true": {"kind": "deny", "reason": "no"}
        }]
    }"#;
    let error = Policy::from_json_str(json).unwrap_err();
    assert!(error.to_string().contains("on_false"), "{error}");
}

#[test]
fn omitted_on_unknown_defaults_to_defer_not_allow() {
    let json = r#"{
        "schema": "trit.policy/1",
        "rules": [{
            "id": "claim",
            "trigger": "pre_tool",
            "when": {"op": "fact", "fact": "all_claims_valid"},
            "on_true": {"kind": "allow"},
            "on_false": {"kind": "allow"}
        }]
    }"#;
    let policy = Policy::from_json_str(json).unwrap();
    let certificate = evaluate(&policy, Trigger::PreTool, &FactSet::new()).unwrap();
    assert!(certificate.has_obligation(ObligationKind::Defer));
}

#[test]
fn const_rule_can_make_explicit_deny_without_facts() {
    let policy = Policy::new(vec![PolicyRule {
        id: "always-deny".into(),
        trigger: Trigger::PreTool,
        when: Predicate::Const {
            value: Ternary::True,
        },
        on_true: PolicyEffect::Deny {
            reason: "no tools".into(),
        },
        on_false: PolicyEffect::Allow,
        on_unknown: PolicyEffect::Deny {
            reason: "unknown is closed".into(),
        },
    }]);
    let certificate = evaluate(&policy, Trigger::PreTool, &FactSet::new()).unwrap();
    assert_eq!(
        certificate.decision,
        PolicyEffect::Deny {
            reason: "no tools".into()
        }
    );
}
