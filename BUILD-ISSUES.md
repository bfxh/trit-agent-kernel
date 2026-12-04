# 构建问题清单（2026-11-21 实测 / 2026-11-28 复核）

> 给接手方：这里只记**构建/CI 层面**踩到的问题，每条都有复现命令、
> 判定与规避方式。代码本身没有构建错误（见 §1 的通过记录）。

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

- 报错前缀 `检查点 I/O 失败` 只存在于 `crates/trit-schedule/src/checkpoint/mod.rs:46`
  （`CheckpointError::Io`）⇒ 失败来自 `TraceEventStore::lock()` → `lock_dir`
  （`crates/trit-orch/src/trace_store.rs:45`、`crates/trit-schedule/src/checkpoint/lock.rs:115`），
  **不是** `append` 的写文件或 `checkpoint` 的 `fs::rename`。
- `lock_dir` 里 `try_lock_dir(path)?` 与 `break_stale_dir(path)?` 两处都用 `?` 上抛
  ⇒ 只要这两步返回 `Io`，**5 秒超时重试被完全绕过**，本该是 `LockBusy` 的竞争变成即时失败。
  这条与平台无关，是逻辑缺陷。
- 双层字符串化：`trace_store.rs:47` 先 `error.to_string()` 再塞进 `std::io::Error::other(...)`，
  `LockBusy`（锁被占）和 `Io`（文件系统坏了）到 trace 侧塌成同一个 `TraceIo`，读日志分不出成因。
- 本机（同为 Windows）**复现不出来**：`cargo test -p trit-orch --test trace_event_store` 20 轮全绿，
  再直接拿测试二进制以 `--test-threads=8` 压 `concurrent_appends` 120 轮也全绿（合计 140 次零失败）
  ⇒ 低概率竞争，不是必现。（顺带一条踩坑：测试二进制在
  `debug/build/trit-orch/<hash>/out/`，不在 `debug/deps/`；按 `deps/trace_event_store-*.exe` 找会拿到空路径，
  循环 150 轮"全红"其实是一次都没跑起来。）

### 尚未证实、已排除的一个猜测

我第一版在这里写的是"Windows 上名字被占时 `create_dir` 报 os error 5 而非 already exists"。
**这条已自我推翻**：实测 `CreateDirectoryW` 撞已存在的**文件**名与撞已存在的**目录**名，
两种情形都返回 `winerror=183`（`ERROR_ALREADY_EXISTS`，errno 17），会正常走
`lock.rs:109` 的"被占 ⇒ `Ok(None)` 重试"分支。所以 error 5 另有来源。

剩下两个候选（要复现出来才能定，别当结论用）：其一，锁目录被另一线程 `remove_dir_all`
（`Drop for CheckpointLock` 或 `break_stale_dir`）时，同进程另一线程正往该目录里
`write_owner` —— Windows 删开着的东西正是 `ACCESS_DENIED` 的典型来源；其二，父目录权限/瞬时状态。
定它需要能稳定复现的夹具（本机 20/20 绿说明得加压力或加 `FILE_SHARE_DELETE` 取证）。

### 修法

不分大小写平台，先把两条已证实的缺陷修掉：`lock_dir` 的竞争类错误继续循环、其余才上抛
（保住 5 秒语义）；`trace_store.rs` 不再用 `to_string()` 折叠错误类型。
error 5 的确切来源等复现夹具做出来再单独定，涉及 `trit-schedule` 锁语义，不塞进 #128。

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

