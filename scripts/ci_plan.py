"""Decide what a main push may reuse and whether this change requests a release."""
import json
import os
import re
import subprocess
from pathlib import Path

from release_gate import green_pr_ci_for_identical_tree, output, workspace_version


def reuse_main(repo, sha):
    try:
        return green_pr_ci_for_identical_tree(repo, sha)
    except (subprocess.CalledProcessError, KeyError, TypeError, ValueError) as exc:
        print(f"::warning::Cannot verify PR checks ({type(exc).__name__}). Running full CI.")
        return False


def release_request(base, head):
    """Only a new version and its new, nonempty notes in the same change opt in."""
    if not base or not base.strip("0"):
        return None
    new_notes = output("git", "diff", "--no-renames", "--diff-filter=A", "--name-only",
                       base, head, "--", "release-notes/v*.md").splitlines()
    if not new_notes:
        return None
    version = workspace_version(head)
    tag = f"v{version}"
    path = f"release-notes/{tag}.md"
    previous = workspace_version(base)
    if (new_notes != [path] or not re.fullmatch(r"\d+\.\d+\.\d+", version)
            or not re.fullmatch(r"\d+\.\d+\.\d+", previous)
            or tuple(map(int, version.split("."))) <= tuple(map(int, previous.split(".")))):
        raise SystemExit("Auto-release requires a version increase and exactly one new " + path)
    if not output("git", "show", f"{head}:{path}"):
        raise SystemExit(f"Empty release notes: {path}")
    return tag


def main():
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text())
    sha = os.environ["GITHUB_SHA"]
    name = os.environ["GITHUB_EVENT_NAME"]
    reuse = False
    tag = None
    same = False
    if name == "push" and event["ref"] == "refs/heads/main":
        tag = release_request(event["before"], sha)
        reuse = reuse_main(os.environ["GITHUB_REPOSITORY"], sha)
    elif name == "pull_request":
        pr = event["pull_request"]
        tag = release_request(pr["base"]["sha"], sha)
        # Actions checks out the synthetic merge commit. Never infer its tree
        # from the PR head SHA in the workflow-run API.
        same = (pr["base"]["ref"] == "main" and
                output("git", "rev-parse", "HEAD^{tree}") ==
                output("git", "rev-parse", pr["head"]["sha"] + "^{tree}"))
    with open(os.environ["GITHUB_OUTPUT"], "a") as out:
        print(f"reuse={str(reuse).lower()}", file=out)
        print(f"same={str(same).lower()}", file=out)
        print(f"tag={tag or ''}", file=out)
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as out:
        if name == "push":
            print("Reusing all six identical-tree PR checks." if reuse else "Running full main CI.", file=out)
        if tag:
            print(f"Automatic release requested for **{tag}** after main CI.", file=out)


if __name__ == "__main__":
    main()
