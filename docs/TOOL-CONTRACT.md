# 工具契约与 schema 规范化

`ToolSpec` 是宿主和模型之间的纯数据契约：名字、说明、是否只读、可选输入 schema。
运行时权限不在这里声明，由 `permissions.rs` 的 `ToolPolicy` / `WriteClaim` 决定。

## 发送前的规范化

所有协议适配（OpenAI Chat/Responses、Bedrock、Anthropic、Gemini）都走
`openai::tool_schemas`，它对每个工具调用 `ToolSpec::normalized_input_schema()`：

1. 显式 `input_schema` 必须是 JSON object；数组、字符串等根类型回退为空对象。
2. 根 `type` 缺省补 `"object"`；显式非 `"object"` 回退为空对象。
3. `properties` 缺失或不是对象时补 `{}`。
4. `required` 只保留全字符串数组；含非字符串项时整段丢弃，避免把坏约束发给模型。
5. 没有显式 schema 的内置工具按名字给最小参数契约；未知动态工具给空对象。

规范化只保证“模型能收到合法对象”，不猜测业务必填项。动态 MCP 工具应自己声明
完整 schema；没有声明时模型只能发空参数，执行侧仍会按工具实现校验。

## 内置工具家族

| 家族 | 工具 | 写权限 |
| --- | --- | --- |
| 文件 | `read_file` / `write_file` / `search_code` / `trit_search` / `glob` | `write_file` 需 `--allow-write` |
| 进程 | `bash` | 需 `--allow-shell`；写入受 `WriteClaim` 约束 |
| 浏览器 | `browser` / `download` | 宿主能力，按配置启用 |
| 上下文 | `context_search` / `context_add` / `context_read` | `context_add` 改动态尾 |
| 记忆 | `memory_add` / `memory_remove` / `memory_search` / `memory_list` | 增删需 `--allow-write`；Secret 默认不返回 |
| 批处理 | `tools_batch` | 只允许只读工具 |
| 完成声明 | `complete_subtask` | 只提交证据，不直接改文件 |

## 契约检查

`validate_tool_specs(&[ToolSpec])` 报告三类问题：

- 空名字；
- 重名（按名字精确比较）；
- 显式 schema 根不是 object，或 `type` 不是 `"object"`。

检查只报告、不改目录；`trit-host diagnostics` 把它放进 `tool_contract` 并写 warning。
`default_tools()` 必须保持 0 错误，新增工具时同步 `TOOL_CAPABILITIES` 静态目录。

## 测试

- `provider.rs` 单测：显式 schema 补 `type`/`properties`、坏 `required` 丢弃、非对象根回退、
  内置 `read_file`/`complete_subtask` 参数契约、空名/重名/坏 schema 检查。
- `diagnostics_cli.rs`：默认报告 `tool_contract.count == 17`、`errors == []`。
- `openai.rs`：动态工具 schema 往返、未知工具 fail-closed 仍保持不变。
