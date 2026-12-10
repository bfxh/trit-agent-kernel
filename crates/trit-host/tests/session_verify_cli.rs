//! `trit-host session-callback-verify` 的进程级回归：ok → child 增长后 stale。

mod cli_support;
use cli_support::done_session;
use cli_support::run_json_at_root as run;
use cli_support::session_dir as temp_dir;
use std::fs;

use trit_host::{SessionEvent, SessionLog};

#[test]
fn applied_record_is_ok_then_child_growth_is_stale() {
    let dir = temp_dir("verify");
    done_session(&dir.join("parent.jsonl"), "parent");
    let child = dir.join("child.jsonl");
    done_session(&child, "child work");
    let mut meta_path = child.as_os_str().to_os_string();
    meta_path.push(".meta");
    fs::write(meta_path, r#"{"id":"child","parent":"parent"}"#).unwrap();

    let applied = run(&dir, "session-callback", &["--apply"]);
    assert_eq!(applied["items"][0]["written"], true);

    let ok = run(&dir, "session-callback-verify", &[]);
    assert_eq!(ok["checks"][0]["verdict"], "ok");

    let mut log = SessionLog::open(&child).unwrap();
    log.append(SessionEvent::PrefixChanged {
        step: 1,
        reasons: Vec::new(),
        rebasis: false,
    })
    .unwrap();

    let stale = run(&dir, "session-callback-verify", &[]);
    assert_eq!(stale["checks"][0]["verdict"], "stale");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn missing_delegation_is_reported() {
    let dir = temp_dir("missing");
    done_session(&dir.join("parent.jsonl"), "parent");
    let child = dir.join("child.jsonl");
    done_session(&child, "child");
    let mut meta_path = child.as_os_str().to_os_string();
    meta_path.push(".meta");
    fs::write(meta_path, r#"{"id":"child","parent":"parent"}"#).unwrap();

    let report = run(&dir, "session-callback-verify", &[]);
    assert_eq!(report["checks"][0]["verdict"], "missing_delegation");
    let _ = fs::remove_dir_all(dir);
}
