#!/usr/bin/env python3
"""Self-contained CUDA Driver API smoke suite for GSP-RM / Ampere+ (and Volta+) GPUs.

Runs directly against libcuda.so.1 (no nvcc required) using PTX JIT targeting the
active device's compute capability (e.g. sm_86 on GA107M / RTX 3050 Mobile):
  1. Device identity, compute capability, and total VRAM query
  2. PTX JIT vector-add kernel (65,536 floats) + async D2D copy + event timing
  3. Global atomic reduction (16,384 threads)
  4. Pinned host memory (cuMemHostAlloc) + async H2D/D2H on a non-default stream
  5. UVM managed memory (cuMemAllocManaged) + kernel execution + host readback
  6. CUDA Graph stream capture, instantiation, and launch
  7. CUDA Virtual Memory Management (cuMemCreate / cuMemAddressReserve / cuMemMap)
  8. Two live CUDA contexts in separate processes across both kernel launches.
     This checks concurrent clients, not simultaneous kernel execution on silicon.

Set GA10X_SMOKE_TRACE=1 to log CUDA call entry/return and worker lifecycle to
stderr with PID and monotonic timestamps. Capture outside the guest for hang
diagnosis. Tracing changes timing and does not bound or recover a stuck driver.
"""
import ctypes
import math
import multiprocessing as mp
import os
import random
import struct
import sys
import time
from queue import Empty
from threading import BrokenBarrierError

CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MAJOR = 75
CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MINOR = 76
CU_MEM_ATTACH_GLOBAL = 1
CU_STREAM_CAPTURE_MODE_GLOBAL = 0
CU_MEM_ALLOCATION_TYPE_PINNED = 1
CU_MEM_LOCATION_TYPE_DEVICE = 1
CU_MEM_ACCESS_FLAGS_PROT_READWRITE = 3
CU_MEM_ALLOC_GRANULARITY_MINIMUM = 0


def _trace(event):
    if os.environ.get("GA10X_SMOKE_TRACE") == "1":
        # One write per marker, even when both workers share the serial console.
        line = f"GA10X_TRACE ns={time.monotonic_ns()} pid={os.getpid()} {event}\n"
        try:
            os.write(2, line.encode("ascii"))
        except OSError:
            pass  # A closed trace sink must not prevent cleanup or change a CUDA result.


class _TracedCuda:
    def __init__(self, cuda):
        self.cuda = cuda

    def __getattr__(self, name):
        fn = getattr(self.cuda, name)

        def call(*args):
            _trace(f"enter {name}")
            result = fn(*args)
            _trace(f"leave {name} rc={result}")
            return result

        return call


def load_cuda():
    cuda = ctypes.CDLL("libcuda.so.1")
    cuda.cuMemAlloc_v2.argtypes = [ctypes.POINTER(ctypes.c_uint64), ctypes.c_size_t]
    cuda.cuMemAllocManaged.argtypes = [
        ctypes.POINTER(ctypes.c_uint64),
        ctypes.c_size_t,
        ctypes.c_uint,
    ]
    cuda.cuMemFree_v2.argtypes = [ctypes.c_uint64]
    cuda.cuMemcpyHtoD_v2.argtypes = [ctypes.c_uint64, ctypes.c_void_p, ctypes.c_size_t]
    cuda.cuMemcpyDtoH_v2.argtypes = [ctypes.c_void_p, ctypes.c_uint64, ctypes.c_size_t]
    cuda.cuMemcpyHtoDAsync_v2.argtypes = [
        ctypes.c_uint64,
        ctypes.c_void_p,
        ctypes.c_size_t,
        ctypes.c_void_p,
    ]
    cuda.cuMemcpyDtoHAsync_v2.argtypes = [
        ctypes.c_void_p,
        ctypes.c_uint64,
        ctypes.c_size_t,
        ctypes.c_void_p,
    ]
    cuda.cuMemcpyDtoDAsync_v2.argtypes = [
        ctypes.c_uint64,
        ctypes.c_uint64,
        ctypes.c_size_t,
        ctypes.c_void_p,
    ]
    cuda.cuMemHostAlloc.argtypes = [
        ctypes.POINTER(ctypes.c_void_p),
        ctypes.c_size_t,
        ctypes.c_uint,
    ]
    cuda.cuMemFreeHost.argtypes = [ctypes.c_void_p]
    cuda.cuDeviceTotalMem_v2.argtypes = [ctypes.POINTER(ctypes.c_size_t), ctypes.c_int]
    return _TracedCuda(cuda) if os.environ.get("GA10X_SMOKE_TRACE") == "1" else cuda


def ck(name, rc):
    if rc != 0:
        raise RuntimeError(f"{name} failed with CUresult={rc}")


def ptx_header_for_sm(sm_major, sm_minor):
    """Return a compatible (ptx_version, target) pair for the device SM."""
    sm = (sm_major, sm_minor)
    if sm <= (7, 5):
        return ("6.5", f"sm_{sm_major}{sm_minor}")
    if sm == (8, 0):
        return ("7.0", "sm_80")
    if sm <= (8, 6):
        return ("7.5", f"sm_{sm_major}{sm_minor}")
    if sm == (8, 7):
        return ("7.6", "sm_87")
    if sm <= (9, 0):
        return ("7.8", f"sm_{sm_major}{sm_minor}")
    if sm == (10, 0):
        return ("8.6", "sm_100")
    if sm == (12, 0):
        return ("8.7", "sm_120")
    # PTX JIT forward-compiles baseline sm_90 onto newer architectures.
    return ("7.8", "sm_90")


def ptx_source(sm_major, sm_minor):
    version, target = ptx_header_for_sm(sm_major, sm_minor)
    return f"""
.version {version}
.target {target}
.address_size 64

.visible .entry vec_add(
    .param .u64 pa,
    .param .u64 pb,
    .param .u64 pc,
    .param .u32 pn
) {{
    .reg .pred %p<2>;
    .reg .b32 %r<5>;
    .reg .f32 %f<4>;
    .reg .b64 %rd<11>;
    mov.u32 %r1, %ctaid.x;
    mov.u32 %r2, %ntid.x;
    mov.u32 %r3, %tid.x;
    mad.lo.s32 %r4, %r1, %r2, %r3;
    ld.param.u32 %r1, [pn];
    setp.ge.u32 %p1, %r4, %r1;
    @%p1 bra DONE;
    ld.param.u64 %rd1, [pa];
    ld.param.u64 %rd2, [pb];
    ld.param.u64 %rd3, [pc];
    mul.wide.u32 %rd4, %r4, 4;
    add.s64 %rd5, %rd1, %rd4;
    add.s64 %rd6, %rd2, %rd4;
    add.s64 %rd7, %rd3, %rd4;
    ld.global.f32 %f1, [%rd5];
    ld.global.f32 %f2, [%rd6];
    add.f32 %f3, %f1, %f2;
    st.global.f32 [%rd7], %f3;
DONE:
    ret;
}}

.visible .entry atomic_sum(
    .param .u64 pout,
    .param .u32 pn
) {{
    .reg .pred %p<2>;
    .reg .b32 %r<6>;
    .reg .b64 %rd<2>;
    mov.u32 %r1, %ctaid.x;
    mov.u32 %r2, %ntid.x;
    mov.u32 %r3, %tid.x;
    mad.lo.s32 %r4, %r1, %r2, %r3;
    ld.param.u32 %r1, [pn];
    setp.ge.u32 %p1, %r4, %r1;
    @%p1 bra ADONE;
    ld.param.u64 %rd1, [pout];
    atom.global.add.u32 %r5, [%rd1], 1;
ADONE:
    ret;
}}
""".encode("ascii") + b"\x00"


class CuMemLocation(ctypes.Structure):
    _fields_ = [("type", ctypes.c_int), ("id", ctypes.c_int)]


class CuMemAllocationProp(ctypes.Structure):
    _fields_ = [
        ("type", ctypes.c_int),
        ("requestedHandleTypes", ctypes.c_int),
        ("location", CuMemLocation),
        ("win32HandleMetaData", ctypes.c_void_p),
        ("allocFlags", ctypes.c_ubyte * 16),
    ]


class CuMemAccessDesc(ctypes.Structure):
    _fields_ = [("location", CuMemLocation), ("flags", ctypes.c_int)]


def _rendezvous(worker_id, gate, stage):
    if gate is None:  # bar1_held_alloc_smoke runs one worker at a time
        return
    _trace(f"worker={worker_id} {stage}")
    try:
        gate.wait()
    except BrokenBarrierError as exc:
        raise RuntimeError(f"worker {worker_id}: peer failed or timed out at {stage}") from exc


def _worker(worker_id, q, gate=None):
    _trace(f"worker={worker_id} begin")
    try:
        cuda = load_cuda()
        ck("cuInit", cuda.cuInit(0))
        dev = ctypes.c_int()
        ck("cuDeviceGet", cuda.cuDeviceGet(ctypes.byref(dev), 0))
        maj, mn = ctypes.c_int(), ctypes.c_int()
        ck("major", cuda.cuDeviceGetAttribute(ctypes.byref(maj), CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MAJOR, dev))
        ck("minor", cuda.cuDeviceGetAttribute(ctypes.byref(mn), CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MINOR, dev))
        ctx = ctypes.c_void_p()
        ck("cuCtxCreate_v2", cuda.cuCtxCreate_v2(ctypes.byref(ctx), 0, dev))
        mod = ctypes.c_void_p()
        ck("cuModuleLoadData", cuda.cuModuleLoadData(ctypes.byref(mod), ptx_source(maj.value, mn.value)))
        fn = ctypes.c_void_p()
        ck("cuModuleGetFunction", cuda.cuModuleGetFunction(ctypes.byref(fn), mod, b"atomic_sum"))
        d_out = ctypes.c_uint64()
        ck("cuMemAlloc_v2", cuda.cuMemAlloc_v2(ctypes.byref(d_out), 4))
        zero = ctypes.c_uint32(0)
        ck("H2D", cuda.cuMemcpyHtoD_v2(d_out, ctypes.byref(zero), 4))
        n = ctypes.c_uint32(4096)
        params = (ctypes.c_void_p * 2)(ctypes.addressof(d_out), ctypes.addressof(n))
        # A spawn or cold JIT can outlast the other child's whole run.
        # Neither context may leave before both launches are submitted.
        _rendezvous(worker_id, gate, "ready")
        ck("cuLaunchKernel", cuda.cuLaunchKernel(fn, 16, 1, 1, 256, 1, 1, 0, None, params, None))
        _rendezvous(worker_id, gate, "submitted")
        ck("cuCtxSynchronize", cuda.cuCtxSynchronize())
        res = ctypes.c_uint32()
        ck("D2H", cuda.cuMemcpyDtoH_v2(ctypes.byref(res), d_out, 4))
        ck("cuMemFree_v2", cuda.cuMemFree_v2(d_out))
        ck("cuCtxDestroy_v2", cuda.cuCtxDestroy_v2(ctx))
        if res.value != 4096:
            raise RuntimeError(f"worker {worker_id} expected 4096 got {res.value}")
        _trace(f"worker={worker_id} verified")
        q.put((worker_id, "OK"))
    except Exception as exc:
        if gate is not None:
            gate.abort()
        _trace(f"worker={worker_id} error")
        q.put((worker_id, f"ERR:{exc}"))


def _vmm_mismatch(cuda, va, size):
    # Write the whole mapping before reading any of it. If two pages alias,
    # the later write must still be visible when we check the first page.
    def chunks():
        block = 1 << 20
        for offset in range(0, size, block):
            length = min(block, size - offset)
            pattern = random.Random(offset).randbytes(length)
            yield offset, ctypes.c_uint64(va.value + offset), pattern

    for _, address, pattern in chunks():
        ck("vmm_H2D", cuda.cuMemcpyHtoD_v2(address, pattern, len(pattern)))
    for offset, address, pattern in chunks():
        out = ctypes.create_string_buffer(len(pattern))
        ck("vmm_D2H", cuda.cuMemcpyDtoH_v2(out, address, len(pattern)))
        actual = out.raw
        if actual != pattern:
            return offset + next(i for i, byte in enumerate(actual) if byte != pattern[i])
    return None


def main():
    cuda = load_cuda()
    ck("cuInit", cuda.cuInit(0))
    dev = ctypes.c_int()
    ck("cuDeviceGet", cuda.cuDeviceGet(ctypes.byref(dev), 0))
    name_buf = ctypes.create_string_buffer(128)
    ck("cuDeviceGetName", cuda.cuDeviceGetName(name_buf, 128, dev))
    total_mem = ctypes.c_size_t()
    ck("cuDeviceTotalMem_v2", cuda.cuDeviceTotalMem_v2(ctypes.byref(total_mem), dev))
    maj, mn = ctypes.c_int(), ctypes.c_int()
    ck("major", cuda.cuDeviceGetAttribute(ctypes.byref(maj), CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MAJOR, dev))
    ck("minor", cuda.cuDeviceGetAttribute(ctypes.byref(mn), CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MINOR, dev))
    print(
        f"DEVICE: {name_buf.value.decode()} sm_{maj.value}{mn.value} vram_mib={total_mem.value >> 20}",
        flush=True,
    )

    ctx = ctypes.c_void_p()
    ck("cuCtxCreate_v2", cuda.cuCtxCreate_v2(ctypes.byref(ctx), 0, dev))
    mod = ctypes.c_void_p()
    ck("cuModuleLoadData", cuda.cuModuleLoadData(ctypes.byref(mod), ptx_source(maj.value, mn.value)))
    fn_add = ctypes.c_void_p()
    fn_atom = ctypes.c_void_p()
    ck("vec_add", cuda.cuModuleGetFunction(ctypes.byref(fn_add), mod, b"vec_add"))
    ck("atomic_sum", cuda.cuModuleGetFunction(ctypes.byref(fn_atom), mod, b"atomic_sum"))

    # 1. vec_add (65,536 floats) + async D2D + event elapsed time
    n = 65536
    nbytes = n * 4
    h_a = (ctypes.c_float * n)(*[float(i % 97) for i in range(n)])
    h_b = (ctypes.c_float * n)(*[float((i * 3) % 89) for i in range(n)])
    h_c = (ctypes.c_float * n)()
    d_a, d_b, d_c, d_d = (ctypes.c_uint64() for _ in range(4))
    for d in (d_a, d_b, d_c, d_d):
        ck("cuMemAlloc_v2", cuda.cuMemAlloc_v2(ctypes.byref(d), nbytes))
    stream = ctypes.c_void_p()
    ck("cuStreamCreate", cuda.cuStreamCreate(ctypes.byref(stream), 0))
    ev0, ev1 = ctypes.c_void_p(), ctypes.c_void_p()
    ck("cuEventCreate", cuda.cuEventCreate(ctypes.byref(ev0), 0))
    ck("cuEventCreate", cuda.cuEventCreate(ctypes.byref(ev1), 0))
    ck("H2D_a", cuda.cuMemcpyHtoDAsync_v2(d_a, h_a, nbytes, stream))
    ck("H2D_b", cuda.cuMemcpyHtoDAsync_v2(d_b, h_b, nbytes, stream))
    ck("ev0", cuda.cuEventRecord(ev0, stream))
    cn = ctypes.c_uint32(n)
    params = (ctypes.c_void_p * 4)(
        ctypes.addressof(d_a),
        ctypes.addressof(d_b),
        ctypes.addressof(d_c),
        ctypes.addressof(cn),
    )
    ck("launch_vec_add", cuda.cuLaunchKernel(fn_add, n // 256, 1, 1, 256, 1, 1, 0, stream, params, None))
    ck("D2D", cuda.cuMemcpyDtoDAsync_v2(d_d, d_c, nbytes, stream))
    ck("ev1", cuda.cuEventRecord(ev1, stream))
    ck("D2H", cuda.cuMemcpyDtoHAsync_v2(h_c, d_d, nbytes, stream))
    ck("stream_sync", cuda.cuStreamSynchronize(stream))
    ms = ctypes.c_float()
    ck("elapsed", cuda.cuEventElapsedTime(ctypes.byref(ms), ev0, ev1))
    if not math.isfinite(ms.value) or ms.value < 0:
        raise RuntimeError(f"invalid vec_add event elapsed time: {ms.value} ms")
    # The entire result is already on the host. A damaged interior tile must
    # fail the smoke run even when the first and last words are intact.
    for i in range(n):
        want = float(i % 97) + float((i * 3) % 89)
        if not math.isfinite(h_c[i]) or h_c[i] != want:
            raise RuntimeError(f"vec_add mismatch at {i}: got {h_c[i]} want {want}")
    print(f"VEC_ADD_D2D_EVENT: OK elapsed_ms={ms.value:.3f}", flush=True)

    # 2. Global atomic sum (16,384 threads)
    d_sum = ctypes.c_uint64()
    ck("alloc_sum", cuda.cuMemAlloc_v2(ctypes.byref(d_sum), 4))
    z = ctypes.c_uint32(0)
    ck("zero_sum", cuda.cuMemcpyHtoD_v2(d_sum, ctypes.byref(z), 4))
    an = ctypes.c_uint32(16384)
    aparams = (ctypes.c_void_p * 2)(ctypes.addressof(d_sum), ctypes.addressof(an))
    ck("launch_atomic", cuda.cuLaunchKernel(fn_atom, 64, 1, 1, 256, 1, 1, 0, stream, aparams, None))
    ck("sync_atomic", cuda.cuStreamSynchronize(stream))
    got = ctypes.c_uint32()
    ck("read_sum", cuda.cuMemcpyDtoH_v2(ctypes.byref(got), d_sum, 4))
    if got.value != 16384:
        raise RuntimeError(f"atomic_sum got {got.value} want 16384")
    print(f"ATOMIC_SUM: OK count={got.value}", flush=True)

    # 3. Pinned host memory + async roundtrip
    h_pin_src, h_pin_dst = ctypes.c_void_p(), ctypes.c_void_p()
    ck("cuMemHostAlloc_src", cuda.cuMemHostAlloc(ctypes.byref(h_pin_src), 4096, 0))
    ck("cuMemHostAlloc_dst", cuda.cuMemHostAlloc(ctypes.byref(h_pin_dst), 4096, 0))
    pattern = bytes((i * 13 + 7) & 0xFF for i in range(4096))
    ctypes.memmove(h_pin_src, pattern, 4096)
    ctypes.memset(h_pin_dst, 0, 4096)
    ck("pin_H2D", cuda.cuMemcpyHtoDAsync_v2(d_a, h_pin_src, 4096, stream))
    ck("pin_D2H", cuda.cuMemcpyDtoHAsync_v2(h_pin_dst, d_a, 4096, stream))
    ck("pin_sync", cuda.cuStreamSynchronize(stream))
    if ctypes.string_at(h_pin_dst, 4096) != pattern:
        raise RuntimeError("pinned host roundtrip mismatch")
    ck("cuMemFreeHost_src", cuda.cuMemFreeHost(h_pin_src))
    ck("cuMemFreeHost_dst", cuda.cuMemFreeHost(h_pin_dst))
    print("PINNED_HOST_ASYNC: OK", flush=True)

    # 4. UVM managed memory
    uvm_ptr = ctypes.c_uint64()
    ck("cuMemAllocManaged", cuda.cuMemAllocManaged(ctypes.byref(uvm_ptr), 4096, CU_MEM_ATTACH_GLOBAL))
    ctypes.memset(ctypes.c_void_p(uvm_ptr.value), 0, 4)
    un = ctypes.c_uint32(1024)
    uparams = (ctypes.c_void_p * 2)(ctypes.addressof(uvm_ptr), ctypes.addressof(un))
    ck("uvm_kernel", cuda.cuLaunchKernel(fn_atom, 4, 1, 1, 256, 1, 1, 0, stream, uparams, None))
    ck("uvm_sync", cuda.cuStreamSynchronize(stream))
    uvm_val = struct.unpack("<I", ctypes.string_at(uvm_ptr.value, 4))[0]
    ck("uvm_free", cuda.cuMemFree_v2(uvm_ptr))
    if uvm_val != 1024:
        raise RuntimeError(f"UVM managed sum got {uvm_val} want 1024")
    print(f"UVM_MANAGED: OK count={uvm_val}", flush=True)

    # 5. CUDA Graph capture + instantiate + launch
    ck("zero_graph", cuda.cuMemcpyHtoD_v2(d_sum, ctypes.byref(z), 4))
    ck("capture_begin", cuda.cuStreamBeginCapture_v2(stream, CU_STREAM_CAPTURE_MODE_GLOBAL))
    ck("capture_launch", cuda.cuLaunchKernel(fn_atom, 8, 1, 1, 256, 1, 1, 0, stream, aparams, None))
    graph = ctypes.c_void_p()
    ck("capture_end", cuda.cuStreamEndCapture(stream, ctypes.byref(graph)))
    gexec = ctypes.c_void_p()
    ck("graph_inst", cuda.cuGraphInstantiateWithFlags(ctypes.byref(gexec), graph, 0))
    ck("graph_launch", cuda.cuGraphLaunch(gexec, stream))
    ck("graph_sync", cuda.cuStreamSynchronize(stream))
    ck("graph_read", cuda.cuMemcpyDtoH_v2(ctypes.byref(got), d_sum, 4))
    ck("graph_exec_destroy", cuda.cuGraphExecDestroy(gexec))
    ck("graph_destroy", cuda.cuGraphDestroy(graph))
    if got.value != 2048:
        raise RuntimeError(f"CUDA graph sum got {got.value} want 2048")
    print(f"CUDA_GRAPH: OK count={got.value}", flush=True)

    # 6. CUDA VMM (cuMemCreate / cuMemAddressReserve / cuMemMap / cuMemSetAccess)
    prop = CuMemAllocationProp()
    prop.type = CU_MEM_ALLOCATION_TYPE_PINNED
    prop.location = CuMemLocation(CU_MEM_LOCATION_TYPE_DEVICE, dev.value)
    gran = ctypes.c_size_t()
    ck(
        "granularity",
        cuda.cuMemGetAllocationGranularity(
            ctypes.byref(gran), ctypes.byref(prop), CU_MEM_ALLOC_GRANULARITY_MINIMUM
        ),
    )
    vmm_sz = max(gran.value, 2 << 20)
    handle = ctypes.c_uint64()
    va = ctypes.c_uint64()
    reserved = mapped = False
    cleanup_errors = []

    def release(name, *args):
        try:
            ck(name, getattr(cuda, name)(*args))
        except Exception as exc:
            cleanup_errors.append(exc)

    ck("cuMemCreate", cuda.cuMemCreate(ctypes.byref(handle), ctypes.c_size_t(vmm_sz), ctypes.byref(prop), 0))
    try:
        ck(
            "cuMemAddressReserve",
            cuda.cuMemAddressReserve(
                ctypes.byref(va), ctypes.c_size_t(vmm_sz), ctypes.c_size_t(gran.value), ctypes.c_uint64(0), 0
            ),
        )
        reserved = True
        ck("cuMemMap", cuda.cuMemMap(va, ctypes.c_size_t(vmm_sz), ctypes.c_size_t(0), handle, 0))
        mapped = True
        access = CuMemAccessDesc(CuMemLocation(CU_MEM_LOCATION_TYPE_DEVICE, dev.value), CU_MEM_ACCESS_FLAGS_PROT_READWRITE)
        ck("cuMemSetAccess", cuda.cuMemSetAccess(va, ctypes.c_size_t(vmm_sz), ctypes.byref(access), ctypes.c_size_t(1)))
        mismatch = _vmm_mismatch(cuda, va, vmm_sz)
    finally:
        # Try every applicable release without masking an earlier failure.
        if mapped:
            release("cuMemUnmap", va, ctypes.c_size_t(vmm_sz))
        release("cuMemRelease", handle)
        if reserved:
            release("cuMemAddressFree", va, ctypes.c_size_t(vmm_sz))
    if mismatch is not None:
        raise RuntimeError(f"VMM roundtrip mismatch at byte {mismatch}")
    if cleanup_errors:
        raise cleanup_errors[0]
    print(f"CUDA_VMM: OK gran_kib={gran.value >> 10}", flush=True)

    _trace("parent cleanup")
    for d in (d_a, d_b, d_c, d_d, d_sum):
        ck("free", cuda.cuMemFree_v2(d))
    ck("ev0_destroy", cuda.cuEventDestroy_v2(ev0))
    ck("ev1_destroy", cuda.cuEventDestroy_v2(ev1))
    ck("stream_destroy", cuda.cuStreamDestroy_v2(stream))
    ck("ctx_destroy", cuda.cuCtxDestroy_v2(ctx))

    # 8. Concurrent 2-process CUDA compute
    _trace("parent cleanup complete")
    ctx_mp = mp.get_context("spawn")
    q = ctx_mp.Queue()
    gate = ctx_mp.Barrier(2, timeout=15)
    procs = [ctx_mp.Process(target=_worker, args=(i, q, gate)) for i in (1, 2)]
    results = []
    try:
        for worker_id, p in enumerate(procs, 1):
            _trace(f"spawn worker={worker_id}")
            p.start()
            _trace(f"spawned worker={worker_id} child={p.pid}")
        for _ in procs:
            try:
                results.append(q.get(timeout=30))
            except Empty as exc:
                raise RuntimeError(
                    f"MULTIPROC_2X: timed out waiting for worker results ({len(results)}/{len(procs)} received)"
                ) from exc
    finally:
        for p in procs:
            if p.pid is None:
                continue
            _trace(f"join child={p.pid}")
            p.join(timeout=15)
            if p.is_alive():
                p.terminate()
                p.join(timeout=5)
            if p.is_alive():
                p.kill()
                p.join(timeout=5)
            _trace(f"child={p.pid} exitcode={p.exitcode}")
        q.close()
        q.cancel_join_thread()
    bad_exits = [(i + 1, p.exitcode) for i, p in enumerate(procs) if p.exitcode != 0]
    if bad_exits:
        raise RuntimeError(f"multiproc worker non-zero exit codes: {bad_exits}")
    results.sort()
    if results != [(1, "OK"), (2, "OK")]:
        raise RuntimeError(f"multiproc failed: {results}")
    print(f"MULTIPROC_2X: OK {results}", flush=True)
    print("GA10X_CUDA_SMOKE_PASS", flush=True)


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:
        print(f"GA10X_CUDA_SMOKE_FAIL: {exc}", file=sys.stderr, flush=True)
        sys.exit(1)
