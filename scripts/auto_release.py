"""Tag a successful, explicitly requested main release and dispatch the tagged workflow."""
import os
from pathlib import Path
import re
import subprocess
import sys

from release_gate import api, check_tag, output, workspace_version


def main():
    repo = os.environ["GITHUB_REPOSITORY"]
    sha = output("git", "rev-parse", "HEAD")
    if (sha != os.environ["GITHUB_SHA"] or os.environ["GITHUB_REF"] != "refs/heads/main"
            or api(f"repos/{repo}/git/ref/heads/main")["object"]["sha"] != sha):
        raise SystemExit("A newer main commit exists or the checkout is not main")
    tag = "v" + workspace_version(sha)
    if not re.fullmatch(r"v\d+\.\d+\.\d+", tag):
        raise SystemExit("Automatic releases require a stable version")
    notes = Path("release-notes") / f"{tag}.md"
    if not notes.read_text(encoding="utf-8").strip():
        raise SystemExit("Missing release notes")
    if output("git", "ls-remote", "origin", f"refs/tags/{tag}"):
        check_tag(tag, sha)
        print(f"{tag} already exists. If dispatch failed, run Release manually on that tag.")
        return
    subprocess.run([sys.executable, "scripts/release_gate.py", "--push-tag", tag], check=True)
    # A push with GITHUB_TOKEN does not trigger another push workflow.
    check_tag(tag, sha)
    subprocess.run(["gh", "workflow", "run", "release.yml", "--ref", tag, "-f", f"tag={tag}"],
                   check=True)


if __name__ == "__main__":
    main()
