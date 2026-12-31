"""Negative controls for diff classification and real-device evidence. No hardware needed."""
from contextlib import redirect_stdout
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
from zipfile import ZipFile

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))
import usp_coverage as coverage
import usp_devices as devices


class Coverage(unittest.TestCase):
    def test_registered_properties_and_replays(self):
        for model, (prop, replay, _) in coverage.RULES.items():
            spec = coverage.ROOT / "formal" / "usp" / model
            self.assertIn(prop, spec.with_suffix(".cfg").read_text(encoding="utf-8").split())
            self.assertIn("fn " + coverage.replay_name(model) + "(",
                          (coverage.ROOT / replay).read_text(encoding="utf-8"))

    def test_new_fields_and_multiple_boundaries(self):
        self.assertEqual(coverage.affected("stream-proto/src/new.rs", [
            ("struct", "Wire", "    pub clock: u32,")]), {"unmapped wire field"})
        self.assertEqual(coverage.affected("stream/src/receiver.rs", [
            ("struct", "UspReceiver", "    unknown: bool,"),
            ("fn", "record_urgent_packet_seq", "    return;")]), {"HybridRoi", "PriorityReorder"})

    def test_deletion_needs_its_own_replay_and_property(self):
        with tempfile.TemporaryDirectory() as d, patch.object(coverage, "ROOT", Path(d)), \
                patch.dict(os.environ, USP_COVERAGE_BASE="HEAD"), redirect_stdout(io.StringIO()):
            def git(*args):
                subprocess.run(["git", *args], cwd=d, check=True, stdout=subprocess.DEVNULL)
            def write(name, body):
                path = Path(d) / name
                path.parent.mkdir(exist_ok=True, parents=True)
                path.write_text(body, encoding="utf-8")

            git("init", "-q")
            src = "crates/unbezel-stream/src/receiver.rs"
            write(src, "fn stage_video_region_rect() {\n    change();\n}\n")
            git("add", ".")
            os.environ["USP_COVERAGE_BASE"] = subprocess.check_output(
                ["git", "write-tree"], cwd=d, text=True).strip()
            write(src, "fn stage_video_region_rect() {\n}\n")
            write(coverage.RX, "fn tlc_priority_reorder() { check(); }\n")
            write("formal/usp/coverage.md", "- HybridRoi.Canvas existing frame and mask\n")
            with self.assertRaisesRegex(SystemExit, "tlc_hybrid_roi"):
                coverage.check()
            write(coverage.RX, "fn tlc_hybrid_roi() { check(); }\n")
            write("formal/usp/coverage.md", "- HybridRoi.Wrong irrelevant\n")
            with self.assertRaisesRegex(SystemExit, "HybridRoi.Canvas"):
                coverage.check()
            write("formal/usp/coverage.md", "- HybridRoi.Canvas same delayed clear action\n")
            coverage.check()


class Devices(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)

    def archive(self, host, run="abc", capture="Native", all_idr=False, interval=25_000,
                bad_sid=False, only_video=False):
        viewer = f"verify-{host}-{run}"
        system, other, peer = devices.endpoints(viewer)
        sid = 1 if host == "mac" else 2
        path = self.root / (viewer + ".zip")
        common = dict(active=True, codec="HEVC", session_id=sid)
        rx = dict(**common, role="receiver", peer_id=peer, startup=dict(offer_to_first_frame_ms=120))
        tx = dict(**common, role="sender", peer_id=viewer, mode="混合自适应")
        event = dict(subsystem="usp", message=f"tx accepted peer={viewer} sid={sid} capture={capture} hw=true")
        with ZipFile(path, "w") as z:
            z.writestr("summary.json", json.dumps(dict(local_device_id=viewer, os=system,
                       app_version="dev", local_usp_streams=[rx])))
            z.writestr(f"peers/{peer}_diagnostics.json", json.dumps(dict(local_device_id=peer,
                       os=other, app_version="dev", usp_streams=[tx])))
            z.writestr(f"peers/{peer}_logs.jsonl", json.dumps(event))
            frames = (dict(ts_ms=i * interval // 1000, kind="video_rx" if only_video or i % 160 else "desktop_rx",
                           session_id=0 if bad_sid else sid, peer_id=peer, interval_us=interval,
                           is_keyframe=all_idr or i % 160 == 1) for i in range(480))
            z.writestr("trace_frames.jsonl", "\n".join(map(json.dumps, frames)))
        return path

    def test_reciprocal_pair(self):
        mac, win = self.archive("mac"), self.archive("win")
        result = devices.check_pair(mac, win)
        self.assertEqual(result["mac_to_windows"]["p95_us"], 25000)
        with self.assertRaisesRegex(ValueError, "direction"):
            devices.check_pair(mac, mac)
        with self.assertRaisesRegex(ValueError, "reciprocal"):
            devices.check_pair(mac, self.archive("win", run="other"))

    def test_unsupported_or_incomplete_runs_are_not_evidence(self):
        for reason, fault in [("native", dict(capture="Synthetic")), ("native", dict(capture="PlatformScreenCapture")),
                              ("storm", dict(all_idr=True)), ("stall", dict(interval=250000)),
                              ("transitions", dict(bad_sid=True)), ("transitions", dict(only_video=True))]:
            with self.subTest(fault=fault), self.assertRaisesRegex(ValueError, reason):
                devices.direction(self.archive("mac", **fault), "macos")

    def test_collector_stops_its_viewer_and_trace_on_export_failure(self):
        calls = []
        def ctl(command, **kwargs):
            args = command[command.index("ctl") + 1:]
            calls.append(args[:2])
            if args[0] == "export-diag":
                raise TimeoutError
            return json.dumps(dict(status=dict(active=False), streams=[],
                                   stream=dict(state="active", frames_received=1)))
        with patch.object(sys, "platform", "darwin"), patch.object(subprocess, "run"), \
                patch.object(subprocess, "check_output", ctl), patch.object(devices.time, "sleep"):
            with self.assertRaises(TimeoutError):
                devices.collect("verify-mac-abc")
        self.assertEqual(calls[-2:], [["stream", "stop"], ["trace", "--stop"]])


if __name__ == "__main__":
    unittest.main()
