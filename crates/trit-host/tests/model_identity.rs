//! 模型身份核验：响应与流里 provider 自报的模型名必须和请求名对得上。
//!
//! 缺陷原状：OpenAI 兼容路径从不读响应体的 `model`，网关把 `gpt-4o` 换成
//! `gpt-4o-mini` 时宿主毫无察觉，账本、单价、裁决全按请求名走。
//! 这里既测判定规则本身，也测「规则真的接在传输层」——只测纯函数不算接上。

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::json;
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
    let (base_url, hits, handle) = serve_counted(body, content_type);
    drop(hits);
    (base_url, handle)
}

/// 同上，但额外暴露「收到几条请求」：用来断言拦截发生在**发出之前**，
/// 而不是靠连不上把一个能发出去的变异混成「也报错了」。
///
/// `accept` 走非阻塞轮询 + 截止时间：请求没来时线程自己收摊。
/// 阻塞式 `accept` 一旦遇到「按设计根本不该发请求」的变异，`join()` 就永久挂住。
fn serve_counted(
    body: &str,
    content_type: &'static str,
) -> (String, Arc<AtomicUsize>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let body = body.to_owned();
    let hits = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&hits);
    let handle = std::thread::spawn(move || {
        // 一条请求服务完就走；没人来则等满宽限期再走。宽限期就是「没发出去」的证据窗口，
        // 客户端是同步发的，毫秒级就到，不必让它等满秒级。
        let deadline = Instant::now() + Duration::from_millis(1_500);
        while Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    counted.fetch_add(1, Ordering::SeqCst);
                    serve_one(&mut stream, &body, content_type);
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (format!("http://{address}/v1"), hits, handle)
}

/// 读完一条请求再回正文；沿用非阻塞套接字会让 `read_line` 直接吐 WouldBlock。
fn serve_one(stream: &mut std::net::TcpStream, body: &str, content_type: &str) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut content_length = 0usize;
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        if let Some(value) = line
            .to_lowercase()
            .strip_prefix("content-length:")
            .map(|value| value.trim())
        {
            content_length = value.parse().unwrap_or(0);
        }
    }
    let mut request_body = vec![0u8; content_length];
    let _ = reader.read_exact(&mut request_body);
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.flush();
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

// ---- 原始 chat 路径：`complete_chat` 的基准是请求体里的名字 ----

#[test]
fn raw_chat_verifies_against_the_body_model_not_the_config_default() {
    // 判官/检测器跑自己的档位名。网关把它换成主模型名时必须判红——
    // 拿配置名当基准的话，这条替换会被当成「名字对上了」放过去。
    let (base_url, server) = serve_json(
        r#"{"model":"chat-model","choices":[{"message":{"content":"hi"},"finish_reason":"stop"}]}"#,
    );
    let provider = OpenAiProvider::new(OpenAiConfig::new(base_url, "sk-test", "chat-model"));
    let error = provider
        .complete_chat(&json!({"model": "detector-model"}))
        .unwrap_err();
    let message = error.to_string();
    server.join().unwrap();
    assert!(
        message.contains("chat-model") && message.contains("detector-model"),
        "两侧都要点名：{message}"
    );

    // 回的就是请求体要的那个名字：放行。基准取错成配置名时这条会红。
    let (base_url, server) = serve_json(
        r#"{"model":"detector-model","choices":[{"message":{"content":"hi"},"finish_reason":"stop"}]}"#,
    );
    let provider = OpenAiProvider::new(OpenAiConfig::new(base_url, "sk-test", "chat-model"));
    assert!(
        provider
            .complete_chat(&json!({"model": "detector-model"}))
            .is_ok()
    );
    server.join().unwrap();
}

#[test]
fn raw_chat_falls_back_to_the_config_model_and_keeps_absent_reports_unverified() {
    // 请求体没写 model：按主模型名核验，网关回别的就判红。
    let (base_url, server) = serve_json(CHAT_WITH_MINI);
    let provider = OpenAiProvider::new(OpenAiConfig::new(base_url, "sk-test", "gpt-4o"));
    let error = provider.complete_chat(&json!({})).unwrap_err();
    let message = error.to_string();
    server.join().unwrap();
    assert!(
        message.contains("gpt-4o") && message.contains("gpt-4o-mini"),
        "空白请求体要按主模型名判：{message}"
    );

    // 无自报值 = 无从核验：放行，但不算证明。
    let (base_url, server) = serve_json(CHAT_WITHOUT_MODEL);
    let provider = OpenAiProvider::new(OpenAiConfig::new(base_url, "sk-test", "gpt-4o"));
    assert!(provider.complete_chat(&json!({"model": "gpt-4o"})).is_ok());
    server.join().unwrap();

    // 空白档位名不许当成「调用方自己选的模型」：那会让核验整个失效。
    let (base_url, server) = serve_json(CHAT_WITH_MINI);
    let provider = OpenAiProvider::new(OpenAiConfig::new(base_url, "sk-test", "gpt-4o"));
    let error = provider
        .complete_chat(&json!({"model": "   "}))
        .unwrap_err();
    let message = error.to_string();
    server.join().unwrap();
    assert!(
        message.contains("gpt-4o") && message.contains("gpt-4o-mini"),
        "空白 model 要回落到主模型名再判：{message}"
    );
}

#[test]
fn url_selected_protocols_refuse_a_body_model_the_endpoint_would_drop() {
    // 四家的模型名只认 URL（取自配置），请求体写了也会被转换函数丢掉。
    // 网关照常在线：拦截必须发生在发出之前，收到的请求条数就是证据。
    for protocol in [
        Protocol::BedrockConverse,
        Protocol::GeminiGenerateContent,
        Protocol::VertexGenerateContent,
        Protocol::AzureOpenAi,
    ] {
        assert!(
            protocol.model_selected_by_url(),
            "{protocol:?} 的模型名应在 URL 上"
        );
        let (base_url, hits, server) = serve_counted(r#"{"choices":[]}"#, "application/json");
        let provider = OpenAiProvider::new(
            OpenAiConfig::new(base_url, "sk-test", "main-model").with_protocol(protocol),
        );
        let error = provider
            .complete_chat(&json!({"model": "other-model"}))
            .unwrap_err();
        let message = error.to_string();
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "{protocol:?} 不许把请求发出去"
        );
        server.join().unwrap();
        assert!(
            message.contains("只认请求 URL")
                && message.contains("main-model")
                && message.contains("other-model"),
            "{protocol:?} 应拒绝并点名两侧：{message}"
        );
    }

    // 名单不许漏人：其余协议由请求体定模型，走正常的响应核验。
    for protocol in [
        Protocol::OpenAiChat,
        Protocol::DeepSeekChat,
        Protocol::DashScopeChat,
        Protocol::OpenAiResponses,
        Protocol::AnthropicMessages,
    ] {
        assert!(
            !protocol.model_selected_by_url(),
            "{protocol:?} 的模型名应在请求体里"
        );
    }
}

#[test]
fn url_selected_protocols_still_send_when_the_names_agree() {
    // 反向证据：同名的请求体不许被上面那道门吃掉，否则整条 raw 路径在 Gemini 上就废了。
    let (base_url, server) = serve_json(r#"{"modelVersion":"gemini-2.5-pro","candidates":[]}"#);
    let provider = OpenAiProvider::new(
        OpenAiConfig::new(base_url, "sk-test", "gemini-2.5-pro")
            .with_protocol(Protocol::GeminiGenerateContent),
    );
    assert!(
        provider
            .complete_chat(&json!({"model": "gemini-2.5-pro"}))
            .is_ok()
    );
    server.join().unwrap();

    // 请求体省略 model 时按配置名走，不许误判成「调用方换了模型」。
    let (base_url, server) = serve_json(r#"{"candidates":[]}"#);
    let provider = OpenAiProvider::new(
        OpenAiConfig::new(base_url, "sk-test", "gemini-2.5-pro")
            .with_protocol(Protocol::GeminiGenerateContent),
    );
    assert!(provider.complete_chat(&json!({"temperature": 0.2})).is_ok());
    server.join().unwrap();
}

#[test]
fn raw_chat_over_the_anthropic_conversion_checks_the_body_model() {
    // Anthropic 的转换保留 body 的 model，响应也自报 model：换家族名必须判红。
    let (base_url, server) = serve_json(r#"{"model":"claude-opus-4-1","content":[]}"#);
    let provider = OpenAiProvider::new(
        OpenAiConfig::new(base_url, "sk-test", "claude-sonnet-4-5")
            .with_protocol(Protocol::AnthropicMessages),
    );
    let error = provider
        .complete_chat(&json!({"model": "claude-sonnet-4-5"}))
        .unwrap_err();
    let message = error.to_string();
    server.join().unwrap();
    assert!(
        message.contains("claude-sonnet-4-5") && message.contains("claude-opus-4-1"),
        "{message}"
    );
}

#[test]
fn raw_chat_keeps_the_azure_response_exemption_but_not_the_url_binding() {
    // Azure 的部署名与响应名按设计不同：响应侧照旧豁免。
    let (base_url, server) = serve_json(
        r#"{"model":"gpt-4o-2024-05-13","choices":[{"message":{"content":"hi"},"finish_reason":"stop"}]}"#,
    );
    let provider = OpenAiProvider::new(
        OpenAiConfig::new(base_url, "sk-test", "my-deployment")
            .with_protocol(Protocol::AzureOpenAi),
    );
    assert!(provider.complete_chat(&json!({})).is_ok());
    server.join().unwrap();

    // 但请求体另指一个模型时，URL 里仍是部署名——那身豁免不许扩到这里。
    let (base_url, hits, server) = serve_counted(
        r#"{"model":"gpt-4o-2024-05-13","choices":[{"message":{"content":"hi"},"finish_reason":"stop"}]}"#,
        "application/json",
    );
    let provider = OpenAiProvider::new(
        OpenAiConfig::new(base_url, "sk-test", "my-deployment")
            .with_protocol(Protocol::AzureOpenAi),
    );
    let message = provider
        .complete_chat(&json!({"model": "gpt-4o"}))
        .unwrap_err()
        .to_string();
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "Azure 也不许把丢弃请求名的请求发出去"
    );
    server.join().unwrap();
    assert!(message.contains("只认请求 URL"), "{message}");
}
