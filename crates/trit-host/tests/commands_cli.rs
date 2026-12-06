//! `trit-host commands` 进程级回归：加载、展开与 fail-closed。

mod cli_support;

use std::path::{Path, PathBuf};

use cli_support::{run_subcommand, run_subcommand_args, stderr, stdout, temp_dir, temp_file};

fn run(file: &Path, args: &[&str]) -> std::process::Output {
    run_subcommand("commands", file, args)
}

fn run_dir(dir: &Path, args: &[&str]) -> std::process::Output {
    let mut all = vec!["--dir", dir.to_str().unwrap()];
    all.extend_from_slice(args);
    run_subcommand_args("commands", &all)
}

fn command_file(dir: &Path, name: &str, spec: &str) -> PathBuf {
    let path = dir.join(format!("{name}.json"));
    std::fs::write(&path, spec).unwrap();
    path
}

const CATALOG: &str = r#"[
  {"name":"review","description":"审查一个路径","args":["path"],"prompt":"审查 {1}；范围：{args}"},
  {"name":"clear","args":[],"prompt":"清空上下文"}
]"#;

const REVIEW: &str = r#"{"name":"review","description":"审查一个路径","args":["path"],"prompt":"审查 {1}；范围：{args}"}"#;
const CLEAR: &str = r#"{"name":"clear","args":[],"prompt":"清空上下文"}"#;

#[test]
fn catalog_is_listed_without_input() {
    let file = temp_file("catalog", CATALOG);
    let output = run(&file, &["--json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let report: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(report["commands"].as_array().unwrap().len(), 2);
    assert_eq!(report["commands"][0]["name"], "clear");
    assert_eq!(report["commands"][1]["name"], "review");
}

#[test]
fn input_is_expanded_through_the_prompt_template() {
    let file = temp_file("expand", CATALOG);
    let output = run(
        &file,
        &["--input", concat!("/review ", "src/lib.rs"), "--json"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let report: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(report["prompt"], "审查 src/lib.rs；范围：src/lib.rs");
}

#[test]
fn unknown_commands_and_bad_arity_exit_two() {
    let file = temp_file("bad", CATALOG);

    let unknown = run(&file, &["--input", "/nope"]);
    assert_eq!(unknown.status.code(), Some(2));
    assert!(
        stderr(&unknown).contains("unknown command"),
        "{}",
        stderr(&unknown)
    );

    let arity = run(&file, &["--input", "/review"]);
    assert_eq!(arity.status.code(), Some(2));

    let prefix = run(&file, &["--input", concat!("review ", "src/lib.rs")]);
    assert_eq!(prefix.status.code(), Some(2));
    assert!(
        stderr(&prefix).contains(concat!("must ", "start ", "with")),
        "{}",
        stderr(&prefix)
    );
}

#[test]
fn bad_templates_are_rejected_at_load() {
    let file = temp_file(
        "template",
        r#"[{"name":"bad","args":["path"],"prompt":"看 {2}"}]"#,
    );
    let output = run(&file, &[]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("未知占位符"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn missing_file_and_bad_json_exit_two() {
    let missing = std::env::temp_dir().join(format!(
        "trit-commands-cli-missing-{}-{:?}.json",
        std::process::id(),
        std::thread::current().id()
    ));
    let output = run(&missing, &[]);
    assert_eq!(output.status.code(), Some(2));

    let broken = temp_file("broken", "[{");
    let output = run(&broken, &[]);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("parse"), "{}", stderr(&output));
}

#[test]
fn directory_catalog_is_listed_and_expanded() {
    let dir = temp_dir("dir-catalog");
    command_file(&dir, "review", REVIEW);
    command_file(&dir, "clear", CLEAR);

    let listed = run_dir(&dir, &["--json"]);
    assert!(listed.status.success(), "{}", stderr(&listed));
    let report: serde_json::Value = serde_json::from_str(&stdout(&listed)).unwrap();
    assert_eq!(report["commands"].as_array().unwrap().len(), 2);
    assert_eq!(report["commands"][0]["name"], "clear");
    assert_eq!(report["commands"][1]["name"], "review");
    assert!(report["dir"].is_string(), "目录来源要报 dir 而不是 file");
    assert!(report["file"].is_null());

    let expanded = run_dir(
        &dir,
        &["--input", concat!("/review ", "src/lib.rs"), "--json"],
    );
    assert!(expanded.status.success(), "{}", stderr(&expanded));
    let report: serde_json::Value = serde_json::from_str(&stdout(&expanded)).unwrap();
    assert_eq!(report["prompt"], "审查 src/lib.rs；范围：src/lib.rs");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn directory_skips_subdirectories_and_dot_entries() {
    let dir = temp_dir("dir-skip");
    command_file(&dir, "clear", CLEAR);
    std::fs::create_dir_all(dir.join("nested")).unwrap();
    command_file(&dir.join("nested"), "review", REVIEW);
    command_file(&dir, ".hidden", REVIEW);

    let output = run_dir(&dir, &["--json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let report: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    let names: Vec<&str> = report["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|command| command["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["clear"]);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn directory_fails_closed_on_stray_files_and_name_mismatch() {
    let stray = temp_dir("dir-stray");
    command_file(&stray, "clear", CLEAR);
    std::fs::write(stray.join("notes.txt"), "not a command").unwrap();
    let output = run_dir(&stray, &["--json"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("*.json"), "{}", stderr(&output));
    let _ = std::fs::remove_dir_all(&stray);

    let mismatch = temp_dir("dir-mismatch");
    command_file(&mismatch, "review", CLEAR);
    let output = run_dir(&mismatch, &["--json"]);
    assert_eq!(output.status.code(), Some(2));
    let _ = std::fs::remove_dir_all(&mismatch);

    let broken = temp_dir("dir-broken");
    std::fs::write(broken.join("clear.json"), "{").unwrap();
    let output = run_dir(&broken, &["--json"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("parse"), "{}", stderr(&output));
    let _ = std::fs::remove_dir_all(&broken);
}

#[test]
fn directory_fails_closed_on_empty_and_missing_directories() {
    let empty = temp_dir("dir-empty");
    let output = run_dir(&empty, &["--json"]);
    assert_eq!(output.status.code(), Some(2));
    let _ = std::fs::remove_dir_all(&empty);

    let missing = temp_dir("dir-missing");
    std::fs::remove_dir_all(&missing).unwrap();
    let output = run_dir(&missing, &["--json"]);
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn a_source_is_required_and_file_and_dir_are_exclusive() {
    let none = run_subcommand_args("commands", &["--json"]);
    assert_eq!(none.status.code(), Some(2));

    let dir = temp_dir("dir-exclusive");
    command_file(&dir, "clear", CLEAR);
    let file = temp_file("exclusive", CATALOG);
    let both = run_subcommand_args(
        "commands",
        &[
            "--file",
            file.to_str().unwrap(),
            "--dir",
            dir.to_str().unwrap(),
        ],
    );
    assert_eq!(both.status.code(), Some(2));

    let _ = std::fs::remove_dir_all(&dir);
}
