//! 前端门禁的高压 / 交叉 / 混沌验证。
//!
//! 目标不是“多跑几遍”，而是用确定性随机图与随机开关组合验证契约不变量：
//! locked 必须不可见、enabled 的依赖必须 enabled、组必须 fail-closed、
//! 同一输入必须得到逐字节相同的 JSON。所有随机都带固定种子，失败可复现。

use std::sync::Arc;
use std::time::{Duration, Instant};

use trit_host::{
    FeatureGate, FeatureGroupSpec, FeatureSpec, FeatureState, FrontendCapabilities, GateReport,
    GateRequest,
};

struct Lcg(u64);

impl Lcg {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0
    }

    fn below(&mut self, upper: usize) -> usize {
        (self.next() % upper as u64) as usize
    }
}

fn all_frontend(specs: &[FeatureSpec], api_level: u32) -> FrontendCapabilities {
    let mut capabilities = FrontendCapabilities::new(api_level);
    capabilities
        .features
        .extend(specs.iter().map(|spec| spec.id.clone()));
    capabilities
}

fn chain(n: usize) -> Vec<FeatureSpec> {
    (0..n)
        .map(|index| {
            let spec = FeatureSpec::new(format!("f{index}"), 1).owner("kernel.agent");
            if index == 0 {
                spec
            } else {
                spec.requires([format!("f{}", index - 1)])
            }
        })
        .collect()
}

fn assert_invariants(gate: &FeatureGate, report: &GateReport) {
    let specs: Vec<&FeatureSpec> = gate.specs().collect();
    for (id, decision) in &report.features {
        if decision.state == FeatureState::Locked {
            assert!(!decision.visible, "locked feature {id} must be invisible");
            assert!(
                !decision.reasons.is_empty(),
                "locked feature {id} must explain why"
            );
        }
        if decision.state == FeatureState::Disabled {
            assert!(decision.visible, "disabled feature {id} stays visible");
        }
        if decision.state == FeatureState::Enabled {
            let spec = specs
                .iter()
                .find(|spec| &spec.id == id)
                .expect("report only contains known specs");
            for required in &spec.requires {
                assert!(
                    report.enabled(required),
                    "feature {id} is enabled while dependency {required} is not"
                );
            }
        }
    }

    for (group_id, group) in &report.groups {
        let spec = gate
            .groups()
            .iter()
            .find(|spec| &spec.id == group_id)
            .expect("report only contains known groups");
        let any_locked = spec.members.iter().any(|member| {
            report
                .features
                .get(member)
                .map(|decision| decision.state.is_locked())
                .unwrap_or(true)
        });
        assert_eq!(group.visible, !any_locked, "group {group_id} visibility");
        assert_eq!(
            group.available, !any_locked,
            "group {group_id} availability"
        );
        if any_locked {
            assert!(
                !group.blocked_by.is_empty(),
                "hidden group {group_id} must name its blockers"
            );
        }
    }

    for notice in &report.notices {
        let decision = report
            .features
            .get(&notice.feature)
            .expect("notice must point at a known feature");
        assert!(
            decision.reasons.contains(&notice.reason),
            "notice reason must be present on the decision"
        );
    }
}

#[test]
fn large_chain_resolves_deterministically_within_budget() {
    let specs = chain(1_500);
    let gate = FeatureGate::new(specs.clone());
    let capabilities = all_frontend(&specs, 1);
    let started = Instant::now();
    let first = gate.resolve(&capabilities, &GateRequest::default());
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(10),
        "resolve took {elapsed:?}"
    );
    assert_eq!(first.features.len(), specs.len());
    assert!(
        first
            .features
            .values()
            .all(|decision| decision.state == FeatureState::Enabled)
    );
    let second = gate.resolve(&capabilities, &GateRequest::default());
    assert_eq!(
        serde_json::to_string(&first).unwrap(),
        serde_json::to_string(&second).unwrap()
    );
}

#[test]
fn random_dag_preserves_dependency_and_group_invariants() {
    let mut rng = Lcg::new(0xC0FF_EE00_1234_5678);
    let specs: Vec<FeatureSpec> = (0..800)
        .map(|index| {
            let mut spec = FeatureSpec::new(format!("f{index}"), 1).owner("kernel.agent");
            if index > 0 {
                let deps = rng.below(3);
                let required: Vec<String> = (0..deps)
                    .map(|_| format!("f{}", rng.below(index)))
                    .collect();
                spec = spec.requires(required);
            }
            spec
        })
        .collect();
    let ids: Vec<String> = specs.iter().map(|spec| spec.id.clone()).collect();
    let groups: Vec<FeatureGroupSpec> = (0..40)
        .map(|index| {
            let members: Vec<String> = (0..8).map(|_| ids[rng.below(ids.len())].clone()).collect();
            FeatureGroupSpec::new(format!("g{index}"), members)
        })
        .collect();
    let gate = FeatureGate::new(specs.clone()).with_groups(groups);
    let capabilities = all_frontend(&specs, 1);
    let started = Instant::now();
    let report = gate.resolve(&capabilities, &GateRequest::default());
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(10),
        "resolve took {elapsed:?}"
    );
    assert_invariants(&gate, &report);
}

#[test]
fn full_cycle_is_bounded_and_all_locked() {
    let n = 600;
    let specs: Vec<FeatureSpec> = (0..n)
        .map(|index| {
            FeatureSpec::new(format!("f{index}"), 1)
                .requires([format!("f{}", (index + 1) % n)])
                .owner("kernel.agent")
        })
        .collect();
    let gate = FeatureGate::new(specs.clone());
    let capabilities = all_frontend(&specs, 1);
    let started = Instant::now();
    let report = gate.resolve(&capabilities, &GateRequest::default());
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(10),
        "resolve took {elapsed:?}"
    );
    assert!(
        report
            .features
            .values()
            .all(|decision| decision.state == FeatureState::Locked && !decision.visible)
    );
    assert!(!report.notices.is_empty());
}

#[test]
fn concurrent_resolution_is_stable() {
    let specs = chain(300);
    let gate = Arc::new(FeatureGate::new(specs.clone()));
    let capabilities = Arc::new(all_frontend(&specs, 1));
    let expected =
        serde_json::to_string(&gate.resolve(&capabilities, &GateRequest::default())).unwrap();

    let mut handles = Vec::new();
    for _ in 0..32 {
        let gate = Arc::clone(&gate);
        let capabilities = Arc::clone(&capabilities);
        let expected = expected.clone();
        handles.push(std::thread::spawn(move || {
            for _ in 0..20 {
                let report = gate.resolve(&capabilities, &GateRequest::default());
                assert_eq!(serde_json::to_string(&report).unwrap(), expected);
            }
        }));
    }
    for handle in handles {
        handle.join().expect("resolver must not panic");
    }
}

#[test]
fn random_toggle_matrix_keeps_invariants_and_is_deterministic() {
    let mut rng = Lcg::new(0x5EED_5EED_5EED_5EED);
    let specs: Vec<FeatureSpec> = (0..120)
        .map(|index| {
            let mut spec = FeatureSpec::new(format!("f{index}"), 1).owner("kernel.agent");
            if index > 3 {
                let required: Vec<String> = (0..rng.below(3))
                    .map(|_| format!("f{}", rng.below(index)))
                    .collect();
                spec = spec.requires(required);
            }
            spec
        })
        .collect();
    let ids: Vec<String> = specs.iter().map(|spec| spec.id.clone()).collect();
    let groups: Vec<FeatureGroupSpec> = (0..20)
        .map(|index| {
            let members: Vec<String> = (0..6).map(|_| ids[rng.below(ids.len())].clone()).collect();
            FeatureGroupSpec::new(format!("g{index}"), members)
        })
        .collect();
    let gate = FeatureGate::new(specs.clone()).with_groups(groups);
    let capabilities = all_frontend(&specs, 1);

    for _ in 0..64 {
        let mut request = GateRequest::default();
        for id in &ids {
            match rng.below(10) {
                0..=2 => {
                    request.disable.insert(id.clone());
                }
                3..=4 => {
                    request.enable.insert(id.clone());
                }
                _ => {}
            }
        }
        let first = gate.resolve(&capabilities, &request);
        assert_invariants(&gate, &first);
        let second = gate.resolve(&capabilities, &request);
        assert_eq!(
            serde_json::to_string(&first).unwrap(),
            serde_json::to_string(&second).unwrap()
        );
    }
}

#[test]
fn serde_round_trip_under_load_keeps_every_field() {
    let specs = chain(500);
    let gate = FeatureGate::new(specs.clone());
    let capabilities = all_frontend(&specs, 1);
    let report = gate.resolve(&capabilities, &GateRequest::default());
    let encoded = serde_json::to_string(&report).unwrap();
    for _ in 0..100 {
        let decoded: GateReport = serde_json::from_str(&encoded).unwrap();
        assert_eq!(report, decoded);
    }
}

#[test]
fn group_scale_hides_only_groups_with_locked_members() {
    let specs: Vec<FeatureSpec> = (0..1_000)
        .map(|index| FeatureSpec::new(format!("f{index}"), 1).owner("kernel.agent"))
        .collect();
    let groups: Vec<FeatureGroupSpec> = (0..100)
        .map(|index| {
            let members: Vec<String> = (0..10)
                .map(|offset| format!("f{}", index * 10 + offset))
                .collect();
            FeatureGroupSpec::new(format!("g{index}"), members)
        })
        .collect();
    let gate = FeatureGate::new(specs.clone()).with_groups(groups);
    let mut capabilities = all_frontend(&specs, 1);
    let report = gate.resolve(&capabilities, &GateRequest::default());
    assert!(report.groups.values().all(|group| group.visible));

    capabilities.features.remove("f555");
    let report = gate.resolve(&capabilities, &GateRequest::default());
    let affected = &report.groups["g55"];
    assert!(!affected.visible);
    assert!(affected.blocked_by.contains(&"f555".to_owned()));
    assert!(
        report
            .groups
            .iter()
            .filter(|(id, _)| id.as_str() != "g55")
            .all(|(_, group)| group.visible)
    );
}
