//! Fleet 执行层（B7.6）：把 `Plan` 的三元依赖图交给 `trit-schedule` 的 runtime 执行。
//!
//! 分工明确，不造第二套调度：
//! - 依赖语义（True 必需 / False 可选 / Unknown 延迟）、worker 并发上限、失败后不再
//!   启动新任务 —— 全部复用 `trit_schedule::runtime`；
//! - 本节只负责把每个子任务的产出映射成稳定引用 [`DelegationResult`]
//!   （`task@epoch#digest`），并区分“没轮到”与“被取消”。
//!
//! 未执行任务的归类：
//! - 显式取消（`CancelToken` 已置位）→ [`DelegationStatus::Aborted`]；
//! - 上游失败或 Unknown 依赖 → [`DelegationStatus::Deferred`]。
//!
//! 两类都**不可复用**（`reusable() == false`），因此不会被当成完成证据。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use trit_schedule::runtime::{
    CancelToken, RuntimeConfig, RuntimeMetrics, RuntimeTask, run_with_config,
};

use crate::{
    DelegationResult, DelegationStatus, Error, OutputContract, Plan, Resources, TaskSpec,
    digest_hex,
};

/// 失败的处置类别。
///
/// 调度只该根据这个类别决定下一步，而不是从错误文案里猜：
/// - [`FailureKind::Transient`]：宿主侧瞬时故障，重试可能恢复；
/// - [`FailureKind::Policy`]：权限、写保护或策略拒绝，重试不会改变结论；
/// - [`FailureKind::Semantic`]：语义矛盾、协议不成立或模型没有给出可执行结果，
///   重试同一输入只会重复同一个错误；
/// - [`FailureKind::Unverified`]：任务返回了内容，但没有宿主可核验的完成证据；
/// - [`FailureKind::Unknown`]：宿主无法归类，默认不自动重试。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    Transient,
    Policy,
    Semantic,
    Unverified,
    Unknown,
}

impl FailureKind {
    /// 只有瞬时段允许自动重试；其余类别需要换路径、补证据或问人。
    pub const fn retryable(self) -> bool {
        matches!(self, Self::Transient)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Transient => "transient",
            Self::Policy => "policy",
            Self::Semantic => "semantic",
            Self::Unverified => "unverified",
            Self::Unknown => "unknown",
        }
    }
}

/// runner 返回的失败：只有类别与说明，任务身份由 fleet 在写入报告时补上。
///
/// 不提供从任意字符串构造的默认转换，避免把「错误文案像超时」误当成可重试。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetJobError {
    pub kind: FailureKind,
    pub message: String,
}

impl FleetJobError {
    pub fn new(kind: FailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn transient(message: impl Into<String>) -> Self {
        Self::new(FailureKind::Transient, message)
    }

    pub fn policy(message: impl Into<String>) -> Self {
        Self::new(FailureKind::Policy, message)
    }

    pub fn semantic(message: impl Into<String>) -> Self {
        Self::new(FailureKind::Semantic, message)
    }

    pub fn unverified(message: impl Into<String>) -> Self {
        Self::new(FailureKind::Unverified, message)
    }

    pub fn unknown(message: impl Into<String>) -> Self {
        Self::new(FailureKind::Unknown, message)
    }
}

/// 报告里的失败：任务身份取自计划，不取自 runner 自述。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetFailure {
    pub task: String,
    pub kind: FailureKind,
    pub message: String,
}

impl FleetFailure {
    pub fn retryable(&self) -> bool {
        self.kind.retryable()
    }
}

/// 子任务执行器的产出。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetOutput {
    /// 结果内容；digest 由它计算。
    pub content: Vec<u8>,
    /// 实际消耗的 token。
    pub tokens: u64,
    /// 这个结果是否已由宿主证实为完成。
    ///
    /// `false` 不是「内容不完整」，而是「没有可核验的完成证据」：fleet 会把该任务
    /// 记为失败，下游依赖随之延迟。进程零退出、返回了一段文本，都不等于完成。
    pub proved: bool,
}

/// Fleet 执行配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FleetConfig {
    /// 并发 worker 上限（至少 1）。
    pub workers: usize,
    /// 可选资源容量；`None` 表示不限资源，只限 worker。
    pub capacity: Option<Resources>,
}

impl FleetConfig {
    pub fn new(workers: usize) -> Self {
        Self {
            workers,
            capacity: None,
        }
    }

    pub fn with_capacity(mut self, capacity: Resources) -> Self {
        self.capacity = Some(capacity);
        self
    }
}

/// 一次 fleet 执行的结果视图。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetReport {
    /// 每个任务的稳定结果引用，按任务 ID 排序。
    pub results: BTreeMap<String, DelegationResult>,
    /// 已证实完成任务的可用产出；失败/未执行任务不会在这里出现。
    pub handoffs: BTreeMap<String, FleetArtifact>,
    /// 成功完成的任务（按 ID 排序）。
    pub completed: Vec<String>,
    /// 第一个失败任务（与 runtime 一致，只记第一个）。
    ///
    /// 任务名以计划为准，类别来自宿主 runner；runner 没有给出类别时记 Unknown，
    /// 不从错误文案推断。
    pub failed: Option<FleetFailure>,
    /// 因上游失败或 Unknown 依赖而未执行的任务。
    pub deferred: Vec<String>,
    /// 被取消或未启动的任务。
    pub cancelled: Vec<String>,
    /// runtime 统计快照（并发/成本基线）。
    pub metrics: RuntimeMetrics,
}

impl FleetReport {
    /// 取某个任务的结果引用。
    pub fn result(&self, task: &str) -> Option<&DelegationResult> {
        self.results.get(task)
    }

    /// 该任务的结果是否可作为下游输入（只有 Completed 可以）。
    pub fn reusable(&self, task: &str) -> bool {
        self.results
            .get(task)
            .is_some_and(DelegationResult::reusable)
    }

    /// 本轮失败是否属于宿主判定可重试的类别（只对 Transient 为真）。
    pub fn failed_is_retryable(&self) -> bool {
        self.failed.as_ref().is_some_and(FleetFailure::retryable)
    }

    /// 取某个已证实任务的完整产出（内容 + 稳定引用）。
    pub fn handoff(&self, task: &str) -> Option<&FleetArtifact> {
        self.handoffs.get(task)
    }

    /// 稳定引用视图：`task -> task@epoch#digest`。
    pub fn references(&self) -> BTreeMap<&str, String> {
        self.results
            .iter()
            .map(|(task, result)| (task.as_str(), result.reference()))
            .collect()
    }
}

/// 交给某个任务的直接上游结果。
///
/// 只包含已经 `Completed` 且被宿主证实的结果；`Failed` / `Deferred` / `Aborted`
/// 不会出现在这里，避免下游把未证实内容当成输入。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FleetInput {
    pub upstream: Vec<FleetArtifact>,
}

impl FleetInput {
    pub fn is_empty(&self) -> bool {
        self.upstream.is_empty()
    }

    /// 把上游结果渲染成宿主可放进 objective 的文本；按字符预算截断，避免一个子任务
    /// 的产出挤掉整个父上下文。空输入返回空串。
    pub fn render(&self, max_chars: usize) -> String {
        let mut out = String::new();
        let mut left = max_chars;
        for artifact in &self.upstream {
            if left == 0 {
                break;
            }
            let header = format!("\n### 上游 {}（{}）\n", artifact.task, artifact.reference());
            if header.chars().count() >= left {
                out.extend(header.chars().take(left));
                break;
            }
            out.push_str(&header);
            left -= header.chars().count();
            let content = String::from_utf8_lossy(&artifact.content);
            let taken: String = content.chars().take(left).collect();
            left -= taken.chars().count();
            out.push_str(&taken);
            out.push('\n');
        }
        out
    }
}

/// 一份可消费的上游结果：稳定引用 + 内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetArtifact {
    pub task: String,
    pub epoch: u64,
    pub digest: String,
    pub content: Vec<u8>,
    /// 产出提交时声明的输出契约；下游可据此决定按文本还是 JSON 解析。
    pub contract: Option<OutputContract>,
}

impl FleetArtifact {
    pub fn reference(&self) -> String {
        format!("{}@{}#{}", self.task, self.epoch, self.digest)
    }
}

/// 按 `plan` 的三元依赖图执行子任务。
///
/// `runner` 是宿主动作（模型调用、工具调用等），按任务定义执行并返回内容；
/// 返回 `Err(message)` 表示该任务失败。这是不携带失败类别、也不传上游的兼容入口；
/// 需要分类或 handoff 时用 [`execute_with_handoff`]。
pub fn execute<F>(
    plan: &Plan,
    config: FleetConfig,
    cancel: CancelToken,
    runner: F,
) -> Result<FleetReport, Error>
where
    F: Fn(&TaskSpec, &CancelToken) -> Result<FleetOutput, String> + Send + Sync + 'static,
{
    execute_with_handoff(plan, config, cancel, move |task, cancel, _input| {
        runner(task, cancel).map_err(FleetJobError::unknown)
    })
}

/// 同 [`execute`]，但 runner 会收到该任务的直接上游产出，并返回带类别的失败。
///
/// 上游只包含 `Completed` 且 `proved=true` 的结果；依赖顺序是准入条件，内容才是
/// handoff 的输入。没有上游时 `FleetInput` 为空，不改变旧 runner 的行为。
pub fn execute_with_handoff<F>(
    plan: &Plan,
    config: FleetConfig,
    cancel: CancelToken,
    runner: F,
) -> Result<FleetReport, Error>
where
    F: Fn(&TaskSpec, &CancelToken, &FleetInput) -> Result<FleetOutput, FleetJobError>
        + Send
        + Sync
        + 'static,
{
    if config.workers == 0 {
        return Err(Error::NoWorkers);
    }
    let runner = Arc::new(runner);
    let results: Arc<Mutex<BTreeMap<String, DelegationResult>>> =
        Arc::new(Mutex::new(BTreeMap::new()));
    let handoffs: Arc<Mutex<BTreeMap<String, FleetArtifact>>> =
        Arc::new(Mutex::new(BTreeMap::new()));
    // 失败类别由 runner 给出，任务身份由 fleet 补；runtime 只保留第一条失败文案。
    let failures: Arc<Mutex<Vec<(String, FleetJobError)>>> = Arc::new(Mutex::new(Vec::new()));

    let mut tasks = Vec::with_capacity(plan.tasks().len());
    for spec in plan.tasks() {
        let id = spec.task.id.clone();
        let epoch = spec.epoch;
        let priority = spec.task.priority;
        let deps = spec.task.deps.clone();
        let requirements = spec.requirements;
        let job_spec = spec.clone();
        let job_runner = Arc::clone(&runner);
        let job_results = Arc::clone(&results);
        let job_handoffs = Arc::clone(&handoffs);
        let job_failures = Arc::clone(&failures);
        let task = RuntimeTask::new(id, deps, move |cancel| {
            let record = |status: DelegationStatus, digest: String, tokens: u64| {
                if let Ok(mut map) = job_results.lock() {
                    map.insert(
                        job_spec.task.id.clone(),
                        DelegationResult {
                            task: job_spec.task.id.clone(),
                            epoch,
                            digest,
                            status,
                            tokens,
                        },
                    );
                }
            };
            let remember_failure = |failure: &FleetJobError| {
                if let Ok(mut list) = job_failures.lock() {
                    list.push((job_spec.task.id.clone(), failure.clone()));
                }
            };
            // 只取直接依赖的已完成产出；非直接上游不会隐式进入 context。
            let input = {
                let upstream = job_handoffs
                    .lock()
                    .ok()
                    .map(|map| {
                        job_spec
                            .task
                            .deps
                            .iter()
                            .filter_map(|dependency| map.get(&dependency.task).cloned())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                FleetInput { upstream }
            };
            match job_runner(&job_spec, cancel, &input) {
                Ok(output) if output.proved => {
                    if let Some(contract) = &job_spec.output {
                        match contract.validate(&output.content) {
                            Ok(()) => {}
                            Err(reason) => {
                                let failure = FleetJobError::semantic(format!(
                                    "输出契约未通过（{}）: {reason}",
                                    job_spec.task.id
                                ));
                                remember_failure(&failure);
                                record(
                                    DelegationStatus::Failed {
                                        message: failure.message.clone(),
                                    },
                                    digest_hex(failure.message.as_bytes()),
                                    output.tokens,
                                );
                                return Err(failure.message);
                            }
                        }
                    }
                    let digest = digest_hex(&output.content);
                    record(DelegationStatus::Completed, digest.clone(), output.tokens);
                    if let Ok(mut map) = job_handoffs.lock() {
                        map.insert(
                            job_spec.task.id.clone(),
                            FleetArtifact {
                                task: job_spec.task.id.clone(),
                                epoch,
                                digest,
                                content: output.content,
                                contract: job_spec.output.clone(),
                            },
                        );
                    }
                    Ok(())
                }
                Ok(output) => {
                    // 产出不是证据：没有宿主证实的完成，不能记 Completed，也不能
                    // 让下游把这段内容当成可复用输入。
                    let failure = FleetJobError::unverified(
                        "subtask returned without host-proved completion",
                    );
                    remember_failure(&failure);
                    record(
                        DelegationStatus::Failed {
                            message: failure.message.clone(),
                        },
                        digest_hex(failure.message.as_bytes()),
                        output.tokens,
                    );
                    Err(failure.message)
                }
                Err(failure) => {
                    remember_failure(&failure);
                    record(
                        DelegationStatus::Failed {
                            message: failure.message.clone(),
                        },
                        digest_hex(failure.message.as_bytes()),
                        0,
                    );
                    Err(failure.message)
                }
            }
        })
        .with_priority(priority)
        .with_requirements(requirements);
        tasks.push(task);
    }

    let mut runtime_config = RuntimeConfig::new(config.workers.min(64));
    if let Some(capacity) = config.capacity {
        runtime_config = runtime_config.with_capacity(capacity);
    }
    let report = run_with_config(tasks, runtime_config, cancel.clone()).map_err(|error| {
        Error::FleetRuntime {
            message: error.to_string(),
        }
    })?;

    // runtime 已结束，所有 job 闭包都已丢弃；Arc 应当可以唯一取出。
    let mut results = match Arc::try_unwrap(results) {
        Ok(mutex) => mutex.into_inner().unwrap_or_default(),
        Err(shared) => shared.lock().map(|map| map.clone()).unwrap_or_default(),
    };
    let handoffs = match Arc::try_unwrap(handoffs) {
        Ok(mutex) => mutex.into_inner().unwrap_or_default(),
        Err(shared) => shared.lock().map(|map| map.clone()).unwrap_or_default(),
    };
    let failures = match Arc::try_unwrap(failures) {
        Ok(mutex) => mutex.into_inner().unwrap_or_default(),
        Err(shared) => shared.lock().map(|list| list.clone()).unwrap_or_default(),
    };
    let failed = report.failed.as_ref().map(|runtime| {
        // runtime 只保留第一条失败，分类也必须取第一条：取最后一条会让
        // `FleetFailure.kind` 与 `message` 描述的不是同一次失败。
        let classified = failures
            .iter()
            .find(|(task, _)| task == &runtime.task)
            .map(|(_, failure)| failure);
        FleetFailure {
            task: runtime.task.clone(),
            kind: classified
                .map(|failure| failure.kind)
                .unwrap_or(FailureKind::Unknown),
            message: runtime.message.clone(),
        }
    });

    let epoch_of = |task: &str| plan.task(task).map(|spec| spec.epoch).unwrap_or(0);
    let cancelled_by_user = cancel.is_cancelled();
    let not_started = if cancelled_by_user {
        DelegationStatus::Aborted
    } else {
        DelegationStatus::Deferred
    };
    for id in &report.cancelled {
        results
            .entry(id.clone())
            .or_insert_with(|| DelegationResult {
                task: id.clone(),
                epoch: epoch_of(id),
                digest: digest_hex(b""),
                status: not_started.clone(),
                tokens: 0,
            });
    }
    for deferred in &report.deferred {
        results
            .entry(deferred.id.clone())
            .or_insert_with(|| DelegationResult {
                task: deferred.id.clone(),
                epoch: epoch_of(&deferred.id),
                digest: digest_hex(b""),
                status: DelegationStatus::Deferred,
                tokens: 0,
            });
    }
    if let Some(failure) = &failed {
        results
            .entry(failure.task.clone())
            .or_insert_with(|| DelegationResult {
                task: failure.task.clone(),
                epoch: epoch_of(&failure.task),
                digest: digest_hex(failure.message.as_bytes()),
                status: DelegationStatus::Failed {
                    message: failure.message.clone(),
                },
                tokens: 0,
            });
    }

    // 列表与 results 状态保持一致：显式取消 → cancelled；上游失败 / 未知依赖 → deferred。
    // runtime 对未执行任务可能同时记录在 deferred 与 cancelled，这里用集合去重。
    let mut deferred: std::collections::BTreeSet<String> =
        report.deferred.into_iter().map(|task| task.id).collect();
    let mut cancelled: Vec<String> = Vec::new();
    for id in &report.cancelled {
        if cancelled_by_user {
            cancelled.push(id.clone());
        } else {
            deferred.insert(id.clone());
        }
    }
    let deferred: Vec<String> = deferred.into_iter().collect();
    cancelled.sort_unstable();
    cancelled.dedup();

    Ok(FleetReport {
        results,
        handoffs,
        completed: report.completed,
        failed,
        deferred,
        cancelled,
        metrics: report.metrics,
    })
}
