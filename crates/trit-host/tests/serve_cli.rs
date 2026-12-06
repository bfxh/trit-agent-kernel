//! `trit-host serve` 进程级回归：loopback 启动、单连接退出与状态路由。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

fn temp_root(tag: &str) -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "trit-serve-cli-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn spawn_once(workspace: &Path, extra: &[&str]) -> (Child, BufReader<ChildStdout>, SocketAddr) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_trit-host"));
    command
        .arg("serve")
        .arg("--workspace")
        .arg(workspace)
        .arg("--bind")
        .arg("127.0.0.1:0")
        .arg("--once")
        .args(extra)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    if !extra.contains(&"--token") {
        command.arg("--allow-unauthenticated");
    }
    let mut child = command.spawn().expect("spawn trit-host serve");
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let addr = line
        .trim()
        .strip_prefix("serving: http://")
        .unwrap_or_else(|| panic!("unexpected first line: {line:?}"))
        .parse()
        .unwrap();
    (child, reader, addr)
}

fn spawn_server(workspace: &Path, extra: &[&str]) -> (Child, SocketAddr) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_trit-host"));
    command
        .arg("serve")
        .arg("--workspace")
        .arg(workspace)
        .arg("--bind")
        .arg("127.0.0.1:0")
        .args(extra)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    if !extra.contains(&"--token") {
        command.arg("--allow-unauthenticated");
    }
    let mut child = command.spawn().expect("启动 trit-host serve");
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let addr = line
        .trim()
        .strip_prefix("serving: http://")
        .unwrap_or_else(|| panic!("意外的首行：{line:?}"))
        .parse()
        .unwrap();
    // 继续把剩下的 stdout 读掉。只读首行就把管道关掉的话，服务端打印后面几行
    // 启动信息时会 EPIPE，println! 直接 panic 掉主线程、进程退出，客户端只能
    // 看到「连接重置」——这才是那几个偶发失败的根因。
    std::thread::spawn(move || {
        let mut sink = String::new();
        let _ = reader.read_to_string(&mut sink);
    });
    (child, addr)
}

type ChildStdout = std::process::ChildStdout;

/// 发一次 GET 并读完整响应。
///
/// 服务端每条连接一个线程，探测远端时可能把连接重置（Windows 上是 10054，
/// Linux 上是 104）。对被重置的连接重试几次：本组用例测的是缓存快照的语义，
/// 不是连接的收尾时序。stderr 走 inherit，真出问题能在 CI 日志里看到。
fn get(addr: SocketAddr, path: &str) -> (u16, String) {
    let mut last = None;
    for _ in 0..3 {
        match get_once(addr, path) {
            Ok(response) => return response,
            Err(error) => {
                if !matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                ) {
                    panic!("请求 {path} 失败：{error}");
                }
                last = Some(error);
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
    panic!(
        "请求 {path} 连续被重置：{}",
        last.map(|error| error.to_string()).unwrap_or_default()
    );
}

fn get_once(addr: SocketAddr, path: &str) -> std::io::Result<(u16, String)> {
    let mut stream = TcpStream::connect(addr)?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    if response.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            "服务端没有返回任何字节",
        ));
    }
    let status = response
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap();
    let body = response.split_once("\r\n\r\n").unwrap().1.to_owned();
    Ok((status, body))
}

#[test]
fn serve_once_reports_status_and_exits() {
    let root = temp_root("status");
    let (mut child, _reader, addr) = spawn_once(&root, &["--no-store"]);

    let (status, body) = get(addr, "/v1/session/status");
    assert_eq!(status, 200);
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["ok"], true);
    assert_eq!(value["count"], 0);
    assert_eq!(value["driver"], false);
    assert_eq!(value["store"], false);

    assert!(child.wait().unwrap().success());
}

#[test]
fn non_loopback_bind_fails_closed() {
    let root = temp_root("bind");
    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("serve")
        .arg("--workspace")
        .arg(&root)
        .arg("--bind")
        .arg("0.0.0.0:0")
        .arg("--once")
        .output()
        .expect("spawn trit-host serve");
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("loopback"), "stderr: {stderr}");
}

fn send(
    addr: SocketAddr,
    method: &str,
    path: &str,
    host: &str,
    extra: &[(&str, &str)],
) -> (u16, String, String) {
    let mut stream = TcpStream::connect(addr).unwrap();
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    for (name, value) in extra {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let status = response
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("no status line in {response:?}"));
    let (head, body) = response
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("no header terminator in {response:?}"));
    (status, head.to_owned(), body.to_owned())
}

#[test]
fn health_route_answers_ok() {
    let root = temp_root("health");
    let (mut child, _reader, addr) = spawn_once(&root, &["--no-store"]);
    let (status, _head, body) = send(addr, "GET", "/health", &addr.to_string(), &[]);
    assert_eq!(status, 200);
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["ok"], true);
    assert!(child.wait().unwrap().success());
}

#[test]
fn unknown_route_is_404_with_machine_code() {
    let root = temp_root("unknown");
    let (mut child, _reader, addr) = spawn_once(&root, &["--no-store"]);
    let (status, _head, body) = send(addr, "GET", "/nope", &addr.to_string(), &[]);
    assert_eq!(status, 404);
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["code"], "not_found");
    assert!(child.wait().unwrap().success());
}

#[test]
fn method_mismatch_is_405() {
    let root = temp_root("method");
    let (mut child, _reader, addr) = spawn_once(&root, &["--no-store"]);
    let (status, _head, body) = send(addr, "POST", "/health", &addr.to_string(), &[]);
    assert_eq!(status, 405);
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["code"], "method_not_allowed");
    assert!(child.wait().unwrap().success());
}

#[test]
fn foreign_host_is_forbidden() {
    let root = temp_root("bad-host");
    let (mut child, _reader, addr) = spawn_once(&root, &["--no-store"]);
    let (status, _head, body) = send(addr, "GET", "/health", "evil.example.com", &[]);
    assert_eq!(status, 403);
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["code"], "forbidden");
    assert!(child.wait().unwrap().success());
}

#[test]
fn serve_refuses_to_start_without_a_token_or_explicit_opt_out() {
    let root = temp_root("no-token");
    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("serve")
        .arg("--workspace")
        .arg(&root)
        .arg("--bind")
        .arg("127.0.0.1:0")
        .arg("--once")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("token"), "{stderr}");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn token_is_required_when_configured() {
    let root = temp_root("token-missing");
    let (mut child, _reader, addr) = spawn_once(&root, &["--no-store", "--token", "secret"]);
    let (status, _head, body) = send(addr, "GET", "/health", &addr.to_string(), &[]);
    assert_eq!(status, 401);
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["code"], "unauthorized");
    assert!(child.wait().unwrap().success());
}

#[test]
fn correct_bearer_token_is_accepted() {
    let root = temp_root("token-ok");
    let (mut child, _reader, addr) = spawn_once(&root, &["--no-store", "--token", "secret"]);
    let (status, _head, body) = send(
        addr,
        "GET",
        "/health",
        &addr.to_string(),
        &[("Authorization", "Bearer secret")],
    );
    assert_eq!(status, 200);
    assert!(body.contains("\"ok\""), "{body}");
    assert!(child.wait().unwrap().success());
}

#[test]
fn cross_site_origin_is_forbidden() {
    let root = temp_root("origin-evil");
    let (mut child, _reader, addr) = spawn_once(&root, &["--no-store"]);
    let (status, _head, body) = send(
        addr,
        "GET",
        "/health",
        &addr.to_string(),
        &[("Origin", "https://evil.example.com")],
    );
    assert_eq!(status, 403);
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["code"], "forbidden");
    assert!(child.wait().unwrap().success());
}

#[test]
fn allowlisted_origin_gets_cors_echo() {
    let root = temp_root("origin-ok");
    let (mut child, _reader, addr) =
        spawn_once(&root, &["--no-store", "--origin", "http://localhost:5173"]);
    let (status, head, _body) = send(
        addr,
        "GET",
        "/health",
        &addr.to_string(),
        &[("Origin", "http://localhost:5173")],
    );
    assert_eq!(status, 200);
    let lower = head.to_ascii_lowercase();
    assert!(
        lower.contains("access-control-allow-origin: http://localhost:5173"),
        "{head}"
    );
    assert!(child.wait().unwrap().success());
}

#[test]
fn preflight_answers_204_before_routing() {
    let root = temp_root("preflight");
    let (mut child, _reader, addr) = spawn_once(&root, &["--no-store"]);
    let origin = format!("http://{addr}");
    let (status, head, body) = send(
        addr,
        "OPTIONS",
        "/api/chat",
        &addr.to_string(),
        &[("Origin", origin.as_str())],
    );
    assert_eq!(status, 204);
    let lower = head.to_ascii_lowercase();
    assert!(lower.contains("access-control-allow-methods"), "{head}");
    assert!(lower.contains("get, post, options"), "{head}");
    assert!(body.is_empty(), "{body}");
    assert!(child.wait().unwrap().success());
}

#[test]
fn api_agents_is_explicitly_unconfigured_without_machines() {
    let root = temp_root("agents-unconfigured");
    let (mut child, _reader, addr) = spawn_once(&root, &["--no-store"]);

    let (status, body) = get(addr, "/api/agents");
    assert_eq!(status, 503);
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["code"], "agent_sync_unconfigured");

    assert!(child.wait().unwrap().success());
}

#[test]
fn api_agents_aggregates_configured_machines() {
    let root = temp_root("agents-configured");
    let machines = root.join("machines.json");
    let mut remote = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("remote-echo")
        .arg("--bind")
        .arg("127.0.0.1:0")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("启动 remote-echo");
    let mut reader = BufReader::new(remote.stdout.take().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let value: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    let bind = value["bind"].as_str().unwrap().to_string();
    let fleet = serde_json::json!([{
        "machine_id": 1,
        "kernel_epoch": 5,
        "endpoint": {"url": format!("http://{bind}/run")},
        "max_agents": 10
    }]);
    std::fs::write(&machines, fleet.to_string()).unwrap();

    let run = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("agent-run")
        .arg("--machines")
        .arg(&machines)
        .arg("--count")
        .arg("1")
        .arg("--task")
        .arg("served")
        .arg("--epoch")
        .arg("5")
        .arg("--apply")
        .output()
        .expect("启动 agent-run");
    assert!(
        run.status.success(),
        "agent-run 的 stderr：{}",
        String::from_utf8_lossy(&run.stderr)
    );

    let machines_arg = machines.to_str().unwrap();
    let (mut child, _reader, addr) = spawn_once(&root, &["--no-store", "--machines", machines_arg]);
    let (status, body) = get(addr, "/api/agents");
    let _ = remote.kill();
    let _ = remote.wait();
    assert_eq!(status, 200, "{body}");
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["schema"], "trit.agent-sync.v1");
    assert_eq!(value["total"], 1);
    assert_eq!(value["machines"].as_array().unwrap().len(), 1);
    assert_eq!(value["records"][0]["record"]["task"], "served-0001");
    assert!(child.wait().unwrap().success());
}

#[test]
fn api_agents_cache_survives_short_machine_outage() {
    let root = temp_root("agents-cache");
    let machines = root.join("machines.json");
    let mut remote = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("remote-echo")
        .arg("--bind")
        .arg("127.0.0.1:0")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("启动 remote-echo");
    let mut reader = BufReader::new(remote.stdout.take().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let value: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    let bind = value["bind"].as_str().unwrap().to_string();
    let fleet = serde_json::json!([{
        "machine_id": 1,
        "kernel_epoch": 5,
        "endpoint": {"url": format!("http://{bind}/run")},
        "max_agents": 10
    }]);
    std::fs::write(&machines, fleet.to_string()).unwrap();

    let run = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("agent-run")
        .arg("--machines")
        .arg(&machines)
        .arg("--count")
        .arg("1")
        .arg("--task")
        .arg("cached")
        .arg("--epoch")
        .arg("5")
        .arg("--apply")
        .output()
        .expect("启动 agent-run");
    assert!(
        run.status.success(),
        "agent-run 的 stderr：{}",
        String::from_utf8_lossy(&run.stderr)
    );

    let machines_arg = machines.to_str().unwrap();
    let (mut server, addr) = spawn_server(
        &root,
        &[
            "--no-store",
            "--machines",
            machines_arg,
            "--agent-cache-ms",
            "1000",
        ],
    );
    let (status, body) = get(addr, "/api/agents");
    assert_eq!(status, 200, "{body}");
    let first: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(first["total"], 1);

    let _ = remote.kill();
    let _ = remote.wait();
    let (status, body) = get(addr, "/api/agents");
    assert_eq!(status, 200, "{body}");
    let cached: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(cached["total"], 1, "缓存应返回上一份快照");
    assert_eq!(cached["machines"][0]["ok"], true);

    std::thread::sleep(std::time::Duration::from_millis(1200));
    let (status, body) = get(addr, "/api/agents");
    assert_eq!(status, 200, "{body}");
    let expired: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(expired["machines"][0]["ok"], false, "{body}");
    let _ = server.kill();
    let _ = server.wait();
}
