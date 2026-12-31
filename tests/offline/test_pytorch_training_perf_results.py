import unittest

from tools.pytorch_training_perf import timing_metrics


class TrainingTimingTests(unittest.TestCase):
    def test_valid_timing_reports_tokens_per_second_and_ms_per_update(self):
        self.assertEqual(timing_metrics(0.25, 100, 2), (400.0, 125.0))

    def test_invalid_or_overflowing_timing_omits_both_metrics(self):
        for elapsed in (None, 0.0, -1.0, float("nan"), float("inf"), 5e-324, 1e308):
            with self.subTest(elapsed=elapsed):
                self.assertEqual(timing_metrics(elapsed, 100, 2), (None, None))
