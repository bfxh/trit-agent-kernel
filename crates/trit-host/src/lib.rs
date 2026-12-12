//! Rust 宿主骨架：把模型提议、工具执行、效果台账与完成裁决串成一个 turn。
//!
//! 这是 Reasonix Rust 化的最小可运行内核：不绑定具体 provider / UI / 异步运行时，
//! 宿主实现 [`Model`] 与 [`ToolExecutor`] 即可。内核仍是纯库，I/O 只发生在工具实现里。

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use trit_orch::{
    AdmissionObligation, Effect, EvidenceClass, InterventionPolicy, Ledger, Limits, ObligationKind,
    Observation, Plan, PlanPatch, Resources, Snapshot, TaskBrief, Ternary, TickInput, TokenUsage,
    task_brief, tick,
};
use trit_reasonix::{
    AdapterError, ClaimRequest, CompletionClaim, CompletionJudgment, CriterionClaim, CriterionKind,
    DiffEvidence, HostToolCall, HostUsage, TurnSpec, VerificationQuestion, judge_completion,
};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AgentError {
    #[error("model script exhausted")]
    ModelExhausted,
    #[error("tool script exhausted")]
    ToolExhausted,
    #[error("tool result {actual} does not match request {expected}")]
    ToolMismatch { expected: String, actual: String },
    #[error("模型既没有返回工具调用，也没有返回完成声明")]
    EmptyProposal,
    #[error("轮次超过 {limit} 步仍没有完成声明")]
    StepLimit { limit: usize },
    #[error("轮次被宿主取消")]
    Cancelled,
    #[error("内核没有为任务 {task} 生成简报")]
    NoBrief { task: String },
    #[error("tool error: {0}")]
    Tool(String),
    /// 工具结果不明：调用已经发出，但响应超时、断连、截断或无法解析。
    ///
    /// 与 [`AgentError::Tool`] 区分：后者是确定失败，可安全重试；前者可能已经
    /// 产生副作用，重试前必须对账。
    #[error("工具结果存疑：{0}")]
    ToolInDoubt(String),
    #[error("工具调用 id {call_id} 在本轮已被使用")]
    DuplicateCallId { call_id: String },
    #[error("工具 {tool} 被拒绝：{reason}")]
    ToolDenied { tool: String, reason: String },
    #[error("计划协议：{message}")]
    PlanProtocol { message: String },
    #[error("extension: {message}")]
    Extension { message: String },
    #[error("memory: {message}")]
    Memory { message: String },
    #[error("io error: {0}")]
    Io(String),
    #[error("provider error: {0}")]
    Provider(String),
    #[error("会话读写失败，路径 {path}：{message}")]
    SessionIo { path: String, message: String },
    #[error("会话解析失败，路径 {path}:{line}：{message}")]
    SessionParse {
        path: String,
        line: usize,
        message: String,
    },
    #[error("session schema {found} (expected {expected}) at {path}")]
    SessionSchema {
        path: String,
        found: u32,
        expected: u32,
    },
    #[error("session state: {0}")]
    SessionState(String),
    #[error("回退无法撤销 shell 的副作用：{0:?}")]
    Unrewindable(Vec<String>),
    #[error("回退失败：{original}；撤销失败：{failures:?}")]
    RewindRollback {
        original: String,
        failures: Vec<String>,
    },
    #[error(transparent)]
    Adapter(#[from] AdapterError),
    #[error(transparent)]
    Kernel(#[from] trit_orch::Error),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolRequest {
    pub call_id: String,
    pub tool: String,
    pub read_only: bool,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub operation: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<crate::context_layers::ContextSpan>,
    /// MCP 等动态工具的原始参数对象；本地工具不使用。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<serde_json::Value>,
}

impl ToolRequest {
    pub fn verification(call_id: impl Into<String>, command: impl Into<String>) -> Self {
        Self {
            call_id: call_id.into(),
            tool: "bash".into(),
            read_only: true,
            command: Some(command.into()),
            ..Self::default()
        }
    }

    pub fn read(call_id: impl Into<String>, path: impl Into<String>) -> Self {
        Self {
            call_id: call_id.into(),
            tool: "read_file".into(),
            read_only: true,
            paths: vec![path.into()],
            ..Self::default()
        }
    }

    pub fn shell(call_id: impl Into<String>, command: impl Into<String>) -> Self {
        Self {
            call_id: call_id.into(),
            tool: "bash".into(),
            read_only: false,
            command: Some(command.into()),
            ..Self::default()
        }
    }

    pub fn context_read(call_id: impl Into<String>, handle: impl Into<String>) -> Self {
        Self {
            call_id: call_id.into(),
            tool: "context_read".into(),
            read_only: true,
            paths: vec![handle.into()],
            ..Self::default()
        }
    }

    pub fn context_read_span(
        call_id: impl Into<String>,
        handle: impl Into<String>,
        span: crate::context_layers::ContextSpan,
    ) -> Self {
        let mut request = Self::context_read(call_id, handle);
        request.span = Some(span);
        request
    }

    pub fn context_search(
        call_id: impl Into<String>,
        query: impl Into<String>,
        limit: Option<usize>,
    ) -> Self {
        Self {
            call_id: call_id.into(),
            tool: "context_search".into(),
            read_only: true,
            command: Some(query.into()),
            content: limit.map(|limit| limit.to_string()),
            ..Self::default()
        }
    }

    pub fn context_add(call_id: impl Into<String>, id: impl Into<String>) -> Self {
        Self {
            call_id: call_id.into(),
            tool: "context_add".into(),
            read_only: false,
            paths: vec![id.into()],
            ..Self::default()
        }
    }

    pub fn write(
        call_id: impl Into<String>,
        tool: impl Into<String>,
        path: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            call_id: call_id.into(),
            tool: tool.into(),
            read_only: false,
            paths: vec![path.into()],
            content: Some(content.into()),
            ..Self::default()
        }
    }

    /// 移动：`paths` 固定为 `[from, to]`，两端都在 claim 校验范围内。
    pub fn move_path(
        call_id: impl Into<String>,
        from: impl Into<String>,
        to: impl Into<String>,
    ) -> Self {
        Self {
            call_id: call_id.into(),
            tool: "move_path".into(),
            read_only: false,
            paths: vec![from.into(), to.into()],
            ..Self::default()
        }
    }

    pub fn host_call(&self, task: &str) -> HostToolCall {
        HostToolCall {
            task: task.to_owned(),
            call_id: self.call_id.clone(),
            tool: self.tool.clone(),
            read_only: self.read_only,
            paths: self.paths.clone(),
            operation: self.operation.clone(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOutcome {
    pub call_id: String,
    pub tool: String,
    #[serde(default)]
    pub command: Option<String>,
    pub passed: bool,
    #[serde(default)]
    pub assertions: u32,
    /// 宿主观察到的进程退出码。非命令型工具、或宿主无法判定退出状态时为 `None`。
    /// 完成声明只接受 `Some(0)` 作为「命令真的成功」的证据。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub written_paths: Vec<String>,
    /// 执行结果不明（超时 / 断流）：既不能算成功，也不能算未发生。
    #[serde(default)]
    pub in_doubt: bool,
    /// 供模型/审计查看的输出摘要；过大时由工具层截断。
    #[serde(default)]
    pub output: String,
}

impl ToolOutcome {
    /// `normalize_tool_result` 生成的策略拒绝回执前缀；两侧共用同一个常量。
    pub const POLICY_DENIED_PREFIX: &'static str = "策略拒绝：";

    /// 这条回执是否由工具层的策略/权限拒绝产生。
    pub fn is_policy_denied(&self) -> bool {
        self.output.starts_with(Self::POLICY_DENIED_PREFIX)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proposal {
    #[serde(default)]
    pub tool_calls: Vec<ToolRequest>,
    #[serde(default)]
    pub completion: Option<ClaimRequest>,
    #[serde(default)]
    pub usage: HostUsage,
    #[serde(default)]
    pub prefix: Option<PrefixSignal>,
    /// 本轮上下文 inclusion receipt + 实际 cache 观察。
    #[serde(default)]
    pub context_receipt: Option<crate::context_layers::ContextReceipt>,
    /// 模型本步的自然语言回复；只做展示与多轮上下文，不参与完成裁决。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// 模型的推理内容（部分 provider 提供）；同样只做展示与上下文。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
}

/// Provider 报告的 prompt prefix 变化；用于产生 Rebasis 义务。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefixSignal {
    pub changed: bool,
    #[serde(default)]
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnStepRecord {
    pub step: usize,
    /// 该步提出过的工具调用，按提出顺序。
    pub requests: Vec<ToolRequest>,
    /// 该步是否已声明完成（`CompletionClaimed`）。
    pub claimed: bool,
    /// 该步模型的自然语言回复；只做回放与展示。
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnContext {
    pub task: String,
    pub step: usize,
    /// 本轮步数上限；`0` 表示调用方没给上限，不做预算提示。
    /// 由 `AgentHost::max_steps` 传入，是预算提示的唯一来源。
    pub max_steps: usize,
    pub usage: TokenUsage,
    pub receipts: Vec<ToolOutcome>,
    /// 被压缩掉的旧回执的确定性摘要。
    pub digest: Option<String>,
    /// 当前 append-only 投影的模型可见视图。
    pub projection: Option<crate::context_projection::ProjectionView>,
    /// 崩溃续跑时回放的本 turn 早期步骤；新 turn 为空。
    pub history: Vec<TurnStepRecord>,
}

impl TurnContext {
    /// 空上下文：只有任务名与步号，收据/摘要/投影/历史都为空。
    ///
    /// 测试与探测用它当底，只覆盖要断言的那几项：
    /// 例如 `TurnContext { receipts, ..TurnContext::new("t", 0, 0) }`。
    pub fn new(task: impl Into<String>, step: usize, max_steps: usize) -> Self {
        Self {
            task: task.into(),
            step,
            max_steps,
            usage: TokenUsage::default(),
            receipts: Vec::new(),
            digest: None,
            projection: None,
            history: Vec::new(),
        }
    }
}

/// 只带任务名的最小简报：无约束、无判据、已准入、不申领 token。
///
/// 真跑的简报一律由 [`trit_orch::task_brief`] 从计划与选批结果生成；这里这份只给
/// 测试夹具与探测用，避免每个测试文件各抄一遍 12 个字段再各自漂移。
pub fn minimal_brief(task: &str) -> TaskBrief {
    TaskBrief {
        task: task.to_owned(),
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
    }
}

pub trait Model {
    fn proposal(
        &mut self,
        brief: &TaskBrief,
        context: &TurnContext,
    ) -> Result<Proposal, AgentError>;
}

impl<T: Model + ?Sized> Model for Box<T> {
    fn proposal(
        &mut self,
        brief: &TaskBrief,
        context: &TurnContext,
    ) -> Result<Proposal, AgentError> {
        (**self).proposal(brief, context)
    }
}

pub trait ToolExecutor {
    fn execute(&mut self, request: &ToolRequest) -> Result<ToolOutcome, AgentError>;

    /// 批量执行；默认逐条串行。实现可对无副作用的只读工具并行。
    fn execute_batch(&mut self, requests: &[ToolRequest]) -> Vec<Result<ToolOutcome, AgentError>> {
        requests
            .iter()
            .map(|request| self.execute(request))
            .collect()
    }

    /// 取出包装层产生的审计事件；默认没有。
    ///
    /// 只有 `PolicyTools` 这类最外层包装器实现它；宿主在工具结束后取走并落 session。
    fn drain_session_events(&mut self) -> Vec<crate::session::SessionEvent> {
        Vec::new()
    }

    /// 取出策略层产生的义务；默认没有。宿主在工具结束后映射成 `AdmissionObligation`。
    fn drain_policy_obligations(&mut self) -> Vec<trit_policy::PolicyObligation> {
        Vec::new()
    }

    /// 新一轮开始；检查点/审计工具可在这里准备状态。
    fn begin_turn(&mut self, _turn: usize, _objective: &str) -> Result<(), AgentError> {
        Ok(())
    }

    /// 一轮结束；检查点工具在这里落盘。
    fn end_turn(&mut self, _complete: bool) -> Result<(), AgentError> {
        Ok(())
    }
}

impl<T: ToolExecutor + ?Sized> ToolExecutor for Box<T> {
    fn execute(&mut self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        (**self).execute(request)
    }

    fn execute_batch(&mut self, requests: &[ToolRequest]) -> Vec<Result<ToolOutcome, AgentError>> {
        (**self).execute_batch(requests)
    }

    fn drain_session_events(&mut self) -> Vec<crate::session::SessionEvent> {
        (**self).drain_session_events()
    }

    fn drain_policy_obligations(&mut self) -> Vec<trit_policy::PolicyObligation> {
        (**self).drain_policy_obligations()
    }

    fn begin_turn(&mut self, turn: usize, objective: &str) -> Result<(), AgentError> {
        (**self).begin_turn(turn, objective)
    }

    fn end_turn(&mut self, complete: bool) -> Result<(), AgentError> {
        (**self).end_turn(complete)
    }
}

/// 测试/演示用：按顺序返回预置提议。
#[derive(Debug, Clone, Default)]
pub struct ScriptedModel {
    queue: VecDeque<Proposal>,
}

impl ScriptedModel {
    pub fn new(proposals: Vec<Proposal>) -> Self {
        Self {
            queue: proposals.into(),
        }
    }
}

impl Model for ScriptedModel {
    fn proposal(
        &mut self,
        _brief: &TaskBrief,
        _context: &TurnContext,
    ) -> Result<Proposal, AgentError> {
        self.queue.pop_front().ok_or(AgentError::ModelExhausted)
    }
}

/// 测试/演示用：按顺序返回预置工具结果。
#[derive(Debug, Clone, Default)]
pub struct ScriptedTools {
    queue: VecDeque<ToolOutcome>,
}

impl ScriptedTools {
    pub fn new(outcomes: Vec<ToolOutcome>) -> Self {
        Self {
            queue: outcomes.into(),
        }
    }
}

impl ToolExecutor for ScriptedTools {
    fn execute(&mut self, _request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        self.queue.pop_front().ok_or(AgentError::ToolExhausted)
    }
}

/// 给模型的校验摘要：本 turn 已执行哪些命令、重复了多少次。
///
/// 这是"训练信号"：让模型看到自己在重复校验，从而减少无意义的重复执行。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationSignal {
    pub calls: usize,
    pub unique: usize,
    pub repeated: usize,
    /// 去重后的命令（最多 8 条），供模型判断哪些已经跑过。
    pub commands: Vec<String>,
}

impl VerificationSignal {
    /// 从回执里提炼；没有任何命令时返回 `None`（不注入空信号）。
    pub fn from_receipts(receipts: &[ToolOutcome]) -> Option<Self> {
        let mut unique: Vec<String> = Vec::new();
        let mut calls = 0usize;
        for outcome in receipts {
            let Some(command) = outcome.command.as_deref() else {
                continue;
            };
            calls += 1;
            if !unique.iter().any(|seen| seen == command) {
                unique.push(command.to_owned());
            }
        }
        if calls == 0 {
            return None;
        }
        let unique_count = unique.len();
        unique.truncate(8);
        Some(Self {
            calls,
            unique: unique_count,
            repeated: calls.saturating_sub(unique_count),
            commands: unique,
        })
    }
}

/// 单轮次工作效率指标：只描述这一轮实际发生了什么，不参与完成裁决。
///
/// 比率统一用 basis point（万分之一，`10000` = 100%），避免浮点比较；
/// 分母为 0 时对应字段为 `None`，不伪造 0% 或 100%。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnMetrics {
    /// 实际用掉的模型回合数（每个 step 一次 proposal）。
    pub steps: usize,
    /// 本轮允许的最大 step 数。
    pub max_steps: usize,
    /// 模型调用次数；当前实现等于 `steps`。
    pub model_calls: usize,
    /// 已收到回执的工具调用数。
    pub tool_calls: usize,
    /// 通过且结果确定的工具调用数（`passed && !in_doubt`）。
    pub verified_tools: usize,
    /// 明确失败且结果确定的工具调用数（`!passed && !in_doubt`）。
    pub failed_tools: usize,
    /// 结果不明（超时/断流）的工具调用数。
    pub in_doubt_tools: usize,
    /// `steps / max_steps`，basis point，最大 10000。
    pub step_budget_used_bp: u32,
    /// `verified_tools / tool_calls`，basis point；没有工具调用时为 `None`。
    pub tool_success_bp: Option<u32>,
    /// `cached / (fresh + cached)`，basis point；没有输入 token 时为 `None`。
    pub cache_hit_bp: Option<u32>,
    /// fresh + cached + output 的 token 总量。
    pub tokens_total: u64,
    /// 总 token / steps；成功结束的轮次至少 1 step。
    pub tokens_per_step: u64,
    /// 总 token / 墙钟秒；耗时不足 1µs 时为 None。
    #[serde(default)]
    pub tokens_per_second: Option<f64>,
    /// provider 未给精确用量时为 true；此时 token 指标只作估算。
    pub tokens_estimated: bool,
    /// 本 turn 执行过的命令数（带 `command` 的回执）。
    #[serde(default)]
    pub verification_calls: usize,
    /// 去重后的命令数。
    #[serde(default)]
    pub unique_verifications: usize,
    /// 重复执行的命令数（`verification_calls - unique_verifications`）。
    #[serde(default)]
    pub repeated_verifications: usize,
    /// 从进入 turn 到完成裁决的墙钟耗时。
    pub elapsed_ms: u64,
    /// 完成裁决是否通过。
    pub completed: bool,
}

impl TurnMetrics {
    fn capture(
        steps: usize,
        max_steps: usize,
        receipts: &[ToolOutcome],
        usage: TokenUsage,
        completed: bool,
        elapsed: std::time::Duration,
    ) -> Self {
        let tool_calls = receipts.len();
        let verified_tools = receipts
            .iter()
            .filter(|outcome| outcome.passed && !outcome.in_doubt)
            .count();
        let failed_tools = receipts
            .iter()
            .filter(|outcome| !outcome.passed && !outcome.in_doubt)
            .count();
        let in_doubt_tools = receipts.iter().filter(|outcome| outcome.in_doubt).count();
        // 校验次数：带命令的回执按命令去重，差额就是重复校验。
        let commands: Vec<&str> = receipts
            .iter()
            .filter_map(|outcome| outcome.command.as_deref())
            .collect();
        let verification_calls = commands.len();
        let unique_verifications = commands.iter().copied().collect::<BTreeSet<&str>>().len();
        let repeated_verifications = verification_calls.saturating_sub(unique_verifications);
        let tokens_total = usage
            .fresh
            .saturating_add(usage.cached)
            .saturating_add(usage.output);
        let input_tokens = usage.fresh.saturating_add(usage.cached);
        let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        let tokens_per_second = (elapsed.as_micros() > 0)
            .then(|| tokens_total as f64 / elapsed.as_secs_f64().max(1e-6));
        Self {
            steps,
            max_steps,
            model_calls: steps,
            tool_calls,
            verified_tools,
            failed_tools,
            in_doubt_tools,
            step_budget_used_bp: ratio_bp(steps as u64, max_steps as u64).unwrap_or(0),
            tool_success_bp: ratio_bp(verified_tools as u64, tool_calls as u64),
            cache_hit_bp: ratio_bp(usage.cached, input_tokens),
            tokens_total,
            tokens_per_step: tokens_total / steps.max(1) as u64,
            tokens_per_second,
            tokens_estimated: usage.estimated,
            verification_calls,
            unique_verifications,
            repeated_verifications,
            elapsed_ms,
            completed,
        }
    }
}

fn ratio_bp(numerator: u64, denominator: u64) -> Option<u32> {
    if denominator == 0 {
        return None;
    }
    Some(((numerator as u128 * 10_000) / denominator as u128).min(10_000) as u32)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnOutcome {
    pub task: String,
    pub steps: usize,
    pub brief: TaskBrief,
    pub receipts: Vec<ToolOutcome>,
    pub usage: TokenUsage,
    pub judgment: CompletionJudgment,
    pub effects: Ledger,
    pub rebasis: Vec<AdmissionObligation>,
    /// 本轮最后一步的自然语言回复；无文本时为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// 本轮效率指标；随 outcome 一起落到 CLI / session / 子 agent 响应。
    pub metrics: TurnMetrics,
}

impl TurnOutcome {
    /// 把整轮结果渲染为人类可读的 Markdown；机器消费仍可用 JSON。
    pub fn render_markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "# 任务：{}", markdown_cell(&self.task, 200));
        if !self.brief.guidance.objective.trim().is_empty() {
            let _ = writeln!(
                out,
                "- 目标：{}",
                markdown_cell(&self.brief.guidance.objective, 200)
            );
        }
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "- 状态：{}",
            if self.judgment.is_complete() {
                "完成"
            } else {
                "未完成"
            }
        );
        let _ = writeln!(
            out,
            "- 步数：{} / {}（{}）",
            self.metrics.steps,
            self.metrics.max_steps,
            percent_bp(self.metrics.step_budget_used_bp)
        );
        let _ = writeln!(
            out,
            "- 裁决：{:?} / {:?}",
            self.judgment.verdict, self.judgment.ternary
        );
        let _ = writeln!(out);
        let _ = writeln!(out, "| 指标 | 值 |");
        let _ = writeln!(out, "| --- | --- |");
        let _ = writeln!(out, "| 模型调用 | {} |", self.metrics.model_calls);
        let _ = writeln!(out, "| 工具调用 | {} |", self.metrics.tool_calls);
        let _ = writeln!(
            out,
            "| 工具成功 | {} |",
            percent_bp_opt(self.metrics.tool_success_bp)
        );
        let _ = writeln!(out, "| 工具失败 | {} |", self.metrics.failed_tools);
        let _ = writeln!(out, "| 结果不明 | {} |", self.metrics.in_doubt_tools);
        let _ = writeln!(
            out,
            "| Token 总量 | {}{} |",
            self.metrics.tokens_total,
            if self.metrics.tokens_estimated {
                "（估算）"
            } else {
                ""
            }
        );
        let _ = writeln!(out, "| Token/步 | {} |", self.metrics.tokens_per_step);
        let _ = writeln!(
            out,
            "| 缓存命中 | {} |",
            percent_bp_opt(self.metrics.cache_hit_bp)
        );
        let _ = writeln!(out, "| 墙钟耗时 | {} ms |", self.metrics.elapsed_ms);
        if let Some(text) = &self.text {
            let _ = writeln!(out);
            let _ = writeln!(out, "## 回复");
            let _ = writeln!(out);
            let _ = writeln!(out, "{}", markdown_cell(text, 2000));
        }
        let _ = writeln!(out);
        let _ = writeln!(out, "## 工具回执");
        let _ = writeln!(out);
        if self.receipts.is_empty() {
            let _ = writeln!(out, "（无）");
        } else {
            let _ = writeln!(out, "| 调用 | 工具 | 结果 | 断言 | 输出 |");
            let _ = writeln!(out, "| --- | --- | --- | --- | --- |");
            for receipt in &self.receipts {
                let result = if receipt.in_doubt {
                    "不确定"
                } else if receipt.passed {
                    "通过"
                } else {
                    "失败"
                };
                let mut output = markdown_cell(&receipt.output, 160);
                if !receipt.written_paths.is_empty() {
                    let paths = markdown_cell(&receipt.written_paths.join(", "), 80);
                    if output.is_empty() {
                        output = format!("写入：{paths}");
                    } else {
                        output.push_str(&format!("；写入：{paths}"));
                    }
                }
                if output.is_empty() {
                    output.push('-');
                }
                let _ = writeln!(
                    out,
                    "| {} | {} | {} | {} | {} |",
                    markdown_cell(&receipt.call_id, 80),
                    markdown_cell(&receipt.tool, 80),
                    result,
                    receipt.assertions,
                    output
                );
            }
        }
        if !self.rebasis.is_empty() {
            let _ = writeln!(out);
            let _ = writeln!(out, "## 需要重新背书");
            let _ = writeln!(out);
            for obligation in &self.rebasis {
                let _ = writeln!(
                    out,
                    "- `{}` / `{}`: {}",
                    markdown_cell(obligation.kind.as_str(), 40),
                    markdown_cell(&obligation.subject, 80),
                    markdown_cell(&obligation.detail, 200)
                );
            }
        }
        out
    }
}

fn percent_bp(bp: u32) -> String {
    format!("{}.{:02}%", bp / 100, bp % 100)
}

fn percent_bp_opt(bp: Option<u32>) -> String {
    bp.map(percent_bp).unwrap_or_else(|| "不适用".into())
}

fn markdown_cell(value: &str, max_chars: usize) -> String {
    let flattened: String = value
        .chars()
        .map(|character| match character {
            '\n' | '\r' => ' ',
            other => other,
        })
        .collect();
    let escaped = flattened.replace('|', "\\|");
    if escaped.chars().count() <= max_chars {
        return escaped;
    }
    let mut truncated: String = escaped.chars().take(max_chars).collect();
    truncated.push('…');
    truncated
}

/// 会话事件观察者：把内核事件实时推给宿主前端。
pub type SessionObserver = Arc<dyn Fn(&SessionEvent) + Send + Sync>;

pub struct AgentHost<M, T> {
    model: M,
    tools: T,
    max_steps: usize,
    context: ContextPolicy,
    cache_ledger: Arc<Mutex<crate::context_layers::CacheLedger>>,
    last_prefix_fingerprint: Option<String>,
    context_projection: crate::context_projection::ContextProjection,
    receipt_epochs: BTreeMap<String, u64>,
    freshness_recovery: crate::context_projection::FreshnessRecovery,
    write_claim: Option<crate::permissions::WriteClaim>,
    /// 文件证据（locator/sha256）校验根；默认取进程当前目录，CLI 会显式传 workspace。
    evidence_root: Option<PathBuf>,
    /// 宿主取消令牌：在步骤与工具边界检查，已取消的 turn 不再产生新副作用。
    cancel: Option<trit_orch::CancelToken>,
    /// 事件观察者：每条 SessionEvent 先通知 observer，再（可选）落盘。
    observer: Option<SessionObserver>,
    /// 反事实信用接线：每轮结束把决策输入与结局折算成裁决，喂给影子学习器。
    credit: Option<crate::credit_feed::CreditFeed>,
}

/// 完成裁决 → 验收结果；冲突保留，不能压成 `Neither`。
fn credit_check_result(judgment: &CompletionJudgment) -> trit_orch::CheckResult {
    match judgment.verdict {
        trit_orch::EvidenceVerdict::Proved => trit_orch::CheckResult::Passed,
        trit_orch::EvidenceVerdict::Refuted => trit_orch::CheckResult::Refuted,
        trit_orch::EvidenceVerdict::Conflicted => trit_orch::CheckResult::Conflicted,
        trit_orch::EvidenceVerdict::Neither => trit_orch::CheckResult::Inconclusive,
    }
}

impl<M: Model, T: ToolExecutor> AgentHost<M, T> {
    pub fn new(model: M, tools: T) -> Self {
        Self {
            model,
            tools,
            max_steps: 8,
            context: ContextPolicy::default(),
            cache_ledger: Arc::new(Mutex::new(crate::context_layers::CacheLedger::default())),
            last_prefix_fingerprint: None,
            context_projection: crate::context_projection::ContextProjection::new(),
            receipt_epochs: BTreeMap::new(),
            freshness_recovery: crate::context_projection::FreshnessRecovery::default(),
            write_claim: None,
            evidence_root: std::env::current_dir().ok(),
            cancel: None,
            observer: None,
            credit: None,
        }
    }

    /// 绑定宿主取消令牌：每个步骤与每次工具执行前检查，取消后不再产生新副作用。
    pub fn with_cancel(mut self, cancel: Option<trit_orch::CancelToken>) -> Self {
        self.cancel = cancel;
        self
    }

    /// 绑定事件观察者：每条事件在落盘前通知，便于宿主做流式前端。
    ///
    /// 回调无返回值：观察方阻塞或失败不改变内核行为，背压由宿主自己处理。
    pub fn with_observer(mut self, observer: Option<SessionObserver>) -> Self {
        self.observer = observer;
        self
    }

    /// 接线反事实信用：每轮结束后只读记账，不改变派发或完成裁决。
    pub fn with_credit_feed(mut self, feed: Option<crate::credit_feed::CreditFeed>) -> Self {
        self.credit = feed;
        self
    }

    /// 当前信用接线；未接线时为 `None`。
    pub fn credit_feed(&self) -> Option<&crate::credit_feed::CreditFeed> {
        self.credit.as_ref()
    }

    /// 把本轮结局折算成观测；失败只留痕，不打断已经成功的 turn。
    fn observe_credit(
        &mut self,
        session: &mut Option<&mut SessionLog>,
        pre: Option<&crate::credit_feed::TurnSnapshot>,
        outcome: &TurnOutcome,
    ) {
        let (Some(feed), Some(pre)) = (self.credit.as_mut(), pre) else {
            return;
        };
        let after = crate::credit_feed::TurnObservation {
            result: credit_check_result(&outcome.judgment),
            epoch: pre.tasks.first().map_or(0, |task| task.epoch),
            ledger: outcome.effects.clone(),
            tokens: outcome.metrics.tokens_total,
            wall_ms: outcome.metrics.elapsed_ms,
        };
        match feed.observe(pre, &after) {
            Ok(Some(turn)) => {
                let task = pre
                    .tasks
                    .first()
                    .map_or_else(|| outcome.task.clone(), |task| task.task.id.clone());
                let _ = self.log(
                    session,
                    SessionEvent::CreditObserved {
                        task,
                        verdict: turn.verdict,
                        net_bp: turn.net_bp,
                        band_bp: turn.band_bp,
                    },
                );
            }
            Ok(None) => {}
            Err(error) => feed.record_error(error.to_string()),
        }
    }

    /// 落盘统一入口：先通知 observer，再写 session；无 session 时 observer 仍收到。
    fn log(
        &self,
        session: &mut Option<&mut SessionLog>,
        event: SessionEvent,
    ) -> Result<(), AgentError> {
        if let Some(observer) = &self.observer {
            observer(&event);
        }
        log_session(session, event)
    }

    /// 工具包装层产生的审计事件（目前是策略证书）按发生顺序落 session；
    /// 同时把 `Defer` 的义务映射为 `AdmissionObligation` 并入本轮 rebasis。
    fn drain_policy_events(
        &mut self,
        session: &mut Option<&mut SessionLog>,
        rebasis: &mut Vec<AdmissionObligation>,
        task: &str,
    ) -> Result<(), AgentError> {
        let events = self.tools.drain_session_events();
        for event in events {
            self.log(session, event)?;
        }
        let obligations = self.tools.drain_policy_obligations();
        if obligations.is_empty() {
            return Ok(());
        }
        for obligation in admission_obligations(task, &obligations) {
            if !rebasis.iter().any(|existing| existing.id == obligation.id) {
                rebasis.push(obligation);
            }
        }
        Ok(())
    }

    fn cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(trit_orch::CancelToken::is_cancelled)
    }

    /// 把任务级写入范围接到完成裁决：声明的 diff 路径与回执里的实际写入都必须落在
    /// claim 内，越界按冲突处理（`backed=true, passed=false`），不会默认通过。
    pub fn with_write_claim(mut self, claim: Option<crate::permissions::WriteClaim>) -> Self {
        self.write_claim = claim;
        self
    }

    /// 绑定 workspace 根：完成声明里的 Diff 证据（locator/sha256）会按它校验。
    /// 未绑定（`None`）时无法复算文件证据，Diff 一律保持未定，不再只凭写回执通过。
    pub fn with_evidence_root(mut self, root: Option<PathBuf>) -> Self {
        self.evidence_root = root;
        self
    }

    pub fn with_max_steps(mut self, max_steps: usize) -> Self {
        self.max_steps = max_steps.max(1);
        self
    }

    pub fn with_context(mut self, context: ContextPolicy) -> Self {
        self.context = context;
        self
    }

    pub fn with_freshness_recovery(
        mut self,
        freshness_recovery: crate::context_projection::FreshnessRecovery,
    ) -> Self {
        self.freshness_recovery = freshness_recovery;
        self
    }

    pub fn model(&self) -> &M {
        &self.model
    }

    pub fn cache_ledger(&self) -> Arc<Mutex<crate::context_layers::CacheLedger>> {
        Arc::clone(&self.cache_ledger)
    }

    pub fn context_projection(&self) -> &crate::context_projection::ContextProjection {
        &self.context_projection
    }

    /// 手动恢复投影 freshness；下一条 proposal / 下一个 turn 会看到新值。
    pub fn mark_context_freshness(&mut self, freshness: Ternary) {
        self.context_projection.mark_freshness(freshness);
    }

    pub fn with_cache_ledger(
        mut self,
        cache_ledger: Arc<Mutex<crate::context_layers::CacheLedger>>,
    ) -> Self {
        self.cache_ledger = cache_ledger;
        self
    }

    pub fn begin_turn(&mut self, turn: usize, objective: &str) -> Result<(), AgentError> {
        self.tools.begin_turn(turn, objective)
    }

    pub fn end_turn(&mut self, complete: bool) -> Result<(), AgentError> {
        self.tools.end_turn(complete)
    }

    pub fn run_turn(&mut self, turn: &TurnSpec) -> Result<TurnOutcome, AgentError> {
        self.run_turn_inner(turn, None, None)
    }

    pub fn run_turn_with_session(
        &mut self,
        turn: &TurnSpec,
        session: &mut SessionLog,
    ) -> Result<TurnOutcome, AgentError> {
        self.run_turn_inner(turn, Some(session), None)
    }

    /// 从崩溃点续跑：注入 `resume` 里的确定事实，从断点 step 继续。
    ///
    /// 恢复语义刻意保守：只有拿到确定回执的请求按原样计入证据；发出但没有
    /// 回执的请求补记为 `in_doubt`，既不当作成功也不重跑，由模型在重跑的那
    /// 一步决定是否重试。
    pub fn run_turn_resume_with_session(
        &mut self,
        turn: &TurnSpec,
        session: &mut SessionLog,
        resume: crate::session::TurnResume,
    ) -> Result<TurnOutcome, AgentError> {
        self.run_turn_inner(turn, Some(session), Some(resume))
    }

    fn run_turn_inner(
        &mut self,
        turn: &TurnSpec,
        mut session: Option<&mut SessionLog>,
        resume: Option<crate::session::TurnResume>,
    ) -> Result<TurnOutcome, AgentError> {
        let started = Instant::now();
        let mut ledger = Ledger::new();
        let mut receipts: Vec<ToolOutcome> = Vec::new();
        let mut usage = TokenUsage::default();
        let mut start_step = 0usize;
        let mut history: Vec<TurnStepRecord> = Vec::new();
        let resumed = resume.is_some();
        match resume {
            Some(resume) => {
                if resume.task != turn.task {
                    return Err(AgentError::SessionState(format!(
                        "恢复任务 {} 与轮次 {} 不匹配",
                        resume.task, turn.task
                    )));
                }
                // 投影整体替换为日志重放结果：它已包含前面所有 turn 的历史，
                // 且 visible_start 正落在该 turn 的起点上，不能再 `begin_turn`。
                self.context_projection = resume.projection.clone();
                self.receipt_epochs = self
                    .context_projection
                    .canonical()
                    .iter()
                    .map(|entry| (entry.call_id.clone(), entry.epoch))
                    .collect();
                self.last_prefix_fingerprint = None;
                receipts = resume.receipts();
                usage = resume.usage;
                start_step = resume.next_step;
                history = resume.history.clone();
                for request in resume.unsettled() {
                    let outcome = ToolOutcome {
                        call_id: request.call_id.clone(),
                        tool: request.tool.clone(),
                        command: request.command.clone(),
                        passed: false,
                        exit_code: None,
                        assertions: 0,
                        written_paths: Vec::new(),
                        in_doubt: true,
                        output: "崩溃后恢复：结果未知".into(),
                    };
                    self.log(
                        &mut session,
                        SessionEvent::ToolCompleted {
                            step: resume.step,
                            outcome: outcome.clone(),
                        },
                    )?;
                    self.context_projection.append(resume.step, &outcome);
                    receipts.push(outcome);
                }
                for request in &resume.requests {
                    let Some(effect) = request.host_call(&turn.task).effect_spec() else {
                        continue;
                    };
                    let attempt = ledger.prepare(&turn.task, 0, &effect.operation, 1)?;
                    ledger.mark_sending(&attempt, 1)?;
                    match resume.outcomes.get(&request.call_id) {
                        Some(outcome) if !outcome.in_doubt => {
                            ledger.record_result(&attempt, attempt.fence, outcome.passed)?;
                        }
                        _ => ledger.mark_unknown(&attempt, attempt.fence)?,
                    }
                }
            }
            None => {
                self.context_projection.begin_turn();
                self.receipt_epochs.clear();
            }
        }
        let mut spec = turn.task_spec();
        spec.epoch = self.context_projection.epoch();
        let task_epoch = spec.epoch;
        let mut plan = Plan::new(1, vec![spec])?;
        let mut snapshot = Snapshot {
            revision: 1,
            observations: BTreeMap::from([(
                turn.task.clone(),
                Observation {
                    epoch: task_epoch,
                    authorization: Ternary::True,
                    freshness: self.context_projection.freshness(),
                    ..Observation::default()
                },
            )]),
        };
        let limits = Limits {
            workers: 1,
            capacity: Resources::new(1, 1),
            tokens: turn.max_tokens.max(1),
        };
        let policy = InterventionPolicy::default();
        let initial = tick(TickInput {
            plan: &plan,
            snapshot: &snapshot,
            limits: &limits,
            ledger: &Ledger::new(),
            claims: None,
            briefed: &[],
            trace: None,
            since_seq: 0,
            intervention: &policy,
        })?;
        let mut brief = initial
            .briefs
            .into_iter()
            .next()
            .ok_or_else(|| AgentError::NoBrief {
                task: turn.task.clone(),
            })?;
        // 信用接线只观测开头这份决策输入；中途补丁不改变「这一轮选了谁」。
        let credit_input = self
            .credit
            .as_ref()
            .map(|_| crate::credit_feed::TurnSnapshot {
                tasks: plan.tasks().to_vec(),
                snapshot: snapshot.clone(),
                limits: limits.clone(),
                ledger: ledger.clone(),
            });

        if !resumed {
            self.log(
                &mut session,
                SessionEvent::TurnStarted {
                    task: turn.task.clone(),
                    objective: turn.objective.clone(),
                    max_steps: self.max_steps,
                },
            )?;
        }
        let mut rebasis: Vec<AdmissionObligation> = Vec::new();
        let mut context = TurnContext {
            task: turn.task.clone(),
            step: start_step,
            max_steps: self.max_steps,
            usage,
            receipts: Vec::new(),
            digest: None,
            projection: None,
            history,
        };

        // 0..max_steps 是探索步（工具开着）；step == max_steps 是预算之外的
        // 一次收口调用（工具关闭，只留 complete_subtask）。多这一次是为了让
        // 「空转到上限」变成一次明确表态，而不是把最后一个工具步抢走。
        for step in start_step..=self.max_steps {
            if self.cancelled() {
                self.log(
                    &mut session,
                    SessionEvent::TurnCancelled {
                        step,
                        reason: Some("cancelled".into()),
                    },
                )?;
                return Err(AgentError::Cancelled);
            }
            context.step = step;
            context.usage = usage;
            let compacted = compact_receipts(&receipts, &self.context);
            if compacted.dropped > 0 || compacted.truncated > 0 {
                let boundary = if compacted.dropped > 0 {
                    Some(
                        self.context_projection
                            .compact(crate::context_projection::CompactionInput {
                                step,
                                retained: compacted.receipts.len(),
                                dropped: compacted.dropped,
                                truncated: compacted.truncated,
                                dropped_chars: compacted.dropped_chars,
                                truncated_chars: compacted.truncated_chars,
                                digest: compacted.digest.clone(),
                            })
                            .map_err(|error| {
                                AgentError::SessionState(format!("上下文投影：{error}"))
                            })?,
                    )
                } else {
                    None
                };
                self.log(
                    &mut session,
                    SessionEvent::ContextCompacted {
                        step,
                        dropped: compacted.dropped,
                        truncated: compacted.truncated,
                        retained: Some(compacted.receipts.len()),
                        dropped_chars: compacted.dropped_chars,
                        truncated_chars: compacted.truncated_chars,
                        epoch_before: boundary.as_ref().map(|boundary| boundary.epoch_before),
                        epoch_after: boundary.as_ref().map(|boundary| boundary.epoch_after),
                        freshness: boundary.as_ref().map(|boundary| boundary.freshness),
                        digest: compacted.digest.clone(),
                    },
                )?;
                if let Some(boundary) = boundary {
                    plan = plan.rebase_epoch()?;
                    snapshot.revision = plan.revision();
                    if let Some(observation) = snapshot.observations.get_mut(&turn.task) {
                        observation.epoch = plan
                            .task(&turn.task)
                            .map(|task| task.epoch)
                            .unwrap_or(observation.epoch);
                        observation.freshness = Ternary::Unknown;
                    }
                    brief = brief_for(&plan, &snapshot, &limits, &turn.task)?;
                    let needs_obligation = !rebasis.iter().any(|existing| {
                        existing.kind == ObligationKind::Rebasis && existing.subject == "context"
                    });
                    if needs_obligation {
                        let detail = format!(
                            "上下文压缩 epoch {} -> {}；generation {}；新鲜度 Unknown",
                            boundary.epoch_before, boundary.epoch_after, boundary.generation
                        );
                        rebasis.push(AdmissionObligation::new(
                            ObligationKind::Rebasis,
                            &turn.task,
                            "context",
                            &detail,
                        ));
                    }
                }
            }
            context.receipts = compacted.receipts;
            context.digest = compacted.digest;
            context.projection = Some(self.context_projection.view());
            let proposal = self.model.proposal(&brief, &context)?;
            // 模型调用返回后立刻检查取消：已取消的 turn 不再启动任何工具。
            if self.cancelled() {
                self.log(
                    &mut session,
                    SessionEvent::TurnCancelled {
                        step,
                        reason: Some("cancelled".into()),
                    },
                )?;
                return Err(AgentError::Cancelled);
            }
            self.log(
                &mut session,
                SessionEvent::Proposal {
                    step,
                    tool_calls: proposal.tool_calls.len(),
                    completion: proposal.completion.is_some(),
                    usage: proposal.usage,
                    text: proposal.text.clone(),
                    reasoning: proposal.reasoning.clone(),
                    context: proposal.context_receipt.clone(),
                },
            )?;
            if let Some(cache) = proposal
                .context_receipt
                .as_ref()
                .and_then(|receipt| receipt.cache.as_ref())
            {
                let mut ledger = self
                    .cache_ledger
                    .lock()
                    .map_err(|_| AgentError::SessionState("缓存账本已被污染".into()))?;
                ledger.observe(cache);
            }
            let mut prefix_changed = proposal
                .prefix
                .as_ref()
                .is_some_and(|prefix| prefix.changed);
            let mut prefix_reasons = proposal
                .prefix
                .as_ref()
                .filter(|prefix| prefix.changed)
                .map(|prefix| prefix.reasons.clone())
                .unwrap_or_default();
            if let Some(inclusion) = proposal
                .context_receipt
                .as_ref()
                .and_then(|receipt| receipt.inclusion.as_ref())
            {
                let current = (!inclusion.prefix_fingerprint.is_empty())
                    .then_some(inclusion.prefix_fingerprint.as_str());
                let local_changed = match (self.last_prefix_fingerprint.as_deref(), current) {
                    (Some(previous), Some(current)) => previous != current,
                    (Some(_), None) => true,
                    _ => false,
                };
                if local_changed {
                    prefix_changed = true;
                    prefix_reasons.push("context_plan".into());
                }
                self.last_prefix_fingerprint = current.map(str::to_owned);
            }
            if prefix_changed {
                if prefix_reasons.is_empty() {
                    prefix_reasons.push("prefix_signal".into());
                }
                prefix_reasons.sort();
                prefix_reasons.dedup();
                self.log(
                    &mut session,
                    SessionEvent::PrefixChanged {
                        step,
                        reasons: prefix_reasons.clone(),
                        rebasis: true,
                    },
                )?;
                let detail = format!("提示前缀已变化：{prefix_reasons:?}");
                let obligation = AdmissionObligation::new(
                    ObligationKind::Rebasis,
                    &turn.task,
                    "prefix",
                    &detail,
                );
                if !rebasis.iter().any(|existing| existing.id == obligation.id) {
                    rebasis.push(obligation);
                }
            }
            merge_usage(&mut usage, proposal.usage.into_token_usage());
            if proposal.tool_calls.is_empty()
                && proposal.completion.is_none()
                && proposal.text.is_none()
                && proposal.reasoning.is_none()
            {
                return Err(AgentError::EmptyProposal);
            }
            // 收口回合工具已关（最后一步只留 complete_subtask）：模型仍然发别的
            // 工具调用、又没提交完成声明时，宿主不执行、也不记假回执——这一步只能
            // 提交或写明卡点，没交就按步数用尽收尾。Proposal 事件的 tool_calls
            // 计数即证据。带完成声明的同一提案仍然照常执行再裁决：那是“做完并
            // 交差”的一步，不是空转。
            if crate::step_budget::tools_closed(step, self.max_steps)
                && proposal.completion.is_none()
                && !proposal.tool_calls.is_empty()
            {
                let metrics = TurnMetrics::capture(
                    step + 1,
                    self.max_steps,
                    &receipts,
                    usage,
                    false,
                    started.elapsed(),
                );
                self.log(
                    &mut session,
                    SessionEvent::TurnFinished {
                        steps: step + 1,
                        complete: false,
                        metrics: Some(metrics),
                    },
                )?;
                return Err(AgentError::StepLimit {
                    limit: self.max_steps,
                });
            }

            // 一个 call_id 只能对应一个证据身份：完成裁决按 ID 过滤时，重复 ID
            // 会让旧 epoch 的回执被当成当前证据，从而用压缩前的旧结果背书完成。
            let mut turn_ids: std::collections::BTreeSet<&str> =
                self.receipt_epochs.keys().map(String::as_str).collect();
            for request in &proposal.tool_calls {
                if !turn_ids.insert(request.call_id.as_str()) {
                    return Err(AgentError::DuplicateCallId {
                        call_id: request.call_id.clone(),
                    });
                }
            }
            let parallel_batch = proposal.tool_calls.len() > 1
                && proposal
                    .tool_calls
                    .iter()
                    .all(|request| crate::tools::is_parallel_tool(&request.tool));
            let mut prepared_attempts: Vec<Option<trit_orch::Attempt>> =
                Vec::with_capacity(proposal.tool_calls.len());
            if parallel_batch {
                // 批次执行前先把每个请求落盘并把效果意图置为 Sending；崩溃后
                // 恢复器能看到所有可能已经产生副作用的请求。
                for request in &proposal.tool_calls {
                    self.log(
                        &mut session,
                        SessionEvent::ToolRequested {
                            step,
                            request: request.clone(),
                        },
                    )?;
                    if let Some((next_plan, next_snapshot, operation)) =
                        declare_effect(&plan, &snapshot, &turn.task, request)?
                    {
                        plan = next_plan;
                        snapshot = next_snapshot;
                        if let Some(observation) = snapshot.observations.get_mut(&turn.task) {
                            observation.epoch = plan
                                .task(&turn.task)
                                .map(|task| task.epoch)
                                .unwrap_or(observation.epoch);
                        }
                        self.log(
                            &mut session,
                            SessionEvent::PlanPatched {
                                revision: plan.revision(),
                                task: turn.task.clone(),
                                operation,
                            },
                        )?;
                        brief = brief_for(&plan, &snapshot, &limits, &turn.task)?;
                    }
                    let host_call = request.host_call(&turn.task);
                    let attempt = match host_call.effect_spec() {
                        Some(effect) => {
                            let attempt = ledger.prepare(&turn.task, 0, &effect.operation, 1)?;
                            ledger.mark_sending(&attempt, 1)?;
                            Some(attempt)
                        }
                        None => None,
                    };
                    prepared_attempts.push(attempt);
                }
            }
            if self.cancelled() {
                // 并行批次：请求已落盘、效果已置 Sending 但尚未执行；补记 in_doubt
                // 并把账本保守记为 Unknown，避免下一轮重派已可能产生的副作用。
                if parallel_batch {
                    for (index, request) in proposal.tool_calls.iter().enumerate() {
                        if receipts
                            .iter()
                            .any(|outcome| outcome.call_id == request.call_id)
                        {
                            continue;
                        }
                        let outcome = ToolOutcome {
                            call_id: request.call_id.clone(),
                            tool: request.tool.clone(),
                            command: request.command.clone(),
                            passed: false,
                            exit_code: None,
                            assertions: 0,
                            written_paths: Vec::new(),
                            in_doubt: true,
                            output: "轮次已取消：结果未知".into(),
                        };
                        self.log(
                            &mut session,
                            SessionEvent::ToolCompleted {
                                step,
                                outcome: outcome.clone(),
                            },
                        )?;
                        self.context_projection.append(step, &outcome);
                        if let Some(Some(attempt)) = prepared_attempts.get(index) {
                            ledger.mark_unknown(attempt, attempt.fence)?;
                        }
                    }
                }
                self.log(
                    &mut session,
                    SessionEvent::TurnCancelled {
                        step,
                        reason: Some("cancelled".into()),
                    },
                )?;
                return Err(AgentError::Cancelled);
            }
            let mut batched = if parallel_batch {
                self.tools
                    .execute_batch(&proposal.tool_calls)
                    .into_iter()
                    .map(Some)
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            self.drain_policy_events(&mut session, &mut rebasis, &turn.task)?;
            for (index, request) in proposal.tool_calls.iter().enumerate() {
                // 非并行路径逐条执行：每条请求前检查取消；并行批次已在执行前统一检查，
                // 这里不能提前返回，否则会丢掉已执行批次的回执。
                if !parallel_batch && self.cancelled() {
                    self.log(
                        &mut session,
                        SessionEvent::TurnCancelled {
                            step,
                            reason: Some("cancelled".into()),
                        },
                    )?;
                    return Err(AgentError::Cancelled);
                }
                if !parallel_batch {
                    self.log(
                        &mut session,
                        SessionEvent::ToolRequested {
                            step,
                            request: request.clone(),
                        },
                    )?;
                    if let Some((next_plan, next_snapshot, operation)) =
                        declare_effect(&plan, &snapshot, &turn.task, request)?
                    {
                        plan = next_plan;
                        snapshot = next_snapshot;
                        if let Some(observation) = snapshot.observations.get_mut(&turn.task) {
                            observation.epoch = plan
                                .task(&turn.task)
                                .map(|task| task.epoch)
                                .unwrap_or(observation.epoch);
                        }
                        self.log(
                            &mut session,
                            SessionEvent::PlanPatched {
                                revision: plan.revision(),
                                task: turn.task.clone(),
                                operation,
                            },
                        )?;
                        brief = brief_for(&plan, &snapshot, &limits, &turn.task)?;
                    }
                }
                let attempt = if parallel_batch {
                    prepared_attempts.get_mut(index).and_then(Option::take)
                } else {
                    let host_call = request.host_call(&turn.task);
                    match host_call.effect_spec() {
                        Some(effect) => {
                            let attempt = ledger.prepare(&turn.task, 0, &effect.operation, 1)?;
                            ledger.mark_sending(&attempt, 1)?;
                            Some(attempt)
                        }
                        None => None,
                    }
                };
                let outcome = if parallel_batch {
                    match batched.get_mut(index).and_then(Option::take) {
                        Some(outcome) => outcome,
                        None => self.tools.execute(request),
                    }
                } else {
                    self.tools.execute(request)
                };
                self.drain_policy_events(&mut session, &mut rebasis, &turn.task)?;
                let outcome = outcome?;
                if outcome.call_id != request.call_id {
                    return Err(AgentError::ToolMismatch {
                        expected: request.call_id.clone(),
                        actual: outcome.call_id,
                    });
                }
                if let Some(attempt) = attempt {
                    if outcome.in_doubt {
                        ledger.mark_unknown(&attempt, attempt.fence)?;
                    } else {
                        ledger.record_result(&attempt, attempt.fence, outcome.passed)?;
                    }
                }
                self.log(
                    &mut session,
                    SessionEvent::ToolCompleted {
                        step,
                        outcome: outcome.clone(),
                    },
                )?;
                self.context_projection.append(step, &outcome);
                self.receipt_epochs
                    .entry(outcome.call_id.clone())
                    .or_insert_with(|| self.context_projection.epoch());
                receipts.push(outcome);
                if matches!(
                    self.freshness_recovery,
                    crate::context_projection::FreshnessRecovery::OnVerifiedEvidence
                ) && self.context_projection.freshness() == Ternary::Unknown
                    && receipts.last().is_some_and(|outcome| {
                        outcome.passed && !outcome.in_doubt && outcome.assertions > 0
                    })
                {
                    self.context_projection.mark_freshness(Ternary::True);
                    self.log(
                        &mut session,
                        SessionEvent::ContextFreshnessRecovered {
                            step,
                            epoch: self.context_projection.epoch(),
                            freshness: Ternary::True,
                        },
                    )?;
                    if let Some(observation) = snapshot.observations.get_mut(&turn.task) {
                        observation.freshness = Ternary::True;
                    }
                    brief = brief_for(&plan, &snapshot, &limits, &turn.task)?;
                }
            }

            if let Some(claim) = &proposal.completion {
                self.log(
                    &mut session,
                    SessionEvent::CompletionClaimed {
                        step,
                        criteria: claim.criteria.clone(),
                    },
                )?;
                let active_epoch = self.context_projection.epoch();
                let evidence: Vec<ToolOutcome> =
                    if self.context_projection.freshness() != Ternary::True {
                        Vec::new()
                    } else if active_epoch == 0 {
                        receipts.clone()
                    } else {
                        receipts
                            .iter()
                            .filter(|outcome| {
                                self.receipt_epochs.get(&outcome.call_id) == Some(&active_epoch)
                            })
                            .cloned()
                            .collect()
                    };
                let journal = match self.write_claim.as_ref() {
                    Some(claim) => Some(
                        crate::journal::inspect(claim.root())
                            .map_err(|error| AgentError::Io(error.to_string()))?,
                    ),
                    None => None,
                };
                let backed = back_claim_with_journal(
                    claim,
                    &turn.task,
                    &evidence,
                    self.write_claim.as_ref(),
                    journal.as_ref(),
                    self.evidence_root.as_deref(),
                );
                let judgment = judge_completion(&brief, &backed)?;
                let complete = judgment.is_complete();
                let metrics = TurnMetrics::capture(
                    step + 1,
                    self.max_steps,
                    &receipts,
                    usage,
                    complete,
                    started.elapsed(),
                );
                self.log(
                    &mut session,
                    SessionEvent::Judgment {
                        verdict: judgment.verdict,
                        ternary: judgment.ternary,
                        violations: judgment.adherence.violations.len(),
                        complete,
                    },
                )?;
                self.log(
                    &mut session,
                    SessionEvent::TurnFinished {
                        steps: step + 1,
                        complete,
                        metrics: Some(metrics.clone()),
                    },
                )?;
                let outcome = TurnOutcome {
                    task: turn.task.clone(),
                    steps: step + 1,
                    brief,
                    receipts,
                    usage,
                    judgment,
                    effects: ledger,
                    rebasis,
                    text: proposal.text.clone(),
                    metrics,
                };
                self.observe_credit(&mut session, credit_input.as_ref(), &outcome);
                return Ok(outcome);
            }
        }

        let metrics = TurnMetrics::capture(
            self.max_steps,
            self.max_steps,
            &receipts,
            usage,
            false,
            started.elapsed(),
        );
        self.log(
            &mut session,
            SessionEvent::TurnFinished {
                steps: self.max_steps,
                complete: false,
                metrics: Some(metrics),
            },
        )?;
        Err(AgentError::StepLimit {
            limit: self.max_steps,
        })
    }
}

fn merge_usage(into: &mut TokenUsage, other: TokenUsage) {
    into.fresh = into.fresh.saturating_add(other.fresh);
    into.cached = into.cached.saturating_add(other.cached);
    into.output = into.output.saturating_add(other.output);
    into.estimated |= other.estimated;
}

/// 宿主用回执给 criterion 背书；模型不能自己声明 backed/passed。
#[cfg(test)]
fn back_claim(
    claim: &ClaimRequest,
    task: &str,
    receipts: &[ToolOutcome],
    scope: Option<&crate::permissions::WriteClaim>,
) -> CompletionClaim {
    back_claim_with_journal(claim, task, receipts, scope, None, None)
}

/// 带 mutation journal 对账的完成背书。
///
/// `in_doubt` 记录来自上次崩溃留下的未闭合写操作：它们压在某条 diff 声明的路径上时，
/// 这条声明既不能算通过、也不是单纯「证据不足」，而是账本与声明冲突（`Conflicted`）。
/// 只有与声明路径相交的存疑记录才影响该 criterion——与本轮无关的历史残留不阻断其他声明。
fn back_claim_with_journal(
    claim: &ClaimRequest,
    task: &str,
    receipts: &[ToolOutcome],
    scope: Option<&crate::permissions::WriteClaim>,
    journal: Option<&JournalReport>,
    evidence_root: Option<&std::path::Path>,
) -> CompletionClaim {
    // 所有 diff criterion 的并集就是任务愿意申报的写入面。回执里出现任何未被
    // 申报的写入（例如改了三个文件只声明一个），说明完成声明漏报，不能让
    // 剩下的 diff criterion 通过。move 是单一原子操作、两端都被 claim 校验过，
    // 其变更面天然是双向的，不按「逐文件申报」要求，避免强行要求模型把源路径
    // 也写进 diff。
    let declared: BTreeSet<&str> = claim
        .criteria
        .iter()
        .flat_map(|criterion| match &criterion.kind {
            CriterionKind::Diff { paths, .. } => {
                paths.iter().map(String::as_str).collect::<Vec<_>>()
            }
            _ => Vec::new(),
        })
        .collect();
    let has_unreported_write = receipts
        .iter()
        .filter(|outcome| outcome.tool != "move_path")
        .flat_map(|outcome| outcome.written_paths.iter())
        .any(|path| !declared.contains(path.as_str()));
    let mut used_verification_calls: BTreeSet<String> = BTreeSet::new();
    let mut criteria = Vec::with_capacity(claim.criteria.len());
    for criterion in &claim.criteria {
        let mut question = None;
        let (backed, passed, conflicted) = match &criterion.kind {
            CriterionKind::Manual => (false, false, false),
            CriterionKind::Verification { command, call_id } => {
                // 一问一回执：已经回答过别的 criterion 的调用不再复用，避免同一次
                // 执行的输出同时为多条声明自证。
                let answer = verification_backing(
                    command,
                    call_id.as_deref(),
                    receipts,
                    &used_verification_calls,
                );
                used_verification_calls.extend(answer.answered_by.iter().cloned());
                let (backed, passed, conflicted) =
                    (answer.backed, answer.passed, answer.conflicted);
                question = Some(VerificationQuestion {
                    question: verification_question(command),
                    answer: answer.answer,
                    answered_by: answer.answered_by,
                });
                (backed, passed, conflicted)
            }
            CriterionKind::Diff { paths, evidence } => {
                let (backed, passed) =
                    diff_backing(paths, evidence, receipts, scope, evidence_root);
                // 账本里还有未闭合的写操作压在声明路径上：完成声明与账本冲突，
                // 必须进 Conflicted，不能靠其余通过项把整单裁决抬成 Complete。
                if journal.is_some_and(|report| journal_conflicts(paths, report)) {
                    (true, false, true)
                } else if has_unreported_write && passed {
                    // 漏报写入时，已经「通过」的 diff 降为冲突：文件确实写了，
                    // 但完成声明不完整。
                    (true, false, false)
                } else {
                    (backed, passed, false)
                }
            }
        };
        let evidence_class = match &criterion.kind {
            CriterionKind::Manual => Some(EvidenceClass::Soft),
            _ if backed => Some(EvidenceClass::Hard),
            _ => None,
        };
        criteria.push(CriterionClaim {
            id: criterion.id.clone(),
            kind: criterion.kind.clone(),
            backed,
            passed,
            evidence_class,
            conflicted,
            question,
        });
    }
    CompletionClaim {
        task: task.to_owned(),
        criteria,
    }
}

/// 独立验证问题：不询问模型，只问宿主自己观察到的进程事实。
fn verification_question(command: &str) -> String {
    format!("命令「{command}」是否由宿主独立执行、以退出码 0 结束，并报告至少一条断言？")
}

/// `verification_backing` 的完整答案；`answer` 直接进入 criterion 的验证问题。
struct VerificationBacking {
    backed: bool,
    passed: bool,
    conflicted: bool,
    answer: Ternary,
    answered_by: Vec<String>,
}

/// 同一条命令可能被执行多次：按 `call_id` 去重后，全部回执都有真实断言、真实
/// 退出码 0 且通过才背书。既有通过又有失败时返回 `Conflicted`，不把失败洗成通过；
/// 只有失败则直接否证；缺少退出码（或退出码与 `passed` 不一致）保持未定。
fn verification_backing(
    command: &str,
    required_call_id: Option<&str>,
    receipts: &[ToolOutcome],
    used_call_ids: &BTreeSet<String>,
) -> VerificationBacking {
    let matches: Vec<&ToolOutcome> = receipts
        .iter()
        .filter(|outcome| !outcome.call_id.trim().is_empty())
        .filter(|outcome| !used_call_ids.contains(&outcome.call_id))
        .filter(|outcome| required_call_id.is_none_or(|id| outcome.call_id == id))
        .filter(|outcome| outcome.command.as_deref() == Some(command))
        .collect();
    // 同一次调用在日志里出现多次仍然只算一次，避免重复回执抬高一致率。
    let mut distinct: Vec<&ToolOutcome> = Vec::new();
    for outcome in matches {
        if !distinct.iter().any(|seen| seen.call_id == outcome.call_id) {
            distinct.push(outcome);
        }
    }
    let mut answered_by: Vec<String> = distinct
        .iter()
        .map(|outcome| outcome.call_id.clone())
        .collect();
    answered_by.sort();
    answered_by.dedup();
    if distinct.is_empty() {
        return VerificationBacking {
            backed: false,
            passed: false,
            conflicted: false,
            answer: Ternary::Unknown,
            answered_by,
        };
    }
    // 通过必须是「进程真的以 0 退出 + 非存疑 + 至少一条断言」；光有
    // `passed=true` 而没有退出码只是模型/适配层自述，不能进入通过计数。
    let passes = distinct
        .iter()
        .filter(|outcome| {
            outcome.passed
                && !outcome.in_doubt
                && outcome.assertions > 0
                && outcome.exit_code == Some(0)
        })
        .count();
    let failures = distinct
        .iter()
        .filter(|outcome| {
            !outcome.in_doubt
                && (!outcome.passed || outcome.exit_code.is_some_and(|code| code != 0))
        })
        .count();
    let ambiguous = distinct.len().saturating_sub(passes + failures);
    if failures > 0 {
        return VerificationBacking {
            backed: true,
            passed: false,
            conflicted: passes > 0,
            answer: if passes > 0 {
                Ternary::Unknown
            } else {
                Ternary::False
            },
            answered_by,
        };
    }
    let proved = passes > 0 && ambiguous == 0;
    VerificationBacking {
        backed: proved,
        passed: proved,
        conflicted: false,
        answer: if proved {
            Ternary::True
        } else {
            Ternary::Unknown
        },
        answered_by,
    }
}

/// journal 里未闭合的写操作是否压在这条声明路径上。
fn journal_conflicts(paths: &[String], report: &JournalReport) -> bool {
    report
        .in_doubt
        .iter()
        .any(|record| record.paths.iter().any(|path| paths.contains(path)))
}

/// 路径清单必须非空且全部被写入；空清单不能自证，存疑写入一律降为未定。
///
/// 有写入范围（`--write-claim` 等）时，声明的路径与回执里的实际写入都必须落在
/// claim 内：越界不是「证据不足」，而是声明与授权冲突，按 `(true, false)` 否定，
/// 避免任务把范围外的改动写进完成声明。
fn diff_backing(
    paths: &[String],
    evidence: &[DiffEvidence],
    receipts: &[ToolOutcome],
    scope: Option<&crate::permissions::WriteClaim>,
    evidence_root: Option<&std::path::Path>,
) -> (bool, bool) {
    if paths.is_empty() {
        return (false, false);
    }
    if let Some(scope) = scope {
        let out_of_scope = paths.iter().any(|path| !scope.allows_path(path))
            || receipts.iter().any(|outcome| {
                outcome
                    .written_paths
                    .iter()
                    .any(|path| !scope.allows_path(path))
            });
        if out_of_scope {
            return (true, false);
        }
    }
    let in_doubt = receipts.iter().any(|outcome| {
        outcome.in_doubt
            && outcome
                .written_paths
                .iter()
                .any(|path| paths.contains(path))
    });
    // 只有「宿主确认成功」的写回执才能证明文件已被正确改写；失败或来源缺失的
    // 回执即使记录了路径，也可能只写了一半，不能背书完成声明。
    let backed = !in_doubt
        && paths.iter().all(|path| {
            receipts.iter().any(|outcome| {
                !outcome.call_id.trim().is_empty()
                    && outcome.passed
                    && !outcome.in_doubt
                    && outcome.written_paths.contains(path)
            })
        });
    if !backed {
        return (false, false);
    }
    // 文件证据默认化：没有 workspace 根就无法复算 locator/sha256，一律保持未定；
    // 有根时每条声明路径必须恰好对应一条证据，再逐条按磁盘核对。
    let Some(root) = evidence_root else {
        return (false, false);
    };
    // 每条声明路径必须恰好对应一条证据：重复的锚点会挤掉另一条路径，
    // 让未验证的路径混过去，所以按「路径计数」而不是锚点总数判断。
    if evidence.len() != paths.len()
        || paths.iter().any(|path| {
            evidence
                .iter()
                .filter(|anchor| &anchor.path == path)
                .count()
                != 1
        })
        || evidence.iter().any(|anchor| !paths.contains(&anchor.path))
        || evidence
            .iter()
            .any(|anchor| anchor.locator.is_none() && anchor.sha256.is_none())
    {
        return (false, false);
    }
    for anchor in evidence {
        let result = trit_orch::alignment::check_file_evidence(
            root,
            &anchor.path,
            anchor.sha256.as_deref(),
            anchor.locator.as_deref(),
        );
        if result.is_err() {
            // 文件不存在、路径逃逸、哈希或定位不符，都是声明与磁盘冲突。
            return (true, false);
        }
    }
    (true, true)
}

fn declare_effect(
    plan: &Plan,
    snapshot: &Snapshot,
    task: &str,
    request: &ToolRequest,
) -> Result<Option<(Plan, Snapshot, String)>, AgentError> {
    if crate::permissions::request_is_host_read_only(request) {
        return Ok(None);
    }
    let Some(effect) = request.host_call(task).effect_spec() else {
        return Ok(None);
    };
    let Some(current) = plan.task(task) else {
        return Err(AgentError::NoBrief {
            task: task.to_owned(),
        });
    };
    let operation = effect.operation_for(task).to_owned();
    if current
        .effects
        .iter()
        .any(|existing| existing.operation_for(task) == operation)
    {
        return Ok(None);
    }
    let mut spec = current.clone();
    spec.effects.push(effect);
    let patch = PlanPatch {
        base_revision: plan.revision(),
        add: Vec::new(),
        remove: Vec::new(),
        replace: vec![spec],
    };
    let next = plan.patch(&patch, snapshot)?;
    let mut next_snapshot = snapshot.clone();
    next_snapshot.revision = next.revision();
    Ok(Some((next, next_snapshot, operation)))
}

fn brief_for(
    plan: &Plan,
    snapshot: &Snapshot,
    limits: &Limits,
    task: &str,
) -> Result<TaskBrief, AgentError> {
    let selection = plan.select_with_effects(snapshot, limits, &Ledger::new())?;
    Ok(task_brief(plan, &selection, task)?)
}

/// 供宿主检查的便捷方法：效果是否已确认。
pub fn effect_confirmed(ledger: &Ledger, operation: &str) -> bool {
    ledger.state(operation) == Some(Effect::Confirmed)
}

fn log_session(
    session: &mut Option<&mut SessionLog>,
    event: SessionEvent,
) -> Result<(), AgentError> {
    if let Some(log) = session.as_deref_mut() {
        log.append(event)?;
    }
    Ok(())
}

/// 无头运行配置：工作区权限与步数上限。
pub struct HeadlessConfig {
    pub workspace: crate::tools::WorkspaceConfig,
    pub max_steps: usize,
    pub session: Option<std::path::PathBuf>,
    pub context: ContextPolicy,
    /// 可选的写入守卫（路径 claim + 跨进程租约）。
    pub write_guard: Option<crate::permissions::WriteGuard>,
    /// 续跑：session 里最后一个 turn 未收尾时，从它的中间状态继续，而不是新起 turn。
    #[doc(hidden)]
    pub resume: bool,
    /// 宿主取消令牌：主循环在步骤与工具边界检查，取消后不再产生新副作用。
    pub cancel: Option<trit_orch::CancelToken>,
    /// 完成声明里文件证据（locator/sha256）的校验根；通常等于 workspace。
    pub evidence_root: Option<std::path::PathBuf>,
}

impl HeadlessConfig {
    pub fn new(workspace: crate::tools::WorkspaceConfig) -> Self {
        let evidence_root = Some(workspace.root.clone());
        Self {
            workspace,
            max_steps: 8,
            session: None,
            context: ContextPolicy::default(),
            write_guard: None,
            resume: false,
            cancel: None,
            evidence_root,
        }
    }
}

/// 无头运行：本地工具 + 模型提议 + 内核裁决。
pub fn run_headless<M: Model>(
    turn: TurnSpec,
    model: M,
    config: HeadlessConfig,
) -> Result<TurnOutcome, AgentError> {
    run_headless_with_policy(turn, model, config, ToolPolicy::default())
}

/// 同 [`run_headless`]，但可把 hook 求值包在工具执行器外层。
///
/// `pre_tool` 的 deny 会让工具调用直接失败；`post_tool` / turn 边界只产生警告。
pub fn run_headless_with_hooks<M: Model>(
    turn: TurnSpec,
    model: M,
    config: HeadlessConfig,
    hooks: Option<crate::extensions::HookRegistry>,
) -> Result<TurnOutcome, AgentError> {
    run_headless_with_policy(
        turn,
        model,
        config,
        ToolPolicy {
            hooks,
            ..ToolPolicy::default()
        },
    )
}

/// 同 [`run_headless`]，但按 [`ToolPolicy`] 包装工具并过滤模型目录。
pub fn run_headless_with_policy<M: Model>(
    turn: TurnSpec,
    model: M,
    config: HeadlessConfig,
    policy: ToolPolicy,
) -> Result<TurnOutcome, AgentError> {
    let claim = config.write_guard.as_ref().map(|guard| guard.claim.clone());
    let tools = crate::tools::LocalTools::new(config.workspace)?;
    let tools = crate::permissions::wrap_claim(tools, config.write_guard);
    let tools = policy.apply_with_context(tools, &turn.task, claim.clone());
    let mut host = AgentHost::new(model, tools)
        .with_max_steps(config.max_steps)
        .with_context(config.context)
        .with_write_claim(claim)
        .with_evidence_root(config.evidence_root)
        .with_cancel(config.cancel);
    if let Some(path) = config.session {
        if config.resume {
            let (mut log, records) = SessionLog::open_loaded(path)?;
            if let Some(resume) = crate::session::resume_turn(&records)?
                && resume.task == turn.task
            {
                return host.run_turn_resume_with_session(&turn, &mut log, resume);
            }
            return host.run_turn_with_session(&turn, &mut log);
        }
        let mut log = SessionLog::open_for_append(path)?;
        host.run_turn_with_session(&turn, &mut log)
    } else {
        host.run_turn(&turn)
    }
}

pub mod agent_eval;
pub mod agent_fleet;
pub mod agent_sync;
pub mod agent_topology;
#[cfg(windows)]
pub mod appcontainer;
mod auth;
pub mod background;
pub mod bedrock_stream;
pub mod browser;
pub mod cancel_guard;
pub mod checkpoint;
pub mod child_env;
pub mod concurrency_limit;
mod connection_limit;
pub mod context;
pub mod context_layers;
pub mod context_projection;
pub mod context_tools;
pub mod context_window;
pub mod cost;
pub mod credit_feed;
pub mod diagnostics;
pub mod extensions;
mod file_lock;
pub mod fleet_runner;
pub mod frontend_compat;
pub mod git_checkpoint;
pub mod git_read;
pub mod hook_tools;
mod http_read;
pub mod journal;
pub mod jsonl_layout;
pub mod lease;
pub mod mcp_http;
pub mod mcp_tools;
pub mod memory;
pub mod memory_file;
pub mod model_catalog;
pub mod model_routes;
pub mod openai;
pub mod path_safety;
pub mod peer_identity;
pub mod peer_link;
pub mod peer_notify;
pub mod peer_trust;
pub mod permissions;
pub mod plan_exec;
pub mod planner;
pub mod port_bridge;
pub mod prompts;
pub mod protocol;
pub mod provider;
pub mod provider_health;
pub mod provider_stream;
pub mod reasoning;
pub mod reasonix_wire;
pub mod remote_agent_tree;
pub mod remote_fleet;
pub mod remote_ledger;
pub mod remote_serve;
pub mod remote_subagent;
pub mod runtime_policy;
pub mod sampling;
pub mod separation;
pub mod serve;
pub mod session;
pub mod session_advance;
pub mod session_api;
pub mod session_archive;
pub mod session_callback;
pub mod session_chat;
pub mod session_detector;
pub mod session_dispatch;
pub mod session_fleet;
pub mod session_fleet_remote;
pub mod session_fleet_run;
pub mod session_index;
pub mod session_library;
pub mod session_library_store;
pub mod session_migration;
pub mod session_plan;
pub mod session_run;
pub mod session_scan;
pub mod session_stream;
pub mod session_tool_turn;
pub mod session_verify;
pub mod settings;
mod signing;
pub mod skills;
pub mod state_layer;
pub mod step_budget;
pub mod subagent_cli;
pub mod subagent_echo;
pub mod subagent_process;
pub mod supervisor;
pub mod tech_stack;
pub mod temp_cleanup;
pub mod tool_policy;
pub mod tools;
pub use agent_fleet::{
    AgentFleetError, MachineDirectory, MachinePlan, RemoteMachine, default_machine_agents,
};
pub use agent_sync::{
    AGENT_SYNC_PAGE_LIMIT, AGENT_SYNC_SCHEMA, AgentSyncError, DEFAULT_ARTIFACT_DOWNLOAD_BYTES,
    GlobalAgentRecord, GlobalAgentSnapshot, MAX_ARTIFACT_DOWNLOAD_WORKERS,
    MAX_REMOTE_ARTIFACT_BYTES, MachineAgentSync, RemoteArtifactBatch, RemoteArtifactDownload,
    RemoteArtifactDownloadFile, RemoteArtifactFile, RemoteArtifactManifest, count_global_states,
    download_remote_agent_workspace, download_remote_agent_workspace_with_options,
    download_remote_artifact_batch_with_options, fetch_all_agent_records,
    fetch_all_agent_records_with_limit, fetch_remote_agent_artifact, fetch_remote_agent_stderr,
    fetch_remote_agent_workspace, fetch_remote_agent_workspace_optional, sync_agent_fleet,
};
pub use agent_topology::{
    AgentEvent, AgentEventKind, AgentId, AgentLifecycle, AgentNode, AgentPermissions,
    AgentRegistry, AgentTaskKind, AgentTier, AgentTopologyError, MAX_AGENT_CHILDREN,
    MAX_AGENT_DEPTH, MAX_AGENT_EVENTS, MAX_AGENTS, MAX_SPAWN_BATCH, MIN_FREE_MEMORY_BYTES,
    MemoryPermit, MemoryPolicy, ModelBinding, ModelLineage, ModelSelection, ModelSnapshot,
    ModelSource, SpawnBatch, SpawnRequest, SystemMemory,
};
pub use trit_orch::{RemoteNode, RiskKey, RiskModel, RiskPrior, RiskSignal, SelectionPressure};

pub use bedrock_stream::{
    BedrockStreamAssembler, EventStreamFrame, HeaderValue, read_event_stream,
};
pub use checkpoint::{
    CHECKPOINT_SCHEMA, Checkpoint, CheckpointRecorder, CheckpointStore, CheckpointingTools,
    REWIND_JOURNAL, REWIND_SCHEMA, RewindBackup, RewindDoubt, RewindJournalReport, RewindPhase,
    RewindRecord, RewindRecoveryFailure, RewindRecoveryReport, RewindReport, RewindScope,
    rewind_session, rewind_session_with_policy,
};
pub use context::{CompactedContext, ContextPolicy, SummaryLanguage, compact_receipts};
pub use context_layers::{
    AgentContext, AutonomyPolicy, CacheClass, CacheLedger, CacheObservation, CacheReport,
    CacheSample, CacheStat, CacheTier, CacheTiers, CacheWindow, CacheWindowStats,
    CalibrationReport, CompressedContext, ContextCatalog, ContextDegradation, ContextDelivery,
    ContextDetail, ContextDocument, ContextDropReason, ContextError, ContextItem, ContextKind,
    ContextPlan, ContextReceipt, ContextRef, ContextRequest, ContextResolver, ContextScope,
    ContextSelection, ContextSpan, DroppedContext, ImpressionDelta, InMemoryContext,
    InclusionReceipt, ModelProfile, PriorImpression, ReasoningEffort, ResolvedContext, SearchOrder,
    Sensitivity, UsageCalibration, assemble_context, estimate_tokens,
};
pub use context_projection::{
    CONTEXT_PROJECTION_SCHEMA, CompactionBoundary, CompactionInput, ContextProjection,
    ContextStore, FreshnessRecovery, ProjectionEntry, ProjectionError, ProjectionView,
    replay as replay_projection,
};
pub use context_tools::{
    AgentContextPlanner, AgentContextTools, CachePressurePolicy, ContextAddRecord,
    ContextReadRecord, ContextReadTools, LowHitPolicy,
};
pub use context_window::{
    CONTEXT_WINDOW_SCHEMA, DIGEST_LINE_CHARS, DIGEST_MAX_CHARS, DroppedMessage, PlanStatus,
    WindowConfig, WindowMessage, WindowPlan, auto_compact, message_tokens, plan_prune,
    plan_summarize, prunable_tokens, window_estimate_tokens,
};
pub use credit_feed::{
    CreditFeed, CreditFeedConfig, CreditRecord, CreditSummary, PolicyAdvantage, TurnCredit,
    TurnObservation, TurnSnapshot,
};
pub use diagnostics::{
    DiagnosticsOptions, DiagnosticsReport, JournalDiagnostics, KernelVersions, LiveMcpDiagnostics,
    LiveMcpProbe, ProjectionDiagnostics, SessionDiagnostics, TOOL_CAPABILITIES, ToolCapability,
    diagnose, live_mcp_diagnostics, redact_line,
};
pub use extensions::{
    CommandRegistry, CommandSpec, HookAction, HookCommand, HookDenial, HookEvent, HookExecution,
    HookExecutor, HookRegistry, HookSpec, ParsedCommand, SkillIndex, SkillSpec,
};
pub use fleet_runner::{
    FleetJob, HeadlessFleetRunner, run_fleet, session_path, turn_spec_from_task,
    turn_spec_from_task_with_input,
};
pub use frontend_compat::{
    FeatureDecision, FeatureGate, FeatureGroupDecision, FeatureGroupSpec, FeatureNotice,
    FeatureSpec, FeatureState, FrontendCapabilities, GateReport, GateRequest, LockReason,
};
pub use git_checkpoint::{
    GitCheckpointStore, GitCheckpointingTools, rewind_session_git, rewind_session_git_with_policy,
};
pub use hook_tools::{HOOK_COMMAND_TIMEOUT, HookCommandReport, HookTools, run_command_hooks};
pub use journal::{
    BackupEntry, JOURNAL_PATH, JOURNAL_SCHEMA, JournalEntry, JournalError, JournalPhase,
    JournalRecord, JournalReport, MutationJournal, RollbackOutcome, seal_line,
};
pub use lease::{LEASE_PATH, LeaseError, OperationLease, SingleInstanceLock};
pub use mcp_tools::{McpToolClient, McpToolExecutor, McpToolRoute};
pub use memory::{MemoryEntry, MemoryHit, MemoryStore};
pub use memory_file::{MEMORY_PATH, MEMORY_SCHEMA, MemoryFile, snapshot_digest};
pub use model_catalog::{ModelSpec, builtin as model_catalog, find as find_model};
pub use model_routes::{FleetModelRoutes, TaskModelRoute};
pub use openai::{OpenAiConfig, OpenAiProvider, ReasoningMode};
pub use permissions::{
    ApprovalHost, ChannelApprover, ClaimingTools, PendingApproval, PermissionApprover,
    PermissionDecision, PermissionGate, PermissionMode, PermissionPolicy, PermissionRule,
    TerminalApprover, ToolWhitelist, WriteClaim, WriteGuard, tool_matches, wrap_claim,
};
pub use plan_exec::{
    ExecutorSetup, PlanExecuteConfig, PlanExecuteOutcome, run_plan_then_execute,
    run_plan_then_execute_with,
};
pub use planner::{PlanCollectingTools, plan_from_capture, planner_catalog_specs, planner_tools};
pub use port_bridge::{PortBridge, PortBridgeSpec};
pub use protocol::{Protocol, ProtocolStream};
pub use provider::{
    ContextPlanner, Provider, ProviderModel, ProviderRequest, ProviderResponse, ScriptedProvider,
    ToolCatalog, ToolSpec, default_tools, normalize_tool_schema, validate_tool_specs,
};
pub use provider_health::{
    ConnectionFailure, ConnectionFailureKind, ConnectionHealth, ConnectionHealthPolicy,
    ConnectionState, RetryPolicy, classify_http_status,
};
pub use provider_stream::{
    OpenAiStreamAssembler, ProviderStreamEvent, SseEvent, StreamingProvider, read_sse_events,
};
pub use reasoning::{
    DEFAULT_REASONING_POLICY, ReasoningPolicy, TaskSignals, TaskWeight, select_reasoning, weigh,
};
pub use reasonix_wire::{
    REASONIX_EVENT_KINDS, REASONIX_WIRE_VERSION, ReasonixWireProvider, WireCacheDiagnostics,
    WireContractError, WireEvent, WireFixture, WireTool, WireUsage, parse_fixture,
    parse_wire_events,
};
pub use remote_agent_tree::{
    AGENT_PAGE_PATH, AGENT_QUOTA_PATH, AGENTS_PATH, DEFAULT_AGENT_PAGE_LIMIT, MAX_AGENT_PAGE_LIMIT,
    MAX_REMOTE_AGENT_RECORDS, RemoteAgentPage, RemoteAgentQuota, RemoteAgentRecord,
    RemoteAgentState, RemoteAgentTree, RemoteAgentTreeError, fetch_remote_agent_page,
    fetch_remote_agent_page_after, fetch_remote_agent_quota, fetch_remote_agent_snapshot,
};
pub use remote_fleet::{
    MAX_HEALTH_PROBE_CONCURRENCY, RemoteAttempt, RemoteHealthFlusher, RemoteHealthReport,
    RemoteHealthScope, RemotePlanConfig, RemotePlanReport, RemoteProbeEvent, RemoteProbePhase,
    probe_remote_health_file, probe_remote_health_file_scoped,
    probe_remote_health_file_with_concurrency, run_remote_plan, run_remote_plan_with_table,
    save_remote_health_file, spawn_remote_health_flusher,
};
pub use remote_ledger::{Claim, LedgerServer, LedgerServerConfig};
pub use remote_serve::{RemoteMode, RemoteServer, RemoteServerConfig};
pub use remote_subagent::{
    CANCEL_PATH, FRAME_CONTENT_TYPE, HEALTH_PATH, IDEMPOTENCY_HEADER, IDEMPOTENCY_SCOPE_SEPARATOR,
    MAX_IDEMPOTENCY_SCOPE_LEN, MAX_RESPONSE_BYTES, RemoteReply, cancel_remote_subagent,
    idempotency_key, idempotency_scope, probe_remote_health, run_remote_subagent,
    run_remote_subagent_reply, run_remote_subagent_reply_cancellable,
    run_remote_subagent_reply_cancellable_scoped, run_remote_subagent_reply_scoped,
    validate_idempotency_scope,
};
pub use runtime_policy::{PolicyTools, admission_obligations};
pub use sampling::OpenAiSamplingHandler;
pub use separation::{
    PLAN_TOOL, READ_ONLY_TOOLS, ReadOnlyCatalog, ReadOnlyTools, SessionPaths, is_read_only_tool,
    plan_handoff_from_proposal, planner_tool_specs,
};
pub use serve::{Route, ServeConfig, ServeError, ServeHeaders, authorize, route};
pub use session::{
    GateChainPhase, GateChainRecord, SESSION_SCHEMA, Session, SessionEvent, SessionLog,
    SessionRecord, SessionState, TurnRecord, TurnResume, credit_records_from_records, recover,
    recovery_context_for_session, resume_turn,
};
pub use session_advance::{
    AdvanceDial, AdvanceOptions, AdvanceReport, SESSION_ADVANCE_SCHEMA, advance, plan_from_scan,
};
pub use session_api::{LibraryResolver, SessionApiServer};
pub use session_archive::{
    ArchiveCandidate, ArchiveOptions, ArchiveReport, ArchiveSummary, run_archive,
};
pub use session_callback::{
    CallbackItem, CallbackOptions, CallbackReport, CallbackStatus, DELEGATIONS_FILE,
    DelegationResult, SESSION_CALLBACK_SCHEMA, callback_sessions,
};
pub use session_chat::{
    ChatDriver, ChatDriverError, ChatTurnReply, ChatTurnRequest, ProviderChatDriver,
    SupervisorChatDriver, ToolTurnReport, ToolTurnRunner, build_chat_messages, reply_content,
    system_prompt,
};
pub use session_detector::{
    DetectorConfig, DetectorError, DetectorItem, DetectorOutcome, DetectorRequest,
    DetectorRunError, build_body, build_prompt, parse_body, parse_verdicts, run,
};
pub use session_dispatch::{
    AutoDispatchOptions, DispatchAction, DispatchItem, DispatchOptions, DispatchReport,
    SESSION_DISPATCH_SCHEMA, auto_dispatch, dispatch_sessions,
};
pub use session_fleet::{
    FleetTask, SESSION_FLEET_SCHEMA, SessionFleetReport, apply_budget, plan_fleet,
};
pub use session_fleet_remote::{
    RemoteFleetOptions, RemoteFleetOutcome, SESSION_FLEET_REMOTE_SCHEMA, run_remote_fleet,
};
pub use session_fleet_run::{
    FleetRunOptions, FleetRunOutcome, SESSION_FLEET_RUN_SCHEMA, build_plan, execute_fleet,
    execute_fleet_with_routes,
};
pub use session_index::{
    INDEX_SCHEMA, IndexStatus, IndexSummary, RebuildReport, SessionIndex, VerifyReport,
};
pub use session_library::{
    AttendStatus, AuditEntry, ChatMessage, Conflict, ConflictLevel, ConflictType, ContextMissItem,
    LibraryError, LibraryEvent, LibraryRef, LibraryTask, MessageLabel, MessageRole, ReviewPlan,
    SessionLibraryHub, SessionLibraryState, SwitchRecord, TaskStatus,
};
pub use session_library_store::{
    SESSION_LIBRARY_SCHEMA, SessionLibrarySnapshot, StoreError, library_file_path, load_hub,
    load_session, save_hub, save_session, session_file_name,
};
pub use session_migration::{
    CacheDropReason, ContextConflictPolicy, ContextVersion, HookDescriptor, MigrationPlan,
    MigrationPolicy, MigrationReport, MigrationTarget, SESSION_MIGRATION_SCHEMA,
    SessionMigrationBundle, SessionRole, TASK_GRAPH_MIGRATION_SCHEMA, TaskGraphMigration,
    TaskGraphMigrationItem, plan_migration, plan_task_graph,
};
pub use session_plan::{
    SESSION_PLAN_SCHEMA, SessionAction, SessionPlanItem, SessionPlanReport, plan_sessions,
};
pub use session_run::{ResumeSpec, read_resume_spec, resume_command, resume_target};
pub use session_scan::{
    LinkKind, SESSION_META_SCHEMA, SESSION_SCAN_SCHEMA, SessionEntry, SessionFormat, SessionGate,
    SessionLink, SessionMeta, SessionScanReport, SessionTask, scan_sessions, scan_sessions_cached,
    scan_sessions_roots, scan_sessions_roots_cached,
};
pub use session_stream::{encode_event, heartbeat, reconnect_hint};
pub use session_tool_turn::{SessionToolTurnRunner, report_from_outcome};
pub use session_verify::{
    CallbackVerifyReport, CheckVerdict, DelegationCheck, SESSION_VERIFY_SCHEMA, verify_callbacks,
};
pub use skills::{
    DEFAULT_MAX_DEPTH, DEFAULT_MAX_PROMPT_CHARS, DisabledSkill, ParsedSkillFile, SelectedSkill,
    ShadowedSkill, SkillPlan, SkillScan, SkillScanError, SkillScanOptions, SkillSource,
    discover_skills, discover_skills_with, parse_skill_file, plan_skills,
};
pub use state_layer::{
    AgentState, CompactionState, InProgressState, StateIssue, StateIssueCode, StateIssueSeverity,
    StateLayer, StateValidation, state_layer,
};
pub use subagent_cli::{
    CLI_AGENTS, CliAgentRun, CliAgentSpec, parse_cli_output, run_cli_agent, run_cli_agent_with_env,
};
pub use subagent_process::{
    SubagentProcessConfig, SubagentReply, run_subagent, run_subagent_reply,
    run_subagent_reply_cancellable,
};
pub use supervisor::{
    GatewaySupervisor, McpCapabilities, McpHandshake, McpLogLevel, McpNotification, McpPrompt,
    McpPromptArgument, McpPromptsCapability, McpResource, McpResourceContent, McpResourceRead,
    McpResourceTemplate, McpResourcesCapability, McpRoot, McpServerInfo, McpStatus, McpSupervisor,
    McpTool, McpToolsCapability, ProcessSpec, ProcessSupervisor, RecoveryContext, RestartPolicy,
    SamplingHandler, SupervisorConfig, SupervisorError, SupervisorLoop, SupervisorRuntime,
    SupervisorStatus,
};
pub use tool_policy::ToolPolicy;
pub use trit_policy::{
    Certificate as PolicyCertificate, FactKey, FactSet, FactValue, ObligationSubject, Policy,
    PolicyEffect, PolicyError, PolicyObligation, PolicyRule, Predicate, Trigger as PolicyTrigger,
};

#[cfg(test)]
mod claim_backing_tests;
