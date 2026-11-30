//! `remote-exec` 参考服务端的协议级回归：鉴权、有界读、方法/来源校验、幂等键。
//!
//! 这里直接用原始 TCP 发请求，绕过宿主客户端，才能断言状态码与拒绝顺序。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use trit_host::run_remote_subagent;
use trit_orch::{
    AccessMode, CapsuleEntry, ContextCapsule, MAX_FRAME_BYTES, RemoteEndpoint, SubagentProfile,
    SubagentRequest, Task, TaskSpec,
};

fn temp_dir(tag: &str) -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!("trit-remote-proto-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn script(dir: &Path) -> PathBuf {
    let path = dir.join("proposals.json");
    let proposals = serde_json::json!([{
        "tool_calls": [{
            "call_id": "w1",
            "tool": "write_file",
            "read_only": false,
            "paths": ["a.txt"],
            "content": "hello-remote"
        }],
        "completion": {
            "criteria": [{
                "id": "c1",
                "kind": {
                    "kind": "diff",
                    "paths": ["a.txt"],
                    "evidence": [{"path": "a.txt", "locator": "L1"}],
                },
            }]
        }
    }]);
    std::fs::write(&path, proposals.to_string()).unwrap();
    path
}

fn task(id: &str) -> TaskSpec {
    TaskSpec {
        task: Task {
            id: id.into(),
            duration: 1,
            priority: 0,
            deps: Vec::new(),
        },
        max_tokens: 1000,
        ..TaskSpec::default()
    }
}

fn request_for(spec: &TaskSpec) -> SubagentRequest {
    let capsule = ContextCapsule::inherit(
        vec![CapsuleEntry {
            key: "objective".into(),
            value: "write a.txt".into(),
        }],
        &["objective"],
        64,
    )
    .unwrap();
    let profile = SubagentProfile {
        name: format!("{}@remote", spec.task.id),
        access: AccessMode::ReadWrite,
        write_roots: vec!["a.txt".into()],
        tools: vec!["write_file".into(), "read_file".into()],
        max_tokens: 1000,
    };
    SubagentRequest::new(spec, capsule, profile)
}

struct Node {
    host_port: String,
    child: Child,
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_exec(workspace: &Path, script_path: &Path, token: Option<&str>) -> Node {
    spawn_exec_with_args(workspace, script_path, token, &[])
}

fn spawn_exec_with_args(
    workspace: &Path,
    script_path: &Path,
    token: Option<&str>,
    extra: &[&str],
) -> Node {
    let mut command = Command::new(env!("CARGO_BIN_EXE_trit-host"));
    command
        .arg("remote-exec")
        .arg("--bind")
        .arg("127.0.0.1:0")
        .arg("--workspace")
        .arg(workspace)
        .arg("--script")
        .arg(script_path)
        .arg("--exec-timeout-secs")
        .arg("10")
        .args(extra)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(token) = token {
        command.arg("--token").arg(token);
    }
    let mut child = command.spawn().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let value: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    Node {
        host_port: value["bind"].as_str().unwrap().to_owned(),
        child,
    }
}

fn raw(node: &Node, bytes: &[u8]) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(&node.host_port).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    stream.write_all(bytes).unwrap();
    stream.flush().unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).unwrap();
    let head = response
        .split(|byte| *byte == b'\n')
        .next()
        .unwrap_or_default();
    let text = String::from_utf8_lossy(head);
    let code: u16 = text
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let body = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| response[index + 4..].to_vec())
        .unwrap_or_default();
    (code, body)
}

fn request(method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: test\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    let mut bytes = head.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

fn post_frame(node: &Node, headers: &[(&str, &str)], body: &[u8]) -> (u16, Vec<u8>) {
    raw(node, &request("POST", "/run", headers, body))
}

#[test]
fn missing_or_wrong_token_is_401_before_frame_decode() {
    let workspace = temp_dir("auth-ws");
    let scripts = temp_dir("auth-scripts");
    let node = spawn_exec(&workspace, &script(&scripts), Some("secret"));
    let frame = trit_orch::encode_frame(&request_for(&task("a"))).unwrap();

    let (code, body) = post_frame(&node, &[], &frame);
    assert_eq!(code, 401);
    assert!(body.is_empty());
    let (code, _) = post_frame(&node, &[("Authorization", "Bearer wrong")], &frame);
    assert_eq!(code, 401);
    // 帧本身非法也不该改变鉴权优先级：先 401，而不是 400。
    let (code, _) = post_frame(&node, &[("Authorization", "Bearer wrong")], b"bad");
    assert_eq!(code, 401);

    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&scripts);
}

#[test]
fn valid_token_and_frame_executes_and_writes_file() {
    let workspace = temp_dir("ok-ws");
    let scripts = temp_dir("ok-scripts");
    let node = spawn_exec(&workspace, &script(&scripts), Some("secret"));
    let frame = trit_orch::encode_frame(&request_for(&task("a"))).unwrap();

    let (code, body) = post_frame(&node, &[("Authorization", "Bearer secret")], &frame);
    assert_eq!(code, 200, "{body:?}");
    assert_eq!(
        std::fs::read_to_string(workspace.join("a.txt")).unwrap(),
        "hello-remote"
    );
    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&scripts);
}

#[test]
fn health_uses_the_same_bearer_auth() {
    let workspace = temp_dir("health-ws");
    let scripts = temp_dir("health-scripts");
    let node = spawn_exec(&workspace, &script(&scripts), Some("secret"));

    let (code, _) = raw(&node, b"GET /health HTTP/1.1\r\nHost: test\r\n\r\n");
    assert_eq!(code, 401);
    let (code, body) = raw(
        &node,
        b"GET /health HTTP/1.1\r\nHost: test\r\nAuthorization: Bearer secret\r\n\r\n",
    );
    assert_eq!(code, 200);
    assert!(body.is_empty());

    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&scripts);
}

#[test]
fn non_post_methods_are_405() {
    let workspace = temp_dir("method-ws");
    let scripts = temp_dir("method-scripts");
    let node = spawn_exec(&workspace, &script(&scripts), None);
    let (code, body) = raw(&node, b"GET /run HTTP/1.1\r\nHost: test\r\n\r\n");
    assert_eq!(code, 405);
    assert!(body.is_empty());
    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&scripts);
}

#[test]
fn browser_origin_is_forbidden() {
    let workspace = temp_dir("origin-ws");
    let scripts = temp_dir("origin-scripts");
    let node = spawn_exec(&workspace, &script(&scripts), None);
    let frame = trit_orch::encode_frame(&request_for(&task("a"))).unwrap();
    let (code, _) = post_frame(&node, &[("Origin", "http://evil.example")], &frame);
    assert_eq!(code, 403);
    assert!(!workspace.join("a.txt").exists());
    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&scripts);
}

#[test]
fn missing_content_length_is_411() {
    let workspace = temp_dir("length-ws");
    let scripts = temp_dir("length-scripts");
    let node = spawn_exec(&workspace, &script(&scripts), None);
    let (code, _) = raw(&node, b"POST /run HTTP/1.1\r\nHost: test\r\n\r\n");
    assert_eq!(code, 411);
    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&scripts);
}

#[test]
fn declared_oversized_frame_is_413_without_reading_body() {
    let workspace = temp_dir("big-ws");
    let scripts = temp_dir("big-scripts");
    let node = spawn_exec(&workspace, &script(&scripts), None);
    let head = format!(
        "POST /run HTTP/1.1\r\nHost: test\r\nContent-Length: {}\r\n\r\n",
        MAX_FRAME_BYTES + 5
    );
    let (code, body) = raw(&node, head.as_bytes());
    assert_eq!(code, 413);
    assert!(body.is_empty());
    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&scripts);
}

#[test]
fn oversized_header_line_is_431() {
    let workspace = temp_dir("hdr-ws");
    let scripts = temp_dir("hdr-scripts");
    let node = spawn_exec(&workspace, &script(&scripts), None);
    let padding = "a".repeat(9000);
    let head = format!(
        "POST /run HTTP/1.1\r\nHost: test\r\nX-Pad: {padding}\r\nContent-Length: 0\r\n\r\n"
    );
    let (code, body) = raw(&node, head.as_bytes());
    assert_eq!(code, 431);
    assert!(body.is_empty());
    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&scripts);
}

#[test]
fn malformed_frame_body_is_400() {
    let workspace = temp_dir("bad-ws");
    let scripts = temp_dir("bad-scripts");
    let node = spawn_exec(&workspace, &script(&scripts), None);
    let (code, _) = post_frame(&node, &[], b"not a frame");
    assert_eq!(code, 400);
    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&scripts);
}

#[test]
fn idempotency_key_must_match_the_frame() {
    let workspace = temp_dir("idem-ws");
    let scripts = temp_dir("idem-scripts");
    let node = spawn_exec(&workspace, &script(&scripts), None);
    let request = request_for(&task("a"));
    let frame = trit_orch::encode_frame(&request).unwrap();
    let frame_key = format!("{}@{}", request.task, request.epoch);

    let (code, _) = post_frame(&node, &[("X-Trit-Idempotency", "a@999")], &frame);
    assert_eq!(code, 400);
    assert!(!workspace.join("a.txt").exists());

    let (code, _) = post_frame(&node, &[("X-Trit-Idempotency", &frame_key)], &frame);
    assert_eq!(code, 200);
    assert_eq!(
        std::fs::read_to_string(workspace.join("a.txt")).unwrap(),
        "hello-remote"
    );
    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&scripts);
}

#[test]
fn cancel_requires_a_key_and_accepts_zero_body() {
    let workspace = temp_dir("cancel-ws");
    let scripts = temp_dir("cancel-scripts");
    let node = spawn_exec(&workspace, &script(&scripts), None);

    let (code, _) = raw(
        &node,
        b"POST /cancel HTTP/1.1\r\nHost: test\r\nContent-Length: 0\r\n\r\n",
    );
    assert_eq!(code, 400, "cancel without idempotency key must be rejected");

    let (code, body) = raw(
        &node,
        b"POST /cancel HTTP/1.1\r\nHost: test\r\nX-Trit-Idempotency: a@0\r\nContent-Length: 0\r\n\r\n",
    );
    assert_eq!(code, 204);
    assert!(body.is_empty());

    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&scripts);
}

#[test]
fn once_exits_after_a_single_request() {
    let workspace = temp_dir("once-ws");
    let scripts = temp_dir("once-scripts");
    let mut command = Command::new(env!("CARGO_BIN_EXE_trit-host"));
    command
        .arg("remote-exec")
        .arg("--bind")
        .arg("127.0.0.1:0")
        .arg("--workspace")
        .arg(&workspace)
        .arg("--script")
        .arg(script(&scripts))
        .arg("--once")
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let value: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    let node = Node {
        host_port: value["bind"].as_str().unwrap().to_owned(),
        child,
    };
    let frame = trit_orch::encode_frame(&request_for(&task("a"))).unwrap();
    let (code, _) = post_frame(&node, &[], &frame);
    assert_eq!(code, 200);

    let mut node = node;
    assert!(node.child.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&scripts);
}

#[test]
fn message_header_case_is_irrelevant_for_bearer_auth() {
    let workspace = temp_dir("case-ws");
    let scripts = temp_dir("case-scripts");
    let node = spawn_exec(&workspace, &script(&scripts), Some("secret"));
    let frame = trit_orch::encode_frame(&request_for(&task("a"))).unwrap();
    let (code, _) = post_frame(&node, &[("authorization", "bearer secret")], &frame);
    assert_eq!(code, 401, "scheme and case must be exact, not fuzzy");
    let (code, _) = post_frame(&node, &[("authorization", "Bearer secret")], &frame);
    assert_eq!(code, 200);
    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&scripts);
}

#[test]
fn malformed_request_line_is_400() {
    let workspace = temp_dir("line-ws");
    let scripts = temp_dir("line-scripts");
    let node = spawn_exec(&workspace, &script(&scripts), None);
    let (code, _) = raw(&node, b"BAD\r\n\r\n");
    assert_eq!(code, 400);
    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&scripts);
}

#[test]
fn too_many_headers_is_431() {
    let workspace = temp_dir("count-ws");
    let scripts = temp_dir("count-scripts");
    let node = spawn_exec(&workspace, &script(&scripts), None);
    let mut head = String::from("POST /run HTTP/1.1\r\nHost: test\r\n");
    for index in 0..65 {
        head.push_str(&format!("X-Pad-{index}: v\r\n"));
    }
    head.push_str("Content-Length: 0\r\n\r\n");
    let (code, _) = raw(&node, head.as_bytes());
    assert_eq!(code, 431);
    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&scripts);
}

#[test]
fn stalled_body_hits_the_read_timeout_with_408() {
    let workspace = temp_dir("slow-ws");
    let scripts = temp_dir("slow-scripts");
    let node = spawn_exec_with_args(
        &workspace,
        &script(&scripts),
        None,
        &["--request-read-timeout-ms", "300"],
    );
    // 声明 10 字节却一个字节都不发，服务端必须按“读超时”而不是“半包”处理。
    let (code, body) = raw(
        &node,
        b"POST /run HTTP/1.1\r\nHost: test\r\nContent-Length: 10\r\n\r\n",
    );
    assert_eq!(code, 408, "{body:?}");
    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&scripts);
}

#[test]
fn client_can_target_a_token_protected_node() {
    let workspace = temp_dir("client-ws");
    let scripts = temp_dir("client-scripts");
    let node = spawn_exec(&workspace, &script(&scripts), Some("secret"));
    let endpoint = RemoteEndpoint {
        url: format!("http://{}/run", node.host_port),
        auth_token: Some("secret".into()),
        timeout_secs: 30,
    };
    let result = run_remote_subagent(&endpoint, &request_for(&task("a"))).unwrap();
    assert!(result.reusable(), "{:?}", result.status);
    assert_eq!(
        std::fs::read_to_string(workspace.join("a.txt")).unwrap(),
        "hello-remote"
    );
    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&scripts);
}
