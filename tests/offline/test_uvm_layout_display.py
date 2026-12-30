"""Exercise UVM comparison and route diagnostics with synthetic inputs."""
import contextlib
import io
from pathlib import Path
import sys
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import diff_uvm_ioctls as diff


class LayoutDisplayTest(unittest.TestCase):
    def test_show_uses_the_release_that_defines_the_command(self):
        older = ({"UVM_REMOVED": "4", "UVM_SHARED": "5"},
                 {"UVM_REMOVED_PARAMS": "int removed_field;", "UVM_SHARED_PARAMS": "int shared_field;"})
        newer = ({"UVM_NEW": "6", "UVM_SHARED": "5"},
                 {"UVM_NEW_PARAMS": "int new_field;", "UVM_SHARED_PARAMS": "int shared_field;"})
        for requested, shown, hidden in (("UVM_REMOVED", "removed_field", "new_field"),
                                         ("UVM_NEW", "new_field", "removed_field"),
                                         ("UVM_SHARED", "shared_field", "new_field")):
            with (
                self.subTest(requested=requested),
                mock.patch.object(diff, "checkout_release", side_effect=lambda root, *_: Path(root)),
                mock.patch.object(diff, "collect", side_effect=[older, newer]),
                mock.patch.object(sys, "argv", ["diff", "--root580", "older", "--root615", "newer",
                                                "--show", requested]),
                contextlib.redirect_stdout(io.StringIO()) as output,
            ):
                self.assertEqual(diff.main(), 1)
                self.assertIn(shown, output.getvalue())
                self.assertNotIn(hidden, output.getvalue())

    def test_check_rust_reports_missing_changed_and_duplicate_routes(self):
        baseline = """
pub const ROUTES: [Route; 1] = [route(0x1, "legacy", 8, 4, handler)];
pub const EXT_ROUTES: [Route; 1] = [route(0x1, "extension", 8, 4, handler)];
"""
        profile = """
pub const UVM_ROUTES: [Route; 2] = [
    route(0x1, "first", 16, 8, handler),
    route(0x1, "shadow", 8, 4, handler),
];
removed: &[],
"""
        newer = {"UVM_SHARED": "1", "UVM_NEW": "2"}
        layout = "/* 4 | 4 */ NV_STATUS rmStatus;\n/* total size (bytes): 8 */"
        layouts = {f"{name}_PARAMS": layout for name in newer}
        with (
            mock.patch.object(Path, "is_file", return_value=True),
            mock.patch.object(Path, "read_text", side_effect=[baseline, profile]),
            contextlib.redirect_stdout(io.StringIO()) as output,
        ):
            self.assertEqual(diff.check_rust({"UVM_SHARED": "1"}, newer, layouts, "615.71.09"), 1)
        report = output.getvalue()
        self.assertIn("EXT_ROUTES: duplicate route 0x1: legacy and extension", report)
        self.assertIn("UVM_ROUTES: duplicate route 0x1: first and shadow", report)
        self.assertIn("first 0x1: route (0x10, 0x8) != 615 (0x8, 0x4)", report)
        self.assertIn("UVM_NEW 0x2: a 615 command without a route", report)
