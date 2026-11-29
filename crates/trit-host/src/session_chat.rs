//! 会话驱动层：把 `POST /api/chat` 接到一轮对话与遗漏检测。
//!
//! 交互模型只解释事实、不执行工具；工具回合仍归干活模型与 supervisor。
//! 这一层只做「历史 + 本轮输入 → 回复文本 → 语义检测」，把结果交回传输层落库与推送。

use std::sync::Arc;

use serde_json::{Value, json};

use crate::openai::OpenAiProvider;
use crate::session_detector::{
    DetectorConfig, DetectorItem, DetectorRequest, DetectorRunError, run as run_detector,
};
use crate::session_library::{ChatMessage, ContextMissItem, LibraryRef, MessageRole};

/// 对话调用的默认输出上限：交互模型只解释事实，1024 token 足够。
pub const DEFAULT_CHAT_MAX_TOKENS: u64 = 1024;

/// 一轮对话请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatTurnRequest {
    pub session_id: String,
    pub library: LibraryRef,
    /// 会话已有消息（按时间正序）。
    pub history: Vec<ChatMessage>,
    /// 本轮可用于判定的上下文条目。
    pub items: Vec<DetectorItem>,
    pub content: String,
    /// 干活模型的工具回合事实；交互模型只解释这些事实。
    pub facts: Option<String>,
}

/// 一轮对话产物。
#[derive(Debug, Clone, PartialEq)]
pub struct ChatTurnReply {
    pub content: String,
    pub verdicts: Vec<ContextMissItem>,
    /// 检测器那次调用的 usage（原样透传，供计费与审计）。
    pub usage: Option<Value>,
    /// 对话那次调用的 usage（原样透传）；与 `usage` 分开，避免两次调用互相覆盖。
    pub chat_usage: Option<Value>,
}

/// 驱动失败；传输层据此返回 `chat_failed`，已完成的消息不回滚。
#[derive(Debug, Clone, PartialEq)]
pub enum ChatDriverError {
    Provider(String),
    Detector(DetectorRunError),
}

impl std::fmt::Display for ChatDriverError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Provider(detail) => write!(formatter, "chat provider failed: {detail}"),
            Self::Detector(error) => write!(formatter, "chat detection failed: {error}"),
        }
    }
}

impl std::error::Error for ChatDriverError {}

/// 会话驱动：传输层只依赖这个 trait，具体模型由宿主注入。
pub trait ChatDriver: Send + Sync {
    fn respond(&self, request: ChatTurnRequest) -> Result<ChatTurnReply, ChatDriverError>;
}

/// 交互模型的系统提示：只解释事实，不调工具。
pub fn system_prompt(library: &LibraryRef) -> String {
    format!(
        "你是交互模型。只解释事实与状态，不调用工具、不虚构结果。\
         当前会话主库：{}（{}，版本 {}）。回答保持简短。",
        library.name, library.library_type, library.version
    )
}

/// 组装 chat completions 的 messages：system → 最近的历史 → 事实 → 本轮输入。
///
/// 事实放在历史之后、本轮输入之前：这样 system + 历史是一段稳定前缀，
/// 供应商的前缀缓存不会因为每轮变化的事实而整段失效。
pub fn build_chat_messages(request: &ChatTurnRequest, max_history: usize) -> Vec<Value> {
    let mut messages = vec![json!({
        "role": "system",
        "content": system_prompt(&request.library),
    })];
    let start = request.history.len().saturating_sub(max_history);
    for message in &request.history[start..] {
        messages.push(json!({
            "role": role_name(message.role),
            "content": message.content,
        }));
    }
    if let Some(facts) = request
        .facts
        .as_deref()
        .filter(|facts| !facts.trim().is_empty())
    {
        messages.push(json!({
            "role": "user",
            "content": format!("（系统注入的事实说明，不是用户发言）本轮工具回合事实（只可解释，不可改写）：\n{facts}"),
        }));
    }
    messages.push(json!({ "role": "user", "content": request.content }));
    messages
}

fn role_name(role: MessageRole) -> &'static str {
    match role {
        MessageRole::User => "user",
        MessageRole::Model => "assistant",
        MessageRole::System => "system",
        MessageRole::Tool => "tool",
    }
}

/// 从 provider 响应取回复正文。
pub fn reply_content(response: &Value) -> Result<String, ChatDriverError> {
    response
        .get("choices")
        .and_then(|choices| choices.get(0))
        .and_then(|choice| choice.get("message"))
        .and_then(|message| message.get("content"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| {
            ChatDriverError::Provider("response missing choices[0].message.content".into())
        })
}

/// 基于 OpenAI-compatible provider 的默认驱动。
pub struct ProviderChatDriver {
    provider: Arc<OpenAiProvider>,
    detector: DetectorConfig,
    max_history: usize,
    max_output_tokens: Option<u64>,
}

impl ProviderChatDriver {
    pub fn new(provider: Arc<OpenAiProvider>, detector: DetectorConfig) -> Self {
        Self {
            provider,
            detector,
            max_history: 20,
            max_output_tokens: Some(DEFAULT_CHAT_MAX_TOKENS),
        }
    }

    pub fn with_max_history(mut self, max_history: usize) -> Self {
        self.max_history = max_history.max(1);
        self
    }

    /// 覆盖对话调用的输出上限；`None` 交给网关默认（不封顶）。
    pub fn with_max_output_tokens(mut self, max_output_tokens: Option<u64>) -> Self {
        self.max_output_tokens = max_output_tokens;
        self
    }
}

impl ChatDriver for ProviderChatDriver {
    fn respond(&self, request: ChatTurnRequest) -> Result<ChatTurnReply, ChatDriverError> {
        let mut body = json!({
            "model": self.detector.model,
            "temperature": 0.4,
            "messages": build_chat_messages(&request, self.max_history),
        });
        if let Some(max_tokens) = self.max_output_tokens {
            body["max_tokens"] = json!(max_tokens);
        }
        let response = self
            .provider
            .complete_chat(&body)
            .map_err(|error| ChatDriverError::Provider(error.to_string()))?;
        let content = reply_content(&response)?;
        let chat_usage = response.get("usage").cloned();

        let detector_request = DetectorRequest::new(
            request.session_id.clone(),
            request.library.clone(),
            request.items.clone(),
            content.clone(),
        );
        let outcome = run_detector(&detector_request, &self.detector, |body| {
            self.provider
                .complete_chat(body)
                .map_err(|error| error.to_string())
        })
        .map_err(ChatDriverError::Detector)?;

        Ok(ChatTurnReply {
            content,
            verdicts: outcome.verdicts,
            usage: outcome.usage,
            chat_usage,
        })
    }
}

/// 干活模型的工具回合执行器；产物是可解释的事实，不是最终话术。
pub trait ToolTurnRunner: Send + Sync {
    fn run_turn(&self, objective: &str) -> Result<ToolTurnReport, String>;
}

/// 一轮工具回合的事实摘要。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolTurnReport {
    /// 模型最后一步的自然语言回复；为空时用状态兜底。
    pub text: String,
    pub steps: usize,
    pub completed: bool,
    pub tool_calls: usize,
}

impl ToolTurnReport {
    /// 没有文本时给交互模型一句可解释的状态。
    pub fn facts(&self) -> String {
        if !self.text.trim().is_empty() {
            return self.text.clone();
        }
        format!(
            "完成={}；步数={}；工具调用={}",
            self.completed, self.steps, self.tool_calls
        )
    }
}

/// 双模型组合：先跑工具回合拿事实，再让交互模型解释事实并做检测。
///
/// 工具回合归干活模型，话术与遗漏判定归交互模型；两边只看同一份事实。
pub struct SupervisorChatDriver {
    runner: Arc<dyn ToolTurnRunner>,
    chat: Arc<dyn ChatDriver>,
}

impl SupervisorChatDriver {
    pub fn new(runner: Arc<dyn ToolTurnRunner>, chat: Arc<dyn ChatDriver>) -> Self {
        Self { runner, chat }
    }
}

impl ChatDriver for SupervisorChatDriver {
    fn respond(&self, request: ChatTurnRequest) -> Result<ChatTurnReply, ChatDriverError> {
        let report = self
            .runner
            .run_turn(&request.content)
            .map_err(ChatDriverError::Provider)?;
        let mut inner = request;
        inner.facts = Some(report.facts());
        self.chat.respond(inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_library::{MessageLabel, MessageRole};

    fn library() -> LibraryRef {
        LibraryRef::new("lib-a", "主库 A", "knowledge_base", "1.0")
    }

    fn message(index: usize) -> ChatMessage {
        ChatMessage {
            msg_id: format!("m-{index}"),
            role: if index.is_multiple_of(2) {
                MessageRole::User
            } else {
                MessageRole::Model
            },
            label: if index.is_multiple_of(2) {
                MessageLabel::User
            } else {
                MessageLabel::Model
            },
            content: format!("msg-{index}"),
            ref_item_ids: Vec::new(),
        }
    }

    fn request(history_len: usize) -> ChatTurnRequest {
        ChatTurnRequest {
            session_id: "s1".into(),
            library: library(),
            history: (0..history_len).map(message).collect(),
            items: vec![DetectorItem {
                item_id: "i1".into(),
                title: "不要改 public API".into(),
                excerpt: String::new(),
            }],
            content: "现在怎么办".into(),
            facts: None,
        }
    }

    #[test]
    fn system_prompt_carries_library_identity() {
        let prompt = system_prompt(&library());
        assert!(prompt.contains("主库 A"));
        assert!(prompt.contains("knowledge_base"));
        assert!(prompt.contains("不调用工具"));
    }

    #[test]
    fn messages_start_with_system_and_end_with_user() {
        let messages = build_chat_messages(&request(2), 20);
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[2]["role"], "assistant");
        assert_eq!(messages[3]["role"], "user");
        assert_eq!(messages[3]["content"], "现在怎么办");
    }

    #[test]
    fn history_is_trimmed_to_the_most_recent() {
        let messages = build_chat_messages(&request(10), 2);
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[1]["content"], "msg-8");
        assert_eq!(messages[2]["content"], "msg-9");
    }

    #[test]
    fn reply_content_is_extracted_or_rejected() {
        let response = json!({ "choices": [{ "message": { "content": "好的" } }] });
        assert_eq!(reply_content(&response).unwrap(), "好的");
        assert!(matches!(
            reply_content(&json!({})).unwrap_err(),
            ChatDriverError::Provider(_)
        ));
    }

    #[test]
    fn facts_are_injected_before_the_turn_user_message() {
        let mut request = request(2);
        request.facts = Some("检查结果：12 处通过".into());
        let messages = build_chat_messages(&request, 20);
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[3]["role"], "user");
        assert!(
            messages[3]["content"]
                .as_str()
                .unwrap()
                .contains("检查结果：12 处通过")
        );
        assert_eq!(messages[4]["content"], "现在怎么办");
    }

    #[test]
    fn facts_do_not_break_the_history_prefix() {
        // 历史与 system 必须先成形，facts 只能落在它们之后，否则前缀缓存每轮失效。
        let mut base = request(2);
        base.facts = None;
        let without = build_chat_messages(&base, 20);
        base.facts = Some("每次都不一样的事实".into());
        let with = build_chat_messages(&base, 20);
        assert_eq!(&with[..3], &without[..3]);
    }

    #[test]
    fn blank_facts_are_skipped() {
        let mut request = request(1);
        request.facts = Some("  ".into());
        let messages = build_chat_messages(&request, 20);
        assert_eq!(messages.len(), 3);
    }

    struct FakeRunner {
        report: Result<ToolTurnReport, String>,
        objectives: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl ToolTurnRunner for FakeRunner {
        fn run_turn(&self, objective: &str) -> Result<ToolTurnReport, String> {
            self.objectives.lock().unwrap().push(objective.to_string());
            self.report.clone()
        }
    }

    struct CaptureChat {
        facts: Arc<std::sync::Mutex<Vec<Option<String>>>>,
    }

    impl ChatDriver for CaptureChat {
        fn respond(&self, request: ChatTurnRequest) -> Result<ChatTurnReply, ChatDriverError> {
            self.facts.lock().unwrap().push(request.facts);
            Ok(ChatTurnReply {
                content: "话术".into(),
                verdicts: Vec::new(),
                usage: None,
                chat_usage: None,
            })
        }
    }

    #[test]
    fn supervisor_runs_tool_turn_then_explains_facts() {
        let objectives = Arc::new(std::sync::Mutex::new(Vec::new()));
        let facts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let driver = SupervisorChatDriver::new(
            Arc::new(FakeRunner {
                report: Ok(ToolTurnReport {
                    text: "已改 3 个文件".into(),
                    steps: 2,
                    completed: true,
                    tool_calls: 3,
                }),
                objectives: Arc::clone(&objectives),
            }),
            Arc::new(CaptureChat {
                facts: Arc::clone(&facts),
            }),
        );

        let reply = driver.respond(request(1)).unwrap();
        assert_eq!(reply.content, "话术");
        assert_eq!(*objectives.lock().unwrap(), vec!["现在怎么办"]);
        assert_eq!(
            facts.lock().unwrap().as_slice(),
            &[Some("已改 3 个文件".to_string())]
        );
    }

    #[test]
    fn supervisor_uses_status_when_turn_has_no_text() {
        let facts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let driver = SupervisorChatDriver::new(
            Arc::new(FakeRunner {
                report: Ok(ToolTurnReport {
                    text: String::new(),
                    steps: 4,
                    completed: false,
                    tool_calls: 2,
                }),
                objectives: Arc::new(std::sync::Mutex::new(Vec::new())),
            }),
            Arc::new(CaptureChat {
                facts: Arc::clone(&facts),
            }),
        );

        driver.respond(request(0)).unwrap();
        assert_eq!(
            facts.lock().unwrap()[0].as_deref(),
            Some("完成=false；步数=4；工具调用=2")
        );
    }

    #[test]
    fn supervisor_propagates_runner_failure() {
        let driver = SupervisorChatDriver::new(
            Arc::new(FakeRunner {
                report: Err("openai 502".into()),
                objectives: Arc::new(std::sync::Mutex::new(Vec::new())),
            }),
            Arc::new(CaptureChat {
                facts: Arc::new(std::sync::Mutex::new(Vec::new())),
            }),
        );

        assert!(matches!(
            driver.respond(request(0)).unwrap_err(),
            ChatDriverError::Provider(detail) if detail == "openai 502"
        ));
    }
}
