use std::collections::{BTreeSet, BinaryHeap};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex};

use crate::{DeferredTask, MAX_TASKS, MAX_WORKERS, ScheduleError};

use super::types::{
    CancelToken, Job, Resources, RuntimeConfig, RuntimeError, RuntimeMetrics, RuntimeReport,
    RuntimeTask, TaskFailure,
};

struct Shared {
    jobs: Vec<Option<Job>>,
    ready: BinaryHeap<(i32, String, usize)>,
    dependents: Vec<Vec<usize>>,
    indegree: Vec<usize>,
    running: usize,
    started: usize,
    stop: bool,
    completed: BTreeSet<String>,
    cancelled: BTreeSet<String>,
    failed: Option<TaskFailure>,
    ids: Vec<String>,
    priorities: Vec<i32>,
    requirements: Vec<Resources>,
    used: Resources,
    capacity: Option<Resources>,
    peak: Resources,
    deferred: Vec<DeferredTask>,
}

impl Shared {
    fn cancel_pending(&mut self) {
        while let Some((_, id, _)) = self.ready.pop() {
            self.cancelled.insert(id);
        }
    }
}

/// 按依赖执行任务，使用 `workers` 个 worker。
///
/// `Unknown` 依赖对应的任务不会执行，并沿必需依赖传播；`False` 可选依赖忽略。
/// 失败或取消后不再启动新任务；已经运行的任务需自行响应取消令牌。
pub fn run(
    tasks: Vec<RuntimeTask>,
    workers: usize,
    cancel: CancelToken,
) -> Result<RuntimeReport, RuntimeError> {
    run_with_config(tasks, RuntimeConfig::new(workers), cancel)
}

/// 带资源配置的 runtime。
///
/// 配额是**严格优先级准入**：队首任务放不下时等待，不为了塞进低优先任务而跳过它；
/// 运行中的任务不会被抢占。
pub fn run_with_config(
    tasks: Vec<RuntimeTask>,
    config: RuntimeConfig,
    cancel: CancelToken,
) -> Result<RuntimeReport, RuntimeError> {
    let workers = config.workers;
    let capacity = config.capacity;
    if workers == 0 {
        return Err(ScheduleError::NoWorkers.into());
    }
    // 上限防止 `--workers 100000` 直接 spawn 出同样多的线程。
    let workers = workers.min(MAX_WORKERS);
    if tasks.len() > MAX_TASKS {
        return Err(ScheduleError::TooManyTasks(tasks.len()).into());
    }
    let n = tasks.len();
    let ids: Vec<String> = tasks.iter().map(|task| task.id.clone()).collect();
    let deps: Vec<Vec<crate::Dependency>> = tasks.iter().map(|task| task.deps.clone()).collect();
    let requirements: Vec<Resources> = tasks.iter().map(|task| task.requirements).collect();
    let graph = crate::graph::prepare_with_capacity(
        &ids,
        &deps,
        &requirements,
        capacity,
        |position, requirements| RuntimeError::Unschedulable {
            task: tasks[position].id.clone(),
            requirements,
            capacity: capacity.expect("仅在有容量时构造 Unschedulable"),
        },
    )?;
    let crate::graph::PreparedGraph {
        dependents,
        deferred,
        active_count,
        run_indegree,
        ..
    } = graph;
    let ready: BinaryHeap<(i32, String, usize)> = (0..n)
        .filter(|&position| deferred[position].is_none() && run_indegree[position] == 0)
        .map(|position| {
            (
                tasks[position].priority,
                tasks[position].id.clone(),
                position,
            )
        })
        .collect();
    let priorities: Vec<i32> = tasks.iter().map(|task| task.priority).collect();
    let jobs: Vec<Option<Job>> = tasks.into_iter().map(|task| Some(task.run)).collect();
    let deferred_out: Vec<DeferredTask> = deferred
        .iter()
        .enumerate()
        .filter_map(|(position, reason)| {
            reason.clone().map(|reason| DeferredTask {
                id: ids[position].clone(),
                reason,
            })
        })
        .collect();

    if active_count == 0 {
        let deferred_count = deferred_out.len();
        return Ok(RuntimeReport {
            workers,
            completed: Vec::new(),
            failed: None,
            cancelled: Vec::new(),
            deferred: deferred_out,
            peak_usage: Resources::default(),
            metrics: RuntimeMetrics {
                started: 0,
                completed: 0,
                failed: 0,
                cancelled: 0,
                deferred: deferred_count,
                preemptions: 0,
                steps: 0,
                peak_usage: Resources::default(),
            },
        });
    }

    let shared = Arc::new((
        Mutex::new(Shared {
            jobs,
            ready,
            dependents,
            // 上面的 `indegree` 已被 Kahn 归零；runtime 需要一份独立的剩余依赖计数。
            indegree: run_indegree,
            running: 0,
            started: 0,
            stop: false,
            completed: BTreeSet::new(),
            cancelled: BTreeSet::new(),
            failed: None,
            ids,
            priorities,
            requirements,
            used: Resources::default(),
            capacity,
            peak: Resources::default(),
            deferred: deferred_out,
        }),
        Condvar::new(),
    ));
    let effective_workers = workers.min(active_count);
    crate::graph::spawn_workers(&shared, effective_workers, &cancel, worker);

    let mut state = shared
        .0
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let deferred_ids: BTreeSet<String> =
        state.deferred.iter().map(|task| task.id.clone()).collect();
    let leftover: Vec<String> = state
        .jobs
        .iter()
        .enumerate()
        .filter_map(|(position, job)| job.as_ref().map(|_| state.ids[position].clone()))
        .filter(|id| !deferred_ids.contains(id))
        .collect();
    for id in leftover {
        state.cancelled.insert(id);
    }
    let metrics = RuntimeMetrics {
        started: state.started,
        completed: state.completed.len(),
        failed: usize::from(state.failed.is_some()),
        cancelled: state.cancelled.len(),
        deferred: state.deferred.len(),
        preemptions: 0,
        steps: state.started as u64,
        peak_usage: state.peak,
    };
    Ok(RuntimeReport {
        workers,
        completed: state.completed.iter().cloned().collect(),
        failed: state.failed.clone(),
        cancelled: state.cancelled.iter().cloned().collect(),
        deferred: state.deferred.clone(),
        peak_usage: state.peak,
        metrics,
    })
}

fn worker(shared: Arc<(Mutex<Shared>, Condvar)>, cancel: CancelToken) {
    let (lock, ready_cv) = &*shared;
    let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    loop {
        if cancel.is_cancelled() && !state.stop {
            state.stop = true;
            state.cancel_pending();
        }
        let fits = state.ready.peek().is_some_and(|(_, _, position)| {
            state
                .capacity
                .is_none_or(|capacity| state.requirements[*position].fits_in(capacity, state.used))
        });
        if fits {
            let Some((_priority, id, position)) = state.ready.pop() else {
                continue;
            };
            if state.stop {
                state.cancelled.insert(id);
                continue;
            }
            let Some(run) = state.jobs[position].take() else {
                continue;
            };
            // 复审 H05：`capacity = None` 时不做单任务预检，两个 u32::MAX 需求并发
            // 累计仍会溢出——不能用 `expect`（worker panic 毒化锁后其余 worker
            // 无法可靠收尾）。溢出按任务失败处理：停止本轮并通知所有 worker。
            let requirements = state.requirements[position];
            let Some(new_used) = state.used.checked_add(requirements) else {
                state.failed = Some(TaskFailure {
                    task: id,
                    message: "资源累计溢出".to_string(),
                });
                state.stop = true;
                state.cancel_pending();
                ready_cv.notify_all();
                continue;
            };
            state.running += 1;
            state.started += 1;
            state.used = new_used;
            state.peak = state.peak.max(state.used);
            drop(state);

            let result = catch_unwind(AssertUnwindSafe(|| run(&cancel)))
                .unwrap_or_else(|_| Err("任务 panic".to_string()));

            state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            state.running -= 1;
            state.used = state.used.release(state.requirements[position]);
            match result {
                Ok(()) => {
                    state.completed.insert(id);
                    if !state.stop {
                        let nexts = state.dependents[position].clone();
                        for next in nexts {
                            state.indegree[next] -= 1;
                            if state.indegree[next] == 0 {
                                let task_id = state.ids[next].clone();
                                let priority = state.priorities[next];
                                state.ready.push((priority, task_id, next));
                            }
                        }
                    }
                }
                Err(message) => {
                    // 只记第一次失败：并发下多个任务同时失败时，报告里的失败任务
                    // 取决于线程调度顺序，同一份输入两次跑出来的报告不一样。
                    if state.failed.is_none() {
                        state.failed = Some(TaskFailure { task: id, message });
                    }
                    state.stop = true;
                    state.cancel_pending();
                }
            }
            ready_cv.notify_all();
            continue;
        }
        if state.stop || state.running == 0 {
            return;
        }
        state = ready_cv
            .wait(state)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
}
