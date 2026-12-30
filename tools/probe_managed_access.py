#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Compare managed-memory access paths on one visible CUDA GPU.

Run on a quiet, qualified guest with the driver already loaded. Use a short
external deadline and stop on timeout or error.

    timeout -k 2s 30s python3 tools/probe_managed_access.py --run --repetitions 3

Each reader gets a fresh allocation. A CPU copy initializes every byte,
including guards. The existing touch kernel stores 0x39 at 1,024 consecutive
bytes crossing a 2 MiB virtual boundary, one byte per 4 KiB region, or all
4 MiB. Either a CPU copy or a CUDA DtoH copy reads the whole allocation first.
All bytes are checked outside the timed intervals, including warmups.

Times are host wall microseconds, including Python call overhead and, for
free, allocation cleanup. GPU stores and DtoH include synchronization.
GBps means decimal gigabytes per second. GPU rates count logical bytes written.
The virtual span says nothing about physical page size, migration or PCIe
traffic.
"""
import argparse
from contextlib import ExitStack
import ctypes as C
import json
import sys
import time

import cuda_driver_bench as cuda

PAGE = 4096
WINDOW = 2 * cuda.MIB
PAYLOAD = 2 * WINDOW
PAGES = PAYLOAD // PAGE
# Two guard pages plus room to align the payload even for an unaligned base.
SIZE = PAYLOAD + 3 * PAGE
PATTERNS = ("packed", "strided", "dense")
READERS = ("cpu", "dtoh")


def managed_layout(ptr, pattern):
    """Return store offset, count and stride. Counts fit touch's 128-thread blocks."""
    start = PAGE + (-ptr % PAGE)
    if pattern == "packed":
        boundary = WINDOW - (ptr + start) % WINDOW
        return start + boundary - PAGES // 2, PAGES, 1
    if pattern == "strided":
        return start, PAGES, PAGE
    if pattern == "dense":
        return start, PAYLOAD, 1
    raise ValueError("unknown managed access pattern")


def managed_trial(cu, stack, kernel, scratch, pattern, reader, epoch):
    # Page and trial tags never contain the GPU fill or readback poison byte.
    seed = b"".join(bytes((0x80 + epoch, i & 31, (i >> 5) & 31, i >> 10)) * (PAGE // 4)
                    for i in range(SIZE // PAGE))
    C.memset(scratch, 0xff, SIZE)
    with ExitStack() as allocation:
        start = time.perf_counter_ns()
        ptr = cu.get(cuda.DEVICE_PTR, "cuMemAllocManaged", SIZE, cuda.MEM_ATTACH_GLOBAL)
        alloc_us = cuda.elapsed_us(start)
        cu.own(allocation, "cuMemFree_v2", ptr)
        offset, count, stride = managed_layout(ptr, pattern)
        first = ptr + offset
        last = first + (count - 1) * stride
        cpu_us = cuda.time_call(C.memmove, ptr, seed, SIZE)
        with cu.synchronized(stack, allocation):
            start = time.perf_counter_ns()
            cu.launch(kernel, count, cuda.DEVICE_PTR(first), cuda.UINT(stride))
        gpu_us = cuda.elapsed_us(start)
        if reader == "cpu":
            read_us = cuda.time_call(C.memmove, scratch, ptr, SIZE)
        else:
            with cu.synchronized(stack, allocation):
                start = time.perf_counter_ns()
                cu("cuMemcpyDtoH_v2", scratch, ptr, SIZE)
            read_us = cuda.elapsed_us(start)
        free_us = cuda.time_call(allocation.close)

    expected = bytearray(seed)
    expected[offset:offset + stride * count:stride] = b"\x39" * count
    actual = scratch.raw
    if actual != expected:
        bad = next(i for i, (a, b) in enumerate(zip(actual, expected)) if a != b)
        raise cuda.ProbeError("incorrect_data", f"{pattern} {reader} at byte {bad}")
    return dict(pattern=pattern, reader=reader, allocate_us=alloc_us, cpu_first_write_us=cpu_us,
                gpu_write_sync_us=gpu_us, readback_us=read_us, free_us=free_us,
                gpu_write_bytes=count, stride_bytes=stride, gpu_span_bytes=last - first + 1,
                boundaries_2m=last // WINDOW - first // WINDOW,
                gpu_logical_GBps=count / (1000 * gpu_us), readback_GBps=SIZE / (1000 * read_us),
                cpu_first_write_GBps=SIZE / (1000 * cpu_us))


def managed_access(cu, repetitions):
    cu("cuInit", 0)
    if cu.get(cuda.INT, "cuDeviceGetCount") != 1:
        raise cuda.ProbeError("expected_one_visible_gpu", "cuDeviceGetCount")
    cu.select_device()
    rows = []
    scratch = C.create_string_buffer(SIZE)
    with cu.context() as stack:
        kernel = cu.kernel(stack, "touch")
        epoch = 0
        for rep in range(repetitions + 1):
            for pattern in PATTERNS:
                for reader in READERS:
                    row = managed_trial(cu, stack, kernel, scratch, pattern, reader, epoch)
                    if rep:
                        rows.append(dict(repetition=rep, **row))
                    epoch += 1
    return dict(cuda_driver_api=cu.get(cuda.INT, "cuDriverGetVersion"),
                compute_capability=cuda.compute_capability(cu), bytes_per_allocation=SIZE,
                verified_bytes_per_readback=SIZE, warmups_per_case=1, samples=rows)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--run", action="store_true", required=True, help="open the sole visible GPU")
    parser.add_argument("--repetitions", type=int, choices=range(1, 6), default=3)
    args = parser.parse_args(argv)
    if C.sizeof(C.c_void_p) != 8 or cuda.PAGE != PAGE:
        parser.error("requires a 64-bit process with 4 KiB host pages")
    try:
        report = managed_access(cuda.Cuda(0, None), args.repetitions)
    except cuda.PROBE_ERRORS as exc:
        print(json.dumps({"error": cuda.error_record(exc)}), file=sys.stderr)
        return 1
    print(json.dumps(report, allow_nan=False))
    return 0


if __name__ == "__main__":
    sys.exit(main())
