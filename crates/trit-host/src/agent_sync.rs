//! 主计算机侧的跨机 Agent 聚合视图。
//!
//! 子计算机仍然只暴露 `/agents/page` 与 `/agents/quota`；主计算机按机器逐页拉取，
//! 合并成一张全局表。`agent_id` 的高 16 位就是 `machine_id`，所以合并时不需要
//! 别名或重编号，只要校验记录确实来自它声明的机器。
//!
//! 这里只做只读同步，不派发任务、不改远端状态。任务结果和工作区文件是下一步
//! 的独立通道，不塞进身份记录，避免把大块内容写进每次生命周期日志。

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use trit_orch::RemoteEndpoint;

use crate::path_safety::safe_relative_path as safe_artifact_relative_path;
use crate::{
    AgentError, AgentId, RemoteAgentQuota, RemoteAgentRecord, RemoteAgentState, RemoteMachine,
    fetch_remote_agent_page, fetch_remote_agent_page_after, fetch_remote_agent_quota,
};

/// 主计算机拉取子机快照时使用的页大小；与服务端上限一致。
pub const AGENT_SYNC_PAGE_LIMIT: usize = 1000;

/// 聚合快照的 schema，便于主计算机上的消费者判断版本。
pub const AGENT_SYNC_SCHEMA: &str = "trit.agent-sync.v1";

/// 主计算机单次下载工作区产物的默认总字节上限。
pub const DEFAULT_ARTIFACT_DOWNLOAD_BYTES: u64 = 64 * 1024 * 1024;
/// 单文件读取上限，与服务端端点一致。
pub const MAX_REMOTE_ARTIFACT_BYTES: u64 = 16 * 1024 * 1024;
/// 单个工作区同时下载文件数的上限；避免 `agent-run` 高并发时线程数相乘失控。
pub const MAX_ARTIFACT_DOWNLOAD_WORKERS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteArtifactFile {
    pub path: String,
    pub size: u64,
    pub modified_unix_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteArtifactManifest {
    pub agent_id: String,
    pub files: Vec<RemoteArtifactFile>,
    pub total_bytes: u64,
    pub truncated: bool,
    /// 单工作区模式为 true：manifest 是整个 workspace，不是 agent 私有目录。
    #[serde(default)]
    pub shared: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GlobalAgentRecord {
    pub machine_id: u16,
    pub kernel_epoch: u16,
    pub record: RemoteAgentRecord,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MachineAgentSync {
    pub machine_id: u16,
    pub kernel_epoch: u16,
    pub endpoint: String,
    pub ok: bool,
    pub error: Option<String>,
    pub record_count: usize,
    pub active: usize,
    pub quota: Option<RemoteAgentQuota>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GlobalAgentSnapshot {
    pub schema: &'static str,
    pub total: usize,
    pub active: usize,
    pub records: Vec<GlobalAgentRecord>,
    pub machines: Vec<MachineAgentSync>,
}

impl GlobalAgentSnapshot {
    /// 是否有机器拉取失败；部分失败仍然返回已拉到的记录。
    pub fn partial(&self) -> bool {
        self.machines.iter().any(|machine| !machine.ok)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AgentSyncError {
    #[error("机器列表为空")]
    EmptyMachines,
}

/// 逐页读取 `/agents/page`，拼出完整身份快照。
pub fn fetch_all_agent_records(
    endpoint: &RemoteEndpoint,
) -> Result<Vec<RemoteAgentRecord>, AgentError> {
    fetch_all_agent_records_with_limit(endpoint, AGENT_SYNC_PAGE_LIMIT)
}

/// 同 [`fetch_all_agent_records`]，但显式指定页大小；用于测试和小页探测。
pub fn fetch_all_agent_records_with_limit(
    endpoint: &RemoteEndpoint,
    page_limit: usize,
) -> Result<Vec<RemoteAgentRecord>, AgentError> {
    if page_limit == 0 {
        return Err(AgentError::Provider("agent 分页上限必须为正数".into()));
    }
    let mut offset = 0usize;
    let mut after: Option<String> = None;
    let mut records = Vec::new();
    loop {
        let page = match after.as_deref() {
            Some(cursor) => {
                fetch_remote_agent_page_after(endpoint, Some(cursor), page_limit, None)?
            }
            None if offset == 0 => fetch_remote_agent_page_after(endpoint, None, page_limit, None)?,
            None => fetch_remote_agent_page(endpoint, offset, page_limit, None)?,
        };
        let total = page.total;
        if page.records.is_empty() {
            break;
        }
        offset += page.records.len();
        records.extend(page.records);
        if page.has_more {
            match page.next_after {
                Some(next) => after = Some(next),
                None => break,
            }
            continue;
        }
        // 兼容旧版远端：没有游标字段、has_more 恒为 false 时退回 offset 翻页。
        if records.len() < total {
            after = None;
            continue;
        }
        break;
    }
    Ok(records)
}

/// 读取某个 agent 的工作区 manifest；远端未配置 workspace 根时返回协议错误。
pub fn fetch_remote_agent_workspace(
    endpoint: &RemoteEndpoint,
    agent_id: &str,
) -> Result<RemoteArtifactManifest, AgentError> {
    fetch_remote_agent_workspace_optional(endpoint, agent_id)?
        .ok_or_else(|| AgentError::Provider("远端未配置工作区".into()))
}

/// 同 [`fetch_remote_agent_workspace`]，但把 HTTP 404（未配置 workspace 或
/// 该 agent 没有工作区）映射为 `Ok(None)`，便于结果落盘做 best-effort。
pub fn fetch_remote_agent_workspace_optional(
    endpoint: &RemoteEndpoint,
    agent_id: &str,
) -> Result<Option<RemoteArtifactManifest>, AgentError> {
    validate_artifact_agent_id(agent_id)?;
    let path = format!("/agents/{agent_id}/workspace");
    fetch_remote_artifact_json_optional(endpoint, &path)
}

/// 读取工作区里的单个文件；`path` 是 manifest 中的相对路径。
pub fn fetch_remote_agent_artifact(
    endpoint: &RemoteEndpoint,
    agent_id: &str,
    path: &str,
) -> Result<Vec<u8>, AgentError> {
    let chunk = fetch_remote_agent_artifact_from(endpoint, agent_id, path, 0, None)?;
    if chunk.unsatisfiable {
        return Err(AgentError::Provider("远端产物端点拒绝了空区间".into()));
    }
    Ok(chunk.bytes)
}

/// 拉取某个 agent 的 stderr sidecar；服务端未配置工作区或该 agent 没产生日志时
/// 返回 `Ok(None)`。per-agent 与单 `--workspace` 模式的路径差异由服务端处理。
pub fn fetch_remote_agent_stderr(
    endpoint: &RemoteEndpoint,
    agent_id: &str,
) -> Result<Option<Vec<u8>>, AgentError> {
    validate_artifact_agent_id(agent_id)?;
    let path = format!("/agents/{agent_id}/stderr");
    endpoint.validate()?;
    let url = agent_base_url(&endpoint.url, &path);
    let agent = crate::remote_subagent::agent_for(endpoint.timeout_secs);
    let mut call = agent.get(&url).set("Accept", "text/plain");
    if let Some(token) = endpoint.auth_token.as_deref() {
        call = call.set("Authorization", &format!("Bearer {token}"));
    }
    let response = match call.call() {
        Ok(response) => response,
        Err(ureq::Error::Status(404, _)) => return Ok(None),
        Err(ureq::Error::Status(code, _)) => {
            return Err(AgentError::Provider(format!(
                "远端 stderr 端点拒绝请求，HTTP {code}"
            )));
        }
        Err(ureq::Error::Transport(error)) => {
            return Err(AgentError::Provider(format!(
                "远端 stderr 端点不可达：{error}"
            )));
        }
    };
    if response.status() == 404 {
        return Ok(None);
    }
    if !(200..300).contains(&response.status()) {
        return Err(AgentError::Provider(format!(
            "远端 stderr 端点返回 HTTP {}",
            response.status()
        )));
    }
    let reader = response.into_reader();
    let mut bytes = Vec::new();
    reader
        .take(MAX_REMOTE_ARTIFACT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| AgentError::Provider(format!("读取远端 stderr：{error}")))?;
    if bytes.len() as u64 > MAX_REMOTE_ARTIFACT_BYTES {
        return Err(AgentError::Provider(format!(
            "远端 stderr 超过 {MAX_REMOTE_ARTIFACT_BYTES} 字节"
        )));
    }
    Ok(Some(bytes))
}

/// 一个已下载的工作区文件；`path` 是 manifest 里的相对路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteArtifactDownloadFile {
    pub path: String,
    pub bytes: u64,
}

/// 把某个 agent 的工作区拉回本地后的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteArtifactDownload {
    pub directory: PathBuf,
    pub files: Vec<RemoteArtifactDownloadFile>,
    pub total_bytes: u64,
    pub truncated: bool,
    /// 单工作区模式为 true：整个 workspace 被下载，不是 agent 私有目录。
    pub shared: bool,
    /// 本次实际从网络拉取的字节数；目标已完整时为 0。
    pub downloaded_bytes: u64,
    /// 是否完全命中本地缓存/已有文件，没有发起文件下载。
    pub reused: bool,
    /// 本次严格镜像删除的旧文件数；部分同步或截断清单为 0。
    pub removed: usize,
}

/// 本地工作区缓存标记：记录上次同步时的 manifest 文件指纹。
///
/// 标记放在 workspace 目录之外，避免它被下一次 manifest 当成产物。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ArtifactCache {
    schema: String,
    files: Vec<RemoteArtifactFile>,
}

const ARTIFACT_CACHE_SCHEMA: &str = "trit.artifact-cache.v1";

/// 已经拿到的 manifest 子集；用于 `agent-artifacts --path` 和自定义筛选。
#[derive(Debug, Clone, Copy)]
pub struct RemoteArtifactBatch<'a> {
    /// 本次要同步的文件（可以是完整 manifest 或筛选后的子集）。
    pub files: &'a [RemoteArtifactFile],
    /// 远端 manifest 是否来自单 workspace（共享）模式。
    pub shared: bool,
    /// 远端 manifest 是否因为文件数上限被截断。
    pub truncated: bool,
    /// 是否按完整清单做严格镜像：删除上次缓存中已不在本次清单里的文件。
    /// `--path` 部分同步和截断清单必须为 false。
    pub mirror: bool,
}

/// 读取远端 manifest 并把文件写到 `target`。远端没有工作区（404）时返回
/// `Ok(None)`；预算不足或任一文件失败时返回错误，调用方可以把它当作
/// best-effort 失败，不推翻已经成功的任务结果。
///
/// 这是兼容入口：单文件串行、不启用共享目录。需要断点续传/并行/共享去重时用
/// [`download_remote_agent_workspace_with_options`]。
pub fn download_remote_agent_workspace(
    endpoint: &RemoteEndpoint,
    agent_id: &str,
    target: &Path,
    max_bytes: u64,
) -> Result<Option<RemoteArtifactDownload>, AgentError> {
    download_remote_agent_workspace_with_options(endpoint, agent_id, target, None, max_bytes, 1)
}

/// 工作区同步的高级入口。
///
/// - `shared_target`：manifest 为 `shared: true` 时改写到这个共享目录，避免每个
///   agent 都复制一份单 `--workspace` 的内容；`None` 表示仍写到 `target`。
/// - `workers`：同一工作区内并行下载文件数，1 为串行；上限
///   [`MAX_ARTIFACT_DOWNLOAD_WORKERS`]。
///
/// 下载前对目标目录取跨进程独占锁，随后读取目标专属的缓存标记：
/// manifest 中未变化且本地文件完整的条目直接跳过，只拉新增/变更文件。未完成的
/// 文件写在 workspace 外的 parts 目录，下次从已有长度继续请求
/// `Range: bytes=<offset>-`，服务端不支持 Range 时自动退回全量重下。
pub fn download_remote_agent_workspace_with_options(
    endpoint: &RemoteEndpoint,
    agent_id: &str,
    target: &Path,
    shared_target: Option<&Path>,
    max_bytes: u64,
    workers: usize,
) -> Result<Option<RemoteArtifactDownload>, AgentError> {
    if max_bytes == 0 {
        return Err(AgentError::Provider("产物下载预算必须为正数".into()));
    }
    let Some(manifest) = fetch_remote_agent_workspace_optional(endpoint, agent_id)? else {
        return Ok(None);
    };
    let target = if manifest.shared {
        shared_target.unwrap_or(target)
    } else {
        target
    };
    let batch = RemoteArtifactBatch {
        files: &manifest.files,
        shared: manifest.shared,
        truncated: manifest.truncated,
        mirror: !manifest.truncated,
    };
    download_remote_artifact_batch_with_options(
        endpoint, agent_id, target, batch, max_bytes, workers, true,
    )
    .map(Some)
}

/// 下载已经由调用方筛选好的 manifest 子集。
///
/// 该入口不重新请求 manifest，适合 `agent-artifacts --path` 等只拉部分文件的场景；
/// 仍然使用相同的跨进程锁、缓存标记、parts 续传和并行下载。`reuse_cache` 为 false
/// 时忽略缓存标记（`agent-artifacts --force`），但已有完整 part 仍会被直接提交。
pub fn download_remote_artifact_batch_with_options(
    endpoint: &RemoteEndpoint,
    agent_id: &str,
    target: &Path,
    batch: RemoteArtifactBatch<'_>,
    max_bytes: u64,
    workers: usize,
    reuse_cache: bool,
) -> Result<RemoteArtifactDownload, AgentError> {
    if max_bytes == 0 {
        return Err(AgentError::Provider("产物下载预算必须为正数".into()));
    }
    if let Ok(metadata) = std::fs::symlink_metadata(target)
        && crate::tools::is_reparse_point(&metadata)
    {
        return Err(AgentError::Provider(format!(
            "产物目标是符号链接：{}",
            target.display()
        )));
    }
    std::fs::create_dir_all(target).map_err(|error| {
        AgentError::Provider(format!("创建产物目录 {}：{error}", target.display()))
    })?;
    let target_root = target.canonicalize().map_err(|error| {
        AgentError::Provider(format!("规范化产物目录 {}：{error}", target.display()))
    })?;
    let target_parent = target_root.parent().ok_or_else(|| {
        AgentError::Provider(format!(
            "产物目标没有规范化的父目录：{}",
            target_root.display()
        ))
    })?;
    let target_key = artifact_target_key(&target_root);
    let _lock = lock_artifact_target(target_parent, &target_key)?;
    let cache_path = artifact_cache_path(target_parent, &target_key);
    let previous_cache = load_artifact_cache(&cache_path);
    let cache = if reuse_cache {
        previous_cache.as_ref()
    } else {
        None
    };
    let parts = artifact_parts_dir(target_parent, &target_key);

    let mut work = Vec::new();
    let mut files = Vec::with_capacity(batch.files.len());
    let mut needed = 0u64;
    for file in batch.files {
        let relative = safe_artifact_relative_path(&file.path).ok_or_else(|| {
            AgentError::Provider(format!("manifest 含有不安全路径 {:?}", file.path))
        })?;
        let destination = target_root.join(&relative);
        let file_parent = destination
            .parent()
            .ok_or_else(|| AgentError::Provider(format!("产物路径没有父目录：{:?}", file.path)))?;
        std::fs::create_dir_all(file_parent).map_err(|error| {
            AgentError::Provider(format!("创建产物父目录 {}：{error}", file_parent.display()))
        })?;
        let canonical_parent = file_parent.canonicalize().map_err(|error| {
            AgentError::Provider(format!(
                "规范化产物父目录 {}：{error}",
                file_parent.display()
            ))
        })?;
        if !canonical_parent.starts_with(&target_root) {
            return Err(AgentError::Provider(format!(
                "产物路径逃出了输出目录：{:?}",
                file.path
            )));
        }
        let cached =
            cache.and_then(|cache| cache.files.iter().find(|entry| entry.path == file.path));
        let fresh = cached.is_some_and(|entry| {
            entry.size == file.size
                && entry.modified_unix_ms == file.modified_unix_ms
                && artifact_file_is_complete(&destination, file.size)
        });
        files.push(RemoteArtifactDownloadFile {
            path: file.path.clone(),
            bytes: file.size,
        });
        if fresh {
            continue;
        }
        let part = artifact_part_path(
            target_parent,
            &target_key,
            &relative,
            file.size,
            file.modified_unix_ms,
        );
        if let Ok(metadata) = std::fs::symlink_metadata(&part)
            && crate::tools::is_reparse_point(&metadata)
        {
            return Err(AgentError::Provider(format!(
                "产物分片是符号链接：{}",
                part.display()
            )));
        }
        if let Ok(metadata) = std::fs::symlink_metadata(&part)
            && !metadata.is_file()
        {
            return Err(AgentError::Provider(format!(
                "产物分片不是普通文件：{}",
                part.display()
            )));
        }
        if let Ok(metadata) = std::fs::symlink_metadata(&part)
            && metadata.len() > file.size
        {
            std::fs::remove_file(&part).map_err(|error| {
                AgentError::Provider(format!("重置超长产物分片 {}：{error}", part.display()))
            })?;
        }
        let already = std::fs::symlink_metadata(&part)
            .ok()
            .map(|metadata| metadata.len())
            .unwrap_or(0)
            .min(file.size);
        needed = needed.saturating_add(file.size.saturating_sub(already));
        work.push(ArtifactWork {
            file: file.clone(),
            destination,
            part,
        });
    }
    if needed > max_bytes {
        return Err(AgentError::Provider(format!(
            "工作区产物需要下载 {needed} 字节，预算只有 {max_bytes}"
        )));
    }
    let mirror = batch.mirror && !batch.truncated;

    let downloaded = if work.is_empty() {
        prune_artifact_parts(&parts, &work);
        0
    } else {
        download_artifact_work(endpoint, agent_id, &target_root, &parts, &work, workers)?
    };
    for file in &files {
        let destination = target_root.join(
            safe_artifact_relative_path(&file.path)
                .ok_or_else(|| AgentError::Provider("不安全的产物路径".into()))?,
        );
        let size = std::fs::symlink_metadata(&destination)
            .map_err(|error| {
                AgentError::Provider(format!("产物 {:?} 在同步后缺失：{error}", file.path))
            })?
            .len();
        if size != file.bytes {
            return Err(AgentError::Provider(format!(
                "产物 {:?} 有 {size} 字节，manifest 声明为 {}",
                file.path, file.bytes
            )));
        }
    }
    let removed = if mirror {
        remove_stale_artifacts(&target_root, previous_cache.as_ref(), batch.files)?
    } else {
        0
    };
    let next_cache = if mirror {
        batch.files.to_vec()
    } else {
        merge_artifact_cache(previous_cache.as_ref(), batch.files)
    };
    write_artifact_cache(&cache_path, &next_cache);
    let total_bytes = files.iter().map(|file| file.bytes).sum();
    Ok(RemoteArtifactDownload {
        directory: target_root,
        files,
        total_bytes,
        truncated: batch.truncated,
        shared: batch.shared,
        downloaded_bytes: downloaded,
        reused: work.is_empty(),
        removed,
    })
}

#[derive(Debug, Clone)]
struct ArtifactWork {
    file: RemoteArtifactFile,
    destination: PathBuf,
    part: PathBuf,
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// 目标目录在父目录内的稳定短标识。缓存、锁、parts 都以它为后缀，避免同一父目录
/// 下多个目标互相覆盖缓存（`agent-artifacts` 的 `<out>/<agent_id>` 就是这种情况）。
fn artifact_target_key(target: &Path) -> String {
    let name = target
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| "target".into());
    format!("{:016x}", hash_bytes(name.as_bytes()))
}

fn artifact_cache_path(parent: &Path, key: &str) -> PathBuf {
    parent.join(format!(".trit-artifact-cache-{key}.json"))
}

fn artifact_parts_dir(parent: &Path, key: &str) -> PathBuf {
    parent.join(format!(".trit-artifact-parts-{key}"))
}

fn lock_artifact_target(parent: &Path, key: &str) -> Result<std::fs::File, AgentError> {
    let path = parent.join(format!(".trit-artifact-download-{key}.lock"));
    if let Ok(metadata) = std::fs::symlink_metadata(&path)
        && crate::tools::is_reparse_point(&metadata)
    {
        return Err(AgentError::Provider(format!(
            "产物锁是符号链接：{}",
            path.display()
        )));
    }
    crate::file_lock::lock_exclusive(&path).map_err(|error| {
        AgentError::Provider(format!("锁定产物目录 {}：{error}", parent.display()))
    })
}

fn load_artifact_cache(path: &Path) -> Option<ArtifactCache> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if crate::tools::is_reparse_point(&metadata) || !metadata.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    let cache: ArtifactCache = serde_json::from_str(&text).ok()?;
    (cache.schema == ARTIFACT_CACHE_SCHEMA).then_some(cache)
}

fn artifact_file_is_complete(path: &Path, expected: u64) -> bool {
    std::fs::symlink_metadata(path)
        .ok()
        .filter(|metadata| metadata.is_file() && !crate::tools::is_reparse_point(&metadata))
        .map(|metadata| metadata.len() == expected)
        .unwrap_or(false)
}

fn artifact_part_path(
    target_parent: &Path,
    target_key: &str,
    relative: &Path,
    size: u64,
    modified_unix_ms: u64,
) -> PathBuf {
    let hash = hash_bytes(relative.to_string_lossy().as_bytes());
    let identity = format!("{hash:016x}-{size}-{modified_unix_ms}.part");
    artifact_parts_dir(target_parent, target_key).join(identity)
}

fn artifact_part_etag_path(part: &Path) -> PathBuf {
    part.with_extension("etag")
}

fn read_artifact_part_etag(part: &Path) -> Option<String> {
    let path = artifact_part_etag_path(part);
    let metadata = std::fs::symlink_metadata(&path).ok()?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return None;
    }
    let value = std::fs::read_to_string(path).ok()?;
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn write_artifact_part_etag(part: &Path, etag: Option<&str>) -> Result<(), AgentError> {
    let path = artifact_part_etag_path(part);
    match etag {
        Some(value) => std::fs::write(&path, value).map_err(|error| {
            AgentError::Provider(format!("write artifact etag {}: {error}", path.display()))
        }),
        None => match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(AgentError::Provider(format!(
                "remove artifact etag {}: {error}",
                path.display()
            ))),
        },
    }
}

fn merge_artifact_cache(
    previous: Option<&ArtifactCache>,
    files: &[RemoteArtifactFile],
) -> Vec<RemoteArtifactFile> {
    let mut merged = previous
        .map(|cache| cache.files.clone())
        .unwrap_or_default();
    for file in files {
        if let Some(existing) = merged.iter_mut().find(|entry| entry.path == file.path) {
            *existing = file.clone();
        } else {
            merged.push(file.clone());
        }
    }
    merged
}

/// 删除上一次完整同步记录过、但本次 manifest 已不存在的普通文件。
///
/// 只动缓存里记录过的路径，不删除用户在目标目录里自己放的文件；符号链接、
/// 目录和其他特殊文件一律跳过。删除后把变空的父目录收掉，但不越过目标根。
fn remove_stale_artifacts(
    target_root: &Path,
    previous: Option<&ArtifactCache>,
    current: &[RemoteArtifactFile],
) -> Result<usize, AgentError> {
    let Some(previous) = previous else {
        return Ok(0);
    };
    let current: BTreeSet<&str> = current.iter().map(|file| file.path.as_str()).collect();
    let mut parents = BTreeSet::new();
    let mut removed = 0usize;
    for file in &previous.files {
        if current.contains(file.path.as_str()) {
            continue;
        }
        let Some(relative) = safe_artifact_relative_path(&file.path) else {
            continue;
        };
        let destination = target_root.join(relative);
        // 缓存里的相对路径也可能是历史数据；删除前重新确认父目录仍在目标根内，
        // 避免中间目录后来被换成指向外部的符号链接时误删外部文件。
        let parent = match destination.parent().map(Path::canonicalize) {
            Some(Ok(parent)) if parent.starts_with(target_root) => parent,
            Some(Ok(_)) => continue,
            Some(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Some(Err(error)) => {
                return Err(AgentError::Provider(format!(
                    "inspect stale artifact parent {:?}: {error}",
                    file.path
                )));
            }
            None => continue,
        };
        let metadata = match std::fs::symlink_metadata(&destination) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(AgentError::Provider(format!(
                    "inspect stale artifact {:?}: {error}",
                    file.path
                )));
            }
        };
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            continue;
        }
        match std::fs::remove_file(&destination) {
            Ok(()) => {
                removed += 1;
                parents.insert(parent);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(AgentError::Provider(format!(
                    "remove stale artifact {:?}: {error}",
                    file.path
                )));
            }
        }
    }
    for parent in parents.into_iter().rev() {
        prune_empty_artifact_dirs(target_root, &parent);
    }
    Ok(removed)
}

fn prune_empty_artifact_dirs(target_root: &Path, start: &Path) {
    let mut directory = start.to_path_buf();
    while directory != target_root && directory.starts_with(target_root) {
        let metadata = match std::fs::symlink_metadata(&directory) {
            Ok(metadata) => metadata,
            Err(_) => break,
        };
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            break;
        }
        let empty = std::fs::read_dir(&directory)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(false);
        if !empty || std::fs::remove_dir(&directory).is_err() {
            break;
        }
        let Some(parent) = directory.parent() else {
            break;
        };
        directory = parent.to_path_buf();
    }
}

fn write_artifact_cache(path: &Path, files: &[RemoteArtifactFile]) {
    if let Ok(metadata) = std::fs::symlink_metadata(path)
        && crate::tools::is_reparse_point(&metadata)
    {
        return;
    }
    let cache = ArtifactCache {
        schema: ARTIFACT_CACHE_SCHEMA.to_string(),
        files: files.to_vec(),
    };
    if let Ok(body) = serde_json::to_vec(&cache) {
        // 标记只是下一次同步的加速器；写失败不影响本次已落盘的文件。
        let _ = std::fs::write(path, body);
    }
}

fn prune_artifact_parts(parts: &Path, work: &[ArtifactWork]) {
    if std::fs::symlink_metadata(parts)
        .ok()
        .is_some_and(|metadata| crate::tools::is_reparse_point(&metadata))
    {
        return;
    }
    let Ok(entries) = std::fs::read_dir(parts) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        match path.extension().and_then(|value| value.to_str()) {
            Some("part") => {
                if !work.iter().any(|item| item.part == path) {
                    let _ = std::fs::remove_file(path);
                }
            }
            Some("etag") => {
                let part = path.with_extension("part");
                if !work.iter().any(|item| item.part == part) {
                    let _ = std::fs::remove_file(path);
                }
            }
            _ => {}
        }
    }
}

fn download_artifact_work(
    endpoint: &RemoteEndpoint,
    agent_id: &str,
    target_root: &Path,
    parts: &Path,
    work: &[ArtifactWork],
    workers: usize,
) -> Result<u64, AgentError> {
    if let Ok(metadata) = std::fs::symlink_metadata(parts)
        && crate::tools::is_reparse_point(&metadata)
    {
        return Err(AgentError::Provider(format!(
            "产物分片目录是符号链接：{}",
            parts.display()
        )));
    }
    std::fs::create_dir_all(parts)
        .map_err(|error| AgentError::Provider(format!("创建产物分片目录：{error}")))?;
    prune_artifact_parts(parts, work);
    let worker_count = workers
        .clamp(1, MAX_ARTIFACT_DOWNLOAD_WORKERS)
        .min(work.len());
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let completed = AtomicUsize::new(0);
    let downloaded = AtomicU64::new(0);
    let error = Mutex::new(None);
    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                loop {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = work.get(index) else {
                        break;
                    };
                    match download_artifact_file(endpoint, agent_id, target_root, item) {
                        Ok(bytes) => {
                            downloaded.fetch_add(bytes, Ordering::Relaxed);
                            completed.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(failure) => {
                            stop.store(true, Ordering::Relaxed);
                            let mut slot =
                                error.lock().unwrap_or_else(|poison| poison.into_inner());
                            if slot.is_none() {
                                *slot = Some(failure);
                            }
                            break;
                        }
                    }
                }
            });
        }
    });
    if let Some(failure) = error
        .into_inner()
        .unwrap_or_else(|poison| poison.into_inner())
    {
        return Err(failure);
    }
    if completed.load(Ordering::Relaxed) != work.len() {
        return Err(AgentError::Provider(
            "产物下载线程在全部文件完成前就停止了".into(),
        ));
    }
    Ok(downloaded.load(Ordering::Relaxed))
}

fn download_artifact_file(
    endpoint: &RemoteEndpoint,
    agent_id: &str,
    target_root: &Path,
    item: &ArtifactWork,
) -> Result<u64, AgentError> {
    let expected = item.file.size;
    if let Ok(metadata) = std::fs::symlink_metadata(&item.part)
        && (crate::tools::is_reparse_point(&metadata) || !metadata.is_file())
    {
        return Err(AgentError::Provider(format!(
            "产物分片不是普通文件：{}",
            item.part.display()
        )));
    }
    if expected == 0 {
        // size 完全由对端声明：声明 0 就直接清零，会把共享目录里别的节点先前下载的
        // 文件抹掉。必须先向远端确认真的空：200 空体，或 416 且总长声明为 0。
        let chunk = fetch_remote_agent_artifact_from(endpoint, agent_id, &item.file.path, 0, None)?;
        let confirmed_empty = chunk.bytes.is_empty()
            && matches!(
                (chunk.unsatisfiable, chunk.total),
                (false, None | Some(0)) | (true, Some(0))
            );
        if !confirmed_empty {
            return Err(AgentError::Provider(format!(
                "产物 {:?} 声明为 0 字节，但远端返回了 {} 字节",
                item.file.path,
                chunk.bytes.len()
            )));
        }
        std::fs::write(&item.part, b"").map_err(|error| {
            AgentError::Provider(format!("创建空产物分片 {}：{error}", item.part.display()))
        })?;
    }
    if let Ok(metadata) = std::fs::symlink_metadata(&item.destination)
        && !metadata.is_file()
    {
        return Err(AgentError::Provider(format!(
            "产物目标不是普通文件：{}",
            item.destination.display()
        )));
    }
    let mut downloaded = 0u64;
    for _ in 0..4 {
        let part_len = std::fs::symlink_metadata(&item.part)
            .ok()
            .filter(|metadata| metadata.is_file() && !crate::tools::is_reparse_point(&metadata))
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        if part_len > expected {
            std::fs::remove_file(&item.part).map_err(|error| {
                AgentError::Provider(format!("重置超长产物分片 {}：{error}", item.part.display()))
            })?;
            write_artifact_part_etag(&item.part, None)?;
            continue;
        }
        if part_len == expected {
            break;
        }
        let part_etag = read_artifact_part_etag(&item.part);
        let chunk = fetch_remote_agent_artifact_from(
            endpoint,
            agent_id,
            &item.file.path,
            part_len,
            part_etag.as_deref(),
        )?;
        if chunk.unsatisfiable {
            if chunk.total == Some(expected) && part_len == expected {
                break;
            }
            return Err(AgentError::Provider(format!(
                "产物 {:?} 的区间请求在 {part_len}/{expected} 处被拒绝",
                item.file.path
            )));
        }
        // 服务端若因 If-Range 不匹配回了 200，chunk.start 会是 0，下面会截断重写；
        // 若服务端回了 206 但 ETag 与本地 part 记录不一致，说明文件已换版本，
        // 绝不能把新内容追加到旧前缀上。
        if chunk.start > 0 && part_etag.is_some() {
            match chunk.etag.as_deref() {
                Some(returned) if Some(returned) != part_etag.as_deref() => {
                    std::fs::remove_file(&item.part).map_err(|error| {
                        AgentError::Provider(format!(
                            "reset stale artifact part {}: {error}",
                            item.part.display()
                        ))
                    })?;
                    write_artifact_part_etag(&item.part, None)?;
                    continue;
                }
                None => {
                    std::fs::remove_file(&item.part).map_err(|error| {
                        AgentError::Provider(format!(
                            "reset unverifiable artifact part {}: {error}",
                            item.part.display()
                        ))
                    })?;
                    write_artifact_part_etag(&item.part, None)?;
                    continue;
                }
                _ => {}
            }
        }
        let remaining = expected.saturating_sub(part_len);
        let limit = if chunk.start == 0 {
            expected
        } else {
            remaining
        };
        if chunk.bytes.len() as u64 > limit {
            return Err(AgentError::Provider(format!(
                "产物 {:?} 返回了 {} 字节，只允许 {limit} 字节",
                item.file.path,
                chunk.bytes.len()
            )));
        }
        let mut options = std::fs::OpenOptions::new();
        options.create(true).write(true);
        if chunk.start == 0 {
            options.truncate(true);
        } else if chunk.start != part_len {
            return Err(AgentError::Provider(format!(
                "产物 {:?} 从 {} 续传，期望 {part_len}",
                item.file.path, chunk.start
            )));
        } else {
            options.append(true);
        }
        let mut part = options.open(&item.part).map_err(|error| {
            AgentError::Provider(format!("打开产物分片 {}：{error}", item.part.display()))
        })?;
        use std::io::Write;
        part.write_all(&chunk.bytes).map_err(|error| {
            AgentError::Provider(format!("写入产物分片 {}：{error}", item.part.display()))
        })?;
        write_artifact_part_etag(&item.part, chunk.etag.as_deref())?;
        downloaded = downloaded.saturating_add(chunk.bytes.len() as u64);
        if chunk.bytes.is_empty() {
            return Err(AgentError::Provider(format!(
                "产物 {:?} 在 {part_len}/{expected} 处没有返回任何字节",
                item.file.path
            )));
        }
    }
    let part_len = std::fs::symlink_metadata(&item.part)
        .ok()
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    if part_len != expected {
        return Err(AgentError::Provider(format!(
            "产物 {:?} 续传后仍不完整：{part_len}/{expected}",
            item.file.path
        )));
    }
    if let Ok(metadata) = std::fs::symlink_metadata(&item.destination)
        && !metadata.is_file()
    {
        return Err(AgentError::Provider(format!(
            "产物目标不是普通文件：{}",
            item.destination.display()
        )));
    }
    if std::fs::symlink_metadata(&item.destination).is_ok() {
        std::fs::remove_file(&item.destination).map_err(|error| {
            AgentError::Provider(format!("替换产物 {}：{error}", item.destination.display()))
        })?;
    }
    std::fs::rename(&item.part, &item.destination).map_err(|error| {
        AgentError::Provider(format!("提交产物 {}：{error}", item.destination.display()))
    })?;
    let _ = std::fs::remove_file(artifact_part_etag_path(&item.part));
    let parent = item
        .destination
        .parent()
        .ok_or_else(|| AgentError::Provider("产物目标没有父目录".into()))?;
    if !parent.starts_with(target_root) {
        return Err(AgentError::Provider(format!(
            "产物路径逃出了输出目录：{}",
            item.destination.display()
        )));
    }
    Ok(downloaded)
}

#[derive(Debug)]
struct ArtifactChunk {
    bytes: Vec<u8>,
    start: u64,
    total: Option<u64>,
    unsatisfiable: bool,
    etag: Option<String>,
}

fn fetch_remote_agent_artifact_from(
    endpoint: &RemoteEndpoint,
    agent_id: &str,
    path: &str,
    start: u64,
    if_range: Option<&str>,
) -> Result<ArtifactChunk, AgentError> {
    validate_artifact_agent_id(agent_id)?;
    if path.is_empty() {
        return Err(AgentError::Provider("产物路径为空".into()));
    }
    let encoded = percent_encode(path);
    let url_path = format!("/agents/{agent_id}/file?path={encoded}");
    endpoint.validate()?;
    let url = agent_base_url(&endpoint.url, &url_path);
    let agent = crate::remote_subagent::agent_for(endpoint.timeout_secs);
    let mut call = agent.get(&url).set("Accept", "application/octet-stream");
    if start > 0 {
        call = call.set("Range", &format!("bytes={start}-"));
    }
    if let Some(etag) = if_range {
        call = call.set("If-Range", etag);
    }
    if let Some(token) = endpoint.auth_token.as_deref() {
        call = call.set("Authorization", &format!("Bearer {token}"));
    }
    let response = match call.call() {
        Ok(response) => response,
        Err(ureq::Error::Status(416, response)) => {
            return Ok(ArtifactChunk {
                bytes: Vec::new(),
                start,
                total: response
                    .header("Content-Range")
                    .and_then(parse_content_range_total),
                unsatisfiable: true,
                etag: None,
            });
        }
        Err(ureq::Error::Status(code, _)) => {
            return Err(AgentError::Provider(format!(
                "远端产物端点拒绝请求，HTTP {code}"
            )));
        }
        Err(ureq::Error::Transport(error)) => {
            return Err(AgentError::Provider(format!("远端产物端点不可达：{error}")));
        }
    };
    let status = response.status();
    if status == 416 {
        return Ok(ArtifactChunk {
            bytes: Vec::new(),
            start,
            total: response
                .header("Content-Range")
                .and_then(parse_content_range_total),
            unsatisfiable: true,
            etag: None,
        });
    }
    if status != 200 && status != 206 {
        return Err(AgentError::Provider(format!(
            "远端产物端点返回 HTTP {status}"
        )));
    }
    let (start, total, expected_len) = if status == 206 {
        let (range_start, range_end, total) = response
            .header("Content-Range")
            .and_then(parse_content_range)
            .ok_or_else(|| AgentError::Provider("产物 206 响应没有合法的 Content-Range".into()))?;
        if range_start != start || range_end < range_start {
            return Err(AgentError::Provider(format!(
                "产物 206 响应的区间 {range_start}-{range_end} 与 {start}- 不匹配"
            )));
        }
        (
            range_start,
            total,
            Some(range_end.saturating_sub(range_start).saturating_add(1)),
        )
    } else {
        (0, None, None)
    };
    let etag = response.header("ETag").map(str::to_string);
    let reader = response.into_reader();
    let mut bytes = Vec::new();
    reader
        .take(MAX_REMOTE_ARTIFACT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| AgentError::Provider(format!("读取远端产物：{error}")))?;
    if bytes.len() as u64 > MAX_REMOTE_ARTIFACT_BYTES {
        return Err(AgentError::Provider(format!(
            "远端产物超过 {MAX_REMOTE_ARTIFACT_BYTES} 字节"
        )));
    }
    if let Some(expected_len) = expected_len
        && bytes.len() as u64 != expected_len
    {
        return Err(AgentError::Provider(format!(
            "产物区间响应体有 {} 字节，Content-Range 声明为 {expected_len}",
            bytes.len()
        )));
    }
    Ok(ArtifactChunk {
        bytes,
        start,
        total,
        unsatisfiable: false,
        etag,
    })
}

fn parse_content_range_total(value: &str) -> Option<u64> {
    let (_, total) = value.rsplit_once('/')?;
    total.trim().parse().ok()
}

fn parse_content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let spec = value.strip_prefix("bytes ")?;
    let (range, total) = spec.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start = start.trim().parse().ok()?;
    let end = end.trim().parse().ok()?;
    let total = if total.trim() == "*" {
        None
    } else {
        Some(total.trim().parse().ok()?)
    };
    (start <= end).then_some((start, end, total))
}

fn fetch_remote_artifact_json_optional<T: DeserializeOwned>(
    endpoint: &RemoteEndpoint,
    path: &str,
) -> Result<Option<T>, AgentError> {
    endpoint.validate()?;
    let url = agent_base_url(&endpoint.url, path);
    let agent = crate::remote_subagent::agent_for(endpoint.timeout_secs);
    let mut call = agent.get(&url).set("Accept", "application/json");
    if let Some(token) = endpoint.auth_token.as_deref() {
        call = call.set("Authorization", &format!("Bearer {token}"));
    }
    let response = match call.call() {
        Ok(response) => response,
        Err(ureq::Error::Status(404, _)) => return Ok(None),
        Err(ureq::Error::Status(code, _)) => {
            return Err(AgentError::Provider(format!(
                "远端工作区端点拒绝请求，HTTP {code}"
            )));
        }
        Err(ureq::Error::Transport(error)) => {
            return Err(AgentError::Provider(format!(
                "远端工作区端点不可达：{error}"
            )));
        }
    };
    if response.status() == 404 {
        return Ok(None);
    }
    if !(200..300).contains(&response.status()) {
        return Err(AgentError::Provider(format!(
            "远端工作区端点返回 HTTP {}",
            response.status()
        )));
    }
    let text = response
        .into_string()
        .map_err(|error| AgentError::Provider(format!("读取远端工作区：{error}")))?;
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|error| AgentError::Provider(format!("解析远端工作区：{error}")))
}

fn validate_artifact_agent_id(agent_id: &str) -> Result<(), AgentError> {
    AgentId::parse_hex(agent_id)
        .map(|_| ())
        .map_err(|error| AgentError::Provider(format!("非法的 agent id {agent_id}：{error}")))
}

fn agent_base_url(url: &str, path: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    match trimmed.strip_suffix("/run") {
        Some(base) => format!("{base}{path}"),
        None => format!("{trimmed}{path}"),
    }
}

fn percent_encode(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                output.push(byte as char)
            }
            _ => output.push_str(&format!("%{byte:02X}")),
        }
    }
    output
}

/// 拉取所有机器的身份、状态和配额，合并成全局视图。
///
/// 单台机器失败会记进 `machines[*].ok = false`，其余机器照常返回；只要不是空机器
/// 列表，函数本身成功。主计算机可以用 `partial()` 决定是否提示用户。
pub fn sync_agent_fleet(machines: &[RemoteMachine]) -> Result<GlobalAgentSnapshot, AgentSyncError> {
    if machines.is_empty() {
        return Err(AgentSyncError::EmptyMachines);
    }
    let mut seen = BTreeSet::new();
    let mut records = Vec::new();
    let mut statuses = Vec::new();
    for machine in machines {
        match sync_machine(machine, &seen) {
            Ok((machine_records, quota)) => {
                for record in &machine_records {
                    seen.insert(record.record.agent_id.clone());
                }
                let active = machine_records
                    .iter()
                    .filter(|record| record.record.state.is_active())
                    .count();
                statuses.push(MachineAgentSync {
                    machine_id: machine.machine_id,
                    kernel_epoch: machine.kernel_epoch,
                    endpoint: machine.endpoint.url.clone(),
                    ok: true,
                    error: None,
                    record_count: machine_records.len(),
                    active,
                    quota: Some(quota),
                });
                records.extend(machine_records);
            }
            Err(error) => statuses.push(MachineAgentSync {
                machine_id: machine.machine_id,
                kernel_epoch: machine.kernel_epoch,
                endpoint: machine.endpoint.url.clone(),
                ok: false,
                error: Some(error),
                record_count: 0,
                active: 0,
                quota: None,
            }),
        }
    }
    records.sort_by(|left, right| {
        (left.machine_id, &left.record.agent_id).cmp(&(right.machine_id, &right.record.agent_id))
    });
    let total = records.len();
    let active = records
        .iter()
        .filter(|record| record.record.state.is_active())
        .count();
    Ok(GlobalAgentSnapshot {
        schema: AGENT_SYNC_SCHEMA,
        total,
        active,
        records,
        machines: statuses,
    })
}

fn sync_machine(
    machine: &RemoteMachine,
    seen: &BTreeSet<String>,
) -> Result<(Vec<GlobalAgentRecord>, RemoteAgentQuota), String> {
    let raw = fetch_all_agent_records(&machine.endpoint)
        .map_err(|error| format!("读取 agent 分页：{error}"))?;
    let quota = fetch_remote_agent_quota(&machine.endpoint)
        .map_err(|error| format!("读取 agent 配额：{error}"))?;
    let mut local_seen = BTreeSet::new();
    let mut records = Vec::with_capacity(raw.len());
    for record in raw {
        let agent_id = AgentId::parse_hex(&record.agent_id)
            .map_err(|error| format!("非法的 agent id {}：{error}", record.agent_id))?;
        if agent_id.machine_id() != machine.machine_id
            || agent_id.kernel_epoch() != machine.kernel_epoch
        {
            return Err(format!(
                "agent {} 不属于 m{:04} 的第 {} 代",
                record.agent_id, machine.machine_id, machine.kernel_epoch
            ));
        }
        if seen.contains(&record.agent_id) || !local_seen.insert(record.agent_id.clone()) {
            return Err(format!("agent id {} 重复", record.agent_id));
        }
        records.push(GlobalAgentRecord {
            machine_id: machine.machine_id,
            kernel_epoch: machine.kernel_epoch,
            record,
        });
    }
    Ok((records, quota))
}

/// 只读统计，用于主计算机上的摘要；不改变记录顺序。
pub fn count_global_states(records: &[GlobalAgentRecord]) -> (usize, usize, usize) {
    let running = records
        .iter()
        .filter(|record| record.record.state == RemoteAgentState::Running)
        .count();
    let failed = records
        .iter()
        .filter(|record| {
            matches!(
                record.record.state,
                RemoteAgentState::Failed | RemoteAgentState::Aborted
            )
        })
        .count();
    (
        running,
        failed,
        records.len().saturating_sub(running + failed),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetch_all_agent_records_walks_multiple_pages() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = [0_u8; 1024];
                let read = stream.read(&mut buffer).unwrap();
                let request = String::from_utf8_lossy(&buffer[..read]);
                let target = request.split_whitespace().nth(1).unwrap();
                let start: usize = target
                    .split("after=")
                    .nth(1)
                    .and_then(|value| value.split('&').next())
                    .map(|value| value.get(15..16).unwrap().parse::<usize>().unwrap())
                    .unwrap_or(0);
                let end = (start + 2).min(3);
                let records: Vec<serde_json::Value> = (start..end)
                    .map(|index| {
                        serde_json::json!({
                            "agent_id": format!("0001000d0000000{}", index + 1),
                            "parent_id": null,
                            "depth": 1,
                            "tier": "strong",
                            "task": format!("t{index}"),
                            "parent_external": false,
                            "state": "completed",
                        })
                    })
                    .collect();
                let has_more = end < 3;
                let next_after = if has_more {
                    serde_json::Value::String(format!("0001000d0000000{end}"))
                } else {
                    serde_json::Value::Null
                };
                let body = serde_json::to_vec(&serde_json::json!({
                    "total": 3,
                    "offset": 0,
                    "limit": 2,
                    "has_more": has_more,
                    "next_after": next_after,
                    "records": records,
                }))
                .unwrap();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                stream.write_all(&body).unwrap();
            }
        });
        let endpoint = RemoteEndpoint {
            url: format!("http://{address}/run"),
            auth_token: None,
            timeout_secs: 5,
        };
        let records = fetch_all_agent_records_with_limit(&endpoint, 2).unwrap();
        server.join().unwrap();
        assert_eq!(records.len(), 3);
        assert_eq!(records[0].agent_id, "0001000d00000001");
        assert_eq!(records[2].agent_id, "0001000d00000003");
    }

    #[test]
    fn count_global_states_splits_running_failed_and_done() {
        let records = vec![
            global("0001000e00000001", RemoteAgentState::Running),
            global("0001000e00000002", RemoteAgentState::Completed),
            global("0001000e00000003", RemoteAgentState::Failed),
            global("0001000e00000004", RemoteAgentState::Aborted),
        ];
        assert_eq!(count_global_states(&records), (1, 2, 1));
    }

    #[test]
    fn artifact_relative_paths_reject_escape_forms() {
        assert_eq!(
            safe_artifact_relative_path("notes/a.txt"),
            Some(std::path::PathBuf::from("notes/a.txt"))
        );
        for value in [
            "",
            "../a.txt",
            "/tmp/a.txt",
            "notes/../../a.txt",
            "notes\\a.txt",
            "notes/a\0.txt",
        ] {
            assert!(
                safe_artifact_relative_path(value).is_none(),
                "接受了不安全的路径：{value:?}"
            );
        }
    }

    #[test]
    fn workspace_download_resumes_partial_file_with_range() {
        use std::net::TcpListener;

        let dir = test_dir("resume");
        std::fs::create_dir_all(dir.join("out/workspace")).unwrap();
        let target = dir.join("out/workspace").canonicalize().unwrap();
        let key = artifact_target_key(&target);
        let parts = artifact_parts_dir(&dir.join("out"), &key);
        std::fs::create_dir_all(&parts).unwrap();
        let part = artifact_part_path(&dir.join("out"), &key, Path::new("a.txt"), 12, 1);
        std::fs::write(&part, b"hello-").unwrap();
        let etag = "\"v1\"";
        std::fs::write(artifact_part_etag_path(&part), etag).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for index in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                let target = request.split_whitespace().nth(1).unwrap();
                if target.contains("/workspace") {
                    write_mock_response(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        &serde_json::json!({
                            "agent_id": "0001000d00000001",
                            "files": [{"path": "a.txt", "size": 12, "modified_unix_ms": 1}],
                            "total_bytes": 12,
                            "truncated": false,
                            "shared": false,
                        })
                        .to_string(),
                        &[],
                    );
                } else {
                    assert_eq!(index, 1);
                    assert!(
                        request.to_ascii_lowercase().contains("range: bytes=6-"),
                        "缺少 Range 头：{request}"
                    );
                    assert!(
                        request
                            .to_ascii_lowercase()
                            .contains(&format!("if-range: {etag}").to_ascii_lowercase()),
                        "missing If-Range header: {request}"
                    );
                    write_mock_response(
                        &mut stream,
                        "206 Partial Content",
                        "application/octet-stream",
                        "remote",
                        &["Content-Range: bytes 6-11/12", "ETag: \"v1\""],
                    );
                }
            }
        });
        let endpoint = RemoteEndpoint {
            url: format!("http://{address}/run"),
            auth_token: None,
            timeout_secs: 5,
        };
        let download = download_remote_agent_workspace(
            &endpoint,
            "0001000d00000001",
            &dir.join("out/workspace"),
            1024,
        )
        .unwrap()
        .expect("download");
        server.join().unwrap();
        assert_eq!(download.downloaded_bytes, 6);
        assert!(!download.reused);
        assert_eq!(
            std::fs::read_to_string(dir.join("out/workspace/a.txt")).unwrap(),
            "hello-remote"
        );
        assert!(!part.exists());
        assert!(!artifact_part_etag_path(&part).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resume_restarts_when_server_etag_changed() {
        use std::net::TcpListener;

        let dir = test_dir("etag-change");
        std::fs::create_dir_all(dir.join("out/workspace")).unwrap();
        let target = dir.join("out/workspace").canonicalize().unwrap();
        let key = artifact_target_key(&target);
        let parts = artifact_parts_dir(&dir.join("out"), &key);
        std::fs::create_dir_all(&parts).unwrap();
        let part = artifact_part_path(&dir.join("out"), &key, Path::new("a.txt"), 12, 2);
        std::fs::write(&part, b"hello-").unwrap();
        std::fs::write(artifact_part_etag_path(&part), "\"v1\"").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for index in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                let target = request.split_whitespace().nth(1).unwrap();
                if target.contains("/workspace") {
                    write_mock_response(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        &serde_json::json!({
                            "agent_id": "0001000d00000002",
                            "files": [{"path": "a.txt", "size": 12, "modified_unix_ms": 2}],
                            "total_bytes": 12,
                            "truncated": false,
                            "shared": false,
                        })
                        .to_string(),
                        &[],
                    );
                } else if index == 1 {
                    assert!(
                        request.to_ascii_lowercase().contains("if-range: \"v1\""),
                        "missing If-Range: {request}"
                    );
                    write_mock_response(
                        &mut stream,
                        "206 Partial Content",
                        "application/octet-stream",
                        "xxxxxx",
                        &["Content-Range: bytes 6-11/12", "ETag: \"v2\""],
                    );
                } else {
                    assert_eq!(index, 2);
                    assert!(
                        !request.to_ascii_lowercase().contains("range:"),
                        "restart must not send Range: {request}"
                    );
                    write_mock_response(
                        &mut stream,
                        "200 OK",
                        "application/octet-stream",
                        "new-content!",
                        &["ETag: \"v2\""],
                    );
                }
            }
        });
        let endpoint = RemoteEndpoint {
            url: format!("http://{address}/run"),
            auth_token: None,
            timeout_secs: 5,
        };
        let download = download_remote_agent_workspace(
            &endpoint,
            "0001000d00000002",
            &dir.join("out/workspace"),
            1024,
        )
        .unwrap()
        .expect("download");
        server.join().unwrap();
        assert_eq!(download.downloaded_bytes, 12);
        assert_eq!(
            std::fs::read_to_string(dir.join("out/workspace/a.txt")).unwrap(),
            "new-content!"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shared_workspace_downloads_once_and_reuses_cache() {
        use std::net::TcpListener;

        let dir = test_dir("shared");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                let target = request.split_whitespace().nth(1).unwrap();
                if target.contains("/workspace") {
                    let agent_id = target
                        .split("/agents/")
                        .nth(1)
                        .and_then(|rest| rest.split('/').next())
                        .unwrap()
                        .to_string();
                    write_mock_response(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        &serde_json::json!({
                            "agent_id": agent_id,
                            "files": [{"path": "a.txt", "size": 12, "modified_unix_ms": 1}],
                            "total_bytes": 12,
                            "truncated": false,
                            "shared": true,
                        })
                        .to_string(),
                        &[],
                    );
                } else {
                    write_mock_response(
                        &mut stream,
                        "200 OK",
                        "application/octet-stream",
                        "hello-remote",
                        &[],
                    );
                }
            }
        });
        let endpoint = RemoteEndpoint {
            url: format!("http://{address}/run"),
            auth_token: None,
            timeout_secs: 5,
        };
        let shared = dir.join("shared/workspace");
        let first = download_remote_agent_workspace_with_options(
            &endpoint,
            "0001000d00000001",
            &dir.join("a1/workspace"),
            Some(&shared),
            1024,
            2,
        )
        .unwrap()
        .expect("first download");
        assert_eq!(first.downloaded_bytes, 12);
        assert!(!first.reused);
        assert_eq!(first.directory, shared.canonicalize().unwrap());
        assert!(!dir.join("a1/workspace").exists());

        let second = download_remote_agent_workspace_with_options(
            &endpoint,
            "0001000d00000002",
            &dir.join("a2/workspace"),
            Some(&shared),
            1024,
            2,
        )
        .unwrap()
        .expect("second download");
        server.join().unwrap();
        assert_eq!(second.downloaded_bytes, 0);
        assert!(second.reused);
        assert_eq!(second.total_bytes, 12);
        assert!(!dir.join("a2/workspace").exists());
        assert_eq!(
            std::fs::read_to_string(shared.join("a.txt")).unwrap(),
            "hello-remote"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn full_manifest_removes_previously_synced_files_only() {
        use std::net::TcpListener;

        let dir = test_dir("mirror");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut manifests = 0_usize;
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                let target = request.split_whitespace().nth(1).unwrap();
                if target.contains("/workspace") {
                    manifests += 1;
                    let files = if manifests == 1 {
                        serde_json::json!([
                            {"path": "a.txt", "size": 12, "modified_unix_ms": 1},
                            {"path": "old/nested.txt", "size": 3, "modified_unix_ms": 2},
                        ])
                    } else {
                        serde_json::json!([
                            {"path": "a.txt", "size": 12, "modified_unix_ms": 1},
                        ])
                    };
                    write_mock_response(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        &serde_json::json!({
                            "agent_id": "0001000d00000001",
                            "files": files,
                            "total_bytes": 15,
                            "truncated": false,
                            "shared": false,
                        })
                        .to_string(),
                        &[],
                    );
                } else if target.contains("nested") {
                    write_mock_response(
                        &mut stream,
                        "200 OK",
                        "application/octet-stream",
                        "old",
                        &[],
                    );
                } else {
                    write_mock_response(
                        &mut stream,
                        "200 OK",
                        "application/octet-stream",
                        "hello-remote",
                        &[],
                    );
                }
            }
        });
        let endpoint = RemoteEndpoint {
            url: format!("http://{address}/run"),
            auth_token: None,
            timeout_secs: 5,
        };
        let target = dir.join("out/workspace");
        let first = download_remote_agent_workspace_with_options(
            &endpoint,
            "0001000d00000001",
            &target,
            None,
            1024,
            2,
        )
        .unwrap()
        .expect("first download");
        assert_eq!(first.removed, 0);
        assert_eq!(first.files.len(), 2);
        let directory = first.directory.clone();
        std::fs::write(directory.join("user.txt"), "keep").unwrap();

        let second = download_remote_agent_workspace_with_options(
            &endpoint,
            "0001000d00000001",
            &target,
            None,
            1024,
            2,
        )
        .unwrap()
        .expect("second download");
        server.join().unwrap();
        assert_eq!(second.downloaded_bytes, 0);
        assert!(second.reused);
        assert_eq!(second.removed, 1);
        assert_eq!(second.files.len(), 1);
        assert!(!directory.join("old").exists());
        assert_eq!(
            std::fs::read_to_string(directory.join("a.txt")).unwrap(),
            "hello-remote"
        );
        assert_eq!(
            std::fs::read_to_string(directory.join("user.txt")).unwrap(),
            "keep"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_sync_merges_manifest_into_existing_cache() {
        let cache = ArtifactCache {
            schema: ARTIFACT_CACHE_SCHEMA.into(),
            files: vec![
                RemoteArtifactFile {
                    path: "a.txt".into(),
                    size: 12,
                    modified_unix_ms: 1,
                },
                RemoteArtifactFile {
                    path: "b.txt".into(),
                    size: 3,
                    modified_unix_ms: 2,
                },
            ],
        };
        let merged = merge_artifact_cache(
            Some(&cache),
            &[RemoteArtifactFile {
                path: "b.txt".into(),
                size: 4,
                modified_unix_ms: 3,
            }],
        );
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].path, "a.txt");
        assert_eq!(merged[1].size, 4);
        assert_eq!(merged[1].modified_unix_ms, 3);
    }

    fn test_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "trit-agent-sync-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn read_request(stream: &mut std::net::TcpStream) -> String {
        use std::io::Read;

        let mut buffer = Vec::new();
        let mut chunk = [0_u8; 1024];
        loop {
            let read = stream.read(&mut chunk).unwrap();
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
            if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        String::from_utf8_lossy(&buffer).to_string()
    }

    fn write_mock_response(
        stream: &mut std::net::TcpStream,
        status: &str,
        content_type: &str,
        body: &str,
        headers: &[&str],
    ) {
        use std::io::Write;

        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n",
            body.len()
        )
        .unwrap();
        for header in headers {
            write!(stream, "{header}\r\n").unwrap();
        }
        write!(stream, "Connection: close\r\n\r\n{body}").unwrap();
        stream.flush().unwrap();
    }

    fn global(agent_id: &str, state: RemoteAgentState) -> GlobalAgentRecord {
        GlobalAgentRecord {
            machine_id: 1,
            kernel_epoch: 0,
            record: RemoteAgentRecord {
                agent_id: agent_id.into(),
                parent_id: None,
                depth: 1,
                tier: "strong".into(),
                task: "t".into(),
                parent_external: false,
                state,
                finished_seq: if state.is_active() { 0 } else { 1 },
            },
        }
    }
}
