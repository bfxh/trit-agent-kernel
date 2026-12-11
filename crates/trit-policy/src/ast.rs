//! 策略 DSL 的 AST、加载校验与规范化哈希。

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use trit_core::Ternary;
use trit_core::fingerprint::sha256_hex;
use trit_orch::ObligationKind;

use crate::TRIT_POLICY_SCHEMA;
use crate::facts::FactKey;

/// 规则在哪个运行时边界求值。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    PreTool,
    PostTool,
    TurnStart,
    TurnEnd,
    Admit,
    Complete,
}

impl Trigger {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PreTool => "pre_tool",
            Self::PostTool => "post_tool",
            Self::TurnStart => "turn_start",
            Self::TurnEnd => "turn_end",
            Self::Admit => "admit",
            Self::Complete => "complete",
        }
    }
}

/// K3 谓词。所有叶子只能读 [`FactKey`] 白名单，不执行脚本、不读环境。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "op")]
pub enum Predicate {
    /// 逻辑常量；主要用于测试与显式 fail-closed 规则。
    Const {
        value: Ternary,
    },
    /// 读布尔事实；缺失为 Unknown。
    Fact {
        fact: FactKey,
    },
    Not {
        inner: Box<Predicate>,
    },
    All {
        items: Vec<Predicate>,
    },
    Any {
        items: Vec<Predicate>,
    },
    /// 文本事实精确相等；缺失为 Unknown。
    Eq {
        fact: FactKey,
        value: String,
    },
    /// 文本事实包含子串；缺失为 Unknown。
    Contains {
        fact: FactKey,
        needle: String,
    },
}

impl Predicate {
    /// 校验深度、节点数、字符串长度；未知事实名在反序列化阶段就会失败。
    pub fn validate(&self) -> Result<(), PolicyError> {
        let mut nodes = 0usize;
        self.validate_inner(0, &mut nodes)
    }

    fn validate_inner(&self, depth: usize, nodes: &mut usize) -> Result<(), PolicyError> {
        const AST_MAX_DEPTH: usize = 32;
        const MAX_NODES: usize = 256;
        const PREDICATE_MAX_TEXT: usize = 1024;

        if depth > AST_MAX_DEPTH {
            return Err(PolicyError::Invalid(format!(
                "predicate depth exceeds {AST_MAX_DEPTH}"
            )));
        }
        *nodes += 1;
        if *nodes > MAX_NODES {
            return Err(PolicyError::Invalid(format!(
                "predicate nodes exceed {MAX_NODES}"
            )));
        }
        match self {
            Self::Const { .. } | Self::Fact { .. } => Ok(()),
            Self::Not { inner } => inner.validate_inner(depth + 1, nodes),
            Self::All { items } | Self::Any { items } => {
                // 空 items 会让谓词退化成常量：Any{[]} 恒 False（deny 规则静默失效），
                // All{[]} 恒 True。解析期拒掉，别让误配的规则悄悄放行。
                if items.is_empty() {
                    return Err(PolicyError::Invalid("谓词 all/any 至少要有一个子项".into()));
                }
                for item in items {
                    item.validate_inner(depth + 1, nodes)?;
                }
                Ok(())
            }
            Self::Eq { value, .. } => {
                if value.chars().count() > PREDICATE_MAX_TEXT {
                    return Err(PolicyError::Invalid(format!(
                        "predicate value exceeds {PREDICATE_MAX_TEXT} chars"
                    )));
                }
                Ok(())
            }
            Self::Contains { needle, .. } => {
                if needle.is_empty() {
                    return Err(PolicyError::Invalid(
                        "predicate contains needle must not be empty".into(),
                    ));
                }
                if needle.chars().count() > PREDICATE_MAX_TEXT {
                    return Err(PolicyError::Invalid(format!(
                        "predicate needle exceeds {PREDICATE_MAX_TEXT} chars"
                    )));
                }
                Ok(())
            }
        }
    }
}

/// 义务的 subject 来源；宿主按来源展开成 `AdmissionObligation`。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "from")]
pub enum ObligationSubject {
    Task,
    Paths,
    Command,
    Literal { value: String },
}

/// 策略产出的义务；复用 `trit-orch` 的八种 `ObligationKind`，不另造一套。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PolicyObligation {
    pub kind: ObligationKind,
    pub subject: ObligationSubject,
    pub reason: String,
}

impl PolicyObligation {
    pub fn new(
        kind: ObligationKind,
        subject: ObligationSubject,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            subject,
            reason: reason.into(),
        }
    }
}

/// 规则命中后的动作。`Warn` 是“放行 + 告警”，不是权限决定。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum PolicyEffect {
    Allow,
    Warn { message: String },
    Ask { reason: String },
    Defer { obligations: Vec<PolicyObligation> },
    Deny { reason: String },
}

impl PolicyEffect {
    pub fn defer(obligations: Vec<PolicyObligation>) -> Self {
        Self::Defer { obligations }
    }

    pub fn validate(&self) -> Result<(), PolicyError> {
        const OBLIGATION_MAX_TEXT: usize = 2048;
        const MAX_OBLIGATIONS: usize = 16;
        match self {
            Self::Allow => Ok(()),
            Self::Warn { message } => validate_text("warn message", message, OBLIGATION_MAX_TEXT),
            Self::Ask { reason } => validate_text("ask reason", reason, OBLIGATION_MAX_TEXT),
            Self::Deny { reason } => validate_text("deny reason", reason, OBLIGATION_MAX_TEXT),
            Self::Defer { obligations } => {
                if obligations.is_empty() {
                    return Err(PolicyError::Invalid(
                        "defer must carry at least one obligation".into(),
                    ));
                }
                if obligations.len() > MAX_OBLIGATIONS {
                    return Err(PolicyError::Invalid(format!(
                        "defer obligations exceed {MAX_OBLIGATIONS}"
                    )));
                }
                for obligation in obligations {
                    validate_text("obligation reason", &obligation.reason, OBLIGATION_MAX_TEXT)?;
                    if let ObligationSubject::Literal { value } = &obligation.subject
                        && value.chars().count() > OBLIGATION_MAX_TEXT
                    {
                        return Err(PolicyError::Invalid(format!(
                            "obligation subject exceeds {OBLIGATION_MAX_TEXT} chars"
                        )));
                    }
                }
                Ok(())
            }
        }
    }

    pub fn warnings(&self) -> &[String] {
        match self {
            Self::Warn { message } => std::slice::from_ref(message),
            _ => &[],
        }
    }
}

fn validate_text(label: &str, value: &str, max: usize) -> Result<(), PolicyError> {
    if value.trim().is_empty() {
        return Err(PolicyError::Invalid(format!("{label} must not be empty")));
    }
    if value.chars().count() > max {
        return Err(PolicyError::Invalid(format!("{label} exceeds {max} chars")));
    }
    Ok(())
}

/// 一条三值规则：`when` 只求值一次，按结果选择三支之一。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyRule {
    pub id: String,
    pub trigger: Trigger,
    pub when: Predicate,
    pub on_true: PolicyEffect,
    /// 必填：规则未命中时的效果必须由作者写明。
    ///
    /// 曾经默认 `Allow`，等于让「只写 `on_true` 的规则」对 false 分支静默放行一切；
    /// 改成默认 `Deny` 又会让一条「只禁 rm -rf」的规则把其余工具调用全部否掉。
    /// 缺字段在解析期失败关闭，语义只由作者决定。
    pub on_false: PolicyEffect,
    /// 省略时默认 Defer；缺事实绝不默认放行。
    #[serde(default = "default_unknown")]
    pub on_unknown: PolicyEffect,
}

fn default_unknown() -> PolicyEffect {
    PolicyEffect::Defer {
        obligations: vec![PolicyObligation::new(
            ObligationKind::Defer,
            ObligationSubject::Task,
            "policy predicate is unknown; fail closed",
        )],
    }
}

impl PolicyRule {
    pub fn validate(&self) -> Result<(), PolicyError> {
        if self.id.trim().is_empty() {
            return Err(PolicyError::Invalid("rule id must not be empty".into()));
        }
        if self.id.chars().count() > 128 {
            return Err(PolicyError::Invalid("rule id exceeds 128 chars".into()));
        }
        self.when.validate()?;
        self.on_true.validate()?;
        self.on_false.validate()?;
        self.on_unknown.validate()?;
        Ok(())
    }
}

/// 策略文件。规则按 id 排序规范化，保证同一份策略的证书与哈希稳定。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    #[serde(default = "default_schema")]
    pub schema: String,
    #[serde(default)]
    pub rules: Vec<PolicyRule>,
}

fn default_schema() -> String {
    TRIT_POLICY_SCHEMA.into()
}

impl Default for Policy {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

impl Policy {
    pub fn new(rules: Vec<PolicyRule>) -> Self {
        Self {
            schema: TRIT_POLICY_SCHEMA.into(),
            rules,
        }
    }

    pub fn from_json_str(text: &str) -> Result<Self, PolicyError> {
        let policy: Self =
            serde_json::from_str(text).map_err(|error| PolicyError::Parse(error.to_string()))?;
        policy.validate()?;
        Ok(policy)
    }

    pub fn to_json_string(&self) -> Result<String, PolicyError> {
        serde_json::to_string_pretty(self).map_err(|error| PolicyError::Parse(error.to_string()))
    }

    pub fn validate(&self) -> Result<(), PolicyError> {
        const MAX_RULES: usize = 256;
        if self.schema != TRIT_POLICY_SCHEMA {
            return Err(PolicyError::Schema(format!(
                "unsupported policy schema {:?} (expected {TRIT_POLICY_SCHEMA:?})",
                self.schema
            )));
        }
        if self.rules.len() > MAX_RULES {
            return Err(PolicyError::Invalid(format!(
                "policy rules exceed {MAX_RULES}"
            )));
        }
        let mut ids = BTreeSet::new();
        for rule in &self.rules {
            rule.validate()?;
            if !ids.insert(rule.id.clone()) {
                return Err(PolicyError::Invalid(format!(
                    "duplicate rule id {:?}",
                    rule.id
                )));
            }
        }
        Ok(())
    }

    /// 按 id 排序的副本；语义不依赖文件顺序，证书也不依赖。
    pub fn canonicalized(&self) -> Self {
        let mut policy = self.clone();
        policy.rules.sort_by(|left, right| left.id.cmp(&right.id));
        policy
    }

    /// 规则集哈希；只覆盖规范化后的策略，不含宿主事实。
    pub fn hash(&self) -> Result<String, PolicyError> {
        self.validate()?;
        let bytes = serde_json::to_vec(&self.canonicalized())
            .map_err(|error| PolicyError::Parse(error.to_string()))?;
        Ok(format!("sha256:{}", sha256_hex(&bytes)))
    }

    pub fn rules_for(&self, trigger: Trigger) -> impl Iterator<Item = &PolicyRule> {
        self.rules
            .iter()
            .filter(move |rule| rule.trigger == trigger)
    }
}

/// 加载/求值错误。任何错误都应被宿主按 fail-closed 处理。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PolicyError {
    #[error("policy parse: {0}")]
    Parse(String),
    #[error("policy schema: {0}")]
    Schema(String),
    #[error("policy invalid: {0}")]
    Invalid(String),
    #[error("fact {fact:?} expected {expected}, got {actual}")]
    FactType {
        fact: FactKey,
        expected: &'static str,
        actual: &'static str,
    },
    #[error("policy evaluation: {0}")]
    Evaluation(String),
}
