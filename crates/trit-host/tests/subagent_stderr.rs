//! `subagent_process` 的 stderr sidecar：子进程日志要能在回包里拿到。
//!
//! 夹具靠 `/bin/sh -c` + `printf ... >&2` + `exec` 造一条带 stderr 的子进程命令，
//! Windows 上没有等价写法；被测的捕获路径本身与平台无关，这里只把夹具限定到 unix。
#![cfg(unix)]

use std::path::{Path, PathBuf};

use trit_host::{SubagentProcessConfig, run_subagent_reply};
use trit_orch::{
    AccessMode, CapsuleEntry, ContextCapsule, SubagentIdentity, SubagentProfile, SubagentRequest,
    Task, TaskSpec,
};

fn temp_dir(tag: &str) -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!("trit-subagent-stderr-{tag}-{}", std::process::id()));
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
            "content": "stderr-test"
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

fn request() -> SubagentRequest {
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
            id: "stderr".into(),
            duration: 1,
            priority: 0,
            deps: Vec::new(),
        },
        max_tokens: 1000,
        ..TaskSpec::default()
    };
    let profile = SubagentProfile {
        name: "stderr@remote".into(),
        access: AccessMode::ReadWrite,
        write_roots: vec!["a.txt".into()],
        tools: vec!["write_file".into(), "read_file".into()],
        max_tokens: 1000,
    };
    let mut request = SubagentRequest::new(&spec, capsule, profile);
    request.identity = Some(SubagentIdentity {
        agent_id: "0001000b00000005".into(),
        parent_id: None,
        depth: 1,
        tier: "strong".into(),
    });
    request
}

#[test]
fn captures_child_stderr_prefix() {
    let workspace = temp_dir("ws");
    let scripts = temp_dir("script");
    let bin = env!("CARGO_BIN_EXE_trit-host");
    let command = format!(
        "printf 'warning from child\\n' >&2; exec '{}' subagent-run --workspace '{}' --script '{}'",
        bin,
        workspace.display(),
        script(&scripts).display()
    );
    let config = SubagentProcessConfig::new("/bin/sh")
        .with_args(vec!["-c".into(), command])
        .with_timeout(std::time::Duration::from_secs(30));

    let reply = run_subagent_reply(&config, &request()).expect("reply");
    assert_eq!(reply.stderr.as_deref(), Some("warning from child\n"));
    assert_eq!(
        std::fs::read_to_string(workspace.join("a.txt")).unwrap(),
        "stderr-test"
    );

    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&scripts);
}
