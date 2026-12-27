"""Check Make's dependencies on data embedded in production Rust crates."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SUBPROCESS_TIMEOUT = 60


class EmbeddedInputTests(unittest.TestCase):
    def test_editing_a_binary_rebuilds_core(self):
        with tempfile.TemporaryDirectory() as tmp:
            tree = Path(tmp)
            for name in ("utils.mk", "src/nvidia/Makefile", "tools/timer-timeout-build-product.py"):
                dest = tree / name
                dest.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(ROOT / name, dest)
            driver = tree / "src/nvidia"
            for name in ("src/lib.rs", "kernel/lib.rs", "src/compute/native_hello_sm70.bin",
                         "../common/abi/src/lib.rs"):
                file = driver / name
                file.parent.mkdir(parents=True, exist_ok=True)
                file.touch()
            objects = tree / "kernel-open/nvidia"
            objects.mkdir(parents=True)
            compiler = tree / "rustc-fixture"
            compiler.write_text(
                '#!/bin/sh\n'
                'while [ "$#" -gt 0 ] && [ "$1" != -o ]; do shift; done\n'
                'if [ "${1:-}" = -o ]; then touch "$2"; fi\n'
            )
            compiler.chmod(0o755)
            target = str(objects / "libnv_rs_core.rlib")
            make = ["make", "--no-print-directory", "-C", str(driver), f"RUSTC={compiler}", target]
            env = dict(os.environ, KERNEL_OUTPUT=str(tree / "headers"))
            subprocess.run(make, env=env, capture_output=True, check=True, timeout=SUBPROCESS_TIMEOUT)
            self.assertEqual(
                subprocess.run([*make, "-q"], env=env, check=False, timeout=SUBPROCESS_TIMEOUT).returncode,
                0,
            )
            changed = subprocess.run(
                [*make, "-q", "-W", "src/compute/native_hello_sm70.bin"],
                env=env,
                check=False,
                timeout=SUBPROCESS_TIMEOUT,
            )
            self.assertEqual(changed.returncode, 1)


if __name__ == "__main__":
    unittest.main()
