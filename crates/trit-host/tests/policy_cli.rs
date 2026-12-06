//! `trit-host run` 的能力接线：显式技能（prompt + tools/read_only）与 hooks。
//!
//! 这些用例不依赖真实 provider：scripted 模型只提议一次工具调用，然后耗尽。
//! 断言重点是“工具到底有没有被执行”，而不是进程最终退出码。

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use trit_host::{Proposal, ToolRequest};

fn workspace(tag: &str) -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "trit-policy-cli-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn file(path: &Path, content: &str) -> PathBuf {
    std::fs::write(path, content).unwrap();
    path.to_owned()
}

fn script(workspace: &Path, proposals: Vec<Proposal>) -> PathBuf {
    file(
        &workspace.join("script.json"),
        &serde_json::to_string(&proposals).unwrap(),
    )
}

fn write_proposal() -> Proposal {
    Proposal {
        tool_calls: vec![ToolRequest::write("w1", "write_file", "a.txt", "hello")],
        ..Proposal::default()
    }
}

fn run(workspace: &Path, script: &Path, extra: &[&str]) -> Output {
    run_with_task(workspace, script, "write a file", extra)
}

fn run_with_task(workspace: &Path, script: &Path, task: &str, extra: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_trit-host"));
    command
        .arg("run")
        .arg("--workspace")
        .arg(workspace)
        .arg("--task")
        .arg(task)
        .arg("--provider")
        .arg("scripted")
        .arg("--script")
        .arg(script)
        .arg("--max-steps")
        .arg("2");
    command.args(extra);
    command.output().expect("spawn trit-host run")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn skill_read_only_blocks_write_even_with_allow_write() {
    let root = workspace("skill-readonly");
    file(
        &root.join("SKILL.md"),
        "---\nname: note\ndescription: read only\nread_only: true\n---\n只读技能。\n",
    );
    let script = script(&root, vec![write_proposal()]);

    let output = run(
        &root,
        &script,
        &[
            "--allow-write",
            "--skill",
            "note",
            "--skills-dir",
            root.to_str().unwrap(),
        ],
    );
    assert!(!root.join("a.txt").exists(), "{}", stderr(&output));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn skill_tool_whitelist_blocks_unlisted_tool() {
    let root = workspace("skill-whitelist");
    file(
        &root.join("SKILL.md"),
        "---\nname: reader\ntools: [read_file]\n---\n只能读。\n",
    );
    let script = script(&root, vec![write_proposal()]);

    let output = run(
        &root,
        &script,
        &[
            "--allow-write",
            "--skill",
            "reader",
            "--skills-dir",
            root.to_str().unwrap(),
        ],
    );
    assert!(!root.join("a.txt").exists(), "{}", stderr(&output));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn hooks_deny_blocks_write_in_run() {
    let root = workspace("hooks-deny");
    let hooks = file(
        &root.join("hooks.json"),
        r#"[{"name":"guard","event":"pre_tool","matcher":"write_*","action":"deny: locked"}]"#,
    );
    let script = script(&root, vec![write_proposal()]);

    let output = run(
        &root,
        &script,
        &["--allow-write", "--hooks", hooks.to_str().unwrap()],
    );
    assert!(!root.join("a.txt").exists(), "{}", stderr(&output));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn unknown_skill_fails_before_model_runs() {
    let root = workspace("skill-missing");
    let script = file(&root.join("script.json"), "[]");

    let output = run(
        &root,
        &script,
        &["--skill", "missing", "--skills-dir", root.to_str().unwrap()],
    );
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("not found"), "{}", stderr(&output));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn commands_dir_expands_the_task_and_fails_closed() {
    let root = workspace("commands-dir");
    let dir = root.join("commands");
    std::fs::create_dir_all(&dir).unwrap();
    file(
        &dir.join("review.json"),
        r#"{"name":"review","args":["path"],"prompt":"审查 {1}"}"#,
    );
    let script = script(&root, vec![write_proposal()]);

    let good = run_with_task(
        &root,
        &script,
        concat!("/review ", "src/lib.rs"),
        &["--allow-write", "--commands-dir", dir.to_str().unwrap()],
    );
    let text = stderr(&good);
    assert!(!text.contains("unknown command"), "{text}");
    assert!(!text.contains("expects"), "{text}");
    assert!(
        root.join("a.txt").exists(),
        "命令目录接线不应拦住工具循环：{text}"
    );

    let missing = root.join("no-such-commands");
    let bad = run_with_task(
        &root,
        &script,
        concat!("/review ", "src/lib.rs"),
        &["--commands-dir", missing.to_str().unwrap()],
    );
    assert_eq!(bad.status.code(), Some(2), "{}", stderr(&bad));

    let catalog = file(&root.join("catalog.json"), "[]");
    let both = run_with_task(
        &root,
        &script,
        "plain task",
        &[
            "--commands",
            catalog.to_str().unwrap(),
            "--commands-dir",
            dir.to_str().unwrap(),
        ],
    );
    assert_eq!(both.status.code(), Some(2), "{}", stderr(&both));

    let _ = std::fs::remove_dir_all(&root);
}
