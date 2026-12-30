import contextlib
import csv
import io
from pathlib import Path
import runpy
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[2] / "tools/compare_stride_sweeps.py"
main = runpy.run_path(str(SCRIPT))["main"]


class CSVPrecisionTests(unittest.TestCase):
    def test_numeric_consumer_preserves_ratios_above_export_cutoff(self):
        rates = (0.25, 15.000001)
        with tempfile.TemporaryDirectory() as tmp:
            a, b, out = (Path(tmp) / name for name in ("a.csv", "b.csv", "out.csv"))
            for path, rate in zip((a, b), rates, strict=True):
                path.write_text("# reps=1\nsection,span_bytes,stride_bytes,rep,mreads_per_s\n"
                                f"sweep,1024,64,0,{rate}\n")
            with contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(main([str(a), str(b), "--csv", str(out)]), 0)
            with out.open(newline="") as stream:
                row, = csv.DictReader(stream)
        self.assertEqual(float(row["a_mreads_per_s"]), rates[0])
        self.assertEqual(float(row["b_mreads_per_s"]), rates[1])
        ratio = float(row["b_over_a"])
        self.assertEqual(ratio, rates[1] / rates[0])
        self.assertGreater(ratio, 60)
