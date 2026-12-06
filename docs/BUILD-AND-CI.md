# 本地门与 CI 门对照

状态：现行。目标不是“本地跑过就算”，也不是“CI 绿就合并”；两边必须跑同一组门，
差异只允许出现在“CI 有额外平台 / 压力覆盖”这一侧。环境排查见
[BUILD-ISSUES.md](../BUILD-ISSUES.md)。

## 1. 工具链

- MSRV：`Cargo.toml` 的 `workspace.package.rust-version = "1.88"`。
- 本地默认：根 `rust-toolchain.toml` 的 `channel = "stable"`，带 `rustfmt` / `clippy`。
- CI：`.github/workflows/ci.yml` 用 `dtolnay/rust-toolchain@stable`。
- `verified-core`：固定 `1.100.0`（Verus / Trit 验证锚点要求），与日常构建分开；
  它证明的是 `trit-core` 的 K3 规格，不代替 workspace 测试。

## 2. 对照表

| 本地命令 | CI job | 覆盖 |
| --- | --- | --- |
| `cargo fmt --all -- --check` | `test`（ubuntu / windows / macos） | 格式 |
| `python3 scripts/secret_scan.py --root .` | `test`（Linux 分片） | 高置信度密钥前缀（私钥、GitHub/AWS/Slack/Google/OpenAI 形状） |
| `cargo clippy --workspace --all-targets -- -D warnings` | `test`（三平台） | lint |
| `cargo test --workspace` | `test`（三平台） | 单测 + 集成 |
| `cargo check --workspace --all-targets --target aarch64-unknown-linux-gnu` | `cross-check` | ARM64 整工作区编译 |
| `cargo check --workspace --exclude trit-host --exclude trit-subagent --all-targets --target loongarch64-unknown-linux-gnu` | `cross-check` | LoongArch 核心 crates 编译 |
| `cargo test --locked -p trit-orch --test recovery --test durable --test trace_replay -- --test-threads=1` | `stress` | 崩溃点回放 |
| `cargo test --locked -p trit-orch --test tick --test coordination --test claim_gate_parity --test budgets -- --test-threads=1`（再跑一次默认并行度） | `stress` | 并发 / 预算不变量 |
| `cargo test --locked -p trit-host --test supervisor_cli -- --test-threads=1`（重复 5 轮） | `stress` | supervisor / MCP 握手竞态 |
| `cargo-verus verify`（在 `bfxh/trit` 验证锚点内替换本仓 `trit-core`） | `verified-core` | K3 形式验证 |
| `python3 scripts/language_policy_scan.py --root . --check` | 未进 CI | 产物语言策略门：文档硬门 + 代码注释/字符串棘轮（见 [LANGUAGE-POLICY.md](LANGUAGE-POLICY.md) §6.1） |
| `python3 scripts/cfg_flip_check.py --root . --check` | 未进 CI | cfg 覆盖判据 + 合成平台双编译（见 [PLATFORM-SUPPORT.md](PLATFORM-SUPPORT.md) §4） |
| `python3 scripts/git_policy_scan.py --root . --check` | `git-policy-check.yml` → `git 规范门` | 分支命名 / 提交信息 / 被跟踪产物 / 主干合入形态（见 [GIT-POLICY.md](GIT-POLICY.md) §二） |

本地一键：`bash scripts/install-hooks.sh` 安装 pre-commit（fmt → 密钥 → clippy → git 规范
→ 磁盘落点 → 去重 → 存在性声明）；`bash scripts/pre-commit.sh --with-tests` 追加整工作区测试。
钩子只是把同一组命令提前到提交前，不替代 CI。

本机 `core.hooksPath` 指向 `~/.githooks`（全局护栏），git 不会看 `.git/hooks/pre-commit`；
护栏自己会在跑完后串联 `.git/hooks/pre-commit`，所以 `install-hooks.sh` 装的链仍然生效——
但前提是**装过**。没装钩子的机器上这条链一次都不会跑，主干口径靠 `git 规范门` 这个服务端
必需检查兜。

## 3. 本地环境注意

- 本机 `RUSTC_WRAPPER=sccache` 服务死掉时，cargo 会在探测 `rustc -vV` 阶段失败；
  先 `RUSTC_WRAPPER=` 复跑，仍失败才算代码问题。CI 没有本机 sccache。
- 本地没跑 cross-check 时，至少跑 `cargo check --workspace --all-targets`；
  LoongArch 的 `trit-host` 仍受 TLS 依赖限制，不在编译门内。
- 国产系统的运行时验证不在 CI 覆盖内，见 [PLATFORM-SUPPORT.md](PLATFORM-SUPPORT.md)。
- 末两行是**只在本地跑**的门：接进 CI 会给 `test` job 加两遍整工作区编译 / 一次全仓扫描，
  属于改动 CI 成本，需要单独决定后再加；在那之前它们不构成合并门禁。

## 4. 不允许的绕法

- 不用 `#[ignore]`、重试、调大超时掩盖失败；失败要么修，要么在 `BUILD-ISSUES.md` 记成
  带复现的环境问题。
- 不为“让 PR 绿”把门改成只对主分支生效，或跳过 `--all-targets` / `-D warnings`。
- 不把“CI 绿”当成合并充分条件：公开 API、安全边界、许可变更仍按
  [MERGE-POLICY.md](MERGE-POLICY.md) 的矩阵审批。

## 5. main 的必需状态检查

`main` 的 ruleset（`101`）把下面 9 个 job 设为必需状态检查，未全绿不可合并：

- `test (ubuntu-latest, stable)` / `test (windows-latest, stable)` / `test (macos-latest, stable)`
- `cross-check (aarch64-unknown-linux-gnu)` / `cross-check (loongarch64-unknown-linux-gnu)`
- `runtime + chaos invariants (repeat)`
- `bench compile gate`
- `embedded trit-core K3 specs`（`verified-core`）
- `git 规范门`（`git-policy-check.yml`）

同时启用 `strict_required_status_checks_policy`：PR 分支必须与 `main` 同步（up-to-date）
才能合并，避免“绿在旧 base 上”。

- 合并前用 `gh pr checks <n>` 确认全部 pass；`gh pr merge --auto` 现在会真正等待这些检查。
- 不要用管理员权限、`--admin` 或直接 push 绕过；绕过一次就等于门不存在。
- 检查名是稳定契约：改 workflow 的 job 名必须同步更新 ruleset，否则 PR 会一直 BLOCKED。
