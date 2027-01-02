#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

python3 scripts/fmt_check.py

echo "[1/4] Verifying USP models and Rust replay..."
python3 scripts/verify-usp.py --replays-only

echo "[2/4] Running cargo clippy..."
cargo clippy --locked --workspace --all-targets -- -D warnings

echo "[3/4] Running cargo test (includes deterministic wire-size & zero-alloc gates)..."
if [[ -n "${UNBEZEL_GATE_SERIAL_TESTS:-}" || -n "${CI:-}" ]]; then
  RUST_TEST_THREADS="${RUST_TEST_THREADS:-2}" cargo test --locked --workspace
elif command -v cargo-nextest >/dev/null 2>&1; then
  cargo nextest run --locked --workspace --profile gate
  RUST_TEST_THREADS="${RUST_TEST_THREADS:-2}" cargo test --locked --workspace --doc
else
  python3 scripts/run_workspace_tests.py
fi

echo "[4/4] Running release performance gate..."
RUST_TEST_THREADS="${RUST_TEST_THREADS:-2}" cargo perf-gate

echo ""
echo "All quality and performance gates PASSED."

TARGET_DIR="${CARGO_TARGET_DIR:-target}"
WARN_GIB="${UNBEZEL_TARGET_WARN_GIB:-25}"
STAMP_FILE="${TARGET_DIR}/.last-size-check"
CHECK_SIZE="${UNBEZEL_CHECK_TARGET_SIZE:-0}"
if [[ "${CHECK_SIZE}" != "1" && -d "${TARGET_DIR}" ]]; then
  if [[ ! -f "${STAMP_FILE}" ]] || [[ -n "$(find "${STAMP_FILE}" -mmin +1440 2>/dev/null || true)" ]]; then
    CHECK_SIZE="1"
  fi
fi
if [[ "${CHECK_SIZE}" == "1" && "${WARN_GIB}" =~ ^[0-9]+$ ]] && (( WARN_GIB > 0 )) && [[ -d "${TARGET_DIR}" ]]; then
  TARGET_KB="$(du -sk "${TARGET_DIR}" 2>/dev/null | awk '{print $1}' || echo 0)"
  touch "${STAMP_FILE}" 2>/dev/null || true
  if [[ "${TARGET_KB}" =~ ^[0-9]+$ ]] && (( TARGET_KB > WARN_GIB * 1024 * 1024 )); then
    TARGET_GIB="$(( (TARGET_KB + 1048575) / 1048576 ))"
    echo ""
    echo "Warning: ${TARGET_DIR} is ~${TARGET_GIB} GiB (threshold: ${WARN_GIB} GiB)."
    echo "  Prune stale build caches: bash scripts/clean-target.sh [--cross]"
    echo "  Or reset dev profile:     cargo clean --profile dev"
  fi
fi
