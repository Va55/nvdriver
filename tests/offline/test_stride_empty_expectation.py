import contextlib
import io
from pathlib import Path
import runpy
import unittest


SCRIPT = Path(__file__).resolve().parents[2] / "tools/compare_stride_sweeps.py"
main = runpy.run_path(str(SCRIPT))["main"]


class EmptyExpectationTests(unittest.TestCase):
    def test_explicit_empty_expectation_is_a_cli_error(self):
        with contextlib.redirect_stderr(io.StringIO()) as stderr:
            with self.assertRaises(SystemExit) as error:
                main(["unused-a.csv", "unused-b.csv", "--expect-within="])
        self.assertEqual(error.exception.code, 2)
        self.assertIn("--expect-within takes PCT:COUNT", stderr.getvalue())
