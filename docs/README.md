# 文档地图

这套文档按“谁需要做什么决定”拆分，不按代码目录拆分。代码与测试是能力事实的来源；文档负责解释边界、责任和升级路径。两者冲突时先修代码或文档中的错误一方，不能长期并存。

## 按角色阅读

| 角色 | 先读 | 再读 | 要回答的问题 |
| --- | --- | --- | --- |
| 用户 / 运维 | [STARTUP-AND-GAME-MODE.md](STARTUP-AND-GAME-MODE.md) | [RESPONSIBILITY.md](RESPONSIBILITY.md) | 开机后程序会动什么？游戏模式保留什么？出问题找谁？ |
| 前端 / 桌面开发者 | [AGENT-TASKS/A-FRONTEND-HANDOFF.md](AGENT-TASKS/A-FRONTEND-HANDOFF.md) | [FRONTEND-CONTRACT.md](FRONTEND-CONTRACT.md)、[STARTUP-AND-GAME-MODE.md](STARTUP-AND-GAME-MODE.md)、[RESPONSIBILITY.md](RESPONSIBILITY.md) | 内核更新而前端没跟上时，功能怎么锁？锁住后通知谁？ |
| 交互设计 / 会话面板 | [AGENT-TASKS/B-INTERACTION-MODEL-HANDOFF.md](AGENT-TASKS/B-INTERACTION-MODEL-HANDOFF.md) | [API-SESSION-LIBRARY.md](API-SESSION-LIBRARY.md)、[FRONTEND-CONTRACT.md](FRONTEND-CONTRACT.md) | 会话主库怎么固定与切换？状态、冲突、遗漏、回看各由谁负责？ |
| 上层组件开发者 | [LIBRARY-STACK.md](LIBRARY-STACK.md) | [RIGHTS.md](RIGHTS.md) | 引入哪些库？三进制原生库怎么用？哪些 API 不能碰？ |
| 维护者 / 仓库所有者 | [RESPONSIBILITY.md](RESPONSIBILITY.md) | [RIGHTS.md](RIGHTS.md)、[MERGE-POLICY.md](MERGE-POLICY.md) | 五类问题谁负责？批次怎么合？权益怎么分层？ |
| 智能体 / 模型 / 插件接入 | [AGENT-MODEL-MANIFEST.md](AGENT-MODEL-MANIFEST.md) | [FRONTEND-CONTRACT.md](FRONTEND-CONTRACT.md) | 谁负责哪一层？哪些是后端、前端、内核各自的义务？人类面板与智能体清单怎么分开？ |
| 交接 / 交付 | [DELIVERY.md](DELIVERY.md) | [GATE-CHAIN.md](GATE-CHAIN.md)、[AGENT-MODEL-MANIFEST.md](AGENT-MODEL-MANIFEST.md) | 谁在什么时候收到、读到、动过手？账本能不能续？派发前的三道门是否同时通过？ |
| 参与移植 / 合并的人 | [REASONIX-PORT-MATRIX.md](REASONIX-PORT-MATRIX.md) | [MERGE-POLICY.md](MERGE-POLICY.md)、[LIBRARY-STACK.md](LIBRARY-STACK.md)、[RIGHTS.md](RIGHTS.md) | Reasonix 哪些能力先移？每批验收什么？ |

## 最小引入集

- **任何上层组件**：只把 [LIBRARY-STACK.md](LIBRARY-STACK.md) 作为库引入入口。它包含依赖方向、三进制原生库规则、第三方库政策和新库准入模板。
- **需要做前端 / 桌面**：先拿 [AGENT-TASKS/A-FRONTEND-HANDOFF.md](AGENT-TASKS/A-FRONTEND-HANDOFF.md)（自包含任务包、验收命令、golden fixtures），再读 [FRONTEND-CONTRACT.md](FRONTEND-CONTRACT.md)。前端不得自行猜测内核能力，也不得从内核源码反推能力表。
- **需要发布商业版本**：再加 [RIGHTS.md](RIGHTS.md) 和 [MERGE-POLICY.md](MERGE-POLICY.md)。

## 文档状态

| 文档 | 状态 | 对应实现 |
| --- | --- | --- |
| [STARTUP-AND-GAME-MODE.md](STARTUP-AND-GAME-MODE.md) | 设计契约，桌面宿主待接入 | 内核不直接管理桌面进程 |
| [FRONTEND-CONTRACT.md](FRONTEND-CONTRACT.md) | 门禁库 + 交接包 + golden fixtures 已实现；桌面适配待接入 | `crates/trit-host/src/frontend_compat.rs` |
| [AGENT-TASKS/A-FRONTEND-HANDOFF.md](AGENT-TASKS/A-FRONTEND-HANDOFF.md) | A 级交接包已就绪；前端未接入 | `examples/frontend_gate.rs`、`tests/frontend_contract.rs` / `frontend_scale.rs` |
| [AGENT-TASKS/B-INTERACTION-MODEL-HANDOFF.md](AGENT-TASKS/B-INTERACTION-MODEL-HANDOFF.md) | B 级交接包：会话主库与库状态；状态机、路由、检测器、SSE 编码、HTTP/SSE 服务端、会话驱动、工具回合、落盘恢复均已实现 | `crates/trit-host/src/session_library.rs` |
| [API-SESSION-LIBRARY.md](API-SESSION-LIBRARY.md) | 接口契约与实现状态；仅 socket 传输与检测器模型调用待接 | `SessionLibraryState::status_full`、`encode_event` |
| [fixtures/frontend/](fixtures/frontend/) | golden 能力表 / 请求 / 报告 | `FeatureGate::kernel_defaults()` 实际输出 |
| [RESPONSIBILITY.md](RESPONSIBILITY.md) | 现行流程 | GitHub 标签 / CODEOWNERS 待逐仓配置 |
| [LIBRARY-STACK.md](LIBRARY-STACK.md) | 现行规范 | 工作区依赖与公开 API |
| [RIGHTS.md](RIGHTS.md) | 政策草案，非法律意见 | 各仓库 LICENSE / NOTICE |
| [MERGE-POLICY.md](MERGE-POLICY.md) | 现行流程 | CI 与 PR 模板 |
| [BUILD-AND-CI.md](BUILD-AND-CI.md) | 现行门禁对照 | `.github/workflows/ci.yml`、`rust-toolchain.toml` |
| [PLATFORM-SUPPORT.md](PLATFORM-SUPPORT.md) | 平台编译门与运行时验证状态；国产系统未验证 | CI `test` / `cross-check` |
| [REASONIX-PORT-MATRIX.md](REASONIX-PORT-MATRIX.md) | B7.1–B7.8 多批已落地（PR #11–#34）；剩余见 §7 | `reasonix_wire` / `provider_stream` / `context_projection` / `permissions` |
| [REASONIX-WIRE.md](REASONIX-WIRE.md) | 已实现（事件流回放 + 工具映射 + CLI） | `reasonix_wire::ReasonixWireProvider`、`run --provider reasonix-wire` |
| [REPO-BOUNDARY.md](REPO-BOUNDARY.md) | 已实现 | `.agent/repo.json`、`trit-orch repo-gate`、`trit-host --repo-identity` |
| [ALIGNMENT.md](ALIGNMENT.md) | v1/v2/v3 与 scaffold 已实现；self-test/stress 契约由 Rust 测试承接 | `trit-orch::alignment`、`trit-orch alignment` / `alignment-scaffold` CLI |
| [DELIVERY.md](DELIVERY.md) | 已实现 | `trit-orch::delivery`、`trit-orch delivery` CLI、`.agent/delivery/` 账本 |
| [LEASE.md](LEASE.md) | 已实现（lease + claim + journal） | `trit-host::lease` / `::journal`、`trit-host run --write-claim/--write-lease/--write-journal`、`journal-status` |
| [SANDBOX.md](SANDBOX.md) | Linux bwrap / macOS sandbox-exec / Windows AppContainer | `SandboxCommand::builtin`、`--sandbox builtin`、`appcontainer-run` |
| [GATE-CHAIN.md](GATE-CHAIN.md) | 已实现 | `trit-orch::gate_chain`、`trit-orch gate-chain` CLI |
| [AGENT-MODEL-MANIFEST.md](AGENT-MODEL-MANIFEST.md) | 契约草案，清单为模板 | [`agent-model-manifest.json`](agent-model-manifest.json)；运行时门禁仍归 `FeatureGate` |
| [SESSION-ORCHESTRATION.md](SESSION-ORCHESTRATION.md) | 已实现 | `session_scan` / `session_plan` / `session_dispatch` / `session_fleet` / `session_run` / `session_callback` / `session_verify`、`remote_ledger` 预算 |
| [SESSION-ARCHIVE.md](SESSION-ARCHIVE.md) | 已实现（含 `.meta` sidecar 原子搬移） | `crates/trit-host/src/session_archive.rs`、`trit-host session-archive` |
| [TOOL-CONTRACT.md](TOOL-CONTRACT.md) | 已实现（schema 规范化 + 契约检查） | `provider.rs::normalize_tool_schema` / `validate_tool_specs`、`diagnostics.tool_contract` |
| [STEP-BUDGET.md](STEP-BUDGET.md) | 已实现（模型可见剩余步数 + 收口提醒 + 收口回合关工具） | `crates/trit-host/src/step_budget.rs`、`openai::build_request_body` |
| [DIAGNOSTICS.md](DIAGNOSTICS.md) | 已实现（静态 + live + skills/hooks 摘要） | `crates/trit-host/src/diagnostics.rs`、`trit-host diagnostics` |
| [SKILLS.md](SKILLS.md) | 已实现（发现 + 显式/自动选择 + 依赖 + fleet 接线） | `skills.rs::plan_skills`、`fleet_runner::with_skills` |
| [MEMORY.md](MEMORY.md) | 已实现（持久化 + 工具循环） | `memory.rs`、`LocalTools` 的 `memory_*` |
| [HALLUCINATION-REDUCTION.md](HALLUCINATION-REDUCTION.md) | 设计文档 + 已实现映射 | 证据 rails / 完成裁决 / trace / cache ledger |
| [RUNTIME-CONTRACT.md](RUNTIME-CONTRACT.md) | P1/P2 已实现；P3 `pre_tool` opt-in 已接宿主；P4/P5 证据分级与硬证据闸门、P6/P7 风险模型与风险义务、P8 合成离线基准在工作区实现，待提交 | `crates/trit-policy`、`crates/trit-host/src/runtime_policy.rs`、`crates/trit-orch/src/risk.rs`、`trit-host run --policy`、`trit-orch::EvidenceClass` |
| [COUNTERFACTUAL-CREDIT.md](COUNTERFACTUAL-CREDIT.md) | 只读估算器、影子优势排序、`tick` 干预信号、host 侧 `CreditFeed` 接线、信用进恢复包与 fleet 汇总、反事实动作集枚举均已实现；策略回写待后续批次 | `crates/trit-orch/src/counterfactual.rs`、`crates/trit-host/src/credit_feed.rs`、`trit-orch counterfactual` / `counterfactual-actions` CLI、`tests/intervention_signal.rs`、`tests/shadow_learn_credit.rs`、`tests/credit_feed.rs`、`tests/counterfactual_actions.rs` |

## 维护规则

1. 新增或修改公开能力时，同一个 PR 必须更新对应文档和测试；不接受“先合代码，文档以后补”。
2. 能力 id、`api_level`、许可层级、责任归属属于契约字段，改动需要所有者签核。
3. 文档里的时间目标是最佳努力，不是对外 SLA；真正承诺写进单独的支持协议。
4. 任何“自动清理 / 自动关闭 / 自动合并”都必须有 dry-run、清单和回退路径，不能以“默认应该没问题”为理由跳过。
5. 任何智能体或维护者写文档时必须先建立项目整体视图：至少对齐根 `README.md` 的对外概览、本文件的文档地图与状态表、对应设计文档和能力矩阵。同一行为不能在不同文档里留下互相矛盾的边界表述，不接受只改当前命中的那一段。
