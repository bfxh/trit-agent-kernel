//! 共享的 scripted 子 agent 执行路径。
//!
//! `trit-host subagent-run` 与独立发布物 `trit-subagent` 的入口参数、权限装配
//! 各自不同，但“读脚本 → 运行一轮 → 编码 SubagentResponse”必须完全一致。放在
//! 这里，避免两个二进制各抄一份后行为漂移。

use std::io::Write;
use std::path::Path;

use trit_reasonix::TurnSpec;

use crate::{AgentError, AgentHost, Proposal, ScriptedModel, ToolExecutor, WriteClaim};

/// 用已装配好的工具与写声明运行一轮 scripted 子 agent，返回待编码的响应。
///
/// `request` 只借用，不消费；调用方保留自己的请求所有权。脚本解析、turn 组装、
/// `with_write_claim` / `with_evidence_root` 与状态映射都在这里统一处理。
pub fn run_scripted_subagent_echo(
    request: &trit_orch::SubagentRequest,
    script: &Path,
    max_steps: usize,
    workspace: &Path,
    tools: Box<dyn ToolExecutor>,
    write_claim: Option<WriteClaim>,
) -> Result<trit_orch::SubagentResponse, AgentError> {
    let text = std::fs::read_to_string(script)
        .map_err(|error| AgentError::Io(format!("read subagent script: {error}")))?;
    let proposals: Vec<Proposal> = serde_json::from_str(&text)
        .map_err(|error| AgentError::Io(format!("parse subagent script: {error}")))?;
    let model = ScriptedModel::new(proposals);

    let objective = request
        .capsule
        .get("objective")
        .unwrap_or(request.task.as_str())
        .to_owned();
    let turn = TurnSpec {
        task: request.task.clone(),
        objective,
        constraints: Vec::new(),
        stop_when: Vec::new(),
        min_assertions: 0,
        max_tokens: request.profile.max_tokens,
    };
    let mut host = AgentHost::new(model, tools)
        .with_max_steps(max_steps)
        .with_write_claim(write_claim)
        .with_evidence_root(Some(workspace.to_path_buf()));
    let outcome = host.run_turn(&turn)?;
    let status = if outcome.judgment.is_complete() {
        trit_orch::DelegationStatus::Completed
    } else {
        trit_orch::DelegationStatus::Failed {
            message: "task did not complete".into(),
        }
    };
    let tokens = outcome
        .usage
        .total()
        .map_err(|error| AgentError::Io(format!("subagent token usage: {error}")))?;
    Ok(trit_orch::SubagentResponse {
        task: request.task.clone(),
        epoch: request.epoch,
        status,
        content: outcome.render_markdown().into_bytes(),
        tokens,
        model: crate::cost::model_from_env(),
        usage: Some(trit_orch::SubagentUsage {
            fresh: outcome.usage.fresh,
            cached: outcome.usage.cached,
            output: outcome.usage.output,
            estimated: outcome.usage.estimated,
        }),
        dissent: None,
    })
}

/// 运行一轮 scripted 子 agent，并把编码后的响应写到 stdout。
///
/// 两个二进制都需要“同一份响应、同一种 framing”，把 encode 和 stdout 写入也
/// 收在这里，调用方只剩参数装配，避免尾部再次分叉。
pub fn run_scripted_subagent_echo_to_stdout(
    request: &trit_orch::SubagentRequest,
    script: &Path,
    max_steps: usize,
    workspace: &Path,
    tools: Box<dyn ToolExecutor>,
    write_claim: Option<WriteClaim>,
) -> Result<(), AgentError> {
    let response =
        run_scripted_subagent_echo(request, script, max_steps, workspace, tools, write_claim)?;
    let frame = trit_orch::encode_frame(&response)
        .map_err(|error| AgentError::Io(format!("encode subagent response: {error}")))?;
    std::io::stdout()
        .write_all(&frame)
        .map_err(|error| AgentError::Io(format!("write subagent response: {error}")))?;
    Ok(())
}
