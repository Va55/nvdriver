#!/usr/bin/env python3
"""The release the Ada trial boots (GSP_RM): 580, or any compiled-in driver profile."""
from pathlib import Path
import re
import shlex
import subprocess
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "tools/ada_single_gpu_trial.sh"
DESKTOP = ROOT / "tools/desktop_release.sh"
PROFILE_DIR = ROOT / "src/nvidia/src/profile"


def trial_release_function():
    return re.search(r"(?ms)^trial_release\(\) \{.*?^\}", SCRIPT.read_text()).group()


class TestAdaTrialRelease(unittest.TestCase):
    def run_release(self, gsp_rm, profiles=None):
        """Runs trial_release GSP_RM; with PROFILES, the compiled-in profiles are those releases, else the tree's."""
        if profiles is None:
            prelude = f". {shlex.quote(str(DESKTOP))}\n"
        else:
            listing = "".join(f"{r}\n" for r in profiles)
            prelude = (
                f"nv_rs_profile_releases() {{ printf '%s' '{listing}'; }}\n"
                'nv_rs_is_profile_release() { grep -Fxq -- "$1" <<< "$(nv_rs_profile_releases)"; }\n'
            )
        script = (
            "set -u\nNV_VER=580.178.04\n" + prelude + trial_release_function()
            + '\ntrial_release "$1" || exit 1\necho "$TRIAL_REL $TRIAL_FORM"\n'
        )
        return subprocess.run(["bash", "-c", script, "trial", gsp_rm],
                              capture_output=True, text=True, check=False, timeout=60)

    def assert_release(self, gsp_rm, expected, profiles=None):
        r = self.run_release(gsp_rm, profiles)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(r.stdout.strip(), expected)

    def assert_refused(self, gsp_rm, profiles=None):
        r = self.run_release(gsp_rm, profiles)
        self.assertNotEqual(r.returncode, 0, r.stdout)
        self.assertIn("ABORT: GSP_RM", r.stderr)

    def test_580_is_the_reference_release(self):
        for value in ("580", "580.178.04"):
            self.assert_release(value, "580.178.04 580", profiles=["615.71.09"])

    def test_exact_profile_release(self):
        profiles = ["615.71.09", "620.85.02", "621.73.03"]
        for rel in profiles:
            self.assert_release(rel, f"{rel} {rel.split('.')[0]}", profiles=profiles)

    def test_major_names_its_only_profile(self):
        self.assert_release("615", "615.71.09 615", profiles=["615.71.09", "620.85.02"])

    def test_major_with_two_profiles_is_refused(self):
        r = self.run_release("620", profiles=["620.73.04", "620.85.02"])
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("names 2 compiled-in driver profiles (620.73.04 620.85.02)", r.stderr)

    def test_unknown_major_lists_the_profiles(self):
        r = self.run_release("622", profiles=["615.71.09", "620.85.02"])
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("names 0 compiled-in driver profiles (none)", r.stderr)
        self.assertIn("(compiled in: 615.71.09 620.85.02)", r.stderr)

    def test_release_without_profile_is_refused(self):
        for value in ("580.196.07", "615.71.10", "622", "615.71", "abc", ""):
            self.assert_refused(value, profiles=["615.71.09"])

    def test_every_profile_of_the_tree(self):
        """Every profile file of the checkout boots by its exact release, through the real registry reader."""
        releases = sorted(
            f.stem[1:].replace("_", ".")
            for f in PROFILE_DIR.glob("v*_*_*.rs")
            if re.fullmatch(r"v\d+_\d+_\d+", f.stem)
        )
        self.assertTrue(releases)
        for rel in releases:
            self.assert_release(rel, f"{rel} {rel.split('.')[0]}")


if __name__ == "__main__":
    unittest.main()
