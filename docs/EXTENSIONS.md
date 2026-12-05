# 扩展注册表与 hook 动作契约

本文件定义 `trit-host` 的扩展注册表（技能 / 斜杠命令 / hook）与 hook 动作的**唯一契约**。
技能目录发现见 [SKILLS.md](SKILLS.md)；实现位于 `crates/trit-host/src/extensions.rs`。

## 1. 三层注册表

| 层 | 类型 | 职责 | 明确不做 |
| --- | --- | --- | --- |
| 技能 | `SkillIndex` | 名字唯一、触发词最长优先匹配 | 注册表本身不授予工具、不注入 prompt；显式/自动调用与 fleet 接线见 [SKILLS.md](SKILLS.md) |
| 命令 | `CommandRegistry` | 解析 `/name args...` 并按 `prompt` 模板展开，未知命令/参数不符/缺 `/` fail-closed | 只产出文本，不执行命令 |
| hook | `HookRegistry` + `HookExecutor` | 事件 + 工具名匹配、失效联动、动作求值 | 注册表层不启动进程；`run` 只被收集，由 `hook_tools::run_command_hooks` 执行 |

注册表本身是纯数据；只有 `HookExecutor` 会解释 `HookSpec.action`。工具循环接线由
`HookTools`（本文件 §6.1）完成。

## 2. Hook 定义

```json
{
  "name": "guard",
  "event": "pre_tool",
  "matcher": "write_*",
  "invalidate_on": ["turn_end"],
  "action": "deny: protected path"
}
```

| 字段 | 规则 |
| --- | --- |
| `name` | 必填、非空白、全局唯一 |
| `event` | `turn_start` / `turn_end` / `pre_tool` / `post_tool`；解析大小写不敏感，`-` 与 `_` 等价 |
| `matcher` | 工具名 glob；空串表示全部；必须是合法 glob，否则注册失败 |
| `invalidate_on` | 这些事件发生时该 hook 被标记失效，不再匹配 |
| `action` | 声明式动作，见下节；空串等价 `noop` |

`turn_start` / `turn_end` 只匹配空 `matcher`；带 `matcher` 的 hook 只对工具事件生效。
求值 `pre_tool` / `post_tool` 必须提供工具名；求值 turn 事件不能提供工具名。

## 3. 动作语法

| 写法 | 解析结果 | 允许的事件 | 效果 |
| --- | --- | --- | --- |
| 空串 / `noop` | `HookAction::Noop` | 全部 | 只计入 `matched`，无输出 |
| `warn` | `Warn { message: None }` | 全部 | 产生默认提示，继续 |
| `warn: <text>` | `Warn { message: Some(text) }` | 全部 | 产生 `hook <name>: <text>`，继续 |
| `deny` | `Deny { reason: None }` | 仅 `pre_tool` | 默认理由，短路 |
| `deny: <text>` | `Deny { reason: Some(text) }` | 仅 `pre_tool` | 以 `<text>` 为由拒绝 `pre_tool` |
| `run: <program> [args...]` | `Run { argv }` | 全部 | 收集进 `HookExecution.commands`，由宿主执行层运行（§3.1） |

解析规则：

- 动词大小写不敏感；只在**第一个** `:` 处切分，理由里可以继续出现 `:`。
- 动词与参数做 `trim`；参数为空等价于没写参数（用默认文案）。
- 未知动作在**注册期**失败，不会等到触发时才报错。
- `deny` 出现在 `turn_start` / `turn_end` / `post_tool` 上，注册期失败——事后无法撤销已经发生的工具调用。
- `noop` / `warn` / `deny` 没有副作用：不执行 shell、不写文件、不发请求；`deny` 只是给宿主的裁决。
- `run` 只按空白切分成 argv，**不经过 shell**：引号、管道、重定向、`$VAR` 都不会被解释；
  需要这些语义时由用户显式写 `run: bash -lc ...`。argv 为空在注册期失败。
- `run` 需要宿主显式开启（`HookRegistry::allow_commands(true)` / `--allow-hook-commands`）；
  未开启时注册期失败，不会等到触发时才拒绝。

### 3.1 命令动作的执行

`run_command_hooks(&execution, event, timeout)` 按注册顺序执行 `HookExecution.commands`：

- 程序按 `PATH` 解析（`child_env::resolve_program`，不碰当前目录），环境走 `child_env`
  白名单（宿主环境里有 provider 凭据），stdin 关闭，输出按字符上限截断。
- `pre_tool` 上**任何**失败（启动失败、超时、非零退出）都算拒绝：守卫自己坏了不能变成放行。
- 其他事件上失败只记提示——事后无法撤销已经发生的工具调用。
- 命令输出作为 `hook <name>: <text>` 提示写出；成功且无输出时不产生提示。
- 声明式 `deny` 先短路：已经被拒的调用不会执行任何命令动作。

默认文案：

- `warn`：`hook <name>: <event> for <tool>`；turn 事件省略 `for <tool>`。
- `deny`：`denied <event> for <tool>`；turn 事件省略 `for <tool>`（但 turn 事件本来不允许 deny）。

## 4. 执行语义

`HookExecutor::run(event, tool)`：

1. 校验事件与工具名形状；形状不符直接返回 `AgentError::Extension`。
2. 从 `HookRegistry::matching` 取未失效的 hook，保持**注册顺序**。
3. 逐个解析动作：
   - `noop`：把名字计入 `matched`；
   - `warn`：把名字计入 `matched`，提示追加到 `warnings`；
   - `deny`：把名字计入 `matched`，写入 `denial` 并**立即停止**；后续 hook 不再求值。
4. 返回 `HookExecution { matched, warnings, denial, commands }`；`is_denied()` 是声明式裁决入口，
   `commands` 交给执行层（§3.1），执行层给出的拒绝与声明式拒绝同级。

因此：

- 同一输入、同一注册顺序得到同一结果；不存在并行 hook 或随机顺序。
- 首个 deny 之后不会再有 warn 或第二个 deny；报告只包含已求值的 hook。
- 已失效（`invalidate_on` 命中）的 hook 不进 `matching`，也不出现在 `matched`。

## 5. 失败关闭

以下情况一律返回 `AgentError::Extension`，不降级、不跳过：

- 名字空白或重复；
- 未知事件名；
- `matcher` 不是合法 glob；
- 未知动作；
- `deny` 用在 `pre_tool` 之外；
- `run` 动作在未开启命令 hook 时注册；
- `run` 动作没有程序名；
- 命令模板里的占位符越界、未知或 `{` 未闭合；
- `pre_tool` / `post_tool` 缺工具名，或 turn 事件带了工具名。

## 6. CLI

```text
trit-host hooks --file <path> --event <event> [--tool <name>] [--allow-hook-commands] [--json]
trit-host commands (--file <path> | --dir <dir>) [--input "/name args..."] [--json]
```

- `--file`：JSON 数组，每项是一个 `HookSpec`；加载后逐个 `register`，任一项非法即退出 2。
- `--event`：`turn_start|turn_end|pre_tool|post_tool`。
- `--tool`：工具事件必填；turn 事件禁止。
- `--allow-hook-commands`：允许 `run:` 动作并真正执行；不给这个开关时含 `run` 的文件注册期失败。
- `--json`：输出 `{file,event,tool,ok,matched,warnings,commands,denial}`。
- 退出码：`0` 放行；`1` 被 deny（声明式或命令动作）；`2` 用法 / 读取 / 解析 / 注册 / 求值错误。

`commands` 子命令（来源二选一，两个都给或都不给都退出 2）：

- `--file`：JSON 数组，每项是一个 `CommandSpec`（`name` / `description` / `args` / `prompt`）。
- `--dir`：目录，顶层每个 `*.json` 恰好一条 `CommandSpec`，且文件名（去扩展名）必须等于 `name`；
  子目录与点条目跳过，其余常规文件（不是 `.json`）、空目录、名字不一致、读不到、解析失败一律拒绝整份目录。
  目录按不可信输入处理：静默少注册一条命令会让「目录里有命令」和「注册表里有命令」脱节，所以宁可整体失败。
- `--input`：把一条 `/name args...` 展开成 prompt 文本；未知命令、参数数量不符、缺 `/`、模板为空都退出 2。
- 不给 `--input` 时打印命令目录（`--json` 输出 `{file,commands}` 或 `{dir,commands}`）。

文本输出包含 `matched` 名单、每条 warning 与最终 `decision: allow|deny`。
CLI 只做一次求值，不执行任何工具，也不修改文件。

### 6.1 接入工具循环

`HookTools<T>` 把求值包在任意 `ToolExecutor` 外层：

- `execute`：先求值 `pre_tool`；有 deny 直接返回 `AgentError::ToolDenied`，**内层工具不会被调用**。
  没有 deny 才执行内层；无论成功或失败都会求值 `post_tool`，但工具本身失败时保留原错误。
- `begin_turn` / `end_turn`：进入内层前后分别求值 `turn_start` / `turn_end`。
- `warn` 以 `hook warning: <text>` 写到 stderr；不改变工具输出，也不写结构化事件。

CLI 接线：

- `trit-host run ... --hooks <json> [--allow-hook-commands]`：hooks 包在读写工具、claim、技能策略外层；
  `--hooks` 可与其他工具选项同时使用。
- `trit-host plan-exec ... --hooks <json> [--allow-hook-commands]`：planner 只读工具与 executor 工具都受同一份 hook 约束。
- `trit-host run|plan-exec ... --commands <json> | --commands-dir <dir>`：任务以 `/` 开头时按命令模板展开；
  未知命令直接失败，不把 `/x` 原样交给模型。两个来源互斥，同时给退出 2。
- `trit-host subagent-run ... --hooks <json> [--allow-hook-commands]`：子 agent 的工具同样被包在
  最外层（写守卫之后），被 `pre_tool` deny 的调用不产生任何副作用。
- fleet、serve 路径尚未自动接线；需要这些路径时由宿主显式包 `HookTools`。

## 7. 边界

- `noop` / `warn` / `deny` 是声明式白名单；`run` 是显式开启的命令动作，不解释 shell 语法。
- `run` 让配置文件决定本机执行什么：只在信任该配置文件时开 `--allow-hook-commands`。
  workspace 可写，来自 workspace 的 hook 文件等于把执行权交给能写 workspace 的一方。
- 已接入 `run` / `plan-exec` / `subagent-run` 的工具循环（§6.1）；其他入口尚未自动接线。
- 不自动发现配置：CLI 只读显式 `--file` / `--dir`，不从 `.agent/` 或环境变量加载 hook 与命令。
- `invalidate_on` 只做标记，不会自动重新注册；恢复 hook 需要宿主重新注册。
- hook 失败不会回滚已发生的副作用；这也是 `deny` 只允许 `pre_tool` 的原因。

## 8. 测试覆盖

- `crates/trit-host/tests/extensions.rs`：技能/命令/hook 注册表，含命令模板展开与占位符注册期校验、
  命令 hook 的显式开启门。
- `crates/trit-host/tests/hooks_actions.rs`：事件与动作解析（大小写、`-`/`_`、空参数）、
  注册校验（重名 / 非法 glob / deny 仅限 `pre_tool`）、glob 匹配与 `invalidate_on`、
  deny 短路后续 hook、`HookTools` 的 pre/post 与 turn 边界、命令动作的成功/失败/无法启动
  与「声明式 deny 先短路」。
- `crates/trit-host/tests/hooks_cli.rs`：加载期 fail-closed（未知动作 / 重名 / 坏 glob /
  turn 事件 deny / 未开开关的 `run`）、默认警告文案、turn 事件不接受 `--tool`、
  空配置与坏 JSON 退出码、命令动作的放行与 `pre_tool` 拒绝。
- `crates/trit-host/tests/commands_cli.rs`：命令目录、模板展开、未知命令/参数不符/缺 `/` 退出 2、
  坏模板与坏 JSON 在加载期失败、`--dir` 的目录目录列举与展开、跳过子目录与点条目、
  杂项文件 / 名字不一致 / 空目录 / 目录不存在全部退出 2、`--file` 与 `--dir` 互斥。
- `crates/trit-host/tests/policy_cli.rs`：`run --commands-dir` 的展开接线、目录不存在与
  `--commands` + `--commands-dir` 同时给出的 fail-closed。
