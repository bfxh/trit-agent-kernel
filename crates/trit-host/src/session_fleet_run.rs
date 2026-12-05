//! 执行多会话调度计划：复用 `trit_orch::fleet::execute` 的依赖/并发/失败传播。
//!
//! 与 `run_fleet` 的 Mutex 串行版不同，这里的 runner 是 `Fn + Send + Sync`：
//! 每个任务在 worker 线程里独立创建 provider/model，真正的并发由 fleet runtime
//! 的 `workers` 决定。写权限仍按 `WorkspaceConfig` 默认只读，不开旁路。
//!
//! 失败语义沿用 fleet：第一个失败后不再启动新任务，未启动的进 `cancelled`/`deferred`。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use trit_orch::{
    CancelToken, DEFAULT_WORKSPACE, Dependency, FailureKind, FleetConfig, FleetInput,
    FleetJobError, FleetOutput, Plan, Task, TaskGuidance, TaskSpec, Ternary, TokenUsage,
    execute_with_handoff,
};

use crate::cost::{self, BudgetAlert, CostEstimate, PriceTable};
use crate::fleet_runner::fleet_error_from_agent;
use crate::model_routes::FleetModelRoutes;

use crate::openai::{OpenAiConfig, OpenAiProvider};
use crate::provider::{ProviderModel, default_tools};
use crate::session::{SessionEvent, SessionLog, SessionRecord};
use crate::session_fleet::SessionFleetReport;
use crate::skills::plan_skills;
use crate::tool_policy::ToolPolicy;
use crate::tools::WorkspaceConfig;
use crate::{
    AgentError, ContextPolicy, HeadlessConfig, run_headless, run_headless_with_policy,
    turn_spec_from_task_with_input,
};

pub const SESSION_FLEET_RUN_SCHEMA: u32 = 1;

#[derive(Debug, Clone, Default)]
pub struct FleetRunOptions {
    pub workers: usize,
    pub max_steps: usize,
    /// 失败后重跑未完成任务（deferred + 失败任务）的次数上限。
    pub retries: usize,
    /// 美元预算；0 表示不限。达到 80% 时报告告警，不改变执行行为。
    pub budget_usd: f64,
    /// 允许作为任务 workspace 根的目录白名单；空表示只允许 `workspace` 回退根。
    ///
    /// 会话 meta 的 `project` / `project_path` 是不可信输入，不能直接当写根。
    /// 每个根都会 canonicalize；任务 workspace 必须等于某个根或位于其子树内，
    /// symlink 逃逸也会在 canonicalize 后被拒。
    pub allowed_workspaces: Vec<PathBuf>,
    /// 启用技能规划时传入扫描结果；`None` 表示不加载技能。
    pub skills: Option<crate::skills::SkillScan>,
    /// 显式技能名；空时按每个任务的 objective 自动匹配触发词。
    pub skill_names: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FleetRunOutcome {
    pub schema: u32,
    /// 实际执行轮数（首次 + 重试）。
    #[serde(default)]
    pub attempts: usize,
    pub completed: Vec<String>,
    #[serde(default)]
    pub failed: Option<String>,
    /// 失败类别；只有 `transient` 会进入自动重试。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_kind: Option<FailureKind>,
    #[serde(default)]
    pub deferred: Vec<String>,
    #[serde(default)]
    pub cancelled: Vec<String>,
    #[serde(default)]
    pub references: BTreeMap<String, String>,
    /// 本次执行（含重试）累计的真实 token 用量。
    #[serde(default)]
    pub usage: TokenUsage,
    /// 每个任务累计消耗的 token（按 runner 汇报的 `usage.total()`）；既用于看预算落在哪条支路，
    /// 也作为运行时预算池的结算依据：未用完的额度会退给尚未启动的任务。
    #[serde(default)]
    pub task_tokens: BTreeMap<String, u64>,
    /// 按模型单价折算的预估费用；模型不在价目表时为 None。
    #[serde(default)]
    pub cost: Option<CostEstimate>,
    /// 达到预算阈值时的结构化告警。
    #[serde(default)]
    pub budget_alert: Option<BudgetAlert>,
    /// 人读告警文本（预算告警、未知模型等）。
    #[serde(default)]
    pub warnings: Vec<String>,
    /// 按任务会话文件聚合的反事实信用；没有任何信用事件时为 None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit: Option<crate::credit_feed::CreditSummary>,
}

/// 运行时 token 预算池。
///
/// 计划期的 `apply_budget` 仍给每个任务一个基线额度；执行时每个任务在启动前
/// 从池里领取“基线 + 未启动任务可均分的结余”，完成后把没用完的额度退回池。
/// 这样先完成的任务不会把预算锁死，后启动的任务能吃到上游省下的额度；领取和
/// 结算都只持有短锁，不跨模型调用。
#[derive(Debug, Default)]
struct BudgetLedger {
    base: BTreeMap<String, u64>,
    pending: BTreeSet<String>,
    bonus: u64,
}

impl BudgetLedger {
    fn new(report: &SessionFleetReport) -> Self {
        Self::from_budgets(
            report
                .tasks
                .iter()
                .map(|task| (task.id.clone(), task.max_tokens)),
        )
    }

    fn from_budgets(budgets: impl IntoIterator<Item = (String, u64)>) -> Self {
        let mut ledger = Self::default();
        for (task, budget) in budgets {
            if budget > 0 {
                ledger.base.insert(task.clone(), budget);
                ledger.pending.insert(task);
            }
        }
        ledger
    }

    /// 任务启动时领取自己的基线额度，再均分当前结余中属于未启动任务的一份。
    fn claim(&mut self, task: &str) -> u64 {
        let base = self.base.get(task).copied().unwrap_or(0);
        if !self.pending.remove(task) {
            return base;
        }
        let pending = (self.pending.len() as u64).max(1);
        let share = self.bonus / pending;
        self.bonus -= share;
        base.saturating_add(share)
    }

    /// 任务完成后，把 `claimed` 中没用完的部分退回池。
    fn settle(&mut self, claimed: u64, used: u64) {
        if used < claimed {
            self.bonus = self.bonus.saturating_add(claimed - used);
        }
    }
}

/// 把调度报告映射成 `trit_orch::Plan`，依赖一律 `True`（必需）。
pub fn build_plan(report: &SessionFleetReport) -> Result<Plan, AgentError> {
    let tasks = report
        .tasks
        .iter()
        .map(|task| TaskSpec {
            task: Task {
                id: task.id.clone(),
                duration: 1,
                priority: 0,
                deps: task
                    .deps
                    .iter()
                    .map(|dep| Dependency {
                        task: dep.clone(),
                        required: Ternary::True,
                    })
                    .collect(),
            },
            workspace: task
                .workspace
                .clone()
                .unwrap_or_else(|| DEFAULT_WORKSPACE.to_string()),
            guidance: TaskGuidance {
                objective: task.task.clone(),
                ..TaskGuidance::default()
            },
            max_tokens: task.max_tokens,
            ..TaskSpec::default()
        })
        .collect();
    Plan::new(1, tasks).map_err(|error| AgentError::SessionState(format!("fleet plan: {error}")))
}

/// 执行调度计划；每个任务一个独立 session，provider 配置由调用方从环境构造。
///
/// 兼容入口：所有子任务共用同一份 provider/model 配置。需要按任务路由时用
/// [`execute_fleet_with_routes`]。
pub fn execute_fleet(
    report: &SessionFleetReport,
    workspace: &Path,
    session_dir: &Path,
    config: OpenAiConfig,
    options: FleetRunOptions,
) -> Result<FleetRunOutcome, AgentError> {
    execute_fleet_with_routes(
        report,
        workspace,
        session_dir,
        config,
        options,
        FleetModelRoutes::default(),
    )
}

/// 执行调度计划，并按 `routes` 给每个子任务选择 provider/model。
///
/// 路由表只覆盖模型选择；fleet 的依赖、并发、预算和失败语义不变。
pub fn execute_fleet_with_routes(
    report: &SessionFleetReport,
    workspace: &Path,
    session_dir: &Path,
    config: OpenAiConfig,
    options: FleetRunOptions,
    routes: FleetModelRoutes,
) -> Result<FleetRunOutcome, AgentError> {
    let task_ids: Vec<String> = report.tasks.iter().map(|task| task.id.clone()).collect();
    routes.validate(&task_ids)?;
    let cancel = CancelToken::new();
    // Ctrl-C 只做协作式取消；安装失败（例如已安装）不阻止执行。
    let _ = crate::cancel_guard::install(cancel.clone());

    let mut outcome = execute_once(
        report,
        workspace,
        session_dir,
        config.clone(),
        &options,
        &routes,
        cancel.clone(),
    )?;
    let mut attempts = 1usize;
    // 只有宿主判定为瞬时（Transient）的失败才值得重跑；语义矛盾、策略拒绝、
    // 未证实完成重跑同一任务只会重复同一个错误。
    while retry_allowed(&outcome) && attempts <= options.retries {
        let mut ids = std::collections::BTreeSet::new();
        ids.extend(outcome.deferred.iter().cloned());
        if let Some(failed) = &outcome.failed {
            ids.insert(failed.clone());
        }
        if ids.is_empty() {
            break;
        }
        let subset = retry_subset(report, &ids);
        if subset.tasks.is_empty() {
            break;
        }
        let next = execute_once(
            &subset,
            workspace,
            session_dir,
            config.clone(),
            &options,
            &routes,
            cancel.clone(),
        )?;
        attempts += 1;
        outcome = merge_outcomes(outcome, next, attempts);
    }
    outcome.attempts = attempts;
    if outcome.usage.total().unwrap_or(0) > 0 {
        match PriceTable::from_env() {
            Ok(table) => {
                if let Some(estimate) = table.estimate(&config.model, &outcome.usage) {
                    if let Some(alert) = cost::budget_alert_with_exactness(
                        estimate.usd,
                        options.budget_usd,
                        cost::DEFAULT_ALERT_THRESHOLD,
                        estimate.exact,
                    ) {
                        outcome.warnings.push(alert.warning());
                        outcome.budget_alert = Some(alert);
                    }
                    outcome.cost = Some(estimate);
                } else {
                    outcome.warnings.push(format!(
                        "cost model: no price for model {}; cost unknown",
                        config.model
                    ));
                }
            }
            Err(error) => return Err(AgentError::SessionState(format!("cost model: {error}"))),
        }
    }
    Ok(outcome)
}

/// 是否允许把整轮失败重跑一次：失败存在且类别确实是宿主判定的瞬时故障。
fn retry_allowed(outcome: &FleetRunOutcome) -> bool {
    outcome.failed.is_some() && outcome.failed_kind.is_some_and(FailureKind::retryable)
}

/// 续跑：跳过上次已经完成（session 文件最后一条 `TurnFinished.complete=true`）的任务。
///
/// 只读检查文件，不创建或追加任何 session；读不到/解析失败一律视为未完成。
pub fn skip_completed_tasks(report: &SessionFleetReport, session_dir: &Path) -> SessionFleetReport {
    // 两个任务解析到同一个 session 文件时，谁都不能按「已完成」跳过：跳过就等于
    // 静默漏跑。撞名的任务全部留给执行层，由 resolve_session_paths fail closed。
    let mut owners: BTreeMap<PathBuf, usize> = BTreeMap::new();
    for task in &report.tasks {
        if let Ok(path) = task_session_path(session_dir, task) {
            *owners.entry(path).or_default() += 1;
        }
    }
    let tasks: Vec<crate::session_fleet::FleetTask> = report
        .tasks
        .iter()
        .filter(|task| {
            let shared = task_session_path(session_dir, task)
                .ok()
                .and_then(|path| owners.get(&path).copied())
                .is_some_and(|count| count > 1);
            !shared && !task_completed(session_dir, task)
        })
        .cloned()
        .collect();
    let (layers, cyclic) = crate::session_fleet::topological_layers(&tasks);
    SessionFleetReport {
        schema: report.schema,
        workers: report.workers,
        tasks,
        layers,
        skipped: report.skipped.clone(),
        cyclic,
    }
}

fn task_completed(dir: &Path, task: &crate::session_fleet::FleetTask) -> bool {
    // 路径解析失败按未完成处理：任务留给执行层，由它 fail closed。
    let Ok(path) = task_session_path(dir, task) else {
        return false;
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return false;
    };
    text.lines()
        .rev()
        .find_map(|line| serde_json::from_str::<SessionRecord>(line).ok())
        .and_then(|record| match record.event {
            SessionEvent::TurnFinished { complete, .. } => Some(complete),
            _ => None,
        })
        .unwrap_or(false)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SessionAction {
    Missing,
    /// 可续跑；附带日志里那条未收尾 turn 的任务名。
    Resume(String),
    Corrupt,
    TaskMismatch,
    NoOpenTurn,
}

/// 只读判定 session 状态；不归档、不改文件。
///
/// 损坏日志、任务不匹配或已收尾都返回明确的非 `Resume` 状态，调用方必须
/// fail closed；静默归档后重跑会重复已发生的副作用。
///
/// `expected` 是这条日志允许承载的任务名：fleet 自己写的执行日志用任务 id，
/// 被扫描的源会话用它自己的 turn 任务文本。
fn classify_session(path: &Path, expected: &[&str]) -> SessionAction {
    if !path.is_file() {
        return SessionAction::Missing;
    }
    let records = match SessionLog::open(path).and_then(|log| log.load()) {
        Ok(records) => records,
        Err(_) => return SessionAction::Corrupt,
    };
    match crate::session::resume_turn(&records) {
        Ok(Some(resume)) if expected.contains(&resume.task.as_str()) => {
            SessionAction::Resume(resume.task)
        }
        Ok(Some(_)) => SessionAction::TaskMismatch,
        Ok(None) => SessionAction::NoOpenTurn,
        Err(_) => SessionAction::Corrupt,
    }
}

/// 任务对应的 session 文件：优先用扫描到的真实路径，缺失时回退到按 id 推导。
///
/// 报告里的 `path` 是不可信输入（可能来自磁盘上的 JSON）：拒绝 `..`，并要求
/// canonicalize 之后的父目录仍在 `dir` 之内，symlink 逃逸同样会被拒。
fn task_session_path(
    dir: &Path,
    task: &crate::session_fleet::FleetTask,
) -> Result<PathBuf, String> {
    let raw = task.path.trim();
    if raw.is_empty() {
        return Ok(safe_task_path(dir, &task.id));
    }
    let candidate = Path::new(raw);
    if candidate
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(format!("任务 {} 的 path 含 ..：{raw}", task.id));
    }
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        dir.join(candidate)
    };
    let file_name = joined
        .file_name()
        .ok_or_else(|| format!("任务 {} 的 path 没有文件名：{raw}", task.id))?
        .to_os_string();
    let parent = joined
        .parent()
        .ok_or_else(|| format!("任务 {} 的 path 没有父目录：{raw}", task.id))?;
    let root = std::fs::canonicalize(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    let parent = std::fs::canonicalize(parent)
        .map_err(|error| format!("任务 {} 的 path {}：{error}", task.id, parent.display()))?;
    if !parent.starts_with(&root) {
        return Err(format!(
            "任务 {} 的 path {} 不在 session 目录 {} 之内",
            task.id,
            parent.display(),
            root.display()
        ));
    }
    Ok(parent.join(file_name))
}

/// 解析每个任务的 session 文件；两个任务撞到同一个文件时 fail closed。
///
/// 按 id 清洗后仍可能撞名（`a/b` 与 `a_b`），共用一个日志会让已完成的任务被
/// 误判成未完成、或让两个任务互相认领对方的收尾记录。
fn resolve_session_paths(
    report: &SessionFleetReport,
    dir: &Path,
) -> Result<BTreeMap<String, PathBuf>, AgentError> {
    let mut paths = BTreeMap::new();
    let mut owners: BTreeMap<PathBuf, String> = BTreeMap::new();
    for task in &report.tasks {
        let path = task_session_path(dir, task).map_err(AgentError::SessionState)?;
        if let Some(other) = owners.insert(path.clone(), task.id.clone()) {
            return Err(AgentError::SessionState(format!(
                "任务 {other} 与 {} 指向同一个 session 文件 {}",
                task.id,
                path.display()
            )));
        }
        paths.insert(task.id.clone(), path);
    }
    Ok(paths)
}

/// 任务 id 只允许 `[A-Za-z0-9._-]`，避免 meta 里的 `../` 把 session 写出目录。
fn safe_task_path(dir: &Path, id: &str) -> PathBuf {
    let safe: String = id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let name = if safe.is_empty() {
        "task"
    } else {
        safe.as_str()
    };
    dir.join(format!("{name}.jsonl"))
}

fn reject_symlink(path: &Path) -> Result<(), String> {
    if let Ok(metadata) = std::fs::symlink_metadata(path)
        && crate::tools::is_reparse_point(&metadata)
    {
        return Err(format!("refusing symlink target {}", path.display()));
    }
    Ok(())
}

fn canonical_workspace_root(path: &Path) -> Result<PathBuf, String> {
    let canonical =
        std::fs::canonicalize(path).map_err(|error| format!("{}: {error}", path.display()))?;
    if !canonical.is_dir() {
        return Err(format!("{}: not a directory", canonical.display()));
    }
    Ok(canonical)
}

/// 把会话 meta 里的 workspace 根限制在显式白名单内。
///
/// `fallback` 是调用方给的默认根，始终允许；`configured` 为空时只允许
/// `fallback`。所有路径先 canonicalize，因此 symlink 指向白名单外也会被拒。
fn resolve_task_workspaces(
    report: &SessionFleetReport,
    fallback: &Path,
    configured: &[PathBuf],
) -> Result<(PathBuf, BTreeMap<String, PathBuf>), AgentError> {
    let fallback = canonical_workspace_root(fallback).map_err(AgentError::SessionState)?;
    let mut roots = vec![fallback.clone()];
    for root in configured {
        let canonical = canonical_workspace_root(root).map_err(AgentError::SessionState)?;
        if !roots.contains(&canonical) {
            roots.push(canonical);
        }
    }
    let mut workspaces = BTreeMap::new();
    for task in &report.tasks {
        let path = match task.workspace.as_deref().map(str::trim) {
            Some(raw) if !raw.is_empty() => {
                canonical_workspace_root(Path::new(raw)).map_err(|error| {
                    AgentError::SessionState(format!("task {} workspace: {error}", task.id))
                })?
            }
            _ => fallback.clone(),
        };
        if !roots
            .iter()
            .any(|root| path == *root || path.starts_with(root))
        {
            let allowed = roots
                .iter()
                .map(|root| root.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(AgentError::SessionState(format!(
                "task {} workspace {} is outside allowed roots [{allowed}]",
                task.id,
                path.display()
            )));
        }
        workspaces.insert(task.id.clone(), path);
    }
    Ok((fallback, workspaces))
}

fn execute_once(
    report: &SessionFleetReport,
    workspace: &Path,
    session_dir: &Path,
    config: OpenAiConfig,
    options: &FleetRunOptions,
    routes: &FleetModelRoutes,
    cancel: CancelToken,
) -> Result<FleetRunOutcome, AgentError> {
    reject_symlink(session_dir).map_err(AgentError::SessionState)?;
    let session_paths = Arc::new(resolve_session_paths(report, session_dir)?);
    let plan = build_plan(report)?;
    let task_ids: Vec<String> = report.tasks.iter().map(|task| task.id.clone()).collect();
    // 先为每个任务解析出最终 provider 配置：provider 缺凭据会在启动任何任务前失败，
    // 不会跑一半才发现某条弱模型路由没有 API key。
    let resolved_models = routes.resolve_for_tasks(&config, &task_ids)?;
    let (fallback_workspace, workspaces) =
        resolve_task_workspaces(report, workspace, &options.allowed_workspaces)?;
    let parents: BTreeMap<String, String> = report
        .tasks
        .iter()
        .filter_map(|task| {
            task.parent
                .as_ref()
                .map(|parent| (task.id.clone(), parent.clone()))
        })
        .collect();
    let session_paths_for_runner = Arc::clone(&session_paths);
    let max_steps = options.max_steps;
    let skills = options.skills.clone();
    let skill_names = options.skill_names.clone();
    let usage_acc = Arc::new(Mutex::new(TokenUsage::default()));
    let usage_for_runner = Arc::clone(&usage_acc);
    let budget_acc = Arc::new(Mutex::new(BudgetLedger::new(report)));
    let budget_for_runner = Arc::clone(&budget_acc);
    let runner = move |task: &TaskSpec,
                       cancel: &CancelToken,
                       input: &FleetInput|
          -> Result<FleetOutput, FleetJobError> {
        if cancel.is_cancelled() {
            return Err(FleetJobError::unknown("cancelled before start"));
        }
        let config = resolved_models.get(&task.task.id).cloned().ok_or_else(|| {
            FleetJobError::unknown(format!("model route missing for task {}", task.task.id))
        })?;
        let model = ProviderModel::with_tools(OpenAiProvider::new(config), default_tools());
        let workspace = workspaces
            .get(&task.task.id)
            .cloned()
            .unwrap_or_else(|| fallback_workspace.clone());
        let session = session_paths_for_runner
            .get(&task.task.id)
            .cloned()
            .ok_or_else(|| {
                FleetJobError::policy(format!("任务 {} 没有解析出 session 路径", task.task.id))
            })?;
        reject_symlink(&session).map_err(FleetJobError::policy)?;
        let mut turn = turn_spec_from_task_with_input(task, input);
        // 只有文件不存在才允许新起；中断 turn 可恢复；损坏、任务不匹配或已收尾
        // 一律 fail closed，不能静默归档后重放副作用。
        let resume = match classify_session(
            &session,
            &[task.task.id.as_str(), task.guidance.objective.as_str()],
        ) {
            SessionAction::Missing => false,
            SessionAction::Resume(name) => {
                // 命中的可能是被扫描会话自己的 turn：把 turn 的任务名对齐过去，
                // 否则 run_headless 的 `resume.task == turn.task` 校验会静默另起一轮。
                turn.task = name;
                true
            }
            SessionAction::Corrupt => {
                return Err(FleetJobError::policy(
                    "session log is corrupt; refusing to archive or rerun",
                ));
            }
            SessionAction::TaskMismatch => {
                return Err(FleetJobError::policy(
                    "session log belongs to another task; refusing to archive or rerun",
                ));
            }
            SessionAction::NoOpenTurn => {
                return Err(FleetJobError::policy(
                    "session has no open turn; refusing to archive or rerun",
                ));
            }
        };
        if let Some(parent) = parents.get(&task.task.id) {
            let mut meta_path = session.as_os_str().to_os_string();
            meta_path.push(".meta");
            reject_symlink(Path::new(&meta_path)).map_err(FleetJobError::policy)?;
            let meta = serde_json::json!({"id": task.task.id, "parent": parent});
            if let Ok(bytes) = serde_json::to_vec(&meta) {
                let _ = std::fs::write(meta_path, bytes);
            }
        }
        let headless = HeadlessConfig {
            workspace: WorkspaceConfig::new(&workspace),
            max_steps,
            session: Some(session),
            context: ContextPolicy::default(),
            write_guard: None,
            resume,
            // 运行中的任务也要响应 Ctrl-C：主循环在步骤与工具边界检查。
            cancel: Some(cancel.clone()),
            evidence_root: Some(workspace.clone()),
        };
        let claimed = budget_for_runner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .claim(&task.task.id);
        turn.max_tokens = claimed;
        let policy = if let Some(scan) = skills.as_ref() {
            let plan =
                plan_skills(scan, &skill_names, &task.guidance.objective).map_err(|error| {
                    FleetJobError::policy(format!("skills for {}: {error}", task.task.id))
                })?;
            turn.objective.push_str(&plan.prompt_suffix());
            ToolPolicy {
                allowed_tools: plan.tools,
                skills_unrestricted: plan.unrestricted,
                read_only: plan.read_only,
                ..ToolPolicy::default()
            }
        } else {
            ToolPolicy::default()
        };
        let outcome = if policy.is_unrestricted() {
            run_headless(turn, model, headless)
        } else {
            run_headless_with_policy(turn, model, headless, policy)
        }
        .map_err(fleet_error_from_agent)?;
        let complete = outcome.judgment.is_complete();
        let verdict = outcome.judgment.verdict;
        let ternary = outcome.judgment.ternary;
        let tokens = outcome
            .usage
            .total()
            .map_err(|error| FleetJobError::semantic(format!("token usage: {error}")))?;
        {
            let mut usage = usage_for_runner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            usage.fresh += outcome.usage.fresh;
            usage.cached += outcome.usage.cached;
            usage.output += outcome.usage.output;
            usage.estimated |= outcome.usage.estimated;
        }
        budget_for_runner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .settle(claimed, tokens);
        if !complete {
            // 子任务可以返回文本、也可以让进程零退出；但没有宿主证实的完成声明，
            // orchestrator 就不能把这轮记成 Completed 交给下游。
            return Err(FleetJobError::unverified(format!(
                "subtask ended without host-proved completion: {verdict:?} / {ternary:?}"
            )));
        }
        Ok(FleetOutput {
            content: crate::fleet_runner::output_content(task, &outcome),
            tokens,
            proved: true,
        })
    };
    let report = execute_with_handoff(
        &plan,
        FleetConfig::new(options.workers.clamp(1, 64)),
        cancel,
        runner,
    )
    .map_err(|error| AgentError::SessionState(format!("fleet: {error}")))?;
    let usage = *usage_acc
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let references = report
        .references()
        .into_iter()
        .map(|(task, reference)| (task.to_owned(), reference))
        .collect();
    let failed_kind = report.failed.as_ref().map(|failure| failure.kind);
    let task_tokens = report
        .results
        .iter()
        .filter(|(_, result)| result.tokens > 0)
        .map(|(task, result)| (task.clone(), result.tokens))
        .collect();
    let task_ids: Vec<&str> = report.results.keys().map(String::as_str).collect();
    let credit = credit_summary_from_sessions(&session_paths, &task_ids);
    Ok(FleetRunOutcome {
        schema: SESSION_FLEET_RUN_SCHEMA,
        attempts: 1,
        completed: report.completed,
        failed: report.failed.map(|failure| failure.task),
        failed_kind,
        deferred: report.deferred,
        cancelled: report.cancelled,
        references,
        usage,
        task_tokens,
        cost: None,
        budget_alert: None,
        warnings: Vec::new(),
        credit,
    })
}

/// 从各任务 session 文件里的信用事件聚合；没有事件时为 `None`。
///
/// 只读已落盘摘要，不依赖活体学习器，因此重试与恢复都能复用同一口径。
fn credit_summary_from_sessions(
    paths: &BTreeMap<String, PathBuf>,
    tasks: &[&str],
) -> Option<crate::credit_feed::CreditSummary> {
    let mut records = Vec::new();
    for task in tasks {
        let Some(path) = paths.get(*task) else {
            continue;
        };
        let Ok(log) = SessionLog::open(path) else {
            continue;
        };
        let Ok(session_records) = log.load() else {
            continue;
        };
        records.extend(crate::session::credit_records_from_records(
            &session_records,
        ));
    }
    if records.is_empty() {
        None
    } else {
        Some(crate::credit_feed::CreditSummary::from_records(&records))
    }
}

/// 只保留 `ids` 中的任务；指向集合外的依赖被移除，再重新分层。
fn retry_subset(
    report: &SessionFleetReport,
    ids: &std::collections::BTreeSet<String>,
) -> SessionFleetReport {
    let tasks: Vec<crate::session_fleet::FleetTask> = report
        .tasks
        .iter()
        .filter(|task| ids.contains(&task.id))
        .map(|task| {
            let mut task = task.clone();
            task.deps.retain(|dep| ids.contains(dep));
            task
        })
        .collect();
    let (layers, cyclic) = crate::session_fleet::topological_layers(&tasks);
    SessionFleetReport {
        schema: report.schema,
        workers: report.workers,
        tasks,
        layers,
        skipped: Vec::new(),
        cyclic,
    }
}

/// 合并重试结果：completed 累加，failed/deferred/cancelled 以最后一轮为准。
fn merge_outcomes(
    mut target: FleetRunOutcome,
    next: FleetRunOutcome,
    attempts: usize,
) -> FleetRunOutcome {
    target.attempts = attempts;
    target.completed.extend(next.completed);
    target.completed.sort();
    target.completed.dedup();
    target.failed = next.failed;
    target.failed_kind = next.failed_kind;
    target.deferred = next.deferred;
    target.cancelled = next.cancelled;
    target.references.extend(next.references);
    target.usage.fresh += next.usage.fresh;
    target.usage.cached += next.usage.cached;
    target.usage.output += next.usage.output;
    target.usage.estimated |= next.usage.estimated;
    for (task, tokens) in next.task_tokens {
        *target.task_tokens.entry(task).or_default() += tokens;
    }
    target.warnings.extend(next.warnings);
    // 后一轮是从同一批 session 文件重新聚合的，直接以它为准，避免重复累加。
    target.credit = next.credit;
    target
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_fleet::{FleetTask, SESSION_FLEET_SCHEMA};

    fn report_with_workspace(id: &str, workspace: Option<&Path>) -> SessionFleetReport {
        SessionFleetReport {
            schema: SESSION_FLEET_SCHEMA,
            workers: 1,
            tasks: vec![FleetTask {
                path: String::new(),
                id: id.into(),
                task: "run".into(),
                deps: Vec::new(),
                workspace: workspace.map(|path| path.display().to_string()),
                parent: None,
                max_tokens: 0,
            }],
            layers: vec![vec![id.into()]],
            skipped: Vec::new(),
            cyclic: Vec::new(),
        }
    }

    #[test]
    fn task_workspace_must_stay_under_an_explicit_root() {
        let base = std::env::temp_dir().join(format!(
            "trit-workspace-allowlist-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let fallback = base.join("fallback");
        let allowed = base.join("allowed");
        let inside = allowed.join("repo");
        let outside = base.join("outside");
        for path in [&fallback, &allowed, &inside, &outside] {
            std::fs::create_dir_all(path).unwrap();
        }

        let report = report_with_workspace("t", Some(&outside));
        let error = resolve_task_workspaces(&report, &fallback, std::slice::from_ref(&allowed))
            .unwrap_err();
        assert!(
            matches!(error, AgentError::SessionState(ref message) if message.contains("outside allowed roots")),
            "{error:?}"
        );

        let report = report_with_workspace("t", Some(&inside));
        let (canonical_fallback, workspaces) =
            resolve_task_workspaces(&report, &fallback, std::slice::from_ref(&allowed)).unwrap();
        assert_eq!(
            canonical_fallback,
            std::fs::canonicalize(&fallback).unwrap()
        );
        assert_eq!(
            workspaces["t"],
            std::fs::canonicalize(&inside).unwrap(),
            "显式白名单内的子目录允许执行"
        );

        let report = report_with_workspace("t", None);
        let (_, workspaces) =
            resolve_task_workspaces(&report, &fallback, std::slice::from_ref(&allowed)).unwrap();
        assert_eq!(workspaces["t"], canonical_fallback);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_to_an_outside_workspace_is_rejected() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!(
            "trit-workspace-symlink-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let fallback = base.join("fallback");
        let allowed = base.join("allowed");
        let outside = base.join("outside");
        for path in [&fallback, &allowed, &outside] {
            std::fs::create_dir_all(path).unwrap();
        }
        let link = allowed.join("escape");
        symlink(&outside, &link).unwrap();

        let report = report_with_workspace("t", Some(&link));
        let error = resolve_task_workspaces(&report, &fallback, std::slice::from_ref(&allowed))
            .unwrap_err();
        assert!(
            matches!(error, AgentError::SessionState(ref message) if message.contains("outside allowed roots")),
            "{error:?}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn plan_carries_dependencies() {
        let report = SessionFleetReport {
            schema: SESSION_FLEET_SCHEMA,
            workers: 2,
            tasks: vec![
                FleetTask {
                    path: String::new(),
                    id: "parent".into(),
                    task: "do parent".into(),
                    deps: Vec::new(),
                    workspace: None,
                    parent: None,
                    max_tokens: 0,
                },
                FleetTask {
                    path: String::new(),
                    id: "child".into(),
                    task: "do child".into(),
                    deps: vec!["parent".into()],
                    workspace: None,
                    parent: Some("parent".into()),
                    max_tokens: 0,
                },
            ],
            layers: vec![vec!["parent".into()], vec!["child".into()]],
            skipped: Vec::new(),
            cyclic: Vec::new(),
        };
        let plan = build_plan(&report).unwrap();
        assert_eq!(plan.tasks().len(), 2);
        let child = plan.task("child").unwrap();
        assert_eq!(child.task.deps.len(), 1);
        assert_eq!(child.task.deps[0].task, "parent");
        assert_eq!(child.task.deps[0].required, Ternary::True);
        assert_eq!(child.guidance.objective, "do child");
    }

    #[test]
    fn unused_budget_is_redistributed_to_pending_tasks() {
        let mut ledger = BudgetLedger::from_budgets(vec![
            ("a".into(), 40),
            ("b".into(), 60),
            ("c".into(), 20),
            ("d".into(), 20),
        ]);

        assert_eq!(ledger.claim("a"), 40);
        // a 只用了 10，退回 30；剩下的 b/c/d 三个未启动任务先到先分。
        ledger.settle(40, 10);
        assert_eq!(ledger.claim("b"), 75);
        assert_eq!(ledger.claim("c"), 35);
        assert_eq!(ledger.claim("d"), 20);
        assert!(ledger.pending.is_empty());
        assert_eq!(ledger.bonus, 0);
    }

    #[test]
    fn task_without_budget_does_not_join_the_pool() {
        let mut ledger = BudgetLedger::from_budgets(vec![("a".into(), 0), ("b".into(), 10)]);
        assert_eq!(ledger.claim("a"), 0);
        assert_eq!(ledger.claim("b"), 10);
        assert_eq!(ledger.bonus, 0);
    }

    #[test]
    fn plan_carries_task_workspaces() {
        let report = SessionFleetReport {
            schema: SESSION_FLEET_SCHEMA,
            workers: 2,
            tasks: vec![
                FleetTask {
                    path: String::new(),
                    id: "a".into(),
                    task: "a".into(),
                    deps: Vec::new(),
                    workspace: None,
                    parent: None,
                    max_tokens: 0,
                },
                FleetTask {
                    path: String::new(),
                    id: "b".into(),
                    task: "b".into(),
                    deps: Vec::new(),
                    workspace: Some("/repo-b".into()),
                    parent: None,
                    max_tokens: 0,
                },
            ],
            layers: vec![vec!["a".into(), "b".into()]],
            skipped: Vec::new(),
            cyclic: Vec::new(),
        };
        let plan = build_plan(&report).unwrap();
        assert_eq!(plan.task("a").unwrap().workspace, DEFAULT_WORKSPACE);
        assert_eq!(plan.task("b").unwrap().workspace, "/repo-b");
    }

    #[test]
    fn cyclic_plan_is_rejected_by_trit_orch() {
        let report = SessionFleetReport {
            schema: SESSION_FLEET_SCHEMA,
            workers: 1,
            tasks: vec![
                FleetTask {
                    path: String::new(),
                    id: "a".into(),
                    task: "a".into(),
                    deps: vec!["b".into()],
                    workspace: None,
                    parent: Some("b".into()),
                    max_tokens: 0,
                },
                FleetTask {
                    path: String::new(),
                    id: "b".into(),
                    task: "b".into(),
                    deps: vec!["a".into()],
                    workspace: None,
                    parent: Some("a".into()),
                    max_tokens: 0,
                },
            ],
            layers: Vec::new(),
            skipped: Vec::new(),
            cyclic: vec!["a".into(), "b".into()],
        };
        assert!(build_plan(&report).is_err());
    }

    #[test]
    fn retry_subset_filters_external_deps_and_rebuilds_layers() {
        let report = SessionFleetReport {
            schema: SESSION_FLEET_SCHEMA,
            workers: 2,
            tasks: vec![
                FleetTask {
                    path: String::new(),
                    id: "a".into(),
                    task: "a".into(),
                    deps: Vec::new(),
                    workspace: None,
                    parent: None,
                    max_tokens: 0,
                },
                FleetTask {
                    path: String::new(),
                    id: "b".into(),
                    task: "b".into(),
                    deps: vec!["a".into()],
                    workspace: None,
                    parent: Some("a".into()),
                    max_tokens: 0,
                },
                FleetTask {
                    path: String::new(),
                    id: "c".into(),
                    task: "c".into(),
                    deps: vec!["b".into()],
                    workspace: None,
                    parent: Some("b".into()),
                    max_tokens: 0,
                },
            ],
            layers: vec![vec!["a".into()], vec!["b".into()], vec!["c".into()]],
            skipped: Vec::new(),
            cyclic: Vec::new(),
        };
        let ids: std::collections::BTreeSet<String> =
            ["b", "c"].into_iter().map(str::to_owned).collect();
        let subset = retry_subset(&report, &ids);
        assert_eq!(subset.tasks.len(), 2);
        let b = subset.tasks.iter().find(|task| task.id == "b").unwrap();
        assert!(b.deps.is_empty(), "external dep must be dropped");
        assert_eq!(
            subset.layers,
            vec![vec!["b".to_owned()], vec!["c".to_owned()]]
        );
    }

    #[test]
    fn task_id_cannot_escape_session_dir() {
        let path = safe_task_path(Path::new("root"), "../../evil");
        assert_eq!(path.parent(), Some(Path::new("root")));
        let name = path.file_name().unwrap().to_string_lossy();
        assert!(!name.contains('/'), "{name}");
        assert!(!name.contains('\\'), "{name}");
        assert!(name.ends_with("evil.jsonl"), "{name}");
    }

    #[test]
    fn merge_accumulates_usage_across_retries() {
        let outcome = |fresh, cached, output| FleetRunOutcome {
            schema: SESSION_FLEET_RUN_SCHEMA,
            attempts: 1,
            completed: Vec::new(),
            failed: None,
            failed_kind: None,
            deferred: Vec::new(),
            cancelled: Vec::new(),
            references: BTreeMap::new(),
            usage: TokenUsage {
                fresh,
                cached,
                output,
                estimated: false,
            },
            task_tokens: BTreeMap::new(),
            cost: None,
            budget_alert: None,
            warnings: Vec::new(),
            credit: None,
        };
        let mut first = outcome(10, 3, 7);
        first.task_tokens.insert("a".into(), 5);
        let mut second = outcome(5, 1, 2);
        second.task_tokens.insert("a".into(), 2);
        second.task_tokens.insert("b".into(), 3);
        let merged = merge_outcomes(first, second, 2);
        assert_eq!(merged.usage.fresh, 15);
        assert_eq!(merged.usage.cached, 4);
        assert_eq!(merged.usage.output, 9);
        assert_eq!(merged.attempts, 2);
        assert_eq!(merged.task_tokens["a"], 7);
        assert_eq!(merged.task_tokens["b"], 3);
    }

    #[test]
    fn credit_summary_aggregates_task_sessions() {
        let dir = std::env::temp_dir().join(format!(
            "trit-fleet-credit-{}-{}",
            std::process::id(),
            line!()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = safe_task_path(&dir, "a");
        let mut log = SessionLog::open(&path).unwrap();
        log.append(SessionEvent::CreditObserved {
            task: "a".into(),
            verdict: Ternary::True,
            net_bp: Some(4_000),
            band_bp: 500,
        })
        .unwrap();
        log.append(SessionEvent::CreditObserved {
            task: "a".into(),
            verdict: Ternary::Unknown,
            net_bp: None,
            band_bp: 500,
        })
        .unwrap();

        let summary = credit_summary_from_sessions(
            &BTreeMap::from([("a".to_string(), path.clone())]),
            &["a", "missing"],
        )
        .unwrap();
        assert_eq!(summary.turns, 2);
        assert_eq!(summary.true_turns, 1);
        assert_eq!(summary.unknown_turns, 1);
        assert_eq!(summary.mean_net_bp, Some(4_000));
        assert!(summary.policies.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_transient_failures_are_retried() {
        let outcome = |kind: Option<FailureKind>| FleetRunOutcome {
            schema: SESSION_FLEET_RUN_SCHEMA,
            attempts: 1,
            completed: Vec::new(),
            failed: kind.map(|_| "a".to_string()),
            failed_kind: kind,
            deferred: Vec::new(),
            cancelled: Vec::new(),
            references: BTreeMap::new(),
            usage: TokenUsage::default(),
            task_tokens: BTreeMap::new(),
            cost: None,
            budget_alert: None,
            warnings: Vec::new(),
            credit: None,
        };
        assert!(retry_allowed(&outcome(Some(FailureKind::Transient))));
        assert!(!retry_allowed(&outcome(Some(FailureKind::Semantic))));
        assert!(!retry_allowed(&outcome(Some(FailureKind::Policy))));
        assert!(!retry_allowed(&outcome(Some(FailureKind::Unverified))));
        assert!(!retry_allowed(&outcome(Some(FailureKind::Unknown))));
        assert!(!retry_allowed(&outcome(None)));
    }

    #[test]
    fn skip_completed_tasks_drops_finished_sessions() {
        let dir = std::env::temp_dir().join(format!(
            "trit-resume-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut log = crate::session::SessionLog::open(dir.join("done.run.jsonl")).unwrap();
        log.append(SessionEvent::TurnStarted {
            task: "done".into(),
            objective: "o".into(),
            max_steps: 1,
        })
        .unwrap();
        log.append(SessionEvent::TurnFinished {
            steps: 1,
            complete: true,
            metrics: None,
        })
        .unwrap();
        let mut log = crate::session::SessionLog::open(dir.join("pending.run.jsonl")).unwrap();
        log.append(SessionEvent::TurnStarted {
            task: "pending".into(),
            objective: "o".into(),
            max_steps: 1,
        })
        .unwrap();
        let report = SessionFleetReport {
            schema: SESSION_FLEET_SCHEMA,
            workers: 1,
            tasks: vec![
                FleetTask {
                    path: String::new(),
                    id: "done.run".into(),
                    task: "done".into(),
                    deps: Vec::new(),
                    workspace: None,
                    parent: None,
                    max_tokens: 0,
                },
                FleetTask {
                    path: String::new(),
                    id: "pending.run".into(),
                    task: "pending".into(),
                    deps: Vec::new(),
                    workspace: None,
                    parent: None,
                    max_tokens: 0,
                },
            ],
            layers: vec![vec!["done.run".into(), "pending.run".into()]],
            skipped: Vec::new(),
            cyclic: Vec::new(),
        };
        let filtered = skip_completed_tasks(&report, &dir);
        assert_eq!(filtered.tasks.len(), 1);
        assert_eq!(filtered.tasks[0].id, "pending.run");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn classify_session_requires_matching_task_and_open_turn() {
        let dir = std::env::temp_dir().join(format!(
            "trit-resumable-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut log = SessionLog::open(dir.join("old.run.jsonl")).unwrap();
        log.append(SessionEvent::TurnStarted {
            task: "old.run".into(),
            objective: "o".into(),
            max_steps: 2,
        })
        .unwrap();
        log.append(SessionEvent::Proposal {
            step: 0,
            tool_calls: 1,
            completion: false,
            usage: trit_reasonix::HostUsage::default(),
            text: None,
            reasoning: None,
            context: None,
        })
        .unwrap();
        log.append(SessionEvent::ToolRequested {
            step: 0,
            request: crate::ToolRequest::write("w1", "write_file", "a.txt", "x"),
        })
        .unwrap();
        drop(log);

        assert_eq!(
            classify_session(&dir.join("old.run.jsonl"), &["old.run"]),
            SessionAction::Resume("old.run".into()),
            "同任务的中断 turn 应可恢复"
        );
        // 任务改名后日志文件里仍是旧 task，断点属于别人。
        std::fs::copy(dir.join("old.run.jsonl"), dir.join("renamed.jsonl")).unwrap();
        assert_eq!(
            classify_session(&dir.join("renamed.jsonl"), &["renamed"]),
            SessionAction::TaskMismatch,
            "任务改名后断点属于别人，必须 fail closed"
        );
        assert_eq!(
            classify_session(&dir.join("missing.run.jsonl"), &["missing.run"]),
            SessionAction::Missing,
            "没有日志时允许新起"
        );

        std::fs::write(dir.join("broken.run.jsonl"), "not-json\n").unwrap();
        assert_eq!(
            classify_session(&dir.join("broken.run.jsonl"), &["broken.run"]),
            SessionAction::Corrupt,
            "损坏日志必须 fail closed"
        );

        let mut log = SessionLog::open(dir.join("done.run.jsonl")).unwrap();
        log.append(SessionEvent::TurnStarted {
            task: "done.run".into(),
            objective: "o".into(),
            max_steps: 1,
        })
        .unwrap();
        log.append(SessionEvent::TurnFinished {
            steps: 1,
            complete: true,
            metrics: None,
        })
        .unwrap();
        drop(log);
        assert_eq!(
            classify_session(&dir.join("done.run.jsonl"), &["done.run"]),
            SessionAction::NoOpenTurn,
            "已收尾 turn 不可恢复"
        );

        let _ = std::fs::remove_dir_all(dir);
    }
}
