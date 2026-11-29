//! 干活模型的工具回合执行器：把 [`Session`] 包装成 [`ToolTurnRunner`]。
//!
//! 交互模型不执行工具；需要工具时由这里跑一轮 `Session::run_turn`，
//! 只把「事实」交回去（文本、步数、是否完成、工具调用数），由
//! `SupervisorChatDriver` 交给交互模型解释。

use std::sync::Mutex;

use trit_reasonix::TurnSpec;

use crate::session::Session;
use crate::session_chat::{ToolTurnReport, ToolTurnRunner};
use crate::{Model, ToolExecutor, TurnOutcome};

/// 基于 `Session` 的工具回合执行器。
///
/// `M` / `T` 由宿主注入（真实场景是 `ProviderModel<OpenAiProvider>` 与
/// `LocalTools`）；本模块不构造它们，避免把模型与工作区策略绑死。
pub struct SessionToolTurnRunner<M, T> {
    session: Mutex<Session<M, T>>,
    max_tokens: u64,
}

impl<M, T> SessionToolTurnRunner<M, T> {
    pub fn new(session: Session<M, T>) -> Self {
        Self {
            session: Mutex::new(session),
            max_tokens: 2048,
        }
    }

    pub fn with_max_tokens(mut self, max_tokens: u64) -> Self {
        self.max_tokens = max_tokens.max(1);
        self
    }
}

/// 把一轮结果压成事实摘要。
pub fn report_from_outcome(outcome: &TurnOutcome) -> ToolTurnReport {
    ToolTurnReport {
        text: outcome.text.clone().unwrap_or_default(),
        steps: outcome.steps,
        completed: outcome.judgment.is_complete(),
        tool_calls: outcome.receipts.len(),
    }
}

impl<M, T> ToolTurnRunner for SessionToolTurnRunner<M, T>
where
    M: Model + Send + 'static,
    T: ToolExecutor + Send + 'static,
{
    fn run_turn(&self, objective: &str) -> Result<ToolTurnReport, String> {
        let turn = TurnSpec {
            task: "chat-tool-turn".to_string(),
            objective: objective.to_string(),
            constraints: Vec::new(),
            stop_when: Vec::new(),
            min_assertions: 1,
            max_tokens: self.max_tokens,
        };
        let mut session = self
            .session
            .lock()
            .map_err(|_| "session lock poisoned".to_string())?;
        let outcome = session.run_turn(&turn).map_err(|error| error.to_string())?;
        Ok(report_from_outcome(&outcome))
    }
}
