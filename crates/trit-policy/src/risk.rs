//! 风险信号到策略义务的映射。
//!
//! 这一层只产出 `Defer` 或 `Escalate` 义务，绝不产出 `Allow`：
//! - 样本不足：`Defer`，先积累观测；
//! - `P_safe` 低于阈值：`Escalate`，交给有权限的人判断；
//! - 样本足够且不低于阈值：没有风险义务，放行与否仍由策略自己的规则决定。

use trit_orch::{ObligationKind, RiskSignal};

use crate::{ObligationSubject, PolicyEffect, PolicyObligation};

/// 默认安全阈值：`P_safe >= 90%` 视为样本给出的安全信号。
pub const DEFAULT_RISK_THRESHOLD_BP: u32 = 9_000;

/// 把风险信号折算成策略义务；没有义务时返回空列表。
pub fn risk_obligations(signal: &RiskSignal, threshold_bp: u32) -> Vec<PolicyObligation> {
    let threshold_bp = threshold_bp.min(10_000);
    match signal.p_safe_bp {
        None => vec![PolicyObligation::new(
            ObligationKind::Defer,
            ObligationSubject::Task,
            format!(
                "risk samples {} below floor {}; defer until more observations",
                signal.samples, signal.min_samples
            ),
        )],
        Some(p_safe_bp) if p_safe_bp < threshold_bp => vec![PolicyObligation::new(
            ObligationKind::Escalate,
            ObligationSubject::Task,
            format!("P_safe {p_safe_bp}bp below threshold {threshold_bp}bp; escalate"),
        )],
        Some(_) => Vec::new(),
    }
}

/// 风险闸门的最终效果；只有 `Defer`，不会返回 `Allow`。
pub fn risk_effect(signal: &RiskSignal, threshold_bp: u32) -> Option<PolicyEffect> {
    let obligations = risk_obligations(signal, threshold_bp);
    if obligations.is_empty() {
        None
    } else {
        Some(PolicyEffect::Defer { obligations })
    }
}
