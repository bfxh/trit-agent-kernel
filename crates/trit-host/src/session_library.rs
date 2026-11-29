//! 会话主库与库状态：后端唯一的状态源（前端只按契约渲染）。
//!
//! 覆盖规格里的六件事：
//! 1. 会话绑定主库，支持中途切换（切换清空冲突、终止任务、保留遗漏记录）；
//! 2. 主库任务状态（可并行多条）与冲突（带类型 / 等级 / 目标库 / 是否解决）；
//! 3. 消息标签（只给标签键，不给色值）；
//! 4. 上下文条目与注意状态（attended / partial / missed，带判定理由）；
//! 5. 收尾自动回看的注入决策（去重、优先级、预算截断）；
//! 6. 审计日志（切换、开关、冲突、遗漏检测、回看）。
//!
//! 传输层（HTTP / SSE）不在本模块：这里只产出可序列化的事实与事件。

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

/// 主库引用。`library_type` 在 JSON 里叫 `type`，与前端契约一致。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryRef {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub library_type: String,
    pub version: String,
}

impl LibraryRef {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        library_type: impl Into<String>,
        version: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            library_type: library_type.into(),
            version: version.into(),
        }
    }
}

/// 处理状态枚举；`interrupted` 只由切库产生。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Idle,
    Loading,
    Indexing,
    Retrieving,
    Validating,
    Merging,
    Syncing,
    Interrupted,
    Error,
}

/// 一条库任务；同一会话可并行多条。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LibraryTask {
    pub task_id: String,
    pub status: TaskStatus,
    pub desc: String,
    pub progress: Option<f64>,
    pub start_at: u64,
}

/// 冲突类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictType {
    Data,
    Schema,
    Version,
    Reference,
    Duplicate,
}

/// 冲突等级；是否阻断由前端按等级决定，后端只给事实。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictLevel {
    Info,
    Warning,
    Error,
}

/// 一条冲突；`resolved=true` 后不再出现在活动列表。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Conflict {
    pub conflict_id: String,
    #[serde(rename = "type")]
    pub conflict_type: ConflictType,
    pub level: ConflictLevel,
    pub target_library_id: String,
    pub message: String,
    pub created_at: u64,
    pub resolved: bool,
}

/// 上下文条目的注意状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttendStatus {
    Attended,
    Partial,
    Missed,
}

/// 一个上下文条目 + 判定结果 + 判定理由（审计用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextMissItem {
    pub item_id: String,
    pub title: String,
    pub source_library_id: String,
    pub attend_status: AttendStatus,
    pub reason: String,
}

/// 待判定的上下文条目来源（原始条目，不含判定结果）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextSource {
    pub item_id: String,
    pub title: String,
    #[serde(default)]
    pub excerpt: String,
}

/// 消息角色与标签；标签是前端配色表的键，后端不传色值。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    User,
    Model,
    System,
    Tool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageLabel {
    User,
    Model,
    System,
    Tool,
    MissedRemind,
    ReviewInject,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub msg_id: String,
    pub role: MessageRole,
    pub label: MessageLabel,
    pub content: String,
    pub ref_item_ids: Vec<String>,
}

/// 切库审计记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchRecord {
    pub at: u64,
    pub old_library_id: String,
    pub new_library_id: String,
}

/// 通用审计条目：动作键 + 可读细节。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub at: u64,
    pub action: String,
    pub detail: String,
}

/// 回看注入决策结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewPlan {
    /// 应注入的条目（missed 优先、partial 其次）。
    pub injected: Vec<ContextMissItem>,
    /// 因预算被截断的条目 ID。
    pub truncated: Vec<String>,
    /// 已在当前上下文里、跳过注入的条目 ID。
    pub skipped_visible: Vec<String>,
}

/// 变更事件；传输层按这些事件推送，前端只消费。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum LibraryEvent {
    LibraryChanged {
        session_id: String,
        library: LibraryRef,
    },
    StateUpdate {
        session_id: String,
        tasks: Vec<LibraryTask>,
    },
    ConflictChange {
        session_id: String,
        conflicts: Vec<Conflict>,
    },
    MissDetectUpdate {
        session_id: String,
        items: Vec<ContextMissItem>,
    },
    MessageNew {
        session_id: String,
        message: ChatMessage,
    },
}

/// 切库错误；状态不变。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibraryError {
    /// 目标库与会话当前主库相同。
    SameLibrary(String),
    /// 目标库不存在（由调用方在校验目录后传入）。
    NotFound(String),
    /// 无权限或主库不允许切换。
    Forbidden(String),
}

impl LibraryError {
    /// HTTP 状态码，供传输层直接构造错误响应。
    pub fn status(&self) -> u16 {
        match self {
            Self::SameLibrary(_) => 409,
            Self::NotFound(_) => 404,
            Self::Forbidden(_) => 403,
        }
    }

    /// 机器可判的错误码，与 API 文档一致。
    pub fn code(&self) -> &'static str {
        match self {
            Self::SameLibrary(_) => "same_library",
            Self::NotFound(_) => "library_not_found",
            Self::Forbidden(_) => "library_switch_forbidden",
        }
    }
}

impl std::fmt::Display for LibraryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SameLibrary(id) => write!(formatter, "library {id} is already primary"),
            Self::NotFound(id) => write!(formatter, "library {id} not found"),
            Self::Forbidden(reason) => write!(formatter, "library switch forbidden: {reason}"),
        }
    }
}

impl std::error::Error for LibraryError {}

/// 会话主库状态：后端唯一事实源。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionLibraryState {
    pub session_id: String,
    pub primary_library: LibraryRef,
    pub review_enabled: bool,
    pub library_switch_history: Vec<SwitchRecord>,
    pub current_tasks: Vec<LibraryTask>,
    pub conflicts: Vec<Conflict>,
    pub context_miss_list: Vec<ContextMissItem>,
    /// 原始上下文条目；检测以它为输入，判定结果写进 `context_miss_list`。
    #[serde(default)]
    pub context_sources: Vec<ContextSource>,
    pub messages: Vec<ChatMessage>,
    pub audit: Vec<AuditEntry>,
    /// 下一条消息的序号；裁剪历史后仍单调递增，避免 `msg_id` 复用。
    #[serde(default)]
    pub next_msg_seq: u64,
}

/// 消息保留上限；超出丢弃最旧，避免 `/api/chat` 的历史复制与 `status-full` 无限膨胀。
pub const MAX_MESSAGES: usize = 500;
/// 审计保留上限。
pub const MAX_AUDIT: usize = 200;
/// 切库历史保留上限。
pub const MAX_SWITCH_HISTORY: usize = 50;
/// 已解决冲突的保留上限（活动冲突不受限）。
pub const MAX_RESOLVED_CONFLICTS: usize = 100;

impl SessionLibraryState {
    pub fn new(session_id: impl Into<String>, library: LibraryRef, now: u64) -> Self {
        let session_id = session_id.into();
        let mut state = Self {
            session_id: session_id.clone(),
            primary_library: library.clone(),
            review_enabled: false,
            library_switch_history: Vec::new(),
            current_tasks: Vec::new(),
            conflicts: Vec::new(),
            context_miss_list: Vec::new(),
            context_sources: Vec::new(),
            messages: Vec::new(),
            audit: Vec::new(),
            next_msg_seq: 1,
        };
        state.audit(now, "session.created", format!("library={}", library.id));
        state
    }

    /// 下一条消息 ID；在锁内取、随后 `push_message` 自增。
    pub fn next_message_id(&self) -> String {
        format!("m-{}", self.next_msg_seq.max(1))
    }

    /// 修复旧快照里的序号：取现有 `m-N` 的最大值 + 1，且至少为 1。
    pub fn repair_message_seq(&mut self) {
        let observed = self
            .messages
            .iter()
            .filter_map(|message| message.msg_id.strip_prefix("m-"))
            .filter_map(|seq| seq.parse::<u64>().ok())
            .max()
            .unwrap_or(0);
        self.next_msg_seq = self.next_msg_seq.max(observed.saturating_add(1)).max(1);
    }

    /// 记录一轮模型调用的 token 用量（对话与检测两次分别给）。
    ///
    /// 只写审计、不改状态；供应商没返回 usage 时调用方不该调这里。
    pub fn record_chat_usage(&mut self, now: u64, detail: impl Into<String>) {
        self.audit(now, "chat.tokens", detail);
    }

    fn audit(&mut self, at: u64, action: impl Into<String>, detail: impl Into<String>) {
        self.audit.push(AuditEntry {
            at,
            action: action.into(),
            detail: detail.into(),
        });
        if self.audit.len() > MAX_AUDIT {
            let excess = self.audit.len() - MAX_AUDIT;
            self.audit.drain(0..excess);
        }
    }

    /// 切换主库：校验 → 记录历史 → 清空冲突 → 终止任务 → 审计。
    ///
    /// 遗漏记录按规格保留（后续检测以新主库为基准）。
    pub fn switch_library(
        &mut self,
        target: LibraryRef,
        now: u64,
    ) -> Result<Vec<LibraryEvent>, LibraryError> {
        if target.id == self.primary_library.id {
            return Err(LibraryError::SameLibrary(target.id));
        }
        let old = self.primary_library.clone();
        self.library_switch_history.push(SwitchRecord {
            at: now,
            old_library_id: old.id.clone(),
            new_library_id: target.id.clone(),
        });
        if self.library_switch_history.len() > MAX_SWITCH_HISTORY {
            let excess = self.library_switch_history.len() - MAX_SWITCH_HISTORY;
            self.library_switch_history.drain(0..excess);
        }
        self.primary_library = target.clone();
        let cleared_conflicts = self.conflicts.len();
        self.conflicts.clear();
        let mut interrupted = 0usize;
        for task in &mut self.current_tasks {
            if !matches!(task.status, TaskStatus::Interrupted | TaskStatus::Error) {
                task.status = TaskStatus::Interrupted;
                task.progress = None;
                interrupted += 1;
            }
        }
        self.audit(
            now,
            "library.switched",
            format!(
                "{} -> {}; conflicts_cleared={cleared_conflicts}; tasks_interrupted={interrupted}",
                old.id, target.id
            ),
        );
        Ok(vec![
            LibraryEvent::LibraryChanged {
                session_id: self.session_id.clone(),
                library: target,
            },
            LibraryEvent::StateUpdate {
                session_id: self.session_id.clone(),
                tasks: self.current_tasks.clone(),
            },
            LibraryEvent::ConflictChange {
                session_id: self.session_id.clone(),
                conflicts: Vec::new(),
            },
        ])
    }

    /// 收尾自动回看开关；写入审计。
    pub fn set_review_enabled(&mut self, enabled: bool, now: u64) -> LibraryEvent {
        let previous = self.review_enabled;
        self.review_enabled = enabled;
        self.audit(
            now,
            "review.setting_changed",
            format!("{previous} -> {enabled}"),
        );
        LibraryEvent::StateUpdate {
            session_id: self.session_id.clone(),
            tasks: self.current_tasks.clone(),
        }
    }

    /// 新增或更新一条任务（按 `task_id` 覆盖）。
    pub fn upsert_task(&mut self, task: LibraryTask, now: u64) -> LibraryEvent {
        self.audit(
            now,
            "task.upserted",
            format!("{}={:?}", task.task_id, task.status),
        );
        match self
            .current_tasks
            .iter_mut()
            .find(|existing| existing.task_id == task.task_id)
        {
            Some(existing) => *existing = task,
            None => self.current_tasks.push(task),
        }
        LibraryEvent::StateUpdate {
            session_id: self.session_id.clone(),
            tasks: self.current_tasks.clone(),
        }
    }

    /// 结束一条任务：`idle` 视为完成并移除，其余保留为终态。
    pub fn finish_task(&mut self, task_id: &str, status: TaskStatus, now: u64) -> LibraryEvent {
        self.audit(now, "task.finished", format!("{task_id}={status:?}"));
        if matches!(status, TaskStatus::Idle) {
            self.current_tasks.retain(|task| task.task_id != task_id);
        } else if let Some(task) = self
            .current_tasks
            .iter_mut()
            .find(|task| task.task_id == task_id)
        {
            task.status = status;
            task.progress = None;
        }
        LibraryEvent::StateUpdate {
            session_id: self.session_id.clone(),
            tasks: self.current_tasks.clone(),
        }
    }

    /// 新增冲突。
    pub fn add_conflict(&mut self, conflict: Conflict, now: u64) -> LibraryEvent {
        self.audit(
            now,
            "conflict.added",
            format!(
                "{}={:?}/{:?}",
                conflict.conflict_id, conflict.conflict_type, conflict.level
            ),
        );
        self.conflicts.push(conflict);
        LibraryEvent::ConflictChange {
            session_id: self.session_id.clone(),
            conflicts: self.active_conflicts().into_iter().cloned().collect(),
        }
    }

    /// 解决冲突：标记 `resolved` 并从活动列表移除（保留审计）。
    pub fn resolve_conflict(&mut self, conflict_id: &str, now: u64) -> Option<LibraryEvent> {
        let conflict = self
            .conflicts
            .iter_mut()
            .find(|conflict| conflict.conflict_id == conflict_id)?;
        conflict.resolved = true;
        self.audit(now, "conflict.resolved", conflict_id);
        self.prune_resolved_conflicts();
        Some(LibraryEvent::ConflictChange {
            session_id: self.session_id.clone(),
            conflicts: self.active_conflicts().into_iter().cloned().collect(),
        })
    }

    /// 已解决冲突只保留最近 [`MAX_RESOLVED_CONFLICTS`] 条，活动冲突不动。
    fn prune_resolved_conflicts(&mut self) {
        let mut resolved: Vec<usize> = self
            .conflicts
            .iter()
            .enumerate()
            .filter(|(_, conflict)| conflict.resolved)
            .map(|(index, _)| index)
            .collect();
        if resolved.len() <= MAX_RESOLVED_CONFLICTS {
            return;
        }
        resolved.sort_by_key(|&index| self.conflicts[index].created_at);
        let excess = resolved.len() - MAX_RESOLVED_CONFLICTS;
        let mut doomed = resolved[..excess].to_vec();
        doomed.sort_unstable_by(|left, right| right.cmp(left));
        for index in doomed {
            self.conflicts.remove(index);
        }
    }

    /// 活动冲突（未解决）；按等级从高到低。
    pub fn active_conflicts(&self) -> Vec<&Conflict> {
        let mut active: Vec<&Conflict> = self
            .conflicts
            .iter()
            .filter(|conflict| !conflict.resolved)
            .collect();
        active.sort_by(|left, right| {
            right
                .level
                .cmp(&left.level)
                .then_with(|| left.created_at.cmp(&right.created_at))
                .then_with(|| left.conflict_id.cmp(&right.conflict_id))
        });
        active
    }

    /// 替换本轮可用的原始上下文条目（不产生事件，只写审计）。
    pub fn set_context_sources(&mut self, sources: Vec<ContextSource>, now: u64) {
        self.audit(
            now,
            "context.sources_replaced",
            format!("count={}", sources.len()),
        );
        self.context_sources = sources;
    }

    /// 写入一轮语义检测结果（整体替换），并记录计数。
    pub fn record_miss_list(&mut self, items: Vec<ContextMissItem>, now: u64) -> LibraryEvent {
        let attended = items
            .iter()
            .filter(|item| item.attend_status == AttendStatus::Attended)
            .count();
        let partial = items
            .iter()
            .filter(|item| item.attend_status == AttendStatus::Partial)
            .count();
        let missed = items
            .iter()
            .filter(|item| item.attend_status == AttendStatus::Missed)
            .count();
        self.audit(
            now,
            "miss.detected",
            format!("attended={attended}; partial={partial}; missed={missed}"),
        );
        self.context_miss_list = items;
        LibraryEvent::MissDetectUpdate {
            session_id: self.session_id.clone(),
            items: self.context_miss_list.clone(),
        }
    }

    /// 追加一条消息；历史超过 [`MAX_MESSAGES`] 时丢弃最旧。
    pub fn push_message(&mut self, message: ChatMessage, now: u64) -> LibraryEvent {
        self.audit(
            now,
            "message.appended",
            format!("{}={:?}", message.msg_id, message.label),
        );
        self.next_msg_seq = self.next_msg_seq.max(1).saturating_add(1);
        self.messages.push(message.clone());
        if self.messages.len() > MAX_MESSAGES {
            let excess = self.messages.len() - MAX_MESSAGES;
            self.messages.drain(0..excess);
        }
        LibraryEvent::MessageNew {
            session_id: self.session_id.clone(),
            message,
        }
    }

    /// 收尾回看注入决策：missed 优先 → partial；跳过已在上下文里的；按预算截断。
    ///
    /// `visible_items` 是当前上下文窗口里模型已经能看到的条目 ID。
    pub fn review_plan(&self, visible_items: &[String], budget_chars: usize) -> ReviewPlan {
        let visible: BTreeSet<&str> = visible_items.iter().map(String::as_str).collect();
        let mut candidates: Vec<&ContextMissItem> = self
            .context_miss_list
            .iter()
            .filter(|item| item.attend_status != AttendStatus::Attended)
            .collect();
        candidates.sort_by(|left, right| {
            rank(right.attend_status)
                .cmp(&rank(left.attend_status))
                .then_with(|| left.item_id.cmp(&right.item_id))
        });

        let mut plan = ReviewPlan::default();
        let mut used = 0usize;
        for item in candidates {
            if visible.contains(item.item_id.as_str()) {
                plan.skipped_visible.push(item.item_id.clone());
                continue;
            }
            let cost = item.title.chars().count() + item.reason.chars().count() + 1;
            if used + cost > budget_chars {
                plan.truncated.push(item.item_id.clone());
                continue;
            }
            used += cost;
            plan.injected.push(item.clone());
        }
        plan
    }

    /// 全量状态：断线重连后的兜底。
    pub fn status_full(&self) -> serde_json::Value {
        serde_json::json!({
            "session_id": &self.session_id,
            "primary_library": &self.primary_library,
            "review_enabled": self.review_enabled,
            "current_tasks": &self.current_tasks,
            "conflicts": self.active_conflicts(),
            "context_miss_list": &self.context_miss_list,
            "messages": &self.messages,
        })
    }
}

fn rank(status: AttendStatus) -> u8 {
    match status {
        AttendStatus::Missed => 2,
        AttendStatus::Partial => 1,
        AttendStatus::Attended => 0,
    }
}

/// 多会话库状态注册表 + 事件广播。
///
/// 传输层为每个 SSE 连接 `subscribe()` 一次，按事件里的 `session_id` 过滤；
/// 事件只在这里产生，状态机方法返回的事件由调用方交给 [`SessionLibraryHub::publish`]。
/// 每个 SSE 订阅者的事件缓冲上限；满了就丢弃该订阅者，避免慢客户端撑爆内存。
const SUBSCRIBER_BUFFER: usize = 256;

pub struct SessionLibraryHub {
    sessions: std::collections::HashMap<String, SessionLibraryState>,
    subscribers: Vec<std::sync::mpsc::SyncSender<LibraryEvent>>,
}

impl Default for SessionLibraryHub {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionLibraryHub {
    pub fn new() -> Self {
        Self {
            sessions: std::collections::HashMap::new(),
            subscribers: Vec::new(),
        }
    }

    /// 会话不存在则创建；已存在时保留原状态（重复调用安全）。
    pub fn ensure_session(
        &mut self,
        session_id: impl Into<String>,
        library: LibraryRef,
        now: u64,
    ) -> &mut SessionLibraryState {
        let session_id = session_id.into();
        if !self.sessions.contains_key(&session_id) {
            let state = SessionLibraryState::new(session_id.clone(), library, now);
            self.sessions.insert(session_id.clone(), state);
        }
        self.sessions
            .get_mut(&session_id)
            .expect("session was just ensured")
    }

    pub fn state(&self, session_id: &str) -> Option<&SessionLibraryState> {
        self.sessions.get(session_id)
    }

    pub fn state_mut(&mut self, session_id: &str) -> Option<&mut SessionLibraryState> {
        self.sessions.get_mut(session_id)
    }

    /// 移除会话并返回原状态（用于归档或测试）。
    pub fn remove(&mut self, session_id: &str) -> Option<SessionLibraryState> {
        self.sessions.remove(session_id)
    }

    /// 直接插入（或替换）一个会话状态，返回被替换的旧状态。
    pub fn insert(&mut self, state: SessionLibraryState) -> Option<SessionLibraryState> {
        self.sessions.insert(state.session_id.clone(), state)
    }

    /// 全部会话状态，按 `session_id` 升序（落盘顺序稳定）。
    pub fn sessions(&self) -> impl Iterator<Item = &SessionLibraryState> {
        let mut ids: Vec<&str> = self.sessions.keys().map(String::as_str).collect();
        ids.sort_unstable();
        ids.into_iter().filter_map(|id| self.sessions.get(id))
    }

    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// 新增一个订阅者；断开或长期不消费的订阅者在下次发布时自动清理。
    ///
    /// 缓冲有上限：SSE 客户端只读不消费时不会把事件无限堆在内存里，
    /// 而是被丢弃并让连接收到断开（客户端按 `reconnect_hint` 重连后拉 `status-full`）。
    pub fn subscribe(&mut self) -> std::sync::mpsc::Receiver<LibraryEvent> {
        let (sender, receiver) = std::sync::mpsc::sync_channel(SUBSCRIBER_BUFFER);
        self.subscribers.push(sender);
        receiver
    }

    /// 广播事件，返回仍在线的订阅者数；没有订阅者时返回 0。
    pub fn publish(&mut self, events: impl IntoIterator<Item = LibraryEvent>) -> usize {
        for event in events {
            self.subscribers.retain(|sender| {
                !matches!(
                    sender.try_send(event.clone()),
                    Err(std::sync::mpsc::TrySendError::Full(_))
                        | Err(std::sync::mpsc::TrySendError::Disconnected(_))
                )
            });
        }
        self.subscribers.len()
    }

    /// 全量状态；会话不存在返回 `None`。
    pub fn status_full(&self, session_id: &str) -> Option<serde_json::Value> {
        self.sessions
            .get(session_id)
            .map(SessionLibraryState::status_full)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn library(id: &str) -> LibraryRef {
        LibraryRef::new(id, format!("{id}-name"), "knowledge_base", "1.0")
    }

    fn state() -> SessionLibraryState {
        SessionLibraryState::new("s1", library("lib-a"), 100)
    }

    fn item(id: &str, status: AttendStatus) -> ContextMissItem {
        ContextMissItem {
            item_id: id.into(),
            title: format!("title-{id}"),
            source_library_id: "lib-a".into(),
            attend_status: status,
            reason: "semantic".into(),
        }
    }

    fn conflict(id: &str, level: ConflictLevel) -> Conflict {
        Conflict {
            conflict_id: id.into(),
            conflict_type: ConflictType::Data,
            level,
            target_library_id: "lib-b".into(),
            message: "mismatch".into(),
            created_at: 200,
            resolved: false,
        }
    }

    #[test]
    fn new_session_starts_idle_and_review_off() {
        let state = state();
        assert_eq!(state.primary_library.id, "lib-a");
        assert!(!state.review_enabled);
        assert!(state.current_tasks.is_empty());
        assert!(state.active_conflicts().is_empty());
        assert_eq!(state.audit[0].action, "session.created");
    }

    #[test]
    fn switching_library_clears_conflicts_and_interrupts_tasks() {
        let mut state = state();
        state.upsert_task(
            LibraryTask {
                task_id: "t1".into(),
                status: TaskStatus::Indexing,
                desc: "index".into(),
                progress: Some(0.4),
                start_at: 110,
            },
            110,
        );
        state.add_conflict(conflict("c1", ConflictLevel::Warning), 120);

        let events = state.switch_library(library("lib-b"), 130).unwrap();

        assert_eq!(state.primary_library.id, "lib-b");
        assert_eq!(state.library_switch_history.len(), 1);
        assert_eq!(state.library_switch_history[0].old_library_id, "lib-a");
        assert!(state.active_conflicts().is_empty());
        assert_eq!(state.current_tasks[0].status, TaskStatus::Interrupted);
        assert_eq!(state.current_tasks[0].progress, None);
        assert_eq!(events.len(), 3);
        assert!(matches!(events[0], LibraryEvent::LibraryChanged { .. }));
        assert!(matches!(events[2], LibraryEvent::ConflictChange { .. }));
        assert_eq!(state.audit.last().unwrap().action, "library.switched");
    }

    #[test]
    fn switching_to_the_same_library_is_rejected_without_mutation() {
        let mut state = state();
        let error = state.switch_library(library("lib-a"), 130).unwrap_err();
        assert_eq!(error, LibraryError::SameLibrary("lib-a".into()));
        assert_eq!(state.library_switch_history.len(), 0);
        assert_eq!(state.primary_library.id, "lib-a");
    }

    #[test]
    fn switching_keeps_miss_records_for_audit() {
        let mut state = state();
        state.record_miss_list(vec![item("i1", AttendStatus::Missed)], 110);
        state.switch_library(library("lib-b"), 120).unwrap();
        assert_eq!(state.context_miss_list.len(), 1, "遗漏记录按规格保留");
    }

    #[test]
    fn review_setting_is_audited() {
        let mut state = state();
        state.set_review_enabled(true, 110);
        assert!(state.review_enabled);
        assert_eq!(state.audit.last().unwrap().action, "review.setting_changed");
        assert!(state.audit.last().unwrap().detail.contains("false -> true"));
    }

    #[test]
    fn tasks_are_parallel_and_finish_removes_idle_ones() {
        let mut state = state();
        for id in ["t1", "t2"] {
            state.upsert_task(
                LibraryTask {
                    task_id: id.into(),
                    status: TaskStatus::Retrieving,
                    desc: "retrieve".into(),
                    progress: None,
                    start_at: 110,
                },
                110,
            );
        }
        assert_eq!(state.current_tasks.len(), 2, "状态列表可并行");
        state.finish_task("t1", TaskStatus::Idle, 120);
        assert_eq!(state.current_tasks.len(), 1);
        assert_eq!(state.current_tasks[0].task_id, "t2");
    }

    #[test]
    fn resolving_a_conflict_removes_it_from_the_active_list() {
        let mut state = state();
        state.add_conflict(conflict("c1", ConflictLevel::Error), 110);
        assert_eq!(state.active_conflicts().len(), 1);

        let event = state.resolve_conflict("c1", 120).unwrap();

        assert!(state.active_conflicts().is_empty());
        assert!(state.conflicts[0].resolved);
        assert!(matches!(event, LibraryEvent::ConflictChange { .. }));
        assert_eq!(state.audit.last().unwrap().action, "conflict.resolved");
    }

    #[test]
    fn active_conflicts_sort_by_level_then_age() {
        let mut state = state();
        state.add_conflict(conflict("c-info", ConflictLevel::Info), 100);
        state.add_conflict(conflict("c-error", ConflictLevel::Error), 200);
        state.add_conflict(
            Conflict {
                created_at: 200,
                ..conflict("c-warn", ConflictLevel::Warning)
            },
            200,
        );

        let ids: Vec<&str> = state
            .active_conflicts()
            .iter()
            .map(|conflict| conflict.conflict_id.as_str())
            .collect();
        assert_eq!(ids, vec!["c-error", "c-warn", "c-info"]);
    }

    #[test]
    fn miss_list_replaces_previous_round_and_counts_by_status() {
        let mut state = state();
        state.record_miss_list(
            vec![
                item("i1", AttendStatus::Attended),
                item("i2", AttendStatus::Partial),
                item("i3", AttendStatus::Missed),
            ],
            110,
        );
        state.record_miss_list(vec![item("i4", AttendStatus::Missed)], 120);

        assert_eq!(state.context_miss_list.len(), 1);
        assert_eq!(state.context_miss_list[0].item_id, "i4");
        assert!(
            state
                .audit
                .iter()
                .any(|entry| entry.detail == "attended=1; partial=1; missed=1")
        );
    }

    #[test]
    fn review_plan_prefers_missed_skips_visible_and_truncates_by_budget() {
        let mut state = state();
        state.record_miss_list(
            vec![
                item("i-partial", AttendStatus::Partial),
                item("i-missed", AttendStatus::Missed),
                item("i-attended", AttendStatus::Attended),
                item("i-visible", AttendStatus::Missed),
            ],
            110,
        );

        let plan = state.review_plan(&["i-visible".into()], 1_000);
        let ids: Vec<&str> = plan
            .injected
            .iter()
            .map(|item| item.item_id.as_str())
            .collect();
        assert_eq!(ids, vec!["i-missed", "i-partial"]);
        assert_eq!(plan.skipped_visible, vec!["i-visible"]);
        assert!(plan.truncated.is_empty());

        let tight = state.review_plan(&[], 30);
        assert_eq!(tight.injected.len(), 1);
        assert_eq!(tight.injected[0].item_id, "i-missed");
        assert_eq!(tight.truncated.len(), 2);
    }

    #[test]
    fn status_full_contains_the_frontend_contract_fields() {
        let mut state = state();
        state.add_conflict(conflict("c1", ConflictLevel::Error), 110);
        let json = state.status_full();

        assert_eq!(json["session_id"], "s1");
        assert_eq!(json["primary_library"]["id"], "lib-a");
        assert_eq!(json["primary_library"]["type"], "knowledge_base");
        assert_eq!(json["review_enabled"], false);
        assert!(json["current_tasks"].is_array());
        assert_eq!(json["conflicts"].as_array().unwrap().len(), 1);
        assert!(json["context_miss_list"].is_array());
        assert!(json["messages"].is_array());
    }

    #[test]
    fn pushing_messages_emits_message_new_with_label_only() {
        let mut state = state();
        let event = state.push_message(
            ChatMessage {
                msg_id: "m1".into(),
                role: MessageRole::Model,
                label: MessageLabel::MissedRemind,
                content: "missing".into(),
                ref_item_ids: vec!["i1".into()],
            },
            110,
        );
        match event {
            LibraryEvent::MessageNew { message, .. } => {
                assert_eq!(message.label, MessageLabel::MissedRemind);
                assert_eq!(message.ref_item_ids, vec!["i1"]);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(state.messages.len(), 1);
    }

    #[test]
    fn library_error_maps_to_contract_codes() {
        assert_eq!(LibraryError::SameLibrary("x".into()).status(), 409);
        assert_eq!(LibraryError::SameLibrary("x".into()).code(), "same_library");
        assert_eq!(LibraryError::NotFound("x".into()).status(), 404);
        assert_eq!(
            LibraryError::NotFound("x".into()).code(),
            "library_not_found"
        );
        assert_eq!(LibraryError::Forbidden("x".into()).status(), 403);
        assert_eq!(
            LibraryError::Forbidden("x".into()).code(),
            "library_switch_forbidden"
        );
    }

    #[test]
    fn hub_ensure_session_is_idempotent() {
        let mut hub = SessionLibraryHub::new();
        hub.ensure_session("s1", library("lib-a"), 100)
            .set_review_enabled(true, 110);
        let again = hub.ensure_session("s1", library("lib-b"), 120);
        assert_eq!(again.primary_library.id, "lib-a", "已存在的会话不被覆盖");
        assert!(again.review_enabled, "状态保留");
        assert_eq!(hub.len(), 1);
    }

    #[test]
    fn hub_publish_reaches_every_subscriber() {
        let mut hub = SessionLibraryHub::new();
        let first = hub.subscribe();
        let second = hub.subscribe();
        let delivered = hub.publish(vec![LibraryEvent::StateUpdate {
            session_id: "s1".into(),
            tasks: Vec::new(),
        }]);
        assert_eq!(delivered, 2);
        assert!(matches!(
            first.try_recv().unwrap(),
            LibraryEvent::StateUpdate { .. }
        ));
        assert!(matches!(
            second.try_recv().unwrap(),
            LibraryEvent::StateUpdate { .. }
        ));
    }

    #[test]
    fn hub_publish_without_subscribers_is_not_an_error() {
        let mut hub = SessionLibraryHub::new();
        assert_eq!(
            hub.publish(vec![LibraryEvent::ConflictChange {
                session_id: "s1".into(),
                conflicts: Vec::new(),
            }]),
            0
        );
    }

    #[test]
    fn slow_subscriber_is_dropped_instead_of_buffering_without_bound() {
        let mut hub = SessionLibraryHub::new();
        let receiver = hub.subscribe();
        let event = || LibraryEvent::StateUpdate {
            session_id: "s1".into(),
            tasks: Vec::new(),
        };
        // 订阅者完全不读，发布超过缓冲上限的事件。
        for _ in 0..=SUBSCRIBER_BUFFER {
            hub.publish(vec![event()]);
        }
        assert_eq!(hub.subscribers.len(), 0, "慢订阅者应被清理");
        assert_eq!(hub.publish(vec![event()]), 0);

        // 已入缓冲的事件仍可读完，之后是断开。
        for _ in 0..SUBSCRIBER_BUFFER {
            assert!(receiver.try_recv().is_ok());
        }
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn hub_remove_and_status_full() {
        let mut hub = SessionLibraryHub::new();
        hub.ensure_session("s1", library("lib-a"), 100)
            .add_conflict(conflict("c1", ConflictLevel::Error), 110);
        let json = hub.status_full("s1").unwrap();
        assert_eq!(json["conflicts"].as_array().unwrap().len(), 1);
        assert!(hub.status_full("missing").is_none());

        assert!(hub.remove("s1").is_some());
        assert!(hub.state("s1").is_none());
        assert!(hub.is_empty());
    }

    #[test]
    fn message_history_is_capped_and_ids_stay_unique() {
        let mut state = state();
        for index in 0..(MAX_MESSAGES + 2) {
            let msg_id = state.next_message_id();
            state.push_message(
                ChatMessage {
                    msg_id,
                    role: MessageRole::User,
                    label: MessageLabel::User,
                    content: format!("c-{index}"),
                    ref_item_ids: Vec::new(),
                },
                100 + index as u64,
            );
        }
        assert_eq!(state.messages.len(), MAX_MESSAGES);
        assert_eq!(state.messages[0].msg_id, "m-3", "最旧两条被丢弃");
        assert_eq!(
            state.messages.last().unwrap().msg_id,
            format!("m-{}", MAX_MESSAGES + 2)
        );
        assert_eq!(state.next_msg_seq, MAX_MESSAGES as u64 + 3);
    }

    #[test]
    fn audit_and_switch_history_are_capped() {
        let mut state = state();
        for index in 0..(MAX_AUDIT + 10) {
            state.audit(100, "probe", format!("i={index}"));
        }
        assert_eq!(state.audit.len(), MAX_AUDIT);
        assert_eq!(
            state.audit.last().unwrap().detail,
            format!("i={}", MAX_AUDIT + 9)
        );

        for index in 0..(MAX_SWITCH_HISTORY + 5) {
            let target = if index.is_multiple_of(2) {
                library("lib-b")
            } else {
                library("lib-a")
            };
            state.switch_library(target, 200 + index as u64).unwrap();
        }
        assert_eq!(state.library_switch_history.len(), MAX_SWITCH_HISTORY);
        assert_eq!(
            state.library_switch_history.last().unwrap().at,
            200 + MAX_SWITCH_HISTORY as u64 + 4
        );
    }

    #[test]
    fn resolved_conflicts_are_capped_without_touching_active_ones() {
        let mut state = state();
        state.add_conflict(conflict("active", ConflictLevel::Error), 100);
        for index in 0..(MAX_RESOLVED_CONFLICTS + 5) {
            let mut entry = conflict(&format!("c-{index}"), ConflictLevel::Info);
            entry.created_at = index as u64;
            state.add_conflict(entry, 100);
        }
        for index in 0..(MAX_RESOLVED_CONFLICTS + 5) {
            state.resolve_conflict(&format!("c-{index}"), 200);
        }
        assert!(
            state
                .conflicts
                .iter()
                .any(|conflict| conflict.conflict_id == "active" && !conflict.resolved)
        );
        assert_eq!(state.active_conflicts().len(), 1);
        assert_eq!(
            state
                .conflicts
                .iter()
                .filter(|conflict| conflict.resolved)
                .count(),
            MAX_RESOLVED_CONFLICTS
        );
        assert!(
            !state
                .conflicts
                .iter()
                .any(|conflict| conflict.conflict_id == "c-0"),
            "最旧的已解决冲突被清理"
        );
    }
}
