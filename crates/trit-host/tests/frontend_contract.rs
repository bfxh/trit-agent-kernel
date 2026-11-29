//! 前端交接包的契约测试：golden 报告、原因码、组 fail-closed 与 JSON 稳定性。
//!
//! 这些测试不依赖桌面前端：它们把 `docs/fixtures/frontend/` 当作前端上报，
//! 用内核公开 API 重新计算报告，前端实现必须能复现同一份 golden。

use std::collections::BTreeSet;

use serde_json::Value;
use trit_host::{
    FeatureGate, FeatureGroupSpec, FeatureSpec, FeatureState, FrontendCapabilities, GateReport,
    GateRequest, LockReason,
};

const MATRIX: &str = include_str!("../../../docs/fixtures/frontend/gate-matrix.json");
const CAPABILITIES: &str = include_str!("../../../docs/fixtures/frontend/capabilities.json");
const REQUEST: &str = include_str!("../../../docs/fixtures/frontend/gate-request.json");
const GOLDEN: &str = include_str!("../../../docs/fixtures/frontend/gate-report.golden.json");

const KERNEL_FEATURES: [&str; 12] = [
    "checkpoint.files",
    "checkpoint.git",
    "context.cache_ledger",
    "context.catalog",
    "context.compression",
    "mcp.tools",
    "permission.interactive",
    "session.migration",
    "shell.persistent",
    "turn.assistant_text",
    "turn.cancel",
    "turn.stream",
];

fn frontend(api_level: u32, features: &[&str]) -> FrontendCapabilities {
    let mut capabilities = FrontendCapabilities::new(api_level);
    capabilities
        .features
        .extend(features.iter().map(|id| (*id).to_owned()));
    capabilities
}

fn all_kernel_features() -> Vec<&'static str> {
    KERNEL_FEATURES.to_vec()
}

#[test]
fn golden_report_matches_kernel_defaults() {
    let gate = FeatureGate::kernel_defaults();
    let capabilities: FrontendCapabilities = serde_json::from_str(CAPABILITIES).unwrap();
    let request: GateRequest = serde_json::from_str(REQUEST).unwrap();
    let report = gate.resolve(&capabilities, &request);
    let actual = serde_json::to_value(&report).unwrap();
    let golden: Value = serde_json::from_str(GOLDEN).unwrap();
    assert_eq!(actual, golden);
}

#[test]
fn matrix_fixture_matches_kernel_defaults() {
    let gate = FeatureGate::kernel_defaults();
    let matrix: Value = serde_json::from_str(MATRIX).unwrap();
    let features = matrix["features"].as_array().unwrap();
    assert_eq!(features.len(), gate.specs().count());

    let ids: BTreeSet<&str> = gate.specs().map(|spec| spec.id.as_str()).collect();
    for feature in features {
        let id = feature["id"].as_str().unwrap();
        assert!(ids.contains(id), "matrix has unknown feature {id}");
        let spec = gate
            .specs()
            .find(|spec| spec.id == id)
            .expect("id checked above");
        assert_eq!(feature["min_api_level"], spec.min_api_level);
        assert_eq!(feature["default_enabled"], spec.default_enabled);
        assert_eq!(feature["owner"], spec.owner);
        let requires: Vec<&str> = feature["requires"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item.as_str().unwrap())
            .collect();
        assert_eq!(requires, spec.requires);
    }
    assert!(matrix["groups"].as_array().unwrap().is_empty());
}

#[test]
fn all_lock_reason_codes_and_owners_are_stable() {
    let gate = FeatureGate::new([
        FeatureSpec::new("base", 1),
        FeatureSpec::new("old", 2).owner("kernel.old"),
        FeatureSpec::new("child", 1)
            .requires(["base"])
            .owner("kernel.child"),
    ]);

    let old = gate.resolve(&frontend(1, &["base", "old"]), &GateRequest::default());
    assert!(matches!(
        old.features["old"].reasons[0],
        LockReason::FrontendApiTooOld {
            required: 2,
            actual: 1
        }
    ));
    let notice = old
        .notices
        .iter()
        .find(|notice| notice.feature == "old")
        .unwrap();
    assert_eq!(notice.owner, "frontend");
    assert_eq!(notice.reason.code(), "frontend_api_too_old");

    let missing = gate.resolve(&frontend(1, &["base"]), &GateRequest::default());
    assert_eq!(missing.features["child"].state, FeatureState::Locked);
    assert!(!missing.features["child"].visible);
    assert_eq!(
        missing.features["child"].reasons[0].code(),
        "frontend_feature_missing"
    );

    let dependency = gate.resolve(&frontend(1, &["child"]), &GateRequest::default());
    assert_eq!(
        dependency.features["child"].reasons[0].code(),
        "dependency_unavailable"
    );
    let notice = dependency
        .notices
        .iter()
        .find(|notice| notice.feature == "child")
        .unwrap();
    assert_eq!(notice.owner, "kernel.child");

    let cycle = FeatureGate::new([
        FeatureSpec::new("a", 1).requires(["b"]),
        FeatureSpec::new("b", 1).requires(["a"]),
    ]);
    let report = cycle.resolve(&frontend(1, &["a", "b"]), &GateRequest::default());
    assert!(report.notices.iter().any(|notice| {
        notice.reason.code() == "dependency_cycle"
            || notice.reason.code() == "dependency_unavailable"
    }));
}

#[test]
fn group_is_hidden_if_any_member_is_locked_but_user_disable_does_not_block() {
    let gate = FeatureGate::kernel_defaults().with_groups([FeatureGroupSpec::new(
        "dock",
        ["context.catalog", "context.compression"],
    )]);

    let mut capabilities = frontend(1, &all_kernel_features());
    capabilities.features.remove("context.compression");
    let report = gate.resolve(&capabilities, &GateRequest::default());
    let dock = &report.groups["dock"];
    assert!(!dock.available);
    assert!(!dock.visible);
    assert_eq!(dock.blocked_by, ["context.compression"]);

    let report = gate.resolve(
        &frontend(1, &all_kernel_features()),
        &GateRequest::default().disabling("context.compression"),
    );
    let dock = &report.groups["dock"];
    assert!(dock.available);
    assert!(dock.visible);
    assert!(dock.blocked_by.is_empty());
    assert_eq!(
        report.features["context.compression"].state,
        FeatureState::Disabled
    );
    assert!(report.visible("context.compression"));
}

#[test]
fn explicit_enable_cannot_bypass_a_missing_frontend_entry() {
    let gate = FeatureGate::kernel_defaults();
    let capabilities = frontend(1, &["context.catalog"]);
    let report = gate.resolve(
        &capabilities,
        &GateRequest::default().enabling("shell.persistent"),
    );
    assert_eq!(
        report.features["shell.persistent"].state,
        FeatureState::Locked
    );
    assert!(!report.visible("shell.persistent"));
    assert!(report.notices.iter().any(|notice| {
        notice.feature == "shell.persistent"
            && notice.owner == "frontend"
            && notice.reason.code() == "frontend_feature_missing"
    }));
}

#[test]
fn unknown_frontend_features_are_ignored_without_expanding_the_report() {
    let gate = FeatureGate::kernel_defaults();
    let capabilities = frontend(1, &["context.catalog", "future.unknown"]);
    let report = gate.resolve(&capabilities, &GateRequest::default());
    assert!(!report.features.contains_key("future.unknown"));
    assert!(report.enabled("context.catalog"));
}

#[test]
fn empty_frontend_locks_everything_and_hides_it() {
    let gate = FeatureGate::kernel_defaults();
    let report = gate.resolve(&FrontendCapabilities::new(0), &GateRequest::default());
    assert_eq!(report.features.len(), KERNEL_FEATURES.len());
    assert!(
        report
            .features
            .values()
            .all(|decision| decision.state == FeatureState::Locked && !decision.visible)
    );
    assert!(!report.notices.is_empty());
}

#[test]
fn group_with_unknown_member_fails_closed() {
    let gate = FeatureGate::kernel_defaults().with_groups([FeatureGroupSpec::new(
        "dock",
        ["context.catalog", "missing.feature"],
    )]);
    let report = gate.resolve(
        &frontend(1, &all_kernel_features()),
        &GateRequest::default(),
    );
    let dock = &report.groups["dock"];
    assert!(!dock.available);
    assert!(!dock.visible);
    assert_eq!(dock.blocked_by, ["missing.feature"]);
}

#[test]
fn report_round_trips_json_without_losing_reason_codes() {
    let gate = FeatureGate::kernel_defaults();
    let capabilities: FrontendCapabilities = serde_json::from_str(CAPABILITIES).unwrap();
    let request: GateRequest = serde_json::from_str(REQUEST).unwrap();
    let report = gate.resolve(&capabilities, &request);
    let json = serde_json::to_string(&report).unwrap();
    let back: GateReport = serde_json::from_str(&json).unwrap();
    assert_eq!(report, back);
    assert!(
        back.features
            .values()
            .filter(|decision| decision.state == FeatureState::Locked)
            .all(|decision| !decision.visible && !decision.reasons.is_empty())
    );
}

#[test]
fn interactive_features_follow_api_level_three() {
    let gate = FeatureGate::kernel_defaults();

    // api_level 3 且入口齐全：交互能力按默认开关启用，stream 默认关闭。
    let report = gate.resolve(
        &frontend(3, &all_kernel_features()),
        &GateRequest::default(),
    );
    assert_eq!(
        report.features["turn.assistant_text"].state,
        FeatureState::Enabled
    );
    assert!(report.visible("turn.assistant_text"));
    assert_eq!(report.features["turn.stream"].state, FeatureState::Disabled);
    assert!(report.visible("turn.stream"));
    assert_eq!(report.features["turn.cancel"].state, FeatureState::Enabled);
    assert_eq!(
        report.features["permission.interactive"].state,
        FeatureState::Enabled
    );

    // api_level 2 的前端锁住全部交互能力，并给出 API 过旧的原因。
    let old = gate.resolve(
        &frontend(2, &all_kernel_features()),
        &GateRequest::default(),
    );
    for id in [
        "turn.assistant_text",
        "turn.stream",
        "turn.cancel",
        "permission.interactive",
    ] {
        assert_eq!(old.features[id].state, FeatureState::Locked, "{id}");
        assert!(!old.visible(id), "{id}");
        assert_eq!(
            old.features[id].reasons[0].code(),
            "frontend_api_too_old",
            "{id}"
        );
    }
}
