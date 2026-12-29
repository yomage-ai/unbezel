#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

echo "[1/4] Verifying USP models and Rust replay..."
python3 scripts/verify-usp.py

echo "[2/4] Running cargo clippy..."
cargo clippy --workspace --all-targets -- -D warnings

echo "[3/4] Running cargo test (includes deterministic wire-size & zero-alloc gates)..."
cargo test --workspace

echo "[4/4] Running release performance gate..."
cargo perf-gate

echo ""
echo "All quality and performance gates PASSED."
