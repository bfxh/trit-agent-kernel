#!/usr/bin/env bash
# 前端接入验收：契约、高压、golden 对拍、交互能力。
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

echo "== frontend_contract =="
cargo test -p trit-host --test frontend_contract

echo "== frontend_scale =="
cargo test -p trit-host --test frontend_scale

echo "== gate report vs golden =="
cargo run -q -p trit-host --example frontend_gate -- \
  --capabilities docs/fixtures/frontend/capabilities.json \
  --request docs/fixtures/frontend/gate-request.json \
  --verify docs/fixtures/frontend/gate-report.golden.json

echo "== turn cancel =="
cargo test -p trit-host --test turn

echo "== interactive permissions =="
cargo test -p trit-host --lib permissions

echo "frontend contract: ok"
