"""Exercise sign-file selection with a private kernel build tree."""

import os
from pathlib import Path
import subprocess
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[2] / "tools/sign_modules.sh"


class SignModulesTests(unittest.TestCase):
    def test_selects_target_kernel_signer_and_honors_override(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            scripts = root / "scripts"
            scripts.mkdir()
            for name in ("sign-file", "custom", "mokutil", "modinfo"):
                tool = scripts / name
                tool.write_text('#!/bin/sh\ncase "$#" in 4) echo "${0##*/}" >> "$4";; esac\n')
                tool.chmod(0o755)
            module = root / "fixture.ko"
            module.touch()
            key, cert = root / "key", root / "cert"
            key.touch()
            cert.touch()
            env = dict(os.environ, KVER="fixture-uninstalled", KERNEL_OUTPUT=str(root),
                       MOK_KEY=str(key), MOK_CERT=str(cert), PATH=f"{scripts}:/usr/bin:/bin")
            for selected in ("sign-file", "custom"):
                with self.subTest(signer=selected):
                    env["SIGN_FILE"] = "" if selected == "sign-file" else str(scripts / selected)
                    result = subprocess.run(["sh", str(SCRIPT), str(module)], env=env, text=True, capture_output=True, check=False, timeout=60)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(module.read_text().splitlines()[-1], selected)


if __name__ == "__main__":
    unittest.main()
