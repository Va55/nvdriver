"""Exercise render node selection and renderer checks without a GPU."""
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

if __package__:
    from ._process_group import run_process_group
else:
    from _process_group import run_process_group

SCRIPT = Path(__file__).resolve().parents[2] / "tools/verify_desktop_acceptance.sh"
TEXT = SCRIPT.read_text(encoding="utf-8")
FUNC = re.search(r"^run_gl_egl_gbm_probe\(\) \{.*?^\}\n", TEXT, re.S | re.M).group(0)
VEND = re.search(r"^nvidia_egl_vendor_json\(\) \{.*?^\}\n", TEXT, re.S | re.M).group(0)
FIND = re.search(r"^find_nvidia_drm_card\(\) \{.*?^\}\n\n.*?^find_nvidia_render_node\(\) \{.*?^\}\n", TEXT, re.S | re.M)
OK_PIXEL = "gl_pixel=64,128,191,255 gl_pixels_matched=4096/4096"
SUBPROCESS_TIMEOUT = 30


def _run_bash(script: str, *args: str, timeout: float = SUBPROCESS_TIMEOUT) -> subprocess.CompletedProcess[str]:
    return run_process_group(["bash", "-c", script, "test", *args], timeout=timeout, capture_output=True, text=True)


def _render_node(root, index, target, vendor="0x10de"):
    # Use only the device numbers of standard character devices, never real DRM nodes.
    name = f"renderD{128 + index}"
    device = root / f"card{index}" / "device"
    render = device / "drm" / name
    render.mkdir(parents=True)
    (device / "vendor").write_text(vendor + "\n")
    number = os.stat(target).st_rdev
    (render / "dev").write_text(f"{os.major(number)}:{os.minor(number)}\n")
    node = root / name
    node.symlink_to(target)
    return node


class GlProbeTests(unittest.TestCase):
    def run_probe(self, output, node=True, fail_rc=0, pattern="NVIDIA"):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            probe = tmp / "probe"
            rnode = _render_node(tmp, 1, "/dev/null")
            # the probe must get the node the function printed (discovery itself: test_discovery_*), not renderD128
            probe.write_text('#!/bin/sh\n[ "$1" = "%s" ] || { echo "wrong node $1" >&2; exit 9; }\ncat <<\'EOF\'\n' % rnode
                             + output + "\nEOF\nexit %d\n" % fail_rc)
            probe.chmod(0o755)
            if not node:
                rnode.unlink()
            script = (f'set -euo pipefail\nunset EXPECTED_DRM_CARD\nDRM_SYSFS_ROOT="{tmp}"\n'
                      f'EXPECTED_GPU_PATTERN=\'{pattern}\'\nEXPECTED_RENDER_NODE="{rnode}"\n'
                      f'PROBE="{probe}"\n{FIND.group(0)}\n{VEND}\n{FUNC}\nrun_gl_egl_gbm_probe\n')
            return _run_bash(script).returncode

    def test_discovery_picks_the_nvidia_render_node(self):
        with tempfile.TemporaryDirectory() as tmp:
            _render_node(Path(tmp), 0, "/dev/null", "0x1002")
            _render_node(Path(tmp), 1, "/dev/zero")
            script = f'set -euo pipefail\nunset EXPECTED_RENDER_NODE EXPECTED_DRM_CARD\nDRM_SYSFS_ROOT="{tmp}"\n{FIND.group(0)}\nfind_nvidia_render_node\n'
            out = _run_bash(script)
            self.assertEqual((out.returncode, out.stdout), (0, "/dev/dri/renderD129\n"))
            (Path(tmp) / "card1" / "device" / "vendor").write_text("0x1002\n")   # no NVIDIA card: nothing is guessed
            out = _run_bash(script)
            self.assertNotEqual(out.returncode, 0)

    def test_render_override_selects_the_owning_nvidia_card(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _render_node(root, 0, "/dev/null")
            second = _render_node(root, 1, "/dev/zero")
            other = _render_node(root, 2, "/dev/full", "0x1002")
            alias = root / "by path"
            alias.symlink_to(second)

            def discover(node, card="", command="find_nvidia_drm_card; find_nvidia_render_node"):
                return _run_bash("set -euo pipefail\nDRM_SYSFS_ROOT=$1 EXPECTED_RENDER_NODE=$2 EXPECTED_DRM_CARD=$3\n"
                                 + FIND.group(0) + "\n" + command, tmp, str(node), card)

            for card in ("", "card1"):
                with self.subTest(card=card):
                    result = discover(alias, card)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(result.stdout.splitlines(), ["card1", str(alias)])
            # A matching basename alone does not establish which device a path addresses.
            wrong = root / "elsewhere" / second.name
            wrong.parent.mkdir()
            wrong.symlink_to(other)
            for node, card in ((alias, "card0"), (other, ""), (other, "card2"), (wrong, "card1"),
                               ("", "card2"), ("", "card9")):
                for command in ("find_nvidia_drm_card", "find_nvidia_render_node"):
                    with self.subTest(node=node, card=card, command=command):
                        result = discover(node, card, command)
                        self.assertEqual(result.returncode, 1, result.stderr)
                        self.assertFalse(result.stdout)
            (root / "card1/device/drm/renderD129/dev").unlink()
            self.assertEqual(discover(alias).returncode, 1)

    def test_render_device_numbers_are_hex_in_stat_and_decimal_in_sysfs(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            node = _render_node(root, 0, "/dev/null")
            (root / "card0/device/drm/renderD128/dev").write_text("226:138\n")
            script = ("set -euo pipefail\nDRM_SYSFS_ROOT=$1 EXPECTED_RENDER_NODE=$2 EXPECTED_DRM_CARD=\n"
                      'stat() { printf "%s\\n" "$device"; }\ndevice=$3\n'
                      + FIND.group(0) + "\nfind_nvidia_drm_card\n")
            for number, expected in (("e2:8a", "card0\n"), ("e2:8b", ""), ("?r:?r", ""), ("e2:", "")):
                with self.subTest(number=number):
                    result = _run_bash(script, tmp, str(node), number)
                    self.assertEqual((result.returncode, result.stdout), (0 if expected else 1, expected))

    def test_expected_renderer_passes(self):
        self.assertEqual(self.run_probe(OK_PIXEL + "\ngles_result=PASS renderer=NVIDIA GeForce RTX 4060"), 0)

    def test_other_renderer_fails(self):
        self.assertNotEqual(self.run_probe(OK_PIXEL + "\ngles_result=PASS renderer=llvmpipe (LLVM 19)"), 0)

    def test_stale_probe_without_gles_result_fails(self):
        self.assertNotEqual(self.run_probe(OK_PIXEL), 0)

    def test_failed_gles_result_fails(self):
        self.assertNotEqual(self.run_probe(OK_PIXEL + "\ngles_result=FAIL renderer=NVIDIA"), 0)

    def test_anchored_pattern_matches_the_renderer_name(self):
        self.assertEqual(self.run_probe(OK_PIXEL + "\ngles_result=PASS renderer=NVIDIA GeForce RTX 4060", pattern="^NVIDIA GeForce"), 0)
        self.assertNotEqual(self.run_probe(OK_PIXEL + "\ngles_result=PASS renderer=AMD NVIDIA", pattern="^NVIDIA"), 0)

    def test_wrong_pixel_fails(self):
        self.assertNotEqual(self.run_probe("gl_pixel=0,0,0,255\ngles_result=PASS renderer=NVIDIA"), 0)

    def test_full_readback_uses_the_c_probes_pixel_tolerances(self):
        for pixel, valid in (("60,124,188,250", True), ("68,132,196,255", True),
                             ("63,128,191,255", True), ("64,128,191,256", False),
                             ("59,128,191,255", False), ("64,133,191,255", False),
                             ("64,128,197,255", False), ("64,128,191,249", False)):
            with self.subTest(pixel=pixel):
                report = f"gl_pixel={pixel} gl_pixels_matched=4096/4096\ngles_result=PASS renderer=NVIDIA"
                self.assertEqual(self.run_probe(report) == 0, valid)

    def test_center_pixel_alone_cannot_validate_a_full_readback(self):
        passed = "gles_result=PASS renderer=NVIDIA"
        for record in ("gl_pixel=64,128,191,255", OK_PIXEL.replace("4096/", "4095/"),
                       OK_PIXEL + "0", "previous_" + OK_PIXEL, OK_PIXEL + "\n" + OK_PIXEL,
                       OK_PIXEL + "\n" + passed, OK_PIXEL + "\n" + passed.replace("PASS", "FAIL")):
            with self.subTest(record=record):
                self.assertNotEqual(self.run_probe(record + "\n" + passed), 0)
        self.assertNotEqual(self.run_probe(OK_PIXEL + "\n" + passed + "\ngles_result=FAIL renderer=NVIDIA"), 0)

    def test_probe_exit_status_and_missing_node_fail(self):
        self.assertNotEqual(self.run_probe(OK_PIXEL + "\ngles_result=PASS renderer=NVIDIA", fail_rc=3), 0)
        self.assertNotEqual(self.run_probe(OK_PIXEL + "\ngles_result=PASS renderer=NVIDIA", node=False), 0)


if __name__ == "__main__":
    unittest.main()
