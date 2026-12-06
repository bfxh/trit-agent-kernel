# 前端开发指南

面向接入 `trit-host serve` 的前端工程师。本文只写**代码里实际存在**的东西；凡是文档写了但代码没有的，都单独标出来，避免照着文档写完发现跑不通。

所有行号对应 `fix/audit-99`（`a2a7adc`）。

---

## 0. 先看这一条：现在起出来的服务不会回话

`trit-host serve` 走的是 `SessionApiServer::bind`（`crates/trit-host/src/bin/trit-host.rs:3655`），内部调用 `bind_with_driver(..., None)`（`session_api.rs:175-181`）。`run_serve` 的参数表（`trit-host.rs:3580-3609`）里**没有任何 driver 开关**。

后果：

- `POST /api/chat` 永远走「无 driver」分支（`session_api.rs:834-864`），返回 `202 {accepted:true, msg_id:<用户消息 id>}`，**没有 `usage` 字段**。
- **永远不会出现 `message_new` 且 `role=model` 的事件。**
- `GET /v1/session/status` 的 `driver` 字段恒为 `false`。

这与 `docs/API-SESSION-LIBRARY.md:228-267`（描述带 `usage` 的 202）和 `docs/AGENT-TASKS/B-INTERACTION-MODEL-HANDOFF.md:29`（「`/api/chat` 已能跑交互模型」）矛盾。**以代码为准。**

前端必须把 `driver` 当成能力开关：

```
GET /v1/session/status → { driver: false }
  → 聊天框只显示「消息已入队」，不做「等模型回复」的 UI
GET /v1/session/status → { driver: true }
  → 才订阅 SSE 等 message_new(role=model)
```

在内核补上 driver 之前，前端能做的只有「会话 + 任务 + 冲突 + 消息」的只读展示加消息入队。

---

## 1. 起服务

```bash
cargo run -p trit-host -- serve --workspace <dir> \
  [--bind 127.0.0.1:8787] \
  [--token <t>] \
  [--origin <url>] \
  [--libraries <json>] \
  [--no-store] [--once] \
  [--max-connections N] [--chat-limit N] \
  [--machines <machines.json>] [--agent-cache-ms N]
```

| 参数 | 默认 | 说明 |
|---|---|---|
| `--bind` | `127.0.0.1:8787` | 非 loopback 直接启动失败（`serve.rs:123-138`） |
| `--token` | 无 | **不传就是本机任意进程可读写全部会话**，见 §7 |
| `--origin` | 无 | CORS 白名单 |
| `--libraries` | 无 | `library_id → LibraryRef` 解析表；不给就只能用内联 `library` 对象 |
| `--no-store` | 关 | 关闭会话落盘（默认落 `<workspace>/.agent/session-library`） |
| `--max-connections` | 128 | 超限直接 503 `server_busy`（`session_api.rs:40,299`） |
| `--machines` | 无 | 不给则 `GET /api/agents` 恒 503 `agent_sync_unconfigured` |

**token 没有签发端点。** 只能由使用者启动时手填，或从启动脚本/环境读。

### Windows 注意

- HTTP 响应体是 UTF-8 JSON，`fetch` 读没问题。
- **但服务端日志和 CLI stdout 在 cp936 控制台下会乱码**（`session_api.rs:928` 的 `eprintln!("对话驱动失败：{error}")`）。不要把 CLI stdout 当数据源。
- 仓库文档里没有针对中文 Windows 控制台编码的指引（`docs/PLATFORM-SUPPORT.md` 只声明 Windows x86_64 在 CI `test` job 里支持）。

---

## 2. 鉴权与跨源

固定顺序（`serve.rs:144-172`）：`ServeConfig::validate` → `Host` 头 → `Origin` → `Authorization`。

- `Host` 必须与 bind 的 loopback `host:port` 匹配，端口必须纯数字（`API-SESSION-LIBRARY.md:359-362`）。
- `Origin` 只接受 `http` scheme（`serve.rs:299-309`）。非法 Origin 连 `Access-Control-Allow-Origin` 都不回写（`session_api.rs:1159-1161`）。
- Bearer 值逐字节常数时间比较，scheme 大小写不敏感（`serve.rs:328-346`）。**token 只出现在 `Authorization` 头**，不要放 URL。
- CORS 预检只放行 `GET, POST, OPTIONS` 与 `Authorization, Content-Type`，`Max-Age: 600`（`session_api.rs:1202-1214`）。

错误体统一形状：`{"code": "...", "message": "..."}`（`session_api.rs:1197`）。

| status | code |
|---|---|
| 400 | `invalid_request` / `bad_request` |
| 401 | `unauthorized` |
| 403 | `forbidden`（含跨源） |
| 404 | `not_found` / `session_not_found` / `library_not_found` |
| 405 | `method_not_allowed` |
| 408 | 读超时（`session_api.rs:369`） |
| 409 | `session_exists` / `same_library` |
| 413 | body 超 256 KiB（`session_api.rs:33,425`） |
| 429 | `rate_limited` / `too_many_sessions` |
| 431 | 请求头过大（`session_api.rs:366`） |
| 500 | `agent_sync_failed` |
| 502 | `chat_failed` |
| 503 | `server_busy` / `agent_sync_unconfigured` |

---

## 3. 路由全表

唯一事实源 `serve.rs:178-192`（子路由 `204-218`）。

| method + path | 处理 | 流式 |
|---|---|---|
| `GET /health` | `session_api.rs:504` | 否 |
| `GET /v1/session/status` | `session_api.rs:573-595` | 否 |
| `POST /v1/turn` | 归一为 `ApiChat`（`:499`） | 否 |
| `GET /v1/events` | `stream_sse_all`（`:1019,1317-1365`） | **SSE** |
| `POST /api/session` | `:596-676` | 否 |
| `POST /api/chat` | `:792-1011` | 否 |
| `GET /api/agents` | `:505-570` | 否 |
| `GET /api/session/{id}` | `:677-683` | 否 |
| `GET /api/session/{id}/status-full` | `:785-791` | 否 |
| `GET /api/session/{id}/stream` | `stream_sse`（`:1012-1018,1258-1314`） | **SSE** |
| `POST /api/session/{id}/switch-library` | `:684-756` | 否 |
| `POST /api/session/{id}/review-setting` | `:757-784` | 否 |

### `GET /v1/session/status`

```json
{ "ok": true, "count": 2, "driver": false, "store": true,
  "sessions": [ { "session_id": "s1", "primary_library_id": "lib-a", "review_enabled": false } ] }
```

**无分页、无删除、无归档、无重命名接口。** 前端侧栏只能列出来。

### `POST /api/session`

请求体二选一（`session_api.rs:613-652`）：

- `session_id`（必填，1..=128 字符，不含控制字符，`valid_session_id` `:1033-1037`）
- `library`（完整 `LibraryRef{id,name,type,version}`，四字段均非空，`session_library.rs:19-25`）**或** `library_id`（string，走 resolver）

响应 201：`{session_id, primary_library, review_enabled, library_switch_history}`（`:1023-1031`）。**不含 tasks / conflicts / messages。**

副作用：立即 publish 一条 `state_update{tasks: []}`（`:669-672`）并落盘。

### `GET /api/session/{id}` 与 `status-full`

- `GET /api/session/{id}`：只有上面那 4 个字段。
- `GET /api/session/{id}/status-full`：`{session_id, primary_library, review_enabled, current_tasks, conflicts, context_miss_list, messages}`（`session_library.rs:611-621`）。

**`status-full` 缺 `audit`、`library_switch_history`、`context_sources`** —— 这三个字段在 `SessionLibraryState` 里存在（`session_library.rs:257-273`），但没有出口。审计日志（`AuditEntry`，上限 200 条）前端读不到。

### `POST /api/chat`（`/v1/turn` 同）

请求体：`session_id` + `content`（trim 后非空，≤ 8000 字符）。**其它字段一律忽略** —— `library` / `history` / `items` / `facts` 由服务端从会话状态构造（`:878-893`）。

限流：按 `session_id` 30 次 / 60 秒（`:42-43`），超限 429 `rate_limited`。同会话串行闸门，锁序固定「闸门 → hub」（`:830-832`）。

响应：
- 有 driver：202 `{accepted:true, msg_id:<模型消息 id>, usage:{chat, detector}}`；模型失败 502 `chat_failed`，**但用户消息已落库不撤回**（`:897-931`）。
- 无 driver：202 `{accepted:true, msg_id:<用户消息 id>}`，无 `usage`。

> `msg_id` 在两种 202 里语义不同（用户 id vs 模型 id）。前端不要拿它当「模型回复 id」用。

**无幂等语义。** `POST /api/chat` 重试会重复落一条用户消息（`:909-921`），前端必须自己防重（`X-Trit-Idempotency` 只存在于 `remote_serve.rs` / `remote_ledger.rs`，serve 的 12 条路由都不认）。

### `POST /api/session/{id}/switch-library`

请求体 `target_library_id`（非空）。200 返回完整 `session_json`。
副作用（`session_library.rs:343-394`）：清空 conflicts、把 running 任务置 `interrupted`、保留 `context_miss_list`、写 `SwitchRecord`。
`403 library_switch_forbidden` **不可达** —— `LibraryError::Forbidden` 有定义（`session_library.rs:220/229/238`）但 `switch_library` 只构造 `SameLibrary`。

### `POST /api/session/{id}/review-setting`

请求体 `review_enabled`（bool，非布尔直接 400）。200 返回 `session_json`。

### `GET /api/agents`

返回 `GlobalAgentSnapshot`（`agent_sync.rs:58-84`）：

```json
{ "schema": "trit.agent-sync.v1", "total": 0, "active": 0,
  "records": [ { "machine_id": "...", "kernel_epoch": 1, "record": {...} } ],
  "machines": [ { "machine_id": "...", "kernel_epoch": 1, "endpoint": "...",
                  "ok": true, "error": null, "record_count": 0, "active": 0, "quota": {...} } ] }
```

`record` = `RemoteAgentRecord{agent_id, parent_id, depth, tier, task, parent_external, state, finished_seq}`（`remote_agent_tree.rs:218-233`），`state ∈ running/completed/failed/aborted/deferred`。

**无分页、无过滤** —— 65k 记录会一次性返回。默认缓存 5 秒（`:59`），`--agent-cache-ms 0` 关闭。`machines[*].error` 对外脱敏成中文简述（`:1039-1048`）。

**远端机自己的端点前端不能直连** —— 远端一律拒绝带 `Origin` 的请求（403，`remote_serve.rs:1909-1915`），只能经主机的 `/api/agents`。

---

## 4. SSE 协议

### 帧格式

```
id: <u64>\nevent: <name>\ndata: <json>\n\n
```

- 连接建立先写 `: connected\n\n`（`session_api.rs:1367-1380`）。
- 心跳是注释行 `: ping\n\n`，15 秒一次（`SSE_HEARTBEAT` `:34`）。
- 重连提示是 `: reconnect; fetch <status_full_path>\n\n`。
- `event` 名来自枚举 tag，**固定 5 个**；`data` 经 `serde_json::to_string` 转义 `\n`，**不会有行注入**（测试 `payload_with_newlines_stays_on_a_single_data_line` 锁死）。

### 事件全集（`session_library.rs:188-210`）

| event | 载荷 |
|---|---|
| `library_changed` | `session_id`, `library: LibraryRef` |
| `state_update` | `session_id`, `tasks: [LibraryTask]` |
| `conflict_change` | `session_id`, `conflicts: [Conflict]` |
| `miss_detect_update` | `session_id`, `items: [ContextMissItem]` |
| `message_new` | `session_id`, `message: ChatMessage` |

数据结构：

- `LibraryTask{task_id, status, desc, progress: Option<f64>, start_at}`（`:60-66`）
  `TaskStatus ∈ idle/loading/indexing/retrieving/validating/merging/syncing/interrupted/error`（`:46-56`）；`interrupted` **只由切库产生**。
- `Conflict{conflict_id, type, level, target_library_id, message, created_at, resolved}`（`:90-99`）
  `type ∈ data/schema/version/reference/duplicate`；`level ∈ info/warning/error`。
  **「是否阻断」由前端按 level 决定，判定规则内核没给**（`session_library.rs:79`）。
- `ContextMissItem{item_id, title, source_library_id, attend_status, reason}`（`:112-118`），`attend_status ∈ attended/partial/missed`。
- `ChatMessage{msg_id, role, label, content, ref_item_ids}`（`:151-157`）
  `role ∈ user/model/system/tool`；`label ∈ user/model/system/tool/missed_remind/review_inject`。**label 是前端配色键，后端不传色值。**

时间戳一律毫秒 `u64`。

### 顺序与可靠性 —— 这段决定前端架构

- 顺序：`/api/chat` 先 publish 用户消息（`:920`），调模型后一次性 publish `[model_event, miss_event, (review_event)]`（`:971-1002`）。一轮对话最多 4 条事件，`review_inject` 一定在 `miss_detect_update` 之后。
- **`id:` 每条连接从 0 开始自增**（`:1275-1276,1291`），与 `API-SESSION-LIBRARY.md:217` 声称的「单调序号便于去重」矛盾。**不能拿 `id` 做全局去重或断点续传。**
- 订阅者缓冲 256（`session_library.rs:637`），**缓冲满或订阅者已断开时事件被直接丢弃**（`:712-730`），不补发、不报错。
- 服务端**没有** `Last-Event-ID` / cursor / epoch 恢复。重连只能整拉 `status-full`。
- 单条 SSE 最长 10 分钟（`:57`），到期发 `reconnect_hint` 后关闭；全局最多 32 条（`:55`）；会话不存在直接不占名额（`:1012-1014`）。
- 客户端断开服务端不做补偿（无 in_doubt 回执，无 TurnCancelled 语义 —— 那些在 `SessionEvent` JSONL 里，不在 SSE 上）。

### 前端必须采用的策略

> **SSE 当提示，`status-full` 当快照。收到任何事件都整拉一次 `status-full`。**

因为：① `id` 不可去重；② 溢出静默丢事件；③ 快照本身不完整（缺 `audit` 等）。这个策略性能上不划算，但目前是唯一正确的做法。

---

## 5. 状态机

代码里实际存在的状态机只有两个，都很窄。

### 任务状态（`session_library.rs:46-56`）

```
idle / loading / indexing / retrieving / validating / merging / syncing / interrupted / error
```

唯一的显式非法转移守卫是切库把所有非终态任务强制置 `interrupted`（`:343-394`）。

- `progress` 可为 `null`，前端要能画「不确定进度」。
- `error` 与 `interrupted` 需要不同呈现：后者是切库副作用，**用户可恢复**。

### 远端 agent 状态（`remote_agent_tree.rs:144-150`）

```
running → completed | failed | aborted | deferred
```

`running` 才占活跃配额；进程重启时残留 `running` 一律降级 `aborted`。

### 会话本身没有生命周期状态机

`SessionLibraryState` 只有 `review_enabled: bool` 和数据集合（`:257-273`），不存在 draft / running / archived 字段。文档里的 `session-index` / `session-archive` / `session-orchestration` / `session-advance` / `session-verify` / `session-dispatch` 都是**独立的库/CLI 模块，不在 serve 的 HTTP 面上**。

---

## 6. UI 该做什么

### 现在就能做（接口齐全）

| # | 界面 | 数据源 | 交互 | 状态覆盖 |
|---|---|---|---|---|
| 1 | 连接/鉴权设置页 | `GET /health`、`GET /v1/session/status` | 填 base URL + Bearer；读 `driver`/`store` 决定能力 | 空 / 401 / 403 跨源 / 503 / 连不上 |
| 2 | 会话创建 | `POST /api/session` | 填 `session_id`，选库（内联 `library` 或 `library_id`） | 400 / 404 `library_not_found` / 409 `session_exists` / 429 `too_many_sessions` |
| 3 | 会话侧栏 | `GET /v1/session/status` | 切换会话 | 空 / 加载 / 503 |
| 4 | 主库卡片 + 切库 | `GET /api/session/{id}`、`POST .../switch-library` | 切库（**会中断任务、清冲突**，需二次确认） | 409 `same_library` / 404 |
| 5 | 任务面板 | `status-full.current_tasks` + SSE `state_update` | 只读 | `interrupted` / `error` 专门样式；`progress` 可空 |
| 6 | 冲突面板 | `status-full.conflicts` + SSE `conflict_change` | 只读；`resolved` 分组；按 `level` 三级配色 | 空 / info / warning / error |
| 7 | 消息流 | `status-full.messages` + SSE `message_new` | 发消息（`POST /api/chat`）；`ref_item_ids` 做引用高亮 | 空 / 发送中 / 429 / 502 / 流中断重拉 |
| 8 | 回看开关 | `POST .../review-setting` + `label=review_inject` 的消息 | 开关；展示自动注入的 review 消息 | 400 非布尔 / 404 |
| 9 | 全局 agent 视图 | `GET /api/agents` | 按 `machine_id` 分组、看 `state` | 503 未配置 / `machines[*].ok=false` 部分失败 / 缓存期旧快照 |

### 需要内核补接口才能做

| # | 界面 | 缺什么 |
|---|---|---|
| 10 | 能力面板（feature 开关） | **无 gate 路由**。`FRONTEND-CONTRACT.md:150` 要求「先取 GateReport 再渲染面板」，但 serve 路由表里没有。只能靠 CLI（`scripts/frontend-contract-check.sh:20-21`）或硬编码 `docs/fixtures/frontend/gate-report.golden.json` |
| 11 | 上下文遗漏面板 | `context_miss_list` **恒空**：`set_context_sources` 只在一处测试里被调用（`session_api.rs:1819`），无路由 |
| 12 | 成本/用量面板 | 累计成本、预算消耗无读接口；`POST /api/chat` 的 `usage` 只在有 driver 时有 |
| 13 | 设置页 | settings 无 HTTP 出口。且键名与 `FRONTEND-CONTRACT.md` §10 不一致（见 §8） |
| 14 | 远端机器产物浏览 | 远端 `GET /agents/<id>/workspace|file|stderr` 存在，但浏览器不能直连（拒 `Origin`），需要主机侧代理端点 |
| 15 | 任务/冲突的写操作 | `upsert_task` / `finish_task` / `add_conflict` / `resolve_conflict`（`session_library.rs:412/433/452/469`）是库函数，无路由。**`state_update` / `conflict_change` 永远不会由前端操作触发** |

### 现在完全做不了

| # | 界面 | 原因 |
|---|---|---|
| 16 | 工具审批弹窗（Ask/Defer） | `ChannelApprover` / `PendingApproval` 是进程内 `std::mpsc`，无 HTTP。前端既不知道「有待审批」，也无法提交批准/拒绝 |
| 17 | 诊断 / 轨迹时间线 | `DiagnosticsReport` 无 HTTP；`TRACE-AND-TIME.md:61` 自己承认「没有 `seq` / `trace_id` / `span_id`，只能靠文件行号排序」 |
| 18 | 证据链 / 审计期刊 | `AuditEntry` 存得整整齐齐（上限 200 条，`session_library.rs:278`）但没有出口 |
| 19 | 「为什么工具被拒绝」 | 拒绝原因在进程内；`FeatureGate` 只给 `LockReason.code`，且 gate 本身无 HTTP |
| 20 | 扩展 / MCP 管理 | `mcp_http.rs` / `port_bridge.rs` 无 serve 路由 |

---

## 7. 联调时的坑

1. **默认无 token。** 不传 `--token` 时本机任意进程可枚举全部 session_id、读完整 transcript、刷模型预算（`bin/trit-host.rs:3648` 默认 `auth: none`）。联调也建议传。
2. **一连接一线程。** SSE 长连接会占满线程配额（`--max-connections` 默认 128）。前端多标签页/多流会互相挤，超限 503 `server_busy`。
3. **`/v1/events` 不按会话过滤**（`session_api.rs:1019`），会收到所有会话的事件。要按 `session_id` 自己过滤。
4. **限流**：chat 按 `session_id` 30 次 / 60 秒。
5. **`status-full` 每次 chat 都会全量重写磁盘**（`session_api.rs:1137-1149`）。别在循环里高频轮询。
6. **`scripts/frontend-contract-check.sh` 验的是内核侧，不验任何 HTTP 面** —— 它跑 `frontend_contract` / `frontend_scale` / `frontend_gate` golden / `turn` / `permissions` 五条测试，通过它不代表前端能跑通。

---

## 8. 文档与代码不一致清单

前端照现有文档写会踩的坑：

| 项 | 文档 | 代码 |
|---|---|---|
| `/api/chat` 产生模型回复 | `API-SESSION-LIBRARY.md:228-267` 描述带 `usage` 的 202 | serve 恒无 driver，见 §0 |
| SSE `id` 可去重 | `API-SESSION-LIBRARY.md:217`、`B-INTERACTION-MODEL-HANDOFF.md:71` | 每连接从 0 重置 |
| 「先命中先返回」 | `FRONTEND-CONTRACT.md:40` | `resolve_feature` 把 `frontend_api_too_old` 和 `frontend_feature_missing` **一起** push（`frontend_compat.rs:414-424`），golden 夹具确认两者并存。**按「只显示第一条 reason」实现会漏信息** |
| notice 去重 | `FRONTEND-CONTRACT.md:133` 说进程内去重 | `FeatureGate` 无状态（`frontend_compat.rs:334-352`），每次 resolve 都重新产出全部 notices |
| 未知 feature | — | 循环依赖 / 未知 spec 的 feature 会 early return 且**不插入 `decisions`**（`frontend_compat.rs:395-410`），从 `GateReport.features` 里彻底消失。遍历 features 渲染开关时这些 id 会静默缺失，必须用 GateReport 之外的能力清单兜底 |
| settings 键名 | `session.workers` | `concurrency.workers`（`settings.rs:46-51`） |
| settings 键名 | `diagnostics.show_background_tasks` | `diagnostics.background_tasks`（`settings.rs:79-84`） |
| settings 字段 | `FRONTEND-CONTRACT.md:191-193` 的 `provider.connect_timeout` / `provider.model_aliases` / `download.command` | `Settings` 里**没有**（`settings.rs:23-33` 只有 `schema/startup/concurrency/budget/cost/browser/diagnostics/recording`），只能走环境变量 |
| settings 字段 | §10 没写 | 代码有 `recording.verification_signals`（`settings.rs:86-93`） |
| `GET /health` | 只在测试覆盖段 `:395` 出现，没进端点表 | 有（`serve.rs:179`） |
| `GET /api/agents` | `API-SESSION-LIBRARY.md` 完全没提 | 有（只在 `docs/SUBAGENTS.md:211-217` 描述） |
| 限额常量 | 全部未文档化 | `MAX_SSE_STREAMS=32`、`SSE_MAX_LIFETIME=10min`、`MAX_SESSIONS=1024`、`MAX_TRACKED_SESSIONS=4096`、`MAX_CHAT_CONTENT_CHARS=8000`、`MAX_SESSION_ID_CHARS=128`、`DEFAULT_MAX_CONNECTIONS=128`（`session_api.rs:33-59`） |
| 错误码 | `429 too_many_sessions`、`408`、`413`、`431`、`502 chat_failed`、`500/503 agent_sync_*` 在 docs 里 grep 不到 | 全部存在 |
| 幂等头 | — | `X-Trit-Idempotency` / `X-Trit-Lease` / `X-Trit-Lease-Lost` / `X-Trit-Deadline-Exceeded` 只存在于 `remote_serve.rs` / `remote_ledger.rs`，serve 的 12 条路由**没有任何**幂等/重试语义 |

另外：`settings` 走 `get`/`set` 点路径（`settings.rs:229-260`），**未知 key 直接报错**，且同样没有 HTTP 出口。

---

## 9. 技术栈

`docs/TECH-STACK-POLICY.md` 与 `docs/agent-tech-stack-policy.json` **对前端没有硬约束** —— 政策核心是「技术栈跟随项目，不跟随模型偏好」，作用域是「agent 产出的代码」；仓库里根本没有前端工程（`crates/*` 全是 Rust），JSON 里也没有 `frontend.framework` / `ui_library` / `build_tool` 字段。

`skills/` 下 5 个技能包都只是 prompt 规范，不是可执行规则：

| 目录 | 是什么 | 可复用规则 |
|---|---|---|
| `antfu-skills/` | Vue 生态工程规范 | **唯一带硬性技术选型**：限定 Vue / Nuxt / Vite / Pinia / Vitest / UnoCSS / VueUse；TypeScript + `<script setup lang="ts">`；用 `shallowRef`；状态走 Pinia；能用 VueUse 就不自己写 |
| `design-taste-frontend/` | 前端视觉品味基线 | 3 个旋钮 `DESIGN_VARIANCE` / `MOTION_INTENSITY` / `VISUAL_DENSITY`，默认 8 / 6 / 4 |
| `impeccable/` | 设计评审/改造工作流 | 4 模式 `create/revise/review/redesign`；问题分级 P0–P3；7 个评审维度 |
| `ui-ux-pro-max/` | 方案选型流程 | 8 步选择顺序；UX 优先级固定 `a11y → interaction → performance → responsive` |
| `de-ai-ui/` | 「去 AI 味」视觉规范 | 先写一句 Design Read；3 个旋钮；**明令禁止**紫色渐变、Inter 字体、emoji 图标 |

选 Vue 生态则 `antfu-skills` 直接适用；选 React 则它不可复用，其余四个仍适用。

---

## 10. 建议的前端落地顺序

1. **先做连接页 + 会话侧栏 + `status-full` 快照渲染**，把 `driver` 能力判断接上。这一步不依赖任何待补接口。
2. **接 SSE，用「收到事件就整拉 status-full」的保守策略**。不要试图用 `id` 去重。
3. **任务面板 + 冲突面板 + 消息流**，全部只读。
4. **切库**（带二次确认，因为会中断任务、清冲突）。
5. **全局 agent 视图**（需要 `--machines`）。
6. 剩下 10 项等内核补接口。**不要先做 UI 再等接口** —— 审批、证据链、诊断、设置这四块目前一行代码都写不出来。

同时建议前端把下面这些提给内核侧排期：`GET /api/gate`（能力协商）、`status-full` 补 `audit`/`library_switch_history`/`context_sources`、SSE `id` 改成全局单调或加 `Last-Event-ID`、`serve` 接上 chat driver。
