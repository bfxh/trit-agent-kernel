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
| `tools` | 否 | 工具名白名单（本层只保存，不校验只读性） |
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

## 边界

- 不授予工具：`tools` 只是清单字段，没有和 `default_tools` / 权限门联动。
- 不注入 prompt：正文只保存、截断，尚未进入 system prompt 或 `ProviderRequest`。
- 不执行、不调用：没有“显式调用技能”的入口；hook 动作执行是独立能力，见 [EXTENSIONS.md](EXTENSIONS.md)。
- 不做市场分发、远程技能、主题包；不解析完整 YAML（锚点、多文档、嵌套映射都不支持）。
