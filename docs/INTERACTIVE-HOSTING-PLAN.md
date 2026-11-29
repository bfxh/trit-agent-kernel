# trit-agent-kernel 外部交互界面完善方案（修订版）

状态：四批已全部落地（2026-11-29）；能力门禁登记与运行手册见 `docs/INTERACTIVE-HOSTING.md` / `docs/FRONTEND-CONTRACT.md` §11
基准：`main` @ `1e506bb`（2026-11-29）
范围：仅 `crates/trit-host`；零新增第三方依赖，遵守 `docs/LIBRARY-STACK.md` 的依赖方向（内核不依赖任何 UI crate）
实施方式：四个批次，每批满足 `docs/MERGE-POLICY.md` §1 的六件套（契约 / 实现 / 测试 / 文档 / 迁移 / 回退）才可合；顺序 1 → 2 → 3 → 4，每批一个中文 commit、一个 PR

> 本修订版与原方案的结构一致，差异集中在三处：
> 1. 批次 3 的「取消」在当前 `main` 上已部分落地，改为「收口补齐」，不再重做检查点；
> 2. 批次 2 的 stream sink 在泛型 `ProviderModel<P>` 下没有运行时特化路径，补上明确设计；
> 3. 取消路径必须同时处理 effect ledger，不能只补 `ToolCompleted(in_doubt)`。
>
> 文中行号以 `1e506bb` 为准；实施时按符号定位，不按行号。

## 0. 与当前代码的差异核对

> 下表锚定 `1e506bb` 的核对结果，保留作历史记录；批次 1–4 已于后续合入，当前状态见 README
> 的「助手文本入账」「流式增量与回合观察」「协作式取消收口」「交互式权限应答」四条。

| 批次 | 原方案假设 | 当前实际（`1e506bb`） | 修订结论 |
| --- | --- | --- | --- |
| 1 助手内容入账 | 未实现 | 确认未实现：`Proposal`(lib.rs:253)、`ProviderResponse`(provider.rs:57)、`SessionEvent::Proposal`(session.rs:36)、`TurnStepRecord`(lib.rs:271)、`TurnOutcome`(lib.rs:552) 均无文本字段；`parse_message`(openai.rs:523) 只读 `tool_calls`；`build_request_body`(openai.rs:347) 只发 system + user；`EmptyProposal`(lib.rs:1128) 只看工具与完成声明 | 保留原设计，补缓存口径验证 |
| 2 流式与观察 | 未实现 | 确认未实现；`provider_stream` 的 assembler 已累积 text/reasoning，但 `finish()`(provider_stream.rs:291) 返回的响应没有字段，文本被丢弃 | 保留，补 sink 泛型方案 |
| 3 协作式取消 | 「`run_turn_inner` 无任何取消检查点」 | **已部分落地**：`AgentError::Cancelled`(lib.rs:35)、`AgentHost::with_cancel`(lib.rs:743)、三处检查点(976 / 1050 / 1194)、`HeadlessConfig.cancel`(1669) 已存在；缺收口语义 | 改为「取消收口补齐」 |
| 4 权限应答 | 未实现 | 确认：`PermissionApprover` 仍是同步 `bool` trait(permissions.rs:103)，无生产实现 | 保留 |

文档侧已确认存在：`docs/FRONTEND-CONTRACT.md` §7/§8、`docs/CONTEXT-ORCHESTRATION.md` §10/§12、`docs/MERGE-POLICY.md` §1/§5、`docs/JSONL-COMPAT.md` §矩阵、`docs/SESSION-INDEX.md` §表结构、`crates/trit-host/tests/agent_policy.rs`。

---

## 1. 批次 1：助手内容入账（数据格式先行）

### 1.1 契约

同版本后加字段，schema 不动（参照 GateChain 先例），字段一律 `#[serde(default)]`：

- `Proposal` 加 `text: Option<String>`、`reasoning: Option<String>`
- `ProviderResponse` 同步加两个字段
- `SessionEvent::Proposal` 加 `text` / `reasoning`
- `TurnStepRecord` 加 `text: Option<String>`（纯内存结构）
- `ProviderRequest` 加 `assistant_history: Vec<AssistantText>`，`AssistantText { step: usize, text: String }`
- `TurnOutcome` 加 `text: Option<String>`（最后一步文本，供无头报告）
- 登记：`jsonl_layout.rs` 的 `SESSION_LOG_LAYOUT.optional` 增加 `event.proposal.text`、`event.proposal.reasoning`；`docs/JSONL-COMPAT.md` 矩阵同步；`documented_matrix_matches_the_code` 必须继续绿

### 1.2 实现

- 非流式解析：`openai.rs` 的 `parse_response` / `parse_message` 读 `message.content` 与 `message.reasoning_content`；`protocol.rs` 的 `anthropic_parse` 与 `gemini_parse` 归一化时保留文本块
- 流式：三个 `finish()` 把累积 text/reasoning 放回响应（Anthropic 需补 reasoning 累积）
- `ProviderModel::proposal` 映射补字段，并透传 `assistant_history`
- `build_request_body`：`assistant_history` 渲染进 user JSON（不进 system，保 system prefix 稳定）；按 `ContextPolicy` 有界截断并保留省略标记
- 回合循环（lib.rs:1020 附近）：事件带上 text/reasoning；`EmptyProposal` 判定放宽为「tool_calls、completion、text、reasoning 全空」；history push 点记入 `TurnStepRecord`
- `resume_turn` 的 `SessionEvent::Proposal` 分支（session.rs:493 附近）重建 `history.text`
- `TurnOutcome::render_markdown`（lib.rs:567）增加「回复」小节

### 1.3 边界

文本只做展示与上下文，**不参与完成裁决**（不进 Ledger、不进证据）；JSONL 落盘全文，体积增长属审计预期。

纯文本回合不触发 `EmptyProposal`，但也**不自动算完成**：它会继续下一步，直到 `completion` 声明或 `max_steps` 耗尽。后者仍是未完成，不是取消。

### 1.4 测试

- 四协议非流式解析 content / reasoning
- DeepSeek 流式 fixture：`crates/trit-host/tests/fixtures/reasonix/streaming/deepseek_stream_stop.sse`（注意实际路径在 `reasonix/streaming/` 下），断言累积文本
- ScriptedModel 纯文本回合（无 tool_calls、无 completion）不报 `EmptyProposal`
- legacy fixture 兼容（缺字段 → 默认值）
- `resume` 重建 `history.text`
- `assistant_history` 进请求 body 的单测（含截断标记）

### 1.5 迁移

旧 JSONL 没有新字段，读为 `None`；旧前端/旧读者忽略新字段即可。无 schema 升级，无数据搬迁。

### 1.6 回退

revert 单个 PR 即可；旧读者不依赖新字段，回退后行为回到「只有工具调用与完成声明」。

### 1.7 需要验证的缓存口径

`assistant_history` 进入 user JSON 后，每步的 user 内容都会变化。项目当前的 `prefix_fingerprint` 来自 context plan（`openai.rs:361-386`），不是整段 prompt 的哈希。实施时必须确认：

- system 段保持稳定（满足 prefix 缓存前提）；
- `assistant_history` 的截断策略不会让上下文计划误判 prefix 变化；
- cache 命中统计的测试要与实际请求体对齐。

---

## 2. 批次 2：流式增量与回合观察

### 2.1 契约

- `ProviderModel::with_stream_sink(Arc<dyn Fn(&ProviderStreamEvent) + Send + Sync>)`
- `AgentHost::with_observer(Arc<dyn Fn(&SessionEvent) + Send + Sync>)`（builder 模式）
- 增量不落账：delta 不写 JSONL，回放以 `Proposal.text` 为准
- 回调无 `Result` 返回：观察方阻塞或失败不改变内核行为，背压由宿主自己的有界队列处理

### 2.2 sink 的泛型设计（原方案缺这一层）

`ProviderModel<P>` 的泛型参数是 `P: Provider`，Rust 没有运行时特化，无法在 `with_stream_sink` 内部判断 `P: StreamingProvider`。两种可行设计：

- **方案 A（推荐）**：把 sink 方法放在带约束的 impl 上：
  ```rust
  impl<P: Provider + StreamingProvider> ProviderModel<P> {
      pub fn with_stream_sink(mut self, sink: Arc<dyn Fn(&ProviderStreamEvent) + Send + Sync>) -> Self { ... }
  }
  ```
  未实现 `StreamingProvider` 的 provider 根本没有这个方法，编译期就能发现问题。
- **方案 B（备选）**：给 `Provider` trait 加默认方法 `complete_streaming(&mut self, request, on_event) -> Result<ProviderResponse, AgentError>`，默认实现调 `complete` 并忽略 `on_event`；`StreamingProvider` 的实现覆盖它。这样所有 `Provider` 都能用，但默认路径不会产生增量。

实施前二选一，写进契约。

### 2.3 实现注意

- `TurnContext` 已 `derive(Eq)`（lib.rs:279），发射器一律放 `ProviderModel` / `AgentHost`，不动 `TurnContext`
- observer 在每条事件「产生」时通知，再（可选）落盘；无 session 时 observer 仍收得到
- 事件顺序契约：`TextDelta*` → `ToolCallDelta*` → `Usage` → `Finish` → `Done`

### 2.4 边界

observer 与 sink 都在调用方线程上执行；内核不提供队列、不做背压、不捕获 panic（panic 会传播，按调用方 bug 处理）。取消令牌不打断回调本身。

### 2.5 测试

- sink 转发顺序
- 无 sink 回退同步路径（行为与批次 1 前一致）
- observer 事件序列与 JSONL 落盘一致
- 无 session 时 observer 仍收到事件

### 2.6 迁移与回退

不配 sink / observer 即旧行为；revert 单 PR 不涉及数据。

---

## 3. 批次 3：取消收口补齐（已部分落地）

### 3.1 现状

当前 `main` 已有：

- `AgentError::Cancelled`（lib.rs:35，无字段）
- `AgentHost::with_cancel(Option<CancelToken>)`（lib.rs:743）
- 检查点三处：步骤开始（976）、模型返回后（1050）、工具批次执行前（1194）
- `HeadlessConfig.cancel`（1669）与 Fleet 注入

缺的是「取消即收口」的完整语义，不是检查点本身。

### 3.2 契约

- **不改** `run_turn*` 签名：沿用 `AgentHost::with_cancel`；`Session::run_turn`（session.rs:707）内部把可选令牌转给 `AgentHost`
- `SessionEvent::TurnCancelled { step: usize, #[serde(default)] reason: Option<String> }`——新增 type 值，旧读者 fail-closed 属有意行为，schema 不动
- `AgentError::Cancelled` **保留无字段**（避免破坏所有既有 match；`step` 由 `TurnCancelled` 事件承载）
- `TurnResume` 增加「该 turn 已取消」的判定结果；`resume_turn` 把 tail 中的 `TurnCancelled` 视同 `TurnFinished`，返回 `None`
- `jsonl_layout` 登记 `event.turn_cancelled.reason`；`docs/JSONL-COMPAT.md`、`docs/SESSION-INDEX.md` 的 kind 清单同步

### 3.3 实现（取消时依次执行）

1. 对已 `ToolRequested`、尚未回执的请求补记 `ToolCompleted { in_doubt: true }`（复用 lib.rs:848 附近的补记逻辑）
2. 对已 `prepare` / `mark_sending` 的效果执行 `ledger.mark_unknown(&attempt)`——**原方案缺这一步**；否则下一轮会把效果当作可派发，违反账本状态机
3. 追加 `TurnCancelled`，回合收口
4. 返回 `Err(AgentError::Cancelled)`

穷尽 match 需要补臂的位置：

- `state_layer.rs` 的 `TurnFinished` 收口（338）——按同款收口，消除 `UnfinishedTurn` 告警
- `session_index.rs` 的 `describe()`（280/301）——kind 记为 `turn_cancelled`
- `session_scan.rs` 的 `open_turn` 处理（493）——`TurnCancelled` 置 `open_turn = false`
- `context_projection::replay()` 已有 `_ => {}` 通配（约 310 行），无需改动
- `session_verify.rs` 不按事件类型分支（按记录/子记录比对），无需改动；但需补一条「含 TurnCancelled 的会话仍能通过校验」的用例

### 3.4 CLI

`run` 子命令接 `cancel_guard::install`（参考 `session_fleet_run.rs:110-113`），把 Ctrl-C 的 token 传进 `run_turn`；退出码与 `session-status` 的 `turn_cancelled` 展示同步。

### 3.5 边界

正在执行的同步 HTTP 模型调用与工具子进程不可中断；取消在下一个检查点生效，时延由工具自身超时约束。`TurnMetrics` 不动：取消走错误路径，不产出 `TurnOutcome`。

### 3.6 测试

- 三个检查点各一用例（`ScriptedTools::execute` 内轮询 token 制造「请求间取消」）
- 取消后 JSONL 形态：补记 `in_doubt` + `turn_cancelled` 收尾
- 效果账本：取消后 `ledger.state(operation) == Unknown`，下一轮不自动重派
- `resume_turn` → `None`；`state_layer` 无 `UnfinishedTurn` 告警
- `session-status` 进程级测试（仿 `session_status_cli.rs`）

### 3.7 迁移与回退

旧日志没有 `TurnCancelled`，行为不变；旧读者遇到新事件 fail-closed 是有意选择。回退：revert 单 PR；不接受把 `TurnCancelled` 当未知事件静默忽略。

---

## 4. 批次 4：交互式权限应答通道

### 4.1 契约（permissions.rs，std only，零新依赖）

- `ChannelApprover` 实现 `PermissionApprover`：`std::sync::mpsc` 双通道，`approve` 阻塞发送 `PendingApproval { call_id, tool, command, paths, read_only }` 并等待宿主应答 `bool`
- `with_timeout(Duration, on_timeout: bool)`：超时按给定值收口，默认 `false`（fail-closed）
- `Ask` + 无 approver 仍 fail-closed，语义不变（permissions.rs:107）

### 4.2 实现

- `PermissionGate::with_approver` 已存在，作为接入点
- `ChannelApprover` 持有 `Sender<PendingApproval>` 与 `Receiver<bool>`；宿主侧提供 `next_request()` / `answer(bool)` 供应答线程使用
- 超时用 `recv_timeout`，不引入线程池

### 4.3 边界

`approve` 阻塞期间取消令牌不可打断，命中下一检查点生效（与批次 3 的边界一致）。应答先行（预投递）必须按顺序消费，不得跳过请求。

### 4.4 测试

- 批准 / 拒绝 / 超时默认拒 / 应答先行（预投递）边界
- `PermissionGate` 的 `Ask` 模式集成（允许 + 拒绝两条路径）

### 4.5 迁移与回退

不装 approver 时行为不变（fail-closed）；revert 单 PR。

---

## 5. 横切文档登记

- 新增 `docs/INTERACTIVE-HOSTING.md`：嵌入宿主运行手册——线程模型（宿主线程驱动 `run_turn`、观察线程消费 sink/observer、应答线程服务 `ChannelApprover`）、事件流、增量、取消、权限、回放投影
- `docs/FRONTEND-CONTRACT.md` 按 §7 登记新 feature_id：`turn.assistant_text`、`turn.stream`、`turn.cancel`、`permission.interactive`，并写 `min_api_level` 提升与依赖
- `docs/CONTEXT-ORCHESTRATION.md` §10 映射表补 `AssistantText` / history 通道
- `docs/JSONL-COMPAT.md` 矩阵补新字段；`docs/SESSION-INDEX.md` 补 `turn_cancelled`
- README「已实现」逐批补条目

## 6. 门禁与端到端验收

每批（本地）：

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p trit-orch
cargo test -p trit-host
cargo test -p trit-host --test agent_policy
cargo test --workspace
```

每批（CI）：`main` 的必需检查已配置为 test 三平台、cross-check ×2、chaos、bench compile、embedded trit-core；PR 必须全绿且与 `main` 同步才能合并（见 `docs/BUILD-AND-CI.md` §5）。

端到端手工验收：

1. scripted 模式跑纯文本回合 → JSONL 出现带 `text` 的 proposal，不报 `EmptyProposal`
2. openai provider 指向 DeepSeek fixture 端点跑流式 → sink 收到增量，最终 `Proposal.text` 完整
3. run 中途 Ctrl-C → JSONL 以补记 `in_doubt` + `turn_cancelled` 收口，`session-status` 退出码正确，`resume` 返回不可续跑

## 7. 实施前需要确认的开放决策

| # | 决策 | 建议 |
| --- | --- | --- |
| 1 | `AgentError::Cancelled` 是否带 `step` | 不带；`step` 放 `TurnCancelled` 事件，避免破坏既有 match |
| 2 | stream sink 用方案 A 还是 B | A（编译期约束 `StreamingProvider`） |
| 3 | `assistant_history` 截断策略 | 最近 8 步、单条 4 KB、超出加省略标记；与 `ContextPolicy` 共用上限 |
| 4 | 纯文本回合的步数语义 | 文本算「继续」，不自动完成；由 `completion` 或 `max_steps` 收口 |
| 5 | `TurnCancelled.reason` 的默认内容 | `None`；CLI Ctrl-C 填 `ctrl-c`，Fleet 填 `cancelled` |

## 8. 实施顺序

1 → 2 → 3 → 4。批次 3 虽已有半成品，但它与批次 1 都改 `SessionEvent`；先做 1 再做 3 可减少枚举冲突。
