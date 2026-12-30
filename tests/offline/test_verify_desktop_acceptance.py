"""Offline checks for tools/verify_desktop_acceptance.sh."""

import json
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "tools/verify_desktop_acceptance.sh"


def _source_helpers_snippet() -> str:
    """Extract only the probe helper definitions from verify_desktop_acceptance.sh."""
    text = SCRIPT.read_text(encoding="utf-8")
    body = text.split('EXPECTED_GPU_PATTERN=', 1)[1]
    return "set -euo pipefail\nEXPECTED_GPU_PATTERN=" + body.split(
        'echo "=== 0. Machine safety pre-check ==="', 1
    )[0]


def _dispatcher_helpers_snippet() -> str:
    preamble = SCRIPT.read_text().split('echo "=== 0.', 1)[0]
    return 'set -euo pipefail\nPASS=0\n' + preamble.split("PASS=0\n", 1)[1]


class VerifyDesktopAcceptanceTests(unittest.TestCase):
    def test_bash_syntax_is_valid(self) -> None:
        subprocess.run(["bash", "-n", str(SCRIPT)], check=True)

    def test_no_hardcoded_single_gpu_or_resolution(self) -> None:
        text = SCRIPT.read_text(encoding="utf-8")
        self.assertNotIn("RTX 3080 Ti", text)
        self.assertNotIn("3840x2160", text)
        self.assertIn("EXPECTED_GPU_PATTERN", text)
        self.assertIn("EXPECTED_MODE_PATTERN", text)
        self.assertIn("vaapi_nvdec_profiles", text)
        self.assertIn("hda_hdmi_dp_eld_valid", text)

    def test_hyprland_uses_active_layout_and_successful_ipc(self) -> None:
        desktop = SCRIPT.read_text().split('echo "=== 3.', 1)[1].split('echo "=== 4.', 1)[0].split("\n", 1)[1]
        # Run only the session section, with the real dispatcher and a fake compositor.
        helpers = _dispatcher_helpers_snippet()
        with tempfile.TemporaryDirectory() as tmp:
            layout = Path(tmp) / "baseline.json"
            screen = dict(name="DP-1", width=1280, height=720, refreshRate=119.98,
                          x=-720, y=0, transform=1, scale=1, disabled=False, dpmsStatus=True)
            other = dict(screen, name="HDMI-A-1", x=0, transform=0, scale=1.25)
            sample = [screen, other]
            layout.write_text(json.dumps(sample))

            def run(reply, status=0, session="hyprland", expected=layout, missing=""):
                proc = subprocess.run(
                    ["bash", "-c", helpers + """
REPO_ROOT=$1
DESKTOP_COMPOSITOR=$2
EXPECTED_HYPRLAND_LAYOUT=$3
reply=$4
code=$5
timeout() { [[ "$*" == "-k 2 5 hyprctl -j monitors" ]] || return 9; echo "$reply"; return "$code"; }
missing=$6
pgrep() { [[ "$2" != "$missing" && ( "$*" == "-x Xwayland" || "$*" == "-x gnome-shell" ) ]]; }
journalctl() { [[ "$*" == "-b -t gnome-shell --no-pager" ]]; }
dmesg() { return 0; }
ps() { return 0; }
""" + desktop + '\nexit "$FAIL"', str(SCRIPT), str(ROOT), session, str(expected), json.dumps(reply),
                     str(status), missing],
                    check=False, text=True, capture_output=True, timeout=10,
                )
                return proc.returncode, proc.stdout + proc.stderr

            shifted = [dict(other, x=720), dict(screen, x=0)]
            rc, log = run(shifted)
            self.assertEqual(rc, 0, log)
            self.assertIn("PASS: hyprland_outputs", log)
            self.assertNotIn("gnome_shell_running", log)
            with self.subTest(case="inclusive refresh boundary"):
                self.assertEqual(run([dict(screen, refreshRate=119.97), other])[0], 0)
                self.assertNotEqual(run([dict(screen, refreshRate=119.96999), other])[0], 0)
            for process, label in (("gnome-shell", "gnome_shell_running"), ("Xwayland", "xwayland_running")):
                with self.subTest(missing=process):
                    rc, log = run([], session="gnome", expected="", missing=process)
                    self.assertNotEqual(rc, 0)
                    self.assertIn(f"FAIL: {label}", log)

            for reply in ([], [screen], [screen, screen], [other, screen, dict(other, name="DP-3")],
                          [dict(screen, transform=0), other], [dict(screen, width=720), other],
                          [dict(screen, dpmsStatus=False), other], [dict(screen, disabled=True), other],
                          [dict(screen, refreshRate=60), other], [dict(screen, scale=2), other],
                          [dict(screen, x=-400), other], [dict(screen, refreshRate=float("nan")), other],
                          [dict(screen, width=True), other], {"error": "compositor not running"}):
                with self.subTest(reply=reply):
                    self.assertNotEqual(run(reply)[0], 0)
            self.assertNotEqual(run(sample, 124)[0], 0)
            self.assertNotEqual(run(sample, session="unknown")[0], 0)
            rc, log = run([], session="", expected="")
            self.assertEqual(rc, 0, log)
            self.assertIn("PASS: zero_lock_front_buffer_err", log)
            self.assertNotIn("hyprland_outputs", log)
            self.assertNotEqual(run([], session="gnome")[0], 0)
            self.assertEqual(run([screen], expected="")[0], 0)
            layout.write_text("{")
            self.assertNotEqual(run(sample)[0], 0)
            layout.write_text("[]")
            self.assertNotEqual(run(sample)[0], 0)

    def test_vulkan_probe_matches_devices_section_only(self) -> None:
        helpers = _source_helpers_snippet()
        fake_llvmpipe = (
            "Instance Layers: count = 1\n"
            "\tVK_LAYER_NV_optimus NVIDIA Optimus layer\n\n"
            "Devices:\n"
            "========\n"
            "GPU0:\n"
            "\tdeviceName = llvmpipe (LLVM 19.1.0, 256 bits)\n"
        )
        fake_nvidia = (
            "Devices:\n"
            "========\n"
            "GPU0:\n"
            "\tapiVersion = 1.4.310\n"
            "\tvendorID = 0x10de\n"
            "\tdeviceName = NVIDIA GeForce RTX 4060\n"
        )
        for sample, expected_rc in ((fake_llvmpipe, 1), (fake_nvidia, 0)):
            proc = subprocess.run(
                ["bash", "-c", f'{helpers}\nprintf "%s" "$1" | extract_vulkan_device_names | grep -qE -- "$EXPECTED_GPU_PATTERN"', "test", sample],
                capture_output=True, text=True, check=False,
            )
            self.assertEqual(proc.returncode, expected_rc, proc.stderr)

    def test_vulkan_probe_requires_api_and_vendor_on_the_matching_device(self) -> None:
        helpers = _source_helpers_snippet()
        prefix = "Vulkan Instance Version: 1.4.370\nDevices:\n========\n"
        gpu = "GPU0:\n\tapiVersion = 1.4.0\n\tvendorID = 0x10de\n\tdeviceName = NVIDIA RTX\n"
        other = "GPU1:\n\tdeviceName = Other GPU\n\tvendorID = 0x1234\n\tapiVersion = 1.4.357\n"
        old = gpu.replace("1.4.0", "1.3.299")
        for record, pattern, ok in (
            (old, "NVIDIA", False),
            (old + other, "NVIDIA", False),
            (other + old, "NVIDIA", False),
            (gpu.replace("0x10de", "0x8086"), "NVIDIA", False),
            (gpu.replace("1.4.0", "1.4x0"), "NVIDIA", False),
            (gpu.replace("1.4.0", ""), "NVIDIA", False),
            (other, ".*", False),
            (gpu, "Other", False),
            (other + gpu, "^NVIDIA RTX$", True),
            (gpu + other, "NVIDIA", True),
            (gpu.replace("1.4.0", "1.10.0"), "NVIDIA", True),
        ):
            with self.subTest(record=record, pattern=pattern):
                run = subprocess.run(
                    ["bash", "-c", helpers + '\nsample=$1\nEXPECTED_GPU_PATTERN=$2\n'
                     'timeout() { printf "%s" "$sample"; }\nrun_vulkan_probe',
                     "test", prefix + record, pattern],
                    text=True, capture_output=True, check=False,
                )
                self.assertEqual(run.returncode, 0 if ok else 1, run.stderr)

    def test_connected_mode_probe_scopes_to_nvidia_card_and_no_shell_eval(self) -> None:
        helpers = _source_helpers_snippet()
        with tempfile.TemporaryDirectory() as tmp:
            drm = Path(tmp)
            # Non-NVIDIA card0 has 1920x1080; NVIDIA card1 has only 1280x720.
            (drm / "card0/device").mkdir(parents=True)
            (drm / "card0/device/vendor").write_text("0x8086\n")
            (drm / "card0-HDMI-A-1").mkdir(parents=True)
            (drm / "card0-HDMI-A-1/modes").write_text("1920x1080\n")
            (drm / "card1/device").mkdir(parents=True)
            (drm / "card1/device/vendor").write_text("0x10de\n")
            (drm / "card1-DP-1").mkdir(parents=True)
            (drm / "card1-DP-1/modes").write_text("1280x720\n")

            # Must not match card0's mode when looking for 1920x1080 on NVIDIA card1.
            p_miss = subprocess.run(
                ["bash", "-c", f'DRM_SYSFS_ROOT="{drm}" EXPECTED_MODE_PATTERN="1920x1080"\n{helpers}\nrun_connected_mode_probe'],
                capture_output=True, text=True, check=False,
            )
            self.assertNotEqual(p_miss.returncode, 0)

            # Must match NVIDIA card1's mode and never execute shell metacharacters.
            marker = drm / "pwned"
            p_safe = subprocess.run(
                ["bash", "-c", f'{helpers}\nrun_connected_mode_probe'],
                env={
                    "PATH": "/usr/bin:/bin",
                    "DRM_SYSFS_ROOT": str(drm),
                    "EXPECTED_MODE_PATTERN": f"1280x720|$(touch {marker})",
                },
                capture_output=True, text=True, check=False,
            )
            self.assertEqual(p_safe.returncode, 0, p_safe.stderr)
            self.assertFalse(marker.exists())

    def test_hda_eld_probe_requires_the_selected_cards_audio_function(self) -> None:
        helpers = _source_helpers_snippet()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for slot in ("01", "09"):
                for fn in ("0", "1"):
                    (root / f"0000:{slot}:00.{fn}").mkdir()
            for n, slot in enumerate(("01", "09")):
                device = root / "drm" / f"card{n}" / "device"
                device.parent.mkdir(parents=True)
                device.symlink_to(root / f"0000:{slot}:00.0")
                (device / "vendor").write_text("0x10de\n")
            for n, slot in ((1, "01"), (7, "09")):
                device = root / "sound" / f"card{n}" / "device"
                device.parent.mkdir(parents=True)
                device.symlink_to(root / f"0000:{slot}:00.1")
                (root / "asound" / f"card{n}").mkdir(parents=True)

            def probe(card, before="", monitor=""):
                return subprocess.run(
                    ["bash", "-c", helpers + before + "\nNV_DRM_CARD=$(find_nvidia_drm_card)\nrun_hda_eld_probe"],
                    env={"PATH": "/usr/bin:/bin", "DRM_SYSFS_ROOT": str(root / "drm"),
                         "SOUND_SYSFS_ROOT": str(root / "sound"), "ASOUND_PROC_ROOT": str(root / "asound"),
                         "EXPECTED_DRM_CARD": card, "EXPECTED_AUDIO_MONITOR": monitor},
                    capture_output=True, text=True, timeout=10,
                )

            valid = "monitor_present\t1\neld_valid\t1\n"
            (root / "asound/card1/eld#0.0").write_text(valid + "monitor_name\tOther\n")
            target = root / "asound/card7"
            (target / "eld#0.0").write_text("monitor_present\t0\neld_valid\t1\n")
            (target / "eld#0.1").write_text("monitor_present\t1\neld_valid\t0\n")
            self.assertEqual(probe("card0").returncode, 0)
            self.assertNotEqual(probe("card1").returncode, 0)  # Only the other GPU has a valid pin.
            first_valid = target / "eld#0.2"
            first_valid.write_text(valid + "monitor_name\tSelected\n")
            ok = probe("card1")
            self.assertEqual(ok.returncode, 0, ok.stderr)
            self.assertIn("Selected", ok.stderr)
            self.assertNotIn("Other", ok.stderr)

            # The requested name, presence and validity must belong to one pin.
            sink = target / "eld#0.3"
            name = "Desk [TV]"
            sink.write_text(valid)
            missing = probe("card1", monitor=name)
            self.assertNotEqual(missing.returncode, 0)
            self.assertIn(f"no valid ELD for monitor {name} on card1", missing.stderr)
            for flags in ("monitor_present\t0\neld_valid\t1\n", "monitor_present\t1\neld_valid\t0\n"):
                with self.subTest(flags=flags):
                    sink.write_text(flags + f"monitor_name\t\t{name}\n")
                    self.assertNotEqual(probe("card1", monitor=name).returncode, 0)
            sink.write_text(valid + f"monitor_name\t\t{name}\n")
            for wrong in ("Other", "Desk", "Desk *", "Desk [TV].*", "desk [tv]"):
                with self.subTest(monitor=wrong):
                    self.assertNotEqual(probe("card1", monitor=wrong).returncode, 0)
            match = probe("card1", monitor=name)
            self.assertEqual(match.returncode, 0, match.stderr)
            self.assertIn(name, match.stderr)
            self.assertNotIn("Selected", match.stderr)
            sink.write_text(valid + "monitor_name\t007\n")
            self.assertNotEqual(probe("card1", monitor="7").returncode, 0)
            self.assertEqual(probe("card1", monitor="007").returncode, 0)

            # A valid pin without a name must not hide a later match.
            first_valid.write_text(valid)
            sink.write_text(valid + "monitor_name\t\t Desk TV \t\n")
            later = probe("card1", monitor="Desk TV")
            self.assertEqual(later.returncode, 0, later.stderr)
            self.assertIn("Desk TV", later.stderr)
            wrong = probe("card1", monitor=" Desk TV")
            self.assertEqual(wrong.returncode, 1, wrong.stderr)
            self.assertIn("no valid ELD for monitor", wrong.stderr)
            sink.unlink()

            # Reassign card7 as its last pin is read. Drop the stale observation.
            moved = r"""
cat() {
    command cat "$@"
    if [[ "${!#}" == */card7/eld#0.2 ]]; then
        ln -sfn "$SOUND_SYSFS_ROOT/../0000:01:00.1" "$SOUND_SYSFS_ROOT/card7/device"
    fi
}
"""
            self.assertNotEqual(probe("card1", moved).returncode, 0)
            self.assertTrue((root / "sound/card7/device").samefile(root / "0000:01:00.1"))
            self.assertNotEqual(probe("card1").returncode, 0)
            self.assertNotEqual(probe("card9").returncode, 0)

    def test_named_audio_monitor_enables_the_eld_check(self) -> None:
        text = SCRIPT.read_text()
        section = text.split('echo "=== 5c.', 1)[1].split('echo "=== 6.', 1)[0].split("\n", 1)[1]
        helpers = _dispatcher_helpers_snippet()
        # Exercise only the audio dispatcher with a failing mock probe.
        require = {"REQUIRE_AUDIO_ELD": "1"}
        named = {"EXPECTED_AUDIO_MONITOR": "Desk TV"}
        for options in ({}, require, named, {**require, **named}):
            with self.subTest(options=options):
                result = subprocess.run(
                    ["bash", "-c", helpers + "run_hda_eld_probe() { return 1; }\n" + section + '\nexit "$FAIL"'],
                    env={"PATH": "/usr/bin:/bin", **options},
                    capture_output=True, text=True, timeout=10,
                )
                if options:
                    self.assertEqual(result.returncode, 1, result.stderr)
                    self.assertIn("FAIL: hda_hdmi_dp_eld_valid", result.stdout)
                else:
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertIn("SKIP:", result.stdout)

    def test_find_nvidia_render_node_continues_past_card_without_render_node(self) -> None:
        helpers = _source_helpers_snippet()
        with tempfile.TemporaryDirectory() as tmp:
            drm = Path(tmp)
            # First NVIDIA card has no render node; second NVIDIA card has renderD129.
            (drm / "card0/device/drm").mkdir(parents=True)
            (drm / "card0/device/vendor").write_text("0x10de\n")
            (drm / "card1/device/drm/renderD129").mkdir(parents=True)
            (drm / "card1/device/vendor").write_text("0x10de\n")
            p = subprocess.run(
                ["bash", "-c", f'DRM_SYSFS_ROOT="{drm}"\n{helpers}\nfind_nvidia_render_node'],
                capture_output=True, text=True, check=False,
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(p.stdout.strip(), "/dev/dri/renderD129")

    def test_mode_card_and_render_node_are_the_same_card(self) -> None:
        helpers = _source_helpers_snippet()
        with tempfile.TemporaryDirectory() as tmp:
            drm = Path(tmp)
            # card0: NVIDIA, no render node; card1: NVIDIA with renderD129 -> both helpers must name card1
            (drm / "card0/device/drm").mkdir(parents=True)
            (drm / "card0/device/vendor").write_text("0x10de\n")
            (drm / "card1/device/drm/renderD129").mkdir(parents=True)
            (drm / "card1/device/vendor").write_text("0x10de\n")
            p = subprocess.run(
                ["bash", "-c", f'DRM_SYSFS_ROOT="{drm}"\n{helpers}\nfind_nvidia_drm_card; find_nvidia_render_node'],
                capture_output=True, text=True, check=False,
            )
            self.assertEqual(p.stdout.split(), ["card1", "/dev/dri/renderD129"], p.stderr)
            # no render node anywhere: the card is still found (mode check), the render node is not
            (drm / "card1/device/drm/renderD129").rmdir()
            p = subprocess.run(
                ["bash", "-c", f'DRM_SYSFS_ROOT="{drm}"\n{helpers}\nfind_nvidia_drm_card; find_nvidia_render_node'],
                capture_output=True, text=True, check=False,
            )
            self.assertEqual(p.stdout.split(), ["card0"], p.stderr)
            self.assertNotEqual(p.returncode, 0)

    def test_two_nvidia_cards_are_ambiguous_for_egl_vulkan_cuda(self) -> None:
        text = SCRIPT.read_text(encoding="utf-8")
        for name in ("gl_depth_stencil_clear", "vulkan_nvidia_device", "cuda_coexistence_h2d_d2h"):
            self.assertIn(f'check_one_card --gpu "{name}"', text)
        helpers = _source_helpers_snippet()
        with tempfile.TemporaryDirectory() as tmp:
            pci = Path(tmp)
            # two NVIDIA display functions (one of them without any DRM card) + an NVIDIA audio function + an AMD GPU
            for dev, vendor, cls in (("0000:01:00.0", "0x10de", "0x030000"), ("0000:02:00.0", "0x10de", "0x030200"),
                                     ("0000:01:00.1", "0x10de", "0x040300"), ("0000:03:00.0", "0x1002", "0x030000")):
                (pci / dev).mkdir()
                (pci / dev / "vendor").write_text(vendor + "\n")
                (pci / dev / "class").write_text(cls + "\n")
            check_fn = re.search(r"^check\(\) \{.*?^\}\n", text, re.S | re.M).group(0)
            script = (f'PCI_SYSFS_ROOT="{pci}"\n{check_fn}\n{helpers}\nPASS=0\nFAIL=0\nGPU_PROBE_ABORTED=0\n'
                      'check_one_card --gpu "x_probe" true\necho "n=$(nvidia_card_count) fail=${FAIL} pass=${PASS}"\n')
            p = subprocess.run(["bash", "-c", script], capture_output=True, text=True, check=False)
            self.assertIn("FAIL: x_probe (2 NVIDIA cards: the tested card is ambiguous)", p.stdout, p.stderr)
            self.assertIn("n=2 fail=1 pass=0", p.stdout)
            (pci / "0000:02:00.0/vendor").write_text("0x1002\n")  # one NVIDIA display function: runs the check
            p = subprocess.run(["bash", "-c", script], capture_output=True, text=True, check=False)
            self.assertIn("PASS: x_probe", p.stdout, p.stderr)
            self.assertIn("n=1 fail=0 pass=1", p.stdout)

    def test_vaapi_probe_requires_a_decode_entrypoint_on_the_same_profile(self) -> None:
        probe = _source_helpers_snippet() + r"""
profiles=$1
diagnostics=$2
rc=$3
timeout() {
    [[ "$LIBVA_DRIVER_NAME:$NVD_BACKEND" == nvidia:direct ]] || return 9
    [[ "$*" == "-k 2 15 vainfo --display drm --device /dev/dri/renderD129" ]] || return 9
    printf '%s\n' "$profiles"
    printf '%s\n' "$diagnostics" >&2
    return "$rc"
}
run_vaapi_probe /dev/dri/renderD129
"""
        h264 = "      VAProfileH264High               :\tVAEntrypointVLD"
        encode = "VAProfileHEVCMain10 : VAEntrypointEncSliceLP"
        for profiles, diagnostics, status, expected in (
            (h264, "", 0, 0),
            (encode + "\nVAProfileHEVCMain444_10: VAEntrypointVLD", "", 0, 0),
            ("VAProfileAV1Profile0 : VAEntrypointVLD  ", "", 0, 0),
            (encode, "", 0, 1),
            (encode + "\nVAProfileVP9Profile0 : VAEntrypointVLD", "", 0, 1),
            ("warning: unsupported " + h264, "", 0, 1),
            (h264 + "Extra", "", 0, 1),
            ("", h264, 0, 1),
            (h264, "", 124, 124),
            (h264, "", 137, 137),
        ):
            with self.subTest(profiles=profiles, diagnostics=diagnostics, status=status):
                proc = subprocess.run(
                    ["bash", "-c", probe, "test", profiles, diagnostics, str(status)],
                    text=True, capture_output=True, check=False,
                )
                self.assertEqual(proc.returncode, expected, proc.stderr)
                if diagnostics:
                    self.assertIn(diagnostics, proc.stderr)

    def test_gpu_probes_use_kill_after_timeout(self) -> None:
        text = SCRIPT.read_text(encoding="utf-8")
        self.assertNotIn("timeout 15 ", text)
        self.assertIn("timeout -k 2 15 vulkaninfo", text)
        self.assertIn("timeout -k 2 15 vainfo", text)
        self.assertIn('[ "${vaapi_rc}" -eq 137 ]', text)


if __name__ == "__main__":
    unittest.main()
