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
| `python3 scripts/secret_scan.py --root .` | `test`（Linux 分片） | 高置信度密钥前缀（私钥、GitHub/AWS/Slack/Google/OpenAI、智谱 bigmodel 的 `<32hex>.<base62>` 形状） |
| `python3 scripts/secret_scan.py --self-test` | `test`（Linux 分片） | 密钥门自己的反证：合成夹具的命中/放行/豁免/接线逐条判定，规则被改坏当场判红 |
| `cargo clippy --workspace --all-targets -- -D warnings` | `test`（三平台） | lint |
| `cargo test --workspace --no-fail-fast` | `test`（三平台） | 单测 + 集成；一个二进制失败不影响其它二进制的结论 |
| `cargo check --workspace --all-targets --target aarch64-unknown-linux-gnu` | `cross-check` | ARM64 整工作区编译 |
| `cargo check --workspace --exclude trit-host --exclude trit-subagent --all-targets --target loongarch64-unknown-linux-gnu` | `cross-check` | LoongArch 核心 crates 编译 |
| `cargo test --locked -p trit-orch --test recovery --test durable --test trace_replay -- --test-threads=1` | `stress` | 崩溃点回放 |
| `cargo test --locked -p trit-orch --test tick --test coordination --test claim_gate_parity --test budgets -- --test-threads=1`（再跑一次默认并行度） | `stress` | 并发 / 预算不变量 |
| `cargo test --locked -p trit-host --test supervisor_cli -- --test-threads=1`（重复 5 轮） | `stress` | supervisor / MCP 握手竞态 |
| `cargo-verus verify`（在 `bfxh/trit` 验证锚点内替换本仓 `trit-core`） | `verified-core` | K3 形式验证 |
| `python3 scripts/language_policy_scan.py --root . --check` | 未进 CI | 产物语言策略门：文档硬门 + 代码注释/字符串棘轮（见 [LANGUAGE-POLICY.md](LANGUAGE-POLICY.md) §6.1） |
| `python3 scripts/cfg_flip_check.py --root . --check` | 未进 CI | cfg 覆盖判据 + 合成平台双编译（见 [PLATFORM-SUPPORT.md](PLATFORM-SUPPORT.md) §4） |
| `python3 scripts/git_policy_scan.py --root . --check` | `git-policy-check.yml` → `git 规范门` | 分支命名 / 提交信息 / 被跟踪产物 / 主干合入形态（见 [GIT-POLICY.md](GIT-POLICY.md) §二） |
| `python3 scripts/disk_policy_scan.py --root . --check` | 未进 CI | 磁盘落点门：环境变量 / 仓库声明 / 已存在产物 / 未登记的同级散落负载（见 [DISK-POLICY.md](DISK-POLICY.md)） |
| `python3 scripts/dedupe_scan.py --root . --check` | 未进 CI | 重复实现门：同一逻辑的第二处实现（见 [DEDUPE-POLICY.md](DEDUPE-POLICY.md)） |
| `python3 scripts/claim_scan.py --root . --check` | 未进 CI | 存在性声明门：文档里的「有 / 支持 / 已经」要能指到物件（见 [CLAIM-POLICY.md](CLAIM-POLICY.md)） |

本地一键：`bash scripts/install-hooks.sh` 安装 pre-commit（落点预判 → fmt → 密钥 → clippy
→ git 规范 → 磁盘落点 → 去重 → 存在性声明）；`bash scripts/pre-commit.sh --with-tests`
追加整工作区测试。钩子只是把同一组命令提前到提交前，不替代 CI。

第 0 步「落点预判」只决定本机跑不跑 clippy 与测试：`CARGO_TARGET_DIR` 已设置且落点不合格时，
这两步跳过并打印原因（不静默），避免「为了跑钩子先把几个 GB 写进禁区」。CI 上没有这一步，
`test` job 仍会跑满；跳过不是放行。

`install-hooks.sh` 用 `git rev-parse --git-path hooks` 取钩子目录（worktree 下 `.git` 是文件，
写死 `.git/hooks` 会把钩子装到谁也读不到的地方），装完核对全局护栏是否串联本仓钩子，
串不上就打印「等于没装」——「装了但没门」比没装更危险。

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
- 表中标「未进 CI」的 5 行是**只在本地跑**的门：接进 CI 会给 `test` job 加两遍整工作区编译 /
  一次全仓扫描，或者把本机盘图搬到 runner 上（runner 的磁盘拓扑和本机无关，判出来的落点
  不是本机口径），属于改动 CI 成本，需要单独决定后再加；在那之前它们不构成合并门禁。

## 4. 不允许的绕法

- 不用 `#[ignore]`、重试、调大超时掩盖失败；失败要么修，要么在 `BUILD-ISSUES.md` 记成
  带复现的环境问题。
- 不为“让 PR 绿”把门改成只对主分支生效，或跳过 `--all-targets` / `-D warnings`。
- 不把“CI 绿”当成合并充分条件：公开 API、安全边界、许可变更仍按
  [MERGE-POLICY.md](MERGE-POLICY.md) 的矩阵审批。

## 5. main 的必需状态检查

台账（`.github/required-checks.txt`）列 9 条，**远端生效的也是这 9 条**——`git 规范门` 已于
2026-12-06 写进 ruleset，它不再只是「服务端跑、事后判红」，而是拦住合并按钮的必需检查。
这句话不许凭记忆写，改之前先复算：

```bash
gh api repos/bfxh/trit-agent-kernel/rulesets/28253801 \
  --jq '.rules[] | select(.type=="required_status_checks") | .parameters.required_status_checks | length'
```

- `test (ubuntu-latest, stable)` / `test (windows-latest, stable)` / `test (macos-latest, stable)`
- `cross-check (aarch64-unknown-linux-gnu)` / `cross-check (loongarch64-unknown-linux-gnu)`
- `runtime + chaos invariants (repeat)`
- `bench compile gate`
- `embedded trit-core K3 specs`（`verified-core`）
- `git 规范门`（`git-policy-check.yml`）← 2026-12-06 补上，台账与远端逐条对齐（9/9）

ruleset 的 `name` 是 `101`，数字 id 是 `28253801`——REST 路径只吃 id，拿 `101` 请求会 404。
404 在这里有三种成因，要分开验，别一律当成「没权限」：① id 错（`GET /rulesets` 列表核对）；
② 令牌缺 `Administration: Read and write`（`gh api repos/<仓库> --jq .permissions.admin` 读出
`false`）；③ **方法用错**——本机实测在 `permissions.admin` 已为 `true` 的 fine-grained 令牌下
`PATCH /rulesets/{id}` 仍回 404，同一份载荷换成 `PUT` 立刻成功。写不进去先换方法再查权限。

同时启用 `strict_required_status_checks_policy`：PR 分支必须与 `main` 同步（up-to-date）
才能合并，避免“绿在旧 base 上”。

`allowed_merge_methods` 现在是 `["merge"]`：squash 与 rebase 按钮已从 UI 消失，主干合入形态
由 ruleset 拦住而不只是事后判红（口径见 [GIT-POLICY.md](GIT-POLICY.md) §二）。载荷
`E:/tmp/ruleset-101-new.json`；改前快照 `E:/tmp/ruleset-101-backup-20261206223002.json`
（8 条必需检查 + `["merge","squash","rebase"]`）。临时目录会被清，要回滚就现取一份再改：

```bash
# 重放到期望值
gh api -X PUT repos/bfxh/trit-agent-kernel/rulesets/28253801 --input /e/tmp/ruleset-101-new.json
# 回滚：先 GET 现网，剥掉只读字段（id/node_id/created_at/updated_at/_links/source*）再改回旧值 PUT
```

- 合并前用 `gh pr checks <n>` 确认全部 pass；`gh pr merge --auto` 现在会真正等待这些检查。
- 不要用管理员权限、`--admin` 或直接 push 绕过；绕过一次就等于门不存在。
- 检查名是稳定契约：改 workflow 的 job 名必须同步更新 ruleset，否则 PR 会一直 BLOCKED。

## 6. CI 自己出 bug：一次推送跑两遍；macOS 必需检查被取消（成因未定）

判据不是「感觉 CI 变慢了」，是同一个 sha 上有两份 CI。复算：

```bash
gh run list --workflow CI --limit 60 --json headSha,event \
  --jq 'group_by(.headSha) | map({sha: .[0].headSha[0:7], n: length}) | group_by(.n)
        | map("每个 sha \(.[0].n) 份 → \(length) 个 sha") | .[]'
```

2026-12-07 读数：`count_per_sha=2 → 27 个 sha`、`count_per_sha=1 → 6 个 sha`。成对的两份一份
是 `push`、一份是 `pull_request`——`ci.yml` 写的是裸 `on: push:`，PR 分支推一次同时命中两个
触发器。一份 CI 的 7 个 job 实测约 27 runner 分钟（`bench compile gate` 3.0 / `test (macos)` 8.5 /
`test (windows)` 6.8 / `test (ubuntu)` 6.2 / 其余 2.7），双触发就是白烧掉一倍。

白烧分钟还能忍，但同一批读数里另有一条会卡住合并按钮：run `47881849154`（push，sha `b84864f`）
的 `test (macos-latest, stable)` 17:41:46 进队列、17:59:12 判 `cancelled`、`steps: []`（一个 step
都没执行过）；同一 sha 上 run `47881863254`（pull_request）的同名 job 17:51:20 开跑、17:59:50 绿。
两份 check run 同名同 sha，后上报的是那份 cancelled，于是 rollup 里 `test (macos-latest, stable)`
= CANCELLED；它在 `.github/required-checks.txt` 第 8 行是必需检查 ⇒ `mergeStateStatus` 停在
`UNSTABLE`（#145 / #146 / #148 都中过）。

**本节第一版把这条 cancelled 归因给「两份 run 抢 macOS 队列」，这个因果已撤回**，反证是
`fix/ci-duplicate-trigger` 这条分支自己：它的 `c94afc9` 只有一份 CI run（10 项检查来自 4 个 run，
去重确实生效），它的 macOS job 仍 18:53:49 进队列、19:08:50 判 cancelled。已排除的还有 `concurrency` 组
（push 与 pull_request 的 `github.ref` 不同组，本不该互删）。**取消是谁下的，仍未钉死**——
三条候选（macOS 池抢占、账户级 macOS 并发上限、runner 掉线）都只靠 API 读数分不出来，
`cancellation_type` 是 `null`、取消的 job 取日志回 404。所以本节只钉两件事：双触发该去重（省钱，
与 cancelled 无关），以及**遇到 cancelled 的必需检查怎么处置**：`gh run rerun <id> --failed`
重跑那一个 job——`b84864f` / `b39125b` 的 attempt 2 因此转绿、`mergeStateStatus` 回到 CLEAN。
不加 `--failed` 会把整份 7-job 矩阵重跑一遍（这笔账见本节末尾）。

修法：`ci.yml`、`git-policy-check.yml`、`identity-check.yml` 的 `push:` 都加 `branches: [main]`
（`verified-core.yml` 本来就是这个写法）。主干直推照旧有门，PR 分支只留 `pull_request` 那份。
副作用要说清：**没有 PR 的分支推送不再跑 CI**——这类分支本来就既不挡合并也没人看，要它就让 `gh run workflow CI --ref <分支>` 手动起。
接线由 `cargo test -p trit-host --test agent_policy -- workflows_do_not_trigger_twice_for_one_push` 钉住：
它扫 `.github/workflows/*.yml`，凡是同时写了 `push` 与 `pull_request` 的都必须给 `push` 带过滤器，
读不出 `on:` 块的算不合规而不是合规；扫到的 workflow 少于 4 份、认出的双触发少于 3 份都判红——
不然「全都合规」可能只是扫了个空。解析器自身也要回读钉住：`ci.yml` / `git-policy-check.yml` /
`verified-core.yml` 的 `push` 必须读成「带过滤器」，裸写的 `pull_request` 必须读成「没过滤器」。
**第一轮只钉了 ci.yml，漏了一个方向**：ci.yml 的 `pull_request` 是 `on:` 块最后一项，读不到
「下一行缩进」，把阈值从 `> 2` 写成 `>= 2`（裸写一律放行）照样绿。`verified-core.yml` 的
`pull_request` 写在 `push` 之前、后面紧跟兄弟键，才抓得住这一类。补上之后 2026-12-08 复算：
四条缩进变异（`>= 2`、`> 4`、`== 2`、`>= 9`）全部当场判红，把 `ci.yml` 的过滤器删掉这条真实
回归也判红。写成 `push: { branches: [main] }` 的行内流式会读成「没过滤器」⇒ 判红，这是故意的
fail-closed：四份 workflow 都是块式，为一种不存在的写法加分支只会留下杀不掉的等价变异。

另记一条本机命令口径的账：`gh run rerun <id>` **默认重跑全部 job**，只补那个被取消的要点名
`--failed`。2026-12-08 这次就是漏了 `--failed`，在 `b84864f` / `fe5a693` / `b39125b` 三个 sha 上
各重跑了一整份 7-job 矩阵（≈81 runner 分钟），证据是重跑后 7 个 job 的 `started_at` 全部翻新。
