# Reasonix 能力矩阵与 Rust 移植批次

状态：B7 规划基线，2026-11-17。本文回答两件事：**Reasonix 有什么值得拿、我们已有/缺什么**，以及**按什么批次移植到本仓而不降低质量**。

## 0. 基线与边界

| 对象 | 基线 | 用途 |
| --- | --- | --- |
| 上游 Reasonix | [`esengine/DeepSeek-Reasonix`](https://github.com/esengine/DeepSeek-Reasonix)，`studio` 最后提交 `cd20bb5`（2026-11-12），MIT，已归档，最终版 v2.61.0 | 行为参考、文档与历史证据 |
| Rust 重写分支 | [`1012905/DeepSeek-Reasonix-rs`](https://github.com/1012905/DeepSeek-Reasonix-rs)，`studio` 提交 `5edbda1`（2026-11-14），MIT | Rust 层映射、golden fixtures、迁移纪律 |
| 关键规格 | `docs/SPEC.md`、`docs/RUST_MIGRATION.md`、`docs/TOOL-CONTRACT.md`、`docs/CHECKPOINTS.md`、`docs/SUBAGENT_PROFILES.md`、`docs/DIAGNOSTICS.md` | 能力与不变量 |
| 本仓 | `trit-agent-kernel` `main` | 移植目标；内核保持纯库，宿主面单独适配 |

边界：

1. **移植行为与契约，不整仓合并。** 不把 Reasonix 的 Go/Tauri/前端 workspace 搬进来，也不做“大爆炸”重写。
2. **每个事实只有一个权威。** 文件系统租约、mutation journal、transcript 仍归宿主；内核只做任务级 claim、证据裁决、调度与效果语义。
3. **UI 不进入内核。** `serve` / TUI / ACP / Tauri 只作为宿主适配层，按批次接；内核不读时钟、不做 I/O、不调模型。
4. **每批可独立回退。** 没有 golden / 差分测试、迁移说明和回退路径的改动不进入下一批。
5. **MIT 义务。** 直接复制代码保留版权、许可与修改说明；只借鉴架构也要记录来源与基线提交。

## 1. 当前落点摘要

已有且可复用的地基：

- `trit-core`：K3 / Ł3 / B3、Belnap 形状证据、AST、真值表。
- `trit-orch`：准入、义务、预算、claim/fencing、效果台账、证据 rail、完成裁决、影子学习、干预、`tick`、trace。
- `trit-host`：Provider / 工具循环、OpenAI-compatible provider、本地工具边界、持久 bash、MCP supervisor / tools / resources / prompts / sampling / roots、会话 JSONL、状态层、文件 / Git checkpoint、上下文分层与 cache ledger、压缩摘要、前端能力门禁。
- 已吸收的 Reasonix 纪律：宿主裁决完成声明、estimated ≠ exact、cache hit/miss 可观测、写路径边界、checkpoint 回退、有界 MCP 资源预取。

主要缺口集中在：**流式 provider、per-call 权限、mutation journal / lease、planner/executor、子 agent/fleet、skills/hooks/memory、HTTP/SSE/ACP 表面、golden wire parity**。

## 2. 能力矩阵

状态定义：`已有` = 当前实现可支撑该能力；`部分` = 有相邻实现但契约/完整性不足；`缺口` = 尚无实现；`阶段外` = 明确不进入第一阶段。

| # | 能力 | Reasonix 证据 | 当前状态 | 缺口 / 目标 | 批次 |
| --- | --- | --- | --- | --- | --- |
| 1 | 事件 / 用量 wire 契约 | `contract/eventwire`、`BUDGET_USAGE_COMPLETENESS.md` | 部分（契约 + provider/工具回放） | 版本化 event/wire、usage/cost/cache 完整性、golden fixtures；`ReasonixWireProvider` 已把事件流接回 `ProviderResponse`，`WireTool::to_provider_parts` 经工具目录补全 command/paths/content，CLI `run --provider reasonix-wire --wire` 已通；缺多步中断恢复与成本明细 | B7.1 |
| 2 | Provider 流式输出与工具增量 | `SPEC §3.1`、`provider.Stream` | 部分（首版） | SSE / tool delta 已有；缺多 provider、中断恢复、默认路径接入 | B7.2 |
| 3 | 模型连接健康 / 别名 / 重试 | `MODEL_CONNECTION_HEALTH.md`、`MODEL_DISPLAY_ALIASES.md` | 已补齐（首版） | 纯健康状态机 + 主动 `trit-host health` 探测、模型目录别名（`gpt`/`claude`/`bedrock` 等）、connect/total 超时分档、按错误分类的指数退避重试（鉴权/配额/协议不重试） | B7.2 |
| 4 | 工具契约 / 注册表 / schema 规范化 | `TOOL-CONTRACT.md`、`SPEC §3.2` | 已补齐（首版） | `ToolSpec` 统一经 `normalize_tool_schema` 发送：根类型固定 object，`properties` 缺失补空对象，非字符串 `required` 丢弃；内置工具按名字给最小参数契约，未知工具给空对象；`validate_tool_specs` 检查空名/重名/根类型非 object，并进入 `diagnostics.tool_contract` | B7.1/B7.2 |
| 5 | 缓存优先、追加式上下文 | `SPEC §3.6`、cache-prefix 基准 | 已补齐（首版） | `ContextProjection` 进入 prompt、迁移 bundle 携带投影；`ContextProjection::save_to/load_from`、`ContextStore`、`SessionMigrationBundle/MigrationTarget/MigrationPlan` 均已原子落盘，复制目录/文件即可跨设备迁移 | B7.3 |
| 6 | 压缩 → Rebasis / freshness | `SPEC §3.6`、`CacheLedger` | 已补齐（首版） | 完成裁决要求当前 epoch + freshness True；新证据恢复、Manual 策略、Plan/Observation epoch 已联动；跨设备落盘与 `plan_task_graph` 多任务图迁移已补 | B7.3 |
| 7 | 会话 JSONL / sidecar / 迁移 | `state/store`、`RUST_MIGRATION.md` | 已补齐（首版） | 三类 JSONL 的布局矩阵与 byte parity 已落地（`JSONL-COMPAT.md`），SQLite 投影可删库重建（`SESSION-INDEX.md`）；`<session>.jsonl.meta` 有 `SESSION_META_SCHEMA=1`、未知版本/坏字段 fail-closed、1 MiB 上限；`session-archive` 连同 sidecar 一起搬移，sidecar 冲突/符号链接/半失败回滚均有测试；history 的目录级语义投影仍留给后续 | B7.7 |
| 8 | Checkpoint / rewind | `CHECKPOINTS.md`、`SPEC §3.4` | 已有（有界） | files/git 均已接持久 rewind journal、pre-rewind 备份与自动恢复；files 备份在成功路径即时回收、失败保留，git backup commit 等 `gc` | B7.7 |
| 9 | per-call 权限（ask/auto/yolo） | `SPEC §3.7`、`TOOL_APPROVAL_MODES.md` | 已补齐（首版） | `PermissionGate` 的 ask/auto/yolo、deny 优先、无 approver fail-closed 已接入 `ToolPolicy`；`TerminalApprover` 提供交互审批 UI，`--approval` / `--permission-policy` 可配置，MCP 路由支持 `mcp__<server>__*` 前缀映射 allow/ask/deny | B7.4 |
| 10 | Write claim / 路径范围强制 | `SPEC §3.12`、`OPAQUE_WRITE_ADMISSION_SECURITY.md` | 已补齐（首版） | `WriteClaim` + `ClaimingTools` 限制 write_file 路径子树，shell 写入 fail-closed；`move_path` 双端均校验祖先符号链接，已有 `write_claim_checks_both_move_endpoints` 测试 | B7.4 |
| 11 | Mutation journal / OS lease | `MUTATION_COORDINATOR_SECURITY.md`、`ISOLATION_OPERATION_LEASE_SECURITY.md` | 部分（对账 + 租约恢复边界） | mutation journal 记录 begin/finish/rollback 与 pre-image，`journal-status` 对账并回滚；begin 记录 lease 锁，回滚前重取锁，活租约持有者会 blocked；内核不复制文件锁 | B7.7 |
| 12 | 沙箱 / isolation runner | `ISOLATION_*`、`SPEC §3.7` | 已补齐（首版：内置后端 + 生命周期） | bwrap / sandbox-exec / AppContainer 三后端已接入；`SandboxCommand` 对未知后端、缺失程序、AppContainer guest 路径与 TTL 失败关闭；AppContainer 容器有创建/复用/过期 prune/容量上限，`appcontainer-run` 走真实进程退出码；生命周期与拒绝路径有单测与 `SANDBOX.md` 对照 | B7.4 |
| 13 | 宿主裁决完成声明 | `SPEC §3.11`、`complete_subtask` | 已有（PR #11–#20） | EvidenceRails / 义务已接入；write scope 与 mutation journal in_doubt 已联动；剩余“criterion → 回执”逐条降级与更多证据类型 | B7.5 |
| 14 | 双模型 planner / executor | `SPEC §3.5`、`COORDINATOR_ROOT_BUDGET.md` | 已补齐（首版） | `ReadOnlyTools` + `ReadOnlyCatalog` + `SessionPaths` + 独立 `CacheLedger` + `PlanHandoff` + `submit_plan` 协议解析已实现；`planner.rs` 用真实 `ProviderModel` 跑 `plan-exec`，`PlanCollectingTools` 拦截 `submit_plan`，`plan_from_capture` 校验后交给独立 executor 会话；无 provider 时 fail-closed | B7.6 |
| 15 | 子 agent / context capsule | `SUBAGENT_PROFILES.md`、`SPEC §3.10/3.13` | 部分（契约 + IPC + 进程 + 远程传输） | `SubagentProfile` 权限单调、`ContextCapsule` 显式继承、`DelegationResult` 稳定引用、IPC 帧契约（半包/粘包、引用校验、结局映射）、真实 spawn/超时 kill（`subagent_process` + `subagent-echo` + `subagent-run`）已实现；跨机器已有 `RemoteEndpoint` 准入 + 宿主侧 ureq 单帧 POST（`run_remote_subagent`，携带 `X-Trit-Idempotency: [<scope>|]<task>@<epoch>`）与参考服务端（`remote_serve` + `remote-echo`，按完整键（可带 scope 前缀）去重（缓存 1024 条 / 64 MiB / 默认 1h，FIFO 淘汰、同键并发端点内串行回放）、`/cancel` 取消同键全部在途请求（含并发）、Bearer 校验走 SHA-256 摘要 + 常量时间比较、请求行/头有界（单行 8 KiB、总计 64 KiB、最多 64 个，超限 431）、请求读取总时限默认 60s（`--request-read-timeout-ms`，慢速滴流 408））及真实执行端点（`remote-exec`，spawn `subagent-run`，`--workspace-root` 按 `<scope>/<task>` 隔离目录，子进程 stdout 有界读取、超 8 MiB + 4 即 kill）；节点发现仍不在范围，跨机调度与有界失败恢复见第 16 行 | B7.6 |
| 16 | Fleet 小依赖图 | `SPEC §3.14`、`fleet` | 部分（执行层 + CLI + 宿主接线 + 跨机派发 + 技能规划） | `fleet::execute` 接 `trit-schedule` runtime：并发上限、失败传播、Aborted/Deferred 归类、稳定引用；`fleet-run` CLI 导出 JSON + Prometheus；`HeadlessFleetRunner` 每任务独立 headless session 已实现，并可用 `with_skills` 按任务 objective 自动规划技能、注入口径与工具白名单；跨机派发已有 `NodeTable`（静态节点、最轻负载、容量准入、故障隔离、排除集合）+ `run_remote_plan`（每任务节点归属、每次尝试记录、精确状态）；节点级失败可按 `retry_limit`（默认 0）换节点重试并复用同一 scope 的幂等键，用户取消会传播到远端并以 `Aborted` 结束且不误判节点故障，`remote-plan` CLI 可跑跨机演练、用 `--health` 跨运行保存节点健康并导出 JSON，`remote-ledger` 提供跨节点、按 scope 隔离的 claim/complete 严格去重，落盘状态有键数与字节双重上限并会压缩、同一状态文件由 `<path>.lock` 限制为单进程，连接并发也有上限（默认 64，超额 503）、Bearer 校验走 SHA-256 摘要 + 常量时间比较、另有无状态的 `GET /health` 只读探针，两个服务端请求读取总时限默认 60s（`--request-read-timeout-ms`，行/头 8 KiB/64 KiB/64 个，慢速滴流 408），占位租约连同持有者令牌和到期时间一起落盘、重启后未过期租约仍有效，执行期间 `/renew` 续租避免长任务被接管，claim 返回的 `X-Trit-Lease` 令牌使过期接管后的旧持有者无法续租或写完成，完成帧记录写入者令牌、异主 complete 返回 403 并转为带 `X-Trit-Lease-Lost` 的 `Aborted`，心跳收到 403/404 或已完成标记会中止在途执行，调度层以 `Superseded` 记账且不隔离该节点、重试等待新持有者回放完成帧，服务端 `exec_timeout` 从请求体解码后限制执行墙钟（头/体上传由请求读取总时限、30s socket 超时与长度上限约束）并以 `X-Trit-Deadline-Exceeded` 标记超时，调度层记 `OverBudget`（不隔离节点、可换机重试），服务端 `GET /health`、`remote-plan --probe` 与 `--probe-interval-ms` 可显式或在本轮演练期间探测并重新放行已隔离节点，`--probe-concurrency`（默认串行、上限 64，需配探测模式）让一次扫描并行 `GET /health` 且事件按 id 升序，库级 `RemotePlanConfig::with_health_probe_on_start` / `with_health_probe_interval` / `with_health_probe_concurrency` 与报告 `probes` 已对齐，独立 `remote-health` 守护每轮重读节点表、持 `<health>.lock` 单实例并跨运行恢复隔离节点，支持有界并发探测（`--probe-concurrency` 默认 4、上限 64，事件与快照按 id 升序），健康文件写回在 `<health>.write.lock` 下合并节点表外条目并保留节点级 `updated_at_ms`，旧时间戳不能覆盖更新鲜的外部状态，`remote-plan` 运行期间按 `--health-flush-ms`（默认 30s、0 关闭）由后台线程周期写回快照并清零 `in_flight`；动态节点发现、跨机抢占与无限自动重试仍缺 | B7.6 |
| 17 | Skills / commands / hooks | `SKILLS.md`、`EXTENSIONS.md`、`DIAGNOSTICS.md` | 已补齐（首版） | `SkillIndex`（最长触发词优先）、`CommandRegistry`（斜杠命令解析、参数数量 fail-closed）、`HookRegistry`（事件 + 工具匹配、`*` 通配、`invalidate_on` 失效联动）已实现；`discover_skills`（扫描 `SKILL.md`、frontmatter 子集、路径升序同名先到先得、`shadowed / disabled / errors` 诊断）与 `trit-host skills` CLI 已实现；`HookExecutor`（声明式 `noop / warn / deny`、注册期失败关闭、`pre_tool` 首个 deny 短路）与 `trit-host hooks` CLI 已实现；`HookTools` 已接入 `run` / `plan-exec` 工具循环（`--hooks`）；`plan_skills` 支持显式多技能、按 objective 触发词自动选择、依赖拓扑/循环检测与工具并集，`run` / `plan-exec` / `session-fleet-run` / `HeadlessFleetRunner::with_skills` 均已接线；supervisor 仍由宿主显式启动 | B7.9 |
| 18 | Memory / history 检索 | `SESSION_MEMORY_RETRIEVAL.md`、`HISTORY_SEARCH_CATALOG.md` | 部分（首版：Memory + 工具循环） | `MemoryStore` CRUD + BM25（k1=1.2、b=0.75，分数降序、同分按 id 升序）+ `Sensitivity::Secret` 默认排除已实现；`MemoryFile` 持久化到 `.agent/memory/memory.json`（schema `trit.memory/1`、全局 revision、更新/删除旧值归档到 `memory.archive.jsonl`、临时文件 + rename 原子替换）与 `trit-host memory` CLI 已实现；`memory_add/remove/search/list` 已进入 `default_tools`、`LocalTools`、权限表与 `ToolPolicy`，调用本身走通用 `ToolRequested/ToolCompleted` 会话事件；history 的目录级语义投影仍缺 | B7.9 |
| 19 | Serve HTTP/SSE + loopback gate | `RUST_MIGRATION.md`、`serve` | 已实现（loopback HTTP/SSE + CLI） | `ServeConfig::validate`（仅 loopback、token 非空）、`authorize`（Host / Origin / bearer）、`route`（golden 路由表，405 / 404）已实现；`SessionApiServer` 提供真实 `TcpListener` + HTTP/1.1 + SSE（心跳、重连提示、连接上限、Bearer），六条会话路由 + `/api/chat` + `/v1/session/status`、`/v1/turn`、`/v1/events` 三条兼容路由全部接线；`trit-host serve` 提供 CLI 入口（默认落盘 `.agent/session-library`，`--libraries` 提供库解析，`--once` 单连接退出）；不做 TLS / 公网监听 | B7.8 |
| 20 | CLI / TUI / ACP | `CLI.md`、`ACP.md` | 部分 | 无头 CLI 已有；默认输出 Markdown 报告（`--output-format json` 保留 `TurnOutcome` JSON）；缺 TUI、ACP 编辑器 | B7.8 |
| 21 | Tauri / 桌面 host | `desktop-tauri` | 阶段外 | 不进入本仓；只保留 `FeatureGate` 与宿主契约 | B7.8 |
| 22 | Capability diagnostics | `DIAGNOSTICS.md` | 已补齐（首版） | `diagnostics` 只读 JSON 已有 schema 版本、工具目录、`tool_contract` 契约检查、journal 对账、会话/投影摘要；`--skills-dir` 汇总 shadowed / disabled / parse-error，`--hooks` 汇总 count / invalidated，均进 warnings；`--live-mcp` 启动探测含超时、失败归类与脱敏 stderr tail | B7.8 |
| 23 | Remote SSH / worktree | `remote/*`、`SESSION_WORKTREES.md` | 阶段外 | 先不移植；等本地 host 稳定后单独立项 | — |
| 24 | Golden fixture / wire parity | `RUST_MIGRATION.md` | 部分（录制回放 + 契约测试） | 契约 fixture、真实 DeepSeek 工具流与 `ReasonixWireProvider` 回放已有；缺字段双向对齐全覆盖与拒绝样例矩阵 | B7.1 |
| 25 | Metrics / usage catalog | `USAGE_CATALOG.md`、`SPEC §3.17` | 部分 | 已有 orch metrics 与单轮 `TurnOutcome.metrics`（步数预算、工具成功/失败/不确定、token/步、缓存命中、耗时；分母为 0 输出 `null`）；缺 catalog、成本、委派收益 counter | B7.1/B7.9 |
| 26 | 许可 / 署名 / 移植记录 | MIT 仓库与文档 | 已有流程 | 每批记录来源提交、修改点、NOTICE | 全程 |

## 3. 批次依赖图

```text
B7.1 Contract + golden
  ├─> B7.2 Streaming provider / model health
  │     └─> B7.3 Cache-first context / rebasis
  │           └─> B7.5 Completion + evidence hardening
  ├─> B7.4 Permissions / write claims / mutation authority
  │     └─> B7.5
  └─> B7.7 Persistence / recovery / lease
        └─> B7.9 Skills / hooks / memory

B7.5 ─> B7.6 Delegation ─> B7.8 Surfaces / diagnostics
```

原则：**先契约，再安全，再委派，最后表面。** 表面可以先做无头 JSON；UI 不阻塞内核。

## 4. 移植批次

### B7.1 契约、用量与 golden fixture（P0）

- 目标：把 Reasonix 的 wire/event/usage/tool 契约映射成本仓可版本化类型。
- 范围：
  - `WireUsage` / `WireEvent` / `WireToolCall` / `WireError` 的版本化 serde 类型；
  - `estimated`、cache hit/miss、cost 缺失与“未知不是零”的显式表示；
  - `ToolSpec` schema 规范化与 `TOOL-CONTRACT.md` 对照测试；
  - golden fixture 目录与回放 harness（请求/响应、SSE 帧、错误码）。
- 不做：streaming 实现、UI、MCP 新 transport。
- 验收：字段双向读写；未知版本 fail-closed；旧 fixture 缺字段有默认/拒绝策略；`cargo test` 覆盖错误与正常路径。
- 依赖：无。首批先做这个，后续所有批次共用。

### B7.2 流式 Provider、工具增量与模型健康（P0/P1）

- 目标：把整包 `Provider::complete` 扩展为可流式消费，同时保持现有同步 provider 可用。
- 范围：
  - SSE / chunk 解析、tool-call delta 按 index 累积、reasoning 内容；
  - 超时分级、重试边界、连接健康、模型别名；
  - usage 在流结束/中断时的完整性标记（`estimated` / `interrupted`）。
- 不做：双模型协作、ACP。
- 验收：录制 chunk 回放；中断/半包/重复 delta；工具调用参数不丢；缓存命中字段正确；错误可重试性分类。
- 依赖：B7.1。

### B7.3 缓存优先上下文与 Rebasis（P1）

- 目标：把“压缩是唯一前缀变更点”落实到 `ContextPlan` / `CacheLedger` / `PrefixSignal`。
- 范围：
  - append-only 模型可见投影；压缩前后 epoch / freshness；
  - 压缩摘要、cache ledger、actual hit/miss 回灌；
  - 旧证据在新 prefix 下失效，不能继续背书完成。
- 不做：记忆检索、跨会话共享。
- 验收：压缩前后的 verdict 按 epoch 区分；低命中压力影响 planner；golden cache 报告；回放同一 turn 得到同一结果。
- 依赖：B7.2。

### B7.4 权限、write claim 与 mutation 权威（P0）

- 目标：逐调用权限与写入范围强制，避免“工具开关”冒充安全边界。
- 范围：
  - `ask / auto / yolo` 决策、deny 优先、非交互 fail-closed；
  - 任务级 write claim（含 move 双端、symlink 解析后路径）；
  - 外部 mutation journal / OS lease 只读适配，不复制第二套锁；
  - sandbox runner 生命周期与失败矩阵。
- 不做：文件系统 journal 自研、远程 SSH。
- 验收：deny 永不被 auto/yolo 覆盖；越界写入拒绝并产生回执；mutation record 与效果台账对账；崩溃/取消不留下半状态。
- 依赖：B7.1；可与 B7.2 并行。

### B7.5 完成声明与证据加固（P0/P1）

- 目标：Reasonix 的 completion claim 与现有 EvidenceRails 完整对齐。
- 范围：
  - criterion → command/diff/files/manual 证据映射；
  - 宿主不能抬升状态；无回执的 manual 只能低权威；
  - write scope / path claim 与完成裁决联动；
  - 冲突进 `Conflicted` / `Unknown`，不默认通过。
- 不做：用模型自述替代回执；多数投票。
- 已落地：首刀聚合 command/diff 证据并 fail-closed；第二刀把 `--write-claim` 的范围接进
  `AgentHost` / `Session` / `run_headless`——声明的 diff 路径与回执里的实际写入都必须落在
  claim 内，越界按 `Conflicted`（`backed=true, passed=false`）处理，不因「确实写了」而通过。
  第三刀补「漏报」：所有 diff criterion 的并集必须覆盖本轮全部非 `move_path` 写入，
  改了三个文件只声明一个时，原本可通过的 diff 降为冲突；`move_path` 是单一原子操作、
  两端都被 claim 校验，不要求把源路径写进 diff。
  第四刀补「账本对账」：完成裁决前只读 `inspect(<claim root>)`，mutation journal 里
  未闭合的写操作若压在 diff 声明路径上，该 criterion 标 `conflicted`（rails 进
  `Conflicted`），即使回执显示写过也不判完成；与声明无关的历史残留不阻断本轮。
- 验收：伪完成、少断言、越界写、工具失败、超时未知五类测试；状态只降不升；回放一致。
- 依赖：B7.3 + B7.4。

### B7.6 双模型与委派（P2）

- 目标：planner / executor 分离、子 agent、fleet DAG。
- 范围：
  - planner 只读研究 + 结构化计划；executor 独立 session；
  - subagent profile、context capsule、结果引用、只读/写入权限；
  - fleet `depends_on`、并发上限、失败传播；
  - 用指标判断是否值得委派，不凭感觉并行。
- 不做：把 fleet 图硬塞进 `TaskSpec`；动态节点发现与跨机抢占（静态节点表的派发、隔离与有界重试已补，见第 16 行）。
- 验收：前缀缓存不被 planner 污染；子 agent 无隐式继承；越权写被拒绝；失败/中断结果可恢复；并发/成本有基线。
- 已落地（首刀）：`SubagentProfile.write_roots` 从「只校验形状」变成执行侧强制——
  `subagent-run` 按 profile 构造 `WriteClaim` 并包住工具、同时把同一份 claim 交给
  完成裁决；`ReadWrite` 且 `write_roots` 为空的 profile 因此等价于禁止写入（fail-closed）。
- 已落地（第二刀）：`SubagentProfile.tools` 白名单在 `subagent-run` 执行侧过滤——
  未列出的工具调用直接失败并留下回执，白名单不再只是元数据。
- 已落地（第三刀）：`run_plan_then_execute` 把 planner 与 executor 串成两阶段——planner 在
  只读工具上产出 `PlanHandoff`，executor 在**独立 `AgentHost` + 独立 `CacheLedger`** 中执行，
  批准的计划 JSON 注入执行目标；planner 的缓存命中不会计入执行侧。
- 已落地（第四刀）：`plan-exec` CLI 一键入口——planner 通过后，用 `plan.profile.write_roots`
  现场构造 executor 的 `WriteClaim`（工具执行与完成裁决共用同一份），`--write-journal`
  同时接上 mutation journal；`run_plan_then_execute_with` 提供「先拿计划、再建工具」的
  回调接口，脚本化与 openai provider 都能跑。
- 依赖：B7.5。

### B7.7 持久化、恢复与租约（P1）

- 目标：会话/sidecar/checkpoint/租约在崩溃后可解释、可恢复。
- 范围：
  - JSONL + sidecar 布局与字节级兼容；SQLite 投影可丢弃重建；
  - checkpoint 持久 journal（至少记录未完成回退）；
  - operation lease / mutation record 的恢复边界；
  - history 索引与归档。
- 不做：云同步、跨设备迁移。
- 验收：旧会话目录可读；投影删除后重建；崩溃点矩阵；回退失败不静默；租约过期/抢占测试。
- 已落地（首刀，files checkpoint）：`rewind-journal.jsonl` 以 append-only 记录
  `begin / applying / finish / rollback`；未闭合或回滚失败的操作在 `rewind-status`
  报 `in_doubt`（含 planned 与 applied 路径），并让新的 rewind fail-closed。崩溃点
  矩阵覆盖「未 applying」「已 applying 首条」「已完成」三类状态。
- 已落地（第二刀，pre-rewind 备份与自动恢复）：`begin` 前把每个目标路径的
  pre-rewind 内容写入 `<checkpoint>/rewind-backups/<op_id>/<index>`（原本不存在记
  `existed=false`），`RewindRecord.backups` 随 `begin` 落账；`CheckpointStore::recover_rewind`
  按 `applied` 逆序写回备份或删除新文件，成功后补 `recover` 记录并清理备份目录，
  失败明细保留在原操作上、继续 `in_doubt`。CLI 为
  `rewind-status --checkpoint-dir <dir> --recover --workspace <root>`，恢复后仍有
  未闭合操作退出 1；恢复失败不会假报成功，也不会被下一次 rewind 放过。
- 已落地（第三刀，git 后端 journal 与整树恢复）：git checkpoint 的 `rewind` 在
  `read-tree` 前把整树 backup commit 写入 journal（`backend=git`、`backup=<commit>`），
  同样经过 `begin / applying / finish / rollback` gate；`GitCheckpointStore::recover_rewind`
  对 `in_doubt` 操作执行 `read-tree --reset -u <backup>` 恢复整树，成功后补 `recover`。
  CLI 增加 `--checkpoint-backend files|git`（git 模式强制 `--workspace`）；文件后端与
  git 后端的恢复入口互斥，避免拿错备份类型。
- 已落地（第四刀，租约恢复边界）：mutation journal 的 `begin` 记录本次实际持有的
  lease 锁文件（`lease_locks`）；`journal-status --rollback` 与
  `run --write-journal-rollback` 在回滚前重新获取同一把锁，锁仍被活进程持有时
  `blocked`（CLI 退出 1 / run 拒绝启动），不会踩掉对方正在写的文件；旧记录只有
  `lease_epoch`、缺锁路径时不再自动回滚，无租约的旧记录行为不变。
- 已落地（第五刀，JSONL 布局兼容矩阵）：`docs/JSONL-COMPAT.md` 与
  `crates/trit-host/src/jsonl_layout.rs` 共同固定 mutation journal / rewind journal /
  session log 的 schema、必填字段、后加可选字段默认值与崩溃尾行策略；读取规则为
  “同 schema 向后兼容、更大 schema fail-closed”。六份 golden fixture
  （三类账本各一份 legacy 与一份 future schema）放在
  `crates/trit-host/tests/fixtures/jsonl/`，`tests/jsonl_compat.rs` 断言老文件可读、
  追加不重写既有字节、future schema 在库内与 CLI 两条路径都被拒，并校验文档矩阵
  与代码逐行一致。
- 已落地（第六刀，备份保留与清理）：mutation journal 的 pre-image 目录在写操作成功
  闭合（`finish` 的 `passed && !in_doubt`）或成功回滚后立即删除；失败/存疑保留，
  作为人工复核与再次回滚的证据。新增 `MutationJournal::prune_backups` 与
  `journal-status --prune`：只回收「已成功闭合」或「账本里完全没有记录」的目录，
  未闭合 `begin`、失败 `finish`、失败 `rollback` 一律保留；输出
  `prune{removed,kept,failures}`，清理出错退出 2，不掩盖 `in_doubt` 的退出 1。
  files checkpoint 的 rewind 备份本就在成功回退/成功回滚/成功恢复后即时删除，
  失败或 `in_doubt` 保留；git backup commit 仍不主动回收，等 `gc`。
- 已落地（第七刀，SQLite 投影重建）：`SessionIndex` 把 session JSONL 投影成
  SQLite（`meta` / `records` / `turns`，`INDEX_SCHEMA=1`），JSONL 仍是唯一权威，
  投影可随时删除重建。`rebuild` 先写 `<db>.rebuild.<pid>` 暂存库、成功后删旧库并
  原子改名，失败不留半份可读投影；`verify` 在暂存库重建后先比 `summary`、再比
  `records` + `turns` 全量行转储，投影缺失或被篡改时 `matches=false`。
  CLI 为 `session-index --session <jsonl> --db <path> [--rebuild|--verify]`，
  校验不一致或投影缺失时退出 1。见 `docs/SESSION-INDEX.md`。
- 已落地（第八刀，崩溃恢复的三处 fail-closed 收紧）：并行工具批次在真正执行前先把
  每个请求落盘为 `ToolRequested`、完成效果声明并把 attempt 置为 `Sending`，崩溃后
  恢复器能看到整批可能已产生副作用的请求，而不是只看到先跑完的那几个；mutation /
  rewind 账本在打开时修复崩溃残尾（只处理末尾无换行的残段，可解析则补换行，否则截到
  最后一个完整记录边界），带换行的完整行与未知 schema 保持原样、继续 fail-closed；
  write journal 的 `rollback` 只有成功（`passed`）才移出 `in_doubt`，回滚失败改为计入
  `failed` 并保留未闭合 `begin`。fleet 续跑改为只读 `classify_session`：文件缺失才新起，
  同任务未收尾 turn 续跑，日志损坏、断点属于别的任务或 turn 已收尾一律拒绝启动，
  不再静默归档后重跑；CLI `--resume` 也走 `run_turn_resume`，不追加第二个 `TurnStarted`。
- 已落地（第九刀，安全边界加固）：按外部审计逐条收紧 26 处边界——写声明对 shell
  文本先拒绝变量/命令替换、命令串联、通配与二级解释器（claim 下的 shell 不再是通用
  执行通道）；远程端点先剥离 URL userinfo 再判定 loopback，`remote-ledger` 非 loopback
  绑定强制带 token；`move_path` 两端检查祖先符号链接，跨设备回退改走 cap-std 与同一套
  写守卫；账本打开时拒绝符号链接，避免残尾修复截断任意文件；`read_file` 加 8MiB 上限
  并检查祖先符号链接，检索基路径同样处理；`download` 只接受 http(s)、用 `--` 终止选项
  并在 claim 下 fail-closed；浏览器导航拦截 loopback/私网/链路本地/云元数据；MCP stdio
  单行与 WebSocket 单消息加大小上限；`cmd` / `sh` / `git` 与 `TRIT_*` 程序统一经 PATH
  解析到绝对路径（规避 Windows 当前目录劫持）；权限 subject 归一化空白与 `./` 前缀；
  浏览器临时目录改随机并原子创建；appcontainer 清单拒绝符号链接、只接受命名空间内的
  名字；runtime / fleet 的 workers 封顶 64；端口桥拒绝非 loopback；HTTP MCP 只允许
  https 或 loopback 明文；lease / journal 开关改用显式「可能写盘」工具集；会话截断
  fsync 后原子替换；检索增加总文件/字节上限；`remote-serve` / `remote-ledger` 支持
  token 环境变量。
- 已落地（第十刀，history 汇总与冷数据搬迁）：`trit-host session-archive` 扫描多个根，
  输出会话数/字节/任务数/未收尾 turn/`in_doubt`/坏行与按项目分组；`--archive` +
  `--apply` 把早于 `--keep-days` 的会话移动到归档目录（保留相对路径），逐条写
  `<archive>/manifest.jsonl`，目标已存在或源为符号链接时拒绝并计入失败（退出 2）。
  默认只演练。见 `docs/SESSION-ARCHIVE.md`。
- 仍待补：Go 宿主 sidecar 的目录/文件布局属跨仓项，不在本内核范围。
- 依赖：B7.3；与 B7.4 联动。

### B7.8 宿主表面与诊断（P2）

- 目标：把内核能力暴露为稳定的无头/宿主接口，而不是塞进 UI。
- 范围：
  - HTTP/SSE `serve`、loopback 认证、Host/Origin 检查、错误码；
  - CLI 结构化 JSON、长期运行、取消；
  - ACP 适配（编辑器）；
  - capability diagnostics：静态默认、`--live` 显式启动 MCP、脱敏 stderr；
  - Tauri/桌面留给独立仓库，只消费本契约。
- 已落地（首刀，静态能力诊断）：`trit-host diagnostics --workspace <dir> [--session <jsonl>]
  [--db <path>]` 输出只读 JSON：kernel schema 版本、内置工具目录（`read_only` /
  `writes` / `requires_sandbox`）、write journal 对账、可选会话与投影摘要、warnings。
  命令不启动 MCP/gateway/子进程，也不创建目录或账本；所有探测都先看文件是否存在。
  见 `docs/DIAGNOSTICS.md` 与 `tests/diagnostics_cli.rs`。
- 已落地（第二刀，`--live` 风险提示与 serve loopback 用例）：`--live-mcp` 启动前向
  stderr 打一条「会执行给定程序」的 warning；`ServeConfig::validate` 的 loopback 拒绝
  与 `RemoteServer::bind` 的非 loopback/token 强制都有用例。
- 仍待补：ACP 适配；SSE 服务端的断线重连用例（当前 SSE 覆盖在 provider 与 HTTP MCP
  客户端）。
- 不做：主题、市场、窗口、Tauri 业务状态。
- 验收：loopback 拒绝用例字节一致；SSE 断线重连；静态诊断不启动进程；`--live` 有风险提示与超时；桌面只读运行中 host。
- 依赖：B7.5/B7.6。

### B7.9 Skills、hooks 与 memory（P2）

- 目标：补齐可配置能力层，但不让它们绕过权限/证据。
- 范围：
  - 技能索引、显式调用、只读/写入子 agent profile；
  - hooks 匹配（锚定正则）、失败边界、检查点/工作区失效联动；
  - memory CRUD、历史 BM25 检索、敏感内容与作用域；
  - 能力诊断列出 shadowed / disabled / 启动失败。
- 不做：市场分发、主题包、远程技能执行。
- 验收：技能不隐式授予工具；hook 失败可解释；memory 更新有 revision/归档；检索不会越过会话/项目边界。
- 依赖：B7.7 + B7.8。

## 5. 统一质量门

每批必须满足：

1. **契约测试**：新旧字段双向、未知版本 fail-closed、拒绝路径也有测试。
2. **差分 / golden**：同一输入在参考行为与本实现上结果一致，或差异有书面理由。
3. **安全测试**：deny 优先、路径逃逸、symlink/硬链接、越界写、取消/崩溃。
4. **回放测试**：同一 event/seq 重放得到同一 verdict/obligations/metrics。
5. **文档**：能力矩阵状态、迁移说明、回退路径同 PR 更新。
6. **许可**：记录来源提交与 MIT 署名；不复制来源不明代码。

## 6. 明确不做

- 不把 Reasonix 的 Go / Electron / Vue 代码整体搬入本仓。
- 不在内核里实现文件锁、OS 租约或 mutation journal 的第二套权威。
- 不让 planner/子 agent 的模型自述成为完成证据。
- 不为了“对齐上游”而绕过现有 fail-closed 边界。
- 不把桌面主题、市场、远程 SSH 当作内核能力。

## 7. 当前进度与下一步

状态更新（2026-11-28）：B7.5 的 #11–#20、B7.6 的 #16–#21、B7.7 的 #22–#28、B7.8 的 #29
与 #30–#34 安全修复均已合入 main。以下“首版”描述保留作验收记录；当前缺口以“剩余与下一步”
为准，已合并项不再重复列。

B7.1 已落地：

- `reasonix_wire`：`WireUsage` / `WireEvent` / `WireTool` 版本化兼容子集；
- usage → `HostUsage` / `TokenUsage` 映射，`estimated` 保留，负 token / 负 seq fail-closed；
- `cacheDiagnostics` → `PrefixSignal` 映射；
- tool args JSON 解析与 `ToolRequest` 映射；
- fixture harness：版本校验、未知字段保留、三类手写契约 fixture 与回放测试；
- 未接入 provider / MCP / 工具执行路径，现有行为不变。

B7.2 首版已落地：

- `StreamingProvider` 与 `OpenAiProvider::complete_stream`，默认同步 `Provider::complete` 路径不变；
- SSE 解码：注释、多行 data、`[DONE]`、EOF；Text / Reasoning / ToolCall delta；
- tool-call 按 index 累积，参数分片拼接，id/name 冲突与缺失 name fail-closed；
- finish_reason / usage 校验；没有 finish 或 `[DONE]` 的截断流拒绝；
- `ConnectionHealth` 纯状态机：retryable 失败降级、连续失败不可用、auth/quota 立即不可用、成功恢复；
- 真实录制 DeepSeek SSE fixture（stop / length）与本地 HTTP `complete_stream` 回放测试。

B7.3 首版已落地：

- AgentHost 本地保存上一个 inclusion receipt 的 prefix fingerprint；
- provider 未上报 `prefix_changed` 时，指纹变化 / 稳定前缀消失也会产生 `PrefixChanged` 与 Rebasis；
- provider signal 与本地变化合并原因并去重；仍不改写 provider 的同步调用路径；
- `ContextProjection`：canonical 回执只追加，压缩移动 visible start，epoch / generation / freshness 进入 session、状态层与 context Rebasis；
- `replay_projection` 从 JSONL 重建投影并校验 epoch / freshness；真实 AgentHost + SessionLog 回放测试通过；
- `ProjectionView` 进入 `ProviderRequest` 与 OpenAI user prompt；
- 完成裁决只接受当前 epoch 的回执，压缩前旧证据不能为压缩后完成声明背书；
- `SessionMigrationBundle` 携带 canonical 投影、epoch 与边界；目标 prefix 不匹配时 freshness 降为 Unknown；迁移测试覆盖开关与跨 prefix 场景；
- `PermissionGate`：Ask/Auto/Yolo、deny/ask/allow 规则、subject 精确匹配、deny 优先、无 approver fail-closed；
- `WriteClaim` + `ClaimingTools`：write_file 路径子树校验；claim 存在时 shell 写入拒绝；read-only 仍放行；
- `FreshnessRecovery::OnVerifiedEvidence` 默认在新 epoch 的成功且带断言证据后恢复 True，`Manual` 保持 Unknown；完成裁决要求 freshness True；
- 压缩时 `Plan::rebase_epoch` 推进任务 epoch，Observation epoch / freshness 同步更新，brief 重新生成；
- `ContextFreshnessRecovered` session 事件进入状态层与 replay，保证 live / replay 一致。

剩余与下一步：

1. 真实工具调用流 fixture 已录制（`deepseek_stream_tool_call.sse`）并接入 HTTP 回放测试。
2. 补模型别名、超时分级、可重试错误分类，以及可选的 provider 健康接线。
3. B7.3 剩余：跨设备/跨存储实际落盘、多任务 Plan 的批量 rebase 已补（ContextStore + context-migrate 图）；后续可做自动 rebase 调度。
4. B7.4 继续：交互审批 UI、MCP 工具策略映射、move 双端与 mutation journal 对账已补；后续可做 journal 自动对账策略。
5. B7.5 首版与后续 write scope / journal 对账已合并（#11–#20）：同一 criterion 的全部回执
   聚合裁决，任一次真实失败即否证，零断言 / 存疑（超时、断流）不再背书，空 `Diff` 路径
   清单不能自证；`Manual` 仍只进 `Inconclusive`。write claim / path claim 已与完成裁决
   联动，mutation journal 的 in_doubt 已对账。剩余：criterion 级逐条降级、更多证据类型的
   覆盖。
6. B7.9 记忆持久化已合并（首刀）：`MemoryFile` 落盘 + 归档 + `trit-host memory` CLI。
7. B7.9 技能目录发现已合并（#89 之后）：`discover_skills` 扫 `SKILL.md`、frontmatter 子集、
   路径升序同名先到先得、`shadowed / disabled / errors` 诊断与 `trit-host skills` CLI；hook
   动作执行也已合并：`HookExecutor` 的声明式 `noop / warn / deny`、注册期失败关闭、
   `pre_tool` 首个 deny 短路与 `trit-host hooks` CLI；`HookTools` 接入 `run` / `plan-exec`，
   `run --skill` 显式注入并由 `ToolPolicy` 执行白名单/只读；触发词自动选择、多技能
   组合、依赖拓扑与 fleet 自动接线已补（`plan_skills` + `HeadlessFleetRunner::with_skills`）。
   剩余：history 目录投影、supervisor 自动启动。
8. 每批合并后更新本文状态列和 [MERGE-POLICY.md](MERGE-POLICY.md) 队列。
