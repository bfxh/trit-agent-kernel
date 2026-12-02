//! `agent-plan` 的进程级回归：跨机容量分配、超额失败关闭与 token 不落盘。

use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(tag: &str) -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "trit-agent-plan-{tag}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn machines_json(path: &PathBuf) {
    let machines = serde_json::json!([
        {
            "machine_id": 1,
            "kernel_epoch": 7,
            "endpoint": {
                "url": "http://127.0.0.1:9101",
                "auth_token": "secret-token-xyz",
                "timeout_secs": 30
            },
            "max_agents": 600
        },
        {
            "machine_id": 2,
            "kernel_epoch": 8,
            "endpoint": {
                "url": "http://127.0.0.1:9102",
                "timeout_secs": 30
            },
            "max_agents": 300
        },
        {
            "machine_id": 3,
            "kernel_epoch": 9,
            "endpoint": {
                "url": "http://127.0.0.1:9103",
                "timeout_secs": 30
            },
            "max_agents": 100
        }
    ]);
    std::fs::write(path, machines.to_string()).unwrap();
}

#[test]
fn plans_one_thousand_agents_and_never_prints_tokens() {
    let dir = temp_dir("ok");
    let machines = dir.join("machines.json");
    machines_json(&machines);

    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("agent-plan")
        .arg("--machines")
        .arg(&machines)
        .arg("--count")
        .arg("1000")
        .output()
        .expect("spawn agent-plan");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("secret-token-xyz"),
        "token leaked: {stdout}"
    );

    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["requested"], 1000);
    assert_eq!(report["total_capacity"], 1000);
    assert_eq!(report["total_allocated"], 1000);
    assert_eq!(report["available"], 0);
    let machines = report["machines"].as_array().unwrap();
    assert_eq!(machines.len(), 3);
    let count: usize = machines
        .iter()
        .map(|machine| machine["count"].as_u64().unwrap() as usize)
        .sum();
    assert_eq!(count, 1000);
    for machine in machines {
        assert!(machine["count"].as_u64().unwrap() <= machine["max_agents"].as_u64().unwrap());
        assert!(
            machine["endpoint"]
                .as_str()
                .unwrap()
                .starts_with("http://127.0.0.1:")
        );
    }
}

#[test]
fn over_capacity_fails_without_partial_plan() {
    let dir = temp_dir("overflow");
    let machines = dir.join("machines.json");
    machines_json(&machines);

    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("agent-plan")
        .arg("--machines")
        .arg(&machines)
        .arg("--count")
        .arg("1001")
        .output()
        .expect("spawn agent-plan");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("requested 1001 agents"), "stderr: {stderr}");
    assert!(stderr.contains("only 1000 capacity"), "stderr: {stderr}");
    assert!(output.stdout.is_empty(), "must not print a partial plan");
}

#[test]
fn zero_count_is_rejected() {
    let dir = temp_dir("zero");
    let machines = dir.join("machines.json");
    machines_json(&machines);

    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("agent-plan")
        .arg("--machines")
        .arg(&machines)
        .arg("--count")
        .arg("0")
        .output()
        .expect("spawn agent-plan");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("must be positive"));
}
