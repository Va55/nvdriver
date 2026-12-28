"""Regression for #533: C fixtures must link into Rust PIE test binaries."""

import os
from pathlib import Path
import platform
import shlex
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]


class TestHostFixturePic(unittest.TestCase):
    @unittest.skipUnless(platform.system() == "Linux", "Linux compiler regression")
    def test_clock_store_with_non_pie_compiler_default(self):
        cc = shutil.which("cc")
        rustc = shutil.which(os.environ.get("RUSTC", "rustc"))
        if cc is None or rustc is None:
            self.skipTest("requires cc and rustc (or RUSTC)")

        with tempfile.TemporaryDirectory() as tmp:
            wrapper = Path(tmp) / "cc"
            # Reproduce a compiler that does not enable PIE by default. Explicit
            # flags from the real build commands follow and can override these.
            wrapper.write_text(
                f'#!/bin/sh\nexec {shlex.quote(cc)} -fno-pie -no-pie "$@"\n'
            )
            wrapper.chmod(0o755)
            env = dict(os.environ, RUSTC=rustc)
            env["PATH"] = tmp + os.pathsep + env.get("PATH", os.defpath)
            result = subprocess.run(
                ["sh", str(ROOT / "tools/test_clock_store.sh")],
                cwd=ROOT,
                env=env,
                capture_output=True,
                text=True,
                check=False,
                timeout=180,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
