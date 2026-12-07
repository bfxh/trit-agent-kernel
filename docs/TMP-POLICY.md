# TMP 残留策略

一句话：**一次测试或基准运行，结束时临时目录里不该留下任何 `trit*` 条目**。
判定在 `scripts/tmp_residue_scan.py`，机器契约在 `docs/agent-tmp-policy.json`。

## 1. 为什么单独开这条门

2026-12-07 实测本机临时目录（`E:/tmp`）里堆着 **20837 个 `trit*` 条目**：14748 个目录 +
6089 个文件，其中 **7373 个已超过 7 天**。清一次当天就回涨——因为不是"没人记得清"，
而是三类静默失败叠在一起，每一类单独看都不像 bug：

| 成因 | 表现 | 处置 |
| --- | --- | --- |
| 夹具自己 `create_dir` + 只在入口删同名旧目录 | 跑一次涨一批，名字带纳秒所以永远撞不上旧目录 | 换成 `trit_test_support::TempDir` |
| `TempDir::Drop` 写的是 `let _ = fs::remove_dir_all(...)` | 守卫删失败一声不吭，"我用了 RAII" 与 "确实没删掉" 同时成立 | Drop 失败改为点名打印（含 os error） || `tools.rs` 的进程级 `Dir` 句柄缓存 | Windows 上工作区根被打开的句柄钉住，`remove_dir_all` 报 **os error 32** | 缓存改为只记忆 canonical 路径，不留句柄 |
| 夹具把守卫和持句柄的对象放回同一个元组 / `let` 解构 | 局部变量析构顺序不可依赖，守卫先跑就撞上 os error 32，用例照样全绿 | 用 struct 字段声明序钉住释放顺序 |

打印只是**给人看的线索，不是判定依据**：`cargo test` 会捕获每个用例的输出，只在用例失败时才回显，
所以"全绿的一轮里一条 `未回收` 都没看见"不代表守卫都删成功了（实测 2026-12-07 整仓 debug 一轮
残留 193 条、`未回收` 打印 0 条，就是被捕获吞掉的）。要看打印得加 `-- --nocapture`；
要判红看门——`scripts/tmp_residue_scan.py` 数的是目录里的实际条目，与打印无关。

但"与打印无关"不等于打印可以丢字：GitHub 的 windows runner 上 Python 的 stdout 默认 cp1252，
门里 `say()` 的降级会把整行中文换成 `?????`（实测 PR #143 的 job `146474155799`：
`????? trit* ???152 ??????? 155 ???? 200?`）——数字侥幸还在，族名和修法整段没了，那种红查无可查。
现在 `main()` 起手把 stdout/stderr 重配成 UTF-8，`--self-test` 里有一条接线用例另起子进程逼这个
默认编码（删掉重配它就红：`FAIL [接线] cp1252 下中文打印丢了字`）。修完后同一个 Windows job
（`146506700854`）打的是 `临时目录：C:\Users\RUNNER~1\AppData\Local\Temp`，族名与修法两行都在。

第三条是主力：`session-tool-turn-*` 一族就占了 **1193 个**，而那些夹具**本来就用着
`TempDir`**——守卫在，删除被句柄挡住了。单跑一次 `--test fleet_runner`（18 个用例全绿）
净增 12 个删不掉的目录，进程退出后又能手动删光，这就是"目录被钉住"而不是"代码忘了删"的证据。
同一族在句柄缓存修掉之后每轮还留 **7 个**，那就是第四条在起作用（见 §5 第 3 项）——
"守卫删失败"和"缓存钉着"都不是全部原因。

句柄缓存还有一个不在测试范畴内的代价：每访问过一个工作区路径就永久占一个内核对象，
且根目录被外部删除重建后，缓存里的句柄指向已删除的树。契约由
`crates/trit-host/tests/workspace_handle.rs` 钉住：`LocalTools` 释放后工作区根必须可删，
并且扫一批工作区（防"改成有界缓存"这种糊弄法）。

## 2. 判定口径

- 只看**本次运行期间新建、且结束时仍存在**的条目。跑前就在的存量不算到这次头上——
  拿空基线在本机判定会一次性报出两万个红，这种门第二天就有人找绕过开关。存量走 `--inventory`。
- 名字里没有 `trit` 标记的条目不管：那是别的程序和系统自身的临时文件，不是本仓的账。
- 判红看**总量**：所有未豁免族的全额 + 已豁免族超出 `max` 的部分，合起来超过
  `budget.max_new_entries` 才拦。族名没登记不等于放行，而是全额进账。
- 族名登记在 `known_leaks` 里只免到 `max` 个；`max` 只能调小，调大要在 `reason` 里写明
  原因与迁走时间。
- 临时目录取不到、策略文件读不出、快照写不进去 ⇒ 一律判红。判定依据自身失效时，
  敞开比误报危险。

族名归一是纯字面规则（连续 12 位以上十六进制 → `ID`，其余连续数字 → `N`），可复算：
`trit-host-fleet-runner-ws-39116-8-1796623128428746200` → `trit-host-fleet-runner-ws-N-N-ID`。
宁可归粗（不同夹具并进一族、配额合算），也不要细到每次运行都是新族——那样配额永远命中不了。

## 3. 怎么跑

```bash
# 本地：包住一条命令，只算这段时间新建的（用 debug 档；`--release` 曾有 6 例沙箱红，见 BUILD-ISSUES.md §1）
python3 scripts/tmp_residue_scan.py -- cargo test -p trit-host --test fleet_runner

# 两段式（pre-commit 用的就是这个，好把 clippy 等其它步骤的账也一并看着）
python3 scripts/tmp_residue_scan.py --snapshot-out /tmp/snap.json
<跑测试>
python3 scripts/tmp_residue_scan.py --check --baseline /tmp/snap.json

# CI：全新 runner，基线天然为空
python3 scripts/tmp_residue_scan.py --check

# 看存量（不判红），以及把当前发现打成策略片段
python3 scripts/tmp_residue_scan.py --inventory
python3 scripts/tmp_residue_scan.py --emit-policy
```

CI 里这条**跟在 `cargo test` 之后**，而不是包成 `-- cargo test`：测试自己失败时更该看残留，
而且 `--no-fail-fast` 的全部结论不该被门的退出码盖掉。

## 4. 红了怎么修

先按族名找造它的夹具，然后把那条路径的来源换成守卫：

```rust
// 反例：只在入口删同名旧目录，退出时不删
fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("trit-...-{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

// 正例：离开作用域就删，删不掉会打印名字和 os error
fn temp_dir(tag: &str) -> trit_test_support::TempDir {
    trit_test_support::TempDir::new(&format!("host-fleet-runner-{tag}")).unwrap()
}
```

需要留现场调试就设 `TRIT_KEEP_TEMP=1`（守卫会放弃删除，也不会因此被判红——那是人主动留的，
不是漏的）。真该长期保留的族，往 `docs/agent-tmp-policy.json` 的 `known_leaks` 里写
`family` / `max` / `reason`，`reason` 要交代为什么允许、什么时候迁走。

如果换守卫之后仍然红，八成就是第 1 节第三条：某个进程级缓存在钉着这个目录。
判别方法是探针——目录**里的子文件与子目录都能删，只有根删不掉**，就是根上挂着句柄。
先别猜，用 `cargo test -p <crate> --lib -- --nocapture <模块名>` 让守卫把名字打出来：有
`临时目录未回收 …（os error 32）`⇒ 确实是"根被钉住"；若这条族已经没有缓存可查，就去数夹具里
守卫和持句柄对象的**释放顺序**——两者放在同一个元组 / `let` 解构里时顺序不可依赖，
改成 struct 字段声明序即可（`crates/trit-host/src/session_tool_turn.rs` 的 `Fixture` 就是这个修法，
实测每轮 7 条 → 0 条）。

## 5. 基线与未迁队列（2026-12-07）

量基线用 **debug 档**（这是口径，不因 release 转绿而改）：`--release` 曾有 6 例沙箱用例红
（判成真红、已在 #148 修掉，见 [BUILD-ISSUES.md](../BUILD-ISSUES.md) §7），
测试自己失败时夹具根本走不到收尾，那批残留不是本门的账。一次量全仓：

```bash
python3 scripts/tmp_residue_scan.py --check --isolate --json -- cargo test --workspace --no-fail-fast
```

三轮读数的来源与逐族归因（标签 = 族名去掉 `trit-` 前缀后的第一段，数字 / `ThreadId` / 长十六进制已归一）：

| 轮次 | counted / families | 该轮失败的用例 | 口径 |
| --- | --- | --- | --- |
| 迁移前（debug，`--isolate`） | 193 / 182 | 4 例 `peer_link::tests::{approved_control_runs_in_the_sandbox_and_returns_output, approved_control_still_cannot_write_outside_the_control_workspace, data_neither_lands_nor_leaves_without_a_notification, paired_peer_completes_handshake_and_transfers_data}`（`peer_link.rs:1762/1998/2261` 上 `os error 10060`）+ 1 例 `trit-test-support`（该用例随后已删，见下面第 3 项） | `cli_support` 仍是手拼路径 + 调用方各自 `let _ = remove_dir_all` |
| 迁移后（debug，`--isolate`） | 162 / 153 | 仅 `trit-test-support` 那 1 例 | `trit-cli-*` 整族（27 条）归零；`peer_link` 那 4 例过了 ⇒ 又少 4 条 |
| `--release` 档（debug 之前试的） | 195 / 184 | 8 条，含 [BUILD-ISSUES.md](../BUILD-ISSUES.md) §7 那 6 例沙箱红（当时未修） | 红用例走不到收尾 ⇒ 基线改在 debug 档重量 |
| 复核轮（析构序修好后，debug，`--isolate`） | **155 / 152** | **无**：整仓 0 例失败 | 与迁移后那轮逐项相同，只有 `session` 15 → 8（第 3 项那 7 条）⇒ 种子取这一轮 |
| `host` 标签族迁进守卫后（2026-12-08，debug，`--isolate`） | **122 / 119** | **无**：195 个测试目标全 `test result: ok` | `trit-host/tests` 的 4 个夹具改用 `TempDir`/`TempFile`；`host` 33 → 0，其余标签逐条不变（见下）|

逐标签（三轮同一算法跑出来的，括号内是与迁移前的差）：


```
迁移前：host 33 · cli 27 · agent 24 · native 15 · session 15 · serve 14 · wire 12 · ledger 11
        tools 10 · remote 9 · trit 8 · peer 4 · .trit 3 · memory 3 · orch 2 · ckpt 1 · fanout 1 · tech 1   = 193
迁移后：host 33 · agent 24 · native 15 · session 15 · serve 14 · wire 12 · ledger 11
        tools 10 · remote 9 · trit 8 · .trit 3 · memory 3 · orch 2 · ckpt 1 · fanout 1 · tech 1           = 162（−cli 27, −peer 4）
host 迁后：agent 24 · native 15 · serve 14 · wire 12 · ledger 11 · tools 10 · remote 9 · session 8 · trit 8
        · .trit 3 · memory 3 · orch 2 · ckpt 1 · fanout 1 · tech 1                                        = 122（−host 33）
```

`host` 那一族 33 条来自 `crates/trit-host/tests` 的 4 个夹具文件，每条都是**独立族、只留 1 个**，
名字形如 `trit-host-{tag}-{pid}-{ThreadId(N)}`（线程号结尾，不是守卫的 `-{pid}-{序号}-{纳秒}` 形状）——
手拼路径 + `let _ = remove_dir_all` 只在用例走到底时才删，断言提前返回、`?` 早退、panic 都留现场。
按 tag 前缀归属：`ckpt-*` 12 条（`checkpoint.rs`）、`git-*` 8 条（`git_checkpoint.rs`）、
其余 12 条（`tools.rs` 的 `temp_workspace`）+ `session-recover` 1 条（`session.rs`）= 33。
迁成守卫后这些族名整批读空（`-p trit-host` 单量：`counted_entries` 153 → 120，`findings` 逐族比对
`gone` 33 / `new` 0 / 计数变化 0 ⇒ 这 33 条是本次唯一的账）。

`10060` 那 4 例**没进构建问题台账**（`BUILD-ISSUES.md` 由 #148 引入，flaky 一档也还没建）：
它们只在整仓并发压力下现形，单跑 `--lib -- peer_link` 复现不了，本轮证据还不够立条目。
release 档同名那 2 例报的是 87 而不是 10060，已判成真红并修掉（同文件 §7）——两件事别混成一条。
但它们能改残留读数，所以写在这儿。

两个标签看着别扭但**是真的**，别去"修标签"：
`trit 8` 是 `trit-trit-search-*`（调用方传的 tag 已经带了
`trit-`，`TempDir::new` 又前缀一次），`` `.trit 3` `` 是产品自己写在 TMP 的隐藏运行时文件
（`.trit-artifact-cache-*.json` / `.trit-artifact-download-*.lock` / `.trit-artifact-parts-*`，即下面第 2 项）。

复算不用另写脚本：报告的 `findings[]` 里就有 `family` 与 `count`，逐项相加即总条目数——

```bash
python3 scripts/tmp_residue_scan.py --check --isolate --json -- cargo test --workspace --no-fail-fast \
  | python3 -c 'import json,sys; r=json.load(sys.stdin); print(r["counted_entries"], r["families"], sum(f["count"] for f in r["findings"]))'
```

**`--isolate` 不是可选的**：同一条命令去掉 `--isolate`（直接量共享 `E:/tmp`）实测 **224 / 216**。
多出来的账能逐条对上：64 个族 / 69 条只在共享轮出现（`trit-bias-*`、`trit-block-idx-*`、
`trit-gguf-*`、`trit-wsp*`、`trit-safetensors-*`、`trit-redteam-*`），而这些名字在
`grep -rl "safetensors\|bias-inline\|wspace-transplant\|redteam" crates --include=*.rs` 里**读空**
⇒ 它们不由本仓任何用例产生，是这台机器上那段时间里别的进程写的（本机同时挂着别的仓的会话）。
邻居是谁不重要，也查不清——重要的是判定只能建立在**独占 TMP** 上，否则账分不清。
同一轮里 `trit-session-tool-turn-*` 整族消失（`session` 标签 15 → 8，正好等于下面第 3 项修掉的 7 条），
所以 **224 = 162 + 69（外来）− 7（本轮修掉）**，账闭合。
快照只区分"跑前 / 跑后"，分不清"谁写的"——在共享 TMP 上判定等于把邻居的账算到自己头上，
门会红得查无可查。CI 上 runner 全新且独占，才可以不带 `--isolate` 直接 `--check`。

三种账要分开看，混在一起就会把门开成"反正修不完，先放行一大片"：

1. **夹具手拼路径**（大头）。队列：`639` 处 `let _ = fs::remove_dir_all` / `107` 个文件、
   `40` 处自建 `fn temp_dir(...)`/`fn temp_file(...)`、`151` 处 `std::env::temp_dir()` 直用
   （2026-12-08 复算。`host` 族那一步把 `698 → 639`、`111 → 107` 个文件、`157 → 151` 处直用；
   自建 helper 的**定义数**没变——迁的是函数体，调用方形状不动）。
   复算：`grep -rc "let _ = \(std::\)\?fs::remove_dir_all" --include=*.rs crates | grep -v ":0$"`。
2. **产品自己写在 TMP 的运行时文件**：`.trit-artifact-cache-*.json`、`.trit-artifact-download-*.lock`、
   `.trit-artifact-parts-*`、`trit-remote-plan-*.json.write.lock`、`trit-ledger-state-*.jsonl.lock`。
   这些跨进程复用是设计意图（下载缓存 / 锁），不是哪个用例忘了删——要修的是 TTL 与落点，属另案。
3. **用了守卫仍留着的**：**已修（2026-12-07）**。`trit-session-tool-turn-*` 一族在去掉句柄缓存之后
   每轮还留 7 个。用 §4 的分辨法跑出一半结论：`cargo test -p trit-host --lib -- --nocapture session_tool_turn`
   打满 7 条 `临时目录未回收 … (os error 32)`、同时 9 个用例全绿 ⇒ 属于"根上挂着句柄"那一类，
   但**不是进程级缓存**——夹具把 `SessionToolTurnRunner`（内部 `LocalTools` 正握着工作区根）和它的
   `TempDir` 一起装进元组返回，两个局部绑定的析构顺序不可依赖，守卫先跑就撞上了自己还没释放的句柄。
   改成 struct `Fixture { runner, root }`（字段按声明序析构，句柄先放、目录后删）后，同一条命令
   0 条打印、9 passed。
   途中判错过的两条候选（本机实测都不成立）：目录里放着只读子文件、子文件被人开着——
   这两种都**挡不住** `std::fs::remove_dir_all`（Windows 上 std 走 POSIX disposition，还会顺手清只读位）。
   `crates/trit-test-support/src/lib.rs` 的 `both_drops_report_instead_of_swallowing` 钉住"失败必须点名"
   这条接线，`crates/trit-host/tests/workspace_handle.rs` 钉住"释放后必须可删"。

## 6. 上限种子、CI 读数与收紧条件（2026-12-07）

`budget.max_new_entries = 159`。它是两步算出来的，第一步的种子保留原样，免得后人以为
155 那批账是估的。

**种子（开闸那天）**：`200 = 155 + 4 + 41`

| 组成 | 数值 | 依据 |
| --- | --- | --- |
| 实测（`--isolate`、debug、整仓 0 失败） | 155 | §5 那张表的复核轮；`counted_entries=155 / families=152` |
| 已知抖动 | +4 | `peer_link` 那 4 例红过一次（§5 表），红用例走不到收尾就多留 4 条；已实测过的抖动，不是估的 |
| 未量的平台余量 | +41（≈25%） | 当时只量了 Windows。Linux / macOS 的用例集合（`#[cfg(windows)]` 那些进不了）、符号链接与删除语义都不同，25% 是**起拍价**，不是终点 |

**收紧（同一天，CI 首轮读数到手）**：那 41 是凭空留的余量，条件 1 一达成就压掉。
CI 的 `TMP 残留判定` 步（runner 全新、基线天然为空，所以不需要 `--isolate`）：

| 平台 | families | counted_entries | 出处 |
| --- | --- | --- | --- |
| windows-latest | 152 | **155** | job `146506700854`（`a6ef7b5` 那轮同为 155，逐项相同） |
| ubuntu-latest | 97 | 100 | job `146506700837`（同一提交 push / PR 两轮都是 100） |
| macos-latest | 96 | 99 | job `146506700865`（`a6ef7b5` 那轮同为 99） |

`159 = max(三平台) + 4 = 155 + 4`。余量只剩 +4，正好等于已登记的那组抖动；再高就不是余量，
是新漏的账——按族名找夹具，不是抬上限。三平台里 Windows 最高且与本机读数一致（155/152 对
155/152），Linux 与 macOS 反而更低：`#[cfg(windows)]` 那批用例进不了它们的集合。

收紧那一提交（`6b83c7d`）自己就拿 159 判了一轮：windows 152/155、ubuntu 97/100、macos 96/99
（job `146513987337` / `146513987322` / `146513987614`），与上表逐项相同 ⇒ 这条上限不是"刚够"，
是复现得住的。出处记在 `budget.tightened.verify_round`。

收紧条件（两条都要做）：

1. **CI 首轮出读数就压线**：拿三平台各自的 `counted_entries`，把上限改成 `max(三平台) + 4`。
   **已做（2026-12-07，200 → 159）**，出处见 `budget.tightened`。
2. **每迁走一族就压到新读数**：提交信息里写明少了哪几族、迁前迁后各多少。
   `enforcement.ratchet` 已把"调大"写成需要额外理由的例外，默认**只许调小**。
   **已做（2026-12-08，159 → 126）**，见下面第二轮收紧。

**收紧第二轮（2026-12-08，条件 2）**：`host` 标签族 33 条迁进守卫（§5 表最后一行与那段归属）。

| 量法（都是 debug、`--isolate`） | 迁前 | 迁后 |
| --- | --- | --- |
| `-p trit-host` | 153 | 120（逐族比对：`gone` 33 / `new` 0 / 计数变化 0） |
| `--workspace`（判上限取这一行） | 155（CI windows，job `146513987337`） | **122 / families 119** |

`126 = 122 + 4`——余量还是 `seed_basis` 里登记的那 4 例抖动，这次没为迁移新留口子。
122 与 155 差 33，正好等于 `host` 族，说明别的账一条没动。

**126 是本机 Windows 导出的**，上一轮三平台里也是 Windows 最高（155 对 100 / 99），因为
`#[cfg(windows)]` 那批用例只在它上面跑。这 4 个文件里 windows-only 与 unix-only 用例都有
（`tools.rs` 各 3 处，`checkpoint.rs` / `git_checkpoint.rs` 各 1 处 unix），所以 Linux / macOS
的降幅不会正好是 33 —— 本 PR 的 CI 首轮要按条件 1 复核：若某平台 `counted_entries` 超过 122，
上限改成 `max(三平台) + 4`。那仍是相对 159 的收紧，不是放宽。出处记在 `budget.further_tightenings`。

**CI 首轮已复核（2026-12-08，同提交 `02a28af`，三平台 job 全绿）**：

| 平台 | `counted_entries` / families | job |
| --- | --- | --- |
| windows-latest | **122 / 119** | `146813488452`（与本机 E:/tmp 的读数逐项相同） |
| ubuntu-latest | 85 / 82 | `146813155393`（push 轮：PR 轮 job `146813488742` 的日志端点返回 0 字节，读不到就换一轮读，不拿旧数字顶） |
| macos-latest | 84 / 81 | `146813488816` |

`max = 122` 仍是 Windows，`126 = max + 4` 成立 ⇒ 条件 1 不需回调。unix 两平台各留 41 / 42 条余量，
是它们本来泄漏得少（上一轮也是 100 / 99 对 windows 155），不是门松了——上限按最脏的平台定。

`budget.max_new_entries = 0` 仍是终点，但门在到达 0 之前必须先能跑起来：现在设 0，
CI 每个 PR 都因 150 多条历史手拼夹具而红，第二天的结果一定是有人给门加绕过开关——
那比残留更贵。所以先按实测开闸，再一路收紧。
