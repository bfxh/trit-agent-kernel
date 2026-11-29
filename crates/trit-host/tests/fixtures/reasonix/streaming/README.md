# Recorded streaming fixtures

这些是 **真实录制** 的 DeepSeek OpenAI-compatible SSE 响应，不是手写样例。

- 来源：`1012905/DeepSeek-Reasonix-rs`，`studio` 分支，提交 `5edbda1a71e2cd8acd5cfdf2d7f1f2c5462f4dd9`；`deepseek_stream_tool_call.sse`
  为 2026-11-30 从 `https://api.deepseek.com/chat/completions` 现场录制（模型 `deepseek-v4-pro`）。
- 原始路径：`internal/model/openai/testdata/deepseek_stream_stop.sse`、`deepseek_stream_length.sse`；
  第三份的请求体保存在同目录 `deepseek_stream_tool_call.request.json`。
- 许可：上游为 MIT；保留原始内容，不做字段改写。
- 用途：验证 SSE 解码、文本 delta 累积、finish_reason、usage 解析与 `[DONE]` 终止。
- `deepseek_stream_stop.sse`：正常 `stop`，文本为 `Hello there, how are you?`。
- `deepseek_stream_length.sse`：`length` 截断，文本为 `1, `。
- `deepseek_stream_tool_call.sse`：真实流式工具调用，`finish_reason=tool_calls`，分段参数拼成
  `bash` 的 `{"command": "echo hi"}`；同时带 `reasoning_content` 与最终 usage。
- 更新规则：真实录制文件只增不改；契约变化用新版本 fixture，并保留旧文件。
