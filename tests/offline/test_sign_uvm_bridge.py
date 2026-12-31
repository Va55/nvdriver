"""Exercise default module selection for Secure Boot signing."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[2] / "tools/sign_modules.sh"


class SignBridgeTests(unittest.TestCase):
    def test_default_signing_includes_the_available_helper_and_uvm_bridge(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            sign = root / "tools/sign_modules.sh"
            sign.parent.mkdir()
            shutil.copyfile(SCRIPT, sign)
            modules = [root / "kernel-open/nvidia_rs_dma_retention.ko",
                       root / "kernel-open/uvm_bridge/nvidia_rs_uvm_bridge.ko"]
            modules[1].parent.mkdir(parents=True)
            for module in modules:
                module.write_bytes(b"fixture module")
            mocks = root / "bin"
            mocks.mkdir()
            for name, body in (("sign-file", 'printf "%s\\n" "$4" >> "$SIGNED"'),
                               ("modinfo", "exit 0"), ("mokutil", "exit 0")):
                helper = mocks / name
                helper.write_text("#!/bin/sh\n" + body + "\n")
                helper.chmod(0o755)
            cert, key = root / "cert", root / "key"
            cert.touch()
            key.touch()
            signed = root / "signed"
            env = dict(os.environ, PATH=f"{mocks}:/usr/bin:/bin", SIGN_FILE=str(mocks / "sign-file"),
                       SIGNED=str(signed), MOK_CERT=str(cert), MOK_KEY=str(key))
            result = subprocess.run(["sh", str(sign)], check=False, env=env, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(signed.read_text().splitlines(), [str(module) for module in modules])


if __name__ == "__main__":
    unittest.main()
