#!/usr/bin/env bash
# 由 scripts/install-hooks.sh 安装：本文件被逐字节复制到仓库 hooks/pre-commit，
# 那行标记就是它的身份证——安装脚本靠标记判断目标是不是自己装的，绝不做静默覆盖。
# 本地提交门：落点预判 → 格式 → 密钥 → lint → git 规范 → 磁盘落点 → 去重 → 存在性声明；`--with-tests` 追加整工作区测试。
# 与 CI 的对应关系见 docs/BUILD-AND-CI.md；判红口径见 HANDOFF-SAFETY.md。
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

python_bin="${PYTHON:-python3}"
if ! command -v "$python_bin" >/dev/null 2>&1; then
  python_bin=python
fi

echo "[0/7] 落点预判：CARGO_TARGET_DIR 落在禁区就不许在本机编译"
# 钩子最容易踩的坑不是漏判，是「为了跑钩子先把几个 GB 写进系统卷」。这一步只决定
# 后面 cargo 两步跑不跑；正式判定仍在第 5 步，跳过的原因会打印出来，不静默。
disk_json=$(mktemp "${TMPDIR:-/tmp}/trit-disk-preview.XXXXXX")
"$python_bin" scripts/disk_policy_scan.py --root . --json >"$disk_json" 2>/dev/null || true
allow_cargo=$("$python_bin" - "$disk_json" <<'PY'
import json
import sys

try:
    with open(sys.argv[1], encoding="utf-8") as handle:
        report = json.load(handle)
except Exception:
    # 报告读不出来：按「落点没证明过」处理，宁可不在本机编译。
    print("no")
    raise SystemExit(0)
for item in report.get("placements", []):
    if item.get("source") == "env:CARGO_TARGET_DIR" and item.get("problems"):
        print("no")
        break
else:
    print("yes")
PY
)
rm -f "$disk_json"
if [[ "$allow_cargo" != yes ]]; then
  echo "  预判：CARGO_TARGET_DIR 的落点不合格 ⇒ 跳过 clippy 与 --with-tests"
  echo "        先 export CARGO_TARGET_DIR=<SSD 上的非系统卷>，否则第一次编译就把产物写进禁区"
fi

echo "[1/7] cargo fmt --all -- --check"
RUSTC_WRAPPER= cargo fmt --all -- --check

echo "[2/7] 高置信度密钥扫描"
"$python_bin" scripts/secret_scan.py --root .

echo "[3/7] cargo clippy --workspace --all-targets -- -D warnings"
if [[ "$allow_cargo" == yes ]]; then
  RUSTC_WRAPPER= cargo clippy --workspace --all-targets -- -D warnings
else
  echo "[3/7] 已跳过（见 [0/7]）：CI 上仍会判"
fi

echo "[4/7] git 规范门"
# 待提交信息在 COMMIT_EDITMSG 里；worktree 下 `.git` 是文件，必须问 git 要路径——
# 写死 .git/COMMIT_EDITMSG 会让这一步在 worktree 里永远判不到提交信息（绿是空转出来的）。
message_args=()
editmsg=$(git rev-parse --git-path COMMIT_EDITMSG)
if [[ -f "$editmsg" ]]; then
  message_args=(--message-file "$editmsg")
fi
"$python_bin" scripts/git_policy_scan.py --root . --check ${message_args[@]+"${message_args[@]}"}

echo "[5/7] 磁盘落点门"
"$python_bin" scripts/disk_policy_scan.py --root . --check

echo "[6/7] 重复实现门"
"$python_bin" scripts/dedupe_scan.py --root . --check

echo "[7/7] 存在性声明门"
"$python_bin" scripts/claim_scan.py --root . --check

if [[ "${1:-}" == "--with-tests" ]]; then
  if [[ "$allow_cargo" == yes ]]; then
    echo "[extra] cargo test --workspace --no-fail-fast"
    RUSTC_WRAPPER= cargo test --workspace --no-fail-fast
  else
    echo "[extra] 已跳过 cargo test（见 [0/7]）"
  fi
fi

echo "pre-commit: ok"
