//! 远端 agent 树的轻量注册表。
//!
//! `remote_serve` 每收到一帧带 `identity` 的请求，就在共享注册表里登记节点：
//!
//! - `agent_id` 不能重复；同一 ID 完全相同的重试是幂等的，父/深度/任务不同则冲突；
//! - 如果 `parent_id` 已经在本机注册，子节点深度必须等于父节点深度 + 1；
//! - 父节点不在本机时按“外部父节点”接受，支持父节点在另一台机器上的跨机树；
//! - 节点数有上限，超过后拒绝，避免远端被无界身份帧撑爆内存。
//!
//! 这里记录身份结构与生命周期，不执行任务；真正执行仍由 `remote_serve` 的
//! Echo/Exec 路径完成。

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use thiserror::Error;

use trit_orch::{RemoteEndpoint, SubagentIdentity};

use crate::AgentError;

/// 只读快照路径；和任务帧共用同一 Bearer 鉴权与 Origin 拒绝规则。
pub const AGENTS_PATH: &str = "/agents";

/// 只读配额路径；返回记录数、活跃数与上限，不读任务帧。
pub const AGENT_QUOTA_PATH: &str = "/agents/quota";

/// 分页快照路径；支持 `offset`、`limit`、`state` 查询参数。
pub const AGENT_PAGE_PATH: &str = "/agents/page";

/// 分页默认条数。
pub const DEFAULT_AGENT_PAGE_LIMIT: usize = 100;

/// 单页条数上限，避免一次请求拖垮远端。
pub const MAX_AGENT_PAGE_LIMIT: usize = 1000;

/// 默认最多保留多少个远端 agent 身份；和单机 `MAX_AGENTS` 对齐。
pub const MAX_REMOTE_AGENT_RECORDS: usize = 65_536;

/// 从远端 `GET /agents` 拉取身份快照；沿用端点自己的 Bearer token 与超时。
///
/// 任务端点通常是 `http://host:port/run`，这里把末尾 `/run` 换成 `/agents`；
/// 其它路径按 `<url>/agents` 拼接。响应必须是 JSON 数组，否则按协议错误返回。
pub fn fetch_remote_agent_snapshot(
    endpoint: &RemoteEndpoint,
) -> Result<Vec<RemoteAgentRecord>, AgentError> {
    fetch_remote_json(endpoint, AGENTS_PATH, "snapshot")
}

/// 从远端 `GET /agents/quota` 拉取记录/活跃配额；用于派发前校验实际容量。
pub fn fetch_remote_agent_quota(endpoint: &RemoteEndpoint) -> Result<RemoteAgentQuota, AgentError> {
    fetch_remote_json(endpoint, AGENT_QUOTA_PATH, "quota")
}

/// 从远端 `GET /agents/page` 拉取一页身份快照；`state` 为空时不过滤。
pub fn fetch_remote_agent_page(
    endpoint: &RemoteEndpoint,
    offset: usize,
    limit: usize,
    state: Option<RemoteAgentState>,
) -> Result<RemoteAgentPage, AgentError> {
    let mut path = format!("{AGENT_PAGE_PATH}?offset={offset}&limit={limit}");
    if let Some(state) = state {
        path.push_str("&state=");
        path.push_str(state.as_str());
    }
    fetch_remote_json(endpoint, &path, "page")
}

fn fetch_remote_json<T: DeserializeOwned>(
    endpoint: &RemoteEndpoint,
    path: &str,
    label: &str,
) -> Result<T, AgentError> {
    endpoint.validate()?;
    let url = tree_url(endpoint.url.trim(), path);
    let agent = crate::remote_subagent::agent_for(endpoint.timeout_secs);
    let mut call = agent.get(&url).set("Accept", "application/json");
    if let Some(token) = endpoint.auth_token.as_deref() {
        call = call.set("Authorization", &format!("Bearer {token}"));
    }
    let response = match call.call() {
        Ok(response) => response,
        Err(ureq::Error::Status(code, _)) => {
            return Err(AgentError::Provider(format!(
                "remote agent {label} endpoint rejected the request with HTTP {code}"
            )));
        }
        Err(ureq::Error::Transport(error)) => {
            return Err(AgentError::Provider(format!(
                "remote agent {label} endpoint unreachable: {error}"
            )));
        }
    };
    if !(200..300).contains(&response.status()) {
        return Err(AgentError::Provider(format!(
            "remote agent {label} endpoint returned HTTP {}",
            response.status()
        )));
    }
    let text = response
        .into_string()
        .map_err(|error| AgentError::Provider(format!("read remote agent {label}: {error}")))?;
    serde_json::from_str(&text)
        .map_err(|error| AgentError::Provider(format!("parse remote agent {label}: {error}")))
}

fn tree_url(url: &str, path: &str) -> String {
    let trimmed = url.trim_end_matches('/');
    match trimmed.strip_suffix("/run") {
        Some(base) => format!("{base}{path}"),
        None => format!("{trimmed}{path}"),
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

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Aborted => "aborted",
            Self::Deferred => "deferred",
        }
    }
}

/// 远端 agent 表当前的记录数与活跃配额。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAgentQuota {
    pub records: usize,
    pub max_records: usize,
    pub active: usize,
    pub max_active: usize,
}

impl RemoteAgentQuota {
    /// 还能再接受多少个同时运行的 agent；只按活跃配额计算，不含记录总数。
    pub fn available(&self) -> usize {
        self.max_active.saturating_sub(self.active)
    }

    /// 一次新增 `count` 个身份是否同时满足活跃配额与记录总数上限。
    pub fn can_admit(&self, count: usize) -> bool {
        count <= self.available() && self.records.saturating_add(count) <= self.max_records
    }
}

/// 一页远端 agent 快照；`total` 是过滤后的总数，不受 `offset/limit` 影响。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAgentPage {
    pub total: usize,
    pub offset: usize,
    pub limit: usize,
    pub records: Vec<RemoteAgentRecord>,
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
    /// 终态记录按 agent_id 排序；用于按最旧序号优先淘汰。
    terminal_ids: BTreeSet<String>,
    max_records: usize,
    max_active: usize,
    active: usize,
    terminal_limit: Option<usize>,
}

impl RemoteAgentTree {
    pub fn new(max_records: usize) -> Self {
        let max_records = max_records.max(1);
        Self {
            nodes: BTreeMap::new(),
            terminal_ids: BTreeSet::new(),
            max_records,
            max_active: max_records,
            active: 0,
            terminal_limit: None,
        }
    }

    /// 从落盘快照恢复；上次进程退出时仍为 `Running` 的节点一律降为 `Aborted`，
    /// 因为对应的请求已经随进程消失，不能继续占活跃配额。
    pub(crate) fn from_records(
        records: Vec<RemoteAgentRecord>,
        max_records: usize,
        max_active: usize,
        terminal_limit: Option<usize>,
    ) -> std::io::Result<Self> {
        if records.len() > max_records {
            return Err(invalid_data(format!(
                "remote agent state has {} records, limit is {max_records}",
                records.len()
            )));
        }
        let mut tree = Self::new(max_records).with_active_limit(max_active);
        for mut record in records {
            let identity = SubagentIdentity {
                agent_id: record.agent_id.clone(),
                parent_id: record.parent_id.clone(),
                depth: record.depth,
                tier: record.tier.clone(),
            };
            identity
                .validate()
                .map_err(|error| invalid_data(format!("invalid restored identity: {error}")))?;
            if record.depth == 0 {
                return Err(invalid_data(format!(
                    "restored agent {} has zero depth",
                    record.agent_id
                )));
            }
            if tree.nodes.contains_key(&record.agent_id) {
                return Err(invalid_data(format!(
                    "restored agent state repeats {}",
                    record.agent_id
                )));
            }
            if record.state.is_active() {
                record.state = RemoteAgentState::Aborted;
            }
            if !record.state.is_active() {
                tree.terminal_ids.insert(record.agent_id.clone());
            }
            tree.nodes.insert(record.agent_id.clone(), record);
        }
        // 所有持久化的活跃态都已降级，恢复后的活跃计数从 0 开始。
        tree.active = 0;
        tree = tree.with_terminal_limit(terminal_limit);
        Ok(tree)
    }

    /// 调低/调高同时运行的上限；记录总数仍受 `max_records` 约束。
    pub fn with_active_limit(mut self, max_active: usize) -> Self {
        self.max_active = max_active.max(1).min(self.max_records);
        self
    }

    /// 限制保留多少条终态记录；`None` 表示不淘汰，只受 `max_records` 约束。
    /// 超出时按 `agent_id` 最小（序号最旧）优先删除。`Some(0)` 表示终态即删。
    pub fn with_terminal_limit(mut self, terminal_limit: Option<usize>) -> Self {
        self.terminal_limit = terminal_limit.map(|limit| limit.min(self.max_records));
        self.enforce_terminal_limit();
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

    pub fn terminal_count(&self) -> usize {
        self.terminal_ids.len()
    }

    pub fn terminal_limit(&self) -> Option<usize> {
        self.terminal_limit
    }

    pub fn max_active(&self) -> usize {
        self.max_active
    }

    pub fn quota(&self) -> RemoteAgentQuota {
        RemoteAgentQuota {
            records: self.nodes.len(),
            max_records: self.max_records,
            active: self.active,
            max_active: self.max_active,
        }
    }

    pub fn snapshot(&self) -> Vec<RemoteAgentRecord> {
        self.nodes.values().cloned().collect()
    }

    /// 按 `agent_id` 升序返回一页；`total` 是过滤后的总数。
    ///
    /// 过滤在服务端完成，分页只影响传输量；单页仍会扫描整棵树，规模到十万级
    /// 再考虑为 `state` 建索引。
    pub fn page(
        &self,
        offset: usize,
        limit: usize,
        state: Option<RemoteAgentState>,
    ) -> RemoteAgentPage {
        let mut total = 0usize;
        let mut records = Vec::new();
        for record in self.nodes.values() {
            if state.is_some_and(|state| record.state != state) {
                continue;
            }
            if total >= offset && records.len() < limit {
                records.push(record.clone());
            }
            total += 1;
        }
        RemoteAgentPage {
            total,
            offset,
            limit,
            records,
        }
    }

    pub fn record(&self, agent_id: &str) -> Option<&RemoteAgentRecord> {
        self.nodes.get(agent_id)
    }

    /// 撤销一条尚未完成落盘的登记；用于持久化失败时回滚活跃配额。
    pub(crate) fn remove(&mut self, agent_id: &str) -> bool {
        if let Some(record) = self.nodes.remove(agent_id) {
            if record.state.is_active() {
                self.active = self.active.saturating_sub(1);
            } else {
                self.terminal_ids.remove(agent_id);
            }
            return true;
        }
        false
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
            self.terminal_ids.insert(agent_id.to_owned());
            self.enforce_terminal_limit();
        }
    }

    fn enforce_terminal_limit(&mut self) {
        let Some(limit) = self.terminal_limit else {
            return;
        };
        while self.terminal_ids.len() > limit {
            let Some(oldest) = self.terminal_ids.iter().next().cloned() else {
                break;
            };
            self.terminal_ids.remove(&oldest);
            self.nodes.remove(&oldest);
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

fn invalid_data(message: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message.into())
}

/// 从 `path` 读取身份快照；文件不存在时返回空表。拒绝符号链接目标。
pub(crate) fn load_remote_agent_tree(
    path: &Path,
    max_records: usize,
    max_active: usize,
    terminal_limit: Option<usize>,
) -> std::io::Result<RemoteAgentTree> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("refusing symlink agent state {}", path.display()),
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(RemoteAgentTree::new(max_records)
                .with_active_limit(max_active)
                .with_terminal_limit(terminal_limit));
        }
        Err(error) => return Err(error),
    }
    let bytes = std::fs::read(path)?;
    if bytes.is_empty() {
        return Ok(RemoteAgentTree::new(max_records)
            .with_active_limit(max_active)
            .with_terminal_limit(terminal_limit));
    }
    let records: Vec<RemoteAgentRecord> = serde_json::from_slice(&bytes)
        .map_err(|error| invalid_data(format!("parse agent state {}: {error}", path.display())))?;
    RemoteAgentTree::from_records(records, max_records, max_active, terminal_limit)
}

/// 原子写身份快照：同目录临时文件写完再 rename 覆盖目标。
pub(crate) fn save_remote_agent_tree(path: &Path, tree: &RemoteAgentTree) -> std::io::Result<()> {
    if let Ok(metadata) = std::fs::symlink_metadata(path)
        && metadata.file_type().is_symlink()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("refusing symlink agent state {}", path.display()),
        ));
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(&tree.snapshot())
        .map_err(|error| invalid_data(format!("encode agent state: {error}")))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("agents.json");
    let temporary = path.with_file_name(format!(".{file_name}.{}.tmp", std::process::id()));
    let mut file = std::fs::File::create(&temporary)?;
    file.write_all(&bytes)?;
    file.flush()?;
    drop(file);
    std::fs::rename(&temporary, path)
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
        let quota = tree.quota();
        assert_eq!(quota.records, 1);
        assert_eq!(quota.max_records, 10);
        assert_eq!(quota.active, 1);
        assert_eq!(quota.max_active, 1);
        assert_eq!(quota.available(), 0);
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
        let quota = tree.quota();
        assert!(quota.can_admit(1));
        assert!(!quota.can_admit(2));
        tree.register(&identity("0001000500000002", None, 1), "t2")
            .unwrap();
        assert_eq!(tree.active_count(), 1);
        // 终态节点的同身份重试不重复占活跃配额。
        tree.register(&identity("0001000500000001", None, 1), "t1")
            .unwrap();
        assert_eq!(tree.active_count(), 1);
    }

    #[test]
    fn quota_admission_checks_records_and_active_limits() {
        let mut tree = RemoteAgentTree::new(3).with_active_limit(3);
        for (index, id) in ["0001000600000001", "0001000600000002", "0001000600000003"]
            .into_iter()
            .enumerate()
        {
            tree.register(&identity(id, None, 1), &format!("t{index}"))
                .unwrap();
        }
        let quota = tree.quota();
        assert_eq!(quota.available(), 0);
        assert!(!quota.can_admit(1));

        // 终态释放活跃名额，但记录总数已满，仍不能再进新身份。
        tree.finish("0001000600000001", RemoteAgentState::Completed);
        let quota = tree.quota();
        assert_eq!(quota.active, 2);
        assert_eq!(quota.available(), 1);
        assert!(!quota.can_admit(1));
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

    #[test]
    fn terminal_retention_evicts_oldest_ids_and_keeps_active() {
        let mut tree = RemoteAgentTree::new(10).with_terminal_limit(Some(2));
        for index in 1..=4 {
            tree.register(
                &identity(&format!("000100030000000{index}"), None, 1),
                &format!("t{index}"),
            )
            .unwrap();
        }
        for index in 1..=4 {
            tree.finish(
                &format!("000100030000000{index}"),
                RemoteAgentState::Completed,
            );
        }
        assert_eq!(tree.active_count(), 0);
        assert_eq!(tree.terminal_count(), 2);
        assert_eq!(tree.len(), 2);
        assert!(tree.record("0001000300000001").is_none());
        assert!(tree.record("0001000300000002").is_none());
        assert!(tree.record("0001000300000003").is_some());
        assert!(tree.record("0001000300000004").is_some());
    }

    #[test]
    fn page_filters_and_slices_in_agent_id_order() {
        let mut tree = RemoteAgentTree::new(10);
        for index in 1..=5 {
            tree.register(
                &identity(&format!("000100040000000{index}"), None, 1),
                &format!("t{index}"),
            )
            .unwrap();
        }
        tree.finish("0001000400000001", RemoteAgentState::Completed);
        tree.finish("0001000400000003", RemoteAgentState::Completed);

        let page = tree.page(0, 2, None);
        assert_eq!(page.total, 5);
        assert_eq!(page.records.len(), 2);
        assert_eq!(page.records[0].agent_id, "0001000400000001");
        assert_eq!(page.records[1].agent_id, "0001000400000002");

        let page = tree.page(4, 2, None);
        assert_eq!(page.total, 5);
        assert_eq!(page.records.len(), 1);
        assert_eq!(page.records[0].agent_id, "0001000400000005");

        let page = tree.page(0, 10, Some(RemoteAgentState::Completed));
        assert_eq!(page.total, 2);
        assert_eq!(page.records.len(), 2);
        assert!(
            page.records
                .iter()
                .all(|record| record.state == RemoteAgentState::Completed)
        );

        let page = tree.page(9, 10, None);
        assert_eq!(page.total, 5);
        assert!(page.records.is_empty());
    }

    #[test]
    fn restored_tree_applies_terminal_retention() {
        let mut source = RemoteAgentTree::new(10);
        for index in 1..=3 {
            source
                .register(
                    &identity(&format!("000100080000000{index}"), None, 1),
                    &format!("t{index}"),
                )
                .unwrap();
            source.finish(
                &format!("000100080000000{index}"),
                RemoteAgentState::Completed,
            );
        }
        let restored = RemoteAgentTree::from_records(source.snapshot(), 10, 10, Some(1)).unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored.terminal_count(), 1);
        assert!(restored.record("0001000800000003").is_some());
    }

    #[test]
    fn restored_running_records_are_demoted_to_aborted() {
        let mut source = RemoteAgentTree::new(10).with_active_limit(2);
        source
            .register(&identity("0001000700000001", None, 1), "t1")
            .unwrap();
        source
            .register(&identity("0001000700000002", None, 1), "t2")
            .unwrap();
        source.finish("0001000700000002", RemoteAgentState::Completed);

        let restored = RemoteAgentTree::from_records(source.snapshot(), 10, 2, None).unwrap();
        assert_eq!(restored.active_count(), 0);
        assert_eq!(restored.len(), 2);
        assert_eq!(
            restored.record("0001000700000001").unwrap().state,
            RemoteAgentState::Aborted
        );
        assert_eq!(
            restored.record("0001000700000002").unwrap().state,
            RemoteAgentState::Completed
        );
    }
}
