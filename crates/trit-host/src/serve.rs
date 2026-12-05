//! Serve 的准入与路由决策（B7.8）。
//!
//! 这一层是**纯决策**，不打开 socket、不发响应；传输由宿主实现。它回答三个问题：
//!
//! 1. 配置是否安全：只允许 loopback 绑定；token 不得为空白。
//! 2. 请求是否可信：`Host` 必须是 loopback 或白名单 origin；`Origin` 必须同源或白名单；
//!    配置了 token 时必须带正确的 `Authorization: Bearer`。
//! 3. 路由是否已知：固定 golden 路由表；已知路径配错方法返回 405，未知路径 404。
//!
//! 错误用 [`ServeError`] 表达，`status` + `code` 是机器可判的契约。

use std::net::SocketAddr;

/// Origin 头的长度上限；浏览器不会发送超长 origin。
const MAX_ORIGIN_LEN: usize = 256;

/// Serve 配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeConfig {
    /// 绑定地址；必须是 loopback。
    pub bind: SocketAddr,
    /// 可选 bearer token；配置后所有请求必须携带。
    pub auth_token: Option<String>,
    /// 允许的跨源 origin（完整 `scheme://host:port`）。
    pub allowed_origins: Vec<String>,
    /// 显式放弃鉴权。loopback 只挡远程，挡不住本机其他用户与本机任意进程；
    /// 没有 token 时必须由操作员显式打开这个开关，否则配置校验直接拒绝。
    pub allow_unauthenticated: bool,
}

/// 从请求里摘出的关键头。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServeHeaders {
    pub host: Option<String>,
    pub origin: Option<String>,
    pub authorization: Option<String>,
}

/// 机器可判的错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeError {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
}

impl ServeError {
    fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(400, "bad_request", message)
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(401, "unauthorized", message)
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(403, "forbidden", message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(404, "not_found", message)
    }

    pub fn method_not_allowed(method: &str, path: &str) -> Self {
        Self::new(
            405,
            "method_not_allowed",
            format!("方法 {method} 不适用于 {path}"),
        )
    }
}

/// golden 路由。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// 路由：`GET /health`。
    Health,
    /// 路由：`GET /v1/session/status`。
    SessionStatus,
    /// 路由：`POST /v1/turn`。
    Turn,
    /// 路由：`GET /v1/events`（SSE）。
    Events,
    /// 路由：`POST /api/session`：创建会话（显式库对象或经 resolver 解析 `library_id`）。
    CreateSession,
    /// 路由：`GET /api/session/{session_id}`。
    ApiSession(String),
    /// 路由：`POST /api/session/{session_id}/switch-library`。
    ApiSwitchLibrary(String),
    /// 路由：`POST /api/session/{session_id}/review-setting`。
    ApiReviewSetting(String),
    /// 路由：`GET /api/session/{session_id}/status-full`。
    ApiStatusFull(String),
    /// 路由：`GET /api/session/{session_id}/stream`（SSE）。
    ApiStream(String),
    /// 路由：`POST /api/chat`。
    ApiChat,
    /// 路由：`GET /api/agents`：主计算机侧跨机身份/配额聚合快照。
    ApiAgents,
}

impl Route {
    /// 路由绑定的会话 ID；不带会话的路由返回 `None`。
    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::ApiSession(id)
            | Self::ApiSwitchLibrary(id)
            | Self::ApiReviewSetting(id)
            | Self::ApiStatusFull(id)
            | Self::ApiStream(id) => Some(id),
            _ => None,
        }
    }
}

impl ServeConfig {
    /// 配置校验：只允许 loopback；token 不得空白；没有 token 必须显式放弃鉴权。
    pub fn validate(&self) -> Result<(), ServeError> {
        if !self.bind.ip().is_loopback() {
            return Err(ServeError::forbidden(format!(
                "serve bind must be loopback, got {}",
                self.bind.ip()
            )));
        }
        if self
            .auth_token
            .as_deref()
            .is_some_and(|token| token.trim().is_empty())
        {
            return Err(ServeError::forbidden("鉴权 token 为空"));
        }
        if self.auth_token.is_none() && !self.allow_unauthenticated {
            return Err(ServeError::forbidden(
                "serve 必须配置 bearer token；确实不需要鉴权时显式打开 allow_unauthenticated",
            ));
        }
        Ok(())
    }
}

/// 请求准入：配置 → Host → Origin → Authorization。
///
/// 顺序固定，先便宜的检查；任何一步失败都直接返回对应错误码。
pub fn authorize(config: &ServeConfig, headers: &ServeHeaders) -> Result<(), ServeError> {
    config.validate()?;

    let host = headers
        .host
        .as_deref()
        .ok_or_else(|| ServeError::bad_request("缺少 Host 头"))?;
    if !host_allowed(host, config) {
        return Err(ServeError::forbidden(format!("host 不在白名单：{host}")));
    }

    if let Some(origin) = headers
        .origin
        .as_deref()
        .filter(|origin| !origin_allowed(origin, host, config))
    {
        return Err(ServeError::forbidden(format!(
            "origin 不在白名单：{origin}"
        )));
    }

    if let Some(token) = &config.auth_token {
        let header = headers.authorization.as_deref().unwrap_or_default();
        if !bearer_matches(header, token) {
            return Err(ServeError::unauthorized("bearer token 无效或缺失"));
        }
    }
    Ok(())
}

/// 路由决策：已知路径 + 方法 → [`Route`]；方法错误 405，未知路径 404。
pub fn route(method: &str, path: &str) -> Result<Route, ServeError> {
    let path = path.split('?').next().unwrap_or(path);
    let method = method.to_ascii_uppercase();
    match (method.as_str(), path) {
        ("GET", "/health") => Ok(Route::Health),
        ("GET", "/v1/session/status") => Ok(Route::SessionStatus),
        ("POST", "/v1/turn") => Ok(Route::Turn),
        ("GET", "/v1/events") => Ok(Route::Events),
        ("POST", "/api/session") => Ok(Route::CreateSession),
        ("POST", "/api/chat") => Ok(Route::ApiChat),
        ("GET", "/api/agents") => Ok(Route::ApiAgents),
        (method, path) if path.starts_with("/api/session/") => session_api_route(method, path),
        (method, known) if is_known_path(known) => {
            Err(ServeError::method_not_allowed(method, known))
        }
        (_, _) => Err(ServeError::not_found(format!("未知路径：{path}"))),
    }
}

/// `/api/session/{id}[/{action}]`：ID 必须非空，动作段必须精确匹配。
fn session_api_route(method: &str, path: &str) -> Result<Route, ServeError> {
    let rest = path.strip_prefix("/api/session/").unwrap_or_default();
    let (session_id, tail) = match rest.split_once('/') {
        Some((id, tail)) => (id, Some(tail)),
        None => (rest, None),
    };
    if session_id.is_empty() {
        return Err(ServeError::not_found("会话 id 为空"));
    }
    let action = match (method, tail) {
        ("GET", None) => return Ok(Route::ApiSession(session_id.to_string())),
        ("POST", Some("switch-library")) => Route::ApiSwitchLibrary(session_id.to_string()),
        ("POST", Some("review-setting")) => Route::ApiReviewSetting(session_id.to_string()),
        ("GET", Some("status-full")) => Route::ApiStatusFull(session_id.to_string()),
        ("GET", Some("stream")) => Route::ApiStream(session_id.to_string()),
        (_, None) => return Err(ServeError::method_not_allowed(method, path)),
        (_, Some(known)) if is_known_session_action(known) => {
            return Err(ServeError::method_not_allowed(method, path));
        }
        (_, Some(_)) => {
            return Err(ServeError::not_found(format!("未知路径：{path}")));
        }
    };
    Ok(action)
}

fn is_known_session_action(action: &str) -> bool {
    matches!(
        action,
        "switch-library" | "review-setting" | "status-full" | "stream"
    )
}

fn is_known_path(path: &str) -> bool {
    matches!(
        path,
        "/health"
            | "/v1/session/status"
            | "/v1/turn"
            | "/v1/events"
            | "/api/chat"
            | "/api/session"
            | "/api/agents"
    ) || path.starts_with("/api/session/")
}

fn host_allowed(host: &str, config: &ServeConfig) -> bool {
    let host = host.trim().to_ascii_lowercase();
    let (name, _port) = split_authority(&host);
    if is_loopback_name(&name) {
        return true;
    }
    config
        .allowed_origins
        .iter()
        .any(|origin| origin_host(origin) == name)
}

fn origin_allowed(origin: &str, host: &str, config: &ServeConfig) -> bool {
    let origin = origin.trim();
    if origin.is_empty() || origin.eq_ignore_ascii_case("null") || !is_safe_origin(origin) {
        return false;
    }
    let origin = origin.to_ascii_lowercase();
    if same_origin(&origin, host) {
        return true;
    }
    config.allowed_origins.iter().any(|allowed| {
        allowed
            .trim()
            .trim_end_matches('/')
            .eq_ignore_ascii_case(&origin)
    })
}

/// Origin 必须是 `http(s)://host[:port]`，不含控制字符、空白、userinfo 与反斜杠。
///
/// 这一步同时挡住把裸 CR 混进 header 值、再借 `Access-Control-Allow-Origin`
/// 回显造成响应头注入的请求。
pub(crate) fn is_safe_origin(origin: &str) -> bool {
    if origin.len() > MAX_ORIGIN_LEN {
        return false;
    }
    if origin
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return false;
    }
    if origin.contains('\\') || origin.contains('@') {
        return false;
    }
    let Some((scheme, rest)) = origin.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    !rest.is_empty() && !rest.starts_with('/')
}

/// 同源判定：scheme、host、端口都必须与请求一致（端口缺省按协议默认值）。
///
/// 本服务只跑明文 HTTP，所以同源只认 `http`；`https` 来源必须显式进白名单。
fn same_origin(origin: &str, host: &str) -> bool {
    let Some((scheme, rest)) = origin.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") {
        return false;
    }
    let origin = split_authority(rest.split('/').next().unwrap_or_default());
    let host = split_authority(&host.trim().to_ascii_lowercase());
    origin.0 == host.0 && origin.1.unwrap_or(80) == host.1.unwrap_or(80)
}

/// 拆 `host[:port]` / `[ipv6][:port]`；端口非数字时按无端口处理。
fn split_authority(authority: &str) -> (String, Option<u16>) {
    if let Some(rest) = authority.strip_prefix('[') {
        let (name, tail) = rest.split_once(']').unwrap_or((rest, ""));
        let port = tail
            .strip_prefix(':')
            .and_then(|port| port.parse::<u16>().ok());
        return (format!("[{name}]"), port);
    }
    match authority.rsplit_once(':') {
        Some((name, port)) if port.chars().all(|ch| ch.is_ascii_digit()) => {
            (name.to_string(), port.parse::<u16>().ok())
        }
        _ => (authority.to_string(), None),
    }
}

fn bearer_matches(header: &str, token: &str) -> bool {
    let Some((scheme, value)) = header.split_once(' ') else {
        return false;
    };
    scheme.eq_ignore_ascii_case("Bearer")
        && constant_time_eq(value.trim().as_bytes(), token.as_bytes())
}

/// 两侧先各自取 SHA-256 再逐字节异或：比较长度固定，不因提前返回泄露 token 长度。
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let left = trit_core::fingerprint::sha256_hex(left);
    let right = trit_core::fingerprint::sha256_hex(right);
    let mut diff = 0u8;
    for (left, right) in left.as_bytes().iter().zip(right.as_bytes()) {
        diff |= left ^ right;
    }
    diff == 0
}

fn is_loopback_name(name: &str) -> bool {
    let name = name
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(name);
    matches!(name, "127.0.0.1" | "localhost" | "::1")
}

/// 去掉端口；IPv6 方括号保留在 `[::1]` 里，转为 `::1`。
fn strip_port(host: &str) -> &str {
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split(']').next().unwrap_or("");
    }
    host.split(':').next().unwrap_or("")
}

/// 从 `scheme://host:port` 取 host。
fn origin_host(origin: &str) -> &str {
    let rest = origin
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(origin);
    strip_port(rest.split('/').next().unwrap_or(""))
}
