#!/usr/bin/env python3
"""Offline tests for portable toolchain and artifact resolution in
test_gpu_firmware_unpack.py, test_timer_timeout_vgx.py, and
timer-timeout-provenance-report.py.
"""
import importlib.util
import json
import os
from pathlib import Path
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


class FirmwareUnpackAndVgxPortabilityTest(unittest.TestCase):
    def test_firmware_unpack_resolves_recorded_home_geodd_paths_into_repo(self):
        mod = _load("test_gpu_firmware_unpack", "tools/test_gpu_firmware_unpack.py")
        with tempfile.TemporaryDirectory() as tmp:
            missing_recorded = str(
                Path(tmp) / "missing-checkout" / "analysis/acr-580/11430c8-24.packed"
            )
            resolved = mod._resolve_repo_artifact(missing_recorded)
            self.assertTrue(resolved.is_file())
            self.assertEqual(resolved, ROOT / "analysis/acr-580/11430c8-24.packed")

            with self.assertRaises(FileNotFoundError):
                mod._resolve_repo_artifact(str(Path(tmp) / "missing.bin"))

    def test_vgx_resolves_kernel_src_and_rustc_from_env(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for rel in ("conftest.sh", "nvidia/os-interface.c", "common/inc/nv-linux.h"):
                p = root / rel
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text("", encoding="utf-8")
            with mock.patch.dict(os.environ, {
                "NV_RS_KERNEL_SRC": str(root),
                "RUSTC": "/custom/bin/rustc",
            }):
                mod = _load("test_timer_timeout_vgx", "tools/test_timer_timeout_vgx.py")
                self.assertEqual(mod.ARTIFACT, root)
                self.assertEqual(mod._find_rustc(), "/custom/bin/rustc")

    def test_provenance_report_is_importable_and_honors_analysis_root(self):
        with tempfile.TemporaryDirectory() as tmp:
            with mock.patch.dict(os.environ, {"NV_RS_ANALYSIS_ROOT": tmp}):
                mod = _load(
                    "timer_timeout_provenance_report",
                    "tools/timer-timeout-provenance-report.py",
                )
                self.assertEqual(mod.ANALYSIS_ROOT, Path(tmp))


class TimerTimeoutProvenanceTest(unittest.TestCase):
    def setUp(self):
        self.report = _load("timer_timeout_provenance_report", "tools/timer-timeout-provenance-report.py")
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        patcher = mock.patch.object(self.report, "REA", Path(temp.name))
        patcher.start()
        self.addCleanup(patcher.stop)

    def write_evidence(self, procedure, immediate="0x87", wrapped=False):
        data = {
            "subject": {"digest": {"sha256": "5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b"}},
            "normalized_result": {
                "procedure": {"name": procedure},
                "instructions": [f"0x100: MOV EDI, {immediate}", "0x105: CALL 0x0617b310"],
            },
        }
        envelope = ({"content": [{"type": "text", "text": json.dumps(data)}]}
                    if wrapped else {"structuredContent": data})
        (self.report.REA / "_nv049808rm.rea.json").write_text(json.dumps(envelope), encoding="utf-8")

    def test_evidence_filename_must_match_procedure(self):
        for wrapped in (False, True):
            with self.subTest(wrapped=wrapped):
                self.write_evidence("_nv049808rm", wrapped=wrapped)
                self.assertEqual(self.report.evidence("_nv049808rm")["normalized_result"]["procedure"]["name"],
                                 "_nv049808rm")
                self.write_evidence("_nv059486rm", wrapped=wrapped)
                with self.assertRaisesRegex(SystemExit, "expected procedure _nv049808rm"):
                    self.report.evidence("_nv049808rm")

    def test_longer_immediate_does_not_match_expected_setup_flags(self):
        self.write_evidence("_nv049808rm", immediate="0x870")
        with self.assertRaisesRegex(SystemExit, "missing expected instruction 'MOV EDI, 0x87'"):
            self.report.main()


if __name__ == "__main__":
    unittest.main()
