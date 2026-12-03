//! `trit-host run --policy` 的进程级回归：rm -rf 在 CLI 路径上被 deny，证书落 session 且命令已脱敏。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

fn root(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "trit-policy-cli-{tag}-{}-{nanos}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    path
}

fn write(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
}

fn run(root: &Path, script: &Path, policy: &Path, session: &Path) -> (Option<i32>, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args([
            "run",
            "--task",
            "x",
            "--workspace",
            root.to_str().unwrap(),
            "--script",
            script.to_str().unwrap(),
            "--policy",
            policy.to_str().unwrap(),
            "--session",
            session.to_str().unwrap(),
            "--max-steps",
            "2",
        ])
        .output()
        .unwrap();
    (
        output.status.code(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ),
    )
}

#[test]
fn policy_cli_blocks_rm_rf_and_logs_redacted_certificate() {
    let root = root("rm-rf");
    let script_path = root.join("script.json");
    let policy_path = root.join("policy.json");
    let session_path = root.join("session.jsonl");
    write(
        &script_path,
        r#"[{"tool_calls":[{"call_id":"c1","tool":"bash","read_only":false,"command":"rm -rf /home/user/Doubao"}]},{"completion":{"criteria":[{"id":"m","kind":{"kind":"manual"}}]}}]"#,
    );
    write(
        &policy_path,
        r#"{"schema":"trit.policy/1","rules":[{"id":"rm-rf","trigger":"pre_tool","when":{"op":"all","items":[{"op":"eq","fact":"tool_name","value":"bash"},{"op":"contains","fact":"command","needle":"rm -rf"}]},"on_true":{"kind":"deny","reason":"destructive command"},"on_false":{"kind":"allow"}}]}"#,
    );

    let (code, text) = run(&root, &script_path, &policy_path, &session_path);
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("policy denied"), "{text}");
    assert!(!root.join("home/user/Doubao").exists());

    let session = fs::read_to_string(&session_path).unwrap();
    let decoded: Vec<Value> = session
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let decided = decoded
        .iter()
        .find(|record| record["event"]["type"] == "policy_decided")
        .expect("policy_decided record");
    let certificate = &decided["event"]["certificate"];
    assert_eq!(certificate["decision"]["kind"], "deny");
    let command = certificate["facts"]["command"].as_str().unwrap();
    assert!(command.starts_with("sha256:"), "{command}");
    assert!(!command.contains("rm -rf"), "{command}");

    let _ = fs::remove_dir_all(root);
}
