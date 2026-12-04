//! 会话迁移：把会话、缓存、上下文版本和钩子一起迁移。
//!
//! 这是纯计划层：不调用模型、不启动进程。缓存只在 provider/model/prefix
//! 完全兼容时复用；上下文按版本合并，旧版本只保留已有摘要，避免额外模型成本；
//! 钩子按契约哈希迁移，不兼容的交给宿主重新注册。所有动作都可由 MigrationPolicy 关闭。

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::context_layers::CacheLedger;

pub const SESSION_MIGRATION_SCHEMA: u32 = 1;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionRole {
    #[default]
    Primary,
    Subagent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextVersion {
    pub id: String,
    pub version: u64,
    #[serde(default)]
    pub content_hash: Option<String>,
    #[serde(default)]
    pub label: String,
    /// 已有的压缩摘要；迁移旧版本时只复用这个，不再调用模型。
    #[serde(default)]
    pub summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookDescriptor {
    pub id: String,
    pub event: String,
    pub contract_hash: String,
    #[serde(default)]
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMigrationBundle {
    pub schema: u32,
    pub session_id: String,
    #[serde(default)]
    pub role: SessionRole,
    pub project: String,
    pub provider: String,
    pub model: String,
    pub prefix_fingerprint: String,
    #[serde(default)]
    pub contexts: Vec<ContextVersion>,
    #[serde(default)]
    pub hooks: Vec<HookDescriptor>,
    #[serde(default)]
    pub cache: CacheLedger,
    /// 来源会话的状态层；迁移前可用于展示和校验。
    #[serde(default)]
    pub state: Option<crate::state_layer::StateLayer>,
    /// 来源会话的 append-only 投影；canonical 与 epoch 一并迁移。
    #[serde(default)]
    pub projection: Option<crate::context_projection::ContextProjection>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationTarget {
    pub provider: String,
    pub model: String,
    pub prefix_fingerprint: String,
    pub contexts: BTreeMap<String, ContextVersion>,
    /// hook id -> 目标端可接受的 contract hash。
    pub hook_contracts: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextConflictPolicy {
    /// 同版本不同内容时采用迁入版本，并保留旧摘要。
    PreferIncoming,
    /// 保留目标版本，迁入版本记录为冲突。
    PreferTarget,
    /// 冲突时拒绝该上下文，其他上下文继续迁移。
    Reject,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationPolicy {
    pub enabled: bool,
    pub migrate_cache: bool,
    pub migrate_hooks: bool,
    pub migrate_state: bool,
    pub migrate_projection: bool,
    pub conflict: ContextConflictPolicy,
    pub preserve_superseded: bool,
}

impl Default for MigrationPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            migrate_cache: true,
            migrate_hooks: true,
            migrate_state: true,
            migrate_projection: true,
            conflict: ContextConflictPolicy::PreferIncoming,
            preserve_superseded: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheDropReason {
    Disabled,
    ProviderMismatch,
    ModelMismatch,
    PrefixMismatch,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationReport {
    pub imported: Vec<String>,
    pub replaced: Vec<String>,
    pub kept_target: Vec<String>,
    pub rejected: Vec<String>,
    pub superseded: Vec<String>,
    pub migrated_hooks: Vec<String>,
    pub rejected_hooks: Vec<String>,
    pub cache_dropped: Option<CacheDropReason>,
    /// 来源状态层的校验结论；没有迁移状态时为 None。
    #[serde(default)]
    pub state_verdict: Option<trit_orch::Ternary>,
    /// 迁入投影的当前 epoch；未迁移时为 None。
    #[serde(default)]
    pub projection_epoch: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationPlan {
    pub contexts: BTreeMap<String, ContextVersion>,
    /// 被替换的旧版本；只保留原有 summary，不调用模型生成新摘要。
    pub superseded: Vec<ContextVersion>,
    pub hooks: Vec<HookDescriptor>,
    pub cache: Option<CacheLedger>,
    pub state: Option<crate::state_layer::StateLayer>,
    pub projection: Option<crate::context_projection::ContextProjection>,
    pub report: MigrationReport,
}

impl SessionMigrationBundle {
    /// 把 bundle 写成单文件 JSON；复制该文件即可跨设备迁移。
    pub fn save_to(&self, path: impl AsRef<Path>) -> Result<(), crate::AgentError> {
        write_json(path.as_ref(), self)
    }

    pub fn load_from(path: impl AsRef<Path>) -> Result<Self, crate::AgentError> {
        let bundle: Self = read_json(path.as_ref())?;
        if bundle.schema != SESSION_MIGRATION_SCHEMA {
            return Err(crate::AgentError::Tool(format!(
                "migration bundle schema {} is not {SESSION_MIGRATION_SCHEMA}",
                bundle.schema
            )));
        }
        Ok(bundle)
    }
}

impl MigrationTarget {
    pub fn save_to(&self, path: impl AsRef<Path>) -> Result<(), crate::AgentError> {
        write_json(path.as_ref(), self)
    }

    pub fn load_from(path: impl AsRef<Path>) -> Result<Self, crate::AgentError> {
        read_json(path.as_ref())
    }
}

impl MigrationPlan {
    pub fn save_to(&self, path: impl AsRef<Path>) -> Result<(), crate::AgentError> {
        write_json(path.as_ref(), self)
    }

    pub fn load_from(path: impl AsRef<Path>) -> Result<Self, crate::AgentError> {
        read_json(path.as_ref())
    }
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<(), crate::AgentError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|error| {
            crate::AgentError::Io(format!(
                "create migration dir {}: {error}",
                parent.display()
            ))
        })?;
    }
    let text = serde_json::to_string_pretty(value)
        .map_err(|error| crate::AgentError::Io(format!("serialize migration: {error}")))?;
    // 临时名必须唯一：`a.b` 与 `a.b.json` 走 with_extension 会撞到同一个临时文件，
    // 并发写互相截断后还会把混合内容 rename 成正式文件。
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let stem = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("migration");
    let temp = path.with_file_name(format!(".{stem}.{}.{unique}.tmp", std::process::id()));
    {
        let mut file = std::fs::File::create(&temp).map_err(|error| {
            crate::AgentError::Io(format!("写迁移文件 {}：{error}", temp.display()))
        })?;
        std::io::Write::write_all(&mut file, text.as_bytes()).map_err(|error| {
            crate::AgentError::Io(format!("写迁移文件 {}：{error}", temp.display()))
        })?;
        // rename 之前必须落盘：否则崩溃会留下零长/半截的正式文件。
        file.sync_all().map_err(|error| {
            crate::AgentError::Io(format!("写迁移文件 {}：{error}", temp.display()))
        })?;
    }
    std::fs::rename(&temp, path)
        .map_err(|error| crate::AgentError::Io(format!("替换迁移文件 {}：{error}", path.display())))
}

/// 迁移 bundle 读取上限；超过直接拒绝，避免巨型文件整份读进内存。
const MAX_MIGRATION_BYTES: u64 = 64 * 1024 * 1024;

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, crate::AgentError> {
    let metadata = std::fs::metadata(path)
        .map_err(|error| crate::AgentError::Io(format!("read {}: {error}", path.display())))?;
    if metadata.len() > MAX_MIGRATION_BYTES {
        return Err(crate::AgentError::Tool(format!(
            "migration {} 超过 {MAX_MIGRATION_BYTES} 字节上限",
            path.display()
        )));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|error| crate::AgentError::Io(format!("read {}: {error}", path.display())))?;
    serde_json::from_str(&text)
        .map_err(|error| crate::AgentError::Tool(format!("parse {}: {error}", path.display())))
}

/// 纯函数迁移计划；宿主负责把结果落到目标 session。
pub fn plan_migration(
    source: &SessionMigrationBundle,
    target: &MigrationTarget,
    policy: &MigrationPolicy,
) -> MigrationPlan {
    let mut report = MigrationReport::default();
    let mut contexts = target.contexts.clone();
    let mut superseded = Vec::new();
    if !policy.enabled {
        return MigrationPlan {
            contexts,
            superseded,
            hooks: Vec::new(),
            cache: None,
            state: None,
            projection: None,
            report,
        };
    }

    for incoming in &source.contexts {
        match contexts.get(&incoming.id) {
            None => {
                report.imported.push(incoming.id.clone());
                contexts.insert(incoming.id.clone(), incoming.clone());
            }
            Some(existing) if existing.version < incoming.version => {
                report.replaced.push(incoming.id.clone());
                if policy.preserve_superseded && existing.summary.is_some() {
                    superseded.push(existing.clone());
                    report.superseded.push(incoming.id.clone());
                }
                contexts.insert(incoming.id.clone(), incoming.clone());
            }
            Some(existing) if existing.version > incoming.version => {
                report.kept_target.push(incoming.id.clone());
            }
            Some(existing)
                if existing.content_hash.is_some()
                    && existing.content_hash == incoming.content_hash =>
            {
                report.kept_target.push(incoming.id.clone());
            }
            Some(existing) => match policy.conflict {
                ContextConflictPolicy::PreferIncoming => {
                    report.replaced.push(incoming.id.clone());
                    if policy.preserve_superseded && existing.summary.is_some() {
                        superseded.push(existing.clone());
                        report.superseded.push(incoming.id.clone());
                    }
                    contexts.insert(incoming.id.clone(), incoming.clone());
                }
                ContextConflictPolicy::PreferTarget => {
                    report.kept_target.push(incoming.id.clone());
                    report.rejected.push(incoming.id.clone());
                }
                ContextConflictPolicy::Reject => {
                    report.rejected.push(incoming.id.clone());
                }
            },
        }
    }

    let mut hooks = Vec::new();
    if policy.migrate_hooks {
        for hook in &source.hooks {
            if !hook.enabled {
                continue;
            }
            match target.hook_contracts.get(&hook.id) {
                Some(contract) if *contract == hook.contract_hash => {
                    hooks.push(hook.clone());
                    report.migrated_hooks.push(hook.id.clone());
                }
                _ => report.rejected_hooks.push(hook.id.clone()),
            }
        }
    }

    let cache = if !policy.migrate_cache {
        report.cache_dropped = Some(CacheDropReason::Disabled);
        None
    } else if source.provider != target.provider {
        report.cache_dropped = Some(CacheDropReason::ProviderMismatch);
        None
    } else if source.model != target.model {
        report.cache_dropped = Some(CacheDropReason::ModelMismatch);
        None
    } else if source.prefix_fingerprint != target.prefix_fingerprint {
        report.cache_dropped = Some(CacheDropReason::PrefixMismatch);
        None
    } else {
        Some(source.cache.clone())
    };

    let state = if policy.migrate_state {
        source.state.clone()
    } else {
        None
    };
    if let Some(state) = &state {
        report.state_verdict = Some(state.validation.verdict);
    }

    let projection = if policy.migrate_projection {
        source.projection.clone().map(|mut projection| {
            if source.prefix_fingerprint != target.prefix_fingerprint {
                projection.mark_freshness(trit_orch::Ternary::Unknown);
            }
            projection
        })
    } else {
        None
    };
    if let Some(projection) = &projection {
        report.projection_epoch = Some(projection.epoch());
    }

    MigrationPlan {
        contexts,
        superseded,
        hooks,
        cache,
        state,
        projection,
        report,
    }
}

/// 多个会话共用同一目标端时的迁移图；每项独立计划，便于按任务回滚。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskGraphMigration {
    pub schema: u32,
    pub target: MigrationTarget,
    pub tasks: Vec<TaskGraphMigrationItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskGraphMigrationItem {
    pub session_id: String,
    pub plan: MigrationPlan,
}

pub const TASK_GRAPH_MIGRATION_SCHEMA: u32 = 1;

impl TaskGraphMigration {
    pub fn save_to(&self, path: impl AsRef<Path>) -> Result<(), crate::AgentError> {
        write_json(path.as_ref(), self)
    }

    pub fn load_from(path: impl AsRef<Path>) -> Result<Self, crate::AgentError> {
        let graph: Self = read_json(path.as_ref())?;
        if graph.schema != TASK_GRAPH_MIGRATION_SCHEMA {
            return Err(crate::AgentError::Tool(format!(
                "task graph schema {} is not {TASK_GRAPH_MIGRATION_SCHEMA}",
                graph.schema
            )));
        }
        Ok(graph)
    }
}

/// 多任务图迁移：同一目标端上分别规划每个 bundle，输出可逐项审阅/回滚的图。
pub fn plan_task_graph(
    bundles: &[SessionMigrationBundle],
    target: &MigrationTarget,
    policy: &MigrationPolicy,
) -> TaskGraphMigration {
    TaskGraphMigration {
        schema: TASK_GRAPH_MIGRATION_SCHEMA,
        target: target.clone(),
        tasks: bundles
            .iter()
            .map(|bundle| TaskGraphMigrationItem {
                session_id: bundle.session_id.clone(),
                plan: plan_migration(bundle, target, policy),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context_layers::CacheObservation;

    fn context(id: &str, version: u64, hash: &str, summary: &str) -> ContextVersion {
        ContextVersion {
            id: id.into(),
            version,
            content_hash: Some(hash.into()),
            label: id.into(),
            summary: Some(summary.into()),
        }
    }

    fn bundle() -> SessionMigrationBundle {
        SessionMigrationBundle {
            schema: SESSION_MIGRATION_SCHEMA,
            session_id: "s1".into(),
            role: SessionRole::Primary,
            project: "p1".into(),
            provider: "provider".into(),
            model: "model".into(),
            prefix_fingerprint: "fnv1a64:abc".into(),
            contexts: vec![context("doc", 2, "new", "new summary")],
            hooks: vec![HookDescriptor {
                id: "pre-tool".into(),
                event: "pre_tool".into(),
                contract_hash: "h1".into(),
                enabled: true,
            }],
            cache: CacheLedger::default(),
            state: None,
            projection: None,
        }
    }

    fn target() -> MigrationTarget {
        MigrationTarget {
            provider: "provider".into(),
            model: "model".into(),
            prefix_fingerprint: "fnv1a64:abc".into(),
            contexts: BTreeMap::from([("doc".into(), context("doc", 1, "old", "old summary"))]),
            hook_contracts: BTreeMap::from([("pre-tool".into(), "h1".into())]),
        }
    }

    #[test]
    fn newer_context_replaces_old_and_keeps_compressed_old() {
        let plan = plan_migration(&bundle(), &target(), &MigrationPolicy::default());
        assert_eq!(plan.contexts["doc"].version, 2);
        assert_eq!(plan.superseded.len(), 1);
        assert_eq!(plan.superseded[0].summary.as_deref(), Some("old summary"));
        assert_eq!(plan.report.replaced, ["doc"]);
        assert_eq!(plan.report.migrated_hooks, ["pre-tool"]);
    }

    #[test]
    fn conflict_policy_can_keep_target_or_reject() {
        let mut source = bundle();
        source.contexts = vec![context("doc", 1, "different", "other")];
        let mut policy = MigrationPolicy {
            conflict: ContextConflictPolicy::PreferTarget,
            ..MigrationPolicy::default()
        };
        let plan = plan_migration(&source, &target(), &policy);
        assert_eq!(plan.contexts["doc"].content_hash.as_deref(), Some("old"));
        assert_eq!(plan.report.rejected, ["doc"]);
        policy.conflict = ContextConflictPolicy::Reject;
        let plan = plan_migration(&source, &target(), &policy);
        assert_eq!(plan.contexts["doc"].content_hash.as_deref(), Some("old"));
        assert_eq!(plan.report.rejected, ["doc"]);
    }

    #[test]
    fn cache_requires_provider_model_and_prefix_match() {
        let mut source = bundle();
        source.cache.observe(&CacheObservation {
            provider: "provider".into(),
            model: "model".into(),
            prefix_fingerprint: "fnv1a64:abc".into(),
            prompt_tokens: 10,
            cache_hit_tokens: 8,
            cache_miss_tokens: 2,
            estimated: false,
            observed_at_ms: None,
        });
        let plan = plan_migration(&source, &target(), &MigrationPolicy::default());
        assert!(plan.cache.is_some());
        assert!(plan.report.cache_dropped.is_none());

        let mut other = target();
        other.provider = "other".into();
        let plan = plan_migration(&source, &other, &MigrationPolicy::default());
        assert!(plan.cache.is_none());
        assert_eq!(
            plan.report.cache_dropped,
            Some(CacheDropReason::ProviderMismatch)
        );
    }

    #[test]
    fn policy_switch_disables_migration() {
        let plan = plan_migration(
            &bundle(),
            &target(),
            &MigrationPolicy {
                enabled: false,
                ..MigrationPolicy::default()
            },
        );
        assert_eq!(plan.contexts["doc"].version, 1);
        assert!(plan.hooks.is_empty());
        assert!(plan.cache.is_none());
    }

    #[test]
    fn state_layer_moves_with_bundle_and_can_be_disabled() {
        let mut source = bundle();
        source.state = Some(crate::state_layer::StateLayer::default());
        let plan = plan_migration(&source, &target(), &MigrationPolicy::default());
        assert!(plan.state.is_some());
        assert_eq!(plan.report.state_verdict, Some(trit_orch::Ternary::True));

        let plan = plan_migration(
            &source,
            &target(),
            &MigrationPolicy {
                migrate_state: false,
                ..MigrationPolicy::default()
            },
        );
        assert!(plan.state.is_none());
        assert!(plan.report.state_verdict.is_none());
    }

    #[test]
    fn projection_moves_with_bundle_and_invalidates_on_prefix_change() {
        let mut source = bundle();
        let mut projection = crate::context_projection::ContextProjection::new();
        for call_id in ["call-1", "call-2"] {
            projection.append(
                0,
                &crate::ToolOutcome {
                    call_id: call_id.into(),
                    tool: "bash".into(),
                    command: Some("cargo test".into()),
                    passed: true,
                    exit_code: None,
                    assertions: 1,
                    written_paths: Vec::new(),
                    in_doubt: false,
                    output: "ok".into(),
                },
            );
        }
        projection
            .compact(crate::context_projection::CompactionInput {
                step: 0,
                retained: 1,
                dropped: 1,
                truncated: 0,
                dropped_chars: 2,
                truncated_chars: 0,
                digest: Some("digest".into()),
            })
            .unwrap();
        projection.mark_freshness(trit_orch::Ternary::True);
        source.projection = Some(projection);

        let plan = plan_migration(&source, &target(), &MigrationPolicy::default());
        let migrated = plan.projection.unwrap();
        assert_eq!(migrated.epoch(), 1);
        assert_eq!(migrated.freshness(), trit_orch::Ternary::True);
        assert_eq!(migrated.canonical().len(), 2);
        assert_eq!(migrated.boundaries().len(), 1);
        assert_eq!(plan.report.projection_epoch, Some(1));

        let mut other = target();
        other.prefix_fingerprint = "fnv1a64:other".into();
        let plan = plan_migration(&source, &other, &MigrationPolicy::default());
        assert_eq!(
            plan.projection.unwrap().freshness(),
            trit_orch::Ternary::Unknown
        );

        let plan = plan_migration(
            &source,
            &target(),
            &MigrationPolicy {
                migrate_projection: false,
                ..MigrationPolicy::default()
            },
        );
        assert!(plan.projection.is_none());
        assert!(plan.report.projection_epoch.is_none());
    }

    #[test]
    fn hook_contract_mismatch_is_rejected() {
        let mut target = target();
        target
            .hook_contracts
            .insert("pre-tool".into(), "different".into());
        let plan = plan_migration(&bundle(), &target, &MigrationPolicy::default());
        assert!(plan.hooks.is_empty());
        assert_eq!(plan.report.rejected_hooks, ["pre-tool"]);
    }
}
