# 存在性声明规范

机器契约：[`docs/agent-claim-policy.json`](agent-claim-policy.json)。
检索范围：[`docs/agent-inventory.json`](agent-inventory.json)。
声明台账：[`docs/agent-claims.json`](agent-claims.json)。
机器门：[`scripts/claim_scan.py`](../scripts/claim_scan.py)。

## 为什么

「模型说我没写这个」是智能体最常见的认知错误：它只看了当前仓库、当前文件、当前上下文，
就宣称某个能力不存在，而实现其实在主库或另一个 crate 里。

这次就是实例：`trit-orch` 里早就写好了 `compaction_gate`（Keep/Prune/Summarize 三档 + 三值安全门），
但 `trit-host` 里一个调用方都没有，于是「上下文压缩没有」这句话既像真的、又是假的。
主库 `trit` 里还有一份可直接移植的 `tools/context_window.py`。

## 规矩

1. 任何「没有 / 不存在 / 未实现 / 没写 / 缺少」的声明，先跨**全部注册仓库**检索。
2. 声明要登记进台账；登记时门会真检索一遍，**检索到就拒绝登记**（退出码 1，并列出位置）。
3. `--check` 不信任台账里的结论，对每条声明重新检索，检索到即判红（认知错误）。
4. 任何一个注册仓库不可检索（路径不存在、不是 git 仓库、git 跑不起来）一律判红：
   **查不到不等于没有**。

## 怎么跑

```bash
python scripts/claim_scan.py --verify "compaction_gate" --kind symbol
python scripts/claim_scan.py --assert-absent "zzz" --kind symbol --claim "本仓没有 zzz" --by <agent>
python scripts/claim_scan.py --check
python scripts/claim_scan.py --check --json
python scripts/claim_scan.py --check --scan-text   # 额外提醒文档里的缺席声明行（只警告）
```

检索用 `git grep -n -I --untracked -F`（纯字面量），词边界由脚本自己复核：`symbol` 要求整词、`path` 按仓库相对路径、`text` 按字面子串。
判定不许外包给正则方言——`-E` 里的 GNU `\b` 在 BSD（macOS）上不是词边界，会把「有实现」读成「查不到」，门在某个平台上静默失效。
未跟踪文件也检索——刚写完还没提交的实现同样算数。

## 边界

- 门只能拦**写进台账**的声明。聊天里口头说的「没有」，机器判不了；靠规矩与 `--verify` 回执。
- 文档文本扫描（`--scan-text`）只提醒不判红：一行里的「没有 `False`」可能只是在说某个变体不参与，
  语义不是机器可判的。噪声大，默认不开。
- 清单少登记一个仓库，就等于允许智能体对它视而不见——改清单要当作改口径来审。
