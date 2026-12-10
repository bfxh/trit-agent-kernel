//! 无头会话的 JSONL 事件日志：追加、加载、续写。
//!
//! 一行一个 `SessionRecord`；schema 固定，seq 单调。日志可能包含工具输出，
//! 宿主应把它当作敏感数据管理（脱敏/保留策略不在本层）。

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{
    AgentError, AgentHost, Model, ToolExecutor, ToolOutcome, ToolRequest, TurnMetrics, TurnOutcome,
};
use trit_orch::{EvidenceVerdict, Ternary, TokenUsage};
use trit_reasonix::{CriterionRequest, HostUsage, TurnSpec};

pub const SESSION_SCHEMA: u32 = 1;
/// 单个会话日志读取上限；超过时 fail closed，避免巨型文件拖垮进程。
const MAX_SESSION_LOG_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub schema: u32,
    pub seq: u64,
    pub event: SessionEvent,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEvent {
    TurnStarted {
        task: String,
        objective: String,
        max_steps: usize,
    },
    Proposal {
        step: usize,
        tool_calls: usize,
        completion: bool,
        usage: HostUsage,
        /// 模型本步的自然语言回复；只做回放与展示。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        /// 模型本步的推理内容；只做回放与展示。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<String>,
        #[serde(default)]
        context: Option<crate::context_layers::ContextReceipt>,
    },
    ToolRequested {
        step: usize,
        request: ToolRequest,
    },
    PlanPatched {
        revision: u64,
        task: String,
        operation: String,
    },
    ToolCompleted {
        step: usize,
        outcome: ToolOutcome,
    },
    PrefixChanged {
        step: usize,
        reasons: Vec<String>,
        rebasis: bool,
    },
    ContextCompacted {
        step: usize,
        dropped: usize,
        truncated: usize,
        #[serde(default)]
        retained: Option<usize>,
        #[serde(default)]
        dropped_chars: usize,
        #[serde(default)]
        truncated_chars: usize,
        #[serde(default)]
        epoch_before: Option<u64>,
        #[serde(default)]
        epoch_after: Option<u64>,
        #[serde(default)]
        freshness: Option<Ternary>,
        digest: Option<String>,
    },
    ContextFreshnessRecovered {
        step: usize,
        epoch: u64,
        freshness: Ternary,
    },
    CompletionClaimed {
        step: usize,
        criteria: Vec<CriterionRequest>,
    },
    Judgment {
        verdict: EvidenceVerdict,
        ternary: Ternary,
        violations: usize,
        complete: bool,
    },
    TurnFinished {
        steps: usize,
        complete: bool,
        /// 单轮效率指标；旧日志没有该字段时为 `None`。
        #[serde(default)]
        metrics: Option<TurnMetrics>,
    },
    /// 宿主取消：回合已收口但未完成；`resume` 不会重跑。
    TurnCancelled {
        step: usize,
        /// 取消来源（`ctrl-c` / `cancelled`）；旧日志缺省为 `None`。
        #[serde(default)]
        reason: Option<String>,
    },
    /// 一轮反事实信用结论；只落摘要，不把可回放轨迹写进日志。
    CreditObserved {
        task: String,
        verdict: Ternary,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        net_bp: Option<i64>,
        band_bp: i64,
    },
    /// 门链结论：派发前（`pre`）或 run 后复核（`post`）。
    ///
    /// 事件刻意只带判定摘要，不带完整报告；完整报告用 `report` 指向落盘路径。
    GateChain {
        phase: GateChainPhase,
        status: String,
        exit: i32,
        #[serde(default)]
        failed_at: Option<String>,
        #[serde(default)]
        failures: usize,
        #[serde(default)]
        passed: usize,
        #[serde(default)]
        blocked: usize,
        #[serde(default)]
        unknown: usize,
        #[serde(default)]
        skipped: usize,
        #[serde(default)]
        report: Option<String>,
    },
    /// 一次运行时策略判定；证书里的命令文本已替换为摘要。
    PolicyDecided {
        certificate: trit_policy::Certificate,
    },
}

/// 门链在 run 前后两个阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateChainPhase {
    Pre,
    Post,
}

#[derive(Debug)]
pub struct SessionLog {
    path: PathBuf,
    seq: u64,
    /// 懒打开的追加句柄；避免每个事件都重新 open/create_dir。
    file: Option<std::fs::File>,
}

impl Clone for SessionLog {
    fn clone(&self) -> Self {
        Self {
            path: self.path.clone(),
            seq: self.seq,
            file: None,
        }
    }
}

impl SessionLog {
    /// 打开或创建日志；已有日志会完整校验并续上 seq。
    ///
    /// 只追加、不需要历史时优先用 [`Self::open_for_append`]，避免每次
    /// 都把整个 JSONL 读进内存。
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, AgentError> {
        Ok(Self::open_loaded(path)?.0)
    }

    /// 一次读取同时返回日志和全部记录，供 resume / rewind 这类本来就
    /// 需要历史的路径使用，避免 `open()` 后再 `load()` 重复读一遍。
    pub fn open_loaded(path: impl Into<PathBuf>) -> Result<(Self, Vec<SessionRecord>), AgentError> {
        let path = path.into();
        let records = read_records(&path)?;
        let seq = records.last().map_or(0, |record| record.seq);
        let log = Self {
            path,
            seq,
            file: None,
        };
        Ok((log, records))
    }

    /// 打开或创建日志，只读取最后一条记录以续上 seq；用于只追加路径。
    ///
    /// 这里不解析历史行；需要完整校验或历史时用 [`Self::open`] /
    /// [`Self::load`]。最后一条记录损坏、schema 不匹配或无法定位时，
    /// 回退到完整读取以保留原有的精确诊断。
    pub fn open_for_append(path: impl Into<PathBuf>) -> Result<Self, AgentError> {
        let path = path.into();
        let seq = read_last_seq(&path)?;
        Ok(Self {
            path,
            seq,
            file: None,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn append(&mut self, event: SessionEvent) -> Result<u64, AgentError> {
        if self.file.is_none() {
            if let Some(parent) = self.path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent).map_err(|error| self.io(error))?;
            }
            let file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .map_err(|error| self.io(error))?;
            self.file = Some(file);
        }
        self.seq = self.seq.saturating_add(1);
        let record = SessionRecord {
            schema: SESSION_SCHEMA,
            seq: self.seq,
            event,
        };
        let line = serde_json::to_string(&record).map_err(|error| AgentError::SessionIo {
            path: self.path.display().to_string(),
            message: error.to_string(),
        })?;
        writeln!(self.file.as_mut().expect("opened above"), "{line}")
            .map_err(|error| self.io(error))?;
        Ok(self.seq)
    }

    pub fn load(&self) -> Result<Vec<SessionRecord>, AgentError> {
        read_records(&self.path)
    }

    /// 读取日志，并返回这次实际解析的字节数。
    /// 会话索引用它记录精确的消费偏移，避免构建期间有新追加时漏读或重读。
    pub fn load_with_offset(&self) -> Result<(Vec<SessionRecord>, u64), AgentError> {
        read_records_with_offset(&self.path)
    }

    /// 截断到 `turn` 之前；保留前面完整的 turn，返回删除的事件数。
    pub fn truncate_before_turn(&mut self, turn: usize) -> Result<usize, AgentError> {
        self.file = None;
        let records = self.load()?;
        let mut seen = 0;
        let mut cut = None;
        for (index, record) in records.iter().enumerate() {
            if matches!(record.event, SessionEvent::TurnStarted { .. }) {
                if seen == turn {
                    cut = Some(index);
                    break;
                }
                seen += 1;
            }
        }
        let cut = cut
            .ok_or_else(|| AgentError::SessionState(format!("rewind turn {turn} out of range")))?;
        let kept = &records[..cut];
        let mut text = String::new();
        for record in kept {
            let line = serde_json::to_string(record)
                .map_err(|error| AgentError::SessionState(format!("session encode: {error}")))?;
            text.push_str(&line);
            text.push('\n');
        }
        let temporary =
            self.path
                .with_extension(format!("tmp.{}.{}", std::process::id(), self.seq));
        {
            // 先落盘并 fsync，再原子替换；崩溃时宁可保留旧文件，也不留半份会话。
            let mut file = std::fs::File::create(&temporary).map_err(|error| self.io(error))?;
            file.write_all(text.as_bytes())
                .map_err(|error| self.io(error))?;
            file.sync_all().map_err(|error| self.io(error))?;
        }
        let mut attempt = 0;
        loop {
            match std::fs::rename(&temporary, &self.path) {
                Ok(()) => break,
                // 目标被占用（杀软/别的进程）时绝不能先删原日志：删掉之后重试仍可能失败，
                // 会话历史就彻底丢了。rename 本身就是「替换已存在」，退避重试即可。
                Err(_) if attempt < 2 => {
                    attempt += 1;
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(error) => return Err(self.io(error)),
            }
        }
        self.seq = kept.last().map_or(0, |record| record.seq);
        Ok(records.len() - kept.len())
    }

    fn io(&self, error: std::io::Error) -> AgentError {
        AgentError::SessionIo {
            path: self.path.display().to_string(),
            message: error.to_string(),
        }
    }
}

/// 从 session log 重建 supervisor 恢复包（状态层 + 日志中的 cache 观测）。
pub fn recovery_context_for_session(
    path: &Path,
) -> Result<crate::supervisor::RecoveryContext, AgentError> {
    let records = read_records(path)?;
    Ok(crate::supervisor::RecoveryContext {
        session_id: Some(path.display().to_string()),
        state: Some(crate::state_layer::state_layer(&records)),
        hooks: Vec::new(),
        cache: Some(cache_ledger_from_records(&records)),
        gate_chains: gate_chains_from_records(&records),
        credits: credit_records_from_records(&records),
    })
}

/// 从事件里提取门链历史；不校验 turn 状态，供恢复包使用。
pub fn gate_chains_from_records(records: &[SessionRecord]) -> Vec<GateChainRecord> {
    records
        .iter()
        .filter_map(|record| gate_chain_record(&record.event))
        .collect()
}

/// 从事件里提取逐轮信用结论，供恢复包与 fleet 汇总使用。
pub fn credit_records_from_records(
    records: &[SessionRecord],
) -> Vec<crate::credit_feed::CreditRecord> {
    records
        .iter()
        .filter_map(|record| match &record.event {
            SessionEvent::CreditObserved {
                task,
                verdict,
                net_bp,
                band_bp,
            } => Some(crate::credit_feed::CreditRecord {
                task: task.clone(),
                verdict: *verdict,
                net_bp: *net_bp,
                band_bp: *band_bp,
            }),
            _ => None,
        })
        .collect()
}

pub(crate) fn gate_chain_record(event: &SessionEvent) -> Option<GateChainRecord> {
    match event {
        SessionEvent::GateChain {
            phase,
            status,
            exit,
            failed_at,
            failures,
            passed,
            blocked,
            unknown,
            skipped,
            report,
        } => Some(GateChainRecord {
            phase: *phase,
            status: status.clone(),
            exit: *exit,
            failed_at: failed_at.clone(),
            failures: *failures,
            passed: *passed,
            blocked: *blocked,
            unknown: *unknown,
            skipped: *skipped,
            report: report.clone(),
        }),
        _ => None,
    }
}

fn read_last_seq(path: &Path) -> Result<u64, AgentError> {
    match read_last_record(path) {
        Ok(Some(record)) => Ok(record.seq),
        Ok(None) => Ok(0),
        // 尾记录损坏 / schema 不匹配 / 窗口异常：回退完整读取，
        // 保留原有的行号与错误类型。
        Err(_) => {
            let records = read_records(path)?;
            Ok(records.last().map_or(0, |record| record.seq))
        }
    }
}

/// 只读取最后一个非空 JSONL 记录；文件不存在或全为空白时返回 `None`。
///
/// 从文件尾部按窗口向前找最后一行，窗口从 64 KiB 起按需翻倍，记录本身
/// 很大时仍能读到完整一行。解析/校验失败由调用方决定是否回退完整读取。
fn read_last_record(path: &Path) -> Result<Option<SessionRecord>, AgentError> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(AgentError::SessionIo {
                path: path.display().to_string(),
                message: error.to_string(),
            });
        }
    };
    if metadata.len() > MAX_SESSION_LOG_BYTES {
        return Err(AgentError::SessionState(format!(
            "session 日志过大：{} 字节",
            metadata.len()
        )));
    }
    if metadata.len() == 0 {
        return Ok(None);
    }

    let len = metadata.len();
    let mut file = File::open(path).map_err(|error| AgentError::SessionIo {
        path: path.display().to_string(),
        message: error.to_string(),
    })?;
    let mut window = 64 * 1024_u64;
    loop {
        let start = len.saturating_sub(window);
        let size = (len - start) as usize;
        let mut chunk = vec![0_u8; size];
        file.seek(SeekFrom::Start(start))
            .and_then(|_| file.read_exact(&mut chunk))
            .map_err(|error| AgentError::SessionIo {
                path: path.display().to_string(),
                message: error.to_string(),
            })?;

        let trimmed_end = chunk
            .iter()
            .rposition(|byte| !byte.is_ascii_whitespace())
            .map_or(0, |index| index + 1);
        if trimmed_end == 0 {
            if start == 0 {
                return Ok(None);
            }
            window = (window.saturating_mul(2)).min(len);
            continue;
        }

        let body = &chunk[..trimmed_end];
        let line_start = body
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |index| index + 1);
        if line_start == 0 && start > 0 {
            window = (window.saturating_mul(2)).min(len);
            continue;
        }

        let line = &body[line_start..];
        let record: SessionRecord =
            serde_json::from_slice(line).map_err(|error| AgentError::SessionParse {
                path: path.display().to_string(),
                line: 0,
                message: format!("最后一条 session 记录：{error}"),
            })?;
        if record.schema != SESSION_SCHEMA {
            return Err(AgentError::SessionSchema {
                path: path.display().to_string(),
                found: record.schema,
                expected: SESSION_SCHEMA,
            });
        }
        return Ok(Some(record));
    }
}

fn read_records(path: &Path) -> Result<Vec<SessionRecord>, AgentError> {
    read_records_with_offset(path).map(|(records, _)| records)
}

fn read_records_with_offset(path: &Path) -> Result<(Vec<SessionRecord>, u64), AgentError> {
    // 会话日志可写：换成 symlink / junction 就能把读取引到 workspace 外。
    if let Ok(metadata) = std::fs::symlink_metadata(path)
        && crate::tools::is_reparse_point(&metadata)
    {
        return Err(AgentError::SessionState(format!(
            "会话日志 {} 是 symlink 或 junction",
            path.display()
        )));
    }
    if let Ok(metadata) = std::fs::metadata(path)
        && metadata.len() > MAX_SESSION_LOG_BYTES
    {
        return Err(AgentError::SessionState(format!(
            "session 日志过大：{} 字节",
            metadata.len()
        )));
    }
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
        Err(error) => {
            return Err(AgentError::SessionIo {
                path: path.display().to_string(),
                message: error.to_string(),
            });
        }
    };
    let offset = text.len() as u64;
    let mut records: Vec<SessionRecord> = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let record: SessionRecord =
            serde_json::from_str(line).map_err(|error| AgentError::SessionParse {
                path: path.display().to_string(),
                line: index + 1,
                message: error.to_string(),
            })?;
        if record.schema != SESSION_SCHEMA {
            return Err(AgentError::SessionSchema {
                path: path.display().to_string(),
                found: record.schema,
                expected: SESSION_SCHEMA,
            });
        }
        if let Some(previous) = records.last()
            && record.seq <= previous.seq
        {
            return Err(AgentError::SessionParse {
                path: path.display().to_string(),
                line: index + 1,
                message: format!("seq {} is not greater than {}", record.seq, previous.seq),
            });
        }
        records.push(record);
    }
    Ok((records, offset))
}

/// 从已有事件恢复出的多轮会话状态。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionState {
    pub turns: Vec<TurnRecord>,
    pub usage: TokenUsage,
    /// 门链结论历史（按出现顺序）；`recover` 从 `GateChain` 事件填充。
    pub gate_chains: Vec<GateChainRecord>,
}

/// 一条门链结论，字段与 `SessionEvent::GateChain` 对应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateChainRecord {
    pub phase: GateChainPhase,
    pub status: String,
    pub exit: i32,
    pub failed_at: Option<String>,
    pub failures: usize,
    pub passed: usize,
    pub blocked: usize,
    pub unknown: usize,
    pub skipped: usize,
    pub report: Option<String>,
}

impl GateChainRecord {
    /// 这一条门链结论是否放行：`exit == 0` 且 `status` 是 `passed` / `aligned`。
    pub fn passed(&self) -> bool {
        self.exit == 0 && matches!(self.status.as_str(), "passed" | "aligned")
    }
}

impl SessionState {
    pub fn next_turn(&self) -> usize {
        self.turns.len()
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TurnRecord {
    pub task: String,
    pub objective: String,
    pub steps: usize,
    pub verdict: Option<EvidenceVerdict>,
    pub ternary: Option<Ternary>,
    pub complete: bool,
    pub finished: bool,
    pub usage: TokenUsage,
    pub tool_calls: usize,
    pub criteria: usize,
    pub metrics: Option<TurnMetrics>,
}

/// 崩溃恢复点：最后一个没有 `TurnFinished` 的 turn 的中间状态。
///
/// 只携带「确定发生过」的事实：已发出的请求、按 `call_id` 索引的确定回执、
/// 已消耗 token、以及重放出来的上下文投影。请求发出但没落回执的那一条
/// 不在 `outcomes` 里——调用方必须把它当成结果未知（`in_doubt`），
/// 不能重放、也不能算成功。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TurnResume {
    pub task: String,
    pub objective: String,
    /// 已发出的工具请求，按事件顺序。
    pub requests: Vec<ToolRequest>,
    /// 按 `call_id` 索引的确定回执；缺项表示该请求结果未知。
    pub outcomes: std::collections::BTreeMap<String, ToolOutcome>,
    /// 该 turn 已消耗的 token。
    pub usage: TokenUsage,
    /// 下一个要执行的 step 序号。
    pub next_step: usize,
    /// 断点所在的 step（`next_step` 是它重跑还是推进，取决于是否有未确定的请求）。
    pub step: usize,
    /// 本 turn 早期步骤的提议历史，回放给模型。
    pub history: Vec<crate::TurnStepRecord>,
    /// 从事件重放出来的上下文投影。
    pub projection: crate::context_projection::ContextProjection,
}

impl TurnResume {
    /// 结果确定的回执，按请求顺序。
    pub fn receipts(&self) -> Vec<ToolOutcome> {
        self.requests
            .iter()
            .filter_map(|request| self.outcomes.get(&request.call_id).cloned())
            .collect()
    }

    /// 发出后崩溃、结果未知的请求，按请求顺序。
    pub fn unsettled(&self) -> Vec<&ToolRequest> {
        self.requests
            .iter()
            .filter(|request| !self.outcomes.contains_key(&request.call_id))
            .collect()
    }
}

/// 找出最后一个未完成 turn 的恢复点；没有未完成 turn 时返回 `None`。
///
/// 只有最后一个 `TurnStarted` 之后完全没有 `TurnFinished` / `TurnCancelled`
/// 才可恢复：中途夹着已收尾（含取消）的 turn 会让「同一 turn 的中间状态」失去意义。
pub fn resume_turn(records: &[SessionRecord]) -> Result<Option<TurnResume>, AgentError> {
    let Some(start) = records
        .iter()
        .rposition(|record| matches!(record.event, SessionEvent::TurnStarted { .. }))
    else {
        return Ok(None);
    };
    let tail = &records[start..];
    if tail.iter().any(|record| {
        matches!(
            record.event,
            SessionEvent::TurnFinished { .. } | SessionEvent::TurnCancelled { .. }
        )
    }) {
        return Ok(None);
    }
    let Some(SessionEvent::TurnStarted {
        task,
        objective,
        max_steps: _,
    }) = tail.first().map(|record| &record.event)
    else {
        return Ok(None);
    };

    let mut resume = TurnResume {
        task: task.clone(),
        objective: objective.clone(),
        projection: crate::context_projection::replay(records)
            .map_err(|error| AgentError::SessionState(format!("context projection: {error}")))?,
        ..TurnResume::default()
    };
    let mut last_step = 0usize;
    let mut history: Vec<crate::TurnStepRecord> = Vec::new();
    let mut request_ids: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    let mut outcome_ids: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    for record in tail {
        match &record.event {
            SessionEvent::Proposal {
                step, usage, text, ..
            } => {
                last_step = *step;
                add_usage(&mut resume.usage, usage.into_token_usage());
                if let Some(text) = text {
                    match history.iter_mut().find(|record| record.step == *step) {
                        Some(record) => record.text = Some(text.clone()),
                        None => history.push(crate::TurnStepRecord {
                            step: *step,
                            requests: Vec::new(),
                            claimed: false,
                            text: Some(text.clone()),
                        }),
                    }
                }
            }
            SessionEvent::ToolRequested { step, request } => {
                last_step = *step;
                // 一个 turn 内 call_id 必须唯一：回执按 call_id 认领，复用会让后发的
                // 请求拿到别人的结果、把结果未知的请求当成已收口。宿主写日志时已经
                // 用 DuplicateCallId 拦过，这里对读到的日志再 fail closed 一次。
                if !request_ids.insert(request.call_id.as_str()) {
                    return Err(AgentError::SessionState(format!(
                        "turn 内 call_id {} 重复出现，无法按 call_id 认领回执",
                        request.call_id
                    )));
                }
                resume.requests.push(request.clone());
                match history.iter_mut().find(|record| record.step == *step) {
                    Some(record) => record.requests.push(request.clone()),
                    None => history.push(crate::TurnStepRecord {
                        step: *step,
                        requests: vec![request.clone()],
                        claimed: false,
                        text: None,
                    }),
                }
            }
            SessionEvent::CompletionClaimed { step, .. } => {
                last_step = *step;
                match history.iter_mut().find(|record| record.step == *step) {
                    Some(record) => record.claimed = true,
                    None => history.push(crate::TurnStepRecord {
                        step: *step,
                        requests: Vec::new(),
                        claimed: true,
                        text: None,
                    }),
                }
            }
            SessionEvent::ToolCompleted { step, outcome } => {
                last_step = *step;
                if !outcome_ids.insert(outcome.call_id.as_str()) {
                    return Err(AgentError::SessionState(format!(
                        "turn 内 call_id {} 的回执重复出现",
                        outcome.call_id
                    )));
                }
                resume
                    .outcomes
                    .entry(outcome.call_id.clone())
                    .or_insert_with(|| outcome.clone());
            }
            _ => {}
        }
    }
    history.sort_by_key(|record| record.step);
    resume.history = history;
    // 断点落在某个 step 的工具执行中间：该 step 还没跑完，重跑它的 proposal，
    // 模型会看到结果未知的那条请求，再由它决定是否重试。
    resume.step = last_step;
    resume.next_step = if resume.unsettled().is_empty() {
        last_step.saturating_add(1)
    } else {
        last_step
    };
    Ok(Some(resume))
}

/// 从 JSONL 事件重建会话；未收到 `TurnFinished` 的 turn 标记为未完成。
pub fn recover(records: &[SessionRecord]) -> Result<SessionState, AgentError> {
    let mut state = SessionState::default();
    let mut current: Option<TurnRecord> = None;
    for record in records {
        match &record.event {
            SessionEvent::TurnStarted {
                task, objective, ..
            } => {
                if let Some(previous) = current.take() {
                    state.turns.push(previous);
                }
                current = Some(TurnRecord {
                    task: task.clone(),
                    objective: objective.clone(),
                    ..TurnRecord::default()
                });
            }
            SessionEvent::Proposal {
                tool_calls, usage, ..
            } => {
                let Some(turn) = current.as_mut() else {
                    return Err(AgentError::SessionState("proposal outside a turn".into()));
                };
                turn.tool_calls += tool_calls;
                let usage = usage.into_token_usage();
                add_usage(&mut turn.usage, usage);
                add_usage(&mut state.usage, usage);
            }
            SessionEvent::CompletionClaimed { criteria, .. } => {
                if let Some(turn) = current.as_mut() {
                    turn.criteria = criteria.len();
                }
            }
            SessionEvent::Judgment {
                verdict,
                ternary,
                complete,
                ..
            } => {
                if let Some(turn) = current.as_mut() {
                    turn.verdict = Some(*verdict);
                    turn.ternary = Some(*ternary);
                    turn.complete = *complete;
                }
            }
            SessionEvent::TurnFinished {
                steps,
                complete,
                metrics,
            } => {
                let Some(mut turn) = current.take() else {
                    return Err(AgentError::SessionState(
                        "turn finished without a start".into(),
                    ));
                };
                turn.steps = *steps;
                turn.complete = *complete;
                turn.finished = true;
                turn.metrics = metrics.clone();
                state.turns.push(turn);
            }
            SessionEvent::GateChain { .. } => {
                if let Some(record) = gate_chain_record(&record.event) {
                    state.gate_chains.push(record);
                }
            }
            _ => {}
        }
    }
    if let Some(turn) = current {
        state.turns.push(turn);
    }
    Ok(state)
}

/// 文件支撑的多轮会话：自动恢复历史，并在同一 log 上续写。
pub struct Session<M, T> {
    host: AgentHost<M, T>,
    log: SessionLog,
    state: SessionState,
}

impl<M: Model, T: ToolExecutor> Session<M, T> {
    pub fn open(model: M, tools: T, path: impl Into<PathBuf>) -> Result<Self, AgentError> {
        let log = SessionLog::open(path)?;
        let records = log.load()?;
        let state = recover(&records)?;
        let cache_ledger =
            std::sync::Arc::new(std::sync::Mutex::new(cache_ledger_from_records(&records)));
        let credit =
            crate::credit_feed::CreditFeed::new(crate::credit_feed::CreditFeedConfig::default())?;
        Ok(Self {
            host: AgentHost::new(model, tools)
                .with_cache_ledger(cache_ledger)
                .with_credit_feed(Some(credit)),
            log,
            state,
        })
    }

    pub fn with_max_steps(mut self, max_steps: usize) -> Self {
        self.host = self.host.with_max_steps(max_steps);
        self
    }

    pub fn with_context(mut self, context: crate::ContextPolicy) -> Self {
        self.host = self.host.with_context(context);
        self
    }

    /// 替换或关闭信用接线；默认开启一套内置策略的累计学习器。
    pub fn with_credit_feed(mut self, feed: Option<crate::CreditFeed>) -> Self {
        self.host = self.host.with_credit_feed(feed);
        self
    }

    pub fn credit_feed(&self) -> Option<&crate::CreditFeed> {
        self.host.credit_feed()
    }

    /// 把任务级写入范围透传给宿主的完成裁决。
    pub fn with_write_claim(mut self, claim: Option<crate::permissions::WriteClaim>) -> Self {
        self.host = self.host.with_write_claim(claim);
        self
    }

    /// 把 workspace 根透传给完成裁决的文件证据校验。
    pub fn with_evidence_root(mut self, root: Option<PathBuf>) -> Self {
        self.host = self.host.with_evidence_root(root);
        self
    }

    pub fn state(&self) -> &SessionState {
        &self.state
    }

    pub fn log(&self) -> &SessionLog {
        &self.log
    }

    pub fn state_layer(&self) -> Result<crate::state_layer::StateLayer, AgentError> {
        Ok(crate::state_layer::state_layer(&self.log.load()?))
    }

    pub fn validate_state(&self) -> Result<crate::state_layer::StateValidation, AgentError> {
        Ok(self.state_layer()?.validation)
    }

    /// supervisor 重连时可发送的恢复包；hooks 由宿主从迁移 bundle 补充。
    pub fn recovery_context(&self) -> Result<crate::supervisor::RecoveryContext, AgentError> {
        let cache = Some(
            self.cache_ledger()
                .lock()
                .map_err(|_| AgentError::SessionState("cache ledger is poisoned".into()))?
                .clone(),
        );
        Ok(crate::supervisor::RecoveryContext {
            session_id: Some(self.log.path().display().to_string()),
            state: Some(self.state_layer()?),
            hooks: Vec::new(),
            cache,
            gate_chains: self.state().gate_chains.clone(),
            credits: credit_records_from_records(&self.log.load()?),
        })
    }

    pub fn cache_ledger(
        &self,
    ) -> std::sync::Arc<std::sync::Mutex<crate::context_layers::CacheLedger>> {
        self.host.cache_ledger()
    }

    pub fn with_cache_ledger(
        mut self,
        cache_ledger: std::sync::Arc<std::sync::Mutex<crate::context_layers::CacheLedger>>,
    ) -> Self {
        let replay = self.host.cache_ledger();
        if let (Ok(replay), Ok(mut target)) = (replay.lock(), cache_ledger.lock()) {
            target.merge(&replay);
        }
        self.host = self.host.with_cache_ledger(cache_ledger);
        self
    }

    pub fn run_turn(&mut self, turn: &TurnSpec) -> Result<TurnOutcome, AgentError> {
        let index = self.state.next_turn();
        self.host.begin_turn(index, &turn.objective)?;
        let result = self.host.run_turn_with_session(turn, &mut self.log);
        let complete = result
            .as_ref()
            .map(|outcome| outcome.judgment.is_complete())
            .unwrap_or(false);
        let end = self.host.end_turn(complete);
        self.state = recover(&self.log.load()?)?;
        let outcome = result?;
        end?;
        Ok(outcome)
    }

    /// 从最后一个未完成 turn 的断点续跑；不追加第二个 `TurnStarted`。
    pub fn run_turn_resume(
        &mut self,
        turn: &TurnSpec,
        resume: TurnResume,
    ) -> Result<TurnOutcome, AgentError> {
        let result = self
            .host
            .run_turn_resume_with_session(turn, &mut self.log, resume);
        let complete = result
            .as_ref()
            .map(|outcome| outcome.judgment.is_complete())
            .unwrap_or(false);
        let end = self.host.end_turn(complete);
        self.state = recover(&self.log.load()?)?;
        let outcome = result?;
        end?;
        Ok(outcome)
    }

    /// 删除 `turn` 及之后的会话事件；`turn` 是 0-based 的已存在 turn。
    pub fn truncate_before_turn(&mut self, turn: usize) -> Result<usize, AgentError> {
        self.log.truncate_before_turn(turn)?;
        let records = self.log.load()?;
        self.state = recover(&records)?;
        let rebuilt = cache_ledger_from_records(&records);
        if let Ok(mut ledger) = self.host.cache_ledger().lock() {
            *ledger = rebuilt;
        }
        Ok(self.state.turns.len())
    }
}

fn cache_ledger_from_records(records: &[SessionRecord]) -> crate::context_layers::CacheLedger {
    let mut ledger = crate::context_layers::CacheLedger::default();
    for record in records {
        if let SessionEvent::Proposal {
            context: Some(receipt),
            ..
        } = &record.event
            && let Some(cache) = &receipt.cache
        {
            ledger.observe(cache);
        }
    }
    ledger
}

fn add_usage(into: &mut TokenUsage, usage: TokenUsage) {
    into.fresh = into.fresh.saturating_add(usage.fresh);
    into.cached = into.cached.saturating_add(usage.cached);
    into.output = into.output.saturating_add(usage.output);
    into.estimated |= usage.estimated;
}
