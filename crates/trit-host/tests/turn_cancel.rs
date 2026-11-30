//! `AgentHost` 回合取消的检查点：预取消、模型返回后取消、工具执行中取消、
//! 观察者事件、以及“取消令牌只影响已取消的回合”。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use trit_host::{
    AgentError, AgentHost, Model, Proposal, SessionEvent, SessionObserver, ToolExecutor,
    ToolOutcome, ToolRequest, TurnContext,
};
use trit_orch::{CancelToken, TaskBrief};
use trit_reasonix::{ClaimRequest, CriterionKind, CriterionRequest, HostUsage, TurnSpec};

fn turn() -> TurnSpec {
    TurnSpec {
        task: "cancel-turn".into(),
        objective: "check cancel".into(),
        constraints: vec![],
        stop_when: vec![],
        min_assertions: 1,
        max_tokens: 1_000,
    }
}

fn verification_tool(call_id: &str) -> ToolRequest {
    ToolRequest::verification(call_id, "cargo test")
}

fn verified_proposal(call_id: &str) -> Proposal {
    Proposal {
        tool_calls: vec![verification_tool(call_id)],
        completion: Some(ClaimRequest {
            criteria: vec![CriterionRequest {
                id: "c1".into(),
                kind: CriterionKind::Verification {
                    command: "cargo test".into(),
                    call_id: None,
                },
            }],
        }),
        usage: HostUsage::default(),
        ..Proposal::default()
    }
}

fn tool_only_proposal(call_id: &str) -> Proposal {
    Proposal {
        tool_calls: vec![verification_tool(call_id)],
        completion: None,
        usage: HostUsage::default(),
        ..Proposal::default()
    }
}

fn passed_outcome(call_id: &str) -> ToolOutcome {
    ToolOutcome {
        call_id: call_id.into(),
        tool: "bash".into(),
        command: Some("cargo test".into()),
        passed: true,
        exit_code: Some(0),
        assertions: 1,
        written_paths: vec![],
        in_doubt: false,
        output: String::new(),
    }
}

struct CountingModel {
    calls: Arc<AtomicUsize>,
    cancel_on_call: Option<CancelToken>,
    proposals: Vec<Proposal>,
}

impl Model for CountingModel {
    fn proposal(
        &mut self,
        _brief: &TaskBrief,
        _context: &TurnContext,
    ) -> Result<Proposal, AgentError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(token) = &self.cancel_on_call {
            token.cancel();
        }
        if self.proposals.is_empty() {
            return Err(AgentError::ModelExhausted);
        }
        Ok(self.proposals.remove(0))
    }
}

struct CountingTools {
    calls: Arc<AtomicUsize>,
    cancel_on_call: Option<CancelToken>,
}

impl ToolExecutor for CountingTools {
    fn execute(&mut self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(token) = &self.cancel_on_call {
            token.cancel();
        }
        Ok(passed_outcome(&request.call_id))
    }
}

fn counters() -> (Arc<AtomicUsize>, Arc<AtomicUsize>) {
    (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)))
}

#[test]
fn pre_cancelled_turn_stops_before_the_model() {
    let token = CancelToken::new();
    token.cancel();
    let (model_calls, tool_calls) = counters();
    let model = CountingModel {
        calls: Arc::clone(&model_calls),
        cancel_on_call: None,
        proposals: vec![verified_proposal("call-1")],
    };
    let tools = CountingTools {
        calls: Arc::clone(&tool_calls),
        cancel_on_call: None,
    };
    let mut host = AgentHost::new(model, tools).with_cancel(Some(token));

    let outcome = host.run_turn(&turn());

    assert!(matches!(outcome, Err(AgentError::Cancelled)), "{outcome:?}");
    assert_eq!(model_calls.load(Ordering::SeqCst), 0, "预取消不得调用模型");
    assert_eq!(tool_calls.load(Ordering::SeqCst), 0, "预取消不得调用工具");
}

#[test]
fn cancel_from_the_model_skips_all_tools() {
    let token = CancelToken::new();
    let (model_calls, tool_calls) = counters();
    let model = CountingModel {
        calls: Arc::clone(&model_calls),
        cancel_on_call: Some(token.clone()),
        proposals: vec![verified_proposal("call-1")],
    };
    let tools = CountingTools {
        calls: Arc::clone(&tool_calls),
        cancel_on_call: None,
    };
    let mut host = AgentHost::new(model, tools).with_cancel(Some(token));

    let outcome = host.run_turn(&turn());

    assert!(matches!(outcome, Err(AgentError::Cancelled)), "{outcome:?}");
    assert_eq!(model_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        tool_calls.load(Ordering::SeqCst),
        0,
        "模型返回后取消必须拦住工具"
    );
}

#[test]
fn cancel_from_a_tool_stops_the_next_step() {
    let token = CancelToken::new();
    let (model_calls, tool_calls) = counters();
    let model = CountingModel {
        calls: Arc::clone(&model_calls),
        cancel_on_call: None,
        proposals: vec![tool_only_proposal("call-1"), verified_proposal("call-2")],
    };
    let tools = CountingTools {
        calls: Arc::clone(&tool_calls),
        cancel_on_call: Some(token.clone()),
    };
    let mut host = AgentHost::new(model, tools).with_cancel(Some(token));

    let outcome = host.run_turn(&turn());

    assert!(matches!(outcome, Err(AgentError::Cancelled)), "{outcome:?}");
    assert_eq!(tool_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        model_calls.load(Ordering::SeqCst),
        1,
        "下一步开始前应命中取消，不再调用模型"
    );
}

#[test]
fn observer_receives_a_turn_cancelled_event() {
    let token = CancelToken::new();
    token.cancel();
    let (model_calls, tool_calls) = counters();
    let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    let observer: SessionObserver = Arc::new(move |event: &SessionEvent| {
        sink.lock().unwrap().push(format!("{event:?}"));
    });
    let model = CountingModel {
        calls: Arc::clone(&model_calls),
        cancel_on_call: None,
        proposals: vec![verified_proposal("call-1")],
    };
    let tools = CountingTools {
        calls: Arc::clone(&tool_calls),
        cancel_on_call: None,
    };
    let mut host = AgentHost::new(model, tools)
        .with_cancel(Some(token))
        .with_observer(Some(observer));

    assert!(matches!(host.run_turn(&turn()), Err(AgentError::Cancelled)));

    let recorded = events.lock().unwrap();
    assert!(
        recorded.iter().any(|event| event.contains("TurnCancelled")),
        "{recorded:?}"
    );
    assert!(
        recorded
            .iter()
            .any(|event| event.contains("TurnCancelled") && event.contains("step: 0")),
        "取消事件应带上命中的步骤：{recorded:?}"
    );
}

#[test]
fn uncancelled_token_does_not_change_the_round() {
    let token = CancelToken::new();
    let (model_calls, tool_calls) = counters();
    let model = CountingModel {
        calls: Arc::clone(&model_calls),
        cancel_on_call: None,
        proposals: vec![verified_proposal("call-1")],
    };
    let tools = CountingTools {
        calls: Arc::clone(&tool_calls),
        cancel_on_call: None,
    };
    let mut host = AgentHost::new(model, tools).with_cancel(Some(token.clone()));

    let outcome = host.run_turn(&turn()).unwrap();

    assert_eq!(outcome.steps, 1);
    assert!(outcome.judgment.is_complete());
    assert_eq!(model_calls.load(Ordering::SeqCst), 1);
    assert_eq!(tool_calls.load(Ordering::SeqCst), 1);
    assert!(!token.is_cancelled());
}

#[test]
fn a_cancelled_token_applies_to_every_later_turn() {
    let token = CancelToken::new();
    token.cancel();
    let (model_calls, tool_calls) = counters();
    let model = CountingModel {
        calls: Arc::clone(&model_calls),
        cancel_on_call: None,
        proposals: vec![verified_proposal("call-1"), verified_proposal("call-2")],
    };
    let tools = CountingTools {
        calls: Arc::clone(&tool_calls),
        cancel_on_call: None,
    };
    let mut host = AgentHost::new(model, tools).with_cancel(Some(token));

    assert!(matches!(host.run_turn(&turn()), Err(AgentError::Cancelled)));
    assert!(matches!(host.run_turn(&turn()), Err(AgentError::Cancelled)));
    assert_eq!(model_calls.load(Ordering::SeqCst), 0);
    assert_eq!(tool_calls.load(Ordering::SeqCst), 0);
}
