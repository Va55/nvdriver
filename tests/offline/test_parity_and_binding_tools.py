#!/usr/bin/env python3
"""Offline unit tests for tools/{dual_gpu_parity.py,gpu_binding.py,run_stage8b.sh}."""

from __future__ import annotations

import contextlib
import inspect
import io
import json
import os
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools"))

import dual_gpu_parity  # noqa: E402
import gpu_binding  # noqa: E402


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
                dual_gpu_parity.run_parity(args, mock.Mock(), "stock", "rust")
                build.assert_not_called()
                health.assert_called_once_with()
                health.reset_mock()
                os.utime(header, (2000, 2000))
                build.side_effect = subprocess.CalledProcessError(1, "cc")
                with self.assertRaises(subprocess.CalledProcessError):
                    dual_gpu_parity.run_parity(args, mock.Mock(), "stock", "rust")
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
                dual_gpu_parity.run_parity(args, mock.Mock(), "stock", "rust")

    def setUp(self) -> None:
        for stop in gpu_binding.STOP_SIGNALS:  # main() changes them
            self.addCleanup(signal.signal, stop, signal.getsignal(stop))

    def test_health_requires_a_successful_process_listing(self) -> None:
        failed = subprocess.CompletedProcess(["ps"], 1, "", "process list unavailable")
        with (mock.patch.object(dual_gpu_parity.Path, "read_text", return_value="0"),
              mock.patch.object(subprocess, "run", return_value=failed)):
            with self.assertRaisesRegex(SystemExit, "process list unavailable"):
                dual_gpu_parity.check_health()

    def test_health_detects_a_blocked_nvidia_task(self) -> None:
        for listing, healthy in (("STAT COMMAND\nS nvidia-helper\n", True),
                                 ("STAT COMMAND\nD nv_open_q\n", False)):
            with self.subTest(listing=listing):
                ps = subprocess.CompletedProcess(["ps"], 0, listing, "")
                with (mock.patch.object(dual_gpu_parity.Path, "read_text", return_value="128"),
                      mock.patch.object(subprocess, "run", return_value=ps)):
                    self.assertEqual(dual_gpu_parity.check_health(), (128, healthy))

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
            json.dumps(stock), "[   1.0] nvidia_rs: previous run", "", "", "", json.dumps(rust),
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
                return path in (suite, dual_gpu_parity.MODULE)

            def fake_run(cmd, **_kwargs):
                return subprocess.CompletedProcess(cmd, 0, next(stdout), "")

            with (mock.patch.object(sys, "argv", ["dual_gpu_parity", "--no-rebind"]),
                  mock.patch.object(Path, "exists", fake_exists),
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
        """Stands in for host_lock(): no sudo, and nothing else holds it."""
        return subprocess.Popen(["sh", "-c", "echo locked; cat"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)

    def run_pair(self, argv, unload_lines="", device_ids=None, marks=(), bound=(), fail=None, host_lock=None,
                 teardown_errors=(), old_marks=None, loaded=None, module_file=True):
        """Run main() with every command recorded. Returns exit status, commands, files written and output.

        `marks` are the files in /run before the run, `old_marks` those in the checkout with their text. `bound`
        are the GPUs with a driver, `loaded` is (part of) the command with which nvidia_rs appears, "" for before
        the run, `fail` is (part of a command, exception it raises, or a function to call). An exception that leaves
        main() is returned as the status. Nothing here reads the PCI devices or /run of the host. `self.to_end` gets
        the commands that are waited for without a timeout, a teardown shows if Ctrl-C can reach it."""
        stock = {"passed": True, "uuid": "a" * 32, "kernel_digests": ["0x1234"]}
        commands: list[str] = []
        logs = iter(["[   1.0] nvidia_rs: previous run", unload_lines])
        device_ids = device_ids or {}
        real_read, real_exists = Path.read_text, Path.exists
        self.to_end = []

        def fake_run(cmd, **_kwargs):
            commands.append(cmd)
            if fail and fail[0] in cmd and (fail[0] != "sudo dmesg" or commands.count(cmd) == 2):
                if isinstance(fail[1], BaseException):
                    raise fail[1]
                fail[1]()
            out = ""
            if cmd.startswith("sudo touch "):
                Path(cmd.removeprefix("sudo touch ")).touch()
            elif cmd.startswith("sudo rm "):
                path = cmd.removeprefix("sudo rm ")
                Path(path.removeprefix("-f ")).unlink(missing_ok=path.startswith("-f "))
            elif cmd == "sudo dmesg":
                out = next(logs)
            elif "rmapi_namespace_launcher" in cmd:
                out = json.dumps({**stock, "uuid": "b" * 32})
            elif cmd.startswith("timeout 45 "):
                out = json.dumps(stock)
            return subprocess.CompletedProcess(cmd, 0, out, "")

        def fake_run_to_end(cmd, **_kwargs):
            self.to_end.append(cmd)
            return fake_run(cmd)

        def fake_teardown(bdf, module_is_ours):
            blocked = signal.pthread_sigmask(signal.SIG_BLOCK, ()) >= set(gpu_binding.STOP_SIGNALS)
            commands.append(f"teardown {bdf}" + ("" if module_is_ours else ", module stays")
                            + ("" if blocked else ", can be interrupted"))
            return list(teardown_errors)

        def fake_read(path, *args, **kwargs):
            if path == Path("/proc/sys/kernel/random/boot_id"):
                return "this-boot\n"
            if path.name == "device" and path.is_relative_to("/sys/bus/pci/devices"):
                if path.parent.name not in device_ids:
                    raise FileNotFoundError(path)
                return device_ids[path.parent.name] + "\n"
            return real_read(path, *args, **kwargs)

        def fake_exists(path, *args, **kwargs):
            if path.is_relative_to("/sys/bus/pci/devices"):
                return path.name == "driver" and path.parent.name in bound
            if path == Path("/sys/module/nvidia_rs"):
                return loaded is not None and (not loaded or any(loaded in cmd for cmd in commands))
            if path == dual_gpu_parity.MODULE:
                return module_file
            return real_exists(path, *args, **kwargs)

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
                  mock.patch.multiple(dual_gpu_parity, SUITE_BIN=suite, SUITE_SRC=suite,
                                      REPORT_OUT=base / "tracked.json", OUT_DIR=base,
                                      host_lock=host_lock or self.free_lock),
                  mock.patch.multiple(gpu_binding, RUN_DIR=run, OLD_MARK_DIR=base),
                  mock.patch.object(dual_gpu_parity, "check_health", return_value=(0, True)),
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
            told[:] = [c.replace(str(suite), "SUITE").replace(str(run), "/run").replace(td, "OUT").replace(str(ROOT), "ROOT") for c in told]
        return status, commands, files, output.getvalue()

    MARK = "nv-rs-dirty-0000:b3:00.0"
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
            "sudo touch /run/nv-rs-dirty-0000:b3:00.0",
            "sudo insmod ROOT/kernel-open/nvidia_rs.ko pci_target=0000:b3:00.0 runtime_engines=1",
            "echo nvidia_rs | sudo tee /sys/bus/pci/devices/0000:b3:00.0/driver_override >/dev/null",
            "echo 0000:b3:00.0 | sudo tee /sys/bus/pci/drivers/nvidia_rs/bind >/dev/null",
            "sudo timeout -k 5 45 python3 ROOT/tools/rmapi_namespace_launcher.py --gpu-node 0=/dev/nvidia-rs-rmapi-gpu0 "
            f"--bdf 0=0000:b3:00.0 --strace-out OUT/dual-gpu-parity.strace -- SUITE {cubin} 0000:b3:00.0",
            "teardown 0000:b3:00.0",
            "sudo dmesg",
            "sudo rm /run/nv-rs-dirty-0000:b3:00.0",
            "sudo python3 ROOT/tools/gpu_binding.py restore 0000:b3:00.0 --lock-held",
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
        self.assertEqual(commands[2:4], ["sudo touch /run/nv-rs-dirty-0000:b3:00.0",
                                         "sudo python3 ROOT/tools/gpu_binding.py release 0000:b3:00.0 --lock-held"])
        self.assertEqual(self.to_end[:2], commands[2:4])
        self.assertFalse([c for c in commands if "driver_override" in c or "/bind" in c])

    def test_default_pair_still_needs_the_unload_note(self) -> None:
        for argv, status in ((["--no-rebind"], 1), ([], 2)):
            with self.subTest(argv=argv):
                got, commands, files, _ = self.run_pair(argv, "[   2.0] nvidia_rs: 4752001a 00000065")
                self.assertEqual(got, status)
                self.assertIn(self.MARK, files)
                self.assertFalse([c for c in commands if "restore" in c])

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

    def test_teardown_removes_only_a_module_that_was_not_there_before(self) -> None:
        # insmod can load the module and still not return, so a failed insmod does not mean "not loaded".
        for exc in (KeyboardInterrupt(), subprocess.CalledProcessError(1, "insmod")):
            # Somebody else can load it after the first look, while this run takes the GPU from its driver.
            # The mark stays also when nothing is loaded (None) and the log, without a new line, does not name the GPU:
            # that does not show that no probe ran.
            for loaded, teardown in ((None, "teardown 0000:b3:00.0"), ("insmod", "teardown 0000:b3:00.0"),
                                     ("release", "teardown 0000:b3:00.0, module stays")):
                with self.subTest(exc=type(exc).__name__, loaded=loaded):
                    status, commands, files, _ = self.run_pair([], "[   1.0] nvidia_rs: previous run", fail=("insmod", exc),
                                                               loaded=loaded, bound=("0000:b3:00.0",))
                    self.assertIs(status, exc)
                    self.assertEqual(commands[-1], teardown)
                    self.assertIn(self.MARK, files)

    def test_module_file_missing_or_loaded_stops_before_any_command(self) -> None:
        for options, said in (({"module_file": False}, "nvidia_rs.ko is missing"), ({"loaded": ""}, "already loaded")):
            with self.subTest(said=said):
                status, commands, files, output = self.run_pair([], self.V100_NOTE, bound=("0000:b3:00.0",), **options)
                self.assertEqual((status, commands, files), (1, [], {}))
                self.assertIn(said, output)

    def start_tool(self, code: str, *args: str, **kwargs) -> subprocess.Popen:
        """Run code with dual_gpu_parity in a session of its own, so that a signal to it does not reach this test."""
        code = ("import signal, sys\nfrom pathlib import Path\nimport dual_gpu_parity\n"
                "signal.signal(signal.SIGINT, signal.default_int_handler)\n" + code)
        return subprocess.Popen([sys.executable, "-c", code, *args], cwd=ROOT / "tools", start_new_session=True, **kwargs)

    def wait_for(self, path: Path, tool: subprocess.Popen) -> None:
        while not path.exists():
            self.assertIsNone(tool.poll())
            time.sleep(0.01)

    # Signals do not end this command, like an unbind that is still in the kernel. $1 and $2 are files.
    STUCK = "echo x | sh -c 'trap \"\" INT TERM HUP; touch \"$1\"; sleep 1; touch \"$2\"' sh "

    def test_ctrl_c_waits_for_a_command_that_the_kernel_works_on(self) -> None:
        for stop in gpu_binding.STOP_SIGNALS:
            with self.subTest(stop=stop.name), tempfile.TemporaryDirectory(prefix="with space ") as td:
                started, done = Path(td, "started"), Path(td, "done")
                tool = self.start_tool("for stop in dual_gpu_parity.STOP_SIGNALS:\n"
                                       "    signal.signal(stop, signal.default_int_handler)\n"
                                       "try:\n    dual_gpu_parity.sh_to_end(sys.argv[1])\n"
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
        self.run_pair([], self.V100_NOTE)
        self.assertIs(signal.getsignal(signal.SIGTERM), signal.default_int_handler)
        self.assertEqual(signal.getsignal(signal.SIGHUP), signal.SIG_IGN)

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
                self.assertIn("teardown 0000:b3:00.0", commands)
                self.assertFalse([c for c in commands if "restore" in c])
                self.assertIn(self.MARK, files)
                self.assertEqual(self.run_pair([], self.V100_NOTE, marks=files)[:2], (2, []))
        # Ctrl-C during the workload is one of them. It has to wait for the teardown as well.
        for step in ("rmapi_namespace_launcher", "insmod"):
            status, commands, files, _ = self.run_pair([], self.V100_NOTE, fail=(step, KeyboardInterrupt()))
            self.assertIsInstance(status, KeyboardInterrupt)
            self.assertEqual(commands[-1], "teardown 0000:b3:00.0")
            self.assertIn(self.MARK, files)

    def test_failure_before_insmod_leaves_no_new_mark(self) -> None:
        for step in ("sudo touch", "gpu_binding.py release"):
            for marks in ((), (self.MARK,)):
                if marks and step == "sudo touch":
                    continue  # A mark that is there already is not set again.
                with self.subTest(step=step, marks=marks):
                    fail = (step, subprocess.CalledProcessError(1, step))
                    status, commands, files, _ = self.run_pair(["--no-rebind"], self.V100_NOTE, marks=marks,
                                                               bound=("0000:b3:00.0",), fail=fail)
                    self.assertIs(status, fail[1])
                    self.assertEqual([name for name in files if name.startswith("nv-rs")], list(marks))
                    self.assertFalse([c for c in commands if "insmod" in c])
                    self.assertEqual([c for c in commands if "release" in c] != [], step != "sudo touch")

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
                                   "with dual_gpu_parity.host_lock() as lock:\n"
                                   "    lock.stdout.readline()\n    dual_gpu_parity.sh_to_end(sys.argv[1])\n",
                                   # The last command of the shell, so that the shell could leave its place to it.
                                   "sudo " + self.STUCK.removeprefix("echo x | ") + shlex.join([str(started), str(done)]), str(lock),
                                   env={**os.environ, "PATH": f"{td}:{os.environ['PATH']}"})
            self.wait_for(started, tool)
            tool.kill()
            tool.wait()
            with mock.patch.object(gpu_binding, "HOST_LOCK", lock):
                with self.assertRaisesRegex(SystemExit, "already running"):
                    gpu_binding.lock_host()
                self.assertFalse(done.exists())
                for _ in range(1000):
                    with contextlib.suppress(SystemExit):
                        os.close(gpu_binding.lock_host())
                        break
                    time.sleep(0.01)
                self.assertTrue(done.exists())

    @unittest.skipUnless(shutil.which("flock"), "needs flock")
    def test_second_run_on_the_host_stops_before_any_command(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            self.fake_sudo(td)
            lock = Path(td, "lock")
            real = dual_gpu_parity.host_lock
            with (mock.patch.dict(os.environ, PATH=f"{td}:{os.environ['PATH']}"),
                  mock.patch.object(dual_gpu_parity, "HOST_LOCK", lock)):
                with real() as first:
                    self.assertEqual(first.stdout.readline(), "locked\n")
                    self.assertEqual(lock.stat().st_mode & 0o777, 0o600)
                    # Ctrl-C reaches the holder too. The lock has to last until the teardown is done.
                    for stop in gpu_binding.STOP_SIGNALS:
                        os.killpg(first.pid, stop)
                    with self.assertRaises(subprocess.TimeoutExpired):
                        first.wait(0.5)
                    status, commands, files, output = self.run_pair([], self.V100_NOTE, host_lock=real)
                self.assertEqual((status, commands, files), (1, [], {}))
                self.assertIn("another dual_gpu_parity.py or dev_reload.sh is running", output)
                for _ in range(2):  # The first of these gives the lock back.
                    self.assertEqual(self.run_pair([], self.V100_NOTE, host_lock=real)[0], 0)

    def test_reload_and_parity_run_share_one_lock(self) -> None:
        reload = (ROOT / "tools/dev_reload.sh").read_text()
        self.assertIn(f"\nLOCK_FILE={dual_gpu_parity.HOST_LOCK}\n", reload)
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
        self.assertIn("teardown 0000:42:00.0", commands)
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
            insmod_done=True,
            run_cmd=fake_run,
            path_exists=lambda _p: True,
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
            insmod_done=True,
            run_cmd=fake_run,
            path_exists=lambda _p: True,
        )
        self.assertEqual(len(calls), 3)
        self.assertTrue(any("TimeoutExpired" in e for e in errors))


class GpuBindingTests(unittest.TestCase):
    def test_check_no_d_state_fails_closed_when_ps_fails(self) -> None:
        failed = subprocess.CompletedProcess(["ps", "-eo", "stat,comm"], 1, "", "permission denied")
        with mock.patch.object(gpu_binding.subprocess, "run", return_value=failed):
            with self.assertRaises(SystemExit) as ctx:
                gpu_binding.check_no_d_state()
        self.assertIn("ps", str(ctx.exception))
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


class RunStage8bTests(unittest.TestCase):
    def run_script(self, unload_lines: str, *, bad_start=False) -> tuple[subprocess.CompletedProcess, list[str]]:
        """Run a copy of the script on a false /sys and /proc. The unbind writes `unload_lines` to the kernel log."""
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            gpu, module = root / "sys/bus/pci/drivers/nvidia_rs/0000:b3:00.0", root / "sys/module/nvidia_rs"
            for path in (root / "bin", gpu.parent, module.parent, root / "proc/sys/kernel"):
                path.mkdir(parents=True)
            (root / "proc/sys/kernel/tainted").write_text("0\n")
            (root / "log").write_text("[   10.5] nvidia_rs 0000:b3:00.0: bringup note 4752001a 00000000\n")  # an older run
            if bad_start:
                with (root / "log").open("a") as log:
                    log.write("no timestamp\n")
            sudo = f"""#!/bin/sh
echo "$*" >> '{root}/calls'
case "$1 ${{2##*/}}" in
"dmesg ") cat '{root}/log' ;;
"insmod nvidia_rs.ko") mkdir '{module}' ;;
"tee bind") mkdir '{gpu}' ;;
"tee unbind") rmdir '{gpu}'; printf '%s\\n' "$NEW_LINES" >> '{root}/log' ;;
"rmmod nvidia_rs") rmdir '{module}' ;;
esac
"""
            for name, text in (("sudo", sudo), ("ps", "#!/bin/sh\n"), ("timeout", "#!/bin/sh\n")):
                (root / "bin" / name).write_text(text)
                (root / "bin" / name).chmod(0o755)
            script = (ROOT / "tools/run_stage8b.sh").read_text()
            script = script.replace("/sys/bus/", f"{root}/sys/bus/").replace("/sys/module/", f"{root}/sys/module/")
            (root / "run.sh").write_text(script.replace("/proc/sys/", f"{root}/proc/sys/"))
            env = {"PATH": f"{root}/bin:{os.environ['PATH']}", "NEW_LINES": unload_lines}
            proc = subprocess.run(["sh", "run.sh"], cwd=root, env=env, capture_output=True, text=True, check=False, timeout=60)
            return proc, (root / "calls").read_text().splitlines()

    def test_unreadable_start_time_cannot_reuse_an_old_unload(self) -> None:
        proc, calls = self.run_script("", bad_start=True)
        self.assertNotEqual(proc.returncode, 0)
        self.assertEqual(calls, ["dmesg"])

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
                self.assertEqual("python3 tools/gpu_binding.py restore 0000:b3:00.0" in calls, allowed)
                self.assertEqual("UNSAFE TO REBIND" in proc.stdout, not allowed)

    def test_shell_syntax_and_posix_awk_under_system_awk(self) -> None:
        subprocess.run(["sh", "-n", str(ROOT / "tools" / "run_stage8b.sh")], check=True, timeout=60)
        note = "nvidia_rs 0000:b3:00.0: bringup note 4752001a 00000000"
        proc, _ = self.run_script(f"[   10.5] {note}\n[  100.25] {note}")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertNotIn("[   10.5]", proc.stdout)
        self.assertIn(f"[  100.25] {note}", proc.stdout)


if __name__ == "__main__":
    unittest.main()
