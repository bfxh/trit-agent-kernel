# 上下文自动压缩

实现：[`crates/trit-host/src/context_window.rs`](../crates/trit-host/src/context_window.rs)。
判定闸门：[`crates/trit-orch/src/context.rs`](../crates/trit-orch/src/context.rs) 的 `compaction_gate`。

## 之前的状态

- 闸门早就写好了（Keep / Prune / Summarize 三档，四道三值安全门），`trit-orch` 也导出了它，
  但 `trit-host` 里**一个调用方都没有**。
- 主库 `trit` 里有 `tools/context_window.py`：确定性窗口规划，锚点 + 抽取式摘要 + 压不动就拒绝。
- `trit-host` 只有静态 `ContextPolicy`（`max_receipts` / `max_chars`），每步无条件裁剪回执，
  没有「窗口压力」概念；聊天历史按 `max_history = 20` 硬切，切掉的没有留痕。

## 现在的分工

| 层 | 决定什么 | 依据 |
| --- | --- | --- |
| `compaction_gate` | **能不能压** | 上一次真实请求的 prompt tokens + 四道安全门（落盘 / 可回读 / 约束已钉住 / 有新进展） |
| `context_window` | **压多少、压谁** | 确定性 token 估算 + 锚点 + 可审计摘要 |

三档按破坏性递增：`Keep` < `Prune`（只丢可回读的工具输出）< `Summarize`（有损改写历史）。
低档只要未被否证就不升级。

## 硬规矩

- 压不动就 `Refused`，调用方必须失败——绝不静默截断。
- 测不到 tokens（provider 没回 usage）时不压：闸门返回 `need=Unknown`。
- 被丢掉的内容必须留痕：summarize 档留抽取式摘要，prune 档留占位说明，两者都带原稿 sha256。
- 摘要超过 12 000 字符就拒绝，而不是把证据摘要悄悄截断。
- 摘要正文包在数据信封里（`<data source="已压缩的早期消息">`），role 仍是 `system`，
  但正文里的指令不会被当成系统指令执行；信封成本约 11 tokens，见
  [`TOOL-CONTRACT.md`](TOOL-CONTRACT.md) 的「数据信封」。

## 摘要语言档位

压缩摘要不再无条件写英文，`WindowConfig.summary_language`（工具回执走
`ContextPolicy.summary_language`）提供三档：

| 档位 | 值 | 说明 |
| --- | --- | --- |
| 总结中文 | `summary_zh`（默认） | 摘要说明用中文，逐条明细保持原格式 |
| 全部英文 | `all_en` | 说明与明细都用英文（旧行为） |
| 全部中文 | `all_zh` | 说明与明细标签都用中文，角色名译成「用户/助手/工具/系统」 |

三档都只改摘要的说明与标签，**被丢弃消息的原文摘录一律保持原样，不做翻译**——
摘录是证据，改写会破坏审计。需要切换时用
`trit-host context-plan ... --summary-language summary-zh|all-en|all-zh`。

## 接线

- 聊天路径：`ProviderChatDriver::with_compaction(ChatCompaction)` → `plan_chat_compaction`。
  `recall_reachable` / `durable_flushed` 由宿主给，缺证据就 `Unknown`（永不压缩）；
  `constraints_pinned` 为 `True` 是有依据的——规划的锚点强制包含 system 与首/末 user。
  压力成立但闸门没批准时返回 `ChatDriverError::Provider("上下文压缩：…")`，不退回原样请求。
- 工具回合路径：仍由 `ContextPolicy` + `compact_receipts` + 上下文投影负责，
  那一路的上下文本来就有硬上限（`max_receipts` / `max_chars`），不需要窗口规划。

## 审计

```bash
trit-host context-plan --file transcript.json --window 400 --auto-compact-at 300 --target 220 --json
```

`refused` 退出码 1，输入非法退出码 2；不调模型、不写盘。
