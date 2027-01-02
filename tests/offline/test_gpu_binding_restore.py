#!/usr/bin/env python3
"""Offline checks for releasing an idle GPU and restoring one without unloading a peer."""

import contextlib
import fcntl
import functools
import io
import json
import os
from pathlib import Path
import select
import shlex
import signal
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools"))
sys.path.insert(0, str(ROOT / "tools/vm"))

import dma_retention
import gpu_binding
import probe_fb_stats
import run_vfio_guest

if __package__:
    from . import fake_root, processes
else:
    import fake_root
    import processes


TOKEN, OTHER = "00112233-4455-6677-8899-aabbccddeeff", "ffeeddcc-bbaa-4988-8766-554433221100"
OWN_MARK = f"{TOKEN}\n"
RUN = "01234567-89ab-cdef-0123-456789abcdef"  # the token in HOST_LOCK, while another tool or the run of this one has it


class RestoreTargetTests(unittest.TestCase):
    target = "0000:01:00.0"
    peer = "0000:02:00.0"
    extra = "0000:04:00.0"

    def run_restore(self, target_driver, peer_driver, peer_class="0x030200", module_loaded=True,
                    dma_pinned=False, pin_survives_unbind=False, bdfs=None, extra=None, fail=(),
                    rmmod_timeout=False, dirty=None, action="restore", options=(), lock_busy=0, taken_by=None,
                    in_rmmod=None, helper=None, core_arrives=False, override=None, stock_arrives=False, mark="", unhealthy=None,
                    rows=({"memory_used_mib": 0},), bind_error=None, at_health=None):
        """dma_pinned: rmmod fails while a GPU is still bound to nvidia_rs, as when the driver
        has enabled DMA ("DMA ownership pins nvidia_rs; unbind this GPU before unloading").
        pin_survives_unbind: rmmod fails even after the unbind (retained DMA keeps the pin).
        bdfs: the GPUs named on the command line (default: only the target).
        fail: (driver, "bind" or "unbind", GPU) writes that raise OSError.
        rmmod_timeout: rmmod does not return in time and the module stays loaded.
        dirty: the GPU that a run of dual_gpu_parity.py in this boot has marked, `mark` what is in that file.
        unhealthy: why nothing may touch a GPU now, or a list with that for each look, whose last one stays.
        at_health: called at each of these looks. rows: the same for what smi_row() returns or raises. bind_error: what `fail` raises instead of ENODEV.
        lock_busy: seconds until another tool gives the lock of the host back. self.waited are the seconds that
        main() slept, self.lock_free tells if the lock is free afterwards, self.stderr is what main() said there.
        taken_by: the driver that the other tool binds to the target before it gives the lock back.
        in_rmmod: called with the directory of the marks and the arguments of run_bounded().
        helper: reference count of nvidia_rs_dma_retention when only nvidia_rs, if loaded, uses it. core_arrives:
        another tool loads nvidia_rs between two reads of that module.
        override: the driver_override of the target, afterwards in self.override. stock_arrives: somebody binds the target
        to nvidia between the first and the second look at the bindings. self.smi counts the calls of smi_row()."""
        bdfs = bdfs or [self.target]
        self.unbinds = 0
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            devices = root / "devices"
            stock = root / "drivers/nvidia"
            replacement = root / "drivers/nvidia_rs"
            module = root / "module/nvidia_rs"
            for path in (devices, stock, replacement):
                path.mkdir(parents=True)
            if dirty:
                (root / f"nv-rs-dirty-{dirty}").write_bytes(mark.encode())
            if module_loaded:
                module.mkdir(parents=True)
            retention = root / "module" / dma_retention.NAME
            if helper is not None:
                (retention / "holders").mkdir(parents=True)
                (retention / "refcnt").write_text(f"{helper}\n")
                if module_loaded:
                    (retention / "holders/nvidia_rs").touch()
            real_read = Path.read_text

            def read(path, *args, **kwargs):
                text = real_read(path, *args, **kwargs)
                if core_arrives and path == retention / "refcnt" and not (retention / "holders/nvidia_rs").exists():
                    (retention / "holders/nvidia_rs").touch()
                    path.write_text(f"{int(text) + 1}\n")
                return text

            drivers = {"nvidia": stock, "nvidia_rs": replacement, "vfio-pci": root / "drivers/vfio-pci"}

            def add_gpu(bdf, name, device_class="0x030200"):
                driver = drivers.get(name)
                device = devices / bdf
                device.mkdir()
                (device / "vendor").write_text("0x10de\n")
                (device / "class").write_text(device_class + "\n")
                if driver is not None:
                    driver.mkdir(parents=True, exist_ok=True)
                    (device / "driver").symlink_to(driver)
                    (driver / bdf).symlink_to(device)

            if target_driver != "missing":
                add_gpu(self.target, target_driver)
            override_file = devices / self.target / "driver_override"
            if override is not None:
                override_file.write_text(override + "\n")
            looks, functions = [], gpu_binding.functions

            def look():
                looks.append(True)
                if stock_arrives and len(looks) == 2:
                    (devices / self.target / "driver").symlink_to(stock)
                return functions()
            if peer_driver is not None:
                add_gpu(self.peer, peer_driver, peer_class)

            if extra is not None:
                add_gpu(self.extra, extra)

            def bind(path, bdf):
                if path == override_file:
                    path.write_text(bdf)
                    return
                self.assertIn(bdf, bdfs)
                if (path.parent.name, path.name, bdf) in fail:
                    raise bind_error or OSError(19, "No such device")
                if path == replacement / "unbind":
                    self.unbinds += 1
                    (devices / bdf / "driver").unlink()
                    (replacement / bdf).unlink()
                    return
                self.assertEqual(path, stock / "bind")
                (devices / bdf / "driver").symlink_to(stock)

            def unload(cmd, **_kwargs):
                self.assertEqual(cmd, ["rmmod", "nvidia_rs"])
                if in_rmmod:
                    in_rmmod(root, _kwargs)
                if rmmod_timeout:
                    raise subprocess.TimeoutExpired(cmd, 120)
                if pin_survives_unbind or (dma_pinned and any(replacement.iterdir())):
                    return subprocess.CompletedProcess(
                        cmd, 1, "", "rmmod: ERROR: Module nvidia_rs is in use")
                for entry in replacement.iterdir():
                    (devices / entry.name / "driver").unlink()
                    entry.unlink()
                module.rmdir()  # a successful rmmod removes /sys/module/nvidia_rs
                if helper is not None:
                    (retention / "holders/nvidia_rs").unlink()
                    (retention / "refcnt").write_text(f"{helper - 1}\n")
                return subprocess.CompletedProcess(cmd, 0, "", "")

            other_tool = open(root / "lock", "a")
            self.addCleanup(other_tool.close)
            print(RUN, end="", file=other_tool, flush=True)
            if lock_busy or RUN in options:
                fcntl.flock(other_tool, fcntl.LOCK_EX)
            self.waited = 0

            def sleep(seconds):
                self.waited += seconds
                if self.waited == lock_busy and taken_by:
                    if target_driver:
                        (drivers[target_driver] / self.target).unlink()
                        (devices / self.target / "driver").unlink()
                    (devices / self.target / "driver").symlink_to(drivers[taken_by])
                    (drivers[taken_by] / self.target).symlink_to(devices / self.target)
                if self.waited >= lock_busy:
                    fcntl.flock(other_tool, fcntl.LOCK_UN)

            def each(answers):
                answers = list(answers)

                def answer(*_args, **_kwargs):
                    value = answers.pop(0) if len(answers) > 1 else answers[0]
                    if isinstance(value, Exception):
                        raise value
                    return value
                return answer

            reasons = each(unhealthy if isinstance(unhealthy, list) else [unhealthy])
            with (mock.patch.multiple(gpu_binding, DEVICES=devices, ORIGINAL=stock, HOST_LOCK=root / "lock",
                                      REPLACEMENT=module, RUN_DIR=root, OLD_MARK_DIR=root,
                                      time=SimpleNamespace(sleep=sleep, monotonic=lambda: self.waited)),
                  mock.patch.object(gpu_binding.os, "geteuid", return_value=0), mock.patch.object(gpu_binding.os, "fstat", fake_root.fstat),
                  mock.patch.object(Path, "read_text", read),
                  mock.patch.object(gpu_binding, "kernel_health", lambda: (0, reasons(at_health and at_health()))),
                  mock.patch.object(gpu_binding, "smi_row", side_effect=each(rows)) as smi_row,
                  mock.patch.object(gpu_binding, "functions", look),
                  mock.patch.object(gpu_binding, "run_bounded", side_effect=unload) as rmmod,
                  mock.patch.object(gpu_binding.subprocess, "run", side_effect=AssertionError("waits without a limit")),
                  mock.patch.object(gpu_binding, "write", side_effect=bind) as write,
                  contextlib.redirect_stderr(io.StringIO()) as err,
                  contextlib.redirect_stdout(io.StringIO()) as out):
                try:
                    code = gpu_binding.main([action, *bdfs, *options])
                finally:
                    self.lock_free, self.stderr = processes.is_unlocked(root / "lock"), err.getvalue()
            self.smi, self.override = smi_row.call_count, override_file.read_text().removesuffix("\n") if override is not None else None
            marked = root / f"nv-rs-dirty-{self.target}"
            self.writes, self.marked = write.call_count, marked.read_bytes() if marked.exists() else None
            binds = sum(1 for call in write.call_args_list if call.args[0] == stock / "bind")
            return code, json.loads(out.getvalue()), rmmod.call_count, binds

    def test_restoring_stock_or_unbound_target_keeps_other_gpu_bound(self):
        for driver, writes in (("nvidia", 0), (None, 1)):
            with self.subTest(driver=driver):
                result, report, unloads, binds = self.run_restore(driver, "nvidia_rs")
                self.assertEqual(result, 0)
                self.assertEqual(unloads, 0)
                self.assertEqual(binds, writes)
                self.assertEqual(report["bindings_final"][self.peer], "nvidia_rs")

    def test_refuses_global_unload_when_the_target_and_peer_both_use_nvdriver(self):
        result, report, unloads, binds = self.run_restore("nvidia_rs", "nvidia_rs")
        self.assertEqual(result, 1)
        self.assertIn(self.peer, report["error"])
        self.assertEqual((unloads, binds), (0, 0))

    def test_driver_bindings_include_peers_outside_display_inventory(self):
        result, report, unloads, binds = self.run_restore("nvidia_rs", "nvidia_rs", "0x120000")
        self.assertEqual(result, 1)
        self.assertNotIn(self.peer, report["bindings_final"])
        self.assertIn(self.peer, report["error"])
        self.assertEqual((unloads, binds), (0, 0))

    def test_rejects_missing_or_foreign_target_before_unloading(self):
        for driver in ("missing", "vfio-pci"):
            with self.subTest(driver=driver):
                result, _, unloads, binds = self.run_restore(driver, "nvidia_rs")
                self.assertEqual(result, 1)
                self.assertEqual((unloads, binds), (0, 0))

    def test_unbound_target_can_restore_without_nvdriver_loaded(self):
        result, report, unloads, binds = self.run_restore(None, "nvidia", module_loaded=False)
        self.assertEqual(result, 0)
        self.assertEqual((unloads, binds), (0, 1))
        self.assertEqual(report["bindings_final"][self.target], "nvidia")

    def test_restoring_the_only_nvdriver_gpu_still_unloads_and_rebinds(self):
        result, report, unloads, binds = self.run_restore("nvidia_rs", "nvidia")
        self.assertEqual(result, 0)
        self.assertEqual((unloads, binds), (1, 1))
        self.assertEqual(report["bindings_final"][self.target], "nvidia")

    def test_unbinds_a_dma_pinned_target_before_unloading(self):
        # [O] RTX 5060 (GB206) after CUDA work: `rmmod nvidia_rs` alone failed with "in use";
        # unbinding the GPU from nvidia_rs first let rmmod and the stock rebind succeed.
        result, report, unloads, binds = self.run_restore("nvidia_rs", None, dma_pinned=True)
        self.assertEqual(result, 0)
        self.assertEqual((self.unbinds, unloads, binds), (1, 1, 1))
        self.assertEqual(report["bindings_final"][self.target], "nvidia")

    def test_failed_unload_after_unbind_reports_the_gpu_as_unbound(self):
        # The unbind worked but the module is still pinned: the GPU is no longer with nvidia_rs.
        result, report, unloads, binds = self.run_restore("nvidia_rs", None, pin_survives_unbind=True)
        self.assertEqual(result, 1)
        self.assertEqual((self.unbinds, unloads, binds), (1, 1, 0))
        self.assertIsNone(report["bindings_final"][self.target])
        self.assertNotIn("stays with it", report["error"])
        self.assertIn("unbound", report["error"])

    def test_group_restore_unbinds_all_unloads_once_and_rebinds_each(self):
        # [O] two Tesla M10 dies under one nvidia_rs after CUDA work: restoring either alone is
        # refused because the other is still bound, so neither could be handed back.
        both = [self.target, self.peer]
        for order in (both, both[::-1]):
            with self.subTest(order=order):
                result, report, unloads, binds = self.run_restore(
                    "nvidia_rs", "nvidia_rs", dma_pinned=True, bdfs=order)
                self.assertEqual(result, 0, report["error"])
                self.assertEqual((self.unbinds, unloads, binds), (2, 1, 2))
                self.assertEqual(report["bindings_final"], {bdf: "nvidia" for bdf in both})

    def test_group_restore_accepts_gpus_already_released_or_restored(self):
        both = [self.target, self.peer]
        for peer_driver, unbinds, binds_expected in (("unbound", 1, 2), ("nvidia", 1, 1)):
            with self.subTest(peer_driver=peer_driver):
                result, report, unloads, binds = self.run_restore("nvidia_rs", peer_driver, bdfs=both)
                self.assertEqual(result, 0, report["error"])
                self.assertEqual((self.unbinds, unloads, binds), (unbinds, 1, binds_expected))

    def test_group_restore_refuses_an_absent_gpu_before_changes(self):
        third = "0000:03:00.0"
        result, report, unloads, binds = self.run_restore(
            "nvidia_rs", "nvidia_rs", bdfs=[self.target, third])
        self.assertEqual(result, 1)
        self.assertEqual((self.unbinds, unloads, binds), (0, 0, 0))

    def test_group_restore_refuses_a_peer_that_was_not_named(self):
        result, report, unloads, binds = self.run_restore(
            "nvidia_rs", "nvidia_rs", extra="nvidia_rs", bdfs=[self.target, self.peer])
        self.assertEqual(result, 1)
        self.assertIn(self.extra, report["error"])
        self.assertEqual((self.unbinds, unloads, binds), (0, 0, 0))

    def test_group_restore_continues_and_reports_after_a_failed_bind(self):
        both = [self.target, self.peer]
        for bad, good in (both, both[::-1]):
            with self.subTest(bad=bad):
                result, report, unloads, _ = self.run_restore(
                    "nvidia_rs", "nvidia_rs", bdfs=both, fail={("nvidia", "bind", bad)})
                self.assertEqual((result, unloads), (1, 1))
                self.assertIn(bad, report["error"])
                self.assertIn("No such device", report["restored_each"][bad]["error"])
                self.assertEqual(report["bindings_final"], {bad: None, good: "nvidia"})

    def test_group_restore_binds_nothing_while_a_member_stays_on_nvidia_rs(self):
        both = [self.target, self.peer]
        result, report, unloads, binds = self.run_restore(
            "nvidia_rs", "nvidia_rs", bdfs=both, fail={("nvidia_rs", "unbind", self.peer)})
        self.assertEqual((result, unloads, binds), (1, 0, 0))
        self.assertEqual(report["group_unbound"], [self.target])
        self.assertIn("still loaded", report["error"])
        self.assertEqual(report["bindings_final"], {self.target: None, self.peer: "nvidia_rs"})

    def test_group_restore_tries_a_failed_unload_once_and_binds_nothing(self):
        both = [self.target, self.peer]
        result, report, unloads, binds = self.run_restore(
            "nvidia_rs", "nvidia_rs", bdfs=both, pin_survives_unbind=True)
        self.assertEqual((result, unloads, binds), (1, 1, 0))
        self.assertIn("still loaded", report["error"])
        self.assertEqual(report["bindings_final"], {bdf: None for bdf in both})

    def test_group_restore_reports_an_unload_timeout_and_binds_nothing(self):
        both = [self.target, self.peer]
        result, report, unloads, binds = self.run_restore(
            "nvidia_rs", "nvidia_rs", bdfs=both, rmmod_timeout=True)
        self.assertEqual((result, unloads, binds), (1, 1, 0))
        self.assertIn("timed out", report["restored_each"][self.peer]["error"])
        self.assertEqual(report["restored_each"][self.peer]["restore_steps"], ["unbound from nvidia_rs"])
        self.assertIn("still loaded", report["error"])

    def test_single_restore_reports_its_steps_after_an_unload_timeout(self):
        result, report, unloads, binds = self.run_restore("nvidia_rs", None, rmmod_timeout=True)
        self.assertEqual((result, unloads, binds), (1, 1, 0))
        self.assertIn("timed out", report["error"])
        self.assertEqual(report["restore_steps"], ["unbound from nvidia_rs"])

    def test_single_restore_reports_its_steps_after_a_failed_bind(self):
        result, report, unloads, binds = self.run_restore(
            "nvidia_rs", None, fail={("nvidia", "bind", self.target)})
        self.assertEqual((result, unloads), (1, 1))
        self.assertIn("No such device", report["error"])
        self.assertEqual(report["restore_steps"][0], "unbound from nvidia_rs")
        self.assertEqual(report["bindings_final"][self.target], None)

    def test_refuses_a_gpu_that_a_parity_run_left_dirty(self):
        for action, driver, bdfs in (("restore", "nvidia_rs", None), ("restore", None, None), ("cycle", "nvidia", None),
                                     ("restore", "nvidia_rs", [self.peer, self.target])):
            with self.subTest(action=action, driver=driver, bdfs=bdfs):
                code, report, unloads, binds = self.run_restore(driver, "nvidia_rs", bdfs=bdfs, dirty=self.target,
                                                                action=action)
                self.assertEqual((code, unloads, binds, self.unbinds), (1, 0, 0, 0))
                self.assertIn(f"{self.target} had an unclean GR unload in this boot (", report["error"])
                self.assertEqual(report["bindings_final"][self.target], driver)
        # The mark of another GPU does not count.
        self.assertEqual(self.run_restore(None, "nvidia_rs", dirty=self.peer)[0], 0)

    def test_refuses_while_another_tool_holds_the_lock(self):
        for action in ("release", "cycle"):
            with self.subTest(action=action):
                code, report, unloads, binds = self.run_restore("nvidia", None, action=action, lock_busy=1)
                self.assertEqual((code, unloads, binds, self.unbinds, self.waited), (1, 0, 0, 0, 0))
                self.assertIn("is already running", report["error"])
                self.assertEqual(report["bindings_final"][self.target], "nvidia")
        # dual_gpu_parity.py restores the GPU while it holds the lock itself.
        self.assertEqual(self.run_restore("nvidia_rs", None, lock_busy=1, options=["--lock-held", RUN])[0], 0)
        self.assertEqual(self.waited, 0)
        for busy in (0, 1):  # that run is over, and another one has the lock now or nobody
            with self.subTest(busy=busy):
                code, report, unloads, binds = self.run_restore("nvidia_rs", None, lock_busy=busy, options=["--lock-held", OTHER])
                self.assertEqual((code, unloads, binds, self.unbinds), (1, 0, 0, 0))
                self.assertIn("does not have", report["error"])
        for options in (["--lock-held"], ["--lock-held", ""], ["--lock-held", "x"]):
            with self.subTest(options=options), contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as wrong:
                gpu_binding.main(["release", self.target, *options])
            self.assertEqual(wrong.exception.code, 2)

    def test_restore_waits_for_the_lock_and_gives_up_after_ten_minutes(self):
        for bdfs in ([self.target], [self.peer, self.target]):
            with self.subTest(bdfs=bdfs):
                code, _, unloads, binds = self.run_restore("nvidia_rs", "nvidia_rs" if len(bdfs) > 1 else None,
                                                           bdfs=bdfs, lock_busy=599)
                self.assertEqual((code, unloads, binds, self.waited), (0, 1, len(bdfs), 599))
                self.assertEqual(self.stderr.count("waiting for up to 600 s"), 1)
                code, report, unloads, binds = self.run_restore(None, None, bdfs=bdfs, lock_busy=9999)
                self.assertEqual((code, unloads, binds, self.unbinds, self.waited), (1, 0, 0, 0, 600))
                again = f"sudo python3 {shlex.quote(gpu_binding.__file__)} restore {' '.join(bdfs)}"
                self.assertTrue(report["error"].endswith(f"nothing was changed. Repeat: {again}"), report["error"])
                self.assertIn(again, self.stderr)

    def test_restore_rechecks_even_when_the_first_flock_succeeds(self):
        snapshots = [{self.target: None}, {self.target: "nvidia_rs"}]
        with tempfile.TemporaryDirectory() as td, \
                mock.patch.object(gpu_binding, "HOST_LOCK", Path(td) / "lock"), \
                mock.patch.object(gpu_binding, "functions", side_effect=snapshots):
            with self.assertRaisesRegex(SystemExit, "is now bound to nvidia_rs"):
                os.close(gpu_binding.lock_host([self.target]))

    def test_restore_leaves_a_gpu_that_got_a_driver_during_the_wait(self):
        for before in (None, "nvidia"):
            for bdfs in ([self.target], [self.peer, self.target]):
                with self.subTest(before=before, bdfs=bdfs):
                    code, report, unloads, binds = self.run_restore(
                        before, "nvidia_rs" if len(bdfs) > 1 else None, bdfs=bdfs, lock_busy=5, taken_by="nvidia_rs")
                    self.assertEqual((code, unloads, binds, self.unbinds, self.waited), (1, 0, 0, 0, 5))
                    self.assertTrue(report["error"].startswith(f"{self.target} is now bound to nvidia_rs: "), report["error"])
                    self.assertEqual(report["bindings_final"][self.target], "nvidia_rs")
                    self.assertTrue(self.lock_free)
        code, _, unloads, binds = self.run_restore(None, None, module_loaded=False, lock_busy=5)
        self.assertEqual((code, unloads, binds, self.waited), (0, 0, 1, 5))

    def test_lock_is_held_for_the_whole_change_and_only_so_long(self):
        busy = []

        def in_rmmod(root, _kwargs):
            with open(root / "lock") as lock:
                try:
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except BlockingIOError:
                    busy.append(True)

        self.assertEqual(self.run_restore("nvidia_rs", None, in_rmmod=in_rmmod)[0], 0)
        self.assertEqual((busy, self.lock_free), ([True], True))
        with (mock.patch.object(gpu_binding, "functions", side_effect=OSError("no inventory")),
              self.assertRaisesRegex(OSError, "no inventory")):
            self.run_restore("nvidia_rs", None)
        self.assertTrue(self.lock_free)

    def test_mark_that_appears_meanwhile_stops_the_bind(self):
        def in_rmmod(root, _kwargs):
            (root / f"nv-rs-dirty-{self.target}").touch()

        code, report, unloads, binds = self.run_restore("nvidia_rs", None, in_rmmod=in_rmmod)
        self.assertEqual((code, unloads, binds), (1, 1, 0))
        self.assertIn("had an unclean GR unload", report["error"])
        self.assertIsNone(report["bindings_final"][self.target])

    def test_retained_claim_stops_the_bind(self):
        for driver, peer, loaded, helper, arrives, unloads, state in (
                (None, None, False, 0, False, 0, "free"), (None, None, False, 1, False, 0, "retained"),
                ("nvidia_rs", None, True, 1, False, 1, "free"), ("nvidia_rs", None, True, 2, False, 1, "retained"),
                # nvidia_rs stays for the peer and uses the helper.
                (None, "nvidia_rs", True, 1, False, 0, "free"), (None, "nvidia_rs", True, 2, False, 0, "retained"),
                # Another tool loads nvidia_rs in the middle of the last look.
                (None, None, False, 1, True, 0, "unknown"), (None, None, False, 0, True, 0, "unknown")):
            with self.subTest(driver=driver, peer=peer, helper=helper, arrives=arrives):
                code, report, rmmods, binds = self.run_restore(driver, peer, module_loaded=loaded, helper=helper,
                                                               core_arrives=arrives)
                self.assertEqual((code, rmmods, binds), (int(state != "free"), unloads, int(state == "free")))
                self.assertEqual(report["bindings_final"][self.target], "nvidia" if state == "free" else None)
                if state != "free":
                    self.assertIn(f"the state of nvidia_rs_dma_retention is {state}", report["error"])

    after_teardown = ("--lock-held", RUN, "--after-teardown", TOKEN)

    def test_only_the_mark_of_the_same_run_is_taken_away(self):
        for mark in ("", "\n", TOKEN, f"{OWN_MARK}\n", f" {OWN_MARK}", f"{TOKEN}\r\n", f"{TOKEN}\r", f"{TOKEN[:-1]}\n", f"{TOKEN}2\n",
                     f"{OTHER}\n", f"{OTHER}\n{OWN_MARK}", f"{OWN_MARK}{OTHER}\n", f"{TOKEN.upper()}\n"):
            with self.subTest(mark=mark):
                code, report, unloads, binds = self.run_restore(None, None, module_loaded=False, dirty=self.target, mark=mark,
                                                                options=self.after_teardown)
                self.assertEqual((code, unloads, binds, self.writes, self.marked), (1, 0, 0, 0, mark.encode()))
                self.assertIn("is not the mark of this run", report["error"])
        # Another run marks the GPU between the first look and the bind, at the latest right before the mark is taken away.
        for late in ("refuse_override", "refuse_claim", "refuse_dirty"):
            real = getattr(gpu_binding, late)

            def replace(bdf, *arguments, real=real):
                real(bdf, *arguments)
                gpu_binding.dirty_sentinel(self.target).write_text(f"{OTHER}\n")

            with self.subTest(late=late), mock.patch.object(gpu_binding, late, replace):
                code, report, _, binds = self.run_restore(None, None, module_loaded=False, dirty=None if late == "refuse_dirty" else self.target,
                                                          mark=OWN_MARK, options=self.after_teardown)
                self.assertEqual((code, binds, self.writes, self.marked), (1, 0, 0, f"{OTHER}\n".encode()))

    def test_command_ends_in_a_limited_time(self):
        done = gpu_binding.run_bounded(["sh", "-c", "echo out; echo err >&2; exit 3"], timeout=60, stderr=subprocess.PIPE, text=True)
        self.assertEqual((done.returncode, done.stdout, done.stderr), (3, "out\n", "err\n"))
        with self.assertRaises(subprocess.TimeoutExpired) as stopped:
            gpu_binding.run_bounded(["sleep", "60"], timeout=0.1)
        self.assertEqual(stopped.exception.process.poll(), -signal.SIGKILL)
        start = subprocess.Popen

        def written(*arguments, **options):
            process = start(*arguments, **options)
            self.addCleanup(process.kill)
            self.assertTrue(select.select([process.stdout], [], [], 30)[0])
            return process
        with (mock.patch.object(gpu_binding.subprocess, "Popen", written),  # what it wrote before the timeout is no text
              self.assertRaises(subprocess.TimeoutExpired) as stopped):
            gpu_binding.run_bounded(["sh", "-c", "printf '\\377'; exec sleep 60"], timeout=0.1, encoding="utf-8")
        self.assertEqual(stopped.exception.process.poll(), -signal.SIGKILL)
        # SIGKILL does not end it, or something fails there.
        for error, kill, wait in ((subprocess.TimeoutExpired(["x"], 30), None, subprocess.TimeoutExpired(["x"], 10)),
                                  (KeyboardInterrupt(), None, subprocess.TimeoutExpired(["x"], 10)),
                                  (subprocess.TimeoutExpired(["x"], 30), PermissionError(1, "kill"), None),
                                  (subprocess.TimeoutExpired(["x"], 30), None, OSError(5, "read")),
                                  (subprocess.TimeoutExpired(["x"], 30), None, UnicodeDecodeError("utf-8", b"\377", 0, 1, "read"))):
            with (self.subTest(error=error, kill=kill, wait=wait), mock.patch.object(gpu_binding.subprocess, "Popen") as start,
                  self.assertRaises(type(error)) as stopped):
                start.return_value.communicate.side_effect = [error, wait]
                start.return_value.kill.side_effect = kill
                gpu_binding.run_bounded(["x"], timeout=30)
            self.assertIs(stopped.exception, error)
            self.assertIs(error.process, start.return_value)
            self.assertIs(start.call_args.kwargs["close_fds"], False)  # it keeps the lock
            start.return_value.kill.assert_called_once_with()
            self.assertEqual([call.kwargs["timeout"] for call in start.return_value.communicate.call_args_list],
                             [30] if kill else [30, 10])
            start.return_value.wait.assert_not_called()

    def test_no_look_at_the_host_or_the_gpu_waits_without_a_limit(self):
        for look, limit in ((gpu_binding.blocked_nvidia_task, 15), (gpu_binding.smi, 120)):
            with (self.subTest(look=look.__name__), mock.patch.object(gpu_binding.subprocess, "Popen") as start,
                  self.assertRaises(subprocess.TimeoutExpired)):
                start.return_value.communicate.side_effect = lambda timeout: (_ for _ in ()).throw(
                    subprocess.TimeoutExpired(["x"], timeout))
                look()
            # Only a command that uses the GPU or a module keeps the lock.
            self.assertIs(start.call_args.kwargs["close_fds"], look is gpu_binding.blocked_nvidia_task)
            self.assertEqual([call.kwargs["timeout"] for call in start.return_value.communicate.call_args_list], [limit, 10])
            start.return_value.wait.assert_not_called()

    def test_mark_is_set_once_and_only_its_run_takes_it_away(self):
        with tempfile.TemporaryDirectory() as td, mock.patch.object(gpu_binding, "RUN_DIR", Path(td)):
            path = gpu_binding.dirty_sentinel(self.target)
            gpu_binding.set_mark(self.target, TOKEN)
            for token in (TOKEN, OTHER):
                with self.assertRaises(FileExistsError):
                    gpu_binding.set_mark(self.target, token)
            with self.assertRaisesRegex(SystemExit, "is not the mark of this run"):
                gpu_binding.take_mark(self.target, OTHER)
            self.assertEqual(path.read_bytes(), OWN_MARK.encode())
            gpu_binding.take_mark(self.target, TOKEN)
            self.assertFalse(os.path.lexists(path))
            with self.assertRaisesRegex(SystemExit, "is missing"):
                gpu_binding.take_mark(self.target, TOKEN)

    def test_anything_else_with_the_name_of_a_mark_counts_as_dirty_and_stays(self):
        with tempfile.TemporaryDirectory() as td, mock.patch.multiple(gpu_binding, RUN_DIR=Path(td), OLD_MARK_DIR=Path(td)):
            path, own = gpu_binding.dirty_sentinel(self.target), Path(td, "own")
            own.write_text(OWN_MARK)
            for name, make in (("link", lambda: path.symlink_to(own)), ("dangling link", lambda: path.symlink_to(Path(td, "gone"))),
                               ("fifo", lambda: os.mkfifo(path)), ("directory", path.mkdir)):
                with self.subTest(name=name):
                    make()
                    before = os.lstat(path)
                    self.assertEqual(gpu_binding.dirty_marks(self.target), [path])
                    with self.assertRaises(FileExistsError):
                        gpu_binding.set_mark(self.target, TOKEN)
                    with self.assertRaisesRegex(SystemExit, "is not the mark of this run"):
                        gpu_binding.take_mark(self.target, TOKEN)
                    self.assertTrue(os.path.samestat(before, os.lstat(path)))
                    self.assertEqual((own.read_text(), Path(td, "gone").exists()), (OWN_MARK, False))
                    path.rmdir() if name == "directory" else path.unlink()
            # Replaced by a file with the same text while it is read.
            gpu_binding.set_mark(self.target, TOKEN)
            real = os.fstat

            def replace(fd):
                path.rename(Path(td, "old"))
                path.write_text(OWN_MARK)
                return real(fd)

            with mock.patch.object(gpu_binding.os, "fstat", replace), self.assertRaisesRegex(SystemExit, "is not the mark"):
                gpu_binding.take_mark(self.target, TOKEN)
            self.assertTrue(path.exists())

    def test_mark_that_cannot_be_looked_at_does_not_count_as_absent(self):
        with tempfile.TemporaryDirectory() as td:
            present, below_file, absent = Path(td, "file"), Path(td, "file/below"), Path(td, "gone")
            present.touch()
            self.assertEqual([gpu_binding.lexists(path) for path in (present, absent)], [True, False])
            with self.assertRaises(NotADirectoryError):
                gpu_binding.lexists(below_file)
        with mock.patch.object(gpu_binding.os, "lstat", side_effect=OSError(5, "Input/output error")), self.assertRaises(OSError):
            gpu_binding.dirty_marks(self.target)

    def test_old_mark_that_cannot_be_read_stops_everything(self):
        name, real = f"{self.target}_dirty_boot_id", Path.read_text
        for error, code in ((PermissionError(13, "Permission denied"), 1), (OSError(5, "Input/output error"), 1),
                            (NotADirectoryError(20, "Not a directory"), 1), (FileNotFoundError(2, "gone"), 0), ("older-boot\n", 0)):
            def read(path, *args, error=error, **kwargs):
                if path.name != name:
                    return real(path, *args, **kwargs)
                if isinstance(error, OSError):
                    raise error
                return error

            for action, driver, options, dirty in (("restore", None, (), None), ("restore", None, self.after_teardown, self.target),
                                                   ("check", "nvidia", (), None), ("cycle", "nvidia", (), None)):
                if action == "cycle" and not code:
                    continue  # that needs nvidia-smi and the open files
                with self.subTest(error=error, action=action, options=options), mock.patch.object(Path, "read_text", read):
                    got, report, _, binds = self.run_restore(driver, None, module_loaded=False, action=action, options=options,
                                                             dirty=dirty, mark=OWN_MARK)
                    self.assertEqual((got, binds), (code, int(action == "restore" and not code)), report["error"])
                    if code:
                        self.assertEqual((self.writes, self.smi, bool(self.marked)), (0, 0, bool(dirty)))
                        self.assertIn(error.strerror, report["error"])

    def test_mark_and_unmark_by_command(self):
        mark = ("--lock-held", RUN, "--token", TOKEN)
        for action, dirty, text, status, left in (("mark", None, "", 0, OWN_MARK.encode()), ("mark", self.target, "x", 1, b"x"),
                                                  ("unmark", self.target, OWN_MARK, 0, None), ("unmark", self.target, "x", 1, b"x"),
                                                  ("unmark", None, "", 1, None)):
            with self.subTest(action=action, dirty=dirty, text=text):
                code, _, _, _ = self.run_restore("nvidia", None, module_loaded=False, action=action, dirty=dirty, mark=text, options=mark,
                                                 unhealthy="the kernel has oopsed")  # touches no GPU
                self.assertEqual((code, self.marked, self.writes, self.smi), (status, left, 0, 0))
        for argv in (["mark", self.target, *mark[2:]], ["mark", self.target, "--lock-held", RUN], ["mark", self.target, self.peer, *mark],
                     ["mark", *mark], ["restore", self.target, *mark], ["unmark", self.target, "--lock-held", RUN, "--token", "x"]):
            with self.subTest(argv=argv), contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as stop:
                gpu_binding.main(argv)
            self.assertEqual(stop.exception.code, 2)

    def test_host_that_gets_unhealthy_in_a_restore_is_not_touched_again(self):
        oops = "the kernel has oopsed"
        # The looks are at the entry, before the last look at the bindings and before each nvidia-smi.
        for looks, binds_want, smi in ((1, 0, 0), (2, 1, 0), (3, 1, 1), (4, 1, 2)):
            with self.subTest(looks=looks):
                code, report, _, binds = self.run_restore(None, None, module_loaded=False, dirty=self.target, mark=OWN_MARK,
                                                          options=self.after_teardown, unhealthy=[None] * looks + [oops], rows=[None])
                self.assertEqual((code, binds, self.smi, bool(self.marked)), (1, binds_want, smi, not binds_want))
                self.assertIn(oops, report["error"])

    def test_what_changes_during_the_last_look_at_the_health_stops_the_bind(self):
        mark, other = f"nv-rs-dirty-{self.target}", f"{OTHER}\n"
        for options, change, said in (
                ((), lambda root: (root / mark).write_text(other), "had an unclean GR unload"),
                ((), lambda root: (root / f"devices/{self.target}/driver").symlink_to(root / "devices"), "no longer available"),
                (self.after_teardown, lambda root: (root / mark).write_text(other), "is not the mark of this run"),
                (self.after_teardown, lambda root: (root / "module/nvidia_rs").mkdir(parents=True), "nvidia_rs was loaded"),
                (self.after_teardown, lambda root: (root / f"devices/{self.target}/driver_override").write_text("vfio-pci\n"), "driver_override"),
                (self.after_teardown, lambda root: (root / "module/nvidia_rs_dma_retention/refcnt").write_text("1\n"), "is retained")):
            looks = []

            def look(change=change, looks=looks):
                looks.append(True)
                if len(looks) == 2:  # the last one before the bind
                    change(gpu_binding.RUN_DIR)

            with self.subTest(said=said, options=options):
                code, report, _, binds = self.run_restore(
                    None, None, module_loaded=False, dirty=self.target if options else None, mark=OWN_MARK, options=options,
                    helper=0, at_health=look)
                self.assertEqual((code, binds, self.smi), (1, 0, 0), report["error"])
                self.assertIn(said, report["error"])
                self.assertEqual(bool(self.marked), bool(options) or "unclean" in said)

    def test_host_that_gets_unhealthy_after_an_unbind_gets_no_further_teardown(self):
        both = [self.target, self.peer]
        for bdfs, bad, unbinds in (([self.target], 1, 1), (both, 1, 1), (both, 3, 2)):
            with self.subTest(bdfs=bdfs, bad=bad):
                code, report, unloads, binds = self.run_restore(
                    "nvidia_rs", "nvidia_rs" if bdfs == both else None, bdfs=bdfs, unhealthy=[None] * bad + ["the kernel has oopsed", None])
                self.assertEqual((code, self.unbinds, unloads, binds, self.smi), (1, unbinds, 0, 0, 0))
                self.assertIn("the kernel has oopsed", report["error"])
                # What was done so far stays in the report.
                if bdfs == both:
                    self.assertEqual(report["group_unbound"], [self.target])
                last = report if bdfs != both else report.get("restored_each", {}).get(self.peer, {})
                self.assertEqual(last.get("restore_steps"), ["unbound from nvidia_rs"] if bad == 3 or bdfs != both else None)

    def test_group_restore_ends_after_a_stop_condition(self):
        both, late = [self.target, self.peer], subprocess.TimeoutExpired(["nvidia-smi"], 120)
        # The first two looks are at the entry of the group and of its first GPU. Every later one is healthy again.
        for options, binds_want, smi in (({"rows": [late]}, 1, 1), ({"rows": [None]}, 1, 30),
                                         ({"unhealthy": [None, "ps failed", None]}, 0, 0),
                                         ({"unhealthy": [None, None, None, "ps failed", None]}, 1, 0),
                                         ({"fail": {("nvidia", "bind", self.target)}, "bind_error": TimeoutError(110, "timed out")}, 1, 0)):
            with self.subTest(options=options):
                code, report, _, binds = self.run_restore(None, "unbound", module_loaded=False, bdfs=both, **options)
                self.assertEqual((code, binds, self.smi), (1, binds_want, smi))
                self.assertEqual(list(report["restored_each"]), [self.target])
                self.assertIn("no further GPU was touched", report["error"])
                self.assertIsNone(report["bindings_final"][self.peer])

    def test_unhealthy_host_stops_everything_that_touches_a_gpu(self):
        for action, driver, options in (("check", "nvidia", ()), ("release", "nvidia", ()), ("cycle", "nvidia", ()),
                                        ("restore", "nvidia_rs", ()), ("restore", None, self.after_teardown)):
            with self.subTest(action=action, options=options):
                dirty = self.target if options else None
                code, report, unloads, binds = self.run_restore(
                    driver, None, module_loaded=driver == "nvidia_rs", action=action, options=options, dirty=dirty,
                    mark=OWN_MARK, unhealthy="the kernel has oopsed")
                self.assertEqual((code, unloads, binds, self.writes, self.smi, self.marked), (1, 0, 0, 0, 0, OWN_MARK.encode() if dirty else None))
                self.assertIn("the kernel has oopsed; refusing to touch", report["error"])
        both = [self.target, self.peer]
        code, _, unloads, _ = self.run_restore("nvidia_rs", "nvidia_rs", bdfs=both, unhealthy="the kernel has oopsed")
        self.assertEqual((code, unloads, self.writes), (1, 0, 0))

    def test_failed_bind_after_a_teardown_can_be_tried_again_by_hand(self):
        # The teardown was clean, so the mark is gone before the bind and stays away. A refusal before that keeps it.
        for refused in (False, True):
            with self.subTest(refused=refused):
                code, report, unloads, binds = self.run_restore(
                    None, None, module_loaded=False, dirty=self.target, mark=OWN_MARK, helper=int(refused),
                    fail={("nvidia", "bind", self.target)}, options=self.after_teardown)
                self.assertEqual((code, unloads, binds, self.writes), (1, 0, int(not refused), int(not refused)))
                self.assertIn("is retained" if refused else "No such device", report["error"])
                self.assertEqual((report["bindings_final"][self.target], bool(self.marked)), (None, refused))
                self.assertNotIn("restored", report)
                # By hand, with what that left behind and without the fault:
                code, report, unloads, binds = self.run_restore(None, None, module_loaded=False,
                                                                dirty=self.target if self.marked else None)
                self.assertEqual((code, unloads, binds), (1, 0, 0) if refused else (0, 0, 1))
                self.assertEqual(report["bindings_final"][self.target], None if refused else "nvidia")

    def test_restore_by_hand_still_clears_a_driver_override(self):
        for arrives in (False, True):  # and still accepts a GPU that got its driver back meanwhile
            code, _, unloads, binds = self.run_restore(None, None, module_loaded=False, override="vfio-pci",
                                                       stock_arrives=arrives, options=["--lock-held", RUN])
            self.assertEqual((code, unloads, binds, self.override), (0, 0, int(not arrives), ""))

    def test_restore_after_a_teardown_takes_the_mark_and_nothing_of_somebody_else(self):
        options = self.after_teardown
        for override in (None, "(null)", "nvidia"):  # the last one lets nvidia bind
            code, report, unloads, binds = self.run_restore(None, None, module_loaded=False, dirty=self.target, mark=OWN_MARK,
                                                            override=override, options=options)
            self.assertEqual((code, unloads, binds, self.writes, self.marked, self.override), (0, 0, 1, 1, None, override),
                             report["error"])
        for driver, kwargs, said in (
                # Another tool loaded nvidia_rs right after the teardown, for this GPU or another one.
                ("nvidia_rs", {}, "after the teardown (now: nvidia_rs)"), (None, {}, "after the teardown (now: None)"),
                (None, {"peer_driver": "nvidia_rs"}, "after the teardown"), ("vfio-pci", {"module_loaded": False}, "is held by"),
                ("nvidia", {"module_loaded": False}, "after the teardown (now: nvidia)"),
                (None, {"module_loaded": False, "stock_arrives": True}, "after the teardown (now: nvidia)"),
                (None, {"module_loaded": False, "override": "vfio-pci"}, "driver_override of 0000:01:00.0 is 'vfio-pci'"),
                # The kernel keeps spaces and compares them.
                (None, {"module_loaded": False, "override": " "}, "driver_override of 0000:01:00.0 is ' '"),
                (None, {"module_loaded": False, "override": "nvidia "}, "driver_override of 0000:01:00.0 is 'nvidia '"),
                (None, {"module_loaded": False, "dirty": None}, "is missing, so this is not the end of a run"),
                (None, {"module_loaded": False, "helper": 1}, "is retained"),
                (None, {"module_loaded": False, "helper": 0, "core_arrives": True}, "is unknown")):
            for override in (kwargs.pop("override", "nvidia_rs"), None):  # refused with the reason `said` or for the first
                with self.subTest(driver=driver, kwargs=kwargs, override=override):
                    if override is None and "driver_override" in said:
                        continue
                    settings = {"peer_driver": None, "dirty": self.target, "mark": OWN_MARK, **kwargs, "override": override}
                    code, report, unloads, binds = self.run_restore(driver, options=options, **settings)
                    self.assertEqual((code, unloads, binds, self.unbinds, self.writes, self.smi), (1, 0, 0, 0, 0, 0))
                    self.assertEqual((bool(self.marked), self.override), (bool(settings["dirty"]), override))
                    if override != "nvidia_rs":
                        self.assertIn(said, report["error"])
                    self.assertEqual(report["bindings_final"][self.target], "nvidia" if "stock_arrives" in kwargs else driver)
        for argv in (["restore", self.target, "--after-teardown", TOKEN], ["restore", self.target, "--lock-held", RUN, "--after-teardown"],
                     ["restore", self.target, "--lock-held", RUN, "--after-teardown", ""], ["cycle", self.target, *options],
                     ["restore", self.target, self.peer, *options]):
            with self.subTest(argv=argv), contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as stop:
                gpu_binding.main(argv)
            self.assertEqual(stop.exception.code, 2)

    def test_cycle_and_check_refuse_a_claim_before_the_release(self):
        for action in ("cycle", "check"):
            for helper, loaded, said in ((1, False, "the state of nvidia_rs_dma_retention is retained"),
                                         ("?", False, "the state of nvidia_rs_dma_retention is unknown"),
                                         (1, True, "nvidia_rs is already loaded"), (2, True, "nvidia_rs is already loaded")):
                with self.subTest(action=action, helper=helper):
                    code, report, unloads, binds = self.run_restore("nvidia", None, module_loaded=loaded, helper=helper,
                                                                    action=action)
                    self.assertEqual((code, unloads, binds, self.unbinds, self.writes), (1, 0, 0, 0, 0))
                    self.assertIn(said, report["error"])
                    self.assertNotIn("released", report)
                    self.assertEqual(report["bindings_final"][self.target], "nvidia")
        for override, status in (("vfio-pci", 1), ("nvidia ", 1), (" ", 1), ("nvidia", 0), ("(null)", 0), ("", 0)):
            with self.subTest(override=override):
                code, report, _, _ = self.run_restore("nvidia", None, module_loaded=False, override=override, action="check")
                self.assertEqual((code, self.writes, self.override), (status, 0, override), report["error"])
        for driver, name in (("missing", "missing"), ("vfio-pci", "vfio-pci"), (None, "None")):
            with self.subTest(driver=driver):
                code, report, _, _ = self.run_restore(driver, None, module_loaded=False, action="check")
                self.assertEqual((code, self.writes, self.smi), (1, 0, 0))
                self.assertIn(f"is bound to {name}, not the original driver", report["error"])
        for action in ("release", "cycle"):
            code, report, _, _ = self.run_restore("missing", None, module_loaded=False, action=action)
            self.assertEqual((code, self.writes, self.smi), (1, 0, 0))
            self.assertIn("is bound to None, not the original driver", report["error"])
        # check also knows the marks, and changes nothing when all is well.
        for dirty, helper, status in ((self.target, None, 1), (self.peer, 0, 0), (None, None, 0)):
            with self.subTest(dirty=dirty, helper=helper):
                code, report, _, _ = self.run_restore("nvidia", None, module_loaded=False, helper=helper, dirty=dirty, action="check")
                self.assertEqual((code, self.writes, report["bindings_final"][self.target]), (status, 0, "nvidia"))

    def test_ctrl_c_waits_for_rmmod(self):
        over = []

        def in_rmmod(_root, _kwargs):
            os.kill(os.getpid(), signal.SIGINT)
            over.append(True)

        before = signal.signal(signal.SIGINT, signal.default_int_handler)
        self.addCleanup(signal.signal, signal.SIGINT, before)
        with self.assertRaises(KeyboardInterrupt):
            self.run_restore("nvidia_rs", None, in_rmmod=in_rmmod)
        self.assertEqual((over, self.lock_free), ([True], True))

    def test_rmmod_that_outlives_the_tool_keeps_the_lock(self):
        run_bounded = gpu_binding.run_bounded

        def end(process):
            process.kill()
            process.communicate()

        def in_rmmod(_root, options):
            with mock.patch.object(subprocess.Popen, "kill"), mock.patch.object(gpu_binding, "KILL_TIMEOUT", 0.1):
                try:
                    run_bounded(["sleep", "60"], timeout=0.1, close_fds=options.get("close_fds", False))
                except subprocess.TimeoutExpired as error:
                    self.addCleanup(end, error.process)  # also when run_restore() raises
                    raise

        code, report, _, binds = self.run_restore("nvidia_rs", None, in_rmmod=in_rmmod)
        self.assertEqual((code, binds, self.lock_free), (1, 0, False))
        self.assertIn("timed out", report["error"])

    def test_only_restore_takes_several_gpus(self):
        with (mock.patch.object(gpu_binding.os, "geteuid", return_value=0),
              mock.patch.object(gpu_binding, "REPLACEMENT", None),  # refused before any look at the host
              contextlib.redirect_stderr(io.StringIO())):
            for argv in (["release", self.target, self.peer], ["restore", self.target, self.target]):
                with self.subTest(argv=argv), self.assertRaises(SystemExit):
                    gpu_binding.main(argv)


class ReleaseOpenFileTests(unittest.TestCase):
    """A monitor is neither a compute process nor used memory, but the unbind waits for it."""

    target = "0000:01:00.0"
    peer = "0000:02:00.0"
    # Device numbers of their own for the nodes. "(deleted)" is the name that Linux shows for an
    # open node that was removed; the last one cannot be looked at (ELOOP).
    nodes = {"nvidia0": "/dev/zero", "nvidia1": "/dev/null", "nvidia1 (deleted)": "/dev/null",
             "nvidiactl": "/dev/urandom", "loop": "loop"}

    def run_release(self, processes, minors=None, broken_fd=False, missing=(), unhealthy_at=0):
        """processes: name -> the /dev files it holds open. unhealthy_at: the look at the health that fails, from 1 on.
        Returns the error and the unbinds. self.order is what release() did."""
        order = self.order = []

        def health():
            order.append("health")
            if order.count("health") == unhealthy_at:
                raise gpu_binding.HostStop("the kernel has oopsed")

        def does(step, result):
            return lambda *_args, **_kwargs: order.append(step) or result

        minors = {self.target: 1, self.peer: 0} if minors is None else minors
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            dev, proc = root / "dev", root / "proc"
            dev.mkdir()
            for name, device in self.nodes.items():
                if name not in missing:
                    (dev / name).symlink_to(device)
            (root / "loop").symlink_to("loop")
            for bdf, minor in minors.items():
                gpu = proc / "driver/nvidia/gpus" / bdf
                gpu.mkdir(parents=True)
                (gpu / "information").write_text(f"Model: \t fixture\nDevice Minor: \t {minor}\n")
            for pid, (name, files) in enumerate(processes.items(), 100):
                (proc / str(pid) / "fd").mkdir(parents=True)
                (proc / str(pid) / "comm").write_text(name + "\n")
                for number, file in enumerate(files, 3):
                    (proc / str(pid) / "fd" / str(number)).symlink_to(os.path.normpath(dev / file))
            if broken_fd:
                (proc / "200").mkdir()
                (proc / "200/fd").write_text("not a directory")
            before, report = {self.target: "nvidia", self.peer: "nvidia"}, {}
            with (mock.patch.object(gpu_binding, "REPLACEMENT", root / "no-module"),
                  mock.patch.object(gpu_binding, "refuse_unhealthy", health),
                  mock.patch.object(gpu_binding, "functions",
                                    side_effect=[before, {**before, self.target: None}]),
                  mock.patch.object(gpu_binding, "smi_row", does("smi", {"memory_used_mib": 0})),
                  mock.patch.object(gpu_binding, "compute_processes", does("apps", [])),
                  mock.patch.object(gpu_binding, "DEV", dev),
                  mock.patch.object(probe_fb_stats, "open", lambda path: open(f"{root}{path}"), create=True),
                  mock.patch.object(run_vfio_guest, "find_nvidia_dev_holders", functools.partial(
                      run_vfio_guest.find_nvidia_dev_holders, proc)),
                  mock.patch.object(gpu_binding, "write", side_effect=lambda *_: self.assertIn(
                      "released", report)) as write):
                try:
                    gpu_binding.release(self.target, report)
                    error = None
                except SystemExit as refused:
                    error = str(refused)
                    # run_hardware_first_open.py takes this as "nothing was changed".
                    self.assertNotIn("released", report)
            return error, [call.args for call in write.call_args_list]

    def test_health_is_looked_at_again_after_each_use_of_the_driver(self):
        whole = ["health", "smi", "health", "apps", "health"]
        self.assertEqual(self.run_release({})[0], None)
        self.assertEqual(self.order, whole)
        for look in (1, 2, 3):
            with self.subTest(look=look):
                error, writes = self.run_release({}, unhealthy_at=look)
                self.assertEqual((error, writes, self.order), ("the kernel has oopsed", [], whole[:2 * look - 1]))

    def test_an_idle_gpu_is_released(self):
        error, writes = self.run_release({"bash": []})
        self.assertIsNone(error)
        self.assertEqual(writes, [(gpu_binding.ORIGINAL / "unbind", self.target)])

    def test_a_process_with_the_gpu_open_is_named_and_nothing_is_unbound(self):
        # The control node is open first, as in a real client: it must not hide the GPU's own node.
        error, writes = self.run_release({"nvtop": ["nvidiactl", "nvidia0", "nvidia1"]})
        self.assertIn("nvtop (pid 100)", error)
        self.assertEqual(writes, [])

    def test_a_node_that_was_made_again_does_not_hide_its_holder(self):
        error, writes = self.run_release({"nvtop": ["nvidiactl", "nvidia1 (deleted)"]})
        self.assertIn("nvtop (pid 100)", error)
        self.assertEqual(writes, [])

    def test_a_process_on_another_gpu_or_file_does_not_matter(self):
        # "../loop" stands for a file of a dead mount outside /dev, which must not be looked at.
        error, writes = self.run_release({"trainer": ["nvidiactl", "nvidia0", "../loop"]})
        self.assertIsNone(error)
        self.assertEqual(len(writes), 1)

    def test_an_incomplete_answer_is_a_refusal(self):
        for reason, processes, arguments in (
                ("/proc/200/fd", {}, {"broken_fd": True}),
                ("/proc/100/fd/3", {"nvtop": ["loop"]}, {}),
                ("No such file", {}, {"missing": ("nvidia1",)})):
            with self.subTest(reason=reason):
                error, writes = self.run_release(processes, **arguments)
                self.assertIn("cannot tell who has", error)
                self.assertIn(reason, error)
                self.assertNotIn("--force-unbind", error)  # an option of run_vfio_guest.py, not of this tool
                self.assertEqual(writes, [])

    def test_a_gpu_whose_node_is_not_known_is_a_refusal(self):
        # Without any GPU in /proc/driver/nvidia/gpus, a single node may be that of the other GPU.
        for minors in ({self.peer: 0}, {}):
            with self.subTest(minors=minors):
                error, writes = self.run_release({}, minors=minors, missing=("nvidia1", "nvidiactl"))
                self.assertIn("does not give its Device Minor", error)
                self.assertEqual(writes, [])


if __name__ == "__main__":
    unittest.main()
