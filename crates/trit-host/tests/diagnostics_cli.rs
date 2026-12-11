//! `trit-host diagnostics` 的进程级回归：静态报告不创建目录、不遗漏 in_doubt，
//! 会话与投影摘要按传入路径出现。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use trit_host::SessionEvent;
use trit_host::SessionIndex;
use trit_host::session::SessionLog;

/// 构造带完整性摘要的账本内容：schema 2 起每条记录必须带 `digest`。
fn journal_text(lines: &[&str]) -> String {
    lines
        .iter()
        .map(|line| format!("{}\n", trit_host::seal_line(line).unwrap()))
        .collect()
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "trit-diagnostics-{tag}-{}-{nanos}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    path
}

fn diagnostics(workspace: &Path, extra: &[&str]) -> (Option<i32>, serde_json::Value) {
    let mut args = vec!["diagnostics", "--workspace", workspace.to_str().unwrap()];
    args.extend_from_slice(extra);
    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args(&args)
        .output()
        .unwrap();
    (
        output.status.code(),
        serde_json::from_slice(&output.stdout).unwrap_or(serde_json::Value::Null),
    )
}

fn build_session(path: &Path) {
    let mut log = SessionLog::open(path).unwrap();
    for turn in 1..=2 {
        log.append(SessionEvent::TurnStarted {
            task: format!("task-{turn}"),
            objective: "diagnose".into(),
            max_steps: 2,
        })
        .unwrap();
        log.append(SessionEvent::TurnFinished {
            steps: 1,
            complete: true,
            metrics: None,
        })
        .unwrap();
        log.append(SessionEvent::PlanPatched {
            revision: turn as u64,
            task: format!("task-{turn}"),
            operation: "step".into(),
        })
        .unwrap();
    }
}

#[test]
fn fresh_workspace_reports_without_creating_any_directory() {
    let dir = temp_dir("fresh");
    let (code, report) = diagnostics(&dir, &[]);
    assert_eq!(code, Some(0), "{report}");
    assert_eq!(report["journal"]["present"], false);
    assert_eq!(report["journal"]["in_doubt"], 0);
    assert_eq!(report["tools"].as_array().unwrap().len(), 7);
    assert_eq!(report["tool_contract"]["count"], 17);
    assert_eq!(
        report["tool_contract"]["errors"].as_array().unwrap().len(),
        0,
        "{report}"
    );
    let tools = report["tools"].as_array().unwrap();
    let trit = tools
        .iter()
        .find(|tool| tool["name"] == "trit_search")
        .expect("trit_search capability");
    assert!(
        trit["tests"]
            .as_array()
            .unwrap()
            .iter()
            .any(|test| test == "tests/trit_search.rs")
    );
    assert_eq!(trit["bench"], "search_compare");
    assert_eq!(report["search"]["mismatches"], 0);
    assert_eq!(report["search"]["serial_parallel_equal"], true);
    assert!(report["search"]["verdicts_checked"].as_u64().unwrap() > 0);
    assert_eq!(report["kernel"]["session"], 1);
    assert_eq!(report["kernel"]["write_journal"], 2);
    assert_eq!(report["kernel"]["rewind"], 1);
    assert_eq!(
        report["kernel"]["session_index"],
        trit_host::INDEX_SCHEMA as u64
    );
    assert!(report["warnings"].as_array().unwrap().is_empty());
    assert!(
        !dir.join(".agent").exists(),
        "diagnostics must not create .agent/"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn journal_in_doubt_surfaces_as_a_warning() {
    let dir = temp_dir("doubt");
    let journal = dir.join(".agent/write-journal.jsonl");
    fs::create_dir_all(journal.parent().unwrap()).unwrap();
    fs::write(
        &journal,
        journal_text(&[
            "{\"schema\":2,\"seq\":1,\"op_id\":1,\"phase\":\"begin\",\"tool\":\"write_file\",\"at\":1}",
        ]),
    )
    .unwrap();

    let (code, report) = diagnostics(&dir, &[]);
    assert_eq!(code, Some(0), "{report}");
    assert_eq!(report["journal"]["present"], true);
    assert_eq!(report["journal"]["in_doubt"], 1);
    let warnings = report["warnings"].as_array().unwrap();
    assert!(
        warnings
            .iter()
            .any(|warning| warning.as_str().unwrap_or_default().contains("in-doubt")),
        "{warnings:?}"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn session_and_projection_summaries_are_optional() {
    let dir = temp_dir("session");
    let session = dir.join("session.jsonl");
    let db = dir.join("session.index.db");
    build_session(&session);
    SessionIndex::rebuild(&session, &db).unwrap();

    let db_text = db.to_str().unwrap();
    let session_text = session.to_str().unwrap();
    let (code, report) = diagnostics(&dir, &["--session", session_text, "--db", db_text]);
    assert_eq!(code, Some(0), "{report}");
    assert_eq!(report["session"]["turns"], 2);
    assert_eq!(report["session"]["last_seq"], 6);
    assert_eq!(report["projection"]["present"], true);
    assert_eq!(report["projection"]["summary"]["records"], 6);
    assert!(report["warnings"].as_array().unwrap().is_empty());

    fs::remove_file(&db).unwrap();
    let (code, report) = diagnostics(&dir, &["--session", session_text, "--db", db_text]);
    assert_eq!(code, Some(0), "{report}");
    assert_eq!(report["projection"]["present"], false);
    assert!(report["projection"]["summary"].is_null());
    let warnings = report["warnings"].as_array().unwrap();
    assert!(
        warnings
            .iter()
            .any(|warning| warning.as_str().unwrap_or_default().contains("missing")),
        "{warnings:?}"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn optional_extensions_catalog_reports_skill_and_hook_health() {
    let dir = temp_dir("extensions");
    let skills = dir.join("skills");
    fs::create_dir_all(&skills).unwrap();
    fs::write(
        skills.join("SKILL.md"),
        "---\nname: writer\ntriggers: [write]\ntools: [write_file]\n---\nbody\n",
    )
    .unwrap();
    let disabled = skills.join("legacy");
    fs::create_dir_all(&disabled).unwrap();
    fs::write(
        disabled.join("SKILL.md"),
        "---\nname: legacy\ndisabled: true\ndisable_reason: old contract\n---\nbody\n",
    )
    .unwrap();
    let hooks = dir.join("hooks.json");
    fs::write(
        &hooks,
        r#"[
          {"name":"audit","event":"pre_tool","action":"noop"},
          {"name":"lint","event":"post_tool","matcher":"write_*","action":"warn"}
        ]"#,
    )
    .unwrap();

    let (code, report) = diagnostics(
        &dir,
        &[
            "--skills-dir",
            skills.to_str().unwrap(),
            "--hooks",
            hooks.to_str().unwrap(),
        ],
    );
    assert_eq!(code, Some(0), "{report}");
    assert_eq!(report["extensions"]["skills"]["count"], 1);
    assert_eq!(report["extensions"]["skills"]["disabled"], 1);
    assert_eq!(report["extensions"]["skills"]["errors"], 0);
    assert_eq!(report["extensions"]["hooks"]["count"], 2);
    assert_eq!(report["extensions"]["hooks"]["invalidated"], 0);
    assert!(
        report["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning.as_str().unwrap().contains("skills:")),
        "{report}"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn default_report_has_no_live_section() {
    let dir = temp_dir("no-live");
    let (code, report) = diagnostics(&dir, &[]);
    assert_eq!(code, Some(0));
    assert!(
        report.get("live").is_none(),
        "不传 --live-mcp 时报告里不该出现 live 段"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn live_mcp_prints_risk_warning_to_stderr() {
    let dir = temp_dir("live-warning");
    let workspace = dir.to_str().unwrap();
    #[cfg(windows)]
    let (program, script) = ("cmd", "ping -n 3 127.0.0.1 >nul");
    #[cfg(not(windows))]
    let (program, script) = ("sh", "sleep 2");

    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args([
            "diagnostics",
            "--workspace",
            workspace,
            "--live-mcp",
            program,
            "--live-mcp-arg",
            if cfg!(windows) { "/C" } else { "-c" },
            "--live-mcp-arg",
            script,
            "--live-wait-ms",
            "200",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--live-mcp executes"), "{stderr}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn live_mcp_probe_collects_redacted_stderr() {
    let dir = temp_dir("live");
    let workspace = dir.to_str().unwrap();
    let line = format!("leaked {workspace} token=abcdef123456 Bearer sk-live-abcdef123456");
    #[cfg(windows)]
    let (program, script) = (
        // 用 COMSPEC 的绝对路径，避免测试在 MSYS 环境下把 `/c/...` 形式的
        // PATH 交给 Windows `CreateProcess` 后解析不到 `cmd`。
        std::env::var("COMSPEC")
            .ok()
            .filter(|path| std::path::Path::new(path).is_file())
            .unwrap_or_else(|| r"C:\Windows\System32\cmd.exe".to_owned()),
        format!("echo {line} 1>&2 & ping -n 3 127.0.0.1 >nul"),
    );
    #[cfg(not(windows))]
    // 两侧都要是 String：`program.as_str()` 在 &str 上会走到尚未稳定的
    // `str::as_str`（E0658），非 Windows 侧因此在 CI 上编译失败。
    let (program, script) = ("sh".to_owned(), format!("echo {line} >&2; sleep 2"));

    let extra = vec![
        "--live-mcp",
        program.as_str(),
        "--live-mcp-arg",
        if cfg!(windows) { "/C" } else { "-c" },
        "--live-mcp-arg",
        script.as_str(),
        "--live-wait-ms",
        "400",
    ];
    let (code, report) = diagnostics(&dir, &extra);
    assert_eq!(code, Some(0), "diagnostics 必须成功返回 JSON");
    let live = &report["live"];
    assert_eq!(live["launched"], true, "子进程应当被拉起");
    assert_eq!(live["program"], program);
    let lines = live["stderr_lines"]
        .as_array()
        .expect("stderr_lines 必须是数组");
    assert!(!lines.is_empty(), "启动阶段的 stderr 应当被采集");
    let text = lines
        .iter()
        .filter_map(|line| line.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!text.contains(workspace), "工作区路径必须脱敏: {text}");
    assert!(!text.contains("abcdef123456"), "凭据必须脱敏: {text}");
    assert!(!dir.join(".agent").exists(), "诊断不得创建 .agent 目录");
    let _ = fs::remove_dir_all(&dir);
}
