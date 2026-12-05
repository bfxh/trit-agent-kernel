//! 多技能选择：触发词自动匹配、依赖展开、工具并集与循环失败关闭。

use std::path::{Path, PathBuf};

use trit_host::{discover_skills, plan_skills};

fn temp_root(tag: &str) -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "trit-skills-plan-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn write_skill(root: &Path, dir: &str, frontmatter: &str, body: &str) {
    let path = root.join(dir);
    std::fs::create_dir_all(&path).unwrap();
    std::fs::write(
        path.join("SKILL.md"),
        format!("---\n{frontmatter}\n---\n{body}\n"),
    )
    .unwrap();
}

#[test]
fn explicit_skills_expand_dependencies_and_union_tools() {
    let root = temp_root("deps");
    write_skill(
        &root,
        "base",
        "name: base\ntriggers: [base]\ntools: [read_file]\nread_only: true",
        "base prompt",
    );
    write_skill(
        &root,
        "coder",
        "name: coder\ntriggers: [coder]\ntools: [write_file, read_file]\ndepends: [base]",
        "coder prompt",
    );
    let scan = discover_skills(&root);
    let plan = plan_skills(&scan, &["coder".to_owned()], "anything").unwrap();
    assert_eq!(
        plan.skills
            .iter()
            .map(|skill| skill.spec.name.as_str())
            .collect::<Vec<_>>(),
        vec!["base", "coder"]
    );
    assert_eq!(plan.tools, vec!["read_file", "write_file"]);
    assert!(!plan.unrestricted, "显式工具名单不是通配");
    assert!(!plan.read_only, "a writable skill must downgrade the plan");
    assert!(plan.prompt_suffix().contains("base prompt"));
    assert!(plan.prompt_suffix().contains("coder prompt"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn automatic_selection_matches_multiple_triggers_longest_first() {
    let root = temp_root("auto");
    write_skill(
        &root,
        "lint",
        "name: lint\ntriggers: [rust]\ntools: [read_file]\nread_only: true",
        "lint prompt",
    );
    write_skill(
        &root,
        "unsafe",
        "name: unsafe-audit\ntriggers: [rust unsafe]\ntools: [search_code]\nread_only: true",
        "unsafe prompt",
    );
    let scan = discover_skills(&root);
    let plan = plan_skills(&scan, &[], "rust unsafe audit").unwrap();
    assert_eq!(plan.skills.len(), 2);
    assert_eq!(plan.skills[0].spec.name, "unsafe-audit");
    assert!(plan.read_only);
    assert_eq!(plan.tools, vec!["read_file", "search_code"]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn missing_tools_declaration_fails_closed_and_star_opts_in() {
    let root = temp_root("no-tools");
    write_skill(
        &root,
        "silent",
        "name: silent\ntriggers: [silent]",
        "silent prompt",
    );
    let scan = discover_skills(&root);
    let error = plan_skills(&scan, &["silent".to_owned()], "x").unwrap_err();
    assert!(
        error.contains("declares no tools"),
        "缺 tools 必须失败关闭，实际：{error}"
    );

    let root2 = temp_root("star");
    write_skill(
        &root2,
        "wide",
        "name: wide\ntriggers: [wide]\ntools: [\"*\"]",
        "wide prompt",
    );
    let scan = discover_skills(&root2);
    let plan = plan_skills(&scan, &["wide".to_owned()], "x").unwrap();
    assert!(
        plan.tools.is_empty(),
        "`tools: [\"*\"]` 才表示放开全部工具，实际：{:?}",
        plan.tools
    );
    assert!(
        plan.unrestricted,
        "空 tools 必须能区分「技能要了完整工具面」与「没有加载技能」"
    );
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&root2);
}

#[test]
fn cycles_and_missing_dependencies_fail_closed() {
    let root = temp_root("cycles");
    write_skill(
        &root,
        "a",
        "name: a\ntriggers: [a]\ndepends: [b]",
        "a prompt",
    );
    write_skill(
        &root,
        "b",
        "name: b\ntriggers: [b]\ndepends: [a]",
        "b prompt",
    );
    let scan = discover_skills(&root);
    let error = plan_skills(&scan, &["a".to_owned()], "x").unwrap_err();
    assert!(error.contains("cycle"), "{error}");

    let root2 = temp_root("missing");
    write_skill(
        &root2,
        "a",
        "name: a\ntriggers: [a]\ndepends: [ghost]",
        "a prompt",
    );
    let scan = discover_skills(&root2);
    let error = plan_skills(&scan, &["a".to_owned()], "x").unwrap_err();
    assert!(error.contains("ghost"), "{error}");
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&root2);
}
