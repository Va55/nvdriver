from contextlib import redirect_stderr
import hashlib
import io
import json
import subprocess
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

from tools import post_release_check


class ReleaseCheckTests(unittest.TestCase):
    def test_cli_reports_gh_timeout(self):
        def gh_times_out(argv, *, timeout, **kwargs):
            self.assertEqual(argv[:3], ("gh", "release", "view"))
            self.assertEqual(timeout, 120)
            raise subprocess.TimeoutExpired(argv, timeout)

        errors = io.StringIO()
        with patch.object(sys, "argv", ["post_release_check.py", "v0.3.2-rc1"]), \
                patch.object(subprocess, "run", side_effect=gh_times_out), redirect_stderr(errors), \
                self.assertRaises(SystemExit) as result:
            post_release_check.main()
        self.assertEqual(result.exception.code, 1)
        self.assertIn("FAIL:", errors.getvalue())
        self.assertIn("timed out", errors.getvalue())

    def setUp(self):
        self.tag = "v0.3.2-rc1"
        self.assets = {
            "nvdriver-dkms-0.3.2-rc1.tar.gz": b"archive",
            "core.cdx.json": b'{"bomFormat":"CycloneDX"}',
        }
        self.assets["SHA256SUMS"] = "".join(
            f"{hashlib.sha256(data).hexdigest()}  {name}\n"
            for name, data in self.assets.items()
        ).encode()
        self.verified = []

    def run_gh(self, *args):
        if args[1:3] == ("release", "view"):
            return json.dumps({
                "tagName": self.tag,
                "isPrerelease": True,
                "assets": [{"name": name} for name in self.assets],
            })
        if args[1:3] == ("release", "download"):
            name = args[args.index("--pattern") + 1]
            root = Path(args[args.index("--dir") + 1])
            (root / name).write_bytes(self.assets[name])
            return ""
        if args[1:3] == ("attestation", "verify"):
            self.verified.append(args)
            return ""
        raise AssertionError(args)

    def check(self):
        with patch.object(post_release_check, "run", side_effect=self.run_gh):
            post_release_check.check(self.tag)

    def test_checks_every_asset_and_attestation(self):
        self.check()
        self.assertEqual(len(self.verified), 3)
        for args in self.verified:
            self.assertIn("refs/tags/v0.3.2-rc1", args)

    def test_bad_checksum_fails(self):
        self.assets["core.cdx.json"] = b"tampered"
        with self.assertRaisesRegex(ValueError, "checksum mismatch"):
            self.check()

    def test_missing_and_duplicate_checksum_fail(self):
        self.assets["SHA256SUMS"] = b""
        with self.assertRaisesRegex(ValueError, "checksum entries"):
            self.check()
        entry = b"0" * 64 + b"  core.cdx.json\n"
        self.assets["SHA256SUMS"] = entry * 2
        with self.assertRaisesRegex(ValueError, "duplicate checksum"):
            self.check()

    def test_missing_sbom_and_invalid_tag_fail(self):
        del self.assets["core.cdx.json"]
        with self.assertRaisesRegex(ValueError, "missing, duplicate or unexpected"):
            self.check()
        with self.assertRaisesRegex(ValueError, "invalid release tag"):
            post_release_check.check("../bad")

    def test_invalid_sbom_fails(self):
        self.assets["core.cdx.json"] = b'{"bomFormat":"wrong"}'
        self.assets["SHA256SUMS"] = "".join(
            f"{hashlib.sha256(data).hexdigest()}  {name}\n"
            for name, data in self.assets.items() if name != "SHA256SUMS"
        ).encode()
        with self.assertRaisesRegex(ValueError, "not a CycloneDX"):
            self.check()

    def test_attestation_failure_propagates(self):
        def fail_attestation(*args):
            if args[1:3] == ("attestation", "verify"):
                raise subprocess.CalledProcessError(1, args)
            return self.run_gh(*args)

        with patch.object(post_release_check, "run", side_effect=fail_attestation):
            with self.assertRaises(subprocess.CalledProcessError):
                post_release_check.check(self.tag)


if __name__ == "__main__":
    unittest.main()
