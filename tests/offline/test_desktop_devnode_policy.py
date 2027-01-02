"""Offline tests for desktop boot/reload device-node policy helpers (PR B of #1970 split)."""
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
DESKTOP_RELEASE = ROOT / "tools/desktop_release.sh"
INSTALL_BOOT = ROOT / "tools/install_desktop_boot.sh"
UNINSTALL_BOOT = ROOT / "tools/uninstall_desktop_boot.sh"
RELOAD_STAGE1 = ROOT / "tools/reload_stage1.sh"


@unittest.skipUnless(shutil.which("bash"), "requires bash")
class DesktopDevnodePolicy(unittest.TestCase):
    def run_bash(self, body, env=None):
        full_env = {"PATH": "/usr/bin:/bin"}
        if env:
            full_env.update(env)
        script = f"set -euo pipefail\nsource {shlex.quote(str(DESKTOP_RELEASE))}\n{body}\n"
        return subprocess.run(
            ["bash", "-c", script],
            check=False, env=full_env,
            capture_output=True,
            text=True,
            timeout=5,
        )

    def test_is_u32_dec_boundaries(self):
        valid = ["0", "0000", "44", "438", "1000", "4294967295", "00004294967295"]
        invalid = ["", "-1", "+1", "0x10", "4294967296", "18446744073709551621", "abc", "12 34"]
        for val in valid:
            p = self.run_bash(f"nv_rs_is_u32_dec {val!r}")
            self.assertEqual(p.returncode, 0, f"expected valid: {val!r}, stderr={p.stderr}")
        for val in invalid:
            p = self.run_bash(f"nv_rs_is_u32_dec {val!r}")
            self.assertNotEqual(p.returncode, 0, f"expected invalid: {val!r}")

    def test_load_devnode_policy_valid_and_masked(self):
        with tempfile.TemporaryDirectory() as td:
            params = Path(td) / "params"
            params.write_text(
                "ModifyDeviceFiles: 0\nDeviceFileUID: 1000\nDeviceFileGID: 44\nDeviceFileMode: 4016\n",
                encoding="utf-8",
            )
            p = self.run_bash(
                'nv_rs_load_devnode_policy && printf "%s:%s:%s\\n" "$NV_RS_DEVFILE_UID" "$NV_RS_DEVFILE_GID" "$NV_RS_DEVFILE_MODE_OCT"',
                env={"NV_RS_PROC_PARAMS": str(params)},
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            # 4016 = 07660 octal; masked with 0666 -> 0660
            self.assertEqual(p.stdout.strip(), "1000:44:0660")

            params.write_text(
                "DeviceFileUID: 0\nDeviceFileGID: 0\nDeviceFileMode: 0\n",
                encoding="utf-8",
            )
            p = self.run_bash(
                'nv_rs_load_devnode_policy && printf "%s:%s:%s\\n" "$NV_RS_DEVFILE_UID" "$NV_RS_DEVFILE_GID" "$NV_RS_DEVFILE_MODE_OCT"',
                env={"NV_RS_PROC_PARAMS": str(params)},
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(p.stdout.strip(), "0:0:0000")

    def test_load_devnode_policy_sysfs_fallback_and_fail_closed(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            missing = root / "no-such-params"
            p = self.run_bash(
                'nv_rs_load_devnode_policy && printf "%s:%s:%s:%s\\n" "$NV_RS_DEVFILE_POLICY_PRESENT" "$NV_RS_DEVFILE_UID" "$NV_RS_DEVFILE_GID" "$NV_RS_DEVFILE_MODE_OCT"',
                env={"NV_RS_PROC_PARAMS": str(missing)},
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(p.stdout.strip(), "0:0:0:0600")

            # When procfs is absent (e.g. CONFIG_PROC_FS=n), falls back to live sysfs parameters.
            sysfs_dir = root / "sysfs"
            sysfs_dir.mkdir()
            (sysfs_dir / "NVreg_DeviceFileUID").write_text("1000\n", encoding="utf-8")
            (sysfs_dir / "NVreg_DeviceFileGID").write_text("44\n", encoding="utf-8")
            (sysfs_dir / "NVreg_DeviceFileMode").write_text("432\n", encoding="utf-8")
            p = self.run_bash(
                'nv_rs_load_devnode_policy && printf "%s:%s:%s:%s\\n" "$NV_RS_DEVFILE_POLICY_PRESENT" "$NV_RS_DEVFILE_UID" "$NV_RS_DEVFILE_GID" "$NV_RS_DEVFILE_MODE_OCT"',
                env={
                    "NV_RS_PROC_PARAMS": str(missing),
                    "NV_RS_MODULE_PARAMS_DIR": str(sysfs_dir),
                },
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(p.stdout.strip(), "1:1000:44:0660")

            incomplete = root / "incomplete"
            incomplete.write_text("DeviceFileUID: 1000\nDeviceFileGID: 44\n", encoding="utf-8")
            p = self.run_bash("nv_rs_load_devnode_policy", env={"NV_RS_PROC_PARAMS": str(incomplete)})
            self.assertNotEqual(p.returncode, 0)

            overflow = root / "overflow"
            overflow.write_text(
                "DeviceFileUID: 4294967296\nDeviceFileGID: 0\nDeviceFileMode: 438\n",
                encoding="utf-8",
            )
            p = self.run_bash("nv_rs_load_devnode_policy", env={"NV_RS_PROC_PARAMS": str(overflow)})
            self.assertNotEqual(p.returncode, 0)

            sentinel = root / "sentinel"
            sentinel.write_text(
                "DeviceFileUID: 4294967295\nDeviceFileGID: 0\nDeviceFileMode: 432\n",
                encoding="utf-8",
            )
            p = self.run_bash("nv_rs_load_devnode_policy", env={"NV_RS_PROC_PARAMS": str(sentinel)})
            self.assertNotEqual(p.returncode, 0)

    def test_udev_devnode_policy_emissions_and_fail_closed(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            # Absent sysfs (e.g. stock nvidia.ko boot or older nvidia_rs.ko): emit nothing, rc=0.
            empty_dir = root / "empty"
            empty_dir.mkdir()
            p = self.run_bash(
                "nv_rs_udev_devnode_policy",
                env={"NV_RS_MODULE_PARAMS_DIR": str(empty_dir)},
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(p.stdout, "")

            # Mode=0 (udev-only) emits nothing; every valid non-zero rw mode (root-owned or non-root)
            # emits udev IMPORT{program} properties so install-time triggers also tighten stale nodes.
            cases_silent = [
                ("0", "0", "0"),      # Mode=0: udev-only provisioning
                ("1000", "44", "0"),  # Mode=0: udev-only provisioning
            ]
            for uid, gid, mode in cases_silent:
                with self.subTest(uid=uid, gid=gid, mode=mode):
                    pdir = root / f"silent_{uid}_{gid}_{mode}"
                    pdir.mkdir()
                    (pdir / "NVreg_DeviceFileUID").write_text(f"{uid}\n", encoding="utf-8")
                    (pdir / "NVreg_DeviceFileGID").write_text(f"{gid}\n", encoding="utf-8")
                    (pdir / "NVreg_DeviceFileMode").write_text(f"{mode}\n", encoding="utf-8")
                    p = self.run_bash(
                        "nv_rs_udev_devnode_policy",
                        env={"NV_RS_MODULE_PARAMS_DIR": str(pdir)},
                    )
                    self.assertEqual(p.returncode, 0, p.stderr)
                    self.assertEqual(p.stdout, "")

            cases_emit = [
                ("0", "0", "438", "0", "0", "0666"),
                ("0", "0", "384", "0", "0", "0600"),
                ("1000", "44", "432", "1000", "44", "0660"),
                ("0", "44", "432", "0", "44", "0660"),
                ("1000", "0", "4016", "1000", "0", "0660"),
            ]
            for uid, gid, mode, exp_uid, exp_gid, exp_mode in cases_emit:
                with self.subTest(uid=uid, gid=gid, mode=mode):
                    pdir = root / f"emit_{uid}_{gid}_{mode}"
                    pdir.mkdir()
                    (pdir / "NVreg_DeviceFileUID").write_text(f"{uid}\n", encoding="utf-8")
                    (pdir / "NVreg_DeviceFileGID").write_text(f"{gid}\n", encoding="utf-8")
                    (pdir / "NVreg_DeviceFileMode").write_text(f"{mode}\n", encoding="utf-8")
                    p = self.run_bash(
                        "nv_rs_udev_devnode_policy",
                        env={"NV_RS_MODULE_PARAMS_DIR": str(pdir)},
                    )
                    self.assertEqual(p.returncode, 0, p.stderr)
                    self.assertEqual(
                        p.stdout.splitlines(),
                        [
                            "NV_RS_DEVFILE_APPLY=1",
                            f"NV_RS_DEVFILE_UID={exp_uid}",
                            f"NV_RS_DEVFILE_GID={exp_gid}",
                            f"NV_RS_DEVFILE_MODE={exp_mode}",
                        ],
                    )

            # Invalid/sentinel sysfs fails closed with non-zero rc and empty stdout.
            bad_dir = root / "bad_sentinel"
            bad_dir.mkdir()
            (bad_dir / "NVreg_DeviceFileUID").write_text("4294967295\n", encoding="utf-8")
            (bad_dir / "NVreg_DeviceFileGID").write_text("0\n", encoding="utf-8")
            (bad_dir / "NVreg_DeviceFileMode").write_text("432\n", encoding="utf-8")
            p = self.run_bash(
                "nv_rs_udev_devnode_policy",
                env={"NV_RS_MODULE_PARAMS_DIR": str(bad_dir)},
            )
            self.assertNotEqual(p.returncode, 0)
            self.assertEqual(p.stdout, "")

    def test_parse_u32_any_matches_kernel_kstrtouint(self):
        valid = [
            ("0", "0"),
            ("+0", "0"),
            ("00", "0"),
            ("432", "432"),
            ("+432", "432"),
            ("0660", "432"),
            ("+0660", "432"),
            ("0x1b0", "432"),
            ("+0x1b0", "432"),
            ("0X000001B0", "432"),
            ("037777777777", "4294967295"),
            ("0xffffffff", "4294967295"),
        ]
        invalid = [
            "",
            "+",
            "++1",
            "-1",
            "08",
            "09",
            "+08",
            "078",
            "0x",
            "0xg",
            "040000000000",
            "0x100000000",
            "4294967296",
        ]
        for raw, expected in valid:
            with self.subTest(raw=raw):
                p = self.run_bash(f"nv_rs_parse_u32_any {shlex.quote(raw)}")
                self.assertEqual(p.returncode, 0, f"{raw!r}: {p.stderr}")
                self.assertEqual(p.stdout.strip(), expected)
        for raw in invalid:
            with self.subTest(raw=raw):
                p = self.run_bash(f"nv_rs_parse_u32_any {shlex.quote(raw)}")
                self.assertNotEqual(p.returncode, 0, f"expected invalid: {raw!r}")

    def _make_mock_bin(self, root, *, chown_status=0):
        bin_dir = root / "bin"
        bin_dir.mkdir(exist_ok=True)
        for name in ("chmod", "chown"):
            cmd = bin_dir / name
            status = chown_status if name == "chown" else 0
            cmd.write_text(
                '#!/bin/sh\n'
                'printf "%s\\n" "${0##*/} $*" >> "$CMD_LOG"\n'
                f'exit {status}\n',
                encoding="utf-8",
            )
            cmd.chmod(0o755)
        rm_cmd = bin_dir / "rm"
        rm_cmd.write_text(
            '#!/bin/sh\nprintf "rm %s\\n" "$*" >> "$CMD_LOG"\nexit 0\n',
            encoding="utf-8",
        )
        rm_cmd.chmod(0o755)
        return bin_dir

    def test_apply_devnode_policy_order_symlink_skip_and_fallbacks(self):
        if not Path("/dev/null").is_char_device():
            self.skipTest("/dev/null char device not available")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            bin_dir = self._make_mock_bin(root)
            log = root / "cmd.log"
            link = root / "dev-link"
            link.symlink_to("/dev/null")
            p = self.run_bash(
                f'NV_RS_DEVFILE_POLICY_PRESENT=1 NV_RS_DEVFILE_UID=1000 NV_RS_DEVFILE_GID=44 NV_RS_DEVFILE_MODE_OCT=0660\n'
                f'nv_rs_apply_devnode_policy {shlex.quote(str(link))}\n'
                f'nv_rs_apply_devnode_policy /dev/null\n',
                env={"PATH": f"{bin_dir}:/usr/bin:/bin", "CMD_LOG": str(log)},
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(
                log.read_text(encoding="utf-8").splitlines(),
                [
                    "chmod 0000 /dev/null",
                    "chown --no-dereference 1000:44 /dev/null",
                    "chmod 0660 /dev/null",
                ],
            )

            # Absent policy or Mode=0 falls back to root-only 0:0/0600 on freshly created nodes.
            for present, uid, gid, mode_oct in (
                ("0", "1000", "44", "0660"),
                ("1", "1000", "44", "0000"),
            ):
                with self.subTest(present=present, mode_oct=mode_oct):
                    log.unlink()
                    p = self.run_bash(
                        f'NV_RS_DEVFILE_POLICY_PRESENT={present} NV_RS_DEVFILE_UID={uid} '
                        f'NV_RS_DEVFILE_GID={gid} NV_RS_DEVFILE_MODE_OCT={mode_oct}\n'
                        'nv_rs_apply_devnode_policy /dev/null\n',
                        env={"PATH": f"{bin_dir}:/usr/bin:/bin", "CMD_LOG": str(log)},
                    )
                    self.assertEqual(p.returncode, 0, p.stderr)
                    self.assertEqual(
                        log.read_text(encoding="utf-8").splitlines(),
                        [
                            "chmod 0000 /dev/null",
                            "chown --no-dereference 0:0 /dev/null",
                            "chmod 0600 /dev/null",
                        ],
                    )

    def test_created_node_cleanup_on_chown_failure(self):
        if not Path("/dev/null").is_char_device():
            self.skipTest("/dev/null char device not available")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            bin_dir = self._make_mock_bin(root, chown_status=1)
            log = root / "cmd.log"
            p = self.run_bash(
                'NV_RS_DEVFILE_POLICY_PRESENT=1 NV_RS_DEVFILE_UID=1000 NV_RS_DEVFILE_GID=44 NV_RS_DEVFILE_MODE_OCT=0660\n'
                'rc=0; nv_rs_apply_devnode_policy /dev/null || rc=$?\n'
                'printf "rc=%d\\n" "$rc"\n',
                env={"PATH": f"{bin_dir}:/usr/bin:/bin", "CMD_LOG": str(log)},
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(p.stdout.strip(), "rc=1")
            self.assertEqual(
                log.read_text(encoding="utf-8").splitlines(),
                [
                    "chmod 0000 /dev/null",
                    "chown --no-dereference 1000:44 /dev/null",
                    "rm -f /dev/null",
                ],
            )

    def test_embedded_helpers_pass_bash_syntax_check(self):
        for fn_list in (
            "nv_rs_is_u32_dec nv_rs_load_devnode_policy_sysfs nv_rs_udev_devnode_policy",
            "nv_rs_kernel_params nv_rs_is_u32_dec nv_rs_parse_u32_any nv_rs_split_option_tokens "
            "nv_rs_record_devfile_opt nv_rs_parse_modprobe_conf_file nv_rs_collect_configured_devfile_args "
            "nv_rs_devfile_args_are_defaults nv_rs_ko_has_params nv_rs_filter_devfile_args_for_ko "
            "nv_rs_filter_configured_devfile_args nv_rs_filter_loaded_devfile_args "
            "nv_rs_load_devnode_policy_sysfs nv_rs_load_devnode_policy nv_rs_apply_devnode_policy",
        ):
            p = self.run_bash(f"declare -f {fn_list}")
            self.assertEqual(p.returncode, 0, p.stderr)
            with tempfile.TemporaryDirectory() as td:
                snippet = Path(td) / "embedded.sh"
                snippet.write_text("#!/bin/bash\nset -euo pipefail\n" + p.stdout, encoding="utf-8")
                chk = subprocess.run(["bash", "-n", str(snippet)], check=False, capture_output=True, text=True, timeout=5)
                self.assertEqual(chk.returncode, 0, chk.stderr)

    def test_collect_configured_devfile_args_from_modprobe_and_cmdline(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            etc_dir = root / "etc_modprobe.d"
            lib_dir = root / "lib_modprobe.d"
            etc_dir.mkdir()
            lib_dir.mkdir()
            # Lower-priority lib dir has a file shadowed by /dev/null in etc_dir, plus a base rule.
            (lib_dir / "10-masked.conf").write_text(
                "options nvidia_rs NVreg_DeviceFileUID=9999\n",
                encoding="utf-8",
            )
            (etc_dir / "10-masked.conf").symlink_to("/dev/null")
            (lib_dir / "20-base.conf").write_text(
                "# comment \\\n"
                "options nvidia_rs NVreg_DeviceFileUID=8888\n"
                'options nvidia_rs NVreg_DeviceFileUID=1000 NVreg_DeviceFileMode=bogus \\\n'
                '  NVreg_RegistryDwords="Foo=1; NVreg_DeviceFileMode=0600"\n',
                encoding="utf-8",
            )
            (etc_dir / "30-override.conf").write_text(
                '  options\tnvidia-rs\tNVreg-DeviceFileGID="44" NVreg_DeviceFileMode=+0x1b0\n',
                encoding="utf-8",
            )
            cmdline = root / "cmdline"
            cmdline.write_text("root=/dev/sda1 quiet\n", encoding="utf-8")
            base_env = {
                "NV_RS_MODPROBE_CONFIG_DIR": f"{etc_dir}:{lib_dir}",
                "NV_RS_PROC_CMDLINE": str(cmdline),
            }
            p = self.run_bash(
                'nv_rs_collect_configured_devfile_args && printf "%s\\n" "${NV_RS_CONFIGURED_DEVFILE_ARGS[@]}"',
                env=base_env,
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(
                p.stdout.splitlines(),
                [
                    "NVreg_DeviceFileUID=1000",
                    "NVreg_DeviceFileGID=44",
                    "NVreg_DeviceFileMode=432",
                ],
            )

            # /proc/cmdline overrides modprobe.d (including replacing a stale invalid modprobe value).
            (etc_dir / "30-override.conf").unlink()
            (lib_dir / "20-base.conf").write_text(
                'options nvidia_rs NVreg_DeviceFileUID=1000 NVreg-DeviceFileGID="44" NVreg_DeviceFileMode=bogus\n',
                encoding="utf-8",
            )
            cmdline.write_text(
                "root=/dev/sda1 nvidia_rs.NVreg_DeviceFileMode=+0600 nvidia-rs.NVreg_DeviceFileUID=2000\n",
                encoding="utf-8",
            )
            p = self.run_bash(
                'nv_rs_collect_configured_devfile_args && printf "%s\\n" "${NV_RS_CONFIGURED_DEVFILE_ARGS[@]}"',
                env=base_env,
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(
                p.stdout.splitlines(),
                [
                    "NVreg_DeviceFileUID=2000",
                    "NVreg_DeviceFileGID=44",
                    "NVreg_DeviceFileMode=384",
                ],
            )

            # --cmdline overrides /proc/cmdline (used by installer/reload GRUB entry checks).
            p = self.run_bash(
                'nv_rs_collect_configured_devfile_args --cmdline "root=/dev/sda1 nvidia_rs.NVreg_DeviceFileMode=0666" && '
                'printf "%s\\n" "${NV_RS_CONFIGURED_DEVFILE_ARGS[@]}"',
                env=base_env,
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(
                p.stdout.splitlines(),
                [
                    "NVreg_DeviceFileUID=1000",
                    "NVreg_DeviceFileGID=44",
                    "NVreg_DeviceFileMode=438",
                ],
            )

            # Unrelated single quote (apostrophe), double-quoted args, trailing unclosed quote,
            # and bare "--" init separator match Linux lib/cmdline.c next_arg() + parse_args().
            (lib_dir / "20-base.conf").write_text("", encoding="utf-8")
            cmdline.write_text(
                'root=/dev/sda1 foo=it\'s acpi_osi="Windows 2020" '
                'nvidia_rs.NVreg_DeviceFileMode="0600" -- nvidia_rs.NVreg_DeviceFileMode=0666\n',
                encoding="utf-8",
            )
            p = self.run_bash(
                'nv_rs_collect_configured_devfile_args && printf "%s\\n" "${NV_RS_CONFIGURED_DEVFILE_ARGS[@]}"',
                env=base_env,
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(p.stdout.splitlines(), ["NVreg_DeviceFileMode=384"])

            # Trailing unclosed quote later on /proc/cmdline does not drop earlier DeviceFile overrides.
            cmdline.write_text(
                'root=/dev/sda1 nvidia_rs.NVreg_DeviceFileMode=0600 broken="unclosed\n',
                encoding="utf-8",
            )
            p = self.run_bash(
                'nv_rs_collect_configured_devfile_args && printf "%s\\n" "${NV_RS_CONFIGURED_DEVFILE_ARGS[@]}"',
                env=base_env,
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(p.stdout.splitlines(), ["NVreg_DeviceFileMode=384"])

            # Bare DeviceFile param without '=' fails closed (both cmdline and modprobe.d).
            cmdline.write_text("root=/dev/sda1 nvidia_rs.NVreg_DeviceFileMode\n", encoding="utf-8")
            p = self.run_bash("nv_rs_collect_configured_devfile_args", env=base_env)
            self.assertNotEqual(p.returncode, 0)

            cmdline.write_text("root=/dev/sda1 quiet\n", encoding="utf-8")
            (lib_dir / "20-base.conf").write_text(
                "options nvidia_rs NVreg_DeviceFileMode\n",
                encoding="utf-8",
            )
            p = self.run_bash("nv_rs_collect_configured_devfile_args", env=base_env)
            self.assertNotEqual(p.returncode, 0)

            # Invalid winning value (e.g. invalid octal 08, bogus string, or 4294967295 sentinel) fails closed.
            for bad_line in (
                "options nvidia_rs NVreg_DeviceFileMode=bogus\n",
                "options nvidia_rs NVreg_DeviceFileUID=08\n",
                "options nvidia_rs NVreg_DeviceFileUID=4294967295\n",
            ):
                (lib_dir / "20-base.conf").write_text(bad_line, encoding="utf-8")
                p = self.run_bash(
                    "nv_rs_collect_configured_devfile_args",
                    env=base_env,
                )
                self.assertNotEqual(p.returncode, 0, bad_line)

    def test_check_entry_devfile_compat(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            cfg_dir = root / "modprobe.d"
            cfg_dir.mkdir()
            cmdline = root / "cmdline"
            cmdline.write_text("root=/dev/sda1 quiet\n", encoding="utf-8")
            base_env = {
                "NV_RS_MODPROBE_CONFIG_DIR": str(cfg_dir),
                "NV_RS_PROC_CMDLINE": str(cmdline),
            }
            old_modinfo = 'modinfo() { printf "pci_target:bdf\\n"; }\n'
            new_modinfo = 'modinfo() { printf "NVreg_DeviceFileUID:u\\nNVreg_DeviceFileGID:g\\nNVreg_DeviceFileMode:m\\n"; }\n'

            # Non-default GRUB entry option is rejected for an older core and accepted for a new core.
            entry_strict = '/vmlinuz-6.12 ro quiet nvidia_rs.NVreg_DeviceFileMode="0600"'
            p = self.run_bash(
                old_modinfo + f'nv_rs_check_entry_devfile_compat /fake/nvidia_rs.ko {shlex.quote(entry_strict)}',
                env=base_env,
            )
            self.assertNotEqual(p.returncode, 0)
            p = self.run_bash(
                new_modinfo + f'nv_rs_check_entry_devfile_compat /fake/nvidia_rs.ko {shlex.quote(entry_strict)}',
                env=base_env,
            )
            self.assertEqual(p.returncode, 0, p.stderr)

            # GRUB entry overriding non-default modprobe.d back to stock default 0666 passes for older core,
            # but placing that override after bare "--" does not override modprobe.d.
            (cfg_dir / "10-nv.conf").write_text("options nvidia_rs NVreg_DeviceFileMode=0600\n", encoding="utf-8")
            p = self.run_bash(
                old_modinfo + 'nv_rs_check_entry_devfile_compat /fake/nvidia_rs.ko "/vmlinuz-6.12 ro nvidia_rs.NVreg_DeviceFileMode=0666"',
                env=base_env,
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            p = self.run_bash(
                old_modinfo + 'nv_rs_check_entry_devfile_compat /fake/nvidia_rs.ko "/vmlinuz-6.12 ro -- nvidia_rs.NVreg_DeviceFileMode=0666"',
                env=base_env,
            )
            self.assertNotEqual(p.returncode, 0)

            # Any unevaluable GRUB entry ($extra, $M, or malformed quote) fails closed for an older
            # core lacking NVreg_DeviceFile* support (even when modprobe.d is empty or another entry
            # overrides to defaults), while a supporting core is not blocked by unrelated GRUB
            # variables (still validating modprobe.d).
            (cfg_dir / "10-nv.conf").unlink()
            for dyn_entry in (
                '/vmlinuz-6.12 ro quiet $M',
                '/vmlinuz-6.12 ro nvidia_rs.NVreg_DeviceFileMode=$mode',
                '/vmlinuz-6.12 ro nvidia-rs.NVreg-DeviceFileMode="0600',
            ):
                p = self.run_bash(
                    old_modinfo + f'nv_rs_check_entry_devfile_compat /fake/nvidia_rs.ko {shlex.quote(dyn_entry)}',
                    env=base_env,
                )
                self.assertNotEqual(p.returncode, 0, dyn_entry)
                self.assertIn("cannot statically evaluate GRUB entry", p.stderr)

            p = self.run_bash(
                new_modinfo + 'nv_rs_check_entry_devfile_compat /fake/nvidia_rs.ko '
                '"/vmlinuz-6.12 ro quiet \\$extra nvidia_rs.NVreg_DeviceFileMode=0600"',
                env=base_env,
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            (cfg_dir / "10-nv.conf").write_text("options nvidia_rs NVreg_DeviceFileMode=bogus\n", encoding="utf-8")
            p = self.run_bash(
                new_modinfo + 'nv_rs_check_entry_devfile_compat /fake/nvidia_rs.ko '
                '"/vmlinuz-6.12 ro quiet \\$extra"',
                env=base_env,
            )
            self.assertNotEqual(p.returncode, 0)

            # When published entries all override modprobe.d back to defaults, an unrelated stock
            # /proc/cmdline (without nv_rs_desktop=) does not falsely veto reload for an older core.
            (cfg_dir / "10-nv.conf").write_text("options nvidia_rs NVreg_DeviceFileMode=0600\n", encoding="utf-8")
            cmdline.write_text("root=/dev/sda1 quiet\n", encoding="utf-8")
            p = self.run_bash(
                old_modinfo + 'nv_rs_check_entry_devfile_compat /fake/nvidia_rs.ko "/vmlinuz-6.12 ro nvidia_rs.NVreg_DeviceFileMode=0666 nv_rs_desktop=stage1"',
                env=base_env,
            )
            self.assertEqual(p.returncode, 0, p.stderr)

            # With no published entries, /proc/cmdline is included only when it invokes nv_rs_desktop=.
            cmdline.write_text("root=/dev/sda1 nvidia_rs.NVreg_DeviceFileMode=0666 nv_rs_desktop=stage1\n", encoding="utf-8")
            p = self.run_bash(
                old_modinfo + 'nv_rs_check_entry_devfile_compat /fake/nvidia_rs.ko',
                env=base_env,
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            cmdline.write_text("root=/dev/sda1 nvidia_rs.NVreg_DeviceFileMode=0666\n", encoding="utf-8")
            p = self.run_bash(
                old_modinfo + 'nv_rs_check_entry_devfile_compat /fake/nvidia_rs.ko',
                env=base_env,
            )
            self.assertNotEqual(p.returncode, 0)

    def test_save_and_filter_live_devfile_args(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            empty_dir = root / "empty"
            empty_dir.mkdir()
            p = self.run_bash(
                'nv_rs_save_live_devfile_args && printf "count=%d\\n" "${#SAVED_DEVFILE_ARGS[@]}"',
                env={"NV_RS_MODULE_PARAMS_DIR": str(empty_dir)},
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(p.stdout.strip(), "count=0")

            live_dir = root / "live"
            live_dir.mkdir()
            (live_dir / "NVreg_DeviceFileUID").write_text("1000\n", encoding="utf-8")
            (live_dir / "NVreg_DeviceFileGID").write_text("44\n", encoding="utf-8")
            (live_dir / "NVreg_DeviceFileMode").write_text("432\n", encoding="utf-8")
            p = self.run_bash(
                'nv_rs_save_live_devfile_args && printf "%s\\n" "${SAVED_DEVFILE_ARGS[@]}"',
                env={"NV_RS_MODULE_PARAMS_DIR": str(live_dir)},
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(
                p.stdout.splitlines(),
                [
                    "NVreg_DeviceFileUID=1000",
                    "NVreg_DeviceFileGID=44",
                    "NVreg_DeviceFileMode=432",
                ],
            )

            # Staged module supporting all 3 parameters keeps SAVED_DEVFILE_ARGS.
            p = self.run_bash(
                'modinfo() { printf "NVreg_DeviceFileUID:uid\\nNVreg_DeviceFileGID:gid\\nNVreg_DeviceFileMode:mode\\n"; }\n'
                'nv_rs_save_live_devfile_args && nv_rs_filter_saved_devfile_args /fake/nvidia_rs.ko && '
                'printf "%s\\n" "${SAVED_DEVFILE_ARGS[@]}"',
                env={"NV_RS_MODULE_PARAMS_DIR": str(live_dir)},
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(len(p.stdout.splitlines()), 3)

            # Older staged module without NVreg_DeviceFile* rejects non-default live policy before teardown.
            p = self.run_bash(
                'modinfo() { printf "pci_target:bdf\\n"; }\n'
                'nv_rs_save_live_devfile_args && nv_rs_filter_saved_devfile_args /fake/nvidia_rs.ko',
                env={"NV_RS_MODULE_PARAMS_DIR": str(live_dir)},
            )
            self.assertNotEqual(p.returncode, 0)
            self.assertIn("does not support NVreg_DeviceFile*", p.stderr)

            # Older staged module without NVreg_DeviceFile* allows reload when live values are stock defaults (0:0:438).
            def_dir = root / "defaults"
            def_dir.mkdir()
            (def_dir / "NVreg_DeviceFileUID").write_text("0\n", encoding="utf-8")
            (def_dir / "NVreg_DeviceFileGID").write_text("0\n", encoding="utf-8")
            (def_dir / "NVreg_DeviceFileMode").write_text("438\n", encoding="utf-8")
            p = self.run_bash(
                'modinfo() { printf "pci_target:bdf\\n"; }\n'
                'nv_rs_save_live_devfile_args && nv_rs_filter_saved_devfile_args /fake/nvidia_rs.ko && '
                'printf "count=%d\\n" "${#SAVED_DEVFILE_ARGS[@]}"',
                env={"NV_RS_MODULE_PARAMS_DIR": str(def_dir)},
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(p.stdout.strip(), "count=0")

            # Configured non-default args are rejected against an older module; default-only args drop cleanly.
            p = self.run_bash(
                'modinfo() { printf "pci_target:bdf\\n"; }\n'
                'NV_RS_CONFIGURED_DEVFILE_ARGS=("NVreg_DeviceFileUID=1000")\n'
                'nv_rs_filter_configured_devfile_args /fake/nvidia_rs.ko',
            )
            self.assertNotEqual(p.returncode, 0)
            p = self.run_bash(
                'modinfo() { printf "pci_target:bdf\\n"; }\n'
                'NV_RS_CONFIGURED_DEVFILE_ARGS=("NVreg_DeviceFileMode=438")\n'
                'nv_rs_filter_configured_devfile_args /fake/nvidia_rs.ko && '
                'printf "count=%d\\n" "${#NV_RS_CONFIGURED_DEVFILE_ARGS[@]}"',
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(p.stdout.strip(), "count=0")

            # Already-loaded older core without sysfs DeviceFile files matches the same contract.
            p = self.run_bash(
                'NV_RS_CONFIGURED_DEVFILE_ARGS=("NVreg_DeviceFileMode=438")\n'
                'nv_rs_filter_loaded_devfile_args && '
                'printf "count=%d\\n" "${#NV_RS_CONFIGURED_DEVFILE_ARGS[@]}"',
                env={"NV_RS_MODULE_PARAMS_DIR": str(empty_dir)},
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(p.stdout.strip(), "count=0")
            p = self.run_bash(
                'NV_RS_CONFIGURED_DEVFILE_ARGS=("NVreg_DeviceFileUID=1000")\n'
                'nv_rs_filter_loaded_devfile_args',
                env={"NV_RS_MODULE_PARAMS_DIR": str(empty_dir)},
            )
            self.assertNotEqual(p.returncode, 0)

            # Already-loaded core exposing parameters must match configured values before masking.
            p = self.run_bash(
                'NV_RS_CONFIGURED_DEVFILE_ARGS=("NVreg_DeviceFileUID=1000" "NVreg_DeviceFileMode=432")\n'
                'nv_rs_filter_loaded_devfile_args && '
                'printf "count=%d\\n" "${#NV_RS_CONFIGURED_DEVFILE_ARGS[@]}"',
                env={"NV_RS_MODULE_PARAMS_DIR": str(live_dir)},
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(p.stdout.strip(), "count=2")
            p = self.run_bash(
                'NV_RS_CONFIGURED_DEVFILE_ARGS=("NVreg_DeviceFileUID=1000" "NVreg_DeviceFileMode=384")\n'
                'nv_rs_filter_loaded_devfile_args',
                env={"NV_RS_MODULE_PARAMS_DIR": str(live_dir)},
            )
            self.assertNotEqual(p.returncode, 0)
            self.assertIn("does not match configured", p.stderr)

            # Partial sysfs fails closed on both save and loaded-core pre-mask checks.
            partial_dir = root / "partial"
            partial_dir.mkdir()
            (partial_dir / "NVreg_DeviceFileUID").write_text("0\n", encoding="utf-8")
            p = self.run_bash(
                "nv_rs_save_live_devfile_args",
                env={"NV_RS_MODULE_PARAMS_DIR": str(partial_dir)},
            )
            self.assertNotEqual(p.returncode, 0)
            p = self.run_bash(
                'NV_RS_CONFIGURED_DEVFILE_ARGS=("NVreg_DeviceFileUID=0" "NVreg_DeviceFileMode=438")\n'
                'nv_rs_filter_loaded_devfile_args',
                env={"NV_RS_MODULE_PARAMS_DIR": str(partial_dir)},
            )
            self.assertNotEqual(p.returncode, 0)

    def test_check_udev_devnode_integration(self):
        installer = INSTALL_BOOT.read_text(encoding="utf-8")
        rules_start = installer.index("cat > /etc/udev/rules.d/72-nvidia-rs.rules <<'EOF'\n")
        rules_body = installer[rules_start:].split("<<'EOF'\n", 1)[1].split("\nEOF\n", 1)[0] + "\n"
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            helper = root / "nvidia-rs-devnode-policy"
            rules = root / "72-nvidia-rs.rules"
            base_env = {
                "NV_RS_UDEV_HELPER": str(helper),
                "NV_RS_UDEV_RULES": str(rules),
            }

            # Root-owned or Mode=0 policies succeed without udev helper/rules when no legacy
            # MODE="0666" rule is present, but reject legacy MODE="0666" rules on stricter modes.
            for uid, gid, mode in (("0", "0", "0660"), ("1000", "44", "0000")):
                p = self.run_bash(
                    f"NV_RS_DEVFILE_POLICY_PRESENT=1 NV_RS_DEVFILE_UID={uid} "
                    f"NV_RS_DEVFILE_GID={gid} NV_RS_DEVFILE_MODE_OCT={mode}\n"
                    "nv_rs_check_udev_devnode_integration\n",
                    env=base_env,
                )
                self.assertEqual(p.returncode, 0, p.stderr)

            rules.write_text('KERNEL=="nvidia-rs-uvm", SYMLINK+="nvidia-uvm", MODE="0666"\n', encoding="utf-8")
            for uid, gid, mode in (("0", "0", "0600"), ("1000", "44", "0000")):
                p = self.run_bash(
                    f"NV_RS_DEVFILE_POLICY_PRESENT=1 NV_RS_DEVFILE_UID={uid} "
                    f"NV_RS_DEVFILE_GID={gid} NV_RS_DEVFILE_MODE_OCT={mode}\n"
                    "nv_rs_check_udev_devnode_integration\n",
                    env=base_env,
                )
                self.assertNotEqual(p.returncode, 0)
                self.assertIn('legacy MODE="0666"', p.stderr)
            # Commented-out MODE="0666" lines are ignored (not active udev rules).
            rules.write_text('  # old: KERNEL=="nvidia-rs-uvm", MODE="0666"\nKERNEL=="nvidia-rs-uvm", SYMLINK+="nvidia-uvm"\n', encoding="utf-8")
            p = self.run_bash(
                "NV_RS_DEVFILE_POLICY_PRESENT=1 NV_RS_DEVFILE_UID=0 "
                "NV_RS_DEVFILE_GID=0 NV_RS_DEVFILE_MODE_OCT=0600\n"
                "nv_rs_check_udev_devnode_integration\n",
                env=base_env,
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            rules.unlink()

            # Non-root policy rejects missing helper, non-executable helper, outdated rules,
            # and commented-out IMPORT{program} rules.
            nonroot = (
                "NV_RS_DEVFILE_POLICY_PRESENT=1 NV_RS_DEVFILE_UID=1000 "
                "NV_RS_DEVFILE_GID=44 NV_RS_DEVFILE_MODE_OCT=0660\n"
                "nv_rs_check_udev_devnode_integration\n"
            )
            self.assertNotEqual(self.run_bash(nonroot, env=base_env).returncode, 0)
            helper.write_text("#!/bin/sh\n", encoding="utf-8")
            helper.chmod(0o644)
            rules.write_text(rules_body, encoding="utf-8")
            self.assertNotEqual(self.run_bash(nonroot, env=base_env).returncode, 0)
            helper.chmod(0o755)
            rules.write_text('KERNEL=="nvidia-rs-uvm", SYMLINK+="nvidia-uvm"\n', encoding="utf-8")
            self.assertNotEqual(self.run_bash(nonroot, env=base_env).returncode, 0)
            rules.write_text(
                '# IMPORT{program}="/usr/local/sbin/nvidia-rs-devnode-policy"\n'
                '# ENV{NV_RS_DEVFILE_APPLY}=="1"\n',
                encoding="utf-8",
            )
            self.assertNotEqual(self.run_bash(nonroot, env=base_env).returncode, 0)
            # Rules from before the UVM node, and then the per-GPU nodes, moved to the nvidia-rs-compat subsystem.
            current = 'nvidiactl|nvidia[0-9]*|nvidia-rs-rmapi-gpu[0-9]*|nvidia-rs-uvm"'
            self.assertEqual(rules_body.count(current), 1)
            for before in ('nvidiactl|nvidia[0-9]*"', 'nvidiactl|nvidia[0-9]*|nvidia-rs-uvm"'):
                rules.write_text(rules_body.replace(current, before), encoding="utf-8")
                p = self.run_bash(nonroot, env=base_env)
                self.assertNotEqual(p.returncode, 0)
                self.assertIn("requires updated", p.stderr)

            # Valid executable helper + current 72-nvidia-rs.rules passes when daemon answers ping
            # (or eudev fallback --reload-rules with --timeout=5 BEFORE the action) and queue
            # settles, and fails closed when daemon is unreachable or settle fails.
            rules.write_text(rules_body, encoding="utf-8")
            udev_ok = (
                'udevadm() {\n'
                '  case "$*" in\n'
                '    "control --help") echo "  --ping" ;;\n'
                '    "control --timeout=5 --ping"|"settle --timeout=5") return 0 ;;\n'
                '    *) return 1 ;;\n'
                '  esac\n'
                '}\n'
            )
            udev_eudev_ok = (
                'udevadm() {\n'
                '  case "$*" in\n'
                '    "control --help") echo "  --reload-rules" ;;\n'
                '    "control --timeout=5 --reload-rules"|"settle --timeout=5") return 0 ;;\n'
                '    *) return 1 ;;\n'
                '  esac\n'
                '}\n'
            )
            udev_no_daemon = (
                'udevadm() {\n'
                '  case "$*" in\n'
                '    "control --help") echo "  --ping" ;;\n'
                '    "control --timeout=5 --ping") return 1 ;;\n'
                '    "settle --timeout=5") return 0 ;;\n'
                '    *) return 1 ;;\n'
                '  esac\n'
                '}\n'
            )
            udev_paused = (
                'udevadm() {\n'
                '  case "$*" in\n'
                '    "control --help") echo "  --ping" ;;\n'
                '    "control --timeout=5 --ping") return 0 ;;\n'
                '    "settle --timeout=5") return 1 ;;\n'
                '    *) return 1 ;;\n'
                '  esac\n'
                '}\n'
            )
            p_ok = self.run_bash(udev_ok + nonroot, env=base_env)
            self.assertEqual(p_ok.returncode, 0, p_ok.stderr)
            p_eudev = self.run_bash(udev_eudev_ok + nonroot, env=base_env)
            self.assertEqual(p_eudev.returncode, 0, p_eudev.stderr)
            p_down = self.run_bash(udev_no_daemon + nonroot, env=base_env)
            self.assertNotEqual(p_down.returncode, 0)
            p_paused = self.run_bash(udev_paused + nonroot, env=base_env)
            self.assertNotEqual(p_paused.returncode, 0)

    def test_rendered_boot_hook_and_udev_rules(self):
        installer = INSTALL_BOOT.read_text(encoding="utf-8")
        parts = installer.split("\n{\n    cat <<'EOF'\n#!/usr/bin/env bash\n", 1)
        self.assertEqual(len(parts), 2)
        renderer = "{\n    cat <<'EOF'\n#!/usr/bin/env bash\n" + parts[1]
        renderer = renderer.split('\n} > "$(nv_rs_staged /usr/local/sbin/nvidia-rs-boot.sh)"\n', 1)[0] + "\n}\n"
        render_script = f'. {shlex.quote(str(DESKTOP_RELEASE))}\nPCI_BDF=0000:01:00.0\nNV_RS_FORM=580\n' + renderer
        rendered = subprocess.run(
            ["bash", "-c", render_script],
            check=False, capture_output=True,
            text=True,
            timeout=5,
        )
        self.assertEqual(rendered.returncode, 0, rendered.stderr)
        with tempfile.TemporaryDirectory() as td:
            boot_sh = Path(td) / "nvidia-rs-boot.sh"
            boot_sh.write_text(rendered.stdout, encoding="utf-8")
            chk = subprocess.run(["bash", "-n", str(boot_sh)], check=False, capture_output=True, text=True, timeout=5)
            self.assertEqual(chk.returncode, 0, chk.stderr)
        self.assertIn("nv_rs_collect_configured_devfile_args", rendered.stdout)
        self.assertIn('"${NV_RS_CONFIGURED_DEVFILE_ARGS[@]}"', rendered.stdout)
        self.assertIn("nv_rs_apply_devnode_policy /dev/nvidia-modeset", rendered.stdout)
        # Configured DeviceFile validation calls (not function definitions) run before writing the mask.
        mask_pos = rendered.stdout.index("/run/modprobe.d/nvidia-rs-mask.conf")
        collect_call = rendered.stdout.index("\nnv_rs_collect_configured_devfile_args\n")
        filter_ko_call = rendered.stdout.index('\n    nv_rs_filter_configured_devfile_args "${MOD_DIR}/nvidia_rs.ko"\n')
        filter_loaded_call = rendered.stdout.index("\n    nv_rs_filter_loaded_devfile_args\n")
        self.assertLess(collect_call, mask_pos)
        self.assertLess(filter_ko_call, mask_pos)
        self.assertLess(filter_loaded_call, mask_pos)

        # Extract 72-nvidia-rs.rules and validate with udevadm verify when available.
        rules_start = installer.index("cat > /etc/udev/rules.d/72-nvidia-rs.rules <<'EOF'\n")
        rules_body = installer[rules_start:].split("<<'EOF'\n", 1)[1].split("\nEOF\n", 1)[0] + "\n"
        self.assertIn('ACTION!="add", GOTO="nv_rs_devnode_policy_end"', rules_body)
        self.assertIn('SUBSYSTEM=="nvidia-rs-compat"', rules_body)
        self.assertIn('IMPORT{program}="/usr/local/sbin/nvidia-rs-devnode-policy"', rules_body)
        self.assertNotIn('MODE="0666"', rules_body)
        if shutil.which("udevadm"):
            with tempfile.TemporaryDirectory() as td:
                rfile = Path(td) / "72-nvidia-rs.rules"
                rfile.write_text(rules_body, encoding="utf-8")
                version = subprocess.run(
                    ["udevadm", "--version"], check=False, capture_output=True, text=True, timeout=5
                )
                match = re.match(r"\s*(\d+)", version.stdout) if version.returncode == 0 else None
                if match and int(match.group(1)) < 254:
                    print(
                        f"udevadm verify unavailable (systemd {match.group(1)}); "
                        "skipping rules verification",
                        file=sys.stderr,
                    )
                else:
                    v = subprocess.run(
                        ["udevadm", "verify", str(rfile)], check=False, capture_output=True, text=True, timeout=5
                    )
                    self.assertEqual(v.returncode, 0, f"udevadm verify failed: {v.stdout}\n{v.stderr}")

    def test_reload_restore_module_returns_2_on_modeset_policy_error(self):
        reload_src = RELOAD_STAGE1.read_text(encoding="utf-8")
        start = reload_src.index("restore_module() {")
        end = reload_src.index("\nbind_nvidia_rs()", start)
        restore_fn = reload_src[start:end]
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            fake_node = root / "nvidia-modeset"
            fn_isolated = restore_fn.replace("/dev/nvidia-modeset", str(fake_node))
            bad_params = root / "bad_params"
            bad_params.write_text("DeviceFileUID: broken\n", encoding="utf-8")
            p = self.run_bash(
                'STOCK_MODESET=/fake/nvidia-modeset.ko\n'
                'insmod() { return 0; }\n'
                'mknod() { echo "mknod called" >&2; return 0; }\n'
                'rm() { return 0; }\n'
                f'{fn_isolated}\n'
                'rc=0; restore_module nvidia_modeset || rc=$?\n'
                'printf "rc=%d\\n" "$rc"\n',
                env={"NV_RS_PROC_PARAMS": str(bad_params)},
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(p.stdout.strip(), "rc=2")
            self.assertNotIn("mknod called", p.stderr)

            # Pre-existing /dev/nvidia-modeset is left untouched and succeeds with rc=0.
            fake_node.write_text("", encoding="utf-8")
            p_exist = self.run_bash(
                'STOCK_MODESET=/fake/nvidia-modeset.ko\n'
                'insmod() { return 0; }\n'
                'mknod() { echo "mknod called" >&2; return 1; }\n'
                f'{fn_isolated}\n'
                'rc=0; restore_module nvidia_modeset || rc=$?\n'
                'printf "rc=%d\\n" "$rc"\n',
                env={"NV_RS_PROC_PARAMS": str(bad_params)},
            )
            self.assertEqual(p_exist.returncode, 0, p_exist.stderr)
            self.assertEqual(p_exist.stdout.strip(), "rc=0")

    def test_scripts_have_no_hardcoded_0666_and_valid_syntax(self):
        install_src = INSTALL_BOOT.read_text(encoding="utf-8")
        uninstall_src = UNINSTALL_BOOT.read_text(encoding="utf-8")
        reload_src = RELOAD_STAGE1.read_text(encoding="utf-8")
        self.assertNotIn('MODE="0666"', install_src)
        self.assertNotIn("chmod 0666", install_src)
        self.assertNotIn("mknod -m 0666", install_src)
        self.assertNotIn("chmod 0666", reload_src)
        self.assertNotIn("mknod -m 0666", reload_src)
        self.assertIn('KERNEL=="nvidia-rs-uvm", SYMLINK+="nvidia-uvm"', install_src)
        self.assertIn('KERNEL=="nvidia-rs-modeset", SYMLINK+="nvidia-modeset"', install_src)
        self.assertIn("udevadm control --reload-rules\nif [ -d /sys/module/nvidia_rs ]; then", install_src)
        self.assertIn("--subsystem-match=nvidia-rs-compat", install_src)
        self.assertIn("--sysname-match='nvidia-rs-uvm'", install_src)
        self.assertIn("rm -f /usr/local/sbin/nvidia-rs-devnode-policy", uninstall_src)
        self.assertIn('nv_rs_filter_saved_devfile_args "${RS_KO}"', reload_src)
        self.assertIn("nv_rs_check_udev_devnode_integration", reload_src)
        # Policy preflight runs before signing/withdrawing entries in installer and before publishing in reload.
        sign_pos = install_src.index('nv_rs_sign_modules "${REPO_ROOT}" "${desktop_modules[@]}"')
        self.assertLess(
            install_src.index('nv_rs_check_entry_devfile_compat "${STAGE}/nvidia_rs.ko"'),
            sign_pos,
        )
        install_pos = reload_src.index('install -m 0644 "${RS_KO}" "$(nv_rs_staged "${MOD_DIR}/nvidia_rs.ko")"')
        self.assertLess(reload_src.index('nv_rs_filter_saved_devfile_args "${RS_KO}"'), install_pos)
        self.assertLess(
            reload_src.index('nv_rs_check_entry_devfile_compat "${RS_KO}" "${NV_RS_ENTRY_CMDLINES[@]}"'),
            install_pos,
        )
        self.assertLess(reload_src.index("nv_rs_check_udev_devnode_integration"), install_pos)
        for path in (DESKTOP_RELEASE, INSTALL_BOOT, UNINSTALL_BOOT, RELOAD_STAGE1):
            p = subprocess.run(["bash", "-n", str(path)], check=False, capture_output=True, text=True, timeout=5)
            self.assertEqual(p.returncode, 0, f"bash -n failed for {path}: {p.stderr}")


if __name__ == "__main__":
    unittest.main()
