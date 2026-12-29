"""Exercise the release dependencies and propagate a failing formal check."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

import yaml

ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = ROOT / ".github" / "workflows"


def workflow(name):
    with (WORKFLOWS / name).open(encoding="utf-8") as file:
        # Keep the GitHub Actions "on" key as text.
        return yaml.load(file, Loader=yaml.BaseLoader)


class Gates(unittest.TestCase):
    def test_pr_and_reusable_workflow_run_the_verifier(self):
        checks = workflow("usp.yml")
        for trigger in ("pull_request", "workflow_call", "push"):
            self.assertIn(trigger, checks["on"])
        job = checks["jobs"]["formal"]
        self.assertNotIn("if", job)
        self.assertNotIn("continue-on-error", job)
        calls = [step for step in job["steps"] if step.get("run") == "python3 scripts/verify-usp.py"]
        self.assertEqual(len(calls), 1)
        self.assertNotIn("if", calls[0])
        self.assertNotIn("continue-on-error", calls[0])

    def test_all_release_paths_including_testflight_need_formal(self):
        jobs = workflow("release.yml")["jobs"]
        formal = jobs.get("verify-usp", {})
        self.assertEqual(formal.get("uses"), "./.github/workflows/usp.yml")
        self.assertNotIn("if", formal)
        for name in ("build-macos", "build-windows", "build-android", "publish"):
            with self.subTest(job=name):
                needs = jobs[name].get("needs", [])
                self.assertIn("verify-usp", needs if isinstance(needs, list) else [needs])
                self.assertNotIn("always()", jobs[name].get("if", ""))

    def exercise_local_gate(self, shell, script):
        # No real build in this test. A formal failure must propagate, and
        # the performance gate must not run after it.
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "commands"
            for name, code in (("cargo", 0), ("python3", 37), ("python", 37)):
                exe = Path(tmp) / name
                exe.write_text(f'#!/bin/sh\necho "$*" >> "$USP_GATE_LOG"\nexit {code}\n')
                exe.chmod(0o755)
            result = subprocess.run(
                [*shell, str(ROOT / "scripts" / script)], cwd=ROOT, capture_output=True, text=True,
                env={**os.environ, "PATH": tmp + os.pathsep + os.environ["PATH"],
                     "USP_GATE_LOG": str(log)}, timeout=30,
            )
            self.assertEqual(result.returncode, 37, result.stdout + result.stderr)
            commands = log.read_text()
            self.assertIn("verify-usp.py", commands)
            self.assertNotIn("perf-gate", commands)

    def test_shell_failure_propagates(self):
        self.exercise_local_gate(["bash"], "gate.sh")

    @unittest.skipUnless(shutil.which("pwsh"), "PowerShell required for gate.ps1")
    def test_powershell_failure_propagates(self):
        self.exercise_local_gate(["pwsh", "-NoProfile", "-File"], "gate.ps1")


if __name__ == "__main__":
    unittest.main()
