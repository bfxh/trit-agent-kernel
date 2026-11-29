//! 语义遗漏检测器的后端侧：请求构造、提示词、回复解析与校验。
//!
//! 判定本身由模型完成；这里不做“看起来像不像”的启发式，只负责：
//! 1. 把本轮条目与回复整理成固定请求；
//! 2. 生成要求模型输出 JSON 的提示词；
//! 3. 宽容解析模型回复（允许代码块与前后话术），校验条目 ID、状态与理由长度。
//!
//! 解析失败不阻塞对话：调用方按 `detector_unavailable` 降级，保留上一轮结果。

use serde::{Deserialize, Serialize};

use crate::session_library::{AttendStatus, ContextMissItem, LibraryRef};

/// 单条待判定条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectorItem {
    pub item_id: String,
    pub title: String,
    /// 条目原文节选；为空时只按 `title` 判定。
    pub excerpt: String,
}

/// 一轮检测请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectorRequest {
    pub session_id: String,
    pub library: LibraryRef,
    pub items: Vec<DetectorItem>,
    /// 本轮模型回复全文。
    pub reply: String,
}

impl DetectorRequest {
    pub fn new(
        session_id: impl Into<String>,
        library: LibraryRef,
        items: Vec<DetectorItem>,
        reply: impl Into<String>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            library,
            items,
            reply: reply.into(),
        }
    }
}

/// 解析失败的原因；都按“检测不可用”降级，不用错误结果覆盖旧状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetectorError {
    /// 回复里找不到 JSON 数组。
    NotJson,
    /// JSON 结构不合法。
    InvalidJson(String),
    /// 回复里出现了请求之外的条目 ID。
    UnknownItem(String),
    /// 同一条目出现多次。
    DuplicateItem(String),
    /// 状态不是三值之一。
    BadStatus(String),
}

impl std::fmt::Display for DetectorError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotJson => write!(formatter, "detector reply has no json array"),
            Self::InvalidJson(detail) => write!(formatter, "invalid detector json: {detail}"),
            Self::UnknownItem(id) => write!(formatter, "unknown item id in verdict: {id}"),
            Self::DuplicateItem(id) => write!(formatter, "duplicate verdict for item: {id}"),
            Self::BadStatus(status) => write!(formatter, "bad attend status: {status}"),
        }
    }
}

impl std::error::Error for DetectorError {}

/// 模型输出的单条判定（宽松结构，状态用字符串接收后再校验）。
#[derive(Debug, Deserialize)]
struct RawVerdict {
    item_id: String,
    attend_status: String,
    #[serde(default)]
    reason: String,
}

/// 生成检测提示词：只允许输出 JSON 数组，禁止解释。
pub fn build_prompt(request: &DetectorRequest) -> String {
    let mut items = String::new();
    for item in &request.items {
        items.push_str(&format!(
            "- item_id={} title={} excerpt={}\n",
            item.item_id,
            item.title,
            if item.excerpt.is_empty() {
                "（无）"
            } else {
                item.excerpt.as_str()
            }
        ));
    }
    let library = &request.library;
    format!(
        "你是上下文遗漏检测器。判断模型回复是否覆盖了下面每一条上下文条目。\n\
         会话：{}；主库：{}（{}，版本 {}）。\n\
         待判定条目：\n{}\
         模型回复：\n{}\n\
         只输出一个 JSON 数组，不要解释、不要代码块以外的文字。\
         每项形如 {{\"item_id\":\"...\",\"attend_status\":\"attended|partial|missed\",\"reason\":\"不超过二十字\"}}。\
         条目必须来自上面的 item_id，不得新增或省略。",
        request.session_id,
        library.name,
        library.library_type,
        library.version,
        items,
        request.reply
    )
}

/// 解析模型回复：容忍代码块与前后话术，只取最外层数组。
pub fn parse_verdicts(
    text: &str,
    request: &DetectorRequest,
    max_reason_chars: usize,
) -> Result<Vec<ContextMissItem>, DetectorError> {
    let start = text.find('[').ok_or(DetectorError::NotJson)?;
    let end = text.rfind(']').ok_or(DetectorError::NotJson)?;
    if end < start {
        return Err(DetectorError::NotJson);
    }
    let slice = &text[start..=end];
    let raw: Vec<RawVerdict> = serde_json::from_str(slice)
        .map_err(|error| DetectorError::InvalidJson(error.to_string()))?;

    let allowed: std::collections::HashMap<&str, &DetectorItem> = request
        .items
        .iter()
        .map(|item| (item.item_id.as_str(), item))
        .collect();
    let mut seen = std::collections::HashSet::new();
    let mut verdicts = Vec::with_capacity(raw.len());
    for entry in raw {
        let item = allowed
            .get(entry.item_id.as_str())
            .ok_or_else(|| DetectorError::UnknownItem(entry.item_id.clone()))?;
        if !seen.insert(entry.item_id.clone()) {
            return Err(DetectorError::DuplicateItem(entry.item_id));
        }
        let attend_status = match entry.attend_status.trim() {
            "attended" => AttendStatus::Attended,
            "partial" => AttendStatus::Partial,
            "missed" => AttendStatus::Missed,
            other => return Err(DetectorError::BadStatus(other.to_string())),
        };
        let reason = truncate_reason(&entry.reason, max_reason_chars);
        verdicts.push(ContextMissItem {
            item_id: item.item_id.clone(),
            title: item.title.clone(),
            source_library_id: request.library.id.clone(),
            attend_status,
            reason,
        });
    }
    Ok(verdicts)
}

fn truncate_reason(reason: &str, max_chars: usize) -> String {
    let trimmed = reason.trim();
    if trimmed.is_empty() {
        return "未说明".to_string();
    }
    let count = trimmed.chars().count();
    if count <= max_chars {
        return trimmed.to_string();
    }
    let mut truncated: String = trimmed.chars().take(max_chars).collect();
    truncated.push('…');
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;

    fn library() -> LibraryRef {
        LibraryRef::new("lib-a", "主库 A", "knowledge_base", "1.0")
    }

    fn request() -> DetectorRequest {
        DetectorRequest::new(
            "s1",
            library(),
            vec![
                DetectorItem {
                    item_id: "i1".into(),
                    title: "不要改 public API".into(),
                    excerpt: "public API 必须保持稳定".into(),
                },
                DetectorItem {
                    item_id: "i2".into(),
                    title: "错误码用 snake_case".into(),
                    excerpt: String::new(),
                },
            ],
            "已保持 public API 不变，并统一了错误码。",
        )
    }

    #[test]
    fn prompt_lists_every_item_and_the_reply() {
        let prompt = build_prompt(&request());
        assert!(prompt.contains("item_id=i1"));
        assert!(prompt.contains("item_id=i2"));
        assert!(prompt.contains("主库 A"));
        assert!(prompt.contains("已保持 public API 不变"));
        assert!(prompt.contains("只输出一个 JSON 数组"));
    }

    #[test]
    fn parses_plain_array_with_all_three_statuses() {
        let text = r#"[
            {"item_id":"i1","attend_status":"attended","reason":"回复明确保留了 public API"},
            {"item_id":"i2","attend_status":"partial","reason":"只提了一部分"}
        ]"#;
        let verdicts = parse_verdicts(text, &request(), 20).unwrap();
        assert_eq!(verdicts.len(), 2);
        assert_eq!(verdicts[0].attend_status, AttendStatus::Attended);
        assert_eq!(verdicts[0].source_library_id, "lib-a");
        assert_eq!(verdicts[1].attend_status, AttendStatus::Partial);
    }

    #[test]
    fn tolerates_code_fence_and_surrounding_prose() {
        let text = "检测结果如下：\n```json\n[{\"item_id\":\"i2\",\"attend_status\":\"missed\",\"reason\":\"没有提到错误码\"}]\n```\n以上。";
        let verdicts = parse_verdicts(text, &request(), 20).unwrap();
        assert_eq!(verdicts.len(), 1);
        assert_eq!(verdicts[0].attend_status, AttendStatus::Missed);
    }

    #[test]
    fn rejects_missing_json_array() {
        assert_eq!(
            parse_verdicts("全部覆盖，没有问题", &request(), 20).unwrap_err(),
            DetectorError::NotJson
        );
        assert!(matches!(
            parse_verdicts("[{\"item_id\":\"i1\"]", &request(), 20).unwrap_err(),
            DetectorError::InvalidJson(_)
        ));
    }

    #[test]
    fn rejects_unknown_and_duplicate_items() {
        assert_eq!(
            parse_verdicts(
                r#"[{"item_id":"i9","attend_status":"missed","reason":"x"}]"#,
                &request(),
                20
            )
            .unwrap_err(),
            DetectorError::UnknownItem("i9".into())
        );
        assert_eq!(
            parse_verdicts(
                r#"[{"item_id":"i1","attend_status":"missed","reason":"a"},{"item_id":"i1","attend_status":"attended","reason":"b"}]"#,
                &request(),
                20
            )
            .unwrap_err(),
            DetectorError::DuplicateItem("i1".into())
        );
    }

    #[test]
    fn rejects_bad_status_and_bad_json() {
        assert_eq!(
            parse_verdicts(
                r#"[{"item_id":"i1","attend_status":"ignored","reason":"x"}]"#,
                &request(),
                20
            )
            .unwrap_err(),
            DetectorError::BadStatus("ignored".into())
        );
        assert!(matches!(
            parse_verdicts("[1,2]", &request(), 20).unwrap_err(),
            DetectorError::InvalidJson(_)
        ));
    }

    #[test]
    fn reason_is_defaulted_and_truncated_by_chars() {
        let verdicts = parse_verdicts(
            r#"[{"item_id":"i1","attend_status":"missed","reason":"   "}]"#,
            &request(),
            20,
        )
        .unwrap();
        assert_eq!(verdicts[0].reason, "未说明");

        let long = "一".repeat(30);
        let verdicts = parse_verdicts(
            &format!(r#"[{{"item_id":"i1","attend_status":"missed","reason":"{long}"}}]"#),
            &request(),
            20,
        )
        .unwrap();
        assert_eq!(verdicts[0].reason.chars().count(), 21);
        assert!(verdicts[0].reason.ends_with('…'));
    }
}
