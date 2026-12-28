import importlib.util
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]


def _load_module(relpath: str, name: str):
    spec = importlib.util.spec_from_file_location(name, ROOT / relpath)
    mod = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(mod)
    return mod


class TestRmapiEmulatorAndDisplayGspOracles(unittest.TestCase):
    def test_rmapi_initializer_failure_does_not_publish_partial_state(self):
        if not os.environ.get("NV_KERNEL_O_BINARY"):
            self.skipTest("NV_KERNEL_O_BINARY not configured")
        try:
            import unicorn  # noqa: F401
        except ImportError:
            self.skipTest("Unicorn unavailable")
        import check_rmapi_binary as production
        state = (production.E, production.HOOKS, production.SERVER, production.SYSTEM_SLOT)
        attempts = {"hook": 0}

        class FakeCpu:
            def hook_add(self, *_args, **_kwargs):
                attempts["hook"] += 1
                if attempts["hook"] == 1:
                    raise RuntimeError("synthetic hook failure")

        class FakeEmulator:
            by_name = {"_nv019537rm": 1, "_nv019538rm": 2,
                       "_nv029076rm": 3, "_nv029075rm": 4}
            cpu = FakeCpu()

            def install(self, name, _handler):
                return name

        try:
            production.E, production.HOOKS = None, {}
            production.SERVER = production.SYSTEM_SLOT = None
            with (mock.patch.object(production, "Emulator", FakeEmulator),
                  mock.patch.dict(os.environ, {"NV_KERNEL_O_BINARY": "/pinned"})):
                with self.assertRaisesRegex(RuntimeError, "synthetic hook failure"):
                    production.initialize_emulator()
                self.assertIsNone(production.E)
                self.assertEqual(production.HOOKS, {})
                self.assertIsNone(production.SERVER)
                self.assertIsNone(production.SYSTEM_SLOT)
                production.initialize_emulator()
                self.assertIsInstance(production.E, FakeEmulator)
                self.assertEqual(production.SERVER, 3)
                self.assertEqual(production.SYSTEM_SLOT, 4)
                production.initialize_emulator()
                self.assertEqual(attempts["hook"], 3)
        finally:
            production.E, production.HOOKS, production.SERVER, production.SYSTEM_SLOT = state

    def test_rmapi_check_reports_named_skips_without_object_or_unicorn(self):
        with tempfile.TemporaryDirectory() as home:
            environment = {"PATH": "/usr/bin:/bin", "HOME": home,
                           "PYTHONPATH": str(ROOT / "tools"),
                           "NV_KERNEL_O_BINARY": str(Path(home) / "missing.o"),
                           "NV_RS_KERNEL_SRC": str(Path(home) / "missing-src"),
                           "NV_RS_ANALYSIS_ROOT": str(Path(home) / "missing-analysis")}
            for flags in (["-S"], []):
                child_environment = dict(environment)
                if not flags:
                    child_environment["PYTHONPATH"] = os.pathsep.join(
                        [str(ROOT / "tools"), *sys.path])
                result = subprocess.run(
                    [sys.executable, *flags, str(ROOT / "tools/check_rmapi_binary.py"),
                     "--check"], cwd=ROOT, env=child_environment,
                    capture_output=True, text=True, check=False, timeout=30)
                self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
                self.assertIn("SKIP (RMAPI oracle not checked)", result.stdout)
                self.assertTrue(any(reason in result.stdout for reason in
                                    ("Unicorn (`unicorn`) is required",
                                     "explicit NV_KERNEL_O_BINARY object is missing")),
                                result.stdout)
                self.assertNotIn("Traceback", result.stderr)

    def test_rmapi_missing_object_diagnostic_with_prerequisites_present(self):
        try:
            import unicorn  # noqa: F401
        except ImportError:
            self.skipTest("Unicorn unavailable")
        with tempfile.TemporaryDirectory() as home:
            environment = {"PATH": "/usr/bin:/bin", "HOME": home,
                           "PYTHONPATH": os.pathsep.join(
                               [str(ROOT / "tools"), *sys.path]),
                           "NV_KERNEL_O_BINARY": str(Path(home) / "missing.o"),
                           "NV_RS_KERNEL_SRC": str(Path(home) / "missing-src"),
                           "NV_RS_ANALYSIS_ROOT": str(Path(home) / "missing-analysis")}
            result = subprocess.run(
                [sys.executable, str(ROOT / "tools/check_rmapi_binary.py"), "--check"],
                cwd=ROOT, env=environment, capture_output=True, text=True, check=False, timeout=30)
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertIn("explicit NV_KERNEL_O_BINARY object is missing", result.stdout)
        self.assertNotIn("Unicorn (`unicorn`) is required", result.stdout)
        self.assertNotIn("Traceback", result.stderr)

    def test_matches_digest_rejects_large_unverified_object_with_bounded_memory(self):
        import tracemalloc
        if str(ROOT / "tools") not in sys.path:
            sys.path.insert(0, str(ROOT / "tools"))
        emu_mod = _load_module("tools/rmapi_binary_emulator.py", "rmapi_bounded_digest")
        with tempfile.TemporaryDirectory() as directory:
            candidate = Path(directory) / "oversized.o"
            with candidate.open("wb") as stream:
                stream.truncate(64 * 1024 * 1024)
            tracemalloc.start()
            try:
                self.assertFalse(emu_mod._matches_digest(candidate))
                _current, peak = tracemalloc.get_traced_memory()
            finally:
                tracemalloc.stop()
        self.assertLess(peak, 8 * 1024 * 1024, "unverified path was read into memory")

    def test_original_prefers_later_digest_matching_candidate(self):
        emu_mod = _load_module("tools/rmapi_binary_emulator.py", "rmapi_candidate_priority")
        valid = Path(os.environ.get("NV_KERNEL_O_BINARY", ""))
        if not valid.is_file() or not emu_mod._matches_digest(valid):
            self.skipTest("pinned nv-kernel.o_binary unavailable")
        try:
            import unicorn  # noqa: F401
        except ImportError:
            self.skipTest("Unicorn unavailable")
        with tempfile.TemporaryDirectory() as temp:
            wrong = Path(temp) / "wrong.o"
            wrong.write_bytes(b"wrong")
            old_original, old_bytes, old_digest = (emu_mod.ORIGINAL, emu_mod.ORIGINAL_BYTES,
                                                    emu_mod.ORIGINAL_SHA256)
            try:
                with mock.patch.object(emu_mod, "stock_object_candidates",
                                       return_value=[wrong, valid]), \
                     mock.patch.dict(os.environ, {}, clear=True):
                    if "ORIGINAL" in vars(emu_mod):
                        delattr(emu_mod, "ORIGINAL")
                    emu_mod.ORIGINAL_BYTES = b""
                    self.assertEqual(emu_mod.ORIGINAL, valid)
                    self.assertEqual(emu_mod.ORIGINAL_BYTES, b"")
                    selected_by_emulator = emu_mod._resolve_original()
                    emulator = emu_mod.Emulator()
                    self.assertEqual(emu_mod.ORIGINAL, valid)
                    self.assertEqual(selected_by_emulator, emu_mod.ORIGINAL)
                    self.assertEqual(emu_mod.ORIGINAL_BYTES, valid.read_bytes())
                    self.assertIn("_nv000800rm", emulator.by_name)
            finally:
                emu_mod.ORIGINAL, emu_mod.ORIGINAL_BYTES, emu_mod.ORIGINAL_SHA256 = (
                    old_original, old_bytes, old_digest)

    def test_automatic_fifo_candidate_does_not_block_before_valid_object(self):
        try:
            import unicorn  # noqa: F401
        except ImportError:
            self.skipTest("Unicorn unavailable")
        valid = Path(os.environ.get("NV_KERNEL_O_BINARY", ""))
        if not valid.is_file():
            self.skipTest("pinned nv-kernel.o_binary unavailable")
        with tempfile.TemporaryDirectory() as temp:
            fifo = Path(temp) / "candidate.pipe"
            os.mkfifo(fifo)
            code = ("from pathlib import Path; from unittest.mock import patch; "
                    "import rmapi_binary_emulator as e; "
                    f"fifo=Path({str(fifo)!r}); valid=Path({str(valid)!r}); "
                    "e.ORIGINAL_BYTES=b''; "
                    "patcher=patch.object(e, 'stock_object_candidates', "
                    "return_value=[fifo, valid]); patcher.start(); "
                    "resolved=e._resolve_original(); "
                    "exec(\"if resolved != valid: raise RuntimeError('wrong resolved path')\"); "
                    "exec(\"if e.ORIGINAL_BYTES != valid.read_bytes(): "
                    "raise RuntimeError('wrong verified snapshot')\"); "
                    "print('verified snapshot bytes:', len(e.ORIGINAL_BYTES))")
            result = subprocess.run(
                [sys.executable, "-O", "-c", code], cwd=ROOT,
                env=dict(os.environ, PYTHONPATH=str(ROOT / "tools") + os.pathsep +
                         os.environ.get("PYTHONPATH", ""), NV_KERNEL_O_BINARY="",
                         NV_RS_RM_OBJECT=""), capture_output=True, text=True, check=False, timeout=5)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertEqual(result.stdout.strip(),
                             f"verified snapshot bytes: {valid.stat().st_size}")

    def test_rmapi_consumers_import_with_full_prerequisites(self):
        if not os.environ.get("NV_KERNEL_O_BINARY"):
            self.skipTest("NV_KERNEL_O_BINARY not configured")
        try:
            import unicorn  # noqa: F401
        except ImportError:
            self.skipTest("Unicorn unavailable")
        for module in ("check_rmapi_memory_binary", "check_uvm_gpu_ops_binary",
                       "check_uvm_gpu_ops2_binary", "check_rmapi_channel_binary"):
            result = subprocess.run(
                [sys.executable, "-c", f"import {module}"], cwd=ROOT,
                env=dict(os.environ, PYTHONPATH=str(ROOT / "tools") + os.pathsep +
                         os.environ.get("PYTHONPATH", "")), capture_output=True, text=True, check=False, timeout=60)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_explicit_wrong_object_reaches_sibling_importer(self):
        try:
            import unicorn  # noqa: F401
        except ImportError:
            self.skipTest("Unicorn unavailable")
        with tempfile.TemporaryDirectory() as temp:
            wrong = Path(temp) / "wrong.o"
            wrong.write_bytes(b"wrong explicit object")
            environment = dict(os.environ)
            environment["NV_KERNEL_O_BINARY"] = str(wrong)
            environment["PYTHONPATH"] = str(ROOT / "tools") + os.pathsep + environment.get("PYTHONPATH", "")
            environment.pop("NV_RS_RM_OBJECT", None)
            result = subprocess.run(
                [sys.executable, "-c", "import check_rmapi_memory_binary"], cwd=ROOT,
                env=environment, capture_output=True, text=True, check=False, timeout=30)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("SHA-256 mismatch for explicit NV_KERNEL_O_BINARY",
                          result.stderr)

    def test_rmapi_emulator_imports_and_reads_580_elf64_without_pyelftools(self):
        emu_mod = _load_module("tools/rmapi_binary_emulator.py", "rmapi_binary_emulator_test")
        with self.assertRaises(ValueError):
            emu_mod.read_elf64_sections(b"not-an-elf")
        if not emu_mod.ORIGINAL.is_file():
            self.skipTest("nv-kernel.o_binary not installed")
        self.assertTrue(emu_mod._matches_digest(emu_mod.ORIGINAL))
        index, sections = emu_mod.read_elf64_sections(emu_mod.ORIGINAL.read_bytes())
        for sec in (".text", ".data", ".rodata", ".bss", ".symtab", ".strtab", ".rela.text", ".rela.data", ".rela.rodata"):
            self.assertIn(sec, index)
            self.assertIn(sec, sections)
        self.assertGreater(len(sections[".rodata"][2]), 0x4DA1200)

    def test_display_rodata_oracles_pass_live_without_pyelftools(self):
        emu_mod = _load_module("tools/rmapi_binary_emulator.py", "rmapi_emu_disp")
        if not emu_mod.ORIGINAL.is_file():
            self.skipTest("nv-kernel.o_binary not installed")
        adv = _load_module("tools/oracle_display_advanced_e2e.py", "oracle_adv_test")
        modeset = _load_module("tools/oracle_display_modeset.py", "oracle_modeset_test")
        res1 = adv.check_advanced_nv0073_nv30f1_rodata()
        self.assertTrue(res1["passed"], f"advanced rodata diffs: {res1['diffs']}")
        self.assertEqual(res1["cases"], 13)
        res2 = modeset.check_rodata_class_db_and_nv0073_table()
        self.assertTrue(res2["passed"], f"modeset rodata diffs: {res2['diffs']}")

    def test_display_metadata_reads_verified_snapshot_not_replaced_path(self):
        emu_mod = _load_module("tools/rmapi_binary_emulator.py", "rmapi_snapshot_metadata")
        valid = Path(os.environ.get("NV_KERNEL_O_BINARY", ""))
        if not valid.is_file():
            self.skipTest("pinned nv-kernel.o_binary unavailable")
        wrong = b"replaced object"
        old = (emu_mod.ORIGINAL, emu_mod.ORIGINAL_BYTES, emu_mod.ORIGINAL_SHA256)
        try:
            with tempfile.TemporaryDirectory() as directory:
                replacement = Path(directory) / "replacement.o"
                replacement.write_bytes(wrong)
                emu_mod.ORIGINAL = replacement
                emu_mod.ORIGINAL_BYTES = valid.read_bytes()
                expected = emu_mod.read_elf64_section(valid, ".rodata")
                self.assertEqual(emu_mod.read_original_section(".rodata"), expected)
        finally:
            emu_mod.ORIGINAL, emu_mod.ORIGINAL_BYTES, emu_mod.ORIGINAL_SHA256 = old

    def _assert_usr_src_fallback(self, modeset):
        sentinel = Path("/nonexistent/nv-kernel.o_binary")
        expected = Path("/usr/src/nvidia-580.178.04")
        target_header = expected / "nvidia-drm/nvidia-drm-ioctl.h"
        original_is_file = Path.is_file
        def sentinel_fallback_is_file(path):
            if path == target_header:
                return True
            return original_is_file(path)
        environment = {key: value for key, value in os.environ.items()
                       if key != "STOCK_NVIDIA_SRC"}
        with mock.patch.dict(os.environ, environment, clear=True), \
             mock.patch.object(modeset.rbe, "ORIGINAL", sentinel, create=True), \
             mock.patch.object(Path, "is_file", sentinel_fallback_is_file):
            self.assertEqual(modeset.stock_drm_include_root(), expected)

    def test_modeset_include_root_uses_usr_src_when_original_is_sentinel(self):
        self._assert_usr_src_fallback(
            _load_module("tools/oracle_display_modeset.py", "oracle_modeset_sentinel"))

    def test_modeset_include_root_fallback_ignores_stock_src_override(self):
        modeset = _load_module("tools/oracle_display_modeset.py", "oracle_modeset_override")
        with mock.patch.dict(os.environ, {"STOCK_NVIDIA_SRC": "/nonexistent/stock/tree"}):
            self._assert_usr_src_fallback(modeset)

    def test_gsp_oracle_imports_cleanly_under_O(self):
        gsp = _load_module("tools/oracle_gsp_rm.py", "oracle_gsp_test")
        self.assertTrue(callable(gsp.run_checks))
        # Ensure no raw assert statements remain in the module source
        src = (ROOT / "tools/oracle_gsp_rm.py").read_text()
        self.assertNotIn("\n    assert ", src)
        self.assertNotIn("\n        assert ", src)

    def test_display_e2e_cargo_resolution(self):
        adv = _load_module("tools/oracle_display_advanced_e2e.py", "oracle_adv_cargo")
        with mock.patch.dict(os.environ, {"CARGO": "/custom/bin/cargo"}, clear=True):
            self.assertEqual(adv._resolve_cargo(), "/custom/bin/cargo")


if __name__ == "__main__":
    unittest.main()
