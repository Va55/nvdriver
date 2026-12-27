# SPDX-License-Identifier: MIT
"""Offline tests for the dmesg window boundary used by the scanout gate."""
from __future__ import annotations

import os
import subprocess
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
AWK = REPO / "tools" / "dmesg-window.awk"


class TestDmesgWindow(unittest.TestCase):
    def window(self, lines: list[str], anchor: str) -> subprocess.CompletedProcess[str]:
        env = dict(os.environ, LOG_ANCHOR=anchor)
        return subprocess.run(
            ["awk", "-f", str(AWK)],
            input="\n".join(lines) + "\n",
            capture_output=True,
            text=True,
            env=env,
            check=False,
            timeout=60,
        )

    def test_missing_anchor_is_incomplete(self):
        proc = self.window(["one", "two"], "absent")
        self.assertEqual(proc.returncode, 3, proc.stderr)
        self.assertEqual(proc.stdout, "")

    def test_anchor_with_backslashes_matches_literally(self):
        # awk -v would turn \t into a tab and \\ into a single backslash here.
        anchor = r"kernel: path C:\trace\tmp"
        proc = self.window(["before", anchor, "after-1", "after-2"], anchor)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(proc.stdout, "after-1\nafter-2\n")

    def test_first_occurrence_is_the_boundary(self):
        anchor = "same line"
        proc = self.window(["before", anchor, "after-first", anchor, "after-second"], anchor)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(proc.stdout, f"after-first\n{anchor}\nafter-second\n")


if __name__ == "__main__":
    unittest.main()
