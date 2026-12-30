#!/usr/bin/env python3
"""Offline regression tests for process-group cleanup in tools/oracle_display_advanced_e2e.py."""
from __future__ import annotations

import importlib.util
import os
from pathlib import Path
import signal
import sys
import tempfile
import threading
import time
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "tools/oracle_display_advanced_e2e.py"


def _load_mod():
    spec = importlib.util.spec_from_file_location("oracle_display_advanced_e2e", SCRIPT)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def _wait_pid_file(path: Path, timeout: float = 5.0) -> int:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if path.exists():
            text = path.read_text(encoding="utf-8").strip()
            if text:
                return int(text)
        time.sleep(0.02)
    raise AssertionError(f"timed out waiting for PID file {path}")


def _proc_state(pid: int) -> str | None:
    try:
        stat = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8")
    except (FileNotFoundError, ProcessLookupError):
        return None
    rparen = stat.rfind(")")
    if rparen == -1:
        return None
    fields = stat[rparen + 2 :].split()
    return fields[0] if fields else None


def _is_pid_running(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    state = _proc_state(pid)
    return state is not None and state not in ("Z", "X", "x")


def _wait_pid_gone(pid: int, timeout: float = 3.0) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if not _is_pid_running(pid):
            return True
        time.sleep(0.02)
    return not _is_pid_running(pid)


def _write_fake_cargo_with_detached_descendant(
    directory: Path,
    leader_pid_file: Path,
    desc_pid_file: Path,
    *,
    leader_sleep: float = 60.0,
) -> Path:
    desc_code = (
        f"import os, pathlib, signal, time; "
        f"signal.signal(signal.SIGTERM, signal.SIG_IGN); "
        f"pathlib.Path({str(desc_pid_file)!r}).write_text(str(os.getpid()), encoding='utf-8'); "
        f"time.sleep(60)"
    )
    script = directory / "fake_cargo.py"
    script.write_text(
        f"#!{sys.executable}\n"
        f"import os, pathlib, signal, subprocess, sys, time\n"
        f"subprocess.Popen(\n"
        f"    [sys.executable, '-c', {desc_code!r}],\n"
        f"    stdout=subprocess.DEVNULL,\n"
        f"    stderr=subprocess.DEVNULL,\n"
        f")\n"
        f"signal.signal(signal.SIGTERM, lambda *_: os._exit(0))\n"
        f"pathlib.Path({str(leader_pid_file)!r}).write_text(str(os.getpid()), encoding='utf-8')\n"
        f"time.sleep({leader_sleep!r})\n",
        encoding="utf-8",
    )
    script.chmod(0o755)
    return script


class OracleDisplayAdvancedE2eCleanupTests(unittest.TestCase):
    def test_timeout_kills_descendant_ignoring_sigterm_with_closed_pipes(self) -> None:
        mod = _load_mod()
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            leader_pid_file = tmp_path / "leader.pid"
            desc_pid_file = tmp_path / "desc.pid"
            fake = _write_fake_cargo_with_detached_descendant(tmp_path, leader_pid_file, desc_pid_file)
            real_collect = mod._collect_unreaped
            received_timeouts: list[float] = []

            def wait_ready_then_timeout(proc, cmd, timeout, check_cancel):
                received_timeouts.append(timeout)
                _wait_pid_file(leader_pid_file)
                _wait_pid_file(desc_pid_file)
                return real_collect(proc, cmd, 0.05, check_cancel)

            with (
                mock.patch.object(mod, "_resolve_cargo", return_value=str(fake)),
                mock.patch.object(mod, "_collect_unreaped", side_effect=wait_ready_then_timeout),
            ):
                res = mod.check_e2e_boot_to_kms_rust()

            self.assertEqual(received_timeouts, [mod.CARGO_TEST_TIMEOUT])
            self.assertFalse(res["passed"])
            self.assertEqual(res["diffs"], [{"timeout_seconds": mod.CARGO_TEST_TIMEOUT}])
            self.assertTrue(_wait_pid_gone(_wait_pid_file(leader_pid_file)))
            self.assertTrue(
                _wait_pid_gone(_wait_pid_file(desc_pid_file)),
                "descendant ignoring SIGTERM with closed pipes must be killed by SIGKILL",
            )

    def test_cancel_at_spawn_and_after_collection(self) -> None:
        for sig in (signal.SIGTERM, signal.SIGINT):
            with self.subTest(sig=sig), tempfile.TemporaryDirectory() as tmp:
                mod = _load_mod()
                directory = Path(tmp)
                leader = directory / "leader.pid"
                descendant = directory / "desc.pid"
                fake = _write_fake_cargo_with_detached_descendant(
                    directory, leader, descendant, leader_sleep=0.0
                )
                real_spawn = mod.subprocess.Popen
                real_collect = mod._collect_unreaped

                def spawn(*args, **kwargs):
                    proc = real_spawn(*args, **kwargs)
                    if sig == signal.SIGTERM:
                        _wait_pid_file(descendant)
                        os.kill(os.getpid(), sig)
                    return proc

                def collect(*args):
                    result = real_collect(*args)
                    _wait_pid_file(descendant)
                    os.kill(os.getpid(), sig)
                    return result

                previous = signal.signal(sig, signal.SIG_DFL)
                try:
                    with (
                        mock.patch.object(mod, "_resolve_cargo", return_value=str(fake)),
                        mock.patch.object(mod.subprocess, "Popen", side_effect=spawn),
                        mock.patch.object(mod, "_collect_unreaped", side_effect=collect),
                        self.assertRaises(SystemExit if sig == signal.SIGTERM else KeyboardInterrupt),
                    ):
                        mod.check_e2e_boot_to_kms_rust()
                    self.assertEqual(signal.getsignal(sig), signal.SIG_DFL)
                finally:
                    signal.signal(sig, previous)
                self.assertTrue(_wait_pid_gone(_wait_pid_file(leader)))
                self.assertTrue(_wait_pid_gone(_wait_pid_file(descendant)))

    def test_lost_leader_prevents_escalation(self) -> None:
        mod = _load_mod()
        proc = mock.Mock(pid=123, returncode=None, stdout=None, stderr=None)
        with (
            mock.patch.object(os, "waitid", side_effect=[None, ChildProcessError(), ChildProcessError()]),
            mock.patch.object(os, "killpg") as killpg,
        ):
            mod._terminate_process_group(proc)
        killpg.assert_called_once_with(proc.pid, signal.SIGTERM)

    def test_real_sigint_kills_descendant_even_when_leader_exits_naturally(self) -> None:
        mod = _load_mod()
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            leader_pid_file = tmp_path / "leader.pid"
            desc_pid_file = tmp_path / "desc.pid"
            # Leader spawns detached descendant with closed pipes and exits immediately.
            fake = _write_fake_cargo_with_detached_descendant(
                tmp_path,
                leader_pid_file,
                desc_pid_file,
                leader_sleep=0.0,
            )
            real_wait_unreaped = mod._wait_leader_unreaped
            leader_exited = threading.Event()
            cancel_sender = threading.Event()
            sigint_sent = threading.Event()
            observed_state: list[str | None] = []
            calls = 0

            def wait_and_hold_for_sigint(pid: int, grace: float, check_cancel=None) -> bool:
                nonlocal calls
                calls += 1
                exited = real_wait_unreaped(pid, grace, check_cancel)
                if calls == 1 and exited:
                    _wait_pid_file(desc_pid_file)
                    leader_exited.set()
                    sigint_sent.wait(timeout=5.0)
                    # Give Python a brief slice to deliver the queued SIGINT before returning.
                    deadline = time.monotonic() + 1.0
                    while time.monotonic() < deadline:
                        time.sleep(0.01)
                return exited

            def send_sigint_when_leader_zombie() -> None:
                if not leader_exited.wait(timeout=5.0) or cancel_sender.is_set():
                    return
                leader_pid = _wait_pid_file(leader_pid_file)
                observed_state.append(_proc_state(leader_pid))
                if not cancel_sender.is_set():
                    os.kill(os.getpid(), signal.SIGINT)
                sigint_sent.set()

            prev_sigint = signal.signal(signal.SIGINT, signal.default_int_handler)
            sender = threading.Thread(target=send_sigint_when_leader_zombie, daemon=True)
            sender.start()
            try:
                with (
                    mock.patch.object(mod, "_resolve_cargo", return_value=str(fake)),
                    mock.patch.object(mod, "_wait_leader_unreaped", side_effect=wait_and_hold_for_sigint),
                ):
                    with self.assertRaises(KeyboardInterrupt):
                        mod.check_e2e_boot_to_kms_rust()
            finally:
                cancel_sender.set()
                leader_exited.set()
                sender.join(timeout=5.0)
                signal.signal(signal.SIGINT, prev_sigint)

            self.assertEqual(observed_state, ["Z"])
            self.assertTrue(_wait_pid_gone(_wait_pid_file(leader_pid_file)))
            self.assertTrue(
                _wait_pid_gone(_wait_pid_file(desc_pid_file)),
                "descendant ignoring SIGTERM must be killed on real SIGINT even if leader exits naturally",
            )


if __name__ == "__main__":
    unittest.main()
