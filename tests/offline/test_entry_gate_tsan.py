# SPDX-License-Identifier: MIT
"""Run the entry-gate script with a stub compiler, probe and fixtures."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[2] / "tools/test_entry_gate.sh"
FATAL = "FATAL: ThreadSanitizer: unexpected memory mapping 0x560987abc000-0x560987abd000"
STUB = r"""#!/bin/sh
set -eu
case ${0##*/} in
    cc)
        while [ "$1" != -o ]; do shift; done
        ln -s "$0" "$2"
        ;;
    fixture) echo plain ;;
    probe) exit "$PROBE_RC" ;;
    fixture-tsan)
        echo run >> attempts
        attempt=$(wc -l < attempts)
        if [ "$attempt" -le "$FAILURES" ]; then
            printf '%s' "$OUT"
            printf '%s' "$ERR" >&2
            exit "$STATUS"
        fi
        echo instrumented
        ;;
esac
"""


class EntryGateTsan(unittest.TestCase):
    def run_case(self, *, failures=1, err=FATAL + "\n", out="", status=66, probe=0):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "tools").mkdir()
            shutil.copyfile(SCRIPT, root / "tools" / SCRIPT.name)
            compiler = root / "cc"
            compiler.write_text(STUB)
            compiler.chmod(0o755)
            env = dict(PATH=tmp + os.pathsep + os.defpath, FAILURES=str(failures), ERR=err,
                       OUT=out, STATUS=str(status), PROBE_RC=str(probe))
            result = subprocess.run(["sh", "tools/test_entry_gate.sh"], cwd=root, env=env,
                                    text=True, capture_output=True, timeout=5, check=False)
            attempts = root / "attempts"
            return result, len(attempts.read_text().splitlines()) if attempts.exists() else 0

    def test_startup_failure_then_success(self):
        for failures in (0, 1, 2):
            with self.subTest(failures=failures):
                run, attempts = self.run_case(failures=failures)
                self.assertEqual(run.returncode, 0, run.stderr)
                self.assertEqual(attempts, failures + 1)
                self.assertEqual(run.stdout, "plain\ninstrumented\n")
                self.assertEqual(run.stderr.count(FATAL), failures)

    def test_exhaustion_fails(self):
        run, attempts = self.run_case(failures=3)
        self.assertEqual((run.returncode, attempts), (66, 3))
        self.assertEqual(run.stderr.count(FATAL), 3)
        self.assertNotIn("skipped", run.stdout)

    def test_never_retry_other_failures(self):
        for err, out, status in [
            ("WARNING: ThreadSanitizer: data race\n", "", 66),
            ("entry_gate.c TSAN: entered main\n" + FATAL + "\n", "", 66),
            (FATAL + "\nWARNING: ThreadSanitizer: data race\n", "", 66),
            (FATAL + "\n", "extra output\n", 66),
            (FATAL + "\n", "", 139),
            (FATAL + " trailing\n", "", 66),
            (FATAL.replace("0x560987abc000", "0xinvalid") + "\n", "", 66),
            ((FATAL + "\n") * 2, "", 66),
            (FATAL + "\n\n", "", 66),
            ("", "", 66),
        ]:
            with self.subTest(err=err, out=out, status=status):
                run, attempts = self.run_case(err=err, out=out, status=status)
                self.assertEqual((run.returncode, attempts), (status, 1))
                self.assertEqual(run.stderr, err)
                self.assertEqual(run.stdout, "plain\n" + out)

    def test_probe_failure_still_skips(self):
        run, attempts = self.run_case(probe=66)
        self.assertEqual((run.returncode, attempts), (0, 0))
        self.assertIn("skipped", run.stdout)


if __name__ == "__main__":
    unittest.main()
