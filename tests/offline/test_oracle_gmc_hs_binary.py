from pathlib import Path
import os
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import Mock, call, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import oracle_gmc_hs_binary as oracle  # noqa: E402


class OracleProcessTests(unittest.TestCase):
    def test_sigterm_stops_oracle_child_and_descendant(self):
        wrapper = (
            "import sys, oracle_gmc_hs_binary as oracle; "
            "oracle._run_bounded([sys.executable, '-c', *sys.argv[1:]], timeout=30)"
        )
        child = """
import os, signal, subprocess, sys
from pathlib import Path
signal.signal(signal.SIGTERM, lambda *_: Path(sys.argv[1] + '.term').touch())
descendant = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(5)'])
Path(sys.argv[1]).write_text(str(descendant.pid))
os.kill(os.getppid(), signal.SIGTERM)
descendant.wait(timeout=6)
"""
        with tempfile.TemporaryDirectory() as tmp:
            pid_path = Path(tmp) / "descendant"
            result = subprocess.run(
                [sys.executable, "-c", wrapper, child, str(pid_path)],
                cwd=Path(oracle.__file__).parent, capture_output=True, timeout=3,
            )
            self.assertEqual(result.returncode, 128 + signal.SIGTERM, result.stderr)
            self.assertTrue(pid_path.with_suffix(".term").exists())
            pid = pid_path.read_text()
            deadline = time.monotonic() + 1
            while time.monotonic() < deadline:
                try:
                    os.kill(int(pid), 0)
                except ProcessLookupError:
                    break
                status = subprocess.run(
                    ["ps", "-o", "stat=", "-p", pid], capture_output=True, text=True, timeout=1,
                )
                if status.returncode == 0 and status.stdout.strip().startswith("Z"):
                    break
                time.sleep(0.01)
            else:
                self.fail(f"oracle descendant {pid} survived cancellation")

    def test_sigterm_during_startup_reaps_child(self):
        popen = subprocess.Popen

        def spawn(*args, **kwargs):
            self.child = popen(*args, **kwargs)
            signal.raise_signal(signal.SIGTERM)
            return self.child

        with (
            patch.object(subprocess, "Popen", side_effect=spawn),
            self.assertRaises(SystemExit) as raised,
        ):
            oracle._run_bounded([sys.executable, "-c", "import time; time.sleep(5)"], timeout=3)
        self.assertEqual(raised.exception.code, 128 + signal.SIGTERM)
        self.assertIn(self.child.returncode, (-signal.SIGTERM, -signal.SIGKILL))

    def test_sigterm_during_failed_popen_replays_cancellation(self):
        def fail_spawn(*_args, **_kwargs):
            signal.raise_signal(signal.SIGTERM)
            raise FileNotFoundError("gcc")

        with (
            patch.object(subprocess, "Popen", side_effect=fail_spawn),
            self.assertRaises(SystemExit) as raised,
        ):
            oracle._run_bounded(["missing-gcc"], timeout=3)
        self.assertEqual(raised.exception.code, 128 + signal.SIGTERM)

    def test_returning_sigterm_before_sigint_during_startup_replays_sigint(self):
        from _process_group import run_process_group

        term_calls = []
        proc = Mock(pid=1234, returncode=None, stdin=None, stdout=None, stderr=None)
        proc.poll.return_value = None

        def spawn_with_term_then_int(*_args, **_kwargs):
            signal.raise_signal(signal.SIGTERM)
            signal.raise_signal(signal.SIGINT)
            return proc

        prev_int = signal.getsignal(signal.SIGINT)
        prev_term = signal.getsignal(signal.SIGTERM)
        signal.signal(signal.SIGINT, signal.default_int_handler)
        signal.signal(signal.SIGTERM, lambda sig, _frame: term_calls.append(sig))
        try:
            with (
                patch.object(subprocess, "Popen", side_effect=spawn_with_term_then_int),
                patch.object(os, "waitid", create=True),
                patch.object(os, "killpg") as kill,
                self.assertRaises(KeyboardInterrupt),
            ):
                run_process_group(["gcc"], timeout=120)
        finally:
            signal.signal(signal.SIGINT, prev_int)
            signal.signal(signal.SIGTERM, prev_term)
        self.assertEqual(term_calls, [signal.SIGTERM])
        self.assertEqual(kill.call_args_list, [call(1234, signal.SIGKILL)])
        proc.wait.assert_called_once_with(timeout=1)

    def test_sigint_then_sigterm_during_startup_preserves_forwarded_sigterm(self):
        from _process_group import _Termination, run_process_group

        events = []
        proc = Mock(pid=1234, returncode=None, stdin=None, stdout=None, stderr=None)
        proc.poll.return_value = None
        proc.wait.side_effect = lambda **kw: events.append(("wait", kw))

        def spawn_with_int_then_term(*_args, **_kwargs):
            signal.raise_signal(signal.SIGINT)
            signal.raise_signal(signal.SIGTERM)
            return proc

        prev_int = signal.getsignal(signal.SIGINT)
        prev_term = signal.getsignal(signal.SIGTERM)
        signal.signal(signal.SIGINT, signal.default_int_handler)
        signal.signal(signal.SIGTERM, signal.SIG_DFL)
        try:
            with (
                patch.object(subprocess, "Popen", side_effect=spawn_with_int_then_term),
                patch.object(os, "waitid", create=True),
                patch.object(
                    os, "killpg", side_effect=lambda pgid, sig: events.append(("killpg", pgid, sig))
                ),
                patch.object(
                    os, "kill", side_effect=lambda pid, sig: events.append(("kill", pid, sig))
                ),
                patch.object(time, "sleep", side_effect=lambda s: events.append(("sleep", s))),
                self.assertRaises(_Termination),
            ):
                run_process_group(["gcc"], timeout=120, forward_termination=True)
        finally:
            signal.signal(signal.SIGINT, prev_int)
            signal.signal(signal.SIGTERM, prev_term)
        self.assertEqual(
            events,
            [
                ("killpg", 1234, signal.SIGTERM),
                ("sleep", 0.25),
                ("killpg", 1234, signal.SIGKILL),
                ("wait", {"timeout": 1}),
                ("kill", os.getpid(), signal.SIGTERM),
            ],
        )

    def test_interruption_kills_group_before_propagating(self):
        self.assert_cleanup(KeyboardInterrupt())

    def test_interrupt_during_grace_preserves_timeout(self):
        with patch.object(time, "sleep", side_effect=KeyboardInterrupt) as sleep:
            self.assert_cleanup(subprocess.TimeoutExpired(["gcc"], 120))
        sleep.assert_called_once_with(0.25)

    def _run_sigterm_during_grace(self, call_fn, expected_exc, *, extra_signals=()):
        events = []
        proc = Mock(pid=1234, returncode=None, stdin=None, stdout=Mock(), stderr=None)
        proc.communicate.side_effect = subprocess.TimeoutExpired(["gcc"], 120)
        proc.poll.return_value = None
        proc.wait.side_effect = lambda **kw: events.append(("wait", kw))
        proc.stdout.close.side_effect = lambda: events.append(("close",))

        def terminate_during_grace(_seconds):
            events.append(("sleep", _seconds))
            for sig in extra_signals:
                signal.raise_signal(sig)
            signal.raise_signal(signal.SIGTERM)

        with (
            patch.object(subprocess, "Popen", return_value=proc) as popen,
            patch.object(os, "waitid", create=True),
            patch.object(
                os, "killpg", side_effect=lambda pgid, sig: events.append(("killpg", pgid, sig))
            ),
            patch.object(
                os, "kill", side_effect=lambda pid, sig: events.append(("kill", pid, sig))
            ),
            patch.object(time, "sleep", side_effect=terminate_during_grace) as sleep,
            self.assertRaises(expected_exc) as raised,
        ):
            call_fn()
        self.assertTrue(popen.call_args.kwargs["start_new_session"])
        sleep.assert_called_once_with(0.25)
        return raised.exception, events

    def test_sigterm_during_grace_still_sigkills_group(self):
        exc, events = self._run_sigterm_during_grace(
            lambda: oracle._run_bounded(["gcc"], timeout=120),
            SystemExit,
        )
        self.assertEqual(exc.code, 128 + signal.SIGTERM)
        self.assertEqual(
            events,
            [
                ("killpg", 1234, signal.SIGTERM),
                ("sleep", 0.25),
                ("killpg", 1234, signal.SIGKILL),
                ("wait", {"timeout": 1}),
                ("close",),
            ],
        )

    def test_sigterm_during_grace_forwards_termination_after_cleanup(self):
        from _process_group import run_process_group

        prev_term = signal.getsignal(signal.SIGTERM)
        signal.signal(signal.SIGTERM, signal.SIG_DFL)
        try:
            _, events = self._run_sigterm_during_grace(
                lambda: run_process_group(
                    ["gcc"], timeout=120, forward_termination=True, termination_grace=0.25
                ),
                subprocess.TimeoutExpired,
            )
        finally:
            signal.signal(signal.SIGTERM, prev_term)
        self.assertEqual(
            events,
            [
                ("killpg", 1234, signal.SIGTERM),
                ("sleep", 0.25),
                ("killpg", 1234, signal.SIGKILL),
                ("wait", {"timeout": 1}),
                ("close",),
                ("kill", os.getpid(), signal.SIGTERM),
            ],
        )

    def test_returning_sigterm_handler_during_grace_preserves_deferred_sigint(self):
        from _process_group import run_process_group

        term_calls = []
        prev_int = signal.getsignal(signal.SIGINT)
        prev_term = signal.getsignal(signal.SIGTERM)
        signal.signal(signal.SIGINT, signal.default_int_handler)
        signal.signal(signal.SIGTERM, lambda sig, _frame: term_calls.append(sig))
        try:
            _, events = self._run_sigterm_during_grace(
                lambda: run_process_group(["gcc"], timeout=120, termination_grace=0.25),
                subprocess.TimeoutExpired,
                extra_signals=(signal.SIGINT,),
            )
        finally:
            signal.signal(signal.SIGINT, prev_int)
            signal.signal(signal.SIGTERM, prev_term)
        self.assertEqual(term_calls, [signal.SIGTERM])
        self.assertEqual(
            events,
            [
                ("killpg", 1234, signal.SIGTERM),
                ("sleep", 0.25),
                ("killpg", 1234, signal.SIGKILL),
                ("wait", {"timeout": 1}),
                ("close",),
                ("kill", os.getpid(), signal.SIGINT),
            ],
        )

    def assert_cleanup(self, interrupt):
        proc = Mock(pid=1234, returncode=None, stdin=None, stdout=None, stderr=None)
        proc.communicate.side_effect = interrupt
        proc.poll.return_value = None
        with (
            patch.object(subprocess, "Popen", return_value=proc) as popen,
            patch.object(os, "waitid", create=True),
            patch.object(os, "killpg") as kill,
            self.assertRaises(type(interrupt)) as raised,
        ):
            oracle._run_bounded(["gcc"], timeout=120)
        self.assertIs(raised.exception, interrupt)
        self.assertTrue(popen.call_args.kwargs["start_new_session"])
        self.assertEqual(kill.call_args_list, [call(1234, signal.SIGTERM), call(1234, signal.SIGKILL)])
        proc.wait.assert_called_once_with(timeout=1)

    def test_defer_cancellation_restores_all_handlers_on_interrupt(self):
        from _process_group import _defer_cancellation

        prev_int = signal.getsignal(signal.SIGINT)
        prev_term = signal.getsignal(signal.SIGTERM)

        def custom_term(_sig, _frame):
            return None

        signal.signal(signal.SIGINT, signal.default_int_handler)
        signal.signal(signal.SIGTERM, custom_term)
        orig_signal = signal.signal
        raised_once = False

        def flaky_restore(sig, handler):
            nonlocal raised_once
            res = orig_signal(sig, handler)
            if (
                sig == signal.SIGINT
                and not raised_once
                and handler == signal.default_int_handler
            ):
                raised_once = True
                raise KeyboardInterrupt()
            return res

        try:
            with (
                patch.object(signal, "signal", side_effect=flaky_restore),
                self.assertRaises(KeyboardInterrupt),
                _defer_cancellation(),
            ):
                pass
            self.assertTrue(raised_once)
            self.assertIs(signal.getsignal(signal.SIGINT), signal.default_int_handler)
            self.assertIs(signal.getsignal(signal.SIGTERM), custom_term)
        finally:
            signal.signal(signal.SIGINT, prev_int)
            signal.signal(signal.SIGTERM, prev_term)

    def test_restore_handlers_blocks_signals_and_recovers_between_entries(self):
        from _process_group import _restore_handlers

        prev_int = signal.getsignal(signal.SIGINT)
        prev_term = signal.getsignal(signal.SIGTERM)
        term_calls = []

        def custom_term(sig, _frame):
            term_calls.append(sig)

        def stale_handler(_sig, _frame):
            return None

        signal.signal(signal.SIGINT, stale_handler)
        signal.signal(signal.SIGTERM, stale_handler)
        orig_signal = signal.signal
        raised_between = False

        def raise_after_first(sig, handler):
            nonlocal raised_between
            res = orig_signal(sig, handler)
            if not raised_between:
                raised_between = True
                raise KeyboardInterrupt()
            return res

        try:
            with (
                patch.object(signal, "signal", side_effect=raise_after_first),
                self.assertRaises(KeyboardInterrupt),
            ):
                _restore_handlers(
                    {
                        signal.SIGINT: signal.default_int_handler,
                        signal.SIGTERM: custom_term,
                    }
                )
            self.assertTrue(raised_between)
            self.assertIs(signal.getsignal(signal.SIGINT), signal.default_int_handler)
            self.assertIs(signal.getsignal(signal.SIGTERM), custom_term)
            signal.raise_signal(signal.SIGTERM)
            self.assertEqual(term_calls, [signal.SIGTERM])
        finally:
            signal.signal(signal.SIGINT, prev_int)
            signal.signal(signal.SIGTERM, prev_term)
