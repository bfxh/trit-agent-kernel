//! Fleet 执行层的端到端不变量：依赖顺序、并发上限、失败传播、取消归类与稳定引用。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use trit_core::value::Ternary;
use trit_orch::{
    DelegationStatus, Dependency, FailureKind, FleetArtifact, FleetConfig, FleetInput,
    FleetJobError, FleetOutput, OutputContract, OutputFormat, Plan, Task, TaskSpec, execute,
    execute_with_handoff,
};
use trit_schedule::runtime::CancelToken;

fn spec(id: &str, deps: Vec<Dependency>) -> TaskSpec {
    TaskSpec {
        task: Task {
            id: id.into(),
            duration: 1,
            priority: 0,
            deps,
        },
        ..TaskSpec::default()
    }
}

fn required(task: &str) -> Dependency {
    Dependency {
        task: task.into(),
        required: Ternary::True,
    }
}

#[test]
fn fleet_runs_dependency_chain_in_order() {
    let plan = Plan::new(
        7,
        vec![
            spec("a", vec![]),
            spec("b", vec![required("a")]),
            spec("c", vec![required("b")]),
        ],
    )
    .unwrap();
    let order = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&order);
    let report = execute(
        &plan,
        FleetConfig::new(2),
        CancelToken::new(),
        move |spec, _cancel| {
            seen.lock().unwrap().push(spec.task.id.clone());
            Ok(FleetOutput {
                content: format!("done {}", spec.task.id).into_bytes(),
                tokens: 3,
                proved: true,
            })
        },
    )
    .unwrap();

    assert_eq!(*order.lock().unwrap(), vec!["a", "b", "c"]);
    assert_eq!(report.completed, vec!["a", "b", "c"]);
    assert!(report.failed.is_none());
    for id in ["a", "b", "c"] {
        let result = report.result(id).unwrap();
        assert!(result.reusable(), "{id} not reusable");
        assert_eq!(result.epoch, 0);
        assert!(
            result.reference().starts_with(&format!("{id}@0#")),
            "{id}: {}",
            result.reference()
        );
        assert_eq!(result.tokens, 3);
    }
    assert_eq!(report.references().len(), 3);
}

#[test]
fn downstream_receives_only_its_direct_proved_upstream() {
    let plan = Plan::new(
        9,
        vec![
            spec("a", vec![]),
            spec("b", vec![required("a")]),
            spec("c", vec![required("b")]),
        ],
    )
    .unwrap();
    let seen = Arc::new(Mutex::new(BTreeMap::new()));
    let recorded = Arc::clone(&seen);
    let report = execute_with_handoff(
        &plan,
        FleetConfig::new(1),
        CancelToken::new(),
        move |spec, _cancel, input: &FleetInput| {
            recorded.lock().unwrap().insert(
                spec.task.id.clone(),
                input
                    .upstream
                    .iter()
                    .map(|artifact| artifact.task.clone())
                    .collect::<Vec<_>>(),
            );
            Ok(FleetOutput {
                content: format!("out {}", spec.task.id).into_bytes(),
                tokens: 1,
                proved: true,
            })
        },
    )
    .unwrap();

    assert!(seen.lock().unwrap()["a"].is_empty());
    assert_eq!(seen.lock().unwrap()["b"], vec!["a"]);
    assert_eq!(seen.lock().unwrap()["c"], vec!["b"]);
    let artifact = report.handoff("b").expect("b 已证实完成");
    assert_eq!(artifact.content, b"out b");
    assert!(artifact.reference().starts_with("b@0#"));
    assert!(report.handoff("missing").is_none());
}

#[test]
fn handoff_render_is_budgeted() {
    let input = FleetInput {
        upstream: vec![FleetArtifact {
            task: "a".into(),
            epoch: 0,
            digest: "d".into(),
            content: "x".repeat(100).into_bytes(),
            contract: None,
        }],
    };
    let rendered = input.render(10);
    assert_eq!(rendered.chars().count(), 10);
    assert!(!rendered.contains(&"x".repeat(5)));
    assert!(rendered.starts_with("\n### 上游"));
}

#[test]
fn output_contract_rejects_malformed_json_before_handoff() {
    let mut producer = spec("a", vec![]);
    producer.output = Some(OutputContract {
        format: OutputFormat::Json,
        max_bytes: 256,
        ..OutputContract::default()
    });
    let plan = Plan::new(9, vec![producer, spec("b", vec![required("a")])]).unwrap();
    let report = execute_with_handoff(
        &plan,
        FleetConfig::new(2),
        CancelToken::new(),
        |task: &TaskSpec, _cancel, _input| {
            if task.task.id == "a" {
                Ok(FleetOutput {
                    content: b"not json".to_vec(),
                    tokens: 1,
                    proved: true,
                })
            } else {
                Ok(FleetOutput {
                    content: b"should not run".to_vec(),
                    tokens: 1,
                    proved: true,
                })
            }
        },
    )
    .unwrap();

    assert!(report.completed.is_empty());
    assert!(report.handoff("a").is_none());
    assert!(report.handoff("b").is_none());
    let failure = report.failed.expect("契约失败必须进入报告");
    assert_eq!(failure.task, "a");
    assert_eq!(failure.kind, FailureKind::Semantic);
    assert!(failure.message.contains("JSON"), "{}", failure.message);
}

#[test]
fn output_contract_rejects_missing_json_key() {
    let mut producer = spec("a", vec![]);
    producer.output = Some(OutputContract {
        format: OutputFormat::Json,
        required_json_keys: vec!["answer".into(), "evidence".into()],
        ..OutputContract::default()
    });
    let plan = Plan::new(12, vec![producer]).unwrap();
    let report = execute_with_handoff(
        &plan,
        FleetConfig::new(1),
        CancelToken::new(),
        |_task: &TaskSpec, _cancel, _input| {
            Ok(FleetOutput {
                content: br#"{"answer":42}"#.to_vec(),
                tokens: 1,
                proved: true,
            })
        },
    )
    .unwrap();

    let failure = report.failed.expect("缺少必填字段必须进入报告");
    assert_eq!(failure.kind, FailureKind::Semantic);
    assert!(failure.message.contains("evidence"), "{}", failure.message);
}

#[test]
fn output_contract_rejects_missing_text_section() {
    let mut producer = spec("a", vec![]);
    producer.output = Some(OutputContract {
        format: OutputFormat::Text,
        required_text_sections: vec!["结论".into(), "证据".into()],
        ..OutputContract::default()
    });
    let plan = Plan::new(13, vec![producer]).unwrap();
    let report = execute_with_handoff(
        &plan,
        FleetConfig::new(1),
        CancelToken::new(),
        |_task: &TaskSpec, _cancel, _input| {
            Ok(FleetOutput {
                content: "# 结论\n完成".as_bytes().to_vec(),
                tokens: 1,
                proved: true,
            })
        },
    )
    .unwrap();

    let failure = report.failed.expect("缺少必含章节必须进入报告");
    assert_eq!(failure.kind, FailureKind::Semantic);
    assert!(failure.message.contains("证据"), "{}", failure.message);
}

#[test]
fn output_contract_accepts_declared_text_sections() {
    let mut producer = spec("a", vec![]);
    producer.output = Some(OutputContract {
        format: OutputFormat::Text,
        required_text_sections: vec!["结论".into()],
        ..OutputContract::default()
    });
    let plan = Plan::new(14, vec![producer]).unwrap();
    let report = execute_with_handoff(
        &plan,
        FleetConfig::new(1),
        CancelToken::new(),
        |_task: &TaskSpec, _cancel, _input| {
            Ok(FleetOutput {
                content: "# 结论\n完成".as_bytes().to_vec(),
                tokens: 1,
                proved: true,
            })
        },
    )
    .unwrap();

    assert_eq!(report.completed, vec!["a".to_string()]);
    assert!(report.handoff("a").is_some());
}

#[test]
fn output_contract_rejects_text_section_inside_a_code_fence() {
    let mut producer = spec("a", vec![]);
    producer.output = Some(OutputContract {
        format: OutputFormat::Text,
        required_text_sections: vec!["结论".into()],
        ..OutputContract::default()
    });
    let plan = Plan::new(15, vec![producer]).unwrap();
    let report = execute_with_handoff(
        &plan,
        FleetConfig::new(1),
        CancelToken::new(),
        |_task: &TaskSpec, _cancel, _input| {
            Ok(FleetOutput {
                content: "```text\n# 结论\n```\n".as_bytes().to_vec(),
                tokens: 1,
                proved: true,
            })
        },
    )
    .unwrap();

    let failure = report.failed.expect("代码围栏里的标题不是章节");
    assert_eq!(failure.kind, FailureKind::Semantic);
    assert!(failure.message.contains("结论"), "{}", failure.message);
}

#[test]
fn output_contract_enforces_the_byte_limit() {
    let mut producer = spec("a", vec![]);
    producer.output = Some(OutputContract {
        format: OutputFormat::Text,
        max_bytes: 4,
        ..OutputContract::default()
    });
    let plan = Plan::new(11, vec![producer]).unwrap();
    let report = execute_with_handoff(
        &plan,
        FleetConfig::new(1),
        CancelToken::new(),
        |_task: &TaskSpec, _cancel, _input| {
            Ok(FleetOutput {
                content: b"12345".to_vec(),
                tokens: 1,
                proved: true,
            })
        },
    )
    .unwrap();

    let failure = report.failed.expect("超限必须进入报告");
    assert_eq!(failure.kind, FailureKind::Semantic);
    assert!(failure.message.contains("超过上限"), "{}", failure.message);
}

#[test]
fn output_contract_is_carried_into_handoff() {
    let mut producer = spec("a", vec![]);
    let contract = OutputContract {
        format: OutputFormat::Json,
        max_bytes: 256,
        required_json_keys: vec!["answer".into()],
        ..OutputContract::default()
    };
    producer.output = Some(contract.clone());
    let plan = Plan::new(10, vec![producer, spec("b", vec![required("a")])]).unwrap();
    let report = execute_with_handoff(
        &plan,
        FleetConfig::new(2),
        CancelToken::new(),
        |task: &TaskSpec, _cancel, _input| {
            let content = if task.task.id == "a" {
                br#"{"answer":42}"#.to_vec()
            } else {
                b"done".to_vec()
            };
            Ok(FleetOutput {
                content,
                tokens: 1,
                proved: true,
            })
        },
    )
    .unwrap();

    let artifact = report.handoff("a").expect("合法 JSON 应进入 handoff");
    assert_eq!(artifact.contract, Some(contract));
    assert_eq!(artifact.content, br#"{"answer":42}"#);
}

#[test]
fn unproved_output_is_failed_and_downstream_deferred() {
    let plan = Plan::new(8, vec![spec("a", vec![]), spec("b", vec![required("a")])]).unwrap();
    let started = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&started);
    let report = execute(
        &plan,
        FleetConfig::new(1),
        CancelToken::new(),
        move |spec, _cancel| {
            seen.lock().unwrap().push(spec.task.id.clone());
            Ok(FleetOutput {
                content: b"looks done".to_vec(),
                tokens: 2,
                proved: false,
            })
        },
    )
    .unwrap();

    assert_eq!(*started.lock().unwrap(), vec!["a"], "下游不能开始");
    let failure = report.failed.as_ref().expect("unproved 必须记失败");
    assert_eq!(failure.task, "a");
    assert_eq!(failure.kind, FailureKind::Unverified);
    assert!(!failure.retryable(), "没有完成证据不能自动重试");
    assert!(
        failure.message.contains("host-proved completion"),
        "{}",
        failure.message
    );
    assert_eq!(report.deferred, vec!["b"]);
    assert!(!report.reusable("a"));
    assert!(!report.reusable("b"));
}

#[test]
fn only_transient_failures_are_marked_retryable() {
    let plan = Plan::new(15, vec![spec("a", vec![])]).unwrap();
    for (kind, retryable) in [
        (FailureKind::Transient, true),
        (FailureKind::Policy, false),
        (FailureKind::Semantic, false),
        (FailureKind::Unverified, false),
        (FailureKind::Unknown, false),
    ] {
        let report = execute_with_handoff(
            &plan,
            FleetConfig::new(1),
            CancelToken::new(),
            move |_spec, _cancel, _input: &FleetInput| {
                Err(FleetJobError::new(kind, "classified failure"))
            },
        )
        .unwrap();
        let failure = report.failed.as_ref().expect("必须记录失败");
        assert_eq!(failure.task, "a");
        assert_eq!(failure.kind, kind);
        assert_eq!(failure.retryable(), retryable, "{kind:?}");
        assert_eq!(report.failed_is_retryable(), retryable, "{kind:?}");
    }
}

#[test]
fn fleet_respects_worker_limit() {
    let plan = Plan::new(
        1,
        vec![
            spec("a", vec![]),
            spec("b", vec![]),
            spec("c", vec![]),
            spec("d", vec![]),
        ],
    )
    .unwrap();
    let live = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let (live_job, peak_job) = (Arc::clone(&live), Arc::clone(&peak));
    let report = execute(
        &plan,
        FleetConfig::new(2),
        CancelToken::new(),
        move |_spec, _cancel| {
            let now = live_job.fetch_add(1, Ordering::SeqCst) + 1;
            peak_job.fetch_max(now, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(20));
            live_job.fetch_sub(1, Ordering::SeqCst);
            Ok(FleetOutput {
                content: b"x".to_vec(),
                tokens: 1,
                proved: true,
            })
        },
    )
    .unwrap();

    assert_eq!(report.completed.len(), 4);
    let peak = peak.load(Ordering::SeqCst);
    assert!(peak <= 2, "peak concurrency {peak} exceeded worker limit 2");
    assert_eq!(report.metrics.started, 4);
}

#[test]
fn fleet_propagates_failure_and_defers_downstream() {
    let plan = Plan::new(
        1,
        vec![
            spec("a", vec![]),
            spec("b", vec![required("a")]),
            spec("c", vec![required("b")]),
        ],
    )
    .unwrap();
    let ran = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&ran);
    let report = execute(
        &plan,
        FleetConfig::new(1),
        CancelToken::new(),
        move |spec, _cancel| {
            seen.lock().unwrap().push(spec.task.id.clone());
            if spec.task.id == "b" {
                return Err("boom".into());
            }
            Ok(FleetOutput {
                content: b"ok".to_vec(),
                tokens: 1,
                proved: true,
            })
        },
    )
    .unwrap();

    assert!(!ran.lock().unwrap().contains(&"c".to_string()));
    assert_eq!(report.failed.as_ref().unwrap().task, "b");
    assert!(matches!(
        report.result("b").unwrap().status,
        DelegationStatus::Failed { .. }
    ));
    assert!(!report.reusable("b"));
    // 未显式取消：下游记 Deferred，而不是 Aborted。
    assert!(matches!(
        report.result("c").unwrap().status,
        DelegationStatus::Deferred
    ));
    assert_eq!(report.deferred, vec!["c"]);
    assert!(report.cancelled.is_empty());
    assert!(!report.reusable("c"));
    assert!(report.reusable("a"));
}

#[test]
fn fleet_marks_not_started_as_aborted_on_cancel() {
    let plan = Plan::new(1, vec![spec("a", vec![]), spec("b", vec![required("a")])]).unwrap();
    let report = execute(
        &plan,
        FleetConfig::new(1),
        CancelToken::new(),
        move |_spec, cancel| {
            cancel.cancel();
            Ok(FleetOutput {
                content: b"ok".to_vec(),
                tokens: 1,
                proved: true,
            })
        },
    )
    .unwrap();

    assert_eq!(report.completed, vec!["a"]);
    assert!(matches!(
        report.result("b").unwrap().status,
        DelegationStatus::Aborted
    ));
    assert!(!report.reusable("b"));
}

#[test]
fn fleet_defers_unknown_dependencies() {
    let optional_unknown = Dependency {
        task: "a".into(),
        required: Ternary::Unknown,
    };
    let plan = Plan::new(
        1,
        vec![spec("a", vec![]), spec("b", vec![optional_unknown])],
    )
    .unwrap();
    let report = execute(
        &plan,
        FleetConfig::new(1),
        CancelToken::new(),
        |_spec, _cancel| {
            Ok(FleetOutput {
                content: b"ok".to_vec(),
                tokens: 1,
                proved: true,
            })
        },
    )
    .unwrap();

    assert_eq!(report.completed, vec!["a"]);
    assert_eq!(report.deferred, vec!["b"]);
    assert!(matches!(
        report.result("b").unwrap().status,
        DelegationStatus::Deferred
    ));
    assert!(!report.reusable("b"));
}

#[test]
fn fleet_reference_is_stable_across_runs_and_tracks_epoch() {
    let plan = Plan::new(1, vec![spec("a", vec![])]).unwrap();
    let run = |plan: &Plan| {
        execute(
            plan,
            FleetConfig::new(1),
            CancelToken::new(),
            |_spec, _cancel| {
                Ok(FleetOutput {
                    content: b"same".to_vec(),
                    tokens: 0,
                    proved: true,
                })
            },
        )
        .unwrap()
        .result("a")
        .unwrap()
        .reference()
    };
    let first = run(&plan);
    let second = run(&plan);
    assert_eq!(first, second, "same content must yield the same reference");

    let mut bumped = spec("a", vec![]);
    bumped.epoch = 2;
    let plan = Plan::new(2, vec![bumped]).unwrap();
    let third = run(&plan);
    assert_ne!(first, third, "epoch change must change the reference");
    assert!(third.starts_with("a@2#"));
}

#[test]
fn fleet_rejects_zero_workers() {
    let plan = Plan::new(1, vec![spec("a", vec![])]).unwrap();
    let error = execute(
        &plan,
        FleetConfig::new(0),
        CancelToken::new(),
        |_spec, _cancel| {
            Ok(FleetOutput {
                content: Vec::new(),
                tokens: 0,
                proved: true,
            })
        },
    )
    .unwrap_err();
    assert_eq!(error.kind(), "no_workers");
}
