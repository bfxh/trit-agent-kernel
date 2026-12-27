# Trit Agent Kernel

[![CI](https://github.com/bfxh/trit-agent-kernel/actions/workflows/ci.yml/badge.svg)](https://github.com/bfxh/trit-agent-kernel/actions/workflows/ci.yml)

Rust 三值（ternary）**智能体内核（Agent Kernel，含编排）**。**实验阶段，WIP，不承诺稳定 API。**

本仓库从 [`bfxh/trit`](https://github.com/bfxh/trit) 中抽出智能体决策内核相关 crate，保留三值逻辑、义务/证据裁决、影子学习、引导干预与编排（`trit-orch`）。它不包含 `trit` 的位平面、GPU、训练、语言服务器等其它工具链。

> **与 [`bfxh/trit-mc`](https://github.com/bfxh/trit-mc) 的关系**：同一套智能体内核的两个落地切片。
> 本仓库是**智能体内核 + 编排**（`trit-core` / `trit-belnap` / `trit-schedule` / `trit-orch` / `trit-reasonix` / 无头 `trit-host` 宿主）；
> `bfxh/trit-mc` 是**面向 Minecraft 的具体宿主**（零依赖纯 std 的守护进程 + 游戏侧交互）。
> **内核以本仓库为准**，宿主仓库只实现 I/O 与游戏交互。
> 它是智能体的决策内核与编排层：每步输出 `True / Unknown / False`，`Unknown` 一律弃权；模型调用、工具执行与具体界面由宿主负责。

## 先看这里

- **名字**：Trit Agent Kernel（仓库 `trit-agent-kernel`）。
- **是干嘛的**：给智能体提供三值决策、义务/证据、预算、影子学习和编排；`trit-host` 是无头宿主，不是具体桌面或游戏界面。
- **怎么用**：先 `cargo test --workspace`；再 `cargo run -p trit-host -- --help`；上层组件从 [`docs/LIBRARY-STACK.md`](docs/LIBRARY-STACK.md) 的库引入入口开始。
- **前端接入**：先拿 [A 级交接包](docs/AGENT-TASKS/A-FRONTEND-HANDOFF.md)，再读 [FRONTEND-CONTRACT.md](docs/FRONTEND-CONTRACT.md)；不要从内核源码反推能力表。一键验收用 `bash scripts/frontend-contract-check.sh`。
- **本地测试**：测试产物写在 `%TEMP%`，会累积 `trit-*` 目录；定期跑 `cargo run -q -p trit-host --example clean_temp_dirs`，说明见 [docs/LOCAL-TESTING.md](docs/LOCAL-TESTING.md)。
- **人类面 / 智能体面**：README、面板和论文式看板给人看；模型/插件清单在 [`docs/agent-model-manifest.json`](docs/agent-model-manifest.json)，不要拿 README 当机器契约。

## Crates

| Crate | 作用 |
| --- | --- |
| `trit-core` | K3 / Ł3 / B3 三值语义、AST、位并行表示 |
| `trit-belnap` | Belnap 四值（B4 / FDE）的 opt-in 语义、真值表与 `consensus` / `gullibility` 合并 |
| `trit-schedule` | 三值依赖 DAG 的静态调度器 |
| `trit-orch` | 准入、快照、义务、预算、证据 rail、影子学习、引导/干预与 `tick` 主循环 |
| `trit-reasonix` | Reasonix 风格的完成声明、证据裁决与用量适配 |
| `trit-host` | 无头宿主：模型/工具循环、效果台账、JSONL 会话、上下文压缩、文件/Git 检查点 |

## 已实现

- 三值裁决：`True` / `Unknown` / `False`，以及 Belnap 冲突处理；四值证据判定与 `trit-belnap` 的 `B4` 可互转（`EvidenceVerdict::to_b4` / `from_b4`），已结算任务自身的证据冲突也会产出 `Adjudicate` 义务。
- 任务 brief、准入义务、预算与 claim/fencing。
- 写工具效果台账；证据不足时 completion 不会自证。
- 交接账本 `trit-orch delivery`：四态 `Sent → Delivered → Read → Acted` 落盘到 `.agent/delivery/<packet-id>.json`，包字节用 SHA-256 钉住；`gate` 只在 handoff gate 为 True 时补 `sent + delivered`，`check` 是只读预检，`acted` 必须带证据。见 [docs/DELIVERY.md](docs/DELIVERY.md)。
- 仓库身份门 `trit-orch repo-gate`：读 `.agent/repo.json`，在 `plan` / `dispatch` 前拒绝“在三进制主库接智能体任务”这类串仓；`trit-host run` 在 workspace 有 identity 时自动 fail-closed，也可用 `--repo-identity` / `--repo-expected <owner/repo> --task-kind agent` 显式强制；要跑完整门链用 `--gate-chain --handoff-packet <path> --alignment-manifest <path>`。见 [docs/REPO-BOUNDARY.md](docs/REPO-BOUNDARY.md) 与 [docs/GATE-CHAIN.md](docs/GATE-CHAIN.md)。
- 对齐门 `trit-orch alignment`：`alignment/1`–`alignment/3` 的目标树、需求父链、产物/证据/sha256/locator、non-goal、声明变更与 v3 run provenance；`aligned=0` / `unaligned=1` / `unknown=3`。见 [docs/ALIGNMENT.md](docs/ALIGNMENT.md)。
- 门链 `trit-orch gate-chain`：把 `repo-gate` → `delivery check` → `alignment` 固定成一条默认只读、stop-first 的链；只有 `True` 放行，`Unknown` / `False` 立即停链并把后续门记为 `skipped`，退出码 `0` / `1` / `3`；可选 `attach` / `--handoff-attach` 在门通过后补 `sent + delivered`，`trit-host run --gate-chain` 默认从 git 取 changed 子集，`--gate-chain-post` 在 run 后用实际变更复核，pre/post 报告可用 `--gate-chain-report` / `--gate-chain-post-report` 落盘，给了 `--session` 时结论写入 session JSONL。见 [docs/GATE-CHAIN.md](docs/GATE-CHAIN.md)。
- 影子策略学习：安全选择、增量/加权/窗口/跨宿主合并、Beta 先验与漂移窗口。
- 反事实信用 `trit-orch counterfactual`：以同类任务的历史基线做反事实对照，逐步给出 `True / Unknown / False` 裁决；只读、确定性，样本不足一律 `Unknown`。优势分可作影子选策的第一排序键，信号也可接进干预排序（同桶内前移，不改 `held` 与优先级）；host 侧由 `CreditFeed` 按轮接线喂影子学习器；每轮裁决落成 session 事件，恢复包与 fleet 汇总可直接带上信用分布；`counterfactual-actions` 还能逐步枚举替代策略的模型期望差。见 [docs/COUNTERFACTUAL-CREDIT.md](docs/COUNTERFACTUAL-CREDIT.md)。
- 引导遵循度、跨任务干预与主循环 `tick`；Prometheus 指标导出。
- 分层上下文组装初版：`Session/Project/Shared` scope、引用句柄、稳定前缀/动态尾段、印象对比、三值 autonomy、模型/推理 profile 与真实 usage 校准。
- 状态层：从 session 事件重建当前/进行中/压缩后的 AI 状态、压缩历史和校验结论；迁移 bundle 可携带该状态层。
- 上下文压缩：`compact_receipts` 保留最近回执，旧回执折叠为有界摘要（工具、失败 / 不确定、写入路径、输出首行摘录）；摘要预算计入 `max_chars`，截断标记也受单条预算约束；session 压缩事件与状态层会记录丢弃 / 截断的字符数，旧日志缺字段时按 0 兼容。
- Append-only 上下文投影：`ContextProjection` 的 canonical 回执只追加不删除；压缩只移动可见起点，并把 epoch / generation / freshness 写入 session 压缩事件、状态层与 Rebasis 义务。投影视图进入 `ProviderRequest` / OpenAI user prompt；完成裁决只接受当前 epoch 且 freshness 为 True 的回执；默认在新 epoch 出现成功且有断言的证据后恢复 freshness，`Manual` 策略交给宿主。压缩会 rebase Plan task epoch 并同步 Observation epoch / freshness。`SessionMigrationBundle` 可携带投影，prefix 不匹配时 freshness 降为 Unknown。`replay_projection` 可从 session 事件重建投影并校验 epoch/freshness 一致性。
- 权限与 write claim（B7.4 首版）：`PermissionGate` 支持 `Ask / Auto / Yolo`、deny / ask / allow 规则，deny 永远优先，`Ask` 无 approver 时 fail-closed；`WriteClaim` + `ClaimingTools` 把 `write_file` 限制在声明路径子树内，claim 存在时 shell 写入 fail-closed。包装器 opt-in，默认工具路径不变。`read_only` 只认宿主元数据、不接受模型自报；MCP `readOnlyHint` 仅展示。checkpoint 快照与 mutation journal 回滚走 cap-std、逐段拒绝符号链接祖先；工具子进程默认 `env_clear`，不继承 provider 凭据；远程执行面非 loopback 监听必须带 token，带 `Origin` 的请求一律拒绝。见 [docs/PERMISSIONS.md](docs/PERMISSIONS.md)。
- Supervisor：`ProcessSupervisor` 用 OS wait 线程检测退出并自动重启网关；`McpSupervisor` 做 stdio 握手、capability 协商、tools/resources/prompts 分页发现与调用、`McpToolExecutor` 把工具以 `mcp__server__tool` 暴露给模型工具循环（list_changed 动态增删、失败/超时回执）、内置 `OpenAiSamplingHandler`（text/image/audio、includeContext 并发实时读取资源正文）、roots/list_changed、`roots_watch` OS 文件事件监听、logging/setLevel、list_changed 自动刷新、断线重连，并发送含状态层/钩子/cache 的恢复包；采样上下文预取使用有界工作池（`resource_read_concurrency`，默认 8，不截断资源数量或正文长度）；`PortBridge` 保持前端端口常驻；`SupervisorRuntime` + CLI `--supervisor-config <json>` / `--mcp-sampling` 启动并守护 sidecar，运行结束刷新恢复包。
- 会话迁移：`SessionMigrationBundle` 携带上下文版本、钩子契约、状态层和 cache ledger；缓存只在 provider/model/prefix 兼容时复用，旧上下文只保留已有摘要。
- Provider 对接：`ContextPlan` 进入 `ProviderRequest`/OpenAI 消息；`context_search` / `context_add` / `context_read` 让 agent 自主搜索、加入动态上下文并读取句柄；inclusion receipt、实际 cache hit/miss 与按 prefix 聚合的 cache ledger 会被记录。
- Reasonix wire 回放（B7.1）：`WireUsage` / `WireEvent` / `WireTool` 版本化契约，保留未知上游字段，映射 usage → `HostUsage` / `TokenUsage` 与 `cacheDiagnostics` → `PrefixSignal`；`ReasonixWireProvider` 把事件流还原成模型步，`WireTool::to_provider_parts` 经真实工具目录补全 `command/paths/content`，`trit-host run --provider reasonix-wire --wire <json|jsonl>` 已接入现有工具循环。录制 `tool_result` 只切步，工具由宿主重新执行。见 [docs/REASONIX-WIRE.md](docs/REASONIX-WIRE.md)。
- 流式 Provider（B7.2，可选）：`StreamingProvider` / `OpenAiProvider::complete_stream` 支持 OpenAI-compatible SSE、文本 / reasoning / tool-call 增量累积、finish/usage 校验与 `[DONE]` 终止；默认 `Provider::complete` 同步路径不变。新增纯 `ConnectionHealth` 状态机；真实 DeepSeek 文本流与工具调用流 fixture 已纳入测试。
- 助手文本入账与多轮上下文（交互宿主批次 1）：`Proposal` / `ProviderResponse` / `SessionEvent::proposal` / `TurnStepRecord` / `TurnOutcome` 记录 `text` / `reasoning`；`ProviderRequest.assistant_history` 把最近 8 步、单条 4096 字符带入下一轮 user JSON；四协议解析与三处流式 `finish()` 保留文本；纯文本回合不再报 `EmptyProposal`。文本只做展示与上下文，不参与完成裁决。见 [docs/INTERACTIVE-HOSTING-PLAN.md](docs/INTERACTIVE-HOSTING-PLAN.md)。
- 流式增量与回合观察（交互宿主批次 2）：`ProviderModel::with_stream_sink` 在 provider 支持流式时转发 `TextDelta*` → `ToolCallDelta*` → `Usage` → `Finish` → `Done`，否则回退同步 `complete`；`AgentHost::with_observer` 在每条事件落盘前通知宿主，无 session 时仍收到。增量不写 JSONL，observer 回调无返回值（背压由宿主处理）。见 [docs/INTERACTIVE-HOSTING-PLAN.md](docs/INTERACTIVE-HOSTING-PLAN.md)。
- 协作式取消收口（交互宿主批次 3）：`AgentHost::with_cancel` 在步骤开始、模型返回后、工具批次前与每条非并行工具前检查取消；命中时补记未回执请求的 `in_doubt` 回执、把已 `prepare` 的效果在 `Ledger` 里保守记为 `Unknown`，追加 `turn_cancelled` 后返回 `AgentError::Cancelled`。`resume_turn` 把 `turn_cancelled` 视同收尾（不可续跑）；`state_layer` / `session_scan` / `session_index` 同步收口；CLI `run` 安装 Ctrl-C 令牌。见 [docs/INTERACTIVE-HOSTING-PLAN.md](docs/INTERACTIVE-HOSTING-PLAN.md)。
- 交互式权限应答（交互宿主批次 4）：`ChannelApprover` 以 `std::sync::mpsc` 双通道实现 `PermissionApprover`，`approve` 把 `PendingApproval { call_id, tool, command, paths, read_only }` 交给宿主应答线程并阻塞等待 `bool`；`ApprovalHost::next_request` / `answer` 提供应答循环，`with_timeout` 超时按 `on_timeout` 收口（默认拒绝），通道断开同样 fail-closed；应答可以预投递，但每个请求仍按序可见、不得跳过。不装 approver 时 `Ask` 行为不变。见 [docs/INTERACTIVE-HOSTING.md](docs/INTERACTIVE-HOSTING.md)。
- CLI：`--context-catalog <json>` 启用 agent 自主上下文；`--context-read-budget` / `--context-read-max` 限制单轮/单次读取；`--cache-hit-threshold`、`--cache-low-hit-policy`、`--cache-window-samples`/`--cache-window-ms`、`--cache-pressure-scale-bp`、`--cache-search-scale-bp`、`--cache-search-order`、`--cache-task-selection`、`--cache-ledger <json>` 控制校准窗口、低命中策略、搜索排序/候选、动态预算、任务选批压力与可选 ledger 持久化；运行结束向 stderr 输出 cache ledger；`--supervisor-config <json>` 启动受监督的 gateway/MCP sidecar，并自动把发现的 MCP 工具接入模型工具循环。
- Cache 校准：`AgentContextPlanner` 与 AgentHost 共享 `CacheLedger`；ledger 按 provider + model + prefix 聚合、只用窗口内精确样本计算校准率；`--resume` 会从历史 `Proposal.context` 重建 ledger；同一桶至少有 3 次精确观测后，实际命中率覆盖下一轮 `hit_potential` 并写入 `observed_hit_rate_bp` / `calibration`；`CacheLedger` 支持 TTL / LRU / 最大条目数回收，按命中质量分为 hot / warm / cold 三层（容量回收先淘汰 cold），并可把低优先级条目压缩成摘要。宿主会对比 inclusion receipt 的 prefix fingerprint，变化时即使 provider 未上报 `prefix_changed` 也产生 Rebasis 义务。
- 内核-前端能力门禁：`FeatureGate` 按 `api_level`、前端能力表、依赖和显式开关决定启用 / 关闭 / 锁住；锁住的能力对前端隐藏并产生带 owner 的通知，扩展坞按组 fail-closed。实现见 `frontend_compat.rs`，契约见 `docs/FRONTEND-CONTRACT.md`。
- 远程子 agent（最小真实传输）：`run_remote_subagent` 把 subagent 帧以 `application/x-trit-frame` 单次 `POST` 送到 `RemoteEndpoint`（可选 Bearer、整请求超时、不跟随重定向、响应体 ≤ 8 MiB + 4，并携带幂等键 `X-Trit-Idempotency`）；`trit-host remote-echo` 是参考服务端（可选 Bearer，校验用 SHA-256 摘要 + 常量时间比较，带键请求按 `task@epoch` 去重，本地缓存 1024 条 / 64 MiB、`--max-cache-bytes` 可调并按写入顺序 FIFO 淘汰，缓存默认保留 1h（`--cache-ttl-ms` 可调、0 关闭，过期条目在命中或写入时清理），同键并发请求在端点内串行等待首个结果回放，`--max-connections` 默认 64、超额 503，`GET /health` 提供走同一 Bearer 的只读存活探针，请求行/头有界（单行 8 KiB、总计 64 KiB、最多 64 个，超限 431），请求行+头部+请求体共享总读取时限（默认 60s，`--request-read-timeout-ms` 可调、0 关闭，慢速滴流到点 408），`trit-host remote-exec` 是真实执行端点（按请求 spawn `subagent-run`，可用 `--workspace-root` 为每个任务隔离 `<root>/<task>`，又以计划作用域进一步隔离为 `<root>/<scope>/<task>`，并以 `{task}`/`{workspace}` 展开脚本路径，子进程 stdout 有界读到 8 MiB + 4，超限即 kill 并返回执行错误）。非 2xx / 空体 / 截断 / 超限 / 传输失败都不产生 `Completed`；节点发现仍不在范围。见 [docs/PLANNER-FLEET.md](docs/PLANNER-FLEET.md)。
- 跨机调度（第一切片）：`NodeTable` 按 `in_flight / max_in_flight` 负载比选节点、按节点容量准入并对连续失败的节点隔离；`run_remote_plan` 复用 fleet 的 DAG/并发/失败传播，把任务派到静态 `RemoteNode` 表，报告保留每任务节点归属、每次尝试记录、精确 `Aborted`/`Failed` 状态与节点快照；节点级失败可显式开启有界换机重试（同幂等键，默认 0 次）；`RemotePlanConfig::with_scope` / `remote-plan` 输入的 `scope` 给幂等键与 workspace 加计划命名空间，避免不同计划同名任务互相回放或共写目录；用户取消会按幂等键经 `/cancel` 传播（同一键的并发请求全部置位，等待/睡眠/执行前立即中止，`remote-exec` 直接 kill 子进程），跨机派发把在途任务记为 `Aborted` 且不误判节点故障；账本租约被其他持有者接管时以 `Superseded` 归还节点容量（不计故障、不隔离），换机重试会等待新持有者并回放其完成帧；服务端执行时限到点回 `Aborted` 时记 `OverBudget`，同样不隔离节点并按重试预算换机；`trit-host remote-plan` 提供跨机演练 CLI（读任务与节点 JSON，输出带 `attempts`/`nodes`/`probes` 的报告，`--health <path>` 跨运行保存节点健康并跳过已隔离节点；配 `--probe` 时先对隔离节点发 `GET /health`，成功才通过 `NodeTable::readmit` 重新放行，失败保持隔离并写入报告的 `probes`；配 `--probe-interval-ms`（需 `--health`）时在本次演练期间周期探测隔离节点，成功即重新放行后续任务，探测事件同样写入 `probes`；配 `--probe` 或 `--probe-interval-ms` 时可用 `--probe-concurrency N`（默认串行、上限 64）让一次扫描并行探测（单个节点成功即放行，不必等最慢探测），事件仍按节点 id 升序；配 `--health` 时默认每 30s 把节点表快照写回健康文件（`--health-flush-ms` 可调、0 关闭，写回线程清零 `in_flight` 并在计划结束后先停止再最终写回，中途崩溃最多丢一个周期）；配 `--health-max-age-ms N`（需配 `--probe` 或 `--probe-interval-ms`）时，健康文件里超过 N ms 未更新的 `healthy=true` 条目先按未知隔离，并在报告 `stale` 中列出，只有探测成功后才重新参与派发；全隔离启动仍需同时配 `--probe` 做首次放行；库级 `run_remote_plan_with_table` 用 `RemotePlanConfig::with_health_probe_on_start` / `with_health_probe_interval` / `with_health_probe_concurrency` / `with_health_max_age` 提供同样能力并返回 `RemotePlanReport::probes` / `stale_nodes`，CLI 只负责映射参数与健康文件读写）。动态节点发现与无限自动重试仍不在范围；跨运行健康恢复由 `remote-health` 守护承担（见下一条），它不会自动拉起计划进程。见 [docs/PLANNER-FLEET.md](docs/PLANNER-FLEET.md)。
- 跨运行节点健康守护：`probe_remote_health_file` 读取节点表与 `Vec<NodeSnapshot>` 健康文件，只探测已隔离节点；`GET /health` 成功即写回 `healthy`（保留累计 `attempts/failures`，清零 `in_flight`），失败保持隔离并记录原因；文件不存在时按全部健康初始化并写出。`trit-host remote-health --nodes <json> --health <path> [--interval-ms N] [--once] [--probe-concurrency N] [--probe-all]` 默认常驻、每轮重读节点表并输出一行 JSON，节点增删或 token 轮换无需重启（节点文件应完整落盘，解析失败守护会 fail-closed 退出）；`--once` 适合 cron / 任务计划程序；`--probe-concurrency` 默认 4、上限 64，只并行 `GET /health`，事件与快照仍按节点 id 升序输出，`1` 恢复串行；默认只探已隔离节点，`--probe-all` 连健康节点一起探（成功只刷新 `updated_at_ms`、不算重新入列，失败就地隔离），用来抓住「快照写着健康但机器已经死了」。健康文件里不在本次节点表的旧节点保留原快照但不再探测，并在 `ignored` 中报告。同一健康文件由 `<health>.lock` 上的 OS 排他锁保证只有一个守护实例，进程退出（包括崩溃）自动释放；所有写者（`remote-health` 与 `remote-plan`）先在 `<health>.write.lock` 上取短临界区，读回旧文件并合并本次未覆盖的节点（表外条目保留，按 id 升序），再写进程唯一临时文件并直接替换，避免整份覆盖别家节点、半截文件或读者看到目标短暂缺失；健康条目带节点级 `updated_at_ms`（旧文件缺省 0），同一节点只接受时间戳不旧于磁盘的写入，时间戳相同才按后写覆盖，避免 `remote-plan` 后台写回用旧快照把别处刚恢复/刚隔离的状态改回去。见 [docs/PLANNER-FLEET.md](docs/PLANNER-FLEET.md)。
- 跨机幂等账本（完成结果至多一次）：`trit-host remote-ledger` 提供 `/claim`、`/renew` 与 `/complete`（Bearer 校验用 SHA-256 摘要 + 常量时间比较，另有走同一 Bearer 的只读 `GET /health` 存活探针，不触碰账本状态），`remote-echo --ledger <url>` 接入后所有带键请求先 claim 再执行、完成帧跨节点回放；账本不可达时 fail-closed，占位 TTL 过期才允许接管；`--state <path>` 追加完成帧与占位租约，重启后完成帧仍能回放、未过期租约仍由原持有者持有；同一路径由 `<path>.lock` 上的 OS 排他锁保证只有一个账本进程，重复启动直接失败、进程退出自动释放，避免两个实例各自回放/压缩互相覆盖；连接并发默认 64（`--max-connections`，超额直接 503、不排队不 spawn）；请求读取总时限默认 60s（`--request-read-timeout-ms`，0 关闭，慢速滴流到点 408），请求行/头另有单行 8 KiB、总计 64 KiB、最多 64 个的上限；键数默认 4096、字节上限默认 64 MiB（`--max-state-bytes`，按完成帧估算），超限按 key 淘汰并压缩 JSONL，物理日志保持在约 1.5 倍上限内（另加至多 `max_entries` 条占位记录）；执行期间按 `--ledger-renew-ms`（默认 10s）调 `/renew` 续租，任务超过 `pending_ttl` 不会被误判过期；`/claim` 返回的 `X-Trit-Lease` 持有者令牌必须随 `/renew` 与 `/complete` 携带，过期接管后旧持有者的续租/完成一律 403；心跳收到 403/404 或 `X-Trit-Lease-Done` 会中止本机在途执行并回带 `X-Trit-Lease-Lost` 的 `Aborted`，不写完成；完成记录保存写入者令牌，旧持有者即使键已完成也只能拿到 403/`Aborted`，不会返回自己的旧结果；`remote-echo` / `remote-exec` 的 `--request-timeout-ms` 从请求体解码后给执行阶段设服务端墙钟上限（不含头/体上传，上传由请求读取总时限、30s socket 超时与长度上限约束），覆盖账本等待、睡眠与 Exec 子进程，到点取消并以带 `X-Trit-Deadline-Exceeded` 的 `Aborted` 返回，不登记完成、不写本地缓存。见 [docs/PLANNER-FLEET.md](docs/PLANNER-FLEET.md)。
- 静态能力诊断（B7.8 首刀）：`trit-host diagnostics --workspace <dir> [--session <jsonl>] [--db <path>]` 输出只读 JSON（kernel schema 版本、内置工具目录、write journal 对账、可选会话/投影摘要与 warnings）；不启动 MCP/gateway/子进程，也不创建目录或账本。见 [docs/DIAGNOSTICS.md](docs/DIAGNOSTICS.md)。
- 技能目录发现（B7.9 首刀）：`discover_skills` 扫描目录树里的 `SKILL.md`，解析 frontmatter 子集（标量 / 块列表 / 内联列表 / 折叠块、`trigger(s)`、`tools`、`read_only`、`disabled`），按路径升序注册、同名先到先得（后者记 `shadowed`），`disabled: true` 记 `disabled` 并可带 `disable_reason`，解析失败带行号记 `errors` 且不中断扫描；`trit-host skills --dir <path> [--max-depth N] [--max-prompt-chars N] [--json] [--match <text>] [--strict]` 输出清单与诊断，只读、不授予工具、不注入 prompt；`trit-host run --skill <name> --skills-dir <dir>` 可显式取技能正文追加到 objective，并由 `ToolPolicy` 执行 `tools` 白名单与 `read_only`。见 [docs/SKILLS.md](docs/SKILLS.md)。
- Hook 动作执行（B7.9）：`HookExecutor` 执行声明式动作 `noop` / `warn[: message]` / `deny[: reason]`，按注册顺序求值、首个 deny 短路；`deny` 只允许 `pre_tool`，未知动作、非法 glob、事件/工具形状不符都在注册期或求值前 fail-closed；`trit-host hooks --file <json> --event <event> [--tool <name>] [--json]` 做一次求值，deny 退出 1；`HookTools` 已接入 `run` / `plan-exec` 工具循环（`--hooks`），pre_tool deny 后内层工具不会执行。不启动进程、不执行 shell。见 [docs/EXTENSIONS.md](docs/EXTENSIONS.md)。
- 记忆持久化与归档（B7.9 首刀）：`MemoryFile` 把 `MemoryStore` 落盘到 `<root>/.agent/memory/memory.json`（版本化 schema `trit.memory/1`，未知版本 fail-closed、未知字段容忍），每次变更 revision +1，更新/删除的旧值追加到 `memory.archive.jsonl`；主文件用同目录临时文件 + rename 原子替换，归档先写、主文件后写。`trit-host memory --workspace <dir> <add|update|remove|list|search|archive>` 提供 CLI，`search` 复用 BM25 且 `Secret` 默认不参与检索（`--allow-secret` 显式放开），`list` / `search` / `archive` 只读不建目录。`memory_add` / `memory_remove` / `memory_search` / `memory_list` 已进入默认工具目录与工具循环；写入需 `--allow-write`，`Secret` 默认不参与检索，需显式 `allow_secret`。见 [docs/MEMORY.md](docs/MEMORY.md)。
- Serve 全链路（B7.8）：`SessionApiServer` 以真实 `TcpListener` 提供 HTTP/1.1 + SSE（心跳、重连提示、连接上限、Bearer 准入），六条会话路由 + `/api/chat` + `POST /api/session` 创建会话（内联库对象或 `library_id` 经 resolver 解析）全部接线；`/v1/session/status` 返回全库摘要，`POST /v1/turn` 是 `/api/chat` 别名，`GET /v1/events` 是全局 SSE。`trit-host serve --workspace <dir> [--bind] [--token] [--origin]... [--libraries <json>] [--no-store] [--max-connections] [--chat-limit] [--once]` 默认落盘 `<workspace>/.agent/session-library`，只监听 loopback。见 [docs/API-SESSION-LIBRARY.md](docs/API-SESSION-LIBRARY.md)。
- 无头 agent：多协议 provider（OpenAI Chat / OpenAI Responses / Azure OpenAI / DeepSeek / 阿里百炼 DashScope / AWS Bedrock Converse / Google Vertex AI / Anthropic Messages / Gemini generateContent，共 9 种）、scripted replay、session JSONL、崩溃续跑。Bedrock 支持 Bearer 与 SigV4（AK/SK）两种认证，流式走 `/converse-stream` 二进制帧（prelude 与整帧 CRC32 校验）；协议差异、环境变量与边界见 [docs/PROTOCOLS.md](docs/PROTOCOLS.md)。
- 会话投影索引（B7.7）：`SessionIndex` 把 session JSONL 投影成 SQLite（`meta` / `records` / `turns`），JSONL 仍是唯一权威、投影可随时删除重建；`trit-host session-index --session <jsonl> --db <path> --rebuild` 先写暂存库再原子替换，`--verify` 在暂存库重建后逐行比对，投影缺失或被篡改时退出 1。见 [docs/SESSION-INDEX.md](docs/SESSION-INDEX.md)。
- 会话归档（B7.7）：`trit-host session-archive --root <dir> [--archive <dir>] [--keep-days N] [--apply]` 汇总会话（任务数、未收尾 turn、`in_doubt`、坏行、按项目分组），并把冷会话移动到归档目录、逐条写 `manifest.jsonl`；默认只演练，拒绝覆盖与符号链接。见 [docs/SESSION-ARCHIVE.md](docs/SESSION-ARCHIVE.md)。
- 单轮产出与效率报告：`TurnOutcome.metrics` 记录本轮实际观测（步数 / `max_steps`、模型调用、工具调用、成功 / 失败 / 不确定数、token 总量与每步 token、缓存命中、墙钟耗时、是否完成）；比率统一用 basis point，分母为 0 时输出 `null`，不伪造 0% 或 100%。`trit-host run` 默认输出 Markdown 报告（状态、步数预算、指标表、工具回执表、待补证义务），需要机器消费时用 `--output-format json`；`subagent-run` / `trit-subagent` / fleet 的 `content` 同样承载 Markdown，`session-status` 输出 `latest_metrics`。指标只做观测与复盘，不参与完成裁决。
- 文件级 checkpoint/rewind：预检、symlink/类型拒绝、应用失败逆序回滚。
- Git 影子仓库 checkpoint：每 turn 独立快照，`read-tree` 回退，忽略路径/嵌套仓库/路径碰撞 fail-closed。
- 工具边界：`cap-std` 目录能力、symlink/硬链接拒绝、shell 默认拒绝并要求 OS 沙箱（`--sandbox <program>`，或 `--sandbox builtin` 使用内置 Linux bwrap / macOS sandbox-exec / Windows AppContainer）；原生 `search_code`/`glob` 使用 ripgrep 同源 ignore/regex/globset，尊重 `.gitignore`，无需 shell；无沙箱 shell 默认复用持久 bash 会话（cwd/env 保持），沙箱模式仍逐条执行。见 [docs/SANDBOX.md](docs/SANDBOX.md)。
- 跨进程写租约 `OperationLease`：`.agent/write-lease` 上的 OS 排他锁 + `epoch` fencing；`ClaimingTools::with_lease` 在每次非只读调用前校验 token，失效 fail-closed，另一个持有者占用时返回 `LeaseError::Busy`；`trit-host run --write-claim <path>... [--write-lease <owner>]` 可直接启用（claim 支持文件/子树前缀与 glob）。见 [docs/LEASE.md](docs/LEASE.md)。
- 写入账本 `MutationJournal`：`--write-journal` 记录每次写前后的 `begin`/`finish` 并备份原文件，成功闭合后立即回收 pre-image；`trit-host journal-status --workspace <dir> [--rollback] [--prune]` 对账 `in_doubt`，`--rollback` 用备份恢复未闭合的写，`--prune` 清理已成功闭合与无记录的备份目录（失败/未闭合保留）。见 [docs/LEASE.md](docs/LEASE.md)。

## 快速开始

需要 Rust 1.101+；Git 后端额外需要 `git`。

```bash
cargo test --workspace
cargo run -p trit-host -- --help
```

脚本化回放：

```bash
cargo run -p trit-host -- run \
  --task "write a.txt" \
  --workspace ./workspace \
  --script proposals.json \
  --allow-write \
  --session ./session.jsonl \
  --checkpoint-dir ./checkpoints \
  --checkpoint-backend git
```

回退：

```bash
cargo run -p trit-host -- rewind \
  --session ./session.jsonl \
  --checkpoint-dir ./checkpoints \
  --checkpoint-backend git \
  --workspace ./workspace \
  --turn 0
```

## 安全边界

- `bash` 默认关闭；开启后需要宿主提供外部 OS 沙箱（bwrap / sandbox-exec / 自定义 wrapper），或显式 `--allow-unsandboxed-shell` 降级。
- 持久 bash 仅在无沙箱降级路径启用，cwd/env 会跨命令保留；沙箱模式为每条命令独立进程。
- 检查点回退默认对 shell 命令 fail-closed；`--allow-unrewindable` 才放行。
- Git 后端只管理非忽略的普通文件与受支持的 symlink；`.gitignore` 路径、嵌套仓库/子模块、工作区外路径、网络/数据库等副作用不可回退。
- 回退的“原子”是进程内语义：应用失败会回滚；进程中途崩溃没有持久化 journal，不会自动恢复半完成回退。
- Session JSONL 可能包含工具输出，宿主应按敏感数据管理（脱敏/轮转不在本层）。

## 形式化验证门（内嵌 trit-core 的 K3 语义）

`verified-core` workflow 在每次 PR / push `main` 时，从主库 `bfxh/trit` 的 `main`
取 Verus 验证锚点（`verus/` + `scripts/verify.py`），对**本仓内嵌的
`crates/trit-core`** 做：

- K3 规格与代数律的 Verus 证明；
- 3×3 完备穷举对拍本仓 `Ternary` 的 `!`/`&`/`|`/`^` 与 `index()`。

验证锚点不提交到本仓（单一来源），由 workflow 临时取用；本地复跑见
[主库 docs/engineering/VERIFICATION.md](https://github.com/bfxh/trit/blob/main/docs/engineering/VERIFICATION.md)。
未验证：Ł3/B3/四值、位平面/批量实现、并发与 unsafe、Verus/z3/Rust 编译器可信基。

## 文档

- [docs/README.md](docs/README.md)：按用户 / 前端 / 上层组件 / 维护者划分的文档地图。
- [REPO-BOUNDARY.md](docs/REPO-BOUNDARY.md)：三进制主库 / 智能体内核 / 宿主的边界，以及 `repo-gate` 串仓防护。
- [ALIGNMENT.md](docs/ALIGNMENT.md)：`alignment/1`–`alignment/3` 的目标树、需求父链、产物/证据、non-goal、声明变更与 run provenance。
- [DELIVERY.md](docs/DELIVERY.md)：交接四态账本、`trit-orch delivery` CLI、包字节钉住与诚实边界。
- [GATE-CHAIN.md](docs/GATE-CHAIN.md)：三门串联的顺序、默认只读约束、stop-first 与 `gate-chain/1` 报告。
- [AGENT-MODEL-MANIFEST.md](docs/AGENT-MODEL-MANIFEST.md)：智能体 / 模型 / 插件清单、人类面与智能体面分工、多模态准入与论文式面板契约。
- [CONTEXT-ORCHESTRATION.md](docs/CONTEXT-ORCHESTRATION.md)：上下文引用/复用、会话地址、推理记录、语义判断、调用缝合与交互式 UI 提案。
- [SESSION-MIGRATION.md](docs/SESSION-MIGRATION.md)：会话/缓存/上下文版本/钩子迁移契约，以及网关/MCP 自动重启与恢复的 supervisor 实现。
- [KERNEL-REASONIX-FUSION.md](docs/KERNEL-REASONIX-FUSION.md)：与 Reasonix 的组合边界、认证平面与 Rust 迁移策略。
- [TERNARY-ORCHESTRATION.md](docs/TERNARY-ORCHESTRATION.md)：三值编排模型。
- [TRACE-AND-TIME.md](docs/TRACE-AND-TIME.md)：轨迹、重放与时间语义。
- [STARTUP-AND-GAME-MODE.md](docs/STARTUP-AND-GAME-MODE.md)：开机调度、桌面清理、游戏模式与外部关闭方式。
- [FRONTEND-CONTRACT.md](docs/FRONTEND-CONTRACT.md)：内核 / 前端能力协商、锁住 / 隐藏规则、扩展坞 fail-closed 与通知。
- [A-FRONTEND-HANDOFF.md](docs/AGENT-TASKS/A-FRONTEND-HANDOFF.md)：前端接入交接包（自包含起点、验收命令、golden、禁区与回退）。
- [RESPONSIBILITY.md](docs/RESPONSIBILITY.md)：五类问题的责任分层、通知渠道、升级时限与原始库移交。
- [LIBRARY-STACK.md](docs/LIBRARY-STACK.md)：依赖方向、三进制原生库使用规则、新库准入与第三方库政策。
- [RIGHTS.md](docs/RIGHTS.md)：分层许可、商业使用、贡献授权、Reasonix 移植与全仓权益清单。
- [MERGE-POLICY.md](docs/MERGE-POLICY.md)：合并批次、顺序、门禁、停止条件、回退与当前队列。
- [REASONIX-PORT-MATRIX.md](docs/REASONIX-PORT-MATRIX.md)：Reasonix 能力基线、当前落点、差距与 B7.1–B7.9 Rust 移植批次。
- [REASONIX-WIRE.md](docs/REASONIX-WIRE.md)：Reasonix 事件流回放语义、工具映射、用量信号与 CLI。
- [crates/trit-orch/docs/COORDINATION.md](crates/trit-orch/docs/COORDINATION.md)：协调/派发设计。

## 平台支持

- CI 在 Ubuntu、Windows、macOS 跑 fmt / clippy / 全量测试。
- CI 额外做 ARM64 整工作区 `cargo check`，以及 LoongArch64 核心 crates（`trit-core` / `trit-schedule` / `trit-orch` / `trit-reasonix`）的 `cargo check`；`trit-host` 的 LoongArch 构建仍受 TLS 依赖限制，未宣称支持。
- Linux 使用 inotify、macOS 使用 FSEvents、Windows 使用 ReadDirectoryChangesW 做 roots 监听；持久 shell 优先 bash，Windows 显式走 Git Bash。
- 国产系统（麒麟 / 统信 UOS、ARM64 / LoongArch 等）尚未完成运行时验证；当前只有编译门，
  不宣称支持。平台矩阵、验证步骤与未完成项见 [docs/PLATFORM-SUPPORT.md](docs/PLATFORM-SUPPORT.md)；
  在目标机器实测通过前保持“未验证”。

## 来源与状态

代码抽取自 `bfxh/trit` 的 `1a91f6f`，并包含随后完成的检查点原子回退与 Git 保真契约改动。原仓库保留完整历史与其它工具链 crate。

当前仍是开发中版本：API、schema 与安全边界可能继续变化。欢迎 issue 讨论，暂不承诺合并节奏。

## License

MIT OR Apache-2.0，见 [LICENSE-MIT](LICENSE-MIT) 与 [LICENSE-APACHE](LICENSE-APACHE)。
