use trit_host::PrefixSignal;
use trit_host::{
    AgentError, AgentHost, CacheObservation, ContextPlan, ContextPlanner, ContextPolicy,
    ContextReceipt, InclusionReceipt, ProviderModel, ProviderResponse, ScriptedProvider,
    ScriptedTools, SessionEvent, SessionLog, ToolOutcome, ToolRequest, TurnContext,
    replay_projection,
};
use trit_orch::{EvidenceVerdict, ObligationKind, TaskBrief, Ternary};
use trit_reasonix::{ClaimRequest, CriterionKind, CriterionRequest, HostUsage, TurnSpec};

fn turn() -> TurnSpec {
    TurnSpec {
        task: "turn-1".into(),
        objective: "fix bug".into(),
        constraints: vec!["do not touch schema".into()],
        stop_when: vec![],
        min_assertions: 1,
        max_tokens: 10_000,
    }
}

#[test]
fn provider_model_receives_brief_tools_and_receipts() {
    let provider = ScriptedProvider::new(vec![
        ProviderResponse {
            tool_calls: vec![ToolRequest::verification("call-1", "cargo test")],
            completion: None,
            usage: HostUsage {
                prompt_tokens: 10,
                completion_tokens: 1,
                cache_hit_tokens: 8,
                cache_miss_tokens: 2,
                estimated: false,
            },
            prefix: None,
            context: None,
            text: None,
            reasoning: None,
        },
        ProviderResponse {
            tool_calls: vec![],
            completion: Some(ClaimRequest {
                criteria: vec![CriterionRequest {
                    id: "c1".into(),
                    kind: CriterionKind::Verification {
                        command: "cargo test".into(),
                        call_id: Some("call-1".into()),
                    },
                }],
            }),
            usage: HostUsage {
                prompt_tokens: 5,
                completion_tokens: 1,
                cache_hit_tokens: 0,
                cache_miss_tokens: 5,
                estimated: true,
            },
            prefix: None,
            context: None,
            text: None,
            reasoning: None,
        },
    ]);
    let tools = ScriptedTools::new(vec![ToolOutcome {
        call_id: "call-1".into(),
        tool: "bash".into(),
        command: Some("cargo test".into()),
        passed: true,
        exit_code: Some(0),
        assertions: 1,
        written_paths: vec![],
        in_doubt: false,
        output: String::new(),
    }]);
    let mut host = AgentHost::new(ProviderModel::new(provider), tools);
    let outcome = host.run_turn(&turn()).unwrap();

    assert_eq!(outcome.judgment.verdict, EvidenceVerdict::Proved);
    assert!(outcome.usage.estimated);

    let requests = host.model().provider().requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].brief.guidance.objective, "fix bug");
    assert_eq!(
        requests[0].brief.guidance.constraints,
        ["do not touch schema"]
    );
    assert!(
        requests[0]
            .tools
            .iter()
            .any(|tool| tool.name == "read_file")
    );
    assert!(
        !requests[0]
            .tools
            .iter()
            .any(|tool| tool.name == "context_read")
    );
    assert!(requests[0].receipts.is_empty());
    assert_eq!(requests[0].step, 0);

    assert_eq!(requests[1].step, 1);
    assert_eq!(requests[1].receipts.len(), 1);
    assert_eq!(requests[1].usage.fresh, 2);
    assert_eq!(requests[1].usage.cached, 8);
    assert_eq!(requests[1].usage.output, 1);
}

#[test]
fn verification_bound_to_another_call_stays_unproved() {
    let provider = ScriptedProvider::new(vec![
        ProviderResponse {
            tool_calls: vec![ToolRequest::verification("call-1", "cargo test")],
            completion: None,
            usage: HostUsage {
                prompt_tokens: 1,
                completion_tokens: 1,
                cache_hit_tokens: 0,
                cache_miss_tokens: 1,
                estimated: true,
            },
            prefix: None,
            context: None,
            text: None,
            reasoning: None,
        },
        ProviderResponse {
            tool_calls: vec![],
            completion: Some(ClaimRequest {
                criteria: vec![CriterionRequest {
                    id: "c1".into(),
                    kind: CriterionKind::Verification {
                        command: "cargo test".into(),
                        call_id: Some("call-2".into()),
                    },
                }],
            }),
            usage: HostUsage {
                prompt_tokens: 1,
                completion_tokens: 1,
                cache_hit_tokens: 0,
                cache_miss_tokens: 1,
                estimated: true,
            },
            prefix: None,
            context: None,
            text: None,
            reasoning: None,
        },
    ]);
    let tools = ScriptedTools::new(vec![ToolOutcome {
        call_id: "call-1".into(),
        tool: "bash".into(),
        command: Some("cargo test".into()),
        passed: true,
        exit_code: Some(0),
        assertions: 3,
        written_paths: vec![],
        in_doubt: false,
        output: String::new(),
    }]);
    let mut host = AgentHost::new(ProviderModel::new(provider), tools);
    let outcome = host.run_turn(&turn()).unwrap();
    assert_ne!(
        outcome.judgment.verdict,
        EvidenceVerdict::Proved,
        "绑定到别的调用不能背书"
    );
}

#[test]
fn prefix_change_emits_rebasis_obligation() {
    let provider = ScriptedProvider::new(vec![ProviderResponse {
        tool_calls: vec![],
        completion: Some(ClaimRequest {
            criteria: vec![CriterionRequest {
                id: "m1".into(),
                kind: CriterionKind::Manual,
            }],
        }),
        usage: HostUsage::default(),
        prefix: Some(PrefixSignal {
            changed: true,
            reasons: vec!["compaction".into()],
        }),
        context: None,
        text: None,
        reasoning: None,
    }]);
    let mut host = AgentHost::new(ProviderModel::new(provider), ScriptedTools::new(vec![]));
    let outcome = host.run_turn(&turn()).unwrap();
    assert_eq!(outcome.rebasis.len(), 1, "ORCH_AGENT_REBASIS");
    assert_eq!(outcome.rebasis[0].kind, ObligationKind::Rebasis);
    assert_eq!(outcome.rebasis[0].subject, "prefix");
}

/// reasoning 既进台账事件，也参与「空提议」判据。
///
/// 这条走 `AgentHost::run_turn`，不是只测解析函数：判据在宿主侧，解析侧填了字段
/// 但宿主没接上，同样是「非流式丢 thinking」。纯思考的一轮必须活到下一步
/// （报 `ModelExhausted`），而不是被判成 `EmptyProposal` 直接中止。
#[test]
fn reasoning_only_proposal_reaches_ledger_and_is_not_empty() {
    let provider = ScriptedProvider::new(vec![ProviderResponse {
        tool_calls: vec![],
        completion: None,
        usage: HostUsage::default(),
        prefix: None,
        context: None,
        text: None,
        reasoning: Some("只想了一段".into()),
    }]);
    let path = std::env::temp_dir().join(format!(
        "trit-reasoning-only-{}-{:?}.jsonl",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_file(&path);
    let mut log = SessionLog::open(&path).unwrap();
    let mut host = AgentHost::new(ProviderModel::new(provider), ScriptedTools::new(vec![]));
    let error = host.run_turn_with_session(&turn(), &mut log).unwrap_err();
    assert_eq!(
        error,
        AgentError::ModelExhausted,
        "纯思考不该被判空提议：{error}"
    );
    let events = log.load().unwrap();
    let recorded = events.iter().find_map(|record| match &record.event {
        SessionEvent::Proposal { reasoning, .. } => reasoning.clone(),
        _ => None,
    });
    assert_eq!(
        recorded.as_deref(),
        Some("只想了一段"),
        "reasoning 必须落进 session 台账"
    );
    let _ = std::fs::remove_file(&path);
}

fn inclusion_receipt(fingerprint: &str) -> ContextReceipt {
    ContextReceipt {
        inclusion: Some(InclusionReceipt {
            project: "p1".into(),
            session: "s1".into(),
            prefix_fingerprint: fingerprint.into(),
            handles: vec!["C1".into()],
            refs: vec!["doc".into()],
            estimated_tokens: 10,
            hit_potential: trit_orch::Ternary::True,
        }),
        delivery: None,
        cache: None,
    }
}

#[test]
fn local_prefix_fingerprint_change_emits_rebasis_without_provider_signal() {
    let provider = ScriptedProvider::new(vec![
        ProviderResponse {
            tool_calls: vec![],
            completion: Some(ClaimRequest {
                criteria: vec![CriterionRequest {
                    id: "m1".into(),
                    kind: CriterionKind::Manual,
                }],
            }),
            usage: HostUsage::default(),
            prefix: None,
            context: Some(inclusion_receipt("fnv1a64:first")),
            text: None,
            reasoning: None,
        },
        ProviderResponse {
            tool_calls: vec![],
            completion: Some(ClaimRequest {
                criteria: vec![CriterionRequest {
                    id: "m2".into(),
                    kind: CriterionKind::Manual,
                }],
            }),
            usage: HostUsage::default(),
            prefix: None,
            context: Some(inclusion_receipt("fnv1a64:second")),
            text: None,
            reasoning: None,
        },
    ]);
    let mut host = AgentHost::new(ProviderModel::new(provider), ScriptedTools::new(vec![]));
    let first = host.run_turn(&turn()).unwrap();
    assert!(first.rebasis.is_empty());
    let second = host.run_turn(&turn()).unwrap();
    assert_eq!(second.rebasis.len(), 1);
    assert_eq!(second.rebasis[0].kind, ObligationKind::Rebasis);
    assert_eq!(second.rebasis[0].subject, "prefix");
    assert!(second.rebasis[0].detail.contains("context_plan"));
}

fn verification_outcome(call_id: &str, command: &str) -> ToolOutcome {
    ToolOutcome {
        call_id: call_id.into(),
        tool: "bash".into(),
        command: Some(command.into()),
        passed: true,
        exit_code: Some(0),
        assertions: 1,
        written_paths: vec![],
        in_doubt: false,
        output: String::new(),
    }
}

#[test]
fn compacts_old_receipts_before_the_next_provider_call() {
    let provider = ScriptedProvider::new(vec![
        ProviderResponse {
            tool_calls: vec![
                ToolRequest::verification("call-1", "test1"),
                ToolRequest::verification("call-2", "test2"),
            ],
            completion: None,
            usage: HostUsage::default(),
            prefix: None,
            context: None,
            text: None,
            reasoning: None,
        },
        ProviderResponse {
            tool_calls: vec![ToolRequest::verification("call-3", "test3")],
            completion: Some(ClaimRequest {
                criteria: vec![CriterionRequest {
                    id: "c3".into(),
                    kind: CriterionKind::Verification {
                        command: "test3".into(),
                        call_id: None,
                    },
                }],
            }),
            usage: HostUsage::default(),
            prefix: None,
            context: None,
            text: None,
            reasoning: None,
        },
    ]);
    let tools = ScriptedTools::new(vec![
        verification_outcome("call-1", "test1"),
        verification_outcome("call-2", "test2"),
        verification_outcome("call-3", "test3"),
    ]);
    let mut host =
        AgentHost::new(ProviderModel::new(provider), tools).with_context(ContextPolicy {
            max_receipts: 1,
            max_chars: 100_000,
            max_output_chars: 1_000,
            ..Default::default()
        });
    let outcome = host.run_turn(&turn()).unwrap();
    assert_eq!(outcome.judgment.verdict, EvidenceVerdict::Proved);
    assert_eq!(outcome.receipts.len(), 3, "audit keeps all receipts");
    assert_eq!(outcome.brief.epoch, 1, "compaction rebases the task epoch");
    assert_eq!(host.context_projection().epoch(), 1);
    assert_eq!(
        host.context_projection().freshness(),
        Ternary::True,
        "verified evidence recovers freshness"
    );

    let requests = host.model().provider().requests();
    assert_eq!(requests[1].receipts.len(), 1, "ORCH_AGENT_CONTEXT_COMPACT");
    assert_eq!(requests[1].receipts[0].call_id, "call-2");
    assert!(
        requests[1]
            .context_digest
            .as_deref()
            .unwrap()
            .contains("已压缩 1")
    );
}

#[test]
fn compaction_epoch_invalidates_old_evidence() {
    let provider = ScriptedProvider::new(vec![
        ProviderResponse {
            tool_calls: vec![
                ToolRequest::verification("old-1", "test-old-1"),
                ToolRequest::verification("old-2", "test-old-2"),
            ],
            completion: None,
            usage: HostUsage::default(),
            prefix: None,
            context: None,
            text: None,
            reasoning: None,
        },
        ProviderResponse {
            tool_calls: vec![],
            completion: Some(ClaimRequest {
                criteria: vec![CriterionRequest {
                    id: "c-old".into(),
                    kind: CriterionKind::Verification {
                        command: "test-old-1".into(),
                        call_id: None,
                    },
                }],
            }),
            usage: HostUsage::default(),
            prefix: None,
            context: None,
            text: None,
            reasoning: None,
        },
    ]);
    let tools = ScriptedTools::new(vec![
        verification_outcome("old-1", "test-old-1"),
        verification_outcome("old-2", "test-old-2"),
    ]);
    let mut host =
        AgentHost::new(ProviderModel::new(provider), tools).with_context(ContextPolicy {
            max_receipts: 1,
            max_chars: 100_000,
            max_output_chars: 1_000,
            ..Default::default()
        });
    let outcome = host.run_turn(&turn()).unwrap();
    assert_eq!(outcome.receipts.len(), 2, "audit keeps old receipts");
    assert_ne!(
        outcome.judgment.verdict,
        EvidenceVerdict::Proved,
        "old epoch evidence must not back a post-compaction claim"
    );
    assert_eq!(host.context_projection().epoch(), 1);
    assert_eq!(
        host.context_projection().freshness(),
        Ternary::Unknown,
        "freshness stays unknown without new verified evidence"
    );
    assert_eq!(outcome.brief.epoch, 1);
}

#[test]
fn manual_freshness_recovery_keeps_completion_blocked() {
    let provider = ScriptedProvider::new(vec![
        ProviderResponse {
            tool_calls: vec![
                ToolRequest::verification("call-1", "test1"),
                ToolRequest::verification("call-2", "test2"),
            ],
            completion: None,
            usage: HostUsage::default(),
            prefix: None,
            context: None,
            text: None,
            reasoning: None,
        },
        ProviderResponse {
            tool_calls: vec![ToolRequest::verification("call-3", "test3")],
            completion: Some(ClaimRequest {
                criteria: vec![CriterionRequest {
                    id: "c3".into(),
                    kind: CriterionKind::Verification {
                        command: "test3".into(),
                        call_id: None,
                    },
                }],
            }),
            usage: HostUsage::default(),
            prefix: None,
            context: None,
            text: None,
            reasoning: None,
        },
    ]);
    let tools = ScriptedTools::new(vec![
        verification_outcome("call-1", "test1"),
        verification_outcome("call-2", "test2"),
        verification_outcome("call-3", "test3"),
    ]);
    let mut host = AgentHost::new(ProviderModel::new(provider), tools)
        .with_context(ContextPolicy {
            max_receipts: 1,
            max_chars: 100_000,
            max_output_chars: 1_000,
            ..Default::default()
        })
        .with_freshness_recovery(trit_host::FreshnessRecovery::Manual);
    let outcome = host.run_turn(&turn()).unwrap();
    assert_eq!(host.context_projection().freshness(), Ternary::Unknown);
    assert_ne!(outcome.judgment.verdict, EvidenceVerdict::Proved);
    assert_eq!(outcome.brief.epoch, 1);
}

#[test]
fn context_projection_replays_from_session_log() {
    let provider = ScriptedProvider::new(vec![
        ProviderResponse {
            tool_calls: vec![
                ToolRequest::verification("call-1", "test1"),
                ToolRequest::verification("call-2", "test2"),
            ],
            completion: None,
            usage: HostUsage::default(),
            prefix: None,
            context: None,
            text: None,
            reasoning: None,
        },
        ProviderResponse {
            tool_calls: vec![ToolRequest::verification("call-3", "test3")],
            completion: Some(ClaimRequest {
                criteria: vec![CriterionRequest {
                    id: "c3".into(),
                    kind: CriterionKind::Verification {
                        command: "test3".into(),
                        call_id: None,
                    },
                }],
            }),
            usage: HostUsage::default(),
            prefix: None,
            context: None,
            text: None,
            reasoning: None,
        },
    ]);
    let tools = ScriptedTools::new(vec![
        verification_outcome("call-1", "test1"),
        verification_outcome("call-2", "test2"),
        verification_outcome("call-3", "test3"),
    ]);
    let mut host =
        AgentHost::new(ProviderModel::new(provider), tools).with_context(ContextPolicy {
            max_receipts: 1,
            max_chars: 100_000,
            max_output_chars: 1_000,
            ..Default::default()
        });
    let path = std::env::temp_dir().join(format!(
        "trit-projection-{}-{:?}.jsonl",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_file(&path);
    let mut log = SessionLog::open(&path).unwrap();
    host.run_turn_with_session(&turn(), &mut log).unwrap();

    let live = host.context_projection().clone();
    let records = log.load().unwrap();
    let replayed = replay_projection(&records).unwrap();
    assert_eq!(replayed, live);
    let state = trit_host::state_layer(&records);
    let compaction = state.last_compaction().unwrap();
    assert_eq!(compaction.retained, Some(1));
    assert_eq!(compaction.epoch_before, Some(0));
    assert_eq!(compaction.epoch_after, Some(1));
    assert_eq!(compaction.freshness, Some(trit_orch::Ternary::Unknown));
    assert_eq!(state.projection_epoch, Some(1));
    assert_eq!(state.projection_freshness, Some(trit_orch::Ternary::True));
    assert_eq!(live.epoch(), 1);
    assert_eq!(live.generation(), 1);
    assert_eq!(live.freshness(), trit_orch::Ternary::True);
    assert_eq!(live.canonical().len(), 3);
    assert_eq!(live.visible().len(), 2);
    assert_eq!(live.boundaries().len(), 1);
    assert!(live.boundaries()[0].digest.is_some());
    let _ = std::fs::remove_file(&path);
}

struct FixedPlanner(ContextPlan);

impl ContextPlanner for FixedPlanner {
    fn plan(
        &mut self,
        _brief: &TaskBrief,
        _context: &TurnContext,
    ) -> Result<Option<ContextPlan>, AgentError> {
        Ok(Some(self.0.clone()))
    }
}

#[test]
fn provider_model_passes_context_plan_to_provider() {
    let provider = ScriptedProvider::new(vec![ProviderResponse {
        tool_calls: vec![],
        completion: Some(ClaimRequest {
            criteria: vec![CriterionRequest {
                id: "m1".into(),
                kind: CriterionKind::Manual,
            }],
        }),
        usage: HostUsage::default(),
        prefix: None,
        context: None,
        text: None,
        reasoning: None,
    }]);
    let plan = ContextPlan {
        project: "p1".into(),
        ..ContextPlan::default()
    };
    let model = ProviderModel::new(provider).with_context_planner(Box::new(FixedPlanner(plan)));
    let mut host = AgentHost::new(model, ScriptedTools::new(Vec::new()));
    host.run_turn(&turn()).unwrap();
    let requests = host.model().provider().requests();
    assert_eq!(
        requests[0]
            .context
            .as_ref()
            .map(|plan| plan.project.as_str()),
        Some("p1")
    );
}

#[test]
fn context_receipt_is_logged_to_session() {
    let receipt = ContextReceipt {
        inclusion: Some(InclusionReceipt {
            project: "p1".into(),
            session: "s1".into(),
            prefix_fingerprint: "fnv1a64:abc".into(),
            handles: vec!["C1".into()],
            refs: vec!["doc".into()],
            estimated_tokens: 10,
            hit_potential: trit_orch::Ternary::True,
        }),
        delivery: None,
        cache: Some(CacheObservation {
            provider: "https://example.test/v1".into(),
            model: "model-x".into(),
            prefix_fingerprint: "fnv1a64:abc".into(),
            prompt_tokens: 100,
            cache_hit_tokens: 80,
            cache_miss_tokens: 20,
            estimated: false,
            observed_at_ms: None,
        }),
    };
    let provider = ScriptedProvider::new(vec![ProviderResponse {
        tool_calls: vec![],
        completion: Some(ClaimRequest {
            criteria: vec![CriterionRequest {
                id: "m1".into(),
                kind: CriterionKind::Manual,
            }],
        }),
        usage: HostUsage::default(),
        prefix: None,
        context: Some(receipt),
        text: None,
        reasoning: None,
    }]);
    let path = std::env::temp_dir().join(format!(
        "trit-context-receipt-{}-{:?}.jsonl",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_file(&path);
    let mut log = SessionLog::open(&path).unwrap();
    let mut host = AgentHost::new(ProviderModel::new(provider), ScriptedTools::new(Vec::new()));
    host.run_turn_with_session(&turn(), &mut log).unwrap();
    let events = log.load().unwrap();
    let observed = events.iter().find_map(|record| match &record.event {
        SessionEvent::Proposal {
            context: Some(receipt),
            ..
        } => Some(receipt),
        _ => None,
    });
    let observed = observed.expect("context receipt should be logged");
    assert_eq!(
        observed.cache.as_ref().map(|cache| cache.cache_hit_tokens),
        Some(80)
    );
    let _ = std::fs::remove_file(&path);
}
