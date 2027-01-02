"""Exercise the release dependencies and propagate a failing formal check."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import call, patch

import yaml

ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = ROOT / ".github" / "workflows"
sys.path.insert(0, str(ROOT / "scripts"))
import auto_release
import ci_plan
import ci_base
import measure_perf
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
        self.assertEqual(ci["jobs"]["verify-usp"]["uses"], "./.github/workflows/usp.yml")
        for name in release_gate.REQUIRED:
            job = ci["jobs"][name.split(" / ")[0]]
            self.assertEqual(job["needs"], "changes")
            self.assertIn("needs.changes.outputs.reuse != 'true'", job["if"])
        self.assertIn("needs.changes.result != 'success'", ci["jobs"]["audit"]["if"])
        self.assertEqual({"changes"} | {name.split(" / ")[0] for name in release_gate.REQUIRED}, set(ci["jobs"]))
        mac_runner = ci["jobs"]["checks-macos"]["runs-on"]
        self.assertIn("github.event_name == 'push' && github.ref == 'refs/heads/main'", mac_runner)
        self.assertIn("'macos-15'", mac_runner)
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
        self.assertEqual(ready["permissions"]["pull-requests"], "read")
        commands = {s.get("run"): s.get("if") for s in ready["steps"]}
        self.assertEqual(commands["python3 scripts/release_gate.py"], "!inputs.testflight_only")
        self.assertEqual(commands["python3 scripts/release_gate.py --testflight"], "inputs.testflight_only")
        self.assertNotIn("checks-windows", jobs)
        for name in ("build-macos", "build-windows", "build-android", "publish"):
            with self.subTest(job=name):
                needs = jobs[name]["needs"]
                self.assertIn("release-ready", needs if isinstance(needs, list) else [needs])
                self.assertNotIn("always()", jobs[name].get("if", ""))
        self.assertIn("python3 scripts/release_gate.py", [s.get("run") for s in jobs["publish"]["steps"]])
        self.assertEqual(jobs["publish"]["permissions"]["actions"], "read")
        self.assertEqual(jobs["publish"]["permissions"]["pull-requests"], "read")
        for name in ("build-macos", "build-windows", "build-android"):
            self.assertIn(name, jobs["publish"]["needs"])

    def test_only_latest_successful_main_ci_with_all_jobs_counts(self):
        repo, sha = "owner/repo", "abc"
        run = dict(head_sha=sha, head_branch="main", event="push", run_number=1, id=123,
                   head_repository={"full_name": repo}, html_url="test-ci", conclusion="success")
        jobs = [dict(name=name, head_sha=sha, conclusion="success") for name in release_gate.REQUIRED]

        def passes(runs, results=jobs):
            with patch.object(release_gate, "api", side_effect=[{"workflow_runs": runs}, {"jobs": results}]), \
                    patch.object(release_gate, "green_pr_ci_for_identical_tree", return_value=False):
                return release_gate.green_ci(repo, sha)

        self.assertTrue(passes([run]))
        self.assertFalse(passes([]))
        for change in (dict(head_sha="old"), dict(head_branch="feature"), dict(event="pull_request"),
                       dict(head_repository={"full_name": "other/repo"})):
            self.assertFalse(passes([{**run, **change}]))
        for result in ("failure", "cancelled", None):
            with patch.object(release_gate, "api", side_effect=[
                {"workflow_runs": [{**run, "run_number": 2, "conclusion": result, "status": "queued"}, run]},
                {"jobs": [{**jobs[0], "conclusion": "failure"}, *jobs[1:]]},
            ]), patch.object(release_gate, "green_pr_ci_for_identical_tree", return_value=False):
                self.assertFalse(release_gate.green_ci(repo, sha))
        for bad in (dict(head_sha="other"), dict(conclusion="skipped"), dict(conclusion="failure")):
            self.assertFalse(passes([run], [{**jobs[0], **bad}, *jobs[1:]]))
        self.assertFalse(passes([run], [j for j in jobs if j["name"] != "verify-usp / formal"]))

    def test_identical_tree_pr_ci_reuse_and_guards(self):
        repo, sha, pr_head, tree = "owner/repo", "main_sha", "pr_sha", "tree_123"
        pr = dict(
            number=15,
            merged_at="2027-01-01T15:12:35Z",
            merge_commit_sha=sha,
            base={"ref": "main", "repo": {"full_name": repo}},
            head={"sha": pr_head, "repo": {"full_name": repo}},
        )
        pr_run = dict(head_sha=pr_head, event="pull_request", run_number=1, id=456,
                      head_repository={"full_name": repo}, html_url="pr-ci", conclusion="success")
        pr_jobs = [dict(name=name, head_sha=pr_head, conclusion="success", steps=[])
                   for name in release_gate.REQUIRED]
        pr_jobs.append(dict(name="changes", head_sha=pr_head, conclusion="success",
                            steps=[dict(name="Verified PR #15 checkout tree", conclusion="success")]))
        queued_main = dict(head_sha=sha, head_branch="main", event="push", run_number=2, id=789,
                           head_repository={"full_name": repo}, html_url="main-ci",
                           status="queued", conclusion=None)

        # Queued main CI + identical-tree same-repo merged PR with 6/6 full CI passes.
        with patch.object(release_gate, "api", side_effect=[
            {"workflow_runs": [queued_main]}, [pr], {"tree": {"sha": tree}},
            {"tree": {"sha": tree}}, {"workflow_runs": [pr_run]}, {"jobs": pr_jobs},
        ]):
            self.assertTrue(release_gate.green_ci(repo, sha))

        # Hosted runner capacity cancellation (overall failure, 0 failed jobs) can still reuse identical-tree PR CI.
        cancelled_main_jobs = [
            dict(name="checks-macos", head_sha=sha, conclusion="cancelled"),
            *[dict(name=n, head_sha=sha, conclusion="success") for n in release_gate.REQUIRED if n != "checks-macos"],
        ]
        with patch.object(release_gate, "api", side_effect=[
            {"workflow_runs": [{**queued_main, "status": "completed", "conclusion": "failure"}]},
            {"jobs": cancelled_main_jobs}, [pr], {"tree": {"sha": tree}},
            {"tree": {"sha": tree}}, {"workflow_runs": [pr_run]}, {"jobs": pr_jobs},
        ]):
            self.assertTrue(release_gate.green_ci(repo, sha))

        # A real job failure on main CI is NEVER overridden by an earlier PR pass.
        failed_main_jobs = [dict(name="checks-windows", head_sha=sha, conclusion="failure")]
        with patch.object(release_gate, "api", side_effect=[
            {"workflow_runs": [{**queued_main, "status": "completed", "conclusion": "failure"}]},
            {"jobs": failed_main_jobs},
        ]):
            self.assertFalse(release_gate.green_ci(repo, sha))

        # Different Git tree SHA (e.g. another commit landed before squash merge) must be rejected.
        with patch.object(release_gate, "api", side_effect=[
            {"workflow_runs": []}, [pr], {"tree": {"sha": tree}}, {"tree": {"sha": "other_tree"}},
        ]):
            self.assertFalse(release_gate.green_ci(repo, sha))

        # Fork PRs must never satisfy release CI reuse.
        fork_pr = {**pr, "head": {"sha": pr_head, "repo": {"full_name": "fork/repo"}}}
        with patch.object(release_gate, "api", side_effect=[{"workflow_runs": []}, [fork_pr]]):
            self.assertFalse(release_gate.green_ci(repo, sha))

        # Docs-only fast-pathed PR CI must never satisfy release CI reuse.
        docs_jobs = [
            {**pr_jobs[0], "steps": [{"name": "Skip platform checks (docs/metadata-only PR)", "conclusion": "success"}]},
            *pr_jobs[1:],
        ]
        with patch.object(release_gate, "api", side_effect=[
            {"workflow_runs": []}, [pr], {"tree": {"sha": tree}},
            {"tree": {"sha": tree}}, {"workflow_runs": [pr_run]}, {"jobs": docs_jobs},
        ]):
            self.assertFalse(release_gate.green_ci(repo, sha))

    def test_main_reuse_revalidates_the_original_run(self):
        run = dict(id=1, conclusion="success", event="push", html_url="main-ci")
        jobs = [dict(name="changes", head_sha="main", conclusion="success",
                     steps=[dict(name="Reuse identical-tree PR CI", conclusion="success")])]
        for verified in (True, False):
            with patch.object(release_gate, "api", return_value={"jobs": jobs}), \
                    patch.object(release_gate, "green_pr_ci_for_identical_tree", return_value=verified) as reuse:
                self.assertEqual(release_gate.run_passed_all_jobs("org/project", run, "main"), verified)
                reuse.assert_called_once_with("org/project", "main")
        with patch.object(ci_plan, "green_pr_ci_for_identical_tree",
                          side_effect=subprocess.CalledProcessError(1, "gh")):
            self.assertFalse(ci_plan.reuse_main("org/project", "main"))

    def test_pr_checkout_must_match_the_same_pr_and_be_full(self):
        run = dict(id=1, conclusion="success", event="pull_request", html_url="pr-ci")
        jobs = [dict(name=name, head_sha="pr", conclusion="success") for name in release_gate.REQUIRED]
        with patch.object(release_gate, "api", return_value={"jobs": jobs}):
            self.assertFalse(release_gate.run_passed_all_jobs("org/project", run, "pr", 23))
            jobs.append(dict(name="changes", head_sha="pr", conclusion="success",
                             steps=[dict(name="Verified PR #22 checkout tree", conclusion="success")]))
            self.assertFalse(release_gate.run_passed_all_jobs("org/project", run, "pr", 23))
            self.assertTrue(release_gate.run_passed_all_jobs("org/project", run, "pr", 22))
            jobs[0]["conclusion"] = "skipped"
            self.assertFalse(release_gate.run_passed_all_jobs("org/project", run, "pr", 22))

    def test_release_request_is_opt_in_and_requires_a_bump(self):
        with patch.object(ci_plan, "output", return_value=""):
            self.assertIsNone(ci_plan.release_request("prev", "new"))
        for previous, current, text, valid in [
            ("0.3.9", "0.3.10", "fix", True), ("0.3.10", "0.3.10", "fix", False),
            ("0.3.11", "0.3.10", "fix", False), ("0.3.9", "0.3.10", "", False),
            ("0.3.9", "0.3.11", "fix", False),
        ]:
            with patch.object(ci_plan, "output", side_effect=["release-notes/v0.3.10.md", text]), \
                    patch.object(ci_plan, "workspace_version", side_effect=[current, previous]):
                if valid:
                    self.assertEqual(ci_plan.release_request("prev", "new"), "v0.3.10")
                else:
                    with self.assertRaises(SystemExit):
                        ci_plan.release_request("prev", "new")

    def test_auto_release_only_dispatches_a_new_gated_tag(self):
        tag = "v0.3.10"
        with patch.dict(os.environ, {"GITHUB_REPOSITORY": "org/project", "GITHUB_SHA": "main",
                                     "GITHUB_REF": "refs/heads/main"}), \
                patch.object(auto_release, "api", return_value={"object": {"sha": "main"}}) as ref, \
                patch.object(auto_release, "workspace_version", return_value="0.3.10"), \
                patch.object(auto_release, "output", side_effect=["main", "", "main", "existing", "main", "", "main"]), \
                patch.object(auto_release, "check_tag") as verify, \
                patch.object(Path, "read_text", return_value="notes"), \
                patch.object(subprocess, "run") as run:
            auto_release.main()
            self.assertEqual(run.call_args_list, [
                call([sys.executable, "scripts/release_gate.py", "--push-tag", tag], check=True),
                call(["gh", "workflow", "run", "release.yml", "--ref", tag, "-f", f"tag={tag}"], check=True),
            ])
            verify.assert_called_once_with(tag, "main")
            run.reset_mock()
            auto_release.main()
            run.assert_not_called()
            run.side_effect = subprocess.CalledProcessError(1, "gate")
            with self.assertRaises(subprocess.CalledProcessError):
                auto_release.main()
            self.assertEqual(run.call_count, 1)
            ref.return_value = {"object": {"sha": "newer"}}
            with self.assertRaises(SystemExit):
                auto_release.main()
            self.assertEqual(run.call_count, 1)

    def test_auto_release_and_windows_cache_boundaries(self):
        auto = workflow("auto-release.yml")
        self.assertEqual(auto["on"]["workflow_run"]["branches"], ["main"])
        self.assertEqual(auto["on"]["workflow_run"]["workflows"], ["CI"])
        job = auto["jobs"]["intent"]
        for guard in ("event == 'push'", "conclusion == 'success'", "head_sha == github.sha",
                      "head_repository.full_name == github.repository"):
            self.assertIn(guard, job["if"])
        self.assertIn("Request automatic release", job["steps"][0]["run"])
        self.assertEqual(job["permissions"], {"actions": "read"})
        tag = auto["jobs"]["tag"]
        self.assertEqual(tag["needs"], "intent")
        self.assertEqual(tag["if"], "needs.intent.outputs.count == '1'")
        self.assertEqual(tag["steps"][-1]["run"], "python3 scripts/auto_release.py")
        markers = {s.get("name") for s in workflow("ci.yml")["jobs"]["changes"]["steps"]}
        self.assertIn("Request automatic release", markers)
        self.assertIn("Reuse identical-tree PR CI", markers)
        self.assertIn("Verified PR #${{ github.event.pull_request.number }} checkout tree", markers)
        warm = workflow("windows-cache.yml")
        self.assertEqual(warm["on"]["push"]["branches"], ["main"])
        for build in (warm["jobs"]["warm"], workflow("release.yml")["jobs"]["build-windows"]):
            cache = next(s for s in build["steps"] if "rust-cache" in s.get("uses", ""))
            self.assertEqual(cache["with"]["shared-key"], "windows-release")
            self.assertTrue(any("cargo build --locked --release" in s.get("run", "") for s in build["steps"]))

    def test_release_manifest_requires_all_packages(self):
        steps = workflow("release.yml")["jobs"]["publish"]["steps"]
        program = next(s["run"] for s in steps if s.get("name", "").startswith("Generate SHA256SUMS"))
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "scripts").symlink_to(ROOT / "scripts", target_is_directory=True)
            (root / "release-notes").mkdir()
            notes = "- Fix clipboard\n- Update installer"
            (root / "release-notes/v1.2.3.md").write_text(notes)
            artifacts = root / "release-artifacts"
            artifacts.mkdir()
            packages = [artifacts / ("Unbezel-1.2.3-" + suffix) for suffix in (
                "darwin-aarch64.dmg", "darwin-x86_64.dmg", "darwin-aarch64.tar.gz",
                "darwin-x86_64.tar.gz", "windows-x86_64.zip", "windows-x86_64-setup.exe", "android.apk")]
            for package in packages:
                package.write_bytes(b"package")

            def generate():
                return subprocess.run(["bash", "-eo", "pipefail", "-c", program], cwd=root,
                                      env=dict(PATH=os.environ["PATH"], RELEASE_TAG="v1.2.3",
                                               GITHUB_REPOSITORY="org/project"), capture_output=True, text=True)

            for package in packages:
                package.unlink()
                result = generate()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(package.name, result.stdout)
                package.write_bytes(b"package")
            result = generate()
            self.assertEqual(result.returncode, 0, result.stderr)
            manifest = json.loads((artifacts / "latest.json").read_text())
            self.assertEqual(manifest["notes"], notes)
            self.assertEqual(set(manifest["platforms"]),
                             {"darwin-aarch64", "darwin-x86_64", "windows-x86_64", "android-universal"})
            self.assertEqual(len((artifacts / "SHA256SUMS.txt").read_text().splitlines()), 7)

    def test_checkout_tree_and_version_intent_with_real_git(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            def git(*args):
                return subprocess.check_output(["git", "-c", "user.name=CI", "-c", "user.email=ci@example.org",
                                                "-c", "commit.gpgsign=false", *args], cwd=root, text=True).strip()

            def commit():
                git("add", "Cargo.toml", "release-notes")
                git("commit", "-qm", "fixture")
                return git("rev-parse", "HEAD")

            def plan(event_name, event):
                (root / "event.json").write_text(json.dumps(event))
                env = dict(os.environ, GITHUB_EVENT_PATH="event.json", GITHUB_SHA=git("rev-parse", "HEAD"),
                           GITHUB_OUTPUT="outputs", GITHUB_EVENT_NAME=event_name, GITHUB_STEP_SUMMARY="summary")
                (root / "outputs").write_text("")
                subprocess.run([sys.executable, str(ROOT / "scripts/ci_plan.py")], cwd=root, env=env, check=True)
                return dict(line.split("=", 1) for line in (root / "outputs").read_text().splitlines())

            git("init", "-q")
            (root / "release-notes").mkdir()
            manifest = root / "Cargo.toml"
            manifest.write_text('[workspace.package]\nversion = "1.0.0"\n')
            base = commit()
            manifest.write_text('[workspace.package]\nversion = "1.0.1"\n')
            (root / "release-notes/v1.0.1.md").write_text("Release notes")
            head = commit()
            event = {"pull_request": {"base": {"ref": "main", "sha": base}, "head": {"sha": head}}}
            self.assertEqual(plan("pull_request", event), {"same": "true", "reuse": "false", "tag": "v1.0.1"})
            manifest.write_text(manifest.read_text() + "# another merge\n")
            commit()
            self.assertEqual(plan("pull_request", event)["same"], "false")
            self.assertEqual(plan("workflow_dispatch", {}), {"same": "false", "reuse": "false", "tag": ""})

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
                patch.object(release_gate, "require_nightly") as nightly, \
                patch.object(release_gate, "check_release_format") as fmt, \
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
                nightly.assert_not_called()
            with patch.object(sys, "argv", ["gate", "--push-tag", "v0.3.4"]):
                release_gate.main()
                execute.assert_called_once_with(["git", "push", "origin", "abc:refs/tags/v0.3.4"], check=True)
                fmt.assert_called_once_with("owner/repo", "v0.3.4", "abc")
                execute.reset_mock()
                nightly.side_effect = SystemExit("critical failure")
                with self.assertRaises(SystemExit):
                    release_gate.main()
                execute.assert_not_called()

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

    def test_nightly_requires_all_critical_jobs_from_the_same_main_run(self):
        run = dict(id=1, event="schedule", head_repository={"full_name": "owner/repo"},
                   head_sha="abc", conclusion="failure", html_url="nightly")
        jobs = [dict(name=n, head_sha="abc", conclusion="success")
                for n in sorted(release_gate.CRITICAL_NIGHTLY)]
        def check(results):
            with patch.object(release_gate, "api", side_effect=[{"workflow_runs": [run]},
                                                               {"jobs": results}]):
                release_gate.require_nightly("owner/repo")
        check(jobs)
        for bad in ("failure", "skipped", "cancelled", None):
            with self.assertRaises(SystemExit):
                check([{**jobs[0], "conclusion": bad}, *jobs[1:]])
        with self.assertRaises(SystemExit):
            check(jobs[1:])
        with self.assertRaises(SystemExit):
            check([{**jobs[0], "head_sha": "other"}, *jobs[1:]])

    def test_cancelled_nightly_does_not_hide_an_earlier_failure(self):
        failed = dict(id=1, event="schedule", head_repository={"full_name": "owner/repo"},
                      head_sha="abc", conclusion="failure", html_url="blocked-nightly")
        cancelled = dict(failed, id=2, conclusion="cancelled", html_url="cancelled-nightly")
        responses = [{"workflow_runs": [cancelled, failed]}, {"jobs": []},
                     {"jobs": [dict(name="fuzz-nightly", head_sha="abc", conclusion="failure")]}]
        with patch.object(release_gate, "api", side_effect=responses), \
                self.assertRaisesRegex(SystemExit, "blocked-nightly"):
            release_gate.require_nightly("owner/repo")

    def test_ci_format_base_skips_reruns_and_non_main_history(self):
        runs = [dict(head_sha=sha, event=event, head_repository={"full_name": "owner/repo"})
                for sha, event in [("head", "push"), ("pr", "pull_request"),
                                   ("unrelated", "push"), ("base", "workflow_dispatch")]]
        with patch.object(ci_base, "api", return_value={"workflow_runs": runs}), \
                patch.object(ci_base.subprocess, "run", side_effect=[
                    subprocess.CompletedProcess([], 1), subprocess.CompletedProcess([], 0)]):
            self.assertEqual(ci_base.base("owner/repo", "head"), "base")
        with patch.object(ci_base, "api", return_value={"workflow_runs": []}):
            self.assertEqual(ci_base.base("owner/repo", "head"), "--all")

    def test_release_format_uses_published_stable_version(self):
        releases = [dict(tag_name=tag, published_at=date, draft=False, prerelease=pre)
                    for tag, date, pre in [("v0.3.6", "3", False), ("v0.3.5", "2", True),
                                           ("v0.3.4", "1", False)]]
        with patch.object(release_gate, "api", return_value=releases), \
                patch.object(release_gate, "output", return_value="base") as output, \
                patch.object(subprocess, "run", return_value=subprocess.CompletedProcess([], 0)) as run:
            release_gate.check_release_format("owner/repo", "v0.3.6", "head")
            output.assert_called_once_with("git", "merge-base", "head", "refs/tags/v0.3.4")
            run.assert_called_with([sys.executable, "scripts/fmt_check.py", "base"], check=True)

    def test_release_order_and_performance_exclusion(self):
        jobs = workflow("release.yml")["jobs"]
        nightly = workflow("nightly.yml")["jobs"]["perf-baseline-and-soak"]
        mac = jobs["build-macos"]
        self.assertEqual(mac["concurrency"], nightly["concurrency"])
        self.assertEqual(mac["concurrency"]["cancel-in-progress"], "false")
        for job in (mac, nightly):
            self.assertTrue(any("measure_perf.py" in s.get("run", "") for s in job["steps"]))
        self.assertIn("publish", jobs["testflight"]["needs"])
        self.assertIn("needs.publish.result == 'success'", jobs["testflight"]["if"])
        self.assertEqual([name for name, job in jobs.items() if any(
            "--upload-testflight" in s.get("run", "") for s in job["steps"])], ["testflight"])
        self.assertTrue(set(("release-ready", "build-windows", "build-android", "build-macos"))
                        <= set(jobs["publish"]["needs"]))

    def test_performance_rechecks_only_known_timing_outliers(self):
        metric = "usp.udp_encrypted_rtt_p99_us"
        video = "usp.e2e_hw_videotoolbox_p50_ms"
        for name, invalid in [(metric, 0), (metric, 999_999), (metric, 2**64 - 1), (video, 999.0)]:
            self.assertFalse(measure_perf.retryable(
                dict(checks=[dict(name=name, status="Fail", measured=invalid)]), {name}))

        def measure(directory, attempt):
            failure = failures[attempt - 1]
            (directory / f"attempt-{attempt}.json").write_text(str(attempt))
            return dict(budget={}, checks=[dict(name=metric, measured=600 if failure else 100, status="Fail" if failure else "PassTarget")]), failure
        for failures, passes in [([set()], True), ([{metric}, set(), set()], True),
                                 ([{metric}, set(), {metric}], False),
                                 ([{"zero_alloc"}], False)]:
            with tempfile.TemporaryDirectory() as tmp, patch.object(measure_perf, "measure", measure), \
                    patch.object(measure_perf.time, "sleep"), patch.object(subprocess, "run"):
                if passes:
                    measure_perf.run(Path(tmp))
                    self.assertEqual((Path(tmp) / "current.json").read_text(), str(len(failures)))
                else:
                    with self.assertRaises(SystemExit):
                        measure_perf.run(Path(tmp))
                    self.assertFalse((Path(tmp) / "current.json").exists())

    def test_recheck_cannot_drop_a_metric_or_change_its_budget(self):
        metric = "usp.e2e_hw_videotoolbox_p50_ms"
        first = dict(budget={"limit": 10}, checks=[dict(name=metric, measured=10.1, status="Fail")])
        for budget, status in [(10, "SkippedUnavailable"), (12, "PassTarget")]:
            second = dict(budget={"limit": budget}, checks=[dict(name=metric, status=status)])
            with tempfile.TemporaryDirectory() as tmp, patch.object(subprocess, "run"), \
                    patch.object(measure_perf.time, "sleep"), \
                    patch.object(measure_perf, "measure", side_effect=[(first, {metric}), (second, set())]), \
                    self.assertRaisesRegex(SystemExit, "Repeat run failed"):
                measure_perf.run(Path(tmp))

    def test_prepare_allows_post_build_load_decay_but_rejects_sustained_overload(self):
        decaying = [dict(load=v, cpus=8, free_gib=32.0, thermal="nominal")
                    for v in (49.3, 36.1, 27.0, 19.9, 14.5, 10.6, 7.8)]
        with tempfile.TemporaryDirectory() as tmp, \
                patch.object(measure_perf, "environment", side_effect=decaying), \
                patch.object(measure_perf.time, "sleep") as sleep:
            measure_perf.prepare(Path(tmp), 1)
            self.assertEqual(sleep.call_count, len(decaying) - 1)

        stalled = [dict(load=v, cpus=8, free_gib=32.0, thermal="nominal")
                   for v in (12.0, 12.1, 12.5, 12.4)]
        with tempfile.TemporaryDirectory() as tmp, \
                patch.object(measure_perf, "environment", side_effect=stalled), \
                patch.object(measure_perf.time, "sleep") as sleep, \
                self.assertRaisesRegex(SystemExit, "overloaded or thermally constrained"):
            measure_perf.prepare(Path(tmp), 1)
            self.assertEqual(sleep.call_count, 3)

        overheated = [dict(load=2.0, cpus=8, free_gib=32.0, thermal="serious")] * 4
        with tempfile.TemporaryDirectory() as tmp, \
                patch.object(measure_perf, "environment", side_effect=overheated), \
                patch.object(measure_perf.time, "sleep"), \
                self.assertRaisesRegex(SystemExit, "overloaded or thermally constrained"):
            measure_perf.prepare(Path(tmp), 1)

    def test_tsan_suppression_never_hides_unbezel_crates(self):
        supp = (ROOT / "scripts" / "tsan-linux-tokio-epoll.supp").read_text(encoding="utf-8")
        rules = [line.strip() for line in supp.splitlines()
                 if line.strip() and not line.lstrip().startswith("#")]
        self.assertTrue(rules, "TSan suppression file must stay explicit")
        for rule in rules:
            self.assertTrue(rule.startswith("race:tokio::runtime::io::"), rule)
            self.assertNotIn("unbezel", rule.lower())

    def exercise_local_gate(self, shell, script, fail_format=False):
        # No real build in this test. A formal failure must propagate, and
        # the performance gate must not run after it.
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "commands"
            for name, code in (("cargo", 0), ("python3", 37), ("python", 37)):
                exe = Path(tmp) / name
                fmt_exit = 37 if fail_format else 0
                exe.write_text(f'#!/bin/sh\necho "$*" >> "$USP_GATE_LOG"\n'
                               f'case "$*" in *fmt_check.py*) exit {fmt_exit};; esac\nexit {code}\n')
                exe.chmod(0o755)
            result = subprocess.run(
                [*shell, str(ROOT / "scripts" / script)], cwd=ROOT, capture_output=True, text=True,
                env={**os.environ, "PATH": tmp + os.pathsep + os.environ["PATH"],
                     "USP_GATE_LOG": str(log)}, timeout=30,
            )
            self.assertEqual(result.returncode, 37, result.stdout + result.stderr)
            commands = log.read_text()
            self.assertIn("fmt_check.py", commands)
            self.assertEqual("verify-usp.py" in commands, not fail_format)
            self.assertNotIn("perf-gate", commands)

    def test_shell_failure_propagates(self):
        self.exercise_local_gate(["bash"], "gate.sh")
        self.exercise_local_gate(["bash"], "gate.sh", fail_format=True)

    @unittest.skipUnless(shutil.which("pwsh"), "PowerShell required for gate.ps1")
    def test_powershell_failure_propagates(self):
        self.exercise_local_gate(["pwsh", "-NoProfile", "-File"], "gate.ps1")
        self.exercise_local_gate(["pwsh", "-NoProfile", "-File"], "gate.ps1", fail_format=True)

    def test_verify_usp_tlc_cache_invalidates_on_tamper_or_missing_files(self):
        import importlib.util
        spec = importlib.util.spec_from_file_location("verify_usp", ROOT / "scripts" / "verify-usp.py")
        vusp = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(vusp)
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            # Rebind OUT and phase dirs so expected_tlc_artifacts() maps directly into tmp.
            phase_patches = {
                "OUT": out,
                **{f"PHASE{i}": out / f"phase{i}" for i in range(2, 13)},
            }
            new_dirs = {
                model: out / path.relative_to(vusp.OUT)
                for model, path in vusp.MODEL_DIRS.items()
            }
            with patch.multiple(vusp, **phase_patches, MODEL_DIRS=new_dirs):
                exp_tables, exp_ext, exp_logs = vusp.expected_tlc_artifacts()
                self.assertEqual(len(exp_tables), len(vusp.MODELS))
                self.assertEqual(len(exp_ext), len(vusp.EXTENDED_MODES))
                self.assertEqual(
                    len(exp_logs),
                    len(vusp.MODELS)
                    + sum(len(v[1]) for v in vusp.MODELS.values())
                    + len(vusp.EXTENDED_MODES),
                )
                tables = {}
                for model, rel in exp_tables.items():
                    p = out / rel
                    p.parent.mkdir(parents=True, exist_ok=True)
                    p.write_text("1,0\n", encoding="utf-8")
                    tables[model] = (p, 1)
                extended = {}
                for model, rel in exp_ext.items():
                    p = out / rel
                    p.parent.mkdir(parents=True, exist_ok=True)
                    p.write_text("1,0\n", encoding="utf-8")
                    extended[model] = (p, 1)
                logs = []
                for rel in sorted(exp_logs):
                    p = out / rel
                    p.parent.mkdir(parents=True, exist_ok=True)
                    p.write_text("ok\n", encoding="utf-8")
                    logs.append(p)

                vusp.save_tlc_cache("key-a", tables, extended, logs)
                self.assertIsNotNone(vusp.load_tlc_cache("key-a"))
                self.assertIsNone(vusp.load_tlc_cache("key-b"))

                # Dropping the entire logs field or any negative-control log must invalidate cache.
                cache_path = out / ".tlc-cache.json"
                raw = json.loads(cache_path.read_text(encoding="utf-8"))
                no_logs = dict(raw)
                del no_logs["logs"]
                cache_path.write_text(json.dumps(no_logs), encoding="utf-8")
                self.assertIsNone(vusp.load_tlc_cache("key-a"))

                one_missing = json.loads(json.dumps(raw))
                del one_missing["logs"]["orphan.log"]
                cache_path.write_text(json.dumps(one_missing), encoding="utf-8")
                self.assertIsNone(vusp.load_tlc_cache("key-a"))

                # Malformed or mismatched row counts (0, -1, bool, or wrong positive count) must be rejected.
                for bad_rows in (0, -1, True, 2):
                    bad = json.loads(json.dumps(raw))
                    bad["tables"]["Desktop"][1] = bad_rows
                    cache_path.write_text(json.dumps(bad), encoding="utf-8")
                    self.assertIsNone(vusp.load_tlc_cache("key-a"))

                # Restore valid manifest, then verify file tampering and deletion invalidate cache.
                cache_path.write_text(json.dumps(raw), encoding="utf-8")
                self.assertIsNotNone(vusp.load_tlc_cache("key-a"))
                (out / "transitions.txt").write_text("9,9\n", encoding="utf-8")
                self.assertIsNone(vusp.load_tlc_cache("key-a"))
                (out / "transitions.txt").write_text("1,0\n", encoding="utf-8")
                self.assertIsNotNone(vusp.load_tlc_cache("key-a"))
                (out / "orphan.log").unlink()
                self.assertIsNone(vusp.load_tlc_cache("key-a"))

    def test_parallel_workspace_runner_isolation_parsing_and_fail_fast(self):
        import run_workspace_tests
        for pkg, target in [
            ("unbezel-perf", "soak_micro"),
            ("unbezel-perf", "soak_runtime"),
            ("unbezel-perf", "deterministic_gates"),
            ("unbezel-stream", "e2e_pipeline"),
            ("unbezel-stream", "zero_alloc_hot_path"),
            ("unbezel-stream-transport", "udp_benchmarks"),
            ("unbezel-stream-transport", "unbezel_stream_transport"),
            ("unbezel-relay", "session"),
        ]:
            self.assertTrue(
                run_workspace_tests.is_exclusive({"package": pkg, "target": target}),
                f"expected {pkg}::{target} to run exclusively",
            )
        self.assertFalse(
            run_workspace_tests.is_exclusive({"package": "unbezel-app", "target": "unbezel-app"})
        )

        # Nextest config must enforce true global exclusivity for the same sensitive suites.
        nextest_cfg = (ROOT / ".config" / "nextest.toml").read_text(encoding="utf-8")
        self.assertIn('threads-required = "num-test-threads"', nextest_cfg)
        self.assertNotIn("[test-groups]", nextest_cfg)
        for token in (
            "binary(soak_micro)",
            "binary(soak_runtime)",
            "binary(deterministic_gates)",
            "binary(e2e_pipeline)",
            "binary(zero_alloc_hot_path)",
            "binary(udp_benchmarks)",
            "package(unbezel-stream-transport)",
            "package(unbezel-relay)",
        ):
            self.assertIn(token, nextest_cfg)

        # Empty or malformed Cargo JSON must fail closed, while Unicode line separators
        # inside a valid JSON string path must NOT split the record.
        with self.assertRaises(SystemExit):
            run_workspace_tests.parse_cargo_test_artifacts("")
        with self.assertRaises(SystemExit):
            run_workspace_tests.parse_cargo_test_artifacts("{not-valid-json\n")
        record = {
            "reason": "compiler-artifact",
            "profile": {"test": True},
            "executable": "/tmp/dir\u2028name/中文/bin",
            "manifest_path": str(ROOT / "crates" / "unbezel-core" / "Cargo.toml"),
            "target": {"name": "unbezel_core", "kind": ["lib"]},
        }
        parsed = run_workspace_tests.parse_cargo_test_artifacts(json.dumps(record, ensure_ascii=False) + "\n")
        self.assertEqual(len(parsed), 1)
        self.assertEqual(parsed[0]["exe"], "/tmp/dir\u2028name/中文/bin")

        # Fail-fast cancellation must preserve the original failure without raising CancelledError.
        bins = [
            {"package": "pkg-a", "target": "t1", "kind": "test", "exe": "a", "cwd": "."},
            {"package": "pkg-b", "target": "t2", "kind": "test", "exe": "b", "cwd": "."},
            {"package": "pkg-c", "target": "t3", "kind": "test", "exe": "c", "cwd": "."},
        ]
        def fake_runner(entry, _threads):
            rc = 1 if entry["package"] == "pkg-a" else 0
            return {**entry, "returncode": rc, "elapsed": 0.01, "passed": 1 - rc, "ignored": 0, "output": "boom"}
        with patch("builtins.print"):
            _passed, _ignored, failures = run_workspace_tests.execute_parallel_binaries(
                bins, jobs=1, per_bin_threads=2, runner=fake_runner
            )
        self.assertEqual([f["package"] for f in failures], ["pkg-a"])


if __name__ == "__main__":
    unittest.main()
