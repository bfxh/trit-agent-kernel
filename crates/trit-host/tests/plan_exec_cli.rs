//! `trit-host plan-exec` 的进程级回归：计划交接、write_roots 执行侧强制与缓存隔离。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn root(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "trit-plan-exec-cli-{tag}-{}-{nanos}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    path
}

/// planner 脚本：一次 `submit_plan`，payload 是完整的 PlanHandoff JSON。
fn planner_script(name: &str, write_roots: &[&str]) -> PathBuf {
    let handoff = serde_json::json!({
        "revision": 1,
        "tasks": [{
            "task": {"id": "a", "duration": 1},
            "requirements": {"cpu": 0, "memory": 0},
            "max_tokens": 100,
        }],
        "capsule": {"entries": [{"key": "goal", "value": "ship"}]},
        "profile": {
            "name": "executor",
            "access": "read_write",
            "write_roots": write_roots,
            "tools": ["write_file"],
            "max_tokens": 100,
        },
    })
    .to_string();
    let body = serde_json::json!([{
        "tool_calls": [{
            "call_id": "p1",
            "tool": "submit_plan",
            "read_only": true,
            "content": handoff,
        }],
    }]);
    let file = std::env::temp_dir().join(format!(
        "trit-plan-exec-planner-{name}-{}.json",
        std::process::id()
    ));
    fs::write(&file, serde_json::to_string(&body).unwrap()).unwrap();
    file
}

/// 空 planner 脚本：不提交计划。
fn empty_planner_script(name: &str) -> PathBuf {
    let file = std::env::temp_dir().join(format!(
        "trit-plan-exec-planner-empty-{name}-{}.json",
        std::process::id()
    ));
    fs::write(&file, "[]").unwrap();
    file
}

/// executor 脚本：写一个文件，再用 diff 声明它。
fn executor_script(name: &str, path: &str) -> PathBuf {
    let body = serde_json::json!([
        {
            "tool_calls": [{
                "call_id": "w1",
                "tool": "write_file",
                "read_only": false,
                "paths": [path],
                "content": "hello",
            }],
        },
        {
            "completion": {
                "criteria": [{
                    "id": "c1",
                    "kind": {
                        "kind": "diff",
                        "paths": [path],
                        "evidence": [{"path": path, "locator": "L1"}],
                    },
                }],
            },
        },
    ]);
    let file = std::env::temp_dir().join(format!(
        "trit-plan-exec-executor-{name}-{}.json",
        std::process::id()
    ));
    fs::write(&file, serde_json::to_string(&body).unwrap()).unwrap();
    file
}

fn plan_exec(
    root: &Path,
    planner: &Path,
    executor: &Path,
    extra: &[&str],
) -> (Option<i32>, String) {
    let mut args = vec![
        "plan-exec",
        "--task",
        "ship it",
        "--workspace",
        root.to_str().unwrap(),
        "--planner-script",
        planner.to_str().unwrap(),
        "--script",
        executor.to_str().unwrap(),
        "--max-plan-steps",
        "2",
        "--max-exec-steps",
        "3",
    ];
    args.extend_from_slice(extra);
    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args(&args)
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
fn plan_exec_writes_only_inside_profile_roots() {
    let root = root("inside");
    let planner = planner_script("inside", &["src"]);
    let executor = executor_script("inside", "src/a.txt");

    let (code, text) = plan_exec(
        &root,
        &planner,
        &executor,
        &["--allow-write", "--write-journal"],
    );
    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains("plan: plan@1#"), "缺少计划引用: {text}");
    assert_eq!(fs::read_to_string(root.join("src/a.txt")).unwrap(), "hello");
    let journal = root.join(".agent/write-journal.jsonl");
    assert!(journal.is_file(), "plan-exec 没有接上 mutation journal");
    assert_eq!(fs::read_to_string(journal).unwrap().lines().count(), 2);

    let _ = fs::remove_dir_all(root);
    let _ = fs::remove_file(planner);
    let _ = fs::remove_file(executor);
}

#[test]
fn plan_exec_rejects_writes_outside_profile_roots() {
    let root = root("outside");
    let planner = planner_script("outside", &["src"]);
    let executor = executor_script("outside", "docs/x.txt");

    // 即便 CLI 给了 --allow-write，计划只授权 src，写 docs 必须被拒并导致不完成。
    let (code, text) = plan_exec(&root, &planner, &executor, &["--allow-write"]);
    assert_eq!(code, Some(1), "越界写不应判完成: {text}");
    assert!(!root.join("docs/x.txt").exists(), "越界文件仍然落盘");

    let _ = fs::remove_dir_all(root);
    let _ = fs::remove_file(planner);
    let _ = fs::remove_file(executor);
}

#[test]
fn plan_exec_fails_before_execution_without_a_plan() {
    let root = root("noplan");
    let planner = empty_planner_script("noplan");
    let executor = executor_script("noplan", "src/a.txt");

    let (code, text) = plan_exec(&root, &planner, &executor, &["--allow-write"]);
    assert_eq!(code, Some(2), "{text}");
    assert!(text.contains("submit_plan"), "{text}");
    assert!(!root.join("src/a.txt").exists(), "执行阶段不应启动");

    let _ = fs::remove_dir_all(root);
    let _ = fs::remove_file(planner);
    let _ = fs::remove_file(executor);
}

#[test]
fn plan_exec_json_reports_plan_and_completion() {
    let root = root("json");
    let planner = planner_script("json", &["src"]);
    let executor = executor_script("json", "src/a.txt");

    let (code, text) = plan_exec(
        &root,
        &planner,
        &executor,
        &["--allow-write", "--output-format", "json"],
    );
    assert_eq!(code, Some(0), "{text}");
    let value: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
    assert!(
        value["plan_ref"].as_str().unwrap().starts_with("plan@1#"),
        "计划引用缺失: {value}"
    );
    assert!(value["complete"].as_bool().unwrap(), "{value}");
    assert_eq!(value["plan"]["profile"]["write_roots"][0], "src");

    let _ = fs::remove_dir_all(root);
    let _ = fs::remove_file(planner);
    let _ = fs::remove_file(executor);
}

fn skill_dir(root: &Path, dir: &str, frontmatter: &str) -> PathBuf {
    let skills = root.join("skills").join(dir);
    fs::create_dir_all(&skills).unwrap();
    fs::write(
        skills.join("SKILL.md"),
        format!("---\n{frontmatter}\n---\n正文。\n"),
    )
    .unwrap();
    root.join("skills")
}

#[test]
fn plan_exec_skill_tool_whitelist_blocks_unlisted_write_but_keeps_plan_control() {
    let root = root("skill-whitelist");
    let skills = skill_dir(
        &root,
        "reader",
        "name: reader\ntriggers: [reader]\ntools: [read_file]",
    );
    let planner = planner_script("skill-whitelist", &["src"]);
    let executor = executor_script("skill-whitelist", "src/a.txt");

    // 计划阶段照常交付：submit_plan 是协议自身的控制工具，不受技能白名单收缩。
    let (code, text) = plan_exec(
        &root,
        &planner,
        &executor,
        &[
            "--allow-write",
            "--skill",
            "reader",
            "--skills-dir",
            skills.to_str().unwrap(),
        ],
    );
    assert!(
        text.contains("plan: plan@1#"),
        "技能把计划阶段拦死了: {text}"
    );
    assert_ne!(code, Some(0), "白名单外的写工具竟被判完成: {text}");
    assert!(!root.join("src/a.txt").exists(), "技能白名单没接到执行侧");

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_file(planner);
    let _ = fs::remove_file(executor);
}

#[test]
fn plan_exec_skill_read_only_blocks_write_even_with_allow_write() {
    let root = root("skill-readonly");
    let skills = skill_dir(
        &root,
        "note",
        "name: note\ntriggers: [note]\ntools: [\"*\"]\nread_only: true",
    );
    let planner = planner_script("skill-readonly", &["src"]);
    let executor = executor_script("skill-readonly", "src/a.txt");

    // 计划授权写、CLI 也给了 --allow-write，技能的 read_only 仍要压过两者。
    let (code, text) = plan_exec(
        &root,
        &planner,
        &executor,
        &[
            "--allow-write",
            "--skill",
            "note",
            "--skills-dir",
            skills.to_str().unwrap(),
        ],
    );
    assert_ne!(code, Some(0), "只读技能下竟判完成: {text}");
    assert!(
        !root.join("src/a.txt").exists(),
        "技能的 read_only 没接到执行侧"
    );

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_file(planner);
    let _ = fs::remove_file(executor);
}

#[test]
fn plan_exec_unknown_skill_fails_before_planner_runs() {
    let root = root("skill-missing");
    let skills = skill_dir(&root, "present", "name: present\ntriggers: [present]");
    let planner = planner_script("skill-missing", &["src"]);
    let executor = executor_script("skill-missing", "src/a.txt");

    let (code, text) = plan_exec(
        &root,
        &planner,
        &executor,
        &[
            "--allow-write",
            "--skill",
            "ghost",
            "--skills-dir",
            skills.to_str().unwrap(),
        ],
    );
    assert_ne!(code, Some(0), "未知技能应失败: {text}");
    assert!(text.contains("ghost"), "错误没点名技能: {text}");
    assert!(!text.contains("plan: plan@1#"), "计划阶段不该启动: {text}");
    assert!(!root.join("src/a.txt").exists(), "技能解析失败仍执行了写入");

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_file(planner);
    let _ = fs::remove_file(executor);
}
