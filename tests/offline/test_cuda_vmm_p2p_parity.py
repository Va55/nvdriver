# SPDX-License-Identifier: MIT
"""Offline CPU-stub tests for tools/cuda_vmm_p2p_parity.c."""

import errno
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "tools" / "cuda_vmm_p2p_parity.c"

STUB_C = r"""
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

typedef int CUresult;
typedef int CUdevice;
typedef void *CUcontext;
typedef void *CUmodule;
typedef void *CUfunction;
typedef void *CUstream;
typedef void *CUevent;
typedef void *CUmemoryPool;
typedef uint64_t CUdeviceptr;
typedef uint64_t CUmemGenericAllocationHandle;

typedef struct { int type; int id; } CUmemLocation_local;
typedef struct {
    int type;
    int requestedHandleTypes;
    CUmemLocation_local location;
    void *win32HandleMetaData;
    struct { unsigned char compressionType; unsigned char gpuDirectRDMACapable; unsigned short usage; unsigned char reserved[4]; } allocFlags;
} CUmemAllocationProp_local;
typedef struct { CUmemLocation_local location; unsigned long long flags; } CUmemAccessDesc_local;

extern int __real_close(int fd);
int __wrap_close(int fd) {
    int rc = __real_close(fd);
    if (getenv("FAIL_CLOSE")) {
        errno = EIO;
        return -1;
    }
    return rc;
}

extern void *__real_dlopen(const char *filename, int flags);
void *__wrap_dlopen(const char *filename, int flags) {
    if (filename && strstr(filename, "libcuda.so") != NULL) {
        return __real_dlopen(NULL, RTLD_NOW);
    }
    return __real_dlopen(filename, flags);
}

static int env_int(const char *name) {
    const char *v = getenv(name);
    return (v && *v) ? atoi(v) : 0;
}

typedef struct {
    uint8_t *buf;
    size_t size;
    int refs;
} VmmHandle;

#define MAX_HANDLES 16
static VmmHandle g_handles[MAX_HANDLES];
static int g_handle_count = 0;

typedef struct {
    uint8_t *base;
    size_t size;
    uint8_t *mapped[2];
    size_t mapped_len[2];
} VaRange;

#define MAX_VAS 16
static VaRange g_vas[MAX_VAS];
static int g_va_count = 0;

static CUcontext g_cur_ctx = NULL;
static int g_last_ctx_failed = 0;
static int g_bad_op_after_ctx_fail = 0;
static int g_launch_count = 0;
static int g_ctx_destroys = 0;
static int g_vmm_unmaps = 0;
static int g_vmm_releases = 0;
static int g_vmm_va_frees = 0;
static int g_stream_destroys = 0;
static int g_event_destroys = 0;
static int g_vmm_ctx1_launches = 0;
static int g_pool_allocs = 0;
static int g_pool_frees = 0;
static int g_event_records = 0;
static int g_stream1_synced = 0;
static int g_sync1_before_pool_free = 0;
static int g_ctx0_after_pool_alloc = 0;

CUresult cuInit(unsigned int flags) { (void)flags; return 0; }
CUresult cuDeviceGetCount(int *c) { *c = 2; return 0; }
CUresult cuDeviceGet(CUdevice *d, int ord) { *d = ord; return 0; }
CUresult cuDeviceGetPCIBusId(char *bdf, int len, CUdevice dev) {
    snprintf(bdf, (size_t)len, "0000:0%d:00.0", dev + 1);
    return 0;
}
CUresult cuDeviceCanAccessPeer(int *can, CUdevice a, CUdevice b) {
    (void)a; (void)b;
    *can = 1;
    return 0;
}
CUresult cuDeviceGetAttribute(int *val, int attr, CUdevice dev) {
    if (attr == 75) { *val = 7; return 0; }
    if (attr == 76) { *val = 0; return 0; }
    if (attr == 103 && dev == 0) {
        int fail = env_int("FAIL_ATTR_FD0");
        if (fail) return fail;
        *val = 1;
        return 0;
    }
    *val = 1;
    return 0;
}
CUresult cuCtxCreate_v2(CUcontext *ctx, unsigned int flags, CUdevice dev) {
    (void)flags;
    *ctx = (CUcontext)(uintptr_t)(0x100 + dev);
    g_cur_ctx = *ctx;
    return 0;
}
CUresult cuCtxDestroy_v2(CUcontext ctx) {
    (void)ctx;
    g_ctx_destroys++;
    int fail = env_int("FAIL_CTX_DESTROY");
    if (fail && g_ctx_destroys == 1) return fail;
    return 0;
}
CUresult cuCtxSetCurrent(CUcontext ctx) {
    g_last_ctx_failed = 0;
    if (ctx == (CUcontext)(uintptr_t)0x101) {
        g_vmm_ctx1_launches++;
        int fail_at = env_int("FAIL_CTX1_AT");
        if (fail_at && g_vmm_ctx1_launches == fail_at) {
            g_last_ctx_failed = 1;
            return 201;
        }
    } else if (ctx == (CUcontext)(uintptr_t)0x100 && g_pool_allocs > 0) {
        g_ctx0_after_pool_alloc++;
        int fail_n = env_int("FAIL_CTX0_AFTER_POOL_N");
        if (fail_n && g_ctx0_after_pool_alloc <= fail_n) {
            g_last_ctx_failed = 1;
            return 201;
        }
    }
    g_cur_ctx = ctx;
    return 0;
}
CUresult cuCtxSynchronize(void) { return 0; }
CUresult cuModuleLoadData(CUmodule *mod, const void *img) {
    (void)img;
    *mod = (CUmodule)(uintptr_t)(0x200 + (uintptr_t)g_cur_ctx);
    return 0;
}
CUresult cuModuleUnload(CUmodule mod) { (void)mod; return 0; }
CUresult cuModuleGetFunction(CUfunction *fn, CUmodule mod, const char *name) {
    (void)mod;
    if (strcmp(name, "vmm_write_pattern") == 0) *fn = (CUfunction)(uintptr_t)1;
    else if (strcmp(name, "vmm_transform_inplace") == 0) *fn = (CUfunction)(uintptr_t)2;
    else return 500;
    return 0;
}

CUresult cuMemGetAllocationGranularity(size_t *gran, const CUmemAllocationProp_local *prop, int opt) {
    (void)prop; (void)opt;
    int fail = env_int("FAIL_GRAN");
    if (fail) return fail;
    /* Keep tests fast (64 KiB granularity -> 2 MiB chunks still fine on CPU). */
    *gran = 64u * 1024u;
    return 0;
}
CUresult cuMemAddressReserve(CUdeviceptr *ptr, size_t size, size_t align, CUdeviceptr addr, unsigned long long flags) {
    (void)align; (void)addr; (void)flags;
    if (g_va_count >= MAX_VAS) return 2;
    uint8_t *buf = calloc(1, size);
    if (!buf) return 2;
    int idx = g_va_count++;
    g_vas[idx].base = buf;
    g_vas[idx].size = size;
    *ptr = (CUdeviceptr)(uintptr_t)buf;
    return 0;
}
CUresult cuMemAddressFree(CUdeviceptr ptr, size_t size) {
    (void)size;
    g_vmm_va_frees++;
    free((void *)(uintptr_t)ptr);
    int fail = env_int("FAIL_VMM_FREEVA");
    if (fail && g_vmm_va_frees == 1) return fail;
    return 0;
}
CUresult cuMemCreate(CUmemGenericAllocationHandle *h, size_t size, const CUmemAllocationProp_local *prop, unsigned long long flags) {
    (void)prop; (void)flags;
    if (g_handle_count >= MAX_HANDLES) return 2;
    uint8_t *buf = calloc(1, size);
    if (!buf) return 2;
    int idx = g_handle_count++;
    g_handles[idx].buf = buf;
    g_handles[idx].size = size;
    g_handles[idx].refs = 1;
    *h = (CUmemGenericAllocationHandle)(idx + 1);
    return 0;
}
CUresult cuMemRelease(CUmemGenericAllocationHandle h) {
    g_vmm_releases++;
    int idx = (int)h - 1;
    if (idx >= 0 && idx < g_handle_count) {
        g_handles[idx].refs--;
        if (g_handles[idx].refs == 0 && g_handles[idx].buf) {
            free(g_handles[idx].buf);
            g_handles[idx].buf = NULL;
        }
    }
    int fail = env_int("FAIL_FD_RELEASE");
    if (fail && g_vmm_releases == 3) return fail;
    return 0;
}

/* Alias VA writes directly to the backing handle buffer for IPC export/import parity. */
static CUdeviceptr g_fd_va_exp = 0;
static CUdeviceptr g_fd_va_imp = 0;
static size_t g_fd_va_size = 0;

CUresult cuMemMap(CUdeviceptr ptr, size_t size, size_t off, CUmemGenericAllocationHandle h, unsigned long long flags) {
    (void)off; (void)flags;
    int idx = (int)h - 1;
    if (idx >= 0 && idx < g_handle_count && g_handles[idx].refs >= 2) {
        if (g_fd_va_exp == 0) {
            g_fd_va_exp = ptr;
            g_fd_va_size = size;
        } else {
            g_fd_va_imp = ptr;
        }
    }
    return 0;
}
CUresult cuMemUnmap(CUdeviceptr ptr, size_t size) {
    (void)ptr; (void)size;
    g_vmm_unmaps++;
    int fail = env_int("FAIL_VMM_UNMAP");
    if (fail && g_vmm_unmaps == 1) return fail;
    return 0;
}
CUresult cuMemSetAccess(CUdeviceptr ptr, size_t size, const CUmemAccessDesc_local *desc, size_t count) {
    (void)ptr; (void)size; (void)desc; (void)count;
    return 0;
}
CUresult cuMemGetAccess(unsigned long long *flags, const CUmemLocation_local *loc, CUdeviceptr ptr) {
    (void)loc; (void)ptr;
    *flags = 3;
    return 0;
}
CUresult cuMemExportToShareableHandle(void *out, CUmemGenericAllocationHandle h, int type, unsigned long long flags) {
    (void)type; (void)flags;
    int fd = dup(0);
    if (fd < 0) return 1;
    *(int *)out = fd;
    int idx = (int)h - 1;
    if (idx >= 0 && idx < g_handle_count) {
        g_handles[idx].refs++;
    }
    return 0;
}
CUresult cuMemImportFromShareableHandle(CUmemGenericAllocationHandle *h, void *os_handle, int type) {
    (void)os_handle; (void)type;
    /* Return handle 3 (the exported handle). */
    *h = (CUmemGenericAllocationHandle)g_handle_count;
    return 0;
}

CUresult cuDeviceGetDefaultMemPool(CUmemoryPool *pool, CUdevice dev) {
    (void)dev;
    *pool = (CUmemoryPool)(uintptr_t)0x900;
    return 0;
}
CUresult cuMemPoolSetAccess(CUmemoryPool pool, const CUmemAccessDesc_local *desc, size_t count) {
    (void)pool; (void)desc; (void)count;
    return 0;
}
CUresult cuMemPoolGetAccess(int *flags, CUmemoryPool pool, CUmemLocation_local *loc) {
    (void)pool; (void)loc;
    int fail = env_int("FAIL_POOL_GETACCESS");
    *flags = 3;
    return fail ? fail : 0;
}
CUresult cuMemAllocAsync(CUdeviceptr *dptr, size_t bytes, CUstream s) {
    (void)s;
    void *p = calloc(1, bytes);
    if (!p) return 2;
    g_pool_allocs++;
    *dptr = (CUdeviceptr)(uintptr_t)p;
    return 0;
}
CUresult cuMemFreeAsync(CUdeviceptr dptr, CUstream s) {
    (void)s;
    if (g_last_ctx_failed) g_bad_op_after_ctx_fail++;
    g_pool_frees++;
    if (g_stream1_synced) g_sync1_before_pool_free = 1;
    free((void *)(uintptr_t)dptr);
    return 0;
}
CUresult cuStreamCreate(CUstream *s, unsigned int flags) {
    (void)flags;
    *s = g_cur_ctx;
    return 0;
}
CUresult cuStreamDestroy_v2(CUstream s) {
    (void)s;
    g_stream_destroys++;
    int fail = env_int("FAIL_POOL_STREAM_DESTROY");
    if (fail && g_stream_destroys == 1) return fail;
    return 0;
}
CUresult cuStreamSynchronize(CUstream s) {
    if (g_last_ctx_failed || s != g_cur_ctx) {
        g_bad_op_after_ctx_fail++;
        return 201;
    }
    if (s == (CUstream)(uintptr_t)0x101) {
        static int s1_calls = 0;
        s1_calls++;
        int fail = env_int("FAIL_STREAM1_SYNC_ONCE");
        if (fail && s1_calls == 1) return fail;
        if (s1_calls <= env_int("FAIL_STREAM1_SYNC_N")) return 700;
        if (g_stream_destroys) g_bad_op_after_ctx_fail++;
        g_stream1_synced = 1;
    }
    return 0;
}
CUresult cuStreamWaitEvent(CUstream s, CUevent ev, unsigned int flags) {
    (void)s; (void)ev; (void)flags;
    if (g_last_ctx_failed) g_bad_op_after_ctx_fail++;
    return 0;
}
CUresult cuEventCreate(CUevent *ev, unsigned int flags) {
    (void)flags;
    static int eid = 0;
    *ev = (CUevent)(uintptr_t)(0x500 + (++eid));
    return 0;
}
CUresult cuEventDestroy_v2(CUevent ev) {
    (void)ev;
    g_event_destroys++;
    return 0;
}
CUresult cuEventRecord(CUevent ev, CUstream s) {
    (void)ev; (void)s;
    g_event_records++;
    int fail = env_int("FAIL_EV1_RECORD");
    if (fail && g_event_records == 2) return fail;
    return 0;
}

CUresult cuMemcpyDtoH_v2(void *dst, CUdeviceptr src, size_t bytes) {
    if (g_last_ctx_failed) g_bad_op_after_ctx_fail++;
    memcpy(dst, (const void *)(uintptr_t)src, bytes);
    return 0;
}
CUresult cuMemcpyDtoHAsync_v2(void *dst, CUdeviceptr src, size_t bytes, CUstream s) {
    (void)s;
    if (g_last_ctx_failed) g_bad_op_after_ctx_fail++;
    memcpy(dst, (const void *)(uintptr_t)src, bytes);
    return 0;
}
CUresult cuLaunchKernel(CUfunction f,
                        unsigned int gx, unsigned int gy, unsigned int gz,
                        unsigned int bx, unsigned int by, unsigned int bz,
                        unsigned int shared, CUstream s,
                        void **params, void **extra) {
    (void)gx; (void)gy; (void)gz; (void)bx; (void)by; (void)bz;
    (void)shared; (void)s; (void)extra;
    if (g_last_ctx_failed) g_bad_op_after_ctx_fail++;
    g_launch_count++;
    CUdeviceptr ptr = *(CUdeviceptr *)params[0];
    /* Alias va_imp to va_exp so GPU 1 transforms the shared IPC allocation. */
    if (g_fd_va_imp && ptr == g_fd_va_imp) {
        ptr = g_fd_va_exp;
    }
    uint32_t *buf = (uint32_t *)(uintptr_t)ptr;
    uint32_t count = *(uint32_t *)params[1];
    if ((uintptr_t)f == 1) {
        uint32_t w_xor = *(uint32_t *)params[2];
        uint32_t w_mul = *(uint32_t *)params[3];
        for (uint32_t i = 0; i < count; i++) {
            buf[i] = (i * w_mul) ^ w_xor;
        }
    } else if ((uintptr_t)f == 2) {
        uint32_t t_xor = *(uint32_t *)params[2];
        uint32_t t_add = *(uint32_t *)params[3];
        for (uint32_t i = 0; i < count; i++) {
            buf[i] = (buf[i] ^ t_xor) + (i * 17u + t_add);
        }
    } else {
        return 500;
    }
    return 0;
}

__attribute__((destructor))
static void dump_counters(void) {
    fprintf(stderr,
            "STUB_COUNTERS bad_after_ctx=%d ctx_destroys=%d streams=%d events=%d unmaps=%d releases=%d va_frees=%d pool_allocs=%d pool_frees=%d sync1_before_free=%d\n",
            g_bad_op_after_ctx_fail, g_ctx_destroys,
            g_stream_destroys, g_event_destroys,
            g_vmm_unmaps, g_vmm_releases, g_vmm_va_frees,
            g_pool_allocs, g_pool_frees, g_sync1_before_pool_free);
}
"""


def _build_probe(tmpdir: Path) -> Path:
    stub = tmpdir / "stub.c"
    probe = tmpdir / "cuda_vmm_p2p_parity"
    stub.write_text(STUB_C, encoding="utf-8")
    cc = os.environ.get("CC", "cc")
    subprocess.run(
        [
            cc,
            "-O2",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-rdynamic",
            "-Wl,--wrap=dlopen",
            "-Wl,--wrap=close",
            "-I",
            str(ROOT / "tools"),
            str(SOURCE),
            str(stub),
            "-ldl",
            "-o",
            str(probe),
        ],
        check=True,
        timeout=60,
    )
    return probe


class CudaVmmP2pParityTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls._tmpdir = tempfile.TemporaryDirectory(prefix="nvdriver-vmm-p2p-")
        cls.addClassCleanup(cls._tmpdir.cleanup)
        cls.probe = _build_probe(Path(cls._tmpdir.name))

    def _run_probe(self, extra_env=None):
        env = dict(os.environ)
        if extra_env:
            env.update(extra_env)
        res = subprocess.run(
            [str(self.probe)],
            capture_output=True,
            text=True,
            env=env,
            check=False,
            timeout=30,
        )
        return res, json.loads(res.stdout)

    def _counters(self, stderr: str) -> dict[str, int]:
        for line in stderr.splitlines():
            if line.startswith("STUB_COUNTERS "):
                return {k: int(v) for k, v in (item.split("=", 1) for item in line.split()[1:])}
        self.fail(f"missing STUB_COUNTERS in stderr: {stderr!r}")

    def test_baseline_passes_all_three_subtests(self):
        res, report = self._run_probe()
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertTrue(report["passed"])
        self.assertEqual(report["rc_teardown"], 0)
        self.assertTrue(report["vmm_p2p_ok"])
        self.assertTrue(report["vmm_ipc_fd_ok"])
        self.assertTrue(report["pool_p2p_ok"])
        self.assertEqual(report["vmm_ipc_fd_rcs"]["teardown"], 0)
        self.assertEqual(report["pool_rcs"]["teardown"], 0)
        c = self._counters(res.stderr)
        self.assertEqual(c["bad_after_ctx"], 0)
        self.assertEqual(c["ctx_destroys"], 2)
        self.assertEqual(c["streams"], 2)
        self.assertEqual(c["events"], 2)

    def test_failed_posix_fd_attribute_query_fails_setup_instead_of_skipping(self):
        res, report = self._run_probe({"FAIL_ATTR_FD0": "1"})
        self.assertEqual(res.returncode, 1)
        self.assertFalse(report["passed"])
        self.assertEqual(report["attr_fd0"], 0)
        self.assertFalse(report["vmm_p2p_ok"])

    def test_granularity_query_failure_fails_vmm_p2p(self):
        res, report = self._run_probe({"FAIL_GRAN": "1"})
        self.assertEqual(res.returncode, 1)
        self.assertFalse(report["passed"])
        self.assertFalse(report["vmm_p2p_ok"])
        self.assertEqual(report["vmm_rcs"]["gran0"], 1)

    def test_ctx1_switch_failure_blocks_kernel_launch_and_fails_vmm_p2p(self):
        res, report = self._run_probe({"FAIL_CTX1_AT": "1"})
        self.assertEqual(res.returncode, 1)
        self.assertFalse(report["passed"])
        self.assertFalse(report["vmm_p2p_ok"])
        self.assertEqual(report["vmm_rcs"]["launch1"], 201)
        c = self._counters(res.stderr)
        self.assertEqual(c["bad_after_ctx"], 0)

    def test_vmm_and_fd_and_pool_teardown_failures_fail_subtests(self):
        for env_key, check_fn in (
            ("FAIL_VMM_UNMAP", lambda r: (not r["vmm_p2p_ok"] and r["vmm_rcs"]["unmap"] == 700)),
            ("FAIL_VMM_FREEVA", lambda r: (not r["vmm_p2p_ok"] and r["vmm_rcs"]["freeva"] == 700)),
            ("FAIL_FD_RELEASE", lambda r: (not r["vmm_ipc_fd_ok"] and r["vmm_ipc_fd_rcs"]["teardown"] == 700)),
            ("FAIL_POOL_GETACCESS", lambda r: (not r["pool_p2p_ok"] and r["pool_rcs"]["getaccess"] == 700)),
            ("FAIL_POOL_STREAM_DESTROY", lambda r: (not r["pool_p2p_ok"] and r["pool_rcs"]["teardown"] == 700)),
            ("FAIL_CTX_DESTROY", lambda r: (r["rc_teardown"] == 700)),
        ):
            with self.subTest(env_key=env_key):
                res, report = self._run_probe({env_key: "700"})
                self.assertEqual(res.returncode, 1)
                self.assertFalse(report["passed"])
                self.assertTrue(check_fn(report), report)
                c = self._counters(res.stderr)
                self.assertEqual(c["ctx_destroys"], 2)

    def test_close_failure_still_releases_export(self):
        res, report = self._run_probe({"FAIL_CLOSE": "1"})
        self.assertEqual(res.returncode, 1)
        self.assertFalse(report["vmm_ipc_fd_ok"])
        self.assertEqual(report["vmm_ipc_fd_rcs"]["teardown"], -errno.EIO)
        self.assertEqual(self._counters(res.stderr)["releases"], 4)

    def test_pool_retries_drain_before_destroying_streams(self):
        res, report = self._run_probe({
            "FAIL_EV1_RECORD": "700",
            "FAIL_STREAM1_SYNC_ONCE": "719",
            "FAIL_STREAM1_SYNC_N": "3",
        })
        self.assertEqual(res.returncode, 1)
        self.assertEqual(report["pool_rcs"]["sync1"], 719)
        self.assertEqual(report["pool_rcs"]["sync0"], 0)
        self.assertEqual(report["pool_rcs"]["teardown"], 0)
        c = self._counters(res.stderr)
        self.assertEqual(c["bad_after_ctx"], 0)
        self.assertEqual(c["sync1_before_free"], 1)
        self.assertEqual(c["pool_frees"], 1)
        self.assertEqual(c["streams"], 2)

    def test_pool_ev1_record_failure_drains_stream1_before_freeing_d_pool(self):
        res, report = self._run_probe({"FAIL_EV1_RECORD": "700"})
        self.assertEqual(res.returncode, 1)
        self.assertFalse(report["passed"])
        self.assertFalse(report["pool_p2p_ok"])
        c = self._counters(res.stderr)
        self.assertEqual(c["pool_allocs"], 1)
        self.assertEqual(c["pool_frees"], 1)
        self.assertEqual(c["sync1_before_free"], 1)
        self.assertEqual(c["ctx_destroys"], 2)

    def test_pool_transient_ctx0_failure_retries_d_pool_free_in_teardown(self):
        res, report = self._run_probe({"FAIL_CTX0_AFTER_POOL_N": "2"})
        self.assertEqual(res.returncode, 1)
        self.assertFalse(report["passed"])
        self.assertFalse(report["pool_p2p_ok"])
        self.assertEqual(report["pool_rcs"]["teardown"], 0)
        c = self._counters(res.stderr)
        self.assertEqual(c["pool_allocs"], 1)
        self.assertEqual(c["pool_frees"], 1)
        self.assertEqual(c["sync1_before_free"], 1)
        self.assertEqual(c["bad_after_ctx"], 0)
        self.assertEqual(c["ctx_destroys"], 2)

    def test_pool_transient_stream1_sync_error_preserved_across_retry(self):
        res, report = self._run_probe({"FAIL_EV1_RECORD": "700", "FAIL_STREAM1_SYNC_ONCE": "719"})
        self.assertEqual(res.returncode, 1)
        self.assertFalse(report["passed"])
        self.assertFalse(report["pool_p2p_ok"])
        self.assertEqual(report["pool_rcs"]["sync1"], 719)
        c = self._counters(res.stderr)
        self.assertEqual(c["pool_allocs"], 1)
        self.assertEqual(c["pool_frees"], 1)
        self.assertEqual(c["sync1_before_free"], 1)
        self.assertEqual(c["bad_after_ctx"], 0)
        self.assertEqual(c["ctx_destroys"], 2)


if __name__ == "__main__":
    unittest.main()
