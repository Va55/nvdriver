import contextlib
import io
from pathlib import Path
import runpy
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[2] / "tools/compare_stride_sweeps.py"
main = runpy.run_path(str(SCRIPT))["main"]


class ExpectedCountTests(unittest.TestCase):
    def test_negative_required_count_is_an_input_error(self):
        with tempfile.TemporaryDirectory() as tmp:
            a, b = (Path(tmp) / name for name in ("a.csv", "b.csv"))
            for path, rate in ((a, 1), (b, 2)):
                path.write_text("section,span_bytes,stride_bytes,mreads_per_s\n"
                                f"sweep,1024,64,{rate}\n")
            with contextlib.redirect_stderr(io.StringIO()) as stderr:
                with self.assertRaises(SystemExit) as result:
                    main([str(a), str(b), "--expect-within=1:-1"])
            self.assertEqual(result.exception.code, 2)
            self.assertIn("COUNT must be nonnegative", stderr.getvalue())
            with contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(main([str(a), str(b), "--expect-within=1:0"]), 0)
                self.assertEqual(main([str(a), str(b), "--expect-within=1:1"]), 1)
