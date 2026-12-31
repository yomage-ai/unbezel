"""Exercise the release dependencies and propagate a failing formal check."""
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import yaml

ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = ROOT / ".github" / "workflows"
sys.path.insert(0, str(ROOT / "scripts"))
import release_gate


def workflow(name):
    with (WORKFLOWS / name).open(encoding="utf-8") as file:
        # Keep the GitHub Actions "on" key as text.
        return yaml.load(file, Loader=yaml.BaseLoader)


class Gates(unittest.TestCase):
    def test_pr_and_reusable_workflow_run_the_verifier(self):
        checks = workflow("usp.yml")
        ci = workflow("ci.yml")
        for trigger in ("pull_request", "push"):
            self.assertIn(trigger, ci["on"])
            self.assertNotIn(trigger, checks["on"])
        self.assertIn("main", ci["on"]["push"]["branches"])
        self.assertIn("workflow_call", checks["on"])
        self.assertEqual(ci["jobs"]["verify-usp"], {"uses": "./.github/workflows/usp.yml"})
        self.assertEqual({name.split(" / ")[0] for name in release_gate.REQUIRED}, set(ci["jobs"]))
        job = checks["jobs"]["formal"]
        base = job["env"]["USP_COVERAGE_BASE"]
        self.assertIn("github.event.pull_request.base.sha", base)
        self.assertIn("github.event.before", base)
        checkout = next(s for s in job["steps"] if s.get("uses", "").startswith("actions/checkout@"))
        self.assertEqual(checkout["with"]["fetch-depth"], "0")
        self.assertNotIn("if", job)
        self.assertNotIn("continue-on-error", job)
        calls = [step for step in job["steps"] if step.get("run") == "python3 scripts/verify-usp.py"]
        self.assertEqual(len(calls), 1)
        self.assertNotIn("if", calls[0])
        self.assertNotIn("continue-on-error", calls[0])

    def test_all_release_paths_including_testflight_need_formal(self):
        jobs = workflow("release.yml")["jobs"]
        ready = jobs["release-ready"]
        self.assertNotIn("if", ready)
        self.assertEqual(ready["permissions"]["actions"], "read")
        commands = {s.get("run"): s.get("if") for s in ready["steps"]}
        self.assertEqual(commands["python3 scripts/release_gate.py"], "!inputs.testflight_only")
        self.assertEqual(commands["python3 scripts/release_gate.py --testflight"], "inputs.testflight_only")
        for name in ("checks-windows", "build-macos", "build-windows", "build-android", "publish"):
            with self.subTest(job=name):
                needs = jobs[name]["needs"]
                self.assertIn("release-ready", needs if isinstance(needs, list) else [needs])
                self.assertNotIn("always()", jobs[name].get("if", ""))
        self.assertIn("python3 scripts/release_gate.py", [s.get("run") for s in jobs["publish"]["steps"]])
        self.assertEqual(jobs["publish"]["permissions"]["actions"], "read")
        for name in ("checks-windows", "build-macos"):
            steps = [s.get("run", "") for s in jobs[name]["steps"]]
            self.assertIn("cargo clippy --locked --workspace --all-targets -- -D warnings", steps)
            self.assertIn("cargo test --locked --workspace", steps)
            self.assertIn(name, jobs["publish"]["needs"])

    def test_only_latest_successful_main_ci_with_all_jobs_counts(self):
        repo, sha = "owner/repo", "abc"
        run = dict(head_sha=sha, head_branch="main", event="push", run_number=1, id=123,
                   head_repository={"full_name": repo}, html_url="test-ci", conclusion="success")
        jobs = [dict(name=name, head_sha=sha, conclusion="success") for name in release_gate.REQUIRED]

        def passes(runs, results=jobs):
            with patch.object(release_gate, "api", side_effect=[{"workflow_runs": runs}, {"jobs": results}]):
                return release_gate.green_ci(repo, sha)

        self.assertTrue(passes([run]))
        self.assertFalse(passes([]))
        for change in (dict(head_sha="old"), dict(head_branch="feature"), dict(event="pull_request"),
                       dict(head_repository={"full_name": "other/repo"})):
            self.assertFalse(passes([{**run, **change}]))
        for result in ("failure", "cancelled", None):
            self.assertFalse(passes([{**run, "run_number": 2, "conclusion": result, "status": "queued"}, run]))
        for bad in (dict(head_sha="other"), dict(conclusion="skipped"), dict(conclusion="failure")):
            self.assertFalse(passes([run], [{**jobs[0], **bad}, *jobs[1:]]))
        self.assertFalse(passes([run], [j for j in jobs if j["name"] != "verify-usp / formal"]))

    def test_tag_must_match_workspace_and_remote_commit(self):
        manifest = '[workspace.package]\nversion = "0.3.4"'
        tag = "refs/tags/v0.3.4"
        with patch.object(release_gate, "output", side_effect=[manifest, f"obj {tag}\nabc {tag}^{{}}"]):
            release_gate.check_tag("v0.3.4", "abc")
        for value, remote, creating in [("v0.3.5", "", False), ("v0.3.4", "", False),
                                        ("v0.3.4", f"old {tag}", False), ("v0.3.4", f"abc {tag}", True)]:
            with patch.object(release_gate, "output", side_effect=[manifest, remote]), self.assertRaises(SystemExit):
                release_gate.check_tag(value, "abc", creating)

    def test_no_tag_push_without_green_ci_and_testflight_requires_formal(self):
        with patch.dict(os.environ, {"GITHUB_REPOSITORY": "owner/repo", "GITHUB_SHA": "abc"}), \
                patch.object(release_gate, "output", return_value="abc"), \
                patch.object(release_gate, "check_tag"), \
                patch.object(release_gate, "green_ci", return_value=False) as green, \
                patch.object(release_gate.subprocess, "run") as execute:
            with patch.object(sys, "argv", ["gate", "--push-tag", "v0.3.4"]), self.assertRaises(SystemExit):
                release_gate.main()
            execute.assert_not_called()
            with patch.object(sys, "argv", ["gate", "--testflight"]):
                release_gate.main()
                execute.assert_called_once_with(["python3", "scripts/verify-usp.py"], check=True)
                execute.reset_mock()
                green.return_value = True
                release_gate.main()
                execute.assert_not_called()
            with patch.object(sys, "argv", ["gate", "--push-tag", "v0.3.4"]):
                release_gate.main()
                execute.assert_called_once_with(["git", "push", "origin", "abc:refs/tags/v0.3.4"], check=True)

    def test_audit_and_nightly_arguments(self):
        steps = workflow("ci.yml")["jobs"]["audit"]["steps"]
        audit = next(step for step in steps if "cargo-deny-action" in step.get("uses", ""))
        self.assertEqual(audit["with"]["arguments"], "--all-features")
        self.assertEqual(audit["with"]["command"], "check")
        self.assertEqual(audit["with"]["command-arguments"], "advisories licenses bans sources")
        for name, job in workflow("nightly.yml")["jobs"].items():
            if name.startswith("sanitizers-"):
                for step in job["steps"]:
                    for command in step.get("run", "").replace("\\\n", " ").splitlines():
                        self.assertLessEqual(command.split().count("--lib"), 1, command)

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
