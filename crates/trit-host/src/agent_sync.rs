//! 主计算机侧的跨机 Agent 聚合视图。
//!
//! 子计算机仍然只暴露 `/agents/page` 与 `/agents/quota`；主计算机按机器逐页拉取，
//! 合并成一张全局表。`agent_id` 的高 16 位就是 `machine_id`，所以合并时不需要
//! 别名或重编号，只要校验记录确实来自它声明的机器。
//!
//! 这里只做只读同步，不派发任务、不改远端状态。任务结果和工作区文件是下一步
//! 的独立通道，不塞进身份记录，避免把大块内容写进每次生命周期日志。

use std::collections::BTreeSet;

use serde::Serialize;
use thiserror::Error;

use trit_orch::RemoteEndpoint;

use crate::{
    AgentError, AgentId, RemoteAgentQuota, RemoteAgentRecord, RemoteAgentState, RemoteMachine,
    fetch_remote_agent_page, fetch_remote_agent_quota,
};

/// 主计算机拉取子机快照时使用的页大小；与服务端上限一致。
pub const AGENT_SYNC_PAGE_LIMIT: usize = 1000;

/// 聚合快照的 schema，便于主计算机上的消费者判断版本。
pub const AGENT_SYNC_SCHEMA: &str = "trit.agent-sync.v1";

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
    let mut records = Vec::new();
    loop {
        let page = fetch_remote_agent_page(endpoint, offset, page_limit, None)?;
        let total = page.total;
        if page.records.is_empty() {
            break;
        }
        offset += page.records.len();
        records.extend(page.records);
        if records.len() >= total {
            break;
        }
    }
    Ok(records)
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
                let offset: usize = target
                    .split("offset=")
                    .nth(1)
                    .unwrap()
                    .split('&')
                    .next()
                    .unwrap()
                    .parse()
                    .unwrap();
                let records: Vec<serde_json::Value> = (offset..(offset + 2).min(3))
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
                let body = serde_json::to_vec(&serde_json::json!({
                    "total": 3,
                    "offset": offset,
                    "limit": 2,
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
            },
        }
    }
}
