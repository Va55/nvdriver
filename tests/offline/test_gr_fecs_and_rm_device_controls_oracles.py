"""Offline regression tests for GR, FECS mailbox, and RM device-control oracle generators."""

from __future__ import annotations

import ast
import hashlib
import importlib.util
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCRIPTS = (
    "tools/generate_fecs_mailbox_oracle.py",
    "tools/generate_gr_load_oracle.py",
    "tools/generate_gr_netlist_oracle.py",
    "tools/generate_rm_device_controls_oracle.py",
    "tools/generate_tpc_partition_oracle.py",
)


def _load(name: str, rel: str):
    path = ROOT / rel
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class TestGrFecsAndRmDeviceControlsOracles(unittest.TestCase):
    def test_all_import_cleanly_no_asserts_no_hardcoded_paths_and_support_help(self):
        for idx, rel in enumerate(SCRIPTS):
            path = ROOT / rel
            src = path.read_text()
            self.assertNotIn("/home/geodd", src, f"Hardcoded host path in {rel}")
            self.assertNotIn("elftools", src, f"pyelftools import left in {rel}")
            tree = ast.parse(src, filename=str(path))
            asserts = [node.lineno for node in ast.walk(tree) if isinstance(node, ast.Assert)]
            self.assertEqual(asserts, [], f"-O-elidable asserts found in {rel}: {asserts}")

            mod = _load(f"_gr_rm_mod_{idx}", rel)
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

    def test_check_helpers_preserve_json_types_handle_int_keys_and_never_overwrite_under_O(self):
        helper = _load("_gr_rm_helper_test", "tools/_gr_rm_oracle_elf.py")
        with tempfile.TemporaryDirectory() as td:
            jp = Path(td) / "report.json"
            jp.write_text('{"events": {"2": "b", "10": "c"}, "ok": false}\n')
            helper.write_or_check_json(
                jp, {"ok": False, "events": {10: "c", 2: "b"}}, True, "report"
            )
            with self.assertRaises(SystemExit):
                helper.write_or_check_json(
                    jp, {"ok": 0, "events": {10: "c", 2: "b"}}, True, "report"
                )
            self.assertEqual(jp.read_text(), '{"events": {"2": "b", "10": "c"}, "ok": false}\n')

            tp = Path(td) / "vectors.rs"
            tp.write_text("const A: u32 = 1;\n")
            with self.assertRaises(SystemExit):
                helper.write_or_check_text(tp, "const A: u32 = 2;\n", True, "vectors")
            self.assertEqual(tp.read_text(), "const A: u32 = 1;\n")

    def test_live_stdlib_elf_and_netlist_digest_against_580_rm_object(self):
        helper = _load("_gr_rm_helper_live", "tools/_gr_rm_oracle_elf.py")
        netlist_mod = _load("_gr_netlist_live", "tools/generate_gr_netlist_oracle.py")
        rm_obj = helper.discover_rm_object()
        if not rm_obj.is_file():
            self.skipTest("nv-kernel.o_binary not installed")

        parsed = helper.parse_elf64_rm_object(rm_obj)
        self.assertEqual(parsed["digest"], helper.DIGEST)
        for sym in (
            "_nv031747rm",
            "_nv055403rm",
            "_nv033685rm",
            "_nv033664rm",
            "_nv032983rm",
            "_nv022229rm",
            "_nv013913rm",
            "_nv039407rm",
            "_nv022202rm",
            "_nv030463rm",
            "_nv046884rm",
        ):
            self.assertIn(sym, parsed["defined"], f"Missing required symbol {sym}")

        # Verify _nv032983rm has zero relocations and the checked-in netlist digest matches.
        s = parsed["defined"]["_nv032983rm"]
        start, end = s["st_value"], s["st_value"] + s["st_size"]
        self.assertFalse(
            any(start <= off < end for off, _, _, _ in parsed["iter_relocations"](".rela.text"))
        )
        netlist = ROOT / "analysis/gr-580/gv100-netlist.bin"
        self.assertEqual(hashlib.sha256(netlist.read_bytes()).hexdigest(), netlist_mod.NETLIST_SHA256)


if __name__ == "__main__":
    unittest.main()
