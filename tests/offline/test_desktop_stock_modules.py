"""Boot-loader module selection in a private filesystem with recording commands."""
from pathlib import Path
import subprocess
import tempfile
import unittest

from test_uninstall_unbind_order import sandbox_works

ROOT = Path(__file__).resolve().parents[2]


def _render_boot_loader(settings: str) -> str:
    """The boot hook the installer writes with SETTINGS (shell assignments) as what it found out about the machine."""
    installer = (ROOT / "tools/install_desktop_boot.sh").read_text()
    renderer = installer.split("\n{\n    cat <<'EOF'\n#!/usr/bin/env bash\n", 1)
    renderer = "{\n    cat <<'EOF'\n#!/usr/bin/env bash\n" + renderer[1]
    renderer = renderer.split('\n} > "$(nv_rs_staged /usr/local/sbin/nvidia-rs-boot.sh)"\n', 1)[0] + "\n}\n"
    script = f'. "$1"\nPCI_BDF=0000:01:00.0\n{settings}\n' + renderer
    return subprocess.check_output(
        ["bash", "-c", script, "render", str(ROOT / "tools/desktop_release.sh")], text=True)


def _render_boot_loader_580() -> str:
    return _render_boot_loader("NV_RS_FORM=580")


def _run_boot_loader(work: Path) -> subprocess.CompletedProcess:
    """Runs WORK/loader with WORK's cmdline, sys, modules and firmware in place of the machine's, and WORK/hooks as the
    stand-ins for the commands it calls."""
    return subprocess.run(
        ["bwrap", "--unshare-all", "--die-with-parent", "--cap-drop", "ALL",
         "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
         "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64",
         "--dev", "/dev", "--tmpfs", "/run", "--bind", str(work), "/work",
         "--ro-bind", str(work / "sys"), "/sys",
         "--ro-bind", str(work / "cmdline"), "/proc/cmdline",
         "--ro-bind", str(work / "modules"), "/usr/lib/modules",
         "--ro-bind", str(work / "firmware"), "/usr/lib/firmware",
         "--clearenv", "--setenv", "PATH", "/usr/bin:/bin",
         "--setenv", "BASH_ENV", "/work/hooks",
         "/bin/bash", "/work/loader"],
        capture_output=True, text=True, timeout=5, check=False,
    )


@unittest.skipUnless(sandbox_works(), "requires bubblewrap and a usable namespace")
class DesktopStockModulesTests(unittest.TestCase):
    def test_stage1_loads_stock_modules_in_their_installed_format(self):
        # Run the installer's own hook renderer (the `{ ... } > /usr/local/sbin/nvidia-rs-boot.sh` block) for the 580
        # form, with tools/desktop_release.sh loaded for the helpers it embeds through `declare -f`, without installing
        # its units or boot files.
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            loader = _render_boot_loader_580()
            self.assertIn("nv_rs_load_stock_deps ()", loader)
            self.assertIn("nv_rs_stock_580_ko ()", loader)
            (work / "loader").write_text(loader)
            (work / "cmdline").write_text("nv_rs_desktop=stage1\n")
            (work / "sys/bus/pci/drivers/nvidia_rs/0000:01:00.0").mkdir(parents=True)
            for stock_dir in ("nvidia-580-open", "nvidia-580srv-open", "nvidia-580", "nvidia-580srv"):
                stock = work / "modules/test-kernel/kernel" / stock_dir
                stock.mkdir(parents=True)
                (work / "hooks").write_text(
                    "uname() { echo test-kernel; }\nmodprobe() { :; }\nmodinfo() { echo 580; }\n"
                    "mknod() { :; }\nudevadm() { :; }\n"
                    f"insmod() {{ case \"$1\" in */{stock_dir}/*) "
                    "echo \"$1\" >> /work/loaded; test -f \"$1\" ;; *) : ;; esac; }\n"
                )
                for ext in (".zst", ".xz", ".gz", ""):
                    with self.subTest(stock_dir=stock_dir, ext=ext):
                        files = [stock / (name + ".ko" + ext) for name in ("nvidia-modeset", "nvidia-drm")]
                        for file in files:
                            file.touch()
                        (work / "loaded").unlink(missing_ok=True)
                        proc = subprocess.run(
                            ["bwrap", "--unshare-all", "--die-with-parent", "--cap-drop", "ALL",
                             "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
                             "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64",
                             "--dev", "/dev", "--tmpfs", "/run", "--bind", tmp, "/work",
                             "--ro-bind", str(work / "sys"), "/sys",
                             "--ro-bind", str(work / "cmdline"), "/proc/cmdline",
                             "--ro-bind", str(work / "modules"), "/usr/lib/modules", "--clearenv",
                             "--setenv", "PATH", "/usr/bin:/bin", "--setenv", "BASH_ENV", "/work/hooks",
                             "/bin/bash", "/work/loader"], check=False, capture_output=True, text=True, timeout=5,
                        )
                        selected = [Path(line).name for line in (work / "loaded").read_text().splitlines()]
                        self.assertEqual(selected, [file.name for file in files])
                        self.assertEqual(proc.returncode, 0, proc.stderr)
                        for file in files:
                            file.unlink()
                stock.rmdir()

    def test_stage2_preserves_580_178_04_when_server_fw_missing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            loader = _render_boot_loader_580()
            (work / "loader").write_text(loader)
            (work / "cmdline").write_text("nv_rs_desktop=stage2\n")
            stock = work / "modules/test-kernel/kernel/nvidia-580srv-open"
            stock.mkdir(parents=True)
            (stock / "nvidia-modeset.ko.zst").touch()
            (stock / "nvidia-drm.ko.zst").touch()
            fw = work / "firmware/nvidia/580.178.04"
            fw.mkdir(parents=True)
            (fw / "gsp_ga10x.bin").touch()
            (work / "sys/bus/pci/drivers/nvidia_rs/0000:01:00.0").mkdir(parents=True)
            (work / "hooks").write_text(
                "uname() { echo test-kernel; }\n"
                "modprobe() { :; }\n"
                "modinfo() { echo 580.196.07; }\n"
                "mknod() { :; }\n"
                "udevadm() { :; }\n"
                "insmod() { echo \"$*\" >> /work/insmods; }\n"
            )
            proc = _run_boot_loader(work)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            insmods = (work / "insmods").read_text()
            self.assertIn("driver_version=580.178.04", insmods)
            self.assertNotIn("driver_version=580.196.07", insmods)

    def test_hook_missing_580_dir_detects_old_hook_layout(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            old_hook = work / "old-hook.sh"
            old_hook.write_text("FORM=580\nbase=\"/lib/modules/$1/kernel/nvidia-580-open/$2.ko\"\n")
            new_hook = work / "new-hook.sh"
            new_hook.write_text(_render_boot_loader_580())

            release_sh = Path(__file__).resolve().parents[2] / "tools/desktop_release.sh"
            for hook, stock_dir, expected_rc in (
                (old_hook, "nvidia-580-open", 1),
                (old_hook, "nvidia-580", 0),
                (old_hook, "nvidia-580srv-open", 0),
                (new_hook, "nvidia-580", 1),
                (new_hook, "nvidia-580srv-open", 1),
            ):
                proc = subprocess.run(
                    ["bash", "-c",
                     f'. "{release_sh}"; NV_RS_BOOT_HOOK="{hook}"; nv_rs_hook_missing_580_dir "{stock_dir}"'],
                    check=False, capture_output=True, text=True, timeout=5,
                )
                self.assertEqual(proc.returncode, expected_rc, (hook, stock_dir, proc.stderr))

    def test_stock_580_ko_requires_matched_pair_in_same_tree(self) -> None:
        release_sh = Path(__file__).resolve().parents[2] / "tools/desktop_release.sh"
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            # Split layout: modeset in nvidia-580-open, drm in nvidia-580srv-open -> Stage 1 pair
            # resolver must NOT mix them, while single-module lookup still finds modeset for Stage 2.
            (work / "modules/test-kernel/kernel/nvidia-580-open").mkdir(parents=True)
            (work / "modules/test-kernel/kernel/nvidia-580srv-open").mkdir(parents=True)
            (work / "modules/test-kernel/kernel/nvidia-580-open/nvidia-modeset.ko.zst").touch()
            (work / "modules/test-kernel/kernel/nvidia-580srv-open/nvidia-drm.ko.zst").touch()
            proc = subprocess.run(
                ["bwrap", "--unshare-all", "--die-with-parent", "--cap-drop", "ALL",
                 "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
                 "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64",
                 "--ro-bind", str(work / "modules"), "/usr/lib/modules",
                 "--ro-bind", str(release_sh), "/release.sh",
                 "--clearenv", "--setenv", "PATH", "/usr/bin:/bin",
                 "/bin/bash", "-c",
                 '. /release.sh; nv_rs_stock_580_pair_ko test-kernel nvidia-modeset; '
                 'nv_rs_stock_580_pair_ko test-kernel nvidia-drm; '
                 'nv_rs_stock_580_ko test-kernel nvidia-modeset'],
                capture_output=True, text=True, timeout=5, check=True,
            )
            self.assertEqual(proc.stdout.splitlines(), [
                "/lib/modules/test-kernel/kernel/nvidia-580-open/nvidia-modeset.ko",
                "/lib/modules/test-kernel/kernel/nvidia-580-open/nvidia-drm.ko",
                "/lib/modules/test-kernel/kernel/nvidia-580-open/nvidia-modeset.ko.zst",
            ])

            # Adding nvidia-modeset.ko.zst to nvidia-580srv-open completes that tree -> both come from it.
            (work / "modules/test-kernel/kernel/nvidia-580srv-open/nvidia-modeset.ko.zst").touch()
            proc2 = subprocess.run(
                ["bwrap", "--unshare-all", "--die-with-parent", "--cap-drop", "ALL",
                 "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
                 "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64",
                 "--ro-bind", str(work / "modules"), "/usr/lib/modules",
                 "--ro-bind", str(release_sh), "/release.sh",
                 "--clearenv", "--setenv", "PATH", "/usr/bin:/bin",
                 "/bin/bash", "-c",
                 '. /release.sh; nv_rs_stock_580_pair_ko test-kernel nvidia-modeset; '
                 'nv_rs_stock_580_pair_ko test-kernel nvidia-drm'],
                capture_output=True, text=True, timeout=5, check=True,
            )
            self.assertEqual(proc2.stdout.splitlines(), [
                "/lib/modules/test-kernel/kernel/nvidia-580srv-open/nvidia-modeset.ko.zst",
                "/lib/modules/test-kernel/kernel/nvidia-580srv-open/nvidia-drm.ko.zst",
            ])

    def test_stage1_loads_a_580_dkms_build(self) -> None:
        # Debian, Linux Mint and NVIDIA's own installer leave the stock modules in updates/dkms, with no
        # kernel/nvidia-580* tree. The tree's name does not state the release, so the modules' version decides.
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            (work / "loader").write_text(_render_boot_loader_580())
            (work / "cmdline").write_text("nv_rs_desktop=stage1\n")
            (work / "sys/bus/pci/drivers/nvidia_rs/0000:01:00.0").mkdir(parents=True)
            dkms = work / "modules/test-kernel/updates/dkms"
            dkms.mkdir(parents=True)
            files = [dkms / (name + ".ko.zst") for name in ("nvidia-modeset", "nvidia-drm")]
            for file in files:
                file.touch()
            (work / "hooks").write_text(
                "uname() { echo test-kernel; }\nmodprobe() { :; }\nmknod() { :; }\nudevadm() { :; }\n"
                "modinfo() { case \"${!#}\" in */updates/dkms/*.ko) echo 550.163.01 ;; "
                "*/updates/dkms/nvidia-drm.ko.zst) cat /work/drm-version ;; *) cat /work/version ;; esac; }\n"
                "insmod() { case \"$1\" in */nvidia-modeset.ko*|*/nvidia-drm.ko*) "
                "echo \"$1\" >> /work/loaded; test -f \"$1\" ;; *) : ;; esac; }\n"
            )

            def boot(version: str, drm_version: str | None = None) -> tuple[int, list[str]]:
                (work / "version").write_text(version + "\n")
                (work / "drm-version").write_text((drm_version or version) + "\n")
                (work / "loaded").unlink(missing_ok=True)
                proc = subprocess.run(
                    ["bwrap", "--unshare-all", "--die-with-parent", "--cap-drop", "ALL",
                     "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
                     "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64",
                     "--dev", "/dev", "--tmpfs", "/run", "--bind", tmp, "/work",
                     "--ro-bind", str(work / "sys"), "/sys",
                     "--ro-bind", str(work / "cmdline"), "/proc/cmdline",
                     "--ro-bind", str(work / "modules"), "/usr/lib/modules", "--clearenv",
                     "--setenv", "PATH", "/usr/bin:/bin", "--setenv", "BASH_ENV", "/work/hooks",
                     "/bin/bash", "/work/loader"], check=False, capture_output=True, text=True, timeout=5,
                )
                loaded = work / "loaded"
                return proc.returncode, loaded.read_text().splitlines() if loaded.exists() else []

            rc, loaded = boot("580.178.04")
            self.assertEqual(rc, 0)
            self.assertEqual(loaded, ["/lib/modules/test-kernel/updates/dkms/" + file.name for file in files])

            # A DKMS build of another release is not a 580 stock module: Stage 1 stops before it loads anything.
            rc, loaded = boot("550.163.01")
            self.assertNotEqual(rc, 0)
            self.assertEqual(loaded, [])

            # DKMS shares one directory across point releases. Reject a mixed pair before either insmod.
            rc, loaded = boot("580.178.04", "580.196.07")
            self.assertNotEqual(rc, 0)
            self.assertEqual(loaded, [])

            # A leftover of another release in one compression form does not hide the 580 build in the next.
            for file in files:
                file.with_suffix("").touch()
            rc, loaded = boot("580.178.04")
            self.assertEqual(rc, 0)
            self.assertEqual(loaded, ["/lib/modules/test-kernel/updates/dkms/" + file.name for file in files])

            # A complete Ubuntu tree still comes first.
            ubuntu = work / "modules/test-kernel/kernel/nvidia-580-open"
            ubuntu.mkdir(parents=True)
            for file in files:
                (ubuntu / file.name).touch()
            rc, loaded = boot("580.178.04")
            self.assertEqual(rc, 0)
            self.assertEqual(loaded, ["/lib/modules/test-kernel/kernel/nvidia-580-open/" + file.name for file in files])

    @staticmethod
    def _stage2_driver_version(firmware: dict, device: str | None = None) -> tuple[str, str]:
        """Run the rendered 580 hook's Stage 2 with a 580.196.07 server-layout nvidia-modeset.ko, firmware
        {release: [file names]} and the target's PCI device ID; return (its insmod lines, its stderr)."""
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            (work / "loader").write_text(_render_boot_loader_580())
            (work / "cmdline").write_text("nv_rs_desktop=stage2\n")
            stock = work / "modules/test-kernel/kernel/nvidia-580srv-open"
            stock.mkdir(parents=True)
            (stock / "nvidia-modeset.ko.zst").touch()
            for release, names in firmware.items():
                fw = work / "firmware/nvidia" / release
                fw.mkdir(parents=True)
                for name in names:
                    (fw / name).touch()
            (work / "sys/bus/pci/drivers/nvidia_rs/0000:01:00.0").mkdir(parents=True)
            if device is not None:
                pci = work / "sys/bus/pci/devices/0000:01:00.0"
                pci.mkdir(parents=True)
                (pci / "device").write_text(device + "\n")
            (work / "hooks").write_text(
                "uname() { echo test-kernel; }\n"
                "modprobe() { :; }\n"
                "modinfo() { test -f \"$3\" && echo 580.196.07; }\n"
                "mknod() { :; }\n"
                "udevadm() { :; }\n"
                "insmod() { echo \"$*\" >> /work/insmods; }\n"
            )
            proc = _run_boot_loader(work)
            if proc.returncode != 0:
                raise AssertionError(proc.stderr)
            return (work / "insmods").read_text(), proc.stderr

    def test_stage2_discovers_server_version_without_stock_drm(self) -> None:
        insmods, _ = self._stage2_driver_version({"580.196.07": ["gsp_ga10x.bin"]})
        self.assertIn("driver_version=580.196.07", insmods)

    def test_stage2_hook_checks_the_target_gpus_container(self) -> None:
        # The generated hook carries nv_rs_fw_container: only the other container's image at the preferred
        # 580.196.07 does not count, so the hook falls back to the 580.178.04 image of the GPU's own container.
        for device, own, other in (("0x2684", "gsp_ga10x.bin", "gsp_tu10x.bin"),   # AD102
                                   ("0x1e87", "gsp_tu10x.bin", "gsp_ga10x.bin")):  # TU104
            with self.subTest(device=device):
                insmods, stderr = self._stage2_driver_version(
                    {"580.196.07": [other], "580.178.04": [own]}, device)
                self.assertNotIn("command not found", stderr)
                self.assertIn("driver_version=580.178.04", insmods)

    def test_a_driver_profile_stage2_loads_no_stock_module(self) -> None:
        # Stage 1 needs the stock modules and the bridge of the installed release; Stage 2 loads its own modules on an
        # nvidia_rs of that release whatever the stock modules have become since.
        release = "615.71.09"
        for stage, stock, loaded in (
            ("stage2", "620.85.02", ["nvidia_rs.ko", "nvidia_rs_modeset.ko", "nvidia_rs_drm.ko"]),
            ("stage1", "620.85.02", []),
            ("stage1", release, ["nvidia_rs.ko", "nvidia_rs_modeset_bridge.ko", "nvidia-modeset.ko", "nvidia-drm.ko"]),
        ):
            with self.subTest(stage=stage, stock=stock), tempfile.TemporaryDirectory() as tmp:
                work = Path(tmp)
                (work / "loader").write_text(_render_boot_loader(
                    f"NV_RS_FORM=615\nNV_RS_RELEASE={release}\nKVER=test-kernel\n"
                    "STOCK_MODESET=/work/stock/nvidia-modeset.ko\nSTOCK_DRM=/work/stock/nvidia-drm.ko"))
                (work / "cmdline").write_text(f"nv_rs_desktop={stage}\n")
                for directory in ("modules", "firmware", "stock", "sys/bus/pci/drivers/nvidia_rs/0000:01:00.0"):
                    (work / directory).mkdir(parents=True)
                for name in ("nvidia-modeset.ko", "nvidia-drm.ko"):
                    (work / "stock" / name).touch()
                (work / "hooks").write_text(
                    "uname() { echo test-kernel; }\nmodprobe() { :; }\nmknod() { :; }\nudevadm() { :; }\n"
                    "modinfo() { case \"$*\" in *'-F depends'*) ;; "
                    f"*/work/stock/*) echo {stock} ;; *) echo {release} ;; esac; }}\n"
                    "insmod() { echo \"$*\" >> /work/insmods; }\n"
                )
                proc = _run_boot_loader(work)
                self.assertEqual(proc.returncode == 0, bool(loaded), proc.stderr)
                insmods = (work / "insmods").read_text().splitlines() if (work / "insmods").exists() else []
                self.assertEqual([Path(line.split()[0]).name for line in insmods], loaded, proc.stderr)
                if loaded:
                    self.assertIn(f"ga10x_gsp_rm={release} driver_version={release}", insmods[0])
                else:
                    self.assertIn(f"nvidia-modeset.ko is version '{stock}', not {release}", proc.stderr)

    def test_gsp_image_present_maps_non_196_580_releases_to_580_178_04(self) -> None:
        release_sh = Path(__file__).resolve().parents[2] / "tools/desktop_release.sh"
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            # Only 580.178.04 firmware exists (no 580.126.09 directory).
            fw = work / "firmware/nvidia/580.178.04"
            fw.mkdir(parents=True)
            (fw / "gsp_ga10x.bin").touch()
            for ver, expected_rc in (
                ("580.126.09", 0),  # maps to 580.178.04 -> present
                ("580.178.04", 0),  # present
                ("580.196.07", 1),  # stays 580.196.07 -> absent
            ):
                proc = subprocess.run(
                    ["bwrap", "--unshare-all", "--die-with-parent", "--cap-drop", "ALL",
                     "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
                     "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64",
                     "--dev", "/dev",
                     "--ro-bind", str(work / "firmware"), "/usr/lib/firmware",
                     "--ro-bind", str(release_sh), "/release.sh",
                     "--clearenv", "--setenv", "PATH", "/usr/bin:/bin",
                     "/bin/bash", "-c",
                     f'. /release.sh; nv_rs_gsp_image_present test-kernel "{ver}" 0000:01:00.0'],
                    check=False, capture_output=True, text=True, timeout=5,
                )
                self.assertEqual(proc.returncode, expected_rc, (ver, proc.stderr))

            # GA100 (0x20b0) uses gsp_tu10x.bin and downgrades 580.196.07 -> 580.178.04.
            (fw / "gsp_tu10x.bin").touch()
            pci_dev = work / "pci/0000:01:00.0"
            pci_dev.mkdir(parents=True)
            (pci_dev / "device").write_text("0x20b0\n")
            proc_ga100 = subprocess.run(
                ["bwrap", "--unshare-all", "--die-with-parent", "--cap-drop", "ALL",
                 "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
                 "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64",
                 "--dev", "/dev",
                 "--ro-bind", str(work / "firmware"), "/usr/lib/firmware",
                 "--ro-bind", str(work / "pci"), "/pci",
                 "--ro-bind", str(release_sh), "/release.sh",
                 "--clearenv", "--setenv", "PATH", "/usr/bin:/bin",
                 "--setenv", "NV_RS_PCI_SYSFS", "/pci",
                 "/bin/bash", "-c",
                 '. /release.sh; nv_rs_gsp_image_present test-kernel "580.196.07" 0000:01:00.0'],
                check=False, capture_output=True, text=True, timeout=5,
            )
            self.assertEqual(proc_ga100.returncode, 0, proc_ga100.stderr)


if __name__ == "__main__":
    unittest.main()
