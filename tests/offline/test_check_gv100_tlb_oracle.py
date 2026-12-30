import os
import runpy
import tempfile
import unittest
from pathlib import Path
from unittest import mock


SCRIPT = Path(__file__).resolve().parents[2] / "tools/check_gv100_tlb_oracle.py"
resolve_uvm_source_dir = runpy.run_path(str(SCRIPT))["resolve_uvm_source_dir"]


class UvmSourceResolutionTests(unittest.TestCase):
    def test_missing_source_and_override_precedence(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            kernel = root / "kernel"
            analysis = root / "analysis"
            preferred = kernel / "nvidia-uvm"
            fallback = analysis / "extracted/kernel/nvidia-uvm"
            is_file = Path.is_file

            def synthetic_is_file(path):
                return path.is_relative_to(root) and is_file(path)

            with mock.patch.dict(os.environ, {
                "NV_RS_KERNEL_SRC": str(kernel),
                "NV_RS_ANALYSIS_ROOT": str(analysis),
            }), mock.patch.object(Path, "is_file", synthetic_is_file):
                with self.assertRaises(SystemExit) as missing:
                    resolve_uvm_source_dir()
                self.assertEqual(
                    str(missing.exception),
                    "Unable to locate uvm_pascal_host.c; set NV_RS_KERNEL_SRC or NV_RS_ANALYSIS_ROOT.",
                )

                preferred.mkdir(parents=True)
                source = preferred / "uvm_pascal_host.c"
                fallback.mkdir(parents=True)
                (fallback / source.name).touch()
                self.assertEqual(resolve_uvm_source_dir(), fallback)

                source.mkdir()
                self.assertEqual(resolve_uvm_source_dir(), fallback)

                source.rmdir()
                source.touch()
                self.assertEqual(resolve_uvm_source_dir(), preferred)
