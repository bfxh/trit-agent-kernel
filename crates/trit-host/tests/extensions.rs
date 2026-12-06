//! 技能 / 命令 / hook 注册表：确定性匹配与 fail-closed。

use trit_host::{
    AgentError, CommandRegistry, CommandSpec, HookEvent, HookExecutor, HookRegistry, HookSpec,
    SkillIndex, SkillSpec,
};

fn skill(name: &str, triggers: &[&str]) -> SkillSpec {
    SkillSpec {
        name: name.into(),
        description: String::new(),
        triggers: triggers
            .iter()
            .map(|trigger| (*trigger).to_owned())
            .collect(),
        tools: Vec::new(),
        depends: Vec::new(),
        read_only: true,
        prompt: String::new(),
    }
}

fn command(name: &str, args: &[&str]) -> CommandSpec {
    command_with_prompt(name, args, "")
}

fn command_with_prompt(name: &str, args: &[&str], prompt: &str) -> CommandSpec {
    CommandSpec {
        name: name.into(),
        description: String::new(),
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        prompt: prompt.into(),
    }
}

fn hook(name: &str, event: HookEvent, matcher: &str) -> HookSpec {
    HookSpec {
        name: name.into(),
        event,
        matcher: matcher.into(),
        invalidate_on: Vec::new(),
        action: String::new(),
    }
}

fn hook_with_action(name: &str, event: HookEvent, matcher: &str, action: &str) -> HookSpec {
    let mut spec = hook(name, event, matcher);
    spec.action = action.into();
    spec
}

fn is_extension(error: &AgentError) -> bool {
    matches!(error, AgentError::Extension { .. })
}

#[test]
fn skills_reject_blank_and_duplicate() {
    let mut index = SkillIndex::new();
    assert!(is_extension(&index.register(skill("", &[])).unwrap_err()));
    assert!(is_extension(
        &index.register(skill("a", &[" "])).unwrap_err()
    ));

    index.register(skill("a", &["x"])).unwrap();
    assert!(is_extension(
        &index.register(skill("a", &["y"])).unwrap_err()
    ));
    assert_eq!(index.len(), 1);
    assert!(index.get("a").is_some());
}

#[test]
fn skill_triggers_prefer_longest_then_name() {
    let mut index = SkillIndex::new();
    index.register(skill("a", &["rev"])).unwrap();
    index.register(skill("b", &["review"])).unwrap();
    index.register(skill("c", &["review "])).unwrap();

    let hits: Vec<&str> = index
        .match_input("review src/lib.rs")
        .iter()
        .map(|skill| skill.name.as_str())
        .collect();
    assert_eq!(hits, vec!["c", "b", "a"]);

    assert!(index.match_input("deploy now").is_empty());
}

#[test]
fn commands_parse_and_reject_bad_input() {
    let mut registry = CommandRegistry::new();
    registry.register(command("review", &["path"])).unwrap();
    registry.register(command("clear", &[])).unwrap();

    let parsed = registry.parse(concat!("/review ", "src/lib.rs")).unwrap();
    assert_eq!(parsed.name, "review");
    assert_eq!(parsed.args, vec!["src/lib.rs"]);

    assert!(registry.parse("/clear").unwrap().args.is_empty());
    assert!(is_extension(&registry.parse("review src").unwrap_err()));
    assert!(is_extension(&registry.parse("/unknown").unwrap_err()));
    assert!(is_extension(&registry.parse("/review").unwrap_err()));
    assert!(is_extension(&registry.parse("/").unwrap_err()));
    assert!(is_extension(
        &registry.register(command("review", &[])).unwrap_err()
    ));
}

#[test]
fn hooks_match_event_and_tool_with_wildcards() {
    let mut registry = HookRegistry::new();
    registry
        .register(hook("all", HookEvent::PreTool, ""))
        .unwrap();
    registry
        .register(hook("write", HookEvent::PreTool, "write_*"))
        .unwrap();
    registry
        .register(hook("turn", HookEvent::TurnStart, ""))
        .unwrap();

    let pre_write: Vec<&str> = registry
        .matching(HookEvent::PreTool, Some("write_file"))
        .iter()
        .map(|hook| hook.name.as_str())
        .collect();
    assert_eq!(pre_write, vec!["all", "write"]);

    let pre_read: Vec<&str> = registry
        .matching(HookEvent::PreTool, Some("read_file"))
        .iter()
        .map(|hook| hook.name.as_str())
        .collect();
    assert_eq!(pre_read, vec!["all"]);

    // 非工具事件只匹配空 matcher。
    let turn: Vec<&str> = registry
        .matching(HookEvent::TurnStart, None)
        .iter()
        .map(|hook| hook.name.as_str())
        .collect();
    assert_eq!(turn, vec!["turn"]);

    assert!(is_extension(
        &registry
            .register(hook("all", HookEvent::TurnEnd, ""))
            .unwrap_err()
    ));
}

#[test]
fn hooks_invalidate_on_checkpoint_events() {
    let mut registry = HookRegistry::new();
    let mut lint = hook("lint", HookEvent::PostTool, "write_*");
    lint.invalidate_on = vec![HookEvent::TurnEnd];
    registry.register(lint).unwrap();
    registry
        .register(hook("audit", HookEvent::PostTool, ""))
        .unwrap();

    assert_eq!(
        registry
            .matching(HookEvent::PostTool, Some("write_file"))
            .len(),
        2
    );
    registry.invalidate(HookEvent::TurnEnd);
    let remaining: Vec<&str> = registry
        .matching(HookEvent::PostTool, Some("write_file"))
        .iter()
        .map(|hook| hook.name.as_str())
        .collect();
    assert_eq!(remaining, vec!["audit"]);
    assert!(registry.is_invalidated("lint"));
    assert!(!registry.is_invalidated("audit"));
}

#[test]
fn hook_executor_allows_with_noop_and_warn() {
    let mut registry = HookRegistry::new();
    registry
        .register(hook_with_action("audit", HookEvent::PreTool, "", "noop"))
        .unwrap();
    registry
        .register(hook_with_action(
            "lint",
            HookEvent::PreTool,
            "write_*",
            "warn: prefer smaller patches",
        ))
        .unwrap();
    registry
        .register(hook_with_action("bare", HookEvent::PreTool, "", "warn"))
        .unwrap();

    let execution = HookExecutor::new(&registry)
        .run(HookEvent::PreTool, Some("write_file"))
        .unwrap();
    assert_eq!(execution.matched, vec!["audit", "lint", "bare"]);
    assert_eq!(
        execution.warnings,
        vec![
            "hook lint: prefer smaller patches",
            "hook bare: pre_tool for write_file",
        ]
    );
    assert!(!execution.is_denied());

    // 非工具事件只匹配空 matcher，且不需要工具名。
    let turn = HookExecutor::new(&registry)
        .run(HookEvent::TurnStart, None)
        .unwrap();
    assert!(turn.matched.is_empty());
}

#[test]
fn hook_executor_denies_at_first_deny_and_stops() {
    let mut registry = HookRegistry::new();
    registry
        .register(hook_with_action(
            "guard",
            HookEvent::PreTool,
            "write_*",
            "deny: protected path",
        ))
        .unwrap();
    registry
        .register(hook_with_action("later", HookEvent::PreTool, "", "warn"))
        .unwrap();

    let execution = HookExecutor::new(&registry)
        .run(HookEvent::PreTool, Some("write_file"))
        .unwrap();
    assert_eq!(execution.matched, vec!["guard"]);
    assert!(execution.warnings.is_empty());
    let denial = execution.denial.unwrap();
    assert_eq!(denial.hook, "guard");
    assert_eq!(denial.reason, "protected path");

    // 默认 reason 带事件与工具名。
    let mut registry = HookRegistry::new();
    registry
        .register(hook_with_action(
            "guard",
            HookEvent::PreTool,
            "shell",
            "deny",
        ))
        .unwrap();
    let denial = HookExecutor::new(&registry)
        .run(HookEvent::PreTool, Some("shell"))
        .unwrap()
        .denial
        .unwrap();
    assert_eq!(denial.reason, "denied pre_tool for shell");

    // 匹配不上时放行。
    let execution = HookExecutor::new(&registry)
        .run(HookEvent::PreTool, Some("read_file"))
        .unwrap();
    assert!(execution.matched.is_empty());
}

#[test]
fn hook_registration_rejects_unknown_actions_and_bad_shapes() {
    let mut registry = HookRegistry::new();
    assert!(is_extension(
        &registry
            .register(hook_with_action(
                "shell",
                HookEvent::PreTool,
                "",
                "shell: rm -rf /"
            ))
            .unwrap_err()
    ));
    assert!(is_extension(
        &registry
            .register(hook_with_action("late", HookEvent::PostTool, "", "deny"))
            .unwrap_err()
    ));
    assert!(is_extension(
        &registry
            .register(hook_with_action("bad", HookEvent::PreTool, "foo[", "noop"))
            .unwrap_err()
    ));
    assert_eq!(registry.len(), 0);
}

#[test]
fn hook_executor_requires_event_tool_shape() {
    let registry = HookRegistry::new();
    assert!(is_extension(
        &HookExecutor::new(&registry)
            .run(HookEvent::PreTool, None)
            .unwrap_err()
    ));
    assert!(is_extension(
        &HookExecutor::new(&registry)
            .run(HookEvent::TurnEnd, Some("write_file"))
            .unwrap_err()
    ));
    assert!(
        HookExecutor::new(&registry)
            .run(HookEvent::TurnEnd, None)
            .unwrap()
            .matched
            .is_empty()
    );
}

#[test]
fn hook_executor_skips_invalidated_hooks() {
    let mut registry = HookRegistry::new();
    let mut lint = hook_with_action("lint", HookEvent::PostTool, "write_*", "warn");
    lint.invalidate_on = vec![HookEvent::TurnEnd];
    registry.register(lint).unwrap();
    registry
        .register(hook_with_action("audit", HookEvent::PostTool, "", "noop"))
        .unwrap();

    registry.invalidate(HookEvent::TurnEnd);
    let execution = HookExecutor::new(&registry)
        .run(HookEvent::PostTool, Some("write_file"))
        .unwrap();
    assert_eq!(execution.matched, vec!["audit"]);
    assert!(execution.warnings.is_empty());
}

#[test]
fn commands_expand_prompt_templates_and_fail_closed() {
    let mut registry = CommandRegistry::new();
    registry
        .register(command_with_prompt(
            "review",
            &["path"],
            "审查 {1}，范围：{args}",
        ))
        .unwrap();
    registry
        .register(command_with_prompt("clear", &[], "清空上下文"))
        .unwrap();

    assert_eq!(
        registry.expand(concat!("/review ", "src/lib.rs")).unwrap(),
        "审查 src/lib.rs，范围：src/lib.rs"
    );
    assert_eq!(registry.expand("/clear").unwrap(), "清空上下文");

    // 未知命令、参数数量不符、缺 `/`、没有模板都拒绝，不做部分展开。
    assert!(is_extension(&registry.expand("/unknown").unwrap_err()));
    assert!(is_extension(&registry.expand("/review").unwrap_err()));
    assert!(is_extension(&registry.expand("review src").unwrap_err()));
    assert!(is_extension(&registry.expand("/clear now").unwrap_err()));
}

#[test]
fn command_prompt_placeholders_are_validated_at_registration() {
    let mut registry = CommandRegistry::new();
    assert!(is_extension(
        &registry
            .register(command_with_prompt("bad", &["path"], "看 {2}"))
            .unwrap_err()
    ));
    assert!(is_extension(
        &registry
            .register(command_with_prompt("bad", &["path"], "看 {path}"))
            .unwrap_err()
    ));
    assert!(is_extension(
        &registry
            .register(command_with_prompt("bad", &[], "看 {1"))
            .unwrap_err()
    ));
}

#[test]
fn command_hooks_need_explicit_opt_in() {
    let mut registry = HookRegistry::new();
    let error = registry
        .register(hook_with_action(
            "lint",
            HookEvent::PostTool,
            "",
            concat!("run: ", "cargo fmt --check"),
        ))
        .unwrap_err();
    assert!(is_extension(&error), "{error:?}");
    assert!(error.to_string().contains("--allow-hook-commands"));

    registry.allow_commands(true);
    registry
        .register(hook_with_action(
            "lint",
            HookEvent::PostTool,
            "",
            concat!("run: ", "cargo fmt --check"),
        ))
        .unwrap();
    assert!(registry.commands_allowed());

    let execution = HookExecutor::new(&registry)
        .run(HookEvent::PostTool, Some("write_file"))
        .unwrap();
    assert_eq!(execution.matched, vec!["lint".to_owned()]);
    assert_eq!(execution.commands.len(), 1);
    assert_eq!(execution.commands[0].hook, "lint");
    assert_eq!(
        execution.commands[0].argv,
        vec!["cargo".to_owned(), "fmt".to_owned(), "--check".to_owned()]
    );
}

#[test]
fn run_action_needs_a_program() {
    let mut registry = HookRegistry::new();
    registry.allow_commands(true);
    assert!(is_extension(
        &registry
            .register(hook_with_action("empty", HookEvent::TurnEnd, "", "run:"))
            .unwrap_err()
    ));
    assert!(is_extension(
        &registry
            .register(hook_with_action(
                "space",
                HookEvent::TurnEnd,
                "",
                "run:    "
            ))
            .unwrap_err()
    ));
}
