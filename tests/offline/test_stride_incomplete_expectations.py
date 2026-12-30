import contextlib
import io
from pathlib import Path
import runpy
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[2] / "tools/compare_stride_sweeps.py"
main = runpy.run_path(str(SCRIPT))["main"]


class IncompleteSweepTests(unittest.TestCase):
    def test_partial_runs_are_diagnostic_only_even_with_matching_points(self):
        data = "section,span_bytes,stride_bytes,mreads_per_s\nsweep,1024,64,1\n"
        with tempfile.TemporaryDirectory() as tmp:
            a, b = (Path(tmp) / name for name in ("a.csv", "b.csv"))
            a.write_text(data + "# complete=1\n")
            b.write_text(data + "# complete=0\n")
            for left, right in ((a, b), (b, a), (b, b)):
                for flags in ([], ["--expect-min-ratio", "1"], ["--expect-within", "1:1"]):
                    with self.subTest(left=left.name, right=right.name, flags=flags):
                        with contextlib.redirect_stdout(io.StringIO()) as output:
                            self.assertEqual(main([str(left), str(right), *flags]), int(bool(flags)))
                        self.assertIn("note: at least one run did not complete", output.getvalue())
                        if flags:
                            self.assertIn("EXPECTATION FAILED: at least one run did not complete",
                                          output.getvalue())
            for flags in (["--expect-min-ratio", "1"], ["--expect-within", "1:1"]):
                with contextlib.redirect_stdout(io.StringIO()):
                    self.assertEqual(main([str(a), str(a), *flags]), 0)
