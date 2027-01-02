#!/usr/bin/env python3
"""Run workspace Cargo tests with cross-binary parallelism and exclusive soak/timing isolation.

Used automatically by `scripts/gate.sh` and `scripts/gate.ps1` when `cargo-nextest` is not
installed. Compiles all workspace test targets in a single Cargo invocation, verifies that
every expected workspace test target from `cargo metadata` was discovered (failing closed on
malformed or incomplete Cargo JSON), executes standard test binaries concurrently (longest-first),
runs process-level soak / zero-alloc / UDP timing binaries exclusively so sibling CPU/socket load
never perturbs measurements, and finishes with workspace doc-tests.
"""
import argparse
from concurrent.futures import CancelledError, ThreadPoolExecutor, as_completed
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[1]

# Binaries that sample process RSS/FD/threads, assert zero-alloc on hot paths, or exercise
# tight UDP/relay loopback polling windows run one at a time after the parallel phase completes.
EXCLUSIVE_BINARIES = {
    "soak_micro",
    "soak_runtime",
    "deterministic_gates",
    "e2e_pipeline",
    "zero_alloc",
    "zero_alloc_hot_path",
    "zero_alloc_perf",
    "udp_benchmarks",
}
EXCLUSIVE_PACKAGES = {
    "unbezel-stream-transport",
    "unbezel-relay",
}

# Known heavy parallel binaries scheduled first (LPT) so long tails start immediately.
HEAVY_PRIORITY = {
    ("unbezel-app", "unbezel-app"): 0,
    ("unbezel-stream", "unbezel_stream"): 1,
    ("unbezel-runtime", "unbezel_runtime"): 2,
    ("unbezel-stream-hybrid", "unbezel_stream_hybrid"): 3,
    ("unbezel-core", "focus_properties"): 4,
    ("unbezel-runtime", "circle_table_e2e"): 5,
    ("unbezel-transport", "unbezel_transport"): 6,
    ("unbezel-stream-core", "benchmarks"): 7,
}

TEST_TARGET_KINDS = frozenset(
    {"lib", "rlib", "dylib", "cdylib", "staticlib", "proc-macro", "bin", "test"}
)

RESULT_RE = re.compile(
    r"test result: ok\. (\d+) passed; (\d+) failed; (\d+) ignored; \d+ measured; \d+ filtered out"
)


def expected_workspace_test_targets():
    result = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--locked", "--format-version=1"],
        cwd=ROOT,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="strict",
    )
    if result.returncode != 0:
        raise SystemExit(
            f"cargo metadata failed (exit {result.returncode}):\n{result.stderr}"
        )
    try:
        meta = json.loads(result.stdout)
    except ValueError as exc:
        raise SystemExit(f"Malformed JSON from cargo metadata: {exc}") from exc
    expected = set()
    manifest_to_pkg = {}
    for pkg in meta.get("packages", []):
        pkg_name = pkg["name"]
        manifest_path = str(Path(pkg["manifest_path"]).resolve())
        manifest_to_pkg[manifest_path] = pkg_name
        for target in pkg.get("targets", []):
            kinds = set(target.get("kind", []))
            if (
                target.get("test")
                and not target.get("required-features")
                and kinds.intersection(TEST_TARGET_KINDS)
            ):
                expected.add((pkg_name, target["name"]))
    if not expected:
        raise SystemExit("cargo metadata reported zero workspace test targets")
    return expected, manifest_to_pkg


def parse_cargo_test_artifacts(stdout, manifest_to_pkg=None):
    seen = set()
    binaries = []
    for line_no, raw_line in enumerate(stdout.split("\n"), start=1):
        line = raw_line.rstrip("\r")
        if not line:
            continue
        try:
            msg = json.loads(line)
        except ValueError as exc:
            raise SystemExit(
                f"Malformed Cargo JSON artifact record at line {line_no}: {exc}\n{line[:240]}"
            ) from exc
        if not isinstance(msg, dict):
            raise SystemExit(
                f"Unexpected non-object Cargo JSON record at line {line_no}: {type(msg).__name__}"
            )
        if msg.get("reason") != "compiler-artifact":
            continue
        if not msg.get("profile", {}).get("test"):
            continue
        exe = msg.get("executable")
        manifest = msg.get("manifest_path")
        if not exe or not manifest or exe in seen:
            continue
        seen.add(exe)
        resolved_manifest = str(Path(manifest).resolve())
        pkg_dir = Path(resolved_manifest).parent
        pkg_name = (
            manifest_to_pkg.get(resolved_manifest) if manifest_to_pkg is not None else None
        ) or pkg_dir.name
        target = msg.get("target", {})
        target_name = target.get("name") or pkg_name
        kinds = target.get("kind", [])
        kind = kinds[0] if kinds else "test"
        binaries.append({
            "package": pkg_name,
            "target": target_name,
            "kind": kind,
            "exe": exe,
            "cwd": str(pkg_dir),
        })
    if not binaries:
        raise SystemExit("Cargo --no-run produced zero test binaries; refusing to report pass")
    return binaries


def build_workspace_tests():
    expected, manifest_to_pkg = expected_workspace_test_targets()
    t0 = time.monotonic()
    cmd = [
        "cargo", "test", "--locked", "--workspace", "--no-run",
        "--message-format=json-render-diagnostics",
    ]
    result = subprocess.run(
        cmd,
        cwd=ROOT,
        stdout=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="strict",
    )
    if result.returncode != 0:
        raise SystemExit(result.returncode)
    build_secs = time.monotonic() - t0

    binaries = parse_cargo_test_artifacts(result.stdout, manifest_to_pkg=manifest_to_pkg)
    discovered = {(b["package"], b["target"]) for b in binaries}
    missing = sorted(expected - discovered)
    if missing:
        missing_str = ", ".join(f"{pkg}::{tgt}" for pkg, tgt in missing[:10])
        raise SystemExit(
            f"Incomplete Cargo test discovery: missing {len(missing)} expected target(s): {missing_str}"
        )
    missing_files = [b["exe"] for b in binaries if not Path(b["exe"]).is_file()]
    if missing_files:
        raise SystemExit(f"Discovered test executable does not exist on disk: {missing_files[0]}")
    return binaries, build_secs


def is_exclusive(entry):
    if entry["target"] in EXCLUSIVE_BINARIES:
        return True
    if entry["package"] in EXCLUSIVE_PACKAGES:
        return True
    return False


def run_binary(entry, test_threads):
    env = dict(os.environ)
    env["RUST_TEST_THREADS"] = str(test_threads)
    t0 = time.monotonic()
    res = subprocess.run(
        [entry["exe"]],
        cwd=entry["cwd"],
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    elapsed = time.monotonic() - t0
    passed = 0
    ignored = 0
    for m in RESULT_RE.finditer(res.stdout):
        passed += int(m.group(1))
        ignored += int(m.group(3))
    return {
        **entry,
        "returncode": res.returncode,
        "elapsed": elapsed,
        "passed": passed,
        "ignored": ignored,
        "output": res.stdout,
    }


def execute_parallel_binaries(parallel_bins, jobs, per_bin_threads, runner=run_binary):
    total_passed = 0
    total_ignored = 0
    failures = []
    if not parallel_bins:
        return total_passed, total_ignored, failures
    with ThreadPoolExecutor(max_workers=min(jobs, len(parallel_bins))) as pool:
        futures = [pool.submit(runner, b, per_bin_threads) for b in parallel_bins]
        for fut in as_completed(futures):
            if fut.cancelled():
                continue
            try:
                res = fut.result()
            except CancelledError:
                continue
            total_passed += res["passed"]
            total_ignored += res["ignored"]
            if res["returncode"] != 0:
                failures.append(res)
                print(
                    f"FAIL {res['package']}::{res['target']} ({res['elapsed']:.2f}s)\n"
                    f"{res['output']}",
                    flush=True,
                )
                for pending in futures:
                    pending.cancel()
            elif res["elapsed"] >= 2.0:
                print(
                    f"  ok {res['package']}::{res['target']} "
                    f"({res['passed']} passed, {res['elapsed']:.2f}s)",
                    flush=True,
                )
    return total_passed, total_ignored, failures


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--jobs",
        type=int,
        default=None,
        help="Max concurrent test binaries in the parallel phase.",
    )
    parser.add_argument(
        "--threads-per-binary",
        type=int,
        default=None,
        help="RUST_TEST_THREADS inside each parallel test binary.",
    )
    args = parser.parse_args()

    cpus = os.cpu_count() or 4
    explicit_threads = os.environ.get("RUST_TEST_THREADS")
    if args.jobs is not None:
        jobs = max(1, args.jobs)
    elif os.environ.get("UNBEZEL_TEST_JOBS"):
        jobs = max(1, int(os.environ["UNBEZEL_TEST_JOBS"]))
    else:
        jobs = max(2, min(cpus // 2 or 2, 6))

    if args.threads_per_binary is not None:
        per_bin_threads = max(1, args.threads_per_binary)
    elif explicit_threads:
        per_bin_threads = max(1, int(explicit_threads))
    else:
        per_bin_threads = max(2, min(cpus // max(jobs, 1) + 2, 4))

    exclusive_threads = int(explicit_threads) if explicit_threads else 2

    binaries, build_secs = build_workspace_tests()
    parallel_bins = [b for b in binaries if not is_exclusive(b)]
    exclusive_bins = [b for b in binaries if is_exclusive(b)]

    parallel_bins.sort(
        key=lambda b: (
            HEAVY_PRIORITY.get((b["package"], b["target"]), 100),
            b["package"],
            b["target"],
        )
    )
    exclusive_bins.sort(key=lambda b: (b["package"], b["target"]))

    print(
        f"Built {len(binaries)} test binaries in {build_secs:.1f}s "
        f"(running {len(parallel_bins)} in parallel [jobs={jobs}, threads={per_bin_threads}], "
        f"{len(exclusive_bins)} exclusive [threads={exclusive_threads}])...",
        flush=True,
    )

    t_exec = time.monotonic()
    total_passed, total_ignored, failures = execute_parallel_binaries(
        parallel_bins, jobs=jobs, per_bin_threads=per_bin_threads
    )

    if failures:
        names = ", ".join(f"{f['package']}::{f['target']}" for f in failures)
        raise SystemExit(f"{len(failures)} test binary failure(s): {names}")

    for entry in exclusive_bins:
        res = run_binary(entry, exclusive_threads)
        total_passed += res["passed"]
        total_ignored += res["ignored"]
        if res["returncode"] != 0:
            print(
                f"FAIL [exclusive] {res['package']}::{res['target']} ({res['elapsed']:.2f}s)\n"
                f"{res['output']}",
                flush=True,
            )
            raise SystemExit(f"Exclusive test binary failed: {res['package']}::{res['target']}")
        if res["elapsed"] >= 1.0:
            print(
                f"  ok [exclusive] {res['package']}::{res['target']} "
                f"({res['passed']} passed, {res['elapsed']:.2f}s)",
                flush=True,
            )

    doc_t0 = time.monotonic()
    doc_env = dict(os.environ, RUST_TEST_THREADS=str(exclusive_threads))
    doc_res = subprocess.run(
        ["cargo", "test", "--locked", "--workspace", "--doc", "-q"],
        cwd=ROOT,
        env=doc_env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    doc_secs = time.monotonic() - doc_t0
    if doc_res.returncode != 0:
        print(doc_res.stdout, flush=True)
        raise SystemExit(doc_res.returncode)

    exec_secs = time.monotonic() - t_exec
    print(
        f"Workspace tests passed: {len(binaries)} binaries ({total_passed} passed, "
        f"{total_ignored} ignored) + doc-tests ({doc_secs:.1f}s) in {exec_secs:.1f}s "
        f"(build {build_secs:.1f}s).",
        flush=True,
    )


if __name__ == "__main__":
    main()
