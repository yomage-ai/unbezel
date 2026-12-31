"""Offline checks for cross-machine testing. No desktop or paired device needed."""

import argparse
import json
import runpy
import subprocess
import tempfile
import time
import unittest
import zipfile
from pathlib import Path

from verify_deploy import install, package, supported

RUN = runpy.run_path(str(Path(__file__).with_name("cross-machine-test.py")))


class CrossMachineTests(unittest.TestCase):
    def test_path_upgrade_checks_real_marker_without_replaying_input(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            calls = []
            peer = "verify-win-0123456789"

            def ctl(args):
                calls.append(args[0])
                if args[0] == "stream":
                    return subprocess.CompletedProcess(
                        args, 0, '{"stream":{"state":"active","session_id":8}}', ""
                    )
                (root / "virtual-echo.txt").write_text(f"8 12 {time.time_ns() // 1000} 0 0")
                return subprocess.CompletedProcess(
                    args, 1, "", f"peer `{peer}` disconnected: upgraded connection path"
                )

            inst = argparse.Namespace(
                name="verify-mac-0123456789", home=root, ctl=ctl, record=lambda k, ext: root / (k + ext)
            )
            self.assertIsNotNone(RUN["echo_sample"](inst, peer, 7, 12, "move"))
            self.assertEqual(calls, ["pointer", "stream"])
            self.assertTrue((root / "echo-upgrade.txt").is_file())
            inst.ctl = lambda args: subprocess.CompletedProcess(args, 1, "", "permission denied")
            with self.assertRaisesRegex(RuntimeError, "permission denied"):
                RUN["echo_sample"](inst, peer, 7, 12, "move")

    def test_metrics_filter_by_session_and_media_kind(self):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "test.zip"
            with zipfile.ZipFile(path, "w") as z:
                frames = [
                    {
                        "session_id": sid,
                        "kind": kind,
                        "interval_us": micros,
                        "is_keyframe": key,
                    }
                    for sid, kind, micros, key in [
                        (1, "video_rx", 0, True),
                        (1, "desktop_rx", 10_000, True),
                        (2, "video_rx", 400_000, True),
                        (1, "video_rx", 120_000, False),
                        (1, "video_tx", 500_000, True),
                    ]
                ]
                z.writestr("local_logs.jsonl", b"")
                z.writestr("trace_frames.jsonl", "\n".join(map(json.dumps, frames)))
            r = RUN["summarize"](path, 1)
            self.assertEqual(
                [
                    r[k]
                    for k in (
                        "visual_events",
                        "transitions",
                        "video_keys",
                        "desktop_keys",
                        "p95_ms",
                        "gaps_120ms",
                    )
                ],
                [3, 2, 1, 1, 120, 1],
            )
            with self.assertRaises(RuntimeError):
                RUN["summarize"](path, 7)

    def test_single_track_and_missing_echo_fail_acceptance(self):
        args = argparse.Namespace(relay_only=False, net="normal", echo=True)
        result = {
            "source": "mixed",
            "mode": "混合自适应",
            "transitions": 0,
            "grid": {p: {"checked": 1350, "wrong": 0} for p in ("baseline", "scroll", "edit")},
            "probes": 42,
            "timeouts": 1,
            "echo_p95_ms": {"move": 61, "type": 80},
            "p95_ms": 25,
        }
        self.assertEqual(len(RUN["evaluate"]({"mac-hybrid": result}, args)), 3)
        result.update(transitions=2, timeouts=0, echo_p95_ms={"move": 60, "type": 80})
        self.assertFalse(RUN["evaluate"]({"mac-hybrid": result}, args))
        result["grid"]["edit"]["wrong"] = 1
        result["grid"]["scroll"] = None
        self.assertEqual(len(RUN["evaluate"]({"mac-hybrid": result}, args)), 2)
        with self.assertRaises(RuntimeError):
            RUN["comparison"]({"mac-hybrid": result}, {"mac-hybrid": {"source": "native"}})

    def test_impairment_must_run_in_final_session_and_retain_mode(self):
        args = argparse.Namespace(relay_only=False, net="impaired", echo=False)
        row = {
            "source": "mixed",
            "sid": 2,
            "mode": "极速视频",
            "transitions": 3,
            "quic": True,
            "last_progress_s": 21,
            "progress": {"sessions": {"2": {"first_s": 19}}},
        }
        case = {"mac-hybrid": row}
        self.assertEqual(len(RUN["evaluate"](case, args)), 2)
        row["mode"] = "混合自适应"
        row["progress"]["sessions"]["2"]["first_s"] = 3
        self.assertFalse(RUN["evaluate"](case, args))
        row["progress"]["sessions"] = {2: {"first_s": 0}}
        self.assertFalse(RUN["evaluate"](case, args))

    def test_redial_needs_new_session_and_mismatched_paths_reject_comparison(self):
        args = argparse.Namespace(relay_only=False, net="low", echo=False, redial=True)
        data = {"source": "mixed", "mode": "混合自适应", "transitions": 3, "quic": True, "p95_ms": 45}
        case = {"win-hybrid": data}
        self.assertEqual(len(RUN["evaluate"](case, args)), 1)
        data.update(redial_ms=4000)
        self.assertFalse(RUN["evaluate"](case, args))
        self.assertEqual(RUN["comparison"](case, case)["win-hybrid"]["p95_ms"], 0)
        for key, value in [("quic", False), ("probes", 42), ("display", 1)]:
            with self.assertRaises(RuntimeError):
                RUN["comparison"](case, {"win-hybrid": dict(data, **{key: value})})
        with self.assertRaises(RuntimeError):
            RUN["comparison"]({**case, "mac-hybrid": data}, case)

    def test_incomplete_run_still_cleans_both_sides_and_reports_failure(self):
        from unittest.mock import Mock, patch

        with tempfile.TemporaryDirectory() as d:
            local = Mock(evidence=Path(d))
            remote = Mock()
            stop = Mock(side_effect=RuntimeError("cleanup"))
            functions = RUN["run_pair"].__globals__
            with (
                patch("builtins.print"),
                patch.dict(
                    functions,
                    instance=lambda _: (local, None),
                    stop=stop,
                    remote_worker=remote,
                    init_pair=Mock(side_effect=TimeoutError("transfer")),
                ),
                self.assertRaisesRegex(TimeoutError, "transfer"),
            ):
                RUN["run_pair"](None, argparse.Namespace(inventory={}, baseline=None))
            stop.assert_called_once()
            remote.assert_called_once()
            report = json.loads((local.evidence / "report.json").read_text())
            self.assertEqual(len(report["violations"]), 2)

    def test_upgrade_keeps_per_session_high_water_marks(self):
        rows = [
            {"sid": s, "frames": f, "drops": d, "t": i, "quic": s == 2, "relay": s == 1}
            for i, (s, f, d) in enumerate([(1, 21, 2), (1, 30, 3), (None, 0, None), (2, 2, 0), (2, 7, 1)])
        ]
        p = RUN["summarize_progress"](rows)
        self.assertEqual((p["sampled_frames"], p["sampled_drops"]), (37, 4))
        self.assertEqual(list(p["sessions"]), [1, 2])

    def test_no_real_target_or_path_traversal(self):
        for name in ["local", "peer", "verify-../other", "verify-win-abcd", "verify-my-project"]:
            with self.assertRaises(RuntimeError):
                RUN["instance"](name)
        for path in [
            "../Cargo.toml",
            "/tmp/Cargo.toml",
            "crates/../x.rs",
            "relay-secret.json",
            "crates/private/identity.json",
            r"crates/a\b.rs",
        ]:
            self.assertFalse(supported(path))

    def test_install_refuses_unowned_changes(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d).resolve()
            src = root / "source"
            dest = root / "unbezel-verify-test"
            src.mkdir()
            for name in [
                "scripts/cross-machine-test.py",
                "scripts/verify_deploy.py",
                ".claude/skills/verify-unbezel/scripts/instance.py",
                "crates/demo/src/lib.rs",
            ]:
                file = src / name
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_text("base")

            def git(*argv):
                subprocess.run(["git", *argv], cwd=src, check=True, capture_output=True)

            git("init")
            git("add", ".")
            git(
                "-c", "user.email=test@example.invalid", "-c", "user.name=verify", "commit", "-m", "fixture"
            )
            git("clone", "--local", ".", str(dest))
            file = "crates/demo/src/lib.rs"
            archive = root / "deploy.zip"
            for contents in ["one", "two"]:
                (src / file).write_text(contents)
                self.assertEqual(package(src, archive)[1], 1)
                install(dest, archive)
                self.assertEqual((dest / file).read_text(), contents)
            native = "crates/demo/src/bridge.m"
            (src / native).write_text("new native source")
            private = "crates/demo/src/local.rs"
            (src / ".gitignore").write_text("local.rs\n")
            (src / private).write_text("ignored")
            self.assertEqual(package(src, archive)[1], 2)
            install(dest, archive)
            self.assertEqual((dest / native).read_text(), "new native source")
            self.assertFalse((dest / private).exists())
            (dest / file).write_text("someone else's changes")
            with self.assertRaises(ValueError):
                install(dest, archive)
            self.assertEqual((dest / file).read_text(), "someone else's changes")


if __name__ == "__main__":
    unittest.main()
