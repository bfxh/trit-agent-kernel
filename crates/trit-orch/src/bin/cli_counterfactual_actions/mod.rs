//! `counterfactual-actions` 子命令：stdin 收一份 JSON，stdout 回一份 JSON。
//!
//! 输入：`{ steps, spec?, config?, policies? }`；输出：`ActionReport` + `"ok": true`。
//! 只读：只用影子策略枚举替代选择，不派发、不改台账、不训练。

use serde::Deserialize;
use serde_json::Value;

use trit_orch::TraceStep;
use trit_orch::builtin;
use trit_orch::counterfactual::{ReturnSpec, WorldModelConfig, estimate_actions};

const DEFAULT_POLICIES: [&str; 4] = ["baseline", "longest_first", "eager", "critical_path"];

#[derive(Deserialize)]
struct Input {
    steps: Vec<TraceStep>,
    #[serde(default)]
    spec: ReturnSpec,
    #[serde(default)]
    config: WorldModelConfig,
    #[serde(default)]
    policies: Vec<String>,
}

pub(crate) fn run(input: &str) -> Result<Value, trit_orch::Error> {
    let request: Input =
        serde_json::from_str(input).map_err(|error| trit_orch::Error::InputParse {
            message: format!("counterfactual-actions 输入解析失败：{error}"),
        })?;
    let names: Vec<&str> = if request.policies.is_empty() {
        DEFAULT_POLICIES.to_vec()
    } else {
        request.policies.iter().map(String::as_str).collect()
    };
    let mut policies = Vec::with_capacity(names.len());
    for name in names {
        let Some(policy) = builtin(name) else {
            return Err(trit_orch::Error::InputParse {
                message: format!("未知影子策略 {name:?}"),
            });
        };
        policies.push(policy);
    }
    let report = estimate_actions(&request.steps, request.spec, request.config, &policies)?;
    let mut value =
        serde_json::to_value(&report).map_err(|error| trit_orch::Error::InputParse {
            message: format!("counterfactual-actions 报告序列化失败：{error}"),
        })?;
    if let Value::Object(map) = &mut value {
        map.insert("ok".to_owned(), Value::Bool(true));
    }
    Ok(value)
}
