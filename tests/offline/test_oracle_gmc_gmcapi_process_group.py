from pathlib import Path
import os
import signal
import subprocess
import sys
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import oracle_gmc_gmcapi as subject  # noqa: E402


class ProcessGroupCleanupTests(unittest.TestCase):
    def test_interruption_kills_group_and_does_not_wait_unbounded(self):
        argv = ["unused"]
        err = KeyboardInterrupt()
        proc = Mock(pid=1234, returncode=None, stdin=None, stdout=None, stderr=None)
        proc.communicate.side_effect = [err, KeyboardInterrupt()]
        proc.wait.side_effect = subprocess.TimeoutExpired(argv, 1)
        with patch.object(subprocess, "Popen", return_value=proc) as popen, \
                patch.object(os, "waitid", return_value=None, create=True), \
                patch.object(os, "killpg") as kill, self.assertRaises(KeyboardInterrupt) as raised:
            subject._run_bounded(argv, timeout=9)
        self.assertIs(raised.exception, err)
        self.assertTrue(popen.call_args.kwargs["start_new_session"])
        kill.assert_called_once_with(1234, signal.SIGKILL)
        proc.communicate.assert_called_once()
        proc.wait.assert_called_once_with(timeout=1)
