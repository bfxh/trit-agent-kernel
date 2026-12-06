# 技能目录发现（B7.9 首刀）

`SkillIndex` 只回答“有哪些技能、匹配谁”；这一层负责从磁盘把技能**发现**出来：
扫描目录树里的 `SKILL.md`，解析 frontmatter 的受支持子集，构建索引，并把名字冲突、
显式禁用、解析失败列成诊断。它**不授予工具、不注入 prompt、不执行任何东西**。

## 目录约定

- 每个技能是任意深度的一个目录，里面放 `SKILL.md`（文件名大小写不敏感）。
- 扫描从 `--dir` 指定的根开始，默认向下 4 层（`--max-depth` 可调）；只读普通文件，
  不跟随符号链接。
- 跳过以 `.` 开头的目录、`target/`、`node_modules/`。
- 扫描结果与目录遍历顺序无关：先按文件路径升序，再注册。

## frontmatter

```md
---
name: pdf
description: 处理 PDF：先列目录，再按页读正文
triggers:
  - pdf
  - 读 pdf
tools: [read_file, search_code]
read_only: true
---

正文（可以很长）。
```

支持的是 YAML 的一个**子集**，不是完整 YAML：

| 写法 | 解析结果 |
| --- | --- |
| `key: value` | 标量；支持单/双引号，双引号内 `\"` / `\\` 反转义，单引号内 `''` → `'` |
| `key:` + 缩进 `- item` | 列表；空项报错 |
| `key: [a, b]` | 内联列表；引号内的逗号不切分 |
| `key: >` / `key: \|` | 折叠 / 字面块；`>` 用空格连接，`\|` 用换行连接 |
| `key:` + 其他缩进内容 | 整块跳过（`Opaque`），不猜测嵌套映射语义 |
| `#` 开头 | 注释；空行忽略 |
| 未知键 | 忽略（便于带未来字段的文件继续可用） |

字段：

| 字段 | 必填 | 说明 |
| --- | --- | --- |
| `name` | 否 | 缺省用所在目录名；仍为空则整个文件解析失败 |
| `description` | 否 | 单行或折叠块 |
| `triggers` | 否 | 列表；也接受 `trigger` 单值别名；空触发词报错 |
| `tools` | 见下 | 发现层只保存、不校验；应用层（`run` / `plan-exec`）必须显式声明，缺失即失败关闭 |
| `read_only` | 否 | `true/false`（也接受 `yes/no`、`1/0`），默认 `false` |
| `disabled` | 否 | `true` 时不进索引，列入 `disabled` |
| `disable_reason` | 否 | 禁用原因，原样显示在诊断里（也接受 `disabled_reason`） |

正文作为 `prompt` 保存，按字符截断到 `--max-prompt-chars`（默认 4096），截断状态在
`prompt_truncated` 里。

## 优先级与诊断

- **同名技能先到先得**：按路径升序，第一个进入 `SkillIndex`，后面的记为 `shadowed`
  （`kept` / `ignored` 两个路径都保留），不覆盖、不合并。
- **禁用**：`disabled: true` 的文件不进索引，列入 `disabled`，原因取自 `disable_reason`
  （缺省为空串）。
- **解析失败**：缺 frontmatter、未闭合、行内语法错误等都记一条 `errors`，带上文件路径与
  行号；单个文件失败不中断扫描。
- 已知诊断（shadowed / disabled / errors）任一存在时，`has_diagnostics()` 为真。

## CLI

`trit-host skills --dir <path> [--max-depth N] [--max-prompt-chars N] [--json] [--match <text>] [--strict]`

| 参数 | 说明 |
| --- | --- |
| `--dir` | 扫描根，默认 `.` |
| `--max-depth` | 向下层数，默认 4 |
| `--max-prompt-chars` | 正文字符上限，默认 4096，必须 ≥ 1 |
| `--json` | 输出机器可读报告（`root` / `options` / `count` / `skills` / `matches` / `shadowed` / `disabled` / `errors`） |
| `--match <text>` | 用 `SkillIndex::match_input` 展示命中的技能（最长触发词优先） |
| `--strict` | 有任何诊断时退出码 1；默认退出 0 |

文本输出按 `name` 升序，包含 `triggers`、读/写标记、路径、正文长度与是否截断；
`shadowed` / `disabled` / `errors` 各占一段。命令只读，不创建目录或文件。

## 显式调用

```text
trit-host run ... --skill <name> [--skills-dir <dir>]
```

- 用与 `skills` 命令相同的扫描器解析目录；`--skills-dir` 缺省 `.`。只给 `--skills-dir`
  或重复 `--skill` 时进入技能规划：显式名字优先，没有显式名字则按本轮 objective 的
  触发词自动选择（最长触发词优先；无命中失败关闭）。
- 正文追加到本轮 objective 末尾（`--- skill: <name> ---` 标题 + 原文），
  截断状态会写一条 stderr 诊断；不改 system prompt，也不改 `TurnSpec` 结构。
- 技能必须显式声明 `tools`：`plan_skills` 遇到空列表直接报 `declares no tools`，不再把"没写"
  当成"不限制"。要放开全部工具得写 `tools: ["*"]`；多技能时白名单取并集，任一技能写了 `*`
  即整组不限制。
- 白名单同时收缩两侧：执行侧用 `ToolWhitelist` 只放行列出的工具，模型侧用 `restrict_catalog`
  过滤看到的工具目录，否则限制只停在执行侧、模型仍会调不存在的工具。`submit_plan` 豁免——它是
  计划协议自身的控制工具，被白名单抹掉会让 planner 交不出计划。
- `tools: ["*"]` 与「没加载任何技能」在 `SkillPlan.tools` 上都表现为空列表，但两者靠
  `SkillPlan.unrestricted` / `ToolPolicy.skills_unrestricted` 区分：前者是技能主动要了完整工具面，
  `ToolPolicy::is_unrestricted()` 因此不算无限制路径，CLI 也会在 stderr 打出
  `skill: … 声明了 tools:["*"]，工具白名单层不生效（完整工具面）`。
- `read_only: true` 时：执行侧套 `ReadOnlyTools`；即使命令行给了 `--allow-write`，写调用也会被拒绝。
- `--hooks` 与技能策略可同时使用；包装顺序是 hook → 白名单 → 只读 → 工具。
- 多技能、触发词自动选择、技能间依赖已支持：`--skill` 可重复；只给 `--skills-dir` 时按 objective 的触发词自动选择（最长触发词优先）。技能可声明 `depends: [name]`，按依赖拓扑排序并检测循环；工具白名单取并集（缺 `tools` 声明视为笔误 ⇒ 报错，只有显式 `tools: ["*"]` 表示放开全部），仅当所有选中技能都是 `read_only` 时才把整体降为只读。

### `plan-exec` 的两阶段接线

`plan-exec --skill <name> [--skills-dir <dir>]` 用同一套规划，但技能策略要分别落到 planner 与
executor 两侧（`run` 只有 executor 一侧）：

- **planner 侧**：`LocalTools(不允许写)` → `ReadOnlyTools` → `ToolWhitelist(技能并集)` →
  `HookTools`，模型看到的目录用 `restrict_catalog` 同步收缩，`submit_plan` 豁免。
- **executor 侧**：`LocalTools(跟随命令行 --allow-write)` → 未给 `--allow-write` 时套
  `ReadOnlyTools` → `HookTools` → `ToolWhitelist(技能并集)` → 技能全为 `read_only` 时再套一层
  `ReadOnlyTools` → 允许写时最外层套 `WriteClaim` 写守卫。
- **两侧装箱顺序不同是有意的**：executor 侧白名单在 hook 之外，被白名单挡掉的调用不进 hook；
  planner 侧 hook 在最外，被拒的写尝试仍要被审计到。
- **失败关闭**：未命中技能、依赖缺失或成环、正文为空、缺 `tools` 声明，都在计划阶段报错，
  planner 不会启动，也就不会先花一次模型调用再失败。



## Fleet 自动接线

`HeadlessFleetRunner::with_skills(scan, names)` 与 `session-fleet-run
--skills-dir <dir> [--skill <name>]...` 把同一套规划接到每个子任务：

- **每任务重新规划**：用该任务的 `guidance.objective` 匹配触发词，不复用上一个任务的
  技能计划；显式 `--skill` 名字对所有任务生效。
- **注入方式**：技能正文按依赖顺序追加到 `TurnSpec.objective`，带
  `--- skill: <name> ---` 标题，便于会话日志审计。
- **策略**：`tools` 并集交给 `ToolWhitelist`，全只读时再套 `ReadOnlyTools`；未列出的
  工具会留下 `not allowed by this profile` 回执。
- **失败关闭**：未命中触发词、依赖缺失/循环、空正文都让该任务以 `Policy` 失败，
  不静默退回“无技能”执行。
- **写权限不放大**：技能策略只收紧工具，不修改任务 `writes` / `WriteClaim`。

## 内置技能

仓库 `skills/` 下目前有 6 个可直接扫描的技能：

| 技能 | 用途 |
| --- | --- |
| `de-ai-ui` | 去 AI 味总控、设计方向和 UI 质检 |
| `de-ai-text` | 文本去 AI 味、改稿幅度、事实线和文体约束 |
| `impeccable` | 设计批评、审查、P0–P3 分级 |
| `design-taste-frontend` | 反模板前端、三个旋钮、pre-flight |
| `antfu-skills` | Vue / Nuxt / Vite / Pinia / Vitest 规范 |
| `ui-ux-pro-max` | 设计系统、配色、字体和 UX 规则 |

```powershell
.\trit-host.exe skills --dir .\skills --strict
.\trit-host.exe run --task "ui 做一个落地页" --workspace .\workspace `
  --provider deepseek --skills-dir .\skills --skill de-ai-ui
```

`de-ai-text` 的触发词包含 `de-ai-text`、`去ai味`、`ai味`、`润色`、`改稿`、`文案`、`人味`、`语气`；它默认做中度改写，公文、合同、学术和技术文档只做轻度润色。

`de-ai-ui` 的触发词包含 `ui`、`frontend`、`web`、`landing`、`dashboard`、`html`、`react`、`vue`、`页面`、`界面`、`前端`、`设计`、`改版`。触发词是前缀匹配；只给 `--skills-dir` 且没有命中会失败关闭，所以非 UI 任务不要挂 `--skills-dir`。

## 边界

- 发现层不授予工具：`tools` 只是清单字段；执行侧限制由 `ToolPolicy` 在 `run` / `plan-exec` 中完成。
- 发现层不注入 prompt：正文只保存、截断；显式调用由 `run --skill` 追加到 objective。
- 不做市场分发、远程技能、主题包；不解析完整 YAML（锚点、多文档、嵌套映射都不支持）。
