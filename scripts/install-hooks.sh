#!/usr/bin/env bash
# 安装本地 pre-commit 钩子（复制而非软链，Windows 也能用）。
set -euo pipefail
root=$(git rev-parse --show-toplevel)
target="$root/.git/hooks/pre-commit"
cp "$root/scripts/pre-commit.sh" "$target"
chmod +x "$target"
echo "已安装 pre-commit：$target"
echo "卸载：rm \"$target\""
