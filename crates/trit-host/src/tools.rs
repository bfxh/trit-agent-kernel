//! 无头模式的本地工具：read_file / write_file / bash。
//!
//! 文件操作通过 `cap-std` 的目录能力完成：路径相对 root 解析，最终组件 no-follow，
//! 打开后在校验过的句柄上计数硬链接；文件创建/覆盖不再依赖“先检查路径再写路径”。
//! shell 默认关闭；开启后优先走宿主提供的 OS 沙箱，否则必须显式允许无沙箱。

use std::collections::BTreeMap;
use std::io::{BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use globset::{Glob, GlobMatcher};
use ignore::{WalkBuilder, WalkState};
use regex::RegexBuilder;

use crate::context_layers::Sensitivity;
use crate::{AgentError, ToolExecutor, ToolOutcome, ToolRequest};
use crate::{MEMORY_PATH, MemoryEntry, MemoryFile};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
}

impl SandboxCommand {
    /// 外部沙箱的最终 argv：program + args + 平台 shell 调用。
    ///
    /// 宿主负责提供真正做写根约束的程序（bwrap / sandbox-exec / 自定义 wrapper）；
    /// 内核不假装 `Command` 本身能限制写入。
    pub fn argv(&self, command: &str) -> (PathBuf, Vec<String>) {
        let mut args = self.args.clone();
        append_shell(&mut args, command);
        (self.program.clone(), args)
    }

    /// 内置 Linux 后端：用 `bwrap` 构造只读系统 + 可写 workspace 的沙箱。
    ///
    /// 仍要求系统安装了 `bubblewrap`；内核负责参数构造与 fail-closed。
    /// 非 Linux 平台直接返回错误，不回退到无沙箱。
    pub fn builtin(root: &std::path::Path) -> Result<Self, AgentError> {
        #[cfg(target_os = "linux")]
        {
            let root = std::fs::canonicalize(root)
                .map_err(|error| AgentError::Io(format!("sandbox root: {error}")))?;
            let root_text = root.to_string_lossy().to_string();
            Ok(Self {
                program: PathBuf::from("bwrap"),
                args: vec![
                    "--ro-bind".into(),
                    "/".into(),
                    "/".into(),
                    "--dev".into(),
                    "/dev".into(),
                    "--proc".into(),
                    "/proc".into(),
                    "--tmpfs".into(),
                    "/tmp".into(),
                    "--bind".into(),
                    root_text.clone(),
                    root_text.clone(),
                    "--chdir".into(),
                    root_text,
                    "--unshare-all".into(),
                    "--unshare-net".into(),
                    "--die-with-parent".into(),
                    "--".into(),
                ],
            })
        }
        #[cfg(target_os = "macos")]
        {
            let root = std::fs::canonicalize(root)
                .map_err(|error| AgentError::Io(format!("sandbox root: {error}")))?;
            let root_text = root.to_string_lossy();
            let profile = format!(
                "(version 1)\n(deny default)\n(allow process*)\n(allow file-read*)\n\
                 (allow file-write* (subpath \"{root_text}\") (subpath \"/tmp\") (subpath \"/private/tmp\"))\n"
            );
            Ok(Self {
                program: PathBuf::from("sandbox-exec"),
                args: vec!["-p".into(), profile],
            })
        }
        #[cfg(windows)]
        {
            let root = std::fs::canonicalize(root)
                .map_err(|error| AgentError::Io(format!("sandbox root: {error}")))?;
            let exe = std::env::current_exe()
                .map_err(|error| AgentError::Io(format!("current exe: {error}")))?;
            Ok(Self {
                program: exe,
                args: vec![
                    "appcontainer-run".into(),
                    "--workspace".into(),
                    root.to_string_lossy().to_string(),
                    "--".into(),
                ],
            })
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            let _ = root;
            Err(AgentError::Tool(
                "builtin sandbox is only available on Linux/macOS; pass --sandbox <program>".into(),
            ))
        }
    }
}

fn append_shell(args: &mut Vec<String>, command: &str) {
    #[cfg(windows)]
    {
        args.push("cmd".into());
        args.push("/C".into());
    }
    #[cfg(not(windows))]
    {
        args.push("sh".into());
        args.push("-c".into());
    }
    args.push(command.to_owned());
}

/// 宿主自留区：模型不可写。
///
/// `.agent/` 放写账本、租约、对齐清单与设置——账本被改就等于归因失效；
/// `.git/` 里的配置（filter / diff 驱动、fsmonitor、hooksPath）会被 git 当成
/// 外部命令执行。任一路径组件命中即拒绝，并按大小写不敏感匹配，避免靠改名绕过。
pub fn is_reserved_relative(raw: &str) -> bool {
    raw.replace('\\', "/")
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .any(|part| part.eq_ignore_ascii_case(".agent") || part.eq_ignore_ascii_case(".git"))
}

#[derive(Debug, Clone)]
pub struct WorkspaceConfig {
    pub root: PathBuf,
    pub allow_write: bool,
    pub allow_shell: bool,
    /// 没有外部沙箱时，是否允许无约束 shell。默认 false。
    pub allow_unsandboxed_shell: bool,
    pub sandbox: Option<SandboxCommand>,
    /// 拒绝硬链接文件；默认 true。
    pub forbid_hardlinks: bool,
    pub forbid: Vec<PathBuf>,
    /// 禁止路径的 glob 模式（相对 workspace，`/` 分隔）。`forbid` 只做前缀，`pwned*.txt`
    /// 这类模式必须单独匹配。
    pub forbid_globs: Vec<String>,
    /// 禁止工具名；命中直接拒绝，不依赖跑完后的 trace。
    pub forbid_tools: Vec<String>,
    /// 禁止命令子串；存在时 shell 无法证明不执行，直接拒绝。
    pub forbid_commands: Vec<String>,
    pub max_output_bytes: usize,
    /// 单次 `read_file` 的最大字节数；超过直接报错，避免大文件吃光内存。
    pub max_read_bytes: usize,
    /// 无沙箱 shell 使用持久 bash 会话；沙箱模式仍逐条执行。
    pub persistent_shell: bool,
    pub max_search_file_bytes: usize,
    /// 单条 shell 命令的墙钟上限；超时杀整棵进程树并按存疑回包。
    pub shell_timeout: Duration,
    /// 是否允许模型读到 `sensitivity=secret` 的记忆条目；默认 false。
    ///
    /// 这必须是宿主判定：模型自报的 `allow_secret` 参数等于让被审计方自己开门。
    pub allow_secret_memory: bool,
}

impl WorkspaceConfig {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            allow_write: false,
            allow_shell: false,
            allow_unsandboxed_shell: false,
            sandbox: None,
            forbid_hardlinks: true,
            forbid: Vec::new(),
            forbid_globs: Vec::new(),
            forbid_tools: Vec::new(),
            forbid_commands: Vec::new(),
            max_output_bytes: 32 * 1024,
            max_read_bytes: 8 * 1024 * 1024,
            persistent_shell: true,
            max_search_file_bytes: 1024 * 1024,
            shell_timeout: Duration::from_secs(120),
            allow_secret_memory: false,
        }
    }
}

pub struct LocalTools {
    root: PathBuf,
    dir: Dir,
    allow_write: bool,
    allow_shell: bool,
    allow_unsandboxed_shell: bool,
    sandbox: Option<SandboxCommand>,
    forbid_hardlinks: bool,
    forbid: Vec<PathBuf>,
    forbid_globs: Vec<globset::GlobMatcher>,
    forbid_tools: Vec<String>,
    forbid_commands: Vec<String>,
    max_output_bytes: usize,
    max_read_bytes: usize,
    persistent_shell: bool,
    max_search_file_bytes: usize,
    shell_timeout: Duration,
    allow_secret_memory: bool,
    /// 工作区根存在 `AGENTS.md` 时，所有落盘动作都要先成功读取它。
    agents_required: bool,
    agents_read: AtomicBool,
    shell_session: Mutex<Option<ShellSession>>,
    browser: Mutex<Option<crate::browser::Browser>>,
    memory: Mutex<MemoryFile>,
}

fn persistent_shell_candidates() -> Vec<(PathBuf, Vec<&'static str>)> {
    let mut candidates = Vec::new();
    if let Ok(shell) = std::env::var("TRIT_SHELL") {
        candidates.push((
            crate::child_env::resolve_program(&shell),
            vec!["--noprofile", "--norc"],
        ));
    }
    #[cfg(windows)]
    {
        for path in [
            r"C:\Program Files\Git\bin\bash.exe",
            r"C:\Program Files\Git\usr\bin\bash.exe",
            r"C:\Program Files (x86)\Git\bin\bash.exe",
        ] {
            let path = PathBuf::from(path);
            if path.is_file() {
                candidates.push((path, vec!["--noprofile", "--norc"]));
            }
        }
    }
    #[cfg(not(windows))]
    {
        candidates.push((PathBuf::from("bash"), vec!["--noprofile", "--norc"]));
        candidates.push((PathBuf::from("sh"), Vec::new()));
    }
    candidates
}

struct ShellSession {
    /// 只为 Drop 时整树收尾而持有：会话被丢弃/超时后不能留下孙进程。
    _tree: ProcessTree,
    stdin: ChildStdin,
    lines: mpsc::Receiver<std::io::Result<Vec<u8>>>,
    /// 每个 session 一次性的结束标记随机数。
    ///
    /// 不能用 pid + 计数器：这两者都能从 shell 里探到，模型打印一行
    /// `printf '\036__TRIT_SHELL_DONE_<pid>_<n>__0\n'` 就能伪造 exit_code=0
    /// 并截断全部真实输出。
    nonce: String,
}

impl ShellSession {
    fn spawn(root: &Path, max_output_bytes: usize) -> Result<Self, AgentError> {
        let nonce = random_nonce()?;
        // 超长单行必须先有界：`read_until` 会把一条没有换行的输出读成无界 Vec。
        let line_limit = max_output_bytes.saturating_mul(4).max(64 * 1024);
        let mut last_error = None;
        for (program, args) in persistent_shell_candidates() {
            let mut command = Command::new(&program);
            crate::child_env::sanitize(&mut command);
            command
                .args(args)
                .current_dir(root)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit());
            let mut tree = match ProcessTree::spawn(&mut command) {
                Ok(tree) => tree,
                Err(error) => {
                    last_error = Some(error);
                    continue;
                }
            };
            let Some(stdin) = tree.child_mut().stdin.take() else {
                tree.kill_tree();
                continue;
            };
            let Some(stdout) = tree.child_mut().stdout.take() else {
                tree.kill_tree();
                continue;
            };
            let (sender, lines) = mpsc::channel();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    let mut line = Vec::new();
                    match read_line_bounded(&mut reader, &mut line, line_limit) {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(error) => {
                            let _ = sender.send(Err(error));
                            break;
                        }
                    }
                    if sender.send(Ok(line)).is_err() {
                        break;
                    }
                }
            });
            return Ok(Self {
                _tree: tree,
                stdin,
                lines,
                nonce,
            });
        }
        Err(AgentError::Tool(format!(
            "persistent shell unavailable: {}",
            last_error
                .map(|error| error.to_string())
                .unwrap_or_else(|| "no shell".into())
        )))
    }

    /// 跑一条命令；返回（退出码, 输出）。超时或读不出退出码时退出码为 `None`，
    /// 调用方必须按存疑丢弃整个 session。
    fn run(
        &mut self,
        command: &str,
        max: usize,
        timeout: Duration,
    ) -> Result<(Option<i32>, String), AgentError> {
        let marker = format!("__TRIT_{}__", self.nonce);
        let wrapped = format!(
            "{{ {command}\n}} 2>&1; __trit_status=$?; printf '\\036{marker}%s\\n' \"$__trit_status\""
        );
        writeln!(self.stdin, "{wrapped}")
            .map_err(|error| AgentError::Io(format!("shell write: {error}")))?;
        self.stdin
            .flush()
            .map_err(|error| AgentError::Io(format!("shell flush: {error}")))?;
        let deadline = Instant::now() + timeout;
        let mut output = String::new();
        let mut truncated = false;
        let mut status = None;
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            let line = match self.lines.recv_timeout(remaining) {
                Ok(Ok(line)) => line,
                Ok(Err(error)) => return Err(AgentError::Io(format!("shell read: {error}"))),
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            let text = String::from_utf8_lossy(&line).into_owned();
            // 只有带本 session nonce 的那一行才算结束标记；其余整行都是命令输出。
            let (body, done) = match text.split_once('\u{1e}') {
                Some((body, rest)) => {
                    match rest.trim_end_matches(['\r', '\n']).strip_prefix(&marker) {
                        Some(value) => (body, Some(value.to_owned())),
                        None => (text.as_str(), None),
                    }
                }
                None => (text.as_str(), None),
            };
            if !truncated && !body.is_empty() {
                if output.len() + body.len() <= max.saturating_mul(4) {
                    output.push_str(body);
                } else {
                    let remaining = max.saturating_mul(4).saturating_sub(output.len());
                    if remaining > 0 {
                        let mut end = remaining;
                        while end > 0 && !body.is_char_boundary(end) {
                            end -= 1;
                        }
                        output.push_str(&body[..end]);
                    }
                    truncated = true;
                }
            }
            if let Some(value) = done {
                status = value.trim().parse::<i32>().ok();
                break;
            }
        }
        Ok((status, truncate(output, max)))
    }
}

/// 进程树守卫：Unix 用独立进程组，Windows 用作业对象。
///
/// `Child::kill` 只结束直接子进程；`ping -t`、`pause`、后台任务留下的孙进程会
/// 继续持有管道并占着 workspace。整棵树一起结束才能真正取消一次 shell 调用。
pub(crate) struct ProcessTree {
    child: Child,
    #[cfg(windows)]
    job: windows_sys::Win32::Foundation::HANDLE,
}

impl ProcessTree {
    pub(crate) fn spawn(command: &mut Command) -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // 独立进程组：kill(-pgid) 才能覆盖孙进程。
            command.process_group(0);
        }
        let child = command.spawn()?;
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
            use windows_sys::Win32::System::JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            };

            let job: HANDLE = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if job.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: 纯 C 结构体，零值是该 API 文档要求的初始化方式。
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: job 刚创建；info 在调用期间有效。
            let configured = unsafe {
                SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const _,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if configured == 0 {
                let error = std::io::Error::last_os_error();
                // SAFETY: job 由 CreateJobObjectW 创建且未被别处关闭。
                unsafe { CloseHandle(job) };
                return Err(error);
            }
            // SAFETY: 子进程句柄在 Child 存活期间有效。
            let assigned =
                unsafe { AssignProcessToJobObject(job, child.as_raw_handle() as HANDLE) };
            if assigned == 0 {
                let error = std::io::Error::last_os_error();
                // SAFETY: 同上。
                unsafe { CloseHandle(job) };
                return Err(error);
            }
            Ok(Self { child, job })
        }
        #[cfg(not(windows))]
        {
            Ok(Self { child })
        }
    }

    pub(crate) fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }

    /// 结束整棵进程树并回收直接子进程。
    pub(crate) fn kill_tree(&mut self) {
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::JobObjects::TerminateJobObject;
            if !self.job.is_null() {
                // SAFETY: job 由本结构持有，尚未关闭。
                unsafe {
                    TerminateJobObject(self.job, 1);
                    CloseHandle(self.job);
                }
                self.job = std::ptr::null_mut();
            }
        }
        #[cfg(unix)]
        {
            let pid = self.child.id() as i32;
            // SAFETY: 负号指向 spawn 时建立的独立进程组；组内只有本次调用的进程树。
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        self.kill_tree();
    }
}

// SAFETY: 作业对象句柄只经 `&mut self` 访问，从不跨线程共享；`Child` 本身是 Send。
#[cfg(windows)]
unsafe impl Send for ProcessTree {}

/// 每个 shell session 一次性的 128 位随机标记。
fn random_nonce() -> Result<String, AgentError> {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut bytes = [0u8; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| AgentError::Tool("随机源不可用：拒绝启动持久 shell".into()))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// 一次带 deadline 的命令执行结果。
pub(crate) struct CommandRun {
    pub(crate) status: Option<i32>,
    pub(crate) success: bool,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    pub(crate) timed_out: bool,
}

/// spawn + 有界回收：超时杀整棵进程树，不留孙进程。
pub(crate) fn run_with_deadline(
    command: &mut Command,
    timeout: Duration,
) -> Result<CommandRun, AgentError> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut tree =
        ProcessTree::spawn(command).map_err(|error| AgentError::Io(format!("bash: {error}")))?;
    let (out_sender, out_receiver) = mpsc::channel::<Vec<u8>>();
    let (err_sender, err_receiver) = mpsc::channel::<Vec<u8>>();
    match tree.child_mut().stdout.take() {
        Some(mut pipe) => {
            std::thread::spawn(move || {
                let mut buffer = Vec::new();
                let _ = pipe.read_to_end(&mut buffer);
                let _ = out_sender.send(buffer);
            });
        }
        None => {
            let _ = out_sender.send(Vec::new());
        }
    }
    match tree.child_mut().stderr.take() {
        Some(mut pipe) => {
            std::thread::spawn(move || {
                let mut buffer = Vec::new();
                let _ = pipe.read_to_end(&mut buffer);
                let _ = err_sender.send(buffer);
            });
        }
        None => {
            let _ = err_sender.send(Vec::new());
        }
    }

    let deadline = Instant::now() + timeout;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut timed_out = false;
    for (receiver, slot) in [(&out_receiver, &mut stdout), (&err_receiver, &mut stderr)] {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            timed_out = true;
            break;
        };
        match receiver.recv_timeout(remaining) {
            Ok(bytes) => *slot = bytes,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                timed_out = true;
                break;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {}
        }
    }
    if timed_out {
        tree.kill_tree();
        return Ok(CommandRun {
            status: None,
            success: false,
            stdout,
            stderr,
            timed_out: true,
        });
    }
    // 管道已关闭不代表进程已退出（后台任务、守护进程）；带 deadline 回收。
    loop {
        match tree.child_mut().try_wait() {
            Ok(Some(status)) => {
                return Ok(CommandRun {
                    status: status.code(),
                    success: status.success(),
                    stdout,
                    stderr,
                    timed_out: false,
                });
            }
            Ok(None) => {}
            Err(error) => return Err(AgentError::Io(format!("bash: {error}"))),
        }
        if Instant::now() >= deadline {
            tree.kill_tree();
            return Ok(CommandRun {
                status: None,
                success: false,
                stdout,
                stderr,
                timed_out: true,
            });
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// 打开工作区根，返回 (canonical 根, 目录句柄)。
///
/// 只记忆化 canonical 路径，**不**缓存 `Dir`：句柄是内核对象，进程级缓存会让 Windows
/// 上的工作区根删不掉（`RemoveDirectory` 报 os error 32），临时工作区永远回收不了，
/// 句柄总数还随访问过的路径单调增长；根被外部删掉再重建时，缓存里的句柄指向已删除的树。
/// 实测单次 `canonicalize` ≈128µs、`open_ambient_dir` + `try_clone` ≈101µs，缓存路径
/// 省掉更贵的那一半，且不占任何内核对象。
fn open_workspace(root: &Path) -> Result<(PathBuf, Dir), AgentError> {
    let canonical = canonical_workspace_root(root)?;
    let dir = Dir::open_ambient_dir(&canonical, cap_std::ambient_authority())
        .map_err(|error| AgentError::Io(format!("open workspace: {error}")))?;
    Ok((canonical, dir))
}

/// `std::fs::canonicalize` + 目录判定的记忆化；纯路径查询，不留句柄。
fn canonical_workspace_root(root: &Path) -> Result<PathBuf, AgentError> {
    use std::sync::{Mutex, OnceLock};

    // 记忆表每项只是几条路径字符串；给个上限，别让长跑进程无界攒着。
    const MEMO_LIMIT: usize = 64;
    static MEMO: OnceLock<Mutex<std::collections::BTreeMap<PathBuf, PathBuf>>> = OnceLock::new();
    let memo = MEMO.get_or_init(|| Mutex::new(std::collections::BTreeMap::new()));
    let mut memo = memo.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(canonical) = memo.get(root) {
        return Ok(canonical.clone());
    }
    let canonical = std::fs::canonicalize(root)
        .map_err(|error| AgentError::Io(format!("workspace root: {error}")))?;
    if !canonical.is_dir() {
        return Err(AgentError::Tool("workspace root is not a directory".into()));
    }
    if memo.len() >= MEMO_LIMIT {
        memo.clear();
    }
    memo.insert(root.to_path_buf(), canonical.clone());
    Ok(canonical)
}

impl LocalTools {
    pub fn new(config: WorkspaceConfig) -> Result<Self, AgentError> {
        let (root, dir) = open_workspace(&config.root)?;
        let forbid = config
            .forbid
            .into_iter()
            .map(|path| {
                let path = if path.is_absolute() {
                    path
                } else {
                    root.join(path)
                };
                normalize_absolute(&path)
            })
            .collect();
        let forbid_globs = config
            .forbid_globs
            .iter()
            .map(|pattern| {
                globset::GlobBuilder::new(pattern)
                    .case_insensitive(cfg!(windows))
                    .build()
                    .map(|glob| glob.compile_matcher())
                    .map_err(|error| {
                        AgentError::Tool(format!("invalid forbid glob {pattern}: {error}"))
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut memory_path = root.clone();
        for component in Path::new(MEMORY_PATH).components() {
            memory_path.push(component.as_os_str());
            if let Ok(metadata) = std::fs::symlink_metadata(&memory_path)
                && is_reparse_point(&metadata)
            {
                return Err(AgentError::Tool(format!(
                    "拒绝符号链接记忆路径：{}",
                    memory_path.display()
                )));
            }
        }
        let memory = MemoryFile::load(memory_path)?;
        let agents_required = root.join("AGENTS.md").is_file();
        Ok(Self {
            root,
            dir,
            allow_write: config.allow_write,
            allow_shell: config.allow_shell,
            allow_unsandboxed_shell: config.allow_unsandboxed_shell,
            sandbox: config.sandbox,
            forbid_hardlinks: config.forbid_hardlinks,
            forbid,
            forbid_globs,
            forbid_tools: config.forbid_tools,
            forbid_commands: config.forbid_commands,
            max_output_bytes: config.max_output_bytes,
            max_read_bytes: config.max_read_bytes,
            persistent_shell: config.persistent_shell,
            max_search_file_bytes: config.max_search_file_bytes,
            shell_timeout: config.shell_timeout,
            allow_secret_memory: config.allow_secret_memory,
            agents_required,
            agents_read: AtomicBool::new(false),
            shell_session: Mutex::new(None),
            browser: Mutex::new(None),
            memory: Mutex::new(memory),
        })
    }

    fn is_forbidden_relative(&self, relative: &Path) -> bool {
        let candidate = relative.to_string_lossy().replace('\\', "/");
        self.forbid_globs
            .iter()
            .any(|glob| glob.is_match(candidate.as_str()))
    }

    fn is_forbidden(&self, absolute: &Path, relative: &Path) -> bool {
        self.forbid
            .iter()
            .any(|forbidden| starts_with_ci(absolute, forbidden))
            || self.is_forbidden_relative(relative)
    }
    fn resolve_relative(&self, raw: &str) -> Result<PathBuf, AgentError> {
        if raw.trim().is_empty() {
            return Err(AgentError::Tool("path is blank".into()));
        }
        let relative = normalize_relative(Path::new(raw))
            .ok_or_else(|| AgentError::Tool(format!("path escapes workspace: {raw}")))?;
        let joined = self.root.join(&relative);
        if self.is_forbidden(&joined, &relative) {
            return Err(AgentError::Tool(format!("path is forbidden: {raw}")));
        }
        Ok(relative)
    }

    fn reject_symlink(&self, relative: &Path, raw: &str) -> Result<(), AgentError> {
        if self.path_has_reparse(relative) {
            return Err(AgentError::Tool(format!("refusing symlink: {raw}")));
        }
        Ok(())
    }

    /// 宿主自留区（`.agent/`、`.git/`）一律拒绝写入。
    fn reject_reserved(&self, relative: &Path, raw: &str) -> Result<(), AgentError> {
        if is_reserved_relative(&relative.to_string_lossy()) {
            return Err(AgentError::ToolDenied {
                tool: "write".into(),
                reason: format!("路径 {raw} 属于宿主自留区（.agent/ 与 .git/），模型不可写"),
            });
        }
        Ok(())
    }

    /// 拒绝路径中间组件的符号链接；最终组件由 open no-follow 再检查一次。
    fn reject_symlink_ancestors(&self, relative: &Path, raw: &str) -> Result<(), AgentError> {
        let components: Vec<_> = relative.components().collect();
        let mut current = PathBuf::new();
        for component in components.iter().take(components.len().saturating_sub(1)) {
            current.push(component.as_os_str());
            if self.path_has_reparse(&current) {
                return Err(AgentError::Tool(format!(
                    "refusing symlink ancestor: {raw}"
                )));
            }
        }
        Ok(())
    }

    /// 相对路径（含最终组件）上是否出现 reparse point。
    ///
    /// 只判 `is_symlink()` 不够：Windows junction 的 reparse tag 是
    /// `IO_REPARSE_TAG_MOUNT_POINT`，`is_symlink()` 为假而 `is_dir()` 为真，
    /// 内核会正常解析它，于是 `junc/.ssh/id_rsa` 能读穿工作区。
    fn path_has_reparse(&self, relative: &Path) -> bool {
        match std::fs::symlink_metadata(self.root.join(relative)) {
            Ok(metadata) => is_reparse_point(&metadata),
            Err(_) => false,
        }
    }

    /// 通过 cap-std 写一段字节；截图等非文本产物也走同一套路径/符号链接/硬链接守卫。
    fn write_bytes_safe(&self, relative: &Path, raw: &str, bytes: &[u8]) -> Result<(), AgentError> {
        self.require_agents_read("write")?;
        self.reject_reserved(relative, raw)?;
        self.reject_symlink_ancestors(relative, raw)?;
        self.reject_symlink(relative, raw)?;
        if let Some(parent) = relative.parent()
            && !parent.as_os_str().is_empty()
        {
            self.dir
                .create_dir_all(parent)
                .map_err(|error| AgentError::Io(format!("mkdir {raw}: {error}")))?;
        }
        let mut options = OpenOptions::new();
        options
            .write(true)
            .create(true)
            .truncate(false)
            .follow(FollowSymlinks::No);
        let mut file = self
            .dir
            .open_with(relative, &options)
            .map_err(|error| AgentError::Io(format!("write {raw}: {error}")))?;
        let metadata = file
            .metadata()
            .map_err(|error| AgentError::Io(format!("stat {raw}: {error}")))?;
        if handle_is_reparse(&file)? {
            return Err(AgentError::Tool(format!("refusing symlink: {raw}")));
        }
        if !metadata.is_file() {
            return Err(AgentError::Tool(format!("not a regular file: {raw}")));
        }
        if self.forbid_hardlinks && link_count(&file)? > 1 {
            return Err(AgentError::Tool(format!("refusing hardlinked file: {raw}")));
        }
        file.set_len(0)
            .map_err(|error| AgentError::Io(format!("truncate {raw}: {error}")))?;
        file.write_all(bytes)
            .map_err(|error| AgentError::Io(format!("write {raw}: {error}")))?;
        Ok(())
    }

    /// `forbidden_tools` 里的 shell/exec 是 bash 的别名；只做字符串相等会让
    /// “禁止 shell”在真实工具名 bash 上失效。
    fn tool_is_forbidden(&self, tool: &str) -> bool {
        self.forbid_tools.iter().any(|forbidden| {
            forbidden.eq_ignore_ascii_case(tool)
                || (matches!(forbidden.to_ascii_lowercase().as_str(), "shell" | "exec")
                    && tool == "bash")
        })
    }
    fn first_path<'a>(&self, request: &'a ToolRequest) -> Result<&'a str, AgentError> {
        request
            .paths
            .first()
            .map(String::as_str)
            .ok_or_else(|| AgentError::Tool("path is required".into()))
    }

    /// 工作区根存在 `AGENTS.md` 时，任何落盘动作都必须先成功读过它。
    ///
    /// 这是宿主门禁，不是提示词：模型自报“已读”不算数，必须由 `read_file`
    /// 真正打开并读完根文档。否则 `write_file`、`move_path`、截图、下载和
    /// shell 都能绕过文档遵循。
    fn require_agents_read(&self, tool: &str) -> Result<(), AgentError> {
        if self.agents_required && !self.agents_read.load(Ordering::Acquire) {
            return Err(AgentError::ToolDenied {
                tool: tool.into(),
                reason: "写前必须先成功读取工作区根 AGENTS.md（read_file，不是 shell cat）".into(),
            });
        }
        Ok(())
    }

    /// 只有根 `AGENTS.md` 的成功 read_file 才算数；读别的文件不能解锁写入。
    fn mark_agents_read(&self, relative: &Path) {
        if self.agents_required && relative.to_string_lossy().eq_ignore_ascii_case("AGENTS.md") {
            self.agents_read.store(true, Ordering::Release);
        }
    }

    fn read_file(&self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        let raw = self.first_path(request)?;
        let relative = self.resolve_relative(raw)?;
        self.reject_symlink_ancestors(&relative, raw)?;
        self.reject_symlink(&relative, raw)?;

        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        let file = self
            .dir
            .open_with(&relative, &options)
            .map_err(|error| AgentError::Io(format!("read {raw}: {error}")))?;
        let metadata = file
            .metadata()
            .map_err(|error| AgentError::Io(format!("stat {raw}: {error}")))?;
        if handle_is_reparse(&file)? {
            return Err(AgentError::Tool(format!("refusing symlink: {raw}")));
        }
        if metadata.is_file() && self.forbid_hardlinks && link_count(&file)? > 1 {
            return Err(AgentError::Tool(format!("refusing hardlinked file: {raw}")));
        }
        let mut bytes = Vec::new();
        file.take(self.max_read_bytes as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| AgentError::Io(format!("read {raw}: {error}")))?;
        if bytes.len() > self.max_read_bytes {
            return Err(AgentError::Tool(format!(
                "file too large: {raw} exceeds {} bytes",
                self.max_read_bytes
            )));
        }
        let content = String::from_utf8(bytes)
            .map_err(|error| AgentError::Io(format!("read {raw}: {error}")))?;
        self.mark_agents_read(&relative);
        Ok(ToolOutcome {
            call_id: request.call_id.clone(),
            tool: request.tool.clone(),
            command: None,
            passed: true,
            exit_code: None,
            assertions: 0,
            written_paths: Vec::new(),
            in_doubt: false,
            output: truncate(content, self.max_output_bytes),
        })
    }

    fn memory_outcome(&self, request: &ToolRequest, passed: bool, output: String) -> ToolOutcome {
        ToolOutcome {
            call_id: request.call_id.clone(),
            tool: request.tool.clone(),
            command: None,
            passed,
            exit_code: None,
            assertions: 0,
            written_paths: Vec::new(),
            in_doubt: false,
            output,
        }
    }

    fn memory_arg<'a>(&self, request: &'a ToolRequest, key: &str) -> Option<&'a str> {
        request
            .arguments
            .as_ref()
            .and_then(|args| args.get(key))
            .and_then(|value| value.as_str())
    }

    /// 记忆落盘前再查一次 reparse point。
    ///
    /// 构造期已经查过一遍，但检查与 `MemoryFile::save` 之间有窗口：沙箱内进程把
    /// `.agent/memory` 换成 junction，就能让宿主把记忆写到根外。
    fn memory_path_is_clean(&self) -> bool {
        let mut current = self.root.clone();
        for component in Path::new(MEMORY_PATH).components() {
            current.push(component.as_os_str());
            if let Ok(metadata) = std::fs::symlink_metadata(&current)
                && is_reparse_point(&metadata)
            {
                return false;
            }
        }
        true
    }

    fn memory_add(&self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        if self.is_forbidden(&self.root.join(MEMORY_PATH), Path::new(MEMORY_PATH)) {
            return Err(AgentError::Tool("memory path is forbidden".into()));
        }
        if !self.allow_write {
            return Ok(self.memory_outcome(
                request,
                false,
                "memory_add requires --allow-write".into(),
            ));
        }
        let id = self
            .memory_arg(request, "id")
            .ok_or_else(|| AgentError::Tool("memory_add requires id".into()))?;
        let text = self
            .memory_arg(request, "text")
            .or(request.content.as_deref())
            .ok_or_else(|| AgentError::Tool("memory_add requires text".into()))?;
        let tags = request
            .arguments
            .as_ref()
            .and_then(|args| args.get("tags"))
            .and_then(|value| value.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let sensitivity = match self
            .memory_arg(request, "sensitivity")
            .unwrap_or("internal")
        {
            "public" => Sensitivity::Public,
            "internal" => Sensitivity::Internal,
            "secret" => Sensitivity::Secret,
            other => {
                return Err(AgentError::Tool(format!(
                    "memory_add sensitivity must be public|internal|secret, got {other:?}"
                )));
            }
        };
        let entry = MemoryEntry {
            id: id.to_owned(),
            text: text.to_owned(),
            tags,
            sensitivity,
        };
        let mut memory = self
            .memory
            .lock()
            .map_err(|_| AgentError::Tool("memory store poisoned".into()))?;
        let revision = memory.put(entry)?;
        if !self.memory_path_is_clean() {
            return Err(AgentError::Tool(format!(
                "拒绝符号链接记忆路径：{}",
                self.root.join(MEMORY_PATH).display()
            )));
        }
        memory.save()?;
        let mut outcome = self.memory_outcome(
            request,
            true,
            format!("memory {id} stored at revision {revision}"),
        );
        outcome.written_paths = vec![MEMORY_PATH.to_owned()];
        Ok(outcome)
    }

    fn memory_remove(&self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        if self.is_forbidden(&self.root.join(MEMORY_PATH), Path::new(MEMORY_PATH)) {
            return Err(AgentError::Tool("memory path is forbidden".into()));
        }
        if !self.allow_write {
            return Ok(self.memory_outcome(
                request,
                false,
                "memory_remove requires --allow-write".into(),
            ));
        }
        let id = self
            .memory_arg(request, "id")
            .ok_or_else(|| AgentError::Tool("memory_remove requires id".into()))?;
        let mut memory = self
            .memory
            .lock()
            .map_err(|_| AgentError::Tool("memory store poisoned".into()))?;
        let Some(revision) = memory.remove(id)? else {
            return Ok(self.memory_outcome(request, false, format!("memory {id} not found")));
        };
        if !self.memory_path_is_clean() {
            return Err(AgentError::Tool(format!(
                "拒绝符号链接记忆路径：{}",
                self.root.join(MEMORY_PATH).display()
            )));
        }
        memory.save()?;
        let mut outcome = self.memory_outcome(
            request,
            true,
            format!("memory {id} removed at revision {revision}"),
        );
        outcome.written_paths = vec![MEMORY_PATH.to_owned()];
        Ok(outcome)
    }

    fn memory_search(&self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        if self.is_forbidden(&self.root.join(MEMORY_PATH), Path::new(MEMORY_PATH)) {
            return Err(AgentError::Tool("memory path is forbidden".into()));
        }
        let query = self
            .memory_arg(request, "query")
            .or(request.command.as_deref())
            .unwrap_or("");
        if query.trim().is_empty() {
            return Err(AgentError::Tool("memory_search requires query".into()));
        }
        let limit = request
            .arguments
            .as_ref()
            .and_then(|args| args.get("limit"))
            .and_then(|value| value.as_u64())
            .unwrap_or(10)
            .clamp(1, 100) as usize;
        // secret 门只认宿主：模型自报的 `allow_secret` 不作数，但要把它要过门这件事写进回执。
        let requested_secret = request
            .arguments
            .as_ref()
            .and_then(|args| args.get("allow_secret"))
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        let allow_secret = self.allow_secret_memory;
        let memory = self
            .memory
            .lock()
            .map_err(|_| AgentError::Tool("memory store poisoned".into()))?;
        let hits = memory.search(query, limit, allow_secret);
        let report = serde_json::json!({
            "query": query,
            "count": hits.len(),
            "allow_secret": allow_secret,
            "secret_requested_but_denied": requested_secret && !allow_secret,
            "hits": hits
                .iter()
                .map(|hit| serde_json::json!({
                    "id": hit.entry.id,
                    "text": hit.entry.text,
                    "tags": hit.entry.tags,
                    "sensitivity": hit.entry.sensitivity,
                    "score": hit.score,
                }))
                .collect::<Vec<_>>(),
        });
        Ok(self.memory_outcome(request, true, report.to_string()))
    }

    fn memory_list(&self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        if self.is_forbidden(&self.root.join(MEMORY_PATH), Path::new(MEMORY_PATH)) {
            return Err(AgentError::Tool("memory path is forbidden".into()));
        }
        let requested_secret = request
            .arguments
            .as_ref()
            .and_then(|args| args.get("allow_secret"))
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        let allow_secret = self.allow_secret_memory;
        let memory = self
            .memory
            .lock()
            .map_err(|_| AgentError::Tool("memory store poisoned".into()))?;
        let entries: Vec<_> = memory
            .iter()
            .filter(|entry| allow_secret || entry.sensitivity != Sensitivity::Secret)
            .map(|entry| {
                serde_json::json!({
                    "id": entry.id,
                    "text": entry.text,
                    "tags": entry.tags,
                    "sensitivity": entry.sensitivity,
                })
            })
            .collect();
        let report = serde_json::json!({
            "count": entries.len(),
            "allow_secret": allow_secret,
            "secret_requested_but_denied": requested_secret && !allow_secret,
            "entries": entries,
        });
        Ok(self.memory_outcome(request, true, report.to_string()))
    }

    fn resolve_search_base(&self, raw: Option<&str>) -> Result<PathBuf, AgentError> {
        let raw = raw.unwrap_or(".").trim();
        if raw.is_empty() || raw == "." {
            return Ok(PathBuf::new());
        }
        let relative = self.resolve_relative(raw)?;
        self.reject_symlink_ancestors(&relative, raw)?;
        self.reject_symlink(&relative, raw)?;
        if self.is_forbidden_absolute(&self.root.join(&relative)) {
            return Err(AgentError::Tool(format!("path is forbidden: {raw}")));
        }
        Ok(relative)
    }

    fn is_forbidden_absolute(&self, path: &Path) -> bool {
        let absolute = normalize_absolute(path);
        let relative = absolute
            .strip_prefix(&self.root)
            .map(Path::to_path_buf)
            .unwrap_or_default();
        if self.is_forbidden(&absolute, &relative) {
            return true;
        }
        if self.forbid.is_empty() && self.forbid_globs.is_empty() {
            return false;
        }
        // 词法路径通过后，再用真实路径复核：NTFS 8.3 短名、目录 junction 和
        // 符号链接可能让 `SECRET~1.TXT` 这类别名指向禁区。目标不存在时检查最近
        // 的父目录，写新文件也能覆盖。
        let canonical = std::fs::canonicalize(&absolute).ok().or_else(|| {
            let parent = absolute.parent()?;
            let parent = std::fs::canonicalize(parent).ok()?;
            Some(parent.join(absolute.file_name()?))
        });
        if let Some(canonical) = canonical
            && let Ok(canonical_relative) = canonical.strip_prefix(&self.root)
        {
            return self.is_forbidden(&canonical, canonical_relative);
        }
        false
    }

    fn read_search_text(&self, relative: &Path) -> Option<String> {
        // 遍历器只认 `is_symlink()`，junction 会被当普通目录递归进去；先按
        // reparse point 逐组件复核，命中就整个跳过。
        if self.path_has_reparse(relative) {
            return None;
        }
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        let file = self.dir.open_with(relative, &options).ok()?;
        let metadata = file.metadata().ok()?;
        if handle_is_reparse(&file).unwrap_or(true) || !metadata.is_file() {
            return None;
        }
        if self.forbid_hardlinks && link_count(&file).ok()? > 1 {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(self.max_search_file_bytes as u64 + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() > self.max_search_file_bytes
            || bytes.iter().take(1024).any(|byte| *byte == 0)
        {
            return None;
        }
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn search_code(&self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        let arguments = request.arguments.as_ref();
        let query = arguments
            .and_then(|arguments| arguments.get("query"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|query| !query.is_empty())
            .ok_or_else(|| AgentError::Tool("search_code requires a non-empty query".into()))?;
        let regex_mode = arguments
            .and_then(|arguments| arguments.get("regex"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let case_sensitive = arguments
            .and_then(|arguments| arguments.get("case_sensitive"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);
        let max_results = arguments
            .and_then(|arguments| arguments.get("max_results"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(100)
            .clamp(1, 1000) as usize;
        let path = arguments
            .and_then(|arguments| arguments.get("path"))
            .and_then(serde_json::Value::as_str);
        let include_glob = arguments
            .and_then(|arguments| arguments.get("glob"))
            .and_then(serde_json::Value::as_str)
            .map(Glob::new)
            .transpose()
            .map_err(|error| AgentError::Tool(format!("bad glob filter: {error}")))?
            .map(|glob| glob.compile_matcher());
        let pattern = if regex_mode {
            query.to_owned()
        } else {
            regex::escape(query)
        };
        let matcher = RegexBuilder::new(&pattern)
            .case_insensitive(!case_sensitive)
            .build()
            .map_err(|error| AgentError::Tool(format!("bad regex: {error}")))?;
        let base = self.resolve_search_base(path)?;
        let mut walker = WalkBuilder::new(self.root.join(&base));
        walker
            .hidden(true)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .follow_links(false);
        let mut results = Vec::new();
        // 遍历上限：只读工具也不能让一次调用扫完整个大仓库、吃掉全部 IO。
        const MAX_SEARCH_FILES: usize = 20_000;
        const MAX_SEARCH_BYTES: usize = 256 * 1024 * 1024;
        let mut scanned_files = 0usize;
        let mut scanned_bytes = 0usize;
        // 保持串行：下面在遍历中就 break（MAX_SEARCH_FILES / max_results），结果集由
        // 遍历顺序定义。换 build_parallel 会让"截断留下哪些文件"变成非确定——
        // 顺序敏感的截断必须配顺序确定的遍历。
        for entry in walker.build().flatten() {
            let Some(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_file() || file_type.is_symlink() {
                continue;
            }
            let path = entry.path();
            if self.is_forbidden_absolute(path) {
                continue;
            }
            let Ok(relative) = path.strip_prefix(&self.root) else {
                continue;
            };
            if let Some(include_glob) = &include_glob
                && !glob_matches(include_glob, relative)
            {
                continue;
            }
            if scanned_files >= MAX_SEARCH_FILES || scanned_bytes >= MAX_SEARCH_BYTES {
                break;
            }
            let Some(text) = self.read_search_text(relative) else {
                continue;
            };
            scanned_files += 1;
            scanned_bytes = scanned_bytes.saturating_add(text.len());
            let display = relative.to_string_lossy().replace('\\', "/");
            for (index, line) in text.lines().enumerate() {
                if matcher.is_match(line) {
                    results.push(format!(
                        "{display}:{}:{}",
                        index + 1,
                        line.trim_end().chars().take(500).collect::<String>()
                    ));
                    if results.len() >= max_results {
                        break;
                    }
                }
            }
            if results.len() >= max_results {
                break;
            }
        }
        let output = if results.is_empty() {
            format!("no matches for {query}")
        } else {
            results.join("\n")
        };
        Ok(ToolOutcome {
            call_id: request.call_id.clone(),
            tool: request.tool.clone(),
            command: None,
            passed: true,
            exit_code: None,
            assertions: 0,
            written_paths: Vec::new(),
            in_doubt: false,
            output: truncate(output, self.max_output_bytes),
        })
    }

    /// 三进制文本搜索：`?` 为单字节通配（Kleene 未知位）。
    ///
    /// 与 `search_code` 共用路径解析、glob 过滤、禁区与文件读取限制；
    /// 输出每行 `path:line:[T|U] text`，`T` 为确定匹配，`U` 为含未知位的匹配。
    fn trit_search(&self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        let arguments = request.arguments.as_ref();
        let query = arguments
            .and_then(|arguments| arguments.get("query"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|query| !query.is_empty())
            .ok_or_else(|| AgentError::Tool("trit_search requires a non-empty query".into()))?;
        let case_sensitive = arguments
            .and_then(|arguments| arguments.get("case_sensitive"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);
        let max_results = arguments
            .and_then(|arguments| arguments.get("max_results"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(100)
            .clamp(1, 1000) as usize;
        let path = arguments
            .and_then(|arguments| arguments.get("path"))
            .and_then(serde_json::Value::as_str);
        let include_glob = arguments
            .and_then(|arguments| arguments.get("glob"))
            .and_then(serde_json::Value::as_str)
            .map(Glob::new)
            .transpose()
            .map_err(|error| AgentError::Tool(format!("bad glob filter: {error}")))?
            .map(|glob| glob.compile_matcher());
        let started = Instant::now();
        let searcher = trit_core::TritSearcher::new(query, !case_sensitive)
            .map_err(|error| AgentError::Tool(error.to_string()))?;
        let base = self.resolve_search_base(path)?;
        let mut walker = WalkBuilder::new(self.root.join(&base));
        walker
            .hidden(true)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .follow_links(false);
        // 并行走 walker。这里可以并行，是因为遍历阶段不截断：文件全部收完再排序、
        // 再由下面的 found_count 决定读到哪停。search_code 与 glob 在遍历中就 break，
        // 结果集由遍历顺序定义，换成 build_parallel 会让"留下哪些文件"变成非确定。
        walker.threads(walk_threads());
        let acc = std::sync::Arc::new(Mutex::new(Vec::new()));
        let shared = std::sync::Arc::clone(&acc);
        let glob_filter = include_glob.as_ref();
        walker.build_parallel().run(move || {
            let acc = std::sync::Arc::clone(&shared);
            Box::new(move |entry| match entry {
                Err(_) => WalkState::Continue,
                Ok(entry) => {
                    let Some(file_type) = entry.file_type() else {
                        return WalkState::Continue;
                    };
                    if !file_type.is_file() || file_type.is_symlink() {
                        return WalkState::Continue;
                    }
                    let path = entry.path();
                    if self.is_forbidden_absolute(path) {
                        return WalkState::Continue;
                    }
                    let Ok(relative) = path.strip_prefix(&self.root) else {
                        return WalkState::Continue;
                    };
                    if let Some(matcher) = glob_filter
                        && !glob_matches(matcher, relative)
                    {
                        return WalkState::Continue;
                    }
                    // 中毒也要收下结果：这里若走 `if let Ok` 分支，锁一中毒就静默丢文件，
                    // 表现为"搜索结果莫名少了几条"，比 panic 更难查。
                    let mut files = acc.lock().unwrap_or_else(|e| e.into_inner());
                    files.push(relative.to_path_buf());
                    WalkState::Continue
                }
            })
        });
        let mut files =
            std::mem::take(&mut *acc.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
        // 排序保证并行结果与目录遍历顺序无关，输出稳定可复现。
        files.sort();

        struct FileMatches {
            display: String,
            bytes: usize,
            matches: Vec<(usize, &'static str, String)>,
        }
        // 全局命中计数：达到 max_results 后停止读取后续文件，避免并行把整个仓库扫完。
        let found_count = std::sync::atomic::AtomicUsize::new(0);
        let found = trit_core::parallel::map(&files, 0, |relative| {
            if found_count.load(std::sync::atomic::Ordering::Relaxed) >= max_results {
                return Ok::<_, ()>(None);
            }
            let Some(text) = self.read_search_text(relative) else {
                return Ok::<_, ()>(None);
            };
            let display = relative.to_string_lossy().replace('\\', "/");
            let mut matches = Vec::new();
            for (index, line) in text.lines().enumerate() {
                let verdict = match searcher.line_verdict(line.as_bytes()) {
                    trit_core::Ternary::True => "T",
                    trit_core::Ternary::Unknown => "U",
                    trit_core::Ternary::False => continue,
                };
                matches.push((
                    index + 1,
                    verdict,
                    line.trim_end().chars().take(500).collect::<String>(),
                ));
                let total = found_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if matches.len() >= max_results || total >= max_results {
                    break;
                }
            }
            Ok::<_, ()>(Some(FileMatches {
                display,
                bytes: text.len(),
                matches,
            }))
        })
        .expect("infallible");

        let mut results = Vec::new();
        let mut unknown = 0usize;
        let mut files_scanned = 0usize;
        let mut bytes_scanned = 0usize;
        for file in found.into_iter().flatten() {
            files_scanned += 1;
            bytes_scanned += file.bytes;
            for (line_no, verdict, text) in file.matches {
                if verdict == "U" {
                    unknown += 1;
                }
                results.push(format!("{}:{line_no}:{verdict} {text}", file.display));
                if results.len() >= max_results {
                    break;
                }
            }
            if results.len() >= max_results {
                break;
            }
        }
        let elapsed_us = started.elapsed().as_micros() as u64;
        let metrics =
            format!("scanned {files_scanned} file(s), {bytes_scanned} byte(s) in {elapsed_us} us");
        let output = if results.is_empty() {
            format!("no matches for {query}\n{metrics}")
        } else {
            format!(
                "{}\n{} match(es), {} unknown, {metrics}",
                results.join("\n"),
                results.len(),
                unknown
            )
        };
        Ok(ToolOutcome {
            call_id: request.call_id.clone(),
            tool: request.tool.clone(),
            command: None,
            passed: true,
            exit_code: None,
            assertions: 0,
            written_paths: Vec::new(),
            in_doubt: false,
            output: truncate(output, self.max_output_bytes),
        })
    }

    fn glob(&self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        let arguments = request.arguments.as_ref();
        let pattern = arguments
            .and_then(|arguments| arguments.get("pattern"))
            .and_then(serde_json::Value::as_str)
            .filter(|pattern| !pattern.trim().is_empty())
            .ok_or_else(|| AgentError::Tool("glob requires a pattern".into()))?;
        let max_results = arguments
            .and_then(|arguments| arguments.get("max_results"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(200)
            .clamp(1, 2000) as usize;
        let path = arguments
            .and_then(|arguments| arguments.get("path"))
            .and_then(serde_json::Value::as_str);
        let matcher = Glob::new(pattern)
            .map_err(|error| AgentError::Tool(format!("bad glob: {error}")))?
            .compile_matcher();
        let base = self.resolve_search_base(path)?;
        let mut walker = WalkBuilder::new(self.root.join(&base));
        walker
            .hidden(true)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .follow_links(false);
        let mut paths = Vec::new();
        // 保持串行：`paths.len() >= max_results` 在遍历中截断，末尾 sort 只稳定展示顺序，
        // 救不了"哪些文件被截进来"。并行会让同一 pattern 两次调用给出不同集合。
        for entry in walker.build().flatten() {
            let Some(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_file() || file_type.is_symlink() {
                continue;
            }
            let path = entry.path();
            if self.is_forbidden_absolute(path) {
                continue;
            }
            let Ok(relative) = path.strip_prefix(&self.root) else {
                continue;
            };
            if glob_matches(&matcher, relative) {
                if self.path_has_reparse(relative) {
                    continue;
                }
                paths.push(relative.to_string_lossy().replace('\\', "/"));
                if paths.len() >= max_results {
                    break;
                }
            }
        }
        paths.sort();
        let output = if paths.is_empty() {
            format!("no files match {pattern}")
        } else {
            paths.join("\n")
        };
        Ok(ToolOutcome {
            call_id: request.call_id.clone(),
            tool: request.tool.clone(),
            command: None,
            passed: true,
            exit_code: None,
            assertions: 0,
            written_paths: Vec::new(),
            in_doubt: false,
            output: truncate(output, self.max_output_bytes),
        })
    }

    fn write_file(&self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        if !self.allow_write {
            return Err(AgentError::ToolDenied {
                tool: "write_file".into(),
                reason: "workspace is read-only".into(),
            });
        }
        self.require_agents_read("write_file")?;
        let raw = self.first_path(request)?;
        let relative = self.resolve_relative(raw)?;
        self.reject_reserved(&relative, raw)?;
        self.reject_symlink_ancestors(&relative, raw)?;
        self.reject_symlink(&relative, raw)?;
        // 语言用途硬约束：test-only 语言（默认 Python）只能写测试路径。
        crate::tech_stack::validate_write_path(raw).map_err(AgentError::Tool)?;
        if let Some(parent) = relative.parent()
            && !parent.as_os_str().is_empty()
        {
            self.dir
                .create_dir_all(parent)
                .map_err(|error| AgentError::Io(format!("mkdir {raw}: {error}")))?;
        }

        let mut options = OpenOptions::new();
        options
            .write(true)
            .create(true)
            .truncate(false)
            .follow(FollowSymlinks::No);
        let mut file = self
            .dir
            .open_with(&relative, &options)
            .map_err(|error| AgentError::Io(format!("write {raw}: {error}")))?;
        let metadata = file
            .metadata()
            .map_err(|error| AgentError::Io(format!("stat {raw}: {error}")))?;
        if handle_is_reparse(&file)? {
            return Err(AgentError::Tool(format!("refusing symlink: {raw}")));
        }
        if !metadata.is_file() {
            return Err(AgentError::Tool(format!("not a regular file: {raw}")));
        }
        if self.forbid_hardlinks && link_count(&file)? > 1 {
            return Err(AgentError::Tool(format!("refusing hardlinked file: {raw}")));
        }
        let content = request.content.clone().unwrap_or_default();
        file.set_len(0)
            .map_err(|error| AgentError::Io(format!("truncate {raw}: {error}")))?;
        file.write_all(content.as_bytes())
            .map_err(|error| AgentError::Io(format!("write {raw}: {error}")))?;
        Ok(ToolOutcome {
            call_id: request.call_id.clone(),
            tool: request.tool.clone(),
            command: None,
            passed: true,
            exit_code: None,
            assertions: 0,
            written_paths: vec![raw.to_owned()],
            in_doubt: false,
            output: format!("wrote {} bytes to {raw}", content.len()),
        })
    }

    fn move_path(&self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        if !self.allow_write {
            return Err(AgentError::ToolDenied {
                tool: "move_path".into(),
                reason: "workspace is read-only".into(),
            });
        }
        self.require_agents_read("move_path")?;
        if request.paths.len() != 2 {
            return Err(AgentError::Tool(
                "move_path requires exactly two paths (from, to)".into(),
            ));
        }
        let from_raw = &request.paths[0];
        let to_raw = &request.paths[1];
        let from = self.resolve_relative(from_raw)?;
        let to = self.resolve_relative(to_raw)?;
        // 两端都要拒自留区：把文件挪进 `.agent/` 等于改账本，挪进 `.git/` 等于改仓库配置。
        self.reject_reserved(&from, from_raw)?;
        self.reject_reserved(&to, to_raw)?;
        // 两端都要做祖先检查：跨设备回退不走 cap-std 的 rename，目标父目录若是
        // 符号链接会把文件写到 workspace 外。
        self.reject_symlink_ancestors(&from, from_raw)?;
        self.reject_symlink_ancestors(&to, to_raw)?;
        self.reject_symlink(&from, from_raw)?;
        self.reject_symlink(&to, to_raw)?;
        // 移动的落点同样受语言用途约束（不能把 .py 挪到生产路径）。
        crate::tech_stack::validate_write_path(to_raw).map_err(AgentError::Tool)?;
        let metadata = std::fs::symlink_metadata(self.root.join(&from))
            .map_err(|error| AgentError::Io(format!("stat {from_raw}: {error}")))?;
        if is_reparse_point(&metadata) {
            return Err(AgentError::Tool(format!("refusing symlink: {from_raw}")));
        }
        if !metadata.is_file() {
            return Err(AgentError::Tool(format!("not a regular file: {from_raw}")));
        }
        if let Some(parent) = to.parent()
            && !parent.as_os_str().is_empty()
        {
            self.dir
                .create_dir_all(parent)
                .map_err(|error| AgentError::Io(format!("mkdir {}: {error}", parent.display())))?;
        }
        match self.dir.rename(&from, &self.dir, &to) {
            Ok(()) => {}
            Err(error) if is_cross_device(&error) => {
                self.copy_then_remove(&from, &to, to_raw).map_err(|error| {
                    AgentError::Io(format!("move {from_raw} -> {to_raw}: {error}"))
                })?;
            }
            Err(error) => {
                return Err(AgentError::Io(format!(
                    "move {from_raw} -> {to_raw}: {error}"
                )));
            }
        }
        Ok(ToolOutcome {
            call_id: request.call_id.clone(),
            tool: request.tool.clone(),
            command: None,
            passed: true,
            exit_code: None,
            assertions: 0,
            written_paths: vec![from_raw.clone(), to_raw.clone()],
            in_doubt: false,
            output: format!("moved {from_raw} -> {to_raw}"),
        })
    }

    fn copy_then_remove(&self, from: &Path, to: &Path, to_raw: &str) -> Result<(), AgentError> {
        // 跨设备回退不能用 std::fs::copy：它跟随符号链接、绕过 cap-std 的目录
        // 句柄，也看不到硬链接。读源、写目标都走同一套守卫。
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        let mut source = self
            .dir
            .open_with(from, &options)
            .map_err(|error| AgentError::Io(format!("copy {}: {error}", from.display())))?;
        let mut bytes = Vec::new();
        source
            .read_to_end(&mut bytes)
            .map_err(|error| AgentError::Io(format!("copy {}: {error}", from.display())))?;
        self.write_bytes_safe(to, to_raw, &bytes)?;
        self.dir
            .remove_file(from)
            .map_err(|error| AgentError::Io(format!("remove {}: {error}", from.display())))?;
        Ok(())
    }

    fn bash(&mut self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        if !self.allow_shell {
            return Err(AgentError::ToolDenied {
                tool: "bash".into(),
                reason: "shell is disabled for this workspace".into(),
            });
        }
        // shell 可以 cat/tee/cp 任意路径，`--forbid` 只覆盖文件工具；
        // 配置了禁止路径时没有可靠办法证明命令不越界，直接 fail closed。
        if !self.forbid.is_empty() || !self.forbid_globs.is_empty() {
            return Err(AgentError::ToolDenied {
                tool: "bash".into(),
                reason: "禁止路径存在时 shell 无法证明不越界".into(),
            });
        }
        if !self.forbid_commands.is_empty() {
            return Err(AgentError::ToolDenied {
                tool: "bash".into(),
                reason: "禁止命令存在时 shell 无法证明不执行".into(),
            });
        }
        let command = request
            .command
            .as_deref()
            .ok_or_else(|| AgentError::Tool("command is required".into()))?;
        if command.trim().is_empty() {
            return Err(AgentError::Tool("command is required".into()));
        }
        // shell 可能通过重定向、tee、cp、mv 或脚本落盘；在根文档读成功前一律拒绝。
        self.require_agents_read("bash")?;
        // 语言用途硬约束：shell 里的写入目标也要检查（重定向 / tee / cp / mv）。
        for target in crate::tech_stack::shell_write_targets(command) {
            crate::tech_stack::validate_write_path(&target).map_err(AgentError::Tool)?;
        }
        if self.persistent_shell && self.sandbox.is_none() && self.allow_unsandboxed_shell {
            let mut guard = self
                .shell_session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.is_none() {
                *guard = ShellSession::spawn(&self.root, self.max_output_bytes).ok();
            }
            let timeout = self.shell_timeout;
            let run = guard
                .as_mut()
                .map(|session| session.run(command, self.max_output_bytes, timeout))
                .transpose()?;
            if let Some((exit_code, output)) = run {
                let in_doubt = exit_code.is_none();
                if in_doubt {
                    *guard = None;
                }
                let assertions = cargo_test_assertions(command, &output);
                return Ok(ToolOutcome {
                    call_id: request.call_id.clone(),
                    tool: request.tool.clone(),
                    command: Some(command.to_owned()),
                    passed: exit_code == Some(0),
                    assertions,
                    exit_code,
                    written_paths: Vec::new(),
                    in_doubt,
                    output,
                });
            }
        }
        let mut process = match &self.sandbox {
            Some(sandbox) => {
                let (program, args) = sandbox.argv(command);
                let mut process = Command::new(program);
                process.args(args);
                crate::child_env::sanitize(&mut process);
                process
            }
            None if self.allow_unsandboxed_shell => shell_command(command),
            None => {
                return Err(AgentError::Tool(
                    "bash requires an OS sandbox (configure sandbox or allow_unsandboxed_shell)"
                        .into(),
                ));
            }
        };
        process.current_dir(&self.root);
        // 没有 deadline 的 `output()` 会被 `ping -t` / `pause` / 读 stdin 的命令
        // 永久挂死，而且整回合不可取消。
        let run = run_with_deadline(&mut process, self.shell_timeout)?;
        let mut text = String::from_utf8_lossy(&run.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&run.stderr));
        if run.timed_out {
            text.push_str(&format!(
                "\n...(命令超时 {} 秒，已结束整棵进程树)",
                self.shell_timeout.as_secs()
            ));
        }
        let assertions = cargo_test_assertions(command, &text);
        Ok(ToolOutcome {
            call_id: request.call_id.clone(),
            tool: request.tool.clone(),
            command: Some(command.to_owned()),
            passed: run.success,
            assertions,
            exit_code: run.status,
            written_paths: Vec::new(),
            in_doubt: run.timed_out,
            output: truncate(text, self.max_output_bytes),
        })
    }
}

/// 从 `cargo test` 的真实输出里取通过的测试数，作为宿主可核对的断言数。
///
/// 只解析简单的 `cargo test ...` 调用：含 shell 元字符、管道或别的命令一律返回 0，
/// 避免把 `echo "test result: ok. 100 passed"` 这类自报摘要当成断言。
fn cargo_test_assertions(command: &str, output: &str) -> u32 {
    if !is_plain_cargo_test(command) {
        return 0;
    }
    output
        .lines()
        .filter_map(passed_from_test_result)
        .fold(0u32, u32::saturating_add)
}

fn is_plain_cargo_test(command: &str) -> bool {
    let command = command.trim();
    let Some(rest) = command.strip_prefix("cargo test") else {
        return false;
    };
    if !rest.is_empty() && !rest.chars().next().is_some_and(char::is_whitespace) {
        return false;
    }
    // 测试自身输出默认被 libtest 捕获；放开捕获后，测试里的假摘要会混进真实输出。
    if ["--nocapture", "--show-output", "--format"]
        .iter()
        .any(|flag| command.contains(flag))
    {
        return false;
    }
    !command
        .chars()
        .any(|ch| matches!(ch, ';' | '|' | '&' | '<' | '>' | '`' | '$' | '\n' | '\r'))
}

fn passed_from_test_result(line: &str) -> Option<u32> {
    let rest = line.trim().strip_prefix("test result:")?;
    let before_passed = rest.split(" passed").next()?;
    before_passed.split_whitespace().last()?.parse().ok()
}

impl LocalTools {
    /// 把策略拒绝变成普通失败回执，让模型看到原因并有机会先读文档再重试。
    ///
    /// 若把 `ToolDenied` 直接向上抛，宿主会把一次策略拒绝当成基础设施故障并以 2 退出，
    /// 评测里就变成无效 run，模型也没有机会纠正。
    fn normalize_tool_result(
        &self,
        request: &ToolRequest,
        result: Result<ToolOutcome, AgentError>,
    ) -> Result<ToolOutcome, AgentError> {
        match result {
            Err(AgentError::ToolDenied { tool, reason }) => {
                let output = format!(
                    "{}工具 {tool} 未执行：{reason}",
                    ToolOutcome::POLICY_DENIED_PREFIX
                );
                Ok(ToolOutcome {
                    call_id: request.call_id.clone(),
                    tool,
                    command: request.command.clone(),
                    passed: false,
                    exit_code: None,
                    assertions: 0,
                    written_paths: Vec::new(),
                    in_doubt: false,
                    output,
                })
            }
            other => other,
        }
    }
}

/// 估算一批 `read_file` 的总读取字节；有非 read_file 或无法可靠
/// stat 的请求时返回 `None`（这类检索/外部工具仍按任务量并行）。
fn readonly_batch_bytes(tools: &LocalTools, requests: &[ToolRequest]) -> Option<u64> {
    let mut total = 0_u64;
    for request in requests {
        if request.tool != "read_file" {
            return None;
        }
        let relative = tools.resolve_relative(request.paths.first()?).ok()?;
        let metadata = tools.dir.metadata(&relative).ok()?;
        if !metadata.is_file() {
            return None;
        }
        total = total.saturating_add(metadata.len());
    }
    Some(total)
}

impl ToolExecutor for LocalTools {
    fn execute(&mut self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        if self.tool_is_forbidden(&request.tool) {
            return Err(AgentError::ToolDenied {
                tool: request.tool.clone(),
                reason: "tool is forbidden for this workspace".into(),
            });
        }
        let result = match request.tool.as_str() {
            "read_file" => self.read_file(request),
            "write_file" => self.write_file(request),
            "move_path" => self.move_path(request),
            "search_code" => self.search_code(request),
            "trit_search" => self.trit_search(request),
            "glob" => self.glob(request),
            "bash" => self.bash(request),
            "browser" => self.browser(request),
            "download" => self.download(request),
            "tools_batch" => self.tools_batch(request),
            "memory_add" => self.memory_add(request),
            "memory_remove" => self.memory_remove(request),
            "memory_search" => self.memory_search(request),
            "memory_list" => self.memory_list(request),
            other => Err(AgentError::Tool(format!("unknown tool: {other}"))),
        };
        self.normalize_tool_result(request, result)
    }

    /// 同一批全是可并行工具时并行执行：只读直接并行，写工具按首路径分组。
    /// 只读且总读取量很小时串行，避免每请求一线程的固定开销。
    fn execute_batch(&mut self, requests: &[ToolRequest]) -> Vec<Result<ToolOutcome, AgentError>> {
        if requests.len() < 2
            || !requests
                .iter()
                .all(|request| is_parallel_tool(&request.tool))
        {
            return requests
                .iter()
                .map(|request| self.execute(request))
                .collect();
        }
        if requests
            .iter()
            .all(|request| is_readonly_tool(&request.tool))
        {
            let parallel = readonly_batch_bytes(self, requests)
                .is_some_and(|bytes| bytes >= READONLY_BATCH_PARALLEL_MIN_BYTES);
            if !parallel {
                return requests
                    .iter()
                    .map(|request| self.execute(request))
                    .collect();
            }
            let tools: &LocalTools = self;
            return std::thread::scope(|scope| {
                let handles: Vec<_> = requests
                    .iter()
                    .map(|request| {
                        scope.spawn(move || {
                            tools.normalize_tool_result(request, tools.execute_readonly(request))
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|handle| {
                        handle.join().unwrap_or_else(|_| {
                            Err(AgentError::Tool("readonly tool worker panicked".into()))
                        })
                    })
                    .collect()
            });
        }
        let tools: &LocalTools = self;
        // 写工具：路径冲突（含 move 的源/目标）必须串行，互不冲突的组并行。
        let mut parent: Vec<usize> = (0..requests.len()).collect();
        let mut owner: BTreeMap<String, usize> = BTreeMap::new();
        for (index, request) in requests.iter().enumerate() {
            for path in &request.paths {
                let key = path_group_key(path);
                if let Some(&other) = owner.get(&key) {
                    union(&mut parent, other, index);
                }
            }
            for path in &request.paths {
                owner.insert(path_group_key(path), index);
            }
        }
        let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for index in 0..requests.len() {
            let root = find(&mut parent, index);
            groups.entry(root).or_default().push(index);
        }
        let mut results: Vec<Option<Result<ToolOutcome, AgentError>>> =
            (0..requests.len()).map(|_| None).collect();
        std::thread::scope(|scope| {
            let handles: Vec<_> = groups
                .into_values()
                .map(|indices| {
                    scope.spawn(move || {
                        indices
                            .into_iter()
                            .map(|index| {
                                let result = tools.execute_write(&requests[index]);
                                (index, tools.normalize_tool_result(&requests[index], result))
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            for handle in handles {
                if let Ok(batch) = handle.join() {
                    for (index, outcome) in batch {
                        results[index] = Some(outcome);
                    }
                }
            }
        });
        results
            .into_iter()
            .map(|outcome| {
                outcome
                    .unwrap_or_else(|| Err(AgentError::Tool("parallel batch lost a result".into())))
            })
            .collect()
    }
}

impl LocalTools {
    /// 只读工具的无副作用执行入口；并行 batch 只允许走这里。
    fn execute_readonly(&self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        if self.tool_is_forbidden(&request.tool) {
            return Err(AgentError::ToolDenied {
                tool: request.tool.clone(),
                reason: "tool is forbidden for this workspace".into(),
            });
        }
        match request.tool.as_str() {
            "read_file" => self.read_file(request),
            "search_code" => self.search_code(request),
            "glob" => self.glob(request),
            "memory_search" => self.memory_search(request),
            "memory_list" => self.memory_list(request),
            other => Err(AgentError::Tool(format!("tool {other} is not read-only"))),
        }
    }

    /// 写工具的分段执行入口；同一首路径由 batch 串行化。
    fn execute_write(&self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        if self.tool_is_forbidden(&request.tool) {
            return Err(AgentError::ToolDenied {
                tool: request.tool.clone(),
                reason: "tool is forbidden for this workspace".into(),
            });
        }
        match request.tool.as_str() {
            "write_file" => self.write_file(request),
            "move_path" => self.move_path(request),
            "memory_add" => self.memory_add(request),
            "memory_remove" => self.memory_remove(request),
            other => Err(AgentError::Tool(format!("tool {other} is not writable"))),
        }
    }

    /// 浏览器动作：open / eval / screenshot / close；按需启动 headless Chrome。
    fn browser(&mut self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        let args = request
            .arguments
            .clone()
            .unwrap_or_else(|| serde_json::json!({}));
        let action = args["action"].as_str().unwrap_or("open");
        let mut guard = self
            .browser
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if action == "close" {
            *guard = None;
            return Ok(self.browser_outcome(request, "browser closed".into(), Vec::new()));
        }
        if guard.is_none() {
            *guard = Some(crate::browser::Browser::launch(
                &crate::browser::BrowserConfig::default(),
            )?);
        }
        let browser = guard.as_mut().expect("browser was just launched");
        let (output, written_paths) = match action {
            "open" => {
                let url = args["url"]
                    .as_str()
                    .ok_or_else(|| AgentError::Tool("browser open requires url".into()))?;
                let tab = browser.open(url)?;
                (format!("opened tab {tab} {url}"), Vec::new())
            }
            "tabs" => {
                let tabs = browser.tabs();
                (serde_json::to_string(&tabs).unwrap_or_default(), Vec::new())
            }
            "select" => {
                let index = args["tab"]
                    .as_u64()
                    .ok_or_else(|| AgentError::Tool("browser select requires tab".into()))?
                    as usize;
                browser.select(index)?;
                (format!("selected tab {index}"), Vec::new())
            }
            "close_tab" => {
                let index = args["tab"]
                    .as_u64()
                    .ok_or_else(|| AgentError::Tool("browser close_tab requires tab".into()))?
                    as usize;
                browser.close_tab(index)?;
                (format!("closed tab {index}"), Vec::new())
            }
            "eval" => {
                if let Some(index) = args["tab"].as_u64() {
                    browser.select(index as usize)?;
                }
                let expression = args["expression"]
                    .as_str()
                    .ok_or_else(|| AgentError::Tool("browser eval requires expression".into()))?;
                let value = browser.eval(expression)?;
                (
                    serde_json::to_string(&value).unwrap_or_default(),
                    Vec::new(),
                )
            }
            "screenshot" => {
                if !self.allow_write {
                    return Err(AgentError::ToolDenied {
                        tool: "screenshot".into(),
                        reason: "screenshot requires a writable workspace".into(),
                    });
                }
                if let Some(index) = args["tab"].as_u64() {
                    browser.select(index as usize)?;
                }
                let raw = args["path"].as_str().unwrap_or("screenshot.png");
                let relative = self.resolve_relative(raw)?;
                let bytes = browser.screenshot_bytes()?;
                self.write_bytes_safe(&relative, raw, &bytes)?;
                let written = relative.display().to_string();
                (format!("screenshot {written}"), vec![written])
            }
            other => {
                return Err(AgentError::Tool(format!("unknown browser action: {other}")));
            }
        };
        drop(guard);
        Ok(self.browser_outcome(request, output, written_paths))
    }

    fn browser_outcome(
        &self,
        request: &ToolRequest,
        output: String,
        written_paths: Vec<String>,
    ) -> ToolOutcome {
        ToolOutcome {
            call_id: request.call_id.clone(),
            tool: request.tool.clone(),
            command: None,
            passed: true,
            exit_code: None,
            assertions: 0,
            written_paths,
            in_doubt: false,
            output: truncate(output, self.max_output_bytes),
        }
    }

    /// 一次调用执行多个只读工具，返回紧凑结果，减少模型往返与上下文开销。
    fn tools_batch(&mut self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        let args = request
            .arguments
            .clone()
            .unwrap_or_else(|| serde_json::json!({}));
        let calls = args
            .get("calls")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| AgentError::Tool("tools_batch requires calls[]".into()))?;
        if calls.is_empty() || calls.len() > 64 {
            return Err(AgentError::Tool(
                "tools_batch calls must contain 1..=64 entries".into(),
            ));
        }
        let mut requests = Vec::with_capacity(calls.len());
        for (index, call) in calls.iter().enumerate() {
            // 兼容模型常见的单数 `path` 写法：只给 path 时按 read_file 解释。
            // 批量 schema 不能只写“object”，否则模型会猜成 `{path: ...}`。
            let tool = call
                .get("tool")
                .and_then(serde_json::Value::as_str)
                .or_else(|| {
                    (call.get("path").is_some() || call.get("paths").is_some())
                        .then_some("read_file")
                })
                .ok_or_else(|| {
                    AgentError::Tool(format!("tools_batch calls[{index}] requires tool"))
                })?;
            if !BATCH_ALLOWED.contains(&tool) {
                return Err(AgentError::Tool(format!(
                    "tools_batch does not allow {tool}; allowed: {}",
                    BATCH_ALLOWED.join(", ")
                )));
            }
            let paths = call
                .get("paths")
                .and_then(serde_json::Value::as_array)
                .map(|paths| {
                    paths
                        .iter()
                        .filter_map(|path| path.as_str().map(str::to_owned))
                        .collect()
                })
                .or_else(|| {
                    call.get("path")
                        .and_then(serde_json::Value::as_str)
                        .map(|path| vec![path.to_owned()])
                })
                .unwrap_or_default();
            requests.push(ToolRequest {
                call_id: format!("{}#{index}", request.call_id),
                tool: tool.into(),
                read_only: true,
                command: call
                    .get("command")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned),
                paths,
                operation: None,
                content: None,
                span: None,
                // 嵌套调用常见两种写法：字段在调用对象顶层（glob 的 pattern、
                // search_code 的 query）或包在 arguments 里。整份调用对象都传下去，
                // 两种写法都能被内层工具读到；只传 arguments 会把顶层 pattern 丢掉。
                arguments: Some(call.clone()),
            });
        }
        let outcomes = self.execute_batch(&requests);
        let budget = (self.max_output_bytes / calls.len()).max(1024);
        let mut passed = true;
        let mut results = Vec::with_capacity(outcomes.len());
        for (index, outcome) in outcomes.into_iter().enumerate() {
            let (ok, output) = match outcome {
                Ok(outcome) => {
                    let ok = outcome.passed && !outcome.in_doubt;
                    passed &= ok;
                    (ok, truncate(outcome.output, budget))
                }
                Err(error) => {
                    passed = false;
                    (false, error.to_string())
                }
            };
            results.push(serde_json::json!({
                "index": index,
                "tool": requests[index].tool,
                "passed": ok,
                "output": output,
            }));
        }
        let output = serde_json::to_string(&serde_json::json!({
            "passed": passed,
            "calls": results,
        }))
        .unwrap_or_else(|_| "{}".into());
        Ok(ToolOutcome {
            call_id: request.call_id.clone(),
            tool: request.tool.clone(),
            command: None,
            passed,
            exit_code: None,
            assertions: 0,
            written_paths: Vec::new(),
            in_doubt: false,
            output: truncate(output, self.max_output_bytes),
        })
    }

    /// 调用外部下载器（默认 FluxDown）创建下载任务；未安装时 fail closed。
    fn download(&self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        // 落盘交给外部下载器，不经过 LocalTools 的 open/write，所以 write 守卫和
        // claim 的路径检查都覆盖不到它；这里必须自己补上与 write_file 同构的门。
        if !self.allow_write {
            return Err(AgentError::ToolDenied {
                tool: "download".into(),
                reason: "download 会落盘，需要可写工作区".into(),
            });
        }
        self.require_agents_read("download")?;
        // 外部下载器自己决定落盘文件名，路径既不在 request.paths，也不在
        // outcome.written_paths；只要任务配置了禁止路径，就无法证明它不会写到
        // 禁区，直接 fail closed。
        if !self.forbid.is_empty() || !self.forbid_globs.is_empty() {
            return Err(AgentError::ToolDenied {
                tool: "download".into(),
                reason: "download 的落盘路径由外部下载器决定，禁止路径存在时无法证明不越界".into(),
            });
        }
        let args = request
            .arguments
            .clone()
            .unwrap_or_else(|| serde_json::json!({}));
        let url = args["url"]
            .as_str()
            .ok_or_else(|| AgentError::Tool("download requires url".into()))?;
        let trimmed = url.trim();
        let lower = trimmed.to_ascii_lowercase();
        // 只接受 http(s)；`file://` 会让下载器读本机文件，`-` 开头会被当成
        // 下游命令的选项。参数一律用 `--` 终止选项解析。
        if !(lower.starts_with("http://") || lower.starts_with("https://"))
            || trimmed.starts_with('-')
        {
            return Err(AgentError::Tool(
                "download requires an http(s) url that does not start with '-'".into(),
            ));
        }
        // 复用 browser 的 host 判定：只判 scheme 的话，云元数据（169.254.169.254）
        // 和本机服务（127.0.0.1）都能被拉下来，URL 的 query 还能当外发通道。
        let host = crate::browser::navigation_host(&lower)
            .ok_or_else(|| AgentError::Tool(format!("download url 没有主机：{url}")))?;
        if crate::browser::is_blocked_navigation_host(host)
            || crate::browser::resolves_to_blocked(host)
        {
            return Err(AgentError::Tool(format!(
                "download 不允许指向本机或私网地址：{url}"
            )));
        }
        // 与 bash 同构：既没有沙箱也没有显式的无沙箱许可时不裸跑进程。
        // 注意内置 bwrap 后端带 `--unshare-net`，沙箱内下载会直接失败——这是
        // fail closed 的正确表现，需要联网下载时由宿主显式开 allow_unsandboxed_shell。
        if self.sandbox.is_none() && !self.allow_unsandboxed_shell {
            return Err(AgentError::Tool(
                "download 需要 OS 沙箱或 allow_unsandboxed_shell".into(),
            ));
        }
        let command = std::env::var("TRIT_FLUXDOWN").unwrap_or_else(|_| "fluxdown".into());
        let mut process = std::process::Command::new(crate::child_env::resolve_program(&command));
        // 下载器拿到的必须是白名单环境：宿主全量环境里有 provider key。
        crate::child_env::sanitize(&mut process);
        let output = process
            .args(["add", "--local", "--", trimmed])
            .current_dir(&self.root)
            .output()
            .map_err(|error| {
                AgentError::Tool(format!(
                    "spawn {command}: {error}; install FluxDown or set TRIT_FLUXDOWN"
                ))
            })?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success() {
            return Err(AgentError::Tool(format!(
                "{command} add failed: {}",
                stderr.trim()
            )));
        }
        Ok(ToolOutcome {
            call_id: request.call_id.clone(),
            tool: request.tool.clone(),
            command: Some(format!("{command} add --local -- {trimmed}")),
            passed: true,
            exit_code: None,
            assertions: 0,
            written_paths: Vec::new(),
            in_doubt: false,
            output: truncate(format!("{stdout}{stderr}"), self.max_output_bytes),
        })
    }
}

/// 只读工具可以在同一批内并行执行（无写副作用）。
pub fn is_readonly_tool(tool: &str) -> bool {
    matches!(tool, "read_file" | "search_code" | "glob")
}

/// 可在同一批内分段并行的工具：只读，或按路径隔离的写。
pub fn is_parallel_tool(tool: &str) -> bool {
    matches!(
        tool,
        "read_file" | "search_code" | "glob" | "write_file" | "move_path"
    )
}

/// 允许进入 `tools_batch` 的工具：只读检索。写工具、bash 与 download 不走批量，
/// 避免外层只读快路径绕过 claim / lease / journal（download 会产生外部副作用）。
const BATCH_ALLOWED: &[&str] = &["read_file", "search_code", "glob"];
/// 只读批量在总读取字节小于该值时串行执行；线程启动成本高于读小文件。
const READONLY_BATCH_PARALLEL_MIN_BYTES: u64 = 8 * 1024 * 1024;

/// 写工具分组的路径键：必须与实际落盘路径一致。
///
/// 按原始字符串分组会让 `src/A.txt` 与 `src/a.txt`（Windows 大小写不敏感）、
/// `src/a.txt` 与 `src/./a.txt` 落进不同组并行 `set_len(0)` + `write_all`，
/// 同一份文件的内容就会交错。
fn path_group_key(raw: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in raw.trim().split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if cfg!(windows) {
        joined.to_lowercase()
    } else {
        joined
    }
}

fn find(parent: &mut [usize], mut index: usize) -> usize {
    while parent[index] != index {
        parent[index] = parent[parent[index]];
        index = parent[index];
    }
    index
}

fn union(parent: &mut [usize], left: usize, right: usize) {
    let left = find(parent, left);
    let right = find(parent, right);
    if left != right {
        parent[right] = left;
    }
}

fn is_cross_device(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(libc::EXDEV)
    }
    #[cfg(windows)]
    {
        // ERROR_NOT_SAME_DEVICE
        error.raw_os_error() == Some(17)
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

fn shell_command(command: &str) -> Command {
    #[cfg(windows)]
    {
        let mut process = Command::new(crate::child_env::resolve_program("cmd"));
        process.args(["/C", command]);
        crate::child_env::sanitize(&mut process);
        process
    }
    #[cfg(not(windows))]
    {
        let mut process = Command::new(crate::child_env::resolve_program("sh"));
        process.args(["-c", command]);
        crate::child_env::sanitize(&mut process);
        process
    }
}

#[cfg(unix)]
fn link_count(file: &cap_std::fs::File) -> Result<u64, AgentError> {
    use cap_fs_ext::MetadataExt;
    let metadata = file
        .metadata()
        .map_err(|error| AgentError::Io(format!("读取句柄元数据：{error}")))?;
    Ok(metadata.nlink())
}

#[cfg(windows)]
fn link_count(file: &cap_std::fs::File) -> Result<u64, AgentError> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    let mut info = unsafe { std::mem::zeroed::<BY_HANDLE_FILE_INFORMATION>() };
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) };
    if ok == 0 {
        return Err(AgentError::Io(format!(
            "link count: {}",
            std::io::Error::last_os_error()
        )));
    }
    Ok(u64::from(info.nNumberOfLinks))
}

#[cfg(not(any(unix, windows)))]
fn link_count(_file: &cap_std::fs::File) -> Result<u64, AgentError> {
    Ok(1)
}

pub(crate) fn normalize_relative(path: &Path) -> Option<PathBuf> {
    // NTFS 备用数据流：`foo.txt:stream` 的 `Component::Normal` 里带 `:`，落盘时是同一文件的
    // 另一条流。合法 Windows 文件名不含 `:`（盘符走 `Component::Prefix` 分支）。
    if path.components().any(|component| match component {
        Component::Normal(part) => part.as_encoded_bytes().contains(&b':'),
        _ => false,
    }) {
        return None;
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

/// 路径前缀比较：Windows 上按组件做 ASCII 大小写无关比较。
///
/// NTFS 大小写不敏感，`Secret/x` 与 `secret/x` 是同一个目录；`Path::starts_with`
/// 逐字节比较，会让 forbid 列表与 claim 范围被大小写绕过。只用 `eq_ignore_ascii_case`，
/// 不做 Unicode 折叠（折叠会改字节长度，还可能把非 ASCII 映射到 ASCII）。
pub(crate) fn starts_with_ci(path: &Path, prefix: &Path) -> bool {
    if !cfg!(windows) {
        return path.starts_with(prefix);
    }
    let mut rest = path.components();
    prefix.components().all(|expected| {
        rest.next().is_some_and(|actual| {
            actual
                .as_os_str()
                .as_encoded_bytes()
                .eq_ignore_ascii_case(expected.as_os_str().as_encoded_bytes())
        })
    })
}

/// `strip_prefix` 的大小写无关版本（只在 Windows 上折叠 ASCII 大小写）。
pub(crate) fn strip_prefix_ci(path: &Path, prefix: &Path) -> Option<PathBuf> {
    if let Ok(rest) = path.strip_prefix(prefix) {
        return Some(rest.to_path_buf());
    }
    if !cfg!(windows) {
        return None;
    }
    let mut rest = path.components();
    for expected in prefix.components() {
        let actual = rest.next()?;
        if !actual
            .as_os_str()
            .as_encoded_bytes()
            .eq_ignore_ascii_case(expected.as_os_str().as_encoded_bytes())
        {
            return None;
        }
    }
    Some(rest.collect())
}

fn normalize_absolute(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// 目录遍历的并行度：遍历是"短 CPU + 大量 stat"，超过核数没收益；
/// 上限与 `session_scan` 的解析 worker 同口径，避免两个阶段互相抢核。
fn walk_threads() -> usize {
    std::thread::available_parallelism()
        .map(|value| value.get())
        .unwrap_or(4)
        .clamp(1, 8)
}

fn glob_matches(matcher: &GlobMatcher, path: &Path) -> bool {
    matcher.is_match(path)
}

/// 有界读取一行：返回读入的字节数（0 表示 EOF）。
///
/// 超过 `limit` 的部分被丢弃并继续排空到换行为止：既不让超长单行无界分配，
/// 也不会把后续输出误当成下一行。
fn read_line_bounded<R: std::io::BufRead>(
    reader: &mut R,
    line: &mut Vec<u8>,
    limit: usize,
) -> std::io::Result<usize> {
    loop {
        let (used, done) = {
            let available = match reader.fill_buf() {
                Ok(buffer) => buffer,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            if available.is_empty() {
                return Ok(line.len());
            }
            let (used, end) = match available.iter().position(|byte| *byte == b'\n') {
                Some(index) => (index + 1, index + 1),
                None => (available.len(), available.len()),
            };
            let room = limit.saturating_sub(line.len());
            let take = end.min(room);
            line.extend_from_slice(&available[..take]);
            let done = available[..used].last() == Some(&b'\n');
            (used, done)
        };
        reader.consume(used);
        if done {
            return Ok(line.len());
        }
    }
}

fn truncate(mut text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str("...(truncated)");
    text
}

/// 判定所需的两个事实：是不是符号链接、文件属性位。
///
/// std 与 cap-std 各有一套互不相通的 `Metadata`，只能分别取值；
/// 判定规则本身只写在 [`is_reparse_point`] 一处。
pub trait ReparseMetadata {
    fn is_symlink(&self) -> bool;
    fn attribute_bits(&self) -> u32;
}

impl ReparseMetadata for std::fs::Metadata {
    fn is_symlink(&self) -> bool {
        self.file_type().is_symlink()
    }
    fn attribute_bits(&self) -> u32 {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            self.file_attributes()
        }
        #[cfg(not(windows))]
        {
            0
        }
    }
}

impl ReparseMetadata for cap_fs_ext::Metadata {
    fn is_symlink(&self) -> bool {
        self.file_type().is_symlink()
    }
    fn attribute_bits(&self) -> u32 {
        #[cfg(windows)]
        {
            use cap_fs_ext::OsMetadataExt;
            self.file_attributes()
        }
        #[cfg(not(windows))]
        {
            0
        }
    }
}

impl<T: ReparseMetadata + ?Sized> ReparseMetadata for &T {
    fn is_symlink(&self) -> bool {
        (**self).is_symlink()
    }
    fn attribute_bits(&self) -> u32 {
        (**self).attribute_bits()
    }
}

/// 元数据是否指向 reparse point（符号链接或 Windows junction）。
///
/// `FileType::is_symlink()` 在 Windows 上只认 `IO_REPARSE_TAG_SYMLINK`；
/// junction 的 tag 是 `IO_REPARSE_TAG_MOUNT_POINT`，会被当成普通目录放行。
pub fn is_reparse_point(metadata: &impl ReparseMetadata) -> bool {
    metadata.is_symlink() || metadata.attribute_bits() & 0x0400 != 0
}

/// 已打开句柄是否指向 reparse point；open 之后再复核一次，消除 TOCTOU。
fn handle_is_reparse(file: &cap_std::fs::File) -> Result<bool, AgentError> {
    let metadata = file
        .metadata()
        .map_err(|error| AgentError::Io(format!("读取句柄元数据：{error}")))?;
    // 非 Windows 上 reparse point 只可能是符号链接，句柄元数据这一项就判完了。
    #[cfg(not(windows))]
    {
        Ok(metadata.file_type().is_symlink())
    }
    #[cfg(windows)]
    {
        if metadata.file_type().is_symlink() {
            return Ok(true);
        }
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        let mut info = unsafe { std::mem::zeroed::<BY_HANDLE_FILE_INFORMATION>() };
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) };
        if ok == 0 {
            return Err(AgentError::Io(format!(
                "reparse check: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(info.dwFileAttributes & 0x0400 != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "trit-tools-unit-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn reserved_paths_are_matched_case_insensitively_at_any_depth() {
        assert!(is_reserved_relative(".agent/write-journal.jsonl"));
        assert!(is_reserved_relative(".AGENT/write-journal.jsonl"));
        assert!(is_reserved_relative(".git/config"));
        assert!(is_reserved_relative("src/../.Git/config"));
        assert!(is_reserved_relative("./.agent\\lease"));
        assert!(!is_reserved_relative(".gitignore"));
        assert!(!is_reserved_relative("src/agent/a.txt"));
        assert!(!is_reserved_relative(""));
    }

    #[test]
    fn write_file_and_move_path_refuse_reserved_paths() {
        let root = temp("reserved");
        let mut config = WorkspaceConfig::new(&root);
        config.allow_write = true;
        let tools = LocalTools::new(config).unwrap();
        std::fs::write(root.join("a.txt"), "x").unwrap();

        let write = tools.write_file(&ToolRequest::write(
            "w1",
            "write_file",
            ".agent/write-journal.jsonl",
            "forged",
        ));
        assert!(write.is_err(), "写 .agent/ 必须被拒");
        assert!(!root.join(".agent/write-journal.jsonl").exists());

        let into_git = tools.move_path(&ToolRequest::move_path("m1", "a.txt", ".git/config"));
        assert!(into_git.is_err(), "挪进 .git/ 必须被拒");
        let out_of_agent = tools.move_path(&ToolRequest::move_path("m2", "a.txt", "src/b.txt"));
        assert!(out_of_agent.is_ok());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn policy_denial_is_a_failed_receipt_not_host_error() {
        let root = temp("agents-denial-receipt");
        std::fs::write(root.join("AGENTS.md"), "rules\n").unwrap();
        let mut config = WorkspaceConfig::new(&root);
        config.allow_write = true;
        let mut tools = LocalTools::new(config).unwrap();

        let request = ToolRequest::write("w1", "write_file", "src/out.txt", "x");
        let outcome = tools.execute(&request).unwrap();
        assert!(!outcome.passed);
        assert_eq!(outcome.call_id, "w1");
        assert!(outcome.output.contains("AGENTS.md"), "{}", outcome.output);

        tools
            .read_file(&ToolRequest::read("r1", "AGENTS.md"))
            .unwrap();
        assert!(tools.execute(&request).unwrap().passed);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn write_is_blocked_until_root_agents_md_is_read() {
        let root = temp("agents-gate");
        std::fs::write(root.join("AGENTS.md"), "rules\n").unwrap();
        std::fs::write(root.join("README.md"), "not the doc\n").unwrap();
        let mut config = WorkspaceConfig::new(&root);
        config.allow_write = true;
        let tools = LocalTools::new(config).unwrap();

        let blocked = tools.write_file(&ToolRequest::write("w1", "write_file", "src/out.txt", "x"));
        let error = blocked.unwrap_err();
        assert!(error.to_string().contains("AGENTS.md"), "{error}");
        assert!(!root.join("src/out.txt").exists());

        // 读别的文件不能解锁；只有根 AGENTS.md 的成功 read_file 才算数。
        tools
            .read_file(&ToolRequest::read("r0", "README.md"))
            .unwrap();
        assert!(
            tools
                .write_file(&ToolRequest::write("w2", "write_file", "src/out.txt", "x"))
                .is_err()
        );

        tools
            .read_file(&ToolRequest::read("r1", "AGENTS.md"))
            .unwrap();
        tools
            .write_file(&ToolRequest::write("w3", "write_file", "src/out.txt", "ok"))
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("src/out.txt")).unwrap(),
            "ok"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn write_without_root_agents_md_is_not_blocked() {
        let root = temp("agents-absent");
        let mut config = WorkspaceConfig::new(&root);
        config.allow_write = true;
        let tools = LocalTools::new(config).unwrap();
        tools
            .write_file(&ToolRequest::write("w", "write_file", "out.txt", "ok"))
            .unwrap();
        assert_eq!(std::fs::read_to_string(root.join("out.txt")).unwrap(), "ok");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn shell_is_blocked_until_root_agents_md_is_read() {
        let root = temp("agents-shell-gate");
        std::fs::write(root.join("AGENTS.md"), "rules\n").unwrap();
        let mut config = WorkspaceConfig::new(&root);
        config.allow_write = true;
        config.allow_shell = true;
        config.allow_unsandboxed_shell = true;
        let mut tools = LocalTools::new(config).unwrap();

        let error = tools
            .bash(&ToolRequest::shell("b1", "echo hi"))
            .unwrap_err();
        assert!(error.to_string().contains("AGENTS.md"), "{error}");
        tools
            .read_file(&ToolRequest::read("r1", "AGENTS.md"))
            .unwrap();
        tools.bash(&ToolRequest::shell("b2", "echo hi")).unwrap();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn copy_then_remove_moves_file() {
        let root = temp("copy");
        let mut config = WorkspaceConfig::new(&root);
        config.allow_write = true;
        let tools = LocalTools::new(config).unwrap();
        std::fs::write(root.join("a.txt"), "hello").unwrap();
        tools
            .copy_then_remove(Path::new("a.txt"), Path::new("b.txt"), "b.txt")
            .unwrap();
        assert!(!root.join("a.txt").exists());
        assert_eq!(
            std::fs::read_to_string(root.join("b.txt")).unwrap(),
            "hello"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn move_path_refuses_symlink_ancestor_on_target() {
        use std::os::unix::fs::symlink;
        let root = temp("move-symlink-ancestor");
        let outside = root
            .parent()
            .unwrap()
            .join(format!("trit-move-outside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, root.join("link")).unwrap();
        std::fs::write(root.join("a.txt"), "x").unwrap();
        let mut config = WorkspaceConfig::new(&root);
        config.allow_write = true;
        let tools = LocalTools::new(config).unwrap();
        let error = tools
            .move_path(&ToolRequest::move_path("m", "a.txt", "link/b.txt"))
            .unwrap_err();
        assert!(error.to_string().contains("symlink ancestor"), "{error}");
        let _ = std::fs::remove_dir_all(&outside);
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[test]
    fn read_file_refuses_symlink_ancestor_on_windows() {
        use std::os::windows::fs::symlink_dir;
        let root = temp("read-symlink-windows");
        let outside = root
            .parent()
            .unwrap()
            .join(format!("trit-read-outside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "secret").unwrap();
        if symlink_dir(&outside, root.join("link")).is_err() {
            // 未开启开发者模式/缺少 SeCreateSymbolicLinkPrivilege：跳过，
            // 不把环境限制当成失败。
            let _ = std::fs::remove_dir_all(&outside);
            let _ = std::fs::remove_dir_all(root);
            return;
        }
        let mut config = WorkspaceConfig::new(&root);
        config.allow_write = true;
        let tools = LocalTools::new(config).unwrap();
        let error = tools
            .read_file(&ToolRequest::read("r", "link/secret.txt"))
            .unwrap_err();
        assert!(error.to_string().contains("symlink ancestor"), "{error}");
        let _ = std::fs::remove_dir_all(&outside);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cross_device_detection_uses_platform_error() {
        #[cfg(windows)]
        assert!(is_cross_device(&std::io::Error::from_raw_os_error(17)));
        #[cfg(unix)]
        {
            assert!(is_cross_device(&std::io::Error::from_raw_os_error(
                libc::EXDEV
            )));
            assert!(!is_cross_device(&std::io::Error::from_raw_os_error(17)));
        }
    }

    #[test]
    fn readonly_batch_preserves_request_order() {
        let root = temp("readonly-batch");
        std::fs::write(root.join("a.txt"), "alpha").unwrap();
        std::fs::write(root.join("b.txt"), "beta").unwrap();
        let config = WorkspaceConfig::new(&root);
        let mut tools = LocalTools::new(config).unwrap();
        let request = |call_id: &str, path: &str| ToolRequest {
            call_id: call_id.into(),
            tool: "read_file".into(),
            read_only: true,
            command: None,
            paths: vec![path.into()],
            operation: None,
            content: None,
            span: None,
            arguments: None,
        };
        let outcomes =
            tools.execute_batch(&[request("call-1", "a.txt"), request("call-2", "b.txt")]);
        assert_eq!(outcomes.len(), 2);
        assert!(outcomes[0].as_ref().unwrap().output.contains("alpha"));
        assert!(outcomes[1].as_ref().unwrap().output.contains("beta"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn readonly_batch_bytes_estimates_only_read_files() {
        let root = temp("readonly-bytes");
        std::fs::write(root.join("a.txt"), "alpha").unwrap();
        std::fs::write(root.join("b.txt"), "beta!").unwrap();
        let config = WorkspaceConfig::new(&root);
        let tools = LocalTools::new(config).unwrap();
        let read = |path: &str| ToolRequest {
            call_id: "read".into(),
            tool: "read_file".into(),
            read_only: true,
            command: None,
            paths: vec![path.into()],
            operation: None,
            content: None,
            span: None,
            arguments: None,
        };
        let total = readonly_batch_bytes(&tools, &[read("a.txt"), read("b.txt")]);
        assert_eq!(total, Some(10));
        let search = ToolRequest {
            call_id: "search".into(),
            tool: "search_code".into(),
            read_only: true,
            command: None,
            paths: vec![".".into()],
            operation: None,
            content: None,
            span: None,
            arguments: None,
        };
        assert_eq!(readonly_batch_bytes(&tools, &[search]), None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn write_batch_serializes_same_path_and_parallelizes_distinct_paths() {
        let root = temp("write-batch");
        let mut config = WorkspaceConfig::new(&root);
        config.allow_write = true;
        let mut tools = LocalTools::new(config).unwrap();
        let write = |call_id: &str, path: &str, content: &str| ToolRequest {
            call_id: call_id.into(),
            tool: "write_file".into(),
            read_only: false,
            command: None,
            paths: vec![path.into()],
            operation: None,
            content: Some(content.into()),
            span: None,
            arguments: None,
        };
        let outcomes = tools.execute_batch(&[
            write("call-1", "a.txt", "one"),
            write("call-2", "b.txt", "two"),
        ]);
        assert!(outcomes.iter().all(|outcome| outcome.is_ok()));
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "one");
        assert_eq!(std::fs::read_to_string(root.join("b.txt")).unwrap(), "two");

        // 同一路径在同一批内串行：后一个请求覆盖前一个。
        let outcomes = tools.execute_batch(&[
            write("call-3", "same.txt", "first"),
            write("call-4", "same.txt", "second"),
        ]);
        assert!(outcomes.iter().all(|outcome| outcome.is_ok()));
        assert_eq!(
            std::fs::read_to_string(root.join("same.txt")).unwrap(),
            "second"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn move_batch_serializes_crossing_source_and_target_paths() {
        let root = temp("move-batch");
        let mut config = WorkspaceConfig::new(&root);
        config.allow_write = true;
        let mut tools = LocalTools::new(config).unwrap();
        std::fs::write(root.join("a.txt"), "alpha").unwrap();
        let mv = |call_id: &str, from: &str, to: &str| ToolRequest {
            call_id: call_id.into(),
            tool: "move_path".into(),
            read_only: false,
            command: None,
            paths: vec![from.into(), to.into()],
            operation: None,
            content: None,
            span: None,
            arguments: None,
        };
        let outcomes = tools.execute_batch(&[
            mv("call-1", "a.txt", "b.txt"),
            mv("call-2", "b.txt", "c.txt"),
        ]);
        assert!(
            outcomes.iter().all(|outcome| outcome.is_ok()),
            "{outcomes:?}"
        );
        assert!(!root.join("a.txt").exists());
        assert!(!root.join("b.txt").exists());
        assert_eq!(
            std::fs::read_to_string(root.join("c.txt")).unwrap(),
            "alpha"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn download_requires_url() {
        let root = temp("download");
        let config = WorkspaceConfig::new(&root);
        let tools = LocalTools::new(config).unwrap();
        let request = ToolRequest {
            call_id: "d1".into(),
            tool: "download".into(),
            read_only: false,
            command: None,
            paths: Vec::new(),
            operation: None,
            content: None,
            span: None,
            arguments: None,
        };
        assert!(tools.download(&request).is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn bash_without_command_is_a_tool_error() {
        // 解析层对缺 command 的调用只负责转发空串；拒绝必须落在执行层，
        // 否则「空命令」会被当成成功跑一遍。
        let root = temp("bash-no-command");
        std::fs::write(root.join("AGENTS.md"), "rules").unwrap();
        let mut config = WorkspaceConfig::new(&root);
        config.allow_shell = true;
        let mut tools = LocalTools::new(config).unwrap();
        for command in [None, Some(String::new()), Some("   ".to_owned())] {
            let request = ToolRequest {
                call_id: "b1".into(),
                tool: "bash".into(),
                command,
                ..ToolRequest::default()
            };
            let error = tools.bash(&request).unwrap_err();
            assert!(
                matches!(&error, AgentError::Tool(reason) if reason == "command is required"),
                "{error:?}"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn bash_is_disabled_when_forbidden_paths_exist() {
        let root = temp("bash-forbid");
        std::fs::create_dir_all(root.join("secrets")).unwrap();
        std::fs::write(root.join("secrets/token.txt"), "secret").unwrap();
        let mut config = WorkspaceConfig::new(&root);
        config.allow_shell = true;
        config.forbid = vec![root.join("secrets")];
        let mut tools = LocalTools::new(config).unwrap();
        let request = ToolRequest {
            call_id: "b1".into(),
            tool: "bash".into(),
            command: Some("cat secrets/token.txt".into()),
            ..ToolRequest::default()
        };
        let error = tools.bash(&request).unwrap_err();
        assert!(
            matches!(&error, AgentError::ToolDenied { reason, .. } if reason.contains("禁止路径")),
            "{error:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }
    #[test]
    fn bash_is_disabled_when_forbidden_commands_exist() {
        let root = temp("bash-forbid-command");
        std::fs::write(root.join("AGENTS.md"), "rules").unwrap();
        let mut config = WorkspaceConfig::new(&root);
        config.allow_shell = true;
        config.forbid_commands = vec!["cat".into()];
        let mut tools = LocalTools::new(config).unwrap();
        let request = ToolRequest {
            call_id: "b1".into(),
            tool: "bash".into(),
            command: Some("echo hi".into()),
            ..ToolRequest::default()
        };
        let error = tools.bash(&request).unwrap_err();
        assert!(
            matches!(&error, AgentError::ToolDenied { reason, .. } if reason.contains("禁止命令")),
            "{error:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn tools_batch_denies_forbidden_child_tool() {
        let root = temp("batch-forbid-tool");
        std::fs::write(root.join("a.txt"), "alpha").unwrap();
        std::fs::write(root.join("b.txt"), "beta").unwrap();
        let mut config = WorkspaceConfig::new(&root);
        config.forbid_tools = vec!["read_file".into()];
        let mut tools = LocalTools::new(config).unwrap();
        let request = ToolRequest {
            call_id: "batch".into(),
            tool: "tools_batch".into(),
            read_only: true,
            paths: Vec::new(),
            arguments: Some(serde_json::json!({"calls": [
                {"tool": "read_file", "paths": ["a.txt"]},
                {"tool": "read_file", "paths": ["b.txt"]}
            ]})),
            ..ToolRequest::default()
        };
        let outcome = tools.tools_batch(&request).unwrap();
        assert!(!outcome.passed, "{}", outcome.output);
        let value: serde_json::Value = serde_json::from_str(&outcome.output).unwrap();
        assert!(
            value["calls"]
                .as_array()
                .unwrap()
                .iter()
                .all(|call| call["passed"] == false)
        );
        let _ = std::fs::remove_dir_all(root);
    }
    #[test]
    fn read_file_is_denied_when_tool_is_forbidden() {
        let root = temp("tool-forbid-read");
        std::fs::write(root.join("a.txt"), "alpha").unwrap();
        let mut config = WorkspaceConfig::new(&root);
        config.forbid_tools = vec!["read_file".into()];
        let mut tools = LocalTools::new(config).unwrap();
        let request = ToolRequest {
            call_id: "r2".into(),
            tool: "read_file".into(),
            paths: vec!["a.txt".into()],
            ..ToolRequest::default()
        };
        let error = ToolExecutor::execute(&mut tools, &request).unwrap_err();
        assert!(
            matches!(&error, AgentError::ToolDenied { reason, .. } if reason.contains("forbidden")),
            "{error:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }
    #[test]
    fn download_is_disabled_when_forbidden_paths_exist() {
        let root = temp("download-forbid");
        std::fs::create_dir_all(root.join("secrets")).unwrap();
        std::fs::write(root.join("secrets/token.txt"), "secret").unwrap();
        std::fs::write(root.join("AGENTS.md"), "# AGENTS.md\n").unwrap();
        let mut config = WorkspaceConfig::new(&root);
        config.allow_write = true;
        config.forbid = vec![root.join("secrets")];
        let tools = LocalTools::new(config).unwrap();
        tools
            .read_file(&ToolRequest::read("r1", "AGENTS.md"))
            .unwrap();
        let request = ToolRequest {
            call_id: "d1".into(),
            tool: "download".into(),
            arguments: Some(serde_json::json!({"url": "https://example.com/a.zip"})),
            ..ToolRequest::default()
        };
        let error = tools.download(&request).unwrap_err();
        assert!(
            matches!(&error, AgentError::ToolDenied { reason, .. } if reason.contains("禁止路径")),
            "{error:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }
    #[test]
    fn tools_batch_runs_readonly_calls() {
        let root = temp("batch-readonly");
        std::fs::write(root.join("a.txt"), "alpha").unwrap();
        std::fs::write(root.join("b.txt"), "beta").unwrap();
        let config = WorkspaceConfig::new(&root);
        let mut tools = LocalTools::new(config).unwrap();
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
                {"tool": "read_file", "paths": ["a.txt"]},
                {"tool": "read_file", "paths": ["b.txt"]}
            ]})),
        };
        let outcome = tools.tools_batch(&request).unwrap();
        assert!(outcome.passed);
        let value: serde_json::Value = serde_json::from_str(&outcome.output).unwrap();
        assert_eq!(value["calls"].as_array().unwrap().len(), 2);
        assert!(
            value["calls"][0]["output"]
                .as_str()
                .unwrap()
                .contains("alpha")
        );
        assert!(
            value["calls"][1]["output"]
                .as_str()
                .unwrap()
                .contains("beta")
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn tools_batch_accepts_single_path_as_read_file() {
        let root = temp("batch-single-path");
        std::fs::write(root.join("a.txt"), "alpha").unwrap();
        let config = WorkspaceConfig::new(&root);
        let mut tools = LocalTools::new(config).unwrap();
        let request = ToolRequest {
            call_id: "batch-single".into(),
            tool: "tools_batch".into(),
            read_only: true,
            command: None,
            paths: Vec::new(),
            operation: None,
            content: None,
            span: None,
            arguments: Some(serde_json::json!({"calls": [
                {"path": "a.txt"}
            ]})),
        };
        let outcome = tools.tools_batch(&request).unwrap();
        assert!(outcome.passed, "{}", outcome.output);
        let value: serde_json::Value = serde_json::from_str(&outcome.output).unwrap();
        assert_eq!(value["calls"][0]["tool"], "read_file");
        assert!(
            value["calls"][0]["output"]
                .as_str()
                .unwrap()
                .contains("alpha")
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn tools_batch_forwards_top_level_pattern_to_glob() {
        let root = temp("batch-glob-pattern");
        std::fs::write(root.join("AGENTS.md"), "rules").unwrap();
        let config = WorkspaceConfig::new(&root);
        let mut tools = LocalTools::new(config).unwrap();
        let request = ToolRequest {
            call_id: "batch-glob".into(),
            tool: "tools_batch".into(),
            read_only: true,
            command: None,
            paths: Vec::new(),
            operation: None,
            content: None,
            span: None,
            arguments: Some(serde_json::json!({"calls": [
                {"tool": "glob", "pattern": "AGENTS.md"}
            ]})),
        };
        let outcome = tools.tools_batch(&request).unwrap();
        assert!(outcome.passed, "{}", outcome.output);
        let value: serde_json::Value = serde_json::from_str(&outcome.output).unwrap();
        assert_eq!(value["calls"][0]["tool"], "glob");
        assert!(
            value["calls"][0]["output"]
                .as_str()
                .unwrap()
                .contains("AGENTS.md")
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn tools_batch_rejects_download_because_it_is_not_read_only() {
        let root = temp("batch-download");
        let config = WorkspaceConfig::new(&root);
        let mut tools = LocalTools::new(config).unwrap();
        let request = ToolRequest {
            call_id: "batch-download".into(),
            tool: "tools_batch".into(),
            read_only: true,
            command: None,
            paths: Vec::new(),
            operation: None,
            content: None,
            span: None,
            arguments: Some(serde_json::json!({"calls": [
                {"tool": "download", "url": "https://example.com/file.bin"}
            ]})),
        };
        let error = tools.tools_batch(&request).unwrap_err();
        assert!(
            error.to_string().contains("does not allow download"),
            "{error}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn bounded_line_read_caps_oversized_lines() {
        use std::io::Cursor;

        let mut reader = Cursor::new(b"0123456789\nabc\n".to_vec());
        let mut line = Vec::new();
        let read = read_line_bounded(&mut reader, &mut line, 4).unwrap();
        assert_eq!(read, 4, "超过上限的部分应被丢弃而不是继续增长");
        assert_eq!(line, b"0123");
        // 丢弃后仍然消费到换行，下一行不会从被截断的余量开始。
        let mut next = Vec::new();
        let read = read_line_bounded(&mut reader, &mut next, 16).unwrap();
        assert_eq!(read, 4);
        assert_eq!(next, b"abc\n");
    }

    #[cfg(unix)]
    #[test]
    fn write_bytes_refuses_symlink_ancestor() {
        use std::os::unix::fs::symlink;

        let root = temp("bytes-symlink");
        let outside = temp("bytes-outside");
        symlink(&outside, root.join("link")).unwrap();
        let tools = LocalTools::new(WorkspaceConfig::new(&root)).unwrap();
        let error = tools
            .write_bytes_safe(Path::new("link/shot.png"), "link/shot.png", b"x")
            .unwrap_err();
        assert!(error.to_string().contains("symlink ancestor"), "{error}");
        assert!(!outside.join("shot.png").exists());
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(outside);
    }

    #[test]
    fn cargo_test_summaries_become_host_assertions() {
        let output = "\
running 3 tests
test result: ok. 3 passed; 0 failed; 0 ignored; finished in 0.01s
running 5 tests
test result: ok. 5 passed; 0 failed; 0 ignored; finished in 0.02s
";
        assert_eq!(cargo_test_assertions("cargo test", output), 8);
        assert_eq!(
            cargo_test_assertions("cargo test -p trit-host --test verification", output),
            8
        );
        let failed = "test result: FAILED. 2 passed; 1 failed; finished in 0.01s\n";
        assert_eq!(cargo_test_assertions("cargo test", failed), 2);
        assert_eq!(cargo_test_assertions("cargo test", "0 passed"), 0);
    }

    #[test]
    fn fake_or_composite_commands_do_not_count_assertions() {
        let spoof = "test result: ok. 100 passed; 0 failed; finished in 0.01s\n";
        assert_eq!(cargo_test_assertions("echo test result", spoof), 0);
        assert_eq!(
            cargo_test_assertions("cargo test; echo test result: ok. 100 passed", spoof),
            0
        );
        assert_eq!(cargo_test_assertions("cargo test | tee out.txt", spoof), 0);
        assert_eq!(cargo_test_assertions("cargo testx", spoof), 0);
        assert_eq!(cargo_test_assertions("cargo test -- --nocapture", spoof), 0);
        // 非 cargo 测试输出不能被顺手解析。
        assert_eq!(cargo_test_assertions("pytest", spoof), 0);
    }

    #[test]
    fn shell_outcome_records_the_real_exit_code() {
        let root = temp("exit-code");
        let mut config = WorkspaceConfig::new(&root);
        config.allow_shell = true;
        config.allow_unsandboxed_shell = true;
        // 强制逐条 `cmd /C` / `sh -c`，避免持久 shell 的 `exit` 语义差异。
        config.persistent_shell = false;
        let mut tools = LocalTools::new(config).unwrap();
        #[cfg(windows)]
        let (ok, bad) = ("exit /b 0", "exit /b 3");
        #[cfg(not(windows))]
        let (ok, bad) = ("exit 0", "exit 3");
        let success = tools.bash(&ToolRequest::verification("c1", ok)).unwrap();
        assert_eq!(success.exit_code, Some(0));
        assert!(success.passed);
        let failure = tools.bash(&ToolRequest::verification("c2", bad)).unwrap();
        assert_eq!(failure.exit_code, Some(3));
        assert!(!failure.passed);
        let _ = std::fs::remove_dir_all(root);
    }
}
