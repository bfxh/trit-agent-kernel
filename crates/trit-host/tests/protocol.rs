//! 协议适配的契约测试：三种协议的端点/认证头/请求体/响应解析/流式组装。
//!
//! 不依赖真实网络：请求体与响应都是 fixture JSON，流式事件直接喂给解码器。

use std::collections::BTreeMap;

use serde_json::json;
use trit_host::openai::AwsCredentials;
use trit_host::protocol::{ANTHROPIC_VERSION, DEFAULT_ANTHROPIC_MAX_TOKENS, convert_chat_body};
use trit_host::{OpenAiConfig, Protocol, ProviderRequest, ProviderStreamEvent, SseEvent, ToolSpec};
use trit_orch::{
    Limits, Observation, Plan, Resources, Snapshot, TaskBrief, Ternary, TokenUsage, task_brief,
};
use trit_reasonix::TurnSpec;

fn brief() -> TaskBrief {
    let spec = TurnSpec {
        task: "turn-1".into(),
        objective: "fix bug".into(),
        constraints: Vec::new(),
        stop_when: Vec::new(),
        min_assertions: 1,
        max_tokens: 1_000,
    }
    .task_spec();
    let plan = Plan::new(1, vec![spec]).unwrap();
    let snapshot = Snapshot {
        revision: 1,
        observations: BTreeMap::from([(
            "turn-1".to_owned(),
            Observation {
                authorization: Ternary::True,
                freshness: Ternary::True,
                ..Observation::default()
            },
        )]),
    };
    let limits = Limits {
        workers: 1,
        capacity: Resources::new(1, 1),
        tokens: 1_000,
    };
    let selection = plan.select(&snapshot, &limits).unwrap();
    task_brief(&plan, &selection, "turn-1").unwrap()
}

fn tool(name: &str) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: "run it".into(),
        read_only: false,
        input_schema: None,
    }
}

fn request() -> ProviderRequest {
    ProviderRequest {
        brief: brief(),
        tools: vec![tool("bash"), tool("read_file")],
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

fn config(protocol: Protocol) -> OpenAiConfig {
    OpenAiConfig::new("https://api.example.test", "sk-test", "model-x").with_protocol(protocol)
}

fn sse(data: &str) -> SseEvent {
    SseEvent {
        event: None,
        id: None,
        data: data.into(),
    }
}

#[test]
fn endpoint_and_headers_per_protocol() {
    assert_eq!(
        Protocol::OpenAiChat.endpoint("https://api.openai.com/v1", "gpt-4o", false),
        "https://api.openai.com/v1/chat/completions"
    );
    let headers = Protocol::OpenAiChat.headers("sk-a");
    assert_eq!(headers[0].0, "Authorization");
    assert!(headers[0].1.contains("sk-a"));

    assert_eq!(
        Protocol::AnthropicMessages.endpoint("https://api.anthropic.com", "claude-x", false),
        "https://api.anthropic.com/v1/messages"
    );
    // base 已带 /v1 时不重复拼接。
    assert_eq!(
        Protocol::AnthropicMessages.endpoint("https://api.anthropic.com/v1", "claude-x", false),
        "https://api.anthropic.com/v1/messages"
    );
    let headers = Protocol::AnthropicMessages.headers("sk-ant");
    assert!(headers.iter().any(|(name, _)| *name == "x-api-key"));
    assert!(
        headers
            .iter()
            .any(|(name, value)| *name == "anthropic-version" && value == ANTHROPIC_VERSION)
    );
    assert!(!headers.iter().any(|(name, _)| *name == "Authorization"));

    assert_eq!(
        Protocol::DeepSeekChat.endpoint("https://api.deepseek.com", "deepseek-chat", false),
        "https://api.deepseek.com/chat/completions"
    );
    let headers = Protocol::DeepSeekChat.headers("d-key");
    assert_eq!(headers[0].0, "Authorization");
    assert!(headers[0].1.contains("d-key"));
    assert_eq!(Protocol::DeepSeekChat.api_key_env(), "DEEPSEEK_API_KEY");

    assert_eq!(
        Protocol::DashScopeChat.endpoint(
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            "qwen-plus",
            false
        ),
        "https://dashscope.aliyuncs.com/compatible-mode/v1/chat/completions"
    );
    let headers = Protocol::DashScopeChat.headers("ds-key");
    assert_eq!(headers[0].0, "Authorization");
    assert_eq!(Protocol::DashScopeChat.api_key_env(), "DASHSCOPE_API_KEY");
    assert_eq!(Protocol::DashScopeChat.as_str(), "dashscope-chat");
    assert_eq!(
        Protocol::from_base_url("https://dashscope.aliyuncs.com/compatible-mode/v1"),
        Protocol::DashScopeChat
    );

    assert_eq!(
        Protocol::GeminiGenerateContent.endpoint(
            "https://generativelanguage.googleapis.com",
            "gemini-x",
            false
        ),
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-x:generateContent"
    );
    assert_eq!(
        Protocol::GeminiGenerateContent.endpoint(
            "https://generativelanguage.googleapis.com",
            "gemini-x",
            true
        ),
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-x:streamGenerateContent?alt=sse"
    );
    assert_eq!(
        Protocol::GeminiGenerateContent.headers("g-key")[0].0,
        "x-goog-api-key"
    );

    assert_eq!(
        Protocol::OpenAiResponses.endpoint("https://api.openai.com/v1", "gpt-5", false),
        "https://api.openai.com/v1/responses"
    );
    let headers = Protocol::OpenAiResponses.headers("sk-r");
    assert_eq!(headers[0].0, "Authorization");
    assert_eq!(Protocol::OpenAiResponses.api_key_env(), "OPENAI_API_KEY");
    assert_eq!(Protocol::OpenAiResponses.as_str(), "openai-responses");

    assert_eq!(
        Protocol::AzureOpenAi.endpoint("https://res.openai.azure.com", "my-deploy", false),
        "https://res.openai.azure.com/openai/deployments/my-deploy/chat/completions\
         ?api-version=2024-10-21"
    );
    // base 自带 api-version 时沿用，不重复追加。
    assert_eq!(
        Protocol::AzureOpenAi.endpoint(
            "https://res.openai.azure.com?api-version=2025-01-01-preview",
            "my-deploy",
            true
        ),
        "https://res.openai.azure.com/openai/deployments/my-deploy/chat/completions\
         ?api-version=2025-01-01-preview"
    );
    let headers = Protocol::AzureOpenAi.headers("az-key");
    assert_eq!(headers[0].0, "api-key");
    assert!(!headers.iter().any(|(name, _)| *name == "Authorization"));
    assert_eq!(Protocol::AzureOpenAi.api_key_env(), "AZURE_OPENAI_API_KEY");
    assert_eq!(Protocol::AzureOpenAi.as_str(), "azure-openai");
    assert!(!Protocol::AzureOpenAi.supports_reasoning_control());
    assert!(Protocol::OpenAiResponses.supports_reasoning_control());
}

#[test]
fn chat_body_converts_to_native_shapes() {
    let chat = json!({
        "model": "m",
        "temperature": 0.2,
        "max_tokens": 256,
        "messages": [
            {"role": "system", "content": "sys"},
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": "hello"},
            {"role": "user", "content": "again"}
        ]
    });

    // OpenAI 系（含 DeepSeek、百炼）请求体同构，原样透传。
    assert_eq!(convert_chat_body(Protocol::DashScopeChat, &chat), chat);
    assert_eq!(convert_chat_body(Protocol::OpenAiChat, &chat), chat);

    let anthropic = convert_chat_body(Protocol::AnthropicMessages, &chat);
    assert_eq!(anthropic["max_tokens"], 256);
    assert_eq!(anthropic["temperature"], 0.2);
    assert_eq!(anthropic["system"], "sys");
    assert_eq!(anthropic["messages"][0]["role"], "user");
    assert_eq!(anthropic["messages"][0]["content"][0]["type"], "text");
    assert_eq!(anthropic["messages"][0]["content"][0]["text"], "hi");
    assert_eq!(anthropic["messages"][1]["role"], "assistant");

    let gemini = convert_chat_body(Protocol::GeminiGenerateContent, &chat);
    assert_eq!(gemini["systemInstruction"]["parts"][0]["text"], "sys");
    assert_eq!(gemini["contents"][0]["role"], "user");
    assert_eq!(gemini["contents"][0]["parts"][0]["text"], "hi");
    assert_eq!(gemini["contents"][1]["role"], "model");
    assert_eq!(gemini["contents"][1]["parts"][0]["text"], "hello");
    assert_eq!(gemini["generationConfig"]["maxOutputTokens"], 256);
    assert!(gemini.get("model").is_none());
}

#[test]
fn responses_parse_handles_reasoning_text_and_function_calls() {
    let body = json!({
        "status": "completed",
        "output": [
            {"type": "reasoning", "summary": [{"type": "summary_text", "text": "need a file"}]},
            {"type": "message", "role": "assistant",
             "content": [{"type": "output_text", "text": "looking", "annotations": []}]},
            {"type": "function_call", "id": "fc_1", "call_id": "call_1",
             "name": "read_file", "arguments": "{\"path\":\"src/lib.rs\"}"}
        ],
        "usage": {
            "input_tokens": 120,
            "output_tokens": 30,
            "total_tokens": 150,
            "input_tokens_details": {"cached_tokens": 20}
        }
    })
    .to_string();
    let tools = request().tools;
    let response = Protocol::OpenAiResponses.parse_body(&body, &tools).unwrap();
    assert_eq!(response.text.as_deref(), Some("looking"));
    assert_eq!(response.reasoning.as_deref(), Some("need a file"));
    assert_eq!(response.tool_calls.len(), 1);
    assert_eq!(response.tool_calls[0].call_id, "call_1");
    assert_eq!(response.tool_calls[0].tool, "read_file");
    assert_eq!(response.tool_calls[0].paths, ["src/lib.rs"]);
    assert_eq!(response.usage.prompt_tokens, 120);
    assert_eq!(response.usage.completion_tokens, 30);
    assert_eq!(response.usage.cache_hit_tokens, 20);
    assert_eq!(response.usage.cache_miss_tokens, 100);
    assert!(!response.usage.estimated);
}

#[test]
fn responses_parse_fails_closed_on_error_status() {
    let body = json!({
        "status": "failed",
        "error": {"code": "server_error", "message": "boom"},
        "output": []
    })
    .to_string();
    let error = Protocol::OpenAiResponses
        .parse_body(&body, &request().tools)
        .unwrap_err();
    assert!(error.to_string().contains("boom"), "{error}");
}

#[test]
fn responses_stream_assembles_text_and_tool_call() {
    let mut decoder = Protocol::OpenAiResponses.stream_decoder();
    for data in [
        json!({"type": "response.output_text.delta", "delta": "lo"}).to_string(),
        json!({"type": "response.output_text.delta", "delta": "ok"}).to_string(),
        json!({
            "type": "response.output_item.added",
            "item": {
                "type": "function_call",
                "id": "fc_1",
                "call_id": "call_1",
                "name": "read_file",
                "arguments": ""
            }
        })
        .to_string(),
        json!({
            "type": "response.function_call_arguments.delta",
            "item_id": "fc_1",
            "delta": "{\"path\":"
        })
        .to_string(),
        json!({
            "type": "response.function_call_arguments.delta",
            "item_id": "fc_1",
            "delta": "\"src/main.rs\"}"
        })
        .to_string(),
        json!({
            "type": "response.completed",
            "response": {
                "status": "completed",
                "usage": {"input_tokens": 40, "output_tokens": 12, "total_tokens": 52}
            }
        })
        .to_string(),
    ] {
        decoder.push(&sse(&data)).unwrap();
    }
    let response = decoder.finish(&request().tools).unwrap();
    assert_eq!(response.text.as_deref(), Some("look"));
    assert_eq!(response.tool_calls.len(), 1);
    assert_eq!(response.tool_calls[0].call_id, "call_1");
    assert_eq!(response.tool_calls[0].paths, ["src/main.rs"]);
    assert_eq!(response.usage.prompt_tokens, 40);
    assert_eq!(response.usage.completion_tokens, 12);
}

#[test]
fn chat_body_converts_to_responses_shape() {
    let chat = json!({
        "model": "m",
        "max_tokens": 256,
        "messages": [
            {"role": "system", "content": "sys"},
            {"role": "user", "content": "hi"}
        ]
    });
    let responses = convert_chat_body(Protocol::OpenAiResponses, &chat);
    assert_eq!(responses["model"], "m");
    assert_eq!(responses["instructions"], "sys");
    assert_eq!(responses["max_output_tokens"], 256);
    assert_eq!(responses["input"][0]["role"], "user");
    assert_eq!(responses["input"][0]["content"][0]["type"], "input_text");
    assert_eq!(responses["input"][0]["content"][0]["text"], "hi");
    assert!(responses.get("messages").is_none());
}

#[test]
fn responses_body_flattens_tools_and_uses_instructions() {
    let body = Protocol::OpenAiResponses.build_body(&config(Protocol::OpenAiResponses), &request());
    let system = body["instructions"]
        .as_str()
        .expect("instructions 是顶层字符串");
    assert!(system.contains("headless coding agent"), "{system}");
    assert_eq!(body["input"][0]["role"], "user");
    assert_eq!(body["input"][0]["content"][0]["type"], "input_text");
    let tools = body["tools"].as_array().expect("tools 是数组");
    assert_eq!(tools.len(), 2);
    // Responses 的工具定义是摊平的，没有 function 包一层。
    assert_eq!(tools[0]["type"], "function");
    assert_eq!(tools[0]["name"], "bash");
    assert!(tools[0].get("function").is_none());
}

#[test]
fn protocol_names_parse_and_unknown_fails_closed() {
    assert_eq!(Protocol::parse("openai").unwrap(), Protocol::OpenAiChat);
    assert_eq!(
        Protocol::parse("openai-chat").unwrap(),
        Protocol::OpenAiChat
    );
    assert_eq!(
        Protocol::parse("anthropic-messages").unwrap(),
        Protocol::AnthropicMessages
    );
    assert_eq!(
        Protocol::parse("claude").unwrap(),
        Protocol::AnthropicMessages
    );
    assert_eq!(
        Protocol::parse("gemini").unwrap(),
        Protocol::GeminiGenerateContent
    );
    assert_eq!(Protocol::parse("").unwrap(), Protocol::OpenAiChat);

    // 真正未知的协议名必须失败，并在报错里列出全部 9 个。
    let error = Protocol::parse("bogus-protocol").unwrap_err();
    let message = error.to_string();
    assert!(message.contains("unknown protocol"), "{message}");
    assert!(message.contains("anthropic-messages"), "{message}");
    assert!(message.contains("bedrock-converse"), "{message}");
    assert!(message.contains("vertex-generate-content"), "{message}");
    assert_eq!(Protocol::parse("deepseek").unwrap(), Protocol::DeepSeekChat);
    assert_eq!(
        Protocol::parse("deepseek-chat").unwrap(),
        Protocol::DeepSeekChat
    );
    for alias in ["dashscope", "bailian", "aliyun", "qwen"] {
        assert_eq!(Protocol::parse(alias).unwrap(), Protocol::DashScopeChat);
    }
    for alias in ["openai-responses", "responses", "v1-responses"] {
        assert_eq!(Protocol::parse(alias).unwrap(), Protocol::OpenAiResponses);
    }
    for alias in ["azure", "azure-openai", "azure-chat"] {
        assert_eq!(Protocol::parse(alias).unwrap(), Protocol::AzureOpenAi);
    }
    for alias in ["bedrock", "bedrock-converse", "aws-bedrock"] {
        assert_eq!(Protocol::parse(alias).unwrap(), Protocol::BedrockConverse);
    }
    for alias in [
        "vertex",
        "vertex-ai",
        "vertex-generate-content",
        "google-vertex",
    ] {
        assert_eq!(
            Protocol::parse(alias).unwrap(),
            Protocol::VertexGenerateContent
        );
    }
    assert_eq!(Protocol::ALL.len(), 9);
}

#[test]
fn base_url_inference_picks_known_hosts() {
    assert_eq!(
        Protocol::from_base_url("https://api.anthropic.com"),
        Protocol::AnthropicMessages
    );
    assert_eq!(
        Protocol::from_base_url("https://generativelanguage.googleapis.com"),
        Protocol::GeminiGenerateContent
    );
    assert_eq!(
        Protocol::from_base_url("https://api.openai.com/v1"),
        Protocol::OpenAiChat
    );
    assert_eq!(
        Protocol::from_base_url("https://my-gateway.internal/v1"),
        Protocol::OpenAiChat
    );
    assert_eq!(
        Protocol::from_base_url("https://dashscope.aliyuncs.com/compatible-mode/v1"),
        Protocol::DashScopeChat
    );
    assert_eq!(
        Protocol::from_base_url("https://bailian.console.aliyun.com/api/v1"),
        Protocol::DashScopeChat
    );
    assert_eq!(
        Protocol::from_base_url("https://myres.openai.azure.com"),
        Protocol::AzureOpenAi
    );
    assert_eq!(
        Protocol::from_base_url("https://bedrock-runtime.us-east-1.amazonaws.com"),
        Protocol::BedrockConverse
    );
    assert_eq!(
        Protocol::from_base_url(
            "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/us-central1/publishers/google"
        ),
        Protocol::VertexGenerateContent
    );
    // api.openai.com 既能走 Chat 也能走 Responses，不能靠主机推断。
    assert_eq!(
        Protocol::from_base_url("https://api.openai.com/v1"),
        Protocol::OpenAiChat
    );
}

#[test]
fn anthropic_body_carries_system_max_tokens_and_tools() {
    let request = request();
    let body =
        Protocol::AnthropicMessages.build_body(&config(Protocol::AnthropicMessages), &request);

    assert_eq!(body["model"], "model-x");
    assert_eq!(body["max_tokens"], DEFAULT_ANTHROPIC_MAX_TOKENS);
    let system = body["system"].as_str().expect("system 是顶层字符串");
    assert!(!system.is_empty());
    assert_eq!(body["messages"][0]["role"], "user");
    assert_eq!(body["messages"][0]["content"][0]["type"], "text");
    let user = body["messages"][0]["content"][0]["text"]
        .as_str()
        .expect("user 文本");
    assert!(user.contains("Continue the task"), "{user}");

    let tools = body["tools"].as_array().expect("tools 数组");
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["name"], "bash");
    assert_eq!(tools[0]["input_schema"]["type"], "object");
    assert!(
        tools[0].get("type").is_none(),
        "Anthropic 不用 function 包装"
    );
    assert_eq!(body["tool_choice"]["type"], "auto");
}

#[test]
fn gemini_body_carries_system_instruction_and_declarations() {
    let request = request();
    let body = Protocol::GeminiGenerateContent
        .build_body(&config(Protocol::GeminiGenerateContent), &request);

    let system = body["systemInstruction"]["parts"][0]["text"]
        .as_str()
        .expect("systemInstruction");
    assert!(!system.is_empty());
    assert_eq!(body["contents"][0]["role"], "user");
    let user = body["contents"][0]["parts"][0]["text"]
        .as_str()
        .expect("user text");
    assert!(user.contains("Continue the task"), "{user}");

    let declarations = body["tools"][0]["functionDeclarations"]
        .as_array()
        .expect("functionDeclarations");
    assert_eq!(declarations.len(), 2);
    assert_eq!(declarations[0]["name"], "bash");
    assert!(declarations[0]["parameters"]["type"].as_str().is_some());
    assert_eq!(body["toolConfig"]["functionCallingConfig"]["mode"], "AUTO");
}

#[test]
fn anthropic_parse_maps_tool_use_and_usage() {
    let tools = vec![tool("bash")];
    let body = r#"{
        "content": [
            {"type": "text", "text": "working"},
            {"type": "tool_use", "id": "toolu_1", "name": "bash", "input": {"command": "ls"}}
        ],
        "stop_reason": "tool_use",
        "usage": {"input_tokens": 10, "output_tokens": 5,
                  "cache_read_input_tokens": 3, "cache_creation_input_tokens": 2}
    }"#;
    let response = Protocol::AnthropicMessages
        .parse_body(body, &tools)
        .unwrap();
    assert_eq!(response.tool_calls.len(), 1);
    assert_eq!(response.tool_calls[0].tool, "bash");
    assert_eq!(response.tool_calls[0].command.as_deref(), Some("ls"));
    assert_eq!(response.usage.prompt_tokens, 15);
    assert_eq!(response.usage.cache_hit_tokens, 3);
    assert_eq!(response.usage.cache_miss_tokens, 12);
    assert_eq!(response.usage.completion_tokens, 5);
    assert!(!response.usage.estimated);
    assert_eq!(response.text.as_deref(), Some("working"));
    assert_eq!(response.reasoning, None, "没有思考块时不许凭空造出推理");
}

/// 非流式的思考块此前被整块丢掉（流式路径已在收 `thinking_delta`）：
/// 丢掉的不只是一段展示文本，上层 `EmptyProposal` 判据会漏掉 reasoning，
/// 「只思考、没正文」的一轮会被判成空提议中止。
#[test]
fn anthropic_parse_keeps_thinking_blocks() {
    let tools = vec![tool("bash")];
    let body = r#"{
        "content": [
            {"type": "thinking", "thinking": "先看目录再决定", "signature": "sig_1"},
            {"type": "text", "text": "working"},
            {"type": "tool_use", "id": "toolu_3", "name": "bash", "input": {"command": "ls"}}
        ],
        "usage": {"input_tokens": 1, "output_tokens": 1}
    }"#;
    let response = Protocol::AnthropicMessages
        .parse_body(body, &tools)
        .unwrap();
    assert_eq!(response.reasoning.as_deref(), Some("先看目录再决定"));
    assert_eq!(response.text.as_deref(), Some("working"));
    assert_eq!(response.tool_calls.len(), 1);

    let thinking_only = r#"{
        "content": [
            {"type": "thinking", "thinking": "第一段"},
            {"type": "thinking", "thinking": "第二段"}
        ],
        "usage": {"input_tokens": 1, "output_tokens": 1}
    }"#;
    let response = Protocol::AnthropicMessages
        .parse_body(thinking_only, &tools)
        .unwrap();
    assert_eq!(response.text, None, "思考不能当成正文回给上层");
    assert_eq!(
        response.reasoning.as_deref(),
        Some("第一段第二段"),
        "多个思考块按出现顺序拼接，与 text 块的口径一致"
    );
    assert!(
        response.tool_calls.is_empty() && response.completion.is_none(),
        "思考块不能被误判成工具调用"
    );
}

#[test]
fn anthropic_parse_maps_completion_claim() {
    let tools = vec![tool("bash")];
    let body = r#"{
        "content": [{"type": "tool_use", "id": "toolu_2", "name": "complete_subtask",
                     "input": {"criteria": [{"id": "c1", "kind": "diff", "paths": ["a.txt"]}]}}],
        "usage": {"input_tokens": 1, "output_tokens": 1}
    }"#;
    let response = Protocol::AnthropicMessages
        .parse_body(body, &tools)
        .unwrap();
    assert!(response.tool_calls.is_empty());
    let claim = response.completion.expect("completion claim");
    assert_eq!(claim.criteria.len(), 1);
    assert_eq!(claim.criteria[0].id, "c1");
}

#[test]
fn anthropic_parse_maps_error() {
    let body = r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#;
    let error = Protocol::AnthropicMessages
        .parse_body(body, &[])
        .unwrap_err();
    assert!(error.to_string().contains("overloaded"), "{error}");
}

#[test]
fn gemini_parse_maps_function_call_and_usage() {
    let tools = vec![tool("bash")];
    let body = r#"{
        "candidates": [{"content": {"parts": [
            {"text": "ok"},
            {"functionCall": {"name": "bash", "args": {"command": "pwd"}}}
        ]}, "finishReason": "STOP"}],
        "usageMetadata": {"promptTokenCount": 20, "candidatesTokenCount": 7,
                          "cachedContentTokenCount": 5}
    }"#;
    let response = Protocol::GeminiGenerateContent
        .parse_body(body, &tools)
        .unwrap();
    assert_eq!(response.tool_calls.len(), 1);
    assert_eq!(response.tool_calls[0].command.as_deref(), Some("pwd"));
    assert_eq!(response.usage.prompt_tokens, 20);
    assert_eq!(response.usage.cache_hit_tokens, 5);
    assert_eq!(response.usage.cache_miss_tokens, 15);
    assert_eq!(response.usage.completion_tokens, 7);
    assert_eq!(response.text.as_deref(), Some("ok"));
}

/// Gemini 用 `thought: true` 标思考块；不认这个标记会把推理混进正文，
/// 上层拿到的「答案」其实是模型的中间推理。
#[test]
fn gemini_parse_separates_thought_parts() {
    let tools = vec![tool("bash")];
    let body = r#"{
        "candidates": [{"content": {"parts": [
            {"text": "先算一遍", "thought": true},
            {"text": "ok"},
            {"functionCall": {"name": "bash", "args": {"command": "pwd"}}}
        ]}, "finishReason": "STOP"}]
    }"#;
    let response = Protocol::GeminiGenerateContent
        .parse_body(body, &tools)
        .unwrap();
    assert_eq!(response.reasoning.as_deref(), Some("先算一遍"));
    assert_eq!(response.text.as_deref(), Some("ok"));
    assert_eq!(response.tool_calls.len(), 1);

    let thought_only = r#"{
        "candidates": [{"content": {"parts": [{"text": "只想了一段", "thought": true}]},
                        "finishReason": "STOP"}]
    }"#;
    let response = Protocol::GeminiGenerateContent
        .parse_body(thought_only, &[])
        .unwrap();
    assert_eq!(response.text, None);
    assert_eq!(response.reasoning.as_deref(), Some("只想了一段"));
}

#[test]
fn anthropic_stream_assembles_tool_use_and_usage() {
    let tools = vec![tool("bash")];
    let mut decoder = Protocol::AnthropicMessages.stream_decoder();
    let chunks = [
        r#"{"type":"message_start","message":{"usage":{"input_tokens":10,"output_tokens":1}}}"#,
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_9","name":"bash"}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"comm"}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"and\":\"ls\"}"}}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":4}}"#,
        r#"{"type":"message_stop"}"#,
    ];
    let mut events = Vec::new();
    for chunk in chunks {
        events.extend(decoder.push(&sse(chunk)).unwrap());
    }
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ProviderStreamEvent::ToolCallDelta { .. })),
        "必须转出工具增量"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ProviderStreamEvent::Done))
    );
    let response = decoder.finish(&tools).unwrap();
    assert_eq!(response.tool_calls.len(), 1);
    assert_eq!(response.tool_calls[0].tool, "bash");
    assert_eq!(response.tool_calls[0].command.as_deref(), Some("ls"));
    assert_eq!(response.usage.completion_tokens, 4);
}

#[test]
fn anthropic_stream_maps_error_event() {
    let mut decoder = Protocol::AnthropicMessages.stream_decoder();
    let error = decoder
        .push(&sse(
            r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#,
        ))
        .unwrap_err();
    assert!(error.to_string().contains("stream error"), "{error}");
}

#[test]
fn gemini_stream_assembles_function_call() {
    let tools = vec![tool("bash")];
    let mut decoder = Protocol::GeminiGenerateContent.stream_decoder();
    let chunks = [
        r#"{"candidates":[{"content":{"parts":[{"text":"hi"}]}}]}"#,
        r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"bash","args":{"command":"ls"}}}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":4,"candidatesTokenCount":2}}"#,
    ];
    let mut events = Vec::new();
    for chunk in chunks {
        events.extend(decoder.push(&sse(chunk)).unwrap());
    }
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ProviderStreamEvent::TextDelta(text) if text == "hi"))
    );
    let response = decoder.finish(&tools).unwrap();
    assert_eq!(response.tool_calls.len(), 1);
    assert_eq!(response.tool_calls[0].command.as_deref(), Some("ls"));
    assert_eq!(response.usage.prompt_tokens, 4);
}

#[test]
fn gemini_stream_separates_thought_parts() {
    let tools = vec![tool("bash")];
    let mut decoder = Protocol::GeminiGenerateContent.stream_decoder();
    let chunks = [
        r#"{"candidates":[{"content":{"parts":[{"text":"先算一遍","thought":true}]}}]}"#,
        r#"{"candidates":[{"content":{"parts":[{"text":"结论"}]},"finishReason":"STOP"}]}"#,
    ];
    let mut events = Vec::new();
    for chunk in chunks {
        events.extend(decoder.push(&sse(chunk)).unwrap());
    }
    assert!(
        events.iter().any(
            |event| matches!(event, ProviderStreamEvent::ReasoningDelta(text) if text == "先算一遍")
        ),
        "思考增量必须转出 ReasoningDelta"
    );
    assert!(
        !events.iter().any(
            |event| matches!(event, ProviderStreamEvent::TextDelta(text) if text == "先算一遍")
        ),
        "思考不许混进 TextDelta"
    );
    let response = decoder.finish(&tools).unwrap();
    assert_eq!(response.reasoning.as_deref(), Some("先算一遍"));
    assert_eq!(response.text.as_deref(), Some("结论"));
}

#[test]
fn bedrock_endpoint_and_bearer_or_sigv4_headers() {
    assert_eq!(
        Protocol::BedrockConverse.endpoint(
            "https://bedrock-runtime.us-east-1.amazonaws.com/",
            "anthropic.claude-3-5-sonnet-20240620-v1:0",
            false
        ),
        "https://bedrock-runtime.us-east-1.amazonaws.com/model/\
         anthropic.claude-3-5-sonnet-20240620-v1:0/converse"
    );
    assert_eq!(
        Protocol::BedrockConverse.endpoint(
            "https://bedrock-runtime.us-east-1.amazonaws.com/",
            "anthropic.claude-3-5-sonnet-20240620-v1:0",
            true
        ),
        "https://bedrock-runtime.us-east-1.amazonaws.com/model/\
         anthropic.claude-3-5-sonnet-20240620-v1:0/converse-stream"
    );
    assert_eq!(
        Protocol::BedrockConverse.api_key_env(),
        "AWS_BEARER_TOKEN_BEDROCK"
    );

    // 没有 AK/SK：沿用 Bearer，头部不含签名。
    let cfg = config(Protocol::BedrockConverse);
    let url = Protocol::BedrockConverse.endpoint(&cfg.base_url, &cfg.model, false);
    let headers = Protocol::BedrockConverse
        .request_headers(&cfg, "POST", &url, b"{}")
        .unwrap();
    assert_eq!(headers[0].0, "Authorization");
    assert!(
        headers[0].1.starts_with("Bearer sk-test"),
        "{}",
        headers[0].1
    );
    assert!(!headers[0].1.contains("AWS4-HMAC-SHA256"));

    // 配置 AK/SK：改走 SigV4，必须带 x-amz-date / x-amz-content-sha256。
    let signed = OpenAiConfig::new("https://bedrock-runtime.us-east-1.amazonaws.com", "", "m")
        .with_protocol(Protocol::BedrockConverse)
        .with_aws_credentials(Some(AwsCredentials {
            access_key: "AKIDEXAMPLE".into(),
            secret_key: "secret".into(),
            session_token: None,
        }));
    let url = Protocol::BedrockConverse.endpoint(&signed.base_url, &signed.model, false);
    let headers = Protocol::BedrockConverse
        .request_headers(&signed, "POST", &url, b"{\"messages\":[]}")
        .unwrap();
    let names = headers
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        ["Authorization", "x-amz-content-sha256", "x-amz-date"],
        "{headers:?}"
    );
    assert!(
        headers[0]
            .1
            .starts_with("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/"),
        "{}",
        headers[0].1
    );
    assert!(
        headers[0].1.contains("/us-east-1/bedrock/aws4_request"),
        "{}",
        headers[0].1
    );
    assert!(!headers.iter().any(|(_, value)| value.starts_with("Bearer")));

    // 别的协议不会因为配置了 AK/SK 而被签名。
    let gemini = config(Protocol::GeminiGenerateContent);
    let headers = Protocol::GeminiGenerateContent
        .request_headers(&gemini, "POST", "https://x.test/v1beta/models/m", b"{}")
        .unwrap();
    assert_eq!(headers[0].0, "x-goog-api-key");
}

#[test]
fn bedrock_body_carries_system_messages_tools_and_inference_config() {
    let request = request();
    let mut cfg = config(Protocol::BedrockConverse);
    cfg.max_output_tokens = Some(512);
    let body = Protocol::BedrockConverse.build_body(&cfg, &request);

    let system = body["system"][0]["text"].as_str().expect("system 数组");
    assert!(!system.is_empty());
    assert_eq!(body["messages"][0]["role"], "user");
    assert!(
        body["messages"][0]["content"][0].get("type").is_none(),
        "Converse 的 content block 只有 text"
    );
    let user = body["messages"][0]["content"][0]["text"]
        .as_str()
        .expect("user 文本");
    assert!(user.contains("Continue the task"), "{user}");

    let tools = body["toolConfig"]["tools"]
        .as_array()
        .expect("toolConfig.tools");
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["toolSpec"]["name"], "bash");
    assert_eq!(tools[0]["toolSpec"]["description"], "run it");
    assert!(
        tools[0]["toolSpec"]["inputSchema"]["json"]["type"]
            .as_str()
            .is_some(),
        "inputSchema.json 必须是 JSON Schema 对象"
    );
    assert_eq!(body["toolConfig"]["toolChoice"]["auto"], json!({}));
    assert_eq!(body["inferenceConfig"]["maxTokens"], 512);
    // Converse 没有 OpenAI 的 `stream` 字段，同步路径不能带。
    assert!(body.get("stream").is_none());
}

#[test]
fn bedrock_parse_maps_tool_use_usage_and_error() {
    let tools = vec![tool("bash")];
    let body = r#"{
        "output": {"message": {"role": "assistant", "content": [
            {"text": "working"},
            {"toolUse": {"toolUseId": "tu-1", "name": "bash", "input": {"command": "ls"}}}
        ]}},
        "stopReason": "tool_use",
        "usage": {"inputTokens": 30, "outputTokens": 8, "totalTokens": 38}
    }"#;
    let response = Protocol::BedrockConverse.parse_body(body, &tools).unwrap();
    assert_eq!(response.text.as_deref(), Some("working"));
    assert_eq!(response.tool_calls.len(), 1);
    assert_eq!(response.tool_calls[0].tool, "bash");
    assert_eq!(response.tool_calls[0].command.as_deref(), Some("ls"));
    assert_eq!(response.usage.prompt_tokens, 30);
    assert_eq!(response.usage.completion_tokens, 8);
    // Converse 不暴露缓存命中：按 fresh 计，且不冒充精确值。
    assert_eq!(response.usage.cache_hit_tokens, 0);
    assert_eq!(response.usage.cache_miss_tokens, 30);
    assert!(!response.usage.estimated);

    let error = Protocol::BedrockConverse
        .parse_body(r#"{"error":{"message":"bad model"}}"#, &[])
        .unwrap_err();
    assert!(error.to_string().contains("bad model"), "{error}");
}

#[test]
fn bedrock_reasoning_is_never_injected() {
    assert!(!Protocol::BedrockConverse.supports_reasoning_control());
    assert!(Protocol::VertexGenerateContent.supports_reasoning_control());
    let request = request();
    let body = Protocol::BedrockConverse.build_body(&config(Protocol::BedrockConverse), &request);
    assert!(body.get("additionalModelRequestFields").is_none());
    assert!(body.get("thinking").is_none());
}

#[test]
fn bedrock_sse_decoder_fails_closed_instead_of_degrading() {
    let mut decoder = Protocol::BedrockConverse.stream_decoder();
    let error = decoder.push(&sse(r#"{"x":1}"#)).unwrap_err();
    assert!(error.to_string().contains("bedrock-converse"), "{error}");
    assert!(error.to_string().contains("converse-stream"), "{error}");
}

#[test]
fn chat_body_converts_to_bedrock_shape() {
    let chat = json!({
        "messages": [
            {"role": "system", "content": "sys"},
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": "ok"}
        ],
        "max_tokens": 64,
        "temperature": 0.2
    });
    let body = convert_chat_body(Protocol::BedrockConverse, &chat);
    assert_eq!(body["system"][0]["text"], "sys");
    assert_eq!(body["messages"][0]["role"], "user");
    assert_eq!(body["messages"][0]["content"][0]["text"], "hi");
    assert_eq!(body["messages"][1]["role"], "assistant");
    assert_eq!(body["inferenceConfig"]["maxTokens"], 64);
    assert_eq!(body["inferenceConfig"]["temperature"], 0.2);
}

#[test]
fn vertex_endpoint_is_project_scoped_and_reuses_gemini_shape() {
    let base = "https://us-central1-aiplatform.googleapis.com/v1/projects/proj-1/\
                locations/us-central1/publishers/google";
    assert_eq!(
        Protocol::VertexGenerateContent.endpoint(base, "gemini-1.5-pro", false),
        "https://us-central1-aiplatform.googleapis.com/v1/projects/proj-1/\
         locations/us-central1/publishers/google/models/gemini-1.5-pro:generateContent"
    );
    assert_eq!(
        Protocol::VertexGenerateContent.endpoint(base, "gemini-1.5-pro", true),
        "https://us-central1-aiplatform.googleapis.com/v1/projects/proj-1/\
         locations/us-central1/publishers/google/models/gemini-1.5-pro:\
         streamGenerateContent?alt=sse"
    );
    assert_eq!(
        Protocol::VertexGenerateContent.api_key_env(),
        "VERTEX_ACCESS_TOKEN"
    );
    assert_eq!(
        Protocol::VertexGenerateContent.headers("tok")[0].1,
        "Bearer tok"
    );

    // 请求/响应形状与 Gemini 完全一致，只是端点与鉴权不同。
    let request = request();
    let body = Protocol::VertexGenerateContent
        .build_body(&config(Protocol::VertexGenerateContent), &request);
    let declarations = body["tools"][0]["functionDeclarations"]
        .as_array()
        .expect("functionDeclarations");
    assert_eq!(declarations.len(), 2);
    assert!(body["systemInstruction"]["parts"][0]["text"].is_string());
    assert!(body["contents"][0]["parts"][0]["text"].is_string());

    let parsed = Protocol::VertexGenerateContent
        .parse_body(
            r#"{"candidates":[{"content":{"parts":[
                {"text":"ok"},
                {"functionCall":{"name":"bash","args":{"command":"pwd"}}}
            ]}}],"usageMetadata":{"promptTokenCount":9,"candidatesTokenCount":3}}"#,
            &[tool("bash")],
        )
        .unwrap();
    assert_eq!(parsed.tool_calls[0].command.as_deref(), Some("pwd"));
    assert_eq!(parsed.usage.prompt_tokens, 9);
}
