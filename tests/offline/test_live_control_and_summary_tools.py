#!/usr/bin/env python3
"""Offline tests for live_control_test, run_live_control,
summarize_original_dispatch, summarize_original_live_init, and
reconcile_native_fifo_live_bootstrap hardening.
"""
import fcntl
import hashlib
import importlib.util
import io
import json
import os
import shutil
import signal
import stat
import subprocess
import sys
from pathlib import Path
import tempfile
import unittest
from contextlib import redirect_stdout
from unittest import mock

if __package__:
    from . import fake_root, stop_signals
else:
    import fake_root
    import stop_signals

ROOT = Path(__file__).resolve().parents[2]


def _load(name: str, rel: str):
    spec = importlib.util.spec_from_file_location(name, ROOT / rel)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load module spec for {rel}")
    mod = importlib.util.module_from_spec(spec)
    with mock.patch.object(sys, "path", [str(ROOT / "tools"), *sys.path]):  # as when the tool runs as a script
        spec.loader.exec_module(mod)
    return mod


def drive_live_control(root, event):
    """run_live_control.py with modules that exist only in `root`, for a process of its own. `event`: a signal that the
    process gets while the helper goes in, with "rmmod " before it while the helper goes out and with "bindings " during
    the last look at the GPUs, or "str" for a probe whose error is interrupted while it becomes text."""
    root = Path(root)
    runner = _load("run_live_control", "tools/run_live_control.py")
    node, sysfs = root / "nvidia-rsctl", root / "sys"
    for path in ("kernel-open/nvidia_rs.ko", "kernel-open/nvidia_rs_dma_retention.ko", "target/compat32-rust-driver",
                 "sys/class/misc/nvidia-rsctl/dev", "sys/module/x"):
        (root / path).parent.mkdir(parents=True, exist_ok=True)
        (root / path).touch()
    (sysfs / "class/misc/nvidia-rsctl/dev").write_text("10:42\n")

    class Interrupted(Exception):
        def __str__(self):
            raise KeyboardInterrupt

    real_run, (when, _, name_of_signal) = runner.gpu_binding.run_bounded, event.rpartition(" ")

    def fake_run(cmd, **kwargs):
        inherited = real_run(["sh", "-c", "ls -l /proc/$$/fd"], timeout=60, text=True).stdout
        if f"{root / 'lock'}\n" not in inherited:
            raise AssertionError(f"{cmd[0]} does not hold the lock")
        if cmd[0] not in ("insmod", "rmmod"):
            if event == "str":
                raise Interrupted
            return subprocess.CompletedProcess(cmd, 0, "{}", "")
        name = Path(cmd[1]).stem
        with (root / "calls").open("a") as calls:
            calls.write(f"{cmd[0]} {name}\n")
        params = sysfs / "module" / name / "parameters"
        if cmd[0] == "insmod":
            params.mkdir(parents=True)
            (params / "pci_target").write_text("\n")
        else:
            shutil.rmtree(params.parent)
        if name == "nvidia_rs_dma_retention" and event != "str" and cmd[0] == (when or "insmod"):
            os.kill(os.getpid(), getattr(signal, name_of_signal))
        return subprocess.CompletedProcess(cmd, 0, "", "")

    looks = []

    def bindings():
        looks.append(event)
        if when == "bindings" and len(looks) == 2:
            os.kill(os.getpid(), getattr(signal, name_of_signal))
        return {}

    def node_stat(path):
        info = os.lstat(path)
        return mock.Mock(st_dev=info.st_dev, st_ino=info.st_ino, st_mode=stat.S_IFCHR, st_rdev=os.makedev(10, 42))

    with (mock.patch.multiple(runner, R=root, SYS=sysfs, CONTROL_NODE=node, bindings=bindings),
          mock.patch.object(runner.gpu_binding, "HOST_LOCK", root / "lock"),
          mock.patch.object(runner.os, "geteuid", return_value=0), mock.patch.object(runner.os, "fstat", fake_root.fstat),
          mock.patch.object(runner.gpu_binding, "run_bounded", fake_run),
          mock.patch.object(runner.Path, "lstat", node_stat),
          mock.patch.object(runner.os, "mknod", lambda path, *_: path.touch())):
        try:
            status = runner.main()
        except KeyboardInterrupt:
            status = 130
    with open(root / "lock", "a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    if [signal.getsignal(stop) for stop in (signal.SIGTERM, signal.SIGHUP)].count(signal.default_int_handler):
        status = 99
    raise SystemExit(status)


class LiveControlAndSummaryToolsTest(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        lock = mock.patch.object(_load("run_live_control", "tools/run_live_control.py").gpu_binding, "HOST_LOCK", Path(folder.name) / "lock")
        self.host_lock = lock.start()
        root = mock.patch.object(os, "fstat", fake_root.fstat)
        root.start()
        self.addCleanup(root.stop)
        self.addCleanup(lock.stop)

    def test_run_live_control_loads_nothing_while_another_tool_has_the_lock(self):
        runner = _load("run_live_control", "tools/run_live_control.py")
        with (open(self.host_lock, "w") as other, mock.patch.object(runner.os, "geteuid", return_value=0),
              mock.patch.object(runner, "run", return_value=0) as run):
            fcntl.flock(other, fcntl.LOCK_EX)
            with self.assertRaisesRegex(SystemExit, "is already running"):
                runner.main()
            run.assert_not_called()
            fcntl.flock(other, fcntl.LOCK_UN)
            self.assertEqual(runner.main(), 0)
            fcntl.flock(other, fcntl.LOCK_EX | fcntl.LOCK_NB)  # main() gave it back

    def test_live_control_and_runner_import_cleanly_without_side_effects(self):
        live = _load("live_control_test", "tools/live_control_test.py")
        checks = []
        with self.assertRaises(RuntimeError):
            live.check(checks, "forced_fail", False)
        self.assertEqual(checks, [{"check": "forced_fail", "passed": False}])

        runner = _load("run_live_control", "tools/run_live_control.py")
        self.assertTrue(callable(runner.main))
        self.assertTrue(callable(runner.bindings))

    def test_live_control_expected_version_follows_gsp_route(self):
        live = _load("live_control_test", "tools/live_control_test.py")
        for version, abi, route, expected in (
            ("auto", "620", "Y", b"580.178.04"),
            ("auto", "620", "N", b"620.73.04"),
            ("auto", "580", "Y", b"580.178.04"),
            ("auto", "580", "N", b"580.178.04"),
            ("", "620", None, b"580.178.04"),
            ("580.196.07", "620", "N", b"580.196.07"),
        ):
            with self.subTest(version=version, abi=abi, route=route):
                values = {"driver_version": version, "gsp_abi": abi}
                if route is not None:
                    values["ga10x_gsp"] = route
                # A 580.178.04 GSP-RM image is installed, so the host's firmware does not matter.
                with mock.patch.object(live, "_read_optional_text",
                                       side_effect=lambda path, default, values=values: values.get(path.name, default)), \
                        mock.patch.object(live, "_gsp_firmware_installed", return_value=True):
                    self.assertEqual(live.expected_default_versions(), (expected,))

    def test_live_control_firmware_lookup_uses_the_loaders_view(self):
        """GSP-RM images are looked up where request_firmware() reads them: inside init's root, absolute symlinks
        included, and a relative firmware_class.path from init's working directory on 7.3 and later (from its root
        before)."""
        live = _load("live_control_test", "tools/live_control_test.py")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp, "root")
            image = "nvidia/580.196.07/gsp_ga10x.bin"
            (root / "cwd/fw" / image).parent.mkdir(parents=True)
            (root / "cwd/fw" / image).write_bytes(b"x")
            (root / "usr/lib/firmware").mkdir(parents=True)
            # init's /lib is an absolute symlink: it must resolve inside init's root, not this process's
            os.symlink("/usr/lib", root / "lib")

            def installed(release, custom, init_root=root, cwd="/cwd"):
                with mock.patch.object(live, "_INIT_ROOT", str(init_root)), \
                        mock.patch.object(live, "_init_cwd_in_root", return_value=cwd), \
                        mock.patch.object(live.os, "uname", return_value=mock.Mock(release=release)), \
                        mock.patch.object(live, "_firmware_suffixes", return_value=([""], [])), \
                        mock.patch.object(live, "_in_initial_pid_namespace", return_value=True), \
                        mock.patch.object(live, "_firmware_class_path", return_value=custom):
                    return live._gsp_firmware_installed("580.196.07")

            self.assertIs(installed("7.3.1", "fw"), True)
            self.assertIs(installed("7.2.0", "fw"), False)
            self.assertIs(installed("7.3.1", ""), False)
            # init's working directory cannot be placed inside its root: unknown, not absent
            self.assertIsNone(installed("7.3.1", "fw", cwd=None))
            (root / "usr/lib/firmware" / image).parent.mkdir(parents=True)
            (root / "usr/lib/firmware" / image).write_bytes(b"x")
            self.assertIs(installed("7.2.0", ""), True)
            # an image in a standard directory decides even when the relative custom directory cannot be placed
            self.assertIs(installed("7.3.1", "fw", cwd=None), True)
            # init's root cannot be opened: the caller's own view does not decide
            self.assertIsNone(installed("7.3.1", "", init_root=Path(tmp, "missing")))
            # firmware_class.path whose source cannot be told: only the custom directory is unknown
            self.assertIs(installed("7.3.1", None), True)
            # in a nested PID namespace /proc/1 is not the loader's init: unknown
            with mock.patch.object(live, "_in_initial_pid_namespace", return_value=False):
                self.assertIsNone(live._gsp_firmware_installed("580.196.07"))
            # the check itself: /proc/1 and this process are the loader's view only in the initial PID namespace, as
            # its nsfs inode (PROC_PID_INIT_INO) says, whatever NSpid the procfs instance reports; a procfs mounted in
            # a nested namespace shows that namespace's init, whose /proc/1/ns/pid is another inode
            real_stat = os.stat

            def ns_stat(inos):
                def fake(path, *args, **kwargs):
                    for pid, ino in inos.items():
                        if path == f"/proc/{pid}/ns/pid":
                            return mock.Mock(st_ino=ino)
                    return real_stat(path, *args, **kwargs)
                return fake

            initial, nested = live._PROC_PID_INIT_INO, 0xF0000123
            for inos, expected in (
                ({"1": initial, "self": initial}, True),
                ({"1": nested, "self": nested}, False),  # namespace-local procfs, this process inside it
                ({"1": nested, "self": initial}, False),  # namespace-local procfs seen from the initial namespace
                ({"1": initial, "self": nested}, False),
            ):
                with mock.patch.object(live.os, "stat", side_effect=ns_stat(inos)):
                    self.assertIs(live._in_initial_pid_namespace(), expected, inos)
            # a regular file at the parameter's path in init's root is not sysfs: the adapter takes the path as unset
            param = root / "sys/module/firmware_class/parameters/path"
            param.parent.mkdir(parents=True)
            param.write_text("fw\n")
            fd = os.open(root, os.O_PATH | os.O_DIRECTORY)
            try:
                with mock.patch.object(live, "_INIT_ROOT", str(root)):
                    self.assertEqual(live._firmware_class_path(fd), "")
            finally:
                os.close(fd)

    def test_live_control_expected_version_follows_installed_gsp_firmware(self):
        live = _load("live_control_test", "tools/live_control_test.py")
        # (580.178.04 installed, 580.196.07 installed) -> versions driver_version=auto may answer
        # with ga10x_gsp on; None means only images of unknown loader support are present.
        for has_178, has_196, expected in (
            (True, True, (b"580.178.04",)),
            (True, None, (b"580.178.04",)),
            (False, True, (b"580.196.07",)),
            (False, False, (b"580.178.04",)),
            (False, None, (b"580.196.07", b"580.178.04")),
            (None, True, (b"580.196.07", b"580.178.04")),
            (None, False, (b"580.178.04",)),
            (None, None, (b"580.196.07", b"580.178.04")),
        ):
            with self.subTest(has_178=has_178, has_196=has_196):
                values = {"driver_version": "auto", "gsp_abi": "620", "ga10x_gsp": "Y"}
                installed = {"580.178.04": has_178, "580.196.07": has_196}
                with mock.patch.object(live, "_read_optional_text",
                                       side_effect=lambda path, default, values=values: values.get(path.name, default)), \
                        mock.patch.object(live, "_gsp_firmware_installed", side_effect=installed.get):
                    self.assertEqual(live.expected_default_versions(), expected)
        # With the GA10x GSP route off, installed firmware is not consulted.
        values = {"driver_version": "auto", "gsp_abi": "620", "ga10x_gsp": "N"}
        with mock.patch.object(live, "_read_optional_text",
                               side_effect=lambda path, default: values.get(path.name, default)), \
                mock.patch.object(live, "_gsp_firmware_installed", side_effect=AssertionError):
            self.assertEqual(live.expected_default_versions(), (b"620.73.04",))

    def test_live_control_closes_first_fd_when_second_open_fails(self):
        live = _load("live_control_test", "tools/live_control_test.py")
        closed = []
        open_calls = []

        def fake_open(path, flags):
            open_calls.append(path)
            if len(open_calls) == 1:
                return 42
            raise OSError("second open failed")

        with (
            mock.patch.object(live.os, "open", side_effect=fake_open),
            mock.patch.object(live.os, "close", side_effect=lambda fd: closed.append(fd)),
        ):
            with self.assertRaisesRegex(OSError, "second open failed"):
                live.main()
        self.assertEqual(closed, [42])

    def test_run_live_control_emits_failed_report_when_rmmod_raises(self):
        runner = _load("run_live_control", "tools/run_live_control.py")
        for rmmod_exc in (OSError("rmmod missing"), subprocess.TimeoutExpired(["rmmod", "nvidia_rs"], 30)):
            with self.subTest(exc=type(rmmod_exc).__name__), tempfile.TemporaryDirectory() as tmp:
                fake_root = Path(tmp)
                (fake_root / "kernel-open").mkdir()
                for ko in ("nvidia_rs.ko", "nvidia_rs_dma_retention.ko"):
                    (fake_root / "kernel-open" / ko).write_bytes(b"fake-ko")
                (fake_root / "target").mkdir()
                (fake_root / "target" / "compat32-rust-driver").write_bytes(b"fake-bin")

                def fake_run(cmd, *, _rmmod_exc=rmmod_exc, **_kwargs):
                    if cmd[0] == "insmod":
                        return subprocess.CompletedProcess(cmd, 0, "", "")
                    if cmd[0] == "rmmod":
                        raise _rmmod_exc
                    return subprocess.CompletedProcess(cmd, 1, "", "probe failed")

                buf = io.StringIO()
                with (
                    mock.patch.object(runner, "R", fake_root),
                    mock.patch.object(runner.os, "geteuid", return_value=0),
                    mock.patch.object(runner, "bindings", return_value={}),
                    mock.patch.object(runner.gpu_binding, "run_bounded", side_effect=fake_run),
                    mock.patch.object(runner, "SYS", fake_root / "sys"),
                    mock.patch.object(runner, "CONTROL_NODE", fake_root / "target/compat32-rust-driver"),
                    mock.patch.object(runner.Path, "read_text",
                                      side_effect=lambda path, **_: "10:42" if path.name == "dev" else "",
                                      autospec=True),
                    mock.patch.object(runner.Path, "lstat", return_value=mock.Mock(
                        st_mode=stat.S_IFCHR, st_rdev=os.makedev(10, 42))),
                    redirect_stdout(buf),
                ):
                    rc = runner.main()
                self.assertEqual(rc, 1)
                report = json.loads(buf.getvalue())
                self.assertFalse(report["passed"])
                self.assertIn("rmmod failed", report["error"])
                self.assertEqual(report["runs"][-1]["command"], "rmmod")
                self.assertEqual(report["runs"][-1]["exit_code"], -1)
                # nvidia_rs still uses the helper, so nothing tries to unload that.
                self.assertEqual([r["module"] for r in report["runs"] if r["command"] == "rmmod"], ["nvidia_rs"])

    def test_run_live_control_unloads_nothing_under_a_command_that_hangs(self):
        runner = _load("run_live_control", "tools/run_live_control.py")
        core, helper = "nvidia_rs", "nvidia_rs_dma_retention"
        # Ctrl-C works, also when the tests run with it ignored, as from nohup.
        self.addCleanup(signal.signal, signal.SIGINT, signal.signal(signal.SIGINT, signal.default_int_handler))
        loads, probes = ["insmod " + helper, "insmod " + core], ["probe"] * 4
        for hangs, over, want in ((loads[0], False, loads[:1]), (loads[1], False, loads), ("probe", False, [*loads, "probe"]),
                                  (loads[1], "Ctrl-C", loads),  # it waits for the command and then replaces the timeout
                                  ("rmmod " + core, False, [*loads, *probes, "rmmod " + core]),
                                  # SIGKILL ended it, or it ends until the cleanup: that goes on.
                                  (loads[1], True, [*loads, "rmmod " + helper]),
                                  ("probe", True, [*loads, "probe", "rmmod " + core, "rmmod " + helper])):
            with self.subTest(hangs=hangs, over=over), tempfile.TemporaryDirectory() as tmp:
                root, calls = Path(tmp), []
                (root / "kernel-open").mkdir()
                for ko in (core, helper):
                    (root / "kernel-open" / f"{ko}.ko").touch()
                (root / "target").mkdir()
                (root / "target/compat32-rust-driver").touch()
                sysfs, node = root / "sys", root / "nvidia-rsctl"
                node.touch()
                (sysfs / "class/misc/nvidia-rsctl").mkdir(parents=True)
                (sysfs / "class/misc/nvidia-rsctl/dev").write_text("10:42\n")

                def fake_run(cmd, timeout, *, _calls=calls, _hangs=hangs, _over=over, _sysfs=sysfs, **_kwargs):
                    step = f"{cmd[0]} {Path(cmd[1]).stem}" if cmd[0] in ("insmod", "rmmod") else "probe"
                    _calls.append(step)
                    if step == _hangs:
                        error = subprocess.TimeoutExpired(cmd, timeout)
                        error.process = mock.Mock(pid=4343, args=cmd, poll=lambda: -9 if _over is True else None)
                        if _over == "Ctrl-C":
                            signal.raise_signal(signal.SIGINT)
                        raise error
                    if cmd[0] == "insmod":
                        (_sysfs / "module" / Path(cmd[1]).stem / "parameters").mkdir(parents=True)
                        (_sysfs / "module" / Path(cmd[1]).stem / "parameters/pci_target").write_text("\n")
                    elif cmd[0] == "rmmod":
                        shutil.rmtree(_sysfs / "module" / cmd[1])
                    return subprocess.CompletedProcess(cmd, 0, "{}", "")

                with (mock.patch.multiple(runner, R=root, SYS=sysfs, CONTROL_NODE=node, bindings=lambda: {}),
                      mock.patch.object(runner.Path, "lstat", return_value=mock.Mock(
                          st_mode=stat.S_IFCHR, st_rdev=os.makedev(10, 42))),
                      mock.patch.object(runner.os, "geteuid", return_value=0),
                      mock.patch.object(runner.gpu_binding, "run_bounded", side_effect=fake_run),
                      redirect_stdout(io.StringIO()) as output):
                    self.assertEqual(runner.main(), 1)
                report = json.loads(output.getvalue())
                self.assertEqual(calls, want)
                self.assertFalse(report["passed"])
                self.assertIn("KeyboardInterrupt" if over == "Ctrl-C" else "timed out after 30 seconds", report["error"])
                self.assertEqual("process 4343" in report["error"] and "still there after SIGKILL" in report["error"],
                                 over is not True)

    def test_run_live_control_loads_the_helper_first_and_leaves_one_that_was_there(self):
        runner = _load("run_live_control", "tools/run_live_control.py")
        core, helper = "nvidia_rs", "nvidia_rs_dma_retention"
        self.addCleanup(signal.signal, signal.SIGINT, signal.signal(signal.SIGINT, signal.default_int_handler))
        for there, refused, want, *more in (  # nothing else fails here, so only a refusal can fail the run
                (False, "", ["insmod " + helper, "insmod " + core, "rmmod " + core, "rmmod " + helper]),
                (True, "", ["insmod " + core, "rmmod " + core]),
                (False, "insmod " + helper, ["insmod " + helper]),
                (False, "insmod " + core, ["insmod " + helper, "insmod " + core, "rmmod " + helper]),
                (False, "rmmod " + core, ["insmod " + helper, "insmod " + core, "rmmod " + core]),
                (False, "rmmod " + helper, ["insmod " + helper, "insmod " + core, "rmmod " + core, "rmmod " + helper]),
                # Ctrl-C right after the kernel took the helper: it is known to be loaded and goes again.
                (False, "", ["insmod " + helper, "insmod " + core, "rmmod " + core, "rmmod " + helper], "KeyboardInterrupt"),
                # nvidia_rs leaves a claim behind in a helper that this run does not unload.
                (True, "", ["insmod " + core, "rmmod " + core], f"the state of {helper} is retained after the run")):
            error = more[0] if more else None
            with self.subTest(there=there, refused=refused, error=error), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                (root / "kernel-open").mkdir()
                for ko in (core, helper):
                    (root / "kernel-open" / f"{ko}.ko").write_bytes(ko.encode())
                (root / "target").mkdir()
                (root / "target/compat32-rust-driver").touch()
                sysfs, node = root / "sys", root / "nvidia-rsctl"
                node.touch()
                (sysfs / "class/misc/nvidia-rsctl").mkdir(parents=True)
                (sysfs / "class/misc/nvidia-rsctl/dev").write_text("10:42\n")
                (sysfs / "module").mkdir()
                if there:
                    (sysfs / "module" / helper / "holders").mkdir(parents=True)
                    (sysfs / "module" / helper / "refcnt").write_text("0\n")
                calls = []

                def fake_run(cmd, *, _calls=calls, _refused=refused, _sysfs=sysfs, _error=error, **_kwargs):
                    if cmd[0] not in ("insmod", "rmmod"):
                        return subprocess.CompletedProcess(cmd, 0, "{}", "")  # a probe that passes
                    _calls.append(f"{cmd[0]} {Path(cmd[1]).stem}")
                    if _calls[-1] == _refused:
                        return subprocess.CompletedProcess(cmd, 1, "", "refused")
                    params = _sysfs / "module" / Path(cmd[1]).stem / "parameters"
                    if cmd[0] == "insmod":
                        params.mkdir(parents=True)
                        (params / "pci_target").write_text("\n")
                        if _error == "KeyboardInterrupt" and len(_calls) == 1:
                            signal.raise_signal(signal.SIGINT)
                    else:
                        shutil.rmtree(params.parent)
                        if _error and "retained" in _error:
                            (_sysfs / "module" / helper / "refcnt").write_text("1\n")
                    return subprocess.CompletedProcess(cmd, 0, "", "")

                with (
                    mock.patch.object(runner, "R", root),
                    mock.patch.object(runner, "SYS", sysfs),
                    mock.patch.object(runner, "CONTROL_NODE", node),
                    mock.patch.object(runner.Path, "lstat", return_value=mock.Mock(
                        st_mode=stat.S_IFCHR, st_rdev=os.makedev(10, 42))),
                    mock.patch.object(runner.os, "geteuid", return_value=0),
                    mock.patch.object(runner, "bindings", return_value={}),
                    mock.patch.object(runner.gpu_binding, "run_bounded", side_effect=fake_run),
                    redirect_stdout(io.StringIO()) as output,
                ):
                    status = runner.main()
                report = json.loads(output.getvalue())
                failed = bool(refused or error)
                self.assertEqual((status, report["passed"]), (int(failed), not failed), report)
                if error:
                    self.assertEqual(report["error"], error)
                self.assertEqual(calls, want)
                self.assertEqual(report["helper_already_loaded"], there)
                self.assertEqual(report["helper_file_sha256"], hashlib.sha256(helper.encode()).hexdigest())
                self.assertEqual([r["exit_code"] for r in report["runs"] if r["command"] in ("insmod", "rmmod")],
                                 [int(c == refused) for c in want])

    def test_run_live_control_cleans_up_whatever_ends_it(self):
        helper = "nvidia_rs_dma_retention"
        for event, prefix, status, error in (("SIGTERM", "", 1, "KeyboardInterrupt"), ("SIGHUP", "", 1, "KeyboardInterrupt"),
                                             ("SIGHUP", "trap '' HUP; ", 0, None), ("str", "", 130, "the run broke off"),
                                             ("rmmod SIGTERM", "", 130, "interrupted by SIGTERM during the cleanup"),
                                             ("rmmod SIGHUP", "trap '' HUP; ", 0, None),
                                             ("bindings SIGTERM", "", 130, "interrupted by SIGTERM during the cleanup"),
                                             ("bindings SIGHUP", "trap '' HUP; ", 0, None)):
            with self.subTest(event=event, prefix=prefix), tempfile.TemporaryDirectory() as tmp:
                code = ("import sys; sys.path.insert(0, sys.argv[1]); import test_live_control_and_summary_tools as t; "
                        "t.drive_live_control(*sys.argv[2:])")
                proc = subprocess.run(["sh", "-c", prefix + 'exec "$@"', "sh", sys.executable, "-c", code,
                                       str(Path(__file__).parent), tmp, event],
                                      capture_output=True, text=True, check=False, timeout=60,
                                      preexec_fn=stop_signals.by_default)
                self.assertEqual(proc.returncode, status, proc.stdout + proc.stderr)
                report = json.loads(proc.stdout)
                self.assertEqual((report["passed"], report["error"]), (error is None, error))
                self.assertEqual((Path(tmp) / "calls").read_text().splitlines(),
                                 [f"insmod {helper}", "insmod nvidia_rs", "rmmod nvidia_rs", f"rmmod {helper}"])
                self.assertFalse((Path(tmp) / "nvidia-rsctl").exists())

    def test_run_live_control_refuses_a_claim_before_loading_any(self):
        runner = _load("run_live_control", "tools/run_live_control.py")
        for count, state in (("1", "retained"), ("?", "unknown")):
            with self.subTest(state=state), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                (root / "kernel-open").mkdir()
                for ko in ("nvidia_rs.ko", "nvidia_rs_dma_retention.ko"):
                    (root / "kernel-open" / ko).touch()
                (root / "sys/module/nvidia_rs_dma_retention/holders").mkdir(parents=True)
                (root / "sys/module/nvidia_rs_dma_retention/refcnt").write_text(f"{count}\n")
                with (mock.patch.object(runner, "R", root), mock.patch.object(runner, "SYS", root / "sys"),
                      mock.patch.object(runner.os, "geteuid", return_value=0),
                      mock.patch.object(runner.gpu_binding, "run_bounded", side_effect=AssertionError("nothing may run")),
                      self.assertRaisesRegex(SystemExit, f"nvidia_rs_dma_retention is {state}")):
                    runner.main()

    def test_run_live_control_refuses_a_missing_module_before_loading_any(self):
        runner = _load("run_live_control", "tools/run_live_control.py")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "kernel-open").mkdir()
            (root / "kernel-open/nvidia_rs.ko").touch()
            with (mock.patch.object(runner, "R", root), mock.patch.object(runner.os, "geteuid", return_value=0),
                  mock.patch.object(runner.gpu_binding, "run_bounded", side_effect=AssertionError("nothing may run")),
                  self.assertRaisesRegex(SystemExit, "nvidia_rs_dma_retention.ko")):
                runner.main()

    def test_run_live_control_cleans_up_only_its_temporary_node(self):
        runner = _load("run_live_control", "tools/run_live_control.py")
        for case in ("missing", "existing", "replaced", "wrong"):
            with self.subTest(case=case), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                node = root / "nvidia-rsctl"
                existing = case in ("existing", "wrong")
                if existing:
                    node.touch()
                sysfs = root / "sys"
                dev = sysfs / "class/misc/nvidia-rsctl/dev"
                dev.parent.mkdir(parents=True)
                dev.write_text("10:42\n")
                params = sysfs / "module/nvidia_rs/parameters"
                (root / "kernel-open").mkdir()
                for ko in ("nvidia_rs.ko", "nvidia_rs_dma_retention.ko"):
                    (root / "kernel-open" / ko).write_bytes(b"fake-ko")
                (root / "target").mkdir()
                (root / "target/compat32-rust-driver").touch()

                def fake_run(cmd, *, _node=node, _existing=existing, _case=case, _params=params, **_kwargs):
                    if cmd[0] == "rmmod":
                        self.assertEqual(_node.exists(), _existing or _case == "replaced")
                        return subprocess.CompletedProcess(cmd, 0, "", "")
                    if cmd[0] == "insmod":
                        if Path(cmd[1]).name == "nvidia_rs.ko":
                            _params.mkdir(parents=True)
                            (_params / "pci_target").write_text("\n")
                        return subprocess.CompletedProcess(cmd, 0, "", "")
                    self.assertNotEqual(_case, "wrong")
                    self.assertTrue(_node.exists())
                    if _case == "replaced":
                        _node.unlink()
                        _node.write_bytes(b"udev")
                    return subprocess.CompletedProcess(cmd, 1, "", "probe failed")

                def node_stat(path, *, _case=case):
                    info = os.lstat(path)
                    return mock.Mock(st_dev=info.st_dev, st_ino=info.st_ino, st_mode=stat.S_IFCHR,
                                     st_rdev=os.makedev(10, 43 if _case == "wrong" else 42))

                with (
                    mock.patch.object(runner, "R", root),
                    mock.patch.object(runner, "SYS", sysfs),
                    mock.patch.object(runner, "CONTROL_NODE", node),
                    mock.patch.object(runner.os, "geteuid", return_value=0),
                    mock.patch.object(runner, "bindings", return_value={}),
                    mock.patch.object(runner.gpu_binding, "run_bounded", side_effect=fake_run),
                    mock.patch.object(runner.Path, "lstat", autospec=True, side_effect=node_stat),
                    mock.patch.object(runner.os, "mknod", side_effect=lambda path, *_: path.touch()) as mknod,
                    redirect_stdout(io.StringIO()) as output,
                ):
                    self.assertEqual(runner.main(), 1)
                report = json.loads(output.getvalue())
                self.assertEqual(report.get("staged_node", False), not existing, report)
                if case == "wrong":
                    self.assertIn("does not match", report["error"])
                else:
                    self.assertEqual(report["runs"][2]["stderr"], "probe failed")
                self.assertEqual(report["runs"][-1]["command"], "rmmod")
                self.assertEqual(node.exists(), existing or case == "replaced")
                if case == "replaced":
                    self.assertEqual(node.read_bytes(), b"udev")
                if existing:
                    mknod.assert_not_called()
                else:
                    mknod.assert_called_once_with(mock.ANY, stat.S_IFCHR | 0o600, os.makedev(10, 42))
                    self.assertFalse(mknod.call_args.args[0].parent.exists())

    def test_summarize_dispatch_skips_malformed_kallsyms_and_creates_parent(self):
        mod = _load("summarize_original_dispatch", "tools/summarize_original_dispatch.py")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            syms = root / "kallsyms"
            syms.write_text("not_hex t bogus\n00000010 t _nv000001rm\n", encoding="utf-8")
            sites = root / "sites.json"
            sites.write_text(json.dumps({"sites": [{"runtime_ip": "0x1", "stage": "Load"}]}), encoding="utf-8")
            regs = root / "regs.txt"
            regs.write_text("fixture 1/2 1.000000001: mem:0x1:x: 1 ABI:2 AX:0x10 DI:0x2 SI:0x8 DX:0x0\n", encoding="utf-8")
            out = root / "nested" / "dir" / "out.json"
            rc = mod.main([str(regs), "--kallsyms", str(syms), "--sites", str(sites), "--output", str(out)])
            self.assertEqual(rc, 0)
            data = json.loads(out.read_text(encoding="utf-8"))
            self.assertEqual(data["samples"], 1)
            self.assertEqual(data["events"][0]["callback"]["name"], "_nv000001rm")

            bad_sites = root / "bad_sites.json"
            bad_sites.write_text(json.dumps({"sites": [{"runtime_ip": "0x1"}]}), encoding="utf-8")
            with self.assertRaisesRegex(SystemExit, "invalid sites file"):
                mod.main([str(regs), "--kallsyms", str(syms), "--sites", str(bad_sites), "--output", str(out)])

    def test_run_live_control_bindings_fails_closed_when_sysfs_missing(self):
        runner = _load("run_live_control", "tools/run_live_control.py")
        with mock.patch.object(runner.Path, "is_dir", return_value=False):
            with self.assertRaisesRegex(RuntimeError, "PCI device inventory unavailable"):
                runner.bindings()

    def test_perf_reports_normalize_microseconds_and_nanoseconds(self):
        dispatch = _load("summarize_original_dispatch", "tools/summarize_original_dispatch.py")
        live = _load("summarize_original_live_init", "tools/summarize_original_live_init.py")
        times = ("12.345678", "12.345678901")
        expected = [12_345_678_000, 12_345_678_901]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            syms, sites, regs, out = (root / name for name in ("syms", "sites", "regs", "out"))
            syms.write_text("00000010 t _nv000001rm\n")
            sites.write_text(json.dumps({"sites": [{"runtime_ip": "0x1", "stage": "Load"}]}))
            regs.write_text("".join(
                f"fixture 1/2 {t}: mem:0x1:x: 1 ABI:2 AX:0x10 DI:0x2 SI:0x8 DX:0x0\n"
                for t in times
            ))
            dispatch.main([str(regs), "--kallsyms", str(syms), "--sites", str(sites), "--output", str(out)])
            (root / "rea-evidence-bundle.json").write_text(json.dumps({"records": [{
                "operation": "frida_session_status",
                "normalized_result": {"messages": [], "messages_truncated": False},
            }]}))
            (root / "overflow-aware-init-calls.txt").write_text("".join(
                f"fixture {t}: call 10 _nv000001rm+0x1 ([kernel]) => 20 callee+0x0\n"
                for t in times
            ))
            live.main([str(root)])
            for path, field in ((out, "perf_time_ns"),
                                (root / "live-initialization-timeline.json", "time_perf_ns")):
                with self.subTest(field=field):
                    self.assertEqual([e[field] for e in json.loads(path.read_text())["events"]], expected)

    def test_summarize_live_init_reports_missing_frida_record_cleanly(self):
        mod = _load("summarize_original_live_init", "tools/summarize_original_live_init.py")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "rea-evidence-bundle.json").write_text(json.dumps({"records": []}), encoding="utf-8")
            (root / "overflow-aware-init-calls.txt").write_text("", encoding="utf-8")
            with self.assertRaisesRegex(SystemExit, "no frida_session_status record"):
                mod.main([str(root)])

    def test_summarize_live_init_rejects_missing_or_non_bool_messages_truncated(self):
        mod = _load("summarize_original_live_init", "tools/summarize_original_live_init.py")
        for bad_norm in (
            {"messages": []},
            {"messages": [], "messages_truncated": "false"},
            {"messages": [], "messages_truncated": None},
        ):
            with self.subTest(bad_norm=bad_norm), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                bundle = {"records": [{"operation": "frida_session_status", "normalized_result": bad_norm}]}
                (root / "rea-evidence-bundle.json").write_text(json.dumps(bundle), encoding="utf-8")
                (root / "overflow-aware-init-calls.txt").write_text("", encoding="utf-8")
                with self.assertRaisesRegex(SystemExit, "missing boolean messages_truncated"):
                    mod.main([str(root)])

    def test_reconcile_fifo_bootstrap_is_importable_and_honors_env(self):
        mod = _load("reconcile_fifo", "tools/reconcile_native_fifo_live_bootstrap.py")
        with tempfile.TemporaryDirectory() as tmp:
            fake_obj = Path(tmp) / "nv-kernel.o_binary"
            fake_obj.write_bytes(b"")
            with mock.patch.dict(os.environ, {
                "NV_RS_ANALYSIS_ROOT": tmp,
                "NV_RS_RM_OBJECT": str(fake_obj),
            }):
                self.assertEqual(mod._resolve_analysis_root(), Path(tmp))
                self.assertEqual(mod._resolve_rm_object(Path(tmp)), fake_obj)


if __name__ == "__main__":
    unittest.main()
