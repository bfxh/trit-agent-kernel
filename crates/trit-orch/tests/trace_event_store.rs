mod support;

use std::collections::BTreeMap;

use trit_orch::{
    Error, Ledger, Limits, Observation, Plan, RedactionPolicy, Resources, Snapshot, Task, TaskSpec,
    Ternary, TraceEvent, TraceEventKind, TraceEventStore, TraceLog, TracePayload, TraceStep,
    events_from_step,
};

fn temp_path(tag: &str) -> trit_test_support::TempFile {
    trit_test_support::TempFile::new(&format!("orch-event-store-{tag}"), "jsonl").unwrap()
}

fn replay_step() -> TraceStep {
    let tasks = vec![TaskSpec {
        task: Task {
            id: "a".into(),
            priority: 0,
            duration: 1,
            deps: Vec::new(),
        },
        requirements: Resources::new(1, 1),
        max_tokens: 100,
        epoch: 0,
        ..TaskSpec::default()
    }];
    let snapshot = Snapshot {
        revision: 7,
        observations: BTreeMap::from([(
            "a".into(),
            Observation {
                authorization: Ternary::True,
                freshness: Ternary::True,
                ..Observation::default()
            },
        )]),
    };
    let limits = Limits {
        workers: 1,
        capacity: Resources::new(1, 1),
        tokens: 1_000,
    };
    TraceStep {
        revision: 7,
        tasks,
        snapshot,
        limits,
        ledger: Ledger::new(),
    }
}

#[test]
fn event_store_roundtrips_payloads_in_order() {
    let path = temp_path("roundtrip");
    let store = TraceEventStore::new(path.path());
    assert!(
        store.load().expect("missing file is empty").is_empty(),
        "缺文件应为空"
    );

    let step = replay_step();
    let first = TraceEvent::new("t1", 1, TraceEventKind::PlanPatched, "plan", 100).with_payload(
        TracePayload::Plan {
            revision: step.revision,
            tasks: step.tasks.clone(),
        },
    );
    let second = TraceEvent::new("t1", 2, TraceEventKind::LimitsCaptured, "limits", 100)
        .with_payload(TracePayload::Limits {
            limits: step.limits.clone(),
        });
    store.append(&first).unwrap();
    store.append(&second).unwrap();
    let loaded = store.load().unwrap();
    assert_eq!(loaded.len(), 2, "两条事件都要读回来");
    assert_eq!(loaded[0].payload, first.payload, "载荷必须原样往返");
    assert_eq!(loaded[1].payload, second.payload, "载荷必须原样往返");
    assert_eq!(loaded[0].seq, 1);
    assert_eq!(loaded[1].seq, 2);
    assert_eq!(loaded[0].prev_hash, "", "首条事件的 prev_hash 是创世空串");
    assert_eq!(
        loaded[1].prev_hash, loaded[0].payload_hash,
        "哈希链必须按落盘顺序串上"
    );
    assert!(
        loaded[0].payload_hash.starts_with("sha256:"),
        "载荷摘要必须是抗碰撞哈希"
    );
}

#[test]
fn event_store_rejects_tampered_payload_and_broken_chain() {
    let step = replay_step();
    let seed = |store: &TraceEventStore| {
        store
            .append(
                &TraceEvent::new("t1", 1, TraceEventKind::PlanPatched, "plan", 100).with_payload(
                    TracePayload::Plan {
                        revision: step.revision,
                        tasks: step.tasks.clone(),
                    },
                ),
            )
            .unwrap();
        store
            .append(
                &TraceEvent::new("t1", 2, TraceEventKind::LimitsCaptured, "limits", 100)
                    .with_payload(TracePayload::Limits {
                        limits: step.limits.clone(),
                    }),
            )
            .unwrap();
    };
    let rewrite = |path: &std::path::Path, events: &[TraceEvent]| {
        let lines: Vec<String> = events
            .iter()
            .map(|event| serde_json::to_string(event).unwrap())
            .collect();
        std::fs::write(path, lines.join("\n") + "\n").unwrap();
    };

    // 改掉第一行的载荷内容但保留原摘要：载入必须拒绝。
    let tampered = temp_path("tamper-payload");
    let store = TraceEventStore::new(tampered.path());
    seed(&store);
    let mut events = store.load().unwrap();
    events[0].payload = Some(TracePayload::Plan {
        revision: 999,
        tasks: Vec::new(),
    });
    rewrite(tampered.path(), &events);
    assert!(
        matches!(store.load(), Err(Error::TraceParse { line: 1, .. })),
        "载荷被改必须 fail closed"
    );

    // 摘要对得上但链断了：中间被塞进或删掉过一行。
    let broken = temp_path("tamper-chain");
    let store = TraceEventStore::new(broken.path());
    seed(&store);
    let mut events = store.load().unwrap();
    events[1].prev_hash = "sha256:0000".to_owned();
    rewrite(broken.path(), &events);
    assert!(
        matches!(store.load(), Err(Error::TraceParse { line: 2, .. })),
        "哈希链断裂必须 fail closed"
    );
}

#[test]
fn event_store_reports_bad_line_numbers_and_accepts_crlf() {
    let path = temp_path("bad-line");
    let event = TraceEvent::new("t1", 1, TraceEventKind::TaskSelected, "task", 100);
    let line = serde_json::to_string(&event).unwrap();
    std::fs::write(path.path(), format!("{line}\r\nnot-json\r\n")).unwrap();

    let store = TraceEventStore::new(path.path());
    assert!(matches!(
        store.load(),
        Err(Error::TraceParse { line: 2, .. })
    ));

    std::fs::write(path.path(), format!("{line}\r\n")).unwrap();
    assert_eq!(store.load().unwrap(), vec![event], "CRLF 不能被当成坏行");
}

#[test]
fn event_store_rejects_schema_drift_on_append_and_load() {
    let path = temp_path("schema");
    let store = TraceEventStore::new(path.path());
    let mut drifted = TraceEvent::new("t1", 1, TraceEventKind::TaskSelected, "task", 100);
    drifted.schema = 999;
    assert!(matches!(
        store.append(&drifted),
        Err(Error::TraceSchema {
            found: 999,
            expected: 1
        })
    ));
    assert!(store.load().unwrap().is_empty(), "被拒事件不能落盘");

    std::fs::write(
        path.path(),
        format!("{}\n", serde_json::to_string(&drifted).unwrap()),
    )
    .unwrap();
    assert!(matches!(
        store.load(),
        Err(Error::TraceSchema {
            found: 999,
            expected: 1
        })
    ));
}

#[test]
fn legacy_step_migration_produces_four_events_and_folds_back() {
    let step = replay_step();
    let events = events_from_step("t1", 1, &step, 100);
    assert_eq!(events.len(), 4);
    assert_eq!(
        events.iter().map(|event| event.seq).collect::<Vec<_>>(),
        [1, 2, 3, 4]
    );

    let mut log = TraceLog::new("t1");
    for event in events {
        log.append(event).unwrap();
    }
    assert_eq!(log.latest_step().unwrap(), step);
}

#[test]
fn event_store_migrates_legacy_steps_into_a_replayable_log() {
    let path = temp_path("migrate");
    let store = TraceEventStore::new(path.path());
    let step = replay_step();
    store.append_step("t1", 1, &step, 100).unwrap();

    let log = store.load_log("t1").unwrap();
    let folded = log.latest_step().unwrap();
    assert_eq!(folded, step);

    let plan = Plan::new(folded.revision, folded.tasks.clone()).unwrap();
    let selection = plan
        .select_with_effects(&folded.snapshot, &folded.limits, &folded.ledger)
        .unwrap();
    assert_eq!(selection.selected, ["a"]);
}

#[test]
fn load_rejects_oversized_trace_file() {
    let path = temp_path("oversized");
    std::fs::write(path.path(), "{}").unwrap();
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path.path())
        .unwrap();
    file.set_len(512 * 1024 * 1024 + 1).unwrap();
    drop(file);
    let store = TraceEventStore::new(path.path());
    assert!(store.load().is_err(), "超大轨迹文件必须 fail closed");
}

#[test]
fn concurrent_appends_are_serialized() {
    let path = temp_path("concurrent");
    let store = TraceEventStore::new(path.path());
    // 2026-11-30 那次 CI 红是 `TraceIo`——当时锁竞争与文件系统故障还塌成同一个变体
    // （台账 BUILD-ISSUES.md §6.1）。现在锁那两类已拆成 `TraceLock` / `TraceLockBusy`，
    // 所以下一次红必须一眼分得出是哪一类：路径与 kind 是最小证据集，
    // 不许只留 `unwrap() on an Err value` 给下一个再猜一轮的人。
    let trace = path.path().to_path_buf();
    let mut handles = Vec::new();
    for base in [0u64, 1000u64] {
        let store = store.clone();
        let trace = trace.clone();
        handles.push(std::thread::spawn(move || {
            for index in 0..20u64 {
                let event =
                    TraceEvent::new("t1", base + index, TraceEventKind::TaskSelected, "c", 1);
                store.append(&event).unwrap_or_else(|error| {
                    panic!(
                        "并发 append 判红：trace={} kind={} 原文={error}",
                        trace.display(),
                        error.kind()
                    )
                });
            }
        }));
    }
    for handle in handles {
        handle
            .join()
            .expect("append 线程 panic，成因已在上面那条消息里点名");
    }
    let loaded = TraceEventStore::new(path.path()).load().unwrap();
    assert_eq!(loaded.len(), 40, "并发 append 不能丢事件");
}

#[test]
fn rewrite_replaces_existing_trace_file_without_losing_events() {
    let path = temp_path("rewrite-replace");
    let store = TraceEventStore::new(path.path());
    let step = replay_step();
    let event = TraceEvent::new("t1", 1, TraceEventKind::PlanPatched, "plan", 100).with_payload(
        TracePayload::Plan {
            revision: step.revision,
            tasks: step.tasks.clone(),
        },
    );
    store.append(&event).unwrap();

    // 目标文件已存在：Windows 上 rename 会失败，必须走备份/回滚路径，
    // 不能在替换时把原文件先删掉。
    let changed = store
        .redact_before(u64::MAX, &RedactionPolicy::default())
        .unwrap();
    assert_eq!(changed, 1, "一条带载荷的事件应被重写");
    let loaded = store.load().unwrap();
    assert_eq!(loaded.len(), 1, "重写不能把事件丢成空账本");
    assert_eq!(loaded[0].seq, 1);
}

#[test]
fn lock_busy_and_lock_failure_are_reported_distinctly() {
    // 锁被占与抢锁本身撞上文件系统故障，之前都塌成 TraceIo，读日志分不出成因。
    let event = TraceEvent::new("t1", 0, TraceEventKind::TaskSelected, "c", 1);

    let busy = temp_path("lock-busy");
    let lock = busy.path().with_extension("lock");
    std::fs::create_dir_all(&lock).unwrap();
    // 别的主机持有 ⇒ 永不自动回收，只能等满 5 秒超时。
    std::fs::write(
        lock.join("owner.json"),
        r#"{"pid":1,"host":"another-host","acquired_unix_ms":0}"#,
    )
    .unwrap();
    let error = TraceEventStore::new(busy.path())
        .append(&event)
        .unwrap_err();
    assert!(
        matches!(error, Error::TraceLockBusy { .. }),
        "锁被占应报 TraceLockBusy，得到 {error}"
    );
    assert_eq!(error.kind(), "trace_lock_busy");
    let _ = std::fs::remove_dir_all(&lock);

    let root = trit_test_support::TempDir::new("orch-event-store-lock-fault").unwrap();
    let blocker = root.join("blocker");
    std::fs::write(&blocker, b"not a directory").unwrap();
    let error = TraceEventStore::new(blocker.join("trace.jsonl"))
        .append(&event)
        .unwrap_err();
    assert!(
        matches!(error, Error::TraceLock { .. }),
        "抢锁撞上文件系统故障应报 TraceLock，得到 {error}"
    );
    assert_eq!(error.kind(), "trace_lock");
}
