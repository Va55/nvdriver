# SPDX-License-Identifier: MIT
"""CUDA workloads for driver_bench.py. Each runs under a process deadline."""

from contextlib import ExitStack, contextmanager
import ctypes as C
import errno
import fcntl
import mmap
import multiprocessing
import os
import struct
import sys
import time

from cuda_driver_api import CudaError, DEVICE_PTR, HOST_PTR, MEMORY_SIGNATURES, SIZE, bind, call
from cuda_transfer_bench import MIB, drained_scope, verify_device_bytes, verify_host_bytes

UINT = C.c_uint
INT = C.c_int
MAX_DEVICE_ORDINAL = (1 << (8 * C.sizeof(INT) - 1)) - 1
PTR = C.POINTER
PAGE = mmap.PAGESIZE
TRANSFER_BYTES = 32 * MIB
MAPPED_BYTES = 16 * MIB
MANAGED_BYTES = 32 * MIB
LARGE_BYTES = 256 * MIB
SMALL_BYTES = 64 * 1024
OUT_OF_MEMORY = 2
INVALID_VALUE = 1
NOT_SUPPORTED = 801
CTX_BLOCKING_SYNC = 4
CTX_MAP_HOST = 8
COMPUTE_CAPABILITY_MAJOR, COMPUTE_CAPABILITY_MINOR = 75, 76
PAGEABLE_MEMORY_ACCESS = 88
PAGEABLE_MEMORY_ACCESS_USES_HOST_PAGE_TABLES = 100
HOST_ALLOC_DEVICEMAP = 2
MEM_ATTACH_GLOBAL = 1
EVENT_BLOCKING_SYNC = 1
EVENT_DISABLE_TIMING = 2
STREAM_NON_BLOCKING = 1
DMA_BUF_MMAP_SUPPORTED = 152
DMA_BUF_FD = 1
DMA_BUF_PCIE = 1
# Linux _IOW('b', 0, struct dma_buf_sync), with a single __u64 flags field.
DMA_BUF_IOCTL_SYNC = 0x40086200
DMA_BUF_READ, DMA_BUF_WRITE, DMA_BUF_END = 1, 2, 4

SIGNATURES = {
    **MEMORY_SIGNATURES,
    "cuInit": (UINT,),
    "cuDeviceGet": (PTR(INT), INT),
    "cuDeviceGetCount": (PTR(INT),),
    "cuDeviceGetByPCIBusId": (PTR(INT), C.c_char_p),
    "cuDeviceGetName": (HOST_PTR, INT, INT),
    "cuDeviceGetPCIBusId": (HOST_PTR, INT, INT),
    "cuDeviceTotalMem_v2": (PTR(SIZE), INT),
    "cuDriverGetVersion": (PTR(INT),),
    "cuDeviceGetAttribute": (PTR(INT), INT, INT),
    "cuCtxCreate_v2": (PTR(HOST_PTR), UINT, INT),
    "cuCtxDestroy_v2": (HOST_PTR,),
    "cuMemGetInfo_v2": (PTR(SIZE), PTR(SIZE)),
    "cuMemsetD8_v2": (DEVICE_PTR, C.c_ubyte, SIZE),
    "cuMemcpyDtoD_v2": (DEVICE_PTR, DEVICE_PTR, SIZE),
    "cuMemAllocHost_v2": (PTR(HOST_PTR), SIZE),
    "cuMemHostAlloc": (PTR(HOST_PTR), SIZE, UINT),
    "cuMemFreeHost": (HOST_PTR,),
    "cuMemHostRegister_v2": (HOST_PTR, SIZE, UINT),
    "cuMemHostUnregister": (HOST_PTR,),
    "cuMemHostGetDevicePointer_v2": (PTR(DEVICE_PTR), HOST_PTR, UINT),
    "cuMemAllocManaged": (PTR(DEVICE_PTR), SIZE, UINT),
    "cuMemGetHandleForAddressRange": (HOST_PTR, DEVICE_PTR, SIZE, INT, C.c_ulonglong),
    "cuStreamCreate": (PTR(HOST_PTR), UINT),
    "cuStreamDestroy_v2": (HOST_PTR,),
    "cuStreamSynchronize": (HOST_PTR,),
    "cuEventCreate": (PTR(HOST_PTR), UINT),
    "cuEventDestroy_v2": (HOST_PTR,),
    "cuEventRecord": (HOST_PTR, HOST_PTR),
    "cuEventSynchronize": (HOST_PTR,),
    "cuModuleLoadData": (PTR(HOST_PTR), C.c_char_p),
    "cuModuleGetFunction": (PTR(HOST_PTR), HOST_PTR, C.c_char_p),
    "cuModuleUnload": (HOST_PTR,),
    "cuLaunchKernel": (HOST_PTR, UINT, UINT, UINT, UINT, UINT, UINT, UINT,
                       HOST_PTR, PTR(HOST_PTR), PTR(HOST_PTR)),
}

# One thread per item. Every launch uses an exact multiple of its block size.
PTX_INDEX = b"""    mov.u32 block, %ctaid.x;
    mov.u32 width, %ntid.x;
    mov.u32 lane, %tid.x;
    mad.lo.u32 index, block, width, lane;"""

PTX = b"""
.version 4.2
.target sm_50
.address_size 64

.visible .entry empty() { ret; }

.visible .entry copy(.param .u64 dst, .param .u64 src)
{
    .reg .u32 block, width, lane, index, value;
    .reg .u64 d, s, offset;
""" + PTX_INDEX + b"""
    mul.wide.u32 offset, index, 4;
    ld.param.u64 d, [dst];
    ld.param.u64 s, [src];
    add.u64 d, d, offset;
    add.u64 s, s, offset;
    ld.global.u32 value, [s];
    st.global.u32 [d], value;
    ret;
}

.visible .entry touch(.param .u64 ptr, .param .u32 stride)
{
    .reg .u32 block, width, lane, index, step, value;
    .reg .u64 d, offset;
""" + PTX_INDEX + b"""
    ld.param.u32 step, [stride];
    mul.wide.u32 offset, index, step;
    ld.param.u64 d, [ptr];
    add.u64 d, d, offset;
    mov.u32 value, 0x39;
    st.global.u8 [d], value;
    ret;
}

// Each pass depends on the previous contents. The host checks both GPU
// passes together so it never faults a page back between them.
.visible .entry increment(.param .u64 ptr)
{
    .reg .u32 block, width, lane, index, value;
    .reg .u64 d, offset;
""" + PTX_INDEX + b"""
    mul.wide.u32 offset, index, 4;
    ld.param.u64 d, [ptr];
    add.u64 d, d, offset;
    ld.global.u32 value, [d];
    add.u32 value, value, 0x01010101;
    st.global.u32 [d], value;
    ret;
}
"""


class ProbeError(RuntimeError):
    def __init__(self, code, operation, *, cause=None):
        self.code = code
        self.operation = operation
        self.cause = cause
        super().__init__(f"{operation}: {code}")


PROBE_ERRORS = (RuntimeError, OSError, EOFError, ValueError)


def error_record(exc):
    if isinstance(exc, CudaError):
        return {"source": "cuda", "code": exc.status, "operation": exc.operation}
    if isinstance(exc, ProbeError):
        record = {"source": "probe", "code": exc.code, "operation": exc.operation}
        if exc.cause is not None:
            record["cause"] = exc.cause
        return record
    if isinstance(exc, OSError):
        return {"source": "os", "code": exc.errno or "unavailable", "operation": "system call"}
    # Avoid copying raw library/tool error text and paths into reports.
    return {"source": "probe", "code": type(exc).__name__, "operation": "worker"}


def elapsed_us(start):
    return max(time.perf_counter_ns() - start, 1) / 1000


def time_call(function, *args):
    start = time.perf_counter_ns()
    function(*args)
    return elapsed_us(start)


def bandwidth(size, operation, *args):
    return size / (1000 * time_call(operation, *args))


class Cuda:
    def __init__(self, ordinal, pci_bdf, libcuda=None):
        self.libcuda = libcuda
        try:
            self.raw = C.CDLL(libcuda or "libcuda.so.1")
        except OSError as exc:
            raise ProbeError("libcuda_unavailable", f"load {libcuda or 'libcuda.so.1'}") from exc
        self.bound = set()
        self.device = None
        self.ordinal = ordinal
        self.pci_bdf = pci_bdf

    def entry(self, name):
        if name not in self.bound:
            try:
                bind(self.raw, {name: SIGNATURES[name]})
            except AttributeError as exc:
                raise ProbeError("missing_symbol", name) from exc
            self.bound.add(name)
        return getattr(self.raw, name)

    def __call__(self, name, *args):
        call(self.entry(name), *args)

    def get(self, value_type, name, *args):
        value = value_type()
        self(name, C.byref(value), *args)
        if isinstance(value, HOST_PTR) and value.value is None:
            raise ProbeError("null_pointer", name)
        if value_type is DEVICE_PTR and value.value == 0:
            raise ProbeError("null_pointer", name)
        return value.value

    def init(self):
        self("cuInit", 0)
        self.select_device()

    def select_device(self):
        if self.pci_bdf:
            self.device = self.get(INT, "cuDeviceGetByPCIBusId", self.pci_bdf.encode("ascii"))
        else:
            self.device = self.get(INT, "cuDeviceGet", self.ordinal)

    def create(self, flags=CTX_BLOCKING_SYNC):
        return self.get(HOST_PTR, "cuCtxCreate_v2", flags, self.device)

    def alloc(self, size):
        return self.get(DEVICE_PTR, "cuMemAlloc_v2", size)

    def free_vram(self):
        free, total = SIZE(), SIZE()
        self("cuMemGetInfo_v2", C.byref(free), C.byref(total))
        return free.value

    def own(self, stack, release, value):
        stack.callback(self, release, value)
        return value

    @contextmanager
    def context(self, flags=CTX_BLOCKING_SYNC):
        with ExitStack() as stack:
            self.own(stack, "cuCtxDestroy_v2", self.create(flags))
            yield stack

    @contextmanager
    def synchronized(self, *owners, stream=None):
        def drain():
            # The fallback runs while unwinding the failed launch or synchronization.
            primary = sys.exc_info()[1]
            try:
                self("cuCtxSynchronize")
            except PROBE_ERRORS as exc:
                cause = error_record(primary) if isinstance(primary, PROBE_ERRORS) else None
                raise ProbeError("cuda_drain_failed", "cuCtxSynchronize", cause=cause) from exc

        with drained_scope(drain, *owners) as (_, pending):
            pending(True)
            yield
            if stream is None:
                self("cuCtxSynchronize")
            else:
                self("cuStreamSynchronize", stream)
            pending(False)

    def fill(self, ptr, size, value, *owners):
        with self.synchronized(*owners):
            self("cuMemsetD8_v2", ptr, value, size)

    def kernel(self, stack, name):
        module = self.own(stack, "cuModuleUnload", self.get(HOST_PTR, "cuModuleLoadData", PTX))
        return self.get(HOST_PTR, "cuModuleGetFunction", module, name.encode("ascii"))

    def launch(self, kernel, items, *params, stream=None):
        block = 128 if items >= 128 else 1
        pointers = (HOST_PTR * len(params))(*(C.addressof(arg) for arg in params))
        self("cuLaunchKernel", kernel, items // block, 1, 1, block, 1, 1, 0,
             stream, pointers if params else None, None)


def identity(cu):
    name = C.create_string_buffer(256)
    cu("cuDeviceGetName", name, len(name), cu.device)
    info = {"device_name": name.value.decode("utf-8", "replace"),
            "cuda_driver_api": cu.get(INT, "cuDriverGetVersion")}
    bdf = C.create_string_buffer(32)
    try:
        cu("cuDeviceGetPCIBusId", bdf, len(bdf), cu.device)
    except (CudaError, ProbeError):
        info["pci_bdf"] = cu.pci_bdf or None
    else:
        info["pci_bdf"] = bdf.value.decode("ascii", "replace").lower()
    return info


def compute_capability(cu):
    return [cu.get(INT, "cuDeviceGetAttribute", attr, cu.device)
            for attr in (COMPUTE_CAPABILITY_MAJOR, COMPUTE_CAPABILITY_MINOR)]


def benchmark_identity(cu):
    device = identity(cu)
    for key, query in (("compute_capability", lambda: compute_capability(cu)),
                       ("vram_bytes", lambda: cu.get(SIZE, "cuDeviceTotalMem_v2", cu.device))):
        try:
            device[key] = query()
        except (CudaError, ProbeError):
            device[key] = None
    return device


def llm_device(cu, read_free_vram):
    device = identity(cu)
    count = cu.get(INT, "cuDeviceGetCount")
    ordinal = next((index for index in range(count)
                    if cu.get(INT, "cuDeviceGet", index) == cu.device), None)
    if ordinal is None:
        raise ProbeError("gpu_unavailable", "find selected GPU among visible CUDA devices")
    device["ordinal"] = ordinal
    device["compute_capability"] = compute_capability(cu)
    if read_free_vram:
        with cu.context():
            device["free_bytes"] = cu.free_vram()
    return device


def cold_context(cu, reps, trial, arg):
    for name in ("cuInit", "cuDeviceGetByPCIBusId" if cu.pci_bdf else "cuDeviceGet",
                 "cuCtxCreate_v2"):
        cu.entry(name)
    with trial() as sample:
        start = time.perf_counter_ns()
        cu("cuInit", 0)
        sample("init_us", elapsed_us(start))
        cu.select_device()
        with cu.context():
            sample("init_first_context_us", elapsed_us(start))


def context_cycles(cu, reps, trial, arg):
    with cu.context():
        pass
    for _ in range(reps):
        with trial() as sample:
            start = time.perf_counter_ns()
            with cu.context():
                sample("warm_context_create_us", elapsed_us(start))
                destroy_start = time.perf_counter_ns()
            sample("warm_context_destroy_us", elapsed_us(destroy_start))
            sample("warm_context_cycle_us", elapsed_us(start))


def concurrent_contexts(cu, reps, trial, arg):
    for _ in range(reps):
        with trial() as sample, ExitStack() as stack:
            cu.own(stack, "cuCtxDestroy_v2", cu.create())
            for number in (2, 3):
                name = f"context_{number}_create_us"
                start = time.perf_counter_ns()
                try:
                    ctx = cu.create()
                except CudaError as exc:
                    problem = error_record(exc)
                    sample(name, problem=problem)
                    if number == 2:
                        sample("context_3_create_us", problem={
                            "source": "probe", "code": "prerequisite_failed", "operation": name,
                            "cause": problem,
                        })
                    break
                sample(name, elapsed_us(start))
                cu.own(stack, "cuCtxDestroy_v2", ctx)


def allocation(cu, reps, trial, target):
    with cu.context() as stack:
        scratch = cu.own(stack, "cuMemFree_v2", cu.alloc(PAGE))
        cu.fill(scratch, PAGE, 0, stack)
        for _ in range(reps):
            with trial() as sample:
                size, fallbacks = target, []
                while True:
                    start = time.perf_counter_ns()
                    try:
                        ptr = cu.alloc(size)
                    except CudaError as exc:
                        if exc.status != OUT_OF_MEMORY or size <= MIB:
                            raise
                        fallbacks.append({"bytes": size, "error": error_record(exc)})
                        if size == target:
                            # Try the reported free capacity, rounded down
                            # to MiB, before backing off further.
                            try:
                                available = cu.free_vram() // MIB * MIB
                            except (CudaError, ProbeError) as query_error:
                                fallbacks[-1]["free_vram_error"] = error_record(query_error)
                            else:
                                if MIB <= available < size:
                                    size = available
                                    continue
                        size = max(MIB, (size // 2 // MIB) * MIB)
                    else:
                        break
                alloc_us = elapsed_us(start)
                sample("alloc_us", alloc_us, size, fallbacks=fallbacks)

                def release(ptr, size):
                    sample("free_us", time_call(cu, "cuMemFree_v2", ptr), size)

                with ExitStack() as allocation:
                    allocation.callback(release, ptr, size)
                    touch_us = time_call(cu.fill, ptr, size, 0x39, allocation, stack)
                    sample("first_touch_us", touch_us, size)
                    sample("alloc_and_touch_us", alloc_us + touch_us, size)


def context_after_free(cu, reps, trial, arg):
    with cu.context() as stack:
        for _ in range(reps):
            with trial() as sample:
                with ExitStack() as allocation:
                    ptr = cu.own(allocation, "cuMemFree_v2", cu.alloc(LARGE_BYTES))
                    cu.fill(ptr, LARGE_BYTES, 0x39, stack, allocation)
                start = time.perf_counter_ns()
                retries = []
                while True:
                    try:
                        ctx = cu.create()
                    except CudaError as exc:
                        if exc.status != OUT_OF_MEMORY or elapsed_us(start) >= 1_000_000:
                            raise
                        retries.append(error_record(exc))
                        time.sleep(0.010)
                    else:
                        sample("context_after_free_us", elapsed_us(start), LARGE_BYTES,
                               retries=retries)
                        cu("cuCtxDestroy_v2", ctx)
                        break


def allocator_load(channel, ordinal, pci_bdf, libcuda):
    # A spawned process gets its own driver connection and CUDA context.
    try:
        cu = Cuda(ordinal, pci_bdf, libcuda)
        cu.init()
        with cu.context():
            def churn():
                ptr = cu.alloc(LARGE_BYTES)
                cu("cuMemFree_v2", ptr)

            churn()
            channel.send(None)
            while True:
                churn()
                if channel.poll():
                    channel.recv()
                    break
        channel.send(None)
    except PROBE_ERRORS as exc:
        channel.send(error_record(exc))
    finally:
        channel.close()


def contention(cu, reps, trial, under_load):
    with cu.context():
        cu("cuMemFree_v2", cu.alloc(SMALL_BYTES))
        if not under_load:
            for _ in range(reps):
                with trial() as sample:
                    sample("small_alloc_idle_us", small_alloc_us(cu), SMALL_BYTES)
            return
        spawn = multiprocessing.get_context("spawn")
        local, remote = spawn.Pipe()
        process = spawn.Process(target=allocator_load, args=(remote, cu.ordinal, cu.pci_bdf, cu.libcuda))
        process.start()
        remote.close()
        try:
            with local:
                failure = receive_load(local)
                if failure:
                    raise_remote(failure)
                # Keep results provisional until the load process confirms it
                # completed successfully. A failed load would invalidate them.
                measured = []
                try:
                    for _ in range(reps):
                        # Allow the load process to run between attempts. This
                        # delay is outside the small-allocation timing window.
                        time.sleep(0.001)
                        try:
                            measured.append(small_alloc_us(cu))
                        except CudaError as exc:
                            measured.append(exc)
                finally:
                    failure = stop_load(local)
                if failure:
                    raise_remote(failure)
        finally:
            reap(process)
        for duration in measured:
            with trial() as sample:
                if isinstance(duration, CudaError):
                    raise duration
                sample("small_alloc_contended_us", duration, SMALL_BYTES)


def receive_load(channel):
    try:
        return channel.recv()
    except (EOFError, OSError) as exc:
        return error_record(exc)


def stop_load(channel):
    """Ask the allocator process to stop and return its terminal result."""
    try:
        channel.send("stop")
    except OSError:
        pass  # It already exited. Any error it sent is still buffered in the pipe.
    return receive_load(channel)


def reap(process):
    process.join(10)
    if process.is_alive():
        process.kill()
        process.join()


def raise_remote(failure):
    if failure["source"] == "cuda":
        raise CudaError(failure["operation"], failure["code"])
    if failure["source"] == "os" and isinstance(failure["code"], int):
        raise OSError(failure["code"], failure["operation"])
    raise ProbeError(failure["code"], failure["operation"])


def small_alloc_us(cu):
    start = time.perf_counter_ns()
    ptr = cu.alloc(SMALL_BYTES)
    duration = elapsed_us(start)
    cu("cuMemFree_v2", ptr)
    return duration


def transfer(cu, reps, trial, mode):
    size = TRANSFER_BYTES
    cu.entry("cuMemcpyDtoH_v2")
    with cu.context() as stack:
        device = cu.own(stack, "cuMemFree_v2", cu.alloc(size))
        if mode == "pinned":
            host = HOST_PTR(cu.own(stack, "cuMemFreeHost", cu.get(HOST_PTR, "cuMemAllocHost_v2", size)))
        elif mode == "pageable":
            buffer = C.create_string_buffer(size)
            host = HOST_PTR(C.addressof(buffer))
        else:
            source = cu.own(stack, "cuMemFree_v2", cu.alloc(size))
            cu.fill(source, size, 0x39, stack)

        def copy(name, dst, src):
            with cu.synchronized(stack):
                cu(name, dst, src, size)

        # One warmup with the same work and verification outside the samples.
        for index in range(reps + 1):
            with trial(warmup=index == 0) as sample:
                cu.fill(device, size, 0, stack)
                if mode == "d2d":
                    rate = bandwidth(size, copy, "cuMemcpyDtoD_v2", device, source)
                    verify_device_bytes(cu.raw, device, size, 0x39, "D2D")
                    sample("d2d_gbps", rate, size)
                else:
                    C.memset(host, 0x39, size)
                    rate = bandwidth(size, copy, "cuMemcpyHtoD_v2", device, host)
                    verify_device_bytes(cu.raw, device, size, 0x39, "H2D")
                    sample(f"{mode}_h2d_gbps", rate, size)
                    C.memset(host, 0, size)
                    rate = bandwidth(size, copy, "cuMemcpyDtoH_v2", host, device)
                    verify_host_bytes(host, size, 0x39)
                    sample(f"{mode}_d2h_gbps", rate, size)


ABANDONED_MAPPINGS = []


def anonymous_mapping(size):
    return mmap.mmap(-1, size, flags=mmap.MAP_PRIVATE | mmap.MAP_ANONYMOUS)


def release_mapping(buffer, in_use):
    if in_use:
        # An unconfirmed unregister or drain leaves the GPU free to use the mapping until worker exit.
        ABANDONED_MAPPINGS.append(buffer)
    else:
        buffer.close()


def host_register(cu, reps, trial, arg):
    size = TRANSFER_BYTES
    buffer = anonymous_mapping(size)
    registered = False
    try:
        host = C.addressof(C.c_char.from_buffer(buffer))
        C.memset(host, 0, size)
        # The context closes first, which releases any registration before
        # the mapping goes away.
        with cu.context():
            for _ in range(reps):
                registered = False
                with trial() as sample:
                    duration = time_call(cu, "cuMemHostRegister_v2", host, size, 0)
                    registered = True
                    cu("cuMemHostUnregister", host)
                    registered = False
                    sample("host_register_us", duration, size)
                if registered:
                    # Registering the same address again would be undefined, so stop here.
                    break
    finally:
        release_mapping(buffer, registered)


def mapped_host(cu, reps, trial, arg):
    size = MAPPED_BYTES
    with cu.context(CTX_BLOCKING_SYNC | CTX_MAP_HOST) as stack:
        device = cu.own(stack, "cuMemFree_v2", cu.alloc(size))
        cu.entry("cuMemcpyDtoH_v2")
        kernel = cu.kernel(stack, "copy")

        def copy(host_allocation, dst, src):
            with cu.synchronized(stack, host_allocation):
                cu.launch(kernel, size // 4, DEVICE_PTR(dst), DEVICE_PTR(src))

        for index in range(reps + 1):
            with trial(warmup=index == 0) as sample, ExitStack() as host_allocation:
                host = HOST_PTR(cu.own(host_allocation, "cuMemFreeHost",
                                       cu.get(HOST_PTR, "cuMemHostAlloc", size, HOST_ALLOC_DEVICEMAP)))
                start = time.perf_counter_ns()
                mapped = cu.get(DEVICE_PTR, "cuMemHostGetDevicePointer_v2", host, 0)
                sample("mapped_host_get_pointer_us", elapsed_us(start), size)
                cu.fill(device, size, 0, stack)
                C.memset(host, 0x39, size)
                rate = bandwidth(size, copy, host_allocation, device, mapped)
                verify_device_bytes(cu.raw, device, size, 0x39, "mapped host GPU read")
                sample("mapped_host_gpu_read_gbps", rate, size)
                C.memset(host, 0, size)
                rate = bandwidth(size, copy, host_allocation, mapped, device)
                verify_host_bytes(host, size, 0x39)
                sample("mapped_host_gpu_write_gbps", rate, size)


def dma_buf_sync(fd, flags):
    while True:
        try:
            fcntl.ioctl(fd, DMA_BUF_IOCTL_SYNC, struct.pack("=Q", flags))
            return
        except OSError as exc:
            if exc.errno not in (errno.EAGAIN, errno.EINTR):
                raise


@contextmanager
def cpu_access(fd, flags):
    dma_buf_sync(fd, flags)
    try:
        yield
    finally:
        dma_buf_sync(fd, flags | DMA_BUF_END)


def bar1(cu, reps, trial, arg):
    size = MAPPED_BYTES
    # Discrete GPU DMA-BUF mmap arrived in CUDA 13.3. Older drivers can
    # reject attribute 152 outright. DMA_BUF_SUPPORTED only promises export.
    unsupported = ProbeError("bar1_unsupported", "BAR1 DMA-BUF mmap")
    try:
        supported = cu.get(INT, "cuDeviceGetAttribute", DMA_BUF_MMAP_SUPPORTED, cu.device)
    except CudaError as exc:
        if exc.status not in (INVALID_VALUE, NOT_SUPPORTED):
            raise
        raise unsupported from exc
    if not supported:
        raise unsupported
    cu.entry("cuMemcpyDtoH_v2")
    with cu.context() as stack:
        ptr = cu.own(stack, "cuMemFree_v2", cu.alloc(size))
        try:
            fd = cu.get(INT, "cuMemGetHandleForAddressRange", ptr, size, DMA_BUF_FD, DMA_BUF_PCIE)
        except (CudaError, ProbeError) as exc:
            if ((isinstance(exc, CudaError) and exc.status == NOT_SUPPORTED)
                    or (isinstance(exc, ProbeError) and exc.code == "missing_symbol")):
                raise unsupported from exc
            raise
        stack.callback(os.close, fd)
        try:
            region = stack.enter_context(mmap.mmap(fd, size, flags=mmap.MAP_SHARED))
        except OSError as exc:
            if exc.errno not in (errno.ENOTSUP, errno.ENODEV, 524):  # Linux ENOTSUPP
                raise
            raise unsupported from exc
        host = C.addressof(C.c_char.from_buffer(region))
        scratch = C.create_string_buffer(size)
        for index in range(reps + 1):
            with trial(warmup=index == 0) as sample:
                pattern = 0x39 if index % 2 else 0xA5
                cu.fill(ptr, size, pattern, stack)
                with cpu_access(fd, DMA_BUF_READ):
                    rate = bandwidth(size, C.memmove, scratch, host, size)
                verify_host_bytes(HOST_PTR(C.addressof(scratch)), size, pattern)
                sample("bar1_cpu_read_gbps", rate, size)
                with cpu_access(fd, DMA_BUF_WRITE):
                    rate = bandwidth(size, C.memset, host, pattern ^ 0xFF, size)
                verify_device_bytes(cu.raw, ptr, size, pattern ^ 0xFF, "BAR1 CPU write")
                sample("bar1_cpu_write_gbps", rate, size)


def hmm(cu, reps, trial, size):
    # An ATS device can access pageable memory without software fault service.
    if cu.get(INT, "cuDeviceGetAttribute", PAGEABLE_MEMORY_ACCESS, cu.device) != 1:
        raise ProbeError("unsupported", "HMM requires pageable memory access")
    if cu.get(INT, "cuDeviceGetAttribute", PAGEABLE_MEMORY_ACCESS_USES_HOST_PAGE_TABLES, cu.device) != 0:
        raise ProbeError("unsupported", "GPU uses host page tables")

    with cu.context() as stack:
        kernel = cu.kernel(stack, "increment")

        def increment(ptr, mapping):
            with cu.synchronized(stack, mapping):
                start = time.perf_counter_ns()
                cu.launch(kernel, size // 4, ptr)
            return elapsed_us(start)

        def verify(host, expected):
            try:
                verify_host_bytes(host, size, expected)
            except RuntimeError as exc:
                raise ProbeError("incorrect_data", "HMM CPU readback") from exc

        def measure(warmup):
            with trial(warmup=warmup) as sample:
                # Obtain the address without populating the anonymous pages.
                buffer = anonymous_mapping(size)
                in_use = True

                def mapping_releasable():
                    nonlocal in_use
                    in_use = False

                try:
                    with ExitStack() as mapping:
                        # An unconfirmed drain discards the release callback.
                        mapping.callback(mapping_releasable)
                        ptr = DEVICE_PTR(C.addressof(C.c_char.from_buffer(buffer)))
                        first = increment(ptr, mapping)
                        repeat = increment(ptr, mapping)
                        host = HOST_PTR(ptr.value)
                        verify(host, 2)
                        C.memset(host, 0xA5, size)
                        after_write = increment(ptr, mapping)
                        verify(host, 0xA6)
                finally:
                    release_mapping(buffer, in_use)
                sample("first_touch_us", first, size, page_bytes=PAGE)
                sample("retouch_us", repeat, size, page_bytes=PAGE)
                sample("after_cpu_write_us", after_write, size, page_bytes=PAGE)

        # A single short launch can leave the GPU at idle clocks for several
        # measured trials. Warm up on disposable mappings under the same deadline.
        until = time.monotonic() + 0.5
        while True:
            measure(warmup=True)
            if time.monotonic() >= until:
                break
        for _ in range(reps):
            measure(warmup=False)


def managed_untouched(cu, reps, trial, size):
    with cu.context():
        for index in range(reps + 1):
            with trial(warmup=index == 0) as sample:
                start = time.perf_counter_ns()
                ptr = cu.get(DEVICE_PTR, "cuMemAllocManaged", size, MEM_ATTACH_GLOBAL)
                try:
                    alloc_us = elapsed_us(start)
                    sample("managed_untouched_alloc_us", alloc_us, size)
                finally:
                    free_us = time_call(cu, "cuMemFree_v2", ptr)
                sample("managed_untouched_free_us", free_us, size)


def managed(cu, reps, trial, arg):
    size = MANAGED_BYTES
    pages = size // PAGE
    with cu.context() as stack:
        kernel = cu.kernel(stack, "touch")
        scratch = C.create_string_buffer(size)
        expected = bytearray(b"\xa5") * size
        expected[::PAGE] = b"\x39" * pages
        for index in range(reps + 1):
            with trial(warmup=index == 0) as sample, ExitStack() as allocation:
                ptr = cu.own(allocation, "cuMemFree_v2",
                             cu.get(DEVICE_PTR, "cuMemAllocManaged", size, MEM_ATTACH_GLOBAL))
                C.memset(ptr, 0xA5, size)
                with cu.synchronized(stack, allocation):
                    start = time.perf_counter_ns()
                    cu.launch(kernel, pages, DEVICE_PTR(ptr), UINT(PAGE))
                gpu_us = elapsed_us(start)
                # CPU memcpy reads each page. Verify the copy after timing.
                read_us = time_call(C.memmove, scratch, ptr, size)
                if scratch.raw != expected:
                    raise ProbeError("incorrect_data", "managed CPU readback")
                sample("managed_gpu_first_touch_pages_per_s", pages * 1e6 / gpu_us,
                       size, page_bytes=PAGE)
                sample("managed_cpu_readback_us", read_us, size, page_bytes=PAGE)


def event_sync(cu, reps, trial, arg):
    with cu.context() as stack:
        stream = cu.own(stack, "cuStreamDestroy_v2", cu.get(HOST_PTR, "cuStreamCreate", STREAM_NON_BLOCKING))
        event = cu.own(stack, "cuEventDestroy_v2",
                       cu.get(HOST_PTR, "cuEventCreate", EVENT_BLOCKING_SYNC | EVENT_DISABLE_TIMING))

        def record_and_wait():
            cu("cuEventRecord", event, stream)
            cu("cuEventSynchronize", event)

        record_and_wait()
        for _ in range(reps):
            with trial() as sample:
                sample("empty_stream_event_sync_us", time_call(record_and_wait))


def empty_launch(cu, reps, trial, arg):
    with cu.context() as stack:
        kernel = cu.kernel(stack, "empty")
        stream = cu.own(stack, "cuStreamDestroy_v2", cu.get(HOST_PTR, "cuStreamCreate", STREAM_NON_BLOCKING))
        with cu.synchronized(stack, stream=stream):
            cu.launch(kernel, 1, stream=stream)
        for _ in range(reps):
            with trial() as sample:
                with cu.synchronized(stack, stream=stream):
                    start = time.perf_counter_ns()
                    cu.launch(kernel, 1, stream=stream)
                    sample("empty_kernel_submit_us", elapsed_us(start))
                sample("empty_kernel_launch_and_sync_us", elapsed_us(start))
