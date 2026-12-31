"""Package changed build inputs and apply them only in a dedicated Windows test checkout."""

from __future__ import annotations

import hashlib
import json
import subprocess
import sys
import zipfile
from pathlib import Path, PurePosixPath

HELPERS = {
    "scripts/cross-machine-test.py",
    "scripts/verify_deploy.py",
    ".claude/skills/verify-unbezel/scripts/instance.py",
}
SOURCE_TYPES = {".rs", ".m", ".h", ".mm", ".toml", ".c", ".cpp", ".rc", ".manifest"}


def git(root, *args):
    return subprocess.check_output(["git", "-C", str(root), *args])


def supported(name):
    path = PurePosixPath(name)
    if ".." in path.parts or "\\" in name or ":" in name or path.is_absolute():
        return False
    return (
        name in HELPERS
        or name in {"Cargo.toml", "Cargo.lock"}
        or (name.startswith("crates/") and path.suffix in SOURCE_TYPES)
    )


def digest(data):
    return hashlib.sha256(data).hexdigest()


def package(root, archive):
    head = git(root, "rev-parse", "HEAD").decode().strip()
    tree = git(root, "ls-tree", "--full-tree", "-r", "-z", head).split(b"\0")
    tracked = {r.split(b"\t", 1)[1].decode(): r.split(b"\t", 1)[0].split()[-1].decode() for r in tree if r}
    sources = {s for s in tracked if supported(s)} | HELPERS
    # Include newly added native bridges and manifests as well as Rust,
    # without copying ignored local sources or generated build products.
    candidates = git(root, "ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", "crates")
    sources.update(name for name in candidates.decode().split("\0") if supported(name))
    manifest = {}
    with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED) as z:
        z.write(Path(__file__), "__main__.py")
        for name in sorted(sources):
            path = root / name
            if not supported(name) or not path.is_file() or path.resolve() != path:
                raise ValueError(f"Cannot deploy removed or linked source {name}")
            data = path.read_bytes()
            # Match Git blob IDs locally. Unchanged files are supplied by the pinned checkout.
            blob = hashlib.sha1(b"blob %d\0" % len(data) + data).hexdigest()
            if blob != tracked.get(name):
                z.writestr("overlay/" + name, data)
                manifest[name] = digest(data)
        z.writestr("changes.json", json.dumps({"head": head, "files": manifest}))
    return head, len(manifest)


def install(root, archive):
    if (
        not root.name.startswith("unbezel-verify-")
        or Path(git(root, "rev-parse", "--show-toplevel").decode().strip()).resolve() != root
    ):
        raise ValueError("Use a separate unbezel-verify-* checkout")
    state = root / "target/verify/deployed.json"
    previous = json.loads(state.read_text(encoding="utf-8")) if state.exists() else {}
    with zipfile.ZipFile(archive) as z:
        changes = json.loads(z.read("changes.json"))
        if git(root, "rev-parse", "HEAD").decode().strip() != changes["head"]:
            raise ValueError("Test checkout is on a different commit")
        files = changes["files"]
        dirty = {s.decode() for s in git(root, "diff", "--name-only", "-z", "HEAD").split(b"\0") if s}
        dirty.update(
            s.decode()
            for s in git(
                root, "ls-files", "-z", "--others", "--exclude-standard", "--", "crates", *HELPERS
            ).split(b"\0")
            if s
        )
        unexpected = {s for s in dirty if supported(s)} - files.keys()
        if unexpected:
            raise ValueError(f"Unexpected changes. Use a fresh checkout: {sorted(unexpected)}")
        pending = {}
        for name, checksum in files.items():
            path = root / name
            if not supported(name) or path.resolve() != path:
                raise ValueError(f"Unsafe destination {name}")
            payload = z.read("overlay/" + name)
            if digest(payload) != checksum:
                raise ValueError(f"Checksum mismatch {name}")
            current = digest(path.read_bytes()) if path.is_file() else None
            if current == checksum:
                continue
            if name in dirty and (current is None or previous.get(name) != current):
                raise ValueError(f"Refusing to overwrite remote edits to {name}")
            pending[path] = payload
        for path, payload in pending.items():
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(payload)
        for name, checksum in files.items():
            if digest((root / name).read_bytes()) != checksum:
                raise ValueError(f"Deployment verification failed for {name}")
        state.parent.mkdir(parents=True, exist_ok=True)
        state.write_text(json.dumps(files), encoding="utf-8")
        print(f"Verified {len(files)} overlays, updated {len(pending)}")


if __name__ == "__main__":
    install(Path.cwd().resolve(), Path(sys.argv[0]))
