import contextlib
import importlib.util
import io
from pathlib import Path
import subprocess
import sys
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).resolve().parents[2] / "tools/qualification_cargo.py"
SPEC = importlib.util.spec_from_file_location("qualification_cargo_fixture", SCRIPT)
TOOL = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(TOOL)


class CargoFailureTests(unittest.TestCase):
    def test_partial_output_cannot_turn_a_timeout_or_signal_into_success(self):
        repo = SCRIPT.parent.parent
        target = Path("/synthetic/target")
        identity = {"commit": "commit", "tree": "tree"}
        command = ["cargo", "test", "--workspace", "--locked"]
        partial_output = b"test result: ok. 1 passed"
        timeout = subprocess.TimeoutExpired(command, TOOL.CARGO_TEST_TIMEOUT, output=partial_output)
        aborted = subprocess.CompletedProcess(command, -15, stdout=partial_output)
        for outcome in (timeout, aborted):
            with self.subTest(outcome=type(outcome).__name__):
                stderr = io.StringIO()
                with (
                    patch.object(sys, "argv", [str(SCRIPT), "--repo", str(repo),
                                               "--cache-root", str(target), "--candidate-commit", "commit"]),
                    patch.object(TOOL, "prepare", return_value=(repo, {}, identity, target)),
                    patch.object(TOOL, "source", return_value=("commit", "tree")),
                    patch.object(subprocess, "run", side_effect=[outcome]) as cargo,
                    contextlib.redirect_stderr(stderr),
                ):
                    if outcome is timeout:
                        with self.assertRaises(SystemExit) as error:
                            TOOL.main()
                        self.assertEqual(error.exception.code, 2)
                        self.assertIn("timed out", stderr.getvalue())
                    else:
                        self.assertEqual(TOOL.main(), -15)
                    cargo.assert_called_once_with(command, cwd=repo, env={}, check=False,
                                                  timeout=TOOL.CARGO_TEST_TIMEOUT)
