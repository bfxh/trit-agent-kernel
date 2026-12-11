//! K3 求值：缺事实返回 Unknown；类型错误返回 Err，由宿主 fail-closed。

use trit_core::Ternary;

use crate::ast::{Policy, PolicyEffect, Predicate, Trigger};
use crate::certificate::{Certificate, RuleEvaluation};
use crate::conflict::resolve;
use crate::facts::FactSet;
use crate::{PolicyError, TRIT_POLICY_SCHEMA};

/// 在指定触发点求值整份策略，产出证书。
///
/// 规则按 id 规范化后全部求值；最终动作由 [`resolve`] 决定。`Deny` 不会阻止
/// 其他规则进入证书，只会阻止执行。
pub fn evaluate(
    policy: &Policy,
    trigger: Trigger,
    facts: &FactSet,
) -> Result<Certificate, PolicyError> {
    let policy = policy.canonicalized();
    let policy_hash = policy.hash()?;
    let mut evaluations = Vec::new();

    for rule in policy.rules.iter().filter(|rule| rule.trigger == trigger) {
        let predicate = evaluate_predicate(&rule.when, facts)?;
        let effect = match predicate {
            Ternary::True => rule.on_true.clone(),
            Ternary::False => rule.on_false.clone(),
            Ternary::Unknown => rule.on_unknown.clone(),
        };
        evaluations.push(RuleEvaluation {
            rule_id: rule.id.clone(),
            predicate,
            effect,
        });
    }

    let mut warnings: Vec<String> = evaluations
        .iter()
        .flat_map(|evaluation| evaluation.effect.warnings().iter().cloned())
        .collect();
    // 空策略 / 触发点无规则时仍然 Allow（这是既定语义，不能改成 fail-closed），
    // 但必须留痕：否则「传了个空 --policy」和「策略真的放行」在证书里长得一样。
    if evaluations.is_empty() {
        warnings.push(format!(
            "策略里没有 trigger={} 的规则：本次判定按 Allow 放行，等于没有策略生效",
            trigger.as_str()
        ));
    }
    let (decision, short_circuited_by) = resolve(&evaluations);

    Ok(Certificate::new(
        policy_hash,
        trigger,
        facts.clone(),
        evaluations,
        decision,
        warnings,
        short_circuited_by,
    ))
}

/// 单谓词求值；公开给测试与宿主做规则调试。
pub fn evaluate_predicate(predicate: &Predicate, facts: &FactSet) -> Result<Ternary, PolicyError> {
    match predicate {
        Predicate::Const { value } => Ok(*value),
        Predicate::Fact { fact } => facts.ternary_bool(*fact),
        Predicate::Not { inner } => Ok(!evaluate_predicate(inner, facts)?),
        Predicate::All { items } => {
            let mut value = Ternary::True;
            for item in items {
                value = value & evaluate_predicate(item, facts)?;
            }
            Ok(value)
        }
        Predicate::Any { items } => {
            let mut value = Ternary::False;
            for item in items {
                value = value | evaluate_predicate(item, facts)?;
            }
            Ok(value)
        }
        Predicate::Eq { fact, value } => Ok(match facts.text_candidates(*fact)? {
            None => Ternary::Unknown,
            Some(items) => Ternary::from(items.iter().any(|actual| *actual == value)),
        }),
        Predicate::Contains { fact, needle } => Ok(match facts.text_candidates(*fact)? {
            None => Ternary::Unknown,
            Some(items) => Ternary::from(items.iter().any(|actual| actual.contains(needle))),
        }),
    }
}

/// 把一条 `PolicyEffect` 规约成文档里常用的字符串；只用于日志/测试。
pub fn effect_label(effect: &PolicyEffect) -> &'static str {
    match effect {
        PolicyEffect::Allow => "allow",
        PolicyEffect::Warn { .. } => "warn",
        PolicyEffect::Ask { .. } => "ask",
        PolicyEffect::Defer { .. } => "defer",
        PolicyEffect::Deny { .. } => "deny",
    }
}

/// 策略 schema 常量再导出，方便宿主日志。
pub const fn schema() -> &'static str {
    TRIT_POLICY_SCHEMA
}
