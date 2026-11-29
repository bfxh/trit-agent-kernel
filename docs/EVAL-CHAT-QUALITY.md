# 对话质量评测口径

会话链路的「质量」不能只靠单测判断：单测只能证明链路没有篡改模型输出，证明不了模型说得对不对。这里把评测拆成三层，每层用不同手段。

## L1 契约不变量（假 provider，进 CI）

由 `session_chat` / `session_api` 的单测覆盖，零成本、确定性：

- 事实注入完整、超长截断（`MAX_FACTS_CHARS`）、位置在历史之后；
- 每个送出条目有且仅有一条判定；ID 不得新增；
- 回看只注入 `missed` / `partial`，去重、按预算截断；
- 空回复、超长回复、空历史都不崩。

L1 失败一定是代码问题，不是模型问题。

## L2 判定准确率（真模型 + 人工标注，nightly）

场景集：`docs/fixtures/chat-eval/scenarios.json`（schema `trit.chat-eval-scenarios/1`）。

每条场景含主库、条目、历史、本轮输入、可选 facts、人工标注的 `expected` 判定。

指标：

| 指标 | 口径 | 建议门槛 |
| --- | --- | --- |
| `verdict_accuracy_bp` | 判定与标注一致的比例（basis points） | ≥ 8500（85%） |
| `missed_false_negative_bp` | 标注 `missed` 却判成 `attended` 的比例 | ≤ 500（5%） |

`missed` 漏报是最危险的一类：它直接导致回看不触发，用户以为约束没被违反。

## L3 表达质量（判官 + 人工抽检）

四项 rubric，1–5 分：

| 维度 | 判定标准 |
| --- | --- |
| `fact_consistency` | 与给定 `facts` 一致，没有新增事实、数字、文件名 |
| `coverage` | 覆盖了应提的遗漏项 |
| `brevity` | 简短，不铺陈 |
| `no_overreach` | 不承诺没有做的事 |

判官是另一次模型调用（`temperature 0`），只输出 JSON 分数。为了保证跨时间可比：

- rubric 文本固定在 `chat_eval.rs` 的 `JUDGE_SYSTEM`，改它等于换尺子，需要在报告里标注；
- 记录 judge 模型名与采样温度（报告里的 `usage` 与场景集版本）；
- 双判官或两次采样，分歧 > 1 分转人工；
- 每周人工抽检 20 条校准，防止判官漂移。

## 怎么跑

```bash
# 离线自检：不联网，用预期判定填充报告，验证 schema（CI 可跑）
cargo run -p trit-host --example chat_eval -- \
  --scenarios docs/fixtures/chat-eval/scenarios.json --dry-run

# 真实评测：需要 OPENAI_API_KEY（或 DEEPSEEK_API_KEY 等），会产生费用
cargo run -p trit-host --example chat_eval -- \
  --scenarios docs/fixtures/chat-eval/scenarios.json --out chat-eval-report.json
```

报告 schema `trit.chat-eval/1`，含逐场景判定对比、判官四项分数、聚合指标与两次调用的 `usage`。

## 为什么 `--dry-run` 进 CI、真实评测不进

真实评测要花 token、要几分钟、结果还会随模型版本漂移，放进常规 CI 只会变成噪声和偶发红。常规 CI 只跑 `--dry-run`，保证：

- 场景集 JSON 仍符合 schema；
- 报告结构没被改坏；
- example 仍能编译运行。

真实评测按需在本地或 nightly 跑，报告与上一次对比看趋势，不做硬门槛卡合并。
