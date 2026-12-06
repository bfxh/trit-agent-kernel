//! hook 声明式动作：事件/动作解析、注册校验、匹配与失效、工具循环接线。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use trit_host::{
    AgentError, HookAction, HookCommand, HookEvent, HookExecution, HookExecutor, HookRegistry,
    HookSpec, HookTools, ToolExecutor, ToolOutcome, ToolRequest, run_command_hooks,
};

fn hook(name: &str, event: HookEvent, matcher: &str, action: &str) -> HookSpec {
    HookSpec {
        name: name.into(),
        event,
        matcher: matcher.into(),
        invalidate_on: Vec::new(),
        action: action.into(),
    }
}

fn registry(hooks: Vec<HookSpec>) -> HookRegistry {
    let mut registry = HookRegistry::new();
    for hook in hooks {
        registry.register(hook).unwrap();
    }
    registry
}

#[test]
fn hook_events_parse_leniently_but_reject_unknown_names() {
    assert_eq!(
        HookEvent::parse("turn_start").unwrap(),
        HookEvent::TurnStart
    );
    assert_eq!(
        HookEvent::parse("Turn-Start").unwrap(),
        HookEvent::TurnStart
    );
    assert_eq!(HookEvent::parse(" PRE_TOOL ").unwrap(), HookEvent::PreTool);
    assert_eq!(HookEvent::parse("post-tool").unwrap(), HookEvent::PostTool);
    assert_eq!(HookEvent::parse("TURN_END").unwrap(), HookEvent::TurnEnd);

    let error = HookEvent::parse("after_tool").unwrap_err();
    assert!(matches!(error, AgentError::Extension { .. }), "{error:?}");
    assert!(error.to_string().contains("unknown hook event"), "{error}");
    assert!(error.to_string().contains("pre_tool"), "{error}");
}

#[test]
fn hook_event_names_round_trip() {
    for event in [
        HookEvent::TurnStart,
        HookEvent::TurnEnd,
        HookEvent::PreTool,
        HookEvent::PostTool,
    ] {
        assert_eq!(HookEvent::parse(event.as_str()).unwrap(), event);
    }
}

#[test]
fn actions_parse_noop_warn_and_deny_forms() {
    assert_eq!(HookAction::parse("").unwrap(), HookAction::Noop);
    assert_eq!(HookAction::parse("noop").unwrap(), HookAction::Noop);
    assert_eq!(HookAction::parse("  NOOP ").unwrap(), HookAction::Noop);
    assert_eq!(
        HookAction::parse("warn").unwrap(),
        HookAction::Warn { message: None }
    );
    assert_eq!(
        HookAction::parse("warn: prefer small patches").unwrap(),
        HookAction::Warn {
            message: Some("prefer small patches".into())
        }
    );
    assert_eq!(
        HookAction::parse("Warn: keep going").unwrap(),
        HookAction::Warn {
            message: Some("keep going".into())
        }
    );
    assert_eq!(
        HookAction::parse("deny").unwrap(),
        HookAction::Deny { reason: None }
    );
    assert_eq!(
        HookAction::parse("deny: protected path").unwrap(),
        HookAction::Deny {
            reason: Some("protected path".into())
        }
    );
    // 冒号后的内容原样保留，不再二次切分。
    assert_eq!(
        HookAction::parse("warn: a: b").unwrap(),
        HookAction::Warn {
            message: Some("a: b".into())
        }
    );
}

#[test]
fn unknown_actions_fail_closed() {
    for raw in ["shell: rm -rf /", "allow", "deny reason", "warnx"] {
        let error = HookAction::parse(raw).unwrap_err();
        assert!(matches!(error, AgentError::Extension { .. }), "{error:?}");
        assert!(
            error.to_string().contains("未知 hook 动作"),
            "{raw}: {error}"
        );
    }
}

#[test]
fn registry_rejects_blank_names_duplicates_and_bad_globs() {
    let mut registry = HookRegistry::new();
    assert!(
        registry
            .register(hook("  ", HookEvent::PreTool, "", "noop"))
            .is_err()
    );
    registry
        .register(hook("guard", HookEvent::PreTool, "", "noop"))
        .unwrap();
    let error = registry
        .register(hook("guard", HookEvent::PreTool, "", "warn"))
        .unwrap_err();
    assert!(error.to_string().contains("duplicate hook"), "{error}");
    let error = registry
        .register(hook("bad", HookEvent::PreTool, "[unclosed", "noop"))
        .unwrap_err();
    assert!(error.to_string().contains("invalid matcher"), "{error}");
    assert_eq!(registry.len(), 1);
}

#[test]
fn deny_is_only_legal_on_pre_tool() {
    for event in [
        HookEvent::PostTool,
        HookEvent::TurnStart,
        HookEvent::TurnEnd,
    ] {
        let mut registry = HookRegistry::new();
        let error = registry
            .register(hook("late", event, "", "deny: nope"))
            .unwrap_err();
        assert!(
            error.to_string().contains("only pre_tool can deny"),
            "{}: {error}",
            event.as_str()
        );
    }

    let mut registry = HookRegistry::new();
    registry
        .register(hook("guard", HookEvent::PreTool, "", "deny: fine"))
        .unwrap();
}

#[test]
fn empty_matcher_matches_every_tool() {
    let registry = registry(vec![
        hook("all", HookEvent::PreTool, "", "noop"),
        hook("turn", HookEvent::TurnStart, "  ", "noop"),
    ]);
    assert_eq!(
        registry
            .matching(HookEvent::PreTool, Some("read_file"))
            .len(),
        1
    );
    assert_eq!(
        registry
            .matching(HookEvent::PreTool, Some("write_file"))
            .len(),
        1
    );
    // 非工具事件下，空 matcher 也匹配。
    assert_eq!(registry.matching(HookEvent::TurnStart, None).len(), 1);
}

#[test]
fn glob_matchers_select_tools() {
    let registry = registry(vec![
        hook("writers", HookEvent::PreTool, "write_*", "noop"),
        hook("exact", HookEvent::PreTool, "read_file", "noop"),
        hook("question", HookEvent::PreTool, "a?c", "noop"),
    ]);
    let matched = |tool: &str| -> Vec<String> {
        registry
            .matching(HookEvent::PreTool, Some(tool))
            .iter()
            .map(|hook| hook.name.clone())
            .collect()
    };
    assert_eq!(matched("write_file"), vec!["writers"]);
    assert_eq!(matched("read_file"), vec!["exact"]);
    assert_eq!(matched("abc"), vec!["question"]);
    assert!(matched("bash").is_empty());
}

#[test]
fn turn_events_ignore_tools_and_only_match_empty_matchers() {
    let registry = registry(vec![
        hook("plain", HookEvent::TurnStart, "", "noop"),
        hook("scoped", HookEvent::TurnStart, "write_*", "noop"),
    ]);
    let names: Vec<String> = registry
        .matching(HookEvent::TurnStart, None)
        .iter()
        .map(|hook| hook.name.clone())
        .collect();
    assert_eq!(names, vec!["plain"]);
    // 事件不同也不匹配。
    assert!(registry.matching(HookEvent::TurnEnd, None).is_empty());
}

#[test]
fn invalidation_hides_hooks_for_the_matching_event_only() {
    let mut registry = HookRegistry::new();
    let mut stale = hook("stale", HookEvent::PreTool, "", "warn");
    stale.invalidate_on = vec![HookEvent::TurnEnd];
    registry.register(stale).unwrap();
    registry
        .register(hook("fresh", HookEvent::PreTool, "", "warn"))
        .unwrap();

    assert_eq!(registry.matching(HookEvent::PreTool, Some("bash")).len(), 2);
    registry.invalidate(HookEvent::TurnEnd);
    assert!(registry.is_invalidated("stale"));
    assert!(!registry.is_invalidated("fresh"));
    let names: Vec<String> = registry
        .matching(HookEvent::PreTool, Some("bash"))
        .iter()
        .map(|hook| hook.name.clone())
        .collect();
    assert_eq!(names, vec!["fresh"]);
    // 失效是单向的。
    registry.invalidate(HookEvent::TurnStart);
    assert!(registry.is_invalidated("stale"));
}

#[test]
fn executor_requires_tool_names_only_for_tool_events() {
    let registry = registry(vec![hook("all", HookEvent::PreTool, "", "noop")]);
    let executor = HookExecutor::new(&registry);

    for tool in [None, Some(""), Some("   ")] {
        let error = executor.run(HookEvent::PreTool, tool).unwrap_err();
        assert!(
            error.to_string().contains("requires a tool name"),
            "{tool:?}: {error}"
        );
    }
    let error = executor
        .run(HookEvent::TurnStart, Some("bash"))
        .unwrap_err();
    assert!(
        error.to_string().contains("does not take a tool name"),
        "{error}"
    );
    // 空字符串对 turn 事件等价于没给。
    assert!(executor.run(HookEvent::TurnStart, Some("")).is_ok());
}

#[test]
fn executor_reports_matches_in_registration_order() {
    let registry = registry(vec![
        hook("first", HookEvent::PreTool, "", "noop"),
        hook("second", HookEvent::PreTool, "", "warn: careful"),
        hook("other", HookEvent::PostTool, "", "noop"),
    ]);
    let execution = HookExecutor::new(&registry)
        .run(HookEvent::PreTool, Some("bash"))
        .unwrap();
    assert_eq!(execution.matched, vec!["first", "second"]);
    assert_eq!(execution.warnings, vec!["hook second: careful"]);
    assert!(!execution.is_denied());
}

#[test]
fn first_deny_stops_evaluation() {
    let registry = registry(vec![
        hook("warned", HookEvent::PreTool, "", "warn: notice"),
        hook("guard", HookEvent::PreTool, "", "deny: no writes"),
        hook(
            "unreached",
            HookEvent::PreTool,
            "",
            "warn: should not appear",
        ),
    ]);
    let execution = HookExecutor::new(&registry)
        .run(HookEvent::PreTool, Some("write_file"))
        .unwrap();
    assert_eq!(execution.matched, vec!["warned", "guard"]);
    assert_eq!(execution.warnings, vec!["hook warned: notice"]);
    let denial = execution.denial.unwrap();
    assert_eq!(denial.hook, "guard");
    assert_eq!(denial.reason, "no writes");
}

#[test]
fn default_messages_name_the_event_and_tool() {
    let pre = registry(vec![
        hook("w", HookEvent::PreTool, "", "warn"),
        hook("d", HookEvent::PreTool, "", "deny"),
    ]);
    let execution = HookExecutor::new(&pre)
        .run(HookEvent::PreTool, Some("write_file"))
        .unwrap();
    assert_eq!(execution.warnings, vec!["hook w: pre_tool for write_file"]);
    assert_eq!(
        execution.denial.unwrap().reason,
        "denied pre_tool for write_file"
    );

    let end = registry(vec![hook("w", HookEvent::TurnEnd, "", "warn")]);
    let execution = HookExecutor::new(&end)
        .run(HookEvent::TurnEnd, None)
        .unwrap();
    assert_eq!(execution.warnings, vec!["hook w: turn_end"]);
}

#[test]
fn empty_warn_and_deny_arguments_fall_back_to_defaults() {
    let registry = registry(vec![
        hook("w", HookEvent::PreTool, "", "warn:"),
        hook("d", HookEvent::PreTool, "", "deny:"),
    ]);
    let execution = HookExecutor::new(&registry)
        .run(HookEvent::PreTool, Some("bash"))
        .unwrap();
    assert_eq!(execution.warnings, vec!["hook w: pre_tool for bash"]);
    assert_eq!(execution.denial.unwrap().reason, "denied pre_tool for bash");
}

#[test]
fn unmatched_events_produce_an_empty_execution() {
    let registry = registry(vec![hook("a", HookEvent::PreTool, "write_*", "warn")]);
    let execution = HookExecutor::new(&registry)
        .run(HookEvent::PreTool, Some("read_file"))
        .unwrap();
    assert!(execution.matched.is_empty());
    assert!(execution.warnings.is_empty());
    assert!(execution.denial.is_none());
    assert!(!execution.is_denied());
}

// ---- HookTools 接线 ----

#[derive(Clone, Default)]
struct ProbeTools {
    calls: Arc<AtomicUsize>,
    begin: Arc<AtomicUsize>,
    end: Arc<AtomicUsize>,
    fail: bool,
}

impl ProbeTools {
    fn new() -> Self {
        Self::default()
    }

    fn failing() -> Self {
        Self {
            fail: true,
            ..Self::default()
        }
    }
}

impl ToolExecutor for ProbeTools {
    fn execute(&mut self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail {
            return Err(AgentError::Extension {
                message: "inner boom".into(),
            });
        }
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

fn request(tool: &str) -> ToolRequest {
    ToolRequest {
        call_id: "c1".into(),
        tool: tool.into(),
        read_only: true,
        ..ToolRequest::default()
    }
}

#[test]
fn pre_tool_deny_blocks_the_inner_call_and_reports_the_hook() {
    let probe = ProbeTools::new();
    let calls = Arc::clone(&probe.calls);
    let mut tools = HookTools::new(
        probe,
        registry(vec![hook(
            "guard",
            HookEvent::PreTool,
            "write_*",
            "deny: protected",
        )]),
    );

    let error = tools.execute(&request("write_file")).unwrap_err();
    match &error {
        AgentError::ToolDenied { tool, reason } => {
            assert_eq!(tool, "write_file");
            assert!(reason.contains("guard"), "{reason}");
            assert!(reason.contains("protected"), "{reason}");
        }
        other => panic!("expected ToolDenied, got {other:?}"),
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0, "内层工具不能被调用");

    tools.execute(&request("read_file")).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn post_tool_hook_runs_without_changing_a_successful_outcome() {
    let probe = ProbeTools::new();
    let mut tools = HookTools::new(
        probe,
        registry(vec![hook("audit", HookEvent::PostTool, "", "warn: logged")]),
    );
    let outcome = tools.execute(&request("bash")).unwrap();
    assert_eq!(outcome.tool, "bash");
    assert!(outcome.passed);
}

#[test]
fn tool_error_is_preserved_over_the_post_hook_result() {
    let mut tools = HookTools::new(
        ProbeTools::failing(),
        registry(vec![hook("audit", HookEvent::PostTool, "", "warn: logged")]),
    );
    let error = tools.execute(&request("bash")).unwrap_err();
    assert!(error.to_string().contains("inner boom"), "{error}");
}

#[test]
fn turn_boundaries_pass_through_to_the_inner_executor() {
    let probe = ProbeTools::new();
    let (begin, end) = (Arc::clone(&probe.begin), Arc::clone(&probe.end));
    let mut tools = HookTools::new(
        probe,
        registry(vec![
            hook("start", HookEvent::TurnStart, "", "warn: go"),
            hook("done", HookEvent::TurnEnd, "", "noop"),
        ]),
    );
    tools.begin_turn(7, "objective").unwrap();
    tools.end_turn(true).unwrap();
    assert_eq!(begin.load(Ordering::SeqCst), 1);
    assert_eq!(end.load(Ordering::SeqCst), 1);
}

#[test]
fn hook_tools_exposes_the_registry_it_wraps() {
    let tools = HookTools::new(
        ProbeTools::new(),
        registry(vec![hook("guard", HookEvent::PreTool, "", "noop")]),
    );
    assert_eq!(tools.registry().len(), 1);
}

fn command_execution(hook_name: &str, argv: &[&str]) -> HookExecution {
    HookExecution {
        commands: vec![HookCommand {
            hook: hook_name.into(),
            argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
        }],
        ..HookExecution::default()
    }
}

#[test]
fn command_hook_success_does_not_deny() {
    let execution = command_execution("ok", &[env!("CARGO_BIN_EXE_trit-host"), "--help"]);
    let report = run_command_hooks(
        &execution,
        HookEvent::PreTool,
        std::time::Duration::from_secs(30),
    )
    .unwrap();
    assert!(report.denial.is_none(), "{report:?}");
}

#[test]
fn command_hook_failure_denies_pre_tool_and_only_warns_elsewhere() {
    let execution = command_execution(
        "guard",
        &[env!("CARGO_BIN_EXE_trit-host"), "no-such-subcommand"],
    );
    let pre = run_command_hooks(
        &execution,
        HookEvent::PreTool,
        std::time::Duration::from_secs(30),
    )
    .unwrap();
    let denial = pre.denial.expect("pre_tool 上的失败必须拒绝");
    assert_eq!(denial.hook, "guard");

    let post = run_command_hooks(
        &execution,
        HookEvent::PostTool,
        std::time::Duration::from_secs(30),
    )
    .unwrap();
    assert!(post.denial.is_none(), "post_tool 不能事后否决");
    assert!(
        post.warnings
            .iter()
            .any(|warning| warning.contains("guard")),
        "{post:?}"
    );
}

#[test]
fn unspawnable_command_hook_denies_pre_tool() {
    let execution = command_execution("missing", &["trit-host-no-such-program-xyz"]);
    let report = run_command_hooks(
        &execution,
        HookEvent::PreTool,
        std::time::Duration::from_secs(30),
    )
    .unwrap();
    assert!(report.denial.is_some(), "{report:?}");
}

#[test]
fn declarative_deny_short_circuits_command_hooks() {
    let probe = ProbeTools::new();
    let calls = Arc::clone(&probe.calls);
    let mut hooks = HookRegistry::new();
    hooks.allow_commands(true);
    hooks
        .register(hook(
            "guard",
            HookEvent::PreTool,
            "",
            concat!("deny: ", "no writes"),
        ))
        .unwrap();
    hooks
        .register(hook(
            "side-effect",
            HookEvent::PreTool,
            "",
            concat!("run: ", "trit-host-no-such-program-xyz"),
        ))
        .unwrap();
    let mut tools = HookTools::new(probe, hooks);

    let error = tools.execute(&request("write_file")).unwrap_err();
    assert!(matches!(error, AgentError::ToolDenied { .. }), "{error:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn failing_command_hook_blocks_the_inner_tool_on_pre_tool() {
    let probe = ProbeTools::new();
    let calls = Arc::clone(&probe.calls);
    let mut hooks = HookRegistry::new();
    hooks.allow_commands(true);
    hooks
        .register(hook(
            "guard",
            HookEvent::PreTool,
            "",
            concat!("run: ", "trit-host-no-such-program-xyz"),
        ))
        .unwrap();
    let mut tools = HookTools::new(probe, hooks);

    let error = tools.execute(&request("write_file")).unwrap_err();
    assert!(matches!(error, AgentError::ToolDenied { .. }), "{error:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 0, "内层工具不能被调用");
}
