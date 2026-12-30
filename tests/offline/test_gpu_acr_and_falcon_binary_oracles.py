#!/usr/bin/env python3
"""Offline tests for the 5 ACR and Falcon binary oracle scripts and exec() contracts."""
from __future__ import annotations

import ast
import json
import pathlib
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools"))

import _gpu_acr_falcon_oracle_check as helper  # noqa: E402

SCRIPTS = (
    "tools/check_gpu_acr_construct_binary.py",
    "tools/check_gpu_acr_load_binary.py",
    "tools/check_gpu_acr_unload_binary.py",
    "tools/check_gpu_falcon_ls_start_binary.py",
    "tools/check_gpu_falcon_vaspace_binary.py",
)


class GpuAcrFalconBinaryOraclesTests(unittest.TestCase):
    def test_no_elidable_asserts_and_check_wired(self) -> None:
        for rel in SCRIPTS:
            src = (ROOT / rel).read_text()
            tree = ast.parse(src, filename=rel)
            asserts = [node.lineno for node in ast.walk(tree) if isinstance(node, ast.Assert)]
            self.assertEqual(asserts, [], f"{rel} still contains assert at lines {asserts}")
            self.assertIn("--check", src, f"{rel} missing --check flag")
            self.assertIn("write_or_check_text", src, f"{rel} missing write_or_check_text")
            if rel != "tools/check_gpu_acr_construct_binary.py":
                self.assertIn("write_or_check_json", src, f"{rel} missing write_or_check_json")

    def test_exec_slice_contracts_compile_cleanly(self) -> None:
        acr_load = (ROOT / "tools/check_gpu_acr_load_binary.py").read_text()
        marker = 'if "--traced" in sys.argv:'
        cut = "# The image the original uploaded for the traced values"
        loader = "source = SOURCE.read_text()\n"
        self.assertIn(marker, acr_load)
        self.assertIn(cut, acr_load)
        self.assertEqual(acr_load.count(loader), 1)
        compile(acr_load[: acr_load.index(marker)], "acr_load_for_pmu_and_unload", "exec")
        compile(
            acr_load[: acr_load.index(cut)].replace(loader, "source = PATCHED_IMAGE_HARNESS\n"),
            "acr_load_for_falcon_ls_start",
            "exec",
        )
        # Ensure HS_IMAGE binary write is gated on direct sys.argv[0] entry (not __file__, which PMU impersonates).
        self.assertIn('Path(sys.argv[0]).name == "check_gpu_acr_load_binary.py"', acr_load)
        self.assertNotIn('Path(__file__).name == "check_gpu_acr_load_binary.py"', acr_load)
        for rel in SCRIPTS:
            src = (ROOT / rel).read_text()
            if "exec(compile(" in src:
                self.assertIn("optimize=0", src, f"{rel} exec(compile(...)) must preserve assertions with optimize=0")

        falcon_va = (ROOT / "tools/check_gpu_falcon_vaspace_binary.py").read_text()
        f_update = "HANDLERS.update({"
        f_end = "# ------------------------------------------------- the traced V100 case"
        self.assertEqual(falcon_va.count(f_update), 1)
        self.assertEqual(falcon_va.count(f_end), 1)
        compile(falcon_va[: falcon_va.index(f_update)], "falcon_va_part1", "exec")
        compile(
            falcon_va[falcon_va.index(f_update) : falcon_va.index(f_end)],
            "falcon_va_part2",
            "exec",
        )

    def test_helpers_under_optimize(self) -> None:
        helper.require(True)
        with self.assertRaises(AssertionError):
            helper.require(False, "acr fail")

        with tempfile.TemporaryDirectory() as tmp:
            txt = pathlib.Path(tmp) / "a" / "oracle.txt"
            blob = pathlib.Path(tmp) / "b" / "image.bin"
            rep = pathlib.Path(tmp) / "c" / "report.json"

            for fn, p, val in (
                (helper.write_or_check_text, txt, "row\n"),
                (helper.write_or_check_bytes, blob, b"\x01\x02\x03"),
                (helper.write_or_check_json, rep, {"ok": False}),
            ):
                with self.assertRaises(SystemExit):
                    fn(p, val, check=True)
                self.assertFalse(p.parent.exists())
                fn(p, val, check=False)
                fn(p, val, check=True)

            with self.assertRaises(SystemExit):
                helper.write_or_check_bytes(blob, b"\x01\x02\x04", check=True)
            self.assertEqual(blob.read_bytes(), b"\x01\x02\x03")

            with self.assertRaises(SystemExit):
                helper.write_or_check_json(rep, {"ok": 0}, check=True)
            self.assertIs(json.loads(rep.read_text())["ok"], False)


if __name__ == "__main__":
    unittest.main()
