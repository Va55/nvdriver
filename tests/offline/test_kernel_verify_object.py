#!/usr/bin/env python3
"""Offline unit and live-artifact tests for src/nvidia/kernel/verify-object.py."""
from __future__ import annotations

import importlib.util
import json
import os
import pathlib
import selectors
import signal
import subprocess
import sys
import threading
import time
import unittest
from unittest import mock

ROOT = pathlib.Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "src/nvidia/kernel/verify-object.py"
MISSING_ARTIFACT_TIMEOUT = 30
LIVE_VERIFY_TIMEOUT = 300
TERM_GRACE = 5.0


def _wait_leader_without_reap(pid: int, grace: float) -> bool:
    deadline = time.monotonic() + grace
    while True:
        try:
            res = os.waitid(os.P_PID, pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
        except ChildProcessError:
            return True
        if res is not None:
            return True
        if time.monotonic() >= deadline:
            return False
        time.sleep(min(0.05, max(0, deadline - time.monotonic())))


def _is_pid_running(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    try:
        stat = pathlib.Path(f"/proc/{pid}/stat").read_text(encoding="utf-8")
    except (FileNotFoundError, ProcessLookupError):
        return False
    rparen = stat.rfind(")")
    if rparen != -1:
        fields = stat[rparen + 2 :].split()
        if fields and fields[0] in ("Z", "X", "x"):
            return False
    return True


def _wait_pid_gone(pid: int, timeout: float = 3.0) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if not _is_pid_running(pid):
            return True
        time.sleep(0.02)
    return not _is_pid_running(pid)


def _sigterm_ignoring_descendant_code(desc_pid_file: pathlib.Path) -> str:
    return (
        f"import os, pathlib, signal, time; "
        f"signal.signal(signal.SIGTERM, signal.SIG_IGN); "
        f"pathlib.Path({str(desc_pid_file)!r}).write_text(str(os.getpid()), encoding='utf-8'); "
        f"time.sleep(60)"
    )


def _cleanup_fixture_descendant(
    desc_pid_file: pathlib.Path, desc_pid: int | None, spawned_pgids: list[int]
) -> None:
    if desc_pid is None and desc_pid_file.exists():
        text = desc_pid_file.read_text(encoding="utf-8").strip()
        if text.isdigit():
            desc_pid = int(text)
    if desc_pid is not None and _is_pid_running(desc_pid):
        try:
            pgid = os.getpgid(desc_pid)
            if pgid in spawned_pgids:
                os.killpg(pgid, signal.SIGKILL)
        except ProcessLookupError:
            pass


def _group_alive(pgid: int) -> bool:
    try:
        os.killpg(pgid, 0)
    except ProcessLookupError:
        return False
    return True


def _stop_group(proc: subprocess.Popen[bytes], grace: float = TERM_GRACE) -> None:
    reaped = proc.returncode is not None
    if reaped and not _group_alive(proc.pid):
        return
    try:
        try:
            os.killpg(proc.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        if not reaped:
            _wait_leader_without_reap(proc.pid, grace)
        else:
            deadline = time.monotonic() + grace
            while _group_alive(proc.pid) and time.monotonic() < deadline:
                time.sleep(min(0.05, max(0, deadline - time.monotonic())))
            if not _group_alive(proc.pid):
                return
    finally:
        if not reaped or _group_alive(proc.pid):
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        try:
            proc.wait(timeout=grace)
        except subprocess.TimeoutExpired:
            pass


def _decode_text(data: bytes) -> str:
    return data.decode("utf-8", errors="replace").replace("\r\n", "\n").replace("\r", "\n")


def _collect_unreaped(proc: subprocess.Popen[bytes], timeout: float) -> tuple[str, str]:
    deadline = time.monotonic() + timeout
    out_chunks: list[bytes] = []
    err_chunks: list[bytes] = []
    with selectors.DefaultSelector() as selector:
        if proc.stdout is not None:
            os.set_blocking(proc.stdout.fileno(), False)
            selector.register(proc.stdout, selectors.EVENT_READ, "stdout")
        if proc.stderr is not None:
            os.set_blocking(proc.stderr.fileno(), False)
            selector.register(proc.stderr, selectors.EVENT_READ, "stderr")
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise subprocess.TimeoutExpired(
                    proc.args,
                    timeout,
                    output=_decode_text(b"".join(out_chunks)),
                    stderr=_decode_text(b"".join(err_chunks)),
                )
            if selector.get_map():
                for key, _ in selector.select(timeout=remaining):
                    stream = key.fileobj
                    try:
                        chunk = os.read(stream.fileno(), 65536)
                    except BlockingIOError:
                        continue
                    except OSError:
                        chunk = b""
                    if not chunk:
                        selector.unregister(stream)
                        stream.close()
                    elif key.data == "stdout":
                        out_chunks.append(chunk)
                    else:
                        err_chunks.append(chunk)
            else:
                if _wait_leader_without_reap(proc.pid, remaining):
                    break
    return _decode_text(b"".join(out_chunks)), _decode_text(b"".join(err_chunks))


def _run_verify(cmd: list[str], *, timeout: int) -> subprocess.CompletedProcess[str]:
    in_main = threading.current_thread() is threading.main_thread()
    cancelled_sig: int | None = None
    collecting = False
    proc: subprocess.Popen[bytes] | None = None
    stopped = False
    stdout = ""
    stderr = ""
    returncode: int | None = None
    exc_in_flight = False

    def _raise_cancel(signum: int) -> None:
        if signum == signal.SIGINT:
            raise KeyboardInterrupt()
        raise SystemExit(128 + signum)

    def handle_cancel(signum, _frame):
        nonlocal cancelled_sig
        if cancelled_sig is None:
            cancelled_sig = signum
        if collecting:
            _raise_cancel(signum)

    prev_sigterm = signal.getsignal(signal.SIGTERM) if in_main else None
    prev_sigint = signal.getsignal(signal.SIGINT) if in_main else None
    managed_sigs: set[int] = set()
    try:
        if in_main:
            if prev_sigterm is not None:
                managed_sigs.add(signal.SIGTERM)
                signal.signal(signal.SIGTERM, handle_cancel)
            if prev_sigint not in (signal.SIG_IGN, None):
                managed_sigs.add(signal.SIGINT)
                signal.signal(signal.SIGINT, handle_cancel)
        proc = subprocess.Popen(
            cmd,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            start_new_session=True,
        )
        try:
            collecting = True
            if cancelled_sig is not None:
                _raise_cancel(cancelled_sig)
            stdout, stderr = _collect_unreaped(proc, timeout)
            collecting = False
            if cancelled_sig is not None:
                _raise_cancel(cancelled_sig)
        except BaseException:
            collecting = False
            exc_in_flight = True
            if not stopped:
                stopped = True
                _stop_group(proc)
            raise
        finally:
            # Close pipes while the leader is still unreaped on the normal path.
            for stream in (proc.stdout, proc.stderr):
                if stream is not None:
                    stream.close()
    finally:
        old_mask = None
        if managed_sigs and hasattr(signal, "pthread_sigmask"):
            old_mask = signal.pthread_sigmask(signal.SIG_BLOCK, managed_sigs)
        try:
            if managed_sigs and hasattr(signal, "sigpending"):
                pending = signal.sigpending() & managed_sigs
                if pending and cancelled_sig is None:
                    cancelled_sig = (
                        signal.SIGTERM if signal.SIGTERM in pending else signal.SIGINT
                    )
            try:
                if proc is not None and not stopped:
                    if cancelled_sig is not None:
                        stopped = True
                        _stop_group(proc)
                    elif not exc_in_flight:
                        returncode = proc.wait()
            finally:
                try:
                    if signal.SIGINT in managed_sigs:
                        signal.signal(signal.SIGINT, prev_sigint)
                finally:
                    if signal.SIGTERM in managed_sigs:
                        signal.signal(signal.SIGTERM, prev_sigterm)
        finally:
            if old_mask is not None:
                signal.pthread_sigmask(signal.SIG_SETMASK, old_mask)
        if not exc_in_flight and cancelled_sig is not None:
            _raise_cancel(cancelled_sig)
    assert returncode is not None
    return subprocess.CompletedProcess(cmd, returncode, stdout, stderr)


def _load_module():
    spec = importlib.util.spec_from_file_location("nv_verify_object", SCRIPT)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"failed to load {SCRIPT}")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


MOD = _load_module()


def _base_inputs() -> dict[str, object]:
    obj_defined_lines = [
        "0000000000000000 T nv_rs_gpu_registry_publish",
        "0000000000000010 T nv_rs_gpu_registry_retire",
        "0000000000000020 T nv_rs_gpu_set_probe_identity",
        "0000000000000030 T nv_rs_protocol_version",
        "0000000000000040 T nv_rs_event_selftest",
        "0000000000000050 T nv_rs_gpu_capabilities",
    ] + [
        f"00000000000001{idx:02x} T nv_rs_sysmem_{name}"
        for idx, name in enumerate(MOD.REQUIRED_SYSMEM_EXPORTS)
    ]
    module_defined_lines = [
        "0000000000000000 T nv_rs_custom_adapter",
        "0000000000000010 T nv_rs_gpu_registry_lock",
        "0000000000000020 T nv_rs_gpu_registry_unlock",
    ] + [
        f"00000000000001{idx:02x} T {name}"
        for idx, name in enumerate(sorted(MOD.NANO_ADAPTERS))
    ]
    return {
        "assembly": (
            "0000000000000000 <nv_rs_protocol_version>:\n"
            "   0:\t55\tpush   %rbp\n"
            "   1:\t48 81 ec 00 02 00 00\tsub    $0x200,%rsp\n"
            "   8:\tc3\tret\n"
        ),
        "sections": "  [ 1] .text PROGBITS 0000000000000000 000040 000100 00 AX 0 0 16\n",
        "obj_undefined_nm": (
            "\n"
            "                 U nv_rs_custom_adapter\n"
            "                 U __x86_return_thunk\n"
            "                 U __x86_indirect_thunk_r11\n"
            "                 U strlen\n"
        ),
        "obj_defined_nm": "\n".join(obj_defined_lines) + "\n",
        "module_defined_nm": "\n".join(module_defined_lines) + "\n",
        "module_undefined_nm": (
            "                 U __x86_return_thunk\n"
            "                 U __x86_indirect_thunk_r11\n"
            "                 U strlen\n"
        ),
        "module_relocs": (
            "Relocation section '.rela.text' at offset 0x100 contains 2 entries:\n"
            "  Offset          Info           Type           Sym. Value    Sym. Name + Addend\n"
            "0000000000000010  0000000100000002 R_X86_64_PC32 0000000000000000 MY_GOT_NAMED_SYM - 4\n"
            "0000000000000020  0000000200000002 R_X86_64_PC32 0000000000000000 R_GOT - 4\n"
        ),
        "modinfo_name": "nvidia_rs\n",
        "modinfo_alias": "\n",
        "modinfo_vermagic": "7.0.0-test SMP preempt mod_unload\n",
        "sha256_map": {"obj": "0" * 64, "module": "1" * 64},
    }


class VerifyObjectTests(unittest.TestCase):
    def test_clean_inputs_pass_and_ignore_got_in_symbol_name(self) -> None:
        report = MOD.evaluate_outputs(**_base_inputs())
        self.assertTrue(all(report["checks"].values()), report["checks"])
        self.assertEqual(report["unresolved_private_adapters"], [])
        self.assertEqual(report["unexpected_external_symbols"], [])
        self.assertEqual(report["largest_conservative_function_stack_bytes"], 520)

    def test_rejects_got_relocation_type(self) -> None:
        inputs = _base_inputs()
        inputs["module_relocs"] = (
            "0000000000000010  000000010000002a R_X86_64_REX_GOTPCRELX 0000000000000000 foo - 4\n"
        )
        report = MOD.evaluate_outputs(**inputs)
        self.assertFalse(report["checks"]["no_kernel_unsupported_got_relocations"])

    def test_rejects_unresolved_private_adapter_and_forbidden_memcpy(self) -> None:
        inputs = _base_inputs()
        inputs["obj_undefined_nm"] = (
            "                 U nv_rs_missing_adapter\n"
            "                 U memcpy\n"
            "                 U rust_eh_personality\n"
        )
        report = MOD.evaluate_outputs(**inputs)
        self.assertFalse(report["checks"]["private_adapters_resolved_in_module"])
        self.assertFalse(report["checks"]["no_forbidden_memcpy_memset_memmove"])
        self.assertFalse(report["checks"]["no_unresolved_rust_or_userspace_symbols"])
        self.assertEqual(report["unresolved_private_adapters"], ["nv_rs_missing_adapter"])
        self.assertEqual(report["unexpected_external_symbols"], ["memcpy", "rust_eh_personality"])

    def test_rejects_prefix_spoofed_exports(self) -> None:
        inputs = _base_inputs()
        inputs["obj_defined_nm"] = str(inputs["obj_defined_nm"]).replace(
            "nv_rs_gpu_set_probe_identity",
            "nv_rs_gpu_set_probe_identity_extra",
        )
        report = MOD.evaluate_outputs(**inputs)
        self.assertFalse(report["checks"]["pci_probe_identity_entry_present"])

    def test_cumulative_function_stack_overflow_detected(self) -> None:
        inputs = _base_inputs()
        inputs["assembly"] = (
            "0000000000000000 <heavy_fn>:\n"
            "   0:\t48 81 ec 00 03 00 00\tsub    $0x300,%rsp\n"
            "   7:\t48 81 ec 00 02 00 00\tsub    $0x200,%rsp\n"
        )
        report = MOD.evaluate_outputs(**inputs)
        self.assertEqual(report["largest_conservative_function_stack_bytes"], 1280)
        self.assertFalse(report["checks"]["no_stack_reservation_above_1024_bytes"])

    def test_aarch64_preindex_writeback_counted_in_stack_limit(self) -> None:
        # 16 + 0x3f0 = 1024 bytes -> passes at exact boundary.
        ok_inputs = _base_inputs()
        ok_inputs["assembly"] = (
            "0000000000000000 <arm64_exact_limit>:\n"
            "   0:\ta9bf7bfd\tstp\tx29, x30, [sp, #-16]!\n"
            "   4:\td10fc3ff\tsub\tsp, sp, #0x3f0\n"
        )
        ok_report = MOD.evaluate_outputs(**ok_inputs)
        self.assertEqual(ok_report["largest_conservative_function_stack_bytes"], 1024)
        self.assertTrue(ok_report["checks"]["no_stack_reservation_above_1024_bytes"])

        # 16 + 0x400 = 1040 bytes -> rejected.
        over_inputs = _base_inputs()
        over_inputs["assembly"] = (
            "0000000000000000 <arm64_over_limit>:\n"
            "   0:\ta9bf7bfd\tstp\tx29, x30, [sp, #-16]!\n"
            "   4:\td11003ff\tsub\tsp, sp, #0x400\n"
        )
        over_report = MOD.evaluate_outputs(**over_inputs)
        self.assertEqual(over_report["largest_conservative_function_stack_bytes"], 1040)
        self.assertFalse(over_report["checks"]["no_stack_reservation_above_1024_bytes"])

    def test_find_modinfo_falls_back_to_sbin(self) -> None:
        with mock.patch.object(MOD.shutil, "which", return_value=None):
            with mock.patch.object(
                MOD.os.path, "isfile", side_effect=lambda p: p == "/sbin/modinfo"
            ):
                with mock.patch.object(MOD.os, "access", return_value=True):
                    self.assertEqual(MOD.find_modinfo(), "/sbin/modinfo")

    def test_missing_artifact_returns_nonzero_cleanly(self) -> None:
        proc = _run_verify(
            [sys.executable, "-O", str(SCRIPT), "--object", "/nonexistent/nv-rust.o_binary"],
            timeout=MISSING_ARTIFACT_TIMEOUT,
        )
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("Rust object not found", proc.stderr)

    def test_timeout_kills_surviving_descendant_after_leader_exits(self) -> None:
        self._check_group_cleanup(subprocess.TimeoutExpired)

    def test_sigterm_cancels_verifier(self) -> None:
        self._check_group_cleanup(SystemExit)

    def test_interrupt_after_reap_cleans_up_group(self) -> None:
        self._check_group_cleanup(KeyboardInterrupt)

    def _check_group_cleanup(self, expected: type[BaseException]) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            desc_pid_file = pathlib.Path(tmp) / "desc.pid"
            desc_code = _sigterm_ignoring_descendant_code(desc_pid_file)
            leader_code = (
                f"import os, signal, subprocess, sys, time; "
                f"signal.signal(signal.SIGTERM, lambda *_: os._exit(0)); "
                f"subprocess.Popen([sys.executable, '-c', {desc_code!r}], "
                f"stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL); "
                f"time.sleep(60)"
            )
            received_timeouts: list[float] = []
            real_collect = _collect_unreaped
            spawned_pgids: list[int] = []

            real_killpg = os.killpg
            leader_exits = []

            def observe_signal(pgid, sig):
                if sig == signal.SIGKILL and expected is not KeyboardInterrupt:
                    info = os.waitid(os.P_PID, pgid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
                    if info is not None:
                        leader_exits.append((info.si_code, info.si_status))
                real_killpg(pgid, sig)

            def wait_ready_then_cancel(proc: subprocess.Popen[bytes], timeout: float) -> tuple[str, str]:
                spawned_pgids.append(proc.pid)
                received_timeouts.append(timeout)
                deadline = time.monotonic() + 5.0
                while time.monotonic() < deadline:
                    if desc_pid_file.exists() and desc_pid_file.read_text(encoding="utf-8").strip():
                        break
                    time.sleep(0.02)
                if expected is SystemExit:
                    signal.raise_signal(signal.SIGTERM)
                if expected is KeyboardInterrupt:
                    real_killpg(proc.pid, signal.SIGTERM)
                    real_collect(proc, timeout)
                    proc.wait()
                    raise KeyboardInterrupt
                return real_collect(proc, 0.05)

            desc_pid: int | None = None
            desc_confirmed_gone = False
            try:
                with mock.patch(f"{__name__}._collect_unreaped", side_effect=wait_ready_then_cancel), \
                        mock.patch.object(os, "killpg", side_effect=observe_signal):
                    with self.assertRaises(expected):
                        _run_verify([sys.executable, "-c", leader_code], timeout=10)
                if expected is not KeyboardInterrupt:
                    self.assertEqual(leader_exits, [(os.CLD_EXITED, 0)])
                self.assertEqual(received_timeouts, [10])
                desc_pid = int(desc_pid_file.read_text(encoding="utf-8").strip())
                desc_confirmed_gone = _wait_pid_gone(desc_pid)
                self.assertTrue(
                    desc_confirmed_gone, "descendant ignoring SIGTERM must be killed by SIGKILL"
                )
            finally:
                if not desc_confirmed_gone:
                    _cleanup_fixture_descendant(desc_pid_file, desc_pid, spawned_pgids)

    def test_cancel_during_stream_close_stops_group_before_reap(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            desc_pid_file = pathlib.Path(tmp) / "desc.pid"
            desc_code = _sigterm_ignoring_descendant_code(desc_pid_file)
            leader_code = (
                f"import subprocess, sys; "
                f"subprocess.Popen([sys.executable, '-c', {desc_code!r}], "
                f"stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)"
            )
            real_popen = subprocess.Popen
            real_killpg = os.killpg
            leader_unreaped_at_sigkill: list[bool] = []
            spawned_pgids: list[int] = []

            def observe_killpg(pgid, sig):
                if sig == signal.SIGKILL:
                    try:
                        info = os.waitid(os.P_PID, pgid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
                        leader_unreaped_at_sigkill.append(info is not None)
                    except ChildProcessError:
                        leader_unreaped_at_sigkill.append(False)
                real_killpg(pgid, sig)

            def popen_with_cancel_on_close(*args, **kwargs):
                proc = real_popen(*args, **kwargs)
                spawned_pgids.append(proc.pid)
                orig_close = proc.stdout.close
                close_calls = 0

                def close_and_cancel():
                    nonlocal close_calls
                    close_calls += 1
                    orig_close()
                    # First close runs inside _collect_unreaped; second runs in inner finally.
                    if close_calls == 2:
                        deadline = time.monotonic() + 5.0
                        while time.monotonic() < deadline:
                            if desc_pid_file.exists() and desc_pid_file.read_text(encoding="utf-8").strip():
                                break
                            time.sleep(0.02)
                        self.assertIsNone(proc.returncode)
                        signal.raise_signal(signal.SIGTERM)

                proc.stdout.close = close_and_cancel
                return proc

            desc_pid: int | None = None
            desc_gone = False
            try:
                with (
                    mock.patch.object(subprocess, "Popen", side_effect=popen_with_cancel_on_close),
                    mock.patch.object(os, "killpg", side_effect=observe_killpg),
                    self.assertRaises(SystemExit) as raised,
                ):
                    _run_verify([sys.executable, "-c", leader_code], timeout=10)
                self.assertEqual(raised.exception.code, 128 + signal.SIGTERM)
                self.assertEqual(leader_unreaped_at_sigkill, [True])
                desc_pid = int(desc_pid_file.read_text(encoding="utf-8").strip())
                desc_gone = _wait_pid_gone(desc_pid)
                self.assertTrue(desc_gone, "descendant must be killed before leader is reaped")
            finally:
                if not desc_gone:
                    _cleanup_fixture_descendant(desc_pid_file, desc_pid, spawned_pgids)

    def test_pending_signal_while_blocked_stops_group_before_reap(self) -> None:
        if not (hasattr(signal, "pthread_sigmask") and hasattr(signal, "sigpending")):
            self.skipTest("pthread_sigmask/sigpending unavailable")
        import tempfile

        prev_int = signal.getsignal(signal.SIGINT)
        prev_term = signal.getsignal(signal.SIGTERM)
        orig_mask = signal.pthread_sigmask(signal.SIG_BLOCK, set())
        delivered: list[int] = []

        def custom_term(signum, _frame):
            delivered.append(signum)

        signal.signal(signal.SIGINT, signal.default_int_handler)
        signal.signal(signal.SIGTERM, custom_term)

        with tempfile.TemporaryDirectory() as tmp:
            desc_pid_file = pathlib.Path(tmp) / "desc.pid"
            desc_code = _sigterm_ignoring_descendant_code(desc_pid_file)
            leader_code = (
                f"import subprocess, sys; "
                f"subprocess.Popen([sys.executable, '-c', {desc_code!r}], "
                f"stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)"
            )
            real_popen = subprocess.Popen
            real_killpg = os.killpg
            real_sigmask = signal.pthread_sigmask
            spawned_pgids: list[int] = []
            leader_unreaped_at_sigkill: list[bool] = []
            injected = False

            def record_popen(*args, **kwargs):
                proc = real_popen(*args, **kwargs)
                spawned_pgids.append(proc.pid)
                return proc

            def observe_killpg(pgid, sig):
                if sig == signal.SIGKILL:
                    try:
                        info = os.waitid(os.P_PID, pgid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
                        leader_unreaped_at_sigkill.append(info is not None)
                    except ChildProcessError:
                        leader_unreaped_at_sigkill.append(False)
                real_killpg(pgid, sig)

            def block_and_inject_pending(how, mask):
                nonlocal injected
                res = real_sigmask(how, mask)
                if how == signal.SIG_BLOCK and signal.SIGTERM in mask and not injected:
                    deadline = time.monotonic() + 5.0
                    while time.monotonic() < deadline:
                        if desc_pid_file.exists() and desc_pid_file.read_text(encoding="utf-8").strip():
                            break
                        time.sleep(0.02)
                    injected = True
                    signal.raise_signal(signal.SIGTERM)
                return res

            desc_pid: int | None = None
            desc_gone = False
            try:
                with (
                    mock.patch.object(subprocess, "Popen", side_effect=record_popen),
                    mock.patch.object(os, "killpg", side_effect=observe_killpg),
                    mock.patch.object(signal, "pthread_sigmask", side_effect=block_and_inject_pending),
                    self.assertRaises(SystemExit) as raised,
                ):
                    _run_verify([sys.executable, "-c", leader_code], timeout=10)
                self.assertTrue(injected)
                self.assertEqual(raised.exception.code, 128 + signal.SIGTERM)
                self.assertEqual(leader_unreaped_at_sigkill, [True])
                self.assertEqual(delivered, [signal.SIGTERM])
                self.assertIs(signal.getsignal(signal.SIGINT), signal.default_int_handler)
                self.assertIs(signal.getsignal(signal.SIGTERM), custom_term)
                self.assertEqual(real_sigmask(signal.SIG_BLOCK, set()), orig_mask)
                desc_pid = int(desc_pid_file.read_text(encoding="utf-8").strip())
                desc_gone = _wait_pid_gone(desc_pid)
                self.assertTrue(desc_gone, "pending signal while blocked must stop surviving descendant")
            finally:
                real_sigmask(signal.SIG_SETMASK, orig_mask)
                signal.signal(signal.SIGINT, prev_int)
                signal.signal(signal.SIGTERM, prev_term)
                if not desc_gone:
                    _cleanup_fixture_descendant(desc_pid_file, desc_pid, spawned_pgids)

    def test_handoff_restores_both_handlers_and_mask_on_restore_error(self) -> None:
        prev_int = signal.getsignal(signal.SIGINT)
        prev_term = signal.getsignal(signal.SIGTERM)
        orig_mask = (
            signal.pthread_sigmask(signal.SIG_BLOCK, set())
            if hasattr(signal, "pthread_sigmask")
            else None
        )

        def custom_term(_sig, _frame):
            return None

        signal.signal(signal.SIGINT, signal.default_int_handler)
        signal.signal(signal.SIGTERM, custom_term)
        orig_signal = signal.signal

        def fail_int_restore(sig, handler):
            if sig == signal.SIGINT and handler == signal.default_int_handler:
                orig_signal(sig, handler)
                raise KeyboardInterrupt()
            return orig_signal(sig, handler)

        try:
            with (
                mock.patch.object(signal, "signal", side_effect=fail_int_restore),
                self.assertRaises(KeyboardInterrupt),
            ):
                _run_verify([sys.executable, "-c", "pass"], timeout=10)
            self.assertIs(signal.getsignal(signal.SIGINT), signal.default_int_handler)
            self.assertIs(signal.getsignal(signal.SIGTERM), custom_term)
            if orig_mask is not None:
                self.assertEqual(signal.pthread_sigmask(signal.SIG_BLOCK, set()), orig_mask)
        finally:
            signal.signal(signal.SIGINT, prev_int)
            signal.signal(signal.SIGTERM, prev_term)

    def test_live_built_artifacts_if_present(self) -> None:
        if not (MOD.DEFAULT_OBJ.is_file() and MOD.DEFAULT_MODULE.is_file()):
            self.skipTest("kernel-open build artifacts not present")
        proc = _run_verify(
            [sys.executable, "-O", str(SCRIPT)],
            timeout=LIVE_VERIFY_TIMEOUT,
        )
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        report = json.loads(proc.stdout)
        self.assertTrue(all(report["checks"].values()), report["checks"])
        self.assertEqual(report["unresolved_private_adapters"], [])
        self.assertEqual(report["unexpected_external_symbols"], [])


if __name__ == "__main__":
    unittest.main()
