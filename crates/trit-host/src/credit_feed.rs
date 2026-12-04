//! 宿主侧反事实信用接线：每轮的执行结局折算成裁决，按批喂给影子学习器。
//!
//! 这里只做**观测与记账**：一轮 turn 在开头有一份可回放的决策输入
//! （计划、快照、上限、账本），在结尾有可观测的结局（完成裁决、副作用台账、
//! token 与墙钟）。把这两端拼成一对同 revision 的轨迹步骤，就能复用
//! [`estimate_credit`] 的 look-back 口径，而不是在宿主里另造一套基线。
//!
//! 不改派发：学习器只产出推荐；接线本身只读宿主已有状态。

use serde::{Deserialize, Serialize};
use trit_orch::counterfactual::{
    ReturnSpec, StepCost, StepCredit, WorldModelConfig, estimate_credit,
};
use trit_orch::{
    CheckReport, CheckResult, Error, Ledger, Limits, PolicyEvaluation, PolicyLearning,
    ShadowLearner, ShadowPolicy, Snapshot, TaskSpec, Ternary, TraceStep, builtin,
};

/// 一轮信用事件的紧凑记录；只存结论，不存可回放的原始轨迹。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreditRecord {
    pub task: String,
    pub verdict: Ternary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_bp: Option<i64>,
    pub band_bp: i64,
}

/// 跨轮 / 跨任务的信用汇总。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreditSummary {
    pub turns: u64,
    pub true_turns: u64,
    pub unknown_turns: u64,
    pub false_turns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_net_bp: Option<i64>,
    /// 按策略的优势视图；只从活的学习器取，纯记录汇总时为空。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub policies: Vec<PolicyAdvantage>,
}

impl CreditSummary {
    /// 从 session 里的紧凑信用事件汇总；供 fleet / 恢复包使用。
    pub fn from_records(records: &[CreditRecord]) -> Self {
        let mut summary = Self::default();
        let mut net_sum: i128 = 0;
        let mut net_count: u64 = 0;
        for record in records {
            summary.turns = summary.turns.saturating_add(1);
            match record.verdict {
                Ternary::True => summary.true_turns = summary.true_turns.saturating_add(1),
                Ternary::Unknown => summary.unknown_turns = summary.unknown_turns.saturating_add(1),
                Ternary::False => summary.false_turns = summary.false_turns.saturating_add(1),
            }
            if let Some(net) = record.net_bp {
                net_sum += i128::from(net);
                net_count = net_count.saturating_add(1);
            }
        }
        if net_count > 0 {
            summary.mean_net_bp = Some((net_sum / i128::from(net_count)) as i64);
        }
        summary
    }
}

/// 单个策略的优势视图。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyAdvantage {
    pub policy: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advantage_bp: Option<i64>,
    pub steps: usize,
    pub agreed_bp: u32,
}

/// 信用接线的配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CreditFeedConfig {
    /// 回报口径（与 CLI 同一套 basis point 语义）。
    pub spec: ReturnSpec,
    /// 经验世界模型的分组/先验。
    pub model: WorldModelConfig,
    /// 参与评估的内置影子策略名。
    pub policies: Vec<String>,
    /// 学习器窗口；`None` 表示永久累计。
    pub learner_window: Option<usize>,
    /// 原始轨迹最多保留多少轮（每轮两步）；`0` 表示不裁剪。
    pub max_turns: usize,
}

impl Default for CreditFeedConfig {
    fn default() -> Self {
        Self {
            spec: ReturnSpec::default(),
            model: WorldModelConfig::default(),
            policies: vec![
                "baseline".to_owned(),
                "longest_first".to_owned(),
                "eager".to_owned(),
                "critical_path".to_owned(),
            ],
            learner_window: None,
            max_turns: 64,
        }
    }
}

/// 一轮 turn 开始时的可回放输入。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnSnapshot {
    pub tasks: Vec<TaskSpec>,
    pub snapshot: Snapshot,
    pub limits: Limits,
    pub ledger: Ledger,
}

/// 一轮 turn 结束时可观测的结局。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnObservation {
    /// 完成裁决折算出的验收结果。
    pub result: CheckResult,
    /// 验收针对的任务定义版本，必须与 `TurnSnapshot.tasks[*].epoch` 一致。
    pub epoch: u64,
    /// 本轮结束时的副作用台账。
    pub ledger: Ledger,
    /// 本轮消耗的 token；只用于成本折算。
    pub tokens: u64,
    /// 本轮墙钟耗时（毫秒）；只用于成本折算。
    pub wall_ms: u64,
}

/// 一轮的反事实结论。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnCredit {
    /// 本步裁决；`Unknown` 表示落在噪声带内或样本不足。
    pub verdict: Ternary,
    /// `realized - expected - cost`，不可计算时为 `None`。
    pub net_bp: Option<i64>,
    /// 噪声带；`|net|` 不超过它时判 `Unknown`。
    pub band_bp: i64,
    /// 完整拆解（含逐任务信用）。
    pub credit: StepCredit,
}

/// 按轮累积的信用观测器。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreditFeed {
    config: CreditFeedConfig,
    steps: Vec<TraceStep>,
    costs: Vec<StepCost>,
    learner: ShadowLearner,
    turns: u64,
    last: Option<TurnCredit>,
    last_error: Option<String>,
}

impl CreditFeed {
    pub fn new(config: CreditFeedConfig) -> Result<Self, Error> {
        if config.policies.is_empty() {
            return Err(Error::InputParse {
                message: "信用接线至少要一个影子策略".to_owned(),
            });
        }
        for name in &config.policies {
            if builtin(name).is_none() {
                return Err(Error::UnknownShadowPolicy { name: name.clone() });
            }
        }
        let learner = match config.learner_window {
            Some(window) => ShadowLearner::windowed(window)?,
            None => ShadowLearner::new(),
        };
        Ok(Self {
            config,
            steps: Vec::new(),
            costs: Vec::new(),
            learner,
            turns: 0,
            last: None,
            last_error: None,
        })
    }

    pub fn config(&self) -> &CreditFeedConfig {
        &self.config
    }

    /// 已观测的轮数。
    pub fn turns(&self) -> u64 {
        self.turns
    }

    /// 当前保留的轨迹步数（每轮两步，受 `max_turns` 限制）。
    pub fn retained_steps(&self) -> usize {
        self.steps.len()
    }

    pub fn last(&self) -> Option<&TurnCredit> {
        self.last.as_ref()
    }

    /// 最近一次接线的错误；接线失败不会打断 turn，只在这里留痕。
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub fn learner(&self) -> &ShadowLearner {
        &self.learner
    }

    pub fn evaluations(&self) -> Vec<PolicyEvaluation> {
        self.learner.evaluations()
    }

    pub fn learning(&self) -> PolicyLearning {
        self.learner.learn()
    }

    /// 当前累计的信用汇总：轮数、裁决分布、平均净优势与逐策略优势。
    pub fn summary(&self) -> Result<CreditSummary, Error> {
        let report = estimate_credit(
            &self.steps,
            self.config.spec,
            self.config.model,
            &self.costs,
        )?;
        let mut summary = CreditSummary {
            turns: self.turns,
            ..CreditSummary::default()
        };
        let mut net_sum: i128 = 0;
        let mut net_count: u64 = 0;
        for (index, step) in report.steps.iter().enumerate() {
            if index % 2 == 1 {
                // 偶数下标是决策步，奇数是同一轮的结果观测步，不重复计数。
                continue;
            }
            match step.verdict {
                Ternary::True => summary.true_turns = summary.true_turns.saturating_add(1),
                Ternary::Unknown => summary.unknown_turns = summary.unknown_turns.saturating_add(1),
                Ternary::False => summary.false_turns = summary.false_turns.saturating_add(1),
            }
            if let Some(net) = step.net_bp {
                net_sum += i128::from(net);
                net_count = net_count.saturating_add(1);
            }
        }
        if net_count > 0 {
            summary.mean_net_bp = Some((net_sum / i128::from(net_count)) as i64);
        }
        summary.policies = self
            .learner
            .evaluations()
            .into_iter()
            .map(|evaluation| PolicyAdvantage {
                advantage_bp: evaluation.advantage(),
                steps: evaluation.report.steps,
                agreed_bp: evaluation.agreement_bp(),
                policy: evaluation.policy().to_owned(),
            })
            .collect();
        Ok(summary)
    }

    /// 观测一轮并返回该轮的裁决；第一步没有历史样本时必然是 `Unknown`。
    pub fn observe(
        &mut self,
        pre: &TurnSnapshot,
        after: &TurnObservation,
    ) -> Result<Option<TurnCredit>, Error> {
        self.last_error = None;
        if pre.tasks.is_empty() {
            return Ok(None);
        }
        let revision = self.turns;
        let mut pre_snapshot = pre.snapshot.clone();
        pre_snapshot.revision = revision;
        let pre_step = TraceStep {
            revision,
            tasks: pre.tasks.clone(),
            snapshot: pre_snapshot,
            limits: pre.limits.clone(),
            ledger: pre.ledger.clone(),
        };
        let mut after_snapshot = pre.snapshot.clone();
        after_snapshot.revision = revision;
        for task in &pre.tasks {
            if let Some(observation) = after_snapshot.observations.get_mut(&task.task.id) {
                observation.evidence = Some(CheckReport {
                    epoch: after.epoch,
                    checks: 1,
                    result: after.result,
                });
            }
        }
        let after_step = TraceStep {
            revision,
            tasks: pre.tasks.clone(),
            snapshot: after_snapshot,
            limits: pre.limits.clone(),
            ledger: after.ledger.clone(),
        };
        let pre_index = self.steps.len();
        self.steps.push(pre_step);
        self.costs.push(StepCost {
            tokens: after.tokens,
            wall_ms: after.wall_ms,
        });
        self.steps.push(after_step);
        self.costs.push(StepCost::default());

        let report = estimate_credit(
            &self.steps,
            self.config.spec,
            self.config.model,
            &self.costs,
        )?;
        let credit = report
            .steps
            .get(pre_index)
            .cloned()
            .ok_or_else(|| Error::InputParse {
                message: format!("轨迹缺少第 {pre_index} 步的裁决"),
            })?;

        let owned = self
            .config
            .policies
            .iter()
            .map(|name| {
                builtin(name).ok_or_else(|| Error::UnknownShadowPolicy { name: name.clone() })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let refs: Vec<&dyn ShadowPolicy> = owned.iter().map(|policy| policy.as_ref()).collect();
        let step = credit_step(&self.steps, pre_index)?;
        self.learner
            .observe_with_credit(&[step], &refs, &[credit.verdict])?;

        let turn = TurnCredit {
            verdict: credit.verdict,
            net_bp: credit.net_bp,
            band_bp: credit.band_bp,
            credit,
        };
        self.turns = self.turns.saturating_add(1);
        self.last = Some(turn.clone());
        self.trim();
        Ok(Some(turn))
    }

    /// 记录一次非致命错误，供宿主展示；不吞掉原始信息。
    pub fn record_error(&mut self, message: impl Into<String>) {
        self.last_error = Some(message.into());
    }

    fn trim(&mut self) {
        let max_turns = self.config.max_turns;
        if max_turns == 0 {
            return;
        }
        let max_steps = max_turns.saturating_mul(2);
        if self.steps.len() <= max_steps {
            return;
        }
        let drop = self.steps.len() - max_steps;
        self.steps.drain(0..drop);
        self.costs.drain(0..drop);
    }
}

fn credit_step(steps: &[TraceStep], index: usize) -> Result<TraceStep, Error> {
    steps.get(index).cloned().ok_or_else(|| Error::InputParse {
        message: format!("轨迹缺少第 {index} 步"),
    })
}
