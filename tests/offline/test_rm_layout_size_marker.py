from contextlib import redirect_stdout
import io
from pathlib import Path
import runpy
import sys
import unittest
from unittest.mock import patch


class LayoutSizeMarkerTests(unittest.TestCase):
    def test_identical_truncated_size_markers_do_not_match(self):
        script = Path(__file__).resolve().parents[2] / "tools/diff_rm_layouts.py"
        main = runpy.run_path(str(script))["main"]
        for marker, status, label in (
            ("/* total size (bytes): 8 */", 0, "same"),
            ("/* total size (bytes): 8", 1, "MISSING"),
            ("/* total size (bytes): */", 1, "MISSING"),
        ):
            with self.subTest(marker=marker), patch.object(
                sys, "argv", [script.name, "--root580", "older", "--root615", "newer"]
            ), patch.dict(
                main.__globals__, NUMBERS=[], KERNEL_TYPES=[("probe", "Example")],
                checkout_release=lambda root, *_: Path(root),
                collect=lambda *_: ({}, {"Example": marker}),
            ), redirect_stdout(io.StringIO()) as output:
                self.assertEqual(main(), status)
                self.assertIn(f"{label}  probe: Example", output.getvalue())
