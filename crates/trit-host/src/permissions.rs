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
use crate::tools::{starts_with_ci, strip_prefix_ci};
use crate::{AgentError, MEMORY_PATH, ToolExecutor, ToolOutcome, ToolRequest};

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
        // subject 来自 command 就按命令文本归一，来自 paths 就按路径归一；
        // 两边必须用同一个口径，否则规则与请求对不上。
        let is_path = request.command.is_none();
        let key = if is_path {
            normalize_path_subject
        } else {
            normalize_subject
        };
        let subject = request
            .command
            .as_deref()
            .or_else(|| request.paths.first().map(String::as_str))
            .map(key);
        let matches = |rule: &PermissionRule| {
            tool_matches(&rule.tool, &request.tool)
                && rule
                    .subject
                    .as_deref()
                    .is_none_or(|expected| Some(key(expected)) == subject)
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
        // `read_only` 是模型可写的请求字段，不能作为放行依据。只有宿主静态
        // 工具表里的只读工具才享受快路径；bash 等命令即使自报 read_only 也
        // 必须走审批。
        if request_is_host_read_only(request) {
            return PermissionDecision::Allow;
        }
        match self.mode {
            PermissionMode::Ask => PermissionDecision::Ask,
            PermissionMode::Auto | PermissionMode::Yolo => PermissionDecision::Allow,
        }
    }
}

pub fn tool_matches(pattern: &str, tool: &str) -> bool {
    pattern == "*"
        || pattern == tool
        || pattern
            .strip_suffix('*')
            .is_some_and(|prefix| !prefix.is_empty() && tool.starts_with(prefix))
}

/// 宿主认定的只读工具名。
///
/// 这是执行期的授权事实，不是模型给的提示：`ToolRequest.read_only` 可以由
/// 任意 `Model` / 适配器填写，不能直接拿来跳过审批或 write claim。
/// `tools_batch` 只允许嵌套 `read_file` / `search_code` / `glob`，由工具实现
/// 自己保证；`context_search` / `context_read` 只读上下文，不落盘。
pub const HOST_READ_ONLY_TOOLS: &[&str] = &[
    "read_file",
    "search_code",
    "trit_search",
    "glob",
    "tools_batch",
    "context_search",
    "context_read",
    "memory_search",
    "memory_list",
    "complete_subtask",
];

/// 请求对应的工具是否属于宿主静态只读白名单。
pub fn request_is_host_read_only(request: &ToolRequest) -> bool {
    HOST_READ_ONLY_TOOLS.contains(&request.tool.as_str())
}

pub trait PermissionApprover {
    fn approve(&mut self, request: &ToolRequest) -> Result<bool, AgentError>;
}

/// 一条等待宿主应答的权限请求。
///
/// 字段是宿主渲染审批界面所需的最小事实集；审批方不应依赖模型自述。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingApproval {
    /// 本次审批在 approver 内的唯一编号；回执必须带回它，避免超时后的
    /// 迟到应答被下一个请求消费。
    pub request_id: u64,
    pub call_id: String,
    pub tool: String,
    pub command: Option<String>,
    pub paths: Vec<String>,
    /// 宿主静态工具表判定，不是模型自报的 `read_only`。
    pub read_only: bool,
}

/// 宿主侧通道端：应答线程用 `next_request()` 取请求，用 `answer(request_id, bool)` 回执。
///
/// 回执绑定 request_id，不再接受无编号的 `answer(bool)`；超时或迟到的
/// 应答不会被后续请求误用。
pub struct ApprovalHost {
    requests: Receiver<PendingApproval>,
    decisions: Sender<(u64, bool)>,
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

    /// 为指定 request_id 回执；返回 `false` 表示 approver 已释放。
    ///
    /// 不接受无编号的 `answer(bool)`：否则超时后迟到的 true 会被下一次审批
    /// 当成新请求的同意。
    pub fn answer(&self, request_id: u64, allow: bool) -> bool {
        self.decisions.send((request_id, allow)).is_ok()
    }
}

/// `PermissionApprover` 的通道实现：`approve` 把请求交给宿主线程并阻塞等待应答。
///
/// 超时按 `with_timeout` 的 `on_timeout` 收口，默认拒绝（fail-closed）；
/// 通道断开同样按拒绝处理，不会因为宿主退出而放行。
pub struct ChannelApprover {
    requests: Sender<PendingApproval>,
    decisions: Receiver<(u64, bool)>,
    next_request_id: u64,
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
                next_request_id: 1,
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
        // 令牌已经取消时不再投递：宿主的审批界面不必为一个已收口的回合弹窗，
        // 也避免留下永远不会被消费的待审批请求。
        if self
            .cancel
            .as_ref()
            .is_some_and(|cancel| cancel.is_cancelled())
        {
            self.poisoned = true;
            return Err(AgentError::Cancelled);
        }
        let request_id = self.next_request_id;
        self.next_request_id = self.next_request_id.checked_add(1).unwrap_or(1);
        let pending = PendingApproval {
            request_id,
            call_id: request.call_id.clone(),
            tool: request.tool.clone(),
            command: request.command.clone(),
            paths: request.paths.clone(),
            read_only: request_is_host_read_only(request),
        };
        // 先发请求再等应答；回执必须带 request_id，避免超时后的旧回执串到下一次。
        if self.requests.send(pending).is_err() {
            return Ok(false);
        }

        let deadline = self.timeout.map(|timeout| Instant::now() + timeout);
        let Some(cancel) = self.cancel.clone() else {
            loop {
                let slice = match deadline {
                    Some(deadline) => {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            return Ok(self.on_timeout);
                        }
                        Some(remaining)
                    }
                    None => None,
                };
                let decision = match slice {
                    Some(slice) => self.decisions.recv_timeout(slice),
                    None => self
                        .decisions
                        .recv()
                        .map_err(|_| RecvTimeoutError::Disconnected),
                };
                match decision {
                    Ok((id, allow)) if id == request_id => return Ok(allow),
                    // 旧请求的迟到回执：丢弃，不能授权当前请求。
                    Ok(_) => continue,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => return Ok(false),
                }
            }
        };

        // 有取消令牌：按固定粒度切片等待，取消命中直接收口；总超时仍按 deadline 计。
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
                Ok((id, allow)) if id == request_id => {
                    // 取消与应答同时到达时以取消为准，避免先把工具放出去。
                    if cancel.is_cancelled() {
                        self.poisoned = true;
                        return Err(AgentError::Cancelled);
                    }
                    return Ok(allow);
                }
                // 旧请求的迟到回执：丢弃。
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(false),
            }
        }
    }
}

/// 终端审批 UI：把待审批请求打到 stderr，从 stdin 读一行 `y/yes`。
///
/// 输入关闭、超时或非肯定回答一律拒绝；不会把空行当成同意。
pub struct TerminalApprover;

impl PermissionApprover for TerminalApprover {
    fn approve(&mut self, request: &ToolRequest) -> Result<bool, AgentError> {
        eprintln!(
            "[approval] tool={} call={} read_only={} paths={:?} command={:?}",
            request.tool,
            request.call_id,
            request_is_host_read_only(request),
            request.paths,
            request.command
        );
        eprint!("approve? [y/N] ");
        let mut line = String::new();
        let stdin = std::io::stdin();
        let mut lock = stdin.lock();
        let read = std::io::BufRead::read_line(&mut lock, &mut line);
        if read.is_err() {
            return Ok(false);
        }
        let answer = line.trim().to_ascii_lowercase();
        Ok(answer == "y" || answer == "yes")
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
            if !starts_with_ci(&absolute, &root) {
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
        // 自留区先拒：声明了也不能写，`.agent/` 改了归因就失效，`.git/` 改了
        // git 会执行里面的外部命令。
        if crate::tools::is_reserved_relative(raw) {
            return false;
        }
        let path = self.root.join(raw);
        let path = normalize_absolute(&path);
        if !starts_with_ci(&path, &self.root) {
            return false;
        }
        if self
            .allowed
            .iter()
            .any(|allowed| starts_with_ci(&path, allowed))
        {
            return true;
        }
        let Some(relative) = strip_prefix_ci(&path, &self.root) else {
            return false;
        };
        let relative = relative.to_string_lossy().replace('\\', "/");
        self.patterns
            .iter()
            .any(|pattern| pattern.is_match(&relative))
    }

    /// 路径是否字面落在 workspace 根内（不看 claim 子路径）。
    fn path_is_within_root(&self, raw: &str) -> bool {
        if raw.trim().is_empty() {
            return false;
        }
        starts_with_ci(&normalize_absolute(&self.root.join(raw)), &self.root)
    }

    /// 已存在的路径组件里是否有 symlink 指到根外。
    fn path_has_symlink_escaping_root(&self, raw: &str) -> bool {
        let path = normalize_absolute(&self.root.join(raw));
        if !starts_with_ci(&path, &self.root) {
            return true;
        }
        let Some(relative) = strip_prefix_ci(&path, &self.root) else {
            return true;
        };
        let mut current = self.root.clone();
        for component in relative.components() {
            let Component::Normal(part) = component else {
                continue;
            };
            current.push(part);
            let Ok(metadata) = std::fs::symlink_metadata(&current) else {
                continue;
            };
            // 必须判 reparse point 而不是 `is_symlink()`：Windows junction 的
            // `is_symlink()` 为假、`is_dir()` 为真，内核会正常解析它。
            if crate::tools::is_reparse_point(&metadata)
                && std::fs::canonicalize(&current)
                    .map(|target| !starts_with_ci(&target, &self.root))
                    .unwrap_or(true)
            {
                return true;
            }
        }
        false
    }

    /// claim 的字典序检查不理解 symlink：`out/link/pwn` 可以字面上落在 `out`
    /// 内，实际却被 `out/link` 指到根外。这里逐组件检查已存在的 symlink，
    /// 并确认其真实目标仍在 claim 内；不存在的目标由父组件覆盖。
    fn path_has_escaping_symlink(&self, raw: &str) -> bool {
        if self.path_has_symlink_escaping_root(raw) {
            return true;
        }
        let path = normalize_absolute(&self.root.join(raw));
        let Some(relative) = strip_prefix_ci(&path, &self.root) else {
            return true;
        };
        let mut current = self.root.clone();
        for component in relative.components() {
            let Component::Normal(part) = component else {
                continue;
            };
            current.push(part);
            let Ok(metadata) = std::fs::symlink_metadata(&current) else {
                continue;
            };
            if !crate::tools::is_reparse_point(&metadata) {
                continue;
            }
            let Ok(target) = std::fs::canonicalize(&current) else {
                return true;
            };
            let Some(target_relative) = strip_prefix_ci(&target, &self.root) else {
                return true;
            };
            let target_relative = target_relative.to_string_lossy().replace('\\', "/");
            if !self.allows_path(&target_relative) {
                return true;
            }
        }
        false
    }

    /// 只读工具也要过根边界：只读不等于可以读穿 workspace。
    ///
    /// 这里收集工具会碰的所有路径（`paths`、`arguments.path`、`tools_batch`
    /// 的嵌套调用），逐个要求落在根内且不经过指向根外的 reparse point。
    fn readonly_paths_are_bounded(&self, request: &ToolRequest) -> bool {
        let mut paths: Vec<&str> = request.paths.iter().map(String::as_str).collect();
        if let Some(arguments) = request.arguments.as_ref() {
            if let Some(path) = arguments.get("path").and_then(serde_json::Value::as_str) {
                paths.push(path);
            }
            if let Some(calls) = arguments.get("calls").and_then(serde_json::Value::as_array) {
                for call in calls {
                    if let Some(nested) = call.get("paths").and_then(serde_json::Value::as_array) {
                        paths.extend(nested.iter().filter_map(serde_json::Value::as_str));
                    }
                    if let Some(path) = call
                        .get("arguments")
                        .and_then(|nested| nested.get("path"))
                        .and_then(serde_json::Value::as_str)
                    {
                        paths.push(path);
                    }
                }
            }
        }
        paths.into_iter().all(|path| {
            self.path_is_within_root(path) && !self.path_has_symlink_escaping_root(path)
        })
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
            // 只解析受支持的命令与重定向；解析不了就 fail closed。写入目标还必须
            // 不经过 symlink 逃出 claim；读取参数也限制在 workspace 根内。
            let Some(paths) = shell_claim_paths(command) else {
                return false;
            };
            if paths.writes.is_empty() {
                return false;
            }
            if paths
                .writes
                .iter()
                .any(|path| !self.allows_path(path) || self.path_has_escaping_symlink(path))
            {
                return false;
            }
            return !paths.reads.iter().any(|path| {
                !self.path_is_within_root(path) || self.path_has_symlink_escaping_root(path)
            });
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
                return self.allows_path(raw) && !self.path_has_escaping_symlink(raw);
            }
            return true;
        }
        if request_is_host_read_only(request) {
            return self.readonly_paths_are_bounded(request);
        }
        match request.tool.as_str() {
            "write_file" => {
                !request.paths.is_empty()
                    && request
                        .paths
                        .iter()
                        .all(|path| self.allows_path(path) && !self.path_has_escaping_symlink(path))
            }
            // move 的两端都必须被 claim 覆盖：源可读、目标可写。
            "move_path" => {
                request.paths.len() == 2
                    && request
                        .paths
                        .iter()
                        .all(|path| self.allows_path(path) && !self.path_has_escaping_symlink(path))
            }
            // 下载器自己决定落盘路径，claim 看不到；claim 模式下 fail closed。
            "download" => false,
            // 记忆写入只落在宿主固定的 `.agent/memory/memory.json`，不接受模型给路径；
            // 但仍要过根边界与 reparse 检查：memory.json 被换成 junction 就能写穿根。
            "memory_add" | "memory_remove" => {
                self.path_is_within_root(MEMORY_PATH)
                    && !self.path_has_symlink_escaping_root(MEMORY_PATH)
            }
            // MCP 服务端的写范围宿主无法证明（与 `download` 同级），claim 存在时 fail closed。
            // 租约与日志仍会先落在它身上（见 `request_may_write`），拒绝也留痕。
            name if name.starts_with("mcp__") => false,
            // 未知工具可能自带写副作用；没有宿主只读白名单证明就 fail closed。
            _ => false,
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
    tool_may_write(&request.tool)
}

/// 工具名是否可能写盘或产生外部副作用。
///
/// 与 `request_may_write` 同源：eval 侧判断「这一步该有账本记录」也用它，
/// 不在别处再抄一份名单。
pub fn tool_may_write(tool: &str) -> bool {
    tool.starts_with("mcp__")
        || matches!(
            tool,
            "write_file"
                | "move_path"
                | "bash"
                | "browser"
                | "download"
                | "context_add"
                | "memory_add"
                | "memory_remove"
        )
}

pub(crate) fn blocked(request: &ToolRequest, reason: &str) -> ToolOutcome {
    ToolOutcome {
        call_id: request.call_id.clone(),
        tool: request.tool.clone(),
        command: request.command.clone(),
        passed: false,
        exit_code: None,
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

/// 路径型 subject 的比较键：额外折叠分隔符，Windows 上再折叠大小写。
///
/// 路径在 Windows 上大小写不敏感且 `\` 与 `/` 等价；只折叠空白的话，模型把
/// `src/secret.txt` 写成 `SRC\SECRET.TXT` 就能绕开针对它的 deny 规则。
fn normalize_path_subject(text: &str) -> String {
    let folded = normalize_subject(text).replace('\\', "/");
    if cfg!(windows) {
        folded.to_lowercase()
    } else {
        folded
    }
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

/// shell claim 解析出的读写路径。
struct ShellClaimPaths {
    /// 命令会写入/删除的路径；必须全部落在 claim 内。
    writes: Vec<String>,
    /// 命令会读取的路径；只要求仍在 workspace 根内，避免 shell 读穿根。
    reads: Vec<String>,
}

/// 只接受可静态理解的小命令集，并做真实 argv 级别的目标解析。
///
/// 这不是通用 shell 解释器：首 token 必须是固定白名单里的裸命令名（拒绝
/// `/bin/cp`、`python3`、`git` 等），`cp`/`mv`/`tee` 的目标按实际 argv 规则
/// 收集；`mv` 的源也要算作写入（删除），不能只看最后一个 token。
/// 解析不了或写目标为空时返回 `None`，由调用方 fail closed。
fn shell_claim_paths(command: &str) -> Option<ShellClaimPaths> {
    if !shell_text_is_statically_bounded(command)
        || command.chars().any(|ch| ch == '\'' || ch == '"')
    {
        return None;
    }
    const SAFE_READ_COMMANDS: &[&str] = &[
        "cat", "echo", "false", "grep", "head", "ls", "pwd", "tail", "true", "wc",
    ];
    let tokens: Vec<&str> = command.split_whitespace().collect();
    let mut argv: Vec<&str> = Vec::new();
    let mut writes: Vec<String> = Vec::new();
    let mut reads: Vec<String> = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index];
        if let Some(redirect_at) = token.find('>') {
            let mut rest = token[redirect_at + 1..].to_string();
            while rest.starts_with('>') {
                rest.remove(0);
            }
            if rest.is_empty() {
                let target = tokens.get(index + 1)?;
                if target.starts_with('&') {
                    return None;
                }
                writes.push((*target).to_string());
                index += 2;
            } else {
                if rest.starts_with('&') {
                    return None;
                }
                writes.push(rest);
                index += 1;
            }
            continue;
        }
        argv.push(token);
        index += 1;
    }
    let program = *argv.first()?;
    if program.contains('/') || program.contains('\\') {
        return None;
    }
    match program {
        "cp" => {
            if argv.len() < 3 {
                return None;
            }
            if argv[1..]
                .iter()
                .any(|arg| arg.is_empty() || arg.starts_with('-'))
            {
                return None;
            }
            reads.extend(argv[1..argv.len() - 1].iter().map(|arg| (*arg).to_string()));
            writes.push((*argv.last()?).to_string());
        }
        "mv" => {
            if argv.len() < 3 {
                return None;
            }
            if argv[1..]
                .iter()
                .any(|arg| arg.is_empty() || arg.starts_with('-'))
            {
                return None;
            }
            // 源会从原位置删除，目标会写入；两端都必须被 claim 覆盖。
            writes.extend(argv[1..].iter().map(|arg| (*arg).to_string()));
        }
        "tee" => {
            if argv.len() < 2 {
                return None;
            }
            if argv[1..]
                .iter()
                .any(|arg| arg.is_empty() || arg.starts_with('-'))
            {
                return None;
            }
            writes.extend(argv[1..].iter().map(|arg| (*arg).to_string()));
        }
        command if SAFE_READ_COMMANDS.contains(&command) => {
            // 这些命令只有重定向会写；参数最多是读取，仍限制在根内。
            reads.extend(argv[1..].iter().map(|arg| (*arg).to_string()));
        }
        _ => return None,
    }
    Some(ShellClaimPaths { writes, reads })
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
                exit_code: None,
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
        let root = trit_test_support::TempDir::new("perm-browser").unwrap();
        std::fs::create_dir_all(root.path().join("allowed")).unwrap();
        let claim = WriteClaim::new(root.path(), vec![PathBuf::from("allowed")]).unwrap();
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
        let root = trit_test_support::TempDir::new("claim").unwrap();
        std::fs::create_dir_all(root.path().join("src")).unwrap();
        let claim = WriteClaim::new(root.path(), vec![PathBuf::from("src")]).unwrap();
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
        let root = trit_test_support::TempDir::new("claim-shell").unwrap();
        std::fs::create_dir_all(root.path().join("src")).unwrap();
        let claim = WriteClaim::new(root.path(), vec![PathBuf::from("src")]).unwrap();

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
    fn model_declared_read_only_does_not_bypass_write_claim_or_ask_gate() {
        let root = trit_test_support::TempDir::new("claim-read-only-spoof").unwrap();
        std::fs::create_dir_all(root.path().join("src")).unwrap();
        let claim = WriteClaim::new(root.path(), vec![PathBuf::from("src")]).unwrap();

        let mut tools = ClaimingTools::new(FakeTools::new(), claim);
        let mut request = ToolRequest::write("call-1", "write_file", "outside.txt", "pwn");
        request.read_only = true;
        let outcome = tools.execute(&request).unwrap();
        assert!(!outcome.passed, "{outcome:?}");
        assert_eq!(tools.inner().calls, 0, "write claim must still reject");

        let mut gate = PermissionGate::new(FakeTools::new(), PermissionPolicy::default());
        let mut request = write_request();
        request.read_only = true;
        let outcome = gate.execute(&request).unwrap();
        assert!(!outcome.passed, "{outcome:?}");
        assert_eq!(gate.inner().calls, 0, "Ask mode must still ask");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn shell_claim_rejects_interpreters_mv_sources_and_root_escapes() {
        let root = trit_test_support::TempDir::new("claim-shell-targets").unwrap();
        std::fs::create_dir_all(root.path().join("out")).unwrap();
        std::fs::create_dir_all(root.path().join("outside")).unwrap();
        let claim = WriteClaim::new(root.path(), vec![PathBuf::from("out")]).unwrap();
        let bash = |command: &str| ToolRequest {
            call_id: "c".into(),
            tool: "bash".into(),
            read_only: false,
            command: Some(command.into()),
            ..ToolRequest::default()
        };
        // 解释器路径/命令不在白名单；脚本内部写入对 claim 不可见。
        assert!(!claim.allows_request(&bash("python3 out/pwn.txt > out/log")));
        assert!(!claim.allows_request(&bash("/bin/cp out/a out/b")));
        // mv 的源会被删除，不能只解析目标。
        assert!(!claim.allows_request(&bash("mv ../outside/secret out/secret")));
        // cp 的源不能从 workspace 根外读取。
        assert!(!claim.allows_request(&bash("cp ../outside/secret out/secret")));
        // 正常字面写入/复制仍可用。
        assert!(claim.allows_request(&bash("echo x > out/a.txt")));
        assert!(claim.allows_request(&bash("cp out/a.txt out/b.txt")));
        assert!(claim.allows_request(&bash("mv out/a.txt out/b.txt")));
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn shell_claim_rejects_symlink_escape() {
        let root = trit_test_support::TempDir::new("claim-shell-symlink").unwrap();
        std::fs::create_dir_all(root.path().join("out")).unwrap();
        std::fs::create_dir_all(root.path().join("outside")).unwrap();
        std::os::unix::fs::symlink(root.path().join("outside"), root.path().join("out/link"))
            .unwrap();
        let claim = WriteClaim::new(root.path(), vec![PathBuf::from("out")]).unwrap();
        let bash = |command: &str| ToolRequest {
            call_id: "c".into(),
            tool: "bash".into(),
            read_only: false,
            command: Some(command.into()),
            ..ToolRequest::default()
        };
        assert!(!claim.allows_request(&bash("echo pwn > out/link/pwn")));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn write_claim_accepts_glob_patterns() {
        let root = trit_test_support::TempDir::new("claim-glob").unwrap();
        std::fs::create_dir_all(root.path().join("src")).unwrap();
        let claim = WriteClaim::new(root.path(), vec![PathBuf::from("src/*.py")]).unwrap();
        assert_eq!(claim.pattern_count(), 1);
        assert!(claim.allows_path("src/a.py"));
        assert!(!claim.allows_path("src/sub/b.py"));
        assert!(!claim.allows_path("other/a.py"));

        let recursive = WriteClaim::new(root.path(), vec![PathBuf::from("src/**/*.py")]).unwrap();
        assert!(recursive.allows_path("src/a.py"));
        assert!(recursive.allows_path("src/sub/b.py"));
        assert!(!recursive.allows_path("tests/a.py"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn write_claim_glob_rejects_escape() {
        let root = trit_test_support::TempDir::new("claim-glob-escape").unwrap();
        std::fs::create_dir_all(root.path()).unwrap();
        let error = WriteClaim::new(root.path(), vec![PathBuf::from("../*.py")]).unwrap_err();
        assert!(error.to_string().contains("escapes root"), "{error}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn write_claim_glob_is_case_insensitive_on_windows() {
        let root = trit_test_support::TempDir::new("claim-glob-case").unwrap();
        std::fs::create_dir_all(root.path().join("src")).unwrap();
        let claim = WriteClaim::new(root.path(), vec![PathBuf::from("SRC/*.PY")]).unwrap();
        assert!(claim.allows_path("src/a.py"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn write_claim_requires_both_move_endpoints() {
        let root = trit_test_support::TempDir::new("claim-move").unwrap();
        std::fs::create_dir_all(root.path().join("src")).unwrap();
        let claim = WriteClaim::new(root.path(), vec![PathBuf::from("src")]).unwrap();
        assert!(claim.allows_request(&ToolRequest::move_path("m1", "src/a.txt", "src/b.txt")));
        assert!(!claim.allows_request(&ToolRequest::move_path("m1", "src/a.txt", "other/b.txt")));
        assert!(!claim.allows_request(&ToolRequest::move_path("m1", "other/a.txt", "src/b.txt")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn bash_claim_rejects_shell_expansion_and_chained_commands() {
        let root = trit_test_support::TempDir::new("claim-bash-expand").unwrap();
        let claim = WriteClaim::new(root.path(), vec![PathBuf::from("out")]).unwrap();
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
        let root = trit_test_support::TempDir::new("claim-bash").unwrap();
        let claim = WriteClaim::new(root.path(), vec![PathBuf::from("out")]).unwrap();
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
            host.answer(pending.request_id, true)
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
            host.answer(pending.request_id, false)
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
    fn channel_approver_ignores_late_answer_for_expired_request() {
        let (approver, host) = ChannelApprover::new();
        let mut approver = approver.with_timeout(Duration::from_millis(50), false);
        assert!(matches!(approver.approve(&write_request()), Ok(false)));
        let expired = host.try_next_request().expect("request recorded");
        assert_eq!(expired.call_id, "call-1");
        assert!(
            host.answer(expired.request_id, true),
            "模拟审批界面超时后用户再点允许"
        );

        // 下一次请求复用同一个 call_id，但 request_id 不同；迟到的 true 必须丢弃。
        let started = Instant::now();
        let outcome = approver.approve(&write_request());
        assert!(matches!(outcome, Ok(false)), "{outcome:?}");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "迟到回执不能把下一次请求当成已同意"
        );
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
            let _ = host.answer(pending.request_id, true);
        });

        let started = Instant::now();
        let outcome = approver.approve(&write_request());
        assert!(matches!(outcome, Err(AgentError::Cancelled)), "{outcome:?}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "cancel must not wait for the host answer"
        );
        assert!(answerer.join().is_ok());

        // 终止态：后续审批一律取消，迟到的 true 不会把下一次调用放出去。
        assert!(matches!(
            approver.approve(&write_request()),
            Err(AgentError::Cancelled)
        ));
    }

    #[test]
    fn mcp_server_prefix_rules_map_allow_ask_deny() {
        assert!(tool_matches("*", "mcp__fs__read"));
        assert!(tool_matches("mcp__fs__*", "mcp__fs__read"));
        assert!(!tool_matches("mcp__fs__*", "mcp__other__read"));
        assert!(!tool_matches("mcp__fs__*", "mcp__fs"));

        let request = |tool: &str| ToolRequest {
            call_id: "c1".into(),
            tool: tool.into(),
            ..ToolRequest::default()
        };
        let policy = PermissionPolicy::new(PermissionMode::Auto)
            .with_rule(PermissionRule {
                tool: "mcp__fs__*".into(),
                subject: None,
                decision: PermissionDecision::Ask,
            })
            .with_rule(PermissionRule {
                tool: "mcp__danger__*".into(),
                subject: None,
                decision: PermissionDecision::Deny,
            });
        assert_eq!(
            policy.decide(&request("mcp__fs__read")),
            PermissionDecision::Ask
        );
        assert_eq!(
            policy.decide(&request("mcp__danger__write")),
            PermissionDecision::Deny
        );
        assert_eq!(
            policy.decide(&request("mcp__other__read")),
            PermissionDecision::Allow
        );
    }

    #[test]
    fn write_claim_refuses_reserved_paths_even_when_declared() {
        let root = trit_test_support::TempDir::new("claim-reserved").unwrap();
        std::fs::create_dir_all(root.path().join(".agent")).unwrap();
        let claim = WriteClaim::new(root.path(), vec![PathBuf::from(".")]).unwrap();
        // 声明了整棵子树也不能写自留区：账本与仓库配置都归宿主。
        assert!(claim.allows_path("src/a.txt"));
        assert!(!claim.allows_path(".agent/write-journal.jsonl"));
        assert!(!claim.allows_path(".AGENT/write-journal.jsonl"));
        assert!(!claim.allows_path(".git/config"));
        assert!(!claim.allows_path("src/../.git/config"));
        // `.gitignore` 只是普通文件，不在自留区。
        assert!(claim.allows_path(".gitignore"));
    }
}
