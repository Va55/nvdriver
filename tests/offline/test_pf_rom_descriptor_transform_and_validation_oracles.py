"""Offline regression tests for PF ROM descriptor, normalize, patch, security-size, transform, and validation oracles."""

from __future__ import annotations

import ast
import importlib.util
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCRIPTS = (
    "tools/generate_pf_rom_descriptor_oracle.py",
    "tools/generate_pf_rom_normalize_oracle.py",
    "tools/generate_pf_rom_patch_oracle.py",
    "tools/generate_pf_rom_security_size_oracle.py",
    "tools/generate_pf_rom_transform_oracle.py",
    "tools/generate_pf_rom_validation_oracle.py",
)


def _load(name: str, rel: str):
    path = ROOT / rel
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class TestPfRomDescriptorTransformAndValidationOracles(unittest.TestCase):
    def test_all_six_import_cleanly_no_asserts_no_hardcoded_paths_and_support_help(self):
        for idx, rel in enumerate(SCRIPTS):
            path = ROOT / rel
            src = path.read_text()
            self.assertNotIn("/home/geodd", src, f"Hardcoded host path in {rel}")
            self.assertNotIn("elftools", src, f"pyelftools import left in {rel}")
            tree = ast.parse(src, filename=str(path))
            asserts = [node.lineno for node in ast.walk(tree) if isinstance(node, ast.Assert)]
            self.assertEqual(asserts, [], f"-O-elidable asserts found in {rel}: {asserts}")

            mod = _load(f"_pf_rom_xf_mod_{idx}", rel)
            self.assertTrue(callable(getattr(mod, "main", None)), f"Missing main() in {rel}")

            proc = subprocess.run(
                [sys.executable, "-O", str(path), "--help"],
                capture_output=True,
                text=True,
                check=False,
                timeout=60,
            )
            self.assertEqual(proc.returncode, 0, f"--help failed for {rel}: {proc.stderr}")
            self.assertIn("--check", proc.stdout)
            self.assertIn("--rm-object", proc.stdout)

    def test_check_helpers_and_explicit_rm_object_under_O(self):
        helper = _load("_pf_rom_xf_helper_test", "tools/_pf_rom_xform_elf.py")
        with tempfile.TemporaryDirectory() as td:
            jp = Path(td) / "report.json"
            jp.write_text('{"ok": false, "cases": 6}\n')
            helper.write_or_check_json(jp, {"cases": 6, "ok": False}, True, "report")
            with self.assertRaises(SystemExit):
                helper.write_or_check_json(jp, {"cases": 6, "ok": 0}, True, "report")
            self.assertEqual(jp.read_text(), '{"ok": false, "cases": 6}\n')

            tp = Path(td) / "vectors.rs"
            tp.write_text("const V: u32 = 1;\n")
            with self.assertRaises(SystemExit):
                helper.write_or_check_text(tp, "const V: u32 = 2;\n", True, "vectors")
            self.assertEqual(tp.read_text(), "const V: u32 = 1;\n")

            missing = Path(td) / "missing.o_binary"
            self.assertEqual(helper.discover_rm_object(str(missing)), missing.resolve())

    def test_live_stdlib_elf_linking_all_six_against_580_rm_object(self):
        helper = _load("_pf_rom_xf_helper_live", "tools/_pf_rom_xform_elf.py")
        rm_obj = helper.discover_rm_object()
        if not rm_obj.is_file():
            self.skipTest("nv-kernel.o_binary not installed")

        parsed = helper.parse_elf64_rm_object(rm_obj)
        self.assertEqual(parsed["digest"], helper.DIGEST)
        for idx, rel in enumerate(SCRIPTS):
            mod = _load(f"_pf_rom_xf_live_{idx}", rel)
            text, rodata = helper.link_rom_functions(
                parsed,
                mod.NAMES,
                text_base=mod.TEXT,
                rodata_base=mod.RODATA,
                thunk_rax_addr=mod.STOP + 0x100,
            )
            self.assertGreater(len(text), 0)
            self.assertGreater(len(rodata), 0)


if __name__ == "__main__":
    unittest.main()
