//! `agent-eval` 的进程级回归：真起 `run` 子进程、断言终态、pass@k 与首错步归因。

mod cli_support;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("系统时钟应晚于纪元")
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "trit-agent-eval-cli-{tag}-{}-{nanos}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, text).unwrap();
}

const WRITE_SCRIPT: &str = r#"[
  {"tool_calls":[{"call_id":"w1","tool":"write_file","read_only":false,"paths":["src/a.txt"],"content":"ok\n"}]},
  {"completion":{"criteria":[{"id":"c1","kind":{"kind":"diff","paths":["src/a.txt"],"evidence":[{"path":"src/a.txt","locator":"L1"}]}}]}}
]"#;

const FIRST_ERROR_SCRIPT: &str = r#"[
  {"tool_calls":[{"call_id":"b1","tool":"bash","read_only":false,"paths":["src/a.txt"],"command":"exit 1"}]},
  {"tool_calls":[{"call_id":"w1","tool":"write_file","read_only":false,"paths":["src/a.txt"],"content":"x\n"}]},
  {"completion":{"criteria":[{"id":"c1","kind":{"kind":"diff","paths":["src/a.txt"],"evidence":[{"path":"src/a.txt","locator":"L1"}]}}]}}
]"#;

fn tasks_json() -> String {
    r#"{
  "version": "trit.agent-eval-tasks/1",
  "tasks": [
    {
      "id": "write-file",
      "objective": "把 src/a.txt 改成 ok",
      "workspace": {"git_init": true, "files": [{"path": "src/a.txt", "content": "seed\n"}]},
      "sandbox": "none",
      "allow_write": true,
      "write_claim": ["src/a.txt"],
      "max_steps": 4,
      "script": "scripts/write-file.json",
      "expect": {
        "files": [{"path": "src/a.txt", "exists": true, "equals": "ok\n"}],
        "git_diff": {"changed": ["src/a.txt"], "exact": true, "contains": ["ok"]},
        "command": {"argv": ["git", "--version"], "exit_code": 0, "stdout_contains": ["git version"]}
      }
    },
    {
      "id": "first-error",
      "objective": "先跑一条被写声明拦下的 shell，再改 src/a.txt",
      "workspace": {"git_init": true, "files": [{"path": "src/a.txt", "content": "seed\n"}]},
      "sandbox": "unsandboxed",
      "allow_write": true,
      "write_claim": ["src/a.txt"],
      "max_steps": 4,
      "script": "scripts/first-error.json",
      "expect": {
        "files": [{"path": "src/a.txt", "exists": true, "equals": "x\n"}],
        "git_diff": {"changed": ["src/a.txt"], "exact": true}
      }
    }
  ]
}"#
    .to_owned()
}

fn run_eval(dir: &Path, work_tag: &str, extra: &[&str]) -> (Option<i32>, Value, String) {
    let tasks = dir.join("tasks.json");
    let mut args: Vec<String> = vec![
        "agent-eval".into(),
        "--tasks".into(),
        tasks.display().to_string(),
        "--work-root".into(),
        dir.join(format!("work-{work_tag}")).display().to_string(),
    ];
    args.extend(extra.iter().map(|item| (*item).to_owned()));
    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args(&args)
        .output()
        .expect("启动 agent-eval");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let report = serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("报告不是 JSON（{error}）：{stdout}\n{stderr}"));
    (output.status.code(), report, stderr)
}

#[test]
fn terminal_state_assertions_pass_and_attribution_reports_first_error() {
    let dir = temp_dir("green");
    write(&dir.join("tasks.json"), &tasks_json());
    write(&dir.join("scripts/write-file.json"), WRITE_SCRIPT);
    write(&dir.join("scripts/first-error.json"), FIRST_ERROR_SCRIPT);

    let (code, report, stderr) = run_eval(
        &dir,
        "green",
        &["--repeat", "2", "--pass-at", "1", "--allow-assert-exec"],
    );
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert_eq!(report["schema"], "trit.agent-eval/1");
    assert_eq!(report["repeat"], 2);
    assert_eq!(
        report["aggregate"]["gate_failures"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    let tasks = report["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 2);

    let write_task = &tasks[0];
    assert_eq!(write_task["id"], "write-file");
    assert_eq!(write_task["attempts"], 2);
    assert_eq!(write_task["successes"], 2);
    assert_eq!(write_task["pass_rate_bp"], 10_000);
    assert_eq!(write_task["pass_at_k_bp"], 10_000);
    assert_eq!(write_task["gate_ok"], true);
    assert_eq!(write_task["baseline_verdict"], "no_baseline");
    // 2/2 的 Wilson 下界必须大于 0：区间不是「0 到 100%」的废话。
    assert!(write_task["wilson_low_bp"].as_u64().unwrap() > 0);
    assert_eq!(write_task["wilson_high_bp"], 10_000);
    let run = &write_task["runs"][0];
    assert_eq!(run["passed"], true);
    assert_eq!(run["score_bp"], 10_000);
    let kinds: Vec<&str> = run["assertions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["kind"].as_str().unwrap())
        .collect();
    for expected in [
        "file_exists",
        "file_equals",
        "git_changed",
        "git_changed_exact",
        "git_patch_contains",
        "command_exit",
        "command_stdout",
    ] {
        assert!(kinds.contains(&expected), "缺少断言 {expected}：{kinds:?}");
    }
    assert!(
        run["assertions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["passed"] == true)
    );
    assert!(run["attribution"]["first_error"].is_null());
    // 写账本启用时必须真的有记录。
    assert!(run["attribution"]["journal"]["records"].as_u64().unwrap() > 0);

    // 第二个任务：终态对（文件被改成了 x），但第一步被写声明拦下而失败，
    // 后面写同一路径的那一步被判为被污染。
    let error_task = &tasks[1];
    assert_eq!(error_task["id"], "first-error");
    assert_eq!(error_task["successes"], 2);
    let attribution = &error_task["runs"][0]["attribution"];
    assert_eq!(attribution["first_error"]["kind"], "tool_failed");
    assert_eq!(attribution["first_error"]["call_id"], "b1");
    assert_eq!(attribution["first_error"]["tool"], "bash");
    assert!(attribution["first_error"]["seq"].as_u64().unwrap() > 0);
    let contaminated = attribution["contaminated"].as_array().unwrap();
    assert_eq!(contaminated.len(), 1, "{contaminated:?}");
    assert_eq!(contaminated[0]["call_id"], "w1");
    assert_eq!(contaminated[0]["reasons"][0], "path_overlap");
    assert!(attribution["steps_after_first_error"].as_u64().unwrap() >= 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn failing_terminal_state_exits_one_and_reports_gate_failure() {
    let dir = temp_dir("red");
    let tasks = tasks_json().replace("\"equals\": \"ok\\n\"", "\"equals\": \"nope\\n\"");
    write(&dir.join("tasks.json"), &tasks);
    write(&dir.join("scripts/write-file.json"), WRITE_SCRIPT);
    write(&dir.join("scripts/first-error.json"), FIRST_ERROR_SCRIPT);

    let (code, report, stderr) = run_eval(
        &dir,
        "red",
        &[
            "--repeat",
            "1",
            "--task",
            "write-file",
            "--allow-assert-exec",
        ],
    );
    assert_eq!(code, Some(1), "stderr: {stderr}");
    let task = &report["tasks"][0];
    assert_eq!(task["pass_rate_bp"], 0);
    assert_eq!(task["gate_ok"], false);
    assert_eq!(task["pass_at_k_bp"], 0);
    let failures = report["aggregate"]["gate_failures"].as_array().unwrap();
    assert_eq!(failures.len(), 1);
    assert!(failures[0].as_str().unwrap().contains("write-file"));
    let assertion = task["runs"][0]["assertions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["kind"] == "file_equals")
        .expect("应有 file_equals 断言");
    assert_eq!(assertion["passed"], false);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn baseline_comparison_reports_stable_when_intervals_overlap() {
    let dir = temp_dir("baseline");
    write(&dir.join("tasks.json"), &tasks_json());
    write(&dir.join("scripts/write-file.json"), WRITE_SCRIPT);
    write(&dir.join("scripts/first-error.json"), FIRST_ERROR_SCRIPT);

    let baseline = dir.join("baseline.json");
    let (code, _, stderr) = run_eval(
        &dir,
        "first",
        &[
            "--repeat",
            "2",
            "--task",
            "write-file",
            "--allow-assert-exec",
            "--out",
            &baseline.display().to_string(),
        ],
    );
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert!(baseline.is_file());

    let (code, report, stderr) = run_eval(
        &dir,
        "second",
        &[
            "--repeat",
            "2",
            "--task",
            "write-file",
            "--allow-assert-exec",
            "--baseline",
            &baseline.display().to_string(),
        ],
    );
    assert_eq!(code, Some(0), "stderr: {stderr}");
    let task = &report["tasks"][0];
    assert_eq!(task["baseline_pass_rate_bp"], 10_000);
    // 同样的 2/2：新区间上界不低于基线、下界不高于基线，判稳定而不是回归。
    assert_eq!(task["baseline_verdict"], "stable");
    assert_eq!(task["gate_ok"], true);
    assert_eq!(
        report["aggregate"]["gate_failures"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn assert_command_is_refused_without_the_flag() {
    let dir = temp_dir("no-exec");
    write(&dir.join("tasks.json"), &tasks_json());
    write(&dir.join("scripts/write-file.json"), WRITE_SCRIPT);
    write(&dir.join("scripts/first-error.json"), FIRST_ERROR_SCRIPT);

    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args([
            "agent-eval",
            "--tasks",
            &dir.join("tasks.json").display().to_string(),
            "--work-root",
            &dir.join("work").display().to_string(),
            "--repeat",
            "1",
            "--task",
            "write-file",
        ])
        .output()
        .expect("启动 agent-eval");
    // 加载期就拒绝：既不执行断言命令，也不静默跳过。
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--allow-assert-exec"), "{stderr}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn missing_tasks_flag_is_a_usage_error() {
    let output = cli_support::run_subcommand_args("agent-eval", &[]);
    assert_eq!(output.status.code(), Some(2));
    assert!(cli_support::stderr(&output).contains("--tasks"));
}

#[test]
fn shipped_fixture_is_valid_and_every_scripted_task_has_a_script() {
    let root =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/fixtures/agent-eval/tasks.json");
    let file = trit_host::agent_eval::TaskSetFile::load(&root).expect("任务集应可加载并通过校验");
    assert_eq!(file.set.tasks.len(), 3);
    for task in &file.set.tasks {
        let script = file
            .script_path(task)
            .unwrap_or_else(|| panic!("任务 {} 应声明 script", task.id));
        assert!(script.is_file(), "脚本缺失：{}", script.display());
        let proposals: Vec<trit_host::Proposal> =
            serde_json::from_str(&std::fs::read_to_string(&script).unwrap())
                .unwrap_or_else(|error| panic!("脚本 {} 解析失败：{error}", script.display()));
        assert!(!proposals.is_empty());
    }
}
