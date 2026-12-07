# 构建与测试问题台账：这条红是代码的，还是机器的

红分两种：**代码真红**和**本机 / CI 环境红**。混着判的代价不对称——把环境红拿去改代码会
引入追不存在问题的补丁，把真红当成"重启就好"则让它活到下一个发布版本。所以这里只记
**已经判过并留下复算命令**的条目；没判完的写明"未判"，而不是不写。

判"真红 vs 环境"的固定三问：

1. 同一条命令连续跑 2 次以上，结论稳吗？稳 ⇒ 不像抖动。
2. 换一个无关维度切一刀（profile / 平台 / 过滤到单例 / 少传一个 API 参数），
   红跟着切吗？跟着切 ⇒ 是那条路径的代码，不是机器。
3. 判据能不能变成一条命令复算？写不出来就还没判完。

---

## 1. `--release` 下 6 例沙箱红（`CreateProcessW` os error 87）——真红，已修

- **现象**：`cargo test --release -p trit-host --lib appcontainer` 红 4 例
  （`captured_run_*`），`peer_link::tests::approved_control_*` 红 2 例；
  全部同一个 `Err`：`CreateProcessW 调用失败：参数错误。 (os error 87)`。
  同一条命令在 debug 下 6 例全绿。**判红不看 profile** 是这里的陷阱：只看 debug 会得出"没有红"。
- **判定**：代码真红。三次 A/B 把它钉死（都在同一台中文 Windows 上）：

  | 实验 | 结果 | 说明 |
  | --- | --- | --- |
  | 把 `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` 那次 `UpdateProcThreadAttribute` 跳过（属性数降到 1） | release **绿** | 红只在带句柄列表这条路上 |
  | 只把句柄数组换成 `Box::new([...])` | release **仍红** | 不是"栈槽被复用"这么简单 |
  | 同一数组换成 `Box::leak(...)` | release **绿** | 存储必须真正稳定地活到 `CreateProcessW` |
  | 数组上提到函数作用域（`let mut inheritable`，块内赋值） | release **绿** | 采纳的形态：改动最小、不泄漏 |

- **根因**：`UpdateProcThreadAttribute` **只记指针，不复制值**；真正读发生在 `CreateProcessW` 内部。
  原代码里 `inheritable` 是 `if capturing {}` 块内的临时数组，块内之后没人再读它，
  于是优化器有权回收那块存储——release 下 `CreateProcessW` 读到的是垃圾句柄 ⇒ 87。
  debug 恰好没事，因为那块栈内存还没被别人用过。"看起来是偶发"其实是**确定的编译器行为**。
- **修法**：数组声明上提到函数作用域；并在 `CreateProcessW` 之后加一条
  `std::hint::black_box((&capabilities, &inheritable))`。
  如实记录：单独删掉这条 `black_box`，当前代码生成下**仍然绿**（上提本身已足够）。
  留它是因为"够不够"取决于优化器今天的行为，而不是任何契约——这条读起来像噪音的语句
  把"属性值必须活过那次调用"写成代码里可见的约束。
- **复算**：

  ```bash
  # 修前红 4 例 / 修后绿（同一条命令）
  TMP=/e/tmp/rel cargo test --release -p trit-host --lib appcontainer
  TMP=/e/tmp/rel cargo test --release -p trit-host --lib peer_link::tests::approved_control
  ```

- **为什么门没拦住**：CI 与 pre-commit 跑的都是 debug（`cargo test --workspace`）。
  这类"只在优化后现形"的红，只有 release 测试跑一遍才看得见。
  建议的 CI 口子见 §4，**要人点头**（动的是必需检查台账，不是代码）。

## 2. `bash: 拒绝访问。 (os error 5)`——环境红，本机已不复现

- **出处**：`/e/tmp/precommit4.log`（一次 pre-commit 全量跑的历史日志），
  `tools::tests::shell_outcome_records_the_real_exit_code` 在 `crates/trit-host/src/tools.rs:2915`
  `unwrap()` 处抛 `Io("bash: 拒绝访问。 (os error 5)")`。
- **判定**：环境红 / 历史红，**不改代码**。证据：
  - 本机 debug 1 次 + release 3 次连续跑同一条测试，全绿（`finished in 0.08s` 量级，不是被过滤掉）；
  - `C:\WINDOWS\System32\bash.exe` 实跑正常：`GNU bash, version 5.2.37(1)-release (x86_64-pc-linux-gnu)`，
    退出码 0 ⇒ WSL 入口没坏；
  - PATH 顺序里 `C:\WINDOWS\System32`（第 19 段）在 Git 的 `bin`（第 56 段）之前 ⇒
    `bash` 解析到的是 WSL 转发器。AppContainer 里跑 WSL 转发器被拒、宿主直接跑没事，
    与该测试当时走的是无沙箱 shell 路径（`allow_unsandboxed_shell = true`）合起来解释得通，
    但**没有留下当次的解析证据**，所以这条只能记成"机制推测 + 现状不复现"。
- **复算**：

  ```bash
  for i in 1 2 3; do cargo test --release -p trit-host --lib tools::tests::shell_outcome; done
  ```

- **要再判的条件**：同一条命令在干净工作树、`TRIT_SANDBOX_DIAG` 之类解析日志留得下来的情况下
  再红一次，就升级成真红重判；只红一次不足以立项改代码。

## 3. CI windows runner 上的 `检查点 I/O 失败: Access is denied. (os error 5)`——未判

- **出处**：`/e/tmp/b11-run2-failed.log`（2026-11-30，`test (windows-latest, stable)`），
  `trit-orch/tests/trace_event_store.rs:182` 的 `concurrent_appends_are_serialized`，
  路径在 runner 的 `AppData\Local\Temp\trit-orch-event-store-concurrent-*.jsonl`。
- **状态**：**未判**。只在历史 CI 上出现过；2026-12-07 / 12-08 的 windows job 全绿
  （`6b83c7d`、`02a28af`），本机从未复现。并发追加撞临时文件句柄，是 Windows 文件共享位的
  常见形状，但没证据就不写成结论。
- **要判就先留证据**：把该用例的失败路径与 `os error` 一起打进 findings（现在是 `unwrap()` 直接抛），
  再按 §1 的三问走一遍。

## 4. 待批：release 沙箱门进 CI

`§1` 那类红 debug 跑看不见。最小的口子是在 windows job 上加一条**过滤到沙箱两族**的 release 测试
（不是整仓 `--release`：那会把 6 例之外不相干的用例一起拖进构建时间里）。
代价是 CI 时长与必需检查台账从 9 条往上加，**这条需要单独点头**，本台账只登记方案不动 `ci.yml`。
