//! 远程机容量与分配计划（纯策略层）。
//!
//! 这一层回答“这次要开 N 个子智能体，分到哪几台机器、每台多少”，不发起网络
//! 请求，也不分配本地 [`crate::AgentId`]。真正的远程执行由 `remote_fleet` 用
//! `RemoteEndpoint` + subagent 帧完成；这里只保证：
//!
//! 1. 机器号（`machine_id`）唯一，和 64 位 AgentId 高 16 位是同一套命名空间；
//! 2. 每台机器有独立的 `max_agents` 容量，分配不会超发；
//! 3. 总容量不足时整批失败，不留下“分了一半”的计划；
//! 4. 计划输出只带 endpoint URL，不带 bearer token。
//!
//! 典型用法：
//!
//! ```
//! use trit_host::agent_fleet::{MachineDirectory, RemoteMachine};
//! use trit_orch::RemoteEndpoint;
//!
//! let machine = RemoteMachine {
//!     machine_id: 1,
//!     kernel_epoch: 7,
//!     endpoint: RemoteEndpoint {
//!         url: "http://127.0.0.1:9000".into(),
//!         auth_token: None,
//!         timeout_secs: 30,
//!     },
//!     max_agents: 512,
//! };
//! let mut directory = MachineDirectory::new(vec![machine]).unwrap();
//! let plans = directory.plan(128).unwrap();
//! assert_eq!(plans[0].count, 128);
//! ```

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use trit_orch::RemoteEndpoint;

/// 单台远程机没有显式配置容量时的默认上限。
pub fn default_machine_agents() -> usize {
    1024
}

/// 一台可接收子智能体的远程机。
#[derive(Debug, Clone, Deserialize)]
pub struct RemoteMachine {
    /// 机器号；必须唯一，且与 AgentId 高 16 位一致。
    pub machine_id: u16,
    /// 该机器当前内核代；机器重启换 epoch，避免和旧节点撞 ID。
    #[serde(default)]
    pub kernel_epoch: u16,
    /// 远程端点；`http` 只允许 loopback，远程必须 `https`。
    pub endpoint: RemoteEndpoint,
    /// 该机器允许承载的 agent 总数。
    #[serde(default = "default_machine_agents")]
    pub max_agents: usize,
}

/// 一台机器的分配结果；不包含 token。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MachinePlan {
    pub machine_id: u16,
    pub kernel_epoch: u16,
    pub endpoint: String,
    /// 本次新分配的 agent 数。
    pub count: usize,
    /// 本次分配的第一个 `local_seq`；没有新分配时是下一个可用序号。
    pub start_seq: u64,
    /// 已分配（含本次）的 agent 数。
    pub allocated: usize,
    pub max_agents: usize,
    /// 分配后剩余容量。
    pub available: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AgentFleetError {
    #[error("machine list is empty")]
    EmptyMachines,
    #[error("duplicate machine id {machine_id}")]
    DuplicateMachine { machine_id: u16 },
    #[error("machine {machine_id} has zero max_agents")]
    ZeroCapacity { machine_id: u16 },
    #[error("machine {machine_id} endpoint is invalid: {reason}")]
    InvalidEndpoint { machine_id: u16, reason: String },
    #[error("requested {requested} agents, only {available} capacity available")]
    NotEnoughCapacity { requested: usize, available: usize },
    #[error("requested count must be positive")]
    ZeroCount,
    #[error("machine {machine_id} is unknown")]
    UnknownMachine { machine_id: u16 },
    #[error(
        "machine {machine_id} already has {allocated} allocated agents, exceeding max_agents {max_agents}"
    )]
    ExistingRecordsOverCapacity {
        machine_id: u16,
        allocated: usize,
        max_agents: usize,
    },
    #[error("machine {machine_id} exhausted its 32-bit local sequence")]
    SequenceExhausted { machine_id: u16 },
    #[error("release {count} exceeds allocated {allocated} on machine {machine_id}")]
    ReleaseOverflow {
        machine_id: u16,
        count: usize,
        allocated: usize,
    },
}

#[derive(Debug, Clone)]
struct MachineSlot {
    machine: RemoteMachine,
    allocated: usize,
    /// 下一个可用的 `local_seq`；和 `allocated` 分开，释放容量不会让已用编号回退。
    next_seq: u64,
}

impl MachineSlot {
    fn available(&self) -> usize {
        self.machine.max_agents.saturating_sub(self.allocated)
    }

    fn plan(&self, count: usize, start_seq: u64) -> MachinePlan {
        MachinePlan {
            machine_id: self.machine.machine_id,
            kernel_epoch: self.machine.kernel_epoch,
            endpoint: redact_endpoint_url(&self.machine.endpoint.url),
            count,
            start_seq,
            allocated: self.allocated,
            max_agents: self.machine.max_agents,
            available: self.available(),
        }
    }
}

/// 计划里只保留 scheme + host/path；userinfo（可能是账号密码）全部丢掉。
fn redact_endpoint_url(url: &str) -> String {
    let trimmed = url.trim();
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return trimmed.to_owned();
    };
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let Some(at) = rest[..authority_end].rfind('@') else {
        return trimmed.to_owned();
    };
    format!("{scheme}://{}", &rest[at + 1..])
}

/// 远程机目录：容量准入 + 按剩余容量均分。
#[derive(Debug, Clone)]
pub struct MachineDirectory {
    slots: Vec<MachineSlot>,
}

impl MachineDirectory {
    /// 建目录并校验：非空、机器号唯一、容量大于 0、端点通过 `RemoteEndpoint::validate`。
    pub fn new(machines: Vec<RemoteMachine>) -> Result<Self, AgentFleetError> {
        if machines.is_empty() {
            return Err(AgentFleetError::EmptyMachines);
        }
        let mut seen = BTreeSet::new();
        for machine in &machines {
            if !seen.insert(machine.machine_id) {
                return Err(AgentFleetError::DuplicateMachine {
                    machine_id: machine.machine_id,
                });
            }
            if machine.max_agents == 0 {
                return Err(AgentFleetError::ZeroCapacity {
                    machine_id: machine.machine_id,
                });
            }
            machine
                .endpoint
                .validate()
                .map_err(|error| AgentFleetError::InvalidEndpoint {
                    machine_id: machine.machine_id,
                    reason: error.to_string(),
                })?;
        }
        Ok(Self {
            slots: machines
                .into_iter()
                .map(|machine| MachineSlot {
                    machine,
                    allocated: 0,
                    next_seq: 1,
                })
                .collect(),
        })
    }

    pub fn total_capacity(&self) -> usize {
        self.slots.iter().map(|slot| slot.machine.max_agents).sum()
    }

    pub fn total_allocated(&self) -> usize {
        self.slots.iter().map(|slot| slot.allocated).sum()
    }

    pub fn available(&self) -> usize {
        self.slots.iter().map(MachineSlot::available).sum()
    }

    /// 按剩余容量均分；总容量不足时整批拒绝，不产生部分分配。
    ///
    /// `local_seq` 只增不减：`release` 归还容量后，下一次计划仍从上次用过的
    /// 序号之后继续，避免重跑同一台机器时复用旧身份。
    pub fn plan(&mut self, count: usize) -> Result<Vec<MachinePlan>, AgentFleetError> {
        if count == 0 {
            return Err(AgentFleetError::ZeroCount);
        }
        let available = self.available();
        if count > available {
            return Err(AgentFleetError::NotEnoughCapacity {
                requested: count,
                available,
            });
        }

        let before_seq: Vec<u64> = self.slots.iter().map(|slot| slot.next_seq).collect();
        // 先算分配方案，校验完 32 位序号空间后再一次性提交，避免中途失败留下半份状态。
        let mut takes = vec![0usize; self.slots.len()];
        let mut remaining = count;
        while remaining > 0 {
            let candidates: Vec<usize> = (0..self.slots.len())
                .filter(|index| self.slots[*index].available().saturating_sub(takes[*index]) > 0)
                .collect();
            if candidates.is_empty() {
                // 前面的容量检查已经保证不会走到这里；保留 fail closed。
                return Err(AgentFleetError::NotEnoughCapacity {
                    requested: count,
                    available: self.available(),
                });
            }
            let share = remaining.div_ceil(candidates.len());
            for index in candidates {
                if remaining == 0 {
                    break;
                }
                let slot_available = self.slots[index].available().saturating_sub(takes[index]);
                let take = share.min(slot_available).min(remaining);
                takes[index] += take;
                remaining -= take;
            }
        }

        for (index, take) in takes.iter().enumerate() {
            if *take == 0 {
                continue;
            }
            let last = before_seq[index].saturating_add(*take as u64 - 1);
            if last > u32::MAX as u64 {
                return Err(AgentFleetError::SequenceExhausted {
                    machine_id: self.slots[index].machine.machine_id,
                });
            }
        }
        for (index, take) in takes.iter().enumerate() {
            if *take == 0 {
                continue;
            }
            let slot = &mut self.slots[index];
            slot.allocated += *take;
            slot.next_seq += *take as u64;
        }

        Ok(self
            .slots
            .iter()
            .enumerate()
            .map(|(index, slot)| slot.plan(takes[index], before_seq[index]))
            .filter(|plan| plan.count > 0)
            .collect())
    }

    /// 把一台机器的已用容量和下一个序号接到远端快照上。
    ///
    /// `allocated` 是该机当前仍占容量的 agent 数（通常只算 `running`；终态记录
    /// 不占活跃容量，但仍占 `local_seq`）；`next_seq` 是目标 epoch 下已用的最大
    /// `local_seq + 1`。重复调用是覆盖写，只应在计划前做一次。
    pub fn seed_usage(
        &mut self,
        machine_id: u16,
        allocated: usize,
        next_seq: u64,
    ) -> Result<(), AgentFleetError> {
        let slot = self
            .slots
            .iter_mut()
            .find(|slot| slot.machine.machine_id == machine_id)
            .ok_or(AgentFleetError::UnknownMachine { machine_id })?;
        if allocated > slot.machine.max_agents {
            return Err(AgentFleetError::ExistingRecordsOverCapacity {
                machine_id,
                allocated,
                max_agents: slot.machine.max_agents,
            });
        }
        slot.allocated = allocated;
        slot.next_seq = next_seq.max(1);
        Ok(())
    }

    /// 远程任务完成后归还容量；超过已分配数直接拒绝。
    pub fn release(&mut self, machine_id: u16, count: usize) -> Result<(), AgentFleetError> {
        let slot = self
            .slots
            .iter_mut()
            .find(|slot| slot.machine.machine_id == machine_id)
            .ok_or(AgentFleetError::UnknownMachine { machine_id })?;
        if count > slot.allocated {
            return Err(AgentFleetError::ReleaseOverflow {
                machine_id,
                count,
                allocated: slot.allocated,
            });
        }
        slot.allocated -= count;
        Ok(())
    }

    /// 当前快照；`count` 是已分配数，便于 UI 显示负载。
    pub fn snapshot(&self) -> Vec<MachinePlan> {
        self.slots
            .iter()
            .map(|slot| slot.plan(0, slot.next_seq))
            .collect()
    }

    pub fn endpoint(&self, machine_id: u16) -> Option<&RemoteEndpoint> {
        self.slots
            .iter()
            .find(|slot| slot.machine.machine_id == machine_id)
            .map(|slot| &slot.machine.endpoint)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(machine_id: u16, max_agents: usize) -> RemoteMachine {
        RemoteMachine {
            machine_id,
            kernel_epoch: 0,
            endpoint: RemoteEndpoint {
                url: format!("http://127.0.0.1:{}", 9000 + machine_id),
                auth_token: None,
                timeout_secs: 30,
            },
            max_agents,
        }
    }

    #[test]
    fn plan_splits_across_machines_without_exceeding_capacity() {
        let mut directory =
            MachineDirectory::new(vec![machine(1, 600), machine(2, 300), machine(3, 100)]).unwrap();
        let plans = directory.plan(1000).unwrap();
        assert_eq!(plans.iter().map(|plan| plan.count).sum::<usize>(), 1000);
        assert_eq!(plans.len(), 3);
        assert!(plans.iter().all(|plan| plan.count <= plan.max_agents));
        assert_eq!(directory.total_allocated(), 1000);
        assert_eq!(directory.available(), 0);
    }

    #[test]
    fn over_capacity_and_zero_count_fail_without_mutation() {
        let mut directory = MachineDirectory::new(vec![machine(1, 10)]).unwrap();
        let error = directory.plan(11).unwrap_err();
        assert!(matches!(
            error,
            AgentFleetError::NotEnoughCapacity {
                requested: 11,
                available: 10
            }
        ));
        assert_eq!(directory.total_allocated(), 0);
        assert!(matches!(
            directory.plan(0).unwrap_err(),
            AgentFleetError::ZeroCount
        ));
    }

    #[test]
    fn release_returns_capacity_and_rejects_overflow() {
        let mut directory = MachineDirectory::new(vec![machine(1, 10)]).unwrap();
        directory.plan(7).unwrap();
        directory.release(1, 3).unwrap();
        assert_eq!(directory.available(), 6);
        let error = directory.release(1, 7).unwrap_err();
        assert!(matches!(
            error,
            AgentFleetError::ReleaseOverflow {
                machine_id: 1,
                count: 7,
                allocated: 4
            }
        ));
        assert!(matches!(
            directory.release(9, 1).unwrap_err(),
            AgentFleetError::UnknownMachine { machine_id: 9 }
        ));
    }

    #[test]
    fn released_capacity_does_not_reuse_sequences() {
        let mut directory = MachineDirectory::new(vec![machine(1, 10)]).unwrap();
        let first = directory.plan(2).unwrap();
        assert_eq!(first[0].start_seq, 1);
        assert_eq!(first[0].count, 2);
        directory.release(1, 2).unwrap();
        let second = directory.plan(2).unwrap();
        assert_eq!(second[0].start_seq, 3);
        assert_eq!(directory.snapshot()[0].start_seq, 5);
    }

    #[test]
    fn seed_usage_starts_after_existing_remote_records() {
        let mut directory = MachineDirectory::new(vec![machine(1, 10), machine(2, 10)]).unwrap();
        directory.seed_usage(1, 3, 8).unwrap();
        directory.seed_usage(2, 0, 1).unwrap();
        let plans = directory.plan(2).unwrap();
        assert_eq!(plans.len(), 2);
        let first = plans.iter().find(|plan| plan.machine_id == 1).unwrap();
        assert_eq!(first.start_seq, 8);
        assert_eq!(first.count, 1);
        let second = plans.iter().find(|plan| plan.machine_id == 2).unwrap();
        assert_eq!(second.start_seq, 1);
        assert_eq!(directory.total_allocated(), 5);
    }

    #[test]
    fn seed_usage_rejects_over_capacity_and_unknown_machine() {
        let mut directory = MachineDirectory::new(vec![machine(1, 2)]).unwrap();
        let error = directory.seed_usage(1, 3, 4).unwrap_err();
        assert!(matches!(
            error,
            AgentFleetError::ExistingRecordsOverCapacity {
                machine_id: 1,
                allocated: 3,
                max_agents: 2
            }
        ));
        assert!(matches!(
            directory.seed_usage(9, 0, 1).unwrap_err(),
            AgentFleetError::UnknownMachine { machine_id: 9 }
        ));
    }

    #[test]
    fn duplicate_and_invalid_machines_are_rejected() {
        assert!(matches!(
            MachineDirectory::new(vec![machine(1, 10), machine(1, 10)]).unwrap_err(),
            AgentFleetError::DuplicateMachine { machine_id: 1 }
        ));
        let mut bad = machine(2, 10);
        bad.endpoint.url = "http://example.com:9000".into();
        assert!(matches!(
            MachineDirectory::new(vec![bad]).unwrap_err(),
            AgentFleetError::InvalidEndpoint { machine_id: 2, .. }
        ));
    }

    #[test]
    fn plan_redacts_userinfo_from_endpoint_url() {
        let mut machine = machine(1, 10);
        machine.endpoint.url = "http://user:secret@127.0.0.1:9001/api".into();
        let mut directory = MachineDirectory::new(vec![machine]).unwrap();
        let plans = directory.plan(1).unwrap();
        assert_eq!(plans[0].endpoint, "http://127.0.0.1:9001/api");
    }

    #[test]
    fn snapshot_and_endpoint_lookup() {
        let directory = MachineDirectory::new(vec![machine(1, 10)]).unwrap();
        let snapshot = directory.snapshot();
        assert_eq!(snapshot[0].count, 0);
        assert_eq!(snapshot[0].available, 10);
        assert_eq!(
            directory.endpoint(1).map(|endpoint| endpoint.url.as_str()),
            Some("http://127.0.0.1:9001")
        );
        assert!(directory.endpoint(2).is_none());
    }
}
