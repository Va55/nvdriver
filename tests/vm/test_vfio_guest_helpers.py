#!/usr/bin/env python3
"""Offline unit tests for tools/vm/run_vfio_guest.py helpers."""
from __future__ import annotations

import contextlib
import errno
import gzip
import hashlib
import io
import json
import os
import re
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools/vm"))

import run_vfio_guest as vfio

_OLD_UMASK = None


def setUpModule() -> None:  # the trusted-ancestry rule judges modes: do not depend on the caller's umask
    global _OLD_UMASK
    _OLD_UMASK = os.umask(0o022)


def tearDownModule() -> None:
    os.umask(_OLD_UMASK)


def render_init(testcase: unittest.TestCase, driver: str, guest_cmd: str = "true") -> str:
    """The /init script build_initramfs really writes for `driver` (host steps and staging mocked)."""
    td = tempfile.mkdtemp()
    testcase.addCleanup(shutil.rmtree, td, True)
    out = Path(td)
    stock = {"source": "default", "dir": "d", "modules": {"nvidia.ko": "x"}, "uvm_staged": True, "uvm_loaded": None, "version": "580.1"}
    with mock.patch.object(vfio, "sh"), mock.patch.object(vfio, "stage_busybox"), \
            mock.patch.object(vfio.shutil, "copy2"), mock.patch.object(vfio.shutil, "copyfile"), \
            mock.patch.object(vfio.shutil, "which", lambda n: "/usr/bin/" + n), \
            mock.patch.object(vfio, "stage_stock_modules", lambda *a, **k: stock), \
            mock.patch.object(vfio, "resolve_host_kmod_kind", lambda *a, **k: ("builtin", None)):
        vfio.build_initramfs(guest_cmd, "", driver, out, out / "i.gz", out / "vmlinuz",
                             rust_ko=out / "k.ko" if driver == "rust" else None)
    return (out / "root" / "init").read_text()


def wait_for_marker(marker: Path) -> None:
    """Bounded wait for a stub's readiness marker (written after its TERM handler is installed)."""
    for _ in range(400):
        if marker.exists() and marker.read_text():
            return
        time.sleep(0.05)
    raise AssertionError("the stub never became ready")


class TestVfioGuestHelpers(unittest.TestCase):
    def test_resolve_and_stage_uncompressed_and_gzip_kmods(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            kbase = Path(td) / "mods"
            dst = Path(td) / "staged"
            (kbase / "kernel/fs/9p").mkdir(parents=True)
            (kbase / "kernel/fs/netfs").mkdir(parents=True)
            dst.mkdir()

            payload = b"\x7fELF-mock-kmod"
            (kbase / "kernel/fs/9p/9p.ko").write_bytes(payload)
            with gzip.open(kbase / "kernel/fs/netfs/netfs.ko.gz", "wb") as gz:
                gz.write(payload)

            p_raw = vfio.resolve_host_kmod(kbase, "kernel/fs/9p/9p.ko")
            self.assertEqual(p_raw, kbase / "kernel/fs/9p/9p.ko")
            out_raw = vfio.stage_kmod(p_raw, dst, "9p")
            self.assertEqual(out_raw.read_bytes(), payload)

            p_gz = vfio.resolve_host_kmod(kbase, "kernel/fs/netfs/netfs.ko")
            self.assertEqual(p_gz, kbase / "kernel/fs/netfs/netfs.ko.gz")
            out_gz = vfio.stage_kmod(p_gz, dst, "netfs")
            self.assertEqual(out_gz.read_bytes(), payload)

            self.assertIsNone(vfio.resolve_host_kmod(kbase, "kernel/fs/fscache/fscache.ko"))

    def test_clean_unload_supports_gsp_rm_and_gv100(self) -> None:
        # Stock driver always passes clean_unload check (unless kernel Oops/BUG/panic).
        self.assertTrue(vfio.check_clean_unload("", "stock"))
        self.assertFalse(vfio.check_clean_unload("Oops: 0000 [#1]\n", "stock"))
        # Clean Rust run without GV100 GR bring-up notes passes when RMMOD_OK is present.
        self.assertTrue(vfio.check_clean_unload("NV_RS_VFIO_RMMOD_OK", "rust"))
        self.assertFalse(vfio.check_clean_unload("", "rust"))
        # GV100 GR bring-up path requires teardown sentinel `4752001a 00000000`.
        self.assertTrue(
            vfio.check_clean_unload(
                "bringup note 47520001 00000000\n4752001a 00000000\nNV_RS_VFIO_RMMOD_OK",
                "rust",
            )
        )
        self.assertFalse(
            vfio.check_clean_unload(
                "bringup note 47520001 00000000\nNV_RS_VFIO_RMMOD_OK",
                "rust",
            )
        )
        # GA10x / GA107M GSP-RM path passes with GSP-RM up + RMMOD_OK and no errors.
        gsp_ok = "ga10x: GSP-RM up: ms after booter-load, result 42 0 0 0\nga10x: booter-unload: result, WPR2 lo, hi 0 0 0 0\nNV_RS_VFIO_RMMOD_OK\n"
        self.assertTrue(vfio.check_clean_unload(gsp_ok, "rust"))
        # GSP-RM unload error or kernel Oops fails even if RMMOD_OK appears.
        self.assertFalse(
            vfio.check_clean_unload(gsp_ok + "ga10x: unload: falcon reset failed\n", "rust")
        )
        self.assertFalse(
            vfio.check_clean_unload(
                gsp_ok + "ga10x: GSP-RM not confirmed stopped: its system memory is kept\n",
                "rust",
            )
        )
        self.assertFalse(vfio.check_clean_unload(gsp_ok + "Oops: 0000 [#1]\n", "rust"))

    def test_quarantine_overrides_module_removal(self) -> None:
        # AD102 can report these before the final 120 lines of dmesg.
        init = render_init(self, "rust")
        capture = next(line for line in init.splitlines() if line.startswith("dmesg | grep ") and "4752001a" in line)
        for message in (
            "ga10x: booter-unload: failed (mbox0, mbox1, WPR2 lo, hi) 88 ff 5f28000 5ff2e00",
            "ga10x: booter-unload: transport failed (errno, WPR2 lo, hi)",
            "ga10x: booter-unload: WPR2 still up after unload (lo, hi)",
            "nvidia_rs: quarantined DMA context retaining 13 allocations",
            "ga10x: GSP-RM slot quarantined after unconfirmed stop",
            "ga10x: GSP-RM slot quarantined after skipped or failed teardown",
        ):
            with self.subTest(message=message):
                self.assertFalse(vfio.check_clean_unload(message + "\nNV_RS_VFIO_RMMOD_OK\n", "rust"))
                # Replay only the generated grep against the fixture, never host dmesg.
                command = shlex.split(capture.split("|", 1)[1].split(" ||", 1)[0])
                self.assertEqual(command[0], "grep")
                result = subprocess.run(command, input=message + "\n", capture_output=True, text=True,
                                        check=False, timeout=10)
                self.assertEqual(result.stdout, message + "\n")

    def test_check_no_active_gpu_clients_blocks_held_node_and_allows_free_node(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            dev = root / "dev"
            proc = root / "proc"
            sysfs = root / "sys"
            (dev / "dri/by-path").mkdir(parents=True)
            node0 = dev / "nvidia0"
            node1 = dev / "nvidia1"
            ctl = dev / "nvidiactl"
            for n in (node0, node1, ctl):
                n.write_bytes(b"")
            card0 = dev / "dri/card0"
            card1 = dev / "dri/card1"
            for c in (card0, card1):
                c.write_bytes(b"")
            (dev / "dri/by-path/pci-0000:01:00.0-card").symlink_to(card0)
            (dev / "dri/by-path/pci-0000:02:00.0-card").symlink_to(card1)

            # Two GPUs under /proc/driver/nvidia/gpus: GPU 0 = 0000:01:00.0, GPU 1 = 0000:02:00.0.
            g0 = proc / "driver/nvidia/gpus/0000:01:00.0"
            g1 = proc / "driver/nvidia/gpus/0000:02:00.0"
            g0.mkdir(parents=True)
            g1.mkdir(parents=True)
            (g0 / "information").write_text("Model: GPU0\nDevice Minor: \t 0\n")
            (g1 / "information").write_text("Model: GPU1\nDevice Minor: \t 1\n")

            held: set[str] = set()

            def fake_fuser(cmd, **_kwargs):
                cmd = shlex.split(cmd)
                self.assertEqual(cmd[:2], ["fuser", "-v"])
                busy = [n for n in cmd[2:] if n in held]
                if busy:
                    return subprocess.CompletedProcess(cmd, 0, "1234", f"{busy[0]}: 1234")
                return subprocess.CompletedProcess(cmd, 1, "", "")

            with (
                mock.patch.object(vfio.os, "geteuid", return_value=0),
                mock.patch.object(vfio, "sh", side_effect=fake_fuser),
            ):
                # Another GPU's client holding nvidia1 + nvidiactl must NOT block idle GPU 0.
                held.update({str(node1.resolve()), str(ctl.resolve())})
                vfio.check_no_active_gpu_clients(
                    "0000:01:00.0", dev_root=dev, proc_root=proc, sys_root=sysfs
                )

                # Active holder on target GPU's nvidia0 -> RuntimeError.
                held.clear()
                held.add(str(node0.resolve()))
                with self.assertRaises(RuntimeError) as ctx:
                    vfio.check_no_active_gpu_clients(
                        "0000:01:00.0", dev_root=dev, proc_root=proc, sys_root=sysfs
                    )
                self.assertIn("refusing to unbind 0000:01:00.0", str(ctx.exception))

                # Active holder on target GPU's DRI card -> RuntimeError.
                held.clear()
                held.add(str(card0.resolve()))
                with self.assertRaises(RuntimeError):
                    vfio.check_no_active_gpu_clients(
                        "0000:01:00.0", dev_root=dev, proc_root=proc, sys_root=sysfs
                    )

                # Closed -> allowed.
                held.clear()
                vfio.check_no_active_gpu_clients(
                    "0000:01:00.0", dev_root=dev, proc_root=proc, sys_root=sysfs
                )

                # Single-GPU host: shared nvidiactl holder blocks unbind of the sole GPU.
                (g1 / "information").unlink()
                g1.rmdir()
                held.add(str(ctl.resolve()))
                with self.assertRaises(RuntimeError):
                    vfio.check_no_active_gpu_clients(
                        "0000:01:00.0", dev_root=dev, proc_root=proc, sys_root=sysfs
                    )

            # Unexpected fuser error -> fail closed.
            fake_err = subprocess.CompletedProcess(["fuser"], 2, "", "fuser failed")
            with (
                mock.patch.object(vfio.os, "geteuid", return_value=0),
                mock.patch.object(vfio, "sh", return_value=fake_err),
            ):
                with self.assertRaises(RuntimeError):
                    vfio.check_no_active_gpu_clients(
                        "0000:01:00.0", dev_root=dev, proc_root=proc, sys_root=sysfs
                    )

    def test_unresolved_device_minor_checks_every_nvidia_node(self) -> None:
        """Without the target's minor number, a client on any /dev/nvidia* node must refuse the unbind."""
        bdf = "0000:01:00.0"
        for info in (None, "Model: GPU0\n"):
            for gpus in ([bdf], [bdf, "0000:02:00.0"]):
                for drm in (False, True):
                    with self.subTest(info=info, gpus=len(gpus), drm=drm), tempfile.TemporaryDirectory() as td:
                        root = Path(td)
                        dev, proc, sysfs = root / "dev", root / "proc", root / "sys"
                        (dev / "dri").mkdir(parents=True)
                        for name in ("nvidia0", "nvidia1", "nvidiactl", "dri/card0"):
                            (dev / name).write_bytes(b"")
                        for gpu in gpus:
                            (proc / "driver/nvidia/gpus" / gpu).mkdir(parents=True)
                        if info is not None:
                            (proc / "driver/nvidia/gpus" / bdf / "information").write_text(info)
                        if drm:
                            (sysfs / "bus/pci/devices" / bdf / "drm/card0").mkdir(parents=True)
                        held = {str((dev / "nvidia0").resolve())}

                        def fake_fuser(cmd, held=held, **_kwargs):
                            busy = [n for n in shlex.split(cmd)[2:] if n in held]
                            return subprocess.CompletedProcess(cmd, 0 if busy else 1, "", " ".join(busy))

                        with mock.patch.object(vfio, "sh", side_effect=fake_fuser):
                            with self.assertRaisesRegex(RuntimeError, "refusing to unbind"):
                                vfio.check_no_active_gpu_clients(
                                    bdf, dev_root=dev, proc_root=proc, sys_root=sysfs)
                            # Nobody holds a node: the unbind may go on.
                            held.clear()
                            vfio.check_no_active_gpu_clients(
                                bdf, dev_root=dev, proc_root=proc, sys_root=sysfs)

    def test_non_utf8_process_name_in_fuser_output_still_refuses_with_the_detail(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            dev = Path(td) / "dev"
            dev.mkdir()
            node = dev / "nvidia0"
            node.write_text("")
            raw = subprocess.CompletedProcess(["fuser"], 0, b"", b"nvidia0: 1234 \xff\xfeproc")
            with (
                mock.patch.object(vfio, "target_gpu_dev_nodes", return_value=[str(node)]),
                mock.patch.object(vfio, "sh", return_value=raw) as m,
            ):
                with self.assertRaises(RuntimeError) as ctx:
                    vfio.check_no_active_gpu_clients("0000:01:00.0", dev_root=dev)
            self.assertTrue(m.call_args.kwargs["binary"])
            self.assertIn("refusing to unbind 0000:01:00.0", str(ctx.exception))
            self.assertIn("proc", str(ctx.exception))

    def test_fuser_exit_1_is_clean_only_without_any_output(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            dev = Path(td) / "dev"
            dev.mkdir()
            node = dev / "nvidia0"
            node.write_text("")

            def run(rc, out=b"", err=b""):
                res = subprocess.CompletedProcess(["fuser"], rc, out, err)
                with mock.patch.object(vfio, "target_gpu_dev_nodes", return_value=[str(node)]), \
                        mock.patch.object(vfio, "sh", return_value=res):
                    vfio.check_no_active_gpu_clients("0000:01:00.0", dev_root=dev)
            run(1)  # psmisc 23.7: no holder = exit 1, no output
            for err in (b"Specified filename /dev/nvidia0 does not exist.\n", b"Cannot open /proc\n"):
                with self.assertRaisesRegex(RuntimeError, "complete GPU client visibility"):
                    run(1, err=err)
            with self.assertRaisesRegex(RuntimeError, "complete GPU client visibility"):
                run(1, out=b"nvidia0: 1")

    def test_an_oops_taint_after_the_first_switch_stops_before_the_next_device(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td) / "sys"
            sysfs.mkdir()
            RunDirectoryDesignTests._two_gpus(self, sysfs)
            taint = Path(td) / "tainted"
            taint.write_text("0\n")
            record: list = []
            calls: list = []

            def fake_sh(cmd, *a, **k):
                calls.append(cmd)
                taint.write_text("128\n")  # the first device's switch oopsed
            with mock.patch.object(vfio, "sh", fake_sh):
                with self.assertRaisesRegex(RuntimeError, r"oops taint.*already switched: 0000:26:00\.0") as ctx:
                    vfio.ensure_all_vfio_bound(["0000:26:00.0", "0000:27:00.0"], sys_root=sysfs, record=record, taint_file=taint)
            self.assertEqual([r["bdf"] for r in record], ["0000:26:00.0"])
            self.assertFalse(any("0000:27:00.0" in c for c in calls), ctx.exception)
            # the oops came from the very first write: not even the next step of that device (driver_override, bind) ran
            self.assertEqual(len(calls), 1, calls)
            taint.write_text("junk")  # an unreadable taint stops too, before the first device
            with mock.patch.object(vfio, "sh") as m:
                with self.assertRaisesRegex(RuntimeError, "cannot read the host taint"):
                    vfio.ensure_all_vfio_bound(["0000:26:00.0"], sys_root=sysfs, taint_file=taint)
                m.assert_not_called()

    def test_fuser_runs_directly_and_live_run_requires_root(self) -> None:
        with mock.patch.object(vfio.os, "geteuid", return_value=1000):
            why = vfio.root_refusal()
        self.assertEqual(why, "the live run must be root: sudo python3 tools/vm/run_vfio_guest.py ... "
                              "(--self-check works without root)")
        with mock.patch.object(vfio.os, "geteuid", return_value=0):
            self.assertIsNone(vfio.root_refusal())
        src = Path(vfio.__file__).read_text()
        for gone in ('"sudo"', "sudo tee", "sudo -n"):
            self.assertNotIn(gone, src)
        self.assertEqual(vfio.build_qemu_cmd(["0000:01:00.0"], ram_mb=4096, hole64_gb=0, root=Path("/r"), extra_args=[], vmlinuz=Path("/k"), initramfs=Path("/i"), qemu="/x/qemu")[0], "/x/qemu")

class BoundDriverTests(unittest.TestCase):
    """`ensure_vfio_bind` must cope with a host that has never loaded vfio-pci.

    The driver directory it writes to is created by the module load, so on a fresh host the
    bind fails with a bare traceback unless the module is loaded first. The lookup is also
    used to decide that an EBUSY from the explicit bind is success (driver_override can make
    the driver core bind the device on its own).
    """

    def test_unbound_device_has_no_driver(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            (root / "bus/pci/devices/0000:01:00.0").mkdir(parents=True)
            self.assertIsNone(vfio.bound_driver("0000:01:00.0", sys_root=root))

    def test_bound_device_reports_the_driver_name(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            dev = root / "bus/pci/devices/0000:01:00.0"
            dev.mkdir(parents=True)
            (root / "bus/pci/drivers/vfio-pci").mkdir(parents=True)
            (root / "bus/pci/drivers/vfio-pci/bind").write_text("")
            (dev / "driver").symlink_to(root / "bus/pci/drivers/vfio-pci")
            self.assertEqual(vfio.bound_driver("0000:01:00.0", sys_root=root), "vfio-pci")


class IommuGroupValidationTests(unittest.TestCase):
    """Desktop/laptop Intel chipsets commonly put the GPU's root port (`00:01.0`) in the
    same IOMMU group as the GPU's own slot (`01:00.x`). That root port is a different
    `domain:bus:slot` from the GPU, so it must be told apart from a genuinely unrelated
    device on another slot sharing the group by misconfiguration or a missing ACS quirk --
    including another bridge that happens to share the group but is NOT the GPU's own
    parent (e.g. a second GPU's root port swept into the same group).
    """

    def _stage_tree(self, sys_root: Path):
        """Builds a sysfs-like tree: pci0000:00/0000:00:01.0/{0000:01:00.0,0000:01:00.1}
        with 0000:00:01.0 as a real PCI-to-PCI bridge and 0000:00:01.0 as the GPU's actual
        sysfs parent (resolved by parent_bdf() via the bus/pci/devices symlinks)."""
        pci_root = sys_root / "devices/pci0000:00"
        real_parent = pci_root / "0000:00:01.0"
        gpu_dir = real_parent / "0000:01:00.0"
        gpu_fn1_dir = real_parent / "0000:01:00.1"
        gpu_dir.mkdir(parents=True)
        gpu_fn1_dir.mkdir()
        (real_parent / "class").write_text("0x060400\n")
        bus_devices = sys_root / "bus/pci/devices"
        bus_devices.mkdir(parents=True)
        (bus_devices / "0000:00:01.0").symlink_to(real_parent)
        (bus_devices / "0000:01:00.0").symlink_to(gpu_dir)
        (bus_devices / "0000:01:00.1").symlink_to(gpu_fn1_dir)
        return pci_root, bus_devices

    def test_same_slot_multifunction_group_has_no_foreign_members(self) -> None:
        self.assertEqual(
            vfio.validate_iommu_group(
                "0000:01:00.0",
                ["0000:01:00.1", "0000:01:00.0", "0000:01:00.2", "0000:01:00.3"],
            ),
            ["0000:01:00.0", "0000:01:00.1", "0000:01:00.2", "0000:01:00.3"],
        )

    def test_upstream_pci_bridge_that_is_the_gpus_actual_parent_is_accepted(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sys_root = Path(td)
            self._stage_tree(sys_root)
            result = vfio.validate_iommu_group(
                "0000:01:00.0",
                ["0000:00:01.0", "0000:01:00.0", "0000:01:00.1"],
                sys_root=sys_root,
            )
            self.assertEqual(result, ["0000:00:01.0", "0000:01:00.0", "0000:01:00.1"])

    def test_bindable_members_never_includes_the_accepted_bridge(self) -> None:
        self.assertEqual(
            vfio.bindable_members(
                "0000:01:00.0", ["0000:00:01.0", "0000:01:00.0", "0000:01:00.1"]
            ),
            ["0000:01:00.0", "0000:01:00.1"],
        )

    def test_a_bridge_that_is_not_the_gpus_own_parent_is_still_refused(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sys_root = Path(td)
            pci_root, bus_devices = self._stage_tree(sys_root)
            # Same bridge class, but a different BDF -- not 0000:01:00.0's sysfs parent.
            other_bridge = pci_root / "0000:00:03.0"
            other_bridge.mkdir()
            (other_bridge / "class").write_text("0x060400\n")
            (bus_devices / "0000:00:03.0").symlink_to(other_bridge)
            with self.assertRaises(RuntimeError):
                vfio.validate_iommu_group(
                    "0000:01:00.0",
                    ["0000:00:03.0", "0000:01:00.0", "0000:01:00.1"],
                    sys_root=sys_root,
                )

    def test_non_bridge_device_on_a_different_slot_is_still_refused(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sys_root = Path(td)
            pci_root, bus_devices = self._stage_tree(sys_root)
            other = pci_root / "0000:02:00.0"
            other.mkdir()
            (other / "class").write_text("0x020000\n")  # Ethernet controller, not a bridge
            (bus_devices / "0000:02:00.0").symlink_to(other)
            with self.assertRaises(RuntimeError):
                vfio.validate_iommu_group(
                    "0000:01:00.0",
                    ["0000:00:01.0", "0000:01:00.0", "0000:02:00.0"],
                    sys_root=sys_root,
                )

    def test_parent_bridge_with_missing_class_file_is_refused(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sys_root = Path(td)
            pci_root, _ = self._stage_tree(sys_root)
            (pci_root / "0000:00:01.0" / "class").unlink()
            with self.assertRaises(RuntimeError):
                vfio.validate_iommu_group(
                    "0000:01:00.0",
                    ["0000:00:01.0", "0000:01:00.0", "0000:01:00.1"],
                    sys_root=sys_root,
                )

    def test_parent_bridge_with_malformed_class_file_is_refused(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sys_root = Path(td)
            pci_root, _ = self._stage_tree(sys_root)
            (pci_root / "0000:00:01.0" / "class").write_text("not-a-hex-value\n")
            with self.assertRaises(RuntimeError):
                vfio.validate_iommu_group(
                    "0000:01:00.0",
                    ["0000:00:01.0", "0000:01:00.0", "0000:01:00.1"],
                    sys_root=sys_root,
                )

    def test_parent_device_whose_class_is_not_a_bridge_is_refused(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sys_root = Path(td)
            pci_root, _ = self._stage_tree(sys_root)
            # Host bridge (0x0600), not a PCI-to-PCI bridge (0x0604) -- same parent BDF,
            # wrong class.
            (pci_root / "0000:00:01.0" / "class").write_text("0x060000\n")
            with self.assertRaises(RuntimeError):
                vfio.validate_iommu_group(
                    "0000:01:00.0",
                    ["0000:00:01.0", "0000:01:00.0", "0000:01:00.1"],
                    sys_root=sys_root,
                )

    def test_parent_bridge_bound_to_a_non_pcieport_driver_is_refused(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sys_root = Path(td)
            pci_root, _ = self._stage_tree(sys_root)
            other_driver_dir = sys_root / "bus/pci/drivers/some_other_driver"
            other_driver_dir.mkdir(parents=True)
            (pci_root / "0000:00:01.0" / "driver").symlink_to(other_driver_dir)
            with self.assertRaises(RuntimeError):
                vfio.validate_iommu_group(
                    "0000:01:00.0",
                    ["0000:00:01.0", "0000:01:00.0", "0000:01:00.1"],
                    sys_root=sys_root,
                )

    def test_parent_bridge_bound_to_pcieport_is_accepted(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sys_root = Path(td)
            pci_root, _ = self._stage_tree(sys_root)
            pcieport_dir = sys_root / "bus/pci/drivers/pcieport"
            pcieport_dir.mkdir(parents=True)
            (pci_root / "0000:00:01.0" / "driver").symlink_to(pcieport_dir)
            result = vfio.validate_iommu_group(
                "0000:01:00.0",
                ["0000:00:01.0", "0000:01:00.0", "0000:01:00.1"],
                sys_root=sys_root,
            )
            self.assertEqual(result, ["0000:00:01.0", "0000:01:00.0", "0000:01:00.1"])

    def test_unreadable_class_file_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sys_root = Path(td)
            # No /class file and no parent symlink staged for 0000:00:01.0 at all:
            # pci_class() and parent_bdf() both return None, which must NOT be mistaken
            # for an accepted bridge.
            with self.assertRaises(RuntimeError):
                vfio.validate_iommu_group(
                    "0000:01:00.0",
                    ["0000:00:01.0", "0000:01:00.0"],
                    sys_root=sys_root,
                )


class GuestCpuTests(unittest.TestCase):
    """The guest must clamp its physical address width to the host IOMMU aperture.

    With `host-phys-bits=on` alone, q35 places the GPU's 64-bit BARs far above the window a
    39-bit DMAR advertises and every BAR map fails with `VFIO_MAP_DMA ... EINVAL`.
    """

    def test_default_clamps_phys_bits_to_iommu_width(self) -> None:
        with mock.patch.dict(os.environ, {}, clear=False):
            os.environ.pop("NV_RS_VM_CPU", None)
            self.assertEqual(
                vfio.guest_cpu(), "host,host-phys-bits=on,host-phys-bits-limit=39"
            )

    def test_phys_bits_alone_is_not_the_default(self) -> None:
        # phys-bits=39 only warns about the mismatch; it does not move the 64-bit hole.
        self.assertNotEqual(vfio.DEFAULT_GUEST_CPU, "host,phys-bits=39")

    def test_env_override_is_honoured(self) -> None:
        with mock.patch.dict(os.environ, {"NV_RS_VM_CPU": "host,phys-bits=39"}, clear=False):
            self.assertEqual(vfio.guest_cpu(), "host,phys-bits=39")

    def test_eight_gpu_window_expands_phys_bits_limit(self) -> None:
        with mock.patch.dict(os.environ, {}, clear=False):
            os.environ.pop("NV_RS_VM_CPU", None)
            # 8 GPUs: 16 GiB RAM + 512 GiB 64-bit PCI hole cannot fit in 39 bits (512 GiB).
            self.assertEqual(
                vfio.guest_cpu(ram_mb=16384, hole64_gb=512),
                "host,host-phys-bits=on,host-phys-bits-limit=40",
            )


class Hole64Tests(unittest.TestCase):
    """The 64-bit PCI hole must hold every BAR of the passed-through GPUs, naturally aligned."""

    @staticmethod
    def _sysfs(td: str, bars: dict[str, list[int]]) -> str:
        for bdf, sizes in bars.items():
            d = Path(td) / bdf
            d.mkdir()
            lines, base = [], 0x2000000000
            for size in sizes:
                lines.append("0x0000000000000000 0x0000000000000000 0x0000000000000000" if size == 0 else
                             f"0x{base:016x} 0x{base + size - 1:016x} 0x000000000014220c")
                base += size
            (d / "resource").write_text("\n".join(lines + ["0x0 0x0 0x0"] * (13 - len(lines))) + "\n")
        return td

    def test_small_bars_keep_64g_per_gpu(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = self._sysfs(td, {"0000:01:00.0": [16 << 20, 256 << 20, 0, 32 << 20]})
            self.assertEqual(vfio.hole64_gb_for(["0000:01:00.0"], sysfs=root), 64)
            self.assertEqual(vfio.hole64_gb_for([], sysfs=root), 64)

    def test_gb202_server_edition_128g_bar1(self) -> None:
        # RTX PRO 6000 Blackwell Server Edition: 64-bit BAR0 64 MiB, BAR1 128 GiB, BAR3 32 MiB.
        bars = [64 << 20, 0, 128 << 30, 0, 32 << 20]
        with tempfile.TemporaryDirectory() as td:
            root = self._sysfs(td, {"0000:b8:00.0": bars, "0000:15:00.0": bars})
            self.assertEqual(vfio.hole64_gb_for(["0000:b8:00.0"], sysfs=root), 512)
            self.assertEqual(vfio.hole64_gb_for(["0000:b8:00.0", "0000:15:00.0"], sysfs=root), 1024)

    def test_pcie_switch_only_for_bars_up_to_64g(self) -> None:
        # SeaBIOS misplaces a 128 GiB BAR behind the virtual x3130 switch ("can't claim; no compatible
        # bridge window"), so GPUs with a BAR larger than 64 GiB get their own root ports.
        small = [16 << 20, 0, 16 << 30, 0, 32 << 20]
        gb202 = [64 << 20, 0, 128 << 30, 0, 32 << 20]
        a100 = [16 << 20, 0, 64 << 30, 0, 32 << 20]
        with tempfile.TemporaryDirectory() as td:
            root = self._sysfs(td, {"0000:01:00.0": small, "0000:02:00.0": small,
                                    "0000:15:00.0": gb202, "0000:b8:00.0": gb202,
                                    "0000:81:00.0": a100, "0000:82:00.0": a100})
            self.assertTrue(vfio.use_pcie_switch(["0000:81:00.0", "0000:82:00.0"], sysfs=root))
            self.assertTrue(vfio.use_pcie_switch(["0000:01:00.0", "0000:02:00.0"], sysfs=root))
            self.assertFalse(vfio.use_pcie_switch(["0000:15:00.0", "0000:b8:00.0"], sysfs=root))
            self.assertFalse(vfio.use_pcie_switch(["0000:01:00.0", "0000:b8:00.0"], sysfs=root))
            self.assertFalse(vfio.use_pcie_switch(["0000:01:00.0"], sysfs=root))
            self.assertTrue(vfio.use_pcie_switch(["0000:01:00.0", "0000:09:00.0"], sysfs=root))

    def test_unreadable_resource_falls_back(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            self.assertEqual(vfio.hole64_gb_for(["0000:02:00.0", "0000:03:00.0"], sysfs=td), 128)
            bad = Path(td) / "0000:04:00.0"
            bad.mkdir()
            (bad / "resource").write_text("0x2000000000\nnot-hex 0x0 0x0\n")
            self.assertEqual(vfio.hole64_gb_for(["0000:04:00.0"], sysfs=td), 64)


class HostApertureTests(unittest.TestCase):
    """The guest address width must fit the host IOMMU aperture, checked before any vfio handoff."""

    @staticmethod
    def _dmar(td: str, caps: list[str]) -> str:
        for i, cap in enumerate(caps):
            d = Path(td, f"dmar{i}", "intel-iommu")
            d.mkdir(parents=True)
            (d / "cap").write_text(f"{cap}\n")
        return td

    def test_aperture_is_smallest_mgaw(self) -> None:
        # MGAW is cap bits 21:16, plus one. 0xd2008c40660462 -> 39 bits; 0xf9ed008cee780c66 -> 57 bits.
        with tempfile.TemporaryDirectory() as td:
            self.assertEqual(vfio.host_iommu_aperture_bits(sys_class=self._dmar(td, ["f9ed008cee780c66"])), 57)
        with tempfile.TemporaryDirectory() as td:
            root = self._dmar(td, ["f9ed008cee780c66", "d2008c40660462"])
            self.assertEqual(vfio.host_iommu_aperture_bits(sys_class=root), 39)

    def test_no_intel_iommu_is_unknown(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            self.assertIsNone(vfio.host_iommu_aperture_bits(sys_class=td))
            Path(td, "ivhd0", "amd-iommu").mkdir(parents=True)
            self.assertIsNone(vfio.host_iommu_aperture_bits(sys_class=td))
            self.assertIsNone(vfio.host_iommu_aperture_bits(sys_class=self._dmar(td, ["not-hex"])))

    def test_check_refuses_guest_wider_than_aperture(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = self._dmar(td, ["d2008c40660462"])
            vfio.check_host_aperture(39, sys_class=root)
            with self.assertRaisesRegex(RuntimeError, "40-bit.*39-bit"):
                vfio.check_host_aperture(40, sys_class=root)
        with tempfile.TemporaryDirectory() as td:
            vfio.check_host_aperture(57, sys_class=td)

    @staticmethod
    def _sysfs(td: str, units: dict[str, str], owners: dict[str, str]) -> tuple[str, str]:
        """Fake /sys: class/iommu/<unit> -> devices/virtual/iommu/<unit>, bus/pci/devices/<bdf>/iommu -> unit."""
        virt = Path(td, "devices/virtual/iommu")
        cls = Path(td, "class/iommu")
        pci = Path(td, "bus/pci/devices")
        cls.mkdir(parents=True)
        for unit, cap in units.items():
            sub = "intel-iommu" if unit.startswith("dmar") else "amd-iommu"
            (virt / unit / sub).mkdir(parents=True)
            if cap:
                (virt / unit / sub / "cap").write_text(f"{cap}\n")
            (cls / unit).symlink_to(Path(f"../../devices/virtual/iommu/{unit}"), target_is_directory=True)
        for bdf, unit in owners.items():
            (pci / bdf).mkdir(parents=True)
            if unit:
                (pci / bdf / "iommu").symlink_to(
                    Path(f"../../../../devices/virtual/iommu/{unit}"), target_is_directory=True)
        return str(cls), str(pci)

    def test_unused_narrow_unit_does_not_constrain(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            cls, pci = self._sysfs(td, {"dmar0": "d2008c40660462", "dmar1": "d2008c406f0462"},
                                   {"0000:b3:00.0": "dmar1"})
            self.assertEqual(vfio.host_iommu_aperture_bits(["0000:b3:00.0"], sys_class=cls, sysfs=pci), 48)
            vfio.check_host_aperture(40, ["0000:b3:00.0"], sys_class=cls, sysfs=pci)

    def test_gpus_on_two_units_take_their_minimum(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            cls, pci = self._sysfs(
                td, {"dmar0": "d2008c40660462", "dmar1": "d2008c406f0462", "dmar2": "f9ed008cee780c66"},
                {"0000:b3:00.0": "dmar1", "0000:ca:00.0": "dmar2"})
            bdfs = ["0000:b3:00.0", "0000:ca:00.0"]
            self.assertEqual(vfio.host_iommu_aperture_bits(bdfs, sys_class=cls, sysfs=pci), 48)

    def test_device_without_iommu_link_uses_all_units(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            cls, pci = self._sysfs(td, {"dmar0": "d2008c40660462", "dmar1": "d2008c406f0462"},
                                   {"0000:b3:00.0": "dmar1", "0000:ca:00.0": ""})
            self.assertEqual(vfio.host_iommu_aperture_bits(["0000:ca:00.0"], sys_class=cls, sysfs=pci), 39)
            bdfs = ["0000:b3:00.0", "0000:ca:00.0"]
            self.assertEqual(vfio.host_iommu_aperture_bits(bdfs, sys_class=cls, sysfs=pci), 39)

    def test_amd_owned_gpu_is_unknown(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            cls, pci = self._sysfs(td, {"ivhd0": ""}, {"0000:41:00.0": "ivhd0"})
            self.assertIsNone(vfio.host_iommu_aperture_bits(["0000:41:00.0"], sys_class=cls, sysfs=pci))


class BuildQemuCmdTests(unittest.TestCase):
    """QEMU argument assembly is pure, so its shape can be asserted without a GPU."""

    def setUp(self) -> None:
        patcher = mock.patch.dict(os.environ, {}, clear=False)
        patcher.start()
        self.addCleanup(patcher.stop)
        os.environ.pop("NV_RS_VM_CPU", None)

    def _cmd(self, bdfs: list[str], **overrides) -> list[str]:
        kwargs = dict(
            ram_mb=4096,
            hole64_gb=64,
            root=Path("/repo"),
            extra_args=[],
            vmlinuz=Path("/repo/target/vm/vmlinuz"),
            initramfs=Path("/repo/target/vm-vfio/initramfs.cpio.gz"),
        )
        kwargs.update(overrides)
        return vfio.build_qemu_cmd(bdfs, **kwargs)

    def test_pass_audio_attaches_multifunction_hda_sibling(self) -> None:
        cmd = self._cmd(
            ["0000:2b:00.0"],
            rombar_off=True,
            companions={"0000:2b:00.0": ["0000:2b:00.1"]},
        )
        self.assertIn(
            "vfio-pci,host=0000:2b:00.0,bus=rp0,addr=0x00.0,multifunction=on,rombar=0",
            cmd,
        )
        self.assertIn("vfio-pci,host=0000:2b:00.1,bus=rp0,addr=0x00.1", cmd)

    def test_cpu_is_the_iommu_clamped_model(self) -> None:
        cmd = self._cmd(["0000:01:00.0"])
        cpu = cmd[cmd.index("-cpu") + 1]
        self.assertEqual(cpu, vfio.DEFAULT_GUEST_CPU)
        self.assertIn("host-phys-bits-limit=39", cpu)

    def test_repo_export_is_always_read_only(self) -> None:
        (arg,) = [x for x in self._cmd(["0000:01:00.0"]) if x.startswith("local,") and "mount_tag=repo," in x + ","]
        self.assertIn(",readonly=on", arg)

    def test_guest_mounts_repo_read_only(self) -> None:
        for driver in ("rust", "stock"):
            init = render_init(self, driver)
            self.assertRegex(init, r"(?m)^mount -t 9p .*\bro,msize=1048576 repo /repo\b")
            self.assertNotIn("repo_rw", init)

    def test_the_generated_init_is_valid_shell_for_both_drivers(self) -> None:
        for driver in ("rust", "stock"):
            p = Path(tempfile.mkdtemp())
            self.addCleanup(shutil.rmtree, p, True)
            (p / "init").write_text(render_init(self, driver, 'echo "$GPU_BDF"'))
            r = subprocess.run(["sh", "-n", str(p / "init")], capture_output=True, text=True, timeout=30)
            self.assertEqual((r.returncode, r.stderr), (0, ""), driver)

    @staticmethod
    def _fake_bzimage(release: str) -> bytes:
        buf = bytearray(0x300)
        buf[0x202:0x206] = b"HdrS"
        ver_off = 0x240  # >= 0x210, encoded as offset from 0x200
        buf[0x20E:0x210] = (ver_off - 0x200).to_bytes(2, "little")
        raw = f"{release} (test@host) #1 SMP".encode("ascii") + b"\x00"
        buf[ver_off:ver_off + len(raw)] = raw
        return bytes(buf)

    def test_stage_guest_kernel_prefers_host_images_over_the_staged_file(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            kver = "6.12.0-test"
            staged = root / "target/vm/vmlinuz"
            staged.parent.mkdir(parents=True)
            boot_dir, usr_mod, lib_mod = root / "boot", root / "usr/lib/modules", root / "lib/modules"
            dst = root / "out-vmlinuz"

            def stage() -> Path:
                return vfio.stage_guest_kernel(kver, dst, staged=staged, boot_dir=boot_dir,
                                               usr_modules=usr_mod, lib_modules=lib_mod)

            # No host image: a missing, stale, non-bzImage or FIFO staged file is rejected without blocking.
            for content in (None, self._fake_bzimage("6.11.0-old"), b"not-a-bzimage"):
                if content is not None:
                    staged.write_bytes(content)
                with self.assertRaises(FileNotFoundError):
                    stage()
            staged.unlink()
            os.mkfifo(staged)
            with self.assertRaises(FileNotFoundError):
                stage()
            staged.unlink()

            # No host image: the matching staged image is copied whole (including bytes past 64 KiB).
            matching = self._fake_bzimage(kver) + (b"K" * 70000)
            staged.write_bytes(matching)
            self.assertEqual(stage(), staged)
            self.assertEqual(dst.read_bytes(), matching)

            # Each host path beats the matching staged image; /boot beats /usr/lib beats /lib.
            for host, content in ((lib_mod / kver / "vmlinuz", b"libmod"), (usr_mod / kver / "vmlinuz", b"usrmod"),
                                  (boot_dir / f"vmlinuz-{kver}", b"boot")):
                host.parent.mkdir(parents=True, exist_ok=True)
                host.write_bytes(content)
                self.assertEqual(stage(), host)
                self.assertEqual(dst.read_bytes(), content)

    def test_build_initramfs_stages_the_kernel_through_stage_guest_kernel(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            staged = root / "target/vm/vmlinuz"
            staged.parent.mkdir(parents=True)
            expected_kernel = self._fake_bzimage(os.uname().release) + (b"K" * 70000)
            staged.write_bytes(expected_kernel)
            work = root / "work"
            work.mkdir()
            ko = root / "nvidia_rs.ko"
            ko.write_bytes(b"KO")
            ko.with_name(vfio.RUST_HELPER_KO).write_bytes(b"HELPER")
            with mock.patch.object(vfio, "ROOT", root), mock.patch.object(vfio, "sh"), \
                    mock.patch.object(vfio, "_host_guest_kernel", return_value=None), \
                    mock.patch.object(vfio, "stage_busybox"), \
                    mock.patch.object(vfio.shutil, "copy2"), \
                    mock.patch.object(vfio.shutil, "which", lambda n: "/usr/bin/" + n), \
                    mock.patch.object(vfio, "resolve_host_kmod_kind", lambda *a, **k: ("builtin", None)):
                vfio.build_initramfs("true", "", "rust", work, work / "i.gz", work / "vmlinuz", rust_ko=ko)
            self.assertEqual((work / "vmlinuz").read_bytes(), expected_kernel)
            self.assertEqual((work / "root/kmods/nvidia_rs.ko").read_bytes(), b"KO")
            self.assertEqual((work / "root/kmods" / vfio.RUST_HELPER_KO).read_bytes(), b"HELPER")

    def test_stage_guest_kernel_copies_same_descriptor_across_atomic_replace(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            kver = "6.12.0-test"
            staged = root / "target/vm/vmlinuz"
            staged.parent.mkdir(parents=True)
            original = self._fake_bzimage(kver) + (b"A" * 70000)
            replacement = self._fake_bzimage("6.11.0-other") + (b"B" * 70000)
            staged.write_bytes(original)
            dst = root / "out-vmlinuz"

            real_parse = vfio._vmlinuz_release_from_header

            def replace_after_check(hdr: bytes):
                res = real_parse(hdr)
                tmp = staged.with_suffix(".new")
                tmp.write_bytes(replacement)
                os.replace(tmp, staged)
                return res

            with mock.patch.object(vfio, "_vmlinuz_release_from_header", side_effect=replace_after_check):
                picked = vfio.stage_guest_kernel(kver, dst, staged=staged, boot_dir=root / "boot",
                                                 usr_modules=root / "u", lib_modules=root / "l")
            self.assertEqual(picked, staged)
            self.assertEqual(dst.read_bytes(), original)

    def test_explicit_cpu_wins(self) -> None:
        cmd = self._cmd(["0000:01:00.0"], cpu="host,host-phys-bits=on")
        self.assertEqual(cmd[cmd.index("-cpu") + 1], "host,host-phys-bits=on")

    def test_single_gpu_gets_root_port_without_pcie_switch(self) -> None:
        cmd = self._cmd(["0000:01:00.0"])
        self.assertIn("vfio-pci,host=0000:01:00.0,bus=rp0", cmd)
        self.assertNotIn("x3130-upstream", " ".join(cmd))

    def test_multi_gpu_gets_common_pcie_switch(self) -> None:
        cmd = self._cmd(["0000:b2:00.0", "0000:b3:00.0"], hole64_gb=128)
        joined = " ".join(cmd)
        self.assertIn("x3130-upstream,id=sw_up,bus=rp0", joined)
        self.assertIn("vfio-pci,host=0000:b2:00.0,bus=sw_dn0", joined)
        self.assertIn("vfio-pci,host=0000:b3:00.0,bus=sw_dn1", joined)
        self.assertIn("q35-pcihost.pci-hole64-size=128G", joined)

    def test_multi_gpu_without_switch_gets_one_root_port_each(self) -> None:
        cmd = self._cmd(["0000:15:00.0", "0000:b8:00.0"], hole64_gb=1024, pcie_switch=False)
        joined = " ".join(cmd)
        self.assertNotIn("x3130-upstream", joined)
        self.assertIn("pcie-root-port,id=rp0,slot=1,chassis=1", joined)
        self.assertIn("pcie-root-port,id=rp1,slot=2,chassis=2", joined)
        self.assertIn("vfio-pci,host=0000:15:00.0,bus=rp0", joined)
        self.assertIn("vfio-pci,host=0000:b8:00.0,bus=rp1", joined)

    def test_boot_artifacts_and_mounts_are_wired(self) -> None:
        joined = " ".join(self._cmd(["0000:01:00.0"]))
        self.assertIn("-kernel /repo/target/vm/vmlinuz", joined)
        self.assertIn("-initrd /repo/target/vm-vfio/initramfs.cpio.gz", joined)
        self.assertIn("console=ttyS0 rdinit=/init panic=-1 nokaslr pci=realloc", joined)
        self.assertIn("local,path=/repo,mount_tag=repo", joined)
        self.assertIn("local,path=/usr,mount_tag=hostusr", joined)

    def test_extra_args_are_appended_before_kernel(self) -> None:
        cmd = self._cmd(
            ["0000:01:00.0"], extra_args=["-drive", "file=/dev/x,format=raw,if=virtio"]
        )
        self.assertLess(cmd.index("-drive"), cmd.index("-kernel"))

    def test_acpi_pr3_and_companions_wire_root_port_and_multifunction(self) -> None:
        ssdt = Path("/nonexistent/test-pr3.aml")  # only spelled into the command line, never created
        cmd = self._cmd(
            ["0000:01:00.0"],
            acpi_ssdt=ssdt,
            companions={"0000:01:00.0": ["0000:01:00.1"]},
        )
        joined = " ".join(cmd)
        self.assertIn(f"-acpitable file={ssdt}", joined)
        self.assertIn("pcie-root-port,id=rp0,slot=1,chassis=1,bus=pcie.0,addr=1c.0", joined)
        self.assertIn("vfio-pci,host=0000:01:00.0,bus=rp0,addr=0x00.0,multifunction=on", joined)
        self.assertIn("vfio-pci,host=0000:01:00.1,bus=rp0,addr=0x00.1", joined)


class AcpiPr3AndStockKmodsTests(unittest.TestCase):
    def test_pr3_ssdt_aml_has_valid_checksum_and_methods(self) -> None:
        import struct

        aml = vfio.build_pr3_ssdt_aml(root_port_dev=0x1C, root_port_fn=0)
        sig, length, rev, _csum, oem_id, oem_tid, _rev, cid, _crev = struct.unpack_from(
            "<4sIBB6s8sI4sI", aml, 0
        )
        self.assertEqual(sig, b"SSDT")
        self.assertEqual(length, len(aml))
        self.assertEqual(rev, 2)
        self.assertEqual(oem_id, b"NVRS  ")
        self.assertEqual(oem_tid, b"NVRSPR3 ")
        self.assertEqual(cid, b"NVRS")
        self.assertEqual(sum(aml) & 0xFF, 0)
        for token in (b"SE0_", b"PR3P", b"PSTA", b"_PR0", b"_PR3", b"_S0W", b"_DSW", b"_STA", b"_ON_", b"_OFF"):
            self.assertIn(token, aml)

    def test_companion_bdfs_for_returns_non_gpu_siblings(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sys_root = Path(td)
            iommu = sys_root / "bus/pci/devices/0000:01:00.0/iommu_group/devices"
            iommu.mkdir(parents=True)
            (iommu / "0000:01:00.0").mkdir()
            (iommu / "0000:01:00.1").mkdir()
            self.assertEqual(
                vfio.companion_bdfs_for("0000:01:00.0", sys_root=sys_root),
                ["0000:01:00.1"],
            )

    def test_stage_stock_modules_decompresses_and_records_hashes(self) -> None:
        import hashlib
        with tempfile.TemporaryDirectory() as td:
            src_dir = Path(td) / "src"
            dst_dir = Path(td) / "dst"
            src_dir.mkdir()
            with gzip.open(src_dir / "nvidia.ko.gz", "wb") as gz:
                gz.write(b"NVKO")
            with gzip.open(src_dir / "nvidia-uvm.ko.gz", "wb") as gz:
                gz.write(b"UVMKO")
            with mock.patch.object(vfio, "module_version", lambda ko: "580.1"):
                rec = vfio.stage_stock_modules(src_dir, "x", dst_dir)
            self.assertEqual((dst_dir / "nvidia.ko").read_bytes(), b"NVKO")
            self.assertEqual((dst_dir / "nvidia-uvm.ko").read_bytes(), b"UVMKO")
            self.assertEqual(rec, {"source": "override", "dir": str(src_dir), "version": "580.1",
                                   "uvm_staged": True, "uvm_loaded": None,
                                   "modules": {"nvidia.ko": hashlib.sha256(b"NVKO").hexdigest(),
                                               "nvidia-uvm.ko": hashlib.sha256(b"UVMKO").hexdigest()}})
    def test_unreadable_staged_stock_module_is_refused(self) -> None:
        real_hash = vfio.file_sha256
        for name in ("nvidia.ko", "nvidia-uvm.ko"):
            with self.subTest(name=name), tempfile.TemporaryDirectory() as td:
                src = Path(td) / "src"
                src.mkdir()
                (src / "nvidia.ko").write_bytes(b"NV")
                (src / "nvidia-uvm.ko").write_bytes(b"UVM")
                with mock.patch.object(vfio, "module_version", return_value="580.1"), \
                        mock.patch.object(vfio, "file_sha256", side_effect=lambda p: None if Path(p).name == name else real_hash(p)):
                    with self.assertRaisesRegex(ValueError, re.escape(name) + ": cannot hash staged stock module"):
                        vfio.stage_stock_modules(src, "x", Path(td) / "dst")

    def test_stage_stock_modules_requires_nvidia_ko_and_never_falls_back_from_an_override(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            src_dir = Path(td) / "src"
            src_dir.mkdir()
            (src_dir / "nvidia-uvm.ko").write_bytes(b"UVMKO")
            with self.assertRaises(ValueError):
                vfio.stage_stock_modules(src_dir, "x", Path(td) / "dst")
            with self.assertRaises(ValueError):
                vfio.stage_stock_modules(Path(td) / "missing", "x", Path(td) / "dst")
    def test_slot_devices_keep_host_function_numbers(self) -> None:
        args = vfio.vfio_slot_device_args("0000:01:00.0", ["0000:01:00.1"], "rp0")
        self.assertIn("addr=0x00.0,multifunction=on", args[1])
        self.assertIn("addr=0x00.1", args[3])
        self.assertNotIn("multifunction", args[3])
        # Nonzero-function target with a function-0 companion: no address collision.
        args = vfio.vfio_slot_device_args("0000:01:00.1", ["0000:01:00.0"], "rp0")
        self.assertIn("host=0000:01:00.1,bus=rp0,addr=0x00.1", args[1])
        self.assertIn("host=0000:01:00.0,bus=rp0,addr=0x00.0,multifunction=on", args[3])
        with self.assertRaises(ValueError):
            vfio.vfio_slot_device_args("0000:01:00.1", ["0000:01:00.2"], "rp0")

    def test_each_run_gets_a_fresh_private_directory_outside_the_checkout(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            d = Path(td) / "a/run"
            (Path(td) / "a").mkdir()
            self.assertEqual(vfio.make_out_dir(str(d), "t"), d)
            self.assertEqual(d.stat().st_mode & 0o777, 0o700)
            with self.assertRaises(ValueError):
                vfio.make_out_dir(str(d), "t")
            a, b = vfio.make_out_dir(None, "t"), vfio.make_out_dir(None, "t")
            self.assertNotEqual(a, b)
            self.assertEqual(a.parent, Path("/var/tmp") if Path("/var/tmp").is_dir() else Path(tempfile.gettempdir()))
            self.assertEqual(a.stat().st_mode & 0o777, 0o700)
            for x in (a, b):
                x.rmdir()
        import inspect
        self.assertNotIn('"reports/vfio-guest-', inspect.getsource(vfio._main))

    def test_streaming_does_not_forward_host_stdin(self) -> None:
        with tempfile.TemporaryDirectory() as td, tempfile.TemporaryFile() as inherited:
            inherited.write(b"host input must not reach the guest")
            inherited.seek(0)
            real_popen = subprocess.Popen

            def popen_with_host_input(*args, **kwargs):
                # Model a caller with readable stdin without changing the test process's fd 0.
                kwargs.setdefault("stdin", inherited)
                return real_popen(*args, **kwargs)

            log = Path(td) / "serial.log"
            cmd = [sys.executable, "-c", "import sys; print(repr(sys.stdin.buffer.read()))"]
            with mock.patch.object(vfio.subprocess, "Popen", side_effect=popen_with_host_input):
                out, rc, timed_out = vfio.run_qemu_streaming(cmd, log, 5.0)
            self.assertEqual((rc, timed_out), (0, False))
            self.assertEqual(out, "b''\n")
            self.assertEqual(log.read_text(), out)

    def test_stream_log_is_created_exclusively(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            log = Path(td) / "s.log"
            vfio.run_qemu_streaming([sys.executable, "-c", "print('new')"], log, 5.0)
            self.assertEqual(log.read_text().strip(), "new")
            self.assertEqual(log.stat().st_mode & 0o777, 0o600)
            with self.assertRaises(FileExistsError):
                vfio.run_qemu_streaming([sys.executable, "-c", "print('again')"], log, 5.0)
            self.assertEqual(log.read_text().strip(), "new")
    def test_stage_stock_modules_refuses_linked_module(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            (p / "secret").write_bytes(b"not a module")
            src = p / "src"
            src.mkdir()
            (src / "nvidia.ko").symlink_to(p / "secret")
            with self.assertRaises(ValueError):
                vfio.stage_stock_modules(src, "x", p / "dst")
            self.assertFalse((p / "dst/nvidia.ko").exists())
    def test_log_digest_binds_exact_log_bytes(self) -> None:
        import hashlib
        with tempfile.TemporaryDirectory() as td:
            log = Path(td) / "s.log"
            d = hashlib.sha256()
            vfio.run_qemu_streaming([sys.executable, "-c", "print('a'); print('b')"], log, 5.0, digest=d)
            self.assertEqual(d.hexdigest(), hashlib.sha256(log.read_bytes()).hexdigest())

    def test_streaming_timeout_must_be_finite_and_positive(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            for bad in (float("nan"), float("inf"), 0, -1):
                with self.assertRaises(ValueError):
                    vfio.run_qemu_streaming([sys.executable, "-c", "pass"], Path(td) / "t.log", bad)

    # ---- report/log lifecycle (state table in the PR body) ----
    def _report(self, p: Path) -> dict:
        import json
        return json.loads(p.read_text())

    def test_lock_pci_excludes_across_processes_and_creates_nothing(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sysroot = Path(td)
            dev = sysroot / "bus/pci/devices/0000:00:00.0"
            dev.mkdir(parents=True)
            fd = vfio.lock_pci("0000:00:00.0", sysroot)
            code = ("import sys; sys.path.insert(0, %r); import run_vfio_guest as v; from pathlib import Path\n"
                    "try:\n v.lock_pci('0000:00:00.0', Path(%r)); print('GOT')\n"
                    "except ValueError as e: print('REFUSED')\n") % (str(ROOT / "tools/vm"), str(sysroot))
            r = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True)
            self.assertEqual(r.stdout.strip(), "REFUSED", r.stderr)
            self.assertEqual(sorted(x.name for x in dev.iterdir()), [])  # nothing created
            os.close(fd)
            r = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True)
            self.assertEqual(r.stdout.strip(), "GOT", r.stderr)
            with self.assertRaises(ValueError):
                vfio.lock_pci("0000:ff:00.0", sysroot)

    def test_lock_pci_refuses_a_second_holder_of_the_same_device(self) -> None:
        with tempfile.TemporaryDirectory() as td:  # a synthetic sysfs: the real PCI devices' locks are never taken
            sysroot = Path(td)
            (sysroot / "bus/pci/devices/0000:00:00.0").mkdir(parents=True)
            fd = vfio.lock_pci("0000:00:00.0", sysroot)
            try:
                with self.assertRaises(ValueError):
                    vfio.lock_pci("0000:00:00.0", sysroot)
            finally:
                os.close(fd)

    def test_pci_lock_survives_redirected_standard_descriptors(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            device = root / "bus/pci/devices/0000:00:00.0"
            device.mkdir(parents=True)
            # Close stdio only in a disposable subprocess, never in the test runner.
            for closed in (0, 1, 2):
                with self.subTest(closed=closed):
                    log = root / f"serial-{closed}.log"
                    code = (
                        "import os, sys; sys.path.insert(0, sys.argv[1]); "
                        "import run_vfio_guest as v; from pathlib import Path; "
                        "os.close(int(sys.argv[2])); "
                        "fd = v.lock_pci('0000:00:00.0', Path(sys.argv[3])); "
                        "child = 'import os,sys; print(os.fstat(int(sys.argv[1])).st_ino)'; "
                        "out, rc, timed = v.run_qemu_streaming("
                        "[sys.executable, '-c', child, str(fd)], Path(sys.argv[4]), 5, pass_fds=[fd]); "
                        "assert (rc, timed) == (0, False); "
                        "assert out.strip() == str(os.stat(Path(sys.argv[3]) / 'bus/pci/devices/0000:00:00.0').st_ino); "
                        "assert fd >= 3 and not os.get_inheritable(fd); os.close(fd)"
                    )
                    result = subprocess.run(
                        [sys.executable, "-c", code, str(ROOT / "tools/vm"),
                         str(closed), td, str(log)], capture_output=True, timeout=15,
                    )
                    self.assertEqual(result.returncode, 0, (result.stderr, log.read_text()))

    def test_qemu_inherits_the_lock_after_the_runner_is_killed(self) -> None:
        import time as _t
        with tempfile.TemporaryDirectory() as td:
            sysroot = Path(td)
            pidf = Path(td) / "pid"
            (sysroot / "bus/pci/devices/0000:00:00.0").mkdir(parents=True)
            stub = ("import os, time; open(%r, 'w').write(str(os.getpid())); print(1, flush=True); time.sleep(30)"
                    % str(pidf))
            code = ("import sys; sys.path.insert(0, %r); import run_vfio_guest as v; from pathlib import Path\n"
                    "fd = v.lock_pci('0000:00:00.0', Path(%r))\n"
                    "v.run_qemu_streaming([sys.executable, '-c', %r], Path(%r), 60, pass_fds=[fd])\n"
                    ) % (str(ROOT / "tools/vm"), td, stub, str(Path(td) / "l.log"))
            runner = subprocess.Popen([sys.executable, "-c", code])
            child = None
            try:
                for _ in range(100):
                    if pidf.exists() and pidf.read_text():
                        child = int(pidf.read_text())
                        break
                    _t.sleep(0.1)
                self.assertIsNotNone(child)
                runner.kill()  # SIGKILL: no cleanup runs
                runner.wait()
                with self.assertRaises(ValueError):  # the child still holds the device
                    vfio.lock_pci("0000:00:00.0", sysroot)
            finally:
                runner.kill()  # always: a runner that never got ready must not be left running either
                runner.wait()
                if child:
                    os.kill(child, 9)

    def test_lifecycle_publishes_the_final_state_atomically(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            rep = Path(td) / "r.json"
            vfio.publish_json(rep, {"state": "started"})
            self.assertEqual(rep.stat().st_mode & 0o777, 0o600)
            seen = []
            def ok():
                seen.append(self._report(rep))
                return {"passed": True}
            final = vfio.run_lifecycle(rep, "id1", {"driver": "rust"}, ok)
            self.assertEqual(seen[0]["state"], "started")
            self.assertEqual((self._report(rep)["state"], final["passed"], final["bindings"]), ("passed", True, []))
            vfio.run_lifecycle(rep, "id2", {}, lambda: {"passed": False})
            self.assertEqual((self._report(rep)["state"], self._report(rep)["run_id"]), ("failed", "id2"))
            def refuse():
                raise RuntimeError("unbind refused")
            with self.assertRaises(RuntimeError):
                vfio.run_lifecycle(rep, "id3", {}, refuse)
            r = self._report(rep)
            self.assertEqual((r["state"], r["passed"], r["error"]), ("refused", False, "unbind refused"))
            self.assertFalse(list(Path(td).glob(".r.json.*")))
    def test_validate_inputs_reports_the_first_problem_before_anything_runs(self) -> None:
        import argparse
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            sysroot = p / "sys"
            (sysroot / "bus/pci/devices/0000:01:00.0").mkdir(parents=True)
            rom = p / "rom"
            rom.write_text("rom")
            base = dict(romfile=None, extra_blk=[], home_mount=None, stock_kmods_dir=None, bdf=["0000:01:00.0"])
            (p / "bin").mkdir()
            (p / "bin/qemu-system-x86_64").write_text("#!/bin/sh\n")
            (p / "bin/qemu-system-x86_64").chmod(0o755)
            (p / "kvm").write_text("")
            def run(**kw):
                with mock.patch.dict(os.environ, {"PATH": f"{p / 'bin'}:{os.environ['PATH']}"}), \
                        mock.patch.object(vfio, "KVM_DEVICE", kw.pop("_kvm", p / "kvm")):
                    return vfio.validate_inputs(argparse.Namespace(**{**base, **kw}), sysroot)
            self.assertIsNone(run(romfile=str(rom)))
            self.assertIn("given twice", run(bdf=["0000:01:00.0", "0000:01:00.0"]))
            self.assertIn("KVM", run(_kvm=p / "no-kvm"))
            (p / "comma,dir").mkdir()
            self.assertIn("comma", run(home_mount=str(p / "comma,dir")))
            self.assertIn("--out-dir", run(out_dir=str(p / "a,b")))  # every path handed to a QEMU option, the run dir too
            (p / "a,b.img").write_text("")
            self.assertIn("comma", run(extra_blk=[str(p / "a,b.img") + ":/mnt"]))
            with mock.patch.object(vfio, "ROOT", p / "comma,repo"):
                self.assertIn("checkout path", run())
            with mock.patch.dict(os.environ, {"PATH": str(p / "nothing")}), mock.patch.object(vfio, "KVM_DEVICE", p / "kvm"):
                self.assertIn("qemu-system-x86_64", vfio.validate_inputs(argparse.Namespace(**base), sysroot))
            self.assertIn("--romfile", run(romfile=str(p / "gone")))
            self.assertIn("--romfile", run(romfile=str(p)))
            self.assertIn("--extra-blk", run(extra_blk=[str(p / "gone.img") + ":/mnt"]))
            self.assertIn("--stock-kmods-dir", run(stock_kmods_dir=str(p)))
            self.assertIn("no such PCI device", run(bdf=["0000:09:00.0"]))
            fake_root = p / "default-repo"
            fake_root.mkdir()
            with mock.patch.object(vfio, "ROOT", fake_root):
                self.assertIn("cuda-parity-suite", run(cmd=vfio.DEFAULT_GUEST_CMD))
                (fake_root / "target/hardware-hello").mkdir(parents=True)
                (fake_root / "target/hardware-hello/cuda-parity-suite").write_bytes(b"ELF")
                self.assertIn("native_hello.sm70.cubin", run(cmd=vfio.DEFAULT_GUEST_CMD))
                (fake_root / "target/hardware-hello/native_hello.sm70.cubin").write_bytes(b"CUBIN")
                self.assertIsNone(run(cmd=vfio.DEFAULT_GUEST_CMD))
                # A custom --cmd does not require the default suite or cubin.
                (fake_root / "target/hardware-hello/native_hello.sm70.cubin").unlink()
                self.assertIsNone(run(cmd="true"))
    def test_stock_module_version_comes_from_the_staged_file(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            (p / "bin").mkdir()
            fake = p / "bin/modinfo"
            fake.write_text('#!/bin/sh\n[ "$1 $2" = "-F version" ] && echo 580.178.04\n')
            fake.chmod(0o755)
            src = p / "k"
            src.mkdir()
            (src / "nvidia.ko.gz").write_bytes(gzip.compress(b"x"))
            old = os.environ["PATH"]
            os.environ["PATH"] = f"{p / 'bin'}:{old}"
            try:
                self.assertEqual(vfio.stage_stock_modules(src, "x", p / "d")["version"], "580.178.04")
                (p / "bin/modinfo").write_text("#!/bin/sh\nexit 1\n")
                self.assertIsNone(vfio.stage_stock_modules(src, "x", p / "d2")["version"])  # the runner enforces the version policy
            finally:
                os.environ["PATH"] = old
    def test_streaming_log_refuses_a_symlink(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            (p / "victim").write_text("precious")
            (p / "s.log").symlink_to(p / "victim")
            with self.assertRaises(OSError):
                vfio.run_qemu_streaming([sys.executable, "-c", "print(1)"], p / "s.log", 5.0)
            self.assertEqual((p / "victim").read_text(), "precious")
    def test_self_check_passes(self) -> None:
        r = subprocess.run([sys.executable, str(ROOT / "tools/vm/run_vfio_guest.py"), "--self-check"],
                           capture_output=True, text=True, timeout=120)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_suite_summaries_accept_whitespace_and_require_every_passed_true(self) -> None:
        text = 'noise\n{"passed": false}\n{ "passed" : true }\n{not json}\n{"other": 1}\n'
        got = vfio.parse_suite_summaries(text)
        self.assertEqual(len(got), 2)
        self.assertFalse(vfio.suites_passed(got))
        self.assertTrue(vfio.suites_passed([]))
        self.assertTrue(vfio.suites_passed([{"passed": True}, {"passed": True}]))
        self.assertFalse(vfio.suites_passed([{"passed": None}]))

    def test_suite_summaries_fail_closed_on_deeply_nested_malformed_and_nan_json(self) -> None:
        bad_lines = [
            ("ValueError", '{"passed": false, "elapsed_ms": NaN}'),
            ("ValueError", '{"pa\\u0073sed": false, "elapsed_ms": NaN}'),
            ("ValueError", '{"passed": false, "pa\\u0073sed": true}'),
            ("ValueError", '{"data": [{"passed": true}], "passed": false, "x": NaN}'),
            ("ValueError", '{"passed": true, "elapsed_ms": NaN}'),
            ("ValueError", '{"passed": true, "elapsed_ms": Infinity}'),
            ("ValueError", '{"passed": true, "elapsed_ms": -Infinity}'),
            ("ValueError", '{"passed": true, "elapsed_ms": 1e400}'),
            ("ValueError", '{"passed": true, "elapsed_ms": -1e400}'),
            ("JSONDecodeError", '{"passed": false, broken}'),
            ("JSONDecodeError", '{"pa\\u0073sed": false, broken}'),
            ("truncated", '{"passed": false, "elapsed_ms": 1.0'),
            ("truncated", '{"pa\\u0073sed": false, "elapsed_ms": 1.0'),
        ]
        for expected_err, bad_line in bad_lines:
            with self.subTest(bad_line=bad_line[:60]):
                text = bad_line + '\n{"passed": true, "elapsed_ms": 12.5}\n'
                got = vfio.parse_suite_summaries(text)
                self.assertEqual(len(got), 2)
                self.assertFalse(got[0]["passed"])
                self.assertIn(expected_err, got[0]["parse_error"])
                self.assertEqual(got[1], {"passed": True, "elapsed_ms": 12.5})
                self.assertFalse(vfio.suites_passed(got))
        # RecursionError from pathological nesting fails closed regardless of Python's C json depth limit.
        with mock.patch.object(
            vfio, "strict_json_loads", side_effect=[RecursionError("max depth"), {"passed": True}]
        ):
            got_rec = vfio.parse_suite_summaries('{"passed": true, "a": []}\n{"passed": true}\n')
        self.assertEqual(len(got_rec), 2)
        self.assertFalse(got_rec[0]["passed"])
        self.assertIn("RecursionError", got_rec[0]["parse_error"])
        self.assertFalse(vfio.suites_passed(got_rec))
        # Non-suite malformed `{...}` noise is still ignored cleanly, including long unterminated
        # strings full of escaped quotes (verifies linear-time scanning with no regex backtracking).
        clean = (
            '{not json}\n{"other": NaN}\n'
            '{"diagnostics":{"passed":true},"value":NaN}\n'
            '{"log":["}]",{"pa\\u0073sed":false}], "value":\n'
            + '{"noise":"' + '\\"' * 20000 + '\n'
            + '{"passed": true, "elapsed_ms": 12.5}\n'
        )
        got_clean = vfio.parse_suite_summaries(clean)
        self.assertEqual(got_clean, [{"passed": True, "elapsed_ms": 12.5}])
        self.assertTrue(vfio.suites_passed(got_clean))

    def test_publish_json_rejects_nan_and_infinity_without_leaving_temp_files(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            out = p / "report.json"
            for bad in (float("nan"), float("inf"), float("-inf")):
                with self.subTest(bad=bad), self.assertRaises(ValueError):
                    vfio.publish_json(out, {"val": bad})
            self.assertEqual(list(p.iterdir()), [])

    def test_publish_json_dir_fsync_failure_reports_already_published(self) -> None:
        import errno
        import stat
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            out = p / "report.json"
            real_fsync = os.fsync

            def fail_dir_fsync(fd: int) -> None:
                if stat.S_ISDIR(os.fstat(fd).st_mode):
                    raise OSError(errno.EIO, "disk sync failed")
                real_fsync(fd)

            with mock.patch.object(vfio.os, "fsync", fail_dir_fsync):
                with self.assertRaises(OSError) as cm:
                    vfio.publish_json(out, {"state": "passed", "passed": True})
            self.assertEqual(cm.exception.errno, errno.EIO)
            self.assertIn("already renamed into place", str(cm.exception))
            self.assertIn("disk sync failed", str(cm.exception))
            self.assertEqual(json.loads(out.read_text())["state"], "passed")


# ---- decoding and executing the emitted AML -----------------------------------------------------
#
# `build_acpi_rom_ssdt_aml()` writes the table as raw bytes, so a Python replay of the fw_cfg walk
# proves the replay and not the table. Everything between here and `class AcpiRomTests` decodes the
# emitted AML (opcodes, operand widths, PkgLengths) and runs it against a synthetic QEMU legacy
# fw_cfg port pair, which is what lets a stride error, a swapped operand or a wrong bound fail in
# this file instead of in a guest. The decoder covers exactly the operators that function emits and
# raises `_AmlError` on anything else: an opcode added to the generator without a decoder here is a
# test failure, never a path that silently stops being checked. `iasl -d` is used as well on a
# machine that has it (see the last test in AcpiRomTests); this decoder is the part that always
# runs, because keeping `iasl` optional is a stated property of the generator.

_MASK64 = (1 << 64) - 1
_AML_TERM_LIMIT = 400_000  # a While that does not terminate is a table bug, not a test to wait for
_AML_ACCESS_WIDTH = {0: 1, 1: 1, 2: 2, 3: 4, 4: 8}  # AnyAcc, ByteAcc, WordAcc, DWordAcc, QWordAcc
_AML_ONE_OPERAND = {0x75: "inc", 0x87: "sizeof", 0x92: "lnot", 0xA4: "return"}
_AML_VALUE_ONE = {0x87: "sizeof", 0x92: "lnot"}  # an AML predicate is a TermArg, so operators appear
_AML_VALUE_TWO = {0x90: "land", 0x93: "lequal", 0x94: "lgreater", 0x95: "lless"}  # wherever one is due
_AML_TWO_OPERAND = {0x90: "land", 0x93: "lequal", 0x94: "lgreater", 0x95: "lless"}
_AML_THREE_OPERAND = {0x72: "add", 0x79: "shl"}


class _AmlError(Exception):
    """The table is not AML this decoder covers, or running it did not finish sanely."""


class _AmlReturn(Exception):
    """Carries the operand of a Return() out of a method body."""

    def __init__(self, value) -> None:
        super().__init__(repr(value))
        self.value = value


class _AmlDecoder:
    """AML bytes -> term tuples. Package lengths are checked against the bytes, never trusted."""

    def __init__(self, blob: bytes, start: int = 0, methods: "dict | None" = None) -> None:
        self.blob = blob
        self.pos = start
        self.end = len(blob)
        self.methods: "dict[str, int]" = {} if methods is None else methods

    def _peek(self) -> int:
        if self.pos >= self.end:
            raise _AmlError("the package ended where an operand was due")
        return self.blob[self.pos]

    def _take(self, count: int) -> bytes:
        if self.pos + count > self.end:
            raise _AmlError(f"{count} byte(s) were due at {self.pos}, the package ends at {self.end}")
        raw = self.blob[self.pos:self.pos + count]
        self.pos += count
        return raw

    def _nameseg(self) -> str:
        raw = self._take(4)
        if not all(0x30 <= b <= 0x39 or 0x41 <= b <= 0x5A or b == 0x5F for b in raw):
            raise _AmlError(f"not a NameSeg: {raw!r}")
        return raw.decode("ascii")

    def _pkg_length(self) -> int:
        first = self._take(1)[0]
        if first < 0x40:
            return first
        extra = first >> 6  # bits [7:6] of the first byte count the length bytes that follow
        return (first & 0x0F) + sum(b << (4 + 8 * i) for i, b in enumerate(self._take(extra)))

    def _package(self, read):
        """Enter a package at its PkgLength, hand `read` the offset its payload must end at."""
        at = self.pos
        end = at + self._pkg_length()
        if end <= self.pos or end > self.end:
            raise _AmlError(f"PkgLength {end - at} at {at} does not fit its enclosing package")
        saved, self.end = self.end, end
        try:
            out = read(end)
        finally:
            self.end = saved
        if self.pos != end:
            raise _AmlError(f"a term stopped at {self.pos} inside a package that ends at {end}")
        return out

    def _name(self) -> str:
        if self._peek() != 0x5C:
            return self._nameseg()
        self.pos += 1
        if self._peek() != 0x2F:
            raise _AmlError("only a root-anchored name path (ParentPrefixCount 0, RootChar 0x2F) is covered")
        self.pos += 1
        return "\\" + ".".join(self._nameseg() for _ in range(self._take(1)[0]))

    def _operand(self):
        op = self._peek()
        if op in (0x00, 0x01):  # Zero, One
            self.pos += 1
            return ("const", op)
        if op in (0x0A, 0x0B, 0x0C, 0x0E):
            self.pos += 1
            width = {0x0A: 1, 0x0B: 2, 0x0C: 4, 0x0E: 8}[op]
            return ("const", int.from_bytes(self._take(width), "little"))
        if 0x60 <= op <= 0x67:
            self.pos += 1
            return ("local", op - 0x60)
        if 0x68 <= op <= 0x6F:
            self.pos += 1
            return ("arg", op - 0x68)
        if op == 0x11:
            return self._buffer()
        if op in _AML_VALUE_ONE:
            self.pos += 1
            return (_AML_VALUE_ONE[op], self._operand())
        if op in _AML_VALUE_TWO:
            self.pos += 1
            return (_AML_VALUE_TWO[op], self._operand(), self._operand())
        if op in (0x9E, 0x88):
            return self._bit_op()
        return self._reference()

    def _reference(self, statement: bool = False):
        # a Method declared earlier in the same Scope is a call with its argument count; anything else
        # is a name reference. The table only ever calls a method after declaring it, so this resolves
        # the same way ACPICA does at runtime instead of hard-coding the operand count anywhere.
        name = self._name()
        arity = self.methods.get(name)
        if arity is None:
            if statement:
                raise _AmlError(f"{name} stands as a statement but is no Method declared before it")
            return ("ref", name)
        return ("call", name, [self._operand() for _ in range(arity)])

    def _bit_op(self):
        """Mid(source, index, length, bit offset) / Index(object, index, bit index)."""
        op = self._take(1)[0]
        kind = "mid" if op == 0x9E else "index"
        head = [kind, self._operand(), self._operand()]
        if kind == "mid":
            head.append(self._operand())
        if self._take(1)[0]:
            raise _AmlError(f"{kind} with a non-zero bit offset is not covered by this decoder")
        return tuple(head)

    def _buffer(self):
        self.pos += 1  # 0x11

        def read(end):
            size = self._operand()
            if size[0] != "const":
                raise _AmlError("a Buffer size must be an integer constant")
            return ("buffer", size[1], self._take(end - self.pos))

        return self._package(read)

    def _terms(self):
        out = []
        while self.pos < self.end:
            out.append(self._term())
        return out

    def _extended(self):
        sub = self._take(1)[0]
        if sub == 0x80:  # OperationRegion: the one term here with no PkgLength
            name = self._nameseg()
            space = self._take(1)[0]
            address, length = self._operand(), self._operand()
            if space != 0x01 or address[0] != "const" or length[0] != "const":
                raise _AmlError("only a SystemIO region at a constant address and length is covered")
            return ("opregion", name, address[1], length[1])
        if sub == 0x81:  # Field

            def read(end):
                region = self._nameseg()
                entries = []
                access = self._take(1)[0]
                while self.pos < end:
                    entries.append((self._nameseg(), self._take(1)[0]))
                return ("field", region, access, tuple(entries))

            return self._package(read)
        raise _AmlError(f"extended opcode 0x5B 0x{sub:02X} is not covered by this decoder")

    def _term(self):
        op = self._peek()
        if op == 0x08:
            self.pos += 1
            return ("name", self._nameseg(), self._operand())
        if op == 0x10:
            self.pos += 1
            return self._package(lambda end: ("scope", self._name(), self._terms()))
        if op == 0x14:
            self.pos += 1

            def method(end):
                name = self._nameseg()
                flags = self._take(1)[0]
                self.methods[name] = flags & 0x07  # declared before the body, which may call it
                return ("method", name, flags & 0x07, bool(flags & 0x08), self._terms())

            return self._package(method)
        if op in (0xA0, 0xA2):
            self.pos += 1
            kind = "if" if op == 0xA0 else "while"
            return self._package(lambda end: (kind, self._operand(), self._terms()))
        if op == 0x5B:
            self.pos += 1
            return self._extended()
        if op == 0x70:  # Store(source, target): AML puts the source operand first
            self.pos += 1
            return ("store", self._operand(), self._operand())
        if op in _AML_ONE_OPERAND:
            self.pos += 1
            return (_AML_ONE_OPERAND[op], self._operand())
        if op in _AML_TWO_OPERAND:
            self.pos += 1
            return (_AML_TWO_OPERAND[op], self._operand(), self._operand())
        if op in _AML_THREE_OPERAND:
            self.pos += 1
            return (_AML_THREE_OPERAND[op], self._operand(), self._operand(), self._operand())
        if op in (0x9E, 0x88):
            return self._bit_op()
        if op in (0x00, 0x01, 0x0A, 0x0B, 0x0C, 0x0E) or 0x60 <= op <= 0x6F:
            raise _AmlError("a lone constant, Local or Arg is not a term")
        return self._reference(statement=True)


def aml_decode(table: bytes, header_length: int = 36):
    """Decode an ACPI table: the standard header, then the terms that fill the rest of the bytes."""
    decoder = _AmlDecoder(table, start=header_length)
    scope = decoder._term()
    if scope[0] != "scope":
        raise _AmlError(f"the table body starts with {scope[0]!r}, not a Scope")
    if decoder.pos != len(table):
        raise _AmlError(f"{len(table) - decoder.pos} byte(s) are left over after the last term")
    return scope


def aml_declared(scope) -> dict:
    """What a decoded Scope declares, so structure can be asserted on instead of on byte offsets."""
    out = {"path": scope[1], "methods": {}, "names": [], "regions": {}, "fields": {}}
    for node in scope[2]:
        if node[0] == "method":
            out["methods"][node[1]] = (node[2], node[3])  # arity, Serialized
        elif node[0] == "name":
            out["names"].append(node[1])
        elif node[0] == "opregion":
            out["regions"][node[1]] = (node[2], node[3])  # base address, length
        elif node[0] == "field":
            out["fields"].update({seg: (node[1], bits) for seg, bits in node[3]})
    return out


class _FwCfgPorts:
    """QEMU's legacy fw_cfg interface as the table sees it: a 16-bit write to 0x510 selects an entry
    and rewinds that entry's stream, and every read of 0x511 returns one byte and advances it."""

    def __init__(self, files: "dict[int, bytes]") -> None:
        self.files = {int(sel): bytes(data) for sel, data in files.items()}
        self.selected: "list[int]" = []
        self.offset = 0
        self.reads = 0
        self.overreads = 0  # reads past the selected entry: how a walk that drifts out of step shows up

    def select(self, value: int) -> None:
        self.selected.append(value & 0xFFFF)
        self.offset = 0

    def read_byte(self) -> int:
        data = self.files.get(self.selected[-1], b"") if self.selected else b""
        self.reads += 1
        if self.offset >= len(data):
            self.overreads += 1
            return 0
        value = data[self.offset]
        self.offset += 1
        return value


class _AmlMachine:
    """Runs a decoded table: namespace objects, per-call Locals/Args, and the two IO ports."""

    def __init__(self, scope, ports: _FwCfgPorts) -> None:
        if scope[0] != "scope":
            raise _AmlError("the table body is not a Scope")
        self.path = scope[1]
        self.ports = ports
        self.ints: "dict[str, int]" = {}
        self.buffers: "dict[str, bytearray]" = {}
        self.methods: "dict[str, tuple]" = {}
        self.regions: "dict[str, int]" = {}
        self.fields: "dict[str, tuple]" = {}
        self.locals: "list" = [None] * 8
        self.args: "list" = [None] * 7
        self.steps = 0
        for node in scope[2]:
            self._declare(node)

    def _declare(self, node) -> None:
        kind = node[0]
        if kind == "opregion":
            self.regions[node[1]] = node[2]
        elif kind == "field":
            _k, region, access, entries = node
            if access not in _AML_ACCESS_WIDTH:
                raise _AmlError(f"unknown field access type {access}")
            for name, bits in entries:
                if bits != _AML_ACCESS_WIDTH[access] * 8:
                    raise _AmlError(f"field {name} is {bits} bits behind a {access} access type")
                self.fields[name] = (region, _AML_ACCESS_WIDTH[access])
        elif kind == "name":
            _k, seg, value = node
            if value[0] == "const":
                self.ints[seg] = value[1]
            elif value[0] == "buffer":
                self.buffers[seg] = self._new_buffer(value[1], value[2])
            else:
                raise _AmlError(f"a Name holding {value[0]!r} is not covered here")
        elif kind == "method":
            _k, seg, arity, serialized, body = node
            self.methods[seg] = (arity, serialized, body)
        else:
            raise _AmlError(f"{kind!r} does not belong at the top level of a Scope")

    @staticmethod
    def _new_buffer(size: int, init: bytes) -> bytearray:
        # ACPICA zero-fills whatever the initializer does not cover; more bytes than the size is an error
        if len(init) > size:
            raise _AmlError(f"a {len(init)}-byte initializer does not fit Buffer ({size})")
        buf = bytearray(size)
        buf[:len(init)] = init
        return buf

    def _tick(self) -> None:
        self.steps += 1
        if self.steps > _AML_TERM_LIMIT:
            raise _AmlError(f"the table took more than {_AML_TERM_LIMIT} steps: a loop does not terminate")

    @staticmethod
    def _as_int(value) -> int:
        if isinstance(value, int):
            return value & _MASK64
        if isinstance(value, (bytes, bytearray)) and 0 < len(value) <= 8:
            return int.from_bytes(bytes(value), "little") & _MASK64
        raise _AmlError(f"cannot use {type(value).__name__} where AML wants an integer")

    def num(self, name: str) -> int:
        if name not in self.ints:
            raise _AmlError(f"{name} is not an integer object in the table")
        return self.ints[name]

    def buf(self, name: str) -> bytearray:
        if name not in self.buffers:
            raise _AmlError(f"{name} is not a Buffer object in the table")
        return self.buffers[name]

    def _field_io(self, name):
        region, width = self.fields[name]
        if region not in self.regions:
            raise _AmlError(f"field {name} lives in the undeclared region {region!r}")
        return self.regions[region], width

    def _read_field(self, name) -> int:
        address, width = self._field_io(name)
        if address == 0x0511 and width == 1:
            return self.ports.read_byte()
        raise _AmlError(f"no synthetic device answers a {width}-byte read at IO 0x{address:03X}")

    def _write_field(self, name, value) -> None:
        address, width = self._field_io(name)
        if address == 0x0510 and width == 2:
            self.ports.select(self._as_int(value))
            return
        raise _AmlError(f"no synthetic device answers a {width}-byte write at IO 0x{address:03X}")

    def _eval(self, node):
        self._tick()
        kind = node[0]
        if kind == "const":
            return node[1]
        if kind == "local":
            return self._read_slot(self.locals, node[1], f"Local{node[1]}")
        if kind == "arg":
            return self._read_slot(self.args, node[1], f"Arg{node[1]}")
        if kind == "buffer":
            return self._new_buffer(node[1], node[2])
        if kind == "ref":
            name = node[1]
            if name in self.ints:
                return self.ints[name]
            if name in self.buffers:
                return self.buffers[name]
            if name in self.fields:
                return self._read_field(name)
            raise _AmlError(f"{name} is read but never declared")
        if kind == "call":
            return self.call(node[1], *(self._eval(operand) for operand in node[2]))
        if kind == "mid":
            source = self._eval(node[1])
            if not isinstance(source, (bytes, bytearray)):
                raise _AmlError("Mid() over an integer is not covered here")
            at = self._as_int(self._eval(node[2]))
            length = self._as_int(self._eval(node[3]))
            return bytearray(source[at:at + length])
        if kind == "index":  # only ever a destination in this table; reading an element is unused
            raise _AmlError("Index() is not a value operand in this table")
        if kind == "sizeof":
            value = self._eval(node[1])
            return len(value) if isinstance(value, (bytes, bytearray)) else 64
        if kind == "lnot":
            return int(self._as_int(self._eval(node[1])) == 0)
        if kind == "land":
            left = self._as_int(self._eval(node[1]))
            return int(left != 0 and self._as_int(self._eval(node[2])) != 0)
        if kind in _AML_TWO_OPERAND.values():
            left, right = self._eval(node[1]), self._eval(node[2])
            if isinstance(left, (bytes, bytearray)) or isinstance(right, (bytes, bytearray)):
                if kind != "lequal":
                    raise _AmlError("ordering two buffers is not covered here")
                return int(bytes(left) == bytes(right))
            left, right = self._as_int(left), self._as_int(right)
            return int({"lequal": left == right, "lgreater": left > right, "lless": left < right}[kind])
        raise _AmlError(f"{kind!r} is not an operator this machine evaluates")

    @staticmethod
    def _read_slot(slots, index, label):
        value = slots[index]
        if value is None:
            raise _AmlError(f"{label} is read before anything was stored into it")
        return value

    def _assign(self, target, value) -> None:
        kind = target[0]
        if kind == "local":
            self.locals[target[1]] = value
        elif kind == "arg":
            self.args[target[1]] = value
        elif kind == "ref":
            name = target[1]
            if name in self.fields:
                self._write_field(name, value)
            elif name in self.ints:
                self.ints[name] = self._as_int(value)
            elif name in self.buffers:
                raise _AmlError("storing over a whole Buffer object is not covered here")
            else:
                raise _AmlError(f"{name} is stored to but never declared")
        elif kind == "index":
            obj, at = self._eval(target[1]), self._as_int(self._eval(target[2]))
            if not isinstance(obj, bytearray):
                raise _AmlError("Index() as a destination needs a Buffer")
            if at >= len(obj):
                # ACPICA would drop the write; refusing turns a drifted stride into a failed test
                raise _AmlError(f"Index() writes at {at}, past the end of a {len(obj)}-byte Buffer")
            obj[at] = self._as_int(value) & 0xFF
        else:
            raise _AmlError(f"{kind!r} is not something a Store() can write to")

    def _apply(self, node) -> None:
        self._tick()
        kind = node[0]
        if kind == "store":
            self._assign(node[2], self._eval(node[1]))
        elif kind == "inc":
            self._assign(node[1], self._as_int(self._eval(node[1])) + 1)
        elif kind in _AML_THREE_OPERAND.values():
            left = self._as_int(self._eval(node[1]))
            right = self._as_int(self._eval(node[2]))
            summed = (left + right) if kind == "add" else (left << min(right, 64))
            self._assign(node[3], summed & _MASK64)  # AML integers wrap at 64 bits, they do not raise
        elif kind == "return":
            raise _AmlReturn(self._eval(node[1]))
        elif kind == "if":
            if self._as_int(self._eval(node[1])):
                self._exec(node[2])
        elif kind == "while":
            while self._as_int(self._eval(node[1])):
                self._exec(node[2])
        elif kind == "call":
            self.call(node[1], *(self._eval(operand) for operand in node[2]))
        else:
            self._eval(node)  # a bare reference term is evaluated and dropped, as ACPICA does

    def _exec(self, terms) -> None:
        for node in terms:
            self._apply(node)

    def call(self, name: str, *argv):
        if name not in self.methods:
            raise _AmlError(f"{name} is called but no Method of that name is declared")
        arity, _serialized, body = self.methods[name]
        if len(argv) != arity:
            raise _AmlError(f"{name} is declared with {arity} argument(s) and called with {len(argv)}")
        saved = self.locals, self.args
        self.locals, self.args = [None] * 8, list(argv) + [None] * (7 - len(argv))
        try:
            self._exec(body)
        except _AmlReturn as ret:
            return ret.value
        finally:
            self.locals, self.args = saved
        return 0  # a method that falls off the end returns Zero, as ACPICA does


def aml_rom_guest(table: bytes, directory: bytes, files: "dict[int, bytes] | None" = None) -> _AmlMachine:
    """Decode `table` and wire it to a synthetic fw_cfg: `directory` is what FW_CFG_FILE_DIR (0x19)
    returns and `files` maps a selector to the bytes that entry serves."""
    entries = {vfio.ACPI_ROM_DIR_SELECTOR: directory}
    entries.update(files or {})
    return _AmlMachine(aml_decode(table), _FwCfgPorts(entries))


class AcpiRomTests(unittest.TestCase):
    """--acpi-rom: the guest ACPI name, the fw_cfg record layout, the generated table, the image checks."""

    ROM_IMAGE = bytes((i * 31 + (i >> 8) * 7 + (i >> 16) * 13) & 0xFF for i in range(300))

    def _rom_table(self, max_size: int = 4096) -> bytes:
        """The table as it ships, with a small cache so the executed tests stay quick."""
        return vfio.build_acpi_rom_ssdt_aml("\\_SB_.PCI0.S08_.S00_", max_size=max_size)

    @staticmethod
    def _plan(*devices: str) -> list:
        return ["qemu", "-machine", "q35,accel=kvm", *(x for d in devices for x in ("-device", d))]

    # ---- the ACPI path is read back from the device plan, so no laptop's topology is baked in
    def test_the_path_names_the_port_address_and_the_mirrored_function(self) -> None:
        cmd = self._plan("pcie-root-port,id=rp0,slot=1,chassis=1,bus=pcie.0,addr=01.0",
                         "vfio-pci,host=0000:01:00.0,bus=rp0,addr=0x00.0,rombar=0")
        self.assertEqual(vfio.guest_acpi_path(cmd, "0000:01:00.0"), "\\_SB_.PCI0.S08_.S00_")

    def test_the_path_moves_with_the_stated_address_instead_of_assuming_one(self) -> None:
        cmd = self._plan("pcie-root-port,id=rp2,slot=4,chassis=4,bus=pcie.0,addr=04.0",
                         "vfio-pci,host=0000:01:00.0,bus=rp2,addr=0x00.0")
        self.assertEqual(vfio.guest_acpi_path(cmd, "0000:01:00.0"), "\\_SB_.PCI0.S20_.S00_")

    def test_an_endpoint_the_plan_does_not_place_is_refused(self) -> None:
        # the host BDF is not the guest devfn: QEMU puts an unplaced device at the first free devfn, so
        # 0000:05:02.0 becomes S00_ in the guest while the host says S10_. A _ROM under a node that is not
        # there is simply never found, so the runner refuses to guess instead of shipping a dead table.
        cmd = self._plan("pcie-root-port,id=rp0,slot=1,chassis=1,bus=pcie.0,addr=01.0",
                         "vfio-pci,host=0000:05:02.0,bus=rp0,rombar=0")
        with self.assertRaisesRegex(ValueError, "no addr="):
            vfio.guest_acpi_path(cmd, "0000:05:02.0")

    def _rom_plan(self, *bdfs: str, **kw) -> list:
        return vfio.build_qemu_cmd(list(bdfs), ram_mb=4096, hole64_gb=32, root=Path("/repo"), extra_args=[],
                                   vmlinuz=Path("/v"), initramfs=Path("/i"), rombar_off=True, **kw)

    def test_the_rom_plan_places_what_it_names(self) -> None:
        # --acpi-rom on a card that sits on host slot 5, function 0, with no companions: the endpoint and
        # the root port both get an explicit address, and the derived path is S00_ (guest) not S10_ (host)
        cmd = self._rom_plan("0000:05:02.0", acpi_rom=True)
        self.assertIn("vfio-pci,host=0000:05:02.0,bus=rp0,addr=0x00.0,rombar=0", cmd)
        self.assertIn("pcie-root-port,id=rp0,slot=1,chassis=1,bus=pcie.0,addr=01.0", cmd)
        self.assertEqual(vfio.guest_acpi_path(cmd, "0000:05:02.0"), "\\_SB_.PCI0.S08_.S00_")

    def test_the_rom_plan_keeps_the_multifunction_placement_for_companions(self) -> None:
        cmd = self._rom_plan("0000:05:02.0", acpi_rom=True, companions={"0000:05:02.0": ["0000:05:02.1"]})
        self.assertIn("vfio-pci,host=0000:05:02.0,bus=rp0,addr=0x00.0,multifunction=on,rombar=0", cmd)
        self.assertIn("vfio-pci,host=0000:05:02.1,bus=rp0,addr=0x00.1", cmd)
        self.assertEqual(vfio.guest_acpi_path(cmd, "0000:05:02.0"), "\\_SB_.PCI0.S08_.S00_")

    def test_a_standalone_endpoint_is_pinned_to_guest_function_zero(self) -> None:
        # a non-.0 host function passed alone must not be named at 0x00.1: standard PCI enumeration
        # skips a slot with no function 0, so the node _ROM would name is one the guest never gets
        cmd = self._rom_plan("0000:05:02.1", acpi_rom=True)
        self.assertIn("vfio-pci,host=0000:05:02.1,bus=rp0,addr=0x00.0,rombar=0", cmd)
        self.assertNotIn("addr=0x00.1", cmd)
        self.assertEqual(vfio.guest_acpi_path(cmd, "0000:05:02.1"), "\\_SB_.PCI0.S08_.S00_")

    def test_every_root_port_in_a_plan_gets_a_stated_address(self) -> None:
        # the CLI keeps --acpi-rom to a single --bdf, so the multi-port shape is this branch with the
        # virtual switch off: whichever port the plan adds, one that only slot= locates is not nameable
        cmd = self._rom_plan("0000:05:02.0", "0000:06:00.0", acpi_rom=True, pcie_switch=False)
        self.assertIn("pcie-root-port,id=rp0,slot=1,chassis=1,bus=pcie.0,addr=01.0", cmd)
        self.assertIn("pcie-root-port,id=rp1,slot=2,chassis=2,bus=pcie.0,addr=02.0", cmd)
        self.assertEqual(vfio.guest_acpi_path(cmd, "0000:06:00.0"), "\\_SB_.PCI0.S10_.S00_")
        # without the pinning neither port is placed, so no device behind either can be named
        unpinned = self._rom_plan("0000:05:02.0", "0000:06:00.0", pcie_switch=False)
        self.assertNotIn("addr=", " ".join(x for x in unpinned if x.startswith("pcie-root-port")))
        with self.assertRaisesRegex(ValueError, "has no addr="):
            vfio.guest_acpi_path(unpinned, "0000:06:00.0")

    def test_a_plan_without_the_rom_table_leaves_the_placing_to_qemu(self) -> None:
        # the pinning belongs to --acpi-rom alone: nothing else's command line changes
        self.assertIn("vfio-pci,host=0000:05:02.0,bus=rp0,rombar=0", self._rom_plan("0000:05:02.0"))
        self.assertIn("pcie-root-port,id=rp0,slot=1,chassis=1", self._rom_plan("0000:05:02.0"))

    def test_the_path_uses_a_pinned_address_and_a_second_function(self) -> None:
        cmd = self._plan("pcie-root-port,id=rp0,bus=pcie.0,addr=1c.0",
                         "vfio-pci,host=0000:01:00.1,bus=rp0,addr=0x00.1")
        self.assertEqual(vfio.guest_acpi_path(cmd, "0000:01:00.1"), "\\_SB_.PCI0.SE0_.S01_")

    def test_the_path_of_a_device_on_the_root_bus_stops_at_pci0(self) -> None:
        cmd = self._plan("vfio-pci,host=0000:01:00.0,bus=pcie.0,addr=0x1.0")
        self.assertEqual(vfio.guest_acpi_path(cmd, "0000:01:00.0"), "\\_SB_.PCI0.S08_")

    def test_a_plan_that_does_not_fix_a_bridge_address_is_refused(self) -> None:
        # guessing a bridge address would name a node that may not exist; the runner refuses instead
        cmd = self._plan("pcie-root-port,id=rp0,slot=1,chassis=1", "x3130-upstream,id=sw_up,bus=rp0",
                         "xio3130-downstream,id=sw_dn0,bus=sw_up,slot=1,chassis=2",
                         "vfio-pci,host=0000:01:00.0,bus=sw_dn0")
        with self.assertRaisesRegex(ValueError, "has no addr="):
            vfio.guest_acpi_path(cmd, "0000:01:00.0")

    def test_an_unknown_device_or_bus_is_refused(self) -> None:
        cmd = self._plan("pcie-root-port,id=rp0,slot=1,chassis=1", "vfio-pci,host=0000:01:00.0,bus=rp0")
        with self.assertRaisesRegex(ValueError, "no -device with host="):
            vfio.guest_acpi_path(cmd, "0000:03:00.0")
        with self.assertRaisesRegex(ValueError, "not the id of any -device"):
            vfio.guest_acpi_path(self._plan("vfio-pci,host=0000:01:00.0,bus=ghost"), "0000:01:00.0")

    def test_a_bus_that_sits_behind_itself_is_refused(self) -> None:
        with self.assertRaisesRegex(ValueError, "behind itself"):
            vfio.guest_acpi_path(self._plan("pcie-root-port,id=rp0,bus=rp0,slot=1",
                                            "vfio-pci,host=0000:01:00.0,bus=rp0"), "0000:01:00.0")

    def test_qemu_option_splitting_keeps_an_escaped_comma_in_a_value(self) -> None:
        # build_vfio_device_arg doubles a comma inside a path; a naive split would invent an option
        self.assertEqual(vfio._qemu_opts("vfio-pci,host=0000:01:00.0,romfile=/a,,b/c"),
                         {"host": "0000:01:00.0", "romfile": "/a,b/c"})

    def test_devfn_comes_from_addr_and_never_from_a_slot_guess(self) -> None:
        self.assertEqual(vfio._qemu_devfn({"addr": "0x00.1"}), 0x01)
        self.assertEqual(vfio._qemu_devfn({"slot": "4", "addr": "0x01.0"}), 0x08)  # addr wins
        # slot= on a bridge is the physical slot the hotplug and ACPI machinery report, not where the
        # bridge sits on its parent bus, so it must never be read back as a devfn
        self.assertIsNone(vfio._qemu_devfn({"slot": "4"}))
        self.assertIsNone(vfio._qemu_devfn({}))  # nothing fixes it: the caller refuses rather than assumes
        for opts in ({"addr": "zz"}, {"addr": "0x20.0"}):
            with self.subTest(opts=opts), self.assertRaises(ValueError):
                vfio._qemu_devfn(opts)

    # ---- struct fw_cfg_file: the record the walk steps over, and the stride error it must not make
    def test_the_record_layout_is_the_kernel_struct(self) -> None:
        import struct
        record = struct.pack(">IH", 169472, 0x1234) + b"\x00\x00" + b"opt/nvdriver/vbios".ljust(56, b"\x00")
        self.assertEqual(len(record), 64)  # __be32 size, __be16 select, __u16 reserved, char name[56]
        self.assertEqual(vfio.FW_CFG_FILE_SIZE, len(record))
        self.assertEqual(vfio.FW_CFG_FILE_FIELDS, (("size", 4), ("select", 2), ("reserved", 2), ("name", 56)))
        self.assertEqual(vfio.ACPI_ROM_DIR_SELECTOR, 0x19)  # FW_CFG_FILE_DIR

    @staticmethod
    def _directory(entries, stride: int = 64) -> bytes:
        import struct
        blob = struct.pack(">I", len(entries))
        for selector, size, name in entries:
            blob += struct.pack(">IH", size, selector) + b"\x00\x00" + name.encode().ljust(stride - 8, b"\x00")
        return blob

    def _walk(self, blob: bytes, target: str):
        """The AML walk replayed in Python: records consumed in FW_CFG_FILE_FIELDS order, every field
        big-endian. This proves the record *layout* is what the kernel struct says; it is not evidence
        about the table's behaviour, which is what the `test_the_executed_*` tests below get from running
        the emitted AML itself over directories of the same shape."""
        count = int.from_bytes(blob[:4], "big")
        pos = 4
        for _ in range(min(count, vfio.ACPI_ROM_DIR_ENTRIES_MAX)):
            record = blob[pos:pos + vfio.FW_CFG_FILE_SIZE]
            pos += vfio.FW_CFG_FILE_SIZE
            at, fields = 0, {}
            for name, width in vfio.FW_CFG_FILE_FIELDS:
                fields[name] = record[at:at + width]
                at += width
            if fields["name"].split(b"\x00")[0].decode() == target:
                return int.from_bytes(fields["select"], "big"), int.from_bytes(fields["size"], "big")
        return None  # NVSX stays 0xFFFF and the table answers a zero-length buffer

    def test_the_walk_reads_the_entry_out_of_the_directory(self) -> None:
        blob = self._directory([(0x0000, 1, "etc/boot-fail-wait"), (0x0001, 4096, "opt/other/file"),
                                (0x1234, 169472, vfio.ACPI_ROM_FW_CFG_NAME), (0x0005, 64, "opt/nvdriver/other")])
        self.assertEqual(self._walk(blob, vfio.ACPI_ROM_FW_CFG_NAME), (0x1234, 169472))

    def test_a_record_that_is_two_bytes_short_never_matches(self) -> None:
        # the first version of this table stepped 62 bytes and found nothing: the reserved __u16 is
        # what makes the stride 64, and a short stride drifts across every following record
        entries = [(0x0001, 4096, "opt/other/file"), (0x1234, 1024, vfio.ACPI_ROM_FW_CFG_NAME)]
        self.assertIsNone(self._walk(self._directory(entries, stride=62), vfio.ACPI_ROM_FW_CFG_NAME))
        self.assertEqual(self._walk(self._directory(entries), vfio.ACPI_ROM_FW_CFG_NAME), (0x1234, 1024))

    def test_the_walk_stops_at_the_entry_bound(self) -> None:
        # a directory claiming more records than the bound must not be walked past it: the entry that
        # sits beyond the bound is not found, exactly as the generated NVLD leaves NVSX unset
        entries = [(i, 8, f"opt/other/{i}") for i in range(vfio.ACPI_ROM_DIR_ENTRIES_MAX)]
        entries.append((0x1234, 4096, vfio.ACPI_ROM_FW_CFG_NAME))
        self.assertIsNone(self._walk(self._directory(entries), vfio.ACPI_ROM_FW_CFG_NAME))
        self.assertEqual(self._walk(self._directory(entries[:8] + [entries[-1]]), vfio.ACPI_ROM_FW_CFG_NAME),
                         (0x1234, 4096))  # the same entry, now inside the bound

    # ---- the emitted bytes, decoded and executed: nothing below is a Python replay of the table
    def test_the_emitted_table_decodes_as_aml(self) -> None:
        declared = aml_declared(aml_decode(self._rom_table()))
        self.assertEqual(declared["path"], "\\_SB_.PCI0.S08_.S00_")
        self.assertEqual(  # NVLD is NonSerialized on purpose: the calling _ROM already holds a mutex
            declared["methods"],
            {"NVGB": (0, False), "NVSS": (1, True), "NVR2": (0, False), "NVR4": (0, False),
             "NVLD": (0, False), "_ROM": (2, True)})
        self.assertEqual(sorted(declared["names"]),
                         ["NVCI", "NVFN", "NVIX", "NVNB", "NVRB", "NVST", "NVSX", "NVSZ"])
        self.assertEqual(declared["regions"], {"NVCS": (0x0510, 2), "NVCD": (0x0511, 1)})
        self.assertEqual(declared["fields"], {"NVSE": ("NVCS", 16), "NVBY": ("NVCD", 8)})

    def test_a_table_that_is_not_wholly_aml_is_refused_by_the_decoder(self) -> None:
        table = self._rom_table()
        for broken, why in ((table + b"\x00", "a byte left after the last term"),
                            (table[:-1], "a Scope whose PkgLength no longer fits the bytes"),
                            (table[:36], "a table header with no body"),
                            (table[:36] + b"\x10\x04", "a Scope that announces four payload bytes and has none")):
            with self.subTest(case=why), self.assertRaises(_AmlError):
                aml_decode(broken)

    def test_the_executed_table_walks_the_directory_and_serves_the_slice_asked_for(self) -> None:
        entries = [(0x0000, 1, "etc/boot-fail-wait"), (0x0001, 4096, "opt/other/file"),
                   (0x1234, len(self.ROM_IMAGE), vfio.ACPI_ROM_FW_CFG_NAME), (0x0005, 64, "opt/nvdriver/other")]
        guest = aml_rom_guest(self._rom_table(), self._directory(entries),
                              {0x1234: self.ROM_IMAGE, 0x0001: b"\x00" * 4096})
        self.assertEqual(guest.call("NVLD"), 1)  # 1 = loaded, and the image is in the AML buffer now
        self.assertEqual((guest.num("NVSX"), guest.num("NVSZ"), guest.num("NVST")), (0x1234, 300, 1))
        self.assertEqual(guest.num("NVIX"), 2)  # the matched record, counted from zero
        self.assertEqual(guest.ports.selected, [vfio.ACPI_ROM_DIR_SELECTOR, 0x1234])
        self.assertEqual(guest.ports.overreads, 0)  # the walk stopped when it matched, and read in stride
        self.assertEqual(bytes(guest.buf("NVRB"))[:300], self.ROM_IMAGE)  # the bytes landed where they belong
        self.assertEqual(bytes(guest.call("_ROM", 0, 256)), self.ROM_IMAGE[:256])
        self.assertEqual(bytes(guest.call("_ROM", 128, 172)), self.ROM_IMAGE[128:])
        self.assertEqual(bytes(guest.call("_ROM", 299, 1)), self.ROM_IMAGE[299:])

    def test_the_executed_bounds_answer_a_zero_length_buffer_rather_than_a_short_read(self) -> None:
        entries = [(0x1234, len(self.ROM_IMAGE), vfio.ACPI_ROM_FW_CFG_NAME)]
        guest = aml_rom_guest(self._rom_table(), self._directory(entries), {0x1234: self.ROM_IMAGE})
        for offset, length, why in ((0, vfio.ACPI_ROM_MAX_CHUNK + 1, "one byte over the chunk bound"),
                                    (301, 1, "an offset past the end of the image"),
                                    (299, 2, "an end past the end of the image"),
                                    (0, 0, "a zero-length request")):
            with self.subTest(case=why):
                self.assertEqual(bytes(guest.call("_ROM", offset, length)), b"")
        self.assertEqual(bytes(guest.call("_ROM", 0, 300)), self.ROM_IMAGE)  # the exact image still reads

    def test_a_directory_without_the_entry_answers_empty_and_is_not_walked_again(self) -> None:
        entries = [(0x0001, 4096, "opt/other/file"), (0x0005, 64, "opt/nvdriver/other")]
        guest = aml_rom_guest(self._rom_table(), self._directory(entries))
        self.assertEqual(guest.call("NVLD"), 2)  # 2 = no ROM, which is what a board without one reports
        self.assertEqual(guest.num("NVST"), 2)
        self.assertEqual(bytes(guest.call("_ROM", 0, 64)), b"")
        self.assertEqual(bytes(guest.call("_ROM", 0, 64)), b"")
        self.assertEqual(guest.ports.selected, [vfio.ACPI_ROM_DIR_SELECTOR])  # the latch is remembered
        self.assertEqual(guest.ports.overreads, 0)

    def test_an_entry_larger_than_the_cache_is_refused_before_any_of_it_is_streamed(self) -> None:
        big = 4097  # one byte past the cache this table was built with: serving it would mean truncating
        entries = [(0x0001, 64, "opt/other/file"), (0x1234, big, vfio.ACPI_ROM_FW_CFG_NAME)]
        guest = aml_rom_guest(self._rom_table(), self._directory(entries), {0x1234: b"\xff" * big})
        self.assertEqual(guest.call("NVLD"), 2)
        self.assertEqual((guest.num("NVSZ"), guest.num("NVST")), (0, 2))
        self.assertEqual(bytes(guest.call("_ROM", 0, 1024)), b"")
        self.assertEqual(guest.ports.selected, [vfio.ACPI_ROM_DIR_SELECTOR])  # the image stream is never opened
        self.assertEqual(guest.ports.reads, 4 + 64 + 64)  # the count and two records: the size decides first

    def test_the_executed_walk_drifts_with_a_short_record_stride(self) -> None:
        # the stride bug this table was written against, run as AML: 62-byte records consumed 64 bytes at a
        # time never line the name field up with NVFN, so the entry that is plainly there is not found
        entries = [(0x0001, 4096, "opt/other/file"), (0x1234, 1024, vfio.ACPI_ROM_FW_CFG_NAME)]
        drifted = aml_rom_guest(self._rom_table(), self._directory(entries, stride=62),
                               {0x1234: b"\x00" * 1024})
        self.assertEqual(drifted.call("NVLD"), 2)
        self.assertEqual(drifted.num("NVSX"), 0xFFFF)
        served = aml_rom_guest(self._rom_table(), self._directory(entries), {0x1234: b"\x00" * 1024})
        self.assertEqual(served.call("NVLD"), 1)  # the same bytes at the real stride do match
        self.assertEqual((served.num("NVSX"), served.num("NVSZ")), (0x1234, 1024))

    def test_the_executed_walk_stops_at_the_entry_bound(self) -> None:
        entries = [(i, 8, f"opt/other/{i}") for i in range(vfio.ACPI_ROM_DIR_ENTRIES_MAX)]
        entries.append((0x1234, len(self.ROM_IMAGE), vfio.ACPI_ROM_FW_CFG_NAME))
        guest = aml_rom_guest(self._rom_table(), self._directory(entries), {0x1234: self.ROM_IMAGE})
        self.assertEqual(guest.call("NVLD"), 2)  # the 257th record sits past the bound, so it is not read
        self.assertEqual((guest.num("NVCI"), guest.num("NVSX")), (len(entries), 0xFFFF))
        self.assertEqual(guest.ports.selected, [vfio.ACPI_ROM_DIR_SELECTOR])
        self.assertEqual(guest.ports.overreads, 0)  # bounded at 0x100 records instead of drifting on

    # ---- the table itself
    def test_the_generated_table_consumes_the_reserved_word(self) -> None:
        # the simulated walk above proves the layout; this proves the AML that ships follows it field for
        # field: size, then select, then the reserved __u16 read as a statement of its own, then the name
        record = (vfio._aml_store(vfio._aml_invoke("NVR4"), vfio._aml_local(2))
                  + vfio._aml_store(vfio._aml_invoke("NVR2"), vfio._aml_local(3))
                  + vfio._aml_invoke("NVR2")
                  + vfio._aml_store(vfio._aml_const(0), vfio._aml_local(5)))
        aml = vfio.build_acpi_rom_ssdt_aml("\\_SB_.PCI0.S08_.S00_")
        self.assertIn(record, aml)  # a dropped reserved read (the 62-byte stride bug) breaks this match
        self.assertEqual(aml.count(vfio._aml_nameseg("NVR2")), 3)  # the method, the select, the reserved word

    def test_the_generated_table_bounds_the_offset_before_adding_it(self) -> None:
        # AML integers wrap at 64 bits, so Arg0 near 2**64 plus a small Arg1 would land back inside the
        # image and the sum bound alone would accept it: the guard has to read Arg0 itself
        guarded = (vfio._aml_if(vfio._aml_lgreater(vfio._aml_arg(0), vfio._aml_nameseg("NVSZ")),
                                vfio._aml_return(vfio._aml_buffer_obj(0, b"")))
                   + vfio._aml_add(vfio._aml_arg(0), vfio._aml_arg(1), vfio._aml_local(1)))
        self.assertIn(guarded, vfio.build_acpi_rom_ssdt_aml("\\_SB_.PCI0.S08_.S00_"))

    def test_the_table_is_a_valid_ssdt_for_whatever_path_it_is_given(self) -> None:
        import struct
        for path in ("\\_SB_.PCI0.S08_.S00_", "\\_SB_.PCI0.SE0_.S01_", "\\_SB_.PCI0.S20_.S00_"):
            aml = vfio.build_acpi_rom_ssdt_aml(path)
            with self.subTest(path=path):
                sig, length, rev, _csum, oem_id, oem_tid, _r, cid, _cr = struct.unpack_from(
                    "<4sIBB6s8sI4sI", aml, 0)
                self.assertEqual((sig, rev, cid), (b"SSDT", 2, b"NVRS"))
                self.assertEqual((oem_id, oem_tid), (b"NVRS  ", b"NVRSPROM"))
                self.assertEqual(length, len(aml))
                self.assertEqual(sum(aml) & 0xFF, 0)  # the checksum byte makes the whole table sum to zero
                self.assertIn(vfio._aml_path(path), aml)
                for token in (b"NVCS", b"NVCD", b"NVSE", b"NVBY", b"NVFN", b"NVNB", b"NVSX", b"NVSZ",
                              b"NVST", b"NVRB", b"NVGB", b"NVSS", b"NVR2", b"NVR4", b"NVLD", b"_ROM"):
                    self.assertIn(vfio._aml_nameseg(token.decode()), aml)
                self.assertIn(vfio.ACPI_ROM_FW_CFG_NAME.encode() + b"\x00", aml)

    def test_the_table_is_independent_of_the_image_and_of_the_host(self) -> None:
        aml = vfio.build_acpi_rom_ssdt_aml("\\_SB_.PCI0.S08_.S00_")
        self.assertEqual(aml, vfio.build_acpi_rom_ssdt_aml("\\_SB_.PCI0.S08_.S00_"))  # no timestamps inside
        self.assertLess(len(aml), 4096)  # the image goes through fw_cfg, never through the table

    def test_the_table_arguments_are_validated(self) -> None:
        with self.assertRaisesRegex(ValueError, "does not fit"):
            vfio.build_acpi_rom_ssdt_aml("\\_SB_.PCI0.S08_.S00_", fw_cfg_name="x" * 56)
        with self.assertRaisesRegex(ValueError, "cache size"):
            vfio.build_acpi_rom_ssdt_aml("\\_SB_.PCI0.S08_.S00_", max_size=vfio.ACPI_ROM_MAX_SIZE + 1)
        with self.assertRaisesRegex(ValueError, "absolute"):
            vfio.build_acpi_rom_ssdt_aml("_SB_.PCI0.S08_.S00_")
        with self.assertRaisesRegex(ValueError, "no name segment"):
            vfio.build_acpi_rom_ssdt_aml("\\")

    # ---- the image is checked before QEMU starts, and an oversized image is refused, not cut down
    def test_an_unusable_image_is_refused_and_a_usable_one_passes(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            empty = root / "empty.bin"
            empty.write_bytes(b"")
            big = root / "big.bin"
            big.write_bytes(b"\x00" * (vfio.ACPI_ROM_MAX_SIZE + 1))
            good = root / "good.bin"
            good.write_bytes(b"\x55\xaa" * 64)
            for path, why in ((str(root / "absent.bin"), "missing"), (str(empty), "empty"),
                              (str(big), "oversized"), (str(root), "a directory")):
                msg = vfio.acpi_rom_refusal(path)
                self.assertIsNotNone(msg, why)
                self.assertIn("--acpi-rom", msg, why)
            self.assertIn("refused rather than truncated", vfio.acpi_rom_refusal(str(big)))
            self.assertIsNone(vfio.acpi_rom_refusal(str(good)))
            self.assertIn("exceeds the 64-byte", vfio.acpi_rom_refusal(str(good), max_size=64))
            self.assertIsNone(vfio.acpi_rom_refusal(str(big), max_size=vfio.ACPI_ROM_MAX_SIZE + 1))
            self.assertIn("--other-flag", vfio.acpi_rom_refusal(str(empty), label="--other-flag"))

    def test_stage_rom_refuses_an_image_that_changed_after_the_preflight_check(self) -> None:
        # acpi_rom_refusal() can only stat the path; the file the fd points at is what gets copied, so the
        # bound is re-checked there - before a digest exists and long before a PCI lock is taken
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            src = root / "image.bin"
            src.write_bytes(b"\x55\xaa" * 64)
            self.assertIsNone(vfio.acpi_rom_refusal(str(src)))
            good = root / "good.bin"
            self.assertEqual(
                vfio.stage_rom(str(src), good, label="--acpi-rom", max_size=vfio.ACPI_ROM_MAX_SIZE,
                               reject_empty=True), hashlib.sha256(src.read_bytes()).hexdigest())
            self.assertEqual(good.read_bytes(), src.read_bytes())
            src.write_bytes(b"\x00" * (vfio.ACPI_ROM_MAX_SIZE + 1))  # swapped for a bigger image since
            grown = root / "grown.bin"
            with self.assertRaisesRegex(ValueError, "refused rather than truncated"):
                vfio.stage_rom(str(src), grown, label="--acpi-rom", max_size=vfio.ACPI_ROM_MAX_SIZE,
                               reject_empty=True)
            self.assertFalse(grown.exists())  # a refused image leaves no copy for a later run to find
            empty = root / "empty.bin"
            empty.write_bytes(b"")
            with self.assertRaisesRegex(ValueError, "is empty"):
                vfio.stage_rom(str(empty), root / "empty.bin.staged", label="--acpi-rom",
                               max_size=vfio.ACPI_ROM_MAX_SIZE, reject_empty=True)

    def test_stage_rom_digests_the_bytes_it_staged_after_an_in_place_swap(self) -> None:
        # the re-check is a size/emptiness check, not an identity check: an image swapped for another one
        # inside both bounds is staged, and the guarantee the caller gets is only that the published
        # digest is the digest of the bytes QEMU is handed
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            src = root / "image.bin"
            src.write_bytes(b"\x55\xaa" * 64)
            self.assertIsNone(vfio.acpi_rom_refusal(str(src)))  # preflight sees the original
            src.write_bytes(b"\xaa\x55" * 64)                   # swapped since, same size, still non-empty
            staged = root / "staged.bin"
            digest = vfio.stage_rom(str(src), staged, label="--acpi-rom",
                                    max_size=vfio.ACPI_ROM_MAX_SIZE, reject_empty=True)
            self.assertEqual(digest, hashlib.sha256(b"\xaa\x55" * 64).hexdigest())
            self.assertEqual(staged.read_bytes(), src.read_bytes())
            self.assertNotEqual(digest, hashlib.sha256(b"\x55\xaa" * 64).hexdigest())

    def test_stage_rom_reads_no_more_than_the_limit_allows(self) -> None:
        real_fdopen = vfio.os.fdopen
        sizes: list = []

        class Counting:  # the reads are counted on the fd itself, not on the file's size
            def __init__(self, f):
                self._f = f  # delegated, not subclassed: stage_rom's with-block still closes the real file

            def read(self, size=-1):
                data = self._f.read(size)
                sizes.append(len(data))
                return data

            def fileno(self):
                return self._f.fileno()

            def __enter__(self):
                self._f.__enter__()
                return self

            def __exit__(self, *exc):
                return self._f.__exit__(*exc)

        with tempfile.TemporaryDirectory() as td:
            src = Path(td) / "huge.bin"
            with open(src, "wb") as f:
                f.truncate(1 << 30)  # sparse: a gigabyte to stat, and none of it may be copied
            with mock.patch.object(vfio.os, "fdopen", lambda fd, *a, **k: Counting(real_fdopen(fd, "rb"))):
                with self.assertRaisesRegex(ValueError, "exceeds the"):
                    vfio.stage_rom(str(src), Path(td) / "staged.bin", label="--acpi-rom", max_size=4096,
                                   reject_empty=True)
        self.assertLessEqual(sum(sizes), 4097)  # max_size + 1: enough to know it is too big, and nothing more

    def test_stage_rom_without_a_limit_copies_the_whole_image_as_before(self) -> None:
        # --romfile passes no limit: the ROM BAR can hold whatever the operator's file holds
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            src = root / "r.rom"
            blob = bytes(range(256)) * (1 + vfio.ACPI_ROM_MAX_SIZE // 256)  # past the _ROM cache, by design
            src.write_bytes(blob)
            staged = root / "staged.bin"
            self.assertEqual(vfio.stage_rom(str(src), staged), hashlib.sha256(blob).hexdigest())
            self.assertEqual(staged.read_bytes(), blob)
            empty = root / "empty.rom"
            empty.write_bytes(b"")
            self.assertEqual(vfio.stage_rom(str(empty), root / "empty.staged"),
                             hashlib.sha256(b"").hexdigest())  # --romfile never refused an empty image

    def test_validate_inputs_checks_the_image_after_the_other_options(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            args = mock.Mock(romfile=None, extra_blk=[], home_mount=None, stock_kmods_dir=None,
                            bdf=["0000:01:00.0"], out_dir=None, acpi_rom=str(Path(td) / "absent.bin"))
            with mock.patch.object(vfio.shutil, "which", return_value="/usr/bin/qemu-system-x86_64"), \
                    mock.patch.object(vfio, "KVM_DEVICE", Path(td)):
                self.assertIn("--acpi-rom", str(vfio.validate_inputs(args, sys_root=Path(td))))

    @unittest.skipUnless(shutil.which("iasl") or shutil.which("iasl6"), "iasl is not installed")
    def test_the_generated_table_decompiles_to_the_intended_asl(self) -> None:
        iasl = shutil.which("iasl") or shutil.which("iasl6")
        with tempfile.TemporaryDirectory() as td:
            table = Path(td) / "rom.aml"
            table.write_bytes(vfio.build_acpi_rom_ssdt_aml("\\_SB_.PCI0.S08_.S00_"))
            r = subprocess.run([iasl, "-d", str(table)], capture_output=True, text=True, timeout=120)
            self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
            dsl = (Path(td) / "rom.dsl").read_text()
            # the reserved word read on its own line is what makes a record 64 bytes rather than 62
            self.assertEqual(len([ln for ln in dsl.splitlines() if re.match(r"^\s*NVR2\b", ln)]), 1, dsl)
            self.assertEqual(len(re.findall(r"\bNVR2\b", dsl)), 3, dsl)  # method + select + reserved
            for expected in ("OperationRegion (NVCS, SystemIO, 0x0510, 0x02)",
                             "OperationRegion (NVCD, SystemIO, 0x0511",
                             "Field (NVCS, WordAcc, NoLock, Preserve)", "NVSE,   16", "NVBY,   8",
                             'Name (NVFN, Buffer (0x13)', '"opt/nvdriver/vbios"',
                             "Name (NVRB, Buffer (0x00040000)", "Method (_ROM, 2, Serialized)",
                             "Method (NVLD, 0, NotSerialized)",
                             # the load path, so the disassembly covers the statements and not just the
                             # declarations: the name field filled byte by byte, the image streamed into
                             # the cache buffer, and the slice taken out of it
                             "NVNB [Local5] = NVGB ()", "NVRB [Local1] = NVGB ()",
                             "Local0 = Mid (NVRB, Arg0, Arg1)"):
                self.assertIn(expected, dsl)


class StockLoadBlockTests(unittest.TestCase):
    def test_drm_insmod_is_best_effort(self) -> None:
        line = vfio.stock_drm_preload_line("6.8.12-30-pve")
        self.assertTrue(line.startswith("insmod "))
        self.assertIn("/usr/lib/modules/6.8.12-30-pve/kernel/drivers/gpu/drm/drm.ko", line)
        self.assertIn("2>/dev/null || true", line)
        # A hard `insmod ... &&` chain aborts the arm where CONFIG_DRM is built in (PVE).
        self.assertNotIn("&&", line)

    def test_staged_drm_preload_uses_kmods_and_is_best_effort(self) -> None:
        line = vfio.stock_drm_preload_line("7.2.15+kali-amd64", staged=True)
        self.assertEqual(line, "insmod /kmods/drm.ko 2>/dev/null || true")
        self.assertNotIn("&&", line)

    def test_build_initramfs_stages_compressed_drm_for_stock_only(self) -> None:
        import lzma

        payload = b"\x7fELFfake-drm-module-payload"
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            drm_xz = root / "drm.ko.xz"
            drm_xz.write_bytes(lzma.compress(payload))
            stock = {"source": "default", "dir": "d", "modules": {"nvidia.ko": "x"}, "uvm_loaded": True, "version": "620.70.06"}

            def fake_resolve(kbase: Path, rel: str, builtin_lines=None):
                if rel == "kernel/drivers/gpu/drm/drm.ko":
                    return ("xz", drm_xz)
                return ("builtin", None)

            out_stock = root / "stock_run"
            with mock.patch.object(vfio, "sh"), mock.patch.object(vfio, "stage_busybox"), \
                    mock.patch.object(vfio.shutil, "copy2"), mock.patch.object(vfio.shutil, "copyfile"), \
                    mock.patch.object(vfio.shutil, "which", lambda n: "/usr/bin/" + n), \
                    mock.patch.object(vfio, "stage_stock_modules", lambda *a, **k: stock), \
                    mock.patch.object(vfio, "stage_guest_kernel"), \
                    mock.patch.object(vfio, "resolve_host_kmod_kind", side_effect=fake_resolve):
                vfio.build_initramfs("true", "", "stock", out_stock, out_stock / "i.gz", out_stock / "vmlinuz")

            staged_drm = out_stock / "root/kmods/drm.ko"
            self.assertTrue(staged_drm.is_file())
            self.assertEqual(staged_drm.read_bytes(), payload)
            init_text = (out_stock / "root/init").read_text()
            self.assertIn("insmod /kmods/drm.ko 2>/dev/null || true", init_text)
            self.assertNotIn("\ninsmod /kmods/drm.ko\n", init_text)

            # Rust arm must not stage stock drm.ko.
            out_rust = root / "rust_run"
            ko = root / "nvidia_rs.ko"
            ko.write_bytes(b"KO")
            with mock.patch.object(vfio, "sh"), mock.patch.object(vfio, "stage_busybox"), \
                    mock.patch.object(vfio.shutil, "copy2"), mock.patch.object(vfio.shutil, "copyfile"), \
                    mock.patch.object(vfio.shutil, "which", lambda n: "/usr/bin/" + n), \
                    mock.patch.object(vfio, "stage_guest_kernel"), \
                    mock.patch.object(vfio, "resolve_host_kmod_kind", side_effect=fake_resolve):
                vfio.build_initramfs("true", "", "rust", out_rust, out_rust / "i.gz", out_rust / "vmlinuz", rust_ko=ko)
            self.assertFalse((out_rust / "root/kmods/drm.ko").exists())


class StageBusyboxTests(unittest.TestCase):
    """A dynamically linked busybox must bring its interpreter and libraries.

    Debian's /usr/bin/busybox is dynamic; without its ELF interpreter the guest kernel
    panics with "Failed to execute /init (error -2)" before any driver code runs. The shell
    path is covered by test_initramfs_build.py; this covers the Python harness.
    """

    def setUp(self) -> None:
        workspace = tempfile.TemporaryDirectory()
        self.addCleanup(workspace.cleanup)
        self.fs = Path(workspace.name) / "root"
        (self.fs / "usr/lib").mkdir(parents=True)
        (self.fs / "etc").mkdir()
        # Mirror build_initramfs(): lib/lib64/sbin are symlinks into usr/.
        (self.fs / "lib").symlink_to("usr/lib")
        (self.fs / "lib64").symlink_to("usr/lib64")
        (self.fs / "sbin").symlink_to("usr/sbin")

    def _staged_libs(self) -> list[str]:
        # Search the whole root (NixOS stages libs under nix/store, not usr); skip the busybox binary itself.
        return [p.name for p in self.fs.rglob("*") if p.is_file() and p.name != "busybox"]

    def test_discovers_static_busybox_and_respects_an_explicit_source(self) -> None:
        tools = self.fs.parent / "bin"
        tools.mkdir()
        for name in ("busybox", "busybox.static"):
            binary = tools / name
            binary.write_text(f"#!/bin/sh\necho {name}\n")
            binary.chmod(0o755)
        with mock.patch.dict(os.environ, PATH=f"{tools}:{os.environ['PATH']}", BUSYBOX=""):
            vfio.stage_busybox(self.fs)
            self.assertEqual((self.fs / "bin/busybox").read_bytes(), (tools / "busybox.static").read_bytes())
            with mock.patch.dict(os.environ, BUSYBOX=str(tools / "busybox")):
                vfio.stage_busybox(self.fs)
                self.assertEqual((self.fs / "bin/busybox").read_bytes(), (tools / "busybox").read_bytes())

    def _dynamic_elf(self) -> Path:
        """A dynamically linked system binary (the interpreter itself may be static)."""
        for cand in ("/bin/sh", "/usr/bin/env", "/bin/ls"):
            real = Path(cand).resolve()
            if not real.is_file():
                continue
            ldd = subprocess.run(["ldd", str(real)], capture_output=True, env={**os.environ, "LC_ALL": "C"}, check=False)
            if not any(m in ldd.stdout + ldd.stderr for m in (b"not a dynamic", b"statically linked")):
                src = Path(self.fs.parent) / "fake-busybox"
                shutil.copy2(real, src)
                return src
        self.skipTest("no dynamically linked system binary available")

    def test_dynamic_binary_stages_elf_interpreter_and_libraries(self) -> None:
        src = self._dynamic_elf()

        vfio.stage_busybox(self.fs, src=src)

        self.assertTrue((self.fs / "bin" / "busybox").is_file())
        staged = self._staged_libs()
        self.assertTrue(
            any(name.startswith("ld-linux") for name in staged),
            f"ELF interpreter was not staged: {staged}",
        )
        self.assertIn("libc.so.6", staged)

    def test_staging_works_through_the_lib_symlinks(self) -> None:
        # fs/lib is a symlink into usr/lib; creating the parent through it used to raise
        # FileExistsError and abort the build.
        src = self._dynamic_elf()

        vfio.stage_busybox(self.fs, src=src)

        self.assertTrue((self.fs / "lib").is_symlink())
        self.assertTrue((self.fs / "usr" / "lib").is_dir())

    def test_non_elf_source_copies_only_busybox(self) -> None:
        src = Path(self.fs.parent) / "shellscript"
        src.write_text("#!/bin/sh\necho hi\n")
        src.chmod(0o755)

        vfio.stage_busybox(self.fs, src=src)

        self.assertTrue((self.fs / "bin" / "busybox").is_file())
        self.assertEqual(self._staged_libs(), [])

    def test_static_busybox_detected_under_non_english_locale(self) -> None:
        # Localised ldd (de_DE) exits 1 with a translated message for static binaries; the
        # C-locale override must make it report the English text the check matches.
        src = Path(self.fs.parent) / "fake-busybox"
        shutil.copy2(sys.executable, src)

        def fake_run(cmd, **kwargs):
            env = kwargs.get("env") or {}
            if env.get("LC_ALL") == "C":
                return subprocess.CompletedProcess(cmd, 1, "", "\tnot a dynamic executable\n")
            return subprocess.CompletedProcess(
                cmd, 1, "", "\tDas Programm ist nicht dynamisch gelinkt\n"
            )

        with mock.patch.dict(vfio.os.environ, {"LC_ALL": "de_DE.UTF-8", "LANG": "de_DE.UTF-8"}):
            with mock.patch.object(vfio.subprocess, "run", side_effect=fake_run):
                vfio.stage_busybox(self.fs, src=src)

        self.assertTrue((self.fs / "bin" / "busybox").is_file())
        self.assertEqual(self._staged_libs(), [])

    def test_ldd_failure_raises_instead_of_silently_staging_only_busybox(self) -> None:
        src = Path(self.fs.parent) / "fake-busybox"
        shutil.copy2(sys.executable, src)

        with mock.patch.object(
            vfio.subprocess,
            "run",
            side_effect=subprocess.TimeoutExpired(["ldd", str(src)], 30),
        ):
            with self.assertRaises(RuntimeError) as ctx:
                vfio.stage_busybox(self.fs, src=src)
            self.assertIn("failed to inspect busybox dependencies", str(ctx.exception))

        failed = subprocess.CompletedProcess(["ldd", str(src)], 2, "", "ldd: internal error")
        with mock.patch.object(vfio.subprocess, "run", return_value=failed):
            with self.assertRaises(RuntimeError) as ctx:
                vfio.stage_busybox(self.fs, src=src)
            self.assertIn("ldd failed while inspecting busybox", str(ctx.exception))


class ValidateNvidiaGpuDeviceTests(unittest.TestCase):
    """ensure_vfio_bound must refuse non-NVIDIA or non-display PCI devices before unbinding."""

    def _mkdev(
        self,
        sysfs: Path,
        bdf: str,
        vendor: str,
        pci_class: str,
        *,
        iommu_members: list[str] | None = None,
    ) -> Path:
        dev = sysfs / "bus/pci/devices" / bdf
        dev.mkdir(parents=True, exist_ok=True)
        (dev / "vendor").write_text(vendor + "\n")
        (dev / "class").write_text(pci_class + "\n")
        if iommu_members is not None:
            grp = dev / "iommu_group/devices"
            grp.mkdir(parents=True, exist_ok=True)
            for m in iommu_members:
                (grp / m).mkdir(exist_ok=True)
        return dev

    def test_separately_grouped_audio_sibling_is_validated_and_bound(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td)
            self._mkdev(
                sysfs, "0000:2b:00.0", "0x10de", "0x030000",
                iommu_members=["0000:2b:00.0"],
            )
            self._mkdev(
                sysfs, "0000:2b:00.1", "0x10de", "0x040300",
                iommu_members=["0000:2b:00.1"],
            )
            plans = vfio.validate_vfio_targets(
                ["0000:2b:00.0"],
                sys_root=sysfs,
                audio_bdfs={"0000:2b:00.0": "0000:2b:00.1"},
            )
            self.assertEqual(plans, [["0000:2b:00.0", "0000:2b:00.1"]])

    def test_separately_grouped_audio_sibling_unisolated_blocks_all_bindings(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td)
            self._mkdev(
                sysfs, "0000:2b:00.0", "0x10de", "0x030000",
                iommu_members=["0000:2b:00.0"],
            )
            self._mkdev(
                sysfs, "0000:2b:00.1", "0x10de", "0x040300",
                iommu_members=["0000:2b:00.1", "0000:2c:00.0"],
            )
            self._mkdev(sysfs, "0000:2c:00.0", "0x8086", "0x020000")
            with mock.patch.object(vfio, "sh") as mock_sh:
                with self.assertRaisesRegex(RuntimeError, "not isolated"):
                    vfio.ensure_all_vfio_bound(
                        ["0000:2b:00.0"],
                        sys_root=sysfs,
                        audio_bdfs={"0000:2b:00.0": "0000:2b:00.1"},
                    )
                mock_sh.assert_not_called()

    def test_separately_grouped_audio_bound_to_snd_hda_intel_refuses_before_unbind(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td)
            self._mkdev(
                sysfs, "0000:2b:00.0", "0x10de", "0x030000",
                iommu_members=["0000:2b:00.0"],
            )
            aud_dir = self._mkdev(
                sysfs, "0000:2b:00.1", "0x10de", "0x040300",
                iommu_members=["0000:2b:00.1"],
            )
            drv_dir = sysfs / "bus/pci/drivers/snd_hda_intel"
            drv_dir.mkdir(parents=True)
            (aud_dir / "driver").symlink_to(drv_dir)
            with mock.patch.object(vfio, "sh") as mock_sh:
                with self.assertRaisesRegex(RuntimeError, "snd_hda_intel"):
                    vfio.ensure_all_vfio_bound(
                        ["0000:2b:00.0"],
                        sys_root=sysfs,
                        audio_bdfs={"0000:2b:00.0": "0000:2b:00.1"},
                    )
                mock_sh.assert_not_called()

    def test_separately_grouped_audio_acquired_after_preflight_refuses_without_unbind(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td)
            gpu_dir = self._mkdev(
                sysfs, "0000:2b:00.0", "0x10de", "0x030000",
                iommu_members=["0000:2b:00.0"],
            )
            aud_dir = self._mkdev(
                sysfs, "0000:2b:00.1", "0x10de", "0x040300",
                iommu_members=["0000:2b:00.1"],
            )
            vfio_dir = sysfs / "bus/pci/drivers/vfio-pci"
            vfio_dir.mkdir(parents=True)
            (vfio_dir / "bind").write_text("")
            snd_dir = sysfs / "bus/pci/drivers/snd_hda_intel"
            snd_dir.mkdir(parents=True)
            calls: list[str] = []

            def fake_sh(cmd: str, *a, **k):
                calls.append(cmd)
                if "vfio-pci/bind" in cmd and "0000:2b:00.0" in cmd:
                    (gpu_dir / "driver").symlink_to(vfio_dir)
                    # Host driver claims the separately grouped audio function after preflight.
                    (aud_dir / "driver").symlink_to(snd_dir)

            with mock.patch.object(vfio, "sh", side_effect=fake_sh):
                with self.assertRaisesRegex(RuntimeError, "acquired after preflight"):
                    vfio.ensure_all_vfio_bound(
                        ["0000:2b:00.0"],
                        sys_root=sysfs,
                        audio_bdfs={"0000:2b:00.0": "0000:2b:00.1"},
                    )
            self.assertFalse(any("0000:2b:00.1" in c for c in calls), calls)

    def test_separately_grouped_audio_sharing_group_with_usb_sibling_refuses(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td)
            self._mkdev(
                sysfs, "0000:2b:00.0", "0x10de", "0x030000",
                iommu_members=["0000:2b:00.0"],
            )
            self._mkdev(
                sysfs, "0000:2b:00.1", "0x10de", "0x040300",
                iommu_members=["0000:2b:00.1", "0000:2b:00.2"],
            )
            self._mkdev(sysfs, "0000:2b:00.2", "0x10de", "0x0c0330")
            with mock.patch.object(vfio, "sh") as mock_sh:
                with self.assertRaisesRegex(RuntimeError, "additional same-slot functions"):
                    vfio.ensure_all_vfio_bound(
                        ["0000:2b:00.0"],
                        sys_root=sysfs,
                        audio_bdfs={"0000:2b:00.0": "0000:2b:00.1"},
                    )
                mock_sh.assert_not_called()

    def test_pass_audio_for_an_audio_function_already_in_the_gpu_group_binds_it_once(self) -> None:
        gpu, aud = "0000:2b:00.0", "0000:2b:00.1"
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td)
            self._mkdev(sysfs, gpu, "0x10de", "0x030000", iommu_members=[gpu, aud])
            self._mkdev(sysfs, aud, "0x10de", "0x040300", iommu_members=[gpu, aud])
            (sysfs / "bus/pci/drivers/vfio-pci").mkdir(parents=True)
            (sysfs / "bus/pci/drivers/vfio-pci/bind").write_text("")
            plans = vfio.validate_vfio_targets([gpu], sys_root=sysfs, audio_bdfs={gpu: aud})
            self.assertEqual(plans, [[gpu, aud]])  # one entry, not appended a second time
            with mock.patch.object(vfio, "sh") as mock_sh:
                vfio.ensure_all_vfio_bound([gpu], sys_root=sysfs, audio_bdfs={gpu: aud}, expect_plans=plans)
            binds = [c.args[0] for c in mock_sh.call_args_list if c.args[0].endswith("/vfio-pci/bind")]
            self.assertEqual(sorted(b.split()[1] for b in binds), [gpu, aud])  # each function bound exactly once
            cmd = vfio.build_qemu_cmd([gpu], ram_mb=4096, hole64_gb=64, root=Path("/repo"), extra_args=[],
                                      vmlinuz=Path("/k"), initramfs=Path("/i"), companions={gpu: [m for m in plans[0] if m != gpu]})
            self.assertEqual(sum(f"host={aud}" in x for x in cmd), 1)  # and attached once

    def test_accepts_nvidia_vga_and_3d_controller_with_nvidia_audio_sibling(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td)
            self._mkdev(sysfs, "0000:26:00.0", "0x10de", "0x030000")
            self._mkdev(sysfs, "0000:26:00.1", "0x10de", "0x040300")
            self._mkdev(sysfs, "0000:b3:00.0", "0x10de", "0x030200")
            vfio.validate_nvidia_gpu_device(
                "0000:26:00.0", ["0000:26:00.0", "0000:26:00.1"], sys_root=sysfs
            )
            vfio.validate_nvidia_gpu_device("0000:b3:00.0", ["0000:b3:00.0"], sys_root=sysfs)

    def test_refuses_nvme_and_nic_before_calling_sh_unbind(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td)
            self._mkdev(
                sysfs, "0000:01:00.0", "0x144d", "0x010802", iommu_members=["0000:01:00.0"]
            )
            self._mkdev(
                sysfs, "0000:04:00.0", "0x8086", "0x020000", iommu_members=["0000:04:00.0"]
            )
            with mock.patch.object(vfio, "sh") as mock_sh:
                for bdf in ("0000:01:00.0", "0000:04:00.0"):
                    with self.assertRaises(RuntimeError) as ctx:
                        vfio.ensure_vfio_bound(bdf, sys_root=sysfs)
                    self.assertIn("not an NVIDIA display/compute GPU", str(ctx.exception))
                mock_sh.assert_not_called()

    def test_refuses_nvidia_audio_function_as_primary_target(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td)
            self._mkdev(
                sysfs,
                "0000:26:00.1",
                "0x10de",
                "0x040300",
                iommu_members=["0000:26:00.0", "0000:26:00.1"],
            )
            with mock.patch.object(vfio, "sh") as mock_sh:
                with self.assertRaises(RuntimeError) as ctx:
                    vfio.ensure_vfio_bound("0000:26:00.1", sys_root=sysfs)
                self.assertIn("not an NVIDIA display/compute GPU", str(ctx.exception))
                mock_sh.assert_not_called()

    def test_refuses_non_nvidia_same_slot_sibling_in_iommu_group(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td)
            self._mkdev(
                sysfs,
                "0000:26:00.0",
                "0x10de",
                "0x030000",
                iommu_members=["0000:26:00.0", "0000:26:00.1"],
            )
            self._mkdev(sysfs, "0000:26:00.1", "0x8086", "0x040300")
            with mock.patch.object(vfio, "sh") as mock_sh:
                with self.assertRaises(RuntimeError) as ctx:
                    vfio.ensure_vfio_bound("0000:26:00.0", sys_root=sysfs)
                self.assertIn("non-NVIDIA device", str(ctx.exception))
                mock_sh.assert_not_called()

    def test_multi_bdf_refuses_second_invalid_group_before_unbinding_first(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td)
            # First GPU is valid and bound to another driver.
            dev1 = self._mkdev(
                sysfs,
                "0000:26:00.0",
                "0x10de",
                "0x030000",
                iommu_members=["0000:26:00.0"],
            )
            drv_dir = sysfs / "bus/pci/drivers/nouveau"
            drv_dir.mkdir(parents=True)
            (dev1 / "driver").symlink_to(drv_dir)

            # Second GPU has a foreign-vendor same-slot sibling.
            self._mkdev(
                sysfs,
                "0000:27:00.0",
                "0x10de",
                "0x030000",
                iommu_members=["0000:27:00.0", "0000:27:00.1"],
            )
            self._mkdev(sysfs, "0000:27:00.1", "0x8086", "0x040300")

            with mock.patch.object(vfio, "sh") as mock_sh:
                with self.assertRaises(RuntimeError) as ctx:
                    vfio.ensure_all_vfio_bound(
                        ["0000:26:00.0", "0000:27:00.0"], sys_root=sysfs
                    )
                self.assertIn("non-NVIDIA device", str(ctx.exception))
                mock_sh.assert_not_called()

    def test_host_framebuffer_refuses_before_unbind_even_when_forced(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td)
            gpu = self._mkdev(
                sysfs, "0000:26:00.0", "0x10de", "0x030000",
                iommu_members=["0000:26:00.0"],
            )
            fb = sysfs / "class/graphics/fb0"
            fb.mkdir(parents=True)
            (fb / "device").symlink_to(gpu)
            with mock.patch.object(vfio, "sh") as mock_sh:
                for force in (False, True):
                    with self.assertRaisesRegex(RuntimeError, "host framebuffer fb0"):
                        vfio.ensure_vfio_bound("0000:26:00.0", force_unbind=force, sys_root=sysfs)
                mock_sh.assert_not_called()

    def test_framebuffer_on_another_gpu_does_not_block_target(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td)
            self._mkdev(sysfs, "0000:26:00.0", "0x10de", "0x030000")
            other = self._mkdev(sysfs, "0000:27:00.0", "0x10de", "0x030000")
            fb = sysfs / "class/graphics/fb0"
            fb.mkdir(parents=True)
            (fb / "device").symlink_to(other)
            vfio.check_no_gpu_framebuffer("0000:26:00.0", sys_root=sysfs)

    def test_second_gpu_framebuffer_blocks_all_bindings(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td)
            for bdf in ("0000:26:00.0", "0000:27:00.0"):
                self._mkdev(sysfs, bdf, "0x10de", "0x030000", iommu_members=[bdf])
            fb = sysfs / "class/graphics/fb0"
            fb.mkdir(parents=True)
            (fb / "device").symlink_to(sysfs / "bus/pci/devices/0000:27:00.0")
            with mock.patch.object(vfio, "sh") as mock_sh:
                with self.assertRaisesRegex(RuntimeError, "host framebuffer fb0"):
                    vfio.ensure_all_vfio_bound(
                        ["0000:26:00.0", "0000:27:00.0"], sys_root=sysfs
                    )
                mock_sh.assert_not_called()


class CodeRabbitShortWriteQuoteTests(unittest.TestCase):
    def test_short_writes_hash_only_the_bytes_written(self) -> None:
        import hashlib

        real = os.fdopen

        class Short:
            def __init__(self, f):
                self.f = f

            def write(self, b):
                return self.f.write(bytes(b)[:3])  # at most 3 bytes per call

            def __getattr__(self, n):
                return getattr(self.f, n)

            def __enter__(self):
                return self

            def __exit__(self, *a):
                self.f.close()

        with tempfile.TemporaryDirectory() as td:
            log = Path(td) / "l.log"
            d = hashlib.sha256()
            with mock.patch.object(vfio.os, "fdopen", lambda *a, **k: Short(real(*a, **k))):
                vfio.run_qemu_streaming([sys.executable, "-c", "print('hello world')"], log, 5.0, digest=d)
            self.assertEqual(log.read_bytes(), b"hello world\n")
            self.assertEqual(d.hexdigest(), hashlib.sha256(log.read_bytes()).hexdigest())

        class Failing(Short):
            def write(self, b):  # takes 2 bytes, then the disk is full
                if getattr(self, "n", 0):
                    raise OSError(28, "No space left on device")
                self.n = 1
                return self.f.write(bytes(b)[:2])

        with tempfile.TemporaryDirectory() as td:
            d = hashlib.sha256()
            with mock.patch.object(vfio.os, "fdopen", lambda *a, **k: Failing(real(*a, **k))):
                with self.assertRaises(OSError):
                    vfio.run_qemu_streaming([sys.executable, "-c", "print('hello world')"], Path(td) / "l.log", 5.0, digest=d)
            self.assertEqual(d.hexdigest(), hashlib.sha256((Path(td) / "l.log").read_bytes()).hexdigest())
    def test_missing_cpio_is_an_error_not_an_empty_initramfs(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            out = Path(td)
            with mock.patch.object(vfio, "sh") as sh_, mock.patch.object(vfio, "stage_busybox"), \
                    mock.patch.object(vfio.shutil, "copy2"), mock.patch.object(vfio.shutil, "copyfile"), \
                    mock.patch.object(vfio.shutil, "which", lambda n: None if n == "cpio" else "/usr/bin/" + n), \
                    mock.patch.object(vfio, "resolve_host_kmod_kind", lambda *a, **k: ("builtin", None)):
                with self.assertRaisesRegex(FileNotFoundError, "cpio"):
                    vfio.build_initramfs("true", "", "rust", out, out / "i.gz", out / "vmlinuz", rust_ko=out / "k.ko")
            sh_.assert_not_called()

    def test_initramfs_cpio_command_quotes_paths(self) -> None:
        cmds = []
        with tempfile.TemporaryDirectory(prefix="a b ' ") as td:
            out = Path(td)
            with mock.patch.object(vfio, "sh", lambda c, *a, **k: cmds.append(c)), mock.patch.object(
                vfio, "stage_busybox"
            ), mock.patch.object(vfio.shutil, "copy2"), mock.patch.object(vfio.shutil, "copyfile"), \
                    mock.patch.object(vfio.shutil, "which", lambda n: "/usr/bin/cpio"), mock.patch.object(
                vfio, "resolve_host_kmod_kind", lambda *a, **k: ("builtin", None)
            ):
                vfio.build_initramfs("true", "", "rust", out, out / "i r.gz", out / "vmlinuz", rust_ko=out / "k.ko")
        cpio = [c for c in cmds if "cpio" in c]
        self.assertEqual(len(cpio), 1)
        lexer = shlex.shlex(cpio[0], posix=True, punctuation_chars=True)
        lexer.whitespace_split = True
        tokens = list(lexer)
        self.assertEqual(tokens[:4], ["(", "cd", str(out / "root"), "&&"])
        archive = str(out / "i r.gz")
        gzip_index = tokens.index("gzip")
        self.assertEqual(tokens[gzip_index:gzip_index + 7],
                         ["gzip", "-n", "-1", "<", archive + ".cpio", ">", archive])
class MainArmsTests(unittest.TestCase):
    """main() itself: how each way _main can end before the hardware phase is published and exited."""

    def _main_ends_with(self, exc: BaseException, signum=None):
        td = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, td, True)
        self.addCleanup(vfio._PREPARE.clear)
        rep = td / "report.json"
        vfio._PREPARE.clear()
        vfio._PREPARE.update(report=rep, ident={"run_id": "i", "phase": "prepare", "live_children": []})
        fake = vfio.SignalFlag()
        fake.signum = signum
        restored = []
        fake.restore = lambda: restored.append(True)

        def boom(flag):
            raise exc
        outcome = None
        with mock.patch.object(vfio, "SignalFlag", lambda: fake), mock.patch.object(vfio, "_main", boom), \
                contextlib.redirect_stderr(io.StringIO()):
            try:
                outcome = vfio.main()
            except BaseException as raised:  # noqa: BLE001 - the arm under test re-raises
                outcome = raised
        self.assertEqual(restored, [True])  # the handlers are always put back
        return outcome, json.loads(rep.read_text())

    def test_interrupted_exits_with_128_plus_the_signal_and_publishes_interrupted(self) -> None:
        rc, rep = self._main_ends_with(vfio.Interrupted(2))
        self.assertEqual((rc, rep["state"], rep["passed"]), (130, "interrupted", False))

    def test_a_refusal_publishes_refused_and_exits_through_systemexit(self) -> None:
        out, rep = self._main_ends_with(SystemExit(2))
        self.assertIsInstance(out, SystemExit)
        self.assertEqual((rep["state"], rep["passed"]), ("refused", False))

    def test_an_exception_publishes_refused_and_propagates(self) -> None:
        out, rep = self._main_ends_with(ValueError("boom"))
        self.assertIsInstance(out, ValueError)
        self.assertEqual((rep["state"], rep["error"]), ("refused", "ValueError: boom"))

    def test_a_stuck_host_step_is_published_as_errored_with_its_pids(self) -> None:
        stuck = vfio.QemuStillRunning(7, "stuck", [vfio.live_child("host_step", 7, True)])
        out, rep = self._main_ends_with(stuck, signum=2)  # even with a signal: the PIDs matter more
        self.assertIs(out, stuck)
        self.assertEqual((rep["state"], rep["live_children"][0]["pid"]), ("errored", 7))

    def test_a_signal_beats_the_exception_a_dying_host_tool_raised(self) -> None:
        for exc in (subprocess.CalledProcessError(1, "zstd"), SystemExit(2)):
            rc, rep = self._main_ends_with(exc, signum=2)
            self.assertEqual((rc, rep["state"]), (130, "interrupted"), exc)


class MainEndToEndTests(unittest.TestCase):
    """_main run for real: prepare, lock, bind, QEMU, final report. Injected: the sysfs root, euid, the
    taint file, the host-step runner (`sh`), the initramfs build, the git tree identity and a stub QEMU.
    The injected sysfs root carries every device the run reads or writes; the host's sysfs is read only
    by helpers that tolerate its absence (BAR sizes, which fall back to their floor). No /dev/vfio and no
    /dev/nvidia* is opened."""
    BDFS = ("0000:01:00.0", "0000:02:00.0")
    # The guest's end of the run: it records what it sees of the lock and of the runner's report while it lives.
    STUB_HEAD = (
        "import fcntl,json,os,pathlib,sys,time\n"
        "pathlib.Path(sys.argv[1]).write_text(str(os.getpid()))\n"
        "inherited = [os.path.realpath('/proc/self/fd/' + f) for f in os.listdir('/proc/self/fd')]\n"
        "for d in sys.argv[3:]:\n"
        "    if not os.path.isdir(d): continue\n"
        "    fd = os.open(d, os.O_RDONLY | os.O_DIRECTORY)\n"
        "    try:\n        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB); print('LOCK_FREE', d)\n"
        "    except OSError:\n        print('LOCK_HELD', d)\n"
        "    print('LOCK_FD_PASSED' if os.path.realpath(d) in inherited else 'LOCK_FD_MISSING', d)\n"
        "rep = json.loads(pathlib.Path(sys.argv[2]).read_text())\n"
        "print('REPORT_STATE', rep['state'], 'PIDS', [c['pid'] for c in rep['live_children']], 'ME', os.getpid())\n"
        "print('NV_RS_VFIO_BOOT_OK')\n")
    STUB_OK = STUB_HEAD + "print('NV_RS_VFIO_RUN_END rc=0'); print('NV_RS_VFIO_RMMOD_OK')"

    def _run(self, *, fail_bind: str = "", signal_on_bind: str = "", bdfs=BDFS, stub: str = "", timeout: str = "30",
             signal_after: float = 0.0, trees=None, extra_argv=(), stock_module: bool = False, stock_version="580.1",
             stock_uvm_staged: bool = True, ram_mb: str = "", cpu: str = "host",
             taint: str = "0", taint_after_build: str = "", userspace=None,
             taint_on_bind: str = "", with_audio: bool = False, audio_in_group: bool = False, taint_after_qemu: str = "",
             through_main: bool = False, real_devices: bool = False, with_default_suite: bool = True):
        td = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, td, True)
        sysfs, repo, ran = td / "sys", td / "repo", td / "qemu-ran"
        (sysfs / "bus/pci/drivers/nouveau").mkdir(parents=True)
        for b in bdfs:
            d = sysfs / "bus/pci/devices" / b
            (d / "iommu_group/devices").mkdir(parents=True)
            (d / "iommu_group/devices" / b).write_text("")
            (d / "vendor").write_text("0x10de\n")
            (d / "class").write_text("0x030200\n")
            (d / "driver").symlink_to(sysfs / "bus/pci/drivers/nouveau")
            if with_audio:  # the card's HDA function sits in its own IOMMU group unless audio_in_group is set
                a = sysfs / "bus/pci/devices" / (b[:-1] + "1")
                if audio_in_group:
                    (d / "iommu_group/devices" / a.name).write_text("")
                    a.mkdir(parents=True)
                    (a / "iommu_group").symlink_to(d / "iommu_group")
                else:
                    (a / "iommu_group/devices").mkdir(parents=True)
                    (a / "iommu_group/devices" / a.name).write_text("")
                (a / "vendor").write_text("0x10de\n")
                (a / "class").write_text("0x040300\n")
        (repo / "kernel-open").mkdir(parents=True)
        (repo / vfio.LIVE_RUST_MODULE).write_bytes(b"KO")
        (repo / vfio.LIVE_RUST_HELPER).write_bytes(b"HELPER")
        if with_default_suite:
            for rel in vfio.DEFAULT_GUEST_ARTIFACTS:
                p_art = repo / rel
                p_art.parent.mkdir(parents=True, exist_ok=True)
                p_art.write_bytes(b"ART")
        (td / "taint").write_text(taint + "\n")
        flag = vfio.SignalFlag()
        steps: list = []
        self.calls = calls = {"host_fds": [], "qemu_build": None}
        ens = mock.MagicMock(wraps=vfio.ensure_all_vfio_bound)
        stream = mock.MagicMock(wraps=vfio.run_qemu_streaming)
        lifecycle = mock.MagicMock(wraps=vfio.run_lifecycle)
        if stock_module:
            (repo / "target/stock-580-kmods").mkdir(parents=True)
            (repo / "target/stock-580-kmods/nvidia.ko").write_bytes(b"NV")

        def fake_sh(cmd, check=True, timeout=60):
            steps.append(cmd)
            calls["host_fds"].append(list(vfio.HOST_STEP_FDS))
            m = re.search(r"(0000:[0-9a-f:.]+)", cmd)
            bdf = m.group(1) if m else None
            link = sysfs / "bus/pci/devices" / str(bdf) / "driver"
            if cmd.startswith("modprobe"):
                (sysfs / "bus/pci/drivers/vfio-pci").mkdir(exist_ok=True)
                (sysfs / "bus/pci/drivers/vfio-pci/bind").write_text("")
            elif cmd.endswith("/unbind"):
                link.unlink()
            elif cmd.endswith("/vfio-pci/bind"):
                if bdf == fail_bind:
                    raise subprocess.CalledProcessError(1, cmd)
                link.symlink_to(sysfs / "bus/pci/drivers/vfio-pci")
                if taint_on_bind and bdf == taint_on_bind.split("=")[0]:  # this device's switch oopsed the host
                    (td / "taint").write_text(taint_on_bind.split("=")[1] + "\n")
                if bdf == signal_on_bind:
                    flag.signum = signal.SIGTERM
            return subprocess.CompletedProcess(cmd, 0, "", "")

        def fake_initramfs(guest_cmd, extra, driver, work, initramfs_path, vmlinuz_path, *a, rust_ko=None, **k):
            calls["initramfs"] = {"args": (guest_cmd, extra, driver, *a), **k}
            vmlinuz_path.write_bytes(b"K")
            initramfs_path.write_bytes(b"I")
            if taint_after_build:  # the host driver oopses while staging and digests run
                (td / "taint").write_text(taint_after_build + "\n")
            if driver == "rust" and not (rust_ko is not None and rust_ko.read_bytes() == b"KO"):
                raise AssertionError("the Rust driver must be staged from the copied module")  # not `assert`: survives -O
            return ({"source": "default", "dir": "d", "modules": {}, "uvm_staged": stock_uvm_staged,
                     "uvm_loaded": False if not stock_uvm_staged else None, "version": stock_version}
                    if driver == "stock" else None)

        stub = stub or self.STUB_OK
        if taint_after_qemu:  # the guest's run is over and the host has oopsed meanwhile
            stub += f"\nopen({str(td / 'taint')!r}, 'w').write({taint_after_qemu!r})"
        run_dir = td / "run"
        argv = ["run_vfio_guest.py", "--out-dir", str(run_dir), "--timeout", timeout, "--cmd", "true"]
        for b in bdfs:
            argv += ["--bdf", b]
        argv += list(extra_argv)

        real_build = vfio.build_qemu_cmd

        def real_plan_args(c):
            # the parts of the REAL command line that fix the guest: where the devices sit, and what is
            # injected into them. The stub ignores them; the tests that need them read them back from argv.
            keep = ("-machine", "-device", "-acpitable", "-fw_cfg")
            return [y for i, y in enumerate(c) if y in keep or (i and c[i - 1] in keep)]

        def fake_qemu(*a, **k):
            calls["qemu_build"] = (a, k)
            return [sys.executable, "-c", stub, str(ran), str(run_dir / "report.json"),
                    *[str(sysfs / "bus/pci/devices" / b) for b in bdfs],
                    # with a ROM: the device plan of the REAL command line (the stub ignores it)
                    # --romfile rewrites the device arguments, so those tests need the real ones;
                    # real_devices asks for them without changing anything else: --acpi-rom reads back both
                    # the addresses its _ROM table names and the -acpitable/-fw_cfg options that carry them
                    *(real_plan_args(real_build(*a, **k)) if (k.get("romfile") or real_devices) else [])]
        out = io.StringIO()
        (td / "bin").mkdir()
        (td / "bin/qemu-system-x86_64").write_text("#!/bin/sh\nexit 0\n")
        (td / "bin/qemu-system-x86_64").chmod(0o755)
        (td / "kvm").write_text("")
        with mock.patch.object(vfio, "ROOT", repo), mock.patch.object(vfio.os, "geteuid", return_value=0), \
                mock.patch.object(vfio, "KVM_DEVICE", td / "kvm"), mock.patch.object(vfio, "HOST_FIRMWARE_DIRS", ("nonexistent/fw",)), \
                mock.patch.object(vfio, "sh", fake_sh), mock.patch.object(vfio, "build_initramfs", fake_initramfs), \
                mock.patch.object(vfio, "tree_identity", (lambda *a: next(trees)) if trees else (lambda *a: {"head": "h", "diff_sha256": "d", "untracked_sha256": "u"})), \
                mock.patch.object(vfio, "build_qemu_cmd", fake_qemu), mock.patch.object(vfio, "ensure_all_vfio_bound", ens), \
                mock.patch.object(vfio, "run_qemu_streaming", stream), mock.patch.object(vfio, "run_lifecycle", lifecycle), \
                mock.patch.object(vfio, "module_version", lambda ko: "580.178.04"), \
                mock.patch.object(vfio, "host_userspace_digests", userspace or (lambda *a: {"/usr/bin/nvidia-smi": "h"})), \
                mock.patch.dict(os.environ, {"NV_RS_VM_CPU": cpu, "NV_RS_VM_RAM_MB": ram_mb,
                                             "SUDO_UID": str(os.getuid()), "PATH": f"{td / 'bin'}:{os.environ['PATH']}"}), mock.patch.object(sys, "argv", argv), \
                contextlib.redirect_stdout(out):
            if signal_after:  # event driven: signal once the guest process has really started, not after a guessed delay
                def _when_started() -> None:
                    end = time.monotonic() + 30
                    while not ran.exists() and time.monotonic() < end:
                        time.sleep(0.02)
                    flag.signum = signal.SIGTERM
                threading.Thread(target=_when_started, daemon=True).start()
            try:
                if through_main:
                    real_main = vfio._main
                    with mock.patch.object(vfio, "SignalFlag", return_value=flag), \
                            mock.patch.object(vfio, "_main", lambda f: real_main(f, sysfs, td / "taint")):
                        rc = vfio.main()
                else:
                    rc = vfio._main(flag, sysfs, td / "taint")
            except OSError as exc:
                if not through_main:
                    raise
                calls["prepare_exception"] = exc
                rc = 1
            except SystemExit as exc:
                rc = exc.code
            except (subprocess.CalledProcessError, RuntimeError):
                rc = 1  # re-raised to main(), which exits non-zero; the report is already published
            finally:
                flag.restore()
        report = json.loads((run_dir / "report.json").read_text()) if (run_dir / "report.json").exists() else None
        drivers = {b: vfio.bound_driver(b, sys_root=sysfs) for b in bdfs}
        calls.update(ensure=ens.call_args, stream=stream.call_args, lifecycle=lifecycle.call_args, sysfs=sysfs, td=td,
                     stdout=out.getvalue())
        return rc, report, drivers, ran.exists(), steps

    def test_prepare_directory_fsync_failure_finalizes_visible_started_report(self) -> None:
        self.addCleanup(vfio._PREPARE.clear)
        vfio._PREPARE.clear()
        real_fsync = os.fsync
        injected = []

        def fail_first_report_directory_sync(fd):
            path = Path(os.readlink(f"/proc/self/fd/{fd}")) / "report.json"
            if not injected and path.is_file():
                if json.loads(path.read_text())["state"] == "started":
                    injected.append(path)
                    raise OSError(errno.EIO, "injected directory fsync failure")
            return real_fsync(fd)

        with mock.patch.object(vfio.os, "fsync", fail_first_report_directory_sync):
            rc, report, drivers, qemu_ran, steps = self._run(through_main=True)
        self.assertEqual(len(injected), 1)
        self.assertEqual(self.calls["prepare_exception"].errno, errno.EIO)
        self.assertNotEqual(rc, 0)
        self.assertEqual((report["phase"], report["state"], report["passed"]), ("prepare", "refused", False))
        self.assertIn("injected directory fsync failure", report["error"])
        self.assertEqual((qemu_ran, steps), (False, []))
        self.assertEqual(drivers, {b: "nouveau" for b in self.BDFS})
        self.assertIsNone(self.calls["ensure"])
        self.assertNotIn("initramfs", self.calls)
        self.assertEqual(vfio._PREPARE, {})

    def test_all_devices_bind_qemu_passes_and_the_report_says_passed(self) -> None:
        rc, report, drivers, qemu_ran, _ = self._run()
        self.assertEqual((rc, report["state"], report["passed"]), (0, "passed", True), report)
        self.assertTrue(qemu_ran)
        self.assertEqual(drivers, {b: "vfio-pci" for b in self.BDFS})
        self.assertEqual([(x["bdf"], x["before"], x["after"]) for x in report["bindings"]],
                         [(b, "nouveau", "vfio-pci") for b in self.BDFS])
        self.assertEqual(report["rust_module"]["sha256"], hashlib.sha256(b"KO").hexdigest())
        self.assertEqual(report["live_children"], [])
        cfg = report["config"]
        for key in ("cpu_effective", "hole64_gb", "pcie_switch", "kernel_sha256", "romfile_sha256", "tree", "ignored_inputs", "host_userspace",
                    "home_mount_stat", "extra_blk_stat"):
            self.assertIn(key, cfg)
        self.assertEqual(cfg["kernel_sha256"], hashlib.sha256(b"K").hexdigest())
        self.assertEqual(cfg["tree"]["head"], "h")

    def test_a_host_oops_while_the_guest_ran_is_not_a_pass(self) -> None:
        for value, needle in (("128\n", "oops taint bit set (128)"), ("junk", "cannot read the host taint")):
            rc, report, _, qemu_ran, _ = self._run(taint_after_qemu=value)
            self.assertTrue(qemu_ran)
            self.assertNotEqual(rc, 0, value)
            self.assertEqual((report["state"], report["passed"], report["host_oops_or_unknown_taint"]), ("failed", False, True), value)
            self.assertIn(needle, report["host_oops_error"])
        rc, report, *_ = self._run(taint_after_qemu="0\n")
        self.assertEqual((rc, report["passed"], report["host_oops_or_unknown_taint"], report["host_oops_error"]), (0, True, False, None))

    def test_an_unknown_identity_refusal_names_the_unreadable_path(self) -> None:
        err = io.StringIO()
        bad = {"/usr/lib/libnvidia-dangling.so.580": None}
        with contextlib.redirect_stderr(err):
            rc, report, _, qemu_ran, steps = self._run(userspace=lambda *a: bad)
        self.assertNotEqual(rc, 0)
        self.assertIn("unreadable: /usr/lib/libnvidia-dangling.so.580", err.getvalue())
        self.assertEqual((qemu_ran, steps), (False, []))

    def test_two_requested_functions_of_one_slot_with_companions_are_refused_before_any_lock_or_unbind(self) -> None:
        bdfs = ("0000:01:00.0", "0000:01:00.1")
        plan = [[b for b in bdfs]] * 2  # both functions are display functions of one IOMMU group
        err = io.StringIO()
        with mock.patch.object(vfio, "validate_vfio_targets", lambda *a, **k: plan), contextlib.redirect_stderr(err):
            rc, report, drivers, qemu_ran, steps = self._run(bdfs=bdfs, extra_argv=("--with-companions",))
        self.assertNotEqual(rc, 0)
        self.assertIn("also as a companion", err.getvalue())
        self.assertEqual((qemu_ran, steps), (False, []))
        self.assertEqual(drivers, {b: "nouveau" for b in bdfs})

    def test_missing_default_suite_or_cubin_is_refused_before_any_lock_or_unbind(self) -> None:
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            rc, report, drivers, qemu_ran, steps = self._run(
                with_default_suite=False, extra_argv=("--cmd", vfio.DEFAULT_GUEST_CMD),
            )
        self.assertEqual(rc, 2)
        self.assertIn("cuda-parity-suite", err.getvalue())
        self.assertEqual((report, qemu_ran, steps), (None, False, []))
        self.assertEqual(drivers, {b: "nouveau" for b in self.BDFS})

    def test_lock_all_failure_publishes_hardware_refused_report(self) -> None:
        err = io.StringIO()
        with mock.patch.object(vfio, "lock_all", side_effect=ValueError("GPU 0000:01:00.0 is locked by another run")), \
                contextlib.redirect_stderr(err):
            rc, report, drivers, qemu_ran, steps = self._run()
        self.assertEqual(rc, 2)
        self.assertIsNotNone(report)
        self.assertEqual((report["phase"], report["state"], report["passed"], report["live_children"]),
                         ("hardware", "refused", False, []))
        self.assertIn("locked by another run", report["error"])
        self.assertEqual((qemu_ran, steps), (False, []))
        self.assertEqual(drivers, {b: "nouveau" for b in self.BDFS})

    def test_main_installs_signal_flag_before_running(self) -> None:
        events: list[str] = []
        real_install = vfio.SignalFlag.install
        real_restore = vfio.SignalFlag.restore

        def spy_install(flag_self):
            events.append("install")
            return real_install(flag_self)

        def spy_restore(flag_self):
            events.append("restore")
            return real_restore(flag_self)

        with mock.patch.object(vfio.SignalFlag, "install", spy_install), \
                mock.patch.object(vfio.SignalFlag, "restore", spy_restore), \
                mock.patch.object(vfio, "lock_all", side_effect=lambda *_a, **_kw: (events.append("lock_all"), [])[1]):
            rc, report, *_ = self._run(through_main=True)
        self.assertEqual((rc, report["passed"]), (0, True))
        # First "restore" is main()'s finally block; second is _run()'s own test cleanup.
        self.assertEqual(events, ["install", "lock_all", "restore", "restore"])

    def test_host_firmware_digests_hashes_present_dirs_and_marks_missing_absent(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td).resolve()
            fw = root / "fw_present"
            fw.mkdir()
            (fw / "gsp.bin").write_bytes(b"GSPFW")
            present_rel = str(fw).lstrip("/")
            missing_rel = str(root / "fw_absent").lstrip("/")
            with mock.patch.object(vfio, "HOST_FIRMWARE_DIRS", (present_rel, missing_rel)):
                got = vfio.host_firmware_digests()
            self.assertEqual(got["/" + missing_rel], "absent")
            self.assertRegex(str(got["/" + present_rel]), r"^[0-9a-f]{64}$")
            (fw / "gsp.bin").write_bytes(b"CHANGED")
            with mock.patch.object(vfio, "HOST_FIRMWARE_DIRS", (present_rel, missing_rel)):
                got2 = vfio.host_firmware_digests()
            self.assertNotEqual(got["/" + present_rel], got2["/" + present_rel])

    def test_a_rust_module_rebuilt_after_staging_is_refused_before_any_lock_or_unbind(self) -> None:
        empty = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, empty, True)
        staged = {**vfio.ignored_inputs(empty), vfio.LIVE_RUST_MODULE: hashlib.sha256(b"KO").hexdigest(),
                  vfio.LIVE_RUST_HELPER: hashlib.sha256(b"HELPER").hexdigest()}
        for rebuilt in (vfio.LIVE_RUST_MODULE, vfio.LIVE_RUST_HELPER):
            live = {**staged, rebuilt: "0" * 64}
            err = io.StringIO()
            with self.subTest(rebuilt=rebuilt), mock.patch.object(vfio, "ignored_inputs", lambda *a, live=live: live), \
                    contextlib.redirect_stderr(err):
                rc, report, drivers, qemu_ran, steps = self._run()
                self.assertNotEqual(rc, 0)
                self.assertIn(f"is not the live {rebuilt}", err.getvalue())
                self.assertEqual((qemu_ran, steps), (False, []))
        with mock.patch.object(vfio, "ignored_inputs", lambda *a: staged):  # the same modules: the run goes on
            rc, report, *_ = self._run()
        self.assertEqual((rc, report["passed"]), (0, True))

    def test_an_empty_option_value_is_refused_not_read_as_not_given(self) -> None:
        for argv in (("--cmd", ""), ("--expect-stock-version", ""), ("--romfile", ""), ("--home-mount", ""),
                     ("--out-dir", ""), ("--driver", "stock", "--stock-kmods-dir", ""), ("--extra-blk", ":/mnt")):
            rc, report, drivers, qemu_ran, steps = self._run(extra_argv=argv, stock_module=True)
            self.assertNotEqual(rc, 0, argv)
            self.assertEqual((report, qemu_ran, steps), (None, False, []), argv)
            self.assertEqual(drivers, {b: "nouveau" for b in self.BDFS}, argv)

    def test_a_serial_stream_cut_at_the_rc_marker_keeps_the_timed_out_result(self) -> None:
        stub = self.STUB_HEAD + "sys.stdout.write('NV_RS_VFIO_RUN_END rc='); sys.stdout.flush(); time.sleep(60)"
        _, report, _, _, _ = self._run(stub=stub, timeout="1")
        self.assertEqual((report["state"], report["timed_out"], report["passed"]), ("timed_out", True, False), report)
        self.assertIsNone(report["guest_run_rc"])
        self.assertIn("log_sha256", report)
        self.assertTrue(self._log(report).rstrip("\n").endswith("NV_RS_VFIO_RUN_END rc="), "the stream was not cut at the marker")

    def test_pass_audio_joins_the_lock_set_the_binding_record_the_taint_check_and_the_qemu_companions(self) -> None:
        gpu, aud = "0000:01:00.0", "0000:01:00.1"
        rc, report, drivers, qemu_ran, steps = self._run(bdfs=(gpu,), extra_argv=["--pass-audio"], with_audio=True)
        self.assertEqual(rc, 0, report)
        self.assertEqual([b["bdf"] for b in report["bindings"]], [gpu, aud])  # the audio function is bound and recorded
        self.assertTrue(report["config"]["pass_audio"])
        self.assertEqual(self.calls["qemu_build"][1]["companions"], {gpu: [aud]})  # only the HDA function, from the plan
        self.assertEqual(max(len(f) for f in self.calls["host_fds"]), 2)  # one PCI lock per plan member, audio included
        rc, report, drivers, qemu_ran, steps = self._run(bdfs=(gpu,), extra_argv=["--pass-audio"], with_audio=True,
                                                         taint_on_bind=f"{gpu}=128")
        self.assertNotEqual(rc, 0)  # the taint check also guards the audio function's switch
        self.assertEqual([b["bdf"] for b in report["bindings"]], [gpu])
        self.assertFalse(qemu_ran)
        self.assertFalse(any(aud in c for c in steps))

    def test_pass_audio_records_effective_attachment_not_raw_flag(self) -> None:
        gpu = "0000:01:00.0"
        # --pass-audio on a GPU with no .1 HDA sibling passes no audio device -> config.pass_audio is False.
        rc, report, _, _, _ = self._run(bdfs=(gpu,), extra_argv=["--pass-audio"], with_audio=False)
        self.assertEqual(rc, 0, report)
        self.assertIs(report["config"]["pass_audio"], False)
        self.assertEqual(self.calls["qemu_build"][1]["companions"], {})

        # --with-companions when .1 sits in a separate IOMMU group does not attach .1 -> config.pass_audio is False.
        rc, report, _, _, _ = self._run(bdfs=(gpu,), extra_argv=["--with-companions"], with_audio=True, audio_in_group=False)
        self.assertEqual(rc, 0, report)
        self.assertIs(report["config"]["pass_audio"], False)
        self.assertEqual(self.calls["qemu_build"][1]["companions"], {gpu: []})

        # --with-companions on a GPU with an in-group .1 HDA sibling attaches it -> config.pass_audio is True.
        rc, report, _, _, _ = self._run(bdfs=(gpu,), extra_argv=["--with-companions"], with_audio=True, audio_in_group=True)
        self.assertEqual(rc, 0, report)
        self.assertIs(report["config"]["pass_audio"], True)
        self.assertEqual(self.calls["qemu_build"][1]["companions"], {gpu: ["0000:01:00.1"]})

    def test_an_oops_taint_during_the_switches_stops_before_the_next_device_and_before_qemu(self) -> None:
        first, last = self.BDFS
        rc, report, drivers, qemu_ran, steps = self._run(taint_on_bind=f"{first}=128")  # between two devices
        self.assertNotEqual(rc, 0)
        self.assertIn("oops taint", report["error"])
        self.assertEqual(drivers[last], "nouveau")  # the next device was never touched
        self.assertFalse(any(last in c for c in steps))
        self.assertEqual([b["bdf"] for b in report["bindings"]], [first], report)  # the report keeps the binding record
        self.assertFalse(qemu_ran)
        rc, report, drivers, qemu_ran, _ = self._run(taint_on_bind=f"{last}=128")  # after the last switch, before QEMU
        self.assertNotEqual(rc, 0)
        self.assertIn("launching QEMU", report["error"])
        self.assertEqual([b["bdf"] for b in report["bindings"]], [first, last], report)
        self.assertFalse(qemu_ran)

    def test_an_oops_taint_that_appears_during_prepare_stops_before_any_unbind(self) -> None:
        rc, report, drivers, qemu_ran, steps = self._run(taint_after_build="128")
        self.assertNotEqual(rc, 0)
        self.assertEqual((report["state"], report["passed"]), ("refused", False), report)
        self.assertIn("oops taint", report["error"])
        self.assertEqual((qemu_ran, steps), (False, []))  # no unbind, no modprobe: nothing touched the host driver
        self.assertEqual(drivers, {b: "nouveau" for b in self.BDFS})

    def test_a_failing_bind_never_reaches_qemu_and_is_not_a_verdict(self) -> None:
        rc, report, drivers, qemu_ran, _ = self._run(fail_bind=self.BDFS[1])
        self.assertNotEqual(rc, 0)
        self.assertNotIn(report["state"], ("passed", "failed"), report)
        self.assertFalse(qemu_ran)
        self.assertEqual([(x["bdf"], x["after"]) for x in report["bindings"]],
                         [(self.BDFS[0], "vfio-pci"), (self.BDFS[1], None)])
        self.assertEqual(drivers[self.BDFS[1]], None)

    def _log(self, report) -> str:
        return Path(report["log"]).read_text()

    def test_qemu_runs_under_every_lock_with_the_fds_and_its_pid_is_in_the_report(self) -> None:
        _, report, _, _, _ = self._run()
        log = self._log(report)
        for b in self.BDFS:
            self.assertRegex(log, rf"LOCK_HELD .*{b}")
            self.assertRegex(log, rf"LOCK_FD_PASSED .*{b}")
        self.assertNotIn("LOCK_FREE", log)
        self.assertNotIn("LOCK_FD_MISSING", log)
        m = re.search(r"REPORT_STATE (\w+) PIDS \[(\d*)\] ME (\d+)", log)
        self.assertEqual((m.group(1), m.group(2)), ("started", ""))  # no report write after Popen: nothing to race
        self.assertEqual(self.calls["qemu_build"][1]["pidfile"], Path(report["log"]).parent / "qemu.pid")
        self.assertEqual(report["qemu_pidfile"], str(Path(report["log"]).parent / "qemu.pid"))

    def test_no_report_is_written_between_starting_qemu_and_the_first_signal_check(self) -> None:
        writes: list = []
        real = vfio.publish_json
        def spy(path, obj):
            writes.append((time.monotonic(), obj.get("state")))
            real(path, obj)
        with mock.patch.object(vfio, "publish_json", spy):
            _, report, _, _, _ = self._run(stub=self.STUB_OK)
        self.assertEqual([w[1] for w in writes], ["started", "started", report["state"]])  # prepare, hardware, final
        self.assertEqual(report["live_children"], [])

    def test_companions_come_from_the_locked_binding_plans_not_a_second_sysfs_read(self) -> None:
        b0, b1 = self.BDFS
        plans = [[b0, "0000:01:00.1"], [b1]]
        with mock.patch.object(vfio, "validate_vfio_targets", lambda *a, **k: plans), \
             mock.patch.object(vfio, "companion_bdfs_for", side_effect=AssertionError("second read")):
            self._run(extra_argv=("--with-companions",))  # ends in a refusal: the companion's sysfs dir is not faked
            companions = self.calls["qemu_build"][1]["companions"]
        self.assertEqual(companions, {b0: ["0000:01:00.1"], b1: []})

    def test_the_guest_device_layout_is_recorded_from_the_qemu_arguments(self) -> None:
        b0, b1 = self.BDFS
        cmd = vfio.build_qemu_cmd([b0, b1], ram_mb=4096, hole64_gb=64, root=Path("/r"), extra_args=[],
                                  vmlinuz=Path("/k"), initramfs=Path("/i"), cpu="host", pidfile=Path("/x/q.pid"))
        dev = vfio.guest_devices(cmd)
        self.assertTrue(dev[0].startswith("q35"))
        self.assertTrue(any(f"host={b0}" in d and "bus=sw_dn0" in d for d in dev), dev)
        self.assertTrue(any(f"host={b1}" in d and "bus=sw_dn1" in d for d in dev), dev)
        self.assertFalse(any("/x/q.pid" in d or "/k" == d for d in dev))  # run-specific paths are not part of it
        swapped = vfio.guest_devices(vfio.build_qemu_cmd([b1, b0], ram_mb=4096, hole64_gb=64, root=Path("/r"), extra_args=[],
                                                         vmlinuz=Path("/k"), initramfs=Path("/i"), cpu="host"))
        self.assertNotEqual(dev, swapped)  # a different card order is a different layout
        _, report, _, _, _ = self._run()
        self.assertIn("guest_devices", report["config"])

    def test_qemu_args_pidfile_is_part_of_the_command(self) -> None:
        cmd = vfio.build_qemu_cmd(["0000:01:00.0"], ram_mb=4096, hole64_gb=64, root=Path("/r"), extra_args=[],
                                  vmlinuz=Path("/k"), initramfs=Path("/i"), cpu="host", pidfile=Path("/run/x/qemu.pid"))
        self.assertEqual(cmd[cmd.index("-pidfile") + 1], "/run/x/qemu.pid")
        self.assertNotIn("-pidfile", vfio.build_qemu_cmd(["0000:01:00.0"], ram_mb=4096, hole64_gb=64, root=Path("/r"),
                                                         extra_args=[], vmlinuz=Path("/k"), initramfs=Path("/i"), cpu="host"))

    def test_later_success_does_not_hide_a_rejected_suite_in_the_report(self) -> None:
        stub = (
            "print('NV_RS_VFIO_BOOT_OK')\n"
            "print('{\"passed\":true,\"n\":0,\"n\":1}')\n"
            "print('{\"passed\":true}')\n"
            "print('NV_RS_VFIO_RUN_END rc=0'); print('NV_RS_VFIO_RMMOD_OK')"
        )
        rc, report, *_ = self._run(stub=stub)
        self.assertEqual((rc, report["state"], report["passed"]), (1, "failed", False))
        self.assertEqual(report["suite_result"], {"passed": True})
        self.assertEqual(report["rejected_suites"], [0])

    def test_qemu_and_guest_exit_codes_decide_failed(self) -> None:
        for tail in ("print('NV_RS_VFIO_RUN_END rc=0'); print('NV_RS_VFIO_RMMOD_OK'); sys.exit(3)",
                     "print('NV_RS_VFIO_RUN_END rc=1'); print('NV_RS_VFIO_RMMOD_OK')",
                     "print('NV_RS_VFIO_RUN_END rc=0')",  # no rmmod
                     "print('NV_RS_VFIO_INSMOD_FAIL x'); print('NV_RS_VFIO_RUN_END rc=0'); print('NV_RS_VFIO_RMMOD_OK')",
                     "print('NV_RS_VFIO_RMMOD_OK')"):  # the guest never reported its run's end
            rc, report, _, _, _ = self._run(stub=self.STUB_HEAD + tail)
            self.assertEqual((report["state"], report["passed"]), ("failed", False), tail)
            self.assertNotEqual(rc, 0)

    def test_clean_unload_and_the_log_digest_are_part_of_the_verdict_and_the_report(self) -> None:
        rc, report, _, _, _ = self._run(stub=self.STUB_HEAD + "print('NV_RS_VFIO_RUN_END rc=0'); print('unload: falcon reset failed'); "
                                        "print('NV_RS_VFIO_RMMOD_OK')")
        self.assertEqual((report["state"], report["clean_unload"], report["rmmod_ok"]), ("failed", False, True), report)
        _, report, _, _, _ = self._run()
        self.assertEqual(report["log_sha256"], hashlib.sha256(Path(report["log"]).read_bytes()).hexdigest())

    def test_host_steps_hold_the_lock_fds_and_the_bind_sequence_is_exact(self) -> None:
        _, report, _, _, steps = self._run()
        fds = self.calls["host_fds"]
        self.assertTrue(fds and all(len(f) == len(self.BDFS) for f in fds), fds)  # HOST_STEP_FDS is set before the first step
        self.assertEqual(vfio.HOST_STEP_FDS, [])                                    # and released afterwards
        self.assertEqual(steps.count("modprobe vfio-pci"), 1)
        for b in self.BDFS:
            seq = [steps.index(c) for c in (f"echo {b} > /sys/bus/pci/drivers/nouveau/unbind",
                                            f"echo vfio-pci > /sys/bus/pci/devices/{b}/driver_override",
                                            f"echo {b} > /sys/bus/pci/drivers/vfio-pci/bind")]
            self.assertEqual(seq, sorted(seq), b)

    def test_two_runs_with_the_same_rom_record_the_same_guest_devices(self) -> None:
        d = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, d, True)
        (d / "a.rom").write_bytes(b"ROM")
        (d / "b.rom").write_bytes(b"OTHER")
        reports = [self._run(extra_argv=("--romfile", str(d / n)))[1]["config"] for n in ("a.rom", "a.rom", "b.rom")]
        self.assertEqual(reports[0]["guest_devices"], reports[1]["guest_devices"])  # different run directories
        self.assertTrue(any("romfile=<staged-rom>" in x for x in reports[0]["guest_devices"]))
        self.assertFalse(any("/work/" in x for x in reports[0]["guest_devices"]))
        self.assertEqual(reports[0]["guest_devices"], reports[2]["guest_devices"])
        self.assertNotEqual(reports[0]["romfile_sha256"], reports[2]["romfile_sha256"])  # the bytes are what differs

    def test_the_home_mount_stat_describes_the_resolved_directory_qemu_exports(self) -> None:
        d = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, d, True)
        (d / "real").mkdir()
        (d / "lnk").symlink_to(d / "real")
        seen: list = []
        real_stat = vfio.path_stat
        with mock.patch.object(vfio, "path_stat", lambda x: (seen.append(x), real_stat(x))[1]):
            self._run(extra_argv=("--home-mount", str(d / "lnk")))
        self.assertIn(os.path.realpath(d / "real"), seen)
        self.assertNotIn(str(d / "lnk"), seen)  # the typed link is never looked up again

    def test_the_runs_inputs_reach_the_binder_qemu_and_the_lifecycle(self) -> None:
        rom = Path(tempfile.mkdtemp()) / "r.rom"
        self.addCleanup(shutil.rmtree, rom.parent, True)
        rom.write_bytes(b"ROM")
        _, report, _, _, _ = self._run(timeout="17", extra_argv=("--romfile", str(rom), "--rombar-off"))
        args, kw = self.calls["qemu_build"]
        self.assertEqual(list(args[0]), list(self.BDFS))                   # every requested device, not the first only
        self.assertNotEqual(kw["romfile"], str(rom))                       # QEMU gets the private copy, not the operator's path
        self.assertEqual(Path(kw["romfile"]).parent.name, "work")
        self.assertTrue(kw["rombar_off"])
        self.assertIs(report["config"]["romfile"], True)                   # the path is not part of the compared configuration
        self.assertEqual(report["config"]["romfile_sha256"], hashlib.sha256(b"ROM").hexdigest())
        e_args, e_kw = self.calls["ensure"]
        self.assertEqual(e_kw["force_unbind"], False)
        self.assertEqual([x for p in e_kw["expect_plans"] for x in p], list(self.BDFS))  # the plans the locks were derived from
        self.assertIsInstance(e_kw["flag"], vfio.SignalFlag)
        s_args, s_kw = self.calls["stream"]
        self.assertEqual(s_args[2], 17)                                    # --timeout
        self.assertEqual(len(s_kw["pass_fds"]), len(self.BDFS))
        self.assertTrue(callable(s_kw["on_start"]) and isinstance(s_kw["flag"], vfio.SignalFlag))
        self.assertIsNotNone(self.calls["lifecycle"][1]["workspace"])      # kept while QEMU may still use it
        self._run(extra_argv=("--force-unbind",))
        self.assertEqual(self.calls["ensure"][1]["force_unbind"], True)
        self.assertEqual(self.calls["ensure"][1]["taint_file"], self.calls["td"] / "taint")  # the per-device taint check is wired

    def test_invalid_vm_settings_stop_before_staging_or_binding(self) -> None:
        for option, values in (("ram_mb", ("0", "-1", "4GiB", str(1 << 44))), ("cpu", ("", "  ", ",x2apic=on"))):
            for value in values:
                with self.subTest(option=option, value=value), contextlib.redirect_stderr(io.StringIO()) as err:
                    rc, report, drivers, ran, steps = self._run(**{option: value})
                    self.assertEqual(rc, 2)
                    self.assertIn("NV_RS_VM_" + option.upper(), err.getvalue())
                    self.assertIsNone(report)
                    self.assertNotIn("initramfs", self.calls)
                    self.assertIsNone(self.calls["ensure"])
                    self.assertFalse(ran)
                    self.assertEqual(steps, [])
                    self.assertEqual(drivers, {b: "nouveau" for b in self.BDFS})

    def test_pcie_switch_report_uses_the_qemu_decision(self) -> None:
        # A second host BAR read could produce a different result.
        with mock.patch.object(vfio, "use_pcie_switch", side_effect=[True, False]) as decision:
            rc, report, _, _, _ = self._run()
        self.assertEqual(rc, 0)
        self.assertEqual(report["config"]["pcie_switch"], self.calls["qemu_build"][1]["pcie_switch"])
        decision.assert_called_once_with(list(self.BDFS))

    def test_guest_ram_default_and_override_reach_qemu_and_report(self) -> None:
        for raw, want in (("", 4096), ("8192", 8192)):
            with self.subTest(raw=raw):
                rc, report, _, _, _ = self._run(ram_mb=raw, cpu="host,phys-bits=39")
                self.assertEqual(rc, 0)
                self.assertEqual(self.calls["qemu_build"][1]["ram_mb"], want)
                self.assertEqual(report["config"]["ram_mb"], want)
                self.assertEqual(self.calls["qemu_build"][1]["cpu"], "host,phys-bits=39")
                self.assertEqual(report["config"]["cpu_effective"], "host,phys-bits=39")

    def test_unreadable_staged_kernel_refuses_before_lock_or_unbind(self) -> None:
        real_hash = vfio.file_sha256
        with mock.patch.object(vfio, "file_sha256", side_effect=lambda p: None if Path(p).name == "vmlinuz" else real_hash(p)), \
                mock.patch.object(vfio, "lock_all", wraps=vfio.lock_all) as lock, \
                mock.patch.object(vfio, "use_pcie_switch", return_value=False), \
                mock.patch.dict(vfio._PREPARE, clear=True), contextlib.redirect_stderr(io.StringIO()) as err:
            rc, report, drivers, ran, steps = self._run()
        self.assertEqual(rc, 2)
        self.assertIn("cannot hash staged guest kernel", err.getvalue())
        self.assertEqual(report["phase"], "prepare")
        self.assertFalse(ran)
        self.assertEqual(steps, [])
        self.assertEqual(drivers, {b: "nouveau" for b in self.BDFS})
        lock.assert_not_called()

    def test_unknown_stock_version_refused_when_parity_allows_other_versions(self) -> None:
        rc, report, drivers, ran, steps = self._run(through_main=True, stock_module=True, stock_version=None,
            extra_argv=("--driver", "stock", "--require-stock-version"))
        self.assertNotEqual(rc, 0)
        self.assertEqual(report["phase"], "prepare")
        self.assertIn("cannot determine stock", report["error"])
        self.assertEqual((ran, steps, self.calls["host_fds"]), (False, [], []))
        self.assertEqual(drivers, {b: "nouveau" for b in self.BDFS})

    def test_a_wrong_expected_stock_version_refuses_before_any_lock_or_unbind(self) -> None:
        rc, report, drivers, qemu_ran, steps = self._run(
            stock_module=True,
            extra_argv=("--driver", "stock", "--expect-stock-version", "999.0"),
            through_main=True,
        )
        self.assertEqual(rc, 2)
        self.assertEqual((report["phase"], report["state"], report["live_children"]), ("prepare", "refused", []), report)
        self.assertIn("expected 999.0", report["error"])
        self.assertFalse(qemu_ran)
        self.assertEqual(steps, [])                                        # nothing was unbound or bound
        self.assertEqual(drivers, {b: "nouveau" for b in self.BDFS})
        self.assertEqual(self.calls["host_fds"], [])

    def test_a_tree_edited_while_the_guest_ran_is_not_a_pass(self) -> None:
        trees = iter([{"head": "h", "diff_sha256": "d", "untracked_sha256": "u"},
                      {"head": "h", "diff_sha256": "CHANGED", "untracked_sha256": "u"}])
        rc, report, _, _, _ = self._run(trees=trees)
        self.assertEqual((report["state"], report["passed"], report["tree_unchanged"]), ("failed", False, False))
        self.assertNotEqual(rc, 0)

    def test_a_tree_unknown_on_both_sides_or_an_edited_ignored_dir_is_not_a_pass(self) -> None:
        rc, report, drivers, qemu_ran, steps = self._run(trees=iter(["unknown", "unknown"]))  # known in prepare: refused there
        self.assertNotEqual(rc, 0)
        self.assertEqual((report["phase"], report["live_children"]), ("prepare", []))
        self.assertFalse(qemu_ran)
        self.assertEqual((steps, drivers), ([], {b: "nouveau" for b in self.BDFS}))  # nothing locked, unbound or started
        d = {"head": "h", "diff_sha256": "d", "untracked_sha256": "u"}
        ko = {vfio.LIVE_RUST_MODULE: hashlib.sha256(b"KO").hexdigest(),  # the staged modules are the live ones
              vfio.LIVE_RUST_HELPER: hashlib.sha256(b"HELPER").hexdigest()}
        seq = iter([{"x": "a", **ko}, {"x": "b", **ko}])  # recorded for the config, then read again after the guest exited
        with mock.patch.object(vfio, "ignored_inputs", lambda *a: next(seq)):
            rc, report, _, _, _ = self._run(trees=iter([d, d]))
        self.assertEqual((report["state"], report["passed"], report["ignored_inputs_unchanged"]), ("failed", False, False))
        self.assertEqual(report["ignored_inputs_after"], {"x": "b", **ko})
        self.assertIn("not fingerprinted", report["provenance_note"])

    def test_a_failed_directory_lookup_is_unknown_not_absent(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            self.assertEqual(vfio.dir_digest("nope", Path(td)), "absent")
            with mock.patch.object(vfio.os, "stat", side_effect=OSError(5, "EIO")):
                self.assertIsNone(vfio.dir_digest("nope", Path(td)))

    def test_a_failed_userspace_scan_is_unknown_not_absent(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            g = os.path.join(td, "lib", "libx*.so")
            lit = os.path.join(td, "bin", "nvidia-smi")
            self.assertEqual(vfio.host_userspace_digests([g, lit]), {g: "absent", lit: "absent"})  # nothing there
            os.mkdir(os.path.join(td, "lib"))
            self.assertEqual(vfio.host_userspace_digests([g]), {g: "absent"})  # a completed scan, no match
            Path(td, "lib", "libx1.so").write_text("a")
            self.assertEqual(list(vfio.host_userspace_digests([g])), [os.path.join(td, "lib", "libx1.so")])
            # a listing that fails (also half way, which glob.glob would hide) is unknown
            with mock.patch.object(vfio.os, "listdir", side_effect=PermissionError(13, "denied")):
                self.assertEqual(vfio.host_userspace_digests([g]), {g: None})
            # a literal path whose lookup fails is unknown, not absent
            real = os.lstat

            def deny(p, *a, **k):
                if str(p) == lit:
                    raise OSError(5, "EIO")
                return real(p, *a, **k)
            with mock.patch.object(vfio.os, "lstat", deny):
                self.assertEqual(vfio.host_userspace_digests([lit]), {lit: None})

    def test_a_symlink_to_an_executable_outside_the_tree_changes_the_digest_with_the_exec_bit(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root, out = Path(td) / "tree", Path(td) / "tool"
            root.mkdir()
            out.write_text("#!/bin/sh\n")
            out.chmod(0o755)
            (root / "run").symlink_to(out)
            before = vfio._hash_files(root, ["run"])
            out.chmod(0o644)  # the target is no longer executable: the input is not the same
            self.assertNotEqual(before, vfio._hash_files(root, ["run"]))

    def test_a_failed_lookup_of_a_file_below_an_input_directory_is_an_unknown_digest(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            d = Path(td) / "tree"
            d.mkdir()
            (d / "a").write_text("x")
            real = os.lstat

            def bad(p, *a, **k):
                if str(p).endswith("/a"):
                    raise OSError(errno.EIO, "eio")
                return real(p, *a, **k)
            with mock.patch.object(vfio.os, "lstat", bad):
                self.assertIsNone(vfio.dir_digest("tree", Path(td)))  # unknown, not an escaping error
            self.assertEqual(vfio.dir_digest("missing", Path(td)), "absent")  # a missing top level stays absent

    def test_a_failed_symlink_target_lookup_is_unknown_not_dangling(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            (root / "link").symlink_to(root / "gone")
            self.assertTrue(vfio._hash_files(root, ["link"]))  # genuinely dangling: a defined state
            real = os.stat

            def eio(p, *a, **k):
                if str(p).endswith("gone"):
                    raise OSError(5, "EIO")
                return real(p, *a, **k)
            with mock.patch.object(vfio.os, "stat", eio):
                with self.assertRaises(ValueError):
                    vfio._hash_files(root, ["link"])

    def test_a_lookup_error_is_unknown_not_absent(self) -> None:
        real = os.lstat

        def deny(p, *a, **k):
            if str(p).endswith("nvidia_rs.ko"):
                raise PermissionError(13, "denied")
            return real(p, *a, **k)
        with mock.patch.object(vfio.os, "lstat", deny):
            self.assertIsNone(vfio.ignored_inputs()[vfio.LIVE_RUST_MODULE])
            with self.assertRaises(PermissionError):
                vfio._lexists(Path("/x/nvidia_rs.ko"))
        self.assertFalse(vfio._lexists(Path("/nonexistent/x")))

    def test_an_unreadable_identity_input_refuses_in_prepare_and_a_post_run_change_names_itself(self) -> None:
        for name, bad in (("ignored_inputs", {"a": None}), ("host_userspace_digests", {"/usr/bin/nvidia-smi": None}),
                          ("host_firmware_digests", {"/usr/lib/firmware/nvidia": None})):
            with mock.patch.object(vfio, name, lambda *a, bad=bad: bad):
                rc, report, drivers, qemu_ran, steps = self._run(
                    userspace=(lambda *a, bad=bad: bad) if name == "host_userspace_digests" else None)
            self.assertNotEqual(rc, 0, name)
            self.assertEqual((report["phase"], qemu_ran, steps), ("prepare", False, []), name)
        seq = iter([{"/usr/bin/nvidia-smi": "a"}, {"/usr/bin/nvidia-smi": "b"}])  # host userspace edited while the guest ran
        _, report, _, _, _ = self._run(userspace=lambda *a: next(seq))
        self.assertEqual((report["state"], report["passed"], report["host_inputs_unchanged"]), ("failed", False, False))
        self.assertEqual(report["inputs_changed_or_unknown"], ["host_inputs"])
        self.assertIs(report["tree_unchanged"], True)  # about the checkout only: the host change is not a checkout change

    def test_the_host_gpu_firmware_is_part_of_the_recorded_config(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            fw = Path(td) / "usr/lib/firmware/nvidia/580.1"
            fw.mkdir(parents=True)
            (fw / "gsp.bin").write_bytes(b"A")
            a = vfio.dir_digest("usr/lib/firmware/nvidia", Path(td))
            (fw / "gsp.bin").write_bytes(b"B")
            self.assertNotEqual(a, vfio.dir_digest("usr/lib/firmware/nvidia", Path(td)))
            self.assertEqual(vfio.dir_digest("usr/lib/firmware/nvidia-rs", Path(td)), "absent")
        _, report, _, _, _ = self._run()
        self.assertIn("host_firmware", report["config"])

    def test_digests_follow_links_to_files_and_directories_and_unreadable_means_unknown(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            (root / "a").mkdir()
            (root / "b").mkdir()
            (root / "a/lib.so").write_bytes(b"1")
            (root / "inp").mkdir()
            (root / "inp/f.so").symlink_to("../a/lib.so")
            (root / "inp/d").symlink_to("../a")
            h0 = vfio.dir_digest("inp", root)
            (root / "a/lib.so").write_bytes(b"2")                       # edit behind both links
            h1 = vfio.dir_digest("inp", root)
            (root / "inp/d").unlink()
            (root / "inp/d").symlink_to("../b")                         # retarget a directory link
            h2 = vfio.dir_digest("inp", root)
            self.assertEqual(len({h0, h1, h2}), 3)
            (root / "inp/f.so").unlink()
            (root / "inp/loop").symlink_to(".")                         # a link back to its own directory ends
            self.assertIsInstance(vfio.dir_digest("inp", root), str)
            if os.geteuid() != 0:
                (root / "inp/secret").write_text("x")
                (root / "inp/secret").chmod(0)
                try:
                    self.assertIsNone(vfio.dir_digest("inp", root))      # unknown, not a constant
                finally:
                    (root / "inp/secret").chmod(0o600)
        self.assertFalse(vfio.all_known_and_equal({"a": None}, {"a": None}))
        self.assertFalse(vfio.all_known_and_equal({"a": {"b": None}}, {"a": {"b": None}}))
        self.assertTrue(vfio.all_known_and_equal({"a": {"b": "x"}}, {"a": {"b": "x"}}))
        self.assertFalse(vfio.all_known_and_equal({"a": "x"}, {"a": "y"}))

    def test_host_refusals_run_in_prepare_before_anything_is_locked_or_unbound(self) -> None:
        for kw, why in ((dict(taint="128"), "oops taint"),
                        (dict(extra_argv=("--bdf", "0000:09:00.0")), "no such PCI device"),   # validate_inputs is called
                        (dict(extra_argv=("--acpi-pr3",)), "single --bdf"),
                        (dict(extra_argv=("--cmd", " \n\t")), "blank --cmd"),
                        (dict(extra_argv=("--cmd", "# nothing\n  # still nothing")), "comment-only --cmd")):
            rc, report, drivers, qemu_ran, steps = self._run(**kw)
            self.assertNotEqual(rc, 0, why)
            self.assertIsNone(report, why)  # refused before even the run directory is created
            self.assertEqual((qemu_ran, steps), (False, []), why)
            self.assertEqual(drivers, {b: "nouveau" for b in self.BDFS}, why)

    def test_an_oops_taint_or_an_unreadable_taint_is_an_argument_error(self) -> None:
        # as every other refusal before the run directory: stderr, exit status 2, nothing created, locked or switched
        for taint, named in (("128", "host kernel has oops taint bit set (128) before the run directory is created"),
                             ("4224", "oops taint bit set (4224)"),  # bit 128 among others
                             ("not a number", "cannot read the host taint before the run directory is created"),
                             ("", "cannot read the host taint"),
                             (None, "cannot read the host taint before the run directory is created: [Errno 5]")):
            real_read, err = Path.read_text, io.StringIO()

            def read_text(path: Path, *a, **kw):  # taint None: the file itself cannot be read
                if taint is None and path.name == "taint":
                    raise OSError(errno.EIO, "Input/output error")
                return real_read(path, *a, **kw)
            with contextlib.redirect_stderr(err), mock.patch.object(vfio, "lock_all", wraps=vfio.lock_all) as lock, \
                    mock.patch.object(Path, "read_text", read_text):
                rc, report, drivers, qemu_ran, steps = self._run(taint="0" if taint is None else taint)
            self.assertEqual(rc, 2, taint)
            self.assertIn(named, err.getvalue(), taint)
            self.assertEqual(self.calls["stdout"], "", taint)  # _run captures stdout itself: nothing at all goes there
            self.assertEqual((report, qemu_ran, steps), (None, False, []), taint)
            self.assertFalse((self.calls["td"] / "run").exists(), taint)
            self.assertEqual(drivers, {b: "nouveau" for b in self.BDFS}, taint)
            lock.assert_not_called()
        rc, report, *_ = self._run(taint="64")  # a taint without the oops bit does not stop a run
        self.assertEqual((rc, report["passed"]), (0, True))

    def test_a_guest_mount_at_above_or_below_the_staged_drivers_hides_them(self) -> None:
        # the guest's init runs in "/", so a relative mountpoint is below it; "//kmods" is "/kmods" on Linux
        for dest in ("/kmods", "/kmods/", "/kmods/stock", "/kmods/new", "/", "//", "kmods", "./kmods/stock", ".", "",
                     "//kmods", "/mnt/../kmods", "/kmods/..", "/lib/../kmods"):
            self.assertTrue(vfio.guest_mount_hides_kmods(dest), repr(dest))
        for dest in ("/mnt/extra0", "/mnt/kmods", "/kmods2", "/kmodsx/stock", "/home/u/kmods", "mnt", "/kmods/../mnt",
                     "/repo/kmods"):
            self.assertFalse(vfio.guest_mount_hides_kmods(dest), repr(dest))

    def test_a_guest_mount_over_the_staged_drivers_is_refused_before_anything_is_touched(self) -> None:
        disk = Path(tempfile.mkdtemp()) / "disk.img"
        self.addCleanup(shutil.rmtree, disk.parent, True)
        disk.write_bytes(b"")
        # the same disk at a harmless mountpoint is accepted, so the refusals below are about the mountpoint alone
        other = disk.with_name("other.img")
        other.write_bytes(b"")
        rc, report, *_ = self._run(extra_argv=("--extra-blk", f"{disk}:/mnt/a", "--extra-blk", str(other)))
        self.assertEqual((rc, report["passed"]), (0, True))
        # each disk at its own mountpoint, in attach order: whole lines, and each source on its own drive
        load = "insmod /kmods/virtio_blk.ko 2>/dev/null || true"
        self.assertEqual(self.calls["initramfs"]["args"][3].split("\n"),
                         [load, "mkdir -p /mnt/a", "mount -t ext4 -o ro,noload /dev/vda /mnt/a",
                          load, "mkdir -p /mnt/extra1", "mount -t ext4 -o ro,noload /dev/vdb /mnt/extra1"])
        self.assertEqual(self.calls["qemu_build"][1]["extra_args"],
                         ["-drive", f"file={disk},format=raw,if=virtio,readonly=on,cache=writeback",
                          "-drive", f"file={other},format=raw,if=virtio,readonly=on,cache=writeback"])
        for argv, named in ((("--extra-blk", f"{disk}:/kmods"), "--extra-blk would be mounted at '/kmods'"),
                            (("--extra-blk", f"{disk}:/mnt/a", "--extra-blk", f"{disk}:kmods/stock"),
                             "--extra-blk would be mounted at 'kmods/stock'"),  # every disk is checked, not the first
                            (("--home-mount", "/"), "--home-mount would be mounted at '/'")):
            err = io.StringIO()
            with contextlib.redirect_stderr(err), mock.patch.object(vfio, "lock_all", wraps=vfio.lock_all) as lock:
                rc, report, drivers, qemu_ran, steps = self._run(extra_argv=argv)
            self.assertEqual(rc, 2, argv)  # an argument error
            self.assertIn(named, err.getvalue(), argv)
            self.assertIn("hides the staged drivers in /kmods", err.getvalue(), argv)
            self.assertEqual((report, qemu_ran, steps), (None, False, []), argv)
            self.assertFalse((self.calls["td"] / "run").exists(), argv)  # not even an empty run directory
            lock.assert_not_called()
            self.assertEqual(drivers, {b: "nouveau" for b in self.BDFS}, argv)

    def test_extra_disks_get_distinct_default_mountpoints_in_attach_order(self) -> None:
        self.assertEqual(vfio.extra_blk_mounts(["/dev/a", "/dev/b:/data", "/dev/c:", "/dev/d:/x:y"]),
                         [("/dev/a", "/mnt/extra0"), ("/dev/b", "/data"), ("/dev/c", "/mnt/extra2"), ("/dev/d", "/x:y")])
        self.assertEqual(vfio.extra_blk_mounts([]), [])
        for _, mp in vfio.extra_blk_mounts(["/dev/a", "/dev/b"]):  # the defaults themselves are never refused
            self.assertFalse(vfio.guest_mount_hides_kmods(mp), mp)

    def test_a_guest_command_of_blank_lines_and_comments_runs_nothing(self) -> None:
        # "\r", "\v" and "\f" do not end a shell line, so a command after one of them is still inside the comment
        for cmd in ("", " ", "\n\n", "# note", "  # note\n\n\t# more", "# note\rprintf EXEC", "# a\vtrue\n# b\ftrue",
                    "\\\n# note", " \\\n \\\n", "# note \\\n# more", "\\", "# note\n \\"):  # a continuation joins lines, it is no command
            self.assertTrue(vfio.guest_cmd_runs_nothing(cmd), repr(cmd))
        # a backslash at the end of a comment does not continue it: the next line runs
        for cmd in ("true", ":", "# note\nnvidia-smi", "nvidia-smi # note", vfio.DEFAULT_GUEST_CMD,
                    "# note \\\ntrue", "\\\ntrue", "\r"):
            self.assertFalse(vfio.guest_cmd_runs_nothing(cmd), repr(cmd))

    def test_a_command_ending_in_a_backslash_cannot_swallow_the_line_that_reads_its_status(self) -> None:
        for cmd, rc in (("false\\", 1), ("true\\", 0), ("sh -c 'exit 7' \\", 7), ("# note \\", 0)):
            init = render_init(self, "rust", cmd)
            body = init[init.index('mark "NV_RS_VFIO_RUN_START"'):init.index('mark "NV_RS_VFIO_RUN_END')]
            script = 'mark() { :; }\n' + body + 'mark "NV_RS_VFIO_RUN_END rc=$RC"\necho "rc=$RC"\n'
            out = subprocess.run(["sh"], input=script, capture_output=True, text=True, timeout=30)
            self.assertEqual(out.stdout.strip(), f"rc={rc}", (cmd, out.stderr))

    def test_acpi_rom_options_are_refused_before_anything_is_locked_or_unbound(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            image = root / "image.bin"
            image.write_bytes(b"\x55\xaa" * 64)
            (root / "empty.bin").write_bytes(b"")
            (root / "oversized.bin").write_bytes(b"\x00" * (vfio.ACPI_ROM_MAX_SIZE + 1))
            bdf0 = self.BDFS[:1]
            for argv, why in (
                    (("--acpi-rom", str(image), "--romfile", str(image)), "--romfile is a different transport"),
                    (("--acpi-rom", str(image), "--acpi-pr3"), "--acpi-pr3 injects its own table"),
                    (("--acpi-rom", str(root / "absent.bin")), "missing image"),
                    (("--acpi-rom", str(root / "empty.bin")), "empty image"),
                    (("--acpi-rom", str(root / "oversized.bin")), "image larger than the cache"),
                    (("--acpi-rom", str(root)), "not a regular file")):
                rc, report, drivers, qemu_ran, steps = self._run(bdfs=bdf0, extra_argv=argv)
                self.assertNotEqual(rc, 0, why)
                self.assertIsNone(report, why)  # refused in phase A, before even the run directory
                self.assertEqual((qemu_ran, steps), (False, []), why)
                self.assertEqual(drivers, {b: "nouveau" for b in bdf0}, why)
            self.assertNotEqual(self._run(extra_argv=("--acpi-rom", str(image)))[0], 0)  # two --bdf
            self.assertIsNone(self.calls["qemu_build"], "one --bdf only")

    def test_acpi_rom_stages_a_private_copy_and_injects_the_table(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            image = Path(td) / "image.bin"
            image.write_bytes(b"\x55\xaa" + bytes(range(256)) * 8)
            seen: dict = {}
            real_stream = vfio.run_qemu_streaming

            def watch(cmd, *a, **k):  # the private run directory does not outlive the run
                # the argv QEMU really gets, and one whole element per option value: splitting a joined
                # string would cut a staged path that contains a space in half
                seen["cmd"] = list(cmd)
                for flag, prefix in (("-acpitable", "file="),
                                     ("-fw_cfg", f"name={vfio.ACPI_ROM_FW_CFG_NAME},file=")):
                    values = [v for opt, v in zip(cmd, cmd[1:], strict=False) if opt == flag]
                    self.assertEqual(len(values), 1, cmd)  # the plan injects exactly one of each
                    value = values[0]
                    self.assertTrue(value.startswith(prefix), value)
                    path = Path(value.removeprefix(prefix))
                    seen[flag] = (path, path.read_bytes())
                return real_stream(cmd, *a, **k)

            with mock.patch.object(vfio, "run_qemu_streaming", watch):
                # real_devices: the harness replaces build_qemu_cmd with a stub command line, and this test
                # needs the real -device entries in it because that is what the _ROM table's path is derived from
                rc, report, drivers, qemu_ran, steps = self._run(bdfs=self.BDFS[:1], real_devices=True,
                                                                 extra_argv=("--acpi-rom", str(image)))
            self.assertIsNotNone(report)
            self.assertTrue(qemu_ran)
            args, kw = self.calls["qemu_build"]
            self.assertEqual(list(args[0]), [self.BDFS[0]])
            self.assertTrue(kw["rombar_off"])  # the guest must not have an option ROM BAR to execute
            self.assertIsNone(kw["romfile"])  # and never romfile=
            self.assertTrue(kw["acpi_rom"])  # the plan pins the addresses the injected table names
            self.assertNotIn(str(image), " ".join(seen["cmd"]))  # QEMU gets the copy, not the typed path
            devices = report["config"]["guest_devices"]
            self.assertFalse(any("romfile=" in d for d in devices), devices)
            self.assertIn(f"vfio-pci,host={self.BDFS[0]},bus=rp0,addr=0x00.0,rombar=0", devices)
            self.assertIn("pcie-root-port,id=rp0,slot=1,chassis=1,bus=pcie.0,addr=01.0", devices)
            self.assertIs(report["config"]["acpi_rom"], True)
            self.assertIs(report["config"]["acpi_pr3"], False)
            self.assertIs(report["config"]["rombar_off"], True)  # the effective value, not the typed flag
            self.assertEqual(report["config"]["acpi_rom_sha256"], hashlib.sha256(image.read_bytes()).hexdigest())
            staged, blob = seen["-fw_cfg"]
            self.assertEqual(blob, image.read_bytes())  # copied whole: not truncated, not rewritten
            self.assertEqual(staged.parent.name, "work")  # inside the private 0700 run directory
            table, aml = seen["-acpitable"]
            self.assertEqual((aml[:4], sum(aml) & 0xFF), (b"SSDT", 0))
            self.assertIn(vfio._aml_path("\\_SB_.PCI0.S08_.S00_"), aml)  # the node this very plan builds
            self.assertEqual(table.parent, staged.parent)  # both files live in the same private directory

    def test_home_mount_covering_the_run_directory_is_refused_in_main(self) -> None:
        # _run puts the run directory under mkdtemp(), i.e. under tempfile.gettempdir(), whatever TMPDIR says
        rc, report, drivers, qemu_ran, steps = self._run(extra_argv=("--home-mount", tempfile.gettempdir()))
        self.assertNotEqual(rc, 0)
        self.assertEqual((report, qemu_ran, steps), (None, False, []))  # refused before even the run directory exists
        self.assertEqual(drivers, {b: "nouveau" for b in self.BDFS})

    def test_require_uvm_and_rmmod_reach_the_stock_verdict_and_staging(self) -> None:
        self._run(stock_module=True, extra_argv=("--driver", "stock", "--require-uvm"))
        self.assertIs(self.calls["initramfs"]["require_uvm"], True)
        self._run(stock_module=True, extra_argv=("--driver", "stock"))
        self.assertIs(self.calls["initramfs"]["require_uvm"], False)
        # a stock run whose rmmod never reported OK is not a pass (clean_unload ignores rmmod for stock)
        rc, report, _, _, _ = self._run(stock_module=True, extra_argv=("--driver", "stock"),
                                        stub=self.STUB_HEAD + "print('NV_RS_VFIO_RUN_END rc=0')")
        self.assertEqual((report["state"], report["passed"], report["rmmod_ok"]), ("failed", False, False))

    def test_a_timeout_stops_qemu_and_is_not_a_verdict(self) -> None:
        rc, report, _, ran, _ = self._run(stub=self.STUB_HEAD + "time.sleep(60)", timeout="1")
        self.assertEqual((report["state"], report["passed"]), ("timed_out", False))
        self.assertNotEqual(rc, 0)
        pid = int(Path(report["log"]).parent.parent.joinpath("qemu-ran").read_text())
        with self.assertRaises(ProcessLookupError):
            os.kill(pid, 0)  # reaped, not left running

    def test_a_signal_while_qemu_runs_stops_it_and_reports_interrupted(self) -> None:
        rc, report, _, _, _ = self._run(stub=self.STUB_HEAD + "time.sleep(60)", signal_after=1.5)
        self.assertEqual((report["state"], report["passed"]), ("interrupted", False))
        pid = int(Path(report["log"]).parent.parent.joinpath("qemu-ran").read_text())
        with self.assertRaises(ProcessLookupError):
            os.kill(pid, 0)

    def test_a_signal_between_two_devices_stops_before_the_second_is_touched(self) -> None:
        rc, report, drivers, qemu_ran, steps = self._run(signal_on_bind=self.BDFS[0])
        self.assertEqual(report["state"], "interrupted", report)
        self.assertFalse(qemu_ran)
        self.assertEqual(drivers, {self.BDFS[0]: "vfio-pci", self.BDFS[1]: "nouveau"})
        self.assertEqual([x["bdf"] for x in report["bindings"]], [self.BDFS[0]])
        self.assertFalse(any(self.BDFS[1] in c for c in steps))


class SignalPolicyTests(unittest.TestCase):
    """Record-only handlers; the flag is read at fixed points only; the state comes from decide_state.
    Signals are injected by setting the flag from stubs, never by timing."""

    @staticmethod
    def _alive(pid):
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return False
        try:
            return Path(f"/proc/{pid}/stat").read_text().split(")")[-1].split()[0] != "Z"
        except (FileNotFoundError, ProcessLookupError):  # exited between the two reads
            return False

    def _stub(self, td: Path, ignore_term: bool = False, lines: int = 1):
        stub = td / "stub.py"
        pidf = td / "pid"
        stub.write_text("import os, signal, time\n" + ("signal.signal(signal.SIGTERM, signal.SIG_IGN)\n" if ignore_term else "")
                        + "open(%r, 'w').write(str(os.getpid()))\nfor _ in range(%d):\n    print('x', flush=True)\ntime.sleep(60)\n"
                        % (str(pidf), lines))
        return [sys.executable, str(stub)], pidf

    def test_decide_state_table_over_every_combination(self) -> None:
        import itertools
        hw = lambda c: c["phase"] == "hardware"  # noqa: E731
        rules = [  # ordered: first match wins; written independently of decide_state
            (lambda c: c["live_children"] or c["teardown_unconfirmed"], "errored"),
            (lambda c: c["signal_seen"], "interrupted"),
            (lambda c: c["raised"] and not (c["guest_started"] and hw(c)), "refused"),
            (lambda c: c["raised"], "errored"),
            (lambda c: c["timed_out"], "timed_out"),
            (lambda c: not c["booted"], "errored"),
            (lambda c: c["passed"], "passed"),
            (lambda c: True, "failed"),
        ]
        keys = ("guest_started", "live_children", "signal_seen", "raised", "timed_out", "booted", "passed", "teardown_unconfirmed")
        n = 0
        seen = set()
        for phase in ("prepare", "hardware"):
            for vals in itertools.product((False, True), repeat=len(keys)):
                c = {"phase": phase, **dict(zip(keys, vals, strict=True))}
                want = next(st for pred, st in rules if pred(c))
                self.assertEqual(vfio.decide_state(**c), want, c)
                seen.add(want)
                n += 1
        self.assertEqual(n, 512)
        self.assertEqual(seen & set(vfio.FINAL_STATES), set(vfio.FINAL_STATES))
        # never a verdict with a live child or a signal; a prepare-phase run never reaches errored by exception
        for phase in ("prepare", "hardware"):
            for kw in ({"live_children": True}, {"signal_seen": True}, {"teardown_unconfirmed": True}):
                self.assertNotIn(vfio.decide_state(phase=phase, guest_started=True, **{"live_children": False, "signal_seen": False,
                                                   "raised": False, "passed": True, **kw}), vfio.FINAL_STATES)
        self.assertEqual(vfio.decide_state(phase="prepare", guest_started=True, live_children=False, signal_seen=False, raised=True), "refused")

    def test_handler_only_records_the_first_signal_and_never_raises(self) -> None:
        import signal as sg
        flag = vfio.SignalFlag()
        # not the ignored SIGHUP of a test run under nohup, which install() keeps
        self.addCleanup(sg.signal, sg.SIGHUP, sg.signal(sg.SIGHUP, sg.SIG_DFL))
        old = {s_: sg.getsignal(s_) for s_ in flag.SIGNALS}
        flag.install()
        try:
            os.kill(os.getpid(), sg.SIGHUP)
            os.kill(os.getpid(), sg.SIGTERM)
            self.assertEqual(flag.signum, sg.SIGHUP)  # first one kept, nothing raised
            with self.assertRaises(vfio.Interrupted) as cm:
                flag.check()
            self.assertEqual(cm.exception.signum, sg.SIGHUP)
        finally:
            flag.restore()
        self.assertEqual({s_: sg.getsignal(s_) for s_ in flag.SIGNALS}, old)

    def test_an_inherited_ignore_of_sighup_is_kept(self) -> None:
        # nohup starts the runner with SIGHUP ignored: a closed terminal must not stop the run
        flag = vfio.SignalFlag()
        old = signal.signal(signal.SIGHUP, signal.SIG_IGN)
        try:
            flag.install()
            try:
                os.kill(os.getpid(), signal.SIGHUP)
                self.assertIsNone(flag.signum)
                os.kill(os.getpid(), signal.SIGTERM)  # the other signals are still recorded
                self.assertEqual(flag.signum, signal.SIGTERM)
            finally:
                flag.restore()
            self.assertEqual(signal.getsignal(signal.SIGHUP), signal.SIG_IGN)
        finally:
            signal.signal(signal.SIGHUP, old)

    def test_flag_set_before_popen_starts_no_child(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            flag = vfio.SignalFlag()
            flag.signum = 15
            with mock.patch.object(vfio.subprocess, "Popen") as popen:
                with self.assertRaises(vfio.Interrupted):
                    vfio.run_qemu_streaming([sys.executable, "-c", "pass"], Path(td) / "l.log", 5, flag=flag)
            popen.assert_not_called()

    def test_flag_set_right_after_popen_reaps_the_child(self) -> None:
        for ignore_term in (False, True):
            with self.subTest(ignore_term=ignore_term), tempfile.TemporaryDirectory() as td:
                p = Path(td)
                cmd, _pidf = self._stub(p, ignore_term)
                flag = vfio.SignalFlag()
                made = []
                real = vfio.subprocess.Popen

                def spy(*a, _made=made, _real=real, **k):
                    _made.append(_real(*a, **k))
                    return _made[-1]
                with mock.patch.object(vfio, "QEMU_TERM_WAIT_S", 0.5), mock.patch.object(vfio.subprocess, "Popen", spy):
                    with self.assertRaises(vfio.Interrupted):
                        vfio.run_qemu_streaming(cmd, p / "l.log", 60, flag=flag, on_start=lambda _pid, f=flag: setattr(f, "signum", 2))
                self.assertFalse(self._alive(made[0].pid))

    def test_flag_set_inside_each_stop_wait_never_aborts_the_reap(self) -> None:
        # the signal arrives while the stop path terminates / waits: the reap still completes
        for hook in ("terminate", "wait", "kill"):
            with self.subTest(hook=hook), tempfile.TemporaryDirectory() as td:
                p = Path(td)
                cmd, pidf = self._stub(p, ignore_term=True)
                flag = vfio.SignalFlag()
                real = getattr(vfio.subprocess.Popen, hook)

                def wrapped(self_, *a, _real=real, _flag=flag, **k):
                    _flag.signum = 15
                    return _real(self_, *a, **k)
                with mock.patch.object(vfio, "QEMU_TERM_WAIT_S", 0.3), mock.patch.object(vfio.subprocess.Popen, hook, wrapped):
                    _out, _rc, timed_out = vfio.run_qemu_streaming(cmd, p / "l.log", 0.6, flag=flag)
                self.assertTrue(timed_out)
                self.assertEqual(flag.signum, 15)
                self.assertFalse(self._alive(int(pidf.read_text())))

    def _track_popen(self):
        procs: list[subprocess.Popen] = []
        real_popen = vfio.subprocess.Popen
        real_kill = real_popen.kill

        def track(*a, **k):
            proc = real_popen(*a, **k)
            procs.append(proc)
            return proc

        self.addCleanup(lambda: [self._reap_proc(proc, real_kill) for proc in procs])
        return real_popen, track

    def test_unreapable_child_is_reported_not_swallowed(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            cmd, _pidf = self._stub(p, ignore_term=True)
            flag = vfio.SignalFlag()
            started = []
            real_popen, track_popen = self._track_popen()
            with mock.patch.object(vfio, "QEMU_TERM_WAIT_S", 0.2), mock.patch.object(vfio, "QEMU_KILL_WAIT_S", 0.2), \
                    mock.patch.object(vfio.subprocess, "Popen", track_popen), \
                    mock.patch.object(real_popen, "kill", lambda self_: None), \
                    mock.patch.object(real_popen, "terminate", lambda self_: None):
                with self.assertRaises(vfio.QemuStillRunning) as cm:  # replaces the Interrupted in flight
                    vfio.run_qemu_streaming(cmd, p / "l.log", 60, flag=flag,
                                            on_start=lambda _pid: (started.append(_pid), setattr(flag, "signum", 2)))
            self.assertEqual(cm.exception.pid, started[0])

    def test_failed_final_publish_still_names_the_live_qemu_and_chains(self) -> None:
        import contextlib
        import io
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)

            def pub(path, obj):
                raise OSError(28, "No space left on device")

            def stuck():
                raise vfio.QemuStillRunning(4242)
            err = io.StringIO()
            with mock.patch.object(vfio, "publish_json", pub), contextlib.redirect_stderr(err):
                with self.assertRaises(OSError) as cm:
                    vfio.run_lifecycle(p / "r.json", "i", {}, stuck, phase={"guest": True})
            self.assertIn("PID 4242", err.getvalue())
            self.assertIsInstance(cm.exception.__cause__, vfio.QemuStillRunning)
    def test_an_unnamed_child_is_published_as_teardown_unconfirmed(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            def stuck():
                raise vfio.QemuStillRunning(4242, "gone?", [])  # no PID is known
            rep, exc, _ws = self._life(Path(td), stuck)
            self.assertEqual((rep["state"], rep["live_children"], rep["teardown_unconfirmed"]), ("errored", [], True))
            (Path(td) / "x").mkdir()
            rep, _, _ = self._life(Path(td) / "x", lambda: {"passed": False})
            self.assertNotIn("teardown_unconfirmed", rep)

    def test_signal_recorded_with_another_exception_is_still_interrupted(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            flag = vfio.SignalFlag()

            def other():
                flag.signum = 2  # Ctrl-C reached the foreground group: the step died, the flag was recorded
                raise RuntimeError("sh died with SIGINT")
            rep, exc, _ws = self._life(p, other, flag=flag)
            self.assertEqual(rep["state"], "interrupted")
            self.assertEqual(exc.code, 130)

    def test_unkillable_child_is_stopped_once_and_reported(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            cmd, _pidf = self._stub(p, ignore_term=True)
            terms = []
            started = []
            real_popen, track_popen = self._track_popen()
            real_term = real_popen.terminate
            with mock.patch.object(vfio, "QEMU_TERM_WAIT_S", 0.2), mock.patch.object(vfio, "QEMU_KILL_WAIT_S", 0.2), \
                    mock.patch.object(vfio.subprocess, "Popen", track_popen), \
                    mock.patch.object(real_popen, "kill", lambda self_: None), \
                    mock.patch.object(real_popen, "terminate", lambda self_: terms.append(real_term(self_))):
                def ready(_pid):  # the deadline is already past when this returns: TERM is sent to a child that ignores it
                    started.append(_pid)
                    for _ in range(200):
                        if _pidf.exists() and _pidf.read_text():
                            return
                        time.sleep(0.05)
                    self.fail("the stub never started")
                with self.assertRaises(vfio.QemuStillRunning) as cm:
                    vfio.run_qemu_streaming(cmd, p / "l.log", 0.3, on_start=ready)
            self.assertEqual(len(terms), 1)  # the timeout path's stop is the only one
            self.assertEqual(cm.exception.pid, started[0])

    def _wait_ready(self, ready: Path, pids: list | None = None):
        """on_start callback: record the child's PID, then wait until the child has created `ready`."""
        def wait(pid):
            if pids is not None:
                pids.append(pid)
            for _ in range(200):
                if ready.exists():
                    return
                time.sleep(0.02)
            self.fail("child never installed SIGTERM handler")
        return wait

    class _LogFileProxy:
        def __init__(self, f):
            self._f = f

        def fileno(self):
            return self._f.fileno()

        def __enter__(self):
            self._f.__enter__()
            return self

        def __exit__(self, *a):
            return self._f.__exit__(*a)

    def test_late_log_write_failure_keeps_returned_output_matching_log_file(self) -> None:
        import hashlib
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            log_path = p / "serial.log"
            ready = p / "ready"
            script = (
                "import pathlib, signal, sys, time\n"
                "def on_term(_s, _f):\n"
                "    print('NV_RS_VFIO_RUN_END rc=0', flush=True)\n"
                "    sys.exit(0)\n"
                "signal.signal(signal.SIGTERM, on_term)\n"
                "print('NV_RS_VFIO_BOOT_OK', flush=True)\n"
                f"pathlib.Path({str(ready)!r}).write_text('ok')\n"
                "time.sleep(60)\n"
            )
            real_fdopen = vfio.os.fdopen
            real_monotonic = vfio.time.monotonic
            clock_bump = [0.0]

            class EnospcOnLate(self._LogFileProxy):
                def __init__(self, f):
                    super().__init__(f)
                    self._writes = 0

                def write(self, data):
                    self._writes += 1
                    if self._writes >= 2:
                        raise OSError(28, "No space left on device")
                    written = self._f.write(data)
                    clock_bump[0] = 20.0  # expire the timeout only after the first write is persisted
                    return written

            digest = hashlib.sha256()
            with mock.patch.object(vfio.os, "fdopen", lambda fd, *a, **k: EnospcOnLate(real_fdopen(fd, *a, **k))), \
                 mock.patch.object(vfio.time, "monotonic", lambda: real_monotonic() + clock_bump[0]):
                out, _rc, timed_out = vfio.run_qemu_streaming(
                    [sys.executable, "-c", script], log_path, 10.0, digest=digest, on_start=self._wait_ready(ready),
                )
            self.assertTrue(timed_out)
            persisted = log_path.read_bytes()
            self.assertIn(b"NV_RS_VFIO_BOOT_OK", persisted)
            self.assertNotIn(b"NV_RS_VFIO_RUN_END", persisted)
            self.assertEqual(out, persisted.decode(errors="replace"))
            self.assertEqual(digest.hexdigest(), hashlib.sha256(persisted).hexdigest())

    def test_surviving_qemu_skips_blocking_late_log_write(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            ready = p / "ready"
            script = (
                "import pathlib, signal, time\n"
                "def on_term(_s, _f):\n"
                "    print('LATE_AFTER_TERM', flush=True)\n"
                "signal.signal(signal.SIGTERM, on_term)\n"
                f"pathlib.Path({str(ready)!r}).write_text('ok')\n"
                "time.sleep(60)\n"
            )
            started = []
            real_popen, track_popen = self._track_popen()
            real_fdopen = vfio.os.fdopen
            late_writes = []

            class SpyFile(self._LogFileProxy):
                def write(self, data):
                    late_writes.append(bytes(data))
                    return self._f.write(data)

            with mock.patch.object(vfio, "QEMU_TERM_WAIT_S", 0.25), \
                    mock.patch.object(vfio, "QEMU_KILL_WAIT_S", 0.1), \
                    mock.patch.object(vfio.subprocess, "Popen", track_popen), \
                    mock.patch.object(real_popen, "kill", lambda self_: None), \
                    mock.patch.object(vfio.os, "fdopen", lambda fd, *a, **k: SpyFile(real_fdopen(fd, *a, **k))):
                with self.assertRaises(vfio.QemuStillRunning):
                    vfio.run_qemu_streaming(
                        [sys.executable, "-c", script], p / "l.log", 0.2,
                        on_start=self._wait_ready(ready, started),
                    )
            self.assertEqual(late_writes, [])

    @staticmethod
    def _reap_proc(proc: subprocess.Popen, real_kill) -> None:
        try:
            if proc.poll() is None:
                real_kill(proc)
            proc.wait(timeout=5)
        except (OSError, subprocess.SubprocessError):
            pass

    @staticmethod
    def _reap(pid) -> None:
        try:
            os.kill(pid, 9)
            os.waitpid(pid, 0)
        except (ProcessLookupError, ChildProcessError):
            pass  # already gone or reaped

    def test_file_sha256_hashes_regular_files_only(self) -> None:
        import hashlib
        with tempfile.TemporaryDirectory() as td:
            f = Path(td) / "rom.bin"
            f.write_bytes(b"ROM")
            self.assertEqual(vfio.file_sha256(str(f)), hashlib.sha256(b"ROM").hexdigest())
            self.assertIsNone(vfio.file_sha256(td))
            self.assertIsNone(vfio.file_sha256(None))
            self.assertIsNone(vfio.file_sha256(str(Path(td) / "missing")))

    def test_timed_out_host_step_kills_the_whole_process_group(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            pidf = Path(td) / "child.pid"
            with self.assertRaises(subprocess.TimeoutExpired):
                vfio.sh(f"sleep 30 & echo $! > {shlex.quote(str(pidf))}; wait", timeout=0.5)
            child = int(pidf.read_text())
            for _ in range(50):
                if not self._alive(child):  # a zombie awaiting a reaper is gone for our purposes
                    break
                time.sleep(0.1)
            else:
                os.kill(child, 9)
                self.fail("the forked command outlived the timed-out host step")

    def test_unreadable_proc_entries_fail_closed_and_vanished_ones_are_skipped(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            (root / "100").mkdir()                       # no stat file: the process exited
            (root / "101/stat").mkdir(parents=True)      # reading it fails with EISDIR, not ENOENT: cannot tell
            (root / "102").mkdir()
            (root / "102/stat").write_text("102 (x) S 1 77 77 0")
            (root / "103").mkdir()
            (root / "103/stat").write_text("103 (x) S 1 5 5 0")
            self.assertEqual(sorted(vfio.group_members(77, str(root))), [101, 102])
            fd = os.open(td, os.O_RDONLY)
            try:
                (root / "200/fd").mkdir(parents=True)
                os.symlink("/no-such-target", root / "200/fd/3")  # ENOENT: closed meanwhile
                self.assertFalse(vfio.holds_fds(200, [fd], str(root)))
                (root / "201/fd").mkdir(parents=True)
                os.symlink("3", root / "201/fd/3")                # points at itself: ELOOP, not ENOENT: cannot tell
                self.assertTrue(vfio.holds_fds(201, [fd], str(root)))
            finally:
                os.close(fd)

    def test_group_members_and_lock_holders_are_found_by_process_group(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            lockfd = os.open(td, os.O_RDONLY | os.O_DIRECTORY)
            other = os.open("/", os.O_RDONLY | os.O_DIRECTORY)
            proc = subprocess.Popen("sleep 30 & wait", shell=True, pass_fds=(lockfd,), start_new_session=True)
            try:
                for _ in range(50):
                    kids = vfio.group_members(proc.pid)
                    if len(kids) >= 2:
                        break
                    time.sleep(0.1)
                self.assertGreaterEqual(len(kids), 2)  # the shell and its forked sleep
                self.assertTrue(all(vfio.holds_fds(k, [lockfd]) for k in kids))
                self.assertFalse(any(vfio.holds_fds(k, [other]) for k in kids))
                self.assertEqual(vfio.group_members(os.getpgrp() + 10_000_000), [])
            finally:
                os.killpg(proc.pid, 9)
                proc.wait(timeout=5)
                os.close(lockfd)
                os.close(other)

    def test_every_report_carries_live_children_and_phase(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            for sub in ("a", "b", "c"):
                (p / sub).mkdir()
            rep, _exc, _ws = self._life(p / "a", lambda: {"passed": True, "booted": True})
            self.assertEqual((rep["state"], rep["live_children"], rep["phase"]), ("passed", [], "hardware"))

            def stuck():
                raise vfio.QemuStillRunning(4242)
            rep, _exc, _ws = self._life(p / "b", stuck, ph={"guest": True})
            self.assertEqual(rep["state"], "errored")
            self.assertEqual(rep["live_children"], [{"role": "qemu", "pid": 4242, "holds_lock": True}])

            def stuck_step():
                raise vfio.HostStepStuck(77, "modprobe x", [78])
            rep, _exc, _ws = self._life(p / "c", stuck_step)
            self.assertEqual(rep["live_children"], [{"role": "host_step", "pid": 78, "holds_lock": False}])

    def test_prepare_exit_is_published_as_its_final_state(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            out = Path(td) / "r.json"
            ident = {"run_id": "i", "phase": "prepare", "live_children": []}
            for state in ("interrupted", "refused"):
                vfio._PREPARE.update(report=out, ident=ident)
                vfio._finish_prepare(state, "why")
                rep = json.loads(out.read_text())
                self.assertEqual((rep["state"], rep["phase"], rep["live_children"]), (state, "prepare", []))
                self.assertEqual(vfio._PREPARE, {})  # nothing pending a second time
            vfio._finish_prepare("refused", "x")  # no pending report: nothing is written, nothing raised

    def test_unwritable_stderr_does_not_skip_the_final_report(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)

            class Broken:
                def write(self, *_a):
                    raise OSError(5, "I/O error")

                def flush(self):
                    raise OSError(5, "I/O error")
            with mock.patch.object(sys, "stderr", Broken()):
                vfio.run_lifecycle(p / "r.json", "i", {}, lambda: {"passed": True, "booted": True})
            self.assertEqual(json.loads((p / "r.json").read_text())["state"], "passed")

    def test_stuck_host_step_is_errored_and_keeps_the_lock_fd(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            lockish = os.open(td, os.O_RDONLY | os.O_DIRECTORY)
            self.addCleanup(os.close, lockish)  # runs even when the process checks below fail
            childf = Path(td) / "child.pid"
            made = []
            real = vfio.subprocess.Popen

            def spy(*a, **k):
                made.append(real(*a, **k))
                return made[-1]
            try:
                with mock.patch.object(vfio, "HOST_STEP_FDS", [lockish]), mock.patch.object(vfio, "HOST_STEP_KILL_WAIT_S", 0.2), \
                        mock.patch.object(vfio.subprocess, "Popen", spy), mock.patch.object(real, "kill", lambda self_: None), \
                        mock.patch.object(vfio.os, "killpg", lambda *_a: None):
                    with self.assertRaises(vfio.HostStepStuck) as cm:
                        vfio.sh(f"sleep 20 & echo $! > {shlex.quote(str(childf))}; wait", timeout=0.2)
                self.assertIsInstance(cm.exception, vfio.QemuStillRunning)  # lifecycle: errored, workspace kept
                kids = cm.exception.children  # the group's survivors (shell AND its forked sleep), each with the lock verdict
                self.assertIn(made[0].pid, [k["pid"] for k in kids])
                self.assertGreaterEqual(len(kids), 2)
                self.assertTrue(all(k["role"] == "host_step" and k["holds_lock"] for k in kids), kids)
                self.assertTrue(Path(f"/proc/{made[0].pid}/fd/{lockish}").exists())  # the step holds the lock fd
                self.assertTrue(made[0].stdout.closed)
                self.assertTrue(made[0].stderr.closed)
            finally:
                for pr in made:  # the test owns this process group: kill all of it, then reap
                    try:
                        os.killpg(pr.pid, 9)
                    except ProcessLookupError:
                        pass
                    pr.wait(timeout=5)
                # only processes this test started are checked (a /proc with hidepid hides foreign ones): the shell (reaped
                # above) and its sleep, whose PID the shell wrote down
                for _ in range(50 if made else 0):  # no process started: there is no marker to wait for
                    if childf.exists() and childf.read_text().strip():
                        break
                    time.sleep(0.1)
                if childf.exists() and childf.read_text().strip():  # a missing marker must not mask the real failure
                    child = int(childf.read_text())
                    for _ in range(50):  # a zombie awaiting a reaper counts as gone
                        if not self._alive(child):
                            break
                        time.sleep(0.1)
                    else:
                        os.kill(child, 9)
                        self.fail(f"the test's sleep {child} outlived the process group kill")

    def test_failed_host_step_includes_bounded_stderr_in_report_error(self) -> None:
        with self.assertRaises(subprocess.CalledProcessError) as cm_txt:
            vfio.sh("echo 'modprobe: FATAL: Module vfio-pci not found' >&2; exit 1")
        self.assertIsInstance(cm_txt.exception, vfio.HostStepError)
        self.assertTrue(
            str(cm_txt.exception).endswith("(stderr: modprobe: FATAL: Module vfio-pci not found)"),
            str(cm_txt.exception),
        )

        with self.assertRaises(subprocess.CalledProcessError) as cm_bin:
            vfio.sh("printf '\\377bad-utf8\\n' >&2; exit 2", binary=True)
        self.assertTrue(
            str(cm_bin.exception).endswith("(stderr: \ufffdbad-utf8)"),
            str(cm_bin.exception),
        )

        with self.assertRaises(subprocess.CalledProcessError) as cm_empty:
            vfio.sh("exit 3")
        self.assertNotIn("(stderr:", str(cm_empty.exception))

        long_err = "E" * (vfio.HOST_STEP_STDERR_MAX + 50)
        exc_long = vfio.HostStepError(1, "cmd", stderr=long_err)
        self.assertTrue(
            str(exc_long).endswith(f"(stderr: {'E' * vfio.HOST_STEP_STDERR_MAX}...)"),
            str(exc_long),
        )

        with tempfile.TemporaryDirectory() as td:
            rep, exc, _ = self._life(Path(td), lambda: vfio.sh("echo 'device busy' >&2; exit 1"))
            self.assertIsInstance(exc, vfio.HostStepError)
            self.assertEqual(rep["state"], "refused")
            self.assertTrue(str(exc).endswith("(stderr: device busy)"), str(exc))
            self.assertTrue(rep["error"].endswith("(stderr: device busy)"), rep["error"])

    def _life(self, td: Path, do_run, ph=None, flag=None):
        import json
        ws = vfio.Workspace(td / "ws")
        (td / "ws").mkdir()
        try:
            vfio.run_lifecycle(td / "r.json", "i", {}, do_run, flag=flag, phase=ph if ph is not None else {}, workspace=ws)
            exc = None
        except BaseException as e:
            exc = e
        return json.loads((td / "r.json").read_text()), exc, ws

    def test_a_tool_without_hardware_can_name_its_phase_in_the_final_report(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            vfio.publish_json(p / "r.json", {"run_id": "i", "state": "started"})
            vfio.run_lifecycle(p / "r.json", "i", {}, lambda: {"passed": True}, phase={}, phase_name="compare_only")
            self.assertEqual(json.loads((p / "r.json").read_text())["phase"], "compare_only")
            vfio.run_lifecycle(p / "r2.json", "i", {}, lambda: {"passed": True}, phase={})
            self.assertEqual(json.loads((p / "r2.json").read_text())["phase"], "hardware")

    def test_lifecycle_states_for_each_injection_point(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            # signal before the guest started (a host phase check)
            flag = vfio.SignalFlag()

            def host_phase():
                flag.signum = 15
                flag.check()
            rep, exc, ws = self._life(p, host_phase, flag=flag)
            self.assertEqual(rep["state"], "interrupted")
            self.assertEqual(exc.code, 128 + 15)
            self.assertFalse(ws.path.exists())
            # signal after do_run returned, before the final publish (covered by the lifecycle's own check)
            flag2 = vfio.SignalFlag()

            def late():
                flag2.signum = 2
                return {"passed": True, "booted": True}
            rep, exc, ws = self._life(p, late, flag=flag2)
            self.assertEqual((rep["state"], rep["passed"]), ("interrupted", False))
            # a child that cannot be confirmed gone beats a signal: errored with the PID, workspace kept
            flag3 = vfio.SignalFlag()

            def stuck():
                flag3.signum = 2
                raise vfio.QemuStillRunning(4242)
            rep, exc, ws = self._life(p, stuck, ph={"guest": True}, flag=flag3)
            self.assertEqual(rep["state"], "errored")
            self.assertIn("PID 4242", rep["error"])
            self.assertTrue(ws.path.exists())
            ws.keep = False
            ws.remove()
            # exception before / after the guest started; timeout; died before boot; failed; passed
            def boom():
                raise RuntimeError("x")
            self.assertEqual(self._life(p, boom)[0]["state"], "refused")
            self.assertEqual(self._life(p, boom, ph={"guest": True})[0]["state"], "errored")
            self.assertEqual(self._life(p, lambda: {"passed": False, "timed_out": True}, ph={"guest": True})[0]["state"], "timed_out")
            self.assertEqual(self._life(p, lambda: {"passed": False, "booted": False}, ph={"guest": True})[0]["state"], "errored")
            self.assertEqual(self._life(p, lambda: {"passed": False}, ph={"guest": True})[0]["state"], "failed")
            self.assertEqual(self._life(p, lambda: {"passed": True}, ph={"guest": True})[0]["state"], "passed")
            for st in ("errored", "timed_out", "interrupted", "refused"):
                self.assertNotIn(st, vfio.FINAL_STATES)

    def test_signal_preserves_concurrent_error_and_host_oops_diagnostics(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            # Concurrent bind/runtime error plus recorded SIGTERM keeps both in report["error"].
            flag1 = vfio.SignalFlag()

            def bind_failed_after_sigterm():
                flag1.signum = 15
                raise RuntimeError("failed to bind 0000:01:00.0 to vfio-pci")

            rep, exc, _ = self._life(p, bind_failed_after_sigterm, flag=flag1)
            self.assertEqual((rep["state"], exc.code), ("interrupted", 128 + 15))
            self.assertIn("signal 15", rep["error"])
            self.assertIn("failed to bind 0000:01:00.0 to vfio-pci", rep["error"])

            # Concurrent host oops taint refusal plus recorded SIGTERM preserves host_oops_or_unknown_taint and detail.
            flag2 = vfio.SignalFlag()
            taint = p / "tainted"
            taint.write_text("128\n")

            def oops_after_sigterm():
                flag2.signum = 15
                vfio.check_oops_taint(taint, "binding 0000:01:00.0")

            rep, exc, _ = self._life(p, oops_after_sigterm, flag=flag2)
            self.assertEqual((rep["state"], exc.code), ("interrupted", 128 + 15))
            self.assertTrue(rep["host_oops_or_unknown_taint"])
            self.assertIn("oops taint bit set (128)", rep["host_oops_error"])
            self.assertIn("signal 15", rep["error"])
            self.assertIn("oops taint bit set (128)", rep["error"])

            # Post-QEMU host oops plus late signal after do_run returned keeps both in report["error"].
            flag3 = vfio.SignalFlag()

            def late_signal_with_post_qemu_oops():
                flag3.signum = 15
                return {
                    "passed": False,
                    "booted": True,
                    "host_oops_or_unknown_taint": True,
                    "host_oops_error": "host kernel has oops taint bit set (128) before publishing the verdict",
                }

            rep, exc, _ = self._life(p, late_signal_with_post_qemu_oops, flag=flag3)
            self.assertEqual((rep["state"], exc.code), ("interrupted", 128 + 15))
            self.assertTrue(rep["host_oops_or_unknown_taint"])
            self.assertIn("signal 15", rep["error"])
            self.assertIn("oops taint bit set (128)", rep["error"])

class RunDirectoryDesignTests(unittest.TestCase):
    def _two_gpus(self, sysfs: Path) -> None:
        (sysfs / "bus/pci/drivers/vfio-pci").mkdir(parents=True)
        (sysfs / "bus/pci/drivers/vfio-pci/bind").write_text("")
        (sysfs / "bus/pci/drivers/nouveau").mkdir(parents=True)
        for bdf in ("0000:26:00.0", "0000:27:00.0"):
            dev = sysfs / "bus/pci/devices" / bdf
            (dev / "iommu_group/devices" / bdf).mkdir(parents=True)
            (dev / "vendor").write_text("0x10de\n")
            (dev / "class").write_text("0x030000\n")
            (dev / "driver").symlink_to(sysfs / "bus/pci/drivers/nouveau")

    def test_a_signal_stops_before_the_next_gpu_and_the_report_lists_what_was_switched(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td)
            self._two_gpus(sysfs)
            flag = vfio.SignalFlag()
            record: list = []
            calls: list = []

            def fake_sh(cmd, *a, **k):
                calls.append(cmd)
                flag.signum = 2  # the signal arrives while the first device is being switched
            with mock.patch.object(vfio, "sh", fake_sh):
                with self.assertRaises(vfio.Interrupted):
                    vfio.ensure_all_vfio_bound(["0000:26:00.0", "0000:27:00.0"], sys_root=sysfs, flag=flag, record=record)
            self.assertEqual([r["bdf"] for r in record], ["0000:26:00.0"])
            self.assertEqual(record[0]["before"], "nouveau")
            self.assertTrue(calls and not any("0000:27:00.0" in c for c in calls))  # the finished device was completed, the next untouched

    def test_signal_during_validation_skips_vfio_preload(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td)
            self._two_gpus(sysfs)
            (sysfs / "bus/pci/drivers/vfio-pci/bind").unlink()
            (sysfs / "bus/pci/drivers/vfio-pci").rmdir()
            bdf = "0000:26:00.0"
            flag = vfio.SignalFlag()
            record: list = []
            validate = vfio.validate_vfio_targets

            def interrupted_validation(*a, **k):
                plans = validate(*a, **k)
                flag.signum = signal.SIGTERM
                return plans

            with mock.patch.object(vfio, "validate_vfio_targets", interrupted_validation), mock.patch.object(vfio, "sh") as sh:
                with self.assertRaises(vfio.Interrupted):
                    vfio.ensure_all_vfio_bound([bdf], sys_root=sysfs, flag=flag, record=record)
                sh.assert_not_called()
            self.assertEqual(record, [])
            self.assertEqual(vfio.bound_driver(bdf, sys_root=sysfs), "nouveau")

    def test_signal_during_fallback_modprobe_skips_pci_writes(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td)
            self._two_gpus(sysfs)
            bind = sysfs / "bus/pci/drivers/vfio-pci/bind"
            bind.unlink()
            bdf = "0000:26:00.0"
            flag = vfio.SignalFlag()
            calls: list = []
            record: list = []

            def fake_sh(cmd, *a, **k):
                calls.append(cmd)
                if cmd == "modprobe vfio-pci":
                    bind.write_text("")
                    flag.signum = signal.SIGTERM

            with mock.patch.object(vfio, "sh", fake_sh):
                with self.assertRaises(vfio.Interrupted):
                    vfio.ensure_all_vfio_bound([bdf], sys_root=sysfs, flag=flag, record=record)
            self.assertEqual(calls, ["modprobe vfio-pci"])
            self.assertEqual(record, [{"bdf": bdf, "before": "nouveau", "after": "nouveau"}])

    def test_a_plan_that_changed_under_the_locks_touches_nothing(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td)
            self._two_gpus(sysfs)
            with mock.patch.object(vfio, "sh") as m:
                with self.assertRaisesRegex(RuntimeError, "binding plan changed"):
                    vfio.ensure_all_vfio_bound(["0000:26:00.0"], sys_root=sysfs, expect_plans=[["0000:26:00.0", "0000:26:00.1"]])
                m.assert_not_called()

    def test_lock_all_is_sorted_deduplicated_and_closes_partial_locks_on_failure(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            for b in ("0000:01:00.0", "0000:02:00.0"):
                (root / "bus/pci/devices" / b).mkdir(parents=True)
            held = vfio.lock_pci("0000:02:00.0", root)  # another run holds the second device
            try:
                before = len(os.listdir("/proc/self/fd"))
                with self.assertRaises(ValueError):
                    vfio.lock_all(["0000:02:00.0", "0000:01:00.0", "0000:01:00.0"], root)
                self.assertEqual(len(os.listdir("/proc/self/fd")), before)  # the first lock was closed again
            finally:
                os.close(held)
            fds = vfio.lock_all(["0000:02:00.0", "0000:01:00.0", "0000:01:00.0"], root)
            try:
                self.assertEqual(len(fds), 2)
            finally:
                for fd in fds:
                    os.close(fd)

    def test_the_deadline_still_applies_after_the_serial_stream_closed(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            code = "import os, time; os.close(1); os.close(2); time.sleep(60)"
            t0 = time.monotonic()
            with mock.patch.object(vfio, "QEMU_TERM_WAIT_S", 2.0):
                out, rc, timed_out = vfio.run_qemu_streaming([sys.executable, "-c", code], Path(td) / "l.log", 0.5)
            self.assertTrue(timed_out)
            self.assertLess(time.monotonic() - t0, 10)

    def test_a_guest_that_finished_before_a_late_deadline_check_is_not_a_timeout(self) -> None:
        for closes_first in (False, True):
            with self.subTest(closes_first=closes_first), tempfile.TemporaryDirectory() as td:
                code = "import os; os.write(1, b'done\\n'); " + ("os.close(1); os.close(2); " if closes_first else "") + "os._exit(3)"

                def late(pid: int) -> None:  # the runner is scheduled again only after the exit and the deadline
                    os.waitid(os.P_PID, pid, os.WEXITED | os.WNOWAIT)
                    time.sleep(max(0.0, deadline - time.monotonic()))
                deadline = time.monotonic() + 0.3
                out, rc, timed_out = vfio.run_qemu_streaming([sys.executable, "-c", code], Path(td) / "l.log", 0.2, on_start=late)
                self.assertEqual((out, rc, timed_out), ("done\n", 3, False))

    def test_a_directory_link_that_cannot_be_read_is_not_left_out_of_the_digest(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            top = Path(td)
            (top / "real").mkdir()
            (top / "link").symlink_to("real")
            self.assertEqual(vfio._walk_names(top), ["link"])
            real_lstat = os.lstat

            def lstat(path, *a, **k):
                if os.fspath(path) == str(top / "link"):
                    raise OSError(errno.EIO, os.strerror(errno.EIO), str(path))
                return real_lstat(path, *a, **k)
            with mock.patch.object(os, "lstat", lstat), self.assertRaisesRegex(ValueError, "link"):
                vfio._walk_names(top)

    def test_stock_modules_come_from_the_default_directories_when_there_is_no_override(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            d = root / "target/stock-580-kmods"
            d.mkdir(parents=True)
            (d / "nvidia.ko").write_bytes(b"NV")
            (d / "nvidia-uvm.ko").write_bytes(b"UV")
            with mock.patch.object(vfio, "ROOT", root), mock.patch.object(vfio, "module_version", lambda ko: "580.1"):
                rec = vfio.stage_stock_modules(None, "no-such-kernel", root / "dst")
            self.assertEqual((rec["source"], rec["dir"], list(rec["modules"])),
                             ("default", str(d), ["nvidia.ko", "nvidia-uvm.ko"]))

    def test_uvm_module_is_required_for_an_automatic_source_and_when_asked_for(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            d = root / "target/stock-580-kmods"
            d.mkdir(parents=True)
            (d / "nvidia.ko").write_bytes(b"NV")
            ov = root / "ov"
            ov.mkdir()
            (ov / "nvidia.ko").write_bytes(b"NV")
            with mock.patch.object(vfio, "ROOT", root), mock.patch.object(vfio, "module_version", lambda ko: "580.1"):
                with self.assertRaisesRegex(ValueError, "nvidia-uvm.ko"):  # automatic source
                    vfio.stage_stock_modules(None, "no-such-kernel", root / "dst1")
                with self.assertRaisesRegex(ValueError, "nvidia-uvm.ko"):  # explicit source, suite needs UVM
                    vfio.stage_stock_modules(ov, "k", root / "dst2", require_uvm=True)
                rec = vfio.stage_stock_modules(ov, "k", root / "dst3")  # explicit source, custom command
            self.assertIs(rec["uvm_staged"], False)
            self.assertIs(rec["uvm_loaded"], False)
            self.assertEqual(list(rec["modules"]), ["nvidia.ko"])

    def test_a_fifo_named_like_a_module_or_hashed_input_is_refused_not_waited_on(self) -> None:
        import signal
        def _alarm(*_a):
            raise AssertionError("blocked on a FIFO")
        old = signal.signal(signal.SIGALRM, _alarm)
        signal.alarm(10)
        try:
            with tempfile.TemporaryDirectory() as td:
                p = Path(td)
                for bad in ("nvidia.ko", "nvidia-uvm.ko"):
                    src = p / bad[:-3] / "src"
                    src.mkdir(parents=True)
                    for good in ("nvidia.ko", "nvidia-uvm.ko"):
                        (src / good).write_bytes(b"ok")
                    (src / bad).unlink()
                    os.mkfifo(src / bad)
                    with self.assertRaises(ValueError):
                        vfio.stage_stock_modules(src, "k", p / bad[:-3] / "dst")
                os.mkfifo(p / "rom")
                self.assertIsNone(vfio.file_sha256(str(p / "rom")))
                (p / "notdir").write_bytes(b"x")
                with self.assertRaisesRegex(ValueError, "cannot open stock module directory"):
                    vfio.stage_stock_modules(p / "notdir", "k", p / "dst")
        finally:
            signal.alarm(0)
            signal.signal(signal.SIGALRM, old)

    @staticmethod
    def _GIT_ENV(td: str) -> dict:  # a scrubbed environment: never GIT_DIR & co. from a hook
        return {"GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@t", "GIT_COMMITTER_NAME": "t",
                "GIT_COMMITTER_EMAIL": "t@t", "PATH": os.environ["PATH"], "HOME": td}

    def _git_repo(self, td: str) -> Path:
        repo = Path(td)
        env = self._GIT_ENV(td)
        for cmd in (["init", "-q", "-b", "main"], ["add", "a.txt", ".gitignore"], ["commit", "-qm", "c"]):
            if cmd[0] == "add":
                (repo / "a.txt").write_text("A")
                (repo / ".gitignore").write_text("ign\n")
            subprocess.run(["git", "-C", str(repo), *cmd], check=True, env=env)
        return repo

    def test_a_deleted_tracked_file_is_a_known_state_and_a_nested_repository_is_refused_by_name(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            repo = self._git_repo(td)
            base = vfio.tree_identity(repo)
            (repo / "a.txt").unlink()
            gone = vfio.tree_identity(repo)
            self.assertIsInstance(gone, dict)  # not "unknown": the file is absent, and that is part of the identity
            self.assertNotEqual(gone["tracked_sha256"], base["tracked_sha256"])
            (repo / "nested").mkdir()
            subprocess.run(["git", "-C", str(repo / "nested"), "init", "-q"], check=True, env=self._GIT_ENV(td))
            (repo / "nested/f").write_text("x")
            err = io.StringIO()
            with contextlib.redirect_stderr(err):
                self.assertEqual(vfio.tree_identity(repo), "unknown")
            self.assertIn(str(repo / "nested"), err.getvalue())

    def test_tree_identity_sees_modified_untracked_but_not_ignored_files(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            repo = self._git_repo(td)
            base = vfio.tree_identity(repo)
            self.assertEqual(len(base["head"]), 40)
            self.assertEqual(vfio.tree_identity(repo), base)
            (repo / "ign").write_text("x")  # ignored: not part of what the tree is
            self.assertEqual(vfio.tree_identity(repo), base)
            (repo / "a.txt").write_text("B")
            mod = vfio.tree_identity(repo)
            self.assertNotEqual(mod["diff_sha256"], base["diff_sha256"])
            self.assertEqual(mod["untracked_sha256"], base["untracked_sha256"])
            (repo / "new.py").write_text("1")
            new = vfio.tree_identity(repo)
            self.assertNotEqual(new["untracked_sha256"], mod["untracked_sha256"])
            (repo / "new.py").write_text("2")  # same name, other content
            self.assertNotEqual(vfio.tree_identity(repo)["untracked_sha256"], new["untracked_sha256"])
            after_content = vfio.tree_identity(repo)
            (repo / "new.py").chmod(0o755)  # an exec bit of an untracked file is part of what the guest sees
            self.assertNotEqual(vfio.tree_identity(repo)["untracked_sha256"], after_content["untracked_sha256"])

    def test_tree_identity_ignores_git_environment_inherited_from_a_hook(self) -> None:
        with tempfile.TemporaryDirectory() as a, tempfile.TemporaryDirectory() as b:
            repo, other = self._git_repo(a), self._git_repo(b)
            (other / "only-in-other.txt").write_text("x")
            subprocess.run(["git", "-C", b, "add", "."], check=True, env=self._GIT_ENV(b))
            subprocess.run(["git", "-C", b, "commit", "-qm", "o"], check=True, env=self._GIT_ENV(b))
            want = vfio.tree_identity(repo)
            self.assertIsInstance(want, dict)
            hostile = {"GIT_DIR": str(other / ".git"), "GIT_WORK_TREE": b, "GIT_INDEX_FILE": str(other / ".git" / "index")}
            with mock.patch.dict(os.environ, hostile):
                self.assertEqual(vfio.tree_identity(repo), want)  # not the other repository's HEAD or files
                self.assertTrue(vfio.git_cmd(repo, "status").startswith("env -u GIT_ALTERNATE_OBJECT_DIRECTORIES "))
            self.assertNotEqual(want["head"], vfio.tree_identity(other)["head"])

    def test_tree_identity_sees_hidden_edits_and_survives_odd_names(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            repo = self._git_repo(td)
            base = vfio.tree_identity(repo)
            subprocess.run(["git", "-C", td, "update-index", "--skip-worktree", "a.txt"], check=True, env=self._GIT_ENV(td))
            (repo / "a.txt").write_text("hidden edit")  # git diff does not see a skip-worktree edit
            hidden = vfio.tree_identity(repo)
            self.assertEqual(hidden["diff_sha256"], base["diff_sha256"])
            self.assertNotEqual(hidden["tracked_sha256"], base["tracked_sha256"])
            (repo / os.fsdecode(b"bad-\xff-name")).write_text("x")  # not UTF-8: still an identity, not a crash
            self.assertIsInstance(vfio.tree_identity(repo), dict)

    def test_tree_identity_does_not_rewrite_the_index(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            repo = self._git_repo(td)
            (repo / "a.txt").touch()  # stat-dirty only: a plain `git diff` would refresh (rewrite) the index
            before = (repo / ".git/index").read_bytes()
            vfio.tree_identity(repo)
            self.assertEqual((repo / ".git/index").read_bytes(), before)

    def test_out_dir_inside_the_checkout_is_refused_even_through_links_and_dotdot(self) -> None:
        with tempfile.TemporaryDirectory() as td, tempfile.TemporaryDirectory() as other:
            repo = Path(td) / "repo"
            (repo / "target").mkdir(parents=True)
            (Path(other) / "ln").symlink_to(repo / "target")
            with mock.patch.object(vfio, "ROOT", repo):
                for arg in (repo / "target/run", repo / "x", repo / "target/../run2",
                            Path(other) / "ln/run3", repo):
                    with self.assertRaisesRegex(ValueError, "checkout"):
                        vfio.make_out_dir(str(arg), "t")
                self.assertEqual(list((repo / "target").iterdir()), [])
                self.assertTrue(vfio.make_out_dir(str(Path(other) / "ok"), "t").is_dir())

    def test_run_directory_is_never_inside_a_directory_shared_with_the_guest(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            models = p / "data/models"
            models.mkdir(parents=True)
            (p / "sib").mkdir()
            (p / "lnk").symlink_to(models)
            repo = p / "repo"
            repo.mkdir()
            with mock.patch.object(vfio, "ROOT", repo):
                for arg in (models / "run", p / "lnk/run", models):
                    with self.assertRaisesRegex(ValueError, "guest can read"):
                        vfio.make_out_dir(str(arg), "t", [str(models)])
                with self.assertRaisesRegex(ValueError, "guest can read"):  # a home mount covering the parent
                    vfio.make_out_dir(str(p / "data/run"), "t", [str(p / "data")])
                self.assertEqual(list(models.iterdir()), [])
                default_base = Path("/var/tmp") if Path("/var/tmp").is_dir() else Path(tempfile.gettempdir())
                with self.assertRaisesRegex(ValueError, "guest can read"):  # --home-mount covers the default place
                    vfio.make_out_dir(None, "t", [str(default_base)])
                with self.assertRaisesRegex(ValueError, "guest can read"):
                    vfio.make_out_dir(None, "t", ["/"])
                # A sibling directory under the default base (even one named "run") does not overlap a fresh mkdtemp.
                # Isolate the default base inside td so host /var/tmp symlinks cannot affect the test.
                fake_base = p / "default_base"
                (fake_base / "run").mkdir(parents=True)
                real_is_dir = Path.is_dir

                def fake_is_dir(path_self: Path) -> bool:
                    return False if str(path_self) == "/var/tmp" else real_is_dir(path_self)

                with mock.patch.object(Path, "is_dir", fake_is_dir), \
                        mock.patch.object(vfio.tempfile, "gettempdir", return_value=str(fake_base)):
                    d_default = vfio.make_out_dir(None, "t", [str(fake_base / "run")])
                    self.assertTrue(d_default.is_dir())
                    self.assertEqual(d_default.parent, fake_base)
                with self.assertRaisesRegex(ValueError, "guest can read"):
                    vfio.make_out_dir(str(p / "sib/run"), "t", ["/"])
                d = vfio.make_out_dir(str(p / "sib/run"), "t", [str(models)])  # allowed sibling
                self.assertTrue(d.is_dir())

    def test_a_sticky_world_writable_directory_is_not_a_trusted_stock_source_itself(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            d = Path(td) / "drop"
            d.mkdir()
            os.chmod(d, 0o1777)  # sticky: nobody can replace entries, but anybody can ADD nvidia.ko
            self.assertIsNone(vfio.trusted_dir_problem(d))          # fine as an ancestor
            self.assertIn("writable", vfio.trusted_dir_problem(d, leaf_strict=True))
            (d / "nvidia.ko").write_bytes(b"x")
            with self.assertRaisesRegex(ValueError, "not a trusted directory"):
                vfio.stage_stock_modules(d, "k", Path(td) / "dst")
            (d / "sub").mkdir()
            self.assertIsNone(vfio.trusted_dir_problem(d / "sub", leaf_strict=True))  # a sticky ANCESTOR is still fine

    def test_make_out_dir_checks_the_ancestry_of_the_default_base(self) -> None:
        with mock.patch.object(vfio, "trusted_dir_problem", lambda *a, **k: "/var/tmp is owned by uid 4242"):
            with self.assertRaisesRegex(ValueError, "untrusted"):
                vfio.make_out_dir(None, "t")

    def test_trusted_dir_problem_names_untrusted_owners_and_replaceable_ancestors(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            (p / "a/b").mkdir(parents=True)
            self.assertIsNone(vfio.trusted_dir_problem(p / "a/b"))
            os.chmod(p / "a", 0o777)  # anyone can replace b
            self.assertIn("writable", vfio.trusted_dir_problem(p / "a/b"))
            os.chmod(p / "a", 0o1777)  # sticky: like /tmp
            self.assertIsNone(vfio.trusted_dir_problem(p / "a/b"))
            os.chmod(p / "a", 0o700)
            real_lstat, prefix = os.lstat, str(p.resolve())

            def foreign(path, *a, **k):  # every path under the fixture belongs to uid 4243, whoever runs the test
                st = real_lstat(path, *a, **k)
                # the fixture belongs to uid 4243; its ancestors (a TMPDIR below a home directory) to root
                st = os.stat_result((st.st_mode, st.st_ino, st.st_dev, st.st_nlink,
                                     4243 if str(path).startswith(prefix) else 0, st.st_gid, st.st_size,
                                     int(st.st_atime), int(st.st_mtime), int(st.st_ctime)))
                return st
            with mock.patch.object(vfio.os, "lstat", foreign), mock.patch.object(vfio.os, "geteuid", return_value=4242), \
                 mock.patch.dict(os.environ, {"SUDO_UID": ""}):
                self.assertIn("owned by uid 4243", vfio.trusted_dir_problem(p / "a/b"))
            with mock.patch.object(vfio.os, "lstat", foreign), mock.patch.object(vfio.os, "geteuid", return_value=4242), \
                 mock.patch.dict(os.environ, {"SUDO_UID": "4243"}):
                self.assertIsNone(vfio.trusted_dir_problem(p / "a/b"))  # the invoking sudo user is trusted
            (p / "link").symlink_to(p / "a")
            os.chmod(p / "a", 0o777)
            self.assertIn("writable", vfio.trusted_dir_problem(p / "link/b"))  # judged on the resolved path

    def test_out_dir_and_stock_dir_under_a_replaceable_parent_are_refused(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            (p / "w").mkdir()
            os.chmod(p / "w", 0o777)
            with mock.patch.object(vfio, "ROOT", p / "repo"):
                with self.assertRaisesRegex(ValueError, "untrusted parent"):
                    vfio.make_out_dir(str(p / "w/run"), "t")
            self.assertFalse((p / "w/run").exists())
            (p / "w/stock").mkdir()
            (p / "w/stock/nvidia.ko").write_bytes(b"x")
            with self.assertRaisesRegex(ValueError, "not a trusted directory"):
                vfio.stage_stock_modules(p / "w/stock", "k", p / "dst")
            self.assertFalse((p / "dst/nvidia.ko").exists())

    def test_reports_are_published_through_the_retained_directory_fd(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            d = vfio.make_out_dir(str(Path(td) / "run"), "t")
            moved = Path(td) / "moved"
            os.rename(d, moved)  # the name now resolves to nothing; the retained fd still names the run dir
            evil = Path(td) / "run"
            evil.mkdir()
            vfio.publish_json(d / "report.json", {"state": "started"})
            self.assertEqual(json.loads((moved / "report.json").read_text())["state"], "started")
            self.assertEqual(list(evil.iterdir()), [])
            self.assertEqual([x.name for x in moved.iterdir()], ["report.json"])  # no temp file left

    def test_tree_identity_is_unknown_when_git_fails(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            self.assertEqual(vfio.tree_identity(Path(td)), "unknown")  # not a git checkout
        with tempfile.TemporaryDirectory() as td:
            repo = self._git_repo(td)
            (repo / "bad").symlink_to("/nonexistent")  # a dangling link is hashed by its target, not unreadable
            self.assertIsInstance(vfio.tree_identity(repo), dict)
            (repo / "unreadable").write_text("x")
            (repo / "unreadable").chmod(0)
            try:
                if os.geteuid() != 0:
                    self.assertEqual(vfio.tree_identity(repo), "unknown")
            finally:
                (repo / "unreadable").chmod(0o600)

    def test_both_ignored_input_dirs_are_always_digested_with_contents_links_and_exec_bits(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            self.assertEqual(vfio.ignored_inputs(root), {vfio.USERSPACE_DIR: "absent", "target/hardware-hello": "absent",
                                                         vfio.LIVE_RUST_MODULE: "absent", vfio.LIVE_RUST_HELPER: "absent"})
            d = root / vfio.USERSPACE_DIR
            d.mkdir(parents=True)
            (d / "libx.so.1").write_bytes(b"1")
            (d / "libx.so").symlink_to("libx.so.1")
            h = [vfio.ignored_inputs(root)[vfio.USERSPACE_DIR]]
            self.assertEqual(h[0], vfio.ignored_inputs(root)[vfio.USERSPACE_DIR])
            for change in (lambda: (d / "libx.so.1").write_bytes(b"2"), lambda: (d / "libx.so.1").chmod(0o755),
                           lambda: ((d / "libx.so").unlink(), (d / "libx.so").symlink_to("other"))):
                change()
                h.append(vfio.ignored_inputs(root)[vfio.USERSPACE_DIR])
            self.assertEqual(len(set(h)), 4)
            hh = root / "target/hardware-hello"
            hh.mkdir(parents=True)
            (hh / "cuda-parity-suite").write_bytes(b"ELF1")  # the default workload's binary
            a1 = vfio.ignored_inputs(root)["target/hardware-hello"]
            (hh / "cuda-parity-suite").write_bytes(b"ELF2")
            self.assertNotEqual(vfio.ignored_inputs(root)["target/hardware-hello"], a1)

    def test_the_live_rust_module_a_guest_script_may_load_is_digested(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            (root / "kernel-open").mkdir()
            for rel in (vfio.LIVE_RUST_MODULE, vfio.LIVE_RUST_HELPER):
                with self.subTest(rel=rel):
                    (root / rel).write_bytes(b"KO1")
                    a = vfio.ignored_inputs(root)[rel]
                    self.assertEqual(a, hashlib.sha256(b"KO1").hexdigest())
                    (root / rel).write_bytes(b"KO2")  # rebuilt while the guest runs
                    self.assertNotEqual(vfio.ignored_inputs(root)[rel], a)

    def test_unknown_identities_are_never_equal(self) -> None:
        d = {"head": "h"}
        self.assertTrue(vfio.tree_known_and_equal(d, dict(d)))
        for a, b in (("unknown", "unknown"), (d, "unknown"), ("unknown", d), (d, {"head": "x"}), (None, None)):
            self.assertFalse(vfio.tree_known_and_equal(a, b))

    def test_host_userspace_digest_follows_links_to_the_real_file(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            real = Path(td) / "libnvidia-ml.so.580.178.04"
            real.write_bytes(b"L")
            (Path(td) / "libnvidia-ml.so.1").symlink_to(real.name)
            got = vfio.host_userspace_digests([td + "/libnvidia-*.so*", td + "/none*"])
            self.assertEqual(got.pop(td + "/none*"), "absent")  # a glob that matched nothing is said so, not left out
            self.assertEqual(set(got.values()), {hashlib.sha256(b"L").hexdigest()})
            got = vfio.host_userspace_digests([td + "/libnvidia-*.so*"])
            real.write_bytes(b"M")
            self.assertNotEqual(vfio.host_userspace_digests([td + "/libnvidia-*.so*"]), got)

    def test_host_userspace_digests_cover_the_multiarch_directory_and_lib64(self) -> None:
        """A Fedora host keeps the libraries the guest loads in /usr/lib64, a Debian host in the multiarch directory."""
        for home, other in (("/usr/lib64", "/usr/lib/x86_64-linux-gnu"), ("/usr/lib/x86_64-linux-gnu", "/usr/lib64")):
            with self.subTest(home=home), tempfile.TemporaryDirectory() as td:
                libs = Path(td + home)
                libs.mkdir(parents=True)
                (libs / "libnvidia-ml.so.1").write_bytes(b"M")
                (libs / "libcuda.so.1").write_bytes(b"C")
                rooted = [td + g for g in vfio.HOST_USERSPACE_GLOBS]  # the default list, under a root of its own
                got = vfio.host_userspace_digests(rooted)
                self.assertEqual(got[f"{td}{home}/libnvidia-ml.so.1"], hashlib.sha256(b"M").hexdigest())
                self.assertEqual(got[f"{td}{home}/libcuda.so.1"], hashlib.sha256(b"C").hexdigest())
                self.assertEqual({got[f"{td}{other}/libnvidia-*.so*"], got[f"{td}{other}/libcuda*.so*"]}, {"absent"})
                self.assertEqual(got[td + "/usr/bin/nvidia-smi"], "absent")
                (libs / "libcuda.so.1").write_bytes(b"D")  # a library swapped between two runs is a different experiment
                self.assertFalse(vfio.all_known_and_equal(got, vfio.host_userspace_digests(rooted)))

    def test_path_stat_records_size_and_mtime(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            f = Path(td) / "f"
            f.write_bytes(b"abc")
            self.assertEqual(vfio.path_stat(str(f)), {"size": 3, "mtime_ns": f.stat().st_mtime_ns})
            self.assertIsNone(vfio.path_stat(None))
            self.assertIsNone(vfio.path_stat(td + "/missing"))

    def test_rust_module_is_staged_hashed_and_required(self) -> None:
        import hashlib
        with tempfile.TemporaryDirectory() as td:
            src, dst = Path(td) / "ko", Path(td) / "dst"
            src.mkdir()
            with self.assertRaisesRegex(ValueError, "nvidia_rs.ko"):
                vfio.stage_rust_module(dst, src)
            (src / "nvidia_rs.ko").write_bytes(b"KO")
            with self.assertRaisesRegex(ValueError, vfio.RUST_HELPER_KO):
                vfio.stage_rust_module(dst, src)
            (src / vfio.RUST_HELPER_KO).write_bytes(b"HELPER")
            rec = vfio.stage_rust_module(dst, src)
            self.assertEqual(rec["sha256"], hashlib.sha256(b"KO").hexdigest())
            self.assertEqual(rec["helper_sha256"], hashlib.sha256(b"HELPER").hexdigest())
            self.assertEqual((dst / vfio.RUST_HELPER_KO).read_bytes(), b"HELPER")
            self.assertEqual((dst / "nvidia_rs.ko").read_bytes(), b"KO")
            (src / "nvidia_rs.ko").unlink()
            (src / "nvidia_rs.ko").symlink_to("/etc/passwd")
            with self.assertRaisesRegex(ValueError, "without following links"):
                vfio.stage_rust_module(dst, src)
        init = render_init(self, "rust")
        self.assertRegex(init, r"(?m)^if insmod /kmods/nvidia_rs_dma_retention\.ko && insmod /kmods/nvidia_rs\.ko pci_target=")
        self.assertNotIn("insmod /repo/kernel-open", init)

    def _run_init_block(self, command: str, fails: str = "") -> list[str]:
        """What the `if <command> ...` block of the rust init runs when `command` fails for the module `fails`."""
        block = re.search(rf"(?ms)^if {command} .*?^fi$", render_init(self, "rust"))
        self.assertIsNotNone(block)
        stubs = (f'{command}() {{ echo "{command} $(basename "$1" .ko)"; [ "$(basename "$1" .ko)" != "{fails}" ]; }}\n'
                 'mark() { echo "$1"; }\ndmesg() { :; }\npoweroff() { echo poweroff; }\nGPU_BDFS=gpu\n')
        # poweroff returns here: only a block that ends the script itself keeps "workload" from running.
        r = subprocess.run(["sh", "-c", f"{stubs}{block[0]}\necho workload"], capture_output=True, text=True,
                           timeout=30, check=False)
        self.assertEqual(r.stderr, "")
        return r.stdout.splitlines()

    def test_a_failed_module_load_ends_the_guest_before_the_workload(self) -> None:
        core, helper = "nvidia_rs", Path(vfio.RUST_HELPER_KO).stem
        both = [f"insmod {helper}", f"insmod {core}"]
        self.assertEqual(self._run_init_block("insmod"), [*both, "NV_RS_VFIO_INSMOD_OK gpu", "workload"])
        for fails, tried in ((helper, both[:1]), (core, both)):
            with self.subTest(fails=fails):
                self.assertEqual(self._run_init_block("insmod", fails), [*tried, "NV_RS_VFIO_INSMOD_FAIL gpu", "poweroff"])

    def test_unload_is_ok_only_when_the_core_and_then_the_helper_are_gone(self) -> None:
        core, helper = "nvidia_rs", Path(vfio.RUST_HELPER_KO).stem
        both = [f"rmmod {core}", f"rmmod {helper}"]
        self.assertEqual(self._run_init_block("rmmod"), [*both, "NV_RS_VFIO_RMMOD_OK", "workload"])
        for fails, tried in ((core, both[:1]), (helper, both)):
            with self.subTest(fails=fails):
                self.assertEqual(self._run_init_block("rmmod", fails), [*tried, "NV_RS_VFIO_RMMOD_FAIL", "workload"])

    def test_relative_out_dir_is_resolved_against_the_callers_directory(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            old = os.getcwd()
            os.chdir(td)
            (Path(td) / "rel").mkdir()
            try:
                d = vfio.make_out_dir("rel/run", "t")
            finally:
                os.chdir(old)
            self.assertTrue(d.is_absolute())
            self.assertEqual(d, Path(td).resolve() / "rel/run")

    def test_binding_after_is_reread_when_a_later_step_fails(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td)
            bdf = "0000:01:00.0"
            dev = sysfs / "bus/pci/devices" / bdf
            dev.mkdir(parents=True)
            drv = sysfs / "bus/pci/drivers/nouveau"
            drv.mkdir(parents=True)
            (dev / "driver").symlink_to(drv)

            def fake_sh(cmd, **_k):
                if "unbind" in cmd:
                    (dev / "driver").unlink()
                    return subprocess.CompletedProcess(cmd, 0, "", "")
                raise subprocess.CalledProcessError(1, cmd)  # the driver_override write fails after the unbind

            (sysfs / "bus/pci/drivers/vfio-pci").mkdir()
            (sysfs / "bus/pci/drivers/vfio-pci/bind").write_text("")
            rec: list = []
            with mock.patch.object(vfio, "sh", fake_sh), mock.patch.object(
                    vfio, "validate_vfio_targets", lambda *a, **k: [[bdf]]):
                with self.assertRaises(subprocess.CalledProcessError):
                    vfio.ensure_all_vfio_bound([bdf], sys_root=sysfs, record=rec)
            self.assertEqual(rec, [{"bdf": bdf, "before": "nouveau", "after": None}])

    def _sysfs_with_driver(self, td: str, bdf: str, driver: str) -> tuple[Path, Path]:
        """A fake /sys: one PCI function bound to `driver`, vfio-pci loaded with a bind entry."""
        sysfs = Path(td)
        dev = sysfs / "bus/pci/devices" / bdf
        dev.mkdir(parents=True)
        drv = sysfs / "bus/pci/drivers" / driver
        drv.mkdir(parents=True)
        (dev / "driver").symlink_to(drv)
        (sysfs / "bus/pci/drivers/vfio-pci").mkdir()
        (sysfs / "bus/pci/drivers/vfio-pci/bind").write_text("")
        return sysfs, dev

    def _unbind_recording_sh(self, dev: Path, calls: list):
        """One `vfio.sh` stand-in shared by the three unbind-recheck tests: it
        records every command and emulates the kernel dropping the `driver` link
        when an unbind lands, so each test can assert the unbind never happened.
        Carries no per-test behaviour - the tests differ only in what their
        `check_no_active_gpu_clients` stub does."""
        def fake_sh(cmd, **_k):
            calls.append(cmd)
            if cmd.endswith("/unbind"):
                (dev / "driver").unlink()
            return subprocess.CompletedProcess(cmd, 0, "", "")
        return fake_sh

    def test_a_client_appearing_after_validation_blocks_the_unbind(self) -> None:
        # #1691: validate_vfio_targets scans stock clients once, before the loop. A client that
        # opens the target GPU nodes after that (and after `modprobe vfio-pci`) must still be
        # caught, because nv_pci_remove() then hangs the host on an unbind already written.
        with tempfile.TemporaryDirectory() as td:
            bdf = "0000:01:00.0"
            sysfs, dev = self._sysfs_with_driver(td, bdf, "nvidia")
            calls: list = []

            fake_sh = self._unbind_recording_sh(dev, calls)

            # validation is stubbed out, so the only possible scan is the unbind-time recheck
            scan = mock.MagicMock(side_effect=RuntimeError("refusing to unbind: processes hold GPU nodes"))
            with mock.patch.object(vfio, "sh", fake_sh), mock.patch.object(
                    vfio, "validate_vfio_targets", lambda *a, **k: [[bdf]]), mock.patch.object(
                    vfio, "check_no_active_gpu_clients", scan):
                with self.assertRaisesRegex(RuntimeError, "hold GPU nodes"):
                    vfio.ensure_all_vfio_bound([bdf], sys_root=sysfs)
            self.assertEqual(scan.call_args_list, [mock.call(bdf, sys_root=sysfs)])
            self.assertFalse([c for c in calls if c.endswith("/unbind")], calls)
            self.assertEqual(vfio.bound_driver(bdf, sys_root=sysfs), "nvidia")

    def test_the_unbind_recheck_follows_the_force_flag_and_the_driver_name(self) -> None:
        for driver, force, scans in (("nvidia", False, 1), ("nvidia", True, 0), ("nouveau", False, 0)):
            with self.subTest(driver=driver, force_unbind=force), tempfile.TemporaryDirectory() as td:
                bdf = "0000:01:00.0"
                sysfs, dev = self._sysfs_with_driver(td, bdf, driver)
                calls: list = []

                def fake_sh(cmd, **_k):
                    calls.append(cmd)
                    if cmd.endswith("/vfio-pci/bind"):
                        (dev / "driver").unlink(missing_ok=True)
                        (dev / "driver").symlink_to(sysfs / "bus/pci/drivers/vfio-pci")
                    return subprocess.CompletedProcess(cmd, 0, "", "")

                scan = mock.MagicMock()
                with mock.patch.object(vfio, "sh", fake_sh), mock.patch.object(
                        vfio, "validate_vfio_targets", lambda *a, **k: [[bdf]]), mock.patch.object(
                        vfio, "check_no_active_gpu_clients", scan):
                    vfio.ensure_all_vfio_bound([bdf], sys_root=sysfs, force_unbind=force)
                self.assertEqual(scan.call_count, scans)
                self.assertEqual(vfio.bound_driver(bdf, sys_root=sysfs), "vfio-pci")
                self.assertTrue(any(c.endswith("/vfio-pci/bind") for c in calls), calls)

    def test_a_cancel_during_the_recheck_still_blocks_the_unbind(self) -> None:
        # The recheck is not instantaneous: a SIGINT that arrives while it runs must be seen before
        # the first device write, not only at the next device (the finish-current-device rule).
        with tempfile.TemporaryDirectory() as td:
            bdf = "0000:01:00.0"
            sysfs, dev = self._sysfs_with_driver(td, bdf, "nvidia")
            calls: list = []
            flag = vfio.SignalFlag()

            fake_sh = self._unbind_recording_sh(dev, calls)

            def scan(_bdf, **_k):  # the operator cancels while the scan is walking /proc
                flag.signum = signal.SIGINT

            with mock.patch.object(vfio, "sh", fake_sh), mock.patch.object(
                    vfio, "validate_vfio_targets", lambda *a, **k: [[bdf]]), mock.patch.object(
                    vfio, "check_no_active_gpu_clients", scan):
                with self.assertRaises(vfio.Interrupted):
                    vfio.ensure_all_vfio_bound([bdf], sys_root=sysfs, flag=flag)
            self.assertFalse([c for c in calls if c.endswith("/unbind")], calls)
            self.assertEqual(vfio.bound_driver(bdf, sys_root=sysfs), "nvidia")

    def test_an_oops_during_the_recheck_still_blocks_the_unbind(self) -> None:
        # Same window for the host taint: an oops that lands during the scan must stop GPU work before
        # the unbind, because the check above the scan already ran against a healthy host.
        with tempfile.TemporaryDirectory() as td:
            bdf = "0000:01:00.0"
            sysfs, dev = self._sysfs_with_driver(td, bdf, "nvidia")
            taint = Path(td) / "taint"
            taint.write_text("0\n")
            calls: list = []

            fake_sh = self._unbind_recording_sh(dev, calls)

            def scan(_bdf, **_k):  # another host operation oopses during the scan
                taint.write_text("128\n")

            with mock.patch.object(vfio, "sh", fake_sh), mock.patch.object(
                    vfio, "validate_vfio_targets", lambda *a, **k: [[bdf]]), mock.patch.object(
                    vfio, "check_no_active_gpu_clients", scan):
                with self.assertRaisesRegex(RuntimeError, "oops taint"):
                    vfio.ensure_all_vfio_bound([bdf], sys_root=sysfs, taint_file=taint)
            self.assertFalse([c for c in calls if c.endswith("/unbind")], calls)
            self.assertEqual(vfio.bound_driver(bdf, sys_root=sysfs), "nvidia")

    def test_a_failing_modprobe_leaves_every_card_on_its_host_driver(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td)
            bdf = "0000:01:00.0"
            dev = sysfs / "bus/pci/devices" / bdf
            dev.mkdir(parents=True)
            drv = sysfs / "bus/pci/drivers/nouveau"
            drv.mkdir(parents=True)
            (dev / "driver").symlink_to(drv)
            calls: list = []

            def fake_sh(cmd, **_k):
                calls.append(cmd)
                raise subprocess.CalledProcessError(1, cmd)
            rec: list = []
            with mock.patch.object(vfio, "sh", fake_sh), mock.patch.object(vfio, "validate_vfio_targets", lambda *a, **k: [[bdf]]):
                with self.assertRaises(subprocess.CalledProcessError):
                    vfio.ensure_all_vfio_bound([bdf], sys_root=sysfs, record=rec)
            self.assertEqual((calls, rec), (["modprobe vfio-pci"], []))  # nothing was unbound or recorded as switched
            self.assertEqual(os.readlink(dev / "driver"), str(drv))

    def test_a_modprobe_that_registers_nothing_stops_before_every_unbind(self) -> None:
        for later in (False, True):  # no bind entry before the first device / the driver vanishes before the second
            with tempfile.TemporaryDirectory() as td:
                sysfs = Path(td) / "sys"
                sysfs.mkdir()
                RunDirectoryDesignTests._two_gpus(self, sysfs)
                bind = sysfs / "bus/pci/drivers/vfio-pci/bind"
                if not later:
                    bind.unlink()
                calls: list = []

                def fake_sh(cmd, *a, calls=calls, sysfs=sysfs, bind=bind, **k):
                    calls.append(cmd)
                    if "vfio-pci/bind" in cmd:  # the first device is switched, then the module goes away
                        dev = cmd.split()[1]
                        (sysfs / "bus/pci/devices" / dev / "driver").unlink(missing_ok=True)
                        (sysfs / "bus/pci/devices" / dev / "driver").symlink_to(sysfs / "bus/pci/drivers/vfio-pci")
                        bind.unlink()
                    elif cmd.endswith("/unbind"):
                        (sysfs / "bus/pci/devices" / cmd.split()[1] / "driver").unlink()
                rec: list = []
                with mock.patch.object(vfio, "sh", fake_sh):
                    with self.assertRaisesRegex(RuntimeError, "no bind entry"):
                        vfio.ensure_all_vfio_bound(["0000:26:00.0", "0000:27:00.0"], sys_root=sysfs, record=rec)
                unbound = [c for c in calls if c.endswith("/unbind")]
                self.assertEqual(len(unbound), 1 if later else 0, calls)
                self.assertEqual(vfio.bound_driver("0000:27:00.0", sys_root=sysfs), "nouveau")
                self.assertEqual(rec[-1]["after"], "nouveau")

    def test_an_oops_before_the_first_module_load_stops_before_the_modprobe(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td) / "sys"
            sysfs.mkdir()
            RunDirectoryDesignTests._two_gpus(self, sysfs)
            (sysfs / "bus/pci/drivers/vfio-pci/bind").unlink()
            (sysfs / "bus/pci/drivers/vfio-pci").rmdir()  # the module is not loaded: the early modprobe would run
            taint = Path(td) / "tainted"
            taint.write_text("128\n")
            with mock.patch.object(vfio, "sh") as m:
                with self.assertRaisesRegex(RuntimeError, "oops taint.*loading vfio-pci"):
                    vfio.ensure_all_vfio_bound(["0000:26:00.0"], sys_root=sysfs, taint_file=taint)
                m.assert_not_called()

    def test_a_modprobe_that_oopses_stops_before_the_unbind(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td) / "sys"
            sysfs.mkdir()
            RunDirectoryDesignTests._two_gpus(self, sysfs)
            (sysfs / "bus/pci/drivers/vfio-pci/bind").unlink()  # the directory exists, the module is not usable yet
            taint = Path(td) / "tainted"
            taint.write_text("0\n")
            calls: list = []

            def fake_sh(cmd, *a, **k):
                calls.append(cmd)
                taint.write_text("128\n")
            with mock.patch.object(vfio, "sh", fake_sh):
                with self.assertRaisesRegex(RuntimeError, "oops taint.*unbinding 0000:26:00.0"):
                    vfio.ensure_all_vfio_bound(["0000:26:00.0"], sys_root=sysfs, taint_file=taint)
            self.assertEqual(calls, ["modprobe vfio-pci"])

    def test_a_failed_driver_lookup_does_not_replace_a_stuck_host_step(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td) / "sys"
            sysfs.mkdir()
            RunDirectoryDesignTests._two_gpus(self, sysfs)
            real = vfio.bound_driver
            stuck = [False]

            def lookup(bdf, sys_root=Path("/sys")):
                if stuck[0]:  # the lookup in `finally`, after the step got stuck
                    raise OSError(5, "EIO")
                return real(bdf, sys_root=sys_root)

            def fake_sh(cmd, *a, **k):
                stuck[0] = True
                raise vfio.HostStepStuck(1, cmd, [])
            rec: list = []
            with mock.patch.object(vfio, "sh", fake_sh), mock.patch.object(vfio, "bound_driver", lookup), \
                    mock.patch.object(vfio, "holds_fds", lambda *a: False):
                with self.assertRaises(vfio.HostStepStuck):
                    vfio.ensure_all_vfio_bound(["0000:26:00.0"], sys_root=sysfs, record=rec)
            self.assertEqual(rec[0]["after"], "unknown")

    def test_an_unbind_that_oopses_stops_before_the_driver_override_write(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td) / "sys"
            sysfs.mkdir()
            RunDirectoryDesignTests._two_gpus(self, sysfs)
            (sysfs / "bus/pci/drivers/vfio-pci").mkdir(parents=True, exist_ok=True)
            (sysfs / "bus/pci/drivers/vfio-pci/bind").write_text("")
            taint = Path(td) / "tainted"
            taint.write_text("0\n")
            calls: list = []

            def fake_sh(cmd, *a, **k):
                calls.append(cmd)
                if "unbind" in cmd:
                    taint.write_text("128\n")
            with mock.patch.object(vfio, "sh", fake_sh):
                with self.assertRaisesRegex(RuntimeError, "oops taint.*driver_override"):
                    vfio.ensure_all_vfio_bound(["0000:26:00.0"], sys_root=sysfs, taint_file=taint)
            self.assertEqual(len(calls), 1, calls)  # the unbind only

    def test_timeout_after_serial_eof_still_gives_qemu_the_term_grace(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            marker, ready = Path(td) / "clean-exit", Path(td) / "ready"
            code = ("import os,signal,sys,time\n"
                    "os.close(1); os.close(2)\n"
                    "def h(*a):\n    time.sleep(1.0); open(sys.argv[1],'w').write('x'); os._exit(0)\n"
                    "signal.signal(signal.SIGTERM,h)\n"
                    "open(sys.argv[2],'w').write('r')\n"
                    "time.sleep(60)\n")
            _, _, timed_out = vfio.run_qemu_streaming([sys.executable, "-c", code, str(marker), str(ready)], Path(td) / "l.log", 1.0,
                                                       on_start=lambda _pid: wait_for_marker(ready))
            self.assertTrue(timed_out)
            self.assertTrue(marker.exists())  # TERM was given its grace, not an immediate KILL

    def test_signal_is_seen_after_serial_eof_while_qemu_lives(self) -> None:
        flag = vfio.SignalFlag()
        code = "import os,time; os.close(1); os.close(2); time.sleep(30)"
        pids: list = []
        def on_start(pid):
            pids.append(pid)
            # arrives a moment later, while QEMU lives on with its serial already closed
            threading.Timer(1.0, lambda: setattr(flag, "signum", signal.SIGTERM)).start()
        with tempfile.TemporaryDirectory() as td:
            t0 = time.monotonic()
            try:
                with self.assertRaises(vfio.Interrupted):
                    vfio.run_qemu_streaming([sys.executable, "-c", code], Path(td) / "l.log", 60.0,
                                            flag=flag, on_start=on_start)
            finally:
                for p in pids:
                    try:
                        os.kill(p, signal.SIGKILL)
                    except OSError:
                        pass
            self.assertLess(time.monotonic() - t0, 20)

    def test_fuser_stuck_step_is_reported_not_waited_for(self) -> None:
        with mock.patch.object(vfio, "target_gpu_dev_nodes", lambda *a, **k: ["/dev/nvidia0"]), \
                mock.patch.object(vfio, "sh", side_effect=vfio.HostStepStuck(1, "fuser", [])):
            with self.assertRaises(vfio.HostStepStuck):
                vfio.check_no_active_gpu_clients("0000:01:00.0")

    def test_stock_version_and_hash_describe_the_staged_copy_not_the_host_file(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            src = root / "src"
            src.mkdir()
            (src / "nvidia.ko").write_bytes(b"NV-ORIGINAL")
            seen = []
            def version(ko):  # the version is read from the staged file, so a later host swap cannot change what was described
                seen.append(Path(ko))
                (src / "nvidia.ko").write_bytes(b"NV-REPLACED")  # the host file changes after staging
                return "580.178.04"
            with mock.patch.object(vfio, "module_version", version):
                rec = vfio.stage_stock_modules(src, "k", root / "dst")
            self.assertEqual(seen, [root / "dst" / "nvidia.ko"])
            self.assertEqual((root / "dst" / "nvidia.ko").read_bytes(), b"NV-ORIGINAL")
            import hashlib
            self.assertEqual(rec["modules"]["nvidia.ko"], hashlib.sha256(b"NV-ORIGINAL").hexdigest())

    def test_the_guest_loads_only_staged_stock_modules(self) -> None:
        init = render_init(self, "stock")
        self.assertRegex(init, r'(?m)^STOCK_DIR="/kmods/stock"$')
        self.assertNotIn("updates/dkms", init)
        self.assertNotIn("/repo/target/stock-580-kmods", init)

    def test_a_host_step_stuck_before_the_hardware_phase_is_published_with_its_pids_and_keeps_the_workspace(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            rep = Path(td) / "report.json"
            ws = vfio.Workspace(Path(td) / "work")
            with mock.patch.dict(vfio._PREPARE, {"report": rep, "ident": {"run_id": "i", "phase": "prepare"}, "workspace": ws}):
                vfio._finish_prepare("refused", "x", [vfio.live_child("host_step", 7, False)])
            r = json.loads(rep.read_text())
            self.assertEqual((r["state"], r["phase"], r["live_children"][0]["pid"]), ("errored", "prepare", 7))
            self.assertTrue(ws.keep)

    def test_a_refusal_carries_its_message_not_the_exit_code(self) -> None:
        ap = vfio._Parser()
        with mock.patch("sys.stderr"), self.assertRaises(SystemExit) as cm:
            ap.error("--bdf 0000:09:00.0: no such PCI device")
        self.assertEqual(cm.exception.code, 2)
        self.assertEqual(vfio._REFUSAL, "--bdf 0000:09:00.0: no such PCI device")


class LastRoundMainTests(unittest.TestCase):
    """Final-round fixes that need a whole _main run (reuses the MainEndToEndTests fixture)."""
    BDFS = MainEndToEndTests.BDFS
    STUB_HEAD = MainEndToEndTests.STUB_HEAD
    STUB_OK = MainEndToEndTests.STUB_OK
    _run = MainEndToEndTests._run

    def test_the_default_suite_requires_uvm_only_a_custom_command_may_go_without(self) -> None:
        for argv, want in ((("--driver", "stock", "--cmd", vfio.DEFAULT_GUEST_CMD), True),
                           (("--driver", "stock", "--cmd", "true"), False)):
            self._run(stock_module=True, extra_argv=argv)
            self.assertIs(self.calls["initramfs"]["require_uvm"], want, argv)

    def test_stock_uvm_loaded_requires_guest_marker_and_staged_module(self) -> None:
        init = render_init(self, "stock")
        self.assertIn('insmod "$STOCK_DIR/nvidia-uvm.ko" && mark "NV_RS_VFIO_UVM_LOADED"', init)
        self.assertIn('mark "NV_RS_VFIO_UVM_ABSENT"', init)

        with_marker = self.STUB_HEAD + "print('NV_RS_VFIO_UVM_LOADED'); print('NV_RS_VFIO_RUN_END rc=0'); print('NV_RS_VFIO_RMMOD_OK')"
        rc, rep, *_ = self._run(extra_argv=("--driver", "stock"), stub=with_marker, stock_uvm_staged=True)
        self.assertEqual(rc, 0)
        self.assertIs(rep["stock"]["uvm_staged"], True)
        self.assertIs(rep["stock"]["uvm_loaded"], True)

        # Staged on host, but guest never emitted NV_RS_VFIO_UVM_LOADED -> uvm_loaded must be False
        rc, rep, *_ = self._run(extra_argv=("--driver", "stock"), stub=self.STUB_OK, stock_uvm_staged=True)
        self.assertEqual(rc, 0)
        self.assertIs(rep["stock"]["uvm_staged"], True)
        self.assertIs(rep["stock"]["uvm_loaded"], False)

        # A printk-timestamped marker counts; an embedded one or one printed by the workload does not
        self.assertTrue(vfio.guest_loaded_uvm("[    3.210000] NV_RS_VFIO_UVM_LOADED\r\n[    3.3] NV_RS_VFIO_RUN_START"))
        # The start token inside a mkdir diagnostic is not the start line
        self.assertTrue(vfio.guest_loaded_uvm("mkdir: /proc/NV_RS_VFIO_RUN_START: No such file\nNV_RS_VFIO_UVM_LOADED"))
        for log in ("NV_RS_VFIO_UVM_LOADED_FAILED", "echo NV_RS_VFIO_UVM_LOADED",
                    "NV_RS_VFIO_RUN_START\nNV_RS_VFIO_UVM_LOADED"):
            self.assertFalse(vfio.guest_loaded_uvm(log), log)

        # Not staged on host -> uvm_loaded stays False even if a workload prints the marker string
        rc, rep, *_ = self._run(extra_argv=("--driver", "stock"), stub=with_marker, stock_uvm_staged=False)
        self.assertEqual(rc, 0)
        self.assertIs(rep["stock"]["uvm_staged"], False)
        self.assertIs(rep["stock"]["uvm_loaded"], False)

    def test_the_home_mount_is_resolved_once_and_that_path_is_exported(self) -> None:
        base = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, base, True)
        (base / "real").mkdir()
        (base / "lnk").symlink_to(base / "real")
        self._run(extra_argv=("--home-mount", str(base / "lnk")))
        _, kw = self.calls["qemu_build"]
        self.assertIn(f"local,path={(base / 'real').resolve()},mount_tag=hosthome,security_model=none,readonly=on", kw["extra_args"])

    def test_an_untrusted_home_mount_is_refused_before_anything_is_created(self) -> None:
        base = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, base, True)
        (base / "h").mkdir()
        os.chmod(base / "h", 0o777)  # anyone can swap what the guest reads
        rc, report, _, qemu_ran, steps = self._run(extra_argv=("--home-mount", str(base / "h")))
        self.assertEqual((rc, qemu_ran, steps), (2, False, []))
        self.assertIsNone(report)

    def test_the_rom_is_copied_into_the_run_directory_and_the_copy_is_what_is_hashed(self) -> None:
        rom = Path(tempfile.mkdtemp()) / "r.rom"
        self.addCleanup(shutil.rmtree, rom.parent, True)
        rom.write_bytes(b"ROM")
        real = vfio.stage_rom

        def swap_after(src, dst):
            digest = real(src, dst)
            rom.write_bytes(b"CHANGED")  # the operator's file changes after staging
            return digest
        with mock.patch.object(vfio, "stage_rom", swap_after):
            _, report, _, _, _ = self._run(extra_argv=("--romfile", str(rom)))
        self.assertEqual(report["config"]["romfile_sha256"], hashlib.sha256(b"ROM").hexdigest())
        self.assertNotIn(str(rom), json.dumps(report["config"]))


class LastRoundHelperTests(unittest.TestCase):
    def test_a_directory_that_cannot_be_listed_makes_the_digest_unknown(self) -> None:
        import errno
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            (root / "inp/sub").mkdir(parents=True)
            (root / "inp/sub/f").write_text("x")
            (root / "ext/deep").mkdir(parents=True)
            (root / "ext/deep/g").write_text("y")
            (root / "inp/lnk").symlink_to(root / "ext")  # a symlinked directory goes through the same walk
            real = os.scandir

            def flaky(path="."):
                if str(path).endswith(("sub", "deep")):
                    raise OSError(errno.EIO, "Input/output error", str(path))
                return real(path)
            self.assertIsInstance(vfio.dir_digest("inp", root), str)
            with mock.patch.object(os, "scandir", flaky):
                self.assertIsNone(vfio.dir_digest("inp", root))
            import shutil as _sh
            _sh.rmtree(root / "inp/sub")
            with mock.patch.object(os, "scandir", flaky):
                self.assertIsNone(vfio.dir_digest("inp", root))  # only the symlinked directory fails

    def test_a_directory_replaced_while_it_is_being_checked_is_refused(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            (p / "d").mkdir()
            fd = vfio.open_trusted_dir(p / "d")
            self.addCleanup(os.close, fd)
            self.assertIsInstance(fd, int)
            real, target = os.lstat, str((p / "d").resolve())

            def other(path, *a, **k):
                st = real(path, *a, **k)
                if str(path) == target:
                    st = os.stat_result((st.st_mode, st.st_ino + 1, st.st_dev, st.st_nlink, st.st_uid, st.st_gid,
                                         st.st_size, int(st.st_atime), int(st.st_mtime), int(st.st_ctime)))
                return st
            with mock.patch.object(vfio.os, "lstat", other), self.assertRaisesRegex(ValueError, "replaced"):
                vfio.open_trusted_dir(p / "d")

    def test_group_members_reads_a_process_name_holding_any_byte(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            (root / "7").mkdir()
            (root / "7/stat").write_bytes(b"7 (na\xffme) S 1 77 77 0")
            (root / "8").mkdir()
            (root / "8/stat").write_bytes(b"8 (a) b) S 1 77 77 0")  # a ')' inside the name
            self.assertEqual(sorted(vfio.group_members(77, str(root))), [7, 8])

    def _archive_cmd(self, out: Path) -> str:
        cmds = []
        with mock.patch.object(vfio, "sh", lambda c, *a, **k: cmds.append(c)), mock.patch.object(vfio, "stage_busybox"), \
                mock.patch.object(vfio.shutil, "copy2"), mock.patch.object(vfio.shutil, "copyfile"), \
                mock.patch.object(vfio.shutil, "which", lambda n: "/usr/bin/" + n), \
                mock.patch.object(vfio, "resolve_host_kmod_kind", lambda *a, **k: ("builtin", None)):
            vfio.build_initramfs("true", "", "rust", out, out / "i.gz", out / "vmlinuz", rust_ko=out / "k.ko")
        return next(c for c in cmds if "cpio" in c)

    def test_a_failing_archive_step_leaves_no_archive_and_a_nonzero_status(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            out = Path(td)
            cmd = self._archive_cmd(out)
            bindir = out / "bin"
            bindir.mkdir()
            for tool, body in (("cpio", "exit 3"), ("find", "exit 4")):
                (bindir / tool).write_text("#!/bin/sh\n" + body + "\n")
                (bindir / tool).chmod(0o755)
                r = subprocess.run(["sh", "-c", cmd], env={"PATH": f"{bindir}:{os.environ['PATH']}"}, capture_output=True)
                self.assertNotEqual(r.returncode, 0, tool)
                self.assertFalse((out / "i.gz").exists(), tool)
                self.assertEqual(sorted(x.name for x in out.glob("i.gz.*")), [], tool)  # scratch files removed
                (bindir / tool).unlink()
            (bindir / "cpio").write_text("#!/bin/sh\ncat\n")  # stands in for a working cpio
            (bindir / "cpio").chmod(0o755)
            r = subprocess.run(["sh", "-c", cmd], env={"PATH": f"{bindir}:{os.environ['PATH']}"}, capture_output=True)
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertTrue((out / "i.gz").stat().st_size > 0)

    def test_a_missing_find_or_gzip_is_refused_by_name(self) -> None:
        for missing in ("find", "gzip"):
            with tempfile.TemporaryDirectory() as td:
                out = Path(td)
                with mock.patch.object(vfio, "sh") as sh_, mock.patch.object(vfio, "stage_busybox"), \
                        mock.patch.object(vfio.shutil, "copy2"), mock.patch.object(vfio.shutil, "copyfile"), \
                        mock.patch.object(vfio.shutil, "which", lambda n, m=missing: None if n == m else "/usr/bin/" + n), \
                        mock.patch.object(vfio, "resolve_host_kmod_kind", lambda *a, **k: ("builtin", None)):
                    with self.assertRaisesRegex(FileNotFoundError, missing):
                        vfio.build_initramfs("true", "", "rust", out, out / "i.gz", out / "vmlinuz", rust_ko=out / "k.ko")
                sh_.assert_not_called()

    # Prints nothing until TERM arrives, then ignores it and floods: everything in the log beyond the first line is
    # output printed while stopping.
    STOP_STUB = ("import os,signal,sys,time\n"
                 "hit = []\n"
                 "signal.signal(signal.SIGTERM, lambda *a: (hit.append(1), open(sys.argv[1], 'w').write('t')))\n"
                 "open(sys.argv[2], 'w').write(str(os.getpid()))\n"
                 "print('READY', flush=True)\n"
                 "while True:\n"
                 "    if hit:\n        sys.stdout.write('FLOOD ' * 600 + '\\n'); sys.stdout.flush()\n"
                 "    else:\n        time.sleep(0.01)\n")

    def _stop_run(self, p: Path):
        term, pidf = p / "term", p / "pid"
        bad: list = []
        real_fsync = os.fsync

        def watching_fsync(fd):
            if term.exists() and pidf.exists():
                try:
                    os.kill(int(pidf.read_text()), 0)
                    bad.append("log fsync while QEMU still lives after TERM")
                except OSError:
                    pass
            return real_fsync(fd)
        t0 = time.monotonic()
        with mock.patch.object(vfio, "QEMU_TERM_WAIT_S", 0.5), mock.patch.object(vfio.os, "fsync", watching_fsync):
            res = vfio.run_qemu_streaming([sys.executable, "-c", self.STOP_STUB, str(term), str(pidf)], p / "l.log", 1.0,
                                          on_start=lambda _pid: wait_for_marker(pidf))
        return res, bad, time.monotonic() - t0

    def test_stopping_qemu_writes_no_log_until_it_is_reaped_and_keeps_the_late_output(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            (_, _, timed_out), bad, took = self._stop_run(p)
            self.assertTrue(timed_out)
            self.assertEqual(bad, [])
            self.assertLess(took, 10)
            self.assertIn(b"FLOOD", (p / "l.log").read_bytes())  # the late output was written, afterwards

    def test_the_stop_buffer_is_bounded(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            with mock.patch.object(vfio, "STOP_LOG_BUFFER_MAX", 1 << 16):
                self._stop_run(p)
            size = len((p / "l.log").read_bytes())
            self.assertGreater(size, 1 << 15)
            self.assertLessEqual(size, (1 << 16) + 64)  # READY line plus at most the bound

    def test_stock_module_files_must_be_owned_by_a_trusted_user_and_not_writable(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            src = p / "src"
            src.mkdir()
            (src / "nvidia.ko").write_bytes(b"x")
            (src / "nvidia-uvm.ko").write_bytes(b"y")
            os.chmod(src / "nvidia.ko", 0o666)  # anyone could have rewritten it
            with self.assertRaisesRegex(ValueError, "not be group/other-writable"):
                vfio.stage_stock_modules(src, "k", p / "dst")
            os.chmod(src / "nvidia.ko", 0o644)
            real = os.fstat

            def foreign(fd):
                st = real(fd)
                return os.stat_result((st.st_mode, st.st_ino, st.st_dev, st.st_nlink, 4243, st.st_gid, st.st_size,
                                       int(st.st_atime), int(st.st_mtime), int(st.st_ctime)))
            with mock.patch.object(vfio.os, "fstat", foreign), mock.patch.object(vfio.os, "geteuid", return_value=4242), \
                    mock.patch.dict(os.environ, {"SUDO_UID": ""}), \
                    mock.patch.object(vfio, "open_trusted_dir", lambda d: os.open(d, os.O_RDONLY | os.O_DIRECTORY)):
                with self.assertRaisesRegex(ValueError, "owned by uid 4243"):
                    vfio.stage_stock_modules(src, "k", p / "dst2")
            self.assertEqual(vfio.stage_stock_modules(src, "k", p / "dst3")["modules"].keys(), {"nvidia.ko", "nvidia-uvm.ko"})

    def test_an_io_error_looking_up_stock_modules_names_the_directory_and_does_not_fall_back(self) -> None:
        import errno
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            src = p / "src"
            src.mkdir()
            (src / "nvidia.ko").write_bytes(b"x")
            (src / "nvidia-uvm.ko").write_bytes(b"y")

            def eio(*a, **k):
                raise OSError(errno.EIO, "Input/output error")
            with mock.patch.object(vfio, "_present", eio), self.assertRaises(ValueError) as cm:
                vfio.stage_stock_modules(src, "k", p / "dst")
            self.assertIn(str(src), str(cm.exception))
            self.assertIn("Input/output error", str(cm.exception))
            self.assertFalse((p / "dst").exists())

    def test_the_run_directory_is_created_through_the_parent_that_was_checked(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            (p / "a").mkdir()
            real_mkdir = os.mkdir

            def swap_then_mkdir(path, mode=0o777, *, dir_fd=None):
                (p / "a").rename(p / "a_old")  # the parent is replaced after it was opened and checked
                real_mkdir(p / "a")
                return real_mkdir(path, mode, dir_fd=dir_fd)
            with mock.patch.object(vfio, "ROOT", p / "repo"), mock.patch.object(vfio.os, "mkdir", swap_then_mkdir):
                d = vfio.make_out_dir(str(p / "a/run"), "t")
            self.assertTrue((p / "a_old/run").is_dir())          # created in the directory that was checked
            self.assertFalse((p / "a/run").exists())             # not in whatever now carries the name
            self.assertEqual(os.fstat(vfio._RETAINED_DIRS[d]).st_ino, (p / "a_old/run").stat().st_ino)  # reports go there

    def test_a_parent_replaced_between_the_open_and_the_check_is_refused(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            (p / "a").mkdir()
            real = os.fstat

            def other_inode(fd):
                st = real(fd)
                return os.stat_result((st.st_mode, st.st_ino + 1, st.st_dev, st.st_nlink, st.st_uid, st.st_gid, st.st_size,
                                       int(st.st_atime), int(st.st_mtime), int(st.st_ctime)))
            with mock.patch.object(vfio, "ROOT", p / "repo"), mock.patch.object(vfio.os, "fstat", other_inode), \
                    self.assertRaisesRegex(ValueError, "replaced"):
                vfio.make_out_dir(str(p / "a/run"), "t")
            self.assertFalse((p / "a/run").exists())

    def test_a_colon_in_the_resolved_out_dir_is_refused_only_with_acpi_pr3(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            (p / "a:b").mkdir()
            (p / "lnk").symlink_to(p / "a:b")
            with mock.patch.object(vfio, "ROOT", p / "repo"):
                for arg in (p / "a:b/run", p / "lnk/run"):  # typed or reached through a link
                    with self.assertRaisesRegex(ValueError, "colon"):
                        vfio.make_out_dir(str(arg), "t", acpitable=True)
                    self.assertEqual(list((p / "a:b").iterdir()), [])  # refused before anything is created
                self.assertTrue(vfio.make_out_dir(str(p / "a:b/run"), "t").is_dir())  # no SSDT: a colon is fine

    def test_an_out_dir_that_resolves_into_a_comma_name_is_refused(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            (p / "a,b").mkdir()
            (p / "lnk").symlink_to(p / "a,b")
            with mock.patch.object(vfio, "ROOT", p / "repo"), self.assertRaisesRegex(ValueError, "comma"):
                vfio.make_out_dir(str(p / "lnk/run"), "t")  # the typed path has no comma; QEMU would get the resolved one
            self.assertEqual(list((p / "a,b").iterdir()), [])

    def test_bound_driver_propagates_eio_instead_of_returning_none(self) -> None:
        with mock.patch.object(vfio.os, "lstat", side_effect=OSError(errno.EIO, "i/o error")):
            with self.assertRaises(OSError) as cm:
                vfio.bound_driver("0000:01:00.0")
            self.assertEqual(cm.exception.errno, errno.EIO)


class GuestVmlinuzTests(unittest.TestCase):
    def test_host_kernel_image_candidates_and_lookup_order(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            self.assertEqual(
                vfio.host_kernel_image_candidates("6.1.0-1", root=root),
                (root / "lib/modules/6.1.0-1/vmlinuz", root / "boot/vmlinuz-6.1.0-1"),
            )
            with self.assertRaises(FileNotFoundError):
                vfio.host_kernel_image("6.1.0-1", root=root, exists=Path.exists)
            (root / "boot").mkdir()
            (root / "boot/vmlinuz-6.1.0-1").write_bytes(b"boot")
            self.assertEqual(
                vfio.host_kernel_image("6.1.0-1", root=root, exists=Path.exists),
                root / "boot/vmlinuz-6.1.0-1",
            )
            (root / "lib/modules/6.1.0-1").mkdir(parents=True)
            (root / "lib/modules/6.1.0-1/vmlinuz").write_bytes(b"mod")
            self.assertEqual(
                vfio.host_kernel_image("6.1.0-1", root=root, exists=Path.exists),
                root / "lib/modules/6.1.0-1/vmlinuz",
            )

    def test_overlapping_stagings_each_publish_the_image(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            calls = []

            def fake_sh(cmd: str):
                Path(vfio.shlex.split(cmd)[-1]).write_bytes(b"kernel")
                calls.append(cmd)
                if len(calls) == 1:
                    vfio.guest_vmlinuz("6.0-test")

            with mock.patch.object(vfio, "ROOT", Path(td)), \
                    mock.patch.object(vfio, "host_kernel_image", return_value=Path("/boot/vmlinuz")), \
                    mock.patch.object(vfio, "sh", side_effect=fake_sh):
                staged = vfio.guest_vmlinuz("6.0-test")
            self.assertEqual(len(calls), 2)
            self.assertEqual(staged.read_bytes(), b"kernel")
            self.assertEqual(sorted(p.name for p in staged.parent.iterdir()), [staged.name])

    def test_empty_staged_cache_and_empty_copy_are_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            staged_path = Path(td) / "target/vm/vmlinuz-6.0-empty"
            staged_path.parent.mkdir(parents=True, exist_ok=True)
            staged_path.write_bytes(b"")

            def fake_sh_empty(cmd: str):
                Path(vfio.shlex.split(cmd)[-1]).write_bytes(b"")

            with mock.patch.object(vfio, "ROOT", Path(td)), \
                    mock.patch.object(vfio, "host_kernel_image", return_value=Path("/boot/vmlinuz")), \
                    mock.patch.object(vfio, "sh", side_effect=fake_sh_empty):
                with self.assertRaises(RuntimeError):
                    vfio.guest_vmlinuz("6.0-empty", root=Path(td), exists=lambda _: False)
            self.assertEqual(staged_path.read_bytes(), b"")

            def fake_sh_valid(cmd: str):
                Path(vfio.shlex.split(cmd)[-1]).write_bytes(b"kernel")

            with mock.patch.object(vfio, "ROOT", Path(td)), \
                    mock.patch.object(vfio, "host_kernel_image", return_value=Path("/boot/vmlinuz")), \
                    mock.patch.object(vfio, "sh", side_effect=fake_sh_valid):
                staged = vfio.guest_vmlinuz("6.0-empty")
            self.assertEqual(staged.read_bytes(), b"kernel")

    def test_falls_back_to_boot_when_module_tree_copy_fails(self) -> None:
        for err in (
            subprocess.CalledProcessError(1, "cat", stderr="permission denied"),
            subprocess.TimeoutExpired("cat", 30),
        ):
            with self.subTest(err=type(err).__name__), tempfile.TemporaryDirectory() as td:
                root = Path(td)
                mod_img = root / "lib/modules/6.0-fallback/vmlinuz"
                boot_img = root / "boot/vmlinuz-6.0-fallback"
                mod_img.parent.mkdir(parents=True)
                boot_img.parent.mkdir(parents=True)
                mod_img.write_bytes(b"unreadable")
                boot_img.write_bytes(b"boot-kernel")
                calls = []

                def fake_sh(cmd: str, _err=err):
                    calls.append(cmd)
                    if str(mod_img) in cmd:
                        raise _err
                    Path(vfio.shlex.split(cmd)[-1]).write_bytes(b"boot-kernel")

                with mock.patch.object(vfio, "ROOT", root), \
                        mock.patch.object(vfio, "sh", side_effect=fake_sh):
                    staged = vfio.guest_vmlinuz(
                        "6.0-fallback",
                        root=root,
                        exists=lambda p: p.is_file() and p.stat().st_size > 0,
                    )
                self.assertEqual(len(calls), 2)
                self.assertIn(str(mod_img), calls[0])
                self.assertIn(str(boot_img), calls[1])
                self.assertEqual(staged.read_bytes(), b"boot-kernel")

    def test_same_release_host_kernel_update_refreshes_cached_image(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            mod_img = root / "lib/modules/6.0-refresh/vmlinuz"
            mod_img.parent.mkdir(parents=True)
            mod_img.write_bytes(b"kernel-v1")
            calls = []

            def fake_sh(cmd: str):
                calls.append(cmd)
                parts = vfio.shlex.split(cmd)
                src = Path(parts[parts.index("cat") + 1])
                dst = Path(parts[-1])
                dst.write_bytes(src.read_bytes())

            exists = lambda p: p.is_file() and p.stat().st_size > 0
            with mock.patch.object(vfio, "ROOT", root), \
                    mock.patch.object(vfio, "sh", side_effect=fake_sh):
                staged = vfio.guest_vmlinuz("6.0-refresh", root=root, exists=exists)
                self.assertEqual(len(calls), 1)
                self.assertEqual(staged.read_bytes(), b"kernel-v1")

                staged_cached = vfio.guest_vmlinuz("6.0-refresh", root=root, exists=exists)
                self.assertEqual(staged_cached, staged)
                self.assertEqual(len(calls), 1)

                mod_img.write_bytes(b"kernel-v2")
                staged_refreshed = vfio.guest_vmlinuz("6.0-refresh", root=root, exists=exists)
                self.assertEqual(staged_refreshed, staged)
                self.assertEqual(len(calls), 2)
                self.assertEqual(staged_refreshed.read_bytes(), b"kernel-v2")
                self.assertEqual(sorted(p.name for p in staged.parent.iterdir()), [staged.name])

    def test_host_step_stuck_is_not_swallowed(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            mod_img = root / "lib/modules/6.0-stuck/vmlinuz"
            mod_img.parent.mkdir(parents=True)
            mod_img.write_bytes(b"kernel")
            with mock.patch.object(vfio, "ROOT", root), \
                    mock.patch.object(vfio, "sh", side_effect=vfio.HostStepStuck(42, "cat")):
                with self.assertRaises(vfio.HostStepStuck):
                    vfio.guest_vmlinuz("6.0-stuck", root=root, exists=Path.exists)


class VgpuDriverAndMachineUuidTests(unittest.TestCase):
    def test_validate_vfio_driver_accepts_valid_and_rejects_unsafe(self) -> None:
        for ok in vfio.ALLOWED_VFIO_DRIVERS:
            self.assertEqual(vfio.validate_vfio_driver(ok), ok)
        for bad in (
            "", " ", "../vfio-pci", "vfio-pci;id", "vfio pci", "-bad", "_bad", "a/b",
            "nvidia", "nouveau", "nvidia_rs", "v1_drv-0",
        ):
            with self.assertRaises(ValueError):
                vfio.validate_vfio_driver(bad)

    def test_validate_machine_uuid_normalizes_and_rejects_invalid(self) -> None:
        raw = "12345678-9ABC-DEF0-1234-56789ABCDEF0"
        self.assertEqual(vfio.validate_machine_uuid(raw), raw.lower())
        for bad in ("", "not-a-uuid", f" {raw}", f"{raw}\n", "1234"):
            with self.assertRaises(ValueError):
                vfio.validate_machine_uuid(bad)

    def test_build_vfio_device_arg_pci_ids_and_validation(self) -> None:
        arg = vfio.build_vfio_device_arg(
            "0000:01:00.4", "rp0", pci_ids={"device-id": 0x2236, "sub-device-id": 0x145B}
        )
        self.assertEqual(arg, "vfio-pci,host=0000:01:00.4,bus=rp0,x-pci-device-id=0x2236,x-pci-sub-device-id=0x145b")
        with self.assertRaises(ValueError):
            vfio.build_vfio_device_arg("0000:01:00.4", "rp0", pci_ids={"vendor-id": 0x10DE})
        with self.assertRaises(ValueError):
            vfio.build_vfio_device_arg("0000:01:00.4", "rp0", pci_ids={"device-id": 0x10000})
        with self.assertRaises(ValueError):
            vfio.build_vfio_device_arg("0000:01:00.4", "rp0", pci_ids={"device-id": True})

    def test_build_qemu_cmd_machine_uuid_and_pci_ids(self) -> None:
        base_kwargs = dict(
            ram_mb=4096, hole64_gb=32, root=Path("/repo"), extra_args=[],
            vmlinuz=Path("/k"), initramfs=Path("/i"),
        )
        cmd_default = vfio.build_qemu_cmd(["0000:01:00.0"], **base_kwargs)
        self.assertNotIn("-uuid", cmd_default)

        u = "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE"
        cmd_vgpu = vfio.build_qemu_cmd(
            ["0000:01:00.4"],
            machine_uuid=u,
            pci_ids={"device-id": 0x2236},
            **base_kwargs,
        )
        idx = cmd_vgpu.index("-uuid")
        self.assertEqual(cmd_vgpu[idx + 1], u.lower())
        self.assertIn("vfio-pci,host=0000:01:00.4,bus=rp0,x-pci-device-id=0x2236", cmd_vgpu)

    def test_ensure_all_vfio_bound_uses_custom_vfio_driver(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td)
            bdf = "0000:01:00.4"
            dev = sysfs / "bus/pci/devices" / bdf
            (dev / "iommu_group/devices").mkdir(parents=True)
            (dev / "vendor").write_text("0x10de\n")
            (dev / "class").write_text("0x030200\n")
            (dev / "iommu_group/devices" / bdf).symlink_to(dev)
            drv_dir = sysfs / "bus/pci/drivers/nvidia_rs_vfio_pci"
            drv_dir.mkdir(parents=True)
            (drv_dir / "bind").write_text("")
            cmds: list[str] = []

            def fake_sh(cmd: str):
                cmds.append(cmd)
                if cmd.endswith("/nvidia_rs_vfio_pci/bind"):
                    (dev / "driver").symlink_to(drv_dir)

            with mock.patch.object(vfio, "sh", side_effect=fake_sh):
                vfio.ensure_all_vfio_bound([bdf], sys_root=sysfs, vfio_driver="nvidia_rs_vfio_pci")
            self.assertEqual(
                cmds,
                [
                    f"echo nvidia_rs_vfio_pci > /sys/bus/pci/devices/{bdf}/driver_override",
                    f"echo {bdf} > /sys/bus/pci/drivers/nvidia_rs_vfio_pci/bind",
                ],
            )
            # Second call is a no-op because the VF is already bound to nvidia_rs_vfio_pci.
            cmds.clear()
            with mock.patch.object(vfio, "sh", side_effect=fake_sh):
                vfio.ensure_all_vfio_bound([bdf], sys_root=sysfs, vfio_driver="nvidia_rs_vfio_pci")
            self.assertEqual(cmds, [])
            # Non-empty reset_method on nvidia_rs_vfio_pci refuses passthrough; empty is allowed.
            (dev / "reset_method").write_text("flr\n")
            with mock.patch.object(vfio, "sh", side_effect=fake_sh):
                with self.assertRaisesRegex(RuntimeError, "reset_method='flr'"):
                    vfio.ensure_all_vfio_bound([bdf], sys_root=sysfs, vfio_driver="nvidia_rs_vfio_pci")
            (dev / "reset_method").write_text("\n")
            with mock.patch.object(vfio, "sh", side_effect=fake_sh):
                vfio.ensure_all_vfio_bound([bdf], sys_root=sysfs, vfio_driver="nvidia_rs_vfio_pci")

            # Non-VFIO host drivers are rejected before any sysfs mutation.
            cmds.clear()
            with mock.patch.object(vfio, "sh", side_effect=fake_sh):
                with self.assertRaises(ValueError):
                    vfio.ensure_all_vfio_bound([bdf], sys_root=sysfs, vfio_driver="nvidia")
            self.assertEqual(cmds, [])

    def test_cli_rejects_invalid_vfio_driver_and_machine_uuid(self) -> None:
        for argv, expected in (
            (["run_vfio_guest.py", "--vfio-driver", "../bad"], "invalid VFIO driver name"),
            (["run_vfio_guest.py", "--vfio-driver", "nvidia"], "invalid VFIO driver name"),
            (["run_vfio_guest.py", "--vfio-driver", ""], "--vfio-driver must not be empty"),
            (["run_vfio_guest.py", "--machine-uuid", "not-a-uuid"], "invalid machine UUID"),
            (["run_vfio_guest.py", "--machine-uuid", ""], "--machine-uuid must not be empty"),
        ):
            with mock.patch.object(vfio.sys, "argv", argv), \
                    mock.patch.object(
                        vfio, "root_refusal", side_effect=AssertionError("must not reach root_refusal")
                    ), \
                    mock.patch("sys.stderr", new_callable=io.StringIO) as err:
                with self.assertRaises(SystemExit) as cm:
                    vfio._main(vfio.SignalFlag())
                self.assertEqual(cm.exception.code, 2)
                self.assertIn(expected, err.getvalue())


if __name__ == "__main__":
    unittest.main()
