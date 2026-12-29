#!/usr/bin/env python3
"""Check the USP TLA+ models, negative controls, Rust replays and FEC algebra."""
import hashlib
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
MODEL = ROOT / "formal" / "usp"
OUT = ROOT / "target" / "usp-verification"
PHASE2 = OUT / "phase2"
PHASE3 = OUT / "phase3"
URL = "https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar"
SHA256 = "936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88"


def tools():
    jar = OUT / "tla2tools.jar"
    if not jar.exists():
        with urllib.request.urlopen(URL, timeout=60) as response:
            data = response.read()
        if hashlib.sha256(data).hexdigest() != SHA256:
            raise SystemExit("Unexpected TLC download checksum")
        jar.write_bytes(data)
    if hashlib.sha256(jar.read_bytes()).hexdigest() != SHA256:
        raise SystemExit(f"Unexpected TLC checksum for {jar}")
    return jar


# Width of the tuple exported by each model, and the expected negative controls.
MODELS = {
    "Desktop": (11, {"orphan": "Complete", "rewind": "Monotonic", "partial": "Complete",
                     "tail": "Recovery"}),
    "Fec": (6, {"prefix": "Framing", "hole": "Start", "count": "Accounting"}),
    "Feedback": (5, {"truncate": "Conservation", "disabled": "ValidRange"}),
    "Ring": (5, {"reuse": "WithinWindow", "reversal": "Fresh"}),
    "Ltr": (6, {"implicit": "Explicit", "cut": "Current", "fallback": "Current",
                "external": "Current"}),
}


def check(jar, model, mode, prop=None):
    if not prop:
        code, expected = 0, "Model checking completed. No error has been found."
    elif prop == "Recovery":
        code, expected = 13, "Temporal properties were violated"
    else:
        code, expected = 12, f"Invariant {prop} is violated"
    with tempfile.TemporaryDirectory(dir=OUT) as tmp:
        directory = Path(tmp)
        shutil.copyfile(MODEL / f"{model}.tla", directory / f"{model}.tla")
        config = (MODEL / f"{model}.cfg").read_text(encoding="utf-8").replace('"fixed"', f'"{mode}"')
        (directory / f"{model}.cfg").write_text(config, encoding="utf-8")
        result = subprocess.run(
            ["java", "-XX:+UseParallelGC", "-Xmx512m", "-cp", str(jar),
             "tlc2.TLC", "-workers", "1", "-userFile", "edges.txt", model],
            cwd=directory, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
            timeout=120,
        )
        dest = PHASE3 if model == "Ltr" else PHASE2
        log = OUT / f"{mode}.log" if model == "Desktop" else dest / f"{model}-{mode}.log"
        log.write_text(result.stdout, encoding="utf-8")
        if result.returncode != code or expected not in result.stdout:
            raise SystemExit(f"{result.stdout[-3000:]}\nUnexpected result for {mode}. See {log}")
        print(f"{model}/{mode}  {expected}", flush=True)
        if code == 0:
            stats = re.search(r"^(\d+) states generated, (\d+) distinct states found, 0 states left on queue\.$",
                              result.stdout, re.MULTILINE)
            if not stats:
                raise SystemExit(f"Incomplete TLC exploration. See {log}")
            print(stats.group(), flush=True)
            rows = set()
            for edge in (directory / "edges.txt").read_text(encoding="utf-8").splitlines():
                if not re.fullmatch(r"<<(?:\d+|TRUE|FALSE)(?:, (?:\d+|TRUE|FALSE))*>>", edge) or (
                    edge.count(",") + 1 != MODELS[model][0]
                ):
                    raise SystemExit(f"Malformed TLC export: {edge!r}")
                rows.add(edge[2:-2].replace(" ", "").replace("FALSE", "0").replace("TRUE", "1"))
            if not rows:
                raise SystemExit("TLC exported no decision edges")
            generated, distinct = map(int, stats.groups())
            # Fec and Feedback export one row per state. Ring and Ltr export
            # each edge, excluding respectively one and two initial states.
            expected_rows = {"Fec": distinct, "Feedback": distinct, "Ring": generated - 1,
                             "Ltr": generated - 2}.get(model)
            if expected_rows is not None and len(rows) != expected_rows:
                raise SystemExit(f"Incomplete {model} export: {len(rows)} of {expected_rows}")
            table = OUT / "transitions.txt" if model == "Desktop" else dest / f"{model}.txt"
            table.write_text("\n".join(sorted(rows)) + "\n", encoding="utf-8")
            return table, len(rows)


def replay(target, test, env, messages):
    result = subprocess.run(
        ["cargo", "test", "--locked", "-p", "unbezel-stream", *target, test,
         "--", "--ignored", "--exact", "--nocapture"],
        cwd=ROOT, env={**os.environ, **env}, stdout=subprocess.PIPE, text=True,
    )
    print(result.stdout, flush=True)
    result.check_returncode()
    for message in messages:
        if message not in result.stdout.splitlines():
            raise SystemExit(f"Missing Rust replay confirmation: {message}")


def main():
    PHASE2.mkdir(parents=True, exist_ok=True)
    PHASE3.mkdir(parents=True, exist_ok=True)
    jar = tools()
    tables = {}
    for model, (_, controls) in MODELS.items():
        for mode, prop in controls.items():
            check(jar, model, mode, prop)
        tables[model] = check(jar, model, "fixed")
    desktop, count = tables.pop("Desktop")
    ltr, ltr_count = tables.pop("Ltr")
    replay(["--lib"], "desktop::tests::tlc_transitions", {"USP_TLC_TABLE": str(desktop)},
           [f"Checked {count} TLC decisions against DesktopCommit"])
    replay(["--test", "fec_contract"], "tlc_fec_contracts", {"USP_TLC_DIR": str(PHASE2)},
           [f"Checked {n} TLC cases for {model}" for model, (_, n) in tables.items()])
    replay(["--test", "ltr_contract"], "tlc_ltr_transitions", {"USP_LTR_TABLE": str(ltr)},
           [f"Checked {ltr_count} TLC cases for Ltr"])
    subprocess.run(["cargo", "test", "--locked", "-p", "unbezel-stream-core",
                    "--test", "fec_and_proptest", "--test", "fec_certificate",
                    "--test", "zero_alloc", "--", "--nocapture"], cwd=ROOT, check=True)
    subprocess.run(["cargo", "test", "--locked", "-p", "unbezel-stream", "--lib",
                    "--test", "desktop_commit", "--test", "fec_contract",
                    "--test", "ltr_contract"], cwd=ROOT, check=True)
    total = count + ltr_count + sum(n for _, n in tables.values())
    print(f"USP verification passed ({len(MODELS)} models, {total} Rust replay cases)")


if __name__ == "__main__":
    main()
