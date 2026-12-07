#!/usr/bin/env bash
# 判定本体：由 scripts/pre-commit-entry.sh（由 scripts/install-hooks.sh 装到钩子目录的跳板）
# 在**当前 checkout** 里执行。装整份副本会把门冻在安装那一天，所以装的从来不是这份文件本身。
# 本地提交门：落点预判 → 格式 → 密钥 → lint → git 规范 → 磁盘落点 → 去重 → 存在性声明 → TMP 残留；
# `--with-tests` 追加整工作区测试。第 0 步先拍临时目录快照，第 8 步只判这期间新增的条目。
# 与 CI 的对应关系见 docs/BUILD-AND-CI.md；判红口径见 HANDOFF-SAFETY.md。
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

python_bin="${PYTHON:-python3}"
if ! command -v "$python_bin" >/dev/null 2>&1; then
  python_bin=python
fi

echo "[0/8] 落点预判：CARGO_TARGET_DIR 落在禁区就不许在本机编译"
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

# 临时目录快照：本机 TEMP 里躺着上万个历史残留，拿空基线判定会让这一步永远红，
# 而永远红的门第二天就有人找绕过开关。这里只判本次提交期间新建的条目；
# 存量看 `python3 scripts/tmp_residue_scan.py --inventory`。
tmp_snap=$(mktemp "${TMPDIR:-/tmp}/trit-tmp-snapshot.XXXXXX")
# 快照文件自己就带 `trit-` 前缀：中途失败退出时不删掉它，等于门给临时目录造了一条新残留。
cleanup_snap() { rm -f "$tmp_snap"; }
trap cleanup_snap EXIT
"$python_bin" scripts/tmp_residue_scan.py --snapshot-out "$tmp_snap" >/dev/null || true
if [[ "$allow_cargo" != yes ]]; then
  echo "  预判：CARGO_TARGET_DIR 的落点不合格 ⇒ 跳过 clippy 与 --with-tests"
  echo "        先 export CARGO_TARGET_DIR=<SSD 上的非系统卷>，否则第一次编译就把产物写进禁区"
fi

echo "[1/8] cargo fmt --all -- --check"
RUSTC_WRAPPER= cargo fmt --all -- --check

echo "[2/8] 高置信度密钥扫描"
"$python_bin" scripts/secret_scan.py --root .

echo "[3/8] cargo clippy --workspace --all-targets -- -D warnings"
if [[ "$allow_cargo" == yes ]]; then
  RUSTC_WRAPPER= cargo clippy --workspace --all-targets -- -D warnings
else
  echo "[3/8] 已跳过（见 [0/8]）：CI 上仍会判"
fi

echo "[4/8] git 规范门"
# 待提交信息在 COMMIT_EDITMSG 里；worktree 下 `.git` 是文件，必须问 git 要路径——
# 写死 .git/COMMIT_EDITMSG 会让这一步在 worktree 里永远判不到提交信息（绿是空转出来的）。
message_args=()
editmsg=$(git rev-parse --git-path COMMIT_EDITMSG)
if [[ -f "$editmsg" ]]; then
  message_args=(--message-file "$editmsg")
fi
"$python_bin" scripts/git_policy_scan.py --root . --check ${message_args[@]+"${message_args[@]}"}

echo "[5/8] 磁盘落点门"
"$python_bin" scripts/disk_policy_scan.py --root . --check

echo "[6/8] 重复实现门"
"$python_bin" scripts/dedupe_scan.py --root . --check

echo "[7/8] 存在性声明门"
"$python_bin" scripts/claim_scan.py --root . --check

if [[ "${1:-}" == "--with-tests" ]]; then
  if [[ "$allow_cargo" == yes ]]; then
    echo "[extra] cargo test --workspace --no-fail-fast"
    RUSTC_WRAPPER= cargo test --workspace --no-fail-fast
  else
    echo "[extra] 已跳过 cargo test（见 [0/8]）"
  fi
fi

echo "[8/8] TMP 残留门"
# 放在 --with-tests 之后：夹具泄漏正是跑测试那一步产生的。
if [[ -s "$tmp_snap" ]]; then
  "$python_bin" scripts/tmp_residue_scan.py --check --baseline "$tmp_snap"
else
  # 快照没拍成 ⇒ 分不清存量与新账，宁可判红也不许当绿。
  "$python_bin" scripts/tmp_residue_scan.py --check
fi
rm -f "$tmp_snap"

echo "pre-commit: ok"
