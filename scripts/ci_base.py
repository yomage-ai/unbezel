"""Find the last passing main ancestor, including changes from cancelled pushes."""
import os
import subprocess

from release_gate import api


def base(repo, sha):
    for page in range(1, 11):
        runs = api(f"repos/{repo}/actions/workflows/ci.yml/runs?"
                   f"branch=main&status=success&per_page=100&page={page}")["workflow_runs"]
        for run in runs:
            candidate = run["head_sha"]
            if (candidate == sha or run["event"] not in ("push", "workflow_dispatch")
                    or (run.get("head_repository") or {}).get("full_name") != repo):
                continue
            if subprocess.run(["git", "merge-base", "--is-ancestor", candidate, sha]).returncode == 0:
                return candidate
        if len(runs) < 100:
            break
    # A repository without a passing ancestor needs an all-files check.
    return "--all"


if __name__ == "__main__":
    print(base(os.environ["GITHUB_REPOSITORY"], os.environ["GITHUB_SHA"]))
