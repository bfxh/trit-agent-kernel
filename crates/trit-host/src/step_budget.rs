//! 步数预算：把「这一轮还剩几步」做成模型可见的确定性字段。
//!
//! 宿主每步都把 [`StepBudget`] 塞进模型请求的 `budget` 字段；剩余步数进入
//! [`NUDGE_WINDOW`] 时额外附一句收口提醒。它只复述宿主侧已经发生的事实，
//! 不参与裁决：完成与否仍然只看 `complete_subtask` 的判据。
//!
//! 为什么需要它：真实模型评测里最常见的失败不是判据不满足，而是「步数用尽
//! 却没提交完成声明」。模型看不到自己还剩几步时，会把预算花在重复探索上；
//! 把剩余步数显式写进请求，收口才有依据。

use serde_json::{Value, json};

/// 剩余步数（含当前步）小于等于这个值时附收口提醒。
pub const NUDGE_WINDOW: usize = 2;

/// 这一步是不是收口回合：探索步（0..max_steps）已经用完，宿主只留收尾工具。
///
/// 收口回合是预算之外的**一次额外模型调用**（`step == max_steps`），不占探索步：
/// 上限 N 仍然是 N 个能开工具的步，第 N+1 次调用只是让模型把话说清楚。
/// 宿主（`AgentHost` 的循环）、模型层（`ProviderModel::proposal`）和请求体里的
/// `budget.tools_closed` 都走这一个判据，避免三处各写一份再各自漂移。
pub fn tools_closed(step: usize, max_steps: usize) -> bool {
    max_steps > 0 && step >= max_steps
}

/// 一步的预算视图。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepBudget {
    /// 当前步号，0 起。
    pub step: usize,
    /// 本轮步数上限。
    pub max_steps: usize,
    /// 含当前步的剩余步数；步号越界时为 0。
    pub remaining: usize,
    /// 收口提醒；只在 `remaining <= NUDGE_WINDOW` 时出现。
    pub nudge: Option<String>,
}

impl StepBudget {
    /// 上限为 0 表示调用方没给上限：不猜，返回 `None`。
    pub fn new(step: usize, max_steps: usize) -> Option<Self> {
        if max_steps == 0 {
            return None;
        }
        let remaining = max_steps.saturating_sub(step);
        let nudge = (remaining <= NUDGE_WINDOW).then(|| match remaining {
            0 => format!(
                "这是收口回合（本轮上限 {max_steps} 步已经用完）：工具已关闭，\
                 只能调用 complete_subtask。把已有回执整理成判据；\
                 确实做不到就写明卡在哪一条。"
            ),
            1 => format!(
                "只剩 1 步（含这一步，本轮上限 {max_steps} 步）。现在收口：\
                 不再开新的探索，也不重跑已经成功的命令；把已有回执整理成判据并调用 \
                 complete_subtask。用完这一步就进入工具关闭的收口回合。"
            ),
            _ => format!(
                "只剩 {remaining} 步（含这一步，本轮上限 {max_steps} 步）。现在收口：\
                 不再开新的探索，也不重跑已经成功的命令；把已有回执整理成判据并调用 \
                 complete_subtask。确实做不到就写明卡在哪一条，不要空转到上限。"
            ),
        });
        Some(Self {
            step,
            max_steps,
            remaining,
            nudge,
        })
    }

    /// 这一步工具是否已关闭；与 [`tools_closed`] 同一个判据。
    pub fn tools_closed(&self) -> bool {
        tools_closed(self.step, self.max_steps)
    }

    /// 模型请求里 `budget` 字段的形状；没有提醒时不写 `nudge`，避免空串被当成提醒。
    pub fn to_json(&self) -> Value {
        let mut value = json!({
            "step": self.step,
            "max_steps": self.max_steps,
            "remaining": self.remaining,
        });
        if self.tools_closed() {
            value["tools_closed"] = json!(true);
        }
        if let Some(nudge) = &self.nudge {
            value["nudge"] = json!(nudge);
        }
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_limit_produces_no_view() {
        assert_eq!(StepBudget::new(0, 0), None);
    }

    #[test]
    fn first_step_sees_the_whole_budget_without_nudge() {
        let budget = StepBudget::new(0, 8).unwrap();
        assert_eq!(budget.remaining, 8);
        assert!(budget.nudge.is_none());
    }

    #[test]
    fn nudge_starts_two_steps_before_the_limit() {
        assert!(
            StepBudget::new(5, 8).unwrap().nudge.is_none(),
            "剩 3 步还不催收口"
        );
        let nudge = StepBudget::new(6, 8).unwrap().nudge.unwrap();
        assert!(nudge.contains("只剩 2 步"));
        assert!(nudge.contains("complete_subtask"));
        assert!(
            StepBudget::new(7, 8)
                .unwrap()
                .nudge
                .unwrap()
                .contains("只剩 1 步")
        );
    }

    #[test]
    fn overspent_step_reports_zero_remaining() {
        let budget = StepBudget::new(9, 8).unwrap();
        assert_eq!(budget.remaining, 0);
        let nudge = budget.nudge.unwrap();
        assert!(nudge.contains("收口回合"));
        assert!(nudge.contains("工具已关闭"));
    }

    #[test]
    fn json_carries_numbers_and_omits_absent_nudge() {
        let early = StepBudget::new(1, 8).unwrap().to_json();
        assert_eq!(early["step"], 1);
        assert_eq!(early["max_steps"], 8);
        assert_eq!(early["remaining"], 7);
        assert!(early.get("nudge").is_none());

        let late = StepBudget::new(7, 8).unwrap().to_json();
        assert_eq!(late["remaining"], 1);
        assert!(late["nudge"].as_str().unwrap().contains("complete_subtask"));
    }

    #[test]
    fn final_step_marks_tools_closed() {
        let last_exploration = StepBudget::new(7, 8).unwrap();
        assert!(
            !last_exploration.tools_closed(),
            "第 8 个探索步（step=7）工具还开着"
        );
        assert!(last_exploration.to_json().get("tools_closed").is_none());
        assert!(
            last_exploration
                .nudge
                .unwrap()
                .contains("用完这一步就进入工具关闭的收口回合")
        );

        let wrap_up = StepBudget::new(8, 8).unwrap();
        assert_eq!(wrap_up.remaining, 0);
        assert!(wrap_up.tools_closed());
        assert_eq!(wrap_up.to_json()["tools_closed"], true);
        assert!(
            wrap_up.nudge.unwrap().contains("工具已关闭"),
            "收口回合的提醒要说清工具已经关了"
        );

        assert!(tools_closed(1, 1), "上限 1 时第 2 次调用就是收口回合");
        assert!(!tools_closed(0, 1), "上限 1 的第一个探索步工具还开着");
        assert!(!tools_closed(0, 0), "没给上限就没有收口回合");
        assert!(!tools_closed(7, 8));
        assert!(tools_closed(8, 8), "越界的步号也算收口回合");
    }
}
