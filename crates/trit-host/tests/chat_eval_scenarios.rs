//! 对话质量场景集的结构契约。
//!
//! 真实评测要花 token、不进常规 CI；这里只保证场景集本身没写坏：
//! schema、ID 唯一、标注与条目一一对应。`--dry-run` 那一步由
//! `cargo run -p trit-host --example chat_eval -- --dry-run` 手动跑。

use std::collections::HashSet;

use serde_json::Value;

const EXPECTED_SCENARIO_SCHEMA: &str = "trit.chat-eval-scenarios/1";
const STATUSES: [&str; 3] = ["attended", "partial", "missed"];

#[test]
fn scenarios_follow_the_contract() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/fixtures/chat-eval/scenarios.json"
    );
    let text = std::fs::read_to_string(path).expect("scenarios.json 必须存在");
    let set: Value = serde_json::from_str(&text).expect("scenarios.json 必须是合法 JSON");

    assert_eq!(
        set["version"].as_str(),
        Some(EXPECTED_SCENARIO_SCHEMA),
        "schema 版本不对"
    );
    let scenarios = set["scenarios"].as_array().expect("scenarios 必须是数组");
    assert!(!scenarios.is_empty(), "场景集不能为空");

    let mut ids = HashSet::new();
    for scenario in scenarios {
        let id = scenario["id"].as_str().expect("scenario.id");
        assert!(ids.insert(id.to_string()), "scenario id 重复: {id}");

        for field in ["id", "name", "type", "version"] {
            assert!(
                scenario["library"][field].is_string(),
                "{id}: library.{field} 缺失"
            );
        }

        let items = scenario["items"].as_array().expect("items 必须是数组");
        assert!(!items.is_empty(), "{id}: items 不能为空");
        let item_ids: HashSet<&str> = items
            .iter()
            .map(|item| item["item_id"].as_str().expect("item_id"))
            .collect();
        assert_eq!(item_ids.len(), items.len(), "{id}: item_id 重复");

        assert!(
            scenario["content"]
                .as_str()
                .is_some_and(|c| !c.trim().is_empty()),
            "{id}: content 不能为空"
        );

        // 固定判定对象是 L2 可复现的前提：写了就必须是非空文本。
        if let Some(reply) = scenario.get("reply") {
            assert!(
                reply.as_str().is_some_and(|text| !text.trim().is_empty()),
                "{id}: reply 存在时必须是非空字符串"
            );
        }

        let expected = scenario["expected"]
            .as_array()
            .expect("expected 必须是数组");
        assert_eq!(
            expected.len(),
            items.len(),
            "{id}: 每个条目都要有标注，且不能多标"
        );
        for row in expected {
            let item_id = row["item_id"].as_str().expect("expected.item_id");
            assert!(
                item_ids.contains(item_id),
                "{id}: 标注了不存在的条目 {item_id}"
            );
            let status = row["attend_status"].as_str().expect("attend_status");
            assert!(STATUSES.contains(&status), "{id}: 非法状态 {status}");
        }
    }
}
