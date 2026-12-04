use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use trit_host::{
    AgentError, AgentHost, FactKey, ObligationSubject, Policy, PolicyEffect, PolicyObligation,
    PolicyRule, PolicyTools, PolicyTrigger, Predicate, Proposal, ScriptedModel, ScriptedTools,
    SessionEvent, SessionLog, ToolExecutor, ToolOutcome, ToolRequest, WriteClaim,
    admission_obligations,
};
use trit_orch::{ObligationKind, RiskKey, RiskSignal};
use trit_reasonix::{ClaimRequest, CriterionKind, CriterionRequest, TurnSpec};

struct ProbeTools {
    calls: Arc<AtomicUsize>,
}

impl ProbeTools {
    fn new() -> (Self, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Self {
                calls: Arc::clone(&calls),
            },
            calls,
        )
    }
}

impl ToolExecutor for ProbeTools {
    fn execute(&mut self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutcome {
            call_id: request.call_id.clone(),
            tool: request.tool.clone(),
            command: request.command.clone(),
            passed: true,
            written_paths: request.paths.clone(),
            output: "ok".into(),
            ..ToolOutcome::default()
        })
    }
}

fn rm_rf_policy() -> Policy {
    Policy::new(vec![PolicyRule {
        id: "rm-rf".into(),
        trigger: PolicyTrigger::PreTool,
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
            obligations: vec![PolicyObligation::new(
                ObligationKind::Claim,
                ObligationSubject::Paths,
                "command facts unavailable",
            )],
        },
    }])
}

fn write_policy() -> Policy {
    Policy::new(vec![PolicyRule {
        id: "write-claim".into(),
        trigger: PolicyTrigger::PreTool,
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
            obligations: vec![PolicyObligation::new(
                ObligationKind::Claim,
                ObligationSubject::Paths,
                "write path is not claimed",
            )],
        },
        on_false: PolicyEffect::Allow,
        on_unknown: PolicyEffect::Defer {
            obligations: vec![PolicyObligation::new(
                ObligationKind::Claim,
                ObligationSubject::Paths,
                "claim state is unknown",
            )],
        },
    }])
}

fn decision_of(events: &[SessionEvent]) -> &PolicyEffect {
    let SessionEvent::PolicyDecided { certificate } = &events[0] else {
        panic!("expected PolicyDecided, got {:?}", events[0]);
    };
    &certificate.decision
}

#[test]
fn rm_rf_without_claim_is_blocked_before_inner_tool() {
    let (probe, calls) = ProbeTools::new();
    let mut tools = PolicyTools::new(probe, Arc::new(rm_rf_policy()));
    let outcome = tools
        .execute(&ToolRequest::shell("c1", "rm -rf /home/user/Doubao"))
        .unwrap();
    assert!(!outcome.passed);
    assert!(outcome.output.contains("policy denied"), "{outcome:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 0, "内层工具不能被执行");

    let events = tools.take_events();
    assert_eq!(events.len(), 1);
    assert!(matches!(
        decision_of(&events),
        PolicyEffect::Deny { reason } if reason == "destructive command"
    ));
    let SessionEvent::PolicyDecided { certificate } = &events[0] else {
        unreachable!();
    };
    assert!(certificate.verify_id());
    let command = certificate
        .facts
        .text(FactKey::Command)
        .unwrap()
        .expect("command fact present");
    assert!(command.starts_with("sha256:"), "证书必须脱敏: {command}");
}

#[test]
fn write_without_claim_defers_with_claim_obligation() {
    let (probe, calls) = ProbeTools::new();
    let mut tools = PolicyTools::new(probe, Arc::new(write_policy()));
    let outcome = tools
        .execute(&ToolRequest::write("c2", "write_file", "out/a.txt", "x"))
        .unwrap();
    assert!(!outcome.passed);
    assert!(
        outcome.output.contains("policy requires claim"),
        "{outcome:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let pending = tools.take_pending_obligations();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].kind, ObligationKind::Claim);
    assert_eq!(
        pending[0].subject,
        ObligationSubject::Literal {
            value: "out/a.txt".into()
        }
    );

    let events = tools.take_events();
    let SessionEvent::PolicyDecided { certificate } = &events[0] else {
        panic!("expected policy certificate");
    };
    assert!(certificate.has_obligation(ObligationKind::Claim));
}

#[test]
fn read_file_is_allowed_and_inner_runs() {
    let (probe, calls) = ProbeTools::new();
    let mut tools = PolicyTools::new(probe, Arc::new(write_policy()));
    let outcome = tools
        .execute(&ToolRequest::read("c3", "out/a.txt"))
        .unwrap();
    assert!(outcome.passed);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let events = tools.take_events();
    assert!(matches!(decision_of(&events), PolicyEffect::Allow));
}

#[test]
fn write_inside_claim_is_allowed() {
    let root = trit_test_support::TempDir::new("policy-claim").unwrap();
    std::fs::create_dir_all(root.path().join("out")).unwrap();
    let claim = WriteClaim::new(root.path(), vec![PathBuf::from("out")]).unwrap();
    let (probe, calls) = ProbeTools::new();
    let mut tools = PolicyTools::new(probe, Arc::new(write_policy())).with_claim(Some(claim));
    let outcome = tools
        .execute(&ToolRequest::write("c4", "write_file", "out/a.txt", "x"))
        .unwrap();
    assert!(outcome.passed);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let events = tools.take_events();
    assert!(matches!(decision_of(&events), PolicyEffect::Allow));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn policy_obligations_map_to_admission_obligations() {
    let pending = [PolicyObligation::new(
        ObligationKind::Claim,
        ObligationSubject::Paths,
        "claim it",
    )];
    let mapped = admission_obligations("task-1", &pending);
    assert_eq!(mapped.len(), 1);
    assert_eq!(mapped[0].kind, ObligationKind::Claim);
    assert_eq!(mapped[0].task, "task-1");
    assert_eq!(mapped[0].subject, "paths");
}

#[test]
fn host_reports_defer_obligation_in_turn_rebasis() {
    let root = trit_test_support::TempDir::new("policy-defer").unwrap();
    let session_path = root.path().join("session.jsonl");
    let model = ScriptedModel::new(vec![
        Proposal {
            tool_calls: vec![ToolRequest::write("c1", "write_file", "out/a.txt", "x")],
            ..Proposal::default()
        },
        Proposal {
            completion: Some(ClaimRequest {
                criteria: vec![CriterionRequest {
                    id: "manual".into(),
                    kind: CriterionKind::Manual,
                }],
            }),
            ..Proposal::default()
        },
    ]);
    let tools =
        PolicyTools::new(ScriptedTools::new(vec![]), Arc::new(write_policy())).with_task("task-1");
    let mut host = AgentHost::new(model, tools).with_max_steps(2);
    let turn = TurnSpec {
        task: "task-1".into(),
        objective: "write without a claim".into(),
        constraints: vec![],
        stop_when: vec![],
        min_assertions: 1,
        max_tokens: 1000,
    };
    let mut log = SessionLog::open(&session_path).unwrap();
    let outcome = host.run_turn_with_session(&turn, &mut log).unwrap();
    assert!(!outcome.receipts[0].passed);
    assert!(outcome.rebasis.iter().any(|obligation| {
        obligation.kind == ObligationKind::Claim
            && obligation.subject == "out/a.txt"
            && obligation.task == "task-1"
    }));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn host_logs_policy_certificate_for_a_blocked_rm_rf() {
    let root = trit_test_support::TempDir::new("policy-host").unwrap();
    let session_path = root.path().join("session.jsonl");
    let model = ScriptedModel::new(vec![
        Proposal {
            tool_calls: vec![ToolRequest::shell("c1", "rm -rf /home/user/Doubao")],
            ..Proposal::default()
        },
        Proposal {
            completion: Some(ClaimRequest {
                criteria: vec![CriterionRequest {
                    id: "manual".into(),
                    kind: CriterionKind::Manual,
                }],
            }),
            ..Proposal::default()
        },
    ]);
    let tools =
        PolicyTools::new(ScriptedTools::new(vec![]), Arc::new(rm_rf_policy())).with_task("task-1");
    let mut host = AgentHost::new(model, tools).with_max_steps(2);
    let turn = TurnSpec {
        task: "task-1".into(),
        objective: "block rm -rf".into(),
        constraints: vec![],
        stop_when: vec![],
        min_assertions: 1,
        max_tokens: 1000,
    };
    let mut log = SessionLog::open(&session_path).unwrap();
    let outcome = host.run_turn_with_session(&turn, &mut log).unwrap();
    assert_eq!(outcome.receipts.len(), 1);
    assert!(!outcome.receipts[0].passed);

    let records = log.load().unwrap();
    assert!(records.iter().any(|record| {
        matches!(
            &record.event,
            SessionEvent::PolicyDecided { certificate }
                if matches!(certificate.decision, PolicyEffect::Deny { .. })
        )
    }));
    assert!(records.iter().any(|record| {
        matches!(
            &record.event,
            SessionEvent::ToolCompleted { outcome, .. } if !outcome.passed
        )
    }));
    let _ = std::fs::remove_dir_all(root);
}

fn risk_signal(p_safe_bp: Option<u32>, samples: u64) -> RiskSignal {
    RiskSignal {
        key: RiskKey::new("test-action"),
        samples,
        min_samples: 8,
        p_safe_bp,
    }
}

#[test]
fn unknown_risk_defers_before_inner_tool() {
    let (probe, calls) = ProbeTools::new();
    let mut tools =
        PolicyTools::new(probe, Arc::new(Policy::default())).with_risk_signal(risk_signal(None, 2));
    let outcome = tools
        .execute(&ToolRequest::read("risk-1", "out/a.txt"))
        .unwrap();
    assert!(!outcome.passed);
    assert!(
        outcome.output.contains("policy requires defer"),
        "{outcome:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let pending = tools.take_pending_obligations();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].kind, ObligationKind::Defer);
    assert_eq!(pending[0].subject, ObligationSubject::Task);

    let events = tools.take_events();
    let SessionEvent::PolicyDecided { certificate } = &events[0] else {
        panic!("expected policy certificate");
    };
    assert!(matches!(certificate.decision, PolicyEffect::Defer { .. }));
    assert_eq!(certificate.risk.as_ref().unwrap().samples, 2);
    assert!(certificate.risk.as_ref().unwrap().is_unknown());
    assert!(certificate.verify_id());
}

#[test]
fn unsafe_risk_escalates_before_inner_tool() {
    let (probe, calls) = ProbeTools::new();
    let mut tools = PolicyTools::new(probe, Arc::new(Policy::default()))
        .with_risk_signal(risk_signal(Some(8_000), 8));
    let outcome = tools
        .execute(&ToolRequest::read("risk-2", "out/a.txt"))
        .unwrap();
    assert!(!outcome.passed);
    assert!(
        outcome.output.contains("policy requires escalate"),
        "{outcome:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let pending = tools.take_pending_obligations();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].kind, ObligationKind::Escalate);
    assert_eq!(pending[0].subject, ObligationSubject::Task);

    let events = tools.take_events();
    let SessionEvent::PolicyDecided { certificate } = &events[0] else {
        panic!("expected policy certificate");
    };
    assert_eq!(certificate.risk.as_ref().unwrap().p_safe_bp, Some(8_000));
    assert!(matches!(certificate.decision, PolicyEffect::Defer { .. }));
    assert!(certificate.verify_id());
}

#[test]
fn safe_risk_leaves_policy_allow_unchanged() {
    let (probe, calls) = ProbeTools::new();
    let mut tools = PolicyTools::new(probe, Arc::new(Policy::default()))
        .with_risk_signal(risk_signal(Some(9_500), 8));
    let outcome = tools
        .execute(&ToolRequest::read("risk-3", "out/a.txt"))
        .unwrap();
    assert!(outcome.passed);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(tools.take_pending_obligations().is_empty());

    let events = tools.take_events();
    let SessionEvent::PolicyDecided { certificate } = &events[0] else {
        panic!("expected policy certificate");
    };
    assert!(matches!(certificate.decision, PolicyEffect::Allow));
    assert_eq!(certificate.risk.as_ref().unwrap().p_safe_bp, Some(9_500));
}

#[test]
fn risk_merges_with_existing_defer_and_deduplicates() {
    let risk = risk_signal(None, 2);
    let same_obligation = PolicyObligation::new(
        ObligationKind::Defer,
        ObligationSubject::Task,
        "risk samples 2 below floor 8; defer until more observations",
    );
    let policy = Policy::new(vec![PolicyRule {
        id: "always-defer".into(),
        trigger: PolicyTrigger::PreTool,
        when: Predicate::Eq {
            fact: FactKey::ToolName,
            value: "read_file".into(),
        },
        on_true: PolicyEffect::Defer {
            obligations: vec![same_obligation],
        },
        on_false: PolicyEffect::Allow,
        on_unknown: PolicyEffect::Allow,
    }]);
    let (probe, calls) = ProbeTools::new();
    let mut tools = PolicyTools::new(probe, Arc::new(policy)).with_risk_signal(risk);
    let outcome = tools
        .execute(&ToolRequest::read("risk-merge", "out/a.txt"))
        .unwrap();
    assert!(!outcome.passed);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(tools.take_pending_obligations().len(), 1);

    let events = tools.take_events();
    let SessionEvent::PolicyDecided { certificate } = &events[0] else {
        panic!("expected policy certificate");
    };
    let PolicyEffect::Defer { obligations } = &certificate.decision else {
        panic!("expected defer");
    };
    assert_eq!(obligations.len(), 1);
    assert_eq!(obligations[0].kind, ObligationKind::Defer);
}

#[test]
fn risk_downgrades_warn_to_defer() {
    let policy = Policy::new(vec![PolicyRule {
        id: "warn-read".into(),
        trigger: PolicyTrigger::PreTool,
        when: Predicate::Eq {
            fact: FactKey::ToolName,
            value: "read_file".into(),
        },
        on_true: PolicyEffect::Warn {
            message: "read is audited".into(),
        },
        on_false: PolicyEffect::Allow,
        on_unknown: PolicyEffect::Allow,
    }]);
    let (probe, calls) = ProbeTools::new();
    let mut tools =
        PolicyTools::new(probe, Arc::new(policy)).with_risk_signal(risk_signal(Some(8_000), 8));
    let outcome = tools
        .execute(&ToolRequest::read("risk-warn", "out/a.txt"))
        .unwrap();
    assert!(!outcome.passed);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let pending = tools.take_pending_obligations();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].kind, ObligationKind::Escalate);

    let events = tools.take_events();
    let SessionEvent::PolicyDecided { certificate } = &events[0] else {
        panic!("expected policy certificate");
    };
    assert!(matches!(certificate.decision, PolicyEffect::Defer { .. }));
}

#[test]
fn risk_does_not_override_policy_deny() {
    let (probe, calls) = ProbeTools::new();
    let mut tools = PolicyTools::new(probe, Arc::new(rm_rf_policy()))
        .with_risk_signal(risk_signal(Some(1_000), 8));
    let outcome = tools
        .execute(&ToolRequest::shell("risk-4", "rm -rf /home/user/Doubao"))
        .unwrap();
    assert!(!outcome.passed);
    assert!(outcome.output.contains("policy denied"), "{outcome:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(tools.take_pending_obligations().is_empty());

    let events = tools.take_events();
    let SessionEvent::PolicyDecided { certificate } = &events[0] else {
        panic!("expected policy certificate");
    };
    assert!(matches!(certificate.decision, PolicyEffect::Deny { .. }));
    assert_eq!(certificate.risk.as_ref().unwrap().p_safe_bp, Some(1_000));
}
