#!/usr/bin/env bash
# 本地提交门：格式 → 密钥 → lint；`--with-tests` 追加整工作区测试。
# 与 CI 的对应关系见 docs/BUILD-AND-CI.md；判红口径见 HANDOFF-SAFETY.md。
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

python_bin="${PYTHON:-python3}"
if ! command -v "$python_bin" >/dev/null 2>&1; then
  python_bin=python
fi

echo "[1/3] cargo fmt --all -- --check"
RUSTC_WRAPPER= cargo fmt --all -- --check

echo "[2/3] 高置信度密钥扫描"
"$python_bin" scripts/secret_scan.py --root .

echo "[3/3] cargo clippy --workspace --all-targets -- -D warnings"
RUSTC_WRAPPER= cargo clippy --workspace --all-targets -- -D warnings

if [[ "${1:-}" == "--with-tests" ]]; then
  echo "[extra] cargo test --workspace"
  RUSTC_WRAPPER= cargo test --workspace
fi

echo "pre-commit: ok"
