import importlib.util
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPTS = [
    ("gpu_acr_parent_package_oracle", "tools/gpu_acr_parent_package_oracle.py"),
    ("gpu_acr_region_oracle", "tools/gpu_acr_region_oracle.py"),
    ("gpu_acr_signature_oracle", "tools/gpu_acr_signature_oracle.py"),
    ("gpu_falcon_boot_parent_oracle", "tools/gpu_falcon_boot_parent_oracle.py"),
    ("gpu_falcon_imem_oracle", "tools/gpu_falcon_imem_oracle.py"),
    ("gpu_wpr_cpu_shadow_oracle", "tools/gpu_wpr_cpu_shadow_oracle.py"),
]


def _load(name: str, rel: str):
    spec = importlib.util.spec_from_file_location(name, ROOT / rel)
    mod = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(mod)
    return mod


class TestAcrFalconAndWprShadowOracles(unittest.TestCase):
    def test_all_six_import_cleanly_no_asserts_and_support_help(self):
        for name, rel in SCRIPTS:
            mod = _load(name, rel)
            self.assertTrue(callable(mod.main))
            src = (ROOT / rel).read_text()
            for line in src.splitlines():
                self.assertFalse(
                    line.lstrip().startswith("assert "),
                    f"{rel} still contains assert: {line}",
                )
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

    def test_check_helpers_refuse_mismatch_without_overwriting_under_O(self):
        helper = _load("_falcon_acr_oracle_elf_test", "tools/_falcon_acr_oracle_elf.py")
        with tempfile.TemporaryDirectory() as td:
            jp = Path(td) / "out.json"
            jp.write_text('{"x": 1}\n')
            with self.assertRaises(SystemExit):
                helper.write_or_check_json(jp, {"x": 2}, True, "json")
            self.assertEqual(jp.read_text(), '{"x": 1}\n')
            helper.write_or_check_json(jp, {"x": 1}, True, "json")
            jp.write_text('{"ok": false, "x": 1}\n')
            helper.write_or_check_json(jp, {"x": 1, "ok": False}, True, "json")
            with self.assertRaises(SystemExit):
                helper.write_or_check_json(jp, {"x": 1, "ok": 0}, True, "json")

            bp = Path(td) / "vec.bin"
            bp.write_bytes(b"\x01\x02")
            with self.assertRaises(SystemExit):
                helper.write_or_check_bytes(bp, b"\x03\x04", True, "bin")
            self.assertEqual(bp.read_bytes(), b"\x01\x02")
            helper.write_or_check_bytes(bp, b"\x01\x02", True, "bin")

    def test_stdlib_relocator_works_live_against_580_rm_object(self):
        helper = _load("_falcon_acr_oracle_elf_live", "tools/_falcon_acr_oracle_elf.py")
        rm_obj = helper.discover_rm_object()
        if not rm_obj.is_file():
            self.skipTest("nv-kernel.o_binary not installed")
        loaded = helper.load_relocated_rm_object(rm_obj)
        self.assertEqual(loaded["digest"], helper.DIGEST)
        for sym in (
            "_nv016741rm",
            "_nv016953rm",
            "_nv016965rm",
            "_nv052308rm",
            "_nv028470rm",
            "_nv028523rm",
            "_nv016753rm",
            "_nv016932rm",
            "_nv005876rm",
            "_nv005947rm",
            "_nv005809rm",
        ):
            self.assertIn(sym, loaded["defined"], f"Missing required symbol {sym}")


if __name__ == "__main__":
    unittest.main()
