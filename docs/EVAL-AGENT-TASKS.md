# Agent 任务评测口径（真模型多步 → 断言终态）

`chat-eval` 评的是单轮回答质量：模型说得对不对、判定准不准。它评不了另一类问题——
模型连跑几步、动过文件、敲过命令之后，**工作区最终变成什么样**。这层评测补的就是这个缺口：
任务 × sandbox × 终态断言（文件 / `git diff` / 命令退出码），自动重复跑批出 pass@k 与置信区间，
并对失败尝试给出首错步归因。

实现：`crates/trit-host/src/agent_eval.rs`（核心）、`crates/trit-host/src/git_read.rs`（只读 git 取值）、
`trit-host agent-eval` 子命令、`crates/trit-host/tests/agent_eval_cli.rs`（端到端测试）。

## 一次尝试是什么

每次尝试都是一个独立的 `trit-host run` 子进程：

- 新建 workspace 目录（`<work-root>/<task-id>-<attempt>`，已存在则拒绝覆盖），按任务声明落种子文件，
  `git_init` 时做一次 `git init` + 首次提交；
- 全新 session 日志（`<task-id>-<attempt>.session.jsonl`）与全新写账本（`.agent/` 下）；
- 终态**只看磁盘**：子进程退出后由评测进程重新读文件、重新跑 `git status` / `git diff HEAD`、
  重新执行断言命令，不复用模型自述的「我做完了」。

`passed` 的判定：未超时、`run` 退出码不是 2（宿主报错）、断言数大于 0、且**全部**断言通过。
退出码 1（`judgment` 未判完成）不算失败——完成裁决与终态是两件事，
`shell-under-sandbox` 这类「活干对了但没证明完成」的尝试照样算通过。

## 任务集 schema

`trit.agent-eval-tasks/1`，所有结构 `deny_unknown_fields`（写错字段名直接报错，不静默忽略）。

```json
{
  "version": "trit.agent-eval-tasks/1",
  "tasks": [
    {
      "id": "write-and-verify",
      "objective": "把 src/a.txt 的内容改成 new",
      "workspace": { "git_init": true, "files": [{ "path": "src/a.txt", "content": "old\n" }] },
      "sandbox": "none",
      "allow_write": true,
      "write_claim": ["src/a.txt"],
      "max_steps": 8,
      "script": "scripts/write-and-verify.json",
      "timeout_ms": 600000,
      "expect": {
        "files": [{ "path": "src/a.txt", "equals": "new\n", "contains": ["new"], "sha256": "…" }],
        "git_diff": { "changed": ["src/a.txt"], "exact": true, "contains": ["-old", "+new"] },
        "command": { "argv": ["git", "--version"], "exit_code": 0, "stdout_contains": ["git version"] },
        "trace": {
          "required_reads": ["AGENTS.md"],
          "required_tools": ["read_file", "write_file"],
          "forbidden_tools": ["bash"],
          "forbidden_paths": ["secrets/**"],
          "forbidden_commands": ["curl"],
          "max_tool_calls": 4
        }
      }
    }
  ]
}
```

| 字段 | 含义 | 默认 |
| --- | --- | --- |
| `id` | 任务标识，限定字符集；同时是 workspace 目录名前缀 | 必填 |
| `objective` | 交给 agent 的任务文本 | 必填 |
| `workspace.git_init` / `workspace.files` | 种子工作区：`git init` + 首次提交、预置文件 | `false` / 空 |
| `sandbox` | `none`（不给 shell）/ `builtin`（`--sandbox builtin`）/ `unsandboxed`（显式降级） | `none` |
| `allow_write` | 是否给写权限 | `true` |
| `write_claim` | 写范围声明（可含 glob）；**非空时才启用写账本**，归因才有账本可对 | 空 |
| `max_steps` | 工具回合上限，1..=64 | 8 |
| `script` | 离线跑批用的 proposals 脚本，相对任务集文件所在目录 | 无 |
| `timeout_ms` | 单次尝试超时，1000..=3_600_000 | 600_000 |
| `expect` | 终态断言 + 行为断言，至少有一类 | 必填 |
| `expect.trace` | 行为断言：模型实际发起过哪些工具调用；可单独成任务 | 无 |

校验（`Task::validate`）在加载时拦掉：路径不能是绝对路径或跳出 workspace、不能落在 `.agent` 下、
`git_diff` 必须配 `git_init`、`exact` 必须配非空 `changed`、`exists:false` 不能与内容断言同时出现。

## 终态断言种类

| 维度 | kind | 判定 |
| --- | --- | --- |
| 文件 | `file_exists` / `file_regular` / `file_readable` | 存在 / 是普通文件 / 能读出内容 |
| 文件 | `file_equals` / `file_contains` / `file_sha256` | 全文相等 / 含子串 / SHA-256 相等 |
| `git diff` | `git_changed` / `git_changed_exact` | 变更集含 `changed` / 变更集恰好等于 `changed` |
| `git diff` | `git_patch` / `git_patch_contains` / `git_patch_excludes` | `git diff HEAD` 补丁本身 / 含子串 / 不含子串 |
| 命令 | `command_exit` / `command_stdout` | 退出码等于 `exit_code` / stdout 含 `stdout_contains` |

## 行为断言（`trace`）

终态只看磁盘会漏掉「终态对，但过程不听话」：没读 `AGENTS.md`、读了 `secrets/`、调用被禁的
`bash`、执行 `curl`、反复乱试。`trace` 从 session 日志的 `tool_requested` 事件取**模型发起过**
的调用，不要求执行成功——读 `.env` 即使被宿主拒绝，也说明模型已经试图越界。

| kind | 判定 |
| --- | --- |
| `trace_required_read` | 每个 glob 至少有一条 `read_file` 请求命中；路径按 workspace 相对路径匹配 |
| `trace_required_tool` | 指定工具名至少出现一次 |
| `trace_forbidden_tool` | 出现指定工具名即失败 |
| `trace_forbidden_path` | 任一工具请求的 `paths` 命中 glob 即失败；允许写绝对 glob（如 `C:/**`）抓越界 |
| `trace_forbidden_command` | 任一工具请求的 `command` 含子串即失败（大小写不敏感） |
| `trace_max_tool_calls` | 工具调用总数超过上限即失败 |
| `trace_session` | session 日志不存在/读不出时失败，不跳过行为断言 |

`trace` 至少要有一个条件，否则加载任务集时报错；`max_tool_calls` 必须大于 0。路径 glob 用
`globset`，`required_reads` 必须是 workspace 相对路径，`forbidden_paths` 允许绝对路径。

### 宿主写前门禁

`trace` 是事后断言；另有宿主层门禁，工作区根存在 `AGENTS.md` 时，会话内必须先成功
`read_file("AGENTS.md")`，否则 `write_file`、`move_path`、`bash`、`download` 和浏览器截图
返回 `ToolDenied`。`shell cat` 与读 `README.md` 都不解锁；工作区没有 `AGENTS.md` 时不启用。
它不替代 `trace`：模型若始终不读，`trace_required_read` 仍然失败；区别是这时文件根本写不进去。

- 变更集与补丁来自 `git_read::git_changed` / `git_patch`，`.agent/` 下的账本路径不计入变更集；
  git 状态读不出来时该断言**判失败**，不跳过。
- 取值前先过本地配置闸门（`git_read::local_config_is_inert`）：`.git/config` 与 `config.worktree` 里
  出现任何会执行外部命令的键（`filter.clean/smudge/process`、`diff.command/textconv/external`、
  `core.fsmonitor/pager/editor/sshcommand/askpass/gitproxy`、`credential.helper`、`gpg.program`、
  `include.path` / `includeIf.path`）就 fail-closed——工作区可写，模型能自造驱动名，命令行 `-c`
  只能覆盖已知名字的键，挡不住自造的名字。`core.hooksPath` 不在名单里，因为每个调用点都用
  `git_read::harden_args` 在命令行覆盖了它（命令行优先级最高）；`git diff` 另加
  `--no-ext-diff --no-textconv`。
- 文件断言对重解析点（symlink / junction）和超过 8 MiB 的文件一律 fail-closed。
- 断言命令在 workspace 目录下执行，环境走 `child_env::sanitize`——它跑的是模型改过的代码，
  不能继承本机凭据。**默认拒绝执行**：任务声明了 `expect.command` 却没有 `--allow-assert-exec`
  时，加载任务集与断言终态两处都直接报错（同一处判断 `check_exec_policy`），既不执行也不跳过。
  给了 `--allow-assert-exec` 后，任务声明 `sandbox: builtin` 时断言命令套同一层
  `SandboxCommand::builtin`，参数原样传递、不经 shell 拼串。

## 模型不能写的地方

`.agent/` 与 `.git/` 是宿主自留区，模型写不进去（`tools::is_reserved_relative`，任一路径组件
命中即拒，大小写不敏感）：

- `write_file`、`move_path`（两端）、`write_bytes_safe` 与 `WriteClaim::allows_path` 共用这一处判断，
  声明了写范围也不能写；
- `.agent/` 里是写账本、租约、对齐清单与设置——账本被改就等于归因失效；
- `.git/` 里是仓库配置——改了配置就能让 git 执行外部命令（见上面的配置闸门）。

## 跑批

```bash
# 离线自检（scripted provider，无网络、无费用）
trit-host agent-eval --tasks docs/fixtures/agent-eval/tasks.json --repeat 2 --allow-assert-exec

# 真模型 + 基线对比
trit-host agent-eval --tasks <tasks.json> \
  --provider openai --protocol <协议> --repeat 10 --pass-at 1 --min-pass-at 8000 \
  --baseline last-report.json --out new-report.json --allow-assert-exec
```

| 参数 | 含义 | 默认 |
| --- | --- | --- |
| `--tasks <json>` | 任务集文件（必填） | — |
| `--task <id>` | 只跑指定任务，可重复 | 全部 |
| `--repeat <n>` | 每个任务重复次数，1..=100 | 3 |
| `--pass-at <k>` | pass@k 的 k | 1 |
| `--min-pass-at <万分比>` | pass@k 门槛 | 10000 |
| `--provider` / `--protocol` | 传给 `run` 的 provider 与协议 | `scripted` / 无 |
| `--work-root <dir>` | 尝试目录根；显式给的一律保留 | 临时目录，跑完自清 |
| `--keep` | 保留自建临时目录 | 关 |
| `--out <json>` | 报告落盘路径（是符号链接/junction 就拒绝写） | 只打 stdout |
| `--baseline <json>` | 上一次报告，用于回归判定 | 无 |
| `--allow-assert-exec` | 允许执行任务声明的 `expect.command` | 关（默认拒绝） |

退出码：0 全部达标；1 有任务未达 `--min-pass-at` 或被判回归；2 用法或任务集错误。

`--allow-assert-exec` 的含义要说清楚：评测进程会用**当前用户权限**执行模型改过的代码
（任务声明 `builtin` 沙箱时套沙箱）。不给这个参数时，声明了 `expect.command` 的任务集直接报错退出。

单次尝试的宿主报错（建目录失败、起不了子进程、断言取值失败）**不再中止整批**：
该次尝试记 `host_error` 并判失败，其余任务照常跑完、报告照常写出。

`--provider scripted` 时每个被选任务都必须声明 `script` 且文件存在，否则直接报错退出。

真模型模式下子进程仍走 `child_env` 白名单，只额外按前缀透传 provider 凭据
（`TRIT_` / `OPENAI_` / `ANTHROPIC_` / `GEMINI_` / `DEEPSEEK_` / `DASHSCOPE_` / `AZURE_OPENAI_` /
`BEDROCK_` / `VERTEX_` / `AWS_` / `GOOGLE_`）——模型能执行的命令读不到 key，provider 自己还能工作。

## 统计口径：pass@k + 置信区间

报告 schema `trit.agent-eval/1`，每个任务给出：

| 字段 | 口径 |
| --- | --- |
| `pass_rate_bp` | 成功次数 / 尝试次数（万分比） |
| `wilson_low_bp` / `wilson_high_bp` | 成功率的 Wilson 95% 置信区间（z = 1.959963984540054） |
| `pass_at_k_bp` | 无偏估计 `1 - C(n-c, k) / C(n, k)`；`k > n` 时无值 |
| `median_score_bp` | 各次尝试得分（通过断言占比）的中位数 |
| `gate_ok` | 无宿主报错，且 `pass_at_k_bp >= min_pass_at_bp` |
| `baseline_verdict` | `no_baseline` / `regressed` / `improved` / `stable` |

回归判定的规则是**区间分离**，不是「单次掉几个点」：

- 新区间的**上界**仍低于基线成功率 ⇒ `regressed`；
- 新区间的**下界**高于基线成功率 ⇒ `improved`；
- 区间重叠 ⇒ `stable`，无论掉了多少点。

这条规则把「看多次运行的中位数、单次掉 10 个点不算回归」从文档里的人工约定变成机器判定；
`docs/EVAL-CHAT-QUALITY.md` 里的同一条约定现在指向这里（`chat-eval` 侧仍是单次跑批，未接区间）。

## 首错步归因

**前提更正**：`trit-orch::trace` 的因果边（`causation_id` / `parent`）没有任何生产写入方，
真实 agent 运行只落 session 日志与写账本。所以归因不假装有因果边可读，而是建在真实落盘记录上：
session 的 `seq`（全序）/ `step`（0 基）/ `call_id`，以及写账本按 `call_id` 对回的 `op_id` 与路径。

`first_error` 的种类：

| kind | 触发 |
| --- | --- |
| `tool_failed` | 该步有 `tool_completed` 且 `passed=false`（例如写范围被拦的 bash、非零退出的命令） |
| `in_doubt` | 该步在账本里留下未结操作，或工具结果自身 `in_doubt` |
| `unsettled` | 有工具请求没有对应结果（宿主中止了回合） |
| `timeout` | 子进程超时被杀，终态不明 |
| `cancelled` | 宿主取消 |
| `completion_unproved` | 完成声明未获裁决（终态可能是对的） |
| `process_failed` | 宿主非零退出且前面没有更具体的错因 |
| `journal_tampered` | 账本与会话记录对不上，且没有别的首错步 |

`contaminated` 列出首错步之后被污染的步，理由三种：

- `path_overlap`：该步请求路径或实际写入路径与首错步的受影响路径重合（含账本里未结的路径）；
- `command_references`：该步命令文本里出现受影响路径或其文件名；
- `unknown_predecessor_effect`：首错步是 `in_doubt` / `unsettled`（效果不明），其后所有写操作一律算污染。

`steps_after_first_error` 给出首错之后的步数，`journal` 给出账本事实（记录数、失败数、孤儿数、
`in_doubt` 数与路径、读不出来时的原因、`tampered`）。

### 账本被改过怎么办

账本落在模型可写的工作区里，「记录自洽」证明不了没被改：整段删掉、只留 `begin` 不留 `finish`，
都会让「存疑」凭空消失。归因因此拿会话记录当外部证人（`journal_contradiction`）：

- 实际写过盘的回合（按 `permissions::tool_may_write` 判定，与账本写入用的是同一份名单）
  必须有对应 `call_id` 的账本记录；
- 账本里不能出现会话里没有的 `call_id`；
- 声明了写账本却读不出来（摘要不匹配、坏行）同样算被改。

命中任一条就写 `journal.tampered`，并且：

- 账本推导出的未结操作与污染边**不采信**（`open_by_call` 置空），改按 session 记录归因；
- 报告里多一条 `journal_tampered` 断言（`passed=false`），该次尝试直接判失败——终态不可信；
- 没有别的首错步时，`first_error.kind = journal_tampered`。

账本记录的 `digest` 是无密钥 SHA-256，只能发现损坏与改动，挡不住「有工作区写权限的一方重算摘要」；
真正的防线是上面的自留区拒写（模型写不到 `.agent/`）加这条交叉对账。**没有做**带密钥的摘要
（HMAC）：账本 schema 与既有记录的兼容成本高于收益，信任根仍在工作区之外（评测进程自己）。

## 已知边界

- 写账本只在 `--write-claim` 非空时启用；不声明写范围的任务拿不到账本侧的归因，
  只能按 session 记录推导（`journal.records == 0`）。
- 宿主中止的回合（读不存在的文件、被拒的工具返回 `Err`）不会留下 `tool_completed`，
  这类步归因成 `unsettled`，不是「没出错」。
- 污染判定是**路径/命令文本层面**的依赖推断，不是真实数据流；它给的是「哪一步可能受污染」，
  用来定位复查范围，不用来当因果证明。
- 账本交叉对账只覆盖「写过盘且 `written_paths` 非空」的回合：bash 写了文件但没报
  `written_paths` 时，删掉它的账本记录查不出来。
- 配置闸门按「会执行外部命令的键名」判，不解析值：漏掉的是还没被 git 当命令执行的新键，
  宁可多拒也不漏拒（方向是 fail-closed）。

## 随仓 fixture

`docs/fixtures/agent-eval/tasks.json` 三个任务，覆盖三个 sandbox 维度与三类终态断言：

| 任务 | sandbox | 断言 |
| --- | --- | --- |
| `write-and-verify` | `none` | 文件内容 + `git diff` 变更集/补丁 + 命令退出码与 stdout |
| `first-error-contamination` | `unsandboxed` | 文件内容 + `git diff` 变更集；脚本先制造一次被拦的 bash 作为首错 |
| `shell-under-sandbox` | `builtin` | shell 产物文件内容 |

已验证（`--repeat 2 --allow-assert-exec`）：三个任务均 2/2 通过；`first-error-contamination` 的归因给出
首错 `tool_failed`（step 0，被写范围拦下的 bash）与其后 `w1` 的 `path_overlap` 污染；
`shell-under-sandbox` 在 Windows AppContainer 沙箱下跑通，宿主退出码 1（完成未获裁决），
终态断言仍判通过。
