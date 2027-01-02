#!/usr/bin/env python3
"""Offline unit tests for tools/{dual_gpu_parity.py,gpu_binding.py,run_stage8b.sh}."""

from __future__ import annotations

import array
import contextlib
import errno
import fcntl
import inspect
import io
import itertools
import json
import os
import re
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import unittest
import uuid
from pathlib import Path
from unittest import mock

if __package__:
    from . import fake_root, processes, stop_signals
else:
    import fake_root
    import processes
    import stop_signals

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools"))

import dual_gpu_parity  # noqa: E402
import gpu_binding  # noqa: E402
import kernel_log  # noqa: E402
import take_host_lock  # noqa: E402

# For the code of another process that only pretends to be root.
FAKE_ROOT = f"import sys\nsys.path.insert(0, {str(ROOT / 'tests/offline')!r})\nimport fake_root\nfake_root.install()\n"


class DualGpuParityTests(unittest.TestCase):
    def test_suite_cache_tracks_the_ptx_target_header(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / "cuda_parity_suite.c"
            header = root / "cuda_ptx_target.h"
            suite = root / "cuda-parity-suite"
            for path in (source, header, suite):
                path.touch()
                os.utime(path, (1000, 1000))

            args = mock.Mock(gpu="v100")
            with (mock.patch.multiple(dual_gpu_parity, SUITE_SRC=source, SUITE_BIN=suite, OUT_DIR=root),
                  mock.patch.object(dual_gpu_parity, "dirty_sentinel"),
                  mock.patch.object(dual_gpu_parity, "sh") as build,
                  mock.patch.object(dual_gpu_parity, "check_health", return_value=(0, False)) as health,
                  contextlib.redirect_stdout(io.StringIO())):
                dual_gpu_parity.run_parity(args, mock.Mock(), "stock", "rust", "RUN")
                build.assert_not_called()
                health.assert_called_once_with()
                health.reset_mock()
                os.utime(header, (2000, 2000))
                build.side_effect = subprocess.CalledProcessError(1, "cc")
                with self.assertRaises(subprocess.CalledProcessError):
                    dual_gpu_parity.run_parity(args, mock.Mock(), "stock", "rust", "RUN")
                build.assert_called_once()
                health.assert_not_called()

    def test_suite_output_directory_exists_before_the_compile(self):
        class Compiled(Exception):
            pass

        with tempfile.TemporaryDirectory() as tmp:
            suite = Path(tmp) / "hardware-hello" / "cuda-parity-suite"

            def sh(command, **kwargs):
                self.assertTrue(suite.parent.is_dir())
                raise Compiled

            args = mock.Mock(gpu="v100")
            with (mock.patch.object(dual_gpu_parity, "SUITE_BIN", suite),
                  mock.patch.object(dual_gpu_parity, "OUT_DIR", Path(tmp) / "out"),
                  mock.patch.object(dual_gpu_parity, "dirty_sentinel"),
                  mock.patch.object(dual_gpu_parity, "sh", sh),
                  contextlib.redirect_stdout(io.StringIO()),
                  self.assertRaises(Compiled)):
                dual_gpu_parity.run_parity(args, mock.Mock(), "stock", "rust", "RUN")

    def setUp(self) -> None:
        for stop in gpu_binding.STOP_SIGNALS:  # main() changes them
            self.addCleanup(signal.signal, stop, signal.getsignal(stop))

    def test_health_is_told_by_the_value_that_it_judged(self) -> None:
        for told, want in (((12288, None), (12288, True)), ((128, "oops"), (128, False)), ((None, "cannot tell"), (None, False))):
            with (self.subTest(told=told), mock.patch.object(dual_gpu_parity, "kernel_health", side_effect=[told]),
                  contextlib.redirect_stdout(io.StringIO()) as output):
                self.assertEqual(dual_gpu_parity.check_health(), want)
                self.assertEqual("UNHEALTHY" in output.getvalue(), not want[1])

    def test_dmesg_timestamp_and_filter(self) -> None:
        sample = "\n".join([
            "[   10.500000] nvidia_rs: old line",
            "[   12.250000] unrelated kernel line",
            "[  100.125000] nvidia_rs: 0000:b3:00.0 4752001a 00000000",
            "[  101.000000] pci 0000:b3:00.0: unbound",
        ])
        self.assertEqual(dual_gpu_parity.last_dmesg_timestamp(sample), 101.0)
        filtered = dual_gpu_parity.filter_dmesg_since(sample, 12.25, "0000:b3:00.0")
        self.assertNotIn("old line", filtered)
        self.assertNotIn("unrelated", filtered)
        self.assertIn("4752001a 00000000", filtered)
        self.assertIn("unbound", filtered)

    def test_parse_last_json_skips_trailing_braced_noise(self) -> None:
        stdout = "\n".join([
            "starting test",
            '{"passed": true, "digest": "abc"}',
            "{non-json diagnostic line}",
            '{"diagnostic": "valid JSON but not a CUDA result"}',
        ])
        self.assertEqual(dual_gpu_parity.parse_last_json(stdout), {"passed": True, "digest": "abc"})

    def test_compare_distinct_gpu_uuids_but_keep_all_functional_fields(self) -> None:
        stock = {"passed": True, "uuid": "a" * 32, "attributes": {"clock_rate": 1300}}
        rust = {**stock, "uuid": "b" * 32}
        self.assertEqual(dual_gpu_parity.compare_suite_results(stock, rust), [])
        rust["attributes"] = {"clock_rate": 1200}
        diff = dual_gpu_parity.compare_suite_results(stock, rust)
        self.assertEqual(diff, [{"field": "attributes.clock_rate", "stock": 1300, "rust": 1200}])
        self.assertEqual(stock["uuid"], "a" * 32)
        self.assertEqual(rust["uuid"], "b" * 32)

    def test_compare_rejects_missing_invalid_and_shared_gpu_uuids(self) -> None:
        stock = {"passed": True, "uuid": "a" * 32}
        for uuid in (None, "malformed", "0" * 32, stock["uuid"]):
            with self.subTest(uuid=uuid):
                diffs = dual_gpu_parity.compare_suite_results(stock, {**stock, "uuid": uuid})
                self.assertEqual([diff["field"] for diff in diffs], ["uuid"])

    def test_main_passes_for_identical_results_from_distinct_devices(self) -> None:
        stock = {"passed": True, "uuid": "a" * 32, "kernel_digests": ["0x1234"]}
        rust = {**stock, "uuid": "b" * 32}
        stdout = iter([
            json.dumps(stock), "[   1.0] nvidia_rs: previous run", "", "", "", "", json.dumps(rust),
            "[   2.0] nvidia_rs: 0000:b3:00.0 4752001a 00000000", "",
        ])
        with tempfile.TemporaryDirectory() as td:
            base = Path(td)
            suite = base / "suite"
            suite.touch()
            report = base / "report.json"

            def fake_exists(path):
                if path == Path(f"/sys/bus/pci/devices/{dual_gpu_parity.RUST_BDF}/driver"):
                    return True
                return path == suite

            def fake_run(cmd, **_kwargs):
                return subprocess.CompletedProcess(cmd, 0, next(stdout), "")

            with (mock.patch.object(sys, "argv", ["dual_gpu_parity", "--no-rebind"]),
                  mock.patch.object(Path, "exists", fake_exists),
                  mock.patch.object(Path, "is_file", lambda path: path in (dual_gpu_parity.MODULE, dual_gpu_parity.HELPER)),
                  mock.patch.object(dual_gpu_parity.dma_retention, "state", return_value="free"),
                  mock.patch.multiple(dual_gpu_parity, SUITE_BIN=suite, SUITE_SRC=suite,
                                      REPORT_OUT=report, OUT_DIR=base, host_lock=self.free_lock),
                  mock.patch.multiple(gpu_binding, RUN_DIR=base, OLD_MARK_DIR=base),
                  mock.patch.object(dual_gpu_parity, "check_health", return_value=(0, True)),
                  mock.patch.object(dual_gpu_parity, "sh", side_effect=fake_run),
                  mock.patch.object(dual_gpu_parity, "sh_to_end", side_effect=fake_run),
                  mock.patch.object(dual_gpu_parity, "teardown_nvidia_rs", return_value=[]),
                  contextlib.redirect_stdout(io.StringIO())):
                self.assertEqual(dual_gpu_parity.main(), 0)
            result = json.loads(report.read_text())
            self.assertTrue(result["passed"])
            self.assertEqual(result["stock_result"], stock)
            self.assertEqual(result["rust_result"], rust)
            self.assertEqual(result["diffs"], [])

    @staticmethod
    def free_lock():
        """Stands in for host_lock(): no sudo, and nothing else holds it. The token of the run is RUN."""
        lock = os.memfd_create("lock")
        os.write(lock, b"RUN")
        return lock

    def run_pair(self, argv, unload_lines="", device_ids=None, marks=(), bound=(), fail=None, host_lock=None,
                 teardown_errors=(), old_marks=None, loaded=None, missing=None, helper_there=False, claim=False, real_teardown=False,
                 rival_bound=False, override=None, suite_status=0, foreign_mark=False, health=lambda _commands: (0, None)):
        """Run main() with every command recorded. Returns exit status, commands, files written and output.

        `marks` are the files in /run before the run, `old_marks` those in the checkout with their text. `bound`
        are the GPUs with a driver, `loaded` is (part of) the command with which nvidia_rs appears, "" for before
        the run, `missing` is a module file that was not built, `helper_there` that the helper module was loaded
        before or, as a function of the commands so far, whether it is now, `claim` that it holds a retained PCI
        claim, `rival_bound` that nvidia_rs has the GPU although the insmod of this run failed, `override` the
        driver_override of every GPU before the run, `suite_status` what the suite on nvidia_rs ends with, `foreign_mark` that
        somebody else marks the GPU right before this run does. `health` is what kernel_health() says after the commands
        so far. The token in the mark is TOKEN in the commands. `real_teardown` keeps teardown_nvidia_rs() and only records its
        commands. `fail` is (part of a command, exception it raises, or a function to call). An exception that leaves
        main() is returned as the status. Nothing here reads the PCI devices or /run of the host. `self.to_end` gets
        the commands that are waited for without a timeout, a teardown shows if Ctrl-C can reach it."""
        stock = {"passed": True, "uuid": "a" * 32, "kernel_digests": ["0x1234"]}
        commands: list[str] = []
        logs = iter(["[   1.0] nvidia_rs: previous run", unload_lines])
        device_ids = device_ids or {}
        real_read, real_exists, real_is_file = Path.read_text, Path.exists, Path.is_file
        teardown_nvidia_rs = dual_gpu_parity.teardown_nvidia_rs
        self.to_end = []

        def fake_run(cmd, **_kwargs):
            commands.append(cmd)
            if fail and fail[0] in cmd and (fail[0] != "sudo dmesg" or commands.count(cmd) == 2):
                if isinstance(fail[1], BaseException):
                    raise fail[1]
                fail[1]()
            out = ""
            status = 0
            if marking := re.search(r"gpu_binding.py (mark|unmark) (\S+) --lock-held \S+ --token (\S+)$", cmd):
                action, bdf, token = marking.groups()  # the real functions, on the files of this fixture
                if foreign_mark and action == "mark":
                    gpu_binding.dirty_sentinel(bdf).write_text("another run\n")
                try:
                    (gpu_binding.set_mark if action == "mark" else gpu_binding.take_mark)(bdf, gpu_binding.run_token(token))
                except (OSError, SystemExit):
                    if _kwargs.get("check", True):
                        raise subprocess.CalledProcessError(1, cmd) from None
            elif "gpu_binding.py restore" in cmd:
                gpu_binding.take_mark(*re.search(r" restore (\S+) --lock-held \S+ --after-teardown (\S+)$", cmd).groups())
            elif cmd == "sudo dmesg":
                out = next(logs)
            elif "rmapi_namespace_launcher" in cmd:
                out, status = json.dumps({**stock, "uuid": "b" * 32}), suite_status
            elif cmd.startswith("timeout 45 "):
                out = json.dumps(stock)
            return subprocess.CompletedProcess(cmd, status, out, "")

        def fake_run_to_end(cmd, **kwargs):
            self.to_end.append(cmd)
            return fake_run(cmd, **kwargs)

        def fake_teardown(bdf, modules, override_set):
            if real_teardown:
                return teardown_nvidia_rs(bdf, modules, override_set, run_cmd=fake_run_to_end, path_exists=lambda p: Path(p).exists())
            blocked = signal.pthread_sigmask(signal.SIG_BLOCK, ()) >= set(gpu_binding.STOP_SIGNALS)
            self.assertEqual(override_set, any("driver_override" in cmd for cmd in commands) and not (fail and "driver_override" in fail[0]))
            commands.append(f"teardown {bdf} {' '.join(modules)}".rstrip()
                            + ("" if blocked else ", can be interrupted"))
            return list(teardown_errors)

        def refuse_host(path):
            if path.is_relative_to("/sys"):
                raise AssertionError(f"looks at the host: {path}")

        def fake_read(path, *args, **kwargs):
            if path == Path("/proc/sys/kernel/random/boot_id"):
                return "this-boot\n"
            if path.name == "device" and path.is_relative_to("/sys/bus/pci/devices"):
                if path.parent.name not in device_ids:
                    raise FileNotFoundError(path)
                return device_ids[path.parent.name] + "\n"
            if override is not None and path.name == "driver_override":
                return override + "\n"
            refuse_host(path)
            return real_read(path, *args, **kwargs)

        def fake_exists(path, *args, **kwargs):
            if path.is_relative_to("/sys/bus/pci/devices"):
                if path.name == "driver_override":
                    return override is not None
                return path.name == "driver" and path.parent.name in bound
            if path.is_relative_to("/sys/bus/pci/drivers/nvidia_rs"):
                return rival_bound and any("insmod" in cmd and "nvidia_rs.ko" in cmd for cmd in commands)
            if path == Path("/sys/module/nvidia_rs"):
                return loaded is not None and (not loaded or any(loaded in cmd for cmd in commands))
            if path == Path("/sys/module/nvidia_rs_dma_retention"):
                return helper_there(commands) if callable(helper_there) else helper_there
            refuse_host(path)
            return real_exists(path, *args, **kwargs)

        def fake_is_file(path, *args, **kwargs):
            if path in (dual_gpu_parity.MODULE, dual_gpu_parity.HELPER):
                return path != missing
            refuse_host(path)
            return real_is_file(path, *args, **kwargs)

        with tempfile.TemporaryDirectory(prefix="with space ") as td:
            base = Path(td)
            suite = base / "suite"
            suite.touch()
            run = base / "run"
            run.mkdir()
            for name in marks:
                (run / name).touch()
            for name, text in (old_marks or {}).items():
                (base / name).write_text(text)
            output = io.StringIO()
            with (mock.patch.object(sys, "argv", ["dual_gpu_parity", *argv]),
                  mock.patch.object(Path, "read_text", fake_read),
                  mock.patch.object(Path, "exists", fake_exists),
                  mock.patch.object(Path, "is_file", fake_is_file),
                  mock.patch.object(dual_gpu_parity.dma_retention, "state", return_value="retained" if claim else "free"),
                  mock.patch.multiple(dual_gpu_parity, SUITE_BIN=suite, SUITE_SRC=suite,
                                      REPORT_OUT=base / "tracked.json", OUT_DIR=base,
                                      host_lock=host_lock or self.free_lock),
                  mock.patch.multiple(gpu_binding, RUN_DIR=run, OLD_MARK_DIR=base),
                  mock.patch.object(dual_gpu_parity, "kernel_health", lambda: health(commands)),
                  mock.patch.object(dual_gpu_parity, "sh", side_effect=fake_run),
                  mock.patch.object(dual_gpu_parity, "sh_to_end", side_effect=fake_run_to_end),
                  mock.patch.object(dual_gpu_parity, "teardown_nvidia_rs", side_effect=fake_teardown),
                  contextlib.redirect_stdout(output), contextlib.redirect_stderr(output)):
                try:
                    status = dual_gpu_parity.main()
                except SystemExit as exc:
                    status = exc.code
                except (subprocess.SubprocessError, KeyboardInterrupt) as exc:
                    status = exc
            files = {f.name: f.read_text() for f in (*base.iterdir(), *run.iterdir()) if f not in (suite, run)}
        for told in (commands, self.to_end):
            told[:] = [re.sub(r"[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}", "TOKEN", c.replace(str(suite), "SUITE").replace(
                str(run), "/run").replace(td, "OUT").replace(str(ROOT), "ROOT")) for c in told]
        return status, commands, files, output.getvalue()

    MARK = "nv-rs-dirty-0000:b3:00.0"
    SET_MARK = "sudo python3 ROOT/tools/gpu_binding.py mark 0000:b3:00.0 --lock-held RUN --token TOKEN"
    TEARDOWN = "teardown 0000:b3:00.0 nvidia_rs_dma_retention nvidia_rs"
    V100_NOTE = "[   2.0] nvidia_rs 0000:b3:00.0: bringup note 4752001a 00000000"
    P100_PAIR = ["--gpu", "p100", "--stock-bdf", "0000:41:00.0", "--rust-bdf", "0000:42:00.0"]
    P100_IDS = {"0000:41:00.0": "0x15f8", "0000:42:00.0": "0x15f8"}

    def test_default_pair_runs_the_same_commands_as_ever_and_keeps_a_mark_meanwhile(self) -> None:
        status, commands, files, _ = self.run_pair([], self.V100_NOTE)
        self.assertEqual(status, 0)
        cubin = "ROOT/target/hardware-hello/native_hello.sm70.cubin"
        self.assertEqual(commands, [
            f"timeout 45 SUITE {cubin} 0000:1a:00.0",
            "sudo dmesg",
            self.SET_MARK,
            "sudo insmod ROOT/kernel-open/nvidia_rs_dma_retention.ko",
            "sudo insmod ROOT/kernel-open/nvidia_rs.ko pci_target=0000:b3:00.0 runtime_engines=1",
            "echo nvidia_rs | sudo tee /sys/bus/pci/devices/0000:b3:00.0/driver_override >/dev/null",
            "echo 0000:b3:00.0 | sudo tee /sys/bus/pci/drivers/nvidia_rs/bind >/dev/null",
            "sudo timeout -k 5 45 python3 ROOT/tools/rmapi_namespace_launcher.py --gpu-node 0=/dev/nvidia-rs-rmapi-gpu0 "
            f"--bdf 0=0000:b3:00.0 --strace-out OUT/dual-gpu-parity.strace -- SUITE {cubin} 0000:b3:00.0",
            self.TEARDOWN,
            "sudo dmesg",
            "sudo python3 ROOT/tools/gpu_binding.py restore 0000:b3:00.0 --lock-held RUN --after-teardown TOKEN",
            f"timeout 20 ROOT/target/hardware-hello/native-hello {cubin} 0000:b3:00.0 317866785",
        ])
        # No kill and no timeout for whatever changes or uses the GPU of nvidia_rs.
        self.assertEqual([c for c in commands if c not in self.to_end and not c.startswith("teardown")], [
            f"timeout 45 SUITE {cubin} 0000:1a:00.0", "sudo dmesg", "sudo dmesg",
            f"timeout 20 ROOT/target/hardware-hello/native-hello {cubin} 0000:b3:00.0 317866785"])
        self.assertIs(json.loads(files["tracked.json"])["clean_unload"], True)
        self.assertNotIn(self.MARK, files)

    def test_bound_gpu_is_released_and_left_to_insmod(self) -> None:
        _, commands, _, _ = self.run_pair(["--no-rebind"], self.V100_NOTE, bound=("0000:1a:00.0", "0000:b3:00.0"))
        # The mark comes first: if it cannot be set, the GPU still has its driver.
        self.assertEqual(commands[2:4], [self.SET_MARK,
                                         "sudo python3 ROOT/tools/gpu_binding.py release 0000:b3:00.0 --lock-held RUN"])
        self.assertEqual(self.to_end[:2], commands[2:4])
        self.assertFalse([c for c in commands if "driver_override" in c or "/bind" in c])

    def test_default_pair_still_needs_the_unload_note(self) -> None:
        for argv, status in ((["--no-rebind"], 1), ([], 2)):
            with self.subTest(argv=argv):
                got, commands, files, _ = self.run_pair(argv, "[   2.0] nvidia_rs: 4752001a 00000065")
                self.assertEqual(got, status)
                self.assertIn(self.MARK, files)
                self.assertFalse([c for c in commands if "restore" in c])

    def test_suite_that_timed_out_on_nvidia_rs_ends_all_gpu_work(self) -> None:
        # The driver logged a clean unload, but a timeout is a stop signal of its own.
        for suite_status, argv, status in ((124, [], 2), (137, [], 2), (124, ["--no-rebind"], 1), (137, ["--no-rebind"], 1)):
            with self.subTest(suite_status=suite_status, argv=argv):
                got, commands, files, output = self.run_pair(argv, self.V100_NOTE, suite_status=suite_status)
                self.assertEqual((got, commands[-2:]), (status, [self.TEARDOWN, "sudo dmesg"]))
                self.assertIn(self.MARK, files)
                self.assertEqual("the suite timed out on nvidia_rs" in output, not argv)
        # Any other failure of the suite is a result, and the GPU goes back.
        got, commands, files, _ = self.run_pair([], self.V100_NOTE, suite_status=1)
        self.assertEqual((got, len([c for c in commands if "restore" in c])), (1, 1))
        self.assertNotIn(self.MARK, files)

    def test_mark_of_somebody_else_is_neither_shared_nor_taken_away(self) -> None:
        for argv in ([], ["--no-rebind"]):
            with self.subTest(argv=argv):
                status, commands, files, _ = self.run_pair(argv, self.V100_NOTE, foreign_mark=True, bound=("0000:b3:00.0",))
                self.assertIsInstance(status, subprocess.CalledProcessError)
                self.assertEqual(files[self.MARK], "another run\n")
                self.assertFalse([c for c in commands if "release" in c or "insmod" in c])

    def test_mark_that_changed_meanwhile_stays(self) -> None:
        mark = lambda: gpu_binding.dirty_sentinel("0000:b3:00.0")  # noqa: E731
        for change in (lambda: mark().write_text("another run\n"), lambda: mark().write_bytes(mark().read_bytes() + b"another run\n")):
            def refused(change=change):
                change()
                raise subprocess.CalledProcessError(1, "release")

            for argv, fail in ((["--no-rebind"], ("rmapi_namespace_launcher", change)), ([], ("gpu_binding.py release", refused))):
                with self.subTest(argv=argv):
                    status, commands, files, _ = self.run_pair(argv, self.V100_NOTE, fail=fail, bound=("0000:b3:00.0",))
                    self.assertIsInstance(status, subprocess.CalledProcessError)
                    self.assertTrue(files[self.MARK].endswith("another run\n"))
                    self.assertIn(" unmark ", commands[-1])

    def test_unhealthy_host_stops_the_run_before_the_next_open(self) -> None:
        bad = (128, "the kernel has oopsed")
        baseline = lambda commands: [c for c in commands if "native-hello" in c]  # noqa: E731
        # Before the run, then at the restore, with a host that looks healthy again later, then in the last baseline.
        self.assertEqual(self.run_pair([], self.V100_NOTE, health=lambda _commands: bad)[:3], (1, [], {}))
        looks = []

        def once_after_the_restore(commands):
            looks.append(any("restore" in c for c in commands))
            return bad if looks.count(True) == 1 else (0, None)

        for argv, health, baselines in (([], once_after_the_restore, 0), ([], lambda c: bad if baseline(c) else (0, None), 1),
                                        (["--no-rebind"], lambda c: bad if self.TEARDOWN in c else (0, None), 0),
                                        ([], lambda c: (None, "cannot tell") if baseline(c) else (0, None), 1)):
            with self.subTest(argv=argv, baselines=baselines):
                status, commands, files, _ = self.run_pair(argv, self.V100_NOTE, health=health)
                self.assertEqual((status, len(baseline(commands))), (1, baselines))
                self.assertIs(json.loads(files["tracked.json"])["healthy_after"], False)

    def test_oops_during_the_look_at_the_tasks_stops_the_run(self) -> None:
        with tempfile.TemporaryDirectory() as td, mock.patch.object(gpu_binding, "TAINTED", Path(td, "tainted")):
            for tainted in ("128\n", ""):
                gpu_binding.TAINTED.write_text("0\n")

                def tasks(tainted=tainted):
                    gpu_binding.TAINTED.write_text(tainted)

                with self.subTest(tainted=tainted), mock.patch.object(gpu_binding, "blocked_nvidia_task", tasks):
                    status, commands, files, output = self.run_pair([], self.V100_NOTE, health=lambda _commands: gpu_binding.kernel_health())
                    self.assertEqual((status, commands, files), (1, [], {}))
                    self.assertIn("UNHEALTHY", output)

    def test_unclean_unload_blocks_a_rebind_of_that_gpu_only(self) -> None:
        ids = {"0000:1a:00.0": "0x1db5", "0000:1b:00.0": "0x1db5"}
        argv = ["--rust-bdf", "0000:1b:00.0"]
        note = self.V100_NOTE.replace("b3", "1b")
        status, commands, _, output = self.run_pair(argv, note, ids, ["nv-rs-dirty-0000:1b:00.0"])
        self.assertEqual((status, commands), (2, []))
        self.assertIn("0000:1b:00.0 had an unclean GR unload", output)
        self.assertEqual(self.run_pair(argv, note, ids, [self.MARK])[0], 0)
        # The same bus number in another PCI domain is another GPU.
        ids["0001:b3:00.0"] = "0x1db5"
        status, _, files, _ = self.run_pair(["--rust-bdf", "0001:b3:00.0"], self.V100_NOTE.replace("0000:", "0001:"),
                                            ids, [self.MARK])
        self.assertEqual(status, 0)
        self.assertIn(self.MARK, files)

    def test_teardown_gets_only_the_modules_that_an_insmod_of_this_run_loaded(self) -> None:
        # The mark stays also when nothing is loaded and the log, without a new line, does not name the GPU:
        # that does not show that no probe ran.
        exc = subprocess.CalledProcessError(1, "insmod")
        for failing, helper_there, owned in (("nvidia_rs.ko", False, " nvidia_rs_dma_retention"),
                                             ("nvidia_rs_dma_retention.ko", False, ""), ("nvidia_rs.ko", True, "")):
            with self.subTest(failing=failing, helper_there=helper_there):
                status, commands, files, _ = self.run_pair([], "[   1.0] nvidia_rs: previous run", fail=(failing, exc),
                                                           helper_there=helper_there, bound=("0000:b3:00.0",))
                self.assertIs(status, exc)
                self.assertEqual(commands[-1], f"teardown 0000:b3:00.0{owned}")
                self.assertIn(self.MARK, files)

    def test_modules_loaded_by_somebody_else_meanwhile_stay(self) -> None:
        helper, core = "insmod ROOT/kernel-open/nvidia_rs_dma_retention.ko", "insmod ROOT/kernel-open/nvidia_rs.ko"
        exists = subprocess.CalledProcessError(1, "insmod", stderr="File exists")
        for failing, loaded, loads, unloads in (
                # Absent when this run looks, there when its own insmod runs. First the helper, then only the core.
                ("nvidia_rs_dma_retention.ko", "nvidia_rs_dma_retention.ko", [helper], []),
                ("nvidia_rs.ko", "nvidia_rs.ko", [helper, core], [])):
            with self.subTest(failing=failing):
                status, commands, files, output = self.run_pair(
                    [], fail=(failing, exists), loaded=loaded, real_teardown=True, rival_bound=True,
                    helper_there=lambda done: any("nvidia_rs_dma_retention.ko" in c for c in done)
                    and "sudo rmmod nvidia_rs_dma_retention" not in done)
                self.assertIs(status, exists)
                done = [c.removeprefix("sudo ").split(" pci_target")[0] for c in commands if "sudo insmod" in c or "sudo rmmod" in c]
                self.assertEqual(done, loads + unloads)
                # The other tool can have the GPU and its driver_override by now.
                self.assertFalse([c for c in commands if "/unbind" in c or "driver_override" in c or "restore" in c])
                self.assertIn("not known to be from this run", output)
                self.assertIn(self.MARK, files)

    def test_gpu_that_nvidia_rs_took_after_the_look_at_the_module_stays_bound(self) -> None:
        for modules in ([], ["nvidia_rs_dma_retention"]):
            with self.subTest(modules=modules):
                errors = dual_gpu_parity.teardown_nvidia_rs(
                    "0000:b3:00.0", list(modules), False, run_cmd=lambda cmd, **_k: self.fail(cmd),
                    path_exists=lambda p: p.startswith("/sys/bus/pci/drivers/nvidia_rs/"), helper_problem=lambda: self.fail("nothing to ask"))
                self.assertEqual(errors, ["nvidia_rs is loaded, but not known to be from this run; nothing was changed"])

    def test_refused_driver_override_is_not_cleared(self) -> None:
        refused = subprocess.CalledProcessError(1, "tee")
        status, commands, files, _ = self.run_pair([], fail=("driver_override", refused), real_teardown=True)
        self.assertIs(status, refused)
        self.assertEqual([c for c in commands if "driver_override" in c],
                         ["echo nvidia_rs | sudo tee /sys/bus/pci/devices/0000:b3:00.0/driver_override >/dev/null"])
        self.assertIn(self.MARK, files)

    def test_fixture_refuses_to_look_at_the_host(self) -> None:
        for look in (Path.read_text, Path.exists, Path.is_file):
            with self.subTest(look=look.__name__), self.assertRaisesRegex(AssertionError, "looks at the host: /sys/module/other"):
                self.run_pair([], fail=(" mark ", lambda _n=look.__name__: getattr(Path("/sys/module/other"), _n)()))

    def test_ctrl_c_during_an_insmod_waits_until_the_module_counts_as_loaded(self) -> None:
        before = signal.signal(signal.SIGINT, signal.default_int_handler)
        self.addCleanup(signal.signal, signal.SIGINT, before)
        for step in ("nvidia_rs_dma_retention.ko", "nvidia_rs.ko"):
            with self.subTest(step=step):
                status, commands, _, _ = self.run_pair(
                    [], fail=(step, lambda: signal.raise_signal(signal.SIGINT)), bound=("0000:b3:00.0",))
                self.assertIsInstance(status, KeyboardInterrupt)
                self.assertEqual(commands[-1], self.TEARDOWN)
                self.assertFalse([c for c in commands if "launcher" in c])

    def test_a_retained_claim_stops_the_run_or_fails_its_teardown(self) -> None:
        status, commands, _, output = self.run_pair([], self.V100_NOTE, claim=True, helper_there=True)
        self.assertEqual((status, commands), (1, []))
        self.assertIn("the state of nvidia_rs_dma_retention is retained", output)
        for state in ("retained", "unknown"):
            with mock.patch.object(dual_gpu_parity.dma_retention, "state", return_value=state):
                errors = dual_gpu_parity.teardown_nvidia_rs("0000:b3:00.0", [], False, path_exists=lambda _p: False)
            self.assertEqual(errors, [f"the state of nvidia_rs_dma_retention is {state}"])

    def test_foreign_driver_override_stops_a_run_that_gives_the_gpu_back(self) -> None:
        for argv, override, refused in (([], "vfio-pci", True), ([], "nvidia ", True), ([], "nvidia", False),
                                        (["--no-rebind"], "vfio-pci", False)):
            with self.subTest(argv=argv, override=override):
                status, commands, files, _ = self.run_pair(argv, self.V100_NOTE, override=override)
                if refused:
                    self.assertIn(f"the driver_override of 0000:b3:00.0 is '{override}'", status)
                    self.assertEqual(commands, [])
                    self.assertNotIn(self.MARK, files)
                else:
                    self.assertEqual(status, 0)

    def test_module_file_missing_or_loaded_stops_before_any_command(self) -> None:
        for options, said in (({"missing": dual_gpu_parity.MODULE}, "nvidia_rs.ko is missing"),
                              ({"missing": dual_gpu_parity.HELPER}, "nvidia_rs_dma_retention.ko is missing"),
                              ({"loaded": ""}, "already loaded")):
            with self.subTest(said=said):
                status, commands, files, output = self.run_pair([], self.V100_NOTE, bound=("0000:b3:00.0",), **options)
                self.assertEqual((status, commands, files), (1, [], {}))
                self.assertIn(said, output)

    def start_tool(self, code: str, *args: str, **kwargs) -> subprocess.Popen:
        """Run code with dual_gpu_parity in a session of its own, so that a signal to it does not reach this test."""
        code = "import signal, sys\nfrom pathlib import Path\nimport dual_gpu_parity\n" + code
        return subprocess.Popen([sys.executable, "-c", code, *args], cwd=ROOT / "tools", start_new_session=True,
                                preexec_fn=stop_signals.by_default, **kwargs)

    def wait_for(self, path: Path, tool: subprocess.Popen) -> None:
        def there():
            self.assertIsNone(tool.poll())
            return path.exists()
        processes.wait_until(there, 30)

    # Signals do not end this command, like an unbind that is still in the kernel. $1 and $2 are files.
    STUCK = "echo x | sh -c 'trap \"\" INT TERM HUP; touch \"$1\"; sleep 1; touch \"$2\"' sh "

    def test_ctrl_c_waits_for_a_command_that_the_kernel_works_on(self) -> None:
        for stop in gpu_binding.STOP_SIGNALS:
            with self.subTest(stop=stop.name), tempfile.TemporaryDirectory(prefix="with space ") as td:
                started, done = Path(td, "started"), Path(td, "done")
                tool = self.start_tool("try:\n    with dual_gpu_parity.stops_like_ctrl_c():\n"
                                       "        dual_gpu_parity.sh_to_end(sys.argv[1])\n"
                                       "except KeyboardInterrupt:\n    raise SystemExit(10 if Path(sys.argv[2]).exists() else 11)\n",
                                       self.STUCK + shlex.join([str(started), str(done)]), str(done))
                self.wait_for(started, tool)
                os.killpg(tool.pid, stop)
                self.assertEqual(tool.wait(30), 10)

    def test_slow_command_is_waited_for_and_named_once(self) -> None:
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            result = dual_gpu_parity.sh_to_end("echo a; sleep 0.5; echo b; echo c >&2; exit 3", check=False, note_after=0.1)
        self.assertEqual((result.returncode, result.stdout, result.stderr), (3, "a\nb\n", "c\n"))
        self.assertEqual(output.getvalue().count("still working after 0.1 s"), 1)
        with self.assertRaises(subprocess.CalledProcessError) as caught:
            dual_gpu_parity.sh_to_end("echo no >&2; false")
        self.assertEqual((caught.exception.returncode, caught.exception.stderr), (1, "no\n"))

    def test_teardown_steps_run_to_their_end(self) -> None:
        run_cmd = inspect.signature(dual_gpu_parity.teardown_nvidia_rs).parameters["run_cmd"].default
        self.assertIs(run_cmd, dual_gpu_parity.sh_to_end)

    def test_sigterm_and_hangup_end_a_run_like_ctrl_c(self) -> None:
        signal.signal(signal.SIGTERM, signal.SIG_DFL)
        signal.signal(signal.SIGHUP, signal.SIG_IGN)  # as under nohup
        seen = []
        self.run_pair([], self.V100_NOTE, fail=(" mark ", lambda: seen.extend(
            signal.getsignal(stop) for stop in (signal.SIGTERM, signal.SIGHUP))))
        self.assertEqual(seen, [signal.default_int_handler, signal.SIG_IGN])
        self.assertEqual([signal.getsignal(stop) for stop in (signal.SIGTERM, signal.SIGHUP)], [signal.SIG_DFL, signal.SIG_IGN])

    def test_mark_is_where_every_checkout_sees_it(self) -> None:
        self.assertEqual(dual_gpu_parity.dirty_sentinel("0000:b3:00.0"), Path("/run") / self.MARK)

    def test_mark_of_an_older_version_in_the_checkout_still_counts(self) -> None:
        ids = {"0000:1a:00.0": "0x1db5", "0000:1b:00.0": "0x1db5"}
        for argv, name, bdf in (([], "b3_dirty_boot_id", "0000:b3:00.0"),
                                (["--rust-bdf", "0000:1b:00.0"], "0000:1b:00.0_dirty_boot_id", "0000:1b:00.0")):
            with self.subTest(name=name):
                note, old = self.V100_NOTE.replace("0000:b3:00.0", bdf), {name: "this-boot\n"}
                status, commands, files, output = self.run_pair(argv, note, ids, old_marks=old)
                self.assertEqual((status, commands, files), (2, [], old))
                self.assertIn(name, output)
                # A run that may go on takes the mark over to /run, and leaves the old file alone.
                status, _, files, _ = self.run_pair([*argv, "--no-rebind"], note, ids, old_marks=old)
                self.assertEqual((status, files[name]), (0, "this-boot\n"))
                self.assertIn(f"nv-rs-dirty-{bdf}", files)
                self.assertEqual(self.run_pair(argv, note, ids, old_marks={name: "older-boot\n"})[0], 0)

    def test_run_that_breaks_off_blocks_a_rebind_in_the_same_boot(self) -> None:
        for fail in (("insmod", subprocess.CalledProcessError(1, "insmod")),
                     ("rmapi_namespace_launcher", subprocess.TimeoutExpired("suite", 60)),
                     ("sudo dmesg", subprocess.TimeoutExpired("dmesg", 45))):
            with self.subTest(fail=fail[0]):
                # Teardown reports no error, and the first run may even have logged a clean unload.
                status, commands, files, _ = self.run_pair([], self.V100_NOTE, fail=fail)
                self.assertIs(status, fail[1])
                self.assertIn(self.TEARDOWN if fail[0] != "insmod" else "teardown 0000:b3:00.0", commands)
                self.assertFalse([c for c in commands if "restore" in c])
                self.assertIn(self.MARK, files)
                self.assertEqual(self.run_pair([], self.V100_NOTE, marks=files)[:2], (2, []))
        # Ctrl-C during the workload is one of them. It has to wait for the teardown as well.
        for step in ("rmapi_namespace_launcher", "insmod"):
            status, commands, files, _ = self.run_pair([], self.V100_NOTE, fail=(step, KeyboardInterrupt()))
            self.assertIsInstance(status, KeyboardInterrupt)
            self.assertEqual(commands[-1], self.TEARDOWN if step != "insmod" else "teardown 0000:b3:00.0")
            self.assertIn(self.MARK, files)

    def test_failure_before_insmod_leaves_no_new_mark(self) -> None:
        for step in (" mark ", "gpu_binding.py release"):
            for marks in ((), (self.MARK,)):
                if marks and step == " mark ":
                    continue  # A mark that is there already is not set again.
                with self.subTest(step=step, marks=marks):
                    fail = (step, subprocess.CalledProcessError(1, step))
                    status, commands, files, _ = self.run_pair(["--no-rebind"], self.V100_NOTE, marks=marks,
                                                               bound=("0000:b3:00.0",), fail=fail)
                    self.assertIs(status, fail[1])
                    self.assertEqual([name for name in files if name.startswith("nv-rs")], list(marks))
                    self.assertFalse([c for c in commands if "insmod" in c])
                    self.assertEqual([c for c in commands if "release" in c] != [], step != " mark ")

    def test_failed_teardown_blocks_a_rebind_despite_the_unload_note(self) -> None:
        status, commands, files, output = self.run_pair([], self.V100_NOTE, teardown_errors=["rmmod nvidia_rs failed (rc=1)"])
        self.assertEqual(status, 2)
        self.assertIn("teardown failed: rmmod nvidia_rs failed (rc=1)", output)
        self.assertFalse([c for c in commands if "restore" in c])
        self.assertIn(self.MARK, files)

    def test_clean_run_does_not_clear_the_mark_of_an_earlier_one(self) -> None:
        status, commands, files, _ = self.run_pair(["--no-rebind"], self.V100_NOTE, marks=[self.MARK])
        self.assertEqual(status, 0)
        self.assertIn(self.MARK, files)
        self.assertFalse([c for c in commands if self.MARK in c])

    def test_unload_note_of_another_gpu_does_not_count(self) -> None:
        for other in ("0000:1b:00.0", "0001:b3:00.0", "10000:b3:00.0"):
            with self.subTest(other=other):
                status, commands, files, _ = self.run_pair([], self.V100_NOTE.replace("0000:b3:00.0", other))
                self.assertEqual(status, 2)
                self.assertFalse([c for c in commands if "restore" in c])
                self.assertIn(self.MARK, files)

    @staticmethod
    def fake_sudo(directory: str) -> None:
        # It starts a process group, so that a signal to it does not reach this test. Like sudo it closes descriptors.
        sudo = Path(directory, "sudo")
        sudo.write_text(f"#!{sys.executable}\nimport os, sys\nos.closerange(3, 64)\nos.setsid()\n"
                        "os.execvp(sys.argv[1], sys.argv[1:])\n")
        sudo.chmod(0o755)

    @unittest.skipUnless(shutil.which("flock"), "needs flock")
    def test_killed_tool_leaves_the_lock_until_its_command_is_over(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            self.fake_sudo(td)
            started, done, lock = Path(td, "started"), Path(td, "done"), Path(td, "lock")
            tool = self.start_tool("dual_gpu_parity.HOST_LOCK = sys.argv[2]\n"
                                   "lock = dual_gpu_parity.host_lock()\nassert lock is not None\ndual_gpu_parity.sh_to_end(sys.argv[1])\n",
                                   # The last command of the shell, so that the shell could leave its place to it.
                                   "sudo " + self.STUCK.removeprefix("echo x | ") + shlex.join([str(started), str(done)]), str(lock),
                                   env={**os.environ, "PATH": f"{td}:{os.environ['PATH']}"})
            self.wait_for(started, tool)
            tool.kill()
            tool.wait()
            with mock.patch.object(gpu_binding, "HOST_LOCK", lock):
                self.assertFalse(processes.lock_is_free(gpu_binding))
                self.assertFalse(done.exists())
                processes.wait_until(lambda: processes.lock_is_free(gpu_binding))
                self.assertTrue(done.exists())

    # For a process of its own: SIGKILL ends nothing, and each limit is short.
    UNKILLABLE = ("import pathlib, subprocess, gpu_binding\nsubprocess.Popen.kill = lambda process: None\n"
                  "gpu_binding.KILL_TIMEOUT, bounded = 0.2, gpu_binding.run_bounded\n"
                  "gpu_binding.run_bounded = lambda command, timeout, **options: bounded(command, 0.2, **options)\n")

    WRAPPERS = ("dual_gpu_parity", "with_host_lock")

    def start_wrapper(self, wrapper: str, root: Path, command: str, code: str = "") -> subprocess.Popen:
        """Run the shell command under the lock root/lock, with the sudo in `root`. NV_RS_LOCK_RUN is the token of that run."""
        code += "import os\nroot = Path(sys.argv[1])\ndual_gpu_parity.HOST_LOCK = root / 'lock'\n"
        if wrapper == "dual_gpu_parity":  # like its main()
            code += ("with dual_gpu_parity.stops_like_ctrl_c():\n    lock = dual_gpu_parity.host_lock()\n    if lock is None:\n"
                     "        sys.exit(dual_gpu_parity.LOCK_BUSY)\n    os.environ['NV_RS_LOCK_RUN'] = dual_gpu_parity.lock_run(lock)\n"
                     "    done = dual_gpu_parity.sh_to_end(sys.argv[2], check=False)\nprint(done.stderr)\nsys.exit(done.returncode)\n")
        else:
            code += "import runpy\nsys.argv = ['', 'sh', '-c', f'{sys.argv[2]}; exit $?']\nrunpy.run_module('with_host_lock', run_name='__main__')\n"
        return self.start_tool(code, str(root), command, env={**os.environ, "PATH": f"{root}:{os.environ['PATH']}", "TEST_ROOT": str(root)},
                               stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)

    @staticmethod
    def end_run(run: subprocess.Popen, root: Path, name: str) -> None:
        """Whatever a test left: first the process that can have the output open, by its PID file, then `run`."""
        try:
            processes.end_by_pid_file(root / name, root)
        finally:
            run.kill()
            run.communicate(timeout=10)

    @unittest.skipUnless(shutil.which("flock"), "needs flock")
    def test_command_that_outlives_gpu_binding_keeps_the_lock_behind_sudo(self) -> None:
        bdf = "0000:01:00.0"
        for tool in self.WRAPPERS:
            with self.subTest(tool=tool), tempfile.TemporaryDirectory() as td:
                root = Path(td)
                self.fake_sudo(td)
                processes.write_stand_in(root / "nvidia-smi", root)
                for path in ("devices", "drivers/nvidia", "drivers/nvidia_rs"):
                    (root / path).mkdir(parents=True)
                (root / "devices" / bdf).mkdir()
                (root / "devices" / bdf / "vendor").write_text("0x10de\n")
                (root / "devices" / bdf / "class").write_text("0x030200\n")
                (root / "devices" / bdf / "driver").symlink_to(root / "drivers/nvidia")
                (root / "binding.py").write_text(
                    f"import sys\nsys.path.insert(0, {str(ROOT / 'tools')!r})\n{self.UNKILLABLE}"
                    "root = pathlib.Path(sys.argv.pop(1))\ngpu_binding.HOST_LOCK = root / 'lock'\n"
                    "gpu_binding.DEVICES, gpu_binding.ORIGINAL = root / 'devices', root / 'drivers/nvidia'\n"
                    f"gpu_binding.REPLACEMENT = root / 'module/nvidia_rs'\n{FAKE_ROOT}"
                    "gpu_binding.kernel_health = lambda: (0, None)\nraise SystemExit(gpu_binding.main())\n")
                command = f"sudo {shlex.join([sys.executable, str(root / 'binding.py'), td, 'release', bdf, '--lock-held'])} \"$NV_RS_LOCK_RUN\""
                run = self.start_wrapper(tool, root, command)
                try:
                    text, _ = run.communicate(timeout=60)  # whoever reads the output is not kept waiting either
                    self.assertEqual(run.returncode, 1, text)
                    self.assertRegex(text, "nvidia-smi.* timed out")
                    with mock.patch.object(gpu_binding, "HOST_LOCK", root / "lock"):
                        with self.assertRaisesRegex(SystemExit, "or a command of such a run"):
                            gpu_binding.lock_host()
                        self.assertTrue(processes.end_by_pid_file(root / "stuck", root))
                        processes.wait_until(lambda: processes.lock_is_free(gpu_binding))
                finally:
                    self.end_run(run, root, "stuck")

    def test_only_a_missing_second_lock_file_is_no_lock(self) -> None:
        for name in ("open", "fstat", "fchmod"):
            with self.subTest(name=name), tempfile.TemporaryDirectory() as td, mock.patch.object(gpu_binding, "HOST_LOCK", Path(td, "lock")):
                child = gpu_binding.child_lock()
                if name != "open":
                    child.touch()
                before = os.listdir("/proc/self/fd")
                with mock.patch.object(gpu_binding.os, name, side_effect=FileNotFoundError(errno.ENOENT, name)):
                    if name == "open":
                        gpu_binding.refuse_child()
                    else:
                        self.assertRaises(FileNotFoundError, gpu_binding.refuse_child)
                gpu_binding.refuse_child()
                self.assertEqual((child.exists(), os.listdir("/proc/self/fd")), (name != "open", before))

    # sudo in all ways to fail, by the text in the file `mode`.
    BAD_SUDO = """#!{python}
import array, os, pathlib, signal, socket, sys, time
sys.path.insert(0, {tools!r})
import gpu_binding
mode = pathlib.Path({mode!r}).read_text()
sys.stderr.buffer.write(b"said by sudo \\xff\\n")
sys.stderr.flush()
gpu_binding.HOST_LOCK = pathlib.Path(sys.argv[-1])
pathlib.Path({mode!r} + ".new").write_text(str(os.getpid()))
os.rename({mode!r} + ".new", {mode!r} + ".pid")
if signal.pthread_sigmask(signal.SIG_BLOCK, []):
    sys.exit("a stop signal is blocked")
if mode == "hangs before":
    time.sleep(100)
files = [gpu_binding.lock_host()]
tool = socket.socket(fileno=0)
if mode in ("two files", "three files"):
    files += [os.open("/dev/null", os.O_RDONLY) for _ in range(1 + (mode == "three files"))]
rights = [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", files))]
tool.sendmsg([{{"wrong text": b"x", "more text": b"LL"}}.get(mode, b"L")], rights if mode != "nothing with it" else [])
if mode in ("two records", "two locks"):
    tool.sendmsg([b"L"], rights if mode == "two locks" else [])
pathlib.Path({mode!r} + ".sent").touch()
if mode == "hangs after":
    time.sleep(100)
if mode == "ends with the socket":
    tool.recv(1)
if mode == "socket stays open":
    if os.fork() == 0:
        os.close(files[0])
        os.closerange(1, 3)
        time.sleep(5)
if mode == "killed":
    os.kill(os.getpid(), signal.SIGKILL)
sys.exit(mode == "fails")
"""

    def bad_sudo(self, root: Path, mode: str) -> None:
        for old in root.glob("mode*"):
            old.unlink()
        (root / "mode").write_text(mode)
        (root / "sudo").write_text(self.BAD_SUDO.format(python=sys.executable, tools=str(ROOT / "tools"), mode=str(root / "mode")))
        (root / "sudo").chmod(0o755)

    def assert_sudo_is_over(self, root: Path) -> None:
        """And reaped."""
        pid = int((root / "mode.pid").read_text())
        self.assertFalse(Path("/proc", str(pid)).exists())
        (root / "mode.pid").unlink()  # for end_run()
        with mock.patch.object(gpu_binding, "HOST_LOCK", root / "lock"):
            os.close(gpu_binding.lock_host())

    def hand_over(self, td: str) -> contextlib.ExitStack:
        """host_lock() with the sudo and the lock in `td` and short limits."""
        with contextlib.ExitStack() as stack:
            stack.enter_context(mock.patch.dict(os.environ, PATH=f"{td}:{os.environ['PATH']}"))
            stack.enter_context(mock.patch.multiple(dual_gpu_parity, HOST_LOCK=Path(td, "lock"), SUDO_TIMEOUT=1.5, KILL_TIMEOUT=1.5))
            return stack.pop_all()

    def test_lock_that_is_not_passed_on_as_it_has_to_be_is_none(self) -> None:
        with tempfile.TemporaryDirectory() as td, self.hand_over(td):
            root = Path(td)
            for mode in ("good", "two files", "three files", "nothing with it", "wrong text", "more text", "two records", "two locks", "fails",
                         "killed", "hangs before", "hangs after", "socket stays open"):
                with self.subTest(mode=mode), contextlib.redirect_stderr(io.StringIO()) as error:
                    self.bad_sudo(root, mode)
                    before, receive, came = os.listdir("/proc/self/fd"), dual_gpu_parity.receive_lock, []

                    def look(sock, files, receive=receive, came=came):
                        answer = receive(sock, files)
                        came += [os.get_inheritable(file) for file in files if file != dual_gpu_parity.NO_FILE]
                        return answer
                    with mock.patch.object(dual_gpu_parity, "receive_lock", look):
                        lock = dual_gpu_parity.host_lock()
                    self.assertEqual(came, [False] * (mode not in ("nothing with it", "hangs before")))  # not before all is checked
                    if mode == "good":
                        self.assertTrue(os.get_inheritable(lock))
                        os.close(lock)
                    else:
                        self.assertIsNone(lock)
                        self.assertIn("said by sudo \ufffd", error.getvalue())
                    self.assertEqual(os.listdir("/proc/self/fd"), before)
                    self.assert_sudo_is_over(root)

    def test_failure_of_the_hand_over_goes_on_after_the_cleanup(self) -> None:
        class Unequal(bytes):  # the comparison comes after the open files
            __hash__ = None

            def __eq__(self, _other):
                raise MemoryError

        eio, denied = OSError(errno.EIO, "I/O error"), PermissionError(errno.EPERM, "Operation not permitted")
        real_files, turns = dual_gpu_parity.files_in, itertools.count()

        def fails_at_first(records):  # with the open file there already, but in no list
            if next(turns) % 2 == 0:
                raise MemoryError
            return real_files(records)
        with tempfile.TemporaryDirectory() as td, self.hand_over(td):
            root = Path(td)
            for mode, module, name, how, error in (
                    ("hangs after", dual_gpu_parity.select, "select", {"side_effect": eio}, OSError),
                    ("hangs after", dual_gpu_parity.select, "select", {"side_effect": KeyboardInterrupt}, KeyboardInterrupt),
                    ("hangs after", dual_gpu_parity, "receive_lock", {"side_effect": eio}, OSError),
                    ("hangs after", dual_gpu_parity, "files_in", {"side_effect": fails_at_first}, MemoryError),
                    ("hangs after", dual_gpu_parity, "LOCK_MARKER", {"new": Unequal(b"L")}, MemoryError),
                    ("good", dual_gpu_parity.os, "set_inheritable", {"side_effect": eio}, OSError)):
                for unkillable in (False, True):
                    # What may not be killed can end by itself, and has to be reaped then.
                    mode_now = "ends with the socket" if unkillable and mode == "hangs after" else mode
                    kill = {"side_effect": denied} if unkillable else {"autospec": True, "side_effect": subprocess.Popen.kill}
                    with self.subTest(name=name, error=error, unkillable=unkillable), contextlib.redirect_stderr(io.StringIO()) as said:
                        self.bad_sudo(root, mode_now)
                        before = os.listdir("/proc/self/fd")
                        with (mock.patch.object(module, name, **how), mock.patch.object(subprocess.Popen, "kill", **kill),
                              self.assertRaises(error) as raised):
                            dual_gpu_parity.host_lock()
                        self.assertIs(type(raised.exception), error)
                        self.assertEqual(os.listdir("/proc/self/fd"), before)
                        if name != "select":  # sudo can be over before it says something
                            self.assertIn("said by sudo", said.getvalue())
                        if (root / "mode.pid").exists():
                            self.assert_sudo_is_over(root)

    def test_step_of_the_cleanup_that_fails_neither_costs_the_lock_nor_the_other_steps(self) -> None:
        real = tempfile.TemporaryFile

        class Output:
            def __init__(self):
                self.file = real()
                self.fileno = self.file.fileno

            def close(self):
                self.file.close()
                raise OSError(errno.ENOSPC, "No space left on device")

        with tempfile.TemporaryDirectory() as td, self.hand_over(td), contextlib.redirect_stderr(io.StringIO()):
            root = Path(td)
            for mode in ("good", "hangs after"):
                with self.subTest(mode=mode), mock.patch.object(dual_gpu_parity.tempfile, "TemporaryFile", Output):
                    self.bad_sudo(root, mode)
                    before = os.listdir("/proc/self/fd")
                    lock = dual_gpu_parity.host_lock()  # Output has no read(), so there is nothing to show either
                    self.assertEqual(lock is not None, mode == "good")
                    if lock is not None:
                        os.close(lock)
                    self.assertEqual(os.listdir("/proc/self/fd"), before)
                    self.assert_sudo_is_over(root)

    def test_output_that_is_gone_changes_neither_the_answer_nor_the_cleanup(self) -> None:
        class Gone(io.StringIO):
            def write(self, _text):
                raise OSError(errno.EPIPE, "Broken pipe")

        with tempfile.TemporaryDirectory() as td, self.hand_over(td):
            for mode in ("hangs before", "hangs after", "fails"):
                with self.subTest(mode=mode), contextlib.redirect_stderr(Gone()):
                    self.bad_sudo(Path(td), mode)
                    before = os.listdir("/proc/self/fd")
                    self.assertIsNone(dual_gpu_parity.host_lock())
                    self.assertEqual(os.listdir("/proc/self/fd"), before)
                    self.assert_sudo_is_over(Path(td))
            with contextlib.redirect_stderr(Gone()), mock.patch.object(signal, "getsignal", return_value=signal.SIG_IGN):
                self.assertIsNone(dual_gpu_parity.host_lock())

    def test_file_that_cannot_be_noted_is_closed(self) -> None:
        class Full(list):
            def __setitem__(self, _place, _files):
                raise MemoryError

        ours, theirs = socket.socketpair()
        with ours, theirs, tempfile.TemporaryDirectory() as td, mock.patch.object(gpu_binding, "HOST_LOCK", Path(td, "lock")):
            before = os.listdir("/proc/self/fd")
            lock = gpu_binding.lock_host()
            socket.send_fds(theirs, [b"L"], [lock])
            os.close(lock)
            self.assertFalse(processes.lock_is_free(gpu_binding))
            self.assertRaises(MemoryError, dual_gpu_parity.receive_lock, ours, Full([dual_gpu_parity.NO_FILE]))
            self.assertEqual(os.listdir("/proc/self/fd"), before)
            self.assertTrue(processes.lock_is_free(gpu_binding))

    def test_all_files_that_came_are_there_but_only_one_is_right(self) -> None:
        rights = (socket.SOL_SOCKET, socket.SCM_RIGHTS)
        one, two = ((*rights, array.array("i", files).tobytes()) for files in ((7,), (7, 8)))
        tail, only_tail = (*rights, one[2] + b"\1\0"), (*rights, b"\1\0")
        for data, records, flags, want in ((b"L", [one], 0, (True, [7])), (b"L", [one], socket.MSG_CTRUNC, (False, [7])),
                                           (b"L", [one], socket.MSG_TRUNC, (False, [7])), (b"L", [two], 0, (False, [7, 8])),
                                           (b"L", [tail], 0, (False, [7])), (b"L", [only_tail], 0, (False, [-1])),
                                           (b"L", [one, (socket.SOL_SOCKET, -1, b"")], 0, (False, [7])), (b"L", [(socket.SOL_SOCKET, -1, one[2])], 0, (False, [-1])),
                                           (b"L", [one, one], 0, (False, [7, 7])), (b"", [], 0, (False, [-1])), (b"", [one], 0, (False, [7]))):
            with self.subTest(data=data, records=records, flags=flags):
                sock, files = mock.Mock(), [dual_gpu_parity.NO_FILE]
                sock.recvmsg.return_value = (data, records, flags, None)
                self.assertEqual((dual_gpu_parity.receive_lock(sock, files), files), want)

    def test_lock_that_was_not_sent_is_a_failure(self) -> None:
        ours, theirs = socket.socketpair()
        with ours, tempfile.TemporaryDirectory() as td, mock.patch.object(gpu_binding, "HOST_LOCK", Path(td, "lock")):
            with (mock.patch.object(take_host_lock.socket, "socket", return_value=theirs), mock.patch.object(sys, "argv", ["", str(Path(td, "lock"))]),
                  mock.patch.object(take_host_lock.socket, "send_fds", return_value=0) as send, self.assertRaisesRegex(SystemExit, "could not be passed on")):
                take_host_lock.main()
            os.close(send.call_args.args[2][0])

    # The first stop comes before Popen() has returned.
    STOP_AT_START = ("import os, subprocess\nreal = subprocess.Popen\n"
                     "def start(*arguments, **options):\n    process = real(*arguments, **options)\n    os.kill(os.getpid(), signal.{stop})\n    return process\n"
                     "subprocess.Popen = start\n")
    # All is well with the hand-over, but a stop has come before its end.
    STOP_AT_END = ("import os\nreceive = dual_gpu_parity.receive_lock\n"
                   "def stopped(*arguments):\n    os.kill(os.getpid(), signal.{stop})\n    return receive(*arguments)\ndual_gpu_parity.receive_lock = stopped\n")
    # The same just before the last look, or right after it.
    STOP_AT_LOOK = ("import os\nset_inheritable, ready = os.set_inheritable, []\n"
                    "def stopped(*arguments):\n    set_inheritable(*arguments)\n    ready.append(1)\n    os.kill(os.getpid(), signal.{stop})\nos.set_inheritable = stopped\n")
    STOP_AFTER_LOOK = ("import os\nset_inheritable, ready, look = os.set_inheritable, [], dual_gpu_parity.waiting_stops\n"
                       "def noted(*arguments):\n    set_inheritable(*arguments)\n    ready.append(1)\nos.set_inheritable = noted\n"
                       "def stopped():\n    found = look()\n    if ready:\n        os.kill(os.getpid(), signal.{stop})\n    return found\ndual_gpu_parity.waiting_stops = stopped\n")
    # Another one comes during the cleanup.
    STOP_AGAIN = ("import os, subprocess\nkill = subprocess.Popen.kill\n"
                  "def again(process):\n    os.kill(os.getpid(), signal.{stop})\n    kill(process)\nsubprocess.Popen.kill = again\n")
    # A real sudo belongs to root, so this user cannot kill it.
    NO_KILL = "import subprocess\ndef no_kill(_process):\n    raise PermissionError(1, 'Operation not permitted')\nsubprocess.Popen.kill = no_kill\n"

    def test_stop_during_the_hand_over_ends_sudo_and_the_output(self) -> None:
        cases = [(mode, stop, "") for mode in ("hangs before", "hangs after") for stop in gpu_binding.STOP_SIGNALS]
        cases += [("hangs before", signal.SIGTERM, code) for code in (self.STOP_AT_START, self.STOP_AGAIN, self.NO_KILL)]
        cases += [("hangs before", signal.SIGINT, self.STOP_AGAIN + self.STOP_AT_START)]
        cases += [("good", stop, code) for code in (self.STOP_AT_END, self.STOP_AT_LOOK, self.STOP_AFTER_LOOK) for stop in (signal.SIGINT, signal.SIGTERM)]
        for wrapper, (mode, stop, code) in itertools.product(self.WRAPPERS, cases):
            with self.subTest(wrapper=wrapper, mode=mode, stop=stop.name, code=code), tempfile.TemporaryDirectory() as td:
                root = Path(td)
                self.bad_sudo(root, mode)
                tool = self.start_wrapper(wrapper, root, f"touch {shlex.quote(td)}/ran", "dual_gpu_parity.KILL_TIMEOUT = 2\n" + code.format(stop=stop.name))
                try:
                    if code in ("", self.STOP_AGAIN, self.NO_KILL):
                        self.wait_for(root / ("mode.pid" if mode == "hangs before" else "mode.sent"), tool)
                        tool.send_signal(stop)  # only to the tool
                    text, _ = tool.communicate(timeout=30)
                    self.assertEqual(tool.returncode, -stop if wrapper == "with_host_lock" else -signal.SIGINT, text)
                    self.assertFalse((root / "ran").exists())
                    # with_host_lock.py leaves SIGTERM as it is, so after the last look that one ends it at once.
                    if mode == "good" and (wrapper, stop, code) != ("with_host_lock", signal.SIGTERM, self.STOP_AFTER_LOOK):
                        self.assertIn("said by sudo", text)
                    if code == self.NO_KILL:
                        self.assertTrue(processes.end_by_pid_file(root / "mode.pid", root))
                    elif (root / "mode.pid").exists():
                        self.assert_sudo_is_over(root)
                    with mock.patch.object(gpu_binding, "HOST_LOCK", root / "lock"):
                        self.assertTrue(processes.lock_is_free(gpu_binding))
                finally:
                    self.end_run(tool, root, "mode.pid")

    def test_ignored_stop_signal_stays_ignored(self) -> None:
        for wrapper in self.WRAPPERS:
            with self.subTest(wrapper=wrapper), tempfile.TemporaryDirectory() as td:
                root = Path(td)
                self.bad_sudo(root, "good")
                # As under nohup: the stop comes at the start, and the command sees the same disposition as before.
                code = "signal.signal(signal.SIGHUP, signal.SIG_IGN)\n" + self.STOP_AT_START.format(stop="SIGHUP")
                tool = self.start_wrapper(wrapper, root, f"grep SigIgn /proc/self/status > {shlex.quote(td)}/ran", code)
                text, _ = tool.communicate(timeout=30)
                self.assertEqual(tool.returncode, 0, text)
                ignored = int((root / "ran").read_text().split()[1], 16)
                # Only those that this test, Python or the tool changes: the others are as this process has them.
                changed = (signal.SIGHUP, signal.SIGINT, signal.SIGTERM, signal.SIGPIPE, signal.SIGXFSZ)
                self.assertEqual([stop for stop in changed if ignored & 1 << stop - 1], [signal.SIGHUP])

    def test_no_run_while_the_exit_status_of_a_child_is_lost(self) -> None:
        for wrapper, mode in itertools.product(self.WRAPPERS, ("good", "fails", "killed")):
            with self.subTest(wrapper=wrapper, mode=mode), tempfile.TemporaryDirectory() as td:
                root = Path(td)
                self.bad_sudo(root, mode)
                tool = self.start_wrapper(wrapper, root, f"touch {shlex.quote(td)}/ran", "signal.signal(signal.SIGCHLD, signal.SIG_IGN)\n")
                text, _ = tool.communicate(timeout=30)
                self.assertEqual((tool.returncode, sorted(path.name for path in root.iterdir())), (1, ["mode", "sudo"]), text)
                self.assertIn("SIGCHLD is ignored", text)

    def hold(self, run: str) -> int:
        """Have gpu_binding.HOST_LOCK for the rest of the test, as the run with this token."""
        lock = os.open(gpu_binding.HOST_LOCK, os.O_RDWR | os.O_CREAT, 0o600)
        self.addCleanup(os.close, lock)
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        os.write(lock, run.encode())
        return lock

    def test_command_of_a_run_that_is_over_does_not_start(self) -> None:
        # sudo closed the lock already and is slow, and the run is killed meanwhile. It is not in the group of the run.
        slow = """#!/bin/sh
for fd in 3 4 5 6 7 8 9; do eval "exec $fd>&-"; done
if [ "${2##*/}" = with_child_lock.py ]; then
    [ "$TEST_APART" = 1 ] || { export TEST_APART=1; exec setsid "$0" "$@"; }
    echo $$ > "$TEST_ROOT/new" && mv "$TEST_ROOT/new" "$TEST_ROOT/sudo.pid" || exit 1
    tries=0
    until [ -e "$TEST_ROOT/go" ]; do
        [ "$((tries += 1))" -le 3000 ] && sleep 0.02 || exit 1
    done
fi
exec "$@"
"""
        for tool, then in itertools.product(self.WRAPPERS, ("goes on", "is killed", "is killed, next run", "is killed, next run is over")):
            with self.subTest(tool=tool, then=then), tempfile.TemporaryDirectory() as td, mock.patch.object(gpu_binding, "HOST_LOCK", Path(td, "lock")):
                root, lock, sudo = Path(td), None, None
                (root / "sudo").write_text(slow)
                (root / "sudo").chmod(0o755)
                command = shlex.join(["sudo", sys.executable, str(ROOT / "tools/with_child_lock.py"), str(root / "lock")])
                run = self.start_wrapper(tool, root, f"{command} \"$NV_RS_LOCK_RUN\" touch {shlex.quote(td)}/ran 2> {shlex.quote(td)}/said")
                try:
                    self.wait_for(root / "sudo.pid", run)
                    sudo = os.pidfd_open(int((root / "sudo.pid").read_text()))
                    self.assertFalse(processes.is_unlocked(root / "lock"))
                    token = (root / "lock").read_bytes()
                    if then != "goes on":
                        processes.signal_group(run, signal.SIGKILL)  # with the shell around sudo, which has the lock too
                        processes.wait_until(lambda: processes.is_unlocked(root / "lock"))
                    if "next run" in then:
                        lock = gpu_binding.lock_host()
                        if then.endswith("is over"):
                            os.close(lock)
                            lock = None
                    # Without a next run it is still the token of the command, only the lock is not held.
                    self.assertEqual((root / "lock").read_bytes() == token, "next run" not in then)
                    (root / "go").touch()
                    self.assertTrue(processes.is_over(sudo, 30))
                    text = (root / "said").read_text()
                    self.assertEqual((root / "ran").exists(), then == "goes on", text)
                    if then != "goes on":
                        self.assertIn("does not have", text)
                finally:
                    for file in (lock, sudo):
                        if file is not None:
                            os.close(file)
                    try:
                        processes.end_group(run)  # also a sudo that is not apart yet
                    finally:
                        self.end_run(run, root, "sudo.pid")

    def test_next_run_and_late_command_never_miss_each_other(self) -> None:
        for when in ("new_run", "refuse_child"):  # the command comes right before the next run writes its token, or after its look
            with self.subTest(when=when), tempfile.TemporaryDirectory() as td, mock.patch.object(gpu_binding, "HOST_LOCK", Path(td, "lock")):
                with os.fdopen(gpu_binding.lock_host()) as first:
                    run = gpu_binding.lock_run(first.fileno())
                real = getattr(gpu_binding, when)

                def step(*arguments, real=real, run=run, when=when):
                    if when == "refuse_child":
                        real(*arguments)
                        with self.assertRaisesRegex(SystemExit, "does not have"):
                            os.close(gpu_binding.lock_child(run))
                    else:
                        self.addCleanup(os.close, gpu_binding.lock_child(run))
                        real(*arguments)

                with mock.patch.object(gpu_binding, when, step):
                    if when == "refuse_child":
                        os.close(gpu_binding.lock_host())
                    else:
                        with self.assertRaisesRegex(SystemExit, "already running"):
                            os.close(gpu_binding.lock_host())

    def test_command_has_the_second_lock_before_it_looks_at_the_first(self) -> None:
        with tempfile.TemporaryDirectory() as td, mock.patch.object(gpu_binding, "HOST_LOCK", Path(td, "lock")):
            run, real = str(uuid.uuid4()), gpu_binding.refuse_other_run
            self.hold(run)

            def look(token):
                self.assertRaises(BlockingIOError, gpu_binding.refuse_child)
                real(token)
            with mock.patch.object(gpu_binding, "refuse_other_run", side_effect=look) as looked:
                os.close(gpu_binding.lock_child(run))
            looked.assert_called_once_with(run)

    def test_only_the_token_in_the_held_lock_counts(self) -> None:
        run = str(uuid.uuid4())
        for held, content, wanted in ((True, run, run), (False, run, run), (True, str(uuid.uuid4()), run), (True, "", run), (True, "", ""),
                                      (True, "x", "x"), (True, run + "x", run), (None, "", run)):
            with (self.subTest(held=held, content=content, wanted=wanted), tempfile.TemporaryDirectory() as td,
                  mock.patch.object(gpu_binding, "HOST_LOCK", Path(td, "lock"))):
                if held is not None:  # else there is no such file
                    lock = self.hold(content)
                    if not held:
                        fcntl.flock(lock, fcntl.LOCK_UN)
                before = os.listdir("/proc/self/fd")
                if held and content == wanted == run:
                    os.close(gpu_binding.lock_child(wanted))
                else:
                    with self.assertRaisesRegex(SystemExit, "nothing was changed"):
                        os.close(gpu_binding.lock_child(wanted))
                gpu_binding.refuse_child()  # it left nothing behind
                self.assertEqual((os.listdir("/proc/self/fd"), Path(td, "lock").exists()), (before, held is not None))

    def test_lock_file_is_a_plain_file_of_this_user_or_a_refusal(self) -> None:
        def share():
            os.close(gpu_binding.lock_child(run))

        run = str(uuid.uuid4())
        for name, take in (("lock", lambda: os.close(gpu_binding.lock_host())), ("lock.child", share),
                           ("lock.child", gpu_binding.refuse_child), ("lock.child", lambda: os.close(gpu_binding.lock_host()))):
            for what in ("missing", "open to all", "link", "dangling", "loop", "fifo", "directory", "of another user", "unreadable"):
                with self.subTest(name=name, what=what), tempfile.TemporaryDirectory() as td, mock.patch.object(gpu_binding, "HOST_LOCK", Path(td, "lock")):
                    path, other = Path(td, name), Path(td, "other")
                    other.touch()
                    other.chmod(0o644)
                    if what in ("open to all", "of another user", "unreadable"):
                        path.touch()
                        path.chmod(0o644)
                    elif what in ("link", "dangling", "loop"):
                        path.symlink_to({"link": other, "dangling": "nowhere", "loop": path}[what])
                    elif what == "fifo":
                        os.mkfifo(path)
                    elif what == "directory":
                        path.mkdir()
                    if take == share:  # only for a run that has the first lock
                        self.hold(run)
                    real_open = os.open

                    def fails(opened, *arguments, path=path, what=what):
                        if what == "unreadable" and Path(opened) == path:
                            raise OSError(errno.EIO, "I/O error")
                        return real_open(opened, *arguments)

                    before, user = os.listdir("/proc/self/fd"), os.geteuid() + (what == "of another user")
                    with mock.patch.object(gpu_binding.os, "open", fails), mock.patch.object(gpu_binding.os, "geteuid", return_value=user):
                        if what in ("missing", "open to all"):
                            take()
                            if path.exists():
                                self.assertEqual(path.stat().st_mode & 0o777, 0o600)
                        else:
                            with self.assertRaises(OSError) as refused:
                                take()
                            self.assertNotIsInstance(refused.exception, (BlockingIOError, FileNotFoundError))
                    self.assertEqual((os.listdir("/proc/self/fd"), other.stat().st_mode & 0o777), (before, 0o644))

    def test_steps_of_one_run_share_the_second_lock(self) -> None:
        with tempfile.TemporaryDirectory() as td, mock.patch.object(gpu_binding, "HOST_LOCK", Path(td, "lock")):
            run = str(uuid.uuid4())
            self.hold(run)
            # after a release that timed out
            with os.fdopen(gpu_binding.lock_child(run)) as stuck, os.fdopen(gpu_binding.lock_child(run)) as unmark:
                for lock in (stuck, unmark):
                    self.assertRaises(BlockingIOError, gpu_binding.refuse_child)
                    lock.close()
                gpu_binding.refuse_child()

    @unittest.skipUnless(shutil.which("flock"), "needs flock")
    def test_command_keeps_the_second_lock_or_does_not_run(self) -> None:
        for link in (False, True):
            with self.subTest(link=link), tempfile.TemporaryDirectory() as td:
                lock, ran = Path(td, "lock"), Path(td, "ran")
                if link:
                    Path(td, "lock.child").symlink_to("nowhere")
                run = str(uuid.uuid4())
                with mock.patch.object(gpu_binding, "HOST_LOCK", lock):
                    self.hold(run)
                look = f"grep SigIgn /proc/self/status > {shlex.quote(str(ran))}; flock -n -E 7 {shlex.quote(str(lock))}.child true"
                done = subprocess.run([sys.executable, str(ROOT / "tools/with_child_lock.py"), str(lock), run, "sh", "-c", look], check=False,
                                      capture_output=True, text=True, timeout=60)
                self.assertEqual((done.returncode, ran.exists()), (1, False) if link else (7, True), done.stderr)
                if not link:
                    self.assertEqual(int(ran.read_text().split()[1], 16) & 1 << signal.SIGPIPE - 1, 0)

    def test_second_lock_that_fails_leaves_no_open_file(self) -> None:
        with tempfile.TemporaryDirectory() as td, mock.patch.object(gpu_binding, "HOST_LOCK", Path(td, "lock")):
            run = str(uuid.uuid4())
            self.hold(run)
            for module, name in ((gpu_binding.fcntl, "flock"), (gpu_binding.os, "set_inheritable")):
                before = os.listdir("/proc/self/fd")
                with self.subTest(name=name), mock.patch.object(module, name, side_effect=OSError(errno.ENOLCK, name)), self.assertRaises(OSError):
                    gpu_binding.lock_child(run)
                self.assertEqual(os.listdir("/proc/self/fd"), before)

    @unittest.skipUnless(shutil.which("flock"), "needs flock")
    def test_ps_that_hangs_ends_the_parity_run_and_not_its_lock(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            self.fake_sudo(td)
            processes.write_stand_in(root / "ps", root)
            (root / "source.c").touch()
            (root / "suite").write_text(f"#!/bin/sh\ntouch '{root}/ran'\n")
            (root / "suite").chmod(0o755)
            try:
                done = subprocess.run([sys.executable, "-c", f"import sys\nsys.path.insert(0, {str(ROOT / 'tools')!r})\n{self.UNKILLABLE}"
                                       "import dual_gpu_parity as tool\nroot = pathlib.Path(sys.argv.pop(1))\ntool.HOST_LOCK, tool.OUT_DIR = root / 'lock', root\n"
                                       "tool.SUITE_SRC, tool.SUITE_BIN = root / 'source.c', root / 'suite'\nsys.exit(tool.main())\n", td],
                                      env={**os.environ, "PATH": f"{td}:{os.environ['PATH']}", "TEST_ROOT": td}, stdout=subprocess.PIPE,
                                      stderr=subprocess.PIPE, text=True, check=False, timeout=60)
                with mock.patch.object(gpu_binding, "HOST_LOCK", root / "lock"):
                    self.assertTrue(processes.lock_is_free(gpu_binding))  # ps does not keep it
                self.assertTrue(processes.end_by_pid_file(root / "stuck", root))
            finally:
                processes.end_by_pid_file(root / "stuck", root)
            self.assertEqual(done.returncode, 1, done.stderr)
            self.assertIn("ABORT: this host is not healthy!", done.stdout)
            self.assertFalse((root / "ran").exists())

    @unittest.skipUnless(shutil.which("flock"), "needs flock")
    def test_second_run_on_the_host_stops_before_any_command(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            self.fake_sudo(td)
            lock = Path(td, "lock")
            real = dual_gpu_parity.host_lock
            with (mock.patch.dict(os.environ, PATH=f"{td}:{os.environ['PATH']}"),
                  mock.patch.object(dual_gpu_parity, "HOST_LOCK", lock)):
                first = real()
                self.assertEqual(lock.stat().st_mode & 0o777, 0o600)
                self.assertEqual(fcntl.fcntl(first, fcntl.F_GETFL) & os.O_ACCMODE, os.O_RDONLY)  # only root writes the token
                before = os.listdir("/proc/self/fd")
                status, commands, files, output = self.run_pair([], self.V100_NOTE, host_lock=real)
                self.assertIsNone(real())
                self.assertEqual((status, commands, files), (1, [], {}))
                self.assertIn("another tool that loads nvidia_rs or gives a GPU back is running", output)
                self.assertEqual(os.listdir("/proc/self/fd"), before)
                os.close(first)
                for _ in range(2):  # The first of these gives the lock back.
                    self.assertEqual(self.run_pair([], self.V100_NOTE, host_lock=real)[0], 0)
                for sudo in ("exit 1", "exit 0", "echo locked; echo locked >&0"):  # no lock, whatever it says
                    Path(td, "sudo").write_text(f"#!/bin/sh\n{sudo}\n")
                    self.assertIsNone(real())

    def test_reload_and_parity_run_share_one_lock(self) -> None:
        reload = (ROOT / "tools/dev_reload.sh").read_text() + (ROOT / "tools/dev_reload_locked.sh").read_text()
        self.assertIn(f"\nLOCK_FILE={dual_gpu_parity.HOST_LOCK}\n", reload)
        self.assertIn("\nexec python3 tools/with_host_lock.py sh tools/dev_reload_locked.sh --lock-held \"$@\"\n", reload)
        self.assertEqual(dual_gpu_parity.HOST_LOCK, gpu_binding.HOST_LOCK)

    def test_only_the_default_pair_writes_the_tracked_report(self) -> None:
        ids = {bdf: "0x1db5" for bdf in ("0000:1a:00.0", "0000:1b:00.0", "0000:b3:00.0")}
        default = ["--stock-bdf", "0000:1a:00.0", "--rust-bdf", "0000:b3:00.0"]
        for argv, note, name in (
            (default, self.V100_NOTE, "tracked.json"),
            (["--rust-bdf", "0000:1b:00.0"], self.V100_NOTE.replace("b3", "1b"), "dual-gpu-parity-v100.json"),
            (["--stock-bdf", "0000:1b:00.0"], self.V100_NOTE, "dual-gpu-parity-v100.json"),
            (["--gpu", "p100", "--no-rebind", *default], "", "dual-gpu-parity-p100.json"),
        ):
            with self.subTest(argv=argv):
                status, _, files, _ = self.run_pair(argv, note, ids)
                self.assertEqual(status, 0)
                self.assertEqual([f for f in files if f.endswith(".json")], [name])

    def test_p100_pair_uses_its_own_gpus_cubin_and_report(self) -> None:
        status, commands, files, _ = self.run_pair([*self.P100_PAIR, "--no-rebind"], device_ids=self.P100_IDS)
        self.assertEqual(status, 0)
        text = "\n".join(commands)
        self.assertIn("SUITE ROOT/target/hardware-hello/native_hello.sm60.cubin 0000:41:00.0", text)
        self.assertIn("SUITE ROOT/target/hardware-hello/native_hello.sm60.cubin 0000:42:00.0", text)
        self.assertIn("pci_target=0000:42:00.0 ", text)
        self.assertIn("teardown 0000:42:00.0 nvidia_rs_dma_retention nvidia_rs", commands)
        for other in ("0000:1a:00.0", "0000:b3:00.0", "sm70", "restore"):
            self.assertNotIn(other, text)
        self.assertNotIn("tracked.json", files)
        report = json.loads(files["dual-gpu-parity-p100.json"])
        self.assertEqual((report["stock_bdf"], report["rust_bdf"]), ("0000:41:00.0", "0000:42:00.0"))
        # No line in the kernel log confirms the unload of a P100, so the report must not claim it.
        self.assertIsNone(report["clean_unload"])
        self.assertIn("nv-rs-dirty-0000:42:00.0", files)

    def test_p100_never_goes_back_to_the_stock_driver(self) -> None:
        status, commands, _, output = self.run_pair(self.P100_PAIR, self.V100_NOTE, self.P100_IDS)
        self.assertEqual((status, commands), (2, []))
        self.assertIn("--no-rebind is required", output)

    def test_missing_gpu_is_named(self) -> None:
        for argv, missing in ((["--rust-bdf", "0000:b4:00.0"], "0000:b4:00.0"),
                              (["--stock-bdf", "0000:1c:00.0"], "0000:1c:00.0")):
            with self.subTest(missing=missing):
                ids = {"0000:1a:00.0": "0x1db5", "0000:b3:00.0": "0x1db5"}
                status, commands, _, output = self.run_pair(argv, self.V100_NOTE, ids)
                self.assertEqual((status, commands), (1, []))
                self.assertIn(f"there is no PCI device {missing} on this host", output)

    def test_wide_pci_domain_stops_before_any_command(self) -> None:
        # The tools that get the address of this GPU refuse such a domain, the launcher only after insmod.
        ids = {"0000:1a:00.0": "0x1db5", "10000:b3:00.0": "0x1db5", "0001:b3:00.0": "0x1db5"}
        for rust in ("10000:b3:00.0", "00010000:B3:00.0"):
            with self.subTest(rust=rust):
                status, commands, files, output = self.run_pair(["--rust-bdf", rust], self.V100_NOTE, ids)
                self.assertEqual((status, commands, files), (2, [], {}))
                self.assertIn("--rust-bdf 10000:b3:00.0 is not possible", output)
        # Leading zeros do not make it one.
        note = self.V100_NOTE.replace("0000:", "0001:")
        self.assertEqual(self.run_pair(["--rust-bdf", "00000001:b3:00.0"], note, ids)[0], 0)

    def test_bad_addresses_stop_before_any_command(self) -> None:
        p100 = ["--gpu", "p100", "--no-rebind"]
        ids = {**self.P100_IDS, "0000:43:00.0": "0x1b80", "0000:1a:00.0": "0x1db5"}
        for argv, status in (
            (p100, 2),
            ([*p100, "--stock-bdf", "0000:41:00.0"], 2),
            ([*p100, "--stock-bdf", "0000:41:00.0", "--rust-bdf", "0000:41:00.0"], 2),
            ([*p100, "--stock-bdf", "0000:41:00.0", "--rust-bdf", "42:00.0"], 2),
            (["--rust-bdf", ""], 2),
            ([*p100, "--stock-bdf", "0000:41:00.0", "--rust-bdf", "0000:43:00.0"], 1),
            ([*p100, "--stock-bdf", "0000:41:00.0", "--rust-bdf", "0000:44:00.0"], 1),
            ([*p100, "--stock-bdf", "0000:44:00.0", "--rust-bdf", "0000:45:00.0"], 1),
            (["--rust-bdf", "0000:42:00.0"], 1),
        ):
            with self.subTest(argv=argv):
                got, commands, files, _ = self.run_pair(argv, self.V100_NOTE, ids)
                self.assertEqual((got, commands, files), (status, [], {}))

    def test_has_new_oops_taint(self) -> None:
        self.assertFalse(dual_gpu_parity.has_new_oops_taint(12288, 12288))
        self.assertTrue(dual_gpu_parity.has_new_oops_taint(12288, 12288 | (1 << 7)))
        # Pre-existing oops bit does not falsely count as a new oops.
        self.assertFalse(dual_gpu_parity.has_new_oops_taint(1 << 7, 1 << 7))

    def test_teardown_nvidia_rs_attempts_all_steps_and_reports_failures(self) -> None:
        calls: list[str] = []

        def fake_run(cmd: str, check: bool = True):
            calls.append(cmd)
            rc = 1 if "unbind" in cmd or "rmmod" in cmd else 0
            return subprocess.CompletedProcess(cmd, rc, "", "")

        errors = dual_gpu_parity.teardown_nvidia_rs(
            "0000:b3:00.0",
            modules=["nvidia_rs_dma_retention", "nvidia_rs"],
            override_set=True,
            run_cmd=fake_run,
            path_exists=lambda _p: True,
            helper_problem=lambda: self.fail("nvidia_rs stays, so there is nothing to ask"),
        )
        self.assertEqual(len(calls), 3)
        self.assertTrue(any("unbind" in e for e in errors))
        self.assertTrue(any("rmmod" in e for e in errors))

    def test_teardown_nvidia_rs_continues_after_timeout_exception(self) -> None:
        calls: list[str] = []

        def fake_run(cmd: str, check: bool = True):
            calls.append(cmd)
            if "unbind" in cmd:
                raise subprocess.TimeoutExpired(cmd, 45)
            return subprocess.CompletedProcess(cmd, 0, "", "")

        errors = dual_gpu_parity.teardown_nvidia_rs(
            "0000:b3:00.0",
            modules=["nvidia_rs_dma_retention", "nvidia_rs"],
            override_set=True,
            run_cmd=fake_run,
            path_exists=lambda _p: True,
            helper_problem=lambda: self.fail("nvidia_rs stays, so there is nothing to ask"),
        )
        self.assertEqual(len(calls), 3)  # nvidia_rs stays, so its helper is still in use
        self.assertTrue(any("TimeoutExpired" in e for e in errors))

    def test_teardown_nvidia_rs_unloads_the_helper_last_and_reports_a_refusal(self) -> None:
        for refused in ("", "nvidia_rs", "nvidia_rs_dma_retention"):
            with self.subTest(refused=refused):
                loaded, calls = ["nvidia_rs_dma_retention", "nvidia_rs"], []

                def fake_run(cmd: str, check: bool = True, *, _loaded=loaded, _calls=calls, _refused=refused):
                    module = cmd.removeprefix("sudo rmmod ")
                    _calls.append(module)
                    if module != _refused:
                        _loaded.remove(module)
                    return subprocess.CompletedProcess(cmd, int(module == _refused), "", "")

                errors = dual_gpu_parity.teardown_nvidia_rs(
                    "0000:b3:00.0", list(loaded), False, run_cmd=fake_run, helper_problem=lambda: None,
                    path_exists=lambda p, _loaded=loaded: Path(p).name in _loaded and p.startswith("/sys/module/"))
                # A core that stays still uses the helper.
                self.assertEqual(calls, ["nvidia_rs"] if refused == "nvidia_rs" else ["nvidia_rs", "nvidia_rs_dma_retention"])
                self.assertEqual(errors, [f"rmmod {refused} failed (rc=1)"] if refused else [])


class GpuBindingTests(unittest.TestCase):
    def test_health_fails_closed(self) -> None:
        tasks = "Ss   systemd\nS    nv_open_q\nI<   kworker/0:0H\nSLl+ a b\nR\nP    cpuhp/9\nD    jbd2/sda1-8\nZ    x <defunct>\n"
        healthy = subprocess.CompletedProcess(["ps"], 0, tasks, "")
        for tainted, ps, said in (("0\n", healthy, None), ("12417\n", healthy, "the kernel has oopsed in this boot (tainted=12417)"),
                                  ("12289\n", healthy, None), ("", healthy, "cannot tell"), ("x\n", healthy, "cannot tell"),
                                  (None, healthy, "cannot tell"),
                                  *((text, healthy, "cannot tell") for text in ("1_0\n", "-256\n", "+0\n", " 0\n", "0\n\n", "0\r\n", "0\r", "0x0\n", "\u0660\n")),
                                  *(("0\n", subprocess.CompletedProcess(["ps"], 0, listing, ""), "cannot tell")
                                    for listing in ("D\n", "Dl\n", "D   \n", f"{tasks}D\n", f"{tasks}Q bogus\n", "A x\n", "STAT COMMAND\n", "\n", f"{tasks}\n\n", f"{tasks}12 S x\n", "error: x\n")),
                                  ("0\n", subprocess.CompletedProcess(["ps"], 1, tasks, "permission denied"), "permission denied"),
                                  ("0\n", subprocess.CompletedProcess(["ps"], 0, "", ""), "ps lists no tasks"),
                                  ("0\n", subprocess.TimeoutExpired(["ps"], 15), "cannot tell"),
                                  ("0\n", FileNotFoundError(2, "no ps"), "cannot tell"),
                                  ("0\n", subprocess.CompletedProcess(["ps"], 0, f"{tasks}Dl nvidia-smi\n", ""), "D-state NVIDIA")):
            with (self.subTest(tainted=tainted, ps=ps), tempfile.TemporaryDirectory() as td,
                  mock.patch.object(gpu_binding, "TAINTED", Path(td, "tainted")),
                  # Not one look at the modules of this host.
                  mock.patch.object(gpu_binding, "REPLACEMENT", None),
                  mock.patch.object(gpu_binding, "run_bounded", side_effect=lambda *_a, ps=ps, **_k: mock.Mock(side_effect=[ps])()) as run,
                  contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()) as error):
                if tainted is not None:
                    gpu_binding.TAINTED.write_bytes(tainted.encode())
                self.assertEqual(gpu_binding.main(["health"]), int(said is not None))
                self.assertEqual(run.call_args.args, (["ps", "-eLo", "stat=,comm="],))  # every thread
                self.assertLessEqual(run.call_args.kwargs["timeout"], 60)
                self.assertIn(said or "", error.getvalue())
                if said is None:
                    gpu_binding.refuse_unhealthy()
                    self.assertEqual(error.getvalue(), "")
                else:
                    with self.assertRaisesRegex(SystemExit, "refusing to touch"):
                        gpu_binding.refuse_unhealthy()

    def test_normalize_bdf_and_domain_isolation(self) -> None:
        self.assertEqual(gpu_binding.normalize_bdf("00000000:1A:00.0"), "0000:1a:00.0")
        self.assertEqual(gpu_binding.normalize_bdf("0000:b3:00.0"), "0000:b3:00.0")
        self.assertEqual(gpu_binding.normalize_bdf("00010000:1a:00.0"), "10000:1a:00.0")
        self.assertNotEqual(
            gpu_binding.normalize_bdf("00010000:1a:00.0"),
            gpu_binding.normalize_bdf("0000:1a:00.0"),
        )
        self.assertIsNone(gpu_binding.normalize_bdf("not-a-bdf"))

    def test_parse_smi_row_handles_numeric_and_na(self) -> None:
        out = "\n".join([
            "00000000:1A:00.0, 0, Tesla V100-SXM2-32GB",
            "00000000:B3:00.0, [N/A], Tesla V100-SXM2-32GB",
            "00010000:1A:00.0, 512, Tesla V100-SXM2-32GB",
        ])
        row0 = gpu_binding.parse_smi_row(out, "0000:1a:00.0")
        self.assertEqual(row0["memory_used_mib"], 0)
        row_na = gpu_binding.parse_smi_row(out, "0000:b3:00.0")
        self.assertIsNone(row_na["memory_used_mib"])
        self.assertEqual(row_na["memory_used_raw"], "[N/A]")


@contextlib.contextmanager
def kmsg(log: str):
    """/dev/kmsg with the lines of `log`, which are as kernel_log.py prints them, or LOST, SKIPPED or FAILED, or records
    of BROKEN. The first one has the number 100, and AGAIN is that one once more."""
    records = []
    for sequence, line in enumerate(filter(None, log.splitlines()), 100):
        if time_and_text := re.fullmatch(r"\[ *(\d+)\.(\d+)\] (.*)", line):
            seconds, fraction, text = time_and_text.groups()
            program = text.startswith(kernel_log.USERSPACE)
            records.append(f"{14 if program else 6},{sequence},{seconds}{fraction:0<6},-,caller=T1;"
                           f"{text.removeprefix(kernel_log.USERSPACE)}\n SUBSYSTEM=x y=z\n DEVICE=+pci:0000:0b:00.0\n".encode())
        elif line in ("LOST", "FAILED"):
            records.append(BrokenPipeError() if line == "LOST" else OSError(errno.EIO, "x"))
        elif line == "AGAIN":
            records.append(records[0])
        elif line != "SKIPPED":
            records.append((line % sequence).replace("|", "\n").encode())
    with (mock.patch.object(kernel_log.os, "read", side_effect=[*records, BlockingIOError()]),
          mock.patch.object(kernel_log.os, "open", return_value=0)):
        yield


# Each has one defect: no sequence, no time, no flags, no text, no end, a further line without space, without =, without key.
BROKEN = ("6,x%d,20300000,-;x|", "6,%d,,-;x|", "6,%d,20300000,;x|", "6,%d,20300000,-|", "6,%d,20300000,-;x", "6,%d,20300000,-;x|y=z|",
          "6,%d,20300000,-;x| y|", "6,%d,20300000,-;x| =z|")


class KernelLogTests(unittest.TestCase):
    def test_the_log_is_printed_like_dmesg_and_says_where_records_are_missing(self) -> None:
        first, second, third = "[    1.000005] a;b", "[12345.500000] nvidia_rs: c", "[12346.000000] userspace: nvidia_rs: c"
        for log, want in (((first, second, third), [first, second, third]), ((), []), (("SKIPPED", first), [first]),
                          *(((first, lost, second), [first, None, second]) for lost in ("LOST", "SKIPPED", *BROKEN)),
                          ((first, "LOST"), [first, None]), (("LOST", first), [None, first])):
            with self.subTest(log=log), kmsg("\n".join(log)):
                self.assertEqual([record and record.line for record in kernel_log.records(0)], want)

    def said(self, log, *arguments):
        output = io.StringIO()
        with (kmsg("\n".join(log)), mock.patch.object(sys, "argv", ["kernel_log.py", *arguments]),
              contextlib.redirect_stdout(output)):
            kernel_log.main()
        return output.getvalue().splitlines()

    def test_what_came_after_a_record_is_whole_only_from_the_next_number_on(self) -> None:
        old, new, newer = "[    1.000000] old", "[    2.000000] new", "[    3.000000] newer"
        missing = kernel_log.MISSING
        self.assertEqual((self.said((old, old), "--last"), self.said((old, "LOST", new), "--last")), (["101"], ["102"]))
        for log in ((), ("LOST",), (old, "LOST"), (old, BROKEN[0])):
            with self.subTest(log=log), self.assertRaisesRegex(SystemExit, "is not known"):
                self.said(log, "--last")
        # The records have the numbers 100, 101 and so on.
        for log, want in (((old, old, new, newer), [new, newer]), ((old, old), []), (("SKIPPED", "SKIPPED", new), [new]),
                          (("SKIPPED", "SKIPPED", "SKIPPED", new), [missing, new]), ((old, old, "SKIPPED", new), [missing, new]),
                          (("LOST", old, new), [new]), ((BROKEN[0], old, new), [new]), ((old, "LOST", new), [missing, new]),
                          ((old, old, "LOST"), [missing]), ((old, old, new, "LOST", newer), [new, missing, newer])):
            with self.subTest(log=log):
                self.assertEqual(self.said(log, "--after", "101"), want)
        for number in ("-1", "", "x"):
            with (self.subTest(number=number), self.assertRaises(SystemExit) as refused,
                  contextlib.redirect_stderr(io.StringIO())):
                self.said((old, new), "--after", number)
            self.assertEqual(refused.exception.code, 2)
        # Numbers have to grow, also where nothing is printed.
        for log in ((old, "AGAIN"), (old, new, "AGAIN"), (old, new, newer, "AGAIN"), (old, new, "LOST", "AGAIN")):
            for arguments in ((), ("--last",), ("--after", "100"), ("--after", "101")):
                with self.subTest(log=log, arguments=arguments), self.assertRaisesRegex(ValueError, "gives record 100 after"):
                    self.said(log, *arguments)
        with mock.patch.object(kernel_log.os, "read", side_effect=[b"6,0,1,-;x\n", b"6,1,1,-;y\n", BlockingIOError()]):
            self.assertEqual([record.sequence for record in kernel_log.records(0, 0)], [1])

    def test_a_read_that_fails_is_not_the_end_of_the_log(self) -> None:
        for read, error in (({"side_effect": OSError(errno.EIO, "x")}, OSError), ({"return_value": b""}, EOFError)):
            with mock.patch.object(kernel_log.os, "read", **read), self.assertRaises(error):
                list(kernel_log.records(0))


class RunStage8bTests(unittest.TestCase):
    BDF = "0000:b3:00.0"
    NOTE = f"[   20.5] nvidia_rs {BDF}: bringup note 4752001a 00000000"
    # The log of a run in which nothing opened the GPU, with open_trace=1.
    PROBED = f"[   20.1] nvidia_rs {BDF}: Rust PCI/DMA preparation complete; runtime engines armed for first open"
    REMOVED = "[   20.8] nvidia_rs: open-trace: remove-enter\n[   20.9] nvidia_rs: open-trace: remove-exit"
    LAST = "python3 tools/kernel_log.py --last"
    CHECK = f"python3 tools/gpu_binding.py check {BDF} --lock-held RUN"
    TOKEN = "00112233-4455-6677-8899-aabbccddeeff"
    RESTORE = f"python3 tools/gpu_binding.py restore {BDF} --lock-held RUN --after-teardown {TOKEN}"
    HEALTH = "python3 tools/gpu_binding.py health"
    SET_MARK = f"python3 tools/gpu_binding.py mark {BDF} --lock-held RUN --token {TOKEN}"
    TAKE_MARK = SET_MARK.replace(" mark ", " unmark ")
    CORE, HELPER = "nvidia_rs", "nvidia_rs_dma_retention"
    LOADS, UNLOADS = [f"insmod {HELPER}", f"insmod {CORE}"], [f"rmmod {CORE}", f"rmmod {HELPER}"]

    def run_script(self, unload_lines: str, *, bad_start=False, helper_there=False, refused="", missing="", claim="",
                   dirty="", rival="", at_unbind="", at_workload="", at_baseline="", at_release="", at_load="", at_restore="",
                   at_probe="", at_filter="", at_verdict="", at_last="", probe_fails=False, lock_busy=False, override="",
                   driver="nvidia", tainted="0", ps="echo Ss systemd", bdf=None) -> tuple[subprocess.CompletedProcess, list[str]]:
        """Run a copy of the script on a false /sys and /proc. The unbind writes `unload_lines` to the kernel log. There
        "LOST" stands for a record that the reader is told was overwritten, "SKIPPED" for one that only its number shows,
        "FAILED" for a read that fails and "AGAIN" for the note of an older run, read once more.

        `refused` is an insmod, rmmod or tee that fails, `missing` a module that was not built, `claim` when the helper
        module gets a retained PCI claim ("before" the run or at the "unbind"). `dirty`: "mark" of an earlier run, or
        the text of the old mark in the checkout. `rival`: another tool loads nvidia_rs, "before" the run, or for the GPU
        "first", "late" (so that only the driver of the GPU shows it) or in the "trap" (between the teardown and the exit
        trap). The `at_` options are shell commands, with $mark for the mark, $script for the process of the script and
        `group SIGNAL` to signal the whole process group of the run, like a terminal does. `at_probe` is when the teardown
        asks dma_retention.py, `at_last` when the script asks for the number of the newest record, `at_filter` and `at_verdict` when awk reads the kernel log after it. In `sudo` there is also
        `look` for whether the lock is "busy" or "free" (self.lock). `probe_fails`: dma_retention.py says "free" and fails.
        `tainted` is the taint before the run, in $tainted for the `at_` options, `ps` what that command does.
        `bdf` is BDF in the environment.
        `override`: the driver_override of the GPU, afterwards in self.override. `driver` has the GPU before the run.
        self.mark tells whether the GPU is marked after, and then self.restore what the real gpu_binding.py restore said
        when somebody ran it by hand, and self.writes what that wrote."""
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            drivers, device = root / "sys/bus/pci/drivers", root / "sys/bus/pci/devices" / self.BDF
            gpu, module = drivers / "nvidia_rs" / self.BDF, root / "sys/module/nvidia_rs"
            helper = root / "sys/module/nvidia_rs_dma_retention"
            for path in (root / "bin", gpu.parent, module.parent, device, root / "proc/sys/kernel/random", root / "kernel-open",
                         root / "tools", root / "old"):
                path.mkdir(parents=True)
            (device / "vendor").write_text("0x10de\n")
            (device / "class").write_text("0x030200\n")
            (drivers / driver).mkdir(exist_ok=True)
            (device / "driver").symlink_to(drivers / driver)
            if override:
                (device / "driver_override").write_text(override + "\n")
            for ko in {self.CORE, self.HELPER} - {missing}:
                (root / "kernel-open" / f"{ko}.ko").touch()
            if helper_there:
                (helper / "holders").mkdir(parents=True)
                (helper / "refcnt").write_text("1" if claim == "before" else "0")
            if rival == "before":
                module.mkdir()
                (helper / "holders/nvidia_rs").mkdir(parents=True)
                (helper / "refcnt").write_text("1")
            (root / "calls").touch()
            mark = root / "run" / gpu_binding.dirty_sentinel(self.BDF).name
            mark.parent.mkdir()
            if dirty == "mark":
                mark.touch()
            elif dirty:
                (root / "old/b3_dirty_boot_id").write_text(dirty)
            for tool in ("dma_retention.py", "with_host_lock.py", "to_end.sh"):
                (root / "tools" / tool).symlink_to(ROOT / "tools" / tool)
            (root / "proc/sys/kernel/tainted").write_text(f"{tainted}\n")
            (root / "proc/sys/kernel/random/uuid").write_text(f"{self.TOKEN}\n")
            (root / "log").write_text(f"[   10.5] nvidia_rs {self.BDF}: bringup note 4752001a 00000000\n")  # an older run
            if bad_start:
                with (root / "log").open("a") as log:
                    log.write("FAILED\n")
            paths = {"DEVICES": device.parent, "ORIGINAL": drivers / "nvidia", "REPLACEMENT": module, "RUN_DIR": mark.parent,
                     "OLD_MARK_DIR": root / "old", "HOST_LOCK": root / "lock", "TAINTED": root / "proc/sys/kernel/tainted"}
            # The real check of gpu_binding.py on the paths of this fixture.
            (root / "check.py").write_text(
                f"import os, sys\nfrom pathlib import Path\nsys.path.insert(0, {str(ROOT / 'tools')!r})\nimport gpu_binding\n"
                + "".join(f"gpu_binding.{name} = Path({str(path)!r})\n" for name, path in paths.items())
                + f"{FAKE_ROOT}raise SystemExit(gpu_binding.main(sys.argv[1:]))\n")
            # The real kernel_log.py, on that log.
            (root / "kernel_log.py").write_text(
                f"import sys\nsys.path.insert(0, {str(ROOT / 'tests/offline')!r})\nimport test_parity_and_binding_tools as tests\n"
                f"with tests.kmsg(open({str(root / 'log')!r}).read()):\n    tests.kernel_log.main()\n")
            group = f"group() {{ kill -s \"$1\" -- -$(cat '{root}/pid'); }}"
            sudo = f"""#!/bin/bash
for fd in /proc/$$/fd/*; do  # like sudo it closes descriptors
    fd=${{fd##*/}}; [ "$fd" -le 2 ] || [ "$fd" = 255 ] || eval "exec $fd>&-"
done
if [ "${{2##*/}}" = take_host_lock.py ]; then exec python3 "$2" '{root}/lock'; fi  # host_lock() of dual_gpu_parity.py
script=$(cat '{root}/pid') mark='{mark}' tainted='{root}/proc/sys/kernel/tainted'
{group}
look() {{ sleep 0.3; if flock -n '{root}/lock' true; then echo free; else echo busy; fi > '{root}/looked'; }}
if flock -n '{root}/lock' true; then echo "$* without the lock" >> '{root}/calls'; exit 9; fi
echo "${{*/"$NV_RS_LOCK_RUN"/RUN}}" >> '{root}/calls'  # its token is another one each time
name=${{2##*/}}
[ "$1 ${{name%.ko}}" != '{refused}' ] || {{
    if [ '{rival}' = trap ]; then mkdir '{module}' '{gpu}'; fi
    exit 1
}}
case "$1 $name" in
"python3 kernel_log.py") if [ "$3" = --last ]; then {at_last or ':'}; fi; shift 2; exec python3 '{root}/kernel_log.py' "$@" ;;
"insmod nvidia_rs_dma_retention.ko") mkdir -p '{helper}/holders'; echo 0 > '{helper}/refcnt' ;;
"insmod nvidia_rs.ko")
    {at_load or ':'}
    case '{rival}' in first|late) mkdir '{gpu}'; [ '{rival}' = late ] || mkdir '{module}'; exit 1 ;; esac
    mkdir '{module}' '{helper}/holders/nvidia_rs'; echo 1 > '{helper}/refcnt' ;;
"timeout -k") {at_workload or ':'} ;;
"python3 gpu_binding.py")
    [ "$3" = health ] || [ "$5 $6" = "--lock-held $(cat '{root}/lock')" ] || exit 9
    case "$3" in
    check|health|mark|unmark) shift 2; exec python3 '{root}/check.py' "$@" ;;
    release) {at_release or ':'}; [ "$3" = '{refused}' ] || rm '{device}/driver' ;;
    restore) {{ [ "$7" = --after-teardown ] && [ "$8" = "$(cat '{mark}')" ]; }} || exit 9; {at_restore or ':'}; rm '{mark}' ;;
    esac
    [ "$3" != '{refused}' ] || exit 1 ;;
"tee bind") mkdir '{gpu}' ;;
"tee unbind") {at_unbind or ':'}
    rmdir '{gpu}'; [ '{claim}' != unbind ] || echo 2 > '{helper}/refcnt'; printf '%s\\n' "$NEW_LINES" >> '{root}/log' ;;
"rmmod nvidia_rs") rmdir '{module}' '{helper}/holders/nvidia_rs'; echo $(($(cat '{helper}/refcnt') - 1)) > '{helper}/refcnt' ;;
"rmmod nvidia_rs_dma_retention") [ "$(cat '{helper}/refcnt')" = 0 ] || exit 1; rm -r '{helper}' ;;
esac
"""
            # Whatever goes wrong, no real module command of this host may run.
            stubs = {name: "#!/bin/sh\nexit 97\n" for name in ("insmod", "rmmod", "modprobe")}
            stubs |= {"sudo": sudo, "ps": f"#!/bin/sh\n{ps}\n",
                      "timeout": f"#!/bin/sh\necho workload >> '{root}/calls'\nmark='{mark}' tainted='{root}/proc/sys/kernel/tainted'\n{at_baseline}\n"}
            probe = f"{at_probe or ':'}{'; echo free; exit 1' if probe_fails else ''}"
            stubs["python3"] = (f'#!/bin/sh\n{group}\ncase "$1" in */dma_retention.py) {probe} ;; esac\n'
                                f'exec {sys.executable} "$@"\n')
            stubs["awk"] = (f'#!/bin/sh\n{group}\ncase "$2" in gpu=*) if [ -e filtered ]; then {at_verdict or ":"}; else touch filtered; {at_filter or ":"}; fi ;; esac\n'
                            f'exec {shutil.which("awk")} "$@"\n')
            for name, text in stubs.items():
                (root / "bin" / name).write_text(text)
                (root / "bin" / name).chmod(0o755)
            (root / "run.sh").write_text((ROOT / "tools/run_stage8b.sh").read_text())
            script = (ROOT / "tools/run_stage8b_locked.sh").read_text().replace("set -eu\n", "set -eu\necho $$ > pid\n", 1)
            script = script.replace("/sys/bus/", f"{root}/sys/bus/").replace("/sys/module/", f"{root}/sys/module/")
            script = script.replace("/run/nv-rs-dirty-", f"{root}/run/nv-rs-dirty-")
            (root / "tools/run_stage8b_locked.sh").write_text(script.replace("/proc/sys/", f"{root}/proc/sys/"))
            env = {"PATH": f"{root}/bin:{os.environ['PATH']}", "NEW_LINES": unload_lines, **({"BDF": bdf} if bdf is not None else {})}
            with open(root / "lock", "w") as other:
                if lock_busy:
                    fcntl.flock(other, fcntl.LOCK_EX)
                proc = subprocess.run(["sh", "run.sh"], cwd=root, env=env, capture_output=True, text=True, check=False, timeout=60,
                                      start_new_session=True, preexec_fn=stop_signals.by_default)
            # However the run ended, its lock is free again when its last command is over.
            self.assertEqual(subprocess.run(["flock", "-w", "5", str(root / "lock"), "true"], check=False).returncode, 0)
            self.mark, self.second = mark.exists(), (root / "second").read_text() if (root / "second").exists() else None
            self.lock = (root / "looked").read_text().strip() if (root / "looked").exists() else None
            self.override = (device / "driver_override").read_text().removesuffix("\n") if override else ""
            calls = (root / "calls").read_text().splitlines()
            if self.mark:
                # Not even a restore that is broken may run a command of the host.
                run = mock.Mock(side_effect=AssertionError("restore runs a command"))
                with (mock.patch.multiple(gpu_binding, **paths), mock.patch.object(gpu_binding, "write") as write,
                      mock.patch.object(gpu_binding, "subprocess", mock.Mock(run=run, Popen=run, TimeoutExpired=TimeoutError)),
                      mock.patch.object(gpu_binding.os, "geteuid", return_value=0), mock.patch.object(gpu_binding.os, "fstat", fake_root.fstat),
                      mock.patch.object(gpu_binding, "kernel_health", return_value=(0, None)),
                      mock.patch.object(gpu_binding, "smi_row", return_value={}),
                      mock.patch.object(gpu_binding.time, "sleep"),
                      contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()) as said):
                    gpu_binding.main(["restore", self.BDF])
                run.assert_not_called()
                self.restore, self.writes = said.getvalue(), write.call_args_list
            return proc, calls

    def assert_restore_by_hand_is_refused(self) -> None:
        self.assertTrue(self.mark)
        self.assertIn("had an unclean GR unload in this boot", self.restore)
        self.assertEqual(self.writes, [])

    def test_workload_that_timed_out_ends_all_gpu_work(self) -> None:
        # The log confirms a clean unload in each case, but a timeout is a stop signal of its own.
        for status in (124, 137):
            for lines in (self.NOTE, f"{self.PROBED}\n{self.REMOVED}", ""):
                with self.subTest(status=status, lines=lines):
                    proc, calls = self.run_script(lines, at_workload=f"exit {status}")
                    self.assertEqual(proc.returncode, 2, proc.stdout + proc.stderr)
                    self.assertIn(f"the workload timed out (HELLO_RC={status})", proc.stdout)
                    self.assertEqual(calls.count("workload"), 1)  # the baseline before the run
                    self.assertFalse([c for c in calls if "gpu_binding.py restore" in c or "gpu_binding.py health" in c])
                    # nvidia_rs could go on with DMA, so the teardown runs.
                    self.assertEqual(len([c for c in calls if c.startswith("tee") and c.endswith("/nvidia_rs/unbind")]), 1)
                    self.assertEqual([f"{c.split()[0]} {Path(c.split()[1]).stem}" for c in calls if c.startswith(("insmod", "rmmod"))],
                                     self.LOADS + self.UNLOADS)
                    self.assert_restore_by_hand_is_refused()
        # Any other failure of the workload is a result, and the GPU goes back.
        proc, calls = self.run_script(self.NOTE, at_workload="exit 1")
        self.assertEqual((proc.returncode, self.mark, calls.count(self.RESTORE), calls.count("workload")), (1, False, 1, 2))

    def test_address_in_capitals_names_the_same_gpu_and_mark(self) -> None:
        for lines, status in ((self.NOTE, 0), ("", 2)):
            with self.subTest(lines=lines):
                (_, usual), (proc, calls) = self.run_script(lines), self.run_script(lines, bdf=self.BDF.upper())
                paths = re.compile(r"\S*/sys/")  # of the fixture
                self.assertEqual((proc.returncode, [paths.sub("/sys/", c) for c in calls]), (status, [paths.sub("/sys/", c) for c in usual]),
                                 proc.stdout + proc.stderr)
                self.assertNotIn("B3:", proc.stdout + proc.stderr + "".join(calls))
                if status:
                    self.assert_restore_by_hand_is_refused()
        for bdf in ("b3:00.0", "0000:b3:00.0 ", "0000:b3:00.8", "../b3"):
            with self.subTest(bdf=bdf):
                proc, calls = self.run_script(self.NOTE, bdf=bdf)
                self.assertEqual((proc.returncode, calls, self.mark), (2, [f"python3 tools/gpu_binding.py check {bdf} --lock-held RUN"], False))
        for bdf in ("0000:B3:00.0\n", "0000:b3:00.0\n\n", "\n0000:b3:00.0", "0000:b3:00.0\n0000:b3:00.0"):
            with self.subTest(bdf=bdf):
                proc, calls = self.run_script(self.NOTE, bdf=bdf)
                self.assertEqual((proc.returncode, calls, self.mark), (1, [], False), proc.stdout + proc.stderr)
                self.assertIn("ABORT: BDF has more than one line", proc.stdout)

    def test_baseline_that_timed_out_ends_the_run(self) -> None:
        proc, calls = self.run_script(self.NOTE, at_baseline="exit 124")
        self.assertEqual((proc.returncode, calls), (124, [self.CHECK, "workload"]))

    UNHEALTHY = (({"tainted": "128"}, "the kernel has oopsed"), ({"tainted": "12417"}, "the kernel has oopsed"),
                 ({"tainted": ""}, "cannot tell"), ({"ps": "exit 1"}, "cannot tell"), ({"ps": "echo Ss systemd; exit 1"}, "cannot tell"),
                 ({"ps": ":"}, "cannot tell"), ({"ps": "echo STAT COMMAND"}, "cannot tell"),
                 ({"ps": "echo Ss systemd; echo D nv_open_q"}, "D-state NVIDIA kernel task"))

    def test_unhealthy_host_stops_the_run_before_the_first_baseline(self) -> None:
        for options, said in self.UNHEALTHY:
            with self.subTest(options=options):
                proc, calls = self.run_script(self.NOTE, **options)
                self.assertEqual((proc.returncode, calls, self.mark), (1, [self.CHECK], False), proc.stdout + proc.stderr)
                self.assertIn(said, proc.stderr)
                self.assertNotIn("HEALTHY\n", proc.stdout)
        proc, calls = self.run_script(self.NOTE, tainted="12289")  # P, O and E are what these modules leave
        self.assertEqual((proc.returncode, calls[-1]), (0, self.HEALTH), proc.stdout + proc.stderr)

    def test_unhealthy_host_after_the_restore_gets_no_second_baseline(self) -> None:
        later = '[ ! -e restored ] || { %s; }; echo Ss systemd'
        for options, said in (({"at_restore": 'echo 128 > "$tainted"'}, "the kernel has oopsed"),
                              *(({"at_restore": "touch restored", "ps": later % ps}, said) for ps, said in (
                                  ("exit 1", "cannot tell"), ("exit 0", "cannot tell"), ("echo D nvidia", "D-state NVIDIA kernel task")))):
            with self.subTest(options=options):
                proc, calls = self.run_script(self.NOTE, **options)
                self.assertEqual((proc.returncode, calls[-2:]), (3, [self.RESTORE, self.HEALTH]), proc.stdout + proc.stderr)
                self.assertEqual(calls.count("workload"), 1)
                self.assertIn(said, proc.stderr)
                self.assertIn("Stop all GPU work", proc.stdout)

    def test_unhealthy_host_after_the_second_baseline_fails_the_run(self) -> None:
        proc, calls = self.run_script(self.NOTE, at_baseline='[ -e first ] && echo 128 > "$tainted"; touch first')
        self.assertEqual((proc.returncode, calls[-4:]), (3, [self.RESTORE, self.HEALTH, "workload", self.HEALTH]), proc.stdout + proc.stderr)
        self.assertIn("the kernel has oopsed", proc.stderr)

    def test_unreadable_start_time_cannot_reuse_an_old_unload(self) -> None:
        proc, calls = self.run_script("", bad_start=True)
        self.assertNotEqual(proc.returncode, 0)
        self.assertEqual(calls, [self.CHECK, "workload", self.LAST])
        for options in ({"at_baseline": 'echo AGAIN >> "${mark%/run/*}/log"'},
                        *({"at_last": f"printf -- '{said}'; exit 0"} for said in ("", "\\n", "garbage\\n", "-1\\n", "7\\n8\\n", " 7\\n"))):
            with self.subTest(options=options):
                proc, calls = self.run_script(self.NOTE, **options)
                self.assertEqual((proc.returncode, self.mark), (1, False), proc.stdout + proc.stderr)
                self.assertIn("ABORT: cannot establish where the kernel log starts", proc.stdout)
                self.assertEqual(calls, [self.CHECK, "workload", self.LAST])

    def test_helper_module_goes_in_first_and_out_last(self) -> None:
        loads, unloads = self.LOADS, self.UNLOADS
        for options, want, status in (
                ({}, loads + unloads, 0),
                ({"helper_there": True}, [loads[1], unloads[0]], 0),
                ({"refused": loads[0]}, loads[:1], 1),
                ({"refused": loads[1]}, [*loads, unloads[1]], 1),
                # A module that stays: the script and its exit trap both try, and no GPU goes back.
                ({"refused": unloads[0]}, [*loads, unloads[0], unloads[0]], 2),
                ({"refused": unloads[1]}, [*loads, *unloads, unloads[1]], 2),
                ({"claim": "unbind"}, [*loads, *unloads, unloads[1]], 2),
                ({"claim": "unbind", "helper_there": True}, [loads[1], unloads[0]], 2),
                ({"probe_fails": True}, loads + unloads, 2),
                # The write of driver_override fails: what was there before stays.
                ({"refused": "tee driver_override"}, loads + unloads, 1)):
            with self.subTest(options=options):
                proc, calls = self.run_script(self.NOTE, **options)
                self.assertEqual(proc.returncode, status, proc.stdout + proc.stderr)
                modules = [c.split() for c in calls if c.startswith(("insmod", "rmmod"))]
                self.assertEqual([f"{c[0]} {Path(c[1]).stem}" for c in modules], want)
                self.assertEqual(self.RESTORE in calls, status == 0)
                if status:
                    self.assert_restore_by_hand_is_refused()
                else:
                    self.assertFalse(self.mark)
                if "driver_override" in options.get("refused", ""):
                    self.assertEqual(len([c for c in calls if "driver_override" in c]), 1)

    def test_refusal_before_the_release_runs_nothing(self) -> None:
        boot = Path("/proc/sys/kernel/random/boot_id").read_text()
        for options, calls_want in (
                ({"missing": self.HELPER}, []), ({"missing": self.CORE}, []),
                ({"claim": "before", "helper_there": True}, [self.CHECK]), ({"rival": "before"}, [self.CHECK]),
                ({"driver": "vfio-pci"}, [self.CHECK]), ({"override": "vfio-pci"}, [self.CHECK]), ({"override": "nvidia "}, [self.CHECK]),
                ({"dirty": "mark"}, [self.CHECK]), ({"dirty": boot}, [self.CHECK]), ({"lock_busy": True}, [])):
            with self.subTest(options=options):
                proc, calls = self.run_script(self.NOTE, **options)
                self.assertEqual((proc.returncode, calls), (1, calls_want), proc.stdout + proc.stderr)
                self.assertEqual((self.mark, self.override), (options.get("dirty") == "mark", options.get("override", "")))
        self.assertIn("another tool that loads nvidia_rs", proc.stderr)
        self.assertEqual(self.run_script(self.NOTE, dirty="older-boot\n")[0].returncode, 0)

    def test_refused_release_takes_only_its_own_mark_away(self) -> None:
        proc, calls = self.run_script(self.NOTE, refused="release")
        # The stub refuses by action, so nothing was released and nothing was loaded.
        self.assertEqual((proc.returncode, self.mark), (1, False), proc.stderr)
        release = f"python3 tools/gpu_binding.py release {self.BDF} --lock-held RUN"
        self.assertEqual(calls[-3:], [self.SET_MARK, release, self.TAKE_MARK])
        # Somebody else changed it meanwhile.
        proc, calls = self.run_script(self.NOTE, refused="release", at_release='echo another run >> "$mark"')
        self.assertEqual((proc.returncode, calls[-3:]), (1, [self.SET_MARK, release, self.TAKE_MARK]), proc.stderr)
        self.assertIn("is not the mark of this run", proc.stderr)
        self.assert_restore_by_hand_is_refused()

    def test_mark_of_somebody_else_is_neither_shared_nor_taken_away(self) -> None:
        proc, calls = self.run_script(self.NOTE, at_baseline='touch "$mark"')  # after the check, before its own mark
        self.assertNotEqual(proc.returncode, 0)
        self.assertEqual(calls, [self.CHECK, "workload", self.LAST, self.SET_MARK])
        self.assert_restore_by_hand_is_refused()

    def test_second_run_neither_starts_nor_takes_the_mark_of_the_first(self) -> None:
        second = "(sh run.sh; echo rc=$?) > second 2>&1"
        for lines, status in ((self.NOTE, 0), ("", 2)):  # without the note the unload is not confirmed
            with self.subTest(lines=lines):
                proc, calls = self.run_script(lines, at_unbind=second)
                self.assertEqual(proc.returncode, status, proc.stdout + proc.stderr)
                self.assertIn("another tool that loads nvidia_rs", self.second)
                self.assertIn("rc=1", self.second)
                self.assertEqual((calls.count(self.CHECK), calls.count("workload"), calls.count(self.SET_MARK)), (1, 1 + (status == 0), 1))
                if status:
                    self.assert_restore_by_hand_is_refused()

    def test_killed_run_leaves_the_mark_and_its_command_keeps_the_lock(self) -> None:
        kill = "kill -KILL $script; look"
        for options, last in (({"at_release": kill}, "release"), ({"at_unbind": kill}, "tee"), ({"at_restore": kill}, "restore")):
            with self.subTest(options=options):
                proc, calls = self.run_script(self.NOTE, **options)
                self.assertEqual((proc.returncode, self.lock), (-9, "busy"), proc.stdout + proc.stderr)
                self.assertIn(last, calls[-1])
                if last != "restore":  # that one was allowed to go on, and took the mark away
                    self.assert_restore_by_hand_is_refused()

    def test_signal_waits_until_the_gpu_is_back(self) -> None:
        for step, (name, status) in itertools.product(
                ("at_release", "at_workload", "at_unbind", "at_probe", "at_filter", "at_verdict", "at_restore"),
                (("INT", 130), ("TERM", 143), ("HUP", 129))):
            with self.subTest(step=step, signal=name):
                proc, calls = self.run_script(self.NOTE, **{step: f"group {name}; sleep 0.1"})
                self.assertEqual((proc.returncode, self.mark), (status, False), proc.stdout + proc.stderr)
                self.assertEqual(calls.count(self.RESTORE), 1)
                # Nothing is loaded any more after a signal during the release.
                self.assertEqual(len([c for c in calls if c.startswith(("insmod", "rmmod"))]), 0 if step == "at_release" else 4)

    def test_signal_during_the_load_skips_the_workload_but_not_the_restore(self) -> None:
        proc, calls = self.run_script(f"{self.PROBED}\n{self.REMOVED}", at_load="group TERM; sleep 0.1")
        self.assertEqual((proc.returncode, self.mark), (143, False), proc.stdout + proc.stderr)
        self.assertFalse([c for c in calls if c.startswith("timeout -k")])
        self.assertIn(f"insmod kernel-open/nvidia_rs.ko pci_target={self.BDF} runtime_engines=1 open_trace=1", calls)
        self.assertEqual([c.split(".ko")[0].replace("kernel-open/", "") for c in calls if c.startswith(("insmod", "rmmod"))],
                         self.LOADS + self.UNLOADS)
        self.assertEqual(calls.count(self.RESTORE), 1)

    def test_unload_without_a_note_needs_the_whole_log_of_a_gpu_that_nothing_opened(self) -> None:
        step = f"[   20.5] nvidia_rs {self.BDF}: bringup note 4c4700f0 00000002"
        for lines, allowed in (((self.PROBED, self.REMOVED), True), ((self.REMOVED,), False), ((self.PROBED,), False), ((), False),
                               ((self.REMOVED, self.PROBED), False), ((self.PROBED, step, self.REMOVED), False),
                               ((step, self.PROBED, self.REMOVED), False),
                               ((self.PROBED, "[   20.5] nvidia_rs: open-trace: glue-enter", self.REMOVED), False),
                               ((self.PROBED, self.NOTE.replace("00000000", "00000065"), self.REMOVED), False),
                               ((self.PROBED, step, self.NOTE, self.REMOVED), True),
                               ((self.PROBED.replace("b3:", "1a:"), self.REMOVED), False),
                               ((self.PROBED.replace("engines armed for first open", "_engines=0"), self.REMOVED), False)):
            for stop in ("", "group TERM; sleep 0.1"):
                with self.subTest(lines=lines, stop=stop):
                    proc, calls = self.run_script("\n".join(lines), at_load=stop)
                    self.assertEqual(proc.returncode, 2 if not allowed else 143 if stop else 0, proc.stdout + proc.stderr)
                    self.assertEqual((self.RESTORE in calls, self.mark), (allowed, not allowed))
        clean, log = f"{self.PROBED}\n{self.REMOVED}", '"${mark%/run/*}/log"'
        overwrite = f'sed -i "s/.*/SKIPPED/" {log}'
        for options, status in (
                # An open before the probe was logged and then overwritten: the rest looks as if nothing opened the GPU.
                ({"at_load": f'echo "[   20.0] nvidia_rs: open-trace: glue-enter" >> {log}', "at_unbind": overwrite}, 2),
                # Only what was there before the run is overwritten.
                ({"at_unbind": overwrite}, 0)):
            with self.subTest(options=options):
                proc, calls = self.run_script(clean, **options)
                self.assertEqual((proc.returncode, self.RESTORE in calls, self.mark), (status, not status, bool(status)),
                                 proc.stdout + proc.stderr)
                self.assertEqual(self.run_script(self.NOTE, **options)[0].returncode, 0)  # the note may stand alone
        # The probe of an older run.
        proc, calls = self.run_script(self.REMOVED, at_baseline=f"echo '{self.PROBED}' >> {log}")
        self.assertEqual((proc.returncode, self.RESTORE in calls, self.mark), (2, False, True), proc.stdout + proc.stderr)
        # The reader falls behind after it had the probe, so what it did not see may be an open.
        other = "[   20.3] usb 1-2: new device"
        for lost in ("LOST", "SKIPPED"):
            for lines, allowed in (((self.PROBED, lost, self.REMOVED), False), ((self.PROBED, lost, other, self.REMOVED), False),
                                   ((lost, self.PROBED, self.REMOVED), False), ((self.PROBED, self.REMOVED, lost, other), True),
                                   ((self.PROBED, lost, self.NOTE, self.REMOVED), True)):
                with self.subTest(lines=lines):
                    proc, calls = self.run_script("\n".join(lines))
                    self.assertEqual((proc.returncode, self.RESTORE in calls, self.mark), (0 if allowed else 2, allowed, not allowed),
                                     proc.stdout + proc.stderr)
        for broken in BROKEN:
            with self.subTest(broken=broken):
                proc, calls = self.run_script(f"{self.PROBED}\n{broken}\n{self.REMOVED}")
                self.assertEqual((proc.returncode, self.RESTORE in calls, self.mark), (2, False, True), proc.stdout + proc.stderr)
        # A read that fails ends the run, whatever was read before, and so does the note of an older run that comes again.
        for lines in ((self.PROBED, self.REMOVED, self.NOTE, "FAILED"), (self.PROBED, step, "AGAIN", self.REMOVED)):
            with self.subTest(lines=lines):
                proc, calls = self.run_script("\n".join(lines))
                self.assertEqual((proc.returncode, self.RESTORE in calls, self.mark), (1, False, True), proc.stdout + proc.stderr)
        proc, _ = self.run_script("\n".join((other, self.PROBED, other, self.REMOVED, other)))
        self.assertEqual((proc.returncode, self.mark), (0, False), proc.stdout + proc.stderr)
        # The number is taken before anything is loaded.
        self.assertLess(calls.index(self.LAST), next(i for i, call in enumerate(calls) if call.startswith("insmod")))
        # The driver still writes these lines.
        kernel = ROOT / "kernel-open/nvidia"
        for source, text in (("pci_driver.c", self.PROBED.split(": ", 1)[1]), ("pci_driver.c", 'nv_rs_open_trace("remove-exit")'),
                             ("gpu_owner.c", 'nv_rs_open_trace("glue-enter")'), ("gpu_owner.c", '"nvidia_rs: open-trace: %s')):
            self.assertIn(text, (kernel / source).read_text())

    def test_what_a_program_wrote_to_the_kernel_log_confirms_nothing(self) -> None:
        def program(lines):
            return re.sub(r"(?m)^(\[ *[\d.]+\] )", r"\1userspace: ", lines)

        failed = self.NOTE.replace("00000000", "00000065")
        for lines, allowed in (((program(self.NOTE),), False), ((self.PROBED, "LOST", program(self.NOTE), self.REMOVED), False),
                               ((program(self.PROBED), self.REMOVED), False), ((self.PROBED, program(self.REMOVED)), False),
                               ((self.PROBED, program(self.REMOVED), "LOST", self.REMOVED), False),
                               ((program(self.PROBED), "LOST", self.REMOVED), False),
                               ((self.PROBED, program("[   20.4] nvidia_rs: open-trace: glue-enter"), self.REMOVED), True),
                               ((program(failed), self.NOTE), True), ((program(self.NOTE), failed), False)):
            with self.subTest(lines=lines):
                proc, calls = self.run_script("\n".join(lines))
                self.assertEqual((proc.returncode, self.RESTORE in calls, self.mark), (0 if allowed else 2, allowed, not allowed),
                                 proc.stdout + proc.stderr)

    def test_signal_does_not_replace_a_missing_confirmation(self) -> None:
        for lines, options in ((self.NOTE, {"at_probe": "group TERM", "probe_fails": True}), ("", {"at_filter": "group TERM"}),
                               (self.NOTE, {"at_filter": "exit 1"}), (self.NOTE, {"at_verdict": "exit 1"})):
            with self.subTest(options=options):
                proc, calls = self.run_script(lines, **options)
                self.assertNotIn(proc.returncode, (0, 143), proc.stdout + proc.stderr)
                self.assertNotIn(self.RESTORE, calls)
                self.assert_restore_by_hand_is_refused()

    def test_workload_can_be_ended_and_the_teardown_waits_for_it(self) -> None:
        for command, status in (("sh -c 'kill -TERM $$; echo ignored > looked'", 143),  # timeout ends it like this
                                ("kill -TERM $PPID; sleep 0.3", 0)):  # the shell around sudo gets one as well
            with self.subTest(command=command):
                proc, calls = self.run_script(self.NOTE, at_workload=command)
                self.assertEqual((proc.returncode, self.lock, self.mark), (status, None, False), proc.stdout + proc.stderr)
                self.assertEqual(calls.count(self.RESTORE), 1)

    def test_run_itself_does_not_start_without_the_lock(self) -> None:
        for lead in ([], ["--lock-held"]):  # the second one without the token of a run
            proc = subprocess.run(["sh", str(ROOT / "tools/run_stage8b_locked.sh"), *lead, "tag"], check=False, capture_output=True, text=True,
                                  timeout=60, cwd="/", env={"PATH": os.defpath})
            self.assertEqual((proc.returncode, proc.stdout), (1, "ABORT: start tools/run_stage8b.sh, which takes the lock of the host\n"))

    def test_nvidia_rs_of_another_tool_and_its_gpu_stay(self) -> None:
        for options, want, status in (({"rival": "first"}, self.LOADS, 1), ({"rival": "late"}, self.LOADS, 1),
                                      ({"rival": "trap", "refused": self.UNLOADS[1]}, self.LOADS + self.UNLOADS, 2)):
            with self.subTest(options=options):
                proc, calls = self.run_script(self.NOTE, **options)
                self.assertEqual(proc.returncode, status, proc.stdout + proc.stderr)
                self.assertIn("not by this run", proc.stdout)
                modules = [c.split() for c in calls if c.startswith(("insmod", "rmmod"))]
                self.assertEqual([f"{c[0]} {Path(c[1]).stem}" for c in modules], want)
                # In the third case this run had the GPU first: it sets and clears the override, binds and unbinds.
                self.assertEqual(len([c for c in calls if c.startswith("tee")]), 4 if options["rival"] == "trap" else 0)
                self.assertNotIn(self.RESTORE, calls)
                self.assert_restore_by_hand_is_refused()

    def test_only_the_unload_note_of_its_own_gpu_allows_the_restore(self) -> None:
        note = "[   20.5] nvidia_rs 0000:b3:00.0: bringup note 4752001a 00000000"
        other = note.replace("b3:", "1a:")
        for lines, allowed in ((note, True), (other, False), (f"{other}\n{note}", True), (note + "0", False),
                               (note + "A", False), (note.replace("bringup note", "copied from 0000:1a:00.0:"), False),
                               (note + "\n" + note.replace("00000000", "00000065"), False),
                               (note.replace("0000:b3", "10000:b3"), False), (note.replace("00.0:", "00:0:"), False),
                               (note.replace("0000:b3", "x0000:b3"), False), (note.replace("00.0:", "00.0.1:"), False),
                               (note.replace("00000000", "00000065"), False)):
            with self.subTest(lines=lines):
                proc, calls = self.run_script(lines)
                self.assertIn("rmmod nvidia_rs", calls, proc.stderr)
                self.assertEqual(proc.returncode, 0 if allowed else 2, proc.stdout + proc.stderr)
                self.assertEqual(self.RESTORE in calls, allowed)
                self.assertEqual("UNSAFE TO REBIND" in proc.stdout, not allowed)
                self.assertEqual(self.mark, not allowed)

    def test_shell_syntax_and_posix_awk_under_system_awk(self) -> None:
        for script in ("run_stage8b.sh", "run_stage8b_locked.sh"):
            subprocess.run(["sh", "-n", str(ROOT / "tools" / script)], check=True, timeout=60)
        note = "nvidia_rs 0000:b3:00.0: bringup note 4752001a 00000000"
        proc, _ = self.run_script(f"[  100.25] {note}")  # after the older one
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertNotIn("[   10.500000]", proc.stdout)
        self.assertIn(f"[  100.250000] {note}", proc.stdout)


if __name__ == "__main__":
    unittest.main()
