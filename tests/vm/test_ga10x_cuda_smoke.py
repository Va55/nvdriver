"""Check GA10x smoke verdicts with CPU-only CUDA replies."""

import contextlib
import ctypes
import io
from pathlib import Path
import queue
import sys
import threading
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from tools.vm import ga10x_cuda_smoke as smoke


class StopAfterWorkload(Exception):
    pass


class VectorCuda:
    def __init__(self, corrupt=None, elapsed=0.25):
        self.inputs = []
        self.corrupt = corrupt
        self.elapsed = elapsed

    def __getattr__(self, name):
        if name.startswith("cu"):
            return lambda *args: 0
        raise AttributeError(name)

    def cuMemAlloc_v2(self, address, size):
        if size == 4:  # The atomic test starts here.
            raise StopAfterWorkload
        return 0

    def cuMemcpyHtoDAsync_v2(self, device, host, size, stream):
        self.inputs.append(host)
        return 0

    def cuMemcpyDtoHAsync_v2(self, host, device, size, stream):
        a, b = self.inputs
        for i in range(len(host)):
            host[i] = a[i] + b[i]
        if self.corrupt is not None:
            index, value = self.corrupt
            host[index] = value
        return 0

    def cuEventElapsedTime(self, output, start, end):
        ctypes.cast(output, ctypes.POINTER(ctypes.c_float))[0] = self.elapsed
        return 0


class VectorSmokeTests(unittest.TestCase):
    def run_vector(self, **kwargs):
        output = io.StringIO()
        with patch.object(smoke, "load_cuda", return_value=VectorCuda(**kwargs)), contextlib.redirect_stdout(output):
            try:
                smoke.main()
            except StopAfterWorkload:
                return output.getvalue()

    def test_correct_readback_reaches_atomic_test(self):
        self.assertIn("VEC_ADD_D2D_EVENT: OK elapsed_ms=0.250", self.run_vector())
        self.assertIn("VEC_ADD_D2D_EVENT: OK elapsed_ms=0.000", self.run_vector(elapsed=0.0))

    def test_corruption_at_vector_endpoints_and_interior(self):
        for index, value in ((0, -1), (8192, float("nan")), (32768, -1), (65534, float("inf")), (65535, -1)):
            with self.subTest(index=index), self.assertRaisesRegex(RuntimeError, f"vec_add mismatch at {index}:"):
                self.run_vector(corrupt=(index, value))

    def test_invalid_event_time(self):
        for elapsed in (-1.0, float("inf"), float("nan")):
            with self.subTest(elapsed=elapsed), self.assertRaisesRegex(RuntimeError, "elapsed"):
                self.run_vector(elapsed=elapsed)


class VmmCuda(VectorCuda):
    """Run through the VMM verdict with host buffers and a synthetic VA above 4 GiB."""

    base = 1 << 36

    def __init__(self, gran, corrupt=None, alias=False, failures=()):
        super().__init__()
        self.gran = gran
        self.corrupt_byte = corrupt
        self.alias = alias
        self.host = []
        self.sums = iter((16384, 2048))
        self.failures = failures
        self.cleanup = []
        self.written = self.read = 0

    def cuMemAlloc_v2(self, *args):
        return 0

    def cuMemHostAlloc(self, address, size, flags):
        self.host.append(ctypes.create_string_buffer(size))
        address._obj.value = ctypes.addressof(self.host[-1])
        return 0

    cuMemAllocManaged = cuMemHostAlloc

    def cuMemcpyDtoHAsync_v2(self, host, device, size, stream):
        if self.host:
            ctypes.memmove(host, self.inputs[-1], size)
            return 0
        return super().cuMemcpyDtoHAsync_v2(host, device, size, stream)

    def cuLaunchKernel(self, *args):
        if len(self.host) == 3:
            ctypes.c_uint32.from_buffer(self.host[-1]).value = 1024
        return 0

    def cuMemGetAllocationGranularity(self, out, *args):
        out._obj.value = self.gran
        return 0

    def cuMemAddressReserve(self, address, size, *args):
        self.memory = bytearray(size.value)
        address._obj.value = self.base
        return 0

    def cuMemcpyHtoD_v2(self, device, host, size):
        if size == 4:  # Zeroing the atomic and graph counters.
            return 0
        offset = device.value - self.base
        if "vmm_H2D" in self.failures:
            return 701
        self.written += size
        memoryview(self.memory)[offset:offset + size] = ctypes.string_at(host, size)
        if self.alias and offset + size == len(self.memory):
            self.memory[:4096] = self.memory[-4096:]
        return 0

    def cuMemcpyDtoH_v2(self, host, device, size):
        if size == 4:
            host._obj.value = next(self.sums)
            return 0
        offset = device.value - self.base
        if "vmm_D2H" in self.failures:
            return 702
        self.read += size
        data = self.memory[offset:offset + size]
        if len(data) != size:
            raise AssertionError("read outside the mapping")
        if self.corrupt_byte is not None and offset <= self.corrupt_byte < offset + size:
            data[self.corrupt_byte - offset] ^= 1
        ctypes.memmove(host, bytes(data), size)
        return 0

    def _release(self, name):
        self.cleanup.append(name)
        return 703 if name in self.failures else 0

    def cuMemUnmap(self, *args):
        return self._release("cuMemUnmap")

    def cuMemRelease(self, *args):
        return self._release("cuMemRelease")

    def cuMemAddressFree(self, *args):
        return self._release("cuMemAddressFree")


class VmmSmokeTests(unittest.TestCase):
    teardown = ["cuMemUnmap", "cuMemRelease", "cuMemAddressFree"]

    def run_vmm(self, cuda):
        with patch.object(smoke, "load_cuda", return_value=cuda), contextlib.redirect_stdout(io.StringIO()) as out, \
             patch.object(smoke.mp, "get_context", side_effect=StopAfterWorkload):
            with self.assertRaises(StopAfterWorkload):  # Do not start the multiprocess workload.
                smoke.main()
        return out.getvalue()

    def test_roundtrip_uses_at_least_two_mib(self):
        for gran in (65536, 2 << 20, 4 << 20):
            with self.subTest(gran=gran):
                cuda = VmmCuda(gran)
                self.assertIn(f"CUDA_VMM: OK gran_kib={gran >> 10}", self.run_vmm(cuda))
                self.assertEqual(cuda.cleanup, self.teardown)
                self.assertEqual(len(cuda.memory), max(2 << 20, gran))
                self.assertEqual(cuda.written, len(cuda.memory))
                self.assertEqual(cuda.read, len(cuda.memory))
                self.assertNotEqual(cuda.memory[:4096], cuda.memory[-4096:])

    def test_damaged_vmm_pages_report_the_exact_byte(self):
        for offset in (4096, 1 << 20, (4 << 20) - 1):
            with self.subTest(offset=offset):
                cuda = VmmCuda(4 << 20, corrupt=offset)
                with self.assertRaisesRegex(RuntimeError, f"^VMM roundtrip mismatch at byte {offset}$"):
                    self.run_vmm(cuda)
                self.assertEqual(cuda.cleanup, self.teardown)

    def test_overlapping_vmm_pages(self):
        cuda = VmmCuda(4 << 20, alias=True)
        with self.assertRaisesRegex(RuntimeError, "VMM roundtrip mismatch"):
            self.run_vmm(cuda)
        self.assertEqual(cuda.cleanup, self.teardown)

    def test_setup_failure_only_releases_acquired_resources(self):
        for name, calls in (("cuMemCreate", []), ("cuMemAddressReserve", ["cuMemRelease"]),
                            ("cuMemMap", self.teardown[1:]), ("cuMemSetAccess", self.teardown)):
            cuda = VmmCuda(65536)
            with self.subTest(name=name), patch.object(cuda, name, return_value=700):
                with self.assertRaisesRegex(RuntimeError, f"^{name} failed with CUresult=700$"):
                    self.run_vmm(cuda)
                self.assertEqual(cuda.cleanup, calls)

    def test_transfer_error_survives_cleanup_errors(self):
        for name, code in (("vmm_H2D", 701), ("vmm_D2H", 702)):
            with self.subTest(name=name):
                cuda = VmmCuda(65536, failures=[name, *self.teardown])
                with self.assertRaisesRegex(RuntimeError, f"^{name} failed with CUresult={code}$"):
                    self.run_vmm(cuda)
                self.assertEqual(cuda.cleanup, self.teardown)

    def test_cleanup_attempts_every_step_and_reports_the_first_error(self):
        for i, name in enumerate(self.teardown):
            with self.subTest(name=name):
                cuda = VmmCuda(65536, failures=self.teardown[i:])
                with self.assertRaisesRegex(RuntimeError, f"^{name} failed with CUresult=703$"):
                    self.run_vmm(cuda)
                self.assertEqual(cuda.cleanup, self.teardown)


class ConcurrentSmokeTests(unittest.TestCase):
    def test_missing_worker_reply_reports_timeout_after_cleanup(self):
        with patch.object(smoke, "load_cuda", return_value=VmmCuda(65536)), \
             contextlib.redirect_stdout(io.StringIO()), patch.object(smoke.mp, "get_context") as get_context:
            ctx = get_context.return_value
            replies = ctx.Queue.return_value
            replies.get.side_effect = [(2, "OK"), queue.Empty]
            worker = ctx.Process.return_value
            worker.is_alive.return_value = False
            with self.assertRaisesRegex(RuntimeError, r"MULTIPROC_2X: timed out .* \(1/2 received\)"):
                smoke.main()
            self.assertEqual(worker.join.call_count, 2)
            replies.close.assert_called_once_with()
            replies.cancel_join_thread.assert_called_once_with()

    def test_both_contexts_live_through_both_submissions(self):
        # A ready kernel on the first worker must not be enough. Delay the
        # second worker at both setup and submission to test both joins.
        calls = queue.Queue()
        answers = queue.Queue()
        permit_setup = threading.Event()
        permit_launch = threading.Event()
        gate = threading.Barrier(2, timeout=5)

        class WorkerCuda(VectorCuda):
            def cuMemAlloc_v2(self, *args):
                return 0

            def cuMemcpyHtoD_v2(self, *args):
                if threading.current_thread().name == "second":
                    if not permit_setup.wait(5):
                        raise TimeoutError("setup")
                else:
                    calls.put("ready")
                return 0

            def cuLaunchKernel(self, *args):
                if threading.current_thread().name == "second":
                    if not permit_launch.wait(5):
                        raise TimeoutError("launch")
                else:
                    calls.put("launched")
                return 0

            def cuMemcpyDtoH_v2(self, dest, *args):
                ctypes.cast(dest, ctypes.POINTER(ctypes.c_uint32))[0] = 4096
                return 0

            def cuCtxDestroy_v2(self, ctx):
                calls.put("destroy")
                return 0

        threads = [threading.Thread(name=name, target=smoke._worker, args=(i, answers, gate))
                   for i, name in enumerate(("first", "second"), 1)]
        with patch.object(smoke, "load_cuda", return_value=WorkerCuda()):
            try:
                for t in threads:
                    t.start()
                self.assertEqual(calls.get(timeout=5), "ready")
                with self.assertRaises(queue.Empty):
                    calls.get(timeout=0.1)
                permit_setup.set()
                self.assertEqual(calls.get(timeout=5), "launched")
                with self.assertRaises(queue.Empty):
                    calls.get(timeout=0.1)
            finally:
                permit_setup.set()
                permit_launch.set()
                for t in threads:
                    t.join(6)
                    self.assertFalse(t.is_alive())
        self.assertEqual(sorted(answers.get_nowait() for _ in threads), [(1, "OK"), (2, "OK")])
        self.assertEqual([calls.get_nowait() for _ in threads], ["destroy", "destroy"])

    def test_setup_failure_breaks_the_other_workers_wait(self):
        replies = queue.Queue()
        gate = threading.Barrier(2, timeout=5)
        with patch.object(smoke, "load_cuda") as lib:
            lib.return_value.cuInit.return_value = 101
            smoke._worker(1, replies, gate)
            self.assertTrue(gate.broken)
            self.assertEqual(replies.get_nowait(), (1, "ERR:cuInit failed with CUresult=101"))


class SmokeTraceTests(unittest.TestCase):
    def test_default_is_silent_and_preserves_library(self):
        with patch.dict(smoke.os.environ, {"GA10X_SMOKE_TRACE": "0"}), \
             patch.object(smoke.ctypes, "CDLL") as lib, patch.object(smoke.os, "write") as write:
            self.assertIs(smoke.load_cuda(), lib.return_value)
            smoke._trace("parent cleanup")
            write.assert_not_called()

    def test_worker_records_failing_call_before_reporting_error(self):
        from queue import Queue
        replies = Queue()
        with patch.dict(smoke.os.environ, {"GA10X_SMOKE_TRACE": "1"}), \
             patch.object(smoke.ctypes, "CDLL") as lib, patch.object(smoke.os, "write") as write:
            lib.return_value.cuInit.return_value = 101
            smoke._worker(2, replies)
            self.assertEqual(replies.get_nowait(), (2, "ERR:cuInit failed with CUresult=101"))
            lib.return_value.cuInit.assert_called_once_with(0)
            events = []
            for call in write.call_args_list:
                fd, line = call.args
                self.assertEqual(fd, 2)
                prefix, event = line.decode().split(f" pid={smoke.os.getpid()} ")
                self.assertRegex(prefix, r"^GA10X_TRACE ns=\d+$")
                events.append(event)
            self.assertEqual(events, ["worker=2 begin\n", "enter cuInit\n",
                                      "leave cuInit rc=101\n", "worker=2 error\n"])

    def test_closed_trace_sink_does_not_prevent_teardown(self):
        with patch.dict(smoke.os.environ, {"GA10X_SMOKE_TRACE": "1"}), \
             patch.object(smoke.ctypes, "CDLL") as lib, patch.object(smoke.os, "write", side_effect=BrokenPipeError):
            lib.return_value.cuCtxDestroy_v2.return_value = 201
            self.assertEqual(smoke.load_cuda().cuCtxDestroy_v2(None), 201)
            lib.return_value.cuCtxDestroy_v2.assert_called_once_with(None)

    def test_interrupted_teardown_has_no_return_marker(self):
        with patch.dict(smoke.os.environ, {"GA10X_SMOKE_TRACE": "1"}), \
             patch.object(smoke.ctypes, "CDLL") as lib, patch.object(smoke.os, "write") as write:
            lib.return_value.cuCtxDestroy_v2.side_effect = InterruptedError
            with self.assertRaises(InterruptedError):
                smoke.load_cuda().cuCtxDestroy_v2(None)
            write.assert_called_once()
            self.assertTrue(write.call_args.args[1].endswith(b" enter cuCtxDestroy_v2\n"))


if __name__ == "__main__":
    unittest.main()
