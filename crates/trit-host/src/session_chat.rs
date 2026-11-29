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
}

/// 一轮对话产物。
#[derive(Debug, Clone, PartialEq)]
pub struct ChatTurnReply {
    pub content: String,
    pub verdicts: Vec<ContextMissItem>,
    pub usage: Option<Value>,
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

/// 组装 chat completions 的 messages：system → 最近的历史 → 本轮输入。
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
}

impl ProviderChatDriver {
    pub fn new(provider: Arc<OpenAiProvider>, detector: DetectorConfig) -> Self {
        Self {
            provider,
            detector,
            max_history: 20,
        }
    }

    pub fn with_max_history(mut self, max_history: usize) -> Self {
        self.max_history = max_history.max(1);
        self
    }
}

impl ChatDriver for ProviderChatDriver {
    fn respond(&self, request: ChatTurnRequest) -> Result<ChatTurnReply, ChatDriverError> {
        let body = json!({
            "model": self.detector.model,
            "temperature": 0.4,
            "messages": build_chat_messages(&request, self.max_history),
        });
        let response = self
            .provider
            .complete_chat(&body)
            .map_err(|error| ChatDriverError::Provider(error.to_string()))?;
        let content = reply_content(&response)?;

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
        })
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
}
