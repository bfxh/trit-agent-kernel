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

fn events() -> serde_json::Value {
    serde_json::json!([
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
    ])
}

fn write_json(path: &Path, value: &serde_json::Value) -> PathBuf {
    std::fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
    path.to_owned()
}

fn write_events(path: &Path) -> PathBuf {
    write_json(path, &events())
}

fn run_with_steps(workspace: &Path, extra: &[&str], max_steps: usize) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_trit-host"));
    command
        .arg("run")
        .arg("--workspace")
        .arg(workspace)
        .arg("--task")
        .arg("replay a wire turn")
        .arg("--max-steps")
        .arg(max_steps.to_string());
    command.args(extra);
    command.output().expect("spawn trit-host run")
}

fn run(workspace: &Path, extra: &[&str]) -> Output {
    run_with_steps(workspace, extra, 2)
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

#[test]
fn wire_provider_reads_jsonl_and_fixture_wrapped_events() {
    let root = workspace("formats");

    let jsonl = root.join("events.jsonl");
    let lines = events()
        .as_array()
        .unwrap()
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&jsonl, format!("# recorded\n{lines}\n")).unwrap();
    let output = run(
        &root,
        &[
            "--provider",
            "reasonix-wire",
            "--wire",
            jsonl.to_str().unwrap(),
            "--allow-write",
        ],
    );
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "hello"
    );

    let fixture = root.join("events-fixture.json");
    let wrapped = serde_json::Value::Array(
        events()
            .as_array()
            .unwrap()
            .iter()
            .map(|payload| {
                serde_json::json!({
                    "version": 1,
                    "source": "wire-cli-test",
                    "name": "turn",
                    "payload": payload,
                })
            })
            .collect(),
    );
    write_json(&fixture, &wrapped);
    let output = run(
        &root,
        &[
            "--provider",
            "reasonix-wire",
            "--wire",
            fixture.to_str().unwrap(),
            "--allow-write",
        ],
    );
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "hello"
    );
}

#[test]
fn wire_provider_without_allow_write_blocks_write() {
    let root = workspace("no-write");
    let wire = write_events(&root.join("events.json"));
    let output = run(
        &root,
        &[
            "--provider",
            "reasonix-wire",
            "--wire",
            wire.to_str().unwrap(),
        ],
    );
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(!root.join("a.txt").exists(), "{}", stderr(&output));
}

#[test]
fn wire_hooks_deny_and_skill_read_only_block_write() {
    let root = workspace("hooks-skill");
    let wire = write_events(&root.join("events.json"));
    let hooks = write_json(
        &root.join("hooks.json"),
        &serde_json::json!([
            {"name":"guard","event":"pre_tool","matcher":"write_*","action":"deny: locked"}
        ]),
    );
    let output = run(
        &root,
        &[
            "--provider",
            "reasonix-wire",
            "--wire",
            wire.to_str().unwrap(),
            "--allow-write",
            "--hooks",
            hooks.to_str().unwrap(),
        ],
    );
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(!root.join("a.txt").exists());

    std::fs::write(
        root.join("SKILL.md"),
        "---\nname: note\ndescription: read only\nread_only: true\n---\n只读技能。\n",
    )
    .unwrap();
    let output = run(
        &root,
        &[
            "--provider",
            "reasonix-wire",
            "--wire",
            wire.to_str().unwrap(),
            "--allow-write",
            "--skill",
            "note",
            "--skills-dir",
            root.to_str().unwrap(),
        ],
    );
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(!root.join("a.txt").exists());
}

#[test]
fn wire_skill_tool_whitelist_blocks_unlisted_write() {
    let root = workspace("skill-whitelist");
    let wire = write_events(&root.join("events.json"));
    std::fs::write(
        root.join("SKILL.md"),
        "---\nname: reader\ntools: [read_file]\n---\n只能读。\n",
    )
    .unwrap();
    let output = run(
        &root,
        &[
            "--provider",
            "reasonix-wire",
            "--wire",
            wire.to_str().unwrap(),
            "--allow-write",
            "--skill",
            "reader",
            "--skills-dir",
            root.to_str().unwrap(),
        ],
    );
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(!root.join("a.txt").exists());
}

#[test]
fn wire_malformed_json_and_bad_version_fail_before_model() {
    let root = workspace("bad-input");
    let malformed = root.join("malformed.json");
    std::fs::write(&malformed, "[{\"kind\":\"text\"").unwrap();
    let output = run(
        &root,
        &[
            "--provider",
            "reasonix-wire",
            "--wire",
            malformed.to_str().unwrap(),
        ],
    );
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("parse wire events"),
        "{}",
        stderr(&output)
    );

    let bad_version = root.join("bad-version.json");
    write_json(
        &bad_version,
        &serde_json::json!({"version":99,"payload":{"kind":"text","seq":1}}),
    );
    let output = run(
        &root,
        &[
            "--provider",
            "reasonix-wire",
            "--wire",
            bad_version.to_str().unwrap(),
        ],
    );
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("version"), "{}", stderr(&output));
}

#[test]
fn wire_unknown_tool_fails_before_execution() {
    let root = workspace("unknown-tool");
    let wire = write_json(
        &root.join("events.json"),
        &serde_json::json!([
            {"kind":"turn_started","seq":1},
            {
                "kind":"tool_dispatch",
                "seq":2,
                "tool":{"id":"bad-1","name":"remote_shell","args":"{\"command\":\"id\"}"}
            },
            {"kind":"turn_done","seq":3,"outcome":"success"}
        ]),
    );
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
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("unknown tool"),
        "{}",
        stderr(&output)
    );
    assert!(!root.join("a.txt").exists());
}

#[test]
fn wire_multi_step_executes_each_dispatched_write() {
    let root = workspace("multi-step");
    let wire = write_json(
        &root.join("events.json"),
        &serde_json::json!([
            {"kind":"turn_started","seq":1},
            {"kind":"text","seq":2,"text":"first"},
            {
                "kind":"tool_dispatch",
                "seq":3,
                "tool":{"id":"w1","name":"write_file","args":"{\"path\":\"a.txt\",\"content\":\"one\"}"}
            },
            {"kind":"tool_result","seq":4,"tool":{"id":"w1","name":"write_file","args":"{}","output":"ok"}},
            {"kind":"text","seq":5,"text":"second"},
            {
                "kind":"tool_dispatch",
                "seq":6,
                "tool":{"id":"w2","name":"write_file","args":"{\"path\":\"b.txt\",\"content\":\"two\"}"}
            },
            {"kind":"tool_result","seq":7,"tool":{"id":"w2","name":"write_file","args":"{}","output":"ok"}},
            {"kind":"turn_done","seq":8,"outcome":"success"}
        ]),
    );
    let output = run_with_steps(
        &root,
        &[
            "--provider",
            "reasonix-wire",
            "--wire",
            wire.to_str().unwrap(),
            "--allow-write",
        ],
        3,
    );
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "one");
    assert_eq!(std::fs::read_to_string(root.join("b.txt")).unwrap(), "two");
}

#[test]
fn wire_max_steps_limits_execution() {
    let root = workspace("max-steps");
    let wire = write_json(
        &root.join("events.json"),
        &serde_json::json!([
            {"kind":"turn_started","seq":1},
            {
                "kind":"tool_dispatch",
                "seq":2,
                "tool":{"id":"w1","name":"write_file","args":"{\"path\":\"a.txt\",\"content\":\"one\"}"}
            },
            {"kind":"tool_result","seq":3,"tool":{"id":"w1","name":"write_file","args":"{}","output":"ok"}},
            {
                "kind":"tool_dispatch",
                "seq":4,
                "tool":{"id":"w2","name":"write_file","args":"{\"path\":\"b.txt\",\"content\":\"two\"}"}
            },
            {"kind":"tool_result","seq":5,"tool":{"id":"w2","name":"write_file","args":"{}","output":"ok"}},
            {
                "kind":"tool_dispatch",
                "seq":6,
                "tool":{"id":"w3","name":"write_file","args":"{\"path\":\"c.txt\",\"content\":\"three\"}"}
            },
            {"kind":"turn_done","seq":7,"outcome":"success"}
        ]),
    );
    let output = run_with_steps(
        &root,
        &[
            "--provider",
            "reasonix-wire",
            "--wire",
            wire.to_str().unwrap(),
            "--allow-write",
        ],
        2,
    );
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "one");
    assert_eq!(std::fs::read_to_string(root.join("b.txt")).unwrap(), "two");
    assert!(!root.join("c.txt").exists());
}

#[test]
fn wire_complete_subtask_reaches_host_judgment() {
    let root = workspace("completion");
    let wire = write_json(
        &root.join("events.json"),
        &serde_json::json!([
            {"kind":"turn_started","seq":1},
            {"kind":"text","seq":2,"text":"claiming"},
            {
                "kind":"tool_dispatch",
                "seq":3,
                "tool":{
                    "id":"claim-1",
                    "name":"complete_subtask",
                    "args":"{\"criteria\":[{\"id\":\"c1\",\"kind\":\"manual\"}]}"
                }
            },
            {"kind":"turn_done","seq":4,"outcome":"success"}
        ]),
    );
    let output = run_with_steps(
        &root,
        &[
            "--provider",
            "reasonix-wire",
            "--wire",
            wire.to_str().unwrap(),
        ],
        1,
    );
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("未完成"),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
}
