# 反事实信用分配（counterfactual credit）

状态：首批只读估算器已实现，批 3 的干预排序信号与批 2 的优势加权选策已接入。实现见 `crates/trit-orch/src/counterfactual.rs`，CLI 见 `trit-orch counterfactual`。

## 1. 为什么

内核已有可回放的 `TraceStep`、效果台账、验收报告，以及按"与内核一致率"排序的影子选策（`shadow_learn`）。缺的是**收益信号**：一次选批的结果好，是任务本来就容易，还是这次决策真的对？

`docs/TERNARY-ORCHESTRATION.md` 的研究对照里写明：不确定性适合发现失败，但不适合定位该在哪一步纠正，要改用反事实价值函数；并注明本内核"尚无学习型干预策略"。本能力就是这条缺口的第一刀：**用反事实基线把"同类任务的平均表现"扣掉，剩下的偏差才记到这一步决策上**。

## 2. 边界（先看这里）

- **只读**：不派发、不写台账、不训练、不调用模型。报告是产物，不是动作。
- **确定性**：全整数 basis point，无浮点、无随机数；同一输入必得同一输出。
- **look back**：模型只吸收当前步之前的观测，绝不用当前步的结果给自己做基线。
- **弃权优先**：样本不足、读不到结果、优势落在噪声带内，一律 `Unknown`，不猜。
- **不是因果结论**：前五批量的是"相对同类基线的偏差"。批 6 能枚举单步替代动作与模型期望（§14），但仍不重放下游轨迹；要判同一噪声下的因果效应，需要完整的反事实动作集与更强的世界模型。

## 3. 输入契约

语料是**同一 `revision` 的连续 `TraceStep`**：

```text
step 0 (revision 1, ledger 空)
step 1 (revision 1, ledger 含 step 0 的执行结果)
step 2 (revision 2, ...)
```

- 第 `t` 步的动作 = 内核在该步可重算的 `select_with_effects` 选批，与 `shadow replay` 同口径。
- 第 `t` 步的结果 = 第 `t + 1` 步的台账与快照；跨 `revision` 的相邻步骤不算样本。
- 最后一步没有后续观测：不参与拟合，裁决恒为 `Unknown`，并在报告里给出 `deferred.reason = no_observations`。

## 4. 结局判定（fail-closed）

| 结局 | 判定 |
| --- | --- |
| `resolved` | 声明的效果全部 `Confirmed`；无副作用任务看下一步快照里的验收报告，`Proved` |
| `undecided` | 任一效果处于 `Prepared / Sending / Sent / Unknown`；验收为 `Neither / Conflicted` |
| `failed` | 任一效果 `Refuted`；验收为 `Refuted` |
| `not_run` | 被选中但台账里没有任何痕迹，也没有验收报告 |
| `unobservable` | 没有后续步骤，读不到结果 |

优先级是 `undecided > failed > resolved`：只要还有在途效果，就不算解算，也不判失败。

## 5. 基线与裁决

- **世界模型**：按任务形状分组的 Beta 后验。分组键从细到粗：`ops + resolves` → `ops` → 全局。当前分组样本不足 `min_samples`（默认 5）就回退，三级都不足则弃权。
- **基线期望**：`E = p·resolve_bp − (1−p)·undecided_bp`，其中 `p` 是该分组的后验解算率。
- **噪声带**：`band = isqrt(Σ 方差) + band_floor_bp`；方差 = 后验均值方差 + Bernoulli 预测方差，折算进回报空间（`swing = resolve_bp + undecided_bp`）。
- **裁决**：`net = realized − expected − cost`；`net > band → True`，`net < −band → False`，其余 `Unknown`。

回报口径（`ReturnSpec`，全部 basis point，整数）：

| 字段 | 默认 | 含义 |
| --- | --- | --- |
| `resolve_bp` | 10000 | 解算计 +1.0 |
| `undecided_bp` | 2000 | 结果不明扣 0.2 |
| `failed_bp` | 6000 | 明确失败扣 0.6 |
| `cost_bp_per_kilo_token` | 0 | 每 1000 token 扣多少 |
| `cost_bp_per_kilo_ms` | 0 | 每 1000 ms 墙钟扣多少 |
| `band_floor_bp` | 500 | 噪声带下限 |

## 6. CLI

```bash
cargo run -q -p trit-orch -- counterfactual < input.json
```

输入：

```json
{
  "steps": [ ...TraceStep... ],
  "spec": { "resolve_bp": 10000, "undecided_bp": 2000, "failed_bp": 6000 },
  "config": { "min_samples": 5, "prior_alpha": 1, "prior_beta": 1 },
  "costs": [ { "tokens": 1200, "wall_ms": 800 } ]
}
```

`spec` / `config` / `costs` 可省略。输出是 `CounterfactualReport` 加 `"ok": true`：

```json
{
  "ok": true,
  "spec": {...},
  "config": {...},
  "steps": [
    {
      "step": 2,
      "realized_bp": 10000,
      "expected_bp": 4000,
      "advantage_bp": 6000,
      "cost_bp": 0,
      "net_bp": 6000,
      "band_bp": 6629,
      "verdict": "Unknown",
      "tasks": [
        {"task": "probe", "outcome": "resolved", "realized_bp": 10000,
         "expected_bp": 4000, "credit_bp": 6000, "samples": 20, "group": "global"}
      ]
    }
  ],
  "totals": {"steps": 3, "true_steps": 0, "unknown_steps": 3, "false_steps": 0, "mean_net_bp": 6000},
  "deferred": null
}
```

退出码：成功 `0`；输入解析失败 `1`，且 stdout 仍是 `{"ok":false,...}`。

## 7. 验收

```bash
cargo fmt --all -- --check
cargo test -p trit-orch --test counterfactual
cargo test -p trit-orch --test counterfactual_cli
cargo test -p trit-orch
cargo test -p trit-host
```

契约测试覆盖：空语料、单步无观测、50% 解算率的单次成功仍判 `Unknown`、高确定性失败判 `False`、低确定性成功判 `True`、样本不足整体弃权、确定性与输入不变、无副作用任务的验收通道、极端成本不溢出。

## 8. 首批不做

- 不改 `select` / `dispatch`，不把裁决回写成策略权重；
- 首批不做完整反事实动作集（swap-in）与同一噪声耦合；批 6 只做了单步枚举与模型期望（§14），不重放下游。
- 不接入 provider 热路径，不做在线模型训练；session 侧接线见 §12（只喂影子学习器，不改派发）。

## 9. 后续批次

| 批次 | 内容 | 验收 |
| --- | --- | --- |
| 2 | 把 `StepCredit.verdict` 接进 `ShadowLearner` 的排序键：安全优先 + 优势加权（见 §11，已实现） | `tests/shadow_learn_credit.rs` 契约测试 |
| 3 | 把裁决接进 `tick` 的干预排序：同桶内前移，`Unknown` 不进排序（见 §10，已实现） | `tests/intervention_signal.rs` 契约测试 |
| 4 | host 侧按轮接线：决策输入 + 结局拼成轨迹对，喂 `observe_with_credit`（见 §12，已实现） | `crates/trit-host/tests/credit_feed.rs` |
| 5 | 信用结论落 session 事件、恢复包与 fleet 汇总（见 §13，已实现） | `tests/credit_feed.rs` + `session_fleet_run` 单测 |
| 6 | 反事实动作集：逐步枚举影子策略的替代选择与模型期望（见 §14，已实现） | `tests/counterfactual_actions.rs` |

## 13. 批 5：信用进恢复包与 fleet 汇总（已实现）

批 4 的接线只在进程内累计，supervisor 重连或 fleet 汇总时看不到“上一轮被判无效”。批 5 把每轮裁决写成一条紧凑的 session 事件，并从事件按需重建：

- 事件：`SessionEvent::CreditObserved { task, verdict, net_bp, band_bp }`，只落摘要，不落可回放轨迹；旧日志不需要迁移。
- 汇总结构：`CreditRecord`（单轮）、`CreditSummary`（轮数 / 三态分布 / 平均净优势 / 逐策略优势）、`PolicyAdvantage`（策略名 / 优势分 / 步数 / 一致率）。
- 恢复包：`RecoveryContext.credits`（`#[serde(default)]`，旧包为空），提供 `latest_credit()` 与 `credit_summary()`；`Session::recovery_context()` 与 `recovery_context_for_session()` 都从日志重建。
- fleet 汇总：`FleetRunOutcome.credit: Option<CreditSummary>`，在 run 结束时从 `session_dir` 下各任务 session 文件聚合；没有信用事件时保持 `None`，不改变既有输出契约。
- 学习器侧：`CreditFeed::summary()` 给出同一口径的实时视图（含逐策略优势）；`CreditFeed` 整体可序列化，便于调试与离线复盘。

不做：不改 `HeadlessConfig` 与各任务的注入方式（避免为 14 处字面量构造点扩散改动）；不改派发、不训练、不把信用分回写内核权重。fleet 只在已落盘的 session 事件上聚合，进程崩溃丢失的尾部事件不会被伪造。

验收：`tests/credit_feed.rs` 新增 4 条（汇总计数与策略优势、记录聚合、host 每轮落事件、恢复包带信用）；`session_fleet_run` 单测 `credit_summary_aggregates_task_sessions`。

## 14. 批 6：反事实动作集（已实现）

前五批只问「实际这一步相对同类基线怎么样」。批 6 再往前一步：如果当时换一个影子策略，模型会怎么选、期望多少、实际是否更好。

- API：`counterfactual::estimate_actions(steps, spec, config, policies)`，报告 `ActionReport` / `StepActions` / `ActionOption`；
- 替代集合：每步用内核的 `select_with_effects` 结果作实际，再让每个影子策略基于同一份只读上下文提议；`extra` 只接受计划里存在的任务，`skip` 只删除实际已选的任务，`order` 只有在集合完全一致时才采用；
- 安全过滤：额外任务若声明了 `Sending / Sent / Unknown / Confirmed` 的副作用，不进入可执行替代集，单列在 `unsafe_extra`；这防止「换策略」变成重发扣款一类危险动作；
- 期望与裁决：替代集合的期望由同一个经验世界模型给出，任一任务缺预测就整体弃权；`delta_bp = 实际毛回报 − 替代期望`，`|delta|` 不超过噪声带时 `Unknown`，否则 `True` 表示实际更好、`False` 表示替代更好；
- 口径边界：这是**单步 swap-in**，不是完整反事实轨迹。替代动作只换当前步的集合 / 顺序，不重放下游，也不声称因果效应；成本未折进 `delta_bp`，报告只做决策对照。
- CLI：`trit-orch counterfactual-actions`，输入 `{ steps, spec?, config?, policies? }`；不传 `policies` 时枚举 `baseline / longest_first / eager / critical_path`，未知策略名 fail closed。

不做：不改派发；不把替代动作真的执行；不把 `delta_bp` 回写学习器或内核权重。

验收：`tests/counterfactual_actions.rs` 8 条（基线同选、空替代、在途副作用过滤、仅换顺序、空语料 / 无策略、单步无观测、确定性、CLI 正反例）。


## 11. 批 2：优势加权选策（已实现）

`replay_with_flags` 逐步返回「该策略是否与内核一致」；把一致位与逐步裁决相乘，得到每个策略的优势分：

- 计分：`True` 步同意 +1、反对 −1；`False` 步同意 −1、反对 +1；`Unknown` 不计分也不进分母；
- 归一：`advantage_bp = points × 10000 / decided`，整数截断，范围 `[-10000, 10000]`；`decided = 0` 时为 `None`；
- 排序：`choose_policy` 先做安全过滤（不变），再比优势分，之后才回到旧的一致率 / 漏派 / 顺序 / 拒绝 / 停止；
- 无信用语料时全部为 `None`，按 0 比较，排序与旧实现逐字节一致；
- 学习器：`observe_with_credit` / `observe_weighted_with_credit` 跨批累计原始 `points/decided`；窗口淘汰重建、`merge` 与 `merge_weighted` 同步累计；旧序列化数据缺 `credits` 字段时按空处理。

不做：优势分不回写成内核权重、不参与派发；`ShadowLearner` 仍只产出推荐。

## 10. 批 3：接进 `tick` 的干预排序（已实现）

`CounterfactualSignal` 把报告按任务聚合：`true_steps / unknown_steps / false_steps` 与净优势中位数 `median_net_bp`。一步的裁决是整批任务的联合判断，因此同一 `StepCredit` 里的任务共享计数；`Unknown` 单独计，不进「已定步」分母。

接入面：

- `plan_interventions_with_signal(reports, policy, Some(&signal))`；
- `tick_with_counterfactual(input, Some(&signal))`，`tick` / `tick_with_pressure` 签名不变；
- 只改**同桶内顺序**：多数已定步为 `False`（`false_steps > true_steps`）的任务前移，其余按任务 ID 升序；
- 不改动作分级（`acted > ignored > below` 不变）、不改 `held` 集合、不改义务 `priority`（`Escalate=100` / `Measure=60` 保持默认）；
- `Unknown`、平票、无信号：输出与旧实现逐字节一致（稳定排序 + `absent_signal_is_byte_identical` 兜底）。

不做：不因「没跑赢基线」升级成 `Quarantine`，也不新增 `held`——「无效」不等于「不安全」，否则会污染 `held` 的派发语义。

## 12. 批 4：host 侧接线（已实现）

`trit_host::CreditFeed` 把每一轮 turn 开头可回放的决策输入（计划 / 快照 / 上限 / 账本）与结尾的可观测结局（完成裁决、`effects`、token 与墙钟）拼成一对同 revision 的轨迹步骤，交给 `estimate_credit` 出裁决，再以单步语料喂 `ShadowLearner::observe_with_credit`。

- 接线位置：`AgentHost::with_credit_feed`；`Session::open` 默认开启一套内置策略（`baseline` / `longest_first` / `eager` / `critical_path`），`Session::with_credit_feed(None)` 可关闭。
- 结局映射：`CompletionJudgment.verdict` → `CheckReport.result`（Proved→Passed、Refuted→Refuted、Conflicted→Conflicted、Neither→Inconclusive）；epoch 取任务定义自己的版本。
- 成本：`TurnOutcome.metrics.tokens_total` 与 `elapsed_ms` 折进 `StepCost`，按 `ReturnSpec` 的单价计费，默认单价为 0。
- fail-open 记账：接线错误只写进 `CreditFeed::last_error`，不把已成功的 turn 变成失败；裁决仍只产出推荐，不改派发与完成裁决。
- 内存有界：原始轨迹最多保留 `max_turns` 轮（默认 64，每轮两步）；学习器可另配窗口。
- 修正：`ShadowLearner::reset` 现在同时清空 `credits`（此前只清报告，旧优势分会漏进新语料）。

验收：`cargo test -p trit-host --test credit_feed`（6 条：首轮无基线必 `Unknown`、先败后成可判 `True`、轨迹上限、未知策略拒绝、空任务忽略、`AgentHost` 两轮真实接线）；`tests/shadow_learn_credit.rs` 增加 `reset_drops_accumulated_credit`。

