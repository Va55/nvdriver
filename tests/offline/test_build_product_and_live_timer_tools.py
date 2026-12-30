#!/usr/bin/env python3
"""Offline tests for timer-timeout-build-product, check_original_live_timer_init,
gpu_label_live_engines, and gpu_engine_dispatch_sites.
"""
import contextlib
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import shutil
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]


def _load(name: str, rel: str):
    spec = importlib.util.spec_from_file_location(name, ROOT / rel)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load module spec for {rel}")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class BuildProductAndLiveTimerToolsTest(unittest.TestCase):
    def test_all_four_tools_are_import_safe(self):
        for rel in (
            "tools/timer-timeout-build-product.py",
            "tools/check_original_live_timer_init.py",
            "tools/gpu_label_live_engines.py",
            "tools/gpu_engine_dispatch_sites.py",
        ):
            mod = _load(Path(rel).stem.replace("-", "_"), rel)
            self.assertTrue(callable(mod.main))

    def test_build_product_cleans_up_tempfile_on_replace_failure(self):
        mod = _load("timer_timeout_build_product", "tools/timer-timeout-build-product.py")
        with tempfile.TemporaryDirectory() as tmp:
            receipt = Path(tmp) / "receipt.json"
            with (
                mock.patch.object(Path, "replace", side_effect=OSError("simulated failure")),
                self.assertRaises(OSError),
            ):
                mod.main(["--receipt", str(receipt)])
            self.assertEqual(list(Path(tmp).iterdir()), [])

    def test_live_timer_init_rejects_unmatched_default(self):
        mod = _load("check_original_live_timer_init", "tools/check_original_live_timer_init.py")
        with tempfile.TemporaryDirectory() as tmp, contextlib.redirect_stdout(io.StringIO()):
            root = shutil.copytree(ROOT / "reports/original-live-timer-init", Path(tmp) / "capture")
            self.assertEqual(mod.main([str(root)]), 0)

            # Orphan the last repeated default without disturbing any initial sequence.
            script = root / "perf-script.txt"
            prefix, symbol, tail = script.read_text().rpartition("_nv059507rm")
            self.assertTrue(symbol)
            script.write_text(prefix + symbol + re.sub(r"SI:0x[0-9a-f]+", "SI:0x1", tail, count=1))
            self.assertEqual(mod.main([str(root)]), 1)
            checks = json.loads((root / "validation.json").read_text())["checks"]
            self.assertTrue(checks["all_28_samples_parsed"])
            self.assertFalse(checks["all_samples_grouped_by_load_owner"])

    def test_live_timer_init_rejects_duplicate_owner_offsetting_orphans(self):
        mod = _load("check_original_live_timer_init", "tools/check_original_live_timer_init.py")
        with tempfile.TemporaryDirectory() as tmp, contextlib.redirect_stdout(io.StringIO()):
            root = shutil.copytree(ROOT / "reports/original-live-timer-init", Path(tmp) / "capture")
            self.assertEqual(mod.main([str(root)]), 0)
            groups = json.loads((root / "validation.json").read_text())["gpu_groups"]
            kept, orphaned = [g["gpu_owner"] for g in groups if len(g["timeout_us"]) == 1][:2]

            # Point one load at another load's GPU. The kept owner's samples are then
            # counted twice, which hides the orphaned owner's samples in the total.
            script = root / "perf-script.txt"
            head, *loads = script.read_text().split("_nv059665rm")
            loads = [re.sub(rf"DI:{orphaned}\b", f"DI:{kept}", load, count=1)
                     if re.search(r"DI:(0x[0-9a-f]+)", load).group(1) == orphaned else load
                     for load in loads]
            script.write_text("_nv059665rm".join([head, *loads]))
            self.assertEqual(mod.main([str(root)]), 1)
            report = json.loads((root / "validation.json").read_text())
            self.assertEqual([g["gpu_owner"] for g in report["gpu_groups"]].count(kept), 2)
            self.assertTrue(report["checks"]["all_28_samples_parsed"])
            self.assertFalse(report["checks"]["all_samples_grouped_by_load_owner"])

    def test_live_timer_init_handles_empty_timeout_us_without_index_error(self):
        mod = _load("check_original_live_timer_init", "tools/check_original_live_timer_init.py")
        with tempfile.TemporaryDirectory() as tmp:
            d = Path(tmp)
            perf_data = b"perf"
            (d / "perf.data").write_bytes(perf_data)
            sha = hashlib.sha256(perf_data).hexdigest()
            (d / "before.json").write_text(json.dumps({
                "sha256": "abc", "bindings": {}, "symbols": {"_nv059665rm": "0x1000"},
            }), encoding="utf-8")
            (d / "after.json").write_text(json.dumps({
                "sha256": "abc", "bindings": {}, "symbols": {"_nv059665rm": "0x1000"}, "perf_sha256": sha,
            }), encoding="utf-8")
            (d / "rea-capture.json").write_text(json.dumps({
                "structuredContent": {
                    "evidence_id": "test",
                    "limitations": [],
                    "normalized_result": {"exit": {"code": 0}, "frames": []},
                }
            }), encoding="utf-8")
            # One load sample with zero config samples -> timeout_us is [].
            (d / "perf-script.txt").write_text(
                "app 1/1 1.000000001: mem:0x1000:x: 1000 _nv059665rm ABI:2 DI:0x10000 SI:0x20000 DX:0x0\n",
                encoding="utf-8",
            )
            (d / "perf-dump.txt").write_text("", encoding="utf-8")
            with contextlib.redirect_stdout(io.StringIO()):
                rc = mod.main([str(d)])
            self.assertEqual(rc, 1)
            val = json.loads((d / "validation.json").read_text(encoding="utf-8"))
            self.assertFalse(val["checks"]["all_initial_configs_4s_os_timer_and_load_flags_zero"])

    def test_label_live_engines_rejects_bad_sha256_under_O(self):
        mod = _load("gpu_label_live_engines", "tools/gpu_label_live_engines.py")
        with tempfile.TemporaryDirectory() as tmp:
            fake = Path(tmp) / "nv-kernel.o_binary"
            fake.write_bytes(b"bad")
            with mock.patch.dict(os.environ, {"NV_RS_RM_OBJECT": str(fake)}, clear=True):
                with self.assertRaisesRegex(SystemExit, "sha256 mismatch"):
                    mod.main([])

    def test_live_timer_init_rejects_incomplete_default_and_config_samples(self):
        mod = _load("check_original_live_timer_init", "tools/check_original_live_timer_init.py")
        with tempfile.TemporaryDirectory() as tmp:
            d = Path(tmp)
            perf_data = b"perf"
            (d / "perf.data").write_bytes(perf_data)
            sha = hashlib.sha256(perf_data).hexdigest()
            syms = {
                "_nv059507rm": "0x1000",
                "_nv059487rm": "0x2000",
                "_nv059665rm": "0x3000",
            }
            (d / "before.json").write_text(json.dumps({"sha256": "abc", "bindings": {}, "symbols": syms}), encoding="utf-8")
            (d / "after.json").write_text(json.dumps({"sha256": "abc", "bindings": {}, "symbols": syms, "perf_sha256": sha}), encoding="utf-8")
            (d / "rea-capture.json").write_text(json.dumps({
                "structuredContent": {
                    "evidence_id": "test",
                    "limitations": [],
                    "normalized_result": {"exit": {"code": 0}, "frames": []},
                }
            }), encoding="utf-8")
            # Default sample missing DI and config sample missing DX must both enter rejected.
            (d / "perf-script.txt").write_text(
                "\n".join([
                    "app 1/1 1.000000001: mem:0x1000:x: 1000 _nv059507rm ABI:2 SI:0x10000",
                    "app 1/1 1.000000002: mem:0x2000:x: 2000 _nv059487rm ABI:2 DI:0x10000 SI:0x3d0900",
                    "app 1/1 1.000000003: mem:0x3000:x: 3000 _nv059665rm ABI:2 DI:0x10000 SI:0x20000 DX:0x0",
                ]) + "\n",
                encoding="utf-8",
            )
            (d / "perf-dump.txt").write_text("", encoding="utf-8")
            with contextlib.redirect_stdout(io.StringIO()):
                rc = mod.main([str(d)])
            self.assertEqual(rc, 1)
            val = json.loads((d / "validation.json").read_text(encoding="utf-8"))
            self.assertFalse(val["checks"]["all_28_samples_parsed"])
            self.assertEqual(len(val["rejected"]), 2)
            self.assertTrue(any("default sample" in r for r in val["rejected"]))
            self.assertTrue(any("config sample" in r for r in val["rejected"]))

    def test_extract_modinfo_version_uses_only_exact_key_inside_section(self):
        mod = _load("gpu_engine_dispatch_sites", "tools/gpu_engine_dispatch_sites.py")
        prefix = b"version=outside-before\x00"
        suffix = b"version=outside-after\x00"
        for blob, expected in (
            (b"srcversion=build-id\x00version= test-1.2 \x00", "test-1.2"),
            (b"srcversion=build-id\x00description=version=embedded\x00", None),
            (b"", None),
        ):
            with self.subTest(blob=blob):
                raw = prefix + blob + suffix
                sections = [(".modinfo", (0, 0, 0, 0, len(prefix), len(blob), 0, 0, 0, 0))]
                self.assertEqual(mod.extract_modinfo_version(raw, sections, {".modinfo": 0}), expected)

    def test_extract_modinfo_version_returns_none_without_section(self):
        mod = _load("gpu_engine_dispatch_sites", "tools/gpu_engine_dispatch_sites.py")
        self.assertIsNone(mod.extract_modinfo_version(b"version=outside\x00", [], {}))

    def test_gpu_engine_dispatch_sites_rejects_mismatched_driver_version_or_offsets(self):
        mod = _load("gpu_engine_dispatch_sites", "tools/gpu_engine_dispatch_sites.py")
        raw_620 = b"version=620.70.06\x00"
        sections = [(".modinfo", (0, 0, 0, 0, 0, len(raw_620), 0, 0, 0, 0))]
        by_name = {".modinfo": 0}
        symbols = {"_nv026844rm": (1, 0x100, 0x90, 2), "_nv031217rm": (1, 0x200, 0x350, 2), "_nv031215rm": (1, 0x600, 0x40, 2)}
        lookup = {"_nv026844rm": 0xffffffffc0000100, "_nv031217rm": 0xffffffffc0000200, "_nv031215rm": 0xffffffffc0000600}
        with self.assertRaisesRegex(SystemExit, "version mismatch"):
            mod.verify_module_matches_capture(raw_620, sections, by_name, symbols, lookup, ("_nv026844rm", "_nv031217rm", "_nv031215rm"))

        raw_580 = b"version=580.178.04\x00"
        sections_580 = [(".modinfo", (0, 0, 0, 0, 0, len(raw_580), 0, 0, 0, 0))]
        bad_lookup = {**lookup, "_nv031217rm": 0xffffffffc0000999}
        with self.assertRaisesRegex(SystemExit, "symbol layout mismatch"):
            mod.verify_module_matches_capture(raw_580, sections_580, by_name, symbols, bad_lookup, ("_nv026844rm", "_nv031217rm", "_nv031215rm"))

    def test_label_live_engines_rejects_wrong_open_gpu_release(self):
        mod = _load("gpu_label_live_engines", "tools/gpu_label_live_engines.py")
        with tempfile.TemporaryDirectory() as tmp:
            tree_620 = Path(tmp) / "open-gpu-620"
            (tree_620 / "src/nvidia/generated").mkdir(parents=True)
            (tree_620 / "version.mk").write_text("NVIDIA_VERSION = 620.70.06\n", encoding="utf-8")
            with mock.patch.dict(os.environ, {"OPEN_GPU_ROOT": str(tree_620), "NV_RS_ANALYSIS_ROOT": str(Path(tmp) / "none")}, clear=True):
                self.assertIsNone(mod.find_generated_dir())
            with self.assertRaisesRegex(SystemExit, "release mismatch"):
                mod.find_generated_dir(tree_620 / "src/nvidia/generated")

            tree_580 = Path(tmp) / "open-gpu-580"
            gen_580 = tree_580 / "src/nvidia/generated"
            gen_580.mkdir(parents=True)
            (tree_580 / "version.mk").write_text("NVIDIA_VERSION = 580.178.04\n", encoding="utf-8")
            with mock.patch.dict(os.environ, {"OPEN_GPU_ROOT": str(tree_580)}, clear=True):
                self.assertEqual(mod.find_generated_dir(), gen_580)


if __name__ == "__main__":
    unittest.main()
