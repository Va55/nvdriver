# SPDX-License-Identifier: MIT
"""Offline CPU-stub tests for tools/cuda_mt_stress_parity.c."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
_VM_TESTS = str(ROOT / "tests/vm")
if _VM_TESTS not in sys.path:
    sys.path.insert(0, _VM_TESTS)
from cc_helper import cc_cmd  # noqa: E402
SOURCE = ROOT / "tools" / "cuda_mt_stress_parity.c"

STUB_C = r"""
#define _GNU_SOURCE
#include <dlfcn.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef int CUresult;
typedef int CUdevice;
typedef void *CUcontext;
typedef void *CUmodule;
typedef void *CUfunction;
typedef void *CUstream;
typedef void *CUevent;
typedef uint64_t CUdeviceptr;

extern void *__real_dlopen(const char *filename, int flags);
void *__wrap_dlopen(const char *filename, int flags) {
    if (filename && (strstr(filename, "libcuda.so") != NULL)) {
        return __real_dlopen(NULL, RTLD_NOW);
    }
    return __real_dlopen(filename, flags);
}

static pthread_mutex_t g_mu = PTHREAD_MUTEX_INITIALIZER;
static int g_stream_id = 0;
static int g_event_id = 0;
static int g_mod_id = 0;
static int g_ctx_id = 0;
static int g_stream_creates = 0;
static int g_stream_destroys = 0;
static int g_event_creates = 0;
static int g_event_destroys = 0;
static int g_dev_allocs = 0;
static int g_dev_frees = 0;
static int g_host_allocs = 0;
static int g_host_frees = 0;
static int g_primary_releases = 0;

static int env_int(const char *name) {
    const char *v = getenv(name);
    return (v && *v) ? atoi(v) : 0;
}

static int fail_prod_step(const char *step) {
    const char *v = getenv("FAIL_PROD_STEP");
    return (v && strcmp(v, step) == 0) ? 700 : 0;
}

static int g_prod_stream_a_id = 0;
static int g_prod_stream_b_id = 0;
static int g_prod_ev_id = 0;
static int g_prod_alloc_seq = 0;
static int g_prod_host_seq = 0;
static CUdeviceptr g_prod_d_in = 0, g_prod_d_mid = 0, g_prod_d_out = 0;
static void *g_prod_h_in = NULL, *g_prod_h_out = NULL;
static int g_in_prod_cons = 0;

CUresult cuInit(unsigned int flags) { (void)flags; return 0; }
CUresult cuDeviceGetCount(int *count) { *count = 1; return 0; }
CUresult cuDeviceGet(CUdevice *dev, int ord) { (void)ord; *dev = 0; return 0; }
CUresult cuDeviceGetAttribute(int *val, int attr, CUdevice dev) {
    (void)dev;
    if (attr == 75) { *val = 7; return 0; }
    if (attr == 76) { *val = 0; return 0; }
    *val = 0;
    return 0;
}

CUresult cuDevicePrimaryCtxRetain(CUcontext *pctx, CUdevice dev) {
    (void)dev;
    *pctx = (CUcontext)(uintptr_t)0x1001;
    return 0;
}
CUresult cuDevicePrimaryCtxRelease_v2(CUdevice dev) {
    (void)dev;
    pthread_mutex_lock(&g_mu);
    g_primary_releases++;
    pthread_mutex_unlock(&g_mu);
    int fail = env_int("FAIL_PRIMARY_RELEASE");
    return fail ? fail : 0;
}
CUresult cuCtxCreate_v2(CUcontext *pctx, unsigned int flags, CUdevice dev) {
    (void)flags; (void)dev;
    pthread_mutex_lock(&g_mu);
    int id = ++g_ctx_id;
    pthread_mutex_unlock(&g_mu);
    *pctx = (CUcontext)(uintptr_t)(0x2000 + id);
    return 0;
}
CUresult cuCtxDestroy_v2(CUcontext ctx) { (void)ctx; return 0; }
CUresult cuCtxSetCurrent(CUcontext ctx) { (void)ctx; return 0; }
CUresult cuCtxSynchronize(void) { return 0; }

CUresult cuModuleLoadData(CUmodule *mod, const void *img) {
    (void)img;
    pthread_mutex_lock(&g_mu);
    int id = ++g_mod_id;
    pthread_mutex_unlock(&g_mu);
    *mod = (CUmodule)(uintptr_t)(0x3000 + id);
    return 0;
}
CUresult cuModuleUnload(CUmodule mod) {
    uintptr_t id = (uintptr_t)mod;
    if (id == 0x3001) {
        int fail = env_int("FAIL_PRIMARY_UNLOAD");
        if (fail) return fail;
    }
    return 0;
}
CUresult cuModuleGetFunction(CUfunction *fn, CUmodule mod, const char *name) {
    (void)mod;
    if (strcmp(name, "vec_xform_inplace") == 0) *fn = (CUfunction)(uintptr_t)1;
    else if (strcmp(name, "vec_prod_mix") == 0) *fn = (CUfunction)(uintptr_t)2;
    else if (strcmp(name, "vec_cons_mix") == 0) *fn = (CUfunction)(uintptr_t)3;
    else return 500;
    return 0;
}

CUresult cuMemAlloc_v2(CUdeviceptr *dptr, size_t bytes) {
    void *p = calloc(1, bytes);
    if (!p) return 2;
    pthread_mutex_lock(&g_mu);
    g_dev_allocs++;
    if (g_in_prod_cons) {
        g_prod_alloc_seq++;
        if (g_prod_alloc_seq == 1) g_prod_d_in = (CUdeviceptr)(uintptr_t)p;
        else if (g_prod_alloc_seq == 2) g_prod_d_mid = (CUdeviceptr)(uintptr_t)p;
        else if (g_prod_alloc_seq == 3) g_prod_d_out = (CUdeviceptr)(uintptr_t)p;
    }
    pthread_mutex_unlock(&g_mu);
    *dptr = (CUdeviceptr)(uintptr_t)p;
    return 0;
}
CUresult cuMemFree_v2(CUdeviceptr dptr) {
    int rc = 0;
    pthread_mutex_lock(&g_mu);
    g_dev_frees++;
    if (dptr == g_prod_d_in) rc = fail_prod_step("cuMemFree_in");
    else if (dptr == g_prod_d_mid) rc = fail_prod_step("cuMemFree_mid");
    else if (dptr == g_prod_d_out) rc = fail_prod_step("cuMemFree_out");
    pthread_mutex_unlock(&g_mu);
    free((void *)(uintptr_t)dptr);
    return rc;
}
CUresult cuMemAllocHost_v2(void **pp, size_t bytes) {
    void *p = calloc(1, bytes);
    if (!p) return 2;
    pthread_mutex_lock(&g_mu);
    g_host_allocs++;
    if (g_in_prod_cons) {
        g_prod_host_seq++;
        if (g_prod_host_seq == 1) g_prod_h_in = p;
        else if (g_prod_host_seq == 2) g_prod_h_out = p;
    }
    pthread_mutex_unlock(&g_mu);
    *pp = p;
    return 0;
}
CUresult cuMemFreeHost(void *p) {
    int rc = 0;
    pthread_mutex_lock(&g_mu);
    g_host_frees++;
    if (p == g_prod_h_in) rc = fail_prod_step("cuMemFreeHost_in");
    else if (p == g_prod_h_out) rc = fail_prod_step("cuMemFreeHost_out");
    pthread_mutex_unlock(&g_mu);
    free(p);
    return rc;
}
CUresult cuMemsetD32_v2(CUdeviceptr dst, unsigned int val, size_t n) {
    uint32_t *p = (uint32_t *)(uintptr_t)dst;
    for (size_t i = 0; i < n; i++) p[i] = val;
    return 0;
}
CUresult cuMemcpyHtoDAsync_v2(CUdeviceptr dst, const void *src, size_t n, CUstream s) {
    (void)s;
    memcpy((void *)(uintptr_t)dst, src, n);
    return 0;
}
CUresult cuMemcpyDtoHAsync_v2(void *dst, CUdeviceptr src, size_t n, CUstream s) {
    (void)s;
    memcpy(dst, (const void *)(uintptr_t)src, n);
    return 0;
}
CUresult cuMemcpyDtoH_v2(void *dst, CUdeviceptr src, size_t n) {
    memcpy(dst, (const void *)(uintptr_t)src, n);
    return 0;
}

CUresult cuStreamCreate(CUstream *ps, unsigned int flags) {
    (void)flags;
    pthread_mutex_lock(&g_mu);
    int id = ++g_stream_id;
    g_stream_creates++;
    /* Streams 1..4 belong to Test 1 workers; streams 5..6 are Test 2 stream_a/stream_b. */
    if (id == 5) {
        g_prod_stream_a_id = id;
        g_in_prod_cons = 1;
    } else if (id == 6) {
        g_prod_stream_b_id = id;
    }
    pthread_mutex_unlock(&g_mu);
    *ps = (CUstream)(uintptr_t)id;
    return 0;
}
CUresult cuStreamSynchronize(CUstream s) {
    if ((int)(uintptr_t)s == g_prod_stream_a_id) {
        int fail = env_int("FAIL_PROD_STREAM_A_SYNC");
        if (fail) return fail;
    }
    return 0;
}
CUresult cuStreamWaitEvent(CUstream s, CUevent ev, unsigned int flags) {
    (void)s; (void)ev; (void)flags;
    return 0;
}
CUresult cuStreamDestroy_v2(CUstream s) {
    int id = (int)(uintptr_t)s;
    int rc = 0;
    pthread_mutex_lock(&g_mu);
    g_stream_destroys++;
    if (id == g_prod_stream_a_id) {
        g_in_prod_cons = 0;
        rc = fail_prod_step("cuStreamDestroy_a");
    } else if (id == g_prod_stream_b_id) {
        rc = fail_prod_step("cuStreamDestroy_b");
    }
    pthread_mutex_unlock(&g_mu);
    if (id == 2) {
        int fail = env_int("FAIL_MT_STREAM_DESTROY");
        if (fail) return fail;
    }
    return rc;
}
CUresult cuEventCreate(CUevent *pe, unsigned int flags) {
    (void)flags;
    pthread_mutex_lock(&g_mu);
    int id = ++g_event_id;
    g_event_creates++;
    if (g_in_prod_cons) {
        g_prod_ev_id = id;
    }
    pthread_mutex_unlock(&g_mu);
    *pe = (CUevent)(uintptr_t)id;
    return 0;
}
CUresult cuEventRecord(CUevent ev, CUstream s) { (void)ev; (void)s; return 0; }
CUresult cuEventSynchronize(CUevent ev) { (void)ev; return 0; }
CUresult cuEventDestroy_v2(CUevent ev) {
    int id = (int)(uintptr_t)ev;
    int rc = 0;
    pthread_mutex_lock(&g_mu);
    g_event_destroys++;
    if (id == g_prod_ev_id) {
        rc = fail_prod_step("cuEventDestroy");
    }
    pthread_mutex_unlock(&g_mu);
    if (id == 1) {
        int fail = env_int("FAIL_MT_EVENT_DESTROY");
        if (fail) return fail;
    }
    return rc;
}

CUresult cuLaunchKernel(CUfunction f,
                        unsigned int gx, unsigned int gy, unsigned int gz,
                        unsigned int bx, unsigned int by, unsigned int bz,
                        unsigned int shared, CUstream stream,
                        void **params, void **extra) {
    (void)gx; (void)gy; (void)gz; (void)bx; (void)by; (void)bz;
    (void)shared; (void)stream; (void)extra;
    uintptr_t kind = (uintptr_t)f;
    if (kind == 1) {
        uint32_t *buf = (uint32_t *)(uintptr_t)(*(CUdeviceptr *)params[0]);
        uint32_t xor_mask = *(uint32_t *)params[1];
        uint32_t add_val = *(uint32_t *)params[2];
        uint32_t count = *(uint32_t *)params[3];
        for (uint32_t i = 0; i < count; i++) {
            buf[i] = (buf[i] ^ xor_mask) + add_val;
        }
    } else if (kind == 2) {
        const uint32_t *in = (const uint32_t *)(uintptr_t)(*(CUdeviceptr *)params[0]);
        uint32_t *out = (uint32_t *)(uintptr_t)(*(CUdeviceptr *)params[1]);
        uint32_t rounds = *(uint32_t *)params[2];
        uint32_t count = *(uint32_t *)params[3];
        for (uint32_t i = 0; i < count; i++) {
            uint32_t v = in[i];
            uint32_t step = i * 2654435761u;
            for (uint32_t r = 0; r < rounds; r++) {
                v = (v ^ 0x5A3C9617u) + step;
            }
            out[i] = v;
        }
    } else if (kind == 3) {
        const uint32_t *in = (const uint32_t *)(uintptr_t)(*(CUdeviceptr *)params[0]);
        uint32_t *out = (uint32_t *)(uintptr_t)(*(CUdeviceptr *)params[1]);
        uint32_t add_val = *(uint32_t *)params[2];
        uint32_t count = *(uint32_t *)params[3];
        for (uint32_t i = 0; i < count; i++) {
            out[i] = ((in[i] ^ 0xA5C369E8u) + add_val) ^ (i * 2246822519u);
        }
    } else {
        return 500;
    }
    return 0;
}

__attribute__((destructor))
static void report_counters(void) {
    fprintf(stderr,
            "STUB_COUNTERS streams=%d/%d events=%d/%d dev=%d/%d host=%d/%d primary_rel=%d\n",
            g_stream_creates, g_stream_destroys,
            g_event_creates, g_event_destroys,
            g_dev_allocs, g_dev_frees,
            g_host_allocs, g_host_frees,
            g_primary_releases);
}
"""


def _build_probe(tmpdir: Path) -> Path:
    stub = tmpdir / "stub.c"
    probe = tmpdir / "cuda_mt_stress_parity"
    stub.write_text(STUB_C, encoding="utf-8")
    subprocess.run(
        [
            *cc_cmd(),
            "-O2",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-pthread",
            "-rdynamic",
            "-Wl,--wrap=dlopen",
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


class CudaMtStressParityTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls._tmpdir = tempfile.TemporaryDirectory(prefix="nvdriver-mt-stress-")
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
        report = json.loads(res.stdout)
        return res, report

    def _assert_all_resources_freed(self, stderr: str):
        for line in stderr.splitlines():
            if line.startswith("STUB_COUNTERS "):
                fields = dict(item.split("=", 1) for item in line.split()[1:])
                for key in ("streams", "events", "dev", "host"):
                    created, destroyed = fields[key].split("/")
                    self.assertEqual(created, destroyed, f"leaked {key}: {line}")
                self.assertEqual(fields["primary_rel"], "1", f"primary ctx not released: {line}")
                return
        self.fail(f"missing STUB_COUNTERS in stderr: {stderr!r}")

    def test_baseline_passes_with_golden_digests(self):
        res, report = self._run_probe()
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertTrue(report["passed"])
        self.assertTrue(report["mt_stress_ok"])
        self.assertTrue(report["prod_cons_ok"])
        self.assertTrue(report["primary_cleanup_ok"])
        self.assertTrue(report["ctx_cycle_ok"])
        self.assertEqual(
            report["thread_digests"],
            [
                "0x16dc13a30080f2a5",
                "0x17c2f21b48f05737",
                "0x8561b5bcad0439f9",
                "0xd8a46f722fa58fc7",
            ],
        )
        self.assertEqual(report["prod_cons_digest"], "0x8c24730fa796c2bd")
        self.assertEqual(report["ctx_cycle_digest"], "0x740ed3bd70222325")
        self._assert_all_resources_freed(res.stderr)

    def test_mt_worker_teardown_errors_fail_and_finish_cleanup(self):
        for env_key, step in (
            ("FAIL_MT_EVENT_DESTROY", "cuEventDestroy"),
            ("FAIL_MT_STREAM_DESTROY", "cuStreamDestroy"),
        ):
            with self.subTest(step=step):
                res, report = self._run_probe({env_key: "719"})
                self.assertEqual(res.returncode, 1)
                self.assertFalse(report["passed"])
                self.assertFalse(report["mt_stress_ok"])
                failed = [e for e in report["mt_errors"] if not e["ok"]]
                self.assertEqual(len(failed), 1)
                self.assertEqual(failed[0]["step"], step)
                self.assertEqual(failed[0]["rc"], 719)
                self._assert_all_resources_freed(res.stderr)

    def test_prod_stream_a_sync_failure_fails_prod_cons(self):
        res, report = self._run_probe({"FAIL_PROD_STREAM_A_SYNC": "719"})
        self.assertEqual(res.returncode, 1)
        self.assertFalse(report["passed"])
        self.assertFalse(report["prod_cons_ok"])
        self.assertEqual(report["prod_cons_error"], "stream_a_sync_rc=719")
        self._assert_all_resources_freed(res.stderr)

    def test_prod_teardown_failure_fails_prod_cons_and_frees_rest(self):
        for step in (
            "cuMemFreeHost_out",
            "cuMemFreeHost_in",
            "cuMemFree_out",
            "cuMemFree_mid",
            "cuMemFree_in",
            "cuEventDestroy",
            "cuStreamDestroy_b",
            "cuStreamDestroy_a",
        ):
            with self.subTest(step=step):
                res, report = self._run_probe({"FAIL_PROD_STEP": step})
                self.assertEqual(res.returncode, 1)
                self.assertFalse(report["passed"])
                self.assertFalse(report["prod_cons_ok"])
                self.assertEqual(report["prod_cons_error"], f"{step}_rc=700")
                self._assert_all_resources_freed(res.stderr)

    def test_primary_cleanup_failures_fail_probe_and_release_ctx(self):
        for env_key, expected_err in (
            ("FAIL_PRIMARY_UNLOAD", "cuModuleUnload_rc=700"),
            ("FAIL_PRIMARY_RELEASE", "cuDevicePrimaryCtxRelease_rc=700"),
        ):
            with self.subTest(env_key=env_key):
                res, report = self._run_probe({env_key: "700"})
                self.assertEqual(res.returncode, 1)
                self.assertFalse(report["passed"])
                self.assertFalse(report["primary_cleanup_ok"])
                self.assertEqual(report["primary_cleanup_error"], expected_err)
                self._assert_all_resources_freed(res.stderr)


if __name__ == "__main__":
    unittest.main()
