//! DeepSeek-Reasonix 的 Rust 宿主适配层。
//!
//! 只做两件事：把宿主 usage / criterion / tool call 映射成 `trit-orch` 的事实，
//! 以及把完成声明裁决成三值 / Belnap 判定。不做 I/O、不调用模型、不读系统时钟。

use serde::{Deserialize, Serialize};
use trit_orch::{
    AdherenceReport, AdherenceViolation, AdmissionObligation, CheckReport, CheckResult, EffectSpec,
    EvidenceClass, EvidenceRails, EvidenceSpec, EvidenceVerdict, ObligationKind, Observation,
    Phase, Resources, Task, TaskBrief, TaskGuidance, TaskSpec, Ternary, TokenUsage,
    check_adherence,
};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AdapterError {
    #[error("completion claim task {claim} does not match brief task {brief}")]
    TaskMismatch { claim: String, brief: String },
}

/// Reasonix 的 usage 事件；cache hit/miss 来自供应商。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cache_hit_tokens: u64,
    pub cache_miss_tokens: u64,
    /// 供应商未返回精确用量时为 true。
    #[serde(default)]
    pub estimated: bool,
}

impl HostUsage {
    /// 把宿主 usage 映射为内核口径。
    ///
    /// 有 hit/miss 时以它们为准（prompt 可能是聚合值）；没有时把 prompt 全部当 fresh。
    pub fn into_token_usage(self) -> TokenUsage {
        let (fresh, cached) = if self.cache_hit_tokens == 0 && self.cache_miss_tokens == 0 {
            (self.prompt_tokens, 0)
        } else {
            (self.cache_miss_tokens, self.cache_hit_tokens)
        };
        TokenUsage {
            fresh,
            cached,
            output: self.completion_tokens,
            estimated: self.estimated,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffEvidence {
    pub path: String,
    /// 行号/片段定位：`Lx`、`Lx-Ly` 或 `text:<片段>`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locator: Option<String>,
    /// 文件内容哈希；与 locator 至少给一个（宿主配置了 workspace 时强制）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum CriterionKind {
    Verification {
        command: String,
        /// 可选：把这条声明绑定到具体的工具回执；缺省时按命令文本匹配（旧行为）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
    },
    Diff {
        paths: Vec<String>,
        /// 每条路径的定位/哈希证据；宿主有 workspace 根时逐条核对。
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        evidence: Vec<DiffEvidence>,
    },
    /// 人工说明不能自证；只能作为 Inconclusive。
    Manual,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CriterionClaim {
    pub id: String,
    pub kind: CriterionKind,
    /// 宿主回执是否真的记录了这条 criterion（命令跑过 / 路径被观察）。
    pub backed: bool,
    /// 回执本身是否成功；未背书时忽略。
    pub passed: bool,
    /// 宿主判定的证据类别；`None` 表示没有可用证据（旧 session 缺省时按 kind 兼容）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_class: Option<EvidenceClass>,
    /// 宿主账本与声明冲突（例如未闭合的写操作压在声明路径上）。
    /// 冲突不是「证据不足」：即使回执看起来通过，也不能算完成。
    #[serde(default)]
    pub conflicted: bool,
    /// Verification criterion 的独立验证问题与宿主答案；不由模型填写。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<VerificationQuestion>,
}

/// 宿主为一条 Verification criterion 生成的独立验证问题。
///
/// `answer` 只来自回执（进程退出码、断言数、是否存疑），不来自模型自述；
/// `answered_by` 记录实际回答该问题的调用，便于审计「一问一回执」。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationQuestion {
    pub question: String,
    pub answer: Ternary,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answered_by: Vec<String>,
}

/// 模型提交的完成请求；`backed/passed` 由宿主回执填写，模型不能自证。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimRequest {
    pub criteria: Vec<CriterionRequest>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CriterionRequest {
    pub id: String,
    pub kind: CriterionKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionClaim {
    pub task: String,
    pub criteria: Vec<CriterionClaim>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionJudgment {
    pub verdict: EvidenceVerdict,
    /// `Proved -> True`、`Refuted -> False`、`Neither/Conflicted -> Unknown`。
    pub ternary: Ternary,
    pub rails: EvidenceRails,
    pub adherence: AdherenceReport,
}

impl CompletionJudgment {
    pub fn is_complete(&self) -> bool {
        self.verdict == EvidenceVerdict::Proved
    }

    pub fn is_refuted(&self) -> bool {
        self.verdict == EvidenceVerdict::Refuted
    }

    pub fn is_conflicted(&self) -> bool {
        self.verdict == EvidenceVerdict::Conflicted
    }
}

impl CriterionClaim {
    /// 这条 claim 的有效证据类别。`Manual` 永远是软证据；旧 session 没有显式类别时，
    /// `Verification` / `Diff` 按旧行为视为硬证据。
    pub fn effective_evidence_class(&self) -> EvidenceClass {
        match self.kind {
            CriterionKind::Manual => EvidenceClass::Soft,
            _ => self.evidence_class.unwrap_or(EvidenceClass::Hard),
        }
    }

    /// 是否达到完成闸门要求的“有回执、通过、无冲突、类别足够”。
    pub fn satisfies_class(&self, required: EvidenceClass) -> bool {
        self.backed
            && self.passed
            && !self.conflicted
            && self.effective_evidence_class() >= required
    }
}

/// 把完成声明逐条映射为双轨证据；未背书 / manual / 软证据只进 inconclusive。
pub fn claim_rails(claim: &CompletionClaim, epoch: u64) -> EvidenceRails {
    let mut rails = EvidenceRails::default();
    for criterion in &claim.criteria {
        let hard = criterion.backed && criterion.effective_evidence_class().is_hard();
        let result = if criterion.conflicted {
            CheckResult::Conflicted
        } else if matches!(criterion.kind, CriterionKind::Manual) || !criterion.backed {
            CheckResult::Inconclusive
        } else if !criterion.effective_evidence_class().is_hard() {
            // 软证据即使“通过”也不能进入支持轨；最多推到 Unknown。
            CheckResult::Inconclusive
        } else if criterion.passed {
            CheckResult::Passed
        } else {
            CheckResult::Refuted
        };
        rails.push(
            format!("reasonix:{}", criterion.id),
            CheckReport {
                epoch,
                checks: u32::from(hard),
                result,
            },
        );
    }
    rails
}

/// 对完成声明做三值 / Belnap 裁决，并顺带跑一次遵循度检查。
pub fn judge_completion(
    brief: &TaskBrief,
    claim: &CompletionClaim,
) -> Result<CompletionJudgment, AdapterError> {
    if claim.task != brief.task {
        return Err(AdapterError::TaskMismatch {
            claim: claim.task.clone(),
            brief: brief.task.clone(),
        });
    }
    let rails = claim_rails(claim, brief.epoch);
    let observation = Observation {
        phase: Phase::Settled,
        epoch: brief.epoch,
        authorization: Ternary::True,
        freshness: Ternary::True,
        evidence: None,
        evidence_rails: rails.clone(),
        usage: TokenUsage::default(),
    };
    let verdict = observation.judgment(brief.epoch);
    let mut adherence = check_adherence(brief, &observation);
    let mut verdict = verdict;
    // 逐 claim 硬证据闸门：多轨裁决里只要有一条硬证据就能判 Proved，
    // 但完成声明要求每条 claim 自己都达到 required_class；否则降为 Unknown。
    if verdict == EvidenceVerdict::Proved {
        let gaps: Vec<String> = if claim.criteria.is_empty() {
            vec!["<empty>".to_owned()]
        } else {
            claim
                .criteria
                .iter()
                .filter(|criterion| !criterion.satisfies_class(brief.produces.required_class))
                .map(|criterion| criterion.id.clone())
                .collect()
        };
        if !gaps.is_empty() {
            let detail = format!(
                "完成声明缺少 {:?} 证据: {gaps:?}",
                brief.produces.required_class
            );
            adherence
                .violations
                .push(AdherenceViolation::EvidenceClassBelowSpec {
                    required: brief.produces.required_class,
                    criteria: gaps,
                });
            adherence.escalations.push(AdmissionObligation::new(
                ObligationKind::Escalate,
                &brief.task,
                "adherence:evidence_class_below_spec",
                &detail,
            ));
            verdict = EvidenceVerdict::Neither;
        }
    }
    // 证据 Floor：低于 `min_assertions` 时不能给可完成的 Proved。
    let verdict = if adherence
        .violations
        .iter()
        .any(|violation| matches!(violation, AdherenceViolation::EvidenceBelowSpec { .. }))
    {
        EvidenceVerdict::Neither
    } else {
        verdict
    };
    Ok(CompletionJudgment {
        verdict,
        ternary: verdict.value(),
        rails,
        adherence,
    })
}

/// 一个用户 turn / 子智能体运行的宿主描述。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnSpec {
    pub task: String,
    pub objective: String,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub stop_when: Vec<String>,
    #[serde(default = "default_min_assertions")]
    pub min_assertions: u32,
    pub max_tokens: u64,
}

fn default_min_assertions() -> u32 {
    1
}

impl TurnSpec {
    /// 生成内核任务定义；效果由后续 tool call 通过 PlanPatch 追加。
    pub fn task_spec(&self) -> TaskSpec {
        TaskSpec {
            task: Task {
                id: self.task.clone(),
                priority: 0,
                duration: 1,
                deps: Vec::new(),
            },
            guidance: TaskGuidance {
                objective: self.objective.clone(),
                constraints: self.constraints.clone(),
                stop_when: self.stop_when.clone(),
            },
            produces: EvidenceSpec {
                min_assertions: self.min_assertions.max(1),
                required_class: EvidenceClass::Hard,
            },
            requirements: Resources::new(1, 1),
            max_tokens: self.max_tokens,
            ..TaskSpec::default()
        }
    }
}

/// 宿主的工具调用；read-only 不产生效果，写工具必须有稳定的 operation ID。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostToolCall {
    pub task: String,
    pub call_id: String,
    pub tool: String,
    pub read_only: bool,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub operation: Option<String>,
}

impl HostToolCall {
    pub fn effect_spec(&self) -> Option<EffectSpec> {
        if self.read_only {
            return None;
        }
        Some(EffectSpec::new(self.operation.clone().unwrap_or_else(
            || format!("reasonix:{}:{}:{}", self.task, self.tool, self.call_id),
        )))
    }

    pub fn claim_paths(&self) -> &[String] {
        &self.paths
    }
}
