#![allow(dead_code)]

use std::collections::BTreeMap;

use trit_orch::{
    Attempt, Dependency, EffectSpec, EvidenceSpec, Ledger, Limits, Observation, Phase, Reconcile,
    Resources, Snapshot, Task, TaskSpec, Ternary, TraceStep,
};

fn ready_observation(spec: &TaskSpec) -> (String, Observation) {
    (
        spec.task.id.clone(),
        Observation {
            authorization: Ternary::True,
            freshness: Ternary::True,
            ..Observation::default()
        },
    )
}

pub fn confirm(ledger: &mut Ledger, operation: &str) {
    let attempt = ledger.prepare("t", 0, operation, 1).unwrap();
    ledger.mark_sending(&attempt, 1).unwrap();
    ledger.mark_unknown(&attempt, attempt.fence).unwrap();
    ledger
        .reconcile(&attempt, attempt.fence, Reconcile::Present)
        .unwrap();
}

pub fn refute(ledger: &mut Ledger, operation: &str) {
    let attempt = ledger.prepare("t", 0, operation, 1).unwrap();
    ledger.mark_sending(&attempt, 1).unwrap();
    ledger.mark_unknown(&attempt, attempt.fence).unwrap();
    ledger
        .reconcile(&attempt, attempt.fence, Reconcile::Absent)
        .unwrap();
}

pub fn trace_step(ids: &[&str], in_doubt: &[&str]) -> TraceStep {
    let tasks: Vec<TaskSpec> = ids.iter().map(|id| task_duration(id, 1)).collect();
    let mut observations = BTreeMap::new();
    for id in ids {
        let phase = if in_doubt.contains(id) {
            Phase::InFlight
        } else {
            Phase::Pending
        };
        observations.insert(
            (*id).to_string(),
            Observation {
                phase,
                authorization: Ternary::True,
                freshness: Ternary::True,
                ..Observation::default()
            },
        );
    }
    let mut ledger = Ledger::new();
    for id in in_doubt {
        let attempt: Attempt = ledger.prepare("t", 0, id, 1).unwrap();
        ledger.mark_sending(&attempt, 1).unwrap();
    }
    TraceStep {
        revision: 1,
        tasks,
        snapshot: Snapshot {
            revision: 1,
            observations,
        },
        limits: Limits {
            workers: 4,
            capacity: Resources::new(4, 4),
            tokens: 10_000,
        },
        ledger,
    }
}

/// 统一构造任务夹具：只把调用方真正关心的字段显式化，其余字段一次写清，
/// 避免每个测试文件各抄一份 `TaskSpec` 初始化。
#[allow(clippy::too_many_arguments)]
pub fn build_task(
    id: &str,
    priority: i32,
    duration: u32,
    deps: Vec<Dependency>,
    effects: Vec<EffectSpec>,
    min_assertions: u32,
    requirements: Resources,
    max_tokens: u64,
    epoch: u64,
) -> TaskSpec {
    TaskSpec {
        task: Task {
            id: id.into(),
            priority,
            duration,
            deps,
        },
        produces: EvidenceSpec {
            min_assertions,
            ..EvidenceSpec::default()
        },
        effects,
        requirements,
        max_tokens,
        epoch,
        ..TaskSpec::default()
    }
}

pub fn limits() -> trit_orch::Limits {
    limits_with(4, Resources::new(100, 100), 10_000)
}

pub fn limits_with(workers: usize, capacity: Resources, tokens: u64) -> trit_orch::Limits {
    trit_orch::Limits {
        workers,
        capacity,
        tokens,
    }
}

pub fn task_default(id: &str) -> TaskSpec {
    build_task(
        id,
        0,
        1,
        Vec::new(),
        Vec::new(),
        0,
        trit_orch::Resources::default(),
        0,
        0,
    )
}

pub fn task_full(id: &str) -> TaskSpec {
    build_task(
        id,
        0,
        1,
        Vec::new(),
        Vec::new(),
        0,
        trit_orch::Resources::new(1, 1),
        100,
        0,
    )
}

pub fn task_effects(id: &str, effects: Vec<EffectSpec>) -> TaskSpec {
    build_task(
        id,
        0,
        1,
        Vec::new(),
        effects,
        0,
        trit_orch::Resources::new(1, 1),
        100,
        0,
    )
}

pub fn task_effects_assertions(
    id: &str,
    effects: Vec<EffectSpec>,
    min_assertions: u32,
) -> TaskSpec {
    build_task(
        id,
        0,
        1,
        Vec::new(),
        effects,
        min_assertions,
        trit_orch::Resources::default(),
        0,
        0,
    )
}

pub fn task_deps(id: &str, deps: Vec<Dependency>) -> TaskSpec {
    build_task(
        id,
        0,
        1,
        deps,
        Vec::new(),
        0,
        trit_orch::Resources::new(1, 1),
        100,
        0,
    )
}

pub fn task_priority_deps(id: &str, priority: i32, deps: Vec<Dependency>) -> TaskSpec {
    build_task(
        id,
        priority,
        1,
        deps,
        Vec::new(),
        0,
        trit_orch::Resources::new(1, 1),
        100,
        0,
    )
}

pub fn task_tokens(id: &str, max_tokens: u64) -> TaskSpec {
    build_task(
        id,
        0,
        1,
        Vec::new(),
        Vec::new(),
        0,
        trit_orch::Resources::new(1, 1),
        max_tokens,
        0,
    )
}

pub fn task_priority_tokens(id: &str, priority: i32, max_tokens: u64) -> TaskSpec {
    build_task(
        id,
        priority,
        1,
        Vec::new(),
        Vec::new(),
        0,
        trit_orch::Resources::new(1, 1),
        max_tokens,
        0,
    )
}

pub fn task_duration(id: &str, duration: u32) -> TaskSpec {
    build_task(
        id,
        0,
        duration,
        Vec::new(),
        Vec::new(),
        0,
        trit_orch::Resources::new(1, 1),
        100,
        0,
    )
}

pub fn task_epoch(id: &str, epoch: u64) -> TaskSpec {
    build_task(
        id,
        0,
        1,
        Vec::new(),
        Vec::new(),
        0,
        trit_orch::Resources::default(),
        0,
        epoch,
    )
}

pub fn task_spec_deps(id: &str, deps: Vec<Dependency>) -> TaskSpec {
    build_task(
        id,
        0,
        1,
        deps,
        Vec::new(),
        0,
        trit_orch::Resources::default(),
        0,
        0,
    )
}

pub fn task_operation(id: &str, operation: Option<&str>) -> TaskSpec {
    build_task(
        id,
        0,
        1,
        Vec::new(),
        operation.map(EffectSpec::new).into_iter().collect(),
        0,
        trit_orch::Resources::new(1, 1),
        100,
        0,
    )
}

pub fn task_duration_operation(id: &str, duration: u32, operation: &str) -> TaskSpec {
    build_task(
        id,
        0,
        duration,
        Vec::new(),
        vec![EffectSpec::new(operation)],
        0,
        trit_orch::Resources::new(1, 1),
        100,
        0,
    )
}

/// 所有任务都处于默认的「已授权、证据新鲜」状态，仅用于选择/排序类夹具。
pub fn snapshot(tasks: &[TaskSpec], revision: u64) -> Snapshot {
    Snapshot {
        revision,
        observations: tasks.iter().map(ready_observation).collect(),
    }
}

pub fn snapshot_rev1(tasks: &[TaskSpec]) -> Snapshot {
    snapshot(tasks, 1)
}

pub fn snapshot_rev7(tasks: &[TaskSpec]) -> Snapshot {
    snapshot(tasks, 7)
}

/// 与 [`snapshot`] 相同，但把任务显式标回 `Pending`；反事实/回放夹具用这条。
fn pending_observation(task: &TaskSpec) -> (String, Observation) {
    (
        task.task.id.clone(),
        Observation {
            phase: Phase::Pending,
            authorization: Ternary::True,
            freshness: Ternary::True,
            ..Observation::default()
        },
    )
}

pub fn snapshot_pending(revision: u64, tasks: &[TaskSpec]) -> Snapshot {
    let observations = tasks
        .iter()
        .map(pending_observation)
        .collect::<BTreeMap<_, _>>();
    Snapshot {
        revision,
        observations,
    }
}
