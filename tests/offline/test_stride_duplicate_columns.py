from pathlib import Path
import runpy
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[2] / "tools/compare_stride_sweeps.py"
load = runpy.run_path(str(SCRIPT))["load"]


class SweepHeaderTests(unittest.TestCase):
    def test_duplicate_rate_column_cannot_overwrite_measurement(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "sweep.csv"
            path.write_text(
                "section,span_bytes,stride_bytes,rep,mreads_per_s,mreads_per_s\n"
                "sweep,1024,64,0,1,9\n"
            )
            with self.assertRaisesRegex(ValueError, "duplicate CSV column names"):
                load(path)
