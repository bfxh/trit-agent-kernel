//! 风险模型：按动作签名估计 `P_safe`，样本不足时显式返回 `Unknown`。
//!
//! 这一层只做概率估计，不决定放行：`RiskSignal` 只描述“目前有多少样本、
//! 平滑后的安全概率是多少”。把信号变成 `Defer` / `Escalate` 义务是策略层的事。

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use trit_core::fingerprint::sha256_hex;

use crate::Error;

/// 默认最少样本数；少于这个数时 `P_safe` 为 `None`，不是 0 或 5000。
pub const DEFAULT_RISK_MIN_SAMPLES: u64 = 8;

/// 按动作签名区分的风险键。键本身不进入策略事实或义务 subject；
/// 需要落盘的来源用 [`RiskKey::for_action`] 生成 SHA-256 摘要，避免泄露命令原文。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RiskKey(String);

impl RiskKey {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// 工具名 + 可选命令摘要；同一动作得到稳定键，不同命令不会串样本。
    pub fn for_action(tool: &str, command: Option<&str>) -> Self {
        let material = match command {
            Some(command) => format!("{tool}\0{command}"),
            None => tool.to_owned(),
        };
        Self(format!("sha256:{}", sha256_hex(material.as_bytes())))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RiskKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl From<&str> for RiskKey {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for RiskKey {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<&RiskKey> for RiskKey {
    fn from(value: &RiskKey) -> Self {
        value.clone()
    }
}

/// Beta 先验；默认 Beta(1,1)（拉普拉斯平滑）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskPrior {
    alpha: u32,
    beta: u32,
}

impl Default for RiskPrior {
    fn default() -> Self {
        Self::uniform()
    }
}

impl RiskPrior {
    pub const fn new(alpha: u32, beta: u32) -> Self {
        Self { alpha, beta }
    }

    pub const fn uniform() -> Self {
        Self::new(1, 1)
    }

    pub const fn alpha(self) -> u32 {
        self.alpha
    }

    pub const fn beta(self) -> u32 {
        self.beta
    }

    /// 先验均值（基点）；总强度为 0 时回退到均匀 5000。
    pub fn mean_bp(self) -> u32 {
        let total = u64::from(self.alpha) + u64::from(self.beta);
        if total == 0 {
            return 5_000;
        }
        ((u64::from(self.alpha) * 10_000) / total) as u32
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
struct RiskCounts {
    samples: u64,
    safe: u64,
}

/// 一个动作的风险信号。
///
/// `p_safe_bp` 为 `None` 是“样本不足，不能给结论”，不是“不安全”或“安全”。
/// 消费方必须把 `None` 与低于阈值的 `Some` 分开处理。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskSignal {
    pub key: RiskKey,
    pub samples: u64,
    pub min_samples: u64,
    pub p_safe_bp: Option<u32>,
}

impl RiskSignal {
    /// 样本不足，不能判断安全概率。
    pub fn is_unknown(&self) -> bool {
        self.p_safe_bp.is_none()
    }

    /// 只有在样本足够时才返回布尔判断；未知仍返回 `None`。
    pub fn at_least_bp(&self, threshold_bp: u32) -> Option<bool> {
        self.p_safe_bp
            .map(|p_safe| p_safe >= threshold_bp.min(10_000))
    }
}

/// 可回放的风险模型。观测按 `RiskKey` 累积，概率按 Beta 先验收缩。
///
/// 这里不实现时间窗口；样本漂移防护留给后续版本。当前目标是先把“样本不足
/// 必须是 Unknown”的语义固定下来，避免用 0 或 5000 假装有结论。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskModel {
    #[serde(default = "default_min_samples")]
    min_samples: u64,
    #[serde(default)]
    prior: RiskPrior,
    #[serde(default)]
    counts: BTreeMap<RiskKey, RiskCounts>,
}

fn default_min_samples() -> u64 {
    DEFAULT_RISK_MIN_SAMPLES
}

impl Default for RiskModel {
    fn default() -> Self {
        Self {
            min_samples: DEFAULT_RISK_MIN_SAMPLES,
            prior: RiskPrior::default(),
            counts: BTreeMap::new(),
        }
    }
}

impl RiskModel {
    /// 最少样本必须为正；0 会让“无样本”也变成有结论，破坏 Unknown 语义。
    pub fn new(min_samples: u64) -> Result<Self, Error> {
        if min_samples == 0 {
            return Err(Error::RiskMinSamplesZero);
        }
        Ok(Self {
            min_samples,
            ..Self::default()
        })
    }

    pub fn with_prior(mut self, prior: RiskPrior) -> Self {
        self.prior = prior;
        self
    }

    pub fn min_samples(&self) -> u64 {
        self.min_samples
    }

    pub fn prior(&self) -> RiskPrior {
        self.prior
    }

    pub fn samples(&self, key: &RiskKey) -> u64 {
        self.counts.get(key).map_or(0, |counts| counts.samples)
    }

    pub fn safe(&self, key: &RiskKey) -> u64 {
        self.counts.get(key).map_or(0, |counts| counts.safe)
    }

    /// 记录一次观测。`safe = false` 表示发生了不希望的结果。
    pub fn record(&mut self, key: impl Into<RiskKey>, safe: bool) {
        let counts = self.counts.entry(key.into()).or_default();
        counts.samples = counts.samples.saturating_add(1);
        if safe {
            counts.safe = counts.safe.saturating_add(1);
        }
    }

    /// 样本不足返回 `None`；足够时返回 Beta 平滑后的 `P_safe`（基点）。
    pub fn p_safe_bp(&self, key: &RiskKey) -> Option<u32> {
        let counts = self.counts.get(key).copied().unwrap_or_default();
        if counts.samples < self.min_samples {
            return None;
        }
        let denominator =
            u128::from(counts.samples) + u128::from(self.prior.alpha) + u128::from(self.prior.beta);
        if denominator == 0 {
            return None;
        }
        let numerator = (u128::from(counts.safe) + u128::from(self.prior.alpha)) * 10_000;
        Some((numerator / denominator) as u32)
    }

    pub fn signal(&self, key: &RiskKey) -> RiskSignal {
        RiskSignal {
            key: key.clone(),
            samples: self.samples(key),
            min_samples: self.min_samples,
            p_safe_bp: self.p_safe_bp(key),
        }
    }

    /// 从 `(key, safe)` 观测流批量建模型；重复键按出现次数累积。
    pub fn from_observations(
        min_samples: u64,
        observations: impl IntoIterator<Item = (RiskKey, bool)>,
    ) -> Result<Self, Error> {
        let mut model = Self::new(min_samples)?;
        for (key, safe) in observations {
            model.record(key, safe);
        }
        Ok(model)
    }
}
