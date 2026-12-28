#!/usr/bin/env python3
"""Offline tests for capture_original_mmiotrace, analyze_acr_bootstrap,
map_trace_segments, and prepare_kernel_archive hardening.
"""
import importlib.util
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]


def _load_module(name: str, rel_path: str):
    spec = importlib.util.spec_from_file_location(name, ROOT / rel_path)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


class CaptureOriginalMmiotraceTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.mod = _load_module("capture_original_mmiotrace", "tools/capture_original_mmiotrace.py")

    def test_import_does_not_execute_cli_and_validates_args(self):
        with self.assertRaises(SystemExit) as ctx:
            self.mod.main([
                "--pci", "0000:b3:00.0",
                "--confirm", "0000:b3:00.0",
                "--label", "test",
                "--buffer-mib", "0",
            ])
        self.assertEqual(ctx.exception.code, 2)

        with self.assertRaises(SystemExit) as ctx:
            self.mod.main([
                "--pci", "0000:b3:00.0",
                "--confirm", "0000:b3:00.1",
                "--label", "test",
            ])
        self.assertEqual(ctx.exception.code, 2)

    def test_parse_smi_index_normalizes_extended_domain_and_rejects_malformed(self):
        stdout = "0, 00000000:B3:00.0, 0\n1, 00000000:b4:00.0, 128\n"
        self.assertEqual(self.mod._parse_smi_index(stdout, "0000:b3:00.0"), (0, 0))
        self.assertEqual(self.mod._parse_smi_index(stdout, "0000:b4:00.0"), (1, 128))
        with self.assertRaisesRegex(SystemExit, "unexpected nvidia-smi memory.used"):
            self.mod._parse_smi_index("0, 00000000:B3:00.0, [N/A]\n", "0000:b3:00.0")
        with self.assertRaisesRegex(SystemExit, "does not list"):
            self.mod._parse_smi_index(stdout, "0000:81:00.0")

    def test_parse_workload_verified_words_handles_non_json(self):
        self.assertEqual(self.mod._parse_workload_verified_words('{"verified_words": 64}'), 64)
        self.assertIsNone(self.mod._parse_workload_verified_words("cuInit failed"))
        self.assertIsNone(self.mod._parse_workload_verified_words("[1, 2, 3]"))


class AnalyzeAcrAndMapSegmentsTest(unittest.TestCase):
    def test_analyze_acr_honors_env_overrides(self):
        with tempfile.TemporaryDirectory() as tmp:
            fake_root = Path(tmp) / "analysis"
            fake_obj = Path(tmp) / "nv-kernel.o_binary"
            fake_obj.write_bytes(b"")
            with mock.patch.dict(os.environ, {
                "NV_RS_ANALYSIS_ROOT": str(fake_root),
                "NV_RS_RM_OBJECT": str(fake_obj),
            }):
                mod = _load_module("analyze_acr_env", "tools/analyze_acr_bootstrap.py")
                self.assertEqual(mod.ORIGINAL, fake_root)
                self.assertEqual(mod.RM_OBJECT, fake_obj)
                self.assertEqual(
                    mod.SYMBOL_MAP,
                    fake_root / "decompiled/kernel-rm-all/original-symbol-export-map.jsonl",
                )

    def test_map_trace_segments_honors_env_override(self):
        with tempfile.TemporaryDirectory() as tmp:
            fake_root = Path(tmp) / "analysis"
            with mock.patch.dict(os.environ, {"NV_RS_ANALYSIS_ROOT": str(fake_root)}):
                mod = _load_module("map_trace_env", "tools/map_trace_segments.py")
                self.assertEqual(
                    mod.SYMBOLS,
                    fake_root / "decompiled/kernel-rm-all/original-symbol-export-map.jsonl",
                )


class PrepareKernelArchiveHardeningTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.mod = _load_module("prepare_kernel_archive_harden", "tools/prepare_kernel_archive.py")

    def test_missing_source_raises_file_not_found(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            with self.assertRaises(FileNotFoundError):
                self.mod.prepare(root / "missing.a", root / "out" / "kernel.a")

    def test_creates_nested_destination_parent_directory(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            obj = root / "entry.o"
            src = root / "source.a"
            dst = root / "nested" / "dir" / "kernel.a"
            subprocess.run(["as", "-o", str(obj)], input=".text\n.globl entry\nentry: ret\n",
                           text=True, check=True, timeout=60)
            subprocess.run(["ar", "rcs", str(src), str(obj)], check=True, timeout=60)
            self.mod.prepare(src, dst)
            self.assertTrue(dst.is_file())
            self.assertEqual(dst.read_bytes(), src.read_bytes())


if __name__ == "__main__":
    unittest.main()
