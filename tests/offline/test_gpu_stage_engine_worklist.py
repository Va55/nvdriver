import hashlib
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "tools/gpu_stage_engine_worklist.py"


def _load_mod():
    spec = importlib.util.spec_from_file_location("gpu_stage_engine_worklist_test", SCRIPT)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load module spec for {SCRIPT}")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class TestGpuStageEngineWorklist(unittest.TestCase):
    def test_imports_cleanly_without_side_effects(self):
        mod = _load_mod()
        self.assertTrue(callable(mod.main))

    def test_wrapper_slot_decoder_via_mocked_objdump_and_indexed_load(self):
        mod = _load_mod()
        objdump_outputs = {
            bytes.fromhex("488b4030"): "   0:\t48 8b 40 30\tmov    rax,QWORD PTR [rax+0x30]\n",
            bytes.fromhex("488b8080000000"): "   0:\t48 8b 80 80 00 00 00\tmov    rax,QWORD PTR [rax+0x80]\n",
            bytes.fromhex("488b00"): "   0:\t48 8b 00\tmov    rax,QWORD PTR [rax]\n",
            bytes.fromhex("488b4030488b04c8c3"): (
                "   0:\t48 8b 40 30\tmov    rax,QWORD PTR [rax+0x30]\n"
                "   4:\t48 8b 04 c8\tmov    rax,QWORD PTR [rax+rcx*8]\n"
                "   8:\tc3\tret\n"
            ),
        }
        objdump_calls = []

        def fake_check_output(cmd, *args, **kwargs):
            objdump_calls.append(cmd[0])
            raw = Path(cmd[-1]).read_bytes()
            return objdump_outputs[raw]

        with (
            mock.patch.dict(sys.modules, {"capstone": None}),
            mock.patch.object(mod.subprocess, "check_output", side_effect=fake_check_output),
        ):
            # mov rax, [rax + 0x30] -> 0x30
            self.assertEqual(mod._wrapper_slot_from_bytes(bytes.fromhex("488b4030"), 4), 0x30)
            # mov rax, [rax + 0x80] -> 0x80
            self.assertEqual(mod._wrapper_slot_from_bytes(bytes.fromhex("488b8080000000"), 7), 0x80)
            # mov rax, [rax] (no displacement) -> None
            self.assertIsNone(mod._wrapper_slot_from_bytes(bytes.fromhex("488b00"), 3))
            # displacement load + indexed load -> None (matches Capstone behavior)
            self.assertIsNone(mod._wrapper_slot_from_bytes(bytes.fromhex("488b4030488b04c8c3"), 9))
            # > 48 bytes -> None (short-circuits before objdump)
            self.assertIsNone(mod._wrapper_slot_from_bytes(bytes.fromhex("488b4030"), 49))
        self.assertEqual(objdump_calls, ["objdump", "objdump", "objdump", "objdump"])

    def test_check_rejects_json_type_drift_and_writes_atomically(self):
        mod = _load_mod()
        fake_report = {
            "callback_attempts": 1,
            "unique_callbacks": 1,
            "engines_with_callbacks": 1,
            "engine_count": 1,
            "static_non_default_slots": {},
            "engines_with_static_slots": 0,
            "body_kinds": {},
            "unique_bodies": 0,
            "engines": [{"engine_ordinal0": 0}],
        }
        with tempfile.TemporaryDirectory() as td:
            out = Path(td) / "worklist.json"
            with mock.patch.object(mod, "build_report", return_value=fake_report):
                # Atomic write succeeds with no leftover temp files.
                self.assertEqual(mod.main(["--output", str(out), "--rm-object", td]), 0)
                self.assertEqual(list(Path(td).iterdir()), [out])
                # Same values with different whitespace/key order still pass --check.
                out.write_text(json.dumps(fake_report, sort_keys=True), encoding="utf-8")
                self.assertEqual(mod.main(["--check", "--output", str(out), "--rm-object", td]), 0)
                # Replacing int 0 with bool false must fail --check (0 == False in Python).
                drifted = {**fake_report, "engines": [{"engine_ordinal0": False}]}
                out.write_text(json.dumps(drifted), encoding="utf-8")
                with self.assertRaisesRegex(SystemExit, "Stale worklist report"):
                    mod.main(["--check", "--output", str(out), "--rm-object", td])

    def test_build_report_handles_empty_wanted_single_class_default_and_external_path(self):
        mod = _load_mod()
        fake_rm = b"fake-rm"
        fake_digest = hashlib.sha256(fake_rm).hexdigest()
        with tempfile.TemporaryDirectory() as td:
            t = Path(td)
            rm_path = t / "nv-kernel.o_binary"
            rm_path.write_bytes(fake_rm)

            # 1. Empty wanted set (only shared no-op callbacks) + external relative vs absolute path.
            labels_empty = {
                "engines": [
                    {
                        "engine_ordinal0": 0,
                        "class_label": "noop",
                        "phase_positions0": {"Load": 0},
                        "callbacks": {"Load": {"symbol": "_nv000001rm", "shared_default_noop": True}},
                    }
                ],
                "method_catalog": {
                    "_nv000001rm": {"symbol": "_nv000001rm", "shared_default_noop": True, "candidates": []}
                },
            }
            lbl_path = t / "labels_empty.json"
            lbl_path.write_text(json.dumps(labels_empty), encoding="utf-8")
            with (
                mock.patch.object(mod, "DIGEST", fake_digest),
                mock.patch.object(mod, "_parse_elf64", return_value=(1, b"", [("", 0, 0, 0)], [])),
            ):
                rep_abs = mod.build_report(lbl_path, rm_path)
                old_cwd = Path.cwd()
                try:
                    os.chdir(t)
                    rep_rel = mod.build_report(Path("labels_empty.json"), rm_path)
                finally:
                    os.chdir(old_cwd)
            self.assertEqual(rep_abs["source"], rep_rel["source"])
            self.assertEqual(rep_abs["engines"][0]["static_slots"], None)
            self.assertEqual(rep_abs["engines_with_static_slots"], 0)

            # 2. Single uniquely identified class whose observed Load callback equals the stage default.
            labels_one = {
                "engines": [
                    {
                        "engine_ordinal0": 0,
                        "class_label": "single",
                        "phase_positions0": {"Load": 0},
                        "callbacks": {"Load": {"symbol": "_nv000002rm", "shared_default_noop": False}},
                    }
                ],
                "method_catalog": {
                    "_nv000002rm": {
                        "symbol": "_nv000002rm",
                        "shared_default_noop": False,
                        "candidates": [
                            {
                                "metadata_engstate_rodata_offset": "0x100",
                                "root_rtti_rodata_offset": "0x200",
                                "engstate_subobject_offset": 0,
                            }
                        ],
                    }
                },
            }
            lbl_one = t / "labels_one.json"
            lbl_one.write_text(json.dumps(labels_one), encoding="utf-8")
            syms = [("", 0, 0, 0), ("_nv000002rm", 1, 0, 4)]
            # Relocation at base (0x100) + Load slot (0x68) -> sym 1 (_nv000002rm)
            rela = [(0x100 + 0x68, (1 << 32) | 1, 0)]
            with (
                mock.patch.object(mod, "DIGEST", fake_digest),
                mock.patch.object(mod, "_parse_elf64", return_value=(1, b"\xc3\x00\x00\x00", syms, rela)),
            ):
                rep_one = mod.build_report(lbl_one, rm_path)
            self.assertEqual(rep_one["engines_with_static_slots"], 1)
            self.assertEqual(rep_one["static_default_targets"]["Load"], "_nv000002rm")

    def test_missing_rm_object_fails_cleanly_without_touching_output(self):
        mod = _load_mod()
        with tempfile.TemporaryDirectory() as td:
            out = Path(td) / "worklist.json"
            out.write_text('{"sentinel": true}\n')
            with self.assertRaises(SystemExit) as cm:
                mod.main(["--rm-object", str(Path(td) / "missing.o"), "--output", str(out)])
            self.assertIn("Missing 580.178.04 nv-kernel.o_binary", str(cm.exception))
            self.assertEqual(out.read_text(), '{"sentinel": true}\n')

    def test_live_check_matches_checked_in_report_under_python_O(self):
        mod = _load_mod()
        rm_obj = mod._discover_rm_object()
        if not rm_obj.is_file():
            self.skipTest("nv-kernel.o_binary not installed")
        proc = subprocess.run(
            [sys.executable, "-O", str(SCRIPT), "--check"],
            capture_output=True,
            text=True,
            check=False,
            timeout=120,
        )
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertIn("class-vtable", proc.stdout)


if __name__ == "__main__":
    unittest.main()
