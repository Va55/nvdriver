#!/usr/bin/env python3
"""Offline tests for version-aware bridge symbol conformance gating."""
from __future__ import annotations

import importlib.util
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]


def load_module(name: str, rel_path: str):
    spec = importlib.util.spec_from_file_location(name, ROOT / rel_path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[name] = mod
    spec.loader.exec_module(mod)
    return mod


class TestBridgeConformanceVersionGate(unittest.TestCase):
    def setUp(self):
        modules = mock.patch.dict(sys.modules)
        modules.start()
        self.addCleanup(modules.stop)

    def test_read_reference_driver_version_parses_version_mk(self) -> None:
        uvm = load_module("check_uvm_symbol_conformance", "tools/check_uvm_symbol_conformance.py")
        ms = load_module("check_modeset_symbol_conformance", "tools/check_modeset_symbol_conformance.py")
        self.assertEqual(uvm.read_reference_driver_version(), "580.178.04")
        self.assertEqual(ms.read_reference_driver_version(), "580.178.04")

    def test_uvm_skips_exact_gate_on_stock_version_mismatch_but_enforces_internal_wiring(self) -> None:
        uvm = load_module("check_uvm_symbol_conformance", "tools/check_uvm_symbol_conformance.py")
        with tempfile.TemporaryDirectory() as tmpdir:
            tmp = Path(tmpdir)
            for name in ("rust.o", "nv_rs.ko", "nv_rs.symvers", "bridge.ko", "bridge.symvers",
                         "stock-uvm.ko", "stock-nv.ko"):
                (tmp / name).write_text("dummy\n")
            report_path = tmp / "report.json"

            ffi_syms = {f"nv_rs_uvm_iface_fn{i}" for i in range(76)}
            ffi_syms.update(uvm.REQUIRED_BRIDGE_HELPERS)
            symvers_map = {s: "0x11111111" for s in ffi_syms}

            def fake_run(*args: str) -> str:
                if args[1:] == ("-n", "nvidia-uvm"):
                    return str(tmp / "stock-uvm.ko")
                if args[1:] == ("-n", "nvidia"):
                    return str(tmp / "stock-nv.ko")
                if args[1] == "-F" and args[2] == "version":
                    return "580.196.07\n"
                raise AssertionError(f"unexpected run args: {args}")

            def fake_elf(path: Path):
                if path.name == "stock-uvm.ko":
                    return set(), {"nvUvmInterfaceFoo", "nv_vma_start_write"}
                if path.name == "stock-nv.ko":
                    return {"nvUvmInterfaceFoo", "nv_vma_start_write"}, set()
                if path.name == "bridge.ko":
                    return {"nvUvmInterfaceFoo"}, set(ffi_syms)
                if path.name == "rust.o":
                    return set(ffi_syms), set()
                raise AssertionError(f"unexpected elf path: {path}")

            def fake_modvers(path: Path):
                if path.name == "stock-uvm.ko":
                    return {"nvUvmInterfaceFoo": "0xdeadbeef", "nv_vma_start_write": "0x815d7af2"}
                if path.name == "bridge.ko":
                    return dict(symvers_map)
                raise AssertionError(f"unexpected modvers path: {path}")

            def fake_symvers(path: Path):
                if path.name == "bridge.symvers":
                    return {"nvUvmInterfaceFoo": "0x12345678"}
                if path.name == "nv_rs.symvers":
                    return dict(symvers_map)
                raise AssertionError(f"unexpected symvers path: {path}")

            with (
                mock.patch.object(uvm, "RUST_OBJ", tmp / "rust.o"),
                mock.patch.object(uvm, "NVIDIA_RS_KO", tmp / "nv_rs.ko"),
                mock.patch.object(uvm, "NVIDIA_RS_SYMVERS", tmp / "nv_rs.symvers"),
                mock.patch.object(uvm, "BRIDGE_KO", tmp / "bridge.ko"),
                mock.patch.object(uvm, "BRIDGE_SYMVERS", tmp / "bridge.symvers"),
                mock.patch.object(uvm, "REPORT_OUT", report_path),
                mock.patch.object(uvm, "find_tool", side_effect=lambda name: name),
                mock.patch.object(uvm, "run", side_effect=fake_run),
                mock.patch.object(uvm, "parse_elf_symbols", side_effect=fake_elf),
                mock.patch.object(uvm, "parse_modversions", side_effect=fake_modvers),
                mock.patch.object(uvm, "parse_symvers", side_effect=fake_symvers),
                mock.patch.object(sys, "argv", ["check_uvm_symbol_conformance.py"]),
                mock.patch.dict(os.environ, {}, clear=True),
            ):
                rc = uvm.main()
                self.assertEqual(rc, 0)
                report = json.loads(report_path.read_text())
                self.assertTrue(report["passed"])
                self.assertTrue(report["skipped_exact_gate"])
                self.assertEqual(report["reference_driver_version"], "580.178.04")
                self.assertEqual(report["stock_nvidia_version"], "580.196.07")
                self.assertFalse(report["checks"]["all_stock_uvm_modversions_crcs_match"])

                # Strict mode forces exact gate even on version mismatch.
                with mock.patch.dict(os.environ, {"NV_RS_STRICT_CONFORMANCE": "1"}):
                    self.assertEqual(uvm.main(), 1)

    def test_modeset_skips_exact_gate_on_stock_version_mismatch_but_enforces_internal_wiring(self) -> None:
        ms = load_module("check_modeset_symbol_conformance", "tools/check_modeset_symbol_conformance.py")
        with tempfile.TemporaryDirectory() as tmpdir:
            tmp = Path(tmpdir)
            for name in ("rust.o", "nv_rs.ko", "nv_rs.symvers", "bridge.ko", "bridge.symvers",
                         "stock-ms.ko", "stock-drm.ko", "stock-nv.ko"):
                (tmp / name).write_text("dummy\n")
            report_path = tmp / "report.json"

            ffi_syms = {f"nv_rs_modeset_fn{i}" for i in range(9)}
            symvers_map = {s: "0x22222222" for s in ffi_syms}

            def fake_run(*args: str) -> str:
                if args[1:] == ("-n", "nvidia-modeset"):
                    return str(tmp / "stock-ms.ko")
                if args[1:] == ("-n", "nvidia-drm"):
                    return str(tmp / "stock-drm.ko")
                if args[1:] == ("-n", "nvidia"):
                    return str(tmp / "stock-nv.ko")
                if args[1:3] == ("-F", "version") and args[3].endswith("bridge.ko"):
                    return "580.178.04\n"
                if args[1] == "-F" and args[2] == "version":
                    return "580.196.07\n"
                raise AssertionError(f"unexpected run args: {args}")

            def fake_elf(path: Path):
                if path.name == "stock-ms.ko":
                    return set(), {"nvidia_get_rm_ops", "nv_vma_start_write"}
                if path.name == "stock-drm.ko":
                    return set(), set()
                if path.name == "stock-nv.ko":
                    return {"nvidia_get_rm_ops", "nv_vma_start_write"}, set()
                if path.name == "bridge.ko":
                    return {"nvidia_get_rm_ops"}, set(ffi_syms)
                if path.name == "rust.o":
                    return set(ffi_syms), set()
                raise AssertionError(f"unexpected elf path: {path}")

            def fake_modvers(path: Path):
                if path.name == "stock-ms.ko":
                    return {"nvidia_get_rm_ops": "0xaaaaaaaa", "nv_vma_start_write": "0x815d7af2"}
                if path.name == "stock-drm.ko":
                    return {}
                if path.name == "bridge.ko":
                    return dict(symvers_map)
                raise AssertionError(f"unexpected modvers path: {path}")

            def fake_symvers(path: Path):
                if path.name == "bridge.symvers":
                    return {"nvidia_get_rm_ops": "0xaaaaaaaa"}
                if path.name == "nv_rs.symvers":
                    return dict(symvers_map)
                raise AssertionError(f"unexpected symvers path: {path}")

            with (
                mock.patch.object(ms, "RUST_OBJ", tmp / "rust.o"),
                mock.patch.object(ms, "NVIDIA_RS_KO", tmp / "nv_rs.ko"),
                mock.patch.object(ms, "NVIDIA_RS_SYMVERS", tmp / "nv_rs.symvers"),
                mock.patch.object(ms, "BRIDGE_KO", tmp / "bridge.ko"),
                mock.patch.object(ms, "BRIDGE_SYMVERS", tmp / "bridge.symvers"),
                mock.patch.object(ms, "UVM_BRIDGE_KO", tmp / "missing-uvm.ko"),
                mock.patch.object(ms, "UVM_BRIDGE_SYMVERS", tmp / "missing-uvm.symvers"),
                mock.patch.object(ms, "REPORT_OUT", report_path),
                mock.patch.object(ms, "find_tool", side_effect=lambda name: name),
                mock.patch.object(ms, "run", side_effect=fake_run),
                mock.patch.object(ms, "parse_elf_symbols", side_effect=fake_elf),
                mock.patch.object(ms, "parse_modversions", side_effect=fake_modvers),
                mock.patch.object(ms, "parse_symvers", side_effect=fake_symvers),
                mock.patch.object(sys, "argv", ["check_modeset_symbol_conformance.py"]),
                mock.patch.dict(os.environ, {}, clear=True),
            ):
                rc = ms.main()
                self.assertEqual(rc, 0)
                report = json.loads(report_path.read_text())
                self.assertTrue(report["passed"])
                self.assertTrue(report["skipped_exact_gate"])
                self.assertEqual(report["reference_driver_version"], "580.178.04")
                self.assertEqual(report["stock_nvidia_version"], "580.196.07")
                self.assertFalse(report["checks"]["all_stock_modeset_drm_nvidia_symbols_exported_by_bridge"])

                with mock.patch.dict(os.environ, {"NV_RS_STRICT_CONFORMANCE": "1"}):
                    self.assertEqual(ms.main(), 1)

    def test_modeset_release_selects_the_reference_for_the_exact_gate(self) -> None:
        """`--release` (NV_RS_MODESET_RELEASE) replaces version.mk's reference: a 615 bridge against the installed
        615 stock modules runs the exact gate, here without CONFIG_MODVERSIONS (no CRC records anywhere). With
        `--target-stock-abi 615.71.09` as well (`TARGET_STOCK_ABI`), the agreeing pair is accepted too."""
        ms = load_module("check_modeset_symbol_conformance", "tools/check_modeset_symbol_conformance.py")
        for extra in ([], ["--target-stock-abi", "615.71.09"], ["--target-stock-abi", "615"]):
            with self.subTest(extra=extra):
                self._run_615_modeset_check(ms, extra)

    def test_modeset_target_major_refuses_another_patch_release_of_stock(self) -> None:
        """A major-only target admits every 615.x stock tree, but the bridge is built and labelled for one release
        and stock nvidia-modeset.ko accepts only its own at load: a stock tree of another 615 release is refused
        (exit 2) before any symbol is compared. A full-release target already refused it (require_stock_release
        exits with its message)."""
        ms = load_module("check_modeset_symbol_conformance", "tools/check_modeset_symbol_conformance.py")
        self._run_615_modeset_check(ms, ["--target-stock-abi", "615"], stock_version="615.80.02", expect_rc=2)
        self._run_615_modeset_check(
            ms, ["--target-stock-abi", "615.71.09"], stock_version="615.80.02",
            expect_rc="ERROR: target stock ABI is 615.71.09 but the stock nvidia.ko is 615.80.02",
        )

    def test_modeset_release_must_be_the_bridges_own(self) -> None:
        """The release is read from the bridge (its MODULE_VERSION), not taken from `--release`: a 580-form bridge
        checked as 615.71.09 against 615 stock modules is refused (exit 2) before any symbol is compared, also
        without CONFIG_MODVERSIONS, where no CRC would tell the two forms apart. A bridge without a version is
        refused too."""
        ms = load_module("check_modeset_symbol_conformance", "tools/check_modeset_symbol_conformance.py")
        for extra in ([], ["--target-stock-abi", "615.71.09"]):
            with self.subTest(extra=extra):
                self._run_615_modeset_check(ms, extra, bridge_version="580.178.04", expect_rc=2)
        self._run_615_modeset_check(ms, [], bridge_version="", expect_rc=2)

    def test_modeset_target_refuses_a_stock_modeset_module_of_another_release(self) -> None:
        """The stock nvidia-modeset.ko is selected on its own, so a matching stock nvidia.ko does not vouch for it:
        under a target ABI, one of another release than the bridge is refused (exit 2) before any symbol is
        compared, as it would refuse the bridge in the RM ops handshake."""
        ms = load_module("check_modeset_symbol_conformance", "tools/check_modeset_symbol_conformance.py")
        for target in (["--target-stock-abi", "615"], ["--target-stock-abi", "615.71.09"]):
            with self.subTest(target=target):
                self._run_615_modeset_check(ms, target, modeset_version="580.178.04", expect_rc=2)
                self._run_615_modeset_check(ms, target, modeset_version="", expect_rc=2)

    def _run_615_modeset_check(self, ms, extra: list[str], stock_version: str = "615.71.09",
                               expect_rc: int | str = 0, bridge_version: str = "615.71.09",
                               modeset_version: str | None = None) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            tmp = Path(tmpdir)
            for name in ("rust.o", "nv_rs.ko", "nv_rs.symvers", "bridge.ko", "bridge.symvers",
                         "stock-ms.ko", "stock-drm.ko", "stock-nv.ko"):
                (tmp / name).write_text("dummy\n")
            report_path = tmp / "report.json"
            ffi_syms = {f"nv_rs_modeset_fn{i}" for i in range(ms.BRIDGE_RUST_FFI_COUNT)}

            def fake_run(*args: str) -> str:
                if args[1:] == ("-n", "nvidia-modeset"):
                    return str(tmp / "stock-ms.ko")
                if args[1:] == ("-n", "nvidia-drm"):
                    return str(tmp / "stock-drm.ko")
                if args[1:] == ("-n", "nvidia"):
                    return str(tmp / "stock-nv.ko")
                if args[1:3] == ("-F", "version") and args[3].endswith("bridge.ko"):
                    return bridge_version + "\n"
                if (args[1:3] == ("-F", "version") and args[3].endswith("stock-ms.ko")
                        and modeset_version is not None):
                    return modeset_version + "\n"
                if args[1] == "-F" and args[2] == "version":
                    return stock_version + "\n"
                raise AssertionError(f"unexpected run args: {args}")

            def fake_elf(path: Path):
                return {
                    "stock-ms.ko": (set(), {"nvidia_get_rm_ops"}),
                    "stock-drm.ko": (set(), set()),
                    "stock-nv.ko": ({"nvidia_get_rm_ops"}, set()),
                    "bridge.ko": ({"nvidia_get_rm_ops"}, set(ffi_syms)),
                    "rust.o": (set(ffi_syms), set()),
                }[path.name]

            def fake_symvers(path: Path):
                return {
                    "bridge.symvers": {"nvidia_get_rm_ops": "0x00000000"},
                    "nv_rs.symvers": {s: "0x00000000" for s in ffi_syms},
                }[path.name]

            with (
                mock.patch.object(ms, "RUST_OBJ", tmp / "rust.o"),
                mock.patch.object(ms, "NVIDIA_RS_KO", tmp / "nv_rs.ko"),
                mock.patch.object(ms, "NVIDIA_RS_SYMVERS", tmp / "nv_rs.symvers"),
                mock.patch.object(ms, "BRIDGE_KO", tmp / "bridge.ko"),
                mock.patch.object(ms, "BRIDGE_SYMVERS", tmp / "bridge.symvers"),
                mock.patch.object(ms, "UVM_BRIDGE_KO", tmp / "missing-uvm.ko"),
                mock.patch.object(ms, "UVM_BRIDGE_SYMVERS", tmp / "missing-uvm.symvers"),
                mock.patch.object(ms, "REPORT_OUT", report_path),
                mock.patch.object(ms, "find_tool", side_effect=lambda name: name),
                mock.patch.object(ms, "run", side_effect=fake_run),
                mock.patch.object(ms, "parse_elf_symbols", side_effect=fake_elf),
                mock.patch.object(ms, "parse_modversions", return_value=None),
                mock.patch.object(ms, "parse_symvers", side_effect=fake_symvers),
                mock.patch.object(sys, "argv", ["check_modeset_symbol_conformance.py", "--release", "615.71.09", *extra]),
                mock.patch.dict(os.environ, {}, clear=True),
            ):
                try:
                    rc = ms.main()
                except SystemExit as exc:
                    rc = exc.code
                self.assertEqual(rc, expect_rc)
                if expect_rc != 0:
                    self.assertFalse(report_path.exists())
                    return
                report = json.loads(report_path.read_text())
                self.assertTrue(report["passed"])
                self.assertFalse(report["skipped_exact_gate"])
                self.assertFalse(report["modversions_enabled"])
                self.assertEqual(report["reference_driver_version"], "615.71.09")
                self.assertEqual(report["required_from_nvidia"], ["nvidia_get_rm_ops"])


if __name__ == "__main__":
    unittest.main()
