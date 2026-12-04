//! 完成声明背书：fail-closed 的负例覆盖。
//!
//! 五类必须不通过：零断言、工具失败、存疑（超时/断流）、伪 diff（空路径）、manual 自证。

use super::*;
use trit_orch::EvidenceClass;
use trit_reasonix::CriterionRequest;

fn shell(call: &str, command: &str, passed: bool, assertions: u32, in_doubt: bool) -> ToolOutcome {
    ToolOutcome {
        call_id: call.to_owned(),
        tool: "shell".to_owned(),
        command: Some(command.to_owned()),
        passed,
        exit_code: (!in_doubt).then_some(if passed { 0 } else { 1 }),
        assertions,
        written_paths: Vec::new(),
        in_doubt,
        output: String::new(),
    }
}

fn write(call: &str, path: &str, in_doubt: bool) -> ToolOutcome {
    ToolOutcome {
        call_id: call.to_owned(),
        tool: "write_file".to_owned(),
        command: None,
        passed: !in_doubt,
        exit_code: None,
        assertions: 0,
        written_paths: vec![path.to_owned()],
        in_doubt,
        output: String::new(),
    }
}

fn judged(id: &str, kind: CriterionKind, receipts: &[ToolOutcome]) -> CriterionClaim {
    judged_scoped(id, kind, receipts, None)
}

fn judged_scoped(
    id: &str,
    kind: CriterionKind,
    receipts: &[ToolOutcome],
    scope: Option<&crate::permissions::WriteClaim>,
) -> CriterionClaim {
    let request = ClaimRequest {
        criteria: vec![CriterionRequest {
            id: id.to_owned(),
            kind,
        }],
    };
    back_claim(&request, "task", receipts, scope)
        .criteria
        .into_iter()
        .next()
        .expect("criterion")
}

fn judged_with_root(
    id: &str,
    kind: CriterionKind,
    receipts: &[ToolOutcome],
    root: &std::path::Path,
) -> CriterionClaim {
    let request = ClaimRequest {
        criteria: vec![CriterionRequest {
            id: id.to_owned(),
            kind,
        }],
    };
    back_claim_with_journal(&request, "task", receipts, None, None, Some(root))
        .criteria
        .into_iter()
        .next()
        .expect("criterion")
}

fn diff_evidence(path: &str, locator: Option<&str>, sha256: Option<&str>) -> DiffEvidence {
    DiffEvidence {
        path: path.to_owned(),
        locator: locator.map(str::to_owned),
        sha256: sha256.map(str::to_owned),
    }
}

/// 建一个包含指定路径的临时 workspace，并给每条路径一条行号证据。
fn diff_fixture(paths: &[&str], prefix: &str) -> trit_test_support::TempDir {
    let root = trit_test_support::TempDir::new(prefix).unwrap();
    for path in paths {
        let full = root.path().join(path);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(full, "fixture\n").unwrap();
    }
    root
}

/// 单条 Diff criterion 在真实磁盘夹具上的裁决；scope 与 journal 走默认。
fn judged_on_disk(
    id: &str,
    paths: &[&str],
    receipts: &[ToolOutcome],
    scope: Option<&crate::permissions::WriteClaim>,
    prefix: &str,
) -> CriterionClaim {
    let root = diff_fixture(paths, prefix);
    let evidence = paths
        .iter()
        .map(|path| diff_evidence(path, Some("L1"), None))
        .collect();
    let request = ClaimRequest {
        criteria: vec![CriterionRequest {
            id: id.to_owned(),
            kind: CriterionKind::Diff {
                paths: paths.iter().map(|path| (*path).to_owned()).collect(),
                evidence,
            },
        }],
    };
    back_claim_with_journal(&request, "task", receipts, scope, None, Some(root.path()))
        .criteria
        .into_iter()
        .next()
        .expect("criterion")
}

#[test]
fn verification_criterion_can_bind_to_a_specific_call() {
    let receipts = vec![
        shell("call-a", "cargo test", true, 3, false),
        shell("call-b", "cargo test", true, 4, false),
    ];
    let bound = judged(
        "c1",
        CriterionKind::Verification {
            command: "cargo test".to_owned(),
            call_id: Some("call-a".to_owned()),
        },
        &receipts,
    );
    assert!(bound.backed);
    assert!(bound.passed);

    let missing = judged(
        "c2",
        CriterionKind::Verification {
            command: "cargo test".to_owned(),
            call_id: Some("call-c".to_owned()),
        },
        &receipts,
    );
    assert!(!missing.backed, "绑定到不存在的回执时不能背书");
    assert!(!missing.passed);

    let wrong_command = judged(
        "c3",
        CriterionKind::Verification {
            command: "cargo clippy".to_owned(),
            call_id: Some("call-a".to_owned()),
        },
        &receipts,
    );
    assert!(!wrong_command.backed, "call_id 对但命令不符也不能背书");
}

#[test]
fn verification_without_receipt_stays_unknown() {
    let claim = judged(
        "c1",
        CriterionKind::Verification {
            command: "cargo test".to_owned(),
            call_id: None,
        },
        &[],
    );
    assert!(!claim.backed);
    assert!(!claim.passed);
}

#[test]
fn zero_assertion_run_cannot_back_a_claim() {
    let receipts = vec![shell("a", "cargo test", true, 0, false)];
    let claim = judged(
        "c1",
        CriterionKind::Verification {
            command: "cargo test".to_owned(),
            call_id: None,
        },
        &receipts,
    );
    assert!(!claim.backed, "零断言不能算背书");
    assert!(!claim.passed);
}

#[test]
fn passed_run_with_assertions_backs_a_claim() {
    let receipts = vec![shell("a", "cargo test", true, 12, false)];
    let claim = judged(
        "c1",
        CriterionKind::Verification {
            command: "cargo test".to_owned(),
            call_id: None,
        },
        &receipts,
    );
    assert!(claim.backed);
    assert!(claim.passed);
    let question = claim
        .question
        .expect("verification criterion 必须带验证问题");
    assert!(question.question.contains("cargo test"));
    assert_eq!(question.answer, Ternary::True);
    assert_eq!(question.answered_by, vec!["a".to_owned()]);
}

#[test]
fn verification_without_a_real_exit_code_stays_unknown() {
    let mut receipt = shell("a", "cargo test", true, 3, false);
    receipt.exit_code = None;
    let claim = judged(
        "c1",
        CriterionKind::Verification {
            command: "cargo test".to_owned(),
            call_id: None,
        },
        &[receipt],
    );
    assert!(!claim.backed, "没有宿主退出码时不能只凭 passed 自证");
    assert!(!claim.passed);
    assert_eq!(
        claim.question.expect("still asks the question").answer,
        Ternary::Unknown
    );
}

#[test]
fn nonzero_exit_refutes_even_when_passed_flag_says_true() {
    let mut receipt = shell("a", "cargo test", true, 3, false);
    receipt.exit_code = Some(1);
    let claim = judged(
        "c1",
        CriterionKind::Verification {
            command: "cargo test".to_owned(),
            call_id: None,
        },
        &[receipt],
    );
    assert!(claim.backed, "命令确实跑过，只是失败");
    assert!(!claim.passed);
    assert!(!claim.conflicted);
    assert_eq!(
        claim.question.expect("still asks the question").answer,
        Ternary::False
    );
}

#[test]
fn one_receipt_cannot_answer_two_verification_criteria() {
    let receipts = vec![shell("a", "cargo test", true, 3, false)];
    let request = ClaimRequest {
        criteria: vec![
            CriterionRequest {
                id: "c1".to_owned(),
                kind: CriterionKind::Verification {
                    command: "cargo test".to_owned(),
                    call_id: None,
                },
            },
            CriterionRequest {
                id: "c2".to_owned(),
                kind: CriterionKind::Verification {
                    command: "cargo test".to_owned(),
                    call_id: None,
                },
            },
        ],
    };
    let claim = back_claim(&request, "task", &receipts, None);
    assert!(claim.criteria[0].passed);
    assert!(
        !claim.criteria[1].backed,
        "同一次调用的输出不能回答第二条验证问题"
    );
    assert!(!claim.criteria[1].passed);
    assert!(
        claim.criteria[1]
            .question
            .as_ref()
            .expect("question")
            .answered_by
            .is_empty()
    );
}

#[test]
fn two_independent_calls_can_answer_two_verification_criteria() {
    let receipts = vec![
        shell("a", "cargo test", true, 3, false),
        shell("b", "cargo test", true, 4, false),
    ];
    let request = ClaimRequest {
        criteria: vec![
            CriterionRequest {
                id: "c1".to_owned(),
                kind: CriterionKind::Verification {
                    command: "cargo test".to_owned(),
                    call_id: Some("a".to_owned()),
                },
            },
            CriterionRequest {
                id: "c2".to_owned(),
                kind: CriterionKind::Verification {
                    command: "cargo test".to_owned(),
                    call_id: Some("b".to_owned()),
                },
            },
        ],
    };
    let claim = back_claim(&request, "task", &receipts, None);
    assert!(claim.criteria.iter().all(|criterion| criterion.passed));
    assert_eq!(
        claim.criteria[0]
            .question
            .as_ref()
            .expect("question")
            .answer,
        Ternary::True
    );
    assert_eq!(
        claim.criteria[1]
            .question
            .as_ref()
            .expect("question")
            .answer,
        Ternary::True
    );
}

#[test]
fn a_failed_and_a_passed_run_conflicts() {
    let receipts = vec![
        shell("a", "cargo test", true, 3, false),
        shell("b", "cargo test", false, 0, false),
    ];
    let claim = judged(
        "c1",
        CriterionKind::Verification {
            command: "cargo test".to_owned(),
            call_id: None,
        },
        &receipts,
    );
    assert!(claim.backed, "命令确实跑过");
    assert!(!claim.passed, "存在失败执行时不能算通过");
    assert!(
        claim.conflicted,
        "一次通过一次失败是冲突证据，不能当成单纯的失败或通过"
    );
}

#[test]
fn all_passing_receipts_prove_a_claim() {
    let receipts = vec![
        shell("a", "cargo test", true, 3, false),
        shell("b", "cargo test", true, 5, false),
    ];
    let claim = judged(
        "c1",
        CriterionKind::Verification {
            command: "cargo test".to_owned(),
            call_id: None,
        },
        &receipts,
    );
    assert!(claim.backed);
    assert!(claim.passed);
    assert!(!claim.conflicted);
}

#[test]
fn a_passing_run_plus_an_in_doubt_run_stays_unknown() {
    let receipts = vec![
        shell("a", "cargo test", true, 3, false),
        shell("b", "cargo test", true, 3, true),
    ];
    let claim = judged(
        "c1",
        CriterionKind::Verification {
            command: "cargo test".to_owned(),
            call_id: None,
        },
        &receipts,
    );
    assert!(!claim.backed, "存疑回执不能被通过回执掩盖");
    assert!(!claim.passed);
    assert!(!claim.conflicted);
}

#[test]
fn in_doubt_run_stays_unknown() {
    let receipts = vec![shell("a", "cargo test", true, 5, true)];
    let claim = judged(
        "c1",
        CriterionKind::Verification {
            command: "cargo test".to_owned(),
            call_id: None,
        },
        &receipts,
    );
    assert!(!claim.backed);
    assert!(!claim.passed);
}

#[test]
fn manual_never_backs_itself() {
    let claim = judged("c1", CriterionKind::Manual, &[]);
    assert!(!claim.backed);
    assert!(!claim.passed);
}

#[test]
fn empty_diff_paths_cannot_back_a_claim() {
    let claim = judged(
        "c1",
        CriterionKind::Diff {
            paths: Vec::new(),
            evidence: Vec::new(),
        },
        &[],
    );
    assert!(!claim.backed, "空路径清单不能自证");
    assert!(!claim.passed);
}

#[test]
fn written_paths_back_a_diff_claim() {
    let receipts = vec![
        write("a", "src/lib.rs", false),
        write("b", "src/b.rs", false),
    ];
    let claim = judged_on_disk(
        "c1",
        &["src/lib.rs", "src/b.rs"],
        &receipts,
        None,
        "claim-written-paths",
    );
    assert!(claim.backed);
    assert!(claim.passed);
}

#[test]
fn diff_locator_matching_disk_backs_claim() {
    let root = trit_test_support::TempDir::new("claim-locator").unwrap();
    std::fs::create_dir_all(root.path().join("src")).unwrap();
    std::fs::write(root.path().join("src/a.rs"), "fn a() {}\nfn b() {}\n").unwrap();
    let receipts = vec![write("a", "src/a.rs", false)];
    let claim = judged_with_root(
        "c1",
        CriterionKind::Diff {
            paths: vec!["src/a.rs".to_owned()],
            evidence: vec![diff_evidence("src/a.rs", Some("L2-L2"), None)],
        },
        &receipts,
        root.path(),
    );
    assert!(claim.backed, "定位命中时应有证据");
    assert!(claim.passed);
}

#[test]
fn diff_without_evidence_is_unknown_when_root_is_configured() {
    let root = trit_test_support::TempDir::new("claim-no-anchor").unwrap();
    std::fs::create_dir_all(root.path().join("src")).unwrap();
    std::fs::write(root.path().join("src/a.rs"), "fn a() {}\n").unwrap();
    let receipts = vec![write("a", "src/a.rs", false)];
    let claim = judged_with_root(
        "c1",
        CriterionKind::Diff {
            paths: vec!["src/a.rs".to_owned()],
            evidence: Vec::new(),
        },
        &receipts,
        root.path(),
    );
    assert!(!claim.backed, "有 workspace 根时缺定位/哈希不能背书");
    assert!(!claim.passed);
}

#[test]
fn diff_with_wrong_sha_refutes_claim() {
    let root = trit_test_support::TempDir::new("claim-bad-sha").unwrap();
    std::fs::create_dir_all(root.path().join("src")).unwrap();
    std::fs::write(root.path().join("src/a.rs"), "fn a() {}\n").unwrap();
    let receipts = vec![write("a", "src/a.rs", false)];
    let claim = judged_with_root(
        "c1",
        CriterionKind::Diff {
            paths: vec!["src/a.rs".to_owned()],
            evidence: vec![diff_evidence("src/a.rs", None, Some(&"0".repeat(64)))],
        },
        &receipts,
        root.path(),
    );
    assert!(claim.backed, "写回执存在");
    assert!(!claim.passed, "sha256 与磁盘不符必须否证");
}

#[test]
fn diff_with_missing_text_locator_refutes_claim() {
    let root = trit_test_support::TempDir::new("claim-bad-locator").unwrap();
    std::fs::create_dir_all(root.path().join("src")).unwrap();
    std::fs::write(root.path().join("src/a.rs"), "fn a() {}\n").unwrap();
    let receipts = vec![write("a", "src/a.rs", false)];
    let claim = judged_with_root(
        "c1",
        CriterionKind::Diff {
            paths: vec!["src/a.rs".to_owned()],
            evidence: vec![diff_evidence("src/a.rs", Some("text:not-there"), None)],
        },
        &receipts,
        root.path(),
    );
    assert!(claim.backed);
    assert!(!claim.passed, "片段未出现必须否证");
}

#[test]
fn diff_duplicate_evidence_cannot_cover_another_path() {
    let root = trit_test_support::TempDir::new("claim-dup-anchor").unwrap();
    std::fs::create_dir_all(root.path().join("src")).unwrap();
    std::fs::write(root.path().join("src/a.rs"), "fn a() {}\n").unwrap();
    std::fs::write(root.path().join("src/b.rs"), "fn b() {}\n").unwrap();
    let receipts = vec![write("a", "src/a.rs", false), write("b", "src/b.rs", false)];
    let claim = judged_with_root(
        "c1",
        CriterionKind::Diff {
            paths: vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()],
            evidence: vec![
                diff_evidence("src/a.rs", Some("L1"), None),
                diff_evidence("src/a.rs", Some("L1"), None),
            ],
        },
        &receipts,
        root.path(),
    );
    assert!(!claim.backed, "重复锚点不能替代缺失路径的证据");
    assert!(!claim.passed);
}

#[test]
fn diff_without_root_is_unknown_even_with_write_receipts() {
    let receipts = vec![write("a", "src/a.rs", false)];
    let claim = judged(
        "c1",
        CriterionKind::Diff {
            paths: vec!["src/a.rs".to_owned()],
            evidence: Vec::new(),
        },
        &receipts,
    );
    assert!(!claim.backed, "没有 workspace 根时写回执也不能单独背书");
    assert!(!claim.passed);
}

#[test]
fn diff_evidence_without_root_is_unknown() {
    let receipts = vec![write("a", "src/a.rs", false)];
    let claim = judged(
        "c1",
        CriterionKind::Diff {
            paths: vec!["src/a.rs".to_owned()],
            evidence: vec![diff_evidence("src/a.rs", Some("L1"), None)],
        },
        &receipts,
    );
    assert!(!claim.backed, "没有根就复算不了，不能默认通过");
    assert!(!claim.passed);
}

#[test]
fn underreported_write_refutes_a_passing_diff_claim() {
    let receipts = vec![write("a", "src/a.rs", false), write("b", "src/b.rs", false)];
    let claim = judged_on_disk("c1", &["src/a.rs"], &receipts, None, "claim-underreported");
    assert!(claim.backed, "声明的文件确实写了");
    assert!(
        !claim.passed,
        "还改了 src/b.rs 却只声明 src/a.rs，完成声明漏报"
    );
}

#[test]
fn declaring_every_write_across_diff_criteria_still_passes() {
    let receipts = vec![write("a", "src/a.rs", false), write("b", "src/b.rs", false)];
    let root = diff_fixture(&["src/a.rs", "src/b.rs"], "claim-two-diffs");
    let request = ClaimRequest {
        criteria: vec![
            CriterionRequest {
                id: "c1".to_owned(),
                kind: CriterionKind::Diff {
                    paths: vec!["src/a.rs".to_owned()],
                    evidence: vec![diff_evidence("src/a.rs", Some("L1"), None)],
                },
            },
            CriterionRequest {
                id: "c2".to_owned(),
                kind: CriterionKind::Diff {
                    paths: vec!["src/b.rs".to_owned()],
                    evidence: vec![diff_evidence("src/b.rs", Some("L1"), None)],
                },
            },
        ],
    };
    let claim = back_claim_with_journal(&request, "task", &receipts, None, None, Some(root.path()));
    assert_eq!(claim.criteria.len(), 2);
    assert!(claim.criteria.iter().all(|criterion| criterion.passed));
}

#[test]
fn verification_claim_is_unaffected_by_writes_outside_diff_scope() {
    let receipts = vec![
        shell("a", "cargo test", true, 5, false),
        write("b", "src/a.rs", false),
    ];
    let claim = judged(
        "c1",
        CriterionKind::Verification {
            command: "cargo test".to_owned(),
            call_id: None,
        },
        &receipts,
    );
    assert!(claim.backed);
    assert!(claim.passed, "没有 diff criterion 时不做漏报判定");
}

#[test]
fn move_receipts_are_not_treated_as_unreported() {
    let receipts = vec![ToolOutcome {
        call_id: "m1".to_owned(),
        tool: "move_path".to_owned(),
        command: None,
        passed: true,
        exit_code: None,
        assertions: 0,
        written_paths: vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()],
        in_doubt: false,
        output: String::new(),
    }];
    let claim = judged_on_disk("c1", &["src/b.rs"], &receipts, None, "claim-move");
    assert!(claim.backed);
    assert!(
        claim.passed,
        "move 的变更面是双向的，声明目标即可，不按漏报处理"
    );
}

#[test]
fn in_doubt_write_keeps_diff_unknown() {
    let receipts = vec![write("a", "src/lib.rs", true)];
    let claim = judged(
        "c1",
        CriterionKind::Diff {
            paths: vec!["src/lib.rs".to_owned()],
            evidence: Vec::new(),
        },
        &receipts,
    );
    assert!(!claim.backed);
    assert!(!claim.passed);
}

/// 构造一份只含一条未闭合 `begin` 的账本报告。
fn journal_with_in_doubt(path: &str) -> JournalReport {
    JournalReport {
        total: 1,
        in_doubt: vec![JournalRecord {
            schema: crate::journal::JOURNAL_SCHEMA,
            seq: 1,
            op_id: 1,
            phase: crate::journal::JournalPhase::Begin,
            tool: "write_file".to_owned(),
            call_id: "crash".to_owned(),
            paths: vec![path.to_owned()],
            lease_epoch: None,
            lease_locks: Vec::new(),
            passed: false,
            in_doubt: false,
            output: String::new(),
            backups: Vec::new(),
            at: 1,
        }],
        ..JournalReport::default()
    }
}

fn judged_with_journal(
    id: &str,
    kind: CriterionKind,
    receipts: &[ToolOutcome],
    journal: &JournalReport,
) -> CriterionClaim {
    let request = ClaimRequest {
        criteria: vec![CriterionRequest {
            id: id.to_owned(),
            kind,
        }],
    };
    back_claim_with_journal(&request, "task", receipts, None, Some(journal), None)
        .criteria
        .into_iter()
        .next()
        .expect("criterion")
}

fn judged_with_journal_on_disk(
    id: &str,
    paths: &[&str],
    receipts: &[ToolOutcome],
    journal: &JournalReport,
    prefix: &str,
) -> CriterionClaim {
    let root = diff_fixture(paths, prefix);
    let evidence = paths
        .iter()
        .map(|path| diff_evidence(path, Some("L1"), None))
        .collect();
    let request = ClaimRequest {
        criteria: vec![CriterionRequest {
            id: id.to_owned(),
            kind: CriterionKind::Diff {
                paths: paths.iter().map(|path| (*path).to_owned()).collect(),
                evidence,
            },
        }],
    };
    back_claim_with_journal(
        &request,
        "task",
        receipts,
        None,
        Some(journal),
        Some(root.path()),
    )
    .criteria
    .into_iter()
    .next()
    .expect("criterion")
}

#[test]
fn unclosed_journal_write_on_declared_path_conflicts() {
    let receipts = vec![write("a", "src/lib.rs", false)];
    let journal = journal_with_in_doubt("src/lib.rs");
    let claim = judged_with_journal(
        "c1",
        CriterionKind::Diff {
            paths: vec!["src/lib.rs".to_owned()],
            evidence: Vec::new(),
        },
        &receipts,
        &journal,
    );
    assert!(claim.backed, "回执确实写了该文件");
    assert!(!claim.passed, "账本里还有未闭合的写操作");
    assert!(
        claim.conflicted,
        "存疑写操作压在声明路径上时必须是冲突，不能当普通未定"
    );
}

#[test]
fn unclosed_journal_write_elsewhere_does_not_block_other_paths() {
    let receipts = vec![write("a", "src/lib.rs", false)];
    let journal = journal_with_in_doubt("src/other.rs");
    let claim = judged_with_journal_on_disk(
        "c1",
        &["src/lib.rs"],
        &receipts,
        &journal,
        "claim-journal-elsewhere",
    );
    assert!(claim.backed);
    assert!(claim.passed, "与声明无关的历史残留不阻断本条完成");
    assert!(!claim.conflicted);
}

#[test]
fn verification_claim_ignores_journal_paths() {
    let receipts = vec![shell("a", "cargo test", true, 5, false)];
    let journal = journal_with_in_doubt("src/lib.rs");
    let claim = judged_with_journal(
        "c1",
        CriterionKind::Verification {
            command: "cargo test".to_owned(),
            call_id: None,
        },
        &receipts,
        &journal,
    );
    assert!(claim.backed);
    assert!(
        claim.passed,
        "验证命令没有声明路径，不被 journal 的余留写操作否定"
    );
    assert!(!claim.conflicted);
}

fn scope(paths: &[&str]) -> crate::permissions::WriteClaim {
    crate::permissions::WriteClaim::new(
        env!("CARGO_MANIFEST_DIR"),
        paths
            .iter()
            .map(|path| std::path::PathBuf::from(*path))
            .collect(),
    )
    .expect("write claim")
}

#[test]
fn diff_inside_write_scope_still_passes() {
    let write_scope = scope(&["src"]);
    let receipts = vec![write("a", "src/lib.rs", false)];
    let claim = judged_on_disk(
        "c1",
        &["src/lib.rs"],
        &receipts,
        Some(&write_scope),
        "claim-in-scope",
    );
    assert!(claim.backed);
    assert!(claim.passed);
}

#[test]
fn diff_declared_outside_write_scope_is_refuted() {
    let write_scope = scope(&["src"]);
    let receipts = vec![write("a", "docs/x.md", false)];
    let claim = judged_scoped(
        "c1",
        CriterionKind::Diff {
            paths: vec!["docs/x.md".to_owned()],
            evidence: Vec::new(),
        },
        &receipts,
        Some(&write_scope),
    );
    assert!(claim.backed, "文件确实被写过，不是证据不足");
    assert!(!claim.passed, "声明路径越出授权范围时不能算通过");
}

#[test]
fn out_of_scope_write_refutes_even_when_declared_paths_are_inside() {
    let write_scope = scope(&["src"]);
    let receipts = vec![
        write("a", "src/lib.rs", false),
        write("b", "docs/x.md", false),
    ];
    let claim = judged_scoped(
        "c1",
        CriterionKind::Diff {
            paths: vec!["src/lib.rs".to_owned()],
            evidence: Vec::new(),
        },
        &receipts,
        Some(&write_scope),
    );
    assert!(claim.backed);
    assert!(
        !claim.passed,
        "回执里出现越界写入时，即使声明路径在范围内也不能通过"
    );
}

#[test]
fn failed_write_receipt_with_a_path_cannot_back_a_diff() {
    let receipts = vec![ToolOutcome {
        call_id: "a".to_owned(),
        tool: "write_file".to_owned(),
        command: None,
        passed: false,
        exit_code: None,
        assertions: 0,
        written_paths: vec!["src/lib.rs".to_owned()],
        in_doubt: false,
        output: "partial write".into(),
    }];
    let claim = judged(
        "c1",
        CriterionKind::Diff {
            paths: vec!["src/lib.rs".to_owned()],
            evidence: Vec::new(),
        },
        &receipts,
    );
    assert!(
        !claim.backed,
        "工具失败却记录了路径时，只能说明可能写了一半，不能证明改完"
    );
    assert!(!claim.passed);
}

#[test]
fn back_claim_assigns_evidence_classes_by_source() {
    let receipts = vec![shell("call-1", "cargo test", true, 1, false)];
    let request = ClaimRequest {
        criteria: vec![
            CriterionRequest {
                id: "verification".to_owned(),
                kind: CriterionKind::Verification {
                    command: "cargo test".to_owned(),
                    call_id: None,
                },
            },
            CriterionRequest {
                id: "manual".to_owned(),
                kind: CriterionKind::Manual,
            },
        ],
    };
    let claim = back_claim(&request, "task", &receipts, None);
    assert_eq!(
        claim.criteria[0].evidence_class,
        Some(EvidenceClass::Hard),
        "受信回执背书是硬证据"
    );
    assert_eq!(
        claim.criteria[1].evidence_class,
        Some(EvidenceClass::Soft),
        "人工说明只能是软证据"
    );

    let unbacked = judged(
        "unbacked",
        CriterionKind::Verification {
            command: "cargo test".to_owned(),
            call_id: None,
        },
        &[],
    );
    assert_eq!(unbacked.evidence_class, None, "没有回执就没有证据类别");
}

#[test]
fn receipt_without_a_call_id_is_not_evidence() {
    let receipts = vec![
        shell("", "cargo test", true, 5, false),
        ToolOutcome {
            call_id: String::new(),
            tool: "write_file".to_owned(),
            command: None,
            passed: true,
            exit_code: None,
            assertions: 0,
            written_paths: vec!["src/lib.rs".to_owned()],
            in_doubt: false,
            output: String::new(),
        },
    ];
    let verification = judged(
        "c1",
        CriterionKind::Verification {
            command: "cargo test".to_owned(),
            call_id: None,
        },
        &receipts,
    );
    assert!(!verification.backed, "没有来源 call_id 的执行不算证据");
    assert!(!verification.passed);

    let diff = judged(
        "c2",
        CriterionKind::Diff {
            paths: vec!["src/lib.rs".to_owned()],
            evidence: Vec::new(),
        },
        &receipts,
    );
    assert!(!diff.backed, "没有来源 call_id 的写入不算证据");
    assert!(!diff.passed);
}
