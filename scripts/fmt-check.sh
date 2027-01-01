#!/usr/bin/env bash
set -euo pipefail

# Checks Rust formatting without forcing unrelated churn across untouched legacy files.
#
# Modes:
#   ./scripts/fmt-check.sh                     # hunk-level check on modified .rs + full check on new .rs
#   ./scripts/fmt-check.sh --base <git-ref>    # compare changed .rs files against <git-ref>
#   ./scripts/fmt-check.sh --full-files        # full-file check on all changed/new .rs files
#   ./scripts/fmt-check.sh --all               # full-file check across the entire workspace

cd "$(dirname "$0")/.."

MODE="changed"
BASE_REF=""
FILTER_FILES=()

while [[ $# -gt 0 ]]; do
  case "$1" in
    --all)
      MODE="all"
      shift
      ;;
    --full-files)
      MODE="full-files"
      shift
      ;;
    --base)
      BASE_REF="$2"
      shift 2
      ;;
    --files)
      shift
      while [[ $# -gt 0 && "$1" != --* ]]; do
        FILTER_FILES+=("$1")
        shift
      done
      ;;
    -h|--help)
      echo "Usage: $0 [--all | --full-files] [--base <git-ref>] [--files <path>...]"
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

if [[ "$MODE" == "all" ]]; then
  exec cargo fmt --all -- --check
fi

if [[ -z "$BASE_REF" ]]; then
  if [[ -n "${GITHUB_BASE_REF:-}" ]] && git rev-parse --verify "origin/${GITHUB_BASE_REF}" >/dev/null 2>&1; then
    BASE_REF="origin/${GITHUB_BASE_REF}"
  elif git rev-parse --verify origin/main >/dev/null 2>&1; then
    BASE_REF="origin/main"
  elif git rev-parse --verify HEAD~1 >/dev/null 2>&1; then
    BASE_REF="HEAD~1"
  else
    BASE_REF="HEAD"
  fi
fi

MERGE_BASE="$(git merge-base HEAD "$BASE_REF" 2>/dev/null || echo "$BASE_REF")"

if [[ "$MODE" == "full-files" ]]; then
  CHANGED_RS=()
  if [[ ${#FILTER_FILES[@]} -gt 0 ]]; then
    for file in "${FILTER_FILES[@]}"; do
      [[ -f "$file" ]] && CHANGED_RS+=("$file")
    done
  else
    while IFS= read -r file; do
      [[ -n "$file" && -f "$file" ]] && CHANGED_RS+=("$file")
    done < <(
      {
        git diff --name-only --diff-filter=ACMR "${MERGE_BASE}" -- '*.rs'
        git ls-files --others --exclude-standard -- '*.rs'
      } | sort -u
    )
  fi

  if [[ ${#CHANGED_RS[@]} -eq 0 ]]; then
    echo "No changed Rust files to check."
    exit 0
  fi

  echo "Checking full-file rustfmt on ${#CHANGED_RS[@]} Rust file(s) (base=${MERGE_BASE:0:10})..."
  rustfmt --config-path rustfmt.toml --check "${CHANGED_RS[@]}"
  echo "rustfmt check PASSED."
  exit 0
fi

exec python3 scripts/fmt_check.py "$MERGE_BASE" ${FILTER_FILES[@]+"${FILTER_FILES[@]}"}
