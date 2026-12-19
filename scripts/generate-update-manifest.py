#!/usr/bin/env python3
"""Generate latest.json update manifest for Unbezel in-app & space-wide self-update."""

import argparse
import datetime
import hashlib
import json
import os
from pathlib import Path


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def main() -> None:
    parser = argparse.ArgumentParser(description="Generate Unbezel latest.json update manifest")
    parser.add_argument("--version", required=True, help="Release semver (e.g. 0.2.0)")
    parser.add_argument("--base-url", required=True, help="Base download URL without trailing slash")
    parser.add_argument(
        "--fallback-base-url",
        action="append",
        default=[],
        help="Optional fallback mirror base URL (repeatable)",
    )
    parser.add_argument("--notes", default="", help="Release notes text")
    parser.add_argument("--notes-file", default="", help="Optional path to markdown release notes")
    parser.add_argument("--channel", default="stable", help="Update channel (stable or beta)")
    parser.add_argument(
        "--artifact",
        action="append",
        required=True,
        help="Platform artifact mapping in format <platform_key>=<file_path> (e.g. darwin-aarch64=dist/Unbezel-0.2.0-darwin-aarch64.tar.gz)",
    )
    parser.add_argument("--out", default="dist/latest.json", help="Output latest.json path")
    args = parser.parse_args()

    notes = args.notes
    if args.notes_file:
        notes = Path(args.notes_file).read_text(encoding="utf-8").strip()

    base_url = args.base_url.rstrip("/")
    fallback_bases = [u.rstrip("/") for u in args.fallback_base_url if u.strip()]

    platforms = {}
    for spec in args.artifact:
        if "=" not in spec:
            raise SystemExit(f"invalid --artifact value (expected key=path): {spec}")
        key, raw_path = spec.split("=", 1)
        path = Path(raw_path)
        if not path.is_file():
            raise SystemExit(f"artifact file not found: {path}")
        filename = path.name
        lower_name = filename.lower()
        if lower_name.endswith(".dmg"):
            archive = "dmg"
        elif lower_name.endswith(".exe"):
            archive = "exe"
        elif lower_name.endswith(".zip"):
            archive = "zip"
        elif lower_name.endswith(".apk"):
            archive = "apk"
        else:
            archive = "tar.gz"
        platforms[key.strip()] = {
            "url": f"{base_url}/{filename}",
            "fallback_urls": [f"{fb}/{filename}" for fb in fallback_bases],
            "sha256": sha256_file(path),
            "size": path.stat().st_size,
            "archive": archive,
        }

    manifest = {
        "version": args.version.lstrip("vV"),
        "pub_date": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "notes": notes,
        "channel": args.channel,
        "platforms": platforms,
    }

    out_path = Path(args.out)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"Wrote update manifest: {out_path} ({len(platforms)} platforms)")


if __name__ == "__main__":
    main()
