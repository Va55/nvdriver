"""Build and run tests/pci-mock/sriov_bar1_fixture.c, which runs the production SR-IOV BAR1 policy (#1120).

tools/test_pci_bridge.sh runs the same fixture; the offline discovery is what runs it on pull requests.
"""

from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]


@unittest.skipUnless(shutil.which("cc"), "cc is not installed")
class SriovBar1Test(unittest.TestCase):
    def test_only_an_opted_in_pf_loses_bar1_size(self):
        with tempfile.TemporaryDirectory() as directory:
            binary = Path(directory) / "fixture"
            # _POSIX_C_SOURCE hides the fls() that macOS declares in <string.h>.
            build = subprocess.run(
                ["cc", "-std=c11", "-D_POSIX_C_SOURCE=200809L", "-Wall", "-Wextra", "-Werror",
                 "-I", ROOT / "kernel-open/common", "-I", ROOT / "src/nvidia/kernel",
                 ROOT / "tests/pci-mock/sriov_bar1_fixture.c", "-o", binary],
                capture_output=True, text=True, timeout=120,
            )
            self.assertEqual(build.returncode, 0, build.stderr)
            run = subprocess.run([binary], capture_output=True, text=True, timeout=30)
            self.assertEqual(run.returncode, 0, run.stderr)


if __name__ == "__main__":
    unittest.main()
