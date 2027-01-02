#!/usr/bin/env python3
"""Run a Mac/Windows stream verification over an already-authorized Unbezel MCP peer."""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import importlib.util
import json
import math
import os
import re
import secrets
import subprocess
import sys
import tempfile
import time
import zipfile
from pathlib import Path, PureWindowsPath

ROOT = Path(__file__).resolve().parents[1]
VERIFY = ROOT / "target/verify"
HELPER = ROOT / ".claude/skills/verify-unbezel/scripts/instance.py"
APP_CLI = "/Applications/Unbezel.app/Contents/MacOS/unbezel-cli"


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


class Management:
    """Use only the management MCP's explicit peer tools. Never send it viewer or input commands."""

    def __init__(self, target, cli=APP_CLI):
        require(
            target and target not in ("peer", "local") and not target.startswith("ssh:"),
            "Need a paired desktop ID",
        )
        self.proc = subprocess.Popen(
            [cli, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, encoding="utf-8"
        )
        self.serial = 0
        self.target = target
        self.version = self.rpc("initialize", {"clientInfo": {"name": "unbezel-cross-test"}})["serverInfo"][
            "version"
        ]
        self.tools = {t["name"] for t in self.rpc("tools/list", {})["tools"]}

    def close(self):
        self.proc.stdin.close()
        self.proc.wait(timeout=10)

    def rpc(self, method, params):
        self.serial += 1
        print(
            json.dumps({"jsonrpc": "2.0", "id": self.serial, "method": method, "params": params}),
            file=self.proc.stdin,
            flush=True,
        )
        reply = json.loads(self.proc.stdout.readline())
        require("result" in reply, reply.get("error"))
        return reply["result"]

    def call(self, tool, **args):
        name = "unbezel_" + tool
        require(name in self.tools, f"{self.version} does not advertise {name}")
        r = self.rpc("tools/call", {"name": name, "arguments": dict(target=self.target, **args)})
        content = r["content"][0]["text"]
        require(not r.get("isError"), f"{name} failed: {content[:600]}")
        return r.get("structuredContent") or json.loads(content)

    def run(self, script, cwd=None, timeout=60):
        command = (
            "$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); "
            "$env:PYTHONUTF8='1'; " + script
        )
        params = {"command": command, "timeout_ms": timeout * 1000, "background": True}
        if cwd:
            params["cwd"] = str(cwd)
        job = self.call("exec", **params)
        task = job["task_id"]
        deadline = time.monotonic() + timeout + 10
        cursor, output = 0, {"stdout": [], "stderr": []}
        try:
            while time.monotonic() < deadline:
                r = self.call("task_output", task_id=task, cursor=cursor)
                require(not r["truncated"], f"task {task} lost output at {cursor}")
                for chunk in r["chunks"]:
                    output[chunk["stream"]].append(chunk["text"])
                cursor = r["next_cursor"]
                if r["has_more"]:
                    continue
                if r["done"]:
                    out, err = ("".join(output[k]) for k in ("stdout", "stderr"))
                    require(
                        r.get("ok") is True and r.get("exit_code") == 0,
                        f"task {task} {r['status']} {err[-1200:]} {out[-300:]}",
                    )
                    return out.strip()
                time.sleep(0.25 if timeout <= 60 else 1)
            raise TimeoutError(task)
        except BaseException:
            with contextlib.suppress(Exception):
                self.call("task_cancel", task_id=task)
            raise

    def push(self, local, remote):
        result = self.call("file_push", local_path=str(local), remote_path=str(remote))
        require(result.get("ok") is True, result.get("error"))


def instance(name):
    require(re.fullmatch(r"verify-(mac|win)-[a-f0-9]{10}", name), "Expected disposable profile name")
    spec = importlib.util.spec_from_file_location("verify_instance", HELPER)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    obj = mod.Instance(name, "release")
    return obj, mod


def stop(inst, peer):
    try:
        if inst.pid() and not inst.problems():
            response = ctl(inst, "disconnect", "--target", peer)
            print("Released test circuits", response.get("released_test_circuits", 0))
    finally:
        inst.stop(False)


def start(
    name, profile, source, network, relay_only, echo=False, deny=False, lease_secs=180, restart=False
):
    inst, mod = instance(name)
    if restart:
        # Simulate loss of the sender, without stopping the management peer or touching the OS network.
        require(
            os.name == "nt" and name.startswith("verify-win-") and source == "mixed",
            "Only restart a Windows test sender",
        )
        require(not inst.problems(), "Sender is not isolated")
    else:
        require(
            {p.name for p in inst.home.iterdir()} == {"identity.json", "personal-space-v1.json"},
            "Not a new profile",
        )
    config = json.loads((profile / "app-config.json").read_text(encoding="utf-8-sig"))
    require(config["device_id"].startswith(("verify-", "usp-test-")), "Use a dedicated test relay profile")
    secret = profile / "relay-secret.json"
    require(secret.is_file(), "Missing test relay credential")
    relay = dict(config["relay"], enabled=True, on_demand_only=True, enable_p2p=not relay_only)
    relay.pop("bearer_token", None)
    require(not echo or source == "mixed", "Echo requires a synthetic desktop")
    policy = {
        "screenshot": not deny,
        "input": echo,
        "clipboard": False,
        "command_exec": False,
        "file_read": False,
        "file_write": False,
        "allowed_file_roots": [],
    }
    cfg = dict(
        mod.SAFE_CONFIG,
        device_id=name,
        personal_space_migrated=True,
        relay_always_on_migrated=True,
        owner_label="verify",
        auto_listen=True,
        allow_agent=True,
        permission_policy=policy,
        relay=relay,
    )
    if restart:
        inst.stop(True)
    else:
        (inst.home / "app-config.json").write_text(json.dumps(cfg), encoding="utf-8")
    inst.env.update(
        UNBEZEL_VIEWER_ONLY="1",
        UNBEZEL_TEST_LEASE_SECS=str(lease_secs),
        UNBEZEL_TEST_RELAY_FILE=str(secret.resolve()),
        UNBEZEL_SYNTHETIC_CAPTURE="mixed" if source == "mixed" else "0",
        UNBEZEL_TEST_NET=network,
        UNBEZEL_TEST_ECHO="1" if echo else "0",
    )
    inst.start()
    require(not inst.problems(), "Isolation check failed")
    version = subprocess.check_output([inst.cli, "--version"], env=inst.env, text=True, timeout=10).strip()
    require(
        version == "unbezel-cli " + ctl(inst, "status")["app_version"],
        "Test desktop and CLI differ, rebuild both",
    )


def ctl(inst, *args):
    r = inst.ctl(list(args))
    record = inst.record("ctl-" + args[0], ".txt")
    record.write_text(f"args={args} exit={r.returncode}\n{r.stdout}\n{r.stderr}", encoding="utf-8")
    require(r.returncode == 0, f"{args[0]} failed ({r.returncode}) {r.stderr[-400:]} {r.stdout[:350]}")
    return json.loads(r.stdout)


def ps(value):
    return "'" + str(value).replace("'", "''") + "'"


def summarize(archive, sid, peer=None, since_ms=0):
    with zipfile.ZipFile(archive) as z:
        logs = [
            log["message"]
            for line in z.read("local_logs.jsonl").splitlines()
            if (log := json.loads(line)).get("ts_ms", 0) >= since_ms
        ]
        upgrades = sum(
            ("USP 连接路径已升级" in message or "upgraded connection path" in message)
            and (not peer or peer in message)
            for message in logs
        )
        events = [json.loads(line) for line in z.read("trace_frames.jsonl").splitlines() if line.strip()]
    frames = [f for f in events if f.get("session_id") == sid and f["kind"] in ("video_rx", "desktop_rx")]
    require(frames, "No trace for active session")
    intervals = sorted(f["interval_us"] for f in frames if f["interval_us"])
    require(intervals, "No frame intervals")
    kinds = [f["kind"] for f in frames]
    return {
        "upgrades_in_log": upgrades,
        "visual_events": len(frames),
        "video": kinds.count("video_rx"),
        "desktop": kinds.count("desktop_rx"),
        "transitions": sum(a != b for a, b in zip(kinds, kinds[1:])),
        "video_keys": sum(f["is_keyframe"] for f in frames if f["kind"] == "video_rx"),
        "desktop_keys": sum(f["is_keyframe"] for f in frames if f["kind"] == "desktop_rx"),
        "p95_ms": intervals[math.ceil(0.95 * len(intervals)) - 1] / 1000,
        "max_ms": intervals[-1] / 1000,
        "gaps_120ms": sum(t >= 120000 for t in intervals),
    }


def echo_sample(inst, peer, sid, seq, kind):
    """Time the actual input RPC through the returned pixels, on the viewer clock."""
    require(
        re.fullmatch(r"verify-(mac|win)-[a-f0-9]{10}", peer)
        and peer.split("-")[-1] == inst.name.split("-")[-1]
        and peer != inst.name,
        "Wrong echo target",
    )
    token = str(seq)
    command = {
        "type": ["keyboard", "--action", "type", "--text", "中文回显" + token],
        "move": ["pointer", "--action", "move", "--x", token, "--y", "64"],
        "scroll": ["pointer", "--action", "scroll", "--dy", token, "--dx", "0"],
        "drag": [
            "pointer",
            "--action",
            "drag",
            "--x",
            "1",
            "--y",
            "64",
            "--to-x",
            token,
            "--to-y",
            "90",
            "--steps",
            "4",
        ],
    }[kind]
    started = time.time_ns() // 1000
    grid = seq in (252, 253, 254)
    sample = None
    deadline = time.monotonic() + (4 if grid else 2)
    try:
        result = ctl(inst, *command, "--target", peer)
        require(result.get("ok") is not False, result.get("error", "Input denied"))
    except RuntimeError as exc:
        if f"peer `{peer}` disconnected: upgraded connection path" not in str(exc):
            raise
        # The peer may already have applied the command before losing its
        # reply. Never replay input. The original CLI failure stays on disk;
        # only the corresponding new pixels can satisfy this probe.
        inst.record("echo-upgrade", ".txt").write_text(str(exc), encoding="utf-8")
    while time.monotonic() < deadline:
        try:
            session, value, at, checked, wrong = map(
                int, (inst.home / "virtual-echo.txt").read_text().split()
            )
            if session and value == seq and at >= started:
                if session != sid:
                    current = ctl(inst, "stream", "stats", "--target", peer)["stream"]
                    if current["session_id"] != session or current["state"] != "active":
                        time.sleep(0.02)
                        continue
                    sid = session
                ms = (at - started) / 1000
                if not grid:
                    return ms
                sample = {"checked": checked, "wrong": wrong, "ms": ms}
                if checked and not wrong:
                    return sample
        except (OSError, ValueError):
            pass
        time.sleep(0.005)
    return sample


def percentile(values):
    return sorted(values)[math.ceil(0.95 * len(values)) - 1] if values else None


def summarize_progress(samples):
    """Keep counts across path upgrades without treating a new session as a drop."""
    sessions = {}
    for row in samples:
        sid = row["sid"]
        if not sid or not row["frames"]:
            continue
        counts = sessions.setdefault(sid, {"first_s": row["t"], "relay": row["relay"], "quic": row["quic"]})
        counts["last_s"] = row["t"]
        for k in ("frames", "drops", "visual_events", "visual_keyframes"):
            if row.get(k) is not None:
                counts[k] = max(counts.get(k, 0), row[k])
    return {
        "sessions": sessions,
        "sampled_frames": sum(s["frames"] for s in sessions.values()),
        "sampled_drops": sum(s.get("drops", 0) for s in sessions.values()),
    }


def view(
    name,
    peer,
    mode,
    duration,
    display=0,
    echo=False,
    source="mixed",
    width=1600,
    repeat=False,
    restart_sender=None,
):
    inst, _ = instance(name)
    require(not inst.problems(), "Viewer not isolated")
    until = time.monotonic() + 40
    while time.monotonic() < until:
        s = ctl(inst, "status")
        if s.get("relay_status", {}).get("online_peer_count", 0):
            break
        time.sleep(1)
    else:
        raise TimeoutError("Test peer unavailable on relay")
    ctl(inst, "trace", "--start", "--secs", "60")
    opts = ["--target", peer]
    try:
        launch_ms = time.time_ns() // 1_000_000
        launch = time.monotonic()
        open_args = [
            "stream",
            "start",
            *opts,
            "--mode",
            mode,
            "--max-width",
            str(width),
            "--audio",
            "false",
            "--display",
            str(display),
            "--wait-secs",
            "25",
        ]
        initial = ctl(inst, *open_args)["stream"]
        redial_ms = None
        if restart_sender:
            interrupted = time.monotonic()
            restart_sender()
            until = time.monotonic() + 35
            while True:
                old = ctl(inst, "stream", "stats", *opts)["stream"]
                if old and old["state"] in ("error", "stopped"):
                    break
                require(time.monotonic() < until, "Viewer never detected sender loss")
                time.sleep(0.25)
            while not ctl(inst, "status").get("relay_status", {}).get("online_peer_count", 0):
                require(time.monotonic() < until, "Sender did not re-register")
                time.sleep(0.5)
            launch = time.monotonic()
        if repeat or restart_sender:
            again = ctl(inst, *open_args)["stream"]
            require(
                again["session_id"] != initial["session_id"], "Previous session incorrectly satisfied start"
            )
            initial = again
            if restart_sender:
                redial_ms = round((time.monotonic() - interrupted) * 1000)
        require(initial["frames_received"] > 0 and initial["state"] == "active", "No first frame")
        start_time = time.monotonic()
        last, prev, samples, max_gap = 0, None, [], 0
        probes = []
        next_probe = 0.4
        plan = ["type", "move"] * 20 + ["scroll", "drag"]
        next_update = 60
        sample_file = inst.record(mode, "-samples.json")
        while True:
            elapsed = time.monotonic() - start_time
            stream = ctl(inst, "stream", "stats", *opts)["stream"]
            require(
                stream["state"] in ("active", "reconnecting", "starting"), str(stream["last_stop_reason"])
            )
            tel = stream.get("telemetry") or {}
            key = stream["session_id"], stream["frames_received"]
            max_gap = max(max_gap, elapsed - last)
            if key[1] > 0 and (prev is None or key[0] != prev[0] or key[1] > prev[1]):
                last, prev = elapsed, key
            require(source == "native" or elapsed - last < 10, "No new frames for ten seconds")
            samples.append(
                {
                    "t": round(elapsed, 2),
                    "sid": key[0],
                    "frames": key[1],
                    "state": stream["state"],
                    "relay": tel.get("relay_active"),
                    "quic": tel.get("quic_fallback"),
                    "visual_events": tel.get("visual_events"),
                    "visual_keyframes": tel.get("visual_keyframes"),
                    "fps": tel.get("fps"),
                    "drops": tel.get("frames_dropped"),
                    "loss": tel.get("loss_pct"),
                }
            )
            if elapsed >= next_update:
                sample_file.write_text(json.dumps(samples), encoding="utf-8")
                print(
                    f"{elapsed:.0f}s frames={key[1]} state={stream['state']}", file=sys.stderr, flush=True
                )
                next_update += 60
            if elapsed >= duration:
                break
            if echo and len(probes) < len(plan):
                if elapsed >= next_probe:
                    kind = plan[len(probes)]
                    probes.append((kind, echo_sample(inst, peer, key[0], 10 + len(probes), kind)))
                    next_probe += min(0.4, duration / 46)
                time.sleep(min(0.4, max(0, next_probe - (time.monotonic() - start_time))))
            else:
                time.sleep(min(2, duration - elapsed))
        require(
            stream["state"] == "active" and tel and not tel["audio_active"], "Expected live silent stream"
        )
        require(0 < stream["width"] <= width, "Width option lost during dial")
        archive = inst.record(mode, ".zip")
        ctl(inst, "export-diag", *opts, "--out", str(archive), "--limit", "300")
        sample_file.write_text(json.dumps(samples), encoding="utf-8")
        result = summarize(archive, stream["session_id"], peer, launch_ms)
        result.update(
            source=source,
            display=display,
            redial_ms=redial_ms,
            restart_sender=restart_sender is not None,
            repeated=repeat,
            open_ms=round((start_time - launch) * 1000),
            probes=len(probes),
            timeouts=sum(dt is None for _, dt in probes),
            echo_p95_ms={
                k: percentile([dt for name, dt in probes if name == k and dt is not None])
                for k in sorted({name for name, _ in probes})
            },
        )
        inst.record(mode, "-echo.json").write_text(json.dumps(probes))
        result.update(
            progress=summarize_progress(samples),
            last_progress_s=round(last, 2),
            rx_total=tel.get("visual_events"),
            keys_total=tel.get("visual_keyframes"),
            max_progress_gap_s=round(max_gap, 2),
        )
        result.update(
            mode=stream["mode"],
            frames=stream["frames_received"],
            width=stream["width"],
            codec=tel["codec_label"],
            quic=tel["quic_fallback"],
            relay=tel["relay_active"],
            duration=round(elapsed, 2),
            sid=stream["session_id"],
            first_ms=initial["telemetry"]["startup_first_frame_ms"],
            loss=stream["max_loss_pct"],
            drops=tel["frames_dropped"],
            gpu_cpu_switches=stream["gpu_cpu_switches"],
        )
        # Keep the static pixel checks outside the moving-frame timing window.
        if echo:
            result["grid"] = {
                phase: echo_sample(inst, peer, stream["session_id"], seq, command)
                for phase, seq, command in [
                    ("baseline", 252, "type"),
                    ("scroll", 253, "scroll"),
                    ("edit", 254, "type"),
                ]
            }
            inst.record(mode, "-grid.json").write_text(json.dumps(result["grid"]), encoding="utf-8")
            clarity = inst.home / "virtual-clarity.json"
            if clarity.exists():
                result["clarity"] = json.loads(clarity.read_text(encoding="utf-8"))
            echo_sample(inst, peer, stream["session_id"], 0, "type")
        if os.name == "nt" and source == "mixed":
            _, mod = instance(name)
            width_px, height_px = mod.capture_window(inst.pid(), inst.record(mode, ".png"))
            result["window_size"] = [width_px, height_px]
        return result
    except BaseException:
        with contextlib.suppress(Exception):
            ctl(inst, "export-diag", *opts, "--out", str(inst.record("failed", ".zip")), "--limit", "300")
        raise
    finally:
        ctl(inst, "stream", "stop", *opts)


def worker(args):
    if args.worker in ("start", "restart"):
        start(
            args.name,
            Path(args.profile),
            args.source,
            args.net,
            args.relay_only,
            args.echo,
            args.deny,
            args.lease_secs,
            restart=args.worker == "restart",
        )
    elif args.worker == "view":
        print(
            json.dumps(
                view(
                    args.name,
                    args.peer,
                    args.mode,
                    args.seconds,
                    args.display,
                    args.echo,
                    args.source,
                    args.width,
                    args.repeat,
                )
            )
        )
    elif args.worker == "denied":
        obj, _ = instance(args.name)
        require(not obj.problems(), "Not isolated")
        opts = ["stream", "start", "--target", args.peer]
        bad = obj.ctl([*opts, "--display-index", "1"])
        require(bad.returncode == 1 and "unknown" in bad.stderr, "Unknown flag silently accepted")
        until = time.monotonic() + 35
        while not ctl(obj, "status").get("relay_status", {}).get("online_peer_count", 0):
            require(time.monotonic() < until, "No peer")
            time.sleep(1)
        try:
            denied = obj.ctl([*opts, "--wait-secs", "20"])
            obj.record("denied", ".txt").write_text(denied.stdout + denied.stderr, encoding="utf-8")
            if denied.returncode != 4:
                with contextlib.suppress(Exception):
                    ctl(
                        obj,
                        "export-diag",
                        "--target",
                        args.peer,
                        "--out",
                        str(obj.record("denied", ".zip")),
                        "--limit",
                        "300",
                    )
            require(
                denied.returncode == 4 and json.loads(denied.stdout)["error"] == "stream_denied",
                f"Denial exit {denied.returncode} {denied.stdout[:300]}",
            )
            print(json.dumps({"bad_flag": bad.returncode, "permission": denied.returncode}))
        finally:
            ctl(obj, "stream", "stop", "--target", args.peer)
    elif args.worker == "stop":
        obj, _ = instance(args.name)
        stop(obj, args.peer)
    else:
        obj, mod = instance(args.name)
        require(not obj.problems(), "Not isolated")
        width, height = mod.capture_window(obj.pid(), obj.record("viewer", ".png"))
        print(width, height)


def remote_worker(m, args, name, verb, *extra, timeout=90):
    cmd = ["python", "scripts/cross-machine-test.py", "--worker", verb, "--name", name, *extra]
    return m.run("& " + " ".join(map(ps, cmd)) + "; exit $LASTEXITCODE", args.remote, timeout)


def init_pair(m, args, mac, win):
    VERIFY.mkdir(exist_ok=True, parents=True)
    with tempfile.TemporaryDirectory(dir=VERIFY) as tmp:
        subprocess.run([ROOT / "target/debug/examples/verify_pair", tmp, mac, win], check=True, timeout=30)
        Path(tmp, mac).rename(VERIFY / mac)
        remote = PureWindowsPath(args.inbox)
        files = ["identity.json", "personal-space-v1.json"]
        try:
            for file in files:
                m.push(Path(tmp, win, file), remote / (win + "-" + file))
            dest = PureWindowsPath("target/verify") / win
            moves = "; ".join(
                f"Move-Item -LiteralPath {ps(remote / (win + '-' + f))} -Destination {ps(dest / f)}"
                for f in files
            )
            m.run(f"New-Item -ItemType Directory -Path {ps(dest)} | Out-Null; {moves}", args.remote)
        finally:
            m.run(
                "; ".join(
                    f"Remove-Item -LiteralPath {ps(remote / (win + '-' + f))} -Force -ErrorAction SilentlyContinue"
                    for f in files
                )
                + "; exit 0"
            )


def run_pair(m, args):
    runid = secrets.token_hex(5)
    mac, win = "verify-mac-" + runid, "verify-win-" + runid
    print("Profiles", mac, win, flush=True)
    results = {}
    local, _ = instance(mac)
    failed = None
    try:
        init_pair(m, args, mac, win)
        switches = ["--echo"] if args.echo else []
        lease_secs = 90 + (args.seconds + 35) * len(args.modes.split(",")) * (
            2 if args.bidirectional else 1
        )

        def launch_sender(verb):
            print(
                remote_worker(
                    m,
                    args,
                    win,
                    verb,
                    "--profile",
                    args.remote_profile,
                    "--lease-secs",
                    lease_secs,
                    "--source",
                    args.win_source,
                    "--net",
                    args.net,
                    *switches,
                    *(["--relay-only"] if args.relay_only else []),
                ),
                flush=True,
            )

        launch_sender("start")
        start(
            mac,
            Path(args.profile),
            args.source,
            args.net,
            args.relay_only,
            args.echo,
            args.deny,
            lease_secs,
        )
        if args.deny:
            result = remote_worker(m, args, win, "denied", "--peer", mac)
            results["negative"] = json.loads(result)
            print("Negative checks", result, flush=True)
            return results
        for mode in args.modes.split(","):
            if not args.reverse_only:
                results["win-" + mode] = view(
                    mac,
                    win,
                    mode,
                    args.seconds,
                    args.display,
                    args.echo,
                    args.win_source,
                    args.width,
                    args.repeat,
                    (lambda: launch_sender("restart")) if args.redial else None,
                )
                print("Windows -> Mac", results["win-" + mode], flush=True)
            if args.bidirectional or args.reverse_only:
                data = remote_worker(
                    m,
                    args,
                    win,
                    "view",
                    "--peer",
                    mac,
                    "--seconds",
                    args.seconds,
                    "--mode",
                    mode,
                    "--display",
                    args.display,
                    "--width",
                    args.width,
                    "--source",
                    args.source,
                    *switches,
                    *(["--repeat"] if args.repeat else []),
                    timeout=args.seconds + 120,
                )
                results["mac-" + mode] = json.loads(data)
                print("Mac -> Windows", results["mac-" + mode], flush=True)
        for item in results.values():
            item["network"] = args.net
        return results
    except BaseException as exc:
        failed = type(exc).__name__
        raise
    finally:
        local.evidence.mkdir(parents=True, exist_ok=True)
        cleanup_errors = []
        for side, close in (
            ("Mac", lambda: stop(local, win)),
            ("Windows", lambda: print(remote_worker(m, args, win, "stop", "--peer", mac), flush=True)),
        ):
            try:
                close()
            except (
                SystemExit,
                OSError,
                subprocess.SubprocessError,
                ValueError,
                RuntimeError,
                LookupError,
            ) as exc:
                cleanup_errors.append(f"{side} cleanup failed ({type(exc).__name__})")
                print(str(exc)[:600], file=sys.stderr)
        (local.evidence / "results.json").write_text(
            json.dumps(results, indent=2, ensure_ascii=False), encoding="utf-8"
        )
        issues = evaluate(results, args)
        if failed:
            issues.append(f"Run incomplete ({failed})")
        report = {"inventory": args.inventory, "violations": issues + cleanup_errors}
        if args.baseline and results:
            try:
                report["delta"] = comparison(results, json.loads(args.baseline.read_text(encoding="utf-8")))
            except RuntimeError as e:
                report["violations"].append(str(e))
                print(str(e), file=sys.stderr)
                args.invalid_baseline = True
        (local.evidence / "report.json").write_text(
            json.dumps(report, indent=2, ensure_ascii=False), encoding="utf-8"
        )

        if cleanup_errors and failed is None:
            raise RuntimeError(", ".join(cleanup_errors))


def preflight(m, args):
    import ctypes
    import shutil
    from platform import machine

    peer = m.call("inspect")
    require(
        peer.get("online") and peer.get("tasks") and peer.get("command_exec"),
        "Remote job support unavailable",
    )
    require(
        {"unbezel_task_output", "unbezel_task_cancel", "unbezel_task_status"} <= m.tools,
        "Update the MCP executable",
    )
    caps = m.call("capabilities")
    policy = caps["policy"]
    require(policy["file_write"] and policy["command_exec"], "Need file delivery and background jobs")
    scope = caps.get("file_access", {}).get("write", {})
    roots = scope.get("roots") or policy["allowed_file_roots"]
    require(scope.get("scope") != "denied", "Remote writes are disabled")
    if not args.inbox and len(roots) == 1:
        args.inbox = roots[0]
    require(
        args.inbox and PureWindowsPath(args.inbox).is_absolute(),
        "Set --inbox explicitly for legacy peers. Empty roots are not unrestricted.",
    )
    if roots:
        require(
            any(
                PureWindowsPath(root) in (PureWindowsPath(args.inbox), *PureWindowsPath(args.inbox).parents)
                for root in roots
            ),
            "Inbox is outside writable roots",
        )
    require(
        PureWindowsPath(args.remote).is_absolute()
        and PureWindowsPath(args.remote).name.startswith("unbezel-verify-"),
        "Use an absolute, isolated unbezel-verify-* remote directory",
    )
    for tool in ("cargo", "git", "rustc"):
        require(shutil.which(tool), f"Missing {tool}")
    capture = bool(
        ctypes.CDLL(
            "/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics"
        ).CGPreflightScreenCaptureAccess()
        & 1
    )
    if args.source == "native" and (args.bidirectional or args.reverse_only):
        require(capture, "macOS screen capture is not authorized for this process")
    require(Path(args.profile, "relay-secret.json").is_file(), "Missing dedicated local relay profile")
    inventory = m.run(
        """
        Add-Type -AssemblyName System.Windows.Forms
        $tools=@(Get-Command python,git,rustc,cargo | ForEach-Object {$_.Name})
        $monitors=@([System.Windows.Forms.Screen]::AllScreens | ForEach-Object {$_.Bounds.ToString()})
        $gpu=@(Get-CimInstance Win32_VideoController | ForEach-Object {$_.Name})
        $commit=git rev-parse HEAD
        if($LASTEXITCODE) {exit 1}
        [ordered]@{tools=$tools;displays=$monitors;gpu=$gpu;head=$commit;
    """
        + f"""inbox=Test-Path -LiteralPath {ps(args.inbox)} -PathType Container
        profile=Test-Path -LiteralPath {ps(PureWindowsPath(args.remote_profile) / "relay-secret.json")} -PathType Leaf
        }} | ConvertTo-Json -Compress""",
        args.remote,
    )
    windows = json.loads(inventory)
    require(windows["inbox"] and windows["profile"], "Remote inbox or dedicated test profile missing")
    require(
        windows["head"]
        == subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip(),
        "Mac and Windows checkouts must use the same base commit",
    )
    if args.win_source == "native":
        require(args.display < len(windows["displays"]), "Requested Windows display is absent")
    report = {
        "mcp": m.version,
        "peer": peer["version"],
        "mac_capture": capture,
        "mac": machine(),
        "windows": windows,
        "write_scope": scope.get("scope", "legacy_explicit_inbox"),
    }
    print("Preflight", json.dumps(report, ensure_ascii=False), flush=True)
    return report


def deploy(m, args):
    from verify_deploy import package

    VERIFY.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=VERIFY) as tmp:
        archive = Path(tmp) / "deploy.zip"
        head, count = package(ROOT, archive)
        print("Deploying", count, "overlays against", head, flush=True)
        dst = PureWindowsPath(args.inbox) / ("unbezel-verify-" + secrets.token_hex(8) + ".zip")
        sha = hashlib.sha256(archive.read_bytes()).hexdigest()
        try:
            m.push(archive, dst)
            print(
                m.run(
                    f"""
                if((Get-FileHash -LiteralPath {ps(dst)} -Algorithm SHA256).Hash -ne {ps(sha)}) {{throw 'Mismatched archive'}}
                python {ps(dst)}
                exit $LASTEXITCODE
            """,
                    args.remote,
                ),
                flush=True,
            )
        finally:
            m.run(f"Remove-Item -LiteralPath {ps(dst)} -ErrorAction SilentlyContinue; exit 0")
    build = [
        "cargo",
        "build",
        "--locked",
        "--release",
        "-p",
        "unbezel-app",
        "-p",
        "unbezel-cli",
        "--features",
        "unbezel-app/verify-stream",
    ]
    subprocess.run(
        ["cargo", "build", "--locked", "-p", "unbezel-cli", "--example", "verify_pair"],
        cwd=ROOT,
        check=True,
    )
    with subprocess.Popen(build, cwd=ROOT) as local_build:
        m.run(" ".join(build) + "; exit $LASTEXITCODE", args.remote, timeout=1800)
        require(local_build.wait() == 0, "Local verification build failed")
    if args.suite == "matrix":
        replay = m.run(
            "cargo test --locked -p unbezel-core --test m0_scenarios windows_edge_replay; exit $LASTEXITCODE",
            args.remote,
            timeout=900,
        )
        require("1 passed" in replay, "Windows edge replay was skipped")
        args.inventory["windows_edge_replay"] = {"passed": 100, "physical": False}
        print("Windows edge replay passed (100 synthetic pushes)", flush=True)


def verify_versions(m, args):
    local = subprocess.check_output(
        [ROOT / "target/release/unbezel-cli", "--version"], cwd=ROOT, text=True, timeout=10
    ).strip()
    remote = m.run("& ./target/release/unbezel-cli.exe --version; exit $LASTEXITCODE", args.remote)
    require(
        local.startswith("unbezel-cli ") and remote == local,
        "Different test CLI versions, rerun with --deploy",
    )
    args.inventory["test_cli"] = local.split(" ", 1)[1]
    print("Test binaries", local, flush=True)


def evaluate(results, args):
    issues = []
    for case, r in results.items():
        if case == "negative":
            continue
        expected = {"hybrid": "混合自适应", "video": "极速视频", "sharp": "锐利办公"}
        if r.get("mode") != expected[case.rsplit("-", 1)[1]]:
            issues.append(f"{case} unexpected stream mode {r.get('mode')}")
        if getattr(args, "redial", False) and not r.get("redial_ms"):
            issues.append(case + " missing a new session after sender restart")
        if args.relay_only and not r["relay"]:
            issues.append(case + " was not relayed")
        if args.net == "impaired":
            sessions = r["progress"]["sessions"]
            session = sessions.get(r["sid"]) or sessions.get(str(r["sid"]), {})
            first = session.get("first_s", r["last_progress_s"])
            if not r["quic"] or r["last_progress_s"] - first < 9:
                issues.append(case + " missing recovery after the QUIC interruption")
        if r["source"] == "mixed" and case.endswith("-hybrid") and r["transitions"] < 2:
            issues.append(case + " missing video/desktop alternation")
        if case.endswith("-video") and not r["video"]:
            issues.append(case + " no video decoded")
        if args.echo:
            for phase in ("baseline", "scroll", "edit"):
                sample = r.get("grid", {}).get(phase)
                if not sample or not sample["checked"] or sample["wrong"]:
                    issues.append(f"{case} {phase} grid missing or stale pixels")
            if r["probes"] != 42 or r["timeouts"]:
                issues.append(case + " missing input feedback")
            for kind, limit in (("move", 60), ("type", 80)):
                v = r["echo_p95_ms"].get(kind)
                if v is None or v > limit:
                    issues.append(f"{case} {kind} P95 {v} ms exceeds {limit}")
        if args.net == "normal" and r["source"] == "mixed" and r["p95_ms"] > 25:
            issues.append(f"{case} frame P95 {r['p95_ms']} ms exceeds 25")
    return issues


def comparison(results, baseline):
    changes = {}
    for case, r in results.items():
        b = baseline.get(case)
        if case == "negative":
            continue
        require(b, f"No baseline for {case}")
        require(
            all(
                b.get(k) == r.get(k)
                for k in (
                    "source",
                    "width",
                    "mode",
                    "relay",
                    "quic",
                    "network",
                    "codec",
                    "display",
                    "probes",
                    "repeated",
                    "restart_sender",
                )
            ),
            f"Incompatible baseline for {case}",
        )
        changes[case] = {
            k: round(r[k] - b[k], 3) for k in ("open_ms", "p95_ms", "max_ms", "gaps_120ms") if k in b
        }
    require(changes, "No matching baseline")
    return changes


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--worker", choices=["start", "restart", "view", "stop", "shot", "denied"])
    for k in ("target", "name", "peer", "profile", "remote-profile", "remote", "inbox"):
        p.add_argument("--" + k)
    p.add_argument("--mode", default="hybrid")
    p.add_argument("--modes", default="hybrid,video")
    p.add_argument("--display", type=int, default=0)
    p.add_argument("--lease-secs", type=int, default=180, help=argparse.SUPPRESS)
    p.add_argument("--width", type=int, default=1600)
    p.add_argument("--seconds", type=int, default=20)
    p.add_argument("--net", choices=["normal", "low", "impaired"], default="normal")
    for k in ("source", "win-source"):
        p.add_argument("--" + k, choices=["native", "mixed"], default="mixed")
    for k in ("relay-only", "bidirectional", "reverse-only", "echo", "repeat", "deny", "redial"):
        p.add_argument("--" + k, action="store_true")
    p.add_argument("--baseline", type=Path)
    p.add_argument("--deploy", action="store_true")
    p.add_argument("--suite", choices=["stream", "desktop-interactive", "soak", "matrix"], default="stream")
    args = p.parse_args()
    if args.worker:
        worker(args)
        return
    if not args.target:
        p.error("--target is required")
    config = VERIFY / "machines.json"
    settings = (
        json.loads(config.read_text(encoding="utf-8")).get(args.target, {}) if config.exists() else {}
    )
    for name in ("profile", "remote_profile", "remote", "inbox"):
        if not getattr(args, name):
            setattr(args, name, settings.get(name))
    require(
        args.remote and args.profile and args.remote_profile,
        "Set test folders in target/verify/machines.json or pass them explicitly",
    )
    require(
        64 <= args.width <= 3840 and 0 <= args.display <= 15 and 3 <= args.seconds <= 43200,
        "Invalid limits",
    )
    require(set(args.modes.split(",")) <= {"hybrid", "video", "sharp"}, "Unsupported mode")
    if args.suite == "desktop-interactive":
        args.echo = True
    if args.suite == "soak":
        args.seconds = max(args.seconds, 1800)
        args.modes = "hybrid"
    require(not args.echo or args.seconds >= 20, "Echo requires 20 seconds for 42 probes")
    require(not (args.bidirectional and args.reverse_only), "Choose one direction option")
    require(not (args.net == "impaired" and args.relay_only), "The impairment fixture requires QUIC")
    require(
        not (args.echo or args.suite == "matrix") or (args.source == args.win_source == "mixed"),
        "Echo only supports virtual desktops",
    )
    if args.suite == "matrix":
        require(
            not (
                args.baseline
                or args.reverse_only
                or args.deny
                or args.echo
                or args.relay_only
                or args.repeat
                or args.net != "normal"
            ),
            "The matrix sets directions, paths and workloads",
        )
    if args.redial:
        require(
            args.win_source == "mixed"
            and not (args.bidirectional or args.reverse_only or args.echo or args.deny or args.repeat)
            and args.suite == "stream",
            "Redial tests restart only the isolated Windows synthetic sender",
        )
    if args.deny:
        require(args.suite == "stream" and not args.baseline, "Use --deny as a standalone check")
    with contextlib.closing(Management(args.target)) as m:
        args.inventory = preflight(m, args)
        if args.deploy:
            deploy(m, args)
        verify_versions(m, args)
        cases = (
            [args]
            if args.suite != "matrix"
            else [
                argparse.Namespace(**{**vars(args), **row})
                for row in (
                    {"deny": True},
                    {
                        "bidirectional": True,
                        "echo": True,
                        "modes": "hybrid",
                        "seconds": max(args.seconds, 20),
                    },
                    {"bidirectional": True, "modes": "video", "repeat": True},
                    {"bidirectional": False, "modes": "hybrid", "redial": True, "net": "low"},
                    {
                        "bidirectional": True,
                        "modes": "hybrid",
                        "net": "impaired",
                        "seconds": max(args.seconds, 16),
                    },
                    {"bidirectional": True, "modes": "hybrid", "net": "low", "relay_only": True},
                )
            ]
        )
        failures = []
        for case in cases:
            try:
                results = run_pair(m, case)
                failures.extend(evaluate(results, case))
                if getattr(case, "invalid_baseline", False):
                    failures.append("Baseline does not match this run")
            except (RuntimeError, TimeoutError, subprocess.SubprocessError) as e:
                if len(cases) == 1:
                    raise
                failures.append(str(e))
        if failures:
            raise SystemExit("\n".join(failures))


if __name__ == "__main__":
    main()
