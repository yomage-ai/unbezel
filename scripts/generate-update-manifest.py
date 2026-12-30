#!/usr/bin/env python3
"""Generate (and optionally Ed25519-sign) latest.json update manifest for Unbezel self-update."""

from __future__ import annotations

import argparse
import base64
import datetime
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile

# RFC 8410 SubjectPublicKeyInfo / PKCS#8 v1 fixed DER prefix for a 32-byte Ed25519 private seed.
ED25519_PKCS8_DER_PREFIX = bytes.fromhex("302e020100300506032b657004220420")


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def canonical_signature_message(version: str, platform_key: str, sha256_hex: str) -> bytes:
    clean_ver = version.strip().lstrip("vV")
    return f"unbezel-update-v1:{clean_ver}:{platform_key.strip()}:{sha256_hex.strip().lower()}".encode("utf-8")


def prepare_signing_key(tmp_dir: Path, key_pem_path: str | None, seed_b64: str | None) -> tuple[Path, str, str] | None:
    """Returns `(key_path, keyform, pubkey_b64)` or `None` when unsigned."""
    if key_pem_path:
        pem_file = Path(key_pem_path)
        if not pem_file.is_file():
            raise SystemExit(f"Ed25519 signing key PEM not found: {pem_file}")
        pub_der = subprocess.check_output(
            ["openssl", "pkey", "-inform", "PEM", "-in", str(pem_file), "-pubout", "-outform", "DER"],
            stderr=subprocess.PIPE,
        )
        if len(pub_der) < 32:
            raise SystemExit("Unexpected DER public key length from openssl")
        return pem_file, "PEM", base64.b64encode(pub_der[-32:]).decode("ascii")

    if seed_b64:
        raw = base64.b64decode(seed_b64.strip())
        if len(raw) == 32:
            der_bytes = ED25519_PKCS8_DER_PREFIX + raw
        elif len(raw) == len(ED25519_PKCS8_DER_PREFIX) + 32 and raw.startswith(ED25519_PKCS8_DER_PREFIX):
            der_bytes = raw
        else:
            raise SystemExit(
                f"Invalid Ed25519 signing seed length ({len(raw)} bytes); expected 32-byte raw seed or 48-byte PKCS#8 DER"
            )
        key_file = tmp_dir / "ed25519-private.der"
        key_file.write_bytes(der_bytes)
        os.chmod(key_file, 0o600)
        pub_der = subprocess.check_output(
            ["openssl", "pkey", "-inform", "DER", "-in", str(key_file), "-pubout", "-outform", "DER"],
            stderr=subprocess.PIPE,
        )
        if len(pub_der) < 32:
            raise SystemExit("Unexpected DER public key length from openssl")
        return key_file, "DER", base64.b64encode(pub_der[-32:]).decode("ascii")

    return None


def sign_and_self_verify(
    tmp_dir: Path, key_path: Path, keyform: str, message: bytes
) -> str:
    msg_file = tmp_dir / "payload.msg"
    sig_file = tmp_dir / "payload.sig"
    pub_file = tmp_dir / "ed25519-pub.pem"
    msg_file.write_bytes(message)

    subprocess.run(
        [
            "openssl",
            "pkeyutl",
            "-sign",
            "-keyform",
            keyform,
            "-inkey",
            str(key_path),
            "-rawin",
            "-in",
            str(msg_file),
            "-out",
            str(sig_file),
        ],
        check=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    sig_bytes = sig_file.read_bytes()
    if len(sig_bytes) != 64:
        raise SystemExit(f"Unexpected Ed25519 signature length: {len(sig_bytes)}")

    if not pub_file.exists():
        subprocess.run(
            [
                "openssl",
                "pkey",
                "-inform",
                keyform,
                "-in",
                str(key_path),
                "-pubout",
                "-out",
                str(pub_file),
            ],
            check=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
    subprocess.run(
        [
            "openssl",
            "pkeyutl",
            "-verify",
            "-pubin",
            "-inkey",
            str(pub_file),
            "-rawin",
            "-in",
            str(msg_file),
            "-sigfile",
            str(sig_file),
        ],
        check=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    return base64.b64encode(sig_bytes).decode("ascii")


def main() -> None:
    parser = argparse.ArgumentParser(description="Generate Unbezel latest.json update manifest")
    parser.add_argument("--version", required=True, help="Release semver (e.g. 0.3.0)")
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
        help="Platform artifact mapping in format <platform_key>=<file_path>",
    )
    parser.add_argument("--out", default="dist/latest.json", help="Output latest.json path")
    parser.add_argument(
        "--signing-key-pem",
        default=os.environ.get("UNBEZEL_UPDATE_SIGNING_KEY_PEM") or None,
        help="Optional Ed25519 private key PEM path for signing artifacts",
    )
    parser.add_argument(
        "--signing-seed-b64",
        default=os.environ.get("UNBEZEL_UPDATE_SIGNING_SEED_B64") or None,
        help="Optional Base64-encoded 32-byte Ed25519 private seed (or 48B PKCS#8 DER)",
    )
    parser.add_argument(
        "--require-signature",
        action="store_true",
        help="Fail closed if no Ed25519 signing key is configured",
    )
    parser.add_argument(
        "--expected-pubkey-b64",
        default=None,
        help="Fail closed if signing key is missing or does not derive this 32-byte raw Base64 Ed25519 public key",
    )
    parser.add_argument(
        "--print-pubkey-b64",
        action="store_true",
        help="Print derived 32-byte raw Ed25519 public key (for UNBEZEL_UPDATE_PUBKEY_B64)",
    )
    args = parser.parse_args()

    notes = args.notes
    if args.notes_file:
        notes = Path(args.notes_file).read_text(encoding="utf-8").strip()

    base_url = args.base_url.rstrip("/")
    fallback_bases = [u.rstrip("/") for u in args.fallback_base_url if u.strip()]
    clean_version = args.version.lstrip("vV")

    with tempfile.TemporaryDirectory(prefix="unbezel-manifest-sign-") as tmp:
        tmp_dir = Path(tmp)
        signing = prepare_signing_key(tmp_dir, args.signing_key_pem, args.signing_seed_b64)
        expected_pubkey = (args.expected_pubkey_b64 or "").strip()
        if (args.require_signature or expected_pubkey) and signing is None:
            raise SystemExit("error: Ed25519 signature required but no signing key was provided")
        if expected_pubkey and signing is not None and signing[2] != expected_pubkey:
            raise SystemExit(
                f"error: derived Ed25519 public key ({signing[2]}) does not match --expected-pubkey-b64 ({expected_pubkey})"
            )

        platforms = {}
        for spec in args.artifact:
            if "=" not in spec:
                raise SystemExit(f"invalid --artifact value (expected key=path): {spec}")
            key, raw_path = spec.split("=", 1)
            platform_key = key.strip()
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
            digest = sha256_file(path)
            entry: dict[str, object] = {
                "url": f"{base_url}/{filename}",
                "fallback_urls": [f"{fb}/{filename}" for fb in fallback_bases],
                "sha256": digest,
                "size": path.stat().st_size,
                "archive": archive,
            }
            if signing is not None:
                key_path, keyform, _ = signing
                msg = canonical_signature_message(clean_version, platform_key, digest)
                entry["signature"] = sign_and_self_verify(tmp_dir, key_path, keyform, msg)
            platforms[platform_key] = entry

        manifest = {
            "version": clean_version,
            "pub_date": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "notes": notes,
            "channel": args.channel,
            "platforms": platforms,
        }

        out_path = Path(args.out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        signed_label = "Ed25519-signed" if signing is not None else "unsigned"
        print(f"Wrote update manifest: {out_path} ({len(platforms)} platforms, {signed_label})")
        if signing is not None and args.print_pubkey_b64:
            print(f"UNBEZEL_UPDATE_PUBKEY_B64={signing[2]}")


if __name__ == "__main__":
    main()
