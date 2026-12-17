#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

echo "[1/3] Running cargo clippy..."
cargo clippy --workspace --all-targets -- -D warnings

echo "[2/3] Running cargo test (includes deterministic wire-size & zero-alloc gates)..."
cargo test --workspace

echo "[3/3] Running release performance gate..."
cargo perf-gate

echo ""
echo "All quality and performance gates PASSED."
