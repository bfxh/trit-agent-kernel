//! `subagent-fanout` 的进程级回归：嵌套深度传递、环境注入与内存门。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_workspace(tag: &str) -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "trit-fanout-{tag}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时钟应晚于纪元")
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn run_fanout(workspace: &Path, tasks: &Path, extra: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("subagent-fanout")
        .arg("--workspace")
        .arg(workspace)
        .arg("--agents")
        .arg("codex")
        .arg("--tasks")
        .arg(tasks)
        .arg("--workers")
        .arg("1")
        .args(extra)
        // 把 codex 后端换成一个只回写环境变量的 sh，避免依赖真实 CLI。
        .env("TRIT_SUBAGENT_CODEX_PROGRAM", "/bin/sh")
        .env("TRIT_SUBAGENT_CODEX_ARGS", "-c")
        .env("TRIT_SUBAGENT_CODEX_AUTO_ARGS", "")
        .output()
        .expect("启动 subagent-fanout")
}

#[cfg(unix)]
#[test]
fn nested_depth_and_agent_identity_reach_the_child_process() {
    let workspace = temp_workspace("env");
    let probe = workspace.join("probe.txt");
    let prompt = format!(
        "printf '%s|%s|%s' \"$TRIT_SUBAGENT_DEPTH\" \"$TRIT_AGENT_ALIAS\" \"$TRIT_AGENT_TIER\" > {}",
        probe.display()
    );
    let tasks = workspace.join("tasks.json");
    std::fs::write(
        &tasks,
        serde_json::json!([{ "id": "t1", "prompt": prompt, "agent": "codex" }]).to_string(),
    )
    .unwrap();

    let output = run_fanout(
        &workspace,
        &tasks,
        &["--depth", "3", "--min-free-memory-mb", "1"],
    );
    assert!(
        output.status.success(),
        "fanout failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("fanout 必须打印 JSON");
    assert_eq!(report["results"][0]["exit"], 0);
    assert_eq!(report["memory"]["required_bytes"], 1024 * 1024);

    let seen = std::fs::read_to_string(&probe).expect("子进程必须写出探针文件");
    assert_eq!(seen.trim(), "2|t1|strong");
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
#[test]
fn impossible_memory_floor_fails_before_spawning() {
    let workspace = temp_workspace("mem");
    let marker = workspace.join("should-not-exist.txt");
    let prompt = format!("printf spawn > {}", marker.display());
    let tasks = workspace.join("tasks.json");
    std::fs::write(
        &tasks,
        serde_json::json!([{ "id": "t1", "prompt": prompt, "agent": "codex" }]).to_string(),
    )
    .unwrap();

    // 1 GiB 的 1,048,576 倍，远高于任何测试机的可用内存；必须在拉进程前失败。
    let output = run_fanout(&workspace, &tasks, &["--min-free-memory-mb", "1048576"]);
    assert!(!output.status.success(), "内存不足时必须失败关闭");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("字节空闲") || stderr.contains("可用内存未知"),
        "意外的 stderr：{stderr}"
    );
    assert!(!marker.exists(), "子进程不得启动");
}
