# 记忆持久化与归档（B7.9 首刀）

`MemoryStore` 只做内存索引与 BM25 打分（无 I/O）；`MemoryFile` 负责落盘，`trit-host memory` 是宿主入口。
`MemoryStore` 的检索语义、敏感边界与 BM25 参数见 `crates/trit-host/src/memory.rs` 的模块注释。

## 文件布局

主文件 `<root>/.agent/memory/memory.json`（可用 `--file` 覆盖）：

```json
{
  "schema": "trit.memory/2",
  "revision": 7,
  "entries": [
    { "id": "deploy", "text": "deploy 前跑 cargo test", "tags": ["ops"], "sensitivity": "public" }
  ],
  "digest": "…"
}
```

归档 `<root>/.agent/memory/memory.archive.jsonl`，一行一条旧值：

```json
{"op":"update","revision":3,"at_ms":1790000000000,"entry":{"id":"deploy","text":"旧文本","tags":[],"sensitivity":"public"},"digest":"…"}
{"op":"remove","revision":4,"at_ms":1790000000001,"entry":{"id":"deploy","text":"旧文本","tags":[],"sensitivity":"public"},"digest":"…"}
```

## 语义

- **revision**：每次成功变更 +1，全局单调；归档行记录“这次变更后”的 revision，条目本身不带版本号。
- **更新 = upsert**：同 id 覆盖，旧值先归档；`add` 撞 id 失败（提示改用 `update`），`update` 不存在失败。
- **删除**：旧值归档；不存在时 `remove` 返回 `None`，不递增 revision。
- **schema**：`trit.memory/2`；未知版本 fail-closed（报错点名期望版本），未知字段忽略以支持向前兼容读取。`trit.memory/1` 快照没有摘要字段，加载时按 fail-closed 拒绝，需要人工归档后重建。
- **摘要**：主文件 `digest` 覆盖 `revision` + `entries` 的 sha256，归档行 `digest` 覆盖 `op` / `revision` / `at_ms` / `entry`；读取与 `archive` 行数统计都复算，缺失或不符即报错。摘要能发现损坏与改动，挡不住「有 workspace 写权限的一方重算摘要」——那要把信任根移出 workspace。
- **sensitivity 缺省**：条目缺 `sensitivity` 时按 `Secret` 处理（fail-closed），否则一份被改写的快照省掉该字段就能把私密条目变成可检索。
- **原子性**：主文件先写同目录 `memory.tmp-<pid>-<ms>`，成功后 `rename` 替换；失败删临时文件并报错，主文件保持旧版本。
- **归档顺序**：先追加归档、后替换主文件；`save` 失败重试可能重复归档行，但不丢数据。
- **只读**：`list` / `search` / `archive` 不创建目录、不改文件。
- **损坏**：主文件 JSON 解析失败或同 id 重复时整库拒绝加载，不静默丢条目。

## CLI

`trit-host memory --workspace <dir> [--file <path>] [--json] <subcommand>`

| 子命令 | 参数 | 行为 |
| --- | --- | --- |
| `add` | `--id --text [--tag]... [--scope public\|internal\|secret]` | 新增；重复 id 失败 |
| `update` | 同上 | 更新；不存在失败；旧值归档 |
| `remove` | `--id` | 删除；不存在输出 `removed:false`，退出码仍为 0 |
| `list` | — | 列出 id / 敏感级别 / 文本 / 标签 |
| `search` | `--query --limit N [--allow-secret]` | BM25；`Secret` 默认不参与，`--allow-secret` 显式放开 |
| `archive` | — | 归档路径与行数 |

`--json` 输出 pretty JSON（`add` / `remove` 带 `revision`，`search` 带 `score` 与 `entry`）。
参数或 schema 错误走 `fail`，进程退出码 `2`。

## 边界

- 不做跨设备同步、压缩、向量检索；BM25 参数固定 `k1 = 1.2`、`b = 0.75`，token 化按“字母数字/下划线连续段 + 小写”，CJK 连续段作为单个 token。
- `Secret` 只控制检索可见性，不做输出脱敏；需要脱敏的场景由调用方处理。
- 已接入 agent 工具循环：`memory_add` / `memory_remove`（需 `--allow-write`）与只读的 `memory_search` / `memory_list` 进入 `default_tools` 与 `LocalTools` 分派；工具结果带 revision 与写入路径，供会话证据链记录。
- 工具侧的 secret 门只认宿主：模型自报的 `allow_secret=true` 不作数，是否返回 `Secret` 条目由宿主的 `--allow-secret-memory`（`WorkspaceConfig.allow_secret_memory`）决定；模型要过门而宿主没开时，回执里带 `secret_requested_but_denied: true`，把这次尝试留在证据链里。`trit-host memory search --allow-secret` 是操作员命令行自己的开关，与工具侧无关。
- 不新增 `MemoryAdded` 一类专用会话事件：调用本身已经由通用 `ToolRequested` / `ToolCompleted` 记录，参数与回执可回放；再加专用事件会形成第二份事实源。
- 不做自动遗忘 / TTL；归档只追加，不自动压缩。

## 测试覆盖

- `crates/trit-host/tests/memory.rs`：BM25 排序与分数单调性、token 化（大小写 / 下划线 /
  CJK 连续段）、`Secret` 边界、upsert / 删除语义、tag 不参与检索。
- `crates/trit-host/tests/memory_file.rs`：快照往返与 revision 连续性、归档只追加、
  未知 schema / 坏 JSON / 重复 id / 空白字段 fail-closed、原子替换不留 tmp、
  未保存变更不落盘。
- `crates/trit-host/tests/memory_cli.rs`：进程级 CRUD、`--json` 形状、`--file` 覆盖、
  只读命令无副作用、`archive` 行数与 `put` 别名。
