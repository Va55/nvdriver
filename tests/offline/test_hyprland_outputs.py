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
        self.slow, self.fast = "2560x1440@60.00Hz", "2560x1440@240.08Hz"

    def check_layout(self, monitors, expected=None, *, save_modes=False):
        with tempfile.TemporaryDirectory() as tmp:
            args = [sys.executable, str(CHECK)]
            if save_modes:
                args.append("--save-modes")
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

    def test_layout_matches_by_name_after_canvas_translation(self):
        baseline = [self.main, self.side]
        translated = [dict(output, x=output["x"] - 3000, y=output["y"] + 200)
                      for output in reversed(baseline)]
        result = self.check_layout(translated, baseline)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout), baseline)

        swapped = [dict(self.main, x=self.side["x"]), dict(self.side, x=self.main["x"])]
        result = self.check_layout(swapped, baseline)
        self.assertEqual(result.returncode, 1)
        self.assertIn("DP-1: expected x", result.stderr)
        self.assertEqual(result.stdout, "")

    def test_missing_or_inactive_output_does_not_publish_a_snapshot(self):
        baseline = [self.main, self.side]
        for monitors, diagnostic in (
            ([], "expected a nonempty array"),
            ([self.main], "expected outputs"),
            ([self.main, dict(self.side, disabled=True)], "HDMI-A-1: output not active"),
            ([self.main, dict(self.side, dpmsStatus=False)], "HDMI-A-1: output not active"),
            ([self.main, dict(self.side, name=self.main["name"])], "duplicate output name"),
        ):
            with self.subTest(monitors=monitors):
                result = self.check_layout(monitors, baseline)
                self.assertEqual(result.returncode, 1)
                self.assertIn(diagnostic, result.stderr)
                self.assertEqual(result.stdout, "")

    def test_malformed_color_fields_are_not_saved(self):
        for values in (dict(currentFormat=True), dict(colorManagementPreset="   ")):
            with self.subTest(values=values):
                result = self.check_layout([dict(self.main, **values)])
                self.assertEqual(result.returncode, 1)
                self.assertFalse(result.stdout)

    def test_idle_refresh_does_not_hide_loss_of_an_advertised_mode(self):
        baseline = [self.main, dict(self.side, availableModes=[self.slow, self.fast])]
        # Neither the right refresh at another resolution nor the mode on another output counts.
        moved = [dict(self.side, availableModes=[self.slow, "1920x1080@240.08Hz"]),
                 dict(self.main, availableModes=[self.fast])]
        result = self.check_layout(moved, baseline)
        self.assertEqual(result.returncode, 1)
        self.assertIn("HDMI-A-1", result.stderr)
        self.assertIn(self.fast, result.stderr)
        self.assertFalse(result.stdout)
        self.assertEqual(self.check_layout(baseline, baseline).returncode, 0)
        self.assertEqual(self.check_layout([self.main, self.side], baseline).returncode, 1)

    def test_mode_snapshots_are_opt_in_and_allow_new_modes(self):
        screen = dict(self.standard, x=0)
        source = [dict(screen, availableModes=[self.slow, self.fast, self.slow], serial="private")]
        legacy = self.check_layout(source)
        self.assertEqual(json.loads(legacy.stdout), [screen])
        self.assertEqual(self.check_layout([screen], [screen]).returncode, 0)
        snapshot = self.check_layout(source, save_modes=True)
        self.assertEqual(snapshot.returncode, 0, snapshot.stderr)
        saved = json.loads(snapshot.stdout)
        self.assertEqual(saved, [dict(screen, availableModes=sorted([self.slow, self.fast]))])
        more = [dict(screen, availableModes=[self.fast, self.slow, "2560x1440@120.00Hz"])]
        self.assertEqual(self.check_layout(more, saved).returncode, 0)
        self.assertEqual(self.check_layout([dict(screen, availableModes=[self.slow])], saved).returncode, 1)

    def test_requested_modes_must_be_present_and_usable(self):
        good = [dict(self.side, availableModes=[self.slow])]
        self.assertEqual(self.check_layout([self.side], save_modes=True).returncode, 1)
        for invalid in (None, [], self.slow, [True], [" "], [["invalid"]]):
            with self.subTest(invalid=invalid):
                bad = [dict(self.side, availableModes=invalid)]
                for result in (self.check_layout(bad, save_modes=True), self.check_layout(bad, good),
                               self.check_layout(good, bad)):
                    self.assertEqual(result.returncode, 1)
                    self.assertIn("HDMI-A-1", result.stderr)
                    self.assertIn("availableModes", result.stderr)
                    self.assertFalse(result.stdout)


if __name__ == "__main__":
    unittest.main()
