# SPDX-License-Identifier: MIT
"""Unit tests for tools/_bench_subprocess.py."""

import os
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock

TOOLS_DIR = Path(__file__).resolve().parents[2] / "tools"
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

from _bench_subprocess import run_in_process_group  # noqa: E402


def _pid_is_live(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    stat_path = Path(f"/proc/{pid}/stat")
    if stat_path.is_file():
        try:
            stat = stat_path.read_text()
            rparen = stat.rfind(")")
            if rparen != -1 and stat[rparen + 2:rparen + 3] == "Z":
                return False
        except OSError:
            return False
    return True


def _wait_for_files(paths, deadline_s: float = 10.0) -> bool:
    deadline = time.monotonic() + deadline_s
    while time.monotonic() < deadline:
        if all(p.is_file() for p in paths):
            return True
        time.sleep(0.02)
    return all(p.is_file() for p in paths)


def _run_after_ready_then_timeout(test_case, cmd, ready_paths, missing_msg: str):
    orig_communicate = subprocess.Popen.communicate
    first_call = True

    def wait_ready_then_timeout(proc_self, *args, **kwargs):
        nonlocal first_call
        if first_call:
            first_call = False
            if not _wait_for_files(ready_paths):
                raise AssertionError(missing_msg)
            raise subprocess.TimeoutExpired(proc_self.args, kwargs.get("timeout", 0))
        return orig_communicate(proc_self, *args, **kwargs)

    with mock.patch.object(subprocess.Popen, "communicate", wait_ready_then_timeout):
        with test_case.assertRaises(subprocess.TimeoutExpired):
            run_in_process_group(cmd, timeout=10)


class BenchSubprocessTests(unittest.TestCase):
    def test_succeeds_on_zero_exit(self):
        run_in_process_group([sys.executable, "-c", "pass"], timeout=10)

    def test_raises_called_process_error_on_nonzero_exit(self):
        with self.assertRaises(subprocess.CalledProcessError) as ctx:
            run_in_process_group([sys.executable, "-c", "raise SystemExit(7)"], timeout=10)
        self.assertEqual(ctx.exception.returncode, 7)

    def test_kills_child_process_group_on_timeout(self):
        with tempfile.TemporaryDirectory(prefix="nvdriver-bench-subproc-") as tmp:
            pid_file = Path(tmp) / "child.pid"
            script = (
                f"sleep 30 & echo $! > {shlex.quote(str(pid_file))}.tmp "
                f"&& mv {shlex.quote(str(pid_file))}.tmp {shlex.quote(str(pid_file))}; wait"
            )
            _run_after_ready_then_timeout(
                self,
                ["sh", "-c", script],
                [pid_file],
                "background child did not write PID file",
            )
            child_pid = int(pid_file.read_text().strip())
            deadline = time.monotonic() + 2.0
            while time.monotonic() < deadline and _pid_is_live(child_pid):
                time.sleep(0.05)
            self.assertFalse(_pid_is_live(child_pid), f"background child {child_pid} survived kill")

    def test_kills_sigterm_ignoring_descendant_even_when_leader_exits(self):
        with tempfile.TemporaryDirectory(prefix="nvdriver-bench-subproc-") as tmp:
            ready_file = Path(tmp) / "descendant.ready"
            leader_ready = Path(tmp) / "leader.ready"
            descendant = (
                "import os, pathlib, signal, sys, time; "
                "signal.signal(signal.SIGTERM, signal.SIG_IGN); "
                "p = pathlib.Path(sys.argv[1]); "
                "tmp = p.with_suffix('.tmp'); "
                "tmp.write_text(str(os.getpid())); "
                "os.replace(tmp, p); "
                "time.sleep(30)"
            )
            script = (
                "trap 'exit 0' TERM; "
                f"{shlex.quote(sys.executable)} -c {shlex.quote(descendant)} "
                f"{shlex.quote(str(ready_file))} >/dev/null 2>&1 & "
                f": > {shlex.quote(str(leader_ready))}; "
                "while true; do sleep 0.1; done"
            )
            _run_after_ready_then_timeout(
                self,
                ["sh", "-c", script],
                [ready_file, leader_ready],
                "descendant did not signal readiness after installing SIG_IGN",
            )
            child_pid = int(ready_file.read_text().strip())
            deadline = time.monotonic() + 2.0
            while time.monotonic() < deadline and _pid_is_live(child_pid):
                time.sleep(0.05)
            self.assertFalse(
                _pid_is_live(child_pid),
                f"SIGTERM-ignoring descendant {child_pid} survived process-group kill",
            )


if __name__ == "__main__":
    unittest.main()
