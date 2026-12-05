//! HTTP MCP 客户端（JSON-RPC over POST /mcp）的传输层回归。
//!
//! 覆盖：URL 白名单、JSON 与 SSE 两种响应形态、错误分类（应用层失败 vs 结果不明）、
//! 工具列表缓存与刷新、请求头透传、响应 id 校验。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{Value, json};
use trit_host::AgentError;
use trit_host::mcp_http::{HttpMcpClient, HttpMcpSpec};

/// 请求处理方法签名。
type Handler = dyn Fn(&Value, &BTreeMap<String, String>) -> (u16, String, String) + Send + Sync;

/// 一条收到的请求，供断言用。
#[derive(Debug, Clone)]
struct SeenRequest {
    method: String,
    headers: BTreeMap<String, String>,
    body: Value,
}

struct MockMcp {
    port: u16,
    stop: Arc<AtomicBool>,
    seen: Arc<Mutex<Vec<SeenRequest>>>,
    handle: Option<JoinHandle<()>>,
}

impl MockMcp {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&Value, &BTreeMap<String, String>) -> (u16, String, String) + Send + Sync + 'static,
    {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let handler: Arc<Handler> = Arc::new(handler);
        let stop_thread = Arc::clone(&stop);
        let seen_thread = Arc::clone(&seen);
        let handle = thread::spawn(move || {
            // 阻塞 accept + 每连接独立线程：避免非阻塞轮询与关闭时序上的竞态。
            while let Ok((stream, _)) = listener.accept() {
                if stop_thread.load(Ordering::SeqCst) {
                    break;
                }
                let handler = Arc::clone(&handler);
                let seen = Arc::clone(&seen_thread);
                thread::spawn(move || {
                    let mut stream = stream;
                    let _ = serve_connection(&mut stream, &handler, &seen);
                });
            }
        });
        Self {
            port,
            stop,
            seen,
            handle: Some(handle),
        }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.port)
    }

    fn client(&self, name: &str, headers: Vec<(String, String)>) -> HttpMcpClient {
        HttpMcpClient::new(HttpMcpSpec {
            allow_private_network: false,
            name: name.to_owned(),
            url: self.url(),
            headers,
            timeout_secs: 5,
            tools_ttl_secs: 60,
        })
    }

    fn methods(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.method.clone())
            .collect()
    }

    fn requests(&self) -> Vec<SeenRequest> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for MockMcp {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // 唤醒阻塞中的 accept。
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// 在一条连接上循环处理请求（HTTP/1.1 keep-alive）；客户端关闭或空闲超时即退出。
fn serve_connection(
    stream: &mut std::net::TcpStream,
    handler: &Arc<Handler>,
    seen: &Arc<Mutex<Vec<SeenRequest>>>,
) -> std::io::Result<()> {
    use std::io::{BufRead, BufReader, Read, Write};

    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    loop {
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut request_line = String::new();
        match reader.read_line(&mut request_line) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Ok(());
            }
            Err(error) => return Err(error),
        }
        if request_line.trim().is_empty() {
            continue;
        }
        let mut headers = BTreeMap::new();
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 || line.trim().is_empty() {
                break;
            }
            if let Some((key, value)) = line.split_once(':') {
                let key = key.trim().to_ascii_lowercase();
                let value = value.trim().to_owned();
                if key == "content-length" {
                    content_length = value.parse().unwrap_or(0);
                }
                headers.insert(key, value);
            }
        }
        let mut body = vec![0u8; content_length];
        reader.read_exact(&mut body)?;
        let close = headers
            .get("connection")
            .is_some_and(|value| value.eq_ignore_ascii_case("close"));
        let payload: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        if payload.is_null() {
            let reply = json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": {"code": -32700, "message": "parse error"}
            })
            .to_string();
            write!(
                stream,
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )?;
            stream.flush()?;
            return Ok(());
        }
        let method = payload["method"].as_str().unwrap_or_default().to_owned();
        seen.lock().unwrap().push(SeenRequest {
            method,
            headers: headers.clone(),
            body: payload.clone(),
        });

        let (status, content_type, body) = handler(&payload, &headers);
        let reason = match status {
            200 => "OK",
            400 => "Bad Request",
            500 => "Internal Server Error",
            _ => "Status",
        };
        let connection_header = if close {
            "Connection: close\r\n"
        } else {
            "Connection: keep-alive\r\n"
        };
        write!(
            stream,
            "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{connection_header}\r\n",
            body.len()
        )?;
        stream.write_all(body.as_bytes())?;
        stream.flush()?;
        if close {
            return Ok(());
        }
    }
}

fn json_reply(value: Value) -> (u16, String, String) {
    (200, "application/json".to_owned(), value.to_string())
}

/// 标准三层响应：initialize / tools/list / tools/call。
fn standard_handler(request: &Value, _headers: &BTreeMap<String, String>) -> (u16, String, String) {
    let id = request["id"].clone();
    let result = match request["method"].as_str().unwrap_or_default() {
        "initialize" => json!({"protocolVersion": "2024-11-05", "capabilities": {}}),
        "tools/list" => json!({"tools": [{"name": "download_add", "description": "add"}]}),
        "tools/call" => json!({"content": [{"type": "text", "text": "ok"}], "isError": false}),
        other => panic!("unexpected method {other}"),
    };
    json_reply(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

#[test]
fn plaintext_http_is_rejected_off_loopback() {
    for url in [
        "http://example.com/mcp",
        "http://10.0.0.1:8080/mcp",
        "http://user:pass@example.com/mcp",
    ] {
        let client = HttpMcpClient::new(HttpMcpSpec {
            allow_private_network: false,
            name: "bad".into(),
            url: url.into(),
            headers: Vec::new(),
            timeout_secs: 1,
            tools_ttl_secs: 1,
        });
        let error = client.tools().unwrap_err();
        assert!(
            matches!(error, AgentError::Tool(ref message) if message.contains("only allowed on loopback")),
            "{url}: {error}"
        );
    }
}

#[test]
fn non_http_schemes_and_empty_urls_are_rejected() {
    for (url, needle) in [
        ("ftp://example.com/mcp", "must use https"),
        ("example.com/mcp", "must use https"),
        ("   ", "url is empty"),
        ("file:///tmp/mcp", "must use https"),
    ] {
        let client = HttpMcpClient::new(HttpMcpSpec {
            allow_private_network: false,
            name: "bad".into(),
            url: url.into(),
            headers: Vec::new(),
            timeout_secs: 1,
            tools_ttl_secs: 1,
        });
        let error = client.tools().unwrap_err();
        assert!(
            matches!(error, AgentError::Tool(ref message) if message.contains(needle)),
            "{url}: {error}"
        );
    }
}

#[test]
fn loopback_variants_are_accepted_before_connecting() {
    // `localhost` 与 `[::1]` 都在白名单内；只验证校验通过后进入传输层，
    // 因此这里断言错误不再是 URL 策略拒绝。
    for url in [
        "http://localhost:1/mcp",
        "http://127.0.0.1:1/mcp",
        "http://[::1]:1/mcp",
    ] {
        let client = HttpMcpClient::new(HttpMcpSpec {
            allow_private_network: false,
            name: "loop".into(),
            url: url.into(),
            headers: Vec::new(),
            timeout_secs: 1,
            tools_ttl_secs: 1,
        });
        let error = client.tools().unwrap_err();
        assert!(
            matches!(error, AgentError::ToolInDoubt(_)),
            "{url}: {error}"
        );
    }
}

#[test]
fn https_to_private_and_metadata_addresses_is_rejected_unless_opted_in() {
    for url in [
        "https://169.254.169.254/mcp",
        "https://10.0.0.1/mcp",
        "https://metadata.google.internal/mcp",
    ] {
        let client = HttpMcpClient::new(HttpMcpSpec {
            name: "ssrf".into(),
            url: url.into(),
            headers: Vec::new(),
            timeout_secs: 1,
            tools_ttl_secs: 1,
            allow_private_network: false,
        });
        let error = client.tools().unwrap_err();
        assert!(
            matches!(error, AgentError::Tool(ref message) if message.contains("private, link-local or metadata")),
            "{url}: {error}"
        );
    }

    // 显式打开后不再被 URL 策略拦：这里只断言错误不是策略拒绝。
    let client = HttpMcpClient::new(HttpMcpSpec {
        name: "ssrf".into(),
        url: "https://10.0.0.1/mcp".into(),
        headers: Vec::new(),
        timeout_secs: 1,
        tools_ttl_secs: 1,
        allow_private_network: true,
    });
    let error = client.tools().unwrap_err();
    assert!(
        !matches!(error, AgentError::Tool(ref message) if message.contains("private, link-local or metadata")),
        "{error}"
    );
}

#[test]
fn https_is_allowed_and_fails_only_in_transport() {
    let client = HttpMcpClient::new(HttpMcpSpec {
        allow_private_network: false,
        name: "tls".into(),
        url: "https://127.0.0.1:1/mcp".into(),
        headers: Vec::new(),
        timeout_secs: 1,
        tools_ttl_secs: 1,
    });
    let error = client.tools().unwrap_err();
    match error {
        AgentError::ToolInDoubt(message) => assert!(message.contains("transport"), "{message}"),
        other => panic!("expected transport failure, got {other}"),
    }
}

#[test]
fn tools_list_and_call_round_trip() {
    let server = MockMcp::start(standard_handler);
    let client = server.client("mock", Vec::new());
    let tools = client.tools().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "download_add");
    let result = client
        .call("download_add", json!({"url": "https://example.com/a.zip"}))
        .unwrap();
    assert_eq!(result["content"][0]["text"], "ok");

    assert_eq!(
        server.methods(),
        vec!["initialize", "tools/list", "tools/call"]
    );
    let call = &server.requests()[2];
    assert_eq!(call.body["params"]["name"], "download_add");
    assert_eq!(
        call.body["params"]["arguments"]["url"],
        "https://example.com/a.zip"
    );
}

#[test]
fn initialize_is_sent_once_per_client() {
    let server = MockMcp::start(standard_handler);
    let client = server.client("mock", Vec::new());
    client.tools().unwrap();
    client.tools().unwrap();
    client.call("download_add", json!({})).unwrap();
    let methods = server.methods();
    assert_eq!(methods.iter().filter(|m| **m == "initialize").count(), 1);
    assert_eq!(methods.iter().filter(|m| **m == "tools/list").count(), 1);
}

#[test]
fn tools_are_cached_until_refresh() {
    let server = MockMcp::start(standard_handler);
    let client = server.client("mock", Vec::new());
    client.tools().unwrap();
    client.tools().unwrap();
    assert_eq!(
        server
            .methods()
            .iter()
            .filter(|m| **m == "tools/list")
            .count(),
        1
    );

    client.refresh();
    client.tools().unwrap();
    assert_eq!(
        server
            .methods()
            .iter()
            .filter(|m| **m == "tools/list")
            .count(),
        2
    );
}

#[test]
fn headers_are_forwarded_verbatim() {
    let server = MockMcp::start(standard_handler);
    let client = server.client(
        "mock",
        vec![("Authorization".into(), "Bearer secret".into())],
    );
    client.tools().unwrap();
    for request in server.requests() {
        assert_eq!(
            request.headers.get("authorization").map(String::as_str),
            Some("Bearer secret")
        );
        assert_eq!(
            request.headers.get("content-type").map(String::as_str),
            Some("application/json")
        );
        assert_eq!(
            request.headers.get("accept").map(String::as_str),
            Some("application/json, text/event-stream")
        );
    }
}

#[test]
fn json_rpc_error_is_an_application_failure() {
    let server = MockMcp::start(|request: &Value, _: &BTreeMap<String, String>| {
        if request["method"] == "initialize" {
            return json_reply(json!({
                "jsonrpc": "2.0",
                "id": request["id"],
                "result": {"protocolVersion": "2024-11-05"}
            }));
        }
        json_reply(json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "error": {"code": -32601, "message": "method not found"}
        }))
    });
    let client = server.client("mock", Vec::new());
    let error = client.tools().unwrap_err();
    match error {
        AgentError::Tool(message) => {
            assert!(message.contains("method not found"), "{message}");
        }
        other => panic!("application errors must stay retryable, got {other}"),
    }
}

#[test]
fn http_error_status_is_in_doubt() {
    let server = MockMcp::start(|_request: &Value, _: &BTreeMap<String, String>| {
        (500, "application/json".to_owned(), "boom".to_owned())
    });
    let client = server.client("mock", Vec::new());
    let error = client.tools().unwrap_err();
    match error {
        AgentError::ToolInDoubt(message) => {
            assert!(message.contains("HTTP 500"), "{message}");
            assert!(message.contains("boom"), "{message}");
        }
        other => panic!("HTTP errors must be in doubt, got {other}"),
    }
}

#[test]
fn response_id_mismatch_is_in_doubt() {
    let server = MockMcp::start(|_request: &Value, _: &BTreeMap<String, String>| {
        json_reply(json!({
            "jsonrpc": "2.0",
            "id": 999,
            "result": {"tools": []}
        }))
    });
    let client = server.client("mock", Vec::new());
    let error = client.tools().unwrap_err();
    match error {
        AgentError::ToolInDoubt(message) => {
            assert!(message.contains("response id mismatch"), "{message}");
        }
        other => panic!("id mismatch must be in doubt, got {other}"),
    }
}

#[test]
fn tools_list_without_tools_field_fails() {
    let server = MockMcp::start(|request: &Value, _: &BTreeMap<String, String>| {
        json_reply(json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": {}
        }))
    });
    let client = server.client("mock", Vec::new());
    let error = client.tools().unwrap_err();
    match error {
        AgentError::Tool(message) => assert!(message.contains("returned no tools"), "{message}"),
        other => panic!("expected application failure, got {other}"),
    }
}

#[test]
fn sse_response_uses_the_last_data_event() {
    let server = MockMcp::start(|request: &Value, _: &BTreeMap<String, String>| {
        let id = request["id"].clone();
        let result = match request["method"].as_str().unwrap_or_default() {
            "initialize" => json!({"protocolVersion": "2024-11-05"}),
            "tools/list" => json!({"tools": [{"name": "from_sse"}]}),
            _ => json!({}),
        };
        let first = json!({"jsonrpc": "2.0", "id": id, "result": {}});
        let last = json!({"jsonrpc": "2.0", "id": id, "result": result});
        (
            200,
            "text/event-stream".to_owned(),
            format!("event: message\ndata: {first}\n\nevent: message\ndata: {last}\n\n"),
        )
    });
    let client = server.client("mock", Vec::new());
    let tools = client.tools().unwrap();
    assert_eq!(tools[0].name, "from_sse");
}

#[test]
fn sse_without_data_is_in_doubt() {
    let server = MockMcp::start(|_request: &Value, _: &BTreeMap<String, String>| {
        (
            200,
            "text/event-stream".to_owned(),
            "event: message\n\n".to_owned(),
        )
    });
    let client = server.client("mock", Vec::new());
    let error = client.tools().unwrap_err();
    match error {
        AgentError::ToolInDoubt(message) => {
            assert!(message.contains("no SSE data"), "{message}");
        }
        other => panic!("expected in-doubt, got {other}"),
    }
}

#[test]
fn non_json_body_without_brace_falls_back_to_sse() {
    let server = MockMcp::start(|_request: &Value, _: &BTreeMap<String, String>| {
        (200, "text/plain".to_owned(), "hello".to_owned())
    });
    let client = server.client("mock", Vec::new());
    let error = client.tools().unwrap_err();
    assert!(
        matches!(error, AgentError::ToolInDoubt(ref message) if message.contains("no SSE data")),
        "{error}"
    );
}

#[test]
fn tools_call_with_is_error_is_an_application_failure() {
    let server = MockMcp::start(|request: &Value, _: &BTreeMap<String, String>| {
        let id = request["id"].clone();
        let result = match request["method"].as_str().unwrap_or_default() {
            "initialize" => json!({"protocolVersion": "2024-11-05"}),
            "tools/call" => json!({"content": [], "isError": true}),
            _ => json!({"tools": []}),
        };
        json_reply(json!({"jsonrpc": "2.0", "id": id, "result": result}))
    });
    let client = server.client("mock", Vec::new());
    let error = client.call("download_add", json!({})).unwrap_err();
    match error {
        AgentError::Tool(message) => assert!(message.contains("isError"), "{message}"),
        other => panic!("isError must not be in doubt, got {other}"),
    }
}

#[test]
fn tool_list_is_truncated_at_the_cache_limit() {
    let server = MockMcp::start(|request: &Value, _: &BTreeMap<String, String>| {
        let id = request["id"].clone();
        let result = match request["method"].as_str().unwrap_or_default() {
            "initialize" => json!({"protocolVersion": "2024-11-05"}),
            "tools/list" => {
                let tools: Vec<Value> = (0..5000)
                    .map(|index| json!({"name": format!("tool_{index}")}))
                    .collect();
                json!({"tools": tools})
            }
            _ => json!({}),
        };
        json_reply(json!({"jsonrpc": "2.0", "id": id, "result": result}))
    });
    let client = server.client("mock", Vec::new());
    let tools = client.tools().unwrap();
    assert_eq!(tools.len(), 4096);
    assert_eq!(tools[0].name, "tool_0");
    assert_eq!(tools[4095].name, "tool_4095");
}

#[test]
fn name_falls_back_to_url_when_blank() {
    let server = MockMcp::start(standard_handler);
    let client = server.client("   ", Vec::new());
    assert_eq!(client.name(), server.url());
    let client = server.client("named", Vec::new());
    assert_eq!(client.name(), "named");
    assert_eq!(client.spec().tools_ttl_secs, 60);
    assert_eq!(client.spec().timeout_secs, 5);
}
