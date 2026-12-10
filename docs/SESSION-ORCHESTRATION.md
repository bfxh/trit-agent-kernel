# 多会话扫描、分配与调度

> 状态：已实现为 `crates/trit-host/src/session_*.rs`、`trit-host session-*` 与 `remote-ledger` CLI。
> 原则：写操作默认 dry-run；写目标不覆盖；只读适配的会话永不自动派发；预算耗尽 fail closed。

## 0. 一句话

扫描会话目录 → 生成确定性分配 → 自动/手动派发 → 并发执行 → 结果回填 → 对账防假完成。

这条链路只做“会话之间的事”，不替模型做语义判断，也不把 UI 状态写进内核。

## 1. 命令链

| 命令 | 作用 | 默认 |
| --- | --- | --- |
| `session-scan --root <dir>... [--cache <path>]` | 扫描会话、任务、链接、健康信息 | 只读 |
| `session-plan --root <dir>... [--cache <path>]` | 生成 resume/inspect/idle/skip 分配 | 只读 |
| `session-auto --root <dir>... [--max-items N] [--cache <path>]` | 只自动派发 `resume` 项 | dry-run |
| `session-advance --root <dir>... [--workspace <dir>] [--cache <path>] [--budget-cny F]` | 一条命令：scan → plan → auto dispatch → fleet run → callback → verify | dry-run |
| `session-dispatch --root <dir>... [--cache <path>]` | 手动派发全部 `resume` 项 | dry-run |
| `session-run --session <resume.jsonl> [--apply]` | 读取派发单并执行单任务 | dry-run |
| `session-callback --root <dir>... [--apply]` | 写 parent 的 `delegations.jsonl` | dry-run |
| `session-callback-verify --root <dir>...` | 对账回填记录与 child 当前状态 | 只读 |
| `session-fleet --root <dir>... [--workers N] [--budget-tokens N] [--cache <path>]` | 生成依赖分层 + 预算 | 只读 |
| `session-fleet-run --root <dir>... [--workspace <dir>] [--allow-workspace <dir>]... [--workers N] [--retry N] [--budget-tokens N] [--budget-cny F] [--cache <path>]` | 并发执行 + 自动回填 + 对账；会话 meta 的 workspace 必须落在 `--workspace` 或显式 `--allow-workspace` 根内 | dry-run |
| `session-fleet-remote --root <dir>... --nodes <node-table.json> [--retry N] [--scope S] [--apply]` | 把 fleet 任务按节点表跨机派发 | dry-run |
| `remote-ledger --token-budget N [--cny-budget F] [--pricing-model <name>]` | 跨机 claim/complete 的 token/人民币预算；美元计价优先用宿主侧模型 | 预算不设则不限 |

## 2. 数据流

```text
SessionScanReport
  root:       第一个扫描根（兼容单根调用）
  roots[]:    全部扫描根；多根结果合并成一份报告
  sessions[]: id/role/format/project/tasks/open_turn/in_doubt/last_gate
  links[]:    planner_executor | parent_child

SessionPlanReport
  items[]: priority + action(resume|inspect|idle|skip) + task + links
  unassigned[]: 链接指向未扫描会话

DispatchReport
  items[]: source_session/task/target_path/action/applied
  skipped[]: 非 resume、非 Trit、无 task

SessionFleetReport
  tasks[]: id/task/deps/workspace/parent/max_tokens
  layers[][]: 同层可并发
  cyclic[]: 有环任务，不调度

`workspace` 来自会话 meta 的 project/project_path。`build_plan` 把它写进
`TaskSpec.workspace`，写集只在同一 workspace 内比较；`execute_fleet` 按任务
`workspace` 路由各自的 root，缺失时回退到 `--workspace`。

DelegationResult（parent 目录 delegations.jsonl）
  parent/child/task/status/steps/child_records/child_modified_ms
```

## 3. 分配与派发的物理门

- 只有 `action = resume` 且 `format = trit` 的会话会被派发。
- `in_doubt > 0`、最后一次门链阻断、坏行 → `inspect`，不自动续跑。
- Reasonix `role/content` 会话只读适配；`session-auto` 永不派发它们。
- 派发单写入 `<source>.resume.jsonl`；目标已存在时改用 `.resume.<n>.jsonl`，绝不覆盖。
- 派发单只写一条 `TurnStarted`，`objective` 记录来源会话。
- `session-run` 写到新的 `<resume>.run.jsonl`，不污染派发单。
- `session-fleet-run` 每任务写到 `<task>.jsonl`，写权限沿用 `WorkspaceConfig`（默认只读）。
- 会话 meta 的 `project` / `project_path` 是不可信输入：执行前 canonicalize，任务 workspace 必须等于 `--workspace` 回退根或落在显式 `--allow-workspace` 根内，symlink 逃逸同样拒绝。

## 4. 执行与失败语义

- 调度复用 `trit_orch::fleet::execute_with_handoff` + `trit-schedule` runtime；每个任务只把直接上游已证实产出的内容附到 objective，失败/未执行上游不进入子任务上下文。
- `workers` 是并发上限；依赖来自 `parent_child` / `planner_executor` 链接。
- 第一个任务失败后不再启动新任务；未启动项进 `cancelled` / `deferred`。
- `--retry N` 只重跑 `deferred + failed` 子集，移除集合外依赖后重新分层；且只在该轮失败类别为 `Transient` 时生效。`Policy` / `Semantic` / `Unverified` / `Unknown` 不自动重跑——同一输入只会重复同一个错误，应先换路径、补证据或问人。
- Ctrl-C 接 `CancelToken`（Unix SIGINT / Windows SetConsoleCtrlHandler），协作式取消。
- 每个任务独立 provider/model，但共享 `ureq::Agent` 连接池。
- 内核并发：同一 proposal 内全是只读工具（`read_file`/`search_code`/`glob`）时走 `ToolExecutor::execute_batch` 并行执行，写工具与 `bash` 保持串行；多任务并发由 `trit_orch::fleet` 的 `workers` 控制。
- `tools_batch`：一次调用执行 1..=64 个只读工具（`read_file`/`search_code`/`glob`/`download`），返回按调用截断的紧凑结果，减少模型往返与上下文开销；写工具与 `bash` 不进批量。
- MCP 路由（`McpToolClient::routes`）有 5s 缓存与 `invalidate`，避免高频工具调用重复重建。
- MCP 的 `readOnlyHint` 仅保留在 route 与 `trit-host tools` 展示，不进入 `ToolSpec.read_only`、并行判断或权限授权。
- GPU：内核与 CLI 不承载模型推理，GPU 加速属于 provider 侧；本层只做线程级并行，不对本地推理做承诺。

### 崩溃续跑（中间状态恢复）

- `run --resume` / `session-advance --resume` 会先看 session 里最后一个 turn：没有 `TurnFinished` 且 task 对得上，就从它的断点继续，而不是新起一个 turn 重跑。
- 恢复只采纳确定事实：`ToolCompleted` 的回执照旧计入证据；`ToolRequested` 之后没有回执的请求补记为 `in_doubt`，既不当作成功、也不重放，由模型在重跑的这一步决定是否重试。
- 断点若停在某一步的工具执行中，该 step 的 proposal 会重跑（`next_step` 退回该 step）；否则从 `step + 1` 继续。
- 附带恢复：已消耗 token、上下文投影（`context_projection::replay`）、effect 台账（`Confirmed`/`Unknown`）、以及该 turn 早期步骤的提议历史（`TurnContext.history`：每步提过哪些工具调用、是否声明过完成），模型能从断点接上自己走过的一半。
- 不恢复的部分只有模型侧的推理文本本身：provider 不保存这些内容，恢复后的第一步由模型基于回执与历史重新决策。
- 恢复不了（日志损坏、断点属于别的 task、turn 已收尾）时退回旧语义：先把未完成的 `<task>.jsonl` 归档为 `<task>.prev-<ms>.jsonl` 再重跑。

## 5. 预算与成本

- 本地：`--budget-tokens` 只分给可执行任务；每个任务先拿 1 份保底，剩余按 `1 + 传递下游数` 的权重分配，上游多拿以生产 handoff，叶子不会被饿死；环成员不占预算，比例余数按计划顺序补齐，分配总额恰好等于预算。预算小于可执行任务数时 fail closed，不写半截预算。
- 运行时重排：计划期额度只是基线；`BudgetLedger` 在任务启动时发放“基线 + 当前结余中未启动任务可均分的一份”，完成后把 `claim - 实际 tokens` 退回结余，后启动的任务能吃到上游省下的额度。领取/结算只持短锁，不跨模型调用；重试按子集重建额度池，不把上一轮余额串进来。
- 跨机：`remote-ledger` 累计 `/complete` 帧的 token 与美元（优先用宿主侧 `--pricing-model` / `TRIT_MODEL` 计价，未配置才回退帧自报的 `model + usage`）；达到 `--token-budget` 或 `--cny-budget` 后新 `/claim` 返回 503；配了美元预算却算不出价（usage 有、模型/价目表缺）时 `/complete` 返回 400，不再静默按 0 计；已完成键的 `Done` 回放不受预算影响，恢复期仍能取回结果。
- 预算随状态文件回放，ledger 重启不清零。
- 成本模型（`crates/trit-host/src/cost.rs`）：
  - `FleetRunOutcome` 汇总本次执行（含重试）的真实 `usage`，按模型单价折算 `cost.usd`；`task_tokens` 给出每个任务累计的 token，能看到预算实际落在哪条支路，并作为运行时重排的结算依据（只影响尚未启动的任务）；`failed_kind` 记录首个失败类别，`--retry` 只对 `transient` 生效；
  - 内置常见模型价目表（美元 / 百万 token，cache 命中单独计价）；`TRIT_MODEL_PRICES=<json>` 可覆盖或补充，文件读不到/非法时 fail closed；
  - 未知模型返回 `null` 并写 warning，绝不按 0 计价；
  - `--budget-cny F` 在已花达到 80% 时写 `warnings` 与结构化 `budget_alert`，不改变执行行为；超过预算时 `exceeded = true`。
  - 默认货币为人民币：价目表仍按美元/百万 token 维护，展示与预算按 `TRIT_USD_CNY`（默认 7.2）折算；`--budget-usd` 保留为兼容别名。
  - 跨机：子 agent 帧可选携带 `model` + `usage`（`SubagentUsage`）；宿主 `RemoteFleetOutcome` 输出 `usage` / `cost_usd` / `warnings`，ledger 用同一价目表累计美元。
  - `AdvanceReport.cost` 汇总本地 `run.cost` 与跨机 `remote.cost_cny`（人民币）；两者都无定价时为 `null`。

## 6. 结果回填与对账

- 执行前写 `<task>.jsonl.meta`（`id` + `parent`）。
- `session-fleet-run --apply` 执行后自动调用 `session-callback`（非 dry-run）。
- `delegations.jsonl` 是侧车，不修改原始会话日志。
- 幂等键：`parent + child + child_records + child_modified_ms`。
- `session-callback-verify` 报告 `ok / stale / mismatch / missing_child / missing_delegation`：
  - `stale`：状态一致但 child 日志在回填后继续增长；
  - `mismatch`：记录状态与当前 child 状态不一致，防“假完成”。

## 7. 性能

- 扫描缓存：`--cache` 按 `size + modified_time` 复用 `SessionEntry`；无变化时不重写缓存。
- 连接池：OpenAI provider 与 remote ledger/subagent 按 timeout 复用 `ureq::Agent`。
- 句柄复用：`LocalTools` 缓存 workspace `Dir`；`SessionLog` 缓存追加文件句柄。
- 工具目录：`default_tools()` 用 `OnceLock` 缓存。
- 基准：`cargo bench -p trit-host --bench session_scan`（200 会话 × 20 turn；全量约 62 ms、缓存命中约 27 ms；4 root × 50 会话并行扫描约 23 ms；200 文件写批量约 65 ms；数字随机器变化，仅作回归参照）。

## 8. 测试

```bash
cargo test -p trit-host --lib session
cargo test -p trit-host --test session_scan_cli
cargo test -p trit-host --test session_plan_cli
cargo test -p trit-host --test session_dispatch_cli
cargo test -p trit-host --test session_auto_cli
cargo test -p trit-host --test session_run_cli
cargo test -p trit-host --test session_callback_cli
cargo test -p trit-host --test session_callback_verify_cli
cargo test -p trit-host --test session_verify_cli
cargo test -p trit-host --test session_fleet_cli
cargo test -p trit-host --test session_fleet_run_cli
cargo test -p trit-host --test remote_ledger
cargo test -p trit-host --test remote_exec_protocol
cargo bench -p trit-host --bench session_scan
```

`session_auto_cli` 覆盖 dry-run 不落盘、`--apply` 写出的 resume 会话（`turn_started` + `objective=resume <id>` + `max_steps=16`）、`--max-items` 截断与 0=不限、已完成会话不入选、目标被占用时顺延到 `.resume.N.jsonl` 而不覆盖、空根与缓存侧车。`session_callback_verify_cli` 覆盖未回填 `missing_delegation`、回填后 `ok`、child 重开后 `mismatch`（completed → incomplete）、parent 缺失只记 warning 不中断、默认 pretty / `--compact`、缓存参数与未知参数 fail closed。

`remote_exec_protocol` 用原始 TCP 打 `remote-exec` 参考服务端，覆盖鉴权先于帧解码（缺/错 token 一律 401）、`/health` 同 Bearer 鉴权、非 POST 405、带 `Origin` 403、缺 `Content-Length` 411、声明超 `MAX_FRAME_BYTES` 413、单头行与头数量超限 431、慢滴流读超时 408、坏请求行/坏帧 400、幂等键必须等于帧里的 `task@epoch`、`/cancel` 需键且空体回 204、`--once` 只服务一个请求、宿主客户端带 token 可对接。`remote_ledger` 覆盖预算耗尽后 `Done` 回放仍可读（新键才 503）、占位租约不提前占预算、容量全被占位占满时拒绝新键而不丢在途租约、坏状态文件与坏尾部 fail closed 不启动空账本。`session_stream` 内联测试补 SSE 帧经 `read_sse_events` 回读、心跳/重连不下发事件、换行与引号只留在单行 `data`、`id=0` 与 `u64::MAX`、空 `tasks` 数组；`session_tool_turn` 补未满足判据不得报完成、同回合多工具调用计数、两轮共享同一会话。`session_chat` 补事实中的伪角色文本不越出单条 user 消息、事实正好 8000 字符不截断/多一字补省略号、历史被裁剪后事实仍在其后且前缀不变、`max_history=0` 只留 system 与本轮输入、干活模型文本与宿主判定冲突时事实必须带上 `完成=…`。`claim_backing_tests` 补失败写回执带路径不背书 diff、无 `call_id` 回执不背书验证/写入。

## 9. 当前边界

- `session-advance --apply` 在本地执行前检查写日志：存在未闭合的 `begin`（上次崩溃）时 fail closed，提示先运行 `journal-status --rollback`；`--nodes` 跨机分支不检查本地 workspace。
- 多任务 Plan 批量 rebase：`Plan::rebase_epoch` 一次推进所有任务 epoch 与 revision（压缩时调用一次），返回新计划、原计划不变；`move_path` 的源与目标都作为 `written_paths` 进入 journal，回滚可恢复双端。
- `session-advance` 的任务 id 使用 `<source>.run`，执行会话写到独立 `<source>.run.jsonl`，不覆盖原会话或派发单。
- `session-fleet-remote` 复用 `NodeTable` + `run_remote_plan_with_table`：节点容量、失败隔离、换节点重试与幂等键由现有层负责；跨机预算在 ledger 服务端生效。
- `--scope S` 把幂等键变成 `[scope|]task@epoch`：不同计划必须用不同 scope，否则同名任务会在共享 ledger 中互相去重；`session-advance` 会把 scope 透传到远程 fleet 阶段。
- 扫描缓存是 JSON 侧车，不是 SQLite 投影；`session_index` 仍只服务单个会话。
- `--root` 可重复：多个根合并成一份报告（`root` = 第一个，`roots[]` = 全部），跨根链接照常建立；缓存仍按文件绝对路径复用，重复根不会重复计数。
- 成本模型同时覆盖本地 fleet 与跨机帧：远端自报 `model + usage`，ledger 用同一价目表累计美元并可用 `--cny-budget` fail closed；未上报 usage 的旧节点不计价。
- 跨机预算（token 与美元）只在 ledger 端累计，不把 usage 写回 remote-exec 的本地账本。
- UI/设置栏只消费这些 JSON，不参与内核判定。
