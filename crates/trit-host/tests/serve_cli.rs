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
