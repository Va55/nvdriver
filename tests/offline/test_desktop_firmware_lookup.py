"""fw_file_exists in tools/desktop_release.sh: the directories request_firmware searches, firmware_class.path first
(drivers/base/firmware_loader/main.c, fw_path). Reads only files, so no sandbox is needed."""
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
KVER = "6.11.0-9-generic"
NAME = "nvidia/ad102/gsp/scrubber-580.bin"


def found(files, custom=None, config=""):
    """Whether fw_file_exists finds NAME with FILES (paths relative to the firmware root) installed and, with
    CUSTOM, firmware_class.path set to a directory holding CUSTOM (a name relative to it, e.g. NAME or NAME.zst).
    CONFIG is the target kernel's configuration text (NV_RS_KERNEL_CONFIG)."""
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        root = work / "firmware"
        root.mkdir()
        for relative in files:
            (root / relative).parent.mkdir(parents=True, exist_ok=True)
            (root / relative).touch()
        param = work / "path"
        param.write_text("")
        if custom is not None:
            (work / "custom" / custom).parent.mkdir(parents=True)
            (work / "custom" / custom).touch()
            param.write_text(str(work / "custom") + "\n")
        (work / "config").write_text("# kernel configuration\n" + config)
        result = subprocess.run(
            ["bash", "-c", '. "$1"; NV_RS_FIRMWARE_DIR="$2" NV_RS_FW_PATH_PARAM="$3" NV_RS_KERNEL_CONFIG="$4" '
             'fw_file_exists "$5" "$6"',
             "found", str(ROOT / "tools/desktop_release.sh"), str(root), str(param), str(work / "config"), KVER, NAME],
            check=False, capture_output=True, text=True, timeout=10)
        if result.returncode not in (0, 1):
            raise AssertionError(result.stderr)
        return result.returncode == 0


class FirmwareLookupTests(unittest.TestCase):
    def test_the_standard_tree(self):
        for relative in (f"updates/{KVER}/{NAME}", f"updates/{NAME}", f"{KVER}/{NAME}", NAME):
            with self.subTest(relative=relative):
                self.assertTrue(found([relative]))
        self.assertFalse(found([]))
        self.assertFalse(found([f"6.8.0-45-generic/{NAME}"]))

    def test_firmware_class_path_is_searched_too(self):
        # A firmware set only in the kernel's configured custom directory is found; the standard tree still counts.
        self.assertTrue(found([], custom=NAME))
        self.assertTrue(found([NAME], custom=None))

    def test_a_compressed_file_counts_only_when_the_kernel_decompresses_it(self):
        # As nv_rs_firmware_installed in kernel-open/nvidia/ga10x_adapter.c: .zst with FW_LOADER_COMPRESS_ZSTD, .xz
        # with FW_LOADER_COMPRESS_XZ (or FW_LOADER_COMPRESS before 5.19); without the option only the file itself.
        zstd = "CONFIG_FW_LOADER_COMPRESS=y\nCONFIG_FW_LOADER_COMPRESS_ZSTD=y\n"
        xz = "CONFIG_FW_LOADER_COMPRESS=y\nCONFIG_FW_LOADER_COMPRESS_XZ=y\n"
        for directory in (f"updates/{KVER}/", "updates/", f"{KVER}/", ""):
            with self.subTest(directory=directory):
                self.assertFalse(found([directory + NAME + ".zst"]))
                self.assertFalse(found([directory + NAME + ".zst"], config=xz))
                self.assertTrue(found([directory + NAME + ".zst"], config=zstd))
                self.assertFalse(found([directory + NAME + ".xz"], config=zstd))
                self.assertTrue(found([directory + NAME + ".xz"], config=xz))
        # the custom directory follows the same rule
        self.assertFalse(found([], custom=NAME + ".zst"))
        self.assertTrue(found([], custom=NAME + ".zst", config=zstd))
        # an uncompressed file needs no option
        self.assertTrue(found([NAME], config=""))


# what nvidia_rs.ko states (`modinfo -F nv_rs_profile_chips`, `nv_rs_profile_gb20x_fw`): the generated header's lines
HEADER = (ROOT / "kernel-open/nvidia/nv-rs-profiles.h").read_text()
CHIPS = re.search(r'NV_RS_PROFILE_CHIPS "(.*)"', HEADER).group(1)
GB20X_FW = re.search(r'NV_RS_PROFILE_GB20X_FW "(.*)"', HEADER).group(1)


def modinfo(chips=CHIPS, gb20x_fw=GB20X_FW):
    """A shell `modinfo` for a core.ko that states CHIPS and GB20X_FW."""
    return (f'modinfo() {{ case "$*" in "-F nv_rs_profile_chips core.ko") echo "{chips}" ;; '
            f'"-F nv_rs_profile_gb20x_fw core.ko") echo "{gb20x_fw}" ;; *) return 1 ;; esac; }}; ')


class UnknownCompressionTests(unittest.TestCase):
    def lookup(self, files, compression=None):
        """(status, stderr) of fw_file_exists for NAME with FILES installed and no kernel configuration readable;
        COMPRESSION is NV_RS_FW_COMPRESSION (None: unset)."""
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            for relative in files:
                (work / "firmware" / relative).parent.mkdir(parents=True, exist_ok=True)
                (work / "firmware" / relative).touch()
            (work / "firmware").mkdir(exist_ok=True)
            env = 'NV_RS_FIRMWARE_DIR="$2" NV_RS_FW_CLASS_PATH="" NV_RS_KERNEL_CONFIG="$3/none" '
            if compression is not None:
                env += f'NV_RS_FW_COMPRESSION="{compression}" '
            result = subprocess.run(["bash", "-c", '. "$1"; ' + env + 'fw_file_exists "$4" "$5"', "x",
                                     str(ROOT / "tools/desktop_release.sh"), str(work / "firmware"), tmp,
                                     "0.0.0-no-such-kernel", NAME], check=False, capture_output=True, text=True, timeout=10)
            return result.returncode, result.stderr

    def test_unknown_support_is_not_reported_as_missing(self):
        # only a compressed file and no configuration: refused, but said so (status 2), not "missing" (1)
        rc, err = self.lookup([NAME + ".zst"])
        self.assertEqual(rc, 2)
        self.assertIn("NV_RS_FW_COMPRESSION=zst", err)
        self.assertIn("CONFIG_FW_LOADER_COMPRESS_ZSTD", err)
        self.assertEqual(self.lookup([])[0], 1)
        # an uncompressed file needs no configuration
        self.assertEqual(self.lookup([NAME])[0], 0)
        # the operator's statement replaces the configuration
        self.assertEqual(self.lookup([NAME + ".zst"], "zst")[0], 0)
        self.assertEqual(self.lookup([NAME + ".zst"], "xz")[0], 1)


class FirmwareDiagnosticsTests(unittest.TestCase):
    """The callers keep fw_file_exists' distinction: a firmware present only compressed, with unknown support, is
    reported as such in their final message, not as missing."""

    def run_checks(self, files, script):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            (work / "firmware").mkdir()
            for relative in files:
                (work / "firmware" / relative).parent.mkdir(parents=True, exist_ok=True)
                (work / "firmware" / relative).touch()
            (work / "pci/0000:01:00.0").mkdir(parents=True)
            (work / "pci/0000:01:00.0/device").write_text("0x2684\n")
            return subprocess.run(
                ["bash", "-c", '. "$1"; export NV_RS_FIRMWARE_DIR="$2/firmware" NV_RS_FW_CLASS_PATH="" '
                 'NV_RS_KERNEL_CONFIG="$2/none" NV_RS_PCI_SYSFS="$2/pci"; ' + script, "x",
                 str(ROOT / "tools/desktop_release.sh"), tmp], check=False, capture_output=True, text=True, timeout=10)

    def test_release_firmware(self):
        result = self.run_checks(["nvidia/615.71.09/gsp_ga10x.bin.zst"],
                                 'nv_rs_release_fw_missing 0.0.0-x 615 615.71.09')
        self.assertIn("nvidia/615.71.09/gsp_ga10x.bin (only compressed", result.stdout)
        self.assertIn("nvidia/615.71.09/ucodes_ga10x.bin (missing)", result.stdout)
        self.assertNotIn("gsp_ga10x.bin (missing)", result.stdout)

    def test_cold_boot_ucode(self):
        ucode = ["nvidia/ad102/gsp/" + n for n in ("bootloader-580.bin.zst", "booter_load-580.bin",
                                                     "booter_unload-580.bin")]
        result = self.run_checks(ucode, 'nv_rs_boot_ucode_ok 0.0.0-x 0000:01:00.0 580.178.04 /repo "testing"')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("bootloader-580.bin (only compressed", result.stderr)
        self.assertIn("scrubber-580.bin (missing)", result.stderr)
        self.assertNotIn("booter_load-580.bin", result.stderr.split("cold-boot ucode", 1)[1].splitlines()[0])

    def test_gb20x_cold_boot_ucode_follows_the_gmcapi_release(self):
        """On a GMCAPI release that names its own FSP/FMC pair a GB20x (10de:2b85) boots with that one, not 580's; under
        a release that names none it boots with 580's."""
        ucode_580 = ["nvidia/gb202/gsp/bootloader-580.bin", "nvidia/gb202/gsp/fmc-580.bin"]
        ucode_620 = ["nvidia/gb202/gsp/bootloader-620.73.04.bin", "nvidia/gb202/gsp/fmc-620.73.04.bin"]
        check = 'nv_rs_boot_ucode_ok 0.0.0-x 0000:01:00.0 {} "$3" "testing" core.ko'

        def run(files, release, gb20x_fw=GB20X_FW):
            with tempfile.TemporaryDirectory() as tmp:
                work = Path(tmp)
                for relative in files:
                    (work / "firmware" / relative).parent.mkdir(parents=True, exist_ok=True)
                    (work / "firmware" / relative).touch()
                (work / "pci/0000:01:00.0").mkdir(parents=True)
                (work / "pci/0000:01:00.0/device").write_text("0x2b85\n")
                return subprocess.run(
                    ["bash", "-c", '. "$1"; export NV_RS_FIRMWARE_DIR="$2/firmware" NV_RS_FW_CLASS_PATH="" '
                     'NV_RS_KERNEL_CONFIG="$2/none" NV_RS_PCI_SYSFS="$2/pci"; ' + modinfo(gb20x_fw=gb20x_fw) + check.format(release),
                     "x", str(ROOT / "tools/desktop_release.sh"), tmp, str(ROOT)], capture_output=True, text=True,
                    timeout=10)

        self.assertEqual(run(ucode_580, "580.178.04").returncode, 0)
        self.assertEqual(run(ucode_580, "615.71.09").returncode, 0)
        refused = run(ucode_620, "615.71.09")
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("fmc-580.bin (missing)", refused.stderr)
        self.assertIn("--chip gb202 --suffix 580 ", refused.stderr)
        missing = run(ucode_580, "620.73.04")
        self.assertNotEqual(missing.returncode, 0)
        self.assertIn("bootloader-620.73.04.bin (missing)", missing.stderr)
        self.assertIn("fmc-620.73.04.bin (missing)", missing.stderr)
        # no driver package installs a release's own pair: it is extracted from that release's object, not 580's
        for release in ("620.73.04", "620.85.02"):
            pair = "nvidia/gb202/gsp/bootloader-{0}.bin,nvidia/gb202/gsp/fmc-{0}.bin".format(release)
            missing = run(ucode_580, release, gb20x_fw="%s:%s" % (release, pair))
            self.assertNotEqual(missing.returncode, 0)
            self.assertIn('--rm-object "/usr/src/nvidia-%s/nvidia/nv-kernel.o_binary" --chip gb202 --suffix %s '
                          % (release, release), missing.stderr)
        self.assertEqual(run(ucode_620, "620.73.04").returncode, 0)
        # the module decides, not the checkout: one that requests 580's pair under 620 does not need 620's
        self.assertEqual(run(ucode_580, "620.73.04", gb20x_fw="620.73.04:").returncode, 0)
        self.assertNotEqual(run(ucode_620, "620.73.04", gb20x_fw="620.73.04:").returncode, 0)
        # a core that does not say, for any release or for this one, is no pass, whatever is installed
        for stated in ("", "615.71.09: 620.85.02:"):
            silent = run(ucode_580 + ucode_620, "620.73.04", gb20x_fw=stated)
            self.assertNotEqual(silent.returncode, 0)
            self.assertIn("does not state which GB20x firmware it loads under driver release 620.73.04", silent.stderr)

    def test_gmcapi_preflight_refuses_a_chip_the_profile_does_not_boot(self):
        """With every firmware file in place, a GMCAPI release still refuses the chips its driver profile does not
        boot (Firmware::admits), before the desktop goes: GA100 (10de:20b0) and GA10x (10de:2204) under 615.71.09,
        while a TU104 (10de:1e87, 615's Booter set) passes and an AD102 (10de:2684) is admitted."""
        files = ["nvidia/615.71.09/" + n for n in ("gsp_tu10x.bin", "ucodes_tu10x.bin", "gsp_ga10x.bin",
                                                     "ucodes_ga10x.bin")]
        check = 'nv_rs_boot_ucode_ok 0.0.0-x 0000:01:00.0 615.71.09 "$3" "testing" core.ko'

        def run(device, chips=CHIPS, root=ROOT):
            with tempfile.TemporaryDirectory() as tmp:
                work = Path(tmp)
                for relative in files:
                    (work / "firmware" / relative).parent.mkdir(parents=True, exist_ok=True)
                    (work / "firmware" / relative).touch()
                (work / "pci/0000:01:00.0").mkdir(parents=True)
                (work / "pci/0000:01:00.0/device").write_text(device + "\n")
                return subprocess.run(
                    ["bash", "-c", '. "$1"; export NV_RS_FIRMWARE_DIR="$2/firmware" NV_RS_FW_CLASS_PATH="" '
                     'NV_RS_KERNEL_CONFIG="$2/none" NV_RS_PCI_SYSFS="$2/pci"; ' + modinfo(chips) + check, "x",
                     str(ROOT / "tools/desktop_release.sh"), tmp, str(root)], capture_output=True, text=True,
                    timeout=10)

        for device, family in (("0x20b0", "ga100"), ("0x2204", "other")):
            refused = run(device)
            self.assertNotEqual(refused.returncode, 0, device)
            self.assertIn(f"cannot boot a GPU of family {family} under driver release 615.71.09", refused.stderr)
        # the module decides, not the checkout: it passes without profile data there
        self.assertEqual(run("0x1e87", root="/nonexistent").returncode, 0)
        # an older core that has the release but not Turing in it, and one that does not say
        old = run("0x1e87", chips="615.71.09:ad10x 620.73.04:ad10x,tu10x")
        self.assertNotEqual(old.returncode, 0)
        self.assertIn("cannot boot a GPU of family tu10x under driver release 615.71.09, only ad10x", old.stderr)
        silent = run("0x1e87", chips="")
        self.assertNotEqual(silent.returncode, 0)
        self.assertIn("does not state which GPUs it boots", silent.stderr)
        # admitted; what remains is its 580 SEC2 scrubber set, which this test does not install and the 615 package
        # does not carry: the message names the extractor, not that package
        ada = run("0x2684")
        self.assertNotEqual(ada.returncode, 0)
        self.assertNotIn("cannot boot a GPU", ada.stderr)
        self.assertIn("scrubber-580.bin (missing)", ada.stderr)
        self.assertIn("extract_gsp_boot_ucode.py", ada.stderr)
        self.assertIn("--chip ad102", ada.stderr)
        self.assertNotIn("driver package installs them", ada.stderr)

    def test_the_desktop_selects_the_gb20x_release(self):
        """The GB20x FSP/FMC lookup above is reachable: the desktop scripts select a compiled-in 620 profile."""
        result = subprocess.run(
            ["bash", "-c", '. "$1"; NV_RS_DRIVER_VERSION=620.73.04 nv_rs_desktop_release 0.0.0-x', "x",
             str(ROOT / "tools/desktop_release.sh")], capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode, 0, result.stderr)


class EntryFirmwarePathTests(unittest.TestCase):
    def path(self, text, override=None):
        """(printed path, status) of nv_rs_cmdline_firmware_path TEXT."""
        result = subprocess.run(["bash", "-c", '. "$1"; nv_rs_cmdline_firmware_path "$2"', "path",
                                 str(ROOT / "tools/desktop_release.sh"), text],
                                check=False, capture_output=True, text=True, timeout=10)
        return result.stdout, result.returncode

    def test_the_entrys_own_path(self):
        self.assertEqual(self.path("/vmlinuz ro quiet"), ("", 0))
        self.assertEqual(self.path("/vmlinuz ro firmware_class.path=/opt/fw"), ("/opt/fw", 0))
        # names compare with - and _ alike, and the last one counts
        self.assertEqual(self.path("/vmlinuz ro firmware-class.path=/a firmware_class.path=/b"), ("/b", 0))
        # GRUB removes the quotes before the kernel reads it
        self.assertEqual(self.path("/vmlinuz ro 'firmware_class.path=/opt/fw'"), ("/opt/fw", 0))
        # after a bare -- the arguments belong to init
        self.assertEqual(self.path("/vmlinuz ro -- firmware_class.path=/opt/fw"), ("", 0))
        # a relative path is the kernel's from the root
        self.assertEqual(self.path("/vmlinuz ro firmware_class.path=firmware"), ("/firmware", 0))
        # a value of 256 bytes or more is refused by the kernel, which keeps the one before
        long = "/" + "x" * 255
        self.assertEqual(self.path(f"/vmlinuz ro firmware_class.path=/a firmware_class.path={long}"), ("/a", 0))
        self.assertEqual(self.path(f"/vmlinuz ro firmware_class.path={long[:-1]}"), (long[:-1], 0))
        # a word that depends on GRUB's state at boot cannot be evaluated here
        self.assertEqual(self.path("/vmlinuz ro firmware_class.path=$fw")[1], 2)

    def test_the_installers_path_replaces_the_running_kernels(self):
        # NV_RS_FW_CLASS_PATH (set, even empty) is the boot's path; the running kernel's parameter is not read then
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            (work / "custom" / NAME).parent.mkdir(parents=True)
            (work / "custom" / NAME).touch()
            (work / "firmware").mkdir()
            (work / "param").write_text(str(work / "custom") + "\n")
            (work / "config").write_text("")
            def lookup(entry_path):
                env = 'NV_RS_FIRMWARE_DIR="$2" NV_RS_FW_PATH_PARAM="$3" NV_RS_KERNEL_CONFIG="$4" '
                if entry_path is not None:
                    env += f'NV_RS_FW_CLASS_PATH="{entry_path}" '
                return subprocess.run(["bash", "-c", '. "$1"; ' + env + 'fw_file_exists "$5" "$6"', "x",
                                       str(ROOT / "tools/desktop_release.sh"), str(work / "firmware"),
                                       str(work / "param"), str(work / "config"), KVER, NAME],
                                      check=False, capture_output=True, text=True, timeout=10).returncode
            self.assertEqual(lookup(None), 0)
            # a relative path is not this script's working directory
            relative = subprocess.run(
                ["bash", "-c", '. "$1"; NV_RS_FIRMWARE_DIR="$2" NV_RS_FW_CLASS_PATH=custom NV_RS_KERNEL_CONFIG="$3" '
                 'fw_file_exists "$4" "$5"', "x", str(ROOT / "tools/desktop_release.sh"), str(work / "firmware"),
                 str(work / "config"), KVER, NAME], check=False, cwd=work, capture_output=True, text=True, timeout=10)
            self.assertEqual(relative.returncode, 1)
            self.assertEqual(lookup(""), 1)
            self.assertEqual(lookup(str(work / "custom")), 0)


if __name__ == "__main__":
    unittest.main()
