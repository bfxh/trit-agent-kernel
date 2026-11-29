//! 按任务复杂度选择推理强度。
//!
//! 只做确定性打分：不额外调模型、可单测、可解释。目标是让简单任务不花
//! 推理 token、复杂任务不被关推理拖低质量；不追求精确分类。
//!
//! 只在 `deepseek-chat` 协议上生效：OpenAI 官方没有等价的"关闭推理"字段，
//! 自动往里塞 `reasoning_effort` 会被严格网关 400。其他协议一律退回
//! `auto`（不注入），行为与接入本模块前一致。

use crate::ProviderRequest;
use crate::openai::ReasoningMode;
use crate::protocol::Protocol;

/// 任务复杂度档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskWeight {
    /// 查一下、确认、短问题。
    Light,
    /// 常规改动。
    Standard,
    /// 重构、迁移、排查、多约束、多工具。
    Heavy,
}

/// 打分用到的结构信号，全部来自请求本身，不读模型输出。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskSignals<'a> {
    pub objective: &'a str,
    pub constraints: usize,
    pub tools: usize,
    pub step: usize,
    pub history: usize,
}

impl<'a> TaskSignals<'a> {
    pub fn from_request(request: &'a ProviderRequest) -> Self {
        Self {
            objective: request.brief.guidance.objective.as_str(),
            constraints: request.brief.guidance.constraints.len(),
            tools: request.tools.len(),
            step: request.step,
            history: request.assistant_history.len(),
        }
    }
}

/// 档位到推理强度的映射，以及各维度的阈值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReasoningPolicy {
    pub light: ReasoningMode,
    pub standard: ReasoningMode,
    pub heavy: ReasoningMode,
    /// objective 达到这个字数算重活。
    pub heavy_chars: usize,
    /// objective 达到这个字数算常规；更短且没有重活动词才减分。
    pub light_chars: usize,
    /// 工具数达到这个值算重活。
    pub heavy_tools: usize,
    /// 步数达到这个值算重活（任务已经在深水区）。
    pub heavy_step: usize,
    /// 约束数达到这个值加权。
    pub heavy_constraints: usize,
}

/// 默认策略：轻活关推理、常规低档、重活高档。
pub const DEFAULT_REASONING_POLICY: ReasoningPolicy = ReasoningPolicy {
    light: ReasoningMode::Disabled,
    standard: ReasoningMode::Low,
    heavy: ReasoningMode::High,
    heavy_chars: 160,
    light_chars: 20,
    heavy_tools: 12,
    heavy_step: 6,
    heavy_constraints: 3,
};

/// 明显偏重的动词；命中一个就加四分，足以独立把任务推进到重活档。
const HEAVY_KEYWORDS: [&str; 13] = [
    "重构", "迁移", "排查", "诊断", "设计", "实现", "并发", "性能", "安全", "审计", "回滚", "拆分",
    "集成",
];

/// 明显偏轻的动词；命中一个减一分。
const LIGHT_KEYWORDS: [&str; 9] = [
    "查一下",
    "看一下",
    "确认",
    "列出",
    "统计",
    "解释",
    "是什么",
    "有多少",
    "哪个",
];

fn contains_any(text: &str, keywords: &[&str]) -> bool {
    keywords.iter().any(|keyword| text.contains(keyword))
}

/// 给一个请求打复杂度分。
///
/// 维度：objective 长度、工具数量、步数、历史步数、约束数量、动词关键词。
pub fn weigh(signals: TaskSignals<'_>, policy: &ReasoningPolicy) -> TaskWeight {
    let chars = signals.objective.chars().count();
    let heavy_verb = contains_any(signals.objective, &HEAVY_KEYWORDS);
    let light_verb = contains_any(signals.objective, &LIGHT_KEYWORDS);
    let mut score: i32 = 0;

    if chars >= policy.heavy_chars {
        score += 2;
    } else if chars >= policy.light_chars {
        score += 1;
    } else if chars > 0 && !heavy_verb {
        // 短问题减分，但重活动词命中时不减：像「重构一下」这种短句仍是重活。
        score -= 1;
    }

    if signals.tools >= policy.heavy_tools {
        score += 2;
    } else if signals.tools >= policy.heavy_tools / 2 {
        score += 1;
    }

    if signals.step >= policy.heavy_step {
        score += 2;
    }
    if signals.history >= 4 {
        score += 1;
    }
    if signals.constraints >= policy.heavy_constraints {
        score += 1;
    }

    if heavy_verb {
        score += 4;
    }
    if light_verb {
        score -= 1;
    }

    match score {
        ..=1 => TaskWeight::Light,
        2..=3 => TaskWeight::Standard,
        _ => TaskWeight::Heavy,
    }
}

/// 按任务自动选档；没有推理开关的协议返回 `Auto`（不注入）。
pub fn select_reasoning(request: &ProviderRequest, protocol: Protocol) -> ReasoningMode {
    if !protocol.supports_reasoning_control() {
        return ReasoningMode::Auto;
    }
    match weigh(
        TaskSignals::from_request(request),
        &DEFAULT_REASONING_POLICY,
    ) {
        TaskWeight::Light => DEFAULT_REASONING_POLICY.light,
        TaskWeight::Standard => DEFAULT_REASONING_POLICY.standard,
        TaskWeight::Heavy => DEFAULT_REASONING_POLICY.heavy,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signals<'a>(
        objective: &'a str,
        tools: usize,
        step: usize,
        history: usize,
    ) -> TaskSignals<'a> {
        TaskSignals {
            objective,
            constraints: 0,
            tools,
            step,
            history,
        }
    }

    #[test]
    fn short_simple_objective_is_light() {
        assert_eq!(
            weigh(signals("确认一下", 1, 0, 0), &DEFAULT_REASONING_POLICY),
            TaskWeight::Light
        );
    }

    #[test]
    fn heavy_verbs_promote_to_heavy() {
        assert_eq!(
            weigh(
                signals("把整个模块重构成新架构", 1, 0, 0),
                &DEFAULT_REASONING_POLICY
            ),
            TaskWeight::Heavy
        );
    }

    #[test]
    fn long_objective_with_many_tools_is_heavy() {
        let long = "请".to_string() + &"详细说明".repeat(40);
        assert_eq!(
            weigh(signals(&long, 16, 0, 0), &DEFAULT_REASONING_POLICY),
            TaskWeight::Heavy
        );
    }

    #[test]
    fn medium_objective_with_mid_tools_is_standard() {
        assert_eq!(
            weigh(
                signals("把错误码命名统一一下，同时保持老接口兼容", 6, 1, 1),
                &DEFAULT_REASONING_POLICY
            ),
            TaskWeight::Standard
        );
    }

    #[test]
    fn deep_step_and_long_history_add_weight() {
        assert_eq!(
            weigh(signals("继续", 1, 8, 6), &DEFAULT_REASONING_POLICY),
            TaskWeight::Standard
        );
    }

    #[test]
    fn policy_values_are_what_the_docs_claim() {
        assert_eq!(DEFAULT_REASONING_POLICY.light, ReasoningMode::Disabled);
        assert_eq!(DEFAULT_REASONING_POLICY.standard, ReasoningMode::Low);
        assert_eq!(DEFAULT_REASONING_POLICY.heavy, ReasoningMode::High);
    }

    #[test]
    fn deepseek_base_url_maps_to_deepseek_protocol() {
        assert_eq!(
            Protocol::from_base_url("https://api.deepseek.com"),
            Protocol::DeepSeekChat
        );
    }
}
