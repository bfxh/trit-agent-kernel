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

/// 组装一次 `subagent-fanout` 调用；codex 后端由调用方用 `TRIT_SUBAGENT_CODEX_*` 换成探针。
fn fanout(workspace: &Path, tasks: &Path, extra: &[&str]) -> std::process::Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_trit-host"));
    cmd.arg("subagent-fanout")
        .arg("--workspace")
        .arg(workspace)
        .arg("--agents")
        .arg("codex")
        .arg("--tasks")
        .arg(tasks)
        .arg("--workers")
        .arg("1")
        .args(extra)
        .env("TRIT_SUBAGENT_CODEX_AUTO_ARGS", "");
    cmd
}

#[cfg(unix)]
#[test]
fn nested_depth_and_agent_identity_reach_the_child_process() {
    use std::os::unix::fs::PermissionsExt;

    let workspace = temp_workspace("env");
    let probe = workspace.join("probe.txt");
    let handed = workspace.join("argv.txt");
    // 探针写成脚本文件，而不是把一行 shell 当任务原文：内核会把任务包进防注入外壳
    // （`prompts::subagent_prompt`），子进程 argv 拿到的是外壳全文，它不是合法 shell 命令。
    let script = workspace.join("probe.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s|%s|%s' \"$TRIT_SUBAGENT_DEPTH\" \"$TRIT_AGENT_ALIAS\" \"$TRIT_AGENT_TIER\" > {}\nprintf '%s' \"$1\" > {}\n",
            probe.display(),
            handed.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let tasks = workspace.join("tasks.json");
    std::fs::write(
        &tasks,
        serde_json::json!([{ "id": "t1", "prompt": "把模块名提取出来", "agent": "codex" }])
            .to_string(),
    )
    .unwrap();

    let output = fanout(
        &workspace,
        &tasks,
        &["--depth", "3", "--min-free-memory-mb", "1"],
    )
    .env("TRIT_SUBAGENT_CODEX_PROGRAM", &script)
    .env("TRIT_SUBAGENT_CODEX_ARGS", "")
    .output()
    .expect("启动 subagent-fanout");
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

    // 外壳必须真的送到子进程：拆掉它，异议块契约与越权拦截会静默失效。
    let prompt = std::fs::read_to_string(&handed).expect("子进程必须写出收到的 prompt");
    assert!(
        prompt.contains("外部 CLI 子智能体"),
        "子进程收到的不是防注入外壳"
    );
    assert!(
        prompt.contains("把模块名提取出来"),
        "任务原文必须原样留在外壳里"
    );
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
    // 探针仍是「一旦被拉起就会写下 marker」的一行 shell：门若失效，marker 就会出现。
    let output = fanout(&workspace, &tasks, &["--min-free-memory-mb", "1048576"])
        .env("TRIT_SUBAGENT_CODEX_PROGRAM", "/bin/sh")
        .env("TRIT_SUBAGENT_CODEX_ARGS", "-c")
        .output()
        .expect("启动 subagent-fanout");
    assert!(!output.status.success(), "内存不足时必须失败关闭");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("字节空闲") || stderr.contains("可用内存未知"),
        "意外的 stderr：{stderr}"
    );
    assert!(!marker.exists(), "子进程不得启动");
}
