//! Chrome/Chromium 浏览器控制（CDP，headless）。
//!
//! 通过 DevTools Protocol 驱动本机 Chrome/Chromium（含 Edge），不嵌入渲染引擎：
//! 启动 `--headless=new --remote-debugging-port=0`，读 `DevToolsActivePort`，
//! 再用最小 WebSocket 客户端发 `Target.*` / `Page.*` / `Runtime.*` 命令。
//! 只支持文本帧与 ping/pong；不处理二进制帧。

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::AgentError;

/// 浏览器启动配置。
#[derive(Debug, Clone)]
pub struct BrowserConfig {
    /// 显式 Chrome/Chromium 路径；None 时按常见路径与 PATH 探测。
    pub chrome: Option<PathBuf>,
    /// 是否 headless；默认 true。
    pub headless: bool,
    /// 启动/命令超时。
    pub timeout: Duration,
    /// 额外的 Chrome 参数。
    pub extra_args: Vec<String>,
}

impl Default for BrowserConfig {
    fn default() -> Self {
        Self {
            chrome: None,
            headless: true,
            timeout: Duration::from_secs(15),
            extra_args: Vec::new(),
        }
    }
}

/// 浏览器导航只允许 http/https；`about:blank` 是启动空页的例外。
/// 禁止 `file:` / `data:` / `javascript:` 等能读取宿主文件或执行宿主侧脚本的来源，
/// 也禁止 loopback / 私网 / 链路本地地址：否则模型可借浏览器访问本机服务或云元数据。
fn validate_navigation_url(url: &str) -> Result<(), AgentError> {
    let trimmed = url.trim();
    if trimmed.eq_ignore_ascii_case("about:blank") {
        return Ok(());
    }
    let lower = trimmed.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err(AgentError::Tool(format!(
            "browser navigation scheme is not allowed: {url}"
        )));
    }
    let host = navigation_host(&lower)
        .ok_or_else(|| AgentError::Tool(format!("browser navigation has no host: {url}")))?;
    if is_blocked_navigation_host(host) || resolves_to_blocked(host) {
        return Err(AgentError::Tool(format!(
            "browser navigation to a local or private address is not allowed: {url}"
        )));
    }
    Ok(())
}

/// 域名解析结果是否落在 loopback / 私网 / 链路本地 / 未指定地址。
///
/// 字面 IP 已由 [`is_blocked_navigation_host`] 拦住；这里防的是「域名解析到
/// 127.0.0.1 或 169.254.169.254」的绕过。解析失败按 fail closed 处理：攻击者
/// 可以用一个解析暂时失败的私有域名先过校验，导航本身也一样会失败。
pub(crate) fn resolves_to_blocked(host: &str) -> bool {
    use std::net::ToSocketAddrs;
    let Ok(addrs) = (host, 0).to_socket_addrs() else {
        return true;
    };
    addrs
        .into_iter()
        .any(|addr| is_blocked_navigation_host(&addr.ip().to_string()))
}

/// 从已小写的 URL 里取 host（处理 IPv6 方括号与 userinfo）。
pub(crate) fn navigation_host(lower: &str) -> Option<&str> {
    let rest = lower.split_once("://").map(|(_, rest)| rest)?;
    let authority = rest.split(['/', '?']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    // `localhost.` 与 `localhost` 是同一个名字；尾点不去掉会绕过下面的字面比较。
    let host = host.trim_end_matches('.');
    (!host.is_empty()).then_some(host)
}

/// 页面内任意请求（含 `eval` 里的 fetch/XHR/WebSocket）是否必须拦掉。
///
/// 只校验顶层导航 URL 是不够的：`eval` 把任意表达式丢给 `Runtime.evaluate`，
/// 页面自己的 JS 也能直接 fetch `127.0.0.1` 或 `169.254.169.254`。
fn blocked_request_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    if lower.starts_with("data:") || lower.starts_with("blob:") || lower.starts_with("about:") {
        return false;
    }
    let Some(host) = navigation_host(&lower) else {
        // 没有 host 的非 data/blob/about 请求（file: 等）一律拦掉。
        return true;
    };
    is_blocked_navigation_host(host) || resolves_to_blocked(host)
}

pub(crate) fn is_blocked_navigation_host(host: &str) -> bool {
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    // 云厂商元数据服务的固定域名；它们不一定解析到链路本地地址。
    if matches!(
        host,
        "metadata.google.internal" | "metadata" | "instance-data" | "metadata.goog"
    ) {
        return true;
    }
    let Ok(ip) = host.parse::<std::net::IpAddr>() else {
        // 域名不做 DNS 解析：解析到私网的域名需要出口侧防护，这里只挡字面地址。
        return false;
    };
    match ip {
        std::net::IpAddr::V4(v4) => {
            v4.is_loopback() || v4.is_unspecified() || v4.is_private() || v4.is_link_local()
        }
        std::net::IpAddr::V6(v6) => {
            // 先判原生 IPv6 属性。`::1` 满足 IPv4-compatible 的形式（高 96 位为 0），
            // 若先走 `to_ipv4()` 会被当成 0.0.0.1 而漏掉 loopback 判定。
            if v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
            {
                return true;
            }
            // `to_ipv4` 同时覆盖 IPv4-mapped（::ffff:a.b.c.d）与 IPv4-compatible
            // （::a.b.c.d）两种写法；后者 `to_ipv4_mapped` 拦不到。
            if let Some(v4) = v6.to_ipv4()
                && (v4.is_loopback()
                    || v4.is_unspecified()
                    || v4.is_private()
                    || v4.is_link_local())
            {
                return true;
            }
            // NAT64（64:ff9b::/96 与 64:ff9b:1::/48）把内嵌的 IPv4 露出来。
            let segments = v6.segments();
            if segments[0] == 0x0064 && segments[1] == 0xff9b {
                let embedded = std::net::Ipv4Addr::new(
                    (segments[6] >> 8) as u8,
                    segments[6] as u8,
                    (segments[7] >> 8) as u8,
                    segments[7] as u8,
                );
                if embedded.is_loopback()
                    || embedded.is_unspecified()
                    || embedded.is_private()
                    || embedded.is_link_local()
                {
                    return true;
                }
            }
            false
        }
    }
}

/// 一个标签页（CDP target + flatten session）。
#[derive(Debug, Clone)]
pub struct BrowserTab {
    pub target_id: String,
    pub session_id: String,
    pub url: String,
}

/// 一个受控的浏览器实例。
pub struct Browser {
    child: Option<Child>,
    socket: WebSocket,
    tabs: Vec<BrowserTab>,
    active: usize,
    next_id: u64,
    user_data_dir: Option<PathBuf>,
}

impl Browser {
    /// 启动 headless 浏览器并连接浏览器级 target。
    pub fn launch(config: &BrowserConfig) -> Result<Self, AgentError> {
        let chrome = find_chrome(config.chrome.as_deref()).ok_or_else(|| {
            AgentError::Tool(
                "no Chrome/Chromium found; set TRIT_CHROME or install Chrome/Edge".into(),
            )
        })?;
        let user_data_dir = unique_temp_dir("trit-chrome");
        std::fs::create_dir_all(&user_data_dir)
            .map_err(|error| AgentError::Io(format!("chrome user-data-dir: {error}")))?;
        let mut command = Command::new(&chrome);
        // Chrome 跑在宿主全权限下：不 sanitize 会把 provider key 等全量环境带进去。
        crate::child_env::sanitize(&mut command);
        command
            .arg(if config.headless {
                "--headless=new"
            } else {
                "--headless"
            })
            .arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", user_data_dir.display()))
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-gpu")
            .arg("--disable-extensions")
            .arg("--disable-background-networking")
            .arg("about:blank")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for arg in &config.extra_args {
            command.arg(arg);
        }
        let child = command
            .spawn()
            .map_err(|error| AgentError::Io(format!("spawn {}: {error}", chrome.display())))?;
        // 启动中途失败时 kill 子进程并删临时目录；Child 的 Drop 不会 kill。
        let mut guard = LaunchGuard {
            child: Some(child),
            dir: Some(user_data_dir.clone()),
        };
        let (port, ws_path) = read_devtools_port(&user_data_dir, config.timeout)?;
        let socket = WebSocket::connect("127.0.0.1", port, &ws_path)?;
        Ok(Self {
            child: guard.child.take(),
            socket,
            tabs: Vec::new(),
            active: 0,
            next_id: 0,
            user_data_dir: guard.dir.take(),
        })
    }

    /// 新建标签页并导航；返回标签下标（0 起）。不关闭已有标签。
    pub fn open(&mut self, url: &str) -> Result<usize, AgentError> {
        validate_navigation_url(url)?;
        let created =
            self.command_with(None, "Target.createTarget", json!({"url": "about:blank"}))?;
        let target_id = created["targetId"]
            .as_str()
            .ok_or_else(|| AgentError::Tool("CDP createTarget returned no targetId".into()))?
            .to_owned();
        let attached = self.command_with(
            None,
            "Target.attachToTarget",
            json!({"targetId": target_id, "flatten": true}),
        )?;
        let session_id = attached["sessionId"]
            .as_str()
            .ok_or_else(|| AgentError::Tool("CDP attachToTarget returned no sessionId".into()))?
            .to_owned();
        self.command_with(Some(&session_id), "Page.enable", json!({}))?;
        self.command_with(Some(&session_id), "Runtime.enable", json!({}))?;
        // 在 CDP 层拦全部网络请求：导航 URL 校验管不到 eval 里的 fetch 与页面 JS。
        self.command_with(
            Some(&session_id),
            "Fetch.enable",
            json!({"patterns": [{"urlPattern": "*"}]}),
        )?;
        self.navigate_and_wait(&session_id, url)?;
        self.tabs.push(BrowserTab {
            target_id,
            session_id,
            url: url.to_owned(),
        });
        self.active = self.tabs.len() - 1;
        Ok(self.active)
    }

    /// 当前标签列表（下标、URL）。
    pub fn tabs(&self) -> Vec<(usize, String)> {
        self.tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| (index, tab.url.clone()))
            .collect()
    }

    /// 切换活动标签。
    pub fn select(&mut self, index: usize) -> Result<(), AgentError> {
        if index >= self.tabs.len() {
            return Err(AgentError::Tool(format!("unknown tab: {index}")));
        }
        self.active = index;
        Ok(())
    }

    /// 关闭标签；`Target.closeTarget` 是浏览器级命令，不需要 session。
    pub fn close_tab(&mut self, index: usize) -> Result<(), AgentError> {
        if index >= self.tabs.len() {
            return Err(AgentError::Tool(format!("unknown tab: {index}")));
        }
        let tab = self.tabs.remove(index);
        let _ = self.command_with(
            None,
            "Target.closeTarget",
            json!({"targetId": tab.target_id}),
        );
        if self.active >= self.tabs.len() {
            self.active = self.tabs.len().saturating_sub(1);
        }
        Ok(())
    }

    /// 导航并等待 `Page.loadEventFired`；超时 fail closed，避免在未加载页面上 eval。
    fn navigate_and_wait(&mut self, session: &str, url: &str) -> Result<(), AgentError> {
        validate_navigation_url(url)?;
        self.next_id += 1;
        let id = self.next_id;
        let mut message = json!({"id": id, "method": "Page.navigate", "params": {"url": url}});
        message["sessionId"] = json!(session);
        self.socket.send_text(&message.to_string())?;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if Instant::now() > deadline {
                return Err(AgentError::Tool(format!("browser load timeout: {url}")));
            }
            let text = self.socket.read_text()?;
            let value: Value = serde_json::from_str(&text)
                .map_err(|error| AgentError::Tool(format!("CDP frame: {error}")))?;
            if self.handle_event(&value)? {
                continue;
            }
            if value.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(error) = value.get("error") {
                    return Err(AgentError::Tool(format!("CDP Page.navigate: {error}")));
                }
                continue;
            }
            if value.get("method").and_then(Value::as_str) == Some("Page.loadEventFired") {
                return Ok(());
            }
        }
    }

    /// 在页面执行表达式，返回 `returnByValue` 的结果。
    pub fn eval(&mut self, expression: &str) -> Result<Value, AgentError> {
        let result = self.command(
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": true,
                "userGesture": true,
            }),
        )?;
        if let Some(exception) = result.get("exceptionDetails") {
            return Err(AgentError::Tool(format!(
                "browser eval failed: {exception}"
            )));
        }
        Ok(result
            .get("result")
            .and_then(|result| result.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    /// 截图 PNG 字节。宿主写入文件必须走 claim/cap-std，不在浏览器层直接落盘。
    pub fn screenshot_bytes(&mut self) -> Result<Vec<u8>, AgentError> {
        let result = self.command("Page.captureScreenshot", json!({"format": "png"}))?;
        let data = result["data"]
            .as_str()
            .ok_or_else(|| AgentError::Tool("CDP screenshot returned no data".into()))?;
        base64_decode(data).ok_or_else(|| AgentError::Tool("invalid base64 screenshot".into()))
    }

    fn command(&mut self, method: &str, params: Value) -> Result<Value, AgentError> {
        let session = self.active_session().map(str::to_owned);
        self.command_with(session.as_deref(), method, params)
    }

    fn active_session(&self) -> Option<&str> {
        self.tabs
            .get(self.active)
            .map(|tab| tab.session_id.as_str())
    }

    fn command_with(
        &mut self,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, AgentError> {
        self.next_id += 1;
        let id = self.next_id;
        let mut message = json!({"id": id, "method": method, "params": params});
        if let Some(session) = session {
            message["sessionId"] = json!(session);
        }
        self.socket.send_text(&message.to_string())?;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if Instant::now() > deadline {
                return Err(AgentError::Tool(format!("CDP {method} timed out")));
            }
            let text = self.socket.read_text()?;
            let value: Value = serde_json::from_str(&text)
                .map_err(|error| AgentError::Tool(format!("CDP frame: {error}")))?;
            if self.handle_event(&value)? {
                continue;
            }
            if value.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = value.get("error") {
                return Err(AgentError::Tool(format!("CDP {method}: {error}")));
            }
            return Ok(value.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    /// 处理需要本端应答的 CDP 事件；返回 `true` 表示这条消息已被消费。
    ///
    /// `Fetch.requestPaused` 必须当场放行或拒绝，否则页面会一直挂着。
    fn handle_event(&mut self, value: &Value) -> Result<bool, AgentError> {
        if value.get("method").and_then(Value::as_str) != Some("Fetch.requestPaused") {
            return Ok(false);
        }
        let Some(params) = value.get("params") else {
            return Ok(true);
        };
        let Some(request_id) = params.get("requestId").and_then(Value::as_str) else {
            return Ok(true);
        };
        let url = params
            .get("request")
            .and_then(|request| request.get("url"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let (method, extra) = if blocked_request_url(url) {
            (
                "Fetch.failRequest",
                json!({"errorReason": "BlockedByClient"}),
            )
        } else {
            ("Fetch.continueRequest", json!({}))
        };
        self.next_id += 1;
        let mut message = json!({
            "id": self.next_id,
            "method": method,
            "params": {"requestId": request_id},
        });
        if let Some(object) = message["params"].as_object_mut() {
            for (key, item) in extra.as_object().into_iter().flatten() {
                object.insert(key.clone(), item.clone());
            }
        }
        if let Some(session) = value.get("sessionId").and_then(Value::as_str) {
            message["sessionId"] = json!(session);
        }
        self.socket.send_text(&message.to_string())?;
        Ok(true)
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(dir) = self.user_data_dir.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// 启动中途失败的清理器：kill Chrome 并删除临时 user-data-dir。
struct LaunchGuard {
    child: Option<Child>,
    dir: Option<PathBuf>,
}

impl Drop for LaunchGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(dir) = self.dir.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn find_chrome(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return path.is_file().then(|| path.to_path_buf());
    }
    if let Ok(path) = std::env::var("TRIT_CHROME") {
        // 相对名经 PATH 解析，避免当前目录里的同名 exe 被当成 Chrome。
        let path = crate::child_env::resolve_program(&path);
        if path.is_file() {
            return Some(path);
        }
    }
    let mut candidates = vec![
        PathBuf::from(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
        PathBuf::from(r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe"),
        PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
        PathBuf::from(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"),
        PathBuf::from("/usr/bin/google-chrome"),
        PathBuf::from("/usr/bin/chromium"),
        PathBuf::from("/usr/bin/chromium-browser"),
    ];
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        candidates.push(PathBuf::from(local).join(r"Google\Chrome\Application\chrome.exe"));
    }
    if let Ok(home) = std::env::var("HOME") {
        candidates.push(
            PathBuf::from(&home)
                .join("Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
        );
    }
    candidates.into_iter().find(|path| path.is_file())
}

fn unique_temp_dir(prefix: &str) -> PathBuf {
    // 目录名必须不可预测：可预测的临时目录会被同机攻击者预先创建，塞一个
    // 伪造的 DevToolsActivePort，把 CDP 连接引到任意 WebSocket。
    use ring::rand::{SecureRandom, SystemRandom};
    let random = SystemRandom::new();
    for _ in 0..16 {
        let mut bytes = [0u8; 16];
        if random.fill(&mut bytes).is_err() {
            break;
        }
        let name: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let dir = std::env::temp_dir().join(format!("{prefix}-{name}"));
        if std::fs::create_dir(&dir).is_ok() {
            return dir;
        }
    }
    // 随机源不可用时的退化路径：进程内序号仍然避开固定/可预测路径。
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
    let _ = std::fs::create_dir(&dir);
    dir
}

fn read_devtools_port(dir: &Path, timeout: Duration) -> Result<(u16, String), AgentError> {
    let path = dir.join("DevToolsActivePort");
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(text) = std::fs::read_to_string(&path) {
            let mut lines = text.lines();
            if let (Some(port), Some(ws)) = (lines.next(), lines.next())
                && let Ok(port) = port.trim().parse::<u16>()
            {
                return Ok((port, ws.trim().to_owned()));
            }
        }
        if Instant::now() > deadline {
            return Err(AgentError::Tool(format!(
                "Chrome did not expose DevToolsActivePort under {}",
                dir.display()
            )));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct WebSocket {
    stream: TcpStream,
}

/// 单条 WebSocket 消息（含所有分片）的上限；防止对端无限分片吃光内存。
const MAX_WEBSOCKET_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

impl WebSocket {
    fn connect(host: &str, port: u16, path: &str) -> Result<Self, AgentError> {
        let mut stream = TcpStream::connect((host, port))
            .map_err(|error| AgentError::Io(format!("websocket connect {host}:{port}: {error}")))?;
        let timeout = Some(Duration::from_secs(30));
        stream
            .set_read_timeout(timeout)
            .map_err(|error| AgentError::Io(error.to_string()))?;
        stream
            .set_write_timeout(timeout)
            .map_err(|error| AgentError::Io(error.to_string()))?;
        let key = websocket_key();
        let host_header = if port == 80 {
            host.to_owned()
        } else {
            format!("{host}:{port}")
        };
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        )
        .map_err(|error| AgentError::Io(error.to_string()))?;
        stream
            .flush()
            .map_err(|error| AgentError::Io(error.to_string()))?;
        let mut response = Vec::new();
        let mut byte = [0u8; 1];
        while !response.ends_with(b"\r\n\r\n") {
            stream
                .read_exact(&mut byte)
                .map_err(|error| AgentError::Io(format!("websocket handshake: {error}")))?;
            response.push(byte[0]);
            if response.len() > 8192 {
                return Err(AgentError::Tool("websocket handshake too large".into()));
            }
        }
        let head = String::from_utf8_lossy(&response);
        if !head.starts_with("HTTP/1.1 101") {
            return Err(AgentError::Tool(format!(
                "websocket upgrade rejected: {}",
                head.lines().next().unwrap_or_default()
            )));
        }
        Ok(Self { stream })
    }

    fn send_text(&mut self, text: &str) -> Result<(), AgentError> {
        self.send_frame(0x1, text.as_bytes())
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), AgentError> {
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | opcode);
        if payload.len() < 126 {
            frame.push(0x80 | payload.len() as u8);
        } else if payload.len() <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        let mask = [0xA5u8, 0x5A, 0x0F, 0xF0];
        frame.extend_from_slice(&mask);
        for (index, byte) in payload.iter().enumerate() {
            frame.push(byte ^ mask[index % 4]);
        }
        self.stream
            .write_all(&frame)
            .and_then(|_| self.stream.flush())
            .map_err(|error| AgentError::Io(format!("websocket write: {error}")))
    }

    fn read_text(&mut self) -> Result<String, AgentError> {
        let mut payload = Vec::new();
        loop {
            let (fin, opcode, data) = self.read_frame()?;
            match opcode {
                0x1 | 0x0 => {
                    payload.extend_from_slice(&data);
                    if payload.len() > MAX_WEBSOCKET_MESSAGE_BYTES {
                        return Err(AgentError::Tool("websocket message too large".into()));
                    }
                    if fin {
                        return String::from_utf8(payload)
                            .map_err(|error| AgentError::Tool(format!("websocket text: {error}")));
                    }
                }
                0x9 => self.send_frame(0xA, &data)?,
                0xA => {}
                0x8 => return Err(AgentError::Tool("websocket closed by peer".into())),
                _ => {}
            }
        }
    }

    fn read_frame(&mut self) -> Result<(bool, u8, Vec<u8>), AgentError> {
        let mut head = [0u8; 2];
        self.stream
            .read_exact(&mut head)
            .map_err(|error| AgentError::Io(format!("websocket read: {error}")))?;
        let fin = head[0] & 0x80 != 0;
        let opcode = head[0] & 0x0F;
        let masked = head[1] & 0x80 != 0;
        let len = match head[1] & 0x7F {
            126 => {
                let mut bytes = [0u8; 2];
                self.stream
                    .read_exact(&mut bytes)
                    .map_err(|error| AgentError::Io(error.to_string()))?;
                u16::from_be_bytes(bytes) as usize
            }
            127 => {
                let mut bytes = [0u8; 8];
                self.stream
                    .read_exact(&mut bytes)
                    .map_err(|error| AgentError::Io(error.to_string()))?;
                u64::from_be_bytes(bytes) as usize
            }
            other => other as usize,
        };
        if len > 64 * 1024 * 1024 {
            return Err(AgentError::Tool("websocket frame too large".into()));
        }
        let mut mask = [0u8; 4];
        if masked {
            self.stream
                .read_exact(&mut mask)
                .map_err(|error| AgentError::Io(error.to_string()))?;
        }
        let mut payload = vec![0u8; len];
        self.stream
            .read_exact(&mut payload)
            .map_err(|error| AgentError::Io(error.to_string()))?;
        if masked {
            for (index, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[index % 4];
            }
        }
        Ok((fin, opcode, payload))
    }
}

fn websocket_key() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id() as u128;
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&nanos.to_le_bytes()[..8]);
    bytes[8..12].copy_from_slice(&((nanos >> 64) as u32).to_le_bytes());
    bytes[12..].copy_from_slice(&(pid as u32).to_le_bytes());
    base64_encode(&bytes)
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(BASE64[(n >> 18) as usize & 63] as char);
        out.push(BASE64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            BASE64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            BASE64[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for byte in text.bytes() {
        if byte == b'=' || byte.is_ascii_whitespace() {
            continue;
        }
        let value = BASE64.iter().position(|&candidate| candidate == byte)? as u32;
        buffer = (buffer << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_schemes_are_limited_to_http_https() {
        for allowed in [
            "https://example.com",
            "http://example.com:8080/run",
            "about:blank",
        ] {
            assert!(validate_navigation_url(allowed).is_ok(), "{allowed}");
        }
        for denied in [
            "file:///etc/passwd",
            "file:///C:/Users/rikka/.ssh/id_rsa",
            "data:text/html,<script>1</script>",
            "javascript:alert(1)",
            "ftp://example.com/x",
            // loopback / 私网 / 链路本地 / 云元数据：不让模型借浏览器打本机或内网。
            "http://127.0.0.1:8080",
            "http://localhost:3000",
            "http://[::1]:8080/",
            "http://10.0.0.1/",
            "http://192.168.1.1/",
            "http://169.254.169.254/latest/meta-data",
            // IPv4-compatible（::a.b.c.d）与 NAT64（64:ff9b::/96）绕过。
            "http://[::127.0.0.1]:8080/",
            "http://[64:ff9b::127.0.0.1]/",
            // 尾点形式与元数据域名。
            "http://localhost./",
            "http://metadata.google.internal/computeMetadata/v1/",
        ] {
            assert!(validate_navigation_url(denied).is_err(), "{denied}");
        }
    }

    #[test]
    fn base64_round_trips() {
        for payload in [b"" as &[u8], b"a", b"ab", b"abc", b"\x00\xff\x10"] {
            let encoded = base64_encode(payload);
            assert_eq!(base64_decode(&encoded).as_deref(), Some(payload));
        }
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
    }

    #[test]
    fn websocket_frames_round_trip_over_tcp() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            let head = String::from_utf8_lossy(&request);
            let key = head
                .lines()
                .find_map(|line| line.strip_prefix("Sec-WebSocket-Key: "))
                .unwrap()
                .trim()
                .to_owned();
            let accept = {
                use ring::digest;
                let mut input = key.into_bytes();
                input.extend_from_slice(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
                let digest = digest::digest(&digest::SHA1_FOR_LEGACY_USE_ONLY, &input);
                base64_encode(digest.as_ref())
            };
            write!(
                stream,
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            )
            .unwrap();
            stream.flush().unwrap();
            // 读一个客户端文本帧（带掩码），回显。
            let mut head = [0u8; 2];
            stream.read_exact(&mut head).unwrap();
            let len = (head[1] & 0x7F) as usize;
            let mut mask = [0u8; 4];
            stream.read_exact(&mut mask).unwrap();
            let mut payload = vec![0u8; len];
            stream.read_exact(&mut payload).unwrap();
            for (index, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[index % 4];
            }
            let mut frame = vec![0x81];
            frame.push(payload.len() as u8);
            frame.extend_from_slice(&payload);
            stream.write_all(&frame).unwrap();
        });
        let mut client = WebSocket::connect("127.0.0.1", address.port(), "/").unwrap();
        client.send_text("ping").unwrap();
        assert_eq!(client.read_text().unwrap(), "ping");
        server.join().unwrap();
    }

    #[test]
    #[ignore = "requires Chrome/Chromium (set TRIT_CHROME or install Chrome/Edge)"]
    fn launches_chrome_and_evaluates_expression() {
        let mut browser = Browser::launch(&BrowserConfig::default()).expect("launch chrome");
        browser
            .open("data:text/html,<title>trit</title><h1>hello</h1>")
            .expect("open page");
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            browser.eval("document.title").unwrap(),
            serde_json::json!("trit")
        );
        assert_eq!(
            browser
                .eval("document.querySelector('h1').textContent")
                .unwrap(),
            serde_json::json!("hello")
        );
    }

    #[test]
    #[ignore = "requires Chrome/Chromium (set TRIT_CHROME or install Chrome/Edge)"]
    fn multiple_tabs_are_independent() {
        let mut browser = Browser::launch(&BrowserConfig::default()).expect("launch chrome");
        let first = browser
            .open("data:text/html,<h1>one</h1>")
            .expect("open first");
        let second = browser
            .open("data:text/html,<h1>two</h1>")
            .expect("open second");
        assert_ne!(first, second);
        assert_eq!(browser.tabs().len(), 2);
        // 新标签自动成为活动页。
        assert_eq!(
            browser
                .eval("document.querySelector('h1').textContent")
                .unwrap(),
            serde_json::json!("two")
        );
        browser.select(first).unwrap();
        assert_eq!(
            browser
                .eval("document.querySelector('h1').textContent")
                .unwrap(),
            serde_json::json!("one")
        );
        browser.close_tab(second).unwrap();
        assert_eq!(browser.tabs().len(), 1);
    }
}
