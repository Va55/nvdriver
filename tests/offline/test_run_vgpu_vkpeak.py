#!/usr/bin/env python3
"""Offline unit tests for tools/vm/run_vgpu_vkpeak.py."""

from __future__ import annotations

import io
import json
import os
import struct
import subprocess
import sys
import tempfile
import unittest
import zipfile
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools/vm"))

import run_vgpu_vkpeak as harness  # noqa: E402


class Collect9pModulesTests(unittest.TestCase):
    def test_each_decompressor_is_bounded_and_timeout_stops_staging(self):
        for suffix, exe in (("zst", "zstd"), ("xz", "xz"), ("gz", "gzip")):
            with self.subTest(suffix=suffix), tempfile.TemporaryDirectory() as tmp:
                base = Path(tmp)
                out = base / "out"
                out.mkdir()
                compressed = base / f"9pnet_virtio.ko.{suffix}"
                compressed.touch()
                (base / "9p.ko").touch()
                (base / "modules.dep").write_text(f"{compressed.name}:\n9p.ko:\n")

                def kernel_path(value, base=base):
                    return base if value == "/lib/modules/fake" else Path(value)

                def timeout(argv, *, stdout, check, timeout, exe=exe, compressed=compressed):
                    self.assertEqual(argv, [exe, "-d", "-c", str(compressed)])
                    self.assertTrue(check)
                    self.assertEqual(timeout, 60)
                    raise subprocess.TimeoutExpired(argv, timeout)

                with mock.patch.object(harness, "Path", side_effect=kernel_path), \
                        mock.patch.object(subprocess, "run", side_effect=timeout) as run, \
                        self.assertRaises(subprocess.TimeoutExpired):
                    harness.collect_9p_kmods("fake", out)
                self.assertEqual(run.call_count, 1)
                self.assertFalse((out / "9p.ko").exists())


def _make_fake_bzimage(path: Path, version_str: str) -> None:
    buf = bytearray(0x600)
    buf[0x202:0x206] = b"HdrS"
    struct.pack_into("<H", buf, 0x20E, 0x100)  # 0x200 + 0x100 = 0x300
    raw = version_str.encode("ascii") + b"\x00"
    buf[0x300 : 0x300 + len(raw)] = raw
    path.write_bytes(bytes(buf))


def _make_minimal_elf64(path: Path, interp: str | None) -> None:
    """Create a tiny valid ELF64 file with optional PT_INTERP program header."""
    phnum = 1 if interp is not None else 0
    ehdr = bytearray(64)
    ehdr[0:4] = b"\x7fELF"
    ehdr[4] = 2  # ELFCLASS64
    ehdr[5] = 1  # ELFDATA2LSB
    struct.pack_into("<Q", ehdr, 32, 64)  # e_phoff
    struct.pack_into("<HH", ehdr, 54, 56, phnum)  # e_phentsize, e_phnum
    if interp is None:
        path.write_bytes(bytes(ehdr))
        return
    interp_bytes = interp.encode("ascii") + b"\x00"
    interp_off = 64 + 56
    phdr = struct.pack(
        "<IIQQQQQQ",
        3,  # PT_INTERP
        4,  # PF_R
        interp_off,
        0,
        0,
        len(interp_bytes),
        len(interp_bytes),
        1,
    )
    path.write_bytes(bytes(ehdr) + phdr + interp_bytes)


class RunVgpuVkpeakTests(unittest.TestCase):
    def test_vkpeak_refresh_publishes_only_a_complete_unambiguous_binary(self):
        def archive(*members):
            output = io.BytesIO()
            with zipfile.ZipFile(output, "w") as zf:
                for name, payload in members:
                    zf.writestr(name, payload)
            return output.getvalue()

        valid = archive(("release/vkpeak", b"new executable"))
        damaged = archive(("vkpeak", b"damaged payload")).replace(b"damaged payload", b"changed payload")
        ambiguous = archive(("a/vkpeak", b"first"), ("b/vkpeak", b"second"))
        with tempfile.TemporaryDirectory() as tmp:
            cache = Path(tmp)
            binary = cache / "vkpeak"
            for extracted in (b"", b"short"):
                with self.subTest(extracted=extracted):
                    binary.write_bytes(b"known good")
                    cached_archive = cache / "vkpeak-linux.zip"
                    cached_archive.write_bytes(b"previous archive")
                    with mock.patch.object(harness, "download_file", side_effect=lambda url, p: p.write_bytes(valid)), \
                         mock.patch.object(zipfile.ZipFile, "open", return_value=io.BytesIO(extracted)):
                        with self.assertRaises(ValueError):
                            harness.ensure_vkpeak(cache, force_fetch=True)
                    self.assertEqual(binary.read_bytes(), b"known good")
                    self.assertEqual(cached_archive.read_bytes(), b"previous archive")
            for package, error in ((damaged, zipfile.BadZipFile), (ambiguous, ValueError)):
                with self.subTest(error=error):
                    binary.write_bytes(b"known good")
                    with mock.patch.object(
                        harness,
                        "download_file",
                        side_effect=lambda url, p, package=package: p.write_bytes(package),
                    ):
                        with self.assertRaises(error):
                            harness.ensure_vkpeak(cache, force_fetch=True)
                    self.assertEqual(harness.ensure_vkpeak(cache).read_bytes(), b"known good")
            binary.write_bytes(b"")  # Recover an incomplete entry left by an older build.
            with mock.patch.object(harness, "download_file", side_effect=lambda url, p: p.write_bytes(valid)):
                self.assertEqual(harness.ensure_vkpeak(cache), binary)
            self.assertEqual(binary.read_bytes(), b"new executable")
            self.assertTrue(os.access(binary, os.X_OK))

    def test_integer_throughput_is_reported_in_giops(self) -> None:
        sample = """
int32-scalar = 2804.59 GIOPS
int8-matrix  = 194476.41 GIOPS
fp32-scalar  = 17606.54 GFLOPS
copy-d2d     = 145.23 GBPS
"""
        parsed = harness.parse_vkpeak_metrics(sample)
        self.assertEqual(parsed["giops"], {"int32-scalar": 2804.59, "int8-matrix": 194476.41})
        self.assertEqual(parsed["gflops"], {"fp32-scalar": 17606.54})
        self.assertEqual(parsed["bandwidth_gbps"], {"copy-d2d": 145.23})

    def test_vkpeak_parser_prefers_selected_device_and_accepts_gbps_and_gb_per_s(self) -> None:
        sample = """
[0] llvmpipe (LLVM 19.1.7, 256 bits)
[1] NVIDIA GeForce RTX 3060
device = NVIDIA GeForce RTX 3060
fp32-scalar   = 12345.67 GFLOPS
copy-buffer   = 298.40 GBPS
copy-legacy   = 250.10 GB/s
"""
        parsed = harness.parse_vkpeak_metrics(sample)
        self.assertEqual(parsed["device"], "NVIDIA GeForce RTX 3060")
        self.assertEqual(parsed["gflops"], {"fp32-scalar": 12345.67})
        self.assertEqual(
            parsed["bandwidth_gbps"],
            {"copy-buffer": 298.40, "copy-legacy": 250.10},
        )

    def test_glmark2_and_vkmark_parsers_isolate_selected_attempt(self) -> None:
        gl_section = """
GLMARK2_DRM_DEV=/dev/dri/card1
GLMARK2_TRY_BIN=/usr/bin/glmark2-drm
GLMARK2_ATTEMPT_BEGIN=/usr/bin/glmark2-drm
    GL_VENDOR:     Mesa
    GL_RENDERER:   Wrong
[build] use-vbo=true: FPS: 10 FrameTime: 100.0 ms
Error: failed mid-run
GLMARK2_ATTEMPT_END=/usr/bin/glmark2-drm rc=1
GLMARK2_TRY_BIN=/usr/bin/glmark2-es2-drm
GLMARK2_ATTEMPT_BEGIN=/usr/bin/glmark2-es2-drm
    GL_VENDOR:     NVIDIA Corporation
    GL_RENDERER:   NVIDIA GeForce RTX 3060/PCIe/SSE2
    GL_VERSION:    OpenGL ES 3.2 NVIDIA 620.73.04
[texture] duration=4: FPS: 4000 FrameTime: 0.250 ms
                                  glmark2 Score: 4000
GLMARK2_ATTEMPT_END=/usr/bin/glmark2-es2-drm rc=0
GLMARK2_BIN_USED=/usr/bin/glmark2-es2-drm
GLMARK2_RC=0
"""
        gl = harness.parse_glmark2(gl_section)
        self.assertEqual(gl["bin"], "/usr/bin/glmark2-es2-drm")
        self.assertEqual(gl["gl_vendor"], "NVIDIA Corporation")
        self.assertEqual(gl["score"], 4000)
        self.assertEqual([s["scene"] for s in gl["scenes"]], ["texture"])

        vk_section = """
VKMARK_TRY_WINSYS=headless
VKMARK_ATTEMPT_BEGIN=headless
[vertex] duration=3: FPS: 5 FrameTime: 200.0 ms
Error: ExtensionNotPresent
VKMARK_ATTEMPT_END=headless rc=1
VKMARK_TRY_WINSYS=display
VKMARK_ATTEMPT_BEGIN=display
    Device Name:    NVIDIA GeForce RTX 3060
[cube] duration=3: FPS: 3200 FrameTime: 0.312 ms
vkmark Score: 3200
VKMARK_ATTEMPT_END=display rc=0
VKMARK_WINSYS_USED=display
VKMARK_SUPPORTED=1
VKMARK_UNSUPPORTED=0
VKMARK_RC=0
"""
        vk = harness.parse_vkmark(vk_section)
        self.assertEqual(vk["winsys"], "display")
        self.assertTrue(vk["supported"])
        self.assertEqual(vk["score"], 3200)
        self.assertEqual([s["scene"] for s in vk["scenes"]], ["cube"])

    def test_selected_benchmarks_identify_their_own_renderer(self) -> None:
        for vendor, renderer, expected in (
            ("NVIDIA Corporation", "Quadro P2000/PCIe/SSE2", True),
            ("Mesa", "zink Vulkan 1.4 (NVIDIA GeForce RTX 3060)", True),
            ("nouveau", "NV117", True),
            ("Mesa", "llvmpipe (LLVM 19.1.7, 256 bits)", False),
        ):
            with self.subTest(vendor=vendor, renderer=renderer):
                section = f"GL_VENDOR: {vendor}\nGL_RENDERER: {renderer}"
                self.assertEqual(harness.parse_glmark2(section)["nvidia_renderer"], expected)
        for vendor_id, name, expected in (
            ("0x10DE", "Quadro P2000", True),
            ("0x10005", "llvmpipe (LLVM 19.1.7, 256 bits)", False),
            ("0x8086", "Intel UHD Graphics", False),
        ):
            with self.subTest(vendor_id=vendor_id):
                section = f"Vendor ID: {vendor_id}\nDevice Name: {name}"
                self.assertEqual(harness.parse_vkmark(section)["nvidia_renderer"], expected)

    def test_vkmark_help_zero_scenes_is_not_marked_supported(self) -> None:
        vk_section = """
VKMARK_ATTEMPT_BEGIN=headless
Usage: vkmark [options]
VKMARK_ATTEMPT_END=headless rc=0
VKMARK_WINSYS_USED=headless
VKMARK_SUPPORTED=1
VKMARK_UNSUPPORTED=0
VKMARK_RC=0
"""
        vk = harness.parse_vkmark(vk_section)
        self.assertEqual(vk["scenes"], [])
        self.assertFalse(vk["supported"])

    def test_init_script_security_and_classification_guards(self) -> None:
        no_gpu_script = harness.build_init_script(
            kmods=["9pnet.ko"],
            mode="no-gpu",
            nv_modparams=[],
            extra_modules=[],
            vkpeak_args="",
            vkpeak_timeout=60,
        )
        self.assertIn("vk_icdGetInstanceProcAddr", no_gpu_script)
        self.assertIn("json.load(f)", no_gpu_script)
        self.assertIn("os.path.dirname(os.path.abspath(manifest_path))", no_gpu_script)
        self.assertIn("VK_LOADER_DEBUG=driver,error", no_gpu_script)
        self.assertIn("NVIDIA_ICD_LOAD_OK=$ICD_LIB_OK", no_gpu_script)

        gpu_script = harness.build_init_script(
            kmods=["9pnet.ko"],
            mode="vfio",
            nv_modparams=[],
            extra_modules=["nvidia_drm"],
            vkpeak_args="",
            vkpeak_timeout=60,
            run_gl=True,
            run_vkmark=True,
        )
        # NVIDIA DRM node resolved via sysfs vendor 0x10de instead of hardcoding card0
        self.assertIn('cat "$d/device/vendor"', gpu_script)
        self.assertIn('if [ "$v" = "0x10de" ]', gpu_script)
        self.assertIn("GLMARK2_NVIDIA_DRM_MISSING=1", gpu_script)
        # Do not pre-skip suffix-named vkmark plugins via exact `${ws}.so` check
        self.assertNotIn("VKMARK_WINSYS_MISSING", gpu_script)
        # Timeout/signal/dlopen failures classified before capability diagnostics
        self.assertIn('[ "$rc" -eq 124 ] || [ "$rc" -ge 126 ]', gpu_script)
        self.assertIn("dlopen|cannot open shared object|undefined symbol|failed to load", gpu_script)
        self.assertIn("VKMARK_HAD_EXEC_ERROR=1", gpu_script)

    def test_gpu_verdict_requires_a_measured_vkpeak_workload(self) -> None:
        serial = """VGPU_VKPEAK_BOOT_OK
NVIDIA_ICD_JSON=/usr/share/vulkan/icd.d/nvidia_icd.json
MODPROBE_NVIDIA_RC=0
NVIDIA_SMI_RC=0
=== SECTION:VULKANINFO ===
deviceName = NVIDIA GeForce RTX 3060
VULKANINFO_RC=0
=== SECTION:VKPEAK ===
device = NVIDIA GeForce RTX 3060
{}
VKPEAK_RC=0
RMMOD_NVIDIA_RC=0
VGPU_VKPEAK_GPU_DONE
"""
        cases = [
            ("", False),
            ("fp8-matrix = 0.00 GFLOPS", False),
            ("fp8-matrix = 0.00 GFLOPS\nfp32-scalar = 833.12 GFLOPS", True),
            ("int32-scalar = 225.65 GIOPS", True),
            ("copy-d2d = 12.34 GBPS", True),
        ]
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            report = root / "report.json"
            with (
                mock.patch.object(harness, "OUT_BASE", root),
                mock.patch.object(harness, "ensure_vkpeak", return_value=root / "vkpeak"),
                mock.patch.object(harness, "require_guest_python3"),
                mock.patch.object(harness, "find_kernel", return_value=(root / "kernel", "test")),
                mock.patch.object(harness, "collect_9p_kmods", return_value=[]),
                mock.patch.object(harness, "build_initramfs", return_value=root / "initramfs"),
                mock.patch.object(harness, "resolve_vfio_group", return_value=7),
                mock.patch.object(harness, "acquire_vfio_group_lock"),
                mock.patch.object(harness, "ensure_vfio_bound"),
                mock.patch.object(harness, "ensure_qemu_exited"),
                mock.patch.object(harness.os, "access", return_value=True),
                mock.patch.object(harness.subprocess, "Popen") as popen,
                mock.patch.object(sys, "argv", ["harness", "--vfio-bdf", "0000:01:00.0", "--json-out", str(report)]),
                redirect_stdout(io.StringIO()),
            ):
                proc = popen.return_value
                proc.returncode = 0
                for metrics, passed in cases:
                    with self.subTest(metrics=metrics):
                        proc.communicate.return_value = (serial.format(metrics), "")
                        self.assertEqual(harness.main(), 0 if passed else 1)
                        self.assertEqual(json.loads(report.read_text())["passed"], passed)

    def test_default_qemu_timeout_covers_full_suite_and_fallbacks(self) -> None:
        full_budget = harness.compute_default_qemu_timeout(
            mode="vfio",
            vkpeak_timeout=60,
            run_gl=True,
            eglinfo_timeout=15,
            glmark2_timeout=45,
            glmark2_bin="auto",
            run_vkmark=True,
            vkmark_timeout=30,
            vkmark_winsys="auto",
        )
        # 15 + 15 + 60 + 60(headroom) + 2*30(vkmark) + 15(eglinfo) + 2*45(glmark2) = 315s
        self.assertGreaterEqual(full_budget, 315)
        quick_budget = harness.compute_default_qemu_timeout(
            mode="vfio",
            vkpeak_timeout=60,
            run_gl=False,
            eglinfo_timeout=15,
            glmark2_timeout=45,
            glmark2_bin="auto",
            run_vkmark=False,
            vkmark_timeout=30,
            vkmark_winsys="auto",
        )
        self.assertEqual(quick_budget, 150)

    def test_vfio_group_lock_rejects_concurrent_reservation(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            lock_dir = Path(td)
            with harness.acquire_vfio_group_lock(42, lock_dir=lock_dir):
                with self.assertRaises(RuntimeError) as ctx:
                    with harness.acquire_vfio_group_lock(42, lock_dir=lock_dir):
                        pass
                self.assertIn("already reserved", str(ctx.exception))

    def test_detect_kernel_release_from_bzimage_and_mismatch_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            img = Path(td) / "custom-vmlinuz"
            _make_fake_bzimage(img, "6.99.0-custom-test (builder@host) #1 SMP")
            self.assertEqual(harness.detect_kernel_release(img, "6.18.0-host"), "6.99.0-custom-test")
            with self.assertRaises(FileNotFoundError) as ctx:
                harness.find_kernel("6.18.0-host", str(img))
            self.assertIn("6.99.0-custom-test", str(ctx.exception))

            # Explicit image with unreadable release must fail naming the image (never host fallback).
            unknown_img = Path(td) / "unlabeled-kernel.bin"
            unknown_img.write_bytes(b"NOT_A_BZIMAGE")
            self.assertIsNone(harness.detect_kernel_release(unknown_img, default_kver=None))
            with self.assertRaises(RuntimeError) as ctx2:
                harness.find_kernel("6.18.0-host", str(unknown_img))
            self.assertIn(str(unknown_img), str(ctx2.exception))

    def test_elf_interp_detection_and_dynamic_busybox_staging(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            static_bb = root / "busybox.static"
            dyn_bb = root / "busybox.dyn"
            fake_ld = root / "ld-linux-x86-64.so.2"
            fake_libc = root / "libc.so.6"
            fake_ld.write_bytes(b"LD")
            fake_libc.write_bytes(b"LIBC")
            _make_minimal_elf64(static_bb, None)
            _make_minimal_elf64(dyn_bb, str(fake_ld))

            self.assertIsNone(harness._read_elf_interp(static_bb))
            self.assertEqual(harness._read_elf_interp(dyn_bb), str(fake_ld))

            fs = root / "fs"
            (fs / "bin").mkdir(parents=True)
            (fs / "lib").mkdir(parents=True)
            (fs / "lib64").mkdir(parents=True)
            (fs / "usr/lib").mkdir(parents=True)

            # Staging /lib64/ld-linux-x86-64.so.2 keeps it outside /usr so mounting host /usr
            # does not shadow the ELF interpreter path.
            harness._copy_into_initramfs_path(fs, "/lib64/ld-linux-x86-64.so.2", fake_ld)
            self.assertTrue((fs / "lib64/ld-linux-x86-64.so.2").is_file())
            self.assertFalse((fs / "usr/lib/ld-linux-x86-64.so.2").exists())

            fake_ldd = subprocess.CompletedProcess(
                args=["ldd", str(dyn_bb)],
                returncode=0,
                stdout=f"\tlibc.so.6 => {fake_libc} (0x00007f00)\n",
                stderr="",
            )
            with mock.patch.object(harness.shutil, "which", return_value=str(dyn_bb)):
                with mock.patch.object(harness, "sh", return_value=fake_ldd):
                    # Force only our synthetic dynamic busybox candidate to exist
                    orig_is_file = Path.is_file

                    def _fake_is_file(self_path: Path) -> bool:
                        if str(self_path) in (
                            "/usr/bin/busybox.static",
                            "/bin/busybox.static",
                            "/usr/bin/busybox",
                            "/bin/busybox",
                        ):
                            return False
                        return orig_is_file(self_path)

                    with mock.patch.object(Path, "is_file", _fake_is_file):
                        chosen = harness._stage_busybox(fs)
            self.assertEqual(chosen, dyn_bb)
            self.assertTrue((fs / "bin/busybox").is_file())
            self.assertTrue((fs / str(fake_ld).lstrip("/")).is_file())
            self.assertTrue((fs / str(fake_libc).lstrip("/")).is_file())

    def test_pack_initramfs_fails_when_cpio_fails(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            fs = root / "fs"
            fs.mkdir()
            (fs / "init").write_text("#!/bin/busybox sh\n")
            out = root / "initramfs.cpio.gz"

            orig_run = subprocess.run

            def _fake_run(cmd, *args, **kwargs):
                if isinstance(cmd, list) and cmd and cmd[0] == "cpio":
                    return subprocess.CompletedProcess(cmd, 2, stdout=b"", stderr=b"cpio boom")
                return orig_run(cmd, *args, **kwargs)

            with mock.patch.object(harness.subprocess, "run", side_effect=_fake_run):
                with self.assertRaises(RuntimeError) as ctx:
                    harness._pack_initramfs_archive(fs, out)
            self.assertIn("cpio failed", str(ctx.exception))
            self.assertFalse(out.exists())

    def test_ensure_vfio_bound_restores_host_driver_on_bind_failure(self) -> None:
        writes: list[tuple[str, str]] = []

        def _fake_write(path: Path, value: str, check: bool = True):
            writes.append((str(path), value))
            if str(path) == "/sys/bus/pci/drivers/vfio-pci/bind":
                raise subprocess.CalledProcessError(1, ["tee", str(path)])
            return subprocess.CompletedProcess(["tee"], 0)

        with mock.patch.object(harness, "resolve_vfio_group", return_value=7):
            with mock.patch.object(harness, "check_vfio_group_idle"):
                with mock.patch.object(harness, "_sysfs_write_privileged", side_effect=_fake_write):
                    orig_exists = Path.exists
                    orig_is_file = Path.is_file
                    orig_resolve = Path.resolve
                    orig_read_text = Path.read_text

                    def _exists(p: Path) -> bool:
                        s = str(p)
                        if s in (
                            "/sys/bus/pci/devices/0000:01:00.4/driver",
                            "/sys/bus/pci/drivers/vfio-pci/bind",
                        ):
                            return True
                        return orig_exists(p)

                    def _is_file(p: Path) -> bool:
                        if str(p) == "/sys/bus/pci/devices/0000:01:00.4/driver_override":
                            return True
                        return orig_is_file(p)

                    def _resolve(p: Path, strict: bool = False) -> Path:
                        if str(p) == "/sys/bus/pci/devices/0000:01:00.4/driver":
                            return Path("/sys/bus/pci/drivers/nvidia")
                        return orig_resolve(p, strict=strict)

                    def _read_text(p: Path, *a, **kw) -> str:
                        if str(p) == "/sys/bus/pci/devices/0000:01:00.4/driver_override":
                            return "(null)\n"
                        return orig_read_text(p, *a, **kw)

                    with mock.patch.object(Path, "exists", _exists), mock.patch.object(
                        Path, "is_file", _is_file
                    ), mock.patch.object(Path, "resolve", _resolve), mock.patch.object(
                        Path, "read_text", _read_text
                    ):
                        with self.assertRaises(subprocess.CalledProcessError):
                            harness.ensure_vfio_bound("0000:01:00.4", allow_bind=True)

        self.assertEqual(
            writes,
            [
                ("/sys/bus/pci/drivers/nvidia/unbind", "0000:01:00.4"),
                ("/sys/bus/pci/devices/0000:01:00.4/driver_override", "vfio-pci"),
                ("/sys/bus/pci/drivers/vfio-pci/bind", "0000:01:00.4"),
                ("/sys/bus/pci/devices/0000:01:00.4/driver_override", ""),
                ("/sys/bus/pci/drivers/nvidia/bind", "0000:01:00.4"),
            ],
        )

    def test_qemu_supervisor_puts_timeout_inside_sudo(self) -> None:
        cmd = harness.build_qemu_supervisor_cmd(["qemu-system-x86_64", "-m", "4G"], need_sudo=True, qemu_timeout=99)
        self.assertEqual(
            cmd[:6],
            ["sudo", "-n", "timeout", "--signal=TERM", "--kill-after=10", "99"],
        )
        self.assertEqual(cmd[6:], ["qemu-system-x86_64", "-m", "4G"])

    def test_require_vkmark_enables_vkmark_and_fails_without_scenes(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            vkpeak_dir = root / "vkpeak"
            vkpeak_dir.mkdir()
            vkpeak_bin = vkpeak_dir / "vkpeak"
            vkpeak_bin.write_bytes(b"#!/bin/sh\n")
            vkpeak_bin.chmod(0o755)
            fake_kernel = root / "vmlinuz"
            fake_kernel.write_bytes(b"K")
            json_out = root / "out.json"
            log_out = root / "out.log"

            # Simulate --vkmark-args=--help returning rc=0 with zero parsed scenes.
            fake_serial = """
NVIDIA_ICD_JSON=/usr/share/vulkan/icd.d/nvidia_icd.json
NVIDIA_ICD_MISSING=0
VGPU_VKPEAK_BOOT_OK
KVM_CPUID_VISIBLE=1
MODPROBE_NVIDIA_RC=0
NVIDIA_SMI_RC=0
=== SECTION:VULKANINFO ===
deviceName = NVIDIA GeForce RTX 3060
VULKANINFO_RC=0
=== SECTION:VKPEAK ===
device = NVIDIA GeForce RTX 3060
fp32-scalar = 10000.0 GFLOPS
VKPEAK_RC=0
=== SECTION:VKMARK ===
VKMARK_ATTEMPT_BEGIN=headless
Usage: vkmark
VKMARK_ATTEMPT_END=headless rc=0
VKMARK_WINSYS_USED=headless
VKMARK_SUPPORTED=1
VKMARK_UNSUPPORTED=0
VKMARK_RC=0
=== SECTION:UNLOAD ===
RMMOD_NVIDIA_RC=0
VGPU_VKPEAK_GPU_DONE modprobe_rc=0 nvidia_smi_rc=0 vulkaninfo_rc=0 vkpeak_rc=0
"""
            captured_init: list[str] = []

            def _fake_build_initramfs(out_dir: Path, kver: str, init_script: str, staged_kmods_dir=None) -> Path:
                captured_init.append(init_script)
                p = out_dir / "initramfs.cpio.gz"
                p.write_bytes(b"G")
                return p

            real_popen = subprocess.Popen

            class _FakeQemuPopen:
                stdout = None
                stderr = None
                returncode = 0

                def communicate(self, timeout=None):
                    return (fake_serial, "")

                def kill(self):
                    pass

            def _dispatch_popen(cmd, *args, **kwargs):
                if isinstance(cmd, list) and "qemu-system-x86_64" in cmd:
                    return _FakeQemuPopen()
                return real_popen(cmd, *args, **kwargs)

            with mock.patch.object(harness, "OUT_BASE", root / "runs"), mock.patch.object(
                harness, "find_kernel", return_value=(fake_kernel, "6.18.0-test")
            ), mock.patch.object(harness, "collect_9p_kmods", return_value=[]), mock.patch.object(
                harness, "build_initramfs", side_effect=_fake_build_initramfs
            ), mock.patch.object(
                harness, "resolve_vfio_group", return_value=12
            ), mock.patch.object(
                harness, "ensure_vfio_bound", return_value=12
            ), mock.patch.object(
                harness.os, "access", return_value=True
            ), mock.patch.object(
                harness.subprocess,
                "Popen",
                side_effect=_dispatch_popen,
            ), mock.patch.object(
                sys,
                "argv",
                [
                    "run_vgpu_vkpeak.py",
                    "--vfio-bdf",
                    "0000:01:00.4",
                    "--require-vkmark",
                    "--vkpeak-dir",
                    str(vkpeak_dir),
                    "--json-out",
                    str(json_out),
                    "--log-out",
                    str(log_out),
                ],
            ):
                buf = io.StringIO()
                with redirect_stdout(buf):
                    rc = harness.main()

            self.assertEqual(rc, 1)
            report = json.loads(json_out.read_text())
            self.assertTrue(report["run_vkmark"])
            self.assertFalse(report["passed"])
            self.assertIn("=== SECTION:VKMARK ===", captured_init[0])
            # Private workspace created under OUT_BASE rather than shared static directory
            self.assertTrue(Path(report["workspace"]).name.startswith(f"0000_01_00_4-{os.getpid()}-"))

    def test_fuser_prereq_and_diagnostics_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            missing_node = Path(td) / "nonexistent-vfio-group"
            existing_node = Path(td) / "vfio-group-7"
            existing_node.write_bytes(b"")

            # Missing `fuser` must fail BEFORE rebinding even when the VFIO node does not yet exist.
            with mock.patch.object(harness.shutil, "which", return_value=None):
                with self.assertRaises(RuntimeError) as ctx:
                    harness.check_vfio_group_idle(missing_node)
            self.assertIn("fuser", str(ctx.exception))

            # rc=1 with diagnostic stderr (e.g. Cannot open /proc directory) must NOT be treated as idle.
            bad_scan = subprocess.CompletedProcess(
                ["fuser", str(existing_node)],
                returncode=1,
                stdout="",
                stderr="Cannot open /proc directory: Permission denied\n",
            )
            with mock.patch.object(harness.shutil, "which", return_value="/usr/bin/fuser"):
                with mock.patch.object(harness, "sh", return_value=bad_scan):
                    with self.assertRaises(RuntimeError) as ctx2:
                        harness.check_vfio_group_idle(existing_node)
            self.assertIn("Cannot open /proc", str(ctx2.exception))

            # Confirmed idle scan (rc=1, empty stdout & stderr) succeeds.
            idle_scan = subprocess.CompletedProcess(["fuser", str(existing_node)], returncode=1, stdout="", stderr="")
            with mock.patch.object(harness.shutil, "which", return_value="/usr/bin/fuser"):
                with mock.patch.object(harness, "sh", return_value=idle_scan):
                    harness.check_vfio_group_idle(existing_node)

    def test_ensure_vfio_bound_reports_nonzero_rollback_steps(self) -> None:
        writes: list[tuple[str, str]] = []

        def _fake_write(path: Path, value: str, check: bool = True):
            writes.append((str(path), value))
            if str(path) == "/sys/bus/pci/drivers/vfio-pci/bind":
                raise subprocess.CalledProcessError(1, ["tee", str(path)])
            if str(path) in (
                "/sys/bus/pci/devices/0000:01:00.4/driver_override",
                "/sys/bus/pci/drivers/nvidia/bind",
            ) and not check:
                return subprocess.CompletedProcess(["tee"], 1, stderr="write error\n")
            return subprocess.CompletedProcess(["tee"], 0)

        err_buf = io.StringIO()
        with mock.patch.object(harness, "resolve_vfio_group", return_value=7), mock.patch.object(
            harness, "check_vfio_group_idle"
        ), mock.patch.object(harness, "_sysfs_write_privileged", side_effect=_fake_write), mock.patch.object(
            sys, "stderr", err_buf
        ):
            orig_exists = Path.exists
            orig_is_file = Path.is_file
            orig_resolve = Path.resolve
            orig_read_text = Path.read_text

            def _exists(p: Path) -> bool:
                if str(p) in (
                    "/sys/bus/pci/devices/0000:01:00.4/driver",
                    "/sys/bus/pci/drivers/vfio-pci/bind",
                ):
                    return True
                return orig_exists(p)

            def _is_file(p: Path) -> bool:
                if str(p) == "/sys/bus/pci/devices/0000:01:00.4/driver_override":
                    return True
                return orig_is_file(p)

            def _resolve(p: Path, strict: bool = False) -> Path:
                if str(p) == "/sys/bus/pci/devices/0000:01:00.4/driver":
                    return Path("/sys/bus/pci/drivers/nvidia")
                return orig_resolve(p, strict=strict)

            def _read_text(p: Path, *a, **kw) -> str:
                if str(p) == "/sys/bus/pci/devices/0000:01:00.4/driver_override":
                    return "(null)\n"
                return orig_read_text(p, *a, **kw)

            with mock.patch.object(Path, "exists", _exists), mock.patch.object(
                Path, "is_file", _is_file
            ), mock.patch.object(Path, "resolve", _resolve), mock.patch.object(Path, "read_text", _read_text):
                with self.assertRaises(subprocess.CalledProcessError):
                    harness.ensure_vfio_bound("0000:01:00.4", allow_bind=True)

        stderr_text = err_buf.getvalue()
        self.assertIn("failed to restore driver_override", stderr_text)
        self.assertIn("failed to rebind 0000:01:00.4 back to nvidia", stderr_text)
        self.assertEqual(writes[-1], ("/sys/bus/pci/drivers/nvidia/bind", "0000:01:00.4"))

    def test_unreadable_qemu_cmdline_is_handled_and_supervisor_retains_vfio_lock(self) -> None:
        import time

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            pidfile = root / "qemu.pid"
            pidfile.write_text("999999\n")

            # Unreadable /proc/<pid>/cmdline while PID still exists must NOT signal an unverified
            # PID (could be a reused PID under hidepid), and must raise QemuStillAliveError so the
            # VFIO lock is retained.
            signals_sent: list[int] = []

            def _fake_kill(pid: int, sig: int) -> None:
                if sig == 0:
                    raise PermissionError("hidepid")
                signals_sent.append(int(sig))

            with mock.patch.object(Path, "read_bytes", side_effect=PermissionError("hidepid")), mock.patch.object(
                harness.os, "kill", side_effect=_fake_kill
            ), mock.patch.object(harness.time, "sleep"):
                clock = [0.0]

                def _tick() -> float:
                    clock[0] += 10.0
                    return clock[0]

                with mock.patch.object(harness.time, "monotonic", side_effect=_tick):
                    with self.assertRaises(harness.QemuStillAliveError) as ctx:
                        harness.ensure_qemu_exited(pidfile, marker="initramfs.cpio.gz", use_sudo=False, grace_sec=0.1)
            self.assertEqual(ctx.exception.pid, 999999)
            self.assertEqual(signals_sent, [])

            # Readonly lock file (simulating root-created lock under umask 022) must fall back to
            # O_RDONLY even when running tests as root (forced via mocked PermissionError on O_RDWR).
            lock_dir = root / "locks"
            lock_dir.mkdir(mode=0o700)
            ro_lock = lock_dir / "vfio-group-55.lock"
            ro_lock.write_bytes(b"")
            ro_lock.chmod(0o444)

            orig_open = os.open
            rdonly_fallback_calls = 0

            def _fake_open(path, flags, *args, **kwargs):
                nonlocal rdonly_fallback_calls
                if str(path).endswith("vfio-group-55.lock"):
                    if flags & os.O_RDWR:
                        raise PermissionError("simulated root-owned lock file")
                    rdonly_fallback_calls += 1
                return orig_open(path, flags, *args, **kwargs)

            with mock.patch.object(harness.os, "open", side_effect=_fake_open):
                with harness.acquire_vfio_group_lock(55, lock_dir=lock_dir):
                    with self.assertRaises(RuntimeError) as ctx_ro:
                        with harness.acquire_vfio_group_lock(55, lock_dir=lock_dir):
                            pass
                    self.assertIn("already reserved", str(ctx_ro.exception))
            self.assertGreaterEqual(rdonly_fallback_calls, 2)

            marker = f"marker-{os.getpid()}"
            dummy = subprocess.Popen(
                [sys.executable, "-c", "import time; time.sleep(30)", "qemu-system", marker],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            try:
                with harness.acquire_vfio_group_lock(56, lock_dir=lock_dir) as res:
                    res.arm_for_qemu(pidfile=root / "dummy.pid", marker=marker, use_sudo=False)
                    # Teardown handoff must NOT spawn a new process (Popen may fail under OOM/nproc).
                    with mock.patch.object(harness.subprocess, "Popen", side_effect=OSError("EAGAIN")):
                        res.transfer_to_supervisor(dummy.pid, marker)
                # Even after exiting `with`, the pre-established supervisor must still hold group 56.
                with self.assertRaises(RuntimeError) as ctx2:
                    with harness.acquire_vfio_group_lock(56, lock_dir=lock_dir):
                        pass
                self.assertIn("already reserved", str(ctx2.exception))
            finally:
                dummy.terminate()
                dummy.wait(timeout=5)

            # Once dummy exits, supervisor releases the lock within a couple of polling intervals.
            acquired = False
            for _ in range(40):
                try:
                    with harness.acquire_vfio_group_lock(56, lock_dir=lock_dir):
                        acquired = True
                        break
                except RuntimeError:
                    time.sleep(0.1)
            self.assertTrue(acquired)

    def test_vfio_lock_rejects_world_writable_dir_symlink_and_hardlink(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)

            # 1. World-writable lock directory must be rejected.
            bad_dir = root / "world_writable"
            bad_dir.mkdir(mode=0o700)
            bad_dir.chmod(0o777)
            with self.assertRaises(RuntimeError) as ctx_dir:
                with harness.acquire_vfio_group_lock(60, lock_dir=bad_dir):
                    pass
            self.assertIn("writable", str(ctx_dir.exception))

            # 2. Symlinked lock directory must be rejected.
            real_dir = root / "real_locks"
            real_dir.mkdir(mode=0o700)
            link_dir = root / "link_locks"
            link_dir.symlink_to(real_dir)
            with self.assertRaises(RuntimeError):
                with harness.acquire_vfio_group_lock(61, lock_dir=link_dir):
                    pass

            # 3. Symlinked lock entry must be rejected without modifying target file permissions/contents.
            victim = root / "victim.txt"
            victim.write_text("do-not-touch")
            victim.chmod(0o600)
            (real_dir / "vfio-group-62.lock").symlink_to(victim)
            with self.assertRaises(OSError):
                with harness.acquire_vfio_group_lock(62, lock_dir=real_dir):
                    pass
            self.assertEqual(victim.read_text(), "do-not-touch")
            self.assertEqual(victim.stat().st_mode & 0o777, 0o600)

            # 4. Hardlinked lock entry must be rejected without touching the target.
            victim2 = root / "victim2.txt"
            victim2.write_text("keep-me")
            victim2.chmod(0o600)
            os.link(victim2, real_dir / "vfio-group-63.lock")
            with self.assertRaises(RuntimeError) as ctx_hl:
                with harness.acquire_vfio_group_lock(63, lock_dir=real_dir):
                    pass
            self.assertIn("link count", str(ctx_hl.exception))
            self.assertEqual(victim2.read_text(), "keep-me")

            # 5. Freshly created lock directory and file are restrictive and never written with a PID.
            fresh_dir = root / "fresh_locks"
            with harness.acquire_vfio_group_lock(64, lock_dir=fresh_dir):
                lock_file = fresh_dir / "vfio-group-64.lock"
                self.assertEqual(fresh_dir.stat().st_mode & 0o077, 0)
                self.assertEqual(lock_file.stat().st_mode & 0o022, 0)
                self.assertEqual(lock_file.read_bytes(), b"")

    def test_privileged_signal_verifies_identity_and_preserves_error_on_timeout(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            pidfile = root / "qemu.pid"
            pidfile.write_text("888888\n")

            # Case 1: Under hidepid (unreadable unprivileged), privileged probe sees PID was reused
            # by another root process ("OTHER") -> returns cleanly without sending TERM/KILL.
            called_sigs: list[int] = []

            def _fake_priv_other(pid: int, marker: str, sig_num: int):
                called_sigs.append(sig_num)
                return ("other", None)

            with mock.patch.object(harness, "_inspect_qemu_pid", return_value="unreadable"), mock.patch.object(
                harness.os, "geteuid", return_value=1000
            ), mock.patch.object(
                harness, "_privileged_inspect_or_signal", side_effect=_fake_priv_other
            ):
                harness.ensure_qemu_exited(pidfile, marker="initramfs.cpio.gz", use_sudo=True, grace_sec=0.1)
            self.assertEqual(called_sigs, [0])

            # Case 2: Privileged signal command times out and QEMU remains alive -> raises
            # QemuStillAliveError chaining the original TimeoutExpired for diagnostics.
            timeout_err = subprocess.TimeoutExpired(cmd=["sudo", "-n", "python3"], timeout=10)

            def _fake_priv_timeout(pid: int, marker: str, sig_num: int):
                if sig_num == 0:
                    return ("match", None)
                return ("error", timeout_err)

            clock = [0.0]

            def _tick() -> float:
                clock[0] += 10.0
                return clock[0]

            with mock.patch.object(harness, "_inspect_qemu_pid", return_value="match"), mock.patch.object(
                harness.os, "geteuid", return_value=1000
            ), mock.patch.object(
                harness, "_privileged_inspect_or_signal", side_effect=_fake_priv_timeout
            ), mock.patch.object(harness.time, "monotonic", side_effect=_tick), mock.patch.object(
                harness.time, "sleep"
            ):
                with self.assertRaises(harness.QemuStillAliveError) as ctx_to:
                    harness.ensure_qemu_exited(pidfile, marker="initramfs.cpio.gz", use_sudo=True, grace_sec=0.1)
            self.assertEqual(ctx_to.exception.pid, 888888)
            self.assertIs(ctx_to.exception.__cause__, timeout_err)

            # Case 3: Signal command times out, but recheck confirms QEMU exited -> returns cleanly.
            inspect_seq = iter(["match", "match", "match", "not_found", "not_found"])
            with mock.patch.object(
                harness, "_inspect_qemu_pid", side_effect=lambda *a: next(inspect_seq, "not_found")
            ), mock.patch.object(harness.os, "geteuid", return_value=1000), mock.patch.object(
                harness, "_privileged_inspect_or_signal", return_value=("error", timeout_err)
            ), mock.patch.object(harness.time, "monotonic", side_effect=_tick), mock.patch.object(
                harness.time, "sleep"
            ):
                harness.ensure_qemu_exited(pidfile, marker="initramfs.cpio.gz", use_sudo=True, grace_sec=0.1)

            # Case 4: Missing pidfile when exit is unconfirmed raises QemuStillAliveError(pid=None).
            missing_pidfile = root / "missing.pid"
            with self.assertRaises(harness.QemuStillAliveError) as ctx_missing:
                harness.ensure_qemu_exited(
                    missing_pidfile,
                    marker="initramfs.cpio.gz",
                    use_sudo=False,
                    require_confirmed_exit=True,
                )
            self.assertIsNone(ctx_missing.exception.pid)

    def test_vkmark_named_backend_lookup_error_fallback_and_skip(self) -> None:
        gpu_script = harness.build_init_script(
            kmods=["9pnet.ko"],
            mode="vfio",
            nv_modparams=[],
            extra_modules=[],
            vkpeak_args="",
            vkpeak_timeout=60,
            run_vkmark=True,
            vkmark_winsys="auto",
        )
        self.assertIn("Failed to find specified window system", gpu_script)
        start = gpu_script.index('echo "=== SECTION:VKMARK ==="')
        end = gpu_script.index('echo "VKMARK_RC=$VKMARK_RC"') + len('echo "VKMARK_RC=$VKMARK_RC"')
        vkmark_snippet = gpu_script[start:end]

        def _run_vkmark_scenario(fake_vkmark_body: str, fake_timeout_body: str | None = None) -> dict[str, object]:
            with tempfile.TemporaryDirectory() as td:
                root = Path(td)
                fake_vkmark = root / "vkmark"
                fake_vkmark.write_text("#!/bin/sh\n" + fake_vkmark_body + "\n")
                fake_vkmark.chmod(0o755)
                fake_timeout = root / "timeout"
                if fake_timeout_body is None:
                    fake_timeout.write_text("#!/bin/sh\nshift\nexec \"$@\"\n")
                else:
                    fake_timeout.write_text("#!/bin/sh\n" + fake_timeout_body + "\n")
                fake_timeout.chmod(0o755)
                out_tmp = root / "vkmark_out.txt"
                script = (
                    vkmark_snippet.replace("/usr/bin/vkmark", str(fake_vkmark))
                    .replace("/usr/bin/timeout", str(fake_timeout))
                    .replace("/tmp/vkmark_out.txt", str(out_tmp))
                )
                res = subprocess.run(["/bin/sh", "-c", script], text=True, capture_output=True, check=True)
                parsed = harness.parse_vkmark(res.stdout)
                parsed["rc"] = harness.parse_kv_int(res.stdout, "VKMARK_RC")
                return parsed

        # 1. Display-only installation: vkmark 2025.01 rejects headless with named lookup error,
        # auto falls back to display and succeeds.
        display_only = _run_vkmark_scenario(
            'ws=""\n'
            'while [ "$#" -gt 0 ]; do\n'
            '  if [ "$1" = "--winsys" ]; then ws="$2"; shift 2; continue; fi\n'
            '  shift\n'
            'done\n'
            'if [ "$ws" = "headless" ]; then\n'
            '  echo "Error: Failed to find specified window system \'headless\'" >&2\n'
            '  exit 1\n'
            'fi\n'
            'echo "[cube] duration=3: FPS: 1500 FrameTime: 0.667 ms"\n'
            'echo "vkmark Score: 1500"\n'
            'exit 0'
        )
        self.assertEqual(display_only["winsys"], "display")
        self.assertTrue(display_only["supported"])
        self.assertFalse(display_only["unsupported"])
        self.assertEqual(display_only["rc"], 0)

        # 2. Neither backend installed: both print named lookup error -> optional skip recorded.
        neither = _run_vkmark_scenario(
            'ws=""\n'
            'while [ "$#" -gt 0 ]; do\n'
            '  if [ "$1" = "--winsys" ]; then ws="$2"; shift 2; continue; fi\n'
            '  shift\n'
            'done\n'
            'echo "Error: Failed to find specified window system \'$ws\'" >&2\n'
            'exit 1'
        )
        self.assertFalse(neither["supported"])
        self.assertTrue(neither["unsupported"])
        self.assertEqual(neither["rc"], 1)

        # 3. Selected-plugin load failure (dlopen) must NOT be classified as optional skip.
        dlopen_err = _run_vkmark_scenario(
            'echo "Error: dlopen failed for headless.so: cannot open shared object file" >&2\n'
            'exit 1'
        )
        self.assertFalse(dlopen_err["supported"])
        self.assertFalse(dlopen_err["unsupported"])

        # 4. Timeout (rc=124) must NOT be classified as optional skip.
        timed_out = _run_vkmark_scenario("exit 0", fake_timeout_body="exit 124")
        self.assertFalse(timed_out["supported"])
        self.assertFalse(timed_out["unsupported"])
        self.assertEqual(timed_out["rc"], 124)

        # A capabilities message is not a measurement.
        missing = _run_vkmark_scenario(
            'echo "[defaults] MaxFPS: 60 FrameTime: unknown"\n'
            'echo "Error: ExtensionNotPresent" >&2\n'
            'exit 1'
        )
        self.assertTrue(missing["unsupported"])

        # A scene ran before a later extension failure. A missing fallback
        # must not turn that failure into an optional skip, in either order.
        partial = (
            'echo "[vertex] duration=3: FPS: 5.0 FrameTime: 200.0 ms"\n'
            'echo "Error: ExtensionNotPresent" >&2\n'
            'exit 1\n'
        )
        for backend in ("headless", "display"):
            with self.subTest(failed_backend=backend):
                result = _run_vkmark_scenario(
                    f'if [ "$2" = "{backend}" ]; then\n' + partial + 'fi\n'
                    'echo "Error: Failed to find specified window system $2" >&2\n'
                    'exit 1'
                )
                self.assertEqual(result["winsys"], "display")
                self.assertEqual(result["rc"], 1)
                self.assertFalse(result["supported"])
                self.assertFalse(result["unsupported"])

        fallback = _run_vkmark_scenario(
            'if [ "$2" = "headless" ]; then\n' + partial + 'fi\n'
            'echo "Device Name: NVIDIA GeForce RTX 3060"\n'
            'echo "[cube] duration=3: FPS: 1500 FrameTime: 0.667 ms"\n'
            'exit 0'
        )
        self.assertEqual(fallback["winsys"], "display")
        self.assertEqual(fallback["rc"], 0)
        self.assertTrue(fallback["nvidia_renderer"])
        self.assertTrue(fallback["supported"])
        self.assertFalse(fallback["unsupported"])
        self.assertEqual([s["scene"] for s in fallback["scenes"]], ["cube"])

    def test_guest_icd_manifest_translation_keeps_lib_paths_consistent(self) -> None:
        no_gpu_script = harness.build_init_script(
            kmods=["9pnet.ko"],
            mode="no-gpu",
            nv_modparams=[],
            extra_modules=[],
            vkpeak_args="",
            vkpeak_timeout=60,
        )
        # Same EFFECTIVE_ICD_JSON must feed VK_ICD_FILENAMES, VK_DRIVER_FILES, and the ICD probe.
        self.assertIn('export VK_ICD_FILENAMES="$EFFECTIVE_ICD_JSON"', no_gpu_script)
        self.assertIn('export VK_DRIVER_FILES="$EFFECTIVE_ICD_JSON"', no_gpu_script)
        self.assertIn('ICD_JSON="$EFFECTIVE_ICD_JSON"', no_gpu_script)

        # Extract and execute the embedded manifest discovery + compatibility + translation
        # Python snippet: verify that a 32-bit `nvidia_icd.i686.json` is skipped, an x86_64
        # manifest under `/etc/vulkan/icd.d` is selected, and `/lib/...` is translated to `/usr/lib/...`.
        marker_start = "EFFECTIVE_ICD_JSON=$(python3 - /tmp/nvidia_icd.json <<'PYEOF'\n"
        i0 = no_gpu_script.index(marker_start) + len(marker_start)
        i1 = no_gpu_script.index("\nPYEOF\n", i0)
        py_snippet = no_gpu_script[i0:i1]

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            usr_icd_dir = root / "usr_icd"
            etc_icd_dir = root / "etc_icd"
            usr_icd_dir.mkdir()
            etc_icd_dir.mkdir()
            # 32-bit manifest in usr_icd_dir must be skipped via ctypes.CDLL OSError.
            (usr_icd_dir / "nvidia_icd.i686.json").write_text(
                json.dumps({"file_format_version": "1.0.0", "ICD": {"library_path": "/usr/lib32/libGLX_nvidia.so.0"}})
            )
            # 64-bit manifest in etc_icd_dir with /lib path needing /usr/lib translation.
            (etc_icd_dir / "nvidia_icd.x86_64.json").write_text(
                json.dumps({"file_format_version": "1.0.0", "ICD": {"library_path": "/lib/libGLX_nvidia.so.0"}})
            )
            dst_manifest = root / "translated_nvidia_icd.json"
            patched_snippet = py_snippet.replace(
                '("/usr/share/vulkan/icd.d", "/etc/vulkan/icd.d")',
                f"({str(usr_icd_dir)!r}, {str(etc_icd_dir)!r})",
            )
            wrapper = (
                "import ctypes, os, sys\n"
                "_orig_exists = os.path.exists\n"
                "def _fake_exists(p):\n"
                "    if p == '/lib/libGLX_nvidia.so.0': return False\n"
                "    if p == '/usr/lib/libGLX_nvidia.so.0': return True\n"
                "    return _orig_exists(p)\n"
                "os.path.exists = _fake_exists\n"
                "class _FakeLib:\n"
                "    vk_icdGetInstanceProcAddr = object()\n"
                "def _fake_cdll(path):\n"
                "    if 'lib32' in path: raise OSError('wrong ELF class: ELFCLASS32')\n"
                "    if path == '/usr/lib/libGLX_nvidia.so.0': return _FakeLib()\n"
                "    raise OSError('unexpected library ' + path)\n"
                "ctypes.CDLL = _fake_cdll\n"
                + patched_snippet
            )
            res = subprocess.run(
                [sys.executable, "-c", wrapper, str(dst_manifest)],
                text=True,
                capture_output=True,
                check=True,
            )
            self.assertEqual(res.stdout.strip(), str(dst_manifest))
            translated = json.loads(dst_manifest.read_text())
            self.assertEqual(translated["ICD"]["library_path"], "/usr/lib/libGLX_nvidia.so.0")

            # Also verify _stage_host_etc_nvidia_icds copies host /etc manifests into guest /etc/vulkan/icd.d.
            fs = root / "guest_fs"
            staged = harness._stage_host_etc_nvidia_icds(fs, host_etc_icd_dir=etc_icd_dir)
            self.assertEqual([p.name for p in staged], ["nvidia_icd.x86_64.json"])
            self.assertTrue((fs / "etc/vulkan/icd.d/nvidia_icd.x86_64.json").is_file())

            # Verify suffixed manifest (e.g. nvidia_icd.vendor.json) is selected while i686 is skipped.
            (etc_icd_dir / "nvidia_icd.x86_64.json").unlink()
            (etc_icd_dir / "nvidia_icd.vendor.json").write_text(
                json.dumps({"file_format_version": "1.0.0", "ICD": {"library_path": "/usr/lib/libGLX_nvidia.so.0"}})
            )
            dst_vendor = root / "vendor_nvidia_icd.json"
            res_vendor = subprocess.run(
                [sys.executable, "-c", wrapper, str(dst_vendor)],
                text=True,
                capture_output=True,
                check=True,
            )
            self.assertEqual(res_vendor.stdout.strip(), str(etc_icd_dir / "nvidia_icd.vendor.json"))

            # Guest init script must require python3 (no divergent shell fallback).
            self.assertIn('echo "GUEST_PYTHON3_MISSING=1"', no_gpu_script)
            self.assertNotIn("for cand in \\", no_gpu_script)

            # Host prerequisite check fails fast when /usr/bin/python3 is absent or symlinks
            # outside guest-visible /usr (e.g. through /etc/alternatives/python3), while
            # accepting ordinary /usr/bin/python3 -> python3.12 and /usr/bin/python3.12 links.
            empty_usr = root / "empty_usr"
            (empty_usr / "bin").mkdir(parents=True)
            with self.assertRaises(RuntimeError) as ctx_py:
                harness.require_guest_python3(empty_usr)
            self.assertIn("python3", str(ctx_py.exception))

            # Symlink escaping guest /usr via /etc/alternatives must be rejected even if host target exists.
            fake_etc = root / "fake_etc_alt_python3"
            fake_etc.write_text("#!/bin/sh\n")
            fake_etc.chmod(0o755)
            (empty_usr / "bin/python3").symlink_to(fake_etc)
            with self.assertRaises(RuntimeError) as ctx_alt:
                harness.require_guest_python3(empty_usr)
            self.assertIn("alternatives", str(ctx_alt.exception))
            (empty_usr / "bin/python3").unlink()

            # Relative symlink escaping above /usr (../../...) must also be rejected.
            (empty_usr / "bin/python3").symlink_to("../../fake_etc_alt_python3")
            with self.assertRaises(RuntimeError):
                harness.require_guest_python3(empty_usr)
            (empty_usr / "bin/python3").unlink()

            # Ordinary relative symlink inside /usr (python3 -> python3.12) is accepted.
            fake_py312 = empty_usr / "bin/python3.12"
            fake_py312.write_text("#!/bin/sh\n")
            fake_py312.chmod(0o755)
            (empty_usr / "bin/python3").symlink_to("python3.12")
            self.assertEqual(harness.require_guest_python3(empty_usr), fake_py312.resolve())

            # Non-directory intermediate components (file/../file, file/., file/) must be rejected.
            for bad_target in ("python3.12/../python3.12", "python3.12/.", "python3.12/"):
                (empty_usr / "bin/python3").unlink()
                (empty_usr / "bin/python3").symlink_to(bad_target)
                with self.assertRaises(RuntimeError):
                    harness.require_guest_python3(empty_usr)

            # Absolute guest-/usr symlink (/usr/bin/python3.12) is also accepted.
            (empty_usr / "bin/python3").unlink()
            (empty_usr / "bin/python3").symlink_to("/usr/bin/python3.12")
            self.assertEqual(harness.require_guest_python3(empty_usr), fake_py312.resolve())

    def test_embedded_helpers_future_annotations_and_no_numeric_pid_kill_fallback(self) -> None:
        self.assertTrue(
            harness._LOCK_HOLD_SUPERVISOR_CODE.lstrip().startswith("from __future__ import annotations")
        )
        self.assertTrue(
            harness._PRIVILEGED_CHECK_AND_SIGNAL_CODE.lstrip().startswith("from __future__ import annotations")
        )
        self.assertNotIn("os.kill(pid, sig_num)", harness._PRIVILEGED_CHECK_AND_SIGNAL_CODE)
        self.assertIn('print("UNAVAILABLE")', harness._PRIVILEGED_CHECK_AND_SIGNAL_CODE)

        # When pidfd_open is unavailable locally, _verified_local_signal must return "unavailable"
        # without calling numeric-PID os.kill(), and ensure_qemu_exited must raise QemuStillAliveError.
        with tempfile.TemporaryDirectory() as td:
            pidfile = Path(td) / "qemu.pid"
            pidfile.write_text("777777\n")
            kill_calls: list[tuple[int, int]] = []

            def _forbidden_kill(pid: int, sig: int) -> None:
                kill_calls.append((pid, int(sig)))

            clock = [0.0]

            def _tick() -> float:
                clock[0] += 10.0
                return clock[0]

            with mock.patch.object(harness, "_inspect_qemu_pid", return_value="match"), mock.patch.object(
                harness.os, "pidfd_open", side_effect=OSError("ENOSYS"), create=True
            ), mock.patch.object(harness.os, "kill", side_effect=_forbidden_kill), mock.patch.object(
                harness.time, "monotonic", side_effect=_tick
            ), mock.patch.object(harness.time, "sleep"):
                with self.assertRaises(harness.QemuStillAliveError) as ctx:
                    harness.ensure_qemu_exited(pidfile, marker="initramfs.cpio.gz", use_sudo=False, grace_sec=0.1)
            self.assertEqual(kill_calls, [])
            self.assertEqual(ctx.exception.pid, 777777)
            self.assertIsInstance(ctx.exception.__cause__, RuntimeError)
            self.assertIn("refusing numeric-PID kill", str(ctx.exception.__cause__))

    def test_init_script_conditional_icd_exports_and_default_vkmark_winsys_dir(self) -> None:
        gpu_script = harness.build_init_script(
            kmods=["9pnet.ko"],
            mode="vfio",
            nv_modparams=[],
            extra_modules=[],
            vkpeak_args="",
            vkpeak_timeout=60,
            run_vkmark=True,
        )
        self.assertIn('if [ -r "$EFFECTIVE_ICD_JSON" ]; then\n    export VK_ICD_FILENAMES="$EFFECTIVE_ICD_JSON"', gpu_script)
        self.assertNotIn("--winsys-dir /usr/lib/vkmark", gpu_script)
        self.assertIn('/usr/bin/vkmark --winsys "$ws"', gpu_script)

        no_gpu_script = harness.build_init_script(
            kmods=["9pnet.ko"],
            mode="no-gpu",
            nv_modparams=[],
            extra_modules=[],
            vkpeak_args="",
            vkpeak_timeout=60,
        )
        self.assertIn("/usr/lib/x86_64-linux-gnu/vkmark", no_gpu_script)
        # Multiarch NVIDIA ICD manifests (e.g. nvidia_icd.x86_64.json) are discovered before
        # translation and matched dynamically by basename in the no-GPU loader check.
        self.assertIn('"nvidia_icd.*.json"', no_gpu_script)
        self.assertIn('ICD_BASENAME=$(basename "$EFFECTIVE_ICD_JSON"', no_gpu_script)
        self.assertIn('grep -Fq "$ICD_BASENAME" /tmp/vkpeak_nogpu.txt', no_gpu_script)

    def test_vfio_lock_dir_uses_fchown_not_pathname_chown(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            fresh_dir = root / "sudo_created_locks"
            fchown_calls: list[tuple[int, int, int]] = []
            real_fstat = os.fstat

            def _fake_fstat(fd: int) -> os.stat_result:
                st = real_fstat(fd)
                # Simulate root ownership (uid=0) on parent and created dir while running unprivileged.
                return os.stat_result((st.st_mode, st.st_ino, st.st_dev, st.st_nlink, 0, 0, st.st_size, st.st_atime, st.st_mtime, st.st_ctime))

            with mock.patch.object(harness.os, "geteuid", return_value=0), mock.patch.dict(
                os.environ, {"SUDO_UID": "1000", "SUDO_GID": "1000"}, clear=False
            ), mock.patch.object(harness.os, "fstat", side_effect=_fake_fstat), mock.patch.object(
                harness.os, "chown", side_effect=AssertionError("pathname os.chown must not be used")
            ), mock.patch.object(
                harness.os, "fchown", side_effect=lambda fd, uid, gid: fchown_calls.append((fd, uid, gid))
            ):
                with harness.acquire_vfio_group_lock(65, lock_dir=fresh_dir):
                    pass
            self.assertEqual(len(fchown_calls), 1)
            self.assertEqual(fchown_calls[0][1:], (1000, 1000))

    def test_pre_exec_launch_failure_preserves_oserror_and_releases_vfio_lock(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            vkpeak_dir = root / "vkpeak"
            vkpeak_dir.mkdir()
            vkpeak_bin = vkpeak_dir / "vkpeak"
            vkpeak_bin.write_bytes(b"#!/bin/sh\n")
            vkpeak_bin.chmod(0o755)
            fake_kernel = root / "vmlinuz"
            fake_kernel.write_bytes(b"K")
            runs_dir = root / "runs"

            def _fake_build_initramfs(out_dir: Path, kver: str, init_script: str, staged_kmods_dir=None) -> Path:
                p = out_dir / "initramfs.cpio.gz"
                p.write_bytes(b"G")
                return p

            real_popen = subprocess.Popen

            def _pre_exec_fail_popen(cmd, *args, **kwargs):
                if isinstance(cmd, list) and "qemu-system-x86_64" in cmd:
                    raise FileNotFoundError(2, "No such file or directory", "qemu-system-x86_64")
                return real_popen(cmd, *args, **kwargs)

            with mock.patch.object(harness, "OUT_BASE", runs_dir), mock.patch.object(
                harness, "find_kernel", return_value=(fake_kernel, "6.18.0-test")
            ), mock.patch.object(harness, "collect_9p_kmods", return_value=[]), mock.patch.object(
                harness, "build_initramfs", side_effect=_fake_build_initramfs
            ), mock.patch.object(
                harness, "resolve_vfio_group", return_value=77
            ), mock.patch.object(
                harness, "ensure_vfio_bound", return_value=77
            ), mock.patch.object(
                harness.os, "access", return_value=True
            ), mock.patch.object(
                harness.subprocess,
                "Popen",
                side_effect=_pre_exec_fail_popen,
            ), mock.patch.object(
                sys,
                "argv",
                [
                    "run_vgpu_vkpeak.py",
                    "--vfio-bdf",
                    "0000:01:00.4",
                    "--vkpeak-dir",
                    str(vkpeak_dir),
                ],
            ):
                with self.assertRaises(FileNotFoundError):
                    harness.main()

            # VFIO group 77 lock must be released cleanly (no standby supervisor holding it).
            with harness.acquire_vfio_group_lock(77, lock_dir=runs_dir / ".locks"):
                pass

    def test_post_launch_oserror_retains_vfio_lock_and_gpu_verdict_rejects_software_icd(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            vkpeak_dir = root / "vkpeak"
            vkpeak_dir.mkdir()
            vkpeak_bin = vkpeak_dir / "vkpeak"
            vkpeak_bin.write_bytes(b"#!/bin/sh\n")
            vkpeak_bin.chmod(0o755)
            fake_kernel = root / "vmlinuz"
            fake_kernel.write_bytes(b"K")
            runs_dir = root / "runs"

            def _fake_build_initramfs(out_dir: Path, kver: str, init_script: str, staged_kmods_dir=None) -> Path:
                p = out_dir / "initramfs.cpio.gz"
                p.write_bytes(b"G")
                return p

            real_popen = subprocess.Popen

            # 1. Post-launch TimeoutExpired + PermissionError on proc.kill() with missing pidfile
            #    must NOT treat the failure as pre-exec: ensure_qemu_exited must run and raise
            #    QemuStillAliveError, handing the VFIO reservation to the standby supervisor.
            class _TimeoutKillEpermPopen:
                stdout = None
                stderr = None
                returncode = None

                def communicate(self, timeout=None):
                    raise subprocess.TimeoutExpired(cmd=["sudo", "qemu-system-x86_64"], timeout=10)

                def kill(self):
                    raise PermissionError("cannot kill sudo child")

            def _post_launch_fail_popen(cmd, *args, **kwargs):
                if isinstance(cmd, list) and "qemu-system-x86_64" in cmd:
                    return _TimeoutKillEpermPopen()
                return real_popen(cmd, *args, **kwargs)

            transferred: list[tuple[int | None, str]] = []
            orig_transfer = harness.VfioGroupReservation.transfer_to_supervisor

            def _record_transfer(self_res, pid, marker, pidfile=None, use_sudo=False):
                transferred.append((pid, marker))
                # Do not actually leave a long-lived background process holding lock in unit test.
                return None

            with mock.patch.object(harness, "OUT_BASE", runs_dir), mock.patch.object(
                harness, "find_kernel", return_value=(fake_kernel, "6.18.0-test")
            ), mock.patch.object(harness, "collect_9p_kmods", return_value=[]), mock.patch.object(
                harness, "build_initramfs", side_effect=_fake_build_initramfs
            ), mock.patch.object(
                harness, "resolve_vfio_group", return_value=78
            ), mock.patch.object(
                harness, "ensure_vfio_bound", return_value=78
            ), mock.patch.object(
                harness.os, "access", return_value=True
            ), mock.patch.object(
                harness.subprocess,
                "Popen",
                side_effect=_post_launch_fail_popen,
            ), mock.patch.object(
                harness.VfioGroupReservation,
                "transfer_to_supervisor",
                _record_transfer,
            ), mock.patch.object(
                sys,
                "argv",
                [
                    "run_vgpu_vkpeak.py",
                    "--vfio-bdf",
                    "0000:01:00.4",
                    "--vkpeak-dir",
                    str(vkpeak_dir),
                ],
            ):
                with self.assertRaises(harness.QemuStillAliveError):
                    harness.main()
            self.assertEqual(len(transferred), 1)
            self.assertIsNone(transferred[0][0])
            _ = orig_transfer

            # 2. GPU mode must fail (`passed=False`, rc=1) when Vulkan ran on software llvmpipe
            #    or when NVIDIA_ICD_MISSING=1 even though vulkaninfo and vkpeak exited 0.
            sw_serial = """
NVIDIA_ICD_JSON=
NVIDIA_ICD_MISSING=1
VGPU_VKPEAK_BOOT_OK
KVM_CPUID_VISIBLE=1
MODPROBE_NVIDIA_RC=0
NVIDIA_SMI_RC=0
=== SECTION:VULKANINFO ===
deviceName = llvmpipe (LLVM 19.1.7, 256 bits)
VULKANINFO_RC=0
=== SECTION:VKPEAK ===
device = llvmpipe (LLVM 19.1.7, 256 bits)
fp32-scalar = 100.0 GFLOPS
VKPEAK_RC=0
=== SECTION:UNLOAD ===
RMMOD_NVIDIA_RC=0
VGPU_VKPEAK_GPU_DONE modprobe_rc=0 nvidia_smi_rc=0 vulkaninfo_rc=0 vkpeak_rc=0
"""
            json_out = root / "sw_out.json"
            log_out = root / "sw_out.log"

            class _SwIcdPopen:
                stdout = None
                stderr = None
                returncode = 0

                def communicate(self, timeout=None):
                    return (sw_serial, "")

                def kill(self):
                    pass

            def _sw_popen(cmd, *args, **kwargs):
                if isinstance(cmd, list) and "qemu-system-x86_64" in cmd:
                    return _SwIcdPopen()
                return real_popen(cmd, *args, **kwargs)

            with mock.patch.object(harness, "OUT_BASE", runs_dir), mock.patch.object(
                harness, "find_kernel", return_value=(fake_kernel, "6.18.0-test")
            ), mock.patch.object(harness, "collect_9p_kmods", return_value=[]), mock.patch.object(
                harness, "build_initramfs", side_effect=_fake_build_initramfs
            ), mock.patch.object(
                harness, "resolve_vfio_group", return_value=79
            ), mock.patch.object(
                harness, "ensure_vfio_bound", return_value=79
            ), mock.patch.object(
                harness.os, "access", return_value=True
            ), mock.patch.object(
                harness.subprocess,
                "Popen",
                side_effect=_sw_popen,
            ), mock.patch.object(
                sys,
                "argv",
                [
                    "run_vgpu_vkpeak.py",
                    "--vfio-bdf",
                    "0000:01:00.4",
                    "--vkpeak-dir",
                    str(vkpeak_dir),
                    "--json-out",
                    str(json_out),
                    "--log-out",
                    str(log_out),
                ],
            ):
                with redirect_stdout(io.StringIO()):
                    rc = harness.main()
            self.assertEqual(rc, 1)
            report = json.loads(json_out.read_text())
            self.assertFalse(report["vulkan_nvidia_ok"])
            self.assertFalse(report["passed"])

            # 3. Timeout followed by successful post-kill communicate() must NOT duplicate early lines.
            json_to = root / "to_out.json"
            log_to = root / "to_out.log"

            class _TimeoutThenDrainPopen:
                stdout = None
                stderr = None
                returncode = -9

                def __init__(self) -> None:
                    self.calls = 0

                def communicate(self, timeout=None):
                    self.calls += 1
                    if self.calls == 1:
                        raise subprocess.TimeoutExpired(
                            cmd=["qemu-system-x86_64"],
                            timeout=10,
                            output="EARLY_SERIAL_LINE\n",
                            stderr="",
                        )
                    return ("EARLY_SERIAL_LINE\nLATE_TAIL_LINE\n", "")

                def kill(self):
                    pass

            def _to_popen(cmd, *args, **kwargs):
                if isinstance(cmd, list) and "qemu-system-x86_64" in cmd:
                    return _TimeoutThenDrainPopen()
                return real_popen(cmd, *args, **kwargs)

            with mock.patch.object(harness, "OUT_BASE", runs_dir), mock.patch.object(
                harness, "find_kernel", return_value=(fake_kernel, "6.18.0-test")
            ), mock.patch.object(harness, "collect_9p_kmods", return_value=[]), mock.patch.object(
                harness, "build_initramfs", side_effect=_fake_build_initramfs
            ), mock.patch.object(
                harness, "ensure_qemu_exited"
            ), mock.patch.object(
                harness.subprocess,
                "Popen",
                side_effect=_to_popen,
            ), mock.patch.object(
                sys,
                "argv",
                [
                    "run_vgpu_vkpeak.py",
                    "--no-gpu",
                    "--vkpeak-dir",
                    str(vkpeak_dir),
                    "--json-out",
                    str(json_to),
                    "--log-out",
                    str(log_to),
                ],
            ):
                with redirect_stdout(io.StringIO()):
                    rc_to = harness.main()
            self.assertEqual(rc_to, 1)
            logged = log_to.read_text()
            self.assertEqual(logged.count("EARLY_SERIAL_LINE"), 1)
            self.assertIn("LATE_TAIL_LINE", logged)


if __name__ == "__main__":
    unittest.main()
