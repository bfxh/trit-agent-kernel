//! 三值依赖图的公共预检：命名唯一性、未知依赖、延迟传播与拓扑序。
//!
//! 静态调度、可恢复执行、线程化执行和 runtime 都走这一份；后续各执行器只保留
//! 与自身语义相关的容量检查与队列逻辑。

use std::collections::{BTreeMap, VecDeque};

use trit_core::value::Ternary;

use std::sync::{Arc, Condvar, Mutex};

use crate::{CancelToken, DeferReason, Dependency, MAX_TASKS, Resources, ScheduleError};

pub(crate) struct PreparedGraph {
    pub(crate) ids: Vec<String>,
    pub(crate) true_deps: Vec<Vec<usize>>,
    pub(crate) dependents: Vec<Vec<usize>>,
    pub(crate) deferred: Vec<Option<DeferReason>>,
    pub(crate) active_count: usize,
    pub(crate) topological: Vec<usize>,
    pub(crate) run_indegree: Vec<usize>,
}

pub(crate) fn prepare_graph(
    ids: &[String],
    deps: &[Vec<Dependency>],
) -> Result<PreparedGraph, ScheduleError> {
    if ids.len() > MAX_TASKS {
        return Err(ScheduleError::TooManyTasks(ids.len()));
    }
    let n = ids.len();
    let mut index: BTreeMap<&str, usize> = BTreeMap::new();
    for (position, id) in ids.iter().enumerate() {
        if index.insert(id.as_str(), position).is_some() {
            return Err(ScheduleError::DuplicateTask(id.clone()));
        }
    }

    let mut true_deps: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut direct_unknown: Vec<Option<String>> = vec![None; n];
    for (position, deps) in deps.iter().enumerate() {
        for dependency in deps {
            let Some(&predecessor) = index.get(dependency.task.as_str()) else {
                return Err(ScheduleError::UnknownDependency {
                    task: ids[position].clone(),
                    dependency: dependency.task.clone(),
                });
            };
            match dependency.required {
                Ternary::True => true_deps[position].push(predecessor),
                Ternary::Unknown => {
                    if direct_unknown[position].is_none() {
                        direct_unknown[position] = Some(dependency.task.clone());
                    }
                }
                Ternary::False => {}
            }
        }
    }

    let deferred = crate::propagate_unknown_deferrals(&true_deps, direct_unknown, |position| {
        ids[position].clone()
    });
    let active_count = deferred.iter().filter(|reason| reason.is_none()).count();

    let mut indegree = vec![0usize; n];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
    for position in 0..n {
        if deferred[position].is_some() {
            continue;
        }
        for &predecessor in &true_deps[position] {
            if deferred[predecessor].is_none() {
                indegree[position] += 1;
                dependents[predecessor].push(position);
            }
        }
    }
    let mut queue: VecDeque<usize> = (0..n)
        .filter(|&position| deferred[position].is_none() && indegree[position] == 0)
        .collect();
    let mut topological = Vec::with_capacity(active_count);
    while let Some(position) = queue.pop_front() {
        topological.push(position);
        for &next in &dependents[position] {
            indegree[next] -= 1;
            if indegree[next] == 0 {
                queue.push_back(next);
            }
        }
    }
    if topological.len() != active_count {
        let mut visited = vec![false; n];
        for &position in &topological {
            visited[position] = true;
        }
        let mut remaining: Vec<&str> = (0..n)
            .filter(|&position| deferred[position].is_none() && !visited[position])
            .map(|position| ids[position].as_str())
            .collect();
        remaining.sort_unstable();
        return Err(ScheduleError::Cycle(remaining.join(", ")));
    }

    let mut run_indegree = vec![0usize; ids.len()];
    for position in 0..ids.len() {
        if deferred[position].is_some() {
            continue;
        }
        for &predecessor in &true_deps[position] {
            if deferred[predecessor].is_none() {
                run_indegree[position] += 1;
            }
        }
    }

    Ok(PreparedGraph {
        ids: ids.to_vec(),
        true_deps,
        dependents,
        deferred,
        active_count,
        topological,
        run_indegree,
    })
}

/// 在作用域内启动固定数量的 worker；两个 runtime 共用同一套生命周期。
pub(crate) fn spawn_workers<S: Send + 'static>(
    shared: &Arc<(Mutex<S>, Condvar)>,
    effective_workers: usize,
    cancel: &CancelToken,
    worker: fn(Arc<(Mutex<S>, Condvar)>, CancelToken),
) {
    std::thread::scope(|scope| {
        for _ in 0..effective_workers {
            let shared = Arc::clone(shared);
            let cancel = cancel.clone();
            scope.spawn(move || worker(shared, cancel));
        }
    });
}

/// 可恢复执行器共用的前置检查和图准备。
pub(crate) fn prepare_resumable(
    specs: &[crate::ResumableSpec],
    workers: usize,
    capacity: Option<Resources>,
) -> Result<PreparedGraph, crate::ResumableError> {
    if workers == 0 {
        return Err(ScheduleError::NoWorkers.into());
    }
    if specs.len() > MAX_TASKS {
        return Err(ScheduleError::TooManyTasks(specs.len()).into());
    }
    let ids: Vec<String> = specs.iter().map(|spec| spec.id.clone()).collect();
    let deps: Vec<Vec<Dependency>> = specs.iter().map(|spec| spec.deps.clone()).collect();
    let requirements: Vec<Resources> = specs.iter().map(|spec| spec.requirements).collect();
    prepare_with_capacity(
        &ids,
        &deps,
        &requirements,
        capacity,
        |position, requirements| crate::ResumableError::Unschedulable {
            task: specs[position].id.clone(),
            requirements,
            capacity: capacity.expect("仅在有容量时构造 Unschedulable"),
        },
    )
}

/// 先做图预检，再按容量拒绝单个任务都放不下的输入。
///
/// 错误类型由调用方通过 `unschedulable` 构造，避免每个执行器复制同一段
/// 「遍历延迟表 + `fits_in` + 报 Unschedulable」的样板。
pub(crate) fn prepare_with_capacity<E, F>(
    ids: &[String],
    deps: &[Vec<Dependency>],
    requirements: &[Resources],
    capacity: Option<Resources>,
    unschedulable: F,
) -> Result<PreparedGraph, E>
where
    E: From<ScheduleError>,
    F: FnOnce(usize, Resources) -> E,
{
    let graph = prepare_graph(ids, deps)?;
    if let Some(capacity) = capacity {
        for position in 0..ids.len() {
            if graph.deferred[position].is_some() {
                continue;
            }
            if !requirements[position].fits_in(capacity, Resources::default()) {
                return Err(unschedulable(position, requirements[position]));
            }
        }
    }
    Ok(graph)
}
