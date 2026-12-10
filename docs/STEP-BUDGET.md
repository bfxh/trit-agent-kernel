# 步数预算（Step Budget）

模型每步都能看到这一轮还剩几步。剩余步数进入收口窗口时，请求里多出一句
确定性的收口提醒；最后一步干脆把工具关掉，只留 `complete_subtask`（见 §6）。
提醒只复述宿主已经知道的事实，不改完成裁决；真正动手的是收口回合。

实现见 `crates/trit-host/src/step_budget.rs`；字段由 `AgentHost::max_steps`
一路透传到协议层。

## 1. 为什么要有它

真实模型评测里最常见的失败不是判据不满足，而是**步数用尽却没提交完成声明**
（`completion_only`：证据都已经拿到，`complete_subtask` 一直没发）。模型看不到
预算时，会把最后几步继续花在重复探索上；把剩余步数显式写进请求，收口才有依据。

这不是“催模型交差”：提醒里同时要求——确实做不到就写明卡在哪一条。

## 2. 字段形状

请求的 user 载荷多一个 `budget` 对象（其余字段不变）：

```json
{
  "step": 7,
  "max_steps": 8,
  "remaining": 1,
  "nudge": "只剩 1 步（含这一步，本轮上限 8 步）。现在收口：……"
}
```

| 字段 | 含义 |
| --- | --- |
| `step` | 当前步号，0 起；与 `ProviderRequest.step` 同一个数 |
| `max_steps` | 本轮步数上限，来自 `AgentHost::max_steps` |
| `remaining` | 含当前步的剩余步数；步号越界时是 `0`，不出现负数 |
| `nudge` | 收口提醒；只在 `remaining <= NUDGE_WINDOW`（当前 2）时出现 |

- `max_steps = 0` 表示调用方没有给上限：**整个 `budget` 字段都不写**，不猜步数。
- 没有 `nudge` 时不写这个键，避免空串被模型当成“已经收到提醒”。
- 提醒文案固定，不随 provider / 模型变化；改文案只改 `step_budget.rs`。
- 收口回合（`step == max_steps`）的 `remaining` 是 0：它不是探索步，是预算外的一次关闭工具调用（§6）。

## 3. 注入位置

`openai::build_request_body` 在 user 载荷里写 `budget`；system 段（brief + 主系统
提示 + 上下文前缀）不含它。这样做的原因：

- 前缀缓存看的是 system 段，`budget` 每步都变，放在 system 里会在最后两步把
  缓存前缀打断；放 user 段只改这一段，前缀指纹不变。
- Anthropic / Gemini / Bedrock / Responses 的适配器都从同一份 base body 派生
  （`protocol::system_and_user` 取 user 文本），所以四种协议拿到的是同一段提醒。
  `tests/protocol.rs::step_budget_reaches_every_protocol_body` 会核对这一点。

## 4. 接线链路

```text
AgentHost.max_steps（--max-steps，默认 8）
  → TurnContext.max_steps（每轮开始时写入一次）
  → ProviderRequest.max_steps（ProviderModel::proposal 透传）
  → openai::build_request_body → user.budget
```

同一条链上还有一处派生：`ProviderModel::proposal` 读 `TurnContext.max_steps`，`tools_closed` 时把工具表收成 `complete_subtask`（§6）。
`TurnContext.max_steps` 是唯一来源：不要在 `ProviderModel` 上再单独配一个上限，
两份数字会漂移，漂移后提醒就是假的。

## 5. 边界

- **`budget` 字段不是闸门**：它不参与 Admission、不改变 `complete_subtask` 的判定、
  不影响 `TurnOutcome`。它是把宿主已知的步数写给模型看；真正动手的是 §6 的收口回合。
- **不保证模型照做**：提醒是输入，不是结果；模型仍然可以空转到上限。是否改善
  要看评测里 `completion_only` 的比例，不能拿“加了提醒”当完成率提升的证据。
- **不抢探索步**：上限 N 仍然给满 N 个能开工具的步；收口回合是额外的一次调用，用尽仍判失败（`limit`）。
- **不重算历史**：`remaining` 只按当前 `step` 与 `max_steps` 算，不读会话日志，
  续跑时由宿主把 `start_step` 带进来。
- **不覆盖子智能体**：子智能体各自有 `max_steps`，各自的 `TurnContext` 里写各自
  的预算；父轮预算不会外溢。

## 6. 收口回合：预算之外的一次关闭工具调用

探索步是 `0..max_steps`（共 N 步，工具照常开着）。如果到第 N 步还没提交完成声明，
宿主再做**一次**预算之外的调用：`step == max_steps`，工具关闭。这一次不是探索步，
不占预算，只用来让模型把话说清楚。

| 位置 | 行为 |
| --- | --- |
| `ProviderModel::proposal` | 工具表只留 `complete_subtask`，别的工具不再出现 |
| `openai::build_request_body` | `budget.remaining = 0`、`budget.tools_closed = true`，`nudge` 换成“收口回合，工具已关闭” |
| `AgentHost` 的循环 | 模型仍发别的工具调用**且没有完成声明**时，宿主不执行、也不记假回执，直接以 `StepLimit` 收尾；同一提案里带 `complete_subtask` 的照常执行再裁决 |

为什么这样做：最后一步跑出来的工具结果，模型永远看不到（循环到上限就结束），
执行它只是白花一次副作用；把这次调用换成“必须表态”，才能把 `completion_only`
（空转到上限）变成可判定的完成声明或明确的卡点。**不抢探索步**是硬约束：
上限 N 仍然给满 N 个能开工具的步，收口调用是额外的一次。

判据只有一份：`step_budget::tools_closed(step, max_steps)`（`step >= max_steps`）。
三处必须同时改，否则会出现“请求说工具关了、宿主还在执行”或反过来的假一致。

代价写在明面上：只有“上限内没交声明”的轮次会多一次模型调用；正常收口的轮次
一次都不多。`TurnMetrics.steps` 会记成 N+1 次模型调用，`step_budget_used_bp` 封顶 100%。
## 7. 复算

```bash
cargo test -p trit-host --lib step_budget
cargo test -p trit-host --lib openai::tests::step_budget
cargo test -p trit-host --lib openai::tests::final_step_budget_marks_the_tools_closed
cargo test -p trit-host --lib provider::tests::final_step_exposes_only_the_completion_tool
cargo test -p trit-host --test turn tools_are_closed_on_the_last_step
```

第一条覆盖边界（上限为 0、越界、末两步才提醒、JSON 形状、`tools_closed`）；
中间三条覆盖“协议层字段不丢”“模型层收口回合只留收尾工具”；最后一条覆盖
“宿主真的不执行最后一步的工具调用”。
