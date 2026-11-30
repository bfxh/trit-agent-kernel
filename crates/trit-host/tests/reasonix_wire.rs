use trit_host::{
    Provider, ProviderRequest, REASONIX_WIRE_VERSION, ReasonixWireProvider, WireContractError,
    WireEvent, WireFixture, WireTool, WireUsage, parse_fixture, parse_wire_events,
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

fn provider_request() -> ProviderRequest {
    ProviderRequest {
        brief: TaskBrief {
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
        },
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

fn wire_event(kind: &str, seq: i64) -> WireEvent {
    WireEvent {
        kind: kind.into(),
        seq,
        ..WireEvent::default()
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
