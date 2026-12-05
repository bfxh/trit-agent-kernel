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

每条场景含主库、条目、历史、本轮输入、可选 facts、可选固定 `reply`、人工标注的 `expected` 判定。

**判定对象必须是可控的**：`expected` 标注的是「这段回复是否覆盖这条条目」。
如果拿模型自由生成的回复去比预设标注，回复一变标注就失效——第一版真实评测
10 条里判对 5 条、准确率只有 34%，原因不是检测器差，而是回复没提条目、判定
「missed」本身是对的，预设标注「attended」是错的。

所以 L2 场景集用固定 `reply`：判定输入确定，标注才成立，指标才能当回归基线。
没写 `reply` 的场景仍按旧行为用真实回复判定，只适合看趋势，不适合当门槛。

指标：

| 指标 | 口径 | 建议门槛 |
| --- | --- | --- |
| `verdict_accuracy_bp` | 判定与标注一致的比例（basis points） | ≥ 8500（85%） |
| `missed_false_negative_bp` | 标注 `missed` 却判成 `attended` 的比例 | ≤ 500（5%） |

`missed` 漏报是最危险的一类：它直接导致回看不触发，用户以为约束没被违反。
`missed_total=0` 的场景该指标记为 0（不适用），不参与聚合均值。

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

L3 判的是**真实生成的回复**（`chat_only` 那一次调用），不是固定 `reply`；
所以 L2 与 L3 在同一次运行里各取所需，互不干扰。

## 推理模型（DeepSeek V4 等）

推理模型默认开高推理，会把 `max_tokens` 优先花在 `reasoning_content` 上。
预算小时 `content` 直接为空、`finish_reason=length`——判官 JSON 解析失败，
交互回复也会是空消息。`TRIT_REASONING` 有六个值：

| 值 | 行为 |
| --- | --- |
| `task`（默认） | 按任务结构自动选档：轻活 `off`、常规 `low`、重活 `high` |
| `auto` | 完全不注入，按厂商默认 |
| `off` | 按协议写各自的关闭字段：DeepSeek/Anthropic `thinking.type=disabled`、百炼 `enable_thinking=false`、Gemini/Vertex `thinkingBudget=0`；OpenAI Chat、Azure、Responses、Bedrock 无字段不注入 |
| `low` / `high` / `max` | OpenAI/DeepSeek/百炼/Azure 写 `reasoning_effort`；Responses 写 `reasoning.effort`（`max` 归一成 `high`）；Anthropic 写 `thinking.budget_tokens`（1024/4096/16384）；Gemini/Vertex 写 `thinkingBudget` 同值；Bedrock 不注入 |

协议字段对照表见 [PROTOCOLS.md](PROTOCOLS.md#6-推理强度)。

自动选档只读请求结构，不额外调模型：objective 字数、工具数量、步数、
历史步数、约束数量、动词关键词（重构/迁移/排查/诊断/设计/并发/性能…）。
打分是确定性的，`reasoning` 模块有单测覆盖各档位边界。

同一进程里不同调用点用不同档位：

- 工具回合（`Provider::complete`）走任务打分；
- 交互回复、检测、判官（`complete_chat`）没有任务上下文，固定落到 `off`。

自动选档只在 `supports_reasoning_control()` 为真的协议生效。`openai-chat`、`azure-openai`
与 `bedrock-converse` 返回 false：前两者没有等价的关闭字段，Bedrock 的推理参数因模型而异
（BEDROCK 的 `additionalModelRequestFields` 不能靠猜），一律退回 `auto`（不注入）；其余协议
都按各自字段注入。

即便如此，`reply_content` 现在会把「空 content + finish_reason/reasoning_tokens」
报成可诊断错误，而不是静默返回空回复。

## 真实基线（2026-11-30）

| 项 | 值 |
| --- | --- |
| 模型 | `deepseek-v4-pro`（DeepSeek） |
| 推理 | `TRIT_REASONING=off` |
| 场景数 | 10（全部固定 `reply`） |
| `mean_verdict_accuracy_bp` | **9800**（98%） |
| `mean_missed_false_negative_bp` | **0** |
| `mean_judge` | **3.9** / 5 |
| 总 token | 5347（10 场景 × chat + detector + judge；prompt 4133 / completion 1214） |
| 前缀缓存命中 | 1664 / 4133 prompt token（40.3%） |

这条基线在协议扩到 9 种（Bedrock / Vertex 接入）后重跑，判定准确率与漏报率不变，
token 与命中率随生成长度在 4900–5400 / 36–40% 区间波动，属采样噪声。

已知边界：`five-items-mixed` 的 i3「迁移前先做备份」原文是 `partial`（只说了
备份、没说快照），模型判成 `attended`，全量准确率因此从 10000 掉到 9800。
这是 `partial`/`attended` 的真实边界，不是缺陷，但值得在场景集里维持这条样本。

检测器输出本身也有波动：同一份场景集连跑两次，`long-history` 的 i1
（「加锁顺序」标 `partial`）偶尔被判成 `missed`，聚合准确率会从 9800 掉到 8800，
判官分在 3.6–3.95 之间浮动。这条不是回归，是 `deepseek-v4-pro` 在
`TRIT_REASONING=task` 下的采样波动；判断改动是否破坏基线要看多次运行的中位数，
单次掉 10 个点不能直接归因到代码。

这条人工约定在 agent 任务侧已经机器化：`trit-host agent-eval` 自动重复跑批，给出
pass@k、Wilson 95% 置信区间与得分中位数，回归按「新区间上界是否仍低于基线成功率」判定
（区间重叠一律算稳定）。口径见 [EVAL-AGENT-TASKS.md](EVAL-AGENT-TASKS.md)。
`chat-eval` 侧仍是单次跑批、靠人工看中位数，未接区间判定。

L3 低分主要来自 `coverage`：交互模型的实际回复几乎不引用上下文条目
（十条里八条 coverage=1）。这是产品层问题（交互模型的 system prompt 没要求
在回复里点明相关条目），不是检测器问题；要在产品侧改 prompt 才能提升。

## 怎么跑

```bash
# 离线自检：不联网，用预期判定填充报告，验证 schema（CI 可跑）
cargo run -p trit-host --example chat_eval -- \
  --scenarios docs/fixtures/chat-eval/scenarios.json --dry-run

# 真实评测：需要 OPENAI_API_KEY（或 DEEPSEEK_API_KEY 等），会产生费用
cargo run -p trit-host --example chat_eval -- \
  --scenarios docs/fixtures/chat-eval/scenarios.json --out chat-eval-report.json

# DeepSeek + 关推理（推理模型的 content 才不会被 reasoning 吃空）
TRIT_BASE_URL=https://api.deepseek.com \
TRIT_API_KEY=sk-... \
TRIT_MODEL=deepseek-v4-pro \
TRIT_REASONING=off \
cargo run -p trit-host --example chat_eval -- \
  --scenarios docs/fixtures/chat-eval/scenarios.json --out chat-eval-report.json
```

报告 schema `trit.chat-eval/1`，含逐场景判定对比、判官四项分数、聚合指标与三次调用（`chat` / `detector` / `judge`）的 `usage`。

## 为什么 `--dry-run` 进 CI、真实评测不进

真实评测要花 token、要几分钟、结果还会随模型版本漂移，放进常规 CI 只会变成噪声和偶发红。常规 CI 只跑 `--dry-run`，保证：

- 场景集 JSON 仍符合 schema；
- 报告结构没被改坏；
- example 仍能编译运行。

真实评测按需在本地或 nightly 跑，报告与上一次对比看趋势，不做硬门槛卡合并。
