"""Run the existing release budgets in independent processes and retain every report."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time

# Only known timing/throughput outliers qualify. Correctness, allocation, size,
# build failures and crashes must never be converted into passes by a retry.
VARIABLE = {
    "m3.compressible_bulk_mib_s", "m3.large_file_64mb_mib_s",
    "relay.worker_probe_p99_us", "usp.audio_low_latency_p99_us",
    "usp.e2e_hw_videotoolbox_p50_ms", "usp.gpu_metal_hybrid_cas_compose_p50_us",
    "usp.hevc_444_10bit_hw_e2e_p50_ms", "usp.udp_encrypted_rtt_p99_us",
}


def note(message):
    print(message, flush=True)
    if os.getenv("GITHUB_STEP_SUMMARY"):
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as out:
            print(message, file=out)


def environment():
    thermal = "unknown"
    if sys.platform == "darwin":
        # NSProcessInfo exposes thermal pressure without privileged sensor access.
        result = subprocess.run(["osascript", "-l", "JavaScript", "-e",
                                 "ObjC.import('Foundation'); $.NSProcessInfo.processInfo.thermalState"],
                                capture_output=True, text=True, timeout=15)
        thermal = {"0": "nominal", "1": "fair", "2": "serious", "3": "critical"}.get(
            result.stdout.strip(), "unknown")
    return dict(load=os.getloadavg()[0], cpus=os.cpu_count() or 1,
                free_gib=round(shutil.disk_usage(".").free / 2**30, 2), thermal=thermal)


MAX_PREPARE_SAMPLES = 14
PREPARE_SLEEP_SECS = 15


def prepare(directory, attempt):
    prev_load = None
    non_improving = 0
    for sample in range(MAX_PREPARE_SAMPLES):
        env = environment()
        (directory / f"host-{attempt}-{sample}.json").write_text(json.dumps(env))
        note(f"- Attempt {attempt} · load {env['load']:.2f} / {env['cpus']} CPUs · "
             f"{env['free_gib']} GiB free · thermal {env['thermal']}")
        if env["free_gib"] < 1:
            raise SystemExit("Insufficient disk space for the file transfer benchmarks")
        overheated = env["thermal"] in ("serious", "critical")
        if env["load"] < env["cpus"] and not overheated:
            return
        if prev_load is not None and (overheated or env["load"] >= prev_load * 0.95):
            non_improving += 1
        else:
            non_improving = 0
        prev_load = env["load"]
        if non_improving >= 3 or sample + 1 == MAX_PREPARE_SAMPLES:
            break
        time.sleep(PREPARE_SLEEP_SECS)
    raise SystemExit("Runner remains overloaded or thermally constrained")


def measure(directory, number):
    os.sync()
    prepare(directory, number)
    path = directory / f"attempt-{number}.json"
    with path.open("wb") as out:
        cmd = ["cargo", "run", "--release", "--locked", "-p", "unbezel-perf", "--", "json"]
        result = subprocess.run(cmd, stdout=out)
    if result.returncode not in (0, 1):
        raise SystemExit(f"Benchmark process exited with {result.returncode}")
    report = json.loads(path.read_text())
    failures = {c["name"] for c in report["checks"] if c["status"] == "Fail"}
    if (not report["checks"] or report["profile"] != "release"
            or report["passed"] != (result.returncode == 0) or bool(failures) == report["passed"]):
        raise SystemExit("Inconsistent performance report")
    for row in report["checks"]:
        if row["status"] == "Fail":
            note(f"- **Failed** {row['name']} · {row['measured']} {row['unit']} "
                 f"(limit {row['hard_gate']})")
    return report, failures


def retryable(report, failures):
    # The Rust gates encode invalid transfers as 0, failed codec/pixel checks
    # as 999 ms or 999_999 us, and absent latency samples as u64::MAX.
    return failures <= VARIABLE and all(
        0 < c["measured"] < (999 if c["name"].endswith("_ms") else 999_999)
        for c in report["checks"] if c["status"] == "Fail"
    )


def run(directory):
    directory.mkdir(parents=True, exist_ok=True)
    subprocess.run(["cargo", "build", "--locked", "--release", "-p", "unbezel-perf"], check=True)
    first, failures = measure(directory, 1)
    selected = 1
    if failures:
        if not retryable(first, failures):
            raise SystemExit("Non-retryable benchmark failure")
        note("Two independent clean measurements are required after a timing outlier.")
        expected = {c["name"] for c in first["checks"] if not c["status"].startswith("Skipped")}
        for number in (2, 3):
            time.sleep(10)
            report, failed = measure(directory, number)
            measured = {c["name"] for c in report["checks"] if c["status"].startswith("Pass")}
            if failed or not expected <= measured or report["budget"] != first["budget"]:
                raise SystemExit("Repeat run failed, skipped a metric or used a different budget")
        selected = 3
    shutil.copyfile(directory / f"attempt-{selected}.json", directory / "current.json")
    note(f"Performance gate passed after {selected} measurement(s).")


if __name__ == "__main__":
    run(Path(sys.argv[1]))
