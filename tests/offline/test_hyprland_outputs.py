"""Compare Hyprland output snapshots without a compositor or GPU."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


CHECK = Path(__file__).resolve().parents[2] / "tools/check_hyprland_outputs.py"


class HyprlandOutputTests(unittest.TestCase):
    def setUp(self):
        self.main = dict(name="DP-1", width=2560, height=1440, refreshRate=239.98,
                         x=0, y=0, transform=0, scale=1, disabled=False, dpmsStatus=True)
        self.side = dict(self.main, name="HDMI-A-1", x=2560, transform=1, refreshRate=60)
        self.deep = dict(self.main, currentFormat="XBGR2101010", colorManagementPreset="srgb")
        self.standard = dict(self.side, currentFormat="XRGB8888", colorManagementPreset="srgb")

    def check_layout(self, monitors, expected=None):
        with tempfile.TemporaryDirectory() as tmp:
            args = [sys.executable, str(CHECK)]
            if expected is not None:
                baseline = Path(tmp) / "baseline.json"
                baseline.write_text(json.dumps(expected))
                args.extend(["--expect", str(baseline)])
            return subprocess.run(
                args, input=json.dumps(monitors), capture_output=True, text=True, check=False, timeout=10
            )

    def test_round_trip_preserves_only_the_requested_output_properties(self):
        snapshot = self.check_layout([self.standard, dict(self.deep, serial="private", activeWorkspace={"id": 5})])
        self.assertEqual(snapshot.returncode, 0, snapshot.stderr)
        self.assertEqual(json.loads(snapshot.stdout), [self.deep, self.standard])
        # Snapshots from older versions impose no color requirements.
        legacy = self.check_layout([self.deep, self.standard], [self.main, self.side])
        self.assertEqual(legacy.returncode, 0, legacy.stderr)

    def test_color_is_checked_on_the_output_that_reported_it(self):
        baseline = [self.deep, self.standard]
        for actual, field in (
            (dict(self.deep, currentFormat="XRGB8888"), "currentFormat"),
            (dict(self.deep, colorManagementPreset="wide"), "colorManagementPreset"),
            (dict(self.main, currentFormat="XBGR2101010"), "colorManagementPreset"),
            (dict(self.main, colorManagementPreset="srgb"), "currentFormat"),
        ):
            with self.subTest(actual=actual):
                result = self.check_layout([self.standard, actual], baseline)
                self.assertEqual(result.returncode, 1)
                self.assertIn("DP-1", result.stderr)
                self.assertIn(field, result.stderr)
        matched = self.check_layout([self.standard, self.deep], [self.side, self.deep])
        self.assertEqual(matched.returncode, 0, matched.stderr)

    def test_malformed_color_fields_are_not_saved(self):
        for values in (dict(currentFormat=True), dict(colorManagementPreset="   ")):
            with self.subTest(values=values):
                result = self.check_layout([dict(self.main, **values)])
                self.assertEqual(result.returncode, 1)
                self.assertFalse(result.stdout)


if __name__ == "__main__":
    unittest.main()
