import importlib.util
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPTS = [
    ("gpu_acr_original_unpack", "tools/gpu_acr_original_unpack.py"),
    ("gpu_sec2_original_unpack", "tools/gpu_sec2_original_unpack.py"),
    ("gpu_acr_falcon_recover", "tools/gpu_acr_falcon_recover.py"),
    ("gpu_acr_payload_recover", "tools/gpu_acr_payload_recover.py"),
    ("gpu_acr_sec2_recover", "tools/gpu_acr_sec2_recover.py"),
    ("gpu_lsf_selected_recover", "tools/gpu_lsf_selected_recover.py"),
]


def _load(name: str, rel: str):
    spec = importlib.util.spec_from_file_location(name, ROOT / rel)
    mod = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(mod)
    return mod


class TestAcrSec2LsfRecoverAndUnpack(unittest.TestCase):
    def test_all_six_import_cleanly_and_support_help(self):
        for name, rel in SCRIPTS:
            mod = _load(name, rel)
            self.assertTrue(callable(mod.main))
            proc = subprocess.run(
                [sys.executable, "-O", str(ROOT / rel), "--help"],
                capture_output=True,
                text=True,
                check=False,
                timeout=60,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("--rm-object", proc.stdout)
            self.assertIn("--check", proc.stdout)

    def test_write_or_check_json_enforces_check_without_clobbering_under_O(self):
        harness = _load("_acr_elf_harness_test", "tools/_acr_elf_harness.py")
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "report.json"
            with self.assertRaises(SystemExit):
                harness.write_or_check_json(p, {"a": 1}, True, "test report")
            p.write_text('{"a": 2}\n')
            with self.assertRaises(SystemExit):
                harness.write_or_check_json(p, {"a": 1}, True, "test report")
            # Ensure --check did not overwrite the stale file
            self.assertEqual(p.read_text(), '{"a": 2}\n')
            harness.write_or_check_json(p, {"a": 1}, False, "test report")
            harness.write_or_check_json(p, {"a": 1}, True, "test report")
            # Distinct JSON types (false vs 0) must not compare equal.
            p.write_text('{"physical_gpu_access": false, "b": 1}\n')
            harness.write_or_check_json(p, {"b": 1, "physical_gpu_access": False}, True, "test report")
            with self.assertRaises(SystemExit):
                harness.write_or_check_json(p, {"b": 1, "physical_gpu_access": 0}, True, "test report")

    def test_resolve_repo_path_handles_relative_and_absolute(self):
        harness = _load("_acr_elf_harness_paths", "tools/_acr_elf_harness.py")
        self.assertEqual(
            harness.resolve_repo_path("analysis/acr-580/foo.decoded"),
            ROOT / "analysis/acr-580/foo.decoded",
        )
        self.assertEqual(harness.resolve_repo_path("/tmp/foo.decoded"), Path("/tmp/foo.decoded"))

    def test_stdlib_relocator_works_live_against_580_rm_object(self):
        harness = _load("_acr_elf_harness_live", "tools/_acr_elf_harness.py")
        rm_obj = harness.discover_rm_object()
        if not rm_obj.is_file():
            self.skipTest("nv-kernel.o_binary not installed")
        loaded = harness.load_relocated_rm_object(rm_obj)
        self.assertEqual(loaded["digest"], harness.DIGEST)
        for sym in (
            "_nv017881rm",
            "_nv005876rm",
            "_nv005947rm",
            "_nv005809rm",
            "_nv006035rm",
            "_nv052308rm",
            "_nv006010rm",
            "_nv005875rm",
            "_nv005777rm",
            "_nv005879rm",
            "_nv005781rm",
            "_nv052687rm",
            "_nv052701rm",
            "_nv049765rm",
        ):
            self.assertIn(sym, loaded["defined"], f"Missing required symbol {sym}")


if __name__ == "__main__":
    unittest.main()
