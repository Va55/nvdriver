"""Comparison checks using synthetic samples only."""
import importlib.util
from pathlib import Path
import unittest

SCRIPT = Path(__file__).resolve().parents[2] / "tools/bench_uvm_cached_prefix.py"
SPEC = importlib.util.spec_from_file_location("bench_uvm_cached_prefix", SCRIPT)
BENCH = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(BENCH)


class CachedPrefixComparisonTests(unittest.TestCase):
    def test_alternating_execution_preserves_side_assignment(self):
        calls = []

        def sample(mode, side):
            calls.append((mode, side))
            return {"ns": [len(calls)] * 3, "locks": 2 if side == "baseline" else 1}

        case = BENCH.collect_case("warm", 2, sample)
        self.assertEqual(calls, [
            ("warm", "baseline"), ("warm", "candidate"),
            ("warm", "candidate"), ("warm", "baseline"),
        ])
        self.assertEqual(case, {
            "mode": "warm", "locks": {"baseline": 2, "candidate": 1},
            "pairs": [
                {"baseline": [1] * 3, "candidate": [2] * 3},
                {"baseline": [4] * 3, "candidate": [3] * 3},
            ],
        })

    def test_incomplete_or_invalid_timing_series_is_rejected(self):
        for timings in ([], [1, 2], [1, 2, 3, 4], [1, 2, float("nan")], [1, 2, 0]):
            with self.subTest(timings=timings), self.assertRaisesRegex(ValueError, "warm pair 2 candidate"):
                samples = iter([[1] * 3, [1] * 3, timings])
                BENCH.collect_case("warm", 2, lambda *_: {"ns": next(samples), "locks": 1})

    def test_later_sample_cannot_overwrite_the_reported_lock_count(self):
        locks = iter([2, 1, 3, 2])
        with self.assertRaisesRegex(ValueError, "warm pair 2 candidate.*lock count changed"):
            BENCH.collect_case("warm", 2, lambda *_: {"ns": [1] * 3, "locks": next(locks)})
