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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{LocalTools, WorkspaceConfig};
    use crate::{Proposal, ScriptedModel, Session, ToolRequest};
    use trit_reasonix::{ClaimRequest, CriterionKind, CriterionRequest, HostUsage};
    use trit_test_support::TempDir;

    fn proposal(content: &str, text: Option<&str>) -> Proposal {
        Proposal {
            tool_calls: vec![ToolRequest::write("w1", "write_file", "a.txt", content)],
            completion: Some(ClaimRequest {
                criteria: vec![CriterionRequest {
                    id: "c1".into(),
                    kind: CriterionKind::Diff {
                        paths: vec!["a.txt".into()],
                        evidence: vec![trit_reasonix::DiffEvidence {
                            path: "a.txt".into(),
                            locator: Some("L1".into()),
                            sha256: None,
                        }],
                    },
                }],
            }),
            usage: HostUsage::default(),
            text: text.map(str::to_string),
            ..Proposal::default()
        }
    }

    /// 夹具：`runner` 必须声明在 `root` 之前。
    ///
    /// 结构体字段按声明序析构 ⇒ `LocalTools` 握着的工作区句柄先释放，`TempDir` 守卫后删。
    /// 写成元组 `(runner, root)` 时这两个绑定的析构顺序不可依赖，实测每轮漏 7 个目录，
    /// 守卫报的是 os error 32（目录自身还被句柄钉着），见 `docs/TMP-POLICY.md` §5。
    struct Fixture {
        runner: SessionToolTurnRunner<ScriptedModel, LocalTools>,
        root: TempDir,
    }

    impl Fixture {
        fn run_turn(&self, objective: &str) -> Result<ToolTurnReport, String> {
            self.runner.run_turn(objective)
        }

        fn path(&self) -> &std::path::Path {
            self.root.path()
        }
    }

    fn fixture(proposals: Vec<Proposal>) -> Fixture {
        let root = TempDir::new("session-tool-turn").unwrap();
        let mut config = WorkspaceConfig::new(root.path());
        config.allow_write = true;
        let tools = LocalTools::new(config).unwrap();
        let session = Session::open(
            ScriptedModel::new(proposals),
            tools,
            root.path().join("session.jsonl"),
        )
        .unwrap()
        .with_evidence_root(Some(root.path().to_path_buf()));
        Fixture {
            runner: SessionToolTurnRunner::new(session),
            root,
        }
    }

    #[test]
    fn completed_turn_reports_text_and_tool_calls() {
        let fx = fixture(vec![proposal("v1", Some("已改完 a.txt"))]);
        let report = fx.run_turn("write a.txt").unwrap();

        assert_eq!(report.text, "已改完 a.txt");
        assert_eq!(report.steps, 1);
        assert!(report.completed);
        assert_eq!(report.tool_calls, 1);
        assert_eq!(
            std::fs::read_to_string(fx.path().join("a.txt")).unwrap(),
            "v1"
        );
    }

    #[test]
    fn turn_without_text_keeps_empty_text() {
        let fx = fixture(vec![proposal("v1", None)]);
        let report = fx.run_turn("write a.txt").unwrap();

        assert!(report.text.is_empty());
        assert!(report.completed);
        assert_eq!(report.facts(), "完成=true；步数=1；工具调用=1");
    }

    #[test]
    fn exhausted_model_surfaces_error() {
        let fx = fixture(Vec::new());
        assert!(fx.run_turn("write a.txt").is_err());
    }

    #[test]
    fn max_tokens_is_clamped_to_at_least_one() {
        let fx = fixture(vec![proposal("v1", None)]);
        assert_eq!(fx.runner.with_max_tokens(0).max_tokens, 1);
    }

    #[test]
    fn positive_max_tokens_is_preserved() {
        let fx = fixture(vec![proposal("v1", None)]);
        assert_eq!(fx.runner.with_max_tokens(7).max_tokens, 7);
    }

    #[test]
    fn unmet_criterion_reports_an_incomplete_turn() {
        let fx = fixture(vec![Proposal {
            tool_calls: vec![ToolRequest::write("w1", "write_file", "a.txt", "v1")],
            completion: Some(ClaimRequest {
                criteria: vec![CriterionRequest {
                    id: "c1".into(),
                    kind: CriterionKind::Diff {
                        paths: vec!["missing.txt".into()],
                        evidence: Vec::new(),
                    },
                }],
            }),
            usage: HostUsage::default(),
            ..Proposal::default()
        }]);
        let report = fx.run_turn("write a.txt").unwrap();

        // 工具确实执行了，但判据未满足，不能对外宣称完成。
        assert_eq!(
            std::fs::read_to_string(fx.path().join("a.txt")).unwrap(),
            "v1"
        );
        assert_eq!(report.tool_calls, 1);
        assert!(!report.completed);
    }

    #[test]
    fn every_tool_call_in_a_turn_is_counted() {
        let fx = fixture(vec![Proposal {
            tool_calls: vec![
                ToolRequest::write("w1", "write_file", "a.txt", "one"),
                ToolRequest::write("w2", "write_file", "a.txt", "two"),
            ],
            completion: Some(ClaimRequest {
                criteria: vec![CriterionRequest {
                    id: "c1".into(),
                    kind: CriterionKind::Diff {
                        paths: vec!["a.txt".into()],
                        evidence: vec![trit_reasonix::DiffEvidence {
                            path: "a.txt".into(),
                            locator: Some("L1".into()),
                            sha256: None,
                        }],
                    },
                }],
            }),
            usage: HostUsage::default(),
            ..Proposal::default()
        }]);
        let report = fx.run_turn("write a.txt twice").unwrap();

        assert_eq!(report.tool_calls, 2);
        assert!(report.completed);
        assert!(report.facts().contains("工具调用=2"));
        assert_eq!(
            std::fs::read_to_string(fx.path().join("a.txt")).unwrap(),
            "two"
        );
    }

    #[test]
    fn empty_completion_claim_is_not_reported_as_completed() {
        let fx = fixture(vec![Proposal {
            tool_calls: vec![ToolRequest::write("w1", "write_file", "a.txt", "v1")],
            completion: Some(ClaimRequest {
                criteria: Vec::new(),
            }),
            usage: HostUsage::default(),
            text: Some("都做完了".into()),
            ..Proposal::default()
        }]);
        let report = fx.run_turn("write a.txt").unwrap();

        assert_eq!(
            std::fs::read_to_string(fx.path().join("a.txt")).unwrap(),
            "v1"
        );
        assert_eq!(report.text, "都做完了");
        assert_eq!(report.tool_calls, 1);
        assert!(!report.completed, "零条 criterion 的完成声明不能被判为完成");
    }

    #[test]
    fn sequential_turns_share_one_session() {
        let fx = fixture(vec![
            proposal("v1", Some("第一轮")),
            proposal("v2", Some("第二轮")),
        ]);
        let first = fx.run_turn("write a.txt").unwrap();
        assert_eq!(first.text, "第一轮");
        assert_eq!(
            std::fs::read_to_string(fx.path().join("a.txt")).unwrap(),
            "v1"
        );

        let second = fx.run_turn("write a.txt again").unwrap();
        assert_eq!(second.text, "第二轮");
        assert!(second.completed);
        assert_eq!(
            std::fs::read_to_string(fx.path().join("a.txt")).unwrap(),
            "v2"
        );
    }
}
