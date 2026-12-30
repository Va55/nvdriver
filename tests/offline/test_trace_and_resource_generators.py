#!/usr/bin/env python3
"""Offline tests for generate_private_policy, generate_resources,
generate_rmapi_class_db, generate_software_control_replay,
generate_trace_fixtures, and generate_transport_trace.
"""
import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import struct
import subprocess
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


class TraceAndResourceGeneratorsTest(unittest.TestCase):
    def test_all_six_generators_are_import_safe(self):
        for rel in (
            "tools/generate_private_policy.py",
            "tools/generate_resources.py",
            "tools/generate_rmapi_class_db.py",
            "tools/generate_software_control_replay.py",
            "tools/generate_trace_fixtures.py",
            "tools/generate_transport_trace.py",
        ):
            self.assertNotIn("/home/geodd", (ROOT / rel).read_text(encoding="utf-8"), rel)
            mod = _load(Path(rel).stem, rel)
            self.assertTrue(callable(mod.main))
            if hasattr(mod, "DEFAULT_ANALYSIS_ROOT"):
                self.assertEqual(
                    mod.DEFAULT_ANALYSIS_ROOT,
                    Path.home() / "nvidia-driver/analysis-580.178.04",
                )

    def test_rmapi_class_db_check_fails_under_O_and_rejects_bad_cli(self):
        mod = _load("generate_rmapi_class_db", "tools/generate_rmapi_class_db.py")
        with contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit) as ctx:
                mod.main(["--bogus"])
            self.assertEqual(ctx.exception.code, 2)

        with tempfile.TemporaryDirectory() as tmp:
            t = Path(tmp)
            rec = t / "record.txt"
            rec.write_text("header only\n", encoding="utf-8")
            with self.assertRaisesRegex(SystemExit, "no 'descriptors ' line"):
                mod.main(["--record", str(rec), "--check"])

            rec.write_text("descriptors f:7ef3cb00 c3c0:d334df00\n", encoding="utf-8")
            target = t / "class_db_gv100.rs"
            target.write_text("// stale\n", encoding="utf-8")
            with mock.patch.object(mod, "TARGET", target):
                with self.assertRaisesRegex(SystemExit, "differs from the oracle record"):
                    mod.main(["--record", str(rec), "--check"])
                with contextlib.redirect_stdout(io.StringIO()):
                    mod.main(["--record", str(rec)])
                with contextlib.redirect_stdout(io.StringIO()):
                    mod.main(["--record", str(rec), "--check"])

    def test_transport_trace_preserves_order_and_rejects_empty_input(self):
        mod = _load("generate_transport_trace", "tools/generate_transport_trace.py")
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(mod, "ROOT", Path(tmp)):
            source = Path(tmp) / "capture.jsonl"
            fixture = Path(tmp) / "src/nvidia/tests/fixtures/transport-trace.bin"
            report = Path(tmp) / "reports/transport-trace-provenance.json"
            records = [(0xC020462A, 1), (0x1234, 2), (0xC020462A, 3)]
            source.write_text("\n".join(json.dumps({
                "request": hex(request), "before": "00", "after": f"{after:02x}",
                "params_before": "", "params_after": "",
            }) for request, after in records), encoding="utf-8")
            with contextlib.redirect_stdout(io.StringIO()):
                mod.main(["--input", str(source)])
            expected = b"".join(struct.pack("<IIIBB", request, 1, 0, 0, after)
                                for request, after in records)
            self.assertEqual(fixture.read_bytes(), expected)
            provenance = report.read_bytes()
            self.assertEqual(json.loads(provenance)["implemented_transport_records"], 2)

            for content, error in ((None, "input capture not found"), (" \n", "contains no records")):
                with self.subTest(content=content):
                    if content is None:
                        source.unlink()
                    else:
                        source.write_text(content, encoding="utf-8")
                    with self.assertRaisesRegex(SystemExit, error):
                        mod.main(["--input", str(source)])
                    self.assertEqual(fixture.read_bytes(), expected)
                    self.assertEqual(report.read_bytes(), provenance)

    def test_transport_trace_rejects_mismatched_lengths_under_O(self):
        mod = _load("generate_transport_trace", "tools/generate_transport_trace.py")
        with tempfile.TemporaryDirectory() as tmp:
            bad = Path(tmp) / "bad.jsonl"
            bad.write_text(
                json.dumps({
                    "request": "0xc020462a",
                    "before": "0000",
                    "after": "00000000",
                    "params_before": "",
                    "params_after": "",
                }) + "\n",
                encoding="utf-8",
            )
            with self.assertRaisesRegex(SystemExit, "mismatched before/after lengths"):
                mod.main(["--input", str(bad)])

    def test_resources_rejects_wrong_count_under_O(self):
        mod = _load("generate_resources", "tools/generate_resources.py")
        with tempfile.TemporaryDirectory() as tmp:
            bad = Path(tmp) / "res.json"
            bad.write_text(json.dumps({"input_sha256": "0" * 64, "scope": "test", "resources": []}), encoding="utf-8")
            with self.assertRaisesRegex(SystemExit, "expected 279"):
                mod.main(["--input", str(bad)])

    def test_trace_capture_counts_checked_before_replacing_fixtures(self):
        mod = _load("generate_trace_fixtures", "tools/generate_trace_fixtures.py")
        control = bytearray(32)
        control[8:12] = (0x20808159).to_bytes(4, "little")
        policy = {"request": "462a", "before": control.hex(), "after": control.hex(),
                  "params_before": "00" * 332, "params_after": "00" * 332}
        allocation = {"request": "462b", "before": "00" * 48, "after": "00" * 48,
                      "params_before": "", "params_after": ""}
        pointer = bytearray(48)
        pointer[16] = 1
        nonnull = dict(allocation, before=pointer.hex(), after=pointer.hex())

        def format_ok(command, **kwargs):
            return subprocess.CompletedProcess(command, 0, stdout=kwargs.get("input", ""))

        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(mod, "ROOT", Path(tmp)), \
                mock.patch.object(mod.subprocess, "run", side_effect=format_ok) as format_source:
            target = Path(tmp) / "src/nvidia/tests/recorded_trace.rs"
            provenance = Path(tmp) / "reports/trace-fixture-provenance.json"
            for dest in (target, provenance):
                dest.parent.mkdir(parents=True)
                dest.write_text("original")
            capture = Path(tmp) / "capture.jsonl"
            for total, nested in ((220, 203), (221, 202), (221, 203)):
                with self.subTest(total=total, nested=nested):
                    rows = [policy] * 8 + [nonnull] * nested + [allocation] * (total - nested)
                    capture.write_text("".join(json.dumps(row) + "\n" for row in rows))
                    if (total, nested) == (221, 203):
                        mod.main(["--input", str(capture)])
                        self.assertEqual(json.loads(provenance.read_text())["allocation_cases"], total)
                        format_source.assert_called_once()
                    else:
                        with self.assertRaisesRegex(SystemExit, "allocation"):
                            mod.main(["--input", str(capture)])
                        self.assertEqual((target.read_text(), provenance.read_text()), ("original", "original"))
                        format_source.assert_not_called()

    def test_portable_rustfmt_resolution(self):
        for rel in (
            "tools/generate_private_policy.py",
            "tools/generate_resources.py",
            "tools/generate_trace_fixtures.py",
        ):
            mod = _load(Path(rel).stem, rel)
            with mock.patch.dict(os.environ, {"RUSTFMT": "/custom/rustfmt"}, clear=True):
                self.assertEqual(mod.find_rustfmt(), "/custom/rustfmt")
            with tempfile.TemporaryDirectory() as tmp:
                fake = Path(tmp) / "bin/rustfmt"
                fake.parent.mkdir(parents=True)
                fake.write_text("", encoding="utf-8")
                with (
                    mock.patch.dict(os.environ, {"CARGO_HOME": tmp}, clear=True),
                    mock.patch.object(shutil, "which", return_value=None),
                ):
                    self.assertEqual(mod.find_rustfmt(), str(fake))


if __name__ == "__main__":
    unittest.main()
