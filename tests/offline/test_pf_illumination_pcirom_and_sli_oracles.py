"""Offline regression tests for PF illumination, PCI-ROM, and SLI oracle generators."""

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
    "tools/generate_pf_illumination_oracle.py",
    "tools/generate_pf_pcirom_oracle.py",
    "tools/generate_pf_sli_oracle.py",
)


def _load(name: str, rel: str):
    path = ROOT / rel
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class TestPfIlluminationPciromAndSliOracles(unittest.TestCase):
    def test_all_three_import_cleanly_no_asserts_no_hardcoded_paths_and_support_help(self):
        for idx, rel in enumerate(SCRIPTS):
            path = ROOT / rel
            src = path.read_text()
            self.assertNotIn("/home/geodd", src, f"Hardcoded host path in {rel}")
            self.assertNotIn("elftools", src, f"pyelftools import left in {rel}")
            tree = ast.parse(src, filename=str(path))
            asserts = [node.lineno for node in ast.walk(tree) if isinstance(node, ast.Assert)]
            self.assertEqual(asserts, [], f"-O-elidable asserts found in {rel}: {asserts}")

            mod = _load(f"_pf_board_mod_{idx}", rel)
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

    def test_check_helpers_preserve_json_types_and_never_overwrite_under_O(self):
        helper = _load("_pf_board_helper_test", "tools/_pf_board_oracle_elf.py")
        with tempfile.TemporaryDirectory() as td:
            jp = Path(td) / "report.json"
            jp.write_text('{"ok": false, "cases": 3}\n')
            helper.write_or_check_json(jp, {"cases": 3, "ok": False}, True, "report")
            with self.assertRaises(SystemExit):
                helper.write_or_check_json(jp, {"cases": 3, "ok": 0}, True, "report")
            self.assertEqual(jp.read_text(), '{"ok": false, "cases": 3}\n')

            tp = Path(td) / "vectors.rs"
            tp.write_text("const V: u32 = 1;\n")
            with self.assertRaises(SystemExit):
                helper.write_or_check_text(tp, "const V: u32 = 2;\n", True, "vectors")
            self.assertEqual(tp.read_text(), "const V: u32 = 1;\n")

    def test_live_stdlib_elf_linking_against_580_rm_object(self):
        helper = _load("_pf_board_helper_live", "tools/_pf_board_oracle_elf.py")
        illum = _load("_pf_illum_live", "tools/generate_pf_illumination_oracle.py")
        pcirom = _load("_pf_pcirom_live", "tools/generate_pf_pcirom_oracle.py")
        sli = _load("_pf_sli_live", "tools/generate_pf_sli_oracle.py")

        rm_obj = helper.discover_rm_object()
        if not rm_obj.is_file():
            self.skipTest("nv-kernel.o_binary not installed")

        parsed = helper.parse_elf64_rm_object(rm_obj)
        self.assertEqual(parsed["digest"], helper.DIGEST)
        self.assertGreater(len(illum.link_text(parsed)), 0)
        text, rodata, getter_return_pc = pcirom.link_text(parsed)
        self.assertGreater(len(text), 0)
        self.assertGreater(len(rodata), 0)
        self.assertGreater(getter_return_pc, pcirom.TEXT)
        self.assertGreater(len(sli.link_text(parsed)), 0)


if __name__ == "__main__":
    unittest.main()
