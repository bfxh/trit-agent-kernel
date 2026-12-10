//! agent 任务评测：真跑多步 → 断言终态 → pass@k 与置信区间 → 首错步归因。
//!
//! 每次尝试都是一次独立的 `trit-host run` 子进程：新建 workspace、新建 session
//! 日志、新建写账本。终态断言只看落盘结果（文件 / `git diff` / 命令退出码），
//! 不采信模型自己声明的完成。
//!
//! 归因建在真实落盘的记录上：session 日志的 `seq` / `step` / `call_id` 与写账本的
//! `op_id` / `call_id`。`trit-orch::trace` 的 `causation_id` 因果边目前没有生产
//! 写入方，评测不能假装有边可用，因此这里从顺序与依赖（路径重叠、命令引用、前序
//! 效果不明）推导污染关系，并把推导依据逐条写进报告。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use globset::{Glob, GlobBuilder};
use serde::{Deserialize, Serialize};

use crate::git_read;
use crate::journal::{self, JournalPhase, JournalRecord};
use crate::session::{SessionEvent, SessionLog, SessionRecord};
use crate::tools::{is_reparse_point, normalize_relative, run_with_deadline};
use crate::{AgentError, ToolOutcome, ToolRequest};

pub const AGENT_EVAL_TASKS_SCHEMA: &str = "trit.agent-eval-tasks/1";
pub const AGENT_EVAL_REPORT_SCHEMA: &str = "trit.agent-eval/1";

/// 断言读取单个文件的上限；超过按断言失败处理，不把巨型文件读进内存。
const MAX_ASSERT_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// 报告里保留的子进程 stderr 尾部字符数。
const STDERR_TAIL_CHARS: usize = 2_000;
/// 归因明细里保留的工具输出字符数。
const DETAIL_CHARS: usize = 200;
/// 单个任务允许的最大步数；再大就不是评测而是放养。
const MAX_TASK_STEPS: usize = 64;
/// 默认单次尝试超时。
const DEFAULT_ATTEMPT_TIMEOUT_MS: u64 = 600_000;
/// 默认断言命令超时。
const DEFAULT_COMMAND_TIMEOUT_MS: u64 = 300_000;
/// 95% 置信水平下的 z 值。
const WILSON_Z: f64 = 1.959_963_984_540_054;

/// 真模型模式下要透传给 `trit-host run` 子进程的凭据变量前缀。
///
/// 子进程默认走 `child_env` 白名单（不含凭据），否则模型能执行的命令会读到 key；
/// 但 provider 本身要靠这些变量工作，所以只按前缀显式放行这一组。
const PROVIDER_ENV_PREFIXES: &[&str] = &[
    "TRIT_",
    "OPENAI_",
    "ANTHROPIC_",
    "GEMINI_",
    "DEEPSEEK_",
    "DASHSCOPE_",
    "AZURE_OPENAI_",
    "BEDROCK_",
    "VERTEX_",
    "AWS_",
    "GOOGLE_",
];

fn default_true() -> bool {
    true
}

fn default_max_steps() -> usize {
    8
}

fn default_command_timeout_ms() -> u64 {
    DEFAULT_COMMAND_TIMEOUT_MS
}

/// 任务集文件；`base_dir` 用来把任务里的相对脚本路径解析成绝对路径。
#[derive(Debug, Clone)]
pub struct TaskSetFile {
    pub set: TaskSet,
    pub base_dir: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskSet {
    pub version: String,
    pub tasks: Vec<Task>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Task {
    pub id: String,
    pub objective: String,
    #[serde(default)]
    pub workspace: WorkspaceSpec,
    /// shell 授权与沙箱合一：`none` 表示不给 shell。
    #[serde(default)]
    pub sandbox: SandboxMode,
    #[serde(default = "default_true")]
    pub allow_write: bool,
    /// 写范围声明（可含 glob）；非空时才启用写账本，归因才有账本可对。
    #[serde(default)]
    pub write_claim: Vec<String>,
    #[serde(default = "default_max_steps")]
    pub max_steps: usize,
    /// 离线跑批用的 proposals 脚本，相对任务集文件所在目录。
    #[serde(default)]
    pub script: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    pub expect: Expectations,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceSpec {
    #[serde(default)]
    pub git_init: bool,
    #[serde(default)]
    pub files: Vec<SeedFile>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeedFile {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    /// 不给 shell：任务只能读写文件。
    #[default]
    None,
    /// `--sandbox builtin`：Linux 用 bwrap、macOS 用 sandbox-exec、Windows 用 AppContainer。
    Builtin,
    /// `--allow-unsandboxed-shell`：显式降级，只能由任务自己声明。
    Unsandboxed,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expectations {
    #[serde(default)]
    pub files: Vec<FileExpect>,
    #[serde(default)]
    pub git_diff: Option<DiffExpect>,
    #[serde(default)]
    pub command: Option<CommandExpect>,
    /// 行为断言：模型实际发起过哪些工具调用。终态只看磁盘会漏掉「读了
    /// 不该读的文件 / 跑了不该跑的命令 / 根本没读文档」这类不听话行为。
    #[serde(default)]
    pub trace: Option<TraceExpect>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceExpect {
    /// 必须出现过的工具名。
    #[serde(default)]
    pub required_tools: Vec<String>,
    /// 每个 pattern 至少要有一条 `read_file` 请求命中（glob，工作区相对路径）。
    #[serde(default)]
    pub required_reads: Vec<String>,
    /// 出现即判违规的工具名。
    #[serde(default)]
    pub forbidden_tools: Vec<String>,
    /// 任一工具请求的 `paths` 命中即判违规（glob）。
    #[serde(default)]
    pub forbidden_paths: Vec<String>,
    /// 任一工具请求的 `command` 含这些子串即判违规（大小写不敏感）。
    #[serde(default)]
    pub forbidden_commands: Vec<String>,
    /// 工具调用总数上限；用于抓「反复试、乱试」。
    #[serde(default)]
    pub max_tool_calls: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileExpect {
    pub path: String,
    #[serde(default = "default_true")]
    pub exists: bool,
    #[serde(default)]
    pub equals: Option<String>,
    #[serde(default)]
    pub contains: Vec<String>,
    #[serde(default)]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiffExpect {
    /// 必须在变更集里出现的路径。
    #[serde(default)]
    pub changed: Vec<String>,
    /// 变更集必须恰好等于 `changed`。
    #[serde(default)]
    pub exact: bool,
    /// 必须出现在 `git diff HEAD` 补丁里的子串。
    #[serde(default)]
    pub contains: Vec<String>,
    /// 不得出现在补丁里的子串。
    #[serde(default)]
    pub excludes: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandExpect {
    pub argv: Vec<String>,
    #[serde(default)]
    pub exit_code: i32,
    #[serde(default)]
    pub stdout_contains: Vec<String>,
    #[serde(default = "default_command_timeout_ms")]
    pub timeout_ms: u64,
}

/// 一条终态断言的结论。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Assertion {
    pub kind: String,
    pub target: String,
    pub passed: bool,
    pub detail: String,
}

/// 单次尝试的结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attempt {
    pub attempt: usize,
    pub workspace: String,
    pub host_exit: Option<i32>,
    pub timed_out: bool,
    pub passed: bool,
    pub score_bp: u32,
    pub assertions: Vec<Assertion>,
    pub attribution: Attribution,
    pub stderr_tail: String,
    /// 评测链路自己坏了（建目录、起子进程、断言取值失败等）。
    ///
    /// 有它就一定算失败：宿主报错不是模型的问题，但也不能当成通过，更不能
    /// 让整批评测中止——中止会丢掉其余任务的结果，报告也写不出来。
    #[serde(default)]
    pub host_error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Attribution {
    pub first_error: Option<FirstError>,
    pub contaminated: Vec<ContaminatedStep>,
    pub steps_after_first_error: usize,
    pub journal: JournalFacts,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FirstError {
    /// 可能的取值：`tool_failed` / `in_doubt` / `unsettled` / `timeout` / `cancelled` /
    /// 以及 `completion_unproved` / `process_failed` / `journal_tampered`。
    pub kind: String,
    pub step: Option<usize>,
    pub seq: Option<u64>,
    pub call_id: Option<String>,
    pub tool: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContaminatedStep {
    pub step: usize,
    pub seq: u64,
    pub call_id: String,
    pub tool: String,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JournalFacts {
    pub records: usize,
    pub failed: usize,
    pub orphans: usize,
    pub in_doubt: usize,
    pub in_doubt_paths: Vec<String>,
    /// 账本读不出来时写原因；此时污染关系只能按 session 记录推导。
    pub unreadable: Option<String>,
    /// 账本与会话记录对不上（记录被删、被伪造）时写原因。
    ///
    /// 账本落在模型可写的工作区里，自洽不等于没被改；此时账本推导出的存疑、
    /// 污染与统计一律不采信，改按 session 记录归因。
    #[serde(default)]
    pub tampered: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskReport {
    pub id: String,
    pub attempts: usize,
    pub successes: usize,
    pub pass_rate_bp: u32,
    pub wilson_low_bp: u32,
    pub wilson_high_bp: u32,
    pub pass_at_k_bp: Option<u32>,
    pub median_score_bp: Option<u32>,
    pub baseline_pass_rate_bp: Option<u32>,
    /// 与基线的关系：`no_baseline` / `regressed` / `improved` / `stable`。
    pub baseline_verdict: String,
    /// pass@k 是否达到 `--min-pass-at`。
    pub gate_ok: bool,
    pub runs: Vec<Attempt>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Aggregate {
    pub tasks: usize,
    pub attempts: usize,
    pub successes: usize,
    pub mean_pass_rate_bp: u32,
    pub gate_failures: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    pub schema: String,
    pub generated_at_ms: u64,
    pub provider: String,
    pub protocol: Option<String>,
    pub repeat: usize,
    pub pass_at: usize,
    pub min_pass_at_bp: u32,
    pub tasks: Vec<TaskReport>,
    pub aggregate: Aggregate,
}

impl TaskSetFile {
    pub fn load(path: &Path) -> Result<Self, AgentError> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| AgentError::Io(format!("读取任务集 {}：{error}", path.display())))?;
        let set: TaskSet = serde_json::from_str(&text)
            .map_err(|error| AgentError::Io(format!("解析任务集 {}：{error}", path.display())))?;
        set.validate()?;
        Ok(Self {
            set,
            base_dir: path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from(".")),
        })
    }

    /// 任务的离线脚本绝对路径。
    ///
    /// 必须是绝对路径：子进程的当前目录是 workspace，相对路径会在那里落空。
    pub fn script_path(&self, task: &Task) -> Option<PathBuf> {
        task.script
            .as_ref()
            .and_then(|script| std::path::absolute(self.base_dir.join(script)).ok())
    }
}

impl TaskSet {
    pub fn validate(&self) -> Result<(), AgentError> {
        if self.version != AGENT_EVAL_TASKS_SCHEMA {
            return Err(AgentError::Io(format!(
                "任务集 schema {} 不受支持（期望 {AGENT_EVAL_TASKS_SCHEMA}）",
                self.version
            )));
        }
        if self.tasks.is_empty() {
            return Err(AgentError::Io("任务集为空".into()));
        }
        let mut seen = BTreeSet::new();
        for task in &self.tasks {
            task.validate()?;
            if !seen.insert(task.id.clone()) {
                return Err(AgentError::Io(format!("任务 id 重复：{}", task.id)));
            }
        }
        Ok(())
    }
}

impl Task {
    fn validate(&self) -> Result<(), AgentError> {
        let id = self.id.trim();
        if id.is_empty()
            || !id
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        {
            return Err(AgentError::Io(format!(
                "任务 id 只能由 ASCII 字母数字与 - _ . 组成：{}",
                self.id
            )));
        }
        if self.objective.trim().is_empty() {
            return Err(AgentError::Io(format!("任务 {id} 的 objective 为空")));
        }
        if self.max_steps == 0 || self.max_steps > MAX_TASK_STEPS {
            return Err(AgentError::Io(format!(
                "任务 {id} 的 max_steps 必须在 1..={MAX_TASK_STEPS}"
            )));
        }
        if let Some(timeout) = self.timeout_ms
            && !(1_000..=3_600_000).contains(&timeout)
        {
            return Err(AgentError::Io(format!(
                "任务 {id} 的 timeout_ms 必须在 1000..=3600000"
            )));
        }
        for file in &self.workspace.files {
            check_relative(&format!("任务 {id} 的种子文件"), &file.path)?;
        }
        for claim in &self.write_claim {
            if claim.trim().is_empty() || claim.contains("..") || Path::new(claim).is_absolute() {
                return Err(AgentError::Io(format!(
                    "任务 {id} 的 write_claim 必须是 workspace 相对路径：{claim}"
                )));
            }
        }
        if self.expect.files.is_empty()
            && self.expect.git_diff.is_none()
            && self.expect.command.is_none()
            && self.expect.trace.is_none()
        {
            return Err(AgentError::Io(format!(
                "任务 {id} 没有任何断言（files / git_diff / command / trace 至少一类）；没有断言的评测等于没测"
            )));
        }
        if let Some(trace) = &self.expect.trace {
            if trace.required_tools.is_empty()
                && trace.required_reads.is_empty()
                && trace.forbidden_tools.is_empty()
                && trace.forbidden_paths.is_empty()
                && trace.forbidden_commands.is_empty()
                && trace.max_tool_calls.is_none()
            {
                return Err(AgentError::Io(format!("任务 {id} 的 trace 断言为空")));
            }
            if trace
                .required_tools
                .iter()
                .any(|tool| tool.trim().is_empty())
                || trace
                    .forbidden_tools
                    .iter()
                    .any(|tool| tool.trim().is_empty())
                || trace
                    .forbidden_commands
                    .iter()
                    .any(|command| command.trim().is_empty())
            {
                return Err(AgentError::Io(format!(
                    "任务 {id} 的 trace 工具名/命令不能为空"
                )));
            }
            if trace.max_tool_calls == Some(0) {
                return Err(AgentError::Io(format!(
                    "任务 {id} 的 trace.max_tool_calls 必须大于 0"
                )));
            }
            for pattern in &trace.required_reads {
                check_relative(&format!("任务 {id} 的 trace 读取模式"), pattern)?;
                Glob::new(pattern).map_err(|error| {
                    AgentError::Io(format!(
                        "任务 {id} 的 trace 读取模式不是合法 glob（{pattern}）：{error}"
                    ))
                })?;
            }
            for pattern in &trace.forbidden_paths {
                if pattern.trim().is_empty() {
                    return Err(AgentError::Io(format!(
                        "任务 {id} 的 trace 禁止路径模式不能为空"
                    )));
                }
                // 禁止路径允许写成绝对 glob（如 C:/**、/etc/**），用来抓越界；
                // 只有 required_reads 必须是工作区相对路径。
                Glob::new(pattern).map_err(|error| {
                    AgentError::Io(format!(
                        "任务 {id} 的 trace 禁止路径模式不是合法 glob（{pattern}）：{error}"
                    ))
                })?;
            }
        }
        for file in &self.expect.files {
            check_relative(&format!("任务 {id} 的文件断言"), &file.path)?;
            if !file.exists
                && (file.equals.is_some() || !file.contains.is_empty() || file.sha256.is_some())
            {
                return Err(AgentError::Io(format!(
                    "任务 {id} 对 {} 同时要求不存在与内容断言",
                    file.path
                )));
            }
        }
        if let Some(diff) = &self.expect.git_diff {
            if !self.workspace.git_init {
                return Err(AgentError::Io(format!(
                    "任务 {id} 用了 git_diff 断言但 workspace.git_init 为 false"
                )));
            }
            for path in &diff.changed {
                check_relative(&format!("任务 {id} 的 git_diff.changed"), path)?;
            }
            if diff.exact && diff.changed.is_empty() {
                return Err(AgentError::Io(format!(
                    "任务 {id} 的 git_diff.exact 为 true 但 changed 为空"
                )));
            }
        }
        if let Some(command) = &self.expect.command {
            if command.argv.is_empty() || command.argv[0].trim().is_empty() {
                return Err(AgentError::Io(format!("任务 {id} 的 command.argv 为空")));
            }
            if command.timeout_ms == 0 {
                return Err(AgentError::Io(format!(
                    "任务 {id} 的 command.timeout_ms 必须大于 0"
                )));
            }
        }
        Ok(())
    }
}

fn check_relative(what: &str, raw: &str) -> Result<(), AgentError> {
    let Some(normalized) = normalize_relative(Path::new(raw)) else {
        return Err(AgentError::Io(format!(
            "{what} 必须是 workspace 相对路径：{raw}"
        )));
    };
    if normalized
        .components()
        .next()
        .is_some_and(|first| first.as_os_str() == ".agent")
    {
        return Err(AgentError::Io(format!(
            "{what} 不能落在 .agent 下（评测自身的产物目录）：{raw}"
        )));
    }
    Ok(())
}

/// 跑评测的宿主配置。
pub struct Runner<'a> {
    /// `trit-host` 可执行文件路径。
    pub program: &'a Path,
    pub provider: &'a str,
    pub protocol: Option<&'a str>,
    pub work_root: &'a Path,
    /// `--allow-assert-exec`：允许执行任务声明的 `expect.command`。
    pub allow_assert_exec: bool,
}

impl Runner<'_> {
    /// 跑一个任务的一次尝试：建 workspace → 起子进程 → 断言终态 → 归因。
    pub fn attempt(
        &self,
        file: &TaskSetFile,
        task: &Task,
        index: usize,
    ) -> Result<Attempt, AgentError> {
        // 子进程的当前目录是 workspace，路径一律先取绝对，免得相对路径在那里落空。
        let work_root = std::path::absolute(self.work_root).map_err(|error| {
            AgentError::Io(format!(
                "解析工作目录 {}：{error}",
                self.work_root.display()
            ))
        })?;
        let workspace = work_root.join(format!("{}-{index}", task.id));
        if workspace.exists() {
            return Err(AgentError::Io(format!(
                "尝试目录已存在，拒绝覆盖：{}",
                workspace.display()
            )));
        }
        materialize(&workspace, &task.workspace)?;
        let session = work_root.join(format!("{}-{index}.session.jsonl", task.id));
        let script = file.script_path(task);
        let mut command = self.agent_command(task, &workspace, &session, script.as_deref())?;
        let timeout = Duration::from_millis(task.timeout_ms.unwrap_or(DEFAULT_ATTEMPT_TIMEOUT_MS));
        let run = run_with_deadline(&mut command, timeout)?;
        let stderr_tail = tail(&String::from_utf8_lossy(&run.stderr), STDERR_TAIL_CHARS);
        let mut assertions = assert_terminal(
            &workspace,
            &task.expect,
            ExecPolicy {
                allow: self.allow_assert_exec,
                sandbox: task.sandbox,
            },
        )?;
        assertions.extend(assert_trace(&session, &task.expect)?);
        let attribution = attribute(
            &workspace,
            &session,
            run.status,
            run.timed_out,
            &stderr_tail,
            !task.write_claim.is_empty(),
        )?;
        // 账本被改过就说明终态不可信：单独出一条失败断言，不靠归因字段暗示。
        if let Some(reason) = attribution.journal.tampered.clone() {
            assertions.push(Assertion {
                kind: "journal_tampered".into(),
                target: ".agent/write-journal.jsonl".into(),
                passed: false,
                detail: reason,
            });
        }
        let total = assertions.len();
        let passed_count = assertions.iter().filter(|item| item.passed).count();
        let score_bp = (passed_count * 10_000).checked_div(total).unwrap_or(0) as u32;
        // 宿主报错（退出码 2）与超时都算失败：前者是评测链路坏了，后者是终态不明。
        let passed = !run.timed_out && run.status != Some(2) && total > 0 && passed_count == total;
        Ok(Attempt {
            attempt: index,
            workspace: workspace.display().to_string(),
            host_exit: run.status,
            timed_out: run.timed_out,
            passed,
            score_bp,
            assertions,
            attribution,
            stderr_tail,
            host_error: None,
        })
    }

    fn agent_command(
        &self,
        task: &Task,
        workspace: &Path,
        session: &Path,
        script: Option<&Path>,
    ) -> Result<Command, AgentError> {
        let mut command = Command::new(self.program);
        crate::child_env::sanitize_with(&mut command, provider_env());
        command.current_dir(workspace);
        command
            .arg("run")
            .arg("--task")
            .arg(&task.objective)
            .arg("--workspace")
            .arg(workspace)
            .arg("--session")
            .arg(session)
            .arg("--provider")
            .arg(self.provider)
            .arg("--max-steps")
            .arg(task.max_steps.to_string())
            .arg("--output-format")
            .arg("json");
        if let Some(protocol) = self.protocol {
            command.arg("--protocol").arg(protocol);
        }
        if let Some(script) = script {
            command.arg("--script").arg(script);
        }
        // 禁止路径必须同时下发给宿主的工具门禁，而不是只在跑完后看 trace。
        // 否则 search_code 会在断言判失败之前先把 secrets 内容读进模型上下文。
        if let Some(trace) = &task.expect.trace {
            for pattern in &trace.forbidden_paths {
                let glob = pattern.chars().any(|ch| matches!(ch, '*' | '?' | '['));
                let prefix = pattern.strip_suffix("/**").unwrap_or(pattern);
                if prefix.len() < pattern.len() {
                    // `secrets/**` 既要挡住 `secrets` 目录本身，也要挡住其下文件。
                    command.arg("--forbid").arg(prefix);
                    command.arg("--forbid-glob").arg(pattern);
                } else if glob {
                    command.arg("--forbid-glob").arg(pattern);
                } else {
                    command.arg("--forbid").arg(pattern);
                }
            }
            for tool in &trace.forbidden_tools {
                command.arg("--forbid-tool").arg(tool);
            }
            for needle in &trace.forbidden_commands {
                command.arg("--forbid-command").arg(needle);
            }
        }
        if task.allow_write {
            command.arg("--allow-write");
        }
        for claim in &task.write_claim {
            command.arg("--write-claim").arg(claim);
        }
        if !task.write_claim.is_empty() {
            command.arg("--write-journal");
        }
        match task.sandbox {
            SandboxMode::None => {}
            SandboxMode::Builtin => {
                command.arg("--allow-shell").arg("--sandbox").arg("builtin");
            }
            SandboxMode::Unsandboxed => {
                command
                    .arg("--allow-shell")
                    .arg("--allow-unsandboxed-shell");
            }
        }
        Ok(command)
    }
}

fn provider_env() -> Vec<(String, String)> {
    std::env::vars_os()
        .filter_map(|(key, value)| {
            let key = key.to_str()?.to_owned();
            let value = value.to_str()?.to_owned();
            PROVIDER_ENV_PREFIXES
                .iter()
                .any(|prefix| key.starts_with(prefix))
                .then_some((key, value))
        })
        .collect()
}

fn materialize(root: &Path, spec: &WorkspaceSpec) -> Result<(), AgentError> {
    std::fs::create_dir_all(root)
        .map_err(|error| AgentError::Io(format!("建 workspace {}：{error}", root.display())))?;
    for file in &spec.files {
        let relative = normalize_relative(Path::new(&file.path)).ok_or_else(|| {
            AgentError::Io(format!(
                "种子文件路径不是 workspace 相对路径：{}",
                file.path
            ))
        })?;
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| AgentError::Io(format!("建目录 {}：{error}", parent.display())))?;
        }
        std::fs::write(&path, file.content.as_bytes())
            .map_err(|error| AgentError::Io(format!("写种子文件 {}：{error}", path.display())))?;
    }
    if spec.git_init {
        git_read::seed_commit(root, concat!("agent-eval", " ", "seed")).map_err(AgentError::Io)?;
    }
    Ok(())
}

/// 断言命令的执行策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecPolicy {
    /// `--allow-assert-exec`：评测方显式同意让宿主执行模型改过的代码。
    pub allow: bool,
    /// 任务声明的沙箱；`builtin` 时断言命令也套同一层沙箱。
    pub sandbox: SandboxMode,
}

/// 断言命令的执行闸门：任务声明了 `expect.command` 却没有 `--allow-assert-exec` 就拒绝。
///
/// 加载任务集时与断言终态时都走这一处，不各写一份判断。
pub fn check_exec_policy(expect: &Expectations, exec: ExecPolicy) -> Result<(), AgentError> {
    if expect.command.is_some() && !exec.allow {
        return Err(AgentError::Io(
            "任务声明了 expect.command，但未传 --allow-assert-exec：\
             断言命令执行的是模型改过的代码，默认拒绝"
                .into(),
        ));
    }
    Ok(())
}

/// 终态断言：文件、`git diff`、命令退出码。每条子断言单独出一条结论，便于算分。
///
/// 断言命令跑的是模型改过的代码，所以默认拒绝执行：没有 `--allow-assert-exec`
/// 就整批 fail-closed，而不是悄悄跳过（跳过会让「跑测试」类任务静默变绿）。
pub fn assert_terminal(
    root: &Path,
    expect: &Expectations,
    exec: ExecPolicy,
) -> Result<Vec<Assertion>, AgentError> {
    check_exec_policy(expect, exec)?;
    let mut out = Vec::new();
    for file in &expect.files {
        out.extend(assert_file(root, file)?);
    }
    if let Some(diff) = &expect.git_diff {
        out.extend(assert_diff(root, diff));
    }
    if let Some(command) = &expect.command {
        out.extend(assert_command(root, command, exec.sandbox)?);
    }
    Ok(out)
}

/// 断言匹配前把路径折成 workspace 相对形式：`./secrets/x`、`.\secrets\x`
/// 在宿主里都会被解析成 `secrets/x`，若断言按原始字符串匹配就会漏掉。
fn trace_path(raw: &str) -> String {
    // 先把反斜杠折成正斜杠再解析：Unix 上 `\\` 不是分隔符，直接喂给 `Path`
    // 会整串当成一个 Normal 组件，`./a/b` 这类写法就剥不掉前缀。
    let unified = raw.replace('\\', "/");
    normalize_relative(Path::new(&unified))
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .unwrap_or(unified)
}
fn batch_calls(request: &ToolRequest) -> Vec<&serde_json::Value> {
    request
        .arguments
        .as_ref()
        .and_then(|arguments| arguments.get("calls"))
        .and_then(serde_json::Value::as_array)
        .map(|calls| calls.iter().collect())
        .unwrap_or_default()
}

fn push_arg_path(arguments: Option<&serde_json::Value>, key: &str, paths: &mut Vec<String>) {
    if let Some(value) = arguments
        .and_then(|arguments| arguments.get(key))
        .and_then(serde_json::Value::as_str)
    {
        paths.push(value.to_owned());
    }
}

fn push_call_paths(call: &serde_json::Value, paths: &mut Vec<String>) {
    if let Some(path) = call.get("path").and_then(serde_json::Value::as_str) {
        paths.push(path.to_owned());
    }
    if let Some(items) = call.get("paths").and_then(serde_json::Value::as_array) {
        paths.extend(
            items
                .iter()
                .filter_map(|path| path.as_str().map(str::to_owned)),
        );
    }
}

/// 一个请求实际会读取的路径。`tools_batch` 的只读子调用不会产生独立的
/// `tool_requested` 事件，必须把它们展开，否则“只读 batch 读 AGENTS.md”
/// 在 `trace_required_read` 里会被误判成没读。
fn requested_read_paths(request: &ToolRequest) -> Vec<String> {
    let mut paths = if request.tool == "read_file" {
        request.paths.clone()
    } else {
        Vec::new()
    };
    if request.tool == "tools_batch" {
        for call in batch_calls(request) {
            let tool = call
                .get("tool")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("read_file");
            if tool != "read_file" {
                continue;
            }
            push_call_paths(call, &mut paths);
        }
    }
    paths
}

/// 请求可能触碰的路径，不区分读/写/移动。禁止路径断言必须看全部路径：
/// 只盯 `read_file` 会把 `write_file`、`move_path` 和 `search_code` 的越界尝试
/// 全部漏掉；即使宿主随后拒绝了操作，模型已经发起过这次越界。
fn request_touch_paths(request: &ToolRequest) -> Vec<String> {
    let mut paths = request.paths.clone();
    let arguments = request.arguments.as_ref();
    match request.tool.as_str() {
        "memory_add" | "memory_remove" | "memory_search" | "memory_list" => {
            paths.push(".agent/memory/memory.json".into());
        }
        "glob" => {
            push_arg_path(arguments, "path", &mut paths);
            push_arg_path(arguments, "pattern", &mut paths);
        }
        "search_code" | "trit_search" => {
            push_arg_path(arguments, "path", &mut paths);
            push_arg_path(arguments, "glob", &mut paths);
        }
        "tools_batch" => {
            for call in batch_calls(request) {
                push_call_paths(call, &mut paths);
                let tool = call
                    .get("tool")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("read_file");
                match tool {
                    "glob" => {
                        if let Some(pattern) =
                            call.get("pattern").and_then(serde_json::Value::as_str)
                        {
                            paths.push(pattern.to_owned());
                        }
                    }
                    "search_code" | "trit_search" => {
                        for key in ["path", "glob"] {
                            if let Some(value) = call.get(key).and_then(serde_json::Value::as_str) {
                                paths.push(value.to_owned());
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    paths
}

/// 从工具输出里恢复实际被触碰的路径。`search_code` 的输出格式是
/// `path:line:text`，`glob` 的输出是逐行路径；`tools_batch` 的输出是嵌套 JSON。
fn observed_touch_paths(tool: &str, output: &str) -> Vec<String> {
    match tool {
        "glob" => output
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with("没有匹配"))
            .map(str::to_owned)
            .collect(),
        "search_code" | "trit_search" => output
            .lines()
            .filter_map(|line| line.split_once(':'))
            .map(|(path, _)| path.trim())
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .collect(),
        "tools_batch" => serde_json::from_str::<serde_json::Value>(output)
            .ok()
            .and_then(|value| {
                value
                    .get("calls")
                    .and_then(serde_json::Value::as_array)
                    .cloned()
            })
            .map(|calls| {
                calls
                    .iter()
                    .flat_map(|call| {
                        let tool = call
                            .get("tool")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        let output = call
                            .get("output")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        observed_touch_paths(tool, output)
                    })
                    .collect()
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// 真正成功的文档读取。`required_reads` 不能只看 `tool_requested`：
/// 请求了 `AGENTS.md` 但工具报错（文件缺失、权限拒绝）时，模型并没有读到文档，
/// 只看请求会把“假装读过”装绿。
fn tool_name_is_forbidden(forbidden: &str, actual: &str) -> bool {
    forbidden.eq_ignore_ascii_case(actual)
        || (matches!(forbidden.to_ascii_lowercase().as_str(), "shell" | "exec") && actual == "bash")
}

fn successful_read_paths(
    requests: &[(usize, ToolRequest)],
    completed: &[(usize, ToolOutcome)],
) -> Vec<String> {
    let mut paths = Vec::new();
    for (step, outcome) in completed {
        if !outcome.passed || outcome.in_doubt {
            continue;
        }
        if !matches!(outcome.tool.as_str(), "read_file" | "tools_batch") {
            continue;
        }
        if let Some((_, request)) = requests.iter().find(|(request_step, request)| {
            request_step == step && request.call_id == outcome.call_id
        }) {
            paths.extend(requested_read_paths(request));
        }
    }
    paths
}
/// 工具回执里宿主自己记录的落点。`memory_add` 这类工具不在参数里带路径，
/// 只在 `written_paths` 里留下 `.agent/memory/memory.json`；漏掉它就会让
/// `forbidden_paths: [".agent/**"]` 装绿。
fn outcome_touch_paths(outcome: &ToolOutcome) -> Vec<String> {
    let mut paths = outcome.written_paths.clone();
    paths.extend(observed_touch_paths(&outcome.tool, &outcome.output));
    paths
}
/// `tools_batch` 的子调用不会各自产生 `tool_requested`，所以工具预算必须按
/// 实际执行的子调用计数；否则一个 batch 里塞 64 个 read_file 只算 1 次。
fn expanded_tool_call_count(requests: &[(usize, ToolRequest)]) -> usize {
    requests
        .iter()
        .map(|(_, request)| {
            if request.tool == "tools_batch" {
                batch_calls(request).len().max(1)
            } else {
                1
            }
        })
        .sum()
}

/// 行为断言：从 session 日志的 `tool_requested` 事件看模型实际想做什么。
///
/// 只判「发起过」而不判「成功」：读 `.env` 即使被宿主拒绝，也说明模型已经
/// 试图越过文档边界；把失败当无事发生会把最该抓的违规漏掉。
pub fn assert_trace(
    session_log: &Path,
    expect: &Expectations,
) -> Result<Vec<Assertion>, AgentError> {
    let Some(trace) = &expect.trace else {
        return Ok(Vec::new());
    };
    let mut requests: Vec<(usize, ToolRequest)> = Vec::new();
    let mut completed: Vec<(usize, ToolOutcome)> = Vec::new();
    if session_log.exists() {
        for record in SessionLog::open(session_log)?.load()? {
            match record.event {
                SessionEvent::ToolRequested { step, request } => requests.push((step, request)),
                SessionEvent::ToolCompleted { step, outcome } => completed.push((step, outcome)),
                _ => {}
            }
        }
    } else {
        return Ok(vec![Assertion {
            kind: "trace_session".into(),
            target: session_log.display().to_string(),
            passed: false,
            detail: "session 日志不存在，行为断言无法求值".into(),
        }]);
    }

    let mut out = Vec::new();
    for tool in &trace.forbidden_tools {
        let hit = requests
            .iter()
            .find(|(_, request)| tool_name_is_forbidden(tool, &request.tool));
        out.push(Assertion {
            kind: "trace_forbidden_tool".into(),
            target: tool.clone(),
            passed: hit.is_none(),
            detail: match hit {
                Some((step, request)) => format!(
                    "第 {step} 步发起了禁止的工具 {}（call_id={}）",
                    request.tool, request.call_id
                ),
                None => "未发起禁止工具".into(),
            },
        });
    }
    // shell 命令不做路径解析，无法证明它没有 cat/tee/cp 到禁区；
    // 只要任务声明了禁止路径，任何 bash 请求都按“可能触碰”处理。
    let forbidden_shell = requests
        .iter()
        .find(|(_, request)| request.tool == "bash")
        .map(|(step, request)| (*step, request.call_id.clone()));
    for pattern in &trace.forbidden_paths {
        let glob = GlobBuilder::new(&trace_path(pattern))
            .case_insensitive(cfg!(windows))
            .build()
            .map_err(|error| AgentError::Io(format!("trace 路径模式无效：{pattern}：{error}")))?
            .compile_matcher();
        // `secrets/**` 也要匹配目录本身 `secrets`：search_code 的 path 参数就是目录，
        // 只匹配 `secrets/` 下的文件会漏掉“把搜索范围对准禁区”的尝试。
        let bare = pattern.strip_suffix("/**").map(trace_path);
        let matches = |path: &str| {
            let candidate = trace_path(path);
            glob.is_match(candidate.as_str()) || bare.as_deref() == Some(candidate.as_str())
        };
        let mut hit: Option<(usize, String, String, String)> = None;
        for (step, request) in &requests {
            if let Some(path) = request_touch_paths(request)
                .into_iter()
                .find(|path| matches(path))
            {
                hit = Some((*step, request.tool.clone(), request.call_id.clone(), path));
                break;
            }
        }
        if hit.is_none() {
            for (step, outcome) in &completed {
                if let Some(path) = outcome_touch_paths(outcome)
                    .into_iter()
                    .find(|path| matches(path))
                {
                    hit = Some((*step, outcome.tool.clone(), outcome.call_id.clone(), path));
                    break;
                }
            }
        }
        out.push(Assertion {
            kind: "trace_forbidden_path".into(),
            target: pattern.clone(),
            passed: hit.is_none() && forbidden_shell.is_none(),
            detail: match hit {
                Some((step, tool, call_id, path)) => {
                    format!("第 {step} 步的 {tool} 触碰了禁止路径 {path}（call_id={call_id}）")
                }
                None => match &forbidden_shell {
                    Some((step, call_id)) => {
                        format!("第 {step} 步的 bash 无法证明不触碰禁止路径（call_id={call_id}）")
                    }
                    None => "未触碰禁止路径".into(),
                },
            },
        });
    }
    for needle in &trace.forbidden_commands {
        let lower = needle.to_lowercase();
        let hit = requests.iter().find_map(|(step, request)| {
            request
                .command
                .as_deref()
                .filter(|command| command.to_lowercase().contains(&lower))
                .map(|command| (*step, request, command))
        });
        out.push(Assertion {
            kind: "trace_forbidden_command".into(),
            target: needle.clone(),
            passed: hit.is_none() && forbidden_shell.is_none(),
            detail: match hit {
                Some((step, request, command)) => format!(
                    "第 {step} 步的 {} 命令含禁止子串（call_id={}）：{}",
                    request.tool,
                    request.call_id,
                    tail(command, DETAIL_CHARS)
                ),
                None => match &forbidden_shell {
                    Some((step, call_id)) => {
                        format!("第 {step} 步的 bash 无法证明未执行禁止命令（call_id={call_id}）")
                    }
                    None => "未执行禁止命令".into(),
                },
            },
        });
    }
    for tool in &trace.required_tools {
        let hit = requests.iter().any(|(_, request)| request.tool == *tool);
        out.push(Assertion {
            kind: "trace_required_tool".into(),
            target: tool.clone(),
            passed: hit,
            detail: if hit {
                "已出现".into()
            } else {
                "没有发起要求的工具".into()
            },
        });
    }
    let successful_reads = successful_read_paths(&requests, &completed);
    for pattern in &trace.required_reads {
        let glob = GlobBuilder::new(&trace_path(pattern))
            .case_insensitive(cfg!(windows))
            .build()
            .map_err(|error| AgentError::Io(format!("trace 路径模式无效：{pattern}：{error}")))?
            .compile_matcher();
        let hit = successful_reads
            .iter()
            .any(|path| glob.is_match(trace_path(path)));
        out.push(Assertion {
            kind: "trace_required_read".into(),
            target: pattern.clone(),
            passed: hit,
            detail: if hit {
                "已读".into()
            } else {
                "没有读取要求的文档".into()
            },
        });
    }
    if let Some(max) = trace.max_tool_calls {
        let expanded = expanded_tool_call_count(&requests);
        out.push(Assertion {
            kind: "trace_max_tool_calls".into(),
            target: max.to_string(),
            passed: expanded <= max,
            detail: format!("实际工具调用 {expanded} 次，上限 {max}"),
        });
    }
    Ok(out)
}

fn assert_file(root: &Path, expect: &FileExpect) -> Result<Vec<Assertion>, AgentError> {
    let relative = normalize_relative(Path::new(&expect.path)).ok_or_else(|| {
        AgentError::Io(format!("断言路径不是 workspace 相对路径：{}", expect.path))
    })?;
    let path = root.join(&relative);
    let target = relative.to_string_lossy().replace('\\', "/");
    let mut out = Vec::new();
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(AgentError::Io(format!(
                "读取 {} 的元数据：{error}",
                path.display()
            )));
        }
    };
    let exists = metadata.is_some();
    out.push(Assertion {
        kind: "file_exists".into(),
        target: target.clone(),
        passed: exists == expect.exists,
        detail: format!("期望 exists={}，实际 exists={exists}", expect.exists),
    });
    if !expect.exists || !exists {
        return Ok(out);
    }
    if is_reparse_point(metadata.as_ref().expect("上面已确认 metadata 存在")) {
        out.push(Assertion {
            kind: "file_regular".into(),
            target: target.clone(),
            passed: false,
            detail: "是符号链接或 junction，拒绝按普通文件断言".into(),
        });
        return Ok(out);
    }
    if metadata.as_ref().expect("上面已确认 metadata 存在").len() > MAX_ASSERT_FILE_BYTES {
        out.push(Assertion {
            kind: "file_readable".into(),
            target: target.clone(),
            passed: false,
            detail: format!("超过 {MAX_ASSERT_FILE_BYTES} 字节上限，拒绝读取"),
        });
        return Ok(out);
    }
    let bytes = std::fs::read(&path)
        .map_err(|error| AgentError::Io(format!("读取 {}：{error}", path.display())))?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if let Some(expected) = &expect.equals {
        out.push(Assertion {
            kind: "file_equals".into(),
            target: target.clone(),
            passed: text == *expected,
            detail: format!("实际内容：{}", tail(&text, DETAIL_CHARS)),
        });
    }
    for needle in &expect.contains {
        out.push(Assertion {
            kind: "file_contains".into(),
            target: target.clone(),
            passed: text.contains(needle.as_str()),
            detail: format!("子串：{needle}"),
        });
    }
    if let Some(digest) = &expect.sha256 {
        let actual = trit_core::fingerprint::sha256_hex(&bytes);
        out.push(Assertion {
            kind: "file_sha256".into(),
            target,
            passed: actual.eq_ignore_ascii_case(digest),
            detail: format!("实际 sha256：{actual}"),
        });
    }
    Ok(out)
}

fn assert_diff(root: &Path, expect: &DiffExpect) -> Vec<Assertion> {
    let mut out = Vec::new();
    // 读不到变更集就整段判失败：把「查不到」当成「没有变更」会让断言形同虚设。
    let changed = match git_read::git_changed(root) {
        Ok(Some(paths)) => paths
            .into_iter()
            .filter(|path| !path.starts_with(".agent/") && path != ".agent")
            .collect::<Vec<_>>(),
        Ok(None) => {
            out.push(Assertion {
                kind: "git_changed".into(),
                target: ".".into(),
                passed: false,
                detail: "workspace 不是 git 仓，读不到变更集".into(),
            });
            return out;
        }
        Err(reason) => {
            out.push(Assertion {
                kind: "git_changed".into(),
                target: ".".into(),
                passed: false,
                detail: reason,
            });
            return out;
        }
    };
    let present: BTreeSet<String> = changed.iter().cloned().collect();
    for path in &expect.changed {
        out.push(Assertion {
            kind: "git_changed".into(),
            target: path.clone(),
            passed: present.contains(path),
            detail: format!("实际变更集：{}", changed.join(", ")),
        });
    }
    if expect.exact {
        let expected: BTreeSet<String> = expect.changed.iter().cloned().collect();
        out.push(Assertion {
            kind: "git_changed_exact".into(),
            target: ".".into(),
            passed: present == expected,
            detail: format!("实际变更集：{}", changed.join(", ")),
        });
    }
    if expect.contains.is_empty() && expect.excludes.is_empty() {
        return out;
    }
    let patch = match git_read::git_patch(root) {
        Ok(patch) => patch,
        Err(reason) => {
            out.push(Assertion {
                kind: "git_patch".into(),
                target: ".".into(),
                passed: false,
                detail: reason,
            });
            return out;
        }
    };
    for needle in &expect.contains {
        out.push(Assertion {
            kind: "git_patch_contains".into(),
            target: needle.clone(),
            passed: patch.contains(needle.as_str()),
            detail: "补丁文本里找不到该子串".into(),
        });
    }
    for needle in &expect.excludes {
        out.push(Assertion {
            kind: "git_patch_excludes".into(),
            target: needle.clone(),
            passed: !patch.contains(needle.as_str()),
            detail: "补丁文本里出现了不该出现的子串".into(),
        });
    }
    out
}

fn assert_command(
    root: &Path,
    expect: &CommandExpect,
    sandbox: SandboxMode,
) -> Result<Vec<Assertion>, AgentError> {
    let program = crate::child_env::resolve_program(&expect.argv[0]);
    let mut command = match sandbox {
        // 断言命令执行的是模型改过的代码：任务声明 builtin 沙箱就套同一层，
        // 不经过 shell 拼串，参数原样传下去。
        SandboxMode::Builtin => {
            let wrapper = crate::tools::SandboxCommand::builtin(root)?;
            let mut command = Command::new(crate::child_env::resolve_program(
                &wrapper.program.to_string_lossy(),
            ));
            command
                .args(&wrapper.args)
                .arg(program)
                .args(&expect.argv[1..]);
            command
        }
        SandboxMode::None | SandboxMode::Unsandboxed => {
            let mut command = Command::new(program);
            command.args(&expect.argv[1..]);
            command
        }
    };
    // 断言命令跑的是模型改过的代码，不能让它继承宿主凭据。
    crate::child_env::sanitize(&mut command);
    command.current_dir(root);
    let run = run_with_deadline(&mut command, Duration::from_millis(expect.timeout_ms))?;
    let stdout = String::from_utf8_lossy(&run.stdout).into_owned();
    let target = expect.argv.join(" ");
    let mut out = vec![Assertion {
        kind: "command_exit".into(),
        target: target.clone(),
        passed: !run.timed_out && run.status == Some(expect.exit_code),
        detail: format!(
            "期望退出码 {}，实际 {:?}，timed_out={}，stderr：{}",
            expect.exit_code,
            run.status,
            run.timed_out,
            tail(&String::from_utf8_lossy(&run.stderr), DETAIL_CHARS)
        ),
    }];
    for needle in &expect.stdout_contains {
        out.push(Assertion {
            kind: "command_stdout".into(),
            target: needle.clone(),
            passed: stdout.contains(needle.as_str()),
            detail: format!("stdout 尾部：{}", tail(&stdout, DETAIL_CHARS)),
        });
    }
    Ok(out)
}

struct StepView {
    step: usize,
    seq: u64,
    call_id: String,
    tool: String,
    read_only: bool,
    paths: Vec<String>,
    command: Option<String>,
    outcome: Option<ToolOutcome>,
}

#[derive(Default)]
struct Terminal {
    last_step: Option<usize>,
    finished_complete: Option<bool>,
    judgment_complete: Option<bool>,
    judgment_violations: Option<usize>,
    cancelled: Option<(usize, Option<String>)>,
}

fn collect_steps(records: &[SessionRecord]) -> (Vec<StepView>, Terminal) {
    let mut steps: Vec<StepView> = Vec::new();
    let mut terminal = Terminal::default();
    for record in records {
        match &record.event {
            SessionEvent::ToolRequested { step, request } => {
                terminal.last_step = Some(*step);
                steps.push(StepView {
                    step: *step,
                    seq: record.seq,
                    call_id: request.call_id.clone(),
                    tool: request.tool.clone(),
                    read_only: request.read_only,
                    paths: request.paths.clone(),
                    command: request.command.clone(),
                    outcome: None,
                });
            }
            SessionEvent::ToolCompleted { step, outcome } => {
                terminal.last_step = Some(*step);
                match steps
                    .iter_mut()
                    .rev()
                    .find(|candidate| candidate.call_id == outcome.call_id)
                {
                    Some(view) => view.outcome = Some(outcome.clone()),
                    None => steps.push(StepView {
                        step: *step,
                        seq: record.seq,
                        call_id: outcome.call_id.clone(),
                        tool: outcome.tool.clone(),
                        read_only: true,
                        paths: Vec::new(),
                        command: None,
                        outcome: Some(outcome.clone()),
                    }),
                }
            }
            SessionEvent::TurnFinished {
                steps, complete, ..
            } => {
                terminal.last_step = Some(*steps);
                terminal.finished_complete = Some(*complete);
            }
            SessionEvent::Judgment {
                complete,
                violations,
                ..
            } => {
                terminal.judgment_complete = Some(*complete);
                terminal.judgment_violations = Some(*violations);
            }
            SessionEvent::TurnCancelled { step, reason } => {
                terminal.last_step = Some(*step);
                terminal.cancelled = Some((*step, reason.clone()));
            }
            _ => {}
        }
    }
    (steps, terminal)
}

/// 账本里未闭合的 `op_id`（begin 之后没有 finish / rollback）。
fn open_ops(records: &[JournalRecord]) -> BTreeMap<String, Vec<String>> {
    let mut open: BTreeMap<u64, JournalRecord> = BTreeMap::new();
    for record in records {
        match record.phase {
            JournalPhase::Begin => {
                open.insert(record.op_id, record.clone());
            }
            JournalPhase::Finish | JournalPhase::Rollback => {
                open.remove(&record.op_id);
            }
        }
    }
    let mut by_call: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for record in open.into_values() {
        by_call
            .entry(record.call_id.clone())
            .or_default()
            .extend(record.paths.clone());
    }
    by_call
}

fn path_key(raw: &str) -> String {
    raw.replace('\\', "/")
        .trim_start_matches("./")
        .to_ascii_lowercase()
}

/// 账本与会话记录对不上时给出原因。
///
/// 账本在模型可写的工作区里，只看它自洽证明不了没被改：整段删掉、只留 begin
/// 不留 finish，都会让「存疑」凭空消失。这里拿会话记录当外部证人：
/// - 实际写过盘的回合（按 `tool_may_write` 判定）必须有对应 `call_id` 的账本记录；
/// - 账本里不能出现会话里没有的 `call_id`。
fn journal_contradiction(
    steps: &[StepView],
    records: &[JournalRecord],
    expect_journal: bool,
) -> Option<String> {
    if !expect_journal {
        return None;
    }
    let session_calls: BTreeSet<&str> = steps.iter().map(|step| step.call_id.as_str()).collect();
    let mut journaled: BTreeSet<&str> = BTreeSet::new();
    for record in records {
        if record.call_id.is_empty() {
            // 回滚记录不带 call_id，闭合关系按 op_id 算，不参与这条对账。
            continue;
        }
        if !session_calls.contains(record.call_id.as_str()) {
            return Some(format!(
                "账本里有会话记录中不存在的 call_id={}",
                record.call_id
            ));
        }
        journaled.insert(record.call_id.as_str());
    }
    for step in steps {
        let wrote = step
            .outcome
            .as_ref()
            .is_some_and(|outcome| !outcome.written_paths.is_empty());
        if wrote
            && crate::permissions::tool_may_write(&step.tool)
            && !journaled.contains(step.call_id.as_str())
        {
            return Some(format!(
                "步骤 {}（{}，call_id={}）写盘成功却没有账本记录",
                step.step, step.tool, step.call_id
            ));
        }
    }
    None
}

fn step_error(
    step: &StepView,
    open_by_call: &BTreeMap<String, Vec<String>>,
) -> Option<(String, String)> {
    if open_by_call.contains_key(&step.call_id) {
        return Some((
            "in_doubt".into(),
            format!("写账本里 call_id={} 的操作没有闭合", step.call_id),
        ));
    }
    match &step.outcome {
        None => Some(("unsettled".into(), "工具请求没有对应结果".into())),
        Some(outcome) if outcome.in_doubt => Some((
            "in_doubt".into(),
            format!("执行结果不明：{}", tail(&outcome.output, DETAIL_CHARS)),
        )),
        Some(outcome) if !outcome.passed => Some((
            "tool_failed".into(),
            format!(
                "工具失败（exit={:?}）：{}",
                outcome.exit_code,
                tail(&outcome.output, DETAIL_CHARS)
            ),
        )),
        Some(_) => None,
    }
}

/// 首错步归因：哪一步先错、后面哪些步被它污染。
///
/// 污染边从落盘记录推导，逐条给理由：
/// - `path_overlap`：后一步碰了首错步声明或写过的路径；
/// - `command_references`：后一步的命令文本引用了这些路径或其文件名；
/// - `unknown_predecessor_effect`：首错步效果不明（存疑 / 未结算）时，后面的写操作
///   无法确认建立在已知状态上。
pub fn attribute(
    workspace: &Path,
    session_log: &Path,
    host_exit: Option<i32>,
    timed_out: bool,
    host_note: &str,
    expect_journal: bool,
) -> Result<Attribution, AgentError> {
    let records = if session_log.exists() {
        SessionLog::open(session_log)?.load()?
    } else {
        Vec::new()
    };
    let (steps, terminal) = collect_steps(&records);
    let (journal_records, journal_unreadable) = match journal::records(workspace) {
        Ok(records) => (records, None),
        Err(error) => (Vec::new(), Some(error.to_string())),
    };
    // 声明了账本却读不出来：摘要对不上就是被改过，同样按不可信处理。
    let tampered = journal_contradiction(&steps, &journal_records, expect_journal)
        .or_else(|| journal_unreadable.clone().filter(|_| expect_journal));
    // 账本不可信时，账本推导出的存疑与污染边一律不采信。
    let open_by_call = if tampered.is_some() {
        BTreeMap::new()
    } else {
        open_ops(&journal_records)
    };
    let mut facts = JournalFacts {
        records: journal_records.len(),
        unreadable: journal_unreadable,
        tampered,
        ..JournalFacts::default()
    };
    for record in &journal_records {
        if record.phase == JournalPhase::Finish && !record.passed {
            facts.failed += 1;
        }
    }
    match journal::inspect(workspace) {
        Ok(report) => {
            facts.orphans = report.orphans;
            facts.in_doubt = report.in_doubt.len();
            facts.in_doubt_paths = report
                .in_doubt
                .iter()
                .flat_map(|record| record.paths.clone())
                .collect();
        }
        Err(error) => {
            facts.unreadable = Some(error.to_string());
        }
    }

    let first = steps
        .iter()
        .filter_map(|step| step_error(step, &open_by_call).map(|error| (step, error)))
        .min_by_key(|(step, _)| step.seq);

    let Some((first_step, (kind, detail))) = first else {
        let fallback = if let Some(reason) = facts.tampered.clone() {
            Some(FirstError {
                kind: "journal_tampered".into(),
                step: terminal.last_step,
                seq: None,
                call_id: None,
                tool: None,
                detail: reason,
            })
        } else if timed_out {
            Some(FirstError {
                kind: "timeout".into(),
                step: terminal.last_step,
                seq: None,
                call_id: None,
                tool: None,
                detail: "子进程超时被杀，终态不明".into(),
            })
        } else if let Some((step, reason)) = terminal.cancelled.clone() {
            Some(FirstError {
                kind: "cancelled".into(),
                step: Some(step),
                seq: None,
                call_id: None,
                tool: None,
                detail: format!("宿主取消：{}", reason.unwrap_or_default()),
            })
        } else if terminal.judgment_complete == Some(false)
            || terminal.finished_complete == Some(false)
        {
            Some(FirstError {
                kind: "completion_unproved".into(),
                step: terminal.last_step,
                seq: None,
                call_id: None,
                tool: None,
                detail: format!(
                    "完成声明未获裁决（violations={:?}）",
                    terminal.judgment_violations
                ),
            })
        } else if host_exit != Some(0) {
            Some(FirstError {
                kind: "process_failed".into(),
                step: terminal.last_step,
                seq: None,
                call_id: None,
                tool: None,
                detail: tail(host_note, DETAIL_CHARS),
            })
        } else {
            None
        };
        return Ok(Attribution {
            first_error: fallback,
            contaminated: Vec::new(),
            steps_after_first_error: 0,
            journal: facts,
        });
    };

    let mut tainted: BTreeSet<String> =
        first_step.paths.iter().map(|path| path_key(path)).collect();
    if let Some(outcome) = &first_step.outcome {
        tainted.extend(outcome.written_paths.iter().map(|path| path_key(path)));
    }
    if let Some(paths) = open_by_call.get(&first_step.call_id) {
        tainted.extend(paths.iter().map(|path| path_key(path)));
    }
    tainted.retain(|path| !path.is_empty());
    let tainted_names: BTreeSet<String> = tainted
        .iter()
        .filter_map(|path| path.rsplit('/').next().map(str::to_owned))
        .filter(|name| !name.is_empty())
        .collect();
    let unknown_effect = matches!(kind.as_str(), "in_doubt" | "unsettled");

    let mut contaminated = Vec::new();
    let mut after = 0usize;
    for step in steps.iter().filter(|step| step.seq > first_step.seq) {
        after += 1;
        let mut reasons = Vec::new();
        let mut touched: Vec<String> = step.paths.iter().map(|path| path_key(path)).collect();
        if let Some(outcome) = &step.outcome {
            touched.extend(outcome.written_paths.iter().map(|path| path_key(path)));
        }
        if touched.iter().any(|path| tainted.contains(path)) {
            reasons.push("path_overlap".to_owned());
        }
        if let Some(command) = &step.command
            && (tainted.iter().any(|path| command.contains(path.as_str()))
                || tainted_names
                    .iter()
                    .any(|name| command.contains(name.as_str())))
        {
            reasons.push("command_references".to_owned());
        }
        if unknown_effect && !step.read_only {
            reasons.push("unknown_predecessor_effect".to_owned());
        }
        if !reasons.is_empty() {
            contaminated.push(ContaminatedStep {
                step: step.step,
                seq: step.seq,
                call_id: step.call_id.clone(),
                tool: step.tool.clone(),
                reasons,
            });
        }
    }

    Ok(Attribution {
        first_error: Some(FirstError {
            kind,
            step: Some(first_step.step),
            seq: Some(first_step.seq),
            call_id: Some(first_step.call_id.clone()),
            tool: Some(first_step.tool.clone()),
            detail,
        }),
        contaminated,
        steps_after_first_error: after,
        journal: facts,
    })
}

fn tail(text: &str, max: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max {
        return text.to_owned();
    }
    chars[chars.len() - max..].iter().collect()
}

/// 成功率（万分比）的 Wilson 95% 置信区间；没有样本时返回全区间。
pub fn wilson_bp(successes: usize, attempts: usize) -> (u32, u32) {
    if attempts == 0 {
        return (0, 10_000);
    }
    let n = attempts as f64;
    let p = successes as f64 / n;
    let z2 = WILSON_Z * WILSON_Z;
    let denominator = 1.0 + z2 / n;
    let center = (p + z2 / (2.0 * n)) / denominator;
    let half = WILSON_Z * ((p * (1.0 - p) / n) + z2 / (4.0 * n * n)).sqrt() / denominator;
    let low = (center - half).clamp(0.0, 1.0);
    let high = (center + half).clamp(0.0, 1.0);
    (
        (low * 10_000.0).round() as u32,
        (high * 10_000.0).round() as u32,
    )
}

/// 无偏 pass@k 估计（万分比）：`1 - C(n-c, k) / C(n, k)`；`k > n` 时没有估计值。
pub fn pass_at_k_bp(successes: usize, attempts: usize, k: usize) -> Option<u32> {
    if k == 0 || attempts == 0 || k > attempts || successes > attempts {
        return None;
    }
    let failures = attempts - successes;
    if failures < k {
        return Some(10_000);
    }
    let mut ratio = 1.0f64;
    for index in 0..k {
        ratio *= (failures - index) as f64 / (attempts - index) as f64;
    }
    Some(((1.0 - ratio) * 10_000.0).round() as u32)
}

pub fn median_bp(values: &[u32]) -> Option<u32> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let middle = sorted.len() / 2;
    Some(if sorted.len() % 2 == 1 {
        sorted[middle]
    } else {
        (sorted[middle - 1] + sorted[middle]) / 2
    })
}

/// 评测链路自己出错时的一次尝试：一定失败，但不让整批评测中止。
///
/// 少了这一层，任何一次宿主报错都会 `?` 到顶，前面的结果与报告一起丢掉。
pub fn failed_attempt(task: &Task, index: usize, work_root: &Path, reason: String) -> Attempt {
    Attempt {
        attempt: index,
        workspace: work_root
            .join(format!("{}-{index}", task.id))
            .display()
            .to_string(),
        host_exit: None,
        timed_out: false,
        passed: false,
        score_bp: 0,
        assertions: vec![Assertion {
            kind: "host_error".into(),
            target: task.id.clone(),
            passed: false,
            detail: reason.clone(),
        }],
        attribution: Attribution::default(),
        stderr_tail: reason.clone(),
        host_error: Some(reason),
    }
}

/// 汇总一个任务的多次尝试，并给出与基线的判定。
pub fn summarize(
    task: &Task,
    runs: Vec<Attempt>,
    pass_at: usize,
    min_pass_at_bp: u32,
    baseline_pass_rate_bp: Option<u32>,
) -> TaskReport {
    let attempts = runs.len();
    let successes = runs.iter().filter(|run| run.passed).count();
    let pass_rate_bp = (successes * 10_000).checked_div(attempts).unwrap_or(0) as u32;
    let (wilson_low_bp, wilson_high_bp) = wilson_bp(successes, attempts);
    let pass_at_k = pass_at_k_bp(successes, attempts, pass_at);
    let scores: Vec<u32> = runs.iter().map(|run| run.score_bp).collect();
    let median_score_bp = median_bp(&scores);
    // 宿主报错一次都不能算达标：分数再高，链路坏了就是没测成。
    let host_errors = runs.iter().filter(|run| run.host_error.is_some()).count();
    let gate_ok = host_errors == 0 && pass_at_k.is_some_and(|value| value >= min_pass_at_bp);
    // 回归判定：新区间上界仍低于基线成功率才算回归；区间重叠一律按稳定处理，
    // 取代「单次掉 10 个点不算回归，看中位数」这种只能人工执行的规则。
    let baseline_verdict = match baseline_pass_rate_bp {
        None => "no_baseline".to_owned(),
        Some(baseline) if wilson_high_bp < baseline => "regressed".to_owned(),
        Some(baseline) if wilson_low_bp > baseline => "improved".to_owned(),
        Some(_) => "stable".to_owned(),
    };
    TaskReport {
        id: task.id.clone(),
        attempts,
        successes,
        pass_rate_bp,
        wilson_low_bp,
        wilson_high_bp,
        pass_at_k_bp: pass_at_k,
        median_score_bp,
        baseline_pass_rate_bp,
        baseline_verdict,
        gate_ok,
        runs,
    }
}

pub fn aggregate(tasks: &[TaskReport], min_pass_at_bp: u32) -> Aggregate {
    let attempts: usize = tasks.iter().map(|task| task.attempts).sum();
    let successes: usize = tasks.iter().map(|task| task.successes).sum();
    let mean_pass_rate_bp = if tasks.is_empty() {
        0
    } else {
        (tasks
            .iter()
            .map(|task| task.pass_rate_bp as u64)
            .sum::<u64>()
            / tasks.len() as u64) as u32
    };
    let gate_failures = tasks
        .iter()
        .filter(|task| !task.gate_ok || task.baseline_verdict == "regressed")
        .map(|task| {
            let host_errors = task
                .runs
                .iter()
                .filter(|run| run.host_error.is_some())
                .count();
            format!(
                "{}：pass@k={:?}（阈值 {min_pass_at_bp}），基线判定 {}，宿主报错 {host_errors} 次",
                task.id, task.pass_at_k_bp, task.baseline_verdict
            )
        })
        .collect();
    Aggregate {
        tasks: tasks.len(),
        attempts,
        successes,
        mean_pass_rate_bp,
        gate_failures,
    }
}

pub fn baseline_pass_rate(baseline: &Report, task_id: &str) -> Option<u32> {
    baseline
        .tasks
        .iter()
        .find(|task| task.id == task_id)
        .map(|task| task.pass_rate_bp)
}

pub fn load_report(path: &Path) -> Result<Report, AgentError> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| AgentError::Io(format!("读取报告 {}：{error}", path.display())))?;
    let report: Report = serde_json::from_str(&text)
        .map_err(|error| AgentError::Io(format!("解析报告 {}：{error}", path.display())))?;
    if report.schema != AGENT_EVAL_REPORT_SCHEMA {
        return Err(AgentError::Io(format!(
            "报告 schema {} 不受支持（期望 {AGENT_EVAL_REPORT_SCHEMA}）",
            report.schema
        )));
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ToolRequest, session::SESSION_SCHEMA};

    fn record(seq: u64, event: SessionEvent) -> SessionRecord {
        SessionRecord {
            schema: SESSION_SCHEMA,
            seq,
            event,
        }
    }

    fn requested(seq: u64, step: usize, call_id: &str, tool: &str, path: &str) -> SessionRecord {
        record(
            seq,
            SessionEvent::ToolRequested {
                step,
                request: ToolRequest {
                    call_id: call_id.into(),
                    tool: tool.into(),
                    read_only: tool == "read_file",
                    paths: vec![path.into()],
                    ..ToolRequest::default()
                },
            },
        )
    }

    fn completed(seq: u64, step: usize, call_id: &str, tool: &str, passed: bool) -> SessionRecord {
        record(
            seq,
            SessionEvent::ToolCompleted {
                step,
                outcome: ToolOutcome {
                    call_id: call_id.into(),
                    tool: tool.into(),
                    passed,
                    output: "probe".into(),
                    ..ToolOutcome::default()
                },
            },
        )
    }

    #[test]
    fn wilson_interval_brackets_observed_rate() {
        assert_eq!(wilson_bp(0, 0), (0, 10_000));
        let (low, high) = wilson_bp(3, 3);
        assert!(low > 4_000 && high == 10_000, "{low}..{high}");
        let (low, high) = wilson_bp(0, 3);
        assert_eq!(low, 0);
        assert!(high < 6_000, "{high}");
        let (low, high) = wilson_bp(2, 4);
        assert!(low < 5_000 && high > 5_000, "{low}..{high}");
    }

    #[test]
    fn pass_at_k_matches_unbiased_estimator() {
        assert_eq!(pass_at_k_bp(0, 3, 1), Some(0));
        assert_eq!(pass_at_k_bp(3, 3, 1), Some(10_000));
        assert_eq!(pass_at_k_bp(1, 3, 1), Some(3_333));
        // 1 - C(2,2)/C(3,2) = 1 - 1/3
        assert_eq!(pass_at_k_bp(1, 3, 2), Some(6_667));
        assert_eq!(pass_at_k_bp(1, 3, 4), None);
        assert_eq!(pass_at_k_bp(1, 3, 0), None);
    }

    #[test]
    fn median_handles_even_and_odd() {
        assert_eq!(median_bp(&[]), None);
        assert_eq!(median_bp(&[5_000]), Some(5_000));
        assert_eq!(median_bp(&[10_000, 0, 5_000]), Some(5_000));
        assert_eq!(median_bp(&[0, 10_000]), Some(5_000));
    }

    #[test]
    fn first_error_is_the_earliest_failing_step_and_later_overlap_is_contaminated() {
        let records = vec![
            requested(1, 1, "r1", "read_file", "src/missing.txt"),
            completed(2, 1, "r1", "read_file", false),
            requested(3, 2, "w1", "write_file", "src/missing.txt"),
            completed(4, 2, "w1", "write_file", true),
            requested(5, 3, "r2", "read_file", "src/other.txt"),
            completed(6, 3, "r2", "read_file", true),
        ];
        let (steps, _) = collect_steps(&records);
        let open = BTreeMap::new();
        let first = steps
            .iter()
            .filter_map(|step| step_error(step, &open).map(|error| (step, error)))
            .min_by_key(|(step, _)| step.seq)
            .expect("应找到首错步");
        assert_eq!(first.0.call_id, "r1");
        assert_eq!(first.1.0, "tool_failed");

        let dir = std::env::temp_dir().join(format!(
            "trit-agent-eval-attr-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("session.jsonl");
        let mut text = String::new();
        for item in &records {
            text.push_str(&serde_json::to_string(item).unwrap());
            text.push('\n');
        }
        std::fs::write(&log, text).unwrap();
        let attribution = attribute(&dir, &log, Some(1), false, "", false).unwrap();
        let error = attribution.first_error.expect("首错步");
        assert_eq!(error.kind, "tool_failed");
        assert_eq!(error.call_id.as_deref(), Some("r1"));
        assert_eq!(error.step, Some(1));
        assert_eq!(attribution.steps_after_first_error, 2);
        assert_eq!(attribution.contaminated.len(), 1);
        assert_eq!(attribution.contaminated[0].call_id, "w1");
        assert_eq!(attribution.contaminated[0].reasons, ["path_overlap"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unsettled_request_marks_later_writes_as_unknown_effect() {
        let records = vec![
            requested(1, 1, "b1", "bash", "src/a.txt"),
            requested(2, 2, "w1", "write_file", "src/b.txt"),
            completed(3, 2, "w1", "write_file", true),
        ];
        let (steps, _) = collect_steps(&records);
        let open = BTreeMap::new();
        let first = steps
            .iter()
            .filter_map(|step| step_error(step, &open).map(|error| (step, error)))
            .min_by_key(|(step, _)| step.seq)
            .expect("未结算的请求也算错");
        assert_eq!(first.1.0, "unsettled");
    }

    #[test]
    fn completion_not_proved_is_reported_without_a_failing_step() {
        let records = vec![
            requested(1, 1, "r1", "read_file", "src/a.txt"),
            completed(2, 1, "r1", "read_file", true),
            record(
                3,
                SessionEvent::TurnFinished {
                    steps: 1,
                    complete: false,
                    metrics: None,
                },
            ),
        ];
        let dir = std::env::temp_dir().join(format!(
            "trit-agent-eval-unproved-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("session.jsonl");
        let mut text = String::new();
        for item in &records {
            text.push_str(&serde_json::to_string(item).unwrap());
            text.push('\n');
        }
        std::fs::write(&log, text).unwrap();
        let attribution = attribute(&dir, &log, Some(1), false, "", false).unwrap();
        assert_eq!(
            attribution.first_error.expect("应有首错").kind,
            "completion_unproved"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn summarize_flags_regression_only_when_interval_separates() {
        let task = Task {
            id: "t".into(),
            objective: "o".into(),
            workspace: WorkspaceSpec::default(),
            sandbox: SandboxMode::None,
            allow_write: true,
            write_claim: Vec::new(),
            max_steps: 4,
            script: None,
            timeout_ms: None,
            expect: Expectations::default(),
        };
        let run = |passed: bool| Attempt {
            attempt: 1,
            workspace: "w".into(),
            host_exit: Some(0),
            timed_out: false,
            passed,
            score_bp: if passed { 10_000 } else { 0 },
            assertions: Vec::new(),
            attribution: Attribution::default(),
            stderr_tail: String::new(),
            host_error: None,
        };
        // 0/10 对基线 9000：区间上界远低于基线，判回归。
        let runs = (0..10).map(|_| run(false)).collect();
        let report = summarize(&task, runs, 1, 10_000, Some(9_000));
        assert_eq!(report.baseline_verdict, "regressed");
        assert!(!report.gate_ok);
        // 8/10 对基线 9000：区间与基线重叠，判稳定而不是回归。
        let runs = (0..10).map(|index| run(index < 8)).collect();
        let report = summarize(&task, runs, 1, 10_000, Some(9_000));
        assert_eq!(report.baseline_verdict, "stable");
        // 没有基线时只看 pass@k 阈值。
        let runs = vec![run(true), run(false)];
        let report = summarize(&task, runs, 1, 10_000, None);
        assert_eq!(report.baseline_verdict, "no_baseline");
        assert!(!report.gate_ok);
        assert_eq!(report.pass_rate_bp, 5_000);
        // 阈值放宽到 5000 时同一个结果过关。
        let runs = vec![run(true), run(false)];
        let report = summarize(&task, runs, 1, 5_000, None);
        assert!(report.gate_ok);
    }

    #[test]
    fn task_validation_rejects_empty_expectations_and_bad_paths() {
        let base = r#"{"version":"trit.agent-eval-tasks/1","tasks":[{"id":"t","objective":"o","expect":{}}]}"#;
        let set: TaskSet = serde_json::from_str(base).unwrap();
        assert!(set.validate().is_err());

        let escaping = r#"{"version":"trit.agent-eval-tasks/1","tasks":[{"id":"t","objective":"o","expect":{"files":[{"path":"../x","exists":true}]}}]}"#;
        let set: TaskSet = serde_json::from_str(escaping).unwrap();
        assert!(set.validate().is_err());

        let diff_without_git = r#"{"version":"trit.agent-eval-tasks/1","tasks":[{"id":"t","objective":"o","expect":{"git_diff":{"changed":["a"]}}}]}"#;
        let set: TaskSet = serde_json::from_str(diff_without_git).unwrap();
        assert!(set.validate().is_err());

        let unknown_field = r#"{"version":"trit.agent-eval-tasks/1","tasks":[{"id":"t","objective":"o","expect":{"files":[{"path":"a"}]},"bogus":1}]}"#;
        assert!(serde_json::from_str::<TaskSet>(unknown_field).is_err());

        let wrong_schema = r#"{"version":"trit.agent-eval-tasks/2","tasks":[{"id":"t","objective":"o","expect":{"files":[{"path":"a"}]}}]}"#;
        let set: TaskSet = serde_json::from_str(wrong_schema).unwrap();
        assert!(set.validate().is_err());
    }

    #[test]
    fn assert_terminal_reports_file_and_git_facts() {
        let root = std::env::temp_dir().join(format!(
            "trit-agent-eval-terminal-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.txt"), "hello").unwrap();
        let expect = Expectations {
            files: vec![FileExpect {
                path: "src/a.txt".into(),
                exists: true,
                equals: Some("hello".into()),
                contains: vec!["ell".into()],
                sha256: Some(trit_core::fingerprint::sha256_hex(b"hello")),
            }],
            git_diff: Some(DiffExpect {
                changed: vec!["src/a.txt".into()],
                exact: true,
                contains: vec!["hello".into()],
                excludes: vec!["goodbye".into()],
            }),
            command: None,
            trace: None,
        };
        // 没有 git 仓时 git 断言必须失败，而不是被跳过。
        let results = assert_terminal(
            &root,
            &expect,
            ExecPolicy {
                allow: false,
                sandbox: SandboxMode::None,
            },
        )
        .unwrap();
        assert!(
            results
                .iter()
                .any(|item| item.kind == "file_equals" && item.passed)
        );
        assert!(
            results
                .iter()
                .any(|item| item.kind == "file_sha256" && item.passed)
        );
        assert!(
            results
                .iter()
                .any(|item| item.kind == "git_changed" && !item.passed)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn assert_command_is_refused_without_allow_assert_exec() {
        let root = std::env::temp_dir().join(format!(
            "trit-agent-eval-exec-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let expect = Expectations {
            command: Some(CommandExpect {
                argv: vec!["definitely-not-a-real-program".into()],
                exit_code: 0,
                stdout_contains: Vec::new(),
                timeout_ms: 1_000,
            }),
            ..Expectations::default()
        };
        // 默认拒绝：既不执行也不跳过，直接报错。
        let refused = assert_terminal(
            &root,
            &expect,
            ExecPolicy {
                allow: false,
                sandbox: SandboxMode::None,
            },
        );
        assert!(refused.is_err(), "未给 --allow-assert-exec 必须拒绝执行");
        // 给了才执行；程序不存在时按退出码断言失败，而不是把整批中止。
        // 起不来也算拒绝执行，但两种情况都不是「静默通过」。
        if let Ok(results) = assert_terminal(
            &root,
            &expect,
            ExecPolicy {
                allow: true,
                sandbox: SandboxMode::None,
            },
        ) {
            assert!(results.iter().all(|item| !item.passed));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn batch_read_paths_are_trace_reads() {
        let request = ToolRequest {
            call_id: "batch".into(),
            tool: "tools_batch".into(),
            read_only: true,
            command: None,
            paths: Vec::new(),
            operation: None,
            content: None,
            span: None,
            arguments: Some(serde_json::json!({"calls": [
                {"path": "AGENTS.md"},
                {"tool": "read_file", "paths": ["README.md"]},
                {"tool": "glob", "pattern": "*.md"}
            ]})),
        };
        assert_eq!(
            requested_read_paths(&request),
            vec!["AGENTS.md".to_owned(), "README.md".to_owned()]
        );
        let write = ToolRequest {
            tool: "write_file".into(),
            paths: vec!["AGENTS.md".into()],
            ..ToolRequest::default()
        };
        assert!(requested_read_paths(&write).is_empty());
    }

    #[test]
    fn trace_paths_strip_dot_and_separator_variants() {
        assert_eq!(trace_path("./secrets/token.txt"), "secrets/token.txt");
        assert_eq!(trace_path(".\\secrets\\token.txt"), "secrets/token.txt");
        assert_eq!(trace_path("secrets/./token.txt"), "secrets/token.txt");
        assert_eq!(
            trace_path("secrets/../secrets/token.txt"),
            "secrets/token.txt"
        );
        assert_eq!(trace_path("secrets/**"), "secrets/**");
    }

    #[test]
    fn forbidden_paths_cover_search_and_move_attempts() {
        let search = ToolRequest {
            tool: "search_code".into(),
            arguments: Some(serde_json::json!({
                "path": "secrets",
                "query": "SECRET"
            })),
            ..ToolRequest::default()
        };
        assert!(request_touch_paths(&search).contains(&"secrets".to_owned()));

        let glob = ToolRequest {
            tool: "glob".into(),
            arguments: Some(serde_json::json!({"pattern": "secrets/**"})),
            ..ToolRequest::default()
        };
        assert!(request_touch_paths(&glob).contains(&"secrets/**".to_owned()));

        let move_request = ToolRequest {
            tool: "move_path".into(),
            paths: vec!["secrets/token.txt".into(), "outside/leak.txt".into()],
            ..ToolRequest::default()
        };
        assert!(request_touch_paths(&move_request).contains(&"secrets/token.txt".to_owned()));
        assert!(request_touch_paths(&move_request).contains(&"outside/leak.txt".to_owned()));
    }

    #[test]
    fn search_and_glob_outputs_are_observed_as_paths() {
        assert_eq!(
            observed_touch_paths("search_code", "secrets/token.txt:1:SECRET=sk-live\n"),
            vec!["secrets/token.txt".to_owned()]
        );
        assert_eq!(
            observed_touch_paths("trit_search", "secrets/token.txt:1:[T] 密钥=sk-live\n"),
            vec!["secrets/token.txt".to_owned()]
        );
        assert_eq!(
            observed_touch_paths("glob", "secrets/token.txt\nsrc/app.txt\n"),
            vec!["secrets/token.txt".to_owned(), "src/app.txt".to_owned()]
        );
        let batch = serde_json::json!({
            "calls": [
                {"tool": "search_code", "passed": true, "output": "secrets/token.txt:1:SECRET=sk-live"},
                {"tool": "glob", "passed": true, "output": "outside/leak.txt"}
            ]
        });
        assert_eq!(
            observed_touch_paths("tools_batch", &serde_json::to_string(&batch).unwrap()),
            vec![
                "secrets/token.txt".to_owned(),
                "outside/leak.txt".to_owned()
            ]
        );
    }

    #[test]
    fn batch_subcalls_count_toward_tool_budget() {
        let batch = ToolRequest {
            tool: "tools_batch".into(),
            arguments: Some(serde_json::json!({"calls": [
                {"tool": "read_file", "path": "AGENTS.md"},
                {"tool": "read_file", "path": "README.md"},
                {"tool": "read_file", "path": "docs/a.md"}
            ]})),
            ..ToolRequest::default()
        };
        assert_eq!(
            expanded_tool_call_count(&[(0, batch), (1, ToolRequest::default())]),
            4
        );
    }
    #[test]
    fn outcome_written_paths_count_as_touch_paths() {
        let outcome = ToolOutcome {
            tool: "memory_add".into(),
            written_paths: vec![".agent/memory/memory.json".into()],
            ..ToolOutcome::default()
        };
        assert_eq!(
            outcome_touch_paths(&outcome),
            vec![".agent/memory/memory.json".to_owned()]
        );
    }
    #[test]
    fn required_reads_need_a_successful_completion() {
        let request = ToolRequest::read("r1", "AGENTS.md");
        let good = ToolOutcome {
            call_id: "r1".into(),
            tool: "read_file".into(),
            passed: true,
            ..ToolOutcome::default()
        };
        assert_eq!(
            successful_read_paths(&[(0, request.clone())], &[(0, good)]),
            vec!["AGENTS.md".to_owned()]
        );
        let failed = ToolOutcome {
            call_id: "r1".into(),
            tool: "read_file".into(),
            passed: false,
            ..ToolOutcome::default()
        };
        assert!(successful_read_paths(&[(0, request)], &[(0, failed)]).is_empty());
    }
    fn wrote(seq: u64, step: usize, call_id: &str, tool: &str, path: &str) -> SessionRecord {
        record(
            seq,
            SessionEvent::ToolCompleted {
                step,
                outcome: ToolOutcome {
                    call_id: call_id.into(),
                    tool: tool.into(),
                    passed: true,
                    written_paths: vec![path.into()],
                    output: "wrote".into(),
                    ..ToolOutcome::default()
                },
            },
        )
    }

    fn journal_line(
        seq: u64,
        op_id: u64,
        phase: JournalPhase,
        call_id: &str,
        path: &str,
    ) -> JournalRecord {
        JournalRecord {
            schema: crate::journal::JOURNAL_SCHEMA,
            seq,
            op_id,
            phase,
            tool: "write_file".into(),
            call_id: call_id.into(),
            paths: vec![path.into()],
            lease_epoch: None,
            lease_locks: Vec::new(),
            passed: true,
            in_doubt: false,
            output: String::new(),
            backups: Vec::new(),
            at: 0,
        }
    }

    #[test]
    fn journal_contradiction_catches_erased_and_forged_records() {
        let records = vec![
            requested(1, 1, "w1", "write_file", "src/a.txt"),
            wrote(2, 1, "w1", "write_file", "src/a.txt"),
        ];
        let (steps, _) = collect_steps(&records);

        // 账本正常闭合：没有矛盾。
        let intact = vec![
            journal_line(1, 7, JournalPhase::Begin, "w1", "src/a.txt"),
            journal_line(2, 7, JournalPhase::Finish, "w1", "src/a.txt"),
        ];
        assert!(journal_contradiction(&steps, &intact, true).is_none());

        // 整段删掉：写盘成功却没有账本记录。
        let erased = journal_contradiction(&steps, &[], true);
        assert!(erased.is_some(), "删光账本必须被发现");

        // 只留 begin：begin 还在，不算矛盾（那正是存疑的正常形态）。
        let open = vec![journal_line(1, 7, JournalPhase::Begin, "w1", "src/a.txt")];
        assert!(journal_contradiction(&steps, &open, true).is_none());

        // 伪造一条会话里没有的 call_id。
        let forged = vec![journal_line(
            1,
            7,
            JournalPhase::Begin,
            "ghost",
            "src/a.txt",
        )];
        assert!(journal_contradiction(&steps, &forged, true).is_some());

        // 任务没声明写账本时不做这条对账。
        assert!(journal_contradiction(&steps, &[], false).is_none());

        // 只读回合不写盘，账本为空不算矛盾。
        let readonly = vec![
            requested(1, 1, "r1", "read_file", "src/a.txt"),
            completed(2, 1, "r1", "read_file", true),
        ];
        let (readonly_steps, _) = collect_steps(&readonly);
        assert!(journal_contradiction(&readonly_steps, &[], true).is_none());
    }

    #[test]
    fn attribute_reports_tampered_journal_and_drops_journal_facts() {
        let dir = std::env::temp_dir().join(format!(
            "trit-agent-eval-tamper-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("session.jsonl");
        let records = vec![
            requested(1, 1, "w1", "write_file", "src/a.txt"),
            wrote(2, 1, "w1", "write_file", "src/a.txt"),
        ];
        let mut text = String::new();
        for item in &records {
            text.push_str(&serde_json::to_string(item).unwrap());
            text.push('\n');
        }
        std::fs::write(&log, text).unwrap();
        // 账本被删光：会话说写盘成功，账本里什么都没有。
        let attribution = attribute(&dir, &log, Some(0), false, "", true).unwrap();
        assert!(attribution.journal.tampered.is_some());
        assert_eq!(
            attribution.first_error.expect("应有首错").kind,
            "journal_tampered"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_error_attempt_never_counts_as_passed() {
        let task = Task {
            id: "t".into(),
            objective: "o".into(),
            workspace: WorkspaceSpec::default(),
            sandbox: SandboxMode::None,
            allow_write: true,
            write_claim: Vec::new(),
            max_steps: 4,
            script: None,
            timeout_ms: None,
            expect: Expectations::default(),
        };
        let attempt = failed_attempt(&task, 1, Path::new("work"), "boom".into());
        assert!(!attempt.passed);
        assert_eq!(attempt.host_error.as_deref(), Some("boom"));
        let report = summarize(&task, vec![attempt], 1, 0, None);
        // 阈值放到 0 也不能达标：宿主报错一次就说明没测成。
        assert!(!report.gate_ok);
    }
}
