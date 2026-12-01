# 会话归档（跨会话汇总与冷数据搬迁）

`trit-host session-archive` 把分散的会话 JSONL 汇总成一份报告，并在显式 `--apply`
时把冷会话移动到归档目录。JSONL 仍是唯一权威：归档只搬移，不删除、不压缩、不改写。

## 用法

```bash
# 只汇总（不搬移）
trit-host session-archive --root ~/.trit/sessions

# 演练：列出 30 天前的候选
trit-host session-archive --root ~/.trit/sessions --archive ~/trit/archive

# 真正搬移
trit-host session-archive --root ~/.trit/sessions --archive ~/trit/archive --apply

# 多个根 + 扫描缓存 + 紧凑输出
trit-host session-archive --root a --root b --cache ~/.trit/scan-cache.json --compact
```

## 汇总字段

| 字段 | 含义 |
| --- | --- |
| `roots` / `scanned` | 扫描根（canonical）与扫描文件数 |
| `sessions` / `bytes` | 会话数与总字节 |
| `tasks` | 全部 turn 数（`SessionEntry.tasks` 之和） |
| `open_turns` | 最后一个 turn 未收尾的会话数 |
| `in_doubt` | 未闭合工具调用数（会话日志里的 `ToolCompleted.in_doubt`） |
| `corrupt_lines` | 坏 JSONL 行数 |
| `by_project` | 按项目（`<session>.meta` 的 `project`，缺省 `unknown`）计数 |
| `oldest_ms` / `newest_ms` | 会话最后修改时间的范围 |

## 搬迁语义

- 候选：`modified_ms < now - keep_days * 24h`，默认 `--keep-days 30`。`--keep-days 0`
  表示全部。
- 目标路径：`<archive>/<相对扫描根的路径>`，保留目录结构；不在任何根下的会话退回
  文件名。
- **sidecar 一起搬**：`<session>.jsonl.meta` 存在时，候选的 `sidecar` 字段记录源路径；
  搬移后落到 `<target>.meta`，manifest 行同时写 `sidecar` 目标。
- 默认只演练；`--apply` 才移动。`--apply` 必须同时给 `--archive`。
- 目标（会话或 sidecar）任一已存在时拒绝覆盖，源文件保持原位。
- 符号链接一律拒绝：会话、sidecar、归档目录、归档子目录和 manifest 都会先查
  `symlink_metadata`，不会跟随链接写到归档目录之外。
- 搬移顺序：先 rename 会话，再 rename sidecar；sidecar 失败会把会话 rename 回原路径，
  报告失败并保留两边原文件。manifest 写失败时文件已搬走，报告失败但不回滚。
- 每次成功移动向 `<archive>/manifest.jsonl` 追加一行
  `{source,target,bytes,modified_ms,archived_at_ms,sidecar?}`，写完 `sync_all`。
- 有任何失败时退出码 2；汇总与已完成的移动仍然输出。
- 只做同盘 `rename`：跨设备归档请把 `--archive` 放在同一文件系统；失败逐条记录，
  不静默复制。

## 与 SQLite 投影的关系

投影（`session-index`）是单会话的查询加速层；归档是跨会话的目录级操作。两者互不依赖：
归档移动会话后，旧投影仍可删除重建；`session-archive` 不读写投影。

## 边界

- 不删除会话、不压缩、不合并 JSONL；不做云同步与跨设备迁移。
- 不解析会话内容做语义过滤：候选只看修改时间与扩展名（`.jsonl`）。
- 扫描缓存（`--cache`）与 `session-scan` 共用同一格式与失效规则。
