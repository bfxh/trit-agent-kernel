//! `execute_fleet_with_routes` 的端到端回归：确认每个子任务请求体里带的是自己的
//! 模型名，而不是所有任务共用 base model。
//!
//! 用本地 SSE 替身接收 2 个并发请求，只校验 `model` 字段；不让替身参与完成裁决，
//! 所以即使任务最终失败，也不影响这次“路由是否生效”的断言。

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use trit_host::{
    FleetModelRoutes, FleetRunOptions, FleetTask, OpenAiConfig, SessionFleetReport, TaskModelRoute,
    execute_fleet_with_routes,
};

const SSE_RESPONSE: &str = include_str!("fixtures/reasonix/streaming/deepseek_stream_stop.sse");

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "trit-fleet-model-routes-{tag}-{}-{nanos}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    path
}

fn fleet(report_dir: &Path) -> SessionFleetReport {
    let _ = report_dir;
    SessionFleetReport {
        schema: 1,
        workers: 2,
        tasks: vec![
            FleetTask {
                path: String::new(),
                id: "task-a".into(),
                task: "a".into(),
                deps: vec![],
                workspace: None,
                parent: None,
                max_tokens: 0,
            },
            FleetTask {
                path: String::new(),
                id: "task-b".into(),
                task: "b".into(),
                deps: vec![],
                workspace: None,
                parent: None,
                max_tokens: 0,
            },
        ],
        layers: vec![vec!["task-a".into(), "task-b".into()]],
        skipped: vec![],
        cyclic: vec![],
    }
}

fn serve_two(
    mut on_model: impl FnMut(String) + Send + 'static,
) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut content_length = 0usize;
            let mut line = String::new();
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line == "\n" || line.is_empty() {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0u8; content_length];
            reader.read_exact(&mut body).unwrap();
            let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
            on_model(request["model"].as_str().unwrap_or_default().to_owned());
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                SSE_RESPONSE.len(),
                SSE_RESPONSE
            )
            .unwrap();
            stream.flush().unwrap();
        }
    });
    (format!("http://{address}/v1"), handle)
}

#[test]
fn each_task_request_carries_its_own_model() {
    let dir = temp_dir("e2e");
    let workspace = dir.join("workspace");
    let sessions = dir.join("sessions");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&sessions).unwrap();

    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_for_server = Arc::clone(&seen);
    let (base_url, server) = serve_two(move |model| {
        seen_for_server.lock().unwrap().push(model);
    });

    let routes = FleetModelRoutes {
        default: Some(TaskModelRoute {
            provider: None,
            model: Some("weak-default".into()),
        }),
        tasks: BTreeMap::from([(
            "task-a".to_owned(),
            TaskModelRoute {
                provider: None,
                model: Some("weak-a".into()),
            },
        )]),
    };
    let outcome = execute_fleet_with_routes(
        &fleet(&dir),
        &workspace,
        &sessions,
        OpenAiConfig::new(base_url, "sk-test", "strong-base"),
        FleetRunOptions {
            workers: 2,
            max_steps: 1,
            retries: 0,
            budget_usd: 0.0,
            allowed_workspaces: vec![],
            skills: None,
            skill_names: vec![],
        },
        routes,
    );
    let server_result = server.join();
    let models = seen.lock().unwrap().clone();
    let _ = fs::remove_dir_all(&dir);

    assert!(server_result.is_ok(), "mock server panicked");
    assert_eq!(
        models.len(),
        2,
        "expected one model call per task, got {models:?}; fleet outcome: {outcome:?}"
    );
    assert!(
        models.iter().any(|model| model == "weak-a"),
        "task-a did not use its own model: {models:?}"
    );
    assert!(
        models.iter().any(|model| model == "weak-default"),
        "task-b did not use the default route: {models:?}"
    );
    assert!(
        !models.iter().any(|model| model == "strong-base"),
        "base model leaked into a subagent request: {models:?}"
    );
}
