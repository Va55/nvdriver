from pathlib import Path
import os
import signal
import subprocess
import sys
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import oracle_rm_multistate as subject  # noqa: E402


class ProcessGroupCleanupTests(unittest.TestCase):
    def test_timeout_remains_bounded_and_closes_capture(self):
        argv = ["unused"]
        err = subprocess.TimeoutExpired(argv, 9)
        proc = Mock(pid=1234, returncode=None, stdin=None, stderr=None)
        proc.poll.return_value = None
        proc.communicate.side_effect = [err, subprocess.TimeoutExpired(argv, 5),
                                        AssertionError("unbounded wait")]
        proc.wait.side_effect = subprocess.TimeoutExpired(argv, 1)
        with patch.object(subprocess, "Popen", return_value=proc), \
                patch.object(os, "waitid", return_value=None, create=True), \
                patch.object(os, "killpg"), self.assertRaises(subprocess.TimeoutExpired) as raised:
            subject._run_cargo_capture(argv, env={}, timeout=9)
        self.assertIs(raised.exception, err)
        proc.wait.assert_called_once_with(timeout=1)
        proc.stdout.close.assert_called_once_with()

    def test_interruption_kills_group_and_does_not_wait_unbounded(self):
        argv = ["unused"]
        err = KeyboardInterrupt()
        proc = Mock(pid=1234, returncode=None, stdin=None, stdout=None, stderr=None)
        proc.communicate.side_effect = [err, KeyboardInterrupt()]
        proc.wait.side_effect = subprocess.TimeoutExpired(argv, 1)
        with patch.object(subprocess, "Popen", return_value=proc) as popen, \
                patch.object(os, "waitid", return_value=None, create=True), \
                patch.object(os, "killpg") as kill, self.assertRaises(KeyboardInterrupt) as raised:
            subject._run_cargo_capture(argv, env={}, timeout=9)
        self.assertIs(raised.exception, err)
        self.assertTrue(popen.call_args.kwargs["start_new_session"])
        kill.assert_called_once_with(1234, signal.SIGKILL)
        proc.communicate.assert_called_once()
        proc.wait.assert_called_once_with(timeout=1)
