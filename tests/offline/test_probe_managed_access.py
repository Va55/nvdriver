# SPDX-License-Identifier: MIT
"""Host buffers only. No CUDA library or GPU is needed."""
from contextlib import redirect_stderr
import ctypes as C
import io
import itertools
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))

import probe_managed_access as probe


class HostCuda(probe.cuda.Cuda):
    """Queue operations until the real benchmark helper requests a sync."""

    def __init__(self, fault=None):
        self.ordinal, self.pci_bdf = 0, None
        self.fault = fault
        self.pending = None
        self.events = []
        self.buffer = C.create_string_buffer(probe.SIZE + 1)
        self.ptr = C.addressof(self.buffer) + 1

    def get(self, kind, name, *args):
        self.events.append(name)
        if name == "cuMemAllocManaged":
            assert args == (probe.SIZE, probe.cuda.MEM_ATTACH_GLOBAL)
            return self.ptr
        if name == "cuDeviceGetCount":
            return 2 if self.fault == "multi" else 1
        return {"cuDeviceGet": 0, "cuCtxCreate_v2": 42, "cuDriverGetVersion": 13000,
                "cuDeviceGetAttribute": 8}[name]

    def kernel(self, stack, name):
        assert name == "touch"
        return name

    def launch(self, kernel, count, first, stride):
        assert not self.pending and count % 128 == 0
        assert self.ptr <= first.value <= first.value + (count - 1) * stride.value < self.ptr + probe.SIZE

        def write():
            if stride.value == 1:
                C.memset(first.value, 0x39, count)
            else:
                for i in range(count):
                    C.c_ubyte.from_address(first.value + stride.value * i).value = 0x39
            if self.fault == "miss":
                C.c_ubyte.from_address(first.value).value = 0
            if self.fault == "overrun":
                self.buffer[1] = 0
        self.pending = write

    def __call__(self, name, *args):
        self.events.append(name)
        if name == "cuCtxSynchronize":
            if self.fault == "sync":
                raise probe.cuda.CudaError(name, 700)
            self.pending()
            self.pending = None
        elif name == "cuMemcpyDtoH_v2":
            assert not self.pending
            self.pending = lambda: None if self.fault == "skip_copy" else C.memmove(*args)
        elif name in ("cuMemFree_v2", "cuCtxDestroy_v2"):
            assert not self.pending
        else:
            assert name == "cuInit"


class ManagedAccessTest(unittest.TestCase):
    def test_bounds_and_matching_work_even_with_unaligned_bases(self):
        for ptr in (0, 1, probe.PAGE - 1, probe.WINDOW - probe.PAGE, probe.WINDOW - 1):
            for pattern in probe.PATTERNS:
                offset, count, stride = probe.managed_layout(ptr, pattern)
                last = offset + stride * (count - 1)
                self.assertGreaterEqual(offset, probe.PAGE)
                self.assertLess(last, probe.SIZE - probe.PAGE)
                self.assertGreater((ptr + last) // probe.WINDOW, (ptr + offset) // probe.WINDOW)
                if pattern == "packed":
                    self.assertEqual((ptr + offset + 512) % probe.WINDOW, 0)
                else:
                    self.assertEqual((ptr + offset) % probe.PAGE, 0)
                self.assertEqual(count, 4 * 1024 * 1024 if pattern == "dense" else 1024)
                self.assertEqual(stride, 4096 if pattern == "strided" else 1)

    def test_timed_host_emulation_checks_both_readers_and_discards_warmups(self):
        cu = HostCuda()
        # Distinct intervals catch timing labels being accidentally swapped.
        clock = itertools.accumulate(itertools.cycle((0, 1000, 0, 2000, 0, 3000, 0, 4000, 0, 5000)))
        with patch.object(probe.time, "perf_counter_ns", side_effect=clock):
            report = probe.managed_access(cu, 1)
        self.assertEqual(cu.events.count("cuMemAllocManaged"), 12)
        self.assertEqual(cu.events.count("cuMemFree_v2"), 12)
        self.assertEqual(cu.events.count("cuMemcpyDtoH_v2"), 6)
        self.assertEqual(cu.events.count("cuCtxDestroy_v2"), 1)
        self.assertEqual(report["verified_bytes_per_readback"], probe.SIZE)
        rows = report["samples"]
        self.assertEqual([(r["pattern"], r["reader"]) for r in rows],
                         list(itertools.product(probe.PATTERNS, probe.READERS)))
        for row in rows:
            self.assertEqual(row["repetition"], 1)
            keys = ("allocate_us", "cpu_first_write_us", "gpu_write_sync_us", "readback_us", "free_us")
            self.assertEqual([row[key] for key in keys], [1, 2, 3, 4, 5])
            self.assertEqual(row["cpu_first_write_GBps"], probe.SIZE / 2000)
            self.assertEqual(row["gpu_logical_GBps"], row["gpu_write_bytes"] / 3000)
            self.assertEqual(row["readback_GBps"], probe.SIZE / 4000)

    def test_failed_warmup_is_fatal_and_releases_quiescent_allocation(self):
        for fault, allocations in (("miss", 1), ("overrun", 1), ("skip_copy", 2)):
            cu = HostCuda(fault)
            with self.subTest(fault=fault):
                with self.assertRaisesRegex(probe.cuda.ProbeError, "incorrect_data"):
                    probe.managed_access(cu, 1)
                self.assertEqual(cu.events.count("cuMemAllocManaged"), allocations)
                self.assertEqual(cu.events[-2:], ["cuMemFree_v2", "cuCtxDestroy_v2"])

    def test_failed_drain_disarms_release(self):
        cu = HostCuda("sync")
        with self.assertRaisesRegex(probe.cuda.ProbeError, "cuda_drain_failed"):
            probe.managed_access(cu, 1)
        self.assertNotIn("cuMemFree_v2", cu.events)
        self.assertNotIn("cuCtxDestroy_v2", cu.events)

    def test_opt_in_and_bounds_before_cuda(self):
        cases = (
            ([], "the following arguments are required: --run"),
            (["--run", "--repetitions", "0"], "argument --repetitions: invalid choice"),
            (["--run", "--repetitions", "6"], "argument --repetitions: invalid choice"),
        )
        for argv, message in cases:
            with (
                self.subTest(argv=argv),
                patch.object(probe.cuda, "Cuda") as ctor,
                redirect_stderr(io.StringIO()) as stderr,
            ):
                with self.assertRaises(SystemExit) as exc:
                    probe.main(argv)
                self.assertEqual(exc.exception.code, 2)
                self.assertIn(message, stderr.getvalue())
                ctor.assert_not_called()
        cu = HostCuda("multi")
        with self.assertRaisesRegex(probe.cuda.ProbeError, "expected_one_visible_gpu"):
            probe.managed_access(cu, 1)
        self.assertNotIn("cuCtxCreate_v2", cu.events)


if __name__ == "__main__":
    unittest.main()
