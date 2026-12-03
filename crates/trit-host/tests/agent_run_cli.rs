//! `agent-run` 的进程级回归：dry-run 展开任务，`--apply` 真正发一帧到远端。

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(tag: &str) -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "trit-agent-run-{tag}-{}-{}",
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

fn write_machines(path: &PathBuf, bind: &str) {
    write_machines_with_capacity(path, bind, 10);
}

fn write_machines_with_capacity(path: &PathBuf, bind: &str, max_agents: usize) {
    let machines = serde_json::json!([{
        "machine_id": 1,
        "kernel_epoch": 5,
        "endpoint": {"url": format!("http://{bind}/run")},
        "max_agents": max_agents
    }]);
    std::fs::write(path, machines.to_string()).unwrap();
}

fn write_two_machines(path: &PathBuf) {
    let machines = serde_json::json!([
        {
            "machine_id": 1,
            "kernel_epoch": 5,
            "endpoint": {"url": "http://127.0.0.1:1/run"},
            "max_agents": 2
        },
        {
            "machine_id": 2,
            "kernel_epoch": 5,
            "endpoint": {"url": "http://127.0.0.1:2/run"},
            "max_agents": 2
        }
    ]);
    std::fs::write(path, machines.to_string()).unwrap();
}

#[test]
fn dry_run_interleaves_machines_instead_of_filling_the_first_one() {
    let dir = temp_dir("interleave");
    let machines = dir.join("machines.json");
    write_two_machines(&machines);
    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("agent-run")
        .arg("--machines")
        .arg(&machines)
        .arg("--count")
        .arg("4")
        .output()
        .expect("spawn agent-run");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).unwrap();
    let tasks = report["tasks"].as_array().unwrap();
    let machine_ids: Vec<u64> = tasks
        .iter()
        .map(|task| task["machine_id"].as_u64().unwrap())
        .collect();
    assert_eq!(machine_ids, vec![1, 2, 1, 2]);
}

#[test]
fn dry_run_expands_tasks_without_contacting_machines() {
    let dir = temp_dir("dry");
    let machines = dir.join("machines.json");
    write_machines(&machines, "127.0.0.1:1");
    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("agent-run")
        .arg("--machines")
        .arg(&machines)
        .arg("--count")
        .arg("3")
        .arg("--task")
        .arg("worker")
        .output()
        .expect("spawn agent-run");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).unwrap();
    assert_eq!(report["dry_run"], true);
    assert_eq!(report["requested"], 3);
    let tasks = report["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 3);
    assert_eq!(tasks[0]["task"], "worker-0001");
    assert_eq!(tasks[2]["task"], "worker-0003");
    assert_eq!(tasks[0]["agent_id"], "0001000500000001");
    assert_eq!(tasks[1]["agent_id"], "0001000500000002");
    assert_eq!(tasks[0]["parent_id"], serde_json::Value::Null);
    assert_eq!(tasks[0]["depth"], 1);
    assert_eq!(tasks[0]["tier"], "strong");
}

#[test]
fn apply_sends_one_real_subagent_frame() {
    let dir = temp_dir("apply");
    let machines = dir.join("machines.json");
    let mut server = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("remote-echo")
        .arg("--bind")
        .arg("127.0.0.1:0")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn remote-echo");
    let stdout = server.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let value: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    let bind = value["bind"].as_str().unwrap().to_string();
    write_machines(&machines, &bind);

    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("agent-run")
        .arg("--machines")
        .arg(&machines)
        .arg("--count")
        .arg("1")
        .arg("--task")
        .arg("worker")
        .arg("--epoch")
        .arg("5")
        .arg("--goal")
        .arg("ship")
        .arg("--workers")
        .arg("1")
        .arg("--apply")
        .output()
        .expect("spawn agent-run");
    let _ = server.kill();
    let _ = server.wait();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).unwrap();
    assert_eq!(report["dry_run"], false);
    assert_eq!(report["requested"], 1);
    assert_eq!(report["completed"], 1);
    assert_eq!(report["failed"], 0);
    let quotas = report["quotas"].as_array().unwrap();
    assert_eq!(quotas.len(), 1);
    assert_eq!(quotas[0]["max_active"], 65536);
    let results = report["results"].as_array().unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["task"], "worker-0001");
    assert_eq!(results[0]["machine_id"], 1);
    assert_eq!(results[0]["completed"], true);
}

#[test]
fn apply_verify_reads_remote_agent_tree() {
    let dir = temp_dir("verify");
    let machines = dir.join("machines.json");
    let mut server = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("remote-echo")
        .arg("--bind")
        .arg("127.0.0.1:0")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn remote-echo");
    let stdout = server.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let value: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    let bind = value["bind"].as_str().unwrap().to_string();
    write_machines(&machines, &bind);

    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("agent-run")
        .arg("--machines")
        .arg(&machines)
        .arg("--count")
        .arg("2")
        .arg("--task")
        .arg("verify")
        .arg("--epoch")
        .arg("5")
        .arg("--workers")
        .arg("2")
        .arg("--apply")
        .arg("--verify")
        .output()
        .expect("spawn agent-run");
    let _ = server.kill();
    let _ = server.wait();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).unwrap();
    assert_eq!(report["completed"], 2);
    assert_eq!(report["verified_agents"], 2);
}

#[test]
fn agent_list_reads_one_filtered_page() {
    let dir = temp_dir("list");
    let machines = dir.join("machines.json");
    let mut server = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("remote-echo")
        .arg("--bind")
        .arg("127.0.0.1:0")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn remote-echo");
    let stdout = server.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let value: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    let bind = value["bind"].as_str().unwrap().to_string();
    write_machines(&machines, &bind);

    let run = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("agent-run")
        .arg("--machines")
        .arg(&machines)
        .arg("--count")
        .arg("2")
        .arg("--task")
        .arg("list")
        .arg("--epoch")
        .arg("5")
        .arg("--workers")
        .arg("2")
        .arg("--apply")
        .output()
        .expect("spawn agent-run");
    assert!(
        run.status.success(),
        "agent-run stderr: {}",
        String::from_utf8_lossy(&run.stderr)
    );

    let list = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("agent-list")
        .arg("--endpoint")
        .arg(format!("http://{bind}/run"))
        .arg("--offset")
        .arg("1")
        .arg("--limit")
        .arg("1")
        .arg("--state")
        .arg("completed")
        .output()
        .expect("spawn agent-list");
    let _ = server.kill();
    let _ = server.wait();
    assert!(
        list.status.success(),
        "agent-list stderr: {}",
        String::from_utf8_lossy(&list.stderr)
    );
    let page: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&list.stdout)).unwrap();
    assert_eq!(page["total"], 2);
    assert_eq!(page["offset"], 1);
    assert_eq!(page["limit"], 1);
    let records = page["records"].as_array().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["agent_id"], "0001000500000002");
    assert_eq!(records[0]["state"], "completed");
    assert_eq!(records[0]["task"], "list-0002");
}

#[test]
fn repeated_apply_batches_advance_agent_ids_and_register_all() {
    let dir = temp_dir("repeat");
    let machines = dir.join("machines.json");
    let mut server = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("remote-echo")
        .arg("--bind")
        .arg("127.0.0.1:0")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn remote-echo");
    let stdout = server.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let value: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    let bind = value["bind"].as_str().unwrap().to_string();
    write_machines_with_capacity(&machines, &bind, 10);

    for expected in [
        ["0001000500000001", "0001000500000002"],
        ["0001000500000003", "0001000500000004"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
            .arg("agent-run")
            .arg("--machines")
            .arg(&machines)
            .arg("--count")
            .arg("2")
            .arg("--task")
            .arg("worker")
            .arg("--epoch")
            .arg("5")
            .arg("--workers")
            .arg("2")
            .arg("--apply")
            .arg("--verify")
            .output()
            .expect("spawn agent-run");
        assert!(
            output.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: serde_json::Value =
            serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).unwrap();
        assert_eq!(report["completed"], 2);
        assert_eq!(report["verified_agents"], 2);
        let results = report["results"].as_array().unwrap();
        let ids: Vec<&str> = results
            .iter()
            .map(|result| result["agent_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, expected);
    }

    let endpoint = trit_orch::RemoteEndpoint {
        url: format!("http://{bind}/run"),
        auth_token: None,
        timeout_secs: 30,
    };
    let snapshot = trit_host::fetch_remote_agent_snapshot(&endpoint).unwrap();
    let _ = server.kill();
    let _ = server.wait();
    assert_eq!(snapshot.len(), 4);
    assert!(
        snapshot
            .iter()
            .all(|record| record.state == trit_host::RemoteAgentState::Completed)
    );
}

#[test]
fn apply_rejects_batch_before_dispatch_when_remote_quota_is_smaller() {
    let dir = temp_dir("quota");
    let machines = dir.join("machines.json");
    let mut server = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("remote-echo")
        .arg("--bind")
        .arg("127.0.0.1:0")
        .arg("--max-agents")
        .arg("1")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn remote-echo");
    let stdout = server.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let value: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    let bind = value["bind"].as_str().unwrap().to_string();
    // 计划层容量 2，但服务端实际只允许 1 个并发 agent。
    write_machines_with_capacity(&machines, &bind, 2);

    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("agent-run")
        .arg("--machines")
        .arg(&machines)
        .arg("--count")
        .arg("2")
        .arg("--apply")
        .output()
        .expect("spawn agent-run");
    let _ = server.kill();
    let _ = server.wait();
    assert!(!output.status.success(), "quota mismatch must fail closed");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("exceeds remote quota"),
        "expected quota error, got: {stderr}"
    );
    assert!(
        output.stdout.is_empty(),
        "no partial report should be printed on quota failure"
    );
}

#[test]
fn agent_sync_merges_identity_and_quota_from_two_machines() {
    let dir = temp_dir("sync");
    let machines = dir.join("machines.json");
    let out = dir.join("global.json");
    let mut server_one = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("remote-echo")
        .arg("--bind")
        .arg("127.0.0.1:0")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn first remote-echo");
    let mut server_two = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("remote-echo")
        .arg("--bind")
        .arg("127.0.0.1:0")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn second remote-echo");
    let bind_one = read_bind(&mut server_one);
    let bind_two = read_bind(&mut server_two);
    let fleet = serde_json::json!([
        {
            "machine_id": 1,
            "kernel_epoch": 5,
            "endpoint": {"url": format!("http://{bind_one}/run")},
            "max_agents": 10
        },
        {
            "machine_id": 2,
            "kernel_epoch": 5,
            "endpoint": {"url": format!("http://{bind_two}/run")},
            "max_agents": 10
        }
    ]);
    std::fs::write(&machines, fleet.to_string()).unwrap();

    let run = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("agent-run")
        .arg("--machines")
        .arg(&machines)
        .arg("--count")
        .arg("4")
        .arg("--task")
        .arg("sync")
        .arg("--epoch")
        .arg("5")
        .arg("--workers")
        .arg("2")
        .arg("--apply")
        .output()
        .expect("spawn agent-run");
    assert!(
        run.status.success(),
        "agent-run stderr: {}",
        String::from_utf8_lossy(&run.stderr)
    );

    let sync = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("agent-sync")
        .arg("--machines")
        .arg(&machines)
        .arg("--out")
        .arg(&out)
        .output()
        .expect("spawn agent-sync");
    let _ = server_one.kill();
    let _ = server_two.kill();
    let _ = server_one.wait();
    let _ = server_two.wait();
    assert!(
        sync.status.success(),
        "agent-sync stderr: {}",
        String::from_utf8_lossy(&sync.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    assert_eq!(report["schema"], "trit.agent-sync.v1");
    assert_eq!(report["total"], 4);
    assert_eq!(report["active"], 0);
    assert_eq!(report["machines"].as_array().unwrap().len(), 2);
    for machine in report["machines"].as_array().unwrap() {
        assert_eq!(machine["ok"], true);
        assert_eq!(machine["record_count"], 2);
        assert_eq!(machine["quota"]["max_active"], 65536);
    }
    let records = report["records"].as_array().unwrap();
    assert_eq!(records.len(), 4);
    assert_eq!(records[0]["record"]["agent_id"], "0001000500000001");
    assert_eq!(records[1]["record"]["agent_id"], "0001000500000002");
    assert_eq!(records[2]["record"]["agent_id"], "0002000500000001");
    assert_eq!(records[3]["record"]["agent_id"], "0002000500000002");
}

fn read_bind(server: &mut std::process::Child) -> String {
    let stdout = server.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let value: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    value["bind"].as_str().unwrap().to_string()
}

#[test]
fn apply_results_dir_pulls_workspace_artifacts() {
    let dir = temp_dir("results-artifacts");
    let root = dir.join("remote-root");
    let scripts = dir.join("scripts");
    let machines = dir.join("machines.json");
    let results = dir.join("results");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&scripts).unwrap();
    let script = scripts.join("write.json");
    let proposals = serde_json::json!([{
        "tool_calls": [{
            "call_id": "w1",
            "tool": "write_file",
            "read_only": false,
            "paths": ["notes.txt"],
            "content": "workspace payload"
        }],
        "completion": {
            "criteria": [{
                "id": "c1",
                "kind": {
                    "kind": "diff",
                    "paths": ["notes.txt"],
                    "evidence": [{"path": "notes.txt", "locator": "L1"}],
                },
            }],
        },
        "usage": {
            "prompt_tokens": 10,
            "completion_tokens": 2,
            "cache_hit_tokens": 8,
            "cache_miss_tokens": 2,
            "estimated": false
        }
    }]);
    std::fs::write(&script, proposals.to_string()).unwrap();

    let mut server = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("remote-exec")
        .arg("--bind")
        .arg("127.0.0.1:0")
        .arg("--workspace-root")
        .arg(&root)
        .arg("--script")
        .arg(&script)
        .arg("--exec-timeout-secs")
        .arg("10")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn remote-exec");
    let bind = read_bind(&mut server);
    write_machines(&machines, &bind);

    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("agent-run")
        .arg("--machines")
        .arg(&machines)
        .arg("--count")
        .arg("1")
        .arg("--task")
        .arg("artifact")
        .arg("--epoch")
        .arg("5")
        .arg("--access")
        .arg("read-write")
        .arg("--write-root")
        .arg("notes.txt")
        .arg("--apply")
        .arg("--results-dir")
        .arg(&results)
        .output()
        .expect("spawn agent-run");
    let _ = server.kill();
    let _ = server.wait();
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).unwrap();
    assert_eq!(report["artifact_errors"], 0);
    let result = &report["results"][0];
    assert_eq!(result["artifact_files"], 1);
    assert_eq!(result["artifact_bytes"], 17);
    assert_eq!(result["artifact_downloaded_bytes"], 17);
    assert_eq!(result["artifact_reused"], false);
    assert_eq!(result["artifact_path"], "workspace");
    let agent_id = result["agent_id"].as_str().unwrap();
    let agent_dir = results.join(agent_id);
    assert_eq!(
        std::fs::read_to_string(agent_dir.join("workspace").join("notes.txt")).unwrap(),
        "workspace payload"
    );
    let persisted: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(agent_dir.join("result.json")).unwrap())
            .unwrap();
    assert_eq!(persisted["artifact_files"], 1);
    assert_eq!(persisted["artifact_bytes"], 17);
    assert_eq!(persisted["artifact_downloaded_bytes"], 17);
    assert_eq!(persisted["artifact_reused"], false);
}

#[test]
fn apply_results_dir_uses_shared_workspace_directory() {
    let dir = temp_dir("shared-artifacts");
    let root = dir.join("remote-root");
    let scripts = dir.join("scripts");
    let machines = dir.join("machines.json");
    let results = dir.join("results");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&scripts).unwrap();
    let script = scripts.join("write.json");
    let proposals = serde_json::json!([{
        "tool_calls": [{
            "call_id": "w1",
            "tool": "write_file",
            "read_only": false,
            "paths": ["notes.txt"],
            "content": "workspace payload"
        }],
        "completion": {
            "criteria": [{
                "id": "c1",
                "kind": {
                    "kind": "diff",
                    "paths": ["notes.txt"],
                    "evidence": [{"path": "notes.txt", "locator": "L1"}],
                },
            }],
        },
        "usage": {
            "prompt_tokens": 10,
            "completion_tokens": 2,
            "cache_hit_tokens": 8,
            "cache_miss_tokens": 2,
            "estimated": false
        }
    }]);
    std::fs::write(&script, proposals.to_string()).unwrap();

    let mut server = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("remote-exec")
        .arg("--bind")
        .arg("127.0.0.1:0")
        .arg("--workspace")
        .arg(&root)
        .arg("--script")
        .arg(&script)
        .arg("--exec-timeout-secs")
        .arg("10")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn remote-exec");
    let bind = read_bind(&mut server);
    write_machines(&machines, &bind);

    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("agent-run")
        .arg("--machines")
        .arg(&machines)
        .arg("--count")
        .arg("1")
        .arg("--task")
        .arg("shared")
        .arg("--epoch")
        .arg("5")
        .arg("--access")
        .arg("read-write")
        .arg("--write-root")
        .arg("notes.txt")
        .arg("--apply")
        .arg("--results-dir")
        .arg(&results)
        .output()
        .expect("spawn agent-run");
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).unwrap();
    assert_eq!(report["artifact_errors"], 0);
    let result = &report["results"][0];
    assert_eq!(result["artifact_shared"], true);
    assert_eq!(result["artifact_path"], "../_shared/m0001/workspace");
    assert_eq!(result["artifact_downloaded_bytes"], 17);
    let agent_id = result["agent_id"].as_str().unwrap();
    let agent_dir = results.join(agent_id);
    assert!(!agent_dir.join("workspace").exists());
    assert_eq!(
        std::fs::read_to_string(results.join("_shared/m0001/workspace/notes.txt")).unwrap(),
        "workspace payload"
    );

    let artifacts = dir.join("artifacts");
    let mut pull = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("agent-artifacts")
        .arg("--endpoint")
        .arg(format!("http://{bind}/run"))
        .arg("--agent-id")
        .arg(agent_id)
        .arg("--out")
        .arg(&artifacts)
        .arg("--workers")
        .arg("2")
        .output()
        .expect("spawn agent-artifacts");
    assert!(
        pull.status.success(),
        "agent-artifacts stderr: {}",
        String::from_utf8_lossy(&pull.stderr)
    );
    let pull_report: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&pull.stdout)).unwrap();
    assert_eq!(pull_report["shared"], true);
    assert_eq!(pull_report["downloaded_bytes"], 17);
    assert_eq!(pull_report["reused"], false);
    assert_eq!(
        std::fs::read_to_string(artifacts.join("_shared/m0001/workspace/notes.txt")).unwrap(),
        "workspace payload"
    );

    pull = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("agent-artifacts")
        .arg("--endpoint")
        .arg(format!("http://{bind}/run"))
        .arg("--agent-id")
        .arg(agent_id)
        .arg("--out")
        .arg(&artifacts)
        .output()
        .expect("spawn agent-artifacts again");
    assert!(
        pull.status.success(),
        "agent-artifacts stderr: {}",
        String::from_utf8_lossy(&pull.stderr)
    );
    let pull_report: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&pull.stdout)).unwrap();
    assert_eq!(pull_report["downloaded_bytes"], 0);
    assert_eq!(pull_report["reused"], true);
    let _ = server.kill();
    let _ = server.wait();
}

#[test]
fn apply_results_dir_writes_result_and_content() {
    let dir = temp_dir("results");
    let machines = dir.join("machines.json");
    let results = dir.join("results");
    let mut server = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("remote-echo")
        .arg("--bind")
        .arg("127.0.0.1:0")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn remote-echo");
    let bind = read_bind(&mut server);
    write_machines(&machines, &bind);

    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("agent-run")
        .arg("--machines")
        .arg(&machines)
        .arg("--count")
        .arg("1")
        .arg("--task")
        .arg("persisted")
        .arg("--epoch")
        .arg("5")
        .arg("--apply")
        .arg("--results-dir")
        .arg(&results)
        .output()
        .expect("spawn agent-run");
    let _ = server.kill();
    let _ = server.wait();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).unwrap();
    assert_eq!(report["persist_errors"], 0);
    // remote-echo 没有工作区，stderr 端点回 404；这不是错误，只是没有日志可拉。
    assert_eq!(report["stderr_errors"], 0);
    // 工作区 manifest 同样 404：没有产物可拉，不是下载失败。
    assert_eq!(report["artifact_errors"], 0);
    assert_eq!(
        report["artifact_max_bytes"],
        trit_host::DEFAULT_ARTIFACT_DOWNLOAD_BYTES
    );
    let agent_id = report["results"][0]["agent_id"].as_str().unwrap();
    let agent_dir = results.join(agent_id);
    let content = std::fs::read(agent_dir.join("content.bin")).unwrap();
    assert_eq!(content, b"remote echo persisted-0001@5");
    let result: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(agent_dir.join("result.json")).unwrap())
            .unwrap();
    assert_eq!(result["schema"], "trit.agent-result.v1");
    assert_eq!(result["task"], "persisted-0001");
    assert_eq!(result["agent_id"], agent_id);
    assert_eq!(result["content_bytes"], 28);
}
