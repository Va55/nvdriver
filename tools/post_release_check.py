#!/usr/bin/env python3
"""Read-only verification of a published nvdriver release."""

import argparse
import hashlib
import json
import re
import subprocess
import tempfile
from pathlib import Path

REPO = "nvdriver/nvdriver"
TAG = re.compile(r"v[0-9]+\.[0-9]+\.[0-9]+(?:-rc[0-9]+)?")
ASSET = re.compile(r"[A-Za-z0-9._-]+")
CHECKSUM = re.compile(r"([0-9a-f]{64}) [ *]([A-Za-z0-9._-]+)")


GH_TIMEOUT = 120


def run(*args):
    return subprocess.run(
        args, check=True, text=True, capture_output=True, timeout=GH_TIMEOUT
    ).stdout


def check(tag):
    if not TAG.fullmatch(tag):
        raise ValueError("invalid release tag")
    release = json.loads(run("gh", "release", "view", tag, "-R", REPO,
                             "--json", "tagName,isPrerelease,assets"))
    if release["tagName"] != tag or release["isPrerelease"] != ("-rc" in tag):
        raise ValueError("release tag or prerelease flag mismatch")
    names = [asset["name"] for asset in release["assets"]]
    archive = f"nvdriver-dkms-{tag[1:]}.tar.gz"
    sboms = [name for name in names if name.endswith(".cdx.json") and ASSET.fullmatch(name)]
    required = {archive, "SHA256SUMS", *sboms}
    if len(names) != len(set(names)) or not sboms or required != set(names):
        raise ValueError("missing, duplicate or unexpected release assets")
    with tempfile.TemporaryDirectory(prefix="nvdriver-release-") as directory:
        for name in sorted(required):
            run("gh", "release", "download", tag, "-R", REPO, "--pattern", name,
                "--dir", directory)
        root = Path(directory)
        checksums = {}
        for line in (root / "SHA256SUMS").read_text().splitlines():
            match = CHECKSUM.fullmatch(line)
            if not match or match[2] in checksums:
                raise ValueError("invalid or duplicate checksum entry")
            checksums[match[2]] = match[1]
        if set(checksums) != required - {"SHA256SUMS"}:
            raise ValueError("checksum entries do not match release artifacts")
        for name, digest in checksums.items():
            if hashlib.sha256((root / name).read_bytes()).hexdigest() != digest:
                raise ValueError(f"checksum mismatch: {name}")
        for name in sboms:
            if json.loads((root / name).read_text()).get("bomFormat") != "CycloneDX":
                raise ValueError(f"not a CycloneDX SBOM: {name}")
        for name in sorted(required):
            run("gh", "attestation", "verify", str(root / name), "--repo", REPO,
                "--signer-workflow", f"{REPO}/.github/workflows/release.yml",
                "--source-ref", f"refs/tags/{tag}")
    print(f"PASS: {tag} assets, checksums and attestations")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tag", help="release tag, e.g. v0.3.2-rc1")
    args = parser.parse_args()
    try:
        check(args.tag)
    except subprocess.CalledProcessError as exc:
        parser.exit(1, f"FAIL: {exc}\n{exc.stderr or ''}\n")
    except (subprocess.TimeoutExpired, ValueError, KeyError, OSError) as exc:
        parser.exit(1, f"FAIL: {exc}\n")


if __name__ == "__main__":
    main()
