"""Check both Tensor Core benchmark kernels without opening a CUDA device."""
import re
import runpy
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

BENCHMARK = Path(__file__).resolve().parents[2] / "tools/vm/tensor_fp32_bench.py"
build_mma_ptx = runpy.run_path(str(BENCHMARK))["build_mma_ptx"]


PTXAS_TIMEOUT = 60


class TensorPtxTests(unittest.TestCase):
    def test_both_kernels_use_the_ampere_virtual_target(self):
        for sm in (80, 86, 88, 90, 103, 107, 110, 121):
            for fp32_acc in (False, True):
                with self.subTest(sm=sm, fp32_acc=fp32_acc):
                    code = build_mma_ptx(sm, fp32_acc)
                    self.assertEqual(code.splitlines()[1], b".target sm_80")
                    self.assertTrue(code.endswith(b"\x00"))
                    self.assertIn(b"mma.sync.aligned.m16n8k16.", code)

    def test_pre_ampere_devices_are_rejected(self):
        with self.assertRaisesRegex(RuntimeError, "requires sm_80"):
            build_mma_ptx(75, True)

    @unittest.skipUnless(shutil.which("ptxas"), "CUDA assembler unavailable")
    def test_assemble_for_supported_devices(self):
        arch_help = subprocess.check_output(["ptxas", "--help"], text=True, timeout=PTXAS_TIMEOUT)
        targets = sorted({int(sm) for sm in re.findall(r"'sm_(\d+)'", arch_help)})
        if not any(sm >= 80 for sm in targets):
            self.skipTest("CUDA assembler has no Ampere or newer targets")
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "bench.ptx"
            for sm in targets:
                if sm < 80:
                    continue
                for fp32_acc in (False, True):
                    with self.subTest(sm=sm, fp32_acc=fp32_acc):
                        src.write_bytes(build_mma_ptx(sm, fp32_acc).rstrip(b"\x00"))
                        result = subprocess.run(
                            ["ptxas", f"-arch=sm_{sm}", src, "-o", Path(tmp) / "bench.cubin"],
                            capture_output=True, text=True, check=False, timeout=PTXAS_TIMEOUT,
                        )
                        self.assertEqual(result.returncode, 0, result.stderr)
