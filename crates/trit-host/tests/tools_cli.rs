//! `trit-host tools` 的进程级回归：内置目录与 HTTP MCP 动态路由。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "trit-tools-cli-{tag}-{}-{nanos}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

/// 最小 HTTP MCP 桩：只答 initialize / tools/list。
struct MockMcp {
    port: u16,
    stop: Arc<AtomicBool>,
    methods: Arc<Mutex<Vec<String>>>,
    handle: Option<JoinHandle<()>>,
}

impl MockMcp {
    fn start(tools: Value) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let methods = Arc::new(Mutex::new(Vec::new()));
        let stop_thread = Arc::clone(&stop);
        let methods_thread = Arc::clone(&methods);
        let handle = std::thread::spawn(move || {
            while let Ok((stream, _)) = listener.accept() {
                if stop_thread.load(Ordering::SeqCst) {
                    break;
                }
                let tools = tools.clone();
                let methods = Arc::clone(&methods_thread);
                std::thread::spawn(move || {
                    let mut stream = stream;
                    let _ = serve(&mut stream, &tools, &methods);
                });
            }
        });
        Self {
            port,
            stop,
            methods,
            handle: Some(handle),
        }
    }
}

impl Drop for MockMcp {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn serve(
    stream: &mut std::net::TcpStream,
    tools: &Value,
    methods: &Arc<Mutex<Vec<String>>>,
) -> std::io::Result<()> {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    loop {
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut line = String::new();
        match reader.read_line(&mut line) {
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
        let mut length = 0usize;
        let mut close = false;
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header)? == 0 || header.trim().is_empty() {
                break;
            }
            let lower = header.to_ascii_lowercase();
            if let Some(value) = lower.strip_prefix("content-length:") {
                length = value.trim().parse().unwrap_or(0);
            }
            if let Some(value) = lower.strip_prefix("connection:") {
                close = value.trim() == "close";
            }
        }
        let mut body = vec![0u8; length];
        reader.read_exact(&mut body)?;
        let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        if request.is_null() {
            let reply = "{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{\"code\":-32700,\"message\":\"parse error\"}}".to_owned();
            write!(
                stream,
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )?;
            stream.flush()?;
            return Ok(());
        }
        let id = request["id"].clone();
        let method = request["method"].as_str().unwrap_or_default().to_owned();
        methods.lock().unwrap().push(method.clone());
        let result = match method.as_str() {
            "initialize" => json!({"protocolVersion": "2024-11-05"}),
            "tools/list" => json!({"tools": tools}),
            _ => json!({}),
        };
        let payload = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
        let connection = if close {
            "Connection: close\r\n"
        } else {
            "Connection: keep-alive\r\n"
        };
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{connection}\r\n{payload}",
            payload.len()
        )?;
        stream.flush()?;
        if close {
            return Ok(());
        }
    }
}

fn run(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn tools_lists_builtin_tools_without_mcp() {
    let output = run(&["tools", "--compact"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let names: Vec<&str> = report["builtin"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"read_file"));
    assert!(names.contains(&"write_file"));
    assert!(names.contains(&"bash"));
    assert!(names.contains(&"browser"));
    assert!(report.get("mcp").is_none());
}

#[test]
fn http_mcp_routes_are_exposed_without_escalating_read_only() {
    let server = MockMcp::start(json!([
        {
            "name": "echo",
            "description": "echo back",
            "inputSchema": {"type": "object"},
            "annotations": {"readOnlyHint": true}
        },
        {"name": "bare"}
    ]));
    let dir = temp_dir("routes");
    let config = dir.join("mcp.json");
    std::fs::write(
        &config,
        json!({
            "mcp_http": [{
                "name": "mock",
                "url": format!("http://127.0.0.1:{}/mcp", server.port),
                "timeout_secs": 5
            }]
        })
        .to_string(),
    )
    .unwrap();

    let output = run(&[
        "tools",
        "--mcp-config",
        config.to_str().unwrap(),
        "--compact",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let routes = report["mcp"].as_array().unwrap();
    assert_eq!(routes.len(), 2);
    let names: Vec<_> = routes
        .iter()
        .map(|route| route["exposed_name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["mcp__mock__bare", "mcp__mock__echo"]);
    let echo = routes.iter().find(|route| route["tool"] == "echo").unwrap();
    assert_eq!(echo["declared_read_only"], true);
    assert_eq!(echo["description"], "echo back");
    let bare = routes.iter().find(|route| route["tool"] == "bare").unwrap();
    assert_eq!(bare["declared_read_only"], false);
    assert_eq!(bare["description"], "MCP tool mock.bare");
    assert_eq!(
        server
            .methods
            .lock()
            .unwrap()
            .iter()
            .filter(|method| method == &"tools/list")
            .count(),
        1
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn empty_mcp_config_yields_empty_route_list() {
    let dir = temp_dir("empty");
    let config = dir.join("mcp.json");
    std::fs::write(&config, "{}").unwrap();
    let output = run(&[
        "tools",
        "--mcp-config",
        config.to_str().unwrap(),
        "--compact",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["mcp"].as_array().unwrap().len(), 0);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn malformed_mcp_config_fails() {
    let dir = temp_dir("bad");
    let config = dir.join("mcp.json");
    std::fs::write(&config, "{not json").unwrap();
    let output = run(&["tools", "--mcp-config", config.to_str().unwrap()]);
    assert!(!output.status.success());
    assert!(!String::from_utf8_lossy(&output.stderr).is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn tools_rejects_unknown_arguments() {
    let output = run(&["tools", "--nope"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unknown tools argument"), "{stderr}");
}
