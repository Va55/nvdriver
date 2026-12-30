import contextlib
import io
from pathlib import Path
import runpy
import sys
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).resolve().parents[2] / "tools" / "bench_hardware_index.py"


class BenchHardwareIndexCliTests(unittest.TestCase):
    def test_nonpositive_pairs_are_rejected_before_starting_work(self):
        for pairs in ("0", "-1"):
            with self.subTest(pairs=pairs), \
                    patch.object(sys, "argv", [str(SCRIPT), "synthetic-base", "--pairs", pairs]), \
                    patch("subprocess.check_output") as subprocess_call, \
                    contextlib.redirect_stderr(io.StringIO()) as stderr:
                with self.assertRaises(SystemExit) as error:
                    runpy.run_path(str(SCRIPT), run_name="__main__")
                self.assertEqual(error.exception.code, 2)
                self.assertIn("--pairs must be at least 1", stderr.getvalue())
                subprocess_call.assert_not_called()


if __name__ == "__main__":
    unittest.main()
