//! 技能 / 命令 / hook 的静态注册表（B7.9）。
//!
//! 注册表是**纯数据 + 确定性匹配**，不做 I/O、不发请求：
//!
//! 1. [`SkillIndex`]：技能索引。名字唯一；触发词匹配按“最长触发词优先、平局按名字”
//!    排序，保证同一输入得到同一结果。
//! 2. [`CommandRegistry`]：斜杠命令解析。必须 `/name args...`；未知命令、参数数量
//!    不符、缺 `/` 前缀一律 fail-closed。
//! 3. [`HookRegistry`]：按事件 + 工具名匹配 hook；`matcher` 支持 `*` 通配，
//!    空 pattern 表示全部；`invalidate_on` 与检查点/失效联动——被失效的 hook
//!    不再出现在匹配结果里。
//! 4. [`HookExecutor`]：求值匹配到的动作——`noop` / `warn` / `deny` / `run`；
//!    `deny` 只在 `pre_tool` 生效，按注册顺序求值，首个 deny 短路。
//!
//! 这一层不启动进程、不执行 shell：`run` 动作只被**收集**成 [`HookCommand`]，
//! 真正执行由 `hook_tools::run_command_hooks` 负责，且必须宿主显式开启。
//! 动作语法与失败边界见 `docs/EXTENSIONS.md`。

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::AgentError;

/// 一个技能定义。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillSpec {
    /// 唯一名字。
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// 触发词；输入以其中任一开头即匹配。
    #[serde(default)]
    pub triggers: Vec<String>,
    /// 技能允许调用的工具名（显式白名单）。
    #[serde(default)]
    pub tools: Vec<String>,
    /// 必须先加载的依赖技能名；解析时递归展开，依赖排在前面。
    #[serde(default)]
    pub depends: Vec<String>,
    /// 技能是否只读；只读技能的工具白名单必须全部是只读工具。
    #[serde(default)]
    pub read_only: bool,
    /// 注入给模型的指令文本。
    #[serde(default)]
    pub prompt: String,
}

impl SkillSpec {
    fn validate(&self) -> Result<(), AgentError> {
        if self.name.trim().is_empty() {
            return Err(extension("skill name is blank"));
        }
        if self
            .triggers
            .iter()
            .any(|trigger| trigger.trim().is_empty())
        {
            return Err(extension(format!(
                "skill {} has a blank trigger",
                self.name
            )));
        }
        if self
            .depends
            .iter()
            .any(|dependency| dependency.trim().is_empty())
        {
            return Err(extension(format!(
                "skill {} has a blank dependency",
                self.name
            )));
        }
        Ok(())
    }
}

/// 技能索引：名字唯一，触发词确定性匹配。
#[derive(Debug, Clone, Default)]
pub struct SkillIndex {
    skills: BTreeMap<String, SkillSpec>,
}

impl SkillIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, skill: SkillSpec) -> Result<(), AgentError> {
        skill.validate()?;
        if self.skills.contains_key(&skill.name) {
            return Err(extension(format!("duplicate skill {}", skill.name)));
        }
        self.skills.insert(skill.name.clone(), skill);
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<&SkillSpec> {
        self.skills.get(name)
    }

    pub fn len(&self) -> usize {
        self.skills.len()
    }

    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }

    /// 按名字升序的技能列表。
    pub fn skills(&self) -> impl Iterator<Item = &SkillSpec> {
        self.skills.values()
    }

    /// 触发词匹配：返回命中的技能，最长触发词优先，平局按名字升序。
    pub fn match_input(&self, input: &str) -> Vec<&SkillSpec> {
        let input = input.trim();
        let mut hits: Vec<(&SkillSpec, usize)> = Vec::new();
        for skill in self.skills.values() {
            if let Some(len) = skill
                .triggers
                .iter()
                .filter(|trigger| input.starts_with(trigger.as_str()))
                .map(|trigger| trigger.len())
                .max()
            {
                hits.push((skill, len));
            }
        }
        hits.sort_by(|(left, left_len), (right, right_len)| {
            right_len
                .cmp(left_len)
                .then_with(|| left.name.cmp(&right.name))
        });
        hits.into_iter().map(|(skill, _)| skill).collect()
    }
}

/// 一个斜杠命令定义。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandSpec {
    /// 命令名（不含 `/`）。
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// 参数名列表；解析出的参数数量必须与之一致。
    #[serde(default)]
    pub args: Vec<String>,
    /// 展开模板：`{1}`..`{n}` 取第 n 个参数，`{args}` 取全部参数（空格连接）。
    #[serde(default)]
    pub prompt: String,
}

/// 一次成功解析的命令。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedCommand {
    pub name: String,
    pub args: Vec<String>,
}

/// 斜杠命令注册表。
#[derive(Debug, Clone, Default)]
pub struct CommandRegistry {
    commands: BTreeMap<String, CommandSpec>,
}

impl CommandRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, command: CommandSpec) -> Result<(), AgentError> {
        if command.name.trim().is_empty() {
            return Err(extension("command name is blank"));
        }
        if self.commands.contains_key(&command.name) {
            return Err(extension(format!("duplicate command {}", command.name)));
        }
        // 模板越界留到展开时才报错就晚了：注册期就把非法占位符拒掉。
        for token in placeholders(&command.prompt)? {
            let known = token == "args"
                || token
                    .parse::<usize>()
                    .is_ok_and(|index| (1..=command.args.len()).contains(&index));
            if !known {
                return Err(extension(format!(
                    "command {} prompt references unknown placeholder {{{token}}}",
                    command.name
                )));
            }
        }
        self.commands.insert(command.name.clone(), command);
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<&CommandSpec> {
        self.commands.get(name)
    }

    /// 按名字升序的命令列表。
    pub fn commands(&self) -> impl Iterator<Item = &CommandSpec> {
        self.commands.values()
    }

    /// 展开 `/name args...` 成 prompt 文本。
    ///
    /// 解析失败、模板为空、占位符越界一律返回 `extension` 错误，不做部分展开。
    pub fn expand(&self, input: &str) -> Result<String, AgentError> {
        let parsed = self.parse(input)?;
        let spec = self
            .commands
            .get(&parsed.name)
            .ok_or_else(|| extension(format!("unknown command {}", parsed.name)))?;
        if spec.prompt.trim().is_empty() {
            return Err(extension(format!(
                "command {} has no prompt template",
                parsed.name
            )));
        }
        let mut out = String::new();
        let mut rest = spec.prompt.as_str();
        while let Some(start) = rest.find('{') {
            let after = &rest[start + 1..];
            let end = after
                .find('}')
                .ok_or_else(|| extension("command prompt has an unclosed '{'"))?;
            let token = &after[..end];
            let replacement = if token == "args" {
                parsed.args.join(" ")
            } else {
                let index: usize = token
                    .parse()
                    .map_err(|_| extension(format!("unknown placeholder {{{token}}}")))?;
                parsed
                    .args
                    .get(index.wrapping_sub(1))
                    .cloned()
                    .ok_or_else(|| extension(format!("placeholder {{{token}}} has no argument")))?
            };
            out.push_str(&rest[..start]);
            out.push_str(&replacement);
            rest = &after[end + 1..];
        }
        out.push_str(rest);
        Ok(out)
    }

    /// 解析 `/name arg...`。
    ///
    /// 缺 `/` 前缀、未知命令、参数数量不符都返回 `extension` 错误。
    pub fn parse(&self, input: &str) -> Result<ParsedCommand, AgentError> {
        let input = input.trim();
        let Some(rest) = input.strip_prefix('/') else {
            return Err(extension(format!("command must start with '/': {input:?}")));
        };
        let mut parts = rest.split_whitespace();
        let name = parts.next().unwrap_or_default();
        if name.is_empty() {
            return Err(extension("command name is blank"));
        }
        let spec = self
            .commands
            .get(name)
            .ok_or_else(|| extension(format!("unknown command {name}")))?;
        let args: Vec<String> = parts.map(str::to_owned).collect();
        if args.len() != spec.args.len() {
            return Err(extension(format!(
                "command {name} expects {} arguments, got {}",
                spec.args.len(),
                args.len()
            )));
        }
        Ok(ParsedCommand {
            name: name.to_owned(),
            args,
        })
    }
}

/// hook 触发事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookEvent {
    TurnStart,
    TurnEnd,
    PreTool,
    PostTool,
}

impl HookEvent {
    /// 稳定的 snake_case 名字，用于 CLI / 报告。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TurnStart => "turn_start",
            Self::TurnEnd => "turn_end",
            Self::PreTool => "pre_tool",
            Self::PostTool => "post_tool",
        }
    }

    /// 解析事件名：大小写不敏感，`-` 与 `_` 等价。
    pub fn parse(value: &str) -> Result<Self, AgentError> {
        let normalized = value.trim().to_ascii_lowercase().replace('-', "_");
        match normalized.as_str() {
            "turn_start" => Ok(Self::TurnStart),
            "turn_end" => Ok(Self::TurnEnd),
            "pre_tool" => Ok(Self::PreTool),
            "post_tool" => Ok(Self::PostTool),
            _ => Err(extension(format!(
                "unknown hook event {value:?}; expected turn_start, turn_end, pre_tool or post_tool"
            ))),
        }
    }
}

/// 一个 hook 定义。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookSpec {
    /// 唯一名字。
    pub name: String,
    /// 触发事件。
    pub event: HookEvent,
    /// 工具名匹配模式：空表示全部；支持 `*` 通配。
    #[serde(default)]
    pub matcher: String,
    /// 这些事件发生时不匹配该 hook。
    #[serde(default)]
    pub invalidate_on: Vec<HookEvent>,
    /// hook 动作描述（由 [`HookExecutor`] 求值）。
    ///
    /// 语法：空串 / `noop`、`warn` 或 `warn: message`、`deny` 或 `deny: reason`、
    /// `run: <program> [args...]`（需宿主显式开启命令 hook）。
    #[serde(default)]
    pub action: String,
}

impl HookSpec {
    fn validate(&self) -> Result<(), AgentError> {
        if self.name.trim().is_empty() {
            return Err(extension("hook name is blank"));
        }
        let matcher = self.matcher.trim();
        if !matcher.is_empty() && globset::Glob::new(matcher).is_err() {
            return Err(extension(format!(
                "hook {} has an invalid matcher {:?}",
                self.name, self.matcher
            )));
        }
        let action = HookAction::parse(&self.action)?;
        if matches!(action, HookAction::Deny { .. }) && self.event != HookEvent::PreTool {
            return Err(extension(format!(
                "hook {} uses deny on {}; only pre_tool can deny",
                self.name,
                self.event.as_str()
            )));
        }
        Ok(())
    }
}

/// hook 注册表：按事件 + 工具名匹配，支持失效联动。
#[derive(Debug, Clone, Default)]
pub struct HookRegistry {
    hooks: Vec<HookSpec>,
    invalidated: BTreeSet<String>,
    allow_commands: bool,
}

impl HookRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 显式开启命令动作；默认关闭——未开启时注册 `run:` 直接失败。
    pub fn allow_commands(&mut self, allow: bool) {
        self.allow_commands = allow;
    }

    pub fn commands_allowed(&self) -> bool {
        self.allow_commands
    }

    pub fn register(&mut self, hook: HookSpec) -> Result<(), AgentError> {
        if self.hooks.iter().any(|existing| existing.name == hook.name) {
            return Err(extension(format!("duplicate hook {}", hook.name)));
        }
        hook.validate()?;
        if !self.allow_commands
            && matches!(HookAction::parse(&hook.action)?, HookAction::Run { .. })
        {
            return Err(extension(format!(
                "hook {} uses a command action but command hooks are disabled; pass --allow-hook-commands",
                hook.name
            )));
        }
        self.hooks.push(hook);
        Ok(())
    }

    /// 按注册顺序返回匹配的 hook；已失效的跳过。
    ///
    /// `tool` 为 `None` 表示非工具事件（TurnStart/TurnEnd），此时只按事件匹配。
    pub fn matching(&self, event: HookEvent, tool: Option<&str>) -> Vec<&HookSpec> {
        self.hooks
            .iter()
            .filter(|hook| hook.event == event && !self.invalidated.contains(&hook.name))
            .filter(|hook| match tool {
                Some(tool) => matches_pattern(&hook.matcher, tool),
                None => hook.matcher.trim().is_empty(),
            })
            .collect()
    }

    /// 触发失效：`invalidate_on` 含 `event` 的 hook 被标记失效。
    pub fn invalidate(&mut self, event: HookEvent) {
        for hook in &self.hooks {
            if hook.invalidate_on.contains(&event) {
                self.invalidated.insert(hook.name.clone());
            }
        }
    }

    pub fn is_invalidated(&self, name: &str) -> bool {
        self.invalidated.contains(name)
    }

    pub fn len(&self) -> usize {
        self.hooks.len()
    }

    pub fn invalidated_len(&self) -> usize {
        self.invalidated.len()
    }

    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }
}

/// 一个声明式 hook 动作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookAction {
    /// 只记录匹配，不产生效果。
    Noop,
    /// 产生一条警告，继续执行。`None` 表示用默认文案。
    Warn { message: Option<String> },
    /// 拒绝 `pre_tool` 调用。`None` 表示用默认文案。
    Deny { reason: Option<String> },
    /// 交给宿主执行层运行的外部命令；注册表本身不启动进程。
    Run { argv: Vec<String> },
}

impl HookAction {
    /// 解析动作字符串；未知动作 fail-closed。
    pub fn parse(raw: &str) -> Result<Self, AgentError> {
        let raw = raw.trim();
        if raw.is_empty() || raw.eq_ignore_ascii_case("noop") {
            return Ok(Self::Noop);
        }
        let (verb, argument) = match raw.split_once(':') {
            Some((verb, argument)) => (verb.trim(), Some(argument.trim())),
            None => (raw, None),
        };
        match verb.to_ascii_lowercase().as_str() {
            "warn" => Ok(Self::Warn {
                message: argument.map(str::to_owned),
            }),
            "deny" => Ok(Self::Deny {
                reason: argument.map(str::to_owned),
            }),
            // 只按空白切分、不走 shell：引号、管道、重定向都不会被解释，
            // 需要这些语义时由用户显式写 `run: bash -lc ...`。
            "run" => {
                let argv: Vec<String> = argument
                    .unwrap_or_default()
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect();
                if argv.is_empty() {
                    return Err(extension(
                        "run action needs a command: run: <program> [args...]",
                    ));
                }
                Ok(Self::Run { argv })
            }
            _ => Err(extension(format!(
                "unknown hook action {raw:?}; expected noop, warn[: message], deny[: reason] or run: <program> [args...]"
            ))),
        }
    }
}

/// 一个待执行的命令动作。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookCommand {
    pub hook: String,
    pub argv: Vec<String>,
}

/// 一次 deny 的归因。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookDenial {
    pub hook: String,
    pub reason: String,
}

/// 一次 hook 求值结果。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookExecution {
    /// 已求值的 hook 名字，按注册顺序；deny 之后的 hook 不再求值。
    pub matched: Vec<String>,
    /// `warn` 动作产生的提示。
    pub warnings: Vec<String>,
    /// 首个 deny；`None` 表示放行。
    pub denial: Option<HookDenial>,
    /// `run` 动作，按注册顺序；宿主执行层负责运行，本层不启动进程。
    #[serde(default)]
    pub commands: Vec<HookCommand>,
}

impl HookExecution {
    pub fn is_denied(&self) -> bool {
        self.denial.is_some()
    }
}

/// 执行 hook 匹配结果：纯计算，不启动进程、不做 I/O。
#[derive(Debug, Clone, Copy)]
pub struct HookExecutor<'a> {
    registry: &'a HookRegistry,
}

impl<'a> HookExecutor<'a> {
    pub fn new(registry: &'a HookRegistry) -> Self {
        Self { registry }
    }

    /// 对指定事件求值匹配到的 hook。
    ///
    /// - `pre_tool` / `post_tool` 必须给工具名；`turn_start` / `turn_end` 不能给。
    /// - 按注册顺序求值；`noop` 计入 `matched`，`warn` 收集提示，
    ///   `run` 收集进 `commands`，首个 `deny` 立即返回，后续 hook 不再求值。
    pub fn run(&self, event: HookEvent, tool: Option<&str>) -> Result<HookExecution, AgentError> {
        let tool = normalize_tool(event, tool)?;
        let mut execution = HookExecution::default();
        for hook in self.registry.matching(event, tool) {
            let action = HookAction::parse(&hook.action)?;
            execution.matched.push(hook.name.clone());
            match action {
                HookAction::Noop => {}
                HookAction::Run { argv } => execution.commands.push(HookCommand {
                    hook: hook.name.clone(),
                    argv,
                }),
                HookAction::Warn { message } => {
                    let message = message.filter(|message| !message.is_empty());
                    execution.warnings.push(format!(
                        "hook {}: {}",
                        hook.name,
                        message.unwrap_or_else(|| default_message(event, tool))
                    ));
                }
                HookAction::Deny { reason } => {
                    let reason = reason.filter(|reason| !reason.is_empty());
                    execution.denial = Some(HookDenial {
                        hook: hook.name.clone(),
                        reason: reason
                            .unwrap_or_else(|| format!("denied {}", default_message(event, tool))),
                    });
                    break;
                }
            }
        }
        Ok(execution)
    }
}

fn normalize_tool(event: HookEvent, tool: Option<&str>) -> Result<Option<&str>, AgentError> {
    match event {
        HookEvent::PreTool | HookEvent::PostTool => match tool.map(str::trim) {
            Some(tool) if !tool.is_empty() => Ok(Some(tool)),
            _ => Err(extension(format!(
                "{} hook execution requires a tool name",
                event.as_str()
            ))),
        },
        HookEvent::TurnStart | HookEvent::TurnEnd => match tool.map(str::trim) {
            None => Ok(None),
            Some("") => Ok(None),
            Some(tool) => Err(extension(format!(
                "{} hook execution does not take a tool name, got {tool:?}",
                event.as_str()
            ))),
        },
    }
}

fn default_message(event: HookEvent, tool: Option<&str>) -> String {
    match tool {
        Some(tool) => format!("{} for {tool}", event.as_str()),
        None => event.as_str().to_owned(),
    }
}

/// 简单的 `*` 通配匹配；空 pattern 表示全部。
fn matches_pattern(pattern: &str, value: &str) -> bool {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return true;
    }
    globset::Glob::new(pattern)
        .map(|glob| glob.compile_matcher().is_match(value))
        .unwrap_or(false)
}

/// 取出模板里的 `{...}` 占位符；未闭合的 `{` 直接失败。
fn placeholders(template: &str) -> Result<Vec<&str>, AgentError> {
    let mut tokens = Vec::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        let after = &rest[start + 1..];
        let end = after
            .find('}')
            .ok_or_else(|| extension("command prompt has an unclosed '{'"))?;
        tokens.push(&after[..end]);
        rest = &after[end + 1..];
    }
    Ok(tokens)
}

fn extension(message: impl Into<String>) -> AgentError {
    AgentError::Extension {
        message: message.into(),
    }
}
