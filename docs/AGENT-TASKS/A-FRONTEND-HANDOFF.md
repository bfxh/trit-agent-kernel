# 任务：前端接入交接包（能力门禁 + 三态渲染）

> 状态：**交接包已就绪，前端尚未接入**。内核侧实现与 golden 已完成；前端拿本包即可实现，
> 不需要读内核源码反推能力。验收由 `frontend_contract` / `frontend_scale` 与
> `docs/fixtures/frontend/` 的 golden 共同判定。
>
> 契约正文见 [FRONTEND-CONTRACT.md](../FRONTEND-CONTRACT.md)；事实来源仍是代码与测试，
> 文档与代码冲突时先修错误的一方。

## 级别与当量

**A**。预计 1–2 天，可与其它批次并行：这是前端集成任务，不修改内核安全边界，也不引入
新的授权模型。S 级的四条硬门槛不适用于本任务；本包的独立 oracle 是“示例 + golden +
前端本地复现”，不是第二套安全实现。

## 起点

- 仓库：`bfxh/trit-agent-kernel`
- 分支：从派发当天的 `main` 新开；起点 SHA 写进 PR 描述。
- 环境：Rust 1.88+（根 `rust-toolchain.toml` 默认 stable）；前端技术栈由前端仓决定。
- 必读：
  - [FRONTEND-CONTRACT.md](../FRONTEND-CONTRACT.md)：不变量、数据模型、判定顺序、组规则、设置项。
  - [STARTUP-AND-GAME-MODE.md](../STARTUP-AND-GAME-MODE.md)：启动与游戏模式，前端不得越权拉起。
  - [RESPONSIBILITY.md](../RESPONSIBILITY.md)：锁住后通知谁、升级时限。
  - [RIGHTS.md](../RIGHTS.md)：UI 与品牌层边界。
- 可执行参考：
  - `crates/trit-host/src/frontend_compat.rs`：`FeatureGate` / `FrontendCapabilities` / `GateReport` 的公开 API。
  - `crates/trit-host/examples/frontend_gate.rs`：生成能力矩阵或 GateReport。
  - [docs/fixtures/frontend/](../fixtures/frontend/)：能力表、请求、golden 报告。
  - `crates/trit-host/tests/frontend_contract.rs`、`frontend_scale.rs`：契约与高压基线。

## 交互宿主入口（api_level 3）

本包同时覆盖 [INTERACTIVE-HOSTING.md](../INTERACTIVE-HOSTING.md) 的宿主侧接入。四项能力
（`turn.assistant_text`、`turn.stream`、`turn.cancel`、`permission.interactive`）全部
`min_api_level=3`，是否渲染一律以 `GateReport` 为准：

- `turn.assistant_text` 开启才显示模型自然语言回复；`turn.stream` 开启才做增量打字机，
  关闭时等 `Proposal.text` 一次性渲染。两者都不参与完成裁决。
- `turn.cancel` 开启才显示"停止"；宿主必须把停止接到 `AgentHost::with_cancel` 的令牌上，
  并保证令牌真的能被触发——没有可靠入口就不要开这个能力。
- `permission.interactive` 开启才显示审批卡片；前端需常驻应答线程消费 `PendingApproval`
  （`call_id` / `tool` / `command` / `paths` / `read_only`）并回 `answer(bool)`，超时按
  `on_timeout`（默认拒绝）。把同一枚取消令牌交给 `ChannelApprover::with_cancel`，
  用户点“停止”时审批等待也会立即收口。没有审批通道时不得把 `Ask` 渲染成自动放行。

## 目标（每条可被命令判真假）

- **G1 真实上报**：启动时上报真实的 `api_level` 与已实现入口集合（`FrontendCapabilities`）；
  不从内核能力表反推，不谎报未实现的入口。
- **G2 先取报告再渲染**：调用 `FeatureGate::kernel_defaults()` 的 `resolve` 取 `GateReport`，
  再渲染导航 / 命令面板 / 快捷键提示；`visible=false` 的能力一律不出现。
- **G3 三态与组**：`enabled` 可调用；`disabled` 显示为关闭/可开启；`locked` 隐藏并在诊断页
  给出原因。组内任一成员 `locked` 时整组隐藏，不做空壳页。
- **G4 通知路由**：`notices` 按 `owner` 路由；`owner=frontend` 的缺口通知前端维护者，
  不向普通用户刷内部错误；同一 `feature + reason.code` 在进程内去重。
- **G5 设置项**：按 [FRONTEND-CONTRACT.md §10](../FRONTEND-CONTRACT.md) 实现
  `startup.*`、`concurrency.*` 等设置；内核不写注册表，前端负责持久化与失败回退。
- **G6 对拍**：用 golden fixtures 复现 `GateReport`，并跑通契约/高压测试。

## 验收（可复算）

```bash
# 0) 一键跑完下面的契约、高压、golden 与交互能力检查
bash scripts/frontend-contract-check.sh

# 1) 内核契约 + 高压/交叉/混沌基线
cargo test -p trit-host --test frontend_contract
cargo test -p trit-host --test frontend_scale
cargo test -p trit-host --test turn        # 取消收口
cargo test -p trit-host permissions        # 交互权限应答通道

# 2) 当前内核能力矩阵（前端据此生成能力表）
cargo run -q -p trit-host --example frontend_gate -- --matrix

# 3) 按 golden 输入生成报告并结构等价对拍（差异打印首个路径，退出非 0）
cargo run -q -p trit-host --example frontend_gate -- \
  --capabilities docs/fixtures/frontend/capabilities.json \
  --request docs/fixtures/frontend/gate-request.json \
  --verify docs/fixtures/frontend/gate-report.golden.json

# 4) 期望：features / groups / notices 与 gate-report.golden.json 完全一致；
#    对象键顺序不参与比较，数组顺序参与。
```

前端的验收必须包含：

- 前端实际渲染结果：`locked` 不出现在普通导航；`disabled` 显示为关闭；组隐藏。
- 前端本地实现的 GateReport 与 golden 逐字段一致；不得只“看起来一样”。
- 至少一份真实前端启动截图或 DOM/组件树导出，证明 `visible=false` 的入口没有出现。

## 独立 oracle

- `frontend_gate` 示例 + `docs/fixtures/frontend/gate-report.golden.json` 是独立于前端实现的
  第二证据；前端不能通过“调用内核的 UI 常量”自证。
- 对同一输入跑两次，JSON 必须相同；若前端自己实现了判定逻辑，必须与 Rust 门禁逐字段对拍。
- 随机图/随机开关的性质测试在 `frontend_scale.rs`；前端可以复用它生成的前端能力子集，
  但不得修改期望值。

## 性质 / 不变量

- `locked ⇒ !visible`，且至少有一条原因。
- `enabled ⇒ 所有 requires 都 enabled`。
- `group.visible ⇒ 组内没有 locked 成员`；用户主动 `disabled` 不算阻塞。
- 前端不认识的能力不进入报告，不扩展出幽灵条目。
- 同一输入（能力表 + 请求）必须产生确定的 JSON；不允许依赖 HashMap 迭代顺序。
- `enable` 不能绕过 `frontend_feature_missing` / `frontend_api_too_old`。

## 性能预算

- 内核侧：1500 能力链 resolve < 10s（debug 测试上限）；前端渲染另按 60fps 预算。
- 前端：首屏渲染不等待每个能力单独探测；一次取 `GateReport`，再批量渲染。

## 禁区

- 不修改 `FeatureSpec` 的 id、`min_api_level`、依赖、owner 语义或原因码字符串。
- 不猜默认值；不把 `locked` 显示为可用；不把 `notices` 当普通用户错误。
- 不替代工具权限、沙箱、工作区 ACL；能力门禁只决定入口可见性。
- 不写注册表、不替用户改系统设置；自启动由前端/安装器负责。
- 不在前端硬编码内核能力清单；以 `--matrix` / `GateReport` 为准。

## 失败回退

- 契约不匹配：锁住并通知 owner；不降级成“可能能用”。
- 组内任一成员锁住：整组隐藏；不先打开面板再逐个探测。
- 旧前端：按 `api_level` 锁住；不静默全开，也不弹窗扫射。
- 设置损坏：fail-closed，用默认值并提示一次；不静默清空用户设置。

## 交付物

- 前端代码：能力上报、GateReport 消费、三态渲染、组 fail-closed、通知路由、设置项。
- 能力表：从 `--matrix` 生成，不手抄。
- 对拍记录：golden 报告的实际输出；契约/高压测试命令与退出码。
- 回退说明：锁住/回退时用户看到什么、owner 收到什么。

## 相关交接包

- 交互模型与会话状态面板（双模型分工、消息着色、提醒分级、回看）：
  [B-INTERACTION-MODEL-HANDOFF.md](B-INTERACTION-MODEL-HANDOFF.md)。
