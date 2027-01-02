"""Runs the tests of the GSP-RM log tools, which stand beside them in tools/, with the offline suite."""
import pathlib
import subprocess
import sys
import unittest

TOOLS = pathlib.Path(__file__).resolve().parents[2] / "tools"


class GspLogTools(unittest.TestCase):
    def check(self, name):
        r = subprocess.run([sys.executable, TOOLS / name], capture_output=True, text=True, timeout=300)
        self.assertEqual(r.returncode, 0, r.stderr)

    def test_decoder(self):
        self.check("test_gsp_log_decode.py")


if __name__ == "__main__":
    unittest.main()
