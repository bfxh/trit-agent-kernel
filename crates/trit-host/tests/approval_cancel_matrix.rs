//! `ChannelApprover` 在“取消”接入后的行为矩阵：取消优先、终止态、与超时的
//! 先后关系、以及正常应答不受影响。

use std::time::{Duration, Instant};

use trit_host::permissions::{ChannelApprover, PermissionApprover};
use trit_host::{AgentError, ToolRequest};
use trit_orch::CancelToken;

fn write_request(call_id: &str) -> ToolRequest {
    ToolRequest::write(call_id, "write_file", "out.txt", "x")
}

#[test]
fn cancel_before_approve_short_circuits_without_sending() {
    let token = CancelToken::new();
    token.cancel();
    let (approver, host) = ChannelApprover::new();
    let mut approver = approver.with_cancel(token);

    let started = Instant::now();
    let outcome = approver.approve(&write_request("before-1"));

    assert!(matches!(outcome, Err(AgentError::Cancelled)), "{outcome:?}");
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "已取消的令牌不得再进入等待"
    );
    assert!(
        host.try_next_request().is_none(),
        "取消后不应把请求投给宿主"
    );
}

#[test]
fn cancel_while_waiting_wakes_the_caller() {
    let token = CancelToken::new();
    let (approver, host) = ChannelApprover::new();
    let mut approver = approver.with_cancel(token.clone());
    let driver = std::thread::spawn(move || {
        let pending = host.next_request().expect("approval request");
        assert_eq!(pending.call_id, "wait-1");
        token.cancel();
        host.answer(pending.request_id, true)
    });

    let started = Instant::now();
    let outcome = approver.approve(&write_request("wait-1"));

    assert!(matches!(outcome, Err(AgentError::Cancelled)), "{outcome:?}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "取消必须打断等待，而不是等宿主回执"
    );
    assert!(driver.join().unwrap());
}

#[test]
fn poisoned_approver_stops_sending_requests() {
    let token = CancelToken::new();
    token.cancel();
    let (approver, host) = ChannelApprover::new();
    let mut approver = approver.with_cancel(token);

    assert!(matches!(
        approver.approve(&write_request("poison-1")),
        Err(AgentError::Cancelled)
    ));

    let started = Instant::now();
    for index in 0..3 {
        let outcome = approver.approve(&write_request(&format!("poison-{}", index + 2)));
        assert!(matches!(outcome, Err(AgentError::Cancelled)), "{outcome:?}");
    }
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "终止态必须立即返回"
    );
    assert!(
        host.try_next_request().is_none(),
        "终止态不得再投递审批请求"
    );
}

#[test]
fn timeout_wins_when_cancel_arrives_late() {
    let token = CancelToken::new();
    let (approver, _host) = ChannelApprover::new();
    let mut approver = approver
        .with_timeout(Duration::from_millis(100), false)
        .with_cancel(token);

    let started = Instant::now();
    let outcome = approver.approve(&write_request("timeout-1"));

    assert!(matches!(outcome, Ok(false)), "{outcome:?}");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "无应答时应按超时收口"
    );
}

#[test]
fn allow_answer_still_works_when_cancel_is_not_triggered() {
    let token = CancelToken::new();
    let (approver, host) = ChannelApprover::new();
    let mut approver = approver.with_cancel(token);
    let driver = std::thread::spawn(move || {
        let pending = host.next_request().expect("approval request");
        assert_eq!(pending.call_id, "allow-1");
        host.answer(pending.request_id, true)
    });

    let outcome = approver.approve(&write_request("allow-1"));

    assert!(matches!(outcome, Ok(true)), "{outcome:?}");
    assert!(driver.join().unwrap());
}

#[test]
fn deny_answer_still_works_when_cancel_is_not_triggered() {
    let token = CancelToken::new();
    let (approver, host) = ChannelApprover::new();
    let mut approver = approver.with_cancel(token);
    let driver = std::thread::spawn(move || {
        let pending = host.next_request().expect("approval request");
        assert_eq!(pending.call_id, "deny-1");
        host.answer(pending.request_id, false)
    });

    let outcome = approver.approve(&write_request("deny-1"));

    assert!(matches!(outcome, Ok(false)), "{outcome:?}");
    assert!(driver.join().unwrap());
}

#[test]
fn cancel_after_a_clean_allow_poisons_only_later_calls() {
    let token = CancelToken::new();
    let (approver, host) = ChannelApprover::new();
    let mut approver = approver.with_cancel(token.clone());
    let driver = std::thread::spawn(move || {
        let pending = host.next_request().expect("approval request");
        assert!(host.answer(pending.request_id, true));
        pending.call_id
    });

    let first = approver.approve(&write_request("seq-1"));
    assert!(matches!(first, Ok(true)), "{first:?}");
    assert_eq!(driver.join().unwrap(), "seq-1");

    token.cancel();
    let second = approver.approve(&write_request("seq-2"));
    assert!(matches!(second, Err(AgentError::Cancelled)), "{second:?}");
}
