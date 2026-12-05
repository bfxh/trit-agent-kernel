//! 策略事实集：调用方只提供宿主可信事实，缺项保持缺失，不猜默认值。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use trit_core::Ternary;
use trit_core::fingerprint::sha256_hex;

use crate::PolicyError;

/// 策略可读的事实键。
///
/// 新增事实必须同时补 [`FactKey::is_bool`] / [`FactKey::is_text`] / [`FactKey::is_texts`]，
/// 否则求值器会把它当类型错误而不是静默 Unknown。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactKey {
    ToolName,
    ReadOnly,
    Command,
    Paths,
    AllClaimsValid,
    EffectState,
    TaskId,
    TurnPhase,
}

impl FactKey {
    pub const ALL: [Self; 8] = [
        Self::ToolName,
        Self::ReadOnly,
        Self::Command,
        Self::Paths,
        Self::AllClaimsValid,
        Self::EffectState,
        Self::TaskId,
        Self::TurnPhase,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ToolName => "tool_name",
            Self::ReadOnly => "read_only",
            Self::Command => "command",
            Self::Paths => "paths",
            Self::AllClaimsValid => "all_claims_valid",
            Self::EffectState => "effect_state",
            Self::TaskId => "task_id",
            Self::TurnPhase => "turn_phase",
        }
    }

    pub const fn is_bool(self) -> bool {
        matches!(self, Self::ReadOnly | Self::AllClaimsValid)
    }

    pub const fn is_text(self) -> bool {
        matches!(
            self,
            Self::ToolName | Self::Command | Self::EffectState | Self::TaskId | Self::TurnPhase
        )
    }

    pub const fn is_texts(self) -> bool {
        matches!(self, Self::Paths)
    }
}

/// 事实值只支持三种宿主可序列化的形状；类型不匹配是错误，不是 Unknown。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FactValue {
    Bool(bool),
    Text(String),
    Texts(Vec<String>),
}

impl FactValue {
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Bool(_) => "bool",
            Self::Text(_) => "text",
            Self::Texts(_) => "texts",
        }
    }
}

/// 一次判定的输入事实。`BTreeMap` 保证证书序列化确定性。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FactSet {
    values: BTreeMap<FactKey, FactValue>,
}

impl FactSet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, key: FactKey, value: FactValue) -> Option<FactValue> {
        self.values.insert(key, value)
    }

    pub fn with_bool(mut self, key: FactKey, value: bool) -> Self {
        self.insert(key, FactValue::Bool(value));
        self
    }

    pub fn with_text(mut self, key: FactKey, value: impl Into<String>) -> Self {
        self.insert(key, FactValue::Text(value.into()));
        self
    }

    pub fn with_texts(mut self, key: FactKey, value: Vec<String>) -> Self {
        self.insert(key, FactValue::Texts(value));
        self
    }

    pub fn get(&self, key: FactKey) -> Option<&FactValue> {
        self.values.get(&key)
    }

    pub fn contains(&self, key: FactKey) -> bool {
        self.values.contains_key(&key)
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&FactKey, &FactValue)> {
        self.values.iter()
    }

    /// 取布尔事实；缺失返回 `Ok(None)`，类型不匹配返回错误。
    pub fn bool(&self, key: FactKey) -> Result<Option<bool>, PolicyError> {
        match self.values.get(&key) {
            None => Ok(None),
            Some(FactValue::Bool(value)) => Ok(Some(*value)),
            Some(other) => Err(PolicyError::FactType {
                fact: key,
                expected: "bool",
                actual: other.kind(),
            }),
        }
    }

    /// 取文本事实；缺失返回 `Ok(None)`，类型不匹配返回错误。
    pub fn text(&self, key: FactKey) -> Result<Option<&str>, PolicyError> {
        match self.values.get(&key) {
            None => Ok(None),
            Some(FactValue::Text(value)) => Ok(Some(value.as_str())),
            Some(other) => Err(PolicyError::FactType {
                fact: key,
                expected: "text",
                actual: other.kind(),
            }),
        }
    }

    /// 取文本列表事实；缺失返回 `Ok(None)`，类型不匹配返回错误。
    pub fn texts(&self, key: FactKey) -> Result<Option<&[String]>, PolicyError> {
        match self.values.get(&key) {
            None => Ok(None),
            Some(FactValue::Texts(value)) => Ok(Some(value.as_slice())),
            Some(other) => Err(PolicyError::FactType {
                fact: key,
                expected: "texts",
                actual: other.kind(),
            }),
        }
    }

    /// 取文本谓词的候选值：单值事实给一个元素，`texts` 事实（paths）给全部元素。
    ///
    /// 缺失仍是 `Ok(None)`（三值 Unknown）；布尔事实仍是类型错误而不是静默 False。
    /// 没有这条通道时，策略里引用 `paths` 会让每次求值都报类型错误，宿主于是
    /// 拦下**所有**工具调用。
    pub fn text_candidates(&self, key: FactKey) -> Result<Option<Vec<&str>>, PolicyError> {
        match self.values.get(&key) {
            None => Ok(None),
            Some(FactValue::Text(value)) => Ok(Some(vec![value.as_str()])),
            Some(FactValue::Texts(values)) => Ok(Some(values.iter().map(String::as_str).collect())),
            Some(other) => Err(PolicyError::FactType {
                fact: key,
                expected: "text",
                actual: other.kind(),
            }),
        }
    }

    /// 把命令事实替换成 SHA-256 摘要，供证书落盘脱敏。
    ///
    /// 求值必须用原始事实；脱敏只应发生在证书封存前。
    pub fn redact_command(&mut self) -> Option<String> {
        let command = match self.values.get(&FactKey::Command) {
            Some(FactValue::Text(value)) => value.clone(),
            _ => return None,
        };
        let digest = format!("sha256:{}", sha256_hex(command.as_bytes()));
        self.insert(FactKey::Command, FactValue::Text(digest.clone()));
        Some(digest)
    }

    /// 三值化一个布尔事实；缺失是 Unknown，不是 False。
    pub fn ternary_bool(&self, key: FactKey) -> Result<Ternary, PolicyError> {
        Ok(self.bool(key)?.map_or(Ternary::Unknown, Ternary::from))
    }
}
