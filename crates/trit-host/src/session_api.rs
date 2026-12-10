//! 会话库 API 的 HTTP/SSE 服务端。
//!
//! 最小 HTTP/1.1：一连接一线程、自己解析请求行与头部，复用 `serve` 的准入与路由决策、
//! `session_library` 的状态机与广播、`session_stream` 的帧编码。
//! 只监听 loopback，配置与 token 校验复用 [`crate::serve::ServeConfig`]。

use std::collections::{HashMap, VecDeque};
use std::io::{self, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::agent_fleet::RemoteMachine;
use crate::agent_sync::GlobalAgentSnapshot;
use crate::http_read::{
    DEFAULT_REQUEST_READ_TIMEOUT, DeadlineStream, HeaderReadError, IO_TIMEOUT, MAX_HEADER_BYTES,
    MAX_HEADER_LINE_BYTES, MAX_HEADERS, finish_early_rejection, is_timeout, read_http_line,
};
use crate::serve::{Route, ServeConfig, ServeHeaders, authorize, route};
use crate::session_chat::{ChatDriver, ChatTurnRequest};
use crate::session_detector::DetectorItem;
use crate::session_library::{
    AttendStatus, ChatMessage, LibraryEvent, LibraryRef, MessageLabel, MessageRole,
    SessionLibraryHub, SessionLibraryState,
};
use crate::session_library_store::{StoreError, load_hub, save_session, session_file_name};
use crate::session_stream::{encode_event, heartbeat, reconnect_hint};

const SESSION_API_MAX_BODY_BYTES: usize = 256 * 1024;
const SSE_HEARTBEAT: Duration = Duration::from_secs(15);

/// 目标库解析器：由宿主注入（例如从库目录读 `LibraryRef`）；默认全部视为不存在。
pub type LibraryResolver = Arc<dyn Fn(&str) -> Option<LibraryRef> + Send + Sync>;

/// 默认全局连接上限；每连接一线程，超过直接 503。
const SESSION_API_MAX_CONNECTIONS: usize = 128;
/// 默认每会话聊天配额：60 秒 30 次。
const DEFAULT_CHAT_LIMIT: usize = 30;
const DEFAULT_CHAT_WINDOW: Duration = Duration::from_secs(60);
/// 单条用户消息上限：超出直接 400，不送模型，控制 prompt 成本与上下文污染面。
const MAX_CHAT_CONTENT_CHARS: usize = 8000;
/// 创建会话时的 session_id 上限；落盘文件名会替换不安全字符并加哈希。
const MAX_SESSION_ID_CHARS: usize = 128;
/// 限流表与闸表最多跟踪的会话数。
///
/// 两张表都只增不删的话，对端换一个 session_id 就能绕开限流，同时把宿主内存吃光。
const MAX_TRACKED_SESSIONS: usize = 4096;
/// 会话库最多保留的会话数；超限直接拒绝创建。
const MAX_SESSIONS: usize = 1024;
/// 同时允许的 SSE 长连接数；占满后其余请求 503，不让长连接吃光连接池。
const MAX_SSE_STREAMS: usize = 32;
/// 单条 SSE 连接的最长存活时间；到点服务端主动断开，客户端按 hint 重连。
const SSE_MAX_LIFETIME: Duration = Duration::from_secs(10 * 60);
/// `/api/agents` 默认缓存时间；65k 条记录时逐请求实时拉取会明显拖慢页面。
const DEFAULT_AGENT_CACHE_TTL: Duration = Duration::from_secs(5);

struct AgentSnapshotCache {
    ttl: Duration,
    value: Option<(Instant, Arc<GlobalAgentSnapshot>)>,
}

impl AgentSnapshotCache {
    fn new(ttl: Duration) -> Self {
        Self { ttl, value: None }
    }

    fn fresh(&self) -> Option<Arc<GlobalAgentSnapshot>> {
        let (at, snapshot) = self.value.as_ref()?;
        (at.elapsed() < self.ttl).then(|| Arc::clone(snapshot))
    }

    fn store(&mut self, snapshot: Arc<GlobalAgentSnapshot>) {
        self.value = Some((Instant::now(), snapshot));
    }
}

/// `/api/chat` 的滑窗限流；`limit == 0` 表示关闭。
///
/// key 是对端 IP：session_id 由客户端自报，单靠它等于让对端自己换 key 绕限流；
/// 端口每次连接都变，不能进 key。同一来源换 session_id 仍然撞在同一把闸门上。
struct ChatRateLimiter {
    limit: usize,
    window: Duration,
    hits: HashMap<String, VecDeque<Instant>>,
}

impl ChatRateLimiter {
    fn new(limit: usize, window: Duration) -> Self {
        Self {
            limit,
            window,
            hits: HashMap::new(),
        }
    }

    fn allow(&mut self, key: &str) -> bool {
        if self.limit == 0 {
            return true;
        }
        let now = Instant::now();
        if !self.hits.contains_key(key) && self.hits.len() >= MAX_TRACKED_SESSIONS {
            self.evict_expired(now);
            if self.hits.len() >= MAX_TRACKED_SESSIONS {
                // 表满说明对端在刷不同的 key 绕限流：拒绝，不无界增长。
                return false;
            }
        }
        let queue = self.hits.entry(key.to_string()).or_default();
        while let Some(front) = queue.front() {
            if now.saturating_duration_since(*front) >= self.window {
                queue.pop_front();
            } else {
                break;
            }
        }
        if queue.len() >= self.limit {
            return false;
        }
        queue.push_back(now);
        true
    }

    /// 丢掉窗口已过、队列已空的会话；只在表满时调用。
    fn evict_expired(&mut self, now: Instant) {
        let window = self.window;
        self.hits.retain(|_, queue| {
            while let Some(front) = queue.front() {
                if now.saturating_duration_since(*front) >= window {
                    queue.pop_front();
                } else {
                    break;
                }
            }
            !queue.is_empty()
        });
    }
}

/// 连接计数在 guard 析构时归还，线程 panic 也不会漏减。
struct ConnectionGuard(Arc<AtomicUsize>);

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 每会话聊天闸表：`session_id → 该会话的互斥锁`。
pub type ChatGates = Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>;

/// 会话库 API 服务端。
pub struct SessionApiServer {
    listener: TcpListener,
    config: ServeConfig,
    hub: Arc<Mutex<SessionLibraryHub>>,
    resolver: LibraryResolver,
    driver: Option<Arc<dyn ChatDriver>>,
    store: Option<PathBuf>,
    chat_rate: Arc<Mutex<ChatRateLimiter>>,
    /// 每个会话一把聊天闸：同一 `session_id` 的对话串行进出模型，
    /// 避免两条并发请求的回复按完成顺序交错落库（问 A、问 B、答 B、答 A）。
    chat_gates: ChatGates,
    active: Arc<AtomicUsize>,
    max_connections: usize,
    /// 主计算机侧的机器清单；配置后 `GET /api/agents` 聚合这些机器。
    agent_machines: Option<Vec<RemoteMachine>>,
    agent_cache: Arc<Mutex<AgentSnapshotCache>>,
    /// 冷缓存刷新闸：同一时刻只允许一个请求去逐机拉取，避免 65k 记录时打爆远端。
    agent_refresh: Arc<Mutex<()>>,
    /// 写序闸：落盘移出 hub 锁之后，两个并发变更可能乱序到达磁盘，旧快照覆盖新快照
    /// 会让重启后回到更早的状态。这把锁在取 hub 锁**之前**拿、落盘**之后**放，
    /// 保证「变更顺序 == 落盘顺序」，同时 hub 锁不再跨越磁盘与 socket。
    /// 只读路由不拿它，所以读请求不再被任何写盘的请求挡住。
    writes: Arc<Mutex<()>>,
}

impl SessionApiServer {
    /// 绑定地址；配置非法（非 loopback、token 空白）直接拒绝。
    pub fn bind(
        config: ServeConfig,
        hub: Arc<Mutex<SessionLibraryHub>>,
        resolver: LibraryResolver,
    ) -> io::Result<Self> {
        Self::bind_with_driver(config, hub, resolver, None)
    }

    /// 绑定并注入会话驱动；`None` 时 `/api/chat` 只落消息、不跑模型。
    pub fn bind_with_driver(
        config: ServeConfig,
        hub: Arc<Mutex<SessionLibraryHub>>,
        resolver: LibraryResolver,
        driver: Option<Arc<dyn ChatDriver>>,
    ) -> io::Result<Self> {
        config
            .validate()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.message))?;
        let addrs: Vec<SocketAddr> = config
            .bind
            .to_socket_addrs()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?
            .collect();
        let listener = TcpListener::bind(addrs.as_slice())?;
        Ok(Self {
            listener,
            config,
            hub,
            resolver,
            driver,
            store: None,
            chat_rate: Arc::new(Mutex::new(ChatRateLimiter::new(
                DEFAULT_CHAT_LIMIT,
                DEFAULT_CHAT_WINDOW,
            ))),
            chat_gates: Arc::new(Mutex::new(HashMap::new())),
            active: Arc::new(AtomicUsize::new(0)),
            max_connections: SESSION_API_MAX_CONNECTIONS,
            agent_machines: None,
            agent_cache: Arc::new(Mutex::new(AgentSnapshotCache::new(DEFAULT_AGENT_CACHE_TTL))),
            agent_refresh: Arc::new(Mutex::new(())),
            writes: Arc::new(Mutex::new(())),
        })
    }

    /// 调整 `/api/chat` 的每会话配额；`limit == 0` 关闭限流。
    pub fn with_chat_rate_limit(mut self, limit: usize, window: Duration) -> Self {
        self.chat_rate = Arc::new(Mutex::new(ChatRateLimiter::new(limit, window)));
        self
    }

    /// 调整全局连接上限；每连接一线程，超过返回 503。
    pub fn with_max_connections(mut self, max: usize) -> Self {
        self.max_connections = max.max(1);
        self
    }

    /// 挂上主计算机的机器清单；`GET /api/agents` 会逐台拉取并合并。
    pub fn with_agent_machines(mut self, machines: Vec<RemoteMachine>) -> Self {
        self.agent_machines = Some(machines);
        self
    }

    /// 调整 `/api/agents` 的聚合缓存时间；`0` 表示每个请求都实时拉取。
    pub fn with_agent_cache_ttl(mut self, ttl: Duration) -> Self {
        self.agent_cache = Arc::new(Mutex::new(AgentSnapshotCache::new(ttl)));
        self
    }

    /// 挂上会话落盘目录：先恢复已有快照（只插入当前 hub 里没有的会话），
    /// 之后每次状态变更都原子写回。返回恢复的会话数。
    pub fn enable_store(&mut self, dir: impl Into<PathBuf>) -> Result<usize, StoreError> {
        let dir = dir.into();
        let loaded = load_hub(&dir)?;
        let restored = {
            let mut hub = lock_hub(&self.hub);
            let mut restored = 0;
            for state in loaded.sessions() {
                if hub.state(&state.session_id).is_none() {
                    hub.insert(state.clone());
                    restored += 1;
                }
            }
            restored
        };
        self.store = Some(dir);
        Ok(restored)
    }

    /// 实际监听地址（`--bind 127.0.0.1:0` 时用它对外公布）。
    pub fn addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// 服务一个连接后返回；测试与单次演示用。
    pub fn serve_once(&self) -> io::Result<()> {
        let (mut stream, _) = self.listener.accept()?;
        if self.active.fetch_add(1, Ordering::SeqCst) + 1 > self.max_connections {
            self.active.fetch_sub(1, Ordering::SeqCst);
            let result = respond_error(&mut stream, 503, "server_busy", "连接数过多", None);
            // 请求还躺在接收缓冲里就关连接会发 RST，客户端可能连 503 都读不到。
            finish_early_rejection(&mut stream);
            return result;
        }
        let result = handle_connection(
            stream,
            &self.config,
            &self.hub,
            &self.resolver,
            &self.driver,
            &self.store,
            &self.chat_rate,
            &self.chat_gates,
            self.agent_machines.as_deref(),
            &self.agent_cache,
            &self.agent_refresh,
            &self.writes,
        );
        self.active.fetch_sub(1, Ordering::SeqCst);
        result
    }

    /// 持续服务，直到进程被终止；连接错误只丢弃该连接。
    pub fn serve_forever(&self) -> io::Result<()> {
        loop {
            let (mut stream, _) = self.listener.accept()?;
            if self.active.fetch_add(1, Ordering::SeqCst) + 1 > self.max_connections {
                self.active.fetch_sub(1, Ordering::SeqCst);
                let _ = respond_error(&mut stream, 503, "server_busy", "连接数过多", None);
                // 同上：先把对端还在发的字节读干净，再关连接，避免 RST 抢在 503 前面。
                finish_early_rejection(&mut stream);
                continue;
            }
            let guard = ConnectionGuard(Arc::clone(&self.active));
            let config = self.config.clone();
            let hub = Arc::clone(&self.hub);
            let resolver = Arc::clone(&self.resolver);
            let driver = self.driver.clone();
            let store = self.store.clone();
            let rate = Arc::clone(&self.chat_rate);
            let gates = Arc::clone(&self.chat_gates);
            let agent_machines = self.agent_machines.clone();
            let agent_cache = Arc::clone(&self.agent_cache);
            let agent_refresh = Arc::clone(&self.agent_refresh);
            let writes = Arc::clone(&self.writes);
            std::thread::spawn(move || {
                let _guard = guard;
                let _task = crate::background::register("session-api-conn");
                let _ = handle_connection(
                    stream,
                    &config,
                    &hub,
                    &resolver,
                    &driver,
                    &store,
                    &rate,
                    &gates,
                    agent_machines.as_deref(),
                    &agent_cache,
                    &agent_refresh,
                    &writes,
                );
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_connection(
    mut stream: TcpStream,
    config: &ServeConfig,
    hub: &Arc<Mutex<SessionLibraryHub>>,
    resolver: &LibraryResolver,
    driver: &Option<Arc<dyn ChatDriver>>,
    store: &Option<PathBuf>,
    rate: &Arc<Mutex<ChatRateLimiter>>,
    gates: &ChatGates,
    agent_machines: Option<&[RemoteMachine]>,
    agent_cache: &Arc<Mutex<AgentSnapshotCache>>,
    agent_refresh: &Arc<Mutex<()>>,
    writes: &Arc<Mutex<()>>,
) -> io::Result<()> {
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    // 响应都是小包（JSON 头 + 体、SSE 事件）；不关 Nagle 的话每个响应都要多等
    // 一个 ACK 才发完。
    let _ = stream.set_nodelay(true);
    let reader_stream = stream.try_clone()?;
    let mut reader = BufReader::new(DeadlineStream::new(
        reader_stream,
        Some(DEFAULT_REQUEST_READ_TIMEOUT),
    )?);

    let request_line = match read_http_line(&mut reader, MAX_HEADER_LINE_BYTES) {
        Ok(Some(line)) => line,
        Ok(None) | Err(HeaderReadError::Invalid) => {
            return respond_error(&mut stream, 400, "bad_request", "empty request", None);
        }
        Err(HeaderReadError::TooLarge) => {
            return respond_error(&mut stream, 431, "bad_request", "请求头过大", None);
        }
        Err(HeaderReadError::Io(error)) if is_timeout(&error) => {
            return respond_error(&mut stream, 408, "bad_request", "request timeout", None);
        }
        Err(HeaderReadError::Io(error)) => return Err(error),
    };
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_ascii_uppercase();
    let path = parts.next().unwrap_or("");
    if method.is_empty() || path.is_empty() {
        return respond_error(&mut stream, 400, "bad_request", "请求行格式错误", None);
    }

    let mut headers = ServeHeaders::default();
    let mut content_length = 0usize;
    let mut header_count = 0usize;
    let mut header_bytes = request_line.len();
    loop {
        let line = match read_http_line(&mut reader, MAX_HEADER_LINE_BYTES) {
            Ok(Some(line)) => line,
            Ok(None) | Err(HeaderReadError::Invalid) => {
                return respond_error(&mut stream, 400, "bad_request", "bad header", None);
            }
            Err(HeaderReadError::TooLarge) => {
                return respond_error(&mut stream, 431, "bad_request", "请求头过大", None);
            }
            Err(HeaderReadError::Io(error)) if is_timeout(&error) => {
                return respond_error(&mut stream, 408, "bad_request", "request timeout", None);
            }
            Err(HeaderReadError::Io(error)) => return Err(error),
        };
        header_count += 1;
        header_bytes = header_bytes.saturating_add(line.len());
        if header_count > MAX_HEADERS || header_bytes > MAX_HEADER_BYTES {
            return respond_error(&mut stream, 431, "bad_request", "请求头过大", None);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        let Some((name, value)) = trimmed.split_once(':') else {
            return respond_error(&mut stream, 400, "bad_request", "请求头行格式错误", None);
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        match name.as_str() {
            "host" => headers.host = Some(value.to_string()),
            "origin" => headers.origin = Some(value.to_string()),
            "authorization" => headers.authorization = Some(value.to_string()),
            "content-length" => {
                content_length = value.parse().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "content-length 取值无效")
                })?;
            }
            _ => {}
        }
    }
    if content_length > SESSION_API_MAX_BODY_BYTES {
        return respond_error(&mut stream, 413, "bad_request", "请求体过大", None);
    }

    let origin = headers.origin.clone();
    if let Err(error) = authorize(config, &headers) {
        return respond_error(
            &mut stream,
            error.status,
            error.code,
            &error.message,
            origin.as_deref(),
        );
    }

    if method == "OPTIONS" {
        return respond_preflight(&mut stream, origin.as_deref());
    }

    let route = match route(&method, path) {
        Ok(route) => route,
        Err(error) => {
            return respond_error(
                &mut stream,
                error.status,
                error.code,
                &error.message,
                origin.as_deref(),
            );
        }
    };

    let body = if content_length == 0 {
        Vec::new()
    } else {
        let mut body = vec![0u8; content_length];
        reader.read_exact(&mut body)?;
        body
    };

    dispatch(
        &mut stream,
        route,
        &body,
        origin.as_deref(),
        hub,
        resolver,
        driver,
        store,
        rate,
        gates,
        agent_machines,
        agent_cache,
        agent_refresh,
        writes,
    )
}

#[allow(clippy::too_many_arguments)]
fn dispatch(
    stream: &mut TcpStream,
    route: Route,
    body: &[u8],
    origin: Option<&str>,
    hub: &Arc<Mutex<SessionLibraryHub>>,
    resolver: &LibraryResolver,
    driver: &Option<Arc<dyn ChatDriver>>,
    store: &Option<PathBuf>,
    rate: &Arc<Mutex<ChatRateLimiter>>,
    gates: &ChatGates,
    agent_machines: Option<&[RemoteMachine]>,
    agent_cache: &Arc<Mutex<AgentSnapshotCache>>,
    agent_refresh: &Arc<Mutex<()>>,
    writes: &Arc<Mutex<()>>,
) -> io::Result<()> {
    // `/v1/turn` 是 `/api/chat` 的兼容别名：同一请求体、同一 202 语义。
    let route = match route {
        Route::Turn => Route::ApiChat,
        route => route,
    };

    match route {
        Route::Health => respond_json(stream, 200, "OK", &json!({ "ok": true }), origin),
        Route::ApiAgents => {
            let Some(machines) = agent_machines else {
                return respond_error(
                    stream,
                    503,
                    "agent_sync_unconfigured",
                    "serve 启动时没有带 --machines",
                    origin,
                );
            };
            let cached = {
                let cache = agent_cache
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                cache.fresh()
            };
            let snapshot = match cached {
                Some(snapshot) => snapshot,
                None => {
                    // 冷缓存只放一个请求出去；其余请求拿到锁后会重新检查缓存。
                    let _refresh = agent_refresh
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner());
                    let cached = {
                        let cache = agent_cache
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner());
                        cache.fresh()
                    };
                    match cached {
                        Some(snapshot) => snapshot,
                        None => match crate::sync_agent_fleet(machines) {
                            Ok(snapshot) => {
                                let snapshot = Arc::new(snapshot);
                                let mut cache = agent_cache
                                    .lock()
                                    .unwrap_or_else(|poison| poison.into_inner());
                                cache.store(Arc::clone(&snapshot));
                                snapshot
                            }
                            Err(error) => {
                                // 远端主机与传输层细节只留服务端日志。
                                eprintln!("聚合机器清单失败：{error}");
                                return respond_error(
                                    stream,
                                    500,
                                    "agent_sync_failed",
                                    "机器清单聚合失败",
                                    origin,
                                );
                            }
                        },
                    }
                }
            };
            match serde_json::to_value(snapshot.as_ref()) {
                Ok(mut value) => {
                    redact_machine_errors(&mut value);
                    respond_json(stream, 200, "OK", &value, origin)
                }
                Err(error) => {
                    eprintln!("机器清单序列化失败：{error}");
                    respond_error(stream, 500, "agent_sync_failed", "机器清单聚合失败", origin)
                }
            }
        }
        // 上面已把 `/v1/turn` 归一成 ApiChat；这里只是让 match 保持穷尽。
        Route::Turn => unreachable!("Route::Turn must be normalized to Route::ApiChat"),
        Route::SessionStatus => {
            let value = {
                let state = lock_hub(hub);
                let sessions: Vec<Value> = state
                    .sessions()
                    .map(|session| {
                        json!({
                            "session_id": &session.session_id,
                            "primary_library_id": &session.primary_library.id,
                            "review_enabled": session.review_enabled,
                        })
                    })
                    .collect();
                json!({
                    "ok": true,
                    "count": sessions.len(),
                    "driver": driver.is_some(),
                    "store": store.is_some(),
                    "sessions": sessions,
                })
            };
            respond_json(stream, 200, "OK", &value, origin)
        }
        Route::CreateSession => {
            let Some(payload) = read_payload(body, stream, origin)? else {
                return Ok(());
            };
            let session_id = payload
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !valid_session_id(session_id) {
                return respond_error(
                    stream,
                    400,
                    "invalid_request",
                    "session_id 必填（1..=128 个字符，不含控制字符）",
                    origin,
                );
            }
            let library = match payload.get("library") {
                Some(value) => match serde_json::from_value::<LibraryRef>(value.clone()) {
                    Ok(library) if valid_library(&library) => library,
                    _ => {
                        return respond_error(
                            stream,
                            400,
                            "invalid_request",
                            "library 的 id、name、type、version 均不能为空",
                            origin,
                        );
                    }
                },
                None => {
                    let library_id = payload
                        .get("library_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if library_id.is_empty() {
                        return respond_error(
                            stream,
                            400,
                            "invalid_request",
                            "library 与 library_id 至少要提供一个",
                            origin,
                        );
                    }
                    match resolver(library_id) {
                        Some(library) => library,
                        None => {
                            return respond_error(
                                stream,
                                404,
                                "library_not_found",
                                &format!("找不到 library {library_id}"),
                                origin,
                            );
                        }
                    }
                }
            };
            let _write_order = lock_writes(writes);
            let (snapshot, value) = {
                let mut state = lock_hub(hub);
                if state.state(session_id).is_some() {
                    drop(state);
                    return respond_error(
                        stream,
                        409,
                        "session_exists",
                        &format!("会话 {session_id} 已存在"),
                        origin,
                    );
                }
                // 会话数必须有上限：循环 POST 就能让 hub 与磁盘文件数无界增长。
                if state.sessions().count() >= MAX_SESSIONS {
                    drop(state);
                    return respond_error(
                        stream,
                        429,
                        "too_many_sessions",
                        "会话数量已达上限",
                        origin,
                    );
                }
                state.ensure_session(session_id, library, now_millis());
                state.publish([LibraryEvent::StateUpdate {
                    session_id: session_id.to_string(),
                    tasks: Vec::new(),
                }]);
                (
                    state.state(session_id).cloned(),
                    session_json(&state, session_id).unwrap_or(Value::Null),
                )
            };
            persist(store, snapshot.as_ref(), session_id);
            respond_json(stream, 201, "Created", &value, origin)
        }
        Route::ApiSession(session_id) => {
            let state = lock_hub(hub);
            match session_json(&state, &session_id) {
                Some(value) => respond_json(stream, 200, "OK", &value, origin),
                None => respond_error(stream, 404, "session_not_found", "unknown session", origin),
            }
        }
        Route::ApiSwitchLibrary(session_id) => {
            let Some(payload) = read_payload(body, stream, origin)? else {
                return Ok(());
            };
            let target_id = payload
                .get("target_library_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if target_id.is_empty() {
                return respond_error(
                    stream,
                    400,
                    "invalid_request",
                    "target_library_id 必填",
                    origin,
                );
            }
            let current_id = {
                let state = lock_hub(hub);
                match state.state(&session_id) {
                    None => {
                        return respond_error(
                            stream,
                            404,
                            "session_not_found",
                            "unknown session",
                            origin,
                        );
                    }
                    Some(library_state) => library_state.primary_library.id.clone(),
                }
            };
            if current_id == target_id {
                return respond_error(
                    stream,
                    409,
                    "same_library",
                    &format!("library {target_id} 已经是主库"),
                    origin,
                );
            }
            let target = match resolver(target_id) {
                Some(library) => library,
                None => {
                    return respond_error(
                        stream,
                        404,
                        "library_not_found",
                        &format!("找不到 library {target_id}"),
                        origin,
                    );
                }
            };
            let _write_order = lock_writes(writes);
            let (snapshot, value) = {
                let mut state = lock_hub(hub);
                match state.state_mut(&session_id) {
                    None => {
                        drop(state);
                        return respond_error(
                            stream,
                            404,
                            "session_not_found",
                            "unknown session",
                            origin,
                        );
                    }
                    Some(library_state) => {
                        match library_state.switch_library(target, now_millis()) {
                            Ok(events) => {
                                state.publish(events);
                                (
                                    state.state(&session_id).cloned(),
                                    session_json(&state, &session_id).unwrap_or(Value::Null),
                                )
                            }
                            Err(error) => {
                                let status = error.status();
                                let code = error.code();
                                let message = error.to_string();
                                drop(state);
                                return respond_error(stream, status, code, &message, origin);
                            }
                        }
                    }
                }
            };
            persist(store, snapshot.as_ref(), &session_id);
            respond_json(stream, 200, "OK", &value, origin)
        }
        Route::ApiReviewSetting(session_id) => {
            let Some(payload) = read_payload(body, stream, origin)? else {
                return Ok(());
            };
            let enabled = match payload.get("review_enabled").and_then(Value::as_bool) {
                Some(enabled) => enabled,
                None => {
                    return respond_error(
                        stream,
                        400,
                        "invalid_request",
                        "review_enabled 必须是布尔值",
                        origin,
                    );
                }
            };
            let _write_order = lock_writes(writes);
            let (snapshot, value) = {
                let mut state = lock_hub(hub);
                let Some(library_state) = state.state_mut(&session_id) else {
                    drop(state);
                    return respond_error(
                        stream,
                        404,
                        "session_not_found",
                        "unknown session",
                        origin,
                    );
                };
                let event = library_state.set_review_enabled(enabled, now_millis());
                state.publish(vec![event]);
                (
                    state.state(&session_id).cloned(),
                    session_json(&state, &session_id).unwrap_or(Value::Null),
                )
            };
            persist(store, snapshot.as_ref(), &session_id);
            respond_json(stream, 200, "OK", &value, origin)
        }
        Route::ApiStatusFull(session_id) => {
            let state = lock_hub(hub);
            match state.status_full(&session_id) {
                Some(value) => respond_json(stream, 200, "OK", &value, origin),
                None => respond_error(stream, 404, "session_not_found", "unknown session", origin),
            }
        }
        Route::ApiChat => {
            let Some(payload) = read_payload(body, stream, origin)? else {
                return Ok(());
            };
            let session_id = payload
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let content = payload
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !valid_session_id(session_id) || content.trim().is_empty() {
                return respond_error(
                    stream,
                    400,
                    "invalid_request",
                    "session_id（1..=128 个字符，不含控制字符）与 content 必填",
                    origin,
                );
            }
            if content.chars().count() > MAX_CHAT_CONTENT_CHARS {
                return respond_error(
                    stream,
                    400,
                    "invalid_request",
                    "content 超过 8000 个字符",
                    origin,
                );
            }
            // 拿不到对端地址就无法把限流落到真实来源上：拒绝，不按自报 session_id 放行。
            let Ok(peer) = stream.peer_addr() else {
                return respond_error(
                    stream,
                    403,
                    "forbidden",
                    "无法确定对端地址，拒绝计入限流",
                    origin,
                );
            };
            let rate_key = peer.ip().to_string();
            if !rate
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .allow(&rate_key)
            {
                return respond_error(stream, 429, "rate_limited", "该来源的对话请求过多", origin);
            }

            // 同会话串行：闸门覆盖「落用户消息 → 调模型 → 落回复」，锁序固定 闸门 → hub。
            let gate = chat_gate(gates, session_id);
            let _gate = gate.lock().unwrap_or_else(|poisoned| poisoned.into_inner());

            let Some(driver) = driver else {
                // 未注入驱动：只落用户消息，保持传输层可单独使用。
                let _write_order = lock_writes(writes);
                let (msg_id, snapshot) = {
                    let mut state = lock_hub(hub);
                    let Some(library_state) = state.state_mut(session_id) else {
                        drop(state);
                        return respond_error(
                            stream,
                            404,
                            "session_not_found",
                            "unknown session",
                            origin,
                        );
                    };
                    let msg_id = library_state.next_message_id();
                    let event = library_state.push_message(
                        ChatMessage {
                            msg_id: msg_id.clone(),
                            role: MessageRole::User,
                            label: MessageLabel::User,
                            content: content.to_string(),
                            ref_item_ids: Vec::new(),
                        },
                        now_millis(),
                    );
                    state.publish(vec![event]);
                    (msg_id, state.state(session_id).cloned())
                };
                persist(store, snapshot.as_ref(), session_id);
                return respond_json(
                    stream,
                    202,
                    "Accepted",
                    &json!({ "accepted": true, "msg_id": msg_id }),
                    origin,
                );
            };

            let turn = {
                let state = lock_hub(hub);
                match state.state(session_id) {
                    None => {
                        return respond_error(
                            stream,
                            404,
                            "session_not_found",
                            "unknown session",
                            origin,
                        );
                    }
                    Some(library_state) => ChatTurnRequest {
                        session_id: session_id.to_string(),
                        library: library_state.primary_library.clone(),
                        history: library_state.messages.clone(),
                        items: library_state
                            .context_sources
                            .iter()
                            .map(|source| DetectorItem {
                                item_id: source.item_id.clone(),
                                title: source.title.clone(),
                                excerpt: source.excerpt.clone(),
                            })
                            .collect(),
                        content: content.to_string(),
                        facts: None,
                    },
                }
            };

            // 先落用户消息，再跑模型；模型失败时消息保留、返回 chat_failed。
            {
                let _write_order = lock_writes(writes);
                let snapshot = {
                    let mut state = lock_hub(hub);
                    let Some(library_state) = state.state_mut(session_id) else {
                        drop(state);
                        return respond_error(
                            stream,
                            404,
                            "session_not_found",
                            "unknown session",
                            origin,
                        );
                    };
                    let msg_id = library_state.next_message_id();
                    let event = library_state.push_message(
                        ChatMessage {
                            msg_id,
                            role: MessageRole::User,
                            label: MessageLabel::User,
                            content: content.to_string(),
                            ref_item_ids: Vec::new(),
                        },
                        now_millis(),
                    );
                    state.publish(vec![event]);
                    state.state(session_id).cloned()
                };
                persist(store, snapshot.as_ref(), session_id);
            }

            let reply = match driver.respond(turn) {
                Ok(reply) => reply,
                Err(error) => {
                    // 细节只留服务端日志：上游主机/URL 与传输层报错不该回给调用方。
                    eprintln!("对话驱动失败：{error}");
                    return respond_error(stream, 502, "chat_failed", "模型调用失败", origin);
                }
            };

            // 两次调用的用量分别留档；供应商没返回就是 null，不编造。
            let usage = json!({
                "chat": reply.chat_usage,
                "detector": reply.usage,
            });

            let _write_order = lock_writes(writes);
            let (model_msg_id, snapshot) = {
                let mut state = lock_hub(hub);
                let (model_msg_id, events) = {
                    let Some(library_state) = state.state_mut(session_id) else {
                        drop(state);
                        return respond_error(
                            stream,
                            404,
                            "session_not_found",
                            "unknown session",
                            origin,
                        );
                    };
                    let model_msg_id = library_state.next_message_id();
                    let ref_ids: Vec<String> = reply
                        .verdicts
                        .iter()
                        .filter(|item| item.attend_status != AttendStatus::Attended)
                        .map(|item| item.item_id.clone())
                        .collect();
                    let model_event = library_state.push_message(
                        ChatMessage {
                            msg_id: model_msg_id.clone(),
                            role: MessageRole::Model,
                            label: MessageLabel::Model,
                            content: reply.content,
                            ref_item_ids: ref_ids,
                        },
                        now_millis(),
                    );
                    let miss_event = library_state.record_miss_list(reply.verdicts, now_millis());
                    if let Some(detail) = usage_detail(&usage) {
                        library_state.record_chat_usage(now_millis(), detail);
                    }
                    let mut events = vec![model_event, miss_event];

                    if library_state.review_enabled {
                        let plan = library_state.review_plan(&[], 2000);
                        if !plan.injected.is_empty() {
                            let review_text = plan
                                .injected
                                .iter()
                                .map(|item| format!("{}：{}", item.title, item.reason))
                                .collect::<Vec<_>>()
                                .join("\n");
                            let review_id = library_state.next_message_id();
                            let event = library_state.push_message(
                                ChatMessage {
                                    msg_id: review_id,
                                    role: MessageRole::System,
                                    label: MessageLabel::ReviewInject,
                                    content: review_text,
                                    ref_item_ids: plan
                                        .injected
                                        .iter()
                                        .map(|item| item.item_id.clone())
                                        .collect(),
                                },
                                now_millis(),
                            );
                            events.push(event);
                        }
                    }
                    (model_msg_id, events)
                };
                state.publish(events);
                (model_msg_id, state.state(session_id).cloned())
            };
            persist(store, snapshot.as_ref(), session_id);
            respond_json(
                stream,
                202,
                "Accepted",
                &json!({ "accepted": true, "msg_id": model_msg_id, "usage": usage }),
                origin,
            )
        }
        Route::ApiStream(session_id) => {
            // 不存在的会话不占长连接名额：任意 id 都能开流的话，128 条空流就能占满连接池。
            if lock_hub(hub).state(&session_id).is_none() {
                return respond_error(stream, 404, "session_not_found", "会话不存在", origin);
            }
            stream_sse(stream, &session_id, hub, origin)
        }
        Route::Events => stream_sse_all(stream, hub, origin),
    }
}

fn session_json(hub: &SessionLibraryHub, session_id: &str) -> Option<Value> {
    let state = hub.state(session_id)?;
    Some(json!({
        "session_id": &state.session_id,
        "primary_library": &state.primary_library,
        "review_enabled": state.review_enabled,
        "library_switch_history": &state.library_switch_history,
    }))
}

fn valid_session_id(session_id: &str) -> bool {
    !session_id.trim().is_empty()
        && session_id.chars().count() <= MAX_SESSION_ID_CHARS
        && !session_id.chars().any(char::is_control)
}

/// 机器清单里的失败原因含远端主机、URL 与传输层细节，对外只回中文简述，明细留服务端日志。
fn redact_machine_errors(value: &mut Value) {
    let Some(machines) = value.get_mut("machines").and_then(Value::as_array_mut) else {
        return;
    };
    for machine in machines {
        let Some(slot) = machine.get_mut("error") else {
            continue;
        };
        if let Some(detail) = slot.as_str() {
            eprintln!("机器清单聚合失败明细：{detail}");
        }
        if !slot.is_null() {
            *slot = Value::String("远端同步失败".to_owned());
        }
    }
}

fn valid_library(library: &LibraryRef) -> bool {
    !library.id.trim().is_empty()
        && !library.name.trim().is_empty()
        && !library.library_type.trim().is_empty()
        && !library.version.trim().is_empty()
}

/// 审计里 token 明细的最大字符数：够看清 prompt/completion/cached，又不挤掉别的条目。
const MAX_USAGE_DETAIL_CHARS: usize = 240;

/// 取某个会话的聊天闸；没有就建一把。锁表只在取锁时短暂持有。
fn chat_gate(gates: &ChatGates, session_id: &str) -> Arc<Mutex<()>> {
    let mut table = gates
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !table.contains_key(session_id) && table.len() >= MAX_TRACKED_SESSIONS {
        // 只淘汰没人持有的闸（strong_count == 1 即只有这张表拿着）。
        table.retain(|_, gate| Arc::strong_count(gate) > 1);
    }
    Arc::clone(
        table
            .entry(session_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

/// 把一轮的两次 usage 压成一行审计明细；两次都没有时返回 `None`，不写空条目。
fn usage_detail(usage: &Value) -> Option<String> {
    let chat = usage.get("chat").filter(|value| !value.is_null());
    let detector = usage.get("detector").filter(|value| !value.is_null());
    if chat.is_none() && detector.is_none() {
        return None;
    }
    let mut detail = String::new();
    if let Some(chat) = chat {
        detail.push_str(&format!("chat={chat}"));
    }
    if let Some(detector) = detector {
        if !detail.is_empty() {
            detail.push(' ');
        }
        detail.push_str(&format!("detector={detector}"));
    }
    Some(clip_detail(&detail, MAX_USAGE_DETAIL_CHARS))
}

fn clip_detail(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut clipped: String = text.chars().take(max_chars).collect();
    clipped.push('…');
    clipped
}

fn read_payload(
    body: &[u8],
    stream: &mut TcpStream,
    origin: Option<&str>,
) -> io::Result<Option<Value>> {
    match serde_json::from_slice::<Value>(body) {
        Ok(value) => Ok(Some(value)),
        Err(error) => {
            respond_error(
                stream,
                400,
                "invalid_request",
                &format!("请求体不是合法 json：{error}"),
                origin,
            )?;
            Ok(None)
        }
    }
}

fn lock_hub(hub: &Arc<Mutex<SessionLibraryHub>>) -> std::sync::MutexGuard<'_, SessionLibraryHub> {
    hub.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock_writes(writes: &Arc<Mutex<()>>) -> std::sync::MutexGuard<'_, ()> {
    writes
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 状态变更后落盘；写盘失败只记录，不影响已完成的请求。
///
/// 收的是**快照**而不是 hub 本身：调用方在 hub 锁内 clone 好状态、出了锁再调这里。
/// 压在全局 hub 锁里做 `to_string_pretty` + 写盘 + rename，会让所有只读请求
/// 排队等磁盘——读 `/api/session/{id}` 不该因为别人在落盘而卡住。
/// 顺序由调用方先拿的 `writes` 闸保证：变更顺序 == 落盘顺序。
fn persist(store: &Option<PathBuf>, state: Option<&SessionLibraryState>, session_id: &str) {
    let Some(dir) = store else {
        return;
    };
    let Some(state) = state else {
        return;
    };
    let path = dir.join(session_file_name(session_id));
    if let Err(error) = save_session(state, &path, now_millis()) {
        eprintln!("会话库持久化失败：{error}");
    }
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// 只回显通过准入校验的 Origin；非法来源连响应头都不回写。
fn safe_origin(origin: Option<&str>) -> Option<&str> {
    origin.filter(|origin| crate::serve::is_safe_origin(origin))
}

fn respond_json(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    value: &Value,
    origin: Option<&str>,
) -> io::Result<()> {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nX-Content-Type-Options: nosniff\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(origin) = safe_origin(origin) {
        head.push_str(&format!(
            "Access-Control-Allow-Origin: {origin}\r\nVary: Origin\r\n"
        ));
    }
    head.push_str("\r\n");
    // 头和体合成一次 write：分两次写时第一个小包发出去后，第二个包会被 Nagle
    // 憋到收到 ACK（Linux delayed-ACK 40ms），而且多一次 syscall。
    let mut out = Vec::with_capacity(head.len() + body.len());
    out.extend_from_slice(head.as_bytes());
    out.extend_from_slice(&body);
    stream.write_all(&out)?;
    stream.flush()
}

fn respond_error(
    stream: &mut TcpStream,
    status: u16,
    code: &str,
    message: &str,
    origin: Option<&str>,
) -> io::Result<()> {
    respond_json(
        stream,
        status,
        reason_for(status),
        &json!({ "code": code, "message": message }),
        origin,
    )
}

fn respond_preflight(stream: &mut TcpStream, origin: Option<&str>) -> io::Result<()> {
    let mut head = String::from(
        "HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Authorization, Content-Type\r\nAccess-Control-Max-Age: 600\r\nX-Content-Type-Options: nosniff\r\nContent-Length: 0\r\nConnection: close\r\n",
    );
    if let Some(origin) = safe_origin(origin) {
        head.push_str(&format!(
            "Access-Control-Allow-Origin: {origin}\r\nVary: Origin\r\n"
        ));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.flush()
}

fn reason_for(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    }
}

/// 当前活跃的 SSE 长连接数；占满 [`MAX_SSE_STREAMS`] 后新流直接 503。
static ACTIVE_SSE: AtomicUsize = AtomicUsize::new(0);

/// 归还 SSE 名额；连接正常结束、客户端断开或线程 panic 都会走到这里。
struct SseSlot;

impl Drop for SseSlot {
    fn drop(&mut self) {
        ACTIVE_SSE.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 占一个 SSE 名额；名额用尽返回 `None`。
fn acquire_sse_slot() -> Option<SseSlot> {
    if ACTIVE_SSE.fetch_add(1, Ordering::SeqCst) + 1 > MAX_SSE_STREAMS {
        ACTIVE_SSE.fetch_sub(1, Ordering::SeqCst);
        return None;
    }
    Some(SseSlot)
}

fn stream_sse(
    stream: &mut TcpStream,
    session_id: &str,
    hub: &Arc<Mutex<SessionLibraryHub>>,
    origin: Option<&str>,
) -> io::Result<()> {
    let Some(_slot) = acquire_sse_slot() else {
        return respond_error(stream, 503, "server_busy", "SSE 连接数过多", origin);
    };
    let receiver = {
        let mut hub = lock_hub(hub);
        hub.subscribe()
    };
    start_sse(stream, origin)?;

    let status_full_path = format!("/api/session/{session_id}/status-full");
    let deadline = Instant::now() + SSE_MAX_LIFETIME;
    let mut sequence = 0u64;
    loop {
        let now = Instant::now();
        if now >= deadline {
            // 到点主动断开并给重连 hint：长连接不能无限期占着名额。
            let hint = reconnect_hint(&status_full_path);
            let _ = stream.write_all(hint.as_bytes());
            let _ = stream.flush();
            return Ok(());
        }
        let wait = SSE_HEARTBEAT.min(deadline.saturating_duration_since(now));
        match receiver.recv_timeout(wait) {
            Ok(event) => {
                if event_session_id(&event) != session_id {
                    continue;
                }
                sequence += 1;
                let frame = encode_event(&event, sequence).map_err(|error| {
                    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
                })?;
                if stream.write_all(frame.as_bytes()).is_err() {
                    return Ok(());
                }
                stream.flush()?;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if stream.write_all(heartbeat().as_bytes()).is_err() {
                    return Ok(());
                }
                stream.flush()?;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let hint = reconnect_hint(&status_full_path);
                let _ = stream.write_all(hint.as_bytes());
                let _ = stream.flush();
                return Ok(());
            }
        }
    }
}

/// 全局事件流：不按会话过滤，帧里仍带 `session_id`；用于兼容 `/v1/events`。
fn stream_sse_all(
    stream: &mut TcpStream,
    hub: &Arc<Mutex<SessionLibraryHub>>,
    origin: Option<&str>,
) -> io::Result<()> {
    let Some(_slot) = acquire_sse_slot() else {
        return respond_error(stream, 503, "server_busy", "SSE 连接数过多", origin);
    };
    let receiver = {
        let mut hub = lock_hub(hub);
        hub.subscribe()
    };
    start_sse(stream, origin)?;

    let deadline = Instant::now() + SSE_MAX_LIFETIME;
    let mut sequence = 0u64;
    loop {
        let now = Instant::now();
        if now >= deadline {
            let _ = stream.write_all(reconnect_hint("/v1/session/status").as_bytes());
            let _ = stream.flush();
            return Ok(());
        }
        let wait = SSE_HEARTBEAT.min(deadline.saturating_duration_since(now));
        match receiver.recv_timeout(wait) {
            Ok(event) => {
                sequence += 1;
                let frame = encode_event(&event, sequence).map_err(|error| {
                    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
                })?;
                if stream.write_all(frame.as_bytes()).is_err() {
                    return Ok(());
                }
                stream.flush()?;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if stream.write_all(heartbeat().as_bytes()).is_err() {
                    return Ok(());
                }
                stream.flush()?;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let _ = stream.write_all(reconnect_hint("/v1/session/status").as_bytes());
                let _ = stream.flush();
                return Ok(());
            }
        }
    }
}

fn start_sse(stream: &mut TcpStream, origin: Option<&str>) -> io::Result<()> {
    let mut head = String::from(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\nX-Accel-Buffering: no\r\nX-Content-Type-Options: nosniff\r\n",
    );
    if let Some(origin) = safe_origin(origin) {
        head.push_str(&format!(
            "Access-Control-Allow-Origin: {origin}\r\nVary: Origin\r\n"
        ));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(b": connected\n\n")?;
    stream.flush()
}

fn event_session_id(event: &LibraryEvent) -> &str {
    match event {
        LibraryEvent::LibraryChanged { session_id, .. }
        | LibraryEvent::StateUpdate { session_id, .. }
        | LibraryEvent::ConflictChange { session_id, .. }
        | LibraryEvent::MissDetectUpdate { session_id, .. }
        | LibraryEvent::MessageNew { session_id, .. } => session_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_chat::{ChatDriverError, ChatTurnReply};
    use crate::session_library::{ContextMissItem, LibraryRef, SessionLibraryState};
    use serde_json::json;
    use std::io::{BufRead, Write};
    use std::sync::Condvar;
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

    fn library(id: &str) -> LibraryRef {
        LibraryRef::new(id, format!("{id}-name"), "knowledge_base", "1.0")
    }

    fn hub_with_session() -> Arc<Mutex<SessionLibraryHub>> {
        let mut hub = SessionLibraryHub::new();
        hub.insert(SessionLibraryState::new("s1", library("lib-a"), 100));
        Arc::new(Mutex::new(hub))
    }

    fn config() -> ServeConfig {
        ServeConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            auth_token: None,
            allowed_origins: Vec::new(),
            allow_unauthenticated: true,
        }
    }

    fn resolver() -> LibraryResolver {
        Arc::new(|id: &str| (id == "lib-b").then(|| library("lib-b")))
    }

    fn spawn_server(
        hub: Arc<Mutex<SessionLibraryHub>>,
        config: ServeConfig,
    ) -> (SocketAddr, LibraryResolver, Arc<Mutex<SessionLibraryHub>>) {
        let server = SessionApiServer::bind(config, Arc::clone(&hub), resolver()).unwrap();
        let addr = server.addr().unwrap();
        std::thread::spawn(move || {
            let _ = server.serve_forever();
        });
        (addr, resolver(), hub)
    }

    fn spawn_server_with_driver(
        hub: Arc<Mutex<SessionLibraryHub>>,
        config: ServeConfig,
        driver: Arc<dyn ChatDriver>,
    ) -> SocketAddr {
        let server =
            SessionApiServer::bind_with_driver(config, Arc::clone(&hub), resolver(), Some(driver))
                .unwrap();
        let addr = server.addr().unwrap();
        std::thread::spawn(move || {
            let _ = server.serve_forever();
        });
        addr
    }

    struct FakeDriver {
        reply: String,
        verdicts: Vec<ContextMissItem>,
        chat_usage: Option<Value>,
        detector_usage: Option<Value>,
        fail: bool,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl FakeDriver {
        fn ok(verdicts: Vec<ContextMissItem>) -> Arc<Self> {
            Arc::new(Self {
                reply: "模型回复".into(),
                verdicts,
                chat_usage: None,
                detector_usage: None,
                fail: false,
                calls: std::sync::atomic::AtomicUsize::new(0),
            })
        }

        fn ok_with_usage(
            verdicts: Vec<ContextMissItem>,
            chat_usage: Value,
            detector_usage: Value,
        ) -> Arc<Self> {
            Arc::new(Self {
                reply: "模型回复".into(),
                verdicts,
                chat_usage: Some(chat_usage),
                detector_usage: Some(detector_usage),
                fail: false,
                calls: std::sync::atomic::AtomicUsize::new(0),
            })
        }

        fn failing() -> Arc<Self> {
            Arc::new(Self {
                reply: String::new(),
                verdicts: Vec::new(),
                chat_usage: None,
                detector_usage: None,
                fail: true,
                calls: std::sync::atomic::AtomicUsize::new(0),
            })
        }
    }

    impl ChatDriver for FakeDriver {
        fn respond(&self, request: ChatTurnRequest) -> Result<ChatTurnReply, ChatDriverError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.fail {
                return Err(ChatDriverError::Provider("boom".into()));
            }
            assert_eq!(request.session_id, "s1");
            assert_eq!(request.content, "对齐 schema");
            Ok(ChatTurnReply {
                content: self.reply.clone(),
                verdicts: self.verdicts.clone(),
                usage: self.detector_usage.clone(),
                chat_usage: self.chat_usage.clone(),
            })
        }
    }

    fn missed_item(id: &str) -> ContextMissItem {
        ContextMissItem {
            item_id: id.into(),
            title: format!("约束-{id}"),
            source_library_id: "lib-a".into(),
            attend_status: AttendStatus::Missed,
            reason: "回复未提及".into(),
        }
    }

    fn get(addr: SocketAddr, path: &str) -> (u16, Value) {
        match ureq::get(&format!("http://{addr}{path}")).call() {
            Ok(response) => {
                let code = response.status();
                let value: Value = serde_json::from_str(&response.into_string().unwrap()).unwrap();
                (code, value)
            }
            Err(ureq::Error::Status(code, response)) => {
                let value: Value =
                    serde_json::from_str(&response.into_string().unwrap_or_default())
                        .unwrap_or(Value::Null);
                (code, value)
            }
            Err(ureq::Error::Transport(error)) => panic!("transport: {error}"),
        }
    }

    fn post(addr: SocketAddr, path: &str, body: Value) -> (u16, Value) {
        let response = ureq::post(&format!("http://{addr}{path}"))
            .set("Content-Type", "application/json")
            .send_string(&body.to_string());
        match response {
            Ok(response) => {
                let code = response.status();
                let value: Value = serde_json::from_str(&response.into_string().unwrap()).unwrap();
                (code, value)
            }
            Err(ureq::Error::Status(code, response)) => {
                let value: Value =
                    serde_json::from_str(&response.into_string().unwrap_or_default())
                        .unwrap_or(Value::Null);
                (code, value)
            }
            Err(ureq::Error::Transport(error)) => panic!("transport: {error}"),
        }
    }

    #[test]
    fn session_and_status_full_round_trip() {
        let (addr, _, _) = spawn_server(hub_with_session(), config());
        let (code, value) = get(addr, "/api/session/s1");
        assert_eq!(code, 200);
        assert_eq!(value["primary_library"]["id"], "lib-a");
        assert_eq!(value["review_enabled"], false);

        let (code, value) = get(addr, "/api/session/s1/status-full");
        assert_eq!(code, 200);
        assert!(value["current_tasks"].is_array());
        assert!(value["conflicts"].is_array());
        assert!(value["context_miss_list"].is_array());
        assert!(value["messages"].is_array());
    }

    #[test]
    fn unknown_session_and_wrong_method_are_rejected() {
        let (addr, _, _) = spawn_server(hub_with_session(), config());
        let (code, value) = get(addr, "/api/session/nope");
        assert_eq!(code, 404);
        assert_eq!(value["code"], "session_not_found");

        let (code, _value) = get(addr, "/api/session/s1/switch-library");
        assert_eq!(code, 405);

        let (code, _) = get(addr, "/api/session/s1/nope");
        assert_eq!(code, 404);
    }

    #[test]
    fn switching_library_rejects_same_and_accepts_known_target() {
        let (addr, _, _) = spawn_server(hub_with_session(), config());
        let (code, value) = post(
            addr,
            "/api/session/s1/switch-library",
            json!({ "target_library_id": "lib-a" }),
        );
        assert_eq!(code, 409);
        assert_eq!(value["code"], "same_library");

        let (code, value) = post(
            addr,
            "/api/session/s1/switch-library",
            json!({ "target_library_id": "lib-missing" }),
        );
        assert_eq!(code, 404);
        assert_eq!(value["code"], "library_not_found");

        let (code, value) = post(
            addr,
            "/api/session/s1/switch-library",
            json!({ "target_library_id": "lib-b" }),
        );
        assert_eq!(code, 200);
        assert_eq!(value["primary_library"]["id"], "lib-b");
        assert_eq!(value["library_switch_history"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn review_setting_and_chat_update_state() {
        let (addr, _, hub) = spawn_server(hub_with_session(), config());
        let (code, value) = post(
            addr,
            "/api/session/s1/review-setting",
            json!({ "review_enabled": true }),
        );
        assert_eq!(code, 200);
        assert_eq!(value["review_enabled"], true);

        let (code, value) = post(
            addr,
            "/api/chat",
            json!({ "session_id": "s1", "content": "对齐 schema" }),
        );
        assert_eq!(code, 202);
        assert_eq!(value["accepted"], true);
        assert_eq!(value["msg_id"], "m-1");

        let state = lock_hub(&hub);
        assert_eq!(state.state("s1").unwrap().messages.len(), 1);
    }

    #[test]
    fn bearer_token_is_enforced() {
        let mut config = config();
        config.auth_token = Some("secret".into());
        let ctx = spawn_server(hub_with_session(), config);
        let addr = ctx.0;
        let (code, value) = get(addr, "/api/session/s1");
        assert_eq!(code, 401);
        assert_eq!(value["code"], "unauthorized");

        let response = ureq::get(&format!("http://{addr}/api/session/s1"))
            .set("Authorization", "Bearer secret")
            .call()
            .unwrap();
        assert_eq!(response.status(), 200);
    }

    #[test]
    fn sse_stream_emits_connected_and_session_events() {
        let (addr, _, hub) = spawn_server(hub_with_session(), config());
        let response = ureq::get(&format!("http://{addr}/api/session/s1/stream"))
            .call()
            .unwrap();
        assert_eq!(response.status(), 200);
        let mut reader = std::io::BufReader::new(response.into_reader());

        let mut first = String::new();
        reader.read_line(&mut first).unwrap();
        assert_eq!(first.trim_end(), ": connected");

        {
            let mut state = lock_hub(&hub);
            let event = state.state_mut("s1").unwrap().set_review_enabled(true, 200);
            state.publish(vec![event]);
        }

        let mut lines = String::new();
        for _ in 0..6 {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            lines.push_str(&line);
            if line.trim_end().is_empty() && lines.contains("event: state_update") {
                break;
            }
        }
        assert!(lines.contains("event: state_update"), "got: {lines}");
        assert!(lines.contains("\"tasks\":[]"), "got: {lines}");
    }

    #[test]
    fn create_session_accepts_inline_or_resolved_library() {
        let hub = Arc::new(Mutex::new(SessionLibraryHub::new()));
        let (addr, _, hub) = spawn_server(hub, config());

        let (code, value) = post(
            addr,
            "/api/session",
            json!({
                "session_id": "s2",
                "library": {"id": "lib-c", "name": "主库 C", "type": "knowledge_base", "version": "1.0"},
            }),
        );
        assert_eq!(code, 201);
        assert_eq!(value["session_id"], "s2");
        assert_eq!(value["primary_library"]["id"], "lib-c");
        assert_eq!(
            lock_hub(&hub).state("s2").unwrap().primary_library.id,
            "lib-c"
        );

        let (code, _) = post(
            addr,
            "/api/session",
            json!({
                "session_id": "s2",
                "library": {"id": "lib-c", "name": "主库 C", "type": "knowledge_base", "version": "1.0"},
            }),
        );
        assert_eq!(code, 409);

        let (code, value) = post(
            addr,
            "/api/session",
            json!({"session_id": "s3", "library_id": "lib-b"}),
        );
        assert_eq!(code, 201);
        assert_eq!(value["primary_library"]["id"], "lib-b");

        let (code, value) = post(
            addr,
            "/api/session",
            json!({"session_id": "s4", "library_id": "lib-missing"}),
        );
        assert_eq!(code, 404);
        assert_eq!(value["code"], "library_not_found");

        let (code, value) = post(
            addr,
            "/api/session",
            json!({"session_id": "", "library_id": "lib-b"}),
        );
        assert_eq!(code, 400);
        assert_eq!(value["code"], "invalid_request");

        let (code, value) = post(
            addr,
            "/api/session",
            json!({"session_id": "s5", "library": {"id": " ", "name": "x", "type": "y", "version": "1"}}),
        );
        assert_eq!(code, 400);
        assert_eq!(value["code"], "invalid_request");
    }

    #[test]
    fn legacy_status_turn_and_events_are_wired() {
        let (addr, _, hub) = spawn_server(hub_with_session(), config());

        let (code, value) = get(addr, "/v1/session/status");
        assert_eq!(code, 200);
        assert_eq!(value["count"], 1);
        assert_eq!(value["driver"], false);
        assert_eq!(value["store"], false);
        assert_eq!(value["sessions"][0]["session_id"], "s1");
        assert_eq!(value["sessions"][0]["primary_library_id"], "lib-a");

        let (code, value) = post(
            addr,
            "/v1/turn",
            json!({ "session_id": "s1", "content": "对齐 schema" }),
        );
        assert_eq!(code, 202);
        assert_eq!(value["accepted"], true);
        assert_eq!(lock_hub(&hub).state("s1").unwrap().messages.len(), 1);
    }

    #[test]
    fn global_event_stream_is_not_filtered_by_session() {
        let (addr, _, hub) = spawn_server(hub_with_session(), config());
        let response = ureq::get(&format!("http://{addr}/v1/events"))
            .call()
            .unwrap();
        assert_eq!(response.status(), 200);
        let mut reader = std::io::BufReader::new(response.into_reader());

        let mut first = String::new();
        reader.read_line(&mut first).unwrap();
        assert_eq!(first.trim_end(), ": connected");

        {
            let mut state = lock_hub(&hub);
            state.publish([LibraryEvent::StateUpdate {
                session_id: "s2".into(),
                tasks: Vec::new(),
            }]);
        }

        let mut lines = String::new();
        for _ in 0..6 {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            lines.push_str(&line);
            if line.trim_end().is_empty() && lines.contains("event: state_update") {
                break;
            }
        }
        assert!(lines.contains("event: state_update"), "got: {lines}");
        assert!(lines.contains("\"session_id\":\"s2\""), "got: {lines}");
    }

    #[test]
    fn chat_with_driver_runs_turn_and_detects_misses() {
        let hub = hub_with_session();
        {
            let mut state = lock_hub(&hub);
            state.state_mut("s1").unwrap().set_context_sources(
                vec![crate::session_library::ContextSource {
                    item_id: "i1".into(),
                    title: "不要改 public API".into(),
                    excerpt: String::new(),
                }],
                150,
            );
        }
        let driver = FakeDriver::ok(vec![missed_item("i1")]);
        let addr = spawn_server_with_driver(Arc::clone(&hub), config(), driver.clone());

        let (code, value) = post(
            addr,
            "/api/chat",
            json!({ "session_id": "s1", "content": "对齐 schema" }),
        );
        assert_eq!(code, 202);
        assert_eq!(value["msg_id"], "m-2", "用户消息已占 m-1");
        assert_eq!(driver.calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        let state = lock_hub(&hub);
        let session = state.state("s1").unwrap();
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[1].label, MessageLabel::Model);
        assert_eq!(session.messages[1].ref_item_ids, vec!["i1"]);
        assert_eq!(session.context_miss_list.len(), 1);
        assert!(
            session
                .audit
                .iter()
                .any(|entry| entry.action == "miss.detected")
        );
    }

    #[test]
    fn chat_reports_usage_in_response_and_audit() {
        let hub = hub_with_session();
        let driver = FakeDriver::ok_with_usage(
            Vec::new(),
            json!({
                "prompt_tokens": 300,
                "completion_tokens": 40,
                "prompt_tokens_details": { "cached_tokens": 200 }
            }),
            json!({ "prompt_tokens": 900, "completion_tokens": 60 }),
        );
        let addr = spawn_server_with_driver(Arc::clone(&hub), config(), driver);

        let (code, value) = post(
            addr,
            "/api/chat",
            json!({ "session_id": "s1", "content": "对齐 schema" }),
        );
        assert_eq!(code, 202);
        assert_eq!(value["usage"]["chat"]["prompt_tokens"], 300);
        assert_eq!(
            value["usage"]["chat"]["prompt_tokens_details"]["cached_tokens"],
            200
        );
        assert_eq!(value["usage"]["detector"]["prompt_tokens"], 900);

        let state = lock_hub(&hub);
        let entry = state
            .state("s1")
            .unwrap()
            .audit
            .iter()
            .find(|entry| entry.action == "chat.tokens")
            .expect("两次调用的用量要进审计");
        assert!(entry.detail.contains("cached_tokens"), "{}", entry.detail);
        assert!(entry.detail.contains("detector="), "{}", entry.detail);
    }

    #[test]
    fn chat_without_provider_usage_writes_no_token_audit() {
        let hub = hub_with_session();
        let addr = spawn_server_with_driver(Arc::clone(&hub), config(), FakeDriver::ok(Vec::new()));
        let (code, value) = post(
            addr,
            "/api/chat",
            json!({ "session_id": "s1", "content": "对齐 schema" }),
        );
        assert_eq!(code, 202);
        assert!(value["usage"]["chat"].is_null());
        assert!(value["usage"]["detector"].is_null());

        let state = lock_hub(&hub);
        assert!(
            !state
                .state("s1")
                .unwrap()
                .audit
                .iter()
                .any(|entry| entry.action == "chat.tokens"),
            "没有用量就不该写空审计"
        );
    }

    #[test]
    fn chat_driver_failure_is_502_and_keeps_user_message() {
        let hub = hub_with_session();
        let addr = spawn_server_with_driver(Arc::clone(&hub), config(), FakeDriver::failing());
        let (code, value) = post(
            addr,
            "/api/chat",
            json!({ "session_id": "s1", "content": "对齐 schema" }),
        );
        assert_eq!(code, 502);
        assert_eq!(value["code"], "chat_failed");
        let state = lock_hub(&hub);
        assert_eq!(state.state("s1").unwrap().messages.len(), 1);
    }

    #[test]
    fn review_enabled_injects_a_review_message_after_chat() {
        let hub = hub_with_session();
        {
            let mut state = lock_hub(&hub);
            state.state_mut("s1").unwrap().set_review_enabled(true, 150);
        }
        let addr = spawn_server_with_driver(
            Arc::clone(&hub),
            config(),
            FakeDriver::ok(vec![missed_item("i1")]),
        );
        let (code, _value) = post(
            addr,
            "/api/chat",
            json!({ "session_id": "s1", "content": "对齐 schema" }),
        );
        assert_eq!(code, 202);

        let state = lock_hub(&hub);
        let session = state.state("s1").unwrap();
        assert_eq!(session.messages.len(), 3);
        assert_eq!(session.messages[2].label, MessageLabel::ReviewInject);
        assert!(session.messages[2].content.contains("约束-i1"));
        assert_eq!(session.messages[2].ref_item_ids, vec!["i1"]);
    }

    #[test]
    fn store_restores_sessions_and_persists_switch() {
        use crate::session_library::SessionLibraryState;
        use crate::session_library_store::{load_hub as reload_hub, save_hub as write_hub};
        use trit_test_support::TempDir;

        let root = TempDir::new("session-api-store").unwrap();
        let mut seed = SessionLibraryHub::new();
        seed.insert(SessionLibraryState::new("s9", library("lib-a"), 100));
        write_hub(&seed, root.path(), 100).unwrap();

        let hub = Arc::new(Mutex::new(SessionLibraryHub::new()));
        let mut server = SessionApiServer::bind(config(), Arc::clone(&hub), resolver()).unwrap();
        assert_eq!(server.enable_store(root.path()).unwrap(), 1);
        let addr = server.addr().unwrap();
        std::thread::spawn(move || {
            let _ = server.serve_forever();
        });

        let (code, value) = get(addr, "/api/session/s9");
        assert_eq!(code, 200);
        assert_eq!(value["primary_library"]["id"], "lib-a");

        let (code, _) = post(
            addr,
            "/api/session/s9/switch-library",
            json!({ "target_library_id": "lib-b" }),
        );
        assert_eq!(code, 200);

        let saved = reload_hub(root.path()).unwrap();
        let state = saved.state("s9").unwrap();
        assert_eq!(state.primary_library.id, "lib-b");
        assert_eq!(state.library_switch_history.len(), 1);
    }

    #[test]
    fn store_keeps_sessions_already_in_memory() {
        use crate::session_library::SessionLibraryState;
        use crate::session_library_store::save_hub as write_hub;
        use trit_test_support::TempDir;

        let root = TempDir::new("session-api-store-merge").unwrap();
        let mut disk = SessionLibraryHub::new();
        disk.insert(SessionLibraryState::new("s1", library("lib-b"), 100));
        disk.insert(SessionLibraryState::new("s2", library("lib-b"), 100));
        write_hub(&disk, root.path(), 100).unwrap();

        let mut server = SessionApiServer::bind(config(), hub_with_session(), resolver()).unwrap();
        assert_eq!(server.enable_store(root.path()).unwrap(), 1, "s1 已在内存");

        let hub = Arc::clone(&server.hub);
        let state = lock_hub(&hub);
        assert_eq!(state.state("s1").unwrap().primary_library.id, "lib-a");
        assert!(state.state("s2").is_some());
    }

    #[test]
    fn chat_rate_limit_returns_429_without_calling_model() {
        let hub = hub_with_session();
        let driver = FakeDriver::ok(Vec::new());
        let server = SessionApiServer::bind_with_driver(
            config(),
            Arc::clone(&hub),
            resolver(),
            Some(driver.clone()),
        )
        .unwrap()
        .with_chat_rate_limit(2, Duration::from_secs(60));
        let addr = server.addr().unwrap();
        std::thread::spawn(move || {
            let _ = server.serve_forever();
        });

        for _ in 0..2 {
            let (code, _) = post(
                addr,
                "/api/chat",
                json!({ "session_id": "s1", "content": "对齐 schema" }),
            );
            assert_eq!(code, 202);
        }
        let (code, value) = post(
            addr,
            "/api/chat",
            json!({ "session_id": "s1", "content": "对齐 schema" }),
        );
        assert_eq!(code, 429);
        assert_eq!(value["code"], "rate_limited");
        // 换 session_id 绕不过去：限流按对端 IP 计。
        let (code, value) = post(
            addr,
            "/api/chat",
            json!({ "session_id": "s2", "content": "对齐 schema" }),
        );
        assert_eq!(code, 429, "{value}");
        assert_eq!(value["code"], "rate_limited");
        assert_eq!(
            driver.calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "被限流的请求不触发模型"
        );
    }

    #[test]
    fn chat_rate_limiter_window_slides() {
        let mut limiter = ChatRateLimiter::new(2, Duration::from_millis(20));
        assert!(limiter.allow("s1"));
        assert!(limiter.allow("s1"));
        assert!(!limiter.allow("s1"));
        assert!(limiter.allow("s2"), "限流按会话隔离");
        std::thread::sleep(Duration::from_millis(30));
        assert!(limiter.allow("s1"), "窗口滑过后重新放行");
    }

    #[test]
    fn chat_content_over_limit_is_400() {
        let (addr, _, _) = spawn_server(hub_with_session(), config());
        let (code, value) = post(
            addr,
            "/api/chat",
            json!({ "session_id": "s1", "content": "x".repeat(MAX_CHAT_CONTENT_CHARS + 1) }),
        );
        assert_eq!(code, 400);
        assert_eq!(value["code"], "invalid_request");
    }

    #[test]
    fn oversized_body_is_rejected_before_it_is_read() {
        let (addr, _, _) = spawn_server(hub_with_session(), config());
        let request = format!(
            "POST /api/chat HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            SESSION_API_MAX_BODY_BYTES + 1
        );
        assert_eq!(raw_status(addr, &request), 413);
    }

    #[test]
    fn connection_limit_returns_503() {
        let hub = hub_with_session();
        let entered = Arc::new(AtomicBool::new(false));
        let released: Arc<(Mutex<bool>, Condvar)> = Arc::new((Mutex::new(false), Condvar::new()));
        let server = SessionApiServer::bind_with_driver(
            config(),
            Arc::clone(&hub),
            resolver(),
            Some(Arc::new(SlowDriver {
                hold_bound: Duration::from_secs(30),
                entered: Arc::clone(&entered),
                released: Arc::clone(&released),
            })),
        )
        .unwrap()
        .with_max_connections(1);
        let addr = server.addr().unwrap();
        std::thread::spawn(move || {
            let _ = server.serve_forever();
        });

        // 第一个连接占住唯一的槽位：请求已进入模型调用（慢驱动被测试扣住，还没返回）。
        let body = json!({ "session_id": "s1", "content": "hold" }).to_string();
        let mut first = TcpStream::connect(addr).unwrap();
        first
            .write_all(
                format!(
                    "POST /api/chat HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .unwrap();
        for _ in 0..3000 {
            if entered.load(AtomicOrdering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            entered.load(AtomicOrdering::SeqCst),
            "第一个请求没有进入模型调用"
        );

        let status = raw_status(addr, "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        // 先放行再断言：断言失败时也不该把服务端连接线程扣到 30 秒超时。
        *released.0.lock().unwrap() = true;
        released.1.notify_all();
        assert_eq!(status, 503, "超过连接上限要 503 server_busy");
    }

    #[test]
    fn concurrent_chats_in_one_session_are_serialized() {
        let hub = hub_with_session();
        let log = Arc::new(Mutex::new(Vec::new()));
        let driver = Arc::new(OrderDriver {
            log: Arc::clone(&log),
            delay: Duration::from_millis(60),
        });
        let addr = spawn_server_with_driver(Arc::clone(&hub), config(), driver);

        let handles: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|content| {
                std::thread::spawn(move || {
                    let (code, _) = post(
                        addr,
                        "/api/chat",
                        json!({ "session_id": "s1", "content": content }),
                    );
                    assert_eq!(code, 202);
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }

        let log = log.lock().unwrap();
        assert_eq!(log.len(), 4, "两次调用应各产生 start/end: {log:?}");
        assert_eq!(
            log[0].trim_start_matches("start:"),
            log[1].trim_start_matches("end:"),
            "同一请求的 start/end 必须相邻，不能交错: {log:?}"
        );
        assert_ne!(
            log[0].trim_start_matches("start:"),
            log[2].trim_start_matches("start:"),
            "两次请求都到了模型: {log:?}"
        );
    }

    #[test]
    fn store_with_corrupted_snapshot_is_rejected() {
        use trit_test_support::TempDir;

        let root = TempDir::new("session-api-corrupt").unwrap();
        std::fs::write(root.path().join("bad.session-library.json"), b"{not json").unwrap();
        let mut server = SessionApiServer::bind(config(), hub_with_session(), resolver()).unwrap();
        assert!(matches!(
            server.enable_store(root.path()).unwrap_err(),
            StoreError::InvalidJson(_)
        ));

        // 拒绝坏快照后服务照常起，内存里的会话不受影响。
        let addr = server.addr().unwrap();
        std::thread::spawn(move || {
            let _ = server.serve_forever();
        });
        let (code, _) = get(addr, "/api/session/s1");
        assert_eq!(code, 200);
    }

    struct SlowDriver {
        /// 放行前的最长占用时间：测试漏掉放行也不会把连接线程吊死。
        hold_bound: Duration,
        entered: Arc<AtomicBool>,
        released: Arc<(Mutex<bool>, Condvar)>,
    }

    impl ChatDriver for SlowDriver {
        fn respond(&self, _request: ChatTurnRequest) -> Result<ChatTurnReply, ChatDriverError> {
            self.entered.store(true, AtomicOrdering::SeqCst);
            // 等测试放行，而不是睡固定时长：睡固定时长时，满载机器上「观察到 entered」
            // 与「发起第二个连接」之间的间隔可能超过睡眠本身，槽位已经释放 → 拿到 200。
            let (lock, cv) = &*self.released;
            let started = Instant::now();
            let mut released = lock.lock().unwrap();
            while !*released {
                let wait = cv
                    .wait_timeout(released, self.hold_bound.saturating_sub(started.elapsed()))
                    .unwrap();
                released = wait.0;
                if started.elapsed() >= self.hold_bound {
                    break;
                }
            }
            Ok(ChatTurnReply {
                content: "慢回复".into(),
                verdicts: Vec::new(),
                usage: None,
                chat_usage: None,
            })
        }
    }

    struct OrderDriver {
        log: Arc<Mutex<Vec<String>>>,
        delay: Duration,
    }

    impl ChatDriver for OrderDriver {
        fn respond(&self, request: ChatTurnRequest) -> Result<ChatTurnReply, ChatDriverError> {
            self.log
                .lock()
                .unwrap()
                .push(format!("start:{}", request.content));
            std::thread::sleep(self.delay);
            self.log
                .lock()
                .unwrap()
                .push(format!("end:{}", request.content));
            Ok(ChatTurnReply {
                content: format!("reply:{}", request.content),
                verdicts: Vec::new(),
                usage: None,
                chat_usage: None,
            })
        }
    }

    fn raw_status(addr: SocketAddr, request: &str) -> u16 {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut line = String::new();
        std::io::BufReader::new(stream)
            .read_line(&mut line)
            .unwrap();
        line.split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or(0)
    }
}
