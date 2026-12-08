# git 规范

机器契约：[`docs/agent-git-policy.json`](agent-git-policy.json)（`trit.agent-git-policy/v1`）。
机器门：[`scripts/git_policy_scan.py`](../scripts/git_policy_scan.py)。
契约测试：`crates/trit-host/tests/agent_policy.rs`。

**适用范围**：本仓库，以及用户名下的所有仓库——包括将来新建的。

## 一、谁判什么（不要重复判）

策略分叉比漏检更难查：两套实现各改一次，就没人知道哪套是真的。所以先划清边界。

| 规则 | 判定者 |
|---|---|
| author / committer 身份、AI 厂商标识、远程地址、CLA/DCO | 全局护栏 `~/bin/copyright-guard` |
| 推送时机、未推送工作、force-push、worktree 归档 | 全局 `~/AGENTS.md` 第六条 + `check.sh unpushed` |
| 密钥 | `scripts/secret_scan.py` |
| 分支命名、提交信息、被跟踪的构建产物、主干合入形态 | **本规范** |

本扫描器**刻意不实现**上面三行的任何一条。缺了它不是漏判，是分工。

## 二、机器可判的四条

```bash
python scripts/git_policy_scan.py --check                        # 人读
python scripts/git_policy_scan.py --check --json                 # 机器读
python scripts/git_policy_scan.py --check --range origin/main..HEAD
python scripts/git_policy_scan.py --check --message-file .git/COMMIT_EDITMSG
python scripts/git_policy_scan.py --check --branch fix/audit-100 --range "$BASE..$HEAD"
```

判定者有三处，缺一处的后果各不同：

| 判定者 | 何时跑 | 拦不住什么 |
|---|---|---|
| `.github/workflows/git-policy-check.yml`（必需检查 `git 规范门`） | 每次 push 与每个 PR | PR 合入之后再 squash 历史（那已经在主干上了） |
| 本地 `scripts/pre-commit.sh` 第 4 步 | 装了钩子才跑：`bash scripts/install-hooks.sh`，复查 `--check` | 没装钩子的机器、API 直接创建的提交 |
| 契约测试 `crates/trit-host/tests/agent_policy.rs` | 每次 CI | 这个仓库的真实历史——夹具只证明扫描器判得对 |

只有 CI 那一处不依赖任何人的本机状态，所以它是主干口径的执行点；本地钩子只是把同一组
判定提前到提交前。CI 上 `HEAD` 通常是 detached（PR 检出的是合并 ref），分支名要由工作流
用 `--branch` 逐字喂进去——不然「分支命名」这一项没有判定对象，绿是空转出来的。

CI 上判的范围分三种，混了就会「同一次推送两轮结论不同」：

| 事件 | 范围 | 口径 |
| --- | --- | --- |
| `pull_request` | `origin/<base>..<PR 合桩 sha>` | 从 base 起算，天然不含主干提交 |
| `push` 到主干 | `<before>..<sha>` | 整段都判；读不到 before 判红，不留静默放行 |
| `push` 到分支 | `<before>..<sha> --not origin/<主干>` | 只判本分支自己的提交 |

分支那一行不是给主干上的违规开口子：同步主干带进来的提交，主干那次推送已经判过（判红过就
红过），在分支上再判一遍会让**每个**同步主干的分支永久红——而 ruleset 的
`strict_required_status_checks_policy` 恰恰要求分支与主干同步。新分支第一次推送没有可信起点，
就判「本分支相对主干的全部提交」；这里原本写的是 `--not --remotes`，在 `fetch-depth: 0` 的
runner 上会把刚推的分支自己也排除干净 ⇒ 一条都不判、永远绿。成因与读数见
[BUILD-ISSUES.md](../BUILD-ISSUES.md) §11。

### 1. 分支命名

```text
main / master / develop                      受保护，直接放行
feat|fix|docs|refactor|test|perf|build|ci|chore|revert / <小写 ASCII 描述>
```

例：`fix/audit-100`、`feat/peer-link`、`chore/bump-ring`。

一律小写 ASCII：中文分支名在部分工具与 CI 上会编码出错。detached HEAD 允许。

### 2. 提交信息

- 首行非空，**不超过 72 字符**，结尾不加句号或分号。
- 首行与正文之间空一行。
- 语言跟随 `docs/agent-language-policy.json` 的 `default_locale`——
  本规范**不再写一份**「必须中文」，语言策略才是唯一来源。
- 写**为什么**，不写改了什么：改了什么 diff 已经说了。

**唯一的豁免**：GitHub 为 `pull_request` 现造的合桩（检出的就是 `<n>/merge` 这个 ref）。它的首行是
`Merge <40位sha> into <40位sha>`，92 个字符、纯英文——那段文字不是任何人写的，本地也永远复现不出
这条红。判定条件是**≥2 个父提交且首行吻合**该形态，形态写在
`commit_message.machine_generated_merge_stub` 里，脚本不硬编码。豁免只免「提交信息」这一项，
合入形态照判，且**每一条豁免都在报告里点名**（`warnings` + `checked.merge_stubs_skipped`）——
静默跳过等于给「借个合桩首行」留门。

按钮往分支上推的那条**不在豁免内**：分支落后主干时点「Update branch」，GitHub 生成的是
`Merge branch 'main' into <分支>`——首行写的是分支名而不是 sha，吻合不了上面的形态；它会随
merge 合入进入主干历史，英文首行照判红。所以同步主干在本地做，首行自己写：

```bash
git fetch origin && git merge origin/main -m "合并主干：<为什么合>"
python scripts/git_policy_scan.py --check --range origin/main..HEAD   # 推之前自己看一遍
```

仓库开了「PR 必须与主干同步」（ruleset 的 `strict_required_status_checks_policy`）时尤其如此：
按钮是这条路最顺手的入口，也是最容易把英文首行带进主干的那一步。

```bash
python scripts/git_policy_scan.py --check --json | python -c "import json,sys;print(json.load(sys.stdin)['checked'])"
```

### 3. 构建产物不进版本库

目录名单来自 `docs/agent-disk-policy.json#worktree_artifact_dirs`（`target/`、
`node_modules/`、`.venv/` 等），本规范不另存一份。

理由：产物进版本库会让每次 checkout 都背上几 GB，还会把二进制差异塞进历史，
之后永远删不干净。

### 4. 主干合入形态

PR 合入主干只能用 **merge commit**（`gh pr merge <n> --merge`）。squash 与 rebase 都会
把「一个提交只做一件事」攒下的那些「为什么」压掉：回滚只能整块回，评审追不回当初的判据。

门沿 `HEAD` 的第一父链找「首行以 `(#N)` 结尾、却只有一个父提交」的合入——那是 GitHub
squash 合入留下的形状。生效点由策略里的 `merge_method.enforced_from_commit` 钉住，
之前的历史按当时的口径算，不追溯。策略声明成 `squash` / `rebase` 时本门不判，只提示。

```bash
python scripts/git_policy_scan.py --check          # 顺带判合入形态
```

合并提交自己也受提交信息判定，而它的文字不由人写：首行是 `Merge pull request #N from <owner>/<分支>`，
正文第一行是 **PR 标题**。于是两条隐性口径要盯住——分支名很长时首行会顶破 72 字符，PR 标题写成英文
就会让「没有任何中文」红在主干 push 上。本仓库不为这两种形状加豁免（豁免只有一条 sha 形态的合桩），
做法是把分支名和 PR 标题都按本规范写。—— 人工判定：开 PR 时看标题，合并后主干若因此判红，改标题重开。

「改标题重开」对**已经合进主干**的提交不成立（本规范第二条：不改写已推送的历史）。主干上现有
`ae0e4a4`（#148 的合并提交，首行 `Merge pull request #148 from bfxh/fix/appcontainer-attribute-value-lifetime`
= 75 字符）就是这样留下的债：主干那次 push 轮判红，但主干 push 是事后判红，拦不住已经落地的提交。
读数、复算命令与为什么分支推送不再重判主干提交，见 [BUILD-ISSUES.md](../BUILD-ISSUES.md) §11。

## 三、机器判不了、必须人判的六条

每条都标了判定方式——没有判定者的规则只是建议。标「人工判定」的规则**没有机器门**，
交付前由标注的人看；全局 `~/AGENTS.md` 第九条要求所有「必须 / 不得」都这样标注。

1. **一个提交只做一件事。** 混在一起的提交没法单独回滚，也没法单独 review。
   —— 人工判定：评审时看 diff 是否自洽。
2. **不改写已推送的历史。** 确需改写时推新分支；force-push 必须先由用户确认。
   —— 人工判定：推送前由用户裁决。
3. **不得用 `--no-verify` 绕过任何钩子。** 钩子是策略的唯一执行点，绕过它等于把
   规范降级成建议。—— 人工判定 + 全局护栏（`pre-push` 不受 `--no-verify` 影响）。
4. **不许把未完成的部分写成「已知边界 / 后续切片」交差。** 这类措辞会让未完成的
   工作看起来像已完成，下一个会话不会再捡起来。—— 人工判定：评审时看交付说明。
5. **提交里不得含密钥、令牌、口令。** 进了历史就永远在历史里。
   —— `scripts/secret_scan.py`（机器门已存在，本规范不重复实现）。
6. **rebase 合入同样违反 merge 口径，但机器认不出来。** rebase 后的首行是分支里第一条
   提交的信息，不带 GitHub 加的 `(#N)` 尾巴，与一次普通提交无从区分；按「首父链上没有
   合并节点」判又会误伤直推与本地实验。—— 人工判定：合并那一步选 `--merge`，
   评审时看主干有没有出现合并节点。

## 四、怎么在别的仓库里用

扫描器与策略文件都是自包含的，不依赖 trit 的任何代码：

```bash
# 装到任意仓库
mkdir -p <仓库>/docs
cp docs/agent-git-policy.json docs/agent-language-policy.json docs/agent-disk-policy.json <仓库>/docs/
cp scripts/git_policy_scan.py <仓库>/scripts/
mkdir -p <仓库>/.github/workflows
cp .github/workflows/git-policy-check.yml <仓库>/.github/workflows/
```

工作流那份也要拷：只拷脚本，门就只在「装了钩子的那台机器」上存在，换个人、换台机器、
或者用 API 直接建提交，规范立刻退化成建议。

仓库没有语言策略文件时，提交信息的语言检查会退化成警告而不是红——查不到不等于
没问题，但也不该因此拦住一个刚建的仓库。

装到新仓库时要把它自己的第一个提交号写进 `merge_method.enforced_from_commit`：
生效点读不到，门会改判整条可见首父链，仓库安装本规范之前的 squash 历史会立刻被判红。

## 五、与模型无关

这条规范约束**所有现在与将来的模型与 provider**。模型不得自带提交信息风格、
分支命名习惯或默认分支名——换模型、换 provider、换会话都不改变 git 规范。
