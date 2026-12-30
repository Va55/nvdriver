"""Offline regression tests for PF constructor, engine HAL bindings, and channel binary oracles."""

from __future__ import annotations

import ast
import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCRIPTS = (
    "tools/gpu_generate_pf_constructor_metadata.py",
    "tools/gpu_engine_hal_bindings.py",
    "tools/check_channel_binary_oracle.py",
)


def _load(name: str, rel: str):
    path = ROOT / rel
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class TestPfConstructorHalBindingsAndChannelOracles(unittest.TestCase):
    def test_all_three_import_cleanly_no_asserts_no_hardcoded_paths_and_support_help(self):
        for idx, rel in enumerate(SCRIPTS):
            path = ROOT / rel
            src = path.read_text()
            self.assertNotIn("/home/geodd", src, f"Hardcoded host path in {rel}")
            self.assertNotIn("elftools", src, f"pyelftools import left in {rel}")
            tree = ast.parse(src, filename=str(path))
            asserts = [node.lineno for node in ast.walk(tree) if isinstance(node, ast.Assert)]
            self.assertEqual(asserts, [], f"-O-elidable asserts found in {rel}: {asserts}")

            mod = _load(f"_pf_hal_mod_{idx}", rel)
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
        helper = _load("_pf_hal_helper_test", "tools/_pf_hal_channel_elf.py")
        with tempfile.TemporaryDirectory() as td:
            jp = Path(td) / "report.json"
            jp.write_text('{"physical_gpu_access": false, "count": 2}\n')
            helper.write_or_check_json(
                jp, {"count": 2, "physical_gpu_access": False}, True, "report"
            )
            with self.assertRaises(SystemExit):
                helper.write_or_check_json(
                    jp, {"count": 2, "physical_gpu_access": 0}, True, "report"
                )
            self.assertEqual(jp.read_text(), '{"physical_gpu_access": false, "count": 2}\n')

            tp = Path(td) / "vec.rs"
            tp.write_text("const X: u32 = 1;\n")
            with self.assertRaises(SystemExit):
                helper.write_or_check_text(tp, "const X: u32 = 2;\n", True, "vec")
            self.assertEqual(tp.read_text(), "const X: u32 = 1;\n")
            helper.write_or_check_text(tp, "const X: u32 = 1;\n", True, "vec")

    def test_live_elf_relocation_creator_and_wrapper_parity_against_580_rm_object(self):
        helper = _load("_pf_hal_helper_live", "tools/_pf_hal_channel_elf.py")
        hal_mod = _load("_gpu_engine_hal_bindings_live", "tools/gpu_engine_hal_bindings.py")
        rm_obj = helper.discover_rm_object()
        if not rm_obj.is_file():
            self.skipTest("nv-kernel.o_binary not installed")

        parsed = helper.parse_elf64_rm_object(rm_obj)
        self.assertEqual(parsed["digest"], helper.DIGEST)
        for sym in (
            "_nv005722rm",
            "_nv005825rm",
            "_nv003368rm",
            "_nv006506rm",
            "_nv006656rm",
            "_nv054818rm",
            "_nv030179rm",
            "_nv053897rm",
            "_nv006032rm",
            "_nv052252rm",
            "_nv027717rm",
            "_nv028059rm",
            "_nv028037rm",
            "_nv018613rm",
            "_nv040880rm",
            "_nv040884rm",
        ):
            self.assertIn(sym, parsed["defined"], f"Missing required symbol {sym}")

        rodata_refs, call_edges = helper.index_text_relocations(parsed)
        worklist = json.loads((ROOT / "reports/gpu-stage-engine-worklist.json").read_text())
        by_ord = {e["engine_ordinal0"]: e for e in worklist["engines"]}
        existing = json.loads((ROOT / "reports/gv100-engine-hal-bindings.json").read_text())
        pristine = parsed["section_bytes"](".text")

        total_resolved = 0
        for entry in existing["classes"]:
            root = int(entry["class_vtable_rodata_offset"], 16)
            creators = sorted(rodata_refs.get(root, set()))
            self.assertEqual(creators, entry["object_creators"], entry["class_label"])
            top = hal_mod.find_creation_routine(creators[0], call_edges)
            self.assertEqual(top, entry["creation_routine"], entry["class_label"])
            eng = by_ord[entry["engine_ordinals0"][0]]
            via_hal, resolved = hal_mod.resolve_stage_bodies_via_hal(
                eng, entry["hal_slots"], parsed["defined"], pristine
            )
            self.assertEqual(via_hal, entry["stage_bodies_via_hal"], entry["class_label"])
            total_resolved += resolved
        self.assertEqual(total_resolved, existing["stage_wrappers_resolved_through_hal"])


if __name__ == "__main__":
    unittest.main()
