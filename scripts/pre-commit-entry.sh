#!/bin/bash
# 由 scripts/install-hooks.sh 安装：本文件是「入口跳板」，不是判定本体。
# shebang 写死 /bin/bash 而不是 `env bash`：Windows 上 env 会按 PATH 找，而 PATH 里
# System32\bash.exe（WSL 转发桩）可能排在 Git 自带 bash 前面（实测：脚本被喂给不认
# `pipefail` 的 shell）。Git for Windows / Linux / macOS 上 /bin/bash 都是真 bash。
# 它被逐字节复制到 .git/hooks/pre-commit（标记即身份证），提交时去找**当前 checkout**
# 的 scripts/pre-commit.sh 并 exec 过去 —— 判定跟着分支走，不会停在装它的那一天。
#
# 为什么不再是整份副本（2026-12-07 实测）：主工作树早年装的副本里
# `grep -c tmp_residue_scan` = 0，同一分支的 scripts/pre-commit.sh = 4。副本把门冻在
# 安装那天，之后新增的第 8 步在这台机器上一次都没跑过，而 install-hooks.sh 的读数
# 看着像"装好了"。跳板没有这个失效面。
set -euo pipefail

root=$(git rev-parse --show-toplevel 2>/dev/null || true)
if [[ -z "$root" ]]; then
  echo "pre-commit 跳板：算不出工作树根 ⇒ 拒绝提交（判定依据自身失效时不许放行）" >&2
  exit 1
fi
gate="$root/scripts/pre-commit.sh"

# 接线探针：只报告解析到哪个判定文件就退出，不跑门。install-hooks.sh 靠它判「装了有没有门」，
# 不必为此真跑一遍十来分钟的链。
if [[ "${TRIT_HOOK_PROBE:-}" == 1 ]]; then
  printf 'pre-commit 入口：%s\n' "$gate"
  exit 0
fi

if [[ ! -f "$gate" ]]; then
  cat >&2 <<EOF
============================================================
 提交被拒绝：跳板找不到判定文件（fail-closed）
------------------------------------------------------------
 跳板在：$0
 找的是：$gate

 当前 checkout 的分支里没有这道门（或钩子是另一条分支装的）。宁可在提交时拦一次，
 也不要在"机器上看着有门"的读数下悄悄放行。
 恢复：确认分支上有 scripts/pre-commit.sh，然后 \`bash scripts/install-hooks.sh\`。
============================================================
EOF
  exit 1
fi

# 用「正在跑本文件的那个 bash」执行判定本体，而不是 `exec bash`：Windows 上 PATH 里
# System32\bash.exe（WSL 转发桩）可能排在 Git 的 bash 前面，实测会把 bash 脚本喂给
# 不认 `pipefail` 的 shell。跳板本身就是被 bash 起来的，$BASH 已经是真路径。
exec "${BASH:-/bin/bash}" "$gate" "$@"
