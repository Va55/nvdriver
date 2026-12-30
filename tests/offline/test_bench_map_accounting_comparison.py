"""Check paired timing validation without building or running a benchmark."""
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import bench_map_accounting as bench


class BenchMapAccountingComparisonTests(unittest.TestCase):
    def test_incomplete_candidate_batch_is_not_compared(self):
        for count in (0, 10, 12):
            with self.subTest(count=count), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                (root / "ledger.rs").write_bytes(b"synthetic candidate")
                with (
                    mock.patch.object(sys, "argv", ["bench", "base", "--pairs", "1"]),
                    mock.patch.object(bench, "ROOT", root),
                    mock.patch.object(bench, "SOURCE", "ledger.rs"),
                    mock.patch.object(bench.os, "sched_getaffinity", return_value={0}, create=True),
                    mock.patch.object(bench.os, "sched_setaffinity", create=True),
                    mock.patch.object(bench, "run_in_process_group"),
                    mock.patch.object(bench.subprocess, "check_output",
                                      side_effect=["base\n", b"synthetic baseline", "1\n" * 11, "2\n" * count]),
                    mock.patch.object(bench.statistics, "median") as median,
                ):
                    with self.assertRaisesRegex(
                        SystemExit, f"candidate, records=1, mode=refund, pair=1: expected 11 timed batches, got {count}"
                    ):
                        bench.main()
                median.assert_not_called()

    def test_zero_pairs_rejected_before_starting_any_process(self):
        with (
            mock.patch.object(sys, "argv", ["bench", "base", "--pairs", "0"]),
            mock.patch.object(bench.subprocess, "check_output") as run,
        ):
            with self.assertRaises(SystemExit) as error:
                bench.main()
        self.assertEqual(error.exception.code, 2)
        run.assert_not_called()
