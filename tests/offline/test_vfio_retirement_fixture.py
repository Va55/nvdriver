"""Compile and execute the VFIO vGPU retirement state-machine host fixture."""
import json
from pathlib import Path
import subprocess
import tempfile
import unittest

try:
    from ._compiler import cc_cmd
except ImportError:
    from _compiler import cc_cmd

ROOT = Path(__file__).resolve().parents[2]
MOCK_DIR = ROOT / "tests" / "vfio-retirement-mock"
FIXTURE = MOCK_DIR / "retirement_fixture.c"


class VfioRetirementFixtureTests(unittest.TestCase):
    def _run_fixture(self, config_iommufd: int) -> dict:
        with tempfile.TemporaryDirectory() as tmpdir:
            binary = Path(tmpdir) / f"vfio_retirement_fixture_{config_iommufd}"
            cmd = [
                *cc_cmd(),
                "-std=c11",
                "-Wall",
                "-Wextra",
                "-Werror",
                f"-DCONFIG_IOMMUFD={config_iommufd}",
                "-I",
                str(MOCK_DIR),
                str(FIXTURE),
                "-o",
                str(binary),
            ]
            subprocess.run(cmd, check=True, capture_output=True, text=True, timeout=30)
            res = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=10)
            return json.loads(res.stdout)

    def test_retirement_fixture_iommufd_enabled(self):
        report = self._run_fixture(1)
        self.assertGreaterEqual(report["vfio_retirement_checks"], 20)

    def test_retirement_fixture_iommufd_disabled(self):
        report = self._run_fixture(0)
        self.assertGreaterEqual(report["vfio_retirement_checks"], 20)


if __name__ == "__main__":
    unittest.main()
