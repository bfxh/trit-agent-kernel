# AGENTS.md — trit-agent-kernel

本文件约束所有在本仓库工作的智能体与编程模型。全局规则见 `~/AGENTS.md`，两者冲突时以全局为准。

## 1. 语言：按项目文档，不按模型偏好

- 机器契约：`docs/agent-language-policy.json`（`trit.agent-language-policy/v1`）；人类面说明：`docs/LANGUAGE-POLICY.md`。
- 本仓库产物语言是**中文（`zh-CN`）**：文档、代码注释、commit message、CLI 帮助与错误、测试断言消息、UI 文案、日志、回执。
- 模型的语言偏好、厂商标识、训练语料分布都不是依据；换模型、换 provider、换会话都不改变产物语言。
- 不翻译标识符、文件路径、shell 命令、协议字段名、代码。
- 检查：`cargo test -p trit-host --test agent_policy`。

## 2. 模型无关

- 上述策略约束**所有现在与将来的模型与 provider**，不是某个模型的个人约定。
- 接入新模型必须：提供 provider 适配层、确认遵守语言策略、通过 `agent_policy` 契约测试。
- 模型不得自带语言偏好、项目偏好或厂商特定的输出形状。

## 3. 交付标准：一次做完

- 接到任务就做到可交付为止，**不许把未完成部分写成"已知边界 / 后续切片"来交差**。
- 文档里承诺过的（写着"后续仍要做""尚未实现"）要么实现，要么改成如实描述，不许留双重标准。
- 提交前必须跑相关测试与 `cargo fmt --all -- --check`；失败要修到全绿。测试失败先重复跑确认是否稳定，稳定失败就是必须修的回归，不许当成 flake 放过。

## 4. 要求回执与异议

- **每一条要求都要有回执**：已做（附证据）/ 未做（写原因）/ 改方案（写改成了什么）。
  一句话里塞了三件事就是三条。交付前自查清单，不许静默丢弃任何一条。
- **默认听命令**；只有下面四种情况才提异议，且不许沉默照做：
  与系统提示词或宿主硬约束冲突、会让项目质量下降（丢证据、截断上下文、跳过验证、
  fail-closed 改 fail-open、削弱哈希或签名、减少审计记录）、指令的前提能被实测反驳、
  存在成本相当的更好办法。
- 异议必须写清五项：你要的是什么 / 我实测到的是什么 / 更好的做法 / 两种做法的代价 /
  我的建议。缺一项等于没提。
- 红线不商量（拒绝执行并给替代方案）；软异议提完等用户裁决，不要反复劝同一件事。
- 反对的是指令，不是用户。完整契约见 `crates/trit-host/src/prompts.rs`（`trit-agent-prompt/4`）。
- 跨智能体传递数据、接收数据或操控对端之前，先读 `skills/peer-transfer/SKILL.md`；
  没读就动手算越权。

## 5. 构建与验证

```bash
cargo fmt --all -- --check
cargo test -p trit-orch
cargo test -p trit-host
```

上面全是 debug 口径。一条红是代码真红还是本机/CI 环境红，判法与已判条目记在
`docs/BUILD-ISSUES.md`——先判再改：用改代码去追环境红，比那条红本身更贵。

## 6. git 规范

- 机器契约 `docs/agent-git-policy.json`，人类面说明 `docs/GIT-POLICY.md`，
  机器门 `scripts/git_policy_scan.py`。
- 机器判三条：分支命名、提交信息（首行 ≤72 字符、不以句号结尾、与正文空一行、
  语言跟随语言策略）、构建产物不进版本库。
- author / committer 身份、AI 厂商标识、远程地址由全局护栏 `~/bin/copyright-guard` 判；
  密钥由 `scripts/secret_scan.py` 判；推送时机由全局 `~/AGENTS.md` 判。
  **不要在别处再实现一遍那套正则——策略分叉比漏检更难查。**
- 机器判不了的五条（一个提交只做一件事、不改写已推送历史、不用 `--no-verify`、
  不写"已知边界"交差、提交里不含密钥）在 `docs/GIT-POLICY.md` 里标了判定者。
- 交付前跑 `python scripts/git_policy_scan.py --check`。

## 7. 磁盘落点

- 智能体为项目产生的负载（构建产物、依赖缓存、工具链、临时目录、worktree、归档、
  日志）**不落在系统卷或机械盘上**。源码树豁免，理由见 `docs/DISK-POLICY.md`。
- 机器契约 `docs/agent-disk-policy.json`，机器门 `scripts/disk_policy_scan.py`。
- 落点由环境变量与仓库声明决定，不由模型习惯决定；探测不出盘型一律判红。
- 发现落点不对：停下报告。**不要自己改环境变量或系统设置**，那不是智能体的权限。
- 交付前跑 `python scripts/disk_policy_scan.py --check`。

## 8. 提交与推送

- commit message 用中文，写清做了什么与为什么。
- 禁止 AI 厂商账号/身份出现在 author、committer、trailer、远程地址（见 `~/AGENTS.md` 第一、二条）。
- 阶段完成即推送（`git push origin HEAD`），不留未推送分支。

## 9. 去重：同一个问题不写第二处实现

- 机器契约 `docs/agent-dedupe-policy.json`，人类面说明 `docs/DEDUPE-POLICY.md`，
  机器门 `scripts/dedupe_scan.py`，契约测试 `cargo test -p trit-host --test agent_policy`。
- 判三种：整文件字节相同、跨/同文件的连续重复块、同名常量在两处以上定义。
- **只拦新增**：已有重复登记在 `known_duplicates`，按「种类 + 文件集合 + 内容指纹」精确匹配；
  指纹对不上就判红。基线条目扫不到只警告（基线会烂），分组 `judged_by` 为 `unreviewed` 时每次警告——
  没签字的债不算已批准。
- 语义重复（写法不同）机器判不了，属人工判定；不要因为门绿就宣称没有重复。
- 交付前跑 `python scripts/dedupe_scan.py --check`。

## 10. 存在性声明：没检索过就不许说「没有」

- 机器契约 `docs/agent-claim-policy.json`，检索范围 `docs/agent-inventory.json`，
  声明台账 `docs/agent-claims.json`，机器门 `scripts/claim_scan.py`，
  人类面说明 `docs/CLAIM-POLICY.md`。
- 任何「没有 / 不存在 / 未实现 / 没写 / 缺少」的声明，先跨**全部注册仓库**检索
  （`--verify`），再登记（`--assert-absent`）；检索到就不许登记，`--check` 会重新检索复核。
- 任何一个注册仓库不可检索一律判红：**查不到不等于没有**。少登记一个仓库，等于允许对它视而不见。
- 聊天里口头说的「没有」机器判不了，靠本条规矩与 `--verify` 回执；文档里的缺席声明
  `--scan-text` 只提醒不判红。
- 交付前跑 `python scripts/claim_scan.py --check`。

## 11. 临时目录残留：跑完不许在 TMP 留账

- 机器契约 `docs/agent-tmp-policy.json`，人类面说明 `docs/TMP-POLICY.md`，
  机器门 `scripts/tmp_residue_scan.py`，本地接线 `scripts/pre-commit.sh` 第 8 步 + CI `test` job。
- 只判**本次运行期间新建、结束时仍在**的 `trit*` 条目；存量走 `--inventory`，不算这一次的账。
- 临时路径一律用 `trit_test_support::TempDir` / `TempFile`，不许再手拼 `env::temp_dir()` 加
  调用方各自 `let _ = remove_dir_all`；守卫删失败要点名（路径 + os error），`let _` 咽掉等于没删。
- 夹具里守卫与持句柄的对象别塞进同一个元组：局部变量析构顺序不可依赖，struct 字段声明序才可依赖
  （见 `crates/trit-host/src/session_tool_turn.rs` 的 `Fixture`）。
- 放行上限是棘轮：`budget.max_new_entries` 与 `known_leaks[].max` 只许调小；每迁走一族就把上限压到新读数。
- 交付前跑 `python scripts/tmp_residue_scan.py --check`；本机存量另判，两段式口径见 TMP-POLICY.md §3。

## 12. 上下文压缩

- 判定闸门 `trit_orch::compaction_gate`（能不能压）＋ 规划器 `trit_host::context_window`（压多少、压谁），
  人类面说明 `docs/CONTEXT-COMPACTION.md`，审计入口 `trit-host context-plan`。
- 压不动就 `Refused` 并失败，绝不静默截断；测不到 tokens 不压；被丢掉的内容必须留痕。
- 聊天路径要启用必须显式 `ProviderChatDriver::with_compaction`；工具回合路径仍由
  `ContextPolicy` 的硬上限负责。两者的边界写在 `docs/CONTEXT-COMPACTION.md` 里，不要混为一谈。
