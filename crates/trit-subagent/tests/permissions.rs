//! 独立 `trit-subagent` 必须执行 profile 的工具白名单与 write_roots。
//!
//! 这两条是宿主 `subagent-run` 已有的权限矩阵；独立二进制如果只设置
//! `allow_write`，就会成为绕过 claim 的旁路。测试用真实进程 + 真实帧，
//! 不只看内存里的权限字段。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use trit_host::{Proposal, ToolRequest};
use trit_orch::{
    AccessMode, ContextCapsule, DelegationStatus, SubagentProfile, SubagentRequest,
    SubagentResponse, decode_frame, encode_frame,
};

fn temp(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "trit-subagent-perm-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn run(
    profile: SubagentProfile,
    root: &Path,
    proposals: Vec<Proposal>,
) -> (bool, Option<SubagentResponse>) {
    let script = root.join("proposals.json");
    std::fs::write(&script, serde_json::to_string(&proposals).unwrap()).unwrap();
    let request = SubagentRequest {
        task: "t1".into(),
        epoch: 0,
        capsule: ContextCapsule::default(),
        profile,
        identity: None,
    };
    let frame = encode_frame(&request).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_trit-subagent"))
        .args([
            "--workspace",
            root.to_str().unwrap(),
            "--script",
            script.to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&frame).unwrap();
    let output = child.wait_with_output().unwrap();
    let mut bytes = output.stdout;
    let response = decode_frame::<SubagentResponse>(&mut bytes).ok().flatten();
    (output.status.success(), response)
}

fn profile(access: AccessMode, roots: &[&str], tools: &[&str]) -> SubagentProfile {
    SubagentProfile {
        name: "worker".into(),
        access,
        write_roots: roots.iter().map(|root| (*root).to_owned()).collect(),
        tools: tools.iter().map(|tool| (*tool).to_owned()).collect(),
        max_tokens: 1_000,
    }
}

#[test]
fn write_outside_profile_roots_is_refused() {
    let root = temp("escape");
    std::fs::create_dir_all(root.join("src")).unwrap();
    let proposals = vec![Proposal {
        tool_calls: vec![ToolRequest::write(
            "w1",
            "write_file",
            "../escape.txt",
            "escaped",
        )],
        ..Proposal::default()
    }];
    let (success, response) = run(
        profile(AccessMode::ReadWrite, &["src"], &["write_file"]),
        &root,
        proposals,
    );
    let escaped = root.parent().unwrap().join("escape.txt");
    assert!(!escaped.exists(), "write escaped profile write_roots");
    assert!(
        !success || response.is_none_or(|response| response.status != DelegationStatus::Completed),
        "escaped write must not be reported as completed"
    );
    let _ = std::fs::remove_file(escaped);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn tool_outside_profile_whitelist_is_refused() {
    let root = temp("whitelist");
    std::fs::create_dir_all(root.join("src")).unwrap();
    let proposals = vec![Proposal {
        tool_calls: vec![ToolRequest::write(
            "w1",
            "write_file",
            "src/ok.txt",
            "should-not-exist",
        )],
        ..Proposal::default()
    }];
    let (success, response) = run(
        profile(AccessMode::ReadWrite, &["src"], &["read_file"]),
        &root,
        proposals,
    );
    assert!(
        !root.join("src/ok.txt").exists(),
        "tool outside the whitelist wrote a file"
    );
    assert!(
        !success || response.is_none_or(|response| response.status != DelegationStatus::Completed),
        "whitelisted-out tool call must not be reported as completed"
    );
    let _ = std::fs::remove_dir_all(root);
}
