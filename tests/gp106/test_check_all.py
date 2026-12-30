"""Check how `tools/gp106/check.sh all` reports missing oracle prerequisites.

Nothing here runs an oracle: the interpreters are stand-ins that only answer the
two prerequisite probes, so the test needs neither Unicorn nor the original object.
"""

import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]

NO_MODULES = "#!/bin/sh\nexit 1\n"
NO_BINARY = """#!/bin/sh
case "$2" in
    "import unicorn, elftools") exit 0 ;;
    *) echo /nonexistent/nv-kernel.o_binary; exit 1 ;;
esac
"""


class CheckAllPrerequisiteTests(unittest.TestCase):
    def run_all(self, interpreter_text):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        interpreter = Path(work.name) / "python"
        interpreter.write_text(interpreter_text, encoding="utf-8")
        interpreter.chmod(0o755)
        return subprocess.run(
            ["bash", str(ROOT / "tools/gp106/check.sh"), "all"],
            env=dict(os.environ, REA_PYTHON=str(interpreter)),
            capture_output=True,
            text=True,
            check=False,
            timeout=60,
        )

    def test_missing_python_modules_exit_2(self):
        result = self.run_all(NO_MODULES)
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("SKIP: ", result.stderr)
        self.assertIn("Unicorn and pyelftools", result.stderr)
        self.assertNotIn("== gp106", result.stdout)

    def test_missing_original_object_exit_2(self):
        result = self.run_all(NO_BINARY)
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("SKIP: reference 580.178.04 object not found at /nonexistent/nv-kernel.o_binary", result.stderr)
        self.assertNotIn("== gp106", result.stdout)

    def test_usage_lists_all_and_every_area(self):
        result = subprocess.run(
            ["bash", str(ROOT / "tools/gp106/check.sh"), "no-such-area"],
            capture_output=True,
            text=True,
            check=False,
            timeout=60,
        )
        self.assertEqual(result.returncode, 2)
        self.assertIn("{all|memory|legacy|", result.stderr)
        self.assertIn("|pte-policy|bar2|mclk}", result.stderr)


if __name__ == "__main__":
    unittest.main()
