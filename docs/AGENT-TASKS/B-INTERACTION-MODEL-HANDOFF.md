# 前端交接：交互模型与会话状态面板（B 包）

A 包（[A-FRONTEND-HANDOFF.md](A-FRONTEND-HANDOFF.md)）解决“内核能力门禁 + 三态渲染”；
B 包解决“两条模型线分工、会话状态面板、消息着色、注意力分级与回看”。
后端只产出**事实与事件**，渲染与交互归前端。

## 0. 一句话契约

干活模型只产出事实，交互模型只解释事实；两者在消息层拼接，状态由事件流驱动，
提醒按“是否必须打断”分级。

## 1. 两条模型线必须分开

| 维度 | 干活模型（worker） | 交互模型（interaction） |
| --- | --- | --- |
| 输入 | `TaskBrief` + `TurnContext` + 工具回执 | 重放的会话事件 + 用户消息 + 事实块 |
| 输出 | `Proposal`（`tool_calls` / `completion` / `text` / `reasoning`） | 面向用户的话术、澄清问题、提醒建议 |
| 禁止 | 不写用户话术、不做产品化解释 | 不改写数字 / 路径 / 判定；不发起工具调用 |
| 落盘 | `SessionEvent::Proposal { text, reasoning }` | 前端消息表，建议标 `source: interaction` |

一条用户可见消息由三段拼成，顺序固定：

1. **事实块**（后端渲染，结构化）：判定、步数、改动路径、门链结论、取消原因。
2. **话术**（交互模型）：只解释事实块，必须能回指事实块里的字段。
3. **状态行**（前端生成）：主库 / 工作库 / 当前阻塞。

冲突处理：话术与事实块不一致时，以事实块为准，并在消息上标注“话术与事实不一致”，
不得静默采用话术。

## 2. 事件源（不要轮询）

| 事件 | 前端用途 |
| --- | --- |
| `TurnStarted { task, objective, max_steps }` | 状态行：开始、目标、预算 |
| `Proposal { step, text, reasoning, usage }` | 流式文本；`reasoning` 折叠展示 |
| `ToolRequested { step, request }` | “正在处理”的文件 / 命令 |
| `ToolCompleted { step, outcome }` | 回执徽标（passed / in_doubt） |
| `PlanPatched` | 计划变更提示（state 级） |
| `ContextCompacted { dropped, truncated, dropped_chars, truncated_chars }` | “未纳入上下文”计数（见 §6） |
| `ContextFreshnessRecovered` | 上下文恢复提示（trace 级） |
| `CompletionClaimed` / `Judgment` | 结论徽标（Proved / Refuted / Neither） |
| `TurnFinished { steps, complete, metrics }` | 收口、效率指标 |
| `TurnCancelled { step, reason }` | 收口为“已取消”，不弹窗 |
| `GateChain { phase, status, blocked, failed_at }` | 阻塞原因与失败阶段 |

断线重连后从 `session.jsonl` 回放补齐，不要增量轮询。

## 3. 会话状态面板

固定头部（左对齐，单行）：

```
主库：<repo>          会话：<id>          工作库：<worktree>
```

下方实时区（最多 5 条，超出滚动）：

- 当前任务与步数预算（来自 `TurnStarted`）
- 正在处理的路径 / 命令（来自 `ToolRequested`）
- 阻塞：待审批、门链 blocked、已取消（三者同时出现时按“审批 > 门链 > 取消”排序）
- 最近一次判定（来自 `Judgment`）

颜色：状态用中性色，阻塞用高对比色，**不闪动**。

后端现状：

- `Session` 目前没有 `repo` / `worktree` 字段，需后端补 `SessionMeta`（见 §8）。
- 跨库冲突目前没有事件；前端可先用“同一路径被两个任务写入 + 门链失败”推导，
  标注为“推断”，不要当事实展示。

## 4. 消息着色

| token | 含义 | 默认呈现 |
| --- | --- | --- |
| `worker.fact` | 事实块 | 正文色，等宽数字 |
| `interaction.text` | 交互话术 | 次级正文色 |
| `system.state` | 运行 / 重试 / 取消 | 中性灰 |
| `system.blocking` | 审批 / 缺输入 / 不可自愈失败 | 高对比 |
| `system.trace` | 工具日志 / 心跳 | 弱化，可折叠 |
| `muted.notice` | 已折叠 / 被忽略的提醒 | 低对比 + 计数 |

颜色只表达**来源**，不表达对错；主题（浅色 / 深色 / 高对比）可切换，语义不变。

## 5. 注意力分级（核心）

| 级别 | 例子 | 呈现 | 是否打断 |
| --- | --- | --- | --- |
| blocking | 权限审批、缺用户输入、无法自愈的失败 | 一条请求一个卡片 | 是，必须答 |
| state | 运行中、重试、取消、切库、计划变更 | 状态栏 | 否 |
| trace | 工具日志、心跳、上下文恢复 | 折叠区 | 否 |

规则：

1. 同一 `call_id` 只提醒一次；答完即消。
2. 重试**不重复弹**；连续失败合并为一条“连续 N 次失败，最后一次原因”。
3. 每分钟最多 1 条 blocking，超出的排队并显示“还有 N 条待处理”。
4. 默认只弹 blocking；state / trace 一律不弹。
5. 提醒卡片必须带“稍后处理”，但 blocking 未答时回合保持等待，不得自动放行。

## 6. “模型哪些没注意”

数据源：

- `ContextCompacted` 的 `dropped` / `truncated` / 字符数
- `assistant_history` 上限：最近 **8 步**、单条 **4096 字符**（当前无截断事件，见 §8）
- 前端侧的未读事件计数与被折叠的提醒数

展示：消息旁徽标“未纳入 N 条 / N 字符”，点开列出被丢弃条目的时间与来源。

回看：用户勾选一段上下文 → 前端发起“让交互模型回看这段”，后端把该段作为补充上下文
注入**交互模型**；不得注入 worker 的 `TurnContext`（会污染干活判定）。

## 7. 验收（每条可被前端自测）

1. 回放一份 `session.jsonl`：面板显示主库、工作库、当前任务、最近判定。
2. 注入 3 条连续审批：只弹 1 条，其余显示“还有 2 条”。
3. 同一 `call_id` 重复事件：只出现一次提醒。
4. 注入 `ContextCompacted { dropped: 3 }`：消息出现“未纳入 3 条”徽标。
5. 取消回合：状态行变“已取消”，不出现 blocking 卡片。
6. 切换主题：`worker.fact` / `interaction.text` / `system.blocking` 的语义不变。

## 8. 后端待补（按优先级，前端不要自行实现）

1. `SessionMeta { repo, worktree }` 写入 `session.jsonl` 头部。
2. `HistoryTruncated { steps, chars }` 事件：`assistant_history` 截断时发出。
3. `RepoConflict { repo, paths, tasks }` 事件：跨库 / 同路径并发写。
4. `interaction_context(session_id, range)` 接口：为“回看”注入交互模型。
5. 提醒预算与去重由前端实现，后端只保证事件不丢、不重排。

## 9. 禁区

- 不得把交互话术写进 worker 的 `TurnContext`。
- 不得用颜色表达“对 / 错”。
- 不得在前端反推内核能力（回到 A 包与 `frontend_gate`）。
- 不得把多条 blocking 合并成一条，导致用户漏答。
