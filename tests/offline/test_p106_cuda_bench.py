#!/usr/bin/env python3
"""tests/p106/p106_cuda_bench.py must load a kernel that the GPU takes, also below compute capability 6.1.

A small CUDA stands in for the driver. Like the real one it refuses PTX whose target is newer than the GPU.
"""
from __future__ import annotations

import contextlib
import ctypes
import importlib.util
import io
import json
from pathlib import Path
import re
import types
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("p106_cuda_bench", ROOT / "tests/p106/p106_cuda_bench.py")
bench = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(bench)

CUDA_ERROR_INVALID_PTX = 218


def fake_cuda(cc: tuple[int, int] | None, loaded: list[bytes]) -> types.SimpleNamespace:
    """Device memory is host memory. `cc` None: the attribute query fails."""
    buffers = []

    def number(value) -> int:
        return getattr(value, "value", value)

    def alloc(out, size):
        buffers.append(ctypes.create_string_buffer(size))
        out._obj.value = ctypes.addressof(buffers[-1])
        return 0

    def attribute(out, which, _device):
        if cc is None:
            return 1
        out._obj.value = {75: cc[0], 76: cc[1]}.get(which, 56)
        return 0

    def bus_id(out, _size, _device):
        out.value = b"0000:01:00.0"
        return 0

    def load(_module, ptx):
        loaded.append(ptx)
        target = re.search(rb"^\.target sm_(\d)(\d)$", ptx, re.M)
        return CUDA_ERROR_INVALID_PTX if tuple(map(int, target.groups())) > (cc or (6, 1)) else 0

    def launch(_function, blocks, _y, _z, threads, *_rest):
        count = blocks * threads
        ctypes.memmove(buffers[0], (ctypes.c_float * count)(*[1.0] * count), 4 * count)
        return 0

    def copy(target, source, size):
        ctypes.memmove(number(target), number(source), size)
        return 0

    def to_host(target, source, size):
        ctypes.memmove(target, number(source), size)
        return 0

    def to_device(target, source, size):
        ctypes.memmove(number(target), source, size)
        return 0

    def fill(target, value, size):
        ctypes.memset(number(target), value, size)
        return 0

    calls = {name: (lambda *_args: 0) for name in (
        "cuInit", "cuDeviceGet", "cuDeviceGetName", "cuDeviceGetUuid", "cuDeviceTotalMem_v2", "cuCtxCreate_v2",
        "cuCtxDestroy_v2", "cuCtxSynchronize", "cuMemFree_v2", "cuModuleGetFunction")}
    calls |= {"cuMemAlloc_v2": alloc, "cuDeviceGetAttribute": attribute, "cuDeviceGetPCIBusId": bus_id,
              "cuModuleLoadData": load, "cuLaunchKernel": launch, "cuMemcpyDtoD_v2": copy,
              "cuMemcpyDtoH_v2": to_host, "cuMemcpyHtoD_v2": to_device, "cuMemsetD8_v2": fill}
    return types.SimpleNamespace(**calls)


class P106CudaBenchTests(unittest.TestCase):
    def run_bench(self, cc, *, context_status=0):
        loaded = []
        out = io.StringIO()
        cuda = fake_cuda(cc, loaded)
        cuda.cuCtxCreate_v2 = mock.Mock(return_value=context_status)
        with mock.patch.object(bench, "load_cuda", return_value=cuda), \
                mock.patch.object(bench, "STAGE", "start"), \
                contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
            rc = bench.main(["--size-mib", "1", "--runs", "1", "--blocks", "2", "--threads", "8", "--iters", "1",
                             "--json"])
        return rc, json.loads(out.getvalue().splitlines()[-1]), loaded

    def test_context_creation_failure_is_reported_before_benchmarking(self):
        rc, result, loaded = self.run_bench((6, 1), context_status=999)
        self.assertEqual((rc, result["passed"]), (1, False), result)
        self.assertIn("cuCtxCreate_v2 failed with CUDA status 999", result["error"])
        self.assertFalse(result["d2d_verified"])
        self.assertEqual(loaded, [])

    def test_the_kernel_suits_the_gpu(self):
        for cc, target in (((5, 2), b"sm_52"), ((6, 0), b"sm_60"), ((6, 1), b"sm_61"), ((7, 0), b"sm_61"),
                           ((10, 0), b"sm_61"), (None, b"sm_61")):
            with self.subTest(cc=cc):
                rc, result, loaded = self.run_bench(cc)
                self.assertEqual((rc, result["passed"]), (0, True), result)
                self.assertEqual(loaded, [bench.PTX_FMA_SM61.replace(b"sm_61", target)])


if __name__ == "__main__":
    unittest.main()
