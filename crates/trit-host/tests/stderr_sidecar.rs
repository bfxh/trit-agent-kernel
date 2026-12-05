//! `remote-exec` 的 stderr sidecar：执行完成后能在工作区文件和 artifact 路由里读到。

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;

use trit_host::{RemoteAgentRecord, RemoteAgentState, RemoteServer, RemoteServerConfig};
// 下面这组只被 unix 夹具那条测试用到：它靠 `/bin/sh -c` + `printf ... >&2` + `exec`
// 造带 stderr 的子进程命令，Windows 上没有等价写法。
#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use trit_host::{SubagentProcessConfig, run_remote_subagent};
#[cfg(unix)]
use trit_orch::{
    AccessMode, CapsuleEntry, ContextCapsule, RemoteEndpoint, SubagentIdentity, SubagentProfile,
    SubagentRequest, Task, TaskSpec,
};

fn temp_dir(tag: &str) -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!("trit-stderr-sidecar-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

#[cfg(unix)]
fn script(dir: &Path) -> PathBuf {
    let path = dir.join("proposals.json");
    let proposals = serde_json::json!([{
        "tool_calls": [{
            "call_id": "w1",
            "tool": "write_file",
            "read_only": false,
            "paths": ["a.txt"],
            "content": "sidecar"
        }],
        "completion": {
            "criteria": [{
                "id": "c1",
                "kind": {
                    "kind": "diff",
                    "paths": ["a.txt"],
                    "evidence": [{"path": "a.txt", "locator": "L1"}],
                },
            }],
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

#[cfg(unix)]
fn request(agent_id: &str, task: &str) -> SubagentRequest {
    let capsule = ContextCapsule::inherit(
        vec![CapsuleEntry {
            key: "objective".into(),
            value: "write a.txt".into(),
        }],
        &["objective"],
        64,
    )
    .unwrap();
    let spec = TaskSpec {
        task: Task {
            id: task.into(),
            duration: 1,
            priority: 0,
            deps: Vec::new(),
        },
        max_tokens: 1000,
        ..TaskSpec::default()
    };
    let profile = SubagentProfile {
        name: format!("{task}@remote"),
        access: AccessMode::ReadWrite,
        write_roots: vec!["a.txt".into()],
        tools: vec!["write_file".into(), "read_file".into()],
        max_tokens: 1000,
    };
    let mut request = SubagentRequest::new(&spec, capsule, profile);
    request.identity = Some(SubagentIdentity {
        agent_id: agent_id.into(),
        parent_id: None,
        depth: 1,
        tier: "strong".into(),
    });
    request
}

fn http_get(addr: SocketAddr, path: &str) -> (u16, String) {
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
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_owned())
        .unwrap_or_default();
    (status, body)
}

#[cfg(unix)]
#[test]
fn exec_writes_stderr_sidecar_and_exposes_it() {
    let root = temp_dir("root");
    let scripts = temp_dir("script");
    let agent_id = "0001000b0000000a";
    let task = "stderr-task";
    let workspace = root.join(agent_id).join(task);
    let bin = env!("CARGO_BIN_EXE_trit-host");
    let command = format!(
        "printf 'sidecar warning\\n' >&2; exec '{}' subagent-run --workspace '{}' --script '{}'",
        bin,
        workspace.display(),
        script(&scripts).display()
    );
    let exec = SubagentProcessConfig::new("/bin/sh")
        .with_args(vec!["-c".into(), command])
        .with_timeout(std::time::Duration::from_secs(30));

    let state = root.join("agents.json");
    let mut config = RemoteServerConfig::new("127.0.0.1:0").with_exec(exec);
    config.exec_workspace_root = Some(root.clone());
    config.agent_state_path = Some(state.clone());
    let server = RemoteServer::bind(config).unwrap();
    let addr = server.addr().unwrap();
    let handle = std::thread::spawn(move || server.serve_once());
    let endpoint = RemoteEndpoint {
        url: format!("http://{addr}/run"),
        auth_token: None,
        timeout_secs: 30,
    };
    let reply = run_remote_subagent(&endpoint, &request(agent_id, task)).unwrap();
    assert!(reply.reusable(), "{:?}", reply.status);
    handle.join().unwrap().unwrap();
    assert_eq!(
        std::fs::read_to_string(workspace.join("stderr.log")).unwrap(),
        "sidecar warning\n"
    );

    let mut config =
        RemoteServerConfig::new("127.0.0.1:0").with_exec(SubagentProcessConfig::new("/bin/sh"));
    config.exec_workspace_root = Some(root.clone());
    config.agent_state_path = Some(state.clone());
    let server = RemoteServer::bind(config).unwrap();
    let addr = server.addr().unwrap();
    let handle = std::thread::spawn(move || server.serve_connections(2));
    let (status, body) = http_get(addr, &format!("/agents/{agent_id}/file?path=stderr.log"));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, "sidecar warning\n");
    let (status, body) = http_get(addr, &format!("/agents/{agent_id}/stderr"));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, "sidecar warning\n");
    handle.join().unwrap().unwrap();

    let mut config =
        RemoteServerConfig::new("127.0.0.1:0").with_exec(SubagentProcessConfig::new("/bin/sh"));
    config.exec_workspace_root = Some(root.clone());
    config.agent_state_path = Some(state);
    let server = RemoteServer::bind(config).unwrap();
    let addr = server.addr().unwrap();
    let handle = std::thread::spawn(move || server.serve_once());
    let endpoint = RemoteEndpoint {
        url: format!("http://{addr}/run"),
        auth_token: None,
        timeout_secs: 30,
    };
    let stderr = trit_host::fetch_remote_agent_stderr(&endpoint, agent_id).unwrap();
    assert_eq!(stderr.as_deref(), Some("sidecar warning\n".as_bytes()));
    handle.join().unwrap().unwrap();

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&scripts);
}

#[test]
fn shared_workspace_stderr_endpoint_reports_per_agent_log() {
    let shared = temp_dir("shared");
    let state_dir = temp_dir("shared-state");
    let agent_id = "0001000b0000000b";
    let log_dir = shared.join(".agent-stderr");
    std::fs::create_dir_all(&log_dir).unwrap();
    std::fs::write(log_dir.join(format!("{agent_id}.log")), "shared warning\n").unwrap();
    let state_path = state_dir.join("agents.json");
    let record = RemoteAgentRecord {
        agent_id: agent_id.into(),
        parent_id: None,
        depth: 1,
        tier: "strong".into(),
        task: "shared-task".into(),
        parent_external: false,
        state: RemoteAgentState::Completed,
        finished_seq: 1,
    };
    std::fs::write(&state_path, serde_json::to_vec(&[record]).unwrap()).unwrap();

    let mut config = RemoteServerConfig::new("127.0.0.1:0");
    config.artifact_workspace = Some(shared.clone());
    config.agent_state_path = Some(state_path);
    let server = RemoteServer::bind(config).unwrap();
    let addr = server.addr().unwrap();
    let handle = std::thread::spawn(move || server.serve_once());
    let (status, body) = http_get(addr, &format!("/agents/{agent_id}/stderr"));
    handle.join().unwrap().unwrap();
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, "shared warning\n");

    let _ = std::fs::remove_dir_all(&shared);
    let _ = std::fs::remove_dir_all(&state_dir);
}
