//! 权限策略与 write claim（B7.4 首版）。
//!
//! 这里是可组合的 `ToolExecutor` 包装器：默认不改变 `LocalTools` 的行为。
//! 宿主显式套上 `PermissionGate` / `ClaimingTools` 后才启用逐调用权限和路径 claim。

use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use globset::{GlobBuilder, GlobMatcher};
use serde::{Deserialize, Serialize};

use crate::journal::MutationJournal;
use crate::lease::OperationLease;
use crate::{AgentError, ToolExecutor, ToolOutcome, ToolRequest};

/// 带取消令牌的审批等待按此粒度轮询取消标志。
const APPROVAL_CANCEL_POLL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// 写入/命令默认请求审批；没有 approver 时 fail-closed。
    #[default]
    Ask,
    /// 普通写入/命令自动放行；显式 deny / ask 规则仍然生效。
    Auto,
    /// 跳过普通审批；显式 deny / ask 规则仍然生效。
    Yolo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecision {
    Allow,
    Ask,
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRule {
    /// 工具名；`*` 匹配全部。
    pub tool: String,
    /// 可选精确 subject：bash 用 command，文件工具用第一个 path。
    #[serde(default)]
    pub subject: Option<String>,
    pub decision: PermissionDecision,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionPolicy {
    pub mode: PermissionMode,
    #[serde(default)]
    pub rules: Vec<PermissionRule>,
}

impl PermissionPolicy {
    pub fn new(mode: PermissionMode) -> Self {
        Self {
            mode,
            rules: Vec::new(),
        }
    }

    pub fn with_rule(mut self, rule: PermissionRule) -> Self {
        self.rules.push(rule);
        self
    }

    pub fn decide(&self, request: &ToolRequest) -> PermissionDecision {
        let subject = request
            .command
            .as_deref()
            .or_else(|| request.paths.first().map(String::as_str))
            .map(normalize_subject);
        let matches = |rule: &PermissionRule| {
            (rule.tool == "*" || rule.tool == request.tool)
                && rule
                    .subject
                    .as_deref()
                    .is_none_or(|expected| Some(normalize_subject(expected)) == subject)
        };
        // deny 永远优先于 allow/模式回退。
        for decision in [
            PermissionDecision::Deny,
            PermissionDecision::Ask,
            PermissionDecision::Allow,
        ] {
            if self
                .rules
                .iter()
                .any(|rule| rule.decision == decision && matches(rule))
            {
                return decision;
            }
        }
        // `read_only` 必须是宿主可信元数据；shell 命令的只读属性无法证明，
        // 也绝不允许由模型参数自报，因此 bash 永远不享受只读快路径。
        if request.read_only && request.tool != "bash" {
            return PermissionDecision::Allow;
        }
        match self.mode {
            PermissionMode::Ask => PermissionDecision::Ask,
            PermissionMode::Auto | PermissionMode::Yolo => PermissionDecision::Allow,
        }
    }
}

pub trait PermissionApprover {
    fn approve(&mut self, request: &ToolRequest) -> Result<bool, AgentError>;
}

/// 一条等待宿主应答的权限请求。
///
/// 字段是宿主渲染审批界面所需的最小事实集；审批方不应依赖模型自述。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingApproval {
    pub call_id: String,
    pub tool: String,
    pub command: Option<String>,
    pub paths: Vec<String>,
    pub read_only: bool,
}

/// 宿主侧通道端：应答线程用 `next_request()` 取请求，用 `answer(bool)` 回执。
///
/// 应答可以先于请求投递（预投递），但每个 `approve` 都会先发出请求，
/// 因此请求顺序不会被跳过。
pub struct ApprovalHost {
    requests: Receiver<PendingApproval>,
    decisions: Sender<bool>,
}

impl ApprovalHost {
    /// 阻塞取下一条待审批请求；approver 被释放后返回 `None`。
    pub fn next_request(&self) -> Option<PendingApproval> {
        self.requests.recv().ok()
    }

    /// 非阻塞取下一条请求，供宿主事件循环轮询。
    pub fn try_next_request(&self) -> Option<PendingApproval> {
        self.requests.try_recv().ok()
    }

    /// 为最早一条待审批请求回执；返回 `false` 表示 approver 已释放。
    pub fn answer(&self, allow: bool) -> bool {
        self.decisions.send(allow).is_ok()
    }
}

/// `PermissionApprover` 的通道实现：`approve` 把请求交给宿主线程并阻塞等待应答。
///
/// 超时按 `with_timeout` 的 `on_timeout` 收口，默认拒绝（fail-closed）；
/// 通道断开同样按拒绝处理，不会因为宿主退出而放行。
pub struct ChannelApprover {
    requests: Sender<PendingApproval>,
    decisions: Receiver<bool>,
    timeout: Option<Duration>,
    on_timeout: bool,
    cancel: Option<trit_orch::CancelToken>,
    poisoned: bool,
}

impl ChannelApprover {
    /// 创建一对 `(approver, host)`：approver 装进 `PermissionGate`，
    /// host 交给宿主的应答线程。
    pub fn new() -> (Self, ApprovalHost) {
        let (requests, request_rx) = mpsc::channel();
        let (decision_tx, decisions) = mpsc::channel();
        (
            Self {
                requests,
                decisions,
                timeout: None,
                on_timeout: false,
                cancel: None,
                poisoned: false,
            },
            ApprovalHost {
                requests: request_rx,
                decisions: decision_tx,
            },
        )
    }

    /// 设置等待上限；超时回 `on_timeout`（调用方应默认传 `false`）。
    pub fn with_timeout(mut self, timeout: Duration, on_timeout: bool) -> Self {
        self.timeout = Some(timeout);
        self.on_timeout = on_timeout;
        self
    }

    /// 当前配置的等待上限；`None` 表示一直等到应答或通道断开。
    pub fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    /// 让审批等待响应回合取消：等待期间命中取消立即返回 `AgentError::Cancelled`。
    ///
    /// 取消后 approver 进入终止态，后续 `approve` 一律返回取消——迟到的应答不会
    /// 被下一个请求误用。
    pub fn with_cancel(mut self, cancel: trit_orch::CancelToken) -> Self {
        self.cancel = Some(cancel);
        self
    }
}

impl PermissionApprover for ChannelApprover {
    fn approve(&mut self, request: &ToolRequest) -> Result<bool, AgentError> {
        if self.poisoned {
            return Err(AgentError::Cancelled);
        }
        let pending = PendingApproval {
            call_id: request.call_id.clone(),
            tool: request.tool.clone(),
            command: request.command.clone(),
            paths: request.paths.clone(),
            read_only: request.read_only,
        };
        // 先发请求再等应答：即使宿主提前回执，请求也不会被跳过。
        if self.requests.send(pending).is_err() {
            return Ok(false);
        }

        let Some(cancel) = self.cancel.clone() else {
            let allow = match self.timeout {
                Some(timeout) => match self.decisions.recv_timeout(timeout) {
                    Ok(allow) => allow,
                    Err(RecvTimeoutError::Timeout) => self.on_timeout,
                    Err(RecvTimeoutError::Disconnected) => false,
                },
                None => self.decisions.recv().unwrap_or(false),
            };
            return Ok(allow);
        };

        // 有取消令牌：按固定粒度切片等待，取消命中直接收口；总超时仍按 deadline 计。
        let deadline = self.timeout.map(|timeout| Instant::now() + timeout);
        loop {
            if cancel.is_cancelled() {
                self.poisoned = true;
                return Err(AgentError::Cancelled);
            }
            let slice = match deadline {
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Ok(self.on_timeout);
                    }
                    remaining.min(APPROVAL_CANCEL_POLL)
                }
                None => APPROVAL_CANCEL_POLL,
            };
            match self.decisions.recv_timeout(slice) {
                Ok(allow) => {
                    // 取消与应答同时到达时以取消为准，避免先把工具放出去。
                    if cancel.is_cancelled() {
                        self.poisoned = true;
                        return Err(AgentError::Cancelled);
                    }
                    return Ok(allow);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(false),
            }
        }
    }
}

/// 逐调用权限包装器；`Ask` 没有 approver 或 approver 拒绝时返回 blocked 回执。
pub struct PermissionGate<T> {
    inner: T,
    policy: PermissionPolicy,
    approver: Option<Box<dyn PermissionApprover>>,
}

impl<T> PermissionGate<T> {
    pub fn new(inner: T, policy: PermissionPolicy) -> Self {
        Self {
            inner,
            policy,
            approver: None,
        }
    }

    pub fn with_approver(mut self, approver: impl PermissionApprover + 'static) -> Self {
        self.approver = Some(Box::new(approver));
        self
    }

    pub fn policy(&self) -> &PermissionPolicy {
        &self.policy
    }

    pub fn set_policy(&mut self, policy: PermissionPolicy) {
        self.policy = policy;
    }

    pub fn inner(&self) -> &T {
        &self.inner
    }

    pub fn inner_mut(&mut self) -> &mut T {
        &mut self.inner
    }
}

impl<T: ToolExecutor> ToolExecutor for PermissionGate<T> {
    fn execute(&mut self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        match self.policy.decide(request) {
            PermissionDecision::Allow => self.inner.execute(request),
            PermissionDecision::Deny => Ok(blocked(request, "permission denied by policy")),
            PermissionDecision::Ask => {
                let approval = match self.approver.as_mut() {
                    Some(approver) => Some(approver.approve(request)?),
                    None => None,
                };
                match approval {
                    Some(true) => self.inner.execute(request),
                    Some(false) => Ok(blocked(request, "permission request rejected")),
                    None => Ok(blocked(
                        request,
                        "approval required; no interactive approver",
                    )),
                }
            }
        }
    }

    fn begin_turn(&mut self, turn: usize, objective: &str) -> Result<(), AgentError> {
        self.inner.begin_turn(turn, objective)
    }

    fn end_turn(&mut self, complete: bool) -> Result<(), AgentError> {
        self.inner.end_turn(complete)
    }
}

/// 任务级写入范围：已声明路径（文件/子树）或 glob 模式。
#[derive(Debug, Clone)]
pub struct WriteClaim {
    root: PathBuf,
    allowed: Vec<PathBuf>,
    patterns: Vec<GlobMatcher>,
}

impl WriteClaim {
    pub fn new(root: impl Into<PathBuf>, paths: Vec<PathBuf>) -> Result<Self, AgentError> {
        let root = std::fs::canonicalize(root.into())
            .map_err(|error| AgentError::Io(format!("write claim root: {error}")))?;
        let mut allowed = Vec::with_capacity(paths.len());
        let mut patterns = Vec::new();
        for path in paths {
            let text = path.to_string_lossy().replace('\\', "/");
            if has_glob(&text) {
                let normalized = normalize_relative(&text)?;
                let matcher = GlobBuilder::new(&normalized)
                    // `*` 不跨目录，跨目录必须显式 `**`。
                    .literal_separator(true)
                    .case_insensitive(cfg!(windows))
                    .build()
                    .map_err(|error| {
                        AgentError::Tool(format!("write claim glob {text:?}: {error}"))
                    })?
                    .compile_matcher();
                patterns.push(matcher);
                continue;
            }
            let absolute = if path.is_absolute() {
                path
            } else {
                root.join(path)
            };
            let absolute = normalize_absolute(&absolute);
            if !absolute.starts_with(&root) {
                return Err(AgentError::Tool(format!(
                    "write claim path escapes root: {}",
                    absolute.display()
                )));
            }
            allowed.push(absolute);
        }
        allowed.sort();
        allowed.dedup();
        Ok(Self {
            root,
            allowed,
            patterns,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn allowed(&self) -> &[PathBuf] {
        &self.allowed
    }

    /// 声明的 glob 模式数（字面路径不计入）。
    pub fn pattern_count(&self) -> usize {
        self.patterns.len()
    }

    pub fn allows_path(&self, raw: &str) -> bool {
        if raw.trim().is_empty() {
            return false;
        }
        let path = self.root.join(raw);
        let path = normalize_absolute(&path);
        if !path.starts_with(&self.root) {
            return false;
        }
        if self.allowed.iter().any(|allowed| path.starts_with(allowed)) {
            return true;
        }
        let Ok(relative) = path.strip_prefix(&self.root) else {
            return false;
        };
        let relative = relative.to_string_lossy().replace('\\', "/");
        self.patterns
            .iter()
            .any(|pattern| pattern.is_match(&relative))
    }

    pub fn allows_request(&self, request: &ToolRequest) -> bool {
        // shell 无法从命令文本证明路径范围；claim 存在时 fail-closed。
        // 这条判断必须在 read_only 快路径之前，否则模型自报 read_only 就能绕过 claim。
        if request.tool == "bash" {
            let Some(command) = request.command.as_deref() else {
                return false;
            };
            // 文本判据必须先把「路径可被 shell 改写」的语法挡掉：变量/命令替换、
            // 命令串联、通配与子 shell 都能让字面目标与真实目标不一致。
            if !shell_text_is_statically_bounded(command) {
                return false;
            }
            // 能提取到写入目标时，要求全部落在 claim 内；提取不到仍 fail closed。
            let targets = crate::tech_stack::shell_write_targets(command);
            return !targets.is_empty() && targets.iter().all(|path| self.allows_path(path));
        }
        // browser 的 screenshot 会写宿主文件；路径在 arguments.path 里，不能走
        // read_only 快路径，也不能只看 request.paths。
        if request.tool == "browser" {
            let action = request
                .arguments
                .as_ref()
                .and_then(|args| args.get("action"))
                .and_then(|value| value.as_str())
                .unwrap_or("open");
            if action == "screenshot" {
                let raw = request
                    .arguments
                    .as_ref()
                    .and_then(|args| args.get("path"))
                    .and_then(|value| value.as_str())
                    .unwrap_or("screenshot.png");
                return self.allows_path(raw);
            }
            return true;
        }
        if request.read_only {
            return true;
        }
        match request.tool.as_str() {
            "write_file" => {
                !request.paths.is_empty() && request.paths.iter().all(|path| self.allows_path(path))
            }
            // move 的两端都必须被 claim 覆盖：源可读、目标可写。
            "move_path" => {
                request.paths.len() == 2 && request.paths.iter().all(|path| self.allows_path(path))
            }
            // 下载器自己决定落盘路径，claim 看不到；claim 模式下 fail closed。
            "download" => false,
            _ => true,
        }
    }
}

/// 工具名白名单：只放行 `allowed` 里列出的工具，其余调用直接失败并留下回执。
///
/// 用于 `SubagentProfile.tools` 的执行侧强制：白名单不能只停留在元数据。
pub struct ToolWhitelist<T> {
    inner: T,
    allowed: Vec<String>,
}

impl<T> ToolWhitelist<T> {
    pub fn new(inner: T, allowed: Vec<String>) -> Self {
        Self { inner, allowed }
    }

    pub fn allowed(&self) -> &[String] {
        &self.allowed
    }

    pub fn into_inner(self) -> T {
        self.inner
    }
}

impl<T: ToolExecutor> ToolExecutor for ToolWhitelist<T> {
    fn execute(&mut self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        if !self.allowed.iter().any(|tool| tool == &request.tool) {
            return Ok(ToolOutcome {
                call_id: request.call_id.clone(),
                tool: request.tool.clone(),
                passed: false,
                output: format!("tool {} is not allowed by this profile", request.tool),
                ..ToolOutcome::default()
            });
        }
        self.inner.execute(request)
    }

    fn begin_turn(&mut self, turn: usize, objective: &str) -> Result<(), AgentError> {
        self.inner.begin_turn(turn, objective)
    }

    fn end_turn(&mut self, complete: bool) -> Result<(), AgentError> {
        self.inner.end_turn(complete)
    }
}

pub struct ClaimingTools<T> {
    inner: T,
    claim: WriteClaim,
    lease: Option<OperationLease>,
    journal: Option<MutationJournal>,
}

/// 写入守卫：路径 claim + 可选跨进程租约 + 可选 mutation journal。
#[derive(Debug)]
pub struct WriteGuard {
    pub claim: WriteClaim,
    pub lease: Option<OperationLease>,
    pub journal: Option<MutationJournal>,
}

/// 把 guard 包到工具外层；没有 guard 时原样装箱。
pub fn wrap_claim<T: ToolExecutor + 'static>(
    tools: T,
    guard: Option<WriteGuard>,
) -> Box<dyn ToolExecutor> {
    match guard {
        Some(guard) => {
            let mut claiming = ClaimingTools::new(tools, guard.claim);
            if let Some(lease) = guard.lease {
                claiming = claiming.with_lease(lease);
            }
            if let Some(journal) = guard.journal {
                claiming = claiming.with_journal(journal);
            }
            Box::new(claiming)
        }
        None => Box::new(tools),
    }
}

impl<T> ClaimingTools<T> {
    pub fn new(inner: T, claim: WriteClaim) -> Self {
        Self {
            inner,
            claim,
            lease: None,
            journal: None,
        }
    }

    /// 绑定跨进程写租约：每次非只读调用前校验 fencing token，失效即 fail-closed。
    pub fn with_lease(mut self, lease: OperationLease) -> Self {
        self.lease = Some(lease);
        self
    }

    /// 绑定 mutation journal：每次非只读调用前后各追加一条记录。
    pub fn with_journal(mut self, journal: MutationJournal) -> Self {
        self.journal = Some(journal);
        self
    }

    pub fn lease(&self) -> Option<&OperationLease> {
        self.lease.as_ref()
    }

    pub fn journal(&self) -> Option<&MutationJournal> {
        self.journal.as_ref()
    }

    pub fn claim(&self) -> &WriteClaim {
        &self.claim
    }

    pub fn inner(&self) -> &T {
        &self.inner
    }

    pub fn inner_mut(&mut self) -> &mut T {
        &mut self.inner
    }
}

impl<T: ToolExecutor> ToolExecutor for ClaimingTools<T> {
    fn execute(&mut self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        let may_write = request_may_write(request);
        if may_write
            && let Some(lease) = self.lease.as_ref()
            && !lease.check()
        {
            return Ok(blocked(request, "write lease is no longer valid"));
        }
        if !self.claim.allows_request(request) {
            return Ok(blocked(
                request,
                "write claim does not allow this path or shell command",
            ));
        }
        let entry = if !may_write {
            None
        } else {
            match self.journal.as_mut() {
                Some(journal) => {
                    let epoch = self.lease.as_ref().map(|lease| lease.epoch());
                    let locks = self
                        .lease
                        .as_ref()
                        .map(|lease| lease_lock_strings(lease, self.claim.root()))
                        .unwrap_or_default();
                    Some(
                        journal
                            .record_begin_with_lease(request, epoch, &locks)
                            .map_err(|error| AgentError::Io(format!("write journal: {error}")))?,
                    )
                }
                None => None,
            }
        };
        match self.inner.execute(request) {
            Ok(outcome) => {
                if let (Some(journal), Some(entry)) = (self.journal.as_mut(), entry) {
                    journal
                        .record_finish(entry, &outcome)
                        .map_err(|error| AgentError::Io(format!("write journal: {error}")))?;
                }
                Ok(outcome)
            }
            Err(error) => {
                if let (Some(journal), Some(entry)) = (self.journal.as_mut(), entry) {
                    let _ = journal.record_error(entry, request, &error.to_string());
                }
                Err(error)
            }
        }
    }

    fn begin_turn(&mut self, turn: usize, objective: &str) -> Result<(), AgentError> {
        self.inner.begin_turn(turn, objective)
    }

    fn end_turn(&mut self, complete: bool) -> Result<(), AgentError> {
        self.inner.end_turn(complete)
    }
}

/// 可能写盘或产生外部副作用的工具。
///
/// lease / journal 的开关必须由宿主工具表决定，不能用模型可控的 `read_only`：
/// 将来出现「只读但写盘」的工具时，`read_only` 会让它静默跳过租约检查。
fn request_may_write(request: &ToolRequest) -> bool {
    matches!(
        request.tool.as_str(),
        "write_file" | "move_path" | "bash" | "browser" | "download" | "context_add"
    )
}

fn blocked(request: &ToolRequest, reason: &str) -> ToolOutcome {
    ToolOutcome {
        call_id: request.call_id.clone(),
        tool: request.tool.clone(),
        command: request.command.clone(),
        passed: false,
        assertions: 0,
        written_paths: Vec::new(),
        in_doubt: false,
        output: format!("blocked: {reason}"),
    }
}

/// 把租约锁文件转成 workspace 相对路径，供 journal 记录与恢复重放。
fn lease_lock_strings(lease: &OperationLease, root: &Path) -> Vec<String> {
    lease
        .lock_paths()
        .into_iter()
        .map(|path| match path.strip_prefix(root) {
            Ok(relative) => relative.to_string_lossy().replace('\\', "/"),
            Err(_) => path.to_string_lossy().replace('\\', "/"),
        })
        .collect()
}

fn normalize_absolute(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

fn has_glob(text: &str) -> bool {
    text.contains(['*', '?', '['])
}

/// 把命令/路径归一化成规则比较键：折叠空白、去掉每个 token 的 `./` 前缀。
///
/// 规则按下发文本精确比较时，`rm  -rf build`、`rm -rf ./build` 这类等价变体
/// 会漏过 deny；归一化让它们命中同一条规则。
fn normalize_subject(text: &str) -> String {
    text.split_whitespace()
        .map(|token| token.strip_prefix("./").unwrap_or(token))
        .collect::<Vec<_>>()
        .join(" ")
}

/// shell 命令文本是否只由「字面 token + 简单重定向」构成。
///
/// 只要出现能让字面路径与真实路径不一致的语法（变量/命令替换、命令串联、
/// 通配、子 shell、Windows 的 `%VAR%`），claim 就无法静态判定写入范围，
/// 必须 fail closed。这里宁可误拒：claim 模式下的 shell 不是通用执行通道。
fn shell_text_is_statically_bounded(command: &str) -> bool {
    const FORBIDDEN: &[char] = &[
        '$', '`', '~', '*', '?', '[', ']', '{', '}', ';', '&', '|', '(', ')', '\n', '\r', '\\',
        '!', '%', '^', '@', '#',
    ];
    if command.chars().any(|ch| FORBIDDEN.contains(&ch)) {
        return false;
    }
    // 二级解释器把真正的写入藏进字符串里，静态提取看不到。
    let tokens: Vec<&str> = command.split_whitespace().collect();
    !tokens.iter().any(|token| {
        matches!(
            *token,
            "sh" | "bash"
                | "zsh"
                | "fish"
                | "cmd"
                | "powershell"
                | "pwsh"
                | "eval"
                | "exec"
                | "xargs"
                | "nohup"
                | "env"
                | "sudo"
                | "su"
                | "find"
        )
    })
}

/// 把 glob 模式折成 workspace 相对、`/` 分隔的形式；拒绝绝对路径与 `..` 逃逸。
fn normalize_relative(raw: &str) -> Result<String, AgentError> {
    let mut parts: Vec<String> = Vec::new();
    for component in Path::new(raw).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if parts.pop().is_none() {
                    return Err(AgentError::Tool(format!(
                        "write claim pattern escapes root: {raw}"
                    )));
                }
            }
            Component::Normal(part) => parts.push(part.to_string_lossy().to_string()),
            _ => {
                return Err(AgentError::Tool(format!(
                    "write claim pattern must be workspace relative: {raw}"
                )));
            }
        }
    }
    if parts.is_empty() {
        return Err(AgentError::Tool(format!(
            "write claim pattern must name a file: {raw}"
        )));
    }
    Ok(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct FakeTools {
        calls: usize,
    }

    impl FakeTools {
        fn new() -> Self {
            Self { calls: 0 }
        }
    }

    impl ToolExecutor for FakeTools {
        fn execute(&mut self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
            self.calls += 1;
            Ok(ToolOutcome {
                call_id: request.call_id.clone(),
                tool: request.tool.clone(),
                command: request.command.clone(),
                passed: true,
                assertions: 0,
                written_paths: request.paths.clone(),
                in_doubt: false,
                output: "ok".into(),
            })
        }
    }

    struct Approve(bool);

    impl PermissionApprover for Approve {
        fn approve(&mut self, _request: &ToolRequest) -> Result<bool, AgentError> {
            Ok(self.0)
        }
    }

    fn write_request() -> ToolRequest {
        ToolRequest::write("call-1", "write_file", "src/a.txt", "x")
    }

    #[test]
    fn browser_screenshot_path_must_be_in_claim() {
        let root = std::env::temp_dir().join(format!(
            "trit-perm-browser-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("allowed")).unwrap();
        let claim = WriteClaim::new(&root, vec![PathBuf::from("allowed")]).unwrap();
        let mut request = ToolRequest::write("call-browser", "browser", "ignored", "");
        request.read_only = true;
        request.arguments = Some(serde_json::json!({
            "action": "screenshot",
            "path": "allowed/shot.png"
        }));
        assert!(claim.allows_request(&request));
        request.arguments = Some(serde_json::json!({
            "action": "screenshot",
            "path": "../escape.png"
        }));
        assert!(!claim.allows_request(&request));
        request.arguments = Some(serde_json::json!({
            "action": "open",
            "url": "https://example.com"
        }));
        assert!(claim.allows_request(&request));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn deny_rule_beats_yolo_mode() {
        let policy = PermissionPolicy::new(PermissionMode::Yolo).with_rule(PermissionRule {
            tool: "bash".into(),
            subject: None,
            decision: PermissionDecision::Deny,
        });
        let mut gate = PermissionGate::new(FakeTools::new(), policy);
        let outcome = gate
            .execute(&ToolRequest::shell("call-1", "rm -rf build"))
            .unwrap();
        assert!(!outcome.passed);
        assert_eq!(gate.inner().calls, 0);
    }

    #[test]
    fn ask_without_approver_fails_closed() {
        let mut gate = PermissionGate::new(FakeTools::new(), PermissionPolicy::default());
        let outcome = gate.execute(&write_request()).unwrap();
        assert!(!outcome.passed);
        assert!(outcome.output.contains("no interactive approver"));
        assert_eq!(gate.inner().calls, 0);
    }

    #[test]
    fn ask_with_approver_allows_or_rejects() {
        let policy = PermissionPolicy::default();
        let mut allow =
            PermissionGate::new(FakeTools::new(), policy.clone()).with_approver(Approve(true));
        assert!(allow.execute(&write_request()).unwrap().passed);
        assert_eq!(allow.inner().calls, 1);

        let mut deny = PermissionGate::new(FakeTools::new(), policy).with_approver(Approve(false));
        assert!(!deny.execute(&write_request()).unwrap().passed);
        assert_eq!(deny.inner().calls, 0);
    }

    #[test]
    fn read_only_and_auto_writer_fallbacks() {
        let mut ask = PermissionGate::new(FakeTools::new(), PermissionPolicy::default());
        assert!(
            ask.execute(&ToolRequest::read("call-1", "src/a.txt"))
                .unwrap()
                .passed
        );

        let mut auto = PermissionGate::new(
            FakeTools::new(),
            PermissionPolicy::new(PermissionMode::Auto),
        );
        assert!(auto.execute(&write_request()).unwrap().passed);
        assert_eq!(auto.inner().calls, 1);
    }

    #[test]
    fn subject_deny_only_blocks_matching_command() {
        let policy = PermissionPolicy::new(PermissionMode::Yolo).with_rule(PermissionRule {
            tool: "bash".into(),
            subject: Some("rm -rf build".into()),
            decision: PermissionDecision::Deny,
        });
        let mut gate = PermissionGate::new(FakeTools::new(), policy);
        assert!(
            !gate
                .execute(&ToolRequest::shell("call-1", "rm -rf build"))
                .unwrap()
                .passed
        );
        assert!(
            gate.execute(&ToolRequest::shell("call-2", "cargo test"))
                .unwrap()
                .passed
        );
        assert_eq!(gate.inner().calls, 1);
    }

    #[test]
    fn explicit_ask_rule_survives_auto_mode() {
        let policy = PermissionPolicy::new(PermissionMode::Auto).with_rule(PermissionRule {
            tool: "write_file".into(),
            subject: None,
            decision: PermissionDecision::Ask,
        });
        let mut gate = PermissionGate::new(FakeTools::new(), policy);
        let outcome = gate.execute(&write_request()).unwrap();
        assert!(!outcome.passed);
        assert_eq!(gate.inner().calls, 0);
    }

    #[test]
    fn write_claim_limits_paths_and_shell() {
        let root = std::env::temp_dir().join(format!(
            "trit-claim-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        let claim = WriteClaim::new(&root, vec![PathBuf::from("src")]).unwrap();
        assert!(claim.allows_path("src/a.txt"));
        assert!(!claim.allows_path("other.txt"));
        assert!(!claim.allows_path("../escape.txt"));

        let mut tools = ClaimingTools::new(FakeTools::new(), claim);
        assert!(
            tools
                .execute(&ToolRequest::write(
                    "call-1",
                    "write_file",
                    "src/a.txt",
                    "x"
                ))
                .unwrap()
                .passed
        );
        assert!(
            !tools
                .execute(&ToolRequest::write(
                    "call-2",
                    "write_file",
                    "other.txt",
                    "x"
                ))
                .unwrap()
                .passed
        );
        assert!(
            !tools
                .execute(&ToolRequest::shell("call-3", "touch other.txt"))
                .unwrap()
                .passed
        );
        assert!(
            tools
                .execute(&ToolRequest::read("call-4", "src/a.txt"))
                .unwrap()
                .passed
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn read_only_shell_is_not_trusted_by_claim_or_gate() {
        let root = std::env::temp_dir().join(format!(
            "trit-claim-shell-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        let claim = WriteClaim::new(&root, vec![PathBuf::from("src")]).unwrap();

        let mut tools = ClaimingTools::new(FakeTools::new(), claim);
        let mut request = ToolRequest::shell("call-1", "echo pwn > hooks/pre-commit");
        request.read_only = true;
        let outcome = tools.execute(&request).unwrap();
        assert!(!outcome.passed, "{outcome:?}");
        assert_eq!(tools.inner().calls, 0, "shell must never reach the tool");

        let mut gate = PermissionGate::new(FakeTools::new(), PermissionPolicy::default());
        let mut request = ToolRequest::shell("call-2", "echo pwn > hooks/pre-commit");
        request.read_only = true;
        let outcome = gate.execute(&request).unwrap();
        assert!(!outcome.passed, "{outcome:?}");
        assert_eq!(gate.inner().calls, 0, "Ask mode must not auto-allow shell");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn write_claim_accepts_glob_patterns() {
        let root = std::env::temp_dir().join(format!(
            "trit-claim-glob-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        let claim = WriteClaim::new(&root, vec![PathBuf::from("src/*.py")]).unwrap();
        assert_eq!(claim.pattern_count(), 1);
        assert!(claim.allows_path("src/a.py"));
        assert!(!claim.allows_path("src/sub/b.py"));
        assert!(!claim.allows_path("other/a.py"));

        let recursive = WriteClaim::new(&root, vec![PathBuf::from("src/**/*.py")]).unwrap();
        assert!(recursive.allows_path("src/a.py"));
        assert!(recursive.allows_path("src/sub/b.py"));
        assert!(!recursive.allows_path("tests/a.py"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn write_claim_glob_rejects_escape() {
        let root =
            std::env::temp_dir().join(format!("trit-claim-glob-escape-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let error = WriteClaim::new(&root, vec![PathBuf::from("../*.py")]).unwrap_err();
        assert!(error.to_string().contains("escapes root"), "{error}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn write_claim_glob_is_case_insensitive_on_windows() {
        let root =
            std::env::temp_dir().join(format!("trit-claim-glob-case-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        let claim = WriteClaim::new(&root, vec![PathBuf::from("SRC/*.PY")]).unwrap();
        assert!(claim.allows_path("src/a.py"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn write_claim_requires_both_move_endpoints() {
        let root = std::env::temp_dir().join(format!(
            "trit-claim-move-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        let claim = WriteClaim::new(&root, vec![PathBuf::from("src")]).unwrap();
        assert!(claim.allows_request(&ToolRequest::move_path("m1", "src/a.txt", "src/b.txt")));
        assert!(!claim.allows_request(&ToolRequest::move_path("m1", "src/a.txt", "other/b.txt")));
        assert!(!claim.allows_request(&ToolRequest::move_path("m1", "other/a.txt", "src/b.txt")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn bash_claim_rejects_shell_expansion_and_chained_commands() {
        let root = std::env::temp_dir().join(format!(
            "trit-claim-bash-expand-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let claim = WriteClaim::new(&root, vec![PathBuf::from("out")]).unwrap();
        let bash = |command: &str| ToolRequest {
            call_id: "c".into(),
            tool: "bash".into(),
            read_only: false,
            command: Some(command.into()),
            ..ToolRequest::default()
        };
        // 字面目标在 claim 内、真实目标在 claim 外：全部必须 fail closed。
        assert!(!claim.allows_request(&bash("P=../../tmp; echo pwn > out/$P/evil")));
        assert!(!claim.allows_request(&bash("echo pwn > out/$(printf ../..)/evil")));
        assert!(!claim.allows_request(&bash("echo ok > out/a.txt; sed -i s/a/b/ /etc/hosts")));
        assert!(!claim.allows_request(&bash("echo ok > out/a.txt && cat /etc/passwd > /tmp/leak")));
        assert!(!claim.allows_request(&bash("echo ok > out/*/x")));
        assert!(!claim.allows_request(&bash("echo ok > out/a.txt | sh")));
        assert!(!claim.allows_request(&bash("echo ok > out/%USERPROFILE%/x")));
        // 单纯的字面重定向与 cp 仍然放行。
        assert!(claim.allows_request(&bash("echo x > out/a.txt")));
        assert!(claim.allows_request(&bash("cp out/a.txt out/b.txt")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn deny_rule_normalizes_whitespace_and_relative_prefix() {
        let policy = PermissionPolicy::new(PermissionMode::Yolo).with_rule(PermissionRule {
            tool: "bash".into(),
            subject: Some("rm -rf build".into()),
            decision: PermissionDecision::Deny,
        });
        for command in ["rm -rf build", "rm  -rf  build", "rm -rf ./build"] {
            assert_eq!(
                policy.decide(&ToolRequest::shell("c", command)),
                PermissionDecision::Deny,
                "{command}"
            );
        }
        assert_eq!(
            policy.decide(&ToolRequest::shell("c", "rm -rf other")),
            PermissionDecision::Allow
        );
    }

    #[test]
    fn bash_writes_must_stay_inside_the_claim() {
        let root = std::env::temp_dir().join(format!(
            "trit-claim-bash-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let claim = WriteClaim::new(&root, vec![PathBuf::from("out")]).unwrap();
        let bash = |command: &str| ToolRequest {
            call_id: "c".into(),
            tool: "bash".into(),
            read_only: false,
            command: Some(command.into()),
            ..ToolRequest::default()
        };
        assert!(
            claim.allows_request(&bash("echo x > out/a.txt")),
            "claim 内的 shell 写入应放行"
        );
        assert!(
            !claim.allows_request(&bash("echo x > ../evil.txt")),
            "claim 外的 shell 写入必须拒绝"
        );
        assert!(
            !claim.allows_request(&bash("ls -la")),
            "无法证明写入目标时 fail closed"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn channel_approver_round_trip_allows_or_rejects() {
        let policy = PermissionPolicy::default();

        let (approver, host) = ChannelApprover::new();
        let mut gate =
            PermissionGate::new(FakeTools::new(), policy.clone()).with_approver(approver);
        let answerer = std::thread::spawn(move || {
            let pending = host.next_request().expect("approval request");
            assert_eq!(pending.call_id, "call-1");
            assert_eq!(pending.tool, "write_file");
            assert_eq!(pending.paths, ["src/a.txt"]);
            assert!(!pending.read_only);
            host.answer(true)
        });
        let outcome = gate.execute(&write_request()).unwrap();
        assert!(outcome.passed);
        assert_eq!(gate.inner().calls, 1);
        assert!(answerer.join().unwrap());

        let (approver, host) = ChannelApprover::new();
        let mut gate = PermissionGate::new(FakeTools::new(), policy).with_approver(approver);
        let answerer = std::thread::spawn(move || {
            let pending = host.next_request().expect("approval request");
            assert_eq!(pending.call_id, "call-1");
            host.answer(false)
        });
        let outcome = gate.execute(&write_request()).unwrap();
        assert!(!outcome.passed, "{outcome:?}");
        assert!(outcome.output.contains("rejected"));
        assert_eq!(gate.inner().calls, 0);
        assert!(answerer.join().unwrap());
    }

    #[test]
    fn channel_approver_timeout_defaults_to_reject() {
        let (approver, host) = ChannelApprover::new();
        let approver = approver.with_timeout(Duration::from_millis(50), false);
        assert_eq!(approver.timeout(), Some(Duration::from_millis(50)));
        let mut gate = PermissionGate::new(FakeTools::new(), PermissionPolicy::default())
            .with_approver(approver);
        let outcome = gate.execute(&write_request()).unwrap();
        assert!(!outcome.passed, "{outcome:?}");
        assert_eq!(gate.inner().calls, 0);
        // 超时只是“不答应”，请求本身仍必须被记录，不能被跳过。
        let pending = host.try_next_request().expect("request recorded");
        assert_eq!(pending.call_id, "call-1");
    }

    #[test]
    fn channel_approver_accepts_pre_answer_without_skipping_request() {
        let (approver, host) = ChannelApprover::new();
        assert!(host.answer(true), "预投递应答");
        let mut gate = PermissionGate::new(FakeTools::new(), PermissionPolicy::default())
            .with_approver(approver);
        assert!(gate.execute(&write_request()).unwrap().passed);
        assert_eq!(gate.inner().calls, 1);
        let pending = host.try_next_request().expect("请求仍必须被记录");
        assert_eq!(pending.call_id, "call-1");
    }

    #[test]
    fn channel_approver_cancel_interrupts_wait_and_poisons_later_calls() {
        let token = trit_orch::CancelToken::new();
        let (approver, host) = ChannelApprover::new();
        let mut approver = approver.with_cancel(token.clone());
        let answerer = std::thread::spawn(move || {
            let pending = host.next_request().expect("approval request");
            assert_eq!(pending.call_id, "call-1");
            token.cancel();
            // 迟到应答：取消已置位，不得被下一个请求消费。
            host.answer(true)
        });

        let started = Instant::now();
        let outcome = approver.approve(&write_request());
        assert!(matches!(outcome, Err(AgentError::Cancelled)), "{outcome:?}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "cancel must not wait for the host answer"
        );
        assert!(answerer.join().unwrap());

        // 终止态：后续审批一律取消，迟到的 true 不会把下一次调用放出去。
        assert!(matches!(
            approver.approve(&write_request()),
            Err(AgentError::Cancelled)
        ));
    }

    #[test]
    fn channel_approver_cancel_keeps_timeout_closed() {
        let token = trit_orch::CancelToken::new();
        let (approver, _host) = ChannelApprover::new();
        let mut approver = approver
            .with_timeout(Duration::from_millis(50), false)
            .with_cancel(token);
        let outcome = approver.approve(&write_request());
        assert!(matches!(outcome, Ok(false)), "{outcome:?}");
    }
}
