#!/usr/bin/env python3
"""P106 (GP106, sm_61) CUDA Driver API micro-benchmark and smoke check.

Runs the same three measurements as the P106-090 parity report (VRAM D2D copy,
VRAM memset, FP32 FMA) against the active libcuda.so.1 through ctypes — no
torch, no CUDA runtime, no nvcc. PTX is sm_61 so it works on P106-090/P106-100
(compute capability 6.1) as well as newer GPUs through JIT. On an older GPU, such
as the Tesla P100 (6.0), the target is lowered to that GPU's own.

Prints progress lines, then one final JSON line with `passed` and the medians.
Use it on the stock arm for a baseline and inside tools/rmapi_namespace_launcher.py
for the nvidia_rs arm:

Every command that opens /dev/nvidia* carries its own short timeout (AGENTS.md);
a timeout is a stop signal, not something to retry. Single-card example:
    timeout 120 python3 tests/p106/p106_cuda_bench.py --runs 3

Namespace-launcher example (one --gpu-node/--bdf pair per card, the node resolved
from that card's current BDF; see `tests/p106/README.md`):
    timeout 180 python3 tools/rmapi_namespace_launcher.py --gpu-node 0=/dev/nvidia-rs-rmapi-gpu0 \
        --bdf 0=0000:01:00.0 -- python3 tests/p106/p106_cuda_bench.py --runs 3 --json
"""
from __future__ import annotations

import argparse
import ctypes as C
import json
import math
import os
import re
import statistics
import sys
import time
from pathlib import Path

PTX_FMA_SM61 = b""".version 7.0
.target sm_61
.address_size 64
.visible .entry fma_bench(.param .u64 ptr, .param .u32 iters) {
 .reg .u64 %rd<4>; .reg .u32 %r<8>; .reg .f32 %f<5>; .reg .pred %p<2>;
 ld.param.u64 %rd1, [ptr];
 ld.param.u32 %r1, [iters];
 mov.u32 %r2, %ctaid.x; mov.u32 %r3, %ntid.x; mov.u32 %r4, %tid.x;
 mad.lo.u32 %r5, %r2, %r3, %r4;
 cvt.rn.f32.u32 %f1, %r5;
 mov.f32 %f2, 0f3F800001; mov.f32 %f3, 0f3F7FFFFF; mov.f32 %f4, %f1;
 mov.u32 %r6, 0;
LOOP:
 add.u32 %r6, %r6, 1;
 fma.rn.f32 %f4, %f4, %f2, %f3;
 fma.rn.f32 %f4, %f4, %f2, %f3;
 fma.rn.f32 %f4, %f4, %f2, %f3;
 fma.rn.f32 %f4, %f4, %f2, %f3;
 fma.rn.f32 %f4, %f4, %f2, %f3;
 fma.rn.f32 %f4, %f4, %f2, %f3;
 fma.rn.f32 %f4, %f4, %f2, %f3;
 fma.rn.f32 %f4, %f4, %f2, %f3;
 setp.lt.u32 %p1, %r6, %r1;
 @%p1 bra LOOP;
 mul.wide.u32 %rd2, %r5, 4; add.u64 %rd3, %rd1, %rd2; st.global.f32 [%rd3], %f4;
 ret;
}
"""

STAGE = "start"
T0 = 0.0


def ptx_for(cc: tuple[int, int]) -> bytes:
    """The FMA kernel for this compute capability: CUDA refuses PTX with a newer target than the GPU."""
    if cc >= (6, 1):
        return PTX_FMA_SM61
    return PTX_FMA_SM61.replace(b".target sm_61\n", b".target sm_%d%d\n" % cc)


def advisory(message: str, stream=None) -> None:
    """Write non-verdict output without letting a closed stream hide the result.

    Progress, device banners and final summaries are advisory: with --json the
    stream is stderr and a closed/broken pipe must not abort cleanup or the
    final JSON line on stdout.
    """
    try:
        print(message, file=stream or sys.stdout, flush=True)
    except (OSError, ValueError):
        pass


def stage(name: str, stream=None) -> None:
    global STAGE
    STAGE = name
    # Progress goes to the selected stream: stderr when --json is set, so stdout
    # stays a single JSON document for any consumer. Progress is advisory: a
    # closed/broken stream must not escape the cleanup path and skip releases.
    advisory(f"[{time.time() - T0:6.2f}s] [p106-bench] {name}", stream)


def load_cuda():
    for name in ("libcuda.so.1", "libcuda.so"):
        try:
            return C.CDLL(name)
        except OSError:
            continue
    raise RuntimeError("libcuda.so.1 not found")


def bind(cuda, name: str, restype, argtypes):
    fn = getattr(cuda, name)
    fn.restype = restype
    fn.argtypes = argtypes
    return fn


def ck(rc: int, what: str) -> None:
    if rc != 0:
        raise RuntimeError(f"{what} failed with CUDA status {rc}")


def select_device(cuda, bdf: str | None) -> int:
    dev = C.c_int()
    if bdf:
        by_bdf = bind(cuda, "cuDeviceGetByPCIBusId", C.c_int, [C.POINTER(C.c_int), C.c_char_p])
        rc = by_bdf(C.byref(dev), bdf.encode())
        ck(rc, f"cuDeviceGetByPCIBusId({bdf})")
    else:
        get = bind(cuda, "cuDeviceGet", C.c_int, [C.POINTER(C.c_int), C.c_int])
        ck(get(C.byref(dev), 0), "cuDeviceGet(0)")
    return dev.value


def device_name(cuda, dev: int) -> str:
    name = C.create_string_buffer(128)
    get_name = bind(cuda, "cuDeviceGetName", C.c_int, [C.c_char_p, C.c_int, C.c_int])
    ck(get_name(name, 128, dev), "cuDeviceGetName")
    return name.value.decode(errors="replace")


def main(argv: list[str] | None = None) -> int:
    global T0
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--bdf", help="select the card by PCI BDF (default: CUDA device 0)")
    ap.add_argument("--size-mib", type=int, default=256, help="buffer size for D2D/memset (MiB)")
    ap.add_argument("--runs", type=int, default=3, help="timed launches per metric")
    ap.add_argument("--blocks", type=int, default=1024)
    ap.add_argument("--threads", type=int, default=256)
    ap.add_argument("--iters", type=int, default=500_000)
    ap.add_argument("--json", action="store_true", help="print the final JSON line only (plus progress on stderr)")
    ap.add_argument("--ready-file",
                    help="write this file once the device is open and the CUDA context exists "
                         "(the suite's three-card runner waits for it before opening the next card)")
    ap.add_argument("--release-file",
                    help="hold the live CUDA context until this file exists (the three-card runner "
                         "writes it only after every card reported ready and is still alive)")
    ap.add_argument("--release-timeout", type=int, default=120,
                    help="seconds to wait for --release-file before failing the hold")
    ap.add_argument("--self-test", action="store_true", help="validate the embedded PTX targets sm_61 and exit")
    args = ap.parse_args(argv)
    if args.self_test:
        # Keep this PTX check local so this command works without p106_hw_suite.py.
        directives = re.sub(rb"//[^\n]*|/\*[\s\S]*?\*/", b" ", PTX_FMA_SM61)
        targets = re.findall(rb"^[ \t]*\.target[ \t]+([^,\s]+)", directives, re.M)
        ok = targets == [b"sm_61"] and bool(re.search(
            rb"^[ \t]*(?:\.visible[ \t]+)?\.entry[ \t]+fma_bench\s*\([^()]*\)\s*\{",
            directives, re.M,
        ))
        ok = ok and PTX_FMA_SM61.count(b"fma.rn.f32") == 8

        class BrokenStream:
            def write(self, _data):
                raise BrokenPipeError("closed progress stream")

            def flush(self):
                raise ValueError("closed progress stream")

        try:
            stage("self-test", BrokenStream())
            advisory("banner", BrokenStream())
            guarded = True
        except (OSError, ValueError):
            guarded = False
        ok = ok and guarded
        if not 1 <= args.release_timeout <= 3600:
            ok = False
        print(json.dumps({"passed": ok, "ptx_target": "sm_61",
                          "progress_guard": guarded}))
        return 0 if ok else 1

    # The parity report and progress logs are guarded by an external `timeout`
    # (see tests/p106/README.md); this watchdog only dumps thread state if a
    # stage stalls so a hang is diagnosable without retrying.
    import threading
    stop_dump = threading.Event()

    def watchdog():
        last = STAGE
        stalled = 0.0
        while not stop_dump.wait(1.0):
            if STAGE != last:
                last, stalled = STAGE, 0.0
                continue
            stalled += 1.0
            if stalled in (12.0, 30.0, 60.0):
                advisory(f"[p106-bench] WATCHDOG stalled stage={STAGE!r} for {int(stalled)}s", sys.stderr)
    threading.Thread(target=watchdog, daemon=True).start()

    out = sys.stderr if args.json else sys.stdout
    T0 = time.time()
    result: dict = {"passed": False, "stage": STAGE, "d2d_verified": False, "memset_verified": False,
                    "fma_nonzero": False, "fma_finite": False}
    if not 1 <= args.release_timeout <= 3600:
        raise SystemExit("--release-timeout must be in 1..=3600")
    if args.runs < 1:
        raise SystemExit("--runs must be >= 1")
    # Validate every launch/allocation parameter against the exact ctypes widths
    # before any CUDA call: --iters/--blocks/--threads/--size-mib otherwise
    # silently narrow on the way into c_uint/c_size_t while the Python-side
    # operation and bandwidth numerators keep the oversized original values.
    if not 1 <= args.iters <= 0xFFFFFFFF:
        raise SystemExit("--iters must be in 1..=0xffffffff")
    if not 1 <= args.blocks <= 0xFFFFFFFF or not 1 <= args.threads <= 0xFFFFFFFF:
        raise SystemExit("--blocks and --threads must be in 1..=0xffffffff")
    size_max = (1 << (8 * C.sizeof(C.c_size_t))) - 1
    if not 1 <= args.size_mib <= size_max // (1024 * 1024):
        raise SystemExit("--size-mib must be >= 1 and its byte size must fit c_size_t")
    size = args.size_mib * 1024 * 1024
    if size < 2 * 65536:
        raise SystemExit("--size-mib must hold the 64 KiB head and tail samples")
    launched_precheck = args.blocks * args.threads
    if launched_precheck > size_max // 4:
        raise SystemExit("--blocks*--threads output floats must fit c_size_t")
    # The FMA kernel writes 4 bytes per launched thread into buffer `a`; the
    # output clear/read must stay inside the allocation.
    if 4 * launched_precheck > size:
        raise SystemExit("--blocks*--threads*4 output bytes must fit --size-mib")

    cuda = None
    ctx = C.c_void_p()
    ctx_destroy = None
    ctx_created = False
    ctx_destroyed = False
    a = C.c_uint64()
    b = C.c_uint64()
    held = {"a": False, "b": False}
    alloc = None
    free = None
    failure = None
    cleanup_errors: list[str] = []
    try:
        cuda = load_cuda()
        cu_init = bind(cuda, "cuInit", C.c_int, [C.c_uint])
        ck(cu_init(0), "cuInit")
        dev = select_device(cuda, args.bdf)
        result["device"] = device_name(cuda, dev)
        result["bdf"] = (args.bdf or "").lower() or None
        # Read the selected device's PCI bus id and UUID back: the launch then proves
        # which physical card ran (a namespace launcher passes a node and a BDF
        # separately, and the driver owns the BDF->node mapping).
        get_pci_id = bind(cuda, "cuDeviceGetPCIBusId", C.c_int, [C.c_char_p, C.c_int, C.c_int])
        pci_buf = C.create_string_buffer(32)
        ck(get_pci_id(pci_buf, 32, dev), "cuDeviceGetPCIBusId")
        actual_bdf = pci_buf.value.decode(errors="replace").lower()
        result["pci_bdf"] = actual_bdf
        result["bdf_verified"] = bool(args.bdf) and actual_bdf == args.bdf.lower()
        if args.bdf and not result["bdf_verified"]:
            raise RuntimeError(
                f"--bdf {args.bdf} but the selected CUDA device reports PCI {actual_bdf}")
        uuid_buf = (C.c_ubyte * 16)()
        try:
            get_uuid = bind(cuda, "cuDeviceGetUuid", C.c_int, [C.POINTER(C.c_ubyte), C.c_int])
            if get_uuid(uuid_buf, dev) == 0:
                raw = bytes(uuid_buf).hex()
                result["uuid"] = (f"{raw[0:8]}-{raw[8:12]}-{raw[12:16]}-"
                                  f"{raw[16:20]}-{raw[20:32]}")
        except AttributeError:
            pass
        for attr, key in ((75, "cc_major"), (76, "cc_minor"), (16, "sm_count")):
            val = C.c_int()
            get_attr = bind(cuda, "cuDeviceGetAttribute", C.c_int, [C.POINTER(C.c_int), C.c_int, C.c_int])
            if get_attr(C.byref(val), attr, dev) == 0:
                result[key] = val.value
        total = C.c_size_t()
        ck(bind(cuda, "cuDeviceTotalMem_v2", C.c_int, [C.POINTER(C.c_size_t), C.c_int])(C.byref(total), dev),
           "cuDeviceTotalMem_v2")
        result["total_mib"] = total.value // (1024 * 1024)
        advisory(f"[p106-bench] device={result['device']} cc={result.get('cc_major')}.{result.get('cc_minor')} "
                 f"sm={result.get('sm_count')} vram={result['total_mib']}MiB", out)

        # Bound first: the cleanup below must be able to destroy any created context.
        ctx_destroy = bind(cuda, "cuCtxDestroy_v2", C.c_int, [C.c_void_p])
        ck(bind(cuda, "cuCtxCreate_v2", C.c_int, [C.POINTER(C.c_void_p), C.c_uint, C.c_int])(
            C.byref(ctx), 0, dev), "cuCtxCreate_v2")
        ctx_created = True
        result["context_created"] = True
        if args.ready_file:
            # The device is open and its context exists: let a multi-card runner start
            # the next card only now (stop rule enforced between GPU opens).
            try:
                ready = Path(args.ready_file)
                ready.parent.mkdir(parents=True, exist_ok=True)
                ready.write_text(f"{os.getpid()}\n", encoding="utf-8")
            except OSError as exc:
                raise RuntimeError(f"cannot write --ready-file {args.ready_file}: {exc}") from exc
        alloc = bind(cuda, "cuMemAlloc_v2", C.c_int, [C.POINTER(C.c_uint64), C.c_size_t])
        free = bind(cuda, "cuMemFree_v2", C.c_int, [C.c_uint64])
        d2d = bind(cuda, "cuMemcpyDtoD_v2", C.c_int, [C.c_uint64, C.c_uint64, C.c_size_t])
        d2h = bind(cuda, "cuMemcpyDtoH_v2", C.c_int, [C.c_void_p, C.c_uint64, C.c_size_t])
        h2d = bind(cuda, "cuMemcpyHtoD_v2", C.c_int, [C.c_uint64, C.c_void_p, C.c_size_t])
        mset = bind(cuda, "cuMemsetD8_v2", C.c_int, [C.c_uint64, C.c_ubyte, C.c_size_t])
        sync = bind(cuda, "cuCtxSynchronize", C.c_int, [])
        mod_load = bind(cuda, "cuModuleLoadData", C.c_int, [C.POINTER(C.c_void_p), C.c_void_p])
        get_fn = bind(cuda, "cuModuleGetFunction", C.c_int, [C.POINTER(C.c_void_p), C.c_void_p, C.c_char_p])
        launch = bind(cuda, "cuLaunchKernel", C.c_int, [
            C.c_void_p, C.c_uint, C.c_uint, C.c_uint, C.c_uint, C.c_uint, C.c_uint, C.c_uint,
            C.c_void_p, C.POINTER(C.c_void_p), C.c_void_p])

        stage("alloc", out)
        ck(alloc(C.byref(a), size), "alloc a")
        held["a"] = True
        ck(alloc(C.byref(b), size), "alloc b")
        held["b"] = True

        def timed(fn, prepare, verify):
            # The first failed verification stops all further GPU work, also so that a
            # three-card runner sees this launcher exit instead of a live failed card.
            samples = []
            for _ in range(args.runs):
                prepare()
                ck(sync(), "sync prepare")
                t = time.perf_counter()
                fn()
                ck(sync(), "sync")
                samples.append(time.perf_counter() - t)
                if not verify():
                    raise RuntimeError(f"verification failed: {STAGE}")
            return samples

        # D2D copy + correctness: dst is poisoned before every timed sample and
        # the copied head and tail are verified after it, outside the measured
        # interval, so skipped work cannot pass on an earlier sample's output.
        stage("d2d", out)
        sample_head = (C.c_ubyte * 65536)()
        sample_tail = (C.c_ubyte * 65536)()

        def d2d_prepare():
            ck(mset(a, 0x5A, size), "memset a")
            ck(mset(b, 0x00, size), "memset b")

        def d2d_verify():
            # Verify the head before reading the tail into a separate buffer.
            ck(d2h(sample_head, b, len(sample_head)), "d2h check head")
            head_ok = all(v == 0x5A for v in sample_head)
            ck(d2h(sample_tail, b.value + size - len(sample_tail), len(sample_tail)), "d2h check tail")
            tail_ok = all(v == 0x5A for v in sample_tail)
            return head_ok and tail_ok

        d2d_samples = timed(lambda: ck(d2d(b, a, size), "d2d copy"),
                            d2d_prepare, d2d_verify)
        result["d2d_samples_gbps"] = [round(size / s / 1e9, 3) for s in d2d_samples]
        result["d2d_gbps"] = round(statistics.median(size / s for s in d2d_samples) / 1e9, 3)
        result["d2d_verified"] = True

        stage("memset", out)
        sample2 = (C.c_ubyte * 4096)()
        poison = (C.c_ubyte * 4096)()

        def memset_prepare():
            # Not with cuMemsetD8 itself: a memset that stops writing must not pass on old data.
            ck(h2d(a, poison, len(poison)), "h2d memset poison")

        def memset_verify():
            ck(d2h(sample2, a, len(sample2)), "d2h memset check")
            return all(v == 0x22 for v in sample2)

        memset_samples = timed(lambda: ck(mset(a, 0x22, size), "memset"),
                               memset_prepare, memset_verify)
        result["memset_samples_gbps"] = [round(size / s / 1e9, 3) for s in memset_samples]
        result["memset_gbps"] = round(statistics.median(size / s for s in memset_samples) / 1e9, 3)
        result["memset_verified"] = True

        stage("fma", out)
        mod = C.c_void_p()
        fn = C.c_void_p()
        ptx = ptx_for((result.get("cc_major", 6), result.get("cc_minor", 1)))
        ck(mod_load(C.byref(mod), ptx), "cuModuleLoadData fma_bench")
        ck(get_fn(C.byref(fn), mod, b"fma_bench"), "cuModuleGetFunction fma_bench")
        aref = C.c_uint64(a.value)
        iref = C.c_uint32(args.iters)
        kargs = (C.c_void_p * 2)(C.cast(C.pointer(aref), C.c_void_p), C.cast(C.pointer(iref), C.c_void_p))

        def run_fma():
            ck(launch(fn.value, args.blocks, 1, 1, args.threads, 1, 1, 0, None, kargs, None), "launch fma_bench")

        # The kernel writes one float per launched thread: clear exactly that many
        # and verify only the launched output (up to the 4096-float read limit), so
        # an untouched 0x22 memset pattern can never satisfy the FMA checks.
        launched = args.blocks * args.threads
        checked = min(4096, launched)
        host_out = (C.c_float * checked)()

        def fma_prepare():
            ck(mset(a, 0, 4 * launched), "clear fma output")

        def fma_verify():
            ck(d2h(host_out, a, C.sizeof(host_out)), "d2h fma output")
            nonzero = all(v != 0.0 for v in host_out)
            finite = all(math.isfinite(v) for v in host_out)
            result["fma_nonzero"], result["fma_finite"] = nonzero, finite
            return nonzero and finite

        fma_prepare()
        ck(sync(), "sync prepare fma")
        run_fma()
        ck(sync(), "sync warmup fma")
        fma_samples = timed(run_fma, fma_prepare, fma_verify)
        flops = launched * args.iters * 8 * 2
        result["fma_samples_tflops"] = [round(flops / s / 1e12, 3) for s in fma_samples]
        result["fma_tflops"] = round(statistics.median(flops / s for s in fma_samples) / 1e12, 3)
        result["fma_checked"] = checked
        if args.release_file:
            # Hold the live CUDA context for the three-card overlap check: the
            # runner writes this file only after every card reported ready and
            # every launcher is still alive, so exit-after-cleanup cannot be
            # mistaken for a concurrent open. Bounded; a missing release fails.
            stage("release-wait", out)
            release = Path(args.release_file)
            deadline = time.monotonic() + args.release_timeout
            while not release.exists():
                if time.monotonic() >= deadline:
                    raise RuntimeError(
                        f"release file {release} not seen within {args.release_timeout}s")
                time.sleep(0.05)
            result["release_observed"] = True
    except Exception as exc:
        failure = f"{type(exc).__name__}: {exc}"
        result["error"] = failure
        result["stage"] = STAGE
    finally:
        # Release every acquired resource even when an earlier step failed; a
        # failing free never prevents the remaining cleanup.
        stage("cleanup", out)
        if free is not None:
            for name, ptr in (("a", a), ("b", b)):
                if not held[name]:
                    continue
                try:
                    rc = free(ptr)
                    if rc != 0:
                        cleanup_errors.append(f"cuMemFree({name}) rc={rc}")
                except Exception as exc:
                    cleanup_errors.append(f"cuMemFree({name}) raised {exc}")
        if ctx_destroy is not None and ctx_created:
            try:
                rc = ctx_destroy(ctx)
                if rc == 0:
                    ctx_destroyed = True
                else:
                    cleanup_errors.append(f"cuCtxDestroy_v2 rc={rc}")
            except Exception as exc:
                cleanup_errors.append(f"cuCtxDestroy_v2 raised {exc}")
        result["cleanup_errors"] = cleanup_errors
        result["context_destroyed"] = ctx_destroyed
        stop_dump.set()
    result["passed"] = bool(
        failure is None and result.get("d2d_verified") and result.get("memset_verified")
        and result.get("fma_nonzero") and result.get("fma_finite")
        and ctx_destroyed and not cleanup_errors
    )
    result["runs"] = args.runs
    result["size_mib"] = args.size_mib
    result["iters"] = args.iters
    if failure is None:
        result["stage"] = "done"
    advisory(f"[p106-bench] device={result.get('device')} D2D={result.get('d2d_gbps')} GB/s "
             f"memset={result.get('memset_gbps')} GB/s FMA={result.get('fma_tflops')} TFLOP/s "
             f"passed={result['passed']}" + (f" error={failure}" if failure else ""), out)
    print(json.dumps(result, sort_keys=True), flush=True)
    return 0 if result["passed"] else 1

if __name__ == "__main__":
    raise SystemExit(main())
