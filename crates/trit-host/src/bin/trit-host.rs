use std::error::Error;
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use trit_host::tools::{LocalTools, SandboxCommand, WorkspaceConfig};
use trit_host::{
    AgentContext, AgentContextPlanner, AgentContextTools, AgentHost, CacheLedger,
    CachePressurePolicy, CacheWindow, CheckpointStore, CheckpointingTools, ContextPolicy,
    ContextRequest, ExecutorSetup, FleetModelRoutes, GitCheckpointStore, GitCheckpointingTools,
    HeadlessConfig, InMemoryContext, LowHitPolicy, McpToolExecutor, Model, ModelProfile,
    MutationJournal, OpenAiConfig, OpenAiProvider, OpenAiSamplingHandler, OperationLease,
    PlanExecuteConfig, Proposal, Protocol, ProviderModel, ReasoningEffort, ReasonixWireProvider,
    RecoveryContext, ResolvedContext, RewindScope, SamplingHandler, ScriptedModel, SearchOrder,
    SelectionPressure, Sensitivity, Session, SupervisorConfig, SupervisorRuntime, TaskModelRoute,
    ToolCatalog, ToolExecutor, ToolSpec, WireEvent, WriteClaim, WriteGuard, default_tools,
    parse_wire_events, planner_catalog_specs, recovery_context_for_session,
    rewind_session_git_with_policy, rewind_session_with_policy, run_plan_then_execute_with,
    wrap_claim,
};
use trit_orch::alignment::AlignmentOptions;
use trit_orch::gate_chain::{
    self as gate_chain_mod, AlignmentStep, DeliveryStep, GateChainOptions,
};
use trit_reasonix::TurnSpec;

fn main() {
    if let Err(error) = run() {
        eprintln!("trit-host 报错：{error}");
        std::process::exit(2);
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    trit_host::concurrency_limit::configure_from_env();
    let mut args = std::env::args().skip(1);
    let command = args.next().unwrap_or_default();
    if command.is_empty() || command == "--help" || command == "-h" {
        usage();
        return Ok(());
    }
    if command == "rewind" {
        return run_rewind(args);
    }
    if command == "session-status" {
        return run_session_status(args);
    }
    if command == "session-archive" {
        return run_session_archive(args);
    }
    if command == "session-index" {
        return run_session_index(args);
    }
    if command == "session-scan" {
        return run_session_scan(args);
    }
    if command == "session-plan" {
        return run_session_plan(args);
    }
    if command == "session-dispatch" {
        return run_session_dispatch(args);
    }
    if command == "session-auto" {
        return run_session_auto(args);
    }
    if command == "session-advance" {
        return run_session_advance(args);
    }
    if command == "session-callback" {
        return run_session_callback(args);
    }
    if command == "session-run" {
        return run_session_run(args);
    }
    if command == "session-callback-verify" {
        return run_session_callback_verify(args);
    }
    if command == "session-fleet" {
        return run_session_fleet(args);
    }
    if command == "session-fleet-run" {
        return run_session_fleet_run(args);
    }
    if command == "session-fleet-remote" {
        return run_session_fleet_remote(args);
    }
    if command == "diagnostics" {
        return run_diagnostics(args);
    }
    if command == "tools" {
        return run_tools(args);
    }
    if command == "models" {
        return run_models(args);
    }
    if command == "context-migrate" {
        return run_context_migrate(args);
    }
    if command == "health" {
        return run_health(args);
    }
    if command == "settings" {
        return run_settings(args);
    }
    if command == "skills" {
        return run_skills(args);
    }
    if command == "hooks" {
        return run_hooks(args);
    }
    if command == "commands" {
        return run_commands(args);
    }
    if command == "context-plan" {
        return run_context_plan(args);
    }
    if command == "serve" {
        return run_serve(args);
    }
    if command == "peer" {
        return run_peer(args);
    }
    if command == "journal-status" {
        return run_journal_status(args);
    }
    if command == "memory" {
        return run_memory(args);
    }
    if command == "rewind-status" {
        return run_rewind_status(args);
    }
    if command == "appcontainer-run" {
        return run_appcontainer(args);
    }
    if command == "appcontainer-prune" {
        return run_appcontainer_prune(args);
    }
    if command == "subagent-echo" {
        return run_subagent_echo(args);
    }
    if command == "subagent-run" {
        return run_subagent_run(args);
    }
    if command == "subagent-fanout" {
        return run_subagent_fanout(args);
    }
    if command == "agent-plan" {
        return run_agent_plan(args);
    }
    if command == "agent-run" {
        return run_agent_run(args);
    }
    if command == "agent-eval" {
        return run_agent_eval(args);
    }
    if command == "agent-list" {
        return run_agent_list(args);
    }
    if command == "agent-sync" {
        return run_agent_sync(args);
    }
    if command == "agent-artifacts" {
        return run_agent_artifacts(args);
    }
    if command == "plan-exec" {
        return run_plan_exec(args);
    }
    if command == "remote-echo" {
        return run_remote_echo(args);
    }
    if command == "remote-plan" {
        return run_remote_plan_cli(args);
    }
    if command == "remote-health" {
        return run_remote_health(args);
    }
    if command == "remote-ledger" {
        return run_remote_ledger(args);
    }
    if command == "remote-exec" {
        return run_remote_exec(args);
    }
    if command != "run" {
        usage();
        return Err(fail(format!("未知命令：{command}")));
    }

    let mut task = None;
    let mut workspace = PathBuf::from(".");
    let mut repo_identity = false;
    let mut repo_expected = String::new();
    let mut task_kind = "agent".to_owned();
    let mut gate_chain = false;
    let mut handoff_packet: Option<PathBuf> = None;
    let mut handoff_state_hash = String::new();
    let mut handoff_attach = false;
    let mut alignment_manifest: Option<PathBuf> = None;
    let mut alignment_changed: Vec<String> = Vec::new();
    let mut alignment_changed_set = false;
    let mut alignment_no_git_changed = false;
    let mut gate_chain_post = false;
    let mut gate_chain_report: Option<PathBuf> = None;
    let mut gate_chain_post_report: Option<PathBuf> = None;
    let mut script = None;
    let mut wire: Option<PathBuf> = None;
    let mut max_steps = 8usize;
    let mut allow_write = false;
    let mut allow_secret_memory = false;
    let mut allow_shell = false;
    let mut session = None;
    let mut provider = "scripted".to_owned();
    let mut protocol_arg: Option<String> = None;
    let mut sandbox: Option<PathBuf> = None;
    let mut sandbox_args: Vec<String> = Vec::new();
    let mut allow_unsandboxed_shell = false;
    let mut allow_hardlinks = false;
    let mut forbid: Vec<PathBuf> = Vec::new();
    let mut forbid_globs: Vec<String> = Vec::new();
    let mut forbid_tools: Vec<String> = Vec::new();
    let mut forbid_commands: Vec<String> = Vec::new();
    let mut write_claim_paths: Vec<PathBuf> = Vec::new();
    let mut write_lease_owner: Option<String> = None;
    let mut write_journal = false;
    let mut write_journal_rollback = false;
    let mut resume = false;
    let mut context = ContextPolicy::default();
    let mut checkpoint_dir: Option<PathBuf> = None;
    let mut checkpoint_backend = "files".to_owned();
    let mut checkpoint_retain: Option<usize> = None;
    let mut context_catalog: Option<PathBuf> = None;
    let mut context_project: Option<String> = None;
    let mut context_session_id: Option<String> = None;
    let mut context_budget: u64 = 0;
    let mut context_window: u64 = 128_000;
    let mut model_max_output: u64 = 8_192;
    let mut supports_reasoning = false;
    let mut reasoning = ReasoningEffort::Off;
    let mut context_read_budget: usize = 16 * 1024;
    let mut context_read_max: usize = 8 * 1024;
    let mut cache_hit_threshold: u32 = 5_000;
    let mut low_hit_policy = LowHitPolicy::Keep;
    let mut cache_window_samples: usize = 64;
    let mut cache_window_ms: Option<u64> = None;
    let mut cache_pressure_scale_bp: u32 = 10_000;
    let mut cache_search_scale_bp: u32 = 10_000;
    let mut cache_search_order = SearchOrder::Resolver;
    let mut cache_task_selection = SelectionPressure::Normal;
    let mut cache_ledger_path: Option<PathBuf> = None;
    let mut supervisor_config: Option<SupervisorConfig> = None;
    let mut mcp_sampling = false;
    let mut mcp_sampling_model: Option<String> = None;
    let mut hooks_path: Option<PathBuf> = None;
    let mut allow_hook_commands = false;
    let mut commands_path: Option<PathBuf> = None;
    let mut commands_dir_path: Option<PathBuf> = None;
    let mut runtime_policy_path: Option<PathBuf> = None;
    let mut skill_names: Vec<String> = Vec::new();
    let mut skills_dir = PathBuf::from(".");
    let mut skills_dir_set = false;
    let mut skill_tools: Vec<String> = Vec::new();
    let mut skill_read_only = false;
    let mut skill_unrestricted = false;
    let mut approval = String::from("auto");
    let mut permission_policy_path: Option<PathBuf> = None;
    // 人类面默认输出 Markdown；需要机器消费时显式 `--output-format json`。
    let mut output_format = String::from("md");

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--task" => task = Some(next(&mut args, "--task")?),
            "--workspace" => workspace = PathBuf::from(next(&mut args, "--workspace")?),
            "--repo-identity" => repo_identity = true,
            "--repo-expected" => repo_expected = next(&mut args, "--repo-expected")?,
            "--task-kind" => task_kind = next(&mut args, "--task-kind")?,
            "--gate-chain" => gate_chain = true,
            "--handoff-packet" => {
                handoff_packet = Some(PathBuf::from(next(&mut args, "--handoff-packet")?));
            }
            "--handoff-state-hash" => {
                handoff_state_hash = next(&mut args, "--handoff-state-hash")?;
            }
            "--handoff-attach" => handoff_attach = true,
            "--alignment-manifest" => {
                alignment_manifest = Some(PathBuf::from(next(&mut args, "--alignment-manifest")?));
            }
            "--alignment-changed" => {
                alignment_changed.push(next(&mut args, "--alignment-changed")?);
            }
            "--alignment-changed-set" => alignment_changed_set = true,
            "--alignment-no-git-changed" => alignment_no_git_changed = true,
            "--gate-chain-post" => gate_chain_post = true,
            "--gate-chain-report" => {
                gate_chain_report = Some(PathBuf::from(next(&mut args, "--gate-chain-report")?));
            }
            "--gate-chain-post-report" => {
                gate_chain_post_report =
                    Some(PathBuf::from(next(&mut args, "--gate-chain-post-report")?));
            }
            "--script" => script = Some(PathBuf::from(next(&mut args, "--script")?)),
            "--wire" => wire = Some(PathBuf::from(next(&mut args, "--wire")?)),
            "--max-steps" => {
                max_steps = next(&mut args, "--max-steps")?
                    .parse()
                    .map_err(|error| fail(format!("--max-steps 取值无效：{error}")))?;
            }
            "--allow-write" => allow_write = true,
            "--allow-secret-memory" => allow_secret_memory = true,
            "--allow-shell" => allow_shell = true,
            "--session" => session = Some(PathBuf::from(next(&mut args, "--session")?)),
            "--provider" => provider = next(&mut args, "--provider")?,
            "--protocol" => protocol_arg = Some(next(&mut args, "--protocol")?),
            "--sandbox" => sandbox = Some(PathBuf::from(next(&mut args, "--sandbox")?)),
            "--sandbox-arg" => sandbox_args.push(next(&mut args, "--sandbox-arg")?),
            "--allow-unsandboxed-shell" => allow_unsandboxed_shell = true,
            "--allow-hardlinks" => allow_hardlinks = true,
            "--forbid" => forbid.push(PathBuf::from(next(&mut args, "--forbid")?)),
            "--forbid-glob" => forbid_globs.push(next(&mut args, "--forbid-glob")?),
            "--forbid-tool" => forbid_tools.push(next(&mut args, "--forbid-tool")?),
            "--forbid-command" => forbid_commands.push(next(&mut args, "--forbid-command")?),
            "--output-format" => {
                output_format = match next(&mut args, "--output-format")?.as_str() {
                    "md" | "markdown" => "md".into(),
                    "json" => "json".into(),
                    other => return Err(fail(format!("bad --output-format: {other}"))),
                };
            }
            "--write-claim" => {
                write_claim_paths.push(PathBuf::from(next(&mut args, "--write-claim")?));
            }
            "--write-lease" => write_lease_owner = Some(next(&mut args, "--write-lease")?),
            "--write-journal" => write_journal = true,
            "--write-journal-rollback" => write_journal_rollback = true,
            "--resume" => resume = true,
            "--checkpoint-dir" => {
                checkpoint_dir = Some(PathBuf::from(next(&mut args, "--checkpoint-dir")?));
            }
            "--checkpoint-backend" => checkpoint_backend = next(&mut args, "--checkpoint-backend")?,
            "--checkpoint-retain" => {
                checkpoint_retain = Some(
                    next(&mut args, "--checkpoint-retain")?
                        .parse()
                        .map_err(|error| fail(format!("bad --checkpoint-retain: {error}")))?,
                );
            }
            "--context-receipts" => {
                context.max_receipts = next(&mut args, "--context-receipts")?
                    .parse()
                    .map_err(|error| fail(format!("bad --context-receipts: {error}")))?;
            }
            "--context-chars" => {
                context.max_chars = next(&mut args, "--context-chars")?
                    .parse()
                    .map_err(|error| fail(format!("--context-chars 取值无效：{error}")))?;
            }
            "--context-output" => {
                context.max_output_chars = next(&mut args, "--context-output")?
                    .parse()
                    .map_err(|error| fail(format!("bad --context-output: {error}")))?;
            }
            "--context-catalog" => {
                context_catalog = Some(PathBuf::from(next(&mut args, "--context-catalog")?));
            }
            "--context-project" => context_project = Some(next(&mut args, "--context-project")?),
            "--context-session-id" => {
                context_session_id = Some(next(&mut args, "--context-session-id")?);
            }
            "--context-budget" => {
                context_budget = next(&mut args, "--context-budget")?
                    .parse()
                    .map_err(|error| fail(format!("bad --context-budget: {error}")))?;
            }
            "--context-window" => {
                context_window = next(&mut args, "--context-window")?
                    .parse()
                    .map_err(|error| fail(format!("bad --context-window: {error}")))?;
            }
            "--model-max-output" => {
                model_max_output = next(&mut args, "--model-max-output")?
                    .parse()
                    .map_err(|error| fail(format!("bad --model-max-output: {error}")))?;
            }
            "--supports-reasoning" => supports_reasoning = true,
            "--reasoning" => {
                reasoning = parse_reasoning(&next(&mut args, "--reasoning")?)?;
            }
            "--context-read-budget" => {
                context_read_budget = next(&mut args, "--context-read-budget")?
                    .parse()
                    .map_err(|error| fail(format!("bad --context-read-budget: {error}")))?;
            }
            "--context-read-max" => {
                context_read_max = next(&mut args, "--context-read-max")?
                    .parse()
                    .map_err(|error| fail(format!("--context-read-max 取值无效：{error}")))?;
            }
            "--cache-hit-threshold" => {
                cache_hit_threshold = next(&mut args, "--cache-hit-threshold")?
                    .parse()
                    .map_err(|error| fail(format!("bad --cache-hit-threshold: {error}")))?;
            }
            "--cache-low-hit-policy" => {
                low_hit_policy = parse_low_hit_policy(&next(&mut args, "--cache-low-hit-policy")?)?;
            }
            "--cache-window-samples" => {
                cache_window_samples = next(&mut args, "--cache-window-samples")?
                    .parse()
                    .map_err(|error| fail(format!("bad --cache-window-samples: {error}")))?;
            }
            "--cache-window-ms" => {
                cache_window_ms = Some(
                    next(&mut args, "--cache-window-ms")?
                        .parse()
                        .map_err(|error| fail(format!("bad --cache-window-ms: {error}")))?,
                );
            }
            "--cache-pressure-scale-bp" => {
                cache_pressure_scale_bp = next(&mut args, "--cache-pressure-scale-bp")?
                    .parse()
                    .map_err(|error| fail(format!("bad --cache-pressure-scale-bp: {error}")))?;
            }
            "--cache-search-scale-bp" => {
                cache_search_scale_bp = next(&mut args, "--cache-search-scale-bp")?
                    .parse()
                    .map_err(|error| fail(format!("bad --cache-search-scale-bp: {error}")))?;
            }
            "--cache-search-order" => {
                cache_search_order = parse_search_order(&next(&mut args, "--cache-search-order")?)?;
            }
            "--cache-task-selection" => {
                cache_task_selection =
                    parse_task_selection(&next(&mut args, "--cache-task-selection")?)?;
            }
            "--cache-ledger" => {
                cache_ledger_path = Some(PathBuf::from(next(&mut args, "--cache-ledger")?));
            }
            "--supervisor-config" => {
                let path = PathBuf::from(next(&mut args, "--supervisor-config")?);
                let text = std::fs::read_to_string(&path).map_err(|error| {
                    fail(format!(
                        "read supervisor config {}: {error}",
                        path.display()
                    ))
                })?;
                supervisor_config = Some(
                    serde_json::from_str::<SupervisorConfig>(&text)
                        .map_err(|error| fail(format!("parse supervisor config: {error}")))?,
                );
            }
            "--mcp-sampling" => mcp_sampling = true,
            "--mcp-sampling-model" => {
                mcp_sampling_model = Some(next(&mut args, "--mcp-sampling-model")?);
            }
            "--hooks" => hooks_path = Some(PathBuf::from(next(&mut args, "--hooks")?)),
            "--allow-hook-commands" => allow_hook_commands = true,
            "--commands" => commands_path = Some(PathBuf::from(next(&mut args, "--commands")?)),
            "--commands-dir" => {
                commands_dir_path = Some(PathBuf::from(next(&mut args, "--commands-dir")?))
            }
            "--policy" => runtime_policy_path = Some(PathBuf::from(next(&mut args, "--policy")?)),
            "--skill" => skill_names.push(next(&mut args, "--skill")?),
            "--approval" => approval = next(&mut args, "--approval")?,
            "--permission-policy" => {
                permission_policy_path =
                    Some(PathBuf::from(next(&mut args, "--permission-policy")?));
            }
            "--skills-dir" => {
                skills_dir = PathBuf::from(next(&mut args, "--skills-dir")?);
                skills_dir_set = true;
            }
            "--help" | "-h" => {
                usage();
                return Ok(());
            }
            other => return Err(fail(format!("未知参数：{other}"))),
        }
    }

    // 命令来源必须唯一：两个来源拼起来的注册表没人能预测。
    if commands_path.is_some() && commands_dir_path.is_some() {
        return Err(fail("--commands 与 --commands-dir 只能给一个".to_owned()));
    }
    // hook 配置在装配工具前加载；非法动作/越界 deny 在注册期失败关闭。
    let hook_registry = hooks_path
        .as_ref()
        .map(|path| load_hook_registry(path, allow_hook_commands))
        .transpose()?;
    let runtime_policy = runtime_policy_path
        .as_ref()
        .map(|path| {
            let text = std::fs::read_to_string(path)
                .map_err(|error| fail(format!("read policy {}: {error}", path.display())))?;
            trit_host::Policy::from_json_str(&text)
                .map(Arc::new)
                .map_err(|error| fail(format!("parse policy {}: {error}", path.display())))
        })
        .transpose()?;
    let mut objective = task.unwrap_or_else(|| "headless task".into());
    // 自定义斜杠命令：任务以 `/` 开头就按注册表展开；未知命令直接失败，不把 `/x` 原样丢给模型。
    if objective.trim_start().starts_with('/') {
        if let Some(path) = commands_path.as_ref() {
            objective = load_command_registry(path)?
                .expand(&objective)
                .map_err(|error| fail(error.to_string()))?;
        } else if let Some(dir) = commands_dir_path.as_ref() {
            objective = load_command_registry_from_dir(dir)?
                .expand(&objective)
                .map_err(|error| fail(error.to_string()))?;
        }
    }
    if !skill_names.is_empty() || skills_dir_set {
        let scan =
            trit_host::discover_skills_with(&skills_dir, &trit_host::SkillScanOptions::default());
        let plan = trit_host::plan_skills(&scan, &skill_names, &objective).map_err(fail)?;
        skill_tools = plan.tools.clone();
        skill_read_only = plan.read_only;
        skill_unrestricted = plan.unrestricted;
        if plan.unrestricted {
            eprintln!(
                "skill: {} 声明了 tools:[\"*\"]，工具白名单层不生效（完整工具面）",
                plan.skills
                    .iter()
                    .map(|skill| skill.spec.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        for skill in &plan.skills {
            if skill.prompt_truncated {
                eprintln!(
                    "skill: {} prompt truncated at {} chars (from {})",
                    skill.spec.name,
                    trit_host::DEFAULT_MAX_PROMPT_CHARS,
                    skill.path.display()
                );
            } else {
                eprintln!(
                    "skill：{}（{} 个字符，来源 {}）",
                    skill.spec.name,
                    skill.spec.prompt.chars().count(),
                    skill.path.display()
                );
            }
        }
        objective.push_str(&plan.prompt_suffix());
    }
    let mut permission = match permission_policy_path.as_ref() {
        Some(path) => {
            let text = std::fs::read_to_string(path).map_err(|error| {
                fail(format!(
                    "read permission policy {}: {error}",
                    path.display()
                ))
            })?;
            serde_json::from_str::<trit_host::PermissionPolicy>(&text)
                .map_err(|error| fail(format!("parse permission policy: {error}")))?
        }
        None => trit_host::PermissionPolicy::new(trit_host::PermissionMode::Auto),
    };
    permission.mode = match approval.as_str() {
        "ask" => trit_host::PermissionMode::Ask,
        "auto" => trit_host::PermissionMode::Auto,
        "yolo" => trit_host::PermissionMode::Yolo,
        "deny" => {
            permission.rules.push(trit_host::PermissionRule {
                tool: "*".into(),
                subject: None,
                decision: trit_host::PermissionDecision::Deny,
            });
            trit_host::PermissionMode::Auto
        }
        other => return Err(fail(format!("bad --approval: {other}"))),
    };
    let turn = TurnSpec {
        task: "headless".into(),
        objective,
        constraints: Vec::new(),
        stop_when: Vec::new(),
        min_assertions: 1,
        max_tokens: 1_000_000,
    };
    let tool_policy = trit_host::ToolPolicy {
        hooks: hook_registry,
        allowed_tools: skill_tools,
        skills_unrestricted: skill_unrestricted,
        read_only: skill_read_only,
        runtime_policy,
        permission,
    };
    if allow_shell && sandbox.is_none() && !allow_unsandboxed_shell {
        return Err(fail(
            "--allow-shell requires --sandbox <program> or --allow-unsandboxed-shell",
        ));
    }
    if checkpoint_dir.is_some() && session.is_none() {
        return Err(fail("--checkpoint-dir requires --session"));
    }
    match checkpoint_backend.as_str() {
        "files" | "git" => {}
        other => return Err(fail(format!("bad --checkpoint-backend: {other}"))),
    }
    if checkpoint_backend == "git" && checkpoint_dir.is_none() {
        return Err(fail("--checkpoint-backend git requires --checkpoint-dir"));
    }
    if protocol_arg.is_some() && provider == "scripted" {
        return Err(fail("--protocol requires a non-scripted --provider"));
    }
    let protocol = match protocol_arg.as_deref() {
        Some(name) => Protocol::parse(name).map_err(|error| fail(error.to_string()))?,
        None => match provider.as_str() {
            "anthropic" => Protocol::AnthropicMessages,
            "gemini" => Protocol::GeminiGenerateContent,
            "deepseek" => Protocol::DeepSeekChat,
            "dashscope" => Protocol::DashScopeChat,
            "azure" => Protocol::AzureOpenAi,
            "bedrock" | "aws-bedrock" => Protocol::BedrockConverse,
            "vertex" | "vertex-ai" => Protocol::VertexGenerateContent,
            "openai-responses" | "responses" => Protocol::OpenAiResponses,
            _ => Protocol::OpenAiChat,
        },
    };
    if context_catalog.is_some() && provider == "scripted" {
        return Err(fail("--context-catalog requires a real provider"));
    }
    if mcp_sampling_model.is_some() && !mcp_sampling {
        return Err(fail("--mcp-sampling-model requires --mcp-sampling"));
    }
    if mcp_sampling && provider == "scripted" {
        return Err(fail("--mcp-sampling requires a real provider"));
    }
    if handoff_packet.is_none() && !handoff_state_hash.trim().is_empty() {
        return Err(fail("--handoff-state-hash requires --handoff-packet"));
    }
    if handoff_attach && handoff_packet.is_none() {
        return Err(fail("--handoff-attach requires --handoff-packet"));
    }
    if write_lease_owner.is_some() && write_claim_paths.is_empty() {
        return Err(fail("--write-lease requires --write-claim"));
    }
    if write_journal_rollback && !write_journal {
        return Err(fail("--write-journal-rollback requires --write-journal"));
    }
    let workspace_root = workspace.clone();
    // 路径归一化在拿到 workspace 之后做：`.\src\a.py`、`src//a.py`、workspace 内
    // 绝对路径都折成 `src/a.py`；逃出 workspace 直接拒绝。
    let mut alignment_changed: Vec<String> = alignment_changed
        .iter()
        .map(|raw| normalize_changed(raw, &workspace_root))
        .collect::<Result<Vec<_>, _>>()?;
    alignment_changed.sort();
    alignment_changed.dedup();
    let manifest_path = alignment_manifest
        .clone()
        .unwrap_or_else(|| PathBuf::from(".agent/alignment.json"));
    let mut write_guard = if write_claim_paths.is_empty() {
        None
    } else {
        let claim = WriteClaim::new(&workspace_root, write_claim_paths.clone())
            .map_err(|error| fail(error.to_string()))?;
        let lease = match write_lease_owner.as_deref() {
            Some(owner) => Some(
                OperationLease::acquire_paths(&workspace_root, owner, &write_claim_paths)
                    .map_err(|error| fail(error.to_string()))?,
            ),
            None => None,
        };
        let journal = if write_journal {
            let mut journal =
                MutationJournal::open(&workspace_root).map_err(|error| fail(error.to_string()))?;
            let report = journal.report().map_err(|error| fail(error.to_string()))?;
            if report.has_in_doubt() {
                if write_journal_rollback {
                    let (outcomes, blocked) = rollback_in_doubt(
                        &mut journal,
                        &workspace_root,
                        &report.in_doubt,
                        lease.as_ref(),
                    )?;
                    for outcome in &outcomes {
                        eprintln!(
                            "write journal: rolled back op {} (restored={} removed={} skipped={} failed={})",
                            outcome.op_id,
                            outcome.restored.len(),
                            outcome.removed.len(),
                            outcome.skipped.len(),
                            outcome.failed.len()
                        );
                    }
                    if !blocked.is_empty() {
                        return Err(fail(format!(
                            "write journal: {} operation(s) still protected by a live lease; refusing rollback",
                            blocked.len()
                        )));
                    }
                } else {
                    eprintln!(
                        "write journal: {} operation(s) left in doubt from a previous run",
                        report.in_doubt.len()
                    );
                }
            }
            Some(journal)
        } else {
            None
        };
        Some(WriteGuard {
            claim,
            lease,
            journal,
        })
    };
    // guard 会随工具一起装箱；完成裁决需要同一份范围做校验，因此先留一份克隆。
    let write_claim = write_guard.as_ref().map(|guard| guard.claim.clone());
    let gate_chain_requested = gate_chain
        || handoff_packet.is_some()
        || alignment_manifest.is_some()
        || !alignment_changed.is_empty()
        || alignment_changed_set
        || alignment_no_git_changed
        || gate_chain_report.is_some();
    if gate_chain_requested {
        let delivery = handoff_packet.map(|packet| {
            let packet = if packet.is_absolute() {
                packet
            } else {
                workspace_root.join(packet)
            };
            DeliveryStep {
                packet,
                receiver_state_hash: handoff_state_hash.trim().to_owned(),
                at: 0,
                attach: handoff_attach,
            }
        });
        // 派发前的 changed 是“子集”语义：默认取当前 git 工作区变更，
        // 只检查已给出的变更有没有对齐，不要求声明的 changes 全部兑现。
        let changed = if !alignment_changed.is_empty() {
            Some(alignment_changed.clone())
        } else if alignment_no_git_changed {
            None
        } else {
            // 变更集读不出来（非 UTF-8 路径、git 报错等）时放弃自动取值，而不是
            // 让整条门链失败；原因由 degrade_alignment_changed 打到 stderr。
            degrade_alignment_changed(trit_host::git_read::git_changed(&workspace_root))
        };
        let manifest = manifest_path.clone();
        let report = gate_chain_mod::run(&GateChainOptions {
            root: workspace_root.clone(),
            expected_repo: repo_expected.clone(),
            task_kind: task_kind.clone(),
            delivery,
            alignment: Some(AlignmentStep {
                manifest,
                options: AlignmentOptions {
                    changed: changed.clone(),
                    changed_known: alignment_changed_set && changed.is_some(),
                    strict: true,
                    executed: None,
                },
            }),
        });
        if let Some(path) = gate_chain_report.as_ref() {
            write_report(&workspace_root, path, &report)?;
        }
        if let Some(path) = session.as_deref() {
            append_session_event(
                path,
                trit_host::SessionEvent::GateChain {
                    phase: trit_host::GateChainPhase::Pre,
                    status: report.status.clone(),
                    exit: report.exit,
                    failed_at: report.failed_at.clone(),
                    failures: report.counts.blocked + report.counts.unknown,
                    passed: report.counts.passed,
                    blocked: report.counts.blocked,
                    unknown: report.counts.unknown,
                    skipped: report.counts.skipped,
                    report: gate_chain_report
                        .as_ref()
                        .map(|path| path.display().to_string()),
                },
            )?;
        }
        if report.status != "passed" {
            let failed_at = report
                .failed_at
                .clone()
                .unwrap_or_else(|| "unknown".to_owned());
            let reason = report
                .steps
                .iter()
                .find(|step| Some(step.id.as_str()) == report.failed_at.as_deref())
                .map(|step| step.reason.clone())
                .unwrap_or_default();
            return Err(fail(format!(
                "gate chain rejected at {failed_at}: {reason}"
            )));
        }
    } else if repo_identity || !repo_expected.trim().is_empty() {
        let decision = trit_orch::repo::gate(&workspace_root, &repo_expected, &task_kind);
        if decision.gate != trit_orch::Ternary::True {
            return Err(fail(format!("repo gate rejected: {}", decision.reason)));
        }
    }
    let mut workspace = WorkspaceConfig::new(workspace);
    workspace.allow_write = allow_write;
    workspace.allow_secret_memory = allow_secret_memory;
    workspace.allow_shell = allow_shell;
    workspace.allow_unsandboxed_shell = allow_unsandboxed_shell;
    workspace.sandbox = match sandbox {
        Some(program) if program == Path::new("builtin") => Some(
            SandboxCommand::builtin(&workspace_root).map_err(|error| fail(error.to_string()))?,
        ),
        Some(program) => Some(SandboxCommand {
            program,
            args: sandbox_args,
        }),
        None => None,
    };
    workspace.forbid_hardlinks = !allow_hardlinks;
    workspace.forbid = forbid;
    workspace.forbid_globs = forbid_globs;
    workspace.forbid_tools = forbid_tools;
    workspace.forbid_commands = forbid_commands;
    let session_path = session.clone();
    let cancel = trit_orch::CancelToken::new();
    // Ctrl-C 只做协作式取消；安装失败（例如已安装）不阻止执行。
    let _ = trit_host::cancel_guard::install(cancel.clone());
    let mut config = HeadlessConfig {
        workspace,
        max_steps,
        session,
        context,
        write_guard: None,
        resume,
        cancel: Some(cancel),
        evidence_root: Some(workspace_root.clone()),
    };
    let scripted = match provider.as_str() {
        "scripted" => {
            let script =
                script.ok_or_else(|| fail("--script is required when --provider scripted"))?;
            Some(
                serde_json::from_str::<Vec<Proposal>>(
                    &std::fs::read_to_string(&script).map_err(|error| {
                        fail(format!("read script {}: {error}", script.display()))
                    })?,
                )
                .map_err(|error| fail(format!("parse script: {error}")))?,
            )
        }
        "openai" | "anthropic" | "gemini" | "deepseek" | "dashscope" | "azure" | "bedrock"
        | "aws-bedrock" | "vertex" | "vertex-ai" | "openai-responses" | "responses" => {
            if script.is_some() {
                return Err(fail(format!(
                    "--script is not used with --provider {provider}"
                )));
            }
            None
        }
        "reasonix-wire" => {
            if script.is_some() {
                return Err(fail("--script is not used with --provider reasonix-wire"));
            }
            None
        }
        other => return Err(fail(format!("未知 provider：{other}"))),
    };
    let wire_events = if provider == "reasonix-wire" {
        let path = wire
            .as_ref()
            .ok_or_else(|| fail("--provider reasonix-wire requires --wire <path>"))?;
        Some(load_wire_events(path)?)
    } else {
        if wire.is_some() {
            return Err(fail("--wire requires --provider reasonix-wire"));
        }
        None
    };
    let replay = scripted
        .map(ModelReplay::Scripted)
        .or_else(|| wire_events.map(ModelReplay::Wire));
    let openai_config = if provider == "scripted" || provider == "reasonix-wire" {
        None
    } else {
        Some(OpenAiConfig::from_env_for(protocol)?)
    };
    let sampling_handler: Option<Arc<dyn SamplingHandler>> = if mcp_sampling {
        let config = openai_config
            .as_ref()
            .ok_or_else(|| fail("--mcp-sampling requires a real provider"))?;
        let mut sampling_config = config.clone();
        if sampling_config.max_output_tokens.is_none() {
            sampling_config.max_output_tokens = Some(model_max_output);
        }
        let handler = match mcp_sampling_model.as_ref() {
            Some(model) => OpenAiSamplingHandler::with_model(sampling_config, model.clone()),
            None => OpenAiSamplingHandler::new(sampling_config),
        };
        Some(Arc::new(handler))
    } else {
        None
    };
    let context_agent = match context_catalog.as_ref() {
        Some(path) => {
            let config = openai_config
                .as_ref()
                .ok_or_else(|| fail("--context-catalog requires a real provider"))?;
            let catalog = load_context_catalog(path)?;
            let project = context_project
                .clone()
                .unwrap_or_else(|| workspace_root.display().to_string());
            let session_id = context_session_id.clone().unwrap_or_else(|| {
                session_path
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "cli".into())
            });
            let request = ContextRequest {
                project,
                session: session_id,
                query: turn.objective.clone(),
                selections: Vec::new(),
                budget_tokens: context_budget,
                model: ModelProfile {
                    name: config.model.clone(),
                    provider: config.base_url.clone(),
                    context_window,
                    max_output_tokens: model_max_output,
                    supports_tools: true,
                    supports_context_read: true,
                    supports_reasoning,
                },
                reasoning,
                allow_secret: false,
                autonomy: Default::default(),
                priors: Default::default(),
                calibration: None,
            };
            Some(Arc::new(Mutex::new(AgentContext::assemble(
                request, catalog,
            )?)))
        }
        None => None,
    };
    let loaded_cache_ledger = match cache_ledger_path.as_ref() {
        Some(path) if path.exists() => {
            // 路径来自 CLI，但仍拒绝符号链接/超大文件：前者会读到别处，后者会吃内存。
            if std::fs::symlink_metadata(path)
                .map(|metadata| trit_host::tools::is_reparse_point(&metadata))
                .unwrap_or(false)
            {
                return Err(fail(format!(
                    "cache ledger {} 是符号链接或 junction",
                    path.display()
                )));
            }
            if std::fs::metadata(path).is_ok_and(|metadata| metadata.len() > 16 * 1024 * 1024) {
                return Err(fail(format!(
                    "cache ledger {} is too large",
                    path.display()
                )));
            }
            let text = std::fs::read_to_string(path)
                .map_err(|error| fail(format!("read cache ledger {}: {error}", path.display())))?;
            serde_json::from_str::<CacheLedger>(&text)
                .map_err(|error| fail(format!("parse cache ledger: {error}")))?
        }
        _ => CacheLedger::default(),
    };
    let shared_cache_ledger = Arc::new(Mutex::new(loaded_cache_ledger));
    let cache_options = CacheOptions {
        hit_threshold_bp: cache_hit_threshold,
        low_hit_policy,
        window: CacheWindow {
            max_samples: cache_window_samples,
            max_age_ms: cache_window_ms,
        },
        pressure: CachePressurePolicy {
            dynamic_budget_scale_bp: cache_pressure_scale_bp,
            search_limit_scale_bp: cache_search_scale_bp,
            search_order: cache_search_order,
            task_selection: cache_task_selection,
        },
    };
    let supervisor_session_path = session_path.clone();
    let mut supervisor_runtime = match supervisor_config.as_ref() {
        Some(supervisor_config) => {
            let recovery =
                supervisor_recovery(supervisor_session_path.as_deref(), &shared_cache_ledger)?;
            Some(SupervisorRuntime::start_with_sampling(
                supervisor_config,
                recovery,
                sampling_handler,
            )?)
        }
        None => None,
    };
    let mcp_tool_client = supervisor_runtime
        .as_ref()
        .map(|runtime| Arc::new(runtime.tool_client()))
        .filter(|client| !client.is_empty());
    let mcp_tool_catalog: Option<Arc<dyn ToolCatalog>> = mcp_tool_client
        .as_ref()
        .map(|client| Arc::clone(client) as Arc<dyn ToolCatalog>);
    let (outcome, _cache_ledger) = if resume || checkpoint_dir.is_some() {
        let path = session_path
            .as_ref()
            .ok_or_else(|| fail("--resume requires --session"))?
            .clone();
        let model = build_model(
            replay.clone(),
            openai_config.as_ref(),
            context_agent.as_ref(),
            &shared_cache_ledger,
            &cache_options,
            mcp_tool_catalog.clone(),
            &tool_policy,
        )?;
        let local = LocalTools::new(config.workspace.clone())?;
        let tools: Box<dyn ToolExecutor> = match checkpoint_dir {
            Some(dir) => match checkpoint_backend.as_str() {
                "git" => {
                    let store = GitCheckpointStore::open(dir, &workspace_root)?;
                    let mut tools = GitCheckpointingTools::new(store, local);
                    if let Some(retain) = checkpoint_retain {
                        tools = tools.with_retain(retain);
                    }
                    Box::new(tools)
                }
                _ => {
                    let store = CheckpointStore::open(dir)?;
                    let mut tools = CheckpointingTools::new(store, workspace_root.clone(), local);
                    if let Some(retain) = checkpoint_retain {
                        tools = tools.with_retain(retain);
                    }
                    Box::new(tools)
                }
            },
            None => Box::new(local),
        };
        let tools: Box<dyn ToolExecutor> = match context_agent.as_ref() {
            Some(shared) => Box::new(
                AgentContextTools::new(tools, Arc::clone(shared))
                    .with_max_chars(context_read_max)
                    .with_read_budget(context_read_budget),
            ),
            None => tools,
        };
        let tools: Box<dyn ToolExecutor> = match mcp_tool_client.as_ref() {
            Some(client) => Box::new(
                McpToolExecutor::new(client.clone(), tools).with_write_consent(allow_write),
            ),
            None => tools,
        };
        let tools = tool_policy.apply(wrap_claim(tools, write_guard.take()));
        let mut session = Session::open(model, tools, &path)?
            .with_max_steps(max_steps)
            .with_context(context)
            .with_write_claim(write_claim.clone())
            .with_evidence_root(Some(workspace_root.clone()))
            .with_cache_ledger(Arc::clone(&shared_cache_ledger));
        let outcome = if resume {
            let records = session.log().load()?;
            match trit_host::resume_turn(&records)? {
                Some(resume) if resume.task == turn.task => {
                    session.run_turn_resume(&turn, resume)?
                }
                _ => session.run_turn(&turn)?,
            }
        } else {
            session.run_turn(&turn)?
        };
        let ledger = session.cache_ledger();
        (outcome, Some(ledger))
    } else if let Some(shared) = context_agent.as_ref() {
        let model = build_model(
            replay.clone(),
            openai_config.as_ref(),
            Some(shared),
            &shared_cache_ledger,
            &cache_options,
            mcp_tool_catalog.clone(),
            &tool_policy,
        )?;
        let local = LocalTools::new(config.workspace.clone())?;
        let tools = AgentContextTools::new(local, Arc::clone(shared))
            .with_max_chars(context_read_max)
            .with_read_budget(context_read_budget);
        let tools: Box<dyn ToolExecutor> = match mcp_tool_client.as_ref() {
            Some(client) => Box::new(
                McpToolExecutor::new(client.clone(), tools).with_write_consent(allow_write),
            ),
            None => Box::new(tools),
        };
        let tools = tool_policy.apply(wrap_claim(tools, write_guard.take()));
        if let Some(path) = config.session.as_ref() {
            let mut session = Session::open(model, tools, path)?
                .with_max_steps(max_steps)
                .with_context(context)
                .with_write_claim(write_claim.clone())
                .with_evidence_root(Some(workspace_root.clone()))
                .with_cache_ledger(Arc::clone(&shared_cache_ledger));
            let outcome = session.run_turn(&turn)?;
            let ledger = session.cache_ledger();
            (outcome, Some(ledger))
        } else {
            let mut host = AgentHost::new(model, tools)
                .with_max_steps(max_steps)
                .with_context(context)
                .with_write_claim(write_claim.clone())
                .with_evidence_root(Some(workspace_root.clone()))
                .with_cache_ledger(Arc::clone(&shared_cache_ledger));
            let outcome = host.run_turn(&turn)?;
            let ledger = host.cache_ledger().clone();
            (outcome, Some(ledger))
        }
    } else {
        config.write_guard = write_guard.take();
        let model = build_model(
            replay.clone(),
            openai_config.as_ref(),
            None,
            &shared_cache_ledger,
            &cache_options,
            mcp_tool_catalog.clone(),
            &tool_policy,
        )?;
        if let Some(client) = mcp_tool_client.as_ref() {
            let local = LocalTools::new(config.workspace.clone())?;
            let tools = McpToolExecutor::new(client.clone(), local).with_write_consent(allow_write);
            let tools = tool_policy.apply(wrap_claim(Box::new(tools), config.write_guard.take()));
            if let Some(path) = config.session.as_ref() {
                let mut session = Session::open(model, tools, path)?
                    .with_max_steps(max_steps)
                    .with_context(context)
                    .with_write_claim(write_claim.clone())
                    .with_evidence_root(Some(workspace_root.clone()))
                    .with_cache_ledger(Arc::clone(&shared_cache_ledger));
                let outcome = session.run_turn(&turn)?;
                let ledger = session.cache_ledger();
                (outcome, Some(ledger))
            } else {
                let mut host = AgentHost::new(model, tools)
                    .with_max_steps(max_steps)
                    .with_context(context)
                    .with_write_claim(write_claim.clone())
                    .with_evidence_root(Some(workspace_root.clone()))
                    .with_cache_ledger(Arc::clone(&shared_cache_ledger));
                let outcome = host.run_turn(&turn)?;
                let ledger = host.cache_ledger().clone();
                (outcome, Some(ledger))
            }
        } else {
            (
                trit_host::run_headless_with_policy(turn, model, config, tool_policy)?,
                None,
            )
        }
    };

    if let Some(runtime) = supervisor_runtime.as_ref() {
        let recovery =
            supervisor_recovery(supervisor_session_path.as_deref(), &shared_cache_ledger)?;
        if recovery.gate_chain_blocked() {
            eprintln!(
                "supervisor: latest gate-chain verdict is not passed; \
                 review it before resuming autonomous work"
            );
        }
        runtime.refresh_recovery(recovery)?;
        eprintln!(
            "supervisor: gateways={} mcp={} bridges={}",
            runtime.gateway_count(),
            runtime.mcp_count(),
            runtime.bridge_count()
        );
    }

    if context_agent.is_some() {
        let ledger = shared_cache_ledger
            .lock()
            .map_err(|_| fail("cache ledger is poisoned"))?;
        let text = serde_json::to_string_pretty(&*ledger)
            .map_err(|error| fail(format!("encode cache ledger: {error}")))?;
        if let Some(path) = cache_ledger_path.as_ref() {
            std::fs::write(path, text.as_bytes())
                .map_err(|error| fail(format!("write cache ledger {}: {error}", path.display())))?;
        }
        eprintln!("缓存账本：{text}");
    }
    let mut stdout = std::io::stdout().lock();
    let rendered = if output_format == "json" {
        serde_json::to_string_pretty(&outcome).map_err(|error| fail(error.to_string()))?
    } else {
        outcome.render_markdown()
    };
    writeln!(stdout, "{rendered}")?;
    if gate_chain_post || gate_chain_post_report.is_some() {
        let mut exclude: Vec<&Path> = Vec::new();
        if let Some(path) = gate_chain_report.as_deref() {
            exclude.push(path);
        }
        if let Some(path) = gate_chain_post_report.as_deref() {
            exclude.push(path);
        }
        if let Some(path) = session_path.as_deref() {
            exclude.push(path);
        }
        verify_post_alignment(
            &workspace_root,
            &manifest_path,
            gate_chain_post_report.as_deref(),
            &exclude,
            session_path.as_deref(),
        )?;
    }
    if !outcome.judgment.is_complete() {
        if let Some(runtime) = supervisor_runtime.as_mut() {
            runtime.stop();
        }
        std::process::exit(1);
    }
    Ok(())
}

fn supervisor_recovery(
    session_path: Option<&Path>,
    cache: &Arc<Mutex<CacheLedger>>,
) -> Result<RecoveryContext, Box<dyn Error>> {
    if let Some(path) = session_path {
        return Ok(recovery_context_for_session(path)?);
    }
    let cache = cache
        .lock()
        .map_err(|_| fail("cache ledger is poisoned"))?
        .clone();
    Ok(RecoveryContext {
        cache: Some(cache),
        ..RecoveryContext::default()
    })
}

struct CacheOptions {
    hit_threshold_bp: u32,
    low_hit_policy: LowHitPolicy,
    window: CacheWindow,
    pressure: CachePressurePolicy,
}

/// 校验信号开关：`TRIT_VERIFICATION_SIGNALS=0|false|off|no` 关闭，其余开启。
///
/// 关闭后既不统计校验次数，也不向模型注入重复校验提示。
fn verification_signals_enabled() -> bool {
    match std::env::var("TRIT_VERIFICATION_SIGNALS") {
        Ok(value) => !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        Err(_) => true,
    }
}

#[derive(Clone)]
enum ModelReplay {
    Scripted(Vec<Proposal>),
    Wire(Vec<WireEvent>),
}

fn build_model(
    replay: Option<ModelReplay>,
    config: Option<&OpenAiConfig>,
    context: Option<&Arc<Mutex<AgentContext<InMemoryContext>>>>,
    cache_ledger: &Arc<Mutex<CacheLedger>>,
    cache_options: &CacheOptions,
    tool_catalog: Option<Arc<dyn ToolCatalog>>,
    tool_policy: &trit_host::ToolPolicy,
) -> Result<Box<dyn Model>, Box<dyn Error>> {
    let specs = tool_policy.filter_catalog(default_tools());
    if let Some(replay) = replay {
        return match replay {
            ModelReplay::Scripted(proposals) => Ok(Box::new(ScriptedModel::new(proposals))),
            ModelReplay::Wire(events) => {
                // 回放事件时按同一份工具目录补全 command/paths/content；MCP 动态工具也纳入。
                let mut wire_tools = specs.clone();
                if let Some(catalog) = tool_catalog.as_ref() {
                    wire_tools.extend(catalog.tools());
                }
                Ok(Box::new(ProviderModel::with_tools(
                    ReasonixWireProvider::new(events, wire_tools),
                    specs,
                )))
            }
        };
    }
    let config = config.ok_or_else(|| fail("--provider requires a configured provider"))?;
    let mut model = ProviderModel::with_tools(OpenAiProvider::new(config.clone()), specs)
        .with_verification_signals(verification_signals_enabled());
    if let Some(catalog) = tool_catalog {
        model = model.with_tool_catalog(catalog);
    }
    if let Some(shared) = context {
        model = model.with_context_planner(Box::new(
            AgentContextPlanner::new(Arc::clone(shared))
                .with_cache_ledger(Arc::clone(cache_ledger))
                .with_hit_threshold_bp(cache_options.hit_threshold_bp)
                .with_low_hit_policy(cache_options.low_hit_policy)
                .with_cache_window(cache_options.window)
                .with_cache_pressure_policy(cache_options.pressure),
        ));
    }
    Ok(Box::new(model))
}

fn load_wire_events(path: &Path) -> Result<Vec<WireEvent>, Box<dyn Error>> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| fail(format!("read wire events {}: {error}", path.display())))?;
    parse_wire_events(&text)
        .map_err(|error| fail(format!("parse wire events {}: {error}", path.display())))
}

fn load_context_catalog(path: &Path) -> Result<InMemoryContext, Box<dyn Error>> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| fail(format!("read context catalog {}: {error}", path.display())))?;
    let entries: Vec<ResolvedContext> = serde_json::from_str(&text)
        .map_err(|error| fail(format!("parse context catalog: {error}")))?;
    let mut catalog = InMemoryContext::default();
    for entry in entries {
        catalog.insert(entry.reference, entry.document)?;
    }
    Ok(catalog)
}

fn parse_search_order(value: &str) -> Result<SearchOrder, Box<dyn Error>> {
    match value {
        "keep" => Ok(SearchOrder::Resolver),
        "dynamic-first" => Ok(SearchOrder::PreferDynamic),
        other => Err(fail(format!("bad --cache-search-order: {other}"))),
    }
}

fn parse_task_selection(value: &str) -> Result<SelectionPressure, Box<dyn Error>> {
    match value {
        "normal" => Ok(SelectionPressure::Normal),
        "low-cost" => Ok(SelectionPressure::LowCacheHit),
        other => Err(fail(format!("bad --cache-task-selection: {other}"))),
    }
}

fn parse_low_hit_policy(value: &str) -> Result<LowHitPolicy, Box<dyn Error>> {
    match value {
        "keep" => Ok(LowHitPolicy::Keep),
        "demote" => Ok(LowHitPolicy::DemotePrefix),
        other => Err(fail(format!("--cache-low-hit-policy 取值无效：{other}"))),
    }
}

fn parse_reasoning(value: &str) -> Result<ReasoningEffort, Box<dyn Error>> {
    match value {
        "off" => Ok(ReasoningEffort::Off),
        "low" => Ok(ReasoningEffort::Low),
        "medium" => Ok(ReasoningEffort::Medium),
        "high" => Ok(ReasoningEffort::High),
        other => Err(fail(format!("bad --reasoning: {other}"))),
    }
}

fn next(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, Box<dyn Error>> {
    args.next()
        .ok_or_else(|| fail(format!("{flag} requires a value")))
}

/// 解析 `task-id=value`。任务 id 与值都不允许空；值里可以出现 `=`（模型名通常没有，
/// 但自建网关的别名不排除）。
fn parse_task_model_arg(raw: String, flag: &str) -> Result<(String, String), Box<dyn Error>> {
    let (task, value) = raw
        .split_once('=')
        .ok_or_else(|| fail(format!("{flag} 必须是 <task-id>=<value>")))?;
    let task = task.trim();
    let value = value.trim();
    if task.is_empty() || value.is_empty() {
        return Err(fail(format!("{flag} 必须是 <task-id>=<value>")));
    }
    Ok((task.to_owned(), value.to_owned()))
}

/// hook 包在工具执行器最外层，保证读工具和写工具都受 `pre_tool` 约束。
fn apply_hooks(
    tools: Box<dyn ToolExecutor>,
    hooks: Option<trit_host::HookRegistry>,
) -> Box<dyn ToolExecutor> {
    match hooks {
        Some(registry) => Box::new(trit_host::HookTools::new(tools, registry)),
        None => tools,
    }
}

fn fail(message: impl Into<String>) -> Box<dyn Error> {
    Box::new(std::io::Error::new(ErrorKind::InvalidInput, message.into()))
}

/// 局域网对端链路的命令行入口。
///
/// 密钥、信任库、收件箱默认都在用户目录下，不在 workspace：workspace 可写，
/// 信任根放进去等于没有信任根。
///
/// 用法：
/// ```text
/// trit-host peer identity
/// trit-host peer list
/// trit-host peer approve <指纹>
/// trit-host peer deny <指纹>
/// trit-host peer revoke <指纹>
/// trit-host peer open-switch on|off
/// trit-host peer control-list
/// trit-host peer control-approve <请求号>
/// trit-host peer control-deny <请求号>
/// trit-host peer serve --listen <addr> [--inbox <dir>] [--control-workspace <dir>] [--allow-control]
///                         [--allow-non-loopback]
/// ```
///
/// `--listen` 默认只接受 loopback：非 loopback 会把对端链路暴露到网络上，必须由操作员
/// 显式给 `--allow-non-loopback`。
fn run_peer(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    use trit_host::peer_identity::load_or_create_key;
    use trit_host::peer_link::{self, ControlState, LinkConfig, PeerLinkServer};
    use trit_host::peer_trust::{TrustStore, default_trust_path, ensure_inside_state_dir};

    let Some(sub) = args.next() else {
        return Err(fail(
            "peer 需要子命令：identity | list | approve | deny | revoke | open-switch | control-list | control-approve | control-deny | serve",
        ));
    };

    let mut trust_path = default_trust_path()?;
    let mut inbox: Option<PathBuf> = None;
    let mut control_workspace: Option<PathBuf> = None;
    let mut allow_control = false;
    let mut allow_non_loopback = false;
    let mut listen = "127.0.0.1:9477".to_owned();
    let mut key_path: Option<PathBuf> = None;
    let mut positional: Vec<String> = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--trust" => trust_path = PathBuf::from(next(&mut args, "--trust")?),
            "--inbox" => inbox = Some(PathBuf::from(next(&mut args, "--inbox")?)),
            "--control-workspace" => {
                control_workspace = Some(PathBuf::from(next(&mut args, "--control-workspace")?))
            }
            "--allow-control" => allow_control = true,
            "--allow-non-loopback" => allow_non_loopback = true,
            "--listen" => listen = next(&mut args, "--listen")?,
            "--key" => key_path = Some(PathBuf::from(next(&mut args, "--key")?)),
            other => positional.push(other.to_owned()),
        }
    }

    // 先于任何落盘动作：非 loopback 监听等于把对端链路暴露到网络，必须显式打开。
    if sub == "serve" && !allow_non_loopback {
        use std::net::ToSocketAddrs;
        let addrs: Vec<std::net::SocketAddr> = listen
            .to_socket_addrs()
            .map_err(|error| fail(format!("--listen {listen} 无法解析：{error}")))?
            .collect();
        if addrs.is_empty() {
            return Err(fail(format!("--listen {listen} 没有解析出地址")));
        }
        if addrs.iter().any(|addr| !addr.ip().is_loopback()) {
            return Err(fail(format!(
                "peer serve 默认只监听 loopback；{listen} 会把对端链路暴露到网络，需要时显式给 --allow-non-loopback"
            )));
        }
    }

    let key_path = match key_path {
        Some(path) => path,
        None => trust_path
            .parent()
            .ok_or_else(|| fail("信任库路径没有父目录"))?
            .join("peer-key.pkcs8"),
    };
    let inbox = match inbox {
        Some(path) => path,
        None => trust_path
            .parent()
            .ok_or_else(|| fail("信任库路径没有父目录"))?
            .join("peer-inbox"),
    };
    let control_workspace = match control_workspace {
        Some(path) => path,
        None => trust_path
            .parent()
            .ok_or_else(|| fail("信任库路径没有父目录"))?
            .join("peer-control"),
    };

    // 信任根必须留在用户状态目录里：落进 workspace 等于把信任根交给可写的一方。
    ensure_inside_state_dir(&trust_path, "信任库").map_err(fail)?;
    ensure_inside_state_dir(&key_path, "本机密钥").map_err(fail)?;
    // 对端数据与沙箱工作目录不能落进当前工作区，否则对端能把文件写进仓库。
    ensure_outside_workspace(&inbox, "收件箱")?;
    ensure_outside_workspace(&control_workspace, "操控目录")?;

    match sub.as_str() {
        "identity" => {
            let local = load_or_create_key(&key_path)?;
            let identity = local.identity();
            println!("指纹      {}", identity.fingerprint);
            println!("公钥      {}", identity.public_key);
            println!("本机      {}", identity.facts.summary());
            println!("密钥文件  {}", key_path.display());
            println!("信任库    {}", trust_path.display());
            println!("收件箱    {}", inbox.display());
            println!("操控目录  {}", control_workspace.display());
            Ok(())
        }
        "list" => {
            let store = TrustStore::load(&trust_path)?;
            println!(
                "免同意开关：{}",
                if store.open_switch { "开" } else { "关" }
            );
            let pending = peer_link::load_pending(&trust_path)?;
            if !pending.is_empty() {
                println!("\n待接受（{}）：", pending.len());
                for item in &pending {
                    println!("  {}  {}", item.fingerprint, item.facts.summary());
                }
            }
            let trusted: Vec<_> = store.trusted_peers().collect();
            println!("\n已信任（{}）：", trusted.len());
            for record in trusted {
                println!("  {}  {}", record.fingerprint, record.facts.summary());
            }
            let control = peer_link::load_control_requests(&trust_path)?;
            if !control.is_empty() {
                println!("\n待批准操控（{}）：", control.len());
                for request in &control {
                    println!(
                        "  {}  {}  {} {:?}",
                        request.id, request.hostname, request.program, request.args
                    );
                }
                println!("  批准：trit-host peer control-approve <请求号>");
            }
            Ok(())
        }
        "approve" => {
            let fingerprint = positional
                .first()
                .ok_or_else(|| fail("peer approve 需要指纹"))?;
            let pending = peer_link::load_pending(&trust_path)?;
            let identity = pending
                .iter()
                .find(|item| &item.fingerprint == fingerprint)
                .ok_or_else(|| fail(format!("待接受队列里没有 {fingerprint}")))?;
            peer_link::approve_peer(&trust_path, identity)?;
            peer_link::remove_pending(&trust_path, fingerprint)?;
            println!("已接受 {fingerprint}，后续连接不再需要确认。");
            Ok(())
        }
        "deny" => {
            let fingerprint = positional
                .first()
                .ok_or_else(|| fail("peer deny 需要指纹"))?;
            if peer_link::remove_pending(&trust_path, fingerprint)? {
                println!("已拒绝 {fingerprint}。");
            } else {
                println!("待接受队列里没有 {fingerprint}。");
            }
            Ok(())
        }
        "revoke" => {
            let fingerprint = positional
                .first()
                .ok_or_else(|| fail("peer revoke 需要指纹"))?;
            if peer_link::revoke_peer(&trust_path, fingerprint)? {
                println!("已撤销 {fingerprint}；免同意开关也放不回它。");
            } else {
                println!("没有处于已信任状态的 {fingerprint}。");
            }
            Ok(())
        }
        "open-switch" => {
            let value = positional
                .first()
                .ok_or_else(|| fail("peer open-switch 需要 on 或 off"))?;
            let mut store = TrustStore::load(&trust_path)?;
            store.open_switch = match value.as_str() {
                "on" => true,
                "off" => false,
                other => return Err(fail(format!("open-switch 只接受 on/off，收到 {other}"))),
            };
            store.save(&trust_path)?;
            if store.open_switch {
                println!("免同意开关已开：陌生对端只要发了通知就能连入。");
            } else {
                println!("免同意开关已关：陌生对端必须由本机接受一次。");
            }
            Ok(())
        }
        "control-list" => {
            let queue = peer_link::load_control_requests(&trust_path)?;
            if queue.is_empty() {
                println!("没有待处理的操控请求。");
                return Ok(());
            }
            for request in &queue {
                let state = match request.state {
                    ControlState::Pending => "待批准",
                    ControlState::Approved => "已批准",
                    ControlState::Denied => "已拒绝",
                };
                println!("{}  [{}]  {}", request.id, state, request.hostname);
                println!("  指纹  {}", request.fingerprint);
                println!("  程序  {}", request.program);
                for arg in &request.args {
                    println!("  参数  {arg}");
                }
            }
            Ok(())
        }
        "control-approve" | "control-deny" => {
            let id = positional
                .first()
                .ok_or_else(|| fail(format!("peer {sub} 需要请求号")))?;
            let approve = sub == "control-approve";
            if peer_link::decide_control_request(&trust_path, id, approve)? {
                println!("请求 {id} 已{}。", if approve { "批准" } else { "拒绝" });
            } else {
                println!("没有待批准的请求 {id}。");
            }
            Ok(())
        }
        "serve" => {
            let local = load_or_create_key(&key_path)?;
            std::fs::create_dir_all(&inbox)?;
            let mut config =
                LinkConfig::new(trust_path.clone(), inbox.clone(), control_workspace.clone());
            config.allow_control = allow_control;
            if allow_control {
                std::fs::create_dir_all(&control_workspace)?;
            }
            let server = std::sync::Arc::new(PeerLinkServer::bind(&listen, config, local)?);
            println!(
                "对端链路监听 {}，收件箱 {}",
                server.local_addr()?,
                inbox.display()
            );
            if allow_control {
                println!(
                    "远程操控已开：每条请求都要本机批准，沙箱工作目录 {}",
                    control_workspace.display()
                );
            } else {
                println!("远程操控已关：对端只能传数据，不能执行命令。");
            }
            println!("本机指纹 {}", load_or_create_key(&key_path)?.fingerprint());
            // 并发接受：串行处理时一条停在待批准窗口的连接就能堵死整条监听。
            server.serve_forever()?;
            Ok(())
        }
        other => Err(fail(format!(
            "peer 未知子命令：{other}（identity | list | approve | deny | revoke | open-switch | control-list | control-approve | control-deny | serve）"
        ))),
    }
}

/// 对端落盘目录不得落在当前工作区之内。
///
/// 收件箱与沙箱工作目录装的是**对端可控**的数据；落进 workspace 之后，
/// 对端只要推一个文件就能改仓库内容，还能借 git 把改动带走。
fn ensure_outside_workspace(path: &Path, what: &str) -> Result<(), Box<dyn Error>> {
    let cwd = std::env::current_dir()?;
    let cwd_real = std::fs::canonicalize(&cwd)
        .map_err(|error| fail(format!("当前工作区 {} 不可解析：{error}", cwd.display())))?;
    let real = trit_host::peer_trust::resolve_lexically(path).map_err(fail)?;
    if real.starts_with(&cwd_real) {
        return Err(fail(format!(
            "{what}不能落在当前工作区 {} 之内：{}",
            cwd_real.display(),
            path.display()
        )));
    }
    Ok(())
}

/// 自动 changed 取值读不出来时降级为 `None`，并保留一行原因提示。
///
/// 派发前的 changed 是“子集”语义：门链只检查已给出的变更有没有对齐，不要求
/// 声明的 changes 全部兑现。`git_changed` 返回 `Err` 只说明变更集不可读
/// （非 UTF-8 路径、git 报错），不代表变更未对齐，因此这里放弃自动取值，而不是
/// 让整条门链失败。需要显式控制时用 `--alignment-no-git-changed` 或
/// `--alignment-changed`。
///
/// 注意：这只用于派发前的自动取值。`verify_post_alignment` 的那次调用保持
/// fail-closed，不经过本函数。
fn degrade_alignment_changed(changed: Result<Option<Vec<String>>, String>) -> Option<Vec<String>> {
    match changed {
        Ok(paths) => paths,
        Err(reason) => {
            eprintln!(
                "trit-host: 放弃自动 changed 取值（{reason}）；\
                 如需显式控制请加 --alignment-no-git-changed"
            );
            None
        }
    }
}

/// 把 `--alignment-changed` 的输入折成 workspace 相对的 `/` 路径。
fn normalize_changed(raw: &str, root: &Path) -> Result<String, Box<dyn Error>> {
    let text = raw.trim().replace('\\', "/");
    if text.is_empty() {
        return Err(fail("--alignment-changed must not be empty"));
    }
    let mut path = PathBuf::from(&text);
    if path.is_absolute() {
        let root_abs = std::path::absolute(root)
            .map_err(|error| fail(format!("resolve workspace {}: {error}", root.display())))?;
        let path_abs = std::path::absolute(&path)
            .map_err(|error| fail(format!("resolve --alignment-changed {raw}: {error}")))?;
        let Ok(stripped) = path_abs.strip_prefix(&root_abs) else {
            return Err(fail(format!(
                "--alignment-changed is outside the workspace: {raw}"
            )));
        };
        path = stripped.to_path_buf();
    }
    let mut parts: Vec<String> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if parts.pop().is_none() {
                    return Err(fail(format!(
                        "--alignment-changed escapes the workspace: {raw}"
                    )));
                }
            }
            Component::Normal(part) => parts.push(part.to_string_lossy().to_string()),
            _ => {
                return Err(fail(format!(
                    "--alignment-changed is not a workspace relative path: {raw}"
                )));
            }
        }
    }
    if parts.is_empty() {
        return Err(fail("--alignment-changed must name a file"));
    }
    Ok(parts.join("/"))
}

/// run 结束后用实际落盘变更复核对齐：`changed_known=true`，不再接受子集语义。
///
/// `report_path` 为 `None` 时不落盘；`exclude` 是 pre 报告路径，报告文件本身
/// 不应被当成“未对齐变更”。
fn verify_post_alignment(
    root: &Path,
    manifest: &Path,
    report_path: Option<&Path>,
    exclude: &[&Path],
    session: Option<&Path>,
) -> Result<(), Box<dyn Error>> {
    let mut changed = match trit_host::git_read::git_changed(root) {
        Ok(Some(paths)) => paths,
        Ok(None) => {
            return Err(fail(
                "gate chain post：workspace 不是 git 仓，读不到实际落盘变更",
            ));
        }
        Err(reason) => {
            return Err(fail(format!(
                "gate chain post：读取实际 git 变更失败：{reason}"
            )));
        }
    };
    for path in exclude {
        if let Some(relative) = relative_to_root(root, path) {
            changed.retain(|item| item != &relative);
        }
    }
    let report = trit_orch::alignment::check(
        root,
        manifest,
        &AlignmentOptions {
            changed: Some(changed),
            changed_known: true,
            strict: true,
            executed: None,
        },
    );
    if let Some(path) = report_path {
        write_report(root, path, &report)?;
    }
    if let Some(path) = session {
        append_session_event(
            path,
            trit_host::SessionEvent::GateChain {
                phase: trit_host::GateChainPhase::Post,
                status: report.status.clone(),
                exit: report.exit,
                failed_at: report.failures.first().map(|failure| failure.code.clone()),
                failures: report.failures.len(),
                passed: 0,
                blocked: 0,
                unknown: 0,
                skipped: 0,
                report: report_path.map(|path| path.display().to_string()),
            },
        )?;
    }
    eprintln!(
        "gate chain post: {} (must score {:.2}, {} failure(s))",
        report.status,
        report.must_score,
        report.failures.len()
    );
    if report.status != "aligned" {
        let reason = report
            .failures
            .first()
            .map(|failure| format!("{}: {}", failure.code, failure.message))
            .unwrap_or_else(|| format!("alignment {}", report.status));
        return Err(fail(format!("gate chain post rejected: {reason}")));
    }
    Ok(())
}

/// 把报告写到 `root` 相对（或绝对）路径；父目录不存在时创建。
fn write_report(
    root: &Path,
    path: &Path,
    value: &impl serde::Serialize,
) -> Result<(), Box<dyn Error>> {
    let path =
        gate_chain_mod::resolve_report_path(root, path).map_err(|error| fail(error.to_string()))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| fail(format!("create {}: {error}", parent.display())))?;
    }
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|error| fail(format!("serialize report: {error}")))?;
    gate_chain_mod::write_report_file(&path, &bytes).map_err(|error| fail(error.to_string()))?;
    Ok(())
}

/// 追加一条审计事件到 session JSONL；`--session` 未给时调用方不调用。
fn append_session_event(path: &Path, event: trit_host::SessionEvent) -> Result<(), Box<dyn Error>> {
    let mut log = trit_host::SessionLog::open_for_append(path)
        .map_err(|error| fail(format!("open session {}: {error}", path.display())))?;
    log.append(event)
        .map_err(|error| fail(format!("append session {}: {error}", path.display())))?;
    Ok(())
}

/// `path` 相对 `root` 的 `/` 路径；不在 root 下或无法解析时返回 `None`。
fn relative_to_root(root: &Path, path: &Path) -> Option<String> {
    let root_abs = std::path::absolute(root).ok()?;
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    let path_abs = std::path::absolute(&candidate).ok()?;
    let stripped = path_abs.strip_prefix(&root_abs).ok()?;
    let text = stripped.to_string_lossy();
    (!text.is_empty()).then(|| text.replace('\\', "/"))
}

/// `agent-eval`：agent 任务 × sandbox × 终态断言 的重复跑批评测。
///
/// 每次尝试起一个独立的 `trit-host run` 子进程，终态只看落盘结果；报告里带
/// pass@k、Wilson 置信区间与首错步归因。有基线时按区间是否分离判回归。
fn run_agent_eval(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    use trit_host::agent_eval::{
        Report, Runner, TaskSetFile, aggregate, baseline_pass_rate, load_report, summarize,
    };

    let mut tasks_path: Option<PathBuf> = None;
    let mut selected: Vec<String> = Vec::new();
    let mut repeat = 3usize;
    let mut pass_at = 1usize;
    let mut min_pass_at_bp = 10_000u32;
    let mut provider = "scripted".to_owned();
    let mut protocol: Option<String> = None;
    let mut work_root: Option<PathBuf> = None;
    let mut keep = false;
    let mut out: Option<PathBuf> = None;
    let mut baseline: Option<PathBuf> = None;
    let mut allow_assert_exec = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--tasks" => tasks_path = Some(PathBuf::from(next(&mut args, "--tasks")?)),
            "--task" => selected.push(next(&mut args, "--task")?),
            "--allow-assert-exec" => allow_assert_exec = true,
            "--repeat" => {
                repeat = next(&mut args, "--repeat")?
                    .parse()
                    .map_err(|error| fail(format!("--repeat 取值无效：{error}")))?
            }
            "--pass-at" => {
                pass_at = next(&mut args, "--pass-at")?
                    .parse()
                    .map_err(|error| fail(format!("--pass-at 取值无效：{error}")))?
            }
            "--min-pass-at" => {
                min_pass_at_bp = next(&mut args, "--min-pass-at")?
                    .parse()
                    .map_err(|error| fail(format!("--min-pass-at 取值无效：{error}")))?
            }
            "--provider" => provider = next(&mut args, "--provider")?,
            "--protocol" => protocol = Some(next(&mut args, "--protocol")?),
            "--work-root" => work_root = Some(PathBuf::from(next(&mut args, "--work-root")?)),
            "--keep" => keep = true,
            "--out" => out = Some(PathBuf::from(next(&mut args, "--out")?)),
            "--baseline" => baseline = Some(PathBuf::from(next(&mut args, "--baseline")?)),
            other => return Err(fail(format!("agent-eval 未知参数：{other}"))),
        }
    }
    let tasks_path = tasks_path.ok_or_else(|| fail("agent-eval 需要 --tasks <任务集 json>"))?;
    if repeat == 0 || repeat > 100 {
        return Err(fail("--repeat 必须在 1..=100"));
    }
    if pass_at == 0 {
        return Err(fail("--pass-at 必须大于 0"));
    }
    if min_pass_at_bp > 10_000 {
        return Err(fail("--min-pass-at 必须在 0..=10000（万分比）"));
    }

    let file = TaskSetFile::load(&tasks_path).map_err(|error| fail(error.to_string()))?;
    for task in &file.set.tasks {
        trit_host::agent_eval::check_exec_policy(
            &task.expect,
            trit_host::agent_eval::ExecPolicy {
                allow: allow_assert_exec,
                sandbox: task.sandbox,
            },
        )
        .map_err(|error| fail(error.to_string()))?;
    }
    let baseline_report = match baseline.as_deref() {
        Some(path) => Some(load_report(path).map_err(|error| fail(error.to_string()))?),
        None => None,
    };
    let tasks: Vec<&trit_host::agent_eval::Task> = if selected.is_empty() {
        file.set.tasks.iter().collect()
    } else {
        for id in &selected {
            if !file.set.tasks.iter().any(|task| &task.id == id) {
                return Err(fail(format!("任务集里没有任务 {id}")));
            }
        }
        file.set
            .tasks
            .iter()
            .filter(|task| selected.contains(&task.id))
            .collect()
    };
    if provider == "scripted" {
        for task in &tasks {
            let script = file.script_path(task).ok_or_else(|| {
                fail(format!(
                    "--provider scripted 需要任务 {} 声明 script",
                    task.id
                ))
            })?;
            if !script.is_file() {
                return Err(fail(format!(
                    "任务 {} 的脚本不存在：{}",
                    task.id,
                    script.display()
                )));
            }
        }
    }

    let program =
        std::env::current_exe().map_err(|error| fail(format!("定位自身可执行文件：{error}")))?;
    let (work_root, created) = match work_root {
        Some(root) => {
            std::fs::create_dir_all(&root)
                .map_err(|error| fail(format!("创建 --work-root {}：{error}", root.display())))?;
            (root, false)
        }
        None => {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|error| fail(format!("系统时钟早于纪元：{error}")))?
                .as_nanos();
            let root = std::env::temp_dir()
                .join(format!("trit-agent-eval-{}-{nanos}", std::process::id()));
            // 必须是「我刚建的」：目录已存在就说明别人（可能是上一次被中断的评测，
            // 也可能是别的进程）占了这个名字，复用它等于把别人的内容当成本次基线。
            std::fs::create_dir(&root)
                .map_err(|error| fail(format!("创建工作目录 {}：{error}", root.display())))?;
            (root, true)
        }
    };

    let runner = Runner {
        program: &program,
        provider: &provider,
        protocol: protocol.as_deref(),
        work_root: &work_root,
        allow_assert_exec,
    };
    let mut reports = Vec::new();
    for task in &tasks {
        let mut runs = Vec::new();
        for index in 1..=repeat {
            eprintln!("agent-eval：{} 第 {index}/{repeat} 次", task.id);
            // 宿主报错不能让整批中止：中止会丢掉其余任务的结果，报告也写不出来。
            let attempt = match runner.attempt(&file, task, index) {
                Ok(attempt) => attempt,
                Err(error) => {
                    eprintln!("  host_error：{error}");
                    trit_host::agent_eval::failed_attempt(
                        task,
                        index,
                        &work_root,
                        error.to_string(),
                    )
                }
            };
            eprintln!(
                concat!(
                    "  passed={} ",
                    "score_bp={} ",
                    "host_exit={:?} ",
                    "timed_out={}"
                ),
                attempt.passed, attempt.score_bp, attempt.host_exit, attempt.timed_out
            );
            runs.push(attempt);
        }
        let baseline_rate = baseline_report
            .as_ref()
            .and_then(|report| baseline_pass_rate(report, &task.id));
        reports.push(summarize(
            task,
            runs,
            pass_at,
            min_pass_at_bp,
            baseline_rate,
        ));
    }

    let report = Report {
        schema: trit_host::agent_eval::AGENT_EVAL_REPORT_SCHEMA.to_owned(),
        generated_at_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_millis() as u64)
            .unwrap_or_default(),
        provider,
        protocol,
        repeat,
        pass_at,
        min_pass_at_bp,
        aggregate: aggregate(&reports, min_pass_at_bp),
        tasks: reports,
    };
    let text = serde_json::to_string_pretty(&report)
        .map_err(|error| fail(format!("编码评测报告：{error}")))?;
    if let Some(path) = out.as_deref() {
        // 报告路径不跟着符号链接/junction 走：写穿出去等于把评测结果写到别处。
        if let Ok(metadata) = std::fs::symlink_metadata(path)
            && trit_host::tools::is_reparse_point(&metadata)
        {
            return Err(fail(format!(
                "--out {} 是符号链接或 junction，拒绝写入",
                path.display()
            )));
        }
        std::fs::write(path, text.as_bytes())
            .map_err(|error| fail(format!("写报告 {}：{error}", path.display())))?;
    }
    println!("{text}");
    // 只清理自己建的临时目录；用户显式给的 --work-root 一律保留。
    if created && !keep {
        let _ = std::fs::remove_dir_all(&work_root);
    }
    if !report.aggregate.gate_failures.is_empty() {
        for failure in &report.aggregate.gate_failures {
            eprintln!("agent-eval 未达标：{failure}");
        }
        std::process::exit(1);
    }
    Ok(())
}

fn usage() {
    eprintln!(
        "trit-host - headless Rust agent host\n\n\
         usage:\n  \
         trit-host run --task <text> --workspace <dir> \\\n    \
         [--repo-identity [--repo-expected <owner/repo>] [--task-kind agent|ternary|...]] \\\n    \
         [--gate-chain [--handoff-packet <path>] [--handoff-state-hash <hash>] \\\n    \
         [--handoff-attach] [--alignment-manifest <path>] \\\n    \
         [--alignment-changed <path>] [--alignment-changed-set] \\\n    \
         [--alignment-no-git-changed] [--gate-chain-post] \\\n    \
         [--gate-chain-report <path>] [--gate-chain-post-report <path>]] \\\n    \
         [--provider scripted|openai|openai-responses|anthropic|gemini|deepseek|dashscope|azure|bedrock|vertex|reasonix-wire] [--protocol <name>] [--script <proposals.json>] [--wire <events.json|jsonl>] \\\n    \
         [--max-steps N] [--allow-write] [--session <jsonl>] [--resume] \\\n    \
         [--checkpoint-dir <dir> [--checkpoint-backend files|git] [--checkpoint-retain N]] \\\n    \
         [--allow-shell (--sandbox <program> [--sandbox-arg <arg>...] | --allow-unsandboxed-shell)] \\\n    \
         [--allow-hardlinks] [--forbid <path>]... [--forbid-glob <glob>]... [--forbid-tool <name>]... [--forbid-command <text>]... [--write-claim <path>]... [--write-lease <owner>] \\\n    \
         [--output-format md|json] \\\n    \
         [--write-journal [--write-journal-rollback]] \\\n    \
         [--context-receipts N] [--context-chars N] [--context-output N] \\\n    \
         [--context-catalog <json> [--context-project <id>] [--context-session-id <id>] \\\n    \
         [--context-budget N] [--context-window N] [--model-max-output N] \\\n    \
         [--supports-reasoning] [--reasoning off|low|medium|high] \\\n    \
         [--context-read-budget N] [--context-read-max N] \\\n    \
         [--cache-hit-threshold BP] [--cache-low-hit-policy keep|demote] \\\n    \
         [--cache-window-samples N] [--cache-window-ms N] \\\n    \
         [--cache-pressure-scale-bp N] [--cache-search-scale-bp N] \\\n    \
         [--cache-search-order keep|dynamic-first] \\\n    \
         [--cache-task-selection normal|low-cost] [--cache-ledger <json>] \\\n    \
         [--supervisor-config <json>] [--mcp-sampling [--mcp-sampling-model <name>]]] \\\n    \
         [--hooks <json> [--allow-hook-commands]] [--commands <json> | --commands-dir <dir>] [--policy <json>] [--skill <name> [--skill <name> ...]] [--skills-dir <dir>]\n\
         [--approval auto|ask|yolo|deny] [--permission-policy <json>]\n\n\
         trit-host plan-exec --task <text> --workspace <dir> \\\n    \
         --planner-script <proposals.json> --script <proposals.json> \\\n    \
         [--allow-write [--write-journal]] [--forbid <path>]... [--forbid-glob <glob>]... [--forbid-tool <name>]... [--forbid-command <text>]... [--hooks <json> [--allow-hook-commands]] [--commands <json> | --commands-dir <dir>] \\\n    \
         [--skill <name> [--skill <name> ...]] [--skills-dir <dir>] \\\n    \
         [--max-plan-steps N] [--max-exec-steps N] [--capsule-budget N] \\\n    \
         [--protocol <name>] [--output-format md|json]\n\n\
         trit-host agent-eval --tasks <tasks.json> [--task <id>]... \\\n    \
         [--repeat N] [--pass-at K] [--min-pass-at BP] \\\n    \
         [--provider scripted|<real provider>] [--protocol <name>] \\\n    \
         [--work-root <dir>] [--keep] [--out <report.json>] [--baseline <report.json>] \\\n    \
         [--allow-assert-exec]\n\n\
         agent-eval: 每次尝试起一个独立的 `run` 子进程（新建 workspace / session / 写账本），\n\
         终态只按落盘结果断言（文件、git diff、命令退出码），不采信模型声明的完成。\n\
         报告给 pass@k、Wilson 95% 区间与首错步归因；给了 --baseline 时，新区间上界仍低于\n\
         基线成功率才判 regressed。任一任务未达 --min-pass-at 或判 regressed 时退出码 1。\n\
         --allow-assert-exec: 允许执行任务声明的 expect.command；它跑的是模型改过的代码，\n\
         默认拒绝，任务声明 builtin 沙箱时断言命令套同一层沙箱。\n\
         单次尝试的宿主报错只让该次失败（记 host_error），不中止整批。\n\
         任务集 schema 见 docs/EVAL-AGENT-TASKS.md。\n\n\
         scripted: deterministic replay from a JSON array of Proposal objects.\n\
         openai:   OpenAI-compatible /chat/completions; set OPENAI_API_KEY,\n\
         OPENAI_MODEL and optionally OPENAI_BASE_URL.\n\
         anthropic: Anthropic Messages API; set ANTHROPIC_API_KEY / ANTHROPIC_MODEL\n\
         (optionally ANTHROPIC_BASE_URL).\n\
         gemini:   Gemini generateContent; set GEMINI_API_KEY / GEMINI_MODEL\n\
         (optionally GEMINI_BASE_URL).\n\
         deepseek: DeepSeek OpenAI-compatible API; set DEEPSEEK_API_KEY / DEEPSEEK_MODEL\n\
         (optionally DEEPSEEK_BASE_URL).\n\
         dashscope: Alibaba Bailian (DashScope) OpenAI-compatible API; set\n\
         DASHSCOPE_API_KEY / DASHSCOPE_MODEL (optionally DASHSCOPE_BASE_URL).\n\
         azure:    Azure OpenAI deployments; AZURE_OPENAI_BASE_URL is required\n\
         (https://<resource>.openai.azure.com); set AZURE_OPENAI_API_KEY /\n\
         AZURE_OPENAI_MODEL (deployment name), optionally AZURE_OPENAI_API_VERSION.\n\
         bedrock: AWS Bedrock Converse; set BEDROCK_REGION and either\n\
         AWS_BEARER_TOKEN_BEDROCK or AWS_ACCESS_KEY_ID / AWS_SECRET_ACCESS_KEY\n\
         (optionally AWS_SESSION_TOKEN), plus BEDROCK_MODEL.\n\
         vertex:  Google Vertex AI generateContent; VERTEX_PROJECT is required;\n\
         set VERTEX_ACCESS_TOKEN / GOOGLE_ACCESS_TOKEN, VERTEX_LOCATION and VERTEX_MODEL.\n\
         openai-responses: OpenAI /v1/responses; set OPENAI_API_KEY / OPENAI_MODEL\n\
         (optionally OPENAI_BASE_URL); it is not inferred from the host, so select it explicitly.\n\
         reasonix-wire: replay a recorded Reasonix event stream as model proposals;\n\
         requires --wire <json|jsonl>. Recorded tool_result frames only bound steps;\n\
         the host re-executes tool_dispatch frames (writes still need --allow-write).\n\
         --protocol also accepts openai-responses (OpenAI /v1/responses API)\n\
         and azure-openai; for Responses use --provider openai --protocol\n\
         openai-responses, since api.openai.com cannot be inferred.\n\
         --protocol overrides the protocol otherwise inferred from --provider;\n\
         TRIT_PROTOCOL / TRIT_API_KEY / TRIT_MODEL / TRIT_BASE_URL work for any protocol.\n\
         Writes are disabled unless --allow-write; links are rejected unless --allow-hardlinks.\n\
         --forbid: workspace-relative path (or absolute path) that tools must reject; repeatable.\n\
         --output-format: md (default) renders a Markdown turn report; json keeps TurnOutcome.\n\
         --repo-identity: fail closed unless .agent/repo.json is valid; --repo-expected\n\
         additionally pins owner/repo, and agent tasks require owns_agent_runtime=true.\n\
         If the workspace already contains .agent/repo.json, the gate runs automatically.\n\
         --gate-chain: run the read-only repo -> delivery -> alignment chain before the run.\n\
         It needs a handoff packet and an alignment manifest (default .agent/alignment.json);\n\
         Unknown or False stops the chain and the run does not start.\n\
         --handoff-attach: also write sent + delivered when the delivery gate passes.\n\
         --alignment-changed: repeatable changed-path override (normalized to workspace\n\
         relative / paths); otherwise workspace git status is used as a subset.\n\
         --alignment-no-git-changed disables that lookup; --alignment-changed-set marks\n\
         the set complete and enforces declared changes.\n\
         --gate-chain-post: after the run, re-check alignment against actual git changes\n\
         (complete set); a failure exits 2 and does not roll back the run.\n\
         --gate-chain-report / --gate-chain-post-report: write the pre/post report JSON\n\
         to the given path (workspace relative); report files are excluded from post checks.\n\
         Shell needs an OS sandbox; --allow-unsandboxed-shell is an explicit downgrade.\n\
         --sandbox builtin: Linux bwrap / macOS sandbox-exec / Windows AppContainer.\n\
         --write-claim: restrict write_file to declared paths (globs allowed; quote in shell).\n\
         --write-lease: acquire <workspace>/.agent/write-lease before running\n\
         (requires --write-claim; exits 2 when another owner holds it).\n\
         --write-journal: append begin/finish records to\n\
         <workspace>/.agent/write-journal.jsonl and warn about in-doubt writes.\n\
         --write-journal-rollback: roll back in-doubt writes at startup\n\
         (requires --write-journal).\n\
         --hooks: JSON array of hook specs; pre_tool deny fails the tool call, other\n\
         events only emit warnings (see docs/EXTENSIONS.md).\n\
         --allow-hook-commands: also accept `run: <program> [args...]` hook actions; they\n\
         spawn processes with a sanitized environment, and any failure on pre_tool denies.\n\
         --commands: JSON array of slash-command specs; a task starting with `/` is\n\
         expanded through the prompt template (unknown commands fail closed).\n\
         --commands-dir: directory of slash-command specs, one `*.json` per command whose\n\
         file stem must equal the command name; subdirectories and dot-entries are skipped,\n\
         while any other regular file, an empty directory, a name mismatch and unreadable or\n\
         invalid JSON all fail closed. Never discovered implicitly; exclusive with --commands.\n\
         --allow-secret-memory: let the model read memory entries with sensitivity=secret.\n\
         Without it those entries are never returned, and a model-supplied allow_secret\n\
         argument only leaves a denial receipt.\n\
         --policy: trit.policy/1 JSON; pre_tool decisions are logged as policy_decided\n\
         certificates. deny/defer block the call (defer also reports pending obligations),\n\
         ask reuses the existing approver, and evaluation errors fail closed.\n\
         --approval: auto (default) allows host read-only tools and ordinary writes;\n\
         ask prompts on stdin/stderr for every non-host-read-only call; yolo skips\n\
         ordinary approval; deny rejects every non-host-read-only call. Explicit\n\
         allow/ask/deny rules always win. --permission-policy loads a JSON\n\
         PermissionPolicy; rule tool names accept `*` and `prefix*` (for MCP use\n\
         `mcp__<server>__*` to map a server to allow/ask/deny).\n\
         --skill: repeatable; load SKILL.md under --skills-dir (default .) by name and\n\
         append its prompt to the objective. Multiple skills are loaded in dependency\n\
         (`depends: [name]`) order; tool allowlists are unioned and the result is\n\
         read-only only when every selected skill is read-only. Without --skill but with\n\
         --skills-dir, all skills whose trigger matches the task are selected; no match\n\
         fails closed. tools/read_only are enforced by ToolPolicy.\n\
         --resume reloads prior turns from --session and appends one new turn.\n\
         checkpoint: files (per-file snapshots) or git (shadow bare repo of the workspace).\n\
         context-catalog: JSON array of {{reference, document}} entries; enables agent-driven\n\
         context_search / context_add / context_read with dynamic-tail-only additions.\n\
         cache-hit-threshold: basis points (default 5000); low-hit-policy keep|demote (default keep).\n\
         cache-ledger: optional JSON file loaded before the run and rewritten after it.\n\
         cache-search-scale-bp: scales context_search candidates on low cache hit.\n\
         supervisor-config: JSON {{gateway:[ProcessSpec], mcp:[ProcessSpec],\n\
         bridges:[PortBridgeSpec], roots:[McpRoot], roots_watch:[path],\n\
         roots_watch_debounce_ms, log_level:debug|info|warning|error, restart:{{...}},\n\
         interval_ms, mcp_timeout_ms}}; starts supervised sidecars and\n\
         keep-alive port bridges, restarts them after exit, discovers MCP tools/resources/\n\
         prompts, auto-refreshes list_changed, and reconnects MCP with session state/cache\n\
         recovery. --mcp-sampling serves sampling/createMessage with the OpenAI-compatible\n\
         provider (optionally --mcp-sampling-model); roots_watch directories contribute\n\
         roots automatically and changes emit roots/list_changed.\n\n\
         session commands accept repeated --root <dir>; multiple roots merge into one\n\
         report (root = first, roots[] = all).\n\n\
         session-status: trit-host session-status --session <jsonl> [--db <index.db>]\n\
         prints turn count and the latest gate-chain verdict from a SQLite projection;\n\
         creates <session>.index.db on first use, then consumes only appended JSONL;\n\
         exits 1 when the latest gate chain is blocked.\n\
         session-archive: trit-host session-archive --root <dir> [--root ...]\n\
         [--archive <dir>] [--keep-days N] [--cache <path>] [--apply] [--compact]\n\
         summarizes sessions (counts, bytes, tasks, open turns, in-doubt, corrupt lines)\n\
         and, with --apply, moves sessions older than --keep-days into --archive while\n\
         preserving relative paths; refuses to overwrite existing targets or follow\n\
         symlinks and exits 2 on partial failures.\n\
         session-index: trit-host session-index --session <jsonl> --db <path>\n\
         [--rebuild|--verify]\n\
         maintains the SQLite projection of a session log; --rebuild deletes the old\n\
         projection and rebuilds it from JSONL, --verify rebuilds into a scratch db and\n\
         compares rows (exits 1 when the projection is missing or differs).\n\
         session-scan: trit-host session-scan --root <dir> [--cache <path>] [--compact]\n\
         scans session JSONL files under a directory and prints tasks, links and\n\
         per-session health (open turns, corrupt lines, in-doubt tools, last gate).\n\
         session-plan: trit-host session-plan --root <dir> [--cache <path>] [--compact]\n\
         scans sessions and prints a deterministic resume/inspect/idle plan with\n\
         links and unassigned parent ids.\n\
         session-dispatch: trit-host session-dispatch --root <dir> [--apply] [--compact]\n\
         dispatches resume items into new trit session files; dry-run by default,\n\
         --apply writes one TurnStarted per item and never overwrites targets.\n\
         session-auto: trit-host session-auto --root <dir> [--max-items N] [--cache <path>]\n\
         [--apply] [--compact]\n\
         scans, plans and dispatches only Resume items (default 4, 0 = unlimited);\n\
         dry-run by default; in_doubt/gate-blocked/Reasonix items are never auto-dispatched.\n\
         session-advance: trit-host session-advance --root <dir> [--workspace <dir>]\n\
         [--cache <path>] [--nodes <node-table.json>] [--scope S] [--max-items N]\n\
         [--workers N] [--max-concurrency N] [--max-steps N] [--retry N] [--budget-tokens N] [--budget-cny F]\n\
         [--write-journal-rollback] [--resume] [--apply] [--compact] [--settings <json>]\n\
         one-shot scan → plan → auto dispatch → fleet run → callback → verify; dry-run\n\
         by default; --apply uses the OpenAI-compatible provider from the environment.\n\
         With --nodes, the fleet phase dispatches through the remote node table instead.\n\
         --settings <json>: explicit settings file; without it the workspace\n\
         .agent/settings.json is never read (workspace content is untrusted).\n\
         session-callback: trit-host session-callback --root <dir> [--cache <path>]\n\
         [--apply] [--compact]\n\
         writes parent/child results into delegations.jsonl; dry-run by default,\n\
         idempotent on child records+modified time, and never edits session logs.\n\
         session-run: trit-host session-run --session <resume.jsonl> [--workspace <dir>]\n\
         [--apply] [-- <run args>...]\n\
         reads the dispatch ticket and prints the run command; --apply starts it and\n\
         writes a new <resume>.run.jsonl instead of appending to the ticket.\n\
         session-callback-verify: trit-host session-callback-verify --root <dir>\n\
         [--cache <path>] [--compact]\n\
         re-scans children and compares them with delegations.jsonl; reports ok, stale,\n\
         mismatch, missing child or missing delegation without writing anything.\n\
         session-fleet: trit-host session-fleet --root <dir> [--workers N] [--budget-tokens N]\n\
         [--cache <path>] [--compact]\n\
         turns resume items into a dependency-ordered task graph; prints workers and\n\
         topological layers (cycles are reported separately, never scheduled).\n\
         session-fleet-run: trit-host session-fleet-run --root <dir> [--workers N]\n\
         [--max-concurrency N] [--workspace <dir>] [--allow-workspace <dir>]...\n\
         [--max-steps N] [--retry N] [--budget-tokens N] [--budget-cny F]\n\
         [--cache <path>] [--skill <name>]... [--skills-dir <dir>]\n\
         [--provider <id|protocol|provider>] [--protocol <name>] [--model <name>]\n\
         [--task-model <task-id=model>]... [--task-provider <task-id=provider>]...\n\
         [--model-routes <json>] [--apply] [--compact] [--settings <json>]\n\
         dry-run prints the plan; --apply runs tasks through trit-orch fleet with the\n\
         OpenAI-compatible provider from the environment and stops starting after a failure.\n\
         Skills are planned per task from its objective; explicit --skill names win and\n\
         a missing/cyclic dependency fails the task as a policy error.\n\
         Task workspaces from session metadata must stay under --workspace or an explicit\n\
         --allow-workspace root.\n\
         session-fleet-remote: trit-host session-fleet-remote --root <dir> --nodes <node-table.json>\n\
         [--workers N] [--max-concurrency N] [--retry N] [--budget-tokens N] [--scope S] [--health-probe]\n\
         [--cache <path>] [--apply] [--compact] [--settings <json>]\n\
         dispatches session fleet tasks to remote nodes through NodeTable; dry-run by default.\n\
         agent-plan: trit-host agent-plan --machines <machines.json> --count N\n\
         reads [{{\"machine_id\":1,\"kernel_epoch\":0,\"endpoint\":{{\"url\":\"https://...\"}},\"max_agents\":512}}]\n\
         and prints how many agents go to each remote machine; bearer tokens are never printed.\n\
         agent-run: trit-host agent-run --machines <machines.json> --count N [--task <id>] [--epoch N]\n\
         [--goal <text>] [--workers N] [--parent-id <hex>] [--depth N] [--tier main|strong|weak|interaction]\n\
         [--access read-only|read-write] [--write-root <relative>] [--apply] [--verify]\n\
         [--results-dir <dir>] [--results-artifact-max-bytes N] [--results-artifact-workers N]\n\
         dry-run prints the per-machine task list; --apply sends one subagent frame per agent to\n\
         the planned remote endpoints and reports each response. --verify additionally reads the\n\
         remote /agents/page snapshot page by page and fails if any dispatched agent_id is missing\n\
         from the tree. Every frame carries a structured agent_id / parent_id / depth / tier identity.\n\
         Tasks default to a read-only profile; --access read-write plus one or more --write-root\n\
         <relative> lets the child produce workspace artifacts inside the declared roots.\n\
         --results-dir writes each reply, stderr sidecar and workspace artifacts; artifact downloads\n\
         are best-effort and limited per agent by --results-artifact-max-bytes (default 64 MiB, 0 disables).\n\
         --results-artifact-workers sets per-workspace file concurrency (default 4, max 8); incomplete\n\
         files resume from .trit-artifact-parts with Range requests, and shared workspaces are cached\n\
         once under _shared/m<machine_id> instead of being copied into every agent directory.\n\
         --apply seeds local_seq after the remote tree's existing identities (also read page by page),\n\
         so repeated runs do not reuse old agent ids; idempotency is scoped by agent_id, so the same\n\
         --task in a new batch is not replayed from the server cache. The same trit-host kernel must\n\
         be running there.\n\
         agent-list: trit-host agent-list --endpoint <url> [--token <token>] [--timeout N]\n\
         [--offset N] [--limit N] [--state running|completed|failed|aborted|deferred]\n\
         reads one page of the remote /agents/page snapshot and prints {{total, offset, limit, records}}.\n\
         agent-sync: trit-host agent-sync --machines <machines.json> [--out <path>]\n\
         reads every machine's /agents/page and /agents/quota, validates that each agent_id\n\
         belongs to its machine, and prints one global snapshot {{schema, total, active, records, machines}}.\n\
         A machine that fails is reported in machines[*] with ok=false; the other machines still\n\
         contribute records. This is the main computer's read-only cross-machine view.\n\
         agent-artifacts: trit-host agent-artifacts --endpoint <url> --agent-id <16hex>\n\
         [--token <token>] [--timeout N] [--out <dir>] [--path <relative>] [--force] [--max-bytes N] [--workers N]\n\
         reads the remote /agents/<id>/workspace manifest; with --out downloads the listed files\n\
         into <out>/<agent_id>, or <out>/_shared/m<machine_id>/workspace when the manifest is shared.\n\
         --path downloads only one manifest path. Downloads resume from parts with Range and can run\n\
         --workers files in parallel (default 4, max 8). --force allows a non-empty target and ignores\n\
         the previous cache marker. Default output is the manifest.\n\
         tools: trit-host tools [--mcp-config <json>] [--compact]\n\
         lists built-in tools; with --mcp-config starts MCP servers and lists external tools\n\
         (server/tool/description/read_only_hint) without entering the tool loop.\n\
         models: trit-host models [--json] [--provider <id|protocol|provider>]\n\
         health: trit-host health [--provider <protocol>] [--json]\n\
         sends a minimal chat request, records connection health and exits 1 when
         the probe fails (auth/quota/protocol errors are not retried).\n\
         context-migrate: trit-host context-migrate --bundle <bundle.json> [--bundle ...]\n\
         --target <target.json> [--out <plan.json>] [--policy <policy.json>] [--json] [--graph]\n\
         loads persisted cross-device bundles and a target, plans context/cache/state
         migration. Multiple bundles (or --graph) produce a task graph with one plan
         per session; output is written atomically.\n\
         lists the 9 supported provider/protocol entries, their model env vars and\n\
         required credentials; --provider accepts aliases such as bedrock / vertex.\n\
         settings: trit-host settings [--root <dir>] [--get KEY] [--set KEY=VALUE] [--compact]\n\
         reads/writes <root>/.agent/settings.json; keys follow docs/FRONTEND-CONTRACT.md §10.\n\
         diagnostics: trit-host diagnostics --workspace <dir> [--session <jsonl>] [--db <path>]\n\
         [--skills-dir <dir>] [--hooks <json>]\n\
         prints a static, read-only capability report (kernel schema versions, built-in\n\
         tool catalog, tool-contract check, write-journal reconciliation, optional\n\
         skills/hooks catalog and session/projection summary).\n\
         it starts no MCP/gateway/subprocess and creates no files.\n\
         skills: trit-host skills --dir <path> [--max-depth N] [--max-prompt-chars N] [--json]\n\
         [--match <text>] [--strict]\n\
         scans SKILL.md files and prints the skill catalog plus shadowed / disabled / parse-error\n\
         diagnostics; read-only, grants no tools and runs nothing; --strict exits 1 on diagnostics.\n\
         hooks: trit-host hooks --file <path> --event <event> [--tool <name>] [--json]\n\
         [--allow-hook-commands]\n\
         loads a JSON array of hook specs and evaluates the declarative actions for one event;\n\
         noop/warn allow, deny exits 1; unknown actions, invalid matchers and deny outside\n\
         pre_tool are rejected before evaluation; `run:` actions need --allow-hook-commands.\n\
         commands: trit-host commands (--file <path> | --dir <dir>) [--input \"/name args...\"] [--json]\n\
         loads slash-command specs from one JSON array (--file) or from a directory holding\n\
         one `*.json` per command named after its file stem (--dir, explicit only); --input\n\
         expands one command into prompt text, otherwise the catalog is printed; unknown\n\
         commands, stray files, empty directories and name mismatches fail closed.\n\
         context-plan: trit-host context-plan --file <transcript.json> [--window <n>]\n\
         [--auto-compact-at <n>] [--target <n>] [--recent-keep <n>] [--prune]\n\
        [--summary-language summary-zh|all-en|all-zh] [--json]\n\
         plans one deterministic compaction and prints the receipt; a refused plan exits 1.\n\
         serve: trit-host serve --workspace <dir> [--bind 127.0.0.1:8787] [--token <t>]\n\
         [--origin <url>]... [--libraries <json>] [--no-store] [--max-connections N]\n\
         [--chat-limit N] [--machines <machines.json>] [--once] [--allow-unauthenticated]\n\
         serves the session library API over loopback; POST /api/session creates a session\n\
         (inline library object or library_id from --libraries), /v1/turn and /v1/events are\n\
         compatibility aliases, /v1/session/status reports the hub; --once handles one\n\
         connection and exits. With --machines, GET /api/agents returns the cross-machine\n\
         identity/quota snapshot aggregated from those machines.\n\
         a bearer token is required (--token, or TRIT_SERVE_TOKEN in the environment);\n\
         without one serve refuses to start unless --allow-unauthenticated is given.\n\
         memory: trit-host memory --workspace <dir> [--file <path>] [--json] <subcommand>\n\
         subcommands: add|update --id <id> --text <text> [--tag <t>]... [--scope public|internal|secret];\n\
         remove --id <id>; list; search --query <q> [--limit N] [--allow-secret]; archive.\n\
         writes <root>/.agent/memory/memory.json atomically and archives replaced entries to\n\
         memory.archive.jsonl; read-only subcommands create no files.\n\
         journal-status: trit-host journal-status --workspace <dir> [--rollback] [--prune]\n\
         prints the write-journal reconciliation; --rollback restores in-doubt writes\n\
         only after reacquiring their recorded lease locks (a live holder blocks it);\n\
         --prune deletes pre-image dirs whose operations closed successfully or have\n\
         no journal record, keeping open begins and failed operations;\n\
         exits 1 on remaining doubt, blocked rollback or rollback failure, 2 on prune errors.\n\
         rewind-status: trit-host rewind-status --checkpoint-dir <dir> [--checkpoint-backend files|git]\n\
         [--recover] [--workspace <root>]\n\
         prints the checkpoint rewind journal; --recover restores the pre-rewind state from\n\
         backups (git backend uses the whole-tree backup commit). git requires --workspace.\n\
         exits 1 when a rewind is still unfinished or rollback/recovery failed\n\
         (a new rewind will refuse until this is resolved).\n\
         appcontainer-prune: trit-host appcontainer-prune --workspace <dir>\n\
         deletes AppContainer profiles recorded for the workspace.\n\n\
         rewind: trit-host rewind --session <jsonl> --checkpoint-dir <dir> --turn N \\\n\
         [--checkpoint-backend files|git] [--workspace <dir>] [--scope code|conversation|both] \\\n\
         [--allow-unrewindable]\n\n\
         remote-echo: trit-host remote-echo [--bind <addr>] [--token <t>] [--once] \\\n\
         [--fail] [--silent] [--sleep-ms N] [--request-timeout-ms N] [--request-read-timeout-ms N] \\\n\
         [--max-connections N] [--max-agents N] [--agent-state <path>] [--max-cache-bytes N] [--cache-ttl-ms N] [--ledger <url>] [--ledger-token <t>] \\\n\
         [--ledger-timeout-secs N] [--ledger-renew-ms N]\n\
         reference remote endpoint: HTTP POST of one subagent frame per request;\n\
         --agent-state persists the remote identity tree across restarts;\n\
         prints {{\"bind\":\"127.0.0.1:PORT\"}} before accepting.\n\n\
         remote-ledger: trit-host remote-ledger [--bind <addr>] [--token <t>] \\\n\
         [--pending-ttl-ms N] [--max-entries N] [--max-state-bytes N] [--state <path>] \\\n\
         [--max-connections N] [--request-read-timeout-ms N] [--token-budget N] \\\n\
         [--cny-budget F] [--pricing-model <name>] [--once]\n\
         shared idempotency ledger: POST /claim, /renew and /complete coordinate retries across nodes;\n\
         --pricing-model: host-side model for USD budget; falls back to the frame's model.\n\
         prints {{\"bind\":\"127.0.0.1:PORT\"}} before accepting.\n\n\
         remote-exec: trit-host remote-exec [--bind <addr>] [--token <t>] \\\n\
         (--workspace <dir> | --workspace-root <dir>) --script <proposals.json> \\\n\
         [--max-steps N] [--exec-timeout-secs N] [--request-timeout-ms N] [--request-read-timeout-ms N] \\\n\
         [--once] [--max-connections N] [--max-agents N] [--agent-state <path>] [--max-cache-bytes N] [--cache-ttl-ms N] [--ledger <url>] [--ledger-token <t>] \\\n\
         [--ledger-timeout-secs N] [--ledger-renew-ms N]\n\
         executable endpoint: spawns subagent-run per request (stdin/stdout frames);\n\
         --agent-state persists the remote identity tree across restarts.\n\n\
         remote-plan: trit-host remote-plan [--input <json|->] [--health <path>] [--probe]\n\
         [--probe-interval-ms N] [--probe-concurrency N] [--health-flush-ms N]\n\
         [--health-max-age-ms N]\n\
         cross-machine drill: reads {{revision,tasks,nodes,workers?,failure_threshold?,retry_limit?,scope?}},\n\
         dispatches tasks as read-only subagent requests to the static node table, prints JSON.\n\
         --probe-concurrency bounds parallel GET /health inside one scan (1..64, needs a probe mode).\n\
         --health-flush-ms defaults to 30000 when --health is set; 0 disables periodic rewrite.\n\
         --health-max-age-ms isolates healthy entries older than N ms until a probe readmits them.\n\n\
         remote-health: trit-host remote-health --nodes <json> --health <path> [--interval-ms N] [--once] [--probe-all]\n\
         [--probe-concurrency N]\n\
         standalone health monitor: reloads --nodes each sweep, probes isolated nodes,\n\
         rewrites the health file via temp+rename, takes an OS lock on <health>.lock;\n\
         probe concurrency defaults to 4 (max 64), events stay sorted by node id;\n\
         runs forever by default, --once for cron/Task Scheduler, one JSON line per sweep."
    );
}

/// `session-status --session <jsonl> [--db <index.db>]`：从 SQLite 投影输出
/// turn 数与最新门链裁决。投影缺失时自动重建；之后只消费 JSONL 追加段。
///
/// 退出码：`0` 正常（最新门链未阻塞），`1` 最新门链阻塞，`2` 参数/读取错误。
fn run_session_status(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut session = None;
    let mut db = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--session" => session = Some(PathBuf::from(next(&mut args, "--session")?)),
            "--db" => db = Some(PathBuf::from(next(&mut args, "--db")?)),
            other => return Err(fail(format!("session-status 未知参数：{other}"))),
        }
    }
    let session = session.ok_or_else(|| fail("--session is required"))?;
    let index = db.unwrap_or_else(|| default_session_index_path(&session));
    let indexed = if session.exists() {
        trit_host::SessionIndex::sync(&session, &index)?;
        trit_host::SessionIndex::open(&index).status()?
    } else {
        trit_host::IndexStatus::default()
    };
    let latest = indexed
        .latest_gate
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .map_err(|error| fail(error.to_string()))?;
    let status = serde_json::json!({
        "session": session.display().to_string(),
        "turns": indexed.turns,
        "latest_metrics": indexed.latest_metrics,
        "gate_chains": {
            "history": indexed.gate_chains,
            "latest": latest,
            "blocked": indexed.blocked,
        },
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&status).map_err(|error| fail(error.to_string()))?
    );
    if indexed.blocked {
        std::process::exit(1);
    }
    Ok(())
}

/// 默认投影路径：`<session>.index.db`。
fn default_session_index_path(session: &Path) -> PathBuf {
    let name = session.file_name().map_or_else(
        || "session.jsonl".into(),
        |name| name.to_string_lossy().to_string(),
    );
    session.with_file_name(format!("{name}.index.db"))
}

/// 用法：`session-fleet-run --root <dir> [--workers N] [--workspace <dir>] [--max-steps N] [--apply]`：
/// dry-run 只打印计划；`--apply` 用环境里的 OpenAI 兼容 provider 执行。
/// 用法：`session-fleet-remote --root <dir> --nodes <node-table.json> [...]`：
/// 把 session-fleet 任务图按节点表跨机派发；默认 dry-run。
fn run_session_fleet_remote(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut settings_path: Option<PathBuf> = None;
    let mut nodes_path: Option<PathBuf> = None;
    let mut workers = 4usize;
    let mut max_concurrency: Option<usize> = None;
    let mut workers_given = false;
    let mut retry_limit = 0u32;
    let mut budget_tokens = 0u64;
    let mut scope: Option<String> = None;
    let mut health_probe = false;
    let mut cache: Option<PathBuf> = None;
    let mut apply = false;
    let mut compact = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => roots.push(PathBuf::from(next(&mut args, "--root")?)),
            "--nodes" => nodes_path = Some(PathBuf::from(next(&mut args, "--nodes")?)),
            "--workers" => {
                workers = next(&mut args, "--workers")?
                    .parse()
                    .map_err(|_| fail("--workers must be a positive integer"))?;
                workers_given = true;
            }
            "--max-concurrency" => {
                max_concurrency = Some(
                    next(&mut args, "--max-concurrency")?
                        .parse()
                        .map_err(|_| fail("--max-concurrency must be a positive integer"))?,
                );
            }
            "--retry" => {
                retry_limit = next(&mut args, "--retry")?
                    .parse()
                    .map_err(|_| fail("--retry must be a non-negative integer"))?;
            }
            "--budget-tokens" => {
                budget_tokens = next(&mut args, "--budget-tokens")?
                    .parse()
                    .map_err(|_| fail("--budget-tokens must be a non-negative integer"))?;
            }
            "--scope" => scope = Some(next(&mut args, "--scope")?),
            "--health-probe" => health_probe = true,
            "--cache" => cache = Some(PathBuf::from(next(&mut args, "--cache")?)),
            "--apply" => apply = true,
            "--compact" => compact = true,
            "--settings" => settings_path = Some(PathBuf::from(next(&mut args, "--settings")?)),
            other => {
                return Err(fail(format!("session-fleet-remote 未知参数：{other}")));
            }
        }
    }
    let nodes_path = nodes_path
        .ok_or_else(|| fail("session-fleet-remote requires --nodes <node-table.json>"))?;
    let text = std::fs::read_to_string(&nodes_path)?;
    let nodes: Vec<trit_host::RemoteNode> = serde_json::from_str(&text)?;
    let roots = expand_roots(roots);
    let settings = match settings_path.as_ref() {
        Some(path) => trit_host::settings::load_path(path)?,
        // 工作区可写：隐式 `.agent/settings.json` 能改预算、汇率与并发。缺显式
        // `--settings` 就用默认值，不给被审计方放宽门的入口。
        None => trit_host::settings::Settings::default(),
    };
    trit_host::cost::configure_rate(settings.cost.usd_cny);
    if !workers_given && settings.concurrency.workers > 0 {
        workers = settings.concurrency.workers as usize;
    }
    let cap = concurrency_cap(
        max_concurrency
            .or((settings.concurrency.max > 0).then_some(settings.concurrency.max as usize)),
    );
    if cap > 0 {
        workers = workers.min(cap);
    }
    let scanned = scan_for(&roots, cache.as_deref())?;
    let plan = trit_host::plan_sessions(&scanned);
    let mut fleet = trit_host::plan_fleet(&scanned, &plan, workers);
    if budget_tokens > 0 {
        trit_host::apply_budget(&mut fleet, budget_tokens).map_err(fail)?;
    }
    let outcome = trit_host::run_remote_fleet(
        &fleet,
        nodes,
        &trit_host::RemoteFleetOptions {
            workers,
            retry_limit,
            health_probe,
            dry_run: !apply,
            scope,
        },
    )?;
    let text = if compact {
        serde_json::to_string(&outcome)
    } else {
        serde_json::to_string_pretty(&outcome)
    }
    .map_err(|error| fail(error.to_string()))?;
    println!("{text}");
    Ok(())
}

fn run_session_fleet_run(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut settings_path: Option<PathBuf> = None;
    let mut workers = 4usize;
    let mut max_concurrency: Option<usize> = None;
    let mut workers_given = false;
    let mut budget_given = false;
    let mut workspace: Option<PathBuf> = None;
    let mut allowed_workspaces: Vec<PathBuf> = Vec::new();
    let mut max_steps = 20usize;
    let mut retries = 0usize;
    let mut budget_tokens = 0u64;
    let mut budget_usd = 0.0f64;
    let mut cache: Option<PathBuf> = None;
    let mut skills_dir = PathBuf::from(".");
    let mut skills_dir_set = false;
    let mut skill_names: Vec<String> = Vec::new();
    let mut provider_arg: Option<String> = None;
    let mut protocol_arg: Option<String> = None;
    let mut default_model: Option<String> = None;
    let mut task_model_args: Vec<(String, String)> = Vec::new();
    let mut task_provider_args: Vec<(String, String)> = Vec::new();
    let mut model_routes_path: Option<PathBuf> = None;
    let mut apply = false;
    let mut compact = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => roots.push(PathBuf::from(next(&mut args, "--root")?)),
            "--workers" => {
                workers = next(&mut args, "--workers")?
                    .parse()
                    .map_err(|_| fail("--workers must be a positive integer"))?;
                workers_given = true;
            }
            "--max-concurrency" => {
                max_concurrency = Some(
                    next(&mut args, "--max-concurrency")?
                        .parse()
                        .map_err(|_| fail("--max-concurrency must be a positive integer"))?,
                );
            }
            "--workspace" => workspace = Some(PathBuf::from(next(&mut args, "--workspace")?)),
            "--allow-workspace" => {
                allowed_workspaces.push(PathBuf::from(next(&mut args, "--allow-workspace")?))
            }
            "--max-steps" => {
                max_steps = next(&mut args, "--max-steps")?
                    .parse()
                    .map_err(|_| fail("--max-steps must be a positive integer"))?;
            }
            "--retry" => {
                retries = next(&mut args, "--retry")?
                    .parse()
                    .map_err(|_| fail("--retry must be a non-negative integer"))?;
            }
            "--budget-tokens" => {
                budget_tokens = next(&mut args, "--budget-tokens")?
                    .parse()
                    .map_err(|_| fail("--budget-tokens must be a non-negative integer"))?;
                budget_given = true;
            }
            "--cache" => cache = Some(PathBuf::from(next(&mut args, "--cache")?)),
            "--budget-usd" => {
                budget_usd = next(&mut args, "--budget-usd")?
                    .parse()
                    .map_err(|_| fail("--budget-usd must be a non-negative number"))?;
                if !budget_usd.is_finite() || budget_usd < 0.0 {
                    return Err(fail("--budget-usd must be a non-negative number"));
                }
                budget_given = true;
            }
            "--budget-cny" => {
                let cny: f64 = next(&mut args, "--budget-cny")?
                    .parse()
                    .map_err(|_| fail("--budget-cny must be a non-negative number"))?;
                if !cny.is_finite() || cny < 0.0 {
                    return Err(fail("--budget-cny must be a non-negative number"));
                }
                budget_usd = cny / trit_host::cost::usd_cny_rate();
                budget_given = true;
            }
            "--apply" => apply = true,
            "--compact" => compact = true,
            "--skills-dir" => {
                skills_dir = PathBuf::from(next(&mut args, "--skills-dir")?);
                skills_dir_set = true;
            }
            "--skill" => skill_names.push(next(&mut args, "--skill")?),
            "--provider" => provider_arg = Some(next(&mut args, "--provider")?),
            "--protocol" => protocol_arg = Some(next(&mut args, "--protocol")?),
            "--model" => default_model = Some(next(&mut args, "--model")?),
            "--task-model" => {
                task_model_args.push(parse_task_model_arg(
                    next(&mut args, "--task-model")?,
                    "--task-model",
                )?);
            }
            "--task-provider" => {
                task_provider_args.push(parse_task_model_arg(
                    next(&mut args, "--task-provider")?,
                    "--task-provider",
                )?);
            }
            "--model-routes" => {
                model_routes_path = Some(PathBuf::from(next(&mut args, "--model-routes")?))
            }
            "--settings" => settings_path = Some(PathBuf::from(next(&mut args, "--settings")?)),
            other => {
                return Err(fail(format!("unknown session-fleet-run argument: {other}")));
            }
        }
    }
    let roots = expand_roots(roots);
    let settings = match settings_path.as_ref() {
        Some(path) => trit_host::settings::load_path(path)?,
        // 工作区可写：隐式 `.agent/settings.json` 能改预算、汇率与并发。缺显式
        // `--settings` 就用默认值，不给被审计方放宽门的入口。
        None => trit_host::settings::Settings::default(),
    };
    trit_host::cost::configure_rate(settings.cost.usd_cny);
    if !workers_given && settings.concurrency.workers > 0 {
        workers = settings.concurrency.workers as usize;
    }
    if !budget_given {
        if settings.budget.tokens > 0 {
            budget_tokens = settings.budget.tokens;
        }
        if settings.budget.cny > 0.0 {
            budget_usd = settings.budget.cny / trit_host::cost::usd_cny_rate();
        }
    }
    let cap = concurrency_cap(
        max_concurrency
            .or((settings.concurrency.max > 0).then_some(settings.concurrency.max as usize)),
    );
    if cap > 0 {
        workers = workers.min(cap);
    }
    let scanned = scan_for(&roots, cache.as_deref())?;
    let plan = trit_host::plan_sessions(&scanned);
    let mut fleet = trit_host::plan_fleet(&scanned, &plan, workers);
    if budget_tokens > 0 {
        trit_host::apply_budget(&mut fleet, budget_tokens).map_err(fail)?;
    }
    let task_ids: Vec<String> = fleet.tasks.iter().map(|task| task.id.clone()).collect();
    let mut model_routes = match model_routes_path.as_deref() {
        Some(path) => {
            let text = std::fs::read_to_string(path).map_err(|error| {
                fail(format!("read --model-routes {}: {error}", path.display()))
            })?;
            serde_json::from_str::<FleetModelRoutes>(&text).map_err(|error| {
                fail(format!("parse --model-routes {}: {error}", path.display()))
            })?
        }
        None => FleetModelRoutes::default(),
    };
    if let Some(model) = default_model.as_ref() {
        let default = model_routes
            .default
            .get_or_insert_with(TaskModelRoute::default);
        default.model = Some(model.clone());
    }
    for (task_id, model) in task_model_args {
        let route = model_routes
            .tasks
            .entry(task_id)
            .or_insert_with(TaskModelRoute::default);
        route.model = Some(model);
    }
    for (task_id, provider) in task_provider_args {
        let route = model_routes
            .tasks
            .entry(task_id)
            .or_insert_with(TaskModelRoute::default);
        route.provider = Some(provider);
    }
    model_routes.validate(&task_ids)?;
    let workspace = workspace.unwrap_or_else(|| roots[0].clone());
    let skills = if skills_dir_set || !skill_names.is_empty() {
        Some(trit_host::discover_skills_with(
            &skills_dir,
            &trit_host::SkillScanOptions::default(),
        ))
    } else {
        None
    };
    if !apply {
        let report = serde_json::json!({
            "dry_run": true,
            "workers": fleet.workers,
            "workspace": workspace.display().to_string(),
            "max_steps": max_steps,
            "retry": retries,
            "budget_tokens": budget_tokens,
            "budget_usd": budget_usd,
            "provider": provider_arg.clone(),
            "model": default_model.clone(),
            "model_routes": model_routes.clone(),
            "skills": skills.as_ref().map(|scan| serde_json::json!({
                "root": scan.root.display().to_string(),
                "count": scan.sources.len(),
                "requested": skill_names,
                "shadowed": scan.shadowed.len(),
                "disabled": scan.disabled.len(),
                "errors": scan.errors.len(),
            })),
            "tasks": fleet.tasks,
            "layers": fleet.layers,
            "skipped": fleet.skipped,
            "cyclic": fleet.cyclic,
        });
        let text = if compact {
            serde_json::to_string(&report)
        } else {
            serde_json::to_string_pretty(&report)
        }
        .map_err(|error| fail(error.to_string()))?;
        println!("{text}");
        return Ok(());
    }
    let provider_protocol = match provider_arg.as_deref() {
        Some(provider) => Some(
            trit_host::model_routes::protocol_for_provider(provider)
                .map_err(|error| fail(error.to_string()))?,
        ),
        None => None,
    };
    let explicit_protocol = match protocol_arg.as_deref() {
        Some(name) => Some(Protocol::parse(name).map_err(|error| fail(error.to_string()))?),
        None => None,
    };
    if let (Some(provider), Some(explicit)) = (provider_protocol, explicit_protocol)
        && provider != explicit
    {
        return Err(fail(format!(
            "--provider selects protocol {} but --protocol is {}",
            provider.as_str(),
            explicit.as_str()
        )));
    }
    let protocol = explicit_protocol.or(provider_protocol);
    let mut config = match protocol {
        Some(protocol) => {
            let mut config =
                trit_host::OpenAiConfig::from_env_for_model(protocol, default_model.as_deref())?;
            // `from_env_for` 允许 TRIT_PROTOCOL 覆盖；命令行显式选择的协议优先。
            config.protocol = protocol;
            config
        }
        None => trit_host::OpenAiConfig::from_env_for_model(
            Protocol::OpenAiChat,
            default_model.as_deref(),
        )?,
    };
    if let Some(model) = default_model.as_ref() {
        config.model = model.clone();
    }
    let outcome = trit_host::execute_fleet_with_routes(
        &fleet,
        &workspace,
        &roots[0],
        config,
        trit_host::FleetRunOptions {
            workers,
            max_steps,
            retries,
            budget_usd,
            allowed_workspaces,
            skills,
            skill_names,
        },
        model_routes,
    )?;
    // 执行会话已写 `<task>.jsonl.meta`（parent），扫描后自动回填结果侧车。
    let scanned = scan_for(&roots, cache.as_deref())?;
    let callbacks =
        trit_host::callback_sessions(&scanned, &trit_host::CallbackOptions { dry_run: false })?;
    let verification = trit_host::verify_callbacks(&scanned)?;
    let failed = outcome.failed.is_some();
    let report = serde_json::json!({
        "fleet": outcome,
        "callbacks": callbacks,
        "verification": verification,
    });
    let text = if compact {
        serde_json::to_string(&report)
    } else {
        serde_json::to_string_pretty(&report)
    }
    .map_err(|error| fail(error.to_string()))?;
    println!("{text}");
    if failed {
        return Err(fail("fleet failed; see failed task above"));
    }
    Ok(())
}

/// 用法：`session-fleet --root <dir> [--workers N] [--compact]`：
/// 生成 resume 项的分层任务图；只读，不启动模型。
fn run_session_fleet(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut workers = 4usize;
    let mut budget_tokens = 0u64;
    let mut cache: Option<PathBuf> = None;
    let mut compact = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => roots.push(PathBuf::from(next(&mut args, "--root")?)),
            "--workers" => {
                workers = next(&mut args, "--workers")?
                    .parse()
                    .map_err(|_| fail("--workers must be a positive integer"))?;
            }
            "--budget-tokens" => {
                budget_tokens = next(&mut args, "--budget-tokens")?
                    .parse()
                    .map_err(|_| fail("--budget-tokens must be a non-negative integer"))?;
            }
            "--cache" => cache = Some(PathBuf::from(next(&mut args, "--cache")?)),
            "--compact" => compact = true,
            other => return Err(fail(format!("unknown session-fleet argument: {other}"))),
        }
    }
    let roots = expand_roots(roots);
    let scanned = scan_for(&roots, cache.as_deref())?;
    let plan = trit_host::plan_sessions(&scanned);
    let mut fleet = trit_host::plan_fleet(&scanned, &plan, workers);
    if budget_tokens > 0 {
        trit_host::apply_budget(&mut fleet, budget_tokens).map_err(fail)?;
    }
    let text = if compact {
        serde_json::to_string(&fleet)
    } else {
        serde_json::to_string_pretty(&fleet)
    }
    .map_err(|error| fail(error.to_string()))?;
    println!("{text}");
    Ok(())
}

/// 用法：`session-callback-verify --root <dir> [--compact]`：
/// 只读对账 delegations.jsonl 与 child 当前状态。
fn run_session_callback_verify(
    mut args: impl Iterator<Item = String>,
) -> Result<(), Box<dyn Error>> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut cache: Option<PathBuf> = None;
    let mut compact = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => roots.push(PathBuf::from(next(&mut args, "--root")?)),
            "--cache" => cache = Some(PathBuf::from(next(&mut args, "--cache")?)),
            "--compact" => compact = true,
            other => {
                return Err(fail(format!(
                    "unknown session-callback-verify argument: {other}"
                )));
            }
        }
    }
    let roots = expand_roots(roots);
    let scanned = scan_for(&roots, cache.as_deref())?;
    let report = trit_host::verify_callbacks(&scanned)?;
    let text = if compact {
        serde_json::to_string(&report)
    } else {
        serde_json::to_string_pretty(&report)
    }
    .map_err(|error| fail(error.to_string()))?;
    println!("{text}");
    Ok(())
}

/// 用法：`session-run --session <resume.jsonl> [--workspace <dir>] [--apply] [-- <run args>]`：
/// 默认只打印将执行的 `run` 命令；`--apply` 才启动新进程。
fn run_session_run(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut session: Option<PathBuf> = None;
    let mut workspace: Option<PathBuf> = None;
    let mut apply = false;
    let mut extra = Vec::new();
    let mut after_separator = false;
    while let Some(arg) = args.next() {
        if after_separator {
            extra.push(arg);
            continue;
        }
        match arg.as_str() {
            "--session" => session = Some(PathBuf::from(next(&mut args, "--session")?)),
            "--workspace" => workspace = Some(PathBuf::from(next(&mut args, "--workspace")?)),
            "--apply" => apply = true,
            "--" => after_separator = true,
            other => return Err(fail(format!("unknown session-run argument: {other}"))),
        }
    }
    let session = session.ok_or_else(|| fail("session-run requires --session"))?;
    let spec = trit_host::read_resume_spec(&session)?;
    let workspace =
        workspace.unwrap_or_else(|| session.parent().unwrap_or(Path::new(".")).to_path_buf());
    let target = trit_host::resume_target(&session);
    let command = trit_host::resume_command(&spec, &workspace, &target);
    let report = serde_json::json!({
        "source": session.display().to_string(),
        "task": spec.task,
        "objective": spec.objective,
        "max_steps": spec.max_steps,
        "workspace": workspace.display().to_string(),
        "target_session": target.display().to_string(),
        "command": command,
        "applied": apply,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&report).map_err(|error| fail(error.to_string()))?
    );
    if !apply {
        return Ok(());
    }
    let exe = std::env::current_exe().map_err(|error| fail(error.to_string()))?;
    // 子进程的 stdout 不能混进上面那份 JSON 报告：解析方拿到的必须是单一文档，
    // 所以这里捕获后改走 stderr。
    let output = std::process::Command::new(exe)
        .args(&command)
        .args(&extra)
        .stdin(std::process::Stdio::inherit())
        .output()
        .map_err(|error| fail(error.to_string()))?;
    if !output.stdout.is_empty() {
        eprint!("{}", String::from_utf8_lossy(&output.stdout));
    }
    if !output.stderr.is_empty() {
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
    }
    if !output.status.success() {
        return Err(fail(format!("run 以 {} 退出", output.status)));
    }
    Ok(())
}

/// 用法：`session-auto --root <dir> [--max-items N] [--apply] [--compact]`：
/// 扫描 + 分配 + 只自动派发 Resume 项；默认 dry-run。
/// `session-advance --root <dir> [...]`：一条命令推进多会话；默认 dry-run。
fn run_session_advance(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut settings_path: Option<PathBuf> = None;
    let mut workspace: Option<PathBuf> = None;
    let mut cache: Option<PathBuf> = None;
    let mut nodes_path: Option<PathBuf> = None;
    let mut max_items = 4usize;
    let mut workers = 4usize;
    let mut max_concurrency: Option<usize> = None;
    let mut workers_given = false;
    let mut budget_given = false;
    let mut max_steps = 20usize;
    let mut retries = 0usize;
    let mut budget_tokens = 0u64;
    let mut budget_usd = 0.0f64;
    let mut write_journal_rollback = false;
    let mut resume = false;
    let mut scope: Option<String> = None;
    let mut apply = false;
    let mut compact = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => roots.push(PathBuf::from(next(&mut args, "--root")?)),
            "--workspace" => workspace = Some(PathBuf::from(next(&mut args, "--workspace")?)),
            "--cache" => cache = Some(PathBuf::from(next(&mut args, "--cache")?)),
            "--nodes" => nodes_path = Some(PathBuf::from(next(&mut args, "--nodes")?)),
            "--max-items" => {
                max_items = next(&mut args, "--max-items")?
                    .parse()
                    .map_err(|_| fail("--max-items must be a non-negative integer"))?;
            }
            "--workers" => {
                workers = next(&mut args, "--workers")?
                    .parse()
                    .map_err(|_| fail("--workers must be a positive integer"))?;
                workers_given = true;
            }
            "--max-concurrency" => {
                max_concurrency = Some(
                    next(&mut args, "--max-concurrency")?
                        .parse()
                        .map_err(|_| fail("--max-concurrency must be a positive integer"))?,
                );
            }
            "--max-steps" => {
                max_steps = next(&mut args, "--max-steps")?
                    .parse()
                    .map_err(|_| fail("--max-steps must be a positive integer"))?;
            }
            "--retry" => {
                retries = next(&mut args, "--retry")?
                    .parse()
                    .map_err(|_| fail("--retry must be a non-negative integer"))?;
            }
            "--budget-tokens" => {
                budget_tokens = next(&mut args, "--budget-tokens")?
                    .parse()
                    .map_err(|_| fail("--budget-tokens must be a non-negative integer"))?;
                budget_given = true;
            }
            "--budget-usd" => {
                budget_usd = next(&mut args, "--budget-usd")?
                    .parse()
                    .map_err(|_| fail("--budget-usd must be a non-negative number"))?;
                if !budget_usd.is_finite() || budget_usd < 0.0 {
                    return Err(fail("--budget-usd must be a non-negative number"));
                }
                budget_given = true;
            }
            "--budget-cny" => {
                let cny: f64 = next(&mut args, "--budget-cny")?
                    .parse()
                    .map_err(|_| fail("--budget-cny must be a non-negative number"))?;
                if !cny.is_finite() || cny < 0.0 {
                    return Err(fail("--budget-cny must be a non-negative number"));
                }
                budget_usd = cny / trit_host::cost::usd_cny_rate();
                budget_given = true;
            }
            "--scope" => scope = Some(next(&mut args, "--scope")?),
            "--write-journal-rollback" => write_journal_rollback = true,
            "--resume" => resume = true,
            "--apply" => apply = true,
            "--compact" => compact = true,
            "--settings" => settings_path = Some(PathBuf::from(next(&mut args, "--settings")?)),
            other => {
                return Err(fail(format!("unknown session-advance argument: {other}")));
            }
        }
    }
    let roots = expand_roots(roots);
    let settings = match settings_path.as_ref() {
        Some(path) => trit_host::settings::load_path(path)?,
        // 工作区可写：隐式 `.agent/settings.json` 能改预算、汇率与并发。缺显式
        // `--settings` 就用默认值，不给被审计方放宽门的入口。
        None => trit_host::settings::Settings::default(),
    };
    trit_host::cost::configure_rate(settings.cost.usd_cny);
    if !workers_given && settings.concurrency.workers > 0 {
        workers = settings.concurrency.workers as usize;
    }
    if !budget_given {
        if settings.budget.tokens > 0 {
            budget_tokens = settings.budget.tokens;
        }
        if settings.budget.cny > 0.0 {
            budget_usd = settings.budget.cny / trit_host::cost::usd_cny_rate();
        }
    }
    let cap = concurrency_cap(
        max_concurrency
            .or((settings.concurrency.max > 0).then_some(settings.concurrency.max as usize)),
    );
    if cap > 0 {
        workers = workers.min(cap);
    }
    let scanned = scan_for(&roots, cache.as_deref())?;
    let plan = trit_host::plan_sessions(&scanned);
    let workspace = workspace.unwrap_or_else(|| roots[0].clone());
    let config = if apply && nodes_path.is_none() {
        Some(trit_host::OpenAiConfig::from_env()?)
    } else {
        None
    };
    let nodes = match nodes_path {
        Some(path) => {
            let text = std::fs::read_to_string(&path)?;
            Some(serde_json::from_str::<Vec<trit_host::RemoteNode>>(&text)?)
        }
        None => None,
    };
    let report = trit_host::advance(
        &scanned,
        &plan,
        &workspace,
        &roots[0],
        trit_host::AdvanceDial {
            cache: cache.as_deref(),
            config,
            nodes,
        },
        &trit_host::AdvanceOptions {
            max_items,
            workers,
            max_steps,
            retries,
            budget_tokens,
            budget_usd,
            write_journal_rollback,
            resume,
            dry_run: !apply,
            scope,
        },
    )?;
    let text = if compact {
        serde_json::to_string(&report)
    } else {
        serde_json::to_string_pretty(&report)
    }
    .map_err(|error| fail(error.to_string()))?;
    println!("{text}");
    Ok(())
}

fn run_session_auto(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut max_items = 4usize;
    let mut cache: Option<PathBuf> = None;
    let mut apply = false;
    let mut compact = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => roots.push(PathBuf::from(next(&mut args, "--root")?)),
            "--max-items" => {
                max_items = next(&mut args, "--max-items")?
                    .parse()
                    .map_err(|_| fail("--max-items must be a non-negative integer"))?;
            }
            "--apply" => apply = true,
            "--cache" => cache = Some(PathBuf::from(next(&mut args, "--cache")?)),
            "--compact" => compact = true,
            other => return Err(fail(format!("unknown session-auto argument: {other}"))),
        }
    }
    let roots = expand_roots(roots);
    let scanned = scan_for(&roots, cache.as_deref())?;
    let plan = trit_host::plan_sessions(&scanned);
    let report = trit_host::auto_dispatch(
        &scanned,
        &plan,
        &trit_host::AutoDispatchOptions {
            max_items,
            dry_run: !apply,
        },
    )?;
    let text = if compact {
        serde_json::to_string(&report)
    } else {
        serde_json::to_string_pretty(&report)
    }
    .map_err(|error| fail(error.to_string()))?;
    println!("{text}");
    Ok(())
}

/// 用法：`session-callback --root <dir> [--apply] [--compact]`：
/// 默认 dry-run；`--apply` 才把 parent/child 结果追加到 delegations.jsonl。
fn run_session_callback(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut cache: Option<PathBuf> = None;
    let mut apply = false;
    let mut compact = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => roots.push(PathBuf::from(next(&mut args, "--root")?)),
            "--cache" => cache = Some(PathBuf::from(next(&mut args, "--cache")?)),
            "--apply" => apply = true,
            "--compact" => compact = true,
            other => return Err(fail(format!("unknown session-callback argument: {other}"))),
        }
    }
    let roots = expand_roots(roots);
    let scanned = scan_for(&roots, cache.as_deref())?;
    let report =
        trit_host::callback_sessions(&scanned, &trit_host::CallbackOptions { dry_run: !apply })?;
    let text = if compact {
        serde_json::to_string(&report)
    } else {
        serde_json::to_string_pretty(&report)
    }
    .map_err(|error| fail(error.to_string()))?;
    println!("{text}");
    Ok(())
}

/// 用法：`session-dispatch --root <dir> [--apply] [--compact]`：
/// 默认 dry-run；`--apply` 才为新会话写 TurnStarted，且拒绝覆盖已有目标。
fn run_session_dispatch(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut apply = false;
    let mut compact = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => roots.push(PathBuf::from(next(&mut args, "--root")?)),
            "--apply" => apply = true,
            "--compact" => compact = true,
            other => return Err(fail(format!("unknown session-dispatch argument: {other}"))),
        }
    }
    let roots = expand_roots(roots);
    let scanned = trit_host::scan_sessions_roots(&roots)?;
    let plan = trit_host::plan_sessions(&scanned);
    let report = trit_host::dispatch_sessions(
        &scanned,
        &plan,
        &trit_host::DispatchOptions {
            dry_run: !apply,
            max_steps: 16,
        },
    )?;
    let text = if compact {
        serde_json::to_string(&report)
    } else {
        serde_json::to_string_pretty(&report)
    }
    .map_err(|error| fail(error.to_string()))?;
    println!("{text}");
    Ok(())
}

/// `session-plan --root <dir> [--compact]`：扫描会话并生成确定性的任务分配。
fn scan_for(
    roots: &[PathBuf],
    cache: Option<&Path>,
) -> Result<trit_host::SessionScanReport, Box<dyn Error>> {
    match cache {
        Some(path) => Ok(trit_host::scan_sessions_roots_cached(roots, path)?),
        None => Ok(trit_host::scan_sessions_roots(roots)?),
    }
}

/// `--root` 可重复；未提供时回退到当前目录。
fn expand_roots(mut roots: Vec<PathBuf>) -> Vec<PathBuf> {
    if roots.is_empty() {
        roots.push(PathBuf::from("."));
    }
    roots
}

/// 全局并发上限：显式参数优先，其次 `TRIT_MAX_CONCURRENCY`；0 表示不限。
fn concurrency_cap(explicit: Option<usize>) -> usize {
    explicit
        .or_else(|| {
            std::env::var("TRIT_MAX_CONCURRENCY")
                .ok()
                .and_then(|value| value.trim().parse().ok())
        })
        .unwrap_or(0)
}

fn run_session_plan(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut cache: Option<PathBuf> = None;
    let mut compact = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => roots.push(PathBuf::from(next(&mut args, "--root")?)),
            "--cache" => cache = Some(PathBuf::from(next(&mut args, "--cache")?)),
            "--compact" => compact = true,
            other => return Err(fail(format!("unknown session-plan argument: {other}"))),
        }
    }
    let roots = expand_roots(roots);
    let scanned = scan_for(&roots, cache.as_deref())?;
    let plan = trit_host::plan_sessions(&scanned);
    let text = if compact {
        serde_json::to_string(&plan)
    } else {
        serde_json::to_string_pretty(&plan)
    }
    .map_err(|error| fail(error.to_string()))?;
    println!("{text}");
    Ok(())
}

/// `session-scan --root <dir> [--compact]`：只读扫描会话目录，输出清单/任务/链接。
fn run_session_scan(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut cache: Option<PathBuf> = None;
    let mut compact = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => roots.push(PathBuf::from(next(&mut args, "--root")?)),
            "--cache" => cache = Some(PathBuf::from(next(&mut args, "--cache")?)),
            "--compact" => compact = true,
            other => return Err(fail(format!("unknown session-scan argument: {other}"))),
        }
    }
    let roots = expand_roots(roots);
    let report = match cache {
        Some(path) => trit_host::scan_sessions_roots_cached(&roots, &path)?,
        None => trit_host::scan_sessions_roots(&roots)?,
    };
    let text = if compact {
        serde_json::to_string(&report)
    } else {
        serde_json::to_string_pretty(&report)
    }
    .map_err(|error| fail(error.to_string()))?;
    println!("{text}");
    Ok(())
}

/// 用法：`session-index --session <jsonl> --db <path> [--rebuild|--verify]`：
/// 维护会话日志的 SQLite 投影。JSONL 是权威，投影可随时删掉重建。
fn run_session_index(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut session = None;
    let mut db = None;
    let mut rebuild = false;
    let mut verify = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--session" => session = Some(PathBuf::from(next(&mut args, "--session")?)),
            "--db" => db = Some(PathBuf::from(next(&mut args, "--db")?)),
            "--rebuild" => rebuild = true,
            "--verify" => verify = true,
            other => return Err(fail(format!("session-index 未知参数：{other}"))),
        }
    }
    let session = session.ok_or_else(|| fail("session-index requires --session"))?;
    let db = db.ok_or_else(|| fail("session-index 需要 --db"))?;
    if rebuild && verify {
        return Err(fail("--rebuild and --verify are mutually exclusive"));
    }
    if rebuild {
        let report = trit_host::SessionIndex::rebuild(&session, &db)?;
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "session": session.display().to_string(),
                "db": report.path,
                "replaced": report.replaced,
                "summary": report.summary,
            }))
            .map_err(|error| fail(error.to_string()))?
        );
        return Ok(());
    }
    if verify {
        let report = trit_host::SessionIndex::verify(&session, &db)?;
        let matches = report.matches;
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|error| fail(error.to_string()))?
        );
        if !matches {
            std::process::exit(1);
        }
        return Ok(());
    }
    let summary = trit_host::SessionIndex::open(&db).summary()?;
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "session": session.display().to_string(),
            "db": db.display().to_string(),
            "summary": summary,
        }))
        .map_err(|error| fail(error.to_string()))?
    );
    Ok(())
}

/// 用法：`session-archive --root <dir> [--root ...] [--archive <dir>] [--keep-days N]
/// [--cache <path>] [--apply] [--compact]`：
/// 汇总会话；给了 `--archive` 时列出冷数据候选，`--apply` 才真正搬移。
fn run_session_archive(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut archive_dir: Option<PathBuf> = None;
    let mut keep_days = 30u64;
    let mut cache: Option<PathBuf> = None;
    let mut apply = false;
    let mut compact = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => roots.push(PathBuf::from(next(&mut args, "--root")?)),
            "--archive" => archive_dir = Some(PathBuf::from(next(&mut args, "--archive")?)),
            "--keep-days" => {
                keep_days = next(&mut args, "--keep-days")?
                    .parse()
                    .map_err(|_| fail("--keep-days must be a non-negative integer"))?
            }
            "--cache" => cache = Some(PathBuf::from(next(&mut args, "--cache")?)),
            "--apply" => apply = true,
            "--compact" => compact = true,
            other => return Err(fail(format!("unknown session-archive argument: {other}"))),
        }
    }
    if roots.is_empty() {
        return Err(fail("session-archive requires at least one --root"));
    }
    if archive_dir.is_none() && apply {
        return Err(fail("--apply requires --archive <dir>"));
    }
    let report = trit_host::run_archive(trit_host::ArchiveOptions {
        roots,
        archive_dir,
        keep_days,
        apply,
        cache,
    })?;
    let output = if compact {
        serde_json::to_string(&report)
    } else {
        serde_json::to_string_pretty(&report)
    }
    .map_err(|error| fail(error.to_string()))?;
    println!("{output}");
    if !report.failures.is_empty() {
        std::process::exit(2);
    }
    Ok(())
}

/// `models [--json] [--provider <id|protocol|provider>]`：列出 9 种模型/协议。
fn run_health(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut protocol = trit_host::Protocol::OpenAiChat;
    let mut json = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--provider" | "--protocol" => {
                protocol = trit_host::Protocol::parse(&next(&mut args, "--provider")?)?;
            }
            "--json" => json = true,
            "--help" | "-h" => {
                println!("health: trit-host health [--provider <protocol>] [--json]");
                return Ok(());
            }
            other => return Err(fail(format!("health 未知参数：{other}"))),
        }
    }
    let provider = trit_host::OpenAiProvider::new(trit_host::OpenAiConfig::from_env_for(protocol)?);
    let probe = provider.probe();
    let health = provider.health();
    if json {
        println!("{}", serde_json::to_string_pretty(&health)?);
    } else {
        println!("protocol: {}", protocol.as_str());
        println!("state: {:?}", health.state);
        println!("consecutive_failures: {}", health.consecutive_failures);
        println!("last_failure: {:?}", health.last_failure);
    }
    if let Err(error) = probe {
        eprintln!("probe failed: {error}");
        std::process::exit(1);
    }
    Ok(())
}

fn run_context_migrate(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut bundles: Vec<PathBuf> = Vec::new();
    let mut target: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut policy_path: Option<PathBuf> = None;
    let mut json = false;
    let mut graph = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--bundle" => bundles.push(PathBuf::from(next(&mut args, "--bundle")?)),
            "--target" => target = Some(PathBuf::from(next(&mut args, "--target")?)),
            "--out" => out = Some(PathBuf::from(next(&mut args, "--out")?)),
            "--policy" => policy_path = Some(PathBuf::from(next(&mut args, "--policy")?)),
            "--json" => json = true,
            "--graph" => graph = true,
            "--help" | "-h" => {
                println!(
                    "context-migrate: trit-host context-migrate --bundle <bundle.json> [--bundle ...] --target <target.json> [--out <plan.json>] [--policy <policy.json>] [--json] [--graph]"
                );
                return Ok(());
            }
            other => return Err(fail(format!("unknown context-migrate argument: {other}"))),
        }
    }
    let bundle_paths = if bundles.is_empty() {
        return Err(fail("context-migrate requires --bundle"));
    } else {
        bundles
    };
    let target_path = target.ok_or_else(|| fail("context-migrate requires --target"))?;
    let sources: Vec<_> = bundle_paths
        .iter()
        .map(trit_host::SessionMigrationBundle::load_from)
        .collect::<Result<_, _>>()?;
    let target = trit_host::MigrationTarget::load_from(&target_path)?;
    let policy = match policy_path.as_ref() {
        Some(path) => {
            let text = std::fs::read_to_string(path).map_err(|error| {
                fail(format!("read migration policy {}: {error}", path.display()))
            })?;
            serde_json::from_str::<trit_host::MigrationPolicy>(&text)
                .map_err(|error| fail(format!("parse migration policy: {error}")))?
        }
        None => trit_host::MigrationPolicy::default(),
    };
    if graph || sources.len() > 1 {
        let graph = trit_host::plan_task_graph(&sources, &target, &policy);
        if let Some(path) = out.as_ref() {
            graph.save_to(path)?;
            eprintln!("task graph migration: {}", path.display());
        }
        if json {
            println!("{}", serde_json::to_string_pretty(&graph)?);
        } else {
            println!("tasks: {}", graph.tasks.len());
            for task in &graph.tasks {
                println!(
                    "{}: imported={:?} replaced={:?} rejected={:?}",
                    task.session_id,
                    task.plan.report.imported,
                    task.plan.report.replaced,
                    task.plan.report.rejected
                );
            }
        }
        return Ok(());
    }
    let source = &sources[0];
    let plan = trit_host::plan_migration(source, &target, &policy);
    if let Some(path) = out.as_ref() {
        plan.save_to(path)?;
        eprintln!("context migration plan: {}", path.display());
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&plan)?);
    } else {
        println!("session: {}", source.session_id);
        println!("imported: {:?}", plan.report.imported);
        println!("replaced: {:?}", plan.report.replaced);
        println!("kept_target: {:?}", plan.report.kept_target);
        println!("rejected: {:?}", plan.report.rejected);
        println!("migrated_hooks: {:?}", plan.report.migrated_hooks);
        println!("projection_epoch: {:?}", plan.report.projection_epoch);
    }
    Ok(())
}

fn run_models(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut json = false;
    let mut query: Option<String> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--json" => json = true,
            "--provider" | "--match" => {
                query = Some(next(&mut args, "--provider")?);
            }
            other => return Err(fail(format!("unknown models argument: {other}"))),
        }
    }
    let specs: Vec<&trit_host::ModelSpec> = match query.as_deref() {
        Some(query) => vec![trit_host::find_model(query).map_err(|error| fail(error.to_string()))?],
        None => trit_host::model_catalog().iter().collect(),
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&specs)?);
        return Ok(());
    }
    println!("id\tprovider\tprotocol\tmodel_env\trequires");
    for spec in specs {
        let requires = if spec.requires.is_empty() {
            "-".to_owned()
        } else {
            spec.requires.join("+")
        };
        println!(
            "{}\t{}\t{}\t{}\t{}",
            spec.id, spec.provider, spec.protocol, spec.model_env, requires
        );
    }
    Ok(())
}

/// 用法：`tools [--mcp-config <json>] [--compact]`：
/// 列出内置工具；给了 MCP 配置时启动服务器并列出外部工具。
fn run_tools(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut mcp_config: Option<PathBuf> = None;
    let mut compact = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--mcp-config" => mcp_config = Some(PathBuf::from(next(&mut args, "--mcp-config")?)),
            "--compact" => compact = true,
            other => return Err(fail(format!("unknown tools argument: {other}"))),
        }
    }
    let builtin = default_tools();
    let mut report = serde_json::json!({
        "builtin": builtin
            .iter()
            .map(|tool| serde_json::json!({
                "name": tool.name,
                "description": tool.description,
                "read_only": tool.read_only,
            }))
            .collect::<Vec<_>>(),
    });
    if let Some(path) = mcp_config {
        let text = std::fs::read_to_string(&path)?;
        let config: trit_host::SupervisorConfig = serde_json::from_str(&text)?;
        let runtime =
            trit_host::SupervisorRuntime::start(&config, trit_host::RecoveryContext::default())
                .map_err(|error| fail(format!("start MCP runtime: {error}")))?;
        let routes: Vec<_> = runtime
            .tool_client()
            .routes()
            .into_iter()
            .map(|route| {
                serde_json::json!({
                    "exposed_name": route.exposed_name,
                    "server": route.server,
                    "tool": route.tool,
                    "description": route.description,
                    "declared_read_only": route.declared_read_only,
                })
            })
            .collect();
        report["mcp"] = serde_json::Value::Array(routes);
    }
    let text = if compact {
        serde_json::to_string(&report)?
    } else {
        serde_json::to_string_pretty(&report)?
    };
    println!("{text}");
    Ok(())
}

/// 用法：`settings [--root <dir>] [--get KEY] [--set KEY=VALUE] [--compact]`：
/// 读写 `<root>/.agent/settings.json`；键与 `docs/FRONTEND-CONTRACT.md` 第 10 节一致。
fn run_settings(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut root = PathBuf::from(".");
    let mut get: Option<String> = None;
    let mut set: Option<String> = None;
    let mut compact = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => root = PathBuf::from(next(&mut args, "--root")?),
            "--get" => get = Some(next(&mut args, "--get")?),
            "--set" => set = Some(next(&mut args, "--set")?),
            "--compact" => compact = true,
            other => return Err(fail(format!("settings 未知参数：{other}"))),
        }
    }
    let mut settings = trit_host::settings::load(&root)?;
    if let Some(pair) = set {
        let (key, value) = pair
            .split_once('=')
            .ok_or_else(|| fail("--set 需要 KEY=VALUE"))?;
        trit_host::settings::set(&mut settings, key, value).map_err(fail)?;
        trit_host::settings::save(&root, &settings)?;
    }
    let output = match get {
        Some(key) => trit_host::settings::get(&settings, &key).map_err(fail)?,
        None => serde_json::to_value(&settings)?,
    };
    let text = if compact {
        serde_json::to_string(&output)?
    } else {
        serde_json::to_string_pretty(&output)?
    };
    println!("{text}");
    Ok(())
}

/// 用法：`diagnostics --workspace <dir> [--session <jsonl>] [--db <path>]`：
/// 只读静态诊断。默认不启动 MCP / gateway / 子进程，也不创建目录或账本；
/// 显式传 `--live-mcp <program>` 才拉起一个 stdio MCP server 做启动探测。
fn run_diagnostics(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut workspace = PathBuf::from(".");
    let mut session = None;
    let mut db = None;
    let mut live_program: Option<String> = None;
    let mut live_args: Vec<String> = Vec::new();
    let mut live_wait_ms = 1_500u64;
    let mut live_max_stderr = 40usize;
    let mut skills_dir: Option<PathBuf> = None;
    let mut hooks_path: Option<PathBuf> = None;
    let mut allow_hook_commands = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--workspace" => workspace = PathBuf::from(next(&mut args, "--workspace")?),
            "--session" => session = Some(PathBuf::from(next(&mut args, "--session")?)),
            "--db" => db = Some(PathBuf::from(next(&mut args, "--db")?)),
            "--skills-dir" => skills_dir = Some(PathBuf::from(next(&mut args, "--skills-dir")?)),
            "--hooks" => hooks_path = Some(PathBuf::from(next(&mut args, "--hooks")?)),
            "--allow-hook-commands" => allow_hook_commands = true,
            "--live-mcp" => live_program = Some(next(&mut args, "--live-mcp")?),
            "--live-mcp-arg" => live_args.push(next(&mut args, "--live-mcp-arg")?),
            "--live-wait-ms" => {
                live_wait_ms = next(&mut args, "--live-wait-ms")?
                    .parse()
                    .map_err(|error| fail(format!("--live-wait-ms 取值无效：{error}")))?;
            }
            "--live-max-stderr" => {
                live_max_stderr = next(&mut args, "--live-max-stderr")?
                    .parse()
                    .map_err(|error| fail(format!("bad --live-max-stderr: {error}")))?;
            }
            other => return Err(fail(format!("unknown diagnostics argument: {other}"))),
        }
    }
    if live_program.is_none() && (!live_args.is_empty() || live_wait_ms != 1_500) {
        return Err(fail(
            "--live-mcp-arg/--live-wait-ms require --live-mcp <program>".to_owned(),
        ));
    }
    if let Some(program) = live_program.as_deref() {
        // 显式提示：这一步会真实执行给定程序，而不是只读静态检查。
        eprintln!(
            "warning: --live-mcp executes {program:?} inside {} for up to {live_wait_ms} ms; only pass trusted programs",
            workspace.display()
        );
    }
    let live = live_program.map(|program| {
        let mut probe = trit_host::LiveMcpProbe::new(program)
            .with_wait_millis(live_wait_ms)
            .with_max_stderr_lines(live_max_stderr);
        for arg in live_args.drain(..) {
            probe = probe.with_arg(arg);
        }
        probe
    });
    let skills = skills_dir
        .map(|dir| trit_host::discover_skills_with(&dir, &trit_host::SkillScanOptions::default()));
    let hooks = hooks_path
        .as_ref()
        .map(|path| load_hook_registry(path, allow_hook_commands))
        .transpose()?;
    let report = trit_host::diagnose(&trit_host::DiagnosticsOptions {
        workspace: &workspace,
        session: session.as_deref(),
        projection: db.as_deref(),
        live: live.as_ref(),
        skills: skills.as_ref(),
        hooks: hooks.as_ref(),
    })?;
    println!(
        "{}",
        serde_json::to_string_pretty(&report).map_err(|error| fail(error.to_string()))?
    );
    Ok(())
}

/// `appcontainer-run --workspace <dir> -- <program> [args...]`：在 Windows
/// AppContainer 内运行命令，并把退出码原样返回；失败不回落。
fn run_appcontainer(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut workspace = PathBuf::from(".");
    let mut command: Vec<String> = Vec::new();
    let mut after_separator = false;
    while let Some(arg) = args.next() {
        if after_separator {
            command.push(arg);
            continue;
        }
        match arg.as_str() {
            "--workspace" => workspace = PathBuf::from(next(&mut args, "--workspace")?),
            "--" => after_separator = true,
            other => return Err(fail(format!("unknown appcontainer-run argument: {other}"))),
        }
    }
    if command.is_empty() {
        return Err(fail("appcontainer-run requires a command after --"));
    }
    #[cfg(windows)]
    {
        let code = match trit_host::appcontainer::run(&workspace, &command[0], &command[1..]) {
            Ok(code) => code,
            Err(error) => return Err(fail(error)),
        };
        std::process::exit(code);
    }
    #[cfg(not(windows))]
    {
        let _ = (workspace, command);
        Err(fail("appcontainer-run is Windows only"))
    }
}

/// `appcontainer-prune --workspace <dir>`：删除本 workspace 记录过的 AppContainer profile。
fn run_appcontainer_prune(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut workspace = PathBuf::from(".");
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--workspace" => workspace = PathBuf::from(next(&mut args, "--workspace")?),
            other => {
                return Err(fail(format!(
                    "unknown appcontainer-prune argument: {other}"
                )));
            }
        }
    }
    #[cfg(windows)]
    {
        let removed = match trit_host::appcontainer::prune(&workspace) {
            Ok(removed) => removed,
            Err(error) => return Err(fail(error)),
        };
        println!("pruned {removed} AppContainer profile(s)");
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = workspace;
        Err(fail("appcontainer-prune is Windows only"))
    }
}

/// 回滚 in-doubt 写操作；有租约记录时先拿到同一把锁。
///
/// `owned` 是当前进程已持有的租约：它覆盖的锁不必重复获取。仍被其他活进程
/// 占着的操作不会回滚，而是进入 `blocked`，由调用方决定退出或中止启动。
fn rollback_in_doubt(
    journal: &mut MutationJournal,
    workspace: &Path,
    records: &[trit_host::JournalRecord],
    owned: Option<&OperationLease>,
) -> Result<(Vec<trit_host::RollbackOutcome>, Vec<serde_json::Value>), Box<dyn Error>> {
    trit_host::journal::rollback_in_doubt(journal, workspace, records, owned)
        .map_err(|error| fail(error.to_string()))
}

/// 用法：`skills --dir <path> [--max-depth N] [--max-prompt-chars N] [--json] [--match <text>] [--strict]`：
/// 扫描目录树里的 `SKILL.md`，输出技能清单与 shadowed / disabled / 解析失败诊断。
/// 本命令只读，不授予工具、不执行技能。
fn run_skills(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut dir = PathBuf::from(".");
    let mut options = trit_host::SkillScanOptions::default();
    let mut json = false;
    let mut match_text: Option<String> = None;
    let mut strict = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dir" => dir = PathBuf::from(next(&mut args, "--dir")?),
            "--max-depth" => {
                options.max_depth = next(&mut args, "--max-depth")?
                    .parse()
                    .map_err(|error| fail(format!("--max-depth 取值无效：{error}")))?;
            }
            "--max-prompt-chars" => {
                options.max_prompt_chars = next(&mut args, "--max-prompt-chars")?
                    .parse()
                    .map_err(|error| fail(format!("bad --max-prompt-chars: {error}")))?;
            }
            "--json" => json = true,
            "--match" => match_text = Some(next(&mut args, "--match")?),
            "--strict" => strict = true,
            other => return Err(fail(format!("unknown skills argument: {other}"))),
        }
    }
    if options.max_prompt_chars == 0 {
        return Err(fail("--max-prompt-chars must be at least 1".to_owned()));
    }

    let scan = trit_host::discover_skills_with(&dir, &options);
    let matches: Vec<String> = match_text
        .as_deref()
        .map(|text| {
            scan.index
                .match_input(text)
                .into_iter()
                .map(|skill| skill.name.clone())
                .collect()
        })
        .unwrap_or_default();

    if json {
        let skills: Vec<_> = scan
            .sources
            .iter()
            .map(|source| {
                serde_json::json!({
                    "name": source.spec.name,
                    "description": source.spec.description,
                    "triggers": source.spec.triggers,
                    "tools": source.spec.tools,
                    "read_only": source.spec.read_only,
                    "path": source.path,
                    "prompt_chars": source.spec.prompt.chars().count(),
                    "prompt_truncated": source.prompt_truncated,
                })
            })
            .collect();
        let report = serde_json::json!({
            "root": scan.root,
            "options": {
                "max_depth": options.max_depth,
                "max_prompt_chars": options.max_prompt_chars,
            },
            "count": skills.len(),
            "skills": skills,
            "matches": matches,
            "shadowed": scan.shadowed,
            "disabled": scan.disabled,
            "errors": scan.errors,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|error| fail(error.to_string()))?
        );
    } else {
        println!(
            "root: {} (max depth {}, prompt limit {})",
            scan.root.display(),
            options.max_depth,
            options.max_prompt_chars
        );
        println!("skills: {}", scan.sources.len());
        for source in &scan.sources {
            let triggers = if source.spec.triggers.is_empty() {
                "-".to_owned()
            } else {
                source.spec.triggers.join(",")
            };
            let flags = if source.spec.read_only {
                "read-only"
            } else {
                "read-write"
            };
            println!(
                "  {}\ttriggers={triggers}\t{flags}\t{}\t{} chars{}",
                source.spec.name,
                source.path.display(),
                source.spec.prompt.chars().count(),
                if source.prompt_truncated {
                    " (truncated)"
                } else {
                    ""
                }
            );
        }
        if let Some(text) = &match_text {
            if matches.is_empty() {
                println!("匹配 {text:?}：无");
            } else {
                println!("match {text:?}: {}", matches.join(", "));
            }
        }
        if !scan.shadowed.is_empty() {
            println!("shadowed: {}", scan.shadowed.len());
            for shadow in &scan.shadowed {
                println!(
                    "  {}\tkept={}\tignored={}",
                    shadow.name,
                    shadow.kept.display(),
                    shadow.ignored.display()
                );
            }
        }
        if !scan.disabled.is_empty() {
            println!("disabled: {}", scan.disabled.len());
            for disabled in &scan.disabled {
                println!(
                    "  {}\t{}\t{}",
                    disabled.name,
                    disabled.path.display(),
                    disabled.reason
                );
            }
        }
        if !scan.errors.is_empty() {
            println!("errors: {}", scan.errors.len());
            for error in &scan.errors {
                println!("  {}\t{}", error.path.display(), error.message);
            }
        }
    }

    if strict && scan.has_diagnostics() {
        std::process::exit(1);
    }
    Ok(())
}

/// 用法：`serve --workspace <dir> [--bind <addr>] [--token <t>] [--origin <url>]...
/// [--libraries <json>] [--no-store] [--max-connections N] [--chat-limit N]
/// [--machines <json>] [--agent-cache-ms N] [--once] [--allow-unauthenticated]`：以上开关均可选。
/// 起会话库 HTTP/SSE 服务；默认落盘 `<workspace>/.agent/session-library`。
fn run_serve(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut workspace = PathBuf::from(".");
    let mut bind: Option<String> = None;
    let mut token: Option<String> = None;
    let mut origins: Vec<String> = Vec::new();
    let mut libraries_path: Option<PathBuf> = None;
    let mut no_store = false;
    let mut once = false;
    let mut allow_unauthenticated = false;
    let mut max_connections: Option<usize> = None;
    let mut chat_limit: Option<usize> = None;
    let mut machines_path: Option<PathBuf> = None;
    let mut agent_cache_ms: Option<u64> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--workspace" => workspace = PathBuf::from(next(&mut args, "--workspace")?),
            "--bind" => bind = Some(next(&mut args, "--bind")?),
            "--token" => token = Some(next(&mut args, "--token")?),
            "--allow-unauthenticated" => allow_unauthenticated = true,
            "--origin" => origins.push(next(&mut args, "--origin")?),
            "--libraries" => libraries_path = Some(PathBuf::from(next(&mut args, "--libraries")?)),
            "--no-store" => no_store = true,
            "--once" => once = true,
            "--max-connections" => {
                max_connections = Some(
                    next(&mut args, "--max-connections")?
                        .parse()
                        .map_err(|error| fail(format!("--max-connections 取值无效：{error}")))?,
                );
            }
            "--chat-limit" => {
                chat_limit = Some(
                    next(&mut args, "--chat-limit")?
                        .parse()
                        .map_err(|error| fail(format!("--chat-limit 取值无效：{error}")))?,
                );
            }
            "--machines" => machines_path = Some(PathBuf::from(next(&mut args, "--machines")?)),
            "--agent-cache-ms" => {
                agent_cache_ms = Some(next(&mut args, "--agent-cache-ms")?.parse()?)
            }
            other => return Err(fail(format!("serve 未知参数：{other}"))),
        }
    }

    let bind: std::net::SocketAddr = bind
        .unwrap_or_else(|| "127.0.0.1:8787".to_owned())
        .parse()
        .map_err(|error| fail(format!("--bind 取值无效：{error}")))?;

    let mut libraries = Vec::new();
    if let Some(path) = libraries_path {
        let text = std::fs::read_to_string(&path)
            .map_err(|error| fail(format!("read {}: {error}", path.display())))?;
        libraries = serde_json::from_str::<Vec<trit_host::LibraryRef>>(&text)
            .map_err(|error| fail(format!("parse {}: {error}", path.display())))?;
        let mut ids = std::collections::BTreeSet::new();
        for library in &libraries {
            if library.id.trim().is_empty() {
                return Err(fail("library id is blank".to_owned()));
            }
            if !ids.insert(library.id.clone()) {
                return Err(fail(format!("duplicate library {}", library.id)));
            }
        }
    }
    let agent_machines = match machines_path {
        Some(path) => {
            let text = std::fs::read_to_string(&path)
                .map_err(|error| fail(format!("read {}: {error}", path.display())))?;
            let machines: Vec<trit_host::RemoteMachine> = serde_json::from_str(&text)
                .map_err(|error| fail(format!("parse {}: {error}", path.display())))?;
            trit_host::MachineDirectory::new(machines.clone())
                .map_err(|error| fail(format!("serve --machines 失败：{error}")))?;
            Some(machines)
        }
        None => None,
    };
    let library_count = libraries.len();
    let resolver =
        Arc::new(move |id: &str| libraries.iter().find(|library| library.id == id).cloned());

    // token 只来自显式参数或环境变量；工作区内容不参与。
    let token = token.or_else(|| {
        std::env::var("TRIT_SERVE_TOKEN")
            .ok()
            .filter(|value| !value.trim().is_empty())
    });
    let auth_enabled = token.is_some();
    let config = trit_host::ServeConfig {
        bind,
        auth_token: token,
        allowed_origins: origins,
        allow_unauthenticated,
    };
    let hub = Arc::new(Mutex::new(trit_host::SessionLibraryHub::new()));
    let mut server = trit_host::SessionApiServer::bind(config, hub, resolver)
        .map_err(|error| fail(format!("监听 {bind}：{error}")))?;
    if let Some(limit) = max_connections {
        server = server.with_max_connections(limit);
    }
    if let Some(limit) = chat_limit {
        server = server.with_chat_rate_limit(limit, std::time::Duration::from_secs(60));
    }
    if let Some(machines) = agent_machines {
        server = server.with_agent_machines(machines);
    }
    if let Some(ms) = agent_cache_ms {
        server = server.with_agent_cache_ttl(std::time::Duration::from_millis(ms));
    }

    let store = (!no_store).then(|| workspace.join(".agent").join("session-library"));
    let restored = match &store {
        Some(dir) => Some(
            server
                .enable_store(dir)
                .map_err(|error| fail(format!("load {}: {error}", dir.display())))?,
        ),
        None => None,
    };
    let addr = server
        .addr()
        .map_err(|error| fail(format!("read bound address: {error}")))?;

    println!("serving: http://{addr}");
    println!("workspace: {}", workspace.display());
    match (store, restored) {
        (Some(dir), Some(count)) => println!("store: {} (restored {count})", dir.display()),
        _ => println!("store: off"),
    }
    println!(
        "libraries: {library_count}; auth: {}",
        if auth_enabled { "bearer" } else { "none" }
    );
    println!(
        "路由：/api/session (POST)、/api/session/{{id}}、/api/chat、/v1/turn、/v1/events、/v1/session/status、/api/agents"
    );

    if once {
        server
            .serve_once()
            .map_err(|error| fail(format!("serve once 失败：{error}")))?;
    } else {
        server
            .serve_forever()
            .map_err(|error| fail(format!("serve: {error}")))?;
    }
    Ok(())
}

/// 从 JSON 数组加载 hook 配置；注册期校验失败即拒绝整个文件。
///
/// `allow_commands` 必须由宿主显式打开：`run:` 动作等于让配置文件决定本机执行什么。
fn load_hook_registry(
    file: &Path,
    allow_commands: bool,
) -> Result<trit_host::HookRegistry, Box<dyn Error>> {
    let text = std::fs::read_to_string(file)
        .map_err(|error| fail(format!("read {}: {error}", file.display())))?;
    let hooks: Vec<trit_host::HookSpec> = serde_json::from_str(&text)
        .map_err(|error| fail(format!("parse {}: {error}", file.display())))?;
    let mut registry = trit_host::HookRegistry::new();
    registry.allow_commands(allow_commands);
    for hook in hooks {
        registry
            .register(hook)
            .map_err(|error| fail(error.to_string()))?;
    }
    Ok(registry)
}

/// 从 JSON 数组加载自定义斜杠命令；注册期校验失败即拒绝整个文件。
fn load_command_registry(file: &Path) -> Result<trit_host::CommandRegistry, Box<dyn Error>> {
    let text = std::fs::read_to_string(file)
        .map_err(|error| fail(format!("read {}: {error}", file.display())))?;
    let commands: Vec<trit_host::CommandSpec> = serde_json::from_str(&text)
        .map_err(|error| fail(format!("parse {}: {error}", file.display())))?;
    let mut registry = trit_host::CommandRegistry::new();
    for command in commands {
        registry
            .register(command)
            .map_err(|error| fail(error.to_string()))?;
    }
    Ok(registry)
}

/// 从目录加载自定义斜杠命令；只认顶层 `*.json`，一个文件一条 [`trit_host::CommandSpec`]。
///
/// 目录内容按不可信输入处理：子目录与点条目跳过，其余常规文件不是 `.json` 就整份拒绝
/// （多一个文件不等于少一条命令，静默忽略会让「目录里有命令」和「注册表里有命令」脱节），
/// 文件名必须等于命令名、空目录、读不到、解析失败一律失败关闭。
fn load_command_registry_from_dir(
    dir: &Path,
) -> Result<trit_host::CommandRegistry, Box<dyn Error>> {
    let entries = std::fs::read_dir(dir)
        .map_err(|error| fail(format!("读目录 {}: {error}", dir.display())))?;
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| fail(format!("读目录 {}: {error}", dir.display())))?;
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|error| fail(format!("stat {}: {error}", path.display())))?;
        if kind.is_dir() {
            continue;
        }
        if !kind.is_file() {
            return Err(fail(format!(
                "commands 目录只接受常规文件：{}",
                path.display()
            )));
        }
        if path.extension().and_then(std::ffi::OsStr::to_str) != Some("json") {
            return Err(fail(format!(
                "commands 目录只接受 *.json，发现 {}",
                path.display()
            )));
        }
        paths.push(path);
    }
    paths.sort();
    if paths.is_empty() {
        return Err(fail(format!(
            "commands 目录 {} 里没有 *.json",
            dir.display()
        )));
    }
    let mut registry = trit_host::CommandRegistry::new();
    for path in paths {
        let text = std::fs::read_to_string(&path)
            .map_err(|error| fail(format!("read {}: {error}", path.display())))?;
        let command: trit_host::CommandSpec = serde_json::from_str(&text)
            .map_err(|error| fail(format!("parse {}: {error}", path.display())))?;
        let stem = path
            .file_stem()
            .and_then(std::ffi::OsStr::to_str)
            .unwrap_or_default();
        if command.name != stem {
            return Err(fail(format!(
                "{} 里的命令名 {} 与文件名不一致",
                path.display(),
                command.name
            )));
        }
        registry
            .register(command)
            .map_err(|error| fail(error.to_string()))?;
    }
    Ok(registry)
}

/// 用法：`hooks --file <path> --event <event> [--tool <name>] [--json]`：
/// 从 JSON 数组加载 [`trit_host::HookSpec`]，注册并求值一次；deny 退出码 1。
fn run_hooks(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut file: Option<PathBuf> = None;
    let mut event: Option<trit_host::HookEvent> = None;
    let mut tool: Option<String> = None;
    let mut json = false;
    let mut allow_commands = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--file" => file = Some(PathBuf::from(next(&mut args, "--file")?)),
            "--event" => {
                let value = next(&mut args, "--event")?;
                event = Some(
                    trit_host::HookEvent::parse(&value).map_err(|error| fail(error.to_string()))?,
                );
            }
            "--tool" => tool = Some(next(&mut args, "--tool")?),
            "--allow-hook-commands" => allow_commands = true,
            "--json" => json = true,
            other => return Err(fail(format!("hooks 未知参数：{other}"))),
        }
    }
    let file = file.ok_or_else(|| fail("hooks 需要 --file <path>".to_owned()))?;
    let event = event.ok_or_else(|| fail("hooks 需要 --event <event>".to_owned()))?;

    let registry = load_hook_registry(&file, allow_commands)?;

    let execution = trit_host::HookExecutor::new(&registry)
        .run(event, tool.as_deref())
        .map_err(|error| fail(error.to_string()))?;

    // 声明式 deny 短路：已被拒的调用不再执行命令动作。
    let command_report = if execution.is_denied() {
        trit_host::HookCommandReport::default()
    } else {
        trit_host::run_command_hooks(&execution, event, trit_host::HOOK_COMMAND_TIMEOUT)?
    };
    let denial = execution
        .denial
        .clone()
        .or_else(|| command_report.denial.clone());
    let mut warnings = execution.warnings.clone();
    warnings.extend(command_report.warnings.iter().cloned());

    if json {
        let report = serde_json::json!({
            "file": file,
            "event": event.as_str(),
            "tool": tool,
            "ok": denial.is_none(),
            "matched": execution.matched,
            "warnings": warnings,
            "commands": execution.commands,
            "denial": denial,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|error| fail(error.to_string()))?
        );
    } else {
        println!("file: {}", file.display());
        match &tool {
            Some(tool) => println!("事件：{} tool={tool}", event.as_str()),
            None => println!("event: {}", event.as_str()),
        }
        println!("matched: {}", execution.matched.len());
        if !execution.matched.is_empty() {
            println!("  {}", execution.matched.join(", "));
        }
        for warning in &warnings {
            println!("warning: {warning}");
        }
        match &denial {
            Some(denial) => println!("decision: deny (hook {}: {})", denial.hook, denial.reason),
            None => println!("decision: allow"),
        }
    }

    if denial.is_some() {
        std::process::exit(1);
    }
    Ok(())
}

/// 用法：`commands (--file <path> | --dir <dir>) [--input "/name args..."] [--json]`：
/// 加载斜杠命令（`--file` 是一份 JSON 数组，`--dir` 是每文件一条命令的目录）；
/// 给了 `--input` 就展开成 prompt 文本，否则列出命令。解析/展开失败退出码 2。
fn run_commands(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut file: Option<PathBuf> = None;
    let mut dir: Option<PathBuf> = None;
    let mut input: Option<String> = None;
    let mut json = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--file" => file = Some(PathBuf::from(next(&mut args, "--file")?)),
            "--dir" => dir = Some(PathBuf::from(next(&mut args, "--dir")?)),
            "--input" => input = Some(next(&mut args, "--input")?),
            "--json" => json = true,
            other => return Err(fail(format!("commands 未知参数：{other}"))),
        }
    }
    let (registry, label, path) = match (file, dir) {
        (Some(_), Some(_)) => {
            return Err(fail("commands 的 --file 与 --dir 只能给一个".to_owned()));
        }
        (Some(path), None) => (load_command_registry(&path)?, "file", path),
        (None, Some(path)) => (load_command_registry_from_dir(&path)?, "dir", path),
        (None, None) => {
            return Err(fail(
                "commands 需要 --file <path> 或 --dir <dir>".to_owned(),
            ));
        }
    };

    if let Some(input) = input {
        let expanded = registry
            .expand(&input)
            .map_err(|error| fail(error.to_string()))?;
        if json {
            let mut report = serde_json::json!({});
            report[label] = serde_json::json!(path);
            report["input"] = serde_json::json!(input);
            report["prompt"] = serde_json::json!(expanded);
            println!(
                "{}",
                serde_json::to_string_pretty(&report).map_err(|error| fail(error.to_string()))?
            );
        } else {
            println!("{expanded}");
        }
        return Ok(());
    }

    let commands: Vec<&trit_host::CommandSpec> = registry.commands().collect();
    if json {
        let mut report = serde_json::json!({});
        report[label] = serde_json::json!(path);
        report["commands"] = serde_json::json!(commands);
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|error| fail(error.to_string()))?
        );
    } else {
        println!("{label}: {}", path.display());
        println!("commands: {}", commands.len());
        for command in commands {
            println!("  /{} {}", command.name, command.args.join(" "));
        }
    }
    Ok(())
}

/// 用法：`context-plan --file <transcript.json> [...]`：对一份转录做一次确定性窗口规划并出回执；
/// 压不动（`refused`）退出码 1，输入不合法退出码 2。不调模型、不写盘。
fn run_context_plan(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut file: Option<PathBuf> = None;
    let mut config = trit_host::WindowConfig::default();
    let mut prune = false;
    let mut json = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--file" => file = Some(PathBuf::from(next(&mut args, "--file")?)),
            "--window" => {
                config.window_tokens = parse_u64(&next(&mut args, "--window")?, "--window")?
            }
            "--auto-compact-at" => {
                config.auto_compact_at =
                    parse_u64(&next(&mut args, "--auto-compact-at")?, "--auto-compact-at")?
            }
            "--target" => {
                config.target_tokens = parse_u64(&next(&mut args, "--target")?, "--target")?
            }
            "--recent-keep" => {
                config.recent_keep =
                    parse_u64(&next(&mut args, "--recent-keep")?, "--recent-keep")? as usize
            }
            "--prune" => prune = true,
            "--summary-language" => {
                let value = next(&mut args, "--summary-language")?;
                config.summary_language = match value.as_str() {
                    "summary-zh" | "总结中文" => trit_host::SummaryLanguage::SummaryZh,
                    "all-en" | "全部英文" => trit_host::SummaryLanguage::AllEnglish,
                    "all-zh" | "全部中文" => trit_host::SummaryLanguage::AllChinese,
                    other => {
                        return Err(fail(format!(
                            "context-plan --summary-language 未知档位：{other}"
                        )));
                    }
                };
            }
            "--json" => json = true,
            other => return Err(fail(format!("context-plan 未知参数：{other}"))),
        }
    }
    let file = file.ok_or_else(|| fail("context-plan 需要 --file <path>".to_owned()))?;
    let text = std::fs::read_to_string(&file)
        .map_err(|error| fail(format!("read {}: {error}", file.display())))?;
    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|error| fail(format!("parse {}: {error}", file.display())))?;
    let messages_value = value
        .get("messages")
        .cloned()
        .unwrap_or_else(|| value.clone());
    let messages: Vec<trit_host::WindowMessage> = serde_json::from_value(messages_value)
        .map_err(|error| fail(format!("parse {}: {error}", file.display())))?;
    let plan = if prune {
        trit_host::plan_prune(&messages, &config)
    } else {
        trit_host::plan_summarize(&messages, &config)
    }
    .map_err(fail)?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&plan).map_err(|error| fail(error.to_string()))?
        );
    } else {
        println!("file: {}", file.display());
        println!("status: {:?}", plan.status);
        println!(
            "tokens: {} -> {} (saved {})",
            plan.before_tokens, plan.after_tokens, plan.saved_tokens
        );
        println!("anchors: {}", plan.anchors);
        println!("dropped: {}", plan.dropped.len());
        if let Some(error) = plan.error.as_ref() {
            println!("error: {error}");
        }
    }
    if plan.status == trit_host::PlanStatus::Refused {
        std::process::exit(1);
    }
    Ok(())
}

fn parse_u64(value: &str, flag: &str) -> Result<u64, Box<dyn Error>> {
    value
        .parse::<u64>()
        .map_err(|error| fail(format!("{flag} 取值无效：{error}")))
}

/// 用法：`memory --workspace <dir> [--file <path>] [--json] <add|update|remove|list|search|archive>`：
/// 读写 `.agent/memory/memory.json`；写命令原子替换主文件，更新/删除的旧值追加到
/// `memory.archive.jsonl`。`list` / `search` / `archive` 只读，不创建目录。
fn run_memory(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut workspace = PathBuf::from(".");
    let mut explicit_file: Option<PathBuf> = None;
    let mut json = false;
    let mut subcommand: Option<String> = None;
    let mut id: Option<String> = None;
    let mut text: Option<String> = None;
    let mut tags: Vec<String> = Vec::new();
    let mut sensitivity = Sensitivity::Public;
    let mut query: Option<String> = None;
    let mut limit = 5usize;
    let mut allow_secret = false;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--workspace" => workspace = PathBuf::from(next(&mut args, "--workspace")?),
            "--file" => explicit_file = Some(PathBuf::from(next(&mut args, "--file")?)),
            "--json" => json = true,
            "--id" => id = Some(next(&mut args, "--id")?),
            "--text" => text = Some(next(&mut args, "--text")?),
            "--tag" => tags.push(next(&mut args, "--tag")?),
            "--scope" => {
                let value = next(&mut args, "--scope")?;
                sensitivity = match value.as_str() {
                    "public" => Sensitivity::Public,
                    "internal" => Sensitivity::Internal,
                    "secret" => Sensitivity::Secret,
                    other => return Err(fail(format!("unknown --scope {other}"))),
                };
            }
            "--query" => query = Some(next(&mut args, "--query")?),
            "--limit" => {
                limit = next(&mut args, "--limit")?
                    .parse()
                    .map_err(|error| fail(format!("--limit 取值无效：{error}")))?;
            }
            "--allow-secret" => allow_secret = true,
            other if !other.starts_with("--") => {
                if subcommand.is_some() {
                    return Err(fail(format!("unexpected memory argument: {other}")));
                }
                subcommand = Some(other.to_owned());
            }
            other => return Err(fail(format!("memory 未知参数：{other}"))),
        }
    }

    let sub = subcommand.ok_or_else(|| fail("memory requires a subcommand".to_owned()))?;
    let path = explicit_file.unwrap_or_else(|| workspace.join(trit_host::MEMORY_PATH));

    match sub.as_str() {
        "add" | "update" | "put" => {
            let id = id.ok_or_else(|| fail("memory add 需要 --id".to_owned()))?;
            let text = text.ok_or_else(|| fail("memory add 需要 --text".to_owned()))?;
            let mut file =
                trit_host::MemoryFile::load(&path).map_err(|error| fail(error.to_string()))?;
            if sub == "add" && file.get(&id).is_some() {
                return Err(fail(format!("memory {id} already exists; use update")));
            }
            if sub == "update" && file.get(&id).is_none() {
                return Err(fail(format!("memory {id} does not exist; use add")));
            }
            let revision = file
                .put(trit_host::MemoryEntry {
                    id: id.clone(),
                    text,
                    tags,
                    sensitivity,
                })
                .map_err(|error| fail(error.to_string()))?;
            file.save().map_err(|error| fail(error.to_string()))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": true,
                        "id": id,
                        "revision": revision,
                        "path": path,
                    }))
                    .map_err(|error| fail(error.to_string()))?
                );
            } else {
                println!(
                    "{} memory {id} (revision {revision}) at {}",
                    if sub == "add" { "added" } else { "updated" },
                    path.display()
                );
            }
            Ok(())
        }
        "remove" | "rm" => {
            let id = id.ok_or_else(|| fail("memory remove requires --id".to_owned()))?;
            let mut file =
                trit_host::MemoryFile::load(&path).map_err(|error| fail(error.to_string()))?;
            let revision = file.remove(&id).map_err(|error| fail(error.to_string()))?;
            if let Some(revision) = revision {
                file.save().map_err(|error| fail(error.to_string()))?;
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "ok": true,
                            "id": id,
                            "removed": true,
                            "revision": revision,
                            "path": path,
                        }))
                        .map_err(|error| fail(error.to_string()))?
                    );
                } else {
                    println!("removed memory {id} (revision {revision})");
                }
            } else if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": true,
                        "id": id,
                        "removed": false,
                        "path": path,
                    }))
                    .map_err(|error| fail(error.to_string()))?
                );
            } else {
                println!("memory {id} not found");
            }
            Ok(())
        }
        "list" | "ls" => {
            let file =
                trit_host::MemoryFile::load(&path).map_err(|error| fail(error.to_string()))?;
            // secret 条目默认不给正文：list 的输出会进 CI 日志与远程回包，
            // 与 search 侧同一口径，必须显式 --allow-secret 才显示全文。
            let entries: Vec<&trit_host::MemoryEntry> = file
                .iter()
                .filter(|entry| allow_secret || entry.sensitivity != Sensitivity::Secret)
                .collect();
            let hidden = file.len() - entries.len();
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "path": path,
                        "revision": file.revision(),
                        "allow_secret": allow_secret,
                        "hidden_secret": hidden,
                        "entries": entries,
                    }))
                    .map_err(|error| fail(error.to_string()))?
                );
            } else {
                if file.is_empty() {
                    println!("memory is empty ({})", path.display());
                }
                for entry in entries {
                    let tags = if entry.tags.is_empty() {
                        String::new()
                    } else {
                        format!(" [{}]", entry.tags.join(","))
                    };
                    println!(
                        "{}\t{:?}\t{}{tags}",
                        entry.id, entry.sensitivity, entry.text
                    );
                }
                if hidden > 0 {
                    println!("已隐藏 {hidden} 条 secret 条目；加 --allow-secret 显示正文");
                }
            }
            Ok(())
        }
        "search" => {
            let query = query.ok_or_else(|| fail("memory search requires --query".to_owned()))?;
            let file =
                trit_host::MemoryFile::load(&path).map_err(|error| fail(error.to_string()))?;
            let hits = file.search(&query, limit, allow_secret);
            if json {
                let hits: Vec<_> = hits
                    .iter()
                    .map(|hit| {
                        serde_json::json!({
                            "score": hit.score,
                            "entry": hit.entry,
                        })
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "query": query,
                        "limit": limit,
                        "allow_secret": allow_secret,
                        "hits": hits,
                    }))
                    .map_err(|error| fail(error.to_string()))?
                );
            } else if hits.is_empty() {
                println!("no memory matched {query:?}");
            } else {
                for hit in hits {
                    println!("{:.3}\t{}\t{}", hit.score, hit.entry.id, hit.entry.text);
                }
            }
            Ok(())
        }
        "archive" => {
            let file =
                trit_host::MemoryFile::load(&path).map_err(|error| fail(error.to_string()))?;
            let lines = file
                .archive_len()
                .map_err(|error| fail(error.to_string()))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "archive": file.archive_path(),
                        "lines": lines,
                        "revision": file.revision(),
                    }))
                    .map_err(|error| fail(error.to_string()))?
                );
            } else {
                println!("{} ({lines} lines)", file.archive_path().display());
            }
            Ok(())
        }
        other => Err(fail(format!(
            "unknown memory subcommand: {other} (expected add|update|remove|list|search|archive)"
        ))),
    }
}

/// `journal-status --workspace <dir>`：只读输出 mutation journal 对账结果。
///
/// 退出码：`0` 没有未闭合写，`1` 有 `in_doubt`，`2` 参数/读取错误。
fn run_journal_status(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut workspace = PathBuf::from(".");
    let mut rollback = false;
    let mut prune = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--workspace" => workspace = PathBuf::from(next(&mut args, "--workspace")?),
            "--rollback" => rollback = true,
            "--prune" => prune = true,
            other => return Err(fail(format!("unknown journal-status argument: {other}"))),
        }
    }
    let path = workspace.join(trit_host::JOURNAL_PATH);
    if !path.is_file() {
        // 没有账本时输出空报告，且不创建 `.agent/`（只读命令不产生副作用）。
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "report": trit_host::JournalReport::default(),
                "rollbacks": [],
                "blocked": [],
                "prune": if prune {
                    Some(serde_json::json!({"removed": 0, "kept": 0, "failures": []}))
                } else {
                    None
                },
            }))
            .map_err(|error| fail(error.to_string()))?
        );
        return Ok(());
    }
    let mut journal = MutationJournal::open(&workspace).map_err(|error| fail(error.to_string()))?;
    let report = journal.report().map_err(|error| fail(error.to_string()))?;
    let (rollbacks, blocked) = if rollback {
        rollback_in_doubt(&mut journal, &workspace, &report.in_doubt, None)?
    } else {
        (Vec::new(), Vec::new())
    };
    let after = if rollbacks.is_empty() {
        report
    } else {
        journal.report().map_err(|error| fail(error.to_string()))?
    };
    let prune_report = if prune {
        Some(
            journal
                .prune_backups()
                .map_err(|error| fail(error.to_string()))?,
        )
    } else {
        None
    };
    let value = serde_json::json!({
        "report": after,
        "rollbacks": rollbacks,
        "blocked": blocked,
        "prune": prune_report,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&value).map_err(|error| fail(error.to_string()))?
    );
    if after.has_in_doubt() || rollbacks.iter().any(|outcome| !outcome.ok()) || !blocked.is_empty()
    {
        std::process::exit(1);
    }
    if value["prune"]["failures"]
        .as_array()
        .is_some_and(|failures| !failures.is_empty())
    {
        std::process::exit(2);
    }
    Ok(())
}

/// 用法：`rewind-status --checkpoint-dir <dir> [--recover --workspace <root>]`：
/// 默认只读检查回退 journal；加 `--recover` 则按 pre-rewind 备份恢复半写工作区，
/// 恢复后仍有未闭合操作时退出 1。
fn run_rewind_status(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut checkpoint_dir: Option<PathBuf> = None;
    let mut workspace: Option<PathBuf> = None;
    let mut backend = "files".to_owned();
    let mut recover = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--checkpoint-dir" => {
                checkpoint_dir = Some(PathBuf::from(next(&mut args, "--checkpoint-dir")?));
            }
            "--checkpoint-backend" => {
                backend = next(&mut args, "--checkpoint-backend")?;
                if backend != "files" && backend != "git" {
                    return Err(fail(format!(
                        "unknown rewind-status backend: {backend} (expected files or git)"
                    )));
                }
            }
            "--workspace" => {
                workspace = Some(PathBuf::from(next(&mut args, "--workspace")?));
            }
            "--recover" => recover = true,
            other => return Err(fail(format!("unknown rewind-status argument: {other}"))),
        }
    }
    let dir = checkpoint_dir.ok_or_else(|| fail("rewind-status requires --checkpoint-dir"))?;
    let workspace = match workspace {
        Some(path) => path,
        None if backend == "git" => {
            return Err(fail(
                "rewind-status --checkpoint-backend git requires --workspace",
            ));
        }
        None if recover => {
            return Err(fail("rewind-status --recover requires --workspace"));
        }
        None => PathBuf::from("."),
    };
    if backend == "git" {
        let store = GitCheckpointStore::open(dir, workspace)?;
        if recover {
            let recovery = store.recover_rewind()?;
            let status = store.rewind_status()?;
            let payload = serde_json::json!({ "recovery": recovery, "status": status });
            println!(
                "{}",
                serde_json::to_string_pretty(&payload).map_err(|error| fail(error.to_string()))?
            );
            if status.has_in_doubt() {
                std::process::exit(1);
            }
            return Ok(());
        }
        let report = store.rewind_status()?;
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|error| fail(error.to_string()))?
        );
        if report.has_in_doubt() {
            std::process::exit(1);
        }
        return Ok(());
    }
    let store = CheckpointStore::open(dir)?;
    if recover {
        let recovery = store.recover_rewind(&workspace)?;
        let status = store.rewind_status()?;
        let payload = serde_json::json!({ "recovery": recovery, "status": status });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).map_err(|error| fail(error.to_string()))?
        );
        if status.has_in_doubt() {
            std::process::exit(1);
        }
        return Ok(());
    }
    let report = store.rewind_status()?;
    println!(
        "{}",
        serde_json::to_string_pretty(&report).map_err(|error| fail(error.to_string()))?
    );
    if report.has_in_doubt() {
        std::process::exit(1);
    }
    Ok(())
}

fn run_rewind(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut session = None;
    let mut checkpoint_dir = None;
    let mut checkpoint_backend = "files".to_owned();
    let mut workspace = PathBuf::from(".");
    let mut turn = None;
    let mut scope = "both".to_owned();
    let mut allow_unrewindable = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--session" => session = Some(PathBuf::from(next(&mut args, "--session")?)),
            "--checkpoint-dir" => {
                checkpoint_dir = Some(PathBuf::from(next(&mut args, "--checkpoint-dir")?));
            }
            "--checkpoint-backend" => checkpoint_backend = next(&mut args, "--checkpoint-backend")?,
            "--workspace" => workspace = PathBuf::from(next(&mut args, "--workspace")?),
            "--turn" => {
                turn = Some(
                    next(&mut args, "--turn")?
                        .parse()
                        .map_err(|error| fail(format!("--turn 取值无效：{error}")))?,
                );
            }
            "--scope" => scope = next(&mut args, "--scope")?,
            "--allow-unrewindable" => allow_unrewindable = true,
            "--help" | "-h" => {
                usage();
                return Ok(());
            }
            other => return Err(fail(format!("未知参数：{other}"))),
        }
    }
    let scope = match scope.as_str() {
        "code" => RewindScope::Code,
        "conversation" => RewindScope::Conversation,
        "both" => RewindScope::Both,
        other => return Err(fail(format!("--scope 取值无效：{other}"))),
    };
    let session = session.ok_or_else(|| fail("rewind requires --session"))?;
    let checkpoint_dir = checkpoint_dir.ok_or_else(|| fail("rewind requires --checkpoint-dir"))?;
    let turn = turn.ok_or_else(|| fail("rewind requires --turn"))?;
    let report = match checkpoint_backend.as_str() {
        "git" => rewind_session_git_with_policy(
            &session,
            &checkpoint_dir,
            &workspace,
            turn,
            scope,
            allow_unrewindable,
        )?,
        "files" => rewind_session_with_policy(
            &session,
            &checkpoint_dir,
            &workspace,
            turn,
            scope,
            allow_unrewindable,
        )?,
        other => return Err(fail(format!("bad --checkpoint-backend: {other}"))),
    };
    println!(
        "{}",
        serde_json::to_string_pretty(&report).map_err(|error| fail(error.to_string()))?
    );
    Ok(())
}

/// `subagent-echo`：测试/演示用子 agent。读一个请求帧，回一个响应帧。
///
/// 选项：`--fail` 回 Failed；`--silent` 不回响应直接退出；`--sleep-ms N` 延迟
/// N 毫秒；`--task <id>` 用指定任务 ID 回显（用于构造引用不匹配）；
/// `--output-bytes N` 读完请求帧后不回应，直接写 N 个原始字节，用于验证宿主的
/// 有界读。
fn run_subagent_echo(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut fail_mode = false;
    let mut silent = false;
    let mut sleep_ms = 0u64;
    let mut task_override: Option<String> = None;
    let mut output_bytes = 0usize;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--fail" => fail_mode = true,
            "--silent" => silent = true,
            "--sleep-ms" => sleep_ms = next(&mut args, "--sleep-ms")?.parse()?,
            "--task" => task_override = Some(next(&mut args, "--task")?),
            "--output-bytes" => output_bytes = next(&mut args, "--output-bytes")?.parse()?,
            other => return Err(fail(format!("subagent-echo 未知参数：{other}"))),
        }
    }
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input)?;
    let request: trit_orch::SubagentRequest =
        trit_orch::decode_frame(&mut input)?.ok_or_else(|| fail("subagent-echo：没有请求帧"))?;
    if output_bytes > 0 {
        let mut output = std::io::stdout().lock();
        let chunk = [b'x'; 1024];
        let mut remaining = output_bytes;
        while remaining > 0 {
            let take = remaining.min(chunk.len());
            output.write_all(&chunk[..take])?;
            remaining -= take;
        }
        output.flush()?;
        return Ok(());
    }
    if sleep_ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(sleep_ms));
    }
    if silent {
        return Ok(());
    }
    let status = if fail_mode {
        trit_orch::DelegationStatus::Failed {
            message: "scripted failure".into(),
        }
    } else {
        trit_orch::DelegationStatus::Completed
    };
    let response = trit_orch::SubagentResponse {
        task: task_override.unwrap_or_else(|| request.task.clone()),
        epoch: request.epoch,
        status,
        content: request.task.as_bytes().to_vec(),
        tokens: 1,
        model: trit_host::cost::model_from_env(),
        usage: None,
        dissent: None,
    };
    let frame = trit_orch::encode_frame(&response)?;
    std::io::stdout().write_all(&frame)?;
    Ok(())
}

/// 用法：`remote-echo [--bind <addr>] [--token <t>] [--once] [--fail] [--silent] [--sleep-ms N]`
/// `[--request-timeout-ms N] [--request-read-timeout-ms N] [--max-connections N] [--max-agents N] [--agent-state <path>] [--terminal-retention N] [--max-cache-bytes N]`
/// `[--cache-ttl-ms N]`（0 关闭按时间淘汰）
/// `[--ledger <url>] [--ledger-token <t>]`
/// `[--ledger-timeout-secs N] [--ledger-renew-ms N]`：
/// 远程端点的参考服务端。HTTP、帧与鉴权规则见 `trit_host::remote_serve`。
///
/// 启动后先向 stdout 打一行 `{"bind":"127.0.0.1:PORT"}`（含系统分配的端口），
/// 再开始 accept；`--once` 服务一个连接后退出，供端到端测试使用。
fn run_remote_echo(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut config = trit_host::RemoteServerConfig::new("127.0.0.1:0");
    let mut once = false;
    let mut ledger_url: Option<String> = None;
    let mut ledger_token: Option<String> = None;
    let mut ledger_timeout_secs = 30u64;
    let mut ledger_renew_ms: Option<u64> = None;
    let mut request_timeout_ms: Option<u64> = None;
    let mut request_read_timeout_ms: Option<u64> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--bind" => config.bind = next(&mut args, "--bind")?,
            "--token" => config.token = Some(next(&mut args, "--token")?),
            "--once" => once = true,
            "--fail" => config.mode = trit_host::RemoteMode::Fail,
            "--silent" => config.mode = trit_host::RemoteMode::Silent,
            "--sleep-ms" => config.sleep_ms = next(&mut args, "--sleep-ms")?.parse()?,
            "--request-timeout-ms" => {
                request_timeout_ms = Some(next(&mut args, "--request-timeout-ms")?.parse()?)
            }
            "--request-read-timeout-ms" => {
                request_read_timeout_ms =
                    Some(next(&mut args, "--request-read-timeout-ms")?.parse()?)
            }
            "--max-connections" => {
                config.max_connections = next(&mut args, "--max-connections")?.parse()?
            }
            "--max-agents" => config.max_agents = next(&mut args, "--max-agents")?.parse()?,
            "--agent-state" => {
                config.agent_state_path = Some(PathBuf::from(next(&mut args, "--agent-state")?))
            }
            "--terminal-retention" => {
                config = config
                    .with_terminal_retention(next(&mut args, "--terminal-retention")?.parse()?)
            }
            "--max-cache-bytes" => {
                config.max_cache_bytes = next(&mut args, "--max-cache-bytes")?.parse()?
            }
            "--cache-ttl-ms" => {
                config = config.with_cache_ttl(std::time::Duration::from_millis(
                    next(&mut args, "--cache-ttl-ms")?.parse()?,
                ))
            }
            "--ledger" => ledger_url = Some(next(&mut args, "--ledger")?),
            "--ledger-token" => ledger_token = Some(next(&mut args, "--ledger-token")?),
            "--ledger-timeout-secs" => {
                ledger_timeout_secs = next(&mut args, "--ledger-timeout-secs")?.parse()?
            }
            "--ledger-renew-ms" => {
                ledger_renew_ms = Some(next(&mut args, "--ledger-renew-ms")?.parse()?)
            }
            other => return Err(fail(format!("remote-echo 未知参数：{other}"))),
        }
    }
    if let Some(url) = ledger_url {
        config.ledger = Some(trit_orch::RemoteEndpoint {
            url,
            auth_token: ledger_token,
            timeout_secs: ledger_timeout_secs,
        });
    } else if ledger_token.is_some() {
        return Err(fail("--ledger-token 需要 --ledger <url>"));
    }
    if let Some(ms) = ledger_renew_ms {
        if config.ledger.is_none() {
            return Err(fail("--ledger-renew-ms 需要 --ledger <url>"));
        }
        config.ledger_renew_interval = std::time::Duration::from_millis(ms);
    }
    if let Some(ms) = request_timeout_ms {
        config = config.with_exec_timeout(std::time::Duration::from_millis(ms));
    }
    if let Some(ms) = request_read_timeout_ms {
        config = config.with_request_read_timeout(std::time::Duration::from_millis(ms));
    }
    // token 走 argv 会出现在进程列表/scrollback；允许用环境变量提供。
    if config.token.is_none() {
        config.token = std::env::var("TRIT_REMOTE_TOKEN")
            .ok()
            .filter(|value| !value.trim().is_empty());
    }
    let server = trit_host::RemoteServer::bind(config)?;
    let addr = server.addr()?;
    println!("{}", serde_json::json!({ "bind": addr.to_string() }));
    std::io::stdout().flush()?;
    if once {
        server.serve_once()?;
        return Ok(());
    }
    server.serve_forever()?;
    Ok(())
}

/// `remote-plan` 在提供 `--health` 时默认每 30s 把节点健康写回一次；长演练
/// 中途崩溃也只丢最近一个周期的变化。`--health-flush-ms 0` 关闭。
const DEFAULT_HEALTH_FLUSH_MS: u64 = 30_000;

/// `remote-plan [--input <json|->]`：跨机演练。
///
/// 输入是一个 JSON 文档：`{revision, tasks, nodes, workers?, failure_threshold?,
/// retry_limit?, scope?}`。`scope` 是计划作用域，多个计划共享账本/workspace 根时应
/// 使用不同值。任务按 `TaskSpec` 反序列化，节点按 `RemoteNode` 反序列化；
/// 每个任务都映射成只读 subagent 请求（capsule 的 `goal` 取任务引导或任务 ID），
/// 由 `run_remote_plan` 复用 fleet 调度并输出 JSON 报告（含每次尝试与节点快照）。
/// `--probe` 会在加载健康文件后对已隔离节点做一次 `GET /health`，成功才重新放行。
/// `--probe-interval-ms` 会在本次演练运行期间周期探测已隔离节点，成功后重新放行；
/// 它要求 `--health <path>`，且只在本进程内有效，不做常驻后台监控。
/// `--probe-concurrency N` 限制一次 preflight/周期扫描内的并行探测数（1..=64，
/// 需配合 `--probe` 或 `--probe-interval-ms`；未指定时沿用库级默认的串行探测）。
/// `--health` 还存在时默认每 30s 把当前节点健康写回文件（`--health-flush-ms` 可调，
/// 0 关闭），避免长演练中途崩溃只在正常结束才落盘；停止写回线程后才做最终写回。
/// `--health-max-age-ms N` 把健康文件里超过 N ms 未更新的 `healthy=true` 条目
/// 先按未知隔离，报告中列入 `stale`；它们只有经 `--probe` / `--probe-interval-ms`
/// 探测成功才会重新参与派发。
/// 两种探测都映射到库级 `RemotePlanConfig::with_health_probe_*`，事件来自报告的
/// `probes`；库级调用方不依赖 `--health` 文件也能使用同一能力。
/// 这是演练入口，不自带真实模型：远端需要能执行 subagent 帧的服务端。
fn run_remote_plan_cli(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut input_path: Option<String> = None;
    let mut health_path: Option<String> = None;
    let mut probe = false;
    let mut probe_interval_ms: Option<u64> = None;
    let mut probe_concurrency: Option<usize> = None;
    let mut health_flush_ms: Option<u64> = None;
    let mut health_max_age_ms: Option<u64> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--input" => input_path = Some(next(&mut args, "--input")?),
            "--health" => health_path = Some(next(&mut args, "--health")?),
            "--probe" => probe = true,
            "--probe-interval-ms" => {
                probe_interval_ms = Some(next(&mut args, "--probe-interval-ms")?.parse()?)
            }
            "--probe-concurrency" => {
                probe_concurrency = Some(next(&mut args, "--probe-concurrency")?.parse()?)
            }
            "--health-flush-ms" => {
                health_flush_ms = Some(next(&mut args, "--health-flush-ms")?.parse()?)
            }
            "--health-max-age-ms" => {
                health_max_age_ms = Some(next(&mut args, "--health-max-age-ms")?.parse()?)
            }
            other => return Err(fail(format!("remote-plan 未知参数：{other}"))),
        }
    }
    if probe && health_path.is_none() {
        return Err(fail("--probe requires --health <path>"));
    }
    if probe_interval_ms.is_some() && health_path.is_none() {
        return Err(fail("--probe-interval-ms requires --health <path>"));
    }
    if health_flush_ms.is_some() && health_path.is_none() {
        return Err(fail("--health-flush-ms requires --health <path>"));
    }
    if health_max_age_ms.is_some() && health_path.is_none() {
        return Err(fail("--health-max-age-ms requires --health <path>"));
    }
    if health_max_age_ms == Some(0) {
        return Err(fail("--health-max-age-ms must be positive"));
    }
    if health_max_age_ms.is_some() && !probe && probe_interval_ms.is_none() {
        return Err(fail(
            "--health-max-age-ms requires --probe or --probe-interval-ms",
        ));
    }
    if probe_concurrency.is_some() && !probe && probe_interval_ms.is_none() {
        return Err(fail(
            "--probe-concurrency requires --probe or --probe-interval-ms",
        ));
    }
    if probe_interval_ms == Some(0) {
        return Err(fail("--probe-interval-ms must be positive"));
    }
    if let Some(concurrency) = probe_concurrency {
        if concurrency == 0 {
            return Err(fail("--probe-concurrency must be positive"));
        }
        if concurrency > trit_host::MAX_HEALTH_PROBE_CONCURRENCY {
            return Err(fail(format!(
                "--probe-concurrency must be <= {}",
                trit_host::MAX_HEALTH_PROBE_CONCURRENCY
            )));
        }
    }
    let probe_interval = probe_interval_ms.map(std::time::Duration::from_millis);
    let health_flush_interval =
        std::time::Duration::from_millis(health_flush_ms.unwrap_or(DEFAULT_HEALTH_FLUSH_MS));
    let text = match input_path.as_deref() {
        None | Some("-") => {
            let mut buffer = String::new();
            std::io::stdin().read_to_string(&mut buffer)?;
            buffer
        }
        Some(path) => std::fs::read_to_string(path)
            .map_err(|error| fail(format!("read remote plan input {path}: {error}")))?,
    };
    let input: RemotePlanInput = serde_json::from_str(&text)
        .map_err(|error| fail(format!("解析远端 plan 输入：{error}")))?;

    let plan = trit_orch::Plan::new(input.revision, input.tasks)
        .map_err(|error| fail(format!("plan 无效：{error}")))?;
    let mut config = trit_host::RemotePlanConfig::new(input.workers)
        .with_failure_threshold(input.failure_threshold)
        .with_retry_limit(input.retry_limit);
    if let Some(scope) = input.scope {
        config = config.with_scope(scope);
    }
    if probe {
        config = config.with_health_probe_on_start();
    }
    if let Some(interval) = probe_interval {
        config = config.with_health_probe_interval(interval);
    }
    if let Some(concurrency) = probe_concurrency {
        config = config.with_health_probe_concurrency(concurrency);
    }
    if let Some(max_age_ms) = health_max_age_ms {
        config = config.with_health_max_age(std::time::Duration::from_millis(max_age_ms));
    }
    let mut table =
        trit_orch::NodeTable::new(input.nodes)?.with_failure_threshold(input.failure_threshold);
    if let Some(path) = health_path.as_deref()
        && Path::new(path).exists()
    {
        let text = std::fs::read_to_string(path)
            .map_err(|error| fail(format!("read health file {path}: {error}")))?;
        let snapshots: Vec<trit_orch::NodeSnapshot> = serde_json::from_str(&text)
            .map_err(|error| fail(format!("parse health file {path}: {error}")))?;
        table = table.with_snapshots(&snapshots);
    }
    let table = Arc::new(table);
    let flusher = match health_path.as_deref() {
        Some(path) if !health_flush_interval.is_zero() => {
            Some(trit_host::spawn_remote_health_flusher(
                Arc::clone(&table),
                Path::new(path),
                health_flush_interval,
            )?)
        }
        _ => None,
    };
    let result = trit_host::run_remote_plan_with_table(
        &plan,
        Arc::clone(&table),
        config,
        trit_orch::CancelToken::new(),
        remote_request_for,
    );
    if let Some(mut flusher) = flusher {
        flusher.stop_and_join();
        if let Some(error) = flusher.last_error() {
            eprintln!("remote-plan health flush warning: {error}");
        }
    }
    let report = result?;
    if let Some(path) = health_path.as_deref() {
        trit_host::save_remote_health_file(Path::new(path), &report.nodes)?;
    }

    let failed = report
        .report
        .failed
        .as_ref()
        .map(|failure| serde_json::json!({ "task": failure.task, "message": failure.message }));
    let value = serde_json::json!({
        "ok": true,
        "completed": report.report.completed,
        "failed": failed,
        "deferred": report.report.deferred,
        "cancelled": report.report.cancelled,
        "results": report.results,
        "assignments": report.assignments,
        "attempts": report.attempts,
        "nodes": report.nodes,
        "stale": report.stale_nodes,
        "probes": report.probes,
        "metrics": report.report.metrics,
    });
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}

/// `remote-health` 单轮默认并行探测 4 个节点；`--probe-concurrency 1` 恢复串行。
const DEFAULT_HEALTH_PROBE_CONCURRENCY: usize = 4;

/// 用法：`remote-health --nodes <path> --health <path> [--interval-ms N] [--once]
/// [--probe-concurrency N] [--probe-all]`：
/// 独立健康守护。每轮重读节点表，默认只探已隔离节点，成功即写回健康文件；
/// `--probe-all` 连健康节点一起探，成功刷新时间戳、失败就地隔离。
/// 默认常驻，`--once` 适合 cron / 任务计划程序。持有 `<health>.lock` 的单实例
/// OS 锁，进程退出（包括崩溃）时自动释放。探测按 `--probe-concurrency` 并行，
/// 默认 4、上限 64；事件与快照仍按节点 id 升序输出。
fn run_remote_health(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut nodes_path: Option<String> = None;
    let mut health_path: Option<String> = None;
    let mut interval_ms: u64 = 30_000;
    let mut probe_concurrency = DEFAULT_HEALTH_PROBE_CONCURRENCY;
    let mut once = false;
    let mut scope = trit_host::RemoteHealthScope::IsolatedOnly;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--nodes" => nodes_path = Some(next(&mut args, "--nodes")?),
            "--health" => health_path = Some(next(&mut args, "--health")?),
            "--interval-ms" => {
                interval_ms = next(&mut args, "--interval-ms")?.parse()?;
                if interval_ms == 0 {
                    return Err(fail("--interval-ms 必须大于 0"));
                }
            }
            "--probe-concurrency" => {
                probe_concurrency = next(&mut args, "--probe-concurrency")?.parse()?
            }
            "--once" => once = true,
            "--probe-all" => scope = trit_host::RemoteHealthScope::All,
            other => return Err(fail(format!("remote-health 未知参数：{other}"))),
        }
    }
    if probe_concurrency == 0 {
        return Err(fail("--probe-concurrency must be positive"));
    }
    if probe_concurrency > trit_host::MAX_HEALTH_PROBE_CONCURRENCY {
        return Err(fail(format!(
            "--probe-concurrency must be <= {}",
            trit_host::MAX_HEALTH_PROBE_CONCURRENCY
        )));
    }
    let nodes_path = nodes_path.ok_or_else(|| fail("remote-health requires --nodes <path>"))?;
    let health_path = health_path.ok_or_else(|| fail("remote-health requires --health <path>"))?;
    let lock_path = PathBuf::from(format!("{health_path}.lock"));
    let _lock = trit_host::SingleInstanceLock::acquire(&lock_path)
        .map_err(|error| fail(format!("lock {}: {error}", lock_path.display())))?
        .ok_or_else(|| {
            fail(format!(
                "another remote-health monitor holds {}",
                lock_path.display()
            ))
        })?;

    let mut stdout = std::io::stdout().lock();
    loop {
        // 每轮重读节点表：增删节点或轮换 token 不需要重启守护。
        let nodes = load_remote_nodes(&nodes_path)?;
        let report = trit_host::probe_remote_health_file_scoped(
            &nodes,
            Path::new(&health_path),
            probe_concurrency,
            scope,
        )?;
        writeln!(
            stdout,
            "{}",
            serde_json::to_string(&serde_json::json!({
                "ok": true,
                "checked": report.checked,
                "readmitted": report.readmitted,
                "still_isolated": report.still_isolated,
                "events": report.events,
                "nodes": report.nodes,
                "ignored": report.ignored,
            }))?
        )?;
        stdout.flush()?;
        if once {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(interval_ms));
    }
    Ok(())
}

fn load_remote_nodes(path: &str) -> Result<Vec<trit_orch::RemoteNode>, Box<dyn Error>> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| fail(format!("read nodes {path}: {error}")))?;
    serde_json::from_str(&text).map_err(|error| fail(format!("parse nodes {path}: {error}")))
}

#[derive(serde::Deserialize)]
struct RemotePlanInput {
    revision: u64,
    tasks: Vec<trit_orch::TaskSpec>,
    #[serde(default = "default_workers")]
    workers: usize,
    #[serde(default = "default_failure_threshold")]
    failure_threshold: u32,
    #[serde(default)]
    retry_limit: u32,
    /// 计划作用域；不同计划应使用不同值，隔离共享账本与 workspace。
    #[serde(default)]
    scope: Option<String>,
    nodes: Vec<trit_orch::RemoteNode>,
}

fn default_workers() -> usize {
    1
}

fn default_failure_threshold() -> u32 {
    1
}

/// 把任务定义映射成远程 subagent 请求：只读、无写根，工具限定 `read_file`。
///
/// 这是演练用的保守映射；真实执行器可以在调用 `run_remote_plan` 时换成自己的
/// `build_request`，权限与 capsule 由调用方决定。
fn remote_request_for(task: &trit_orch::TaskSpec) -> trit_orch::SubagentRequest {
    let mut goal = if task.guidance.objective.trim().is_empty() {
        task.task.id.clone()
    } else {
        task.guidance.objective.clone()
    };
    if goal.chars().count() > 256 {
        goal = goal.chars().take(256).collect();
    }
    let capsule = trit_orch::ContextCapsule::inherit(
        vec![trit_orch::CapsuleEntry {
            key: "goal".into(),
            value: goal,
        }],
        &["goal"],
        512,
    )
    .unwrap_or_default();
    let profile = trit_orch::SubagentProfile {
        name: format!("{}@remote", task.task.id),
        access: trit_orch::AccessMode::ReadOnly,
        write_roots: Vec::new(),
        tools: vec!["read_file".into()],
        max_tokens: task.max_tokens,
    };
    trit_orch::SubagentRequest::new(task, capsule, profile)
}

/// 用法：`remote-ledger [--bind <addr>] [--token <t>] [--pending-ttl-ms N] [--max-entries N]`
/// `[--max-state-bytes N] [--state <path>] [--max-connections N] [--request-read-timeout-ms N]`
/// `[--once]`：共享幂等账本服务端；
/// 协议见 `trit_host::remote_ledger`。
fn run_remote_ledger(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut config = trit_host::LedgerServerConfig::new("127.0.0.1:0");
    let mut once = false;
    let mut request_read_timeout_ms: Option<u64> = None;
    let mut pricing_model = trit_host::cost::model_from_env();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--bind" => config.bind = next(&mut args, "--bind")?,
            "--token" => config.token = Some(next(&mut args, "--token")?),
            "--pending-ttl-ms" => {
                config.pending_ttl =
                    std::time::Duration::from_millis(next(&mut args, "--pending-ttl-ms")?.parse()?);
            }
            "--max-entries" => config.max_entries = next(&mut args, "--max-entries")?.parse()?,
            "--max-state-bytes" => {
                config.max_state_bytes = next(&mut args, "--max-state-bytes")?.parse()?
            }
            "--state" => config.state_path = Some(PathBuf::from(next(&mut args, "--state")?)),
            "--max-connections" => {
                config.max_connections = next(&mut args, "--max-connections")?.parse()?
            }
            "--request-read-timeout-ms" => {
                request_read_timeout_ms =
                    Some(next(&mut args, "--request-read-timeout-ms")?.parse()?)
            }
            "--token-budget" => {
                config = config.with_token_budget(next(&mut args, "--token-budget")?.parse()?)
            }
            "--usd-budget" => {
                let budget: f64 = next(&mut args, "--usd-budget")?.parse()?;
                if !budget.is_finite() || budget < 0.0 {
                    return Err(fail("--usd-budget must be a non-negative number"));
                }
                config = config.with_usd_budget(budget);
            }
            "--cny-budget" => {
                let cny: f64 = next(&mut args, "--cny-budget")?.parse()?;
                if !cny.is_finite() || cny < 0.0 {
                    return Err(fail("--cny-budget must be a non-negative number"));
                }
                config = config.with_usd_budget(cny / trit_host::cost::usd_cny_rate());
            }
            "--pricing-model" => pricing_model = Some(next(&mut args, "--pricing-model")?),
            "--once" => once = true,
            other => return Err(fail(format!("remote-ledger 未知参数：{other}"))),
        }
    }
    if let Some(ms) = request_read_timeout_ms {
        config = config.with_request_read_timeout(std::time::Duration::from_millis(ms));
    }
    config = config.with_prices(trit_host::cost::PriceTable::from_env().map_err(fail)?);
    if let Some(model) = pricing_model {
        config = config.with_pricing_model(model);
    }
    // token 走 argv 会出现在进程列表/scrollback；允许用环境变量提供。
    if config.token.is_none() {
        config.token = std::env::var("TRIT_LEDGER_TOKEN")
            .ok()
            .or_else(|| std::env::var("TRIT_REMOTE_TOKEN").ok())
            .filter(|value| !value.trim().is_empty());
    }
    let server = trit_host::LedgerServer::bind(config)?;
    let addr = server.addr()?;
    println!("{}", serde_json::json!({ "bind": addr.to_string() }));
    std::io::stdout().flush()?;
    if once {
        server.serve_once()?;
        return Ok(());
    }
    server.serve_forever()?;
    Ok(())
}

/// 用法：`remote-exec [--bind <addr>] [--token <t>] (--workspace <dir> | --workspace-root <dir>)`
/// `--script <proposals.json>` `[--max-steps N] [--exec-timeout-secs N]`
/// `[--request-timeout-ms N] [--request-read-timeout-ms N] [--max-connections N] [--max-agents N] [--agent-state <path>] [--terminal-retention N] [--max-cache-bytes N]`
/// `[--cache-ttl-ms N] [--once]`
/// `[--ledger <url> ...]`：可执行的远程端点。每个请求 spawn 一个 `subagent-run`
/// 子进程，帧走 stdin/stdout。`--workspace-root` 会按任务 ID 建独立子目录；
/// args/`--script` 中的 `{task}` 与 `{workspace}` 在每次请求前展开。
fn run_remote_exec(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut config = trit_host::RemoteServerConfig::new("127.0.0.1:0");
    let mut once = false;
    let mut workspace: Option<PathBuf> = None;
    let mut workspace_root: Option<PathBuf> = None;
    let mut script: Option<PathBuf> = None;
    let mut max_steps = 20usize;
    let mut exec_timeout_secs = 30u64;
    let mut request_timeout_ms: Option<u64> = None;
    let mut request_read_timeout_ms: Option<u64> = None;
    let mut ledger_url: Option<String> = None;
    let mut ledger_token: Option<String> = None;
    let mut ledger_timeout_secs = 30u64;
    let mut ledger_renew_ms: Option<u64> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--bind" => config.bind = next(&mut args, "--bind")?,
            "--token" => config.token = Some(next(&mut args, "--token")?),
            "--once" => once = true,
            "--workspace" => workspace = Some(PathBuf::from(next(&mut args, "--workspace")?)),
            "--workspace-root" => {
                workspace_root = Some(PathBuf::from(next(&mut args, "--workspace-root")?))
            }
            "--script" => script = Some(PathBuf::from(next(&mut args, "--script")?)),
            "--max-steps" => max_steps = next(&mut args, "--max-steps")?.parse()?,
            "--max-connections" => {
                config.max_connections = next(&mut args, "--max-connections")?.parse()?
            }
            "--max-agents" => config.max_agents = next(&mut args, "--max-agents")?.parse()?,
            "--agent-state" => {
                config.agent_state_path = Some(PathBuf::from(next(&mut args, "--agent-state")?))
            }
            "--terminal-retention" => {
                config = config
                    .with_terminal_retention(next(&mut args, "--terminal-retention")?.parse()?)
            }
            "--max-cache-bytes" => {
                config.max_cache_bytes = next(&mut args, "--max-cache-bytes")?.parse()?
            }
            "--cache-ttl-ms" => {
                config = config.with_cache_ttl(std::time::Duration::from_millis(
                    next(&mut args, "--cache-ttl-ms")?.parse()?,
                ))
            }
            "--exec-timeout-secs" => {
                exec_timeout_secs = next(&mut args, "--exec-timeout-secs")?.parse()?
            }
            "--request-timeout-ms" => {
                request_timeout_ms = Some(next(&mut args, "--request-timeout-ms")?.parse()?)
            }
            "--request-read-timeout-ms" => {
                request_read_timeout_ms =
                    Some(next(&mut args, "--request-read-timeout-ms")?.parse()?)
            }
            "--ledger" => ledger_url = Some(next(&mut args, "--ledger")?),
            "--ledger-token" => ledger_token = Some(next(&mut args, "--ledger-token")?),
            "--ledger-timeout-secs" => {
                ledger_timeout_secs = next(&mut args, "--ledger-timeout-secs")?.parse()?
            }
            "--ledger-renew-ms" => {
                ledger_renew_ms = Some(next(&mut args, "--ledger-renew-ms")?.parse()?)
            }
            other => return Err(fail(format!("remote-exec 未知参数：{other}"))),
        }
    }
    let (workspace, workspace_root) = match (workspace, workspace_root) {
        (Some(workspace), None) => (workspace, None),
        (None, Some(root)) => (PathBuf::from("{workspace}"), Some(root)),
        (Some(_), Some(_)) => {
            return Err(fail(
                "--workspace and --workspace-root are mutually exclusive",
            ));
        }
        (None, None) => {
            return Err(fail(
                "remote-exec 需要 --workspace <dir> 或 --workspace-root <dir>",
            ));
        }
    };
    let script = script.ok_or_else(|| fail("remote-exec requires --script <proposals.json>"))?;
    let artifact_workspace = workspace_root.is_none().then(|| workspace.clone());
    let program = std::env::current_exe()
        .map_err(|error| fail(format!("resolve current executable: {error}")))?;
    let exec = trit_host::SubagentProcessConfig::new(program)
        .with_args(vec![
            "subagent-run".into(),
            "--workspace".into(),
            workspace.display().to_string(),
            "--script".into(),
            script.display().to_string(),
            "--max-steps".into(),
            max_steps.to_string(),
        ])
        .with_timeout(std::time::Duration::from_secs(exec_timeout_secs));
    if let Some(root) = workspace_root {
        config.exec_workspace_root = Some(root);
    }
    if let Some(path) = artifact_workspace {
        config.artifact_workspace = Some(path);
    }
    config = config.with_exec(exec);
    if let Some(url) = ledger_url {
        config.ledger = Some(trit_orch::RemoteEndpoint {
            url,
            auth_token: ledger_token,
            timeout_secs: ledger_timeout_secs,
        });
    } else if ledger_token.is_some() {
        return Err(fail("--ledger-token 需要 --ledger <url>"));
    }
    if let Some(ms) = ledger_renew_ms {
        if config.ledger.is_none() {
            return Err(fail("--ledger-renew-ms 需要 --ledger <url>"));
        }
        config.ledger_renew_interval = std::time::Duration::from_millis(ms);
    }
    if let Some(ms) = request_timeout_ms {
        config = config.with_exec_timeout(std::time::Duration::from_millis(ms));
    }
    if let Some(ms) = request_read_timeout_ms {
        config = config.with_request_read_timeout(std::time::Duration::from_millis(ms));
    }

    // token 走 argv 会出现在进程列表/scrollback；允许用环境变量提供。
    if config.token.is_none() {
        config.token = std::env::var("TRIT_REMOTE_TOKEN")
            .ok()
            .filter(|value| !value.trim().is_empty());
    }
    let server = trit_host::RemoteServer::bind(config)?;
    let addr = server.addr()?;
    println!("{}", serde_json::json!({ "bind": addr.to_string() }));
    std::io::stdout().flush()?;
    if once {
        server.serve_once()?;
        return Ok(());
    }
    server.serve_forever()?;
    Ok(())
}

/// 技能白名单接到工具执行器外层；名单为空表示技能没有收缩工具面。
/// 本函数内部的装箱顺序与 `ToolPolicy` 相反：只读在本函数最外、白名单其次、hook 最内，
/// 所以被白名单挡掉的调用不会进 hook（调用方的写守卫再套在更外层）。planner 侧反过来，
/// hook 在最外，因为它还要审计被拒的写尝试。
fn restrict_tools(
    tools: Box<dyn ToolExecutor>,
    names: &[String],
    read_only: bool,
) -> Box<dyn ToolExecutor> {
    let tools = if names.is_empty() {
        tools
    } else {
        Box::new(trit_host::ToolWhitelist::new(tools, names.to_vec()))
    };
    if read_only {
        return Box::new(trit_host::ReadOnlyTools::new(tools));
    }
    tools
}

/// 模型看到的工具目录跟着白名单收缩，否则技能限制只停在执行侧，模型仍会调不存在的工具。
/// `submit_plan` 是计划协议自身的控制工具，不受技能白名单收缩：否则任何没显式列出它的
/// 技能都会让 planner 交不出计划。
fn restrict_catalog(catalog: Vec<ToolSpec>, names: &[String]) -> Vec<ToolSpec> {
    if names.is_empty() {
        return catalog;
    }
    catalog
        .into_iter()
        .filter(|spec| spec.name == trit_host::PLAN_TOOL || names.contains(&spec.name))
        .collect()
}

/// 用法：`plan-exec --task <t> --workspace <dir> (--planner-script P --script E | --provider openai|anthropic|gemini [--protocol <name>]) [--skill <name> ...] [--skills-dir <dir>]`：
///
/// 一键跑 planner → executor 两阶段。planner 只读产出 `PlanHandoff`；executor 的工具与
/// `WriteClaim` 在计划校验通过后才按 `plan.profile.write_roots` 构造，计划和缓存都不跨阶段共享。
///
/// `--skill` / `--skills-dir` 与 `run` 同义：技能 prompt 拼进 objective，工具白名单与
/// `read_only` 同时作用在 planner 与 executor 两阶段的工具面和模型目录上。
fn run_plan_exec(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut task: Option<String> = None;
    let mut workspace = PathBuf::from(".");
    let mut planner_script: Option<PathBuf> = None;
    let mut executor_script: Option<PathBuf> = None;
    let mut provider = "scripted".to_owned();
    let mut protocol_arg: Option<String> = None;
    let mut planner_model_name: Option<String> = None;
    let mut executor_model_name: Option<String> = None;
    let mut allow_write = false;
    let mut allow_secret_memory = false;
    let mut write_journal = false;
    let mut plan_max_steps = 8usize;
    let mut exec_max_steps = 8usize;
    let mut capsule_budget = 4096usize;
    let mut output_format = String::from("md");
    let mut hooks_path: Option<PathBuf> = None;
    let mut allow_hook_commands = false;
    let mut commands_path: Option<PathBuf> = None;
    let mut commands_dir_path: Option<PathBuf> = None;
    let mut skill_names: Vec<String> = Vec::new();
    let mut skills_dir = PathBuf::from(".");
    let mut skills_dir_set = false;
    let mut forbid: Vec<PathBuf> = Vec::new();
    let mut forbid_globs: Vec<String> = Vec::new();
    let mut forbid_tools: Vec<String> = Vec::new();
    let mut forbid_commands: Vec<String> = Vec::new();

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--task" => task = Some(next(&mut args, "--task")?),
            "--workspace" => workspace = PathBuf::from(next(&mut args, "--workspace")?),
            "--planner-script" => {
                planner_script = Some(PathBuf::from(next(&mut args, "--planner-script")?));
            }
            "--script" | "--executor-script" => {
                executor_script = Some(PathBuf::from(next(&mut args, "--script")?));
            }
            "--provider" => provider = next(&mut args, "--provider")?,
            "--protocol" => protocol_arg = Some(next(&mut args, "--protocol")?),
            "--planner-model" => planner_model_name = Some(next(&mut args, "--planner-model")?),
            "--executor-model" => executor_model_name = Some(next(&mut args, "--executor-model")?),
            "--allow-write" => allow_write = true,
            "--allow-secret-memory" => allow_secret_memory = true,
            "--write-journal" => write_journal = true,
            "--forbid" => forbid.push(PathBuf::from(next(&mut args, "--forbid")?)),
            "--forbid-glob" => forbid_globs.push(next(&mut args, "--forbid-glob")?),
            "--forbid-tool" => forbid_tools.push(next(&mut args, "--forbid-tool")?),
            "--forbid-command" => forbid_commands.push(next(&mut args, "--forbid-command")?),
            "--max-plan-steps" => {
                plan_max_steps = next(&mut args, "--max-plan-steps")?
                    .parse()
                    .map_err(|error| fail(format!("--max-plan-steps 取值无效：{error}")))?;
            }
            "--max-exec-steps" => {
                exec_max_steps = next(&mut args, "--max-exec-steps")?
                    .parse()
                    .map_err(|error| fail(format!("--max-exec-steps 取值无效：{error}")))?;
            }
            "--capsule-budget" => {
                capsule_budget = next(&mut args, "--capsule-budget")?
                    .parse()
                    .map_err(|error| fail(format!("bad --capsule-budget: {error}")))?;
            }
            "--output-format" => {
                output_format = match next(&mut args, "--output-format")?.as_str() {
                    "md" | "markdown" => "md".into(),
                    "json" => "json".into(),
                    other => return Err(fail(format!("bad --output-format: {other}"))),
                };
            }
            "--hooks" => hooks_path = Some(PathBuf::from(next(&mut args, "--hooks")?)),
            "--allow-hook-commands" => allow_hook_commands = true,
            "--commands" => commands_path = Some(PathBuf::from(next(&mut args, "--commands")?)),
            "--commands-dir" => {
                commands_dir_path = Some(PathBuf::from(next(&mut args, "--commands-dir")?))
            }
            "--skill" => skill_names.push(next(&mut args, "--skill")?),
            "--skills-dir" => {
                skills_dir = PathBuf::from(next(&mut args, "--skills-dir")?);
                skills_dir_set = true;
            }
            other => return Err(fail(format!("plan-exec：未知参数 {other}"))),
        }
    }
    if commands_path.is_some() && commands_dir_path.is_some() {
        return Err(fail(
            "plan-exec 的 --commands 与 --commands-dir 只能给一个".to_owned(),
        ));
    }
    let task = task.ok_or_else(|| fail("plan-exec 需要 --task"))?;
    // 自定义斜杠命令：planner 与 executor 看到同一份展开后的任务文本。
    let task = if !task.trim_start().starts_with('/') {
        task
    } else if let Some(path) = commands_path.as_ref() {
        load_command_registry(path)?
            .expand(&task)
            .map_err(|error| fail(error.to_string()))?
    } else if let Some(dir) = commands_dir_path.as_ref() {
        load_command_registry_from_dir(dir)?
            .expand(&task)
            .map_err(|error| fail(error.to_string()))?
    } else {
        task
    };
    if provider != "scripted"
        && provider != "openai"
        && provider != "anthropic"
        && provider != "gemini"
        && provider != "deepseek"
        && provider != "dashscope"
        && provider != "azure"
        && provider != "bedrock"
        && provider != "aws-bedrock"
        && provider != "vertex"
        && provider != "vertex-ai"
        && provider != "openai-responses"
        && provider != "responses"
    {
        return Err(fail(format!("plan-exec：--provider {provider} 无效")));
    }
    if protocol_arg.is_some() && provider == "scripted" {
        return Err(fail(
            "plan-exec: --protocol requires a non-scripted --provider",
        ));
    }
    let protocol = match protocol_arg.as_deref() {
        Some(name) => Protocol::parse(name).map_err(|error| fail(error.to_string()))?,
        None => match provider.as_str() {
            "anthropic" => Protocol::AnthropicMessages,
            "gemini" => Protocol::GeminiGenerateContent,
            "deepseek" => Protocol::DeepSeekChat,
            "dashscope" => Protocol::DashScopeChat,
            "azure" => Protocol::AzureOpenAi,
            "bedrock" | "aws-bedrock" => Protocol::BedrockConverse,
            "vertex" | "vertex-ai" => Protocol::VertexGenerateContent,
            "openai-responses" | "responses" => Protocol::OpenAiResponses,
            _ => Protocol::OpenAiChat,
        },
    };
    let hook_registry = hooks_path
        .as_ref()
        .map(|path| load_hook_registry(path, allow_hook_commands))
        .transpose()?;

    // 技能在 planner / executor 装配之前展开：prompt 进 objective，工具面进白名单。
    let mut objective = task.clone();
    let mut skill_tools: Vec<String> = Vec::new();
    let mut skill_read_only = false;
    if !skill_names.is_empty() || skills_dir_set {
        let scan =
            trit_host::discover_skills_with(&skills_dir, &trit_host::SkillScanOptions::default());
        let plan = trit_host::plan_skills(&scan, &skill_names, &task).map_err(fail)?;
        skill_tools = plan.tools.clone();
        skill_read_only = plan.read_only;
        if plan.unrestricted {
            eprintln!(
                "skill: {} 声明了 tools:[\"*\"]，工具白名单层不生效（完整工具面）",
                plan.skills
                    .iter()
                    .map(|skill| skill.spec.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        for skill in &plan.skills {
            if skill.prompt_truncated {
                eprintln!(
                    "skill: {} prompt truncated at {} chars (from {})",
                    skill.spec.name,
                    trit_host::DEFAULT_MAX_PROMPT_CHARS,
                    skill.path.display()
                );
            } else {
                eprintln!(
                    "skill：{}（{} 个字符，来源 {}）",
                    skill.spec.name,
                    skill.spec.prompt.chars().count(),
                    skill.path.display()
                );
            }
        }
        objective.push_str(&plan.prompt_suffix());
    }
    // planner 侧只读：即便脚本里塞了写调用，也会被 ReadOnlyTools 拒绝。
    let mut planner_config = WorkspaceConfig::new(&workspace);
    planner_config.allow_write = false;
    planner_config.allow_secret_memory = allow_secret_memory;
    planner_config.forbid = forbid.clone();
    planner_config.forbid_globs = forbid_globs.clone();
    planner_config.forbid_tools = forbid_tools.clone();
    planner_config.forbid_commands = forbid_commands.clone();
    let planner_tools: Box<dyn ToolExecutor> = apply_hooks(
        restrict_tools(
            Box::new(trit_host::ReadOnlyTools::new(LocalTools::new(
                planner_config,
            )?)),
            &skill_tools,
            false,
        ),
        hook_registry.clone(),
    );

    let planner_model = plan_exec_model(
        &provider,
        protocol,
        planner_script.as_deref(),
        "--planner-script",
        planner_model_name.as_deref(),
        restrict_catalog(planner_catalog_specs(), &skill_tools),
    )?;
    let executor_model = plan_exec_model(
        &provider,
        protocol,
        executor_script.as_deref(),
        "--script",
        executor_model_name.as_deref(),
        restrict_catalog(default_tools(), &skill_tools),
    )?;

    let workspace_for_exec = workspace.clone();
    let forbid_for_exec = forbid.clone();
    let forbid_globs_for_exec = forbid_globs.clone();
    let forbid_tools_for_exec = forbid_tools.clone();
    let forbid_commands_for_exec = forbid_commands.clone();
    let hooks_for_exec = hook_registry.clone();
    let skill_tools_for_exec = skill_tools.clone();
    let executor =
        move |plan: &trit_orch::PlanHandoff| -> Result<ExecutorSetup<Box<dyn ToolExecutor>>, trit_host::AgentError> {
            let mut config = WorkspaceConfig::new(&workspace_for_exec);
            config.allow_write = allow_write;
            config.allow_secret_memory = allow_secret_memory;
            config.forbid = forbid_for_exec.clone();
            config.forbid_globs = forbid_globs_for_exec.clone();
            config.forbid_tools = forbid_tools_for_exec.clone();
            config.forbid_commands = forbid_commands_for_exec.clone();
            let local = LocalTools::new(config)?;
            let tools: Box<dyn ToolExecutor> = if allow_write {
                Box::new(local)
            } else {
                Box::new(trit_host::ReadOnlyTools::new(local))
            };
            let tools = restrict_tools(
                apply_hooks(tools, hooks_for_exec.clone()),
                &skill_tools_for_exec,
                skill_read_only,
            );
            if !allow_write {
                return Ok(ExecutorSetup {
                    tools,
                    write_claim: None,
                });
            }
            // 计划里写哪里，执行侧就只能写哪里；同一份 claim 也交给完成裁决。
            let claim = WriteClaim::new(
                &workspace_for_exec,
                plan.profile
                    .write_roots
                    .iter()
                    .map(PathBuf::from)
                    .collect(),
            )?;
            let journal = if write_journal {
                Some(
                    MutationJournal::open(&workspace_for_exec)
                        .map_err(|error| trit_host::AgentError::Io(error.to_string()))?,
                )
            } else {
                None
            };
            let claim_for_host = claim.clone();
            Ok(ExecutorSetup {
                tools: wrap_claim(
                    tools,
                    Some(WriteGuard {
                        claim,
                        lease: None,
                        journal,
                    }),
                ),
                write_claim: Some(claim_for_host),
            })
        };

    let turn = TurnSpec {
        task: objective.clone(),
        objective: task,
        constraints: Vec::new(),
        stop_when: Vec::new(),
        min_assertions: 0,
        max_tokens: 0,
    };
    let config = PlanExecuteConfig {
        plan_max_steps,
        exec_max_steps,
        capsule_allowed: vec!["goal".to_owned()],
        capsule_budget,
        workspace_root: Some(workspace.clone()),
    };
    let outcome = run_plan_then_execute_with(
        planner_model,
        planner_tools,
        executor_model,
        executor,
        &turn,
        &config,
    )?;

    let complete = outcome.execution.judgment.is_complete();
    let plan_ref = outcome.plan.reference();
    if output_format == "json" {
        let value = serde_json::json!({
            "plan": outcome.plan,
            "plan_ref": plan_ref,
            "complete": complete,
            "execution": outcome.execution,
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        println!("计划：{plan_ref}");
        print!("{}", outcome.execution.render_markdown());
    }
    if !complete {
        std::process::exit(1);
    }
    Ok(())
}

fn plan_exec_model(
    provider: &str,
    protocol: Protocol,
    script: Option<&Path>,
    flag: &str,
    model_name: Option<&str>,
    tools: Vec<ToolSpec>,
) -> Result<Box<dyn Model>, Box<dyn Error>> {
    if provider == "scripted" {
        let path = script.ok_or_else(|| fail(format!("plan-exec 需要 {flag}")))?;
        let text = std::fs::read_to_string(path)?;
        let proposals: Vec<Proposal> = serde_json::from_str(&text)?;
        return Ok(Box::new(ScriptedModel::new(proposals)));
    }
    let mut config =
        OpenAiConfig::from_env_for(protocol).map_err(|error| fail(error.to_string()))?;
    if let Some(model) = model_name {
        config.model = model.to_owned();
    }
    Ok(Box::new(ProviderModel::with_tools(
        OpenAiProvider::new(config),
        tools,
    )))
}

/// 用法：`subagent-run --workspace <dir> --script <proposals.json> [--max-steps N]
///   [--hooks <json> [--allow-hook-commands]]`：钩子为可选项。
/// 可执行子 agent 参考实现。读一个请求帧，按 profile 权限跑一轮，回响应帧。
///
/// 权限映射：`ReadOnly` → `ReadOnlyTools` 包 `LocalTools` 且 `allow_write = false`；
/// `ReadWrite` → 直接用 `LocalTools` 且 `allow_write = true`。响应状态只有
/// `judgment.is_complete()` 为 true 时才是 `Completed`。
/// 子智能体最大嵌套深度：超过即拒绝，避免递归无限派发。
const MAX_SUBAGENT_DEPTH: u32 = 8;
/// 单次 fanout 的最大并发 worker；总任务数仍由 tasks 数组长度决定。
const MAX_SUBAGENT_WORKERS: usize = 1024;

/// 用法：`subagent-fanout --workspace <dir> --agents codex,claude-code [--tasks <json|->]
///   [--workers N] [--depth N] [--min-free-memory-mb N] [--timeout-ms N] [--dry-run]`
///
/// 并行驱动外部编码智能体 CLI；每个任务可指定 `agent`，否则按 `--agents` 轮转。
/// 汇总结果与异议（dissent）；异议必须由调用方显式处理，不能静默丢弃。
fn run_subagent_fanout(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut workspace = PathBuf::from(".");
    let mut agents = String::from("codex");
    let mut tasks_path: Option<PathBuf> = None;
    let mut workers = 2usize;
    let mut depth: u32 = std::env::var("TRIT_SUBAGENT_DEPTH")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(1);
    let mut timeout_ms: u64 = 900_000;
    let mut min_free_memory_mb: u64 = trit_host::MIN_FREE_MEMORY_BYTES / (1024 * 1024);
    let mut dry_run = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--workspace" => workspace = PathBuf::from(next(&mut args, "--workspace")?),
            "--agents" => agents = next(&mut args, "--agents")?,
            "--tasks" => tasks_path = Some(PathBuf::from(next(&mut args, "--tasks")?)),
            "--workers" => workers = next(&mut args, "--workers")?.parse()?,
            "--depth" => depth = next(&mut args, "--depth")?.parse()?,
            "--timeout-ms" => timeout_ms = next(&mut args, "--timeout-ms")?.parse()?,
            "--min-free-memory-mb" => {
                min_free_memory_mb = next(&mut args, "--min-free-memory-mb")?.parse()?
            }
            "--dry-run" => dry_run = true,
            other => return Err(fail(format!("unknown subagent-fanout argument: {other}"))),
        }
    }
    if !(1..=MAX_SUBAGENT_DEPTH).contains(&depth) {
        return Err(fail(format!(
            "subagent 深度 {depth} 必须在 1..={MAX_SUBAGENT_DEPTH} 之间"
        )));
    }
    if min_free_memory_mb == 0 {
        return Err(fail("--min-free-memory-mb 必须为正数"));
    }
    // 并发上限：避免一个 --workers 参数就开上千线程。
    let workers = workers.clamp(1, MAX_SUBAGENT_WORKERS);
    let specs: Vec<_> = agents
        .split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(|id| {
            trit_host::CliAgentSpec::resolve(id).ok_or_else(|| {
                fail(format!(
                    "unknown subagent backend {id}; supported: {:?}",
                    trit_host::CliAgentSpec::ids()
                ))
            })
        })
        .collect::<Result<_, _>>()?;
    if specs.is_empty() {
        return Err(fail("subagent-fanout requires --agents"));
    }

    let text = match tasks_path.as_ref() {
        Some(path) => std::fs::read_to_string(path)?,
        None => {
            let mut buffer = String::new();
            std::io::stdin().read_to_string(&mut buffer)?;
            buffer
        }
    };
    let raw: serde_json::Value = serde_json::from_str(&text)?;
    let mut tasks: Vec<(String, String, Option<String>)> = Vec::new();
    for item in raw
        .as_array()
        .ok_or_else(|| fail("subagent-fanout tasks must be a JSON array"))?
    {
        let id = item
            .get("id")
            .and_then(|value| value.as_str())
            .ok_or_else(|| fail("缺少 task id"))?
            .to_owned();
        let prompt = item
            .get("prompt")
            .and_then(|value| value.as_str())
            .ok_or_else(|| fail("task prompt required"))?
            .to_owned();
        let agent = item
            .get("agent")
            .and_then(|value| value.as_str())
            .map(str::to_owned);
        tasks.push((id, prompt, agent));
    }
    if tasks.is_empty() {
        return Err(fail("subagent-fanout requires at least one task"));
    }

    let memory_policy = trit_host::MemoryPolicy::default()
        .with_min_free_bytes(min_free_memory_mb.saturating_mul(1024 * 1024));
    let memory = trit_host::SystemMemory::read();
    let memory_required = memory_policy.required_bytes(1);
    if !dry_run {
        memory_policy
            .check(memory.available_bytes, 1)
            .map_err(|error| fail(error.to_string()))?;
    }

    if dry_run {
        let mut plan = Vec::new();
        for (index, (id, prompt, agent)) in tasks.iter().enumerate() {
            let spec = match agent.as_deref() {
                Some(id) => trit_host::CliAgentSpec::resolve(id)
                    .ok_or_else(|| fail(format!("unknown subagent backend {id}")))?,
                None => specs[index % specs.len()],
            };
            let wrapped = trit_host::prompts::subagent_prompt(prompt);
            let (program, argv, stdin) = spec.command(&wrapped);
            // dry-run 的输出会进日志与远程回包：prompt 正文不外泄，只留长度。
            // 比对的必须是实际传给 argv 的那个字符串（已包外壳），否则外壳一加就再也匹配不上，
            // 正文直接进日志。
            let mut shown = argv.clone();
            if stdin.is_none()
                && shown.last().map(String::as_str) == Some(wrapped.as_str())
                && !shown.is_empty()
            {
                let last = shown.len() - 1;
                shown[last] = format!("<prompt 正文已隐藏，{} 字节>", wrapped.len());
            }
            plan.push(serde_json::json!({
                "id": id,
                "agent": spec.id,
                "program": program,
                "args": shown,
                "stdin": stdin.is_some(),
                "depth": depth,
                "child_depth": depth.saturating_sub(1),
            }));
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "plan": plan,
                "workers": workers,
                "depth": depth,
                "memory": {
                    "available_bytes": memory.available_bytes,
                    "required_bytes": memory_required,
                    "ok": memory.available_bytes.is_some_and(|available| available >= memory_required),
                },
            }))?
        );
        return Ok(());
    }

    let timeout = std::time::Duration::from_millis(timeout_ms);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let slots: Vec<std::sync::Mutex<Option<serde_json::Value>>> =
        tasks.iter().map(|_| std::sync::Mutex::new(None)).collect();
    let python_before = trit_host::subagent_cli::snapshot_python_files(&workspace);
    let lane = workers.max(1).min(tasks.len());
    std::thread::scope(|scope| {
        for _ in 0..lane {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let Some((id, prompt, agent)) = tasks.get(index) else {
                        break;
                    };
                    let spec = match agent.as_deref() {
                        Some(agent_id) => match trit_host::CliAgentSpec::resolve(agent_id) {
                            Some(spec) => spec,
                            None => {
                                if let Ok(mut slot) = slots[index].lock() {
                                    *slot = Some(serde_json::json!({
                                        "id": id,
                                        "agent": agent_id,
                                        "error": format!("unknown backend {agent_id}"),
                                    }));
                                }
                                continue;
                            }
                        },
                        None => specs[index % specs.len()],
                    };
                    let extra_env = [
                        (
                            "TRIT_SUBAGENT_DEPTH".to_owned(),
                            depth.saturating_sub(1).to_string(),
                        ),
                        ("TRIT_AGENT_ALIAS".to_owned(), id.clone()),
                        ("TRIT_AGENT_TIER".to_owned(), "strong".to_owned()),
                    ];
                    let value = match trit_host::run_cli_agent_with_env(
                        spec,
                        &trit_host::prompts::subagent_prompt(prompt),
                        &workspace,
                        timeout,
                        &extra_env,
                    ) {
                        Ok(run) => serde_json::json!({
                            "id": id,
                            "agent": spec.id,
                            "exit": run.exit,
                            "timed_out": run.timed_out,
                            "content_chars": run.content.chars().count(),
                            "dissent": run.dissent,
                            "stderr_tail": run.stderr_tail,
                        }),
                        Err(error) => serde_json::json!({
                            "id": id,
                            "agent": spec.id,
                            "error": error.to_string(),
                        }),
                    };
                    if let Ok(mut slot) = slots[index].lock() {
                        *slot = Some(value);
                    }
                }
            });
        }
    });
    let results: Vec<serde_json::Value> = slots
        .into_iter()
        .filter_map(|slot| slot.into_inner().unwrap_or(None))
        .collect();
    // 外部 CLI 直接改盘无法在写入时拦截：跑完对比快照，非测试 .py 视为违规。
    let changed = trit_host::subagent_cli::changed_python_files(
        &python_before,
        &trit_host::subagent_cli::snapshot_python_files(&workspace),
    );
    let violations = trit_host::tech_stack::violations(&changed);
    let dissents: Vec<serde_json::Value> = results
        .iter()
        .filter(|result| result.get("dissent").is_some_and(|value| !value.is_null()))
        .map(|result| {
            serde_json::json!({
                "task": result.get("id"),
                "dissent": result.get("dissent"),
            })
        })
        .collect();
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "results": results,
            "dissents": dissents,
            "workers": workers,
            "depth": depth,
            "memory": {
                "available_bytes": memory.available_bytes,
                "required_bytes": memory_required,
                "ok": true,
            },
            "violations": violations.clone(),
        }))?
    );
    if !violations.is_empty() {
        return Err(fail(format!(
            "external subagents wrote {} non-test Python path(s): {}",
            violations.len(),
            violations.join(", ")
        )));
    }
    Ok(())
}

/// `agent-plan --machines <machines.json> --count N`：按远程机容量生成分配计划。
///
/// 输入是一个 `RemoteMachine` 数组；输出是每台机器分到多少 agent、分配后还剩多少
/// 容量。计划里只出现 endpoint URL，bearer token 留在进程内，不落输出。
fn run_agent_plan(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut machines_path: Option<PathBuf> = None;
    let mut count: Option<usize> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--machines" => machines_path = Some(PathBuf::from(next(&mut args, "--machines")?)),
            "--count" => count = Some(next(&mut args, "--count")?.parse()?),
            other => return Err(fail(format!("未知 agent-plan 参数：{other}"))),
        }
    }
    let machines_path = machines_path.ok_or_else(|| fail("agent-plan 需要 --machines"))?;
    let count = count.ok_or_else(|| fail("agent-plan 需要 --count"))?;
    let text = std::fs::read_to_string(&machines_path)?;
    let machines: Vec<trit_host::RemoteMachine> = serde_json::from_str(&text)
        .map_err(|error| fail(format!("agent-plan 的 machines JSON：{error}")))?;
    let mut directory = trit_host::MachineDirectory::new(machines)
        .map_err(|error| fail(format!("agent-plan 失败：{error}")))?;
    let plans = directory
        .plan(count)
        .map_err(|error| fail(format!("agent-plan 失败：{error}")))?;
    let report = serde_json::json!({
        "requested": count,
        "total_capacity": directory.total_capacity(),
        "total_allocated": directory.total_allocated(),
        "available": directory.available(),
        "machines": plans,
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

fn parse_agent_state(value: &str) -> Result<trit_host::RemoteAgentState, Box<dyn Error>> {
    match value {
        "running" => Ok(trit_host::RemoteAgentState::Running),
        "completed" => Ok(trit_host::RemoteAgentState::Completed),
        "failed" => Ok(trit_host::RemoteAgentState::Failed),
        "aborted" => Ok(trit_host::RemoteAgentState::Aborted),
        "deferred" => Ok(trit_host::RemoteAgentState::Deferred),
        other => Err(fail(format!("未知 agent 状态：{other}"))),
    }
}

/// `agent-list --endpoint <url> [--token <token>] [--timeout N]
///   [--offset N] [--after <agent_id>] [--limit N] [--state running|completed|failed|aborted|deferred]`
///
/// 只取一页；输出与服务端 `/agents/page` 相同的
/// `{total, offset, limit, after, next_after, has_more, records}`。
fn run_agent_list(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut endpoint: Option<String> = None;
    let mut token: Option<String> = None;
    let mut timeout_secs = 30u64;
    let mut offset = 0usize;
    let mut after: Option<String> = None;
    let mut limit = trit_host::DEFAULT_AGENT_PAGE_LIMIT;
    let mut state = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--endpoint" => endpoint = Some(next(&mut args, "--endpoint")?),
            "--token" => token = Some(next(&mut args, "--token")?),
            "--timeout" => timeout_secs = next(&mut args, "--timeout")?.parse()?,
            "--offset" => offset = next(&mut args, "--offset")?.parse()?,
            "--after" => after = Some(next(&mut args, "--after")?),
            "--limit" => limit = next(&mut args, "--limit")?.parse()?,
            "--state" => state = Some(parse_agent_state(&next(&mut args, "--state")?)?),
            other => return Err(fail(format!("未知 agent-list 参数：{other}"))),
        }
    }
    let endpoint_url = endpoint.ok_or_else(|| fail("agent-list 需要 --endpoint"))?;
    if limit == 0 || limit > trit_host::MAX_AGENT_PAGE_LIMIT {
        return Err(fail(format!(
            "--limit 必须在 1..={}",
            trit_host::MAX_AGENT_PAGE_LIMIT
        )));
    }
    if timeout_secs == 0 {
        return Err(fail("--timeout 必须为正数"));
    }
    if after.is_some() && offset != 0 {
        return Err(fail("--offset 与 --after 互斥"));
    }
    let endpoint = trit_orch::RemoteEndpoint {
        url: endpoint_url,
        auth_token: token,
        timeout_secs,
    };
    endpoint
        .validate()
        .map_err(|error| fail(format!("agent-list 端点：{error}")))?;
    let page = match after.as_deref() {
        Some(cursor) => {
            trit_host::fetch_remote_agent_page_after(&endpoint, Some(cursor), limit, state)
        }
        None => trit_host::fetch_remote_agent_page(&endpoint, offset, limit, state),
    }
    .map_err(|error| fail(format!("agent-list 失败：{error}")))?;
    println!("{}", serde_json::to_string_pretty(&page)?);
    Ok(())
}

/// `agent-sync --machines <machines.json> [--out <path>]`
///
/// 主计算机的只读聚合：按机器逐页读 `/agents/page`，再读 `/agents/quota`，
/// 校验每条 `agent_id` 的 machine_id/epoch 与来源机器一致，最后输出一张全局表。
/// 单机失败不会抹掉其他机器的记录，失败原因留在 `machines[*].error`。
fn run_agent_sync(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut machines_path: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--machines" => machines_path = Some(PathBuf::from(next(&mut args, "--machines")?)),
            "--out" => out = Some(PathBuf::from(next(&mut args, "--out")?)),
            other => return Err(fail(format!("未知 agent-sync 参数：{other}"))),
        }
    }
    let machines_path = machines_path.ok_or_else(|| fail("agent-sync 需要 --machines"))?;
    let text = std::fs::read_to_string(&machines_path)?;
    let machines: Vec<trit_host::RemoteMachine> = serde_json::from_str(&text)
        .map_err(|error| fail(format!("agent-sync 的 machines JSON：{error}")))?;
    // 复用目录校验：重复 machine_id、非法 endpoint 在这里就失败，而不是等聚合到一半。
    trit_host::MachineDirectory::new(machines.clone())
        .map_err(|error| fail(format!("agent-sync 失败：{error}")))?;
    let snapshot = trit_host::sync_agent_fleet(&machines)
        .map_err(|error| fail(format!("agent-sync 失败：{error}")))?;
    let json = serde_json::to_string_pretty(&snapshot)?;
    if let Some(path) = out {
        std::fs::write(&path, format!("{json}\n"))?;
        eprintln!(
            "agent-sync：已把 {} 条记录从 {} 台机器写到 {}",
            snapshot.total,
            snapshot.machines.len(),
            path.display()
        );
    } else {
        println!("{json}");
    }
    Ok(())
}

/// `agent-artifacts --endpoint <url> --agent-id <16hex> [--out <dir>] [--path <relative>]`
///
/// 先读远端 manifest，再按 manifest 下载。主计算机落盘前会重新做一次相对路径
/// 检查，拒绝 `..`、绝对路径和反斜杠；下载走断点续传和并行文件 worker，完成一个
/// 文件才 rename 到目标。`shared: true` 的 workspace 落到 `<out>/_shared/mXXXX/workspace`，
/// 多个 agent 共用缓存。
fn run_agent_artifacts(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut endpoint_url: Option<String> = None;
    let mut token: Option<String> = None;
    let mut timeout_secs = 30u64;
    let mut agent_id: Option<String> = None;
    let mut out: Option<PathBuf> = None;
    let mut path: Option<String> = None;
    let mut force = false;
    let mut max_bytes = trit_host::DEFAULT_ARTIFACT_DOWNLOAD_BYTES;
    let mut workers = 4usize;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--endpoint" => endpoint_url = Some(next(&mut args, "--endpoint")?),
            "--token" => token = Some(next(&mut args, "--token")?),
            "--timeout" => timeout_secs = next(&mut args, "--timeout")?.parse()?,
            "--agent-id" => agent_id = Some(next(&mut args, "--agent-id")?),
            "--out" => out = Some(PathBuf::from(next(&mut args, "--out")?)),
            "--path" => path = Some(next(&mut args, "--path")?),
            "--force" => force = true,
            "--max-bytes" => max_bytes = next(&mut args, "--max-bytes")?.parse()?,
            "--workers" => workers = next(&mut args, "--workers")?.parse()?,
            other => return Err(fail(format!("未知 agent-artifacts 参数：{other}"))),
        }
    }
    let endpoint_url = endpoint_url.ok_or_else(|| fail("agent-artifacts 需要 --endpoint"))?;
    let agent_id = agent_id.ok_or_else(|| fail("agent-artifacts 需要 --agent-id"))?;
    if timeout_secs == 0 {
        return Err(fail("--timeout 必须为正数"));
    }
    if max_bytes == 0 {
        return Err(fail("--max-bytes 必须为正数"));
    }
    if !(1..=trit_host::MAX_ARTIFACT_DOWNLOAD_WORKERS).contains(&workers) {
        return Err(fail(format!(
            "--workers 必须在 1..={}",
            trit_host::MAX_ARTIFACT_DOWNLOAD_WORKERS
        )));
    }
    if path.is_some() && out.is_none() {
        return Err(fail("--path 需要 --out"));
    }
    let endpoint = trit_orch::RemoteEndpoint {
        url: endpoint_url,
        auth_token: token,
        timeout_secs,
    };
    endpoint
        .validate()
        .map_err(|error| fail(format!("agent-artifacts 端点：{error}")))?;
    let manifest = trit_host::fetch_remote_agent_workspace(&endpoint, &agent_id)
        .map_err(|error| fail(format!("agent-artifacts 清单：{error}")))?;
    let Some(out) = out else {
        println!("{}", serde_json::to_string_pretty(&manifest)?);
        return Ok(());
    };
    let target = if manifest.shared {
        let machine_id = trit_host::AgentId::parse_hex(&agent_id)
            .map_err(|error| fail(format!("非法 agent id {agent_id}：{error}")))?
            .machine_id();
        out.join("_shared")
            .join(format!("m{machine_id:04}"))
            .join("workspace")
    } else {
        out.join(&agent_id)
    };
    if !force && !manifest.shared && target.exists() {
        let empty = target
            .read_dir()
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(false);
        if !empty {
            return Err(fail(format!(
                "{} 已存在且非空；加 --force 覆盖",
                target.display()
            )));
        }
    }
    let selected: Vec<trit_host::RemoteArtifactFile> = match path.as_deref() {
        Some(path) => {
            let Some(file) = manifest.files.iter().find(|file| file.path == path) else {
                return Err(fail(format!("{} 不在 workspace manifest 里", path)));
            };
            vec![file.clone()]
        }
        None => manifest.files.clone(),
    };
    let download = trit_host::download_remote_artifact_batch_with_options(
        &endpoint,
        &agent_id,
        &target,
        trit_host::RemoteArtifactBatch {
            files: &selected,
            shared: manifest.shared,
            truncated: manifest.truncated,
            mirror: path.is_none() && !manifest.truncated,
        },
        max_bytes,
        workers,
        !force,
    )
    .map_err(|error| fail(format!("下载 workspace 产物：{error}")))?;
    let written: Vec<serde_json::Value> = download
        .files
        .iter()
        .map(|file| {
            serde_json::json!({
                "path": file.path,
                "bytes": file.bytes,
            })
        })
        .collect();
    let report = serde_json::json!({
        "agent_id": agent_id,
        "out": download.directory.display().to_string(),
        "files": written,
        "total_bytes": download.total_bytes,
        "downloaded_bytes": download.downloaded_bytes,
        "reused": download.reused,
        "removed": download.removed,
        "truncated": download.truncated,
        "shared": download.shared,
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

/// `agent-run --machines <machines.json> --count N [--task <id>] [--epoch N]
///   [--goal <text>] [--workers N] [--parent-id <hex>] [--depth N] [--tier ...]
///   [--access read-only|read-write] [--write-root <relative>] [--apply] [--verify]
///   [--results-dir <dir>] [--results-artifact-max-bytes N] [--results-artifact-workers N]`
///
/// 默认只做 dry-run：把容量计划展开成每台机器的任务清单。加 `--apply` 后按
/// `MachineDirectory` 的计划，把每个 agent 作为一个 subagent 帧 POST 到对应端点。
/// 加 `--verify` 后再按页读远端 `/agents/page`，逐个核对派发的 agent_id 是否已挂进树。
/// 配 `--results-dir` 时逐 agent 落盘回包内容、stderr sidecar 和工作区产物。
/// 任务 profile 默认只读；显式 `--access read-write` + `--write-root` 才允许子机写工作区。
/// 远程机必须跑同一版本的 `trit-host`（`remote-echo` / `remote-exec` / `serve`）。
fn run_agent_run(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut machines_path: Option<PathBuf> = None;
    let mut count: Option<usize> = None;
    let mut base_task = String::from("agent");
    let mut epoch: u64 = 1;
    let mut goal = String::from("remote agent");
    let mut workers = 8usize;
    let mut apply = false;
    let mut parent_id: Option<String> = None;
    let mut depth: u32 = 1;
    let mut tier = String::from("strong");
    let mut verify = false;
    let mut results_dir: Option<PathBuf> = None;
    let mut artifact_max_bytes = trit_host::DEFAULT_ARTIFACT_DOWNLOAD_BYTES;
    let mut artifact_workers = 4usize;
    let mut access = String::from("read-only");
    let mut write_roots: Vec<String> = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--machines" => machines_path = Some(PathBuf::from(next(&mut args, "--machines")?)),
            "--count" => count = Some(next(&mut args, "--count")?.parse()?),
            "--task" => base_task = next(&mut args, "--task")?,
            "--epoch" => epoch = next(&mut args, "--epoch")?.parse()?,
            "--goal" => goal = next(&mut args, "--goal")?,
            "--workers" => workers = next(&mut args, "--workers")?.parse()?,
            "--parent-id" => parent_id = Some(next(&mut args, "--parent-id")?),
            "--depth" => depth = next(&mut args, "--depth")?.parse()?,
            "--tier" => tier = next(&mut args, "--tier")?,
            "--access" => access = next(&mut args, "--access")?,
            "--write-root" => write_roots.push(next(&mut args, "--write-root")?),
            "--verify" => verify = true,
            "--results-dir" => results_dir = Some(PathBuf::from(next(&mut args, "--results-dir")?)),
            "--results-artifact-max-bytes" => {
                artifact_max_bytes = next(&mut args, "--results-artifact-max-bytes")?.parse()?
            }
            "--results-artifact-workers" => {
                artifact_workers = next(&mut args, "--results-artifact-workers")?.parse()?
            }
            "--apply" => apply = true,
            other => return Err(fail(format!("未知 agent-run 参数：{other}"))),
        }
    }
    let machines_path = machines_path.ok_or_else(|| fail("agent-run 需要 --machines"))?;
    let count = count.ok_or_else(|| fail("agent-run 需要 --count"))?;
    if base_task.trim().is_empty() {
        return Err(fail("--task 不能为空白"));
    }
    if epoch == 0 {
        return Err(fail("--epoch 必须为正数"));
    }
    if !(1..=64).contains(&depth) {
        return Err(fail("--depth 必须在 1..=64"));
    }
    if !(1..=trit_host::MAX_ARTIFACT_DOWNLOAD_WORKERS).contains(&artifact_workers) {
        return Err(fail(format!(
            "--results-artifact-workers 必须在 1..={}",
            trit_host::MAX_ARTIFACT_DOWNLOAD_WORKERS
        )));
    }
    if !matches!(tier.as_str(), "main" | "strong" | "weak" | "interaction") {
        return Err(fail(format!("未知 --tier：{tier}")));
    }
    let read_write = match access.as_str() {
        "read-only" => {
            if !write_roots.is_empty() {
                return Err(fail("--write-root 需要 --access read-write"));
            }
            false
        }
        "read-write" => {
            if write_roots.is_empty() {
                return Err(fail("--access read-write 至少需要一个 --write-root"));
            }
            true
        }
        other => return Err(fail(format!("未知 --access：{other}"))),
    };
    let probe_profile = trit_orch::SubagentProfile {
        name: "agent-run".into(),
        access: if read_write {
            trit_orch::AccessMode::ReadWrite
        } else {
            trit_orch::AccessMode::ReadOnly
        },
        write_roots: write_roots.clone(),
        tools: if read_write {
            vec!["read_file".into(), "write_file".into()]
        } else {
            vec!["read_file".into()]
        },
        max_tokens: 1,
    };
    probe_profile
        .validate()
        .map_err(|error| fail(format!("agent-run 的 profile：{error}")))?;
    if let Some(parent) = parent_id.as_deref()
        && (parent.len() != 16 || !parent.chars().all(|ch| ch.is_ascii_hexdigit()))
    {
        return Err(fail("--parent-id 必须是 16 位十六进制"));
    }
    if verify && !apply {
        return Err(fail("--verify 需要 --apply"));
    }
    if results_dir.is_some() && !apply {
        return Err(fail("--results-dir 需要 --apply"));
    }
    if let Some(dir) = &results_dir {
        std::fs::create_dir_all(dir)
            .map_err(|error| fail(format!("创建 --results-dir {}：{error}", dir.display())))?;
    }
    let workers = workers.clamp(1, MAX_SUBAGENT_WORKERS);
    let text = std::fs::read_to_string(&machines_path)?;
    let machines: Vec<trit_host::RemoteMachine> = serde_json::from_str(&text)
        .map_err(|error| fail(format!("agent-run 的 machines JSON：{error}")))?;
    let mut directory = trit_host::MachineDirectory::new(machines.clone())
        .map_err(|error| fail(format!("agent-run 失败：{error}")))?;

    // 真实派发前先读远端身份树：把已用容量和已用序号接上，避免第二次
    // agent-run 又从 local_seq=1 开始撞旧记录。dry-run 不联网，保持从 1 预览。
    if apply {
        for machine in &machines {
            let snapshot =
                trit_host::fetch_all_agent_records(&machine.endpoint).map_err(|error| {
                    fail(format!(
                        "agent-run 预置机器 m{:04}：{error}",
                        machine.machine_id
                    ))
                })?;
            let mut next_seq = 1u64;
            for record in &snapshot {
                let id = trit_host::AgentId::parse_hex(&record.agent_id).map_err(|error| {
                    fail(format!(
                        "agent-run 预置机器 m{:04}：非法 agent id {}：{error}",
                        machine.machine_id, record.agent_id
                    ))
                })?;
                if id.machine_id() == machine.machine_id
                    && id.kernel_epoch() == machine.kernel_epoch
                {
                    next_seq = next_seq.max(id.sequence() as u64 + 1);
                }
            }
            directory
                .seed_usage(
                    machine.machine_id,
                    snapshot
                        .iter()
                        .filter(|record| record.state.is_active())
                        .count(),
                    next_seq,
                )
                .map_err(|error| {
                    fail(format!(
                        "agent-run 预置机器 m{:04}：{error}",
                        machine.machine_id
                    ))
                })?;
        }
    }

    let plans = directory
        .plan(count)
        .map_err(|error| fail(format!("agent-run 失败：{error}")))?;

    // 先按机器记录数量，再跨机交替展开：任务名按实际派发顺序递增，
    // worker 不会先把第一台机器打满。
    let mut per_machine: Vec<(u16, u16, trit_orch::RemoteEndpoint, usize, u64)> = Vec::new();
    for plan in &plans {
        let endpoint = directory
            .endpoint(plan.machine_id)
            .ok_or_else(|| fail(format!("机器 {} 没有 endpoint", plan.machine_id)))?
            .clone();
        // 本次计划在这台机器命名空间里的起始序号；主节点保留 0。
        per_machine.push((
            plan.machine_id,
            plan.kernel_epoch,
            endpoint,
            plan.count,
            plan.start_seq,
        ));
    }
    let max_tasks = per_machine
        .iter()
        .map(|(_, _, _, count, _)| *count)
        .max()
        .unwrap_or(0);

    // 服务端实际配额可能小于 machines.json 的 max_agents（例如启动时 --max-agents 调小）。
    // 派发前逐台核对，任何一台接不下整批就整批失败，不产生半份派发。
    let mut quotas = Vec::new();
    if apply {
        for plan in &plans {
            let endpoint = directory
                .endpoint(plan.machine_id)
                .ok_or_else(|| fail(format!("机器 {} 没有 endpoint", plan.machine_id)))?;
            let quota = trit_host::fetch_remote_agent_quota(endpoint).map_err(|error| {
                fail(format!(
                    "agent-run 配额机器 m{:04}：{error}",
                    plan.machine_id
                ))
            })?;
            if !quota.can_admit(plan.count) {
                return Err(fail(format!(
                    "agent-run 配额机器 m{:04}：计划 {} 超出远端配额 \
                     （活动 {}/{}，记录 {}/{}）",
                    plan.machine_id,
                    plan.count,
                    quota.active,
                    quota.max_active,
                    quota.records,
                    quota.max_records
                )));
            }
            quotas.push(serde_json::json!({
                "machine_id": plan.machine_id,
                "requested": plan.count,
                "active": quota.active,
                "max_active": quota.max_active,
                "records": quota.records,
                "max_records": quota.max_records,
                "terminal": quota.terminal,
                "terminal_limit": quota.terminal_limit,
                "terminal_over_limit": quota.terminal_over_limit,
            }));
        }
    }

    let mut assignments: Vec<(
        u16,
        String,
        trit_orch::RemoteEndpoint,
        trit_orch::SubagentIdentity,
    )> = Vec::with_capacity(count);
    let mut sequence = 0usize;
    for index in 0..max_tasks {
        for (machine_id, kernel_epoch, endpoint, machine_count, start_seq) in &per_machine {
            if index < *machine_count {
                sequence += 1;
                let local_seq = start_seq
                    .checked_add(index as u64)
                    .and_then(|value| u32::try_from(value).ok())
                    .ok_or_else(|| {
                        fail(format!("agent-run 机器 m{machine_id:04}：本机序号已用尽"))
                    })?;
                let agent_id =
                    trit_host::AgentId::from_parts(*machine_id, *kernel_epoch, local_seq).hex();
                let identity = trit_orch::SubagentIdentity {
                    agent_id,
                    parent_id: parent_id.clone(),
                    depth,
                    tier: tier.clone(),
                };
                identity
                    .validate()
                    .map_err(|error| fail(format!("agent-run 身份：{error}")))?;
                assignments.push((
                    *machine_id,
                    format!("{base_task}-{sequence:04}"),
                    endpoint.clone(),
                    identity,
                ));
            }
        }
    }

    // 验证阶段按机器重新算一遍预期 ID；不依赖已被 worker 移走的 assignments。
    let mut expected: Vec<(u16, trit_orch::RemoteEndpoint, Vec<String>)> = Vec::new();
    for (machine_id, kernel_epoch, endpoint, machine_count, start_seq) in &per_machine {
        let mut ids = Vec::with_capacity(*machine_count);
        for index in 0..*machine_count {
            let local_seq = start_seq
                .checked_add(index as u64)
                .and_then(|value| u32::try_from(value).ok())
                .ok_or_else(|| fail(format!("agent-run 机器 m{machine_id:04}：本机序号已用尽")))?;
            ids.push(trit_host::AgentId::from_parts(*machine_id, *kernel_epoch, local_seq).hex());
        }
        expected.push((*machine_id, endpoint.clone(), ids));
    }

    if !apply {
        let preview: Vec<_> = assignments
            .iter()
            .map(|(machine_id, task, _, identity)| {
                serde_json::json!({
                    "machine_id": machine_id,
                    "task": task,
                    "agent_id": identity.agent_id,
                    "parent_id": identity.parent_id,
                    "depth": identity.depth,
                    "tier": identity.tier,
                })
            })
            .collect();
        let report = serde_json::json!({
            "dry_run": true,
            "requested": count,
            "total_capacity": directory.total_capacity(),
            "total_allocated": directory.total_allocated(),
            "available": directory.available(),
            "machines": plans,
            "tasks": preview,
        });
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    // 截断 goal，和 remote_request_for 的 capsule 预算保持一致。
    if goal.chars().count() > 256 {
        goal = goal.chars().take(256).collect();
    }
    let capsule = trit_orch::ContextCapsule::inherit(
        vec![trit_orch::CapsuleEntry {
            key: "goal".into(),
            value: goal,
        }],
        &["goal"],
        512,
    )
    .map_err(|error| fail(format!("agent-run 目标：{error}")))?;

    let total = assignments.len();
    let queue = std::sync::Arc::new(std::sync::Mutex::new(
        assignments
            .into_iter()
            .collect::<std::collections::VecDeque<_>>(),
    ));
    let results = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let write_roots = std::sync::Arc::new(write_roots);
    let mut handles = Vec::new();
    for _ in 0..workers.min(total) {
        let queue = std::sync::Arc::clone(&queue);
        let results = std::sync::Arc::clone(&results);
        let capsule = capsule.clone();
        let results_dir = results_dir.clone();
        let write_roots = std::sync::Arc::clone(&write_roots);
        let artifact_max_bytes = artifact_max_bytes;
        handles.push(std::thread::spawn(move || {
            loop {
                let next = match queue.lock() {
                    Ok(mut queue) => queue.pop_front(),
                    Err(_) => None,
                };
                let Some((machine_id, task, endpoint, identity)) = next else {
                    break;
                };
                let agent_id = identity.agent_id.clone();
                let profile = trit_orch::SubagentProfile {
                    name: format!("{task}@m{machine_id:04}"),
                    access: if read_write {
                        trit_orch::AccessMode::ReadWrite
                    } else {
                        trit_orch::AccessMode::ReadOnly
                    },
                    write_roots: if read_write {
                        (*write_roots).clone()
                    } else {
                        Vec::new()
                    },
                    tools: if read_write {
                        vec!["read_file".into(), "write_file".into()]
                    } else {
                        vec!["read_file".into()]
                    },
                    max_tokens: 4096,
                };
                let request = trit_orch::SubagentRequest {
                    task: task.clone(),
                    epoch,
                    capsule: capsule.clone(),
                    profile,
                    identity: Some(identity),
                };
                // 用 agent_id 作为幂等作用域：同一个任务名在不同批次的 ID 不同，
                // 不能被服务端内存缓存当成同一次执行；同时让每个 agent 有独立工作目录。
                let value = match trit_host::run_remote_subagent_reply_scoped(
                    &endpoint,
                    &request,
                    None,
                    Some(&agent_id),
                ) {
                    Ok(reply) => {
                        let completed =
                            matches!(reply.result.status, trit_orch::DelegationStatus::Completed);
                        // stderr 不在回包协议里；配了结果目录就顺带问服务端要 sidecar。
                        // 工作区产物同样走独立端点，总量受 `--results-artifact-max-bytes`
                        // 约束；两者都 best-effort，失败只记报告，不推翻任务结果。
                        let stderr = results_dir
                            .as_deref()
                            .map(|_| trit_host::fetch_remote_agent_stderr(&endpoint, &agent_id));
                        let artifacts = results_dir.as_deref().map(|dir| {
                            if artifact_max_bytes == 0 {
                                Ok(None)
                            } else {
                                let target = dir.join(&agent_id).join("workspace");
                                let shared = dir
                                    .join("_shared")
                                    .join(format!("m{machine_id:04}"))
                                    .join("workspace");
                                trit_host::download_remote_agent_workspace_with_options(
                                    &endpoint,
                                    &agent_id,
                                    &target,
                                    Some(&shared),
                                    artifact_max_bytes,
                                    artifact_workers,
                                )
                            }
                        });
                        let artifact_ref = artifacts
                            .as_ref()
                            .and_then(|result| result.as_ref().ok())
                            .and_then(|result| result.as_ref());
                        let artifact_error = artifacts
                            .as_ref()
                            .and_then(|result| result.as_ref().err())
                            .map(|error| error.to_string());
                        let persisted = results_dir.as_deref().map(|dir| {
                            let bytes = match stderr.as_ref() {
                                Some(Ok(Some(bytes))) => Some(bytes.as_slice()),
                                _ => None,
                            };
                            persist_agent_result(
                                dir,
                                AgentResultPersist {
                                    machine_id,
                                    task: &task,
                                    agent_id: &agent_id,
                                    reply: &reply,
                                    stderr: bytes,
                                    artifacts: artifact_ref,
                                    artifact_error: artifact_error.as_deref(),
                                },
                            )
                        });
                        let mut value = serde_json::json!({
                            "machine_id": machine_id,
                            "task": task,
                            "agent_id": agent_id,
                            "completed": completed,
                            "status": reply.result.status,
                            "digest": reply.result.digest,
                            "tokens": reply.result.tokens,
                            "model": reply.model,
                            "usage": reply.usage,
                            "content_bytes": reply.content.len(),
                            "lease_lost": reply.lease_lost,
                            "deadline_exceeded": reply.deadline_exceeded,
                        });
                        match stderr.as_ref() {
                            Some(Ok(Some(bytes))) => {
                                value["stderr_bytes"] = serde_json::json!(bytes.len());
                            }
                            Some(Err(error)) => {
                                value["stderr_error"] =
                                    serde_json::Value::String(error.to_string());
                            }
                            _ => {}
                        }
                        if let Some(artifacts) = artifact_ref {
                            value["artifact_files"] = serde_json::json!(artifacts.files.len());
                            value["artifact_bytes"] = serde_json::json!(artifacts.total_bytes);
                            value["artifact_downloaded_bytes"] =
                                serde_json::json!(artifacts.downloaded_bytes);
                            value["artifact_reused"] = serde_json::json!(artifacts.reused);
                            value["artifact_removed"] = serde_json::json!(artifacts.removed);
                            value["artifact_path"] = serde_json::Value::String(
                                artifact_relative_path(machine_id, artifacts.shared),
                            );
                            value["artifact_truncated"] = serde_json::json!(artifacts.truncated);
                            value["artifact_shared"] = serde_json::json!(artifacts.shared);
                        }
                        if let Some(error) = artifact_error.as_deref() {
                            value["artifact_error"] = serde_json::Value::String(error.into());
                        }
                        if let Some(Err(error)) = persisted {
                            value["persist_error"] = serde_json::Value::String(error.to_string());
                        }
                        value
                    }
                    Err(error) => {
                        let message = error.to_string();
                        if let Some(dir) = results_dir.as_deref() {
                            let _ =
                                persist_agent_error(dir, machine_id, &task, &agent_id, &message);
                        }
                        serde_json::json!({
                            "machine_id": machine_id,
                            "task": task,
                            "agent_id": agent_id,
                            "completed": false,
                            "error": message,
                        })
                    }
                };
                if let Ok(mut results) = results.lock() {
                    results.push(value);
                }
            }
        }));
    }
    for handle in handles {
        if handle.join().is_err() {
            return Err(fail("agent-run worker 崩溃"));
        }
    }
    let mut results = std::sync::Arc::try_unwrap(results)
        .map_err(|_| fail("agent-run 结果仍被共享"))?
        .into_inner()
        .map_err(|_| fail("agent-run 结果已中毒"))?;
    results.sort_by(|left, right| {
        let left = (
            left["machine_id"].as_u64(),
            left["task"].as_str().unwrap_or_default(),
        );
        let right = (
            right["machine_id"].as_u64(),
            right["task"].as_str().unwrap_or_default(),
        );
        left.cmp(&right)
    });
    let completed = results
        .iter()
        .filter(|value| value["completed"].as_bool() == Some(true))
        .count();
    let persist_errors = results
        .iter()
        .filter(|value| value.get("persist_error").is_some())
        .count();
    let stderr_errors = results
        .iter()
        .filter(|value| value.get("stderr_error").is_some())
        .count();
    let artifact_errors = results
        .iter()
        .filter(|value| value.get("artifact_error").is_some())
        .count();
    let artifact_downloaded_bytes = results
        .iter()
        .filter_map(|value| value["artifact_downloaded_bytes"].as_u64())
        .sum::<u64>();
    let artifacts_reused = results
        .iter()
        .filter(|value| value["artifact_reused"].as_bool() == Some(true))
        .count();
    let artifacts_removed = results
        .iter()
        .filter_map(|value| value["artifact_removed"].as_u64())
        .sum::<u64>();
    let mut verified = 0usize;
    if verify {
        for (machine_id, endpoint, ids) in &expected {
            let snapshot = trit_host::fetch_all_agent_records(endpoint)
                .map_err(|error| fail(format!("agent-run 校验机器 m{machine_id:04}：{error}")))?;
            for id in ids {
                if !snapshot.iter().any(|record| record.agent_id == *id) {
                    return Err(fail(format!(
                        "agent-run 校验机器 m{machine_id:04}：agent {id} 不在远端树里"
                    )));
                }
                verified += 1;
            }
        }
    }
    // 一次性命令：所有请求结束后归还计划占用的容量，避免目录状态悬空。
    for plan in &plans {
        directory
            .release(plan.machine_id, plan.count)
            .map_err(|error| fail(format!("agent-run 释放：{error}")))?;
    }
    let report = serde_json::json!({
        "dry_run": false,
        "requested": count,
        "completed": completed,
        "failed": total - completed,
        "verified_agents": if verify { Some(verified) } else { None },
        "total_capacity": directory.total_capacity(),
        "available": directory.available(),
        "quotas": quotas,
        "results_dir": results_dir.as_ref().map(|path| path.display().to_string()),
        "persist_errors": persist_errors,
        "stderr_errors": stderr_errors,
        "artifact_errors": artifact_errors,
        "artifact_max_bytes": artifact_max_bytes,
        "artifact_workers": artifact_workers,
        "artifact_downloaded_bytes": artifact_downloaded_bytes,
        "artifacts_reused": artifacts_reused,
        "artifacts_removed": artifacts_removed,
        "results": results,
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    if persist_errors > 0 {
        return Err(fail(format!(
            "agent-run：{persist_errors} 条结果写不进 --results-dir"
        )));
    }
    if completed != total {
        return Err(fail(format!(
            "agent-run：远端 agent 完成 {completed}/{total}"
        )));
    }
    Ok(())
}

/// 产物目录相对 `<results-dir>/<agent_id>/` 的路径。
fn artifact_relative_path(machine_id: u16, shared: bool) -> String {
    if shared {
        format!("../_shared/m{machine_id:04}/workspace")
    } else {
        "workspace".into()
    }
}

/// `persist_agent_result` 的字段集合；避免把七个上下文参数摊在签名里。
struct AgentResultPersist<'a> {
    machine_id: u16,
    task: &'a str,
    agent_id: &'a str,
    reply: &'a trit_host::RemoteReply,
    stderr: Option<&'a [u8]>,
    artifacts: Option<&'a trit_host::RemoteArtifactDownload>,
    artifact_error: Option<&'a str>,
}

/// 主机侧结果落盘：`<results-dir>/<agent_id>/result.json` + `content.bin`，
/// 有 stderr sidecar 时再加 `stderr.log`，有工作区产物时写到 `workspace/`。
///
/// 先写内容/日志/产物，最后写 `result.json` 作为提交标记；目录名只使用 16 位
/// 十六进制 agent_id，不接受任务名里的路径片段。远程回包已经携带完整内容，
/// 因此主机不需要再向子机拉结果。
fn persist_agent_result(root: &Path, result: AgentResultPersist<'_>) -> std::io::Result<()> {
    let AgentResultPersist {
        machine_id,
        task,
        agent_id,
        reply,
        stderr,
        artifacts,
        artifact_error,
    } = result;
    let dir = root.join(agent_id);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("content.bin"), &reply.content)?;
    let mut value = serde_json::json!({
        "schema": "trit.agent-result.v1",
        "machine_id": machine_id,
        "task": task,
        "agent_id": agent_id,
        "status": reply.result.status,
        "digest": reply.result.digest,
        "tokens": reply.result.tokens,
        "model": reply.model,
        "usage": reply.usage,
        "content_bytes": reply.content.len(),
        "content_path": "content.bin",
        "lease_lost": reply.lease_lost,
        "deadline_exceeded": reply.deadline_exceeded,
    });
    if let Some(stderr) = stderr {
        std::fs::write(dir.join("stderr.log"), stderr)?;
        value["stderr_bytes"] = serde_json::json!(stderr.len());
        value["stderr_path"] = serde_json::Value::String("stderr.log".into());
    }
    if let Some(artifacts) = artifacts {
        value["artifact_files"] = serde_json::json!(artifacts.files.len());
        value["artifact_bytes"] = serde_json::json!(artifacts.total_bytes);
        value["artifact_downloaded_bytes"] = serde_json::json!(artifacts.downloaded_bytes);
        value["artifact_reused"] = serde_json::json!(artifacts.reused);
        value["artifact_removed"] = serde_json::json!(artifacts.removed);
        value["artifact_path"] =
            serde_json::Value::String(artifact_relative_path(machine_id, artifacts.shared));
        value["artifact_truncated"] = serde_json::json!(artifacts.truncated);
        value["artifact_shared"] = serde_json::json!(artifacts.shared);
    }
    if let Some(error) = artifact_error {
        value["artifact_error"] = serde_json::Value::String(error.into());
    }
    write_result_json(&dir.join("result.json"), &value)
}

fn persist_agent_error(
    root: &Path,
    machine_id: u16,
    task: &str,
    agent_id: &str,
    error: &str,
) -> std::io::Result<()> {
    let dir = root.join(agent_id);
    std::fs::create_dir_all(&dir)?;
    let value = serde_json::json!({
        "schema": "trit.agent-result.v1",
        "machine_id": machine_id,
        "task": task,
        "agent_id": agent_id,
        "completed": false,
        "error": error,
    });
    write_result_json(&dir.join("result.json"), &value)
}

fn write_result_json(path: &Path, value: &serde_json::Value) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

fn run_subagent_run(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let mut workspace = PathBuf::from(".");
    let mut script: Option<PathBuf> = None;
    let mut max_steps = 20usize;
    let mut hooks_path: Option<PathBuf> = None;
    let mut allow_hook_commands = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--workspace" => workspace = PathBuf::from(next(&mut args, "--workspace")?),
            "--script" => script = Some(PathBuf::from(next(&mut args, "--script")?)),
            "--max-steps" => max_steps = next(&mut args, "--max-steps")?.parse()?,
            "--hooks" => hooks_path = Some(PathBuf::from(next(&mut args, "--hooks")?)),
            "--allow-hook-commands" => allow_hook_commands = true,
            other => return Err(fail(format!("subagent-run 未知参数：{other}"))),
        }
    }
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input)?;
    let request: trit_orch::SubagentRequest =
        trit_orch::decode_frame(&mut input)?.ok_or_else(|| fail("subagent-run：没有请求帧"))?;

    let mut config = WorkspaceConfig::new(&workspace);
    config.allow_write = request.profile.access == trit_orch::AccessMode::ReadWrite;
    let local = LocalTools::new(config)?;
    let tools: Box<dyn ToolExecutor> = if request.profile.access == trit_orch::AccessMode::ReadOnly
    {
        Box::new(trit_host::ReadOnlyTools::new(local))
    } else {
        Box::new(local)
    };
    // profile 的工具白名单同样要在执行侧生效。
    let tools: Box<dyn ToolExecutor> = Box::new(trit_host::ToolWhitelist::new(
        tools,
        request.profile.tools.clone(),
    ));
    // profile 的 write_roots 必须在执行侧真正生效：只在 validate() 里检查形状
    // 不够，否则子 agent 仍能写到声明的子树之外。
    let write_guard = if request.profile.access == trit_orch::AccessMode::ReadWrite {
        let claim = WriteClaim::new(
            &workspace,
            request
                .profile
                .write_roots
                .iter()
                .map(PathBuf::from)
                .collect(),
        )
        .map_err(|error| fail(format!("subagent 写入根目录：{error}")))?;
        Some(WriteGuard {
            claim,
            lease: None,
            journal: None,
        })
    } else {
        None
    };
    let claim_for_host = write_guard.as_ref().map(|guard| guard.claim.clone());
    let tools = wrap_claim(tools, write_guard);
    // 子 agent 也受同一份 hook 约束：写在最外层，被拒的调用不产生任何副作用。
    let tools = apply_hooks(
        tools,
        hooks_path
            .as_ref()
            .map(|path| load_hook_registry(path, allow_hook_commands))
            .transpose()?,
    );

    let script_path =
        script.ok_or_else(|| fail("subagent-run requires --script <proposals.json>"))?;
    trit_host::subagent_echo::run_scripted_subagent_echo_to_stdout(
        &request,
        &script_path,
        max_steps,
        &workspace,
        tools,
        claim_for_host,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use trit_host::{
        CacheClass, ContextDocument, ContextKind, ContextRef, ContextScope, Sensitivity,
    };

    #[test]
    fn shared_artifact_path_points_at_machine_cache() {
        assert_eq!(
            artifact_relative_path(7, true),
            "../_shared/m0007/workspace"
        );
        assert_eq!(artifact_relative_path(7, false), "workspace");
    }

    #[test]
    fn loads_context_catalog_json() {
        let entry = ResolvedContext {
            reference: ContextRef {
                id: "doc".into(),
                label: "doc".into(),
                kind: ContextKind::Doc,
                scope: ContextScope::Project,
                project: Some("p1".into()),
                session: None,
                revision: "rev1".into(),
                content_hash: None,
                sensitivity: Sensitivity::Internal,
                cache: CacheClass::DynamicTail,
            },
            document: ContextDocument {
                id: "doc".into(),
                full: "body".into(),
                summary: None,
                tokens: Some(1),
            },
        };
        let path = std::env::temp_dir().join(format!(
            "trit-cli-catalog-{}-{:?}.json",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::write(&path, serde_json::to_string(&vec![entry]).unwrap()).unwrap();
        let catalog = load_context_catalog(&path).unwrap();
        assert_eq!(catalog.len(), 1);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn degrades_alignment_changed_when_git_changed_errors() {
        // 变更集读不出来时放弃自动取值，而不是让门链失败。
        assert_eq!(
            degrade_alignment_changed(Err("git status 返回了非 UTF-8 路径".to_owned())),
            None
        );
        // 不是 git 仓（Ok(None)）与正常读到（Ok(Some)）原样透传。
        assert_eq!(degrade_alignment_changed(Ok(None)), None);
        assert_eq!(
            degrade_alignment_changed(Ok(Some(vec!["a.py".to_owned()]))),
            Some(vec!["a.py".to_owned()])
        );
    }

    #[test]
    fn supervisor_recovery_surfaces_blocked_gate_chain() {
        let path = std::env::temp_dir().join(format!(
            "trit-supervisor-recovery-{}-{:?}.jsonl",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut log = trit_host::SessionLog::open(&path).unwrap();
        log.append(trit_host::SessionEvent::GateChain {
            phase: trit_host::GateChainPhase::Pre,
            status: "blocked".into(),
            exit: 1,
            failed_at: Some("repo".into()),
            failures: 1,
            passed: 0,
            blocked: 1,
            unknown: 0,
            skipped: 2,
            report: None,
        })
        .unwrap();
        let cache = std::sync::Arc::new(std::sync::Mutex::new(trit_host::CacheLedger::default()));
        let recovery = supervisor_recovery(Some(&path), &cache).unwrap();
        assert!(recovery.gate_chain_blocked());
        assert_eq!(
            recovery
                .latest_gate_chain()
                .map(|record| record.status.as_str()),
            Some("blocked")
        );
        let _ = std::fs::remove_file(&path);
    }
}
