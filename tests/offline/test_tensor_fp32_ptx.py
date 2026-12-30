"""Check both Tensor Core benchmark kernels without opening a CUDA device."""
import ctypes
import json
import re
import runpy
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest import mock

BENCHMARK = Path(__file__).resolve().parents[2] / "tools/vm/tensor_fp32_bench.py"
TOOL = runpy.run_path(str(BENCHMARK))
build_mma_ptx = TOOL["build_mma_ptx"]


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

    def test_turing_kernels_use_the_turing_shape_and_target(self):
        for fp32_acc, mma in (
            (True, "f32.f16.f16.f32 {%f12, %f13, %f14, %f15}, {%a0, %a1}, {%a4}, {%f12, %f13, %f14, %f15};"),
            (False, "f16.f16.f16.f16 {%c6, %c7}, {%a0, %a1}, {%a4}, {%c6, %c7};"),
        ):
            with self.subTest(fp32_acc=fp32_acc):
                code = build_mma_ptx(75, fp32_acc, inner_unroll=3).decode()
                self.assertTrue(code.startswith(".version 6.5\n.target sm_75\n"))
                self.assertEqual(code.count("mma.sync.aligned.m16n8k8.row.col."), 12)
                self.assertEqual(code.count("mma.sync."), 12)
                self.assertEqual(code.count("mma.sync.aligned.m16n8k8.row.col." + mma), 3)

    def test_pre_turing_devices_are_rejected(self):
        for sm in (52, 61, 70, 72):
            with self.subTest(sm=sm), self.assertRaisesRegex(RuntimeError, "requires sm_75"):
                build_mma_ptx(sm, True)

    def test_rate_uses_unrounded_event_milliseconds_at_the_threshold(self):
        cases = (
            (38.9999, 39.0, 0.78, "half"),
            (39.0, 39.0, 0.78, "full"),
            (39.0001, 39.0, 0.78, "full"),
            (62.6875, 62.688, 1.254, "full"),
        )
        for fp16_ms, displayed_ms, ratio, rate in cases:
            with self.subTest(fp16_ms=fp16_ms):
                attrs = iter((1, 8, 0))
                times = iter((50.0, fp16_ms))

                def write(out, values):
                    out._obj.value = next(values)
                    return 0

                cu = mock.MagicMock()
                for name in ("cuInit", "cuDeviceGet", "cuDeviceGetName", "cuCtxCreate_v2", "cuMemAlloc_v2",
                             "cuModuleLoadDataEx", "cuModuleGetFunction", "cuEventCreate", "cuLaunchKernel",
                             "cuCtxSynchronize", "cuEventRecord", "cuEventSynchronize", "cuModuleUnload"):
                    getattr(cu, name).return_value = 0
                cu.cuDeviceGetAttribute.side_effect = lambda out, *_: write(out, attrs)
                cu.cuEventElapsedTime.side_effect = lambda out, *_: write(out, times)
                main = TOOL["main"]
                with mock.patch.dict(main.__globals__, load_cuda=lambda: cu), \
                        mock.patch("sys.argv", ["bench", "--repeats", "1"]), mock.patch("builtins.print") as output:
                    self.assertEqual(main(), 0)
                report = json.loads(output.call_args.args[0])
                # A single sample must give identical best and median times.
                self.assertEqual(report["fp16_to_fp16_acc"]["median_ms"], displayed_ms)
                self.assertEqual(report["fp16_to_fp16_acc"]["best_ms"], displayed_ms)
                self.assertEqual(report["fp32_to_fp16_ratio"], ratio)
                self.assertEqual(report["inferred_rate"], rate)

    def test_throughput_counts_the_operations_of_the_shape(self):
        def elapsed(out, _start, _stop):
            out._obj.value = 1.0  # ms
            return 0

        cu = mock.MagicMock()
        for name in ("cuModuleLoadDataEx", "cuModuleGetFunction", "cuEventCreate", "cuLaunchKernel",
                     "cuCtxSynchronize", "cuEventRecord", "cuEventSynchronize", "cuModuleUnload"):
            getattr(cu, name).return_value = 0
        cu.cuEventElapsedTime.side_effect = elapsed
        for sm, flops_per_mma in ((75, 2048), (80, 4096)):
            with self.subTest(sm=sm):
                report, _ = TOOL["run_kernel"](
                    cu, b"\x00", ctypes.c_uint64(0), 64, 256, 512, 16, 3, TOOL["mma_k"](sm)
                )
                # 64 blocks of 8 warps, 512 iterations of 16 * 4 instructions, in 1 ms.
                expected = 64 * 8 * 512 * 16 * 4 * flops_per_mma / 1e-3 / 1e12
                self.assertAlmostEqual(report["median_tflops"], expected, places=2)

    def test_invalid_timing_sample_makes_the_comparison_inconclusive(self):
        for times in ([], [0.0, 0.001, 0.001], [-0.001, 0.001, 0.001],
                      [float("inf"), 0.001, 0.001], [0.001, 0.001, float("nan")]):
            with self.subTest(times=times):
                report, median = TOOL["summarize_timings"](times, 1_000_000)
                self.assertEqual(report, {
                    "median_ms": None, "best_ms": None,
                    "median_tflops": None, "best_tflops": None,
                })
                for pair in ((median, 0.001), (0.001, median)):
                    self.assertEqual(TOOL["compute_ratio_and_rate"](*pair), (None, "inconclusive"))

    @unittest.skipUnless(shutil.which("ptxas"), "CUDA assembler unavailable")
    def test_assemble_for_supported_devices(self):
        arch_help = subprocess.check_output(["ptxas", "--help"], text=True, timeout=PTXAS_TIMEOUT)
        targets = sorted({int(sm) for sm in re.findall(r"'sm_(\d+)'", arch_help)})
        if not any(sm >= 75 for sm in targets):
            self.skipTest("CUDA assembler has no Turing or newer targets")
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "bench.ptx"
            for sm in targets:
                if sm < 75:
                    continue
                for fp32_acc in (False, True):
                    with self.subTest(sm=sm, fp32_acc=fp32_acc):
                        src.write_bytes(build_mma_ptx(sm, fp32_acc).rstrip(b"\x00"))
                        result = subprocess.run(
                            ["ptxas", f"-arch=sm_{sm}", src, "-o", Path(tmp) / "bench.cubin"],
                            capture_output=True, text=True, check=False, timeout=PTXAS_TIMEOUT,
                        )
                        self.assertEqual(result.returncode, 0, result.stderr)
