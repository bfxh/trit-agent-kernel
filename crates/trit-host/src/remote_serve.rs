//! 远程子 agent 的**参考服务端**：HTTP/1.1 单帧 POST。
//!
//! 除只读 `GET /health` 外，只实现一条最小、可审计的线：`POST <path>`，请求体是一帧，
//! 回一帧，`Connection: close`。不是通用 HTTP 服务器，也不做长连接 / 分块 / 重定向。
//!
//! 不变量：
//!
//! 1. **有界读**：`Content-Length` 缺失、超过 [`MAX_FRAME_BYTES`] + 4、或实际
//!    字节数不足，一律拒绝，绝不无限读；
//! 2. **鉴权先于执行**：配置了 token 时，缺 `Authorization: Bearer <token>`
//!    直接 401，帧不解码；期望头在启动时转成 SHA-256 摘要，实际头也摘要后
//!    用固定长度常量时间比较，不逐字节泄漏 token 前缀；
//! 3. **只回合法帧**：响应体永远是 `trit_orch::encode_frame` 的产物；
//!    失败模式回 `Failed` 帧，而不是让宿主把错误当成完成；
//! 4. **一连接一请求**：读满一帧即回包并关闭，便于宿主侧超时语义保持简单；
//!    请求行与头部也有界（单行 8 KiB、总计 64 KiB、最多 64 个），超限直接 431，
//!    不把整行读进内存；
//! 5. **带键才去重**：`X-Trit-Idempotency` 必须等于帧里的 `task@epoch`，否则 400；
//!    命中缓存直接回首次响应、不再执行（`sleep_ms` 也不生效）；缓存同时限制
//!    条数 [`MAX_CACHED_RESPONSES`]、逻辑字节 `max_cache_bytes`（默认 64 MiB）与
//!    保留时间 `cache_ttl`（默认 1h，0 关闭），按写入顺序 FIFO 淘汰，单条超预算
//!    时不会缓存；过期条目在命中或写入时清理，不再回放。没有共享账本时，同键并发请求
//!    先在端点内排队，只有第一个执行，其余等待并回放首次结果；等待受 `exec_timeout`
//!    约束（未配置时最多等 30s），首个结果未缓存（如 Aborted）时下一个继续执行。
//!    没有头就按普通请求处理；
//! 6. **账本优先**：配置 `ledger` 后，带键请求先向共享账本 claim；账本返回完成帧
//!    就直接回放，返回占位则轮询等待，拿到执行权才执行，执行后必须 complete。
//!    账本不可达时回 503，宁可不执行也不冒重复执行的风险。`Silent` 模式不产生
//!    响应帧，无法登记完成，账本占位会留到 TTL 过期；
//! 7. **Exec 模式真实执行**：spawn `subagent-run`（或等价命令），请求帧走 stdin、
//!    响应帧走 stdout；只有子进程判定完成才回 `Completed`，进程错误/超时按
//!    `Failed`/`Aborted` 回帧，不误报完成。配 `exec_workspace_root` 时按任务 ID
//!    建 `<root>[/<scope>]/<task>` 并展开 args 里的 `{workspace}` / `{task}`；任务
//!    ID 含路径分隔符或为 `.`/`..` 时直接回 `Failed`，不落盘；
//! 8. **取消传播**：`POST /cancel`（origin 上的固定路径）+ `X-Trit-Idempotency`
//!    按幂等键置位所有在途请求（同键并发时每个持有者都会被取消）；等待账本、
//!    `sleep_ms` 与执行前都会检查，Exec 用可取消进程跑法直接 kill 子进程。取消回合法 `Aborted` 帧，并照常登记
//!    账本/本地缓存，避免后续重试再次执行同一键；
//! 9. **连接有界**：`max_connections` 默认 64；超额连接直接 503，不排队、不 spawn，
//!    防止慢客户端把服务端线程与内存堆爆；
//! 10. **在途租约续约与持有者令牌**：拿到账本占位后按 `ledger_renew_interval`
//!     （默认 10s）后台调用 `/renew`，执行超过 `pending_ttl` 也不会被其他节点
//!     误判过期；`/renew` 与 `/complete` 都携带 claim 返回的 `X-Trit-Lease`，
//!     过期接管后旧持有者不能再续租或写完成。心跳收到 `403`/`404` 或已完成标记
//!     会立即置位取消令牌：睡眠与 Exec 子进程都被中止，服务端回 `Aborted`（带
//!     `X-Trit-Lease-Lost: 1`）且不登记完成，避免旧持有者继续做无效副作用。若
//!     执行完才发现完成帧已由别人写入（`/complete` 403），同样回标记过的
//!     `Aborted`，绝不把本机旧结果当成获胜帧返回。网络分区导致心跳请求完全无法
//!     送达时，旧执行者仍可能在本地跑完，这部分需任务幂等兜底。
//! 11. **执行阶段墙钟有界**：配置 `exec_timeout` 后，deadline 从请求体解码完成
//!     后启动，覆盖账本等待、`sleep_ms` 与 Exec 子进程；头/体上传由请求读取总时限、
//!     30s socket 空闲超时和长度上限共同约束，不计入该 deadline。到点先标记 `timed_out` 再取消同一令牌，最终强制 `Aborted`、
//!     跳过 complete 与本地缓存，并带 `X-Trit-Deadline-Exceeded: 1` 让调度层
//!     区分“节点失联”与“节点健康但请求超预算”。
//! 12. **健康探测只读**：`GET /health` 沿用同一 Bearer 鉴权，鉴权通过即回 200 空体；
//!     不解析任务帧、不读写幂等缓存/账本、不执行任务，供 `remote-plan --probe`
//!     在重新放行隔离节点前做一次轻量可达性检查。`GET /agents` 同样只读，返回
//!     `RemoteAgentTree` 的 JSON 身份快照，供 `agent-run --verify` 核对派发结果。
//! 13. **请求读取总时限**：请求行 + 头部 + 请求体共享 `request_read_timeout`
//!     （默认 60s；`--request-read-timeout-ms`，0 关闭）。慢速滴流即使每次
//!     socket 读取都没超时，也会在总截止点回 `408`，不进入派发/执行阶段。
//! 14. **监听与浏览器边界**：非 loopback 监听必须配置非空 bearer token，否则
//!     拒绝启动；带 `Origin` 的请求一律 `403`，避免本机端口被任意网页通过
//!     DNS rebinding / no-cors 触发。任务与作用域目录名拒绝 `.git` / `.agent`
//!     与 Windows 设备名。

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use trit_orch::{
    CancelToken, DelegationStatus, MAX_FRAME_BYTES, RemoteEndpoint, SubagentRequest,
    SubagentResponse, decode_frame, encode_frame,
};

use crate::AgentId;
use crate::auth::{AUTH_DIGEST_LEN, authorization_matches, bearer_digest};
use crate::connection_limit::{ConnectionSlots, DEFAULT_MAX_CONNECTIONS};
use crate::http_read::{
    DEFAULT_REQUEST_READ_TIMEOUT, DeadlineStream, HeaderReadError, IO_TIMEOUT, MAX_HEADER_BYTES,
    MAX_HEADER_LINE_BYTES, MAX_HEADERS, finish_early_rejection, is_timeout, read_http_line,
};
use crate::remote_agent_tree::{
    AGENT_PAGE_PATH, AGENT_QUOTA_PATH, AGENTS_PATH, AgentJournalEntry, AgentJournalOp,
    DEFAULT_AGENT_PAGE_LIMIT, MAX_AGENT_PAGE_LIMIT, MAX_REMOTE_AGENT_RECORDS, RemoteAgentPage,
    RemoteAgentQuota, RemoteAgentRecord, RemoteAgentState, RemoteAgentTree, agent_journal_path,
    append_agent_journal, load_remote_agent_tree, repair_agent_journal, save_remote_agent_tree,
    truncate_agent_journal,
};
use crate::remote_ledger::{self, Claim};
use crate::remote_subagent::{
    CANCEL_PATH, DEADLINE_EXCEEDED_HEADER, HEALTH_PATH, LEASE_LOST_HEADER, idempotency_scope,
};
use crate::subagent_process::{SubagentProcessConfig, run_subagent_reply_cancellable};

/// 等待容量/执行期间检查取消的步长。
const CANCEL_CHECK_STEP: Duration = Duration::from_millis(25);

/// 预取消但尚未到达的键上限，防止 `/cancel` 被用来无限占用内存。
const MAX_PRE_CANCELLED: usize = 1024;

/// 账本占位租约的默认续约间隔；应小于账本 `pending_ttl`。
const DEFAULT_LEDGER_RENEW_INTERVAL: Duration = Duration::from_secs(10);

/// 幂等缓存条数上限：按写入顺序 FIFO 淘汰，不做 LRU。
const MAX_CACHED_RESPONSES: usize = 1024;

/// 同键在途闸门上限：每个键一个闸门，活跃请求之外的条目会被清理。
const MAX_INFLIGHT_GATES: usize = 1024;

/// 没有配置执行时限时，同键等待的兜底上限，避免半开客户端无限占住闸门。
const KEY_GATE_WAIT: Duration = Duration::from_secs(30);

/// 同键闸门的轮询间隔：等待期间按期检查取消与执行时限。
const KEY_GATE_POLL: Duration = Duration::from_millis(25);

/// 幂等缓存逻辑字节上限默认值：单条帧最大 8 MiB，只限条数会放大到 GiB 级内存。
const DEFAULT_MAX_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// 本地幂等缓存的默认保留时间（1h）；`with_cache_ttl(Duration::ZERO)` 关闭按时间淘汰。
const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(60 * 60);

/// 幂等缓存：`"<task>@<epoch>" -> 首次响应帧`，同时限制条数、逻辑字节与保留时间。
type ResponseCache = Arc<Mutex<ResponseCacheState>>;

#[derive(Default)]
struct ResponseCacheState {
    entries: BTreeMap<String, CachedResponse>,
    bytes: usize,
    next_seq: u64,
}

struct CachedResponse {
    frame: Vec<u8>,
    /// 逻辑占用 = key 字节 + 帧字节。
    bytes: usize,
    /// 写入顺序，用于 FIFO 淘汰（BTreeMap 的 key 顺序不是写入顺序）。
    seq: u64,
    /// 写入时刻；超过缓存 TTL 后不再回放。
    inserted_at: Instant,
}

impl ResponseCacheState {
    fn get(&mut self, key: &str, ttl: Option<Duration>) -> Option<&CachedResponse> {
        self.prune_expired(Instant::now(), ttl);
        self.entries.get(key)
    }

    fn insert(&mut self, key: String, frame: Vec<u8>, max_bytes: usize, ttl: Option<Duration>) {
        let now = Instant::now();
        self.prune_expired(now, ttl);
        if let Some(old) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(old.bytes);
        }
        let bytes = key.len().saturating_add(frame.len());
        self.next_seq = self.next_seq.wrapping_add(1);
        let seq = self.next_seq;
        self.entries.insert(
            key,
            CachedResponse {
                frame,
                bytes,
                seq,
                inserted_at: now,
            },
        );
        self.bytes = self.bytes.saturating_add(bytes);
        while self.entries.len() > MAX_CACHED_RESPONSES {
            self.evict_oldest();
        }
        while self.bytes > max_bytes && !self.entries.is_empty() {
            self.evict_oldest();
        }
    }

    /// 删除超过 TTL 的条目；TTL 越小，保留窗口越短。
    fn prune_expired(&mut self, now: Instant, ttl: Option<Duration>) {
        let Some(ttl) = ttl else {
            return;
        };
        let before = self.entries.len();
        self.entries
            .retain(|_, cached| now.saturating_duration_since(cached.inserted_at) < ttl);
        if self.entries.len() != before {
            self.bytes = self.entries.values().map(|cached| cached.bytes).sum();
        }
    }

    fn evict_oldest(&mut self) {
        let Some(key) = self
            .entries
            .iter()
            .min_by_key(|(_, cached)| cached.seq)
            .map(|(key, _)| key.clone())
        else {
            return;
        };
        if let Some(old) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(old.bytes);
        }
    }
}

/// 同键在途请求的端点内闸门：无共享账本时，只有一个请求执行，其余等待并回放缓存。
#[derive(Default)]
struct KeyGates {
    inner: Mutex<GateTable>,
}

#[derive(Default)]
struct GateTable {
    gates: BTreeMap<String, Weak<KeyGate>>,
}

struct KeyGate {
    held: Mutex<bool>,
    available: Condvar,
}

impl Default for KeyGate {
    fn default() -> Self {
        Self {
            held: Mutex::new(false),
            available: Condvar::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateError {
    Cancelled,
    Deadline,
    Capacity,
}

impl KeyGates {
    /// 取得某个键的执行权；等待期间检查取消与截止时间。
    ///
    /// 闸门条目用 `Weak` 保存，最后一个持有者退出后会被下一次插入顺手清理；
    /// 活跃键超过 [`MAX_INFLIGHT_GATES`] 时直接返回容量错误，不再无限建闸门。
    fn acquire(
        &self,
        key: &str,
        cancel: &CancelToken,
        deadline: Instant,
    ) -> Result<KeyGateGuard, GateError> {
        let gate = {
            let mut table = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(gate) = table.gates.get(key).and_then(Weak::upgrade) {
                gate
            } else {
                table.gates.retain(|_, gate| gate.strong_count() > 0);
                if table.gates.len() >= MAX_INFLIGHT_GATES {
                    return Err(GateError::Capacity);
                }
                let gate = Arc::new(KeyGate::default());
                table.gates.insert(key.to_string(), Arc::downgrade(&gate));
                gate
            }
        };

        let mut held = gate
            .held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if cancel.is_cancelled() {
                return Err(GateError::Cancelled);
            }
            if Instant::now() >= deadline {
                return Err(GateError::Deadline);
            }
            if !*held {
                *held = true;
                drop(held);
                return Ok(KeyGateGuard { gate });
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            let wait = remaining.min(KEY_GATE_POLL);
            if wait.is_zero() {
                continue;
            }
            let (next, _) = gate
                .available
                .wait_timeout(held, wait)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            held = next;
        }
    }
}

struct KeyGateGuard {
    gate: Arc<KeyGate>,
}

impl Drop for KeyGateGuard {
    fn drop(&mut self) {
        let mut held = self
            .gate
            .held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *held = false;
        self.gate.available.notify_all();
    }
}

/// 在途请求的取消登记：按幂等键；同一个键可能有多个并发请求，全部保留。
#[derive(Default)]
struct ActiveCancels {
    inner: Mutex<CancelRegistry>,
}

#[derive(Default)]
struct CancelRegistry {
    active: BTreeMap<String, Vec<(u64, CancelToken)>>,
    /// 每个 `CancelScope` 的唯一编号，避免先结束的请求删掉后来者的登记。
    next_id: u64,
    /// 取消先于请求到达的键；请求登记时立即继承取消状态。
    pre: BTreeSet<String>,
}

impl ActiveCancels {
    /// 登记一个请求并返回自动注销的守卫。
    fn scope(&self, key: &str) -> CancelScope<'_> {
        let token = CancelToken::new();
        let id = {
            let mut registry = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if registry.pre.remove(key) {
                token.cancel();
            }
            registry.next_id = registry.next_id.wrapping_add(1);
            let id = registry.next_id;
            registry
                .active
                .entry(key.to_string())
                .or_default()
                .push((id, token.clone()));
            id
        };
        CancelScope {
            registry: self,
            key: key.to_string(),
            id,
            token,
        }
    }

    /// 取消一个键：该键当前所有在途请求都置位；尚未到达的键先暂存。
    fn cancel(&self, key: &str) {
        let mut registry = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(tokens) = registry.active.get(key) {
            for (_, token) in tokens {
                token.cancel();
            }
            return;
        }
        if registry.pre.len() >= MAX_PRE_CANCELLED
            && let Some(oldest) = registry.pre.iter().next().cloned()
        {
            registry.pre.remove(&oldest);
        }
        registry.pre.insert(key.to_string());
    }
}

struct CancelScope<'a> {
    registry: &'a ActiveCancels,
    key: String,
    id: u64,
    token: CancelToken,
}

impl CancelScope<'_> {
    fn token(&self) -> &CancelToken {
        &self.token
    }
}

impl Drop for CancelScope<'_> {
    fn drop(&mut self) {
        let mut registry = self
            .registry
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(tokens) = registry.active.get_mut(&self.key) else {
            return;
        };
        tokens.retain(|(id, _)| *id != self.id);
        if tokens.is_empty() {
            registry.active.remove(&self.key);
        }
    }
}

/// 账本租约心跳：Drop 时关闭通道，后台线程退出；不 join，避免卡住完成响应。
struct LedgerHeartbeat {
    stop: Option<std::sync::mpsc::Sender<()>>,
}

impl Drop for LedgerHeartbeat {
    fn drop(&mut self) {
        drop(self.stop.take());
    }
}

fn start_ledger_heartbeat(
    endpoint: RemoteEndpoint,
    key: String,
    lease: String,
    interval: Duration,
    cancel: CancelToken,
    lease_lost: Arc<AtomicBool>,
) -> Option<LedgerHeartbeat> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("trit-ledger-heartbeat".into())
        .spawn(move || {
            // 首次续租不能等一个 interval：租约从 prepare 起就计时，慢调度下
            // 等满 interval 才发第一次续租会把 TTL 窗口整段吃掉。
            let mut first = true;
            loop {
                let wait = if first { Duration::ZERO } else { interval };
                first = false;
                match receiver.recv_timeout(wait) {
                    Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        match remote_ledger::renew_checked(&endpoint, &key, &lease) {
                            Ok(()) => {}
                            Err(
                                remote_ledger::RenewError::LeaseLost
                                | remote_ledger::RenewError::UnknownKey
                                | remote_ledger::RenewError::Completed,
                            ) => {
                                // 租约被接管、账本遗忘该键或任务已完成：停止本地执行，避免重复副作用。
                                lease_lost.store(true, Ordering::SeqCst);
                                cancel.cancel();
                                break;
                            }
                            Err(_) => {}
                        }
                    }
                }
            }
        })
        .ok()?;
    Some(LedgerHeartbeat { stop: Some(sender) })
}

/// 执行时限守卫：Drop 时关闭通道，后台计时线程退出；不 join。
struct ExecutionDeadline {
    stop: Option<std::sync::mpsc::Sender<()>>,
}

impl Drop for ExecutionDeadline {
    fn drop(&mut self) {
        drop(self.stop.take());
    }
}

fn start_execution_deadline(
    timeout: Duration,
    cancel: CancelToken,
    timed_out: Arc<AtomicBool>,
) -> Option<ExecutionDeadline> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("trit-exec-deadline".into())
        .spawn(move || {
            match receiver.recv_timeout(timeout) {
                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    // 先记录原因再取消：最终响应要走 Aborted 且不登记完成。
                    timed_out.store(true, Ordering::SeqCst);
                    cancel.cancel();
                }
            }
        })
        .ok()?;
    Some(ExecutionDeadline { stop: Some(sender) })
}

/// 服务端应答模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteMode {
    /// 回 `Completed`（默认）。
    Echo,
    /// 回 `Failed`：让宿主走“有响应但没完成”的分支。
    Fail,
    /// 回 200 空体：让宿主走“没有合法响应”的分支。
    Silent,
    /// 真实执行：按配置 spawn `subagent-run`（或等价命令）并回它的响应帧。
    Exec,
}

/// 参考服务端配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteServerConfig {
    /// 监听地址；`127.0.0.1:0` 表示由系统分配端口。非 loopback 时必须配 token。
    pub bind: String,
    /// 可选 bearer token；配置后所有请求都要带同一个值。非 loopback 监听时不可为空。
    pub token: Option<String>,
    /// 应答模式。
    pub mode: RemoteMode,
    /// 回包前的人为延迟（毫秒），用于验证宿主超时。
    pub sleep_ms: u64,
    /// 可选的共享幂等账本；配置后带键请求以账本为准，本地缓存不再参与。
    pub ledger: Option<RemoteEndpoint>,
    /// 账本占位租约的续约间隔；执行时间可能超过 `pending_ttl` 时必须小于它。
    pub ledger_renew_interval: Duration,
    /// `Exec` 模式下的子 agent 进程配置；其他模式必须为空。
    pub exec: Option<SubagentProcessConfig>,
    /// `Exec` 模式下按任务隔离的 workspace 根：请求的任务 ID 作为子目录，
    /// args 里的 `{workspace}` 会在执行前替换成该目录。
    pub exec_workspace_root: Option<PathBuf>,
    /// 单工作区模式（`--workspace` 而不是 `--workspace-root`）供 artifact 端点读取的根；
    /// 该模式没有 per-agent 目录，manifest 会返回整个工作区。
    pub artifact_workspace: Option<PathBuf>,
    /// 同时在运行的 agent 上限；和 `MachineDirectory` 的 `max_agents` 对齐。
    /// 超过后带身份的新帧直接 400，已登记的终态节点不再占用配额。
    pub max_agents: usize,
    /// 可选的 agent 身份快照文件；配置后每次登记/终态都原子落盘，重启时恢复。
    /// 单个服务进程独占写；上次进程遗留的 `running` 会在加载时降为 `aborted`。
    pub agent_state_path: Option<PathBuf>,
    /// 终态记录保留上限；`None` 表示只受记录总数上限约束。
    /// 超出后按 `finished_seq`（完成时间）从早到晚淘汰，仍被引用的父记录跳过；
    /// 仅影响审计历史，不释放活跃配额。
    pub terminal_retention: Option<usize>,
    /// 同时在处理的连接上限；超限直接回 503，不再 spawn 线程。
    pub max_connections: usize,
    /// 本地幂等缓存的逻辑字节上限（key + 响应帧）；超限按写入顺序 FIFO 淘汰。
    /// 只对未接账本的带键请求生效；单条超过上限时不会被缓存。
    pub max_cache_bytes: usize,
    /// 本地幂等缓存的保留时间；`None` 表示不按时间淘汰，只受条数/字节限制。
    /// 只对未接账本的带键请求生效。
    pub cache_ttl: Option<Duration>,
    /// 单次请求的墙钟执行上限；含账本等待、`sleep_ms` 与 `Exec` 子进程。
    /// `None` 不限制；超过后取消在途执行并回 `Aborted`，且不登记完成。
    pub exec_timeout: Option<Duration>,
    /// 请求行 + 头部 + 请求体的总读取时限；`None` 不限制。
    /// 到点回 `408`，不进入执行阶段；执行阶段另受 `exec_timeout` 约束。
    pub request_read_timeout: Option<Duration>,
}

impl RemoteServerConfig {
    pub fn new(bind: impl Into<String>) -> Self {
        Self {
            bind: bind.into(),
            token: None,
            mode: RemoteMode::Echo,
            sleep_ms: 0,
            ledger: None,
            ledger_renew_interval: DEFAULT_LEDGER_RENEW_INTERVAL,
            exec: None,
            exec_workspace_root: None,
            artifact_workspace: None,
            max_agents: MAX_REMOTE_AGENT_RECORDS,
            agent_state_path: None,
            terminal_retention: None,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            max_cache_bytes: DEFAULT_MAX_CACHE_BYTES,
            cache_ttl: Some(DEFAULT_CACHE_TTL),
            exec_timeout: None,
            request_read_timeout: Some(DEFAULT_REQUEST_READ_TIMEOUT),
        }
    }

    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    pub fn with_mode(mut self, mode: RemoteMode) -> Self {
        self.mode = mode;
        self
    }

    pub fn with_sleep_ms(mut self, sleep_ms: u64) -> Self {
        self.sleep_ms = sleep_ms;
        self
    }

    pub fn with_ledger(mut self, ledger: RemoteEndpoint) -> Self {
        self.ledger = Some(ledger);
        self
    }

    pub fn with_ledger_renew_interval(mut self, interval: Duration) -> Self {
        self.ledger_renew_interval = interval;
        self
    }

    pub fn with_exec(mut self, exec: SubagentProcessConfig) -> Self {
        self.mode = RemoteMode::Exec;
        self.exec = Some(exec);
        self
    }

    /// 单工作区模式：artifact 端点直接列这个目录，不做 per-agent 隔离。
    pub fn with_artifact_workspace(mut self, path: impl Into<PathBuf>) -> Self {
        self.artifact_workspace = Some(path.into());
        self
    }

    pub fn with_max_connections(mut self, max_connections: usize) -> Self {
        self.max_connections = max_connections.max(1);
        self
    }

    /// 设置同时运行的 agent 上限；不能超过记录总数上限。
    pub fn with_max_agents(mut self, max_agents: usize) -> Self {
        self.max_agents = max_agents.clamp(1, MAX_REMOTE_AGENT_RECORDS);
        self
    }

    /// 设置 agent 身份快照文件；绑定服务时恢复，之后每次登记/终态原子写回。
    pub fn with_agent_state(mut self, path: impl Into<PathBuf>) -> Self {
        self.agent_state_path = Some(path.into());
        self
    }

    /// 限制保留多少条终态记录；`0` 表示终态立即淘汰。
    pub fn with_terminal_retention(mut self, limit: usize) -> Self {
        self.terminal_retention = Some(limit.min(MAX_REMOTE_AGENT_RECORDS));
        self
    }

    pub fn with_max_cache_bytes(mut self, max_cache_bytes: usize) -> Self {
        self.max_cache_bytes = max_cache_bytes.max(1);
        self
    }

    /// 设置本地幂等缓存的保留时间；`Duration::ZERO` 表示不按时间淘汰。
    pub fn with_cache_ttl(mut self, ttl: Duration) -> Self {
        self.cache_ttl = (!ttl.is_zero()).then_some(ttl);
        self
    }

    /// 设置单次请求的墙钟上限；`Duration::ZERO` 表示不限制。
    pub fn with_exec_timeout(mut self, timeout: Duration) -> Self {
        self.exec_timeout = (!timeout.is_zero()).then_some(timeout);
        self
    }

    /// 设置请求行 + 头部 + 请求体的总读取时限；`Duration::ZERO` 表示不限制。
    pub fn with_request_read_timeout(mut self, timeout: Duration) -> Self {
        self.request_read_timeout = (!timeout.is_zero()).then_some(timeout);
        self
    }

    /// 按任务隔离 workspace：`<root>/<sanitized task id>`。
    pub fn with_exec_workspace_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.exec_workspace_root = Some(root.into());
        self
    }
}

/// 已绑定的参考服务端。
pub struct RemoteServer {
    listener: TcpListener,
    config: RemoteServerConfig,
    auth: Option<[u8; AUTH_DIGEST_LEN]>,
    cache: ResponseCache,
    cancels: Arc<ActiveCancels>,
    gates: Arc<KeyGates>,
    executions: Arc<AtomicU64>,
    agents: Arc<AgentStore>,
    slots: Arc<ConnectionSlots>,
}

impl RemoteServer {
    /// 绑定监听地址；失败即返回，不重试。
    pub fn bind(config: RemoteServerConfig) -> std::io::Result<Self> {
        if config
            .token
            .as_deref()
            .is_some_and(|token| token.trim().is_empty())
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "bearer token must not be empty",
            ));
        }
        let bind_addrs: Vec<SocketAddr> = config
            .bind
            .to_socket_addrs()
            .map_err(|error| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("invalid bind address {:?}: {error}", config.bind),
                )
            })?
            .collect();
        if bind_addrs.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("bind address {:?} resolved to nothing", config.bind),
            ));
        }
        // 非 loopback 监听等于把执行面暴露到网络；没有 token 时直接拒绝启动。
        if config.token.is_none() && bind_addrs.iter().any(|addr| !addr.ip().is_loopback()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "non-loopback bind requires a bearer token",
            ));
        }
        if let Some(ledger) = config.ledger.as_ref() {
            ledger.validate().map_err(|error| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, error.to_string())
            })?;
        }
        if config.ledger.is_some() && config.ledger_renew_interval.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "ledger renew interval must be positive",
            ));
        }
        match (config.mode, config.exec.is_some()) {
            (RemoteMode::Exec, false) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "exec mode requires exec process config",
                ));
            }
            (mode, true) if mode != RemoteMode::Exec => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "exec process config is only valid in exec mode",
                ));
            }
            _ => {}
        }
        if config.exec_workspace_root.is_some() && config.mode != RemoteMode::Exec {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "exec workspace root is only valid in exec mode",
            ));
        }
        if let Some(exec) = config.exec.as_ref()
            && exec.args.iter().any(|arg| arg.contains("{workspace}"))
            && config.exec_workspace_root.is_none()
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "exec args use {workspace} but exec workspace root is not configured",
            ));
        }
        let auth = config.token.as_deref().map(bearer_digest);
        let max_agents = config.max_agents;
        let terminal_retention = config.terminal_retention;
        let agent_state_path = config.agent_state_path.clone();
        let agents = Arc::new(AgentStore::new(
            max_agents,
            terminal_retention,
            agent_state_path,
        )?);
        let listener = TcpListener::bind(bind_addrs.as_slice())?;
        let slots = ConnectionSlots::new(config.max_connections);
        Ok(Self {
            listener,
            config,
            auth,
            cache: Arc::default(),
            cancels: Arc::default(),
            gates: Arc::default(),
            executions: Arc::default(),
            agents,
            slots,
        })
    }

    /// 实际监听地址（`--bind 127.0.0.1:0` 时用它对外公布）。
    pub fn addr(&self) -> std::io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// 未命中缓存、真正进入执行阶段的请求数；用于观测与并发语义测试。
    pub fn executed_requests(&self) -> u64 {
        self.executions.load(Ordering::SeqCst)
    }

    /// 当前远端注册的 agent 身份快照；按 agent_id 升序。
    pub fn agent_snapshot(&self) -> Vec<RemoteAgentRecord> {
        self.agents.snapshot().unwrap_or_default()
    }

    /// 当前远端 agent 表的一页身份快照。
    pub fn agent_page(
        &self,
        offset: usize,
        limit: usize,
        state: Option<RemoteAgentState>,
    ) -> RemoteAgentPage {
        self.agents
            .page(offset, limit, state, None)
            .unwrap_or(RemoteAgentPage {
                total: 0,
                offset,
                limit,
                after: None,
                next_after: None,
                has_more: false,
                records: Vec::new(),
            })
    }

    /// 游标分页的一页身份快照；`after` 为上一页最后一条 `agent_id`。
    pub fn agent_page_after(
        &self,
        after: Option<&str>,
        limit: usize,
        state: Option<RemoteAgentState>,
    ) -> RemoteAgentPage {
        self.agents
            .page(0, limit, state, after)
            .unwrap_or(RemoteAgentPage {
                total: 0,
                offset: 0,
                limit,
                after: after.map(str::to_owned),
                next_after: None,
                has_more: false,
                records: Vec::new(),
            })
    }

    /// 当前远端 agent 表的记录数与活跃配额。
    pub fn agent_quota(&self) -> RemoteAgentQuota {
        self.agents.quota().unwrap_or(RemoteAgentQuota {
            records: 0,
            max_records: 0,
            active: 0,
            max_active: 0,
            terminal: 0,
            terminal_limit: None,
            terminal_over_limit: 0,
        })
    }

    /// 服务一个连接后返回；测试与单次演示用。
    pub fn serve_once(&self) -> std::io::Result<()> {
        let (mut stream, _) = self.listener.accept()?;
        let Some(_slot) = self.slots.try_acquire() else {
            return respond(&mut stream, 503, "Service Unavailable", b"");
        };
        handle(
            stream,
            &self.config,
            self.auth.as_ref(),
            &self.cache,
            &self.cancels,
            &self.gates,
            &self.executions,
            &self.agents,
        )
    }

    /// 接受并并发处理固定数量的连接后返回；用于测试与有界演练。
    pub fn serve_connections(&self, count: usize) -> std::io::Result<()> {
        let mut workers = Vec::with_capacity(count);
        for _ in 0..count {
            let (mut stream, _) = self.listener.accept()?;
            let Some(slot) = self.slots.try_acquire() else {
                let _ = respond(&mut stream, 503, "Service Unavailable", b"");
                continue;
            };
            let config = self.config.clone();
            let auth = self.auth;
            let cache = Arc::clone(&self.cache);
            let cancels = Arc::clone(&self.cancels);
            let gates = Arc::clone(&self.gates);
            let executions = Arc::clone(&self.executions);
            let agents = Arc::clone(&self.agents);
            workers.push(std::thread::spawn(move || {
                let _slot = slot;
                let _task = crate::background::register("remote-serve-conn");
                let _ = handle(
                    stream,
                    &config,
                    auth.as_ref(),
                    &cache,
                    &cancels,
                    &gates,
                    &executions,
                    &agents,
                );
            }));
        }
        for worker in workers {
            worker
                .join()
                .map_err(|_| std::io::Error::other("server worker panicked"))?;
        }
        Ok(())
    }

    /// 持续服务，直到进程被终止；单连接错误只丢弃该连接。
    ///
    /// 每个连接一个线程（参考实现不做线程池）：跨机 fleet 会从多个 worker
    /// 同时打到一个端点，串行处理会让 `max_in_flight > 1` 的容量形同虚设。
    pub fn serve_forever(&self) -> std::io::Result<()> {
        loop {
            let (mut stream, _) = self.listener.accept()?;
            let Some(slot) = self.slots.try_acquire() else {
                // 超额连接不排队、不 spawn：直接 503，保护服务端线程与内存。
                let _ = respond(&mut stream, 503, "Service Unavailable", b"");
                continue;
            };
            let config = self.config.clone();
            let auth = self.auth;
            let cache = Arc::clone(&self.cache);
            let cancels = Arc::clone(&self.cancels);
            let gates = Arc::clone(&self.gates);
            let executions = Arc::clone(&self.executions);
            let agents = Arc::clone(&self.agents);
            std::thread::spawn(move || {
                let _slot = slot;
                let _task = crate::background::register("remote-serve-conn");
                let _ = handle(
                    stream,
                    &config,
                    auth.as_ref(),
                    &cache,
                    &cancels,
                    &gates,
                    &executions,
                    &agents,
                );
            });
        }
    }
}

/// agent 身份表的持久化写入失败与树规则错误的区分：前者回 500，后者回 400。
#[derive(Debug)]
enum AgentStoreError {
    Tree,
    Io(std::io::Error),
}

/// 追加日志积累到该条数或字节数后，把内存树写成新快照并清空日志。
#[cfg(not(test))]
const JOURNAL_COMPACT_EVENTS: usize = 4096;
#[cfg(test)]
const JOURNAL_COMPACT_EVENTS: usize = 4;
const JOURNAL_COMPACT_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone)]
struct AgentJournalState {
    next_seq: u64,
    events: usize,
    bytes: u64,
}

impl Default for AgentJournalState {
    fn default() -> Self {
        Self {
            next_seq: 1,
            events: 0,
            bytes: 0,
        }
    }
}

/// 同一状态文件只允许一个进程写入。锁文件放在快照旁边（`<state>.lock`），
/// 用 `File::try_lock` 做跨进程独占；锁文件本身不删除，避免“删除锁再重建”的竞态。
fn lock_agent_state(path: &Path) -> std::io::Result<std::fs::File> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("agents.json");
    let lock_path = path.with_file_name(format!("{file_name}.lock"));
    let file = std::fs::File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)?;
    lock_agent_state_file(&file).map_err(|error| {
        std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            format!("agent 状态 {} 已被另一进程锁定：{error}", path.display()),
        )
    })?;
    Ok(file)
}

/// 对已打开的锁文件取独占锁；锁随 `File` 关闭自动释放。
#[cfg(unix)]
fn lock_agent_state_file(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;

    // SAFETY: `fd` 由 `file` 持有，`file` 的生命周期长于本次调用。
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if result == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.kind() == std::io::ErrorKind::WouldBlock {
        return Err(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "flock：另一进程已持有状态锁",
        ));
    }
    Err(error)
}

#[cfg(windows)]
fn lock_agent_state_file(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    // SAFETY: 全零的 OVERLAPPED 是 LockFileEx 文档规定的初始值。
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    let handle = file.as_raw_handle() as HANDLE;
    // SAFETY: handle 在 `file` 的生命周期内有效；overlapped 由栈持有。
    let ok = unsafe {
        LockFileEx(
            handle,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut overlapped,
        )
    };
    if ok != 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    // ERROR_LOCK_VIOLATION (33)：另一个句柄已持有该区间。
    if error.raw_os_error() == Some(33) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "LockFileEx：另一进程已持有状态锁",
        ));
    }
    Err(error)
}

#[cfg(not(any(unix, windows)))]
fn lock_agent_state_file(_file: &std::fs::File) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "当前平台未实现 agent 状态加锁",
    ))
}

/// 共享身份树 + 可选快照/追加日志。所有变更都在树锁内完成，
/// 保证日志顺序与内存状态一致。
#[derive(Debug)]
struct AgentStore {
    tree: Mutex<RemoteAgentTree>,
    state_path: Option<PathBuf>,
    journal: Mutex<AgentJournalState>,
    /// 状态文件的独占锁；只用于 RAII，进程退出/Drop 时释放。
    _state_lock: Option<std::fs::File>,
}

impl AgentStore {
    fn new(
        max_active: usize,
        terminal_limit: Option<usize>,
        state_path: Option<PathBuf>,
    ) -> std::io::Result<Self> {
        let state_lock = state_path.as_deref().map(lock_agent_state).transpose()?;
        let (tree, journal) = match state_path.as_deref() {
            Some(path) => {
                let loaded = load_remote_agent_tree(
                    path,
                    MAX_REMOTE_AGENT_RECORDS,
                    max_active,
                    terminal_limit,
                )?;
                repair_agent_journal(path)?;
                let journal_bytes = std::fs::metadata(agent_journal_path(path))
                    .map(|metadata| metadata.len())
                    .unwrap_or(0);
                let mut journal = AgentJournalState {
                    next_seq: loaded.next_seq,
                    events: loaded.journal_events,
                    bytes: journal_bytes,
                };
                // 没有快照但已有日志，说明上次进程在首次登记前退出；先把日志
                // 收拢成快照再清空。日志过大时也在启动阶段压缩一次。
                if !path.exists() || journal.bytes >= JOURNAL_COMPACT_BYTES {
                    save_remote_agent_tree(path, &loaded.tree, journal.next_seq.saturating_sub(1))?;
                    truncate_agent_journal(path)?;
                    journal.events = 0;
                    journal.bytes = 0;
                }
                (loaded.tree, journal)
            }
            None => (
                RemoteAgentTree::new(MAX_REMOTE_AGENT_RECORDS)
                    .with_active_limit(max_active)
                    .with_terminal_limit(terminal_limit),
                AgentJournalState::default(),
            ),
        };
        Ok(Self {
            tree: Mutex::new(tree),
            state_path,
            journal: Mutex::new(journal),
            _state_lock: state_lock,
        })
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, RemoteAgentTree>, AgentStoreError> {
        self.tree
            .lock()
            .map_err(|_| AgentStoreError::Io(std::io::Error::other("agent 树锁已毒化")))
    }

    fn lock_journal(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, AgentJournalState>, AgentStoreError> {
        self.journal
            .lock()
            .map_err(|_| AgentStoreError::Io(std::io::Error::other("agent 日志锁已毒化")))
    }

    fn maybe_compact(&self, tree: &RemoteAgentTree, journal: &mut AgentJournalState) {
        let Some(path) = self.state_path.as_deref() else {
            return;
        };
        if journal.events < JOURNAL_COMPACT_EVENTS && journal.bytes < JOURNAL_COMPACT_BYTES {
            return;
        }
        let checkpoint = journal.next_seq.saturating_sub(1);
        if let Err(error) = save_remote_agent_tree(path, tree, checkpoint) {
            eprintln!("压缩 agent 状态 {}：{error}", path.display());
            return;
        }
        match truncate_agent_journal(path) {
            Ok(()) => {
                journal.events = 0;
                journal.bytes = 0;
            }
            Err(error) => eprintln!("压缩后截断 agent 日志：{error}"),
        }
    }

    fn register(
        &self,
        identity: &trit_orch::SubagentIdentity,
        task: &str,
    ) -> Result<(), AgentStoreError> {
        let mut tree = self.lock()?;
        let existed = tree.record(&identity.agent_id).is_some();
        tree.register(identity, task)
            .map_err(|_| AgentStoreError::Tree)?;
        if existed {
            return Ok(());
        }
        let Some(path) = self.state_path.as_deref() else {
            return Ok(());
        };
        let mut journal = self.lock_journal()?;
        let record = tree.record(&identity.agent_id).cloned().ok_or_else(|| {
            AgentStoreError::Io(std::io::Error::other("已登记的 agent 在内存树中缺失"))
        })?;
        let entry = AgentJournalEntry {
            seq: journal.next_seq,
            op: AgentJournalOp::Register { record },
        };
        match append_agent_journal(path, &entry) {
            Ok(bytes) => {
                journal.next_seq += 1;
                journal.events += 1;
                journal.bytes = bytes;
            }
            Err(error) => {
                // 日志没写成，撤销新身份并释放它占的活跃配额。
                tree.remove(&identity.agent_id);
                return Err(AgentStoreError::Io(error));
            }
        }
        self.maybe_compact(&tree, &mut journal);
        Ok(())
    }

    fn finish(&self, agent_id: &str, state: RemoteAgentState) -> Result<(), AgentStoreError> {
        let mut tree = self.lock()?;
        let outcome = tree.finish(agent_id, state);
        if !outcome.changed {
            return Ok(());
        }
        let Some(path) = self.state_path.as_deref() else {
            return Ok(());
        };
        let mut journal = self.lock_journal()?;
        let entry = AgentJournalEntry {
            seq: journal.next_seq,
            op: AgentJournalOp::Finish {
                agent_id: agent_id.to_owned(),
                state,
                finished_seq: outcome.finished_seq,
                evicted: outcome.evicted,
            },
        };
        let bytes = append_agent_journal(path, &entry).map_err(AgentStoreError::Io)?;
        journal.next_seq += 1;
        journal.events += 1;
        journal.bytes = bytes;
        self.maybe_compact(&tree, &mut journal);
        Ok(())
    }

    fn snapshot(&self) -> Result<Vec<RemoteAgentRecord>, AgentStoreError> {
        Ok(self.lock()?.snapshot())
    }

    fn page(
        &self,
        offset: usize,
        limit: usize,
        state: Option<RemoteAgentState>,
        after: Option<&str>,
    ) -> Result<RemoteAgentPage, AgentStoreError> {
        let mut tree = self.lock()?;
        Ok(match after {
            Some(after) => tree.page_after(Some(after), limit, state),
            None => tree.page(offset, limit, state),
        })
    }

    fn quota(&self) -> Result<RemoteAgentQuota, AgentStoreError> {
        Ok(self.lock()?.quota())
    }

    fn record(&self, agent_id: &str) -> Result<Option<RemoteAgentRecord>, AgentStoreError> {
        Ok(self.lock()?.record(agent_id).cloned())
    }
}

/// 把一个已登记身份绑定到请求生命周期：正常结束显式落终态，提前返回/panic
/// 由 Drop 落 `Aborted`，避免活跃配额永远不释放。
struct AgentLease<'a> {
    agents: &'a AgentStore,
    agent_id: String,
    finished: bool,
}

impl<'a> AgentLease<'a> {
    fn new(agents: &'a AgentStore, agent_id: &str) -> Self {
        Self {
            agents,
            agent_id: agent_id.to_owned(),
            finished: false,
        }
    }

    fn finish(&mut self, state: RemoteAgentState) {
        if let Err(AgentStoreError::Io(error)) = self.agents.finish(&self.agent_id, state) {
            eprintln!("远端 agent 状态写入失败：{error}");
        }
        self.finished = true;
    }
}

impl Drop for AgentLease<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.finish(RemoteAgentState::Aborted);
        }
    }
}

struct AgentPageQuery {
    offset: usize,
    limit: usize,
    state: Option<RemoteAgentState>,
    after: Option<String>,
}

fn parse_agent_page_query(query: &str) -> Result<AgentPageQuery, &'static str> {
    let mut offset = 0usize;
    let mut limit = DEFAULT_AGENT_PAGE_LIMIT;
    let mut state = None;
    let mut after = None;
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let Some((name, value)) = pair.split_once('=') else {
            return Err("agent 分页查询要求 key=value");
        };
        match name {
            "offset" => {
                offset = value.parse().map_err(|_| "agent 分页 offset 无效")?;
            }
            "limit" => {
                let parsed: usize = value.parse().map_err(|_| "agent 分页 limit 无效")?;
                if !(1..=MAX_AGENT_PAGE_LIMIT).contains(&parsed) {
                    return Err("agent 分页 limit 必须在 1..=1000 之间");
                }
                limit = parsed;
            }
            "state" => {
                state = Some(match value {
                    "running" => RemoteAgentState::Running,
                    "completed" => RemoteAgentState::Completed,
                    "failed" => RemoteAgentState::Failed,
                    "aborted" => RemoteAgentState::Aborted,
                    "deferred" => RemoteAgentState::Deferred,
                    _ => return Err("未知的 agent 分页 state"),
                });
            }
            "after" => {
                if AgentId::parse_hex(value).is_err() {
                    return Err("agent 分页 cursor 无效");
                }
                after = Some(value.to_owned());
            }
            _ => return Err("未知的 agent 分页查询参数"),
        }
    }
    if after.is_some() && offset != 0 {
        return Err("agent 分页的 offset 与 after 不能同时出现");
    }
    Ok(AgentPageQuery {
        offset,
        limit,
        state,
        after,
    })
}

fn agent_state_for(status: &DelegationStatus) -> RemoteAgentState {
    match status {
        DelegationStatus::Completed => RemoteAgentState::Completed,
        DelegationStatus::Failed { .. } => RemoteAgentState::Failed,
        DelegationStatus::Aborted => RemoteAgentState::Aborted,
        DelegationStatus::Deferred => RemoteAgentState::Deferred,
    }
}

/// 单次 manifest 最多列出的文件数；防止一个巨大工作区把响应撑爆。
const MAX_ARTIFACT_FILES: usize = 4096;
/// 单文件下载上限；超过直接 413，不把大文件读进内存。
const MAX_ARTIFACT_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// manifest 递归深度上限；超出后不再下钻，避免异常目录结构。
const MAX_ARTIFACT_DEPTH: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgentArtifactKind {
    Workspace,
    File,
    Stderr,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct AgentWorkspaceFile {
    path: String,
    size: u64,
    modified_unix_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct AgentWorkspaceManifest {
    agent_id: String,
    files: Vec<AgentWorkspaceFile>,
    total_bytes: u64,
    truncated: bool,
    /// true 表示单工作区模式，返回的是整个 workspace 而不是 agent 私有目录。
    shared: bool,
}

/// 解析 `/agents/<16hex>/workspace`、`/agents/<16hex>/file` 与
/// `/agents/<16hex>/stderr`。
fn parse_agent_artifact_path(path: &str) -> Option<(String, AgentArtifactKind)> {
    let rest = path.strip_prefix("/agents/")?;
    let (agent_id, tail) = rest.split_once('/')?;
    if agent_id.len() != 16 || !agent_id.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return None;
    }
    let kind = match tail {
        "workspace" => AgentArtifactKind::Workspace,
        "file" => AgentArtifactKind::File,
        "stderr" => AgentArtifactKind::Stderr,
        _ => return None,
    };
    Some((agent_id.to_string(), kind))
}

fn handle_agent_artifact(
    stream: &mut TcpStream,
    config: &RemoteServerConfig,
    agents: &AgentStore,
    agent_id: &str,
    kind: AgentArtifactKind,
    query: &str,
    range: Option<&str>,
) -> std::io::Result<()> {
    let record = match agents.record(agent_id) {
        Ok(Some(record)) => record,
        Ok(None) => return respond(stream, 404, "Not Found", "找不到 agent".as_bytes()),
        Err(_) => return respond(stream, 500, "Internal Server Error", b""),
    };
    let Some(workspace) = agent_workspace(config, &record) else {
        return respond(stream, 404, "Not Found", "未配置 workspace".as_bytes());
    };
    match kind {
        AgentArtifactKind::Workspace => {
            let manifest = match collect_workspace_manifest(
                &workspace,
                &record.agent_id,
                config.exec_workspace_root.is_none(),
            ) {
                Ok(manifest) => manifest,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return respond(stream, 404, "Not Found", "找不到 workspace".as_bytes());
                }
                Err(_) => return respond(stream, 500, "Internal Server Error", b""),
            };
            let body = match serde_json::to_vec(&manifest) {
                Ok(body) => body,
                Err(_) => return respond(stream, 500, "Internal Server Error", b""),
            };
            respond_json(stream, 200, "OK", &body)
        }
        AgentArtifactKind::File => {
            let relative = match parse_artifact_file_query(query) {
                Ok(relative) => relative,
                Err(message) => {
                    return respond(stream, 400, "Bad Request", message.as_bytes());
                }
            };
            let relative = match safe_artifact_relative(&relative) {
                Some(relative) => relative,
                None => {
                    return respond(
                        stream,
                        400,
                        "Bad Request",
                        "不安全的 artifact 路径".as_bytes(),
                    );
                }
            };
            let root = match workspace.canonicalize() {
                Ok(root) => root,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return respond(stream, 404, "Not Found", "找不到 workspace".as_bytes());
                }
                Err(_) => return respond(stream, 500, "Internal Server Error", b""),
            };
            let target = match workspace.join(&relative).canonicalize() {
                Ok(target) => target,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return respond(stream, 404, "Not Found", "找不到 artifact".as_bytes());
                }
                Err(_) => return respond(stream, 500, "Internal Server Error", b""),
            };
            if !target.starts_with(&root) {
                return respond(
                    stream,
                    403,
                    "Forbidden",
                    "artifact 逃出 workspace".as_bytes(),
                );
            }
            let metadata = match std::fs::metadata(&target) {
                Ok(metadata) => metadata,
                Err(_) => return respond(stream, 404, "Not Found", "找不到 artifact".as_bytes()),
            };
            if !metadata.is_file() {
                return respond(stream, 400, "Bad Request", "artifact 不是文件".as_bytes());
            }
            if metadata.len() > MAX_ARTIFACT_FILE_BYTES {
                return respond(stream, 413, "Payload Too Large", "artifact 过大".as_bytes());
            }
            let total = metadata.len();
            let range = match range {
                Some(value) => match parse_artifact_range(value, total) {
                    Ok(range) => range,
                    Err(()) => return respond(stream, 400, "Bad Request", b"invalid Range"),
                },
                None => ArtifactRange::Full,
            };
            match range {
                ArtifactRange::Full => {
                    let end = total.saturating_sub(1);
                    respond_file_slice(stream, 200, &target, 0, end, total, false)
                }
                ArtifactRange::Partial { start, end } => {
                    respond_file_slice(stream, 206, &target, start, end, total, true)
                }
                ArtifactRange::Unsatisfiable => respond_range_unsatisfiable(stream, total),
            }
        }
        AgentArtifactKind::Stderr => {
            // 服务端自己知道当前是 per-agent 工作区还是单 `--workspace` 模式，
            // 主计算机不需要猜日志落在哪个相对路径。
            let sidecar = if config.exec_workspace_root.is_some() {
                workspace.join("stderr.log")
            } else {
                workspace
                    .join(".agent-stderr")
                    .join(format!("{}.log", record.agent_id))
            };
            let metadata = match std::fs::symlink_metadata(&sidecar) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return respond(stream, 404, "Not Found", "找不到 stderr".as_bytes());
                }
                Err(_) => return respond(stream, 500, "Internal Server Error", b""),
            };
            if crate::tools::is_reparse_point(&metadata) {
                return respond(stream, 403, "Forbidden", "stderr 是符号链接".as_bytes());
            }
            if !metadata.is_file() {
                return respond(stream, 400, "Bad Request", "stderr 不是文件".as_bytes());
            }
            if metadata.len() > MAX_ARTIFACT_FILE_BYTES {
                return respond(stream, 413, "Payload Too Large", "stderr 过大".as_bytes());
            }
            // 单工作区模式的 `.agent-stderr` 也可能是指向工作区外的符号链接；
            // 规范化后必须仍在 workspace 内，和 file 端点同一套边界。
            let root = match workspace.canonicalize() {
                Ok(root) => root,
                Err(_) => return respond(stream, 500, "Internal Server Error", b""),
            };
            let target = match sidecar.canonicalize() {
                Ok(target) => target,
                Err(_) => return respond(stream, 404, "Not Found", "找不到 stderr".as_bytes()),
            };
            if !target.starts_with(&root) {
                return respond(stream, 403, "Forbidden", "stderr 逃出 workspace".as_bytes());
            }
            let body = match std::fs::read(&target) {
                Ok(body) => body,
                Err(_) => return respond(stream, 500, "Internal Server Error", b""),
            };
            respond_bytes(stream, 200, "OK", "text/plain; charset=utf-8", &body)
        }
    }
}

/// 根据存档中的 task 和 agent_id 重建工作区目录；没有配置 workspace 根时返回 None。
fn agent_workspace(config: &RemoteServerConfig, record: &RemoteAgentRecord) -> Option<PathBuf> {
    if let Some(root) = config.exec_workspace_root.as_deref() {
        let agent = safe_scope_component(&record.agent_id).ok()?;
        let task = safe_task_component(&record.task).ok()?;
        let mut path = root.to_path_buf();
        path.push(agent);
        path.push(task);
        return Some(path);
    }
    config.artifact_workspace.clone()
}

fn collect_workspace_manifest(
    workspace: &Path,
    agent_id: &str,
    shared: bool,
) -> std::io::Result<AgentWorkspaceManifest> {
    let mut files = Vec::new();
    let mut total_bytes = 0u64;
    let mut truncated = false;
    collect_workspace_dir(
        workspace,
        workspace,
        0,
        &mut files,
        &mut total_bytes,
        &mut truncated,
    )?;
    files.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(AgentWorkspaceManifest {
        agent_id: agent_id.to_string(),
        files,
        total_bytes,
        truncated,
        shared,
    })
}

fn collect_workspace_dir(
    root: &Path,
    dir: &Path,
    depth: usize,
    files: &mut Vec<AgentWorkspaceFile>,
    total_bytes: &mut u64,
    truncated: &mut bool,
) -> std::io::Result<()> {
    if depth > MAX_ARTIFACT_DEPTH || files.len() >= MAX_ARTIFACT_FILES {
        *truncated = true;
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = std::fs::symlink_metadata(&path)?;
        if crate::tools::is_reparse_point(&metadata) {
            continue;
        }
        if metadata.is_dir() {
            collect_workspace_dir(root, &path, depth + 1, files, total_bytes, truncated)?;
            if *truncated {
                return Ok(());
            }
            continue;
        }
        if !metadata.is_file() {
            continue;
        }
        if files.len() >= MAX_ARTIFACT_FILES {
            *truncated = true;
            return Ok(());
        }
        let relative = path
            .strip_prefix(root)
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "path escape"))?;
        let relative = relative
            .components()
            .filter_map(|component| match component {
                Component::Normal(value) => Some(value.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/");
        if relative.is_empty() {
            continue;
        }
        let modified_unix_ms = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_millis() as u64)
            .unwrap_or(0);
        *total_bytes = total_bytes.saturating_add(metadata.len());
        files.push(AgentWorkspaceFile {
            path: relative,
            size: metadata.len(),
            modified_unix_ms,
        });
    }
    Ok(())
}

fn parse_artifact_file_query(query: &str) -> Result<String, String> {
    let mut path = None;
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key != "path" {
            return Err("只接受 path= 参数".into());
        }
        let decoded = percent_decode(value).ok_or_else(|| "百分号编码无效".to_string())?;
        if path.replace(decoded).is_some() {
            return Err("path= 只能出现一次".into());
        }
    }
    path.ok_or_else(|| "missing path=".into())
}

fn percent_decode(value: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(value.len());
    let mut chars = value.bytes();
    while let Some(byte) = chars.next() {
        match byte {
            b'%' => {
                let first = chars.next()?;
                let second = chars.next()?;
                let high = (first as char).to_digit(16)? as u8;
                let low = (second as char).to_digit(16)? as u8;
                bytes.push((high << 4) | low);
            }
            b'+' => bytes.push(b' '),
            _ => bytes.push(byte),
        }
    }
    String::from_utf8(bytes).ok()
}

fn safe_artifact_relative(value: &str) -> Option<PathBuf> {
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
    if clean.as_os_str().is_empty() {
        None
    } else {
        Some(clean)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArtifactRange {
    Full,
    Partial { start: u64, end: u64 },
    Unsatisfiable,
}

/// 只接受单段 `Range: bytes=...`，用于文件端点断点续传。
///
/// `bytes=<start>-`、`bytes=<start>-<end>`、`bytes=-<suffix>` 都支持；
/// 多段、缺单位或非数字按 400 处理，越界按 416 处理。
fn parse_artifact_range(value: &str, total: u64) -> Result<ArtifactRange, ()> {
    let spec = value.strip_prefix("bytes=").ok_or(())?;
    if spec.contains(',') {
        return Err(());
    }
    let (start, end) = spec.split_once('-').ok_or(())?;
    let start = start.trim();
    let end = end.trim();
    if start.is_empty() {
        let suffix: u64 = end.parse().map_err(|_| ())?;
        if suffix == 0 || total == 0 {
            return Ok(ArtifactRange::Unsatisfiable);
        }
        let start = total.saturating_sub(suffix);
        return Ok(ArtifactRange::Partial {
            start,
            end: total - 1,
        });
    }
    let start: u64 = start.parse().map_err(|_| ())?;
    if start >= total {
        return Ok(ArtifactRange::Unsatisfiable);
    }
    let end = if end.is_empty() {
        total - 1
    } else {
        end.parse::<u64>().map_err(|_| ())?.min(total - 1)
    };
    if end < start {
        return Ok(ArtifactRange::Unsatisfiable);
    }
    Ok(ArtifactRange::Partial { start, end })
}

fn respond_file_slice(
    stream: &mut TcpStream,
    code: u16,
    path: &Path,
    start: u64,
    end: u64,
    total: u64,
    partial: bool,
) -> std::io::Result<()> {
    let reason = if partial { "Partial Content" } else { "OK" };
    let length = if total == 0 {
        0
    } else {
        end.saturating_sub(start).saturating_add(1)
    };
    write!(
        stream,
        "HTTP/1.1 {code} {reason}\r\nContent-Type: application/octet-stream\r\n\
         Content-Length: {length}\r\nAccept-Ranges: bytes\r\n"
    )?;
    if partial {
        write!(stream, "Content-Range: bytes {start}-{end}/{total}\r\n")?;
    }
    write!(stream, "Connection: close\r\n\r\n")?;
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    std::io::copy(&mut file.take(length), stream)?;
    stream.flush()
}

fn respond_range_unsatisfiable(stream: &mut TcpStream, total: u64) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Type: application/octet-stream\r\n\
         Content-Length: 0\r\nAccept-Ranges: bytes\r\n\
         Content-Range: bytes */{total}\r\nConnection: close\r\n\r\n"
    )?;
    stream.flush()
}

/// 处理一个连接：解析请求头 → 鉴权 → 读一帧 → 幂等查缓存/执行 → 回一帧 → 关闭。
#[allow(clippy::too_many_arguments)]
fn handle(
    mut stream: TcpStream,
    config: &RemoteServerConfig,
    auth: Option<&[u8; AUTH_DIGEST_LEN]>,
    cache: &ResponseCache,
    cancels: &ActiveCancels,
    gates: &KeyGates,
    executions: &AtomicU64,
    agents: &AgentStore,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let mut reader = BufReader::new(DeadlineStream::new(
        stream.try_clone()?,
        config.request_read_timeout,
    )?);

    let request_line = match read_http_line(&mut reader, MAX_HEADER_LINE_BYTES) {
        Ok(Some(line)) => line,
        Ok(None) | Err(HeaderReadError::Invalid) => {
            return respond(&mut stream, 400, "Bad Request", b"");
        }
        Err(HeaderReadError::TooLarge) => {
            respond(&mut stream, 431, "Request Header Fields Too Large", b"")?;
            finish_early_rejection(&mut stream);
            return Ok(());
        }
        Err(HeaderReadError::Io(error)) if is_timeout(&error) => {
            return respond(&mut stream, 408, "Request Timeout", b"");
        }
        Err(HeaderReadError::Io(error)) => return Err(error),
    };
    let mut header_bytes = request_line.len();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    if method.is_empty() || target.is_empty() {
        return respond(&mut stream, 400, "Bad Request", b"");
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let is_health = method == "GET" && path == HEALTH_PATH;
    let is_agents = method == "GET" && path == AGENTS_PATH;
    let is_quota = method == "GET" && path == AGENT_QUOTA_PATH;
    let is_page = method == "GET" && path == AGENT_PAGE_PATH;
    let artifact = (method == "GET")
        .then(|| parse_agent_artifact_path(path))
        .flatten();
    if method != "POST" && !is_health && !is_agents && !is_quota && !is_page && artifact.is_none() {
        return respond(&mut stream, 405, "Method Not Allowed", b"");
    }

    let mut content_length: Option<usize> = None;
    let mut authorization: Option<String> = None;
    let mut idempotency: Option<String> = None;
    let mut origin: Option<String> = None;
    let mut range: Option<String> = None;
    let mut header_count = 0;
    loop {
        let line = match read_http_line(&mut reader, MAX_HEADER_LINE_BYTES) {
            Ok(Some(line)) => line,
            Ok(None) | Err(HeaderReadError::Invalid) => {
                return respond(&mut stream, 400, "Bad Request", b"");
            }
            Err(HeaderReadError::TooLarge) => {
                respond(&mut stream, 431, "Request Header Fields Too Large", b"")?;
                finish_early_rejection(&mut stream);
                return Ok(());
            }
            Err(HeaderReadError::Io(error)) if is_timeout(&error) => {
                return respond(&mut stream, 408, "Request Timeout", b"");
            }
            Err(HeaderReadError::Io(error)) => return Err(error),
        };
        header_count += 1;
        header_bytes = header_bytes.saturating_add(line.len());
        if header_count > MAX_HEADERS || header_bytes > MAX_HEADER_BYTES {
            return respond(&mut stream, 431, "Request Header Fields Too Large", b"");
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        let Some((name, value)) = trimmed.split_once(':') else {
            return respond(&mut stream, 400, "Bad Request", b"");
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        match name.as_str() {
            "content-length" => match value.parse::<usize>() {
                Ok(length) => content_length = Some(length),
                Err(_) => return respond(&mut stream, 400, "Bad Request", b""),
            },
            "authorization" => authorization = Some(value.to_string()),
            "x-trit-idempotency" => idempotency = Some(value.to_string()),
            "origin" => origin = Some(value.to_string()),
            "range" => range = Some(value.to_string()),
            _ => {}
        }
    }

    if let Some(expected) = auth {
        // 启动时缓存期望头的 SHA-256 摘要；比较固定长度摘要，避免逐字节提前返回。
        if !authorization_matches(authorization.as_deref(), expected) {
            return respond(&mut stream, 401, "Unauthorized", b"");
        }
    }

    // 浏览器对跨源 POST 总会带 Origin；本协议没有浏览器客户端。拒绝所有带
    // Origin 的请求，避免本机端口被任意网页通过 DNS rebinding / no-cors 触发。
    if origin.is_some() {
        respond(&mut stream, 403, "Forbidden", b"")?;
        // 客户端此时可能还在发送 body；直接关闭会触发 RST，把 403 一起丢掉
        // （macOS 尤其明显）。先排空入站数据再关闭。
        finish_early_rejection(&mut stream);
        return Ok(());
    }

    if is_health {
        // 只报存活与鉴权通过；不派发任务、不读取/登记幂等状态。
        return respond(&mut stream, 200, "OK", b"");
    }

    if is_agents {
        // 只读身份快照；不读任务帧、不执行、不登记幂等状态。
        let snapshot = match agents.snapshot() {
            Ok(snapshot) => snapshot,
            Err(_) => return respond(&mut stream, 500, "Internal Server Error", b""),
        };
        let body = match serde_json::to_vec(&snapshot) {
            Ok(body) => body,
            Err(_) => return respond(&mut stream, 500, "Internal Server Error", b""),
        };
        return respond_json(&mut stream, 200, "OK", &body);
    }

    if is_quota {
        // 只读配额；派发前校验实际 max_agents，不读任务帧。
        let quota = match agents.quota() {
            Ok(quota) => quota,
            Err(_) => return respond(&mut stream, 500, "Internal Server Error", b""),
        };
        let body = match serde_json::to_vec(&quota) {
            Ok(body) => body,
            Err(_) => return respond(&mut stream, 500, "Internal Server Error", b""),
        };
        return respond_json(&mut stream, 200, "OK", &body);
    }

    if is_page {
        // 分页/过滤只影响传输量，不读任务帧，也不改变身份表。
        let page_query = match parse_agent_page_query(query) {
            Ok(page) => page,
            Err(message) => {
                return respond(&mut stream, 400, "Bad Request", message.as_bytes());
            }
        };
        let page = match agents.page(
            page_query.offset,
            page_query.limit,
            page_query.state,
            page_query.after.as_deref(),
        ) {
            Ok(page) => page,
            Err(_) => return respond(&mut stream, 500, "Internal Server Error", b""),
        };
        let body = match serde_json::to_vec(&page) {
            Ok(body) => body,
            Err(_) => return respond(&mut stream, 500, "Internal Server Error", b""),
        };
        return respond_json(&mut stream, 200, "OK", &body);
    }

    if let Some((agent_id, kind)) = artifact {
        return handle_agent_artifact(
            &mut stream,
            config,
            agents,
            &agent_id,
            kind,
            query,
            range.as_deref(),
        );
    }

    let Some(length) = content_length else {
        return respond(&mut stream, 411, "Length Required", b"");
    };
    if length > MAX_FRAME_BYTES + 4 {
        return respond(&mut stream, 413, "Payload Too Large", b"");
    }

    if path == CANCEL_PATH {
        if length != 0 {
            return respond(&mut stream, 400, "Bad Request", b"");
        }
        let Some(key) = idempotency.as_deref() else {
            return respond(&mut stream, 400, "Bad Request", b"");
        };
        // 未知键与重复取消都是 no-op；鉴权已在上面完成。
        cancels.cancel(key);
        return respond(&mut stream, 204, "No Content", b"");
    }

    let mut body = vec![0u8; length];
    if let Err(error) = reader.read_exact(&mut body) {
        if error.kind() == std::io::ErrorKind::UnexpectedEof {
            return respond(&mut stream, 400, "Bad Request", b"");
        }
        if is_timeout(&error) {
            return respond(&mut stream, 408, "Request Timeout", b"");
        }
        return Err(error);
    }

    let request: SubagentRequest = match decode_frame(&mut body) {
        Ok(Some(request)) => request,
        Ok(None) | Err(_) => return respond(&mut stream, 400, "Bad Request", b""),
    };
    // 可选身份字段：带了就必须是合法格式；旧节点不带时不影响兼容。
    if let Some(identity) = request.identity.as_ref()
        && identity.validate().is_err()
    {
        return respond(&mut stream, 400, "Bad Request", b"");
    }

    // 幂等键必须与帧里的 task@epoch 一致；可选 `<scope>|` 前缀用于隔离不同计划。
    let frame_key = format!("{}@{}", request.task, request.epoch);
    let (key, scope) = match idempotency.as_deref() {
        None => (frame_key, None),
        Some(value) => match idempotency_scope(value, &request.task, request.epoch) {
            Ok(scope) => (value.to_string(), scope.map(str::to_string)),
            Err(_) => return respond(&mut stream, 400, "Bad Request", b""),
        },
    };
    let dedupe = idempotency.is_some();
    // 幂等键核对通过后才登记身份：坏键不会在树里留下幽灵节点。
    let mut agent_lease = if let Some(identity) = request.identity.as_ref() {
        match agents.register(identity, &request.task) {
            Ok(()) => {}
            Err(AgentStoreError::Tree) => {
                return respond(&mut stream, 400, "Bad Request", b"");
            }
            Err(AgentStoreError::Io(error)) => {
                eprintln!("远端 agent 状态写入失败：{error}");
                return respond(&mut stream, 500, "Internal Server Error", b"");
            }
        }
        Some(AgentLease::new(agents, &identity.agent_id))
    } else {
        None
    };
    let _cancel_scope = dedupe.then(|| cancels.scope(&key));
    // 即使没有幂等键也保留一个本地取消令牌，执行时限与 Exec 子进程共用它。
    let token = _cancel_scope
        .as_ref()
        .map(|scope| scope.token().clone())
        .unwrap_or_default();
    let timed_out = Arc::new(AtomicBool::new(false));
    let request_deadline = config.exec_timeout.map(|timeout| Instant::now() + timeout);
    let _deadline = request_deadline.and_then(|deadline| {
        start_execution_deadline(
            deadline.saturating_duration_since(Instant::now()),
            token.clone(),
            Arc::clone(&timed_out),
        )
    });
    // 无共享账本时，同键请求先在端点内排队：只让第一个执行，其余等待后回放缓存。
    // 等待受执行时限约束；没配时限时用 KEY_GATE_WAIT 兜底，避免无限挂住连接。
    let gate_deadline = request_deadline.unwrap_or_else(|| Instant::now() + KEY_GATE_WAIT);
    let _gate_guard = if dedupe && config.ledger.is_none() {
        match gates.acquire(&key, &token, gate_deadline) {
            Ok(guard) => Some(guard),
            Err(GateError::Cancelled) => {
                return if timed_out.load(Ordering::SeqCst) {
                    respond_aborted_deadline(&mut stream, &request)
                } else {
                    respond_aborted(&mut stream, &request)
                };
            }
            Err(GateError::Deadline) => {
                return if request_deadline.is_some() {
                    respond_aborted_deadline(&mut stream, &request)
                } else {
                    respond(&mut stream, 503, "Service Unavailable", b"")
                };
            }
            Err(GateError::Capacity) => {
                return respond(&mut stream, 503, "Service Unavailable", b"");
            }
        }
    } else {
        None
    };
    let mut ledger_owned = false;
    let mut ledger_lease: Option<String> = None;
    let mut ledger_pending_ttl: Option<Duration> = None;
    if dedupe {
        if let Some(endpoint) = config.ledger.as_ref() {
            // 账本是跨机权威：先 claim，再执行；等待期内轮询完成响应与取消。
            let deadline = std::time::Instant::now() + Duration::from_secs(endpoint.timeout_secs);
            loop {
                if token.is_cancelled() {
                    // 等待账本期间也可能是 deadline 触发：保留超预算标记，
                    // 否则调度层会把健康节点误判成故障。
                    return if timed_out.load(Ordering::SeqCst) {
                        respond_aborted_deadline(&mut stream, &request)
                    } else {
                        respond_aborted(&mut stream, &request)
                    };
                }
                match remote_ledger::claim_with_ttl(endpoint, &key) {
                    Ok((Claim::New { lease }, ttl)) => {
                        ledger_owned = true;
                        ledger_lease = Some(lease);
                        ledger_pending_ttl = ttl;
                        break;
                    }
                    Ok((Claim::Done(frame), _)) => return respond(&mut stream, 200, "OK", &frame),
                    Ok((Claim::Pending, _)) => {
                        if std::time::Instant::now() >= deadline {
                            return respond(&mut stream, 409, "Conflict", b"");
                        }
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    Err(_) => return respond(&mut stream, 503, "Service Unavailable", b""),
                }
            }
        } else if let Some(cached) = cache.lock().ok().and_then(|mut guard| {
            guard
                .get(&key, config.cache_ttl)
                .map(|cached| cached.frame.clone())
        }) {
            drop(_gate_guard);
            return respond(&mut stream, 200, "OK", &cached);
        }
    }

    let lease_lost = Arc::new(AtomicBool::new(false));
    let _heartbeat = if ledger_owned {
        match (config.ledger.as_ref(), ledger_lease.as_deref()) {
            (Some(endpoint), Some(lease)) => {
                // 续租间隔必须明显小于占位 TTL，否则占位过期被别的节点接管后本机要等
                // 下一个心跳才发现。CLI 上的两个值分属不同进程，本地无从校验，只能
                // 按账本在 /claim 回传的 TTL 自校正。
                let renew_interval = match ledger_pending_ttl {
                    Some(ttl) => config
                        .ledger_renew_interval
                        .min(ttl / 2)
                        .max(Duration::from_millis(50)),
                    None => config.ledger_renew_interval,
                };
                start_ledger_heartbeat(
                    endpoint.clone(),
                    key.clone(),
                    lease.to_string(),
                    renew_interval,
                    token.clone(),
                    Arc::clone(&lease_lost),
                )
            }
            _ => None,
        }
    } else {
        None
    };

    executions.fetch_add(1, Ordering::SeqCst);
    let cancelled = if config.sleep_ms > 0 {
        sleep_unless_cancelled(config.sleep_ms, Some(&token))
    } else {
        token.is_cancelled()
    };

    let (status, content, tokens, model, usage, stderr) = if cancelled {
        (DelegationStatus::Aborted, Vec::new(), 0, None, None, None)
    } else {
        match config.mode {
            RemoteMode::Echo => (
                DelegationStatus::Completed,
                format!("远端回显 {}@{}", request.task, request.epoch).into_bytes(),
                0,
                None,
                None,
                None,
            ),
            RemoteMode::Fail => (
                DelegationStatus::Failed {
                    message: "远端回显被配置为失败".into(),
                },
                format!("远端回显 {}@{}", request.task, request.epoch).into_bytes(),
                0,
                None,
                None,
                None,
            ),
            RemoteMode::Silent => {
                if lease_lost.load(Ordering::SeqCst) || timed_out.load(Ordering::SeqCst) {
                    (DelegationStatus::Aborted, Vec::new(), 0, None, None, None)
                } else {
                    // Silent 只表示不回响应体，任务本身已成功；先落 Completed，
                    // 避免 Drop 把正常完成的 agent 误记成 Aborted。
                    if let Some(lease) = agent_lease.as_mut() {
                        lease.finish(RemoteAgentState::Completed);
                    }
                    return respond(&mut stream, 200, "OK", b"");
                }
            }
            RemoteMode::Exec => {
                let Some(exec) = config.exec.as_ref() else {
                    return respond(&mut stream, 500, "Internal Server Error", b"");
                };
                match exec_for_request(
                    exec,
                    config.exec_workspace_root.as_deref(),
                    &request.task,
                    scope.as_deref(),
                    request
                        .identity
                        .as_ref()
                        .map(|identity| identity.agent_id.as_str()),
                ) {
                    Ok(exec) => {
                        let reply = run_subagent_reply_cancellable(&exec, &request, &token);
                        match reply {
                            Ok(reply) => (
                                reply.result.status,
                                reply.content,
                                reply.result.tokens,
                                reply.model,
                                reply.usage,
                                reply.stderr,
                            ),
                            Err(error) => (
                                DelegationStatus::Failed {
                                    message: error.to_string(),
                                },
                                Vec::new(),
                                0,
                                None,
                                None,
                                None,
                            ),
                        }
                    }
                    Err(message) => (
                        DelegationStatus::Failed { message },
                        Vec::new(),
                        0,
                        None,
                        None,
                        None,
                    ),
                }
            }
        }
    };
    let lease_lost_now = lease_lost.load(Ordering::SeqCst);
    let timed_out_now = timed_out.load(Ordering::SeqCst);
    let aborted_now = lease_lost_now || timed_out_now;
    let (status, content, tokens, model, usage, stderr) = if aborted_now {
        (DelegationStatus::Aborted, Vec::new(), 0, None, None, None)
    } else {
        (status, content, tokens, model, usage, stderr)
    };
    if let (Some(stderr), Some(path)) = (
        stderr.as_deref(),
        request_log_path(config, &request, scope.as_deref()),
    ) {
        // 日志 sidecar 是尽力而为：写失败不影响任务回包，下一次读取会 404。
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, stderr);
    }
    let agent_state = agent_state_for(&status);
    let response = SubagentResponse {
        task: request.task.clone(),
        epoch: request.epoch,
        status,
        content,
        tokens,
        model,
        usage,
        dissent: None,
    };
    let frame = match encode_frame(&response) {
        Ok(frame) => frame,
        Err(_) => return respond(&mut stream, 500, "Internal Server Error", b""),
    };
    // 租约失效或本机执行超时：都不登记完成，避免把放弃/失败写成权威结果。
    if !aborted_now
        && ledger_owned
        && let Some(endpoint) = config.ledger.as_ref()
    {
        // 执行后必须用当前持有者令牌登记；令牌失效时回 Aborted + 标记，让调度方
        // 等待当前持有者的结果，而不是继续返回本机的旧结果。
        let Some(lease) = ledger_lease.as_deref() else {
            return respond(&mut stream, 503, "Service Unavailable", b"");
        };
        match remote_ledger::complete_checked(endpoint, &key, lease, &frame) {
            Ok(()) => {}
            Err(remote_ledger::CompleteError::LeaseLost) => {
                return respond_aborted_lease_lost(&mut stream, &request);
            }
            Err(_) => return respond(&mut stream, 503, "Service Unavailable", b""),
        }
    }
    if let Some(lease) = agent_lease.as_mut() {
        lease.finish(agent_state);
    }
    if dedupe
        && !ledger_owned
        && !timed_out_now
        && let Ok(mut guard) = cache.lock()
    {
        guard.insert(key, frame.clone(), config.max_cache_bytes, config.cache_ttl);
    }
    drop(_gate_guard);
    if lease_lost_now {
        return respond_lease_lost(&mut stream, &frame);
    }
    if timed_out_now {
        return respond_deadline_exceeded(&mut stream, &frame);
    }
    respond(&mut stream, 200, "OK", &frame)
}

/// 根据可选的 workspace 根、task 和不安全的外部输入重建目录；所有片段都走
/// 同一套 `safe_task_component` / `safe_scope_component` 校验。
fn request_workspace_from(
    root: Option<&Path>,
    task: &str,
    scope: Option<&str>,
    agent_id: Option<&str>,
) -> Result<Option<PathBuf>, String> {
    let Some(root) = root else {
        return Ok(None);
    };
    let component = safe_task_component(task)?;
    let scope_component = agent_id.or(scope).map(safe_scope_component).transpose()?;
    let mut path = root.to_path_buf();
    if let Some(scope) = scope_component.as_deref() {
        path.push(scope);
    }
    path.push(&component);
    Ok(Some(path))
}

fn request_log_path(
    config: &RemoteServerConfig,
    request: &trit_orch::SubagentRequest,
    scope: Option<&str>,
) -> Option<PathBuf> {
    let identity = request.identity.as_ref();
    if config.exec_workspace_root.is_some() {
        return request_workspace_from(
            config.exec_workspace_root.as_deref(),
            &request.task,
            scope,
            identity.map(|identity| identity.agent_id.as_str()),
        )
        .ok()
        .flatten()
        .map(|workspace| workspace.join("stderr.log"));
    }
    // 单工作区模式没有 per-agent 目录，日志写到隐藏子目录，避免多个 agent 互相覆盖。
    let agent = safe_scope_component(identity?.agent_id.as_str()).ok()?;
    Some(
        config
            .artifact_workspace
            .as_ref()?
            .join(".agent-stderr")
            .join(format!("{agent}.log")),
    )
}

/// 把 `{task}` / `{workspace}` 占位符按请求展开；配了 workspace 根时先建目录。
/// 带身份时目录固定为 `<root>/<agent_id>/<task>`（agent 工作区可被 artifact 端点定位）；
/// 旧请求没有身份时才回退到 `<root>/<scope>/<task>` 或 `<root>/<task>`。
fn exec_for_request(
    config: &SubagentProcessConfig,
    workspace_root: Option<&Path>,
    task: &str,
    scope: Option<&str>,
    agent_id: Option<&str>,
) -> Result<SubagentProcessConfig, String> {
    let uses_task = config.args.iter().any(|arg| arg.contains("{task}"));
    let uses_workspace = config.args.iter().any(|arg| arg.contains("{workspace}"));
    if !uses_task && !uses_workspace && workspace_root.is_none() {
        return Ok(config.clone());
    }
    let component = safe_task_component(task)?;
    let scope_component = agent_id.or(scope).map(safe_scope_component).transpose()?;
    let workspace = workspace_root.map(|root| {
        let mut path = root.to_path_buf();
        if let Some(scope) = scope_component.as_deref() {
            path.push(scope);
        }
        path.push(&component);
        path
    });
    if uses_workspace && workspace.is_none() {
        return Err("exec args use {workspace} but no workspace root is configured".into());
    }
    if let Some(workspace) = workspace.as_deref() {
        std::fs::create_dir_all(workspace).map_err(|error| {
            format!("create per-task workspace {}: {error}", workspace.display())
        })?;
    }
    let mut materialized = config.clone();
    materialized.args = config
        .args
        .iter()
        .map(|arg| {
            let mut arg = arg.replace("{task}", &component);
            if let Some(workspace) = workspace.as_deref() {
                arg = arg.replace("{workspace}", &workspace.to_string_lossy());
            }
            arg
        })
        .collect();
    Ok(materialized)
}

/// 只允许单段、无路径分隔符的任务 ID 作为目录名，拒绝 `.` / `..`。
fn safe_task_component(task: &str) -> Result<String, String> {
    if task.is_empty() || task == "." || task == ".." {
        return Err(format!(
            "task id {task:?} is not a safe workspace directory"
        ));
    }
    if task.ends_with('.') {
        return Err(format!(
            "task id {task:?} ends with a dot and is not a safe workspace directory"
        ));
    }
    if crate::remote_subagent::is_reserved_namespace_component(task) {
        return Err(format!(
            "task id {task:?} is a reserved workspace directory"
        ));
    }
    if !task
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return Err(format!(
            "task id {task:?} contains characters unsafe for a workspace directory"
        ));
    }
    Ok(task.to_string())
}

/// 校验从幂等键里解析出的计划作用域，作为路径段使用。
fn safe_scope_component(scope: &str) -> Result<String, String> {
    if scope.len() > crate::remote_subagent::MAX_IDEMPOTENCY_SCOPE_LEN
        || !crate::remote_subagent::is_safe_namespace_component(scope)
    {
        return Err(format!(
            "idempotency scope {scope:?} is not a safe workspace directory"
        ));
    }
    Ok(scope.to_string())
}

/// 分片睡眠，取消置位时立即返回 `true`。
fn sleep_unless_cancelled(ms: u64, token: Option<&CancelToken>) -> bool {
    let deadline = Instant::now() + Duration::from_millis(ms);
    loop {
        if token.is_some_and(CancelToken::is_cancelled) {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::sleep((deadline - now).min(CANCEL_CHECK_STEP));
    }
}

/// 未开始执行就被取消：回一个合法 `Aborted` 帧，而不是空体。
fn respond_aborted(stream: &mut TcpStream, request: &SubagentRequest) -> std::io::Result<()> {
    let frame = aborted_frame(request)?;
    respond(stream, 200, "OK", &frame)
}

/// 租约在完成登记时才发现失效：同样回 `Aborted`，但带“不是节点故障”的标记。
fn respond_aborted_lease_lost(
    stream: &mut TcpStream,
    request: &SubagentRequest,
) -> std::io::Result<()> {
    let frame = aborted_frame(request)?;
    respond_lease_lost(stream, &frame)
}

/// 执行时限在账本等待期到点：回带超预算标记的合法 `Aborted`。
fn respond_aborted_deadline(
    stream: &mut TcpStream,
    request: &SubagentRequest,
) -> std::io::Result<()> {
    let frame = aborted_frame(request)?;
    respond_deadline_exceeded(stream, &frame)
}

fn aborted_frame(request: &SubagentRequest) -> std::io::Result<Vec<u8>> {
    let response = SubagentResponse {
        task: request.task.clone(),
        epoch: request.epoch,
        status: DelegationStatus::Aborted,
        content: Vec::new(),
        tokens: 0,
        model: None,
        usage: None,
        dissent: None,
    };
    encode_frame(&response).map_err(std::io::Error::other)
}

/// 租约被接管后返回合法 `Aborted` 帧，并标记“不是节点故障”。
fn respond_lease_lost(stream: &mut TcpStream, body: &[u8]) -> std::io::Result<()> {
    respond_flagged_aborted(stream, body, LEASE_LOST_HEADER)
}

/// 执行时限到点后返回合法 `Aborted` 帧，并标记“节点健康、请求超预算”。
fn respond_deadline_exceeded(stream: &mut TcpStream, body: &[u8]) -> std::io::Result<()> {
    respond_flagged_aborted(stream, body, DEADLINE_EXCEEDED_HEADER)
}

fn respond_flagged_aborted(
    stream: &mut TcpStream,
    body: &[u8],
    header: &str,
) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\n{header}: 1\r\nConnection: close\r\n\r\n",
        crate::remote_subagent::FRAME_CONTENT_TYPE,
        body.len()
    )?;
    stream.write_all(body)?;
    stream.flush()
}

/// 写一个带长度与 `Connection: close` 的 JSON 响应。
fn respond_json(
    stream: &mut TcpStream,
    code: u16,
    reason: &str,
    body: &[u8],
) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)?;
    stream.flush()
}

/// 写一个带长度与 `Connection: close` 的响应。
fn respond(stream: &mut TcpStream, code: u16, reason: &str, body: &[u8]) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        crate::remote_subagent::FRAME_CONTENT_TYPE,
        body.len()
    )?;
    stream.write_all(body)?;
    stream.flush()
}

fn respond_bytes(
    stream: &mut TcpStream,
    code: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_loopback_bind_without_token_is_rejected_before_listen() {
        let error = match RemoteServer::bind(RemoteServerConfig::new("0.0.0.0:0")) {
            Ok(_) => panic!("0.0.0.0 without a token must not bind"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("non-loopback bind requires"));
    }

    #[test]
    fn empty_token_is_rejected() {
        let error =
            match RemoteServer::bind(RemoteServerConfig::new("127.0.0.1:0").with_token("  ")) {
                Ok(_) => panic!("empty token must not bind"),
                Err(error) => error,
            };
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("must not be empty"));
    }

    #[test]
    fn agent_page_query_defaults_and_parses_filters() {
        let query = parse_agent_page_query("").unwrap();
        assert_eq!(query.offset, 0);
        assert_eq!(query.limit, DEFAULT_AGENT_PAGE_LIMIT);
        assert!(query.state.is_none());
        assert!(query.after.is_none());

        let query = parse_agent_page_query("offset=1&limit=7&state=aborted").unwrap();
        assert_eq!(query.offset, 1);
        assert_eq!(query.limit, 7);
        assert_eq!(query.state, Some(RemoteAgentState::Aborted));
        assert!(query.after.is_none());

        let query =
            parse_agent_page_query("after=0001000b00000001&limit=7&state=completed").unwrap();
        assert_eq!(query.offset, 0);
        assert_eq!(query.limit, 7);
        assert_eq!(query.state, Some(RemoteAgentState::Completed));
        assert_eq!(query.after.as_deref(), Some("0001000b00000001"));
    }

    #[test]
    fn agent_page_query_rejects_bad_values() {
        for query in [
            "limit=0",
            "limit=1001",
            "offset=x",
            "state=unknown",
            "other=1",
            "limit",
            "after=not-hex",
            "after=0001000b00000001&offset=2",
        ] {
            assert!(parse_agent_page_query(query).is_err(), "{query} 必须被拒绝");
        }
    }

    #[test]
    fn agent_state_file_is_single_writer() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "trit-agent-store-lock-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agents.json");

        let first = AgentStore::new(10, None, Some(path.clone())).unwrap();
        let error = AgentStore::new(10, None, Some(path.clone())).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock, "{error}");

        drop(first);
        AgentStore::new(10, None, Some(path)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agent_store_compacts_journal_into_checkpointed_snapshot() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("trit-agent-store-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agents.json");
        let store = AgentStore::new(3, None, Some(path.clone())).unwrap();
        for index in 1..=3 {
            store
                .register(
                    &trit_orch::SubagentIdentity {
                        agent_id: format!("0001000c0000000{index}"),
                        parent_id: None,
                        depth: 1,
                        tier: "strong".into(),
                    },
                    &format!("t{index}"),
                )
                .unwrap();
        }
        for index in 1..=3 {
            store
                .finish(
                    &format!("0001000c0000000{index}"),
                    RemoteAgentState::Completed,
                )
                .unwrap();
        }
        let base: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(base["version"], 1);
        assert_eq!(base["checkpoint_seq"], 4);
        assert_eq!(base["records"].as_array().unwrap().len(), 3);
        drop(store);

        let loaded = load_remote_agent_tree(&path, 10, 2, None).unwrap();
        assert_eq!(loaded.next_seq, 7);
        assert_eq!(loaded.tree.len(), 3);
        assert_eq!(loaded.tree.active_count(), 0);
        for index in 1..=3 {
            assert_eq!(
                loaded
                    .tree
                    .record(&format!("0001000c0000000{index}"))
                    .unwrap()
                    .state,
                RemoteAgentState::Completed
            );
        }
    }

    #[test]
    fn task_and_scope_components_reject_control_dirs() {
        for name in [".git", ".GIT", ".agent", "CON", "con.txt", "NUL", "COM1"] {
            assert!(
                safe_task_component(name).is_err(),
                "{name} must not become a task workspace"
            );
        }
        assert!(safe_task_component("a.b").is_ok());
        assert!(safe_task_component("hooks").is_ok());
        assert!(safe_scope_component(".git").is_err());
        assert!(safe_scope_component("plan-a").is_ok());
    }

    #[test]
    fn artifact_range_parses_single_open_suffix_and_clamped_segments() {
        assert_eq!(
            parse_artifact_range("bytes=0-", 12),
            Ok(ArtifactRange::Partial { start: 0, end: 11 })
        );
        assert_eq!(
            parse_artifact_range("bytes=6-", 12),
            Ok(ArtifactRange::Partial { start: 6, end: 11 })
        );
        assert_eq!(
            parse_artifact_range("bytes=6-99", 12),
            Ok(ArtifactRange::Partial { start: 6, end: 11 })
        );
        assert_eq!(
            parse_artifact_range("bytes=-4", 12),
            Ok(ArtifactRange::Partial { start: 8, end: 11 })
        );
        assert_eq!(
            parse_artifact_range("bytes=20-", 12),
            Ok(ArtifactRange::Unsatisfiable)
        );
        assert_eq!(
            parse_artifact_range("bytes=8-3", 12),
            Ok(ArtifactRange::Unsatisfiable)
        );
        assert!(parse_artifact_range("bytes=0-1,4-5", 12).is_err());
        assert!(parse_artifact_range("items=0-", 12).is_err());
        assert_eq!(
            parse_artifact_range("bytes=0-", 0),
            Ok(ArtifactRange::Unsatisfiable)
        );
    }
}
