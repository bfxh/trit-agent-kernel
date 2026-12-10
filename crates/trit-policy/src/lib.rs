//! 三值运行时策略：把“缺事实”显式变成义务，而不是默认放行。
//!
//! 这一层只做纯求值，不碰宿主、不执行工具：
//! - [`Policy`] 是声明式规则集，谓词是 K3 三值的；
//! - 缺事实返回 [`trit_core::Ternary::Unknown`]，由规则自己的 `on_unknown` 收口；
//! - 每次判定产出 [`Certificate`]，记录逐规则三值、最终决定、义务与短路来源。
//!
//! 与 `trit-orch::policy`（影子选策）区分：这里管的是**单次工具/回合调用的
//! 运行时契约**，不是多候选策略学习。

#![forbid(unsafe_code)]

pub mod ast;
pub mod certificate;
pub mod conflict;
pub mod eval;
pub mod facts;
pub mod risk;

pub use ast::{
    ObligationSubject, Policy, PolicyEffect, PolicyError, PolicyObligation, PolicyRule, Predicate,
    Trigger,
};
pub use certificate::{Certificate, RuleEvaluation};
pub use conflict::{all_defer_obligations, resolve, severity};
pub use eval::{evaluate, evaluate_predicate};
pub use facts::{FactKey, FactSet, FactValue};
pub use risk::{DEFAULT_RISK_THRESHOLD_BP, risk_effect, risk_obligations};

/// 策略文件 schema；不兼容变更时递增。
pub const TRIT_POLICY_SCHEMA: &str = "trit.policy/1";
/// 证书 schema；证书是审计数据，字段只增不减。
pub const CERTIFICATE_SCHEMA: &str = "trit.policy-certificate/1";
