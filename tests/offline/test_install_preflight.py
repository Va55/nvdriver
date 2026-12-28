#!/usr/bin/env python3
"""Portable preflight tests against temporary synthetic kernel/sysfs trees."""
import importlib.util
import io
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("install_preflight", ROOT / "tools/install_preflight.py")
preflight = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(preflight)


class PreflightTest(unittest.TestCase):
    def setUp(self):
        env = mock.patch.dict(preflight.os.environ)
        env.start()
        self.addCleanup(env.stop)
        preflight.os.environ.pop("RUSTC", None)
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.build = self.root / "build"
        self.sys = self.root / "sys"
        self.fw = self.root / "firmware"
        self.etc = self.root / "etc"

    def put(self, root, path, data="x"):
        dest = root / path
        dest.parent.mkdir(parents=True, exist_ok=True)
        if isinstance(data, bytes):
            dest.write_bytes(data)
        else:
            dest.write_text(data, encoding="utf-8")
        return dest

    def report(self, release="6.12-test", which=lambda _: "/fake/tool"):
        return preflight.collect(release, self.build, self.sys, self.fw, which, self.etc)

    def prepared(self, config="CONFIG_MODULES=y\nCONFIG_MODVERSIONS=y\n"):
        for name in ("Makefile", "include/generated/autoconf.h", "Module.symvers"):
            self.put(self.build, name)
        self.put(self.build, "include/config/auto.conf", config)
        self.put(self.build, "include/config/kernel.release", "6.12-test")

    def test_prepared_kernel_not_a_compatibility_verdict(self):
        self.prepared()
        result = self.report()
        self.assertEqual(result["observed_build_blockers"], [])
        self.assertEqual(result["kernel_build"]["config_source"], "include/config/auto.conf")
        self.assertEqual(result["kernel_build"]["flags"]["CONFIG_MODVERSIONS"], "y")
        self.assertEqual(result["secure_boot"]["state"], "unknown")
        self.assertEqual(result["pci"]["visibility"], "missing")
        self.assertIn("Advisory", result["scope"])

    def test_missing_headers_and_signature_state(self):
        result = self.report()
        self.assertEqual(result["kernel_build"]["files"]["Makefile"], "missing")
        self.assertTrue(any("Makefile: missing" in x for x in result["observed_build_blockers"]))
        self.assertTrue(any("configuration not readable" in x for x in result["warnings"]))
        self.prepared("CONFIG_MODULES=y\nCONFIG_MODULE_SIG_FORCE=y\n")
        self.assertTrue(any("enforces module signatures" in x for x in self.report()["warnings"]))

    def test_permission_denied_not_missing(self):
        with mock.patch.object(Path, "open", side_effect=PermissionError):
            self.assertEqual(preflight.file_state(self.build / "Makefile"), "inaccessible")
        with mock.patch.object(Path, "iterdir", side_effect=PermissionError):
            self.assertEqual(preflight.pci_devices(self.sys)["visibility"], "inaccessible")

    def test_mismatch_modversions_and_disabled_modules(self):
        self.prepared("# CONFIG_MODULES is not set\nCONFIG_MODVERSIONS=y\n")
        (self.build / "Module.symvers").unlink()
        result = self.report("6.13-other")
        self.assertEqual(result["kernel_build"]["flags"]["CONFIG_MODULES"], "n")
        self.assertTrue(any("release differs" in x for x in result["observed_build_blockers"]))
        self.assertTrue(any("MODULES disabled" in x for x in result["observed_build_blockers"]))
        self.assertTrue(any("Module.symvers" in x for x in result["observed_build_blockers"]))

    def test_malformed_known_flags_never_echo_values(self):
        marker = '/private/fixture/secret'
        self.prepared('CONFIG_MODULES=y\nCONFIG_MODULE_SIG_FORCE='+marker+'\nCONFIG_MODVERSIONS=m\nCONFIG_CC_IS_CLANG=\n')
        report = self.report()
        flags = report['kernel_build']['flags']
        self.assertEqual(flags['CONFIG_MODULES'], 'y')
        for name in ('CONFIG_MODULE_SIG_FORCE', 'CONFIG_MODVERSIONS', 'CONFIG_CC_IS_CLANG'):
            self.assertIsNone(flags[name])
            self.assertTrue(any(name in warning and 'unverified' in warning for warning in report['warnings']))
        self.assertNotIn(marker, json.dumps(report))

    def test_duplicate_known_flags_are_unverified(self):
        self.prepared('CONFIG_MODULES=y\n# CONFIG_MODULES is not set\nCONFIG_MODVERSIONS=y\nCONFIG_MODVERSIONS=y\n')
        report = self.report()
        self.assertIsNone(report['kernel_build']['flags']['CONFIG_MODULES'])
        self.assertIsNone(report['kernel_build']['flags']['CONFIG_MODVERSIONS'])
        self.assertEqual(report['kernel_build']['invalid_flags'], ['CONFIG_MODULES', 'CONFIG_MODVERSIONS'])

    def test_prepared_config_disagreement_is_unverified(self):
        self.prepared('CONFIG_MODULES=y\nCONFIG_MODULE_SIG_FORCE=y\nCONFIG_MODVERSIONS=y\n')
        self.put(self.build, '.config', 'CONFIG_MODULES=y\n# CONFIG_MODULE_SIG_FORCE is not set\nCONFIG_MODVERSIONS=y\n')
        result = self.report()
        flags = result['kernel_build']['flags']
        self.assertIsNone(flags['CONFIG_MODULE_SIG_FORCE'])
        self.assertEqual(flags['CONFIG_MODULES'], 'y')
        self.assertEqual(result['kernel_build']['conflicting_flags'], ['CONFIG_MODULE_SIG_FORCE'])
        self.assertTrue(any('CONFIG_MODULE_SIG_FORCE' in w and 'unverified' in w for w in result['warnings']))

    def test_prepared_omission_and_malformed_secondary(self):
        self.prepared('CONFIG_MODULES=y\nCONFIG_MODVERSIONS=/private/bad\n')
        self.put(self.build, '.config', 'CONFIG_MODULES=y\nCONFIG_MODVERSIONS=y\nCONFIG_MODULE_SIG_FORCE=y\n')
        result = self.report()
        self.assertIsNone(result['kernel_build']['flags']['CONFIG_MODVERSIONS'])
        self.assertIsNone(result['kernel_build']['flags']['CONFIG_MODULE_SIG_FORCE'])
        self.assertNotIn('/private/bad', json.dumps(result))
        self.assertEqual(result['kernel_build']['conflicting_flags'], ['CONFIG_MODULE_SIG_FORCE'])

    def test_invalid_prepared_encoding_never_confirms_source_flags(self):
        self.prepared(b'CONFIG_MODULES=y\n\xff\n')
        self.put(self.build, '.config', 'CONFIG_MODULES=y\n# CONFIG_MODULE_SIG_FORCE is not set\n')
        report = self.report()
        build = report['kernel_build']
        self.assertEqual(build['config_states']['include/config/auto.conf'], 'invalid_encoding')
        self.assertEqual(build['flag_basis'], 'source_only')
        self.assertEqual(build['source_flags']['CONFIG_MODULE_SIG_FORCE'], 'n')
        self.assertIsNone(build['flags']['CONFIG_MODULE_SIG_FORCE'])
        self.assertTrue(any('auto.conf' in warning and 'unverified' in warning for warning in report['warnings']))

    def test_missing_prepared_config_explicit_source_only(self):
        self.prepared()
        (self.build / 'include/config/auto.conf').unlink()
        self.put(self.build, '.config', 'CONFIG_MODULES=y\n')
        build = self.report()['kernel_build']
        self.assertEqual(build['config_states']['include/config/auto.conf'], 'missing')
        self.assertEqual(build['flag_basis'], 'source_only')
        self.assertEqual(build['source_flags']['CONFIG_MODULES'], 'y')

    def test_secure_boot_enabled_disabled_and_invalid(self):
        name = f"firmware/efi/efivars/SecureBoot-{preflight.EFI_GLOBAL}"
        for val, expected in [(1, "enabled"), (0, "disabled"), (2, "unknown")]:
            self.put(self.sys, name, bytes((7, 0, 0, 0, val)))
            self.assertEqual(preflight.secure_boot(self.sys)["state"], expected)
        self.put(self.sys, name, b"\x01")
        self.assertEqual(preflight.secure_boot(self.sys)["state"], "unknown")

    def test_mixed_pci_ownership_and_compressed_firmware(self):
        for bdf, vendor, device, cls, driver in (
            ("0000:01:00.0", "0x10de", "0x2702", "0x030000", "nvidia"),
            ("0000:02:00.0", "0x10de", "0x2330", "0x120000", "nvdriver"),
            ("0000:02:00.1", "0x10de", "0x228e", "0x040300", None),
            ("0000:03:00.0", "0x1002", "0x1234", "0x030000", "amdgpu"),
        ):
            root = self.sys / "bus/pci/devices" / bdf
            self.put(root, "vendor", vendor)
            self.put(root, "device", device)
            self.put(root, "class", cls)
            if driver:
                (root / "driver").symlink_to(self.root / driver)
        self.put(self.fw, "nvidia/580.178.04/gsp_ga10x.bin.zst")
        self.put(self.fw, "nvidia-rs/580.178.04/gv100.fw")
        result = self.report()
        self.assertEqual([d["driver"] for d in result["pci"]["nvidia_functions"]],
                         ["nvidia", "nvdriver", "unbound"])
        self.assertEqual([d["display_or_accelerator"] for d in result["pci"]["nvidia_functions"]],
                         [True, True, False])
        self.assertEqual(len(result["firmware"]["files"]), 2)
        self.assertTrue(any("Stock NVIDIA owns" in x for x in result["warnings"]))

    def test_unidentified_pci_vendor_is_reported(self):
        self.put(self.sys, "bus/pci/devices/0000:01:00.0/device", "0x2702")
        result = self.report()
        self.assertEqual(result["pci"]["unidentified_functions"], ["0000:01:00.0"])
        self.assertFalse(result["pci"]["identification_complete"])
        self.assertTrue(any("GPU ownership unverified" in x for x in result["warnings"]))

    def test_inaccessible_firmware_version_preserved(self):
        inaccessible = self.fw / "nvidia/580.178.04"
        inaccessible.mkdir(parents=True)
        self.put(self.fw, "nvidia/620.70.06/gsp_ga10x.bin")
        original = preflight.directory_entries
        def entries(path):
            return ([], "inaccessible") if path == inaccessible else original(path)
        with mock.patch.object(preflight, "directory_entries", side_effect=entries):
            result = self.report()
        self.assertEqual(result["firmware"]["visibility"]["nvidia/580.178.04"], "inaccessible")
        self.assertEqual(len(result["firmware"]["files"]), 1)
        self.assertTrue(any("Firmware inventory incomplete" in x for x in result["warnings"]))

    def test_rust_fallback_probe_failure_is_advisory(self):
        with mock.patch.object(Path, "home", side_effect=RuntimeError):
            self.assertFalse(self.report()["command_fallbacks"]["rustc"])
        with mock.patch.object(Path, "is_file", side_effect=PermissionError):
            self.assertFalse(self.report()["command_fallbacks"]["rustc"])
        with mock.patch.object(Path, "is_file", return_value=True), mock.patch.object(
            preflight.os, "access", return_value=True
        ):
            self.assertTrue(self.report()["command_fallbacks"]["rustc"])

    def test_wider_pci_domains_include_known_and_unidentified_functions(self):
        self.put(self.sys, "bus/pci/devices/10000:01:00.0/vendor", "0x10de")
        self.put(self.sys, "bus/pci/devices/10001:02:00.1/device", "0x2702")
        self.put(self.sys, "bus/pci/devices/000:03:00.0/vendor", "0x10de")
        self.put(self.sys, "bus/pci/devices/10002:04:00.8/vendor", "0x10de")
        result = self.report()["pci"]
        self.assertEqual([d["bdf"] for d in result["nvidia_functions"]], ["10000:01:00.0"])
        self.assertEqual(result["unidentified_functions"], ["10001:02:00.1"])
        self.assertFalse(result["identification_complete"])

    def test_executable_rust_override_satisfies_requirement_without_disclosing_path(self):
        self.prepared()
        compiler = self.put(self.root, "custom/bin/rustc", "not executed")
        compiler.chmod(0o700)
        which = lambda name: None if name == "rustc" else "/fake/tool"
        with mock.patch.object(preflight, "rust_fallback_available", return_value=False):
            with mock.patch.dict(preflight.os.environ, {"RUSTC": str(compiler)}):
                result = self.report(which=which)
                self.assertTrue(result["command_overrides"]["rustc"])
                self.assertEqual(result["observed_build_blockers"], [])
                self.assertNotIn(str(compiler), json.dumps(result))
                compiler.chmod(0o600)
                result = self.report(which=which)
                self.assertFalse(result["command_overrides"]["rustc"])
                self.assertIn("Configured RUSTC override is not an executable command",
                              result["observed_build_blockers"])
            with mock.patch.dict(preflight.os.environ, {"RUSTC": ""}):
                result = self.report(which=which)
                self.assertFalse(result["command_overrides"]["rustc"])
                self.assertIn("Configured RUSTC override is not an executable command",
                              result["observed_build_blockers"])

    def test_chipset_gsp_and_version_layouts_are_both_inventoried(self):
        names = [
            "nvidia/580.178.04/gsp_ga10x.bin.zst",
            "nvidia/ga102/gsp/gsp-535.113.01.bin",
            "nvidia/ad102/gsp/gsp-580.178.04.bin.xz",
            "nvidia/ad102/gsp/bootloader-580.bin",
            "nvidia-rs/580.178.04/gv100.fw.gz",
        ]
        for name in names:
            self.put(self.fw, name)
        self.put(self.fw, "nvidia/ga102/gsp/unrelated.bin")
        self.put(self.fw, "nvidia/ga102/gsp/gsp-invalid.txt")
        report = self.report()["firmware"]
        self.assertEqual({f["file"] for f in report["files"]}, set(names))
        self.assertEqual(report["visibility"]["nvidia/ga102/gsp"], "visible")
        self.assertTrue(all(f["state"] == "readable" for f in report["files"]))

    def test_blackwell_fmc_inventory_preserves_suffix_and_metadata_filter(self):
        expected = {"nvidia/gb202/gsp/fmc-580.bin", "nvidia/gb202/gsp/fmc-620.bin.zst"}
        for name in expected | {"nvidia/gb202/gsp/fmc-invalid.txt", "nvidia/gb202/gsp/README", "nvidia/gb202/gsp/LICENSE", "nvidia/gb202/gsp/unrelated.bin"}:
            self.put(self.fw, name)
        report = self.report()["firmware"]
        self.assertEqual({f["file"] for f in report["files"]}, expected)
        self.assertEqual(report["visibility"]["nvidia/gb202/gsp"], "visible")

    def test_sec2_firmware_layout_preserves_filters(self):
        expected = {"nvidia/ad102/sec2/scrubber-580.bin", "nvidia/ad102/sec2/scrubber-620.bin.zst"}
        for name in expected | {"nvidia/ad102/sec2/unrelated.bin", "nvidia/ad102/sec2/README", "nvidia/ad102/sec2/scrubber-invalid.txt"}:
            self.put(self.fw, name)
        report = self.report()["firmware"]
        self.assertEqual({f["file"] for f in report["files"]}, expected)
        self.assertEqual(report["visibility"]["nvidia/ad102/sec2"], "visible")

    def test_kernel_uname_explicit_empty_is_not_replaced(self):
        for value, expected in [(None, "6.12-running"), ("", ""), ("6.12-target", "6.12-target")]:
            env = {} if value is None else {"KERNEL_UNAME": value}
            with mock.patch.dict(preflight.os.environ, env, clear=True), \
                    mock.patch.object(preflight.platform, "release", return_value="6.12-running"), \
                    mock.patch.object(preflight, "collect", return_value={}) as collect, \
                    mock.patch("builtins.print"):
                preflight.main([])
            collect.assert_called_once_with(expected, Path(f"/lib/modules/{expected}/build"))

    def test_kernel_release_fields_are_reported_verbatim(self):
        self.prepared()
        self.put(self.build, "include/config/kernel.release", "6.12-fixture-buildhost")
        with mock.patch.object(preflight.platform, "release", return_value="6.12-fixture-runninghost"):
            report = self.report(release="6.12-fixture-targethost")
        self.assertEqual(report["running_kernel"], "6.12-fixture-runninghost")
        self.assertEqual(report["target_kernel"], "6.12-fixture-targethost")
        self.assertEqual(report["kernel_build"]["configured_release"], "6.12-fixture-buildhost")

    def test_inaccessible_chipset_gsp_is_reported_without_hiding_other_files(self):
        nested = self.fw / "nvidia/ga102/gsp"
        nested.mkdir(parents=True)
        self.put(self.fw, "nvidia/580.178.04/gsp_ga10x.bin")
        original = preflight.directory_entries
        def entries(path):
            return ([], "inaccessible") if path == nested else original(path)
        with mock.patch.object(preflight, "directory_entries", side_effect=entries):
            report = self.report()
        self.assertEqual(report["firmware"]["visibility"]["nvidia/ga102/gsp"], "inaccessible")
        self.assertEqual(len(report["firmware"]["files"]), 1)
        self.assertTrue(any("Firmware inventory incomplete" in x for x in report["warnings"]))

    def test_invalid_rust_override_takes_precedence_over_available_default(self):
        self.prepared()
        with mock.patch.object(preflight, "rust_fallback_available", return_value=True):
            for value in (str(self.root / "missing-rustc"), ""):
                with mock.patch.dict(preflight.os.environ, {"RUSTC": value}):
                    result = self.report()
                    self.assertTrue(result["commands_on_path"]["rustc"])
                    self.assertTrue(result["command_fallbacks"]["rustc"])
                    self.assertTrue(result["rustc_override_configured"])
                    self.assertFalse(result["command_overrides"]["rustc"])
                    self.assertIn("Configured RUSTC override is not an executable command",
                                  result["observed_build_blockers"])
            result = self.report()
            self.assertFalse(result["rustc_override_configured"])
            self.assertEqual(result["observed_build_blockers"], [])

    def test_rust_literal_path_and_complex_expressions(self):
        self.prepared()
        compiler = self.put(self.root, "custom compiler")
        compiler.chmod(0o700)
        with mock.patch.dict(preflight.os.environ, {"RUSTC": str(compiler)}):
            result = self.report()
            self.assertEqual(result["rustc_override_state"], "present")
            self.assertEqual(result["observed_build_blockers"], [])
        for value in (f'"{compiler}"', f'"{compiler}" --flag', "rustup run nightly rustc"):
            with mock.patch.dict(preflight.os.environ, {"RUSTC": value}):
                result = self.report()
                self.assertEqual(result["rustc_override_state"], "invalid")
        for value in ("$(shell rustc)", "rustc; other"):
            with mock.patch.dict(preflight.os.environ, {"RUSTC": value}):
                result = self.report()
                self.assertEqual(result["rustc_override_state"], "unverified")
                self.assertEqual(result["observed_build_blockers"], [])
                self.assertTrue(any("manual command validation" in x for x in result["warnings"]))

    def test_kernel_output_selection_matches_make(self):
        select = preflight.select_kernel_output
        for env, expected in [
            ({"KERNEL_OUTPUT": "", "SYSOUT": "/prepared"}, None),
            ({"KERNEL_SOURCES": "", "KDIR": "/prepared"}, None),
            ({"SYSOUT": "", "KERNEL_SOURCES": "/source"}, Path("/source")),
            ({"KERNEL_OUTPUT": "/output", "SYSOUT": "/other"}, Path("/output")),
            ({"KDIR": "", "SYSSRC": "/source"}, Path("/source")),
            ({}, Path("/lib/modules/test/build")),
        ]:
            self.assertEqual(select("test", environ=env), expected)
        self.assertEqual(select("test", "/explicit", {"KERNEL_OUTPUT": ""}), Path("/explicit"))
        self.assertIsNone(select("test", "", {"SYSOUT": "/prepared"}))
        result = preflight.collect("test", None, self.sys, self.fw, lambda _: "/fake/tool")
        self.assertIn("Selected kernel output is explicitly empty", result["observed_build_blockers"])
        self.assertTrue(all(v == "unverified" for v in result["kernel_build"]["files"].values()))

    def test_regular_firmware_siblings_do_not_trigger_visibility_warning(self):
        self.put(self.fw, "nvidia/README")
        self.put(self.fw, "nvidia-rs/LICENSE")
        self.put(self.fw, "nvidia/580.178.04/gsp_ga10x.bin")
        result = self.report()
        self.assertEqual(len(result["firmware"]["files"]), 1)
        self.assertNotIn("nvidia/README", result["firmware"]["visibility"])
        self.assertNotIn("nvidia-rs/LICENSE", result["firmware"]["visibility"])
        self.assertFalse(any("Firmware inventory incomplete" in x for x in result["warnings"]))

    def test_flat_firmware_layout_preserves_metadata_exclusion(self):
        for name in ("nvidia/gsp_ga10x.bin", "nvidia/gsp-tu10x.bin.zst",
                     "nvidia-rs/bootloader-ga102.fw.xz",
                     "nvidia/README", "nvidia-rs/LICENSE", "nvidia/unrelated.bin"):
            self.put(self.fw, name)
        report = self.report()["firmware"]
        self.assertEqual({f["file"] for f in report["files"]},
                         {"nvidia/gsp_ga10x.bin", "nvidia/gsp-tu10x.bin.zst",
                          "nvidia-rs/bootloader-ga102.fw.xz"})
        self.assertEqual({k: v for k, v in report["visibility"].items() if v != "missing"},
                         {"nvidia": "visible", "nvidia-rs": "visible"})

    def test_alternate_roots_and_private_store(self):
        expected = {
            "updates/6.12-test/nvidia/ad102/sec2/scrubber-580.bin",
            "updates/nvidia/gb202/gsp/fmc-620.bin.zst",
            "6.12-test/nvidia/gsp_ga10x.bin",
            "nvdriver/580.178.04/gsp_ga10x.bin",
            "updates/nvdriver/620.73.04/gsp_tu10x.bin.xz",
        }
        for name in expected | {"nvdriver/580.178.04/README", "nvdriver/580.178.04/unrelated.bin",
                                "other-release/nvidia/gsp_ga10x.bin"}:
            self.put(self.fw, name)
        result = self.report()["firmware"]
        self.assertEqual({f["file"] for f in result["files"]}, expected)
        self.assertEqual(result["visibility"]["updates/6.12-test/nvidia/ad102/sec2"], "visible")
        self.assertEqual(result["visibility"]["nvdriver/580.178.04"], "visible")

    def test_release_cannot_select_parent_firmware_root(self):
        self.put(self.root, "nvidia/gsp_ga10x.bin")
        result = preflight.firmware_inventory(self.fw, "..")
        self.assertEqual(result["files"], [])

    def test_rustup_without_rustc_is_unverified(self):
        self.prepared()
        for location in ("path", "cargo", "absent"):
            with self.subTest(location=location):
                home = self.root / location
                home.mkdir()
                if location == "cargo":
                    rustup = self.put(home, ".cargo/bin/rustup", "not executed")
                    rustup.chmod(0o700)
                def which(name, _location=location):
                    if name == "rustc":
                        return None
                    if name == "rustup":
                        return "/fake/rustup" if _location == "path" else None
                    return "/fake/tool"
                with mock.patch.object(Path, "home", return_value=home):
                    result = self.report(which=which)
                    blocker = "Required build/inspection command not found: rustc"
                    self.assertEqual(blocker in result["observed_build_blockers"], location == "absent")
                    self.assertEqual(any("rustup" in x and "unverified" in x for x in result["warnings"]),
                                     location != "absent")
                    self.assertFalse(result["command_fallbacks"]["rustc"])
                    with mock.patch.dict(preflight.os.environ, {"RUSTC": ""}):
                        result = self.report(which=which)
                        self.assertIn("Configured RUSTC override is not an executable command",
                                      result["observed_build_blockers"])

    def test_missing_make_is_reported(self):
        result = self.report(which=lambda name: None if name == "make" else "/fake/tool")
        self.assertTrue(any("not found: make" in x for x in result["observed_build_blockers"]))

    def test_modinfo_sbin_fallback_respects_injected_which(self):
        self.prepared()

        def fake_which(cmd, path=None):
            if cmd == "modinfo" and path == "/usr/sbin:/sbin":
                return "/usr/sbin/modinfo"
            if cmd == "modinfo":
                return None
            return "/fake/tool"

        # Injected which= must not fall back to probing host /usr/sbin:/sbin for modinfo.
        with mock.patch.object(preflight.shutil, "which", side_effect=fake_which):
            injected = self.report(which=lambda name: None if name == "modinfo" else "/fake/tool")
        self.assertFalse(injected["command_fallbacks"]["modinfo"])
        self.assertIn("Required build/inspection command not found: modinfo",
                      injected["observed_build_blockers"])

        # Default which=None uses shutil.which and keeps the /usr/sbin:/sbin fallback when modinfo is off PATH.
        with mock.patch.object(preflight.shutil, "which", side_effect=fake_which):
            default_res = preflight.collect(
                "6.12-test", self.build, sys_root=self.sys, firmware_root=self.fw,
                etc_root=self.etc, policy_roots=[("etc", self.etc)],
            )
        self.assertTrue(default_res["command_fallbacks"]["modinfo"])
        self.assertNotIn("Required build/inspection command not found: modinfo",
                         default_res["observed_build_blockers"])

        # Explicitly passing preflight.shutil.which also preserves the /usr/sbin:/sbin fallback.
        with mock.patch.object(preflight.shutil, "which", side_effect=fake_which):
            explicit_default = self.report(which=preflight.shutil.which)
        self.assertTrue(explicit_default["command_fallbacks"]["modinfo"])
        self.assertNotIn("Required build/inspection command not found: modinfo",
                         explicit_default["observed_build_blockers"])

    def _add_pci_dev(self, bdf, vendor, device="0x2702", cls="0x030000", driver=None, group=None):
        root = self.sys / "bus/pci/devices" / bdf
        self.put(root, "vendor", vendor)
        self.put(root, "device", device)
        self.put(root, "class", cls)
        if driver:
            (root / "driver").symlink_to(self.root / driver)
        if group is not None:
            grp_dir = self.sys / "kernel/iommu_groups" / str(group) / "devices"
            grp_dir.mkdir(parents=True, exist_ok=True)
            (grp_dir / bdf).symlink_to(root)
            (root / "iommu_group").symlink_to(self.sys / "kernel/iommu_groups" / str(group))

    def test_iommu_isolated_nvidia_only_group(self):
        self._add_pci_dev("0000:01:00.0", "0x10de", "0x2702", "0x030000", "nvidia_rs", group=40)
        self._add_pci_dev("0000:01:00.1", "0x10de", "0x228e", "0x040300", None, group=40)
        (self.sys / "bus/pci/drivers/vfio-pci").mkdir(parents=True)
        result = self.report()
        self.assertEqual(result["vfio"]["iommu_groups_visibility"], "visible")
        self.assertEqual(result["vfio"]["iommu_group_count"], 1)
        self.assertTrue(result["vfio"]["vfio_pci_driver_loaded"])
        gpu = result["pci"]["nvidia_functions"][0]
        self.assertEqual(gpu["iommu"], {
            "group": "40",
            "visibility": "visible",
            "isolated_nvidia_only": True,
            "non_nvidia_siblings": [],
        })
        self.assertFalse(any("shares IOMMU group" in w for w in result["warnings"]))

    def test_iommu_shared_with_non_nvidia_sibling_warns(self):
        self._add_pci_dev("0000:01:00.0", "0x10de", "0x2702", "0x030000", "nvidia_rs", group=7)
        self._add_pci_dev("0000:00:01.0", "0x8086", "0x1901", "0x060400", "pcieport", group=7)
        result = self.report()
        self.assertFalse(result["vfio"]["vfio_pci_driver_loaded"])
        gpu = result["pci"]["nvidia_functions"][0]
        self.assertEqual(gpu["iommu"], {
            "group": "7",
            "visibility": "visible",
            "isolated_nvidia_only": False,
            "non_nvidia_siblings": ["0000:00:01.0"],
        })
        self.assertTrue(any("0000:01:00.0 shares IOMMU group 7" in w for w in result["warnings"]))

    def test_iommu_unreadable_sibling_vendor_is_unverified(self):
        self._add_pci_dev("0000:01:00.0", "0x10de", "0x2702", "0x030000", None, group=12)
        sib = self.sys / "bus/pci/devices/0000:00:02.0"
        sib.mkdir(parents=True)
        (self.sys / "kernel/iommu_groups/12/devices/0000:00:02.0").symlink_to(sib)
        result = self.report()
        gpu = result["pci"]["nvidia_functions"][0]
        self.assertIsNone(gpu["iommu"]["isolated_nvidia_only"])
        self.assertEqual(gpu["iommu"]["non_nvidia_siblings"], [])
        self.assertFalse(any("shares IOMMU group" in w for w in result["warnings"]))

    def test_iommu_missing_self_member_is_unverified(self):
        self._add_pci_dev("0000:01:00.0", "0x10de", "0x2702", "0x030000", None, group=None)
        self._add_pci_dev("0000:02:00.0", "0x10de", "0x2702", "0x030000", None, group=41)
        (self.sys / "bus/pci/devices/0000:01:00.0/iommu_group").symlink_to(
            self.sys / "kernel/iommu_groups/41"
        )
        result = self.report()
        gpu = next(g for g in result["pci"]["nvidia_functions"] if g["bdf"] == "0000:01:00.0")
        self.assertIsNone(gpu["iommu"]["isolated_nvidia_only"])
        self.assertEqual(gpu["iommu"]["non_nvidia_siblings"], [])
        self.assertTrue(any("0000:01:00.0" in w and "could not be verified" in w for w in result["warnings"]))

        # Even if group 41 lists a non-NVIDIA device, missing self stays unverified.
        self._add_pci_dev("0000:00:01.0", "0x8086", "0x1901", "0x060400", "pcieport", group=41)
        result = self.report()
        gpu = next(g for g in result["pci"]["nvidia_functions"] if g["bdf"] == "0000:01:00.0")
        self.assertIsNone(gpu["iommu"]["isolated_nvidia_only"])
        self.assertEqual(gpu["iommu"]["non_nvidia_siblings"], [])

    def test_iommu_missing_warns_only_with_nvidia_gpus(self):
        self.assertFalse(any("IOMMU groups are not visible" in w for w in self.report()["warnings"]))
        self._add_pci_dev("0000:01:00.0", "0x10de")
        result = self.report()
        self.assertEqual(result["vfio"]["iommu_groups_visibility"], "missing")
        self.assertIsNone(result["vfio"]["iommu_group_count"])
        self.assertTrue(any("IOMMU groups are not visible" in w for w in result["warnings"]))

    def test_boot_policy_modes_and_secret_redaction(self):
        self.assertEqual(self.report()["boot_policy"]["mode"], "unconfigured")

        # Comments only do not trigger blacklist or autoload.
        self.put(self.etc, "modprobe.d/nvdriver.conf",
                 "# blacklist nvidia\n# install nvidia /bin/false\noptions nvidia_rs secret_tok=/private/tok\n")
        res = self.report()
        self.assertEqual(res["boot_policy"]["mode"], "options_only")
        self.assertFalse(res["boot_policy"]["blacklists_stock_nvidia"])
        self.assertFalse(res["boot_policy"]["autoloads_nvidia_rs"])
        self.assertNotIn("/private/tok", json.dumps(res))

        # Half-applied: blacklist without modules-load.
        self.put(self.etc, "modprobe.d/nvdriver.conf", "blacklist nvidia\noptions nvidia_rs runtime_engines=1\n")
        res = self.report()
        self.assertEqual(res["boot_policy"]["mode"], "half_applied")
        self.assertTrue(res["boot_policy"]["has_blacklist_nvidia"])
        self.assertFalse(res["boot_policy"]["has_blocking_install_override"])
        self.assertTrue(any("half-applied" in w for w in res["warnings"]))
        self.assertTrue(any("Plain blacklist directive for nvidia" in w and "unverified" in w for w in res["warnings"]))

        # Full autoload: blacklist + modules-load.
        self.put(self.etc, "modules-load.d/nvdriver.conf", "# comment\nnvidia_rs\n")
        res = self.report()
        self.assertEqual(res["boot_policy"]["mode"], "autoload")
        self.assertFalse(any("half-applied" in w for w in res["warnings"]))
        self.assertTrue(any("Plain blacklist directive for nvidia" in w for w in res["warnings"]))

        # Half-applied reverse: modules-load without blacklist.
        self.put(self.etc, "modprobe.d/nvdriver.conf", "options nvidia_rs runtime_engines=1\n")
        res = self.report()
        self.assertEqual(res["boot_policy"]["mode"], "half_applied")

        # External blocking override under arbitrary *.conf name (/usr/bin/false).
        (self.etc / "modules-load.d/nvdriver.conf").unlink()
        self.put(self.etc, "modprobe.d/50-blacklist-nvidia.conf", "install nvidia /usr/bin/false\n")
        res = self.report()
        self.assertEqual(res["boot_policy"]["mode"], "stock_blacklisted_external")
        self.assertTrue(res["boot_policy"]["blacklists_stock_nvidia"])
        self.assertTrue(res["boot_policy"]["has_blocking_install_override"])
        self.assertFalse(res["boot_policy"]["has_blacklist_nvidia"])
        self.assertTrue(any("Blocking install override for nvidia" in w and "unverified" in w for w in res["warnings"]))

        # Hyphenated module name in modules-load.d/*.conf counts as autoload.
        (self.etc / "modprobe.d/50-blacklist-nvidia.conf").unlink()
        self.put(self.etc, "modules-load.d/nvidia-rs.conf", "nvidia-rs\n")
        res = self.report()
        self.assertTrue(res["boot_policy"]["autoloads_nvidia_rs"])
        self.assertEqual(res["boot_policy"]["mode"], "half_applied")

    def test_boot_policy_permission_error_is_inaccessible(self):
        path = self.put(self.etc, "modprobe.d/nvdriver.conf", "options nvidia_rs runtime_engines=1\n")
        original = os.open
        def open_deny(target, *args, **kwargs):
            if Path(target) == path:
                raise PermissionError("denied")
            return original(target, *args, **kwargs)
        with mock.patch.object(preflight.os, "open", open_deny):
            res = self.report()
        self.assertEqual(res["boot_policy"]["mode"], "unverified")
        self.assertEqual(res["boot_policy"]["files"]["etc/modprobe.d/nvdriver.conf"]["state"], "inaccessible")
        self.assertTrue(any("conflict check is unverified" in w for w in res["warnings"]))

    def test_boot_policy_continuations_unverified_install_and_option_accumulation(self):
        # Earlier file options must not be reset by a comment-only nvdriver.conf.
        self.put(self.etc, "modprobe.d/50-custom.conf", "options \\\n  nvidia_rs runtime_engines=1\n")
        self.put(self.etc, "modprobe.d/nvdriver.conf", "# comment only\n")
        res = self.report()
        self.assertTrue(res["boot_policy"]["has_nvidia_rs_options"])
        self.assertEqual(res["boot_policy"]["mode"], "options_only")

        # Backslash-continued blacklist and install directives; comment continuation absorbs next line;
        # escaped double backslash does NOT continue onto the next line.
        self.put(
            self.etc,
            "modprobe.d/60-cont.conf",
            "# comment \\\n"
            "blacklist nvidia\n"
            "options nvidia_rs foo=\\\\\n"
            "blacklist \\\n"
            "  nvidia\n"
            "install \\\n"
            "  nvidia \\\n"
            "  /bin/false\n",
        )
        res = self.report()
        self.assertTrue(res["boot_policy"]["has_blacklist_nvidia"])
        self.assertTrue(res["boot_policy"]["has_blocking_install_override"])
        self.assertTrue(res["boot_policy"]["blacklists_stock_nvidia"])

        # Comment continuation must swallow the following line when no other blacklist exists.
        (self.etc / "modprobe.d/60-cont.conf").unlink()
        self.put(self.etc, "modprobe.d/61-comment-cont.conf", "# comment \\\nblacklist nvidia\n")
        res = self.report()
        self.assertFalse(res["boot_policy"]["blacklists_stock_nvidia"])

        # Non-blocking install hook (e.g. --ignore-install) is unverified, not a blacklist,
        # and its command text is never disclosed in JSON or --summary output.
        (self.etc / "modprobe.d/61-comment-cont.conf").unlink()
        self.put(
            self.etc,
            "modprobe.d/70-hook.conf",
            "install nvidia /sbin/modprobe --ignore-install nvidia\n",
        )
        res = self.report()
        self.assertFalse(res["boot_policy"]["blacklists_stock_nvidia"])
        self.assertFalse(res["boot_policy"]["has_blocking_install_override"])
        self.assertTrue(res["boot_policy"]["has_unverified_install_override"])
        self.assertEqual(res["boot_policy"]["mode"], "unverified")
        self.assertFalse(res["boot_policy"]["unreadable"])
        self.assertTrue(any("Unverified install override for nvidia" in w for w in res["warnings"]))
        self.assertFalse(any("could not be completely read" in w for w in res["warnings"]))
        dumped = json.dumps(res)
        summary = preflight.format_summary(res)
        for secret in ("/sbin/modprobe", "--ignore-install"):
            self.assertNotIn(secret, dumped)
            self.assertNotIn(secret, summary)

        # Unverified install hook in another file must not hide half_applied warning.
        self.put(self.etc, "modprobe.d/nvdriver.conf", "blacklist nvidia\n")
        res = self.report()
        self.assertEqual(res["boot_policy"]["mode"], "unverified")
        self.assertTrue(res["boot_policy"]["half_applied"])
        self.assertTrue(any("half-applied" in w for w in res["warnings"]))
        self.assertTrue(any("Unverified install override for nvidia" in w for w in res["warnings"]))

    def test_boot_policy_kmod_escaping(self):
        # Single backslash inside directive token is unescaped by kmod.
        self.put(self.etc, "modprobe.d/10-esc.conf", r"blacklist n\vidia" + "\n")
        res = self.report()
        self.assertTrue(res["boot_policy"]["has_blacklist_nvidia"])
        self.assertTrue(res["boot_policy"]["blacklists_stock_nvidia"])

        # Escaped double backslash produces a literal backslash, not "nvidia".
        self.put(self.etc, "modprobe.d/10-esc.conf", r"blacklist n\\vidia" + "\n")
        res = self.report()
        self.assertFalse(res["boot_policy"]["has_blacklist_nvidia"])
        self.assertFalse(res["boot_policy"]["blacklists_stock_nvidia"])

        # Escaping applies to install and options tokens as well.
        self.put(
            self.etc,
            "modprobe.d/10-esc.conf",
            r"install n\vidia /bin/fal\se" + "\n" + r"options nvidia\_rs foo=1" + "\n",
        )
        res = self.report()
        self.assertTrue(res["boot_policy"]["has_blocking_install_override"])
        self.assertTrue(res["boot_policy"]["blacklists_stock_nvidia"])
        self.assertTrue(res["boot_policy"]["has_nvidia_rs_options"])

        # Trailing lone backslash at EOF is version-dependent across kmod releases
        # (v33 keeps the escape byte; v34.2 drops it), so flag it as unverified.
        self.put(self.etc, "modprobe.d/10-esc.conf", "blacklist nvidia\\")
        res = self.report()
        self.assertEqual(res["boot_policy"]["mode"], "unverified")
        self.assertTrue(res["boot_policy"]["has_ambiguous_eof_escape"])
        self.assertTrue(any("trailing backslash at EOF" in w for w in res["warnings"]))

        # Trailing lone backslash on a comment line at EOF is not ambiguous.
        self.put(self.etc, "modprobe.d/10-esc.conf", "# comment\\")
        self.assertFalse(self.report()["boot_policy"]["has_ambiguous_eof_escape"])

        # Ambiguous install hook at EOF shadows a later blocking install hook as unverified.
        self.put(self.etc, "modprobe.d/10-esc.conf", "install nvidia /sbin/modprobe --ignore-install nvidia\\")
        self.put(self.etc, "modprobe.d/90-block.conf", "install nvidia /bin/false\n")
        res = self.report()
        self.assertTrue(res["boot_policy"]["has_ambiguous_eof_escape"])
        self.assertTrue(res["boot_policy"]["has_unverified_install_override"])
        self.assertFalse(res["boot_policy"]["has_blocking_install_override"])
        self.assertFalse(res["boot_policy"]["blacklists_stock_nvidia"])
        (self.etc / "modprobe.d/10-esc.conf").unlink()
        (self.etc / "modprobe.d/90-block.conf").unlink()

        # Ambiguous etc/modprobe.d/nvdriver.conf suppresses misleading half_applied warning.
        self.put(self.etc, "modprobe.d/nvdriver.conf", "blacklist nvidia\\")
        self.put(self.etc, "modules-load.d/nvdriver.conf", "nvidia_rs\n")
        res = self.report()
        self.assertEqual(res["boot_policy"]["mode"], "unverified")
        self.assertFalse(res["boot_policy"]["half_applied"])
        self.assertTrue(res["boot_policy"]["has_ambiguous_eof_escape"])
        (self.etc / "modules-load.d/nvdriver.conf").unlink()

        # Unrelated ambiguous options line preserves certain prefix and known half_applied mismatch.
        self.put(self.etc, "modprobe.d/nvdriver.conf", "blacklist nvidia\noptions nvidia_rs runtime_engines=1\\")
        res = self.report()
        self.assertEqual(res["boot_policy"]["mode"], "unverified")
        self.assertTrue(res["boot_policy"]["has_nvidia_rs_options"])
        self.assertTrue(res["boot_policy"]["has_blacklist_nvidia"])
        self.assertTrue(res["boot_policy"]["has_ambiguous_eof_escape"])
        self.assertTrue(res["boot_policy"]["half_applied"])
        self.assertTrue(any("half-applied" in w for w in res["warnings"]))
        self.assertTrue(any("trailing backslash at EOF" in w for w in res["warnings"]))

        # Trailing backslash directly on the options module name keeps has_nvidia_rs_options False.
        self.put(self.etc, "modprobe.d/nvdriver.conf", "options nvidia_rs\\")
        res = self.report()
        self.assertEqual(res["boot_policy"]["mode"], "unverified")
        self.assertFalse(res["boot_policy"]["has_nvidia_rs_options"])
        self.assertTrue(res["boot_policy"]["has_ambiguous_eof_escape"])

        # Space before trailing backslash leaves `install nvidia` ambiguous (3rd token under kmod v33).
        self.put(self.etc, "modprobe.d/10-inst-space.conf", "install nvidia \\")
        self.put(self.etc, "modprobe.d/90-block.conf", "install nvidia /bin/false\n")
        (self.etc / "modprobe.d/nvdriver.conf").unlink()
        res = self.report()
        self.assertTrue(res["boot_policy"]["has_unverified_install_override"])
        self.assertFalse(res["boot_policy"]["has_blocking_install_override"])
        self.assertFalse(res["boot_policy"]["blacklists_stock_nvidia"])
        (self.etc / "modprobe.d/10-inst-space.conf").unlink()
        (self.etc / "modprobe.d/90-block.conf").unlink()

        # Redundant ambiguous blacklist line after a certain blacklist still reports half_applied.
        self.put(self.etc, "modprobe.d/nvdriver.conf", "blacklist nvidia\nblacklist nvidia\\")
        res = self.report()
        self.assertEqual(res["boot_policy"]["mode"], "unverified")
        self.assertTrue(res["boot_policy"]["has_blacklist_nvidia"])
        self.assertTrue(res["boot_policy"]["half_applied"])

        # Argument-free `options nvidia_rs \` at EOF does not confirm has_nvidia_rs_options.
        self.put(self.etc, "modprobe.d/nvdriver.conf", "options nvidia_rs \\")
        res = self.report()
        self.assertEqual(res["boot_policy"]["mode"], "unverified")
        self.assertFalse(res["boot_policy"]["has_nvidia_rs_options"])
        self.assertTrue(res["boot_policy"]["has_ambiguous_eof_escape"])

        # Shadowed ambiguous install in nvdriver.conf must not suppress half_applied;
        # ambiguous blacklist in nvdriver.conf still suppresses it regardless of install precedence.
        self.put(self.etc, "modprobe.d/00-block.conf", "install nvidia /bin/false\n")
        self.put(
            self.etc,
            "modprobe.d/nvdriver.conf",
            "install nvidia /sbin/modprobe --ignore-install nvidia\\",
        )
        self.put(self.etc, "modules-load.d/nvdriver.conf", "nvidia_rs\n")
        res = self.report()
        self.assertEqual(res["boot_policy"]["mode"], "unverified")
        self.assertTrue(res["boot_policy"]["half_applied"])
        self.assertTrue(any("half-applied" in w for w in res["warnings"]))
        self.assertTrue(any("trailing backslash at EOF" in w for w in res["warnings"]))

        self.put(self.etc, "modprobe.d/nvdriver.conf", "blacklist nvidia\\")
        res = self.report()
        self.assertEqual(res["boot_policy"]["mode"], "unverified")
        self.assertFalse(res["boot_policy"]["half_applied"])
        (self.etc / "modprobe.d/00-block.conf").unlink()
        (self.etc / "modprobe.d/nvdriver.conf").unlink()
        (self.etc / "modules-load.d/nvdriver.conf").unlink()

        # Uncertain earlier install match does not shadow an ambiguous install in nvdriver.conf.
        self.put(self.etc, "modprobe.d/00-uncertain.conf", "install nvid[a /bin/false\n")
        self.put(self.etc, "modprobe.d/nvdriver.conf", "install nvidia /bin/false\\")
        self.put(self.etc, "modules-load.d/nvdriver.conf", "nvidia_rs\n")
        res = self.report()
        self.assertEqual(res["boot_policy"]["mode"], "unverified")
        self.assertFalse(res["boot_policy"]["half_applied"])
        self.assertFalse(any("half-applied" in w for w in res["warnings"]))
        (self.etc / "modprobe.d/00-uncertain.conf").unlink()

        # Confirmed earlier match with unverified command still shadows nvdriver.conf's ambiguous install.
        self.put(
            self.etc,
            "modprobe.d/00-custom.conf",
            "install nvidia /sbin/modprobe --ignore-install nvidia\n",
        )
        res = self.report()
        self.assertEqual(res["boot_policy"]["mode"], "unverified")
        self.assertTrue(res["boot_policy"]["half_applied"])
        self.assertTrue(any("half-applied" in w for w in res["warnings"]))
        (self.etc / "modprobe.d/00-custom.conf").unlink()
        (self.etc / "modules-load.d/nvdriver.conf").unlink()

        # Definite blocking install in nvdriver.conf + trailing ambiguous blacklist at EOF
        # without autoload still reports half_applied (nv_bl is already True).
        self.put(self.etc, "modprobe.d/nvdriver.conf", "install nvidia /bin/false\nblacklist nvidia\\")
        res = self.report()
        self.assertEqual(res["boot_policy"]["mode"], "unverified")
        self.assertTrue(res["boot_policy"]["has_blocking_install_override"])
        self.assertTrue(res["boot_policy"]["has_ambiguous_eof_escape"])
        self.assertTrue(res["boot_policy"]["half_applied"])
        self.assertTrue(any("half-applied" in w for w in res["warnings"]))
        (self.etc / "modprobe.d/nvdriver.conf").unlink()

        # Confirmed EOF module match (len >= 3) still shadows nvdriver.conf's ambiguous install.
        self.put(
            self.etc,
            "modprobe.d/00-eof-custom.conf",
            "install nvidia /sbin/modprobe --ignore-install nvidia\\",
        )
        self.put(self.etc, "modprobe.d/nvdriver.conf", "install nvidia /bin/false\\")
        self.put(self.etc, "modules-load.d/nvdriver.conf", "nvidia_rs\n")
        res = self.report()
        self.assertEqual(res["boot_policy"]["mode"], "unverified")
        self.assertTrue(res["boot_policy"]["half_applied"])
        self.assertTrue(any("half-applied" in w for w in res["warnings"]))
        (self.etc / "modprobe.d/00-eof-custom.conf").unlink()
        (self.etc / "modules-load.d/nvdriver.conf").unlink()

        # Intra-file uncertain blocking candidate before definite blocking install keeps both flags.
        self.put(
            self.etc,
            "modprobe.d/nvdriver.conf",
            "install nvid[a /bin/false\ninstall nvidia /bin/false\n",
        )
        res = self.report()
        self.assertEqual(res["boot_policy"]["mode"], "unverified")
        self.assertTrue(res["boot_policy"]["has_blocking_install_override"])
        self.assertTrue(res["boot_policy"]["has_unverified_install_override"])
        self.assertTrue(res["boot_policy"]["blacklists_stock_nvidia"])
        self.assertTrue(res["boot_policy"]["half_applied"])
        self.assertTrue(any("Blocking install override for nvidia" in w for w in res["warnings"]))
        self.assertTrue(any("Unverified install override for nvidia" in w for w in res["warnings"]))
        (self.etc / "modprobe.d/nvdriver.conf").unlink()

        # Cross-file uncertain blocking candidate before definite blocking install keeps blocking.
        self.put(self.etc, "modprobe.d/00-uncertain-block.conf", "install nvid[a /bin/false\n")
        self.put(self.etc, "modprobe.d/90-block.conf", "install nvidia /bin/false\n")
        res = self.report()
        self.assertEqual(res["boot_policy"]["mode"], "unverified")
        self.assertTrue(res["boot_policy"]["has_blocking_install_override"])
        self.assertTrue(res["boot_policy"]["has_unverified_install_override"])
        self.assertTrue(res["boot_policy"]["blacklists_stock_nvidia"])
        (self.etc / "modprobe.d/00-uncertain-block.conf").unlink()

        # Cross-file uncertain non-blocking candidate before definite blocking install stays unverified.
        self.put(
            self.etc,
            "modprobe.d/00-uncertain-nonblock.conf",
            "install nvid[a /sbin/modprobe --ignore-install nvidia\n",
        )
        res = self.report()
        self.assertEqual(res["boot_policy"]["mode"], "unverified")
        self.assertFalse(res["boot_policy"]["has_blocking_install_override"])
        self.assertTrue(res["boot_policy"]["has_unverified_install_override"])
        self.assertFalse(res["boot_policy"]["blacklists_stock_nvidia"])
        (self.etc / "modprobe.d/90-block.conf").unlink()

        # Uncertain non-blocking (cross-file or intra-file) or mixed uncertain candidates
        # competing with nvdriver.conf blocking policy suppress misleading half_applied.
        self.put(self.etc, "modules-load.d/nvdriver.conf", "nvidia_rs\n")
        self.put(self.etc, "modprobe.d/nvdriver.conf", "install nvidia /bin/false\n")
        res = self.report()
        self.assertEqual(res["boot_policy"]["mode"], "unverified")
        self.assertFalse(res["boot_policy"]["half_applied"])
        (self.etc / "modprobe.d/00-uncertain-nonblock.conf").unlink()

        for body in (
            "install nvid[a /sbin/modprobe --ignore-install nvidia\ninstall nvidia /bin/false\n",
            "install nvid[a /bin/false\ninstall nvid[b /sbin/modprobe --ignore-install nvidia\n",
        ):
            self.put(self.etc, "modprobe.d/nvdriver.conf", body)
            res = self.report()
            self.assertEqual(res["boot_policy"]["mode"], "unverified")
            self.assertFalse(res["boot_policy"]["half_applied"])

        self.put(self.etc, "modprobe.d/00-uncertain-block.conf", "install nvid[a /bin/false\n")
        self.put(self.etc, "modprobe.d/nvdriver.conf", "install nvidia /bin/false\n")
        res = self.report()
        self.assertEqual(res["boot_policy"]["mode"], "unverified")
        self.assertTrue(res["boot_policy"]["has_blocking_install_override"])
        self.assertTrue(res["boot_policy"]["blacklists_stock_nvidia"])
        self.assertFalse(res["boot_policy"]["half_applied"])
        (self.etc / "modprobe.d/00-uncertain-block.conf").unlink()
        (self.etc / "modprobe.d/nvdriver.conf").unlink()
        (self.etc / "modules-load.d/nvdriver.conf").unlink()

        # Repeated wildcards match cleanly without backtracking.
        self.assertEqual(
            preflight._match_kmod_install_pattern("*" * 30 + "x", "nvidia"),
            "no_match",
        )

        # Raw CRLF matches kmod freadline_wrapped: backslash before \r escapes \r,
        # so it does NOT continue the line onto the next physical line.
        self.put(self.etc, "modprobe.d/10-esc.conf", b"# comment \\\r\nblacklist nvidia\n")
        res = self.report()
        self.assertTrue(res["boot_policy"]["has_blacklist_nvidia"])
        self.put(self.etc, "modprobe.d/10-esc.conf", b"options nvidia_rs a=1\\\r\nblacklist nvidia\n")
        res = self.report()
        self.assertTrue(res["boot_policy"]["has_blacklist_nvidia"])
        self.assertTrue(res["boot_policy"]["has_nvidia_rs_options"])

        # Escaped '#' becomes a literal comment; triple backslash continues;
        # trailing even backslash pair at EOF keeps a literal backslash (no match);
        # continuation directly before EOF still yields the directive.
        self.put(self.etc, "modprobe.d/10-esc.conf", r"\#blacklist nvidia" + "\n")
        self.assertFalse(self.report()["boot_policy"]["has_blacklist_nvidia"])
        self.put(self.etc, "modprobe.d/10-esc.conf", "blacklist \\\n  nvidia\n")
        self.assertTrue(self.report()["boot_policy"]["has_blacklist_nvidia"])
        self.put(self.etc, "modprobe.d/10-esc.conf", "options nvidia_rs a=\\\\\\\nblacklist nvidia\n")
        self.assertFalse(self.report()["boot_policy"]["has_blacklist_nvidia"])
        self.put(self.etc, "modprobe.d/10-esc.conf", r"blacklist nvidia\\" )
        res = self.report()
        self.assertFalse(res["boot_policy"]["has_blacklist_nvidia"])
        self.assertFalse(res["boot_policy"]["has_ambiguous_eof_escape"])
        self.put(self.etc, "modprobe.d/10-esc.conf", "blacklist nvidia\\\n")
        res = self.report()
        self.assertTrue(res["boot_policy"]["has_blacklist_nvidia"])
        self.assertFalse(res["boot_policy"]["has_ambiguous_eof_escape"])

    def test_boot_policy_multi_root_precedence_and_masking(self):
        run_root = self.root / "run"
        usr_lib_root = self.root / "usr_lib"
        roots = [("etc", self.etc), ("run", run_root), ("usr/lib", usr_lib_root)]

        def collect_roots():
            return preflight.collect(
                "6.12-test",
                self.build,
                self.sys,
                self.fw,
                lambda _: "/fake/tool",
                self.etc,
                policy_roots=roots,
            )

        # Synthetic etc_root without policy_roots stays scoped to etc only.
        default_res = self.report()
        self.assertEqual(default_res["boot_policy"]["search_roots"], ["etc"])
        self.assertEqual(
            set(default_res["boot_policy"]["directories"].keys()),
            {"etc/modprobe.d", "etc/modules-load.d"},
        )

        # Vendor blacklist in usr/lib is detected with all configured roots reported.
        self.put(usr_lib_root, "modprobe.d/50-vendor.conf", "blacklist nvidia\n")
        res = collect_roots()
        policy = res["boot_policy"]
        self.assertEqual(policy["search_roots"], ["etc", "run", "usr/lib"])
        self.assertEqual(policy["directories"]["usr/lib/modprobe.d"], "visible")
        self.assertEqual(policy["directories"]["run/modprobe.d"], "missing")
        self.assertEqual(policy["mode"], "stock_blacklisted_external")
        self.assertTrue(policy["blacklists_stock_nvidia"])
        self.assertIn("usr/lib/modprobe.d/50-vendor.conf", policy["files"])
        self.assertTrue(any("Plain blacklist directive for nvidia" in w for w in res["warnings"]))
        self.assertFalse(any("/etc/modprobe.d" in w for w in res["warnings"]))

        # Same-name file in run/ masks usr/lib/.
        self.put(run_root, "modprobe.d/50-vendor.conf", "# masked at runtime\n")
        res = collect_roots()
        policy = res["boot_policy"]
        self.assertEqual(policy["mode"], "unconfigured")
        self.assertFalse(policy["blacklists_stock_nvidia"])
        self.assertIn("run/modprobe.d/50-vendor.conf", policy["files"])
        self.assertNotIn("usr/lib/modprobe.d/50-vendor.conf", policy["files"])

        # Same-name file in etc/ masks both run/ and usr/lib/.
        self.put(self.etc, "modprobe.d/50-vendor.conf", "install nvidia /bin/false\n")
        res = collect_roots()
        policy = res["boot_policy"]
        self.assertEqual(policy["mode"], "stock_blacklisted_external")
        self.assertTrue(policy["has_blocking_install_override"])
        self.assertFalse(policy["has_blacklist_nvidia"])
        self.assertIn("etc/modprobe.d/50-vendor.conf", policy["files"])
        self.assertNotIn("run/modprobe.d/50-vendor.conf", policy["files"])

        # Vendor autoload in usr/lib/modules-load.d is detected and masked by empty etc/.
        (self.etc / "modprobe.d/50-vendor.conf").unlink()
        (run_root / "modprobe.d/50-vendor.conf").unlink()
        (usr_lib_root / "modprobe.d/50-vendor.conf").unlink()
        self.put(usr_lib_root, "modules-load.d/nvdriver.conf", "nvidia_rs\n")
        res = collect_roots()
        self.assertTrue(res["boot_policy"]["autoloads_nvidia_rs"])
        self.assertEqual(res["boot_policy"]["mode"], "half_applied")
        self.put(self.etc, "modules-load.d/nvdriver.conf", "")
        res = collect_roots()
        self.assertFalse(res["boot_policy"]["autoloads_nvidia_rs"])
        self.assertEqual(res["boot_policy"]["mode"], "unconfigured")

        # Symlinked lib -> usr/lib deduplicates basenames cleanly.
        lib_root = self.root / "lib"
        lib_root.symlink_to(usr_lib_root)
        res = preflight.boot_policy(
            self.etc,
            policy_roots=[("etc", self.etc), ("run", run_root), ("usr/lib", usr_lib_root), ("lib", lib_root)],
        )
        self.assertEqual(res["directories"]["lib/modules-load.d"], "visible")
        self.assertIn("etc/modules-load.d/nvdriver.conf", res["files"])
        self.assertNotIn("usr/lib/modules-load.d/nvdriver.conf", res["files"])
        self.assertNotIn("lib/modules-load.d/nvdriver.conf", res["files"])

        # Inaccessible higher-precedence file masks lower-precedence file and forces unverified.
        self.put(self.etc, "modprobe.d/50-vendor.conf", "options nvidia_rs a=1\n")
        self.put(usr_lib_root, "modprobe.d/50-vendor.conf", "blacklist nvidia\n")
        original_open = os.open

        def open_deny(target, *args, **kwargs):
            if Path(target) == self.etc / "modprobe.d/50-vendor.conf":
                raise PermissionError("denied")
            return original_open(target, *args, **kwargs)

        with mock.patch.object(preflight.os, "open", open_deny):
            res = collect_roots()
        self.assertEqual(res["boot_policy"]["mode"], "unverified")
        self.assertTrue(res["boot_policy"]["unreadable"])
        self.assertEqual(res["boot_policy"]["files"]["etc/modprobe.d/50-vendor.conf"]["state"], "inaccessible")
        self.assertNotIn("usr/lib/modprobe.d/50-vendor.conf", res["boot_policy"]["files"])
        self.assertFalse(res["boot_policy"]["has_blacklist_nvidia"])

        # Inaccessible etc/modprobe.d forces unverified even when usr/lib/modprobe.d is readable
        # and contains a vendor blacklist.
        (self.etc / "modprobe.d").mkdir(parents=True, exist_ok=True)
        original_iterdir = Path.iterdir

        def iterdir_deny(self_path):
            if self_path == self.etc / "modprobe.d":
                raise PermissionError("denied")
            return original_iterdir(self_path)

        with mock.patch.object(Path, "iterdir", iterdir_deny):
            res = collect_roots()
        self.assertEqual(res["boot_policy"]["mode"], "unverified")
        self.assertTrue(res["boot_policy"]["unreadable"])
        self.assertEqual(res["boot_policy"]["directories"]["etc/modprobe.d"], "inaccessible")
        self.assertEqual(res["boot_policy"]["directories"]["usr/lib/modprobe.d"], "visible")
        self.assertTrue(res["boot_policy"]["has_blacklist_nvidia"])

        # policy_roots validation rejects bare paths, empty lists, empty labels, and duplicate labels.
        for bad in (
            [self.etc],
            [],
            [("", self.etc)],
            [("etc", self.etc), ("etc", run_root)],
        ):
            with self.assertRaises(ValueError):
                preflight.boot_policy(self.etc, policy_roots=bad)

    def test_boot_policy_dotfiles_wildcards_install_precedence_and_vendor_nvdriver(self):
        usr_lib_root = self.root / "usr_lib"
        roots = [("etc", self.etc), ("usr/lib", usr_lib_root)]

        def collect_roots():
            return preflight.collect(
                "6.12-test",
                self.build,
                self.sys,
                self.fw,
                lambda _: "/fake/tool",
                self.etc,
                policy_roots=roots,
            )

        # Hidden dotfiles are ignored in both modprobe.d and modules-load.d.
        self.put(self.etc, "modprobe.d/.nvidia.conf", "blacklist nvidia\n")
        self.put(self.etc, "modules-load.d/.nvidia_rs.conf", "nvidia_rs\n")
        res = collect_roots()
        self.assertEqual(res["boot_policy"]["mode"], "unconfigured")
        self.assertFalse(res["boot_policy"]["has_blacklist_nvidia"])
        self.assertFalse(res["boot_policy"]["autoloads_nvidia_rs"])
        self.assertEqual(res["boot_policy"]["files"], {})

        # Wildcard install patterns match nvidia via fnmatch; blacklist stays exact.
        self.put(self.etc, "modprobe.d/10-wild.conf", "blacklist nvidia*\ninstall nvidia_uvm /bin/false\n")
        res = collect_roots()
        self.assertFalse(res["boot_policy"]["has_blacklist_nvidia"])
        self.assertFalse(res["boot_policy"]["has_blocking_install_override"])
        self.put(self.etc, "modprobe.d/10-wild.conf", "install nvidia* /bin/false\n")
        res = collect_roots()
        self.assertTrue(res["boot_policy"]["has_blocking_install_override"])
        self.assertTrue(res["boot_policy"]["blacklists_stock_nvidia"])
        self.put(self.etc, "modprobe.d/10-wild.conf", "install nvid?a /bin/false\n")
        self.assertTrue(collect_roots()["boot_policy"]["has_blocking_install_override"])

        # Global filename precedence: 00-local.conf unverified hook shadows 90-vendor.conf blocking hook,
        # while per-file observations remain intact.
        (self.etc / "modprobe.d/10-wild.conf").unlink()
        self.put(self.etc, "modprobe.d/00-local.conf", "install nvidia /sbin/modprobe --ignore-install nvidia\n")
        self.put(usr_lib_root, "modprobe.d/90-vendor.conf", "install nvidia /bin/false\n")
        res = collect_roots()
        policy = res["boot_policy"]
        self.assertTrue(policy["has_unverified_install_override"])
        self.assertFalse(policy["has_blocking_install_override"])
        self.assertFalse(policy["blacklists_stock_nvidia"])
        self.assertFalse(any("Blocking install override for nvidia" in w for w in res["warnings"]))
        self.assertTrue(any("Unverified install override for nvidia" in w for w in res["warnings"]))
        self.assertTrue(policy["files"]["usr/lib/modprobe.d/90-vendor.conf"]["has_blocking_install_override"])

        # Reverse order: 00-block.conf shadows 90-hook.conf.
        (self.etc / "modprobe.d/00-local.conf").unlink()
        (usr_lib_root / "modprobe.d/90-vendor.conf").unlink()
        self.put(self.etc, "modprobe.d/00-block.conf", "install nvidia /bin/false\n")
        self.put(usr_lib_root, "modprobe.d/90-hook.conf", "install nvidia /sbin/modprobe --ignore-install nvidia\n")
        res = collect_roots()
        policy = res["boot_policy"]
        self.assertTrue(policy["has_blocking_install_override"])
        self.assertFalse(policy["has_unverified_install_override"])
        self.assertTrue(policy["blacklists_stock_nvidia"])
        self.assertEqual(policy["mode"], "stock_blacklisted_external")

        # First matching install line within a single file wins.
        (self.etc / "modprobe.d/00-block.conf").unlink()
        (usr_lib_root / "modprobe.d/90-hook.conf").unlink()
        self.put(
            self.etc,
            "modprobe.d/20-multi.conf",
            "install nvidia /sbin/modprobe --ignore-install nvidia\ninstall nvidia /bin/false\n",
        )
        res = collect_roots()
        self.assertTrue(res["boot_policy"]["has_unverified_install_override"])
        self.assertFalse(res["boot_policy"]["has_blocking_install_override"])
        self.assertTrue(res["boot_policy"]["files"]["etc/modprobe.d/20-multi.conf"]["has_blocking_install_override"])

        # Vendor usr/lib/modprobe.d/nvdriver.conf is external policy, not half_applied installer state.
        (self.etc / "modprobe.d/20-multi.conf").unlink()
        self.put(usr_lib_root, "modprobe.d/nvdriver.conf", "blacklist nvidia\n")
        res = collect_roots()
        self.assertEqual(res["boot_policy"]["mode"], "stock_blacklisted_external")
        self.assertFalse(res["boot_policy"]["half_applied"])

        # Bracket ranges, negated classes (both ! and ^), and unsupported glob syntax.
        (usr_lib_root / "modprobe.d/nvdriver.conf").unlink()
        for pat in ("nvid[a-z]a", "[m-o]vidia", "nvid[^z]a"):
            self.put(self.etc, "modprobe.d/10-bracket.conf", f"install {pat} /bin/false\n")
            res = collect_roots()
            self.assertTrue(res["boot_policy"]["has_blocking_install_override"], pat)
        for pat in ("nvid[^i]a", "nvid[!i]a"):
            self.put(self.etc, "modprobe.d/10-bracket.conf", f"install {pat} /bin/false\n")
            res = collect_roots()
            self.assertFalse(res["boot_policy"]["has_blocking_install_override"], pat)
            self.assertEqual(res["boot_policy"]["mode"], "unconfigured", pat)
        for pat in ("nvid[[:alpha:]]a", "nvid[a"):
            self.put(self.etc, "modprobe.d/10-bracket.conf", f"install {pat} /bin/false\n")
            res = collect_roots()
            self.assertTrue(res["boot_policy"]["has_unverified_install_override"], pat)
            self.assertFalse(res["boot_policy"]["has_blocking_install_override"], pat)
            self.assertEqual(res["boot_policy"]["mode"], "unverified", pat)

        # Cross-root global filename ordering: usr/lib/00-vendor.conf precedes etc/90-local.conf.
        (self.etc / "modprobe.d/10-bracket.conf").unlink()
        self.put(usr_lib_root, "modprobe.d/00-vendor.conf", "install nvidia /sbin/modprobe --ignore-install nvidia\n")
        self.put(self.etc, "modprobe.d/90-local.conf", "install nvidia /bin/false\n")
        res = collect_roots()
        self.assertTrue(res["boot_policy"]["has_unverified_install_override"])
        self.assertFalse(res["boot_policy"]["has_blocking_install_override"])
        self.assertFalse(res["boot_policy"]["blacklists_stock_nvidia"])

        # Vanished file between directory enumeration and open forces unverified.
        (usr_lib_root / "modprobe.d/00-vendor.conf").unlink()
        (self.etc / "modprobe.d/90-local.conf").unlink()
        vanishing = self.put(self.etc, "modprobe.d/50-vanish.conf", "# masked\n")
        original_open = os.open

        def open_vanish(target, *args, **kwargs):
            if Path(target) == vanishing:
                raise FileNotFoundError("vanished")
            return original_open(target, *args, **kwargs)

        with mock.patch.object(preflight.os, "open", open_vanish):
            res = collect_roots()
        self.assertEqual(res["boot_policy"]["mode"], "unverified")
        self.assertTrue(res["boot_policy"]["unreadable"])
        self.assertEqual(res["boot_policy"]["files"]["etc/modprobe.d/50-vanish.conf"]["state"], "missing")

    def test_boot_policy_special_files_and_dev_null_masking(self):
        usr_lib_root = self.root / "usr_lib"
        roots = [("etc", self.etc), ("usr/lib", usr_lib_root)]

        def collect_roots():
            return preflight.collect(
                "6.12-test",
                self.build,
                self.sys,
                self.fw,
                lambda _: "/fake/tool",
                self.etc,
                policy_roots=roots,
            )

        # /dev/null masks lower-precedence modprobe.d and modules-load.d files cleanly.
        self.put(usr_lib_root, "modprobe.d/50-vendor.conf", "blacklist nvidia\n")
        self.put(usr_lib_root, "modules-load.d/nvdriver.conf", "nvidia_rs\n")
        (self.etc / "modprobe.d").mkdir(parents=True, exist_ok=True)
        (self.etc / "modules-load.d").mkdir(parents=True, exist_ok=True)
        (self.etc / "modprobe.d/50-vendor.conf").symlink_to("/dev/null")
        (self.etc / "modules-load.d/nvdriver.conf").symlink_to("/dev/null")
        res = collect_roots()
        policy = res["boot_policy"]
        self.assertEqual(policy["mode"], "unconfigured")
        self.assertFalse(policy["unreadable"])
        self.assertFalse(policy["has_blacklist_nvidia"])
        self.assertFalse(policy["autoloads_nvidia_rs"])
        self.assertEqual(policy["files"]["etc/modprobe.d/50-vendor.conf"]["state"], "readable")
        self.assertEqual(policy["files"]["etc/modules-load.d/nvdriver.conf"]["state"], "readable")

        # FIFO is rejected without blocking on open().
        fifo_path = self.etc / "modprobe.d/60-fifo.conf"
        os.mkfifo(fifo_path)
        res = collect_roots()
        self.assertEqual(res["boot_policy"]["mode"], "unverified")
        self.assertTrue(res["boot_policy"]["unreadable"])
        self.assertEqual(res["boot_policy"]["files"]["etc/modprobe.d/60-fifo.conf"]["state"], "unavailable")
        fifo_path.unlink()

        # Symlink to /dev/zero is rejected without unbounded reads.
        if Path("/dev/zero").exists():
            zero_path = self.etc / "modprobe.d/70-zero.conf"
            zero_path.symlink_to("/dev/zero")
            res = collect_roots()
            self.assertEqual(res["boot_policy"]["mode"], "unverified")
            self.assertTrue(res["boot_policy"]["unreadable"])
            self.assertEqual(res["boot_policy"]["files"]["etc/modprobe.d/70-zero.conf"]["state"], "unavailable")
            zero_path.unlink()

        # Exact boundary (MAX_POLICY_FILE_BYTES) is accepted; +1 byte is rejected as unavailable.
        big_path = self.etc / "modprobe.d/80-big.conf"
        big_path.write_bytes(b"#" * preflight.MAX_POLICY_FILE_BYTES)
        res = collect_roots()
        self.assertEqual(res["boot_policy"]["files"]["etc/modprobe.d/80-big.conf"]["state"], "readable")
        big_path.write_bytes(b"#" * (preflight.MAX_POLICY_FILE_BYTES + 1))
        res = collect_roots()
        self.assertEqual(res["boot_policy"]["mode"], "unverified")
        self.assertTrue(res["boot_policy"]["unreadable"])
        self.assertEqual(res["boot_policy"]["files"]["etc/modprobe.d/80-big.conf"]["state"], "unavailable")

    def test_boot_policy_nvidia_rs_blocking_and_empty_options(self):
        # Argument-free `options nvidia_rs` does not count as setting options.
        self.put(self.etc, "modprobe.d/nvdriver.conf", "options nvidia_rs\n")
        res = self.report()
        self.assertEqual(res["boot_policy"]["mode"], "unconfigured")
        self.assertFalse(res["boot_policy"]["has_nvidia_rs_options"])
        self.assertFalse(res["boot_policy"]["blocks_nvidia_rs"])

        # Wildcard `install nvidia* /bin/false` blocks both stock nvidia and nvidia_rs,
        # so mode must not be reported as autoload (even though modules-load.d lists nvidia_rs).
        self.put(self.etc, "modprobe.d/nvdriver.conf", "install nvidia* /bin/false\n")
        self.put(self.etc, "modules-load.d/nvdriver.conf", "nvidia_rs\n")
        res = self.report()
        policy = res["boot_policy"]
        self.assertEqual(policy["mode"], "nvidia_rs_blocked")
        self.assertTrue(policy["autoloads_nvidia_rs"])
        self.assertTrue(policy["has_blocking_install_override"])
        self.assertTrue(policy["has_blocking_install_nvidia_rs"])
        self.assertTrue(policy["blocks_nvidia_rs"])
        self.assertTrue(any("matching nvidia_rs" in w for w in res["warnings"]))
        (self.etc / "modules-load.d/nvdriver.conf").unlink()

        # Direct `install nvidia_rs /bin/false` blocks nvidia_rs without flagging stock nvidia.
        self.put(self.etc, "modprobe.d/nvdriver.conf", "install nvidia_rs /bin/false\n")
        res = self.report()
        policy = res["boot_policy"]
        self.assertEqual(policy["mode"], "nvidia_rs_blocked")
        self.assertFalse(policy["has_blocking_install_override"])
        self.assertTrue(policy["has_blocking_install_nvidia_rs"])
        self.assertTrue(policy["blocks_nvidia_rs"])

        # `blacklist nvidia_rs` (and hyphenated `blacklist nvidia-rs`) suppress alias autoload.
        for body in ("blacklist nvidia_rs\n", "blacklist nvidia-rs\n"):
            self.put(self.etc, "modprobe.d/nvdriver.conf", body)
            res = self.report()
            policy = res["boot_policy"]
            self.assertEqual(policy["mode"], "nvidia_rs_blocked")
            self.assertTrue(policy["has_blacklist_nvidia_rs"])
            self.assertFalse(policy["has_blacklist_nvidia"])
            self.assertTrue(policy["blocks_nvidia_rs"])
            self.assertTrue(any("Plain blacklist directive for nvidia_rs" in w for w in res["warnings"]))
        (self.etc / "modprobe.d/nvdriver.conf").unlink()

        # Cross-file precedence: earlier unverified install for nvidia_rs prevents a later
        # wildcard blocking rule from being reported as a confirmed nvidia_rs block.
        self.put(
            self.etc,
            "modprobe.d/00-custom.conf",
            "install nvidia_rs /sbin/modprobe --ignore-install nvidia_rs\n",
        )
        self.put(self.etc, "modprobe.d/90-block.conf", "install nvidia* /bin/false\n")
        res = self.report()
        policy = res["boot_policy"]
        self.assertTrue(policy["has_blocking_install_override"])
        self.assertFalse(policy["has_blocking_install_nvidia_rs"])
        self.assertTrue(policy["has_unverified_install_nvidia_rs"])
        self.assertEqual(policy["mode"], "unverified")
        (self.etc / "modprobe.d/00-custom.conf").unlink()
        (self.etc / "modprobe.d/90-block.conf").unlink()

    def test_summary_cli_output(self):
        self.prepared()
        self._add_pci_dev("0000:01:00.0", "0x10de", "0x2702", "0x030000", "nvidia_rs", group=40)
        self.put(self.etc, "modprobe.d/nvdriver.conf", "options nvidia_rs runtime_engines=1\n")
        sample = self.report()
        buf = io.StringIO()
        with mock.patch.object(preflight, "collect", return_value=sample), \
                mock.patch("sys.stdout", buf):
            preflight.main(["--summary", "--kernel-release", "6.12-test"])
        out = buf.getvalue()
        self.assertIn("Kernel: running=", out)
        self.assertIn("Secure Boot:", out)
        self.assertIn("VFIO/IOMMU: groups=1", out)
        self.assertIn("0000:01:00.0 device=0x2702 driver=nvidia_rs iommu_group=40 (nvidia-only)", out)
        self.assertIn("Boot Policy: mode=options_only", out)
        self.assertIn("Firmware: 0 inventoried file(s)", out)
        self.assertIn("Observed Build Blockers (0):", out)
        self.assertIn("Warnings (", out)
        self.assertIn("Scope:", out)
        self.assertNotIn("{", out)


if __name__ == "__main__":
    unittest.main()
