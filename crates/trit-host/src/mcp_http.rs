//! HTTP MCP 客户端（Streamable HTTP 子集）：JSON-RPC 2.0 over `POST /mcp`。
//!
//! 只实现工具发现与调用：`initialize` → `tools/list` → `tools/call`。
//! 响应可以是普通 JSON，也可以是 SSE（`data:` 行）；工具列表首次成功后缓存，
//! 失败不缓存，下次重试。响应体有上限，避免异常服务端拖垮进程。

use std::io::{Cursor, Read};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::AgentError;
use crate::provider_stream::read_sse_events;
use crate::supervisor::McpTool;

/// 单次响应体上限；工具列表与调用结果都应远小于此值。
const MAX_BODY_BYTES: u64 = 8 * 1024 * 1024;
/// 工具列表缓存上限：异常服务端返回超长列表时截断。
const MAX_CACHED_TOOLS: usize = 4096;

/// HTTP MCP server 配置；FluxDown 的 `/mcp` 即此形态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HttpMcpSpec {
    pub name: String,
    pub url: String,
    /// 附加请求头，例如 `Authorization: Bearer <token>`。
    pub headers: Vec<(String, String)>,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    /// 工具列表缓存时间；服务端工具变更后最多等这么久。
    #[serde(default = "default_tools_ttl_secs")]
    pub tools_ttl_secs: u64,
    /// 显式允许连到私网 / 链路本地 / 元数据地址的 https 端点；默认拒绝。
    pub allow_private_network: bool,
}

impl Default for HttpMcpSpec {
    fn default() -> Self {
        Self {
            name: String::new(),
            url: String::new(),
            headers: Vec::new(),
            timeout_secs: default_timeout_secs(),
            tools_ttl_secs: default_tools_ttl_secs(),
            allow_private_network: false,
        }
    }
}

fn default_timeout_secs() -> u64 {
    30
}

fn default_tools_ttl_secs() -> u64 {
    60
}

pub struct HttpMcpClient {
    spec: HttpMcpSpec,
    /// 复用连接池；不要每次请求新建 Agent。
    agent: ureq::Agent,
    next_id: AtomicU64,
    initialized: AtomicBool,
    tools: Mutex<Option<(Instant, Vec<McpTool>)>>,
}

impl HttpMcpClient {
    pub fn new(spec: HttpMcpSpec) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(spec.timeout_secs.max(1)))
            // 与远程子智能体客户端一致：不跟随 3xx，避免凭据头被带到别处。
            .redirects(0)
            .build();
        Self {
            spec,
            agent,
            next_id: AtomicU64::new(0),
            initialized: AtomicBool::new(false),
            tools: Mutex::new(None),
        }
    }

    pub fn name(&self) -> &str {
        if self.spec.name.trim().is_empty() {
            self.spec.url.as_str()
        } else {
            self.spec.name.as_str()
        }
    }

    pub fn spec(&self) -> &HttpMcpSpec {
        &self.spec
    }

    /// 发现工具；成功后缓存 TTL 时间，失败不缓存。
    pub fn tools(&self) -> Result<Vec<McpTool>, AgentError> {
        validate_http_mcp_url(&self.spec)?;
        let now = Instant::now();
        {
            let cache = self
                .tools
                .lock()
                .map_err(|_| AgentError::Tool("HTTP MCP tool cache is poisoned".into()))?;
            if let Some((cached_at, tools)) = cache.as_ref()
                && now.duration_since(*cached_at)
                    < Duration::from_secs(self.spec.tools_ttl_secs.max(1))
            {
                return Ok(tools.clone());
            }
        }
        self.initialize()?;
        let result = self.rpc("tools/list", json!({}))?;
        let mut tools: Vec<McpTool> = serde_json::from_value(
            result
                .get("tools")
                .cloned()
                .ok_or_else(|| AgentError::Tool("HTTP MCP tools/list returned no tools".into()))?,
        )
        .map_err(|error| AgentError::Tool(format!("HTTP MCP tools/list: {error}")))?;
        if tools.len() > MAX_CACHED_TOOLS {
            tools.truncate(MAX_CACHED_TOOLS);
        }
        *self
            .tools
            .lock()
            .map_err(|_| AgentError::Tool("HTTP MCP tool cache is poisoned".into()))? =
            Some((now, tools.clone()));
        Ok(tools)
    }

    /// 强制下次 `tools()` 重新请求；用于服务端工具变更后的手动刷新。
    pub fn refresh(&self) {
        if let Ok(mut cache) = self.tools.lock() {
            *cache = None;
        }
    }

    pub fn call(&self, tool: &str, arguments: Value) -> Result<Value, AgentError> {
        validate_http_mcp_url(&self.spec)?;
        self.initialize()?;
        let result = self.rpc("tools/call", json!({"name": tool, "arguments": arguments}))?;
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            return Err(AgentError::Tool(format!(
                "HTTP MCP {} returned isError: {}",
                self.name(),
                result
            )));
        }
        Ok(result)
    }

    fn initialize(&self) -> Result<(), AgentError> {
        if self.initialized.load(Ordering::SeqCst) {
            return Ok(());
        }
        let _ = self.rpc(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "trit-host", "version": env!("CARGO_PKG_VERSION")},
            }),
        )?;
        self.initialized.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn rpc(&self, method: &str, params: Value) -> Result<Value, AgentError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let body = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let mut request = self
            .agent
            .post(self.spec.url.trim())
            .set("Content-Type", "application/json")
            .set("Accept", "application/json, text/event-stream");
        for (key, value) in &self.spec.headers {
            request = request.set(key, value);
        }
        let response = match request.send_string(&body.to_string()) {
            Ok(response) => response,
            Err(ureq::Error::Status(code, response)) => {
                let text = read_body(response);
                // 服务端可能已经执行了工具再返回 5xx：结果不明，不能当成可重试的失败。
                return Err(AgentError::ToolInDoubt(format!(
                    "HTTP MCP {method} returned HTTP {code}: {}",
                    text.chars().take(512).collect::<String>()
                )));
            }
            Err(error) => {
                return Err(AgentError::ToolInDoubt(format!(
                    "HTTP MCP {} {method} transport: {error}",
                    self.name()
                )));
            }
        };
        let content_type = response
            .header("Content-Type")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let text = read_body(response);
        let payload =
            if content_type.contains("text/event-stream") || !text.trim_start().starts_with('{') {
                collect_sse_data(&text)?
            } else {
                text
            };
        let value: Value = serde_json::from_str(payload.trim())
            .map_err(|error| AgentError::ToolInDoubt(format!("HTTP MCP {method}: {error}")))?;
        if let Some(error) = value.get("error") {
            // JSON-RPC 明确的错误响应是应用层拒绝，工具没有执行。
            return Err(AgentError::Tool(format!("HTTP MCP {method}: {error}")));
        }
        if value.get("id").and_then(Value::as_u64) != Some(id) {
            return Err(AgentError::ToolInDoubt(format!(
                "HTTP MCP {method}: response id mismatch"
            )));
        }
        Ok(value.get("result").cloned().unwrap_or(Value::Null))
    }
}

fn read_body(response: ureq::Response) -> String {
    let mut bytes = Vec::new();
    let _ = response
        .into_reader()
        .take(MAX_BODY_BYTES + 1)
        .read_to_end(&mut bytes);
    if bytes.len() as u64 > MAX_BODY_BYTES {
        bytes.truncate(MAX_BODY_BYTES as usize);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// 从 SSE 流里取最后一条 `data:` 负载；没有事件头时原样返回。
fn collect_sse_data(text: &str) -> Result<String, AgentError> {
    let mut last = String::new();
    read_sse_events(Cursor::new(text), |event| {
        if !event.data.trim().is_empty() {
            last = event.data.clone();
        }
        Ok(())
    })?;
    if last.is_empty() {
        return Err(AgentError::ToolInDoubt(
            "HTTP MCP returned no SSE data".into(),
        ));
    }
    Ok(last)
}

/// HTTP MCP 端点只允许 https，或 loopback 上的明文 http。
///
/// 配置里的 `headers` 可能带 `Authorization`；明文发往非 loopback 等于把凭据
/// 交给网络上的任意中间人。
///
/// https 同样要过 SSRF 闸门：调用会带上宿主配的凭据，端点地址一旦落在内网或元数据
/// 服务上就是拿宿主当跳板。loopback 显式放行（本地 MCP 服务是常见用法），其余主机
/// 必须是公网地址：字面私网/链路本地/元数据地址直接拒，域名解析进这些段也拒，解析
/// 失败按 fail closed。确实要连私网端点时由操作员显式打开 `allow_private_network`。
fn validate_http_mcp_url(spec: &HttpMcpSpec) -> Result<(), AgentError> {
    let trimmed = spec.url.trim();
    if trimmed.is_empty() {
        return Err(AgentError::Tool("HTTP MCP url is empty".into()));
    }
    let lower = trimmed.to_ascii_lowercase();
    let https = lower.starts_with("https://");
    if !https && !lower.starts_with("http://") {
        return Err(AgentError::Tool(format!(
            "HTTP MCP url must use https (or loopback http): {trimmed}"
        )));
    }
    let host = crate::browser::navigation_host(&lower).unwrap_or_default();
    if host.is_empty() {
        return Err(AgentError::Tool(format!(
            "HTTP MCP url has no host: {trimmed}"
        )));
    }
    if matches!(host, "127.0.0.1" | "localhost" | "::1") {
        return Ok(());
    }
    if !https {
        return Err(AgentError::Tool(format!(
            "plaintext http MCP url is only allowed on loopback: {trimmed}"
        )));
    }
    if spec.allow_private_network {
        return Ok(());
    }
    if crate::browser::is_blocked_navigation_host(host) || crate::browser::resolves_to_blocked(host)
    {
        return Err(AgentError::Tool(format!(
            "https MCP url points at a loopback, private, link-local or metadata address: {trimmed}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    fn mock_server() -> (u16, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                let mut content_length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_length = value.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; content_length];
                reader.read_exact(&mut body).unwrap();
                let request: Value = serde_json::from_slice(&body).unwrap();
                let id = request["id"].clone();
                let method = request["method"].as_str().unwrap_or_default();
                let result = match method {
                    "initialize" => json!({
                        "protocolVersion": "2024-11-05",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "mock", "version": "1"}
                    }),
                    "tools/list" => json!({
                        "tools": [{
                            "name": "download_add",
                            "description": "add a download",
                            "inputSchema": {"type": "object"}
                        }]
                    }),
                    "tools/call" => json!({"content": [], "isError": false}),
                    _ => json!({}),
                };
                let response = json!({"jsonrpc": "2.0", "id": id, "result": result});
                let body = serde_json::to_string(&response).unwrap();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                stream.flush().unwrap();
            }
        });
        (port, handle)
    }

    #[test]
    fn discovers_and_calls_tools() {
        let (port, handle) = mock_server();
        let client = HttpMcpClient::new(HttpMcpSpec {
            allow_private_network: false,
            name: "mock".into(),
            url: format!("http://127.0.0.1:{port}/mcp"),
            headers: Vec::new(),
            timeout_secs: 5,
            tools_ttl_secs: 60,
        });
        let tools = client.tools().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "download_add");
        client
            .call("download_add", json!({"url": "https://example.com/a.zip"}))
            .unwrap();
        handle.join().unwrap();
    }
}
