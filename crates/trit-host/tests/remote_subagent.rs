//! 远程子 agent：真实 loopback HTTP 往返，以及“没有合法响应就没有完成”的全部
//! 失败路径（鉴权、非 2xx、重定向、空体、截断、超限、引用不匹配、传输失败）。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use trit_host::{
    FRAME_CONTENT_TYPE, IDEMPOTENCY_HEADER, MAX_RESPONSE_BYTES, RemoteAgentRecord,
    RemoteAgentState, RemoteMode, RemoteServer, RemoteServerConfig, fetch_remote_agent_page,
    fetch_remote_agent_page_after, fetch_remote_agent_quota, fetch_remote_agent_snapshot,
    probe_remote_health, run_remote_subagent, run_remote_subagent_reply,
    run_remote_subagent_reply_cancellable, run_remote_subagent_reply_scoped,
};
use trit_orch::{
    AccessMode, CancelToken, CapsuleEntry, ContextCapsule, DelegationStatus, RemoteEndpoint,
    SubagentIdentity, SubagentProfile, SubagentRequest, SubagentResponse, Task, TaskSpec,
    decode_frame, encode_frame,
};

fn task(id: &str, epoch: u64) -> TaskSpec {
    TaskSpec {
        task: Task {
            id: id.into(),
            duration: 1,
            priority: 0,
            deps: Vec::new(),
        },
        epoch,
        ..TaskSpec::default()
    }
}

fn request() -> SubagentRequest {
    let capsule = ContextCapsule::inherit(
        vec![CapsuleEntry {
            key: "goal".into(),
            value: "ship".into(),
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
    SubagentRequest::new(&task("a", 3), capsule, profile)
}

fn state_dir(tag: &str) -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "trit-agent-state-{tag}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时钟应晚于纪元")
            .as_nanos()
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}

/// 重新绑定同一份状态文件时，上一份 server 的锁偶尔比 `serve_connections`
/// 返回晚一点释放（macOS 上更容易碰到）。这里做有界重试：等不到就让用例失败，
/// 不把真正的锁泄漏吞掉。
fn bind_state_server(state_path: &Path, max_agents: usize) -> RemoteServer {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let result = RemoteServer::bind(
            RemoteServerConfig::new("127.0.0.1:0")
                .with_max_agents(max_agents)
                .with_agent_state(state_path),
        );
        match result {
            Ok(server) => return server,
            Err(error) => {
                assert!(
                    Instant::now() < deadline,
                    "等 5 秒仍拿不到状态文件锁：{error}"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn endpoint(url: &str, token: Option<&str>, timeout_secs: u64) -> RemoteEndpoint {
    RemoteEndpoint {
        url: url.into(),
        auth_token: token.map(Into::into),
        timeout_secs,
    }
}

fn response(request: &SubagentRequest, status: DelegationStatus) -> SubagentResponse {
    SubagentResponse {
        task: request.task.clone(),
        epoch: request.epoch,
        status,
        content: b"remote output".to_vec(),
        tokens: 7,
        model: None,
        usage: None,
        dissent: None,
    }
}

type Captured = (Vec<u8>, Option<String>);

/// 一次性 loopback 服务端：收一个请求，按闭包回包并关闭。
fn serve_once(
    reply: impl FnOnce(&[u8], Option<&str>) -> (u16, Vec<u8>) + Send + 'static,
) -> (String, JoinHandle<Captured>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let mut content_length = 0usize;
        let mut authorization = None;
        loop {
            line.clear();
            reader.read_line(&mut line).unwrap();
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            let Some((name, value)) = trimmed.split_once(':') else {
                continue;
            };
            match name.trim().to_ascii_lowercase().as_str() {
                "content-length" => content_length = value.trim().parse().unwrap(),
                "authorization" => authorization = Some(value.trim().to_string()),
                _ => {}
            }
        }
        let mut body = vec![0u8; content_length];
        reader.read_exact(&mut body).unwrap();

        let (code, reply_body) = reply(&body, authorization.as_deref());
        let _ = write!(
            stream,
            "HTTP/1.1 {code} Reply\r\nContent-Type: {FRAME_CONTENT_TYPE}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            reply_body.len()
        );
        let _ = stream.write_all(&reply_body);
        let _ = stream.flush();
        (body, authorization)
    });
    (format!("http://{address}/run"), handle)
}

/// 用 `trit-host remote-echo` 起一个真实端点；stdout 首行给出实际端口。
fn spawn_echo(args: &[&str]) -> (String, Child) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("remote-echo")
        .arg("--bind")
        .arg("127.0.0.1:0")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let value: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    let bind = value["bind"].as_str().unwrap().to_string();
    (format!("http://{bind}/run"), child)
}

fn cancel(url: &str, key: &str) {
    let origin = url.strip_suffix("/run").unwrap_or(url);
    let address = origin.strip_prefix("http://").unwrap();
    let mut stream = TcpStream::connect(address).unwrap();
    write!(
        stream,
        "POST /cancel HTTP/1.1\r\nHost: test\r\n{IDEMPOTENCY_HEADER}: {key}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(
        response.starts_with("HTTP/1.1 204"),
        "cancel should be accepted, got {response}"
    );
}

fn health_status(address: &str, authorization: Option<&str>) -> String {
    let auth = authorization
        .map(|value| format!("Authorization: {value}\r\n"))
        .unwrap_or_default();
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "GET /health HTTP/1.1\r\nHost: test\r\n{auth}Content-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    // Windows 可能在服务端关闭连接时把已排队的响应变成 RST；已读到的字节仍然有效。
    let mut response = Vec::new();
    match stream.read_to_end(&mut response) {
        Ok(_) => {}
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
            ) => {}
        Err(error) => panic!("health response read failed: {error}"),
    }
    let response = String::from_utf8(response).unwrap();
    response.lines().next().unwrap_or_default().to_string()
}

#[test]
fn bearer_token_requires_an_exact_header() {
    let server =
        RemoteServer::bind(RemoteServerConfig::new("127.0.0.1:0").with_token("secret")).unwrap();
    let address = server.addr().unwrap().to_string();
    let handle = std::thread::spawn(move || server.serve_connections(5).unwrap());

    assert_eq!(
        health_status(&address, Some("Bearer secret")),
        "HTTP/1.1 200 OK"
    );
    for header in [
        Some("Bearer secre"),
        Some("Bearer secretx"),
        Some("bearer secret"),
        None,
    ] {
        let status = health_status(&address, header);
        assert!(
            status.starts_with("HTTP/1.1 401"),
            "near-match header {header:?} must be rejected, got {status}"
        );
    }
    handle.join().unwrap();
}

#[test]
fn remote_server_rejects_non_loopback_without_token() {
    let error = match RemoteServer::bind(RemoteServerConfig::new("0.0.0.0:0")) {
        Ok(_) => panic!("non-loopback bind without a token must fail"),
        Err(error) => error,
    };
    assert!(
        error
            .to_string()
            .contains("non-loopback bind requires a bearer token"),
        "{error}"
    );
    // loopback 无 token 仍然允许。
    RemoteServer::bind(RemoteServerConfig::new("127.0.0.1:0")).unwrap();
}

#[test]
fn remote_round_trip_over_loopback() {
    let request = request();
    let (url, handle) = serve_once(|body, auth| {
        assert!(
            auth.is_none(),
            "no token configured, no Authorization expected"
        );
        let mut buffer = body.to_vec();
        let received: SubagentRequest = decode_frame(&mut buffer).unwrap().unwrap();
        assert!(buffer.is_empty(), "request body must be exactly one frame");
        assert_eq!(received.task, "a");
        assert_eq!(received.epoch, 3);
        (
            200,
            encode_frame(&response(&received, DelegationStatus::Completed)).unwrap(),
        )
    });

    let result = run_remote_subagent(&endpoint(&url, None, 30), &request).unwrap();
    assert!(result.reusable(), "{:?}", result.status);
    assert_eq!(result.task, "a");
    assert_eq!(result.epoch, 3);
    assert!(result.reference().starts_with("a@3#"));
    assert_eq!(result.tokens, 7);

    let (body, _) = handle.join().unwrap();
    let mut buffer = body;
    let posted: SubagentRequest = decode_frame(&mut buffer).unwrap().unwrap();
    assert_eq!(posted, request);
}

#[test]
fn bearer_token_is_sent_and_required() {
    let request = request();
    let (url, handle) = serve_once(|body, auth| {
        assert_eq!(auth, Some("Bearer s3cret"));
        let mut buffer = body.to_vec();
        let received: SubagentRequest = decode_frame(&mut buffer).unwrap().unwrap();
        (
            200,
            encode_frame(&response(&received, DelegationStatus::Completed)).unwrap(),
        )
    });
    let result = run_remote_subagent(&endpoint(&url, Some("s3cret"), 30), &request).unwrap();
    assert!(result.reusable(), "{:?}", result.status);
    handle.join().unwrap();

    // 错误的 token 由服务端拒绝：401 → Failed，绝不 Completed。
    let (url, handle) = serve_once(|_, auth| {
        let ok = auth == Some("Bearer right");
        (if ok { 200 } else { 401 }, Vec::new())
    });
    let result = run_remote_subagent(&endpoint(&url, Some("wrong"), 30), &request).unwrap();
    assert!(
        matches!(&result.status, DelegationStatus::Failed { message } if message.contains("401")),
        "{:?}",
        result.status
    );
    assert!(!result.reusable());
    handle.join().unwrap();
}

#[test]
fn non_2xx_is_failed_not_completed() {
    let (url, handle) = serve_once(|_, _| (500, b"boom".to_vec()));
    let result = run_remote_subagent(&endpoint(&url, None, 30), &request()).unwrap();
    assert!(
        matches!(&result.status, DelegationStatus::Failed { message } if message.contains("500")),
        "{:?}",
        result.status
    );
    assert!(!result.reusable());
    handle.join().unwrap();
}

#[test]
fn redirect_is_not_followed() {
    // 3xx 一律不跳转：避免把 Authorization 引到另一个 host。
    let (url, handle) = serve_once(|_, _| (302, Vec::new()));
    let result = run_remote_subagent(&endpoint(&url, Some("token"), 30), &request()).unwrap();
    assert!(
        matches!(&result.status, DelegationStatus::Failed { message } if message.contains("302")),
        "{:?}",
        result.status
    );
    handle.join().unwrap();
}

#[test]
fn empty_body_is_failed() {
    let (url, handle) = serve_once(|_, _| (200, Vec::new()));
    let result = run_remote_subagent(&endpoint(&url, None, 30), &request()).unwrap();
    assert!(
        matches!(&result.status, DelegationStatus::Failed { message } if message.contains("no response frame")),
        "{:?}",
        result.status
    );
    assert!(!result.reusable());
    handle.join().unwrap();
}

#[test]
fn truncated_frame_is_failed() {
    let (url, handle) = serve_once(|_, _| {
        let mut body = 100u32.to_be_bytes().to_vec();
        body.extend_from_slice(b"{\"task\"");
        (200, body)
    });
    let result = run_remote_subagent(&endpoint(&url, None, 30), &request()).unwrap();
    assert!(
        matches!(&result.status, DelegationStatus::Failed { message } if message.contains("truncated")),
        "{:?}",
        result.status
    );
    handle.join().unwrap();
}

#[test]
fn oversized_response_is_failed() {
    // 超过 MAX_RESPONSE_BYTES 的体不解码，也不整读进内存放大。
    let (url, handle) = serve_once(|_, _| (200, vec![0u8; MAX_RESPONSE_BYTES + 1]));
    let result = run_remote_subagent(&endpoint(&url, None, 30), &request()).unwrap();
    assert!(
        matches!(&result.status, DelegationStatus::Failed { message } if message.contains("exceeds")),
        "{:?}",
        result.status
    );
    handle.join().unwrap();
}

#[test]
fn malformed_and_mismatched_responses_are_protocol_errors() {
    // 不是帧：没有长度前缀。
    let (url, handle) = serve_once(|_, _| (200, b"not-a-frame".to_vec()));
    let error = run_remote_subagent(&endpoint(&url, None, 30), &request()).unwrap_err();
    assert!(
        matches!(&error, trit_host::AgentError::Kernel(inner) if inner.kind() == "subagent_protocol"),
        "{error:?}"
    );
    handle.join().unwrap();

    // 合法帧但回收了别的 epoch：引用校验拒绝。
    let (url, handle) = serve_once(|_, _| {
        let mut response = response(&request(), DelegationStatus::Completed);
        response.epoch = 9;
        (200, encode_frame(&response).unwrap())
    });
    let error = run_remote_subagent(&endpoint(&url, None, 30), &request()).unwrap_err();
    assert!(
        matches!(&error, trit_host::AgentError::Kernel(inner) if inner.kind() == "subagent_protocol"),
        "{error:?}"
    );
    handle.join().unwrap();
}

#[test]
fn truncated_body_is_aborted() {
    // 200 头声明 100 字节，只写 10 字节就断开：传输失败，按 Aborted。
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let mut content_length = 0usize;
        loop {
            line.clear();
            reader.read_line(&mut line).unwrap();
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((name, value)) = trimmed.split_once(':')
                && name.trim().eq_ignore_ascii_case("content-length")
            {
                content_length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0u8; content_length];
        reader.read_exact(&mut body).unwrap();
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: {FRAME_CONTENT_TYPE}\r\nContent-Length: 100\r\nConnection: close\r\n\r\n"
        );
        let _ = stream.write_all(b"0123456789");
        let _ = stream.flush();
    });

    let result = run_remote_subagent(
        &endpoint(&format!("http://{addr}/run"), None, 5),
        &request(),
    )
    .unwrap();
    assert!(
        matches!(result.status, DelegationStatus::Aborted),
        "{:?}",
        result.status
    );
    assert!(!result.reusable());
    let _ = handle.join();
}

#[test]
fn transport_failure_is_aborted_not_completed() {
    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let result = run_remote_subagent(
        &endpoint(&format!("http://127.0.0.1:{port}/run"), None, 5),
        &request(),
    )
    .unwrap();
    assert!(
        matches!(result.status, DelegationStatus::Aborted),
        "{:?}",
        result.status
    );
    assert!(!result.reusable());
}

#[test]
fn plaintext_remote_is_rejected_without_transport() {
    // 未连网就先失败：明文 http 指向非 loopback 一律拒绝。
    let error = run_remote_subagent(
        &endpoint("http://agents.example.com/run", Some("token"), 30),
        &request(),
    )
    .unwrap_err();
    assert!(
        matches!(&error, trit_host::AgentError::Kernel(inner) if inner.kind() == "subagent_protocol"),
        "{error:?}"
    );
}

#[test]
fn remote_echo_bin_serves_a_real_endpoint() {
    let (url, mut child) = spawn_echo(&["--once", "--token", "t"]);
    let result = run_remote_subagent(&endpoint(&url, Some("t"), 30), &request()).unwrap();
    assert!(result.reusable(), "{:?}", result.status);
    assert!(result.reference().starts_with("a@3#"));
    assert!(child.wait().unwrap().success());
}

#[test]
fn remote_echo_fail_and_silent_modes_never_complete() {
    let (url, mut child) = spawn_echo(&["--once", "--fail"]);
    let result = run_remote_subagent(&endpoint(&url, None, 30), &request()).unwrap();
    assert!(
        matches!(result.status, DelegationStatus::Failed { .. }),
        "{:?}",
        result.status
    );
    child.wait().unwrap();

    let (url, mut child) = spawn_echo(&["--once", "--silent"]);
    let result = run_remote_subagent(&endpoint(&url, None, 30), &request()).unwrap();
    assert!(
        matches!(&result.status, DelegationStatus::Failed { message } if message.contains("no response frame")),
        "{:?}",
        result.status
    );
    child.wait().unwrap();
}

#[test]
fn remote_timeout_is_aborted() {
    let (url, mut child) = spawn_echo(&["--once", "--sleep-ms", "2000"]);
    let result = run_remote_subagent(&endpoint(&url, None, 1), &request()).unwrap();
    assert!(
        matches!(result.status, DelegationStatus::Aborted),
        "{:?}",
        result.status
    );
    assert!(!result.reusable());
    let _ = child.wait();
}

#[test]
fn request_deadline_aborts_cli_slow_request() {
    let (url, mut child) = spawn_echo(&[
        "--once",
        "--sleep-ms",
        "2000",
        "--request-timeout-ms",
        "250",
    ]);
    let started = Instant::now();
    let result = run_remote_subagent(&endpoint(&url, None, 30), &request()).unwrap();
    assert!(
        matches!(result.status, DelegationStatus::Aborted),
        "the CLI watchdog must abort a request past its deadline, got {:?}",
        result.status
    );
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "watchdog must fire before the 2s sleep completes, took {:?}",
        started.elapsed()
    );
    let _ = child.wait();
}

#[test]
fn health_probe_is_authenticated_and_does_not_execute() {
    let server = RemoteServer::bind(
        RemoteServerConfig::new("127.0.0.1:0")
            .with_token("t")
            .with_sleep_ms(2000),
    )
    .unwrap();
    let url = format!("http://{}/run", server.addr().unwrap());
    let handle = std::thread::spawn(move || {
        server.serve_once().unwrap();
        server.serve_once().unwrap();
    });

    let started = Instant::now();
    probe_remote_health(&endpoint(&url, Some("t"), 5)).unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "health probe must not enter the 2s sleep path: {:?}",
        started.elapsed()
    );

    let error = probe_remote_health(&endpoint(&url, None, 5)).unwrap_err();
    assert!(error.contains("401"), "{error}");
    handle.join().unwrap();
}

#[test]
fn idempotency_header_carries_task_at_epoch() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let mut content_length = 0usize;
        let mut idempotency = None;
        loop {
            line.clear();
            reader.read_line(&mut line).unwrap();
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            let Some((name, value)) = trimmed.split_once(':') else {
                continue;
            };
            match name.trim().to_ascii_lowercase().as_str() {
                "content-length" => content_length = value.trim().parse().unwrap(),
                "x-trit-idempotency" => idempotency = Some(value.trim().to_string()),
                _ => {}
            }
        }
        let mut body = vec![0u8; content_length];
        reader.read_exact(&mut body).unwrap();
        let mut buffer = body;
        let received: SubagentRequest = decode_frame(&mut buffer).unwrap().unwrap();
        let frame = encode_frame(&response(&received, DelegationStatus::Completed)).unwrap();
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: {FRAME_CONTENT_TYPE}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            frame.len()
        );
        let _ = stream.write_all(&frame);
        let _ = stream.flush();
        idempotency
    });

    let result = run_remote_subagent(
        &endpoint(&format!("http://{address}/run"), None, 5),
        &request(),
    )
    .unwrap();
    assert!(result.reusable(), "{:?}", result.status);
    assert_eq!(handle.join().unwrap().as_deref(), Some("a@3"));
}

#[test]
fn echo_server_dedupes_matching_idempotency_key() {
    // 同一个 key 的第二次请求必须直接回缓存，不再执行（也就跳过 sleep）。
    let server =
        RemoteServer::bind(RemoteServerConfig::new("127.0.0.1:0").with_sleep_ms(500)).unwrap();
    let url = format!("http://{}/run", server.addr().unwrap());
    let handle = std::thread::spawn(move || {
        server.serve_once().unwrap();
        server.serve_once().unwrap();
    });

    let started = Instant::now();
    let first = run_remote_subagent(&endpoint(&url, None, 30), &request()).unwrap();
    let first_elapsed = started.elapsed();
    assert!(first.reusable(), "{:?}", first.status);
    assert!(
        first_elapsed >= Duration::from_millis(450),
        "first request should execute and sleep: {first_elapsed:?}"
    );

    let started = Instant::now();
    let second = run_remote_subagent(&endpoint(&url, None, 30), &request()).unwrap();
    let second_elapsed = started.elapsed();
    assert!(second.reusable(), "{:?}", second.status);
    assert_eq!(second.reference(), first.reference());
    assert!(
        second_elapsed < Duration::from_millis(300),
        "dedupe hit must skip execution: {second_elapsed:?}"
    );
    handle.join().unwrap();
}

#[test]
fn execution_deadline_aborts_slow_request() {
    let server = RemoteServer::bind(
        RemoteServerConfig::new("127.0.0.1:0")
            .with_sleep_ms(2000)
            .with_exec_timeout(Duration::from_millis(250)),
    )
    .unwrap();
    let url = format!("http://{}/run", server.addr().unwrap());
    let handle = std::thread::spawn(move || server.serve_once().unwrap());

    let started = Instant::now();
    let reply = run_remote_subagent_reply(&endpoint(&url, None, 30), &request()).unwrap();
    assert!(
        matches!(reply.result.status, DelegationStatus::Aborted),
        "a request past its deadline must abort, got {:?}",
        reply.result.status
    );
    assert!(
        reply.deadline_exceeded,
        "the server must flag the abort as a deadline miss"
    );
    assert!(!reply.result.reusable());
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "deadline must fire before the 2s sleep completes, took {:?}",
        started.elapsed()
    );
    handle.join().unwrap();
}

#[test]
fn cache_byte_budget_evicts_the_oldest_response() {
    // 预算只够一条：第二条写入必须淘汰第一条，第三次请求才会重新执行。
    let first = request();
    let mut second = first.clone();
    second.epoch = 4;
    let expected_first = SubagentResponse {
        task: first.task.clone(),
        epoch: first.epoch,
        status: DelegationStatus::Completed,
        content: format!("远端回显 {}@{}", first.task, first.epoch).into_bytes(),
        tokens: 0,
        model: None,
        usage: None,
        dissent: None,
    };
    let frame_bytes = encode_frame(&expected_first).unwrap().len();
    let one_entry = format!("{}@{}", first.task, first.epoch).len() + frame_bytes;
    let server = RemoteServer::bind(
        RemoteServerConfig::new("127.0.0.1:0")
            .with_sleep_ms(250)
            .with_max_cache_bytes(one_entry + 1),
    )
    .unwrap();
    let url = format!("http://{}/run", server.addr().unwrap());
    let handle = std::thread::spawn(move || {
        server.serve_once().unwrap();
        server.serve_once().unwrap();
        server.serve_once().unwrap();
    });

    for (label, request) in [
        ("first", &first),
        ("second", &second),
        ("first-again", &first),
    ] {
        let started = Instant::now();
        let result = run_remote_subagent(&endpoint(&url, None, 30), request).unwrap();
        assert!(result.reusable(), "{label}: {:?}", result.status);
        assert!(
            started.elapsed() >= Duration::from_millis(200),
            "{label} must execute instead of hitting an over-budget cache: {:?}",
            started.elapsed()
        );
    }
    handle.join().unwrap();
}

#[test]
fn cache_ttl_expires_completed_responses() {
    let server = Arc::new(
        RemoteServer::bind(
            RemoteServerConfig::new("127.0.0.1:0").with_cache_ttl(Duration::from_millis(300)),
        )
        .unwrap(),
    );
    let url = format!("http://{}/run", server.addr().unwrap());
    let worker = {
        let server = Arc::clone(&server);
        std::thread::spawn(move || server.serve_connections(3).unwrap())
    };
    let request = request();

    for label in ["first", "cache-hit"] {
        let result = run_remote_subagent(&endpoint(&url, None, 30), &request).unwrap();
        assert!(
            matches!(&result.status, DelegationStatus::Completed),
            "{label}: {:?}",
            result.status
        );
    }
    assert_eq!(
        server.executed_requests(),
        1,
        "a duplicate inside the TTL must replay the cached response"
    );

    std::thread::sleep(Duration::from_millis(500));
    let result = run_remote_subagent(&endpoint(&url, None, 30), &request).unwrap();
    assert!(
        matches!(&result.status, DelegationStatus::Completed),
        "after TTL: {:?}",
        result.status
    );
    assert_eq!(
        server.executed_requests(),
        2,
        "an expired entry must not be replayed"
    );
    worker.join().unwrap();
}

#[test]
fn concurrent_duplicate_requests_execute_once_without_a_ledger() {
    let server = Arc::new(
        RemoteServer::bind(RemoteServerConfig::new("127.0.0.1:0").with_sleep_ms(250)).unwrap(),
    );
    let url = format!("http://{}/run", server.addr().unwrap());
    let worker = {
        let server = Arc::clone(&server);
        std::thread::spawn(move || server.serve_connections(2).unwrap())
    };
    let request = request();
    let first = {
        let endpoint = endpoint(&url, None, 30);
        let request = request.clone();
        std::thread::spawn(move || run_remote_subagent(&endpoint, &request))
    };
    let second = {
        let endpoint = endpoint(&url, None, 30);
        let request = request.clone();
        std::thread::spawn(move || run_remote_subagent(&endpoint, &request))
    };

    for (label, worker) in [("first", first), ("second", second)] {
        let response = worker.join().unwrap().unwrap();
        assert!(
            matches!(&response.status, DelegationStatus::Completed),
            "{label}: {:?}",
            response.status
        );
    }
    worker.join().unwrap();
    assert_eq!(
        server.executed_requests(),
        1,
        "the second duplicate must wait and replay the cached response"
    );
}

#[test]
fn oversized_header_line_is_rejected_with_431() {
    let (url, mut child) = spawn_echo(&["--once"]);
    let origin = url.strip_suffix("/run").unwrap();
    let address = origin.strip_prefix("http://").unwrap();
    let mut stream = TcpStream::connect(address).unwrap();
    write!(
        stream,
        "POST /run HTTP/1.1\r\nHost: test\r\nX-Long: {}\r\n",
        "a".repeat(9000)
    )
    .unwrap();
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    assert!(
        response.starts_with("HTTP/1.1 431"),
        "oversized header must be rejected, got {response}"
    );
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn too_many_headers_are_rejected_with_431() {
    let (url, mut child) = spawn_echo(&["--once"]);
    let origin = url.strip_suffix("/run").unwrap();
    let address = origin.strip_prefix("http://").unwrap();
    let mut stream = TcpStream::connect(address).unwrap();
    let mut request = String::from("POST /run HTTP/1.1\r\nHost: test\r\n");
    for index in 0..65 {
        request.push_str(&format!("X-Header-{index}: value\r\n"));
    }
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    assert!(
        response.starts_with("HTTP/1.1 431"),
        "too many headers must be rejected, got {response}"
    );
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn oversized_header_block_is_rejected_with_431() {
    let (url, mut child) = spawn_echo(&["--once"]);
    let origin = url.strip_suffix("/run").unwrap();
    let address = origin.strip_prefix("http://").unwrap();
    let mut stream = TcpStream::connect(address).unwrap();
    let mut request = String::from("POST /run HTTP/1.1\r\nHost: test\r\n");
    let filler = "b".repeat(8000);
    for index in 0..9 {
        request.push_str(&format!("X-Header-{index}: {filler}\r\n"));
    }
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    assert!(
        response.starts_with("HTTP/1.1 431"),
        "oversized header block must be rejected, got {response}"
    );
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn request_read_deadline_aborts_slow_header_trickle() {
    let (url, mut child) = spawn_echo(&["--once", "--request-read-timeout-ms", "400"]);
    let origin = url.strip_suffix("/run").unwrap();
    let address = origin.strip_prefix("http://").unwrap();
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut writer = stream.try_clone().unwrap();
    let writer = std::thread::spawn(move || {
        writer
            .write_all(b"POST /run HTTP/1.1\r\nHost: test\r\nX-Slow: ")
            .unwrap();
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(150));
            if writer.write_all(b"a").is_err() {
                break;
            }
        }
    });
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    let _ = writer.join();
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        response.starts_with("HTTP/1.1 408"),
        "slow headers must hit the total read deadline, got {response}"
    );
}

#[test]
fn request_read_deadline_aborts_slow_body_upload() {
    let (url, mut child) = spawn_echo(&["--once", "--request-read-timeout-ms", "400"]);
    let origin = url.strip_suffix("/run").unwrap();
    let address = origin.strip_prefix("http://").unwrap();
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut writer = stream.try_clone().unwrap();
    let writer = std::thread::spawn(move || {
        writer
            .write_all(b"POST /run HTTP/1.1\r\nHost: test\r\nContent-Length: 10\r\n\r\n")
            .unwrap();
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(150));
            if writer.write_all(b"a").is_err() {
                break;
            }
        }
    });
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    let _ = writer.join();
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        response.starts_with("HTTP/1.1 408"),
        "slow body upload must hit the total read deadline, got {response}"
    );
}

#[test]
fn echo_server_rejects_browser_origin_before_framing() {
    // 本机端口不能被任意网页通过 no-cors/DNS rebinding 触发；带 Origin 即 403。
    let server = RemoteServer::bind(RemoteServerConfig::new("127.0.0.1:0")).unwrap();
    let address = server.addr().unwrap();
    let handle = std::thread::spawn(move || {
        let _ = server.serve_once();
    });

    let frame = encode_frame(&request()).unwrap();
    let mut stream = TcpStream::connect(address).unwrap();
    let _ = write!(
        stream,
        "POST /run HTTP/1.1\r\nHost: test\r\nOrigin: http://evil.example\r\nContent-Type: {FRAME_CONTENT_TYPE}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        frame.len()
    );
    let _ = stream.write_all(&frame);
    let _ = stream.flush();

    let mut reader = BufReader::new(stream);
    let mut response = String::new();
    let _ = reader.read_line(&mut response);
    assert!(
        response.starts_with("HTTP/1.1 403"),
        "browser origin must be rejected, got {response}"
    );
    handle.join().unwrap();
}

#[test]
fn echo_server_rejects_mismatched_idempotency_key() {
    // 头里的 key 与帧里的 task@epoch 不一致：400，不解帧执行。
    let server = RemoteServer::bind(RemoteServerConfig::new("127.0.0.1:0")).unwrap();
    let address = server.addr().unwrap();
    let handle = std::thread::spawn(move || {
        let _ = server.serve_once();
    });

    let frame = encode_frame(&request()).unwrap();
    let mut stream = TcpStream::connect(address).unwrap();
    let _ = write!(
        stream,
        "POST /run HTTP/1.1\r\nHost: test\r\n{IDEMPOTENCY_HEADER}: b@3\r\nContent-Type: {FRAME_CONTENT_TYPE}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        frame.len()
    );
    let _ = stream.write_all(&frame);
    let _ = stream.flush();

    let mut reader = BufReader::new(stream);
    let mut response = String::new();
    let _ = reader.read_line(&mut response);
    assert!(
        response.starts_with("HTTP/1.1 400"),
        "unexpected response: {response}"
    );
    handle.join().unwrap();
}

#[test]
fn scoped_idempotency_isolates_plans_and_dedupes_within_scope() {
    // 不同计划即使 task@epoch 相同，也必须各自执行；同计划的重复请求才命中缓存。
    let server =
        RemoteServer::bind(RemoteServerConfig::new("127.0.0.1:0").with_sleep_ms(500)).unwrap();
    let url = format!("http://{}/run", server.addr().unwrap());
    let handle = std::thread::spawn(move || {
        server.serve_once().unwrap();
        server.serve_once().unwrap();
        server.serve_once().unwrap();
    });
    let endpoint = endpoint(&url, None, 30);
    let request = request();

    let started = Instant::now();
    let first =
        run_remote_subagent_reply_scoped(&endpoint, &request, None, Some("plan-a")).unwrap();
    assert!(first.result.reusable(), "{:?}", first.result.status);
    assert!(
        started.elapsed() >= Duration::from_millis(450),
        "first plan-a request should execute"
    );

    let started = Instant::now();
    let other =
        run_remote_subagent_reply_scoped(&endpoint, &request, None, Some("plan-b")).unwrap();
    assert!(other.result.reusable(), "{:?}", other.result.status);
    assert!(
        started.elapsed() >= Duration::from_millis(450),
        "same task in another scope must not reuse plan-a's cached response"
    );

    let started = Instant::now();
    let repeat =
        run_remote_subagent_reply_scoped(&endpoint, &request, None, Some("plan-a")).unwrap();
    assert!(repeat.result.reusable(), "{:?}", repeat.result.status);
    assert!(
        started.elapsed() < Duration::from_millis(300),
        "same scope must hit the cached response"
    );
    assert_eq!(repeat.result.reference(), first.result.reference());
    handle.join().unwrap();
}

#[test]
fn unsafe_idempotency_scope_is_rejected_before_network() {
    let endpoint = endpoint("http://127.0.0.1:9/run", None, 1);
    let error = run_remote_subagent_reply_scoped(&endpoint, &request(), None, Some("../escape"))
        .unwrap_err();
    assert!(
        error.to_string().contains("not a safe namespace"),
        "unexpected error: {error}"
    );
}

#[test]
fn connection_limit_rejects_excess_with_503() {
    let server = Arc::new(
        RemoteServer::bind(
            RemoteServerConfig::new("127.0.0.1:0")
                .with_sleep_ms(3000)
                .with_max_connections(1),
        )
        .unwrap(),
    );
    let address = server.addr().unwrap();
    let running = Arc::clone(&server);
    std::thread::spawn(move || {
        let _ = running.serve_forever();
    });

    let frame = encode_frame(&request()).unwrap();
    let mut first = TcpStream::connect(address).unwrap();
    let _ = write!(
        first,
        "POST /run HTTP/1.1\r\nHost: test\r\nContent-Type: {FRAME_CONTENT_TYPE}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        frame.len()
    );
    let _ = first.write_all(&frame);
    let _ = first.flush();
    // 等第一个连接被 accept 并占住唯一槽位。
    std::thread::sleep(Duration::from_millis(150));

    // 连接上限在读取请求前判定；不发请求也能观察 503，且避免未读数据触发 RST。
    let second = TcpStream::connect(address).unwrap();
    let mut reader = BufReader::new(second);
    let mut status = String::new();
    reader.read_line(&mut status).unwrap();
    assert!(
        status.starts_with("HTTP/1.1 503"),
        "excess connection must be rejected with 503, got {status}"
    );

    drop(first);
    drop(server);
}

#[test]
fn cancel_reaches_all_concurrent_requests_with_the_same_key() {
    let (url, mut child) = spawn_echo(&["--sleep-ms", "1000"]);
    let endpoint = endpoint(&url, None, 10);
    let request = request();
    let first = {
        let endpoint = endpoint.clone();
        let request = request.clone();
        std::thread::spawn(move || run_remote_subagent(&endpoint, &request))
    };
    let second = {
        let endpoint = endpoint.clone();
        let request = request.clone();
        std::thread::spawn(move || run_remote_subagent(&endpoint, &request))
    };

    std::thread::sleep(Duration::from_millis(250));
    cancel(&url, "a@3");
    // 两个请求的登记有先后；再取消一次，确保晚到者也被覆盖。
    std::thread::sleep(Duration::from_millis(100));
    cancel(&url, "a@3");

    for (label, worker) in [("first", first), ("second", second)] {
        let response = worker.join().unwrap().unwrap();
        assert!(
            matches!(&response.status, DelegationStatus::Aborted),
            "{label} must be aborted, got {:?}",
            response.status
        );
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn cancellation_reaches_slow_server_and_returns_aborted() {
    let (url, mut child) = spawn_echo(&["--sleep-ms", "3000"]);
    let endpoint = endpoint(&url, None, 10);
    let request = request();
    let cancel = CancelToken::new();
    let token = cancel.clone();
    let started = Instant::now();
    let worker = std::thread::spawn(move || {
        run_remote_subagent_reply_cancellable(&endpoint, &request, &token)
    });

    std::thread::sleep(Duration::from_millis(150));
    cancel.cancel();
    let reply = worker.join().unwrap().unwrap();
    assert!(
        matches!(&reply.result.status, DelegationStatus::Aborted),
        "expected Aborted, got {:?}",
        reply.result.status
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "cancel must not wait for the 3s sleep: {:?}",
        started.elapsed()
    );
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn echo_server_registers_identity_in_shared_tree() {
    // 身份合法时不仅执行，还要能落进远端共享注册表；这是跨机树重建的入口。
    let server = Arc::new(RemoteServer::bind(RemoteServerConfig::new("127.0.0.1:0")).unwrap());
    let address = server.addr().unwrap();
    let serving = Arc::clone(&server);
    let handle = std::thread::spawn(move || {
        let _ = serving.serve_connections(2);
    });

    let identity = SubagentIdentity {
        agent_id: "0001000100000001".into(),
        parent_id: None,
        depth: 1,
        tier: "strong".into(),
    };
    let endpoint = endpoint(&format!("http://{address}/run"), None, 5);
    let request = request().with_identity(identity.clone());
    let reply = run_remote_subagent_reply(&endpoint, &request).unwrap();
    assert!(matches!(reply.result.status, DelegationStatus::Completed));

    // 第二个连接走只读快照：必须能从 HTTP 层看到刚落下的身份。
    let snapshot = fetch_remote_agent_snapshot(&endpoint).unwrap();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].agent_id, identity.agent_id);
    assert_eq!(snapshot[0].depth, 1);
    assert_eq!(snapshot[0].tier, "strong");
    assert_eq!(snapshot[0].task, "a");
    assert!(!snapshot[0].parent_external);

    handle.join().unwrap();
    assert_eq!(server.agent_snapshot().len(), 1);
}

#[test]
fn agent_page_endpoint_filters_and_pages() {
    let server = Arc::new(RemoteServer::bind(RemoteServerConfig::new("127.0.0.1:0")).unwrap());
    let address = server.addr().unwrap();
    let serving = Arc::clone(&server);
    let handle = std::thread::spawn(move || {
        let _ = serving.serve_connections(6);
    });
    let endpoint = endpoint(&format!("http://{address}/run"), None, 5);
    for index in 1..=3 {
        let agent_id = format!("0001000b0000000{index}");
        let identity = SubagentIdentity {
            agent_id: agent_id.clone(),
            parent_id: None,
            depth: 1,
            tier: "strong".into(),
        };
        let reply = run_remote_subagent_reply_scoped(
            &endpoint,
            &request().with_identity(identity),
            None,
            Some(&agent_id),
        )
        .unwrap();
        assert!(matches!(reply.result.status, DelegationStatus::Completed));
    }

    let page = fetch_remote_agent_page(&endpoint, 1, 1, Some(RemoteAgentState::Completed)).unwrap();
    assert_eq!(page.total, 3);
    assert_eq!(page.offset, 1);
    assert_eq!(page.limit, 1);
    assert_eq!(page.records.len(), 1);
    assert_eq!(page.records[0].agent_id, "0001000b00000002");
    assert_eq!(page.records[0].state, RemoteAgentState::Completed);

    let first = fetch_remote_agent_page_after(&endpoint, None, 2, None).unwrap();
    assert_eq!(first.total, 3);
    assert_eq!(first.records.len(), 2);
    assert!(first.has_more);
    assert_eq!(first.next_after.as_deref(), Some("0001000b00000002"));
    let second =
        fetch_remote_agent_page_after(&endpoint, first.next_after.as_deref(), 2, None).unwrap();
    assert_eq!(second.records.len(), 1);
    assert_eq!(second.records[0].agent_id, "0001000b00000003");
    assert!(!second.has_more);
    assert!(second.next_after.is_none());
    handle.join().unwrap();
}

#[test]
fn cli_terminal_retention_evicts_oldest_terminal_record() {
    let (url, mut child) = spawn_echo(&["--terminal-retention", "1"]);
    let endpoint = endpoint(&url, None, 5);
    for index in 1..=2 {
        let agent_id = format!("0001000c0000000{index}");
        let identity = SubagentIdentity {
            agent_id: agent_id.clone(),
            parent_id: None,
            depth: 1,
            tier: "strong".into(),
        };
        let reply = run_remote_subagent_reply_scoped(
            &endpoint,
            &request().with_identity(identity),
            None,
            Some(&agent_id),
        )
        .unwrap();
        assert!(matches!(reply.result.status, DelegationStatus::Completed));
    }
    let snapshot = fetch_remote_agent_snapshot(&endpoint).unwrap();
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].agent_id, "0001000c00000002");
    assert_eq!(snapshot[0].state, RemoteAgentState::Completed);
}

#[test]
fn echo_server_rejects_conflicting_identity_without_overwriting() {
    // 同一个 agent_id 第二次换了深度：400，共享树保持第一次的结构。
    let server = Arc::new(RemoteServer::bind(RemoteServerConfig::new("127.0.0.1:0")).unwrap());
    let address = server.addr().unwrap();
    let serving = Arc::clone(&server);
    let handle = std::thread::spawn(move || {
        let _ = serving.serve_connections(2);
    });
    let endpoint = endpoint(&format!("http://{address}/run"), None, 5);

    let first = SubagentIdentity {
        agent_id: "0001000100000001".into(),
        parent_id: None,
        depth: 1,
        tier: "strong".into(),
    };
    let reply = run_remote_subagent_reply(&endpoint, &request().with_identity(first)).unwrap();
    assert!(matches!(reply.result.status, DelegationStatus::Completed));

    let conflicting = SubagentIdentity {
        agent_id: "0001000100000001".into(),
        parent_id: None,
        depth: 2,
        tier: "strong".into(),
    };
    let reply =
        run_remote_subagent_reply(&endpoint, &request().with_identity(conflicting)).unwrap();
    assert!(
        matches!(
            &reply.result.status,
            DelegationStatus::Failed { message } if message.contains("400")
        ),
        "冲突身份必须以 HTTP 400 拒绝，实际 {:?}",
        reply.result.status
    );

    handle.join().unwrap();
    let snapshot = server.agent_snapshot();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].depth, 1);
}

#[test]
fn agents_snapshot_requires_bearer_token() {
    // `GET /agents` 和任务帧共用鉴权，不能成为绕过 token 的旁路。
    let server = Arc::new(
        RemoteServer::bind(RemoteServerConfig::new("127.0.0.1:0").with_token("secret")).unwrap(),
    );
    let address = server.addr().unwrap();
    let serving = Arc::clone(&server);
    let handle = std::thread::spawn(move || {
        let _ = serving.serve_connections(3);
    });
    let url = format!("http://{address}/run");
    let authed = endpoint(&url, Some("secret"), 5);
    run_remote_subagent_reply(&authed, &request()).unwrap();

    let error = fetch_remote_agent_snapshot(&endpoint(&url, None, 5)).unwrap_err();
    assert!(
        error.to_string().contains("401"),
        "不带 token 的快照请求必须被拒绝，实际 {error}"
    );
    let error = fetch_remote_agent_quota(&endpoint(&url, None, 5)).unwrap_err();
    assert!(
        error.to_string().contains("401"),
        "不带 token 的配额请求必须被拒绝，实际 {error}"
    );
    handle.join().unwrap();
}

#[test]
fn active_agent_limit_rejects_new_identity_and_releases_after_completion() {
    // max_agents=1：第一个身份在 sleep 期间占住活跃配额，第二个新身份 400。
    let server = Arc::new(
        RemoteServer::bind(
            RemoteServerConfig::new("127.0.0.1:0")
                .with_sleep_ms(500)
                .with_max_agents(1),
        )
        .unwrap(),
    );
    let address = server.addr().unwrap();
    let serving = Arc::clone(&server);
    let handle = std::thread::spawn(move || {
        let _ = serving.serve_connections(2);
    });
    let endpoint = endpoint(&format!("http://{address}/run"), None, 5);

    let first = SubagentIdentity {
        agent_id: "0001000100000001".into(),
        parent_id: None,
        depth: 1,
        tier: "strong".into(),
    };
    let first_endpoint = endpoint.clone();
    let first_worker = std::thread::spawn(move || {
        run_remote_subagent_reply(&first_endpoint, &request().with_identity(first))
    });
    // 等第一个请求完成登记并进入 sleep，再打第二个连接。
    std::thread::sleep(Duration::from_millis(250));

    let second = SubagentIdentity {
        agent_id: "0001000100000002".into(),
        parent_id: None,
        depth: 1,
        tier: "strong".into(),
    };
    let second_reply =
        run_remote_subagent_reply(&endpoint, &request().with_identity(second)).unwrap();
    assert!(
        matches!(
            &second_reply.result.status,
            DelegationStatus::Failed { message } if message.contains("400")
        ),
        "第二个身份必须被活跃配额拒绝，实际 {:?}",
        second_reply.result.status
    );

    let first_reply = first_worker.join().unwrap().unwrap();
    assert!(matches!(
        first_reply.result.status,
        DelegationStatus::Completed
    ));
    handle.join().unwrap();

    let snapshot = server.agent_snapshot();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].agent_id, "0001000100000001");
    assert_eq!(snapshot[0].state, RemoteAgentState::Completed);
}

#[test]
fn silent_success_releases_quota_and_records_completed() {
    // Silent 不回帧，但任务成功；两个顺序请求都能被接受，说明第一个没有把配额留在 Aborted。
    let server = Arc::new(
        RemoteServer::bind(
            RemoteServerConfig::new("127.0.0.1:0")
                .with_mode(RemoteMode::Silent)
                .with_max_agents(1),
        )
        .unwrap(),
    );
    let address = server.addr().unwrap();
    let serving = Arc::clone(&server);
    let handle = std::thread::spawn(move || {
        let _ = serving.serve_connections(2);
    });
    let endpoint = endpoint(&format!("http://{address}/run"), None, 5);

    for id in ["0001000100000011", "0001000100000012"] {
        let identity = SubagentIdentity {
            agent_id: id.into(),
            parent_id: None,
            depth: 1,
            tier: "strong".into(),
        };
        // Silent 响应体为空，客户端解析失败是预期行为；这里只关心服务端账本。
        let _ = run_remote_subagent_reply(&endpoint, &request().with_identity(identity));
    }
    handle.join().unwrap();

    let snapshot = server.agent_snapshot();
    assert_eq!(snapshot.len(), 2);
    assert!(
        snapshot
            .iter()
            .all(|record| record.state == RemoteAgentState::Completed)
    );
}

#[test]
fn quota_endpoint_reports_active_and_released_counts() {
    let server = Arc::new(
        RemoteServer::bind(
            RemoteServerConfig::new("127.0.0.1:0")
                .with_sleep_ms(500)
                .with_max_agents(2),
        )
        .unwrap(),
    );
    let address = server.addr().unwrap();
    let serving = Arc::clone(&server);
    let handle = std::thread::spawn(move || {
        let _ = serving.serve_connections(2);
    });
    let endpoint = endpoint(&format!("http://{address}/run"), None, 5);
    let identity = SubagentIdentity {
        agent_id: "0001000200000001".into(),
        parent_id: None,
        depth: 1,
        tier: "strong".into(),
    };
    let worker_endpoint = endpoint.clone();
    let worker = std::thread::spawn(move || {
        run_remote_subagent_reply(&worker_endpoint, &request().with_identity(identity))
    });
    std::thread::sleep(Duration::from_millis(250));

    let quota = fetch_remote_agent_quota(&endpoint).unwrap();
    assert_eq!(quota.records, 1);
    assert_eq!(quota.active, 1);
    assert_eq!(quota.max_active, 2);
    assert_eq!(quota.available(), 1);

    worker.join().unwrap().unwrap();
    handle.join().unwrap();
    // 连接已关闭，用进程内视图核对终态释放。
    let quota = server.agent_quota();
    assert_eq!(quota.active, 0);
    assert_eq!(quota.records, 1);
}

#[test]
fn agent_state_restores_completed_records_across_restart() {
    let dir = state_dir("restart");
    let state_path = dir.join("agents.json");
    let identity = SubagentIdentity {
        agent_id: "0001000800000001".into(),
        parent_id: None,
        depth: 1,
        tier: "strong".into(),
    };

    let first = Arc::new(bind_state_server(&state_path, 1));
    let address = first.addr().unwrap();
    let serving = Arc::clone(&first);
    let handle = std::thread::spawn(move || {
        let _ = serving.serve_connections(1);
    });
    let first_endpoint = endpoint(&format!("http://{address}/run"), None, 5);
    run_remote_subagent_reply(&first_endpoint, &request().with_identity(identity)).unwrap();
    handle.join().unwrap();
    assert_eq!(first.agent_snapshot()[0].state, RemoteAgentState::Completed);
    drop(first);

    // 重启后身份、任务和终态仍在；配额从 0 活跃开始。
    let second = Arc::new(bind_state_server(&state_path, 1));
    let address = second.addr().unwrap();
    let snapshot = second.agent_snapshot();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].agent_id, "0001000800000001");
    assert_eq!(snapshot[0].task, "a");
    assert_eq!(snapshot[0].state, RemoteAgentState::Completed);
    let quota = second.agent_quota();
    assert_eq!(quota.records, 1);
    assert_eq!(quota.active, 0);
    assert_eq!(quota.max_active, 1);

    // 落盘表也能通过 HTTP 快照读回，供 agent-run --verify 使用。
    let serving = Arc::clone(&second);
    let handle = std::thread::spawn(move || {
        let _ = serving.serve_connections(1);
    });
    let remote = endpoint(&format!("http://{address}/run"), None, 5);
    let remote_snapshot = fetch_remote_agent_snapshot(&remote).unwrap();
    assert_eq!(remote_snapshot.len(), 1);
    assert_eq!(remote_snapshot[0].state, RemoteAgentState::Completed);
    handle.join().unwrap();
}

#[test]
fn stale_running_record_is_aborted_on_restart_and_frees_quota() {
    let dir = state_dir("stale");
    let state_path = dir.join("agents.json");
    let stale = RemoteAgentRecord {
        agent_id: "0001000900000001".into(),
        parent_id: None,
        depth: 1,
        tier: "strong".into(),
        task: "stale@1".into(),
        parent_external: false,
        state: RemoteAgentState::Running,
        finished_seq: 0,
    };
    std::fs::write(&state_path, serde_json::to_vec(&[stale]).unwrap()).unwrap();

    let server = Arc::new(
        RemoteServer::bind(
            RemoteServerConfig::new("127.0.0.1:0")
                .with_max_agents(1)
                .with_agent_state(&state_path),
        )
        .unwrap(),
    );
    let snapshot = server.agent_snapshot();
    assert_eq!(snapshot[0].state, RemoteAgentState::Aborted);
    assert_eq!(server.agent_quota().active, 0);

    // 旧进程留下的 running 不占配额，新 agent 应能登记并完成。
    let address = server.addr().unwrap();
    let serving = Arc::clone(&server);
    let handle = std::thread::spawn(move || {
        let _ = serving.serve_connections(1);
    });
    let endpoint = endpoint(&format!("http://{address}/run"), None, 5);
    let identity = SubagentIdentity {
        agent_id: "0001000900000002".into(),
        parent_id: None,
        depth: 1,
        tier: "strong".into(),
    };
    let reply = run_remote_subagent_reply(&endpoint, &request().with_identity(identity)).unwrap();
    assert!(matches!(reply.result.status, DelegationStatus::Completed));
    handle.join().unwrap();
    let snapshot = server.agent_snapshot();
    assert_eq!(snapshot.len(), 2);
    assert!(
        snapshot
            .iter()
            .any(|record| record.state == RemoteAgentState::Completed)
    );
}

#[test]
fn cli_agent_state_flag_persists_and_reloads_tree() {
    let dir = state_dir("cli");
    let state_path = dir.join("agents.json");
    let state_arg = state_path.to_str().unwrap().to_string();
    let identity = SubagentIdentity {
        agent_id: "0001000a00000001".into(),
        parent_id: None,
        depth: 1,
        tier: "strong".into(),
    };

    let (url, mut child) = spawn_echo(&["--agent-state", state_arg.as_str()]);
    let first_endpoint = endpoint(&url, None, 5);
    run_remote_subagent_reply(&first_endpoint, &request().with_identity(identity)).unwrap();
    let _ = child.kill();
    let _ = child.wait();
    assert!(state_path.exists(), "必须写出 agent 状态文件");

    let (url, mut restarted) = spawn_echo(&["--agent-state", state_arg.as_str()]);
    let restarted_endpoint = endpoint(&url, None, 5);
    let snapshot = fetch_remote_agent_snapshot(&restarted_endpoint).unwrap();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].agent_id, "0001000a00000001");
    assert_eq!(snapshot[0].state, RemoteAgentState::Completed);
    let _ = restarted.kill();
    let _ = restarted.wait();
}

#[test]
fn corrupt_agent_journal_fails_bind_instead_of_starting_empty() {
    let dir = state_dir("journal-corrupt");
    let state_path = dir.join("agents.json");
    std::fs::write(&state_path, b"[]").unwrap();
    let journal = state_path.with_file_name("agents.json.journal");
    std::fs::write(
        &journal,
        b"{\"seq\":1,\"op\":\"finish\",\"agent_id\":\"0001000800000001\",\"state\":\"completed\"}\nnot json\n",
    )
    .unwrap();
    let error = match RemoteServer::bind(
        RemoteServerConfig::new("127.0.0.1:0").with_agent_state(&state_path),
    ) {
        Ok(_) => panic!("损坏的 agent 日志不得启动"),
        Err(error) => error,
    };
    let text = format!("{error:?}");
    assert!(text.contains("日志"), "意外的错误：{text}");
}

#[test]
fn corrupt_agent_state_fails_bind_instead_of_starting_empty() {
    let dir = state_dir("corrupt");
    let state_path = dir.join("agents.json");
    std::fs::write(&state_path, b"{not-json").unwrap();
    let error = match RemoteServer::bind(
        RemoteServerConfig::new("127.0.0.1:0").with_agent_state(&state_path),
    ) {
        Ok(_) => panic!("损坏的 agent 状态不得启动"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
}
