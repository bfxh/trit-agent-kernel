//! 模型身份核验：响应与流里 provider 自报的模型名必须和请求名对得上。
//!
//! 缺陷原状：OpenAI 兼容路径从不读响应体的 `model`，网关把 `gpt-4o` 换成
//! `gpt-4o-mini` 时宿主毫无察觉，账本、单价、裁决全按请求名走。
//! 这里既测判定规则本身，也测「规则真的接在传输层」——只测纯函数不算接上。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::thread::JoinHandle;

use trit_host::{
    OpenAiConfig, OpenAiProvider, OpenAiStreamAssembler, Protocol, Provider, ProviderRequest,
    ProviderStreamEvent, SseEvent, StreamingProvider,
};
use trit_orch::{TaskBrief, Ternary, TokenUsage};

fn request() -> ProviderRequest {
    ProviderRequest {
        brief: TaskBrief {
            task: "identity-test".into(),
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

/// 一次性本地 HTTP：回一段固定正文，读掉请求体后结束。
fn serve(body: &str, content_type: &'static str) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let body = body.to_owned();
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut content_length = 0usize;
        let mut line = String::new();
        loop {
            line.clear();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" || line == "\n" || line.is_empty() {
                break;
            }
            if let Some(value) = line
                .to_lowercase()
                .strip_prefix("content-length:")
                .map(|value| value.trim())
            {
                content_length = value.parse().unwrap();
            }
        }
        let mut request_body = vec![0u8; content_length];
        reader.read_exact(&mut request_body).unwrap();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
        stream.flush().unwrap();
    });
    (format!("http://{address}/v1"), handle)
}

fn serve_json(body: &str) -> (String, JoinHandle<()>) {
    serve(body, "application/json")
}

fn serve_sse(chunks: &[&str]) -> (String, JoinHandle<()>) {
    serve_sse_with(chunks, true)
}

/// `done_marker=false`：Anthropic 的流以 `message_stop` 收尾，没有 `[DONE]`，
/// 硬塞一段非 JSON 的哨兵会让解码器按坏帧判红。
fn serve_sse_with(chunks: &[&str], done_marker: bool) -> (String, JoinHandle<()>) {
    let mut body: String = chunks
        .iter()
        .map(|chunk| format!("data: {chunk}\n\n"))
        .collect::<Vec<_>>()
        .join("");
    if done_marker {
        body.push_str("data: [DONE]\n\n");
    }
    serve(&body, "text/event-stream")
}

fn sse(data: &str) -> SseEvent {
    SseEvent {
        event: None,
        id: None,
        data: data.into(),
    }
}

const CHAT_WITH_MINI: &str = r#"{"model":"gpt-4o-mini","choices":[{"message":{"content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#;
const CHAT_DATED: &str = r#"{"model":"glm-4-plus-0207","choices":[{"message":{"content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#;
const CHAT_WITHOUT_MODEL: &str = r#"{"choices":[{"message":{"content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#;

#[test]
fn identity_rules_only_accept_version_shaped_suffixes() {
    let chat = Protocol::OpenAiChat;
    assert_eq!(chat.model_identity_issue("gpt-4o", Some("gpt-4o")), None);
    assert_eq!(
        chat.model_identity_issue("glm-4-plus", Some("glm-4-plus-0207")),
        None,
        "厂商按快照日期回名属于同一个模型"
    );
    assert_eq!(
        chat.model_identity_issue("claude-sonnet-4-5", Some("claude-sonnet-4-5-20250929")),
        None
    );

    // 降级冒充：后缀是词而不是版本号，必须判红。
    assert!(
        chat.model_identity_issue("gpt-4o", Some("gpt-4o-mini"))
            .is_some(),
        "gpt-4o → gpt-4o-mini 是最典型的偷换"
    );
    assert!(
        chat.model_identity_issue("gpt-4o", Some("gpt-4o-turbo-latest"))
            .is_some()
    );
    assert!(
        chat.model_identity_issue("gpt-4o", Some("chatgpt-4o-latest"))
            .is_some()
    );
    assert!(
        chat.model_identity_issue("gpt-4o", Some("gpt-4o-"))
            .is_some()
    );
    // 反向同样算替换：请求指名快照、响应回一个更笼统的名字。
    assert!(
        chat.model_identity_issue("gpt-4o-2024-05-13", Some("gpt-4o"))
            .is_some()
    );
    // 后缀必须数字开头：前导标点不是版本号形态，`all` 那条单独放行得了它。
    assert!(
        chat.model_identity_issue("gpt-4o", Some("gpt-4o-.1"))
            .is_some(),
        "以点开头的后缀不该算版本"
    );
    assert!(
        chat.model_identity_issue("gpt-4o", Some("gpt-4o--1"))
            .is_some()
    );

    // 无自报值 = 无从核验：不报错，但也不算证明。
    assert_eq!(chat.model_identity_issue("gpt-4o", None), None);
    assert_eq!(chat.model_identity_issue("gpt-4o", Some("   ")), None);
    // Azure 的部署名与响应名按设计不同（见 docs/PROTOCOLS.md），不判。
    assert_eq!(
        Protocol::AzureOpenAi.model_identity_issue("my-deployment", Some("gpt-4o-2024-05-13")),
        None
    );
    // 同一条规则在别的协议上不许被豁免掉。
    assert!(
        Protocol::OpenAiResponses
            .model_identity_issue("gpt-4o", Some("gpt-4o-mini"))
            .is_some()
    );

    let issue = chat
        .model_identity_issue("gpt-4o", Some("glm-4-flash"))
        .unwrap();
    assert!(
        issue.contains("gpt-4o") && issue.contains("glm-4-flash"),
        "原因必须同时点名请求与自报：{issue}"
    );
}

#[test]
fn observed_model_reads_each_protocols_own_key() {
    assert_eq!(
        Protocol::OpenAiChat
            .observed_model(r#"{"model":"glm-4-plus","choices":[]}"#)
            .as_deref(),
        Some("glm-4-plus")
    );
    assert_eq!(
        Protocol::AnthropicMessages
            .observed_model(r#"{"model":"claude-sonnet-4-5-20250929","content":[]}"#)
            .as_deref(),
        Some("claude-sonnet-4-5-20250929")
    );
    assert_eq!(
        Protocol::GeminiGenerateContent
            .observed_model(r#"{"modelVersion":"gemini-2.0-flash-001"}"#)
            .as_deref(),
        Some("gemini-2.0-flash-001"),
        "Gemini 的名字在 modelVersion 上"
    );
    assert_eq!(
        Protocol::VertexGenerateContent
            .observed_model(r#"{"model":"gemini-2.0-flash"}"#)
            .as_deref(),
        Some("gemini-2.0-flash"),
        "modelVersion 读不到时回落 model"
    );
    // Bedrock 响应体不带模型名（模型在请求 URL 里），这条路只能是无从核验。
    assert_eq!(
        Protocol::BedrockConverse.observed_model(r#"{"model":"any","output":{}}"#),
        None
    );
    // 坏 JSON 与空白值都不许 panic，也不许编出一个名字。
    assert_eq!(
        Protocol::OpenAiChat.observed_model("这段正文根本不是 json"),
        None
    );
    assert_eq!(
        Protocol::OpenAiChat.observed_model(r#"{"model":"   "}"#),
        None
    );
}

#[test]
fn complete_fails_closed_when_the_gateway_substitutes_the_model() {
    let (base_url, server) = serve_json(CHAT_WITH_MINI);
    let mut provider = OpenAiProvider::new(OpenAiConfig::new(base_url, "sk-test", "gpt-4o"));
    let error = provider.complete(&request()).unwrap_err();
    let message = error.to_string();
    server.join().unwrap();
    assert!(message.contains("模型身份不一致"), "{message}");
    assert!(
        message.contains("gpt-4o-mini") && message.contains("gpt-4o"),
        "报错必须点名被换成的模型与请求的模型：{message}"
    );
}

#[test]
fn complete_accepts_version_suffix_and_treats_absent_report_as_unverified() {
    let (base_url, server) = serve_json(CHAT_DATED);
    let mut provider = OpenAiProvider::new(OpenAiConfig::new(base_url, "sk-test", "glm-4-plus"));
    let response = provider.complete(&request()).unwrap();
    server.join().unwrap();
    assert_eq!(response.text.as_deref(), Some("hi"));

    // 响应不带 model：无从核验，不许因此报错，也不许当成「已核验」。
    let (base_url, server) = serve_json(CHAT_WITHOUT_MODEL);
    let mut provider = OpenAiProvider::new(OpenAiConfig::new(base_url, "sk-test", "glm-4-plus"));
    assert!(provider.complete(&request()).is_ok());
    server.join().unwrap();
}

#[test]
fn complete_stream_fails_closed_on_substituted_model() {
    let (base_url, server) = serve_sse(&[
        r#"{"model":"gpt-4o-mini","choices":[{"delta":{"content":"hi"},"finish_reason":"stop"}]}"#,
    ]);
    let mut provider = OpenAiProvider::new(OpenAiConfig::new(base_url, "sk-test", "gpt-4o"));
    let error = provider
        .complete_stream(&request(), &mut |_event| Ok(()))
        .unwrap_err();
    server.join().unwrap();
    assert!(
        error.to_string().contains("gpt-4o-mini"),
        "流式也必须拦住换模型：{error}"
    );
}

/// 同一条流里自报名变化不需要对照请求名就不成立：这条判定在分片层面，
/// 请求名就算写对也拦不住，所以必须单独存在。
#[test]
fn assembler_rejects_model_drift_inside_one_stream() {
    let mut assembler = OpenAiStreamAssembler::new();
    assembler
        .push_sse(&sse(
            r#"{"model":"gpt-4o","choices":[{"delta":{"content":"a"}}]}"#,
        ))
        .unwrap();
    let error = assembler
        .push_sse(&sse(
            r#"{"model":"glm-4-flash","choices":[{"delta":{"content":"b"},"finish_reason":"stop"}]}"#,
        ))
        .unwrap_err();
    assert!(
        error.to_string().contains("同一条流"),
        "分片间换模型必须点名两个名字：{error}"
    );
    assert_eq!(assembler.observed_model(), Some("gpt-4o"));
}

#[test]
fn protocol_stream_decoders_report_their_own_observed_model() {
    // Anthropic 的名字只在 `message_start` 出现一次，漏读就等于这条流永远无从核验。
    let mut anthropic = Protocol::AnthropicMessages.stream_decoder();
    anthropic
        .push(&sse(
            r#"{"type":"message_start","message":{"model":"claude-sonnet-4-5-20250929"}}"#,
        ))
        .unwrap();
    assert_eq!(
        anthropic.observed_model().as_deref(),
        Some("claude-sonnet-4-5-20250929")
    );

    // Responses 的名字挂在 `response` 对象上。
    let mut responses = Protocol::OpenAiResponses.stream_decoder();
    responses
        .push(&sse(
            r#"{"type":"response.created","response":{"model":"gpt-4o"}}"#,
        ))
        .unwrap();
    assert_eq!(responses.observed_model().as_deref(), Some("gpt-4o"));

    // 没收到带名字的分片前，谁都不许凭空报一个。
    let fresh = Protocol::OpenAiChat.stream_decoder();
    assert_eq!(fresh.observed_model(), None);
    let bedrock = Protocol::BedrockConverse.stream_decoder();
    assert_eq!(bedrock.observed_model(), None);
}

/// 非 OpenAI 键名的协议也要真的接上线：只测 `observed_model(body)` 不够，
/// 解码器那一步漏接时门会静默变成「永远无从核验」。
#[test]
fn anthropic_stream_over_http_fails_closed_on_a_different_model() {
    let (base_url, server) = serve_sse_with(
        &[
            r#"{"type":"message_start","message":{"model":"claude-opus-4-1","usage":{"input_tokens":5}}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}"#,
            r#"{"type":"message_stop"}"#,
        ],
        false,
    );
    let config = OpenAiConfig::new(base_url, "sk-test", "claude-sonnet-4-5-20250929")
        .with_protocol(Protocol::AnthropicMessages);
    let mut provider = OpenAiProvider::new(config);
    let error = provider
        .complete_stream(&request(), &mut |_event| Ok(()))
        .unwrap_err();
    server.join().unwrap();
    let message = error.to_string();
    assert!(message.contains("模型身份不一致"), "{message}");
    assert!(
        message.contains("claude-opus-4-1") && message.contains("claude-sonnet-4-5-20250929"),
        "{message}"
    );
}

/// 反方向也要钉住：名字对得上的 Anthropic 流不许被这道门误伤。
#[test]
fn anthropic_stream_with_matching_model_still_completes() {
    let (base_url, server) = serve_sse_with(
        &[
            r#"{"type":"message_start","message":{"model":"claude-sonnet-4-5-20250929","usage":{"input_tokens":5}}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}"#,
            r#"{"type":"message_stop"}"#,
        ],
        false,
    );
    let config = OpenAiConfig::new(base_url, "sk-test", "claude-sonnet-4-5-20250929")
        .with_protocol(Protocol::AnthropicMessages);
    let mut provider = OpenAiProvider::new(config);
    let response = provider
        .complete_stream(&request(), &mut |_event| Ok(()))
        .unwrap();
    server.join().unwrap();
    assert_eq!(response.text.as_deref(), Some("hi"));
}

#[test]
fn stream_roundtrip_accepts_matching_report_and_nothing_when_absent() {
    let (base_url, server) = serve_sse(&[
        r#"{"model":"deepseek-v4-pro","choices":[{"delta":{"content":"hi"},"finish_reason":"stop"}]}"#,
    ]);
    let mut provider =
        OpenAiProvider::new(OpenAiConfig::new(base_url, "sk-test", "deepseek-v4-pro"));
    let mut deltas = Vec::new();
    let response = provider
        .complete_stream(&request(), &mut |event| {
            deltas.push(event);
            Ok(())
        })
        .unwrap();
    server.join().unwrap();
    assert_eq!(response.text.as_deref(), Some("hi"));
    assert!(
        deltas
            .iter()
            .any(|event| matches!(event, ProviderStreamEvent::TextDelta(text) if text == "hi"))
    );

    // 分片不带 model：同样放行（无从核验），但绝不肯凭请求名编一个结论出去。
    let (base_url, server) =
        serve_sse(&[r#"{"choices":[{"delta":{"content":"hi"},"finish_reason":"stop"}]}"#]);
    let mut provider = OpenAiProvider::new(OpenAiConfig::new(base_url, "sk-test", "model-x"));
    assert!(
        provider
            .complete_stream(&request(), &mut |_event| Ok(()))
            .is_ok()
    );
    server.join().unwrap();
}
