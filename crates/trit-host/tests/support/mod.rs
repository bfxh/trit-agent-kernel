//! 测试与基准共用的夹具。
//!
//! `protocol`、`protocol_errors`、`protocol_matrix` 三处曾各自抄一份 29 行的
//! 「TurnSpec → Plan → Snapshot → task_brief」脚手架；抄到第三份时，改一个字段
//! 就要三处一起漂移。统一收在这里，三个调用点各留一行。

#![allow(dead_code)]

use std::collections::BTreeMap;

use trit_host::{OpenAiConfig, Protocol, SseEvent};
use trit_orch::{Limits, Observation, Plan, Resources, Snapshot, TaskBrief, Ternary, task_brief};
use trit_reasonix::TurnSpec;

/// 走完整计划链得到的最小简报：单任务、`min_assertions = 1`、token 预算 1000。
pub fn planned_brief(task: &str) -> TaskBrief {
    let spec = TurnSpec {
        task: task.to_owned(),
        objective: "fix bug".into(),
        constraints: Vec::new(),
        stop_when: Vec::new(),
        min_assertions: 1,
        max_tokens: 1_000,
    }
    .task_spec();
    let plan = Plan::new(1, vec![spec]).unwrap();
    let snapshot = Snapshot {
        revision: 1,
        observations: BTreeMap::from([(
            task.to_owned(),
            Observation {
                authorization: Ternary::True,
                freshness: Ternary::True,
                ..Observation::default()
            },
        )]),
    };
    let limits = Limits {
        workers: 1,
        capacity: Resources::new(1, 1),
        tokens: 1_000,
    };
    let selection = plan.select(&snapshot, &limits).unwrap();
    task_brief(&plan, &selection, task).unwrap()
}

/// 指向 `api.example.test` 的模型配置；只换协议，其余固定。
pub fn config(protocol: Protocol) -> OpenAiConfig {
    OpenAiConfig::new("https://api.example.test", "sk-test", "model-x").with_protocol(protocol)
}

/// 手工拼一条 SSE 事件，用来喂解码器。
pub fn sse(data: &str) -> SseEvent {
    SseEvent {
        event: None,
        id: None,
        data: data.into(),
    }
}
