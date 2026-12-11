# 会话 SQLite 投影

会话的权威记录永远是 append-only 的 `<session>.jsonl`。SQLite 只是它的派生索引，
用于按 turn / 事件 / 工具调用做查询；投影随时可以删掉重建，不会影响会话本身。

实现见 `crates/trit-host/src/session_index.rs`；CLI 为 `trit-host session-index`
（显式重建/校验）与 `trit-host session-status`（增量同步后读投影）。

## 表结构

`INDEX_SCHEMA = 2`，三张表：

| 表 | 列 | 说明 |
| --- | --- | --- |
| `meta` | `key`, `value` | `schema`、`source`（来源 JSONL）、`last_seq`（最后 `seq`）、`offset`（已消费字节偏移），以及 `records` / `turns` / `tool_calls` / `gate_chains` 增量计数 |
| `records` | `seq`, `turn`, `kind`, `tool`, `passed`, `gate_status`, `detail` | 一行一个事件；`kind` 与 JSONL 的 `type` 一致；`tool` 取 tool_requested / tool_completed；`turn_cancelled` 表示取消收口 |
| `turns` | `turn`, `task`, `started_seq`, `finished_seq`, `steps`, `complete`, `metrics` | `turn` 从 1 开始；首个 `turn_started` 之前的事件记在 turn 0 |

`passed` 只对 `tool_completed` 有意义（1/0/NULL）；`gate_status` 只对 `gate_chain`
有意义。`detail` 只在 `gate_chain` 事件上保存完整 `GateChainRecord` JSON，`metrics`
保存该轮 `TurnMetrics` JSON；其余事件不复制正文，避免把工具输出或敏感内容二次落盘。

## 增量同步

`trit-host session-status --session <session.jsonl> [--db <index.db>]` 默认使用
`<session>.jsonl.index.db`，通过 `SessionIndex::sync` 维护投影：

- 投影缺失、schema 过期、`source` 不匹配或日志长度小于已消费偏移时，整库重建。
- 否则只读取 `meta.offset` 之后的追加字节，并且只处理到最后一个完整换行；
  尾部未写完的记录留到下一次同步。
- 新增记录必须满足当前 `SESSION_SCHEMA` 且 `seq > meta.last_seq`，否则 fail-closed。
- 事务内写 `records` / `turns`，同时推进 `last_seq`、`offset` 与聚合计数；最后才提交。
  聚合计数让 `summary` / `session-status` 不必再对 `records`、`turns` 做全表 count。
- 没有新增字节时只读 SQLite，不打开、不解析 JSONL；`session-status` 的稳态调用
  不会随日志变长而线性变慢。

`--db` 可指定其他投影路径；不传时使用上述默认路径。首次调用会在 session 同目录
创建投影（目录需可写）；日志不存在时按空日志处理，输出 `turns=0`、`latest=null`、
`history=0`，退出 0。

## 重建

```bash
trit-host session-index --session <session.jsonl> --db <session.index.db> --rebuild
```

- 先在 `<db>.rebuild.<pid>` 建库并整批写入，成功后删除旧投影、原子改名为目标；
  中途失败只会留下暂存文件（会被清理），不会出现半份可读投影。
- 旧库不需要迁移：schema 变化时直接重建；投影缺失时也走同一条路径。
- 输出 `{session, db, replaced, summary}`，`summary` 为记录数、turn 数、工具调用数、
  门链条数、最后 `seq`。

## 校验

```bash
trit-host session-index --session <session.jsonl> --db <session.index.db> --verify
```

- 按日志重建到暂存库，先比 `summary`，再比 `records` + `turns` 的全量行转储；
  任一不同即 `matches=false`，退出 1。
- 投影缺失时同样退出 1，`actual=null`，不会顺手建一个空库。
- `verify` 只读现有投影，不做替换；确认不一致后再显式 `--rebuild`。

## 边界

- 投影是只读派生层：没有从 SQLite 写回 JSONL 的路径，删库不会丢会话。
- `meta` 里的 `source` / `last_seq` / `offset` 是构建和增量游标，不参与逐行比较；
  比较只看 `records` 与 `turns`。
- 增量以“日志只追加”为前提；如果日志被原地重写成同样或更长的内容，`seq` 仍递增
  时投影可能静默偏差，需要用 `--rebuild` 重新对齐。`truncate_before_turn` 会原子
  替换并缩短日志，下一次 `sync` 会因长度回退自动重建。
- 单写者假设：同一投影同时被多个进程重建没有加锁保护，由调用方串行化。
- `history 归档`（跨会话汇总、冷数据搬迁）见 [SESSION-ARCHIVE.md](SESSION-ARCHIVE.md)。
