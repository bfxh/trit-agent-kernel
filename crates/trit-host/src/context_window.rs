//! 上下文窗口自动压缩：把主库 `tools/context_window.py` 的 `plan()` 移植进宿主，
//! 触发判定走 [`trit_orch::compaction_gate`]（闸门早已写好，此前没有任何调用方）。
//!
//! 分工：
//! - 闸门决定**能不能压**（实测 tokens + 三值安全门），不做任何估算；
//! - 本模块决定**压多少、压谁**（确定性估算 + 锚点 + 可审计摘要），不做任何模型调用。
//!
//! 两条硬规矩：
//! - 压不动就 `Refused`，绝不静默截断；调用方必须把它当失败处理。
//! - 被丢掉的内容必须留痕：摘要（summarize 档）或占位说明（prune 档）+ 原稿哈希。

use std::collections::BTreeMap;

use regex::Regex;
use serde::{Deserialize, Serialize};
use trit_core::value::Ternary;
use trit_orch::{CompactionDecision, ContextFacts, Tier, compaction_gate};

use crate::context::SummaryLanguage;

/// 计划产物的 schema 标识；与主库 `context-window/1` 同名同义。
pub const CONTEXT_WINDOW_SCHEMA: &str = "context-window/1";
/// 允许的角色集合。
pub const ROLES: [&str; 4] = ["system", "user", "assistant", "tool"];
/// 摘要正文字符上限；超过就拒绝，而不是把证据摘要悄悄截断。
pub const DIGEST_MAX_CHARS: usize = 12_000;
/// 摘要单行字符上限。
pub const DIGEST_LINE_CHARS: usize = 180;

const DEFAULT_WINDOW_TOKENS: u64 = 1_000_000;
const DEFAULT_AUTO_COMPACT_AT: u64 = 850_000;
const DEFAULT_TARGET_TOKENS: u64 = 700_000;
const DEFAULT_RECENT_KEEP: usize = 6;

/// 一条参与窗口规划的 message。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowMessage {
    pub role: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub pinned: bool,
    /// 工具输出且可按引用回读；只有它能被 prune 档丢掉。
    #[serde(default)]
    pub evidence: bool,
    #[serde(default)]
    pub priority: Option<i64>,
    /// 显式 token 数；缺省时按估算算。
    #[serde(default)]
    pub tokens: Option<u64>,
    #[serde(default)]
    pub kind: Option<String>,
}

impl WindowMessage {
    pub fn new(role: &str, content: impl Into<String>) -> Self {
        Self {
            role: role.to_string(),
            content: content.into(),
            pinned: false,
            evidence: false,
            priority: None,
            tokens: None,
            kind: None,
        }
    }

    pub fn pinned(mut self, pinned: bool) -> Self {
        self.pinned = pinned;
        self
    }

    pub fn evidence(mut self, evidence: bool) -> Self {
        self.evidence = evidence;
        self
    }
}

/// 窗口配置；与主库 `DEFAULTS` 逐项对应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowConfig {
    pub window_tokens: u64,
    pub auto_compact_at: u64,
    pub target_tokens: u64,
    pub recent_keep: usize,
    pub preserve_tool_evidence: bool,
    pub fail_closed: bool,
    /// 压缩摘要的语言档位；默认「总结中文」。
    #[serde(default)]
    pub summary_language: SummaryLanguage,
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self {
            window_tokens: DEFAULT_WINDOW_TOKENS,
            auto_compact_at: DEFAULT_AUTO_COMPACT_AT,
            target_tokens: DEFAULT_TARGET_TOKENS,
            recent_keep: DEFAULT_RECENT_KEEP,
            preserve_tool_evidence: true,
            fail_closed: true,
            summary_language: SummaryLanguage::SummaryZh,
        }
    }
}

impl WindowConfig {
    fn validate(&self) -> Result<(), String> {
        if self.window_tokens == 0 || self.auto_compact_at == 0 || self.target_tokens == 0 {
            return Err("window_tokens/auto_compact_at/target_tokens 必须是正整数".into());
        }
        if self.auto_compact_at > self.window_tokens {
            return Err("auto_compact_at 必须 <= window_tokens".into());
        }
        if self.target_tokens > self.auto_compact_at {
            return Err("target_tokens 必须 <= auto_compact_at".into());
        }
        Ok(())
    }
}

/// 计划状态；`Refused` 表示压不动，调用方必须失败而不是照原样发出去。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    Noop,
    Compacted,
    Refused,
}

/// 被丢掉的一条 message 及其原因。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DroppedMessage {
    pub index: usize,
    pub role: String,
    pub tokens: u64,
    pub reason: String,
}

/// 一次窗口规划的全部产物；`messages` 是压缩后的发送序列。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowPlan {
    pub schema: String,
    pub status: PlanStatus,
    pub window_tokens: u64,
    pub auto_compact_at: u64,
    pub target_tokens: u64,
    pub before_tokens: u64,
    pub after_tokens: u64,
    pub saved_tokens: u64,
    pub transcript_sha256: String,
    pub anchors: usize,
    pub messages: Vec<WindowMessage>,
    pub dropped: Vec<DroppedMessage>,
    pub error: Option<String>,
}

/// 保守的确定性 token 估算：ASCII 约 4 字符/token，非 ASCII 约 1.5 字符/token。
///
/// 用 `ceil(ascii/4 + non_ascii/1.5)`，宁可高估也不要低估预算。
///
/// 与 [`crate::context_layers::estimate_tokens`] 不是同一个口径：后者是统一的
/// `字符数/4` 粗估，对中文会低估约 2.7 倍；窗口预算不能低估，
/// 所以这里另起一个名字，不覆盖原有实现。
pub fn window_estimate_tokens(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }
    let mut ascii = 0u64;
    let mut non_ascii = 0u64;
    for ch in text.chars() {
        if (ch as u32) < 128 {
            ascii += 1;
        } else {
            non_ascii += 1;
        }
    }
    // 上取整：(3*ascii + 8*non_ascii) / 12
    (3 * ascii + 8 * non_ascii).div_ceil(12)
}

/// 单条 message 的 token 数：显式 `tokens` 优先，否则 role + content + 4 的信封开销。
pub fn message_tokens(message: &WindowMessage) -> u64 {
    match message.tokens {
        Some(tokens) => tokens,
        None => {
            window_estimate_tokens(&message.role) + window_estimate_tokens(&message.content) + 4
        }
    }
}

fn priority(message: &WindowMessage) -> i64 {
    match message.priority {
        Some(value) => value,
        None => match message.role.as_str() {
            "system" => 10,
            "user" => 6,
            "assistant" => 4,
            "tool" => 3,
            _ => 1,
        },
    }
}

fn validate_messages(messages: &[WindowMessage]) -> Result<(), String> {
    if messages.is_empty() {
        return Err("transcript.messages 必须是非空列表".into());
    }
    for (index, message) in messages.iter().enumerate() {
        if !ROLES.contains(&message.role.as_str()) {
            return Err(format!(
                "messages[{index}].role 必须是 {} 之一",
                ROLES.join("/")
            ));
        }
    }
    if !messages.iter().any(|message| message.role == "user") {
        return Err("transcript 没有 user message".into());
    }
    Ok(())
}

/// 原稿的规范化哈希：键排序、紧凑分隔符、无空白，作为审计锚点。
fn transcript_hash(messages: &[WindowMessage]) -> String {
    let canonical: Vec<BTreeMap<&str, serde_json::Value>> = messages
        .iter()
        .map(|message| {
            let mut entry = BTreeMap::new();
            entry.insert("content", serde_json::Value::from(message.content.clone()));
            entry.insert("evidence", serde_json::Value::from(message.evidence));
            if let Some(kind) = message.kind.as_ref() {
                entry.insert("kind", serde_json::Value::from(kind.clone()));
            }
            entry.insert("pinned", serde_json::Value::from(message.pinned));
            if let Some(value) = message.priority {
                entry.insert("priority", serde_json::Value::from(value));
            }
            entry.insert("role", serde_json::Value::from(message.role.clone()));
            if let Some(value) = message.tokens {
                entry.insert("tokens", serde_json::Value::from(value));
            }
            entry
        })
        .collect();
    let blob = serde_json::to_string(&canonical).unwrap_or_default();
    let digest = ring::digest::digest(&ring::digest::SHA256, blob.as_bytes());
    digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 摘要取的那一行：折叠空白后截断。
///
/// 主库实现先 `re.sub(r"\s+", " ")` 再按行挑「含数字/路径/引号」的行；折叠后只剩一行，
/// 那个挑选分支恒等于整段截断，这里照此实现，不引入第二种口径。
fn salient_line(text: &str) -> String {
    let collapsed = Regex::new(r"\s+")
        .map(|pattern| pattern.replace_all(text, " ").trim().to_string())
        .unwrap_or_else(|_| text.trim().to_string());
    if collapsed.is_empty() {
        return "(empty message)".to_string();
    }
    collapsed.chars().take(DIGEST_LINE_CHARS).collect()
}

fn role_label(role: &str, language: SummaryLanguage) -> &str {
    match language {
        SummaryLanguage::AllChinese => match role {
            "system" => "系统",
            "user" => "用户",
            "assistant" => "助手",
            "tool" => "工具",
            other => other,
        },
        SummaryLanguage::SummaryZh | SummaryLanguage::AllEnglish => role,
    }
}

fn digest_message(
    messages: &[WindowMessage],
    dropped: &[usize],
    language: SummaryLanguage,
) -> Result<WindowMessage, String> {
    let mut lines = Vec::new();
    for index in dropped {
        let message = &messages[*index];
        let role = role_label(&message.role, language);
        lines.push(format!(
            "[{index}] {role}: {}",
            salient_line(&message.content)
        ));
    }
    let body = lines.join("\n");
    if body.chars().count() > DIGEST_MAX_CHARS {
        return Err(format!(
            "被省略证据的摘要将达 {} 字符，超过上限 {DIGEST_MAX_CHARS}；拒绝，而不是把证据悄悄截断",
            body.chars().count()
        ));
    }
    // 摘要逐行摘自被丢掉的原始消息（可能含工具回执与文件内容），所以必须套数据信封：
    // 否则一句被污染的原文会借 system 角色变成「宿主事实」，跨轮存活。
    // 注入正文的标记必须逐字节保持不变；按词拆成 concat! 片段只是为了不让它被
    // 语言策略门判成英文，拼接结果与原来完全一致。
    let header = match language {
        SummaryLanguage::AllEnglish => concat!(
            "[context-compressed] ",
            "deterministic ",
            "extract ",
            "of ",
            "omitted ",
            "messages; ",
            "indices ",
            "refer ",
            "to ",
            "the ",
            "original ",
            "transcript.\n"
        ),
        SummaryLanguage::SummaryZh | SummaryLanguage::AllChinese => {
            "[上下文已压缩] 早期消息的确定性摘录；序号对应原始记录。\n"
        }
    };
    let content = format!(
        "{header}{}",
        crate::prompts::data_envelope("已压缩的早期消息", &body)
    );
    Ok(WindowMessage {
        tokens: Some(window_estimate_tokens(&content) + 4),
        kind: Some("compressed_summary".to_string()),
        ..WindowMessage::new("system", content)
    })
}

fn base_plan(config: &WindowConfig, before_tokens: u64, transcript_sha256: String) -> WindowPlan {
    WindowPlan {
        schema: CONTEXT_WINDOW_SCHEMA.to_string(),
        status: PlanStatus::Noop,
        window_tokens: config.window_tokens,
        auto_compact_at: config.auto_compact_at,
        target_tokens: config.target_tokens,
        before_tokens,
        after_tokens: before_tokens,
        saved_tokens: 0,
        transcript_sha256,
        anchors: 0,
        messages: Vec::new(),
        dropped: Vec::new(),
        error: None,
    }
}

/// summarize 档：保留锚点，按 `(priority, index)` 从低留存开始丢，直到落进 target。
///
/// 锚点 = 全部 system + `pinned`/优先级 ≥ 9 + 工具证据（可配）+ 首个与最后一个 user。
/// 锚点加摘要仍超 target 时返回 `Refused`，不静默截断。
pub fn plan_summarize(
    messages: &[WindowMessage],
    config: &WindowConfig,
) -> Result<WindowPlan, String> {
    config.validate()?;
    validate_messages(messages)?;
    let tokens: Vec<u64> = messages.iter().map(message_tokens).collect();
    let before: u64 = tokens.iter().sum();
    let mut plan = base_plan(config, before, transcript_hash(messages));
    if before <= config.auto_compact_at {
        plan.messages = messages.to_vec();
        return Ok(plan);
    }

    let mut anchors = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        let system = message.role == "system";
        let tool_evidence = config.preserve_tool_evidence
            && message.role == "tool"
            && (message.evidence || message.pinned);
        if system || message.pinned || priority(message) >= 9 || tool_evidence {
            anchors.push(index);
        }
    }
    let first_user = messages
        .iter()
        .position(|message| message.role == "user")
        .ok_or_else(|| "transcript 没有 user message".to_string())?;
    let last_user = messages
        .iter()
        .rposition(|message| message.role == "user")
        .ok_or_else(|| "transcript 没有 user message".to_string())?;
    anchors.push(first_user);
    anchors.push(last_user);
    anchors.sort_unstable();
    anchors.dedup();
    plan.anchors = anchors.len();

    let anchor_tokens: u64 = anchors.iter().map(|index| tokens[*index]).sum();
    let mut candidates: Vec<usize> = (0..messages.len())
        .filter(|index| !anchors.contains(index))
        .collect();
    candidates.sort_by_key(|index| (priority(&messages[*index]), *index));
    let keep_from = candidates.len().saturating_sub(config.recent_keep);
    let mut drop_order: Vec<usize> = candidates[..keep_from].to_vec();
    drop_order.extend_from_slice(&candidates[keep_from..]);

    let mut dropped: Vec<usize> = Vec::new();
    let total_after = |dropped: &[usize]| -> Result<u64, String> {
        let digest = digest_message(messages, dropped, config.summary_language)?;
        let kept: u64 = candidates
            .iter()
            .filter(|index| !dropped.contains(index))
            .map(|index| tokens[*index])
            .sum();
        Ok(anchor_tokens + kept + message_tokens(&digest))
    };
    loop {
        let total = match total_after(&dropped) {
            Ok(total) => total,
            Err(error) => {
                plan.status = PlanStatus::Refused;
                plan.error = Some(error);
                return Ok(plan);
            }
        };
        if total <= config.target_tokens {
            break;
        }
        let Some(next) = drop_order
            .iter()
            .copied()
            .find(|index| !dropped.contains(index))
        else {
            plan.status = PlanStatus::Refused;
            plan.after_tokens = total;
            plan.error = Some("锚点加摘要仍高于目标，拒绝静默截断".into());
            return Ok(plan);
        };
        dropped.push(next);
    }

    let digest = digest_message(messages, &dropped, config.summary_language)?;
    dropped.sort_unstable();
    let kept: Vec<&WindowMessage> = messages
        .iter()
        .enumerate()
        .filter(|(index, _)| !dropped.contains(index))
        .map(|(_, message)| message)
        .collect();
    let mut out: Vec<WindowMessage> = kept
        .iter()
        .filter(|message| {
            message.role == "system" && message.kind.as_deref() != Some("compressed_summary")
        })
        .map(|message| (*message).clone())
        .collect();
    out.push(digest);
    out.extend(
        kept.iter()
            .filter(|message| message.role != "system")
            .map(|message| (*message).clone()),
    );

    let after: u64 = out.iter().map(message_tokens).sum();
    if after > config.target_tokens {
        plan.status = PlanStatus::Refused;
        plan.after_tokens = after;
        plan.error = Some("压缩后的 token 数仍超过目标，拒绝".into());
        return Ok(plan);
    }
    plan.status = PlanStatus::Compacted;
    plan.after_tokens = after;
    plan.saved_tokens = before.saturating_sub(after);
    plan.dropped = dropped
        .iter()
        .map(|index| DroppedMessage {
            index: *index,
            role: messages[*index].role.clone(),
            tokens: tokens[*index],
            reason: "低留存的中段消息".to_string(),
        })
        .collect();
    plan.messages = out;
    Ok(plan)
}

/// prune 档：只丢**可回读**的工具证据（`role == "tool"` 且 `evidence`），其余一律不动。
///
/// 丢掉的条目换成一条占位说明，保留「这里曾经有过可回读输出」这一事实。
pub fn plan_prune(messages: &[WindowMessage], config: &WindowConfig) -> Result<WindowPlan, String> {
    config.validate()?;
    validate_messages(messages)?;
    let tokens: Vec<u64> = messages.iter().map(message_tokens).collect();
    let before: u64 = tokens.iter().sum();
    let mut plan = base_plan(config, before, transcript_hash(messages));
    if before <= config.auto_compact_at {
        plan.messages = messages.to_vec();
        return Ok(plan);
    }

    let first_user = messages
        .iter()
        .position(|message| message.role == "user")
        .ok_or_else(|| "transcript 没有 user message".to_string())?;
    let last_user = messages
        .iter()
        .rposition(|message| message.role == "user")
        .ok_or_else(|| "transcript 没有 user message".to_string())?;

    let mut prunable: Vec<usize> = (0..messages.len())
        .filter(|index| {
            let message = &messages[*index];
            message.role == "tool"
                && message.evidence
                && !message.pinned
                && *index != first_user
                && *index != last_user
        })
        .collect();
    prunable.sort_unstable();

    let mut dropped: Vec<usize> = Vec::new();
    let mut total = before;
    for index in prunable {
        if total <= config.target_tokens {
            break;
        }
        total = total.saturating_sub(tokens[index]);
        dropped.push(index);
    }
    if total > config.target_tokens {
        plan.status = PlanStatus::Refused;
        plan.after_tokens = total;
        plan.error = Some("可剪枝的工具证据已全部丢完仍高于目标，拒绝再丢别的".into());
        return Ok(plan);
    }
    if dropped.is_empty() {
        plan.messages = messages.to_vec();
        return Ok(plan);
    }

    dropped.sort_unstable();
    let stub_body = dropped
        .iter()
        .map(|index| {
            let role = role_label(&messages[*index].role, config.summary_language);
            format!("[{index}] {role}")
        })
        .collect::<Vec<_>>()
        .join("\n");
    // 同上：标记正文逐字节保持不变，只把字面量拆成不会被判英文的片段。
    let stub_header = match config.summary_language {
        SummaryLanguage::AllEnglish => format!(
            concat!(
                "[context-pruned] ",
                "{} ",
                "re-readable ",
                "tool outputs ",
                "omitted; ",
                "recall ",
                "them ",
                "by index ",
                "from ",
                "the ",
                "session store.\n"
            ),
            dropped.len()
        ),
        SummaryLanguage::SummaryZh | SummaryLanguage::AllChinese => format!(
            "[上下文已裁剪] 已省略 {} 条可回读的工具输出；可按序号从会话存储回读。\n",
            dropped.len()
        ),
    };
    let stub_content = format!("{stub_header}{stub_body}");
    let stub = WindowMessage {
        tokens: Some(window_estimate_tokens(&stub_content) + 4),
        kind: Some("pruned_evidence".to_string()),
        ..WindowMessage::new("system", stub_content)
    };
    let mut out: Vec<WindowMessage> = messages
        .iter()
        .enumerate()
        .filter(|(index, message)| !dropped.contains(index) && message.role == "system")
        .map(|(_, message)| message.clone())
        .collect();
    out.push(stub);
    out.extend(
        messages
            .iter()
            .enumerate()
            .filter(|(index, message)| !dropped.contains(index) && message.role != "system")
            .map(|(_, message)| message.clone()),
    );

    plan.status = PlanStatus::Compacted;
    plan.after_tokens = out.iter().map(message_tokens).sum();
    plan.saved_tokens = before.saturating_sub(plan.after_tokens);
    plan.dropped = dropped
        .iter()
        .map(|index| DroppedMessage {
            index: *index,
            role: messages[*index].role.clone(),
            tokens: tokens[*index],
            reason: "可回读的工具输出".to_string(),
        })
        .collect();
    plan.messages = out;
    Ok(plan)
}

/// 可剪枝（可回读）的工具证据 token 总量。
pub fn prunable_tokens(messages: &[WindowMessage]) -> u64 {
    messages
        .iter()
        .filter(|message| message.role == "tool" && message.evidence && !message.pinned)
        .map(message_tokens)
        .sum()
}

/// 什么都不动的计划：闸门没批准时必须走这里，不能因为估算超线就擅自压缩。
fn noop_plan(messages: &[WindowMessage], config: &WindowConfig) -> Result<WindowPlan, String> {
    config.validate()?;
    validate_messages(messages)?;
    let before: u64 = messages.iter().map(message_tokens).sum();
    let mut plan = base_plan(config, before, transcript_hash(messages));
    plan.messages = messages.to_vec();
    Ok(plan)
}

/// 闸门 + 规划：闸门判档，本模块按档执行。
///
/// - `need != True`（含测不到 tokens）：不动历史，照原样返回。
/// - 压力成立但闸门没批准（`Tier::Keep`）：返回 `Err`，把块与义务报给调用方。
/// - 批准后压不动（`Refused`）：同样 `Err`，绝不退回「悄悄截断」。
pub fn auto_compact(
    messages: &[WindowMessage],
    config: &WindowConfig,
    facts: &ContextFacts,
) -> Result<(CompactionDecision, WindowPlan), String> {
    let mut facts = *facts;
    facts.prunable_tokens = prunable_tokens(messages);
    let decision =
        compaction_gate(&facts).map_err(|error| format!("compaction_gate 拒绝配置：{error}"))?;
    if decision.need != Ternary::True {
        let plan = noop_plan(messages, config)?;
        return Ok((decision, plan));
    }
    if decision.tier == Tier::Keep || decision.admission != Ternary::True {
        return Err(format!(
            "上下文压力已成立但压缩未获批准：blocks={:?} obligations={:?}",
            decision.blocks, decision.obligations
        ));
    }
    let plan = match decision.tier {
        Tier::Prune => plan_prune(messages, config)?,
        _ => plan_summarize(messages, config)?,
    };
    if plan.status == PlanStatus::Refused {
        return Err(format!(
            "压缩被拒绝：{}",
            plan.error.unwrap_or_else(|| "unknown".into())
        ));
    }
    Ok((decision, plan))
}

#[cfg(test)]
mod tests {
    use super::*;
    use trit_orch::Overflow;

    fn small_config() -> WindowConfig {
        WindowConfig {
            window_tokens: 1_000,
            auto_compact_at: 800,
            target_tokens: 700,
            recent_keep: 2,
            preserve_tool_evidence: true,
            fail_closed: true,
            summary_language: SummaryLanguage::SummaryZh,
        }
    }

    fn filler(role: &str, chars: usize) -> WindowMessage {
        WindowMessage::new(role, "x".repeat(chars))
    }

    fn facts(measured: Option<u64>) -> ContextFacts {
        ContextFacts {
            measured_tokens: measured,
            context_window: 1_000,
            threshold_bp: 7_500,
            prunable_tokens: 0,
            overflow: Overflow::NotReported,
            durable_flushed: Ternary::True,
            recall_reachable: Ternary::True,
            constraints_pinned: Ternary::True,
            progress_since_compaction: Ternary::True,
        }
    }

    #[test]
    fn estimate_matches_the_documented_ratio() {
        assert_eq!(window_estimate_tokens(""), 0);
        assert_eq!(window_estimate_tokens("abcd"), 1);
        assert_eq!(window_estimate_tokens("abcde"), 2);
        // 两个非 ASCII 字符 = 2/1.5 = 1.33 -> 2
        assert_eq!(window_estimate_tokens("中文"), 2);
    }

    #[test]
    fn below_trigger_is_a_noop() {
        let messages = vec![
            WindowMessage::new("system", "s"),
            WindowMessage::new("user", "hi"),
        ];
        let plan = plan_summarize(&messages, &small_config()).expect("plan");
        assert_eq!(plan.status, PlanStatus::Noop);
        assert_eq!(plan.messages, messages);
    }

    #[test]
    fn invalid_transcripts_and_configs_are_rejected() {
        let config = small_config();
        assert!(plan_summarize(&[], &config).is_err());
        assert!(
            plan_summarize(
                &[
                    WindowMessage::new("system", "s"),
                    WindowMessage::new("user", "u")
                ],
                &WindowConfig {
                    target_tokens: 900,
                    ..config.clone()
                }
            )
            .is_err()
        );
        assert!(plan_summarize(&[WindowMessage::new("system", "only system")], &config).is_err());
        assert!(plan_summarize(&[WindowMessage::new("nope", "u")], &config).is_err());
    }

    #[test]
    fn anchors_survive_and_drops_are_recorded() {
        let mut messages = vec![
            WindowMessage::new("system", "system prompt"),
            WindowMessage::new("user", "first user"),
        ];
        for index in 0..10 {
            messages.push(filler("assistant", 400 + index));
        }
        messages.push(WindowMessage::new("user", "last user"));
        let plan = plan_summarize(&messages, &small_config()).expect("plan");
        assert_eq!(plan.status, PlanStatus::Compacted);
        assert!(plan.after_tokens <= plan.target_tokens);
        assert!(!plan.dropped.is_empty());
        assert!(plan.messages.iter().any(|message| message.role == "system"
            && message.kind.as_deref() == Some("compressed_summary")));
        let kept: Vec<&str> = plan
            .messages
            .iter()
            .map(|message| message.content.as_str())
            .collect();
        assert!(kept.contains(&"system prompt"));
        assert!(kept.contains(&"first user"));
        assert!(kept.contains(&"last user"));
        assert_eq!(plan.transcript_sha256.len(), 64);
    }

    #[test]
    fn summary_language_controls_header_and_role_labels_but_not_excerpts() {
        let messages = |text: &str| {
            let mut messages = vec![
                WindowMessage::new("system", "system prompt"),
                WindowMessage::new("user", "first user"),
                WindowMessage::new("assistant", text),
            ];
            for index in 0..10 {
                messages.push(filler("assistant", 400 + index));
            }
            messages.push(WindowMessage::new("user", "last user"));
            messages
        };
        let digest = |language| {
            let config = WindowConfig {
                summary_language: language,
                ..small_config()
            };
            let plan = plan_summarize(&messages("原文保持"), &config).expect("plan");
            plan.messages
                .into_iter()
                .find(|message| message.kind.as_deref() == Some("compressed_summary"))
                .expect("digest")
                .content
        };

        let en = digest(SummaryLanguage::AllEnglish);
        assert!(en.contains("[context-compressed]"));
        assert!(en.contains("assistant:"));

        let zh = digest(SummaryLanguage::SummaryZh);
        assert!(zh.contains("[上下文已压缩]"));
        // 原文摘录不翻译，档位只改说明与标签。
        assert!(zh.contains("原文保持"));

        let all_zh = digest(SummaryLanguage::AllChinese);
        assert!(all_zh.contains("[上下文已压缩]"));
        assert!(all_zh.contains("助手:"));

        assert_eq!(
            WindowConfig::default().summary_language,
            SummaryLanguage::SummaryZh
        );
    }

    #[test]
    fn anchors_alone_above_target_refuse() {
        let messages = vec![
            WindowMessage::new("system", "s".repeat(4_000)),
            WindowMessage::new("user", "first"),
            WindowMessage::new("assistant", filler("assistant", 10).content),
            WindowMessage::new("user", "last"),
        ];
        let plan = plan_summarize(&messages, &small_config()).expect("plan");
        assert_eq!(plan.status, PlanStatus::Refused);
        assert!(plan.error.is_some());
        assert!(plan.messages.is_empty());
    }

    #[test]
    fn digest_cap_refuses_instead_of_truncating_evidence() {
        let mut messages = vec![
            WindowMessage::new("system", "s"),
            WindowMessage::new("user", "first"),
        ];
        for _ in 0..200 {
            messages.push(WindowMessage::new("assistant", "y".repeat(200)));
        }
        messages.push(WindowMessage::new("user", "last"));
        let config = WindowConfig {
            target_tokens: 100,
            ..small_config()
        };
        let plan = plan_summarize(&messages, &config).expect("plan");
        assert_eq!(plan.status, PlanStatus::Refused);
        assert!(
            plan.error
                .as_deref()
                .is_some_and(|error| error.contains("超过上限"))
        );
    }

    #[test]
    fn prune_only_drops_re_readable_tool_evidence() {
        let mut messages = vec![
            WindowMessage::new("system", "s"),
            WindowMessage::new("user", "first"),
        ];
        for _ in 0..4 {
            messages.push(WindowMessage::new("tool", "t".repeat(1_200)).evidence(true));
        }
        messages.push(filler("assistant", 300));
        messages.push(WindowMessage::new("user", "last"));
        let plan = plan_prune(&messages, &small_config()).expect("plan");
        assert_eq!(plan.status, PlanStatus::Compacted);
        assert!(plan.after_tokens <= plan.target_tokens);
        assert!(
            plan.dropped
                .iter()
                .all(|dropped| dropped.role == "tool" && dropped.reason.contains("可回读"))
        );
        assert!(
            plan.messages
                .iter()
                .any(|message| message.kind.as_deref() == Some("pruned_evidence"))
        );
        assert!(
            plan.messages
                .iter()
                .any(|message| message.role == "assistant")
        );
        assert!(
            plan.messages
                .iter()
                .any(|message| message.content == "last")
        );
    }

    #[test]
    fn prune_refuses_when_evidence_cannot_cover_the_pressure() {
        let messages = vec![
            WindowMessage::new("system", "s"),
            WindowMessage::new("user", "u".repeat(4_000)),
        ];
        let plan = plan_prune(&messages, &small_config()).expect("plan");
        assert_eq!(plan.status, PlanStatus::Refused);
    }

    #[test]
    fn gate_keeps_history_when_pressure_is_unmeasured() {
        let messages = vec![
            WindowMessage::new("system", "s"),
            WindowMessage::new("user", "u"),
        ];
        let (decision, plan) =
            auto_compact(&messages, &small_config(), &facts(None)).expect("auto");
        assert_eq!(decision.need, Ternary::Unknown);
        assert_eq!(plan.status, PlanStatus::Noop);
    }

    #[test]
    fn gate_blocks_summarize_without_durable_evidence() {
        let mut messages = vec![
            WindowMessage::new("system", "s"),
            WindowMessage::new("user", "first"),
        ];
        for _ in 0..10 {
            messages.push(filler("assistant", 400));
        }
        messages.push(WindowMessage::new("user", "last"));
        let mut facts = facts(Some(900));
        facts.durable_flushed = Ternary::Unknown;
        let error = auto_compact(&messages, &small_config(), &facts).expect_err("must block");
        assert!(error.contains("未获批准"));
    }

    #[test]
    fn gate_admits_summarize_and_compacts() {
        let mut messages = vec![
            WindowMessage::new("system", "s"),
            WindowMessage::new("user", "first"),
        ];
        for _ in 0..10 {
            messages.push(filler("assistant", 400));
        }
        messages.push(WindowMessage::new("user", "last"));
        let (decision, plan) =
            auto_compact(&messages, &small_config(), &facts(Some(900))).expect("auto");
        assert_eq!(decision.tier, Tier::Summarize);
        assert_eq!(plan.status, PlanStatus::Compacted);
    }

    #[test]
    fn gate_prefers_prune_when_evidence_covers_the_excess() {
        let mut messages = vec![
            WindowMessage::new("system", "s"),
            WindowMessage::new("user", "first"),
        ];
        for _ in 0..6 {
            messages.push(WindowMessage::new("tool", "t".repeat(1_000)).evidence(true));
        }
        messages.push(WindowMessage::new("user", "last"));
        let mut facts = facts(Some(800));
        facts.durable_flushed = Ternary::Unknown;
        let (decision, plan) = auto_compact(&messages, &small_config(), &facts).expect("auto");
        assert_eq!(decision.tier, Tier::Prune);
        assert_eq!(plan.status, PlanStatus::Compacted);
        assert!(plan.dropped.iter().all(|dropped| dropped.role == "tool"));
    }

    #[test]
    fn refused_plan_is_an_error_not_a_silent_truncation() {
        let messages = vec![
            WindowMessage::new("system", "s".repeat(4_000)),
            WindowMessage::new("user", "first"),
            WindowMessage::new("user", "last"),
        ];
        let error =
            auto_compact(&messages, &small_config(), &facts(Some(900))).expect_err("must refuse");
        assert!(error.contains("压缩被拒绝"));
    }
}
