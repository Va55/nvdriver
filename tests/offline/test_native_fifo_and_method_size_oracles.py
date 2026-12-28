"""Offline regression tests for native FIFO and CE method-size oracle generators."""

from __future__ import annotations

import ast
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCRIPTS = (
    "tools/generate_native_fifo_init_oracle.py",
    "tools/generate_native_fifo_oracle.py",
    "tools/generate_native_fifo_reset_oracle.py",
    "tools/generate_native_method_size_oracle.py",
)


def _load(name: str, rel: str):
    path = ROOT / rel
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class TestNativeFifoAndMethodSizeOracles(unittest.TestCase):
    def test_ce_method_vectors_match_recorded_oracle(self):
        rustc = shutil.which(os.environ.get("RUSTC", "rustc"))
        if rustc is None:
            self.skipTest("requires rustc")

        report = json.loads((ROOT / "reports/native-fifo-method-size-oracle.json").read_text())
        expected = [(case["mask"], case["bytes"]) for case in report["cases"]]
        self.assertEqual(len(expected), 563)
        self.assertEqual(report["runqueues"], 2)

        # Compare before methods.rs narrows masks to u16. Let rustc read the
        # fixture so this checks values independently of generator formatting.
        fixture = (ROOT / "src/nvidia/src/fifo/method_vectors.rs").read_text()
        source = f"""
            struct Case {{ mask: u32, bytes: u32 }}
            {fixture}
            const _: () = {{
                let expected: &[(u32, u32)] = &{expected};
                assert!(ORIGINAL_RUNQUEUES == {report["runqueues"]});
                assert!(CASES.len() == expected.len());
                let mut i = 0;
                while i < CASES.len() {{
                    assert!(CASES[i].mask == expected[i].0);
                    assert!(CASES[i].bytes == expected[i].1);
                    i += 1;
                }}
            }};
        """
        with tempfile.TemporaryDirectory() as tmp:
            proc = subprocess.run(
                [rustc, "--crate-type=lib", "--emit=metadata", "--out-dir", tmp, "-"],
                input=source, text=True, capture_output=True, check=False, timeout=30,
            )
        self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_all_four_import_cleanly_no_asserts_no_hardcoded_paths_and_support_help(self):
        for idx, rel in enumerate(SCRIPTS):
            path = ROOT / rel
            src = path.read_text()
            self.assertNotIn("/home/geodd", src, f"Hardcoded host path in {rel}")
            self.assertNotIn("elftools", src, f"pyelftools import left in {rel}")
            tree = ast.parse(src, filename=str(path))
            asserts = [node.lineno for node in ast.walk(tree) if isinstance(node, ast.Assert)]
            self.assertEqual(asserts, [], f"-O-elidable asserts found in {rel}: {asserts}")

            mod = _load(f"_fifo_mod_{idx}", rel)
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
        helper = _load("_fifo_helper_test", "tools/_fifo_oracle_elf.py")
        with tempfile.TemporaryDirectory() as td:
            jp = Path(td) / "report.json"
            jp.write_text('{"ok": false, "cases": [1, 2]}\n')
            helper.write_or_check_json(jp, {"cases": [1, 2], "ok": False}, True, "report")
            with self.assertRaises(SystemExit):
                helper.write_or_check_json(jp, {"cases": [1, 2], "ok": 0}, True, "report")
            self.assertEqual(jp.read_text(), '{"ok": false, "cases": [1, 2]}\n')

            tp = Path(td) / "vectors.rs"
            tp.write_text("const N: u32 = 1;\n")
            with self.assertRaises(SystemExit):
                helper.write_or_check_text(tp, "const N: u32 = 2;\n", True, "vectors")
            self.assertEqual(tp.read_text(), "const N: u32 = 1;\n")

    def test_live_stdlib_elf_linking_and_static_fifo_rodata_against_580_rm_object(self):
        helper = _load("_fifo_helper_live", "tools/_fifo_oracle_elf.py")
        init_mod = _load("_fifo_init_live", "tools/generate_native_fifo_init_oracle.py")
        fifo_mod = _load("_fifo_main_live", "tools/generate_native_fifo_oracle.py")
        reset_mod = _load("_fifo_reset_live", "tools/generate_native_fifo_reset_oracle.py")
        method_mod = _load("_fifo_method_live", "tools/generate_native_method_size_oracle.py")

        rm_obj = helper.discover_rm_object()
        if not rm_obj.is_file():
            self.skipTest("nv-kernel.o_binary not installed")

        parsed = helper.parse_elf64_rm_object(rm_obj)
        self.assertEqual(parsed["digest"], helper.DIGEST)
        init_mod.verify_static_fifo_rodata(parsed)

        for mod in (init_mod, fifo_mod, reset_mod, method_mod):
            text, ro, external = helper.link_selected_text(
                parsed, mod.NAMES, text_base=mod.TEXT, ro_base=mod.RO, stub_base=mod.STUB
            )
            self.assertGreater(len(text), 0)
            self.assertGreater(len(ro), 0)
            for ext_name in external:
                self.assertTrue(
                    ext_name.startswith("__x86_indirect_thunk_"),
                    f"unexpected external symbol {ext_name} in {mod.__name__}",
                )


if __name__ == "__main__":
    unittest.main()
