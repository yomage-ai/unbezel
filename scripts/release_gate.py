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


def green_ci(repo, sha):
    root = f"repos/{repo}/actions"
    runs = api(f"{root}/workflows/ci.yml/runs?branch=main&head_sha={sha}&per_page=100")
    candidates = [r for r in runs["workflow_runs"]
                  if r["head_sha"] == sha and r["head_branch"] == "main"
                  and r["event"] in ("push", "workflow_dispatch")
                  and (r.get("head_repository") or {}).get("full_name") == repo]
    if not candidates:
        print(f"No main CI for {repo}@{sha}")
        return False
    run = max(candidates, key=lambda r: r["run_number"])
    print(f"Checking {run['html_url']} ({run['conclusion'] or run['status']})")
    if run["conclusion"] != "success":
        return False
    jobs = api(f"{root}/runs/{run['id']}/jobs?filter=latest&per_page=100")["jobs"]
    passed = {j["name"] for j in jobs if j["conclusion"] == "success" and j["head_sha"] == sha}
    if missing := REQUIRED - passed:
        print("Missing passing jobs:", ", ".join(sorted(missing)))
        return False
    return True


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


def check_tag(tag, sha, creating=False):
    manifest = output("git", "show", f"{sha}:Cargo.toml")
    package = manifest.split("[workspace.package]", 1)[1].split("\n[", 1)[0]
    version = re.search(r'^version\s*=\s*"([^"]+)"', package, re.M).group(1)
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
