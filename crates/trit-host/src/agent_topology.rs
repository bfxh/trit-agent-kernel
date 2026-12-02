//! 子智能体运行时树（首版）。
//!
//! 解决的问题不是“再写一套调度”，而是给已经存在的子智能体进程补上四件事：
//!
//! 1. **身份**：32 位机器 ID + 人类别名。别名是主键，ID 是协议里的稳定句柄；
//!    列表永远同时显示 `alias#hex`，避免用户对着 32 位数字猜“这是谁”。
//! 2. **层级**：父/子、深度上限、单父并发子数上限；嵌套只在运行时展开，不写进
//!    静态计划。
//! 3. **能力边界**：弱档默认只读、禁止改代码、禁止安全扫描；模型默认跟随主模型，
//!    但子节点在 spawn 时拿的是快照，主模型后来变化不会回写已经在跑的子节点。
//! 4. **资源与协作**：spawn 前至少保留 1 GiB 空闲内存；兄弟写域重叠直接拒绝；
//!    进度可向 N 层祖先上卷，`@alias` 可以召唤另一个已知子智能体。
//!
//! 这一层不 spawn 进程，也不做持久化：它只维护运行中的拓扑和事件。真正的进程
//! 由 `subagent_process` / `subagent_cli` 承载；跨机迁移仍走
//! `session_migration` 的 bundle，不在这里偷偷复制密钥。

use std::collections::{BTreeMap, VecDeque};
use std::fmt;

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use thiserror::Error;
use trit_orch::AccessMode;

use crate::ReasoningEffort;

/// spawn 前必须保留的空闲内存：1 GiB。工具命令行自身占用的部分不从这份预算里扣。
pub const MIN_FREE_MEMORY_BYTES: u64 = 1024 * 1024 * 1024;
/// 每个新子智能体的额外预留；默认 0，宿主可按模型/工具规模调高。
pub const DEFAULT_PER_AGENT_MEMORY_RESERVE_BYTES: u64 = 0;
/// 默认最大嵌套深度：root 为 0，最深子智能体为 3。
pub const MAX_AGENT_DEPTH: u32 = 3;
/// 默认单父并发子智能体上限。
pub const MAX_AGENT_CHILDREN: usize = 8;
/// 一次批量 spawn 的硬上限，防止命令行里一个数字就开出几千个节点。
pub const MAX_SPAWN_BATCH: usize = 32;
/// 事件环形缓冲的默认上限；超过后丢最旧事件，避免事件日志无限涨内存。
pub const MAX_AGENT_EVENTS: usize = 1024;

/// 拓扑层错误。全部 fail closed，不把未知选择器猜成某个 agent。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AgentTopologyError {
    #[error("agent alias must not be blank")]
    BlankAlias,
    #[error("agent alias {alias:?} contains a reserved character")]
    AliasReserved { alias: String },
    #[error("agent alias {alias:?} is already registered as {existing}")]
    DuplicateAlias { alias: String, existing: String },
    #[error("agent {selector:?} is unknown")]
    UnknownAgent { selector: String },
    #[error("agent selector {selector:?} is ambiguous: {candidates:?}")]
    AmbiguousAgent {
        selector: String,
        candidates: Vec<String>,
    },
    #[error("agent {agent} is not active")]
    NotActive { agent: String },
    #[error("main agent cannot be closed")]
    CannotCloseMain,
    #[error("agent {agent} still has {children} active child agent(s); use cascade")]
    HasActiveChildren { agent: String, children: usize },
    #[error("depth {depth} exceeds max {max}")]
    DepthLimit { depth: u32, max: u32 },
    #[error("parent {parent} already has {children} active child agent(s), max {max}")]
    ChildLimit {
        parent: String,
        children: usize,
        max: usize,
    },
    #[error("spawn batch {count} exceeds max {max}")]
    BatchTooLarge { count: usize, max: usize },
    #[error("weak tier cannot do {task_kind}; set the explicit override")]
    WeakTaskDenied { task_kind: &'static str },
    #[error("weak tier cannot write without allow_code_edits")]
    WeakWriteDenied,
    #[error("write scope {scope:?} is invalid: {reason}")]
    InvalidWriteScope { scope: String, reason: String },
    #[error("read-only profile must not declare a write scope")]
    ReadOnlyWriteScope,
    #[error("read-write profile must declare a write scope")]
    MissingWriteScope,
    #[error("sibling write scope {left:?} overlaps {right:?}")]
    SiblingWriteConflict { left: String, right: String },
    #[error("available memory is unknown; need at least {required} bytes free")]
    MemoryUnknown { required: u64 },
    #[error("only {available} bytes free, need at least {required}")]
    MemoryLow { available: u64, required: u64 },
    #[error("model provider/model must not be blank")]
    BlankModel,
    #[error("selector {selector:?} is not a valid 32-bit agent id")]
    InvalidAgentId { selector: String },
    #[error("agent event message must not be blank")]
    BlankEvent,
}

/// 32 位机器 ID；JSON 中按 8 位十六进制字符串读写。
///
/// 单独看 32 位数字很难映射到名字，所以对外展示永远用
/// [`AgentNode::handle`]：`alias#hex`。`AgentId` 只给协议和日志用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AgentId(u32);

impl AgentId {
    pub const fn from_raw(value: u32) -> Self {
        Self(value)
    }

    pub const fn raw(self) -> u32 {
        self.0
    }

    pub fn hex(self) -> String {
        format!("{:08x}", self.0)
    }

    /// 解析 `#1a2b3c4d`、`0x1a2b3c4d` 或 1..=8 位十六进制；纯数字也接受十进制。
    /// 选择器是否允许前缀匹配由 [`AgentRegistry::resolve`] 决定，不在这里放宽。
    pub fn parse(value: &str) -> Result<Self, AgentTopologyError> {
        let value = value.trim();
        let (value, hex_prefixed) = if let Some(value) = value.strip_prefix('#') {
            (value, true)
        } else if let Some(value) = value.strip_prefix("0x") {
            (value, true)
        } else {
            (value, false)
        };
        if value.is_empty() {
            return Err(AgentTopologyError::InvalidAgentId {
                selector: value.to_owned(),
            });
        }
        if !hex_prefixed && value.chars().all(|ch| ch.is_ascii_digit()) {
            let raw: u32 = value
                .parse()
                .map_err(|_| AgentTopologyError::InvalidAgentId {
                    selector: value.to_owned(),
                })?;
            return Ok(Self(raw));
        }
        if value.len() > 8 || !value.chars().all(|ch| ch.is_ascii_hexdigit()) {
            return Err(AgentTopologyError::InvalidAgentId {
                selector: value.to_owned(),
            });
        }
        let raw =
            u32::from_str_radix(value, 16).map_err(|_| AgentTopologyError::InvalidAgentId {
                selector: value.to_owned(),
            })?;
        Ok(Self(raw))
    }
}

impl fmt::Display for AgentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{}", self.hex())
    }
}

impl Serialize for AgentId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.hex())
    }
}

impl<'de> Deserialize<'de> for AgentId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct IdVisitor;
        impl<'de> Visitor<'de> for IdVisitor {
            type Value = AgentId;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an 8-digit hex agent id")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<AgentId, E> {
                AgentId::parse(value).map_err(E::custom)
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<AgentId, E> {
                Ok(AgentId::from_raw(value as u32))
            }
        }
        deserializer.deserialize_any(IdVisitor)
    }
}

impl TryFrom<String> for AgentId {
    type Error = AgentTopologyError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<AgentId> for String {
    fn from(value: AgentId) -> Self {
        value.hex()
    }
}

/// 能力档位。弱档不是“模型小”，而是默认能力更窄。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentTier {
    #[default]
    Strong,
    Weak,
}

impl AgentTier {
    pub const fn is_weak(self) -> bool {
        matches!(self, Self::Weak)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Strong => "strong",
            Self::Weak => "weak",
        }
    }
}

/// 子任务类别。弱档默认拒绝改代码和挖漏洞，但可以读代码、做知识整理。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentTaskKind {
    #[default]
    General,
    CodeKnowledge,
    CodeEdit,
    SecurityScan,
}

impl AgentTaskKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::CodeKnowledge => "code_knowledge",
            Self::CodeEdit => "code_edit",
            Self::SecurityScan => "security_scan",
        }
    }
}

/// 子智能体的工具/写域契约。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentPermissions {
    pub access: AccessMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_scope: Option<String>,
    #[serde(default)]
    pub allow_code_edits: bool,
    #[serde(default)]
    pub allow_security_scan: bool,
}

impl Default for AgentPermissions {
    fn default() -> Self {
        Self::read_only()
    }
}

impl AgentPermissions {
    pub fn read_only() -> Self {
        Self {
            access: AccessMode::ReadOnly,
            write_scope: None,
            allow_code_edits: false,
            allow_security_scan: false,
        }
    }

    /// 弱档默认：只读、禁改代码、禁安全扫描。
    pub fn weak() -> Self {
        Self::read_only()
    }

    /// 显式放宽弱档；调用方必须自己承担风险，且仍然受写域互斥约束。
    pub fn weak_code_edit(scope: impl Into<String>) -> Self {
        Self {
            access: AccessMode::ReadWrite,
            write_scope: Some(scope.into()),
            allow_code_edits: true,
            allow_security_scan: false,
        }
    }

    pub fn workspace_write(scope: impl Into<String>) -> Self {
        Self {
            access: AccessMode::ReadWrite,
            write_scope: Some(scope.into()),
            allow_code_edits: true,
            allow_security_scan: true,
        }
    }

    pub fn is_read_only(&self) -> bool {
        self.access == AccessMode::ReadOnly
    }

    fn validate_for(&self, tier: AgentTier, kind: AgentTaskKind) -> Result<(), AgentTopologyError> {
        if self.access == AccessMode::ReadOnly && self.write_scope.is_some() {
            return Err(AgentTopologyError::ReadOnlyWriteScope);
        }
        if self.access == AccessMode::ReadWrite && self.write_scope.is_none() {
            return Err(AgentTopologyError::MissingWriteScope);
        }
        if let Some(scope) = self.write_scope.as_deref() {
            normalize_scope(scope)?;
        }
        if tier.is_weak() {
            if kind == AgentTaskKind::CodeEdit && !self.allow_code_edits {
                return Err(AgentTopologyError::WeakTaskDenied {
                    task_kind: kind.as_str(),
                });
            }
            if kind == AgentTaskKind::SecurityScan && !self.allow_security_scan {
                return Err(AgentTopologyError::WeakTaskDenied {
                    task_kind: kind.as_str(),
                });
            }
            if self.access == AccessMode::ReadWrite && !self.allow_code_edits {
                return Err(AgentTopologyError::WeakWriteDenied);
            }
        }
        Ok(())
    }
}

/// 模型绑定；`reasoning` 是这一档模型实际使用的推理档位。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelBinding {
    pub provider: String,
    pub model: String,
    #[serde(default = "default_reasoning")]
    pub reasoning: ReasoningEffort,
}

fn default_reasoning() -> ReasoningEffort {
    ReasoningEffort::High
}

impl ModelBinding {
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            reasoning: ReasoningEffort::High,
        }
    }

    pub fn with_reasoning(mut self, reasoning: ReasoningEffort) -> Self {
        self.reasoning = reasoning;
        self
    }

    fn validate(&self) -> Result<(), AgentTopologyError> {
        if self.provider.trim().is_empty() || self.model.trim().is_empty() {
            return Err(AgentTopologyError::BlankModel);
        }
        Ok(())
    }
}

/// 子节点怎么拿模型：默认跟随主模型；显式绑定则完全不继承。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "mode")]
pub enum ModelSelection {
    #[default]
    FollowMain,
    Explicit {
        provider: String,
        model: String,
    },
}

/// 子节点 spawn 时的模型快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSnapshot {
    pub binding: ModelBinding,
    /// spawn 时主模型已经变更过多少次；用于解释“为什么子节点没跟着变”。
    pub main_generation: u64,
    pub source: ModelSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelSource {
    FollowMain,
    Explicit,
}

/// 主/弱/交互三个模型位；子节点只在 spawn 时取快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelLineage {
    main: ModelBinding,
    weak: Option<ModelBinding>,
    interaction: Option<ModelBinding>,
    generation: u64,
}

impl ModelLineage {
    pub fn new(main: ModelBinding) -> Self {
        Self {
            main,
            weak: None,
            interaction: None,
            generation: 0,
        }
    }

    pub fn main(&self) -> &ModelBinding {
        &self.main
    }

    pub fn weak(&self) -> Option<&ModelBinding> {
        self.weak.as_ref()
    }

    pub fn interaction(&self) -> &ModelBinding {
        self.interaction.as_ref().unwrap_or(&self.main)
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// 主模型变更：只影响之后 spawn 的子节点，已经生成的快照不回写。
    pub fn set_main(&mut self, binding: ModelBinding) -> Result<u64, AgentTopologyError> {
        binding.validate()?;
        self.main = binding;
        self.generation = self.generation.saturating_add(1);
        Ok(self.generation)
    }

    pub fn set_weak(&mut self, binding: ModelBinding) -> Result<(), AgentTopologyError> {
        binding.validate()?;
        self.weak = Some(binding);
        Ok(())
    }

    pub fn set_interaction(&mut self, binding: ModelBinding) -> Result<(), AgentTopologyError> {
        binding.validate()?;
        self.interaction = Some(binding);
        Ok(())
    }

    fn child(&self, tier: AgentTier, selection: &ModelSelection) -> ModelSnapshot {
        let (mut binding, source) = match selection {
            ModelSelection::Explicit { provider, model } => (
                ModelBinding::new(provider.clone(), model.clone()),
                ModelSource::Explicit,
            ),
            ModelSelection::FollowMain => {
                let binding = if tier.is_weak() {
                    self.weak.clone().unwrap_or_else(|| self.main.clone())
                } else {
                    self.main.clone()
                };
                (binding, ModelSource::FollowMain)
            }
        };
        // 弱档的核心诉求是“给弱模型最高推理档”，不允许配置把它降下去。
        if tier.is_weak() {
            binding.reasoning = ReasoningEffort::High;
        }
        ModelSnapshot {
            binding,
            main_generation: self.generation,
            source,
        }
    }
}

/// spawn 请求。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnRequest {
    pub alias: String,
    #[serde(default)]
    pub tier: AgentTier,
    #[serde(default)]
    pub task_kind: AgentTaskKind,
    #[serde(default)]
    pub model: ModelSelection,
    #[serde(default)]
    pub permissions: AgentPermissions,
}

/// 批量 spawn：`count` 就是命令行里的“前面数字”，别名会自动编号。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnBatch {
    pub count: usize,
    #[serde(flatten)]
    pub request: SpawnRequest,
}

/// 节点状态；关闭的节点保留在树里供审计，但不再占并发子数。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentLifecycle {
    Active,
    Completed,
    Closed,
}

/// 一个运行中的子智能体节点。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentNode {
    pub id: AgentId,
    pub alias: String,
    pub parent: Option<AgentId>,
    pub depth: u32,
    pub tier: AgentTier,
    pub task_kind: AgentTaskKind,
    pub model: ModelSnapshot,
    pub permissions: AgentPermissions,
    pub state: AgentLifecycle,
    pub children: Vec<AgentId>,
    pub created_seq: u64,
}

impl AgentNode {
    /// 对外展示的唯一推荐形式：`alias#hex`。
    pub fn handle(&self) -> String {
        format!("{}#{}", self.alias, self.id.hex())
    }

    pub fn is_active(&self) -> bool {
        self.state == AgentLifecycle::Active
    }
}

/// 进度/协作事件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentEvent {
    pub seq: u64,
    pub from: AgentId,
    pub to: AgentId,
    pub kind: AgentEventKind,
    /// 还有多少子任务没完成；`Spawned` 等事件为 0。
    pub remaining: usize,
    pub message: String,
    /// 到来源节点的层级距离；1 表示直接父节点。
    pub depth_gap: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentEventKind {
    Spawned,
    Progress,
    Summon,
    Completed,
    Closed,
}

/// 内存策略；默认只要求 1 GiB 空闲，额外预留由宿主显式配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryPolicy {
    pub min_free_bytes: u64,
    pub per_agent_reserve_bytes: u64,
}

impl Default for MemoryPolicy {
    fn default() -> Self {
        Self {
            min_free_bytes: MIN_FREE_MEMORY_BYTES,
            per_agent_reserve_bytes: DEFAULT_PER_AGENT_MEMORY_RESERVE_BYTES,
        }
    }
}

impl MemoryPolicy {
    pub fn with_min_free_bytes(mut self, bytes: u64) -> Self {
        self.min_free_bytes = bytes;
        self
    }

    pub fn with_per_agent_reserve_bytes(mut self, bytes: u64) -> Self {
        self.per_agent_reserve_bytes = bytes;
        self
    }

    pub fn required_bytes(&self, new_agents: usize) -> u64 {
        self.min_free_bytes.saturating_add(
            self.per_agent_reserve_bytes
                .saturating_mul(new_agents as u64),
        )
    }

    /// 未知可用内存直接拒绝：宁可 spawn 失败，也不在 1G 线以下赌。
    pub fn check(
        &self,
        available_bytes: Option<u64>,
        new_agents: usize,
    ) -> Result<MemoryPermit, AgentTopologyError> {
        let required = self.required_bytes(new_agents.max(1));
        match available_bytes {
            Some(available) if available >= required => Ok(MemoryPermit {
                available_bytes: available,
                required_bytes: required,
            }),
            Some(available) => Err(AgentTopologyError::MemoryLow {
                available,
                required,
            }),
            None => Err(AgentTopologyError::MemoryUnknown { required }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryPermit {
    pub available_bytes: u64,
    pub required_bytes: u64,
}

/// 读当前可用内存；Linux 读 `MemAvailable`，Windows 走 `GlobalMemoryStatusEx`。
/// 其他平台返回 `None`，由 `MemoryPolicy::check` fail closed。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemMemory {
    pub available_bytes: Option<u64>,
}

impl SystemMemory {
    pub fn read() -> Self {
        Self {
            available_bytes: read_available_memory(),
        }
    }

    pub fn known(bytes: u64) -> Self {
        Self {
            available_bytes: Some(bytes),
        }
    }

    pub fn unknown() -> Self {
        Self {
            available_bytes: None,
        }
    }
}

#[cfg(target_os = "linux")]
fn read_available_memory() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("MemAvailable:") else {
            continue;
        };
        let value = rest.trim().split_whitespace().next()?.parse::<u64>().ok()?;
        return value.checked_mul(1024);
    }
    None
}

#[cfg(target_os = "windows")]
fn read_available_memory() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
    (ok != 0).then_some(status.ullAvailPhys)
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn read_available_memory() -> Option<u64> {
    None
}

/// 运行时树。
#[derive(Debug, Clone)]
pub struct AgentRegistry {
    nodes: BTreeMap<AgentId, AgentNode>,
    aliases: BTreeMap<String, AgentId>,
    main: AgentId,
    lineage: ModelLineage,
    memory: MemoryPolicy,
    max_depth: u32,
    max_children: usize,
    max_events: usize,
    next_seq: u64,
    events: VecDeque<AgentEvent>,
    next_event: u64,
}

impl AgentRegistry {
    /// 建一棵只有一个主智能体的树。主节点可写整个 workspace；子节点默认只读。
    pub fn new(
        main_alias: impl Into<String>,
        main_model: ModelBinding,
    ) -> Result<Self, AgentTopologyError> {
        let alias = normalize_alias(main_alias.into())?;
        main_model.validate()?;
        let main = AgentId::from_raw(derive_id(None, &alias));
        let mut aliases = BTreeMap::new();
        aliases.insert(alias.to_lowercase(), main);
        let node = AgentNode {
            id: main,
            alias,
            parent: None,
            depth: 0,
            tier: AgentTier::Strong,
            task_kind: AgentTaskKind::General,
            model: ModelSnapshot {
                binding: main_model.clone(),
                main_generation: 0,
                source: ModelSource::Explicit,
            },
            permissions: AgentPermissions {
                access: AccessMode::ReadWrite,
                write_scope: None,
                allow_code_edits: true,
                allow_security_scan: true,
            },
            state: AgentLifecycle::Active,
            children: Vec::new(),
            created_seq: 0,
        };
        let mut nodes = BTreeMap::new();
        nodes.insert(main, node);
        let mut registry = Self {
            nodes,
            aliases,
            main,
            lineage: ModelLineage::new(main_model),
            memory: MemoryPolicy::default(),
            max_depth: MAX_AGENT_DEPTH,
            max_children: MAX_AGENT_CHILDREN,
            max_events: MAX_AGENT_EVENTS,
            next_seq: 1,
            events: VecDeque::new(),
            next_event: 1,
        };
        registry.publish(AgentEventKind::Spawned, main, main, 0, "main agent".into());
        Ok(registry)
    }

    pub fn with_limits(mut self, max_depth: u32, max_children: usize) -> Self {
        self.max_depth = max_depth.max(1);
        self.max_children = max_children.max(1);
        self
    }

    pub fn with_memory_policy(mut self, memory: MemoryPolicy) -> Self {
        self.memory = memory;
        self
    }

    pub fn main_id(&self) -> AgentId {
        self.main
    }

    pub fn memory_policy(&self) -> &MemoryPolicy {
        &self.memory
    }

    pub fn lineage(&self) -> &ModelLineage {
        &self.lineage
    }

    pub fn node(&self, id: AgentId) -> Option<&AgentNode> {
        self.nodes.get(&id)
    }

    pub fn nodes(&self) -> impl Iterator<Item = &AgentNode> {
        self.nodes.values()
    }

    pub fn events(&self) -> impl Iterator<Item = &AgentEvent> {
        self.events.iter()
    }

    pub fn recent_events(&self, limit: usize) -> Vec<AgentEvent> {
        let start = self.events.len().saturating_sub(limit);
        self.events.iter().skip(start).cloned().collect()
    }

    pub fn active_count(&self) -> usize {
        self.nodes.values().filter(|node| node.is_active()).count()
    }

    /// 选择器优先级：`@alias` → 精确别名 → `#hex`/十进制 ID → 唯一 hex 前缀。
    ///
    /// 别名是主键；ID 只是给协议和日志的备用入口。前缀至少 4 位，歧义时列出
    /// 所有候选的 `alias#id`，不猜。
    pub fn resolve(&self, selector: &str) -> Result<AgentId, AgentTopologyError> {
        let selector = selector.trim();
        if selector.is_empty() {
            return Err(AgentTopologyError::UnknownAgent {
                selector: selector.to_owned(),
            });
        }
        if let Some(alias) = selector.strip_prefix('@') {
            return self.resolve_alias(alias);
        }
        if let Ok(id) = self.resolve_alias(selector) {
            return Ok(id);
        }
        // `alias#hex` 是 UI 里推荐展示的 handle，也允许直接粘贴回来。
        if let Some((alias, id)) = selector.split_once('#')
            && !alias.is_empty()
            && let Ok(id) = AgentId::parse(id)
            && self
                .resolve_alias(alias)
                .is_ok_and(|resolved| resolved == id)
        {
            return Ok(id);
        }
        let id_part = selector.strip_prefix('#').unwrap_or(selector);
        if selector.starts_with('#')
            || selector.starts_with("0x")
            || (id_part.len() == 8 && id_part.chars().all(|ch| ch.is_ascii_hexdigit()))
        {
            if let Ok(id) = AgentId::parse(id_part)
                && self.nodes.contains_key(&id)
            {
                return Ok(id);
            }
        }
        if selector.chars().all(|ch| ch.is_ascii_digit()) {
            if let Ok(id) = AgentId::parse(selector)
                && self.nodes.contains_key(&id)
            {
                return Ok(id);
            }
        }
        let hex = selector.strip_prefix('#').unwrap_or(selector);
        if hex.len() >= 4 && hex.chars().all(|ch| ch.is_ascii_hexdigit()) {
            let candidates: Vec<AgentId> = self
                .nodes
                .keys()
                .filter(|id| id.hex().starts_with(&hex.to_ascii_lowercase()))
                .copied()
                .collect();
            match candidates.as_slice() {
                [id] => return Ok(*id),
                [] => {}
                _ => {
                    return Err(AgentTopologyError::AmbiguousAgent {
                        selector: selector.to_owned(),
                        candidates: candidates
                            .iter()
                            .filter_map(|id| self.nodes.get(id).map(AgentNode::handle))
                            .collect(),
                    });
                }
            }
        }
        Err(AgentTopologyError::UnknownAgent {
            selector: selector.to_owned(),
        })
    }

    fn resolve_alias(&self, alias: &str) -> Result<AgentId, AgentTopologyError> {
        let alias = alias.trim();
        self.aliases
            .get(&alias.to_lowercase())
            .copied()
            .ok_or_else(|| AgentTopologyError::UnknownAgent {
                selector: alias.to_owned(),
            })
    }

    /// 在父节点下 spawn 一个子节点。`available_memory` 必须是 spawn 前的可用字节。
    pub fn spawn(
        &mut self,
        parent: AgentId,
        request: &SpawnRequest,
        available_memory: Option<u64>,
    ) -> Result<AgentId, AgentTopologyError> {
        self.memory.check(available_memory, 1)?;
        self.spawn_unchecked(parent, request)
    }

    /// 批量 spawn：先按 `count` 做一次总内存检查，再在克隆树上逐个插入；全部成功
    /// 才提交，任一失败不会留下半个批次。
    pub fn spawn_many(
        &mut self,
        parent: AgentId,
        batch: &SpawnBatch,
        available_memory: Option<u64>,
    ) -> Result<Vec<AgentId>, AgentTopologyError> {
        if batch.count == 0 || batch.count > MAX_SPAWN_BATCH {
            return Err(AgentTopologyError::BatchTooLarge {
                count: batch.count,
                max: MAX_SPAWN_BATCH,
            });
        }
        self.memory.check(available_memory, batch.count)?;
        let base = batch.request.alias.trim().to_owned();
        let mut trial = self.clone();
        let mut ids = Vec::with_capacity(batch.count);
        for index in 1..=batch.count {
            let mut request = batch.request.clone();
            request.alias = if batch.count == 1 {
                base.clone()
            } else {
                format!("{base}-{index:02}")
            };
            ids.push(trial.spawn_unchecked(parent, &request)?);
        }
        *self = trial;
        Ok(ids)
    }

    fn spawn_unchecked(
        &mut self,
        parent: AgentId,
        request: &SpawnRequest,
    ) -> Result<AgentId, AgentTopologyError> {
        let parent_node =
            self.nodes
                .get(&parent)
                .ok_or_else(|| AgentTopologyError::UnknownAgent {
                    selector: parent.to_string(),
                })?;
        if !parent_node.is_active() {
            return Err(AgentTopologyError::NotActive {
                agent: parent_node.handle(),
            });
        }
        let alias = normalize_alias(request.alias.clone())?;
        if self.aliases.contains_key(&alias.to_lowercase()) {
            return Err(AgentTopologyError::DuplicateAlias {
                alias: alias.clone(),
                existing: self
                    .aliases
                    .get(&alias.to_lowercase())
                    .and_then(|id| self.nodes.get(id))
                    .map(AgentNode::handle)
                    .unwrap_or_else(|| alias.clone()),
            });
        }
        let depth = parent_node.depth.saturating_add(1);
        if depth > self.max_depth {
            return Err(AgentTopologyError::DepthLimit {
                depth,
                max: self.max_depth,
            });
        }
        let active_children = self
            .nodes
            .get(&parent)
            .map(|node| {
                node.children
                    .iter()
                    .filter_map(|child| self.nodes.get(child))
                    .filter(|child| child.is_active())
                    .count()
            })
            .unwrap_or(0);
        if active_children >= self.max_children {
            return Err(AgentTopologyError::ChildLimit {
                parent: parent_node.handle(),
                children: active_children,
                max: self.max_children,
            });
        }
        request
            .permissions
            .validate_for(request.tier, request.task_kind)?;
        self.check_sibling_scope(parent, &request.permissions)?;
        let model = self.lineage.child(request.tier, &request.model);
        model.binding.validate()?;
        let id = self.allocate_id(parent, &alias);
        let node = AgentNode {
            id,
            alias: alias.clone(),
            parent: Some(parent),
            depth,
            tier: request.tier,
            task_kind: request.task_kind,
            model,
            permissions: request.permissions.clone(),
            state: AgentLifecycle::Active,
            children: Vec::new(),
            created_seq: self.next_seq,
        };
        self.next_seq = self.next_seq.saturating_add(1);
        self.aliases.insert(alias.to_lowercase(), id);
        self.nodes.insert(id, node);
        if let Some(parent_node) = self.nodes.get_mut(&parent) {
            parent_node.children.push(id);
        }
        self.publish(AgentEventKind::Spawned, parent, id, 0, String::new());
        Ok(id)
    }

    fn allocate_id(&self, parent: AgentId, alias: &str) -> AgentId {
        let mut raw = derive_id(Some(parent), alias);
        loop {
            let id = AgentId::from_raw(raw);
            if !self.nodes.contains_key(&id) {
                return id;
            }
            raw = raw.wrapping_add(1);
        }
    }

    fn check_sibling_scope(
        &self,
        parent: AgentId,
        request: &AgentPermissions,
    ) -> Result<(), AgentTopologyError> {
        if request.is_read_only() {
            return Ok(());
        }
        let Some(parent_node) = self.nodes.get(&parent) else {
            return Ok(());
        };
        for sibling in &parent_node.children {
            let Some(sibling) = self.nodes.get(sibling) else {
                continue;
            };
            if !sibling.is_active() || sibling.permissions.is_read_only() {
                continue;
            }
            let left = sibling.permissions.write_scope.as_deref();
            let right = request.write_scope.as_deref();
            if scopes_overlap(left, right) {
                return Err(AgentTopologyError::SiblingWriteConflict {
                    left: sibling.handle(),
                    right: request
                        .write_scope
                        .clone()
                        .unwrap_or_else(|| "workspace".into()),
                });
            }
        }
        Ok(())
    }

    /// 主模型变更：主节点自身跟着变，已存在的子节点保持快照；新子节点用新模型。
    pub fn set_main_model(&mut self, binding: ModelBinding) -> Result<u64, AgentTopologyError> {
        let generation = self.lineage.set_main(binding.clone())?;
        if let Some(node) = self.nodes.get_mut(&self.main) {
            node.model = ModelSnapshot {
                binding,
                main_generation: generation,
                source: ModelSource::Explicit,
            };
        }
        Ok(generation)
    }

    pub fn set_weak_model(&mut self, binding: ModelBinding) -> Result<(), AgentTopologyError> {
        self.lineage.set_weak(binding)
    }

    /// 交互模型单独配置；不影响任何已 spawn 的子节点，也不改主模型代。
    pub fn set_interaction_model(
        &mut self,
        binding: ModelBinding,
    ) -> Result<(), AgentTopologyError> {
        self.lineage.set_interaction(binding)
    }

    pub fn interaction_model(&self) -> &ModelBinding {
        self.lineage.interaction()
    }

    /// 从 `from` 向祖先上卷事件；`levels=0` 表示一直卷到主节点。
    pub fn notify_ancestors(
        &mut self,
        from: AgentId,
        kind: AgentEventKind,
        message: impl Into<String>,
        remaining: usize,
        levels: u32,
    ) -> Result<Vec<AgentEvent>, AgentTopologyError> {
        let from_node = self
            .nodes
            .get(&from)
            .ok_or_else(|| AgentTopologyError::UnknownAgent {
                selector: from.to_string(),
            })?;
        let message = message.into();
        if message.trim().is_empty() {
            return Err(AgentTopologyError::BlankEvent);
        }
        let ancestor = from_node.parent;
        let mut events = Vec::new();
        let mut next = ancestor;
        let mut gap = 1u32;
        while let Some(id) = next {
            if levels != 0 && gap > levels {
                break;
            }
            let event = self.publish(kind, from, id, remaining, message.clone());
            events.push(event);
            next = self.nodes.get(&id).and_then(|node| node.parent);
            gap = gap.saturating_add(1);
        }
        Ok(events)
    }

    /// 广播“还剩多少子任务没完成”。返回实际收到事件的祖先。
    pub fn broadcast_progress(
        &mut self,
        from: AgentId,
        remaining: usize,
        levels: u32,
    ) -> Result<Vec<AgentEvent>, AgentTopologyError> {
        self.notify_ancestors(
            from,
            AgentEventKind::Progress,
            format!("remaining={remaining}"),
            remaining,
            levels,
        )
    }

    /// `@alias` 召唤一个已知子智能体；事件只发给目标，不广播给无关节点。
    pub fn summon(
        &mut self,
        from: AgentId,
        target: &str,
        message: impl Into<String>,
    ) -> Result<AgentEvent, AgentTopologyError> {
        let to = self.resolve(target)?;
        let from_node = self
            .nodes
            .get(&from)
            .ok_or_else(|| AgentTopologyError::UnknownAgent {
                selector: from.to_string(),
            })?;
        if !from_node.is_active() {
            return Err(AgentTopologyError::NotActive {
                agent: from_node.handle(),
            });
        }
        let message = message.into();
        if message.trim().is_empty() {
            return Err(AgentTopologyError::BlankEvent);
        }
        Ok(self.publish(AgentEventKind::Summon, from, to, 0, message))
    }

    /// 标记完成；不关闭节点，仍允许它继续派生子任务。
    pub fn complete(&mut self, id: AgentId) -> Result<(), AgentTopologyError> {
        let node = self
            .nodes
            .get_mut(&id)
            .ok_or_else(|| AgentTopologyError::UnknownAgent {
                selector: id.to_string(),
            })?;
        if !node.is_active() {
            return Err(AgentTopologyError::NotActive {
                agent: node.handle(),
            });
        }
        node.state = AgentLifecycle::Completed;
        let parent = node.parent;
        if let Some(parent) = parent {
            self.publish(AgentEventKind::Completed, id, parent, 0, String::new());
        }
        Ok(())
    }

    /// 关闭一个节点。默认拒绝关闭有活跃子节点的父节点；`cascade=true` 时递归关闭。
    /// 主节点不允许关闭。
    pub fn close(
        &mut self,
        target: &str,
        cascade: bool,
    ) -> Result<Vec<AgentId>, AgentTopologyError> {
        let id = self.resolve(target)?;
        if id == self.main {
            return Err(AgentTopologyError::CannotCloseMain);
        }
        let active_children = self
            .nodes
            .get(&id)
            .map(|node| {
                node.children
                    .iter()
                    .filter_map(|child| self.nodes.get(child))
                    .filter(|child| child.is_active())
                    .count()
            })
            .unwrap_or(0);
        if active_children > 0 && !cascade {
            let handle = self
                .nodes
                .get(&id)
                .map(AgentNode::handle)
                .unwrap_or_else(|| id.to_string());
            return Err(AgentTopologyError::HasActiveChildren {
                agent: handle,
                children: active_children,
            });
        }
        let mut closed = Vec::new();
        self.close_recursive(id, cascade, &mut closed);
        Ok(closed)
    }

    fn close_recursive(&mut self, id: AgentId, cascade: bool, closed: &mut Vec<AgentId>) {
        let children = self
            .nodes
            .get(&id)
            .map(|node| node.children.clone())
            .unwrap_or_default();
        if cascade {
            for child in children {
                self.close_recursive(child, true, closed);
            }
        }
        let parent = self.nodes.get(&id).and_then(|node| node.parent);
        if let Some(node) = self.nodes.get_mut(&id) {
            if node.state == AgentLifecycle::Closed {
                return;
            }
            node.state = AgentLifecycle::Closed;
            closed.push(id);
        }
        if let Some(parent) = parent {
            self.publish(AgentEventKind::Closed, id, parent, 0, String::new());
        }
    }

    /// 节点的后代（含自己），按深度优先；用于审计和迁移清单。
    pub fn descendants(&self, root: AgentId) -> Vec<AgentNode> {
        let mut out = Vec::new();
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            let Some(node) = self.nodes.get(&id) else {
                continue;
            };
            out.push(node.clone());
            for child in node.children.iter().rev() {
                stack.push(*child);
            }
        }
        out
    }

    fn publish(
        &mut self,
        kind: AgentEventKind,
        from: AgentId,
        to: AgentId,
        remaining: usize,
        message: String,
    ) -> AgentEvent {
        let seq = self.next_event;
        self.next_event = self.next_event.saturating_add(1);
        let depth_gap = self
            .nodes
            .get(&from)
            .and_then(|from_node| {
                self.nodes
                    .get(&to)
                    .map(|to_node| from_node.depth.saturating_sub(to_node.depth))
            })
            .unwrap_or(0);
        let event = AgentEvent {
            seq,
            from,
            to,
            kind,
            remaining,
            message,
            depth_gap,
        };
        self.events.push_back(event.clone());
        while self.events.len() > self.max_events {
            self.events.pop_front();
        }
        event
    }

    /// 当前无活跃子节点时，父节点可以再 spawn；别名仍然全局唯一。
    pub fn can_spawn_child(&self, parent: AgentId) -> bool {
        self.nodes.get(&parent).is_some_and(|node| {
            node.is_active()
                && node
                    .children
                    .iter()
                    .filter_map(|child| self.nodes.get(child))
                    .filter(|child| child.is_active())
                    .count()
                    < self.max_children
                && node.depth < self.max_depth
        })
    }

    pub fn children(&self, parent: AgentId) -> Vec<AgentNode> {
        self.nodes
            .get(&parent)
            .map(|node| {
                node.children
                    .iter()
                    .filter_map(|child| self.nodes.get(child).cloned())
                    .collect()
            })
            .unwrap_or_default()
    }
}

fn normalize_alias(alias: String) -> Result<String, AgentTopologyError> {
    let alias = alias.trim().to_owned();
    if alias.is_empty() {
        return Err(AgentTopologyError::BlankAlias);
    }
    if alias.len() > 64 {
        return Err(AgentTopologyError::AliasReserved { alias });
    }
    if alias
        .chars()
        .any(|ch| ch.is_whitespace() || matches!(ch, '#' | '@' | '/' | '\\' | ':'))
    {
        return Err(AgentTopologyError::AliasReserved { alias });
    }
    Ok(alias)
}

/// workspace 相对写域；拒绝绝对路径、空段、`.`/`..` 和反斜杠。
fn normalize_scope(scope: &str) -> Result<String, AgentTopologyError> {
    let scope = scope.trim().replace('\\', "/");
    if scope.is_empty() || scope.starts_with('/') {
        return Err(AgentTopologyError::InvalidWriteScope {
            scope,
            reason: "empty or absolute path".into(),
        });
    }
    let mut parts = Vec::new();
    for part in scope.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(AgentTopologyError::InvalidWriteScope {
                scope,
                reason: "scope must be a normalized relative subdirectory".into(),
            });
        }
        parts.push(part);
    }
    Ok(parts.join("/"))
}

fn scopes_overlap(left: Option<&str>, right: Option<&str>) -> bool {
    let (Some(left), Some(right)) = (left, right) else {
        return true;
    };
    let left = left.replace('\\', "/");
    let right = right.replace('\\', "/");
    left == right
        || left.strip_prefix(&format!("{right}/")).is_some()
        || right.strip_prefix(&format!("{left}/")).is_some()
}

fn derive_id(parent: Option<AgentId>, alias: &str) -> u32 {
    let mut hash = 0x811c9dc5u32;
    if let Some(parent) = parent {
        hash ^= parent.raw();
        hash = hash.wrapping_mul(0x01000193);
    }
    for byte in alias.to_lowercase().bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x01000193);
    }
    if hash == 0 { 1 } else { hash }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model() -> ModelBinding {
        ModelBinding::new("openai", "strong")
    }

    fn memory() -> Option<u64> {
        Some(MIN_FREE_MEMORY_BYTES + 256 * 1024 * 1024)
    }

    fn child(alias: &str) -> SpawnRequest {
        SpawnRequest {
            alias: alias.into(),
            ..SpawnRequest::default()
        }
    }

    fn spawn(registry: &mut AgentRegistry, parent: AgentId, request: SpawnRequest) -> AgentId {
        registry.spawn(parent, &request, memory()).unwrap()
    }

    #[test]
    fn ids_are_short_and_alias_is_the_primary_selector() {
        let mut registry = AgentRegistry::new("main", model()).unwrap();
        let main = registry.main_id();
        let ui = spawn(&mut registry, main, child("UI"));
        let node = registry.node(ui).unwrap();
        assert_eq!(node.alias, "UI");
        assert_eq!(node.handle(), format!("UI#{}", node.id.hex()));
        assert_eq!(node.id.raw() & 0xffff_ffff, node.id.raw());

        assert_eq!(registry.resolve("ui").unwrap(), ui);
        assert_eq!(registry.resolve("@UI").unwrap(), ui);
        assert_eq!(registry.resolve(&node.id.to_string()).unwrap(), ui);
        assert_eq!(registry.resolve(&node.id.hex()).unwrap(), ui);
        assert_eq!(
            registry.resolve(&node.id.hex()[..4]).unwrap(),
            ui,
            "4-char hex prefix is the minimum"
        );
        assert!(registry.resolve("nobody").is_err());
    }

    #[test]
    fn depth_and_child_limits_fail_closed() {
        let mut registry = AgentRegistry::new("main", model())
            .unwrap()
            .with_limits(2, 1);
        let main = registry.main_id();
        let a = spawn(&mut registry, main, child("a"));
        let b = spawn(&mut registry, a, child("b"));
        let mut too_deep = child("c");
        too_deep.permissions = AgentPermissions::read_only();
        let error = registry.spawn(b, &too_deep, memory()).unwrap_err();
        assert!(matches!(
            error,
            AgentTopologyError::DepthLimit { depth: 3, max: 2 }
        ));

        let second = child("sibling");
        let error = registry.spawn(main, &second, memory()).unwrap_err();
        assert!(matches!(
            error,
            AgentTopologyError::ChildLimit { max: 1, .. }
        ));
    }

    #[test]
    fn weak_tier_is_read_only_and_denies_code_edit_and_security_scan_by_default() {
        let mut registry = AgentRegistry::new("main", model()).unwrap();
        let main = registry.main_id();
        registry
            .set_weak_model(ModelBinding::new("deepseek", "qwen-3b"))
            .unwrap();
        let weak = spawn(
            &mut registry,
            main,
            SpawnRequest {
                alias: "weak-reader".into(),
                tier: AgentTier::Weak,
                task_kind: AgentTaskKind::CodeKnowledge,
                ..SpawnRequest::default()
            },
        );
        let node = registry.node(weak).unwrap();
        assert!(node.permissions.is_read_only());
        assert_eq!(node.model.binding.model, "qwen-3b");
        assert_eq!(node.model.binding.reasoning, ReasoningEffort::High);

        let mut edit = child("weak-editor");
        edit.tier = AgentTier::Weak;
        edit.task_kind = AgentTaskKind::CodeEdit;
        let error = registry.spawn(main, &edit, memory()).unwrap_err();
        assert!(matches!(error, AgentTopologyError::WeakTaskDenied { .. }));

        let mut scan = child("weak-scan");
        scan.tier = AgentTier::Weak;
        scan.task_kind = AgentTaskKind::SecurityScan;
        let error = registry.spawn(main, &scan, memory()).unwrap_err();
        assert!(matches!(error, AgentTopologyError::WeakTaskDenied { .. }));

        let mut override_edit = child("weak-override");
        override_edit.tier = AgentTier::Weak;
        override_edit.task_kind = AgentTaskKind::CodeEdit;
        override_edit.permissions = AgentPermissions::weak_code_edit("src/weak");
        let id = registry.spawn(main, &override_edit, memory()).unwrap();
        assert!(registry.node(id).unwrap().permissions.allow_code_edits);
    }

    #[test]
    fn sibling_write_scopes_must_not_overlap() {
        let mut registry = AgentRegistry::new("main", model()).unwrap();
        let main = registry.main_id();
        let mut ui = child("ui");
        ui.permissions = AgentPermissions::workspace_write("src/ui");
        spawn(&mut registry, main, ui);

        let mut nested = child("nested");
        nested.permissions = AgentPermissions::workspace_write("src/ui/components");
        let error = registry.spawn(main, &nested, memory()).unwrap_err();
        assert!(matches!(
            error,
            AgentTopologyError::SiblingWriteConflict { .. }
        ));

        let mut api = child("api");
        api.permissions = AgentPermissions::workspace_write("src/api");
        assert!(registry.spawn(main, &api, memory()).is_ok());
    }

    #[test]
    fn memory_guard_requires_one_gib_free() {
        let policy = MemoryPolicy::default();
        assert!(policy.check(Some(MIN_FREE_MEMORY_BYTES), 1).is_ok());
        let error = policy
            .check(Some(MIN_FREE_MEMORY_BYTES - 1), 1)
            .unwrap_err();
        assert!(matches!(error, AgentTopologyError::MemoryLow { .. }));
        assert!(matches!(
            policy.check(None, 1).unwrap_err(),
            AgentTopologyError::MemoryUnknown { .. }
        ));
    }

    #[test]
    fn batch_spawn_is_atomic_and_numbered() {
        let mut registry = AgentRegistry::new("main", model()).unwrap();
        let main = registry.main_id();
        let batch = SpawnBatch {
            count: 3,
            request: child("worker"),
        };
        let ids = registry
            .spawn_many(
                main,
                &batch,
                Some(MIN_FREE_MEMORY_BYTES + 512 * 1024 * 1024),
            )
            .unwrap();
        assert_eq!(ids.len(), 3);
        assert_eq!(registry.node(ids[0]).unwrap().alias, "worker-01");
        assert_eq!(registry.node(ids[2]).unwrap().alias, "worker-03");

        let mut bad = batch.clone();
        bad.request.alias = "same".into();
        bad.count = 1;
        registry
            .spawn_many(main, &bad, Some(MIN_FREE_MEMORY_BYTES))
            .unwrap();
        // worker-01 已存在；用 base=worker、count=2 让第一项 `worker-01` 冲突，
        // 验证失败时第二项 `worker-02` 不会被留下。
        let collision = SpawnBatch {
            count: 2,
            request: child("worker"),
        };
        let before = registry.active_count();
        assert!(
            registry
                .spawn_many(main, &collision, Some(MIN_FREE_MEMORY_BYTES))
                .is_err()
        );
        assert_eq!(registry.active_count(), before);
    }

    #[test]
    fn main_model_update_does_not_rewrite_existing_children() {
        let mut registry = AgentRegistry::new("main", model()).unwrap();
        let main = registry.main_id();
        let old = spawn(&mut registry, main, child("old"));
        assert_eq!(registry.node(old).unwrap().model.binding.model, "strong");
        assert_eq!(registry.node(old).unwrap().model.main_generation, 0);

        let generation = registry
            .set_main_model(ModelBinding::new("openai", "strong-v2"))
            .unwrap();
        assert_eq!(generation, 1);
        assert_eq!(
            registry
                .node(registry.main_id())
                .unwrap()
                .model
                .binding
                .model,
            "strong-v2"
        );
        assert_eq!(registry.node(old).unwrap().model.binding.model, "strong");

        let new = spawn(&mut registry, main, child("new"));
        assert_eq!(registry.node(new).unwrap().model.binding.model, "strong-v2");
        assert_eq!(registry.node(new).unwrap().model.main_generation, 1);

        registry
            .set_interaction_model(ModelBinding::new("openai", "chat-model"))
            .unwrap();
        assert_eq!(registry.interaction_model().model, "chat-model");
    }

    #[test]
    fn progress_rolls_up_only_n_levels() {
        let mut registry = AgentRegistry::new("main", model())
            .unwrap()
            .with_limits(4, 2);
        let main = registry.main_id();
        let a = spawn(&mut registry, main, child("a"));
        let b = spawn(&mut registry, a, child("b"));
        let c = spawn(&mut registry, b, child("c"));

        let events = registry.broadcast_progress(c, 7, 2).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].to, b);
        assert_eq!(events[0].remaining, 7);
        assert_eq!(events[0].depth_gap, 1);
        assert_eq!(events[1].to, a);
        assert_eq!(events[1].depth_gap, 2);
        assert!(!events.iter().any(|event| event.to == registry.main_id()));

        let all = registry.broadcast_progress(c, 3, 0).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all.last().unwrap().to, registry.main_id());
    }

    #[test]
    fn close_requires_cascade_and_frees_child_slot() {
        let mut registry = AgentRegistry::new("main", model())
            .unwrap()
            .with_limits(3, 1);
        let main = registry.main_id();
        let a = spawn(&mut registry, main, child("a"));
        let b = spawn(&mut registry, a, child("b"));
        let error = registry.close("a", false).unwrap_err();
        assert!(matches!(
            error,
            AgentTopologyError::HasActiveChildren { .. }
        ));

        let closed = registry.close("a", true).unwrap();
        assert_eq!(closed.len(), 2);
        assert_eq!(registry.node(a).unwrap().state, AgentLifecycle::Closed);
        assert_eq!(registry.node(b).unwrap().state, AgentLifecycle::Closed);
        assert!(registry.can_spawn_child(registry.main_id()));
        assert!(registry.spawn(main, &child("a2"), memory()).is_ok());
        assert!(registry.close(&main.to_string(), true).is_err());
    }

    #[test]
    fn summon_uses_alias_and_events_are_bounded() {
        let mut registry = AgentRegistry::new("main", model()).unwrap();
        let main = registry.main_id();
        let a = spawn(&mut registry, main, child("a"));
        let b = spawn(&mut registry, main, child("b"));
        let event = registry.summon(a, "@b", "handoff").unwrap();
        assert_eq!(event.from, a);
        assert_eq!(event.to, b);
        assert_eq!(event.kind, AgentEventKind::Summon);

        for index in 0..(MAX_AGENT_EVENTS + 10) {
            registry
                .notify_ancestors(
                    a,
                    AgentEventKind::Progress,
                    format!("tick {index}"),
                    index,
                    0,
                )
                .unwrap();
        }
        assert_eq!(registry.events().count(), MAX_AGENT_EVENTS);
    }
}
