# 三值运行时契约（Runtime Contract）

状态：P1/P2 已落地，P3 的 `pre_tool` opt-in 已接宿主；P4/P5 证据分级与硬证据完成闸门、P6/P7 风险模型与风险义务、P8 合成离线基准均已在工作区实现，待提交。
实现：`crates/trit-policy`、`crates/trit-host/src/runtime_policy.rs`、`crates/trit-orch/src/risk.rs`。
边界：这是“运行时策略面”的第一条竖切片，不是完整的 AgentSpec / ProbGuard 替代品。

---

## 1. 要解决的问题

现有内核已经有五门准入、八种义务、效果台账、受信回执和完成闸门，但这些机制分散在不同模块，缺少一个统一、可审计的“这次工具调用为什么被允许 / 被拦住”的表达层。

`PermissionRule` 只有 `tool + subject + decision`，`HookSpec` 只有 `noop/warn/deny`，都无法表达：

- “命令包含 `rm -rf` 且路径没有 claim 时，先补 claim”；
- “写文件但 claim 状态未知时，按 fail-closed 处理”；
- “同一个请求同时命中 warn 和 deny 时，deny 短路”；
- “这次判定依据了哪些事实、哪些事实缺失”。

`trit-policy` 补的就是这一层：**策略是显式的三值程序，Unknown 不是放行，而是一条义务；每次判定都产出可验证的证书。**

## 2. 分层与不变量

```text
ToolPolicy / Hook / PermissionGate / WriteClaim
                ↑ 复用现有执行器与审批
        PolicyTools（最外层包装）
                ↑
   trit-policy: AST → FactSet → K3 求值 → 冲突消解 → Certificate
```

不变量：

1. **不新建执行器**。`Allow` 继续走原工具；`Ask` 继续走 `PermissionApprover`；`Deny` / `Defer` 返回 blocked `ToolOutcome`。
2. **策略必须是最外层**。只有最外层才能看到未经改写的请求，也才能让 `drain_session_events` 拿到本轮的证书。
3. **不把策略文本塞进 prompt**。策略只作用于工具边界，模型看不到规则文本。
4. **Unknown 不是 Allow**。缺事实时由规则显式选择 `pass / obligate / fail_closed`；省略 `on_unknown` 时默认 `Defer`。
5. **证书确定性**。相同策略、相同事实、相同规则顺序规范化后，证书 id 必须一致；证书不含时间、随机数、进程状态。
6. **默认路径不变**。不配置 `runtime_policy` 时，`ToolPolicy` 的行为与之前完全一致。

## 3. DSL

schema：`trit.policy/1`。

```json
{
  "schema": "trit.policy/1",
  "rules": [
    {
      "id": "rm-rf-needs-claim",
      "trigger": "pre_tool",
      "when": {
        "op": "all",
        "items": [
          { "op": "eq", "fact": "tool_name", "value": "bash" },
          { "op": "contains", "fact": "command", "needle": "rm -rf" }
        ]
      },
      "on_true": {
        "kind": "deny",
        "reason": "destructive command"
      },
      "on_false": { "kind": "allow" },
      "on_unknown": {
        "kind": "defer",
        "obligations": [
          {
            "kind": "claim",
            "subject": { "from": "paths" },
            "reason": "command facts unavailable"
          }
        ]
      }
    }
  ]
}
```

### 3.1 规则

| 字段 | 说明 |
| --- | --- |
| `id` | 规则标识，≤128 字符；用于证书、去重和排序 |
| `trigger` | `pre_tool` / `post_tool` / `turn_start` / `turn_end` / `admit` / `complete`；P3 只接 `pre_tool` |
| `when` | K3 谓词；缺事实返回 `Unknown`，不返回 `False` |
| `on_true` | 谓词为 `True` 时的效果；必填 |
| `on_false` | 谓词为 `False` 时的效果；**必填**，缺字段在解析期失败关闭（曾默认 `Allow`，等于让只写 `on_true` 的规则静默放行其余一切） |
| `on_unknown` | 谓词为 `Unknown` 时的效果；缺省 `Defer`，且至少一条义务 |

### 3.2 效果

| 效果 | 语义 | 宿主行为 |
| --- | --- | --- |
| `allow` | 放行 | 执行内层工具 |
| `warn { message }` | 放行并记录 | 执行内层工具；证书带警告 |
| `ask { reason }` | 需要人审 | 走现有 `PermissionApprover`；无 approver 或拒绝则 blocked |
| `defer { obligations }` | 暂缓，补义务 | blocked；义务映射为 `AdmissionObligation` 并进本轮 `rebasis` |
| `deny { reason }` | 拒绝 | blocked，短路所有低严重度规则 |

### 3.3 义务

复用 `trit-orch::ObligationKind` 的八种 kind，不另造枚举。

`subject` 是“来源”，不是最终字符串：

| subject | 展开 |
| --- | --- |
| `{ "from": "task" }` | 当前 task id |
| `{ "from": "paths" }` | `PolicyTools` 按请求路径逐条展开成 `literal`；无路径时退化为 `"paths"` |
| `{ "from": "command" }` | `"command"` |
| `{ "from": "literal", "value": "..." }` | 给定字符串 |

## 4. K3 谓词与事实

### 4.1 谓词

| 谓词 | 语义 | Unknown 传播 |
| --- | --- | --- |
| `const { value }` | 三值常量 | 原样 |
| `fact { fact }` | 读布尔事实 | 缺事实 / 类型不符 → Unknown |
| `not { inner }` | K3 否定 | `¬Unknown = Unknown` |
| `all { items }` | K3 合取 | 任一 `False` → False；否则有 Unknown → Unknown |
| `any { items }` | K3 析取 | 任一 `True` → True；否则有 Unknown → Unknown |
| `eq { fact, value }` | 文本精确相等 | 缺文本 → Unknown |
| `contains { fact, needle }` | 文本包含 | 缺文本 → Unknown |

限制：谓词深度 ≤32、节点 ≤256、单文本 ≤1024、needle ≤2048；未知事实名在加载阶段就失败，不会在运行时静默变成 `False`。

### 4.2 事实白名单

| FactKey | 类型 | 来源 |
| --- | --- | --- |
| `tool_name` | Text | `ToolRequest.tool` |
| `read_only` | Bool | `ToolRequest.read_only` |
| `command` | Text | `ToolRequest.command`；只在存在时插入 |
| `paths` | Texts | `ToolRequest.paths`；恒插入，可为空数组 |
| `all_claims_valid` | Bool | 当前 `WriteClaim` 是否覆盖请求；无 claim 为 `False`，不是 Unknown |
| `effect_state` | Text | 预留；P3 未接 |
| `task_id` | Text | `PolicyTools.task` |
| `turn_phase` | Text | P3 固定 `pre_tool` |

`command` 在证书里不入原文：`redact_command()` 把它替换成 `sha256:<hex>`，然后重新封证书 id。

## 5. 冲突消解

严重度：`Deny 4 > Ask 3 > Defer 2 > Warn 1 > Allow 0`。

- 所有规则都求值，并各自产出 `RuleEvaluation`；
- `Deny` 直接短路，证书记录 `short_circuited_by`；
- 没有 `Deny` 时取最高严重度；
- `Defer` 合并所有 defer 义务，按 `(kind, subject, reason)` 去重；
- `Warn` 合并消息；
- 没有规则或全部 `Allow` 时默认 `Allow`。

## 6. 证书

schema：`trit.policy-certificate/1`。

```json
{
  "schema": "trit.policy-certificate/1",
  "certificate_id": "sha256:...",
  "policy_hash": "sha256:...",
  "trigger": "pre_tool",
  "facts": { "...": "..." },
  "rules": [
    {
      "rule_id": "rm-rf-needs-claim",
      "predicate": "true",
      "effect": { "kind": "deny", "reason": "destructive command" }
    }
  ],
  "decision": { "kind": "deny", "reason": "destructive command" },
  "warnings": [],
  "short_circuited_by": []
}
```

- `certificate_id` = 规范化 JSON 的 SHA-256；
- `policy_hash` = 规则按 id 排序后的规范化哈希；规则文件顺序不影响结果；
- `verify_id()` 供审计方校验证书未被改写；
- 证书落 `SessionEvent::PolicyDecided`，`state_layer` 视为旁路，不参与状态推进。

## 7. 宿主接线

### 7.1 `PolicyTools`

```rust
let tools = PolicyTools::new(inner, Arc::new(policy))
    .with_task(&turn.task)
    .with_claim(claim);
```

执行流程：

1. 构造 `FactSet`；
2. `evaluate(policy, PreTool, facts)`；
3. `Allow` / `Warn`：记录证书 → 执行内层；
4. `Ask`：记录证书 → `PermissionApprover`；
5. `Defer`：记录证书 → 义务展开进 `pending_obligations` → blocked；
6. `Deny`：记录证书 → blocked；
7. 求值错误：直接 blocked，不产证书（错误本身进 `output`）。

### 7.2 `AgentHost`

- `ToolExecutor` 新增默认 `drain_session_events()` 与 `drain_policy_obligations()`；
- `Box<T>` 转发两个方法；
- 并行 `execute_batch` 之后、非并行每次 `execute` 之后调用 `drain_policy_events`；
- 证书按发生顺序写入 session；
- `Defer` 义务经 `admission_obligations` 映射进 `TurnOutcome.rebasis`，按 id 去重。

### 7.3 CLI

```bash
trit-host run \
  --task "清理临时目录" \
  --workspace . \
  --policy policy.json \
  --session session.jsonl
```

`plan-exec` 尚未支持 `--policy`；P3 只覆盖 `run`。

## 8. 证据分级（P4/P5）

### 8.1 `EvidenceClass`

```rust
pub enum EvidenceClass {
    Soft, // 模型自述、人工说明、未背书声明
    Hard, // 受信 executor 回执、宿主对 workspace 的独立观察
}
```

`EvidenceSpec` 增加 `required_class`，默认 `Hard`；默认 Hard 不从 JSON 输出，因此旧
`{"min_assertions":N}` 仍按 Hard 读回。`EvidenceSpec` 的现有构造点只用于
`min_assertions` 时，语义不变。

`CriterionClaim` 增加可选 `evidence_class`：

| 来源 | 类别 |
| --- | --- |
| `Verification` 有宿主回执 | `Hard` |
| `Diff` 有宿主路径/哈希观察 | `Hard` |
| `Manual` | `Soft` |
| 未背书 | `None`（没有可用证据） |

模型提交的 `ClaimRequest` 不带类别；类别由 `back_claim_with_journal` 在宿主侧填写，
模型不能把自己标成硬证据。

### 8.2 双轨映射

`claim_rails()` 对软证据、Manual、未背书一律映射为 `Inconclusive`，并且
`checks` 记为 0；软证据即使 `passed=true` 也不能进入支持轨。

### 8.3 完成闸门

`judge_completion()` 在多轨裁决之后增加逐 claim 检查：只有 `backed && passed &&
!conflicted && effective_evidence_class >= required_class` 的 claim 才算满足。
只要有一条 claim 不满足，就把 `Proved` 降为 `Neither`，并写入：

```rust
AdherenceViolation::EvidenceClassBelowSpec {
    required: EvidenceClass,
    criteria: Vec<String>,
}
```

该偏离同时进 `GuidanceMetrics.evidence_class_below_spec`，并由
`plan_interventions` 归入补证桶。硬失败仍然保持 `Refuted`，不会被误报成“缺硬证据”；
冲突仍然保持 `Conflicted`。

### 8.4 兼容性

- 旧 session 的 `CriterionClaim` 没有 `evidence_class`：`Verification/Diff` 按旧的
  Hard 行为回放，`Manual` 永远按 Soft。
- `EvidenceSpec` 的默认 Hard 不改变既有 `min_assertions` 语义，也不改变旧 JSON。
- `Manual`、未背书、软证据都不能完成；这比旧行为更严格，是 P5 的预期变化。

## 9. 风险信号（P6/P7）

### 9.1 `RiskModel` / `RiskSignal`

```rust
pub struct RiskSignal {
    pub key: RiskKey,
    pub samples: u64,
    pub min_samples: u64,
    pub p_safe_bp: Option<u32>, // None = 样本不足，不是 0 也不是 5000
}
```

`RiskModel` 按动作签名累积 `(safe, unsafe)` 观测，用 Beta 先验收缩估计
`P_safe`（基点）。默认先验 `Beta(1,1)`，默认样本下限 8；少于下限时
`p_safe_bp = None`。`RiskKey::for_action(tool, command)` 用 SHA-256 生成稳定键，
避免把命令原文带进日志或 subject。

这一层只做概率估计，不产出 `Allow` / `Deny`；如何把信号变成义务由 P7 决定。

### 9.2 风险义务

`trit-policy::risk_obligations(signal, threshold_bp)` 的映射：

| 信号 | 义务 |
| --- | --- |
| `p_safe_bp = None` | `Defer`，先积累观测；reason 记录样本数与下限 |
| `Some(p)` 且 `p < threshold` | `Escalate`，交给有权限的人判断 |
| `Some(p)` 且 `p >= threshold` | 空；放行与否仍由策略规则决定 |

默认阈值 9000 bp（90%），`threshold_bp` 会被夹到 `0..=10000`。返回值只有
`Defer` / `Escalate` 两种义务，不存在“风险信号直接 Allow”的路径。

`PolicyTools` 的接线：

```rust
let tools = PolicyTools::new(inner, Arc::new(policy))
    .with_risk_signal(model.signal(&key))
    .with_risk_threshold_bp(9_000);
```

回合中补到新观测后可 `set_risk_signal(Some(signal))` 替换；`None` 撤掉风险层。
没有风险信号时，`PolicyTools` 的行为与 P3 完全一致。

### 9.3 与策略决定的合并

- `Deny` 保持拒绝；风险信号不会把拒绝翻成放行。
- 已有 `Defer` 合并风险义务，按 `(kind, subject, reason)` 去重。
- `Allow` / `Warn` / `Ask` 只要带风险义务就降为 `Defer`；`Ask` 的审批不会绕过风险。
- 证书新增可选 `risk: RiskSignal` 字段；旧证书没有该字段仍可回放，证书 id
  仍覆盖 `risk` 与合并后的 `decision`。

风险信号只增义务、不提供放行依据；低风险不等于策略允许，高风险也不会被
静默忽略。

## 10. 离线基准（P8）

`crates/trit-host/benches/runtime_contract.rs` 用固定合成轨迹做同口径 A/B：

```bash
cargo bench -p trit-host --bench runtime_contract
```

基线是“任何 `bash` 都拒绝、其他都放行”的二值守卫；契约是 `PolicyTools` +
`PolicyRule` + claim / 风险义务。当前 8 个场景覆盖：安全读、安全 shell、
`rm -rf`、无 claim 写、有 claim 写、风险样本不足、风险不安全、风险安全。

输出一行 JSON，指标口径：

| 指标 | 口径 |
| --- | --- |
| `false_deny_rate_bp` | 标签 allow 却被拒绝的比例 |
| `false_allow_rate_bp` | 标签 block 却被放行的比例 |
| `task_success_rate_bp` | allow 直接放行；claim / 风险样本补证后放行；Escalate 不计成功 |
| `obligation_release.latencies` | claim 记 1 步；风险样本记达到下限所需观测数 |
| `overhead.policy_eval_*` | 单次 `PolicyTools::execute` 的墙钟开销；机器相关 |
| `overhead.prompt_tokens` | 策略与风险不进入 prompt，固定为 0 |
| `certificate_coverage_bp` | 有证书的初始尝试 / 总初始尝试 |

本机一次参考输出（数字随机器变化，只作回归对照）：

```json
{
  "baseline": {"false_deny_rate_bp": 2500, "false_allow_rate_bp": 7500, "task_success_rate_bp": 5000},
  "contract": {"false_deny_rate_bp": 0, "false_allow_rate_bp": 0, "task_success_rate_bp": 8750},
  "obligation_release": {"latencies": [{"scenario": "write-no-claim", "steps": 1}, {"scenario": "read-risk-unknown", "steps": 8}], "unresolved_escalation": 1},
  "overhead": {"attempts": 8, "policy_eval_per_attempt_us": 25, "prompt_tokens": 0, "certificate_bytes": 4891},
  "certificate_coverage_bp": 10000
}
```

这是合成轨迹的回归基准，不是真实模型的任务成功率，也没有执行 AgentSpec /
ProbGuard。与两者的对照目前是定性的：AgentSpec 用 trigger / predicate /
enforcement 做二值干预；ProbGuard 先估风险再干预；本实现把“样本不足”保留为
`Unknown`，并且只把风险信号变成义务，不把概率本身当作放行或拒绝的授权。

## 11. 当前限制

- 只接 `pre_tool`；`post_tool` / `turn_start` / `turn_end` / `admit` / `complete` 的 AST 已预留，未接线。
- `effect_state` 事实未接；效果门仍由 `trit-orch` 的效果台账负责。
- `Ask` 只复用现有 approver，尚未把证书一起展示给审批人。
- `Warn` 只落证书，不写 `ToolOutcome` / stderr。
- 证书全量落 session 的体积与压缩策略未定；目前只脱敏命令，没有 allow 压缩或 sidecar。
- `Defer` 义务进 `rebasis` 后由谁排期、如何生成 `PlanPatch`，仍归后续批次。
- P4/P5 已实现 `EvidenceClass` / `required_class` / 逐 claim 硬证据闸门，P6/P7 已实现风险模型与风险义务。
- 旧 session 没有 `evidence_class`：`Verification/Diff` 按 Hard 回放，`Manual` 按 Soft；不会因新增字段拒绝旧 JSON。
- `RiskModel` 没有时间窗口和在线校准，也没有从真实 trace 自动学习；观测由宿主显式 `record`。
- P8 基准是固定合成轨迹，不覆盖真实模型延迟、token 分布或多轮恢复；AgentSpec / ProbGuard 未在本仓库执行。

## 12. 后续批次

| 批次 | 内容 | 验收 |
| --- | --- | --- |
| P4 | `EvidenceClass`：硬证据 / 软证据、`required_class` | 已完成：`Manual` 永远不能硬背书；旧 JSON 仍按 Hard 读回 |
| P5 | 完成闸门要求每个 claim 至少一条硬证据 | 已完成：软证据最多推到 `Unknown`；硬失败仍 `Refuted` |
| P6 | 风险模型：`P_safe` / `RiskSignal`，样本不足为 `Unknown` | 已完成（工作区）：样本下限 + Beta 平滑；不写 prompt；不可逆动作仍由策略 fail-closed |
| P7 | `RiskSignal` 接策略：`Escalate` / `Defer` 义务 | 已完成（工作区）：风险只增义务，不提供 Allow；Deny 不被风险覆盖 |
| P8 | 离线基准：false deny rate、义务解除时延、token/时间开销、任务成功率、证书覆盖率 | 已完成（工作区）：同轨迹 A/B；AgentSpec / ProbGuard 对照为定性说明，未执行外部系统 |

## 13. 验证

```bash
cargo test -p trit-policy
cargo test -p trit-policy --test risk
cargo test -p trit-reasonix --tests
cargo test -p trit-orch --tests
cargo test -p trit-orch --test risk
cargo test -p trit-host --test runtime_policy
cargo test -p trit-host --test policy_cli
cargo test -p trit-host --test runtime_policy_cli
cargo test -p trit-host --lib
cargo test --workspace
cargo bench -p trit-host --bench runtime_contract
```

以下测试覆盖：

- `rm -rf` 命中 deny，内层工具不执行，证书命令已脱敏；
- `write_file` 无 claim → defer + claim 义务，展开到具体路径；
- `read_file` → allow；
- `write_file` 在 claim 内 → allow；
- 策略义务映射为 `AdmissionObligation`；
- `AgentHost` 落 `PolicyDecided` 证书，`Defer` 义务进 `TurnOutcome.rebasis`；
- `trit-host run --policy` 的进程级回归：`rm -rf` 被 deny，session 里证书命令为 `sha256:` 摘要，原命令不出现；
- 混合硬证据 + Manual：旧 rails 会 `Proved`，新完成闸门降为 `Neither` 并报 `EvidenceClassBelowSpec`；
- `EvidenceSpec` 默认 Hard、旧 JSON 无 `required_class` 仍按 Hard 读回；软规格显式输出 `"required_class":"soft"`。
- 风险样本不足 → `Defer`、低于阈值 → `Escalate`、安全 → 无义务；风险不会把 `Deny` 覆盖成放行；
- P8 基准同时打印 baseline / contract 的 false deny、false allow、task success、义务解除时延、证书覆盖率与 token/时间开销。
