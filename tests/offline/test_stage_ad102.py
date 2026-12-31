"""Run the installer's AD102 firmware stage against a synthetic package and PCI tree."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

if __package__:
    from .test_extract_gsp_boot_ucode import ROOT, _make_elf64, _make_full_chip_entries
else:
    from test_extract_gsp_boot_ucode import ROOT, _make_elf64, _make_full_chip_entries


SUBPROCESS_TIMEOUT = 60


class StageAdaTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.bdf = "0000:01:00.0"
        device = self.root / "pci" / self.bdf
        device.mkdir(parents=True)
        for name, value in (("vendor", "0x10de"), ("class", "0x030000"), ("device", "0x2684")):
            (device / name).write_text(value)
        self.obj = self.root / "src/nvidia-open-580.178.04/kernel-open/nvidia/nv-kernel.o_binary"
        self.obj.parent.mkdir(parents=True)
        self.obj.write_bytes(_make_elf64(_make_full_chip_entries(["ad102"])))
        self.dest = self.root / "firmware/nvidia/ad102/gsp"
        self.config = self.root / "kernel.config"
        self.config.write_text("CONFIG_FW_LOADER_COMPRESS_ZSTD=y\nCONFIG_FW_LOADER_COMPRESS_XZ=y\n")
        self.parts = ("bootloader", "booter_load", "booter_unload", "scrubber")

    def stage(self, args="pci_target=*", cwd=ROOT, **extra):
        # Drop sudo only for the helper's file installation inside the temporary root.
        return subprocess.run(
            ["bash", "-eu", "-o", "pipefail", "-c",
             'source tools/stage_ad102_firmware.sh; sudo() { command "$@"; }; '
             'stage_ad102_firmware "$1/pci" "$1/src" "$1/firmware" "$2" "$1/share"', "stage", self.root, args],
            env={**os.environ, "GSP_RM_OBJECT": "", "NV_RS_KERNEL_CONFIG": str(self.config), **extra},
            cwd=cwd, text=True, capture_output=True, check=False, timeout=SUBPROCESS_TIMEOUT,
        )

    def test_stage_and_preserve_packaged_files(self):
        result = self.stage("pci_target=0000:03:00.0," + self.bdf)
        self.assertEqual(result.returncode, 0, result.stderr)
        expected = {part + "-580.bin" for part in self.parts}
        self.assertEqual({p.name for p in self.dest.iterdir()}, expected)
        reference = self.root / "reference"
        subprocess.run(["python3", "tools/extract_gsp_boot_ucode.py", "--chip", "ad102",
                        "--rm-object", self.obj, "--out-dir", reference], check=True,
                       cwd=ROOT, capture_output=True, timeout=SUBPROCESS_TIMEOUT)
        for name in expected:
            self.assertEqual((self.dest / name).read_bytes(), (reference / "ad102/gsp" / name).read_bytes())
        (self.dest / "bootloader-580.bin").write_bytes(b"distribution file")
        (self.dest / "scrubber-580.bin").unlink()
        (self.dest / "scrubber-580.bin.zst").write_bytes(b"compressed distribution file")
        (self.dest / "booter_load-580.bin").unlink()
        self.assertEqual(self.stage().returncode, 0)
        self.assertEqual((self.dest / "bootloader-580.bin").read_bytes(), b"distribution file")
        self.assertFalse((self.dest / "scrubber-580.bin").exists())
        self.assertTrue((self.dest / "booter_load-580.bin").is_file())
        self.obj.unlink()
        self.assertEqual(self.stage().returncode, 0)

    @unittest.skipUnless(os.geteuid() == 0, "requires a root-run installer fixture")
    def test_root_install_parses_as_unprivileged_user(self):
        tools = self.root / "tools"
        tools.mkdir()
        (tools / "stage_ad102_firmware.sh").write_bytes((ROOT / "tools/stage_ad102_firmware.sh").read_bytes())
        # Insert an effective-ID assertion immediately before the real parser entry point.
        source = (ROOT / "tools/extract_gsp_boot_ucode.py").read_text()
        entry = 'if __name__ == "__main__":'
        self.assertIn(entry, source)
        (tools / "extract_gsp_boot_ucode.py").write_text(source.replace(
            entry, 'assert os.geteuid() != 0 and os.getegid() != 0\n' + entry
        ))
        result = self.stage(cwd=self.root)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((self.dest / "bootloader-580.bin").is_file())
        # The same holds when the object comes out of an akmod archive: tar and the parser both run unprivileged.
        self.good = self.obj.read_bytes()
        self.obj.unlink()
        (self.dest / "bootloader-580.bin").unlink()
        self.pack()
        # A tar ahead of the real one in PATH that refuses to run as root and records who ran it.
        real_tar, shim = shutil.which("tar"), self.root / "shim"
        shim.mkdir()
        (shim / "tar").write_text(f'#!/bin/sh\n[ "$(id -u)" != 0 ] && [ "$(id -g)" != 0 ] || exit 97\n'
                                  f'id -u > "$TMPDIR/tar-ran-as"\nexec {real_tar} "$@"\n')
        (shim / "tar").chmod(0o755)
        seen = self.root / "seen"
        seen.mkdir()
        seen.chmod(0o1777)
        result = self.stage(cwd=self.root, PATH=f"{shim}:{os.environ['PATH']}", TMPDIR=str(seen))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((self.dest / "bootloader-580.bin").is_file())
        self.assertNotEqual((seen / "tar-ran-as").read_text().strip(), "0")

    def test_compressed_firmware_requires_kernel_support(self):
        self.obj.unlink()
        cases = (
            ("no-compression-zst", "# CONFIG_FW_LOADER_COMPRESS is not set\n", ".zst"),
            ("no-compression-xz", "# CONFIG_FW_LOADER_COMPRESS is not set\n", ".xz"),
            ("zstd-only-xz", "CONFIG_FW_LOADER_COMPRESS_ZSTD=y\n", ".xz"),
            ("xz-only-zst", "CONFIG_FW_LOADER_COMPRESS_XZ=y\n", ".zst"),
        )
        for name, config_text, suffix in cases:
            with self.subTest(name):
                self.dest.mkdir(parents=True, exist_ok=True)
                for old in self.dest.iterdir():
                    old.unlink()
                for part in self.parts:
                    (self.dest / (part + "-580.bin" + suffix)).write_bytes(b"compressed distribution file")
                config = self.root / (name + ".config")
                config.write_text(config_text)
                result = self.stage(NV_RS_KERNEL_CONFIG=str(config))
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("Missing Ada firmware", result.stderr)
                for part in self.parts:
                    self.assertFalse((self.dest / (part + "-580.bin")).exists())

    def test_unreadable_kernel_config_override_fails(self):
        self.obj.unlink()
        result = self.stage(NV_RS_KERNEL_CONFIG=str(self.root / "missing.config"))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("NV_RS_KERNEL_CONFIG is not a readable file", result.stderr)

    def test_empty_kernel_config_override_fails(self):
        self.obj.unlink()
        empty = self.root / "empty.config"
        empty.write_text("")
        result = self.stage(NV_RS_KERNEL_CONFIG=str(empty))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("NV_RS_KERNEL_CONFIG is empty", result.stderr)

    def test_alternate_packaged_firmware_needs_no_object(self):
        self.obj.unlink()
        for part in self.parts:
            directory = "sec2" if part == "scrubber" else "gsp"
            path = self.root / "firmware/updates/test-release/nvidia/ad102" / directory
            path.mkdir(parents=True, exist_ok=True)
            (path / (part + "-580.bin.xz")).write_bytes(b"distribution package")
        result = self.stage(KREL="test-release")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(self.dest.exists())

    def pack(self, member="kernel-open/nvidia/nv-kernel.o_binary", content=None, arch="x86_64"):
        """An RPM Fusion style akmod source archive under the fixture's share directory."""
        tree = self.root / "packed-tree"
        (tree / member).parent.mkdir(parents=True, exist_ok=True)
        (tree / member).write_bytes(self.good if content is None else content)
        archive = self.root / f"share/nvidia-kmod-580.178.04/nvidia-kmod-580.178.04-{arch}.tar.xz"
        archive.parent.mkdir(parents=True, exist_ok=True)
        os.chmod(self.root, 0o755)  # like /usr/share: a root-run install reads the archive as an unprivileged user
        subprocess.run(["tar", "-cJf", archive, "-C", tree, member], check=True, timeout=SUBPROCESS_TIMEOUT)
        return archive

    def staged(self):
        return {p.name: p.read_bytes() for p in self.dest.iterdir()} if self.dest.exists() else {}

    def test_object_packed_in_an_akmod_archive_is_used_when_no_directory_has_it(self):
        self.good = self.obj.read_bytes()
        self.assertEqual(self.stage().returncode, 0)
        from_directory = self.staged()
        self.assertEqual(set(from_directory), {part + "-580.bin" for part in self.parts})
        for name in from_directory:
            (self.dest / name).unlink()
        self.obj.unlink()
        self.pack()
        result = self.stage()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.staged(), from_directory)  # the same bytes as from the unpacked package

    def test_an_unusable_object_in_one_archive_does_not_hide_a_usable_one_in_the_next(self):
        self.good = self.obj.read_bytes()
        self.assertEqual(self.stage().returncode, 0)
        from_directory = self.staged()
        for name in from_directory:
            (self.dest / name).unlink()
        self.obj.unlink()
        self.pack(content=_make_elf64({"unrelated": b"test"}), arch="aarch64")  # sorts first, cannot be parsed
        self.pack()
        result = self.stage()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.staged(), from_directory)

    def test_an_archive_member_that_is_a_link_is_not_followed(self):
        elsewhere = self.root / "elsewhere.o"
        self.obj.rename(elsewhere)  # a good object, but not one the archive may name
        member = "kernel-open/nvidia/nv-kernel.o_binary"
        tree = self.root / "link-tree"
        (tree / member).parent.mkdir(parents=True)
        (tree / member).symlink_to(elsewhere)
        archive = self.root / "share/nvidia-kmod-580.178.04/nvidia-kmod-580.178.04-x86_64.tar.xz"
        archive.parent.mkdir(parents=True)
        os.chmod(self.root, 0o755)
        subprocess.run(["tar", "-cJf", archive, "-C", tree, member], check=True, timeout=SUBPROCESS_TIMEOUT)
        result = self.stage()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Missing Ada firmware", result.stderr)
        self.assertFalse(self.dest.exists())

    def test_a_broken_archive_does_not_disturb_a_host_with_the_unpacked_object(self):
        self.good = _make_elf64({"unrelated": b"test"})  # the archive's object cannot be parsed
        self.pack()
        result = self.stage()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(set(self.staged()), {part + "-580.bin" for part in self.parts})

    def test_an_archive_without_a_usable_object_is_reported_like_a_missing_one(self):
        self.obj.unlink()
        good = self.good = _make_elf64(_make_full_chip_entries(["ad102"]))
        for make in (lambda: self.pack(member="kernel/nvidia/nv-kernel.o_binary"),  # a good object, but not the open one
                     lambda: self.pack(content=_make_elf64({"unrelated": b"test"})),  # the member, but stripped
                     lambda: self.pack().write_bytes(b"not xz")):  # not an archive at all
            make()
            self.good = good
            result = self.stage()
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("kernel-open/nvidia/nv-kernel.o_binary", result.stderr)
            self.assertFalse(self.dest.exists())

    def test_missing_and_stripped_object(self):
        self.obj.write_bytes(_make_elf64({"unrelated": b"test"}))
        for _ in range(2):
            result = self.stage()
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("kernel-open/nvidia/nv-kernel.o_binary", result.stderr)
            self.assertFalse(self.dest.exists())
            self.obj.unlink(missing_ok=True)

    def test_unselected_ada_and_non_gpu_function(self):
        self.obj.unlink()
        for args in ("pci_target=0000:02:00.0", "pci_target=", "ga10x_gsp=0", "ga10x-gsp=off",
                     "pci-target=0000:02:00.0", "runtime_engines=0",
                     "bringup=0 runtime_engines=0", "runtime_engines=1\npci_target=0000:02:00.0"):
            self.assertEqual(self.stage(args).returncode, 0, args)
        self.assertNotEqual(self.stage("bringup=1 runtime_engines=0").returncode, 0)
        (self.root / "pci" / self.bdf / "class").write_text("0x040300")
        self.assertEqual(self.stage().returncode, 0)
        self.assertFalse(self.dest.exists())



if __name__ == "__main__":
    unittest.main()
