# 子智能体：外部 CLI 后端、并行、以及"可以反对"的异议

子智能体是独立进程：宿主发请求帧、它回响应帧，或者由适配层把外部编码智能体 CLI
包装成同样的语义。

## 1. 两种后端

| 类型 | 说明 |
| --- | --- |
| 帧协议进程 | 任何实现 `SubagentRequest`/`SubagentResponse` 帧（4 字节长度 + JSON）的程序；本仓库自带 `trit-host subagent-run` 作为参考实现 |
| 外部 CLI | Codex / Qoder / ZCode / 豆包 / Claude Code；由 `subagent_cli` 适配：组装命令、传 prompt、读输出 |

外部 CLI 的默认调用约定是 `<program> <args...> <prompt>`（豆包用 stdin）。参数差异用
环境变量覆盖，不靠猜：

| 变量 | 作用 |
| --- | --- |
| `TRIT_SUBAGENT_<ID>_PROGRAM` | 可执行文件路径（ID 大写、`-` 换成 `_`，例如 `CLAUDE_CODE`） |
| `TRIT_SUBAGENT_<ID>_ARGS` | 固定参数（空白分隔；设空串清空默认） |
| `TRIT_SUBAGENT_<ID>_AUTO_ARGS` | 非交互/自动批准参数 |

内置后端与默认值：

| ID | program | 固定参数 | prompt |
| --- | --- | --- | --- |
| `codex` | `codex` | `exec --full-auto` | argv |
| `claude-code` | `claude` | `-p` | argv |
| `qoder` | `qoder` | `run` | argv |
| `zcode` | `zcode` | `run` | argv |
| `doubao` | `doubao` | — | stdin |

## 2. 并行

```bash
trit-host subagent-fanout --workspace <dir> --agents codex,claude-code \
  --tasks tasks.json --workers 4 --depth 3 [--min-free-memory-mb 1024] \
  [--timeout-ms 900000] [--dry-run]
```

`tasks.json`：

```json
[
  {"id": "t1", "prompt": "update the schema", "agent": "codex"},
  {"id": "t2", "prompt": "write the migration", "agent": "claude-code"}
]
```

- `--workers` 控制并行数，范围 1..=1024；任务按 `--agents` 轮转或按任务里的 `agent` 指定。
- `--depth` 是剩余嵌套层数，默认从 `TRIT_SUBAGENT_DEPTH` 读，缺省 1；实际执行时每个子进程
  会拿到 `TRIT_SUBAGENT_DEPTH = depth - 1`，因此子智能体还能继续往下开，直到 0 拒绝。
- `--min-free-memory-mb` 默认 1024；实际执行前读系统可用内存，低于该值或读数未知都失败关闭。
  工具命令行自身占用的部分不从这份预算里扣。
- `--dry-run` 只输出计划（program / args / 是否 stdin / child_depth / memory），不拉进程，
  便于先核对命令；dry-run 不做内存硬失败，只把 `memory.ok` 标出来。
- 输出 JSON：`results[]`（id / agent / exit / timed_out / content_chars / dissent / stderr_tail）、
  `dissent`、`violations` 与 `memory` 汇总。

## 3. 子智能体可以反对主智能体

**这不到 settings 里**：它是运行时契约，不是配置项。

- 子智能体在输出里放一个异议块即可：

```
<<<DISSENT>>>{"target":"schema change","reason":"breaks old session logs","suggestion":"add a versioned field"}<<<END>>>
```

- 适配层把块解析成 `Dissent { target, reason, suggestion }`，其余输出了当正文。
- 主智能体**必须显式处理**：采纳，或说明为什么驳回。不允许静默丢弃——异议的目的是对项目
  质量负责，不是服从。
- 异议不影响响应有效性（`validate_for` 只校验 `task + epoch`），但会出现在 `dissent` 汇总里。

## 3.5 外部 CLI 事后审计

外部 CLI 子进程在宿主工具之外直接改盘，`write_file` / `bash` 的校验管不到它们。
`subagent-fanout` 因此在跑前跑后各拍一次工作区 `.py` 快照（相对路径 + 大小 + mtime），
对比出新增/修改的文件，再用 `tech_stack::violations` 过滤：

- 报告 JSON 增 `violations` 数组；
- 只要出现**非测试路径的 `.py`**，命令以非零退出并在 stderr 列出路径（fail closed）；
- 跳过 `.git` / `target` / `node_modules` / `.venv`，最多 20k 个 `.py`；
- 只审计 `--workspace` 指定的目录；任务自定义 workspace 时不覆盖。

## 4. 嵌套与安全边界

- 子智能体可以再派生子智能体；最大深度默认 8（`--depth` 或 `TRIT_SUBAGENT_DEPTH`），超过直接拒绝。
- 每层 fanout 把剩余深度减一后写进子进程环境：父 `depth=8` → 子 `TRIT_SUBAGENT_DEPTH=7`；
  到 `0` 时子进程直接拒绝，不再往下开。
- 子进程默认清空继承环境（`child_env::sanitize_with`），只额外传入
  `TRIT_SUBAGENT_DEPTH` / `TRIT_AGENT_ALIAS` / `TRIT_AGENT_TIER` 这三个运行时字段；
  provider 凭据仍然不会带给外部 CLI。
- 输出上限 8 MiB；超时后主动结束进程并标记 `timed_out`。

## 4.5 运行时树（库层）

`trit_host::agent_topology::AgentRegistry` 维护运行中的父子关系，不负责拉进程。它给
`subagent_process` / `subagent_cli` 提供身份、层级、能力边界和协作事件：

```rust
use trit_host::{AgentRegistry, ModelBinding, SpawnRequest, AgentTier, AgentPermissions};

let mut tree = AgentRegistry::new("main", ModelBinding::new("deepseek", "deepseek-v3"))?;
let main = tree.main_id();
let id = tree.spawn(
    main,
    &SpawnRequest {
        alias: "ui-worker".into(),
        tier: AgentTier::Weak,
        permissions: AgentPermissions::weak(),
        ..Default::default()
    },
    Some(4 * 1024 * 1024 * 1024),
)?;
println!("{}", tree.node(id).expect("just spawned").handle());
// ui-worker#1a2b3c4d
```

- **ID 与别名**：`AgentId` 是 64 位全局句柄，布局是 `machine_id(16) | kernel_epoch(16) |
  local_seq(32)`；JSON 按 16 位十六进制读写。单机展示 `alias#16hex`，跨机展示
  `alias@m0001#16hex`，短句柄 `alias#8hex` 只用于同机日志。解析顺序是精确别名 /
  `@alias` → `#hex` / `0xhex` → 十进制 → 至少 4 位完整或短 hex 前缀；前缀有歧义时列出
  全部候选，不猜。
- **跨机命名与分配**：`AgentRegistry::new_in_namespace(alias, model, machine_id, kernel_epoch)`
  给每台远程机分配独立机器号；不同机器的同序号节点不会撞 ID。`MachineDirectory` 用同一套
  `machine_id` 管理远程机清单与容量：`agent-plan --machines <machines.json> --count N` 会按
  `max_agents` 把 N 个 agent 均分到各机器，总容量不足时整批失败，不输出半份计划；计划只
  带 endpoint URL，不打印 bearer token 或 URL userinfo。`agent-run` 默认 dry-run 展开每台
  机器的任务清单；加 `--apply` 后按同一份计划把每个 agent 作为一帧 POST 到对应端点，
  每帧带 `agent_id / parent_id / depth / tier` 结构化身份（`--parent-id` / `--depth` /
  `--tier` 可调），远程机必须跑同一版本的 `trit-host`（`remote-echo` / `remote-exec` / `serve`）。
  任务 profile 默认只读（只允许 `read_file`）；显式 `--access read-write --write-root <relative>`
  才允许子机在声明的写根内使用 `write_file` 产出工作区文件，写根之外的路径仍被拒绝。
  远端的 `remote_serve` 会把合法身份登记进共享 `RemoteAgentTree`：同一 `agent_id` 重试幂等，
  同 ID 但父节点/深度/任务不同直接 400；父节点已在本机时校验 `子深度 = 父深度 + 1`，父节点
  不在本机且 `machine_id` 不同时按“外部父节点”接受，用于父节点在另一台机器上的跨机树；
  父子 `machine_id` 相同但父节点缺失则 400，避免 ID 写错或父节点漏发。该表只重建身份结构，
  不含模型绑定、权限和写域，但记录生命周期 `state`：`running / completed / failed / aborted /
  deferred`，只有 `running` 计入活跃配额。`GET /agents`（同一 Bearer 鉴权）返回身份与状态
  快照；`GET /agents/page?offset=N&limit=N&state=completed` 返回分页对象
  `{total, offset, limit, after, next_after, has_more, records}`，`limit` 默认 100、
  范围 1..=1000，`state` 可取 `running/completed/failed/aborted/deferred`，`total` 是过滤后
  的总数。连续翻页应用游标：`?after=<上一页最后一条 agent_id>&limit=N`，只从游标之后取，
  复杂度 `O(log n + limit)`，不随翻页深度增长；`offset` 仍保留用于兼容，但服务端会先懒
  构建按 `agent_id` 排序的秩索引（带状态过滤时按状态分桶），再用切片定位；写操作会让
  索引失效，下一次 offset 分页重建一次，不再每次从表头 `skip(offset)`。`offset` 与 `after` 互斥，`after` 必须是 16 位十六
  进制 agent_id。`/agents` 仍返回全量数组，供旧客户端使用；`agent-run --apply` 的 seed 和
  `--verify` 已改为游标分页（每页 1000 条），避免一次接收全量响应。`agent-list --endpoint
  <url> [--offset N] [--after <agent_id>] [--limit N] [--state ...]` 直接打印一页分页对象，
  用于人工核对。`agent-run --apply --verify` 会在派发后逐台分页读取快照，发现任何一个已派发
  的 `agent_id` 不在远端树里就失败，而不是只看 HTTP 200。`GET /agents/quota` 返回同一张表的
  `records / max_records / active / max_active`，以及 `terminal / terminal_limit /
  terminal_over_limit`（父记录被运行时子节点引用时会暂时超出软目标，见终态淘汰）。
  `/agents/page` 带 `state` 过滤时直接命中按状态分桶的 ID 索引；不带过滤时走 `BTreeMap`
  有序迭代。offset 秩索引和状态索引各多维护一份缓存，写操作会整体失效。
- **主计算机全局视图**：主计算机用 `agent-sync --machines <machines.json> [--out <path>]`
  逐台读取 `/agents/page` 和 `/agents/quota`，合并成
  `{schema: "trit.agent-sync.v1", total, active, records, machines}`。每条记录带来源
  `machine_id / kernel_epoch`，并用 `agent_id` 的高位校验它确实属于这台机器；发现跨机重复 ID
  或机器/epoch 不匹配就拒绝，不做静默改名。单台机器失败不会抹掉其他机器的记录，失败原因留在
  `machines[*].error`，`ok=false`；调用方可以据此提示“部分视图”。这是只读视图，不派发、不改
  远端状态；任务结果和工作区文件走 `agent-run --results-dir` / `agent-artifacts` 的单独通道，
  不塞进这张身份表。
- **结果落盘**：主计算机的 `agent-run --apply --results-dir <dir>` 会把每个远程回包写到
  `<dir>/<agent_id>/result.json` 与 `content.bin`；`result.json` 最后写入，作为提交标记，
  包含 `status / digest / tokens / model / usage / content_bytes`。失败请求也会写
  `result.json`（带 `error`），不会只留在终端输出里。`result.json`/`content.bin` 的目录名
  固定为 16 位十六进制 `agent_id`，不接任务名做路径。子进程 stderr 不进回包协议，而是落
  workspace 的 `stderr.log`（前缀最多 64 KiB，截断时追加 `... [stderr truncated]`）；
  单 `--workspace` 模式写到 `<workspace>/.agent-stderr/<agent_id>.log`，避免并发任务互相覆盖。
  配了 `--results-dir` 时，`agent-run` 会在收到回包后自动向 `GET /agents/<id>/stderr` 拉一次
  sidecar，写到 `<dir>/<agent_id>/stderr.log`，并在 `result.json` 里记 `stderr_bytes /
  stderr_path`。工作区未配置或该 agent 没有日志时端点回 404，落盘照常完成；网络/协议错误记
  `stderr_error` 并计入报告 `stderr_errors`，但不会把已成功的任务结果判成失败。同一阶段还会
  拉工作区 manifest：普通 per-agent 模式写到 `<dir>/<agent_id>/workspace/`；manifest 为
  `shared: true` 时改写到 `<dir>/_shared/m<machine_id>/workspace`，多个 agent 共用一份，
  不再按 agent 复制。`result.json` 记 `artifact_files / artifact_bytes / artifact_downloaded_bytes /
  artifact_reused / artifact_removed / artifact_path / artifact_truncated / artifact_shared`；
  `artifact_path` 是相对
  `<dir>/<agent_id>/` 的路径（共享模式为 `../_shared/m<machine_id>/workspace`）。单 agent 默认
  下载预算 64 MiB，`--results-artifact-max-bytes N` 可调（`0` 关闭）；`--results-artifact-workers N`
  控制单工作区并行文件数（默认 4，上限 8）。manifest 404 视为没有产物；超预算或下载失败记
  `artifact_error` 并计入 `artifact_errors`，同样不会推翻任务结果。`agent-run` 的报告汇总
  `artifact_downloaded_bytes / artifacts_reused / artifacts_removed`，便于确认共享目录这次
  实际拉了多少、命中多少、清掉了多少旧文件。
- **断点续传与共享去重**：每个目标目录一把 `<parent>/.trit-artifact-download-<target>.lock`
  跨进程独占锁（Unix `flock` / Windows `LockFileEx`，锁随文件句柄关闭释放）；下载前读 `<parent>/.trit-artifact-cache-<target>.json`，只拉新增或
  `size / modified_unix_ms` 变化的文件。未完成文件写在
  `<parent>/.trit-artifact-parts-<target>/`，文件名带路径哈希、大小和 mtime，下次用
  `Range: bytes=<已下载长度>-` 续传；part 旁边保存服务端返回的 `ETag`，续传请求带
  `If-Range`，服务端版本不匹配时回 200 全量，客户端发现 206 的 ETag 与本地记录不一致也会
  丢弃旧前缀重下，不会把新内容拼到旧前缀上。workspace 目录里不会出现半成品，完成后才
  rename 到目标。运行结束后无用的 part 及其 ETag 会被清理。
  完整且未截断的 manifest 做严格镜像：按上次缓存删除本次清单里已不存在的普通文件，并收掉
  因此变空的父目录；符号链接、目录、用户自己放的文件和缓存里没有记录的文件都不删。
  `--path` 部分同步、截断清单或下载失败时不删，只把本次文件 upsert 进缓存，避免误删同一
  共享目录里的其他文件。`<target>` 是目标目录的短哈希，同一个父目录下有多个 agent 目标时
  缓存不会互相覆盖。
- **工作区产物端点**：`remote-exec` 带身份执行时，工作区固定为
  `<workspace-root>/<agent_id>/<task>`。同一 Bearer 鉴权下：
  `GET /agents/<agent_id>/workspace` 返回 `{agent_id, files:[{path,size,modified_unix_ms}],
  total_bytes, truncated, shared}`（最多 4096 个文件，不返回绝对路径，跳过符号链接）；
  单 `--workspace` 模式没有 per-agent 目录，端点回退到整个 workspace 并置 `shared: true`，
  `GET /agents/<agent_id>/file?path=<urlencoded relative path>` 返回单个文件的原始字节，
  响应带 `ETag`（大小 + mtime 纳秒）和 `Accept-Ranges: bytes`，支持单段
  `Range: bytes=<start>-[end]`：命中回 `206 Partial Content` 和 `Content-Range`；
  `If-Range` 与当前 ETag 不匹配时忽略 Range 回 `200` 全量，避免旧前缀被拼到新文件；
  越界回 `416` 与 `Content-Range: bytes */<size>`，多段或坏头回 400；超过 16 MiB 回 413。`GET /agents/<agent_id>/stderr` 直接返回该 agent 的 stderr sidecar
  （`text/plain`），服务端自己按 per-agent / 单 `--workspace` 模式定位文件，调用方不用猜
  相对路径；没有日志回 404，符号链接和逃出 workspace 的目标分别回 403。文件路径必须是
  workspace 内的相对路径，`..`、绝对路径、反斜杠和指向 workspace 外的符号链接都会被拒绝。
  主计算机用 `agent-artifacts --endpoint <url> --agent-id <id> [--out <dir>] [--path <relative>]
  [--workers N]` 拉取 manifest 或整组文件；下载前会重新校验相对路径，默认总预算 64 MiB
  （`--max-bytes` 可调），文件 worker 默认 4、上限 8。它复用同一套锁、缓存、parts 和 Range
  续传；`--path` 只拉一个文件时也走续传，但不会删除其他文件，只会把该文件合并进缓存。
  完整 manifest 默认做严格镜像，报告里记 `removed`；`--force` 允许写入非空目标并忽略上次
  的缓存标记（已有完整 part 仍会直接提交），但完整 manifest 仍按上次缓存清理旧文件。
  截断 manifest 不做删除。`shared: true` 时落盘到
  `<out>/_shared/m<machine_id>/workspace`，多个 agent 共用缓存，不再按 agent 复制；非共享
  manifest 仍落到 `<out>/<agent_id>`。注意 `shared: true` 的 manifest 会包含同一 workspace 里
  其他任务的文件，不能当作 agent 私有目录来信任。
- **serve 的全局视图**：`trit-host serve --machines <machines.json>` 后，
  `GET /api/agents` 返回与 `agent-sync` 相同的 `trit.agent-sync.v1` 快照；未配置
  `--machines` 时回 503 `agent_sync_unconfigured`，不会返回空表让调用方误以为没有 agent。
  该路由复用 serve 的 loopback/token/origin 准入，不另开端口。聚合结果默认缓存 5 秒，
  `--agent-cache-ms N` 可调（`0` 关闭缓存）；缓存期内机器掉线仍返回上次快照，过期后重新拉取
  并在 `machines[*].ok=false` 里体现失败。冷缓存只放一个刷新请求出去，避免 65k 记录时并发
  请求同时打远端。
- **活跃配额**：远端机的 `RemoteServerConfig::max_agents`（`remote-echo` / `remote-exec`
  的 `--max-agents N`）是同时 `running` 的 agent 上限；新身份超过上限直接 400，
  已有身份重试或终态重试不占新名额。请求正常结束落 `completed`，失败落 `failed`，提前断开
  或 panic 由 `AgentLease` 落 `aborted`，配额随 `finish` 立即释放。终态记录默认保留在身份表里
  供 `GET /agents` 核对，不占活跃配额；可用 `--terminal-retention N` 限制保留条数。
- **派发前配额核对**：`agent-run --apply` 在发出任何任务帧之前逐台读取 `/agents/quota`；
  计划数量超过远端 `max_active - active` 或记录总数上限时整批失败，不产生半份派发。因此
  `machines.json` 的 `max_agents` 只是计划容量，服务端 `--max-agents` 才是实际闸门，两者
  不一致时以更小者为准。报告里的 `quotas` 记录每台机器派发前的 `active / max_active /
  records / max_records / terminal / terminal_limit / terminal_over_limit`。`remote-echo --once` 只接一个连接，不能同时承载配额查询和任务帧，
  需要多 agent 派发时不要加 `--once`。
- **重复派发与序号接续**：`agent-run --apply` 在计划前先按页读完每台机器的 `/agents/page`，用其中
  仍为 `running` 的记录数作为已用容量、用目标 `machine_id + kernel_epoch` 下最大的
  `local_seq + 1` 作为下一序号；终态记录不占容量，但仍占序号历史，不会被重新分配。
  `MachineDirectory::release` 只归还容量，不回退序号，所以第二次派发从 `N + 1` 开始，不会复用
  旧身份。dry-run 不联网，仍从序号 1 展开预览。每帧的幂等作用域取 `agent_id`，同一 `--task`
  在不同批次不会命中服务端上一轮的内存缓存；`remote-exec` 的工作目录也按 agent 隔离为
  `<workspace-root>/<agent_id>/<task>`。报告 `results[*].agent_id` 回显实际派发身份。
- **重启恢复（快照 + 追加日志）**：`remote-echo` / `remote-exec` 加 `--agent-state <path>` 后，
  `<path>` 是周期性快照，旁边 `<path>.journal` 是追加日志；每次登记/终态只追加一行 JSON 事件，
  不再重写整张表。快照格式为 `{ version, checkpoint_seq, records }`，也兼容旧版的裸记录数组；
  `checkpoint_seq` 之后的日志事件会在启动时重放，之前的事件直接跳过，因此快照写成功但日志清理
  失败不会重复回放。日志每 4096 条或 4 MiB 触发一次压缩：先原子写新快照（同目录临时文件 + rename），
  再清空日志。进程在写日志中途崩溃留下的半行会被识别并截断，中间坏行则让服务启动失败，不会静默
  从空表开始；符号链接目标会被拒绝。
  上次进程退出时仍是 `running` 的节点——无论在快照还是日志里——都会在加载时降为 `aborted`，
  活跃配额从 0 重新计算，避免旧进程的请求永久占名额；终态记录和父/深度/任务字段原样保留，
  `GET /agents` 与 `agent-run --apply --verify` 重启后仍可核对。一个状态文件只允许一个服务
  进程写：启动时对 `<state>.lock` 取独占文件锁，第二个进程会直接启动失败；锁文件保留在
  快照旁，进程退出/Drop 时自动释放。追加日志的 `flush` 仍依赖操作系统页缓存，不保证掉电零丢失。
- **终态淘汰**：`remote-echo` / `remote-exec` 的 `--terminal-retention N` 限制保留多少条终态
  记录，超出后按 `finished_seq`（完成时间）从早到晚删除，而不是按 `agent_id` 排序；`running`
  记录不受影响，活跃配额也不变。仍然被其他节点引用的终态父记录会跳过，先淘汰叶子，避免快照
  出现悬空 `parent_id`；父子链会从叶子往上逐层收掉。因此上限是软目标：极端情况下所有终态
  记录都还是有 `running` 子节点的父记录时，会暂时停在 `terminal-retention` 之上，等子节点
  结束后立即回收；`/agents/quota` 的 `terminal / terminal_limit / terminal_over_limit` 会
  暴露这块溢出，记录总数仍受 `max_records` 硬上限约束。`finished_seq` 随记录一起落快照和追加
  日志，重启后淘汰顺序不变；旧快照没有该字段时按加载顺序补号。`0` 表示终态即删，未配置时只
  受 65536 条记录总数约束。重启加载时会按当前上限立即裁剪内存，下一次登记/终态再把裁剪后的
  表原子写回文件；因此缩小上限后旧文件不会永久撑满记录容量。
- **规模上限（可调）**：默认 `max_depth=8`、`max_children=1024`、`max_batch=4096`、
  `max_agents=65536`、事件缓冲 16384。`with_limits` / `with_agent_limit` /
  `with_batch_limit` / `with_event_limit` 可按机器内存和配额改；`SpawnBatch.count` 就是
  “一次开多少个”的分配数量。跨机总数量由每台机器的 `max_agents` 相加决定，
  `agent-plan` 的 `--count` 是这一次要分配的数量。
- **批量 spawn**：`SpawnBatch { count, request }` 对应命令行的“前面数字”；别名自动编号
  `worker-01`、`worker-02`。批次先整体检查内存，再克隆树逐个插入，全部成功才提交。
- **模型谱系**：`ModelLineage` 有 `main` / `weak` / `interaction` 三个位；主模型变更只影响
  之后 spawn 的节点，已 spawn 的节点拿的是快照，不回写。弱档默认用 `weak`，没有配置时
  回退主模型，并强制 `ReasoningEffort::High`。
- **弱档边界**：`AgentPermissions::weak()` 默认只读、禁改代码、禁安全扫描；
  `weak_code_edit(scope)` 可显式放开改代码，但仍受写域互斥。`ReadWrite` 但
  `allow_code_edits=false` 直接拒绝。
- **资源门**：`MemoryPolicy::default()` 要求至少 1 GiB 空闲；未知可用内存直接
  `MemoryUnknown`，不赌。
- **写域互斥**：只有直接兄弟且都可写时比较 `write_scope`；`None` 表示整个 workspace，
  前缀重叠直接 `SiblingWriteConflict`。
- **进度上卷**：`notify_ancestors(from, kind, message, remaining, levels)` 中 `levels=0`
  一直卷到主节点，否则只卷 N 层；事件带 `remaining`、`depth_gap`、序号，超过 1024 条丢最旧。
- **召唤与关闭**：`summon("@alias", ...)` 只认已知别名；`close(id, cascade=false)` 在有活跃
  子节点时拒绝，`cascade=true` 才整棵子树关闭。

## 4.6 迁移边界

`session_migration` 目前是 bundle + 纯计划，`remote_subagent` 是 HTTP 远程帧；两者都不是
SSH / WiFi 迁移。跨机执行走 `remote_fleet` / `agent-run --apply`：同一 `trit-host` 版本的
远程端点按 subagent 帧接收任务，`MachineDirectory` 决定每台机器分多少 agent。把运行中的
`AgentRegistry` 整棵树搬到另一台机器仍未接线；需要同一套 workspace bundle 和显式凭据，
不能靠复制内存对象。

## 5. 检查

```bash
cargo test -p trit-host --lib remote_agent_tree
cargo test -p trit-host --test remote_subagent echo_server_registers_identity_in_shared_tree
cargo test -p trit-host --test agent_run_cli apply_verify_reads_remote_agent_tree
cargo test -p trit-host --test agent_run_cli agent_sync_merges_identity_and_quota_from_two_machines
cargo test -p trit-host --test agent_run_cli apply_results_dir_writes_result_and_content
cargo test -p trit-host --test remote_exec remote_exec_registers_identity_and_marks_completed
cargo test -p trit-host --test serve_cli api_agents_aggregates_configured_machines
cargo test -p trit-host --lib subagent_cli
cargo test -p trit-orch --lib subagent
trit-host subagent-fanout --dry-run --agents codex,claude-code --tasks tasks.json
```
