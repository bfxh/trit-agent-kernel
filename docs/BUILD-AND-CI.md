# 本地门与 CI 门对照

状态：现行。目标不是“本地跑过就算”，也不是“CI 绿就合并”；两边必须跑同一组门，
差异只允许出现在“CI 有额外平台 / 压力覆盖”这一侧。环境排查见
[BUILD-ISSUES.md](../BUILD-ISSUES.md)。

## 1. 工具链

- MSRV：`Cargo.toml` 的 `workspace.package.rust-version = "1.101"`。
- 本地默认：根 `rust-toolchain.toml` 的 `channel = "1.101.0"`，带 `rustfmt` / `clippy`。
- CI：`.github/workflows/ci.yml` 用 `dtolnay/rust-toolchain`（pin 快照）装 `RUST_CHANNEL = "1.101.0"`。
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
| `cargo deny check` | `supply-chain`（ubuntu） | 供应链门：已知漏洞 / yanked / 许可白名单 / 来源（见 `deny.toml`） |
| `python3 scripts/language_policy_scan.py --root . --check` | `ci.yml`（**仅 Linux**，跑的是 `--check --compare-ref origin/main`） | 产物语言策略门：文档硬门 + 代码注释/字符串棘轮；`--compare-ref` 再加基线只能收紧与逐文件棘轮，两条都可被 [LANGUAGE-POLICY.md](LANGUAGE-POLICY.md) §6.2 的豁免台账接住（本地这条 `--check` 不带 `--compare-ref`，所以台账不生效） |
| `python3 scripts/cfg_flip_check.py --root . --check` | `cfg-flip`（ubuntu，**必需检查**） | cfg 覆盖判据 + 合成平台双编译（见 [PLATFORM-SUPPORT.md](PLATFORM-SUPPORT.md) §4）；两遍整工作区 `cargo check` 单独一条腿。2026-12-08 去掉容忍、红就拦合并，且日志里读不到判决行也判红 |
| `python3 scripts/git_policy_scan.py --root . --check` | `git-policy-check.yml` → `git 规范门` | 分支命名 / 提交信息 / 被跟踪产物 / 主干合入形态（见 [GIT-POLICY.md](GIT-POLICY.md) §二） |
| `python3 scripts/disk_policy_scan.py --root . --check` | `test`（Linux，**只观测**：跑 `--json` 打印报告、不判定） | 磁盘落点门：环境变量 / 仓库声明 / 已存在产物 / 未登记的同级散落负载（见 [DISK-POLICY.md](DISK-POLICY.md)）；本机口径依赖多卷与同级散落负载，runner 上没有这些，所以先只攒读数 |
| `python3 scripts/dedupe_scan.py --root . --check` | `test`（Linux） | 重复实现门：同一逻辑的第二处实现（见 [DEDUPE-POLICY.md](DEDUPE-POLICY.md)）；纯 Python 整仓扫描，不编译 |
| `python3 scripts/tmp_residue_scan.py --check` | `test`（三平台，紧跟 `cargo test`） | TMP 残留门：本次运行期间新建、结束时仍在的 `trit*` 条目数不得超过策略上限（棘轮，见 [TMP-POLICY.md](TMP-POLICY.md)） |
| `python3 scripts/claim_scan.py --root . --check` | `test`（Linux，带 `--inventory docs/agent-inventory.ci.json`） | 存在性声明门：文档里的「有 / 支持 / 已经」要能指到物件（见 [CLAIM-POLICY.md](CLAIM-POLICY.md)）；runner 上只有本次 checkout，跨仓检索留在本机，所以给一份只含本仓的清单 |
| `python3 scripts/hook_chain_mutants.py run` | 未进 CI | 钩子链防线的变异复算：把「装了但没门」的每条失效形状写进工作树，`installed_hooks_reach_the_gate_of_each_worktree` 必须判红；台账 `list`（含登记为等价的盲区），中断后 `status` / `revert` 续还原 |
| `cargo test --release --locked -p trit-host --lib -- appcontainer::tests::captured_run peer_link::tests::approved_control` 后 `python3 scripts/release_sandbox_gate.py --log <日志> --expect 6` | `release-sandbox`（windows，**必需检查**） | release 档沙箱门：debug 档看不见的那类红（[BUILD-ISSUES.md](../BUILD-ISSUES.md) §7）；读不到结论行、有一族一例都没跑到、通过数不足都判红。2026-12-08 去掉容忍、红就拦合并 |
| `python3 scripts/release_sandbox_gate.py --self-test` | `release-sandbox`（windows） | 门自身的反证：缺结论行、缺 running 行、把失败当通过、过滤串写错、全绿但族为空、通过数不足 —— 逐条判红 |
| `python3 scripts/release_sandbox_gate_mutants.py run` | 未进 CI | release 沙箱门的变异复算：把「空转也绿」的每种形状写进脚本再还原，必须全被杀；复查工具，不接成合并门禁 |

本地一键：`bash scripts/install-hooks.sh` 安装 pre-commit（落点预判 → fmt → 密钥 → clippy
→ git 规范 → 磁盘落点 → 去重 → 存在性声明 → TMP 残留）；`bash scripts/pre-commit.sh --with-tests`
追加整工作区测试。钩子只是把同一组命令提前到提交前，不替代 CI。

第 0 步「落点预判」只决定本机跑不跑 clippy 与测试：`CARGO_TARGET_DIR` 已设置且落点不合格时，
这两步跳过并打印原因（不静默），避免「为了跑钩子先把几个 GB 写进禁区」。CI 上没有这一步，
`test` job 仍会跑满；跳过不是放行。

`install-hooks.sh` 问 git 要 `--absolute-git-dir` 与 `--git-common-dir`，两处都装（worktree 下
`.git` 是文件，写死 `.git/hooks` 会把钩子装到谁也读不到的地方；而 linked worktree 的 git-dir 在
`.git/worktrees/<name>`，只装一处会让另一侧没有钩子）。装的是 `scripts/pre-commit-entry.sh`
**跳板**，不是判定本体的副本——副本会把门冻在安装那一天：2026-12-07 实测主工作树那份副本里没有
TMP 残留门，之后新加的步骤在这台机器上一次都没跑过，而"已安装"的读数看着一切正常。
同一天又现场复现一次：在主工作树（还是旧脚本）跑一遍 `install-hooks.sh`，公共 `.git/hooks/pre-commit`
立刻被换成不含第 8 步的副本，而它打印的仍然是「已安装 pre-commit」。跳板没有这个失效面：
它在提交时才去执行当前 checkout 的 `scripts/pre-commit.sh`，所以门跟着分支走。

本机 `core.hooksPath` 指向 `~/.githooks`（全局护栏），git 不会看仓库钩子目录；护栏跑完身份检查后
串联仓库那份跳板。**两处都可能断**（实测两个独立成因）：护栏只看 `--git-dir`，在 linked worktree 里
找不到装在公共 `.git/hooks` 的那份；安装脚本又曾以「目录必须在工作树内」拒掉 worktree。
所以判定不靠读护栏写了什么，而是带 `TRIT_HOOK_PROBE=1` 真跑一遍护栏，看它是否打印
`pre-commit 入口：<本工作树>/scripts/pre-commit.sh`。装完与平时刻都可以复查：

```bash
bash scripts/install-hooks.sh --check   # 不写任何东西；「装了但没门」直接判红退出
```

没装钩子的机器上这条链一次都不会跑，主干口径靠 `git 规范门` 这个服务端必需检查兜。

## 3. 本地环境注意

- 本机 `RUSTC_WRAPPER=sccache` 服务死掉时，cargo 会在探测 `rustc -vV` 阶段失败；
  先 `RUSTC_WRAPPER=` 复跑，仍失败才算代码问题。CI 没有本机 sccache。
- 本地没跑 cross-check 时，至少跑 `cargo check --workspace --all-targets`；
  LoongArch 的 `trit-host` 仍受 TLS 依赖限制，不在编译门内。
- 国产系统的运行时验证不在 CI 覆盖内，见 [PLATFORM-SUPPORT.md](PLATFORM-SUPPORT.md)。
- 表里标「未进 CI」的只剩**变异复算**那几行：它们故意往工作树里写变异再还原，和并行的构建/提交抢
  同一份文件，而且考的是**测试判不判得住**，不是产物合不合格——所以是复查工具，不接成合并门禁。
- 磁盘落点门**故意不接成门**：本机口径依赖多卷与同级散落负载（`sibling:*`），runner 上没有这些，
  判出来的「落点不合格」与本机无关。CI 上只跑一条观测步（`--json` 打印报告、不判定）攒读数；
  真要接成门得先给 runner 一份盘图，那是改判定口径，不是加一步。
- cfg 双编译门接进了 `cfg-flip` 腿，2026-12-08 由观测位升为**必需检查**：它要两遍整工作区
  `cargo check`，runner 上量到 5 轮全绿（读数与口径见 [BUILD-ISSUES.md](../BUILD-ISSUES.md) §12）
  之后才去掉判定步的 `continue-on-error`。
  语言门此前也标在「未进 CI」，但 `ci.yml` 一直在 Linux 上跑它的 `--check --compare-ref origin/main`
  变体，这行是按实际落点改的（不是新接进门禁）。

## 4. 不允许的绕法

- 不用 `#[ignore]`、重试、调大超时掩盖失败；失败要么修，要么在
  [BUILD-ISSUES.md](../BUILD-ISSUES.md) 记成带复现命令的环境问题（这份台账一度只剩引用、没人能交账：
  这条规矩写了却没人能交账，2026-12-08 补上）。
- 不为“让 PR 绿”把门改成只对主分支生效，或跳过 `--all-targets` / `-D warnings`。
- 不把“CI 绿”当成合并充分条件：公开 API、安全边界、许可变更仍按
  [MERGE-POLICY.md](MERGE-POLICY.md) 的矩阵审批。

## 5. main 的必需状态检查

台账（`.github/required-checks.txt`）列 11 条，**远端生效的也是这 11 条**——`git 规范门` 已于
2026-12-06 写进 ruleset，`release sandbox gate (windows-latest)` 与 `cfg 双编译门 (ubuntu-latest)`
于 2026-12-08 补上；它们不再只是「服务端跑、事后判红」，而是拦住合并按钮的必需检查。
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
- `git 规范门`（`git-policy-check.yml`）← 2026-12-06 补上（当时台账与远端 9/9 对齐）
- `release sandbox gate (windows-latest)`（`ci.yml` → `jobs.release-sandbox`）← 2026-12-08 由观测位
  升为必需检查（runner 读数与升门口径见 [BUILD-ISSUES.md](../BUILD-ISSUES.md) §9）。
- `cfg 双编译门 (ubuntu-latest)`（`ci.yml` → `jobs.cfg-flip`）← 2026-12-08 由观测位升为必需检查：
  5 轮 runner 读数全绿、判决行逐字 `cfg 双编译门：绿`（1 分 05 秒～1 分 30 秒），去掉了 `continue-on-error`，
  并补了「日志里读不到判决行就判红」——观测位那阵 job 显示 success 只说明容忍生效，不说明门判了什么。
  台账 11 条，与远端逐条对齐（11/11）。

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

## 6. CI 自己出 bug：一次推送跑两遍；macOS 必需检查被取消（A 类已判、B 类收窄，见 6.1）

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
`cancellation_type` 是 `null`、取消的 job 取日志回 404。所以本节只钉两件事：双触发该去重，以及**遇到 cancelled 的必需检查怎么处置**：`gh run rerun <id> --failed`
重跑那一个 job——`b84864f` / `b39125b` 的 attempt 2 因此转绿、`mergeStateStatus` 回到 CLEAN。
不加 `--failed` 会把整份 7-job 矩阵重跑一遍（这笔账见本节末尾）。
**「去重与 cancelled 无关」这句在 6.1 被修正**：去重消不掉取消本身，但能消掉把取消变成合并阻塞的放大器。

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
更准的是 `gh run rerun <id> --job <job_id>`：直接点名那一个 job，不依赖「cancelled 算不算 failed」
这层判定（`47907129773` 的 job `146934766052` 就是这么重跑的，attempt 2 的新 job id 是 `146947496782`）。

### 6.1 两类取消分开量：并发替换已判，排队被撤收窄（2026-12-08）

近 60 个 run 里被取消的 macOS job 一共 5 个，按「取消时刻前后 90 秒内，有没有同 ref 的新 run 进同一个
concurrency 组」切成两类（`started_at` 的口径见下面第 3 条）：

| run | 事件 | 分支 | started_at → 取消 | 时长 | runner_id | 已执行 step | 判成 |
|---|---|---|---|---|---|---|---|
| `47905539911` | push | fix/appcontainer-… | 19:56:46 → 20:04:45 | 7.98 分 | 0 | 0 / 0 | A：新 push run `47907117406` 于 20:04:45 创建（同 ref）|
| `47905551335` | pull_request | fix/appcontainer-… | 19:56:53 → 20:05:09 | 8.27 分 | 1000211353 | 14 / 14 | A：新 PR run `47907129773` 于 20:04:48 创建（同 ref）；**这个是真在跑中被撤** |
| `47907129773` | pull_request | fix/appcontainer-… | 20:05:10 → 20:20:11 | 15.02 分 | 0 | 0 / 0 | B：±90 秒内无新 run；窗口内另有 2 个 macOS job，最后一个 20:14:53 结束后又空等 5 分 18 秒 |
| `47896002364` | pull_request | fix/ci-duplicate-trigger | 18:53:49 → 19:08:50 | 15.02 分 | 0 | 0 / 0 | B：±90 秒内无新 run；**窗口内本仓没有任何别的 macOS job 在跑** |
| `47875056256` | pull_request | feat/language-exemption-ledger | 17:08:21 → 17:24:50 | 16.48 分 | 0 | 0 / 0 | B：±90 秒内无新 run；窗口内另有 3 个 macOS job，最后一个 17:18:21 结束后又空等 6 分 29 秒 |

- **A 类（2/5）是并发组 `cancel-in-progress` 的正常行为**：同一 ref 来了更新的提交，旧 run 的 job 被撤。
  不是缺陷，只是双触发让它一次撤两份。两行形态还不一样：`47905539911` 是排队中就被撤（`runner_id=0`、
  0 个 step），`47905551335` 是**已经拿到 runner、14 个 step 全部执行过**才被撤——所以「0 个 step」
  不是 A/B 的判据，判据只有「同 ref 有没有新 run」这一条。
- **B 类（3/5）本仓解释不了**：三行都是 `runner_id=0`、0 个 step（一次都没被调度）；取消时刻 ±90 秒内
  没有同 ref 的新 run（排除并发组）；其中一个窗口里本仓**零**个 macOS job 在跑（排除「本仓槽位被占」），
  另两个窗口里槽位在取消前 5～6.5 分钟就空了（也不是在等槽位）。仍分不出来的只剩「macOS 池供给 / 账户级
  配额」——`cancellation_type` 为 `null`、被取消的 job 取日志回 404，API 到此为止。两次恰好 15.02 分钟、
  第三次 16.48 分钟，说明不是固定阈值，只能写成「排队约 15 分钟后被撤」这一读数，不许升级成机制。
- **`started_at` 的口径要写清，否则复算会算错时长**：没拿到 runner 的 job（`runner_id=0`），
  GitHub 仍把 `started_at` 填成**入队时刻**；拿到 runner 的才是真开跑时刻。所以「排队时长」只对
  `runner_id=0` 的行成立，对 `47905551335` 那行算出来的是「跑了多久」。
- **去重与 cancelled 的关系改口**：去重消不掉 B 类取消，但双触发让**同一个 sha 上同名 check 有两份**，
  任何一份被判 cancelled 就盖掉另一份的 SUCCESS。实测 #148 的 `aabd196`：push 份（`47907117406`）macOS =
  SUCCESS、PR 份（`47907129773`）= CANCELLED，rollup 读成 CANCELLED、`mergeStateStatus` 停在 UNSTABLE，
  而同 sha 的代码在 macOS 上其实是绿的。#149 之后每个 sha 只剩一份 check run，这种「被自己的副本盖掉」
  不再发生——这是去重除省钱之外的第二个理由。

复算（两类都靠这两条）：

```bash
# ① 近 60 个 run 里被取消的 macOS job：入队/开跑时刻、取消时刻、时长、有没有拿到 runner、跑过几个 step
gh run list --repo bfxh/trit-agent-kernel --limit 60 --json databaseId --jq '.[].databaseId' |
while read -r id; do
  gh api "repos/bfxh/trit-agent-kernel/actions/runs/$id/jobs" --jq '
    .jobs[] | select(.conclusion=="cancelled" and (.name|test("macos")))
    | "run=\(.run_id) started=\(.started_at) 取消=\(.completed_at) 时长=\((((.completed_at|fromdateiso8601)-(.started_at|fromdateiso8601))/60)|floor)分 runner=\(.runner_id) 已执行step=\([.steps[]|select(.conclusion!=null)]|length)/\(.steps|length)"'
done

# ② 取消时刻 ±90 秒内创建的 run（A 类会看到同 ref 的新 run，B 类看不到）
gh api "repos/bfxh/trit-agent-kernel/actions/runs?per_page=100" \
  --jq '.workflow_runs[] | "\(.id) \(.event) \(.head_branch) \(.created_at)"'
```

「窗口内本仓还有没有别的 macOS job 在跑」按 ① 的输出逐窗口对：取该窗口 [入队 − 30 分钟, 取消] 内创建的
run 的 macOS job，看 `started_at` / `completed_at` 与窗口是否重叠。

注意 ① 现在只会打印 4 行：写完这张表之后 `47907129773` 那个被取消的 job 已用 `gh run rerun --job`
重跑，attempt 2 的新 job（`146947496782`）顶掉了原来那条 `cancelled` 记录，所以它不再出现在
`conclusion=="cancelled"` 里；它的原始读数就是表里那一行。
