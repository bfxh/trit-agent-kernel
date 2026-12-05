# 跨进程写租约（Operation Lease）

`OperationLease` 给“谁在写这棵工作树”提供一个**跨进程**的先后权，并把
`epoch` 作为 fencing token 暴露给写入包装器。它补的是 `WriteClaim` 的短板：
claim 只证明“这个任务声明了这些路径”，不证明“现在没有另一个宿主在同时写”。

实现：`crates/trit-host/src/lease.rs`；集成点：`ClaimingTools::with_lease`。

## 1. 锁文件与所有权

租约是 `<root>/.agent/write-lease` 上的 OS 排他锁：

| 平台 | 锁 | 释放 |
| --- | --- | --- |
| Unix | `flock(LOCK_EX \| LOCK_NB)` | `flock(LOCK_UN)` / 进程退出 |
| Windows | `LockFileEx`（byte 0，`LOCKFILE_FAIL_IMMEDIATELY`） | `UnlockFileEx` / 句柄关闭 |

- 锁文件第 0 字节是**锁区占位**，JSON 内容从 offset 1 开始；这样 Windows 上
  其他句柄仍可以读内容（读写不整段落在锁区里）。
- 进程崩溃时内核释放锁，不需要 stale 检测。
- 锁粒度是**整个 root**，不是单路径；同一 root 同一时间只有一个持有者。

## 2. fencing token

```json
{"owner":"host-a","epoch":3,"acquired_at":1760000000,"released":false,"digest":"…"}
```

- 每次成功获取都把 `epoch + 1` 写回文件；`OperationLease::epoch()` 返回本次 token。
- `check()` 读取文件并比较 `owner`/`epoch`：不匹配或 `released=true` 即失效。
- `digest` 是去掉 `digest` 后的规范化 JSON 的 sha256，写入时算、读取时复算；缺字段或不符即报错，
  拿不到可校验的租约内容时 `acquire` 直接失败（互斥本身靠 OS 排他锁，老版本写出的锁文件需要删掉重跑）。
  摘要能发现损坏与改动，挡不住「有 workspace 写权限的一方重算摘要」。
- `ClaimingTools::with_lease` 在**每个非只读调用前**调用 `check()`；失效则返回
  `blocked: write lease is no longer valid`，不执行内部工具。

```rust
let lease = OperationLease::acquire(&root, "host-a")?;
let tools = ClaimingTools::new(inner, claim).with_lease(lease);
```

获取失败（另一个持有者仍占锁）返回 `LeaseError::Busy { owner, epoch }`；不排队、
不等待。

## 3. 平台差异（实测）

| 行为 | Unix | Windows |
| --- | --- | --- |
| 第二个进程/句柄获取 | `EWOULDBLOCK` → `Busy` | `ERROR_LOCK_VIOLATION` → `Busy` |
| 外部改写租约文件 | `flock` 是 advisory，能改写；`check()` 通过 epoch 发现 | 写 byte 0 会被字节范围锁拒绝；truncate 后内容可能被清空，`check()` 失败 |
| 崩溃后恢复 | 锁随 fd 关闭释放 | 锁随句柄关闭释放 |

## 4. 与 WriteClaim 的关系

```text
WriteClaim          路径范围：写只能落在声明的文件/子树
OperationLease      时间范围：同一 root 同时只有一个写权威
ClaimingTools       两者都在写调用前检查；lease 失效优先 fail-closed
```

`ClaimingTools` 的检查顺序：

1. 非只读 + 绑定了 lease → `lease.check()`；失败直接 blocked；
2. 再过 `WriteClaim::allows_request`；`bash` 在 claim 下仍然 fail-closed；
3. 才调用内部执行器。

## 5. CLI

```bash
trit-host run --task "..." --workspace . \
  --write-claim src/report.md --write-claim tests/ \
  --write-lease host-a
```

| 参数 | 作用 |
| --- | --- |
| `--write-claim <path>` | 声明可写路径（可重复）；支持文件/子树前缀与 glob（`*` 不跨目录、`**` 跨目录；Windows 大小写不敏感） |
| `--write-lease <owner>` | 运行前获取 `<workspace>/.agent/write-lease`；需要至少一个 `--write-claim` |

- glob 在 shell 里要加引号（`--write-claim 'src/*.py'`），避免被 shell 先展开。
- 获取失败（另一个持有者）→ 退出 `2`，stderr `write lease is busy: owner=... epoch=...`。
- 命中 claim 之外的写入 → 工具结果
  `blocked: write claim does not allow this path or shell command`，不执行。
- 租约在运行期间持续持有；进程退出自动释放，下一次运行 `epoch + 1`。

## 6. Mutation journal

`--write-journal` 在 `<workspace>/.agent/write-journal.jsonl` 追加 `begin` / `finish`：

```json
{"schema":2,"seq":1,"op_id":1,"phase":"begin","tool":"write_file","call_id":"w1","paths":["src/a.py"],"lease_epoch":1,"at":1760000000,"digest":"…"}
{"schema":2,"seq":2,"op_id":1,"phase":"finish","tool":"write_file","call_id":"w1","paths":["src/a.py"],"passed":true,"in_doubt":false,"output":"ok","at":1760000001,"digest":"…"}
```

- 自 schema 2 起每条记录带 `digest`（去掉 `digest` 后的规范化 JSON 的 sha256），读取与尾部修复都复算；
  缺失或不匹配一律拒绝，尾行也不例外。schema 1 的老账本无法校验，需要人工归档后重开（见 `docs/JSONL-COMPAT.md`）。

- 进程在 `begin` 与 `finish` 之间崩溃 → 对账报告把这些操作列为 `in_doubt`。
- `trit-host journal-status --workspace <dir>` 输出 `total / completed / failed /
  orphans / in_doubt`；有 `in_doubt` 时退出 `1`。
- `trit-host run --write-journal` 启动时自动对账，有 `in_doubt` 时打印警告（不阻断）。
- 账本不存完整工具输出（单条最多 512 字符）；默认不 `fsync`，崩溃尾行损坏会被忽略，
  中间坏行仍然报错。

### 回滚

`begin` 记录会把涉及的文件备份到 `.agent/journal-backups/<op_id>/`（单文件上限
8 MiB，超限记 `skipped`）。对未闭合的操作执行：

```bash
trit-host journal-status --workspace . --rollback
```

- 操作前存在的文件 → 用备份恢复；操作前不存在 → 删除新建文件；
- 超限 / 无法归一化 → 记入 `skipped`，不静默当成成功；
- **符号链接边界**：备份与回滚都先逐段拒绝符号链接与 Windows junction 祖先（`is_symlink()` 认不出
  junction，靠 `FILE_ATTRIBUTE_REPARSE_POINT` 判定）；最终路径本身是符号链接或 junction 时
  备份记 `skipped`，回滚拒绝写入。备份文件名只接受单段普通文件名，journal 不能做
  路径跳转；
- 回滚会追加一条 `rollback` 记录闭合该 `begin`；有 `failed` / `skipped` 时退出 `1`；
- 回滚是**显式动作**：默认 `journal-status` 只报告，不自动改文件。

### 备份保留与清理

- 写操作成功闭合（`finish` 的 `passed && !in_doubt`）或成功回滚后，该 op 的
  `.agent/journal-backups/<op_id>/` 立即删除；失败/存疑保留，作为复核与再次回滚的证据。
- `trit-host journal-status --workspace . --prune` 回收历史遗留目录：只删「已成功
  闭合」与「账本里没有记录」的 op，未闭合 `begin`、失败 `finish`、失败 `rollback`
  一律保留；不是数字命名的目录同样不动。
- 输出新增 `prune{removed,kept,failures}`；清理出错退出 `2`，`in_doubt` 的退出 `1`
  优先。

## 7. 诚实边界

- **本地文件系统**的租约，不是跨机器写权威；分布式存储需要在存储端校验 token。
- 只约束经过 `ClaimingTools` 的写入；绕过包装器直接写文件不在保护范围内。
- `Unix` 上租约文件内容可以被外部改写（advisory lock），`check()` 能发现但不会
  自动回滚已经发生的写入。
- 不包含：跨机器文件租约。move 双端路径校验由 `WriteClaim` 负责；内置 OS 沙箱不是本层能力：Windows AppContainer /
  Linux bwrap / macOS sandbox-exec 由 `SandboxCommand::builtin` 提供（见 `docs/SANDBOX.md`）；
  租约层不替沙箱做策略，沙箱也不能替代写租约。
