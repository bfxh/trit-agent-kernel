//! 远端 agent 树的轻量注册表。
//!
//! `remote_serve` 每收到一帧带 `identity` 的请求，就在共享注册表里登记节点：
//!
//! - `agent_id` 不能重复；同一 ID 完全相同的重试是幂等的，父/深度/任务不同则冲突；
//! - 如果 `parent_id` 已经在本机注册，子节点深度必须等于父节点深度 + 1；
//! - 父节点不在本机时按“外部父节点”接受，支持父节点在另一台机器上的跨机树；
//! - 节点数有上限，超过后拒绝，避免远端被无界身份帧撑爆内存。
//!
//! 这里只记录身份结构，不执行任务，也不决定生命周期；真正执行仍由
//! `remote_serve` 的 Echo/Exec 路径完成。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use trit_orch::{RemoteEndpoint, SubagentIdentity};

use crate::AgentError;

/// 只读快照路径；和任务帧共用同一 Bearer 鉴权与 Origin 拒绝规则。
pub const AGENTS_PATH: &str = "/agents";

/// 默认最多保留多少个远端 agent 身份；和单机 `MAX_AGENTS` 对齐。
pub const MAX_REMOTE_AGENT_RECORDS: usize = 65_536;

/// 从远端 `GET /agents` 拉取身份快照；沿用端点自己的 Bearer token 与超时。
///
/// 任务端点通常是 `http://host:port/run`，这里把末尾 `/run` 换成 `/agents`；
/// 其它路径按 `<url>/agents` 拼接。响应必须是 JSON 数组，否则按协议错误返回。
pub fn fetch_remote_agent_snapshot(
    endpoint: &RemoteEndpoint,
) -> Result<Vec<RemoteAgentRecord>, AgentError> {
    endpoint.validate()?;
    let url = agents_url(endpoint.url.trim());
    let agent = crate::remote_subagent::agent_for(endpoint.timeout_secs);
    let mut call = agent.get(&url).set("Accept", "application/json");
    if let Some(token) = endpoint.auth_token.as_deref() {
        call = call.set("Authorization", &format!("Bearer {token}"));
    }
    let response = match call.call() {
        Ok(response) => response,
        Err(ureq::Error::Status(code, _)) => {
            return Err(AgentError::Provider(format!(
                "remote agents endpoint rejected the request with HTTP {code}"
            )));
        }
        Err(ureq::Error::Transport(error)) => {
            return Err(AgentError::Provider(format!(
                "remote agents endpoint unreachable: {error}"
            )));
        }
    };
    if !(200..300).contains(&response.status()) {
        return Err(AgentError::Provider(format!(
            "remote agents endpoint returned HTTP {}",
            response.status()
        )));
    }
    let text = response
        .into_string()
        .map_err(|error| AgentError::Provider(format!("read remote agents snapshot: {error}")))?;
    serde_json::from_str(&text)
        .map_err(|error| AgentError::Provider(format!("parse remote agents snapshot: {error}")))
}

fn agents_url(url: &str) -> String {
    let trimmed = url.trim_end_matches('/');
    match trimmed.strip_suffix("/run") {
        Some(base) => format!("{base}{AGENTS_PATH}"),
        None => format!("{trimmed}{AGENTS_PATH}"),
    }
}

/// 远端 agent 生命周期；`Running` 计入活跃配额，其余终态不再占用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteAgentState {
    Running,
    Completed,
    Failed,
    Aborted,
    Deferred,
}

impl RemoteAgentState {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Running)
    }
}

/// 一个远端 agent 的注册记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAgentRecord {
    pub agent_id: String,
    pub parent_id: Option<String>,
    pub depth: u32,
    pub tier: String,
    /// 该身份对应的任务 ID；同一 agent_id 重试必须一致。
    pub task: String,
    /// 父节点不在本机注册表里（通常在其他机器上）。
    pub parent_external: bool,
    /// 当前生命周期；`Running` 计入活跃配额。
    pub state: RemoteAgentState,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RemoteAgentTreeError {
    #[error("agent {agent_id} is already registered with a different identity")]
    Conflict { agent_id: String },
    #[error(
        "agent {agent_id} depth {depth} does not match parent {parent_id} depth {parent_depth}"
    )]
    ParentDepthMismatch {
        agent_id: String,
        parent_id: String,
        depth: u32,
        parent_depth: u32,
    },
    #[error("remote agent tree is full ({max} records)")]
    Capacity { max: usize },
    #[error("remote machine active agent limit reached ({active}/{max})")]
    ActiveLimit { active: usize, max: usize },
    #[error("agent depth must be at least 1")]
    ZeroDepth,
    #[error(
        "agent {agent_id} references parent {parent_id} on the same machine, but it is not registered"
    )]
    UnknownLocalParent { agent_id: String, parent_id: String },
}

/// 线程安全由调用方（`RemoteServer` 的 `Mutex`）提供；本类型只做纯策略。
#[derive(Debug, Clone)]
pub struct RemoteAgentTree {
    nodes: BTreeMap<String, RemoteAgentRecord>,
    max_records: usize,
    max_active: usize,
    active: usize,
}

impl RemoteAgentTree {
    pub fn new(max_records: usize) -> Self {
        let max_records = max_records.max(1);
        Self {
            nodes: BTreeMap::new(),
            max_records,
            max_active: max_records,
            active: 0,
        }
    }

    /// 调低/调高同时运行的上限；记录总数仍受 `max_records` 约束。
    pub fn with_active_limit(mut self, max_active: usize) -> Self {
        self.max_active = max_active.max(1).min(self.max_records);
        self
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn active_count(&self) -> usize {
        self.active
    }

    pub fn max_active(&self) -> usize {
        self.max_active
    }

    pub fn snapshot(&self) -> Vec<RemoteAgentRecord> {
        self.nodes.values().cloned().collect()
    }

    pub fn record(&self, agent_id: &str) -> Option<&RemoteAgentRecord> {
        self.nodes.get(agent_id)
    }

    /// 把已登记的 agent 推进到终态；未知 ID 或已终态时是幂等的 no-op。
    pub fn finish(&mut self, agent_id: &str, state: RemoteAgentState) {
        if state.is_active() {
            return;
        }
        if let Some(record) = self.nodes.get_mut(agent_id)
            && record.state.is_active()
        {
            record.state = state;
            self.active = self.active.saturating_sub(1);
        }
    }

    /// 登记一个身份；同 ID 同内容重复登记是幂等的，不覆盖已有记录。
    pub fn register(
        &mut self,
        identity: &SubagentIdentity,
        task: &str,
    ) -> Result<(), RemoteAgentTreeError> {
        if identity.depth == 0 {
            return Err(RemoteAgentTreeError::ZeroDepth);
        }
        if let Some(existing) = self.nodes.get(&identity.agent_id) {
            let same = existing.parent_id == identity.parent_id
                && existing.depth == identity.depth
                && existing.tier == identity.tier
                && existing.task == task;
            return if same {
                Ok(())
            } else {
                Err(RemoteAgentTreeError::Conflict {
                    agent_id: identity.agent_id.clone(),
                })
            };
        }

        let mut parent_external = false;
        if let Some(parent_id) = identity.parent_id.as_deref() {
            match self.nodes.get(parent_id) {
                Some(parent) => {
                    let expected = parent.depth.saturating_add(1);
                    if identity.depth != expected {
                        return Err(RemoteAgentTreeError::ParentDepthMismatch {
                            agent_id: identity.agent_id.clone(),
                            parent_id: parent_id.to_owned(),
                            depth: identity.depth,
                            parent_depth: parent.depth,
                        });
                    }
                }
                None => {
                    // 父子同属一台机器时，父节点必须已经在本机注册；否则就是 ID 写错
                    // 或父节点漏发。只有跨 machine_id 才允许外部父节点。
                    if same_machine(&identity.agent_id, parent_id) {
                        return Err(RemoteAgentTreeError::UnknownLocalParent {
                            agent_id: identity.agent_id.clone(),
                            parent_id: parent_id.to_owned(),
                        });
                    }
                    parent_external = true;
                }
            }
        }

        if self.nodes.len() >= self.max_records {
            return Err(RemoteAgentTreeError::Capacity {
                max: self.max_records,
            });
        }
        if self.active >= self.max_active {
            return Err(RemoteAgentTreeError::ActiveLimit {
                active: self.active,
                max: self.max_active,
            });
        }
        self.nodes.insert(
            identity.agent_id.clone(),
            RemoteAgentRecord {
                agent_id: identity.agent_id.clone(),
                parent_id: identity.parent_id.clone(),
                depth: identity.depth,
                tier: identity.tier.clone(),
                task: task.to_owned(),
                parent_external,
                state: RemoteAgentState::Running,
            },
        );
        self.active += 1;
        Ok(())
    }
}

fn same_machine(left: &str, right: &str) -> bool {
    match (left.get(..4), right.get(..4)) {
        (Some(left), Some(right)) => left.eq_ignore_ascii_case(right),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(agent_id: &str, parent_id: Option<&str>, depth: u32) -> SubagentIdentity {
        SubagentIdentity {
            agent_id: agent_id.into(),
            parent_id: parent_id.map(Into::into),
            depth,
            tier: "strong".into(),
        }
    }

    #[test]
    fn parent_and_child_register_with_depth_check() {
        let mut tree = RemoteAgentTree::new(10);
        tree.register(&identity("0001000500000001", None, 1), "t1")
            .unwrap();
        tree.register(
            &identity("0001000500000002", Some("0001000500000001"), 2),
            "t2",
        )
        .unwrap();
        assert_eq!(tree.len(), 2);
        let child = tree.record("0001000500000002").unwrap();
        assert_eq!(child.parent_id.as_deref(), Some("0001000500000001"));
        assert_eq!(child.depth, 2);
        assert!(!child.parent_external);
    }

    #[test]
    fn unknown_parent_is_external_and_depth_is_not_checked() {
        let mut tree = RemoteAgentTree::new(10);
        tree.register(
            &identity("0002000500000001", Some("0001000500000099"), 3),
            "t1",
        )
        .unwrap();
        let record = tree.record("0002000500000001").unwrap();
        assert!(record.parent_external);
        assert_eq!(record.parent_id.as_deref(), Some("0001000500000099"));
        assert_eq!(record.depth, 3);
    }

    #[test]
    fn unknown_parent_on_same_machine_is_rejected() {
        let mut tree = RemoteAgentTree::new(10);
        let error = tree
            .register(
                &identity("0001000500000002", Some("0001000500000099"), 2),
                "t1",
            )
            .unwrap_err();
        assert!(matches!(
            error,
            RemoteAgentTreeError::UnknownLocalParent { .. }
        ));
        assert!(tree.is_empty());
    }

    #[test]
    fn active_limit_counts_only_running_agents() {
        let mut tree = RemoteAgentTree::new(10).with_active_limit(1);
        tree.register(&identity("0001000500000001", None, 1), "t1")
            .unwrap();
        assert_eq!(tree.active_count(), 1);
        let error = tree
            .register(&identity("0001000500000002", None, 1), "t2")
            .unwrap_err();
        assert!(matches!(
            error,
            RemoteAgentTreeError::ActiveLimit { active: 1, max: 1 }
        ));
        assert_eq!(tree.len(), 1);

        tree.finish("0001000500000001", RemoteAgentState::Completed);
        assert_eq!(tree.active_count(), 0);
        assert_eq!(
            tree.record("0001000500000001").unwrap().state,
            RemoteAgentState::Completed
        );
        tree.register(&identity("0001000500000002", None, 1), "t2")
            .unwrap();
        assert_eq!(tree.active_count(), 1);
        // 终态节点的同身份重试不重复占活跃配额。
        tree.register(&identity("0001000500000001", None, 1), "t1")
            .unwrap();
        assert_eq!(tree.active_count(), 1);
    }

    #[test]
    fn finish_is_idempotent_and_ignores_unknown_ids() {
        let mut tree = RemoteAgentTree::new(10);
        tree.finish("0001000500000099", RemoteAgentState::Failed);
        tree.register(&identity("0001000500000001", None, 1), "t1")
            .unwrap();
        tree.finish("0001000500000001", RemoteAgentState::Failed);
        tree.finish("0001000500000001", RemoteAgentState::Completed);
        assert_eq!(tree.active_count(), 0);
        assert_eq!(
            tree.record("0001000500000001").unwrap().state,
            RemoteAgentState::Failed
        );
    }

    #[test]
    fn existing_parent_rejects_wrong_depth() {
        let mut tree = RemoteAgentTree::new(10);
        tree.register(&identity("0001000500000001", None, 1), "t1")
            .unwrap();
        let error = tree
            .register(
                &identity("0001000500000002", Some("0001000500000001"), 3),
                "t2",
            )
            .unwrap_err();
        assert!(matches!(
            error,
            RemoteAgentTreeError::ParentDepthMismatch {
                parent_depth: 1,
                depth: 3,
                ..
            }
        ));
    }

    #[test]
    fn duplicate_identity_is_idempotent_but_conflicts_are_rejected() {
        let mut tree = RemoteAgentTree::new(10);
        tree.register(&identity("0001000500000001", None, 1), "t1")
            .unwrap();
        tree.register(&identity("0001000500000001", None, 1), "t1")
            .unwrap();
        let error = tree
            .register(&identity("0001000500000001", None, 1), "other")
            .unwrap_err();
        assert!(matches!(error, RemoteAgentTreeError::Conflict { .. }));
    }

    #[test]
    fn zero_depth_and_capacity_fail_closed() {
        let mut tree = RemoteAgentTree::new(1);
        let error = tree
            .register(&identity("0001000500000001", None, 0), "t1")
            .unwrap_err();
        assert!(matches!(error, RemoteAgentTreeError::ZeroDepth));

        tree.register(&identity("0001000500000002", None, 1), "t2")
            .unwrap();
        let error = tree
            .register(&identity("0001000500000003", None, 1), "t3")
            .unwrap_err();
        assert!(matches!(error, RemoteAgentTreeError::Capacity { max: 1 }));
        assert_eq!(tree.len(), 1);
    }
}
