# SPDX-License-Identifier: MIT
"""Synthetic compute capability tests for the benchmark share helpers."""

from pathlib import Path
import sys
import unittest

TOOLS_DIR = Path(__file__).resolve().parents[2] / "tools"
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

from driver_bench_share import architecture, capability  # noqa: E402


class BenchShareCapabilityTests(unittest.TestCase):
    def test_two_digit_major_is_preserved_and_maps_to_architecture(self):
        for value, expected in (
            ([10, 0], "blackwell"),
            ([11, 0], "blackwell"),
            ([12, 1], "blackwell"),
            ([13, 0], "unknown"),
        ):
            with self.subTest(value=value):
                self.assertEqual(capability(value), value)
                self.assertEqual(architecture({"compute_capability": value}), expected)

    def test_missing_or_incomplete_capability_is_unknown(self):
        for driver in ({}, {"compute_capability": None}, {"compute_capability": [12]}):
            with self.subTest(driver=driver):
                self.assertIsNone(capability(driver.get("compute_capability")))
                self.assertEqual(architecture(driver), "unknown")

    def test_valid_reported_architecture_without_capability(self):
        self.assertEqual(architecture({"architecture": "blackwell"}), "blackwell")
        self.assertEqual(architecture({"architecture": "unrecognized"}), "unknown")


if __name__ == "__main__":
    unittest.main()
