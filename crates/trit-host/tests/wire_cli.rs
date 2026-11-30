//! `trit-host run --provider reasonix-wire` 的进程级接线。
//!
//! 事件流里的 `tool_dispatch` 必须真的进入工具循环；录制的 `tool_result`
//! 只用于切步，不能替代宿主执行。

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn workspace(tag: &str) -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "trit-wire-cli-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn write_events(path: &Path) -> PathBuf {
    let events = serde_json::json!([
        {"kind": "turn_started", "seq": 1},
        {"kind": "text", "seq": 2, "text": "writing a.txt"},
        {
            "kind": "tool_dispatch",
            "seq": 3,
            "tool": {
                "id": "wire-call-1",
                "name": "write_file",
                "args": "{\"path\":\"a.txt\",\"content\":\"hello\"}",
                "readOnly": false
            }
        },
        {
            "kind": "tool_result",
            "seq": 4,
            "tool": {
                "id": "wire-call-1",
                "name": "write_file",
                "args": "{}",
                "output": "recorded output must not be replayed"
            }
        },
        {"kind": "turn_done", "seq": 5, "outcome": "success"}
    ]);
    std::fs::write(path, serde_json::to_string_pretty(&events).unwrap()).unwrap();
    path.to_owned()
}

fn run(workspace: &Path, extra: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_trit-host"));
    command
        .arg("run")
        .arg("--workspace")
        .arg(workspace)
        .arg("--task")
        .arg("replay a wire turn")
        .arg("--max-steps")
        .arg("2");
    command.args(extra);
    command.output().expect("spawn trit-host run")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn wire_provider_executes_dispatched_tool_and_ignores_recorded_output() {
    let root = workspace("exec");
    let wire = write_events(&root.join("events.json"));
    let output = run(
        &root,
        &[
            "--provider",
            "reasonix-wire",
            "--wire",
            wire.to_str().unwrap(),
            "--allow-write",
        ],
    );
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(stderr(&output).contains("exhausted"), "{}", stderr(&output));
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "hello",
        "host must re-execute tool_dispatch, not replay tool_result"
    );
}

#[test]
fn reasonix_wire_requires_wire_path() {
    let root = workspace("missing-wire");
    let output = run(&root, &["--provider", "reasonix-wire"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("requires --wire"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn wire_path_is_rejected_with_other_providers() {
    let root = workspace("wrong-provider");
    let wire = write_events(&root.join("events.json"));
    let script = root.join("script.json");
    std::fs::write(&script, "[]").unwrap();
    let output = run(
        &root,
        &[
            "--provider",
            "scripted",
            "--script",
            script.to_str().unwrap(),
            "--wire",
            wire.to_str().unwrap(),
        ],
    );
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("--wire requires --provider reasonix-wire"),
        "{}",
        stderr(&output)
    );
}
