//! 把 hook 求值接到工具循环：`pre_tool` 可拒绝，`post_tool` / turn 边界只观察。
//!
//! 这一层不改变工具语义，只做三件事：
//! 1. 调内层工具前跑 `pre_tool`；有 deny 直接返回 [`AgentError::ToolDenied`]，
//!    内层工具不会被调用。
//! 2. 调内层工具后跑 `post_tool`；警告写到 stderr，不修改工具结果。
//! 3. `begin_turn` / `end_turn` 分别跑 `turn_start` / `turn_end`。
//!
//! 声明式动作（`noop` / `warn` / `deny`）在 [`HookExecutor`] 里求值；`run` 动作由
//! [`run_command_hooks`] 真正执行——只有宿主显式开启命令 hook 时注册表才收得下它。

use std::process::Stdio;
use std::time::Duration;

use crate::extensions::{
    HookCommand, HookDenial, HookEvent, HookExecution, HookExecutor, HookRegistry,
};
use crate::{AgentError, ToolExecutor, ToolOutcome, ToolRequest};

/// 命令 hook 的默认超时；超时按失败处理。
pub const HOOK_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
/// 命令输出进入提示/拒绝理由的字符上限。
const HOOK_COMMAND_OUTPUT_CHARS: usize = 2_000;

/// 命令动作的执行结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookCommandReport {
    /// 成功命令的输出与非 `pre_tool` 上的失败。
    pub warnings: Vec<String>,
    /// `pre_tool` 上的失败：守卫自己坏了不能变成放行。
    pub denial: Option<HookDenial>,
}

/// 按注册顺序执行 [`HookExecution::commands`]。
///
/// - 子进程环境走 `child_env` 白名单（宿主环境里有 provider 凭据），stdin 关闭，
///   程序按 PATH 解析（不碰当前目录）。
/// - `pre_tool` 上启动失败、超时、非零退出都算拒绝；其他事件上只记提示。
pub fn run_command_hooks(
    execution: &HookExecution,
    event: HookEvent,
    timeout: Duration,
) -> Result<HookCommandReport, AgentError> {
    let mut report = HookCommandReport::default();
    for command in &execution.commands {
        match run_one(command, timeout) {
            Ok(output) => {
                if !output.trim().is_empty() {
                    report
                        .warnings
                        .push(format!("hook {}: {}", command.hook, clip(&output)));
                }
            }
            Err(reason) => {
                if event == HookEvent::PreTool {
                    report.denial = Some(HookDenial {
                        hook: command.hook.clone(),
                        reason,
                    });
                    break;
                }
                report
                    .warnings
                    .push(format!("hook {}: {}", command.hook, reason));
            }
        }
    }
    Ok(report)
}

fn run_one(command: &HookCommand, timeout: Duration) -> Result<String, String> {
    let (program, args) = command
        .argv
        .split_first()
        .ok_or_else(|| "命令动作为空".to_owned())?;
    let mut process = std::process::Command::new(crate::child_env::resolve_program(program));
    process.args(args).stdin(Stdio::null());
    crate::child_env::sanitize(&mut process);
    let run = crate::tools::run_with_deadline(&mut process, timeout)
        .map_err(|error| format!("启动 {program} 失败：{error}"))?;
    let mut text = String::from_utf8_lossy(&run.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&run.stderr));
    if run.timed_out {
        return Err(format!("命令超时 {} 秒", timeout.as_secs()));
    }
    if !run.success {
        return Err(format!("退出码 {:?}：{}", run.status, clip(text.trim())));
    }
    Ok(text)
}

fn clip(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= HOOK_COMMAND_OUTPUT_CHARS {
        return trimmed.to_owned();
    }
    let mut out: String = trimmed.chars().take(HOOK_COMMAND_OUTPUT_CHARS).collect();
    out.push('…');
    out
}

/// 用 [`HookRegistry`] 包住任意工具执行器；注册顺序即求值顺序。
pub struct HookTools<T> {
    inner: T,
    registry: HookRegistry,
}

impl<T> HookTools<T> {
    pub fn new(inner: T, registry: HookRegistry) -> Self {
        Self { inner, registry }
    }

    pub fn registry(&self) -> &HookRegistry {
        &self.registry
    }
}

impl<T: ToolExecutor> ToolExecutor for HookTools<T> {
    fn execute(&mut self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        self.check(HookEvent::PreTool, Some(&request.tool))?;
        let result = self.inner.execute(request);
        // 工具失败也要跑 post_tool：hook 可能用于记录失败，但不能覆盖工具错误。
        let post = self.check(HookEvent::PostTool, Some(&request.tool));
        match result {
            Ok(outcome) => {
                post?;
                Ok(outcome)
            }
            Err(error) => {
                let _ = post;
                Err(error)
            }
        }
    }

    fn begin_turn(&mut self, turn: usize, objective: &str) -> Result<(), AgentError> {
        self.check(HookEvent::TurnStart, None)?;
        self.inner.begin_turn(turn, objective)
    }

    fn end_turn(&mut self, complete: bool) -> Result<(), AgentError> {
        let result = self.inner.end_turn(complete);
        self.check(HookEvent::TurnEnd, None)?;
        result
    }
}

impl<T> HookTools<T> {
    fn check(&self, event: HookEvent, tool: Option<&str>) -> Result<(), AgentError> {
        let execution = HookExecutor::new(&self.registry).run(event, tool)?;
        for warning in &execution.warnings {
            eprintln!("hook warning: {warning}");
        }
        // 声明式 deny 先短路：已经被拒的调用不再产生命令副作用。
        if let Some(denial) = execution.denial.clone() {
            return Err(deny_error(denial, event, tool));
        }
        let report = run_command_hooks(&execution, event, HOOK_COMMAND_TIMEOUT)?;
        for warning in &report.warnings {
            eprintln!("hook warning: {warning}");
        }
        if let Some(denial) = report.denial {
            return Err(deny_error(denial, event, tool));
        }
        Ok(())
    }
}

fn deny_error(denial: HookDenial, event: HookEvent, tool: Option<&str>) -> AgentError {
    AgentError::ToolDenied {
        tool: tool.unwrap_or(event.as_str()).to_owned(),
        reason: format!("{}: {}", denial.hook, denial.reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extensions::HookSpec;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone)]
    struct ProbeTools {
        calls: Arc<AtomicUsize>,
        begin: Arc<AtomicUsize>,
        end: Arc<AtomicUsize>,
    }

    impl ProbeTools {
        fn new() -> Self {
            Self {
                calls: Arc::new(AtomicUsize::new(0)),
                begin: Arc::new(AtomicUsize::new(0)),
                end: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    impl ToolExecutor for ProbeTools {
        fn execute(&mut self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ToolOutcome {
                call_id: request.call_id.clone(),
                tool: request.tool.clone(),
                command: None,
                passed: true,
                exit_code: None,
                assertions: 0,
                written_paths: Vec::new(),
                in_doubt: false,
                output: "ok".into(),
            })
        }

        fn begin_turn(&mut self, _turn: usize, _objective: &str) -> Result<(), AgentError> {
            self.begin.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn end_turn(&mut self, _complete: bool) -> Result<(), AgentError> {
            self.end.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn hook(name: &str, event: HookEvent, matcher: &str, action: &str) -> HookSpec {
        HookSpec {
            name: name.into(),
            event,
            matcher: matcher.into(),
            invalidate_on: Vec::new(),
            action: action.into(),
        }
    }

    fn request(tool: &str) -> ToolRequest {
        ToolRequest {
            call_id: "c1".into(),
            tool: tool.into(),
            read_only: true,
            ..ToolRequest::default()
        }
    }

    #[test]
    fn pre_tool_deny_blocks_without_calling_inner_tool() {
        let probe = ProbeTools::new();
        let calls = Arc::clone(&probe.calls);
        let mut registry = HookRegistry::new();
        registry
            .register(hook(
                "guard",
                HookEvent::PreTool,
                "write_*",
                "deny: no writes",
            ))
            .unwrap();
        let mut tools = HookTools::new(probe, registry);

        let error = tools.execute(&request("write_file")).unwrap_err();
        assert!(
            matches!(&error, AgentError::ToolDenied { tool, reason }
                if tool == "write_file" && reason.contains("guard")),
            "{error:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // 不匹配的工具照常放行。
        tools.execute(&request("read_file")).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn turn_boundaries_and_post_tool_run() {
        let probe = ProbeTools::new();
        let (calls, begin, end) = (
            Arc::clone(&probe.calls),
            Arc::clone(&probe.begin),
            Arc::clone(&probe.end),
        );
        let mut registry = HookRegistry::new();
        registry
            .register(hook("trace", HookEvent::TurnStart, "", "warn: start"))
            .unwrap();
        registry
            .register(hook("audit", HookEvent::PostTool, "", "noop"))
            .unwrap();
        registry
            .register(hook("done", HookEvent::TurnEnd, "", "warn: done"))
            .unwrap();
        let mut tools = HookTools::new(probe, registry);

        tools.begin_turn(1, "task").unwrap();
        tools.execute(&request("read_file")).unwrap();
        tools.end_turn(true).unwrap();
        assert_eq!(cells(calls), 1);
        assert_eq!(cells(begin), 1);
        assert_eq!(cells(end), 1);
    }

    fn cells(counter: Arc<AtomicUsize>) -> usize {
        counter.load(Ordering::SeqCst)
    }
}
