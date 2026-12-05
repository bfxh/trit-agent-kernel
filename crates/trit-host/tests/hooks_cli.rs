//! `trit-host hooks` 进程级回归：加载、求值、deny 退出码与配置期失败关闭。

mod cli_support;

use std::path::Path;

use cli_support::{run_subcommand, stderr, stdout, temp_file};

fn run(file: &Path, args: &[&str]) -> std::process::Output {
    run_subcommand("hooks", file, args)
}

#[test]
fn json_run_allows_with_warnings() {
    let file = temp_file(
        "allow",
        r#"[
          {"name":"audit","event":"pre_tool","action":"noop"},
          {"name":"lint","event":"pre_tool","matcher":"write_*","action":"warn: prefer smaller patches"}
        ]"#,
    );

    let output = run(
        &file,
        &["--event", "pre_tool", "--tool", "write_file", "--json"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let report: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(report["ok"], true);
    assert_eq!(report["event"], "pre_tool");
    assert_eq!(report["tool"], "write_file");
    assert_eq!(report["matched"].as_array().unwrap().len(), 2);
    assert_eq!(report["warnings"][0], "hook lint: prefer smaller patches");
    assert!(report["denial"].is_null());
}

#[test]
fn json_run_denies_and_exits_one() {
    let file = temp_file(
        "deny",
        r#"[
          {"name":"guard","event":"pre_tool","matcher":"write_*","action":"deny: protected path"},
          {"name":"later","event":"pre_tool","action":"warn"}
        ]"#,
    );

    let output = run(
        &file,
        &["--event", "pre_tool", "--tool", "write_file", "--json"],
    );
    assert_eq!(output.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(report["ok"], false);
    assert_eq!(report["matched"].as_array().unwrap().len(), 1);
    assert_eq!(report["matched"][0], "guard");
    assert_eq!(report["denial"]["hook"], "guard");
    assert_eq!(report["denial"]["reason"], "protected path");
}

#[test]
fn unknown_action_fails_before_evaluation() {
    let file = temp_file(
        "unknown",
        r#"[{"name":"shell","event":"pre_tool","action":"shell: rm -rf /"}]"#,
    );

    let output = run(&file, &["--event", "pre_tool", "--tool", "write_file"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("unknown hook action"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn deny_outside_pre_tool_is_rejected() {
    let file = temp_file(
        "late-deny",
        r#"[{"name":"late","event":"post_tool","action":"deny"}]"#,
    );

    let output = run(&file, &["--event", "post_tool", "--tool", "write_file"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("only pre_tool can deny"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn tool_event_requires_tool_name() {
    let file = temp_file("shape", r#"[{"name":"audit","event":"pre_tool"}]"#);

    let output = run(&file, &["--event", "pre_tool"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("requires a tool name"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn turn_event_rejects_a_tool_argument() {
    let file = temp_file("turn-tool", r#"[{"name":"trace","event":"turn_start"}]"#);
    let output = run(&file, &["--event", "turn_start", "--tool", "bash"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("does not take a tool name"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn turn_event_runs_without_a_tool() {
    let file = temp_file(
        "turn-run",
        r#"[{"name":"trace","event":"turn_start","action":"warn: begin"}]"#,
    );
    let output = run(&file, &["--event", "turn-start", "--json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let report: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(report["event"], "turn_start");
    assert_eq!(report["tool"], serde_json::Value::Null);
    assert_eq!(report["matched"][0], "trace");
    assert_eq!(report["warnings"][0], "hook trace: begin");
}

#[test]
fn default_warning_text_is_used_when_the_action_has_no_message() {
    let file = temp_file(
        "default-warn",
        r#"[{"name":"w","event":"pre_tool","action":"warn"}]"#,
    );
    let output = run(&file, &["--event", "pre_tool", "--tool", "bash", "--json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let report: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(report["warnings"][0], "hook w: pre_tool for bash");
}

#[test]
fn empty_hook_file_evaluates_to_nothing() {
    let file = temp_file("empty", "[]");
    let output = run(&file, &["--event", "pre_tool", "--tool", "bash", "--json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let report: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(report["matched"].as_array().unwrap().len(), 0);
    assert!(report["denial"].is_null());
}

#[test]
fn missing_config_file_and_bad_json_fail_with_code_two() {
    let missing = std::env::temp_dir().join(format!(
        "trit-hooks-cli-missing-{}-{:?}.json",
        std::process::id(),
        std::thread::current().id()
    ));
    let output = run(&missing, &["--event", "pre_tool", "--tool", "bash"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("read"), "{}", stderr(&output));

    let broken = temp_file("broken", "[{");
    let output = run(&broken, &["--event", "pre_tool", "--tool", "bash"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("parse"), "{}", stderr(&output));
}

#[test]
fn duplicate_names_and_invalid_globs_reject_the_whole_file() {
    let duplicate = temp_file(
        "duplicate",
        r#"[{"name":"a","event":"pre_tool"},{"name":"a","event":"pre_tool"}]"#,
    );
    let output = run(&duplicate, &["--event", "pre_tool", "--tool", "bash"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("duplicate hook"),
        "{}",
        stderr(&output)
    );

    let bad_glob = temp_file(
        "bad-glob",
        r#"[{"name":"a","event":"pre_tool","matcher":"[unclosed"}]"#,
    );
    let output = run(&bad_glob, &["--event", "pre_tool", "--tool", "bash"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("invalid matcher"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn deny_on_a_turn_event_is_rejected_at_load_time() {
    let file = temp_file(
        "turn-deny",
        r#"[{"name":"late","event":"turn_end","action":"deny"}]"#,
    );
    let output = run(&file, &["--event", "turn_end"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("only pre_tool can deny"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn command_actions_are_rejected_without_the_opt_in_flag() {
    let file = temp_file(
        "command-gate",
        r#"[{"name":"lint","event":"post_tool","action":"run: cargo fmt --check"}]"#,
    );
    let output = run(&file, &["--event", "post_tool", "--tool", "write_file"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("--allow-hook-commands"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn command_actions_run_with_the_opt_in_flag() {
    let file = temp_file(
        "command-ok",
        r#"[{"name":"help","event":"post_tool","action":"run: trit-host --help"}]"#,
    );
    let output = run(
        &file,
        &[
            "--event",
            "post_tool",
            "--tool",
            "write_file",
            "--allow-hook-commands",
            "--json",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let report: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(report["commands"][0]["hook"], "help");
    assert_eq!(report["commands"][0]["argv"][0], "trit-host");
    assert!(report["denial"].is_null());
}

#[test]
fn failing_command_action_denies_pre_tool() {
    let file = temp_file(
        "command-deny",
        r#"[{"name":"guard","event":"pre_tool","action":"run: trit-host-no-such-program-xyz"}]"#,
    );
    let output = run(
        &file,
        &[
            "--event",
            "pre_tool",
            "--tool",
            "write_file",
            "--allow-hook-commands",
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(report["ok"], false);
    assert_eq!(report["denial"]["hook"], "guard");
}
