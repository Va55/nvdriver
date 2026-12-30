"""Offline regression tests for PF ROM BIT and DCB oracle generators."""

from __future__ import annotations

import ast
import importlib.util
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCRIPTS = (
    "tools/generate_pf_rom_bit_oracle.py",
    "tools/generate_pf_rom_bit_version_oracle.py",
    "tools/generate_pf_rom_dcb_offset_oracle.py",
    "tools/generate_pf_rom_dcb_oracle.py",
    "tools/generate_pf_rom_dcb_selected_oracle.py",
)


def _load(name: str, rel: str):
    path = ROOT / rel
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class TestPfRomBitAndDcbOracles(unittest.TestCase):
    def test_all_five_import_cleanly_no_asserts_no_hardcoded_paths_and_support_help(self):
        for idx, rel in enumerate(SCRIPTS):
            path = ROOT / rel
            src = path.read_text()
            self.assertNotIn("/home/geodd", src, f"Hardcoded host path in {rel}")
            self.assertNotIn("elftools", src, f"pyelftools import left in {rel}")
            tree = ast.parse(src, filename=str(path))
            asserts = [node.lineno for node in ast.walk(tree) if isinstance(node, ast.Assert)]
            self.assertEqual(asserts, [], f"-O-elidable asserts found in {rel}: {asserts}")

            mod = _load(f"_pf_rom_bd_mod_{idx}", rel)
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
        helper = _load("_pf_rom_bd_helper_test", "tools/_pf_rom_bit_dcb_elf.py")
        with tempfile.TemporaryDirectory() as td:
            jp = Path(td) / "report.json"
            jp.write_text('{"ok": false, "cases": 5}\n')
            helper.write_or_check_json(jp, {"cases": 5, "ok": False}, True, "report")
            with self.assertRaises(SystemExit):
                helper.write_or_check_json(jp, {"cases": 5, "ok": 0}, True, "report")
            self.assertEqual(jp.read_text(), '{"ok": false, "cases": 5}\n')

            tp = Path(td) / "vectors.rs"
            tp.write_text("const V: u32 = 1;\n")
            with self.assertRaises(SystemExit):
                helper.write_or_check_text(tp, "const V: u32 = 2;\n", True, "vectors")
            self.assertEqual(tp.read_text(), "const V: u32 = 1;\n")
            missing = Path(td) / "missing.o_binary"
            self.assertEqual(helper.discover_rm_object(str(missing)), missing.resolve())

    def test_live_stdlib_elf_linking_all_five_against_580_rm_object(self):
        helper = _load("_pf_rom_bd_helper_live", "tools/_pf_rom_bit_dcb_elf.py")
        rm_obj = helper.discover_rm_object()
        if not rm_obj.is_file():
            self.skipTest("nv-kernel.o_binary not installed")

        parsed = helper.parse_elf64_rm_object(rm_obj)
        self.assertEqual(parsed["digest"], helper.DIGEST)
        for idx, rel in enumerate(SCRIPTS):
            mod = _load(f"_pf_rom_bd_live_{idx}", rel)
            text, rodata = helper.link_rom_functions(
                parsed,
                mod.NAMES,
                text_base=mod.TEXT,
                rodata_base=mod.RODATA,
                thunk_rax_addr=mod.STOP + 0x100,
            )
            self.assertGreater(len(text), 0)
            self.assertGreater(len(rodata), 0)

    def test_wrapper_sibling_loader_isolates_checkouts_and_root(self):
        repo_mod = _load("_pf_rom_bd_iso_repo", "tools/_pf_rom_bit_dcb_elf.py")
        with tempfile.TemporaryDirectory() as td:
            other_root = Path(td)
            other_tools = other_root / "tools"
            other_tools.mkdir()
            shutil.copy2(ROOT / "tools/_pf_rom_bit_dcb_elf.py", other_tools / "_pf_rom_bit_dcb_elf.py")
            (other_tools / "_pf_rom_oracle_core.py").write_text(
                'DIGEST = "checkout-b-sentinel"\n'
                "_canonical_json = None\n"
                "discover_rm_object = None\n"
                "link_rom_functions = None\n"
                "parse_elf64_rm_object = None\n"
                "require = None\n"
                "require_unicorn = None\n"
                "write_or_check_json = None\n"
                "write_or_check_text = None\n"
            )
            spec = importlib.util.spec_from_file_location(
                "_pf_rom_bd_iso_other", other_tools / "_pf_rom_bit_dcb_elf.py"
            )
            tmp_mod = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(tmp_mod)

            self.assertEqual(repo_mod.ROOT, ROOT)
            self.assertEqual(tmp_mod.ROOT, other_root.resolve())
            self.assertEqual(tmp_mod.DIGEST, "checkout-b-sentinel")
            self.assertNotEqual(repo_mod.DIGEST, tmp_mod.DIGEST)
            self.assertIsNot(repo_mod._CORE, tmp_mod._CORE)
            self.assertNotIn("_pf_rom_oracle_core", sys.modules)

    def test_link_rom_functions_relocation_policies_and_acpi_hook(self):
        bit_dcb = _load("_pf_rom_pol_bd", "tools/_pf_rom_bit_dcb_elf.py")
        xform = _load("_pf_rom_pol_xf", "tools/_pf_rom_xform_elf.py")
        source_acpi = _load("_pf_rom_pol_sa", "tools/_pf_rom_source_acpi_elf.py")
        tail_prom = _load("_pf_rom_pol_tp", "tools/_pf_rom_tail_prom_elf.py")

        section_indices = {".text": 1, ".rodata": 2, ".bss": 3, ".data": 4}

        def make_parsed(relocs: list[tuple[int, int, int, int]], symbols: list[dict]) -> dict:
            data = {".text": bytes(32), ".rodata": b"ro"}
            return {
                "symbols": symbols,
                "defined": {"fn": {"st_value": 0, "st_size": 32}},
                "section_bytes": data.__getitem__,
                "section_index": section_indices.__getitem__,
                "iter_relocations": lambda _name: relocs,
            }

        base_syms = [
            {"name": "ro_sym", "st_shndx": 2, "st_value": 4, "st_size": 0},
            {"name": "__x86_indirect_thunk_rax", "st_shndx": 0, "st_value": 0, "st_size": 0},
            {"name": "nv_acpi_rom_method", "st_shndx": 0, "st_value": 0, "st_size": 0},
        ]
        # Relocations 2 (PC32) and 11 (32S) succeed across all four wrappers.
        parsed_2_11 = make_parsed([(0, 0, 2, -4), (8, 0, 11, 2)], base_syms)
        for mod in (bit_dcb, xform, source_acpi, tail_prom):
            text, _ = mod.link_rom_functions(
                parsed_2_11,
                ["fn"],
                text_base=0x1000,
                rodata_base=0x2000,
                thunk_rax_addr=0x3000,
            )
            self.assertEqual(struct.unpack_from("<i", text, 0)[0], (0x2004 - 4) - 0x1000)
            self.assertEqual(struct.unpack_from("<i", text, 8)[0], 0x2004 + 2)

        # Relocation 4 (PLT32) is rejected on BIT/DCB & xform, allowed on source/ACPI & tail/PROM.
        parsed_4 = make_parsed([(4, 1, 4, -4)], base_syms)
        for mod in (bit_dcb, xform):
            with self.assertRaisesRegex(RuntimeError, "unexpected relocation type 4"):
                mod.link_rom_functions(
                    parsed_4,
                    ["fn"],
                    text_base=0x1000,
                    rodata_base=0x2000,
                    thunk_rax_addr=0x3000,
                )
        for mod in (source_acpi, tail_prom):
            text, _ = mod.link_rom_functions(
                parsed_4,
                ["fn"],
                text_base=0x1000,
                rodata_base=0x2000,
                thunk_rax_addr=0x3000,
            )
            self.assertEqual(struct.unpack_from("<i", text, 4)[0], (0x3000 - 4) - 0x1004)

        # ACPI hook substitution on source_acpi.
        parsed_acpi = make_parsed([(12, 2, 4, -4)], base_syms)
        text, _ = source_acpi.link_rom_functions(
            parsed_acpi,
            ["fn"],
            text_base=0x1000,
            rodata_base=0x2000,
            thunk_rax_addr=0x3000,
            acpi_method_addr=0x4000,
        )
        self.assertEqual(struct.unpack_from("<i", text, 12)[0], (0x4000 - 4) - 0x100C)


if __name__ == "__main__":
    unittest.main()
