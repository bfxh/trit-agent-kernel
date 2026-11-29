//! `trit-host skills` 进程级回归：清单、匹配、shadowed / disabled / 解析失败诊断与严格退出。

use std::path::{Path, PathBuf};
use std::process::Command;

fn temp_root(tag: &str) -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "trit-skills-cli-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn write_skill(root: &Path, dir: &str, content: &str) -> PathBuf {
    let dir = root.join(dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("SKILL.md");
    std::fs::write(&path, content).unwrap();
    path
}

fn run(dir: &Path, args: &[&str]) -> (bool, String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("skills")
        .arg("--dir")
        .arg(dir)
        .args(args)
        .output()
        .expect("spawn trit-host skills");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn json_catalog_lists_skills_and_matches() {
    let root = temp_root("json");
    write_skill(
        &root,
        "pdf",
        "---\nname: pdf\ndescription: 处理 PDF\ntriggers:\n  - pdf\n---\nbody\n",
    );
    write_skill(
        &root,
        "notes",
        "---\nname: notes\ntriggers: [notes]\nread_only: true\n---\n",
    );

    let (ok, stdout, stderr) = run(&root, &["--json"]);
    assert!(ok, "{stderr}");
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["count"], 2);
    let names: Vec<_> = report["skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|skill| skill["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["notes", "pdf"]);
    assert_eq!(report["skills"][1]["triggers"][0], "pdf");
    assert_eq!(report["errors"].as_array().unwrap().len(), 0);

    let (ok, stdout, stderr) = run(&root, &["--json", "--match", "pdf 读一下"]);
    assert!(ok, "{stderr}");
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["matches"].as_array().unwrap().len(), 1);
    assert_eq!(report["matches"][0], "pdf");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn text_output_surfaces_shadowed_disabled_and_errors() {
    let root = temp_root("diagnostics");
    write_skill(&root, "a", "---\nname: same\ndescription: first\n---\n");
    write_skill(&root, "b", "---\nname: same\ndescription: second\n---\n");
    write_skill(
        &root,
        "legacy",
        "---\nname: legacy\ndisabled: true\ndisable_reason: 等待新契约\n---\n",
    );
    write_skill(&root, "broken", "# no frontmatter\n");

    let (ok, stdout, stderr) = run(&root, &[]);
    assert!(ok, "{stderr}");
    assert!(stdout.contains("skills: 1"), "{stdout}");
    assert!(stdout.contains("shadowed: 1"), "{stdout}");
    assert!(stdout.contains("disabled: 1"), "{stdout}");
    assert!(stdout.contains("errors: 1"), "{stdout}");
    assert!(stdout.contains("等待新契约"), "{stdout}");
    assert!(stdout.contains("missing frontmatter"), "{stdout}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn strict_exits_non_zero_only_with_diagnostics() {
    let root = temp_root("strict");
    write_skill(&root, "ok", "---\nname: ok\n---\n");
    let (ok, _, stderr) = run(&root, &["--strict"]);
    assert!(ok, "没有诊断时 --strict 应成功: {stderr}");

    write_skill(&root, "broken", "---\nname: broken\n");
    let (ok, _, _) = run(&root, &["--strict"]);
    assert!(!ok, "有解析失败时 --strict 应退出非 0");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn scan_does_not_create_files() {
    let root = temp_root("readonly");
    write_skill(&root, "one", "---\nname: one\n---\n");
    let before: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(run(&root, &["--json"]).0);
    let after: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(before.len(), after.len(), "扫描不应新建文件");
    let _ = std::fs::remove_dir_all(&root);
}
