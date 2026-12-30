#!/usr/bin/env python3
"""Offline tests for _elf64_reader and the 6 binary/workload extractor scripts."""
import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import struct
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]


def _load(name: str, rel: str):
    spec = importlib.util.spec_from_file_location(name, ROOT / rel)
    mod = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(mod)
    return mod


class BinaryExtractorsTest(unittest.TestCase):
    def test_memory_workload_uses_handles_in_the_selected_client(self):
        mod = _load("extract_rmapi_memory_workload", "tools/extract_rmapi_memory_workload.py")
        first, selected = 0x1111, 0x2222
        device, other_sub, selected_sub, memory = 0x3000, 0x4000, 0x5000, 0x6000

        def row(escape, *values):
            payload = struct.pack(f"<{len(values)}I", *values).hex()
            return dict(device="/dev/nvidiactl", request=hex(escape), before=payload,
                        after=payload, params_before="", params_after="")

        rows = [
            row(0x2b, first, first, device, 0x80),
            row(0x2b, first, device, other_sub, 0x2080),
            row(0x2b, selected, selected, device, 0x80),
            row(0x2b, selected, device, selected_sub, 0x2080),
            row(0x2b, first, device, memory, 0x40),
            row(0x4e, selected, device, memory, 0),  # No allocation in this client yet.
            row(0x2b, selected, selected_sub, memory, 0x40),
            row(0x29, first, device, memory, 0),
            row(0x4e, selected, device, memory, 0),
            row(0x4f, selected, device, memory, 0),
            row(0x4e, selected, device, memory, 0),
            row(0x29, selected, device, memory, 0),
            row(0x4e, selected, device, memory, 0),  # Handle no longer live.
            row(0x2b, selected, device, memory, 0x40),
            row(0x4e, selected, device, memory, 0),
            row(0x29, selected, device, memory, 0),
        ]
        with tempfile.TemporaryDirectory() as tmp:
            cap, target = Path(tmp) / "capture.jsonl", Path(tmp) / "workload.json"
            cap.write_text("".join(json.dumps(r) + "\n" for r in rows), encoding="utf-8")
            with mock.patch.object(mod, "TARGET", target), contextlib.redirect_stdout(io.StringIO()):
                mod.main(["--input", str(cap)])
            ops = json.loads(target.read_text(encoding="utf-8"))["operations"]
        self.assertEqual([(op["index"], op["kind"]) for op in ops],
                         [(6, "alloc"), (8, "map"), (9, "unmap"), (10, "map"),
                          (11, "free"), (13, "alloc"), (14, "map"), (15, "free")])
        self.assertEqual(struct.unpack("<4I", bytes.fromhex(ops[0]["reply"])),
                         (0xc1d00001, 0xcaf00001, memory, 0x40))

    def test_elf64_reader_discovery_and_sha256_check_under_O(self):
        reader = _load("_elf64_reader", "tools/_elf64_reader.py")
        with tempfile.TemporaryDirectory() as tmp:
            fake = Path(tmp) / "nv-kernel.o_binary"
            fake.write_bytes(b"not-a-real-rm-object")
            with mock.patch.dict(os.environ, {"NV_RS_RM_OBJECT": str(fake)}, clear=True):
                self.assertEqual(reader.find_rm_object(), fake)
            with self.assertRaisesRegex(SystemExit, "sha256 mismatch"):
                reader.verify_rm_object_sha256(fake)
            with self.assertRaisesRegex(SystemExit, "not a valid 64-bit"):
                reader.Elf64Relocatable(b"bad")

    def test_all_binary_extractors_are_import_safe(self):
        for rel in (
            "tools/extract_gv100_gr_netlist.py",
            "tools/extract_mmu_callback_table.py",
            "tools/gpu_extract_acr_packed.py",
            "tools/gpu_extract_sec2_packed.py",
            "tools/gpu_extract_lsf_signatures.py",
            "tools/extract_rmapi_memory_workload.py",
        ):
            mod = _load(Path(rel).stem, rel)
            self.assertTrue(callable(mod.main))

    def test_rmapi_memory_workload_cli_and_check_under_O(self):
        mod = _load("extract_rmapi_memory_workload", "tools/extract_rmapi_memory_workload.py")
        with contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit) as ctx:
                mod.main(["--bogus-flag"])
            self.assertEqual(ctx.exception.code, 2)

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            # Empty capture fails with clean SystemExit instead of IndexError.
            empty_cap = tmp_path / "empty.jsonl"
            empty_cap.write_text("", encoding="utf-8")
            with self.assertRaisesRegex(SystemExit, "no RM device allocation"):
                mod.main(["--input", str(empty_cap), "--check"])

            # Valid minimal capture: alloc device (0x80) + subdevice (0x2080).
            dev_after = struct.pack("<4I", 0x1111, 0x1111, 0x2222, 0x80).hex()
            sub_after = struct.pack("<4I", 0x1111, 0x2222, 0x3333, 0x2080).hex()
            cap = tmp_path / "cap.jsonl"
            device_row = json.dumps({"device": "/dev/nvidiactl", "request": "0xc030462b",
                                     "before": dev_after, "after": dev_after,
                                     "params_before": "", "params_after": ""})
            cap.write_text(device_row + "\n", encoding="utf-8")
            with self.assertRaisesRegex(SystemExit, "no RM subdevice allocation .* for device 0x2222"):
                mod.main(["--input", str(cap), "--check"])

            cap.write_text(
                "\n".join([
                    device_row,
                    json.dumps({"device": "/dev/nvidiactl", "request": "0xc030462b", "before": sub_after, "after": sub_after, "params_before": "", "params_after": ""}),
                ]) + "\n",
                encoding="utf-8",
            )
            out_target = tmp_path / "workload.json"
            out_target.write_text('{"stale": true}\n', encoding="utf-8")
            with mock.patch.object(mod, "TARGET", out_target):
                with self.assertRaisesRegex(SystemExit, "differs from the checked copy"):
                    mod.main(["--input", str(cap), "--check"])
                with contextlib.redirect_stdout(io.StringIO()):
                    mod.main(["--input", str(cap)])
                with contextlib.redirect_stdout(io.StringIO()):
                    mod.main(["--input", str(cap), "--check"])


if __name__ == "__main__":
    unittest.main()
