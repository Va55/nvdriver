"""Exercise CUDA matrix verdicts in both Python modes with CPU-only libraries."""

import contextlib
import ctypes
import io
import math
from pathlib import Path
from queue import Queue
import types
import unittest
from unittest.mock import Mock, patch

SCRIPT = Path(__file__).resolve().parents[2] / "tools/vm/cuda12_workload_matrix.py"


class FakeLibrary:
    def __init__(self, status=0, product=0.0, bad_word=None):
        self.status = status
        self.product = product
        self.bad_word = bad_word
        self.calls = []

    def __getattr__(self, name):
        def call(*args):
            self.calls.append(name)
            if name == "cudaMemcpy" and args[-1] == 2:
                args[0][:] = [self.product] * len(args[0])
                if self.bad_word is not None:
                    args[0][len(args[0]) // 2] = self.bad_word
            return self.status

        call.__name__ = name
        return call


class PitchedRuntime(FakeLibrary):
    def __init__(self, copy_mode):
        super().__init__(status=37)
        self.copy_mode = copy_mode
        self.buffers = {}

    def cudaMalloc(self, out, size):
        buf = ctypes.create_string_buffer(size)
        addr = ctypes.addressof(buf)
        self.buffers[addr] = buf
        out._obj.value = addr
        return 0

    def cudaMallocPitch(self, out, pitch, width, height):
        pitch._obj.value = (width + 127) // 128 * 128
        return self.cudaMalloc(out, pitch._obj.value * height)

    def cudaMemcpy2D(self, dst, dpitch, src, spitch, width, height, kind):
        dpitch = getattr(dpitch, "value", dpitch)
        spitch = getattr(spitch, "value", spitch)
        if self.copy_mode == "flat":
            dpitch = spitch = width
        if self.copy_mode == "packed_device":
            if kind == 1:
                dpitch = width
            else:
                spitch = width
        dst_addr = ctypes.cast(dst, ctypes.c_void_p).value
        src_addr = ctypes.cast(src, ctypes.c_void_p).value
        for row in range(height):
            ctypes.memmove(dst_addr + row * dpitch, src_addr + row * spitch, width)
            if self.copy_mode == f"overwrite_padding_{kind}" and dpitch > width:
                ctypes.memset(dst_addr + row * dpitch + width, 0x55, 1)
        return 0

    def cudaMemcpy(self, dst, src, size, kind):
        ctypes.memmove(dst, src, size)
        return 0

    def cudaMemset(self, ptr, value, size):
        ctypes.memset(ptr, value, size)
        return 0

    def cudaFree(self, ptr):
        del self.buffers[ptr.value]
        return 0

    def cudaHostGetDevicePointer(self, out, host, flags):
        out._obj.value = ctypes.addressof(host)
        return 0

    def cudaSetDevice(self, device):
        return 0

    def cudaHostRegister(self, host, size, flags):
        return 0

    def cudaHostUnregister(self, host):
        return 0


def load_matrix(optimization):
    module = types.ModuleType("cuda12_workload_matrix")
    exec(compile(SCRIPT.read_bytes(), str(SCRIPT), "exec", optimize=optimization), module.__dict__)
    return module


class CudaResultCheckTests(unittest.TestCase):
    def test_gemm_strict_tolerance_and_maximum_error(self):
        tolerance = 0.125
        inside = math.nextafter(tolerance, 0.0)
        outside = math.nextafter(tolerance, math.inf)
        for optimization in (0, 1):
            check = load_matrix(optimization)._check_gemm
            expected_at = [2.0, 0.0, 4.0].__getitem__
            self.assertEqual(check("GEMM", [2.0, -inside, 4.0625], expected_at, tolerance), inside)
            for value in (tolerance, outside, math.inf, math.nan):
                with self.subTest(optimization=optimization, value=value):
                    with self.assertRaisesRegex(AssertionError, r"GEMM C\[1\]"):
                        check("GEMM", [2.0, value, 4.0], expected_at, tolerance)

    def test_copy_checks_interior_of_ramp_and_fill(self):
        for optimization in (0, 1):
            check = load_matrix(optimization)._check_copy
            for step in (0, 1):
                with self.subTest(optimization=optimization, step=step):
                    output = [0xAB, 0xAB + step, 0xAB + 2 * step]
                    check("copy", output, 0xAB, step=step)
                    output[1] = 0
                    with self.assertRaisesRegex(AssertionError, r"copy\[1\]=0x0, expected 0x[a-f0-9]+"):
                        check("copy", output, 0xAB, step=step)


class CudaMatrixTests(unittest.TestCase):
    def setUp(self):
        loader = patch("ctypes.CDLL")
        self.load_library = loader.start()
        self.addCleanup(loader.stop)

    def test_pitched_copy_exercises_distinct_host_and_device_strides(self):
        for optimization in (0, 1):
            for mode in ("strided", "flat", "packed_device", "overwrite_padding_1", "overwrite_padding_2"):
                with self.subTest(optimization=optimization, mode=mode):
                    lib = PitchedRuntime(mode)
                    matrix = load_matrix(optimization)
                    output = io.StringIO()
                    with (
                        patch.object(matrix, "_find_lib", return_value=lib),
                        patch.object(matrix.multiprocessing, "get_context"),
                        contextlib.redirect_stdout(output),
                    ):
                        matrix.main()
                    verdict = "PASS" if mode == "strided" else "FAIL"
                    self.assertIn(f"WORKLOAD_{verdict} memcpy2d_and_host_register", output.getvalue())
                    self.assertFalse(lib.buffers)

    def test_linear_transfers_reject_interior_corruption(self):
        for optimization in (0, 1):
            for corrupt in (False, True):
                with self.subTest(optimization=optimization, corrupt=corrupt):
                    matrix = load_matrix(optimization)
                    lib = PitchedRuntime("strided")

                    def copy(dst, src, size, kind, *stream, _corrupt=corrupt):
                        ctypes.memmove(dst, src, size)
                        if _corrupt and kind == 2 and dst._type_ is not ctypes.c_char:
                            dst[len(dst) // 2] ^= 1
                        return 0

                    lib.cudaMemcpy = lib.cudaMemcpyAsync = copy
                    lib.cudaMallocHost = lib.cudaMalloc
                    lib.cudaFreeHost = lib.cudaFree
                    lib.cudaMallocAsync = lambda out, size, s, _lib=lib: _lib.cudaMalloc(out, size)
                    lib.cudaFreeAsync = lambda ptr, s, _lib=lib: _lib.cudaFree(ptr)
                    lib.cudaMemsetAsync = lambda ptr, val, size, s, _lib=lib: _lib.cudaMemset(ptr, val, size)
                    for name in ("cudaStreamCreate", "cudaStreamWaitEvent", "cudaStreamSynchronize",
                                 "cudaEventCreate", "cudaEventRecord", "cudaEventSynchronize",
                                 "cudaEventElapsedTime"):
                        setattr(lib, name, Mock(return_value=0))
                    output = io.StringIO()
                    with (
                        patch.object(matrix, "_find_lib", return_value=lib),
                        patch.object(matrix.multiprocessing, "get_context"),
                        contextlib.redirect_stdout(output),
                    ):
                        matrix.main()
                    for name, index in (("streams_events_pinned", 2048), ("cuda_malloc_async", 2048),
                                        ("memcpy2d_and_host_register", 512)):
                        if corrupt:
                            self.assertRegex(output.getvalue(), rf"WORKLOAD_FAIL {name} .*\[{index}\]")
                        else:
                            self.assertIn(f"WORKLOAD_PASS {name} ", output.getvalue())
                    self.assertFalse(lib.buffers)

    def test_vmm_and_ipc_parent_check_the_whole_reply(self):
        for optimization in (0, 1):
            for corrupt in (False, True):
                with self.subTest(optimization=optimization, corrupt=corrupt):
                    matrix = load_matrix(optimization)
                    rt = FakeLibrary(status=37)
                    rt.cudaSetDevice = lambda device: 0
                    cu = FakeLibrary()
                    replies = iter((0xCAFE0000, 0xFEED0000))

                    def granularity(out, prop, flags):
                        out._obj.value = 65536
                        return 0

                    def download(dst, ptr, size, *, _replies=replies, _corrupt=corrupt):
                        self.assertEqual(size, ctypes.sizeof(dst))
                        base = next(_replies)
                        dst[:] = [base + i for i in range(len(dst))]
                        if _corrupt:
                            dst[513] ^= 1
                        return 0

                    cu.cuMemGetAllocationGranularity = granularity
                    cu.cuMemcpyDtoH_v2 = download
                    processes = Mock()
                    processes.Process.return_value.is_alive.return_value = False
                    processes.Process.return_value.exitcode = 0
                    processes.Queue.return_value.get.return_value = ("OK", "mem_and_event_ipc_ok")
                    output = io.StringIO()

                    def find_lib(names, *, _cu=cu, _rt=rt):
                        return _cu if "libcuda.so.1" in names else _rt

                    with (
                        patch.object(matrix, "_find_lib", side_effect=find_lib),
                        patch.object(matrix.multiprocessing, "get_context", return_value=processes),
                        contextlib.redirect_stdout(output),
                    ):
                        matrix.main()
                    self.assertIn("cuMemUnmap", cu.calls)
                    for name in ("cuda_vmm", "cuda_ipc_mem_and_event"):
                        if corrupt:
                            self.assertRegex(output.getvalue(), rf"WORKLOAD_FAIL {name} .*\[513\]")
                        else:
                            self.assertIn(f"WORKLOAD_PASS {name} ", output.getvalue())

    def test_transfer_failures_unwind_before_the_next_case(self):
        for optimization in (0, 1):
            matrix = load_matrix(optimization)

            def run(rt, cu=None, *, _matrix=matrix):
                report = io.StringIO()

                def find_lib(names):
                    return cu if cu and "libcuda.so.1" in names else rt

                with (
                    patch.object(_matrix, "_find_lib", side_effect=find_lib),
                    patch.object(_matrix.multiprocessing, "get_context"),
                    contextlib.redirect_stdout(report),
                ):
                    _matrix.main()
                return report.getvalue()

            for phase in ("stream", "async", "lookup", "registered_copy"):
                with self.subTest(optimization=optimization, phase=phase):
                    rt = PitchedRuntime("strided")
                    rt.cudaMallocHost = rt.cudaMalloc
                    rt.cudaMallocAsync = lambda out, size, stream, _rt=rt: _rt.cudaMalloc(out, size)
                    rt.cudaFreeHost = rt.cudaFree
                    rt.cudaFreeAsync = Mock(side_effect=lambda ptr, stream, _rt=rt: _rt.cudaFree(ptr))
                    rt.cudaStreamCreate = Mock(return_value=0)
                    rt.cudaEventCreate = Mock(return_value=0)
                    rt.cudaStreamSynchronize = Mock(return_value=0)
                    rt.cudaStreamDestroy = Mock(return_value=0)
                    rt.cudaEventDestroy = Mock(return_value=0)
                    rt.cudaHostUnregister = Mock(return_value=0)
                    if phase == "lookup":
                        rt.cudaHostGetDevicePointer = Mock(return_value=37)
                    elif phase == "registered_copy":
                        copy = rt.cudaMemcpy
                        rt.cudaMemcpy = (
                            lambda dst, src, size, kind, _copy=copy: 37 if kind == 3 else _copy(dst, src, size, kind)
                        )

                    output = run(rt)
                    self.assertIn("WORKLOAD_FAIL streams_events_pinned", output)
                    self.assertIn("WORKLOAD_FAIL cuda_malloc_async", output)
                    if phase == "stream":
                        self.assertEqual(rt.cudaEventDestroy.call_count, 2)
                        self.assertEqual(rt.cudaStreamDestroy.call_count, 3)
                    elif phase == "async":
                        rt.cudaFreeAsync.assert_called_once()
                        rt.cudaStreamSynchronize.assert_called()
                    else:
                        self.assertIn("WORKLOAD_FAIL memcpy2d_and_host_register", output)
                        rt.cudaHostUnregister.assert_called_once()
                    self.assertFalse(rt.buffers)

            cleanup = ["cuMemUnmap", "cuMemAddressFree", "cuMemRelease"]
            for failed, expected in (("cuMemCreate", []), ("cuMemAddressReserve", cleanup[2:]),
                                     ("cuMemMap", cleanup[1:]), ("cuMemSetAccess", cleanup),
                                     ("cuMemcpyHtoD_v2", cleanup), ("cuMemUnmap", cleanup)):
                with self.subTest(optimization=optimization, failed=failed):
                    rt = FakeLibrary(status=37)
                    rt.cudaSetDevice = lambda device: 0
                    cu = FakeLibrary()

                    def granularity(out, prop, flags):
                        out._obj.value = 65536
                        return 0

                    def fail(*args, _cu=cu, _failed=failed):
                        _cu.calls.append(_failed)
                        return 37

                    fail.__name__ = failed
                    cu.cuMemGetAllocationGranularity = granularity
                    setattr(cu, failed, fail)
                    output = run(rt, cu)
                    self.assertIn(f"WORKLOAD_FAIL cuda_vmm {failed}=37", output)
                    self.assertEqual([name for name in cu.calls if name in cleanup], expected)

    def test_child_workers_stop_at_failed_cuda_calls(self):
        for optimization in (0, 1):
            with self.subTest(optimization=optimization):
                lib = FakeLibrary(status=37)
                self.load_library.return_value = lib
                matrix = load_matrix(optimization)
                q = Queue()
                matrix._mp_worker(0, q)
                matrix._ipc_child(bytes(64), bytes(64), q)
                self.assertTrue(q.get_nowait()[1].startswith("ERR"))
                self.assertEqual(q.get_nowait()[0], "ERR")
                self.assertEqual(lib.calls, ["cudaSetDevice", "cuInit"])

    def test_cublas_worker_validates_the_copied_product(self):
        for optimization in (0, 1):
            for product in (0.0, 256.0):
                with self.subTest(optimization=optimization, product=product):
                    self.load_library.return_value = FakeLibrary(product=product)
                    matrix = load_matrix(optimization)
                    q = Queue()
                    matrix._mp_worker(0, q)
                    result = q.get_nowait()
                    if product == 256.0:
                        self.assertEqual(result, (0, "OK", 256.0))
                    else:
                        self.assertIn("ERR", result[1])

    def test_matrix_reports_failed_api_calls_and_child_results(self):
        for optimization in (0, 1):
            with self.subTest(optimization=optimization):
                lib = FakeLibrary(status=37)
                lib.cudaSetDevice = lambda device: 0
                matrix = load_matrix(optimization)

                def find_lib(name, *, _lib=lib):
                    if Path(name).name.startswith("libggml"):
                        raise OSError("optional GGML library unavailable")
                    return _lib

                self.load_library.side_effect = find_lib
                processes = Mock()
                processes.Process.return_value.is_alive.return_value = False
                processes.Process.return_value.exitcode = 0
                processes.Queue.return_value.get.return_value = (0, "ERR:worker failed", 0.0)
                output = io.StringIO()
                with (
                    patch.object(matrix.multiprocessing, "get_context", return_value=processes),
                    contextlib.redirect_stdout(output),
                ):
                    self.assertEqual(matrix.main(), 1)
                report = output.getvalue()
                self.assertIn("WORKLOAD_FAIL cuda_malloc_async", report)
                self.assertIn("WORKLOAD_FAIL multiprocess_4x_cublas worker 0: ERR:worker failed", report)
                self.assertIn("WORKLOAD_FAIL ggml_cuda_and_nvml", report)
                self.assertNotIn("WORKLOAD_PASS", report)

    def test_failed_gemm_cases_release_their_allocations_and_descriptors(self):
        matrix = load_matrix(0)
        lib = FakeLibrary()
        self.load_library.return_value = lib
        managed = []

        def malloc_managed(out, size, flags):
            managed.append(ctypes.create_string_buffer(size))
            ctypes.cast(out, ctypes.POINTER(ctypes.c_void_p))[0] = ctypes.addressof(managed[-1])
            return 0

        lib.cudaMallocManaged = malloc_managed
        for name in ("cudaMallocHost", "cudaMallocPitch", "cuInit"):
            fail = Mock(return_value=37)
            fail.__name__ = name
            setattr(lib, name, fail)
        processes = Mock()
        processes.Process.return_value.is_alive.return_value = False
        processes.Process.return_value.exitcode = 0
        processes.Queue.return_value.get.return_value = (0, "ERR", 0.0)
        results = {}

        def record(line, **kwargs):
            if line.startswith("WORKLOAD_"):
                status, name, detail = line.split(" ", 2)
                results[name] = (status, detail, list(lib.calls))
                lib.calls.clear()

        with patch.object(matrix.multiprocessing, "get_context", return_value=processes), patch("builtins.print", record):
            self.assertEqual(matrix.main(), 1)
        for name, releases in (
            ("cublas_f32_fp16_bf16_tc", {"cublasDestroy_v2": 1, "cudaFree": 5}),
            ("cublaslt_matmul", {"cublasLtDestroy": 1, "cublasLtMatrixLayoutDestroy": 3,
                                "cublasLtMatmulDescDestroy": 1, "cudaFree": 3}),
            ("managed_attach_policy_kernel", {"cublasDestroy_v2": 1, "cudaStreamDestroy": 1, "cudaFree": 3}),
        ):
            with self.subTest(name=name):
                status, detail, calls = results[name]
                self.assertEqual(status, "WORKLOAD_FAIL")
                self.assertIn("expected", detail)
                for operation, count in releases.items():
                    self.assertEqual(calls.count(operation), count, operation)

    def test_worker_releases_resources_on_partial_setup_and_validation_error(self):
        for fail_allocation in (False, True):
            with self.subTest(fail_allocation=fail_allocation):
                lib = FakeLibrary(product=255.0)
                if fail_allocation:
                    lib.cudaMalloc = Mock(side_effect=[0, 37])
                    lib.cudaMalloc.__name__ = "cudaMalloc"
                self.load_library.return_value = lib
                q = Queue()
                load_matrix(0)._mp_worker(0, q)
                self.assertIn("ERR", q.get_nowait()[1])
                self.assertEqual(lib.calls.count("cudaFree"), 1 if fail_allocation else 3)
                self.assertEqual(lib.calls.count("cublasDestroy_v2"), 1)

    def test_worker_rejects_an_interior_wrong_or_nan_result(self):
        for optimization in (0, 1):
            for bad_word in (255.0, float("nan")):
                with self.subTest(optimization=optimization, bad_word=bad_word):
                    self.load_library.return_value = FakeLibrary(product=256.0, bad_word=bad_word)
                    q = Queue()
                    load_matrix(optimization)._mp_worker(0, q)
                    self.assertIn("ERR", q.get_nowait()[1])


class IpcDriver:
    """CPU stand-in for a driver that stages both pageable HtoD transfers."""

    def __init__(self, *, producer_ready=False, fail=None):
        self.fail = fail
        self.calls = []
        self.producer = [0xBEEF0000 + i for i in range(1024)]
        self.pending_input = not producer_ready
        self.memory = self.producer.copy() if producer_ready else [0] * 1024
        self.staged = None

    def __getattr__(self, name):
        def call(*args):
            self.calls.append(name)
            if name == self.fail:
                return 37
            if name in ("cuCtxCreate_v2", "cuIpcOpenMemHandle_v2", "cuIpcOpenEventHandle"):
                args[0]._obj.value = 1
            elif name == "cuEventSynchronize" and self.pending_input:
                self.memory[:] = self.producer
                self.pending_input = False
            elif name == "cuMemcpyDtoH_v2":
                args[0][:] = self.memory
            elif name == "cuMemcpyHtoD_v2":
                self.staged = list(args[1])
            elif name == "cuCtxSynchronize":
                self.memory[:] = self.staged
                self.staged = None
            return 0

        call.__name__ = name
        return call


class CudaIpcOrderTests(unittest.TestCase):
    def run_child(self, driver, optimization):
        matrix = load_matrix(optimization)
        q = Queue()
        with patch.object(matrix, "_find_lib", return_value=driver):
            matrix._ipc_child(bytes(64), bytes(64), q)
        return q.get_nowait()

    def test_round_trip_waits_for_both_pageable_uploads(self):
        for optimization in (0, 1):
            for producer_ready in (False, True):
                with self.subTest(optimization=optimization, producer_ready=producer_ready):
                    driver = IpcDriver(producer_ready=producer_ready)
                    self.assertEqual(self.run_child(driver, optimization), ("OK", "mem_and_event_ipc_ok"))
                    self.assertEqual(driver.memory, [0xFEED0000 + i for i in range(1024)])
                    self.assertLess(
                        driver.calls.index("cuCtxSynchronize"), driver.calls.index("cuIpcCloseMemHandle")
                    )

    def test_corrupt_ipc_input_is_rejected_before_overwrite(self):
        for optimization in (0, 1):
            with self.subTest(optimization=optimization):
                driver = IpcDriver(producer_ready=True)
                driver.memory[511] ^= 1
                status, message = self.run_child(driver, optimization)
                self.assertEqual(status, "ERR")
                self.assertIn("[511]", message)
                self.assertNotIn("cuMemcpyHtoD_v2", driver.calls)
                self.assertIn("cuIpcCloseMemHandle", driver.calls)

    def test_failed_wait_cannot_touch_shared_data_and_releases_imports(self):
        for optimization in (0, 1):
            for fail in ("cuIpcOpenEventHandle", "cuEventSynchronize"):
                with self.subTest(optimization=optimization, fail=fail):
                    driver = IpcDriver(producer_ready=True, fail=fail)
                    self.assertEqual(self.run_child(driver, optimization), ("ERR", f"{fail}=37"))
                    self.assertNotIn("cuMemcpyDtoH_v2", driver.calls)
                    self.assertNotIn("cuMemcpyHtoD_v2", driver.calls)
                    self.assertIn("cuIpcCloseMemHandle", driver.calls)
                    self.assertEqual(
                        driver.calls.count("cuEventDestroy_v2"), int(fail == "cuEventSynchronize")
                    )
                    self.assertEqual(driver.calls[-1], "cuCtxDestroy_v2")

    def test_response_completion_error_reaches_parent(self):
        for optimization in (0, 1):
            with self.subTest(optimization=optimization):
                driver = IpcDriver(producer_ready=True, fail="cuCtxSynchronize")
                self.assertEqual(self.run_child(driver, optimization), ("ERR", "cuCtxSynchronize=37"))
                self.assertIn("cuIpcCloseMemHandle", driver.calls)
                self.assertIn("cuEventDestroy_v2", driver.calls)
                self.assertEqual(driver.calls[-1], "cuCtxDestroy_v2")


if __name__ == "__main__":
    unittest.main()
