from pathlib import Path
import runpy
import unittest


SCRIPT = Path(__file__).resolve().parents[2] / "tools/compare_stride_sweeps.py"
scale_ratio = runpy.run_path(str(SCRIPT))["scale_ratio"]


class ClockScalingTests(unittest.TestCase):
    def test_equal_clocks_preserve_ratio_at_float_extremes(self):
        self.assertEqual(scale_ratio(1e307, 1000.0, 1000.0), 1e307)
        self.assertEqual(scale_ratio(1e-310, 1e-20, 1e-20), 1e-310)

    def test_differing_clocks_still_scale_the_ratio(self):
        self.assertEqual(scale_ratio(0.75, 1200.0, 900.0), 1.0)
