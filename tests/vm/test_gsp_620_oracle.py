"""Check C-header evidence handling with local synthetic trees."""

import contextlib
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

ORACLE = Path(__file__).resolve().parents[2] / "tools/oracle_gsp_620.py"
SPEC = importlib.util.spec_from_file_location("oracle_gsp_620", ORACLE)
oracle = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(oracle)


class GspOracleTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name) / "header tree"
        self.report = Path(scratch.name) / "gsp-620-release-conformance.json"
        self.headers = [
            "src/nvidia/arch/nvalloc/common/inc/mctp_format.h",
            "src/nvidia/arch/nvalloc/common/inc/nvdm_format.h",
            "src/nvidia/inc/kernel/gsp/gsp_fw_wpr_meta.h",
            "src/nvidia/interface/vgpu/rpc_global_enums.h",
            "src/nvidia/interface/gmcapi/gmcapi_base.h",
            "src/nvidia/interface/gmcapi/gmcapi_system_info.h",
            "src/nvidia/interface/gmcapi/gmcapi_gsp_config.h",
        ]

    def write_tree(self):
        for name in self.headers:
            header = self.root / name
            header.parent.mkdir(parents=True, exist_ok=True)
            header.write_text(f"/* fixture: {name} */\n", encoding="utf-8")
        (self.root / "version.mk").write_text(
            "NVIDIA_NVID_VERSION = 620.73.04\nNVIDIA_VERSION = 620.70.06\n",
            encoding="utf-8",
        )

    def run_oracle(self, c_values=None, report=None):
        output = io.StringIO()
        replies = [
            subprocess.CompletedProcess(["gcc"], 0, "", ""),
            subprocess.CompletedProcess(["probe"], 0, json.dumps(c_values), ""),
        ]
        with (
            patch.object(oracle, "OPEN_GPU_ROOT", str(self.root)),
            patch.object(oracle, "_run_isolated", side_effect=replies),
            contextlib.redirect_stdout(output),
        ):
            # Never let a synthetic run touch the repository's conformance record.
            rc = oracle.main(report_path=self.report if report is None else report)
        return rc, json.loads(output.getvalue())

    def test_missing_headers_are_reported_as_unavailable(self):
        self.assertEqual(self.run_oracle()[0], 2)
        self.write_tree()
        (self.root / self.headers[0]).unlink()
        rc, result = self.run_oracle(oracle.EXPECTED_RUST)
        self.assertEqual(rc, 2)
        self.assertEqual(result["status"], "skipped")
        self.assertEqual(result["source_tree"], str(self.root.resolve()))

    def test_success_and_mismatch_identify_the_actual_header_tree(self):
        self.write_tree()
        rc, result = self.run_oracle(oracle.EXPECTED_RUST)
        self.assertEqual(rc, 0)
        self.assertEqual(result["status"], "passed")
        self.assertEqual(result["source_tree"], str(self.root.resolve()))
        self.assertEqual(result["source_version"], "620.70.06")
        expected = {name: hashlib.sha256((self.root / name).read_bytes()).hexdigest()
                    for name in self.headers}
        self.assertEqual(result["header_sha256"], expected)

        different = dict(oracle.EXPECTED_RUST, sizeof_gmcapi_header=0)
        rc, result = self.run_oracle(different)
        self.assertEqual(rc, 1)
        self.assertEqual(result["status"], "failed")
        self.assertEqual(result["header_sha256"], expected)
        self.assertEqual(result["diffs"][0]["field"], "sizeof_gmcapi_header")

    def test_all_620_patch_releases_pass_the_gate(self):
        # Spelled out rather than derived from EXPECTED_SOURCE_VERSIONS: shrinking that
        # tuple must not silently drop a supported release from the gate this test asserts.
        self.assertEqual(
            set(oracle.EXPECTED_SOURCE_VERSIONS),
            {"620.70.06", "620.73.04", "620.85.02"},
        )
        self.write_tree()
        for version in ("620.70.06", "620.73.04", "620.85.02"):
            (self.root / "version.mk").write_text(
                f"NVIDIA_VERSION = {version}\n", encoding="utf-8"
            )
            rc, result = self.run_oracle(oracle.EXPECTED_RUST)
            self.assertEqual(rc, 0, result)
            self.assertEqual(result["status"], "passed")
            self.assertEqual(result["source_version"], version)

    def test_passing_run_records_the_verified_release(self):
        self.write_tree()
        rc, result = self.run_oracle(oracle.EXPECTED_RUST)
        self.assertEqual(rc, 0, result)
        self.assertEqual(
            json.loads(self.report.read_text(encoding="utf-8")),
            {
                "verified_against": result["source_version"],
                "source_tree": result["source_tree"],
                "checked_fields": result["checked_fields"],
                "status": "passed",
            },
        )

    def test_failing_run_leaves_the_conformance_record_untouched(self):
        self.write_tree()
        rc, _ = self.run_oracle(oracle.EXPECTED_RUST)
        self.assertEqual(rc, 0)
        before = self.report.read_text(encoding="utf-8")

        different = dict(oracle.EXPECTED_RUST, sizeof_gmcapi_header=0)
        rc, result = self.run_oracle(different)
        self.assertEqual(rc, 1)
        self.assertEqual(result["status"], "failed")
        self.assertEqual(self.report.read_text(encoding="utf-8"), before)

    def test_unwritable_report_destination_fails_the_run(self):
        self.write_tree()
        # A directory as the destination makes the publish fail regardless of privileges.
        rc, result = self.run_oracle(oracle.EXPECTED_RUST, report=self.root)
        self.assertEqual(rc, 1)
        self.assertEqual(result["status"], "failed")
        self.assertIn("cannot record conformance result", result["error"])
        self.assertFalse(result["passed"])

    def test_failed_publish_preserves_the_previous_record(self):
        self.write_tree()
        rc, _ = self.run_oracle(oracle.EXPECTED_RUST)
        self.assertEqual(rc, 0)
        before = self.report.read_text(encoding="utf-8")

        # A rename that fails mid-publish must leave the old record intact and take the
        # temporary file with it, so no reader sees an empty or partial record.
        with patch.object(oracle.os, "replace", side_effect=OSError("cross-device link")):
            rc, result = self.run_oracle(oracle.EXPECTED_RUST)
        self.assertEqual(rc, 1)
        self.assertEqual(result["status"], "failed")
        self.assertIn("cannot record conformance result", result["error"])
        self.assertEqual(self.report.read_text(encoding="utf-8"), before)
        self.assertEqual(list(self.report.parent.glob(".gsp-620-release-conformance.json*")), [])

    def test_publish_preserves_the_records_permissions(self):
        self.write_tree()
        # An existing record keeps its mode, so publishing it does not take read access
        # away from other accounts on a shared checkout (mkstemp creates 0600).
        self.report.write_text("{}\n", encoding="utf-8")
        os.chmod(self.report, 0o640)
        rc, _ = self.run_oracle(oracle.EXPECTED_RUST)
        self.assertEqual(rc, 0)
        self.assertEqual(self.report.stat().st_mode & 0o777, 0o640)

        # A deliberately locked record stays locked rather than being republished
        # world-readable, which would expose it to accounts that could not read it.
        os.chmod(self.report, 0o000)
        rc, _ = self.run_oracle(oracle.EXPECTED_RUST)
        self.assertEqual(rc, 0)
        self.assertEqual(self.report.stat().st_mode & 0o777, 0o000)

        # A record published for the first time is not left owner-only either.
        self.report.unlink()
        rc, _ = self.run_oracle(oracle.EXPECTED_RUST)
        self.assertEqual(rc, 0)
        self.assertTrue(self.report.stat().st_mode & 0o044)

    def test_default_report_destination_is_the_repository_record(self):
        # Real runs (and no report_path) must still target the repository-level file.
        self.assertEqual(
            oracle.CONFORMANCE_REPORT,
            ORACLE.resolve().parent.parent / "reports" / "gsp-620-release-conformance.json",
        )

    def test_unsupported_release_is_skipped(self):
        self.write_tree()
        (self.root / "version.mk").write_text(
            "NVIDIA_VERSION = 619.99.99\n", encoding="utf-8"
        )
        rc, result = self.run_oracle(oracle.EXPECTED_RUST)
        self.assertEqual(rc, 2)
        self.assertEqual(result["status"], "skipped")
        self.assertEqual(result["source_version"], "619.99.99")
        self.assertIn(
            f"expected NVIDIA_VERSION {' or '.join(oracle.EXPECTED_SOURCE_VERSIONS)}",
            result["error"],
        )

    def test_compile_and_probe_timeouts_fail_without_changing_record(self):
        self.write_tree()
        rc, _ = self.run_oracle(oracle.EXPECTED_RUST)
        self.assertEqual(rc, 0)
        before = self.report.read_text(encoding="utf-8")

        output = io.StringIO()
        with (
            patch.object(oracle, "OPEN_GPU_ROOT", str(self.root)),
            patch.object(
                oracle,
                "_run_isolated",
                side_effect=subprocess.TimeoutExpired(cmd=["gcc"], timeout=oracle.COMPILE_TIMEOUT),
            ) as mock_iso,
            contextlib.redirect_stdout(output),
        ):
            rc = oracle.main(report_path=self.report)
        result = json.loads(output.getvalue())
        self.assertEqual(rc, 1)
        self.assertEqual(result["status"], "failed")
        self.assertFalse(result["passed"])
        self.assertIn("cannot run C compiler", result["error"])
        self.assertEqual(mock_iso.call_count, 1)
        self.assertEqual(mock_iso.call_args.kwargs.get("timeout"), oracle.COMPILE_TIMEOUT)
        self.assertEqual(self.report.read_text(encoding="utf-8"), before)

        output = io.StringIO()
        with (
            patch.object(oracle, "OPEN_GPU_ROOT", str(self.root)),
            patch.object(
                oracle,
                "_run_isolated",
                side_effect=[
                    subprocess.CompletedProcess(["gcc"], 0, "", ""),
                    subprocess.TimeoutExpired(cmd=["probe"], timeout=oracle.PROBE_TIMEOUT),
                ],
            ) as mock_iso,
            contextlib.redirect_stdout(output),
        ):
            rc = oracle.main(report_path=self.report)
        result = json.loads(output.getvalue())
        self.assertEqual(rc, 1)
        self.assertEqual(result["status"], "failed")
        self.assertFalse(result["passed"])
        self.assertIn("cannot read C probe result", result["error"])
        self.assertEqual(mock_iso.call_count, 2)
        self.assertEqual(mock_iso.call_args_list[0].kwargs.get("timeout"), oracle.COMPILE_TIMEOUT)
        self.assertEqual(mock_iso.call_args_list[1].kwargs.get("timeout"), oracle.PROBE_TIMEOUT)
        self.assertEqual(self.report.read_text(encoding="utf-8"), before)

    def test_compile_timeout_kills_surviving_compiler_descendant(self):
        self.write_tree()
        rc, _ = self.run_oracle(oracle.EXPECTED_RUST)
        self.assertEqual(rc, 0)
        before = self.report.read_text(encoding="utf-8")

        fake_bin = self.root / "fake_bin"
        fake_bin.mkdir()
        worker_pid_file = self.root / "cc1.pid"
        worker_code = (
            f"import os, pathlib, signal, time; "
            f"signal.signal(signal.SIGTERM, signal.SIG_IGN); "
            f"pathlib.Path({str(worker_pid_file)!r}).write_text(str(os.getpid()), encoding='utf-8'); "
            f"time.sleep(60)"
        )
        fake_gcc = fake_bin / "gcc"
        fake_gcc.write_text(
            f"#!{sys.executable}\n"
            f"import os, signal, subprocess, sys, time\n"
            f"subprocess.Popen([sys.executable, '-c', {worker_code!r}], "
            f"stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)\n"
            f"signal.signal(signal.SIGTERM, lambda *_: os._exit(0))\n"
            f"time.sleep(60)\n",
            encoding="utf-8",
        )
        fake_gcc.chmod(0o755)

        real_popen = subprocess.Popen
        real_collect = oracle._collect_unreaped
        received_timeouts = []

        def rewrite_gcc(cmd, **kwargs):
            cmd = [str(fake_gcc), *cmd[1:]] if cmd and cmd[0] == "gcc" else cmd
            return real_popen(cmd, **kwargs)

        def wait_worker_then_timeout(proc, cmd, timeout):
            received_timeouts.append(timeout)
            deadline = time.monotonic() + 5.0
            while time.monotonic() < deadline:
                if worker_pid_file.exists() and worker_pid_file.read_text(encoding="utf-8").strip():
                    break
                time.sleep(0.02)
            return real_collect(proc, cmd, 0.05)

        output = io.StringIO()
        with (
            patch.object(oracle, "OPEN_GPU_ROOT", str(self.root)),
            patch.object(oracle.subprocess, "Popen", side_effect=rewrite_gcc),
            patch.object(oracle, "_collect_unreaped", side_effect=wait_worker_then_timeout),
            contextlib.redirect_stdout(output),
        ):
            rc = oracle.main(report_path=self.report)

        result = json.loads(output.getvalue())
        self.assertEqual(received_timeouts, [oracle.COMPILE_TIMEOUT])
        self.assertEqual(rc, 1)
        self.assertEqual(result["status"], "failed")
        self.assertFalse(result["passed"])
        self.assertIn("cannot run C compiler", result["error"])
        self.assertEqual(self.report.read_text(encoding="utf-8"), before)

        worker_pid = int(worker_pid_file.read_text(encoding="utf-8").strip())
        self.assertTrue(
            self._wait_pid_terminated(worker_pid),
            "compiler descendant ignoring SIGTERM must be killed on timeout",
        )

    @staticmethod
    def _is_pid_running(pid: int) -> bool:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return False
        try:
            stat = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8")
        except (FileNotFoundError, ProcessLookupError):
            return False
        rparen = stat.rfind(")")
        if rparen != -1:
            fields = stat[rparen + 2 :].split()
            if fields and fields[0] in ("Z", "X", "x"):
                return False
        return True

    def _wait_pid_terminated(self, pid: int, timeout: float = 3.0) -> bool:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if not self._is_pid_running(pid):
                return True
            time.sleep(0.02)
        return not self._is_pid_running(pid)

    def _ensure_signal_active(self, sig):
        previous = signal.getsignal(sig)
        if previous == signal.SIG_IGN:
            fallback = signal.default_int_handler if sig == signal.SIGINT else signal.SIG_DFL
            signal.signal(sig, fallback)
            self.addCleanup(signal.signal, sig, previous)
            return fallback
        return previous

    def test_interrupt_after_leader_exit_kills_pipe_holding_descendant(self):
        for exception in (KeyboardInterrupt, SystemExit):
            with self.subTest(exception=exception):
                self._check_interrupt_after_leader_exit(exception)

    def _check_interrupt_after_leader_exit(self, exception):
        self.root.mkdir(parents=True, exist_ok=True)
        worker_pid_file = self.root / "pipe_holder.pid"
        worker_pid_file.unlink(missing_ok=True)
        worker_code = (
            f"import os, pathlib, signal, time; "
            f"signal.signal(signal.SIGTERM, signal.SIG_IGN); "
            f"pathlib.Path({str(worker_pid_file)!r}).write_text(str(os.getpid()), encoding='utf-8'); "
            f"time.sleep(60)"
        )
        # Leader spawns a descendant inheriting stdout/stderr pipes, then exits immediately.
        leader_code = (
            f"import subprocess, sys; "
            f"subprocess.Popen([sys.executable, '-c', {worker_code!r}])"
        )
        def interrupt_after_leader_exits(proc, cmd, timeout):
            deadline = time.monotonic() + 5.0
            while time.monotonic() < deadline:
                if (
                    worker_pid_file.exists()
                    and worker_pid_file.read_text(encoding="utf-8").strip()
                    and oracle._wait_leader_unreaped(proc.pid, 0.0)
                ):
                    break
                time.sleep(0.02)
            else:
                self.fail("worker readiness and leader exit were not confirmed")
            if exception is SystemExit:
                signal.raise_signal(signal.SIGTERM)
                self.fail("SIGTERM did not interrupt collection")
            signal.raise_signal(signal.SIGINT)
            self.fail("SIGINT did not interrupt collection")

        previous_sigterm = self._ensure_signal_active(signal.SIGTERM)
        previous_sigint = self._ensure_signal_active(signal.SIGINT)
        with (
            patch.object(oracle, "_collect_unreaped", side_effect=interrupt_after_leader_exits),
            self.assertRaises(exception),
        ):
            oracle._run_isolated([sys.executable, "-c", leader_code], timeout=5.0, grace=0.05)

        self.assertEqual(signal.getsignal(signal.SIGTERM), previous_sigterm)
        self.assertEqual(signal.getsignal(signal.SIGINT), previous_sigint)
        worker_pid = int(worker_pid_file.read_text(encoding="utf-8").strip())
        self.assertTrue(
            self._wait_pid_terminated(worker_pid),
            "pipe-holding descendant must be killed on cancellation even after leader exits",
        )

    def test_signal_during_popen_startup_kills_process_group(self):
        for sig, expected_exc in (
            (signal.SIGINT, KeyboardInterrupt),
            (signal.SIGTERM, SystemExit),
        ):
            with self.subTest(signal=sig.name):
                self._check_signal_during_popen_startup(sig, expected_exc)

    def _check_signal_during_popen_startup(self, sig, expected_exc):
        self.root.mkdir(parents=True, exist_ok=True)
        worker_pid_file = self.root / f"startup_{sig.name}.pid"
        worker_pid_file.unlink(missing_ok=True)
        worker_code = (
            f"import os, pathlib, signal, time; "
            f"signal.signal(signal.SIGTERM, signal.SIG_IGN); "
            f"signal.signal(signal.SIGINT, signal.SIG_IGN); "
            f"pathlib.Path({str(worker_pid_file)!r}).write_text(str(os.getpid()), encoding='utf-8'); "
            f"time.sleep(60)"
        )
        leader_code = (
            f"import subprocess, sys, time; "
            f"subprocess.Popen([sys.executable, '-c', {worker_code!r}]); "
            f"time.sleep(60)"
        )

        real_popen = subprocess.Popen
        spawned: list[subprocess.Popen[bytes]] = []

        def cleanup_spawned():
            for proc in spawned:
                try:
                    os.killpg(proc.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                for stream in (proc.stdout, proc.stderr):
                    if stream is not None:
                        stream.close()
                try:
                    proc.wait(timeout=1)
                except subprocess.TimeoutExpired:
                    pass

        self.addCleanup(cleanup_spawned)

        def popen_with_startup_signal(cmd, **kwargs):
            proc = real_popen(cmd, **kwargs)
            spawned.append(proc)
            deadline = time.monotonic() + 5.0
            while time.monotonic() < deadline:
                if worker_pid_file.exists() and worker_pid_file.read_text(encoding="utf-8").strip():
                    break
                time.sleep(0.02)
            else:
                self.fail("worker readiness was not confirmed before raising startup signal")
            signal.raise_signal(sig)
            return proc

        previous_sigterm = self._ensure_signal_active(signal.SIGTERM)
        previous_sigint = self._ensure_signal_active(signal.SIGINT)
        with (
            patch.object(oracle.subprocess, "Popen", side_effect=popen_with_startup_signal),
            patch.object(
                oracle,
                "_collect_unreaped",
                side_effect=AssertionError("_collect_unreaped should not run after startup signal"),
            ),
            self.assertRaises(expected_exc) as cm,
        ):
            oracle._run_isolated([sys.executable, "-c", leader_code], timeout=5.0, grace=0.05)

        if expected_exc is SystemExit:
            self.assertEqual(cm.exception.code, 128 + sig)
        self.assertEqual(signal.getsignal(signal.SIGTERM), previous_sigterm)
        self.assertEqual(signal.getsignal(signal.SIGINT), previous_sigint)
        self.assertEqual(len(spawned), 1)
        leader_pid = spawned[0].pid
        worker_pid = int(worker_pid_file.read_text(encoding="utf-8").strip())
        self.assertTrue(
            self._wait_pid_terminated(leader_pid),
            f"leader must be killed when {sig.name} arrives during Popen startup",
        )
        self.assertTrue(
            self._wait_pid_terminated(worker_pid),
            f"descendant must be killed when {sig.name} arrives during Popen startup",
        )


if __name__ == "__main__":
    unittest.main()
