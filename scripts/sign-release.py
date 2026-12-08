#!/usr/bin/env python3
"""Sign an unsigned release build (FND-06).

CI (.github/workflows/release.yml) builds archives without a key: the new
registry entries carry an empty "signature". This tool runs on the
maintainer machine, checks the build against the live registry and signs
only the new entries.

Usage:
  gpg -d key.gpg | scripts/sign-release.py --live live.json [--wipe] [--allow-unpinned] <build dir>

<build dir> holds registry.json and dist/ (the CI artifact). The 64-hex
Ed25519 seed is read from stdin and never written anywhere.

Checks, all before anything is written:
  - without --wipe, every live entry is in the build unchanged, and every
    build entry that is not live has an empty signature (CI never signs);
  - every new entry's zip is in dist/ and hashes to its sha256;
  - every new entry's archive_url points at that zip;
  - the key's public half is one of PINNED_PUBKEYS (comma-separated env,
    default the store key) unless --allow-unpinned (staging rehearsals).

Then each new entry gets a signature over the canonical message (see
vynkor-manager src/registry.rs signed_message), dist/.../signature.sig is
written and registry.json is rewritten in package.sh's format.
"""

import argparse
import hashlib
import json
import os
import sys
from pathlib import Path

from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

STORE_KEY = "6ee352d706eaf5b5114a1252fb76bb8a2bfbf177b0e4c8e9c21f73b9019083ee"
TOP_LEVEL = ("meta", "revoked")


def fail(msg: str) -> None:
    print(f"error: {msg}", file=sys.stderr)
    sys.exit(1)


def entry_status(registry: dict, slug: str) -> str:
    # vynm's flatten: the root `revoked` list wins, else the slug status
    for r in registry.get("revoked", []):
        if r == slug or r.startswith(f"{slug}@"):
            return "revoked"
    return registry.get(slug, {}).get("status", "stable")


def signed_message(slug: str, version: str, ve: dict, status: str) -> bytes:
    fields = [
        slug,
        version,
        ve.get("sha256", ""),
        status,
        ve.get("archive_url", ""),
        ve.get("min_kernel_version", ""),
        ve.get("max_kernel_version", ""),
    ]
    return ":".join(fields).encode("ascii")


def versions(registry: dict):
    for slug in sorted(k for k in registry if k not in TOP_LEVEL):
        for version, ve in sorted(registry[slug].get("versions", {}).items()):
            yield slug, version, ve


def slug_fields(entry: dict) -> dict:
    return {k: v for k, v in entry.items() if k != "versions"}


def check_against_live(build: dict, live: dict) -> list:
    """The (slug, version) pairs CI added. Exits on any other difference."""
    problems = []
    for slug, version, ve in versions(live):
        got = build.get(slug, {}).get("versions", {}).get(version)
        if got is None:
            problems.append(f"{slug}@{version} is live but missing from the build")
        elif got != ve:
            problems.append(f"{slug}@{version} differs from the live entry")
    if build.get("revoked", []) != live.get("revoked", []):
        problems.append("the root `revoked` list differs from the live one")
    for slug in live:
        if slug in TOP_LEVEL or slug not in build:
            continue
        # status is part of every version's signed message
        if entry_status(build, slug) != entry_status(live, slug):
            problems.append(f"{slug}: status changed (re-sign every version with resign.py)")
    new = []
    for slug, version, ve in versions(build):
        if version in live.get(slug, {}).get("versions", {}):
            continue
        if ve.get("signature"):
            problems.append(f"{slug}@{version} is new but already signed")
        new.append((slug, version))
    if problems:
        fail("the build does not match the live registry:\n  " + "\n  ".join(problems))
    return new


def load_seed() -> Ed25519PrivateKey:
    hex_seed = "".join(sys.stdin.read().split())
    try:
        seed = bytes.fromhex(hex_seed)
    except ValueError:
        fail("the seed on stdin is not hex")
    if len(seed) != 32:
        fail(f"the seed must be 32 bytes, got {len(seed)}")
    return Ed25519PrivateKey.from_private_bytes(seed)


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("build", type=Path, help="dir with registry.json and dist/")
    ap.add_argument("--live", type=Path, required=True, help="the live registry.json")
    ap.add_argument("--wipe", action="store_true", help="the build starts from an empty registry")
    ap.add_argument("--allow-unpinned", action="store_true", help="sign with a key that is not pinned")
    args = ap.parse_args()

    reg_path = args.build / "registry.json"
    build = json.loads(reg_path.read_text())
    live = json.loads(args.live.read_text())

    if args.wipe:
        new = [(s, v) for s, v, _ in versions(build)]
        if any(ve.get("signature") for _, _, ve in versions(build)):
            fail("a --wipe build must have no signed entries")
    else:
        new = check_against_live(build, live)
    if not new:
        fail("the build has no new entries to sign")

    for slug, version in new:
        ve = build[slug]["versions"][version]
        url = ve.get("archive_url", "").split("?")[0]
        zip_path = args.build / "dist" / slug / "versions" / version / f"{slug}-{version}.zip"
        if url != f"dist/{slug}/versions/{version}/{slug}-{version}.zip":
            fail(f"{slug}@{version}: unexpected archive_url {url!r}")
        if not zip_path.is_file():
            fail(f"{slug}@{version}: {zip_path} is missing")
        digest = hashlib.sha256(zip_path.read_bytes()).hexdigest()
        if digest != ve.get("sha256"):
            fail(f"{slug}@{version}: zip sha256 {digest} != registry {ve.get('sha256')}")

    key = load_seed()
    public = key.public_key()
    public_hex = public.public_bytes(
        encoding=serialization.Encoding.Raw, format=serialization.PublicFormat.Raw
    ).hex()
    pinned = [
        k for k in os.environ.get("PINNED_PUBKEYS", STORE_KEY).replace(",", " ").split() if k
    ]
    if public_hex not in pinned and not args.allow_unpinned:
        fail(f"the key {public_hex} is not pinned ({', '.join(pinned)}); vynm would reject it")

    for slug, version in new:
        ve = build[slug]["versions"][version]
        message = signed_message(slug, version, ve, entry_status(build, slug))
        sig = key.sign(message)
        public.verify(sig, message)
        ve["signature"] = sig.hex()
        sig_path = args.build / "dist" / slug / "versions" / version / "signature.sig"
        sig_path.write_text(sig.hex() + "\n")
        print(f"signed {slug}@{version}")

    with open(reg_path, "w") as f:
        json.dump(build, f, indent=2)
        f.write("\n")
    print(f"{len(new)} entries signed with {public_hex}")


if __name__ == "__main__":
    main()
