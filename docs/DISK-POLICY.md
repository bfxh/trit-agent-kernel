# 磁盘落点规范

机器契约：[`docs/agent-disk-policy.json`](agent-disk-policy.json)（`trit.agent-disk-policy/v1`）。
机器门：[`scripts/disk_policy_scan.py`](../scripts/disk_policy_scan.py)。
契约测试：`crates/trit-host/tests/agent_policy.rs`。

## 一句话

**智能体为项目产生的负载，不得落在系统卷或机械盘上。**

## 管什么、不管什么

| 类别 | 管不管 | 为什么 |
|---|---|---|
| 构建产物（`target/`、`dist/` 里的东西） | 管 | 一次全量构建就是几个 GB |
| 依赖缓存（`CARGO_HOME`、npm / pip / gradle 缓存） | 管 | 海量小文件，最吃随机 IO |
| 工具链（`RUSTUP_HOME`） | 管 | 单套 1.7G–2.1G，本机有 17 套 |
| 临时目录（`TEMP` / `TMP` / `TMPDIR`） | 管 | 每个小文件操作都要过它 |
| worktree 里的产物 | 管 | 多智能体会话在 worktree 里编译，只看主仓库会漏 |
| **源码树本身** | **不管** | 它不是编译或运行负载；挪走只会让 git 与编辑器路径变长、跨盘 diff 更慢 |
| 远端 CI 机器上的路径 | 不管 | 本机磁盘图对它们没有意义 |

源码树豁免是本规范里唯一一条「看起来该管但不管」的，写在这里是为了让它可以被推翻：
如果你要的是连源码也不许放系统盘，改 `scope.source_checkout_exempt` 一行即可。

## 为什么是这两条禁令

- **系统卷**：写满的表现不是变慢，是构建中途失败、产物写一半。系统盘同时扛页面文件与
  更新缓存，编译时两边抢 IO 队列。
- **机械盘**：编译是海量小文件随机读写，机械盘上会慢到抵消一切空间收益。临时目录放
  机械盘上，连每次小文件操作都变慢。

所以「搬到机械盘腾空间」这类做法只在放**冷数据**时成立，热路径一个都不该过去。

## 怎么判

```bash
python scripts/disk_policy_scan.py --check          # 人读
python scripts/disk_policy_scan.py --check --json   # 机器读
```

判定口径分四档：

| 情况 | 判定 |
|---|---|
| 环境变量已设置，或仓库里显式声明了重定向 | 落点不对就是**红** |
| 环境变量未设置，按默认落点会落在坏盘上 | **警告**，不判红 |
| 主仓库 / worktree 里**已经存在**产物目录 | 落点不对就是**红** |
| 仓库与 worktree 之外**已经存在**的同级 / 卷根负载目录 | **警告并逐条点名**，不判红 |

「未设置只警告」是有意的：还没真的写下去，判红会让人连仓库都建不起来；
但下一次构建就会写到那里，所以必须看得见。等产物真的出现，同一条就变红。

### 登记名单之外的散落负载

`git worktree list` 只认登记过的目录。会话在盘根留下 `cargo-target/`、`<仓库名>-build/`
这类目录，产物扫描就永远碰不到——门报绿，机械盘上却躺着几十 GB。所以现在额外扫两处：
仓库的**同级目录**与盘图里**每个卷的根**（只往下看一层，判定标准是「名字含 target」
或「里面装着产物目录」，别人的源码树不算负载）。

这一档**点名但不拦**：既成事实不是本次提交产生的，拦住提交只会让人去找绕过开关，
而绕过之后连名字都看不见了。要看计数与清单：

```bash
python scripts/disk_policy_scan.py --check | grep 同级负载扫描   # 扫了几个根、命中几候选、点名几条
python scripts/disk_policy_scan.py --check --json | python -c "import json,sys;print(json.load(sys.stdin)['sibling_scan'])"
```

清盘属于另一件事：先确认目录里没有未归档的工作，再删。

### 盘型认不出来就是红

`Get-PhysicalDisk` 报 `Unspecified`、探测命令跑不起来、盘图解析失败——一律判红。
保护措施自身失效导致敞开，比漏检更危险。

## 怎么改（不要靠人记）

想让某个缓存换地方，改环境变量或仓库里的声明，不要改本文件：

```bash
# 例：npm 缓存现在默认落在系统卷上
export npm_config_cache=E:/npm-cache
```

改完跑一次 `python scripts/disk_policy_scan.py --check` 确认变绿。

## 与模型无关

这条规范约束**所有现在与将来的模型与 provider**。模型不得自带磁盘偏好、路径习惯或
默认临时目录位置——换模型、换 provider、换会话都不改变落点规则。
