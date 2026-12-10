//! 共享幂等账本：claim/renew/complete 协议，以及两台远端共享账本时的单次执行。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use trit_host::remote_ledger::{self, Claim};
use trit_host::{
    LedgerServer, LedgerServerConfig, RemotePlanConfig, RemoteServer, RemoteServerConfig,
    run_remote_plan_with_table, run_remote_subagent, run_remote_subagent_reply,
};
use trit_orch::{
    AccessMode, CancelToken, CapsuleEntry, ContextCapsule, DelegationStatus, NodeTable, Plan,
    RemoteEndpoint, RemoteNode, SubagentProfile, SubagentRequest, SubagentResponse, Task, TaskSpec,
    decode_frame, encode_frame,
};

fn task(id: &str) -> TaskSpec {
    TaskSpec {
        task: Task {
            id: id.into(),
            duration: 1,
            priority: 0,
            deps: Vec::new(),
        },
        max_tokens: 100,
        ..TaskSpec::default()
    }
}

fn request() -> SubagentRequest {
    request_for(&task("t1"))
}

fn request_for(task: &TaskSpec) -> SubagentRequest {
    let capsule = ContextCapsule::inherit(
        vec![CapsuleEntry {
            key: "goal".into(),
            value: "remote".into(),
        }],
        &["goal"],
        64,
    )
    .unwrap();
    let profile = SubagentProfile {
        name: "child".into(),
        access: AccessMode::ReadOnly,
        write_roots: Vec::new(),
        tools: vec!["read_file".into()],
        max_tokens: 100,
    };
    SubagentRequest::new(task, capsule, profile)
}

fn endpoint(url: &str, token: Option<&str>, timeout_secs: u64) -> RemoteEndpoint {
    RemoteEndpoint {
        url: url.into(),
        auth_token: token.map(Into::into),
        timeout_secs,
    }
}

fn state_file(tag: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "trit-ledger-state-{}-{tag}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    path
}

fn request_status(address: &str, method: &str, path: &str, authorization: Option<&str>) -> String {
    let auth = authorization
        .map(|value| format!("Authorization: {value}\r\n"))
        .unwrap_or_default();
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: test\r\n{auth}Content-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    // Windows 上服务端 close 可能变成 RST；已读到的状态行仍然有效。
    match stream.read_to_string(&mut response) {
        Ok(_) => {}
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
            ) => {}
        Err(error) => panic!("ledger response read failed: {error}"),
    }
    response.lines().next().unwrap_or_default().to_string()
}

#[test]
fn state_file_is_single_writer() {
    let path = state_file("single-writer");
    let lock_path = std::path::PathBuf::from(format!("{}.lock", path.display()));
    let _ = std::fs::remove_file(&lock_path);

    let first =
        LedgerServer::bind(LedgerServerConfig::new("127.0.0.1:0").with_state_path(&path)).unwrap();
    let error =
        match LedgerServer::bind(LedgerServerConfig::new("127.0.0.1:0").with_state_path(&path)) {
            Ok(_) => panic!("a second ledger must not share the same state file"),
            Err(error) => error,
        };
    assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse, "{error}");
    assert!(error.to_string().contains(".lock"), "{error}");

    // 进程退出（这里是 drop）后锁必须释放，重启才能接回同一份日志。
    drop(first);
    let restarted =
        LedgerServer::bind(LedgerServerConfig::new("127.0.0.1:0").with_state_path(&path)).unwrap();
    drop(restarted);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&lock_path);
}

#[test]
fn ledger_health_is_read_only_and_requires_bearer() {
    let server =
        LedgerServer::bind(LedgerServerConfig::new("127.0.0.1:0").with_token("secret")).unwrap();
    let address = server.addr().unwrap().to_string();
    let handle = thread::spawn(move || {
        for _ in 0..6 {
            server.serve_once().unwrap();
        }
    });

    assert_eq!(
        request_status(&address, "GET", "/health", Some("Bearer secret")),
        "HTTP/1.1 200 OK"
    );
    for header in [None, Some("Bearer secre"), Some("Bearer secretx")] {
        assert_eq!(
            request_status(&address, "GET", "/health", header),
            "HTTP/1.1 401 Unauthorized",
            "health must use the same bearer as the ledger"
        );
    }
    assert_eq!(
        request_status(&address, "GET", "/claim", Some("Bearer secret")),
        "HTTP/1.1 405 Method Not Allowed"
    );
    assert_eq!(
        request_status(&address, "POST", "/health", Some("Bearer secret")),
        "HTTP/1.1 405 Method Not Allowed"
    );
    handle.join().unwrap();
}

#[test]
fn ledger_limits_connections_with_503() {
    let ledger = Arc::new(
        LedgerServer::bind(LedgerServerConfig::new("127.0.0.1:0").with_max_connections(1)).unwrap(),
    );
    let address = ledger.addr().unwrap();
    let running = Arc::clone(&ledger);
    thread::spawn(move || running.serve_forever().unwrap());

    // 第一条连接不发请求，只占住唯一的槽位。
    let first = TcpStream::connect(address).unwrap();
    thread::sleep(Duration::from_millis(150));

    // 超额连接在读取协议前就被拒绝，避免慢客户端拖住账本线程。
    let second = TcpStream::connect(address).unwrap();
    second
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(second);
    let mut status = String::new();
    reader.read_line(&mut status).unwrap();
    assert!(
        status.starts_with("HTTP/1.1 503"),
        "excess ledger connection must be rejected with 503, got {status}"
    );

    drop(first);
    drop(ledger);
}

#[test]
fn ledger_bounds_request_read_time_with_408() {
    // 总时限 1200ms，客户端每 150ms 滴一个字节：任意空档都远小于时限，按「空闲超时」
    // 切的实现要等到最后一次写入之后 1200ms 才切断，末尾那条耗时断言把两者分开。
    const READ_TIMEOUT_MS: u64 = 1200;
    const DRIP_STEP_MS: u64 = 150;
    const DRIPS: u64 = 6;
    // 最后一次写入必须留在时限之外：服务端发完 408 就关连接，之后再写会被对端回 RST，
    // macOS 的 RST 会把已排队的响应一起丢掉（实测读回空串，就是这条用例在
    // macos-latest 上红过一次的原因）。
    const WRITE_CUTOFF_MS: u64 = READ_TIMEOUT_MS - 250;
    let mut child = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("remote-ledger")
        .arg("--bind")
        .arg("127.0.0.1:0")
        .arg("--once")
        .arg("--request-read-timeout-ms")
        .arg(READ_TIMEOUT_MS.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let value: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    let address = value["bind"].as_str().unwrap();

    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut writer = stream.try_clone().unwrap();
    let sent_at = Instant::now();
    let drip = thread::spawn(move || {
        let elapsed_ms = |at: Instant| at.elapsed().as_millis() as u64;
        let mut marks = Vec::new();
        writer
            .write_all(b"POST /claim HTTP/1.1\r\nHost: test\r\nX-Trit-Idempotency: a@1\r\nX-Slow: ")
            .unwrap();
        marks.push(elapsed_ms(sent_at));
        for _ in 0..DRIPS {
            thread::sleep(Duration::from_millis(DRIP_STEP_MS));
            if elapsed_ms(sent_at) >= WRITE_CUTOFF_MS || writer.write_all(b"a").is_err() {
                break;
            }
            marks.push(elapsed_ms(sent_at));
        }
        marks
    });
    let mut response = Vec::new();
    match std::io::Read::read_to_end(&mut stream, &mut response) {
        Ok(_) => {}
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
            ) => {}
        Err(error) => panic!("ledger response read failed: {error}"),
    }
    let elapsed = sent_at.elapsed();
    let response = String::from_utf8(response).unwrap();
    let marks = drip.join().expect("滴字节的线程没能收尾");
    let _ = child.kill();
    let _ = child.wait();
    // 空档一旦接近时限，空闲超时也会在同一刻切断，耗时断言就白判了——当场点名。
    let mut max_gap_ms = marks.first().copied().unwrap_or(0);
    for pair in marks.windows(2) {
        max_gap_ms = max_gap_ms.max(pair[1].saturating_sub(pair[0]));
    }
    assert!(
        max_gap_ms < READ_TIMEOUT_MS,
        "相邻两次写入最大空档 {max_gap_ms}ms，已逼近 {READ_TIMEOUT_MS}ms 时限：本次分不出总时限与空闲超时"
    );
    let last_write_ms = marks.last().copied().unwrap_or(0);
    assert!(
        last_write_ms < READ_TIMEOUT_MS,
        "最后一次写入落在 {last_write_ms}ms，已在时限之后：对端的 RST 会吞掉排队的 408"
    );
    assert!(
        response.starts_with("HTTP/1.1 408"),
        "slow ledger request must hit the total read deadline, got {response}"
    );
    assert!(
        elapsed >= Duration::from_millis(READ_TIMEOUT_MS - 200),
        "408 比总时限早到，读取被提前切断：耗时 {:?}",
        elapsed
    );
    let idle_cut_ms = last_write_ms + READ_TIMEOUT_MS;
    assert!(
        elapsed < Duration::from_millis(idle_cut_ms.min(READ_TIMEOUT_MS + 700)),
        "408 撑过了总时限、直到最后一次写入后 {READ_TIMEOUT_MS}ms 才到：按的是空闲超时。耗时 {elapsed:?}"
    );
}

#[test]
fn ledger_claim_complete_and_pending_takeover() {
    let ledger = Arc::new(
        LedgerServer::bind(
            LedgerServerConfig::new("127.0.0.1:0")
                .with_token("t")
                .with_pending_ttl(Duration::from_millis(120)),
        )
        .unwrap(),
    );
    let address = ledger.addr().unwrap();
    let running = Arc::clone(&ledger);
    thread::spawn(move || running.serve_forever().unwrap());
    let ledger_endpoint = endpoint(&format!("http://{address}"), Some("t"), 5);

    let Claim::New { lease: lease_one } = remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap()
    else {
        panic!("expected first claim to win");
    };
    assert_eq!(
        remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap(),
        Claim::Pending
    );

    // 占位过期后可被接管，旧持有者的令牌同时失效。
    thread::sleep(Duration::from_millis(160));
    let Claim::New { lease: lease_two } = remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap()
    else {
        panic!("expected expired lease to be taken over");
    };

    let frame = encode_frame(&SubagentResponse {
        task: "t1".into(),
        epoch: 0,
        status: DelegationStatus::Completed,
        content: b"done".to_vec(),
        tokens: 0,
        model: None,
        usage: None,
        dissent: None,
    })
    .unwrap();
    assert!(
        remote_ledger::renew(&ledger_endpoint, "t1@0", &lease_one).is_err(),
        "a stale owner must not renew"
    );
    assert!(
        remote_ledger::complete(&ledger_endpoint, "t1@0", &lease_one, &frame).is_err(),
        "a stale owner must not write the completion"
    );
    remote_ledger::complete(&ledger_endpoint, "t1@0", &lease_two, &frame).unwrap();
    assert!(
        remote_ledger::complete(&ledger_endpoint, "t1@0", &lease_two, &frame).is_ok(),
        "the recorded owner may repeat its completion idempotently"
    );
    assert!(
        remote_ledger::complete(&ledger_endpoint, "t1@0", &lease_one, &frame).is_err(),
        "a stale lease must not be told that its completion won"
    );
    assert!(
        remote_ledger::renew(&ledger_endpoint, "t1@0", &lease_two).is_err(),
        "a completed key must not be renewed"
    );
    match remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap() {
        Claim::Done(body) => {
            let mut buffer = body;
            let response: SubagentResponse = decode_frame(&mut buffer).unwrap().unwrap();
            assert_eq!(response.task, "t1");
            assert!(matches!(response.status, DelegationStatus::Completed));
        }
        other => panic!("expected Done, got {other:?}"),
    }
    assert_eq!(ledger.completions(), 1);

    // 错误的 token 一律拒绝。
    let unauthorized = endpoint(&format!("http://{address}"), Some("wrong"), 5);
    assert!(remote_ledger::claim(&unauthorized, "t2@0").is_err());
}

#[test]
fn two_nodes_share_ledger_and_execute_once() {
    let ledger = Arc::new(LedgerServer::bind(LedgerServerConfig::new("127.0.0.1:0")).unwrap());
    let ledger_address = ledger.addr().unwrap();
    let ledger_url = format!("http://{ledger_address}");
    let running_ledger = Arc::clone(&ledger);
    thread::spawn(move || running_ledger.serve_forever().unwrap());

    let node_a = Arc::new(
        RemoteServer::bind(
            RemoteServerConfig::new("127.0.0.1:0")
                .with_sleep_ms(500)
                .with_ledger(endpoint(&ledger_url, None, 5)),
        )
        .unwrap(),
    );
    let node_b = Arc::new(
        RemoteServer::bind(
            RemoteServerConfig::new("127.0.0.1:0")
                .with_sleep_ms(500)
                .with_ledger(endpoint(&ledger_url, None, 5)),
        )
        .unwrap(),
    );
    let url_a = format!("http://{}/run", node_a.addr().unwrap());
    let url_b = format!("http://{}/run", node_b.addr().unwrap());

    let server_a = Arc::clone(&node_a);
    let server_b = Arc::clone(&node_b);
    let handle_a = thread::spawn(move || server_a.serve_once().unwrap());
    let handle_b = thread::spawn(move || server_b.serve_once().unwrap());

    let barrier = Arc::new(Barrier::new(2));
    let barrier_a = Arc::clone(&barrier);
    let barrier_b = Arc::clone(&barrier);
    let handle_client_a = thread::spawn(move || {
        barrier_a.wait();
        run_remote_subagent(&endpoint(&url_a, None, 30), &request()).unwrap()
    });
    let handle_client_b = thread::spawn(move || {
        barrier_b.wait();
        run_remote_subagent(&endpoint(&url_b, None, 30), &request()).unwrap()
    });

    let result_a = handle_client_a.join().unwrap();
    let result_b = handle_client_b.join().unwrap();
    assert!(result_a.reusable(), "{:?}", result_a.status);
    assert!(result_b.reusable(), "{:?}", result_b.status);
    assert_eq!(result_a.digest, result_b.digest);
    // 两次 complete 调用才说明执行了两次；共享账本下必须只有一次。
    assert_eq!(ledger.completions(), 1, "duplicate remote execution");
    handle_a.join().unwrap();
    handle_b.join().unwrap();
}

#[test]
fn completed_records_survive_restart() {
    let path = state_file("restart");
    let frame = encode_frame(&SubagentResponse {
        task: "t1".into(),
        epoch: 0,
        status: DelegationStatus::Completed,
        content: b"persisted".to_vec(),
        tokens: 0,
        model: None,
        usage: None,
        dissent: None,
    })
    .unwrap();

    let ledger = Arc::new(
        LedgerServer::bind(LedgerServerConfig::new("127.0.0.1:0").with_state_path(&path)).unwrap(),
    );
    let address = ledger.addr().unwrap();
    let ledger_endpoint = endpoint(&format!("http://{address}"), None, 5);
    let running = Arc::clone(&ledger);
    let handle = thread::spawn(move || {
        running.serve_once().unwrap();
        running.serve_once().unwrap();
        running.serve_once().unwrap();
    });
    let Claim::New { lease } = remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap() else {
        panic!("expected empty ledger to grant the claim");
    };
    remote_ledger::complete(&ledger_endpoint, "t1@0", &lease, &frame).unwrap();
    remote_ledger::complete(&ledger_endpoint, "t1@0", &lease, &frame).unwrap();
    handle.join().unwrap();
    drop(ledger);

    // 重启后从追加日志恢复：同一 key 直接回放，不再执行。
    let restarted = Arc::new(
        LedgerServer::bind(LedgerServerConfig::new("127.0.0.1:0").with_state_path(&path)).unwrap(),
    );
    let address = restarted.addr().unwrap();
    let restarted_endpoint = endpoint(&format!("http://{address}"), None, 5);
    let server = Arc::clone(&restarted);
    let handle = thread::spawn(move || {
        server.serve_once().unwrap();
        server.serve_once().unwrap();
        server.serve_once().unwrap();
    });
    match remote_ledger::claim(&restarted_endpoint, "t1@0").unwrap() {
        Claim::Done(body) => {
            let mut buffer = body;
            let response: SubagentResponse = decode_frame(&mut buffer).unwrap().unwrap();
            assert_eq!(response.content, b"persisted");
        }
        other => panic!("expected persisted Done, got {other:?}"),
    }
    assert!(
        remote_ledger::complete(&restarted_endpoint, "t1@0", &lease, &frame).is_ok(),
        "the persisted owner may repeat its completion"
    );
    assert!(
        remote_ledger::complete(&restarted_endpoint, "t1@0", "0000000000000000", &frame).is_err(),
        "another lease must not be told that it wrote the persisted frame"
    );
    handle.join().unwrap();
    assert_eq!(restarted.completions(), 0);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("t1@0"), "{text}");
    assert_eq!(
        text.lines()
            .filter(|line| line.contains("\"frame\""))
            .count(),
        1,
        "duplicate complete must not append a second done record: {text}"
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn pending_renewal_records_do_not_evict_done_on_restart() {
    let path = state_file("renew-window");
    let config = LedgerServerConfig::new("127.0.0.1:0")
        .with_pending_ttl(Duration::from_secs(5))
        .with_max_entries(2)
        .with_state_path(&path);
    let ledger = Arc::new(LedgerServer::bind(config).unwrap());
    let address = ledger.addr().unwrap();
    let ledger_endpoint = endpoint(&format!("http://{address}"), None, 5);
    let frame = encode_frame(&SubagentResponse {
        task: "t1".into(),
        epoch: 0,
        status: DelegationStatus::Completed,
        content: b"retained".to_vec(),
        tokens: 0,
        model: None,
        usage: None,
        dissent: None,
    })
    .unwrap();
    let server = Arc::clone(&ledger);
    let handle = thread::spawn(move || {
        for _ in 0..3 {
            server.serve_once().unwrap();
        }
    });
    let Claim::New { lease: lease_one } = remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap()
    else {
        panic!("expected t1 claim");
    };
    remote_ledger::complete(&ledger_endpoint, "t1@0", &lease_one, &frame).unwrap();
    let Claim::New { lease: lease_two } = remote_ledger::claim(&ledger_endpoint, "t2@0").unwrap()
    else {
        panic!("expected t2 claim");
    };
    handle.join().unwrap();
    drop(ledger);

    // 10 条续租记录会把 t1 的完成帧挤出“最后 N 条”窗口；回放必须按 key 状态去重。
    let ledger = Arc::new(
        LedgerServer::bind(
            LedgerServerConfig::new("127.0.0.1:0")
                .with_pending_ttl(Duration::from_secs(5))
                .with_max_entries(2)
                .with_state_path(&path),
        )
        .unwrap(),
    );
    let address = ledger.addr().unwrap();
    let ledger_endpoint = endpoint(&format!("http://{address}"), None, 5);
    let server = Arc::clone(&ledger);
    let handle = thread::spawn(move || {
        for _ in 0..10 {
            server.serve_once().unwrap();
        }
    });
    for _ in 0..10 {
        remote_ledger::renew(&ledger_endpoint, "t2@0", &lease_two).unwrap();
    }
    handle.join().unwrap();
    drop(ledger);

    let restarted = Arc::new(
        LedgerServer::bind(
            LedgerServerConfig::new("127.0.0.1:0")
                .with_pending_ttl(Duration::from_secs(5))
                .with_max_entries(2)
                .with_state_path(&path),
        )
        .unwrap(),
    );
    let address = restarted.addr().unwrap();
    let ledger_endpoint = endpoint(&format!("http://{address}"), None, 5);
    let server = Arc::clone(&restarted);
    let handle = thread::spawn(move || {
        server.serve_once().unwrap();
        server.serve_once().unwrap();
    });
    assert!(
        matches!(
            remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap(),
            Claim::Done(_)
        ),
        "done records must survive a long renewal log"
    );
    assert_eq!(
        remote_ledger::claim(&ledger_endpoint, "t2@0").unwrap(),
        Claim::Pending,
        "the active renewed lease must also survive"
    );
    handle.join().unwrap();
    let _ = std::fs::remove_file(&path);
}

#[test]
fn done_records_are_never_evicted_and_a_full_ledger_rejects_new_keys() {
    let path = state_file("capacity-order");
    let config = || {
        LedgerServerConfig::new("127.0.0.1:0")
            .with_pending_ttl(Duration::from_secs(5))
            .with_max_entries(2)
            .with_state_path(&path)
    };
    let ledger = Arc::new(LedgerServer::bind(config()).unwrap());
    let address = ledger.addr().unwrap();
    let ledger_endpoint = endpoint(&format!("http://{address}"), None, 5);
    let server = Arc::clone(&ledger);
    let handle = thread::spawn(move || {
        for _ in 0..5 {
            server.serve_once().unwrap();
        }
    });
    for task in ["y", "z"] {
        let key = format!("{task}@0");
        let Claim::New { lease } = remote_ledger::claim(&ledger_endpoint, &key).unwrap() else {
            panic!("expected {key} claim");
        };
        let frame = encode_frame(&SubagentResponse {
            task: task.into(),
            epoch: 0,
            status: DelegationStatus::Completed,
            content: task.as_bytes().to_vec(),
            tokens: 0,
            model: None,
            usage: None,
            dissent: None,
        })
        .unwrap();
        remote_ledger::complete(&ledger_endpoint, &key, &lease, &frame).unwrap();
    }
    // 两条 Done 就把容量占满，第三条新键必须 503：淘汰 Done 等于允许同键重放。
    let error = remote_ledger::claim(&ledger_endpoint, "a@0").unwrap_err();
    assert!(error.contains("503"), "{error}");
    handle.join().unwrap();
    drop(ledger);

    let restarted = Arc::new(LedgerServer::bind(config()).unwrap());
    let address = restarted.addr().unwrap();
    let ledger_endpoint = endpoint(&format!("http://{address}"), None, 5);
    let server = Arc::clone(&restarted);
    let handle = thread::spawn(move || {
        for _ in 0..3 {
            server.serve_once().unwrap();
        }
    });
    // 回放不能因为 key 更小就反过来淘汰谁：y / z 都还在，新键仍然 503。
    assert!(matches!(
        remote_ledger::claim(&ledger_endpoint, "y@0").unwrap(),
        Claim::Done(_)
    ));
    assert!(matches!(
        remote_ledger::claim(&ledger_endpoint, "z@0").unwrap(),
        Claim::Done(_)
    ));
    let error = remote_ledger::claim(&ledger_endpoint, "a@0").unwrap_err();
    assert!(error.contains("503"), "{error}");
    handle.join().unwrap();
    let _ = std::fs::remove_file(&path);
}

#[test]
fn legacy_done_only_state_still_loads() {
    let path = state_file("legacy");
    let frame = encode_frame(&SubagentResponse {
        task: "t1".into(),
        epoch: 0,
        status: DelegationStatus::Completed,
        content: b"legacy".to_vec(),
        tokens: 0,
        model: None,
        usage: None,
        dissent: None,
    })
    .unwrap();
    let hex: String = frame.iter().map(|byte| format!("{byte:02x}")).collect();
    std::fs::write(&path, format!("{{\"key\":\"t1@0\",\"frame\":\"{hex}\"}}\n")).unwrap();

    let ledger = Arc::new(
        LedgerServer::bind(LedgerServerConfig::new("127.0.0.1:0").with_state_path(&path)).unwrap(),
    );
    let address = ledger.addr().unwrap();
    let ledger_endpoint = endpoint(&format!("http://{address}"), None, 5);
    let server = Arc::clone(&ledger);
    let handle = thread::spawn(move || server.serve_once().unwrap());
    match remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap() {
        Claim::Done(body) => {
            let mut buffer = body;
            let response: SubagentResponse = decode_frame(&mut buffer).unwrap().unwrap();
            assert_eq!(response.content, b"legacy");
        }
        other => panic!("expected legacy Done, got {other:?}"),
    }
    handle.join().unwrap();
    let _ = std::fs::remove_file(&path);
}

#[test]
fn pending_lease_survives_restart_and_expires() {
    let path = state_file("pending");
    // 三段 TTL 各司其职：原始占位 1s、续租 6s、装载端 1.5s。
    // 「已过原始 TTL」只靠 `thread::sleep` 的单边保证（只会超期、不会不足），
    // 期限值取自落盘记录，和判定同一本墙钟；「仍在续租有效期内」由装载端的 1.5s 兜住。
    // 旧写法只睡 600ms 而原始 TTL 是 1s：既没跨过原始 TTL（性质没验到），
    // 可用窗口又只有 claim→renew 那几十毫秒，满载 runner 上靠运气判绿。
    let ttl = Duration::from_secs(1);
    let renewed_ttl = Duration::from_secs(6);
    let loader_ttl = Duration::from_millis(1_500);
    let ledger = LedgerServer::bind(
        LedgerServerConfig::new("127.0.0.1:0")
            .with_pending_ttl(ttl)
            .with_state_path(&path),
    )
    .unwrap();
    let address = ledger.addr().unwrap();
    let ledger_endpoint = endpoint(&format!("http://{address}"), None, 5);
    let running = Arc::new(ledger);
    let server = Arc::clone(&running);
    let handle = thread::spawn(move || server.serve_once().unwrap());
    let claimed_at_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let Claim::New { lease: lease_one } = remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap()
    else {
        panic!("expected first claim to win");
    };
    handle.join().unwrap();
    drop(running);

    // 占位和令牌已落盘，重启后不能被其他节点立刻接管，续租也仍然可用。
    assert!(
        std::fs::read_to_string(&path).unwrap().contains(&lease_one),
        "pending lease must be durable"
    );
    let restarted = Arc::new(
        LedgerServer::bind(
            LedgerServerConfig::new("127.0.0.1:0")
                .with_pending_ttl(renewed_ttl)
                .with_state_path(&path),
        )
        .unwrap(),
    );
    let address = restarted.addr().unwrap();
    let ledger_endpoint = endpoint(&format!("http://{address}"), None, 5);
    let server = Arc::clone(&restarted);
    let handle = thread::spawn(move || {
        for _ in 0..2 {
            server.serve_once().unwrap();
        }
    });
    assert_eq!(
        remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap(),
        Claim::Pending,
        "a durable lease must still block takeover after restart"
    );
    remote_ledger::renew(&ledger_endpoint, "t1@0", &lease_one).unwrap();
    handle.join().unwrap();
    drop(restarted);

    // 原始期限的上界：claim 之前取的墙钟 + ttl，再加 2ms 容忍毫秒截断。
    // 落盘记录里最晚的占位期限必须越过它，才叫「续租真的把期限推后并写进了账本」。
    let original_deadline = claimed_at_unix_ms + ttl.as_millis() as u64 + 2;
    // Done 记录不带 `expires_unix_ms`，所以带这个字段的行就是占位流水。
    let renewed_expiry = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|record| record["key"] == "t1@0" && record["expires_unix_ms"].is_number())
        .map(|record| record["expires_unix_ms"].as_u64().unwrap())
        .max()
        .expect("状态文件里必须留有 t1@0 的占位流水");
    // 只比原期限多出几十毫秒，等于没续租。门槛取一个原始 TTL（绝对值，不从 renewed_ttl
    // 推导——否则把 renewed_ttl 调回 ttl 的变异会连门槛一起缩小，永远追不上）。
    let min_extension_ms = ttl.as_millis() as u64;
    assert!(
        renewed_expiry >= original_deadline + min_extension_ms,
        "续租必须把落盘期限推到远过原始 TTL：{renewed_expiry} 应不小于 \
         {original_deadline} 再加门槛 {min_extension_ms}"
    );

    // 睡过原始 TTL：`thread::sleep` 只会超期不会不足，且和落盘期限同一本墙钟。
    thread::sleep(Duration::from_millis(1_200));
    let now_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    assert!(
        now_unix_ms > original_deadline,
        "用例并没有等到原始 TTL 之后：now {now_unix_ms} <= 原期限上界 {original_deadline}"
    );

    // 原期限确实过了还判 Pending，只能由续租解释。装载端会把读到的剩余时长按自身 TTL
    // 封顶（防时钟漂移把租约无限延长），所以这里给 1.5s 而不是复用 1s。
    let renewed = Arc::new(
        LedgerServer::bind(
            LedgerServerConfig::new("127.0.0.1:0")
                .with_pending_ttl(loader_ttl)
                .with_state_path(&path),
        )
        .unwrap(),
    );
    let address = renewed.addr().unwrap();
    let ledger_endpoint = endpoint(&format!("http://{address}"), None, 5);
    let frame = encode_frame(&SubagentResponse {
        task: "t1".into(),
        epoch: 0,
        status: DelegationStatus::Completed,
        content: b"after-restart".to_vec(),
        tokens: 0,
        model: None,
        usage: None,
        dissent: None,
    })
    .unwrap();
    let server = Arc::clone(&renewed);
    let handle = thread::spawn(move || {
        for _ in 0..3 {
            server.serve_once().unwrap();
        }
    });
    assert_eq!(
        remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap(),
        Claim::Pending,
        "a renewed lease must survive restart past the original TTL"
    );
    remote_ledger::complete(&ledger_endpoint, "t1@0", &lease_one, &frame).unwrap();
    let Claim::New { lease: lease_two } = remote_ledger::claim(&ledger_endpoint, "t2@0").unwrap()
    else {
        panic!("expected t2 claim to win");
    };
    handle.join().unwrap();
    drop(renewed);

    let frame_two = encode_frame(&SubagentResponse {
        task: "t2".into(),
        epoch: 0,
        status: DelegationStatus::Completed,
        content: b"stale".to_vec(),
        tokens: 0,
        model: None,
        usage: None,
        dissent: None,
    })
    .unwrap();

    // 超过 t2 在装载端拿到的 1.5s 期限再重启：过期占位被丢弃，旧令牌不能写完成。
    thread::sleep(Duration::from_millis(1_700));
    let expired = Arc::new(
        LedgerServer::bind(
            LedgerServerConfig::new("127.0.0.1:0")
                .with_pending_ttl(ttl)
                .with_state_path(&path),
        )
        .unwrap(),
    );
    let address = expired.addr().unwrap();
    let ledger_endpoint = endpoint(&format!("http://{address}"), None, 5);
    let server = Arc::clone(&expired);
    let handle = thread::spawn(move || {
        server.serve_once().unwrap();
        server.serve_once().unwrap();
    });
    assert!(
        matches!(
            remote_ledger::claim(&ledger_endpoint, "t2@0").unwrap(),
            Claim::New { .. }
        ),
        "an expired lease must be claimable again"
    );
    assert!(
        remote_ledger::complete(&ledger_endpoint, "t2@0", &lease_two, &frame_two).is_err(),
        "the stale owner must not complete after expiry"
    );
    handle.join().unwrap();
    let _ = std::fs::remove_file(&path);
}

#[test]
fn scoped_ledger_keys_isolate_plans() {
    let ledger = Arc::new(LedgerServer::bind(LedgerServerConfig::new("127.0.0.1:0")).unwrap());
    let address = ledger.addr().unwrap();
    let running = Arc::clone(&ledger);
    thread::spawn(move || running.serve_forever().unwrap());
    let ledger_endpoint = endpoint(&format!("http://{address}"), None, 5);
    let frame = encode_frame(&SubagentResponse {
        task: "t1".into(),
        epoch: 0,
        status: DelegationStatus::Completed,
        content: b"scoped".to_vec(),
        tokens: 0,
        model: None,
        usage: None,
        dissent: None,
    })
    .unwrap();

    let Claim::New { lease } = remote_ledger::claim(&ledger_endpoint, "plan-a|t1@0").unwrap()
    else {
        panic!("expected scoped claim to win");
    };
    remote_ledger::complete(&ledger_endpoint, "plan-a|t1@0", &lease, &frame).unwrap();
    assert!(matches!(
        remote_ledger::claim(&ledger_endpoint, "plan-a|t1@0").unwrap(),
        Claim::Done(_)
    ));
    assert!(
        matches!(
            remote_ledger::claim(&ledger_endpoint, "plan-b|t1@0").unwrap(),
            Claim::New { .. }
        ),
        "same task in another scope must not see plan-a's completion"
    );
    assert!(
        remote_ledger::complete(&ledger_endpoint, "plan-a|t2@0", &lease, &frame).is_err(),
        "complete must still verify the task@epoch suffix"
    );
}

#[test]
fn state_file_respects_byte_budget_and_compacts() {
    let path = state_file("bounded");
    let config = LedgerServerConfig::new("127.0.0.1:0")
        .with_max_state_bytes(1024)
        .with_state_path(&path);
    let ledger = Arc::new(LedgerServer::bind(config).unwrap());
    let address = ledger.addr().unwrap();
    let ledger_endpoint = endpoint(&format!("http://{address}"), None, 5);
    let running = Arc::clone(&ledger);
    let handle = thread::spawn(move || {
        for _ in 0..16 {
            running.serve_once().unwrap();
        }
    });
    let mut done = Vec::new();
    let mut rejected = 0usize;
    for epoch in 0..8 {
        let key = format!("plan|t1@{epoch}");
        let Claim::New { lease } = remote_ledger::claim(&ledger_endpoint, &key).unwrap() else {
            panic!("expected fresh claim for {key}");
        };
        let frame = encode_frame(&SubagentResponse {
            task: "t1".into(),
            epoch,
            status: DelegationStatus::Completed,
            content: vec![b'x'; 80],
            tokens: 0,
            model: None,
            usage: None,
            dissent: None,
        })
        .unwrap();
        match remote_ledger::complete(&ledger_endpoint, &key, &lease, &frame) {
            Ok(()) => done.push(key),
            Err(error) => {
                // 字节预算满了只能拒绝完成：Done 是跨机「只执行一次」的唯一权威，
                // 为了腾位置淘汰它等于允许同键重放。
                assert!(error.contains("503"), "{error}");
                rejected += 1;
            }
        }
    }
    handle.join().unwrap();
    drop(ledger);

    assert!(!done.is_empty(), "至少第一条必须能完成");
    assert!(
        rejected > 0,
        "字节预算满了之后必须拒绝完成，不能靠淘汰 Done 腾位"
    );

    let physical = std::fs::metadata(&path).unwrap().len();
    assert!(
        physical <= 1900,
        "compaction must bound the physical log near the cap, got {physical} bytes"
    );

    // 重启回放：一条 Done 都不能被字节上限淘汰，否则同键可以重放。
    let restarted = Arc::new(
        LedgerServer::bind(
            LedgerServerConfig::new("127.0.0.1:0")
                .with_max_state_bytes(1024)
                .with_state_path(&path),
        )
        .unwrap(),
    );
    let address = restarted.addr().unwrap();
    let restarted_endpoint = endpoint(&format!("http://{address}"), None, 5);
    let replays = done.len();
    let server = Arc::clone(&restarted);
    let handle = thread::spawn(move || {
        for _ in 0..replays {
            server.serve_once().unwrap();
        }
    });
    for key in &done {
        assert!(
            matches!(
                remote_ledger::claim(&restarted_endpoint, key).unwrap(),
                Claim::Done(_)
            ),
            "{key} 重启后必须仍可回放"
        );
    }
    handle.join().unwrap();
    assert_eq!(restarted.completions(), 0);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn renew_extends_pending_lease() {
    let ledger = Arc::new(
        LedgerServer::bind(
            LedgerServerConfig::new("127.0.0.1:0").with_pending_ttl(Duration::from_millis(100)),
        )
        .unwrap(),
    );
    let address = ledger.addr().unwrap();
    let running = Arc::clone(&ledger);
    thread::spawn(move || running.serve_forever().unwrap());
    let ledger_endpoint = endpoint(&format!("http://{address}"), None, 5);

    let Claim::New { lease } = remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap() else {
        panic!("expected empty ledger to grant the claim");
    };
    for _ in 0..4 {
        thread::sleep(Duration::from_millis(60));
        remote_ledger::renew(&ledger_endpoint, "t1@0", &lease).unwrap();
    }
    assert_eq!(
        remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap(),
        Claim::Pending,
        "renewed lease must still be owned"
    );
    thread::sleep(Duration::from_millis(150));
    assert!(
        matches!(
            remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap(),
            Claim::New { .. }
        ),
        "lease must expire after renewals stop"
    );
    assert!(
        remote_ledger::renew(&ledger_endpoint, "never-claimed", &lease).is_err(),
        "unknown keys are not renewable"
    );
}

#[test]
fn slow_remote_execution_heartbeat_prevents_lease_takeover() {
    let ledger = Arc::new(
        LedgerServer::bind(
            LedgerServerConfig::new("127.0.0.1:0").with_pending_ttl(Duration::from_millis(600)),
        )
        .unwrap(),
    );
    let address = ledger.addr().unwrap();
    let running = Arc::clone(&ledger);
    thread::spawn(move || running.serve_forever().unwrap());
    let ledger_endpoint = endpoint(&format!("http://{address}"), None, 5);

    let node = RemoteServer::bind(
        RemoteServerConfig::new("127.0.0.1:0")
            .with_sleep_ms(1500)
            .with_ledger(ledger_endpoint.clone())
            .with_ledger_renew_interval(Duration::from_millis(50)),
    )
    .unwrap();
    let url = format!("http://{}/run", node.addr().unwrap());
    let server = thread::spawn(move || node.serve_once().unwrap());
    let endpoint_for_call = endpoint(&url, None, 30);
    let request_for_call = request();
    let client = thread::spawn(move || run_remote_subagent(&endpoint_for_call, &request_for_call));

    // 执行总耗时 1500ms，占位 TTL 600ms；心跳必须让 lease 一直有效。
    // 预算要留出 CI 调度抖动的余量：TTL 远大于心跳间隔，采样点也不贴着边界。
    thread::sleep(Duration::from_millis(800));
    assert_eq!(
        remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap(),
        Claim::Pending,
        "a live execution must keep its ledger lease"
    );
    thread::sleep(Duration::from_millis(400));
    assert_eq!(
        remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap(),
        Claim::Pending,
        "the lease must stay alive across repeated heartbeats"
    );
    let result = client.join().unwrap().unwrap();
    assert!(result.reusable(), "{:?}", result.status);
    server.join().unwrap();
    assert!(matches!(
        remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap(),
        Claim::Done(_)
    ));
    assert_eq!(ledger.completions(), 1);
}

#[test]
fn lease_loss_aborts_in_flight_execution() {
    // 节点会按 /claim 回传的 TTL 自校正续约间隔：min(配置值, ttl/2).max(50ms)。
    // 要让外部持有者抢到租约，夹具的 TTL 必须低于那个 50ms 下限，否则心跳永远赶得上。
    let ledger = Arc::new(
        LedgerServer::bind(
            LedgerServerConfig::new("127.0.0.1:0").with_pending_ttl(Duration::from_millis(10)),
        )
        .unwrap(),
    );
    let address = ledger.addr().unwrap();
    let running = Arc::clone(&ledger);
    thread::spawn(move || running.serve_forever().unwrap());
    let ledger_endpoint = endpoint(&format!("http://{address}"), None, 5);

    let node = RemoteServer::bind(
        RemoteServerConfig::new("127.0.0.1:0")
            .with_sleep_ms(3000)
            .with_ledger(ledger_endpoint.clone())
            .with_ledger_renew_interval(Duration::from_millis(800)),
    )
    .unwrap();
    let url = format!("http://{}/run", node.addr().unwrap());
    let server = thread::spawn(move || node.serve_once().unwrap());
    let endpoint_for_call = endpoint(&url, None, 30);
    let request_for_call = request();
    let started = Instant::now();
    let client =
        thread::spawn(move || run_remote_subagent_reply(&endpoint_for_call, &request_for_call));

    // 等节点拿到占位；TTL 只有 10ms，所以下一个 50ms 心跳之后租约必定已过期，
    // 外部持有者此时声称接管，下一次心跳就会拿到 403。
    thread::sleep(Duration::from_millis(500));
    loop {
        match remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap() {
            Claim::New { .. } => break,
            Claim::Pending => thread::sleep(Duration::from_millis(5)),
            Claim::Done(_) => panic!("unexpected completion before takeover"),
        }
    }

    let reply = client.join().unwrap().unwrap();
    assert!(
        reply.lease_lost,
        "server must mark a lost lease so the scheduler does not blame the node"
    );
    assert!(
        matches!(reply.result.status, DelegationStatus::Aborted),
        "a lost lease must abort in-flight work, got {:?}",
        reply.result.status
    );
    assert!(!reply.result.reusable());
    assert!(
        started.elapsed() < Duration::from_millis(2800),
        "execution must abort before the 3s sleep completes, took {:?}",
        started.elapsed()
    );
    server.join().unwrap();
    assert_eq!(
        ledger.completions(),
        0,
        "the stale owner must not write a completion"
    );
}

#[test]
fn stale_completion_is_aborted_instead_of_returned() {
    let ledger = Arc::new(
        LedgerServer::bind(
            LedgerServerConfig::new("127.0.0.1:0").with_pending_ttl(Duration::from_millis(10)),
        )
        .unwrap(),
    );
    let address = ledger.addr().unwrap();
    let running = Arc::clone(&ledger);
    thread::spawn(move || running.serve_forever().unwrap());
    let ledger_endpoint = endpoint(&format!("http://{address}"), None, 5);

    let node = RemoteServer::bind(
        RemoteServerConfig::new("127.0.0.1:0")
            .with_sleep_ms(2000)
            .with_ledger(ledger_endpoint.clone())
            // 配置值再大也会被自校正成 min(配置值, ttl/2).max(50ms)：TTL 只有 10ms，
            // 所以心跳落在 50ms 下限，占位在两次心跳之间必然过窗，外部持有者才抢得到。
            // 抢走后节点要么在下一次心跳被取消（那条时序由 lease_loss_aborts_in_flight_execution
            // 钉），要么撑到执行结束在登记完成时撞上 403——两条路径客户端看到的都是
            // Aborted + lease_lost + 账本里没有它自己的完成帧，本用例钉的是这个可见结果。
            .with_ledger_renew_interval(Duration::from_secs(30)),
    )
    .unwrap();
    let url = format!("http://{}/run", node.addr().unwrap());
    let server = thread::spawn(move || node.serve_once().unwrap());
    let started = Instant::now();
    let client =
        thread::spawn(move || run_remote_subagent_reply(&endpoint(&url, None, 10), &request()));

    // node 已开始 2000ms 睡眠；TTL 过期后外部持有者接管并写入自己的完成帧。
    // 余量从 100ms 抬到 1800ms：满载 runner 上这条测试线程能被饿过 100ms，一旦节点先
    // 登记完成，抢不到租约的就成了测试本身——报的却是「意外完成」。加大睡眠不拖慢用例，
    // 接管后节点的下一次心跳（≤50ms）就发现租约丢失并取消执行。
    thread::sleep(Duration::from_millis(200));
    let lease = loop {
        match remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap() {
            Claim::New { lease } => break lease,
            Claim::Pending => thread::sleep(Duration::from_millis(5)),
            Claim::Done(_) => panic!(
                "接管前账本里已有完成帧：节点抢先登记，本用例没判到接管路径（已等 {:?}）",
                started.elapsed()
            ),
        }
    };
    let winner = SubagentResponse {
        task: "t1".into(),
        epoch: 0,
        status: DelegationStatus::Completed,
        content: b"winner".to_vec(),
        tokens: 0,
        model: None,
        usage: None,
        dissent: None,
    };
    let frame = encode_frame(&winner).unwrap();
    remote_ledger::complete(&ledger_endpoint, "t1@0", &lease, &frame).unwrap();

    let reply = client.join().unwrap().unwrap();
    assert!(
        reply.lease_lost,
        "a completion rejected by the ledger must be reported as lease loss"
    );
    assert!(
        matches!(reply.result.status, DelegationStatus::Aborted),
        "the stale owner must not return its own Completed frame, got {:?}",
        reply.result.status
    );
    assert!(reply.content.is_empty());
    assert_eq!(ledger.completions(), 1, "only the new owner's frame wins");
    server.join().unwrap();
}

#[test]
fn deadline_does_not_register_a_completion() {
    let ledger = Arc::new(
        LedgerServer::bind(
            LedgerServerConfig::new("127.0.0.1:0").with_pending_ttl(Duration::from_secs(5)),
        )
        .unwrap(),
    );
    let address = ledger.addr().unwrap();
    let running = Arc::clone(&ledger);
    thread::spawn(move || running.serve_forever().unwrap());
    let ledger_endpoint = endpoint(&format!("http://{address}"), None, 5);

    let node = RemoteServer::bind(
        RemoteServerConfig::new("127.0.0.1:0")
            .with_sleep_ms(300)
            .with_exec_timeout(Duration::from_millis(100))
            .with_ledger(ledger_endpoint.clone()),
    )
    .unwrap();
    let url = format!("http://{}/run", node.addr().unwrap());
    let server = thread::spawn(move || node.serve_once().unwrap());

    let reply = run_remote_subagent_reply(&endpoint(&url, None, 10), &request()).unwrap();
    assert!(matches!(reply.result.status, DelegationStatus::Aborted));
    assert!(reply.deadline_exceeded);
    server.join().unwrap();
    assert_eq!(
        ledger.completions(),
        0,
        "a timed-out execution must not become the authoritative completion"
    );
    // 占位仍在，直到 TTL 过期；调用方不会看到伪造的 Done。
    assert_eq!(
        remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap(),
        Claim::Pending
    );
}

#[test]
fn deadline_covers_ledger_wait_and_keeps_the_timeout_flag() {
    let ledger = Arc::new(
        LedgerServer::bind(
            LedgerServerConfig::new("127.0.0.1:0").with_pending_ttl(Duration::from_secs(5)),
        )
        .unwrap(),
    );
    let address = ledger.addr().unwrap();
    let running = Arc::clone(&ledger);
    thread::spawn(move || running.serve_forever().unwrap());
    let ledger_endpoint = endpoint(&format!("http://{address}"), None, 5);

    // 另一个持有者先占位：本节点会停在 claim 等待，直到自己的 deadline 到点。
    assert!(matches!(
        remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap(),
        Claim::New { .. }
    ));

    let node = RemoteServer::bind(
        RemoteServerConfig::new("127.0.0.1:0")
            .with_exec_timeout(Duration::from_millis(100))
            .with_ledger(ledger_endpoint.clone()),
    )
    .unwrap();
    let url = format!("http://{}/run", node.addr().unwrap());
    let server = thread::spawn(move || node.serve_once().unwrap());

    let reply = run_remote_subagent_reply(&endpoint(&url, None, 10), &request()).unwrap();
    assert!(matches!(reply.result.status, DelegationStatus::Aborted));
    assert!(
        reply.deadline_exceeded,
        "a deadline hit while waiting for the ledger must stay distinguishable"
    );
    server.join().unwrap();
    assert_eq!(ledger.completions(), 0);
}

#[test]
fn superseded_node_stays_healthy_and_retry_reads_completion() {
    // TTL 必须低于节点自校正续约间隔的 50ms 下限，否则 node-a 的心跳永远赶得上，
    // 外部持有者永远等不到过期窗口。
    let ledger = Arc::new(
        LedgerServer::bind(
            LedgerServerConfig::new("127.0.0.1:0").with_pending_ttl(Duration::from_millis(10)),
        )
        .unwrap(),
    );
    let address = ledger.addr().unwrap();
    let running = Arc::clone(&ledger);
    thread::spawn(move || running.serve_forever().unwrap());
    let ledger_endpoint = endpoint(&format!("http://{address}"), None, 5);

    let node_a = RemoteServer::bind(
        RemoteServerConfig::new("127.0.0.1:0")
            .with_sleep_ms(3000)
            .with_ledger(ledger_endpoint.clone())
            .with_ledger_renew_interval(Duration::from_millis(800)),
    )
    .unwrap();
    let node_b = RemoteServer::bind(
        RemoteServerConfig::new("127.0.0.1:0")
            .with_ledger(ledger_endpoint.clone())
            .with_ledger_renew_interval(Duration::from_millis(800)),
    )
    .unwrap();
    let url_a = format!("http://{}/run", node_a.addr().unwrap());
    let url_b = format!("http://{}/run", node_b.addr().unwrap());
    let server_a = thread::spawn(move || node_a.serve_once().unwrap());
    let server_b = thread::spawn(move || node_b.serve_once().unwrap());

    let table = Arc::new(
        NodeTable::new(vec![
            RemoteNode::new("node-a", endpoint(&url_a, None, 30)),
            RemoteNode::new("node-b", endpoint(&url_b, None, 30)),
        ])
        .unwrap(),
    );
    let plan = Plan::new(1, vec![task("t1")]).unwrap();
    let config = RemotePlanConfig::new(1)
        .with_failure_threshold(1)
        .with_retry_limit(1);
    let table_for_run = Arc::clone(&table);
    let started = Instant::now();
    let runner = thread::spawn(move || {
        run_remote_plan_with_table(
            &plan,
            table_for_run,
            config,
            CancelToken::new(),
            request_for,
        )
    });

    // node-a 先拿到占位并开始 3s 睡眠；外部持有者在 TTL 过期后接管并立刻完成。
    thread::sleep(Duration::from_millis(500));
    let lease = loop {
        match remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap() {
            Claim::New { lease } => break lease,
            Claim::Pending => thread::sleep(Duration::from_millis(5)),
            Claim::Done(_) => panic!("unexpected completion before takeover"),
        }
    };
    let external = SubagentResponse {
        task: "t1".into(),
        epoch: 0,
        status: DelegationStatus::Completed,
        content: b"external-completion".to_vec(),
        tokens: 7,
        model: None,
        usage: None,
        dissent: None,
    };
    let frame = encode_frame(&external).unwrap();
    remote_ledger::complete(&ledger_endpoint, "t1@0", &lease, &frame).unwrap();

    let report = runner.join().unwrap().unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(2500),
        "node-a must stop at its next heartbeat instead of sleeping 3s, took {:?}",
        started.elapsed()
    );
    assert_eq!(report.report.completed, vec!["t1".to_string()]);
    assert!(report.report.failed.is_none());

    let attempts = &report.attempts["t1"];
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].node, "node-a");
    assert!(matches!(attempts[0].status, DelegationStatus::Aborted));
    assert_eq!(attempts[1].node, "node-b");
    assert!(matches!(attempts[1].status, DelegationStatus::Completed));

    let node_a = report
        .nodes
        .iter()
        .find(|node| node.id == "node-a")
        .unwrap();
    assert!(node_a.healthy, "lease takeover is not a node failure");
    assert_eq!(node_a.failures, 0);
    assert_eq!(node_a.attempts, 1);
    let node_b = report
        .nodes
        .iter()
        .find(|node| node.id == "node-b")
        .unwrap();
    assert!(node_b.healthy);
    assert_eq!(node_b.attempts, 1);

    server_a.join().unwrap();
    server_b.join().unwrap();
    assert_eq!(
        ledger.completions(),
        1,
        "only the new owner writes the completion"
    );
}

#[test]
fn unreachable_ledger_fails_closed_without_executing() {
    let dead_port = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let node = RemoteServer::bind(RemoteServerConfig::new("127.0.0.1:0").with_ledger(endpoint(
        &format!("http://127.0.0.1:{dead_port}"),
        None,
        1,
    )))
    .unwrap();
    let url = format!("http://{}/run", node.addr().unwrap());
    let server = thread::spawn(move || node.serve_once().unwrap());

    let result = run_remote_subagent(&endpoint(&url, None, 30), &request()).unwrap();
    assert!(
        matches!(&result.status, DelegationStatus::Failed { message } if message.contains("503")),
        "{:?}",
        result.status
    );
    assert!(!result.reusable());
    server.join().unwrap();
}

#[test]
fn token_budget_blocks_new_claims_after_spend() {
    let ledger = Arc::new(
        LedgerServer::bind(
            LedgerServerConfig::new("127.0.0.1:0")
                .with_token("t")
                .with_token_budget(10),
        )
        .unwrap(),
    );
    let address = ledger.addr().unwrap();
    let running = Arc::clone(&ledger);
    thread::spawn(move || running.serve_forever().unwrap());
    let ledger_endpoint = endpoint(&format!("http://{address}"), Some("t"), 5);

    let Claim::New { lease } = remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap() else {
        panic!("expected first claim to win");
    };
    let frame = encode_frame(&SubagentResponse {
        task: "t1".into(),
        epoch: 0,
        status: DelegationStatus::Completed,
        content: b"done".to_vec(),
        tokens: 10,
        model: None,
        usage: None,
        dissent: None,
    })
    .unwrap();
    remote_ledger::complete(&ledger_endpoint, "t1@0", &lease, &frame).unwrap();

    // 预算已用尽：新键 claim 直接 503，客户端报错。
    let error = remote_ledger::claim(&ledger_endpoint, "t2@0").unwrap_err();
    assert!(error.contains("503"), "{error}");
}

#[test]
fn token_budget_survives_restart() {
    let path = state_file("budget-restart");
    let ledger = Arc::new(
        LedgerServer::bind(
            LedgerServerConfig::new("127.0.0.1:0")
                .with_state_path(&path)
                .with_token_budget(10),
        )
        .unwrap(),
    );
    let address = ledger.addr().unwrap();
    let ledger_endpoint = endpoint(&format!("http://{address}"), None, 5);
    let running = Arc::clone(&ledger);
    let handle = thread::spawn(move || {
        running.serve_once().unwrap();
        running.serve_once().unwrap();
    });
    let Claim::New { lease } = remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap() else {
        panic!("expected first claim");
    };
    let frame = encode_frame(&SubagentResponse {
        task: "t1".into(),
        epoch: 0,
        status: DelegationStatus::Completed,
        content: b"done".to_vec(),
        tokens: 10,
        model: None,
        usage: None,
        dissent: None,
    })
    .unwrap();
    remote_ledger::complete(&ledger_endpoint, "t1@0", &lease, &frame).unwrap();
    handle.join().unwrap();
    drop(ledger);

    // 重启后从状态文件回放 tokens，预算仍然耗尽。
    let restarted = Arc::new(
        LedgerServer::bind(
            LedgerServerConfig::new("127.0.0.1:0")
                .with_state_path(&path)
                .with_token_budget(10),
        )
        .unwrap(),
    );
    let address = restarted.addr().unwrap();
    let restarted_endpoint = endpoint(&format!("http://{address}"), None, 5);
    let server = Arc::clone(&restarted);
    let handle = thread::spawn(move || server.serve_once().unwrap());
    let error = remote_ledger::claim(&restarted_endpoint, "t2@0").unwrap_err();
    assert!(error.contains("503"), "{error}");
    handle.join().unwrap();
    let _ = std::fs::remove_file(path);
}

#[test]
fn losing_lease_holder_aborts_without_duplicate_execution() {
    let ledger = Arc::new(
        LedgerServer::bind(
            LedgerServerConfig::new("127.0.0.1:0").with_pending_ttl(Duration::from_millis(10)),
        )
        .unwrap(),
    );
    let ledger_url = format!("http://{}", ledger.addr().unwrap());
    let running = Arc::clone(&ledger);
    thread::spawn(move || running.serve_forever().unwrap());
    let outer = endpoint(&ledger_url, None, 5);

    // 先占住同一键，等占位过期，让节点在派发时接管。
    let Claim::New { .. } = remote_ledger::claim(&outer, "t1@0").unwrap() else {
        panic!("expected the outer holder to claim first");
    };
    thread::sleep(Duration::from_millis(160));

    let node_server = Arc::new(
        RemoteServer::bind(
            RemoteServerConfig::new("127.0.0.1:0")
                .with_sleep_ms(800)
                .with_ledger(endpoint(&ledger_url, None, 5))
                // 节点会把续约间隔自校正成 min(配置值, ttl/2).max(50ms)，所以真正让
                // 外部持有者抢得到的是上面那个低于 50ms 下限的 pending_ttl。
                .with_ledger_renew_interval(Duration::from_millis(400)),
        )
        .unwrap(),
    );
    let node_url = format!("http://{}/run", node_server.addr().unwrap());
    let serving = Arc::clone(&node_server);
    thread::spawn(move || serving.serve_forever().unwrap());

    let table = Arc::new(
        NodeTable::new(vec![RemoteNode::new(
            "node-a",
            endpoint(&node_url, None, 5),
        )])
        .unwrap(),
    );
    let plan = Plan::new(1, vec![task("t1")]).unwrap();
    let dispatch = thread::spawn(move || {
        run_remote_plan_with_table(
            &plan,
            table,
            RemotePlanConfig::new(1),
            CancelToken::new(),
            |task: &TaskSpec| request_for(task),
        )
        .unwrap()
    });

    // 等节点拿到租约，再由外部持有者抢走：节点随后的 renew 必然失败。
    thread::sleep(Duration::from_millis(50));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            Instant::now() < deadline,
            "the node never claimed the lease"
        );
        match remote_ledger::claim(&outer, "t1@0").unwrap() {
            Claim::Pending => thread::sleep(Duration::from_millis(10)),
            Claim::New { lease } => {
                assert!(!lease.is_empty());
                break;
            }
            Claim::Done(_) => panic!("the task completed before the lease was stolen"),
        }
    }

    let report = dispatch.join().unwrap();
    assert!(report.report.failed.is_some());
    assert!(matches!(
        report.results.get("t1").map(|result| &result.status),
        Some(DelegationStatus::Aborted)
    ));
    // 旧持有者只执行过一次，且没有登记完成。
    assert_eq!(node_server.executed_requests(), 1);
    assert_eq!(ledger.completions(), 0);
    // Superseded 不隔离节点，也不算节点故障。
    let snapshot = report
        .nodes
        .iter()
        .find(|node| node.id == "node-a")
        .unwrap();
    assert!(snapshot.healthy, "a stolen lease must not isolate the node");
    assert_eq!(snapshot.failures, 0);
}

#[test]
fn deadline_exceeded_is_over_budget_not_node_failure() {
    let node_server = Arc::new(
        RemoteServer::bind(
            RemoteServerConfig::new("127.0.0.1:0")
                .with_sleep_ms(600)
                .with_exec_timeout(Duration::from_millis(100)),
        )
        .unwrap(),
    );
    let node_url = format!("http://{}/run", node_server.addr().unwrap());
    let serving = Arc::clone(&node_server);
    thread::spawn(move || serving.serve_forever().unwrap());

    let table = Arc::new(
        NodeTable::new(vec![RemoteNode::new(
            "node-a",
            endpoint(&node_url, None, 5),
        )])
        .unwrap(),
    );
    let plan = Plan::new(1, vec![task("t1")]).unwrap();
    let report = run_remote_plan_with_table(
        &plan,
        table,
        RemotePlanConfig::new(1),
        CancelToken::new(),
        |task: &TaskSpec| request_for(task),
    )
    .unwrap();

    assert!(report.report.failed.is_some());
    assert!(matches!(
        report.results.get("t1").map(|result| &result.status),
        Some(DelegationStatus::Aborted)
    ));
    let snapshot = report
        .nodes
        .iter()
        .find(|node| node.id == "node-a")
        .unwrap();
    assert!(snapshot.healthy, "a deadline is not a node failure");
    assert_eq!(snapshot.failures, 1, "OverBudget still counts as a failure");
    assert_eq!(node_server.executed_requests(), 1);
}

#[test]
fn ledger_budget_exhaustion_fails_closed_without_execution() {
    let ledger = Arc::new(
        LedgerServer::bind(LedgerServerConfig::new("127.0.0.1:0").with_token_budget(1)).unwrap(),
    );
    let ledger_url = format!("http://{}", ledger.addr().unwrap());
    let running = Arc::clone(&ledger);
    thread::spawn(move || running.serve_forever().unwrap());
    let ledger_endpoint = endpoint(&ledger_url, None, 5);

    // 先登记一个 1 token 的完成帧，把跨机预算耗尽。
    let Claim::New { lease } = remote_ledger::claim(&ledger_endpoint, "warm@0").unwrap() else {
        panic!("expected the warm claim to win");
    };
    let frame = encode_frame(&SubagentResponse {
        task: "warm".into(),
        epoch: 0,
        status: DelegationStatus::Completed,
        content: b"warm".to_vec(),
        tokens: 1,
        model: None,
        usage: None,
        dissent: None,
    })
    .unwrap();
    remote_ledger::complete(&ledger_endpoint, "warm@0", &lease, &frame).unwrap();

    let node_server = Arc::new(
        RemoteServer::bind(RemoteServerConfig::new("127.0.0.1:0").with_ledger(endpoint(
            &ledger_url,
            None,
            5,
        )))
        .unwrap(),
    );
    let node_url = format!("http://{}/run", node_server.addr().unwrap());
    let serving = Arc::clone(&node_server);
    thread::spawn(move || serving.serve_forever().unwrap());

    let table = Arc::new(
        NodeTable::new(vec![RemoteNode::new(
            "node-a",
            endpoint(&node_url, None, 5),
        )])
        .unwrap(),
    );
    let plan = Plan::new(1, vec![task("t1")]).unwrap();
    let report = run_remote_plan_with_table(
        &plan,
        table,
        RemotePlanConfig::new(1),
        CancelToken::new(),
        |task: &TaskSpec| request_for(task),
    )
    .unwrap();

    assert!(report.report.failed.is_some());
    assert!(matches!(
        report.results.get("t1").map(|result| &result.status),
        Some(DelegationStatus::Failed { .. })
    ));
    // 账本拒绝 claim 后节点根本不应进入执行阶段。
    assert_eq!(
        node_server.executed_requests(),
        0,
        "budget exhaustion must not execute"
    );
    let snapshot = report
        .nodes
        .iter()
        .find(|node| node.id == "node-a")
        .unwrap();
    assert!(snapshot.healthy, "a ledger 503 is not a node failure");
}

#[test]
fn usd_budget_blocks_new_claims_after_spend() {
    let ledger = Arc::new(
        LedgerServer::bind(
            LedgerServerConfig::new("127.0.0.1:0")
                .with_usd_budget(1.0)
                .with_prices(trit_host::cost::PriceTable::builtin()),
        )
        .unwrap(),
    );
    let address = ledger.addr().unwrap();
    let running = Arc::clone(&ledger);
    thread::spawn(move || running.serve_forever().unwrap());
    let ledger_endpoint = endpoint(&format!("http://{address}"), None, 5);

    let Claim::New { lease } = remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap() else {
        panic!("expected first claim to win");
    };
    let frame = encode_frame(&SubagentResponse {
        task: "t1".into(),
        epoch: 0,
        status: DelegationStatus::Completed,
        content: b"done".to_vec(),
        tokens: 0,
        model: Some("gpt-4o".into()),
        usage: Some(trit_orch::SubagentUsage {
            fresh: 1_000_000,
            cached: 0,
            output: 0,
            estimated: false,
        }),
        dissent: None,
    })
    .unwrap();
    remote_ledger::complete(&ledger_endpoint, "t1@0", &lease, &frame).unwrap();

    // 这帧折算 $2.50，已超过 $1 预算：新键 claim 直接 503。
    let error = remote_ledger::claim(&ledger_endpoint, "t2@0").unwrap_err();
    assert!(error.contains("503"), "{error}");
}

#[test]
fn usd_budget_prices_frame_with_host_model_but_no_frame_model() {
    let ledger = Arc::new(
        LedgerServer::bind(
            LedgerServerConfig::new("127.0.0.1:0")
                .with_usd_budget(1.0)
                .with_pricing_model("gpt-4o")
                .with_prices(trit_host::cost::PriceTable::builtin()),
        )
        .unwrap(),
    );
    let address = ledger.addr().unwrap();
    let running = Arc::clone(&ledger);
    thread::spawn(move || running.serve_forever().unwrap());
    let ledger_endpoint = endpoint(&format!("http://{address}"), None, 5);

    let Claim::New { lease } = remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap() else {
        panic!("expected first claim to win");
    };
    let frame = encode_frame(&SubagentResponse {
        task: "t1".into(),
        epoch: 0,
        status: DelegationStatus::Completed,
        content: b"done".to_vec(),
        tokens: 0,
        // 生产构造点可能还没填 model；ledger 必须用宿主侧定价模型，而不是当 0。
        model: None,
        usage: Some(trit_orch::SubagentUsage {
            fresh: 1_000_000,
            cached: 0,
            output: 0,
            estimated: false,
        }),
        dissent: None,
    })
    .unwrap();
    remote_ledger::complete(&ledger_endpoint, "t1@0", &lease, &frame).unwrap();

    // 宿主侧 gpt-4o 价目：1M fresh = $2.50，已超过 $1 预算。
    let error = remote_ledger::claim(&ledger_endpoint, "t2@0").unwrap_err();
    assert!(error.contains("503"), "{error}");
}

#[test]
fn usd_budget_rejects_usage_when_no_model_can_be_priced() {
    let ledger = Arc::new(
        LedgerServer::bind(
            LedgerServerConfig::new("127.0.0.1:0")
                .with_usd_budget(1.0)
                .with_prices(trit_host::cost::PriceTable::builtin()),
        )
        .unwrap(),
    );
    let address = ledger.addr().unwrap();
    let running = Arc::clone(&ledger);
    thread::spawn(move || running.serve_forever().unwrap());
    let ledger_endpoint = endpoint(&format!("http://{address}"), None, 5);

    let Claim::New { lease } = remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap() else {
        panic!("expected first claim to win");
    };
    let frame = encode_frame(&SubagentResponse {
        task: "t1".into(),
        epoch: 0,
        status: DelegationStatus::Completed,
        content: b"done".to_vec(),
        tokens: 0,
        model: None,
        usage: Some(trit_orch::SubagentUsage {
            fresh: 1_000_000,
            cached: 0,
            output: 0,
            estimated: false,
        }),
        dissent: None,
    })
    .unwrap();
    let error = remote_ledger::complete(&ledger_endpoint, "t1@0", &lease, &frame).unwrap_err();
    assert!(error.contains("400"), "{error}");
}

#[test]
fn renew_errors_classify_transient_and_lease_loss() {
    use trit_host::remote_ledger::RenewError;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let responses = [500u16, 403, 404, 204];
    let server = thread::spawn(move || {
        for (index, code) in responses.iter().copied().enumerate() {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            let done = code == 204 && index == responses.len() - 1;
            let extra = if done { "X-Trit-Lease-Done: 1\r\n" } else { "" };
            write!(
                stream,
                "HTTP/1.1 {code} X\r\n{extra}Content-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            stream.flush().unwrap();
        }
    });

    let endpoint = endpoint(&format!("http://{address}"), None, 5);
    let lease = "0123456789abcdef";
    assert!(matches!(
        remote_ledger::renew_checked(&endpoint, "t1@0", lease),
        Err(RenewError::Http(500))
    ));
    assert!(matches!(
        remote_ledger::renew_checked(&endpoint, "t1@0", lease),
        Err(RenewError::LeaseLost)
    ));
    assert!(matches!(
        remote_ledger::renew_checked(&endpoint, "t1@0", lease),
        Err(RenewError::UnknownKey)
    ));
    assert!(matches!(
        remote_ledger::renew_checked(&endpoint, "t1@0", lease),
        Err(RenewError::Completed)
    ));
    server.join().unwrap();
}

#[test]
fn completed_replay_survives_exhausted_token_budget() {
    let ledger = Arc::new(
        LedgerServer::bind(
            LedgerServerConfig::new("127.0.0.1:0")
                .with_token("t")
                .with_token_budget(10),
        )
        .unwrap(),
    );
    let address = ledger.addr().unwrap();
    let running = Arc::clone(&ledger);
    thread::spawn(move || running.serve_forever().unwrap());
    let ledger_endpoint = endpoint(&format!("http://{address}"), Some("t"), 5);

    let Claim::New { lease } = remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap() else {
        panic!("expected first claim to win");
    };
    let frame = encode_frame(&SubagentResponse {
        task: "t1".into(),
        epoch: 0,
        status: DelegationStatus::Completed,
        content: b"done".to_vec(),
        tokens: 12,
        model: None,
        usage: None,
        dissent: None,
    })
    .unwrap();
    remote_ledger::complete(&ledger_endpoint, "t1@0", &lease, &frame).unwrap();

    // 新键被预算挡住。
    let error = remote_ledger::claim(&ledger_endpoint, "t2@0").unwrap_err();
    assert!(error.contains("503"), "{error}");

    // 但已完成的键必须还能取回结果，否则恢复/重试会被预算卡死。
    match remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap() {
        Claim::Done(body) => {
            let mut buffer = body;
            let response: SubagentResponse = decode_frame(&mut buffer).unwrap().unwrap();
            assert_eq!(response.task, "t1");
            assert!(matches!(response.status, DelegationStatus::Completed));
        }
        other => panic!("expected Done replay, got {other:?}"),
    }
}

#[test]
fn corrupt_state_file_fails_closed_at_startup() {
    let path = state_file("corrupt");
    std::fs::write(&path, "{\"key\":\"t1@0\",\"lease\":\"abc\"\n").unwrap();
    let error =
        match LedgerServer::bind(LedgerServerConfig::new("127.0.0.1:0").with_state_path(&path)) {
            Ok(_) => panic!("corrupt state must not start an empty ledger"),
            Err(error) => error,
        };
    let message = error.to_string();
    assert!(
        message.contains(":1:") || message.contains("line 1"),
        "error should point at the bad line, got {message}"
    );
}

#[test]
fn corrupt_tail_does_not_silently_keep_only_the_valid_prefix() {
    let path = state_file("corrupt-tail");
    std::fs::write(
        &path,
        "{\"key\":\"t1@0\",\"lease\":\"lease-1\",\"expires_unix_ms\":9999999999999}\nnot-json\n",
    )
    .unwrap();
    let error =
        match LedgerServer::bind(LedgerServerConfig::new("127.0.0.1:0").with_state_path(&path)) {
            Ok(_) => panic!("a corrupt tail must not be ignored"),
            Err(error) => error,
        };
    let message = error.to_string();
    assert!(
        message.contains(":2:") || message.contains("line 2"),
        "error should point at the corrupt tail, got {message}"
    );
}

#[test]
fn pending_claims_do_not_spend_budget_before_completion() {
    let ledger = Arc::new(
        LedgerServer::bind(
            LedgerServerConfig::new("127.0.0.1:0")
                .with_token("t")
                .with_token_budget(10)
                .with_pending_ttl(Duration::from_secs(30)),
        )
        .unwrap(),
    );
    let address = ledger.addr().unwrap();
    let running = Arc::clone(&ledger);
    thread::spawn(move || running.serve_forever().unwrap());
    let ledger_endpoint = endpoint(&format!("http://{address}"), Some("t"), 5);

    // 只有完成帧计入预算；占位中的任务尚未花钱，不应挡住别的键。
    let Claim::New { lease: lease_one } = remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap()
    else {
        panic!("expected t1 claim");
    };
    assert!(matches!(
        remote_ledger::claim(&ledger_endpoint, "t2@0").unwrap(),
        Claim::New { .. }
    ));

    let frame = encode_frame(&SubagentResponse {
        task: "t1".into(),
        epoch: 0,
        status: DelegationStatus::Completed,
        content: b"done".to_vec(),
        tokens: 12,
        model: None,
        usage: None,
        dissent: None,
    })
    .unwrap();
    remote_ledger::complete(&ledger_endpoint, "t1@0", &lease_one, &frame).unwrap();
    let error = remote_ledger::claim(&ledger_endpoint, "t3@0").unwrap_err();
    assert!(error.contains("503"), "{error}");
}

#[test]
fn all_pending_capacity_rejects_new_claims_until_something_completes() {
    let ledger = Arc::new(
        LedgerServer::bind(
            LedgerServerConfig::new("127.0.0.1:0")
                .with_max_entries(1)
                .with_pending_ttl(Duration::from_secs(30)),
        )
        .unwrap(),
    );
    let address = ledger.addr().unwrap();
    let running = Arc::clone(&ledger);
    thread::spawn(move || running.serve_forever().unwrap());
    let ledger_endpoint = endpoint(&format!("http://{address}"), None, 5);

    let Claim::New { lease } = remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap() else {
        panic!("expected t1 claim");
    };
    // 容量被未完成的占位占满：不能为了新键丢掉仍在执行中的租约。
    let error = remote_ledger::claim(&ledger_endpoint, "t2@0").unwrap_err();
    assert!(error.contains("503"), "{error}");

    let frame = encode_frame(&SubagentResponse {
        task: "t1".into(),
        epoch: 0,
        status: DelegationStatus::Completed,
        content: b"done".to_vec(),
        tokens: 0,
        model: None,
        usage: None,
        dissent: None,
    })
    .unwrap();
    remote_ledger::complete(&ledger_endpoint, "t1@0", &lease, &frame).unwrap();

    // 完成不腾容量：Done 是跨机「只执行一次」的唯一权威，淘汰它等于允许同键重放，
    // 所以满账本对新键一律 503，只有过期的 Pending 才会被清掉。
    let error = remote_ledger::claim(&ledger_endpoint, "t2@0").unwrap_err();
    assert!(error.contains("503"), "{error}");
    // 同键重放仍然命中已完成记录，不会重复执行。
    assert!(matches!(
        remote_ledger::claim(&ledger_endpoint, "t1@0").unwrap(),
        Claim::Done(_)
    ));
}

#[test]
fn non_loopback_bind_requires_a_token() {
    let error = match LedgerServer::bind(LedgerServerConfig::new("0.0.0.0:0")) {
        Ok(_) => panic!("non-loopback bind without a token must fail"),
        Err(error) => error,
    };
    assert!(
        error
            .to_string()
            .contains("non-loopback bind requires a bearer token"),
        "{error}"
    );
    // loopback 上不带 token 仍然允许。
    LedgerServer::bind(LedgerServerConfig::new("127.0.0.1:0")).unwrap();
}
