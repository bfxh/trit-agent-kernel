//! 会话库 API 的 HTTP/SSE 服务端。
//!
//! 最小 HTTP/1.1：一连接一线程、自己解析请求行与头部，复用 `serve` 的准入与路由决策、
//! `session_library` 的状态机与广播、`session_stream` 的帧编码。
//! 只监听 loopback，配置与 token 校验复用 [`crate::serve::ServeConfig`]。

use std::io::{self, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use crate::http_read::{
    DEFAULT_REQUEST_READ_TIMEOUT, DeadlineStream, HeaderReadError, IO_TIMEOUT, MAX_HEADER_BYTES,
    MAX_HEADER_LINE_BYTES, MAX_HEADERS, is_timeout, read_http_line,
};
use crate::serve::{Route, ServeConfig, ServeHeaders, authorize, route};
use crate::session_chat::{ChatDriver, ChatTurnRequest};
use crate::session_detector::DetectorItem;
use crate::session_library::{
    AttendStatus, ChatMessage, LibraryEvent, LibraryRef, MessageLabel, MessageRole,
    SessionLibraryHub,
};
use crate::session_library_store::{StoreError, load_hub, save_hub};
use crate::session_stream::{encode_event, heartbeat, reconnect_hint};

const MAX_BODY_BYTES: usize = 256 * 1024;
const SSE_HEARTBEAT: Duration = Duration::from_secs(15);

/// 目标库解析器：由宿主注入（例如从库目录读 `LibraryRef`）；默认全部视为不存在。
pub type LibraryResolver = Arc<dyn Fn(&str) -> Option<LibraryRef> + Send + Sync>;

/// 会话库 API 服务端。
pub struct SessionApiServer {
    listener: TcpListener,
    config: ServeConfig,
    hub: Arc<Mutex<SessionLibraryHub>>,
    resolver: LibraryResolver,
    driver: Option<Arc<dyn ChatDriver>>,
    store: Option<PathBuf>,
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
        })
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
        let (stream, _) = self.listener.accept()?;
        handle_connection(
            stream,
            &self.config,
            &self.hub,
            &self.resolver,
            &self.driver,
            &self.store,
        )
    }

    /// 持续服务，直到进程被终止；连接错误只丢弃该连接。
    pub fn serve_forever(&self) -> io::Result<()> {
        loop {
            let (stream, _) = self.listener.accept()?;
            let config = self.config.clone();
            let hub = Arc::clone(&self.hub);
            let resolver = Arc::clone(&self.resolver);
            let driver = self.driver.clone();
            let store = self.store.clone();
            std::thread::spawn(move || {
                let _task = crate::background::register("session-api-conn");
                let _ = handle_connection(stream, &config, &hub, &resolver, &driver, &store);
            });
        }
    }
}

fn handle_connection(
    mut stream: TcpStream,
    config: &ServeConfig,
    hub: &Arc<Mutex<SessionLibraryHub>>,
    resolver: &LibraryResolver,
    driver: &Option<Arc<dyn ChatDriver>>,
    store: &Option<PathBuf>,
) -> io::Result<()> {
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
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
            return respond_error(&mut stream, 431, "bad_request", "headers too large", None);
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
        return respond_error(
            &mut stream,
            400,
            "bad_request",
            "malformed request line",
            None,
        );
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
                return respond_error(&mut stream, 431, "bad_request", "headers too large", None);
            }
            Err(HeaderReadError::Io(error)) if is_timeout(&error) => {
                return respond_error(&mut stream, 408, "bad_request", "request timeout", None);
            }
            Err(HeaderReadError::Io(error)) => return Err(error),
        };
        header_count += 1;
        header_bytes = header_bytes.saturating_add(line.len());
        if header_count > MAX_HEADERS || header_bytes > MAX_HEADER_BYTES {
            return respond_error(&mut stream, 431, "bad_request", "headers too large", None);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        let Some((name, value)) = trimmed.split_once(':') else {
            return respond_error(&mut stream, 400, "bad_request", "bad header line", None);
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        match name.as_str() {
            "host" => headers.host = Some(value.to_string()),
            "origin" => headers.origin = Some(value.to_string()),
            "authorization" => headers.authorization = Some(value.to_string()),
            "content-length" => {
                content_length = value.parse().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "bad content-length")
                })?;
            }
            _ => {}
        }
    }
    if content_length > MAX_BODY_BYTES {
        return respond_error(&mut stream, 413, "bad_request", "body too large", None);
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
    )
}

// 请求上下文（路由、体、来源、hub、解析器、驱动、落盘目录）本就是分发入口的全部输入，
// 拆成结构体只会把同一组引用搬两次。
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
) -> io::Result<()> {
    match route {
        Route::Health => respond_json(stream, 200, "OK", &json!({ "ok": true }), origin),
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
                    "target_library_id is required",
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
                    &format!("library {target_id} is already primary"),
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
                        &format!("library {target_id} not found"),
                        origin,
                    );
                }
            };
            let mut state = lock_hub(hub);
            match state.state_mut(&session_id) {
                None => respond_error(stream, 404, "session_not_found", "unknown session", origin),
                Some(library_state) => match library_state.switch_library(target, now_millis()) {
                    Ok(events) => {
                        state.publish(events);
                        persist(store, &state);
                        let value = session_json(&state, &session_id).unwrap_or(Value::Null);
                        respond_json(stream, 200, "OK", &value, origin)
                    }
                    Err(error) => respond_error(
                        stream,
                        error.status(),
                        error.code(),
                        &error.to_string(),
                        origin,
                    ),
                },
            }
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
                        "review_enabled must be a boolean",
                        origin,
                    );
                }
            };
            let mut state = lock_hub(hub);
            match state.state_mut(&session_id) {
                None => respond_error(stream, 404, "session_not_found", "unknown session", origin),
                Some(library_state) => {
                    let event = library_state.set_review_enabled(enabled, now_millis());
                    state.publish(vec![event]);
                    persist(store, &state);
                    let value = session_json(&state, &session_id).unwrap_or(Value::Null);
                    respond_json(stream, 200, "OK", &value, origin)
                }
            }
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
            if session_id.is_empty() || content.trim().is_empty() {
                return respond_error(
                    stream,
                    400,
                    "invalid_request",
                    "session_id and content are required",
                    origin,
                );
            }

            let Some(driver) = driver else {
                // 未注入驱动：只落用户消息，保持传输层可单独使用。
                let mut state = lock_hub(hub);
                return match state.state_mut(session_id) {
                    None => {
                        respond_error(stream, 404, "session_not_found", "unknown session", origin)
                    }
                    Some(library_state) => {
                        let msg_id = format!("m-{}", library_state.messages.len() + 1);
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
                        persist(store, &state);
                        respond_json(
                            stream,
                            202,
                            "Accepted",
                            &json!({ "accepted": true, "msg_id": msg_id }),
                            origin,
                        )
                    }
                };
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
                let mut state = lock_hub(hub);
                let Some(library_state) = state.state_mut(session_id) else {
                    return respond_error(
                        stream,
                        404,
                        "session_not_found",
                        "unknown session",
                        origin,
                    );
                };
                let msg_id = format!("m-{}", library_state.messages.len() + 1);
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
                persist(store, &state);
            }

            let reply = match driver.respond(turn) {
                Ok(reply) => reply,
                Err(error) => {
                    return respond_error(stream, 502, "chat_failed", &error.to_string(), origin);
                }
            };

            let mut state = lock_hub(hub);
            let (model_msg_id, events) = {
                let Some(library_state) = state.state_mut(session_id) else {
                    return respond_error(
                        stream,
                        404,
                        "session_not_found",
                        "unknown session",
                        origin,
                    );
                };
                let model_msg_id = format!("m-{}", library_state.messages.len() + 1);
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
                        let review_id = format!("m-{}", library_state.messages.len() + 1);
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
            persist(store, &state);
            respond_json(
                stream,
                202,
                "Accepted",
                &json!({ "accepted": true, "msg_id": model_msg_id }),
                origin,
            )
        }
        Route::ApiStream(session_id) => stream_sse(stream, &session_id, hub, origin),
        _ => respond_error(stream, 404, "not_found", "unknown path", origin),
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
                &format!("invalid json body: {error}"),
                origin,
            )?;
            Ok(None)
        }
    }
}

fn lock_hub(hub: &Arc<Mutex<SessionLibraryHub>>) -> std::sync::MutexGuard<'_, SessionLibraryHub> {
    hub.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 状态变更后落盘；写盘失败只记录，不影响已完成的请求。
fn persist(store: &Option<PathBuf>, hub: &SessionLibraryHub) {
    let Some(dir) = store else {
        return;
    };
    if let Err(error) = save_hub(hub, dir, now_millis()) {
        eprintln!("session-library persist failed: {error}");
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
    stream.write_all(head.as_bytes())?;
    stream.write_all(&body)?;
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
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    }
}

fn stream_sse(
    stream: &mut TcpStream,
    session_id: &str,
    hub: &Arc<Mutex<SessionLibraryHub>>,
    origin: Option<&str>,
) -> io::Result<()> {
    let receiver = {
        let mut hub = lock_hub(hub);
        hub.subscribe()
    };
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
    stream.flush()?;

    let status_full_path = format!("/api/session/{session_id}/status-full");
    let mut sequence = 0u64;
    loop {
        match receiver.recv_timeout(SSE_HEARTBEAT) {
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
    use std::io::BufRead;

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
        fail: bool,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl FakeDriver {
        fn ok(verdicts: Vec<ContextMissItem>) -> Arc<Self> {
            Arc::new(Self {
                reply: "模型回复".into(),
                verdicts,
                fail: false,
                calls: std::sync::atomic::AtomicUsize::new(0),
            })
        }

        fn failing() -> Arc<Self> {
            Arc::new(Self {
                reply: String::new(),
                verdicts: Vec::new(),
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
                usage: None,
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
}
