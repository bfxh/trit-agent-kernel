use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::{
    ClaimSet, Error, Ledger, Limits, MAX_TASKS, Observation, Phase, PlanPatch, Selection,
    SelectionPressure, Snapshot, TaskSpec, Ternary, selection,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    revision: u64,
    tasks: Vec<TaskSpec>,
    predecessors: Vec<Vec<usize>>,
    order: Vec<usize>,
}

impl Plan {
    pub fn new(revision: u64, mut tasks: Vec<TaskSpec>) -> Result<Self, Error> {
        if tasks.len() > MAX_TASKS {
            return Err(Error::TooManyTasks {
                count: tasks.len(),
                max: MAX_TASKS,
            });
        }
        tasks.sort_unstable_by(|left, right| left.task.id.cmp(&right.task.id));
        for spec in &mut tasks {
            spec.task
                .deps
                .sort_unstable_by(|left, right| left.task.cmp(&right.task));
        }
        normalize_workspaces(&mut tasks);
        normalize_write_sets(&mut tasks)?;
        let predecessors = validate_graph(&tasks)?;
        validate_write_conflicts(&tasks)?;
        validate_effects(&tasks)?;
        let mut order: Vec<usize> = (0..tasks.len()).collect();
        order.sort_unstable_by(|&left, &right| {
            let left = &tasks[left].task;
            let right = &tasks[right].task;
            (right.priority, right.duration, &right.id).cmp(&(
                left.priority,
                left.duration,
                &left.id,
            ))
        });
        Ok(Self {
            revision,
            tasks,
            predecessors,
            order,
        })
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// 按 ID 升序的任务定义（构造器已排好序）。
    pub fn tasks(&self) -> &[TaskSpec] {
        &self.tasks
    }

    /// 按 ID 取任务定义。
    pub fn task(&self, id: &str) -> Option<&TaskSpec> {
        self.tasks
            .binary_search_by(|spec| spec.task.id.as_str().cmp(id))
            .ok()
            .map(|position| &self.tasks[position])
    }

    /// 上下文 basis 变化时整体推进任务 epoch；旧观察与旧效果随之作废。
    pub fn rebase_epoch(&self) -> Result<Self, Error> {
        let mut tasks = self.tasks.clone();
        for spec in &mut tasks {
            spec.epoch = spec
                .epoch
                .checked_add(1)
                .ok_or_else(|| Error::EpochOverflow {
                    id: spec.task.id.clone(),
                })?;
        }
        let revision = self
            .revision
            .checked_add(1)
            .ok_or(Error::RevisionOverflow)?;
        Self::new(revision, tasks)
    }

    /// 找出声明为 `task` 生产证据的全部任务（原生 `resolves` 绑定）。
    pub fn resolvers_of(&self, task: &str) -> Vec<&TaskSpec> {
        self.tasks
            .iter()
            .filter(|spec| spec.resolves.iter().any(|resolved| resolved == task))
            .collect()
    }

    /// 以 `patch.base_revision` 为基线打补丁，生成 revision+1 的新计划。
    ///
    /// 保护规则：在途任务不能删除，也不能改定义（只允许原样保留）；
    /// 被替换的任务自动 `epoch+1`，旧证据因此失效、可重新派发。
    pub fn patch(&self, patch: &PlanPatch, snapshot: &Snapshot) -> Result<Self, Error> {
        if patch.base_revision != self.revision {
            return Err(Error::StalePatch {
                base: patch.base_revision,
                current: self.revision,
            });
        }
        selection::validate_snapshot(self.revision, &self.tasks, snapshot)?;

        let mut touched: BTreeSet<&str> = BTreeSet::new();
        for id in patch
            .remove
            .iter()
            .map(String::as_str)
            .chain(patch.add.iter().map(|spec| spec.task.id.as_str()))
            .chain(patch.replace.iter().map(|spec| spec.task.id.as_str()))
        {
            if !touched.insert(id) {
                return Err(Error::PatchDuplicate { id: id.to_owned() });
            }
        }
        for id in &patch.remove {
            self.lookup(id)?;
            if is_in_flight(snapshot, id) {
                return Err(Error::ProtectedInFlight { id: id.clone() });
            }
        }
        for spec in &patch.add {
            if self.task(&spec.task.id).is_some() {
                return Err(Error::PatchAddExists {
                    id: spec.task.id.clone(),
                });
            }
        }
        let mut replacements: BTreeMap<&str, u64> = BTreeMap::new();
        for spec in &patch.replace {
            let current = self.lookup(&spec.task.id)?;
            if is_in_flight(snapshot, &spec.task.id) && !same_spec(current, spec) {
                return Err(Error::ProtectedInFlight {
                    id: spec.task.id.clone(),
                });
            }
            let next = if same_spec(current, spec) {
                current.epoch
            } else {
                current
                    .epoch
                    .checked_add(1)
                    .ok_or_else(|| Error::EpochOverflow {
                        id: spec.task.id.clone(),
                    })?
            };
            replacements.insert(current.task.id.as_str(), next);
        }

        let removed: BTreeSet<&str> = patch.remove.iter().map(String::as_str).collect();
        let mut tasks: Vec<TaskSpec> = Vec::with_capacity(self.tasks.len() + patch.add.len());
        for spec in &self.tasks {
            if removed.contains(spec.task.id.as_str()) {
                continue;
            }
            match patch
                .replace
                .iter()
                .find(|candidate| candidate.task.id == spec.task.id)
            {
                Some(replacement) => {
                    let mut next = replacement.clone();
                    next.epoch = replacements[spec.task.id.as_str()];
                    tasks.push(next);
                }
                None => tasks.push(spec.clone()),
            }
        }
        tasks.extend(patch.add.iter().cloned());
        let revision = self
            .revision
            .checked_add(1)
            .ok_or(Error::RevisionOverflow)?;
        Self::new(revision, tasks)
    }

    fn lookup(&self, id: &str) -> Result<&TaskSpec, Error> {
        self.task(id)
            .ok_or_else(|| Error::PatchTargetMissing { id: id.to_owned() })
    }

    pub fn select(&self, snapshot: &Snapshot, limits: &Limits) -> Result<Selection, Error> {
        self.select_internal(
            snapshot,
            limits,
            &Ledger::new(),
            None,
            SelectionPressure::Normal,
        )
    }

    /// 低命中缓存压力下的选批：同一优先级内优先低 token 成本任务。
    pub fn select_with_pressure(
        &self,
        snapshot: &Snapshot,
        limits: &Limits,
        pressure: SelectionPressure,
    ) -> Result<Selection, Error> {
        self.select_internal(snapshot, limits, &Ledger::new(), None, pressure)
    }

    /// 带效果台账选批：在途/未知效果不会进入批次，而是产生对账义务。
    ///
    /// 操作 ID 约定与 [`crate::dispatch_ready`] 一致：单效果任务用任务 ID。
    pub fn select_with_effects(
        &self,
        snapshot: &Snapshot,
        limits: &Limits,
        ledger: &Ledger,
    ) -> Result<Selection, Error> {
        self.select_internal(snapshot, limits, ledger, None, SelectionPressure::Normal)
    }

    pub fn select_with_effects_and_pressure(
        &self,
        snapshot: &Snapshot,
        limits: &Limits,
        ledger: &Ledger,
        pressure: SelectionPressure,
    ) -> Result<Selection, Error> {
        self.select_internal(snapshot, limits, ledger, None, pressure)
    }

    /// 带 claim 门选批：任务必须由当前 owner 完整覆盖其声明路径。
    pub fn select_with_claims(
        &self,
        snapshot: &Snapshot,
        limits: &Limits,
        claims: &ClaimSet<'_>,
    ) -> Result<Selection, Error> {
        self.select_internal(
            snapshot,
            limits,
            &Ledger::new(),
            Some(claims),
            SelectionPressure::Normal,
        )
    }

    /// 同时带效果台账与 claim 门选批。
    pub fn select_with_effects_and_claims(
        &self,
        snapshot: &Snapshot,
        limits: &Limits,
        ledger: &Ledger,
        claims: &ClaimSet<'_>,
    ) -> Result<Selection, Error> {
        self.select_internal(
            snapshot,
            limits,
            ledger,
            Some(claims),
            SelectionPressure::Normal,
        )
    }

    pub fn select_with_effects_and_claims_and_pressure(
        &self,
        snapshot: &Snapshot,
        limits: &Limits,
        ledger: &Ledger,
        claims: &ClaimSet<'_>,
        pressure: SelectionPressure,
    ) -> Result<Selection, Error> {
        self.select_internal(snapshot, limits, ledger, Some(claims), pressure)
    }

    fn select_internal(
        &self,
        snapshot: &Snapshot,
        limits: &Limits,
        ledger: &Ledger,
        claims: Option<&ClaimSet<'_>>,
        pressure: SelectionPressure,
    ) -> Result<Selection, Error> {
        let order = self.order_for(pressure);
        selection::select(
            self.revision,
            &self.tasks,
            &self.predecessors,
            &order,
            snapshot,
            limits,
            ledger,
            claims,
        )
    }

    fn order_for(&self, pressure: SelectionPressure) -> Vec<usize> {
        match pressure {
            SelectionPressure::Normal => self.order.clone(),
            SelectionPressure::LowCacheHit => {
                let mut order: Vec<usize> = (0..self.tasks.len()).collect();
                order.sort_unstable_by(|&left, &right| {
                    let left = &self.tasks[left];
                    let right = &self.tasks[right];
                    right
                        .task
                        .priority
                        .cmp(&left.task.priority)
                        .then_with(|| left.max_tokens.cmp(&right.max_tokens))
                        .then_with(|| left.task.duration.cmp(&right.task.duration))
                        .then_with(|| left.task.id.cmp(&right.task.id))
                });
                order
            }
        }
    }
}

fn is_in_flight(snapshot: &Snapshot, id: &str) -> bool {
    matches!(
        snapshot.observations.get(id),
        Some(Observation {
            phase: Phase::InFlight,
            ..
        })
    )
}

/// 除 epoch 外的完整定义；epoch 由补丁自动递增，不参与“是否改定义”的判断。
///
/// `workspace` / `writes` / `allow_workspace_writes` / `output` 必须参与比较：它们决定
/// 写集冲突判定与工具层 `WriteClaim` 的边界。漏掉的话，in-flight 任务可以被补丁悄悄
/// 放宽写集、换 workspace 或改输出契约，却因为“定义没变”既不触发 `ProtectedInFlight`
/// 也不递增 epoch。
fn same_spec(current: &TaskSpec, replacement: &TaskSpec) -> bool {
    same_definition(&current.task, &replacement.task)
        && current.requirements == replacement.requirements
        && current.max_tokens == replacement.max_tokens
        && current.workspace == replacement.workspace
        && current.writes == replacement.writes
        && current.allow_workspace_writes == replacement.allow_workspace_writes
        && current.output == replacement.output
        && current.resolves == replacement.resolves
        && current.produces == replacement.produces
        && current.effects == replacement.effects
}

fn same_definition(current: &crate::Task, proposed: &crate::Task) -> bool {
    current.id == proposed.id
        && current.duration == proposed.duration
        && current.priority == proposed.priority
        && current.deps == proposed.deps
}

fn task_index(tasks: &[TaskSpec]) -> Result<BTreeMap<&str, usize>, Error> {
    let mut index = BTreeMap::new();
    for (position, spec) in tasks.iter().enumerate() {
        let id = &spec.task.id;
        if id.trim().is_empty() {
            return Err(Error::BlankTaskId { id: id.clone() });
        }
        if index.insert(id.as_str(), position).is_some() {
            return Err(Error::DuplicateTask { id: id.clone() });
        }
    }
    Ok(index)
}

/// 归一化 workspace 标签：去首尾空白，空标签落到默认 workspace。
fn normalize_workspaces(tasks: &mut [TaskSpec]) {
    for spec in tasks {
        let label = spec.workspace_label().to_string();
        spec.workspace = label;
    }
}

/// 归一化任务声明的 write set：统一分隔符、去掉 `.` 段、拒绝绝对路径与 `..`。
fn normalize_write_sets(tasks: &mut [TaskSpec]) -> Result<(), Error> {
    for spec in tasks.iter_mut() {
        let mut normalized = BTreeSet::new();
        for raw in &spec.writes {
            normalized.insert(normalize_write_path(raw, &spec.task.id)?);
        }
        spec.writes = normalized.into_iter().collect();
    }
    Ok(())
}

fn normalize_write_path(raw: &str, task: &str) -> Result<String, Error> {
    let trimmed = raw.trim();
    let reason = if trimmed.is_empty() {
        Some("empty path")
    } else if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        Some("absolute path")
    } else if trimmed.as_bytes().get(1) == Some(&b':') {
        Some("windows drive or alternate stream")
    } else if trimmed.chars().any(|ch| matches!(ch, '*' | '?' | '[')) {
        // 计划层的写冲突只做字面路径/子树比较，不能把 glob 当写集：
        // `**` 会与任意路径重叠，而这里看不到交集。glob 仅保留给 CLI 的
        // `--write-claim`（运行时 WriteClaim 自己编译并匹配）。
        Some("glob pattern is not allowed in TaskSpec.writes")
    } else {
        None
    };
    if let Some(reason) = reason {
        return Err(Error::InvalidWritePath {
            task: task.to_string(),
            path: raw.to_string(),
            reason: reason.to_string(),
        });
    }
    let mut parts = Vec::new();
    for segment in trimmed.split(['/', '\\']) {
        match segment {
            "" | "." => continue,
            ".." => {
                return Err(Error::InvalidWritePath {
                    task: task.to_string(),
                    path: raw.to_string(),
                    reason: "parent traversal".to_string(),
                });
            }
            _ if segment.contains('\0') => {
                return Err(Error::InvalidWritePath {
                    task: task.to_string(),
                    path: raw.to_string(),
                    reason: "NUL byte".to_string(),
                });
            }
            _ => parts.push(segment),
        }
    }
    if parts.is_empty() {
        return Err(Error::InvalidWritePath {
            task: task.to_string(),
            path: raw.to_string(),
            reason: "empty path".to_string(),
        });
    }
    Ok(parts.join("/"))
}

/// 判断 `child` 是否等于 `parent`，或位于 `parent` 的子树内。
///
/// 写集按路径组件比较：`out` 覆盖 `out/x`，但不会覆盖 `out2/x`；
/// 这样做的代价是把 `out` 当成目录，即使它实际是文件也按更保守的方式处理。
fn write_path_is_at_or_below(parent: &str, child: &str) -> bool {
    child == parent
        || child
            .strip_prefix(parent)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// 返回两个写集里第一对重叠路径中更具体的那一条，供错误信息定位。
fn overlapping_write_path<'a>(left: &'a [String], right: &'a [String]) -> Option<&'a str> {
    for left_path in left {
        for right_path in right {
            if write_path_is_at_or_below(left_path, right_path) {
                return Some(right_path);
            }
            if write_path_is_at_or_below(right_path, left_path) {
                return Some(left_path);
            }
        }
    }
    None
}

/// 返回两个任务在写范围内的第一处冲突。
///
/// `allow_workspace_writes` 的任务覆盖整个 workspace：它与任何其他可写任务都
/// 冲突，两个全 workspace 写任务彼此也冲突。二者都只读时没有冲突。
fn write_conflict_path(left: &TaskSpec, right: &TaskSpec) -> Option<String> {
    if left.allow_workspace_writes {
        if right.allow_workspace_writes {
            return Some(".".to_string());
        }
        return right.writes.first().cloned();
    }
    if right.allow_workspace_writes {
        return left.writes.first().cloned();
    }
    overlapping_write_path(&left.writes, &right.writes).map(ToOwned::to_owned)
}

/// 拒绝“可并发且写同一路径或重叠子树”的任务组合。
///
/// 只有 `required=True` 或 `Unknown` 的依赖会阻止下游启动；`required=False`
/// 的依赖不构成执行顺序，因此不能用来给同一个路径“排队”。有真实先后关系的
/// 任务可以先后写同一路径；没有关系的任务可能同时落在 runtime 的 worker 上，
/// 计划不能替它们假设串行。
fn validate_write_conflicts(tasks: &[TaskSpec]) -> Result<(), Error> {
    let index: BTreeMap<&str, usize> = tasks
        .iter()
        .enumerate()
        .map(|(position, spec)| (spec.task.id.as_str(), position))
        .collect();
    let ordering: Vec<Vec<usize>> = tasks
        .iter()
        .map(|spec| {
            spec.task
                .deps
                .iter()
                .filter(|dependency| dependency.required != Ternary::False)
                .filter_map(|dependency| index.get(dependency.task.as_str()).copied())
                .collect()
        })
        .collect();
    let ancestors: Vec<BTreeSet<usize>> = (0..tasks.len())
        .map(|position| transitive_predecessors(position, &ordering))
        .collect();
    for left in 0..tasks.len() {
        for right in (left + 1)..tasks.len() {
            if ancestors[right].contains(&left) || ancestors[left].contains(&right) {
                continue;
            }
            // 相对写路径只在同一个 workspace 里有意义；不同 workspace 的同名
            // 路径可能落在不同 root，不能互相判冲突。
            if tasks[left].workspace != tasks[right].workspace {
                continue;
            }
            if let Some(path) = write_conflict_path(&tasks[left], &tasks[right]) {
                return Err(Error::WriteConflict {
                    path,
                    first: tasks[left].task.id.clone(),
                    second: tasks[right].task.id.clone(),
                });
            }
        }
    }
    Ok(())
}

fn transitive_predecessors(position: usize, predecessors: &[Vec<usize>]) -> BTreeSet<usize> {
    let mut seen = BTreeSet::new();
    let mut stack = predecessors[position].clone();
    while let Some(previous) = stack.pop() {
        if seen.insert(previous) {
            stack.extend(predecessors[previous].iter().copied());
        }
    }
    seen
}

fn validate_effects(tasks: &[TaskSpec]) -> Result<(), Error> {
    // 跨任务也不能共享 operation：prepare 只写一条 Attempt，dispatch_ready
    // 会把同一个 Attempt 派生给多个任务。
    let mut owners: BTreeMap<&str, &str> = BTreeMap::new();
    for spec in tasks {
        for operation in crate::effect_operations(spec) {
            match owners.insert(operation, spec.task.id.as_str()) {
                Some(previous) if previous != spec.task.id => {
                    return Err(Error::SharedEffectOperation {
                        operation: operation.to_owned(),
                        first: previous.to_owned(),
                        second: spec.task.id.clone(),
                    });
                }
                Some(_) => {
                    return Err(Error::DuplicateEffectOperation {
                        task: spec.task.id.clone(),
                        operation: operation.to_owned(),
                    });
                }
                None => {}
            }
        }
    }
    Ok(())
}

fn validate_graph(tasks: &[TaskSpec]) -> Result<Vec<Vec<usize>>, Error> {
    let index = task_index(tasks)?;
    let mut predecessors = Vec::with_capacity(tasks.len());
    let mut dependents = vec![Vec::new(); tasks.len()];
    for (position, spec) in tasks.iter().enumerate() {
        let mut previous = None;
        let mut incoming = Vec::with_capacity(spec.task.deps.len());
        for dependency in &spec.task.deps {
            if previous == Some(&dependency.task) {
                return Err(Error::DuplicateDependency {
                    task: spec.task.id.clone(),
                    dependency: dependency.task.clone(),
                });
            }
            previous = Some(&dependency.task);
            let &predecessor =
                index
                    .get(dependency.task.as_str())
                    .ok_or_else(|| Error::UnknownDependency {
                        task: spec.task.id.clone(),
                        dependency: dependency.task.clone(),
                    })?;
            incoming.push(predecessor);
            dependents[predecessor].push(position);
        }
        predecessors.push(incoming);
    }
    validate_acyclic(tasks, &predecessors, &dependents)?;
    Ok(predecessors)
}

fn validate_acyclic(
    tasks: &[TaskSpec],
    predecessors: &[Vec<usize>],
    dependents: &[Vec<usize>],
) -> Result<(), Error> {
    let mut remaining: Vec<usize> = predecessors.iter().map(Vec::len).collect();
    let mut ready: VecDeque<usize> = remaining
        .iter()
        .enumerate()
        .filter_map(|(position, &count)| (count == 0).then_some(position))
        .collect();
    while let Some(position) = ready.pop_front() {
        for &dependent in &dependents[position] {
            remaining[dependent] = remaining[dependent]
                .checked_sub(1)
                .expect("each validated edge is removed once");
            if remaining[dependent] == 0 {
                ready.push_back(dependent);
            }
        }
    }
    let blocked: Vec<String> = tasks
        .iter()
        .zip(remaining)
        .filter(|(_, count)| *count != 0)
        .map(|(spec, _)| spec.task.id.clone())
        .collect();
    if blocked.is_empty() {
        Ok(())
    } else {
        Err(Error::Cycle { blocked })
    }
}
