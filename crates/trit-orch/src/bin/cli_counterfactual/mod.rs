//! `counterfactual` 子命令：stdin 收一份 JSON，stdout 回一份 JSON。
//!
//! 输入：`{ steps, spec?, config?, costs? }`；输出：`CounterfactualReport` + `"ok": true`。
//! 只读，不写文件、不派发、不产生副作用；样本不足时输出 `Unknown` 与 `deferred`。

use serde::Deserialize;
use serde_json::Value;

use trit_orch::TraceStep;
use trit_orch::counterfactual::{ReturnSpec, StepCost, WorldModelConfig, estimate_credit};

#[derive(Deserialize)]
struct Input {
    steps: Vec<TraceStep>,
    #[serde(default)]
    spec: ReturnSpec,
    #[serde(default)]
    config: WorldModelConfig,
    #[serde(default)]
    costs: Vec<StepCost>,
}

pub(crate) fn run(input: &str) -> Result<Value, trit_orch::Error> {
    let request: Input =
        serde_json::from_str(input).map_err(|error| trit_orch::Error::InputParse {
            message: format!("counterfactual 输入解析失败：{error}"),
        })?;
    let report = estimate_credit(&request.steps, request.spec, request.config, &request.costs)?;
    let mut value =
        serde_json::to_value(&report).map_err(|error| trit_orch::Error::InputParse {
            message: format!("counterfactual 报告序列化失败：{error}"),
        })?;
    if let Value::Object(map) = &mut value {
        map.insert("ok".to_owned(), Value::Bool(true));
    }
    Ok(value)
}
