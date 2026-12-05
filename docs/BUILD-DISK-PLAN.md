# 构建负载落盘方案（只出方案，未改动系统）

日期：2026-12-06
范围：**方案文档，不执行任何系统改动**。所有命令都需要你自己确认后再跑。

## 一、先纠正前提：现状和你以为的不一样

你说「不想让 CI、编译这类生产力负载跑在系统盘和机械盘上」。实测下来，
**这件事基本已经做完了**，而真正的问题在别处。

| 负载 | 实际位置 | 物理盘 | 说明 |
|---|---|---|---|
| 源码仓库 `trit-kernel` | `C:\Users\lbx13\trit-kernel` | NVMe SSD | 15M，其中 `.git` 6.8M |
| `CARGO_HOME`（registry / git / bin） | `E:\cargo-home` | NVMe SSD | `~/.cargo` 是指向它的符号链接 |
| `RUSTUP_HOME`（工具链） | `E:\rustup-home` | NVMe SSD | `~/.rustup` 是指向它的符号链接 |
| `CARGO_TARGET_DIR`（编译产物） | `E:\cargo-target-trit` | NVMe SSD | 7.3G；仓库里没有本地 `target/` |
| `TEMP` / `TMP` | `E:\tmp` | NVMe SSD | Windows 视角确认 `TEMP=E:\tmp` |
| 自托管 CI runner | 不存在 | — | `.github/workflows` 四个都跑在 GitHub 托管 |

结论：**编译、依赖缓存、工具链、临时目录没有一个在 C: 上，机械盘 F: 完全没碰。**
留在 C: 的只有 15M 的源码树。

## 二、真正的问题：SSD 已经满了，而它是唯一的构建落点

| 分区 | 容量 | 已用 | 剩余 | 物理盘 |
|---|---|---|---|---|
| C: 系统 | 308G | 279G | **8.9G** | NVMe SSD（Disk 1） |
| D: 数据 | 345G | 331G | **14G** | NVMe SSD（Disk 1） |
| E: 文档 | 344G | 299G | **23G** | NVMe SSD（Disk 1） |
| F: | 4.0T | 375G | **3.3T** | SATA 机械盘（Disk 0） |

两个关键事实：

1. **C: / D: / E: 是同一块 1TB NVMe 上的三个分区。** 把东西从 C: 挪到 E: 只是换了分区，
   物理盘没变，IO 特性完全一样。真正的「换盘」只有 F:，而 F: 是机械盘。
2. **所有构建流量现在都挤在 E:，而 E: 只剩 23G。** 一次全量 `cargo test` 的产物是 7.3G，
   再加上工具链与 registry，E: 随时会写满。写满的后果不是「慢」，是构建中途失败、
   产物写一半。

所以「搬走」这个动作目前**没有目标地**：SSD 没空间，机械盘你不想用。
方案的重点因此不是搬迁，而是先给 SSD 腾出空间。

## 三、方案（按优先级）

### 阶段 0：E: 上的构建相关占用（已实测，不改任何东西）

| 目录 | 体积 | 说明 |
|---|---|---|
| `E:\cargo-target-trit` | 7.3G | 编译产物，全量一次 |
| `E:\rustup-home\toolchains` | **约 30G** | **17 套工具链**，单套 1.7G–2.1G |
| `E:\cargo-home\registry` | 2.4G | 依赖源缓存 |
| `E:\cargo-home\git` | 0.16G | git 依赖 |
| `E:\cargo-home\bin` | 0.55G | cargo / rustup 等可执行文件 |
| `E:\cargo-home\advisory-db` | 9M | 安全公告库 |

**最大的发现：`rustup-home` 才是 E: 的头号占用，不是编译产物。**
17 套工具链里绝大多数是历史版本：

```text
1.100.0-gnu / 1.100.0-msvc / 1.100.1-gnu / 1.80.0-gnu
1.88-gnu / 1.88.0-gnu / 1.88.0-msvc
1.89.0-gnu / 1.89.0-msvc / 1.96.0-gnu / 1.96.0-msvc
1.99.0-gnu / 1.99.0-msvc
nightly-gnu / nightly-msvc / stable-gnu / stable-msvc
```

本仓库 `rust-toolchain.toml` 钉的是 `1.100.1-x86_64-pc-windows-gnu`。也就是说
**只有 1 套是当前必需的，其余 16 套合计约 28G 纯粹是历史包袱。**

清掉它们的命令（**需要你自己确认后执行，本方案不代跑**）：

```bash
# 先看清哪些工具链还在被引用
rustup toolchain list
rustup default

# 逐个卸载用不到的；卸载是删 E:\rustup-home\toolchains 下的目录
rustup toolchain uninstall 1.80.0-x86_64-pc-windows-gnu
```

注意两点：

- 卸载工具链**不影响**已编译产物（`cargo-target-trit` 里的二进制还在），
  但下次要重新编译就得重新下载工具链——**离线环境先确认能联网**。
- `nightly` / `stable` 这类别名指向的具体版本要先查清再决定，
  别把别的项目在用的工具链卸掉。

### 阶段 1：在 SSD 上腾空间（收益最大，风险最低）

按投入产出排序：

1. **先卸历史工具链（见阶段 0）。** 收益约 28G，是下面所有清理里最大的一项，
   而且不像删 registry 那样会影响当前构建。

2. **清历史构建产物。** `cargo clean` 会删掉全部 7.3G，但下次全量重建要很久。
   更稳的做法是只清不再用的 profile 与旧依赖：

   ```bash
   # 先看清楚有哪些 profile 目录，别直接删
   ls -1 /e/cargo-target-trit
   ```

3. **清 cargo registry 里用不到的版本。**

   ```bash
   # 先看体积，再决定；这一步会删掉本地缓存的 crate 源
   du -sh /e/cargo-home/registry
   ```

   删掉之后下次构建要重新下载，离线环境下会直接失败——**这一条只在能联网时做**。

4. **清 `/e/tmp` 里早就没用的临时目录。** 这台机器上已经有若干工具把临时目录指向
   `E:\tmp`，容易堆积。

5. **C: 上的 279G 是什么。** 这是本题最大的未知数，也是最大的潜在收益。
   先做一次只读普查（不动任何文件）：

   ```bash
   du -sh /c/Users/lbx13/* 2>/dev/null | sort -rh | head -20
   du -sh /c/* 2>/dev/null | sort -rh | head -12
   ```

   找到占用大头之后再谈怎么清。**在没看清之前不要删任何东西。**

### 阶段 2：给构建负载一个独立的物理盘（真正的解）

SSD 三分区全满说明 1TB 已经不够用。加一块 NVMe 是唯一能同时满足
「不在系统盘」和「不在机械盘」的做法：

- 装第二块 NVMe，单独一个分区，专门放 `CARGO_HOME` / `RUSTUP_HOME` /
  `CARGO_TARGET_DIR` / `TEMP`。
- 好处不只是空间：构建 IO 与系统盘 IO 分离，全量编译不再和系统抢队列。
- 这需要你决定买不买、装不装。**本方案不代你执行。**

### 阶段 3：如果暂时不加盘：把冷数据挪到 F:（机械盘）

F: 有 3.3T 空闲，是目前唯一有空间的地方。原则是**只放冷数据，不放热路径**：

- 可以放：归档产物、构建日志、历史快照、备份、下载的依赖 tarball。
- 不要放：`CARGO_TARGET_DIR`、`CARGO_HOME`、`TEMP`。机械盘上编译会慢到
  抵消一切空间收益，而且 `TEMP` 在机械盘上会让每次小文件操作都变慢。

也就是说：**F: 用来腾 SSD 的空间，但不让它参与编译。**

## 四、明确不做的

- 不改 `CARGO_TARGET_DIR` / `CARGO_HOME` / `RUSTUP_HOME` 现有指向。它们已经正确，
  改到别处只会把负载从一块满的盘挪到另一块满的盘。
- 不把任何构建路径指到 F:（机械盘）。
- 不做分区调整（缩 C: 扩 E: 之类）。分区操作有数据风险，且 C:/D:/E: 同盘，
  调整只改边界、不改容量。
- 不删除任何目录。所有清理命令都留给你自己确认。

## 五、现状速查

```bash
# 物理盘与分区对应关系
powershell -NoProfile -Command "Get-PhysicalDisk | Select DeviceId,MediaType,Size,BusType"
powershell -NoProfile -Command "Get-Volume | Select DriveLetter,FileSystemLabel,SizeRemaining,Size"

# 构建相关环境变量
env | grep -iE '^(CARGO|RUSTUP|TMP|TEMP)='
```
