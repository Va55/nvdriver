"""Check the dedicated firmware workflow's path filters without running it."""
from pathlib import Path
import re
import unittest

import yaml


def github_glob_matches(pattern, path):
    """Match a workflow path filter the way GitHub does: `*` stays in one segment, `**` crosses them."""
    regex = ""
    i = 0
    while i < len(pattern):
        if pattern.startswith("**", i):
            regex += ".*"
            i += 2
        elif pattern[i] == "*":
            regex += "[^/]*"
            i += 1
        else:
            regex += re.escape(pattern[i])
            i += 1
    return re.fullmatch(regex, path) is not None


class GspFirmwareWorkflowTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        workflow = Path(__file__).resolve().parents[2] / ".github/workflows/gsp-firmware.yml"
        cls.workflow = yaml.load(workflow.read_text(), Loader=yaml.BaseLoader)

    def test_runs_the_unfiltered_firmware_store_suite(self):
        steps = self.workflow["jobs"]["firmware-store"]["steps"]
        # A class or method selector can silently drop the root-owned fixture group.
        commands = [step["run"].strip() for step in steps if "run" in step]
        self.assertIn("python3 tests/offline/test_gsp_firmware_store.py", commands)

    def test_single_star_does_not_cross_directories(self):
        fixture = "tests/firmware-store/request.c"
        moved_inside = "tests/firmware-store/renamed/request.c"
        self.assertTrue(github_glob_matches("tests/firmware-store/*", fixture))
        self.assertFalse(github_glob_matches("tests/firmware-store/*", moved_inside))

    def test_fixture_deletion_and_rename_paths_select_firmware_tests(self):
        triggers = self.workflow["on"]
        fixture = "tests/firmware-store/request.c"
        moved_inside = "tests/firmware-store/renamed/request.c"
        moved_outside = "tests/renamed/request.c"
        for trigger in ("pull_request", "push"):
            filters = triggers[trigger]["paths"]
            for paths in ([fixture], [moved_inside], [fixture, moved_outside]):
                with self.subTest(trigger=trigger, paths=paths):
                    # The checked patterns are literals or recursive directory globs.
                    self.assertTrue(any(
                        github_glob_matches(pattern, path) for path in paths for pattern in filters
                    ))
