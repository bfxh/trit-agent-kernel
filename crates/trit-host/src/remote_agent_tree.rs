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

/// 分页快照路径；支持 `offset`/`after`、`limit`、`state` 查询参数。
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

/// 游标分页：`after` 是上一页最后一条 `agent_id`；`None` 表示第一页。
/// 服务端只从游标之后取一页，复杂度不随翻页深度增长。
pub fn fetch_remote_agent_page_after(
    endpoint: &RemoteEndpoint,
    after: Option<&str>,
    limit: usize,
    state: Option<RemoteAgentState>,
) -> Result<RemoteAgentPage, AgentError> {
    let mut path = format!("{AGENT_PAGE_PATH}?limit={limit}");
    if let Some(after) = after {
        crate::AgentId::parse_hex(after).map_err(|error| {
            AgentError::Provider(format!("非法的 agent 分页游标 {after}：{error}"))
        })?;
        path.push_str("&after=");
        path.push_str(after);
    }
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
                "远端 agent {label} 端点拒绝请求，HTTP {code}"
            )));
        }
        Err(ureq::Error::Transport(error)) => {
            return Err(AgentError::Provider(format!(
                "远端 agent {label} 端点不可达：{error}"
            )));
        }
    };
    if !(200..300).contains(&response.status()) {
        return Err(AgentError::Provider(format!(
            "远端 agent {label} 端点返回 HTTP {}",
            response.status()
        )));
    }
    let text = response
        .into_string()
        .map_err(|error| AgentError::Provider(format!("读取远端 agent {label}：{error}")))?;
    serde_json::from_str(&text)
        .map_err(|error| AgentError::Provider(format!("解析远端 agent {label}：{error}")))
}

fn tree_url(url: &str, path: &str) -> String {
    let trimmed = url.trim_end_matches('/');
    match trimmed.strip_suffix("/run") {
        Some(base) => format!("{base}{path}"),
        None => format!("{trimmed}{path}"),
    }
}

/// 远端 agent 生命周期；`Running` 计入活跃配额，其余终态不再占用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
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
    /// 当前终态记录数；`terminal_limit` 为软目标，父记录仍被运行时子节点
    /// 引用时会暂时超出，`terminal_over_limit` 就是超出量。
    #[serde(default)]
    pub terminal: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_limit: Option<usize>,
    #[serde(default)]
    pub terminal_over_limit: usize,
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
///
/// `after` 是本次请求的游标（上一页最后一条 `agent_id`）；`next_after` 只在
/// `has_more` 为 true 时出现。旧客户端只认 `offset`，新客户端用游标避免大 offset
/// 每次从表头跳过。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAgentPage {
    pub total: usize,
    pub offset: usize,
    pub limit: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_after: Option<String>,
    #[serde(default)]
    pub has_more: bool,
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
    /// 终态推进序号，从 1 单调递增；只有终态记录非 0，用于按完成顺序淘汰。
    /// 旧快照没有该字段时按 `agent_id` 顺序补号，保持可重复的恢复顺序。
    #[serde(default)]
    pub finished_seq: u64,
}

/// 一次终态推进的结果；`evicted` 是为满足终态上限而被删除的旧记录。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteAgentFinish {
    pub changed: bool,
    /// 本次终态推进分配的序号；`changed = false` 时为 0。
    pub finished_seq: u64,
    pub evicted: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RemoteAgentTreeError {
    #[error("agent {agent_id} 已用不同的身份注册过")]
    Conflict { agent_id: String },
    #[error("agent {agent_id} 的深度 {depth} 与父节点 {parent_id} 的深度 {parent_depth} 不匹配")]
    ParentDepthMismatch {
        agent_id: String,
        parent_id: String,
        depth: u32,
        parent_depth: u32,
    },
    #[error("远端 agent 树已满（{max} 条记录）")]
    Capacity { max: usize },
    #[error("远程机活跃 agent 数已达上限（{active}/{max}）")]
    ActiveLimit { active: usize, max: usize },
    #[error("agent 深度至少为 1")]
    ZeroDepth,
    #[error("agent {agent_id} 引用了同机器上的父节点 {parent_id}，但该父节点未注册")]
    UnknownLocalParent { agent_id: String, parent_id: String },
}

/// offset 分页的秩索引缓存：`offset` 越大，越不能每次从表头 `skip`。
///
/// 只在调用 `page(offset > 0)` 时懒构建；排序结果与 `nodes` / `state_ids`
/// 的 B 树顺序一致。写操作会整体失效，下一次 offset 分页重建。游标分页
/// 不经过这里，仍然是 `O(log n + limit)`。
#[derive(Debug, Clone, Default)]
struct AgentPageIndex {
    all: Option<Vec<String>>,
    by_state: BTreeMap<RemoteAgentState, Vec<String>>,
}

impl AgentPageIndex {
    fn invalidate(&mut self) {
        self.all = None;
        self.by_state.clear();
    }
}

/// 线程安全由调用方（`RemoteServer` 的 `Mutex`）提供；本类型只做纯策略。
#[derive(Debug, Clone)]
pub struct RemoteAgentTree {
    nodes: BTreeMap<String, RemoteAgentRecord>,
    /// 终态记录按完成顺序 `(finished_seq, agent_id)` 排序；用于按完成时间淘汰。
    terminal_order: BTreeSet<(u64, String)>,
    /// 其中没有子节点的终态记录；淘汰只从可淘汰集合里取，保证不会先删父节点。
    evictable_terminals: BTreeSet<(u64, String)>,
    /// 父节点 -> 子节点索引；用于判断父节点是否仍被引用。
    children: BTreeMap<String, BTreeSet<String>>,
    /// 下一条终态推进序号。
    next_finish_seq: u64,
    /// 按状态分桶的 ID 索引；`/agents/page?state=` 直接从这里取页，
    /// 不再为每次过滤扫描整棵 `nodes`。桶内仍按 `agent_id` 升序。
    state_ids: BTreeMap<RemoteAgentState, BTreeSet<String>>,
    /// `page(offset > 0)` 的懒秩索引；写操作失效，避免每次从表头跳过。
    page_index: AgentPageIndex,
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
            terminal_order: BTreeSet::new(),
            evictable_terminals: BTreeSet::new(),
            children: BTreeMap::new(),
            next_finish_seq: 1,
            state_ids: BTreeMap::new(),
            page_index: AgentPageIndex::default(),
            max_records,
            max_active: max_records,
            active: 0,
            terminal_limit: None,
        }
    }

    /// 从落盘快照恢复；上次进程退出时仍为 `Running` 的节点一律降为 `Aborted`，
    /// 因为对应的请求已经随进程消失，不能继续占活跃配额。
    /// `demote_running = false` 供加载器在重放追加日志前使用：日志里晚到的
    /// `finish` 事件必须还能看到原来的 `Running`，全部重放完再统一降级。
    /// 普通恢复传 `true`，加载时仍是 `Running` 的节点直接降为 `Aborted`。
    pub(crate) fn from_records(
        records: Vec<RemoteAgentRecord>,
        max_records: usize,
        max_active: usize,
        terminal_limit: Option<usize>,
        demote_running: bool,
    ) -> std::io::Result<Self> {
        if records.len() > max_records {
            return Err(invalid_data(format!(
                "远端 agent 状态有 {} 条记录，上限是 {max_records}",
                records.len()
            )));
        }
        let mut tree = Self::new(max_records).with_active_limit(max_active);
        let mut records = records;
        // 旧快照没有 `finished_seq`：按加载顺序（即快照里的 agent_id 升序）补号，
        // 保证同一份旧文件每次恢复得到同样的淘汰顺序。
        let mut next_seq = records
            .iter()
            .map(|record| record.finished_seq)
            .max()
            .unwrap_or(0);
        for record in &mut records {
            if record.state.is_active() {
                record.finished_seq = 0;
            } else if record.finished_seq == 0 {
                next_seq = next_seq.saturating_add(1);
                record.finished_seq = next_seq;
            }
        }
        tree.next_finish_seq = next_seq.saturating_add(1);
        for mut record in records {
            let identity = SubagentIdentity {
                agent_id: record.agent_id.clone(),
                parent_id: record.parent_id.clone(),
                depth: record.depth,
                tier: record.tier.clone(),
            };
            identity
                .validate()
                .map_err(|error| invalid_data(format!("恢复的身份非法：{error}")))?;
            if record.depth == 0 {
                return Err(invalid_data(format!(
                    "恢复的 agent {} 深度为 0",
                    record.agent_id
                )));
            }
            if tree.nodes.contains_key(&record.agent_id) {
                return Err(invalid_data(format!(
                    "恢复的 agent 状态重复出现 {}",
                    record.agent_id
                )));
            }
            if demote_running && record.state.is_active() {
                record.state = RemoteAgentState::Aborted;
                next_seq = next_seq.saturating_add(1);
                record.finished_seq = next_seq;
            }
            tree.state_ids
                .entry(record.state)
                .or_default()
                .insert(record.agent_id.clone());
            tree.nodes.insert(record.agent_id.clone(), record);
        }
        tree.next_finish_seq = next_seq.saturating_add(1);
        // 父子关系必须自洽：本地父节点要在快照里，且深度正好大 1。深度严格递增
        // 同时排除了成环——成环的终态记录互为父子，永远进不了可淘汰集合，注册表
        // 会被写满且重启也恢复不了。
        for record in tree.nodes.values() {
            let Some(parent_id) = record.parent_id.as_deref() else {
                continue;
            };
            match tree.nodes.get(parent_id) {
                Some(parent) => {
                    if record.depth != parent.depth.saturating_add(1) {
                        return Err(invalid_data(format!(
                            "恢复的 agent {} 深度 {} 与父节点 {} 的深度 {} 不匹配",
                            record.agent_id, record.depth, parent_id, parent.depth
                        )));
                    }
                }
                // 父子同属一台机器时父节点必须也在快照里；跨机器才允许外部父节点。
                None if same_machine(&record.agent_id, parent_id) => {
                    return Err(invalid_data(format!(
                        "恢复的 agent {} 的本地父节点 {} 不在快照里",
                        record.agent_id, parent_id
                    )));
                }
                None => {}
            }
        }
        tree.rebuild_child_index();
        // 加载器负责在重放完日志后降级；这里只保证初始活跃计数不从旧进程继承。
        tree.active = 0;
        tree = tree.with_terminal_limit(terminal_limit);
        Ok(tree)
    }

    /// 重建父子索引和终态可淘汰集合；只在整表加载时调用。
    fn rebuild_child_index(&mut self) {
        self.children.clear();
        self.terminal_order.clear();
        self.evictable_terminals.clear();
        let pairs: Vec<(String, String)> = self
            .nodes
            .values()
            .filter_map(|record| {
                record
                    .parent_id
                    .as_ref()
                    .map(|parent| (parent.clone(), record.agent_id.clone()))
            })
            .collect();
        for (parent, child) in pairs {
            self.children.entry(parent).or_default().insert(child);
        }
        let terminals: Vec<(u64, String)> = self
            .nodes
            .values()
            .filter(|record| !record.state.is_active())
            .map(|record| (record.finished_seq, record.agent_id.clone()))
            .collect();
        for (seq, agent_id) in terminals {
            self.terminal_order.insert((seq, agent_id.clone()));
            if self.children.get(&agent_id).is_none_or(BTreeSet::is_empty) {
                self.evictable_terminals.insert((seq, agent_id));
            }
        }
    }

    /// 调低/调高同时运行的上限；记录总数仍受 `max_records` 约束。
    pub fn with_active_limit(mut self, max_active: usize) -> Self {
        self.max_active = max_active.max(1).min(self.max_records);
        self
    }

    /// 限制保留多少条终态记录；`None` 表示不淘汰，只受 `max_records` 约束。
    /// 超出时按 `finished_seq` 从小到大（完成时间最早）优先删除，但仍然被其他
    /// 节点引用的父记录会跳过，避免产生悬空 `parent_id`。`Some(0)` 表示终态即删。
    pub fn with_terminal_limit(mut self, terminal_limit: Option<usize>) -> Self {
        self.terminal_limit = terminal_limit.map(|limit| limit.min(self.max_records));
        let _ = self.enforce_terminal_limit();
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
        self.terminal_order.len()
    }

    pub fn terminal_limit(&self) -> Option<usize> {
        self.terminal_limit
    }

    pub fn max_active(&self) -> usize {
        self.max_active
    }

    pub fn quota(&self) -> RemoteAgentQuota {
        let terminal = self.terminal_order.len();
        let terminal_over_limit = self
            .terminal_limit
            .map_or(0, |limit| terminal.saturating_sub(limit));
        RemoteAgentQuota {
            records: self.nodes.len(),
            max_records: self.max_records,
            active: self.active,
            max_active: self.max_active,
            terminal,
            terminal_limit: self.terminal_limit,
            terminal_over_limit,
        }
    }

    pub fn snapshot(&self) -> Vec<RemoteAgentRecord> {
        self.nodes.values().cloned().collect()
    }

    /// 按 `agent_id` 升序返回一页；`total` 是过滤后的总数。
    ///
    /// `offset == 0` 与游标分页走同一条 B 树迭代路径；`offset > 0` 先懒构建
    /// 秩索引，再用切片定位，避免每次从表头 `skip(offset)`。写操作会让索引
    /// 失效，下一次 offset 分页重建一次。需要连续翻很多页时仍应改用
    /// [`Self::page_after`]，它不会因为 offset 深度增加而变慢。
    pub fn page(
        &mut self,
        offset: usize,
        limit: usize,
        state: Option<RemoteAgentState>,
    ) -> RemoteAgentPage {
        if offset == 0 {
            return self.page_after(None, limit, state);
        }
        let total = match state {
            None => self.nodes.len(),
            Some(state) => self.state_ids.get(&state).map_or(0, BTreeSet::len),
        };
        let empty = |total: usize| RemoteAgentPage {
            total,
            offset,
            limit,
            after: None,
            next_after: None,
            has_more: false,
            records: Vec::new(),
        };
        if offset >= total {
            return empty(total);
        }
        let end = offset.saturating_add(limit.saturating_add(1)).min(total);
        // 显式拆分字段借用：缓存需要 `&mut`，`nodes`/`state_ids` 只需要只读；
        // 不能通过 `&mut self` 方法返回切片，否则后续读 `nodes` 会冲突。
        let nodes = &self.nodes;
        let state_ids = &self.state_ids;
        let cache = &mut self.page_index;
        let ids: &[String] = match state {
            None => cache
                .all
                .get_or_insert_with(|| nodes.keys().cloned().collect()),
            Some(state) => cache.by_state.entry(state).or_insert_with(|| {
                state_ids
                    .get(&state)
                    .map(|ids| ids.iter().cloned().collect())
                    .unwrap_or_default()
            }),
        };
        let selected = &ids[offset..end];
        let mut records = Vec::with_capacity(selected.len());
        for agent_id in selected {
            if let Some(record) = nodes.get(agent_id) {
                records.push(record.clone());
            }
        }
        let has_more = records.len() > limit;
        if has_more {
            records.truncate(limit);
        }
        RemoteAgentPage {
            total,
            offset,
            limit,
            after: None,
            next_after: has_more
                .then(|| records.last().map(|record| record.agent_id.clone()))
                .flatten(),
            has_more,
            records,
        }
    }

    /// 游标分页：`after` 是上一页最后一条 `agent_id`，只从它之后取，复杂度
    /// `O(log n + limit)`，不随翻页深度增长。`after = None` 等价于第一页。
    pub fn page_after(
        &self,
        after: Option<&str>,
        limit: usize,
        state: Option<RemoteAgentState>,
    ) -> RemoteAgentPage {
        use std::ops::Bound;

        let start = match after {
            Some(after) => Bound::Excluded(after.to_owned()),
            None => Bound::Unbounded,
        };
        let empty = |total: usize| RemoteAgentPage {
            total,
            offset: 0,
            limit,
            after: after.map(str::to_owned),
            next_after: None,
            has_more: false,
            records: Vec::new(),
        };
        let mut records = Vec::with_capacity(limit.saturating_add(1));
        let total = match state {
            None => {
                let total = self.nodes.len();
                for (_, record) in self
                    .nodes
                    .range((start, Bound::Unbounded))
                    .take(limit.saturating_add(1))
                {
                    records.push(record.clone());
                }
                total
            }
            Some(state) => {
                let Some(ids) = self.state_ids.get(&state) else {
                    return empty(0);
                };
                let total = ids.len();
                for agent_id in ids
                    .range((start, Bound::Unbounded))
                    .take(limit.saturating_add(1))
                {
                    if let Some(record) = self.nodes.get(agent_id) {
                        records.push(record.clone());
                    }
                }
                total
            }
        };
        let has_more = records.len() > limit;
        if has_more {
            records.truncate(limit);
        }
        let next_after = if has_more {
            records.last().map(|record| record.agent_id.clone())
        } else {
            None
        };
        RemoteAgentPage {
            total,
            offset: 0,
            limit,
            after: after.map(str::to_owned),
            next_after,
            has_more,
            records,
        }
    }

    pub fn record(&self, agent_id: &str) -> Option<&RemoteAgentRecord> {
        self.nodes.get(agent_id)
    }

    /// 撤销一条尚未完成落盘的登记；用于持久化失败时回滚活跃配额。
    /// 也用于重放日志里已经淘汰的 ID。删除父节点时保留其子节点，子节点会变成
    /// 悬空引用；正常淘汰只删叶子，不会走到这条路径。
    pub(crate) fn remove(&mut self, agent_id: &str) -> bool {
        if let Some(record) = self.nodes.remove(agent_id) {
            self.page_index.invalidate();
            self.remove_from_state_index(agent_id, record.state);
            if record.state.is_active() {
                self.active = self.active.saturating_sub(1);
            } else {
                self.terminal_order
                    .remove(&(record.finished_seq, agent_id.to_owned()));
                self.evictable_terminals
                    .remove(&(record.finished_seq, agent_id.to_owned()));
            }
            self.detach_from_parent(agent_id, record.parent_id.as_deref());
            self.children.remove(agent_id);
            return true;
        }
        false
    }

    /// 从父节点的子索引里摘掉一个 ID；父节点若已是终态且不再有子节点，
    /// 重新回到可淘汰集合。
    fn detach_from_parent(&mut self, agent_id: &str, parent_id: Option<&str>) {
        let Some(parent_id) = parent_id else {
            return;
        };
        let Some(children) = self.children.get_mut(parent_id) else {
            return;
        };
        children.remove(agent_id);
        if !children.is_empty() {
            return;
        }
        self.children.remove(parent_id);
        if let Some(parent) = self.nodes.get(parent_id)
            && !parent.state.is_active()
        {
            self.evictable_terminals
                .insert((parent.finished_seq, parent_id.to_owned()));
        }
    }

    /// 重启加载完成后，把上次进程遗留的 `Running` 全部降为 `Aborted`，
    /// 活跃计数归零；追加日志重放出的 running 也必须走这一步。
    pub(crate) fn abort_running_on_load(&mut self) {
        let mut demoted = Vec::new();
        let mut next_seq = self.next_finish_seq;
        for (agent_id, record) in &mut self.nodes {
            if record.state.is_active() {
                record.state = RemoteAgentState::Aborted;
                record.finished_seq = next_seq;
                next_seq = next_seq.saturating_add(1);
                demoted.push(agent_id.clone());
            }
        }
        self.next_finish_seq = next_seq;
        self.page_index.invalidate();
        for agent_id in demoted {
            let seq = self
                .nodes
                .get(&agent_id)
                .map(|record| record.finished_seq)
                .unwrap_or(0);
            self.remove_from_state_index(&agent_id, RemoteAgentState::Running);
            self.add_to_state_index(&agent_id, RemoteAgentState::Aborted);
            self.terminal_order.insert((seq, agent_id.clone()));
            if self.children.get(&agent_id).is_none_or(BTreeSet::is_empty) {
                self.evictable_terminals.insert((seq, agent_id));
            }
        }
        self.active = 0;
        let _ = self.enforce_terminal_limit();
    }

    /// 把已登记的 agent 推进到终态；未知 ID 或已终态时是幂等的 no-op。
    pub fn finish(&mut self, agent_id: &str, state: RemoteAgentState) -> RemoteAgentFinish {
        self.finish_at(agent_id, state, None)
    }

    /// 同一终态推进，但允许日志重放显式指定原序号，保证重启后的淘汰顺序不变。
    pub(crate) fn finish_at(
        &mut self,
        agent_id: &str,
        state: RemoteAgentState,
        at_seq: Option<u64>,
    ) -> RemoteAgentFinish {
        if state.is_active() {
            return RemoteAgentFinish::default();
        }
        // 未知 ID / 已终态是 no-op，不消耗终态序号。
        let active = self
            .nodes
            .get(agent_id)
            .is_some_and(|record| record.state.is_active());
        if !active {
            return RemoteAgentFinish::default();
        }
        let seq = at_seq
            .filter(|seq| *seq > 0)
            .unwrap_or(self.next_finish_seq);
        if seq >= self.next_finish_seq {
            self.next_finish_seq = seq.saturating_add(1);
        }
        if let Some(record) = self.nodes.get_mut(agent_id) {
            record.state = state;
            record.finished_seq = seq;
            self.page_index.invalidate();
            self.active = self.active.saturating_sub(1);
            self.remove_from_state_index(agent_id, RemoteAgentState::Running);
            self.add_to_state_index(agent_id, state);
            self.terminal_order.insert((seq, agent_id.to_owned()));
            if self.children.get(agent_id).is_none_or(BTreeSet::is_empty) {
                self.evictable_terminals.insert((seq, agent_id.to_owned()));
            }
            let evicted = self.enforce_terminal_limit();
            return RemoteAgentFinish {
                changed: true,
                finished_seq: seq,
                evicted,
            };
        }
        RemoteAgentFinish::default()
    }

    fn enforce_terminal_limit(&mut self) -> Vec<String> {
        let Some(limit) = self.terminal_limit else {
            return Vec::new();
        };
        let mut evicted = Vec::new();
        while self.terminal_order.len() > limit {
            // 只从“没有子节点”的终态记录里取，父节点先留着；子节点淘汰后
            // 父节点会重新进入可淘汰集合，所以链式父子也能逐层收掉。
            let Some((seq, agent_id)) = self.evictable_terminals.iter().next().cloned() else {
                break;
            };
            self.evictable_terminals.remove(&(seq, agent_id.clone()));
            self.remove(&agent_id);
            evicted.push(agent_id);
        }
        evicted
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
                finished_seq: 0,
            },
        );
        self.page_index.invalidate();
        self.active += 1;
        self.add_to_state_index(&identity.agent_id, RemoteAgentState::Running);
        if let Some(parent_id) = identity.parent_id.as_deref() {
            self.children
                .entry(parent_id.to_owned())
                .or_default()
                .insert(identity.agent_id.clone());
            // 父节点可能已经是终态；重新有子节点后不能再当作可淘汰叶子。
            if let Some(parent) = self.nodes.get(parent_id)
                && !parent.state.is_active()
            {
                self.evictable_terminals
                    .remove(&(parent.finished_seq, parent_id.to_owned()));
            }
        }
        Ok(())
    }

    fn add_to_state_index(&mut self, agent_id: &str, state: RemoteAgentState) {
        self.state_ids
            .entry(state)
            .or_default()
            .insert(agent_id.to_owned());
    }

    fn remove_from_state_index(&mut self, agent_id: &str, state: RemoteAgentState) {
        if let Some(ids) = self.state_ids.get_mut(&state) {
            ids.remove(agent_id);
            if ids.is_empty() {
                self.state_ids.remove(&state);
            }
        }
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

/// 身份快照的当前版本；旧版本直接写 `Vec<RemoteAgentRecord>`，读取时仍兼容。
const AGENT_STATE_VERSION: u8 = 1;

#[derive(Debug, Serialize, Deserialize)]
struct AgentStateFile {
    version: u8,
    checkpoint_seq: u64,
    records: Vec<RemoteAgentRecord>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum AgentStateFileCompat {
    Legacy(Vec<RemoteAgentRecord>),
    Current(AgentStateFile),
}

/// 追加日志的一条记录。`seq` 从 1 开始单调递增；快照里的 `checkpoint_seq`
/// 表示该序号之前的日志已经并入快照，重放时直接跳过。
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct AgentJournalEntry {
    pub seq: u64,
    pub op: AgentJournalOp,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum AgentJournalOp {
    Register {
        record: RemoteAgentRecord,
    },
    Finish {
        agent_id: String,
        state: RemoteAgentState,
        #[serde(default)]
        finished_seq: u64,
        #[serde(default)]
        evicted: Vec<String>,
    },
}

/// 从快照 + 追加日志恢复出的完整状态。
#[derive(Debug)]
pub(crate) struct LoadedAgentTree {
    pub tree: RemoteAgentTree,
    pub next_seq: u64,
    pub journal_events: usize,
}

/// 快照旁路的追加日志路径：`agents.json` -> `agents.json.journal`。
pub(crate) fn agent_journal_path(path: &Path) -> std::path::PathBuf {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("agents.json");
    path.with_file_name(format!("{file_name}.journal"))
}

fn reject_symlink(path: &Path) -> std::io::Result<()> {
    if let Ok(metadata) = std::fs::symlink_metadata(path)
        && crate::tools::is_reparse_point(&metadata)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("拒绝符号链接的 agent 状态文件 {}", path.display()),
        ));
    }
    Ok(())
}

fn empty_agent_tree(
    max_records: usize,
    max_active: usize,
    terminal_limit: Option<usize>,
) -> RemoteAgentTree {
    RemoteAgentTree::new(max_records)
        .with_active_limit(max_active)
        .with_terminal_limit(terminal_limit)
}

/// agent 状态文件读取上限；65536 条记录按每条 2 KiB 估算，留足余量。
const MAX_AGENT_STATE_BYTES: u64 = 128 * 1024 * 1024;
/// 追加日志读取上限；启动与运行期都会在 4 MiB 处压缩，留 16 倍余量。
const MAX_AGENT_JOURNAL_BYTES: u64 = 64 * 1024 * 1024;

/// 读取前先按 metadata 限长，避免损坏或伪造的巨型文件整份读进内存；
/// `Ok(None)` 表示文件不存在。
fn read_bounded(path: &Path, limit: u64) -> std::io::Result<Option<Vec<u8>>> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    // 设备/FIFO 的 len() 是 0，会绕过上限后让 fs::read 阻塞或无界读进内存。
    if !metadata.is_file() {
        return Err(invalid_data(format!("{} 不是普通文件", path.display())));
    }
    if metadata.len() > limit {
        return Err(invalid_data(format!(
            "{} 有 {} 字节，超过 {limit} 字节上限",
            path.display(),
            metadata.len()
        )));
    }
    std::fs::read(path).map(Some)
}

fn read_agent_state_file(
    path: &Path,
    max_records: usize,
    max_active: usize,
    terminal_limit: Option<usize>,
) -> std::io::Result<(RemoteAgentTree, u64)> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if crate::tools::is_reparse_point(&metadata) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("拒绝符号链接的 agent 状态文件 {}", path.display()),
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((empty_agent_tree(max_records, max_active, terminal_limit), 0));
        }
        Err(error) => return Err(error),
    }
    let Some(bytes) = read_bounded(path, MAX_AGENT_STATE_BYTES)? else {
        return Ok((empty_agent_tree(max_records, max_active, terminal_limit), 0));
    };
    if bytes.is_empty() {
        return Ok((empty_agent_tree(max_records, max_active, terminal_limit), 0));
    }
    let parsed: AgentStateFileCompat = serde_json::from_slice(&bytes)
        .map_err(|error| invalid_data(format!("解析 agent 状态 {}：{error}", path.display())))?;
    let (records, checkpoint_seq) = match parsed {
        AgentStateFileCompat::Legacy(records) => (records, 0),
        AgentStateFileCompat::Current(state) => {
            if state.version != AGENT_STATE_VERSION {
                return Err(invalid_data(format!(
                    "不支持的 agent 状态版本 {}，文件 {}",
                    state.version,
                    path.display()
                )));
            }
            (state.records, state.checkpoint_seq)
        }
    };
    let tree =
        RemoteAgentTree::from_records(records, max_records, max_active, terminal_limit, false)?;
    Ok((tree, checkpoint_seq))
}

/// 读取追加日志。允许最后一行没有换行符（进程在写事件中途崩溃），
/// 由调用方在确认整体可加载后截断；中间任何坏行都拒绝启动。
fn read_agent_journal(path: &Path) -> std::io::Result<Vec<AgentJournalEntry>> {
    let journal_path = agent_journal_path(path);
    reject_symlink(&journal_path)?;
    let Some(bytes) = read_bounded(&journal_path, MAX_AGENT_JOURNAL_BYTES)? else {
        return Ok(Vec::new());
    };
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let ends_with_newline = bytes.last() == Some(&b'\n');
    let complete_len = if ends_with_newline {
        bytes.len()
    } else {
        bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map(|index| index + 1)
            .unwrap_or(0)
    };
    let mut entries = Vec::new();
    for line in bytes[..complete_len].split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let entry: AgentJournalEntry = serde_json::from_slice(line).map_err(|error| {
            invalid_data(format!(
                "解析 agent 日志 {}：{error}",
                journal_path.display()
            ))
        })?;
        entries.push(entry);
    }
    Ok(entries)
}

/// 截掉追加日志末尾没有换行符的半条事件。只应在日志已成功解析后调用。
pub(crate) fn repair_agent_journal(path: &Path) -> std::io::Result<()> {
    let journal_path = agent_journal_path(path);
    reject_symlink(&journal_path)?;
    let Some(bytes) = read_bounded(&journal_path, MAX_AGENT_JOURNAL_BYTES)? else {
        return Ok(());
    };
    if bytes.is_empty() || bytes.last() == Some(&b'\n') {
        return Ok(());
    }
    let keep = bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map(|index| index + 1)
        .unwrap_or(0);
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&journal_path)?;
    file.set_len(keep as u64)?;
    file.sync_data()?;
    Ok(())
}

/// 清空追加日志；快照已经包含日志里的事件后调用。
pub(crate) fn truncate_agent_journal(path: &Path) -> std::io::Result<()> {
    let journal_path = agent_journal_path(path);
    reject_symlink(&journal_path)?;
    if let Some(parent) = journal_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&journal_path)?;
    file.sync_data()?;
    Ok(())
}

/// 原子写身份快照：同目录临时文件写完再 rename 覆盖目标。
pub(crate) fn save_remote_agent_tree(
    path: &Path,
    tree: &RemoteAgentTree,
    checkpoint_seq: u64,
) -> std::io::Result<()> {
    reject_symlink(path)?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let state = AgentStateFile {
        version: AGENT_STATE_VERSION,
        checkpoint_seq,
        records: tree.snapshot(),
    };
    let bytes = serde_json::to_vec_pretty(&state)
        .map_err(|error| invalid_data(format!("编码 agent 状态：{error}")))?;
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

/// 追加一条日志事件，返回追加后的文件长度。
pub(crate) fn append_agent_journal(path: &Path, entry: &AgentJournalEntry) -> std::io::Result<u64> {
    let journal_path = agent_journal_path(path);
    reject_symlink(&journal_path)?;
    if let Some(parent) = journal_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let prior_len = match std::fs::metadata(&journal_path) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => return Err(error),
    };
    let mut bytes = serde_json::to_vec(entry)
        .map_err(|error| invalid_data(format!("编码 agent 日志：{error}")))?;
    bytes.push(b'\n');
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&journal_path)?;
    let result = (|| {
        file.write_all(&bytes)?;
        file.flush()?;
        Ok(file.metadata()?.len())
    })();
    if result.is_err() {
        let _ = file.set_len(prior_len);
    }
    result
}

/// 读取快照并重放追加日志；文件不存在时返回空表。拒绝符号链接目标。
pub(crate) fn load_remote_agent_tree(
    path: &Path,
    max_records: usize,
    max_active: usize,
    terminal_limit: Option<usize>,
) -> std::io::Result<LoadedAgentTree> {
    let (mut tree, checkpoint_seq) =
        read_agent_state_file(path, max_records, max_active, terminal_limit)?;
    let entries = read_agent_journal(path)?;
    let journal_events = entries.len();
    let mut last_seq = 0_u64;
    for entry in entries {
        if entry.seq == 0 || entry.seq <= last_seq {
            return Err(invalid_data(format!(
                "agent 日志序号 {} 不是严格递增",
                entry.seq
            )));
        }
        last_seq = entry.seq;
        if entry.seq <= checkpoint_seq {
            continue;
        }
        match entry.op {
            AgentJournalOp::Register { record } => {
                if tree.record(&record.agent_id).is_some() {
                    return Err(invalid_data(format!(
                        "agent 日志重复注册已存在的 {}",
                        record.agent_id
                    )));
                }
                if !record.state.is_active() {
                    return Err(invalid_data(format!(
                        "agent 日志注册了非 running 状态的 {}",
                        record.agent_id
                    )));
                }
                let identity = SubagentIdentity {
                    agent_id: record.agent_id.clone(),
                    parent_id: record.parent_id.clone(),
                    depth: record.depth,
                    tier: record.tier.clone(),
                };
                tree.register(&identity, &record.task).map_err(|error| {
                    invalid_data(format!("从日志重放注册 {}：{error}", record.agent_id))
                })?;
            }
            AgentJournalOp::Finish {
                agent_id,
                state,
                finished_seq,
                evicted,
            } => {
                if state.is_active() {
                    return Err(invalid_data(format!(
                        "agent 日志把 {agent_id} 收尾为活跃状态"
                    )));
                }
                let outcome = tree.finish_at(&agent_id, state, Some(finished_seq));
                if !outcome.changed {
                    return Err(invalid_data(format!(
                        "agent 日志收尾了未知或已终态的 {agent_id}"
                    )));
                }
                for removed in evicted {
                    tree.remove(&removed);
                }
            }
        }
    }
    tree.abort_running_on_load();
    // 序号逼近 u64 上限时追加端自增会回绕到 0，下次加载就会判「不是严格递增」
    // 而永久起不来；这里直接拒绝，不给回绕留余地。
    let highest = checkpoint_seq.max(last_seq);
    let next_seq = highest
        .checked_add(1)
        .filter(|seq| *seq <= u64::MAX / 2)
        .ok_or_else(|| invalid_data(format!("agent 日志序号 {highest} 超出可用范围")))?;
    Ok(LoadedAgentTree {
        tree,
        next_seq,
        journal_events,
    })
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
    fn offset_page_rebuilds_rank_index_after_mutations() {
        let mut tree = RemoteAgentTree::new(20);
        for index in 1..=5 {
            tree.register(
                &identity(&format!("000100110000000{index}"), None, 1),
                &format!("rank{index}"),
            )
            .unwrap();
        }
        // 首次 offset 分页会建索引。
        let page = tree.page(3, 2, None);
        assert_eq!(page.records.len(), 2);
        assert_eq!(page.records[0].agent_id, "0001001100000004");
        assert_eq!(page.records[1].agent_id, "0001001100000005");

        // 终态推进后状态桶变了，缓存必须失效；带过滤的 offset 也要正确。
        tree.finish("0001001100000002", RemoteAgentState::Completed);
        tree.finish("0001001100000004", RemoteAgentState::Completed);
        let page = tree.page(0, 10, Some(RemoteAgentState::Completed));
        assert_eq!(page.total, 2);
        assert_eq!(page.records[0].agent_id, "0001001100000002");
        // 状态桶的 offset 分页走缓存切片，也必须按桶内顺序定位。
        let page = tree.page(1, 1, Some(RemoteAgentState::Completed));
        assert_eq!(page.total, 2);
        assert_eq!(page.records[0].agent_id, "0001001100000004");

        // 新增 ID 后整体索引也要重建。
        tree.register(&identity("0001001100000006", None, 1), "rank6")
            .unwrap();
        let page = tree.page(4, 2, None);
        assert_eq!(page.total, 6);
        assert_eq!(page.records[0].agent_id, "0001001100000005");
        assert_eq!(page.records[1].agent_id, "0001001100000006");
    }

    #[test]
    fn cursor_page_walks_in_id_order_with_and_without_state_filter() {
        let mut tree = RemoteAgentTree::new(10);
        for index in 1..=5 {
            tree.register(
                &identity(&format!("0001000c0000000{index}"), None, 1),
                &format!("t{index}"),
            )
            .unwrap();
        }
        tree.finish("0001000c00000001", RemoteAgentState::Completed);
        tree.finish("0001000c00000003", RemoteAgentState::Completed);

        let first = tree.page_after(None, 2, None);
        assert_eq!(first.total, 5);
        assert_eq!(first.records.len(), 2);
        assert_eq!(first.records[0].agent_id, "0001000c00000001");
        assert_eq!(first.records[1].agent_id, "0001000c00000002");
        assert!(first.has_more);
        assert_eq!(first.next_after.as_deref(), Some("0001000c00000002"));

        let second = tree.page_after(first.next_after.as_deref(), 2, None);
        assert_eq!(second.records.len(), 2);
        assert_eq!(second.records[0].agent_id, "0001000c00000003");
        assert_eq!(second.records[1].agent_id, "0001000c00000004");
        assert!(second.has_more);

        let third = tree.page_after(second.next_after.as_deref(), 2, None);
        assert_eq!(third.records.len(), 1);
        assert_eq!(third.records[0].agent_id, "0001000c00000005");
        assert!(!third.has_more);
        assert!(third.next_after.is_none());

        let first = tree.page_after(None, 1, Some(RemoteAgentState::Completed));
        assert_eq!(first.total, 2);
        assert_eq!(first.records[0].agent_id, "0001000c00000001");
        assert!(first.has_more);
        let second = tree.page_after(
            first.next_after.as_deref(),
            1,
            Some(RemoteAgentState::Completed),
        );
        assert_eq!(second.records[0].agent_id, "0001000c00000003");
        assert!(!second.has_more);
    }

    #[test]
    fn terminal_retention_evicts_by_finish_order_not_id_order() {
        let mut tree = RemoteAgentTree::new(10).with_terminal_limit(Some(1));
        for index in 1..=3 {
            tree.register(
                &identity(&format!("0001000f0000000{index}"), None, 1),
                &format!("t{index}"),
            )
            .unwrap();
        }
        // 完成顺序与 ID 顺序相反：2 先完成，1 其次，3 最后。
        tree.finish("0001000f00000002", RemoteAgentState::Completed);
        tree.finish("0001000f00000001", RemoteAgentState::Completed);
        // 上限 1：第二个完成时应淘汰更早完成的 2，而不是 ID 更小的 1。
        assert!(tree.record("0001000f00000002").is_none());
        assert!(tree.record("0001000f00000001").is_some());

        tree.finish("0001000f00000003", RemoteAgentState::Completed);
        assert!(tree.record("0001000f00000001").is_none());
        assert!(tree.record("0001000f00000003").is_some());
        assert_eq!(tree.terminal_count(), 1);
    }

    #[test]
    fn terminal_retention_reports_bounded_overflow_when_parents_are_pinned() {
        let mut tree = RemoteAgentTree::new(20).with_terminal_limit(Some(1));
        for index in 1..=2 {
            let parent = format!("000100120000000{index}");
            tree.register(&identity(&parent, None, 1), &format!("p{index}"))
                .unwrap();
            tree.register(
                &identity(&format!("000100120000001{index}"), Some(&parent), 2),
                &format!("c{index}"),
            )
            .unwrap();
            tree.finish(&parent, RemoteAgentState::Completed);
        }
        // 两个父记录都已完成，但各自仍有 Running 子节点：都不能删。
        let quota = tree.quota();
        assert_eq!(quota.terminal, 2);
        assert_eq!(quota.terminal_limit, Some(1));
        assert_eq!(quota.terminal_over_limit, 1);

        // 子节点结束后，父记录重新可淘汰，溢出会回收，但仍保留最新完成的父。
        tree.finish("0001001200000011", RemoteAgentState::Completed);
        tree.finish("0001001200000012", RemoteAgentState::Completed);
        assert_eq!(tree.quota().terminal_over_limit, 0);
        assert_eq!(tree.terminal_count(), 1);
    }

    #[test]
    fn terminal_retention_keeps_parents_that_still_have_children() {
        let mut tree = RemoteAgentTree::new(10).with_terminal_limit(Some(1));
        tree.register(&identity("0001001000000001", None, 1), "parent")
            .unwrap();
        tree.register(
            &identity("0001001000000002", Some("0001001000000001"), 2),
            "child",
        )
        .unwrap();
        tree.finish("0001001000000001", RemoteAgentState::Completed);
        tree.finish("0001001000000002", RemoteAgentState::Completed);
        // 父节点先完成，但仍有子节点，不能先被删；先淘汰叶子 child。
        assert!(tree.record("0001001000000001").is_some());
        assert!(tree.record("0001001000000002").is_none());
        assert_eq!(tree.terminal_count(), 1);

        let restored =
            RemoteAgentTree::from_records(tree.snapshot(), 10, 10, Some(1), true).unwrap();
        let parent = restored.record("0001001000000001").unwrap();
        assert_eq!(parent.depth, 1);
        assert_eq!(parent.finished_seq, 1);
    }

    #[test]
    fn terminal_retention_persists_finish_order_across_restore() {
        let mut source = RemoteAgentTree::new(10);
        source
            .register(&identity("0001001100000001", None, 1), "a")
            .unwrap();
        source
            .register(&identity("0001001100000002", None, 1), "b")
            .unwrap();
        source.finish("0001001100000002", RemoteAgentState::Completed);
        source.finish("0001001100000001", RemoteAgentState::Completed);
        assert_eq!(source.record("0001001100000002").unwrap().finished_seq, 1);
        assert_eq!(source.record("0001001100000001").unwrap().finished_seq, 2);

        let restored =
            RemoteAgentTree::from_records(source.snapshot(), 10, 10, Some(1), true).unwrap();
        // 恢复后仍先淘汰完成更早的 2，而不是 ID 更小的 1。
        assert!(restored.record("0001001100000002").is_none());
        assert!(restored.record("0001001100000001").is_some());
    }

    #[test]
    fn state_index_tracks_finish_remove_and_abort() {
        let mut tree = RemoteAgentTree::new(10);
        for index in 1..=4 {
            tree.register(
                &identity(&format!("0001000a0000000{index}"), None, 1),
                &format!("t{index}"),
            )
            .unwrap();
        }
        tree.finish("0001000a00000001", RemoteAgentState::Completed);
        tree.finish("0001000a00000002", RemoteAgentState::Failed);

        assert_eq!(tree.page(0, 10, Some(RemoteAgentState::Completed)).total, 1);
        assert_eq!(tree.page(0, 10, Some(RemoteAgentState::Failed)).total, 1);
        assert_eq!(tree.page(0, 10, Some(RemoteAgentState::Running)).total, 2);

        assert!(tree.remove("0001000a00000001"));
        assert_eq!(tree.page(0, 10, Some(RemoteAgentState::Completed)).total, 0);
        assert_eq!(
            tree.page(0, 10, Some(RemoteAgentState::Completed))
                .records
                .len(),
            0
        );

        tree.abort_running_on_load();
        assert_eq!(tree.page(0, 10, Some(RemoteAgentState::Running)).total, 0);
        assert_eq!(tree.page(0, 10, Some(RemoteAgentState::Aborted)).total, 2);
        assert_eq!(tree.page(0, 10, Some(RemoteAgentState::Failed)).total, 1);
        assert_eq!(tree.len(), 3);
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
        let mut restored =
            RemoteAgentTree::from_records(source.snapshot(), 10, 10, Some(1), true).unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored.terminal_count(), 1);
        assert!(restored.record("0001000800000003").is_some());
        assert_eq!(
            restored
                .page(0, 10, Some(RemoteAgentState::Completed))
                .total,
            1
        );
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

        let restored = RemoteAgentTree::from_records(source.snapshot(), 10, 2, None, true).unwrap();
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
    fn temp_state_path() -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("trit-agent-tree-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("agents.json")
    }

    fn journal_entry(seq: u64, op: AgentJournalOp) -> AgentJournalEntry {
        AgentJournalEntry { seq, op }
    }

    #[test]
    fn journal_replays_records_from_legacy_snapshot() {
        let path = temp_state_path();
        let mut legacy = RemoteAgentTree::new(10);
        legacy
            .register(&identity("0001000900000001", None, 1), "old")
            .unwrap();
        legacy.finish("0001000900000001", RemoteAgentState::Completed);
        std::fs::write(&path, serde_json::to_vec(&legacy.snapshot()).unwrap()).unwrap();

        let mut current = RemoteAgentTree::new(10);
        current
            .register(&identity("0001000900000002", None, 1), "new")
            .unwrap();
        let new = current.record("0001000900000002").unwrap().clone();
        append_agent_journal(
            &path,
            &journal_entry(1, AgentJournalOp::Register { record: new }),
        )
        .unwrap();
        append_agent_journal(
            &path,
            &journal_entry(
                2,
                AgentJournalOp::Finish {
                    agent_id: "0001000900000002".into(),
                    state: RemoteAgentState::Completed,
                    finished_seq: 0,
                    evicted: Vec::new(),
                },
            ),
        )
        .unwrap();

        let loaded = load_remote_agent_tree(&path, 10, 10, None).unwrap();
        assert_eq!(loaded.next_seq, 3);
        assert_eq!(loaded.journal_events, 2);
        assert_eq!(loaded.tree.len(), 2);
        assert_eq!(
            loaded.tree.record("0001000900000001").unwrap().state,
            RemoteAgentState::Completed
        );
        assert_eq!(
            loaded.tree.record("0001000900000002").unwrap().state,
            RemoteAgentState::Completed
        );
        assert_eq!(loaded.tree.active_count(), 0);
    }

    #[test]
    fn journal_skips_checkpointed_events_and_keeps_new_ones() {
        let path = temp_state_path();
        let mut source = RemoteAgentTree::new(10);
        source
            .register(&identity("0001000a00000001", None, 1), "a")
            .unwrap();
        source
            .register(&identity("0001000a00000002", None, 1), "b")
            .unwrap();
        let record_a = source.record("0001000a00000001").unwrap().clone();
        let record_b = source.record("0001000a00000002").unwrap().clone();
        source.finish("0001000a00000001", RemoteAgentState::Completed);
        save_remote_agent_tree(&path, &source, 3).unwrap();
        append_agent_journal(
            &path,
            &journal_entry(
                1,
                AgentJournalOp::Register {
                    record: record_a.clone(),
                },
            ),
        )
        .unwrap();
        append_agent_journal(
            &path,
            &journal_entry(2, AgentJournalOp::Register { record: record_b }),
        )
        .unwrap();
        append_agent_journal(
            &path,
            &journal_entry(
                3,
                AgentJournalOp::Finish {
                    agent_id: record_a.agent_id.clone(),
                    state: RemoteAgentState::Completed,
                    finished_seq: 0,
                    evicted: Vec::new(),
                },
            ),
        )
        .unwrap();

        let mut newer = RemoteAgentTree::new(10);
        newer
            .register(&identity("0001000a00000003", None, 1), "c")
            .unwrap();
        let new_record = newer.record("0001000a00000003").unwrap().clone();
        append_agent_journal(
            &path,
            &journal_entry(4, AgentJournalOp::Register { record: new_record }),
        )
        .unwrap();

        let loaded = load_remote_agent_tree(&path, 10, 10, None).unwrap();
        assert_eq!(loaded.next_seq, 5);
        assert_eq!(loaded.journal_events, 4);
        assert_eq!(loaded.tree.len(), 3);
        assert_eq!(
            loaded.tree.record("0001000a00000001").unwrap().state,
            RemoteAgentState::Completed
        );
        // 快照里的 running 在重启时降为 aborted；它被 checkpoint 跳过，不能复活。
        assert_eq!(
            loaded.tree.record("0001000a00000002").unwrap().state,
            RemoteAgentState::Aborted
        );
        // 日志重放出的 running 同样属于上次进程遗留，加载后降为 aborted。
        assert_eq!(
            loaded.tree.record("0001000a00000003").unwrap().state,
            RemoteAgentState::Aborted
        );
        assert_eq!(loaded.tree.active_count(), 0);
    }

    #[test]
    fn partial_journal_tail_is_ignored_and_can_be_repaired() {
        let path = temp_state_path();
        let mut tree = RemoteAgentTree::new(10);
        tree.register(&identity("0001000b00000001", None, 1), "a")
            .unwrap();
        save_remote_agent_tree(&path, &RemoteAgentTree::new(10), 0).unwrap();
        let record = tree.record("0001000b00000001").unwrap().clone();
        append_agent_journal(
            &path,
            &journal_entry(1, AgentJournalOp::Register { record }),
        )
        .unwrap();
        let journal = agent_journal_path(&path);
        let mut bytes = std::fs::read(&journal).unwrap();
        bytes.extend_from_slice(br#"{"seq":2,"op":"finish""#);
        std::fs::write(&journal, &bytes).unwrap();

        let loaded = load_remote_agent_tree(&path, 10, 10, None).unwrap();
        assert_eq!(loaded.journal_events, 1);
        assert_eq!(loaded.tree.len(), 1);
        repair_agent_journal(&path).unwrap();
        assert!(std::fs::read(&journal).unwrap().ends_with(b"\n"));

        append_agent_journal(
            &path,
            &journal_entry(
                2,
                AgentJournalOp::Finish {
                    agent_id: "0001000b00000001".into(),
                    state: RemoteAgentState::Failed,
                    finished_seq: 0,
                    evicted: Vec::new(),
                },
            ),
        )
        .unwrap();
        let loaded = load_remote_agent_tree(&path, 10, 10, None).unwrap();
        assert_eq!(
            loaded.tree.record("0001000b00000001").unwrap().state,
            RemoteAgentState::Failed
        );
    }

    #[test]
    fn corrupt_journal_middle_fails_closed() {
        let path = temp_state_path();
        save_remote_agent_tree(&path, &RemoteAgentTree::new(10), 0).unwrap();
        let journal = agent_journal_path(&path);
        std::fs::write(&journal, b"{\"seq\":1,\"op\":\"finish\"}\nnot json\n").unwrap();
        let error = load_remote_agent_tree(&path, 10, 10, None).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }
}
