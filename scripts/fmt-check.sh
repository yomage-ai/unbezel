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

python3 - "$MERGE_BASE" ${FILTER_FILES[@]+"${FILTER_FILES[@]}"} <<'PY'
import difflib
import os
import re
import subprocess
import sys

merge_base = sys.argv[1]
explicit_files = [os.path.normpath(p) for p in sys.argv[2:]]

def run(cmd, *, input_text=None, check=True):
    return subprocess.run(
        cmd,
        input=input_text,
        text=True,
        capture_output=True,
        check=check,
    )

new_files = set()
for p in run(["git", "diff", "--name-only", "--diff-filter=A", merge_base, "--", "*.rs"]).stdout.splitlines():
    if p and os.path.isfile(p):
        new_files.add(os.path.normpath(p))
for p in run(["git", "ls-files", "--others", "--exclude-standard", "--", "*.rs"]).stdout.splitlines():
    if p and os.path.isfile(p):
        new_files.add(os.path.normpath(p))

modified_files = set()
for p in run(["git", "diff", "--name-only", "--diff-filter=MR", merge_base, "--", "*.rs"]).stdout.splitlines():
    if p and os.path.isfile(p):
        norm = os.path.normpath(p)
        if norm not in new_files:
            modified_files.add(norm)

if explicit_files:
    allowed = set(explicit_files)
    new_files &= allowed
    modified_files &= allowed

if not new_files and not modified_files:
    print("No changed Rust files to check.")
    sys.exit(0)

print(
    f"Checking rustfmt (base={merge_base[:10]}): "
    f"{len(new_files)} new file(s) [full], {len(modified_files)} modified file(s) [changed hunks]..."
)

failures = 0

if new_files:
    res = run(
        ["rustfmt", "--config-path", "rustfmt.toml", "--check", *sorted(new_files)],
        check=False,
    )
    if res.returncode != 0:
        failures += 1
        if res.stdout:
            sys.stdout.write(res.stdout)
        if res.stderr:
            sys.stderr.write(res.stderr)

hunk_re = re.compile(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@")

def changed_ranges(path: str) -> list[tuple[int, int]]:
    diff = run(["git", "diff", "-U0", merge_base, "--", path]).stdout
    ranges: list[tuple[int, int]] = []
    for line in diff.splitlines():
        m = hunk_re.match(line)
        if not m:
            continue
        start = int(m.group(1))
        count = 1 if m.group(2) is None else int(m.group(2))
        if count == 0:
            ranges.append((max(1, start), start + 1))
        else:
            ranges.append((start, start + count - 1))
    return ranges

def overlaps(a: tuple[int, int], ranges: list[tuple[int, int]]) -> bool:
    s1, e1 = a
    for s2, e2 in ranges:
        if s1 <= e2 and s2 <= e1:
            return True
    return False

for path in sorted(modified_files):
    ranges = changed_ranges(path)
    if not ranges:
        continue
    with open(path, "r", encoding="utf-8") as fh:
        src = fh.read()
    fmt = run(["rustfmt", "--config-path", "rustfmt.toml"], input_text=src, check=False)
    if fmt.returncode != 0:
        failures += 1
        sys.stderr.write(f"rustfmt failed on {path}:\n{fmt.stderr}\n")
        continue
    if fmt.stdout == src:
        continue

    src_lines = src.splitlines(keepends=True)
    fmt_lines = fmt.stdout.splitlines(keepends=True)
    sm = difflib.SequenceMatcher(None, src_lines, fmt_lines)
    bad_ops = []
    for tag, i1, i2, j1, j2 in sm.get_opcodes():
        if tag == "equal":
            continue
        span = (i1 + 1, i2) if i1 < i2 else (max(1, i1), i1 + 1)
        if overlaps(span, ranges):
            bad_ops.append((i1, i2, j1, j2))
    if bad_ops:
        failures += 1
        print(f"Formatting diff in changed hunks of {path}:")
        for i1, i2, j1, j2 in bad_ops:
            ctx_i1 = max(0, i1 - 1)
            ctx_i2 = min(len(src_lines), i2 + 1)
            ctx_j1 = max(0, j1 - 1)
            ctx_j2 = min(len(fmt_lines), j2 + 1)
            print(f"  @@ lines {i1 + 1}..{max(i1 + 1, i2)} @@")
            for ln in src_lines[ctx_i1:ctx_i2]:
                sys.stdout.write(f"  - {ln}")
                if not ln.endswith("\n"):
                    sys.stdout.write("\n")
            for ln in fmt_lines[ctx_j1:ctx_j2]:
                sys.stdout.write(f"  + {ln}")
                if not ln.endswith("\n"):
                    sys.stdout.write("\n")

if failures:
    print(f"\nrustfmt check FAILED ({failures} file(s) with unformatted new/changed code).")
    sys.exit(1)

print("rustfmt check PASSED.")
PY
