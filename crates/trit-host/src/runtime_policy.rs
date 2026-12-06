//! 把三值策略接到工具循环：最外层求值，`Defer` 返回 blocked + 义务，证书交回宿主落 session。
//!
//! 这一层仍复用现有 `ToolExecutor` / `PermissionApprover` / `AdmissionObligation`，
//! 不新起执行器，也不把策略文本塞进 prompt。

use std::sync::Arc;

use trit_orch::{ObligationKind, RiskSignal};
use trit_policy::{
    Certificate, DEFAULT_RISK_THRESHOLD_BP, FactKey, FactSet, ObligationSubject, Policy,
    PolicyEffect, PolicyObligation, Trigger, all_defer_obligations, evaluate, risk_obligations,
};

use crate::permissions::{PermissionApprover, WriteClaim};
use crate::{AgentError, SessionEvent, ToolExecutor, ToolOutcome, ToolRequest};

/// 策略工具包装器。必须是最外层，否则 `drain_session_events` 拿不到证书。
pub struct PolicyTools<T> {
    inner: T,
    policy: Arc<Policy>,
    task: String,
    claim: Option<WriteClaim>,
    approver: Option<Box<dyn PermissionApprover>>,
    risk: Option<RiskSignal>,
    risk_threshold_bp: u32,
    events: Vec<SessionEvent>,
    pending_obligations: Vec<PolicyObligation>,
}

impl<T> PolicyTools<T> {
    pub fn new(inner: T, policy: Arc<Policy>) -> Self {
        Self {
            inner,
            policy,
            task: "*".into(),
            claim: None,
            approver: None,
            risk: None,
            risk_threshold_bp: DEFAULT_RISK_THRESHOLD_BP,
            events: Vec::new(),
            pending_obligations: Vec::new(),
        }
    }

    pub fn with_task(mut self, task: impl Into<String>) -> Self {
        self.task = task.into();
        self
    }

    pub fn with_claim(mut self, claim: Option<WriteClaim>) -> Self {
        self.claim = claim;
        self
    }

    pub fn with_approver(mut self, approver: impl PermissionApprover + 'static) -> Self {
        self.approver = Some(Box::new(approver));
        self
    }

    /// 注入风险信号；风险阈值默认 90%，可用 [`Self::with_risk_threshold_bp`] 覆盖。
    pub fn with_risk_signal(mut self, signal: RiskSignal) -> Self {
        self.risk = Some(signal);
        self
    }

    pub fn with_risk_threshold_bp(mut self, threshold_bp: u32) -> Self {
        self.risk_threshold_bp = threshold_bp.min(10_000);
        self
    }

    pub fn risk_signal(&self) -> Option<&RiskSignal> {
        self.risk.as_ref()
    }

    /// 回合中补到新观测后替换信号；`None` 表示撤掉风险层。
    pub fn set_risk_signal(&mut self, signal: Option<RiskSignal>) -> &mut Self {
        self.risk = signal;
        self
    }

    pub fn set_risk_threshold_bp(&mut self, threshold_bp: u32) -> &mut Self {
        self.risk_threshold_bp = threshold_bp.min(10_000);
        self
    }

    pub fn policy(&self) -> &Policy {
        &self.policy
    }

    pub fn inner(&self) -> &T {
        &self.inner
    }

    pub fn inner_mut(&mut self) -> &mut T {
        &mut self.inner
    }

    /// 尚未交给调度器的策略义务；调用方取走后自行映射成 `AdmissionObligation`。
    pub fn take_pending_obligations(&mut self) -> Vec<PolicyObligation> {
        std::mem::take(&mut self.pending_obligations)
    }

    /// 取走待落盘的策略证书事件；宿主通过 `ToolExecutor::drain_session_events` 调用。
    pub fn take_events(&mut self) -> Vec<SessionEvent> {
        std::mem::take(&mut self.events)
    }

    fn facts(&self, request: &ToolRequest) -> FactSet {
        let mut facts = FactSet::new()
            .with_text(FactKey::ToolName, request.tool.clone())
            // `read_only` 必须取宿主判定，不能取模型自报的 `request.read_only`：
            // 否则策略里一条 `read_only == true → Allow` 就被模型每个写请求绕过。
            .with_bool(
                FactKey::ReadOnly,
                crate::permissions::request_is_host_read_only(request),
            )
            .with_texts(FactKey::Paths, request.paths.clone())
            .with_text(FactKey::TaskId, self.task.clone())
            .with_text(FactKey::TurnPhase, "pre_tool");
        if let Some(command) = &request.command {
            facts.insert(
                FactKey::Command,
                trit_policy::FactValue::Text(command.clone()),
            );
        }
        // 没有 claim 就是 False，不是 Unknown：宿主确实没有声明写入范围。
        let all_claims_valid = self
            .claim
            .as_ref()
            .is_some_and(|claim| claim.allows_request(request));
        facts.insert(
            FactKey::AllClaimsValid,
            trit_policy::FactValue::Bool(all_claims_valid),
        );
        facts
    }

    fn blocked(&self, request: &ToolRequest, reason: &str) -> ToolOutcome {
        ToolOutcome {
            call_id: request.call_id.clone(),
            tool: request.tool.clone(),
            command: request.command.clone(),
            passed: false,
            exit_code: None,
            assertions: 0,
            written_paths: Vec::new(),
            in_doubt: false,
            output: format!("blocked: {reason}"),
        }
    }

    fn record(&mut self, mut certificate: Certificate) {
        // 证书落 session 前脱敏命令；规则已经求值完，不影响决定。
        certificate.redact_command();
        self.events
            .push(SessionEvent::PolicyDecided { certificate });
    }
}

impl<T: ToolExecutor> ToolExecutor for PolicyTools<T> {
    fn execute(&mut self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        let facts = self.facts(request);
        let mut certificate = match evaluate(&self.policy, Trigger::PreTool, &facts) {
            Ok(certificate) => certificate,
            Err(error) => {
                return Ok(self.blocked(request, &format!("policy evaluation failed: {error}")));
            }
        };
        // 风险信号只补义务：未知 -> Defer，低于阈值 -> Escalate；样本足够且安全
        // 时什么都不做，放行仍由策略规则决定。
        if let Some(signal) = self.risk.clone() {
            let obligations = risk_obligations(&signal, self.risk_threshold_bp);
            let decision = merge_risk_decision(&certificate.decision, &obligations);
            certificate.record_risk(signal, decision);
        }
        let decision = certificate.decision.clone();
        match decision {
            PolicyEffect::Allow => {
                self.record(certificate);
                self.inner.execute(request)
            }
            PolicyEffect::Warn { .. } => {
                self.record(certificate);
                self.inner.execute(request)
            }
            PolicyEffect::Ask { reason } => {
                // Ask（人工）与 Defer（程序义务）是正交维度：批准只解除人工闸，
                // 不能免掉被 Ask 遮住的 defer 义务，否则点一次「批准」就绕过全部
                // defer 义务，`drain_policy_obligations` 永远拿不到。
                let shadowed = all_defer_obligations(&certificate.rules);
                if !shadowed.is_empty() {
                    for obligation in expand_path_obligations(&shadowed, &request.paths) {
                        if !self.pending_obligations.contains(&obligation) {
                            self.pending_obligations.push(obligation);
                        }
                    }
                    self.record(certificate);
                    return Ok(self.blocked(request, &format!("策略要求延后义务：{reason}")));
                }
                self.record(certificate);
                let approved = match self.approver.as_mut() {
                    Some(approver) => approver.approve(request)?,
                    None => false,
                };
                if approved {
                    self.inner.execute(request)
                } else {
                    Ok(self.blocked(request, &format!("approval required by policy: {reason}")))
                }
            }
            PolicyEffect::Defer { obligations } => {
                for obligation in expand_path_obligations(&obligations, &request.paths) {
                    if !self.pending_obligations.contains(&obligation) {
                        self.pending_obligations.push(obligation);
                    }
                }
                self.record(certificate);
                let kinds: Vec<&str> = obligations
                    .iter()
                    .map(|obligation| obligation.kind.as_str())
                    .collect();
                Ok(self.blocked(
                    request,
                    &format!(
                        "policy requires {}",
                        if kinds.is_empty() {
                            "obligation".into()
                        } else {
                            kinds.join(", ")
                        }
                    ),
                ))
            }
            PolicyEffect::Deny { reason } => {
                self.record(certificate);
                Ok(self.blocked(request, &format!("policy denied: {reason}")))
            }
        }
    }

    fn begin_turn(&mut self, turn: usize, objective: &str) -> Result<(), AgentError> {
        self.inner.begin_turn(turn, objective)
    }

    fn end_turn(&mut self, complete: bool) -> Result<(), AgentError> {
        self.inner.end_turn(complete)
    }

    fn drain_session_events(&mut self) -> Vec<SessionEvent> {
        self.take_events()
    }

    fn drain_policy_obligations(&mut self) -> Vec<PolicyObligation> {
        self.take_pending_obligations()
    }
}

/// 合并策略决定与风险义务。
///
/// - `Deny` 保持拒绝，风险信号不会改变已有拒绝；
/// - 已有 `Defer` 合并义务，按 `(kind, subject, reason)` 去重；
/// - `Allow` / `Warn` / `Ask` 只要带风险义务就降为 `Defer`，风险本身从不放行。
fn merge_risk_decision(
    decision: &PolicyEffect,
    risk_obligations: &[PolicyObligation],
) -> PolicyEffect {
    if risk_obligations.is_empty() {
        return decision.clone();
    }
    match decision {
        PolicyEffect::Deny { .. } => decision.clone(),
        PolicyEffect::Defer { obligations } => {
            let mut merged = obligations.clone();
            for obligation in risk_obligations {
                if !merged.contains(obligation) {
                    merged.push(obligation.clone());
                }
            }
            PolicyEffect::Defer {
                obligations: merged,
            }
        }
        _ => PolicyEffect::Defer {
            obligations: risk_obligations.to_vec(),
        },
    }
}

/// `Paths` 来源按实际请求路径展开成具体 subject；没有路径时保留 `Paths` 兜底。
fn expand_path_obligations(
    obligations: &[PolicyObligation],
    paths: &[String],
) -> Vec<PolicyObligation> {
    let mut out = Vec::new();
    for obligation in obligations {
        if matches!(obligation.subject, ObligationSubject::Paths) && !paths.is_empty() {
            for path in paths {
                let expanded = PolicyObligation::new(
                    obligation.kind,
                    ObligationSubject::Literal {
                        value: path.clone(),
                    },
                    &obligation.reason,
                );
                if !out.contains(&expanded) {
                    out.push(expanded);
                }
            }
        } else if !out.contains(obligation) {
            out.push(obligation.clone());
        }
    }
    out
}

/// 把策略义务展开成宿主可排期的 `AdmissionObligation`。
///
/// `PolicyTools` 已把 `Paths` 按请求路径展开成 `Literal`；直接调用本函数时
/// `Paths` 退化为 subject `paths`，仍保留一条义务，不会出现“Unknown 但无义务”。
pub fn admission_obligations(
    task: &str,
    obligations: &[PolicyObligation],
) -> Vec<trit_orch::AdmissionObligation> {
    let mut out = Vec::new();
    for obligation in obligations {
        let subjects: Vec<String> = match &obligation.subject {
            trit_policy::ObligationSubject::Task => vec![task.to_owned()],
            trit_policy::ObligationSubject::Paths => {
                // 调用方没有传路径时，用 `paths` 作为稳定 subject。
                vec!["paths".into()]
            }
            trit_policy::ObligationSubject::Command => vec!["command".into()],
            trit_policy::ObligationSubject::Literal { value } => vec![value.clone()],
        };
        for subject in subjects {
            out.push(trit_orch::AdmissionObligation::new(
                obligation.kind,
                task,
                &subject,
                &obligation.reason,
            ));
        }
    }
    // 兜底：策略层保证 Defer 至少一条义务；这里仍然不制造无义务的 U。
    if out.is_empty() {
        out.push(trit_orch::AdmissionObligation::new(
            ObligationKind::Defer,
            task,
            "*",
            "policy deferred without a concrete obligation",
        ));
    }
    out
}
