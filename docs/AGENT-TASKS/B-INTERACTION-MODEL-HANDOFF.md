# 前端交接：会话主库与库状态面板（B 包）

A 包（[A-FRONTEND-HANDOFF.md](A-FRONTEND-HANDOFF.md)）解决“内核能力门禁 + 三态渲染”。
B 包解决“会话固定主库（可中途切换）、左侧库名与实时状态、冲突与遗漏展示、收尾自动回看开关”。

**字段与事件以 [API-SESSION-LIBRARY.md](../API-SESSION-LIBRARY.md) 为准**，本文件只讲前端怎么用。

## 1. 后端已经交付什么

- `crates/trit-host/src/session_library.rs`：会话主库状态机 + 多会话注册与事件广播
  - 绑定主库、中途切换（校验 → 记录历史 → 清空冲突 → 中断任务 → 保留遗漏 → 审计）
  - 任务可并行（`task_status` 九态，含 `interrupted`）
  - 冲突：类型 × 等级 × 目标库 × 是否解决；解除即从活动列表移除，按等级排序
  - 消息：`role` + `label`，只给标签键，不给色值
  - 遗漏清单：`attended / partial / missed` + 判定理由
  - 回看注入决策：去重（跳过已在上下文里的条目）→ missed 优先 → 预算截断
  - 全量状态 JSON 与审计日志；`SessionLibraryHub` 订阅/发布（断开的订阅者自动清理）
- `crates/trit-host/src/serve.rs`：六条 `/api/session` 路由与 `/api/chat` 的路由决策
- `crates/trit-host/src/session_api.rs`：HTTP/SSE 服务端（最小 HTTP/1.1、一连接一线程、CORS 预检）
- `crates/trit-host/src/session_detector.rs`：检测请求、提示词、宽容解析、校验与模型调用（`run`）
- `crates/trit-host/src/session_library_store.rs`：按会话落盘与恢复（原子写、schema 校验）；服务端 `enable_store(dir)` 启动恢复 + 变更后写回
- `crates/trit-host/src/session_stream.rs`：SSE 帧编码（id / event / data、心跳、重连提示）

- `crates/trit-host/src/session_chat.rs`：会话驱动（交互模型）；`ProviderChatDriver` = system + 最近历史 + 本轮输入 → 一次 completion → 语义检测
- `crates/trit-host/src/session_tool_turn.rs`：工具回合（干活模型）；`SessionToolTurnRunner` 包装 `Session::run_turn`，只回事实摘要
- `SupervisorChatDriver`：双模型组合——先跑工具回合，再让交互模型解释事实并检测

工具回合已接通：需要工具时由干活模型跑 `Session`，交互模型只解释事实、不改写结果。
`/api/chat` 已能跑交互模型并落消息、检测、回看。
前端现在就可以按契约做静态渲染与 SSE 客户端。

## 2. 左侧面板

固定文案由后端下发，前端不拼：

```
本会话主库：{primary_library.name}
```

下方两块，最多各 5 条，超出滚动：

1. **任务**：`status` 文案 + 可选进度；多任务并列，不要只显示第一条。
2. **冲突**：按 `level` 排序（error → warning → info），同组按 `created_at`。
   - `error` 用高对比样式并可阻断动作；
   - `warning` 提示但可继续；
   - `info` 弱化，可折叠。
   - 是否阻断由**前端**按等级决定，后端只给事实。

切库成功后：名称整体替换、冲突区清空、旧任务显示 `interrupted`，不做淡出动画以免误读为“完成”。

## 3. 消息与配色

- 消息只带 `label`：`user` / `model` / `system` / `tool` / `missed_remind` / `review_inject`。
- 色值全部在前端主题表；换主题只改本地映射，不请求后端。
- 颜色只表达**来源**，不表达对错；`missed_remind` 与 `review_inject` 需要可点击的
  `ref_item_ids`，点了定位到对应上下文条目。
- `reasoning` 之类推理内容默认折叠，不占主视线。

## 4. 遗漏面板与回看

- 遗漏面板直接渲染 `context_miss_list`；`reason` 是后端语义判定的理由，前端只展示。
- 面板按 `attend_status` 分组：`missed` 在前，`partial` 其次，`attended` 可隐藏。
- 回看开关是**会话级**的：勾选 → `POST review-setting` 回写；刷新后以 `GET /api/session/{id}` 为准。
- 回看由后端在收尾链路自动触发，前端**不得**提供“立即回看”按钮，也不参与注入。

## 5. 推送与兜底

- 订阅 `GET /api/session/{id}/stream`：`library_changed`、`state_update`、`conflict_change`、
  `miss_detect_update`、`message_new`。
- 只处理增量；**重连后必须先拉 `status-full`**，用全量覆盖本地，再继续消费增量。
- 心跳是注释行，不产生消息；事件 `id` 单调，前端按 `id` 去重。
- 不同会话的事件不共享连接，切换会话要重建订阅。

## 6. 前端职责边界（不要越界）

- 不做语义判定：不判断“模型有没有注意到”、不自己算冲突、不推断遗漏。
- 不自己拼主库文案、不硬编码库名。
- 不定义色值到后端；后端永远不会下发十六进制颜色。
- 不主动触发回看；只维护开关。
- 空数组就显示空态，不用“字段缺失”当空态。

## 7. 验收（前端自测）

1. 给一份 `status-full`：左侧显示主库名、任务列表、冲突列表；空数组显示空态。
2. 切库事件到达：名称替换、冲突区清空、旧任务显示 `interrupted`。
3. 三条冲突（error / warning / info）：排序正确，error 高亮，解除后自动消失。
4. 一条 `missed_remind` 消息：按标签上色，点击 `ref_item_ids` 能定位条目。
5. 换主题：上述语义不变，只有颜色变化。
6. 断开 SSE 再连：先拉全量，状态与断前一致，无重复消息。

## 8. 与双模型的关系

- 干活模型只产出事实（Proposal、工具回执、判定），交互模型只解释事实。
- 本包的面板数据全部来自后端状态机与事件流，**不来自交互模型的话术**。
- 交互话术不得写进干活模型的 `TurnContext`；回看只注入交互侧上下文。

## 9. 相关文档

- 字段与接口：[API-SESSION-LIBRARY.md](../API-SESSION-LIBRARY.md)
- 能力门禁与三态：[A-FRONTEND-HANDOFF.md](A-FRONTEND-HANDOFF.md)、[FRONTEND-CONTRACT.md](../FRONTEND-CONTRACT.md)
