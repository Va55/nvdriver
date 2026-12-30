import errno
import os
import select
import signal
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

if __package__:
    from ._process_group import run_process_group
else:
    from _process_group import run_process_group


class ProcessGroupTests(unittest.TestCase):
    def test_text_input_as_python_source_and_shell_syntax(self):
        python = run_process_group(
            [sys.executable, "-"], input="print('ready')\n", text=True,
            capture_output=True, timeout=2,
        )
        self.assertEqual((python.returncode, python.stdout, python.stderr), (0, "ready\n", ""))
        for source, valid in ((":\n", True), ("if\n", False)):
            with self.subTest(source=source):
                shell = run_process_group(
                    ["sh", "-n"], input=source, text=True, capture_output=True,
                    check=False, timeout=2,
                )
                self.assertEqual(shell.returncode == 0, valid)
                self.assertEqual(bool(shell.stderr), not valid)

    def test_binary_and_empty_input(self):
        argv = [
            sys.executable, "-O", "-c",
            "import os, stat, sys\n"
            "if not stat.S_ISFIFO(os.fstat(0).st_mode): raise SystemExit('expected FIFO')\n"
            "sys.stdout.buffer.write(sys.stdin.buffer.read())",
        ]
        with tempfile.TemporaryFile() as source:
            result = run_process_group(argv, stdin=source, capture_output=True, timeout=2)
            self.assertEqual((result.returncode, result.stderr), (1, b"expected FIFO\n"))
        for data in (b"\x00\xff", b"", ""):
            with self.subTest(data=data):
                result = run_process_group(
                    argv, input=data, stdin=None, text=isinstance(data, str),
                    capture_output=True, check=True, timeout=2,
                )
                self.assertEqual(result.stdout, data)

    def test_none_input_uses_explicit_stdin(self):
        with tempfile.TemporaryFile() as source:
            source.write(b"from stdin")
            source.seek(0)
            result = run_process_group(
                ["cat"], input=None, stdin=source, capture_output=True, check=True, timeout=2,
            )
        self.assertEqual(result.stdout, b"from stdin")

    def test_input_rejects_explicit_stdin_before_spawning(self):
        with mock.patch("subprocess.Popen") as popen:
            for data in ("source", b"", ""):
                with self.subTest(data=data):
                    with self.assertRaisesRegex(ValueError, "stdin and input"):
                        run_process_group(["cmd"], input=data, stdin=subprocess.DEVNULL, timeout=2)
            popen.assert_not_called()

    def test_capture_output_accepts_explicit_none(self):
        argv = ["sh", "-c", "echo out; echo err >&2"]
        for stream in ("stdout", "stderr"):
            with self.subTest(stream=stream):
                result = run_process_group(
                    argv, capture_output=True, text=True, check=True, timeout=2, **{stream: None},
                )
                self.assertEqual((result.stdout, result.stderr), ("out\n", "err\n"))

    def test_capture_output_rejects_explicit_stream_before_spawning(self):
        with mock.patch("subprocess.Popen") as popen:
            for stream in ("stdout", "stderr"):
                with self.subTest(stream=stream):
                    with self.assertRaisesRegex(ValueError, "stdout and stderr"):
                        run_process_group(
                            ["cmd"], capture_output=True, timeout=2, **{stream: subprocess.DEVNULL},
                        )
            popen.assert_not_called()

    def test_input_timeout_preserves_partial_output(self):
        argv = [
            sys.executable, "-c",
            "import sys, time; print(sys.stdin.read(), flush=True); time.sleep(3)",
        ]
        with self.assertRaises(subprocess.TimeoutExpired) as caught:
            run_process_group(argv, input="ready", text=True, capture_output=True, timeout=1)
        self.assertEqual(caught.exception.stdout, b"ready\n")

    def test_synchronous_input_error_stops_live_group(self):
        popen = subprocess.Popen
        child = (
            "import os, select, sys\n"
            "release, ready = map(int, sys.argv[1:])\n"
            "os.write(ready, b'R')\n"
            "select.select([release], [], [], 8)\n"
        )
        leader = (
            "import select, subprocess, sys\n"
            "fds = tuple(map(int, sys.argv[2:]))\n"
            "subprocess.Popen([sys.executable, '-c', sys.argv[1], *sys.argv[2:]], pass_fds=fds)\n"
            "select.select([fds[0]], [], [], 8)\n"
        )
        for data, options, error, without_waitid in (
            ("é", {"encoding": "ascii"}, UnicodeEncodeError, False),
            ("not bytes", {}, TypeError, False),
            (b"data", {}, BrokenPipeError, False),
            ("é", {"encoding": "ascii"}, UnicodeEncodeError, True),
        ):
            with self.subTest(error=error.__name__, without_waitid=without_waitid):
                release_read, release_write = os.pipe()
                ready_read, ready_write = os.pipe()
                proc = None
                stdin = None
                broken_pipe = BrokenPipeError(errno.EPIPE, "synchronous EPIPE")

                def spawn(
                    *args,
                    _ready_read=ready_read,
                    _error=error,
                    _broken_pipe=broken_pipe,
                    **kwargs,
                ):
                    nonlocal proc, stdin
                    proc = popen(*args, **kwargs)
                    stdin = proc.stdin
                    readable, _, _ = select.select([_ready_read], [], [], 2)
                    self.assertEqual(readable, [_ready_read], "synthetic child not ready")
                    self.assertEqual(os.read(_ready_read, 1), b"R")
                    if _error is BrokenPipeError:
                        proc.communicate = mock.Mock(side_effect=_broken_pipe)
                        proc.stdin = mock.Mock(wraps=stdin)
                        proc.stdin.close.side_effect = BrokenPipeError(errno.EPIPE, "closing stdin")
                    return proc

                try:
                    with mock.patch("subprocess.Popen", side_effect=spawn), mock.patch.dict(os.__dict__):
                        if without_waitid:
                            os.__dict__.pop("waitid", None)
                        with self.assertRaises(error) as caught:
                            run_process_group(
                                [sys.executable, "-c", leader, child, str(release_read), str(ready_write)],
                                input=data, capture_output=True, pass_fds=(release_read, ready_write),
                                timeout=2, **options,
                            )
                    os.close(ready_write)
                    ready_write = None
                    status = subprocess.run(
                        ["ps", "-o", "stat=", "-p", str(proc.pid)],
                        capture_output=True, text=True, check=False, timeout=2,
                    ).stdout.strip()
                    readable, _, _ = select.select([ready_read], [], [], 0.2)
                    self.assertEqual(
                        (proc.returncode, readable, proc.stdout.closed, proc.stderr.closed),
                        (-signal.SIGKILL, [ready_read], True, True),
                        f"leader ps state={status!r}; descendant pipe readable={bool(readable)}; "
                        f"error={caught.exception!r}",
                    )
                    self.assertEqual(os.read(ready_read, 1), b"")
                    if error is BrokenPipeError:
                        self.assertIs(caught.exception, broken_pipe)
                        proc.stdin.close.assert_called_once_with()
                    else:
                        self.assertTrue(proc.stdin.closed)
                finally:
                    # EOF also releases both children if the assertion fails.
                    for fd in (release_write, release_read, ready_write, ready_read):
                        if fd is not None:
                            os.close(fd)
                    if proc is not None:
                        for stream in (stdin, proc.stdout, proc.stderr):
                            stream.close()
                        proc.wait(timeout=2)

    def test_no_waitid_does_not_signal_after_poll_reaps_leader(self):
        error = TypeError("invalid input")
        proc = mock.Mock(pid=1234, returncode=None, stdin=None, stdout=None, stderr=None)
        proc.communicate.side_effect = error
        proc.poll.return_value = 0
        with mock.patch("subprocess.Popen", return_value=proc), mock.patch("os.killpg") as killpg:
            with mock.patch.dict(os.__dict__):
                os.__dict__.pop("waitid", None)
                with self.assertRaises(TypeError) as caught:
                    run_process_group(["cmd"], timeout=1)
        self.assertIs(caught.exception, error)
        proc.poll.assert_called_once_with()
        killpg.assert_not_called()
        proc.wait.assert_not_called()

    def test_child_closing_stdin_is_not_a_communication_failure(self):
        popen = subprocess.Popen

        def spawn(*args, **kwargs):
            proc = popen(*args, **kwargs)
            # Do not let communicate send input until the child closed stdin.
            readable, _, _ = select.select([proc.stdout], [], [], 2)
            if not readable or os.read(proc.stdout.fileno(), 1) != b"R":
                with proc.stdin, proc.stdout, proc.stderr:
                    proc.wait(timeout=2)
                self.fail("synthetic child did not close stdin")
            return proc

        with mock.patch("subprocess.Popen", side_effect=spawn):
            result = run_process_group(
                [sys.executable, "-c", "import os; os.close(0); os.write(1, b'R')"],
                input=b"data", capture_output=True, check=True, timeout=2,
            )
        self.assertEqual((result.returncode, result.stdout, result.stderr), (0, b"", b""))

    def test_interrupt_after_pipe_eof(self):
        subprocess.run(
            [sys.executable, "-c", "from test_process_group import ProcessGroupTests; "
             "ProcessGroupTests()._interrupt_after_pipe_eof()"],
            cwd=os.path.dirname(os.path.abspath(__file__)), start_new_session=True,
            check=True, timeout=8,
        )

    def _interrupt_after_pipe_eof(self):
        self.assertEqual(os.getsid(0), os.getpid())
        # Let the probe receive SIGINT when a background runner ignores it.
        signal.signal(signal.SIGINT, signal.default_int_handler)
        gate, unlock = os.pipe()
        release, finish = os.pipe()
        stopped, writer = os.pipe()
        child = "import select, sys; select.select([int(sys.argv[1])], [], [], 5)"
        leader = (
            "import os, select, subprocess, sys\n"
            "gate, release, writer = map(int, sys.argv[2:])\n"
            "subprocess.Popen([sys.executable, '-c', sys.argv[1], str(release)], "
            "pass_fds=(release, writer), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)\n"
            "os.close(1); os.close(2)\n"
            "select.select([gate], [], [], 5)\n"
        )
        # On Python 3.15 pidfd/kqueue can block before the first _try_wait.
        wait = subprocess.Popen._wait
        proc = None

        def interrupt(process, timeout):
            nonlocal proc, unlock
            if proc is None:
                proc = process
                self.assertTrue(proc.stdout.closed and proc.stderr.closed)
                signal.raise_signal(signal.SIGINT)
            # Only a subsequent wait can let the leader exit normally.
            if unlock is not None:
                os.close(unlock)
                unlock = None
            return wait(process, timeout=timeout)

        try:
            with mock.patch.object(subprocess.Popen, "_wait", interrupt):
                with self.assertRaises(KeyboardInterrupt):
                    run_process_group(
                        [sys.executable, "-c", leader, child, str(gate), str(release), str(writer)],
                        pass_fds=(gate, release, writer), capture_output=True, timeout=3,
                    )
            os.close(writer)
            writer = None
            readable, _, _ = select.select([stopped], [], [], 1)
            self.assertEqual(
                (proc.returncode, bool(readable)), (-signal.SIGKILL, True),
                f"leader status={proc.returncode}; descendant still holds pipe={not readable}",
            )
            self.assertEqual(os.read(stopped, 1), b"")
        finally:
            for fd in (unlock, finish, gate, release, writer, stopped):
                if fd is not None:
                    os.close(fd)
            if proc is not None:
                proc.wait(timeout=1)

    def test_wait_timeout_reaps_live_leader_without_capture(self):
        spawned = []
        popen = subprocess.Popen

        def spawn(*args, **kwargs):
            proc = popen(*args, **kwargs)
            spawned.append(proc)
            return proc

        with mock.patch("subprocess.Popen", side_effect=spawn), self.assertRaises(subprocess.TimeoutExpired):
            run_process_group([sys.executable, "-c", "import time; time.sleep(3)"], timeout=0.1)
        self.assertEqual(spawned[0].returncode, -signal.SIGKILL)

    def test_timeout_stops_blocked_descendant_after_leader_exits(self):
        release_read, release_write = os.pipe()
        stopped_read, stopped_write = os.pipe()
        for fd in (release_read, release_write, stopped_read):
            self.addCleanup(os.close, fd)
        writer = os.fdopen(stopped_write, "wb")
        self.addCleanup(writer.close)

        child = (
            "import os, sys, time\n"
            "while os.getppid() == int(sys.argv[1]): time.sleep(0.01)\n"
            "os.write(1, b'ready\\n')\n"
            "os.read(int(sys.argv[2]), 1)\n"
        )
        leader = (
            "import os, subprocess, sys; "
            "subprocess.Popen([sys.executable, '-c', sys.argv[1], str(os.getpid()), sys.argv[2]], "
            "pass_fds=tuple(map(int, sys.argv[2:])))"
        )
        with self.assertRaises(subprocess.TimeoutExpired) as caught:
            run_process_group(
                [sys.executable, "-c", leader, child, str(release_read), str(stopped_write)],
                capture_output=True, pass_fds=(release_read, stopped_write), timeout=2,
            )
        self.assertIn(b"ready\n", caught.exception.stdout or b"")
        # Drop the test's writer; EOF requires the blocked descendant to be gone.
        writer.close()
        readable, _, _ = select.select([stopped_read], [], [], 2)
        self.assertEqual(readable, [stopped_read], "descendant survived timeout")
        self.assertEqual(os.read(stopped_read, 1), b"")

    @unittest.skipUnless(hasattr(os, "waitid"), "requires non-reaping child lookup")
    def test_does_not_signal_after_losing_child_ownership(self):
        proc = mock.Mock(pid=1234, returncode=None, stdin=None, stdout=None, stderr=None)
        proc.communicate.side_effect = subprocess.TimeoutExpired(["cmd"], 1)
        with mock.patch("subprocess.Popen", return_value=proc), mock.patch("os.killpg") as killpg:
            with mock.patch("os.waitid", side_effect=ChildProcessError), self.assertRaises(subprocess.TimeoutExpired):
                run_process_group(["cmd"], timeout=1)
        killpg.assert_not_called()
        proc.wait.assert_not_called()

    @unittest.skipUnless(hasattr(os, "waitid"), "requires non-reaping child lookup")
    def test_interruption_cleans_up_an_owned_group(self):
        proc = mock.Mock(pid=1234, returncode=None, stdin=None, stdout=None, stderr=None)
        proc.communicate.side_effect = KeyboardInterrupt
        with mock.patch("subprocess.Popen", return_value=proc), mock.patch("os.waitid", return_value=None):
            with mock.patch("os.killpg") as killpg, self.assertRaises(KeyboardInterrupt):
                run_process_group(["cmd"], timeout=1)
        killpg.assert_called_once_with(1234, signal.SIGKILL)
        proc.wait.assert_called_once_with(timeout=1)

    def test_rejects_automatic_reaping_before_spawning(self):
        with mock.patch("signal.getsignal", return_value=signal.SIG_IGN), mock.patch("subprocess.Popen") as popen:
            with self.assertRaisesRegex(RuntimeError, "SIGCHLD"):
                run_process_group(["cmd"], timeout=1)
        popen.assert_not_called()

    def test_checked_failure_preserves_captured_output(self):
        with self.assertRaises(subprocess.CalledProcessError) as caught:
            run_process_group(
                ["sh", "-c", "echo out; echo err >&2; exit 7"],
                timeout=2, capture_output=True, text=True, check=True,
            )
        self.assertEqual(
            (caught.exception.returncode, caught.exception.stdout, caught.exception.stderr),
            (7, "out\n", "err\n"),
        )


if __name__ == "__main__":
    unittest.main()
