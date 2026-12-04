use crate::Resources;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("task count {count} exceeds limit {max}")]
    TooManyTasks { count: usize, max: usize },
    #[error("blank task id: {id:?}")]
    BlankTaskId { id: String },
    #[error("duplicate task id: {id}")]
    DuplicateTask { id: String },
    #[error("task {task} repeats predecessor {dependency}")]
    DuplicateDependency { task: String, dependency: String },
    #[error("task {task} references unknown predecessor {dependency}")]
    UnknownDependency { task: String, dependency: String },
    #[error("dependency cycle leaves tasks blocked: {blocked:?}")]
    Cycle { blocked: Vec<String> },
    #[error("snapshot revision {actual} does not match plan revision {expected}")]
    RevisionMismatch { expected: u64, actual: u64 },
    #[error("snapshot task ids differ: missing {missing:?}, unexpected {unexpected:?}")]
    ObservationMismatch {
        missing: Vec<String>,
        unexpected: Vec<String>,
    },
    #[error("workers must be at least 1, got 0")]
    NoWorkers,
    #[error("task {task} used {used} tokens, exceeding its limit {max_tokens}")]
    TaskTokenLimitExceeded {
        task: String,
        used: u64,
        max_tokens: u64,
    },
    #[error("snapshot occupies {occupied} workers, exceeding limit {workers}")]
    WorkerLimitExceeded { occupied: usize, workers: usize },
    #[error("snapshot reserves resources {reserved:?}, exceeding capacity {capacity:?}")]
    ResourceLimitExceeded {
        reserved: Resources,
        capacity: Resources,
    },
    #[error("observed {observed} plus reserved {reserved} tokens exceeds limit {limit}")]
    TokenLimitExceeded {
        observed: u64,
        reserved: u64,
        limit: u64,
    },
    #[error("token addition overflow for task {task:?}: {left} + {right}")]
    TokenOverflow {
        task: Option<String>,
        left: u64,
        right: u64,
    },
    #[error("task {task} overflows resources: {reserved:?} + {additional:?}")]
    ResourceOverflow {
        task: String,
        reserved: Resources,
        additional: Resources,
    },
    #[error("task {task} overflows worker count: {occupied} + 1")]
    WorkerOverflow { task: String, occupied: usize },
    #[error("patch base revision {base} is stale, plan is at {current}")]
    StalePatch { base: u64, current: u64 },
    #[error("patch touches task {id} more than once")]
    PatchDuplicate { id: String },
    #[error("patch adds task {id} that already exists")]
    PatchAddExists { id: String },
    #[error("patch targets task {id} that is not in the plan")]
    PatchTargetMissing { id: String },
    #[error("task {id} is in flight; it cannot be removed or redefined")]
    ProtectedInFlight { id: String },
    #[error("task {id} epoch overflows u64")]
    EpochOverflow { id: String },
    #[error("task {task} declares effect operation {operation} more than once")]
    DuplicateEffectOperation { task: String, operation: String },
    #[error("task {task} declares write path {path:?} outside the workspace: {reason}")]
    InvalidWritePath {
        task: String,
        path: String,
        reason: String,
    },
    #[error("tasks {first} and {second} can write {path:?} concurrently")]
    WriteConflict {
        path: String,
        first: String,
        second: String,
    },
    #[error("effect {operation} is shared by tasks {first} and {second}")]
    SharedEffectOperation {
        operation: String,
        first: String,
        second: String,
    },
    #[error("plan revision overflows u64")]
    RevisionOverflow,
    #[error("effect {operation} is in doubt; reconcile before retrying")]
    EffectInDoubt { operation: String },
    #[error("effect {operation} already happened")]
    EffectAlreadyApplied { operation: String },
    #[error("stale fence {given} for {operation}, current is {current}")]
    StaleFence {
        operation: String,
        given: u64,
        current: u64,
    },
    #[error("attempt {given} of {operation} does not match current attempt {current}")]
    AttemptMismatch {
        operation: String,
        given: u64,
        current: u64,
    },
    #[error("unknown effect operation {operation}")]
    UnknownOperation { operation: String },
    #[error(
        "cannot report completion: pending {pending}, in flight {in_flight}, inconclusive {inconclusive}, conflicts {conflicts}"
    )]
    Incomplete {
        pending: usize,
        in_flight: usize,
        inconclusive: usize,
        conflicts: usize,
    },
    #[error("ledger io at {path}: {message}")]
    LedgerIo { path: String, message: String },
    #[error("ledger parse: {message}")]
    LedgerParse { message: String },
    #[error("{operation} is not ready to dispatch: {reason}")]
    NotPrepared { operation: String, reason: String },
    #[error("{operation} was prepared for epoch {prepared}, plan expects {expected}")]
    PreparedEpochMismatch {
        operation: String,
        prepared: u64,
        expected: u64,
    },
    #[error("trace io at {path}: {message}")]
    TraceIo { path: String, message: String },
    #[error("trace lock at {path} is held by another process: {message}")]
    TraceLockBusy { path: String, message: String },
    #[error("trace lock at {path} failed: {message}")]
    TraceLock { path: String, message: String },
    #[error("trace parse at {path}:{line}: {message}")]
    TraceParse {
        path: String,
        line: usize,
        message: String,
    },
    #[error("unsupported trace schema {found} (expected {expected})")]
    TraceSchema { found: u32, expected: u32 },
    #[error("trace id mismatch: expected {expected:?}, found {found:?}")]
    TraceMismatch { expected: String, found: String },
    #[error("trace seq {seq} already has a different event")]
    TraceSeqConflict { seq: u64 },
    #[error("trace event {id:?} has conflicting contents")]
    TraceEventConflict { id: String },
    #[error("trace is missing required input: {missing}")]
    TraceIncomplete { missing: String },
    #[error("trace event {id:?} not found")]
    TraceEventMissing { id: String },
    #[error("trace causality cycle at {id:?}")]
    TraceCausalityCycle { id: String },
    #[error("trace {trace} has a seq gap; refusing to merge")]
    TraceGap { trace: String },
    #[error("bad input json: {message}")]
    InputParse { message: String },
    #[error("bad context-compaction config: {message}")]
    ContextConfig { message: String },
    #[error("claim owner is blank")]
    ClaimBlankOwner,
    #[error("claim owner is too long: {owner}")]
    ClaimOwnerTooLong { owner: String },
    #[error("claim intent is blank")]
    ClaimIntentBlank,
    #[error("claim intent is too long")]
    ClaimIntentTooLong,
    #[error("claim path is blank: {path:?}")]
    ClaimBlankPath { path: String },
    #[error("claim path is too long: {path}")]
    ClaimPathTooLong { path: String },
    #[error("claim path must stay repo-relative: {path}")]
    ClaimPathEscape { path: String },
    #[error("claim has {count} paths, exceeding limit {max}")]
    ClaimTooManyPaths { count: usize, max: usize },
    #[error("claim ttl must be positive")]
    ClaimZeroTtl,
    #[error("claim expiry overflows u64")]
    ClaimTimeOverflow,
    #[error("claim fencing overflows u64")]
    ClaimFenceOverflow,
    #[error("claim id is blank")]
    ClaimIdBlank,
    #[error("duplicate claim id: {id}")]
    ClaimDuplicateId { id: String },
    #[error("claim {id} has expires_at <= acquired_at")]
    ClaimTimeRange { id: String },
    #[error("unknown claim {id}")]
    ClaimNotFound { id: String },
    #[error("claim {id} belongs to {owner}")]
    ClaimNotOwner { id: String, owner: String },
    #[error("claim {id} expired; reclaim instead of renewing")]
    ClaimExpired { id: String },
    #[error("receipt id is blank")]
    ReceiptIdBlank,
    #[error("receipt idempotency key is blank")]
    ReceiptKeyBlank,
    #[error("unknown receipt {key}")]
    ReceiptNotFound { key: String },
    #[error("receipt rejection reason is blank")]
    ReceiptReasonBlank,
    #[error("receipt {key} already failed; it cannot advance")]
    ReceiptFailed { key: String },
    #[error("receipt {key} already acted; it cannot fail")]
    ReceiptAlreadyActed { key: String },
    #[error("receipt {key} cannot skip from {from} to {to}")]
    ReceiptSkip {
        key: String,
        from: String,
        to: String,
    },
    #[error("receipt ledger exceeds {max} entries")]
    ReceiptLimit { max: usize },
    #[error("handoff field is blank: {field}")]
    HandoffFieldBlank { field: String },
    #[error("handoff field is too long: {field}")]
    HandoffFieldTooLong { field: String },
    #[error("handoff list is too long: {field}")]
    HandoffListTooLong { field: String },
    #[error("handoff packet {id} expired")]
    HandoffExpired { id: String },
    #[error("{operation}: cannot move from {from} to {to}")]
    InvalidTransition {
        operation: String,
        from: String,
        to: String,
    },
    #[error("unknown shadow policy {name}")]
    UnknownShadowPolicy { name: String },
    #[error("shadow policy {name} appears more than once in one observation")]
    DuplicateShadowPolicy { name: String },
    #[error("shadow policy set changed: expected {expected:?}, got {actual:?}")]
    LearnPolicySetChanged {
        expected: Vec<String>,
        actual: Vec<String>,
    },
    #[error("shadow learner window must be positive")]
    LearnWindowZero,
    #[error("shadow learner window mismatch: expected {expected:?}, got {actual:?}")]
    LearnWindowMismatch {
        expected: Option<usize>,
        actual: Option<usize>,
    },
    #[error("flip-rate window must be positive")]
    FlipWindowZero,
    #[error("risk model min_samples must be positive")]
    RiskMinSamplesZero,
    #[error("认领 {id} 的 fencing {fencing} 超过持久化的 next_fencing {next_fencing}")]
    ClaimFenceAhead {
        id: String,
        fencing: u64,
        next_fencing: u64,
    },
    #[error("轨迹序号 {seq} 已到 u64 上限，无法继续录制")]
    TraceSeqOverflow { seq: u64 },
    #[error("回执 {key} 的状态组合不合法：{message}")]
    ReceiptInconsistent { key: String, message: String },
    #[error("世界模型配置非法：{message}")]
    WorldModelConfig { message: String },
    #[error("task brief for {task} is incomplete: {reason}")]
    BriefIncomplete { task: String, reason: String },
    #[error("repo scope rejected: {reason}")]
    RepoScopeRejected { reason: String },
    #[error("alignment scaffold rejected: {reason}")]
    AlignmentScaffold { reason: String },
    #[error("alignment scaffold io at {path}: {message}")]
    AlignmentScaffoldIo { path: String, message: String },
    #[error("subagent profile {profile} has blank {field}")]
    DelegateBlankField { profile: String, field: String },
    #[error("read-only subagent {profile} declares write roots")]
    DelegateReadOnlyWrites { profile: String },
    #[error("subagent {profile} write root is not a normalized relative subtree: {root:?}")]
    DelegateWriteRoot { profile: String, root: String },
    #[error("subagent {profile} lists tool {tool:?} more than once")]
    DelegateDuplicateTool { profile: String, tool: String },
    #[error("subagent {profile} exceeds parent {parent} on {field}")]
    DelegatePrivilegeEscalation {
        profile: String,
        parent: String,
        field: String,
    },
    #[error("context capsule key {key:?} is not in the explicit allow list")]
    DelegateCapsuleKey { key: String },
    #[error("context capsule key {key:?} appears more than once")]
    DelegateCapsuleDuplicate { key: String },
    #[error("context capsule is {bytes} bytes, exceeding budget {max}")]
    DelegateCapsuleTooLarge { bytes: usize, max: usize },
    #[error("fleet runtime failed: {message}")]
    FleetRuntime { message: String },
    #[error("remote nodes: {message}")]
    RemoteNodes { message: String },
    #[error("plan handoff schema: {message}")]
    PlanHandoffSchema { message: String },
    #[error("subagent protocol: {message}")]
    SubagentProtocol { message: String },
}

pub(crate) fn add_tokens(left: u64, right: u64, task: Option<&str>) -> Result<u64, Error> {
    left.checked_add(right).ok_or_else(|| Error::TokenOverflow {
        task: task.map(str::to_owned),
        left,
        right,
    })
}

impl Error {
    /// 稳定的机器可读分类（CLI/宿主用它判红，不解析展示文案）。
    pub fn kind(&self) -> &'static str {
        match self {
            Error::TooManyTasks { .. } => "too_many_tasks",
            Error::BlankTaskId { .. } => "blank_task_id",
            Error::DuplicateTask { .. } => "duplicate_task",
            Error::DuplicateDependency { .. } => "duplicate_dependency",
            Error::UnknownDependency { .. } => "unknown_dependency",
            Error::Cycle { .. } => "cycle",
            Error::RevisionMismatch { .. } => "revision_mismatch",
            Error::ObservationMismatch { .. } => "observation_mismatch",
            Error::NoWorkers => "no_workers",
            Error::TaskTokenLimitExceeded { .. } => "task_token_limit_exceeded",
            Error::WorkerLimitExceeded { .. } => "worker_limit_exceeded",
            Error::ResourceLimitExceeded { .. } => "resource_limit_exceeded",
            Error::TokenLimitExceeded { .. } => "token_limit_exceeded",
            Error::TokenOverflow { .. } => "token_overflow",
            Error::ResourceOverflow { .. } => "resource_overflow",
            Error::WorkerOverflow { .. } => "worker_overflow",
            Error::StalePatch { .. } => "stale_patch",
            Error::PatchDuplicate { .. } => "patch_duplicate",
            Error::PatchAddExists { .. } => "patch_add_exists",
            Error::PatchTargetMissing { .. } => "patch_target_missing",
            Error::ProtectedInFlight { .. } => "protected_in_flight",
            Error::EpochOverflow { .. } => "epoch_overflow",
            Error::DuplicateEffectOperation { .. } => "duplicate_effect_operation",
            Error::SharedEffectOperation { .. } => "shared_effect_operation",
            Error::InvalidWritePath { .. } => "invalid_write_path",
            Error::WriteConflict { .. } => "write_conflict",
            Error::RevisionOverflow => "revision_overflow",
            Error::EffectInDoubt { .. } => "effect_in_doubt",
            Error::EffectAlreadyApplied { .. } => "effect_already_applied",
            Error::StaleFence { .. } => "stale_fence",
            Error::AttemptMismatch { .. } => "attempt_mismatch",
            Error::UnknownOperation { .. } => "unknown_operation",
            Error::Incomplete { .. } => "incomplete",
            Error::LedgerIo { .. } => "ledger_io",
            Error::LedgerParse { .. } => "ledger_parse",
            Error::NotPrepared { .. } => "not_prepared",
            Error::PreparedEpochMismatch { .. } => "prepared_epoch_mismatch",
            Error::TraceIo { .. } => "trace_io",
            Error::TraceLockBusy { .. } => "trace_lock_busy",
            Error::TraceLock { .. } => "trace_lock",
            Error::TraceParse { .. } => "trace_parse",
            Error::TraceSchema { .. } => "trace_schema",
            Error::TraceMismatch { .. } => "trace_mismatch",
            Error::TraceSeqConflict { .. } => "trace_seq_conflict",
            Error::TraceEventConflict { .. } => "trace_event_conflict",
            Error::TraceIncomplete { .. } => "trace_incomplete",
            Error::TraceEventMissing { .. } => "trace_event_missing",
            Error::TraceCausalityCycle { .. } => "trace_causality_cycle",
            Error::TraceGap { .. } => "trace_gap",
            Error::InputParse { .. } => "input_parse",
            Error::ContextConfig { .. } => "context_config",
            Error::ClaimBlankOwner => "claim_blank_owner",
            Error::ClaimOwnerTooLong { .. } => "claim_owner_too_long",
            Error::ClaimIntentBlank => "claim_intent_blank",
            Error::ClaimIntentTooLong => "claim_intent_too_long",
            Error::ClaimBlankPath { .. } => "claim_blank_path",
            Error::ClaimPathTooLong { .. } => "claim_path_too_long",
            Error::ClaimPathEscape { .. } => "claim_path_escape",
            Error::ClaimTooManyPaths { .. } => "claim_too_many_paths",
            Error::ClaimZeroTtl => "claim_zero_ttl",
            Error::ClaimTimeOverflow => "claim_time_overflow",
            Error::ClaimFenceOverflow => "claim_fence_overflow",
            Error::ClaimIdBlank => "claim_id_blank",
            Error::ClaimDuplicateId { .. } => "claim_duplicate_id",
            Error::ClaimTimeRange { .. } => "claim_time_range",
            Error::ClaimNotFound { .. } => "claim_not_found",
            Error::ClaimNotOwner { .. } => "claim_not_owner",
            Error::ClaimExpired { .. } => "claim_expired",
            Error::ReceiptIdBlank => "receipt_id_blank",
            Error::ReceiptKeyBlank => "receipt_key_blank",
            Error::ReceiptNotFound { .. } => "receipt_not_found",
            Error::ReceiptReasonBlank => "receipt_reason_blank",
            Error::ReceiptFailed { .. } => "receipt_failed",
            Error::ReceiptAlreadyActed { .. } => "receipt_already_acted",
            Error::ReceiptSkip { .. } => "receipt_skip",
            Error::ReceiptLimit { .. } => "receipt_limit",
            Error::HandoffFieldBlank { .. } => "handoff_field_blank",
            Error::HandoffFieldTooLong { .. } => "handoff_field_too_long",
            Error::HandoffListTooLong { .. } => "handoff_list_too_long",
            Error::HandoffExpired { .. } => "handoff_expired",
            Error::InvalidTransition { .. } => "invalid_transition",
            Error::UnknownShadowPolicy { .. } => "unknown_shadow_policy",
            Error::DuplicateShadowPolicy { .. } => "duplicate_shadow_policy",
            Error::LearnPolicySetChanged { .. } => "learn_policy_set_changed",
            Error::LearnWindowZero => "learn_window_zero",
            Error::LearnWindowMismatch { .. } => "learn_window_mismatch",
            Error::FlipWindowZero => "flip_window_zero",
            Error::RiskMinSamplesZero => "risk_min_samples_zero",
            Error::ClaimFenceAhead { .. } => "claim_fence_ahead",
            Error::TraceSeqOverflow { .. } => "trace_seq_overflow",
            Error::ReceiptInconsistent { .. } => "receipt_inconsistent",
            Error::WorldModelConfig { .. } => "world_model_config",
            Error::BriefIncomplete { .. } => "brief_incomplete",
            Error::RepoScopeRejected { .. } => "repo_scope_rejected",
            Error::AlignmentScaffold { .. } => "alignment_scaffold_rejected",
            Error::AlignmentScaffoldIo { .. } => "alignment_scaffold_io",
            Error::DelegateBlankField { .. } => "delegate_blank_field",
            Error::DelegateReadOnlyWrites { .. } => "delegate_read_only_writes",
            Error::DelegateWriteRoot { .. } => "delegate_write_root",
            Error::DelegateDuplicateTool { .. } => "delegate_duplicate_tool",
            Error::DelegatePrivilegeEscalation { .. } => "delegate_privilege_escalation",
            Error::DelegateCapsuleKey { .. } => "delegate_capsule_key",
            Error::DelegateCapsuleDuplicate { .. } => "delegate_capsule_duplicate",
            Error::DelegateCapsuleTooLarge { .. } => "delegate_capsule_too_large",
            Error::FleetRuntime { .. } => "fleet_runtime",
            Error::RemoteNodes { .. } => "remote_nodes",
            Error::PlanHandoffSchema { .. } => "plan_handoff_schema",
            Error::SubagentProtocol { .. } => "subagent_protocol",
        }
    }
}
