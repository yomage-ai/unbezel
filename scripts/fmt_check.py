"""Check new Rust files and changed hunks from a Git merge base."""
import difflib
import os
import re
import subprocess
import sys

# Native Python entry point for Windows and Unix local gates.
if len(sys.argv) > 1:
    merge_base = sys.argv[1]
else:
    ref = subprocess.run(["git", "merge-base", "HEAD", "origin/main"], capture_output=True, text=True)
    merge_base = ref.stdout.strip() if ref.returncode == 0 else "HEAD"
explicit_files = [os.path.normpath(p) for p in sys.argv[2:]]

def run(cmd, *, input_text=None, check=True):
    return subprocess.run(
        cmd,
        input=input_text,
        text=True,
        encoding="utf-8",
        capture_output=True,
        check=check,
    )

new_files = set()
for p in run(["git", "diff", "-z", "--name-only", "--diff-filter=A", merge_base, "--", "*.rs"]).stdout.split("\0"):
    if p and os.path.isfile(p):
        new_files.add(os.path.normpath(p))
for p in run(["git", "ls-files", "-z", "--others", "--exclude-standard", "--", "*.rs"]).stdout.split("\0"):
    if p and os.path.isfile(p):
        new_files.add(os.path.normpath(p))

modified_files = set()
for p in run(["git", "diff", "-z", "--name-only", "--diff-filter=MR", merge_base, "--", "*.rs"]).stdout.split("\0"):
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
    print("rustfmt check FAILED on new files or modified lines.")
    sys.exit(1)

print("rustfmt check PASSED.")
