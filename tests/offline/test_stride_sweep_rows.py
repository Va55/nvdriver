import contextlib
import io
from pathlib import Path
import runpy
import tempfile
import unittest


main = runpy.run_path(str(Path(__file__).resolve().parents[2] /
                          "tools/compare_stride_sweeps.py"))["main"]


class SweepRowsTests(unittest.TestCase):
    def test_bad_span_is_not_discarded_as_a_summary(self):
        data = "section,span_bytes,stride_bytes,mreads_per_s\nsweep,1024,64,1\n"
        with tempfile.TemporaryDirectory() as tmp:
            a, b = (Path(tmp) / name for name in ("a.csv", "b.csv"))
            a.write_text(data)
            b.write_text(data + "sweep, median Mreads/s (rows: span, columns: stride)\n")
            with contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(main([str(a), str(b)]), 0)
            b.write_text(data + "sweep,broken,64,1\n")
            with contextlib.redirect_stdout(io.StringIO()) as out, contextlib.redirect_stderr(io.StringIO()) as err:
                self.assertEqual(main([str(a), str(b)]), 2)
            self.assertEqual(out.getvalue(), "")
            self.assertIn(f"{b}: invalid sweep span 'broken'", err.getvalue())
