# 本地测试与临时目录

测试与示例把中间产物写到 `std::env::temp_dir()`。如果 `TEMP` / `TMP` 指向大盘根目录
（例如 `E:\tmp`），每次 `cargo test --workspace` 都会留下大量 `trit-*` 目录；这些目录
不会自动回收，长期累积会撑满磁盘（本项目实测曾累积 1.3 万个目录、约 60 GB）。

## 先看再删

```bash
cargo run -q -p trit-host --example clean_temp_dirs -- --dry-run
```

输出一行 JSON：

| 字段 | 含义 |
| --- | --- |
| `scanned` | 根目录直接子项总数 |
| `matched` | 前缀与时间都匹配、准备删除的条目数 |
| `removed` | 实际删除成功数（dry-run 为 0） |
| `failed` | 读元数据或删除失败的条目数 |
| `bytes` | 匹配条目占用字节（目录递归统计，不跟随符号链接） |

## 清理

```bash
# 默认：TEMP 下 trit- 前缀、早于 24 小时
cargo run -q -p trit-host --example clean_temp_dirs

# 指定根目录与阈值
cargo run -q -p trit-host --example clean_temp_dirs -- \
  --root "E:\tmp" --prefix trit- --older-than-hours 24

# 不看时间（连同刚生成的也删；确认没有测试在跑时再用）
cargo run -q -p trit-host --example clean_temp_dirs -- --older-than-hours 0
```

只处理根目录的直接子项：不递归匹配、不跟随符号链接、不动其它程序的数据。
退出码：`0` 全部成功 / `1` 有删除失败 / `2` 参数或根目录错误。

## 测试代码约定

新写的测试不要再手拼 `std::env::temp_dir().join(...)`：

- **目录**用 `trit_test_support::TempDir::new("prefix")`；它实现 `Deref<Target = Path>`，
  可以直接 `dir.join(...)` / 传给 `&Path` 参数，离开作用域递归删除。
- **单文件**（trace / JSONL）用 `TempFile::new("prefix", "jsonl")`；`Drop` 删除文件。
- 需要保留失败现场：`TempDir::keep()` / `TempFile::keep()`，或整个进程设置
  `TRIT_KEEP_TEMP=1`。
- 传给 `impl Into<PathBuf>` 的 API（如 `FileCheckpointStore::new`）时显式用
  `.path()`：Deref 不参与泛型转换。

迁移状态（2026-11-29）：

- `trit-orch`、`trit-schedule` 的目录型临时根已全部改用 `TempDir`；
  `trace_event_store` 的 512 MiB 稀疏文件改用 `TempFile`（实测跑完 0 残留）。
- `trit-host` 的第二批：`src/supervisor.rs`（12 处）、`src/permissions.rs`（9 处）、
  `src/settings.rs`（4 处）的目录型临时根已改用 `TempDir`，跑完库测试后无残留。
- 剩余手写路径：`trit-orch/tests/{trace,trace_coordination,trace_redaction,durable,recovery,cli}.rs`
  与 `trit-host` 的集成测试（`tests/*.rs`）及 benches 中的文件型临时路径。它们多数已在
  测试末尾 `remove_file`，失败时才残留；后续批次继续迁移，新代码一律用上面的工具。

## 建议

- 连续跑多轮测试后，先 `--dry-run` 看规模，再真删。
- 需要保留失败现场时，把 `--older-than-hours` 调大，不要用 `0`。
- CI 应把 `TEMP` 指到 job 自己的临时目录，由 runner 在 job 结束时回收；不要把测试
  产物落在共享大盘上长期累积。

## 相关

- 临时目录布局本身不是契约的一部分，前端不依赖这些中间文件。
- 前端验收脚本见 `scripts/frontend-contract-check.sh`，说明在
  [A-FRONTEND-HANDOFF.md](AGENT-TASKS/A-FRONTEND-HANDOFF.md)。
