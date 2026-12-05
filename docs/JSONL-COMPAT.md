# JSONL 布局兼容矩阵

本仓有三类 append-only JSONL 账本。它们是崩溃恢复的唯一权威记录，因此布局兼容
按“向后兼容、向前 fail-closed”执行，并由 `crates/trit-host/src/jsonl_layout.rs`
作为单一事实来源、`crates/trit-host/tests/jsonl_compat.rs` 做机器校验。

## 读取规则

1. 只接受 `schema ==` 当前版本；遇到更大的 schema 直接报错（fail-closed），不猜布局。
2. 同版本内后加的字段一律 `#[serde(default)]`，老文件缺字段即取默认值。
3. 写入只整行追加，不重写既有行；升级不会改动老字节，`truncate_before_turn` 之外的
   重写路径不存在。
4. 崩溃尾行：mutation / rewind 账本容忍最后一行的半截 JSON（崩溃可能只写了一半）；
   打开账本时按「文件末尾没有换行」识别这段未提交的残尾：残段本身能解析且通过
   完整性校验时只补一个换行，否则截到最后一个完整记录边界。带换行的完整行一律不动，
   未知 schema 与中间坏行仍在读取阶段 fail-closed。账本路径本身是符号链接或 junction
   时拒绝打开（修复会写文件，不能跟随链接）。会话日志不容忍，它是权威记录，半行必须
   显式报错。
5. 例外：`write-journal` 自 schema 2 起记录必须带 `digest`，同版本「缺字段取默认值」
   的规则对它不适用——无法校验的记录不读入。

## 矩阵

| 文件 | schema | 必填字段 | 后加可选字段（默认值） | 崩溃尾行 |
| --- | --- | --- | --- | --- |
| `.agent/write-journal.jsonl` | 2 | `schema, seq, op_id, phase, tool, at, digest` | `call_id=""`, `paths=[]`, `lease_epoch=null`, `lease_locks=[]`, `passed=false`, `in_doubt=false`, `output=""`, `backups=[]` | 容忍 |
| `rewind-journal.jsonl` | 1 | `schema, seq, op_id, phase, turn, at` | `paths=[]`, `backups=[]`, `backend=""`（按 files）, `backup=""`, `path=""`, `restored=[]`, `deleted=[]`, `failures=[]` | 容忍 |
| `<session>.jsonl` | 1 | `schema, seq, event` | `event.proposal.context=null`, `event.proposal.text=null`, `event.proposal.reasoning=null`；`event.context_compacted.{retained,dropped_chars,truncated_chars,epoch_before,epoch_after,freshness}` 默认 0/null；`event.turn_finished.metrics=null`；`event.turn_cancelled.reason=null`；`event.gate_chain.{failed_at,failures,passed,blocked,unknown,skipped,report}` 默认空/0 | 不容忍 |

说明：

- `write-journal` 的 `lease_locks` 是 B7.7 第四刀新增；老记录只有 `lease_epoch`，
  恢复者不得据此自动回滚（`journal-status --rollback` 会拒绝并报 `blocked`）。
- `write-journal` 在 schema 2 起每条记录必须带 `digest`：写入时对「去掉 `digest` 后的
  规范化 JSON」取 SHA-256（`journal::seal_line`），读取与尾部修复都重新校验，缺失或
  不匹配一律 fail-closed，尾行也不例外（残尾只容忍解析不了的半行）。schema 1 的老账本
  无法校验，直接拒绝读取：升级后需要人工核对 `in_doubt`、把旧
  `.agent/write-journal.jsonl` 归档，再让宿主重建账本。
  摘要只能发现损坏与改动，挡不住「有 workspace 写权限的一方重算摘要」——把信任根移出
  workspace（宿主持有的密钥或外部锚点）仍是未做的结构性项。
- `rewind-journal` 的 `backend` / `backup` 是第三刀新增；旧记录 `backend=""` 按
  `files` 处理，恢复入口仍然拒绝跨后端混用。
- `session` 的后加字段全部落在事件负载内，顶层三字段从首版起未变；旧会话目录
  可以直接用 `SessionLog::open` 读入并继续追加。

## 会话 sidecar（非 JSONL）

`<session>.jsonl.meta` 是会话的同名 sidecar，承载 `id / parent / project / role /
model / turns / preview / finished_at`，只影响调度与项目分组，不能反过来改写 JSONL。

| 文件 | schema | 缺省 | 未来版本 |
| --- | --- | --- | --- |
| `<session>.jsonl.meta` | 1（`SESSION_META_SCHEMA`） | 缺 `schema` 按 1 读取，兼容早期只写 `project` 的文件 | `schema > 1` 时整份 sidecar 作废，只保留路径 |

- 已知字段类型不合法（例如 `turns: "many"`）时整份 sidecar 作废，不静默当成缺失值。
- 单文件上限 1 MiB；超过上限不读。
- `session-archive` 搬移会话时连同 sidecar 一起搬；sidecar 目标冲突或被换成符号链接时
  整次搬移拒绝，不留“会话已走、meta 还在”的半状态。

## 升级与回退

- **加字段**：保持 schema 不变，字段必须 `#[serde(default)]`；同步在
  `jsonl_layout.rs` 的 `optional` 列表与本表登记。
- **升 schema**：必须先提供迁移器与迁移后校验，再改常量；在此之前新版本写出的
  文件会被旧读者拒绝，这是有意的 fail-closed。`write-journal` 升到 2 属于这一类：
  v1 记录不可校验，没有自动迁移，只有人工归档一条路。
- **回退**：不允许把 schema 降回旧版本；旧读者读新文件必须报错而不是丢弃记录。

## 校验

- `crates/trit-host/tests/fixtures/jsonl/` 保存 golden fixture：`session` 与
  `rewind-journal` 各一份 legacy（缺后加字段）与一份 future（schema 2）；
  `write-journal` 一份 legacy（schema 1，现在必须被拒绝）与一份 future（schema 3）。
- `tests/jsonl_compat.rs` 断言：legacy 可读且默认值正确（`write-journal` 除外，它断言
  fail-closed）；追加不重写既有字节；future schema 在库内与 CLI 两条路径都 fail-closed；
  当前 schema 缺 `digest` 被拒；带 `digest` 的记录能正常读回；本文件的矩阵行与
  `jsonl_layout.rs` 逐行一致。
