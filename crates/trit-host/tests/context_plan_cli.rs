//! `trit-host context-plan` 进程级回归：确定性规划、拒绝时退出码 1、输入非法退出码 2。

mod cli_support;

use cli_support::{run_subcommand, stderr, stdout, temp_file};

/// 三条 400 字符的 assistant 中段 + 首末 user；总估算约 347 tokens。
fn transcript() -> String {
    let messages = vec![
        serde_json::json!({ "role": "system", "content": "system prompt" }),
        serde_json::json!({ "role": "user", "content": "first user" }),
        serde_json::json!({ "role": "assistant", "content": "a".repeat(400) }),
        serde_json::json!({ "role": "assistant", "content": "b".repeat(400) }),
        serde_json::json!({ "role": "assistant", "content": "c".repeat(400) }),
        serde_json::json!({ "role": "user", "content": "last user" }),
    ];
    serde_json::json!({ "messages": messages }).to_string()
}

fn plan(file: &std::path::Path, args: &[&str]) -> std::process::Output {
    run_subcommand("context-plan", file, args)
}

#[test]
fn small_transcript_is_a_noop() {
    let file = temp_file("noop", &transcript());
    let output = plan(&file, &["--json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let report: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(report["status"], "noop");
    assert_eq!(report["schema"], "context-window/1");
    assert_eq!(report["dropped"].as_array().unwrap().len(), 0);
}

#[test]
fn pressure_compacts_and_records_every_drop() {
    let file = temp_file("compact", &transcript());
    let output = plan(
        &file,
        &[
            "--window",
            "400",
            "--auto-compact-at",
            "300",
            "--target",
            "220",
            "--json",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let report: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(report["status"], "compacted");
    let dropped = report["dropped"].as_array().unwrap();
    assert!(!dropped.is_empty());
    assert!(dropped.iter().all(|entry| entry["reason"].is_string()));
    assert_eq!(report["transcript_sha256"].as_str().unwrap().len(), 64);
    // 锚点不许丢：system 与首/末 user 必须还在发送序列里。
    let roles: Vec<&str> = report["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["role"].as_str().unwrap())
        .collect();
    assert!(roles.contains(&"system"));
    assert_eq!(roles.last(), Some(&"user"));
}

#[test]
fn summary_language_flag_switches_digest_locale() {
    let file = temp_file("language", &transcript());
    let compact = [
        "--window",
        "400",
        "--auto-compact-at",
        "300",
        "--target",
        "220",
        "--json",
    ];
    let digest = |extra: &[&str]| {
        let mut args = compact.to_vec();
        args.extend_from_slice(extra);
        let output = plan(&file, &args);
        assert!(output.status.success(), "{}", stderr(&output));
        let report: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
        report["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["kind"] == "compressed_summary")
            .map(|message| message["content"].as_str().unwrap().to_owned())
            .expect("compressed summary")
    };

    // 默认档是「总结中文」，不传参数也不会突然转英文。
    assert!(digest(&[]).contains("[上下文已压缩]"));
    assert!(digest(&["--summary-language", "all-en"]).contains("[context-compressed]"));
    let all_zh = digest(&["--summary-language", "全部中文"]);
    assert!(all_zh.contains("[上下文已压缩]"));
    assert!(all_zh.contains("助手:"));
}

#[test]
fn anchors_above_target_refuse_with_exit_one() {
    let file = temp_file("refuse", &transcript());
    let output = plan(
        &file,
        &[
            "--window",
            "400",
            "--auto-compact-at",
            "300",
            "--target",
            "5",
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let report: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(report["status"], "refused");
    assert!(
        report["error"].as_str().unwrap().contains("拒绝"),
        "{}",
        report["error"]
    );
}

#[test]
fn invalid_transcript_exits_two() {
    let file = temp_file(
        "bad",
        r#"{"messages":[{"role":"system","content":"no user here"}]}"#,
    );
    let output = plan(&file, &["--json"]);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(stderr(&output).contains("user message"));
}

#[test]
fn bad_config_exits_two() {
    let file = temp_file("badcfg", &transcript());
    let output = plan(
        &file,
        &[
            "--window",
            "400",
            "--auto-compact-at",
            "300",
            "--target",
            "350",
        ],
    );
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(stderr(&output).contains("target_tokens"));
}

#[test]
fn missing_file_exits_two() {
    let output = run_subcommand(
        "context-plan",
        std::path::Path::new("no-such-transcript.json"),
        &["--json"],
    );
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
}
