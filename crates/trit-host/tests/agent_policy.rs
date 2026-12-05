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

/// 跑语言策略门脚本；`python3` / `python` 都没有就判红（查不到不等于没问题）。
fn run_language_gate(root: &std::path::Path, args: &[&str]) -> std::process::Output {
    let script = repo_root().join("scripts/language_policy_scan.py");
    assert!(
        script.is_file(),
        "语言策略门脚本必须存在：{}",
        script.display()
    );
    let mut missing = Vec::new();
    for interpreter in ["python3", "python"] {
        match std::process::Command::new(interpreter)
            .arg(&script)
            .arg("--root")
            .arg(root)
            .args(args)
            .output()
        {
            Ok(output) => return output,
            Err(error) => missing.push(format!("{interpreter}: {error}")),
        }
    }
    panic!("找不到 python3 / python，语言策略门跑不起来：{missing:?}");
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
