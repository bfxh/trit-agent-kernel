//! 冲突消解：`Deny > Ask > Defer > Warn > Allow`，求值不短路、执行短路。

use std::collections::BTreeSet;

use crate::ast::{PolicyEffect, PolicyObligation};
use crate::certificate::RuleEvaluation;

/// 动作严重度；数值越大越优先。`Warn` 只是放行加告警。
pub const fn severity(effect: &PolicyEffect) -> u8 {
    match effect {
        PolicyEffect::Allow => 0,
        PolicyEffect::Warn { .. } => 1,
        PolicyEffect::Defer { .. } => 2,
        PolicyEffect::Ask { .. } => 3,
        PolicyEffect::Deny { .. } => 4,
    }
}

/// 把逐规则结果折成最终动作。证书仍保留全部规则结果。
///
/// - `Deny` 短路，`short_circuited_by` 记第一条 deny 规则；
/// - `Ask` 取第一条 ask 的理由，低优先级的 defer 义务只留在证书里；
/// - `Defer` 合并所有 defer 义务，按 `(kind, subject)` 去重；
/// - `Warn` 合并所有 warn 消息；
/// - 没有任何规则命中时默认 `Allow`。
pub fn resolve(evaluations: &[RuleEvaluation]) -> (PolicyEffect, Option<String>) {
    let warnings: Vec<String> = evaluations
        .iter()
        .flat_map(|evaluation| evaluation.effect.warnings().iter().cloned())
        .collect();

    let max = evaluations
        .iter()
        .map(|evaluation| severity(&evaluation.effect))
        .max()
        .unwrap_or(0);

    match max {
        4 => {
            let (reason, rule_id) = evaluations
                .iter()
                .find_map(|evaluation| match &evaluation.effect {
                    PolicyEffect::Deny { reason } => {
                        Some((reason.clone(), evaluation.rule_id.clone()))
                    }
                    _ => None,
                })
                .expect("severity 4 implies a deny rule");
            (PolicyEffect::Deny { reason }, Some(rule_id))
        }
        3 => {
            let reason = evaluations
                .iter()
                .find_map(|evaluation| match &evaluation.effect {
                    PolicyEffect::Ask { reason } => Some(reason.clone()),
                    _ => None,
                })
                .expect("severity 3 implies an ask rule");
            (PolicyEffect::Ask { reason }, None)
        }
        2 => {
            let mut seen = BTreeSet::new();
            let mut obligations = Vec::new();
            for evaluation in evaluations {
                let PolicyEffect::Defer {
                    obligations: candidates,
                } = &evaluation.effect
                else {
                    continue;
                };
                for obligation in candidates {
                    if seen.insert((obligation.kind, obligation.subject.clone())) {
                        obligations.push(obligation.clone());
                    }
                }
            }
            (PolicyEffect::Defer { obligations }, None)
        }
        1 => {
            let message = if warnings.is_empty() {
                "policy warning".into()
            } else {
                warnings.join("; ")
            };
            (PolicyEffect::Warn { message }, None)
        }
        _ => (PolicyEffect::Allow, None),
    }
}

/// 供证书/测试使用：收集所有 defer 义务（含被更高优先级遮住的规则）。
pub fn all_defer_obligations(evaluations: &[RuleEvaluation]) -> Vec<PolicyObligation> {
    let mut seen = BTreeSet::new();
    let mut obligations = Vec::new();
    for evaluation in evaluations {
        let PolicyEffect::Defer {
            obligations: candidates,
        } = &evaluation.effect
        else {
            continue;
        };
        for obligation in candidates {
            if seen.insert((obligation.kind, obligation.subject.clone())) {
                obligations.push(obligation.clone());
            }
        }
    }
    obligations
}
