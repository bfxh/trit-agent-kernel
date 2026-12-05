# 权限与只读边界

内核把“能不能写”拆成三层，默认都 fail-closed：

| 层 | 作用 | 信任来源 |
| --- | --- | --- |
| `PermissionPolicy` / `PermissionGate` | Ask/Auto/Yolo 与规则匹配，决定是否放行一次调用 | 宿主配置 + 工具静态元数据 |
| `WriteClaim` / `ClaimingTools` | 把写路径收窄到声明根；shell 直接拒绝 | 宿主构造的 claim |
| checkpoint / mutation journal | 写前快照、失败回滚、`in_doubt` 对账 | 宿主文件 |

## `read_only` 不可由模型自报

- `read_file` / `search_code` / `glob` 等本地工具的 `read_only` 来自宿主
  `ToolSpec`，模型参数不参与。
- `bash` 的只读属性**无法从命令文本证明**。`bash` 工具 schema 不再暴露
  `read_only` 参数；即使调用方手工构造 `ToolRequest { tool: "bash",
  read_only: true }`，`PermissionGate` 也不会走只读快路径，`WriteClaim` 也会先拒。
- 这条约束是安全边界，不是 UX 偏好：一条写命令只要附上 `read_only: true`
  就能绕过审批、写声明、checkpoint 和 journal。

## MCP `readOnlyHint` 只做展示

MCP 服务端返回的 `annotations.readOnlyHint` 是**对端自报**，不可信。内核把它
保留在 `McpToolRoute.declared_read_only` 供诊断，但映射到 `ToolSpec.read_only`
时恒为 `false`。因此 MCP 工具默认按可写处理，必须经过 `PermissionGate` /
`WriteClaim`；需要只读能力时由宿主显式配置工具名。

写许可同理由宿主给：`McpToolExecutor` 默认拒绝执行任何 `mcp__*` 调用——服务端会写到哪里，
宿主从工具名与参数都证明不了。`with_write_consent(true)`（CLI 上就是 `--allow-write`）才放行；
没给许可时回执是 `passed=false` 的失败结果，服务端收不到任何调用。

## shell 与 claim

`ClaimingTools::allows_request` 对 `bash` 走文本判据（在 `read_only` 快路径之前）：

- 含变量/命令替换、命令串联、通配、子 shell、`%VAR%` 等无法静态判定路径的语法，
  或出现 `sh` / `bash` / `cmd` / `eval` / `exec` / `xargs` / `env` / `find` 等二级
  解释器时，一律 fail-closed；
- 否则要求 `shell_write_targets` 提取到的写入目标非空且全部落在 claim 内；提取不到
  目标同样拒绝。

claim 模式下的 shell 不是通用执行通道。没有 claim 时，shell 仍受 `allow_shell` /
`allow_unsandboxed_shell` / 沙箱约束。

`download` 由外部下载器决定落盘路径，claim 无法静态校验，因此在 claim 模式下
直接 fail-closed；没有 claim 时它不写 mutation journal，宿主需要自行审计下载产物。

## 路径守卫（Windows 语义）

工作区可写，所以路径判定按「被写的一方能改路径」来做：

- **reparse point**：`FileType::is_symlink()` 在 Windows 上只认 `IO_REPARSE_TAG_SYMLINK`，
  junction 的 tag 是 `IO_REPARSE_TAG_MOUNT_POINT`，会被当成普通目录放行。判定统一走
  `tools::is_reparse_point`（`is_symlink()` 或 `FILE_ATTRIBUTE_REPARSE_POINT`），
  读写、checkpoint、journal、会话快照、设置、记忆路径、peer 信任库等入口共用这一处规则。
- **备用数据流**：`foo.txt:stream` 的 `Component::Normal` 里带 `:`，落盘时是同一文件的另一条流；
  `normalize_relative` 见到就拒绝（合法 Windows 文件名不含 `:`，盘符走 `Component::Prefix`）。
- **大小写**：NTFS 大小写不敏感，`Path::starts_with` 逐字节比较会让 forbid 列表与 claim 范围
  被大小写绕过。`tools::starts_with_ci` / `strip_prefix_ci` 按组件做 ASCII 大小写无关比较
  （不做 Unicode 折叠）。

## 快照与回滚

- checkpoint 快照先逐段拒绝符号链接与 junction 祖先，再以 cap-std `Dir` + `FollowSymlinks::No`
  读取；最终路径是符号链接或 junction 时跳过。单文件上限 8 MiB，超限 fail-closed，不会把大文件
  静默记成“不存在”。
- mutation journal 的备份与回滚同样走 cap-std；路径与备份文件名都只接受单段归一化
  名称，回滚拒绝符号链接与 junction 父目录。

## 子进程环境

`bash`、`subagent-run`、MCP/supervisor 与 git checkpoint 的子进程 spawn 前统一
`env_clear`，只透传路径、临时目录、locale 与 Windows 进程启动所需的宿主变量；
`OPENAI_API_KEY` 等 provider 凭据不再被任何工具子进程继承。需要额外变量的调用方
必须显式传入（`ProcessSpec.env` 或 `SubagentProcessConfig::with_env`）。

## 远程执行面

- 非 loopback 监听必须配置非空 bearer token，否则 `RemoteServer::bind` 直接拒绝启动。
- 带 `Origin` 的请求一律 `403`：本协议没有浏览器客户端，避免任意网页通过
  DNS rebinding / no-cors 触发本机 `remote-exec`。
- `exec_workspace_root` 的任务/作用域目录名拒绝 `.git`、`.agent` 与 Windows 设备名
  （`CON`、`NUL`、`COM1` 等），防止把子 agent 的 workspace 指到仓库 hooks 或控制目录。

## 已知待补

- git journal 的 `backup` 字段还没有完整性校验。
- 控制面文件（write journal、租约、会话库快照、记忆快照与归档）现在都带 SHA-256 摘要，
  缺失或不符即拒绝读取；但摘要是**无密钥**的，能发现损坏与改动，挡不住有 workspace 写权限的一方
  重算摘要。把信任根移出 workspace（宿主持有的密钥或外部锚点）仍是未做的结构项。
