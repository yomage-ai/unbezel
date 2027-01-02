#!/usr/bin/env python3
"""Check the USP TLA+ models, negative controls, Rust replays and FEC algebra."""
import hashlib
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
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


def check(jar, model, mode, prop=None, width=None):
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
        shutil.copyfile(MODEL / f"{model}.tla", directory / f"{model}.tla")
        config = (MODEL / f"{model}.cfg").read_text(encoding="utf-8").replace('"fixed"', f'"{mode}"')
        (directory / f"{model}.cfg").write_text(config, encoding="utf-8")
        result = subprocess.run(
            ["java", "-XX:+UseParallelGC", "-Xmx512m", "-cp", str(jar),
             "tlc2.TLC", "-workers", "1", "-userFile", "edges.txt", model],
            cwd=directory, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
            timeout=120,
        )
        dest = MODEL_DIRS.get(model, PHASE2)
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
            suffix = f"-{mode}" if mode != "fixed" else ""
            table = OUT / "transitions.txt" if model == "Desktop" else dest / f"{model}{suffix}.txt"
            table.write_text("\n".join(sorted(rows)) + "\n", encoding="utf-8")
            return table, len(rows)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def replay(target, test, env, messages, package="unbezel-stream"):
    result = subprocess.run(
        ["cargo", "test", "--locked", "-p", package, *target, test,
         "--", "--ignored", "--exact", "--nocapture"],
        cwd=ROOT, env={**os.environ, **env}, stdout=subprocess.PIPE, text=True,
    )
    print(result.stdout, flush=True)
    result.check_returncode()
    for message in messages:
        if message not in result.stdout.splitlines():
            raise SystemExit(f"Missing Rust replay confirmation: {message}")


def main():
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
    tables = {}
    extended_tables = {}
    for model, (_, controls) in MODELS.items():
        for mode, prop in controls.items():
            check(jar, model, mode, prop)
        tables[model] = check(jar, model, "fixed")
        if model in EXTENDED_MODES:
            extended_tables[model] = check(jar, model, "extended", width=EXTENDED_MODES[model])
    if "--models-only" in sys.argv[1:]:
        mobile_edges = sum(tables[name][1] for name in MOBILE_MODELS)
        ext_edges = sum(n for _, n in extended_tables.values())
        print(f"TLC models passed ({len(MODELS)} models, {ext_edges} extended edges, {mobile_edges} Phase 12 mobile edges)")
        return
    pipeline_count = 0
    mobile = {}
    for model, consumers in PIPELINE_REPLAYS.items():
        table, rows = tables.pop(model)
        pipeline_count += rows
        if model in MOBILE_MODELS:
            mobile[model] = rows
        target = PIPELINE_TARGETS.get(model, ["--lib"])
        for package, test in consumers:
            replay(target, test, {"USP_PIPELINE_TABLE": str(table)},
                   [f"Checked {rows} TLC cases for {model}"], package=package)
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
    replay(["--lib"], "desktop::tests::tlc_transitions", {"USP_TLC_TABLE": str(desktop)},
           [f"Checked {count} TLC decisions against DesktopCommit"])
    replay(["--test", "fec_contract"], "tlc_fec_contracts", {"USP_TLC_DIR": str(PHASE2)},
           [f"Checked {n} TLC cases for {model}" for model, (_, n) in tables.items()])
    replay(["--test", "ltr_contract"], "tlc_ltr_transitions", {"USP_LTR_TABLE": str(ltr)},
           [f"Checked {ltr_count} TLC cases for Ltr"])
    replay(["--lib"], "usp_stream::contracts::tlc_session_transitions",
           {"USP_SESSION_DIR": str(PHASE4)},
           [f"Checked {n} TLC cases for {model}" for model, n in runtime.items()],
           package="unbezel-runtime")
    focus_ext, focus_ext_count = extended_tables["InputFocus"]
    replay(["--test", "input_focus"], "tlc_input_focus",
           {"USP_FOCUS_TABLE": str(focus), "USP_FOCUS_EXTENDED_TABLE": str(focus_ext)},
           [f"Checked {focus_count} TLC cases for InputFocus",
            f"Checked {focus_ext_count} TLC cases for InputFocus (extended)"],
           package="unbezel-core")
    lease_ext, lease_ext_count = extended_tables["ControlLease"]
    replay(["--lib"], "hub::tests::focus_contract::tlc_control_lease",
           {"USP_LEASE_TABLE": str(lease), "USP_LEASE_EXTENDED_TABLE": str(lease_ext)},
           [f"Checked {lease_count} TLC cases for ControlLease",
            f"Checked {lease_ext_count} TLC cases for ControlLease (extended)"],
           package="unbezel-runtime")
    replay(["--lib"], "receiver::tests::display::tlc_display", {"USP_DISPLAY_DIR": str(PHASE6)},
           [f"Checked {display[model]} TLC cases for {model}" for model in ("Resolution", "DecodeEpoch")])
    replay(["--lib"], "sender::tests::display::tlc_resolution_retry",
           {"USP_DISPLAY_DIR": str(PHASE6)},
           [f"Checked {display['ResolutionRetry']} TLC cases for ResolutionRetry"])
    replay(["--lib"], "sender::tests::commit::tlc_sender_commit", {"USP_SENDER_DIR": str(PHASE7)},
           [f"Checked {n} TLC cases for {model}" for model, n in sender.items()])
    replay(["--test", "refinement"], "tlc_refinement", {"USP_TILE_DIR": str(PHASE8)},
           [f"Checked {n} TLC cases for {model}" for model, n in tiles.items()])
    perm_messages = []
    for model, n in permissions.items():
        perm_messages.append(f"Checked {n} TLC cases for {model}")
        if model in extended_tables:
            perm_messages.append(f"Checked {extended_tables[model][1]} TLC cases for {model} (extended)")
    replay(["--lib"], "hub::tests::revocation::tlc_permissions",
           {"USP_PERMISSION_DIR": str(PHASE9)},
           perm_messages,
           package="unbezel-runtime")
    replay(["--test", "quic_pacing"], "tlc_quic_pacing",
           {"USP_PACING_DIR": str(PHASE10)},
           [f"Checked {n} TLC cases for {model}" for model, n in pacing.items()])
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
