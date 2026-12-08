# 构建问题清单（2026-11-21 实测 / 2026-11-28 复核）

> 给接手方：这里只记**构建/CI 层面**踩到的问题，每条都有复现命令、
> 判定与规避方式。代码本身没有构建错误（见 §1 的通过记录）。

判「真红 vs 环境红」的固定三问，新条目要能答完才允许写"已判"：

1. 同一条命令连续跑 2 次以上，结论稳吗？稳 ⇒ 不像抖动。
2. 换一个无关维度切一刀（profile / 平台 / 过滤到单例 / 少传一个 API 参数），红跟着切吗？
   跟着切 ⇒ 是那条路径的代码，不是机器。
3. 判据能不能变成一条命令复算？写不出来就还没判完。

没判完的条目必须写明"未判"并留下下一步要什么证据——把环境红拿去改代码，比那条红本身更贵。


## 1. 结论先行

| 仓库 | `cargo check --all-targets` | 备注 |
|---|---|---|
| `bfxh/trit-agent-kernel`（本仓库） | **通过**（17.4 s，5 个 crate） | 前提：`RUSTC_WRAPPER=` 绕开 sccache，见 §2 |
| `bfxh/trit-mc`（Minecraft 托管，独立项目） | **通过**（3.8 s） | 零依赖纯 std；已有 CI（Windows + Ubuntu，fmt / clippy / test / release build）；最近 `main` success（2026-11-23） |

## 2. 构建故障：sccache 连接被重置（本机，不是代码问题）

**现象**（首次构建，未加任何环境变量）：

```
error: process didn't exit successfully: `sccache '...\1.99.0-x86_64-pc-windows-gnu\bin\rustc.exe' -vV` (exit code: 2)
--- stderr
sccache: error: failed to execute compile
sccache: caused by: Failed to send data to or receive data from server
sccache: caused by: Failed to read response header
sccache: caused by: 远程主机强迫关闭了一个现有的连接。 (os error 10054)
```

**根因**：`RUSTC_WRAPPER=sccache` 指向的 sccache 服务端已经死掉/端口被重置；cargo 在探测
`rustc -vV` 时就失败，于是整次构建在「读 Cargo.toml」之前就中止——看起来像代码编译不过，
实际一行代码都没编。

**复现**：

```bash
cd trit-agent-kernel
cargo check --workspace --all-targets        # 红：sccache ... os error 10054
```

**规避 / 判定**：

```bash
RUSTC_WRAPPER= CARGO_INCREMENTAL=0 cargo check --workspace --all-targets   # 绿：Finished in 17.44s
```

- 判定口径：**只有带 `RUSTC_WRAPPER=` 复跑仍然报错，才算代码问题**。仅 sccache 报错 = 环境问题。
- 长期修法（任选一）：重启 sccache 服务（`sccache --stop-server && sccache --start-server`），
  或在 `~/.cargo/config.toml` 里去掉 `rustc-wrapper`，或按需用上面的环境变量单次绕开。

## 3. CI 现状（`bfxh/trit-agent-kernel`）

2026-11-28 复核：`ci.yml` 包含 `test`（Ubuntu / Windows / macOS：fmt / clippy / 全量测试）、
`cross-check`（aarch64 整工作区、LoongArch 核心 crates）与 `stress`（崩溃回放 / 并发不变量 /
supervisor + MCP 多轮）；`verified-core` 固定 1.100.0 跑 K3 规格。最近一次 `main` push
（`6a57794`，2026-11-27）CI 与 verified-core 都是 success。

本地门与 CI 门的逐条对照见 [docs/BUILD-AND-CI.md](docs/BUILD-AND-CI.md)。

`bfxh/trit-mc` 已有 `.github/workflows/ci.yml`（Windows + Ubuntu，fmt / clippy / test /
release build）；最近 `main` run success（2026-11-23）。

## 4. 给接手者的最小验证顺序

```bash
# 1) 先排除环境：sccache 死掉会让一切构建看起来都红
RUSTC_WRAPPER= cargo check --workspace --all-targets

# 2) 再看测试
RUSTC_WRAPPER= cargo test --workspace --quiet

# 3) 只有 1、2 都带 RUSTC_WRAPPER= 仍失败，才按编译错误处理
```

## 5. 仍未完成（2026-11-28）

- 国产系统（麒麟 / 统信 UOS、ARM64 / LoongArch）的运行时验证仍未完成；当前只有编译门，
  验证矩阵与步骤见 [docs/PLATFORM-SUPPORT.md](docs/PLATFORM-SUPPORT.md)。
- LoongArch 上 `trit-host` 仍受 TLS 依赖限制，未纳入编译门。
- `verified-core` 固定 1.100.0；升级 MSRV / stable / Verus 时三处版本要一起对齐。
- 本机 sccache 故障仍会伪装成编译错误；CI 没有这个问题，本地先 `RUSTC_WRAPPER=`。
- GitHub Actions 的最近状态只作为证据，不代替本机复现；PR 仍需跑本地门。

## 6. 并发时序 flaky 登记（2026-12-04 实测）

> 口径：这五条**没有**被 `#[ignore]`、也没有进隔离台账 —— 它们照样跑、照样偶发红。
> 记在这里是为了"重跑转绿"必须留痕，不是给它们发通行证。
> owner = 仓库维护者（`bfxh`）；到期日 **2026-12-18**。到期要么定位根因修掉，要么复验后改期并写清为什么还要留。

| 测试 | 位置 | 现象 | 复算命令 | 判定依据 |
| --- | --- | --- | --- | --- |
| `supervisor_loop_restarts_without_explicit_ensure` | `crates/trit-host/src/supervisor.rs:3573` | 断言 `restarts() >= 1` 挂 | `cargo test -p trit-host --lib`（并发）对比 `-- --test-threads=1` | 隔离 5/5 过；单线程全量 469/469 过；并发全量两轮 1 过 1 挂 ⇒ 时序竞争，非逻辑错 |
| `oversized_response_is_failed` | `crates/trit-host/tests/remote_subagent.rs:352` | 期望 `Failed { message ~ "exceeds" }`，实得 `Aborted` | `cargo test -p trit-host --test remote_subagent` | `main` 的 `test (windows-latest, stable)` 上出现过；同一提交三平台仅 windows 红 |
| `pending_lease_survives_restart_and_expires` | `crates/trit-host/tests/remote_ledger.rs:734` | lease 过期时序 | `cargo test -p trit-host --test remote_ledger` | PR #125 的 windows 红，重跑（`run_attempt=2`）转绿 |
| `stale_completion_is_aborted_instead_of_returned` | `crates/trit-host/tests/remote_ledger.rs:1094` | `panic!("unexpected completion before takeover")` | `cargo test -p trit-host --test remote_ledger` | #120 的 `test (macos-latest, stable)` 红、同提交另一轮绿；测试把 TTL 写死 50 ms / 睡眠 300 ms / 接管 200 ms，runner 满载时时钟漂移 |
| `monitor_probes_isolated_nodes_with_bounded_concurrency` | `crates/trit-host/tests/remote_health.rs:328`（修前） | 断言 `elapsed < 700 ms` 挂 | `cargo test -p trit-host --test remote_health monitor_probes` | `ede9db6` 上 `pull_request` 的 macos 红（run `47275109393`）、同提交 `push` 的 macos 绿（run `47275102988`）；4×250 ms 探测的并发余量只有 2.8 倍，共享 runner 上建连 + 线程启动就能吃满 ⇒ **根因已修**：改判服务端"同时在飞峰值 == 4"，墙钟余量退到 2 倍窗口（串行需 4 个窗口），并发度改成 1 时该断言必红 |


同形未红的门还有一处：`crates/trit-host/tests/remote_fleet.rs:291` 用的是同一个 4×250 ms / 700 ms
余量写法。它没在 CI 上挂过，这次**不动**——没有证据就把两条一起改，等于拿没复现的失败当已知的失败。
它再红一次时，按 `remote_health` 这条路改（服务端在飞峰值 + 相对余量）。

## 6.1 `concurrent_appends_are_serialized`：判成**平台缺陷**，不按 flake 处理

2026-12-04 在 #128 的 head 上实测（同提交 `push` 轮 windows 绿、`pull_request` 轮 windows 红，
run `47277335991` / job `144854180494`）。表面看符合 §6 的"单平台红 + 同提交另一轮绿"，
但失败是产品代码返回了 `Err`，不是断言太紧，所以**不进上面那张表**：

```
panicked at crates\trit-orch\tests\trace_event_store.rs:182
TraceIo { message: "检查点 I/O 失败: Access is denied. (os error 5)" }
```

### 已经证实的部分

- 报错前缀 `检查点 I/O 失败` 只存在于 `crates/trit-schedule/src/checkpoint/mod.rs`
  （`CheckpointError::Io`）⇒ 失败来自 `TraceEventStore::lock()` → `lock_dir`
  （`crates/trit-orch/src/trace_store.rs`、`crates/trit-schedule/src/checkpoint/lock.rs`），
  **不是** `append` 的写文件或 `checkpoint` 的 `fs::rename`。
- `lock_dir` 里 `try_lock_dir(path)?` 与 `break_stale_dir(path)?` 两处都用 `?` 上抛
  ⇒ 只要这两步返回 `Io`，**5 秒超时重试被完全绕过**，本该是 `LockBusy` 的竞争变成即时失败。
  这条与平台无关，是逻辑缺陷，**已在 #129 修掉**：现在竞争类错误记进 `last_error` 继续等，
  超时后才上抛最后一条。
- 双层字符串化：`trace_store.rs` 先 `error.to_string()` 再塞进 `std::io::Error::other(...)`，
  `LockBusy`（锁被占）和 `Io`（文件系统坏了）到 trace 侧塌成同一个 `TraceIo`，读日志分不出成因。
  **同样在 #129 修掉**（锁错误分级）。
- 本机（同为 Windows）**复现不出来**：`cargo test -p trit-orch --test trace_event_store` 20 轮全绿，
  再直接拿测试二进制以 `--test-threads=8` 压 `concurrent_appends` 120 轮也全绿（合计 140 次零失败）
  ⇒ 低概率竞争，不是必现。（顺带一条踩坑：测试二进制在
  `debug/build/trit-orch/<hash>/out/`，不在 `debug/deps/`；按 `deps/trace_event_store-*.exe` 找会拿到空路径，
  循环 150 轮"全红"其实是一次都没跑起来。）

### error 5 的来源：已定位（2026-12-08 实测）

第一版在这里写的是"Windows 上名字被占时 `create_dir` 报 os error 5 而非 already exists"，
**这条已自我推翻**：实测 `CreateDirectoryW` 撞已存在的**文件**名与撞已存在的**目录**名都返回
`winerror=183`（`ERROR_ALREADY_EXISTS`），会正常走"被占 ⇒ `Ok(None)` 重试"分支。

真正来源是**回收方（`remove_dir_all`）与抢锁方（`create_dir` / `write_owner`）的并发**，
不是锁与锁之间的竞争，也不是父目录权限。两个候选猜到这里都验完了，夹具在仓里：
`crates/trit-schedule/tests/lock_error5_matrix.rs`（`#![cfg(windows)]`）。

**确定性矩阵**（默认跑，每格一个独立目录）：

| 形状 | 实测 | 结论 |
| --- | --- | --- |
| 目录已存在再 `create_dir` | `AlreadyExists`（183） | 不是 5 |
| 目录句柄带 `FILE_SHARE_DELETE` | `RemoveDirectoryW` = 0 | 让出删除权限就删得掉 |
| 目录句柄**不带** `FILE_SHARE_DELETE` | `RemoveDirectoryW` = 32 | 共享冲突，不是拒绝访问 |
| 子文件句柄带 `FILE_SHARE_DELETE` | `remove_dir_all` = ok | — |
| 子文件句柄**不带** `FILE_SHARE_DELETE` | `remove_dir_all` raw = 32 | 同上 |
| 目录设只读属性 | `RemoveDirectoryW` = 5 | 唯一能**确定**造出 5 的形状；锁目录从不设只读 |
| 进程 CWD = 该目录 | `RemoveDirectoryW` = 32 | **排除**「CWD 占着目录导致 os error 5」这个猜测 |

**压力复现**（`--ignored`，1 个抢锁线程 + 1 个 `remove_dir_all` 线程 + 1 个探测线程，2 秒一轮）：

| 读数 | 修前 | 修后（连跑 5 轮） |
| --- | --- | --- |
| 抢锁轮数 | 1177 | 757 ～ 1046 |
| 造出的 `ACCESS_DENIED` | 1157 | 787 ～ 1157 |
| 上抛成 `Io` 的 os error 5 | **245** | **0** |

写持有者记录那一档的状态实测（instrumented 一轮，读完即回滚）：
`exists=true is_dir=true owner=false probe_file=false parent_probe=true kind=PermissionDenied`
——目录还在、没人认领、连新建探测文件都被拒，父目录却一切正常。所以判据是
「父目录健康 ∧ 目录没人认领」，不是「目录还在就是故障」。

### 修法（本次）

`crates/trit-schedule/src/checkpoint/lock.rs`：

1. `treats_as_occupied`：`PermissionDenied` 不再只看 `path.exists()`——回收窗口里目录进入
   delete-pending，`exists()` 已经读成 `false` 而 `create_dir` 仍报 5（实测占 error 5 的一半以上）。
   加一条父目录探针 `parent_accepts_new_dir`（建一个唯一名字的兄弟目录再删掉）：探得通 ⇒ 竞争，
   按被占重试；探不通 ⇒ 父目录真没权限，仍按故障上抛。
2. `try_lock_dir` 写 `owner.json` 失败：`owner_write_is_contended(error) || dir_is_unclaimed_and_parent_ok(path)`
   ⇒ 退让（`Ok(None)`）；父目录建不动新目录才上抛。
3. `CheckpointError::Io` 现在带操作名（`创建锁目录失败：…` / `写持有者记录失败：…` /
   `准备锁目录的父目录失败：…`）。原来只有一句「拒绝访问。 (os error 5)」，定位不到是哪一步。

复算命令：

```bash
cargo test -p trit-schedule --test lock_error5_matrix             # 确定性矩阵
cargo test -p trit-schedule --test lock_error5_matrix -- --ignored # 压力复现（修后必须 0）
# 修前对拍：把 treats_as_occupied 的 PermissionDenied 判据改回 path.exists()、
# 把 dir_is_unclaimed_and_parent_ok 改成恒 false，再跑上面那条 ⇒ 2 秒内上抛 245 次
```

CI：`ci.yml` 的 `test` job 在 Windows 那条腿上加一步跑 `--ignored` 压力复现（默认不跑，
因为它靠竞争造窗口）；压力那条自己判红"一次 ACCESS_DENIED 都没造出来"，
夹具没复现缺陷类时不算绿。

### 2026-12-08 复核：两条已证实缺陷已修；两条写错的读数撤回

**修法已落地**（判据是可读的代码位置，不是"我记得改过"）：

- `crates/trit-schedule/src/checkpoint/lock.rs:134` 的 `lock_dir` 现在把 `try_lock_dir` /
  `break_stale_dir` 的 `Err` 记进 `last_error` 后**继续循环**，满 5 秒才上抛
  ⇒ "竞争类 `Io` 绕过 5 秒重试、变成即时失败"这条消失了。
- `crates/trit-orch/src/trace_store.rs:48` 的 `lock()` 把 `CheckpointError::LockBusy` 映射成
  `Error::TraceLockBusy`、其余映射成 `Error::TraceLock`，不再双层 `to_string()` 折叠；
  `crates/trit-orch/tests/trace_event_store.rs` 的 `lock_busy_and_lock_failure_are_reported_distinctly`
  把两类钉死（`kind()` 分别读 `trace_lock_busy` / `trace_lock`）。

⇒ 2026-11-30 那种"锁层 `Io` 立刻以 `TraceIo` 冒出来"的形态在当前代码上不会照原样重现；
同一处现在会先重试满 5 秒再以 `TraceLock` 上抛。仍未判的只剩**os error 5 的确切来源**（上面两个候选）。

**撤回两条写错的读数**（它们来自一份重复台账 `docs/BUILD-ISSUES.md`，那份文件已并入本条并删除）：

| 撤回的读数 | 为什么撤回 |
| --- | --- |
| "本机已复现：整份 binary 60 轮里红 2 次" | 日志**没有留存**（`grep -rl "concurrent_appends_are_serialized ... FAILED"` 在 `E:\tmp` 与工具输出缓存里都读空）；2026-12-08 用带 `DONE` 标记的循环复跑 **120 轮 0 红**（`/e/tmp/tescap3.log` 末行 `DONE 2026-12-08 03:52:29 rounds=120 red=0`），与本节原有的 140 次零失败一致 |
| "220 轮 × 2 份并发副本 0 红" | 那条循环**没跑完**：2026-12-08 03:27 它还在后台跑，`tescap.log` / `tescap2.log` 各只有 1 轮。半截读数不能当结论 |

**顺带两条踩坑**（都实测过）：

- 那条没跑完的循环一直占着测试二进制，同时段 `cargo test` 在**链接阶段**报
  `ld.exe: cannot open output file … Permission denied`。看到链接期 Permission denied 先查遗留测试进程
  （`tasklist /FI "IMAGENAME eq trace_event_store*"`），别当代码问题。
- "那次 CI 红只留下 `unwrap() on an Err value`、变体和路径都被吞了"是**错的**：原文在
  `/e/tmp/b11-run2-failed.log:2817`，变体、路径、os error 三个都在——
  `TraceIo { path: "C:\Users\RUNNER~1\AppData\Local\Temp\trit-orch-event-store-concurrent-8232-0-….jsonl", message: "检查点 I/O 失败: Access is denied. (os error 5)" }`。

**为下一次红做的准备**：`concurrent_appends_are_serialized` 的 append 失败现在点名
`trace=` / `kind=` / 原文（已用注入验证消息真的打得出来：把 store 指向父目录 ⇒
`kind=trace_io 原文=trace io at E:\tmp: 拒绝访问。 (os error 5)`），下次真红时不用再靠猜。

**复算（必须看到 `DONE` 行才算结论）**：

```bash
out=/e/tmp/tescap3.log; : > "$out"
for i in $(seq 1 120); do
  cargo test -p trit-orch --test trace_event_store >> "$out" 2>&1 \
    && echo "round=$i verdict=green" >> "$out" \
    || echo "round=$i verdict=RED" >> "$out"
done
echo "DONE rounds=120" >> "$out"
```

### 为什么判成 flake 而不是放过

近 15 次红 CI 里 `test (windows-latest, stable)` 失败 14 次，分两类：

- **仅 windows 红**（4 次，含 `main` 上两次）→ 时序 flake，按上表登记；
- **仅 macOS 红、同提交另一轮绿**（2 次：`stale_completion_is_aborted_instead_of_returned`、`monitor_probes_isolated_nodes_with_bounded_concurrency`）→ 同一类；
- **三平台同红**（10 次）→ 真坏（clippy / 编译），不许按 flake 处理。

复算入口：`python D:/KF/_tooling/scripts/flake_ledger.py --repo bfxh/trit-agent-kernel`
（2026-12-04 读数：200 次 run 里 6 次是"重跑才绿"，隔离台账 0 条 —— 本节就是补这个洞）。

### 已知 CI 自身缺陷（会伪装成"检查不稳"）

`ci.yml` 同时挂无过滤的 `push:` 与 `pull_request:` ⇒ 每个 PR 分支在同一个 SHA 上跑两轮，
ruleset 的必需检查汇总会挑中**先完成的那一轮的 FAILURE**。表现是"按钮红、点进去有一轮全绿"。
处置：看到红先看 `check-runs` 里同一 `name` 是否有两条不同结论，再决定要不要改代码。
根治要改 workflow 触发过滤，属改动 CI 行为，需维护者确认后再动。

## 7. `--release` 档下 6 例沙箱用例红（本机，2026-12-07 实测）

**现象**：`cargo test --release -p trit-host --lib` 里 6 例全红，报错都在同一处 Win32 调用：

```
panicked at crates\trit-host\src\appcontainer.rs:994:88
called `Result::unwrap()` on an `Err` value: "CreateProcessW 调用失败：参数错误。 (os error 87)"
```

红的是 `appcontainer::tests::captured_run_*`（4 例）与 `peer_link::tests::approved_control_*`（2 例），
判定行分别在 `appcontainer.rs:994/1013/1030/1047` 与 `peer_link.rs:2445/2497`。

**复现**（两条都要跑，只跑一条得不出结论）：

```bash
cargo test --release -p trit-host --lib -- appcontainer::tests::captured_run peer_link::tests::approved_control  # 红
cargo test           -p trit-host --lib -- appcontainer::tests::captured_run peer_link::tests::approved_control  # 绿
```

**同提交对拍**（2×2，全部实测，不是推断）：

| 代码 | debug | release |
| --- | --- | --- |
| `ecd4e1d`（干净 worktree，`git worktree add --detach D:/trit-headcheck HEAD`） | 6 passed | 6 failed |
| `ecd4e1d` + 本次 TMP 残留门改动（本工作树） | 6 passed | 6 failed |

⇒ **判红的是编译档，不是改动**。静态证据一致：`appcontainer.rs` / `peer_link.rs` 不在本次
`git status` 的改动清单里，且这两个文件的测试一次都没引用 `LocalTools` / `TempDir`
（`grep -n "LocalTools\|TempDir\|trit_test_support" crates/trit-host/src/{appcontainer,peer_link}.rs` 读空）
⇒ 与被改的 `tools.rs::open_workspace`、`trit-test-support::TempDir` 代码路径不相交。

**与 CI 的关系**：`ci.yml` 跑的是 `cargo test --workspace --no-fail-fast`（debug 档）⇒ 三平台 job
不受这条影响（#142 的 `test (windows-latest, stable)` 为绿）。它只影响本机用 `--release`
量东西的场合——TMP 残留门首次量基线时就是用它当"全绿基线"，结果被这 6 例污染，
所以基线改在 debug 档重量（见 [docs/TMP-POLICY.md](docs/TMP-POLICY.md) §5 基线）。

**别把另一批同名红算到这条头上**：debug 档整仓并发跑时，`peer_link::tests::*` 也有 4 例红过
（`approved_control_runs_in_the_sandbox_and_returns_output`、`approved_control_still_cannot_write_outside_the_control_workspace`、
`data_neither_lands_nor_leaves_without_a_notification`、`paired_peer_completes_handshake_and_transfers_data`，
650 passed / 4 failed，见 [docs/TMP-POLICY.md](docs/TMP-POLICY.md) §5 那张表），
但报错是 `peer_link.rs:1762/1998/2261` 上的 **os error 10060**（本机 loopback 连接超时），
不是 `CreateProcessW` 的 87，且复跑即绿 —— 那是负载相关的时序，不是编译档差异。
所以 §7 的结论只覆盖 **87 这一类 = release 档稳定红**；debug 档过不代表它们永远过。
这批 10060 没进 §6 的 flaky 台账：只在整仓并发的压力下现形，单跑该模块复现不了，证据还不够立条目。

**成因（2026-12-08 定案，原「尚未证实」作废）**：`UpdateProcThreadAttribute`
**只记指针、不复制值**，真正读发生在 `CreateProcessW` 内部；原代码里 `inheritable` 是
`if capturing {}` 块内的临时数组，块结束就没人再读它，优化器有权回收那块存储 ⇒ release 下
`CreateProcessW` 读到垃圾句柄，报 87。debug 恰好没事只是因为那块栈内存还没被别人用过——
"看起来偶发"其实是确定的编译器行为。三次 A/B 把这条钉死（同一台中文 Windows）：

| 实验 | 结果 | 说明 |
| --- | --- | --- |
| 跳过 `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` 那次 `UpdateProcThreadAttribute`（属性数降到 1） | release **绿** | 红只在带句柄列表这条路上 |
| 只把句柄数组换成 `Box::new([...])` | release **仍红** | 不是"栈槽被复用"这么简单 |
| 同一数组换成 `Box::leak(...)` | release **绿** | 存储必须真正稳定地活到 `CreateProcessW` |
| 数组上提到函数作用域（`let mut inheritable`，块内赋值） | release **绿** | 采纳的形态：改动最小、不泄漏 |

**修法**：数组声明上提到函数作用域；`CreateProcessW` 之后加一条
`std::hint::black_box((&capabilities, &inheritable))`。如实记录：单独删掉这条 `black_box`，
当前代码生成下**仍然绿**（上提本身已足够）；留它是因为"够不够"取决于优化器今天的行为而不是
任何契约——这条读起来像噪音的语句把"属性值必须活过那次调用"写成代码里可见的约束。
复算（修前红 4+2 例 / 修后绿，同一条命令）：

```bash
TMP=/e/tmp/rel cargo test --release -p trit-host --lib appcontainer
TMP=/e/tmp/rel cargo test --release -p trit-host --lib peer_link::tests::approved_control
```

**为什么门没拦住**：CI 与 pre-commit 跑的都是 debug（`cargo test --workspace`）。这类"只在优化后
现形"的红只有 release 跑一遍才看得见；release 沙箱门已于 2026-12-08 接进 CI
（`ci.yml` → `jobs.release-sandbox`，已升为必需检查，见 §9）。

## 8. `bash: 拒绝访问。 (os error 5)`——环境红，本机已不复现

- **出处**：`/e/tmp/precommit4.log`（一次 pre-commit 全量跑的历史日志），
  `tools::tests::shell_outcome_records_the_real_exit_code` 在 `crates/trit-host/src/tools.rs:2915`
  `unwrap()` 处抛 `Io("bash: 拒绝访问。 (os error 5)")`。
- **判定**：环境红 / 历史红，**不改代码**。证据：
  - 本机 debug 1 次 + release 3 次连续跑同一条测试，全绿（`finished in 0.08s` 量级，不是被过滤掉）；
  - `C:\WINDOWS\System32\bash.exe` 实跑正常：`GNU bash, version 5.2.37(1)-release (x86_64-pc-linux-gnu)`，
    退出码 0 ⇒ WSL 入口没坏；
  - PATH 顺序里 `C:\WINDOWS\System32`（第 19 段）在 Git 的 `bin`（第 56 段）之前 ⇒
    `bash` 解析到的是 WSL 转发器。AppContainer 里跑 WSL 转发器被拒、宿主直接跑没事，
    与该测试当时走的是无沙箱 shell 路径（`allow_unsandboxed_shell = true`）合起来解释得通，
    但**没有留下当次的解析证据**，所以这条只能记成"机制推测 + 现状不复现"。
- **复算**：

  ```bash
  for i in 1 2 3; do cargo test --release -p trit-host --lib tools::tests::shell_outcome; done
  ```

- **要再判的条件**：同一条命令在干净工作树、且 `bash` 解析结果留得下证据的情况下再红一次，
  就升级成真红重判；只红一次不足以立项改代码。

## 9. release 沙箱门进 CI：已落地并升为必需检查（2026-12-08）

`§7` 那类红 debug 跑看不见（成因与修法见 §7：属性值必须活到 `CreateProcessW`）。修完之后仍要有一道门
保证它不回来，所以按最小口子接进 CI：`ci.yml` → `jobs.release-sandbox`
（`release sandbox gate (windows-latest)`，60 分钟），**只跑沙箱两族**的 release 测试，不是整仓
`--release`（那会把不相干的用例一起拖进构建时间）。

判定者是 `scripts/release_sandbox_gate.py`：它不跑测试、只判日志，读不到一律判红。

- 读不到 `running N tests` 或 `test result:` ⇒ 判红（「读不到」不等于「没问题」）；
- `appcontainer::tests::captured_run` 与 `peer_link::tests::approved_control` 各至少 1 例，且总通过数
  ≥ `--expect`（默认 6）——过滤串写错、libtest 把两个过滤串当成「与」、用例被改名，都会让门空转，
  空转必须判红；
- 有失败用例、`test result:` 不是 ok、`running` 与通过数对不上 ⇒ 判红；
- cargo 自己的退出码也必须为 0：日志再绿、退出码非 0 同样判红（CI 那一步显式判，不交给门）。

门自身的反证：`python3 scripts/release_sandbox_gate.py --self-test`（13 条夹具 + 「读不到日志」一条，
含缺结论行、缺 running 行、计数对不上、把失败当通过、跑错族、只跑到一族、通过数不足）；
变异复算 `python3 scripts/release_sandbox_gate_mutants.py run`（10/10 全杀；本地跑，不进 CI——
它要往工作树里写变异再还原，和并行的构建/提交抢同一份文件）。

**已升为必需检查（2026-12-08）**：判定步去掉了 `continue-on-error`，红就拦合并；
`release sandbox gate (windows-latest)` 已写进 `.github/required-checks.txt`，ruleset 101 同步到 10 条。

升门前的 runner 读数（PR #153 推送那次，job `147077460227`，整条腿 2 分 49 秒）：

- `running 6 tests` → 6 例 `... ok`，`test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 651 filtered out`；
- 门自己判绿：`通过 6 例 / 失败 0 例（要求至少 6 例）`，`appcontainer::tests::captured_run：4 例通过`，
  `peer_link::tests::approved_control：2 例通过`；
- `cargo_rc='0'`，判定步没有走 `::warning::` 分支。

本机读数（`ae0e4a4` + 本分支，2026-12-08）同样：release 档 6 例全绿、门判绿、cargo 退出码 0。
复算 runner 读数：

```bash
gh api repos/bfxh/trit-agent-kernel/actions/jobs/147077460227/logs --allow-escape-sequences \
  | tr -d '\033' | grep -E "running [0-9]+ tests|test result:|沙箱门|cargo_rc"
```

用例增删或改名时要同步改 `--expect` 与门里的 `SANDBOX_FAMILIES`：少一例门会判红（这是有意的，
fail-closed），改错族名门会空转判红。

复算：

```bash
cargo test --release --locked -p trit-host --lib -- \
  appcontainer::tests::captured_run peer_link::tests::approved_control 2>&1 | tee /e/tmp/release-sandbox.log
python3 scripts/release_sandbox_gate.py --log /e/tmp/release-sandbox.log --expect 6
python3 scripts/release_sandbox_gate.py --self-test
python3 scripts/release_sandbox_gate_mutants.py run
```

## 10. `startup_failure`：run 起来了但一个 job 都没有——平台侧，未判

- **现象**：PR #149 分支上 `693d24a` 这一次推送（2026-12-07T19:24Z），`CI`（run `47900385919`）
  与 `git 规范检查`（run `47900383834`）两条 `pull_request` run 的 conclusion 都是
  `startup_failure`：`run_started_at == updated_at == 19:24:18`（即起即死），
  `commits/693d24a/check-runs` 读出**空集合**（0 个 job、0 条检查）。同一分支 30 分钟前那次推送
  （`c94afc9`，18:53:48Z）四条 workflow 全起来了。必需检查一条都没上报 ⇒ PR 读成
  `MERGEABLE/BLOCKED`，合并按钮不亮。
- **判定**：**未判，但已排除"我改坏了 workflow"**。反证三条，都可复算：
  - `git diff --stat c94afc9 693d24a -- .github/workflows/` = `ci.yml` 1 增 5 删，**逐行都在注释里**；
  - `git-policy-check.yml` 在这两个 commit 之间**一个字节都没动**，而它 18:53 刚跑成功、19:24 同样判死；
  - 本地 `yaml.safe_load` 解 5 份 workflow 全 OK（`on.push.branches=["main"]` + 裸 `pull_request`），
    `actions/checkout@fbc6f39…` / `dtolnay/rust-toolchain@b725ed…` 两个 pin 都还取到 sha。
- **第二例独立观测（同一天、另一个 sha、同一形态）**：`fe5a693`（#146 的 head，
  `docs/audit-round2-status`）在 16:52:51Z 的 `push` 那份里 `CI` 判 `startup_failure`，
  而**同一事件**里 `提交身份检查` 与 `git 规范检查` 都是 success；30 秒后（16:53:21Z）同一 sha 的
  `pull_request` 那份四条 workflow **全绿**（含 CI）。近 100 条 run 里 `startup_failure` 共 3 条：
  两条是 `693d24a`，一条是 `fe5a693`。
  ⇒ 判据更硬：起死的是"某个 sha 的其中一份 run"，同 sha 同事件的兄弟 workflow 照常成功
  ⇒ **与 workflow 内容无关**。两例都发生在**重复的那一份**上（`fe5a693` 是 push 那份、
  `693d24a` 是 pull_request 那份），所以把 §6 末尾那条双触发修掉（PR #149：push 只留主干）
  同时也压掉了这类暴露面。
- **恢复手段只有一条，且和 §6.1 那类相反**：`gh run rerun` 对 `startup_failure` 回
  `cannot be rerun; This workflow run cannot be retried`——启动阶段就死的 run 不在可重跑集合里。
  所以别无选择，只能**往分支再推一次**（通常是同步主干）。这条口径以前没写在任何文档里，
  容易让人在 rerun 上白耗一轮。
  实测：#149 推了一个说明原因的空提交（`08397c2`）后，四条 workflow 重新上报，
  `startup_failure` 没有复现。
- **复算**：

  ```bash
  gh api repos/<仓库>/actions/runs/47900385919 --jq '{conclusion,run_started_at,updated_at,path}'
  gh api repos/<仓库>/commits/693d24a/check-runs --jq '.check_runs | length'   # 期望 0
  git diff --stat c94afc9 693d24a -- .github/workflows/
  gh run rerun 47900385919   # 期望：cannot be rerun
  gh api "repos/<仓库>/actions/runs?head_sha=fe5a6938fc566d9abaf5120158fe99c9da755ae7" \
    --jq '.workflow_runs[] | "\(.created_at) \(.name) [\(.event)] \(.conclusion)"'
  ```

## 11. `git 规范门`：分支 push 轮判红、PR 轮判绿——同一个必需检查两轮结论不同（2026-12-08）

- **现象**：#151（head `a0af276`）与 #150（head `df5a3bc`）的 `git 规范检查`，
  `pull_request` 轮 success（run `47955535763` / `47956288130`），
  `push` 轮 failure（run `47955527919` / `47956276649`，job `147104396995` / `147106937530`）。
  两个 PR 都读成 `MERGEABLE/BLOCKED`、`git 规范门` FAILURE——同一个 head sha 上有**两份**同名
  check run，红的那份把合并按钮按住了。
- **判定**：**真红，不是环境问题**。push 轮判的范围是 `BEFORE..HEAD`；分支同步主干之后，这段范围里
  带进了主干提交，而主干上有 `ae0e4a469156`（`Merge pull request #148 from
  bfxh/fix/appcontainer-attribute-value-lifetime`，首行 **75 字符 > 72**）。本机复算（不靠读日志）：

  ```bash
  # 红：判 15 条提交信息，问题点名 ae0e4a4（rc=1）
  python scripts/git_policy_scan.py --root . --check --branch fix/lock-transient-access-denied \
    --range "8cea70ab0bd00bafd47f5dec52bbdcc409a2080d..a0af276d04322b6cf8e01111cfbb9db3c431a166"
  # 诊断：只判本分支自己那 1 条时是绿的（rc=0）——红完全来自被带进来的主干提交
  python scripts/git_policy_scan.py --root . --check --branch fix/lock-transient-access-denied \
    --range "8cea70ab0bd00bafd47f5dec52bbdcc409a2080d..a0af276d04322b6cf8e01111cfbb9db3c431a166 --not origin/main"
  ```

- **主干那条债**：`ae0e4a4` 的首行由 GitHub 生成，分支名太长顶破了 72。
  [GIT-POLICY.md](docs/GIT-POLICY.md) §二.4 写的补救是「改标题重开」，对**已经合进主干**的提交
  不成立（本规范第二条：不改写已推送的历史）。主干那次 push 轮确实判红了，但主干 push 是**事后
  判红**，拦不住已经落地的提交——这是「服务端判定者对主干没有阻断力」的又一例。
- **修法**（两步，缺一不可）：
  - **#149 把 push 限到主干**（`push: branches: [main]`）：分支 push 轮不再存在，「同一个 head sha 上
    两份同名检查、一红一绿」这种形状随之消失——分支自己的提交由 PR 那一份判，主干提交由主干那次
    推送判。
  - **本 PR 把主干那条 fail-closed 化**：没有可信 before 时原来退回 `--not --remotes`，在
    `fetch-depth: 0` 的 runner 上会把刚推的 ref 自己也排除干净 ⇒ **一条都不判、永远绿**；现在读不到
    before 直接判红。（本 PR 中途曾把分支推送收紧成 `<before>..<sha> --not origin/<主干>` 当保险，
    #149 落地后那条路径不存在，随之删掉——不留死代码。）
  - **没有给 `Merge pull request #N from …` 加豁免**：豁免仍只有 sha 形态的合桩一条；主干推送照判
    （复算：`--range 769e2d801ff273fa96b5a5ccb77a41b8044c0cb4..ae0e4a469156ca9f264ac526abb6be92b4bd38e3`
    仍 `rc=1`，问题行仍是「75 个字符，超过上限 72」）。
- **runner 侧复算**：

  ```bash
  gh api repos/bfxh/trit-agent-kernel/actions/jobs/147104396995/logs --allow-escape-sequences \
    | tr -d '\033' | grep -E "判定参数|git 规范门|问题"
  ```

- **遗留**：`ae0e4a4` 仍在主干历史里，删不掉也不该删；只能保证不再新增——合并一律自己写首行：
  `gh pr merge <n> --merge --subject "<中文，≤72 字符>"`。



## 12. `cfg 双编译门`：观测位的 job「success」不证明门判绿——已升为必需检查（2026-12-08）

`ci.yml` → `jobs.cfg-flip`（`cfg 双编译门 (ubuntu-latest)`）自 #155 起在跑，但判定步带
`continue-on-error: true`：**job 显示 success 只说明容忍生效，不说明门判了什么**。红的时候它照样
上报 success、只打一条 `::warning::`，合并按钮不受影响——把这种检查写进必需检查台账，等于给合并
加了一个永远绿的章。所以升门前先把「绿」换成日志里的判决行来判。

- **读数（5 轮，全绿）**：逐字 `cfg 双编译门：绿`，整条腿 1 分 05 秒～1 分 30 秒。

  | job | 来源 | 判决行时间戳 | 腿时长 |
  |---|---|---|---|
  | 147116170007 | #155 PR 轮（run 47958951852，head `9e0451a`） | 01:03:16Z | 1m10s |
  | 147121981893 | #151 PR 轮（run 47960687026，head `b7c7fd2`） | 01:14:23Z | 1m05s |
  | 147122249080 | #150 PR 轮（run 47960766723，head `b615bb2`） | 01:15:12Z | 1m13s |
  | 147128409237 | #150 PR 轮（run 47962573487，head `9045dd2`） | 01:28:10Z | 1m17s |
  | 147134118699 | 主干 push（run 47964265872，head `d05f638`） | 01:40:06Z | 1m30s |

  前四条都是 `pull_request` 轮、最后一条是主干 `push` 轮——升门要的正是「PR 上就判」，只拿 push
  读数会把合并路径上的判定漏掉。

  复算（同一条命令换 job id 逐个跑）：

  ```bash
  gh api repos/bfxh/trit-agent-kernel/actions/jobs/147134118699/logs --allow-escape-sequences \
    | tr -d '\033' | grep -a "cfg 双编译门"
  ```

  主干那轮的完整输出里还有 `只有合成平台会编到的分支 13 条`——门真在判定，不是空转。

- **改动**：判定步去掉 `continue-on-error`；`cfg 双编译门 (ubuntu-latest)` 写进
  `.github/required-checks.txt`（台账 10 → 11 条）并同步 ruleset 101。
- **顺带补的 fail-closed 口子**：这一步现在把输出 `tee` 到 `$RUNNER_TEMP/cfg-flip.log`，日志里读不到
  `cfg 双编译门：` 判决行就直接判红（脚本崩在中途、退出码 0 却什么都没判，过去会被当成绿），
  退出码非 0 或判决行是「红」同样判红。口径与 §9 的 release 沙箱门一致：读不到 ≠ 没问题。
