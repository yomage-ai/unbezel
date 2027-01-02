#!/usr/bin/env python3
"""Check the exact commit before creating a release tag or using a signing runner."""
import argparse
import json
import os
import re
import subprocess
import sys

REQUIRED = {"verify-usp / formal", "audit", "checks-linux", "checks-windows",
            "checks-macos", "checks-android"}


def output(*args):
    return subprocess.check_output(args, text=True).strip()


def api(path):
    return json.loads(output("gh", "api", path))


def step_passed(jobs, sha, step):
    return any(j["name"] == "changes" and j["head_sha"] == sha and j["conclusion"] == "success"
               and any(s["name"] == step and s["conclusion"] == "success" for s in j.get("steps", []))
               for j in jobs)


def run_passed_all_jobs(repo, run, expected_sha, pr_number=None):
    root = f"repos/{repo}/actions"
    print(f"Checking {run['html_url']} ({run['conclusion'] or run['status']})")
    if run["conclusion"] != "success":
        return False
    jobs = api(f"{root}/runs/{run['id']}/jobs?filter=latest&per_page=100")["jobs"]
    if pr_number is not None:
        if not step_passed(jobs, expected_sha, f"Verified PR #{pr_number} checkout tree"):
            print("Missing proof of the tested PR merge tree")
            return False
    elif run["event"] == "push" and step_passed(jobs, expected_sha, "Reuse identical-tree PR CI"):
        # A green lightweight run is never itself evidence of six passing jobs.
        return green_pr_ci_for_identical_tree(repo, expected_sha)
    if any(
        s.get("name") == "Skip platform checks (docs/metadata-only PR)"
        and s.get("conclusion") == "success"
        for j in jobs if j["name"] in REQUIRED for s in (j.get("steps") or [])
    ):
        print("CI run used docs-only fast path; full platform CI required for release")
        return False
    passed = {j["name"] for j in jobs if j["conclusion"] == "success" and j["head_sha"] == expected_sha}
    if missing := REQUIRED - passed:
        print("Missing passing jobs:", ", ".join(sorted(missing)))
        return False
    return True


def commit_tree_sha(repo, sha):
    return api(f"repos/{repo}/git/commits/{sha}")["tree"]["sha"]


def green_pr_ci_for_identical_tree(repo, sha):
    """Accept a same-repo merged PR's green CI if its Git tree is bit-for-bit identical to `sha`."""
    pulls = api(f"repos/{repo}/commits/{sha}/pulls")
    if not isinstance(pulls, list):
        return False
    target_tree = None
    root = f"repos/{repo}/actions"
    for pr in pulls:
        if (not pr.get("merged_at")
                or pr.get("merge_commit_sha") != sha
                or (pr.get("base") or {}).get("ref") != "main"
                or ((pr.get("base") or {}).get("repo") or {}).get("full_name") != repo
                or ((pr.get("head") or {}).get("repo") or {}).get("full_name") != repo):
            continue
        pr_head = (pr.get("head") or {}).get("sha")
        if not pr_head:
            continue
        if target_tree is None:
            target_tree = commit_tree_sha(repo, sha)
        if commit_tree_sha(repo, pr_head) != target_tree:
            print(f"PR #{pr.get('number')} tree differs from {sha[:7]}; full main CI required")
            continue
        runs = api(f"{root}/workflows/ci.yml/runs?event=pull_request&head_sha={pr_head}&per_page=100")
        pr_runs = [r for r in runs["workflow_runs"]
                   if r["head_sha"] == pr_head and r["event"] == "pull_request"
                   and (r.get("head_repository") or {}).get("full_name") == repo]
        if not pr_runs:
            continue
        latest = max(pr_runs, key=lambda r: r["run_number"])
        if run_passed_all_jobs(repo, latest, pr_head, pr["number"]):
            print(f"Reusing identical-tree PR #{pr.get('number')} CI ({pr_head[:7]} == {sha[:7]} tree {target_tree[:7]})")
            return True
    return False


def green_ci(repo, sha):
    root = f"repos/{repo}/actions"
    runs = api(f"{root}/workflows/ci.yml/runs?branch=main&head_sha={sha}&per_page=100")
    candidates = [r for r in runs["workflow_runs"]
                  if r["head_sha"] == sha and r["head_branch"] == "main"
                  and r["event"] in ("push", "workflow_dispatch")
                  and (r.get("head_repository") or {}).get("full_name") == repo]
    if candidates:
        run = max(candidates, key=lambda r: r["run_number"])
        if run["conclusion"] == "success":
            return run_passed_all_jobs(repo, run, sha)
        if run["conclusion"] in ("failure", "timed_out"):
            jobs = api(f"{root}/runs/{run['id']}/jobs?filter=latest&per_page=100")["jobs"]
            failed_jobs = [j["name"] for j in jobs
                           if j["head_sha"] == sha and j["conclusion"] in ("failure", "timed_out")]
            if failed_jobs:
                print(f"Main CI failed: {run['html_url']} ({', '.join(sorted(failed_jobs))})")
                return False
            print(f"Main CI ended without job failures (e.g. runner cancellation): {run['html_url']}; checking identical-tree PR CI")
        else:
            print(f"Main CI still {run['conclusion'] or run['status']}: {run['html_url']}; checking identical-tree PR CI")
    else:
        print(f"No main CI for {repo}@{sha}; checking identical-tree PR CI")
    return green_pr_ci_for_identical_tree(repo, sha)


CRITICAL_NIGHTLY = {"fuzz-nightly", "sanitizers-linux", "sanitizers-macos",
                    "miri-core", "loom-and-mesh"}


def require_nightly(repo):
    root = f"repos/{repo}/actions"
    runs = api(f"{root}/workflows/nightly.yml/runs?branch=main&status=completed&per_page=100")
    for run in runs["workflow_runs"]:
        if (run["event"] not in ("schedule", "workflow_dispatch")
                or (run.get("head_repository") or {}).get("full_name") != repo):
            continue
        jobs = api(f"{root}/runs/{run['id']}/jobs?filter=latest&per_page=100")["jobs"]
        results = {j["name"]: j["conclusion"] for j in jobs if j["head_sha"] == run["head_sha"]}
        failed = {name for name in CRITICAL_NIGHTLY if results.get(name) != "success"}
        if run["conclusion"] == "cancelled" and not any(
                results.get(name) in ("failure", "timed_out") for name in failed):
            continue
        if failed:
            raise SystemExit(f"Nightly {run['html_url']} needs a clean main rerun: {sorted(failed)}")
        print(f"Critical Nightly checks passed: {run['html_url']}")
        return
    raise SystemExit("Run Nightly on main before publishing: no completed verification found")


def check_release_format(repo, tag, sha):
    # Unpublished tags can point to failed builds. Compare to a published release.
    releases = api(f"repos/{repo}/releases?per_page=100")
    previous = max((r for r in releases if not r["draft"] and not r["prerelease"]
                    and r["tag_name"] != tag and re.fullmatch(r"v\d+\.\d+\.\d+", r["tag_name"])),
                   key=lambda r: r["published_at"], default=None)
    if not previous:
        subprocess.run(["cargo", "fmt", "--all", "--", "--check"], check=True)
        return
    ref = "refs/tags/" + previous["tag_name"]
    if subprocess.run(["git", "rev-parse", "--verify", "--quiet", ref],
                      stdout=subprocess.DEVNULL).returncode:
        subprocess.run(["git", "fetch", "origin", ref + ":" + ref], check=True)
    base = output("git", "merge-base", sha, ref)
    if subprocess.run(["git", "diff", "--quiet", sha, "--", "*.rs", "rustfmt.toml"]).returncode:
        raise SystemExit("Release format check requires a clean Rust checkout")
    subprocess.run([sys.executable, "scripts/fmt_check.py", base], check=True)


def workspace_version(sha):
    manifest = output("git", "show", f"{sha}:Cargo.toml")
    package = manifest.split("[workspace.package]", 1)[1].split("\n[", 1)[0]
    return re.search(r'^version\s*=\s*"([^"]+)"', package, re.M).group(1)


def check_tag(tag, sha, creating=False):
    version = workspace_version(sha)
    if tag != f"v{version}" or not re.fullmatch(r"v\d+\.\d+\.\d+(?:-[\w.-]+)?", tag):
        raise SystemExit(f"Select tag v{version} for {sha}, got {tag!r}")
    ref = f"refs/tags/{tag}"
    refs = {name: commit for commit, name in
            (line.split() for line in output("git", "ls-remote", "origin", ref, ref + "^{}").splitlines())}
    if creating:
        if refs:
            raise SystemExit("Tag already exists")
        return
    if refs.get(ref + "^{}", refs.get(ref)) != sha:
        raise SystemExit("Remote tag is missing or points at another commit")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--push-tag", help="Create a new tag on origin only after CI succeeds")
    mode.add_argument("--testflight", action="store_true")
    args = parser.parse_args()
    repo = os.environ.get("GITHUB_REPOSITORY") or output("gh", "repo", "view", "--json",
                                                        "nameWithOwner", "--jq", ".nameWithOwner")
    sha = output("git", "rev-parse", "HEAD")
    if os.getenv("GITHUB_SHA", sha) != sha:
        raise SystemExit("Checkout does not match the triggering commit")
    if args.testflight:
        # TestFlight-only builds also support refs outside main. Never publish assets here.
        if not green_ci(repo, sha):
            subprocess.run(["python3", "scripts/verify-usp.py"], check=True)
        return
    tag = args.push_tag or os.getenv("RELEASE_TAG")
    if "RELEASE_TAG" in os.environ and not tag:
        raise SystemExit("Release tag required")
    if tag:
        check_tag(tag, sha, creating=bool(args.push_tag))
    if not green_ci(repo, sha):
        raise SystemExit(f"Full main CI must pass for {sha} before release")
    require_nightly(repo)
    if tag:
        check_release_format(repo, tag, sha)
    if args.push_tag:
        subprocess.run(["git", "push", "origin", f"{sha}:refs/tags/{tag}"], check=True)


if __name__ == "__main__":
    main()
