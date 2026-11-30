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
        .stderr(Stdio::piped());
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

type ChildStdout = std::process::ChildStdout;

fn get(addr: SocketAddr, path: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let status = response
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap();
    let body = response.split_once("\r\n\r\n").unwrap().1.to_owned();
    (status, body)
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
