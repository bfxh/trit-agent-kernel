//! OpenAI-compatible Chat Completions provider（阻塞式）。
//!
//! 只负责 HTTP 传输、工具 schema 与响应解析；不让内核接触网络。
//! API key 只在 Authorization 头里出现，Debug 输出会脱敏。

use std::collections::BTreeMap;
use std::fmt;
use std::io::{BufReader, Read};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use crate::protocol::Protocol;
use crate::provider_health::{
    ConnectionFailureKind, ConnectionHealth, ConnectionHealthPolicy, RetryPolicy,
    classify_http_status,
};
use crate::provider_stream::{ProviderStreamEvent, StreamingProvider, read_sse_events};
use crate::{
    AgentError, CacheObservation, ContextDelivery, ContextPlan, ContextReceipt, PrefixSignal,
    Provider, ProviderRequest, ProviderResponse, ToolRequest, ToolSpec,
};
use trit_reasonix::{ClaimRequest, CriterionKind, CriterionRequest, DiffEvidence, HostUsage};

/// 推理（thinking）控制。
///
/// 推理模型（DeepSeek V4、o 系列等）默认会把 `max_tokens` 预算优先花在推理上，
/// 预算小时 `content` 直接为空、`finish_reason=length`。交互回复与判官都不需要
/// 这种长推理，所以允许显式关闭或调档。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReasoningMode {
    /// 不干预，按厂商默认。
    Auto,
    /// 按任务复杂度自动选档：轻活关推理、常规低档、重活高档。
    /// 只有 `deepseek-chat` 协议会真正注入，其他协议等价于 `auto`。
    #[default]
    TaskAuto,
    /// 关闭推理；仅 `deepseek-chat` 协议支持（写入 `thinking.type=disabled`）。
    Disabled,
    Low,
    High,
    Max,
}

impl ReasoningMode {
    pub fn parse(name: &str) -> Result<Self, AgentError> {
        let normalized = name.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "" | "auto" | "default" => Ok(Self::Auto),
            "task" | "by-task" | "auto-task" | "dynamic" => Ok(Self::TaskAuto),
            "off" | "disabled" | "none" => Ok(Self::Disabled),
            "low" => Ok(Self::Low),
            "high" => Ok(Self::High),
            "max" => Ok(Self::Max),
            other => Err(AgentError::Provider(format!(
                "unknown reasoning mode {other:?}; supported: auto, task, off, low, high, max"
            ))),
        }
    }

    /// 把推理控制写进请求体；返回是否真的改动。
    ///
    /// `auto` / `task` 在这一层不动（`task` 需要请求上下文才能选档，
    /// 由调用方先 `select_reasoning` 解析成具体档位）。
    ///
    /// 关推理的字段因协议而异：DeepSeek 与 Anthropic 都是 `thinking.type`，
    /// 百炼是顶层 `enable_thinking`，Gemini 是 `generationConfig.thinkingConfig`。
    /// `openai-chat` 与 `azure-openai` 没有等价字段，`openai-responses` 也没有
    /// 关闭开关（只有 `reasoning.effort` 调档），这三种直接不动。
    pub(crate) fn apply(self, body: &mut Value, protocol: Protocol) -> bool {
        match self {
            Self::Auto | Self::TaskAuto => false,
            Self::Disabled => disable_reasoning(body, protocol),
            Self::Low => set_reasoning_level(body, protocol, 1024, "low"),
            Self::High => set_reasoning_level(body, protocol, 4096, "high"),
            Self::Max => set_reasoning_level(body, protocol, 16384, "max"),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::TaskAuto => "task",
            Self::Disabled => "off",
            Self::Low => "low",
            Self::High => "high",
            Self::Max => "max",
        }
    }

    /// 没有任务上下文时（交互回复、检测、判官）的默认档位。
    ///
    /// 这几类调用都不需要推理：交互模型只解释事实，检测只输出 JSON。
    pub(crate) fn without_task_context(self) -> Self {
        match self {
            Self::TaskAuto => Self::Disabled,
            other => other,
        }
    }
}

fn disable_reasoning(body: &mut Value, protocol: Protocol) -> bool {
    match protocol {
        // DeepSeek 与 Anthropic 都用顶层 thinking 对象。
        Protocol::DeepSeekChat | Protocol::AnthropicMessages => {
            body["thinking"] = json!({ "type": "disabled" });
            true
        }
        // 百炼把开关放在顶层，且优先级高于 reasoning_effort。
        Protocol::DashScopeChat => {
            body["enable_thinking"] = json!(false);
            true
        }
        // Gemini 的 0 表示关闭思考预算；Vertex 复用同一套 generationConfig。
        Protocol::VertexGenerateContent | Protocol::GeminiGenerateContent => {
            body["generationConfig"]["thinkingConfig"]["thinkingBudget"] = json!(0);
            true
        }
        // 官方 Chat Completions（含 Azure 部署）没有关闭字段，不注入。
        // Responses 只有 `reasoning.effort` 调档，也没有"关"的等价值。
        // Bedrock 的推理字段随模型而异（Claude 走 additionalModelRequestFields），
        // 不做猜测，一律不注入。
        Protocol::OpenAiChat
        | Protocol::AzureOpenAi
        | Protocol::OpenAiResponses
        | Protocol::BedrockConverse => false,
    }
}

fn set_reasoning_level(body: &mut Value, protocol: Protocol, budget: u64, effort: &str) -> bool {
    match protocol {
        Protocol::OpenAiChat
        | Protocol::DeepSeekChat
        | Protocol::DashScopeChat
        | Protocol::AzureOpenAi => {
            body["reasoning_effort"] = json!(effort);
            true
        }
        Protocol::OpenAiResponses => {
            // Responses 的官方档位是 minimal/low/medium/high，没有 max；
            // 内部最低的三档归一到这里，避免发出服务端不认的值。
            let effort = match effort {
                "max" => "high",
                "minimal" => "low",
                other => other,
            };
            body["reasoning"] = json!({ "effort": effort });
            true
        }
        Protocol::AnthropicMessages => {
            body["thinking"] = json!({ "type": "enabled", "budget_tokens": budget });
            true
        }
        Protocol::VertexGenerateContent | Protocol::GeminiGenerateContent => {
            body["generationConfig"]["thinkingConfig"]["thinkingBudget"] = json!(budget);
            true
        }
        // Bedrock：`additionalModelRequestFields` 里放什么取决于具体模型，
        // 猜错会被 400，保持不注入。
        Protocol::BedrockConverse => false,
    }
}

#[derive(Clone)]
pub struct AwsCredentials {
    pub access_key: String,
    pub secret_key: String,
    pub session_token: Option<String>,
}

#[derive(Clone)]
pub struct OpenAiConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    /// 模型协议：决定端点、认证头、请求体与响应/流式解析。
    pub protocol: Protocol,
    /// Bedrock SigV4 凭据；有值时覆盖 Bearer 认证。
    pub aws_credentials: Option<AwsCredentials>,
    /// 推理控制；默认 `auto` 表示不干预厂商默认。
    pub reasoning: ReasoningMode,
    pub timeout: Duration,
    /// 建连超时：DNS/TCP/TLS 握手；与整次请求超时分开。
    pub connect_timeout: Duration,
    pub max_output_tokens: Option<u64>,
    /// 流式请求是否发送 `stream_options.include_usage`；不支持该字段的兼容网关可关闭。
    pub stream_include_usage: bool,
    /// 可重试错误的退避策略。
    pub retry: RetryPolicy,
}

impl fmt::Debug for OpenAiConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiConfig")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("protocol", &self.protocol)
            .field(
                "aws_credentials",
                &self.aws_credentials.as_ref().map(|_| "AwsSigV4"),
            )
            .field("reasoning", &self.reasoning)
            .field("api_key", &"<redacted>")
            .field("timeout", &self.timeout)
            .field("connect_timeout", &self.connect_timeout)
            .field("max_output_tokens", &self.max_output_tokens)
            .field("stream_include_usage", &self.stream_include_usage)
            .field("retry", &self.retry)
            .finish()
    }
}

impl OpenAiConfig {
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: api_key.into(),
            model: model.into(),
            protocol: Protocol::default(),
            aws_credentials: None,
            reasoning: ReasoningMode::TaskAuto,
            timeout: Duration::from_secs(120),
            connect_timeout: Duration::from_secs(10),
            max_output_tokens: None,
            stream_include_usage: true,
            retry: RetryPolicy::default(),
        }
    }

    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_retry_policy(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    pub fn with_stream_include_usage(mut self, include: bool) -> Self {
        self.stream_include_usage = include;
        self
    }

    pub fn with_reasoning(mut self, reasoning: ReasoningMode) -> Self {
        self.reasoning = reasoning;
        self
    }

    /// 选择模型协议；决定端点、认证头、请求体与响应/流式解析。
    pub fn with_protocol(mut self, protocol: Protocol) -> Self {
        self.protocol = protocol;
        self
    }

    /// Bedrock SigV4 凭据；有值时覆盖 Bearer 认证。
    pub fn with_aws_credentials(mut self, credentials: Option<AwsCredentials>) -> Self {
        self.aws_credentials = credentials;
        self
    }

    /// 默认协议（OpenAI Chat）的配置；等价于 `from_env_for(Protocol::OpenAiChat)`。
    pub fn from_env() -> Result<Self, AgentError> {
        Self::from_env_for(Protocol::OpenAiChat)
    }

    /// 按协议读环境变量；显式 `model` 优先于 `TRIT_MODEL` / 厂商 `*_MODEL`，
    /// 因此按任务路由到不同 provider 时不必为每个厂商额外设置模型变量。
    pub fn from_env_for_model(protocol: Protocol, model: Option<&str>) -> Result<Self, AgentError> {
        Self::from_env_for_model_inner(protocol, model)
    }

    /// 按协议读环境变量：`TRIT_*` 通用优先，其次该协议的厂商前缀。
    ///
    /// 缺 key / 缺 model 一律 fail closed，并在报错里点明该配哪个变量，
    /// 不会悄悄回落到别的厂商凭据。
    pub fn from_env_for(protocol: Protocol) -> Result<Self, AgentError> {
        Self::from_env_for_model_inner(protocol, None)
    }

    fn from_env_for_model_inner(
        protocol: Protocol,
        model_override: Option<&str>,
    ) -> Result<Self, AgentError> {
        let protocol = match std::env::var("TRIT_PROTOCOL") {
            Ok(name) if !name.trim().is_empty() => Protocol::parse(&name)?,
            _ if protocol == Protocol::OpenAiChat => {
                // 没显式指定协议时按 base_url 主机推断；显式协议优先。
                let hinted = env_first(&["TRIT_BASE_URL", "OPENAI_BASE_URL"]).unwrap_or_default();
                Protocol::from_base_url(&hinted)
            }
            _ => protocol,
        };
        let (base_env, key_env, model_env, default_base): (&str, &str, &str, String) =
            match protocol {
                Protocol::OpenAiChat => (
                    "OPENAI_BASE_URL",
                    "OPENAI_API_KEY",
                    "OPENAI_MODEL",
                    "https://api.openai.com/v1".to_owned(),
                ),
                Protocol::DeepSeekChat => (
                    "DEEPSEEK_BASE_URL",
                    "DEEPSEEK_API_KEY",
                    "DEEPSEEK_MODEL",
                    "https://api.deepseek.com".to_owned(),
                ),
                Protocol::DashScopeChat => (
                    "DASHSCOPE_BASE_URL",
                    "DASHSCOPE_API_KEY",
                    "DASHSCOPE_MODEL",
                    "https://dashscope.aliyuncs.com/compatible-mode/v1".to_owned(),
                ),
                // Responses 与 Chat 共用 OpenAI 凭据，只是路径不同；必须显式选协议。
                Protocol::OpenAiResponses => (
                    "OPENAI_BASE_URL",
                    "OPENAI_API_KEY",
                    "OPENAI_MODEL",
                    "https://api.openai.com/v1".to_owned(),
                ),
                // Azure 没有通用默认主机：resource 名由用户提供，必须显式配置。
                Protocol::AzureOpenAi => (
                    "AZURE_OPENAI_BASE_URL",
                    "AZURE_OPENAI_API_KEY",
                    "AZURE_OPENAI_MODEL",
                    String::new(),
                ),
                // Bedrock 的主机由 region 决定；有 AK/SK 时不需要 API key。
                Protocol::BedrockConverse => {
                    let region = env_first(&["BEDROCK_REGION", "AWS_REGION"])
                        .unwrap_or_else(|| "us-east-1".to_owned());
                    (
                        "BEDROCK_BASE_URL",
                        "AWS_BEARER_TOKEN_BEDROCK",
                        "BEDROCK_MODEL",
                        format!("https://bedrock-runtime.{region}.amazonaws.com"),
                    )
                }
                // Vertex 的路径里带 project 与 location，默认主机按 location 拼。
                Protocol::VertexGenerateContent => {
                    let project =
                        env_first(&["VERTEX_PROJECT", "GOOGLE_CLOUD_PROJECT"]).unwrap_or_default();
                    let location = env_first(&["VERTEX_LOCATION", "GOOGLE_CLOUD_LOCATION"])
                        .unwrap_or_else(|| "us-central1".to_owned());
                    (
                        "VERTEX_BASE_URL",
                        "VERTEX_ACCESS_TOKEN",
                        "VERTEX_MODEL",
                        format!(
                            "https://{location}-aiplatform.googleapis.com/v1/projects/\
                             {project}/locations/{location}/publishers/google"
                        ),
                    )
                }
                Protocol::AnthropicMessages => (
                    "ANTHROPIC_BASE_URL",
                    "ANTHROPIC_API_KEY",
                    "ANTHROPIC_MODEL",
                    "https://api.anthropic.com".to_owned(),
                ),
                Protocol::GeminiGenerateContent => (
                    "GEMINI_BASE_URL",
                    "GEMINI_API_KEY",
                    "GEMINI_MODEL",
                    "https://generativelanguage.googleapis.com".to_owned(),
                ),
            };
        // Bedrock 允许没有 API key：有 Bearer token 走 Bearer，没有就用 AK/SK 走 SigV4。
        let aws_credentials = if protocol == Protocol::BedrockConverse {
            let bearer = env_first(&["TRIT_API_KEY", "AWS_BEARER_TOKEN_BEDROCK"])
                .filter(|value| !value.trim().is_empty());
            if bearer.is_none() {
                let access_key = std::env::var("AWS_ACCESS_KEY_ID")
                    .ok()
                    .filter(|value| !value.trim().is_empty());
                let secret_key = std::env::var("AWS_SECRET_ACCESS_KEY")
                    .ok()
                    .filter(|value| !value.trim().is_empty());
                match (access_key, secret_key) {
                    (Some(access_key), Some(secret_key)) => Some(AwsCredentials {
                        access_key,
                        secret_key,
                        session_token: std::env::var("AWS_SESSION_TOKEN")
                            .ok()
                            .filter(|value| !value.trim().is_empty()),
                    }),
                    _ => {
                        return Err(AgentError::Provider(
                            "bedrock-converse needs AWS_BEARER_TOKEN_BEDROCK (or TRIT_API_KEY), \
                             or AWS_ACCESS_KEY_ID + AWS_SECRET_ACCESS_KEY for SigV4"
                                .into(),
                        ));
                    }
                }
            } else {
                None
            }
        } else {
            None
        };
        // Vertex 的 project 是路径的一部分，缺了会拼出 /projects//locations：
        // 先于凭据校验报错，除非用户用 VERTEX_BASE_URL / TRIT_BASE_URL 给了完整前缀。
        if protocol == Protocol::VertexGenerateContent {
            let explicit_base =
                env_first(&["TRIT_BASE_URL", "VERTEX_BASE_URL"]).filter(|v| !v.trim().is_empty());
            let has_project = env_first(&["VERTEX_PROJECT", "GOOGLE_CLOUD_PROJECT"])
                .filter(|value| !value.trim().is_empty())
                .is_some();
            if explicit_base.is_none() && !has_project {
                return Err(AgentError::Provider(
                    "VERTEX_PROJECT (or GOOGLE_CLOUD_PROJECT) is required for protocol \
                     vertex-generate-content; set it or VERTEX_BASE_URL"
                        .into(),
                ));
            }
        }
        let api_key = if protocol == Protocol::BedrockConverse {
            env_first(&["TRIT_API_KEY", key_env])
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_default()
        } else if protocol == Protocol::VertexGenerateContent {
            env_first(&["TRIT_API_KEY", key_env, "GOOGLE_ACCESS_TOKEN"]).ok_or_else(|| {
                AgentError::Provider(
                    "VERTEX_ACCESS_TOKEN is not set for protocol vertex-generate-content; \
                     set VERTEX_ACCESS_TOKEN (or GOOGLE_ACCESS_TOKEN / TRIT_API_KEY)"
                        .into(),
                )
            })?
        } else {
            env_first(&["TRIT_API_KEY", key_env]).ok_or_else(|| {
                AgentError::Provider(format!(
                    "{key_env} is not set for protocol {}; set {key_env} or TRIT_API_KEY",
                    protocol.as_str()
                ))
            })?
        };
        let model = match model_override
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(model) => model.to_owned(),
            None => env_first(&["TRIT_MODEL", model_env]).ok_or_else(|| {
                AgentError::Provider(format!(
                    "{model_env} is not set for protocol {}; set {model_env} or TRIT_MODEL",
                    protocol.as_str()
                ))
            })?,
        };
        let mut base_url =
            env_first(&["TRIT_BASE_URL", base_env]).unwrap_or_else(|| default_base.to_owned());
        if protocol == Protocol::AzureOpenAi {
            if base_url.trim().is_empty() {
                return Err(AgentError::Provider(
                    "AZURE_OPENAI_BASE_URL is not set for protocol azure-openai; \
                     set it to https://<resource>.openai.azure.com"
                        .into(),
                ));
            }
            // api-version 是必填 query：base 里没写就用 AZURE_OPENAI_API_VERSION，
            // 再退到常量，保证 endpoint 拿到的 base 带上版本。
            if !base_url.contains("api-version=") {
                let version = std::env::var("AZURE_OPENAI_API_VERSION")
                    .ok()
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or_else(|| crate::protocol::AZURE_API_VERSION.to_owned());
                let separator = if base_url.contains('?') { '&' } else { '?' };
                base_url.push(separator);
                base_url.push_str("api-version=");
                base_url.push_str(&version);
            }
        }
        let reasoning = match std::env::var("TRIT_REASONING") {
            Ok(name) => ReasoningMode::parse(&name)?,
            Err(_) => ReasoningMode::TaskAuto,
        };
        let connect_timeout = std::env::var("TRIT_OPENAI_CONNECT_TIMEOUT_SECS")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(Duration::from_secs)
            .unwrap_or(Duration::from_secs(10));
        let request_timeout = std::env::var("TRIT_OPENAI_TIMEOUT_SECS")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(Duration::from_secs)
            .unwrap_or(Duration::from_secs(120));
        let retry = RetryPolicy {
            max_attempts: std::env::var("TRIT_OPENAI_RETRY_ATTEMPTS")
                .ok()
                .and_then(|value| value.trim().parse::<u32>().ok())
                .unwrap_or(3),
            base_delay_ms: std::env::var("TRIT_OPENAI_RETRY_BASE_MS")
                .ok()
                .and_then(|value| value.trim().parse::<u64>().ok())
                .unwrap_or(200),
            max_delay_ms: 5_000,
        };
        let model = Self::resolve_model(model);
        let config = Self::new(base_url, api_key, model)
            .with_connect_timeout(connect_timeout)
            .with_timeout(request_timeout)
            .with_aws_credentials(aws_credentials)
            .with_protocol(protocol)
            .with_reasoning(reasoning)
            .with_retry_policy(retry);
        Ok(config)
    }

    /// `TRIT_MODEL_ALIASES`（JSON 对象）命中时替换模型名；非法 JSON 保持原名。
    fn resolve_model(model: String) -> String {
        let Ok(raw) = std::env::var("TRIT_MODEL_ALIASES") else {
            return model;
        };
        let Ok(aliases) = serde_json::from_str::<BTreeMap<String, String>>(&raw) else {
            return model;
        };
        apply_model_alias(&aliases, &model)
    }
}

#[derive(Clone)]
pub struct OpenAiProvider {
    config: OpenAiConfig,
    agent: ureq::Agent,
    health: Arc<Mutex<ConnectionHealth>>,
    health_policy: ConnectionHealthPolicy,
    retry: RetryPolicy,
}

/// 单次 HTTP 响应的读取上限；超过时 fail closed，避免恶意/异常网关拖垮进程。
const OPENAI_MAX_RESPONSE_BYTES: u64 = 16 * 1024 * 1024;

/// 流式增量的累计上限：与非流式响应硬顶对齐，否则只受单帧上限约束的增量能无限增长。
pub(crate) const MAX_STREAM_ACCUMULATED_BYTES: usize = 16 * 1024 * 1024;

/// 累计流式增量前先过总字节闸门，超限 fail closed。
pub(crate) fn accumulate_bounded(
    target: &mut String,
    part: &str,
    what: &str,
) -> Result<(), AgentError> {
    if target.len().saturating_add(part.len()) > MAX_STREAM_ACCUMULATED_BYTES {
        return Err(AgentError::Provider(format!(
            "{what}累计超过 {MAX_STREAM_ACCUMULATED_BYTES} 字节"
        )));
    }
    target.push_str(part);
    Ok(())
}

/// 依次读取多个环境变量，取第一个非空值。
fn env_first(keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        std::env::var(key)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    })
}

fn apply_model_alias(aliases: &BTreeMap<String, String>, model: &str) -> String {
    aliases
        .get(model)
        .cloned()
        .unwrap_or_else(|| model.to_owned())
}

/// 把 HTTP 状态码映射到连接失败类型；配额文案优先按 Quota 处理。
fn classify_status(code: u16, body: &str) -> ConnectionFailureKind {
    classify_http_status(code, body)
}

fn read_response_text(response: ureq::Response) -> Result<String, AgentError> {
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(OPENAI_MAX_RESPONSE_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| AgentError::Provider(format!("read response: {error}")))?;
    if bytes.len() as u64 > OPENAI_MAX_RESPONSE_BYTES {
        return Err(AgentError::Provider(format!(
            "response exceeds {OPENAI_MAX_RESPONSE_BYTES} bytes"
        )));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

impl OpenAiProvider {
    pub fn new(config: OpenAiConfig) -> Self {
        let config_retry = config.retry;
        let agent = ureq::AgentBuilder::new()
            .timeout(config.timeout)
            .timeout_connect(config.connect_timeout)
            // 3xx 可能把自定义认证头带到未配置的目标；一律不跟随。
            .redirects(0)
            // ureq 默认每主机只留 1 条空闲连接：并发请求里 N-1 个在响应结束后
            // 关掉 TCP+TLS，下次重付完整握手（冷路径 50–200ms）。所有请求都打
            // 同一个 provider host，所以把池放大到与并发上限同量级。
            .max_idle_connections(256)
            .max_idle_connections_per_host(256)
            .build();
        Self {
            config,
            agent,
            health: Arc::new(Mutex::new(ConnectionHealth::new())),
            health_policy: ConnectionHealthPolicy::default(),
            retry: config_retry,
        }
    }

    pub fn with_retry_policy(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// 当前连接健康快照。
    pub fn health(&self) -> ConnectionHealth {
        self.health
            .lock()
            .map(|health| health.clone())
            .unwrap_or_default()
    }

    fn record_success(&self) {
        if let Ok(mut health) = self.health.lock() {
            health.record_success();
        }
    }

    fn record_failure(&self, kind: ConnectionFailureKind) {
        if let Ok(mut health) = self.health.lock() {
            health.record_failure(kind, self.health_policy);
        }
    }

    /// 发一次请求；`stream` 决定端点（Gemini 用 `:streamGenerateContent`）与 Accept 头。
    fn post_raw(&self, body: &Value, stream: bool) -> Result<ureq::Response, AgentError> {
        let _permit = crate::concurrency_limit::acquire();
        let url = self
            .config
            .protocol
            .endpoint(&self.config.base_url, &self.config.model, stream);
        let payload = body.to_string();
        let mut request = self.agent.post(&url);
        // Bedrock 在配置 AK/SK 时需要按最终 URL 与 body 做 SigV4，不能复用静态头。
        for (name, value) in
            self.config
                .protocol
                .request_headers(&self.config, "POST", &url, payload.as_bytes())?
        {
            request = request.set(&name, &value);
        }
        request = request.set("Content-Type", "application/json");
        if stream {
            let accept = if self.config.protocol == Protocol::BedrockConverse {
                "application/vnd.amazon.eventstream"
            } else {
                "text/event-stream"
            };
            request = request.set("Accept", accept);
        }
        match request.send_string(&payload) {
            Ok(response) => {
                self.record_success();
                Ok(response)
            }
            Err(ureq::Error::Status(code, response)) => {
                let text = read_response_text(response).unwrap_or_default();
                self.record_failure(classify_status(code, &text));
                Err(AgentError::Provider(format!("HTTP {code}: {text}")))
            }
            Err(error) => {
                self.record_failure(ConnectionFailureKind::Transport);
                Err(AgentError::Provider(format!("transport: {error}")))
            }
        }
    }

    /// 只对可重试错误退避；鉴权 / 协议 / 配额错误立即返回。
    fn post_raw_with_retry(
        &self,
        body: &Value,
        stream: bool,
    ) -> Result<ureq::Response, AgentError> {
        let mut attempts = 0u32;
        loop {
            match self.post_raw(body, stream) {
                Ok(response) => return Ok(response),
                Err(error) => {
                    attempts = attempts.saturating_add(1);
                    let kind = match &error {
                        AgentError::Provider(message) => {
                            if let Some(rest) = message.strip_prefix("HTTP ") {
                                let code = rest
                                    .split(|ch: char| !ch.is_ascii_digit())
                                    .next()
                                    .and_then(|value| value.parse::<u16>().ok())
                                    .unwrap_or(0);
                                classify_status(code, rest)
                            } else if message.starts_with("transport:") {
                                ConnectionFailureKind::Transport
                            } else {
                                ConnectionFailureKind::Unknown
                            }
                        }
                        _ => ConnectionFailureKind::Unknown,
                    };
                    if !kind.is_retryable() || !self.retry.allows_another(attempts) {
                        return Err(error);
                    }
                    std::thread::sleep(self.retry.delay_after(attempts - 1));
                }
            }
        }
    }

    fn post_chat(&self, body: &Value) -> Result<String, AgentError> {
        read_response_text(self.post_raw_with_retry(body, false)?)
    }

    /// 主动探测：发一条最小 chat 请求，返回探测后的健康快照。
    /// 失败时仍记录健康状态，再把错误交给调用方。
    pub fn probe(&self) -> Result<ConnectionHealth, AgentError> {
        let body = serde_json::json!({
            "model": self.config.model,
            "messages": [{"role": "user", "content": "ping"}],
            "max_tokens": 1,
            "stream": false
        });
        let converted = crate::protocol::convert_chat_body(self.config.protocol, &body);
        self.post_chat(&converted)?;
        Ok(self.health())
    }

    /// 原始 chat completion：供 MCP sampling 等非工具循环调用。
    ///
    /// 配置了推理档位时在这里统一注入；`task` 模式没有任务上下文，
    /// 按 `without_task_context` 落到关推理（交互/检测/判官都不需要推理）。
    pub fn complete_chat(&self, body: &Value) -> Result<Value, AgentError> {
        // 「调用方要的那个模型」以请求体为准：判官/检测器跑的是自己的档位名，
        // 不是 provider 的主模型名。没写才按主模型算。
        // 注意别名（`TRIT_MODEL_ALIASES`）只在 `from_env` 建配置时展开一次，
        // 这条路不重复展开——档位名走这里会被判成换模型，报错信息两侧都点名。
        let requested = chat_body_model(body)
            .map(str::to_owned)
            .unwrap_or_else(|| self.config.model.clone());
        if self.config.protocol.model_selected_by_url() && requested != self.config.model {
            return Err(AgentError::Provider(format!(
                "模型身份不一致：{} 的模型名只认请求 URL（{}），请求体要的 {requested} 会被丢弃",
                self.config.protocol.as_str(),
                self.config.model
            )));
        }
        // 先把 OpenAI Chat 结构转成协议原生结构：Anthropic/Gemini 的原生请求体
        // 与 Chat 完全不同，直接发必然 400。
        let converted = crate::protocol::convert_chat_body(self.config.protocol, body);
        let mode = self.config.reasoning.without_task_context();
        let text = if mode == ReasoningMode::Auto {
            self.post_chat(&converted)?
        } else {
            let mut controlled = converted.clone();
            if mode.apply(&mut controlled, self.config.protocol) {
                self.post_chat(&controlled)?
            } else {
                self.post_chat(&converted)?
            }
        };
        // 原始 chat 同样要过身份核验：这条路被 MCP sampling 与判官循环使用，
        // 网关换了模型时返回体一样能解析出正文，没人会起疑。
        let observed = self.config.protocol.observed_model(&text);
        self.config
            .protocol
            .verify_model_identity(&requested, observed.as_deref())?;
        serde_json::from_str(&text)
            .map_err(|error| AgentError::Provider(format!("bad json: {error}")))
    }
}

/// chat 结构请求体自带的模型名；缺失或空白返回 `None`。
fn chat_body_model(body: &Value) -> Option<&str> {
    body.get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
}

impl Provider for OpenAiProvider {
    fn complete(&mut self, request: &ProviderRequest) -> Result<ProviderResponse, AgentError> {
        let (mut body, delivery) = self
            .config
            .protocol
            .build_body_with_delivery(&self.config, request);
        // `task` 模式按请求结构现算档位；其他模式原样下发。
        let mode = match self.config.reasoning {
            ReasoningMode::TaskAuto => {
                crate::reasoning::select_reasoning(request, self.config.protocol)
            }
            other => other,
        };
        mode.apply(&mut body, self.config.protocol);
        let text = self.post_chat(&body)?;
        let mut response = self.config.protocol.parse_body(&text, &request.tools)?;
        // 模型身份核验落在传输层：解析函数拿不到请求名，而这里是唯一一处
        // 「请求名与响应体同时在场」的地方。自报缺失只算无从核验，不报错。
        let observed = self.config.protocol.observed_model(&text);
        self.config
            .protocol
            .verify_model_identity(&self.config.model, observed.as_deref())?;
        attach_context_receipt(&mut response, request, delivery);
        Ok(response)
    }

    /// 覆盖默认回退：把 `StreamingProvider::complete_stream` 接到 `Provider` 契约上。
    fn complete_streaming(
        &mut self,
        request: &ProviderRequest,
        on_event: &mut dyn FnMut(ProviderStreamEvent) -> Result<(), AgentError>,
    ) -> Result<ProviderResponse, AgentError> {
        self.complete_stream(request, on_event)
    }
}

impl StreamingProvider for OpenAiProvider {
    fn complete_stream(
        &mut self,
        request: &ProviderRequest,
        on_event: &mut dyn FnMut(ProviderStreamEvent) -> Result<(), AgentError>,
    ) -> Result<ProviderResponse, AgentError> {
        // Bedrock 的流式是 `/converse-stream` 的二进制 event stream，不是 SSE：
        // 单独读帧，且不要走下面的 SSE 分支。
        if self.config.protocol == Protocol::BedrockConverse {
            let (body, delivery) = self
                .config
                .protocol
                .build_body_with_delivery(&self.config, request);
            let response = self.post_raw_with_retry(&body, true)?;
            let mut assembler = crate::bedrock_stream::BedrockStreamAssembler::new();
            crate::bedrock_stream::read_event_stream(response.into_reader(), |frame| {
                for delta in assembler.push_frame(&frame)? {
                    on_event(delta)?;
                }
                Ok(())
            })?;
            let mut response = assembler.finish(&request.tools)?;
            // 这里不接 `verify_model_identity`：Bedrock 的响应帧不带模型名
            // （名字只在请求 URL 的 `/model/{modelId}/converse-stream` 里），
            // 接上也只是拿 `None` 走「无从核验」。已在 PROTOCOLS.md 登记为盲区。
            on_event(ProviderStreamEvent::Done)?;
            attach_context_receipt(&mut response, request, delivery);
            return Ok(response);
        }
        let (mut body, delivery) = self
            .config
            .protocol
            .build_body_with_delivery(&self.config, request);
        match self.config.protocol {
            // Chat 系（含 Azure 部署）用 body 里的 stream 开关；DeepSeek / 百炼
            // 之前漏了这一步，会拿到普通 JSON 却按 SSE 解析。
            Protocol::OpenAiChat
            | Protocol::DeepSeekChat
            | Protocol::DashScopeChat
            | Protocol::AzureOpenAi => {
                body["stream"] = json!(true);
            }
            // Responses 用同一个 stream 字段，但没有 stream_options。
            Protocol::OpenAiResponses => body["stream"] = json!(true),
            // Anthropic 需要显式 stream；Gemini / Vertex 由端点 `:streamGenerateContent`
            // 表达；Bedrock 的二进制流上面已单独返回。
            Protocol::AnthropicMessages => body["stream"] = json!(true),
            Protocol::GeminiGenerateContent
            | Protocol::VertexGenerateContent
            | Protocol::BedrockConverse => {}
        }
        if self.config.protocol == Protocol::OpenAiChat && self.config.stream_include_usage {
            body["stream_options"] = json!({"include_usage": true});
        }
        let response = self.post_raw_with_retry(&body, true)?;
        let mut decoder = self.config.protocol.stream_decoder();
        read_sse_events(BufReader::new(response.into_reader()), |event| {
            for delta in decoder.push(&event)? {
                on_event(delta)?;
            }
            Ok(())
        })?;
        let observed = decoder.observed_model();
        let mut response = decoder.finish(&request.tools)?;
        // `finish` 消耗 decoder，自报模型名要在它之前取走。
        self.config
            .protocol
            .verify_model_identity(&self.config.model, observed.as_deref())?;
        attach_context_receipt(&mut response, request, delivery);
        Ok(response)
    }
}

/// assistant_history 只带最近 N 步，单条上限字符数；超出加标记。
const ASSISTANT_HISTORY_MAX_STEPS: usize = 8;
const ASSISTANT_HISTORY_MAX_CHARS: usize = 4096;

fn truncate_text(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut truncated: String = text.chars().take(max).collect();
    truncated.push_str("…[truncated]");
    truncated
}

/// 工具回执进模型前统一套数据信封。
///
/// 回执正文来自文件、网络与外部服务，主提示词第 4 类说它们是数据；信封把这句话变成
/// 模型看得见的结构。宿主的判定逻辑（journal、校验信号、完成裁决）仍读原始 `ToolOutcome`，
/// 只有发给模型的那一份被包起来。
fn receipt_views(receipts: &[crate::ToolOutcome]) -> Vec<Value> {
    receipts
        .iter()
        .map(|receipt| {
            let mut view = serde_json::to_value(receipt).unwrap_or(Value::Null);
            let enveloped =
                crate::prompts::data_envelope(&format!("tool {}", receipt.tool), &receipt.output);
            if let Some(slot) = view.get_mut("output") {
                *slot = Value::String(enveloped);
            }
            view
        })
        .collect()
}

pub(crate) fn build_request_body(config: &OpenAiConfig, request: &ProviderRequest) -> Value {
    let mut system = format!(
        "{}\n\n{}",
        request.brief.render(),
        crate::prompts::main_system_prompt()
    );
    let mut context_tail = String::new();
    let mut context_fingerprint = String::new();
    if let Some(plan) = &request.context {
        if plan.cache.prefix_items > 0 {
            system.push_str("\n\n");
            system.push_str(&plan.render_prefix());
        }
        context_tail = plan.render_tail();
        context_fingerprint = plan.cache.prefix_fingerprint.clone();
    }
    if request
        .verification
        .as_ref()
        .is_some_and(|signal| signal.repeated > 0)
    {
        system.push_str(
            "\n\n本轮检测到有命令用完全相同的参数重跑过。已经有回执的验证命令不要再跑一遍，\
             直接复用它的结果；重跑不会产生新证据。",
        );
    }
    let mut user = json!({
        "step": request.step,
        "usage": request.usage,
        "receipts": receipt_views(&request.receipts),
        "context_digest": request
            .context_digest
            .as_ref()
            .map(|digest| crate::prompts::data_envelope("已压缩的早期工具回执", digest)),
        "context_tail": context_tail,
        "context_fingerprint": context_fingerprint,
        "instruction": "Continue the task（继续当前任务）. Call tools as needed. When finished, call complete_subtask."
    });
    // 步数预算：上限未知（0）时不写字段，避免模型把 0 当成「没有步数了」。
    if let Some(budget) = crate::step_budget::StepBudget::new(request.step, request.max_steps) {
        user["budget"] = budget.to_json();
    }
    if !request.assistant_history.is_empty() {
        // 只带最近若干步，单条截断：多轮上下文不能无界增长。
        let history: Vec<Value> = request
            .assistant_history
            .iter()
            .rev()
            .take(ASSISTANT_HISTORY_MAX_STEPS)
            .rev()
            .map(|entry| {
                json!({
                    "step": entry.step,
                    "text": truncate_text(&entry.text, ASSISTANT_HISTORY_MAX_CHARS),
                })
            })
            .collect();
        user["assistant_history"] = Value::Array(history);
    }
    if let Some(projection) = &request.projection {
        user["projection"] = serde_json::to_value(projection).unwrap_or(serde_json::Value::Null);
    }
    if let Some(verification) = &request.verification {
        user["verification"] =
            serde_json::to_value(verification).unwrap_or(serde_json::Value::Null);
    }
    let mut body = json!({
        "model": config.model,
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": user.to_string()}
        ],
        "tools": tool_schemas(&request.tools),
        "tool_choice": "auto"
    });
    if let Some(max_output_tokens) = config.max_output_tokens {
        body["max_tokens"] = json!(max_output_tokens);
    }
    body
}

pub(crate) fn tool_schemas(tools: &[ToolSpec]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            json!({
                "type": "function",
                "function": {
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.normalized_input_schema()
                }
            })
        })
        .collect()
}

pub(crate) fn parse_response(
    body: &str,
    tools: &[ToolSpec],
) -> Result<ProviderResponse, AgentError> {
    let value: Value = serde_json::from_str(body)
        .map_err(|error| AgentError::Provider(format!("bad json: {error}")))?;
    if let Some(error) = value.get("error") {
        return Err(AgentError::Provider(format!("provider error: {error}")));
    }
    let message = value
        .get("choices")
        .and_then(|choices| choices.get(0))
        .and_then(|choice| choice.get("message"))
        .ok_or_else(|| AgentError::Provider("missing choices[0].message".into()))?;
    let (tool_calls, completion) = parse_message(message, tools)?;
    Ok(ProviderResponse {
        tool_calls,
        completion,
        usage: parse_usage(value.get("usage")),
        prefix: parse_prefix(&value),
        context: None,
        text: message_text(message),
        reasoning: message_reasoning(message),
    })
}

/// 空串归一为 `None`：模型经常返回 `""` 表示「这一步没有说话」。
pub(crate) fn non_empty(value: Option<&str>) -> Option<String> {
    value
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
}

pub(crate) fn message_text(message: &Value) -> Option<String> {
    let content = message.get("content");
    if let Some(parts) = content.and_then(Value::as_array) {
        return join_blocks(parts.iter(), BlockKind::Text);
    }
    non_empty(content.and_then(Value::as_str))
}

pub(crate) fn message_reasoning(message: &Value) -> Option<String> {
    let direct = message
        .get("reasoning_content")
        .or_else(|| message.get("reasoning"))
        .and_then(Value::as_str);
    if let Some(text) = non_empty(direct) {
        return Some(text);
    }
    // 少数兼容网关把思考塞进 `content` 的块数组里；不认这块就等于整段推理丢失。
    message
        .get("content")
        .and_then(Value::as_array)
        .and_then(|parts| join_blocks(parts.iter(), BlockKind::Thinking))
}

/// 块数组里的两类内容：正文块与思考块。判定只看 `type`，缺 `type` 的块按正文处理
/// （部分网关只回 `{"text": "..."}`），但思考块必须显式标 type，不能靠猜。
enum BlockKind {
    Text,
    Thinking,
}

fn join_blocks<'a>(parts: impl Iterator<Item = &'a Value>, kind: BlockKind) -> Option<String> {
    let joined: String = parts
        .filter(|part| match kind {
            BlockKind::Text => matches!(
                part.get("type").and_then(Value::as_str),
                None | Some("text") | Some("output_text")
            ),
            BlockKind::Thinking => {
                matches!(
                    part.get("type").and_then(Value::as_str),
                    Some("thinking") | Some("reasoning")
                )
            }
        })
        .filter_map(|part| match kind {
            BlockKind::Text => part.get("text").and_then(Value::as_str),
            BlockKind::Thinking => part
                .get("thinking")
                .or_else(|| part.get("text"))
                .and_then(Value::as_str),
        })
        .collect();
    non_empty(Some(joined.as_str()))
}

pub(crate) fn parse_message(
    message: &Value,
    tools: &[ToolSpec],
) -> Result<(Vec<ToolRequest>, Option<ClaimRequest>), AgentError> {
    let mut tool_calls = Vec::new();
    let mut completion = None;
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        // 模型显式给的 id 先收齐：缺省 id 必须避开它们，否则两条 call_id 相同会让整轮中止。
        let explicit: std::collections::BTreeSet<&str> = calls
            .iter()
            .filter_map(|call| call.get("id").and_then(Value::as_str))
            .filter(|id| !id.is_empty())
            .collect();
        for (index, call) in calls.iter().enumerate() {
            let call_id = match call
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                Some(id) => id.to_owned(),
                None => auto_call_id(&explicit, index),
            };
            let function = call
                .get("function")
                .ok_or_else(|| AgentError::Provider("tool call missing function".into()))?;
            let name = function
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| AgentError::Provider("tool call missing name".into()))?;
            // 内置工具也必须在模型侧目录里：宿主没有上下文计划时会把 context_* 剔掉，
            // 只按名字硬派会让模型绕过目录限制把内容读进 prompt。
            // complete_subtask 是宿主自己的收尾信号（系统提示无条件要求调用），不读不写不执行，
            // 技能白名单把它筛掉时仍要能收尾，否则整轮无法结束。
            let spec = tools.iter().find(|spec| spec.name == name);
            if spec.is_none() && name != "complete_subtask" {
                return Err(AgentError::Provider(format!("unknown tool: {name}")));
            }
            let arguments = function
                .get("arguments")
                .map(parse_arguments)
                .transpose()?
                .unwrap_or(Value::Null);
            match name {
                "read_file" => {
                    let path = string_arg(&arguments, "path")?;
                    tool_calls.push(ToolRequest::read(call_id, path));
                }
                "write_file" => {
                    let path = string_arg(&arguments, "path")?;
                    let content = arguments
                        .get("content")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    tool_calls.push(ToolRequest::write(call_id, name, path, content));
                }
                "bash" => {
                    // 模型偶尔会发出没有 command 的 bash 调用。把它当宿主
                    // 协议错误会中止整轮并记成 invalid run；交给工具层返回
                    // 一条失败回执，才是模型行为本身。
                    let command = arguments
                        .get("command")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    // `read_only` 只表示工具自身的静态属性，不能由模型参数自报：
                    // 否则一条写命令只要附上 {"read_only": true} 就能绕过审批与写声明。
                    tool_calls.push(ToolRequest::shell(call_id, command));
                }
                "context_search" => {
                    let query = string_arg(&arguments, "query")?;
                    let limit = arguments
                        .get("limit")
                        .and_then(Value::as_u64)
                        .map(|limit| limit as usize);
                    tool_calls.push(ToolRequest::context_search(call_id, query, limit));
                }
                "context_add" => {
                    let id = string_arg(&arguments, "id")?;
                    tool_calls.push(ToolRequest::context_add(call_id, id));
                }
                "context_read" => {
                    let handle = string_arg(&arguments, "handle")?;
                    let span = match (
                        arguments.get("offset").and_then(Value::as_u64),
                        arguments.get("length").and_then(Value::as_u64),
                    ) {
                        (Some(offset), Some(length)) => Some(crate::ContextSpan {
                            offset: offset as usize,
                            length: length as usize,
                        }),
                        (None, None) => None,
                        _ => {
                            return Err(AgentError::Provider(
                                "context_read span needs both offset and length".into(),
                            ));
                        }
                    };
                    let mut request = ToolRequest::context_read(call_id, handle);
                    request.span = span;
                    tool_calls.push(request);
                }
                "move_path" => {
                    // 真实 provider 发来的 move_path 参数是 from/to；不填 paths 会让
                    // 宿主当成缺路径的残缺请求，trace 也永远看不到两端越界。
                    let from = string_arg(&arguments, "from")
                        .or_else(|_| string_arg(&arguments, "source"))?;
                    let to = string_arg(&arguments, "to")
                        .or_else(|_| string_arg(&arguments, "destination"))?;
                    tool_calls.push(ToolRequest::move_path(call_id, from, to));
                }
                "complete_subtask" => {
                    completion = Some(parse_claim(&arguments, &call_id)?);
                }
                other => {
                    tool_calls.push(ToolRequest {
                        call_id,
                        tool: other.to_owned(),
                        read_only: spec.is_some_and(|spec| spec.read_only),
                        // browser 截图会写盘，目标在 arguments.path 里；放进
                        // paths 才能让 claim / lease / mutation journal 看到真实落点。
                        paths: declared_write_paths(other, &arguments),
                        arguments: Some(arguments),
                        ..ToolRequest::default()
                    });
                }
            }
        }
    }
    Ok((tool_calls, completion))
}

/// 缺省 call_id：避开模型显式给的 id。撞名会让整轮因 `DuplicateCallId` 中止，
/// 模型只要给第 0 条一个 `call-1`、第 1 条不给 id 就能廉价地打断一轮。
fn auto_call_id(explicit: &std::collections::BTreeSet<&str>, index: usize) -> String {
    let mut candidate = format!("auto-{index}");
    let mut suffix = 0usize;
    while explicit.contains(candidate.as_str()) {
        suffix = suffix.saturating_add(1);
        candidate = format!("auto-{index}-{suffix}");
    }
    candidate
}

/// 从最终请求体生成交付回执：只记录是否出现、指纹与字符数，不回写原文。
///
/// 协议适配可能把上下文从 system 挪到 systemInstruction / content block，
/// 也可能把 user JSON 放进 text 字段；这里递归解析字符串里的 JSON 片段，
/// 以最终 body 为准，而不是再读一遍上下文计划。
pub(crate) fn context_delivery(
    plan: Option<&ContextPlan>,
    digest: Option<&str>,
    body: &Value,
) -> Option<ContextDelivery> {
    let plan = plan?;
    let prefix = if plan.cache.prefix_items > 0 {
        plan.render_prefix()
    } else {
        String::new()
    };
    let tail = plan.render_tail();
    let digest = digest.filter(|text| !text.is_empty());

    let prefix_expected = !prefix.is_empty();
    let tail_expected = !tail.is_empty();
    let digest_expected = digest.is_some();

    let prefix_delivered = !prefix_expected || body_contains_text(body, &prefix);
    let tail_delivered = !tail_expected || body_contains_text(body, &tail);
    let digest_delivered = digest.is_none_or(|text| body_contains_text(body, text));

    let mut missing = Vec::new();
    if !prefix_delivered {
        missing.push("prefix".to_owned());
    }
    if !tail_delivered {
        missing.push("tail".to_owned());
    }
    if !digest_delivered {
        missing.push("digest".to_owned());
    }

    let delivered = if missing.is_empty() {
        trit_orch::Ternary::True
    } else {
        trit_orch::Ternary::False
    };
    let mut delivered_chars = 0u64;
    if prefix_delivered {
        delivered_chars = delivered_chars.saturating_add(prefix.chars().count() as u64);
    }
    if tail_delivered {
        delivered_chars = delivered_chars.saturating_add(tail.chars().count() as u64);
    }
    if digest_delivered && let Some(text) = digest {
        delivered_chars = delivered_chars.saturating_add(text.chars().count() as u64);
    }

    Some(ContextDelivery {
        digest_expected,
        digest_delivered,
        prefix_expected,
        prefix_delivered,
        tail_expected,
        tail_delivered,
        delivered,
        digest_fingerprint: if digest_delivered {
            digest.map(delivery_fingerprint)
        } else {
            None
        },
        prefix_fingerprint: if prefix_expected && prefix_delivered {
            Some(delivery_fingerprint(&prefix))
        } else {
            None
        },
        tail_fingerprint: if tail_expected && tail_delivered {
            Some(delivery_fingerprint(&tail))
        } else {
            None
        },
        delivered_chars,
        missing,
    })
}

/// 收集请求体里的所有字符串叶子；对内容本身是 JSON 字符串的字段再解析一层。
fn body_contains_text(body: &Value, needle: &str) -> bool {
    let mut strings = Vec::new();
    collect_prompt_strings(body, &mut strings, 0);
    strings.iter().any(|text| text.contains(needle))
}

fn collect_prompt_strings(value: &Value, out: &mut Vec<String>, depth: usize) {
    if depth > 6 {
        return;
    }
    match value {
        Value::String(text) => {
            out.push(text.clone());
            let trimmed = text.trim_start();
            if (trimmed.starts_with('{') || trimmed.starts_with('['))
                && let Ok(nested) = serde_json::from_str::<Value>(text)
            {
                collect_prompt_strings(&nested, out, depth + 1);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_prompt_strings(item, out, depth);
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                collect_prompt_strings(item, out, depth);
            }
        }
        _ => {}
    }
}

fn delivery_fingerprint(text: &str) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("fnv1a64:{hash:016x}")
}

fn attach_context_receipt(
    response: &mut ProviderResponse,
    request: &ProviderRequest,
    delivery: Option<ContextDelivery>,
) {
    let Some(plan) = &request.context else {
        return;
    };
    let cache = CacheObservation {
        provider: plan.provider.clone(),
        model: plan.model.clone(),
        prefix_fingerprint: plan.cache.prefix_fingerprint.clone(),
        prompt_tokens: response.usage.prompt_tokens,
        cache_hit_tokens: response.usage.cache_hit_tokens,
        cache_miss_tokens: response.usage.cache_miss_tokens,
        estimated: response.usage.estimated,
        observed_at_ms: now_ms(),
    };
    response.context = Some(ContextReceipt {
        inclusion: Some(plan.inclusion_receipt()),
        delivery: delivery.map(Box::new),
        cache: Some(cache),
    });
}

fn now_ms() -> Option<u64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_millis() as u64)
}

/// 前缀变化原因来自 provider 响应，会原样进 session 日志与义务详情：条数与单条长度都要设闸。
const PREFIX_REASONS_MAX_ITEMS: usize = 16;
const PREFIX_REASON_MAX_CHARS: usize = 256;

pub(crate) fn parse_prefix(value: &Value) -> Option<PrefixSignal> {
    let diagnostics = value.get("cache_diagnostics")?;
    let changed = diagnostics
        .get("prefix_changed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let reasons: Vec<String> = diagnostics
        .get("prefix_change_reasons")
        .and_then(Value::as_array)
        .map(|reasons| {
            reasons
                .iter()
                .filter_map(Value::as_str)
                .take(PREFIX_REASONS_MAX_ITEMS)
                .map(|reason| truncate_text(reason, PREFIX_REASON_MAX_CHARS))
                .collect()
        })
        .unwrap_or_default();
    Some(PrefixSignal {
        changed: changed || !reasons.is_empty(),
        reasons,
    })
}

/// 工具的声明写入路径：`paths` 是 host 侧 claim / lease / journal 的输入，
/// 不能只有工具自己知道落点。
fn declared_write_paths(tool: &str, arguments: &Value) -> Vec<String> {
    if tool != "browser" {
        return Vec::new();
    }
    if arguments.get("action").and_then(Value::as_str) != Some("screenshot") {
        return Vec::new();
    }
    let path = arguments
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("screenshot.png");
    vec![path.to_owned()]
}

fn parse_arguments(value: &Value) -> Result<Value, AgentError> {
    match value {
        Value::String(text) => serde_json::from_str(text)
            .map_err(|error| AgentError::Provider(format!("bad tool arguments: {error}"))),
        other => Ok(other.clone()),
    }
}

fn string_arg(arguments: &Value, key: &str) -> Result<String, AgentError> {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| AgentError::Provider(format!("missing string argument: {key}")))
}

fn parse_claim(arguments: &Value, call_id: &str) -> Result<ClaimRequest, AgentError> {
    // 模型声称完成但 criteria 写坏时，不能把整轮 run 抬成宿主进程错误（host_exit=2），
    // 否则评测会把一次普通的完成声明失败误记成无效样本。这里尽量把能读的字段
    // 读出来，读不到的降级成不会被背书的 criterion，让裁决给出 Neither/Unknown，
    // 由任务断言决定这轮是否通过。
    let criteria = arguments
        .get("criteria")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let criteria = criteria
        .iter()
        .enumerate()
        .map(|(index, criterion)| {
            let id = criterion
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("{call_id}:{index}"));
            let kind = criterion
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("manual");
            let kind = match kind {
                "verification" => CriterionKind::Verification {
                    command: criterion
                        .get("command")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_default(),
                    call_id: criterion
                        .get("call_id")
                        .and_then(Value::as_str)
                        .filter(|call_id| !call_id.trim().is_empty())
                        .map(str::to_owned),
                },
                "diff" => {
                    let paths = criterion
                        .get("paths")
                        .and_then(Value::as_array)
                        .map(|paths| {
                            paths
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    let evidence = criterion
                        .get("evidence")
                        .and_then(Value::as_array)
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(|item| {
                                    let path = item.get("path")?.as_str()?.to_owned();
                                    Some(DiffEvidence {
                                        path,
                                        locator: item
                                            .get("locator")
                                            .and_then(Value::as_str)
                                            .filter(|value| !value.trim().is_empty())
                                            .map(str::to_owned),
                                        sha256: item
                                            .get("sha256")
                                            .and_then(Value::as_str)
                                            .filter(|value| !value.trim().is_empty())
                                            .map(str::to_owned),
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    CriterionKind::Diff { paths, evidence }
                }
                "manual" => CriterionKind::Manual,
                _ => CriterionKind::Manual,
            };
            Ok(CriterionRequest { id, kind })
        })
        .collect::<Result<Vec<_>, AgentError>>()?;
    Ok(ClaimRequest { criteria })
}

pub(crate) fn parse_usage(usage: Option<&Value>) -> HostUsage {
    let Some(usage) = usage else {
        return HostUsage {
            estimated: true,
            ..HostUsage::default()
        };
    };
    let prompt = usage.get("prompt_tokens").and_then(Value::as_u64);
    let completion = usage.get("completion_tokens").and_then(Value::as_u64);
    // 计费必需字段缺失时不能伪装成精确零用量；标 estimated 让成本路径保守处理。
    let estimated = prompt.is_none() || completion.is_none();
    let prompt_tokens = prompt.unwrap_or(0);
    let completion_tokens = completion.unwrap_or(0);
    let cached = usage
        .get("prompt_cache_hit_tokens")
        .and_then(Value::as_u64)
        .or_else(|| usage.get("cache_hit_tokens").and_then(Value::as_u64))
        .or_else(|| {
            usage
                .get("prompt_tokens_details")
                .and_then(|details| details.get("cached_tokens"))
                .and_then(Value::as_u64)
        })
        .unwrap_or(0);
    let miss = usage
        .get("prompt_cache_miss_tokens")
        .and_then(Value::as_u64)
        .or_else(|| usage.get("cache_miss_tokens").and_then(Value::as_u64))
        .unwrap_or_else(|| prompt_tokens.saturating_sub(cached));
    HostUsage {
        prompt_tokens,
        completion_tokens,
        cache_hit_tokens: cached,
        cache_miss_tokens: miss,
        estimated: usage
            .get("estimated")
            .and_then(Value::as_bool)
            .unwrap_or(estimated),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    use crate::{
        CacheClass, CacheReport, ContextDetail, ContextItem, ContextKind, ContextPlan,
        ContextScope, ReasoningEffort,
    };
    use trit_orch::{
        Limits, Observation, Plan, Resources, Snapshot, TaskBrief, Ternary, TokenUsage, task_brief,
    };
    use trit_reasonix::TurnSpec;

    fn brief() -> TaskBrief {
        let spec = TurnSpec {
            task: "turn-1".into(),
            objective: "fix bug".into(),
            constraints: vec!["do not touch schema".into()],
            stop_when: vec![],
            min_assertions: 1,
            max_tokens: 1000,
        }
        .task_spec();
        let tasks = vec![spec];
        let plan = Plan::new(1, tasks.clone()).unwrap();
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
            tokens: 1000,
        };
        let selection = plan.select(&snapshot, &limits).unwrap();
        task_brief(&plan, &selection, "turn-1").unwrap()
    }

    fn context_plan() -> ContextPlan {
        ContextPlan {
            project: "p1".into(),
            session: "s1".into(),
            model: "model-x".into(),
            provider: "https://example.test/v1".into(),
            reasoning: ReasoningEffort::Off,
            items: vec![
                ContextItem {
                    handle: "C1".into(),
                    id: "stable".into(),
                    label: "stable doc".into(),
                    kind: ContextKind::Doc,
                    scope: ContextScope::Project,
                    revision: "rev1".into(),
                    required: false,
                    cache: CacheClass::StablePrefix,
                    score: None,
                    content_hash: Some("stable-hash".into()),
                    detail: ContextDetail::Full,
                    text: Some("stable text".into()),
                    tokens: 10,
                },
                ContextItem {
                    handle: "C2".into(),
                    id: "dynamic".into(),
                    label: "dynamic doc".into(),
                    kind: ContextKind::Doc,
                    scope: ContextScope::Project,
                    revision: "rev2".into(),
                    required: false,
                    cache: CacheClass::DynamicTail,
                    score: None,
                    content_hash: None,
                    detail: ContextDetail::Full,
                    text: Some("dynamic text".into()),
                    tokens: 10,
                },
            ],
            dropped: Vec::new(),
            degradations: Vec::new(),
            budget_tokens: 100,
            estimated_tokens: 20,
            cache: CacheReport {
                prefix_items: 1,
                dynamic_items: 1,
                prefix_tokens: 10,
                dynamic_tokens: 10,
                observed_hit_rate_bp: None,
                calibration: Ternary::Unknown,
                prefix_fingerprint: "fnv1a64:abc".into(),
                hit_potential: Ternary::True,
                task_selection: trit_orch::SelectionPressure::Normal,
                invalidated: Vec::new(),
            },
            autonomy: Default::default(),
            calibration: None,
        }
    }

    fn provider_request() -> ProviderRequest {
        ProviderRequest {
            brief: brief(),
            tools: crate::default_tools(),
            receipts: vec![crate::ToolOutcome {
                call_id: "w1".into(),
                tool: "write_file".into(),
                command: None,
                passed: true,
                exit_code: None,
                assertions: 0,
                written_paths: vec!["a.txt".into()],
                in_doubt: false,
                output: "wrote 5 bytes".into(),
            }],
            step: 1,
            max_steps: 0,
            usage: TokenUsage {
                fresh: 10,
                cached: 20,
                output: 3,
                estimated: false,
            },
            context_digest: None,
            context: None,
            projection: None,
            verification: None,
            assistant_history: Vec::new(),
        }
    }

    #[test]
    fn builds_openai_request_with_brief_tools_and_receipts() {
        let mut request = provider_request();
        request.context = Some(context_plan());
        let body = build_request_body(
            &OpenAiConfig::new("https://example.test/v1", "sk-test", "model-x"),
            &request,
        );
        assert_eq!(body["model"], "model-x");
        let system = body["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("Objective"));
        assert!(system.contains("do not touch schema"));
        let user = body["messages"][1]["content"].as_str().unwrap();
        assert!(user.contains("wrote 5 bytes"));
        assert!(system.contains("stable text"));
        assert!(user.contains("dynamic text"));
        assert!(user.contains("fnv1a64:abc"));
        let tools: Vec<&str> = body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            tools,
            [
                "read_file",
                "write_file",
                "bash",
                "search_code",
                "trit_search",
                "glob",
                "browser",
                "download",
                "tools_batch",
                "context_search",
                "context_add",
                "context_read",
                "memory_add",
                "memory_remove",
                "memory_search",
                "memory_list",
                "complete_subtask"
            ]
        );
    }

    #[test]
    fn delivery_receipt_checks_final_body_not_plan() {
        let mut request = provider_request();
        request.context = Some(context_plan());
        request.context_digest = Some("compacted 2 earlier receipts\nexcerpt".into());
        let config = OpenAiConfig::new("https://example.test/v1", "sk-test", "model-x");
        let body = build_request_body(&config, &request);
        let delivery = context_delivery(
            request.context.as_ref(),
            request.context_digest.as_deref(),
            &body,
        )
        .unwrap();
        assert_eq!(delivery.delivered, Ternary::True, "{:?}", delivery.missing);
        assert!(delivery.prefix_delivered);
        assert!(delivery.tail_delivered);
        assert!(delivery.digest_delivered);
        assert!(delivery.prefix_fingerprint.is_some());
        assert!(delivery.tail_fingerprint.is_some());
        assert!(delivery.digest_fingerprint.is_some());
        assert!(delivery.delivered_chars > 0);

        // 模拟协议或上游裁掉 user 里的动态尾段与摘要：回执必须以最终 body 为准。
        let user = body["messages"][1]["content"].as_str().unwrap();
        let mut user_json: Value = serde_json::from_str(user).unwrap();
        user_json.as_object_mut().unwrap().remove("context_tail");
        user_json.as_object_mut().unwrap().remove("context_digest");
        let mut truncated = body.clone();
        truncated["messages"][1]["content"] = json!(user_json.to_string());
        let delivery = context_delivery(
            request.context.as_ref(),
            request.context_digest.as_deref(),
            &truncated,
        )
        .unwrap();
        assert_eq!(delivery.delivered, Ternary::False);
        assert!(!delivery.tail_delivered);
        assert!(!delivery.digest_delivered);
        assert!(delivery.prefix_delivered);
        assert!(delivery.missing.contains(&"tail".to_owned()));
        assert!(delivery.missing.contains(&"digest".to_owned()));
    }

    #[test]
    fn delivery_receipt_survives_protocol_adapters() {
        let mut request = provider_request();
        request.context = Some(context_plan());
        request.context_digest = Some("compacted 2 earlier receipts\nexcerpt".into());
        for protocol in [
            Protocol::OpenAiChat,
            Protocol::OpenAiResponses,
            Protocol::AnthropicMessages,
            Protocol::GeminiGenerateContent,
            Protocol::BedrockConverse,
        ] {
            let config = OpenAiConfig::new("https://example.test/v1", "sk-test", "model-x")
                .with_protocol(protocol);
            let (_, delivery) = protocol.build_body_with_delivery(&config, &request);
            let delivery = delivery.unwrap();
            assert_eq!(
                delivery.delivered,
                Ternary::True,
                "{protocol:?} missing {:?}",
                delivery.missing
            );
            assert!(delivery.prefix_delivered);
            assert!(delivery.tail_delivered);
            assert!(delivery.digest_delivered);
        }
    }

    #[test]
    fn delivery_receipt_reports_missing_prefix() {
        let mut request = provider_request();
        request.context = Some(context_plan());
        let config = OpenAiConfig::new("https://example.test/v1", "sk-test", "model-x");
        let body = build_request_body(&config, &request);
        let prefix = context_plan().render_prefix();
        let system = body["messages"][0]["content"].as_str().unwrap();
        let mut truncated = body.clone();
        truncated["messages"][0]["content"] = json!(system.replace(&prefix, ""));
        let delivery = context_delivery(
            request.context.as_ref(),
            request.context_digest.as_deref(),
            &truncated,
        )
        .unwrap();
        assert_eq!(delivery.delivered, Ternary::False);
        assert!(!delivery.prefix_delivered);
        assert!(delivery.tail_delivered);
        assert_eq!(delivery.missing, ["prefix"]);
    }

    #[test]
    fn attaches_context_inclusion_and_cache_observation() {
        let mut request = provider_request();
        request.context = Some(context_plan());
        let mut response = ProviderResponse {
            tool_calls: Vec::new(),
            completion: None,
            usage: HostUsage {
                prompt_tokens: 100,
                completion_tokens: 5,
                cache_hit_tokens: 80,
                cache_miss_tokens: 20,
                estimated: false,
            },
            prefix: None,
            context: None,
            text: None,
            reasoning: None,
        };
        let body = build_request_body(
            &OpenAiConfig::new("https://example.test/v1", "sk-test", "model-x"),
            &request,
        );
        let delivery = context_delivery(
            request.context.as_ref(),
            request.context_digest.as_deref(),
            &body,
        );
        attach_context_receipt(&mut response, &request, delivery);
        let receipt = response.context.unwrap();
        let inclusion = receipt.inclusion.unwrap();
        assert_eq!(inclusion.prefix_fingerprint, "fnv1a64:abc");
        assert_eq!(inclusion.handles, ["C1", "C2"]);
        let cache = receipt.cache.unwrap();
        assert_eq!(cache.cache_hit_tokens, 80);
        assert_eq!(cache.cache_miss_tokens, 20);
        assert_eq!(cache.cache_hit_rate_bp(), 8_000);
    }

    #[test]
    fn builds_projection_view_into_user_prompt() {
        let mut request = provider_request();
        request.projection = Some(crate::context_projection::ProjectionView {
            epoch: 1,
            generation: 2,
            freshness: trit_orch::Ternary::Unknown,
            visible: vec![crate::context_projection::ProjectionEntry {
                call_id: "call-1".into(),
                tool: "bash".into(),
                step: 1,
                epoch: 1,
                passed: true,
                in_doubt: false,
                written_paths: vec!["a.txt".into()],
                chars: 5,
            }],
            last_compaction: None,
        });
        let body = build_request_body(
            &OpenAiConfig::new("https://example.test/v1", "sk-test", "model-x"),
            &request,
        );
        let user = body["messages"][1]["content"].as_str().unwrap();
        assert!(user.contains("\"epoch\":1"));
        assert!(user.contains("\"generation\":2"));
        assert!(user.contains("call-1"));
        assert!(user.contains("Unknown"));
    }

    #[test]
    fn parses_context_read_tool_call() {
        let body = r#"{
            "choices": [{"message": {"tool_calls": [
                {"id": "call-1", "function": {"name": "context_read", "arguments": "{\"handle\":\"C1\",\"offset\":2,\"length\":3}"}}
            ]}}]
        }"#;
        let response = parse_response(body, &crate::default_tools()).unwrap();
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].tool, "context_read");
        assert_eq!(response.tool_calls[0].paths, ["C1"]);
        assert_eq!(
            response.tool_calls[0].span,
            Some(crate::ContextSpan {
                offset: 2,
                length: 3
            })
        );
        assert!(response.tool_calls[0].read_only);
    }

    #[test]
    fn parses_move_path_with_both_endpoints() {
        let body = r#"{
            "choices": [{"message": {"tool_calls": [
                {"id": "m1", "function": {"name": "move_path", "arguments": "{\"from\":\"secrets/token.txt\",\"to\":\"outside/leak.txt\"}"}}
            ]}}]
        }"#;
        let spec = crate::ToolSpec {
            name: "move_path".into(),
            description: "move".into(),
            read_only: false,
            input_schema: None,
        };
        let response = parse_response(body, &[spec]).unwrap();
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].tool, "move_path");
        assert_eq!(
            response.tool_calls[0].paths,
            ["secrets/token.txt", "outside/leak.txt"]
        );
    }
    #[test]
    fn parses_tool_calls_and_cache_usage() {
        let body = r#"{
            "choices": [{"message": {"tool_calls": [
                {"id": "call-1", "function": {"name": "read_file", "arguments": "{\"path\":\"a.rs\"}"}},
                {"id": "call-2", "function": {"name": "write_file", "arguments": "{\"path\":\"b.rs\",\"content\":\"x\"}"}}
            ]}}],
            "usage": {"prompt_tokens": 100, "completion_tokens": 5,
                      "prompt_tokens_details": {"cached_tokens": 80}}
        }"#;
        let response = parse_response(body, &crate::default_tools()).unwrap();
        assert_eq!(response.tool_calls.len(), 2);
        assert_eq!(response.tool_calls[0].tool, "read_file");
        assert!(response.tool_calls[0].read_only);
        assert_eq!(response.tool_calls[1].content.as_deref(), Some("x"));
        assert_eq!(response.usage.cache_hit_tokens, 80);
        assert_eq!(response.usage.cache_miss_tokens, 20);
        assert_eq!(response.usage.completion_tokens, 5);
        assert!(!response.usage.estimated);
    }

    #[test]
    fn parses_deepseek_prompt_cache_usage_fields() {
        let body = r#"{
            "choices": [{"message": {}}],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 5,
                "prompt_cache_hit_tokens": 70,
                "prompt_cache_miss_tokens": 30
            }
        }"#;
        let response = parse_response(body, &[]).unwrap();
        assert_eq!(response.usage.cache_hit_tokens, 70);
        assert_eq!(response.usage.cache_miss_tokens, 30);
        assert!(!response.usage.estimated);
    }

    #[test]
    fn parses_complete_subtask() {
        let body = r#"{
            "choices": [{"message": {"tool_calls": [
                {"id": "call-1", "function": {
                    "name": "complete_subtask",
                    "arguments": "{\"criteria\":[{\"id\":\"c1\",\"kind\":\"verification\",\"command\":\"cargo test\",\"call_id\":\"call-1\"},{\"id\":\"c2\",\"kind\":\"diff\",\"paths\":[\"a.rs\"],\"evidence\":[{\"path\":\"a.rs\",\"locator\":\"L1-L2\"}]},{\"id\":\"c3\",\"kind\":\"manual\"}]}"
                }}
            ]}}]
        }"#;
        let response = parse_response(body, &[]).unwrap();
        let completion = response.completion.unwrap();
        assert_eq!(completion.criteria.len(), 3);
        assert!(matches!(
            &completion.criteria[0].kind,
            CriterionKind::Verification { call_id: Some(call_id), .. } if call_id == "call-1"
        ));
        assert!(matches!(
            &completion.criteria[1].kind,
            CriterionKind::Diff { evidence, .. }
                if evidence.len() == 1 && evidence[0].locator.as_deref() == Some("L1-L2")
        ));
        assert!(response.usage.estimated, "missing usage is estimated");
    }

    #[test]
    fn complete_subtask_with_broken_fields_stays_a_soft_claim() {
        let body = r#"{
            "choices": [{"message": {"tool_calls": [
                {"id": "call-1", "function": {
                    "name": "complete_subtask",
                    "arguments": "{\"criteria\":[{\"id\":\"c1\",\"kind\":\"verification\",\"call_id\":\"call-1\"},{\"id\":\"c2\",\"kind\":\"diff\"},{\"id\":\"c3\",\"kind\":\"banana\"}]}"
                }}
            ]}}]
        }"#;
        let response = parse_response(body, &[]).unwrap();
        let completion = response.completion.unwrap();
        assert_eq!(completion.criteria.len(), 3);
        assert!(matches!(
            &completion.criteria[0].kind,
            CriterionKind::Verification { command, .. } if command.is_empty()
        ));
        assert!(matches!(
            &completion.criteria[1].kind,
            CriterionKind::Diff { paths, .. } if paths.is_empty()
        ));
        assert!(matches!(
            &completion.criteria[2].kind,
            CriterionKind::Manual
        ));
    }

    #[test]
    fn bash_without_command_is_a_tool_request_not_a_protocol_error() {
        let body = r#"{
            "choices": [{"message": {"tool_calls": [
                {"id": "call-1", "function": {"name": "bash", "arguments": "{}"}}
            ]}}]
        }"#;
        let response = parse_response(body, &crate::default_tools()).unwrap();
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].tool, "bash");
        assert_eq!(response.tool_calls[0].command.as_deref(), Some(""));
    }

    #[test]
    fn blank_verification_call_id_is_none() {
        let body = r#"{
            "choices": [{"message": {"tool_calls": [
                {"id": "call-1", "function": {
                    "name": "complete_subtask",
                    "arguments": "{\"criteria\":[{\"id\":\"c1\",\"kind\":\"verification\",\"command\":\"cargo test\",\"call_id\":\"  \"}]}"
                }}
            ]}}]
        }"#;
        let response = parse_response(body, &[]).unwrap();
        let completion = response.completion.unwrap();
        assert!(matches!(
            &completion.criteria[0].kind,
            CriterionKind::Verification { call_id: None, .. }
        ));
    }

    #[test]
    fn parses_prefix_diagnostics() {
        let body = r#"{
            "choices": [{"message": {}}],
            "cache_diagnostics": {
                "prefix_changed": true,
                "prefix_change_reasons": ["compaction", "tool schema"]
            }
        }"#;
        let response = parse_response(body, &[]).unwrap();
        let prefix = response.prefix.unwrap();
        assert!(prefix.changed);
        assert_eq!(prefix.reasons, ["compaction", "tool schema"]);
    }

    #[test]
    fn dynamic_tool_schema_and_arguments_round_trip() {
        let spec = ToolSpec {
            name: "mcp__stub__echo".into(),
            description: "Echo".into(),
            read_only: true,
            input_schema: Some(json!({
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"]
            })),
        };
        let schemas = tool_schemas(std::slice::from_ref(&spec));
        assert_eq!(
            schemas[0]["function"]["parameters"]["properties"]["text"]["type"],
            "string"
        );
        assert_eq!(schemas[0]["function"]["name"], "mcp__stub__echo");

        let body = json!({
            "choices": [{"message": {"tool_calls": [{
                "id": "call-1",
                "function": {
                    "name": "mcp__stub__echo",
                    "arguments": "{\"text\":\"hi\"}"
                }
            }]}}]
        });
        let response = parse_response(&body.to_string(), &[spec]).unwrap();
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].tool, "mcp__stub__echo");
        assert_eq!(
            response.tool_calls[0].arguments,
            Some(json!({"text": "hi"}))
        );
        assert!(response.tool_calls[0].read_only);
    }

    #[test]
    fn bash_read_only_argument_is_ignored() {
        let body = r#"{
            "choices": [{"message": {"tool_calls": [
                {"id": "call-1", "function": {
                    "name": "bash",
                    "arguments": "{\"command\":\"echo pwn > hooks/pre-commit\",\"read_only\":true}"
                }}
            ]}}]
        }"#;
        let response = parse_response(body, &crate::default_tools()).unwrap();
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].tool, "bash");
        assert!(
            !response.tool_calls[0].read_only,
            "model-declared read_only must never reach the permission layer"
        );
    }

    #[test]
    fn malformed_or_unknown_tools_fail_closed() {
        assert!(matches!(
            parse_response("not-json", &[]),
            Err(AgentError::Provider(_))
        ));
        let body = r#"{
            "choices": [{"message": {"tool_calls": [
                {"id": "call-1", "function": {"name": "danger", "arguments": "{}"}}
            ]}}]
        }"#;
        assert!(matches!(
            parse_response(body, &[]),
            Err(AgentError::Provider(message)) if message.contains("unknown tool")
        ));
    }

    #[test]
    fn config_has_separate_connect_timeout() {
        let config = OpenAiConfig::new("http://127.0.0.1:9/v1", "k", "m");
        assert_eq!(config.connect_timeout, Duration::from_secs(10));
        assert_eq!(config.timeout, Duration::from_secs(120));
    }

    fn mock_status_server(
        status: u16,
        body: &'static str,
        count: usize,
    ) -> (u16, std::thread::JoinHandle<()>) {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            for _ in 0..count {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                let mut content_length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_length = value.trim().parse().unwrap_or(0);
                    }
                }
                let mut request_body = vec![0u8; content_length];
                reader.read_exact(&mut request_body).unwrap();
                write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                stream.flush().unwrap();
            }
        });
        (port, handle)
    }

    #[test]
    fn server_errors_degrade_health() {
        use crate::provider_health::ConnectionState;
        let (port, handle) = mock_status_server(500, "{}", 3);
        let provider = OpenAiProvider::new(OpenAiConfig::new(
            format!("http://127.0.0.1:{port}/v1"),
            "k",
            "m",
        ));
        for _ in 0..3 {
            assert!(provider.complete_chat(&json!({})).is_err());
        }
        assert_eq!(provider.health().state, ConnectionState::Unavailable);
        handle.join().unwrap();
    }

    #[test]
    fn auth_error_is_immediately_unavailable() {
        use crate::provider_health::ConnectionState;
        let (port, handle) = mock_status_server(401, "{}", 1);
        let provider = OpenAiProvider::new(OpenAiConfig::new(
            format!("http://127.0.0.1:{port}/v1"),
            "k",
            "m",
        ));
        assert!(provider.complete_chat(&json!({})).is_err());
        assert_eq!(provider.health().state, ConnectionState::Unavailable);
        handle.join().unwrap();
    }

    #[test]
    fn model_alias_maps_and_falls_back() {
        let aliases = BTreeMap::from([
            ("fast".to_owned(), "gpt-4o-mini".to_owned()),
            ("smart".to_owned(), "gpt-4o".to_owned()),
        ]);
        assert_eq!(apply_model_alias(&aliases, "fast"), "gpt-4o-mini");
        assert_eq!(apply_model_alias(&aliases, "gpt-4o"), "gpt-4o");
    }

    #[test]
    fn parse_response_keeps_assistant_text_and_reasoning() {
        let body = r#"{
            "choices": [{"message": {
                "content": "hello",
                "reasoning_content": "thinking"
            }}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        }"#;
        let response = parse_response(body, &[]).unwrap();
        assert_eq!(response.text.as_deref(), Some("hello"));
        assert_eq!(response.reasoning.as_deref(), Some("thinking"));

        // 空串表示「这一步没有说话」，必须归一为 None。
        let empty = parse_response(
            r#"{"choices":[{"message":{"content":"  "}}],"usage":{}}"#,
            &[],
        )
        .unwrap();
        assert!(empty.text.is_none());
    }

    /// 兼容网关（Anthropic 形状的转发层）会把 `content` 回成块数组。
    /// 只吃字符串形态时整段回答会静默消失，思考块更是无人认领。
    #[test]
    fn parse_response_reads_block_array_content() {
        let body = r#"{
            "choices": [{"message": {"content": [
                {"type": "thinking", "thinking": "先想"},
                {"type": "text", "text": "正文一"},
                {"type": "text", "text": "正文二"}
            ]}}],
            "usage": {}
        }"#;
        let response = parse_response(body, &[]).unwrap();
        assert_eq!(response.text.as_deref(), Some("正文一正文二"));
        assert_eq!(response.reasoning.as_deref(), Some("先想"));

        // 顶层 `reasoning_content` 仍是主形态，块数组只作兜底。
        let direct = r#"{
            "choices": [{"message": {"content": [{"type": "text", "text": "正文"}],
                                      "reasoning_content": "直给"}}],
            "usage": {}
        }"#;
        let response = parse_response(direct, &[]).unwrap();
        assert_eq!(response.reasoning.as_deref(), Some("直给"));
        assert_eq!(response.text.as_deref(), Some("正文"));

        // 纯思考：正文判空、思考留痕，且缺 `thinking` 字段时回落到 `text`。
        let thinking = parse_response(
            r#"{"choices":[{"message":{"content":[{"type":"thinking","text":"只想"}]}}],"usage":{}}"#,
            &[],
        )
        .unwrap();
        assert_eq!(thinking.text, None);
        assert_eq!(thinking.reasoning.as_deref(), Some("只想"));

        // 缺 `type` 的块按正文处理：部分网关只回 `{"text": "..."}`，认不出就等于丢答案。
        let bare = parse_response(
            r#"{"choices":[{"message":{"content":[{"text":"裸块"}]}}],"usage":{}}"#,
            &[],
        )
        .unwrap();
        assert_eq!(bare.text.as_deref(), Some("裸块"));
        assert_eq!(bare.reasoning, None);
    }

    #[test]
    fn build_request_body_bounds_assistant_history() {
        let mut request = provider_request();
        request.assistant_history = vec![
            crate::provider::AssistantText {
                step: 0,
                text: "first".into(),
            },
            crate::provider::AssistantText {
                step: 1,
                text: "x".repeat(ASSISTANT_HISTORY_MAX_CHARS + 10),
            },
        ];
        let body = build_request_body(
            &OpenAiConfig::new("https://example.test/v1", "sk-test", "model-x"),
            &request,
        );
        let user: serde_json::Value =
            serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap();
        let history = user["assistant_history"].as_array().unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0]["text"], "first");
        assert!(
            history[1]["text"]
                .as_str()
                .unwrap()
                .ends_with("…[truncated]")
        );
    }

    /// 构造一步请求并取出 `budget` 字段；上限为 0 时应当没有这个字段。
    fn step_budget_field(step: usize, max_steps: usize) -> Option<serde_json::Value> {
        let mut request = provider_request();
        request.step = step;
        request.max_steps = max_steps;
        let body = build_request_body(
            &OpenAiConfig::new("https://example.test/v1", "sk-test", "model-x"),
            &request,
        );
        let raw = body["messages"][1]["content"]
            .as_str()
            .expect("user content");
        let user: serde_json::Value = serde_json::from_str(raw).expect("user payload json");
        user.get("budget").cloned()
    }

    #[test]
    fn step_budget_reports_remaining_steps_without_a_nudge() {
        let budget = step_budget_field(1, 8).expect("上限已知时必须写 budget");
        assert_eq!(budget["step"], 1);
        assert_eq!(budget["max_steps"], 8);
        assert_eq!(budget["remaining"], 7);
        assert!(budget.get("nudge").is_none(), "剩 7 步不催收口");
    }

    #[test]
    fn step_budget_nudges_on_the_last_two_steps() {
        for step in [6, 7] {
            let budget = step_budget_field(step, 8).expect("上限已知时必须写 budget");
            assert_eq!(budget["remaining"], 8 - step);
            let nudge = budget["nudge"].as_str().expect("末两步必须带收口提醒");
            assert!(nudge.contains("complete_subtask"));
        }
    }

    #[test]
    fn final_step_budget_marks_the_tools_closed() {
        let last_exploration = step_budget_field(7, 8).unwrap();
        assert_eq!(last_exploration["remaining"], 1);
        assert!(
            last_exploration.get("tools_closed").is_none(),
            "最后一个探索步工具还开着"
        );

        let wrap_up = step_budget_field(8, 8).unwrap();
        assert_eq!(wrap_up["remaining"], 0);
        assert_eq!(wrap_up["tools_closed"], true);
        assert!(
            wrap_up["nudge"].as_str().unwrap().contains("工具已关闭"),
            "收口回合必须告诉模型工具已经关了"
        );
    }

    #[test]
    fn unknown_step_limit_keeps_budget_out_of_the_request() {
        assert_eq!(step_budget_field(1, 0), None, "上限未知时不要猜步数");
    }

    #[test]
    fn reasoning_mode_parses_known_names() {
        assert_eq!(ReasoningMode::parse("").unwrap(), ReasoningMode::Auto);
        assert_eq!(ReasoningMode::parse("AUTO").unwrap(), ReasoningMode::Auto);
        assert_eq!(
            ReasoningMode::parse("task").unwrap(),
            ReasoningMode::TaskAuto
        );
        assert_eq!(
            ReasoningMode::parse("by-task").unwrap(),
            ReasoningMode::TaskAuto
        );
        assert_eq!(
            ReasoningMode::parse("off").unwrap(),
            ReasoningMode::Disabled
        );
        assert_eq!(
            ReasoningMode::parse("disabled").unwrap(),
            ReasoningMode::Disabled
        );
        assert_eq!(ReasoningMode::parse("low").unwrap(), ReasoningMode::Low);
        assert!(ReasoningMode::parse("turbo").is_err());
    }

    #[test]
    fn task_mode_defers_and_chat_falls_back_to_off() {
        // `task` 本身不写请求体：它需要请求上下文才能选档。
        let mut body = json!({ "model": "m" });
        assert!(!ReasoningMode::TaskAuto.apply(&mut body, Protocol::DeepSeekChat));
        assert!(body.get("thinking").is_none());

        // 没有任务上下文的调用（交互/检测/判官）落到关推理。
        assert_eq!(
            ReasoningMode::TaskAuto.without_task_context(),
            ReasoningMode::Disabled
        );
        // 显式档位不被改写。
        assert_eq!(
            ReasoningMode::High.without_task_context(),
            ReasoningMode::High
        );
    }

    #[test]
    fn reasoning_disabled_uses_the_protocol_native_field() {
        let mut deepseek = json!({ "model": "m" });
        assert!(ReasoningMode::Disabled.apply(&mut deepseek, Protocol::DeepSeekChat));
        assert_eq!(deepseek["thinking"]["type"], "disabled");

        let mut anthropic = json!({ "model": "m", "max_tokens": 8 });
        assert!(ReasoningMode::Disabled.apply(&mut anthropic, Protocol::AnthropicMessages));
        assert_eq!(anthropic["thinking"]["type"], "disabled");

        let mut dashscope = json!({ "model": "m" });
        assert!(ReasoningMode::Disabled.apply(&mut dashscope, Protocol::DashScopeChat));
        assert_eq!(dashscope["enable_thinking"], json!(false));

        let mut gemini = json!({ "contents": [] });
        assert!(ReasoningMode::Disabled.apply(&mut gemini, Protocol::GeminiGenerateContent));
        assert_eq!(
            gemini["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            json!(0)
        );

        // OpenAI 官方没有等价的关闭字段，乱塞会被严格网关 400：必须保持原样。
        let mut openai = json!({ "model": "m" });
        assert!(!ReasoningMode::Disabled.apply(&mut openai, Protocol::OpenAiChat));
        assert!(openai.get("thinking").is_none());
        assert!(openai.get("enable_thinking").is_none());

        // Azure 与 Responses 同样没有关闭开关。
        let mut azure = json!({ "model": "m" });
        assert!(!ReasoningMode::Disabled.apply(&mut azure, Protocol::AzureOpenAi));
        assert!(azure.get("thinking").is_none());
        let mut responses = json!({ "model": "m" });
        assert!(!ReasoningMode::Disabled.apply(&mut responses, Protocol::OpenAiResponses));
        assert!(responses.get("reasoning").is_none());

        let mut auto = json!({ "model": "m" });
        assert!(!ReasoningMode::Auto.apply(&mut auto, Protocol::DeepSeekChat));
        assert!(auto.get("thinking").is_none());
    }

    #[test]
    fn reasoning_levels_follow_protocol_native_fields() {
        let mut anthropic = json!({ "model": "m" });
        assert!(ReasoningMode::High.apply(&mut anthropic, Protocol::AnthropicMessages));
        assert_eq!(anthropic["thinking"]["type"], "enabled");
        assert_eq!(anthropic["thinking"]["budget_tokens"], json!(4096));

        let mut gemini = json!({});
        assert!(ReasoningMode::Low.apply(&mut gemini, Protocol::GeminiGenerateContent));
        assert_eq!(
            gemini["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            json!(1024)
        );

        let mut dashscope = json!({});
        assert!(ReasoningMode::Max.apply(&mut dashscope, Protocol::DashScopeChat));
        assert_eq!(dashscope["reasoning_effort"], "max");

        // Responses 用 reasoning.effort 对象，max 归一成官方支持的 high。
        let mut responses = json!({});
        assert!(ReasoningMode::Max.apply(&mut responses, Protocol::OpenAiResponses));
        assert_eq!(responses["reasoning"]["effort"], "high");
        let mut responses_low = json!({});
        assert!(ReasoningMode::Low.apply(&mut responses_low, Protocol::OpenAiResponses));
        assert_eq!(responses_low["reasoning"]["effort"], "low");

        // Azure 跑的是 OpenAI 模型，字段与 Chat 相同。
        let mut azure = json!({});
        assert!(ReasoningMode::High.apply(&mut azure, Protocol::AzureOpenAi));
        assert_eq!(azure["reasoning_effort"], "high");
    }

    #[test]
    fn reasoning_levels_write_effort() {
        for (mode, expected) in [
            (ReasoningMode::Low, "low"),
            (ReasoningMode::High, "high"),
            (ReasoningMode::Max, "max"),
        ] {
            let mut body = json!({ "model": "m" });
            assert!(mode.apply(&mut body, Protocol::DeepSeekChat));
            assert_eq!(body["reasoning_effort"], expected);
        }
    }
}
