# 交接：构建 + 安全措施（给接手方）

> 两条硬要求：**构建必须能一键判定红/绿**，**安全门必须默认开、可审计**。
> 这里写清现状、缺口和逐条可执行的做法；不要把「本机能编过」当成保障。
>
> 最后复核：2026-12-24。构建门、密钥扫描与依赖审计（`cargo deny`）已落地；产物准入未接，未落地项在 §2 如实标注。

## 1. 构建门（已落地）

| 项 | 现状 |
|---|---|
| 工具链 | 根 `rust-toolchain.toml`：`channel = "1.101.0"` + `rustfmt`/`clippy`；MSRV 1.101；`verified-core` 固定 1.100.0 |
| 本地构建门 | `RUSTC_WRAPPER= cargo check --workspace --all-targets`；逐条对照见 [docs/BUILD-AND-CI.md](docs/BUILD-AND-CI.md) |
| 格式 | `cargo fmt --all -- --check`；CI `test` job 在 Ubuntu / Windows / macOS 跑 |
| 静态检查 | `cargo clippy --workspace --all-targets -- -D warnings`；同一组 CI job |
| CI | `.github/workflows/ci.yml`：`test`（三平台）、`cross-check`（aarch64 整工作区 / LoongArch 核心 crates）、`stress`（崩溃回放 / 并发不变量 / supervisor + MCP）；`verified-core` 固定 1.100.0 跑 K3 规格。最近一次 `main` push（`6a57794`，2026-11-27）全部 success |
| 构建缓存 | `RUSTC_WRAPPER=sccache` 服务挂掉会让整次构建看似编译失败；先 `RUSTC_WRAPPER=` 排除环境 |

**判红口径（唯一）**：带 `RUSTC_WRAPPER=` 复跑仍失败 = 代码问题；仅 sccache 报
`os error 10054` = 环境问题。

## 2. 安全门（已落地 / 未落地）

| 面 | 现状 | 怎么判 / 还缺什么 |
|---|---|---|
| 密钥 | 已落地 `scripts/secret_scan.py`：高置信度前缀、行内 `allowlist secret`、路径豁免必须写理由；CI `test` 的 Linux 分片先跑 `--self-test` 再跑扫描 | 提交前 `bash scripts/install-hooks.sh` 装 pre-commit；`python3 scripts/secret_scan.py --self-test` 与 `--root .` 退出码都为 0。智谱 bigmodel 的 `<32hex>.<base62>` 无厂商前缀，只能按形状认，边界（越界回看 / 长度前瞻 / 后段含大写）由 `--self-test` 的夹具钉住 |
| 依赖漏洞 | 已落地 `.github/workflows/supply-chain.yml` 的 `cargo deny check` | 每次 PR / 主干推送及每周定时跑 `cargo deny check`（RustSec advisories + yanked）；豁免只写进 `deny.toml` 并带原因与到期条件 |
| 许可证 / 来源 | 已落地 `cargo deny check`（`deny.toml`） | 许可白名单与只认 crates.io 的来源限制在每次 PR / 主干推送与周定时自动检查；引入新依赖仍按 [RIGHTS.md](docs/RIGHTS.md)、[MERGE-POLICY.md](docs/MERGE-POLICY.md) 人工审 |
| 产物入库 | `.gitignore` 已挡 `target/` 等；没有提交期 admission | 需要时复用 `repo_admission.py` + `docs/ADMISSION.md` |
| 身份 / 归属 | 本机 `pre-push` 版权护栏；仓库 CI 没有 vendor 扫描 | 只允许用户本人账号；禁止 AI 厂商账号 / trailer / remote |
| 网络 / 子进程 | 代码评审逐条看；没有统一 hazard gate | 复用 `hazard_gate.py` 的做法 |

```bash
# 本仓库已落地：
python3 scripts/secret_scan.py --self-test   # 门自己的反证（命中/放行/豁免/接线）
python3 scripts/secret_scan.py --root .
bash scripts/install-hooks.sh          # 安装 pre-commit 跳板：落点预判 → fmt → 密钥 → clippy → git 规范 → 磁盘落点 → 去重 → 存在性声明 → TMP 残留
bash scripts/install-hooks.sh --check  # 「装了但没门」的复查：跳板能否接到当前 checkout 的判定文件

# 供应链门（已接入 CI，可本地复跑）：
cargo deny check
git log -1 --format='%an <%ae>'
git remote -v
```

## 3. 与 `bfxh/trit` 的分工（避免重复建设）

`bfxh/trit` 已经有可复用的成套门，直接搬口径，不要重新发明：

- `scripts/secret_scan.py`、`scripts/ai_vendor_scan.py`（身份/密钥）
- `scripts/repo_admission.py` + `docs/ADMISSION.md`（什么能进版本库）
- `scripts/hazard_gate.py`（unsafe / Relaxed / 裸分配）
- `docs/COLLAB.md §10`（多接手方防丢失：阶段完成即 push、不留 stash、删目录前归档）

## 4. 两个宿主的区分（别改错仓库）

- `bfxh/trit-agent-kernel` 的 `crates/trit-host`：无头宿主（模型/工具循环、效果台账、JSONL、检查点）。
- `bfxh/trit-mc`：Minecraft 角色托管（零依赖纯 std，守护进程 + 游戏窗口控制）。

两者**不是同一个项目**；搜索/替换时先确认仓库根。

## 5. 前端交接包

- 自包含任务包：[docs/AGENT-TASKS/A-FRONTEND-HANDOFF.md](docs/AGENT-TASKS/A-FRONTEND-HANDOFF.md)
- 契约正文：[docs/FRONTEND-CONTRACT.md](docs/FRONTEND-CONTRACT.md)
- golden fixtures：[docs/fixtures/frontend/](docs/fixtures/frontend/)
- 可执行入口：`cargo run -q -p trit-host --example frontend_gate -- --matrix`
- 验收：`cargo test -p trit-host --test frontend_contract --test frontend_scale`
