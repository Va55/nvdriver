"""install.sh warns about the GSP-RM image that the GPUs of this machine load, and about no other (#2142)."""
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
TURING, GA100, AMPERE, VOLTA = "0x1eb5", "0x20b0", "0x2204", "0x1db1"


class GspWarning(unittest.TestCase):
    def warning(self, gpus, images, cls="0x030000"):
        """Runs only the warning block of install.sh, on a synthetic PCI tree and firmware directory."""
        text = (ROOT / "install.sh").read_text()
        block = text[text.index("# Warn early when a host has non-580"):text.index("# Detect NVIDIA userspace library")]
        with tempfile.TemporaryDirectory() as td:
            pci, firmware = Path(td, "pci"), Path(td, "firmware")
            for i, gpu in enumerate(gpus):
                dev = pci / f"0000:0{i}:00.0"
                dev.mkdir(parents=True)
                for name, value in (("vendor", "0x10de"), ("class", cls), ("device", gpu)):
                    (dev / name).write_text(value + "\n")
            for image in images:
                path = firmware / image if image.startswith("nvdriver/") else firmware / "nvidia" / image
                path.parent.mkdir(parents=True, exist_ok=True)
                path.touch()
            block = block.replace("/sys/bus/pci/devices", str(pci)).replace("/lib/firmware", str(firmware))
            r = subprocess.run(
                ["bash", "--norc", "-euo", "pipefail", "-c", block],
                capture_output=True, text=True, check=False, timeout=30,
            )
            self.assertEqual((r.returncode, r.stdout), (0, ""), r.stderr)
            return r.stderr.replace(str(firmware), "/lib/firmware")

    def test_no_warning_when_the_image_of_the_gpu_is_installed(self):
        for gpu, image in ((TURING, "gsp_tu10x.bin"), ("0x2182", "gsp_tu10x.bin"), (GA100, "gsp_tu10x.bin"),
                           (AMPERE, "gsp_ga10x.bin"), ("0x2c02", "gsp_ga10x.bin")):
            for release in ("580.178.04", "nvdriver/580.178.04") if gpu == GA100 else ("580.178.04", "580.196.07", "nvdriver/580.178.04"):
                with self.subTest(gpu=gpu, release=release):
                    self.assertEqual(self.warning([gpu], [f"{release}/{image}", "595.10/gsp_ga10x.bin",
                                                          "595.10/gsp_tu10x.bin"]), "")

    def test_ga100_needs_the_older_release_even_beside_turing(self):
        out = self.warning([GA100, TURING], ["580.196.07/gsp_tu10x.bin"])
        self.assertIn("580.178.04/gsp_tu10x.bin not found", out)

    def test_the_missing_image_is_named(self):
        for gpu, image, other in ((TURING, "gsp_tu10x.bin", "gsp_ga10x.bin"), (GA100, "gsp_tu10x.bin", "gsp_ga10x.bin"),
                                  (AMPERE, "gsp_ga10x.bin", "gsp_tu10x.bin")):
            with self.subTest(gpu=gpu):
                out = self.warning([gpu], [f"580.178.04/{other}", f"595.10/{image}"])
                self.assertIn(f"WARN: /lib/firmware/nvidia/580.178.04/{image} not found "
                              f"(only found /lib/firmware/nvidia/595.10/{image})", out)
                self.assertNotIn(other, out)

    def test_each_generation_in_the_machine_is_checked(self):
        out = self.warning([AMPERE, TURING, TURING], ["580.178.04/gsp_ga10x.bin", "595.10/gsp_tu10x.bin"])
        self.assertEqual(out.count("WARN:"), 1)
        self.assertIn("580.178.04/gsp_tu10x.bin", out)

    def test_gpus_without_gsp_and_other_devices_need_no_image(self):
        self.assertEqual(self.warning([VOLTA], ["595.10/gsp_ga10x.bin", "595.10/gsp_tu10x.bin"]), "")
        self.assertEqual(self.warning([AMPERE], ["595.10/gsp_ga10x.bin"], cls="0x040300"), "")


if __name__ == "__main__":
    unittest.main()
