# 嵌入宿主运行手册

状态：现行（2026-11-29）。面向把 `trit-host` 嵌进桌面或服务宿主的实现者：
这里只讲线程模型与各条通道的接线边界，字段级契约见 `docs/FRONTEND-CONTRACT.md`，
批次计划见 `docs/INTERACTIVE-HOSTING-PLAN.md`。

## 1. 线程模型

| 线程 | 职责 | 约束 |
| --- | --- | --- |
| 回合线程 | 唯一调用 `AgentHost::run_turn*` 的线程 | `Model` / `ToolExecutor` 没有 `Send` 契约，同一个 host 不跨线程使用 |
| 观察线程 | 消费 `SessionObserver` 与 stream sink | observer 在事件落盘前同步调用；回调必须快速返回，阻塞会拖慢回合 |
| 应答线程 | 服务 `ChannelApprover` | 循环 `next_request()` 取审批请求，渲染 UI 后 `answer(bool)` |
| 取消来源 | 任意线程调用 `CancelToken::cancel()` | 回合线程只在检查点读取，不在执行中途强杀 |

观察线程与应答线程都可以不存在：没有 observer 时事件照常落盘；没有
approver 时 `PermissionMode::Ask` 对需要审批的调用 fail-closed（返回 blocked 回执）。

## 2. 事件流

`SessionEvent` 按 `seq` 追加写入 `<session>.jsonl`；observer 在落盘之前收到同一条
事件，因此 UI 看到的顺序与审计日志一致。一个回合的关键顺序：

```text
TurnStarted
  step 0: Proposal -> ToolRequested* -> ToolCompleted*
  step 1: Proposal -> ...
收尾: TurnFinished（完成 / 失败） 或 TurnCancelled（取消）
```

- `TurnFinished` 之后 `resume_turn` 不可续跑；`TurnCancelled` 与它同款收口。
- 工具回执的 `in_doubt` 表示「已发出但结果不明」：下一轮既不当作成功，也不会
  自动重派。
- 事件类型新增时，`jsonl_layout` 必须同步登记；旧读者遇到未知 type 是
  fail-closed（见 `docs/JSONL-COMPAT.md` 的容忍列）。

## 3. 流式增量

provider 支持流式时，`ProviderModel::with_stream_sink` 按

```text
TextDelta* -> ToolCallDelta* -> Usage -> Finish -> Done
```

转发增量；provider 不支持流式时回退到同步 `complete`。增量**不写 JSONL**，只是
宿主 UI 的临时拼装状态；最终文本与工具调用以 `Proposal` 事件落盘为准。

## 4. 取消

接线：

```rust
let cancel = trit_orch::CancelToken::new();
let host = AgentHost::new(model, tools).with_cancel(Some(cancel.clone()));
```

检查点在四类边界：步骤开始、模型返回后、并行批次执行前、每条非并行工具执行前。
命中取消时依次：

1. 对已 `ToolRequested` 未回执的请求补 `ToolCompleted { in_doubt: true }`；
2. 对已 `prepare` 的效果在 `Ledger` 里保守记为 `Unknown`，下一轮不会自动重派；
3. 追加 `TurnCancelled { step, reason }` 收口；
4. 返回 `AgentError::Cancelled`。

边界：正在执行的同步 HTTP 调用与工具子进程不可中断，取消在下一个检查点生效，
时延由工具自身超时约束。审批等待是个例外：把同一枚令牌交给
`ChannelApprover::with_cancel` 后，等待答复期间也能被取消打断（见 §5）。
`TurnMetrics` 不产出（取消走错误路径）。

## 5. 权限应答

接线：

```rust
let (approver, approvals) = trit_host::ChannelApprover::new();
let gate = trit_host::PermissionGate::new(tools, policy).with_approver(approver);
let host = AgentHost::new(model, gate);
```

宿主应答线程：

```rust
while let Some(pending) = approvals.next_request() {
    // pending: PendingApproval { call_id, tool, command, paths, read_only }
    approvals.answer(ask_user(&pending)); // true 放行，false 拒绝
}
```

- `with_timeout(Duration, on_timeout)`：等待超过上限按 `on_timeout` 收口；调用方
  应传 `false`（fail-closed）。未设置上限时一直等到应答或通道断开。
- `with_cancel(CancelToken)`：审批等待按固定切片响应回合取消，命中后返回
  `AgentError::Cancelled`，且 approver 进入终止态——取消之后迟到的 `answer(true)`
  不会被下一个请求消费。建议把 `AgentHost::with_cancel` 的同一枚令牌也交给
  approver；不传时，取消只能等应答或超时生效。
- 通道断开（approver 被释放）按拒绝处理，不会因为宿主退出而放行。
- 应答可以预投递：`answer` 先于 `approve` 调用也有效，但每个 `approve` 仍会先
  发出 `PendingApproval`，请求顺序不会被跳过。
- 批准后调用内层工具；拒绝或没有 approver 时返回 blocked 回执
  （`passed=false`，工具不会执行）。

## 6. 回放与投影

| 通道 | 用途 |
| --- | --- |
| `context_projection` | 给模型的 append-only 视图；压缩写 `ContextCompacted`，旧回执变摘要 |
| `session_scan` | 扫描目录生成会话索引；`TurnCancelled` 置 `finished=true`、`complete=false` |
| `session_index` | SQLite 索引；`kind=turn_cancelled` 与 JSONL `type` 一致 |
| `state_layer` | 从事件重建状态机；取消收口后不再报 `UnfinishedTurn` |
| `resume_turn` | 只接受最后一个 `TurnStarted` 后既无 `TurnFinished` 也无 `TurnCancelled` 的 tail |

回放不得按「事件类型白名单」跳过未知事件：新增 type 必须先登记布局并同步
`docs/JSONL-COMPAT.md`，否则旧读者会 fail-closed。

## 7. 最小端到端接线

```rust
use trit_host::{AgentHost, ChannelApprover, PermissionGate, PermissionPolicy};

let cancel = trit_orch::CancelToken::new();
let (approver, approvals) = ChannelApprover::new();
let gate = PermissionGate::new(tools, PermissionPolicy::default()).with_approver(approver);
let mut host = AgentHost::new(model, gate).with_cancel(Some(cancel));

std::thread::spawn(move || {
    while let Some(pending) = approvals.next_request() {
        approvals.answer(ui::confirm(&pending));
    }
});

host.run_turn_with_session(&turn, &mut session)?;
```

写路径仍应在外层套 `ClaimingTools` / `WriteGuard`：权限审批决定「要不要做」，
write claim 决定「能在哪里做」，两者不能互相替代。
