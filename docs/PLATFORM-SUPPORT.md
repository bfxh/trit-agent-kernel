# 平台支持矩阵

状态：事实记录，不是支持承诺。这里把“编译门覆盖”和“运行时验证”分开写；没有运行时
验证的平台不宣称“支持”。CI 的实际 job 见 [BUILD-AND-CI.md](BUILD-AND-CI.md)。

## 1. 当前矩阵

| 平台 / 架构 | 编译门 | 运行时验证 | 结论 |
| --- | --- | --- | --- |
| Ubuntu x86_64 | CI `test`：fmt / clippy / `cargo test --workspace` | CI 实测 | 支持 |
| Windows x86_64 | CI `test`：同上 | CI 实测 | 支持 |
| macOS | CI `test`：同上 | CI 实测 | 支持 |
| Linux aarch64 | CI `cross-check`：`cargo check --workspace --all-targets` | 未做 | 编译面通过，不宣称运行时支持 |
| Linux loongarch64 | CI `cross-check`：核心 crates（排除 `trit-host` / `trit-subagent`） | 未做 | 核心编译面通过；`trit-host` 受 TLS 依赖限制 |
| 麒麟 / 统信 UOS（x86_64 / arm64 / loongarch） | 未进 CI | 未做 | 不宣称支持 |

## 2. 仍未完成

- 国产系统的运行时验证：持久 bash 路径探测、文件通知后端（inotify / FSEvents 等价物）、
  AppContainer / bwrap / sandbox-exec 的可用性、TLS 依赖、Git 与其他 VCS 的可用性。
- LoongArch 上 `trit-host` 的 TLS 依赖与运行时；当前只做核心 crates 的编译检查。
- ARM64 / LoongArch 的运行时性能与并发基线；目前只有编译证据。

## 3. 目标机器验证步骤

在目标机器上按顺序跑，记录 OS / 内核 / 架构、`rustc -V`、命令、退出码与失败日志：

```bash
RUSTC_WRAPPER= cargo check --workspace --all-targets
RUSTC_WRAPPER= cargo test --workspace
cargo run -p trit-host -- diagnostics --workspace .
```

再逐项验证：

- 持久 bash：`trit-host run ...` 的 shell 会话能连续执行并保留 cwd / 环境；
- roots 监听：修改 workspace 文件后收到文件事件；
- 沙箱：`--sandbox builtin` 能启动（Linux 需要 bwrap，macOS 用 sandbox-exec，
  Windows 用 AppContainer），workspace 外写入被拒绝；
- MCP：`--supervisor-config` 能完成 stdio 握手、tools/resources/prompts 发现；
- 会话：session JSONL 可写、可 `--resume`，SQLite / JSONL 投影一致；
- 远程：`remote-echo` / `remote-ledger` 在目标平台可监听、Bearer 生效；
- TLS：provider HTTPS 与远程端点能建立连接。

未跑过的项写 `UNAVAILABLE`，不写“应该可以”。验证完成后，把对应平台的“运行时验证”
改成实测结果并附命令 / 退出码；在那之前保持“不宣称支持”。

## 4. cfg 双编译门（本地）

`scripts/cfg_flip_check.py` 回答一个 CI 矩阵答不了的问题：**有没有哪条 `#[cfg]` 分支
从来没有任何平台会编到？**

```bash
python3 scripts/cfg_flip_check.py --root . --report   # 只报覆盖情况
python3 scripts/cfg_flip_check.py --root . --check    # 覆盖 + 合成平台双编译
```

### 4.1 为什么不把 unix / windows 也翻一遍

CI 的 `test` job 跑 ubuntu / windows / macos，`cross-check` 跑 aarch64 / loongarch
linux——`cfg(unix)` 与 `cfg(windows)` 的每一条分支都已经被某个 job 编过。全量翻转要
多跑两遍整工作区编译，而 20+ 个文件直接用 `std::os::windows` / `libc::` 这类平台专属
API，翻过来必然假红。所以门只盯**第三平台**：

| 合成平台 | 属性 | 覆盖的分支 |
| --- | --- | --- |
| `foreign` | `os=none` / `family=none` / `arch=x86_64` | `cfg(not(any(unix, windows)))` 一类 |
| `wasm32` | `arch=wasm32` / `family=wasm` | 同上，另加 `cfg(target_arch = "wasm32")` |

做法：把仓拷到临时目录，按目标平台把每个平台原子重写成 `all()` / `any()`（真 / 假），
再跑 `cargo check --workspace --all-targets --keep-going`。**所有**平台谓词都要重写，
只点亮合成分支会让同一平台的两套定义同时被编到。

### 4.2 判据

1. **覆盖**：每条 `#[cfg(...)]` 至少被一个 CI 平台或一个合成平台满足；谁都不满足 ⇒ 红。
   三值逻辑：平台原子给真/假，`test` / `feature` 这类与平台无关的原子给“未知”，
   整体“未知”算“可能被满足”。
2. **口径自检**：一条分支都没翻出来、或一条都没点亮 ⇒ 红（空转不能当绿）。
3. **台账对账**：`docs/cfg-flip-ledger.json` 里每个 CI 平台的 `evidence` 字符串必须在
   `.github/workflows/ci.yml` 里出现，否则判“台账与 workflow 漂移”。
4. **豁免**：`known_failures` 条目必须同时给 `reason` / `owner` / `expires`，缺一个就不算豁免。

### 4.3 本次实测（2026-12-04）

- 扫到 198 条 cfg 谓词、5 个 CI 平台；**0 条**没有任何平台会编到；10 条只有合成平台会编到
  （`trit-core/src/parallel.rs` 的 wasm32 分支，`trit-host` 的 lease / tools / supervisor /
  测试，以及 `trit-schedule/src/checkpoint/lock.rs` 的 `process_alive` 兜底分支）。
- 两个合成平台各翻出 99 条、点亮 23 条，`cargo check --workspace --all-targets` 均通过。

门第一次跑就抓到两条真缺陷（都已修）：

- `trit-schedule/src/checkpoint/tests.rs` 的 `dead_pid()` 只在 unix / windows 定义，
  第三平台上 `child` 不存在 ⇒ 整个 lib test 编不过。现在连同用它的那条测试一起
  `#[cfg(any(unix, windows))]`（第三平台上 `process_alive` 本来就返回 `None`，这条
  夹具没有意义）。
- `trit-host/src/supervisor.rs` 的 `kill_process()` 同样只有两套实现，而 `terminate()`
  无条件调用 ⇒ `trit-host` lib 编不过。补了第三平台分支：不编造强杀手段，留给
  `terminate` 的超时路径。

### 4.4 诚实边界

- cargo 仍按**宿主**解析依赖：`Cargo.toml` 里 `[target.'cfg(unix)'.dependencies]`
  这类声明不会跟着翻。所以合成平台只证明“这些分支自身语法 / 类型自洽”，**不**证明
  真能在第三平台上链接或运行；§1 矩阵里“未进 CI / 不宣称支持”的行不因这道门而改变。
- 门按**行**重写 `#[cfg(...)]`：跨行写的谓词不会被翻（当前仓 0 条；出现就会漏覆盖）。
- `cfg!(...)` 宏不在重写范围内（它本来就两边都要能过类型检查）。
- 未进 CI：接进 `test` job 会加两遍整工作区编译，属于改 CI 成本，需单独决定。
