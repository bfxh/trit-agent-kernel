//! Provider 契约：把宿主模型调用与具体 SDK / HTTP 解耦。
//!
//! 这里只有同步、纯数据的接口；真实 OpenAI-compatible 传输层由宿主实现。

use std::collections::VecDeque;
use std::sync::{Arc, OnceLock};

use serde::{Deserialize, Serialize};

use crate::provider_stream::ProviderStreamEvent;

/// 流式事件 sink：把 provider 增量推给宿主。
pub type ProviderStreamSink = Arc<dyn Fn(&ProviderStreamEvent) + Send + Sync>;
use crate::{
    AgentError, ContextPlan, ContextReceipt, Model, PrefixSignal, Proposal, ToolOutcome,
    ToolRequest, TurnContext, VerificationSignal,
};
use trit_orch::{TaskBrief, TokenUsage};
use trit_reasonix::{ClaimRequest, HostUsage};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub read_only: bool,
    /// 动态工具（如 MCP）的 JSON Schema；内置工具为 None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<serde_json::Value>,
}

impl ToolSpec {
    /// 发送给模型前的统一 schema：显式 schema 规范化，内置工具用契约默认值。
    pub fn normalized_input_schema(&self) -> serde_json::Value {
        normalize_tool_schema(&self.name, self.input_schema.as_ref())
    }
}

/// 把工具 schema 规范成模型可接受的根对象。
///
/// - 显式 schema 必须是 JSON object；根 `type` 缺省补 `object`，非 object 回退到
///   空对象（不把数组/字符串当成参数表发出去）。
/// - `properties` 缺失或不是对象时补成 `{}`；`required` 只保留字符串数组。
/// - 没有显式 schema 的内置工具按名字给最小参数契约；未知工具给空对象。
pub fn normalize_tool_schema(name: &str, schema: Option<&serde_json::Value>) -> serde_json::Value {
    let Some(schema) = schema else {
        return fallback_tool_schema(name);
    };
    let Some(object) = schema.as_object() else {
        return empty_object_schema();
    };
    let root_type = object.get("type").and_then(serde_json::Value::as_str);
    if root_type.is_some_and(|kind| kind != "object") {
        return empty_object_schema();
    }
    let mut normalized = object.clone();
    normalized.insert("type".into(), serde_json::json!("object"));
    if !normalized
        .get("properties")
        .is_some_and(serde_json::Value::is_object)
    {
        normalized.insert("properties".into(), serde_json::json!({}));
    }
    let required_valid = normalized.get("required").is_some_and(|required| {
        required
            .as_array()
            .is_some_and(|items| items.iter().all(serde_json::Value::is_string))
    });
    if !required_valid {
        normalized.remove("required");
    }
    serde_json::Value::Object(normalized)
}

fn empty_object_schema() -> serde_json::Value {
    serde_json::json!({"type": "object", "properties": {}})
}

/// 内置工具没有显式 schema 时的最小参数契约。
fn fallback_tool_schema(name: &str) -> serde_json::Value {
    match name {
        "read_file" => serde_json::json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"]
        }),
        "write_file" => serde_json::json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "content": {"type": "string"}
            },
            "required": ["path", "content"]
        }),
        "bash" => serde_json::json!({
            "type": "object",
            "properties": {"command": {"type": "string"}},
            "required": ["command"]
        }),
        "context_search" => serde_json::json!({
            "type": "object",
            "properties": {
                "query": {"type": "string"},
                "limit": {"type": "integer"}
            },
            "required": ["query"]
        }),
        "context_add" => serde_json::json!({
            "type": "object",
            "properties": {"id": {"type": "string"}},
            "required": ["id"]
        }),
        "context_read" => serde_json::json!({
            "type": "object",
            "properties": {
                "handle": {"type": "string"},
                "offset": {"type": "integer"},
                "length": {"type": "integer"}
            },
            "required": ["handle"]
        }),
        "complete_subtask" => serde_json::json!({
            "type": "object",
            "properties": {
                "criteria": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": {"type": "string"},
                            "kind": {
                                "type": "string",
                                "enum": ["verification", "diff", "manual"]
                            },
                            "command": {"type": "string"},
                            "call_id": {"type": "string"},
                            "paths": {
                                "type": "array",
                                "items": {"type": "string"}
                            },
                            "evidence": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "path": {"type": "string"},
                                        "locator": {"type": "string"},
                                        "sha256": {"type": "string"}
                                    },
                                    "required": ["path"]
                                }
                            }
                        },
                        "required": ["id", "kind"]
                    }
                }
            },
            "required": ["criteria"]
        }),
        _ => empty_object_schema(),
    }
}

/// 工具目录的契约检查：空名、重名、非对象 schema。
///
/// 只报告问题，不改目录；调用方（诊断/测试）决定是否失败关闭。
pub fn validate_tool_specs(specs: &[ToolSpec]) -> Vec<String> {
    let mut errors = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for spec in specs {
        if spec.name.trim().is_empty() {
            errors.push("tool with empty name".into());
        }
        if !seen.insert(spec.name.as_str()) {
            errors.push(format!("duplicate tool name: {}", spec.name));
        }
        if let Some(schema) = spec.input_schema.as_ref() {
            let valid = schema.as_object().is_some_and(|object| {
                object
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .is_none_or(|kind| kind == "object")
            });
            if !valid {
                errors.push(format!(
                    "tool {} schema must be a JSON object with root type object",
                    spec.name
                ));
            }
        }
    }
    errors
}

/// 每轮由宿主提供的上下文计划；ProviderModel 不知道 catalog/ACL。
/// 启用后宿主还必须用 `ContextReadTools` 包装 ToolExecutor，否则模型调用
/// `context_read` 时执行器会报 unknown tool。
/// 动态工具目录；ProviderModel 每次提议前重新取一次（MCP list_changed）。
pub trait ToolCatalog: Send + Sync {
    fn tools(&self) -> Vec<ToolSpec>;
}

pub trait ContextPlanner {
    fn plan(
        &mut self,
        brief: &TaskBrief,
        context: &TurnContext,
    ) -> Result<Option<ContextPlan>, AgentError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRequest {
    pub brief: TaskBrief,
    pub tools: Vec<ToolSpec>,
    pub receipts: Vec<ToolOutcome>,
    pub step: usize,
    pub usage: TokenUsage,
    pub context_digest: Option<String>,
    pub context: Option<ContextPlan>,
    pub projection: Option<crate::context_projection::ProjectionView>,
    /// 校验摘要（训练信号）；`None` 表示不注入。
    pub verification: Option<VerificationSignal>,
    /// 之前步骤的助手文本；只做多轮上下文回填，不参与裁决。
    pub assistant_history: Vec<AssistantText>,
}

/// 一步助手文本，用于把「模型之前说过什么」带回下一轮请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssistantText {
    pub step: usize,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderResponse {
    pub tool_calls: Vec<ToolRequest>,
    pub completion: Option<ClaimRequest>,
    pub usage: HostUsage,
    /// 可选：上下文 prefix 变化（Reasonix/宿主诊断）。
    pub prefix: Option<PrefixSignal>,
    /// 可选：本轮 inclusion receipt 与实际 cache hit/miss 对照。
    pub context: Option<ContextReceipt>,
    /// 模型本步的自然语言回复；只做展示与多轮上下文。
    pub text: Option<String>,
    /// 模型的推理内容（部分 provider 提供）；同样只做展示与上下文。
    pub reasoning: Option<String>,
}

pub trait Provider {
    fn complete(&mut self, request: &ProviderRequest) -> Result<ProviderResponse, AgentError>;

    /// 支持流式的 provider 覆盖此方法；默认回退到完整调用，不产生增量。
    ///
    /// 用默认方法而不是运行时特化：`ProviderModel<P>` 的 `Model` 实现只约束
    /// `P: Provider`，Rust 无法在其中判断 `P: StreamingProvider`。
    fn complete_streaming(
        &mut self,
        request: &ProviderRequest,
        _on_event: &mut dyn FnMut(ProviderStreamEvent) -> Result<(), AgentError>,
    ) -> Result<ProviderResponse, AgentError> {
        self.complete(request)
    }
}

pub struct ProviderModel<P> {
    provider: P,
    tools: Vec<ToolSpec>,
    tool_catalog: Option<Arc<dyn ToolCatalog>>,
    context_planner: Option<Box<dyn ContextPlanner>>,
    /// 是否把校验摘要注入模型请求；关闭时既不统计也不提示。
    verification_signals: bool,
    /// 流式事件 sink；配置后 proposal 走 complete_streaming 并转发增量。
    stream_sink: Option<ProviderStreamSink>,
}

impl<P: Provider> ProviderModel<P> {
    pub fn new(provider: P) -> Self {
        Self {
            provider,
            tools: default_tools(),
            tool_catalog: None,
            context_planner: None,
            verification_signals: true,
            stream_sink: None,
        }
    }

    pub fn with_tools(provider: P, tools: Vec<ToolSpec>) -> Self {
        Self {
            provider,
            tools,
            tool_catalog: None,
            context_planner: None,
            verification_signals: true,
            stream_sink: None,
        }
    }

    /// 关闭/开启校验信号（训练信号与重复校验提示）。
    pub fn with_verification_signals(mut self, enabled: bool) -> Self {
        self.verification_signals = enabled;
        self
    }

    pub fn with_tool_catalog(mut self, catalog: Arc<dyn ToolCatalog>) -> Self {
        self.tool_catalog = Some(catalog);
        self
    }

    pub fn with_context_planner(mut self, planner: Box<dyn ContextPlanner>) -> Self {
        self.context_planner = Some(planner);
        self
    }

    /// 配置流式 sink：proposal 走 complete_streaming，增量事件转发给 sink。
    ///
    /// 增量只用于观察，不写入 JSONL；回放以 `Proposal.text` 为准。
    pub fn with_stream_sink(mut self, sink: ProviderStreamSink) -> Self {
        self.stream_sink = Some(sink);
        self
    }

    pub fn provider(&self) -> &P {
        &self.provider
    }
}

impl<P: Provider> Model for ProviderModel<P> {
    fn proposal(
        &mut self,
        brief: &TaskBrief,
        context: &TurnContext,
    ) -> Result<Proposal, AgentError> {
        let plan = match self.context_planner.as_mut() {
            Some(planner) => planner.plan(brief, context)?,
            None => None,
        };
        // 没有上下文计划时不要向模型暴露 context_read：CLI 默认没有 catalog。
        let mut tools = self.tools.clone();
        if let Some(catalog) = &self.tool_catalog {
            tools.extend(catalog.tools());
        }
        let tools = if plan.is_some() {
            tools
        } else {
            tools
                .into_iter()
                .filter(|tool| !tool.name.starts_with("context_"))
                .collect()
        };
        // 只回填有文本的历史步；纯工具步不进 assistant_history。
        let assistant_history: Vec<AssistantText> = context
            .history
            .iter()
            .filter_map(|record| {
                record.text.as_ref().map(|text| AssistantText {
                    step: record.step,
                    text: text.clone(),
                })
            })
            .collect();
        let request = ProviderRequest {
            brief: brief.clone(),
            tools,
            receipts: context.receipts.clone(),
            step: context.step,
            usage: context.usage,
            context_digest: context.digest.clone(),
            context: plan,
            projection: context.projection.clone(),
            verification: self
                .verification_signals
                .then(|| VerificationSignal::from_receipts(&context.receipts))
                .flatten(),
            assistant_history,
        };
        let response = match self.stream_sink.clone() {
            Some(sink) => self.provider.complete_streaming(&request, &mut |event| {
                sink(&event);
                Ok(())
            })?,
            None => self.provider.complete(&request)?,
        };
        Ok(Proposal {
            tool_calls: response.tool_calls,
            completion: response.completion,
            usage: response.usage,
            prefix: response.prefix,
            context_receipt: response.context,
            text: response.text,
            reasoning: response.reasoning,
        })
    }
}

pub fn default_tools() -> Vec<ToolSpec> {
    static TOOLS: OnceLock<Vec<ToolSpec>> = OnceLock::new();
    TOOLS.get_or_init(build_default_tools).clone()
}

fn build_default_tools() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "read_file".into(),
            description: "Read a UTF-8 file inside the workspace.".into(),
            read_only: true,
            input_schema: None,
        },
        ToolSpec {
            name: "write_file".into(),
            description: "Write a UTF-8 file inside the workspace; requires allow-write.".into(),
            read_only: false,
            input_schema: None,
        },
        ToolSpec {
            name: "bash".into(),
            description: "Run a shell command in the workspace; requires allow-shell.".into(),
            read_only: false,
            input_schema: None,
        },
        ToolSpec {
            name: "search_code".into(),
            description:
                "Search workspace text with literal or regex matching; respects .gitignore.".into(),
            read_only: true,
            input_schema: Some(serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "path": {"type": "string"},
                    "glob": {"type": "string"},
                    "regex": {"type": "boolean"},
                    "case_sensitive": {"type": "boolean"},
                    "max_results": {"type": "integer"}
                },
                "required": ["query"]
            })),
        },
        ToolSpec {
            name: "trit_search".into(),
            description: "Ternary text search: '?' is a single-byte wildcard reported as Unknown (Kleene); respects .gitignore.".into(),
            read_only: true,
            input_schema: Some(serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "path": {"type": "string"},
                    "glob": {"type": "string"},
                    "case_sensitive": {"type": "boolean"},
                    "max_results": {"type": "integer"}
                },
                "required": ["query"]
            })),
        },
        ToolSpec {
            name: "glob".into(),
            description: "List workspace files matching a glob pattern.".into(),
            read_only: true,
            input_schema: Some(serde_json::json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string"},
                    "path": {"type": "string"},
                    "max_results": {"type": "integer"}
                },
                "required": ["pattern"]
            })),
        },
        ToolSpec {
            name: "browser".into(),
            description:
                "Drive a headless Chrome/Chromium page via CDP: open, eval, screenshot, close."
                    .into(),
            read_only: false,
            input_schema: Some(serde_json::json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["open", "eval", "screenshot", "tabs", "select", "close_tab", "close"]},
                    "url": {"type": "string"},
                    "expression": {"type": "string"},
                    "path": {"type": "string"},
                    "tab": {"type": "integer"}
                },
                "required": ["action"]
            })),
        },
        ToolSpec {
            name: "download".into(),
            description:
                "Create a download task through the external downloader (FluxDown by default)."
                    .into(),
            read_only: false,
            input_schema: Some(serde_json::json!({
                "type": "object",
                "properties": {"url": {"type": "string"}},
                "required": ["url"]
            })),
        },
        ToolSpec {
            name: "tools_batch".into(),
            description:
                "Run up to 64 read-only tools (read_file/search_code/glob) in one call; returns compact per-call results."
                    .into(),
            read_only: true,
            input_schema: Some(serde_json::json!({
                "type": "object",
                "properties": {
                    "calls": {"type": "array", "items": {"type": "object"}}
                },
                "required": ["calls"]
            })),
        },
        ToolSpec {
            name: "context_search".into(),
            description: "Search the context catalog and return candidate ids/labels.".into(),
            read_only: true,
            input_schema: None,
        },
        ToolSpec {
            name: "context_add".into(),
            description: "Add a searched context ref to the dynamic tail and return its handle."
                .into(),
            read_only: false,
            input_schema: None,
        },
        ToolSpec {
            name: "context_read".into(),
            description: "Expand a context handle (C1, C2, ...) into its full text.".into(),
            read_only: true,
            input_schema: None,
        },
        ToolSpec {
            name: "memory_add".into(),
            description: "Store or update a durable memory entry in .agent/memory/memory.json; requires allow-write. Secret entries are excluded from search unless explicitly allowed.".into(),
            read_only: false,
            input_schema: Some(serde_json::json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string"},
                    "text": {"type": "string"},
                    "tags": {"type": "array", "items": {"type": "string"}},
                    "sensitivity": {"type": "string", "enum": ["public", "internal", "secret"]}
                },
                "required": ["id", "text"]
            })),
        },
        ToolSpec {
            name: "memory_remove".into(),
            description: "Remove a durable memory entry by id; requires allow-write.".into(),
            read_only: false,
            input_schema: Some(serde_json::json!({
                "type": "object",
                "properties": {"id": {"type": "string"}},
                "required": ["id"]
            })),
        },
        ToolSpec {
            name: "memory_search".into(),
            description: "Search durable memory with BM25; Secret entries are excluded unless allow_secret is true.".into(),
            read_only: true,
            input_schema: Some(serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "limit": {"type": "integer"},
                    "allow_secret": {"type": "boolean"}
                },
                "required": ["query"]
            })),
        },
        ToolSpec {
            name: "memory_list".into(),
            description: "List durable memory entries; Secret entries are excluded unless allow_secret is true.".into(),
            read_only: true,
            input_schema: Some(serde_json::json!({
                "type": "object",
                "properties": {"allow_secret": {"type": "boolean"}}
            })),
        },
        ToolSpec {
            name: "complete_subtask".into(),
            description: "Submit a completion claim with criteria backed by tool receipts.".into(),
            read_only: true,
            input_schema: None,
        },
    ]
}

/// 测试/回放用：按顺序返回预置响应，并记录收到的请求。
#[derive(Debug, Clone, Default)]
pub struct ScriptedProvider {
    queue: VecDeque<ProviderResponse>,
    requests: Vec<ProviderRequest>,
}

impl ScriptedProvider {
    pub fn new(responses: Vec<ProviderResponse>) -> Self {
        Self {
            queue: responses.into(),
            requests: Vec::new(),
        }
    }

    pub fn requests(&self) -> &[ProviderRequest] {
        &self.requests
    }
}

impl Provider for ScriptedProvider {
    fn complete(&mut self, request: &ProviderRequest) -> Result<ProviderResponse, AgentError> {
        self.requests.push(request.clone());
        self.queue.pop_front().ok_or(AgentError::ModelExhausted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use trit_orch::Ternary;

    struct Capture {
        requests: Arc<std::sync::Mutex<Vec<Vec<ToolSpec>>>>,
    }

    impl Provider for Capture {
        fn complete(&mut self, request: &ProviderRequest) -> Result<ProviderResponse, AgentError> {
            self.requests.lock().unwrap().push(request.tools.clone());
            Ok(ProviderResponse {
                tool_calls: Vec::new(),
                completion: None,
                usage: HostUsage::default(),
                prefix: None,
                context: None,
                text: None,
                reasoning: None,
            })
        }
    }

    struct Catalog {
        tools: Arc<std::sync::Mutex<Vec<ToolSpec>>>,
    }

    impl ToolCatalog for Catalog {
        fn tools(&self) -> Vec<ToolSpec> {
            self.tools.lock().unwrap().clone()
        }
    }

    fn spec(name: &str) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: name.into(),
            read_only: true,
            input_schema: Some(serde_json::json!({"type": "object"})),
        }
    }

    #[test]
    fn default_tools_include_native_search_schemas() {
        let tools = default_tools();
        let search = tools
            .iter()
            .find(|tool| tool.name == "search_code")
            .expect("search_code");
        assert!(search.read_only);
        assert_eq!(
            search.input_schema.as_ref().unwrap()["properties"]["query"]["type"],
            "string"
        );
        let glob = tools.iter().find(|tool| tool.name == "glob").expect("glob");
        assert!(glob.read_only);
        assert_eq!(
            glob.input_schema.as_ref().unwrap()["required"][0],
            "pattern"
        );
    }

    #[test]
    fn tool_schema_normalization_keeps_root_object_and_required_strings() {
        let normalized = normalize_tool_schema(
            "mcp__stub__echo",
            Some(&serde_json::json!({
                "properties": {"text": {"type": "string"}},
                "required": ["text", 1]
            })),
        );
        assert_eq!(normalized["type"], "object");
        assert_eq!(normalized["properties"]["text"]["type"], "string");
        assert!(
            normalized.get("required").is_none(),
            "非全字符串 required 必须被丢弃: {normalized}"
        );

        let non_object = normalize_tool_schema(
            "bad",
            Some(&serde_json::json!({"type": "array", "items": {"type": "string"}})),
        );
        assert_eq!(non_object["type"], "object");
        assert_eq!(non_object["properties"], serde_json::json!({}));
    }

    #[test]
    fn built_in_schemas_cover_parameterless_and_required_tools() {
        let mut read = ToolSpec {
            name: "read_file".into(),
            description: "read".into(),
            read_only: true,
            input_schema: None,
        };
        assert_eq!(read.normalized_input_schema()["required"][0], "path");

        read.name = "complete_subtask".into();
        let completion = read.normalized_input_schema();
        assert_eq!(completion["required"][0], "criteria");
        assert_eq!(
            completion["properties"]["criteria"]["items"]["properties"]["kind"]["enum"][0],
            "verification"
        );

        read.name = "unknown-tool".into();
        let empty = read.normalized_input_schema();
        assert_eq!(empty["type"], "object");
        assert_eq!(empty["properties"], serde_json::json!({}));
    }

    #[test]
    fn tool_contract_check_flags_empty_duplicate_and_bad_schema() {
        let spec = |name: &str, schema: Option<serde_json::Value>| ToolSpec {
            name: name.into(),
            description: name.into(),
            read_only: true,
            input_schema: schema,
        };
        let errors = validate_tool_specs(&[
            spec("", None),
            spec("dup", None),
            spec("dup", None),
            spec("bad", Some(serde_json::json!({"type": "string"}))),
            spec("ok", Some(serde_json::json!({"type": "object"}))),
        ]);
        assert!(errors.iter().any(|error| error.contains("empty name")));
        assert!(
            errors
                .iter()
                .any(|error| error.contains("duplicate tool name: dup"))
        );
        assert!(errors.iter().any(|error| error.contains("tool bad schema")));
        assert!(!errors.iter().any(|error| error.contains("tool ok")));
    }

    #[test]
    fn tool_catalog_is_refreshed_before_each_proposal() {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let catalog_tools = Arc::new(std::sync::Mutex::new(vec![spec("mcp__stub__echo")]));
        let mut model = ProviderModel::with_tools(
            Capture {
                requests: Arc::clone(&captured),
            },
            default_tools(),
        )
        .with_tool_catalog(Arc::new(Catalog {
            tools: Arc::clone(&catalog_tools),
        }));
        let brief = TaskBrief {
            task: "t".into(),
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
        };
        let context = TurnContext {
            task: "t".into(),
            step: 0,
            usage: TokenUsage::default(),
            receipts: Vec::new(),
            digest: None,
            projection: None,
            history: Vec::new(),
        };
        model.proposal(&brief, &context).unwrap();
        *catalog_tools.lock().unwrap() = vec![spec("mcp__stub__echo"), spec("mcp__stub__echo2")];
        model.proposal(&brief, &context).unwrap();
        *catalog_tools.lock().unwrap() = vec![spec("mcp__stub__other")];
        model.proposal(&brief, &context).unwrap();

        let requests = captured.lock().unwrap();
        let first: Vec<_> = requests[0].iter().map(|tool| tool.name.as_str()).collect();
        let second: Vec<_> = requests[1].iter().map(|tool| tool.name.as_str()).collect();
        let third: Vec<_> = requests[2].iter().map(|tool| tool.name.as_str()).collect();
        assert!(first.contains(&"mcp__stub__echo"));
        assert!(!first.contains(&"mcp__stub__echo2"));
        assert!(second.contains(&"mcp__stub__echo2"));
        assert!(!third.contains(&"mcp__stub__echo"));
        assert!(!third.contains(&"mcp__stub__echo2"));
        assert!(third.contains(&"mcp__stub__other"));
    }
}
