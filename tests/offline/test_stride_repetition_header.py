import csv
import io
from pathlib import Path
import runpy
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).resolve().parents[2] / "tools/compare_stride_sweeps.py"
load = runpy.run_path(str(SCRIPT))["load"]


class StrideRepetitionHeaderTests(unittest.TestCase):
    def test_bad_repetition_count_is_reported_before_reading_csv_rows(self):
        path = "captures/candidate.csv"
        for value in ("x", "0", "-1"):
            with (self.subTest(value=value),
                  patch("builtins.open", return_value=io.StringIO(f"# reps={value}\n")),
                  patch.object(csv, "DictReader") as reader,
                  self.assertRaisesRegex(ValueError, rf"captures/candidate\.csv: invalid reps='{value}'")):
                load(path)
            reader.assert_not_called()

    def test_valid_or_absent_count_still_loads(self):
        data = "section,span_bytes,stride_bytes,rep,mreads_per_s\nsweep,1024,64,0,10\n"
        for header in ("# reps=1\n", ""):
            with self.subTest(header=header), patch("builtins.open", return_value=io.StringIO(header + data)):
                self.assertEqual(load("captures/candidate.csv")[1], {(1024, 64): 10.0})
