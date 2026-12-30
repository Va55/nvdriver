import runpy
import unittest
from pathlib import Path


TOOL = Path(__file__).resolve().parents[2] / "tools/bench_fifo_bitmap.py"
parse_samples = runpy.run_path(str(TOOL))["parse_samples"]


class FifoBitmapTests(unittest.TestCase):
    def test_requires_a_complete_finite_batch(self):
        self.assertEqual(parse_samples("2.5\n" * 11), [2.5] * 11)
        for output in ("", "2.5\n" * 10, "2.5\n" * 12,
                       *("2.5\n" * 10 + value for value in ("nan", "inf", "0", "-1", "invalid"))):
            with self.subTest(output=output), self.assertRaises(ValueError):
                parse_samples(output)
