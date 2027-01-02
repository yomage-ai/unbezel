#!/usr/bin/env python3
"""Check the USP TLA+ models, negative controls, Rust replays and FEC algebra."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import errno
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
SCRIPT_BYTES = Path(__file__).read_bytes()
MODEL = ROOT / "formal" / "usp"
OUT = ROOT / "target" / "usp-verification"
PHASE2 = OUT / "phase2"
PHASE3 = OUT / "phase3"
PHASE4 = OUT / "phase4"
PHASE5 = OUT / "phase5"
PHASE6 = OUT / "phase6"
PHASE7 = OUT / "phase7"
PHASE8 = OUT / "phase8"
PHASE9 = OUT / "phase9"
PHASE10 = OUT / "phase10"
PHASE11 = OUT / "phase11"
PHASE12 = OUT / "phase12"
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
    "MediaInbox": (11, {"try": "OnlyCurrent", "timed": "OnlyCurrent"}),
    "Session": (13, {"duplicate": "NoSelfStop"}),
    "RelayOffer": (3, {"superseded": "LatestOnly", "forgotten": "LatestOnly",
                       "unannounced": "AgreedTransport"}),
    "ControlLease": (9, {"key": "FreshGrant", "button": "FreshGrant", "echo": "FreshGrant",
                         "motion": "FreshGrant", "handoff": "Handoff", "busy": "Exclusive",
                         "timeout": "Metadata", "bad_text": "FreshGrant",
                         "no_evict": "EvictionDelivered", "ping_pong": "NoPingPong",
                         "revoke_leak": "RevokeClearsLease"}),
    "InputFocus": (6, {"local": "LocalWins", "unlock": "UnlockClean", "failed": "LocalWins",
                       "bg_stuck": "UnlockClean", "evict_stuck": "LocalWins",
                       "stale_delta": "NoStaleDelta"}),
    "Resolution": (5, {"size": "Current", "dpi": "Current", "scale": "Visible", "idle": "Idle"}),
    "ResolutionRetry": (5, {"once": "Recovery", "latest": "Recovery"}),
    "DecodeEpoch": (6, {"resize": "Current", "error": "Current", "warm": "Current",
                         "delta": "Geometry"}),
    "HybridCommit": (9, {"gpu": "Aligned", "busy": "Aligned", "skip": "Recovery"}),
    "VideoCommit": (8, {"empty": "NoPhantom", "hollow": "NoPhantom", "unmet": "CleanStart",
                        "prefix": "Obligation", "delta": "Obligation", "error": "Obligation",
                        "consume": "Obligation"}),
    "TileHistory": (4, {"overflow": "Mirrored", "clone": "Mirrored"}),
    "Settle": (5, {"tight": "Tracked", "blit": "Tracked", "region": "Tracked",
                   "stale": "CurrentMove", "starve": "Recovery"}),
    "StreamPermission": (4, {"snapshot": "ContinuousGrant", "allPeers": "PreserveValid",
                             "coupled_agent": "DecoupledAccess",
                             "blind_lease": "LeaseRevokedWithPermission"}),
    "SenderRevocation": (4, {"probe": "NoCapture", "checkedEarlier": "NoAccept",
                             "frame": "NoMedia", "reopen": "NoCapture", "leak": "Recovery",
                             "keep_lease": "LeaseClearedOnRevoke",
                             "agent_kills_remote": "OtherPeerIsolated"}),
    "QuicPacing": (6, {"unpaced": "NoSelfEviction", "headroom": "NoSelfEviction",
                       "blind": "NoQueueOverflow", "oversize": "BoundedSettle"}),
    "HybridRoi": (8, {"early": "FrameBound", "late": "FrameBound", "sticky": "FrameBound",
                      "gap": "FrameBound", "switch": "Canvas", "partial": "FrameBound"}),
    "EncoderRecovery": (5, {"skip": "CleanSkip", "unsafe": "Reference", "spiral": "Recovery"}),
    "VideoRecovery": (3, {"multi": "Escalate", "deaf": "Recovery"}),
    "PriorityReorder": (4, {"eager": "NoFalseLoss", "forever": "Expiry"}),
    "ClockDomain": (4, {"raw": "SameEpoch", "unbounded": "BoundedAge"}),
    "CongestionLoop": (5, {"fixedCap": "BoundedQueue", "poison": "LocalOnly",
                            "blind": "Responds", "stuck": "Recovery"}),
    "EdgeResistance": (3, {"raw": "Direction", "early": "Deliberate"}),
    "Presentation": (5, {"blank": "Visible", "stale": "Current", "toggle": "Stable"}),
    "MobileLifecycle": (23, {"async_detach": "NoGpuSubmitAfterDetach",
                             "blind_input": "NoBlindInputBeforeFirstFrame",
                             "stale_stop": "NewSessionNeverStoppedByStaleEvent",
                             "reset_params": "UpgradePreservesParams"}),
    "MobileGesture": (17, {"dual_gesture": "SingleActiveGesture",
                           "sticky_leak": "ZeroStuckButtonsOnInterrupt",
                           "orphan_drag": "DragAlwaysPaired",
                           "view_only_click": "ViewOnlyBlocksMutation"}),
    "PrivacyCurtain": (10, {"stale_owner": "ExclusiveCurtainHolder",
                            "escape_locks": "LocalEscapeAlwaysWins",
                            "handoff_locks": "SameSpaceHandoffNeverLocks",
                            "orphan_curtain": "NoOrphanCurtainOnDisconnect",
                            "skip_lock": "NoOrphanCurtainOnDisconnect"}),
}
# Extended mobile/Personal-Space modes checked alongside base Rust replay tables.
EXTENDED_MODES = {
    "ControlLease": 19,
    "InputFocus": 13,
    "StreamPermission": 11,
    "SenderRevocation": 11,
}
# A shared table can have independent consumers at both sides of a crate boundary.
PIPELINE_REPLAYS = {
    "HybridRoi": [("unbezel-stream", "receiver::tests::pipeline::tlc_hybrid_roi")],
    "VideoRecovery": [("unbezel-stream", "receiver::tests::pipeline::tlc_video_recovery")],
    "PriorityReorder": [("unbezel-stream", "receiver::tests::pipeline::tlc_priority_reorder")],
    "EncoderRecovery": [("unbezel-stream", "sender::tests::commit::tlc_encoder_recovery")],
    "ClockDomain": [("unbezel-stream-hw", "clock_domain::tlc_clock_domain")],
    "CongestionLoop": [("unbezel-stream", "sender::tests::commit::tlc_congestion_loop"),
                       ("unbezel-stream-transport", "fallback::tests::tlc_congestion_loop"),
                       ("unbezel-runtime", "usp_stream::pipeline::tlc_congestion_loop")],
    "EdgeResistance": [("unbezel-runtime", "usp_stream::pipeline::tlc_edge_resistance")],
    "Presentation": [("unbezel-runtime", "usp_stream::pipeline::tlc_presentation")],
    "MobileLifecycle": [("unbezel-runtime", "tlc_mobile_lifecycle")],
    "MobileGesture": [("unbezel-core", "tlc_mobile_gesture")],
    "PrivacyCurtain": [("unbezel-runtime", "hub::tests::privacy_curtain::tlc_privacy_curtain")],
}
PIPELINE_TARGETS = {
    "MobileLifecycle": ["--test", "tlc_mobile_lifecycle"],
    "MobileGesture": ["--test", "mobile_gesture_contract"],
}
MOBILE_MODELS = ("MobileLifecycle", "MobileGesture", "PrivacyCurtain")
PACING_MODELS = ("QuicPacing",)
PERMISSION_MODELS = ("StreamPermission", "SenderRevocation")
TILE_MODELS = ("TileHistory", "Settle")
SENDER_MODELS = ("HybridCommit", "VideoCommit")
DISPLAY_MODELS = ("Resolution", "ResolutionRetry", "DecodeEpoch")
FOCUS_MODELS = ("ControlLease", "InputFocus")
RUNTIME_MODELS = ("MediaInbox", "Session", "RelayOffer")
MODEL_DIRS = {
    "Ltr": PHASE3,
    **dict.fromkeys(PIPELINE_REPLAYS, PHASE11),
    **dict.fromkeys(RUNTIME_MODELS, PHASE4),
    **dict.fromkeys(FOCUS_MODELS, PHASE5),
    **dict.fromkeys(DISPLAY_MODELS, PHASE6),
    **dict.fromkeys(SENDER_MODELS, PHASE7),
    **dict.fromkeys(TILE_MODELS, PHASE8),
    **dict.fromkeys(PERMISSION_MODELS, PHASE9),
    **dict.fromkeys(PACING_MODELS, PHASE10),
    **dict.fromkeys(MOBILE_MODELS, PHASE12),
}


def _model_log_path(model, mode):
    dest = MODEL_DIRS.get(model, PHASE2)
    return OUT / f"{mode}.log" if model == "Desktop" else dest / f"{model}-{mode}.log"


def _model_table_path(model, mode):
    dest = MODEL_DIRS.get(model, PHASE2)
    suffix = f"-{mode}" if mode != "fixed" else ""
    return OUT / "transitions.txt" if model == "Desktop" else dest / f"{model}{suffix}.txt"


def _write_text_atomic(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.parent / f".{path.name}.{os.getpid()}.{threading.get_ident()}.tmp"
    tmp.write_text(text, encoding="utf-8")
    os.replace(tmp, path)


@contextmanager
def _tlc_lock(timeout_secs=300):
    OUT.mkdir(parents=True, exist_ok=True)
    lock_path = OUT / ".tlc.lock"
    with lock_path.open("a+b") as fh:
        if os.name == "nt":
            import msvcrt
            deadline = time.monotonic() + timeout_secs
            while True:
                fh.seek(0)
                try:
                    msvcrt.locking(fh.fileno(), msvcrt.LK_NBLCK, 1)
                    break
                except OSError as exc:
                    winerror = getattr(exc, "winerror", None)
                    if exc.errno not in (errno.EACCES, errno.EAGAIN, errno.EDEADLK) and winerror not in (33, 36):
                        raise
                    if time.monotonic() >= deadline:
                        raise SystemExit(f"Timed out waiting for USP verification lock: {lock_path}") from exc
                    time.sleep(0.2)
            try:
                yield
            finally:
                fh.seek(0)
                msvcrt.locking(fh.fileno(), msvcrt.LK_UNLCK, 1)
        else:
            import fcntl
            fcntl.flock(fh.fileno(), fcntl.LOCK_EX)
            try:
                yield
            finally:
                fcntl.flock(fh.fileno(), fcntl.LOCK_UN)


def snapshot_tlc_inputs():
    files = {}
    for suffix in ("*.tla", "*.cfg"):
        for path in sorted(MODEL.glob(suffix)):
            files[path.name] = path.read_bytes()
    return SCRIPT_BYTES, files


def tlc_cache_key(snapshot=None):
    script_bytes, files = snapshot if snapshot is not None else snapshot_tlc_inputs()
    hasher = hashlib.sha256()
    hasher.update(SHA256.encode("ascii"))
    hasher.update(b"\0verify-usp.py\0")
    hasher.update(script_bytes)
    for name in sorted(files):
        hasher.update(b"\0")
        hasher.update(name.encode("utf-8"))
        hasher.update(b"\0")
        hasher.update(files[name])
    return hasher.hexdigest()


def expected_tlc_artifacts():
    tables = {}
    extended = {}
    logs = set()
    for model, (_, controls) in MODELS.items():
        for mode in controls:
            logs.add(_model_log_path(model, mode).relative_to(OUT).as_posix())
        logs.add(_model_log_path(model, "fixed").relative_to(OUT).as_posix())
        tables[model] = _model_table_path(model, "fixed").relative_to(OUT).as_posix()
        if model in EXTENDED_MODES:
            logs.add(_model_log_path(model, "extended").relative_to(OUT).as_posix())
            extended[model] = _model_table_path(model, "extended").relative_to(OUT).as_posix()
    return tables, extended, logs


def check(jar, model, mode, prop=None, width=None, snapshot_files=None):
    if not prop:
        code, expected = 0, "Model checking completed. No error has been found."
    elif prop == "Recovery":
        code, expected = 13, "Temporal properties were violated"
    else:
        code, expected = 12, f"Invariant {prop} is violated"
    expected_width = MODELS[model][0] if width is None else width
    # A virus scanner may still hold a state file when TLC exits. That is not a model failure.
    tmp = tempfile.mkdtemp(dir=OUT)
    try:
        directory = Path(tmp)
        tla_name = f"{model}.tla"
        cfg_name = f"{model}.cfg"
        if snapshot_files is not None:
            (directory / tla_name).write_bytes(snapshot_files[tla_name])
            config_src = snapshot_files[cfg_name].decode("utf-8")
        else:
            shutil.copyfile(MODEL / tla_name, directory / tla_name)
            config_src = (MODEL / cfg_name).read_text(encoding="utf-8")
        config = config_src.replace('"fixed"', f'"{mode}"')
        (directory / cfg_name).write_text(config, encoding="utf-8")
        java_tmp = directory / "tmp"
        java_tmp.mkdir()
        tlc_env = {**os.environ, "TMPDIR": str(java_tmp), "TEMP": str(java_tmp), "TMP": str(java_tmp)}
        result = subprocess.run(
            ["java", f"-Djava.io.tmpdir={java_tmp}", "-XX:+UseParallelGC", "-Xmx512m", "-cp", str(jar),
             "tlc2.TLC", "-workers", "1", "-userFile", "edges.txt", model],
            cwd=directory, env=tlc_env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
            text=True, encoding="utf-8", errors="replace", timeout=120,
        )
        log = _model_log_path(model, mode)
        _write_text_atomic(log, result.stdout)
        if result.returncode != code or expected not in result.stdout:
            raise SystemExit(f"{result.stdout[-3000:]}\nUnexpected result for {mode}. See {log}")
        output_lines = [f"{model}/{mode}  {expected}"]
        if code == 0:
            stats = re.search(r"^(\d+) states generated, (\d+) distinct states found, 0 states left on queue\.$",
                              result.stdout, re.MULTILINE)
            if not stats:
                raise SystemExit(f"Incomplete TLC exploration. See {log}")
            output_lines.append(stats.group())
            rows = set()
            for edge in (directory / "edges.txt").read_text(encoding="utf-8").splitlines():
                if not re.fullmatch(r"<<(?:\d+|TRUE|FALSE)(?:, (?:\d+|TRUE|FALSE))*>>", edge) or (
                    edge.count(",") + 1 != expected_width
                ):
                    raise SystemExit(f"Malformed TLC export: {edge!r}")
                rows.add(edge[2:-2].replace(" ", "").replace("FALSE", "0").replace("TRUE", "1"))
            if not rows:
                raise SystemExit("TLC exported no decision edges")
            generated, distinct = map(int, stats.groups())
            # Edge tables exclude initial states. Fec and Feedback export states.
            expected_rows = {"Fec": distinct, "Feedback": distinct, "Ring": generated - 1,
                             "Ltr": generated - 2, "ControlLease": generated - 2,
                             "InputFocus": generated - 1, "HybridCommit": generated - 2,
                             "VideoCommit": generated - 1}.get(model)
            if model in (
                RUNTIME_MODELS + DISPLAY_MODELS + TILE_MODELS + PERMISSION_MODELS
                + PACING_MODELS + MOBILE_MODELS
            ):
                expected_rows = generated - 1
            if model in PIPELINE_REPLAYS:
                expected_rows = distinct if model == "ClockDomain" else generated - 1
            if expected_rows is not None and len(rows) != expected_rows:
                raise SystemExit(f"Incomplete {model} export: {len(rows)} of {expected_rows}")
            table = _model_table_path(model, mode)
            _write_text_atomic(table, "\n".join(sorted(rows)) + "\n")
            return table, len(rows), log, output_lines
        return None, 0, log, output_lines
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def _sha256_file(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def _is_sha256_hex(value):
    return isinstance(value, str) and len(value) == 64 and all(c in "0123456789abcdef" for c in value)


def _validate_table_manifest(cached_map, expected_rel_map):
    if not isinstance(cached_map, dict) or set(cached_map) != set(expected_rel_map):
        return None
    resolved = {}
    for model, expected_rel in expected_rel_map.items():
        entry = cached_map[model]
        if not isinstance(entry, list) or len(entry) != 3:
            return None
        rel, rows, digest = entry
        if (
            rel != expected_rel
            or isinstance(rows, bool)
            or not isinstance(rows, int)
            or rows <= 0
            or not _is_sha256_hex(digest)
        ):
            return None
        path = OUT / rel
        if not path.is_file():
            return None
        raw = path.read_bytes()
        if hashlib.sha256(raw).hexdigest() != digest or len(raw.splitlines()) != rows:
            return None
        resolved[model] = (path, rows)
    return resolved


def load_tlc_cache(expected_key):
    cache_file = OUT / ".tlc-cache.json"
    if not cache_file.is_file():
        return None
    try:
        data = json.loads(cache_file.read_text(encoding="utf-8"))
        if not isinstance(data, dict):
            return None
        if data.get("version") != 2 or data.get("key") != expected_key:
            return None
        expected_tables, expected_ext, expected_logs = expected_tlc_artifacts()
        tables = _validate_table_manifest(data.get("tables"), expected_tables)
        if tables is None:
            return None
        extended_tables = _validate_table_manifest(data.get("extended_tables"), expected_ext)
        if extended_tables is None:
            return None
        cached_logs = data.get("logs")
        if not isinstance(cached_logs, dict) or set(cached_logs) != expected_logs:
            return None
        for rel, digest in cached_logs.items():
            if not _is_sha256_hex(digest):
                return None
            path = OUT / rel
            if not path.is_file() or _sha256_file(path) != digest:
                return None
        return tables, extended_tables
    except (OSError, ValueError, TypeError, KeyError):
        return None


def save_tlc_cache(cache_key, tables, extended_tables, logs):
    payload = {
        "version": 2,
        "key": cache_key,
        "tables": {
            model: [path.relative_to(OUT).as_posix(), rows, _sha256_file(path)]
            for model, (path, rows) in tables.items()
        },
        "extended_tables": {
            model: [path.relative_to(OUT).as_posix(), rows, _sha256_file(path)]
            for model, (path, rows) in extended_tables.items()
        },
        "logs": {
            log.relative_to(OUT).as_posix(): _sha256_file(log)
            for log in logs
        },
    }
    cache_file = OUT / ".tlc-cache.json"
    _write_text_atomic(cache_file, json.dumps(payload, sort_keys=True) + "\n")


def run_tlc_checks(jar, jobs, use_cache):
    snapshot = snapshot_tlc_inputs()
    cache_key = tlc_cache_key(snapshot) if use_cache else None
    if cache_key is not None:
        cached = load_tlc_cache(cache_key)
        if cached is not None:
            tables, extended_tables = cached
            ext_edges = sum(n for _, n in extended_tables.values())
            print(
                f"TLC models cached ({len(MODELS)} models, {ext_edges} extended edges; "
                "formal/usp inputs unchanged; pass --no-cache to force)",
                flush=True,
            )
            return tables, extended_tables

    tasks = []
    for model, (_, controls) in MODELS.items():
        for mode, prop in controls.items():
            tasks.append(("neg", model, mode, prop, None))
        tasks.append(("fixed", model, "fixed", None, None))
        if model in EXTENDED_MODES:
            tasks.append(("ext", model, "extended", None, EXTENDED_MODES[model]))

    tables = {}
    extended_tables = {}
    logs = []
    snapshot_files = snapshot[1]
    workers = max(1, min(jobs, len(tasks)))
    with ThreadPoolExecutor(max_workers=workers) as executor:
        futures = [
            (
                kind,
                model,
                executor.submit(check, jar, model, mode, prop, width, snapshot_files),
            )
            for kind, model, mode, prop, width in tasks
        ]
        try:
            for kind, model, future in futures:
                table, rows, log, output_lines = future.result()
                for line in output_lines:
                    print(line, flush=True)
                logs.append(log)
                if kind == "fixed":
                    tables[model] = (table, rows)
                elif kind == "ext":
                    extended_tables[model] = (table, rows)
        except BaseException:
            for _, _, future in futures:
                future.cancel()
            raise

    if (
        cache_key is not None
        and Path(__file__).read_bytes() == SCRIPT_BYTES
        and tlc_cache_key() == cache_key
    ):
        save_tlc_cache(cache_key, tables, extended_tables, logs)
    return tables, extended_tables


def build_replay_binaries(packages):
    cmd = ["cargo", "test", "--locked", "--no-run", "--message-format=json-render-diagnostics"]
    for package in sorted(packages):
        cmd.extend(["-p", package])
    result = subprocess.run(
        cmd, cwd=ROOT, stdout=subprocess.PIPE, text=True, encoding="utf-8", errors="strict"
    )
    if result.returncode != 0:
        raise SystemExit(result.returncode)
    manifest_to_pkg = {
        (ROOT / "crates" / pkg / "Cargo.toml").resolve(): pkg for pkg in packages
    }
    binaries = {}
    for line_no, raw_line in enumerate(result.stdout.split("\n"), start=1):
        line = raw_line.rstrip("\r")
        if not line:
            continue
        try:
            msg = json.loads(line)
        except ValueError as exc:
            raise SystemExit(
                f"Malformed Cargo JSON record in verify-usp at line {line_no}: {exc}\n{line[:240]}"
            ) from exc
        if not isinstance(msg, dict) or msg.get("reason") != "compiler-artifact":
            continue
        if not msg.get("profile", {}).get("test"):
            continue
        exe = msg.get("executable")
        if not exe:
            continue
        manifest = msg.get("manifest_path")
        if not manifest:
            continue
        pkg = manifest_to_pkg.get(Path(manifest).resolve())
        if not pkg:
            continue
        target = msg.get("target", {})
        kinds = target.get("kind", [])
        if "lib" in kinds:
            binaries[(pkg, ("--lib",))] = exe
        elif "test" in kinds and target.get("name"):
            binaries[(pkg, ("--test", target["name"]))] = exe
    return binaries


def run_single_replay(spec, binaries):
    package, target, test, env, messages = spec
    exe = binaries.get((package, tuple(target)))
    if not exe or not Path(exe).is_file():
        raise SystemExit(
            f"Missing compiled Rust replay binary for {package} {' '.join(target)} ({test})"
        )
    cmd = [exe, test, "--ignored", "--exact", "--nocapture"]
    result = subprocess.run(
        cmd, cwd=ROOT, env={**os.environ, **env},
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        text=True, encoding="utf-8", errors="replace",
    )
    if result.returncode != 0:
        raise SystemExit(
            f"{result.stdout}\nRust replay failed for {package} {' '.join(target)} {test} "
            f"(exit {result.returncode})"
        )
    lines = result.stdout.splitlines()
    for message in messages:
        if message not in lines:
            raise SystemExit(f"{result.stdout}\nMissing Rust replay confirmation: {message}")
    return result.stdout


def run_replays(specs, jobs):
    packages = {spec[0] for spec in specs}
    binaries = build_replay_binaries(packages)
    workers = max(1, min(jobs, len(specs)))
    with ThreadPoolExecutor(max_workers=workers) as executor:
        futures = [executor.submit(run_single_replay, spec, binaries) for spec in specs]
        try:
            for future in futures:
                print(future.result(), flush=True)
        except BaseException:
            for future in futures:
                future.cancel()
            raise


def parse_args(argv):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--models-only",
        action="store_true",
        help="Run TLC models and negative controls without Rust replays or extra tests.",
    )
    parser.add_argument(
        "--replays-only",
        action="store_true",
        help="Run TLC models and ignored Rust TLC replays, skipping extra workspace tests "
             "(for callers that immediately run `cargo test --workspace`).",
    )
    parser.add_argument(
        "--no-cache",
        action="store_true",
        help="Force re-running all TLC models even if formal/usp inputs are unchanged.",
    )
    parser.add_argument(
        "--jobs",
        type=int,
        default=None,
        help="Max concurrent TLC / Rust replay workers (default: min(CPU count, 12)).",
    )
    return parser.parse_args(argv)


def main():
    args = parse_args(sys.argv[1:])
    default_jobs = int(os.environ.get("USP_JOBS") or min(os.cpu_count() or 4, 12))
    tlc_jobs = max(1, args.jobs if args.jobs is not None else default_jobs)
    replay_jobs = max(1, min(tlc_jobs, 8))
    use_cache = not args.no_cache and not os.environ.get("CI")

    import usp_coverage
    if set(usp_coverage.RULES) != set(PIPELINE_REPLAYS):
        raise SystemExit("Coverage rules and pipeline replay registry disagree")
    for name, (prop, _, _) in usp_coverage.RULES.items():
        if prop not in MODELS[name][1].values():
            raise SystemExit(f"Missing negative control for {name}.{prop}")
        if not PIPELINE_REPLAYS[name] or any(
            test.split("::")[-1] != usp_coverage.replay_name(name)
            for _, test in PIPELINE_REPLAYS[name]
        ):
            raise SystemExit(f"Missing registered Rust replay for {name}")
    subprocess.run([sys.executable, str(MODEL / "test_pipeline.py")], cwd=ROOT, check=True)
    usp_coverage.check()
    pair = [os.environ.get(f"USP_DEVICE_{host}_ZIP") for host in ("MAC", "WIN")]
    if any(pair) or os.environ.get("USP_REQUIRE_DEVICES") == "1":
        if not all(pair):
            raise SystemExit("Need both USP_DEVICE_MAC_ZIP and USP_DEVICE_WIN_ZIP")
        subprocess.run([sys.executable, str(ROOT / "scripts/usp_devices.py"), "--check", *pair],
                       check=True)
    PHASE2.mkdir(parents=True, exist_ok=True)
    PHASE3.mkdir(parents=True, exist_ok=True)
    PHASE4.mkdir(parents=True, exist_ok=True)
    PHASE5.mkdir(parents=True, exist_ok=True)
    PHASE6.mkdir(parents=True, exist_ok=True)
    PHASE7.mkdir(parents=True, exist_ok=True)
    PHASE8.mkdir(parents=True, exist_ok=True)
    PHASE9.mkdir(parents=True, exist_ok=True)
    PHASE10.mkdir(parents=True, exist_ok=True)
    PHASE11.mkdir(parents=True, exist_ok=True)
    PHASE12.mkdir(parents=True, exist_ok=True)
    jar = tools()
    with _tlc_lock():
        tables, extended_tables = run_tlc_checks(jar, jobs=tlc_jobs, use_cache=use_cache)
        if args.models_only:
            mobile_edges = sum(tables[name][1] for name in MOBILE_MODELS)
            ext_edges = sum(n for _, n in extended_tables.values())
            print(f"TLC models passed ({len(MODELS)} models, {ext_edges} extended edges, {mobile_edges} Phase 12 mobile edges)")
            return
        pipeline_count = 0
        mobile = {}
        replay_specs = []
        for model, consumers in PIPELINE_REPLAYS.items():
            table, rows = tables.pop(model)
            pipeline_count += rows
            if model in MOBILE_MODELS:
                mobile[model] = rows
            target = PIPELINE_TARGETS.get(model, ["--lib"])
            for package, test in consumers:
                replay_specs.append((package, target, test, {"USP_PIPELINE_TABLE": str(table)},
                                     [f"Checked {rows} TLC cases for {model}"]))
        desktop, count = tables.pop("Desktop")
        ltr, ltr_count = tables.pop("Ltr")
        runtime = {name: tables.pop(name)[1] for name in RUNTIME_MODELS}
        lease, lease_count = tables.pop("ControlLease")
        focus, focus_count = tables.pop("InputFocus")
        permissions = {name: tables.pop(name)[1] for name in PERMISSION_MODELS}
        pacing = {name: tables.pop(name)[1] for name in PACING_MODELS}
        tiles = {name: tables.pop(name)[1] for name in TILE_MODELS}
        sender = {name: tables.pop(name)[1] for name in SENDER_MODELS}
        display = {name: tables.pop(name)[1] for name in DISPLAY_MODELS}
        replay_specs.append(("unbezel-stream", ["--lib"], "desktop::tests::tlc_transitions",
                             {"USP_TLC_TABLE": str(desktop)},
                             [f"Checked {count} TLC decisions against DesktopCommit"]))
        replay_specs.append(("unbezel-stream", ["--test", "fec_contract"], "tlc_fec_contracts",
                             {"USP_TLC_DIR": str(PHASE2)},
                             [f"Checked {n} TLC cases for {model}" for model, (_, n) in tables.items()]))
        replay_specs.append(("unbezel-stream", ["--test", "ltr_contract"], "tlc_ltr_transitions",
                             {"USP_LTR_TABLE": str(ltr)},
                             [f"Checked {ltr_count} TLC cases for Ltr"]))
        replay_specs.append(("unbezel-runtime", ["--lib"], "usp_stream::contracts::tlc_session_transitions",
                             {"USP_SESSION_DIR": str(PHASE4)},
                             [f"Checked {n} TLC cases for {model}" for model, n in runtime.items()]))
        focus_ext, focus_ext_count = extended_tables["InputFocus"]
        replay_specs.append(("unbezel-core", ["--test", "input_focus"], "tlc_input_focus",
                             {"USP_FOCUS_TABLE": str(focus), "USP_FOCUS_EXTENDED_TABLE": str(focus_ext)},
                             [f"Checked {focus_count} TLC cases for InputFocus",
                              f"Checked {focus_ext_count} TLC cases for InputFocus (extended)"]))
        lease_ext, lease_ext_count = extended_tables["ControlLease"]
        replay_specs.append(("unbezel-runtime", ["--lib"], "hub::tests::focus_contract::tlc_control_lease",
                             {"USP_LEASE_TABLE": str(lease), "USP_LEASE_EXTENDED_TABLE": str(lease_ext)},
                             [f"Checked {lease_count} TLC cases for ControlLease",
                              f"Checked {lease_ext_count} TLC cases for ControlLease (extended)"]))
        replay_specs.append(("unbezel-stream", ["--lib"], "receiver::tests::display::tlc_display",
                             {"USP_DISPLAY_DIR": str(PHASE6)},
                             [f"Checked {display[model]} TLC cases for {model}" for model in ("Resolution", "DecodeEpoch")]))
        replay_specs.append(("unbezel-stream", ["--lib"], "sender::tests::display::tlc_resolution_retry",
                             {"USP_DISPLAY_DIR": str(PHASE6)},
                             [f"Checked {display['ResolutionRetry']} TLC cases for ResolutionRetry"]))
        replay_specs.append(("unbezel-stream", ["--lib"], "sender::tests::commit::tlc_sender_commit",
                             {"USP_SENDER_DIR": str(PHASE7)},
                             [f"Checked {n} TLC cases for {model}" for model, n in sender.items()]))
        replay_specs.append(("unbezel-stream", ["--test", "refinement"], "tlc_refinement",
                             {"USP_TILE_DIR": str(PHASE8)},
                             [f"Checked {n} TLC cases for {model}" for model, n in tiles.items()]))
        perm_messages = []
        for model, n in permissions.items():
            perm_messages.append(f"Checked {n} TLC cases for {model}")
            if model in extended_tables:
                perm_messages.append(f"Checked {extended_tables[model][1]} TLC cases for {model} (extended)")
        replay_specs.append(("unbezel-runtime", ["--lib"], "hub::tests::revocation::tlc_permissions",
                             {"USP_PERMISSION_DIR": str(PHASE9)},
                             perm_messages))
        replay_specs.append(("unbezel-stream", ["--test", "quic_pacing"], "tlc_quic_pacing",
                             {"USP_PACING_DIR": str(PHASE10)},
                             [f"Checked {n} TLC cases for {model}" for model, n in pacing.items()]))
        run_replays(replay_specs, jobs=replay_jobs)
    if not args.replays_only:
        subprocess.run(["cargo", "test", "--locked", "-p", "unbezel-runtime",
                        "--test", "usp_stream_e2e", "--test", "tlc_mobile_lifecycle"],
                       cwd=ROOT, check=True)
        subprocess.run(["cargo", "test", "--locked", "-p", "unbezel-core",
                        "--test", "input_focus", "--test", "mobile_gesture_contract"],
                       cwd=ROOT, check=True)
        subprocess.run(["cargo", "test", "--locked", "-p", "unbezel-runtime", "--lib",
                        "--", "usp_stream::contracts::", "usp_stream::sender_commit::",
                        "hub::tests::usp_stale_control_", "hub::tests::revocation::",
                        "hub::tests::privacy_curtain::",
                        "usp_stream::revocation::",
                        "hub::tests::focus_contract::", "session::tests::live_peer_input_",
                        "usp_stream::tests::mid_stream_reconfigure_sender_resolution_"],
                       cwd=ROOT, check=True)
        subprocess.run(["cargo", "test", "--locked", "-p", "unbezel-stream-core",
                        "--test", "fec_and_proptest", "--test", "fec_certificate",
                        "--test", "zero_alloc", "--", "--nocapture"], cwd=ROOT, check=True)
        subprocess.run(["cargo", "test", "--locked", "-p", "unbezel-stream", "--lib",
                        "--test", "desktop_commit", "--test", "fec_contract",
                        "--test", "ltr_contract", "--test", "refinement",
                        "--test", "quic_pacing", "--test", "visual_quality", "--test", "e2e_pipeline"], cwd=ROOT, check=True)
        subprocess.run(["cargo", "test", "--locked", "-p", "unbezel-stream-hybrid",
                        "--test", "zero_alloc"], cwd=ROOT, check=True)
    ext_edges = sum(n for _, n in extended_tables.values())
    mobile_edges = sum(mobile.values())
    total = (pipeline_count + count + ltr_count + lease_count + focus_count + ext_edges
             + sum(n for _, n in tables.values()) + sum(runtime.values())
             + sum(display.values()) + sum(sender.values()) + sum(tiles.values())
             + sum(permissions.values()) + sum(pacing.values()))
    print(f"USP verification passed ({len(MODELS)} models, {total} Rust replay cases, "
          f"{ext_edges} extended Rust replay edges, {mobile_edges} Phase 12 mobile Rust replay edges)")
    print("Native Mac/Windows pair:", "passed" if all(pair) else "NOT RUN (no device archives)")


if __name__ == "__main__":
    main()
