//! 可审计的判定证书：不依赖墙钟、随机数或 HashMap 迭代顺序。

use serde::{Deserialize, Serialize};
use trit_core::Ternary;
use trit_core::fingerprint::sha256_hex;
use trit_orch::RiskSignal;

use crate::CERTIFICATE_SCHEMA;
use crate::ast::{PolicyEffect, Trigger};
use crate::facts::FactSet;

/// 一条规则的实际求值；最终决定可能只采纳其中一部分。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleEvaluation {
    pub rule_id: String,
    pub predicate: Ternary,
    pub effect: PolicyEffect,
}

/// 一次运行时判定的证据证书。
///
/// `certificate_id` 是规范化 JSON 的 SHA-256；同一策略 + 同一事实 + 同一规则集
/// 必须得到同一份字节。证书不记录时间，时间由 session 的 `seq` 提供。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Certificate {
    pub schema: String,
    pub certificate_id: String,
    pub policy_hash: String,
    pub trigger: Trigger,
    pub facts: FactSet,
    pub rules: Vec<RuleEvaluation>,
    pub decision: PolicyEffect,
    /// 所有 `Warn` 规则的消息，即使最终决定是 Deny/Defer 也保留。
    #[serde(default)]
    pub warnings: Vec<String>,
    /// 最终决定由哪条规则短路；目前只在 `Deny` 时填写。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short_circuited_by: Option<String>,
    /// 本次判定的风险信号；没有风险模型时缺省，不改变旧证书字节。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk: Option<RiskSignal>,
}

impl Certificate {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        policy_hash: String,
        trigger: Trigger,
        facts: FactSet,
        rules: Vec<RuleEvaluation>,
        decision: PolicyEffect,
        warnings: Vec<String>,
        short_circuited_by: Option<String>,
    ) -> Self {
        let mut certificate = Self {
            schema: CERTIFICATE_SCHEMA.into(),
            certificate_id: String::new(),
            policy_hash,
            trigger,
            facts,
            rules,
            decision,
            warnings,
            short_circuited_by,
            risk: None,
        };
        certificate.certificate_id = certificate.compute_id();
        certificate
    }

    /// 规范化 JSON；`certificate_id` 字段本身也参与序列化，但计算 id 时清空。
    pub fn canonical_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }

    /// 计算 id：清空 `certificate_id` 后序列化并 SHA-256。
    pub fn compute_id(&self) -> String {
        let mut copy = self.clone();
        copy.certificate_id.clear();
        let bytes = serde_json::to_vec(&copy).expect("certificate is serializable");
        format!("sha256:{}", sha256_hex(&bytes))
    }

    pub fn verify_id(&self) -> bool {
        self.certificate_id == self.compute_id()
    }

    /// 把风险信号写进证书，并替换成风险闸门合并后的决定；随后重新封 id。
    pub fn record_risk(&mut self, signal: RiskSignal, decision: PolicyEffect) {
        self.risk = Some(signal);
        self.decision = decision;
        self.certificate_id = self.compute_id();
    }

    /// 证书落盘前脱敏命令文本；规则已经求值完，不影响决定。
    pub fn redact_command(&mut self) -> Option<String> {
        let digest = self.facts.redact_command()?;
        self.certificate_id = self.compute_id();
        Some(digest)
    }

    /// 证书是否包含某个义务（审计/测试用）。
    pub fn has_obligation(&self, kind: trit_orch::ObligationKind) -> bool {
        match &self.decision {
            PolicyEffect::Defer { obligations } => {
                obligations.iter().any(|obligation| obligation.kind == kind)
            }
            _ => false,
        }
    }
}
