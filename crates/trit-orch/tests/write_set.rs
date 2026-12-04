//! 计划层的写集合：可并发任务不能写同一路径，有依赖先后的任务可以。

use trit_orch::{Dependency, Error, Plan, Task, TaskSpec, Ternary};

fn spec(id: &str, writes: &[&str], deps: Vec<Dependency>) -> TaskSpec {
    TaskSpec {
        task: Task {
            id: id.into(),
            priority: 0,
            duration: 1,
            deps,
        },
        writes: writes.iter().map(|path| path.to_string()).collect(),
        ..TaskSpec::default()
    }
}

fn after(task: &str) -> Dependency {
    Dependency {
        task: task.into(),
        required: Ternary::True,
    }
}

fn spec_in(id: &str, workspace: &str, writes: &[&str], deps: Vec<Dependency>) -> TaskSpec {
    let mut spec = spec(id, writes, deps);
    spec.workspace = workspace.into();
    spec
}

#[test]
fn concurrent_tasks_writing_the_same_path_are_rejected() {
    let error = Plan::new(
        1,
        vec![
            spec("a", &["src/lib.rs"], vec![]),
            spec("b", &["src/lib.rs"], vec![]),
        ],
    )
    .unwrap_err();
    assert!(
        matches!(
            error,
            Error::WriteConflict { ref path, ref first, ref second }
                if path == "src/lib.rs" && first == "a" && second == "b"
        ),
        "{error}"
    );
}

#[test]
fn concurrent_tasks_writing_a_directory_and_its_child_are_rejected() {
    let error = Plan::new(
        1,
        vec![
            spec("a", &["out"], vec![]),
            spec("b", &["out/file.txt"], vec![]),
        ],
    )
    .unwrap_err();
    assert!(
        matches!(
            error,
            Error::WriteConflict { ref path, ref first, ref second }
                if path == "out/file.txt" && first == "a" && second == "b"
        ),
        "{error}"
    );
}

#[test]
fn concurrent_tasks_writing_a_child_before_the_directory_are_rejected() {
    let error = Plan::new(
        1,
        vec![
            spec("a", &["out/file.txt"], vec![]),
            spec("b", &["out"], vec![]),
        ],
    )
    .unwrap_err();
    assert!(
        matches!(error, Error::WriteConflict { ref path, .. } if path == "out/file.txt"),
        "{error}"
    );
}

#[test]
fn path_prefix_without_a_component_boundary_is_not_a_conflict() {
    let plan = Plan::new(
        1,
        vec![
            spec("a", &["out"], vec![]),
            spec("b", &["out2/file.txt"], vec![]),
        ],
    )
    .unwrap();
    assert_eq!(plan.task("b").unwrap().writes, vec!["out2/file.txt"]);
}

#[test]
fn concurrent_tasks_writing_sibling_paths_are_allowed() {
    let plan = Plan::new(
        1,
        vec![
            spec("a", &["out/a.txt"], vec![]),
            spec("b", &["out/b.txt"], vec![]),
        ],
    )
    .unwrap();
    assert_eq!(plan.task("a").unwrap().writes, vec!["out/a.txt"]);
    assert_eq!(plan.task("b").unwrap().writes, vec!["out/b.txt"]);
}

#[test]
fn dependent_tasks_may_write_overlapping_scopes() {
    let plan = Plan::new(
        1,
        vec![
            spec("a", &["out"], vec![]),
            spec("b", &["out/file.txt"], vec![after("a")]),
        ],
    )
    .unwrap();
    assert_eq!(plan.task("a").unwrap().writes, vec!["out"]);
    assert_eq!(plan.task("b").unwrap().writes, vec!["out/file.txt"]);
}

#[test]
fn concurrent_tasks_in_different_workspaces_may_write_the_same_path() {
    let plan = Plan::new(
        1,
        vec![
            spec_in("a", "left", &["src/lib.rs"], vec![]),
            spec_in("b", "right", &["src/lib.rs"], vec![]),
        ],
    )
    .unwrap();
    assert_eq!(plan.task("a").unwrap().writes, vec!["src/lib.rs"]);
    assert_eq!(plan.task("b").unwrap().writes, vec!["src/lib.rs"]);
}

#[test]
fn different_workspaces_may_write_overlapping_subtrees() {
    let plan = Plan::new(
        1,
        vec![
            spec_in("a", "left", &["out"], vec![]),
            spec_in("b", "right", &["out/file.txt"], vec![]),
        ],
    )
    .unwrap();
    assert_eq!(plan.task("a").unwrap().workspace, "left");
    assert_eq!(plan.task("b").unwrap().workspace, "right");
}

#[test]
fn same_path_in_the_same_non_default_workspace_still_conflicts() {
    let error = Plan::new(
        1,
        vec![
            spec_in("a", "repo", &["src/lib.rs"], vec![]),
            spec_in("b", "repo", &["src/lib.rs"], vec![]),
        ],
    )
    .unwrap_err();
    assert!(
        matches!(
            error,
            Error::WriteConflict { ref path, ref first, ref second }
                if path == "src/lib.rs" && first == "a" && second == "b"
        ),
        "{error}"
    );
}

#[test]
fn workspace_labels_are_trimmed_and_empty_falls_back_to_default() {
    let plan = Plan::new(
        1,
        vec![
            spec_in("a", "  left  ", &["out/a.txt"], vec![]),
            spec_in("b", "", &["out/b.txt"], vec![]),
        ],
    )
    .unwrap();
    assert_eq!(plan.task("a").unwrap().workspace, "left");
    assert_eq!(plan.task("b").unwrap().workspace, "default");
}

#[test]
fn optional_dependency_does_not_order_writes() {
    let optional = Dependency {
        task: "a".into(),
        required: Ternary::False,
    };
    let error = Plan::new(
        1,
        vec![
            spec("a", &["src/lib.rs"], vec![]),
            spec("b", &["src/lib.rs"], vec![optional]),
        ],
    )
    .unwrap_err();
    assert!(
        matches!(error, Error::WriteConflict { ref path, .. } if path == "src/lib.rs"),
        "{error}"
    );
}

#[test]
fn dependent_tasks_may_write_the_same_path() {
    let plan = Plan::new(
        1,
        vec![
            spec("a", &["src/lib.rs"], vec![]),
            spec("b", &["src/lib.rs"], vec![after("a")]),
        ],
    )
    .unwrap();
    assert_eq!(plan.task("a").unwrap().writes, vec!["src/lib.rs"]);
    assert_eq!(plan.task("b").unwrap().writes, vec!["src/lib.rs"]);
}

#[test]
fn transitive_dependencies_also_order_writes() {
    let plan = Plan::new(
        1,
        vec![
            spec("a", &["src/lib.rs"], vec![]),
            spec("b", &[], vec![after("a")]),
            spec("c", &["src/lib.rs"], vec![after("b")]),
        ],
    )
    .unwrap();
    assert_eq!(plan.task("c").unwrap().writes, vec!["src/lib.rs"]);
}

#[test]
fn write_paths_are_normalized_and_deduplicated() {
    let plan = Plan::new(
        1,
        vec![spec(
            "a",
            &["./src\\lib.rs", "src/lib.rs", "src//lib.rs"],
            vec![],
        )],
    )
    .unwrap();
    assert_eq!(plan.task("a").unwrap().writes, vec!["src/lib.rs"]);
}

#[test]
fn workspace_wide_write_is_explicit_and_conflicts_with_any_writer() {
    let mut a = spec("a", &[], vec![]);
    a.allow_workspace_writes = true;
    let b = spec("b", &["src/lib.rs"], vec![]);
    let error = Plan::new(1, vec![a, b]).unwrap_err();
    assert!(
        matches!(error, Error::WriteConflict { ref path, .. } if path == "src/lib.rs"),
        "{error}"
    );

    let mut a = spec("a", &[], vec![]);
    a.allow_workspace_writes = true;
    let mut b = spec("b", &[], vec![]);
    b.allow_workspace_writes = true;
    let error = Plan::new(1, vec![a, b]).unwrap_err();
    assert!(
        matches!(error, Error::WriteConflict { ref path, .. } if path == "."),
        "{error}"
    );
}

#[test]
fn empty_write_set_alone_is_read_only_and_not_a_conflict() {
    let a = spec("a", &[], vec![]);
    let b = spec("b", &[], vec![]);
    let plan = Plan::new(1, vec![a, b]).unwrap();
    assert!(plan.task("a").unwrap().writes.is_empty());
    assert!(plan.task("b").unwrap().writes.is_empty());
}

#[test]
fn escaped_or_absolute_write_paths_are_rejected() {
    for bad in ["", "   ", "../secret", "/etc/passwd", "\\root", "C:\\x"] {
        let error = Plan::new(1, vec![spec("a", &[bad], vec![])]).unwrap_err();
        assert!(
            matches!(error, Error::InvalidWritePath { .. }),
            "{bad:?}: {error}"
        );
    }
}

#[test]
fn glob_write_paths_are_rejected_at_plan_level() {
    for bad in [
        "*",
        "**",
        "src/*.rs",
        "src/**/*.rs",
        "src/a?.rs",
        "src/[ab].rs",
    ] {
        let error = Plan::new(1, vec![spec("a", &[bad], vec![])]).unwrap_err();
        assert!(
            matches!(error, Error::InvalidWritePath { .. }),
            "{bad:?}: {error}"
        );
        assert!(error.to_string().contains("glob"), "{bad:?}: {error}");
    }
}
