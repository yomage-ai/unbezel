"""Collect or check reciprocal native USP sessions on isolated Mac/Windows lab hosts."""
from __future__ import annotations

import argparse
import json
import math
from pathlib import Path
import re
import subprocess
import sys
import time
from zipfile import ZipFile

ROOT = Path(__file__).resolve().parents[1]
INSTANCE = ROOT / ".claude/skills/verify-unbezel/scripts/instance.py"
HOSTS = {"mac": "macos", "win": "windows"}


def require(ok, message):
    if not ok:
        raise ValueError(message)


def endpoints(name):
    match = re.fullmatch(r"verify-(mac|win)-([a-z0-9]+)", name)
    require(match, "expected a dedicated verify-mac-<run> or verify-win-<run> instance")
    local, run = match.groups()
    remote = "win" if local == "mac" else "mac"
    return HOSTS[local], HOSTS[remote], f"verify-{remote}-{run}"


def metrics(frames):
    kinds = [f["kind"] for f in frames]
    video = [f for f in frames if f["kind"] == "video_rx"]
    transitions = sum(a != b for a, b in zip(kinds, kinds[1:]))
    require(len(video) >= 120 and kinds.count("desktop_rx") >= 2 and transitions >= 2,
            "need sustained video and desktop transitions")
    require(frames[-1]["ts_ms"] - frames[0]["ts_ms"] >= 10_000, "trace shorter than 10 s")
    # Desktop idle periods have no frame deadline. Measure consecutive video events only.
    dt = sorted(b["interval_us"] for a, b in zip(frames, frames[1:])
                if a["kind"] == b["kind"] == "video_rx")
    require(len(dt) >= 100 and dt[0] > 0, "insufficient valid video intervals")
    p95 = dt[math.ceil(.95 * len(dt)) - 1]
    keys = sum(f["is_keyframe"] for f in video)
    require(0 < keys <= len(video) / 4, f"missing IDR evidence or keyframe storm ({keys}/{len(video)})")
    require(p95 <= 80_000 and dt[-1] <= 500_000,
            f"video stall: p95={p95} us, max={dt[-1]} us")
    return dict(video=len(video), desktop=len(frames) - len(video), transitions=transitions,
                video_keys=keys, p95_us=p95, worst_us=dt[-1])


def direction(archive, expected_os):
    with ZipFile(archive) as z:
        def read(name):
            require(z.namelist().count(name) == 1, f"missing or duplicate {name}")
            require(z.getinfo(name).file_size <= 16 * 1024 * 1024, f"oversize {name}")
            return z.read(name)

        summary = json.loads(read("summary.json"))
        local = summary["local_device_id"]
        system, remote, peer = endpoints(local)
        require(summary["os"] == system == expected_os, "wrong receiver OS or direction")
        sender = json.loads(read(f"peers/{peer}_diagnostics.json"))
        require(sender["local_device_id"] == peer and sender["os"] == remote, "wrong sender")
        require(sender["app_version"] == summary["app_version"], "mixed versions")
        rx = [s for s in summary["local_usp_streams"] if s["active"] and s["role"] == "receiver"]
        require(len(rx) == 1 and rx[0]["peer_id"] == peer, "expected one active isolated receiver")
        sid = rx[0]["session_id"]
        tx = [s for s in sender["usp_streams"] if s["role"] == "sender" and s["active"]
              and s["session_id"] == sid and s["peer_id"] == local]
        require(len(tx) == 1 and tx[0]["mode"] == "混合自适应" and tx[0]["codec"] == rx[0]["codec"],
                "missing matching hybrid sender")
        logs = [json.loads(line) for line in read(f"peers/{peer}_logs.jsonl").splitlines() if line]
        prefix = f"tx accepted peer={local} sid={sid} "
        accepted = [x["message"] for x in logs if x["subsystem"] == "usp" and x["message"].startswith(prefix)]
        require(len(accepted) == 1 and "capture=Native" in accepted[0].split() and
                "hw=true" in accepted[0].split(), "unconfirmed native capture or hardware encoder")
        events = (json.loads(line) for line in read("trace_frames.jsonl").splitlines() if line)
        frames = [e for e in events if e["session_id"] == sid and e["peer_id"] == peer
                  and e["kind"] in ("video_rx", "desktop_rx")]
        first = rx[0]["startup"]["offer_to_first_frame_ms"]
        require(0 < first <= 3000, f"missing or slow first frame ({first} ms)")
        return dict(viewer=local, sender=peer, session=sid, version=summary["app_version"],
                    first_ms=first, codec=rx[0]["codec"], **metrics(frames))


def check_pair(mac, win):
    a, b = direction(mac, "macos"), direction(win, "windows")
    require(a["viewer"] == b["sender"] and b["viewer"] == a["sender"]
            and a["version"] == b["version"] and a["session"] != b["session"],
            "need two reciprocal sessions from the same run and version")
    return {"windows_to_mac": a, "mac_to_windows": b}


def collect(name, profile="debug"):
    system, _, peer = endpoints(name)
    require({"darwin": "macos", "win32": "windows"}.get(sys.platform) == system,
            "instance name does not match the host")
    cmd = [sys.executable, "-X", "utf8", str(INSTANCE), "--name", name, "--profile", profile]

    def ctl(*args):
        return json.loads(subprocess.check_output([*cmd, "ctl", *args], cwd=ROOT, timeout=45))

    subprocess.run([*cmd, "doctor"], cwd=ROOT, check=True, timeout=10)
    require(not ctl("trace", "--status")["status"]["active"], "trace already running")
    require(not ctl("stream", "stats")["streams"], "viewer already in use")
    target = ["--target", peer]
    archive = ROOT / "target/verify/evidence" / name / f"native-{time.time_ns()}.zip"
    ctl("trace", "--start", "--secs", "60")
    try:
        try:
            stream = ctl("stream", "start", *target, "--mode", "hybrid", "--max-width", "1600",
                         "--audio", "false", "--wait-secs", "25")["stream"]
            require(stream["state"] == "active" and stream["frames_received"] > 0, "no first frame")
            time.sleep(20)
            ctl("export-diag", *target, "--out", str(archive), "--limit", "512")
        finally:
            ctl("stream", "stop", *target)
    finally:
        ctl("trace", "--stop")
    print(archive)
    result = direction(archive, system)
    require(result["session"] == stream["session_id"], "session changed while collecting")
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--profile", choices=("debug", "release"), default="debug")
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--collect", metavar="LOCAL_INSTANCE")
    mode.add_argument("--check", nargs=2, metavar=("MAC_VIEWER_ZIP", "WIN_VIEWER_ZIP"))
    args = parser.parse_args()
    print(json.dumps(collect(args.collect, args.profile) if args.collect else check_pair(*args.check), indent=2))
