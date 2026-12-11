//! 模型协议适配：同一份 `ProviderRequest` / `ProviderResponse`，按协议构造请求与解析响应。
//!
//! 协议差异只集中在这里：端点、认证头、请求体、响应解析、流式事件。为了不让三份
//! 解析逻辑各自漂移，请求体以 OpenAI Chat 为中间态再转换；响应把各协议的 tool 调用
//! 归一成 OpenAI 的 `message.tool_calls`，复用 `openai::parse_message` 解释工具语义。
//!
//! 已支持：`openai-chat`、`openai-responses`、`azure-openai`、`deepseek-chat`、
//! `dashscope-chat`、`anthropic-messages`、`gemini-generate-content`。

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::openai::{self, OpenAiConfig};
use crate::provider_stream::{ProviderStreamEvent, SseEvent};
use crate::{AgentError, ProviderRequest, ProviderResponse, ToolSpec};
use trit_reasonix::HostUsage;

/// Anthropic Messages API 版本头。变更协议版本必须显式改这里，不读环境变量。
pub const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Anthropic 未配置输出上限时的默认 `max_tokens`（该协议必填）。
pub const DEFAULT_ANTHROPIC_MAX_TOKENS: u64 = 4_096;

/// Azure OpenAI 的 `api-version` 默认值；可用 `AZURE_OPENAI_API_VERSION` 或
/// base_url 里的 `api-version=` 覆盖。
pub const AZURE_API_VERSION: &str = "2024-10-21";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Protocol {
    #[default]
    OpenAiChat,
    /// DeepSeek：OpenAI Chat 兼容的传输，独立的默认端点与凭据变量。
    DeepSeekChat,
    /// 阿里云百炼（DashScope）兼容模式：OpenAI Chat 传输，
    /// 推理开关是顶层 `enable_thinking`，不是 OpenAI 的 `reasoning_effort`。
    DashScopeChat,
    /// OpenAI Responses API（`/v1/responses`）：请求用 `input`/`instructions`，
    /// 响应用 `output[]` items，与 Chat Completions 不同构。
    OpenAiResponses,
    /// Azure OpenAI：`api-key` 认证头 + `/openai/deployments/{deployment}` 路径 +
    /// `api-version` 查询参数；请求/响应体与 OpenAI Chat 同构。
    AzureOpenAi,
    /// Amazon Bedrock Converse：`/model/{modelId}/converse`，请求是
    /// `messages` / `system` / `inferenceConfig` / `toolConfig`，响应是
    /// `output.message.content`（`text` 与 `toolUse`）。认证走 SigV4 或 Bearer。
    BedrockConverse,
    /// Google Vertex AI generateContent：请求/响应与 Gemini 同构，
    /// 端点带 project/location，认证是 OAuth2 access token。
    VertexGenerateContent,
    AnthropicMessages,
    GeminiGenerateContent,
}

impl Protocol {
    pub const ALL: [Protocol; 9] = [
        Protocol::OpenAiChat,
        Protocol::DeepSeekChat,
        Protocol::DashScopeChat,
        Protocol::OpenAiResponses,
        Protocol::AzureOpenAi,
        Protocol::BedrockConverse,
        Protocol::VertexGenerateContent,
        Protocol::AnthropicMessages,
        Protocol::GeminiGenerateContent,
    ];

    /// 解析协议名；别名覆盖常见写法，未知名字 fail closed 并列出支持项。
    pub fn parse(name: &str) -> Result<Self, AgentError> {
        let normalized = name.trim().to_ascii_lowercase().replace('_', "-");
        match normalized.as_str() {
            "" | "openai" | "openai-chat" | "chat-completions" => Ok(Self::OpenAiChat),
            "deepseek" | "deepseek-chat" | "deepseek-reasoner" => Ok(Self::DeepSeekChat),
            "dashscope" | "dashscope-chat" | "bailian" | "aliyun" | "qwen" => {
                Ok(Self::DashScopeChat)
            }
            "openai-responses" | "responses" | "v1-responses" => Ok(Self::OpenAiResponses),
            "azure" | "azure-openai" | "azure-chat" => Ok(Self::AzureOpenAi),
            "bedrock" | "bedrock-converse" | "aws-bedrock" => Ok(Self::BedrockConverse),
            "vertex" | "vertex-ai" | "vertex-generate-content" | "google-vertex" => {
                Ok(Self::VertexGenerateContent)
            }
            "anthropic" | "anthropic-messages" | "claude" => Ok(Self::AnthropicMessages),
            "gemini" | "google" | "gemini-generate-content" | "generate-content" => {
                Ok(Self::GeminiGenerateContent)
            }
            other => Err(AgentError::Provider(format!(
                "unknown protocol {other:?}; supported: openai-chat, deepseek-chat, \
                 dashscope-chat, openai-responses, azure-openai, bedrock-converse, \
                 vertex-generate-content, anthropic-messages, gemini-generate-content"
            ))),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::OpenAiChat => "openai-chat",
            Self::DeepSeekChat => "deepseek-chat",
            Self::DashScopeChat => "dashscope-chat",
            Self::OpenAiResponses => "openai-responses",
            Self::AzureOpenAi => "azure-openai",
            Self::BedrockConverse => "bedrock-converse",
            Self::VertexGenerateContent => "vertex-generate-content",
            Self::AnthropicMessages => "anthropic-messages",
            Self::GeminiGenerateContent => "gemini-generate-content",
        }
    }

    /// 未显式指定协议时按 base_url 推断；未知主机保留 OpenAI Chat（兼容自建网关）。
    ///
    /// Responses 不参与推断：同一个 `api.openai.com` 既能走 Chat 也能走 Responses，
    /// 猜错会静默换掉请求形状，必须显式选。
    pub fn from_base_url(base_url: &str) -> Self {
        let lower = base_url.to_ascii_lowercase();
        if lower.contains("deepseek") {
            Self::DeepSeekChat
        } else if lower.contains("dashscope") || lower.contains("bailian") {
            Self::DashScopeChat
        } else if lower.contains("openai.azure.com") {
            Self::AzureOpenAi
        } else if lower.contains("bedrock-runtime") {
            Self::BedrockConverse
        } else if lower.contains("aiplatform.googleapis.com") {
            Self::VertexGenerateContent
        } else if lower.contains("anthropic") {
            Self::AnthropicMessages
        } else if lower.contains("generativelanguage.googleapis.com") {
            Self::GeminiGenerateContent
        } else {
            Self::OpenAiChat
        }
    }

    /// 该协议有没有可用的推理开关。
    ///
    /// `openai-chat` 与 `azure-openai` 返回 false：官方 Chat Completions 没有
    /// "关闭推理"的等价字段，自动注入会被严格网关 400。
    /// Responses 有 `reasoning.effort` 可调档，返回 true。
    pub fn supports_reasoning_control(&self) -> bool {
        !matches!(
            self,
            Self::OpenAiChat | Self::AzureOpenAi | Self::BedrockConverse
        )
    }

    /// 可用环境变量名；用于报错时提示该配哪个变量。
    pub fn api_key_env(&self) -> &'static str {
        match self {
            Self::OpenAiChat => "OPENAI_API_KEY",
            Self::DeepSeekChat => "DEEPSEEK_API_KEY",
            Self::DashScopeChat => "DASHSCOPE_API_KEY",
            Self::OpenAiResponses => "OPENAI_API_KEY",
            Self::AzureOpenAi => "AZURE_OPENAI_API_KEY",
            Self::BedrockConverse => "AWS_BEARER_TOKEN_BEDROCK",
            Self::VertexGenerateContent => "VERTEX_ACCESS_TOKEN",
            Self::AnthropicMessages => "ANTHROPIC_API_KEY",
            Self::GeminiGenerateContent => "GEMINI_API_KEY",
        }
    }

    pub fn endpoint(&self, base_url: &str, model: &str, stream: bool) -> String {
        let base = base_url.trim_end_matches('/');
        match self {
            Self::OpenAiChat | Self::DeepSeekChat | Self::DashScopeChat => {
                join(base, "chat/completions")
            }
            Self::OpenAiResponses => join(base, "responses"),
            Self::BedrockConverse => format!(
                "{base}/model/{model}/{}",
                if stream {
                    "converse-stream"
                } else {
                    "converse"
                }
            ),
            Self::VertexGenerateContent => format!(
                "{base}/models/{model}:{}",
                if stream {
                    "streamGenerateContent?alt=sse"
                } else {
                    "generateContent"
                }
            ),
            Self::AzureOpenAi => {
                // base 可带 `?api-version=...` 覆盖默认版本；路径必须拼在 query 之前。
                let (host, query) = base.split_once('?').unwrap_or((base, ""));
                let path = format!("{host}/openai/deployments/{model}/chat/completions");
                if query.contains("api-version=") {
                    format!("{path}?{query}")
                } else if query.is_empty() {
                    format!("{path}?api-version={AZURE_API_VERSION}")
                } else {
                    format!("{path}?api-version={AZURE_API_VERSION}&{query}")
                }
            }
            Self::AnthropicMessages => join_versioned(base, "v1/messages"),
            Self::GeminiGenerateContent => format!(
                "{}/v1beta/models/{}:{}",
                base,
                model,
                if stream {
                    "streamGenerateContent?alt=sse"
                } else {
                    "generateContent"
                }
            ),
        }
    }

    pub fn headers(&self, api_key: &str) -> Vec<(&'static str, String)> {
        match self {
            Self::OpenAiChat | Self::DeepSeekChat | Self::DashScopeChat | Self::OpenAiResponses => {
                vec![("Authorization", format!("Bearer {api_key}"))]
            }
            // Azure 用 api-key 头，不是 Bearer。
            Self::AzureOpenAi => vec![("api-key", api_key.to_owned())],
            // Bedrock 默认走 Bearer（AWS_BEARER_TOKEN_BEDROCK）；SigV4 由
            // request_headers 在有 AK/SK 时覆盖。
            Self::BedrockConverse | Self::VertexGenerateContent => {
                vec![("Authorization", format!("Bearer {api_key}"))]
            }
            Self::AnthropicMessages => vec![
                ("x-api-key", api_key.to_owned()),
                ("anthropic-version", ANTHROPIC_VERSION.to_owned()),
            ],
            Self::GeminiGenerateContent => vec![("x-goog-api-key", api_key.to_owned())],
        }
    }

    /// 实际发请求用的头：默认等于 `headers()`；Bedrock 在配置了 AK/SK 时改走 SigV4。
    ///
    /// 签名需要 `host` / `x-amz-date` / `x-amz-content-sha256` 与 body 哈希，
    /// 所以必须拿到最终 URL 和序列化后的 body。
    pub fn request_headers(
        &self,
        config: &OpenAiConfig,
        method: &str,
        url: &str,
        body: &[u8],
    ) -> Result<Vec<(String, String)>, AgentError> {
        let default = self
            .headers(&config.api_key)
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect::<Vec<_>>();
        if *self != Self::BedrockConverse {
            return Ok(default);
        }
        let Some(credentials) = &config.aws_credentials else {
            return Ok(default);
        };
        let (timestamp, _date) = crate::signing::aws_timestamps(std::time::SystemTime::now());
        crate::signing::sigv4_authorization(&crate::signing::SigV4Request {
            access_key: &credentials.access_key,
            secret_key: &credentials.secret_key,
            session_token: credentials.session_token.as_deref(),
            region: &bedrock_region(&config.base_url),
            service: "bedrock",
            method,
            timestamp: &timestamp,
            url,
            body,
        })
    }

    /// 构造请求体；`stream` 只影响 OpenAI 与 Gemini 的字段（Anthropic 用端点区分）。
    pub fn build_body(&self, config: &OpenAiConfig, request: &ProviderRequest) -> Value {
        self.build_body_with_delivery(config, request).0
    }

    /// 构造请求体并生成实际上下文交付回执。
    ///
    /// 回执从协议适配后的最终 body 反查上下文段，不信任上下文计划：
    /// 计划里有但 body 里被协议转换丢掉时，`delivery.delivered = False`。
    pub fn build_body_with_delivery(
        &self,
        config: &OpenAiConfig,
        request: &ProviderRequest,
    ) -> (Value, Option<crate::ContextDelivery>) {
        let base = openai::build_request_body(config, request);
        let body = match self {
            Self::OpenAiChat | Self::DeepSeekChat | Self::DashScopeChat | Self::AzureOpenAi => base,
            Self::OpenAiResponses => responses_body(&base, config, request),
            Self::BedrockConverse => bedrock_body(&base, config, request),
            Self::AnthropicMessages => anthropic_body(&base, config, request),
            Self::VertexGenerateContent | Self::GeminiGenerateContent => {
                gemini_body(&base, config, request)
            }
        };
        let delivery = openai::context_delivery(
            request.context.as_ref(),
            request.context_digest.as_deref(),
            &body,
        );
        (body, delivery)
    }

    pub fn parse_body(
        &self,
        body: &str,
        tools: &[ToolSpec],
    ) -> Result<ProviderResponse, AgentError> {
        match self {
            Self::OpenAiChat | Self::DeepSeekChat | Self::DashScopeChat | Self::AzureOpenAi => {
                openai::parse_response(body, tools)
            }
            Self::OpenAiResponses => responses_parse(body, tools),
            Self::BedrockConverse => bedrock_parse(body, tools),
            Self::AnthropicMessages => anthropic_parse(body, tools),
            Self::VertexGenerateContent | Self::GeminiGenerateContent => gemini_parse(body, tools),
        }
    }

    /// provider 在响应体里自报的实际服务模型。各协议字段名不同，读不到就返回 `None`。
    ///
    /// `None` 不等于「没换模型」，只等于「这一路没有可核验的自报值」：兼容网关可以省略
    /// `model`，宿主不能凭猜判红，但也不能因此把请求名当成结论——判定方要区分
    /// 「核验通过」与「无从核验」，见 [`Protocol::model_identity_issue`] 的返回值。
    pub fn observed_model(&self, body: &str) -> Option<String> {
        let value: Value = serde_json::from_str(body).ok()?;
        let key = match self {
            // Gemini / Vertex 回的是 `modelVersion`（带快照日期的实际版本）。
            Self::GeminiGenerateContent | Self::VertexGenerateContent => "modelVersion",
            // Bedrock Converse 的响应体不带模型名：模型写在请求 URL 的
            // `/model/{modelId}/converse` 里，这一路没有可供对照的自报值。
            Self::BedrockConverse => return None,
            _ => "model",
        };
        let observed = value
            .get(key)
            .and_then(Value::as_str)
            // Gemini 的兼容层有时只回 `model`；`modelVersion` 读不到再退一步。
            .or_else(|| {
                (key != "model")
                    .then(|| value.get("model").and_then(Value::as_str))
                    .flatten()
            })
            .map(str::trim)
            .filter(|model| !model.is_empty())?;
        Some(observed.to_owned())
    }

    /// 请求名与自报名不一致时的判定，返回 `Some(原因)` 即不许放行。
    ///
    /// 三条放行边界都有代价，逐条写清：
    /// - 完全相等：常态。
    /// - `observed` 比 `requested` 多一段「数字开头」的版本后缀（`glm-4-plus` →
    ///   `glm-4-plus-0207`）：厂商按快照名回，属于同一模型。后缀必须以数字开头，
    ///   否则 `gpt-4o` → `gpt-4o-mini` 这种降级冒充会被当成同族放行。
    /// - Azure：路径里已经写死 deployment，响应回的是部署背后的版本名，
    ///   两者按设计不相等（见 docs/PROTOCOLS.md），不做判定。
    /// - `observed` 缺失：无从核验，放行但不算证明——不报错也不假装通过。
    pub fn model_identity_issue(&self, requested: &str, observed: Option<&str>) -> Option<String> {
        let observed = observed?.trim();
        let requested = requested.trim();
        if observed.is_empty() || requested.is_empty() || observed == requested {
            return None;
        }
        if *self == Self::AzureOpenAi {
            return None;
        }
        if is_version_suffix(requested, observed) {
            return None;
        }
        Some(format!(
            "provider 自报 {observed}，请求的是 {requested}：可能已被换成别的模型"
        ))
    }

    /// 核验并在不一致时 fail closed。放在传输层而不是解析层：解析函数拿不到请求名。
    pub fn verify_model_identity(
        &self,
        requested: &str,
        observed: Option<&str>,
    ) -> Result<(), AgentError> {
        match self.model_identity_issue(requested, observed) {
            Some(issue) => Err(AgentError::Provider(format!("模型身份不一致：{issue}"))),
            None => Ok(()),
        }
    }

    /// 模型名只认请求 URL 的协议：请求体里写了也不作数。
    ///
    /// Bedrock / Gemini / Vertex 的模型名是路径的一段（`/model/{id}/converse`、
    /// `/models/{id}:generateContent`），Azure 认的是部署名占的同一段；这四家
    /// 的转换函数会把 body 的 `model` 丢掉。调用方若在此换名字，请求仍打到配置
    /// 那个模型上，返回体形状完全正常——只能在这里拦，事后无从分辨。
    pub fn model_selected_by_url(&self) -> bool {
        matches!(
            self,
            Self::BedrockConverse
                | Self::GeminiGenerateContent
                | Self::VertexGenerateContent
                | Self::AzureOpenAi
        )
    }

    /// 流式解码器；各协议的 SSE 事件形状不同，统一产出 `ProviderStreamEvent`。
    pub fn stream_decoder(&self) -> Box<dyn ProtocolStream> {
        match self {
            Self::OpenAiChat | Self::DeepSeekChat | Self::DashScopeChat | Self::AzureOpenAi => {
                Box::new(OpenAiProtocolStream::default())
            }
            Self::OpenAiResponses => Box::new(ResponsesProtocolStream::default()),
            // Bedrock 的流式由 `complete_stream` 直接读 `/converse-stream` 二进制帧，
            // 不走 SSE；这里保持 fail-closed，避免调用方误把 SSE 解码器用在 Bedrock 上。
            Self::BedrockConverse => Box::new(UnsupportedProtocolStream),
            Self::AnthropicMessages => Box::new(AnthropicProtocolStream::default()),
            Self::VertexGenerateContent | Self::GeminiGenerateContent => {
                Box::new(GeminiProtocolStream::default())
            }
        }
    }
}

/// `{base}/{suffix}`；`base` 已带 `/v1` 时不再重复。
fn join_versioned(base: &str, suffix: &str) -> String {
    if let Some(rest) = base.strip_suffix("/v1")
        && let Some(tail) = suffix.strip_prefix("v1/")
    {
        return format!("{rest}/v1/{tail}");
    }
    join(base, suffix)
}

fn join(base: &str, suffix: &str) -> String {
    format!("{}/{}", base.trim_end_matches('/'), suffix)
}

/// `observed` 是否是 `requested` 追加一段版本后缀：`-` 之后必须整段都是数字、点或横线。
/// 数字开头是硬条件——`mini`/`turbo`/`latest` 这类词尾是**另一个模型**，不是版本。
fn is_version_suffix(requested: &str, observed: &str) -> bool {
    let Some(tail) = observed.strip_prefix(requested) else {
        return false;
    };
    let Some(suffix) = tail.strip_prefix('-') else {
        return false;
    };
    let mut chars = suffix.chars();
    match chars.next() {
        Some(first) if first.is_ascii_digit() => {}
        _ => return false,
    }
    suffix
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '.' | '-'))
}

/// 流式解码器：把协议原生事件转成内核事件，最后组装成 `ProviderResponse`。
pub trait ProtocolStream {
    fn push(&mut self, event: &SseEvent) -> Result<Vec<ProviderStreamEvent>, AgentError>;

    fn finish(self: Box<Self>, tools: &[ToolSpec]) -> Result<ProviderResponse, AgentError>;

    /// 流里 provider 自报的模型名。SSE 分片不带这个名字时返回 `None`：
    /// 那是「无从核验」，不是「核验通过」，调用方要分开处理。
    fn observed_model(&self) -> Option<String> {
        None
    }
}

/// 该协议不支持本轮的 SSE 流式路径：任何事件都直接失败，避免静默降级。
pub struct UnsupportedProtocolStream;

impl ProtocolStream for UnsupportedProtocolStream {
    fn push(&mut self, _event: &SseEvent) -> Result<Vec<ProviderStreamEvent>, AgentError> {
        Err(AgentError::Provider(
            "bedrock-converse does not speak SSE; complete_stream reads /converse-stream".into(),
        ))
    }

    fn finish(self: Box<Self>, _tools: &[ToolSpec]) -> Result<ProviderResponse, AgentError> {
        Err(AgentError::Provider(
            "bedrock-converse does not speak SSE; complete_stream reads /converse-stream".into(),
        ))
    }
}

/// 从 Bedrock 的 base_url 取 region：`https://bedrock-runtime.{region}.amazonaws.com`。
fn bedrock_region(base_url: &str) -> String {
    let host = base_url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(base_url)
        .split('/')
        .next()
        .unwrap_or_default();
    let parts = host.split('.').collect::<Vec<_>>();
    parts
        .iter()
        .position(|part| *part == "bedrock-runtime")
        .and_then(|index| parts.get(index + 1))
        .map(|region| (*region).to_owned())
        .unwrap_or_else(|| "us-east-1".to_owned())
}

// ---------------------------------------------------------------- OpenAI Chat

/// 复用 `provider_stream::OpenAiStreamAssembler`，保持既有行为不变。
#[derive(Default)]
pub struct OpenAiProtocolStream {
    assembler: crate::provider_stream::OpenAiStreamAssembler,
}

impl ProtocolStream for OpenAiProtocolStream {
    fn push(&mut self, event: &SseEvent) -> Result<Vec<ProviderStreamEvent>, AgentError> {
        self.assembler.push_sse(event)
    }

    fn finish(self: Box<Self>, tools: &[ToolSpec]) -> Result<ProviderResponse, AgentError> {
        self.assembler.finish(tools)
    }

    fn observed_model(&self) -> Option<String> {
        self.assembler.observed_model().map(str::to_owned)
    }
}

// ---------------------------------------------------------------- Bedrock Converse

/// Bedrock 的工具定义：`{toolSpec: {name, description, inputSchema: {json: ...}}}`。
fn bedrock_tools(tools: &[ToolSpec]) -> Vec<Value> {
    openai::tool_schemas(tools)
        .into_iter()
        .filter_map(|schema| {
            let function = schema.get("function")?;
            Some(json!({
                "toolSpec": {
                    "name": function.get("name")?.clone(),
                    "description": function.get("description").cloned().unwrap_or(json!("")),
                    "inputSchema": {
                        "json": function
                            .get("parameters")
                            .cloned()
                            .unwrap_or(json!({"type": "object"}))
                    }
                }
            }))
        })
        .collect()
}

fn bedrock_body(base: &Value, config: &OpenAiConfig, request: &ProviderRequest) -> Value {
    let (system, user) = system_and_user(base);
    let mut body = json!({
        "messages": [{"role": "user", "content": [{"text": user}]}],
        "system": [{"text": system}],
        "toolConfig": {
            "tools": bedrock_tools(&request.tools),
            "toolChoice": {"auto": {}}
        },
    });
    if let Some(max_output_tokens) = config.max_output_tokens {
        body["inferenceConfig"] = json!({"maxTokens": max_output_tokens});
    }
    body
}

pub(crate) fn bedrock_usage(usage: Option<&Value>) -> HostUsage {
    let Some(usage) = usage else {
        return host_usage_unknown();
    };
    let prompt = usage.get("inputTokens").and_then(Value::as_u64);
    let completion = usage.get("outputTokens").and_then(Value::as_u64);
    let estimated = prompt.is_none() || completion.is_none();
    let prompt_tokens = prompt.unwrap_or(0);
    HostUsage {
        prompt_tokens,
        completion_tokens: completion.unwrap_or(0),
        // Converse 的 usage 不暴露缓存命中数：整段按 fresh 计，不编造命中。
        cache_hit_tokens: 0,
        cache_miss_tokens: prompt_tokens,
        estimated,
    }
}

fn bedrock_parse(body: &str, tools: &[ToolSpec]) -> Result<ProviderResponse, AgentError> {
    let value: Value = serde_json::from_str(body)
        .map_err(|error| AgentError::Provider(format!("bad json: {error}")))?;
    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        let message = value
            .pointer("/error/message")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| error.to_string());
        return Err(AgentError::Provider(format!("provider error: {message}")));
    }
    let message = value
        .pointer("/output/message")
        .ok_or_else(|| AgentError::Provider("missing output.message".into()))?;
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut calls = Vec::new();
    for block in message
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(part) = block.get("text").and_then(Value::as_str) {
            text.push_str(part);
        }
        if let Some(reasoning_content) = block.get("reasoningContent")
            && let Some(part) = reasoning_content
                .pointer("/reasoningText/text")
                .or_else(|| reasoning_content.pointer("/reasoningText"))
                .and_then(Value::as_str)
        {
            reasoning.push_str(part);
        }
        if let Some(tool_use) = block.get("toolUse") {
            // 缺省 id 留空，交给 parse_message 统一分配：自己编的 `call-N` 会和模型显式 id 撞名。
            let id = tool_use
                .get("toolUseId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let name = tool_use
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let input = tool_use.get("input").cloned().unwrap_or(json!({}));
            calls.push(json!({
                "id": id,
                "type": "function",
                "function": {"name": name, "arguments": input}
            }));
        }
    }
    let normalized = json!({"content": text, "tool_calls": calls});
    let (tool_calls, completion) = openai::parse_message(&normalized, tools)?;
    Ok(ProviderResponse {
        tool_calls,
        completion,
        usage: bedrock_usage(value.get("usage")),
        prefix: None,
        context: None,
        text: openai::non_empty(Some(text.as_str())),
        reasoning: openai::non_empty(Some(reasoning.as_str())),
    })
}

// ---------------------------------------------------------------- OpenAI Responses

/// Responses 的 `tools` 是摊平的：`{type, name, description, parameters}`，
/// 没有 Chat 里的 `function` 包一层。
fn responses_tools(tools: &[ToolSpec]) -> Vec<Value> {
    openai::tool_schemas(tools)
        .into_iter()
        .filter_map(|schema| {
            let function = schema.get("function")?;
            let mut tool = json!({
                "type": "function",
                "name": function.get("name")?.clone(),
                "description": function.get("description").cloned().unwrap_or(json!("")),
                "parameters": function
                    .get("parameters")
                    .cloned()
                    .unwrap_or(json!({"type": "object"})),
            });
            if let Some(strict) = function.get("strict") {
                tool["strict"] = strict.clone();
            }
            Some(tool)
        })
        .collect()
}

fn responses_body(base: &Value, config: &OpenAiConfig, request: &ProviderRequest) -> Value {
    let (system, user) = system_and_user(base);
    let mut body = json!({
        "model": config.model,
        "instructions": system,
        "input": [{"role": "user", "content": [{"type": "input_text", "text": user}]}],
        "tools": responses_tools(&request.tools),
        "tool_choice": "auto",
    });
    if let Some(max_output_tokens) = config.max_output_tokens {
        body["max_output_tokens"] = json!(max_output_tokens);
    }
    body
}

fn responses_usage(usage: Option<&Value>) -> HostUsage {
    let Some(usage) = usage else {
        return HostUsage {
            estimated: true,
            ..HostUsage::default()
        };
    };
    let prompt = usage.get("input_tokens").and_then(Value::as_u64);
    let completion = usage.get("output_tokens").and_then(Value::as_u64);
    let estimated = prompt.is_none() || completion.is_none();
    let prompt_tokens = prompt.unwrap_or(0);
    let completion_tokens = completion.unwrap_or(0);
    let cached = usage
        .get("input_tokens_details")
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    HostUsage {
        prompt_tokens,
        completion_tokens,
        cache_hit_tokens: cached,
        cache_miss_tokens: prompt_tokens.saturating_sub(cached),
        estimated,
    }
}

/// 把 `output[]` items 归一成 Chat 的 `message` 形状，复用 `parse_message`。
fn responses_parse(body: &str, tools: &[ToolSpec]) -> Result<ProviderResponse, AgentError> {
    let value: Value = serde_json::from_str(body)
        .map_err(|error| AgentError::Provider(format!("bad json: {error}")))?;
    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        return Err(AgentError::Provider(format!("provider error: {error}")));
    }
    if value.get("status").and_then(Value::as_str) == Some("failed") {
        let message = value
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("response failed");
        return Err(AgentError::Provider(format!("provider error: {message}")));
    }
    let output = value
        .get("output")
        .and_then(Value::as_array)
        .ok_or_else(|| AgentError::Provider("missing output[]".into()))?;
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut calls = Vec::new();
    for item in output {
        match item.get("type").and_then(Value::as_str) {
            Some("message") => {
                for content in item
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let kind = content
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if (kind == "output_text" || kind == "text")
                        && let Some(part) = content.get("text").and_then(Value::as_str)
                    {
                        text.push_str(part);
                    }
                }
            }
            Some("function_call") => {
                // 缺省 id 留空，交给 parse_message 统一分配：自己编的 `call-N` 会和模型显式 id 撞名。
                let id = item
                    .get("call_id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let arguments = match item.get("arguments") {
                    Some(Value::String(raw)) => raw.clone(),
                    Some(other) if !other.is_null() => other.to_string(),
                    _ => "{}".to_owned(),
                };
                calls.push(json!({
                    "id": id,
                    "type": "function",
                    "function": {"name": name, "arguments": arguments}
                }));
            }
            Some("reasoning") => {
                for part in item
                    .get("summary")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if let Some(part) = part.get("text").and_then(Value::as_str) {
                        reasoning.push_str(part);
                    }
                }
            }
            _ => {}
        }
    }
    let message = json!({"content": text, "tool_calls": calls});
    let (tool_calls, completion) = openai::parse_message(&message, tools)?;
    Ok(ProviderResponse {
        tool_calls,
        completion,
        usage: responses_usage(value.get("usage")),
        prefix: openai::parse_prefix(&value),
        context: None,
        text: openai::non_empty(Some(text.as_str())),
        reasoning: openai::non_empty(Some(reasoning.as_str())),
    })
}

#[derive(Debug, Clone, Default)]
struct ResponsesCall {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Debug, Default)]
pub struct ResponsesProtocolStream {
    text: String,
    reasoning: String,
    calls: BTreeMap<usize, ResponsesCall>,
    /// `item_id` → 调用序号：arguments 增量只带 `item_id`，不带序号。
    item_index: BTreeMap<String, usize>,
    usage: Option<HostUsage>,
    saw_completed: bool,
    model: Option<String>,
}

impl ProtocolStream for ResponsesProtocolStream {
    fn push(&mut self, event: &SseEvent) -> Result<Vec<ProviderStreamEvent>, AgentError> {
        let mut out = Vec::new();
        if event.data.trim().is_empty() {
            return Ok(out);
        }
        let value: Value = serde_json::from_str(&event.data)
            .map_err(|error| AgentError::Provider(format!("bad responses sse json: {error}")))?;
        let kind = event
            .event
            .as_deref()
            .or_else(|| value.get("type").and_then(Value::as_str))
            .unwrap_or_default();
        // Responses 的模型名挂在 `response` 对象上（created/completed 都带），只认第一个。
        if self.model.is_none() {
            self.model = value
                .pointer("/response/model")
                .or_else(|| value.get("model"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|model| !model.is_empty())
                .map(str::to_owned);
        }
        match kind {
            "response.output_text.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    openai::accumulate_bounded(&mut self.text, delta, "文本")?;
                    out.push(ProviderStreamEvent::TextDelta(delta.to_owned()));
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    openai::accumulate_bounded(&mut self.reasoning, delta, "推理")?;
                    out.push(ProviderStreamEvent::ReasoningDelta(delta.to_owned()));
                }
            }
            "response.output_item.added" => {
                let item = &value["item"];
                if item.get("type").and_then(Value::as_str) == Some("function_call") {
                    let item_id = item.get("id").and_then(Value::as_str).unwrap_or_default();
                    // 重复的 added 会把同一次调用登记两遍：按 item_id 幂等，重复直接忽略。
                    if !item_id.is_empty() && self.item_index.contains_key(item_id) {
                        return Ok(out);
                    }
                    let index = self.calls.len();
                    let call = ResponsesCall {
                        id: item
                            .get("call_id")
                            .or_else(|| item.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        name: item
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        arguments: item
                            .get("arguments")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                    };
                    if !item_id.is_empty() {
                        self.item_index.insert(item_id.to_owned(), index);
                    }
                    out.push(ProviderStreamEvent::ToolCallDelta {
                        index,
                        id: Some(call.id.clone()),
                        name: Some(call.name.clone()),
                        arguments: call.arguments.clone(),
                    });
                    self.calls.insert(index, call);
                }
            }
            "response.function_call_arguments.delta" => {
                let item_id = value
                    .get("item_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let delta = value
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if let Some(index) = self.item_index.get(item_id).copied() {
                    if let Some(call) = self.calls.get_mut(&index) {
                        openai::accumulate_bounded(&mut call.arguments, delta, "工具参数")?;
                    }
                    if !delta.is_empty() {
                        out.push(ProviderStreamEvent::ToolCallDelta {
                            index,
                            id: None,
                            name: None,
                            arguments: delta.to_owned(),
                        });
                    }
                }
            }
            "response.function_call_arguments.done" => {
                let item_id = value
                    .get("item_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if let Some(index) = self.item_index.get(item_id).copied()
                    && let Some(call) = self.calls.get_mut(&index)
                    && let Some(arguments) = value.get("arguments").and_then(Value::as_str)
                {
                    // 整段覆盖同样要过闸：done 里的 arguments 可能比增量累计的更长。
                    call.arguments.clear();
                    openai::accumulate_bounded(&mut call.arguments, arguments, "工具参数")?;
                }
            }
            // incomplete 也是 provider 明确给出的终止：截断的调用参数由下面的 JSON 解析拦。
            "response.completed" | "response.incomplete" => {
                self.saw_completed = true;
                if let Some(usage) = value.pointer("/response/usage").filter(|u| !u.is_null()) {
                    let usage = responses_usage(Some(usage));
                    self.usage = Some(usage);
                    out.push(ProviderStreamEvent::Usage(usage));
                }
                let reason = value
                    .pointer("/response/status")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                out.push(ProviderStreamEvent::Finish { reason });
            }
            "response.failed" | "error" => {
                let message = value
                    .pointer("/response/error/message")
                    .or_else(|| value.pointer("/error/message"))
                    .or_else(|| value.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("responses stream failed");
                return Err(AgentError::Provider(format!(
                    "responses stream error: {message}"
                )));
            }
            _ => {}
        }
        Ok(out)
    }

    fn observed_model(&self) -> Option<String> {
        self.model.clone()
    }

    fn finish(self: Box<Self>, tools: &[ToolSpec]) -> Result<ProviderResponse, AgentError> {
        // 缺终止事件即 fail closed：被截断的流会把残缺调用照常执行。
        if !self.saw_completed {
            return Err(AgentError::Provider("responses 流缺少终止事件".into()));
        }
        let mut calls = Vec::new();
        for (index, call) in self.calls {
            if call.name.is_empty() {
                return Err(AgentError::Provider(format!(
                    "responses stream call {index} missing name"
                )));
            }
            let arguments = if call.arguments.trim().is_empty() {
                Value::Null
            } else {
                serde_json::from_str(&call.arguments).map_err(|error| {
                    AgentError::Provider(format!("bad streamed tool arguments: {error}"))
                })?
            };
            calls.push(json!({
                // 缺省 id 留空，交给 parse_message 统一分配：自己编的 `call-N` 会和模型显式 id 撞名。
                "id": call.id,
                "type": "function",
                "function": {"name": call.name, "arguments": arguments}
            }));
        }
        let message = json!({"tool_calls": calls});
        let (tool_calls, completion) = openai::parse_message(&message, tools)?;
        Ok(ProviderResponse {
            tool_calls,
            completion,
            usage: self.usage.unwrap_or_else(host_usage_unknown),
            prefix: None,
            context: None,
            text: openai::non_empty(Some(self.text.as_str())),
            reasoning: openai::non_empty(Some(self.reasoning.as_str())),
        })
    }
}

// ---------------------------------------------------------------- Anthropic

#[derive(Debug, Clone, Default)]
struct ToolBlock {
    id: String,
    name: String,
    json: String,
}

#[derive(Debug, Default)]
pub struct AnthropicProtocolStream {
    text: String,
    reasoning: String,
    blocks: BTreeMap<usize, ToolBlock>,
    usage: Option<HostUsage>,
    stop_reason: Option<String>,
    saw_stop: bool,
    model: Option<String>,
}

impl ProtocolStream for AnthropicProtocolStream {
    fn push(&mut self, event: &SseEvent) -> Result<Vec<ProviderStreamEvent>, AgentError> {
        let mut out = Vec::new();
        if event.data.trim().is_empty() {
            return Ok(out);
        }
        let value: Value = serde_json::from_str(&event.data)
            .map_err(|error| AgentError::Provider(format!("bad anthropic sse json: {error}")))?;
        let kind = event
            .event
            .as_deref()
            .or_else(|| value.get("type").and_then(Value::as_str))
            .unwrap_or_default();
        match kind {
            "message_start" => {
                // `message_start` 是流里唯一带模型名的地方，只取第一个非空值。
                if self.model.is_none() {
                    self.model = value
                        .pointer("/message/model")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|model| !model.is_empty())
                        .map(str::to_owned);
                }
                if let Some(usage) = value.pointer("/message/usage") {
                    let usage = anthropic_usage(Some(usage));
                    self.usage = Some(usage);
                    out.push(ProviderStreamEvent::Usage(usage));
                }
            }
            "content_block_start" => {
                let index = block_index(&value);
                let block = &value["content_block"];
                if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                    let tool = ToolBlock {
                        // 缺省 id 留空，交给 parse_message 统一分配：自己编的常量 id 会撞名。
                        id: block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        name: block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        json: String::new(),
                    };
                    out.push(ProviderStreamEvent::ToolCallDelta {
                        index,
                        id: (!tool.id.is_empty()).then(|| tool.id.clone()),
                        name: Some(tool.name.clone()),
                        arguments: String::new(),
                    });
                    self.blocks.insert(index, tool);
                }
            }
            "content_block_delta" => {
                let index = block_index(&value);
                let delta = &value["delta"];
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        let text = delta
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        if !text.is_empty() {
                            openai::accumulate_bounded(&mut self.text, &text, "文本")?;
                            out.push(ProviderStreamEvent::TextDelta(text));
                        }
                    }
                    Some("thinking_delta") => {
                        let text = delta
                            .get("thinking")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        if !text.is_empty() {
                            openai::accumulate_bounded(&mut self.reasoning, &text, "推理")?;
                            out.push(ProviderStreamEvent::ReasoningDelta(text));
                        }
                    }
                    Some("input_json_delta") => {
                        let partial = delta
                            .get("partial_json")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        if let Some(block) = self.blocks.get_mut(&index) {
                            openai::accumulate_bounded(&mut block.json, &partial, "工具参数")?;
                        }
                        if !partial.is_empty() {
                            out.push(ProviderStreamEvent::ToolCallDelta {
                                index,
                                id: None,
                                name: None,
                                arguments: partial,
                            });
                        }
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(reason) = value.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.stop_reason = Some(reason.to_owned());
                    out.push(ProviderStreamEvent::Finish {
                        reason: Some(reason.to_owned()),
                    });
                }
                if let Some(output) = value
                    .pointer("/usage/output_tokens")
                    .and_then(Value::as_u64)
                    && let Some(usage) = self.usage.as_mut()
                {
                    usage.completion_tokens = output;
                    out.push(ProviderStreamEvent::Usage(*usage));
                }
            }
            "message_stop" => {
                self.saw_stop = true;
                out.push(ProviderStreamEvent::Done);
            }
            "error" => {
                return Err(AgentError::Provider(format!(
                    "anthropic stream error: {}",
                    value.get("error").cloned().unwrap_or(Value::Null)
                )));
            }
            _ => {}
        }
        Ok(out)
    }

    fn observed_model(&self) -> Option<String> {
        self.model.clone()
    }

    fn finish(self: Box<Self>, tools: &[ToolSpec]) -> Result<ProviderResponse, AgentError> {
        // 缺终止事件即 fail closed：被截断的流会把残缺调用照常执行。
        if !self.saw_stop && self.stop_reason.is_none() {
            return Err(AgentError::Provider("anthropic 流缺少终止事件".into()));
        }
        let mut calls = Vec::new();
        for (_, block) in self.blocks {
            calls.push(json!({
                "id": block.id,
                "type": "function",
                "function": {
                    "name": block.name,
                    "arguments": if block.json.trim().is_empty() { "{}".to_owned() } else { block.json },
                }
            }));
        }
        let (tool_calls, completion) =
            openai::parse_message(&json!({ "tool_calls": calls }), tools)?;
        let text = openai::non_empty(Some(self.text.as_str()));
        let reasoning = openai::non_empty(Some(self.reasoning.as_str()));
        Ok(ProviderResponse {
            tool_calls,
            completion,
            usage: self.usage.unwrap_or_else(host_usage_unknown),
            prefix: None,
            context: None,
            text,
            reasoning,
        })
    }
}

fn block_index(value: &Value) -> usize {
    value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize
}

// ---------------------------------------------------------------- Gemini

#[derive(Debug, Default)]
pub struct GeminiProtocolStream {
    text: String,
    reasoning: String,
    calls: Vec<(String, String, String)>, // (id, name, arguments json)
    usage: Option<HostUsage>,
    saw_finish: bool,
}

impl ProtocolStream for GeminiProtocolStream {
    fn push(&mut self, event: &SseEvent) -> Result<Vec<ProviderStreamEvent>, AgentError> {
        let mut out = Vec::new();
        if event.data.trim().is_empty() || event.data.trim() == "[DONE]" {
            if event.data.trim() == "[DONE]" {
                self.saw_finish = true;
                out.push(ProviderStreamEvent::Done);
            }
            return Ok(out);
        }
        let value: Value = serde_json::from_str(&event.data)
            .map_err(|error| AgentError::Provider(format!("bad gemini sse json: {error}")))?;
        if let Some(error) = value.get("error") {
            return Err(AgentError::Provider(format!(
                "gemini stream error: {error}"
            )));
        }
        if let Some(usage) = value.get("usageMetadata") {
            let usage = gemini_usage(Some(usage));
            self.usage = Some(usage);
            out.push(ProviderStreamEvent::Usage(usage));
        }
        let parts = value
            .pointer("/candidates/0/content/parts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for part in parts {
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                if !text.is_empty() {
                    if part
                        .get("thought")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        openai::accumulate_bounded(&mut self.reasoning, text, "推理")?;
                        out.push(ProviderStreamEvent::ReasoningDelta(text.to_owned()));
                    } else {
                        openai::accumulate_bounded(&mut self.text, text, "文本")?;
                        out.push(ProviderStreamEvent::TextDelta(text.to_owned()));
                    }
                }
                continue;
            }
            if let Some(call) = part.get("functionCall") {
                let name = call
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let arguments = call.get("args").cloned().unwrap_or(json!({})).to_string();
                // Gemini 不给 call id：留空交给 parse_message 统一分配，避免与模型显式 id 撞名。
                out.push(ProviderStreamEvent::ToolCallDelta {
                    index: self.calls.len(),
                    id: None,
                    name: Some(name.clone()),
                    arguments: arguments.clone(),
                });
                self.calls.push((String::new(), name, arguments));
            }
        }
        if let Some(reason) = value
            .pointer("/candidates/0/finishReason")
            .and_then(Value::as_str)
        {
            // 安全拦截等非正常终止原因不算完成：按 provider 错误返回，不能当提议执行。
            if !matches!(reason, "STOP" | "MAX_TOKENS") {
                return Err(AgentError::Provider(format!(
                    "gemini 响应被拦截：finishReason={reason}"
                )));
            }
            self.saw_finish = true;
            out.push(ProviderStreamEvent::Finish {
                reason: Some(reason.to_owned()),
            });
        }
        Ok(out)
    }

    fn finish(self: Box<Self>, tools: &[ToolSpec]) -> Result<ProviderResponse, AgentError> {
        // 缺终止事件即 fail closed：被截断的流会把残缺调用照常执行。
        if !self.saw_finish {
            return Err(AgentError::Provider("gemini 流缺少终止事件".into()));
        }
        let calls = self
            .calls
            .into_iter()
            .map(|(id, name, arguments)| {
                json!({
                    "id": id,
                    "type": "function",
                    "function": {"name": name, "arguments": arguments}
                })
            })
            .collect::<Vec<_>>();
        let (tool_calls, completion) =
            openai::parse_message(&json!({ "tool_calls": calls }), tools)?;
        let text = openai::non_empty(Some(self.text.as_str()));
        let reasoning = openai::non_empty(Some(self.reasoning.as_str()));
        Ok(ProviderResponse {
            tool_calls,
            completion,
            usage: self.usage.unwrap_or_else(host_usage_unknown),
            prefix: None,
            context: None,
            text,
            reasoning,
        })
    }
}

// ---------------------------------------------------------------- 请求体

fn system_and_user(base: &Value) -> (String, String) {
    let system = base
        .pointer("/messages/0/content")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let user = base
        .pointer("/messages/1/content")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    (system, user)
}

fn anthropic_body(base: &Value, config: &OpenAiConfig, request: &ProviderRequest) -> Value {
    let (system, user) = system_and_user(base);
    json!({
        "model": config.model,
        "max_tokens": config.max_output_tokens.unwrap_or(DEFAULT_ANTHROPIC_MAX_TOKENS),
        "system": system,
        "messages": [{"role": "user", "content": [{"type": "text", "text": user}]}],
        "tools": anthropic_tools(&request.tools),
        "tool_choice": {"type": "auto"},
    })
}

fn gemini_body(base: &Value, config: &OpenAiConfig, request: &ProviderRequest) -> Value {
    let (system, user) = system_and_user(base);
    let mut body = json!({
        "systemInstruction": {"parts": [{"text": system}]},
        "contents": [{"role": "user", "parts": [{"text": user}]}],
        "tools": [{"functionDeclarations": gemini_tools(&request.tools)}],
        "toolConfig": {"functionCallingConfig": {"mode": "AUTO"}},
    });
    if let Some(max_output_tokens) = config.max_output_tokens {
        body["generationConfig"] = json!({"maxOutputTokens": max_output_tokens});
    }
    body
}

/// 把 OpenAI Chat 格式的请求体转成该协议的原生结构。
///
/// `complete_chat` 这类入口只拿到成品 body（没有 `ProviderRequest`），
/// 不转换就会把 OpenAI 结构直接发给 Anthropic/Gemini，必然 400。
pub fn convert_chat_body(protocol: Protocol, body: &Value) -> Value {
    match protocol {
        Protocol::OpenAiChat
        | Protocol::DeepSeekChat
        | Protocol::DashScopeChat
        | Protocol::AzureOpenAi => body.clone(),
        Protocol::OpenAiResponses => chat_body_to_responses(body),
        Protocol::BedrockConverse => chat_body_to_bedrock(body),
        Protocol::AnthropicMessages => chat_body_to_anthropic(body),
        Protocol::VertexGenerateContent | Protocol::GeminiGenerateContent => {
            chat_body_to_gemini(body)
        }
    }
}

fn chat_body_to_bedrock(body: &Value) -> Value {
    let mut system = String::new();
    let mut messages = Vec::new();
    if let Some(items) = body.get("messages").and_then(Value::as_array) {
        for item in items {
            let role = item.get("role").and_then(Value::as_str).unwrap_or("user");
            let content = item.get("content").and_then(Value::as_str).unwrap_or("");
            match role {
                "system" => {
                    if !system.is_empty() {
                        system.push_str("\n\n");
                    }
                    system.push_str(content);
                }
                "assistant" => messages.push(json!({
                    "role": "assistant",
                    "content": [{"text": content}]
                })),
                _ => messages.push(json!({
                    "role": "user",
                    "content": [{"text": content}]
                })),
            }
        }
    }
    let mut out = json!({"messages": messages});
    if !system.is_empty() {
        out["system"] = json!([{"text": system}]);
    }
    if let Some(max_tokens) = body.get("max_tokens") {
        out["inferenceConfig"] = json!({"maxTokens": max_tokens.clone()});
    }
    if let Some(temperature) = body.get("temperature") {
        out["inferenceConfig"]["temperature"] = temperature.clone();
    }
    out
}

fn chat_body_to_responses(body: &Value) -> Value {
    let mut instructions = String::new();
    let mut input = Vec::new();
    if let Some(items) = body.get("messages").and_then(Value::as_array) {
        for item in items {
            let role = item.get("role").and_then(Value::as_str).unwrap_or("user");
            let content = item.get("content").and_then(Value::as_str).unwrap_or("");
            match role {
                "system" | "developer" => {
                    if !instructions.is_empty() {
                        instructions.push_str("\n\n");
                    }
                    instructions.push_str(content);
                }
                "assistant" => input.push(json!({
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": content}]
                })),
                _ => input.push(json!({
                    "role": "user",
                    "content": [{"type": "input_text", "text": content}]
                })),
            }
        }
    }
    let mut out = json!({
        "model": body.get("model").cloned().unwrap_or(json!("")),
        "input": input,
    });
    if !instructions.is_empty() {
        out["instructions"] = json!(instructions);
    }
    if let Some(max_tokens) = body.get("max_tokens") {
        out["max_output_tokens"] = max_tokens.clone();
    } else if let Some(max_tokens) = body.get("max_output_tokens") {
        out["max_output_tokens"] = max_tokens.clone();
    }
    if let Some(temperature) = body.get("temperature") {
        out["temperature"] = temperature.clone();
    }
    out
}

fn chat_body_to_anthropic(body: &Value) -> Value {
    let mut system = String::new();
    let mut messages = Vec::new();
    if let Some(items) = body.get("messages").and_then(Value::as_array) {
        for item in items {
            let role = item.get("role").and_then(Value::as_str).unwrap_or("user");
            let content = item.get("content").and_then(Value::as_str).unwrap_or("");
            match role {
                "system" => {
                    if !system.is_empty() {
                        system.push_str("\n\n");
                    }
                    system.push_str(content);
                }
                "assistant" => messages.push(json!({
                    "role": "assistant",
                    "content": [{"type": "text", "text": content}]
                })),
                _ => messages.push(json!({
                    "role": "user",
                    "content": [{"type": "text", "text": content}]
                })),
            }
        }
    }
    let mut out = json!({
        "model": body.get("model").cloned().unwrap_or(json!("")),
        "max_tokens": body
            .get("max_tokens")
            .cloned()
            .unwrap_or(json!(DEFAULT_ANTHROPIC_MAX_TOKENS)),
        "messages": messages,
    });
    if !system.is_empty() {
        out["system"] = json!(system);
    }
    if let Some(temperature) = body.get("temperature") {
        out["temperature"] = temperature.clone();
    }
    out
}

fn chat_body_to_gemini(body: &Value) -> Value {
    let mut system_parts = Vec::new();
    let mut contents = Vec::new();
    if let Some(items) = body.get("messages").and_then(Value::as_array) {
        for item in items {
            let role = item.get("role").and_then(Value::as_str).unwrap_or("user");
            let content = item.get("content").and_then(Value::as_str).unwrap_or("");
            match role {
                "system" => system_parts.push(json!({"text": content})),
                "assistant" => contents.push(json!({
                    "role": "model",
                    "parts": [{"text": content}]
                })),
                _ => contents.push(json!({
                    "role": "user",
                    "parts": [{"text": content}]
                })),
            }
        }
    }
    let mut generation = serde_json::Map::new();
    if let Some(max_tokens) = body.get("max_tokens") {
        generation.insert("maxOutputTokens".into(), max_tokens.clone());
    }
    if let Some(temperature) = body.get("temperature") {
        generation.insert("temperature".into(), temperature.clone());
    }
    let mut out = json!({ "contents": contents });
    if !system_parts.is_empty() {
        out["systemInstruction"] = json!({ "parts": system_parts });
    }
    if !generation.is_empty() {
        out["generationConfig"] = Value::Object(generation);
    }
    out
}

/// 从 OpenAI function 声明转成 Anthropic `tools`（`input_schema`）。
fn anthropic_tools(tools: &[ToolSpec]) -> Vec<Value> {
    openai::tool_schemas(tools)
        .into_iter()
        .filter_map(|schema| {
            let function = schema.get("function")?;
            Some(json!({
                "name": function.get("name")?.clone(),
                "description": function.get("description").cloned().unwrap_or(json!("")),
                "input_schema": function
                    .get("parameters")
                    .cloned()
                    .unwrap_or(json!({"type": "object"})),
            }))
        })
        .collect()
}

/// 从 OpenAI function 声明转成 Gemini `functionDeclarations`。
fn gemini_tools(tools: &[ToolSpec]) -> Vec<Value> {
    openai::tool_schemas(tools)
        .into_iter()
        .filter_map(|schema| {
            let function = schema.get("function")?;
            Some(json!({
                "name": function.get("name")?.clone(),
                "description": function.get("description").cloned().unwrap_or(json!("")),
                "parameters": function
                    .get("parameters")
                    .cloned()
                    .unwrap_or(json!({"type": "object"})),
            }))
        })
        .collect()
}

fn anthropic_parse(body: &str, tools: &[ToolSpec]) -> Result<ProviderResponse, AgentError> {
    let value: Value = serde_json::from_str(body)
        .map_err(|error| AgentError::Provider(format!("bad json: {error}")))?;
    if let Some(error) = value.get("error") {
        return Err(AgentError::Provider(format!("provider error: {error}")));
    }
    let mut calls = Vec::new();
    let mut text = String::new();
    let mut reasoning = String::new();
    if let Some(blocks) = value.get("content").and_then(Value::as_array) {
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(value) = block.get("text").and_then(Value::as_str) {
                        text.push_str(value);
                    }
                    continue;
                }
                // 思考块与非流式的 text 一样是整块给出的；漏掉它等于把这轮的推理
                // 全丢进黑洞，而流式路径（thinking_delta）本来就在收。
                Some("thinking") => {
                    if let Some(value) = block.get("thinking").and_then(Value::as_str) {
                        reasoning.push_str(value);
                    }
                    continue;
                }
                Some("tool_use") => {}
                _ => continue,
            }
            {
                // 缺省 id 留空，交给 parse_message 统一分配：自己编的常量 id 会撞名。
                let id = block.get("id").and_then(Value::as_str).unwrap_or_default();
                let name = block.get("name").and_then(Value::as_str).ok_or_else(|| {
                    AgentError::Provider("anthropic tool_use missing name".into())
                })?;
                let input = block.get("input").cloned().unwrap_or(json!({}));
                calls.push(json!({
                    "id": id,
                    "type": "function",
                    "function": {"name": name, "arguments": input.to_string()}
                }));
            }
        }
    }
    let (tool_calls, completion) = openai::parse_message(&json!({ "tool_calls": calls }), tools)?;
    Ok(ProviderResponse {
        tool_calls,
        completion,
        usage: anthropic_usage(value.get("usage")),
        prefix: None,
        context: None,
        text: openai::non_empty(Some(text.as_str())),
        reasoning: openai::non_empty(Some(reasoning.as_str())),
    })
}

fn anthropic_usage(usage: Option<&Value>) -> HostUsage {
    let Some(usage) = usage else {
        return host_usage_unknown();
    };
    let read = usage
        .get("cache_read_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let write = usage
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let input = usage
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output = usage
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let estimated =
        input == 0 && output == 0 && read == 0 && write == 0 && usage.get("input_tokens").is_none();
    HostUsage {
        prompt_tokens: input.saturating_add(read).saturating_add(write),
        completion_tokens: output,
        cache_hit_tokens: read,
        cache_miss_tokens: input.saturating_add(write),
        estimated,
    }
}

fn gemini_parse(body: &str, tools: &[ToolSpec]) -> Result<ProviderResponse, AgentError> {
    let value: Value = serde_json::from_str(body)
        .map_err(|error| AgentError::Provider(format!("bad json: {error}")))?;
    if let Some(error) = value.get("error") {
        return Err(AgentError::Provider(format!("provider error: {error}")));
    }
    // 安全拦截等非正常终止原因不算完成：按 provider 错误返回，不能当提议执行。
    if let Some(reason) = value
        .pointer("/candidates/0/finishReason")
        .and_then(Value::as_str)
        && !matches!(reason, "STOP" | "MAX_TOKENS")
    {
        return Err(AgentError::Provider(format!(
            "gemini 响应被拦截：finishReason={reason}"
        )));
    }
    let mut calls = Vec::new();
    let mut text = String::new();
    let mut reasoning = String::new();
    if let Some(parts) = value
        .pointer("/candidates/0/content/parts")
        .and_then(Value::as_array)
    {
        for part in parts {
            if let Some(value) = part.get("text").and_then(Value::as_str) {
                // `thought: true` 标记的是思考内容；不区分会把推理当成正文返回，
                // 既污染展示，也让「只有思考、没有正文」的回复被当成有效回答。
                if part
                    .get("thought")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    reasoning.push_str(value);
                } else {
                    text.push_str(value);
                }
            }
            let Some(call) = part.get("functionCall") else {
                continue;
            };
            let name = call
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| AgentError::Provider("gemini functionCall missing name".into()))?;
            let arguments = call.get("args").cloned().unwrap_or(json!({}));
            calls.push(json!({
                // Gemini 不给 call id：留空交给 parse_message 统一分配，避免与模型显式 id 撞名。
                "id": "",
                "type": "function",
                "function": {"name": name, "arguments": arguments.to_string()}
            }));
        }
    }
    let (tool_calls, completion) = openai::parse_message(&json!({ "tool_calls": calls }), tools)?;
    Ok(ProviderResponse {
        tool_calls,
        completion,
        usage: gemini_usage(value.get("usageMetadata")),
        prefix: None,
        context: None,
        text: openai::non_empty(Some(text.as_str())),
        reasoning: openai::non_empty(Some(reasoning.as_str())),
    })
}

fn gemini_usage(usage: Option<&Value>) -> HostUsage {
    let Some(usage) = usage else {
        return host_usage_unknown();
    };
    let prompt = usage
        .get("promptTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached = usage
        .get("cachedContentTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output = usage
        .get("candidatesTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    HostUsage {
        prompt_tokens: prompt,
        completion_tokens: output,
        cache_hit_tokens: cached,
        cache_miss_tokens: prompt.saturating_sub(cached),
        estimated: usage.get("promptTokenCount").is_none(),
    }
}

fn host_usage_unknown() -> HostUsage {
    HostUsage {
        estimated: true,
        ..HostUsage::default()
    }
}
