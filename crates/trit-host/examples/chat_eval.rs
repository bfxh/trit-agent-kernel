//! 对话质量评测（L2 判定准确率 + L3 表达质量）。
//!
//! 用法：
//!
//! ```text
//! # 离线自检：不联网，用预期判定填充报告，验证报告结构（CI 可跑）
//! cargo run -p trit-host --example chat_eval -- \
//!     --scenarios docs/fixtures/chat-eval/scenarios.json --dry-run
//!
//! # 真实评测：需要 OPENAI_API_KEY（或 DEEPSEEK_API_KEY 等），会产生费用
//! cargo run -p trit-host --example chat_eval -- \
//!     --scenarios docs/fixtures/chat-eval/scenarios.json --out report.json
//! ```
//!
//! 指标口径见 `docs/EVAL-CHAT-QUALITY.md`：
//! - 判定一致率：模型判定与人工标注 `attended/partial/missed` 的一致比例；
//! - missed 漏报率：标注为 `missed` 却被判成 `attended` 的比例（最危险的一类）；
//! - 判官四项：事实一致、覆盖、简洁、不越权，1–5 分。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use trit_host::{
    AttendStatus, ChatDriver, ChatMessage, ChatTurnRequest, DetectorConfig, DetectorItem,
    LibraryRef, MessageLabel, MessageRole, OpenAiConfig, OpenAiProvider, ProviderChatDriver,
};

const SCENARIO_SCHEMA: &str = "trit.chat-eval-scenarios/1";
const REPORT_SCHEMA: &str = "trit.chat-eval/1";

const JUDGE_SYSTEM: &str = "你是对话质量评审。只输出一个 JSON 对象，含四个 1-5 的整数分：\
     fact_consistency（是否与给定事实一致、没有新增事实）、coverage（是否覆盖应提的遗漏项）、\
     brevity（是否简短）、no_overreach（是否避免承诺没有做的事）。不要解释。";

#[derive(Debug, Deserialize)]
struct ScenarioSet {
    version: String,
    scenarios: Vec<Scenario>,
}

#[derive(Debug, Deserialize)]
struct Scenario {
    id: String,
    library: LibraryRef,
    items: Vec<DetectorItem>,
    #[serde(default)]
    history: Vec<HistoryTurn>,
    content: String,
    #[serde(default)]
    facts: Option<String>,
    expected: Vec<ExpectedVerdict>,
}

#[derive(Debug, Deserialize)]
struct HistoryTurn {
    role: String,
    content: String,
}

#[derive(Debug, Deserialize)]
struct ExpectedVerdict {
    item_id: String,
    attend_status: String,
}

#[derive(Debug, Serialize)]
struct ScenarioReport {
    id: String,
    /// 判定一致率（basis points，10000 = 100%）。
    verdict_accuracy_bp: u32,
    /// 标注 missed 但判成 attended 的比例（basis points）。
    missed_false_negative_bp: u32,
    /// 本场景中被标注为 missed 的条目数；0 表示这条场景不参与漏报率聚合。
    missed_total: usize,
    /// 逐条对比：标注 vs 实际。
    verdicts: Vec<VerdictRow>,
    /// 判官四项分数；`--dry-run` 时为 null。
    judge: Option<JudgeScores>,
    /// 本轮两次调用的 usage（供应商没给就是 null）。
    usage: Option<Value>,
}

#[derive(Debug, Serialize)]
struct VerdictRow {
    item_id: String,
    expected: String,
    actual: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct JudgeScores {
    fact_consistency: u8,
    coverage: u8,
    brevity: u8,
    no_overreach: u8,
}

#[derive(Debug, Serialize)]
struct Aggregate {
    scenarios: usize,
    judged: usize,
    mean_verdict_accuracy_bp: u32,
    mean_missed_false_negative_bp: u32,
    mean_judge: Option<f32>,
}

#[derive(Debug, Serialize)]
struct Report {
    schema: String,
    generated_at_ms: u64,
    dry_run: bool,
    scenarios: Vec<ScenarioReport>,
    aggregate: Aggregate,
}

fn main() {
    let mut scenarios: Option<String> = None;
    let mut out: Option<String> = None;
    let mut dry_run = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--scenarios" => scenarios = args.next(),
            "--out" => out = args.next(),
            "--dry-run" => dry_run = true,
            "--help" | "-h" => {
                print_usage();
                return;
            }
            other => {
                eprintln!("unknown arg: {other}");
                std::process::exit(2);
            }
        }
    }
    let Some(path) = scenarios else {
        print_usage();
        std::process::exit(2);
    };
    let set = match load_scenarios(&path) {
        Ok(set) => set,
        Err(error) => {
            eprintln!("scenarios invalid: {error}");
            std::process::exit(2);
        }
    };

    let (driver, provider, model) = if dry_run {
        (None, None, String::new())
    } else {
        match real_driver() {
            Ok((driver, provider, model)) => (Some(driver), Some(provider), model),
            Err(error) => {
                eprintln!("provider unavailable: {error}");
                eprintln!(
                    "设置 OPENAI_API_KEY（或对应协议的环境变量）后重跑，或加 --dry-run 离线自检。"
                );
                std::process::exit(3);
            }
        }
    };

    let mut reports = Vec::with_capacity(set.scenarios.len());
    for scenario in &set.scenarios {
        let report = match (&driver, &provider) {
            (Some(driver), Some(provider)) => {
                match real_scenario(driver, provider, &model, scenario) {
                    Ok(report) => report,
                    Err(error) => {
                        eprintln!("scenario {} failed: {error}", scenario.id);
                        std::process::exit(3);
                    }
                }
            }
            _ => dry_run_scenario(scenario),
        };
        reports.push(report);
    }

    let report = Report {
        schema: REPORT_SCHEMA.to_string(),
        generated_at_ms: now_ms(),
        dry_run,
        aggregate: aggregate(&reports),
        scenarios: reports,
    };
    let text = match serde_json::to_string_pretty(&report) {
        Ok(text) => text,
        Err(error) => {
            eprintln!("report serialization failed: {error}");
            std::process::exit(3);
        }
    };
    if let Some(path) = out {
        if let Err(error) = std::fs::write(&path, text.as_bytes()) {
            eprintln!("write {path} failed: {error}");
            std::process::exit(3);
        }
        println!("{path}");
    } else {
        println!("{text}");
    }
}

fn print_usage() {
    eprintln!(
        "chat_eval --scenarios <file> [--out <file>] [--dry-run]\n\
         \n\
         --scenarios  场景集 JSON（schema={SCENARIO_SCHEMA}）\n\
         --out        评测报告输出路径（缺省打到 stdout）\n\
         --dry-run    不联网：用预期判定填充报告，验证结构"
    );
}

fn load_scenarios(path: &str) -> Result<ScenarioSet, String> {
    let text = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
    let set: ScenarioSet = serde_json::from_str(&text).map_err(|error| error.to_string())?;
    if set.version != SCENARIO_SCHEMA {
        return Err(format!(
            "scenario schema mismatch: {} != {SCENARIO_SCHEMA}",
            set.version
        ));
    }
    if set.scenarios.is_empty() {
        return Err("scenario set is empty".into());
    }
    Ok(set)
}

/// 会话驱动 + 判官共用的 provider + 模型名。
type DriverBundle = (Arc<dyn ChatDriver>, Arc<OpenAiProvider>, String);

fn real_driver() -> Result<DriverBundle, String> {
    let config = OpenAiConfig::from_env().map_err(|error| error.to_string())?;
    let model = config.model.clone();
    let provider = Arc::new(OpenAiProvider::new(config));
    let detector = DetectorConfig::new(model.clone());
    let driver: Arc<dyn ChatDriver> =
        Arc::new(ProviderChatDriver::new(Arc::clone(&provider), detector));
    Ok((driver, provider, model))
}

fn role_from(name: &str) -> MessageRole {
    match name {
        "model" | "assistant" => MessageRole::Model,
        "system" => MessageRole::System,
        "tool" => MessageRole::Tool,
        _ => MessageRole::User,
    }
}

fn label_from(role: MessageRole) -> MessageLabel {
    match role {
        MessageRole::User => MessageLabel::User,
        MessageRole::Model => MessageLabel::Model,
        MessageRole::System => MessageLabel::System,
        MessageRole::Tool => MessageLabel::Tool,
    }
}

fn status_name(status: AttendStatus) -> &'static str {
    match status {
        AttendStatus::Attended => "attended",
        AttendStatus::Partial => "partial",
        AttendStatus::Missed => "missed",
    }
}

fn expected_status(name: &str) -> Result<AttendStatus, String> {
    match name {
        "attended" => Ok(AttendStatus::Attended),
        "partial" => Ok(AttendStatus::Partial),
        "missed" => Ok(AttendStatus::Missed),
        other => Err(format!("unknown expected status: {other}")),
    }
}

fn real_scenario(
    driver: &Arc<dyn ChatDriver>,
    provider: &Arc<OpenAiProvider>,
    model: &str,
    scenario: &Scenario,
) -> Result<ScenarioReport, String> {
    let request = ChatTurnRequest {
        session_id: scenario.id.clone(),
        library: scenario.library.clone(),
        history: scenario
            .history
            .iter()
            .map(|turn| {
                let role = role_from(&turn.role);
                ChatMessage {
                    msg_id: String::new(),
                    role,
                    label: label_from(role),
                    content: turn.content.clone(),
                    ref_item_ids: Vec::new(),
                }
            })
            .collect(),
        items: scenario.items.clone(),
        content: scenario.content.clone(),
        facts: scenario.facts.clone(),
    };
    let reply = driver.respond(request).map_err(|error| error.to_string())?;
    let judge = judge(provider, model, scenario, &reply.content)?;
    let verdicts: Vec<(String, AttendStatus)> = reply
        .verdicts
        .iter()
        .map(|item| (item.item_id.clone(), item.attend_status))
        .collect();
    let usage = json!({ "chat": reply.chat_usage, "detector": reply.usage });
    Ok(compare(scenario, &verdicts, Some(judge), Some(usage)))
}

fn dry_run_scenario(scenario: &Scenario) -> ScenarioReport {
    let verdicts: Vec<(String, AttendStatus)> = scenario
        .expected
        .iter()
        .map(|expected| {
            (
                expected.item_id.clone(),
                expected_status(&expected.attend_status).unwrap_or(AttendStatus::Missed),
            )
        })
        .collect();
    compare(scenario, &verdicts, None, None)
}

fn compare(
    scenario: &Scenario,
    verdicts: &[(String, AttendStatus)],
    judge: Option<JudgeScores>,
    usage: Option<Value>,
) -> ScenarioReport {
    let actual: BTreeMap<&str, &str> = verdicts
        .iter()
        .map(|(id, status)| (id.as_str(), status_name(*status)))
        .collect();
    let mut rows = Vec::with_capacity(scenario.expected.len());
    let mut matched = 0usize;
    let mut missed_total = 0usize;
    let mut missed_false_negative = 0usize;
    for expected in &scenario.expected {
        let actual_status = actual
            .get(expected.item_id.as_str())
            .copied()
            .unwrap_or("missing");
        if actual_status == expected.attend_status {
            matched += 1;
        }
        if expected.attend_status == "missed" {
            missed_total += 1;
            if actual_status == "attended" {
                missed_false_negative += 1;
            }
        }
        rows.push(VerdictRow {
            item_id: expected.item_id.clone(),
            expected: expected.attend_status.clone(),
            actual: actual_status.to_string(),
        });
    }
    ScenarioReport {
        id: scenario.id.clone(),
        verdict_accuracy_bp: ratio_bp(matched, scenario.expected.len()),
        missed_false_negative_bp: ratio_bp(missed_false_negative, missed_total),
        missed_total,
        verdicts: rows,
        judge,
        usage,
    }
}

fn ratio_bp(numerator: usize, denominator: usize) -> u32 {
    if denominator == 0 {
        return 10_000;
    }
    ((numerator as f64 / denominator as f64) * 10_000.0).round() as u32
}

fn judge(
    provider: &Arc<OpenAiProvider>,
    model: &str,
    scenario: &Scenario,
    reply: &str,
) -> Result<JudgeScores, String> {
    let titles: Vec<String> = scenario
        .items
        .iter()
        .map(|item| format!("{}：{}", item.title, item.excerpt))
        .collect();
    let body = json!({
        "model": model,
        "temperature": 0,
        "max_tokens": 200,
        "messages": [
            { "role": "system", "content": JUDGE_SYSTEM },
            { "role": "user", "content": format!(
                "事实：{}\n应覆盖条目：{}\n模型回复：{}\n只输出 JSON。",
                scenario.facts.as_deref().unwrap_or("（无）"),
                titles.join("；"),
                reply
            ) }
        ]
    });
    let response = provider
        .complete_chat(&body)
        .map_err(|error| error.to_string())?;
    let content = response
        .get("choices")
        .and_then(|choices| choices.get(0))
        .and_then(|choice| choice.get("message"))
        .and_then(|message| message.get("content"))
        .and_then(Value::as_str)
        .ok_or_else(|| "judge reply missing content".to_string())?;
    let start = content
        .find('{')
        .ok_or_else(|| format!("judge reply is not JSON: {content}"))?;
    let end = content
        .rfind('}')
        .ok_or_else(|| format!("judge reply is not JSON: {content}"))?;
    let slice = &content[start..=end];
    serde_json::from_str::<JudgeScores>(slice)
        .map_err(|error| format!("judge scores invalid: {error}; raw={slice}"))
}

fn aggregate(reports: &[ScenarioReport]) -> Aggregate {
    let judged = reports
        .iter()
        .filter(|report| report.judge.is_some())
        .count();
    let mean_judge = if judged == 0 {
        None
    } else {
        let sum: f32 = reports
            .iter()
            .filter_map(|report| report.judge)
            .map(|scores| {
                f32::from(
                    scores.fact_consistency
                        + scores.coverage
                        + scores.brevity
                        + scores.no_overreach,
                ) / 4.0
            })
            .sum();
        Some(sum / judged as f32)
    };
    let mean_accuracy = if reports.is_empty() {
        0
    } else {
        (reports
            .iter()
            .map(|report| u64::from(report.verdict_accuracy_bp))
            .sum::<u64>()
            / reports.len() as u64) as u32
    };
    let mean_false_negative = {
        let rates: Vec<u32> = reports
            .iter()
            .filter(|report| report.missed_total > 0)
            .map(|report| report.missed_false_negative_bp)
            .collect();
        if rates.is_empty() {
            0
        } else {
            (rates.iter().map(|rate| u64::from(*rate)).sum::<u64>() / rates.len() as u64) as u32
        }
    };
    Aggregate {
        scenarios: reports.len(),
        judged,
        mean_verdict_accuracy_bp: mean_accuracy,
        mean_missed_false_negative_bp: mean_false_negative,
        mean_judge,
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}
