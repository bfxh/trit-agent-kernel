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
