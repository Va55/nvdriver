"""Offline telemetry consumer contract fixtures using synthetic sysfs."""

import errno
import io
import json
import subprocess
import sys
import tempfile
import time
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

if __package__:
    from . import test_nvdriver_status as fixture
else:
    import test_nvdriver_status as fixture

# The status fixture puts the repository's tools directory on sys.path.
import collect_field_report as collector
import nvdriver_pcie_counters as pcie_counters

status = fixture.status
PEER_BDF, TARGET_BDF = fixture.PEER_BDF, fixture.TARGET_BDF


SEQUENCE = "vram_snapshot_seq"
COUNTS = ("vram_total_bytes", "vram_heap_total_bytes",
          "vram_heap_free_bytes", "vram_largest_free_bytes")
MIB = 1 << 20
QUADRO = (32768 * MIB, 32492 * MIB, 32492 * MIB, 8192 * MIB)
TESLA = (16384 * MIB, 16140 * MIB, 16012 * MIB, 8192 * MIB)
METRICS = ("vram_client_used", "vram_usable", "vram_reserved", "vram_largest_free")


def _write_snapshot(group, counts, revision):
    for name, value in zip(COUNTS, counts, strict=True):
        (group / name).write_text(f"{value}\n")
    (group / SEQUENCE).write_text(f"{revision}\n")


class VramFixture(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.sysfs = self.root / "sys"
        fixture._stage_consumer_tree(self.sysfs, TARGET_BDF, {"text": "0\n", "foreign_hwmon": True})
        devices = self.sysfs / "devices"
        (devices / TARGET_BDF / "device").write_text("0x1dba\n")
        self.target = devices / TARGET_BDF / "nvdriver"
        self.peer = devices / PEER_BDF / "nvdriver"
        _write_snapshot(self.target, QUADRO, 20)
        _write_snapshot(self.peer, TESLA, 22)
        (self.target / "bar1_static_bytes").write_text("8589934592\n")
        proc_decoy = self.root / "proc/driver/nvidia/gpus" / TARGET_BDF
        proc_decoy.mkdir(parents=True)
        (proc_decoy / "memory").write_text("Total: 1024\nFree: 512\n")
        (self.sysfs / "class/hwmon/hwmon7/mem_util_pct").write_text("99\n")

    def _samples(self, bdf=TARGET_BDF):
        return status.observe_vram(bdf, self.sysfs)

    def _assert_samples(self, samples, state, values=None, *, bdf=TARGET_BDF, code=None):
        self.assertEqual(set(samples), set(METRICS))
        for name, value in zip(METRICS, values or (None,) * len(METRICS), strict=True):
            sample = samples[name]
            self.assertEqual(sample["bdf"], bdf)
            self.assertEqual(sample["unit"], "B")
            self.assertEqual(sample["state"], state)
            self.assertEqual(sample["value"], value)
            self.assertEqual(sample["evidence_tier"], "synthetic")
            self.assertIs(type(sample["observed_at_ns"]), int)
            self.assertGreaterEqual(sample["observed_at_ns"], 0)
            self.assertNotIn("acquired_at_ns", sample)
            self.assertEqual(sample.get("errno"), code)
        self.assertEqual(len({sample["observed_at_ns"] for sample in samples.values()}), 1)


class VramConsumerTests(VramFixture):
    def test_discovery_and_two_bdfs_do_not_read_proc_bar1_activity_or_sensors(self):
        # Identical PCI IDs with different full BDFs and independent allocator data.
        (self.peer.parent / "device").write_text("0x1dba\n")
        reads = []
        read_line = status._sysfs_line

        def checked_read(path, **kwargs):
            path = Path(path)
            if path.is_absolute():
                self.assertTrue(path.is_relative_to(self.sysfs))
                self.assertNotIn("proc", path.parts)
            self.assertNotIn(path.name, {"mem_util_pct", "bar1_static_bytes", "temp3_input"})
            reads.append(path.name)
            return read_line(path, **kwargs)

        with mock.patch.object(status, "_sysfs_line", side_effect=checked_read):
            report = status.discover(self.sysfs)
            self.assertFalse(report["driver"]["owns_nvidia_procfs"])
            self.assertEqual([gpu["bdf"] for gpu in report["devices"]], [TARGET_BDF, PEER_BDF])
            self.assertFalse(set(reads) & {SEQUENCE, *COUNTS})
            self._assert_samples(self._samples(), "valid", (0, QUADRO[1], 276 * MIB, QUADRO[3]))
            self._assert_samples(self._samples(PEER_BDF), "valid",
                                 (128 * MIB, TESLA[1], 244 * MIB, TESLA[3]), bdf=PEER_BDF)
        self.assertEqual(reads.count(SEQUENCE), 4)

    def test_pcie_link_preserves_independent_readings_and_does_not_require_binding(self):
        device = self.target.parent
        (device / "driver").unlink()
        (device / "current_link_speed").write_text("8.0 GT/s PCIe\n")
        (device / "current_link_width").write_text("16\n")
        readings = fixture._run_status(self.sysfs, "--pcie-link", TARGET_BDF)["samples"]
        self.assertEqual(readings["current_link_speed"]["value"], 8.0)
        self.assertEqual(readings["current_link_width"]["value"], 16)
        (device / "current_link_speed").write_text("Unknown\n")
        (device / "current_link_width").write_text("16 lanes\n")
        readings = status.observe_pcie_link(TARGET_BDF, self.sysfs)
        self.assertEqual(readings["current_link_speed"]["state"], "unavailable")
        self.assertEqual(readings["current_link_width"]["state"], "malformed")
        self.assertTrue(all(sample["value"] is None for sample in readings.values()))

    def test_pcie_link_width_rejects_reserved_encodings(self):
        device = self.target.parent
        (device / "current_link_speed").write_text("8.0 GT/s PCIe\n")
        cases = [(width, "valid", width) for width in (1, 2, 4, 8, 12, 16, 32)]
        cases.extend([(0, "unavailable", None), (63, "malformed", None), (3, "malformed", None)])
        for width, state, value in cases:
            with self.subTest(width=width):
                (device / "current_link_width").write_text(f"{width}\n")
                readings = status.observe_pcie_link(TARGET_BDF, self.sysfs)
                self.assertEqual(readings["current_link_speed"]["value"], 8.0)
                sample = readings["current_link_width"]
                self.assertEqual((sample["state"], sample["value"]), (state, value))

    @staticmethod
    def _counter_result():
        payload = {key: ["valid", 0, None] for key in pcie_counters.QUERIES}
        payload["dram_ecc_corrected"] = ["unsupported", None, 3]
        return subprocess.CompletedProcess([], 0, json.dumps(payload))

    def test_pcie_counter_states_preserve_zero_and_bound_worker(self):
        runner = mock.Mock(return_value=self._counter_result())
        readings = pcie_counters.observe_pcie_counters(TARGET_BDF, self.sysfs, runner=runner)
        self.assertEqual(runner.call_args.args[0][-1], TARGET_BDF)
        self.assertEqual(runner.call_args.kwargs["timeout"], 5)
        self.assertEqual(readings["pcie_replay"]["value"], 0)
        self.assertEqual(readings["pcie_replay"]["state"], "valid")
        self.assertIsNone(readings["dram_ecc_corrected"]["value"])
        self.assertEqual(readings["dram_ecc_corrected"]["nvml_status"], 3)
        runner.side_effect = subprocess.TimeoutExpired("counter worker", 5)
        readings = pcie_counters.observe_pcie_counters(TARGET_BDF, self.sysfs, runner=runner)
        self._assert_counter_gap(readings, "timed_out")
        runner.reset_mock()
        (self.target.parent / "driver").unlink()
        readings = pcie_counters.observe_pcie_counters(TARGET_BDF, self.sysfs, runner=runner)
        self._assert_counter_gap(readings, "missing_driver")
        runner.assert_not_called()

    def _assert_counter_gap(self, samples, state):
        self.assertEqual(set(samples), set(pcie_counters.QUERIES))
        for sample in samples.values():
            self.assertEqual(sample["state"], state)
            self.assertIsNone(sample["value"])

    def test_pcie_counters_bound_reap_of_stuck_worker(self):
        proc = mock.MagicMock()
        proc.__enter__.return_value = proc
        proc.returncode = None
        proc.pid = 1234
        proc.communicate.side_effect = subprocess.TimeoutExpired("worker", 5)

        def stuck(timeout=None):
            self.assertEqual(timeout, 0.2, "unbounded worker reap")
            raise subprocess.TimeoutExpired("worker", timeout)

        proc.wait.side_effect = stuck
        with mock.patch.object(subprocess, "Popen", return_value=proc) as start:
            samples = pcie_counters.observe_pcie_counters(TARGET_BDF, self.sysfs)
        self._assert_counter_gap(samples, "timed_out")
        start.assert_called_once_with(mock.ANY, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                      stderr=subprocess.DEVNULL, text=True, close_fds=True)
        self.assertEqual(proc.mock_calls, [
            mock.call.communicate(timeout=5), mock.call.kill(), mock.call.stdout.close(),
            mock.call.stderr.close(), mock.call.wait(timeout=0.2),
        ])

    def test_pcie_counters_return_while_real_child_holds_stdout(self):
        # Deliver an ignored signal in place of SIGKILL to model a task that
        # remains alive with the write end open. Cleanup sends the real SIGKILL.
        script = "import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(15)"
        child = subprocess.Popen([sys.executable, "-B", "-c", script], stdout=subprocess.PIPE, text=True)
        self.addCleanup(child.wait, timeout=2)
        self.addCleanup(child.kill)
        self.addCleanup(child.stdout.close)
        with mock.patch.object(subprocess, "Popen", return_value=child), \
                mock.patch.object(child, "kill", child.terminate):
            start = time.monotonic()
            samples = pcie_counters.observe_pcie_counters(TARGET_BDF, self.sysfs)
            elapsed = time.monotonic() - start
        self._assert_counter_gap(samples, "timed_out")
        self.assertLess(elapsed, 8)
        self.assertIsNone(child.poll())
        self.assertTrue(child.stdout.closed)

    def test_pcie_counter_worker_errors_are_unavailable(self):
        for code, output in ((1, self._counter_result().stdout), (0, "{"), (0, "{}"), (0, "null")):
            with self.subTest(code=code, output=output):
                runner = mock.Mock(return_value=subprocess.CompletedProcess([], code, output))
                samples = pcie_counters.observe_pcie_counters(TARGET_BDF, self.sysfs, runner=runner)
                self._assert_counter_gap(samples, "unavailable")
        with mock.patch.object(subprocess, "Popen", side_effect=OSError(errno.EIO, "spawn")):
            samples = pcie_counters.observe_pcie_counters(TARGET_BDF, self.sysfs)
        self._assert_counter_gap(samples, "unavailable")

    def test_pcie_counter_worker_closes_pipes(self):
        for error in (None, OSError(errno.EIO, "pipe"), subprocess.TimeoutExpired("worker", 5)):
            with self.subTest(error=error):
                proc = mock.Mock(returncode=0, stderr=None)
                proc.communicate.return_value = self._counter_result().stdout, None
                proc.communicate.side_effect = error
                proc.kill.side_effect = ProcessLookupError()
                with mock.patch.object(subprocess, "Popen", return_value=proc):
                    samples = pcie_counters.observe_pcie_counters(TARGET_BDF, self.sysfs)
                proc.stdout.close.assert_called_once_with()
                if error is None:
                    self.assertEqual(samples["pcie_tx"]["state"], "valid")
                    proc.kill.assert_not_called()
                    proc.wait.assert_not_called()
                else:
                    self._assert_counter_gap(samples, "unavailable" if isinstance(error, OSError) else "timed_out")
                    proc.wait.assert_called_once_with(timeout=0.2)

    def test_pcie_counters_gate_before_starting_worker(self):
        for path, value, state in (
            ("nvdriver/diagnostic_only", "1", "unsupported"),
            ("nvdriver/aer_recovering", "1", "unavailable"),
            ("power/runtime_status", "suspended", "unavailable"),
            ("nvdriver/chip_id", "0x170", "unsupported"),
            ("device", "0x1db6", "unsupported"),
        ):
            with self.subTest(path=path):
                runner = mock.Mock(return_value=self._counter_result())
                fact = self.target.parent / path
                original = fact.read_text()
                fact.write_text(value + "\n")
                samples = pcie_counters.observe_pcie_counters(TARGET_BDF, self.sysfs, runner=runner)
                fact.write_text(original)
                runner.assert_not_called()
                self._assert_counter_gap(samples, state)

    def test_pcie_counters_recheck_binding_before_launch(self):
        read_guard = status._read_sample_guard
        runner = mock.Mock()

        def rebind(device, fd):
            guard = read_guard(device, fd)
            fixture._replace_binding_group(self.target)
            return guard

        with mock.patch.object(status, "_read_sample_guard", side_effect=rebind):
            samples = pcie_counters.observe_pcie_counters(TARGET_BDF, self.sysfs, runner=runner)
        runner.assert_not_called()
        self._assert_counter_gap(samples, "removed")

    def test_pcie_counters_discard_worker_results_and_errors_after_rebind(self):
        for error in (None, subprocess.TimeoutExpired("worker", 5), PermissionError(errno.EACCES, "worker")):
            with self.subTest(error=error), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                device = fixture._stage_pci(root, TARGET_BDF, "nvidia_rs")

                def rebind(*_, failure=error, group=device / "nvdriver", **_kwargs):
                    fixture._replace_binding_group(group)
                    if failure:
                        raise failure
                    return self._counter_result()

                samples = pcie_counters.observe_pcie_counters(TARGET_BDF, root, runner=rebind)
                self._assert_counter_gap(samples, "removed")
                for sample in samples.values():
                    self.assertNotIn("nvml_status", sample)
                    self.assertNotIn("errno", sample)

    def test_pcie_counters_discard_readings_across_resume(self):
        def resume(*_args, **_kwargs):
            (self.peer / "resume_count").write_text("1\n")
            return self._counter_result()

        samples = pcie_counters.observe_pcie_counters(PEER_BDF, self.sysfs, runner=resume)
        self._assert_counter_gap(samples, "unavailable")

    def test_old_driver_foreign_driver_and_partial_file_set(self):
        (self.target / SEQUENCE).unlink()
        self._assert_samples(self._samples(), "unsupported", code="ENOENT")

        old_bdf = "0000:05:00.0"
        old = fixture._stage_pci(self.sysfs, old_bdf, "nvidia_rs")
        (old / "nvdriver").rename(old / "old-abi")
        self._assert_samples(self._samples(old_bdf), "unsupported", bdf=old_bdf, code="ENOENT")

        stock_bdf = "0000:06:00.0"
        fixture._stage_pci(self.sysfs, stock_bdf, "nvidia")
        fixture._stage_hwmon(self.sysfs, stock_bdf, 12, "nvdriver", "97000\n")
        self._assert_samples(self._samples(stock_bdf), "missing_driver", bdf=stock_bdf)

        _write_snapshot(self.target, QUADRO, 20)
        (self.target / COUNTS[-1]).unlink()
        self._assert_samples(self._samples(), "unavailable", code="ENOENT")

    def test_explicit_errno_on_one_value_withholds_whole_tuple(self):
        read_line = status._sysfs_line
        for error, expected in [(errno.EACCES, "denied"), (errno.EPERM, "denied"),
                                (errno.ENODATA, "unavailable"), (errno.ENODEV, "removed"),
                                (errno.ETIMEDOUT, "timed_out")]:
            with self.subTest(error=error):
                def read(path, *, error=error, **kwargs):
                    if path == COUNTS[2]:
                        raise OSError(error, "scripted drawbridge-credential")
                    return read_line(path, **kwargs)

                with mock.patch.object(status, "_sysfs_line", side_effect=read):
                    self._assert_samples(self._samples(), expected, code=errno.errorcode[error])

    def test_saved_inactive_and_recovery_states_do_not_read_snapshot(self):
        read_line = status._sysfs_line

        def guarded_read(path, **kwargs):
            self.assertNotIn(Path(path).name, (SEQUENCE, *COUNTS))
            return read_line(path, **kwargs)

        for attr, value, state in [
            (self.target / "diagnostic_only", "1", "unsupported"),
            (self.target / "aer_recovering", "1", "unavailable"),
            (self.target / "system_resume_failed", "1", "unavailable"),
            (self.target.parent / "power/runtime_status", "suspended", "unavailable"),
        ]:
            with self.subTest(attr=attr):
                original = attr.read_text()
                attr.write_text(f"{value}\n")
                try:
                    with mock.patch.object(status, "_sysfs_line", side_effect=guarded_read):
                        self._assert_samples(self._samples(), state)
                finally:
                    attr.write_text(original)

    def test_seq_retry_and_persistent_churn_are_bounded(self):
        original = status._sysfs_line
        for revisions, state, first_attempt_counts in [
            ([20, 22, 24, 24], "valid", 4),
            ([20, 22, 24, 26], "unavailable", 4),
            ([21, 24, 24], "valid", 0),
            ([21, 23], "unavailable", 0),
            ([0, 0], "unavailable", 0),
        ]:
            with self.subTest(revisions=revisions):
                calls = []
                scripted = iter(revisions)

                def read(path, *, calls=calls, scripted=scripted, **kwargs):
                    if path == SEQUENCE:
                        calls.append(path)
                        return str(next(scripted))
                    if path in COUNTS:
                        calls.append(path)
                    return original(path, **kwargs)

                values = (0, QUADRO[1], 276 * MIB, QUADRO[3]) if state == "valid" else None
                with mock.patch.object(status, "_sysfs_line", side_effect=read):
                    self._assert_samples(self._samples(), state, values)
                self.assertEqual(calls.count(SEQUENCE), len(revisions))
                remaining_counts = 4 if len(revisions) >= 3 else 0
                self.assertEqual(sum(name in COUNTS for name in calls),
                                 first_attempt_counts + remaining_counts)

    def test_revision_retry_reads_all_counts_from_the_new_publication(self):
        read_line = status._sysfs_line
        changed = False

        def read(path, **kwargs):
            nonlocal changed
            value = read_line(path, **kwargs)
            if path == COUNTS[1] and not changed:
                changed = True
                _write_snapshot(self.target, TESLA, 24)
            return value

        with mock.patch.object(status, "_sysfs_line", side_effect=read):
            self._assert_samples(self._samples(), "valid",
                                 (128 * MIB, TESLA[1], 244 * MIB, TESLA[3]))
        self.assertTrue(changed)

    def test_one_retry_on_enodata_and_binding_replacement_during_final_guard(self):
        read_line = status._sysfs_line
        attempts = 0

        def read(path, **kwargs):
            nonlocal attempts
            if path == SEQUENCE:
                attempts += 1
                if attempts == 1:
                    raise OSError(errno.ENODATA, "publication crossed one file read")
            if attempts == 3 and Path(path).name == "runtime_status":
                fixture._replace_binding_group(self.target)
            return read_line(path, **kwargs)

        with mock.patch.object(status, "_sysfs_line", side_effect=read):
            self._assert_samples(self._samples(), "removed")
        self.assertEqual(attempts, 3)
        self._assert_samples(self._samples(), "valid", (0, QUADRO[1], 276 * MIB, QUADRO[3]))

    def test_resume_and_same_bdf_group_replacement_invalidate_one_observation(self):
        read_line = status._sysfs_line
        for kind, state in (("resume", "unavailable"), ("rebind", "removed")):
            with self.subTest(kind=kind):
                changed = False

                def read(path, *, kind=kind, **kwargs):
                    nonlocal changed
                    value = read_line(path, **kwargs)
                    if path == COUNTS[1] and not changed:
                        changed = True
                        if kind == "resume":
                            (self.target / "resume_count").write_text("1\n")
                        else:
                            fixture._replace_binding_group(self.target)
                    return value

                with mock.patch.object(status, "_sysfs_line", side_effect=read):
                    self._assert_samples(self._samples(), state)
                self.assertTrue(changed)
                self._assert_samples(self._samples(), "valid", (0, QUADRO[1], 276 * MIB, QUADRO[3]))
                self._assert_samples(self._samples(PEER_BDF), "valid",
                                     (128 * MIB, TESLA[1], 244 * MIB, TESLA[3]), bdf=PEER_BDF)

    def test_invalid_tuple_and_decimal_format_never_yield_partial_values(self):
        for counts in ((9, 10, 4, 1), (10, 9, 10, 1), (10, 9, 4, 5),
                       (10, 9, 4, -1), (1 << 64, 9, 4, 1), (1 << 53, 9, 4, 1)):
            with self.subTest(counts=counts):
                _write_snapshot(self.target, counts, 20)
                self._assert_samples(self._samples(), "malformed")
        for revision in (-2, 1 << 64):
            with self.subTest(revision=revision):
                _write_snapshot(self.target, (10, 9, 0, 0), revision)
                self._assert_samples(self._samples(), "malformed")
        _write_snapshot(self.target, (10, 9, 0, 0), (1 << 64) - 2)
        self._assert_samples(self._samples(), "valid", (9, 9, 1, 0))
        for body in (b"0", b"0x1\n", b"1 2\n", b"1\n2\n", b"9" * 64 + b"\n", b"\xff\n"):
            with self.subTest(body=body):
                (self.target / COUNTS[-1]).write_bytes(body)
                self._assert_samples(self._samples(), "malformed")

    def test_headless_vram_command_returns_shared_records(self):
        payload = fixture._run_status(self.sysfs, "--vram", TARGET_BDF)
        self._assert_samples(payload["samples"], "valid", (0, QUADRO[1], 276 * MIB, QUADRO[3]))


class Hbm2BindingTests(VramFixture):
    def _sample(self):
        return fixture._run_status(self.sysfs, "--hbm2", TARGET_BDF)["sample"]

    def test_old_driver_without_binding_group_reports_unsupported(self):
        self.target.rename(self.target.with_name("old-abi"))
        sample = self._sample()
        self.assertEqual((sample["state"], sample["value"], sample["errno"]),
                         ("unsupported", None, "ENOENT"))

    def test_unbind_while_opening_binding_group_reports_removed(self):
        group = self.sysfs / status.PCI_DEVICES / TARGET_BDF / "nvdriver"
        real_open = status.os.open

        def open_after_unbind(path, flags, **kwargs):
            if path == group:
                (self.target.parent / "driver").unlink()
                self.target.rename(self.target.with_name("retired"))
            return real_open(path, flags, **kwargs)

        with mock.patch.object(status.os, "open", side_effect=open_after_unbind):
            sample = self._sample()
        self.assertEqual((sample["state"], sample["value"], sample["errno"]),
                         ("removed", None, "ENOENT"))

    def test_unbind_during_failed_temperature_read_reports_removed(self):
        for error in (FileNotFoundError(errno.ENOENT, "scripted attribute removal"),
                      ValueError("scripted invalid line during removal")):
            with self.subTest(error=error):
                driver = self.target.parent / "driver"
                destination = driver.readlink()
                read_line = status._sysfs_line

                def read(path, *, driver=driver, error=error, read_line=read_line, **kwargs):
                    if path == "temp3_input":
                        driver.unlink()
                        raise error
                    return read_line(path, **kwargs)

                try:
                    with mock.patch.object(status, "_sysfs_line", side_effect=read):
                        sample = self._sample()
                    self.assertEqual((sample["state"], sample["value"], sample.get("errno")),
                                     ("removed", None, None))
                finally:
                    if not driver.is_symlink():
                        driver.symlink_to(destination)


class FieldReportTelemetryTests(VramFixture):
    def _report(self, *, hostname="drawbridge-host", **kwargs):
        etc = self.root / "etc"
        etc.mkdir(exist_ok=True)
        (etc / "os-release").write_text("ID=fixture\n")
        with mock.patch.object(collector, "collect_git_info", return_value={"status": "skipped"}):
            return collector.collect_report(
                repo_root=self.root / "missing", sys_root=self.sysfs,
                kernel_release="synthetic", kernel_output=self.root / "missing",
                firmware_root=self.root / "fw", etc_root=etc, usr_src_root=self.root / "usr-src",
                which=lambda _: None, lib_dirs=(), hostname=hostname,
                run_cmd=mock.Mock(side_effect=AssertionError("unexpected subprocess")), **kwargs,
            )

    def test_default_report_does_not_read_telemetry(self):
        with mock.patch.object(status, "_sysfs_line", side_effect=AssertionError("telemetry read")):
            report = self._report()
        self.assertNotIn("telemetry", report)
        self.assertNotIn("### Telemetry", collector.format_markdown(report))

    def test_opt_in_report_shares_typed_records(self):
        secret_uuid = "12345678-1234-5678-9abc-def012345678"
        (self.target / COUNTS[2]).write_text("drawbridge-host\n")
        (self.target.parent / "current_link_speed").write_text("8.0 GT/s PCIe\n")
        (self.target.parent / "current_link_width").write_text("16\n")
        parameters = self.sysfs / "module/nvidia_rs/parameters"
        parameters.mkdir()
        (parameters / "note").write_text(f"drawbridge-host /home/drawbridge-user/GPU-{secret_uuid}\n")
        read_line = status._sysfs_line
        reads = []

        def read(path, **kwargs):
            if path == "temp3_input" or path == SEQUENCE:
                reads.append(path)
            return read_line(path, **kwargs)

        with mock.patch.object(status, "_sysfs_line", side_effect=read):
            selected = self._report(telemetry_bdfs=(TARGET_BDF, PEER_BDF, TARGET_BDF))
        self.assertTrue(selected["redacted"])
        by_bdf = {record["bdf"]: record["samples"] for record in selected["telemetry"]}
        self.assertEqual(len(selected["telemetry"]), 2)
        self.assertEqual(set(by_bdf), {TARGET_BDF, PEER_BDF})
        self.assertEqual(reads.count("temp3_input"), 2)
        self.assertLessEqual(reads.count(SEQUENCE), 4)
        for bdf in by_bdf:
            direct = {**self._samples(bdf), "hbm2": status.observe_hbm2(bdf, self.sysfs),
                      **status.observe_pcie_link(bdf, self.sysfs)}
            for key, expected in direct.items():
                actual = by_bdf[bdf][key]
                self.assertEqual({k: v for k, v in actual.items() if k != "observed_at_ns"},
                                 {k: v for k, v in expected.items() if k != "observed_at_ns"})
        self.assertEqual(by_bdf[TARGET_BDF]["hbm2"]["value"], 0)
        self.assertEqual(by_bdf[TARGET_BDF]["current_link_width"]["value"], 16)
        self.assertEqual(by_bdf[TARGET_BDF]["vram_usable"]["state"], "malformed")
        for output in (json.dumps(selected), collector.format_markdown(selected)):
            self.assertIn(TARGET_BDF, output)
            self.assertIn(PEER_BDF, output)
            self.assertIn("malformed", output)
            for secret in ("drawbridge-host", "drawbridge-user", secret_uuid):
                self.assertNotIn(secret, output)
        self.assertNotIn(str(self.root), json.dumps(selected["telemetry"]))
        self.assertIn("<HOST>", json.dumps(selected))
        self.assertIn("GPU-<REDACTED>", json.dumps(selected))

    def test_redaction_preserves_typed_sources_that_match_host_name(self):
        selected = self._report(hostname="nvdriver", telemetry_bdfs=(TARGET_BDF,))
        samples = selected["telemetry"][0]["samples"]
        self.assertEqual(samples["vram_usable"]["source"], self._samples()["vram_usable"]["source"])

    def test_explicit_report_keeps_denied_and_readable_devices_without_discovery(self):
        blocked = self.sysfs / status.PCI_DEVICES / TARGET_BDF
        stat = Path.stat

        def check(path, *args, **kwargs):
            if path == blocked:
                raise PermissionError(errno.EACCES, "synthetic binding denial", str(path))
            return stat(path, *args, **kwargs)

        with mock.patch.object(Path, "stat", check), \
             mock.patch.object(status, "discover", side_effect=AssertionError("discovery attempted")):
            report = self._report(telemetry_bdfs=(TARGET_BDF, PEER_BDF))

        by_bdf = {record["bdf"]: record["samples"] for record in report["telemetry"]}
        denied = by_bdf[TARGET_BDF]
        self._assert_samples({name: denied[name] for name in METRICS}, "denied", code="EACCES")
        hbm = denied["hbm2"]
        self.assertEqual((hbm["state"], hbm["value"], hbm["errno"]), ("denied", None, "EACCES"))
        self.assertEqual(by_bdf[PEER_BDF]["hbm2"]["value"], 77000)
        self.assertEqual(by_bdf[PEER_BDF]["vram_usable"]["value"], TESLA[1])
        self.assertIn(f"| `{TARGET_BDF}` | HBM2 temperature | — | denied |", collector.format_markdown(report))
        self.assertNotIn(str(self.root), json.dumps(report["telemetry"]))

    def test_cli_validates_bdf_and_forwards_explicit_opt_in(self):
        out = io.StringIO()
        with mock.patch.object(collector, "collect_report", return_value={}) as collect, redirect_stdout(out):
            self.assertEqual(collector.main(["--json", "--telemetry", TARGET_BDF,
                                             "--telemetry", PEER_BDF]), 0)
        self.assertEqual(tuple(collect.call_args.kwargs["telemetry_bdfs"]), (TARGET_BDF, PEER_BDF))
        with (mock.patch.object(collector, "collect_report") as collect, redirect_stderr(io.StringIO()),
              self.assertRaises(SystemExit) as error):
            collector.main(["--telemetry", "04:00.0"])
        self.assertEqual(error.exception.code, 2)
        collect.assert_not_called()


if __name__ == "__main__":
    unittest.main()
