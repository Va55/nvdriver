"""Verify that reversing synthetic release inputs reverses one-sided rows."""

import contextlib
import io
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import diff_uvm_ioctls as diff  # noqa: E402


class UvmDiffDirectionTest(unittest.TestCase):
    def test_swapping_inputs_swaps_side_labels_but_keeps_command_layouts(self):
        releases = {
            "left": ({"UVM_LEFT": "8"}, {"UVM_LEFT_PARAMS": "int left_field;"}),
            "right": ({"UVM_RIGHT": "9"}, {"UVM_RIGHT_PARAMS": "int right_field;"}),
        }
        for baseline, candidate, left_label, right_label in (
            ("left", "right", "only580", "only615"),
            ("right", "left", "only615", "only580"),
        ):
            argv = ["diff", "--root580", baseline, "--root615", candidate,
                    "--show", "UVM_LEFT", "UVM_RIGHT"]
            with (
                self.subTest(baseline=baseline),
                patch.object(diff, "checkout_release", side_effect=lambda root, *_: Path(root)),
                patch.object(diff, "collect", side_effect=lambda root, *_: releases[root.name]),
                patch.object(sys, "argv", argv),
                contextlib.redirect_stdout(io.StringIO()) as output,
            ):
                self.assertEqual(diff.main(), 1)
                self.assertEqual(output.getvalue().splitlines(), [
                    f"{left_label} 0x00000008 UVM_LEFT",
                    "        int left_field;",
                    f"{right_label} 0x00000009 UVM_RIGHT",
                    "        int right_field;",
                    "2 difference(s)",
                ])
