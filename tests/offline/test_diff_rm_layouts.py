"""Exercise the layout comparator without external headers or probe binaries."""

import io
from contextlib import redirect_stdout
from pathlib import Path
import sys
import unittest
from unittest.mock import patch


with patch.object(sys, "path", [str(Path(__file__).resolve().parents[2] / "tools"), *sys.path]):
    import diff_rm_layouts


class TestDiffRmLayouts(unittest.TestCase):
    def test_equal_size_does_not_hide_a_missing_or_moved_field(self):
        baseline = (
            "type = struct {\n"
            "/* 0 | 4 */ unsigned int flags;\n"
            "/* total size (bytes): 8 */"
        )
        for other, status, label in (
            (baseline, 0, "same"),
            (baseline.replace("0 | 4", "4 | 4"), 1, "DIFF"),
            (baseline.replace("/* 0 | 4 */ unsigned int flags;\n", ""), 1, "DIFF"),
            (None, 1, "MISSING"),
        ):
            with self.subTest(other=other):
                second = {} if other is None else {"Example": other}
                output = io.StringIO()
                with (
                    patch.object(sys, "argv", ["diff_rm_layouts.py", "--root580", "a", "--root615", "b"]),
                    patch.object(diff_rm_layouts, "KERNEL_TYPES", [("probe", "Example")]),
                    patch.object(diff_rm_layouts, "TYPES", []),
                    patch.object(diff_rm_layouts, "NUMBERS", []),
                    patch.object(diff_rm_layouts, "checkout_release", side_effect=[Path("a"), Path("b")]),
                    patch.object(diff_rm_layouts, "collect", side_effect=[({}, {"Example": baseline}), ({}, second)]),
                    redirect_stdout(output),
                ):
                    self.assertEqual(diff_rm_layouts.main(), status)
                self.assertIn(f"{label}  probe: Example", output.getvalue())
