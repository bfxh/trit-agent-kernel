# 模型协议适配

同一份 `ProviderRequest` / `ProviderResponse`，通过协议层适配不同模型厂商的 HTTP 形状。
协议差异只集中在 `crates/trit-host/src/protocol.rs`：端点、认证头、请求体、响应解析、流式事件。

## 1. 支持的协议

| `--protocol` | `--provider` | 端点 | 认证头 |
| --- | --- | --- | --- |
| `openai-chat`（默认） | `openai` | `{base}/chat/completions` | `Authorization: Bearer <key>` |
| `deepseek-chat` | `deepseek` | `{base}/chat/completions`（默认 `https://api.deepseek.com`） | `Authorization: Bearer <key>` |
| `dashscope-chat` | `dashscope` | `{base}/chat/completions`（默认 `https://dashscope.aliyuncs.com/compatible-mode/v1`） | `Authorization: Bearer <key>` |
| `openai-responses` | `openai` | `{base}/responses`（base 默认 `https://api.openai.com/v1`） | `Authorization: Bearer <key>` |
| `azure-openai` | `azure` | `{host}/openai/deployments/{deployment}/chat/completions?api-version=...` | `api-key: <key>` |
| `bedrock-converse` | `openai` + `--protocol` | `{base}/model/{model}/converse`（流式 `/converse-stream`；base 默认 `https://bedrock-runtime.{region}.amazonaws.com`） | `Authorization: Bearer <AWS_BEARER_TOKEN_BEDROCK>`，或有 AK/SK 时 SigV4 |
| `vertex-generate-content` | `openai` + `--protocol` | `{base}/models/{model}:generateContent`（base 默认 `https://{loc}-aiplatform.googleapis.com/v1/projects/{project}/locations/{loc}/publishers/google`） | `Authorization: Bearer <access token>` |
| `anthropic-messages` | `anthropic` | `{base}/v1/messages`（base 带 `/v1` 不重复） | `x-api-key: <key>` + `anthropic-version: 2023-06-01` |
| `gemini-generate-content` | `gemini` | `{base}/v1beta/models/{model}:generateContent`（流式 `:streamGenerateContent?alt=sse`） | `x-goog-api-key: <key>` |

别名：`openai`、`chat-completions`；`deepseek`、`deepseek-chat`、`deepseek-reasoner`；
`dashscope`、`bailian`、`aliyun`、`qwen`；
`openai-responses`、`responses`、`v1-responses`；`azure`、`azure-openai`、`azure-chat`；
`bedrock`、`bedrock-converse`、`aws-bedrock`；`vertex`、`vertex-ai`、`google-vertex`；
`anthropic`、`claude`；`gemini`、`google`、`generate-content`。

`openai-responses` 不参与 base_url 推断：同一个 `api.openai.com` 既能走 Chat 也能走
Responses，猜错会静默换掉请求形状，必须显式指定（`--provider openai --protocol openai-responses`）。
Bedrock / Vertex 的 base 主机名可推断（`bedrock-runtime` / `aiplatform.googleapis.com`），
但 `--provider` 列表里没有这两个名字，仍要配 `--protocol` 或 `TRIT_PROTOCOL`。

## 2. 环境变量

通用变量优先，其次才是厂商前缀：

| 用途 | 通用 | OpenAI | DeepSeek | DashScope | Azure | Bedrock | Vertex | Anthropic | Gemini |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| API key | `TRIT_API_KEY` | `OPENAI_API_KEY` | `DEEPSEEK_API_KEY` | `DASHSCOPE_API_KEY` | `AZURE_OPENAI_API_KEY` | `AWS_BEARER_TOKEN_BEDROCK` | `VERTEX_ACCESS_TOKEN`（或 `GOOGLE_ACCESS_TOKEN`） | `ANTHROPIC_API_KEY` | `GEMINI_API_KEY` |
| 模型 | `TRIT_MODEL` | `OPENAI_MODEL` | `DEEPSEEK_MODEL` | `DASHSCOPE_MODEL` | `AZURE_OPENAI_MODEL`（deployment 名） | `BEDROCK_MODEL` | `VERTEX_MODEL` | `ANTHROPIC_MODEL` | `GEMINI_MODEL` |
| 端点 | `TRIT_BASE_URL` | `OPENAI_BASE_URL` | `DEEPSEEK_BASE_URL` | `DASHSCOPE_BASE_URL` | `AZURE_OPENAI_BASE_URL`（必填） | `BEDROCK_BASE_URL` | `VERTEX_BASE_URL` | `ANTHROPIC_BASE_URL` | `GEMINI_BASE_URL` |
| API 版本 | — | — | — | — | `AZURE_OPENAI_API_VERSION`（默认 `2024-10-21`） | — | — | — | — |

Bedrock 额外的凭据/区域变量：

| 用途 | 变量 |
| --- | --- |
| 签名密钥 | `AWS_ACCESS_KEY_ID` + `AWS_SECRET_ACCESS_KEY`（可选 `AWS_SESSION_TOKEN`） |
| 区域 | `BEDROCK_REGION`（或 `AWS_REGION`，默认 `us-east-1`） |

Vertex 额外的变量：

| 用途 | 变量 |
| --- | --- |
| 项目 | `VERTEX_PROJECT`（或 `GOOGLE_CLOUD_PROJECT`），base 未被覆盖时必填 |
| 区域 | `VERTEX_LOCATION`（或 `GOOGLE_CLOUD_LOCATION`，默认 `us-central1`） |

- `TRIT_PROTOCOL` 可强制协议（优先级高于 `--provider` 推断与 base_url 推断）。
- 没显式指定协议时按 base_url 主机推断：含 `deepseek` → DeepSeek Chat；含 `dashscope` 或
  `bailian` → DashScope Chat；含 `openai.azure.com` → Azure OpenAI；含 `bedrock-runtime` →
  Bedrock Converse；含 `aiplatform.googleapis.com` → Vertex；含 `anthropic` →
  Anthropic Messages；含 `generativelanguage.googleapis.com` → Gemini；其他（含自建网关）→
  OpenAI Chat。
- Azure 的 `AZURE_OPENAI_BASE_URL` 没有默认值（resource 名因账号而异），缺了直接失败并说明
  该配哪个变量；base 里若已带 `api-version=` 则以它为准，不再追加。
- Bedrock 的凭据二选一：有 `AWS_BEARER_TOKEN_BEDROCK`（或 `TRIT_API_KEY`）走 Bearer；
  否则必须同时给 `AWS_ACCESS_KEY_ID` + `AWS_SECRET_ACCESS_KEY`，缺任一项都直接失败。
- Vertex 的 `VERTEX_PROJECT` 是路径的一部分：base 没被 `VERTEX_BASE_URL` / `TRIT_BASE_URL`
  覆盖时必填，否则会拼出 `/projects//locations`，因此在取凭据之前就 fail closed。
- 缺 key 或 model 一律 fail closed，报错里点明该配哪个变量，**不会**回落到别家凭据。

## 3. 用法

```bash
# OpenAI（默认）
trit-host run --task "fix the bug" --workspace . --provider openai

# Anthropic Messages
ANTHROPIC_API_KEY=... ANTHROPIC_MODEL=claude-sonnet-4-5 \
  trit-host run --task "fix the bug" --workspace . --provider anthropic

# Gemini
GEMINI_API_KEY=... GEMINI_MODEL=gemini-2.5-pro \
  trit-host run --task "fix the bug" --workspace . --provider gemini

# DeepSeek（默认端点 https://api.deepseek.com，OpenAI 兼容）
DEEPSEEK_API_KEY=... DEEPSEEK_MODEL=deepseek-chat \
  trit-host run --task "fix the bug" --workspace . --provider deepseek

# 阿里百炼 DashScope（OpenAI 兼容端点，base 自带 compatible-mode/v1）
DASHSCOPE_API_KEY=... DASHSCOPE_MODEL=qwen-plus \
  trit-host run --task "fix the bug" --workspace . --provider dashscope

# OpenAI Responses API：同一套 OPENAI_* 凭据，协议必须显式选
OPENAI_API_KEY=... OPENAI_MODEL=gpt-5 \
  trit-host run --task "fix the bug" --workspace . --provider openai --protocol responses

# Azure OpenAI：base 必填，model 填 deployment 名
AZURE_OPENAI_BASE_URL=https://myres.openai.azure.com \
AZURE_OPENAI_API_KEY=... AZURE_OPENAI_MODEL=my-gpt4o-deploy \
  trit-host run --task "fix the bug" --workspace . --provider azure

# AWS Bedrock：Bearer（API key）或 AK/SK 走 SigV4，model 是 modelId
AWS_BEARER_TOKEN_BEDROCK=... BEDROCK_REGION=us-east-1 \
BEDROCK_MODEL=anthropic.claude-3-5-sonnet-20240620-v1:0 \
  trit-host run --task "fix the bug" --workspace . --provider openai --protocol bedrock

# 同上，但用长期 AK/SK 签名（不需要 Bearer）
AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... BEDROCK_MODEL=... \
  trit-host run --task "fix the bug" --workspace . --provider openai --protocol bedrock

# Google Vertex AI：project 必填，token 是 OAuth access token
VERTEX_PROJECT=my-project VERTEX_LOCATION=us-central1 \
VERTEX_ACCESS_TOKEN=... VERTEX_MODEL=gemini-2.5-pro \
  trit-host run --task "fix the bug" --workspace . --provider openai --protocol vertex

# 自建 OpenAI 兼容网关；显式固定协议
TRIT_API_KEY=... TRIT_MODEL=my-model TRIT_BASE_URL=https://gw.internal/v1 \
TRIT_PROTOCOL=openai-chat trit-host run --task "..." --workspace .

# 只给 base_url，让协议按主机推断
TRIT_API_KEY=... TRIT_MODEL=claude-x TRIT_BASE_URL=https://api.anthropic.com \
  trit-host run --task "..." --workspace .
```

`plan-exec` 同样支持 `--provider openai|deepseek|dashscope|azure|anthropic|gemini` 与 `--protocol`。

## 4. 请求体差异

以 OpenAI Chat 请求体为中间态再转换，避免多份 prompt 构造各自漂移：

- OpenAI / DeepSeek / DashScope / Azure：`messages[{role:system},{role:user}]`，
  `tools[].type=function`，`tool_choice=auto`，流式用 `stream: true` 与
  `stream_options.include_usage`（仅 `openai-chat`）。
- Responses：顶层 `instructions`（system）+ `input[{role:user,content[{type:input_text}]}]`，
  `tools` 摊平成 `{type,name,description,parameters}`（没有 `function` 包一层），
  `max_output_tokens`，流式 `stream: true`，档位走 `reasoning.effort`。
  Responses 没有 `messages`，也没有 `max_tokens` 字段。
- Anthropic：顶层 `system` 字符串 + `max_tokens`（必填，默认 4096）+ `messages[0].content[0].type=text`，
  `tools[].input_schema`，`tool_choice: {"type":"auto"}`，流式用 `stream`。
- Bedrock Converse：`system[{text}]` + `messages[{role,content:[{text}]}]`，
  `toolConfig.tools[].toolSpec{name,description,inputSchema:{json}}`，
  `toolConfig.toolChoice.auto={}`，`inferenceConfig.maxTokens`；**没有** `stream` 字段
  （流式是另一套二进制 `/converse-stream`，见 §5）。
- Vertex：请求形状与 Gemini 完全一致（`systemInstruction` / `contents` /
  `tools[].functionDeclarations` / `toolConfig`），只有端点与鉴权不同。
- Gemini：`systemInstruction` + `contents[0].parts[0].text`，
  `tools[0].functionDeclarations[].parameters`，`toolConfig.functionCallingConfig.mode=AUTO`，
  流式走 `:streamGenerateContent?alt=sse`。

`complete_chat`（交互回复、检测、判官这类纯文本补全）只有 OpenAI Chat 形状：它会先
`protocol::convert_chat_body` 转成协议原生结构再发，否则 Anthropic / Gemini 端点会直接 400。

## 5. 响应与流式

| 协议 | 工具调用表示 | usage 字段 | 流式事件 |
| --- | --- | --- | --- |
| OpenAI / Azure | `choices[0].message.tool_calls[].function` | `prompt_tokens` / `completion_tokens` / `prompt_cache_hit_tokens` | `delta` 增量 |
| Responses | `output[].type=function_call`（`call_id` / `name` / `arguments`） | `input_tokens` / `output_tokens` / `input_tokens_details.cached_tokens` | `response.output_text.delta` / `response.output_item.added` / `response.function_call_arguments.delta` / `response.completed` |
| Anthropic | `content[].type=tool_use`（`id` / `name` / `input`） | `input_tokens` / `output_tokens` / `cache_read_input_tokens` / `cache_creation_input_tokens` | `message_start` / `content_block_start` / `content_block_delta`（`text_delta`、`thinking_delta`、`input_json_delta`）/ `message_delta` / `message_stop` |
| Bedrock Converse | `output.message.content[].toolUse`（`toolUseId` / `name` / `input`） | `inputTokens` / `outputTokens` / `totalTokens` | 支持：`/converse-stream` 二进制帧（`:event-type`=`messageStart` / `contentBlockStart` / `contentBlockDelta` / `messageStop` / `metadata`，`reasoningContent` 映射推理） |
| Vertex | `candidates[0].content.parts[].functionCall`（无 id） | `usageMetadata`，同 Gemini | 同 Gemini（`:streamGenerateContent?alt=sse`） |
| Gemini | `candidates[0].content.parts[].functionCall` | `usageMetadata.promptTokenCount` / `candidatesTokenCount` / `cachedContentTokenCount` | 每个 SSE chunk 一个 JSON，含 parts 与 finishReason |

所有协议都把工具调用归一成 OpenAI `message.tool_calls` 后复用同一份 `parse_message`：
`read_file` / `write_file` / `bash` / `context_*` 的语义与 `complete_subtask` 的完成声明
在全部协议下完全一致。

usage 映射口径：
- Responses：`prompt = input_tokens`，`completion = output_tokens`，
  `cache_hit = input_tokens_details.cached_tokens`，`cache_miss = prompt - cached`。
- Anthropic：`prompt = input + cache_read + cache_creation`，`cache_hit = cache_read`，
  `cache_miss = input + cache_creation`。
- Gemini：`prompt = promptTokenCount`，`cache_hit = cachedContentTokenCount`，
  `cache_miss = prompt - cached`。
- Bedrock：`prompt = inputTokens`，`completion = outputTokens`；Converse 的 usage 不暴露
  缓存命中，`cache_hit = 0`、`cache_miss = prompt`，不编造命中率。
- Vertex：与 Gemini 同口径（读 `usageMetadata`）。
- 缺 usage 字段时标 `estimated: true`，下游按估算处理，不当精确值结算。

Responses 的 `output[]` 通常同时有文本、`function_call` 和 `reasoning` item，
不能假设文本一定在 `output[0].content[0]`；解析时按 `type` 分派，
文本拼 `output_text`，推理取 `reasoning.summary[].text`。

推理/思考文本的采集在非流式与流式两条路上是对称的，落到 `ProviderResponse.reasoning`
并写进 session 台账：Anthropic 取 `content[].type=thinking` 块与流式 `thinking_delta`，
Gemini/Vertex 按 `part.thought == true` 分流，OpenAI 兼容层优先 `reasoning_content`
再退 `reasoning`（含 `content[]` 里带 `type` 的块数组），Bedrock 取 `reasoningContent`。
只有推理、没有文本与工具调用的回复不算「空提议」，否则纯思考模型会被宿主判空后丢弃。

### 模型身份核验

网关可能在响应里自报另一个模型（`gpt-4o` 请求回来 `gpt-4o-mini`）。传输层在解析完
响应体后核对请求名与自报名，不一致即 fail closed，报 `模型身份不一致` 并同时点名两侧：

- 判定在 `OpenAiProvider::complete`、`complete_stream`、`complete_chat` 三处，即「请求名与
  响应体同时在场」的唯一位置；`parse_body` 一类纯解析函数不做核验（拿不到请求名）。
- 放行条件只有两种：完全同名，或自报名是「请求名 + `-` + 数字开头的 `[0-9.-]` 后缀」
  （厂商按快照日期回名，如 `claude-sonnet-4-5` → `claude-sonnet-4-5-20250929`）。
  `-mini`、`-turbo-latest`、空的 `-` 后缀、以及反向（请求快照名、回笼统名）都判红。
- 流式额外查同一条流内的漂移：分片自报名变化即判红，不需要对照请求名。
- 响应不带自报名 = 无从核验：放行但不算证明，绝不拿请求名反推一个「已核验」结论。
- Azure 不判：`model` 字段照写，但真正决定模型的是 deployment 路径，deployment 名
  与底层模型名按设计不同（见第 7 节）。Bedrock 的响应体根本没有模型名（在请求 URL 上），
  因此这条路只能停留在「无从核验」。
- `-latest` 这类滚动别名是已知代价：网关回具体快照名（`claude-3-5-sonnet-latest` →
  `claude-3-5-sonnet-20241022`）会判红。这是有意的——滚动别名正是「静默换模型」最常见的
  入口。要用别名就在请求里钉死快照名，或给这条路由配 Azure 式部署名。

### 原始 chat 路径（`complete_chat`）

MCP sampling、会话判官、检测器循环都走 `complete_chat`，它们请求的是**自己的档位名**
（`DetectorConfig.model`、MCP 服务端自报的 hint），不是 provider 的主模型名。因此：

- 核验基准取请求体里的 `model`；body 没写或写成空白才回落到 `config.model`。
  取错基准会双重失效：判官被换成主模型看不出来，主模型正常跑又天天误报。
- Bedrock / Gemini / Vertex / Azure 四家的模型名只认请求 URL（`/model/{id}/converse`、
  `/models/{id}:generateContent`、`/openai/deployments/{id}/...`），转换函数会把 body 的
  `model` 丢掉。调用方另指一个名字时，请求会照配置那个模型打完、返回体形状完全正常，
  事后无从分辨——所以这条在**发出前**就 fail closed（`模型身份不一致：… 只认请求 URL …`），
  而不是替调用方决定用哪个模型。由请求体定模型的协议（OpenAI Chat 系、Responses、
  Anthropic Messages）不受此限制。
- 别名 `TRIT_MODEL_ALIASES` 只在 `from_env` 建配置时展开一次，`complete_chat` 不重复展开：
  把档位名（`fast`）直接送进这条路径会判成换模型。报错两侧都点名，按提示改成真实模型名。

### 已知盲区

- **Bedrock 的 `/converse-stream` 没有可对照的自报值**：二进制事件帧里不带模型名
  （`bedrock_stream.rs` 全程不碰 model 字段），非流式 `converse` 同理。这条路的
  「身份一致」无法从响应侧证明——即使网关按 URL 的 modelId 回了别的模型。
  可选的替代证据只有请求侧（URL 由 `config.model` 拼出，属于同源自证，不算独立证据），
  所以这里保持「无从核验」并在 `complete_stream` 的 Bedrock 分支写明，不接一个恒为
  `None` 的核验调用冒充覆盖。

## 6. 推理强度

`TRIT_REASONING` 控制是否注入推理参数，`ReasoningMode::apply` 按协议写各自的字段：

| `TRIT_REASONING` | OpenAI Chat / Azure | DeepSeek Chat | DashScope Chat | Responses | Anthropic Messages | Bedrock | Vertex / Gemini |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `auto` | 不注入 | 不注入 | 不注入 | 不注入 | 不注入 | 不注入 | 不注入 |
| `off` | 不注入（无关闭字段） | `thinking:{"type":"disabled"}` | `enable_thinking:false` | 不注入（无关闭字段） | `thinking:{"type":"disabled"}` | 不注入 | `thinkingConfig.thinkingBudget:0` |
| `low` | `reasoning_effort:low` | `reasoning_effort:low` | `reasoning_effort:low` | `reasoning:{"effort":"low"}` | `thinking:{type:enabled,budget_tokens:1024}` | 不注入 | `thinkingBudget:1024` |
| `high` | `reasoning_effort:high` | `reasoning_effort:high` | `reasoning_effort:high` | `reasoning:{"effort":"high"}` | `budget_tokens:4096` | 不注入 | `thinkingBudget:4096` |
| `max` | `reasoning_effort:max` | `reasoning_effort:max` | `reasoning_effort:max` | `reasoning:{"effort":"high"}` | `budget_tokens:16384` | 不注入 | `thinkingBudget:16384` |
| `task`（默认） | 不注入 | 按任务打分自动选档 | 按任务打分自动选档 | 按任务打分自动选档 | 按任务打分自动选档 | 不注入 | 按任务打分自动选档 |

- `task` 只在有任务上下文的 `Provider::complete` 生效；`complete_chat` 走
  `ReasoningMode::without_task_context()`，一律落到 `off`。
- `Protocol::supports_reasoning_control()`：`openai-chat`、`azure-openai`、
  `bedrock-converse` 为 false（前两者没有关闭字段，Bedrock 的推理字段随模型而异）；
  其余为 true。不支持的协议在 `task` 下直接返回 `auto`。
- Bedrock 的推理开关因模型而异（Claude 走 `additionalModelRequestFields`），适配层不做
  猜测，一律不注入，避免把服务端不认的字段发出去被 400。
- Responses 的官方档位只有 `minimal` / `low` / `medium` / `high`：内部 `max` 归一成
  `high`，不会把服务端不认的 `max` 发出去。
- 百炼的 `enable_thinking` 优先级高于 `reasoning_effort`；部分 qwen3.5–3.8 系列默认开思考，
  想关必须显式 `off`。智谱 GLM（百炼内）的 `reasoning_effort` 取值依模型而异，
  `glm-5.3` 不支持关闭思考。

## 7. 边界

- DeepSeek 走 OpenAI Chat 兼容形状：`prompt_cache_hit_tokens` / `prompt_cache_miss_tokens`
  已按 DeepSeek 字段名识别；`deepseek-reasoner` 的 `reasoning_content` 会进
  `ProviderResponse.reasoning` 与 session 台账，但不回灌进下一轮上下文。
- DashScope 同样走 OpenAI Chat 兼容形状（`compatible-mode/v1`），但推理开关是非标准字段
  `enable_thinking`；OpenAI 官方端点没有等价字段，`off` 对它无效果。
- Gemini 的 function call 没有 id，适配层生成 `gemini-call-<n>`；会话与回执按该 id 对齐。
- Gemini 的 JSON Schema 子集比 OpenAI 窄：动态工具若用到 `additionalProperties` 等关键字，
  需要在上游 schema 里先降级，否则可能被服务端拒绝。
- Azure 的 `model` 字段仍会写入请求体，但真正决定模型的是 deployment 路径；
  deployment 名要填在 `AZURE_OPENAI_MODEL`（不是底层模型名）。
- Responses 的 `output[]` 顺序不稳定，文本/工具/推理三类 item 都可能出现；
  `arguments` 可能是字符串也可能是对象，两种都接受。
- Responses 的流式事件带 `event:` 行，但部分网关只发 `data:` JSON；解码器优先看
  `event`，缺失时退回 JSON 里的 `type` 字段。
- 流式只在显式调用 `complete_stream` 时启用；同步 `complete` 行为不变。
- Bedrock 的流式是二进制 event stream（`/converse-stream`），不是 SSE：`complete_stream`
  改走 `application/vnd.amazon.eventstream`，逐帧校验 prelude 与整帧 CRC32，单帧上限
  16 MiB；`Protocol::stream_decoder()` 仍对该协议 fail-closed，避免把 SSE 解码器误用上去。
- Bedrock 的 SigV4 只覆盖 `POST` + `content-type;host;x-amz-content-sha256;x-amz-date`
  （有 session token 时多一项）；AK/SK 由 `AWS_*` 环境变量读取，不落盘、不打印。
- Vertex 只接受现成的 OAuth access token（`VERTEX_ACCESS_TOKEN` / `GOOGLE_ACCESS_TOKEN`）；
  服务账号 JSON → JWT → token 交换尚未实现，长期运行需要外部刷新 token。
- Vertex 的 token 过期会以 401 形式返回，适配层把它当普通 provider error 抛出，不自动重试。
- 未知 `--protocol` 直接报错并列出支持项。

## 8. 检查

```bash
cargo test -p trit-host --test protocol       # 端点/请求体/响应/流式/错误映射
cargo test -p trit-host --test protocol_cli   # 误配 fail closed
cargo test -p trit-host --lib signing         # SigV4 时间戳/canonical/signature
```
