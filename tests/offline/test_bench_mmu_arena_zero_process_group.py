from pathlib import Path
import os
import signal
import subprocess
import sys
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import bench_mmu_arena_zero as subject  # noqa: E402


class ProcessGroupCleanupTests(unittest.TestCase):
    def test_failed_build_propagates_status(self):
        argv = [sys.executable, "-c", "raise SystemExit(7)"]
        with self.assertRaises(subprocess.CalledProcessError) as raised:
            subject._run_cargo_build(argv, None)
        self.assertEqual(raised.exception.returncode, 7)

    def test_timeout_preserves_initial_failure(self):
        argv = ["unused"]
        err = subprocess.TimeoutExpired(argv, subject.CARGO_BUILD_TIMEOUT)
        proc = Mock(pid=1234, returncode=None, stdin=None, stdout=None, stderr=None)
        proc.poll.return_value = None
        proc.communicate.side_effect = [err, subprocess.TimeoutExpired(argv, 5), AssertionError("unbounded wait")]
        proc.wait.side_effect = subprocess.TimeoutExpired(argv, 1)
        with patch.object(subprocess, "Popen", return_value=proc), \
                patch.object(os, "waitid", return_value=None, create=True), \
                patch.object(os, "killpg") as kill, self.assertRaises(subprocess.TimeoutExpired) as raised:
            subject._run_cargo_build(argv, None)
        self.assertIs(raised.exception, err)
        kill.assert_called_once_with(1234, signal.SIGKILL)
        proc.wait.assert_called_once_with(timeout=1)

    def test_interruption_kills_group_and_does_not_wait_unbounded(self):
        argv = ["unused"]
        err = KeyboardInterrupt()
        proc = Mock(pid=1234, returncode=None, stdin=None, stdout=None, stderr=None)
        proc.communicate.side_effect = [err, KeyboardInterrupt()]
        proc.wait.side_effect = subprocess.TimeoutExpired(argv, 1)
        with patch.object(subprocess, "Popen", return_value=proc) as popen, \
                patch.object(os, "waitid", return_value=None, create=True), \
                patch.object(os, "killpg") as kill, self.assertRaises(KeyboardInterrupt) as raised:
            subject._run_cargo_build(argv, None)
        self.assertIs(raised.exception, err)
        self.assertTrue(popen.call_args.kwargs["start_new_session"])
        kill.assert_called_once_with(1234, signal.SIGKILL)
        proc.communicate.assert_called_once()
        proc.wait.assert_called_once_with(timeout=1)
