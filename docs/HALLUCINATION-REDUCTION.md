# 降低幻觉：证据绑定、工具验证与不确定性

> 本文回答两个问题：外部论文里哪些方法真的能降低幻觉，以及本仓库哪些机制已经对应、哪些还缺。
> 结论先行：**不靠「让模型别幻觉」的提示词，靠宿主可判定的证据**——完成声明必须绑定回执，
> 回执由宿主执行并落 trace；证据不足时返回 `Unknown` 而不是「完成」。

## 1. 幻觉的工程定义

按本仓库的判定语言，幻觉分三类：

| 类型 | 表现 | 宿主能否判定 |
| --- | --- | --- |
| 事实幻觉 | 编造不存在的文件、API、命令输出 | 能：文件/命令回执可复算 |
| 状态幻觉 | 声称「已改」「已跑」「已通过」，但实际没发生 | 能：写 journal / 工具回执 / trace 可对账 |
| 过度自信 | 证据不足或互相冲突，仍声称完成 | 能：证据 rails 聚合出 `Unknown` / `Conflicted` |

对应到本仓库：`CompletionClaim` 的 `backed` / `passed` / `conflicted` 必须由宿主填写，
模型只能提交 **criterion 请求**；`Manual` 断言永远不能单独证明完成。

## 2. 论文里的方法

| 方法 | 论文 | 核心机制 | 对本仓库的启发 |
| --- | --- | --- | --- |
| Self-RAG | [arXiv:2310.11511](https://arxiv.org/abs/2310.11511) | 按需检索 + reflection token：是否需要检索、检索内容是否支持、回答是否有用 | 证据不足时触发「再检索 / 再验证」，而不是硬答；引用准确率可单独度量 |
| Chain-of-Verification (CoVe) | [arXiv:2309.11495](https://arxiv.org/abs/2309.11495) | 先起草，再生成验证问题，**独立**回答验证问题，最后修正 | 同一 criterion 的多次回执必须独立产生，不能拿同一次调用自证 |
| CRITIC | [arXiv:2305.11738](https://arxiv.org/abs/2305.11738) | 用外部工具（搜索、代码解释器）批评初稿，再按反馈修正 | 验证命令必须由宿主执行并记录 exit code / stderr，模型不能自报 |
| FLARE | [arXiv:2305.06983](https://arxiv.org/abs/2305.06983) | 生成过程中按置信度触发检索 | 低置信（证据少、缓存命中低、回执不一致）时返回 `Unknown` 并建议再检索 |
| Self-Consistency | [arXiv:2203.11171](https://arxiv.org/abs/2203.11171) | 多路径采样后投票/边缘化 | 成本高；可只对关键 criterion 做「多回执一致率」，低于阈值不背书 |
| Semantic entropy | [arXiv:2302.09664](https://arxiv.org/abs/2302.09664) | 对语义簇估计不确定性，识别可能幻觉 | 用「多回执语义是否一致」近似不确定性，而不是模型自报置信度 |
| RAG survey | [arXiv:2312.10997](https://arxiv.org/abs/2312.10997) | 检索增强的边界与失败模式 | 检索到 ≠ 用到；上下文是否真的进入请求要有 receipt |
| PhD | [arXiv:2403.11116](https://arxiv.org/abs/2403.11116) | 用「似是而非 / 错误上下文」构造幻觉评估集 | 反例集要包含「上下文看起来对、实际错」的样本 |
| MAST | [arXiv:2503.13657](https://arxiv.org/abs/2503.13657) | 1,600+ 条多智能体轨迹归纳出 14 种失败模式，含「任务验证与终止」一类 | 子任务返回文本/零退出不等于完成；orchestrator 的 `Completed` 必须复用宿主的完成闸门 |
| VeriMAP | [arXiv:2510.17109](https://arxiv.org/abs/2510.17109) | 规划时就为每个子任务声明结构化 I/O 与验证函数，handoff 按验收标准检查 | fleet 已用 `FleetOutput.proved` 闸门、输出契约与 handoff 校验落地第一层；内容级验证函数仍由断言和完成闸门承担 |

共同点：**外部可验证信号**（检索、工具、独立验证、投票/一致性）比「让模型反思」可靠；
反思本身也可能编造理由。

## 3. 本仓库已实现的映射

| 论文机制 | 本仓库实现 | 位置 |
| --- | --- | --- |
| 证据绑定 | `CompletionClaim.criteria[].backed/passed/conflicted/evidence_class` 由宿主填写；`claim_rails` 映射为 `Passed/Refuted/Conflicted/Inconclusive`，软证据最多 `Unknown` | `crates/trit-reasonix/src/lib.rs` |
| 三值 / Belnap 裁决 | `EvidenceRails` 聚合；`is_complete()` 只在 `Proved`；`Neither` / `Conflicted` 都不算完成 | `crates/trit-orch/src/evidence_rails.rs`、`observation.judgment` |
| 独立验证（CoVe） | `CriterionKind::Verification { command, call_id }` 的回执由宿主工具执行；`call_id` 可把 criterion 绑定到指定那次调用，省略时退回按命令文本匹配。宿主为每条 criterion 生成 `VerificationQuestion`（「是否由宿主独立执行、以退出码 0 结束，并报告至少一条断言？」），答案只来自回执；一条回执回答后即从候选池移除，同一次调用不能为第二条 criterion 自证 | `crates/trit-host/src/lib.rs` 的 `claim_backing` / `verification_backing`、`crates/trit-reasonix/src/lib.rs` 的 `VerificationQuestion` |
| 回执来源校验 | 无 `call_id` 的回执不进入背书；diff 只认 `passed && !in_doubt` 的写回执，失败但带路径的回执不能证明改完；verification 通过必须有宿主观察到的 `exit_code == Some(0)`，缺退出码时 `passed=true` 也不能自证 | `crates/trit-host/src/lib.rs` 的 `verification_backing` / `diff_backing` |
| 断言来源 | `assertions` 由宿主从简单 `cargo test` 输出的 `test result: ... N passed` 解析；命令含 shell 元字符、管道、`--nocapture` / `--show-output` 或不是 `cargo test` 时不计断言，`echo` 的假摘要无法充数 | `crates/trit-host/src/tools.rs` 的 `cargo_test_assertions` |
| 多回执一致 | 同一 criterion 的回执按 `call_id` 去重；全部通过、都有断言且退出码为 0 才背书，通过/失败混合返回 `Conflicted`，不会把失败洗成通过；`passed=true` 但退出码缺失或非 0 时保持未定/否证 | `crates/trit-host/src/lib.rs` 的 `verification_backing` |
| 模型自述与宿主判定分离 | 交互模型收到的 `facts` 即使采用干活模型的文本，也必须附带 `完成=…；步数=…；工具调用=…` 的宿主判定 | `crates/trit-host/src/session_chat.rs` 的 `ToolTurnReport::facts` |
| 工具批评（CRITIC） | verification 命令通过只读 `ToolRequest::verification` 执行；`read_only` 来自工具静态属性，模型参数不可自报；`ToolOutcome.exit_code` 记录宿主观察到的真实退出码 | `crates/trit-host/src/tools.rs`、`openai.rs` 的 `bash_read_only_argument_is_ignored` |
| 输出契约 | `TaskSpec.output` 声明 `Text` / `Json`、字节上限与必填清单；宿主在写 handoff 前校验，空输出、超限、非法 JSON、缺少 `required_json_keys` 或 `required_text_sections` 记 `Semantic` 失败，产出不进入 `Completed` / `handoffs`。JSON 合法只证明可解析，字段/章节存在只证明结构齐全，不证明内容正确；`Text` 章节会跳过代码围栏和缩进代码块，围栏里的伪标题不算 | `crates/trit-orch/src/model.rs` 的 `OutputContract::validate`、`crates/trit-orch/src/fleet.rs` 的完成分支、`crates/trit-host/src/fleet_runner.rs` 的 `turn_spec_from_task` / `output_content` |
| 写集双层强制 | `TaskSpec.writes` 在 `Plan::new` 拒绝同一 workspace 内可并发任务写同一路径或重叠子树（`out` 与 `out/file`），不同 workspace 不互相判冲突；`TaskSpec.writes` 只接受字面路径/子树，计划层拒绝 glob（`*` / `?` / `[`）；非空写集再由 `HeadlessFleetRunner` 转成工具层 `WriteClaim`，`write_file` / `bash` / `move_path` / `browser screenshot` 只能写声明路径/子树，`bash` 只接受固定小命令集并检查 symlink，越界直接 `blocked`，不靠模型自述；空写集默认只读，写整个 workspace 必须显式 `allow_workspace_writes`，并与同 workspace 其他可写任务判冲突 | `crates/trit-orch/src/plan.rs` 的 `validate_write_conflicts`、`crates/trit-host/src/fleet_runner.rs` 的 `write_guard_for`、`crates/trit-host/src/permissions.rs` 的 `WriteClaim` |
| 失败分类与重试依据 | `FleetReport.failed` 带 `FailureKind`（`Transient` / `Policy` / `Semantic` / `Unverified` / `Unknown`），任务名取自计划；只有 `Transient` 允许自动重试。只读工作区、shell 禁用、截图写盘等策略拒绝返回 `ToolDenied`，不再混成普通工具错误 | `crates/trit-orch/src/fleet.rs` 的 `FleetJobError` / `FleetFailure`、`crates/trit-host/src/fleet_runner.rs` 的 `classify_agent_error`、`crates/trit-host/src/tools.rs` |
| 引用定位 | `locator`（`Lx` / `Lx-Ly` / `text:<片段>`）校验证据文件的行号/片段；`sha256` 校验内容。完成声明的 `Diff` criterion 也走同一套规则：每条路径必须有 `evidence` 条目，且没有 workspace 根时一律不背书 | `crates/trit-orch/src/alignment.rs` 的 `check_file_evidence`、`crates/trit-host/src/lib.rs` 的 `diff_backing` |
| 状态对账 | write claim / lease / mutation journal：声称写过的必须有 `begin/finish`，崩溃后 `in_doubt` fail-closed | `crates/trit-host/src/permissions.rs`、`journal.rs` |
| 审计轨迹 | `TraceEvent` 双时间（`event_time` / `observed_at`）、因果边、缺口、重放；`TraceEventStore` 目录锁串行化 | `crates/trit-orch/src/trace.rs`、`trace_store.rs` |
| 上下文复用信号 | `CacheLedger` 校准 prefix 命中率；`hit_potential` 三值化；低命中触发 `LowCacheHit` 选批压力 | `crates/trit-host/src/context_layers.rs` |
| 上下文交付回执 | `ContextReceipt.inclusion` 记录计划；`ContextReceipt.delivery` 从协议适配后的最终请求体反查稳定前缀、动态尾段与压缩摘要是否真的带上，缺失时给 `missing` 与 `delivered=False` | `crates/trit-host/src/openai.rs` 的 `context_delivery`、`crates/trit-host/src/protocol.rs` 的 `build_body_with_delivery` |
| 反例测试 | 空 `Diff`、零断言、超时、断流、`conflicted`、故障注入等用例 | `crates/trit-host/tests/*`、`crates/trit-orch/tests/*` |

## 4. 还可落地的改进（按优先级）

### P0：证据链

1. **criterion 级回执强制**：每个 `Verification` / `Diff` criterion 至少一条宿主回执；`Manual`
   永远只进 `Inconclusive`（已有，保持）。
2. **引用定位默认化**（已落地，无根一律未定）：`Diff` criterion 的每条 `paths`
   必须在 `evidence` 里有对应条目，且至少给 `locator` 或 `sha256`；宿主按 workspace 根
   复算行号/片段/哈希，缺失或与磁盘不符分别降为 `Unknown` / `Refuted`；重复的
   `evidence` 不能顶替另一条路径的证据。没有 workspace 根时无法复算，`Diff` 即使有
   写回执、即使不带 `evidence` 也保持 `Unknown`，不再保留“无根也能过”的旧口子。
   `AgentHost::new` 默认取进程当前目录，`HeadlessConfig::new` 默认取 workspace；
   CLI/headless/fleet/`plan-exec`/subagent 均显式传入 workspace，可用
   `Session::with_evidence_root` 或 `AgentHost::with_evidence_root` 覆盖。测试见
   `claim_backing_tests.rs` 的 `diff_locator_matching_disk_backs_claim` /
   `diff_without_evidence_is_unknown_when_root_is_configured` /
   `diff_without_root_is_unknown_even_with_write_receipts` /
   `diff_with_wrong_sha_refutes_claim` / `diff_with_missing_text_locator_refutes_claim` /
   `diff_duplicate_evidence_cannot_cover_another_path`。
3. **回执来源校验**（已落地）：claim 的 criterion 必须来自 `ToolRequest` 回执；
   没有 `call_id` 的回执不进入背书，diff 只认成功且非存疑的写回执。`Verification`
   还可带可选 `call_id`，绑定到指定那次调用；省略时保持按命令文本匹配。默认本地工具
   的 `assertions` 不再恒为 0：简单 `cargo test` 的真实摘要会转成断言数，带 shell 元字符、
   管道、`--nocapture` / `--show-output` 或非 `cargo test` 的命令不计。测试见
   `claim_backing_tests.rs` 的 `receipt_without_a_call_id_is_not_evidence` /
   `verification_criterion_can_bind_to_a_specific_call` /
   `failed_write_receipt_with_a_path_cannot_back_a_diff`，以及 `tools.rs` 的
   `cargo_test_summaries_become_host_assertions` /
   `fake_or_composite_commands_do_not_count_assertions`。

### P1：不确定性与再验证

4. **低置信触发再验证**：`cache` 低命中、exact 样本 < 3、多回执不一致时返回 `Unknown`，
   并在 brief 里建议「再检索 / 再运行验证命令」（对应 FLARE / Self-RAG）。
5. **criterion 级一致率**（已落地）：同一 criterion 的回执按 `call_id` 去重后统计；
   只有全部通过、都有断言且退出码为 0 才背书，通过/失败混合返回 `Conflicted`。阈值是 100%，
   不做“多数通过”——在完成声明上，一次真实失败不能被两次通过投票洗掉。测试见
   `claim_backing_tests.rs` 的 `all_passing_receipts_prove_a_claim` /
   `a_failed_and_a_passed_run_conflicts` / `a_passing_run_plus_an_in_doubt_run_stays_unknown` /
   `verification_without_a_real_exit_code_stays_unknown` /
   `nonzero_exit_refutes_even_when_passed_flag_says_true`。
6. **语义不确定性**：多回执的「结论」做语义聚类（而非 token 级），簇数 > 1 时返回
   `Conflicted`（semantic entropy 的工程近似）。

### P2：自检与外部工具

7. **CoVe 式独立验证问题**（已落地）：宿主为每条 `Verification` criterion 生成
   `VerificationQuestion`（「该命令是否由宿主独立执行、以退出码 0 结束，并报告至少一条
   断言？」），答案只来自 `ToolOutcome` 的 `exit_code` / `assertions` / `in_doubt`；
   `answered_by` 记录实际回执 `call_id`。一条回执回答后即从候选池移除，同一次调用的输出
   不能为第二条 criterion 自证。测试见 `claim_backing_tests.rs` 的
   `passed_run_with_assertions_backs_a_claim` /
   `one_receipt_cannot_answer_two_verification_criteria` /
   `two_independent_calls_can_answer_two_verification_criteria`。
8. **CRITIC 式工具反馈**：verification 记录真实 `exit code`（已落地，见
   `ToolOutcome.exit_code` / `tools.rs` 的 `shell_outcome_records_the_real_exit_code`）；
   stderr 摘要仍待补。
9. **检索确实进入请求**（已落地）：`ContextReceipt.inclusion` 记录计划里的 item；
   `ContextReceipt.delivery` 不读计划结论，而是从协议适配后的最终请求体反查稳定前缀、
   动态尾段与 `context_digest` 是否真的存在，并给出各自指纹、字符数和 `missing`。
   计划有、请求体没有时 `delivered=False`，缓存命中只说明「复用」，不说明「用到了」。
   测试见 `openai.rs` 的 `delivery_receipt_checks_final_body_not_plan` /
   `delivery_receipt_survives_protocol_adapters` /
   `delivery_receipt_reports_missing_prefix`。

### P3：评估

10. **反幻觉 golden 集**：空 `Diff`、零断言、空 criterion、超时、断流、`conflicted`、低缓存命中、
    工具输出与 claim 不一致、失败写回执带路径、无来源 `call_id`、`call_id` 绑定到别的调用、
    `echo` 伪造的 `cargo test` 摘要、Diff 缺 `evidence`、定位越界、哈希不符、错误上下文
    （PhD 风格）等反例，断言 `Refuted` / `Unknown` / 未完成。
11. **缓存命中测试**：命中率边界、窗口截断、置信阈值、空窗口、精确/估计样本分离
    （见 `crates/trit-host/tests/context_layers.rs`）。

## 5. 明确不做

- 不采用模型自报的置信度（「我很确定」）。
- 不把 CoT 长度、措辞、格式当证据。
- 不把缓存命中当事实证据——它只是「上下文被复用」的信号。
- 不自动接受 `Manual` 断言。
- 不允许模型自报 `read_only` / 完成状态（已有测试固定）。

## 6. 参考

- Asai et al. *Self-RAG: Learning to Retrieve, Generate, and Critique through Self-Reflection.* arXiv:2310.11511.
- Dhuliawala et al. *Chain-of-Verification Reduces Hallucination in Large Language Models.* arXiv:2309.11495.
- Gou et al. *CRITIC: Large Language Models Can Self-Correct with Tool-Interactive Critiquing.* arXiv:2305.11738.
- Jiang et al. *Active Retrieval Augmented Generation (FLARE).* arXiv:2305.06983.
- Wang et al. *Self-Consistency Improves Chain of Thought Reasoning in Language Models.* arXiv:2203.11171.
- Kuhn et al. *Semantic Uncertainty: Linguistic Invariances for Uncertainty Estimation in Natural Language Generation.* arXiv:2302.09664.
- Gao et al. *Retrieval-Augmented Generation for Large Language Models: A Survey.* arXiv:2312.10997.
- Liu et al. *PhD: A ChatGPT-Prompted Visual hallucination Evaluation Dataset.* arXiv:2403.11116.

## 7. 与现有文档的关系

- `docs/TRACE-AND-TIME.md`：双时间、因果、缺口、重放——审计「何时观察到什么」。
- `docs/AGENT-TASKS/S-*.md`：S 级四门槛（独立 oracle、性质测试、性能预算、负结果入册）。
- `docs/FRONTEND-CONTRACT.md`：能力门禁与三态渲染。
- `docs/SESSION-ARCHIVE.md`、`docs/SESSION-INDEX.md`：会话汇总/投影，供反幻觉评估取样。
