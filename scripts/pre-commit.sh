#!/usr/bin/env bash
# 本地提交门：格式 → 密钥 → lint → git 规范 → 磁盘落点 → 去重 → 存在性声明；`--with-tests` 追加整工作区测试。
# 与 CI 的对应关系见 docs/BUILD-AND-CI.md；判红口径见 HANDOFF-SAFETY.md。
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

python_bin="${PYTHON:-python3}"
if ! command -v "$python_bin" >/dev/null 2>&1; then
  python_bin=python
fi

echo "[1/7] cargo fmt --all -- --check"
RUSTC_WRAPPER= cargo fmt --all -- --check

echo "[2/7] 高置信度密钥扫描"
"$python_bin" scripts/secret_scan.py --root .

echo "[3/7] cargo clippy --workspace --all-targets -- -D warnings"
RUSTC_WRAPPER= cargo clippy --workspace --all-targets -- -D warnings

echo "[4/7] git 规范门"
# 待提交信息在 COMMIT_EDITMSG 里；没有就只判分支与已跟踪产物。
message_args=()
if [[ -f .git/COMMIT_EDITMSG ]]; then
  message_args=(--message-file .git/COMMIT_EDITMSG)
fi
"$python_bin" scripts/git_policy_scan.py --root . --check ${message_args[@]+"${message_args[@]}"}

echo "[5/7] 磁盘落点门"
"$python_bin" scripts/disk_policy_scan.py --root . --check

echo "[6/7] 重复实现门"
"$python_bin" scripts/dedupe_scan.py --root . --check

echo "[7/7] 存在性声明门"
"$python_bin" scripts/claim_scan.py --root . --check

if [[ "${1:-}" == "--with-tests" ]]; then
  echo "[extra] cargo test --workspace"
  RUSTC_WRAPPER= cargo test --workspace
fi

echo "pre-commit: ok"
