"""Verify CUDA workload grouping with synthetic library availability."""
import contextlib
import importlib.util
import io
from pathlib import Path
import unittest
from unittest.mock import Mock, patch

SCRIPT = Path(__file__).resolve().parents[2] / "tools/vm/cuda12_workload_matrix.py"
SPEC = importlib.util.spec_from_file_location("cuda12_workload_matrix", SCRIPT)
MATRIX = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MATRIX)


class CudaWorkloadAvailabilityTests(unittest.TestCase):
    def run_matrix(self, available):
        def find_lib(names):
            if names[0] not in available:
                raise RuntimeError(f"unavailable {names[0]}")
            return available[names[0]]

        output = io.StringIO()
        with (
            patch.object(MATRIX, "_find_lib", side_effect=find_lib),
            patch.object(MATRIX.multiprocessing, "get_context") as process_context,
            contextlib.redirect_stdout(output),
        ):
            status = MATRIX.main()
        process_context.assert_not_called()
        return status, output.getvalue().splitlines()

    def test_missing_blas_libraries_only_block_dependent_workloads(self):
        runtime = Mock()
        runtime.cudaSetDevice.return_value = 0
        runtime.cudaStreamCreate.return_value = 0
        runtime.cudaStreamDestroy.return_value = 0
        runtime.cudaMallocAsync.__name__ = "cudaMallocAsync"
        runtime.cudaMallocAsync.return_value = 17
        status, lines = self.run_matrix({"libcudart.so.12": runtime})
        self.assertEqual(status, 1)
        self.assertIn("WORKLOAD_FAIL cublas_f32_fp16_bf16_tc cublas: unavailable libcublas.so.12", lines)
        self.assertIn("WORKLOAD_FAIL cublaslt_matmul cublaslt: unavailable libcublasLt.so.12", lines)
        self.assertIn("WORKLOAD_FAIL cuda_vmm driver: unavailable libcuda.so.1", lines)
        self.assertIn("WORKLOAD_FAIL cuda_malloc_async cudaMallocAsync=17", lines)
        runtime.cudaMallocAsync.assert_called_once()

    def test_missing_runtime_has_named_failures_and_a_nonzero_matrix_status(self):
        status, lines = self.run_matrix({})
        self.assertEqual(status, 1)
        failures = [line for line in lines if line.startswith("WORKLOAD_FAIL ")]
        self.assertEqual(len(failures), 10)
        self.assertEqual(len({line.split()[1] for line in failures}), 10)
        self.assertTrue(all("runtime: unavailable libcudart.so.12" in line for line in failures))
        self.assertIn("WORKLOAD_PASS ggml_cuda_and_nvml ggml_cuda=skipped nvml=skipped", lines)
        self.assertEqual(lines[-1], "CUDA12_MATRIX_FAIL count=10")
