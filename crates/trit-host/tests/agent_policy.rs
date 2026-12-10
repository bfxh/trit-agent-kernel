//! 语言策略与模型清单的机器可判契约。
//!
//! 规则：产物语言由**项目文档**决定，模型偏好 / 厂商标识 / 训练语料都不是依据；
//! 接入任何模型（现在或将来）都必须显式声明遵守该策略。
//!
//! 相关文件：
//! - `docs/agent-language-policy.json`（机器契约）
//! - `docs/LANGUAGE-POLICY.md`（人类面说明）
//! - `docs/agent-model-manifest.json`（智能体 / 模型 / 插件清单）

use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(rel: &str) -> String {
    let path = repo_root().join(rel);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

fn json(rel: &str) -> serde_json::Value {
    serde_json::from_str(&read(rel)).unwrap_or_else(|error| panic!("parse {rel}: {error}"))
}

fn strings(value: &serde_json::Value, what: &str) -> Vec<String> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("{what} 必须是数组"))
        .iter()
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect()
}

/// 跑一个门脚本；`python3` / `python` 都没有就判红（查不到不等于没问题）。
///
/// `unset` 里的环境变量在子进程里被清掉：夹具要的是「只判我声明的那一处」，
/// 否则宿主机上真实存在的 `CARGO_TARGET_DIR` 会把反证的因果搅浑。
fn run_gate(
    script_rel: &str,
    root: &std::path::Path,
    args: &[&str],
    unset: &[String],
) -> std::process::Output {
    let script = repo_root().join(script_rel);
    assert!(script.is_file(), "门脚本必须存在：{}", script.display());
    let mut missing = Vec::new();
    for interpreter in ["python3", "python"] {
        let mut command = std::process::Command::new(interpreter);
        command.arg(&script).arg("--root").arg(root).args(args);
        for name in unset {
            command.env_remove(name);
        }
        match command.output() {
            Ok(output) => return output,
            Err(error) => missing.push(format!("{interpreter}: {error}")),
        }
    }
    panic!("找不到 python3 / python，门跑不起来：{missing:?}");
}

fn run_language_gate(root: &std::path::Path, args: &[&str]) -> std::process::Output {
    run_gate("scripts/language_policy_scan.py", root, args, &[])
}

/// 门必须吐 ASCII JSON；解析不了就等于门没接上。
fn gate_report(output: &std::process::Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "门必须输出 JSON（{error}）：{}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

fn problems_of(report: &serde_json::Value) -> Vec<String> {
    report["problems"]
        .as_array()
        .unwrap_or_else(|| panic!("problems 必须是数组：{report}"))
        .iter()
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect()
}

fn warnings_of(report: &serde_json::Value) -> Vec<String> {
    report["warnings"]
        .as_array()
        .unwrap_or_else(|| panic!("warnings 必须是数组：{report}"))
        .iter()
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect()
}

#[test]
fn language_policy_is_well_formed() {
    let policy = json("docs/agent-language-policy.json");
    assert_eq!(policy["schema"], "trit.agent-language-policy/v1");
    assert_eq!(
        policy["principle"], "artifact-locale-follows-project-documentation",
        "策略必须写明：产物语言跟随项目文档"
    );
    assert!(
        policy["rule"]
            .as_str()
            .is_some_and(|rule| rule.contains("项目文档")),
        "rule 必须点明项目文档是依据"
    );
    let allowed = strings(&policy["allowed_locales"], "allowed_locales");
    assert!(allowed.contains(&"zh-CN".to_owned()) && allowed.contains(&"en-US".to_owned()));
    let default = policy["default_locale"].as_str().expect("default_locale");
    assert!(
        allowed.iter().any(|locale| locale == default),
        "默认语言 {default} 必须在允许集合内"
    );
    for key in [
        "docs",
        "code_comments",
        "commit_messages",
        "cli_help",
        "cli_errors",
        "test_assertion_messages",
        "ui_copy",
        "log_messages",
        "agent_notices",
    ] {
        let locale = policy["artifacts"][key]
            .as_str()
            .unwrap_or_else(|| panic!("artifacts.{key} 缺失"));
        assert!(
            allowed.iter().any(|allowed| allowed == locale),
            "artifacts.{key} 的语言 {locale} 不在允许集合"
        );
    }
    let never = strings(&policy["never"], "never");
    for rule in [
        "switch-language-because-of-model-preference",
        "switch-language-because-of-model-vendor",
        "translate-identifiers-paths-commands-or-protocol-names",
    ] {
        assert!(
            never.iter().any(|item| item == rule),
            "never 必须包含 {rule}"
        );
    }
    assert!(
        !strings(&policy["untranslated"], "untranslated").is_empty(),
        "必须声明不翻译的类别"
    );
    assert!(policy["fallback_when_project_silent"].as_str().is_some());
    assert_eq!(
        policy["enforcement"]["contract_test"],
        "crates/trit-host/tests/agent_policy.rs"
    );
    assert_eq!(
        policy["enforcement"]["human_doc"],
        "docs/LANGUAGE-POLICY.md"
    );
    assert_eq!(
        policy["enforcement"]["manifest_binding"],
        "docs/agent-model-manifest.json#language_policy"
    );
    for key in ["machine_gate", "baseline"] {
        let rel = policy["enforcement"][key]
            .as_str()
            .unwrap_or_else(|| panic!("enforcement.{key} 缺失"));
        assert!(
            repo_root().join(rel).is_file(),
            "enforcement.{key} 指向的 {rel} 必须存在"
        );
    }
}

#[test]
fn manifest_binds_the_language_policy_and_declares_neutrality() {
    let manifest = json("docs/agent-model-manifest.json");
    assert_eq!(manifest["schema"], "trit.agent-model-manifest/v1");
    let policy = &manifest["language_policy"];
    assert_eq!(policy["contract"], "docs/agent-language-policy.json");
    assert_eq!(policy["schema"], "trit.agent-language-policy/v1");
    assert_eq!(policy["model_preference_is_not_a_source"], true);
    assert!(
        repo_root()
            .join("docs/agent-language-policy.json")
            .is_file(),
        "manifest 指向的语言策略文件必须存在"
    );
    assert!(
        repo_root().join("docs/LANGUAGE-POLICY.md").is_file(),
        "人类面说明必须存在"
    );

    let neutrality = &manifest["model_neutrality"];
    assert!(
        neutrality["applies_to"]
            .as_str()
            .is_some_and(|scope| scope.contains("future")),
        "模型无关性必须覆盖将来的模型"
    );
    let forbidden = strings(&neutrality["forbidden"], "model_neutrality.forbidden");
    for rule in [
        "language-preference",
        "project-preference",
        "vendor-specific-output-shape",
    ] {
        assert!(
            forbidden.iter().any(|item| item == rule),
            "model_neutrality.forbidden 必须包含 {rule}"
        );
    }
    let requires = strings(
        &neutrality["adding_a_model_requires"],
        "model_neutrality.adding_a_model_requires",
    );
    assert!(
        requires
            .iter()
            .any(|item| item == "language-policy-acknowledgement"),
        "接入新模型必须确认遵守语言策略"
    );
}

#[test]
fn every_manifest_entry_acknowledges_the_language_policy() {
    let manifest = json("docs/agent-model-manifest.json");
    let mut seen = 0usize;
    for group in ["agents", "models", "plugins"] {
        let entries = manifest[group]
            .as_array()
            .unwrap_or_else(|| panic!("{group} 必须是数组"));
        assert!(!entries.is_empty(), "{group} 不能为空");
        for entry in entries {
            let id = entry["id"].as_str().unwrap_or("<missing id>");
            for field in [
                "id",
                "role",
                "owner",
                "status",
                "modalities",
                "capabilities",
                "must_not",
            ] {
                assert!(entry.get(field).is_some(), "{id} 缺少必需字段 {field}");
            }
            assert_eq!(
                entry["language_behavior"], "follow-project-language-policy",
                "{id} 必须显式声明遵守项目语言策略"
            );
            seen += 1;
        }
    }
    assert!(
        seen >= 4,
        "清单条目数为 {seen}，应覆盖 agent / model / plugin"
    );
}

#[test]
fn language_policy_doc_states_the_rule() {
    let text = read("docs/LANGUAGE-POLICY.md");
    assert!(text.contains("项目文档"), "文档必须写明语言由项目文档决定");
    assert!(text.contains("偏好"), "文档必须写明模型偏好不是依据");
    assert!(text.contains("模型无关"), "文档必须写明策略与模型无关");
    assert!(
        text.contains("cargo test -p trit-host --test agent_policy"),
        "文档必须给出可执行的检查命令"
    );
}

/// 机器门必须真的接上：干净树判绿，且红的原因能点名。
#[test]
fn language_policy_machine_gate_is_green_on_this_tree() {
    let output = run_language_gate(&repo_root(), &["--check", "--json"]);
    let report: serde_json::Value =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "门必须输出 JSON（{}）：{}",
                error,
                String::from_utf8_lossy(&output.stdout)
            )
        });
    assert_eq!(report["ok"], true, "语言策略门必须绿：{report}");
    assert!(
        report["files"].as_u64().unwrap_or(0) > 0,
        "门必须真扫到文件：{report}"
    );
}

/// 反证：纯英文文档必须判红，补一句中文后转绿（证明红不是"基线缺失"的假红）。
#[test]
fn language_policy_machine_gate_flags_english_only_documents() {
    let root = trit_test_support::TempDir::new("language-gate").unwrap();
    std::fs::write(
        root.join("README.md"),
        "This document is written only in english.\n",
    )
    .unwrap();
    let baseline = run_language_gate(root.path(), &["--update"]);
    assert!(
        baseline.status.success(),
        "夹具应能建基线：{}",
        String::from_utf8_lossy(&baseline.stdout)
    );

    let red = run_language_gate(root.path(), &["--check", "--json"]);
    assert!(!red.status.success(), "纯英文文档必须判红");
    let report: serde_json::Value = serde_json::from_slice(&red.stdout).expect("红也必须输出 JSON");
    let problems = report["problems"].as_array().expect("problems 必须是数组");
    assert!(
        problems
            .iter()
            .any(|problem| problem.as_str().unwrap_or("").contains("硬门")),
        "红的原因必须点名：{report}"
    );

    std::fs::write(
        root.join("README.md"),
        "This document is written only in english.\n补一句中文。\n",
    )
    .unwrap();
    let green = run_language_gate(root.path(), &["--check", "--json"]);
    let report: serde_json::Value =
        serde_json::from_slice(&green.stdout).expect("绿也必须输出 JSON");
    assert_eq!(report["ok"], true, "补中文后应转绿：{report}");
}

/// 扫描必须是 token 级：尾随注释与跨行字符串以前整条看不见。
#[test]
fn language_policy_scanner_sees_trailing_comments_and_multiline_strings() {
    let root = trit_test_support::TempDir::new("token-scan").unwrap();
    std::fs::create_dir_all(root.join("crates")).unwrap();
    std::fs::write(root.join("README.md"), "这份说明是中文的。\n").unwrap();
    std::fs::write(
        root.join("crates/x.rs"),
        "fn main() {\n    let a = 1; // 尾随注释要算进来\n    let b = \"跨行字符串\nsecond line of the literal\";\n}\n",
    )
    .unwrap();
    let baseline = run_language_gate(root.path(), &["--update"]);
    assert!(
        baseline.status.success(),
        "夹具应能建基线：{}",
        String::from_utf8_lossy(&baseline.stdout)
    );

    let checked = run_language_gate(root.path(), &["--check", "--json"]);
    let report: serde_json::Value =
        serde_json::from_slice(&checked.stdout).expect("门必须输出 JSON");
    assert_eq!(report["ok"], true, "夹具本身必须绿：{report}");
    assert_eq!(
        report["counts"]["code_comments"]["zh"], 1,
        "尾随注释没被扫到：{report}"
    );
    assert_eq!(
        report["counts"]["code_strings"]["en"], 1,
        "跨行字符串没被扫到：{report}"
    );
}

fn git(root: &std::path::Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("跑不了 git：{error}"));
    assert!(
        output.status.success(),
        "git {args:?} 失败：{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// 反证：把基线手工放宽（英文调大、文件数调大）后，跟主干基线一比必须判红；
/// 还原成紧基线后转绿。基线是同 PR 里的文件，只跟它自己比永远绿。
#[test]
fn language_policy_baseline_may_only_tighten() {
    let root = trit_test_support::TempDir::new("baseline-ratchet").unwrap();
    std::fs::create_dir_all(root.join("crates")).unwrap();
    std::fs::write(root.join("README.md"), "这份说明是中文的。\n").unwrap();
    std::fs::write(root.join("crates/x.rs"), "// 中文注释\nfn main() {}\n").unwrap();
    let baseline = run_language_gate(root.path(), &["--update"]);
    assert!(
        baseline.status.success(),
        "夹具应能建基线：{}",
        String::from_utf8_lossy(&baseline.stdout)
    );
    let baseline_path = root.join("docs/language-policy-baseline.json");
    let tight = std::fs::read_to_string(&baseline_path).unwrap();

    git(root.path(), &["init", "--quiet"]);
    // 夹具必须自备钩子目录：全局 core.hooksPath 里的身份守卫会拒掉下面故意用的占位作者，
    // 于是这个测试在装了全局钩子的机器上必然红，与被测的棘轮逻辑无关。
    git(
        root.path(),
        &["config", "core.hooksPath", ".no-hooks-fixture"],
    );
    git(root.path(), &["add", "-A"]);
    git(
        root.path(),
        &[
            "-c",
            "user.name=语言门夹具",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "夹具",
        ],
    );
    git(
        root.path(),
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    );

    let mut loosened: serde_json::Value = serde_json::from_str(&tight).unwrap();
    loosened["counts"]["code_strings"]["en"] = serde_json::json!(5);
    loosened["files"] = serde_json::json!(999);
    std::fs::write(&baseline_path, serde_json::to_string(&loosened).unwrap()).unwrap();

    let red = run_language_gate(
        root.path(),
        &["--check", "--json", "--compare-ref", "origin/main"],
    );
    assert!(!red.status.success(), "手工放宽基线必须判红");
    let report: serde_json::Value = serde_json::from_slice(&red.stdout).expect("红也必须输出 JSON");
    let problems = report["problems"].as_array().expect("problems 必须是数组");
    assert!(
        problems
            .iter()
            .any(|problem| problem.as_str().unwrap_or("").contains("基线")),
        "红的原因必须点名是基线被放宽：{report}"
    );

    std::fs::write(&baseline_path, &tight).unwrap();
    let green = run_language_gate(
        root.path(),
        &["--check", "--json", "--compare-ref", "origin/main"],
    );
    let report: serde_json::Value =
        serde_json::from_slice(&green.stdout).expect("绿也必须输出 JSON");
    assert_eq!(report["ok"], true, "还原紧基线后应转绿：{report}");
}

/// `--compare-ref` 的两条判据此前**没有任何出口**：协议字段必须写英文、新文件天然全英文，
/// CI 只能红着——而红到没法解释的门，第二天就有人整体注释掉。这里钉住豁免台账的粒度与下限：
/// 「文件 × 面 × 方向 × 增量上限」四样外加 owner / reason / expires，缺一样就不算批过；
/// 通配、过期、额度不足都判红，命中必须公示（悄悄免掉的账下一轮没人知道它免过）。
#[test]
fn language_policy_regressions_need_a_reasoned_exemption() {
    let root = trit_test_support::TempDir::new("lang-exempt").unwrap();
    std::fs::create_dir_all(root.join("crates")).unwrap();
    std::fs::write(root.join("README.md"), "这份说明是中文的。\n").unwrap();
    let fixture = root.join("crates/x.rs");
    let clean = "// 中文注释一句。\nfn main() {\n}\n";
    let english = "    let a = \"the quick brown fox jumps over\";\n\
                   let b = \"jumps over the lazy dog again\";\n";
    std::fs::write(&fixture, clean).unwrap();
    assert!(
        run_language_gate(root.path(), &["--update"])
            .status
            .success(),
        "夹具应能建基线"
    );
    git(root.path(), &["init", "--quiet"]);
    // 同 language_policy_baseline_may_only_tighten：夹具自备空钩子目录，绕开全局身份守卫，
    // 否则装了全局 core.hooksPath 的机器上这条测试必然红在无关的地方。
    git(
        root.path(),
        &["config", "core.hooksPath", ".no-hooks-fixture"],
    );
    git(root.path(), &["add", "-A"]);
    git(
        root.path(),
        &[
            "-c",
            "user.name=语言门夹具",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "夹具",
        ],
    );
    git(
        root.path(),
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    );

    // 造恶化：两条英文字符串，并把基线放宽（这一步正是台账要交叉核对的 --allow-regress 记录）。
    std::fs::write(
        &fixture,
        clean.replacen("fn main() {\n", &format!("fn main() {{\n{english}"), 1),
    )
    .unwrap();
    assert!(
        run_language_gate(
            root.path(),
            &[
                "--update",
                "--allow-regress",
                "--reason",
                "夹具：外部协议要求原文"
            ]
        )
        .status
        .success(),
        "给了 --allow-regress --reason 就该允许放宽基线"
    );

    let ledger = root.join("docs/language-policy-exemptions.json");
    let entry = |file: &str, allow: i64, expires: &str, reason: &str| -> String {
        format!(
            "{{\"schema\":\"trit.language-policy-exemptions/v1\",\"exemptions\":[{{\
\"file\":\"{file}\",\"surface\":\"code_strings\",\"direction\":\"en_up\",\"allow\":{allow},\
\"reason\":\"{reason}\",\"owner\":\"bfxh\",\"expires\":\"{expires}\"}}]}}\n"
        )
    };
    let judged = |body: Option<&str>| -> (bool, serde_json::Value) {
        match body {
            Some(text) => std::fs::write(&ledger, text).unwrap(),
            None => {
                let _ = std::fs::remove_file(&ledger);
            }
        }
        let output = run_language_gate(
            root.path(),
            &["--check", "--json", "--compare-ref", "origin/main"],
        );
        (output.status.success(), gate_report(&output))
    };

    let (green_exit, report) = judged(Some(&entry("crates/x.rs", 5, "never", "外部协议要求原文")));
    assert!(green_exit, "额度够、字段齐 ⇒ 应转绿：{report}");
    assert_eq!(report["ok"], true, "台账命中后 ok 必须为真：{report}");
    let waived = report["waived"].as_array().expect("waived 必须是数组");
    assert_eq!(waived.len(), 1, "命中必须公示出来：{report}");
    assert_eq!(waived[0]["file"], "crates/x.rs");
    assert_eq!(waived[0]["delta"], 2, "免掉的条数要按实际增量记账");
    assert!(
        waived[0]["reason"].as_str().unwrap_or("").contains("协议"),
        "理由要跟着读数一起公示：{waived:?}"
    );

    // 反空转：把台账撤掉，同一份恶化必须重新判红，且点名的是逐文件那条。
    let (exit_no_ledger, report) = judged(None);
    assert!(!exit_no_ledger, "没有台账时恶化必须判红：{report}");
    let problems = report["problems"].as_array().expect("problems 必须是数组");
    assert!(
        problems
            .iter()
            .any(|p| p.as_str().unwrap_or("").contains("crates/x.rs")),
        "红必须点名到文件：{report}"
    );
    assert!(
        problems
            .iter()
            .any(|p| p.as_str().unwrap_or("").contains("基线只许收紧")),
        "基线放宽也要拦住，否则只免逐文件等于没免：{report}"
    );

    let mut refused = 0_usize;
    for (name, body, needle) in [
        (
            "额度不足",
            entry("crates/x.rs", 1, "never", "外部协议要求原文"),
            "超出豁免额度",
        ),
        (
            "已过期",
            entry("crates/x.rs", 5, "2020-01-01", "外部协议要求原文"),
            "已过期",
        ),
        (
            "通配路径",
            entry("crates/*", 5, "never", "外部协议要求原文"),
            "通配",
        ),
        ("缺 reason", entry("crates/x.rs", 5, "never", ""), "reason"),
        (
            "面写错（想免 docs 硬门）",
            entry("crates/x.rs", 5, "never", "docs 面不可豁免")
                .replace("\"surface\":\"code_strings\"", "\"surface\":\"docs\""),
            "docs 面的硬门不可豁免",
        ),
    ] {
        let (exit, report) = judged(Some(body.as_str()));
        refused += usize::from(
            !exit
                && report["problems"]
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .any(|p| p.as_str().unwrap_or("").contains(needle))
                    })
                    .unwrap_or(false),
        );
        assert!(!exit, "{name}：这种豁免不许认，必须判红：{report}");
        assert!(
            report["problems"]
                .as_array()
                .unwrap_or(&Vec::new())
                .iter()
                .any(|p| p.as_str().unwrap_or("").contains(needle)),
            "{name}：红的理由必须点名到原因（找「{needle}」）：{report}"
        );
    }
    assert_eq!(refused, 5, "五类拒批要各判各的红，凑在一起算一条就是空转");

    // 键对上了就不许再报"没命中任何恶化"——被拒的条目已单独点名，重复警告会淹掉真信息。
    let (_, report) = judged(Some(
        entry("crates/x.rs", 1, "never", "外部协议要求原文").as_str(),
    ));
    assert!(
        report["warnings"]
            .as_array()
            .map(|items| items.is_empty())
            .unwrap_or(false),
        "被拒的豁免不该再算「没命中」：{}",
        report["warnings"]
    );
}

// --------------------------------------------------------------------------- 磁盘落点

#[test]
fn disk_policy_is_well_formed() {
    let policy = json("docs/agent-disk-policy.json");
    assert_eq!(policy["schema"], "trit.agent-disk-policy/v1");

    let forbidden = policy["forbidden_placements"]
        .as_array()
        .expect("forbidden_placements 必须是数组");
    for id in ["system-volume", "rotational-disk"] {
        let entry = forbidden
            .iter()
            .find(|item| item["id"] == id)
            .unwrap_or_else(|| panic!("禁令必须包含 {id}"));
        assert!(
            entry["why"]
                .as_str()
                .is_some_and(|why| !why.trim().is_empty()),
            "{id} 必须写明为什么禁：光有禁令没有理由，模型无从向用户解释"
        );
    }

    // 探测不出盘型、探测本身失败都必须判红：保护措施失效导致敞开，比漏检更危险。
    assert_eq!(policy["probe"]["unknown_media_is_red"], true);
    assert_eq!(policy["probe"]["fail_closed"], true);

    let envs = policy["env_placements"]
        .as_array()
        .expect("env_placements 必须是数组");
    assert!(!envs.is_empty(), "一个落点都不管等于没有策略");
    for item in envs {
        for key in ["name", "kind", "default_when_unset"] {
            assert!(item.get(key).is_some(), "env_placements 条目缺少 {key}");
        }
    }

    // 源码树豁免必须带理由，否则豁免就是白送的后门。
    assert_eq!(policy["scope"]["source_checkout_exempt"], true);
    assert!(
        policy["scope"]["source_checkout_reason"]
            .as_str()
            .is_some_and(|reason| !reason.trim().is_empty()),
        "豁免必须写明理由"
    );

    assert_eq!(
        policy["enforcement"]["contract_test"],
        "crates/trit-host/tests/agent_policy.rs"
    );
    assert_eq!(policy["enforcement"]["human_doc"], "docs/DISK-POLICY.md");
    assert_eq!(
        policy["enforcement"]["manifest_binding"],
        "docs/agent-model-manifest.json#disk_policy"
    );
    for key in ["machine_gate", "pre_commit"] {
        let rel = policy["enforcement"][key]
            .as_str()
            .unwrap_or_else(|| panic!("enforcement.{key} 缺失"));
        assert!(
            repo_root().join(rel).is_file(),
            "enforcement.{key} 指向的 {rel} 必须存在"
        );
    }

    // 同级负载扫描：登记名单之外的散落产物目录必须在口径里，且必须带理由。
    let siblings = &policy["unregistered_load_dirs"];
    assert_eq!(
        siblings["scan"], true,
        "同级负载扫描关掉就等于门只看得见 git worktree 名单里的目录"
    );
    let sweeps = strings(
        &siblings["sweep_roots"],
        "unregistered_load_dirs.sweep_roots",
    );
    assert!(
        sweeps.iter().any(|item| item == "<root>/.."),
        "必须扫仓库的同级目录：散落负载最常出现在那里"
    );
    assert!(
        sweeps.iter().any(|item| item == "<volume-root>"),
        "必须按盘图扫每个卷根：在策略里钉盘符，换台机器钉住的就是错盘符"
    );
    let patterns = strings(
        &siblings["name_patterns"],
        "unregistered_load_dirs.name_patterns",
    );
    assert!(
        !patterns.iter().any(|item| item == "*"),
        "名单里出现裸 `*` 会把整台机器的目录都算成候选：判定要收窄到负载形状"
    );
    assert!(
        patterns.iter().any(|item| item == "<repo-name>*"),
        "必须按仓库名匹配同级目录，不能把别人项目的源码算成本仓负载"
    );
    assert!(
        !strings(
            &siblings["load_marker_dirs"],
            "unregistered_load_dirs.load_marker_dirs"
        )
        .is_empty(),
        "没有产物标记目录可看，就无法区分负载与另一份源码"
    );
    for key in ["rule", "why", "detected_by"] {
        assert!(
            siblings[key]
                .as_str()
                .is_some_and(|text| !text.trim().is_empty()),
            "unregistered_load_dirs.{key} 必须写明"
        );
    }
}

/// 夹具策略：只改同级扫描的扫描根与名单，让判定落在受控目录上。真实机器上的同级
/// 目录会变，口径测试不能依赖它。
fn sibling_policy(root: &std::path::Path, sweeps: &[&str], scan: bool) -> PathBuf {
    let mut policy = json("docs/agent-disk-policy.json");
    policy["unregistered_load_dirs"]["sweep_roots"] = serde_json::json!(sweeps);
    policy["unregistered_load_dirs"]["name_patterns"] =
        serde_json::json!(["<repo-name>*", "*cargo-target*", "*-build", "*-notes"]);
    policy["unregistered_load_dirs"]["scan"] = serde_json::json!(scan);
    let path = root.join("disk-policy-fixture.json");
    std::fs::write(&path, serde_json::to_string(&policy).unwrap()).unwrap();
    path
}

/// 只关掉同级扫描的策略夹具。另外三条测的是「环境变量」与「仓库声明」两条腿，
/// 拿真实策略跑会把整机目录列一遍（实测 3.3 万个），既慢又让结论随宿主机变。
fn policy_without_sibling_scan(root: &std::path::Path) -> PathBuf {
    let mut policy = json("docs/agent-disk-policy.json");
    policy["unregistered_load_dirs"]["scan"] = serde_json::json!(false);
    let path = root.join("disk-policy-no-sibling.json");
    std::fs::write(&path, serde_json::to_string(&policy).unwrap()).unwrap();
    path
}

/// 夹具盘图。除了 `C` 与 `/`，还必须带上临时目录**真正**所在的那个卷键：
/// 把 `TMPDIR` 指到别的盘（本项目交付时就这么干）会让夹具路径归不到卷，
/// 「认不出所在卷」把红绿两头都污染成红。
fn sibling_map(root: &std::path::Path, media: &str, rotational: bool, is_system: bool) -> PathBuf {
    let text = root.display().to_string();
    let chars: Vec<char> = text.chars().collect();
    let temp_key = if chars.len() >= 2 && chars[1] == ':' {
        chars[0].to_ascii_uppercase().to_string()
    } else {
        "/".to_owned()
    };
    let entry =
        serde_json::json!({ "media": media, "rotational": rotational, "is_system": is_system });
    let mut volumes = serde_json::Map::new();
    for key in ["C", "/", temp_key.as_str()] {
        volumes.insert(key.to_owned(), entry.clone());
    }
    let map = serde_json::Value::Object(serde_json::Map::from_iter([(
        "volumes".to_owned(),
        serde_json::Value::Object(volumes),
    )]));
    let path = root.join("disk-map.json");
    std::fs::write(&path, serde_json::to_string(&map).unwrap()).unwrap();
    path
}

fn sibling_args<'a>(policy: &'a std::path::Path, map: &'a std::path::Path) -> Vec<&'a str> {
    vec![
        "--check",
        "--json",
        "--policy",
        policy.to_str().unwrap(),
        "--disk-map",
        map.to_str().unwrap(),
    ]
}

/// 反证：仓库之外散落的构建目录落在机械盘 / 系统卷上必须被逐条点名；同一夹具换成
/// SSD 非系统卷后一条都不该再出现。三点要钉住：
/// - 「命中名字」与「真是负载」是两步判定——命中名单但装着源码的目录不许点名；
/// - 仓库根自己不许被重复计入（否则同一条落点算两次，读数说不清是谁判的）；
/// - 点名走**警告**档、不进 `problems`：既成事实拦不住本次提交，只会逼人找绕过开关。
#[test]
fn disk_gate_flags_unregistered_sibling_load() {
    let outer = trit_test_support::TempDir::new("disk-sibling").unwrap();
    let root = outer.join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(outer.join("cargo-target-loose")).unwrap();
    std::fs::create_dir_all(outer.join("repo-build/target")).unwrap();
    std::fs::create_dir_all(outer.join("repo-notes/src")).unwrap();
    std::fs::create_dir_all(outer.join("unrelated")).unwrap();
    // 仓库根就在 `<root>/..` 里，而且带着产物目录：同级扫描必须跳过它，
    // 否则同一条落点被算两次，读数就说不清是谁判的红。
    std::fs::create_dir_all(root.join("target")).unwrap();

    let policy_path = sibling_policy(outer.path(), &["<root>/.."], true);
    let names: Vec<String> = json("docs/agent-disk-policy.json")["env_placements"]
        .as_array()
        .expect("env_placements 必须是数组")
        .iter()
        .filter_map(|item| item["name"].as_str().map(str::to_owned))
        .collect();

    let red_map = sibling_map(outer.path(), "HDD", true, true);
    let red = run_gate(
        "scripts/disk_policy_scan.py",
        &root,
        &sibling_args(&policy_path, &red_map),
        &names,
    );
    let report = gate_report(&red);
    let warnings = warnings_of(&report);
    for name in ["cargo-target-loose", "repo-build"] {
        assert!(
            warnings.iter().any(|item| item.contains(name)),
            "同级负载必须被点名 {name}：{warnings:?}"
        );
    }
    assert!(
        warnings.iter().any(|item| item.contains("机械盘")),
        "点名要写清坏在哪个盘：{warnings:?}"
    );
    assert!(
        warnings.iter().all(|item| !item.contains("repo-notes")),
        "只命中名字、装着源码的同级目录不是负载，不许点名：{warnings:?}"
    );
    let problems = problems_of(&report);
    assert!(
        problems.iter().all(|item| !item.contains("sibling:")),
        "散落负载是既成事实，拦本次提交只会逼人绕门：{problems:?}"
    );
    let flagged: Vec<String> = report["placements"]
        .as_array()
        .expect("placements 必须是数组")
        .iter()
        .filter(|item| item["kind"] == "unregistered-load")
        .filter_map(|item| item["source"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        flagged.len(),
        2,
        "同级负载只该点两条，且不含仓库根：{flagged:?}"
    );

    let scan = &report["sibling_scan"];
    assert_eq!(scan["enabled"], true, "扫描开关状态必须报出来：{report}");
    assert!(
        scan["listed"].as_u64().unwrap_or(0) >= 5,
        "列到的同级目录数不对，扫描可能根本没跑：{scan}"
    );
    assert_eq!(
        scan["matched"], 3,
        "命中名单的候选应该是 3 个（仓库根已被跳过），少了就是名单没生效：{scan}"
    );
    assert_eq!(
        scan["flagged"], 2,
        "认定为负载的条数必须与点名条数一致：{scan}"
    );

    let green_map = sibling_map(outer.path(), "SSD", false, false);
    let green = run_gate(
        "scripts/disk_policy_scan.py",
        &root,
        &sibling_args(&policy_path, &green_map),
        &names,
    );
    let green_report = gate_report(&green);
    assert_eq!(
        green_report["ok"], true,
        "同一夹具换成 SSD 非系统卷后应转绿：{green_report}"
    );
    assert_eq!(
        green_report["sibling_scan"]["matched"], 3,
        "转绿必须是因为盘对了，不是因为没扫到：{green_report}"
    );
    assert_eq!(
        green_report["sibling_scan"]["flagged"], 0,
        "盘对了就不该再点名任何同级目录：{green_report}"
    );
}

/// `<volume-root>` 必须真的展开成盘图里的卷。把它当普通路径丢掉，扫描就只剩仓库
/// 同级一处，卷根上那些 `cargo-target` 永远看不见。
#[test]
fn disk_gate_expands_volume_root_placeholder_for_sibling_scan() {
    let outer = trit_test_support::TempDir::new("disk-volume-root").unwrap();
    let root = outer.join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let policy_path = sibling_policy(outer.path(), &["<volume-root>"], true);
    let map = sibling_map(outer.path(), "SSD", false, false);
    let output = run_gate(
        "scripts/disk_policy_scan.py",
        &root,
        &sibling_args(&policy_path, &map),
        &[],
    );
    let report = gate_report(&output);
    let scan = &report["sibling_scan"];
    assert!(
        scan["roots"].as_u64().unwrap_or(0) >= 1,
        "卷根必须被展开成可扫的目录：{scan}"
    );
    assert!(
        scan["listed"].as_u64().unwrap_or(0) > 0,
        "卷根一个目录都没列到，说明展开出来的路径不存在：{scan}"
    );
}

/// `scan: false` 必须真的关掉扫描，并在报告里看得见关了多少：把开关当摆设的改动
/// 与忽略开关的改动都要被抓到。
#[test]
fn disk_gate_reports_sibling_scan_as_disabled_when_policy_says_so() {
    let outer = trit_test_support::TempDir::new("disk-sibling-off").unwrap();
    let root = outer.join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(outer.join("cargo-target-loose")).unwrap();
    let policy_path = sibling_policy(outer.path(), &["<root>/.."], false);
    let map = sibling_map(outer.path(), "HDD", true, true);
    let output = run_gate(
        "scripts/disk_policy_scan.py",
        &root,
        &sibling_args(&policy_path, &map),
        &[],
    );
    let report = gate_report(&output);
    assert_eq!(report["sibling_scan"]["enabled"], false, "{report}");
    assert_eq!(report["sibling_scan"]["matched"], 0, "{report}");
    assert_eq!(report["sibling_scan"]["flagged"], 0, "{report}");
    assert!(
        problems_of(&report)
            .iter()
            .chain(warnings_of(&report).iter())
            .all(|item| !item.contains("cargo-target-loose")),
        "开关关了就不该再提它：{report}"
    );
}

#[test]
fn manifest_binds_disk_and_git_policies() {
    let manifest = json("docs/agent-model-manifest.json");

    let disk = &manifest["disk_policy"];
    assert_eq!(disk["contract"], "docs/agent-disk-policy.json");
    assert_eq!(disk["schema"], "trit.agent-disk-policy/v1");
    assert_eq!(disk["machine_gate"], "scripts/disk_policy_scan.py");
    assert_eq!(disk["human_doc"], "docs/DISK-POLICY.md");
    assert_eq!(
        disk["conformance_test"],
        "crates/trit-host/tests/agent_policy.rs"
    );

    let git_policy = &manifest["git_policy"];
    assert_eq!(git_policy["contract"], "docs/agent-git-policy.json");
    assert_eq!(git_policy["schema"], "trit.agent-git-policy/v1");
    assert_eq!(git_policy["machine_gate"], "scripts/git_policy_scan.py");
    // 判定者不能只有本机钩子：契约要点名服务端那一遍，换台机器才不会退化成建议。
    assert_eq!(
        git_policy["ci_gate"],
        ".github/workflows/git-policy-check.yml"
    );
    assert_eq!(git_policy["human_doc"], "docs/GIT-POLICY.md");
    // 身份与厂商标识只有一处判定；这里再判一遍就是策略分叉。
    let delegates = strings(&git_policy["delegates_to"], "git_policy.delegates_to");
    assert!(
        delegates
            .iter()
            .any(|item| item.contains("copyright-guard")),
        "git 策略必须把身份判定委托给全局护栏：{delegates:?}"
    );

    for rel in [
        "docs/agent-disk-policy.json",
        "docs/DISK-POLICY.md",
        "docs/agent-git-policy.json",
        "docs/GIT-POLICY.md",
        "scripts/disk_policy_scan.py",
        "scripts/git_policy_scan.py",
    ] {
        assert!(repo_root().join(rel).is_file(), "{rel} 必须存在");
    }
}

#[test]
fn disk_policy_doc_states_the_rule() {
    let text = read("docs/DISK-POLICY.md");
    assert!(text.contains("系统卷"), "文档必须点名系统卷");
    assert!(text.contains("机械盘"), "文档必须点名机械盘");
    assert!(
        text.contains("python scripts/disk_policy_scan.py --check"),
        "文档必须给出可执行的检查命令"
    );
    assert!(text.contains("模型无关"), "文档必须写明策略与模型无关");
}

#[test]
fn git_policy_doc_states_the_rule() {
    let text = read("docs/GIT-POLICY.md");
    assert!(text.contains("分支"), "文档必须讲分支命名");
    assert!(text.contains("提交信息"), "文档必须讲提交信息");
    assert!(text.contains("人工判定"), "机器判不了的规则必须标明由谁判");
    assert!(
        text.contains("python scripts/git_policy_scan.py --check"),
        "文档必须给出可执行的检查命令"
    );
}

/// 门必须真的接上并能跑：报告结构齐全。不在这里断言绿——本机落点是否合规由门自己判，
/// 写成断言会让 CI 在别人的机器上假红。
#[test]
fn disk_and_git_gates_report_json_on_this_tree() {
    for script in ["scripts/disk_policy_scan.py", "scripts/git_policy_scan.py"] {
        let output = run_gate(script, &repo_root(), &["--check", "--json"], &[]);
        let report = gate_report(&output);
        assert!(
            report.get("ok").is_some(),
            "{script} 的报告必须带 ok：{report}"
        );
        let _ = problems_of(&report);
    }
}

/// 反证：把仓库显式声明的产物落点指到系统卷 + 机械盘上必须判红；
/// 同一夹具换成 SSD 非系统卷后转绿（证明红不是「夹具本身不合法」的假红）。
#[test]
fn disk_gate_flags_system_volume_and_rotational_disk() {
    let policy = json("docs/agent-disk-policy.json");
    let names: Vec<String> = policy["env_placements"]
        .as_array()
        .expect("env_placements 必须是数组")
        .iter()
        .filter_map(|item| item["name"].as_str().map(str::to_owned))
        .collect();
    let root = trit_test_support::TempDir::new("disk-gate").unwrap();
    let policy_path = policy_without_sibling_scan(root.path());
    std::fs::create_dir_all(root.join(".cargo")).unwrap();
    // Windows 按盘符归卷，非 Windows 按挂载点归卷；两条路径都要落在夹具的盘图里。
    let declared = if cfg!(windows) {
        "C:/trit-disk-fixture".to_owned()
    } else {
        root.path().display().to_string()
    };
    std::fs::write(
        root.join(".cargo/config.toml"),
        format!(concat!("[build]\n", "target-dir = ", "\"{}\"\n"), declared),
    )
    .unwrap();

    let map_path = root.join("disk-map.json");
    let write_map = |media: &str, rotational: bool, is_system: bool| {
        let map = serde_json::json!({
            "volumes": {
                "C": { "media": media, "rotational": rotational, "is_system": is_system },
                "/": { "media": media, "rotational": rotational, "is_system": is_system },
            }
        });
        std::fs::write(&map_path, serde_json::to_string(&map).unwrap()).unwrap();
    };

    write_map("HDD", true, true);
    let red = run_gate(
        "scripts/disk_policy_scan.py",
        root.path(),
        &[
            "--check",
            "--json",
            "--policy",
            policy_path.to_str().unwrap(),
            "--disk-map",
            map_path.to_str().unwrap(),
        ],
        &names,
    );
    assert!(!red.status.success(), "系统卷 + 机械盘必须判红");
    let report = gate_report(&red);
    let problems = problems_of(&report);
    assert!(
        problems.iter().any(|item| item.contains("系统卷")),
        "红的原因必须点名系统卷：{report}"
    );
    assert!(
        problems.iter().any(|item| item.contains("机械盘")),
        "红的原因必须点名机械盘：{report}"
    );

    write_map("SSD", false, false);
    let green = run_gate(
        "scripts/disk_policy_scan.py",
        root.path(),
        &[
            "--check",
            "--json",
            "--policy",
            policy_path.to_str().unwrap(),
            "--disk-map",
            map_path.to_str().unwrap(),
        ],
        &names,
    );
    let report = gate_report(&green);
    assert_eq!(report["ok"], true, "换成 SSD 非系统卷后应转绿：{report}");
}

/// 仓库声明的相对 `target-dir` 必须按仓库根解析。按进程 cwd 解析的话，同一个仓库
/// 换个目录跑门就得出不同结论——这是实测出来的：别人的仓库会因此被判到不相干的盘上。
#[test]
fn disk_gate_resolves_repo_declared_relative_target_dir_against_the_root() {
    let root = trit_test_support::TempDir::new("disk-relative").unwrap();
    let policy_path = policy_without_sibling_scan(root.path());
    std::fs::create_dir_all(root.join(".cargo")).unwrap();
    std::fs::write(
        root.join(".cargo/config.toml"),
        concat!("[build]\n", "target-dir = ", "\"build-out\"\n"),
    )
    .unwrap();
    let map_path = root.join("disk-map.json");
    let map = serde_json::json!({
        "volumes": {
            "C": { "media": "SSD", "rotational": false, "is_system": false },
            "/": { "media": "SSD", "rotational": false, "is_system": false },
        }
    });
    std::fs::write(&map_path, serde_json::to_string(&map).unwrap()).unwrap();

    let output = run_gate(
        "scripts/disk_policy_scan.py",
        root.path(),
        &[
            "--check",
            "--json",
            "--policy",
            policy_path.to_str().unwrap(),
            "--disk-map",
            map_path.to_str().unwrap(),
        ],
        &[],
    );
    let report = gate_report(&output);
    let entry = report["placements"]
        .as_array()
        .expect("placements 必须是数组")
        .iter()
        .find(|item| {
            item["source"]
                .as_str()
                .is_some_and(|source| source.contains("target-dir"))
        })
        .unwrap_or_else(|| panic!("没判到仓库声明的落点：{report}"));
    let path = entry["path"]
        .as_str()
        .expect("落点必须有路径")
        .to_lowercase();
    let normalize = |text: &str| text.replace('\\', "/");
    assert!(
        normalize(&path).ends_with("build-out"),
        "相对落点没解析成绝对路径：{report}"
    );
    assert!(
        !normalize(&path).starts_with(&normalize(&env!("CARGO_MANIFEST_DIR").to_lowercase())),
        "相对落点被按进程 cwd 解析了：{report}"
    );
}

/// 盘型认不出来必须判红：查不到不等于没问题。
#[test]
fn disk_gate_treats_unknown_media_as_red() {
    let root = trit_test_support::TempDir::new("disk-unknown").unwrap();
    let policy_path = policy_without_sibling_scan(root.path());
    std::fs::create_dir_all(root.join(".cargo")).unwrap();
    let declared = if cfg!(windows) {
        "C:/trit-disk-fixture".to_owned()
    } else {
        root.path().display().to_string()
    };
    std::fs::write(
        root.join(".cargo/config.toml"),
        format!(concat!("[build]\n", "target-dir = ", "\"{}\"\n"), declared),
    )
    .unwrap();
    let map_path = root.join("disk-map.json");
    let map = serde_json::json!({
        "volumes": {
            "C": { "media": "Unspecified" },
            "/": { "media": "Unspecified" },
        }
    });
    std::fs::write(&map_path, serde_json::to_string(&map).unwrap()).unwrap();

    let output = run_gate(
        "scripts/disk_policy_scan.py",
        root.path(),
        &[
            "--check",
            "--json",
            "--policy",
            policy_path.to_str().unwrap(),
            "--disk-map",
            map_path.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!output.status.success(), "盘型认不出来必须判红");
    let report = gate_report(&output);
    assert!(
        problems_of(&report)
            .iter()
            .any(|item| item.contains("无法证明")),
        "红的原因必须说明是盘型认不出：{report}"
    );
}

// --------------------------------------------------------------------------- git 规范

#[test]
fn git_policy_is_well_formed() {
    let policy = json("docs/agent-git-policy.json");
    assert_eq!(policy["schema"], "trit.agent-git-policy/v1");

    let protected = strings(&policy["branch"]["protected"], "branch.protected");
    for name in ["main", "master", "develop"] {
        assert!(
            protected.iter().any(|item| item == name),
            "受保护分支必须包含 {name}"
        );
    }
    assert!(
        policy["branch"]["pattern"]
            .as_str()
            .is_some_and(|p| !p.is_empty()),
        "分支命名必须有成文正则"
    );

    let message = &policy["commit_message"];
    assert_eq!(message["subject_max_chars"], 72);
    assert_eq!(message["subject_must_not_be_empty"], true);
    assert_eq!(message["body_separated_by_blank_line"], true);
    // 提交信息要什么语言必须来自语言策略，不在这里再写一份「必须中文」。
    assert_eq!(
        message["locale_source"],
        "docs/agent-language-policy.json#default_locale"
    );
    // 合桩豁免只能来自契约：脚本里硬编码一份，策略就分叉了。
    let stub = &message["machine_generated_merge_stub"];
    assert!(
        nonempty(&stub["subject_pattern"]),
        "GitHub 合桩提交的首行形态必须写进策略：{stub}"
    );
    assert_eq!(
        stub["min_parents"], 2,
        "豁免只认多父的真合桩，单父提交不许借这个形状漏判"
    );
    assert!(
        nonempty(&stub["detected_by"]),
        "豁免由谁执行必须点名：{stub}"
    );

    assert_eq!(policy["tracked_artifacts"]["forbidden"], true);
    assert_eq!(
        policy["tracked_artifacts"]["dir_list_source"],
        "docs/agent-disk-policy.json#worktree_artifact_dirs"
    );

    // 机器判不了的规则必须标明由谁判，否则就是没人执行的规范。
    let manual = policy["manual_rules"]
        .as_array()
        .expect("manual_rules 必须是数组");
    assert!(!manual.is_empty());
    for item in manual {
        for key in ["id", "rule", "why", "judged_by"] {
            assert!(item.get(key).is_some(), "manual_rules 条目缺少 {key}");
        }
    }

    // 身份 / 推送 / 密钥三类判定只有一处来源。
    let scope = &policy["scope"];
    assert!(
        scope["identity_and_vendor_rules"]
            .as_str()
            .is_some_and(|text| text.contains("copyright-guard")),
        "身份判定必须委托给全局护栏"
    );
    assert!(
        scope["push_and_history_rules"]
            .as_str()
            .is_some_and(|text| text.contains("AGENTS.md")),
        "推送与历史判定必须委托给全局规则"
    );

    assert_eq!(
        policy["enforcement"]["contract_test"],
        "crates/trit-host/tests/agent_policy.rs"
    );
    assert_eq!(policy["enforcement"]["human_doc"], "docs/GIT-POLICY.md");
    assert_eq!(
        policy["enforcement"]["manifest_binding"],
        "docs/agent-model-manifest.json#git_policy"
    );
    for key in ["machine_gate", "pre_commit"] {
        let rel = policy["enforcement"][key]
            .as_str()
            .unwrap_or_else(|| panic!("enforcement.{key} 缺失"));
        assert!(
            repo_root().join(rel).is_file(),
            "enforcement.{key} 指向的 {rel} 必须存在"
        );
    }
}

fn fixture_commit(root: &std::path::Path, message: &str) {
    git(
        root,
        &[
            "-c",
            "user.name=git 门夹具",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            message,
        ],
    );
}

/// 反证：中文分支名 + 英文提交信息 + 被跟踪的构建产物，三条路径必须各自判红并点名；
/// 全部改对后转绿（证明红不是「夹具本身不合法」的假红）。
#[test]
fn git_gate_flags_branch_message_and_tracked_artifacts() {
    let root = trit_test_support::TempDir::new("git-gate").unwrap();
    std::fs::create_dir_all(root.join("docs")).unwrap();
    for rel in [
        "docs/agent-git-policy.json",
        "docs/agent-disk-policy.json",
        "docs/agent-language-policy.json",
    ] {
        std::fs::copy(repo_root().join(rel), root.join(rel)).unwrap();
    }
    std::fs::create_dir_all(root.join("target")).unwrap();
    std::fs::write(root.join("target/a.bin"), "夹具产物\n").unwrap();

    git(root.path(), &["init", "--quiet"]);
    // 夹具必须自备钩子目录：全局 core.hooksPath 里的身份守卫会拒掉占位作者，
    // 于是这个测试在装了全局钩子的机器上必然红，与被测的判定逻辑无关。
    git(
        root.path(),
        &["config", "core.hooksPath", ".no-hooks-fixture"],
    );
    git(
        root.path(),
        &["symbolic-ref", "HEAD", "refs/heads/我的分支"],
    );
    git(root.path(), &["add", "-A"]);
    fixture_commit(root.path(), "初始化夹具");

    let message_path = root.join("COMMIT_EDITMSG");
    std::fs::write(&message_path, concat!("fix ", "the ", "thing\n")).unwrap();

    let red = run_gate(
        "scripts/git_policy_scan.py",
        root.path(),
        &[
            "--check",
            "--json",
            "--message-file",
            message_path.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!red.status.success(), "三条违规必须判红");
    let report = gate_report(&red);
    let problems = problems_of(&report);
    assert!(
        problems.iter().any(|item| item.contains("分支名")),
        "红的原因必须点名分支名：{report}"
    );
    assert!(
        problems.iter().any(|item| item.contains("没有任何中文")),
        "红的原因必须点名提交信息语言：{report}"
    );
    assert!(
        problems
            .iter()
            .any(|item| item.contains("构建产物被 git 跟踪")),
        "红的原因必须点名被跟踪的产物：{report}"
    );

    git(
        root.path(),
        &["symbolic-ref", "HEAD", "refs/heads/fix/login-redirect"],
    );
    git(root.path(), &["rm", "--cached", "--quiet", "-r", "target"]);
    std::fs::write(&message_path, "修好登录跳转\n").unwrap();

    let green = run_gate(
        "scripts/git_policy_scan.py",
        root.path(),
        &[
            "--check",
            "--json",
            "--message-file",
            message_path.to_str().unwrap(),
        ],
        &[],
    );
    let report = gate_report(&green);
    assert_eq!(report["ok"], true, "全部改对后应转绿：{report}");
}

/// 全局安装场景：被检查的仓库里一个策略文件都没有，策略从 `--policy` 指过去。
/// 这时门必须照样判出被跟踪的产物与提交信息语言，否则全局装完对别的仓库就是摆设。
#[test]
fn git_gate_judges_a_repo_without_its_own_policy_files() {
    let root = trit_test_support::TempDir::new("git-global").unwrap();
    std::fs::create_dir_all(root.join("target")).unwrap();
    std::fs::write(root.join("target/a.bin"), "夹具产物\n").unwrap();
    git(root.path(), &["init", "--quiet"]);
    git(
        root.path(),
        &["config", "core.hooksPath", ".no-hooks-fixture"],
    );
    git(root.path(), &["symbolic-ref", "HEAD", "refs/heads/main"]);
    git(root.path(), &["add", "-A"]);
    fixture_commit(root.path(), "初始化夹具");

    let policy_path = repo_root().join("docs/agent-git-policy.json");
    let message_path = root.join("COMMIT_EDITMSG");
    std::fs::write(&message_path, concat!("fix ", "the ", "thing\n")).unwrap();

    let red = run_gate(
        "scripts/git_policy_scan.py",
        root.path(),
        &[
            "--check",
            "--json",
            "--policy",
            policy_path.to_str().unwrap(),
            "--message-file",
            message_path.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!red.status.success(), "全局策略下违规必须判红");
    let report = gate_report(&red);
    let problems = problems_of(&report);
    assert!(
        problems
            .iter()
            .any(|item| item.contains("构建产物被 git 跟踪")),
        "策略目录回退没生效，产物判定丢了：{report}"
    );
    assert!(
        problems.iter().any(|item| item.contains("没有任何中文")),
        "策略目录回退没生效，语言判定丢了：{report}"
    );
}

/// 提交信息首行超长、以句号结尾、与正文之间没有空行，都必须判红。
#[test]
fn git_gate_flags_message_shape() {
    let root = trit_test_support::TempDir::new("git-message").unwrap();
    std::fs::create_dir_all(root.join("docs")).unwrap();
    for rel in [
        "docs/agent-git-policy.json",
        "docs/agent-disk-policy.json",
        "docs/agent-language-policy.json",
    ] {
        std::fs::copy(repo_root().join(rel), root.join(rel)).unwrap();
    }
    git(root.path(), &["init", "--quiet"]);
    git(
        root.path(),
        &["config", "core.hooksPath", ".no-hooks-fixture"],
    );
    git(root.path(), &["symbolic-ref", "HEAD", "refs/heads/main"]);

    let message_path = root.join("COMMIT_EDITMSG");
    let long_subject = format!("{}\n", "把提交信息首行写得非常长".repeat(8));
    std::fs::write(&message_path, long_subject).unwrap();
    let red = run_gate(
        "scripts/git_policy_scan.py",
        root.path(),
        &[
            "--check",
            "--json",
            "--message-file",
            message_path.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!red.status.success(), "超长首行必须判红");
    let report = gate_report(&red);
    assert!(
        problems_of(&report)
            .iter()
            .any(|item| item.contains("超过上限")),
        "红的原因必须点名超长：{report}"
    );

    std::fs::write(&message_path, "修好登录跳转。\n正文紧跟首行\n").unwrap();
    let red = run_gate(
        "scripts/git_policy_scan.py",
        root.path(),
        &[
            "--check",
            "--json",
            "--message-file",
            message_path.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!red.status.success(), "句号结尾与正文未空行必须判红");
    let report = gate_report(&red);
    let problems = problems_of(&report);
    assert!(
        problems.iter().any(|item| item.contains("结尾")),
        "红的原因必须点名句号结尾：{report}"
    );
    assert!(
        problems.iter().any(|item| item.contains("空行")),
        "红的原因必须点名正文未空行：{report}"
    );
}

/// 读 git 的标准输出：夹具要拿自己的提交号当合并形态的生效点。
fn git_text(root: &std::path::Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("跑不了 git：{error}"));
    assert!(
        output.status.success(),
        "git {args:?} 失败：{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// 合并形态契约必须写全：口径、判据、生效点。没有生效点就判不了「之后有没有人破坏口径」。
#[test]
fn git_policy_declares_merge_commit_and_anchor() {
    let policy = json("docs/agent-git-policy.json");
    let section = &policy["merge_method"];
    assert_eq!(
        section["value"].as_str(),
        Some("merge-commit"),
        "PR 只能用 merge commit 合入：{section}"
    );
    assert!(
        nonempty(&section["squash_subject_marker"]),
        "squash 的判据必须写进策略，不能只写在脚本里：{section}"
    );
    let anchor = section["enforced_from_commit"].as_str().unwrap_or_default();
    assert!(
        anchor.len() == 40 && anchor.chars().all(|c| c.is_ascii_hexdigit()),
        "生效点必须是完整提交号，分支名与日期都会随历史漂移：{anchor}"
    );
}

#[test]
fn git_policy_doc_states_the_merge_method() {
    let text = read("docs/GIT-POLICY.md");
    assert!(text.contains("merge commit"), "文档必须写明合入形态");
    assert!(
        text.contains("gh pr merge"),
        "文档必须给出可执行的合并命令：{text}"
    );
    assert!(
        text.contains("rebase 合入同样违反"),
        "机器认不出 rebase 这件事必须写进「人工判定」清单，不许装作判得了"
    );
}

/// 反证：主干首父链上出现 squash 合入的 PR 必须点名；同一夹具换成真合并就转绿
/// （证明红不是「夹具本身不合法」的假红）。
#[test]
fn git_gate_flags_a_squashed_pr_merge() {
    let root = trit_test_support::TempDir::new("git-merge-shape").unwrap();
    std::fs::create_dir_all(root.join("docs")).unwrap();
    for rel in [
        "docs/agent-git-policy.json",
        "docs/agent-disk-policy.json",
        "docs/agent-language-policy.json",
    ] {
        std::fs::copy(repo_root().join(rel), root.join(rel)).unwrap();
    }
    git(root.path(), &["init", "--quiet"]);
    git(
        root.path(),
        &["config", "core.hooksPath", ".no-hooks-fixture"],
    );
    git(root.path(), &["symbolic-ref", "HEAD", "refs/heads/main"]);
    std::fs::write(root.join("note.md"), "夹具主干说明\n").unwrap();
    git(root.path(), &["add", "-A"]);
    fixture_commit(root.path(), "初始化夹具");
    let anchor = git_text(root.path(), &["rev-parse", "HEAD"]);

    let policy_path = root.join("docs/agent-git-policy.json");
    let set_anchor = || {
        let mut policy: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&policy_path).unwrap()).unwrap();
        policy["merge_method"]["enforced_from_commit"] = serde_json::json!(anchor);
        std::fs::write(&policy_path, serde_json::to_string(&policy).unwrap()).unwrap();
    };
    set_anchor();

    std::fs::write(root.join("squashed.md"), "被压缩掉的改动\n").unwrap();
    git(root.path(), &["add", "-A"]);
    fixture_commit(root.path(), "批量改动 (#9)");

    let red = run_gate(
        "scripts/git_policy_scan.py",
        root.path(),
        &["--check", "--json"],
        &[],
    );
    assert!(!red.status.success(), "squash 合进主干必须判红");
    let report = gate_report(&red);
    assert!(
        problems_of(&report)
            .iter()
            .any(|item| item.contains("squash 合入")),
        "红的原因必须点名 squash：{report}"
    );

    git(root.path(), &["reset", "--hard", &anchor]);
    // reset 会把策略文件还原成仓库里那份（生效点还是本仓的提交号），必须重新钉到夹具的号上。
    set_anchor();
    git(root.path(), &["checkout", "-q", "-b", "feat/fixture-side"]);
    std::fs::write(root.join("side.md"), "分支改动\n").unwrap();
    git(root.path(), &["add", "-A"]);
    fixture_commit(root.path(), "夹具分支改动");
    git(root.path(), &["checkout", "-q", "main"]);
    git(
        root.path(),
        &[
            "-c",
            "user.name=git 门夹具",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "merge",
            "--no-ff",
            "-q",
            "-m",
            "并入夹具分支 (#10)",
            "feat/fixture-side",
        ],
    );

    let green = run_gate(
        "scripts/git_policy_scan.py",
        root.path(),
        &["--check", "--json"],
        &[],
    );
    let report = gate_report(&green);
    assert_eq!(report["ok"], true, "真合并（两个父提交）不该判红：{report}");
    assert_eq!(
        report["checked"]["merge_nodes"].as_u64(),
        Some(1),
        "首父链上必须真数到这个合并节点，否则绿是空转出来的：{report}"
    );
}

/// 接线断言：夹具证明门脚本本身判得对，证明不了 CI 在跑它。这里判「工作流真的调了
/// git 规范门，并且带齐判定所需的参数」——少带一个参数，对应那一项就静默变成没得判。
#[test]
fn ci_workflow_wires_the_git_gate() {
    let workflow = read(".github/workflows/git-policy-check.yml");
    assert!(
        workflow.contains("scripts/git_policy_scan.py") && workflow.contains("--check"),
        "CI 必须跑 git 规范门本体，且带 --check（不带就只打印不拦人）"
    );
    assert!(
        workflow.contains("fetch-depth: 0"),
        "浅克隆读不到首父链与生效点 anchor，合入形态会退化成一条警告"
    );
    assert!(
        workflow.contains("--branch"),
        "CI 上 HEAD 是 detached，不喂分支名等于没判分支命名"
    );
    assert!(
        workflow.contains("--range"),
        "不显式给范围就退回 @{{u}}..HEAD，而 CI 检出没有上游 → 一条提交信息都不判"
    );
    assert!(
        workflow.contains("machine_generated_merge_stub"),
        "PR 检出的是 GitHub 的合桩 ref，豁免口径要在 workflow 里留字，否则下一个人会把范围改成 PR 头提交"
    );
    assert!(
        workflow.contains("pull_request:"),
        "必需检查必须在 PR 上上报；只在 push 上跑的 job 写进台账会让 PR 永远卡死"
    );
    assert!(
        workflow.contains("name: git 规范门"),
        "job 名是稳定契约，改名必须同步台账与远端规则"
    );
    let ledger = read(".github/required-checks.txt");
    assert!(
        ledger
            .lines()
            .map(str::trim)
            .any(|line| line == "git 规范门" || line == "\"git 规范门\""),
        "job 名必须逐字进必需检查台账：{ledger}"
    );
    let policy = json("docs/agent-git-policy.json");
    assert!(
        policy["enforcement"]["ci_gate"]
            .as_str()
            .is_some_and(|text| text.contains("git-policy-check.yml")),
        "契约要把服务端判定者写进 enforcement，不然下一个人只会去找本地钩子：{}",
        policy["enforcement"]
    );
}

/// 顶层 `on:` 块的行（缩进 + 去空白后的内容），不含 `on:` 本身；块在下一个顶格键处结束。
/// 读不出块要由调用方判红——「解析不出来」不等于「没有这个问题」。
fn on_trigger_block(text: &str) -> Option<Vec<(usize, String)>> {
    let mut out = Vec::new();
    let mut inside = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if !inside {
            if trimmed == "on:" && !line.starts_with(' ') {
                inside = true;
            }
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if !line.starts_with(' ') {
            break;
        }
        out.push((line.len() - trimmed.len(), trimmed.to_string()));
    }
    inside.then_some(out)
}

/// 某个触发器有没有带过滤器（`push:` 下面是否还有更深一层）。返回 `None` 表示没写这个触发器。
/// 只认块式写法：写成 `push: { branches: [main] }` 会读成「没过滤器」⇒ 判红。这是故意 fail-closed，
/// 仓库里四份 workflow 都是块式，为一种不存在的写法加分支只会留下杀不掉的等价变异。
fn trigger_is_filtered(block: &[(usize, String)], key: &str) -> Option<bool> {
    let idx = block.iter().position(|(indent, text)| {
        *indent == 2 && text.split(':').next().unwrap_or_default().trim() == key
    })?;
    Some(match block.get(idx + 1) {
        Some((next_indent, _)) => *next_indent > 2,
        None => false,
    })
}

/// 一次推送跑两遍 CI：`push:` 不写过滤器时，PR 分支上的同一次推送会同时命中 push 与
/// pull_request，起两份一模一样的 job。2026-12-07 实测最近 33 个 sha 有 27 个中招，
/// 一份 CI 约 27 runner 分钟。更要命的是抢 macOS 队列：三个 PR 里 push 那份的
/// `test (macos-latest, stable)` 排队约 17 分钟后被判 cancelled（0 个 step 执行过），
/// 而它是必需检查——必需检查读成 cancelled，合并按钮就一直不亮。
/// 反空转：真正扫到的双触发 workflow 少于 3 份，说明口径没接上，这条不许默默绿。
#[test]
fn workflows_do_not_trigger_twice_for_one_push() {
    let dir = repo_root().join(".github/workflows");
    let mut files = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("读不到 {}：{e}", dir.display()))
        .map(|entry| entry.expect("目录项读不出来").path())
        .filter(|path| {
            matches!(
                path.extension().and_then(|s| s.to_str()),
                Some("yml") | Some("yaml")
            )
        })
        .collect::<Vec<_>>();
    files.sort();
    assert!(
        files.len() >= 4,
        "只扫到 {} 份 workflow，这条断言就是在空转",
        files.len()
    );

    let mut dual_trigger = 0_usize;
    let mut offenders = Vec::new();
    // (文件名, push 读成什么, pull_request 读成什么)；回读它才能证明解析器两个方向都判得住。
    let mut shapes: Vec<(String, Option<bool>, Option<bool>)> = Vec::new();
    for path in &files {
        let name = path
            .file_name()
            .expect("workflow 文件名读不出来")
            .to_string_lossy()
            .into_owned();
        let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("读不到 {name}：{e}"));
        let Some(block) = on_trigger_block(&text) else {
            offenders.push(format!("{name}: 读不出顶层 on: 块，不认的形状不能算合规"));
            continue;
        };
        let push = trigger_is_filtered(&block, "push");
        let pull_request = trigger_is_filtered(&block, "pull_request");
        shapes.push((name.clone(), push, pull_request));
        let Some(push_filtered) = push else { continue };
        if pull_request.is_none() {
            continue;
        }
        dual_trigger += 1;
        if !push_filtered {
            offenders.push(format!(
                "{name}: push 没写过滤器 → 同一次推送起两份同样的 job"
            ));
        }
    }

    // 解析器自己也得能判红：写松缩进阈值（裸写一律当成带过滤器）会让上面那条门永远绿。
    // ci.yml 的裸 pull_request 是块里最后一项，读不出「下一行缩进」，抓不住这类写松；
    // verified-core.yml 的 pull_request 写在 push 之前，后面紧跟兄弟键，才抓得住。
    let read_shape = |wanted: &str| -> (Option<bool>, Option<bool>) {
        shapes
            .iter()
            .find(|(name, _, _)| name == wanted)
            .map(|(_, push, pull_request)| (*push, *pull_request))
            .unwrap_or_else(|| panic!("没扫到 {wanted}，正向判定就是在空转"))
    };
    let (ci_push, ci_pull_request) = read_shape("ci.yml");
    let (git_push, _) = read_shape("git-policy-check.yml");
    let (vc_push, vc_pull_request) = read_shape("verified-core.yml");
    assert_eq!(
        ci_push,
        Some(true),
        "解析器读不出 ci.yml 的 push 过滤器，正向判定就是在空转"
    );
    assert_eq!(
        git_push,
        Some(true),
        "解析器读不出 git-policy-check.yml 的 push 过滤器：只认一份文件等于没接线"
    );
    assert_eq!(
        vc_push,
        Some(true),
        "解析器读不出 verified-core.yml 的 push 过滤器"
    );
    assert_eq!(
        ci_pull_request,
        Some(false),
        "ci.yml 的 pull_request 是裸写的；读成带过滤器说明解析器把裸写一律放行"
    );
    assert_eq!(
        vc_pull_request,
        Some(false),
        "verified-core.yml 的 pull_request 裸写在 push 之前；读成带过滤器说明缩进阈值被写松了"
    );

    assert!(
        dual_trigger >= 3,
        "只认出 {dual_trigger} 份同时写了 push 与 pull_request 的 workflow，判定口径可能歪了"
    );
    assert!(
        offenders.is_empty(),
        "双触发白烧一份 CI，还会让必需检查读成 cancelled：{offenders:?}"
    );
}

/// 反证：调用方点名要判的范围读不出来时必须判红；没传 `--range`（本机没有上游）
/// 仍只是警告——否则每个新克隆的第一次提交都会被拦住。
#[test]
fn git_gate_fails_closed_only_on_an_explicit_unreadable_range() {
    let root = trit_test_support::TempDir::new("git-range-fail-closed").unwrap();
    std::fs::create_dir_all(root.join("docs")).unwrap();
    for rel in [
        "docs/agent-git-policy.json",
        "docs/agent-disk-policy.json",
        "docs/agent-language-policy.json",
    ] {
        std::fs::copy(repo_root().join(rel), root.join(rel)).unwrap();
    }
    git(root.path(), &["init", "--quiet"]);
    git(
        root.path(),
        &["config", "core.hooksPath", ".no-hooks-fixture"],
    );
    git(root.path(), &["symbolic-ref", "HEAD", "refs/heads/main"]);
    std::fs::write(root.join("note.md"), "范围门夹具\n").unwrap();
    git(root.path(), &["add", "-A"]);
    fixture_commit(root.path(), "初始化夹具");

    let quiet = run_gate(
        "scripts/git_policy_scan.py",
        root.path(),
        &["--check", "--json"],
        &[],
    );
    let report = gate_report(&quiet);
    assert_eq!(report["ok"], true, "没有上游时该警告而不是拦人：{report}");
    assert!(
        warnings_of(&report)
            .iter()
            .any(|item| item.contains("本次不判已有提交")),
        "退回默认范围判不到时必须是看得见的警告：{report}"
    );

    let loud = run_gate(
        "scripts/git_policy_scan.py",
        root.path(),
        &[
            "--check",
            "--json",
            "--range",
            "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef..HEAD",
        ],
        &[],
    );
    assert!(
        !loud.status.success(),
        "点名要判的范围读不出来，必须判红而不是放行"
    );
    let report = gate_report(&loud);
    assert!(
        problems_of(&report)
            .iter()
            .any(|item| item.contains("读不出来")),
        "红的原因必须写明是范围读不出来：{report}"
    );
}

/// GitHub 为 `pull_request` 现造的合桩（检出的就是 `<n>/merge` ref）首行是两条完整
/// sha、92 字符、纯英文。判它等于把平台行为算到提交者头上，而这条红本地永远复现不了。
/// 三条都要钉住：豁免逐条点名、豁免只在策略声明时生效、普通提交不许借形状漏判。
#[test]
fn git_gate_skips_github_merge_stub_without_exempting_real_commits() {
    let root = trit_test_support::TempDir::new("git-merge-stub").unwrap();
    std::fs::create_dir_all(root.join("docs")).unwrap();
    for rel in [
        "docs/agent-git-policy.json",
        "docs/agent-disk-policy.json",
        "docs/agent-language-policy.json",
    ] {
        std::fs::copy(repo_root().join(rel), root.join(rel)).unwrap();
    }
    git(root.path(), &["init", "--quiet"]);
    git(
        root.path(),
        &["config", "core.hooksPath", ".no-hooks-fixture"],
    );
    git(root.path(), &["symbolic-ref", "HEAD", "refs/heads/main"]);
    std::fs::write(root.join("note.md"), "合桩夹具主干\n").unwrap();
    git(root.path(), &["add", "-A"]);
    fixture_commit(root.path(), "初始化夹具");
    let base = git_text(root.path(), &["rev-parse", "HEAD"]);

    git(root.path(), &["checkout", "-q", "-b", "side"]);
    std::fs::write(root.join("side.md"), "侧支说明\n").unwrap();
    git(root.path(), &["add", "-A"]);
    fixture_commit(root.path(), "侧支改动");
    let side = git_text(root.path(), &["rev-parse", "HEAD"]);
    git(root.path(), &["checkout", "-q", "main"]);
    let tree = git_text(root.path(), &["rev-parse", "HEAD^{tree}"]);

    // 首行照抄 GitHub 的形状：两条 sha 是载荷，Merge / into 是平台固定的连接词而非本仓散文，
    // 所以逐段拼——语言棘轮不该被平台的自动生成文案挤红。
    let stub_subject = format!("{} {} {} {}", "Merge", side, "into", base);
    let stub = git_text(
        root.path(),
        &[
            "-c",
            "user.name=合桩夹具",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit-tree",
            tree.as_str(),
            "-p",
            base.as_str(),
            "-p",
            side.as_str(),
            "-m",
            stub_subject.as_str(),
        ],
    );
    git(
        root.path(),
        &["update-ref", "refs/heads/main", stub.as_str()],
    );
    let range = format!("{base}..HEAD");
    let policy_path = root.join("docs/agent-git-policy.json");
    let policy_backup = std::fs::read_to_string(&policy_path).unwrap();

    let green = run_gate(
        "scripts/git_policy_scan.py",
        root.path(),
        &["--check", "--json", "--range", range.as_str()],
        &[],
    );
    let report = gate_report(&green);
    assert_eq!(report["ok"], true, "合桩提交是平台造的，不该判红：{report}");
    assert_eq!(
        report["checked"]["commits"], 2,
        "判定范围必须真的覆盖合桩与侧支提交：{report}"
    );
    assert_eq!(report["checked"]["merge_stubs_skipped"], 1);
    assert!(
        warnings_of(&report)
            .iter()
            .any(|item| item.contains("合桩提交") && item.contains(&stub[..12])),
        "豁免要逐条点名，静默跳过等于给绕过留门：{report}"
    );

    // 反证一：把豁免从策略里删掉，合桩就必须照判——豁免只能来自契约，不能硬编码在脚本里。
    let mut stripped: serde_json::Value = serde_json::from_str(&policy_backup).unwrap();
    stripped["commit_message"]
        .as_object_mut()
        .unwrap()
        .remove("machine_generated_merge_stub");
    std::fs::write(&policy_path, serde_json::to_string(&stripped).unwrap()).unwrap();
    let no_rule = run_gate(
        "scripts/git_policy_scan.py",
        root.path(),
        &["--check", "--json", "--range", range.as_str()],
        &[],
    );
    assert!(
        !no_rule.status.success(),
        "策略没声明豁免时，合桩也要被判定，不许脚本自己留后门"
    );
    let report = gate_report(&no_rule);
    assert!(
        problems_of(&report)
            .iter()
            .any(|item| item.contains(&stub[..12]) && item.contains("超过上限")),
        "红要点名到那条合桩：{report}"
    );

    std::fs::write(&policy_path, policy_backup).unwrap();

    // 反证二：单父提交照抄合桩首行也不许漏判——豁免只认「两父」的真合桩。
    std::fs::write(root.join("late.md"), "借形状漏判\n").unwrap();
    git(root.path(), &["add", "-A"]);
    fixture_commit(root.path(), stub_subject.as_str());
    let impostor = git_text(root.path(), &["rev-parse", "HEAD"]);
    let leaked = run_gate(
        "scripts/git_policy_scan.py",
        root.path(),
        &["--check", "--json", "--range", range.as_str()],
        &[],
    );
    assert!(
        !leaked.status.success(),
        "单父提交借合桩形状逃判定，必须仍然判红"
    );
    let report = gate_report(&leaked);
    assert_eq!(
        report["checked"]["merge_stubs_skipped"], 1,
        "只豁免那一条真合桩：{report}"
    );
    let named = problems_of(&report)
        .into_iter()
        .filter(|item| item.contains(&impostor[..12]))
        .collect::<Vec<String>>();
    assert!(
        named.iter().any(|item| item.contains("超过上限"))
            && named.iter().any(|item| item.contains("没有任何中文")),
        "冒牌合桩要点名到提交号并说明判红原因：{report}"
    );
}

// --------------------------------------------------------------------------- 去重规范
use std::collections::HashSet;

fn nonempty(value: &serde_json::Value) -> bool {
    value.as_str().is_some_and(|text| !text.trim().is_empty())
}

#[test]
fn dedupe_policy_is_well_formed() {
    let policy = json("docs/agent-dedupe-policy.json");
    assert_eq!(policy["schema"], "trit.agent-dedupe-policy/v1");
    assert!(
        policy["scope"]["gate_scope"]
            .as_str()
            .is_some_and(|text| text.contains("只拦新增")),
        "策略必须写明门只拦新增重复"
    );

    let scan = &policy["scan"];
    // 读不到一律判红：查不到不等于没问题。
    assert_eq!(scan["fail_closed"], true);
    assert!(nonempty(&scan["fail_closed_reason"]), "判红必须写明理由");
    for key in [
        "min_block_lines",
        "min_block_chars",
        "min_seed_chars",
        "max_seed_files",
    ] {
        assert!(
            scan[key].as_u64().is_some(),
            "scan.{key} 必须是数字：没有阈值就等于没有口径"
        );
    }
    for key in ["exact_file", "block", "constant"] {
        assert!(nonempty(&policy["kinds"][key]), "kinds.{key} 必须写明口径");
    }

    assert_eq!(
        policy["enforcement"]["contract_test"],
        "crates/trit-host/tests/agent_policy.rs"
    );
    assert_eq!(policy["enforcement"]["human_doc"], "docs/DEDUPE-POLICY.md");
    assert_eq!(
        policy["enforcement"]["manifest_binding"],
        "docs/agent-model-manifest.json#dedupe_policy"
    );
    for key in ["machine_gate", "pre_commit"] {
        let rel = policy["enforcement"][key]
            .as_str()
            .unwrap_or_else(|| panic!("enforcement.{key} 缺失"));
        assert!(
            repo_root().join(rel).is_file(),
            "enforcement.{key} 指向的 {rel} 必须存在"
        );
    }

    let neutrality = &policy["model_neutrality"];
    assert!(
        neutrality["applies_to"]
            .as_str()
            .is_some_and(|scope| scope.contains("future")),
        "去重策略必须覆盖将来的模型"
    );
    assert!(
        strings(&neutrality["model_must_not_bring"], "model_must_not_bring")
            .iter()
            .any(|item| item == "second-implementation-of-an-existing-policy"),
        "必须禁止「同一策略写第二处实现」"
    );
    assert!(
        strings(
            &neutrality["adding_a_model_requires"],
            "adding_a_model_requires"
        )
        .iter()
        .any(|item| item == "dedupe-policy-acknowledgement")
    );
}

/// 基线是「已知重复」的唯一出处：每条都必须能追到一个写清了理由与判定人的分组。
/// 少了这一条，基线就是免死金牌——谁都能往里塞一条，门就永远绿。
#[test]
fn dedupe_baseline_entries_are_traceable() {
    let policy = json("docs/agent-dedupe-policy.json");
    let groups = policy["baseline_groups"]
        .as_object()
        .expect("baseline_groups 必须是对象");
    assert!(!groups.is_empty(), "一个分组都没有，基线条目就无处可归");
    for (name, group) in groups {
        assert!(nonempty(&group["reason"]), "分组 {name} 必须写明理由");
        assert!(
            nonempty(&group["judged_by"]),
            "分组 {name} 必须写明由谁判定"
        );
    }

    let entries = policy["known_duplicates"]
        .as_array()
        .expect("known_duplicates 必须是数组");
    assert!(
        !entries.is_empty(),
        "本仓已知重复必须登记进基线：否则门第一次跑就红，拦不住任何新增"
    );
    let mut ids = HashSet::new();
    let mut keys = HashSet::new();
    for entry in entries {
        let id = entry["id"].as_str().unwrap_or("<missing id>");
        for key in ["id", "group", "kind", "fingerprint", "files", "detail"] {
            assert!(entry.get(key).is_some(), "{id} 缺少 {key}");
        }
        let group = entry["group"].as_str().unwrap_or_default();
        assert!(
            groups.contains_key(group),
            "{id} 引用了不存在的分组 {group}"
        );
        let fingerprint = entry["fingerprint"].as_str().unwrap_or_default();
        assert_eq!(fingerprint.len(), 64, "{id} 的指纹必须是 sha256");
        let files = entry["files"].as_array().unwrap_or_else(|| panic!("{id}"));
        assert!(!files.is_empty(), "{id} 必须写明涉及哪些文件");
        assert!(ids.insert(id.to_owned()), "{id} 重复登记");
        let mut sorted: Vec<String> = files
            .iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect();
        sorted.sort();
        let key = format!(
            "{}|{fingerprint}|{}",
            entry["kind"].as_str().unwrap_or_default(),
            sorted.join(",")
        );
        assert!(keys.insert(key), "{id} 与另一条登记的是同一处重复");
    }
}

#[test]
fn dedupe_policy_doc_states_the_rule() {
    let text = read("docs/DEDUPE-POLICY.md");
    assert!(text.contains("只拦新增"), "文档必须写明门只拦新增");
    assert!(
        text.contains("unreviewed"),
        "文档必须写明未签字的基线不算已批准"
    );
    assert!(
        text.contains("人工判定"),
        "机器判不了的语义重复必须标明由谁判"
    );
    assert!(
        text.contains("python scripts/dedupe_scan.py --check"),
        "文档必须给出可执行的检查命令"
    );
}

#[test]
fn dedupe_gate_is_green_on_this_tree() {
    let output = run_gate(
        "scripts/dedupe_scan.py",
        &repo_root(),
        &["--check", "--json"],
        &[],
    );
    let report = gate_report(&output);
    assert_eq!(report["ok"], true, "去重门必须绿：{report}");
    assert!(
        report["checked"].as_u64().unwrap_or(0) > 0,
        "门必须真扫到文件：{report}"
    );
    assert_eq!(
        report["new_findings"].as_array().map(Vec::len),
        Some(0),
        "本仓不许有未登记的新增重复：{report}"
    );
}

fn dedupe_fixture_policy() -> serde_json::Value {
    serde_json::json!({
        "schema": "trit.agent-dedupe-policy/v1",
        "scan": {
            "extensions": [".rs"],
            "skip_dirs": [".git", "target"],
            "skip_globs": [],
            "min_block_lines": 12,
            "min_block_chars": 200,
            "min_seed_chars": 20,
            "max_seed_files": 20,
            "normalize": { "strip_comments": true, "collapse_whitespace": true },
            "fail_closed": true
        },
        "constant_patterns": {
            ".rs": "^\\s*(?:pub(?:\\([^)]*\\))?\\s+)?const\\s+([A-Z][A-Z0-9_]*)\\s*:\\s*[^=]+=\\s*(.+?);\\s*$"
        },
        "baseline_groups": {},
        "known_duplicates": []
    })
}

/// 夹具：两个文件共享一段 14 行的实现（各自包一层不同的函数名）。
fn write_dedupe_fixture(root: &std::path::Path) -> std::path::PathBuf {
    let docs = root.join("docs");
    std::fs::create_dir_all(&docs).unwrap();
    let policy_path = docs.join("agent-dedupe-policy.json");
    std::fs::write(
        &policy_path,
        serde_json::to_string(&dedupe_fixture_policy()).unwrap(),
    )
    .unwrap();

    let block: String = (0..14)
        .map(|index| {
            format!(
                "    let value_{index} = compute_something_expensive({index}, \"重复片段夹具\");\n"
            )
        })
        .collect();
    std::fs::write(
        root.join("a.rs"),
        format!("// 甲文件\nfn alpha() {{\n{block}}}\n"),
    )
    .unwrap();
    std::fs::write(
        root.join("b.rs"),
        format!("// 乙文件\nfn beta() {{\n{block}}}\n"),
    )
    .unwrap();
    policy_path
}

fn run_dedupe_gate(
    root: &std::path::Path,
    policy: &std::path::Path,
    args: &[&str],
) -> std::process::Output {
    let mut all = vec!["--policy", policy.to_str().unwrap()];
    all.extend_from_slice(args);
    run_gate("scripts/dedupe_scan.py", root, &all, &[])
}

/// 反证：新增的重复块必须判红；把同一处重复按指纹登记进基线后转绿
/// （证明红不是「基线缺失」的假红，绿也不是「门没在判」）。
#[test]
fn dedupe_gate_flags_a_new_duplicate_block_until_it_is_baselined() {
    let root = trit_test_support::TempDir::new("dedupe-gate").unwrap();
    let policy_path = write_dedupe_fixture(root.path());

    let red = run_dedupe_gate(root.path(), &policy_path, &["--check", "--json"]);
    assert!(!red.status.success(), "新增重复必须判红");
    let report = gate_report(&red);
    assert_eq!(
        report["new_findings"].as_array().map(Vec::len),
        Some(1),
        "夹具里只有一处重复：{report}"
    );
    assert!(
        problems_of(&report)
            .iter()
            .any(|item| item.contains("新增重复")),
        "红的原因必须点名新增重复：{report}"
    );

    let emitted = run_dedupe_gate(root.path(), &policy_path, &["--emit-baseline"]);
    assert!(
        emitted.status.success(),
        "候选基线必须能打出来：{}",
        String::from_utf8_lossy(&emitted.stdout)
    );
    let candidates: serde_json::Value =
        serde_json::from_slice(&emitted.stdout).expect("候选基线必须是 JSON");
    let entries: Vec<serde_json::Value> = candidates
        .as_array()
        .expect("候选基线必须是数组")
        .iter()
        .map(|item| {
            let mut entry = item.clone();
            entry["group"] = serde_json::json!("fixture-group");
            entry
        })
        .collect();
    assert_eq!(entries.len(), 1, "候选基线条数不对：{candidates}");

    let mut policy = dedupe_fixture_policy();
    policy["known_duplicates"] = serde_json::Value::Array(entries);
    policy["baseline_groups"] = serde_json::json!({
        "fixture-group": {
            "reason": "夹具：确认是同一段实现的两份拷贝",
            "judged_by": "去重门夹具"
        }
    });
    std::fs::write(&policy_path, serde_json::to_string(&policy).unwrap()).unwrap();

    let green = run_dedupe_gate(root.path(), &policy_path, &["--check", "--json"]);
    let report = gate_report(&green);
    assert_eq!(report["ok"], true, "登记基线后应转绿：{report}");
    assert_eq!(report["known_matched"].as_u64(), Some(1), "{report}");
    assert!(
        report["warnings"]
            .as_array()
            .is_some_and(|items| items.is_empty()),
        "已签字的基线不该再警告：{report}"
    );
}

/// 没签字的债不算已批准：基线可以过，但必须一直警告，直到有人签。
#[test]
fn dedupe_gate_warns_while_a_baseline_group_is_unreviewed() {
    let root = trit_test_support::TempDir::new("dedupe-unreviewed").unwrap();
    let policy_path = write_dedupe_fixture(root.path());
    let emitted = run_dedupe_gate(root.path(), &policy_path, &["--emit-baseline"]);
    let candidates: serde_json::Value =
        serde_json::from_slice(&emitted.stdout).expect("候选基线必须是 JSON");

    let mut policy = dedupe_fixture_policy();
    policy["known_duplicates"] = candidates
        .as_array()
        .expect("候选基线必须是数组")
        .iter()
        .map(|item| {
            let mut entry = item.clone();
            entry["group"] = serde_json::json!("fixture-group");
            entry
        })
        .collect::<Vec<_>>()
        .into();
    policy["baseline_groups"] = serde_json::json!({
        "fixture-group": { "reason": "夹具：还没人看过", "judged_by": "unreviewed" }
    });
    std::fs::write(&policy_path, serde_json::to_string(&policy).unwrap()).unwrap();

    let output = run_dedupe_gate(root.path(), &policy_path, &["--check", "--json"]);
    let report = gate_report(&output);
    assert_eq!(report["ok"], true, "未审核的基线只警告不判红：{report}");
    assert!(
        report["warnings"]
            .as_array()
            .unwrap_or_else(|| panic!("warnings 必须是数组：{report}"))
            .iter()
            .any(|item| item.as_str().unwrap_or("").contains("unreviewed")),
        "必须警告基线没人审核：{report}"
    );
}

/// 读不到策略一律判红：查不到不等于没问题。
#[test]
fn dedupe_gate_is_red_when_the_policy_is_unreadable() {
    let root = trit_test_support::TempDir::new("dedupe-no-policy").unwrap();
    let output = run_gate(
        "scripts/dedupe_scan.py",
        root.path(),
        &["--check", "--json"],
        &[],
    );
    assert!(!output.status.success(), "读不到策略必须判红");
    let report = gate_report(&output);
    assert!(
        problems_of(&report)
            .iter()
            .any(|item| item.contains("读不到策略")),
        "红的原因必须点名读不到策略：{report}"
    );
}

// --------------------------------------------------------------------------- 存在性声明

#[test]
fn claim_policy_is_well_formed() {
    let policy = json("docs/agent-claim-policy.json");
    assert_eq!(policy["schema"], "trit.agent-claim-policy/v1");
    assert_eq!(
        policy["principle"], "absence-claims-require-cross-repo-search-receipts",
        "策略必须写明：声明不存在要有跨仓检索回执"
    );
    for key in ["inventory", "ledger"] {
        let rel = format!(
            "docs/{}",
            policy[key].as_str().unwrap_or_else(|| panic!("{key} 缺失"))
        );
        assert!(repo_root().join(&rel).is_file(), "{rel} 必须存在");
    }

    let search = &policy["search"];
    assert_eq!(search["fail_closed"], true);
    assert!(nonempty(&search["fail_closed_reason"]), "判红必须写明理由");
    let kinds = search["kinds"]
        .as_object()
        .expect("search.kinds 必须是对象");
    for kind in ["symbol", "path", "text"] {
        assert!(kinds.contains_key(kind), "检索口径必须包含 {kind}");
    }

    let required = strings(
        &policy["rules"]["ledger_entry_requires"],
        "rules.ledger_entry_requires",
    );
    for key in [
        "claim",
        "subject",
        "kind",
        "asserted_by",
        "asserted_at",
        "receipt",
    ] {
        assert!(
            required.iter().any(|item| item == key),
            "台账条目必须要求 {key}"
        );
    }
    assert_eq!(
        policy["rules"]["recheck_on_gate"], true,
        "门必须复核台账，而不是相信台账里的结论"
    );

    assert_eq!(
        policy["enforcement"]["contract_test"],
        "crates/trit-host/tests/agent_policy.rs"
    );
    assert_eq!(policy["enforcement"]["human_doc"], "docs/CLAIM-POLICY.md");
    assert_eq!(
        policy["enforcement"]["manifest_binding"],
        "docs/agent-model-manifest.json#claim_policy"
    );
    for key in ["machine_gate", "pre_commit"] {
        let rel = policy["enforcement"][key]
            .as_str()
            .unwrap_or_else(|| panic!("enforcement.{key} 缺失"));
        assert!(
            repo_root().join(rel).is_file(),
            "enforcement.{key} 指向的 {rel} 必须存在"
        );
    }

    let neutrality = &policy["model_neutrality"];
    assert!(
        neutrality["applies_to"]
            .as_str()
            .is_some_and(|scope| scope.contains("future")),
        "声明策略必须覆盖将来的模型"
    );
    let forbidden = strings(
        &neutrality["model_must_not_bring"],
        "claim_policy.model_must_not_bring",
    );
    for rule in [
        "absence-claim-without-search",
        "single-repo-blindness",
        "context-only-memory-as-evidence",
    ] {
        assert!(forbidden.iter().any(|item| item == rule), "必须禁止 {rule}");
    }
    assert!(
        strings(
            &neutrality["adding_a_model_requires"],
            "claim_policy.adding_a_model_requires"
        )
        .iter()
        .any(|item| item == "claim-policy-acknowledgement")
    );
}

/// 检索范围与台账本身的形状：少登记一个仓库，等于允许智能体对它视而不见。
#[test]
fn claim_inventory_and_ledger_are_well_formed() {
    let inventory = json("docs/agent-inventory.json");
    assert_eq!(inventory["schema"], "trit.agent-inventory/v1");
    let repos = inventory["repos"]
        .as_array()
        .expect("repos 必须是数组")
        .clone();
    assert!(repos.len() >= 2, "只登记一个仓库，跨仓检索就是空话");
    let mut ids = HashSet::new();
    for repo in &repos {
        for key in ["id", "root", "role"] {
            assert!(repo.get(key).is_some(), "仓库条目缺少 {key}");
        }
        let id = repo["id"].as_str().unwrap_or_default();
        assert!(ids.insert(id.to_owned()), "仓库 id 重复：{id}");
    }
    assert!(
        repos
            .iter()
            .any(|repo| repo["role"].as_str().unwrap_or("").contains("主库")),
        "主库必须在检索范围内：这次「没写」就是漏了它才说错的"
    );

    let ledger = json("docs/agent-claims.json");
    assert_eq!(ledger["schema"], "trit.agent-claims/v1");
    assert!(ledger["claims"].is_array(), "claims 必须是数组");
}

#[test]
fn claim_policy_doc_states_the_rule() {
    let text = read("docs/CLAIM-POLICY.md");
    assert!(
        text.contains("查不到不等于没有"),
        "文档必须写明查不到不等于不存在"
    );
    assert!(text.contains("拒绝登记"), "文档必须写明检索到就不许登记");
    assert!(
        text.contains("机器判不了"),
        "聊天里的口头声明机器判不了，必须写明"
    );
    assert!(
        text.contains("python scripts/claim_scan.py --check"),
        "文档必须给出可执行的检查命令"
    );
}

#[test]
fn manifest_binds_dedupe_and_claim_policies() {
    let manifest = json("docs/agent-model-manifest.json");

    let dedupe = &manifest["dedupe_policy"];
    assert_eq!(dedupe["contract"], "docs/agent-dedupe-policy.json");
    assert_eq!(dedupe["schema"], "trit.agent-dedupe-policy/v1");
    assert_eq!(dedupe["machine_gate"], "scripts/dedupe_scan.py");
    assert_eq!(dedupe["human_doc"], "docs/DEDUPE-POLICY.md");
    assert_eq!(
        dedupe["conformance_test"],
        "crates/trit-host/tests/agent_policy.rs"
    );

    let claim = &manifest["claim_policy"];
    assert_eq!(claim["contract"], "docs/agent-claim-policy.json");
    assert_eq!(claim["schema"], "trit.agent-claim-policy/v1");
    assert_eq!(
        claim["principle"],
        "absence-claims-require-cross-repo-search-receipts"
    );
    assert_eq!(claim["machine_gate"], "scripts/claim_scan.py");
    assert_eq!(claim["human_doc"], "docs/CLAIM-POLICY.md");
    assert_eq!(
        claim["conformance_test"],
        "crates/trit-host/tests/agent_policy.rs"
    );

    for rel in [
        "docs/agent-dedupe-policy.json",
        "docs/DEDUPE-POLICY.md",
        "scripts/dedupe_scan.py",
        "docs/agent-claim-policy.json",
        "docs/agent-inventory.json",
        "docs/agent-claims.json",
        "docs/CLAIM-POLICY.md",
        "scripts/claim_scan.py",
    ] {
        assert!(repo_root().join(rel).is_file(), "{rel} 必须存在");
    }
}

/// 门必须真的接上并能跑：报告结构齐全。不在这里断言绿——注册仓库是否都在本机、
/// 是否都还能检索，由门自己判；写成断言会在别人的机器上假红。
#[test]
fn claim_gate_reports_json_on_this_tree() {
    let output = run_gate(
        "scripts/claim_scan.py",
        &repo_root(),
        &["--check", "--json"],
        &[],
    );
    let report = gate_report(&output);
    for key in ["ok", "repos", "claims", "rechecked", "problems", "warnings"] {
        assert!(report.get(key).is_some(), "报告缺少 {key}：{report}");
    }
}

fn claim_fixture_policy() -> serde_json::Value {
    serde_json::json!({
        "schema": "trit.agent-claim-policy/v1",
        "inventory": "agent-inventory.json",
        "ledger": "agent-claims.json",
        "search": {
            "skip_dirs": ["target"],
            "max_matches_per_repo": 20,
            "fail_closed": true
        },
        "text_claims": {
            "absence_markers": ["没有"],
            "sources": ["*.md"],
            "max_subjects": 10
        }
    })
}

/// 夹具：一个真 git 仓库，里面有一个 `compaction_gate` 实现。
/// `repos` 里的 `(id, root)` 就是策略登记的检索范围。
fn write_claim_fixture(root: &std::path::Path, repos: &[(&str, &str)]) -> std::path::PathBuf {
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        concat!("pub fn ", "compaction_gate", "() {}\n"),
    )
    .unwrap();
    git(root, &["init", "--quiet"]);
    // 夹具必须自备钩子目录：全局 core.hooksPath 里的身份守卫会拒掉占位作者。
    git(root, &["config", "core.hooksPath", ".no-hooks-fixture"]);
    git(root, &["add", "-A"]);
    fixture_commit(root, "声明门夹具");

    let policy_path = root.join("agent-claim-policy.json");
    std::fs::write(
        &policy_path,
        serde_json::to_string(&claim_fixture_policy()).unwrap(),
    )
    .unwrap();
    let inventory = serde_json::json!({
        "schema": "trit.agent-inventory/v1",
        "repos": repos
            .iter()
            .map(|(id, repo_root)| serde_json::json!({
                "id": id,
                "root": repo_root,
                "role": "夹具"
            }))
            .collect::<Vec<_>>()
    });
    std::fs::write(
        root.join("agent-inventory.json"),
        serde_json::to_string(&inventory).unwrap(),
    )
    .unwrap();
    policy_path
}

fn run_claim_gate(
    root: &std::path::Path,
    policy: &std::path::Path,
    args: &[&str],
) -> std::process::Output {
    let mut all = vec!["--policy", policy.to_str().unwrap()];
    all.extend_from_slice(args);
    run_gate("scripts/claim_scan.py", root, &all, &[])
}

/// 反证：实现明明在仓库里，却声明「不存在」——登记时被拒，登记后被复核判红。
#[test]
fn claim_gate_flags_a_claim_the_code_contradicts() {
    let root = trit_test_support::TempDir::new("claim-contradiction").unwrap();
    let repo_root_text = root.path().display().to_string();
    let policy_path = write_claim_fixture(root.path(), &[("fixture", &repo_root_text)]);
    let ledger_path = root.path().join("agent-claims.json");

    let refused = run_claim_gate(
        root.path(),
        &policy_path,
        &[
            "--json",
            "--assert-absent",
            "compaction_gate",
            "--kind",
            "symbol",
            "--claim",
            "本仓没有上下文自动压缩",
            "--by",
            "声明门夹具",
        ],
    );
    assert!(!refused.status.success(), "检索到实现时必须拒绝登记");
    let report = gate_report(&refused);
    assert!(
        problems_of(&report)
            .iter()
            .any(|item| item.contains("拒绝登记")),
        "拒绝的原因必须点名：{report}"
    );
    assert!(!ledger_path.exists(), "被拒的声明不许写进台账");

    // 绕过登记直接写台账：门不信任台账，复核时照样判红。
    std::fs::write(
        &ledger_path,
        serde_json::to_string(&serde_json::json!({
            "schema": "trit.agent-claims/v1",
            "claims": [{
                "id": "fixture0000000001",
                "claim": "本仓没有上下文自动压缩",
                "subject": "compaction_gate",
                "kind": "symbol",
                "asserted_by": "声明门夹具",
                "asserted_at": "2026-01-01T00:00:00+00:00",
                "receipt": { "schema": "trit.claim-receipt/1", "verdict": "absent" }
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    let red = run_claim_gate(root.path(), &policy_path, &["--check", "--json"]);
    assert!(!red.status.success(), "与代码矛盾的声明必须判红");
    let report = gate_report(&red);
    assert!(
        problems_of(&report)
            .iter()
            .any(|item| item.contains("认知错误")),
        "红的原因必须点名认知错误：{report}"
    );
}

/// 命中必须是整词：`compaction` / `action_gate` 只作为更长标识符的片段出现时，算「没有」。
/// 词边界判定由脚本自己用固定串检索 + Python 复核完成，不吃各平台的正则方言——
/// `git grep -E` 里的 GNU `\b` 在 BSD 上是字面量，会把「有实现」读成「查不到」，门静默失效。
#[test]
fn claim_gate_needs_the_whole_word_not_a_substring() {
    let root = trit_test_support::TempDir::new("claim-word-boundary").unwrap();
    let repo_root_text = root.path().display().to_string();
    let policy_path = write_claim_fixture(root.path(), &[("fixture", &repo_root_text)]);

    for subject in ["compaction", "action_gate"] {
        let claim = format!("本仓没有 {}", subject);
        let registered = run_claim_gate(
            root.path(),
            &policy_path,
            &[
                "--json",
                "--assert-absent",
                subject,
                "--kind",
                "symbol",
                "--claim",
                &claim,
                "--by",
                "声明门夹具",
            ],
        );
        let report = gate_report(&registered);
        assert_eq!(
            report["ok"], true,
            "{subject} 只是更长标识符的片段，必须判为缺席：{report}"
        );
    }

    let green = run_claim_gate(root.path(), &policy_path, &["--check", "--json"]);
    let report = gate_report(&green);
    assert_eq!(report["ok"], true, "登记后复核应转绿：{report}");
    assert_eq!(report["claims"].as_u64(), Some(2), "{report}");
}

/// 真没有的主体可以登记，登记后复核必须仍然绿（证明门不是「一律判红」）。
#[test]
fn claim_gate_registers_a_truly_absent_subject_and_rechecks_it() {
    let root = trit_test_support::TempDir::new("claim-absent").unwrap();
    let repo_root_text = root.path().display().to_string();
    let policy_path = write_claim_fixture(root.path(), &[("fixture", &repo_root_text)]);

    let registered = run_claim_gate(
        root.path(),
        &policy_path,
        &[
            "--json",
            "--assert-absent",
            "zzz_absent_fixture_symbol",
            "--kind",
            "symbol",
            "--claim",
            "本仓没有 zzz_absent_fixture_symbol",
            "--by",
            "声明门夹具",
        ],
    );
    assert!(
        registered.status.success(),
        "真没有的主体必须能登记：{}",
        String::from_utf8_lossy(&registered.stdout)
    );
    let report = gate_report(&registered);
    assert_eq!(report["ok"], true, "登记必须成功：{report}");
    assert_eq!(
        report["claim"]["subject"].as_str(),
        Some("zzz_absent_fixture_symbol"),
        "{report}"
    );

    let green = run_claim_gate(root.path(), &policy_path, &["--check", "--json"]);
    let report = gate_report(&green);
    assert_eq!(report["ok"], true, "登记后复核应转绿：{report}");
    assert_eq!(report["claims"].as_u64(), Some(1), "{report}");
    assert_eq!(report["rechecked"].as_u64(), Some(1), "{report}");
}

/// 任何一个注册仓库不可检索都判红：查不到不等于没有。
#[test]
fn claim_gate_is_red_when_a_registered_repo_cannot_be_searched() {
    let root = trit_test_support::TempDir::new("claim-unsearchable").unwrap();
    let repo_root_text = root.path().display().to_string();
    let missing = root.path().join("不存在的仓库");
    let policy_path = write_claim_fixture(
        root.path(),
        &[
            ("fixture", &repo_root_text),
            ("missing", &missing.display().to_string()),
        ],
    );

    let output = run_claim_gate(root.path(), &policy_path, &["--check", "--json"]);
    assert!(!output.status.success(), "注册仓库不可检索必须判红");
    let report = gate_report(&output);
    assert!(
        problems_of(&report)
            .iter()
            .any(|item| item.contains("路径不存在")),
        "红的原因必须点名不可检索：{report}"
    );
}

/// 接线断言：夹具证明门脚本本身判得对，证明不了「提交时真的跑了它」。这里判本地钩子链
/// 与 CI 是否跑到同一组脚本、命令是否逐字一致——少接一行，那一步就静默消失，而文档还在说它有。
#[test]
fn local_hook_chain_and_ci_run_the_same_gates() {
    let hook = read("scripts/pre-commit.sh");
    for script in [
        "scripts/secret_scan.py",
        "scripts/git_policy_scan.py",
        "scripts/disk_policy_scan.py",
        "scripts/dedupe_scan.py",
        "scripts/claim_scan.py",
        "scripts/tmp_residue_scan.py",
    ] {
        assert!(
            hook.contains(script),
            "pre-commit 必须调用 {script}；漏掉就等于这一步只在 CI 上判，而本地文档说它跑过了"
        );
    }
    for cargo_step in [
        "cargo fmt --all -- --check",
        "cargo clippy --workspace --all-targets -- -D warnings",
        "cargo test --workspace --no-fail-fast",
    ] {
        assert!(
            hook.contains(cargo_step),
            "pre-commit 的 cargo 步骤要和 CI 逐字一致：缺 `{cargo_step}`"
        );
    }
    // 步骤号是跨文档契约：GIT-POLICY.md 用「第 4 步」指 git 规范门，重编号会让那句话指到别处。
    assert!(
        hook.contains("[4/8] git 规范门"),
        "docs/GIT-POLICY.md 按步骤号引用 git 规范门，钩子重编号必须同步改文档"
    );
    // worktree 下 `.git` 是文件：写死 .git/COMMIT_EDITMSG 会让这一步在 worktree 里永远
    // 判不到提交信息——绿是空转出来的。钉的是取值那一行，不是注释里提到的名字。
    assert!(
        hook.contains("git rev-parse --git-path COMMIT_EDITMSG"),
        "待提交信息必须问 git 要路径，否则 worktree 里 git 规范门收不到提交信息"
    );
    // 落点预判：钩子最常见的坑不是漏判，是为了跑钩子先把几个 GB 写进禁区。
    // 钉判定那一行——只查变量名的话，把变量改名也照样"绿"。
    assert!(
        hook.contains(r#"disk_policy_scan.py --root . --json"#)
            && hook.contains(r#"if [[ "$allow_cargo" != yes ]]"#),
        "pre-commit 必须在跑 cargo 之前预判 CARGO_TARGET_DIR 的落点，并真的据此跳过 clippy / 测试"
    );

    let installer = read("scripts/install-hooks.sh");
    assert!(
        installer.contains("git rev-parse --absolute-git-dir")
            && installer.contains("git rev-parse --git-common-dir"),
        "装钩子要问 git 要 worktree 的 git-dir 与公共 git-dir：拼 $root/.git/hooks 在 worktree 里指向不存在的路径，装完照样提交"
    );
    assert!(
        installer.contains(r#"targets+=("$common/hooks")"#),
        "linked worktree 的 git-dir 是 .git/worktrees/<name>，只装一处会让另一侧没有钩子：两处都要装"
    );
    assert!(
        !installer.contains("git rev-parse --git-path hooks)"),
        "`git rev-parse --git-path hooks` 尊重 core.hooksPath，本机指到 ~/.githooks；\
         拿它当安装目录会覆盖全局身份护栏（实测踩过），只许在说明里提，不许用来定位安装点"
    );
    assert!(
        installer.contains("拒绝覆盖非本脚本安装的钩子")
            && installer.contains("由 scripts/install-hooks.sh 安装"),
        "安装脚本必须靠标记判断目标是不是自己装的：静默覆盖别人的钩子，和没装一样危险"
    );
    assert!(
        installer.contains("core.hooksPath") && installer.contains("等于没装"),
        "护栏把 hooksPath 指到别处时，装的钩子只有被护栏串联才会跑；不核对并响亮报出来，就是「读数上有门、实际没门」"
    );
    // 装跳板而不是整份副本：副本把门冻在安装那天（实测主工作树那份副本里没有 TMP 残留门，
    // 本分支的门里有）。--check 是不写东西的复查口径，判红即退出码非 0。
    assert!(
        installer.contains("scripts/pre-commit-entry.sh") && installer.contains("mode=check"),
        "install-hooks.sh 要装跳板并提供 --check 复查：只 cp 判定本体等于「已安装」的读数骗人"
    );
    // linked worktree 的 git-dir 在工作树目录之外（.git/worktrees/<name>）。边界只认工作树
    // 会让安装直接拒绝，而这次事故的另一半就在这里。
    assert!(
        installer.contains(r#""$root"/* | "$common"/*"#),
        "钩子目录的合法边界要含仓库自己的 .git：只允许工作树内，linked worktree 就永远装不上"
    );
    assert!(
        installer.contains("是整份副本"),
        "已装的整份副本必须被点名成过期，而不是当成「装好了」——否则新加的步骤永远不会跑"
    );
    let entry = read("scripts/pre-commit-entry.sh");
    assert!(
        entry.contains("由 scripts/install-hooks.sh 安装")
            && entry.contains("TRIT_HOOK_PROBE")
            && entry.contains("BASH:-/bin/bash")
            && entry.contains("pre-commit.sh"),
        "跳板要带身份证标记（防静默覆盖）、接线探针（--check 靠它判定），并且不许靠 PATH 找 bash"
    );
    assert!(
        entry.contains("拒绝提交"),
        "跳板找不到工作树根或判定文件时必须拦下提交，静默放行等于把门换成没有门"
    );

    let ci = read(".github/workflows/ci.yml");
    assert!(
        ci.contains("cargo test --workspace --no-fail-fast"),
        "CI 少一个 --no-fail-fast，第一个失败的二进制就把后面所有二进制的结论换成「再推一次才知道」"
    );
    // TMP 残留门的判定对象是「cargo test 期间新建、结束时仍在」的条目；把它挪到 cargo test
    // 之前，基线就是终态，门永远判 0——接线了也等于没门。这里钉顺序，不只看有没有出现。
    let test_at = ci.find("cargo test --workspace --no-fail-fast");
    let residue_at = ci.find("scripts/tmp_residue_scan.py --check");
    assert!(
        test_at.is_some() && residue_at.is_some() && test_at < residue_at,
        "CI 的 TMP 残留门必须排在 `cargo test` 之后：排在前面时基线即终态，判定恒 0"
    );

    let doc = read("docs/BUILD-AND-CI.md");
    assert!(
        doc.contains("落点预判") && doc.contains("--no-fail-fast"),
        "文档必须跟着门走：BUILD-AND-CI.md 还在描述旧钩子顺序或旧的 CI 命令，就是漂移"
    );
}

fn gate_stub(marker: &str) -> String {
    read("crates/trit-host/tests/fixtures/hook/gate-stub.sh").replace("{marker}", marker)
}

/// 路径喂给 git 配置之前先换成正斜杠：git config 读值时会解 `\n` 之类的转义，
/// Windows 上的反斜杠路径进去就成了乱码目录。
fn slash(path: &std::path::Path) -> String {
    path.display().to_string().replace('\\', "/")
}

struct Ran {
    ok: bool,
    text: String,
}

fn take(output: std::process::Output) -> Ran {
    Ran {
        ok: output.status.success(),
        text: format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ),
    }
}

fn run_bash(dir: &std::path::Path, args: &[&str]) -> Ran {
    let bash = posix_bash();
    let mut command = std::process::Command::new(&bash);
    // Git for Windows 的 bash 是非登录 shell；直接从 Rust 拉起时不会自动把
    // `<git>/usr/bin` 放进 PATH，`mkdir`/`cp`/`chmod` 这些 POSIX 工具就找不到。
    // 这里显式补上 bash 自己所在目录，测试才是在考脚本而不是考宿主 PATH。
    if let Some(bin) = bash.parent() {
        let mut paths = vec![bin.to_path_buf()];
        if let Some(path) = std::env::var_os("PATH") {
            paths.extend(std::env::split_paths(&path));
        }
        let joined = std::env::join_paths(paths).expect("PATH 无法拼接");
        command.env("PATH", joined);
    }
    command.current_dir(dir).args(args);
    match command.output() {
        Ok(output) => take(output),
        Err(error) => panic!("跑不了 bash：{error}"),
    }
}

/// 找一个真 GNU bash。Windows 上直接 `Command::new("bash")` 会先撞上
/// `C:\Windows\System32\bash.exe`（WSL 转发桩）——实测整条脚本被喂给不认 `pipefail`
/// 的 shell，红的是夹具而不是被测物。Git for Windows 的 bash 由 `git --exec-path` 反推：
/// `<git>/mingw64/libexec/git-core` 往上三层就是 `<git>/usr/bin/bash.exe`。
fn posix_bash() -> std::path::PathBuf {
    let output = std::process::Command::new("git")
        .arg("--exec-path")
        .output()
        .unwrap_or_else(|error| panic!("跑不了 git：{error}"));
    let exec_path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    for up in 1..=4 {
        let candidate = std::path::Path::new(&exec_path)
            .ancestors()
            .nth(up)
            .map(|base| base.join("usr").join("bin").join("bash.exe"));
        if let Some(path) = candidate
            && path.is_file()
        {
            return path;
        }
    }
    std::path::PathBuf::from("bash")
}

fn git_capture(dir: &std::path::Path, args: &[&str]) -> Ran {
    let mut command = std::process::Command::new("git");
    command.current_dir(dir).args(args);
    match command.output() {
        Ok(output) => take(output),
        Err(error) => panic!("跑不了 git：{error}"),
    }
}

/// 接线断言：在 **linked worktree** 里装完钩子，`git commit` 必须真跑到**该 checkout 自己**的
/// 判定文件，而且判定文件的退出码得能把提交拦下来。
///
/// 三段正向 + 三段反证，各钉一个 2026-12-07 实测过的失效面：worktree 的 git-dir 落在工作树目录
/// 之外，旧安装脚本按「目录必须在工作树内」直接拒绝 ⇒ 装不上；装整份副本会把门冻在安装那天 ⇒
/// 所以两个工作树各自改门、提交时必须各跑各的；退出码要真传到 `git commit` ⇒ 拦不住的门只是多打
/// 一行字。反证钉「判定文件没了要拦」「副本形状要被判出来」「git 执行的那份不串联要判红」，
/// 缺一条这三问就是空转。
/// 本机那个全局护栏（`~/.githooks`）不在仓库里、CI 也读不到，所以夹具自己把 `core.hooksPath`
/// 钉到公共 `.git/hooks`：被考的跳板仍是仓库真件，只是链路头一段由夹具提供。
/// 这三条反证各对应一条可复算的变异：`python scripts/hook_chain_mutants.py run`。
#[test]
fn installed_hooks_reach_the_gate_of_each_worktree() {
    let root = trit_test_support::TempDir::new("hook-chain").unwrap();
    let repo = root.join("repo");
    std::fs::create_dir_all(repo.join("scripts")).unwrap();
    for rel in ["scripts/install-hooks.sh", "scripts/pre-commit-entry.sh"] {
        std::fs::write(repo.join(rel), read(rel)).unwrap();
    }
    std::fs::write(repo.join("scripts/pre-commit.sh"), gate_stub("MAIN-GATE")).unwrap();

    git(&repo, &["init", "-q", "-b", "main"]);
    // 行尾由夹具钉死：宿主机 `core.autocrlf=true`（本机实测就是）会把检出的脚本换成 CRLF，
    // 判定就成了跟着机器跑而不是跟着代码跑。
    git(&repo, &["config", "core.autocrlf", "false"]);
    git(&repo, &["config", "user.name", "fixture"]);
    git(&repo, &["config", "user.email", "fixture@example.invalid"]);
    // 把 hooksPath 钉到公共 `.git/hooks`（此刻那目录还是空的，首次提交不会被拦）：
    // 两个工作树之后共用同一个已装跳板，各跑各的门才说明门没被副本冻住。
    git(
        &repo,
        &["config", "core.hooksPath", &slash(&repo.join(".git/hooks"))],
    );
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "夹具初始化"]);

    let wt = root.join("wt");
    git(
        &repo,
        &["worktree", "add", "-q", "-b", "wt", &slash(&wt), "HEAD"],
    );
    std::fs::write(wt.join("scripts/pre-commit.sh"), gate_stub("WT-GATE")).unwrap();

    let install = run_bash(&wt, &["scripts/install-hooks.sh"]);
    assert!(
        install.ok && install.text.contains("串联确认"),
        "从 linked worktree 装钩子必须成功并打印串联确认，实际：{}",
        install.text
    );
    for dir in [
        repo.join(".git/hooks"),
        repo.join(".git/worktrees/wt/hooks"),
    ] {
        let hook = dir.join("pre-commit");
        let text = std::fs::read_to_string(&hook)
            .unwrap_or_else(|error| panic!("缺已装钩子 {}：{error}", hook.display()));
        assert!(
            text.contains("由 scripts/install-hooks.sh 安装"),
            "{} 没带身份证标记",
            hook.display()
        );
    }

    for (dir, marker, other) in [
        (repo.as_path(), "MAIN-GATE", "WT-GATE"),
        (wt.as_path(), "WT-GATE", "MAIN-GATE"),
    ] {
        let commit = git_capture(dir, &["commit", "--allow-empty", "-m", "钩子自检"]);
        assert!(
            !commit.ok && commit.text.contains(marker),
            "{marker}：提交该跑到本工作树的门并被它拦下，实际 ok={} 输出：{}",
            commit.ok,
            commit.text
        );
        assert!(
            !commit.text.contains(other),
            "{marker}：跑成了另一个工作树的门（整份副本就会这样冻住）：{}",
            commit.text
        );
    }

    // 反证一：判定文件没了（换到没有门的分支）时，跳板必须拦下提交而不是静默放行。
    std::fs::remove_file(wt.join("scripts/pre-commit.sh")).unwrap();
    let orphan = git_capture(&wt, &["commit", "--allow-empty", "-m", "跳板找不到门"]);
    assert!(
        !orphan.ok && orphan.text.contains("找不到判定文件"),
        "判定文件缺失却提交成功，等于把门换成没有门：{}",
        orphan.text
    );
    std::fs::write(wt.join("scripts/pre-commit.sh"), gate_stub("WT-GATE")).unwrap();

    // 反证二：把公共那一份改回「整份副本」的形状，--check 必须判红，否则这条复查是空转的。
    std::fs::write(
        repo.join(".git/hooks/pre-commit"),
        "#!/usr/bin/env bash\n# 由 scripts/install-hooks.sh 安装\n# cargo clippy\necho 副本桩\n",
    )
    .unwrap();
    let check = run_bash(&wt, &["scripts/install-hooks.sh", "--check"]);
    assert!(
        !check.ok && check.text.contains("是整份副本"),
        "副本形状没被判出来，--check 等于没判：{}",
        check.text
    );

    // 反证三：git 真正执行的那一份（`core.hooksPath`）不串联仓库钩子 —— 本机实测过的「装了但没门」。
    // 此时两处安装点都有可用跳板，只有**探 git 会跑的那一份**才判得出来；把探针换成「文件存在」
    // 就在这一步假绿。
    let guard = wt.join("guard");
    std::fs::create_dir_all(&guard).unwrap();
    std::fs::write(
        guard.join("pre-commit"),
        read("crates/trit-host/tests/fixtures/hook/guard-no-chain.sh"),
    )
    .unwrap();
    git(&repo, &["config", "core.hooksPath", &slash(&guard)]);
    let uncoupled = run_bash(&wt, &["scripts/install-hooks.sh", "--check"]);
    assert!(
        !uncoupled.ok && uncoupled.text.contains("等于没装"),
        "护栏不串联时 --check 必须判红，实际 ok={} 输出：{}",
        uncoupled.ok,
        uncoupled.text
    );
}

/// `$标识符` 后面紧跟非 ASCII 字符 ⇒ 判红。成因是平台差异而不是风格：macOS 自带的 bash 3.2
/// 按字节认变量名，实测 `echo "串联确认：git 执行 $entry（$why）"` 在 macos runner 上炸成
/// `entry\ufffd: unbound variable`，`set -u` 让整条 `--check` 当场停下；Linux / Windows 的
/// bash 5 在 UTF-8 locale 下不把全角括号当名字的一部分，所以这条只在三平台 CI 上才现形。
/// 写法统一成 `${var}`：注释也一视同仁——`${}` 永不错，不为区分注释再开一个漏判面。
#[test]
fn shell_variables_before_non_ascii_are_braced() {
    let mut checked = 0_usize;
    let mut offenders: Vec<String> = Vec::new();
    for dir in ["scripts", "crates/trit-host/tests/fixtures/hook"] {
        let entries = std::fs::read_dir(repo_root().join(dir))
            .unwrap_or_else(|error| panic!("读不出 {dir}/：{error}"));
        for entry in entries {
            let path = entry.expect("目录项读不出").path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("sh") {
                continue;
            }
            let rel = path
                .strip_prefix(repo_root())
                .unwrap_or(path.as_path())
                .display()
                .to_string()
                .replace('\\', "/");
            checked += 1;
            for (no, line) in read(&rel).lines().enumerate() {
                let Some(col) = unbraced_expansion_before_non_ascii(line) else {
                    continue;
                };
                let snippet: String = line[col..].chars().take(28).collect();
                offenders.push(format!("{rel}:{}: {snippet}", no + 1));
            }
        }
    }
    assert!(
        checked >= 6,
        "只扫到 {checked} 个 shell 脚本（含夹具），这条判据等于空转"
    );
    assert!(
        offenders.is_empty(),
        "这些 `$var` 紧跟非 ASCII，bash 3.2（macOS）会把它们连字节一起吃进变量名：\n{}",
        offenders.join("\n")
    );
}

/// 返回第一个「`$标识符` 紧跟非 ASCII 字节」的 `$` 偏移；`${...}` 是正确写法，跳过整段。
fn unbraced_expansion_before_non_ascii(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut i = 0_usize;
    while i < bytes.len() {
        if bytes[i] != b'$' {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        if j < bytes.len() && bytes[j] == b'{' {
            while j < bytes.len() && bytes[j] != b'}' {
                j += 1;
            }
            i = j + 1;
            continue;
        }
        let start = j;
        while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
            j += 1;
        }
        if j == start {
            // `$$` / `$?` / `$(…)`：不是标识符，往后一格接着找。
            i += 1;
            continue;
        }
        if j < bytes.len() && bytes[j] >= 0x80 {
            return Some(i);
        }
        i = j;
    }
    None
}

/// 接线断言：cfg 台账里每个平台的 `evidence` 都必须真被 ci.yml 绑到编译目标，而不是只在
/// job 名里出现过。`--report` 不双编译（实测 0.3 秒），漂移在 `ci_platforms` 那一步就判红。
#[test]
fn cfg_ledger_evidence_is_bound_in_the_ci_matrix() {
    let output = run_gate(
        "scripts/cfg_flip_check.py",
        &repo_root(),
        &["--report"],
        &[],
    );
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.status.success(),
        "cfg 台账与 ci.yml 矩阵漂移了（evidence 读不出绑定行 / 有分支没有平台编到）：{text}"
    );
    let ledger = json("docs/cfg-flip-ledger.json");
    let evidences = ledger["ci_platforms"]
        .as_array()
        .unwrap_or_else(|| panic!("ci_platforms 必须是数组"))
        .iter()
        .filter_map(|entry| entry["evidence"].as_str())
        .collect::<Vec<_>>();
    assert!(
        evidences.len() >= 3,
        "台账只剩一两个平台时这条断言就是在空转：{evidences:?}"
    );
    let workflow = read(".github/workflows/ci.yml");
    for evidence in &evidences {
        assert!(
            workflow.contains(evidence),
            "台账声明的 runner {evidence} 在 ci.yml 里根本不存在：{evidences:?}"
        );
    }
}

/// 取 `jobs:` 下某个 job 的原文块（从 `  <job>:` 到下一个同级键或顶格键为止）。
/// 读不出块返回 `None`，由调用方判红——「解析不出来」不等于「没有这个问题」。
fn job_body(workflow: &str, job: &str) -> Option<String> {
    let header = format!("\n  {job}:\n");
    let at = workflow.find(&header)?;
    let rest = &workflow[at + header.len()..];
    let mut out = String::from(header.trim_matches('\n'));
    out.push('\n');
    for line in rest.lines() {
        if !line.trim().is_empty() && !line.starts_with(' ') {
            break; // 顶格键：jobs: 块结束
        }
        if line.starts_with("  ") && !line.starts_with("   ") {
            break; // 同级键：下一个 job
        }
        out.push_str(line);
        out.push('\n');
    }
    Some(out)
}

/// cfg 双编译门 2026-12-08 由观测位升为必需检查，这里钉住升门的三件事：判定步不许再带
/// `continue-on-error`（带了之后 job 的 success 只说明容忍生效，不说明门判了什么——那条腿
/// 判红也照样上报绿），必须真跑 `--check`，以及必须有「日志里读不到判决行就判红」那道
/// fail-closed 断言（脚本崩在中途、退出码 0 却什么都没判，不算绿）。台账少那一行同样判红：
/// job 名是稳定契约，改名要连 `.github/required-checks.txt` 与远端 ruleset 一起改。
#[test]
fn cfg_flip_gate_is_required_and_intolerant() {
    let workflow = read(".github/workflows/ci.yml");
    let body = job_body(&workflow, "cfg-flip")
        .expect("ci.yml 里读不到 jobs.cfg-flip：必需检查的判定者消失了");
    assert!(
        body.contains("name: cfg 双编译门 (ubuntu-latest)"),
        "job 名是稳定契约，改名必须同步台账与 ruleset：{body}"
    );
    assert!(
        !body.contains("continue-on-error"),
        "cfg-flip 已是必需检查，判定步再带容忍就是假绿：{body}"
    );
    assert!(
        body.contains("cfg_flip_check.py") && body.contains("--check"),
        "CI 必须跑 cfg 门本体且带 --check（不带就只报告不拦人）：{body}"
    );
    assert!(
        body.contains("cfg 双编译门：\"") && body.contains("cfg 双编译门：绿"),
        "判决行守卫不许削弱：既要判「读不到判决行」（裸前缀，红也算读到），也要判「绿」。\
         只留后者就等于把红当成没读到，只留前者就放行了判红的运行：{body}"
    );
    assert!(
        body.contains("tee") && body.contains("cfg-flip.log"),
        "判定输出要先落到文件，才谈得上「读不到判决行就判红」：{body}"
    );
    let ledger = read(".github/required-checks.txt");
    assert!(
        ledger
            .lines()
            .map(str::trim)
            .any(|line| line == "cfg 双编译门 (ubuntu-latest)"),
        "job 名必须逐字进必需检查台账：{ledger}"
    );
}

/// TMP 棘轮这次能从 159 压到 126，靠的是 `trit-host` 这 4 个夹具不再手搓临时目录：
/// 守卫在 `Drop` 里删，用例 panic 也删；手搓的那份只在「跑完之后」被残留门数到，
/// 同一次运行里新泄漏的永远不进本轮账（`host` 标签族从 33 到 0 就是这么关的账）。
/// 反空转：同一段文本必须还读得到守卫调用，删掉 4 行 import 也就能骗绿这条。
#[test]
fn host_tmp_fixtures_go_through_the_temp_dir_guard() {
    let mut guard_sites = 0_usize;
    let mut offenders: Vec<String> = Vec::new();
    for rel in [
        "crates/trit-host/tests/checkpoint.rs",
        "crates/trit-host/tests/git_checkpoint.rs",
        "crates/trit-host/tests/session.rs",
        "crates/trit-host/tests/tools.rs",
    ] {
        for (no, line) in read(rel).lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") {
                continue;
            }
            if line.contains("std::env::temp_dir()") {
                offenders.push(format!("{rel}:{}: {trimmed}", no + 1));
            }
            if line.contains("TempDir::new(") || line.contains("TempFile::new(") {
                guard_sites += 1;
            }
        }
    }
    assert!(
        guard_sites >= 4,
        "只认到 {guard_sites} 处守卫调用，这条接线断言在空转"
    );
    assert!(
        offenders.is_empty(),
        "这些夹具又手搓临时目录了（无 Drop，泄漏不进本轮残留账）：\n{}",
        offenders.join("\n")
    );
}
