use trit_host::{
    AgentError, Model, Provider, ProviderModel, ProviderRequest, REASONIX_WIRE_VERSION,
    ReasonixWireProvider, TurnContext, WireContractError, WireEvent, WireFixture, WireTool,
    WireUsage, parse_fixture, parse_wire_events,
};
use trit_orch::{TaskBrief, Ternary, TokenUsage};

const USAGE_FIXTURE: &str = include_str!("fixtures/reasonix/usage.json");
const EVENT_FIXTURE: &str = include_str!("fixtures/reasonix/event.json");
const TOOL_FIXTURE: &str = include_str!("fixtures/reasonix/tool.json");

#[test]
fn usage_fixture_roundtrips_and_maps_cache_signal() {
    let fixture: WireFixture<WireUsage> = parse_fixture(USAGE_FIXTURE).unwrap();
    assert_eq!(fixture.version, REASONIX_WIRE_VERSION);
    assert!(fixture.source.contains("DeepSeek-Reasonix-rs@5edbda1"));

    let host = fixture.payload.to_host_usage().unwrap();
    assert_eq!(host.prompt_tokens, 1_200);
    assert_eq!(host.completion_tokens, 300);
    assert_eq!(host.cache_hit_tokens, 900);
    assert_eq!(host.cache_miss_tokens, 300);
    assert!(!host.estimated);

    let token = fixture.payload.to_token_usage().unwrap();
    assert_eq!(token.fresh, 300);
    assert_eq!(token.cached, 900);
    assert_eq!(token.output, 300);
    let signal = fixture.payload.prefix_signal().unwrap();
    assert!(signal.changed);
    assert_eq!(signal.reasons, vec!["compaction".to_owned()]);

    let encoded = serde_json::to_string(&fixture).unwrap();
    let decoded: WireFixture<WireUsage> = parse_fixture(&encoded).unwrap();
    assert_eq!(decoded, fixture);
}

#[test]
fn event_fixture_roundtrips_tool_usage_and_unknown_fields() {
    let fixture: WireFixture<WireEvent> = parse_fixture(EVENT_FIXTURE).unwrap();
    fixture.payload.validate().unwrap();
    assert_eq!(fixture.payload.kind, "tool_result");
    assert!(fixture.payload.is_known_kind());
    assert_eq!(fixture.payload.seq, 42);
    assert_eq!(fixture.payload.extra["retryAttempt"], 1);
    assert_eq!(fixture.payload.extra["nonPersistable"], true);

    let request = fixture
        .payload
        .tool
        .as_ref()
        .unwrap()
        .to_tool_request()
        .unwrap();
    assert_eq!(request.call_id, "call-1");
    assert_eq!(request.tool, "read_file");
    assert!(request.read_only);
    assert_eq!(request.arguments.unwrap()["path"], "src/lib.rs");

    let token = fixture.payload.token_usage().unwrap().unwrap();
    assert_eq!(token.fresh, 300);
    assert_eq!(token.cached, 900);

    let encoded = serde_json::to_string(&fixture).unwrap();
    let decoded: WireFixture<WireEvent> = parse_fixture(&encoded).unwrap();
    assert_eq!(decoded, fixture);
}

#[test]
fn tool_fixture_maps_resolved_name_and_arguments() {
    let fixture: WireFixture<WireTool> = parse_fixture(TOOL_FIXTURE).unwrap();
    let tool = &fixture.payload;
    tool.validate().unwrap();
    assert_eq!(tool.id, "call-2");
    assert_eq!(tool.capability_id, "shell.exec");
    assert_eq!(tool.parent_id, "turn-1");
    assert!(tool.passed());
    assert!(!tool.in_doubt());

    let request = tool.to_tool_request().unwrap();
    assert_eq!(request.tool, "bash");
    assert!(!request.read_only);
    assert_eq!(request.arguments.unwrap()["command"], "cargo test");
}

#[test]
fn unsupported_fixture_version_fails_closed() {
    let json = USAGE_FIXTURE.replace("\"version\": 1", "\"version\": 99");
    assert!(matches!(
        parse_fixture::<WireUsage>(&json),
        Err(WireContractError::UnsupportedVersion {
            found: 99,
            expected: REASONIX_WIRE_VERSION
        })
    ));
}

#[test]
fn malformed_fixture_json_is_a_typed_error() {
    assert!(matches!(
        parse_fixture::<WireUsage>("not json"),
        Err(WireContractError::InvalidJson { .. })
    ));
}

fn brief() -> TaskBrief {
    TaskBrief {
        task: "wire-test".into(),
        epoch: 0,
        guidance: Default::default(),
        resolves: Vec::new(),
        produces: Default::default(),
        effects: Vec::new(),
        requirements: Default::default(),
        max_tokens: 0,
        admission: Ternary::True,
        granted_tokens: 0,
        blockers: Vec::new(),
        obligations: Vec::new(),
    }
}

fn provider_request() -> ProviderRequest {
    ProviderRequest {
        brief: brief(),
        tools: trit_host::default_tools(),
        receipts: Vec::new(),
        step: 0,
        usage: TokenUsage::default(),
        context_digest: None,
        context: None,
        projection: None,
        verification: None,
        assistant_history: Vec::new(),
    }
}

fn turn_context() -> TurnContext {
    TurnContext {
        task: "wire-test".into(),
        step: 0,
        usage: TokenUsage::default(),
        receipts: Vec::new(),
        digest: None,
        projection: None,
        history: Vec::new(),
    }
}

fn wire_event(kind: &str, seq: i64) -> WireEvent {
    WireEvent {
        kind: kind.into(),
        seq,
        ..WireEvent::default()
    }
}

fn text(seq: i64, value: &str) -> WireEvent {
    WireEvent {
        text: value.into(),
        ..wire_event("text", seq)
    }
}

fn reasoning(seq: i64, value: &str) -> WireEvent {
    WireEvent {
        reasoning: value.into(),
        ..wire_event("reasoning", seq)
    }
}

fn wire_usage(seq: i64, prompt: i64, completion: i64) -> WireEvent {
    WireEvent {
        usage: Some(WireUsage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: prompt + completion,
            ..WireUsage::default()
        }),
        ..wire_event("usage", seq)
    }
}

fn tool(id: &str, name: &str, args: &str) -> WireTool {
    WireTool {
        id: id.into(),
        name: name.into(),
        args: args.into(),
        ..WireTool::default()
    }
}

fn dispatch(kind: &str, seq: i64, tool: WireTool) -> WireEvent {
    WireEvent {
        tool: Some(tool),
        ..wire_event(kind, seq)
    }
}

#[test]
fn wire_events_parse_array_jsonl_and_fixture_entries() {
    let array = format!(
        "[{EVENT_FIXTURE},{}]",
        r#"{"kind":"text","seq":1,"text":"hello"}"#
    );
    let events = parse_wire_events(&array).unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].kind, "tool_result");
    assert_eq!(events[1].text, "hello");

    let jsonl = format!(
        "# recorded stream\n{}\n\n",
        serde_json::to_string(&parse_fixture::<WireEvent>(EVENT_FIXTURE).unwrap()).unwrap()
    );
    let events = parse_wire_events(&jsonl).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].seq, 42);

    let single = parse_wire_events(EVENT_FIXTURE).unwrap();
    assert_eq!(single.len(), 1);
    assert_eq!(single[0].kind, "tool_result");
}

#[test]
fn wire_tool_dispatch_fills_local_request_fields_from_catalog() {
    let write = WireTool {
        id: "call-w".into(),
        name: "write_file".into(),
        args: r#"{"path":"a.txt","content":"hello"}"#.into(),
        read_only: true,
        ..WireTool::default()
    };
    let (requests, completion) = write
        .to_provider_parts(&trit_host::default_tools())
        .unwrap();
    assert!(completion.is_none());
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.call_id, "call-w");
    assert_eq!(request.tool, "write_file");
    assert!(!request.read_only);
    assert_eq!(request.paths, vec!["a.txt".to_owned()]);
    assert_eq!(request.content.as_deref(), Some("hello"));

    let shell = WireTool {
        id: "call-s".into(),
        name: "bash".into(),
        args: r#"{"command":"cargo test"}"#.into(),
        read_only: true,
        ..WireTool::default()
    };
    let (requests, _) = shell
        .to_provider_parts(&trit_host::default_tools())
        .unwrap();
    assert_eq!(requests[0].tool, "bash");
    assert_eq!(requests[0].command.as_deref(), Some("cargo test"));
    // 模型自报的 read_only 不能把 shell 变成只读工具。
    assert!(!requests[0].read_only);
}

#[test]
fn wire_tool_complete_subtask_maps_to_claim() {
    let claim = WireTool {
        id: "call-c".into(),
        name: "complete_subtask".into(),
        args: r#"{"criteria":[{"id":"c1","kind":"manual"}]}"#.into(),
        ..WireTool::default()
    };
    let (requests, completion) = claim
        .to_provider_parts(&trit_host::default_tools())
        .unwrap();
    assert!(requests.is_empty());
    let completion = completion.expect("completion claim");
    assert_eq!(completion.criteria.len(), 1);
    assert_eq!(completion.criteria[0].id, "c1");
}

#[test]
fn wire_provider_replays_steps_and_skips_recorded_results() {
    let events = vec![
        wire_event("turn_started", 1),
        WireEvent {
            text: "reading ".into(),
            ..wire_event("text", 2)
        },
        dispatch(
            "tool_dispatch",
            3,
            WireTool {
                id: "call-1".into(),
                name: "read_file".into(),
                args: r#"{"path":"src/lib.rs"}"#.into(),
                read_only: true,
                ..WireTool::default()
            },
        ),
        dispatch(
            "tool_result",
            4,
            WireTool {
                id: "call-1".into(),
                name: "read_file".into(),
                args: r#"{"path":"src/lib.rs"}"#.into(),
                output: "pub fn main() {}".into(),
                ..WireTool::default()
            },
        ),
        WireEvent {
            usage: Some(WireUsage {
                prompt_tokens: 10,
                completion_tokens: 2,
                total_tokens: 12,
                cache_hit_tokens: 8,
                cache_miss_tokens: 2,
                cache_diagnostics: Some(trit_host::WireCacheDiagnostics {
                    prefix_changed: true,
                    prefix_change_reasons: vec!["tools".into()],
                    ..Default::default()
                }),
                ..WireUsage::default()
            }),
            ..wire_event("usage", 5)
        },
        WireEvent {
            text: "done".into(),
            ..wire_event("text", 6)
        },
        WireEvent {
            usage: Some(WireUsage {
                prompt_tokens: 20,
                completion_tokens: 4,
                total_tokens: 24,
                ..WireUsage::default()
            }),
            ..wire_event("usage", 7)
        },
        WireEvent {
            outcome: "success".into(),
            ..wire_event("turn_done", 8)
        },
    ];
    let mut provider = ReasonixWireProvider::new(events, trit_host::default_tools());

    let first = provider.complete(&provider_request()).unwrap();
    assert_eq!(first.text.as_deref(), Some("reading "));
    assert_eq!(first.tool_calls.len(), 1);
    assert_eq!(first.tool_calls[0].tool, "read_file");
    assert_eq!(first.usage.prompt_tokens, 10);
    assert!(!first.usage.estimated);
    let prefix = first.prefix.expect("prefix signal");
    assert!(prefix.changed);
    assert_eq!(prefix.reasons, vec!["tools".to_owned()]);
    assert_eq!(provider.remaining(), 3);

    let second = provider.complete(&provider_request()).unwrap();
    assert_eq!(second.text.as_deref(), Some("done"));
    assert!(second.tool_calls.is_empty());
    assert_eq!(second.usage.prompt_tokens, 20);
    assert!(!second.usage.estimated);
    assert!(second.prefix.is_none());
    assert_eq!(provider.remaining(), 0);

    let error = provider.complete(&provider_request()).unwrap_err();
    assert!(error.to_string().contains("exhausted"));
}

#[test]
fn event_stream_skips_comments_and_blank_lines() {
    let events = parse_wire_events(" \n# only a comment\n\n").unwrap();
    assert!(events.is_empty());

    let events = parse_wire_events(
        "# header\n{\"kind\":\"text\",\"seq\":1,\"text\":\"a\"}\n\n\
         {\"kind\":\"turn_done\",\"seq\":2}\n",
    )
    .unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].kind, "text");
    assert_eq!(events[1].kind, "turn_done");
}

#[test]
fn event_stream_accepts_plain_jsonl_and_pretty_single_object() {
    let jsonl = "{\"kind\":\"text\",\"seq\":1,\"text\":\"a\"}\n\
                 {\"kind\":\"turn_done\",\"seq\":2}\n";
    let events = parse_wire_events(jsonl).unwrap();
    assert_eq!(events.len(), 2);

    let single = "{\n  \"kind\": \"reasoning\",\n  \"seq\": 3,\n  \"reasoning\": \"think\"\n}";
    let events = parse_wire_events(single).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "reasoning");
}

#[test]
fn event_stream_reports_jsonl_line_numbers() {
    let error = parse_wire_events(
        "{\"kind\":\"text\",\"seq\":1}\n\
         not-json\n\
         {\"kind\":\"text\",\"seq\":2}\n",
    )
    .unwrap_err();
    match error {
        WireContractError::InvalidJson { context, .. } => assert_eq!(context, "line 2"),
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn event_stream_enforces_fixture_version_per_entry() {
    let error =
        parse_wire_events(r#"{"version":99,"payload":{"kind":"text","seq":1}}"#).unwrap_err();
    assert!(matches!(
        error,
        WireContractError::UnsupportedVersion {
            found: 99,
            expected: REASONIX_WIRE_VERSION
        }
    ));
}

#[test]
fn wire_tool_read_file_maps_paths_and_read_only() {
    let (requests, completion) = tool("c-read", "read_file", r#"{"path":"src/lib.rs"}"#)
        .to_provider_parts(&trit_host::default_tools())
        .unwrap();
    assert!(completion.is_none());
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].tool, "read_file");
    assert_eq!(requests[0].paths, vec!["src/lib.rs".to_owned()]);
    assert!(requests[0].read_only);
    assert!(requests[0].command.is_none());
    assert!(requests[0].content.is_none());
}

#[test]
fn wire_tool_context_tools_map_their_fields() {
    let (search, _) = tool(
        "c-search",
        "context_search",
        r#"{"query":"needle","limit":3}"#,
    )
    .to_provider_parts(&trit_host::default_tools())
    .unwrap();
    assert_eq!(search[0].tool, "context_search");
    assert_eq!(search[0].command.as_deref(), Some("needle"));
    assert_eq!(search[0].content.as_deref(), Some("3"));
    assert!(search[0].read_only);

    let (add, _) = tool("c-add", "context_add", r#"{"id":"doc-1"}"#)
        .to_provider_parts(&trit_host::default_tools())
        .unwrap();
    assert_eq!(add[0].tool, "context_add");
    assert_eq!(add[0].paths, vec!["doc-1".to_owned()]);
    assert!(!add[0].read_only);

    let (read, _) = tool(
        "c-read-span",
        "context_read",
        r#"{"handle":"h-1","offset":5,"length":10}"#,
    )
    .to_provider_parts(&trit_host::default_tools())
    .unwrap();
    assert_eq!(read[0].tool, "context_read");
    assert_eq!(read[0].paths, vec!["h-1".to_owned()]);
    assert_eq!(
        read[0].span,
        Some(trit_host::ContextSpan {
            offset: 5,
            length: 10
        })
    );
}

#[test]
fn wire_tool_context_read_rejects_half_open_span() {
    let error = tool("c-read", "context_read", r#"{"handle":"h-1","offset":5}"#)
        .to_provider_parts(&trit_host::default_tools())
        .unwrap_err();
    assert!(
        error.to_string().contains("both offset and length"),
        "{error}"
    );
}

#[test]
fn wire_tool_resolved_name_takes_precedence() {
    let mut alias = tool("c-alias", "read", r#"{"path":"a.txt"}"#);
    alias.resolved_name = "read_file".into();
    let (requests, _) = alias
        .to_provider_parts(&trit_host::default_tools())
        .unwrap();
    assert_eq!(requests[0].tool, "read_file");
}

#[test]
fn wire_tool_unknown_name_fails_closed() {
    let error = tool("c-unknown", "remote_shell", r#"{"command":"id"}"#)
        .to_provider_parts(&trit_host::default_tools())
        .unwrap_err();
    assert!(error.to_string().contains("unknown tool"), "{error}");
}

#[test]
fn wire_tool_empty_call_id_and_empty_name_fail_closed() {
    let error = tool("", "read_file", r#"{"path":"a.txt"}"#)
        .to_provider_parts(&trit_host::default_tools())
        .unwrap_err();
    assert!(error.to_string().contains("empty call id"), "{error}");

    let error = tool("c-empty", "", r#"{"path":"a.txt"}"#)
        .to_provider_parts(&trit_host::default_tools())
        .unwrap_err();
    assert!(error.to_string().contains("empty tool name"), "{error}");
}

#[test]
fn wire_tool_missing_required_argument_fails_closed() {
    let error = tool("c-write", "write_file", r#"{}"#)
        .to_provider_parts(&trit_host::default_tools())
        .unwrap_err();
    assert!(
        error.to_string().contains("path") || error.to_string().contains("missing"),
        "{error}"
    );
}

#[test]
fn wire_tool_invalid_arguments_fail_closed() {
    let error = tool("c-bad", "read_file", "{")
        .to_provider_parts(&trit_host::default_tools())
        .unwrap_err();
    assert!(error.to_string().contains("arguments"), "{error}");
}

#[test]
fn wire_tool_complete_subtask_maps_verification_and_diff_criteria() {
    let (requests, completion) = tool(
        "c-claim",
        "complete_subtask",
        r#"{"criteria":[
            {"id":"v","kind":"verification","command":"cargo test"},
            {"id":"d","kind":"diff","paths":["src/lib.rs","Cargo.toml"]},
            {"id":"m","kind":"manual"}
        ]}"#,
    )
    .to_provider_parts(&trit_host::default_tools())
    .unwrap();
    assert!(requests.is_empty());
    let completion = completion.expect("completion claim");
    assert_eq!(completion.criteria.len(), 3);
    assert_eq!(completion.criteria[0].id, "v");
    assert!(matches!(
        completion.criteria[0].kind,
        trit_reasonix::CriterionKind::Verification { .. }
    ));
    assert!(matches!(
        completion.criteria[1].kind,
        trit_reasonix::CriterionKind::Diff { .. }
    ));
    assert!(matches!(
        completion.criteria[2].kind,
        trit_reasonix::CriterionKind::Manual
    ));
}

#[test]
fn wire_provider_text_only_reports_exact_usage() {
    let events = vec![
        text(1, "hello"),
        wire_usage(2, 7, 2),
        wire_event("turn_done", 3),
    ];
    let mut provider = ReasonixWireProvider::new(events, trit_host::default_tools());
    let response = provider.complete(&provider_request()).unwrap();
    assert_eq!(response.text.as_deref(), Some("hello"));
    assert!(response.tool_calls.is_empty());
    assert_eq!(response.usage.prompt_tokens, 7);
    assert_eq!(response.usage.completion_tokens, 2);
    assert!(!response.usage.estimated);
    let error = provider.complete(&provider_request()).unwrap_err();
    assert!(error.to_string().contains("exhausted"));
}

#[test]
fn wire_provider_keeps_reasoning_and_uses_message_as_final_text() {
    let events = vec![
        text(1, "partial"),
        reasoning(2, "let me think"),
        WireEvent {
            text: "final answer".into(),
            ..wire_event("message", 3)
        },
        wire_event("turn_done", 4),
    ];
    let mut provider = ReasonixWireProvider::new(events, trit_host::default_tools());
    let response = provider.complete(&provider_request()).unwrap();
    assert_eq!(response.text.as_deref(), Some("final answer"));
    assert_eq!(response.reasoning.as_deref(), Some("let me think"));
}

#[test]
fn wire_provider_collects_multiple_tool_dispatches_in_one_step() {
    let events = vec![
        dispatch(
            "tool_dispatch",
            1,
            tool("c1", "read_file", r#"{"path":"a.txt"}"#),
        ),
        dispatch(
            "tool_dispatch",
            2,
            tool("c2", "bash", r#"{"command":"ls"}"#),
        ),
        wire_event("turn_done", 3),
    ];
    let mut provider = ReasonixWireProvider::new(events, trit_host::default_tools());
    let response = provider.complete(&provider_request()).unwrap();
    assert_eq!(response.tool_calls.len(), 2);
    assert_eq!(response.tool_calls[0].tool, "read_file");
    assert_eq!(response.tool_calls[0].call_id, "c1");
    assert_eq!(response.tool_calls[1].tool, "bash");
    assert_eq!(response.tool_calls[1].command.as_deref(), Some("ls"));
}

#[test]
fn wire_provider_splits_steps_on_turn_started_without_turn_done() {
    let events = vec![
        text(1, "one"),
        wire_event("turn_started", 2),
        text(3, "two"),
        wire_event("turn_done", 4),
    ];
    let mut provider = ReasonixWireProvider::new(events, trit_host::default_tools());
    let first = provider.complete(&provider_request()).unwrap();
    assert_eq!(first.text.as_deref(), Some("one"));
    let second = provider.complete(&provider_request()).unwrap();
    assert_eq!(second.text.as_deref(), Some("two"));
}

#[test]
fn wire_provider_skips_orphan_tool_results() {
    let events = vec![
        dispatch(
            "tool_result",
            1,
            tool("old", "read_file", r#"{"path":"old.txt"}"#),
        ),
        text(2, "after"),
        wire_event("turn_done", 3),
    ];
    let mut provider = ReasonixWireProvider::new(events, trit_host::default_tools());
    let response = provider.complete(&provider_request()).unwrap();
    assert_eq!(response.text.as_deref(), Some("after"));
    assert!(response.tool_calls.is_empty());
}

#[test]
fn wire_provider_cancelled_turn_fails_closed() {
    let events = vec![WireEvent {
        cancelled: true,
        ..wire_event("turn_done", 1)
    }];
    let mut provider = ReasonixWireProvider::new(events, trit_host::default_tools());
    let error = provider.complete(&provider_request()).unwrap_err();
    assert!(matches!(error, AgentError::Cancelled));
}

#[test]
fn wire_provider_cancelled_outcome_fails_closed() {
    let events = vec![WireEvent {
        outcome: "cancelled".into(),
        ..wire_event("turn_done", 1)
    }];
    let mut provider = ReasonixWireProvider::new(events, trit_host::default_tools());
    let error = provider.complete(&provider_request()).unwrap_err();
    assert!(matches!(error, AgentError::Cancelled));
}

#[test]
fn wire_provider_failed_turn_and_missing_tool_fail_closed() {
    let events = vec![WireEvent {
        err: "provider exploded".into(),
        ..wire_event("turn_done", 1)
    }];
    let mut provider = ReasonixWireProvider::new(events, trit_host::default_tools());
    let error = provider.complete(&provider_request()).unwrap_err();
    assert!(error.to_string().contains("turn failed"), "{error}");

    let events = vec![wire_event("tool_dispatch", 1)];
    let mut provider = ReasonixWireProvider::new(events, trit_host::default_tools());
    let error = provider.complete(&provider_request()).unwrap_err();
    assert!(error.to_string().contains("without tool"), "{error}");
}

#[test]
fn wire_provider_complete_subtask_returns_claim_without_calls() {
    let events = vec![
        dispatch(
            "tool_dispatch",
            1,
            tool(
                "c-claim",
                "complete_subtask",
                r#"{"criteria":[{"id":"c1","kind":"manual"}]}"#,
            ),
        ),
        wire_event("turn_done", 2),
    ];
    let mut provider = ReasonixWireProvider::new(events, trit_host::default_tools());
    let response = provider.complete(&provider_request()).unwrap();
    assert!(response.tool_calls.is_empty());
    assert!(response.completion.is_some());
}

#[test]
fn wire_provider_ignores_unknown_event_kinds() {
    let events = vec![
        WireEvent {
            kind: "future_extension_event".into(),
            seq: 1,
            ..WireEvent::default()
        },
        text(2, "still here"),
        wire_event("turn_done", 3),
    ];
    let mut provider = ReasonixWireProvider::new(events, trit_host::default_tools());
    let response = provider.complete(&provider_request()).unwrap();
    assert_eq!(response.text.as_deref(), Some("still here"));
}

#[test]
fn wire_provider_empty_stream_and_invalid_event_fail_closed() {
    let mut provider = ReasonixWireProvider::new(Vec::new(), trit_host::default_tools());
    let error = provider.complete(&provider_request()).unwrap_err();
    assert!(error.to_string().contains("no remaining proposal"));

    let events = vec![WireEvent {
        seq: -1,
        ..wire_event("text", 0)
    }];
    let mut provider = ReasonixWireProvider::new(events, trit_host::default_tools());
    let error = provider.complete(&provider_request()).unwrap_err();
    assert!(error.to_string().contains("negative"), "{error}");
}

#[test]
fn provider_model_maps_wire_response_to_proposal() {
    let events = vec![
        text(1, "model text"),
        dispatch(
            "tool_dispatch",
            2,
            tool("c-read", "read_file", r#"{"path":"src/lib.rs"}"#),
        ),
        wire_usage(3, 9, 3),
        wire_event("turn_done", 4),
    ];
    let provider = ReasonixWireProvider::new(events, trit_host::default_tools());
    let mut model = ProviderModel::with_tools(provider, trit_host::default_tools());
    let proposal = model.proposal(&brief(), &turn_context()).unwrap();
    assert_eq!(proposal.text.as_deref(), Some("model text"));
    assert_eq!(proposal.tool_calls.len(), 1);
    assert_eq!(proposal.tool_calls[0].tool, "read_file");
    assert_eq!(proposal.usage.prompt_tokens, 9);
    assert!(!proposal.usage.estimated);
}

#[test]
fn provider_model_maps_complete_subtask_to_completion() {
    let events = vec![
        dispatch(
            "tool_dispatch",
            1,
            tool(
                "c-claim",
                "complete_subtask",
                r#"{"criteria":[{"id":"c1","kind":"manual"}]}"#,
            ),
        ),
        wire_event("turn_done", 2),
    ];
    let provider = ReasonixWireProvider::new(events, trit_host::default_tools());
    let mut model = ProviderModel::with_tools(provider, trit_host::default_tools());
    let proposal = model.proposal(&brief(), &turn_context()).unwrap();
    assert!(proposal.tool_calls.is_empty());
    assert_eq!(
        proposal.completion.expect("completion").criteria[0].id,
        "c1"
    );
}

#[test]
fn wire_provider_without_usage_marks_estimated() {
    let events = vec![text(1, "no usage"), wire_event("turn_done", 2)];
    let mut provider = ReasonixWireProvider::new(events, trit_host::default_tools());
    let response = provider.complete(&provider_request()).unwrap();
    assert_eq!(response.text.as_deref(), Some("no usage"));
    assert!(response.usage.estimated);
    assert_eq!(response.usage.prompt_tokens, 0);
    assert!(response.prefix.is_none());
}

#[test]
fn wire_provider_maps_prefix_cache_diagnostics() {
    let events = vec![
        text(1, "text"),
        WireEvent {
            usage: Some(WireUsage {
                prompt_tokens: 3,
                completion_tokens: 1,
                total_tokens: 4,
                cache_diagnostics: Some(trit_host::WireCacheDiagnostics {
                    prefix_changed: true,
                    prefix_change_reasons: vec!["system".into(), "tools".into()],
                    ..Default::default()
                }),
                ..WireUsage::default()
            }),
            ..wire_event("usage", 2)
        },
        wire_event("turn_done", 3),
    ];
    let mut provider = ReasonixWireProvider::new(events, trit_host::default_tools());
    let response = provider.complete(&provider_request()).unwrap();
    let prefix = response.prefix.expect("prefix");
    assert!(prefix.changed);
    assert_eq!(
        prefix.reasons,
        vec!["system".to_owned(), "tools".to_owned()]
    );
}

#[test]
fn wire_provider_does_not_read_events_after_turn_done() {
    let events = vec![
        text(1, "first turn"),
        wire_event("turn_done", 2),
        text(3, "late event"),
    ];
    let mut provider = ReasonixWireProvider::new(events, trit_host::default_tools());
    let first = provider.complete(&provider_request()).unwrap();
    assert_eq!(first.text.as_deref(), Some("first turn"));
    let error = provider.complete(&provider_request()).unwrap_err();
    assert!(error.to_string().contains("exhausted"), "{error}");
}

#[test]
fn wire_provider_large_text_batch_preserves_order() {
    let mut events = (1..=200)
        .map(|seq| text(seq, &format!("{seq},")))
        .collect::<Vec<_>>();
    events.push(wire_event("turn_done", 201));
    let mut provider = ReasonixWireProvider::new(events, trit_host::default_tools());
    let response = provider.complete(&provider_request()).unwrap();
    let text = response.text.expect("text");
    assert!(text.starts_with("1,2,3,"));
    assert!(text.ends_with("199,200,"));
    assert_eq!(text.matches(',').count(), 200);
}

#[test]
fn wire_provider_tool_result_without_tool_is_ignored() {
    let events = vec![
        wire_event("tool_result", 1),
        text(2, "after"),
        wire_event("turn_done", 3),
    ];
    let mut provider = ReasonixWireProvider::new(events, trit_host::default_tools());
    let response = provider.complete(&provider_request()).unwrap();
    assert_eq!(response.text.as_deref(), Some("after"));
    assert!(response.tool_calls.is_empty());
}

#[test]
fn wire_provider_multiple_usage_events_last_one_wins() {
    let events = vec![
        text(1, "text"),
        wire_usage(2, 5, 1),
        wire_usage(3, 9, 3),
        wire_event("turn_done", 4),
    ];
    let mut provider = ReasonixWireProvider::new(events, trit_host::default_tools());
    let response = provider.complete(&provider_request()).unwrap();
    assert_eq!(response.usage.prompt_tokens, 9);
    assert_eq!(response.usage.completion_tokens, 3);
}

#[test]
fn wire_tool_custom_catalog_tool_keeps_arguments_and_declared_paths() {
    let spec = trit_host::ToolSpec {
        name: "browser".into(),
        description: "browser bridge".into(),
        read_only: false,
        input_schema: None,
    };
    let (requests, _) = tool(
        "c-shot",
        "browser",
        r#"{"action":"screenshot","path":"shot.png"}"#,
    )
    .to_provider_parts(&[spec])
    .unwrap();
    assert_eq!(requests[0].tool, "browser");
    assert_eq!(requests[0].paths, vec!["shot.png".to_owned()]);
    assert!(!requests[0].read_only);
    assert_eq!(
        requests[0].arguments.as_ref().unwrap()["action"],
        "screenshot"
    );
}

#[test]
fn wire_tool_read_file_empty_arguments_and_claim_without_criteria_fail_closed() {
    let error = tool("c-read", "read_file", "{}")
        .to_provider_parts(&trit_host::default_tools())
        .unwrap_err();
    assert!(error.to_string().contains("path"), "{error}");

    let error = tool("c-claim", "complete_subtask", "{}")
        .to_provider_parts(&trit_host::default_tools())
        .unwrap_err();
    assert!(error.to_string().contains("criteria"), "{error}");
}

#[test]
fn event_stream_array_rejects_non_object_entries() {
    let error = parse_wire_events("[1]").unwrap_err();
    assert!(matches!(error, WireContractError::InvalidJson { .. }));
}
