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
    if let Some(token) = endpoint.auth_token.as_deref() {
        call = call.set("Authorization", &format!("Bearer {token}"));
    }
    let response = match call.call() {
        Ok(response) => response,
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
    if !(200..300).contains(&response.status()) {
        return Err(AgentError::Provider(format!(
            "remote artifact endpoint returned HTTP {}",
            response.status()
        )));
    }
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
    Ok(bytes)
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
}

/// 读取远端 manifest 并把文件写到 `target`。远端没有工作区（404）时返回
/// `Ok(None)`；manifest 总量超过 `max_bytes` 或任一文件失败时返回错误，调用方
/// 可以把它当作 best-effort 失败，不推翻已经成功的任务结果。
///
/// 路径按 manifest 再做一次本机校验：拒绝绝对路径、`..` 和反斜杠；写入使用
/// 同目录临时文件 + rename，避免中途留下半个文件。
pub fn download_remote_agent_workspace(
    endpoint: &RemoteEndpoint,
    agent_id: &str,
    target: &Path,
    max_bytes: u64,
) -> Result<Option<RemoteArtifactDownload>, AgentError> {
    if max_bytes == 0 {
        return Err(AgentError::Provider(
            "artifact download budget must be positive".into(),
        ));
    }
    let Some(manifest) = fetch_remote_agent_workspace_optional(endpoint, agent_id)? else {
        return Ok(None);
    };
    if manifest.total_bytes > max_bytes {
        return Err(AgentError::Provider(format!(
            "workspace artifacts total {} bytes exceed budget {max_bytes}",
            manifest.total_bytes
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
    let mut written = Vec::with_capacity(manifest.files.len());
    let mut total = 0u64;
    for file in &manifest.files {
        let relative = safe_artifact_relative_path(&file.path).ok_or_else(|| {
            AgentError::Provider(format!("manifest contains unsafe path {:?}", file.path))
        })?;
        let destination = target_root.join(&relative);
        let parent = destination.parent().ok_or_else(|| {
            AgentError::Provider(format!("artifact path has no parent: {:?}", file.path))
        })?;
        std::fs::create_dir_all(parent).map_err(|error| {
            AgentError::Provider(format!(
                "create artifact parent {}: {error}",
                parent.display()
            ))
        })?;
        let canonical_parent = parent.canonicalize().map_err(|error| {
            AgentError::Provider(format!(
                "canonicalize artifact parent {}: {error}",
                parent.display()
            ))
        })?;
        if !canonical_parent.starts_with(&target_root) {
            return Err(AgentError::Provider(format!(
                "artifact path escapes output directory: {:?}",
                file.path
            )));
        }
        let bytes = fetch_remote_agent_artifact(endpoint, agent_id, &file.path)?;
        if bytes.len() as u64 > max_bytes.saturating_sub(total) {
            return Err(AgentError::Provider(format!(
                "artifact {:?} exceeds remaining budget",
                file.path
            )));
        }
        let tmp = destination.with_extension(format!("tmp-{}", std::process::id()));
        std::fs::write(&tmp, &bytes).map_err(|error| {
            AgentError::Provider(format!("write artifact {:?}: {error}", file.path))
        })?;
        std::fs::rename(&tmp, &destination).map_err(|error| {
            AgentError::Provider(format!("commit artifact {:?}: {error}", file.path))
        })?;
        total += bytes.len() as u64;
        written.push(RemoteArtifactDownloadFile {
            path: file.path.clone(),
            bytes: bytes.len() as u64,
        });
    }
    Ok(Some(RemoteArtifactDownload {
        directory: target_root,
        files: written,
        total_bytes: total,
        truncated: manifest.truncated,
        shared: manifest.shared,
    }))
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
