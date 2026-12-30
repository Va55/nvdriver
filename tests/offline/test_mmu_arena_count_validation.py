"""Synthetic count validation; the benchmark is never run."""
import importlib.util
from pathlib import Path
import unittest

SCRIPT = Path(__file__).resolve().parents[2] / "tools/bench_mmu_arena_zero.py"
SPEC = importlib.util.spec_from_file_location("bench_mmu_arena_zero", SCRIPT)
BENCH = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(BENCH)


class CountValidationTests(unittest.TestCase):
    def test_inconsistent_singleton_counts_are_rejected(self):
        for counts in ((0, 0, 0), (-1, 4096, 1), (64, 4095, 1),
                       (1, 4097, 1), (True, 4096, 1), (1, 4096, 1.0)):
            with self.subTest(counts=counts), self.assertRaises(ValueError):
                BENCH.validated_counts({counts})

    def test_write_reduction_alone_does_not_make_impossible_counts_valid(self):
        for byte_count, candidate_writes in ((8191, 2), (8192, 1)):
            baseline = dict(tables=2, bytes=byte_count, writes=candidate_writes + 126)
            candidate = dict(baseline, writes=candidate_writes)
            with self.subTest(candidate=candidate), self.assertRaises(ValueError):
                BENCH.validate_reduction(baseline, candidate)

    def test_exact_page_boundary_and_additional_writes_are_valid(self):
        for byte_count, candidate_writes in ((8192, 2), (8200, 3)):
            counts = (candidate_writes, byte_count, 2)
            self.assertEqual(BENCH.validated_counts({counts}), counts)
            candidate = dict(tables=2, bytes=byte_count, writes=candidate_writes)
            BENCH.validate_reduction(dict(candidate, writes=candidate_writes + 126), candidate)
