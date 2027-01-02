#!/usr/bin/env python3
"""Offline tests for the cleanup of processes.py: it ends the process of the test, and never another one."""
import errno
import os
import signal
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

if __package__:
    from . import processes
else:
    import processes


class EndByPidFileTests(unittest.TestCase):
    def setUp(self):
        td = tempfile.TemporaryDirectory()
        self.addCleanup(td.cleanup)
        self.root = Path(td.name)
        self.path = self.root / "pid"

    def start(self, marker, **env):
        run = subprocess.Popen(["/bin/sleep", "100"], env={"TEST_ROOT": marker, **env})
        self.addCleanup(run.wait)
        self.addCleanup(run.kill)
        # Right after Popen() it can still have the environment of this process. One that writes its PID itself cannot.
        own = os.fsencode(f"TEST_ROOT={marker}\0")
        processes.wait_until(lambda: Path(f"/proc/{run.pid}/environ").read_bytes().startswith(own))
        self.path.write_text(f"{run.pid}\n")
        return run

    def test_process_of_the_test_ends_once(self):
        run = self.start(str(self.root), OTHER=os.fsdecode(b"\xff\xfe"))
        self.assertTrue(processes.end_by_pid_file(self.path, self.root))
        self.assertEqual(run.wait(10), -signal.SIGKILL)
        with mock.patch.object(os, "pidfd_open") as opened:
            self.assertFalse(processes.end_by_pid_file(self.path, self.root))
            opened.assert_not_called()

    def test_zombie_is_over(self):
        run = self.start(str(self.root))
        run.kill()
        processes.wait_unreaped(run, 10)
        self.assertFalse(processes.end_by_pid_file(self.path, self.root))
        self.assertEqual(run.wait(10), -signal.SIGKILL)

    def test_other_process_with_that_number_goes_on(self):
        for marker, env in ((f"{self.root}-other", {}), ("", {"PATH": f"{self.root}:/bin"}), ("", {"X": f"TEST_ROOT={self.root}"})):
            with self.subTest(marker=marker, env=env):
                run = self.start(marker, **env)
                self.assertFalse(processes.end_by_pid_file(self.path, self.root))
                self.assertIsNone(run.poll())

    def test_environment_is_empty_during_an_exec(self):
        run = self.start(str(self.root))
        real, seen = Path.read_bytes, []

        def read(path):
            seen.append(path)
            return b"" if len(seen) < 4 else real(path)
        with mock.patch.object(Path, "read_bytes", read):
            self.assertTrue(processes.end_by_pid_file(self.path, self.root))
        self.assertEqual(run.wait(10), -signal.SIGKILL)

    def test_process_without_an_environment_goes_on(self):
        run = self.start(str(self.root))
        with mock.patch.object(Path, "read_bytes", return_value=b""):
            self.assertFalse(processes.end_by_pid_file(self.path, self.root))
        self.assertIsNone(run.poll())

    def test_number_is_read_once(self):
        other, run = self.start("elsewhere"), self.start(str(self.root))
        path = mock.Mock()
        path.read_text.side_effect = [str(run.pid), str(other.pid)]
        self.assertTrue(processes.end_by_pid_file(path, self.root))
        self.assertEqual((run.wait(10), other.poll()), (-signal.SIGKILL, None))

    def test_what_is_not_known_is_an_error(self):
        run = self.start(str(self.root))
        before = os.listdir("/proc/self/fd")
        for name, target in (("pidfd_open", os), ("read_bytes", Path), ("pidfd_send_signal", signal)):
            with self.subTest(name=name), mock.patch.object(target, name, side_effect=PermissionError(errno.EPERM, "no")):
                self.assertRaises(PermissionError, processes.end_by_pid_file, self.path, self.root)
        self.assertEqual((run.poll(), self.path.exists(), os.listdir("/proc/self/fd")), (None, True, before))
        for text in ("0", "-1", "", "x"):
            with self.subTest(text=text):
                self.path.write_text(text)
                self.assertRaises(ValueError, processes.end_by_pid_file, self.path, self.root)

    def test_process_that_vanished_is_over(self):
        for name, target, error in (("pidfd_open", os, errno.ESRCH), ("pidfd_open", os, errno.EINVAL),
                                    ("read_bytes", Path, errno.ENOENT), ("read_bytes", Path, errno.ESRCH), ("pidfd_send_signal", signal, errno.ESRCH)):
            with self.subTest(name=name, error=error):
                self.start(str(self.root))
                with mock.patch.object(target, name, side_effect=OSError(error, os.strerror(error))):
                    self.assertFalse(processes.end_by_pid_file(self.path, self.root))
                self.assertFalse(self.path.exists())


class StandInTests(unittest.TestCase):
    def setUp(self):
        td = tempfile.TemporaryDirectory()
        self.addCleanup(td.cleanup)
        self.root = Path(td.name)
        processes.write_stand_in(self.root / "stand-in", self.root)
        (self.root / "bin").mkdir()

    def replace(self, name, body):
        (self.root / "bin" / name).write_text(f"#!/bin/sh\n{body}\n")
        (self.root / "bin" / name).chmod(0o755)

    def start(self, apart):
        # Behind a shell, as in the tests that use it: a leader of a group would get another PID from setsid.
        run = processes.start_group(["/bin/sh", "-c", f"'{self.root}/stand-in'; exit $?"],
                                    env={"TEST_ROOT": str(self.root), "TEST_APART": str(apart), "PATH": f"{self.root}/bin:{os.defpath}"})
        # The last one runs first: after the group is over, nothing can leave it any more. Each one runs whatever the others do.
        self.addCleanup(processes.end_by_pid_file, self.root / "setsid.pid", self.root)
        self.addCleanup(processes.end_by_pid_file, self.root / "stuck", self.root)
        self.addCleanup(processes.end_group, run, strict=True)
        return run

    # One method for each case: each one has a directory of its own, and its cleanup is over before the next case.
    def check_known(self, apart):
        run = self.start(apart)
        processes.wait_until((self.root / "stuck.ready").exists)
        pid = int((self.root / "stuck").read_text())
        self.assertEqual(os.getsid(pid) == pid, bool(apart))
        self.assertTrue(processes.end_by_pid_file(self.root / "stuck", self.root))
        self.assertEqual(run.wait(10), 128 + signal.SIGKILL)

    def test_it_is_known_in_the_session_of_the_test(self):
        self.check_known(0)

    def test_it_is_known_before_it_is_apart(self):
        self.check_known(1)

    def wait_for_end(self, run):
        return run.wait(10)

    def check_refusal(self, mv, left):
        """With this mv, `left` is in root/stuck, None for no file. That is not the PID of the stand-in."""
        # The record of this setsid is for the cleanup: it does not need the file that is missing here.
        self.replace("setsid", 'echo $$ > "$TEST_ROOT/setsid.pid"; exec /usr/bin/setsid "$@"')
        self.replace("mv", mv)
        self.assertEqual(self.wait_for_end(self.start(1)), 1)
        record = self.root / "stuck"
        self.assertEqual(record.read_text() if record.exists() else None, left)
        self.assertFalse((self.root / "setsid.pid").exists())
        self.assertFalse((self.root / "stuck.ready").exists())
        record.unlink(missing_ok=True)

    def test_mv_that_fails_ends_it(self):
        self.check_refusal("exit 1", None)

    def test_mv_that_fails_and_loses_the_file_ends_it(self):
        self.check_refusal('/bin/rm "$1"; exit 1', None)

    def test_mv_that_loses_the_file_ends_it(self):
        self.check_refusal('/bin/rm "$1"; exit 0', None)

    def test_mv_that_leaves_another_pid_ends_it(self):
        self.check_refusal('/bin/rm "$1"; echo 1 > "$2"', "1\n")

    def test_each_case_that_fails_ends_what_it_left(self):
        pids, end = [], processes.end_by_pid_file

        class Unguarded(StandInTests):
            def setUp(self):
                super().setUp()
                script = self.root / "stand-in"
                lines = script.read_text().splitlines(keepends=True)
                script.write_text("".join(line for line in lines if "read -r noted" not in line))

            def wait_for_end(self, _run):
                processes.wait_until((self.root / "stuck.ready").exists)
                self.fail("it goes on")

        def noted(path, root):
            if path.name == "setsid.pid":
                pids.append(int(path.read_text()))
                self.assertTrue(processes.is_pid_running(pids[-1]))
            return end(path, root)
        cases = unittest.TestSuite(Unguarded(name) for name in ("test_mv_that_loses_the_file_ends_it", "test_mv_that_leaves_another_pid_ends_it"))
        with mock.patch.object(processes, "end_by_pid_file", noted):
            result = cases.run(unittest.TestResult())
        # The cleanup of the PID 1 in root/stuck can fail before that, as a denied look at a process of root.
        self.assertEqual((len(result.failures), len(set(pids))), (2, 2), result.errors)
        self.assertEqual([processes.is_pid_running(pid) for pid in pids], [False, False])

    def test_cleanup_ends_the_group_first_and_then_what_left_it(self):
        order, real = [], processes.end_group

        class Case(StandInTests):
            def runTest(self):
                self.start(0)

        def fails(run, **options):
            order.append("group")
            real(run, **options)
            raise OSError("no such group")
        with (mock.patch.object(processes, "end_group", fails),
              mock.patch.object(processes, "end_by_pid_file", lambda path, _root: order.append(path.name))):
            result = Case().run()
        self.assertEqual((order, len(result.errors)), (["group", "stuck", "setsid.pid"], 1))

    def test_one_that_stalls_after_it_is_apart_can_be_ended(self):
        self.replace("setsid", "exec /usr/bin/setsid /bin/sh -c ': > \"$TEST_ROOT/stalled\"; exec /bin/sleep 100'")
        run = self.start(1)
        processes.wait_until((self.root / "stalled").exists)
        self.assertFalse((self.root / "stuck.ready").exists())
        self.assertTrue(processes.end_by_pid_file(self.root / "stuck", self.root))
        self.assertEqual(run.wait(10), 128 + signal.SIGKILL)


class GroupTests(unittest.TestCase):
    def test_other_disposition_of_sigchld_starts_nothing(self):
        for disposition in (signal.SIG_IGN, lambda *_: None):
            with (self.subTest(disposition=disposition), mock.patch.object(signal, "getsignal", return_value=disposition),
                  mock.patch.object(subprocess, "Popen") as start, self.assertRaisesRegex(RuntimeError, "requires the default SIGCHLD")):
                processes.start_group(["/bin/true"])
            start.assert_not_called()

    def test_group_that_is_not_ours_any_more_gets_no_signal(self):
        for reap in (lambda run: run.wait(10), lambda run: os.waitpid(run.pid, 0)):  # by its object, and by somebody else
            run = processes.start_group(["/bin/true"])
            reap(run)
            with self.subTest(known=run.returncode is not None), mock.patch.object(os, "killpg") as kill:
                self.assertRaises(AssertionError, processes.signal_group, run, signal.SIGTERM)
                processes.end_group(run, strict=True)
                kill.assert_not_called()

    def test_strict_group_end_raises_what_signalling_fails_with(self):
        run = processes.start_group(["/bin/sleep", "100"])
        self.addCleanup(processes.end_group, run, strict=True)
        failure = PermissionError(errno.EPERM, "Operation not permitted")
        with mock.patch.object(os, "killpg", side_effect=failure), self.assertRaises(PermissionError) as raised:
            processes.end_group(run, strict=True)
        self.assertIs(raised.exception, failure)

    def command_without_its_leader(self, pid_file):
        """Start a command whose leader ends before it, look at it, and end it. Returns the exit status of the leader."""
        run = processes.start_group(["/bin/sh", "-c", '/bin/sleep 100 & echo $! > "$0.new"; mv "$0.new" "$0"', str(pid_file)])
        try:
            processes.wait_unreaped(run, 10)
            self.assertTrue(processes.is_pid_running(int(pid_file.read_text())))
        finally:
            processes.end_group(run, strict=sys.exc_info()[0] is None)  # the first error counts
        return run.returncode

    def test_group_outlives_its_leader_until_it_is_ended(self):
        with tempfile.TemporaryDirectory() as td:
            pid_file = Path(td, "pid")
            self.assertEqual(self.command_without_its_leader(pid_file), 0)
            self.assertTrue(processes.wait_pid_gone(int(pid_file.read_text())))

    def test_failure_of_the_first_wait_leaves_no_command(self):
        with tempfile.TemporaryDirectory() as td:
            pid_file, failure = Path(td, "pid"), OSError(errno.EMFILE, "Too many open files")

            def fails(_run, _timeout):
                processes.wait_until(pid_file.exists)  # else there is no command yet
                raise failure
            with mock.patch.object(processes, "wait_unreaped", fails), self.assertRaises(OSError) as raised:
                self.command_without_its_leader(pid_file)
            self.assertIs(raised.exception, failure)
            self.assertTrue(processes.wait_pid_gone(int(pid_file.read_text())))


if __name__ == "__main__":
    unittest.main()
