# Reasonix wire 回放

`ReasonixWireProvider` 把录制的 Reasonix `eventwire` 事件流还原成宿主模型步，接到现有
provider / 工具循环。它只回放**模型提议**；工具仍由宿主执行。

## 输入

`--wire` 支持三种形态，自动识别：

- JSON 数组：`[{"kind":"text",...}, ...]`
- JSONL：逐行一个事件（空行与 `#` 注释跳过）
- `WireFixture` 外壳：`{"version":1,"payload":{...}}`，数组条目和单行 JSONL 都可带壳

单个跨行 JSON 对象也接受。版本不是 `1` 时失败关闭。

## 步切分

一次 `Provider::complete` 读一段事件：

1. 从当前位置开始累计 `text` / `message` / `reasoning`；
2. `tool_dispatch` 经真实工具目录映射成 `ToolRequest`（`complete_subtask` 映射成
   `ClaimRequest`）；
3. 遇到 `tool_result`（上一步的录制结果）或 `turn_done` 结束本步；
4. 没有 `turn_done` 时，新的 `turn_started` 作为下一步边界。

`tool_result` 只定位边界，不重放录制输出。`tool_dispatch` 会在宿主里重新执行，因此
写操作仍需要 `--allow-write`，hook / write claim / read-only 策略照常生效。

`tool_dispatch` 的参数按 OpenAI 工具调用形状解析：

- `read_file` → `paths`
- `write_file` → `paths` + `content`，`read_only=false`
- `bash` → `command`，忽略模型自报的 `read_only`
- `context_search` / `context_add` / `context_read` → 对应上下文请求
- `complete_subtask` → `completion`
- 目录外工具 → 失败关闭

## 用量与缓存信号

`usage` 事件映射到 `HostUsage`；`cacheDiagnostics` 映射到 `PrefixSignal`。`tool_result`
之后连续的 `usage` 会先归入刚结束的一步；仍然没有 usage 的步标记 `estimated=true`，不伪造
精确用量。

## CLI

```bash
trit-host run --task "..." --workspace . \
  --provider reasonix-wire --wire events.json --allow-write
```

`--wire` 只能与 `--provider reasonix-wire` 同用；`--script` 与该 provider 互斥。MCP 动态
工具会一并进入映射目录；`--skill` 的 `tools` 白名单仍会过滤内置目录。

## 测试

- `tests/reasonix_wire.rs`：44 项，覆盖事件格式、工具映射、步切分、usage/prefix、取消 / 失败关闭与 `ProviderModel` 映射。
- `tests/wire_cli.rs`：12 项进程级用例，覆盖 JSONL / fixture 输入、写权限、hooks、技能只读 / 白名单、多步执行、步数上限与完成声明。

## 边界

- 只做同步 `complete`，不产生流式增量；需要流式时使用 `openai` / `provider_stream`。
- 不按 `ProviderRequest` 重新编排请求，也不改写录制里的工具参数。
- `turn_done` 视为本轮回放终止；其后的帧不再读取，下一次调用直接报耗尽。
- 事件流走完后的下一次调用返回错误，由 `--max-steps` / 宿主步数上限收口。
