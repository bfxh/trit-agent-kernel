//! `remote-exec`：真实执行端点，用 `subagent-run` 跑写文件任务。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use trit_host::{
    RemoteAgentState, RemotePlanConfig, fetch_remote_agent_snapshot, run_remote_plan,
    run_remote_subagent, run_remote_subagent_reply_scoped,
};
use trit_orch::{
    AccessMode, CancelToken, CapsuleEntry, ContextCapsule, Plan, RemoteEndpoint, RemoteNode,
    SubagentIdentity, SubagentProfile, SubagentRequest, Task, TaskSpec,
};

fn temp_dir(tag: &str) -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!("trit-remote-exec-{tag}-{}", std::process::id()));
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
        },
        "usage": {
            "prompt_tokens": 10,
            "completion_tokens": 2,
            "cache_hit_tokens": 8,
            "cache_miss_tokens": 2,
            "estimated": false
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

struct TestNode {
    base: String,
    child: Child,
}

impl Drop for TestNode {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_exec(workspace: &Path, script: &Path, once: bool) -> TestNode {
    let mut command = Command::new(env!("CARGO_BIN_EXE_trit-host"));
    command
        .arg("remote-exec")
        .arg("--bind")
        .arg("127.0.0.1:0")
        .arg("--workspace")
        .arg(workspace)
        .arg("--script")
        .arg(script)
        .arg("--exec-timeout-secs")
        .arg("10")
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if once {
        command.arg("--once");
    }
    let mut child = command.spawn().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let value: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    TestNode {
        base: format!("http://{}", value["bind"].as_str().unwrap()),
        child,
    }
}

fn spawn_task_exec(root: &Path, script: &Path, once: bool) -> TestNode {
    let mut command = Command::new(env!("CARGO_BIN_EXE_trit-host"));
    command
        .arg("remote-exec")
        .arg("--bind")
        .arg("127.0.0.1:0")
        .arg("--workspace-root")
        .arg(root)
        .arg("--script")
        .arg(script)
        .arg("--exec-timeout-secs")
        .arg("10")
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if once {
        command.arg("--once");
    }
    let mut child = command.spawn().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let value: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    TestNode {
        base: format!("http://{}", value["bind"].as_str().unwrap()),
        child,
    }
}

#[test]
fn remote_exec_isolates_workspace_per_task() {
    let root = temp_dir("root");
    let scripts = temp_dir("scripts-task");
    let base = script(&scripts);
    std::fs::copy(&base, scripts.join("t1.json")).unwrap();
    let node = spawn_task_exec(&root, &scripts.join("{task}.json"), true);
    let endpoint = RemoteEndpoint {
        url: format!("{}/run", node.base),
        auth_token: None,
        timeout_secs: 30,
    };
    let result = run_remote_subagent(&endpoint, &request_for(&task("t1"))).unwrap();
    assert!(result.reusable(), "{:?}", result.status);
    assert_eq!(
        std::fs::read_to_string(root.join("t1").join("a.txt")).unwrap(),
        "hello-remote"
    );

    let mut node = node;
    assert!(node.child.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&scripts);
}

#[test]
fn per_task_workspace_separates_plan_scopes() {
    let root = temp_dir("root-scope");
    let scripts = temp_dir("scripts-scope");
    let base = script(&scripts);
    std::fs::copy(&base, scripts.join("t1.json")).unwrap();
    let mut node = spawn_task_exec(&root, &scripts.join("{task}.json"), false);
    let endpoint = RemoteEndpoint {
        url: format!("{}/run", node.base),
        auth_token: None,
        timeout_secs: 30,
    };
    for scope in ["plan-a", "plan-b"] {
        let reply = run_remote_subagent_reply_scoped(
            &endpoint,
            &request_for(&task("t1")),
            None,
            Some(scope),
        )
        .unwrap();
        assert!(reply.result.reusable(), "{:?}", reply.result.status);
    }
    assert_eq!(
        std::fs::read_to_string(root.join("plan-a").join("t1").join("a.txt")).unwrap(),
        "hello-remote"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("plan-b").join("t1").join("a.txt")).unwrap(),
        "hello-remote"
    );

    node.child.kill().unwrap();
    assert!(node.child.wait().is_ok());
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&scripts);
}

#[test]
fn remote_exec_rejects_unsafe_task_id_in_per_task_mode() {
    let root = temp_dir("root-unsafe");
    let scripts = temp_dir("scripts-unsafe");
    let node = spawn_task_exec(&root, &scripts.join("{task}.json"), true);
    let endpoint = RemoteEndpoint {
        url: format!("{}/run", node.base),
        auth_token: None,
        timeout_secs: 30,
    };
    let result = run_remote_subagent(&endpoint, &request_for(&task("../escape"))).unwrap();
    assert!(
        matches!(result.status, trit_orch::DelegationStatus::Failed { .. }),
        "{:?}",
        result.status
    );

    let mut node = node;
    assert!(node.child.wait().unwrap().success());
    assert!(!root.parent().unwrap().join("escape").exists());
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&scripts);
}

#[test]
fn remote_exec_runs_subagent_and_writes_file() {
    let workspace = temp_dir("ws");
    let scripts = temp_dir("script");
    let node = spawn_exec(&workspace, &script(&scripts), false);
    let endpoint = RemoteEndpoint {
        url: format!("{}/run", node.base),
        auth_token: None,
        timeout_secs: 30,
    };
    let mut request = request_for(&task("a"));
    request.identity = Some(SubagentIdentity {
        agent_id: "0001000b00000009".into(),
        parent_id: None,
        depth: 1,
        tier: "strong".into(),
    });
    let result = run_remote_subagent(&endpoint, &request).unwrap();
    assert!(result.reusable(), "{:?}", result.status);
    assert_eq!(
        std::fs::read_to_string(workspace.join("a.txt")).unwrap(),
        "hello-remote"
    );

    let (status, body) = http_get(&node.base, "/agents/0001000b00000009/workspace");
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let manifest: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(manifest["shared"], true);
    assert!(
        manifest["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| file["path"] == "a.txt")
    );

    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&scripts);
}

#[test]
fn remote_plan_dispatches_to_a_real_executor() {
    let workspace = temp_dir("ws-plan");
    let scripts = temp_dir("script-plan");
    let node = spawn_exec(&workspace, &script(&scripts), false);
    let plan = Plan::new(1, vec![task("a")]).unwrap();
    let report = run_remote_plan(
        &plan,
        vec![RemoteNode::new(
            "exec-node",
            RemoteEndpoint {
                url: format!("{}/run", node.base),
                auth_token: None,
                timeout_secs: 30,
            },
        )],
        RemotePlanConfig::new(1),
        CancelToken::new(),
        request_for,
    )
    .unwrap();

    assert_eq!(report.report.completed, ["a"], "{:?}", report.report);
    assert_eq!(report.node_of("a"), Some("exec-node"));
    assert_eq!(report.attempts_of("a").len(), 1);
    assert_eq!(
        std::fs::read_to_string(workspace.join("a.txt")).unwrap(),
        "hello-remote"
    );

    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&scripts);
}

#[test]
fn remote_exec_registers_identity_and_marks_completed() {
    let root = temp_dir("identity-root");
    let scripts = temp_dir("identity-scripts");
    let base = script(&scripts);
    std::fs::copy(&base, scripts.join("t1.json")).unwrap();
    let node = spawn_task_exec(&root, &scripts.join("{task}.json"), false);
    let endpoint = RemoteEndpoint {
        url: format!("{}/run", node.base),
        auth_token: None,
        timeout_secs: 30,
    };
    let mut request = request_for(&task("t1"));
    request.identity = Some(SubagentIdentity {
        agent_id: "0001000b00000001".into(),
        parent_id: None,
        depth: 1,
        tier: "strong".into(),
    });

    // 真实 subagent-run 执行：写文件 + 差分证据判定，不是 echo。
    let result = run_remote_subagent(&endpoint, &request).unwrap();
    assert!(result.reusable(), "{:?}", result.status);
    assert_eq!(
        std::fs::read_to_string(root.join("0001000b00000001").join("t1").join("a.txt")).unwrap(),
        "hello-remote"
    );

    let snapshot = fetch_remote_agent_snapshot(&endpoint).unwrap();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].agent_id, "0001000b00000001");
    assert_eq!(snapshot[0].state, RemoteAgentState::Completed);
    assert_eq!(snapshot[0].task, "t1");

    let (status, body) = http_get(&node.base, "/agents/0001000b00000001/workspace");
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let manifest: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(manifest["agent_id"], "0001000b00000001");
    assert_eq!(manifest["files"].as_array().unwrap().len(), 1);
    assert_eq!(manifest["files"][0]["path"], "a.txt");
    assert_eq!(manifest["files"][0]["size"], 12);
    assert_eq!(manifest["truncated"], false);

    let (status, head, body) =
        http_get_with_headers(&node.base, "/agents/0001000b00000001/file?path=a.txt", "");
    assert_eq!(status, 200);
    assert_eq!(body, b"hello-remote");
    let etag = head
        .lines()
        .find_map(|line| line.strip_prefix("ETag: "))
        .expect("file response carries an ETag")
        .to_string();
    assert!(head.contains("Accept-Ranges: bytes"), "{head}");
    let (status, head, body) = http_get_with_headers(
        &node.base,
        "/agents/0001000b00000001/file?path=a.txt",
        "Range: bytes=6-\r\n",
    );
    assert_eq!(status, 206);
    assert!(head.contains("Content-Range: bytes 6-11/12"), "{head}");
    assert!(head.contains(&format!("ETag: {etag}")), "{head}");
    assert_eq!(body, b"remote");
    let (status, head, body) = http_get_with_headers(
        &node.base,
        "/agents/0001000b00000001/file?path=a.txt",
        &format!("Range: bytes=6-\r\nIf-Range: {etag}\r\n"),
    );
    assert_eq!(status, 206);
    assert!(head.contains(&format!("ETag: {etag}")), "{head}");
    assert_eq!(body, b"remote");
    let (status, head, body) = http_get_with_headers(
        &node.base,
        "/agents/0001000b00000001/file?path=a.txt",
        "Range: bytes=6-\r\nIf-Range: \"stale\"\r\n",
    );
    assert_eq!(status, 200);
    assert_eq!(body, b"hello-remote");
    assert!(head.contains(&format!("ETag: {etag}")), "{head}");
    let (status, head, body) = http_get_with_headers(
        &node.base,
        "/agents/0001000b00000001/file?path=a.txt",
        "Range: bytes=20-\r\n",
    );
    assert_eq!(status, 416);
    assert!(head.contains("Content-Range: bytes */12"), "{head}");
    assert!(body.is_empty());
    let (status, _, _) = http_get_with_headers(
        &node.base,
        "/agents/0001000b00000001/file?path=a.txt",
        "Range: bytes=0-1,4-5\r\n",
    );
    assert_eq!(status, 400);

    let (status, _) = http_get(&node.base, "/agents/0001000b00000001/file?path=..%2Fa.txt");
    assert_eq!(status, 400);
    let (status, _) = http_get(&node.base, "/agents/0001000b00000002/workspace");
    assert_eq!(status, 404);

    // 目标目录放在测试根下：产物缓存写在目标父目录，根目录收尾时一并清掉。
    let downloaded = root.join("download");
    let download = trit_host::download_remote_agent_workspace(
        &endpoint,
        "0001000b00000001",
        &downloaded,
        1024,
    )
    .unwrap()
    .expect("workspace download");
    assert_eq!(download.total_bytes, 12);
    assert_eq!(download.files.len(), 1);
    assert!(!download.shared);
    assert_eq!(
        std::fs::read_to_string(downloaded.join("a.txt")).unwrap(),
        "hello-remote"
    );
    // 没有工作区的 agent 回 404：结果同步把它当作“没有产物”，不是错误。
    assert!(
        trit_host::download_remote_agent_workspace(
            &endpoint,
            "0001000b00000002",
            &root.join("download-empty"),
            1024,
        )
        .unwrap()
        .is_none()
    );

    let artifacts = root.join("artifacts");
    let pull = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("agent-artifacts")
        .arg("--endpoint")
        .arg(format!("{}/run", node.base))
        .arg("--agent-id")
        .arg("0001000b00000001")
        .arg("--out")
        .arg(&artifacts)
        .output()
        .expect("启动 agent-artifacts");
    assert!(
        pull.status.success(),
        "agent-artifacts 的 stderr：{}",
        String::from_utf8_lossy(&pull.stderr)
    );
    let pull_report: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&pull.stdout)).unwrap();
    assert_eq!(pull_report["total_bytes"], 12);
    assert_eq!(
        std::fs::read_to_string(artifacts.join("0001000b00000001").join("a.txt")).unwrap(),
        "hello-remote"
    );

    drop(node);
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&scripts);
    let _ = std::fs::remove_dir_all(&downloaded);
}

fn http_get(base: &str, path: &str) -> (u16, Vec<u8>) {
    let (status, _, body) = http_get_with_headers(base, path, "");
    (status, body)
}

fn http_get_with_headers(base: &str, path: &str, headers: &str) -> (u16, String, Vec<u8>) {
    let address = base.strip_prefix("http://").unwrap();
    let mut stream = TcpStream::connect(address).unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {address}\r\n{headers}Connection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).unwrap();
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap();
    let head = String::from_utf8_lossy(&response[..split]).to_string();
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap();
    (status, head, response[split + 4..].to_vec())
}
