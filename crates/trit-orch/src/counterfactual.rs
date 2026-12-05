//! 反事实信用分配：把一步选批的真实结果，与「同类任务的历史基线」对照，
//! 折算成有符号优势，并给出 `True / Unknown / False` 三值裁决。
//!
//! 边界：
//!
//! - **只读**：不派发、不写台账、不训练、不调用模型；报告只供人看与后续批次消费。
//! - **确定性**：全整数 basis point，无浮点、无随机数；同一输入必得同一输出。
//! - **look back**：模型只吸收当前步之前的观测，不用当前步的结果给自己做基线。
//! - **语料约定**：同一 `revision` 的连续 `TraceStep`；第 `t` 步的结果取自
//!   `t + 1` 步的台账与快照。最后一步没有后续观测，裁决恒为 `Unknown`。
//! - **口径**：量的是「相对同类基线的偏差」，不是因果效应；分不清就弃权。
//!   要判同一噪声下的因果效应，需要反事实动作集与更强的世界模型（后续批次）。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::policy::{Proposal, ShadowContext, ShadowPolicy};
use crate::{
    Effect, Error, EvidenceVerdict, Ledger, Observation, Plan, TaskSpec, Ternary, TraceStep,
    effect_operations,
};

/// 回报口径。全部 basis point，整数运算。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReturnSpec {
    /// 任务解算（效果确认或验收通过）计多少。
    pub resolve_bp: i64,
    /// 结果不明（在途、超时、断流、未验收）扣多少。
    pub undecided_bp: i64,
    /// 明确未发生（对账为 absent）扣多少。
    pub failed_bp: i64,
    /// 每 1000 token 扣多少。
    pub cost_bp_per_kilo_token: i64,
    /// 每 1000 ms 墙钟扣多少。
    pub cost_bp_per_kilo_ms: i64,
    /// 优势落在噪声带内时判 `Unknown`；这里是噪声带的下限。
    pub band_floor_bp: i64,
}

impl Default for ReturnSpec {
    fn default() -> Self {
        Self {
            resolve_bp: 10_000,
            undecided_bp: 2_000,
            failed_bp: 6_000,
            cost_bp_per_kilo_token: 0,
            cost_bp_per_kilo_ms: 0,
            band_floor_bp: 500,
        }
    }
}

impl ReturnSpec {
    /// 单步回报的摆幅：解算与未定之间的最大差。
    fn swing_bp(self) -> u128 {
        (self.resolve_bp.saturating_add(self.undecided_bp).max(0)) as u128
    }
}

/// 单步成本，来自宿主的 `TurnOutcome.metrics`；缺省为 0。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StepCost {
    pub tokens: u64,
    pub wall_ms: u64,
}

impl StepCost {
    /// 折算成 basis point；用 `i128` 中转，极端输入也不溢出。
    pub fn bp(self, spec: ReturnSpec) -> i64 {
        let tokens = i128::from(self.tokens) * i128::from(spec.cost_bp_per_kilo_token) / 1_000;
        let wall = i128::from(self.wall_ms) * i128::from(spec.cost_bp_per_kilo_ms) / 1_000;
        (tokens + wall).clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
    }
}

/// 一个任务在本步的执行结局。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskOutcome {
    /// 效果全部确认，或验收判定为 `Proved`。
    Resolved,
    /// 已发出但结果不明，或验收为 `Neither` / `Conflicted`。
    Undecided,
    /// 明确未发生（对账为 absent），或验收判定为 `Refuted`。
    Failed,
    /// 被选中但没有任何执行痕迹：派发没有落地，或任务没有可观测产物。
    NotRun,
    /// 没有后续步骤，读不到结果；不参与拟合，也不出裁决。
    Unobservable,
}

/// 经验世界模型的分组与先验配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, try_from = "WorldModelConfigWire")]
pub struct WorldModelConfig {
    /// 一个分组至少要有多少条观测才用自己的均值，否则回退到更粗的分组。
    pub min_samples: u32,
    /// 解算率的 Beta 先验 α。
    pub prior_alpha: u32,
    /// 解算率的 Beta 先验 β。
    pub prior_beta: u32,
}

impl Default for WorldModelConfig {
    fn default() -> Self {
        Self {
            min_samples: 5,
            prior_alpha: 1,
            prior_beta: 1,
        }
    }
}

impl WorldModelConfig {
    /// 拒绝会让后验计算除零或让“无样本”变成“有结论”的配置。
    ///
    /// `min_samples == 0` 时全局分支永远命中，零观测也会进 `prediction`；
    /// `prior_alpha + prior_beta == 0` 时 `total == 0`，两处除法直接 panic。
    pub fn validate(&self) -> Result<(), Error> {
        if self.min_samples == 0 {
            return Err(Error::WorldModelConfig {
                message: "min_samples 必须为正：0 会让零样本也出结论".to_owned(),
            });
        }
        if u64::from(self.prior_alpha) + u64::from(self.prior_beta) == 0 {
            return Err(Error::WorldModelConfig {
                message: "prior_alpha 与 prior_beta 不能同时为 0：后验归一化会除零".to_owned(),
            });
        }
        Ok(())
    }
}

/// 反序列化用的镜像：先按 `default` 收下字段，再过一遍 `validate`。
#[derive(Debug, Deserialize)]
#[serde(default)]
struct WorldModelConfigWire {
    min_samples: u32,
    prior_alpha: u32,
    prior_beta: u32,
}

impl Default for WorldModelConfigWire {
    fn default() -> Self {
        let config = WorldModelConfig::default();
        Self {
            min_samples: config.min_samples,
            prior_alpha: config.prior_alpha,
            prior_beta: config.prior_beta,
        }
    }
}

impl TryFrom<WorldModelConfigWire> for WorldModelConfig {
    type Error = Error;

    fn try_from(wire: WorldModelConfigWire) -> Result<Self, Error> {
        let config = Self {
            min_samples: wire.min_samples,
            prior_alpha: wire.prior_alpha,
            prior_beta: wire.prior_beta,
        };
        config.validate()?;
        Ok(config)
    }
}

/// 某个任务分组上的预测：解算概率与方差（basis point / basis point²）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prediction {
    pub group: String,
    pub samples: u32,
    pub p_resolved_bp: i64,
    /// 预测方差 = 后验均值方差 + Bernoulli 预测方差；带越大，越容易判 `Unknown`。
    pub var_bp2: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Counts {
    resolved: u32,
    unresolved: u32,
}

impl Counts {
    fn samples(self) -> u32 {
        self.resolved.saturating_add(self.unresolved)
    }
}

/// 经验世界模型：按任务形状分组的 Beta 后验，三级回退（全键 → 操作键 → 全局）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmpiricalWorldModel {
    full: BTreeMap<String, Counts>,
    ops: BTreeMap<String, Counts>,
    global: Counts,
    config: WorldModelConfig,
}

impl EmpiricalWorldModel {
    pub fn new(config: WorldModelConfig) -> Self {
        Self {
            full: BTreeMap::new(),
            ops: BTreeMap::new(),
            global: Counts::default(),
            config,
        }
    }

    /// 用 `t` 步观测 `t + 1` 步的结局；只有同一 `revision` 的相邻步骤才算样本。
    fn absorb(&mut self, step: &TraceStep, next: &TraceStep, selected: &[String]) {
        if step.revision != next.revision {
            return;
        }
        for id in selected {
            let Some(task) = step.tasks.iter().find(|task| &task.task.id == id) else {
                continue;
            };
            let observation = next.snapshot.observations.get(id);
            match observe(task, &next.ledger, observation) {
                TaskOutcome::Resolved => self.record(task, true),
                TaskOutcome::Failed | TaskOutcome::Undecided => self.record(task, false),
                TaskOutcome::NotRun | TaskOutcome::Unobservable => {}
            }
        }
    }

    fn record(&mut self, task: &TaskSpec, resolved: bool) {
        for counts in [
            self.full.entry(full_key(task)).or_default(),
            self.ops.entry(ops_key(task)).or_default(),
            &mut self.global,
        ] {
            if resolved {
                counts.resolved = counts.resolved.saturating_add(1);
            } else {
                counts.unresolved = counts.unresolved.saturating_add(1);
            }
        }
    }

    /// 预测该任务的解算概率；三级分组都不够样本时返回 `None`（弃权）。
    pub fn predict(&self, task: &TaskSpec) -> Option<Prediction> {
        let min = self.config.min_samples;
        let full = full_key(task);
        if let Some(counts) = self
            .full
            .get(&full)
            .filter(|counts| counts.samples() >= min)
        {
            return Some(self.prediction(format!("full:{full}"), *counts));
        }
        let ops = ops_key(task);
        if let Some(counts) = self.ops.get(&ops).filter(|counts| counts.samples() >= min) {
            return Some(self.prediction(format!("ops:{ops}"), *counts));
        }
        if self.global.samples() >= min {
            return Some(self.prediction("global".to_owned(), self.global));
        }
        None
    }

    fn prediction(&self, group: String, counts: Counts) -> Prediction {
        let alpha = u64::from(self.config.prior_alpha) + u64::from(counts.resolved);
        let beta = u64::from(self.config.prior_beta) + u64::from(counts.unresolved);
        let total = alpha + beta;
        let p_resolved_bp = ((alpha * 10_000) / total) as i64;
        let var_mean = (u128::from(alpha) * u128::from(beta) * 100_000_000u128)
            / ((u128::from(total)).pow(2) * (u128::from(total) + 1));
        let predictive = (p_resolved_bp * (10_000 - p_resolved_bp)) as u64;
        Prediction {
            group,
            samples: counts.samples(),
            p_resolved_bp,
            var_bp2: u64::try_from(var_mean)
                .unwrap_or(u64::MAX)
                .saturating_add(predictive),
        }
    }
}

/// 单个任务的信用拆解。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskCredit {
    pub task: String,
    pub outcome: TaskOutcome,
    /// 真实回报（basis point，可负）。
    pub realized_bp: i64,
    /// 同类基线期望；模型样本不足时为 `None`。
    pub expected_bp: Option<i64>,
    /// `realized - expected`；不可观测时为 `None`。
    pub credit_bp: Option<i64>,
    pub samples: u32,
    pub group: String,
}

/// 单个决策点的信用裁决。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepCredit {
    pub step: usize,
    pub realized_bp: i64,
    pub expected_bp: Option<i64>,
    pub advantage_bp: Option<i64>,
    pub cost_bp: i64,
    /// 扣掉成本后的净优势。
    pub net_bp: Option<i64>,
    /// 噪声带；`|net|` 不超过它时判 `Unknown`。
    pub band_bp: i64,
    pub verdict: Ternary,
    pub tasks: Vec<TaskCredit>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreditTotals {
    pub steps: usize,
    pub true_steps: usize,
    pub unknown_steps: usize,
    pub false_steps: usize,
    /// 所有可计算步骤的净优势均值；没有样本时为 `None`。
    pub mean_net_bp: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreditDeferReason {
    /// 没有轨迹步骤。
    EmptyCorpus,
    /// 没有任何可观测的后续状态（例如只有一步）。
    NoObservations,
    /// 有观测，但所有分组都没达到 `min_samples`。
    InsufficientSamples,
    /// 没有提供任何候选策略。
    NoPolicies,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreditDeferral {
    pub reason: CreditDeferReason,
    pub detail: String,
}

/// 反事实信用报告。只读产物，不产生任何副作用。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CounterfactualReport {
    pub spec: ReturnSpec,
    pub config: WorldModelConfig,
    pub steps: Vec<StepCredit>,
    pub totals: CreditTotals,
    /// 样本不足等原因导致的整体弃权；仍会给出逐步的 `Unknown`。
    pub deferred: Option<CreditDeferral>,
}

/// 在轨迹上逐点估计信用。模型只吸收当前步之前的观测（look back）。
pub fn estimate_credit(
    steps: &[TraceStep],
    spec: ReturnSpec,
    config: WorldModelConfig,
    costs: &[StepCost],
) -> Result<CounterfactualReport, Error> {
    config.validate()?;
    let mut model = EmpiricalWorldModel::new(config);
    let mut report = CounterfactualReport {
        spec,
        config,
        steps: Vec::new(),
        totals: CreditTotals::default(),
        deferred: None,
    };
    if steps.is_empty() {
        report.deferred = Some(CreditDeferral {
            reason: CreditDeferReason::EmptyCorpus,
            detail: "没有轨迹步骤；不出裁决".to_owned(),
        });
        return Ok(report);
    }

    let mut observed_any = false;
    let mut predicted_any = false;
    let mut net_sum: i128 = 0;
    let mut net_count: usize = 0;

    for (index, step) in steps.iter().enumerate() {
        let plan = Plan::new(step.revision, step.tasks.clone())?;
        let selection = plan.select_with_effects(&step.snapshot, &step.limits, &step.ledger)?;
        let next = steps
            .get(index + 1)
            .filter(|next| next.revision == step.revision);
        let cost_bp = costs.get(index).copied().unwrap_or_default().bp(spec);

        let mut tasks: Vec<TaskCredit> = Vec::new();
        let mut realized_bp: i64 = 0;
        let mut expected_bp: i64 = 0;
        let mut expected_complete = true;
        let mut observed = 0usize;
        let mut total_var: u128 = 0;

        for id in &selection.selected {
            let Some(task) = step.tasks.iter().find(|task| &task.task.id == id) else {
                continue;
            };
            let outcome = match next {
                Some(next) => observe(task, &next.ledger, next.snapshot.observations.get(id)),
                None => TaskOutcome::Unobservable,
            };
            let realized = value_of(outcome, spec);
            let prediction = model.predict(task);
            if prediction.is_some() {
                predicted_any = true;
            }
            let expected = prediction
                .as_ref()
                .map(|prediction| expected_value(prediction, spec));
            let credit = match (outcome, expected) {
                (TaskOutcome::Unobservable, _) => None,
                // 裸减在极端 spec 下会 panic 或回绕：信用值只是排序信号，饱和即可。
                (_, Some(expected)) => Some(realized.saturating_sub(expected)),
                (_, None) => None,
            };
            if outcome != TaskOutcome::Unobservable {
                observed += 1;
                realized_bp = realized_bp.saturating_add(realized);
                match expected {
                    Some(expected) => expected_bp = expected_bp.saturating_add(expected),
                    None => expected_complete = false,
                }
                if let Some(prediction) = &prediction {
                    total_var =
                        total_var.saturating_add(variance_value_bp2(prediction, spec.swing_bp()));
                }
            }
            tasks.push(TaskCredit {
                task: id.clone(),
                outcome,
                realized_bp: realized,
                expected_bp: expected,
                credit_bp: credit,
                samples: prediction
                    .as_ref()
                    .map_or(0, |prediction| prediction.samples),
                group: prediction
                    .as_ref()
                    .map_or_else(String::new, |prediction| prediction.group.clone()),
            });
        }

        observed_any |= observed > 0;
        let expected_total = (observed > 0 && expected_complete).then_some(expected_bp);
        let advantage = expected_total.map(|expected| realized_bp.saturating_sub(expected));
        let band = verdict_band_bp(total_var, spec.band_floor_bp);
        let net = advantage.map(|advantage| advantage.saturating_sub(cost_bp));
        let verdict = match (expected_total, net) {
            (Some(_), Some(net)) if net > band => Ternary::True,
            (Some(_), Some(net)) if net < -band => Ternary::False,
            _ => Ternary::Unknown,
        };
        if let Some(net) = net {
            net_sum += i128::from(net);
            net_count += 1;
        }

        report.steps.push(StepCredit {
            step: index,
            realized_bp,
            expected_bp: expected_total,
            advantage_bp: advantage,
            cost_bp,
            net_bp: net,
            band_bp: band,
            verdict,
            tasks,
        });

        if let Some(next) = next {
            model.absorb(step, next, &selection.selected);
        }
    }

    report.totals = CreditTotals {
        steps: report.steps.len(),
        true_steps: report
            .steps
            .iter()
            .filter(|step| step.verdict == Ternary::True)
            .count(),
        unknown_steps: report
            .steps
            .iter()
            .filter(|step| step.verdict == Ternary::Unknown)
            .count(),
        false_steps: report
            .steps
            .iter()
            .filter(|step| step.verdict == Ternary::False)
            .count(),
        mean_net_bp: (net_count > 0).then(|| (net_sum / net_count as i128) as i64),
    };

    report.deferred = if !observed_any {
        Some(CreditDeferral {
            reason: CreditDeferReason::NoObservations,
            detail: "没有可观测的后续状态；最后一步不判".to_owned(),
        })
    } else if !predicted_any {
        Some(CreditDeferral {
            reason: CreditDeferReason::InsufficientSamples,
            detail: format!(
                "所有分组的样本都不足 min_samples={}；不猜",
                config.min_samples
            ),
        })
    } else {
        None
    };

    Ok(report)
}

/// 读出一一步的执行结局：优先看副作用台账，其次看验收报告。
fn observe(spec: &TaskSpec, ledger: &Ledger, observation: Option<&Observation>) -> TaskOutcome {
    if !spec.effects.is_empty() {
        let mut any_state = false;
        let mut any_undecided = false;
        let mut any_refuted = false;
        let mut all_confirmed = true;
        for operation in effect_operations(spec) {
            match ledger.state(operation) {
                Some(Effect::Confirmed) => any_state = true,
                Some(Effect::Refuted) => {
                    any_state = true;
                    any_refuted = true;
                    all_confirmed = false;
                }
                Some(Effect::Prepared | Effect::Sending | Effect::Sent | Effect::Unknown) => {
                    any_state = true;
                    any_undecided = true;
                    all_confirmed = false;
                }
                None => all_confirmed = false,
            }
        }
        if any_undecided {
            return TaskOutcome::Undecided;
        }
        if any_refuted {
            return TaskOutcome::Failed;
        }
        if any_state && all_confirmed {
            return TaskOutcome::Resolved;
        }
        // 有痕迹但只解算了一部分：按未定处理，不按成功。
        if any_state {
            return TaskOutcome::Undecided;
        }
        return TaskOutcome::NotRun;
    }

    match observation.and_then(|observation| observation.evidence.as_ref()) {
        Some(report) if report.checks > 0 => match report.judgment(spec.epoch) {
            EvidenceVerdict::Proved => TaskOutcome::Resolved,
            EvidenceVerdict::Refuted => TaskOutcome::Failed,
            EvidenceVerdict::Neither | EvidenceVerdict::Conflicted => TaskOutcome::Undecided,
        },
        _ => TaskOutcome::NotRun,
    }
}

fn value_of(outcome: TaskOutcome, spec: ReturnSpec) -> i64 {
    match outcome {
        TaskOutcome::Resolved => spec.resolve_bp,
        TaskOutcome::Undecided => -spec.undecided_bp,
        TaskOutcome::Failed => -spec.failed_bp,
        TaskOutcome::NotRun | TaskOutcome::Unobservable => 0,
    }
}

/// 基线期望：按解算概率加权「解算收益」与「未定损失」。
fn expected_value(prediction: &Prediction, spec: ReturnSpec) -> i64 {
    let p = prediction.p_resolved_bp;
    let q = 10_000 - p;
    (p.saturating_mul(spec.resolve_bp) - q.saturating_mul(spec.undecided_bp)) / 10_000
}

/// 方差折算到回报空间（basis point²）。逐级饱和：裸乘在 `var_bp2` 很大时会
/// 直接溢出回绕成一个很小的方差，裁决就会从 Unknown 变成 True/False。
fn variance_value_bp2(prediction: &Prediction, swing_bp: u128) -> u128 {
    u128::from(prediction.var_bp2)
        .saturating_mul(swing_bp)
        .saturating_mul(swing_bp)
        / 100_000_000u128
}

/// 裁决带宽：方差开方加保底带宽，下限钳到 0。
///
/// 负的 `band_floor_bp` 会让 `net > band` / `net < -band` 在几乎任何取值下成立，
/// 把本该 Unknown 的裁决直接推成 True 或 False。
fn verdict_band_bp(variance: u128, band_floor_bp: i64) -> i64 {
    i64::try_from(variance.isqrt())
        .unwrap_or(i64::MAX)
        .saturating_add(band_floor_bp)
        .max(0)
}

fn full_key(task: &TaskSpec) -> String {
    let operations = effect_operations(task);
    let mut resolves = task.resolves.clone();
    resolves.sort_unstable();
    format!(
        "ops={};resolves={}",
        operations.join(","),
        resolves.join(",")
    )
}

fn ops_key(task: &TaskSpec) -> String {
    format!("ops={}", effect_operations(task).join(","))
}

/// 单个任务的反事实信号。只供排序消费，不参与裁决。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSignal {
    pub task: String,
    pub true_steps: usize,
    pub unknown_steps: usize,
    pub false_steps: usize,
    /// 该任务参与步骤里可计算净优势的中位数；没有样本时为 `None`。
    pub median_net_bp: Option<i64>,
}

/// 按任务聚合的反事实信号。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CounterfactualSignal {
    pub tasks: BTreeMap<String, TaskSignal>,
}

impl CounterfactualSignal {
    /// 从报告聚合：逐步的裁决记到该步所有任务名下。
    ///
    /// 一步的裁决是整批任务的联合判断，因此同一 `StepCredit` 里的任务共享同一计数；
    /// `Unknown` 单独计，不进「已定步」分母。
    pub fn from_report(report: &CounterfactualReport) -> Self {
        let mut tasks: BTreeMap<String, TaskSignal> = BTreeMap::new();
        let mut nets: BTreeMap<String, Vec<i64>> = BTreeMap::new();
        for step in &report.steps {
            for credit in &step.tasks {
                let entry = tasks
                    .entry(credit.task.clone())
                    .or_insert_with(|| TaskSignal {
                        task: credit.task.clone(),
                        true_steps: 0,
                        unknown_steps: 0,
                        false_steps: 0,
                        median_net_bp: None,
                    });
                match step.verdict {
                    Ternary::True => entry.true_steps += 1,
                    Ternary::Unknown => entry.unknown_steps += 1,
                    Ternary::False => entry.false_steps += 1,
                }
                if let Some(net) = step.net_bp {
                    nets.entry(credit.task.clone()).or_default().push(net);
                }
            }
        }
        for (task, mut values) in nets {
            values.sort_unstable();
            if let Some(entry) = tasks.get_mut(&task) {
                // 偶数取中位偏小的一侧，避免浮点与溢出。
                entry.median_net_bp = Some(values[(values.len() - 1) / 2]);
            }
        }
        Self { tasks }
    }

    pub fn task(&self, task: &str) -> Option<&TaskSignal> {
        self.tasks.get(task)
    }

    /// 只有「已定步里 `False` 占多数」才算前移信号；平票、全 `Unknown`、无信号都不前移。
    pub fn is_mostly_false(&self, task: &str) -> bool {
        self.tasks
            .get(task)
            .is_some_and(|signal| signal.false_steps > signal.true_steps)
    }
}

/// 一个策略在本步给出的替代动作，以及世界模型对该动作的期望。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionOption {
    pub policy: String,
    /// 该策略在本步会选的集合；已剔除会重发在途 / 已确认副作用的任务。
    pub selected: Vec<String>,
    /// 与内核实际选择是否不同（集合或顺序）。
    pub changed: bool,
    /// 被安全过滤掉的额外任务（会重发 `Sending/Sent/Unknown/Confirmed` 的副作用）。
    pub unsafe_extra: Vec<String>,
    /// 世界模型对该集合的期望回报；任一任务没有预测时为 `None`。
    pub expected_bp: Option<i64>,
    /// 实际毛回报减该选项期望；不可比时为 `None`。
    pub delta_bp: Option<i64>,
    pub band_bp: i64,
    /// `True` 表示实际更好，`False` 表示该替代更好，带内为 `Unknown`。
    pub verdict: Ternary,
    /// 参与期望的任务里最少的样本数；没有任务时为 0。
    pub samples: u32,
}

/// 单步的反事实动作枚举。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepActions {
    pub step: usize,
    /// 内核实际选择。
    pub actual: Vec<String>,
    /// 实际毛回报；没有可观测后续时为 `None`。
    pub realized_bp: Option<i64>,
    pub options: Vec<ActionOption>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionTotals {
    pub steps: usize,
    pub options: usize,
    pub changed: usize,
    pub actual_better: usize,
    pub alternative_better: usize,
    pub unknown: usize,
    /// 所有可比选项的 `delta_bp` 均值；没有样本时为 `None`。
    pub mean_delta_bp: Option<i64>,
}

/// 反事实动作集报告：逐步列出影子策略的替代选择与模型期望。
///
/// 只做**单步 swap-in**：替代集合只用当前步的只读上下文生成，期望来自
/// 同类历史基线；不重放下游轨迹，也不声称是因果效应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionReport {
    pub spec: ReturnSpec,
    pub config: WorldModelConfig,
    pub steps: Vec<StepActions>,
    pub totals: ActionTotals,
    pub deferred: Option<CreditDeferral>,
}

/// 逐步枚举替代动作。模型只吸收当前步之前的观测，与实际信用估算同一口径。
pub fn estimate_actions(
    steps: &[TraceStep],
    spec: ReturnSpec,
    config: WorldModelConfig,
    policies: &[Box<dyn ShadowPolicy>],
) -> Result<ActionReport, Error> {
    config.validate()?;
    let mut report = ActionReport {
        spec,
        config,
        steps: Vec::new(),
        totals: ActionTotals::default(),
        deferred: None,
    };
    if steps.is_empty() {
        report.deferred = Some(CreditDeferral {
            reason: CreditDeferReason::EmptyCorpus,
            detail: "没有轨迹步骤；不枚举替代动作".to_owned(),
        });
        return Ok(report);
    }
    if policies.is_empty() {
        report.deferred = Some(CreditDeferral {
            reason: CreditDeferReason::NoPolicies,
            detail: "没有候选策略；不枚举替代动作".to_owned(),
        });
        return Ok(report);
    }

    let mut model = EmpiricalWorldModel::new(config);
    let mut observed_any = false;
    let mut expected_any = false;
    let mut delta_sum: i128 = 0;
    let mut delta_count: usize = 0;

    for (index, step) in steps.iter().enumerate() {
        let plan = Plan::new(step.revision, step.tasks.clone())?;
        let selection = plan.select_with_effects(&step.snapshot, &step.limits, &step.ledger)?;
        let next = steps
            .get(index + 1)
            .filter(|next| next.revision == step.revision);

        let realized = next.and_then(|next| {
            let mut total = 0i64;
            let mut observed = 0usize;
            for id in &selection.selected {
                let Some(task) = step.tasks.iter().find(|task| &task.task.id == id) else {
                    continue;
                };
                let outcome = observe(task, &next.ledger, next.snapshot.observations.get(id));
                if outcome == TaskOutcome::Unobservable {
                    continue;
                }
                observed += 1;
                total = total.saturating_add(value_of(outcome, spec));
            }
            (observed > 0).then_some(total)
        });
        observed_any |= realized.is_some();

        let context = ShadowContext {
            selection: &selection,
            tasks: &step.tasks,
            ledger: &step.ledger,
            limits: &step.limits,
        };
        let mut options = Vec::with_capacity(policies.len());
        for policy in policies {
            let proposal = policy.propose(&context);
            let (selected, unsafe_extra) =
                alternative_selection(&proposal, &selection.selected, &step.tasks, &step.ledger);
            let changed = selected != selection.selected;
            let (expected_bp, variance, samples) =
                expected_selection(&selected, &step.tasks, &model, spec);
            if expected_bp.is_some() {
                expected_any = true;
            }
            let band_bp = verdict_band_bp(variance, spec.band_floor_bp);
            let delta_bp = match (realized, expected_bp) {
                (Some(realized), Some(expected)) => Some(realized.saturating_sub(expected)),
                _ => None,
            };
            let verdict = match delta_bp {
                Some(delta) if delta > band_bp => Ternary::True,
                Some(delta) if delta < -band_bp => Ternary::False,
                _ => Ternary::Unknown,
            };
            if let Some(delta) = delta_bp {
                delta_sum += i128::from(delta);
                delta_count += 1;
            }
            report.totals.options += 1;
            if changed {
                report.totals.changed += 1;
            }
            match verdict {
                Ternary::True => report.totals.actual_better += 1,
                Ternary::False => report.totals.alternative_better += 1,
                Ternary::Unknown => report.totals.unknown += 1,
            }
            options.push(ActionOption {
                policy: policy.name().to_owned(),
                selected,
                changed,
                unsafe_extra,
                expected_bp,
                delta_bp,
                band_bp,
                verdict,
                samples,
            });
        }

        report.steps.push(StepActions {
            step: index,
            actual: selection.selected.clone(),
            realized_bp: realized,
            options,
        });

        if let Some(next) = next {
            model.absorb(step, next, &selection.selected);
        }
    }

    report.totals.steps = report.steps.len();
    report.totals.mean_delta_bp =
        (delta_count > 0).then(|| (delta_sum / delta_count as i128) as i64);
    report.deferred = if !observed_any {
        Some(CreditDeferral {
            reason: CreditDeferReason::NoObservations,
            detail: "没有可观测的后续状态；不比较替代动作".to_owned(),
        })
    } else if !expected_any {
        Some(CreditDeferral {
            reason: CreditDeferReason::InsufficientSamples,
            detail: format!(
                "所有候选任务的样本都不足 min_samples={}；不猜",
                config.min_samples
            ),
        })
    } else {
        None
    };
    Ok(report)
}

/// 把策略提议折成一个可执行的替代集合：额外任务先做安全过滤，再统一顺序。
fn alternative_selection(
    proposal: &Proposal,
    actual: &[String],
    tasks: &[TaskSpec],
    ledger: &Ledger,
) -> (Vec<String>, Vec<String>) {
    let mut selected: Vec<String> = actual
        .iter()
        .filter(|id| !proposal.skip.iter().any(|skip| skip == *id))
        .cloned()
        .collect();
    let mut unsafe_extra = Vec::new();
    let mut extras = Vec::new();
    for id in &proposal.extra {
        if selected.iter().any(|selected| selected == id) || extras.iter().any(|extra| extra == id)
        {
            continue;
        }
        let Some(task) = tasks.iter().find(|task| &task.task.id == id) else {
            continue;
        };
        // 会重发效果可能已发生的操作：不可执行，不能进反事实动作集。
        let in_flight = effect_operations(task).into_iter().any(|operation| {
            matches!(
                ledger.state(operation),
                Some(Effect::Sending | Effect::Sent | Effect::Unknown | Effect::Confirmed)
            )
        });
        if in_flight {
            unsafe_extra.push(id.clone());
        } else {
            extras.push(id.clone());
        }
    }
    // 新加的任务按计划里的原始顺序排，不按策略的提议顺序。
    extras.sort_by_key(|id| {
        tasks
            .iter()
            .position(|task| &task.task.id == id)
            .unwrap_or(usize::MAX)
    });
    selected.extend(extras);
    if let Some(order) = &proposal.order {
        let set: std::collections::BTreeSet<&str> = selected.iter().map(String::as_str).collect();
        let order_set: std::collections::BTreeSet<&str> =
            order.iter().map(String::as_str).collect();
        if order_set == set && order_set.len() == order.len() {
            selected.clone_from(order);
        }
    }
    (selected, unsafe_extra)
}

/// 用世界模型给一个替代集合估期望与方差；任一任务缺预测就整体弃权。
fn expected_selection(
    selected: &[String],
    tasks: &[TaskSpec],
    model: &EmpiricalWorldModel,
    spec: ReturnSpec,
) -> (Option<i64>, u128, u32) {
    if selected.is_empty() {
        return (Some(0), 0, 0);
    }
    let mut expected = 0i64;
    let mut variance = 0u128;
    let mut samples = u32::MAX;
    for id in selected {
        let Some(task) = tasks.iter().find(|task| &task.task.id == id) else {
            return (None, 0, 0);
        };
        let Some(prediction) = model.predict(task) else {
            return (None, 0, 0);
        };
        expected = expected.saturating_add(expected_value(&prediction, spec));
        variance = variance.saturating_add(variance_value_bp2(&prediction, spec.swing_bp()));
        samples = samples.min(prediction.samples);
    }
    (Some(expected), variance, samples)
}
