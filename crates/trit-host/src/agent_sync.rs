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
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use trit_orch::RemoteEndpoint;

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
    #[error("machine list is empty")]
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
        return Err(AgentError::Provider(
            "agent page limit must be positive".into(),
        ));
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
        .ok_or_else(|| AgentError::Provider("remote workspace is not configured".into()))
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
    let chunk = fetch_remote_agent_artifact_from(endpoint, agent_id, path, 0)?;
    if chunk.unsatisfiable {
        return Err(AgentError::Provider(
            "remote artifact endpoint rejected an empty range".into(),
        ));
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
                "remote stderr endpoint rejected with HTTP {code}"
            )));
        }
        Err(ureq::Error::Transport(error)) => {
            return Err(AgentError::Provider(format!(
                "remote stderr endpoint unreachable: {error}"
            )));
        }
    };
    if response.status() == 404 {
        return Ok(None);
    }
    if !(200..300).contains(&response.status()) {
        return Err(AgentError::Provider(format!(
            "remote stderr endpoint returned HTTP {}",
            response.status()
        )));
    }
    let reader = response.into_reader();
    let mut bytes = Vec::new();
    reader
        .take(MAX_REMOTE_ARTIFACT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| AgentError::Provider(format!("read remote stderr: {error}")))?;
    if bytes.len() as u64 > MAX_REMOTE_ARTIFACT_BYTES {
        return Err(AgentError::Provider(format!(
            "remote stderr exceeds {MAX_REMOTE_ARTIFACT_BYTES} bytes"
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
        return Err(AgentError::Provider(
            "artifact download budget must be positive".into(),
        ));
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
        return Err(AgentError::Provider(
            "artifact download budget must be positive".into(),
        ));
    }
    if let Ok(metadata) = std::fs::symlink_metadata(target)
        && metadata.file_type().is_symlink()
    {
        return Err(AgentError::Provider(format!(
            "artifact target is a symlink: {}",
            target.display()
        )));
    }
    std::fs::create_dir_all(target).map_err(|error| {
        AgentError::Provider(format!(
            "create artifact directory {}: {error}",
            target.display()
        ))
    })?;
    let target_root = target.canonicalize().map_err(|error| {
        AgentError::Provider(format!(
            "canonicalize artifact directory {}: {error}",
            target.display()
        ))
    })?;
    let target_parent = target_root.parent().ok_or_else(|| {
        AgentError::Provider(format!(
            "artifact target has no canonical parent: {}",
            target_root.display()
        ))
    })?;
    let target_key = artifact_target_key(&target_root);
    let _lock = lock_artifact_target(target_parent, &target_key)?;
    let cache_path = artifact_cache_path(target_parent, &target_key);
    let cache = if reuse_cache {
        load_artifact_cache(&cache_path)
    } else {
        None
    };
    let parts = artifact_parts_dir(target_parent, &target_key);

    let mut work = Vec::new();
    let mut files = Vec::with_capacity(batch.files.len());
    let mut needed = 0u64;
    for file in batch.files {
        let relative = safe_artifact_relative_path(&file.path).ok_or_else(|| {
            AgentError::Provider(format!("manifest contains unsafe path {:?}", file.path))
        })?;
        let destination = target_root.join(&relative);
        let file_parent = destination.parent().ok_or_else(|| {
            AgentError::Provider(format!("artifact path has no parent: {:?}", file.path))
        })?;
        std::fs::create_dir_all(file_parent).map_err(|error| {
            AgentError::Provider(format!(
                "create artifact parent {}: {error}",
                file_parent.display()
            ))
        })?;
        let canonical_parent = file_parent.canonicalize().map_err(|error| {
            AgentError::Provider(format!(
                "canonicalize artifact parent {}: {error}",
                file_parent.display()
            ))
        })?;
        if !canonical_parent.starts_with(&target_root) {
            return Err(AgentError::Provider(format!(
                "artifact path escapes output directory: {:?}",
                file.path
            )));
        }
        let cached = cache
            .as_ref()
            .and_then(|cache| cache.files.iter().find(|entry| entry.path == file.path));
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
            && metadata.file_type().is_symlink()
        {
            return Err(AgentError::Provider(format!(
                "artifact part is a symlink: {}",
                part.display()
            )));
        }
        if let Ok(metadata) = std::fs::symlink_metadata(&part)
            && !metadata.is_file()
        {
            return Err(AgentError::Provider(format!(
                "artifact part is not a regular file: {}",
                part.display()
            )));
        }
        if let Ok(metadata) = std::fs::symlink_metadata(&part)
            && metadata.len() > file.size
        {
            std::fs::remove_file(&part).map_err(|error| {
                AgentError::Provider(format!(
                    "reset oversized artifact part {}: {error}",
                    part.display()
                ))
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
            "workspace artifacts need {needed} bytes to download, budget is {max_bytes}"
        )));
    }

    let downloaded = if work.is_empty() {
        prune_artifact_parts(&parts, &work);
        0
    } else {
        download_artifact_work(endpoint, agent_id, &target_root, &parts, &work, workers)?
    };
    for file in &files {
        let destination = target_root.join(
            safe_artifact_relative_path(&file.path)
                .ok_or_else(|| AgentError::Provider("unsafe artifact path".into()))?,
        );
        let size = std::fs::symlink_metadata(&destination)
            .map_err(|error| {
                AgentError::Provider(format!(
                    "artifact {:?} missing after sync: {error}",
                    file.path
                ))
            })?
            .len();
        if size != file.bytes {
            return Err(AgentError::Provider(format!(
                "artifact {:?} has {size} bytes, manifest says {}",
                file.path, file.bytes
            )));
        }
    }
    write_artifact_cache(&cache_path, batch.files);
    let total_bytes = files.iter().map(|file| file.bytes).sum();
    Ok(RemoteArtifactDownload {
        directory: target_root,
        files,
        total_bytes,
        truncated: batch.truncated,
        shared: batch.shared,
        downloaded_bytes: downloaded,
        reused: work.is_empty(),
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
        && metadata.file_type().is_symlink()
    {
        return Err(AgentError::Provider(format!(
            "artifact lock is a symlink: {}",
            path.display()
        )));
    }
    crate::file_lock::lock_exclusive(&path).map_err(|error| {
        AgentError::Provider(format!(
            "lock artifact directory {}: {error}",
            parent.display()
        ))
    })
}

fn load_artifact_cache(path: &Path) -> Option<ArtifactCache> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    let cache: ArtifactCache = serde_json::from_str(&text).ok()?;
    (cache.schema == ARTIFACT_CACHE_SCHEMA).then_some(cache)
}

fn artifact_file_is_complete(path: &Path, expected: u64) -> bool {
    std::fs::symlink_metadata(path)
        .ok()
        .filter(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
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

fn write_artifact_cache(path: &Path, files: &[RemoteArtifactFile]) {
    if let Ok(metadata) = std::fs::symlink_metadata(path)
        && metadata.file_type().is_symlink()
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
        .is_some_and(|metadata| metadata.file_type().is_symlink())
    {
        return;
    }
    let Ok(entries) = std::fs::read_dir(parts) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("part") {
            continue;
        }
        if !work.iter().any(|item| item.part == path) {
            let _ = std::fs::remove_file(path);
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
        && metadata.file_type().is_symlink()
    {
        return Err(AgentError::Provider(format!(
            "artifact part directory is a symlink: {}",
            parts.display()
        )));
    }
    std::fs::create_dir_all(parts).map_err(|error| {
        AgentError::Provider(format!("create artifact part directory: {error}"))
    })?;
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
            "artifact worker stopped before all files completed".into(),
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
        && (metadata.file_type().is_symlink() || !metadata.is_file())
    {
        return Err(AgentError::Provider(format!(
            "artifact part is not a regular file: {}",
            item.part.display()
        )));
    }
    if expected == 0 {
        std::fs::write(&item.part, b"").map_err(|error| {
            AgentError::Provider(format!(
                "create empty artifact part {}: {error}",
                item.part.display()
            ))
        })?;
    }
    if let Ok(metadata) = std::fs::symlink_metadata(&item.destination)
        && !metadata.is_file()
    {
        return Err(AgentError::Provider(format!(
            "artifact destination is not a regular file: {}",
            item.destination.display()
        )));
    }
    let mut downloaded = 0u64;
    for _ in 0..4 {
        let part_len = std::fs::symlink_metadata(&item.part)
            .ok()
            .filter(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        if part_len > expected {
            std::fs::remove_file(&item.part).map_err(|error| {
                AgentError::Provider(format!(
                    "reset oversized artifact part {}: {error}",
                    item.part.display()
                ))
            })?;
            continue;
        }
        if part_len == expected {
            break;
        }
        let chunk =
            fetch_remote_agent_artifact_from(endpoint, agent_id, &item.file.path, part_len)?;
        if chunk.unsatisfiable {
            if chunk.total == Some(expected) && part_len == expected {
                break;
            }
            return Err(AgentError::Provider(format!(
                "artifact {:?} range rejected at {part_len}/{expected}",
                item.file.path
            )));
        }
        let remaining = expected.saturating_sub(part_len);
        let limit = if chunk.start == 0 {
            expected
        } else {
            remaining
        };
        if chunk.bytes.len() as u64 > limit {
            return Err(AgentError::Provider(format!(
                "artifact {:?} returned {} bytes, only {limit} allowed",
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
                "artifact {:?} resumed at {}, expected {part_len}",
                item.file.path, chunk.start
            )));
        } else {
            options.append(true);
        }
        let mut part = options.open(&item.part).map_err(|error| {
            AgentError::Provider(format!(
                "open artifact part {}: {error}",
                item.part.display()
            ))
        })?;
        use std::io::Write;
        part.write_all(&chunk.bytes).map_err(|error| {
            AgentError::Provider(format!(
                "write artifact part {}: {error}",
                item.part.display()
            ))
        })?;
        downloaded = downloaded.saturating_add(chunk.bytes.len() as u64);
        if chunk.bytes.is_empty() {
            return Err(AgentError::Provider(format!(
                "artifact {:?} returned no bytes at {part_len}/{expected}",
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
            "artifact {:?} incomplete after resume: {part_len}/{expected}",
            item.file.path
        )));
    }
    if let Ok(metadata) = std::fs::symlink_metadata(&item.destination)
        && !metadata.is_file()
    {
        return Err(AgentError::Provider(format!(
            "artifact destination is not a regular file: {}",
            item.destination.display()
        )));
    }
    if std::fs::symlink_metadata(&item.destination).is_ok() {
        std::fs::remove_file(&item.destination).map_err(|error| {
            AgentError::Provider(format!(
                "replace artifact {}: {error}",
                item.destination.display()
            ))
        })?;
    }
    std::fs::rename(&item.part, &item.destination).map_err(|error| {
        AgentError::Provider(format!(
            "commit artifact {}: {error}",
            item.destination.display()
        ))
    })?;
    let parent = item
        .destination
        .parent()
        .ok_or_else(|| AgentError::Provider("artifact destination has no parent".into()))?;
    if !parent.starts_with(target_root) {
        return Err(AgentError::Provider(format!(
            "artifact path escapes output directory: {}",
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
}

fn fetch_remote_agent_artifact_from(
    endpoint: &RemoteEndpoint,
    agent_id: &str,
    path: &str,
    start: u64,
) -> Result<ArtifactChunk, AgentError> {
    validate_artifact_agent_id(agent_id)?;
    if path.is_empty() {
        return Err(AgentError::Provider("artifact path is empty".into()));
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
            });
        }
        Err(ureq::Error::Status(code, _)) => {
            return Err(AgentError::Provider(format!(
                "remote artifact endpoint rejected with HTTP {code}"
            )));
        }
        Err(ureq::Error::Transport(error)) => {
            return Err(AgentError::Provider(format!(
                "remote artifact endpoint unreachable: {error}"
            )));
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
        });
    }
    if status != 200 && status != 206 {
        return Err(AgentError::Provider(format!(
            "remote artifact endpoint returned HTTP {status}"
        )));
    }
    let (start, total, expected_len) = if status == 206 {
        let (range_start, range_end, total) = response
            .header("Content-Range")
            .and_then(parse_content_range)
            .ok_or_else(|| {
                AgentError::Provider("artifact 206 response has no valid Content-Range".into())
            })?;
        if range_start != start || range_end < range_start {
            return Err(AgentError::Provider(format!(
                "artifact 206 response range {range_start}-{range_end} does not match {start}-"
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
    let reader = response.into_reader();
    let mut bytes = Vec::new();
    reader
        .take(MAX_REMOTE_ARTIFACT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| AgentError::Provider(format!("read remote artifact: {error}")))?;
    if bytes.len() as u64 > MAX_REMOTE_ARTIFACT_BYTES {
        return Err(AgentError::Provider(format!(
            "remote artifact exceeds {MAX_REMOTE_ARTIFACT_BYTES} bytes"
        )));
    }
    if let Some(expected_len) = expected_len
        && bytes.len() as u64 != expected_len
    {
        return Err(AgentError::Provider(format!(
            "artifact range body has {} bytes, Content-Range declares {expected_len}",
            bytes.len()
        )));
    }
    Ok(ArtifactChunk {
        bytes,
        start,
        total,
        unsatisfiable: false,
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

fn safe_artifact_relative_path(value: &str) -> Option<PathBuf> {
    if value.is_empty() || value.contains('\0') || value.contains('\\') {
        return None;
    }
    let path = Path::new(value);
    if path.is_absolute() {
        return None;
    }
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(value) => clean.push(value),
            _ => return None,
        }
    }
    (!clean.as_os_str().is_empty()).then_some(clean)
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
                "remote workspace endpoint rejected with HTTP {code}"
            )));
        }
        Err(ureq::Error::Transport(error)) => {
            return Err(AgentError::Provider(format!(
                "remote workspace endpoint unreachable: {error}"
            )));
        }
    };
    if response.status() == 404 {
        return Ok(None);
    }
    if !(200..300).contains(&response.status()) {
        return Err(AgentError::Provider(format!(
            "remote workspace endpoint returned HTTP {}",
            response.status()
        )));
    }
    let text = response
        .into_string()
        .map_err(|error| AgentError::Provider(format!("read remote workspace: {error}")))?;
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|error| AgentError::Provider(format!("parse remote workspace: {error}")))
}

fn validate_artifact_agent_id(agent_id: &str) -> Result<(), AgentError> {
    AgentId::parse_hex(agent_id)
        .map(|_| ())
        .map_err(|error| AgentError::Provider(format!("invalid agent id {agent_id}: {error}")))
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
        .map_err(|error| format!("read agent page: {error}"))?;
    let quota = fetch_remote_agent_quota(&machine.endpoint)
        .map_err(|error| format!("read agent quota: {error}"))?;
    let mut local_seen = BTreeSet::new();
    let mut records = Vec::with_capacity(raw.len());
    for record in raw {
        let agent_id = AgentId::parse_hex(&record.agent_id)
            .map_err(|error| format!("invalid agent id {}: {error}", record.agent_id))?;
        if agent_id.machine_id() != machine.machine_id
            || agent_id.kernel_epoch() != machine.kernel_epoch
        {
            return Err(format!(
                "agent {} does not belong to m{:04} epoch {}",
                record.agent_id, machine.machine_id, machine.kernel_epoch
            ));
        }
        if seen.contains(&record.agent_id) || !local_seen.insert(record.agent_id.clone()) {
            return Err(format!("duplicate agent id {}", record.agent_id));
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
                "unsafe path accepted: {value:?}"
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
                        "missing range header: {request}"
                    );
                    write_mock_response(
                        &mut stream,
                        "206 Partial Content",
                        "application/octet-stream",
                        "remote",
                        &["Content-Range: bytes 6-11/12"],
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
