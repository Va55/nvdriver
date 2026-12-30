import contextlib
import io
from pathlib import Path
import runpy
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[2] / "tools/compare_stride_sweeps.py"
main = runpy.run_path(str(SCRIPT))["main"]


class RatioRangeTests(unittest.TestCase):
    def test_minimum_ratio_uses_unrounded_value_and_requires_finite_threshold(self):
        with tempfile.TemporaryDirectory() as tmp:
            a, b = (Path(tmp) / name for name in ("a.csv", "b.csv"))
            for path, rate in ((a, "2"), (b, "1.4999999999999998")):
                path.write_text("section,span_bytes,stride_bytes,rep,mreads_per_s\n"
                                f"sweep,1024,64,0,{rate}\n")
            with contextlib.redirect_stdout(io.StringIO()) as stdout:
                self.assertEqual(main([str(a), str(b), "--expect-min-ratio", "0.75"]), 1)
            self.assertIn(
                "EXPECTATION FAILED: B/A 0.7499999999999999 at span 1 KiB, stride 64 B is below 0.75",
                stdout.getvalue(),
            )

            for threshold in ("nan", "inf", "-inf"):
                with self.subTest(threshold=threshold), contextlib.redirect_stderr(io.StringIO()) as stderr:
                    with self.assertRaises(SystemExit) as error:
                        main([str(a), str(b), f"--expect-min-ratio={threshold}"])
                    self.assertEqual(error.exception.code, 2)
                    self.assertIn("--expect-min-ratio must be finite", stderr.getvalue())

    def test_large_finite_ratios_have_finite_median(self):
        header = "# reps=2\nsection,span_bytes,stride_bytes,rep,mreads_per_s\n"
        with tempfile.TemporaryDirectory() as tmp:
            a, b = (Path(tmp) / name for name in ("a.csv", "b.csv"))
            for path, rates in ((a, ("1", "1")), (b, ("1e308", "1.6e308"))):
                path.write_text(header + "".join(
                    f"sweep,{span},64,{rep},{rate}\n"
                    for span, rate in zip((1024, 2048), rates, strict=True)
                    for rep in (0, 1)
                ))
            with contextlib.redirect_stdout(io.StringIO()) as stdout:
                self.assertEqual(main([str(a), str(b), "--expect-min-ratio", "1"]), 0)
        self.assertIn(f"B/A median {1.3e308:.4f},", stdout.getvalue())

    def test_unrepresentable_ratio_is_rejected_before_reporting(self):
        for rate_a, rate_b in (("1e-300", "1e300"), ("1e300", "1e-300")):
            with self.subTest(a=rate_a, b=rate_b), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                a, b, csv_out = (root / name for name in ("a.csv", "b.csv", "report.csv"))
                for path, rate in ((a, rate_a), (b, rate_b)):
                    path.write_text(
                        "# reps=1\nsection,span_bytes,stride_bytes,rep,mreads_per_s\n"
                        f"sweep,1024,64,0,{rate}\n"
                    )
                stdout, stderr = io.StringIO(), io.StringIO()
                with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
                    self.assertEqual(main([str(a), str(b), "--csv", str(csv_out),
                                           "--expect-min-ratio", "1"]), 2)
                self.assertIn("B/A ratio out of range", stderr.getvalue())
                self.assertEqual(stdout.getvalue(), "")
                self.assertFalse(csv_out.exists())
