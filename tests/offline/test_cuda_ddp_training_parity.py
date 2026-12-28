#!/usr/bin/env python3
"""Offline CPU-stub regression tests for tools/cuda_ddp_training_parity.c."""

from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "tools" / "cuda_ddp_training_parity.c"

STUB_C = r"""
#define _GNU_SOURCE
#include <dlfcn.h>
#include <math.h>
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
typedef uint64_t CUdeviceptr;
typedef void *cublasHandle_t;
typedef void *curandGenerator_t;
typedef void *nvrtcProgram;

extern void *__real_dlopen(const char *filename, int flags);
void *__wrap_dlopen(const char *filename, int flags) {
    if (filename && (strstr(filename, "libcuda") || strstr(filename, "libcublas") ||
                     strstr(filename, "libnvrtc") || strstr(filename, "libcurand"))) {
        return __real_dlopen(NULL, RTLD_NOW);
    }
    return __real_dlopen(filename, flags);
}

static int env_int(const char *name) {
    const char *v = getenv(name);
    return (v && *v) ? atoi(v) : 0;
}

static CUcontext g_cur_ctx = NULL;
static int g_last_ctx_failed = 0;
static int g_bad_op_after_ctx_fail = 0;
static int g_step_per_gpu[8] = {0};
static int g_peer_enables = 0;
static int g_peer_disables = 0;
static int g_mem_allocs = 0;
static int g_mem_frees = 0;
static int g_stream_destroys = 0;
static int g_cublas_destroys = 0;
static int g_mod_unloads = 0;
static int g_ctx_destroys = 0;
static int g_in_teardown = 0;
static int g_teardown_ctx_calls = 0;

CUresult cuInit(unsigned int flags) { (void)flags; return 0; }
CUresult cuDeviceGetCount(int *c) { *c = 2; return 0; }
CUresult cuDeviceGet(CUdevice *d, int ord) { *d = ord; return 0; }
CUresult cuDeviceGetAttribute(int *val, int attr, CUdevice dev) {
    (void)dev;
    if (attr == 75) { *val = 7; return 0; }
    if (attr == 76) { *val = 0; return 0; }
    *val = 1;
    return 0;
}
CUresult cuDeviceCanAccessPeer(int *can, CUdevice a, CUdevice b) {
    (void)a; (void)b;
    *can = 1;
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
    if (g_in_teardown) {
        g_teardown_ctx_calls++;
        int fail_at = env_int("FAIL_TEARDOWN_CTX_AT");
        if (fail_at && g_teardown_ctx_calls == fail_at) {
            g_last_ctx_failed = 1;
            return 700;
        }
    }
    g_cur_ctx = ctx;
    return 0;
}
CUresult cuCtxSynchronize(void) { return 0; }
CUresult cuCtxEnablePeerAccess(CUcontext peer, unsigned int flags) {
    (void)peer; (void)flags;
    g_peer_enables++;
    return 0;
}
CUresult cuCtxDisablePeerAccess(CUcontext peer) {
    (void)peer;
    if (g_last_ctx_failed) g_bad_op_after_ctx_fail++;
    g_in_teardown = 1;
    g_peer_disables++;
    int fail = env_int("FAIL_PEER_DISABLE");
    if (fail && g_peer_disables == 1) return fail;
    return 0;
}
CUresult cuMemAlloc_v2(CUdeviceptr *dptr, size_t bytes) {
    void *p = calloc(1, bytes ? bytes : 1);
    if (!p) return 2;
    g_mem_allocs++;
    *dptr = (CUdeviceptr)(uintptr_t)p;
    return 0;
}
CUresult cuMemFree_v2(CUdeviceptr dptr) {
    if (g_last_ctx_failed) g_bad_op_after_ctx_fail++;
    g_mem_frees++;
    free((void *)(uintptr_t)dptr);
    int fail = env_int("FAIL_MEM_FREE");
    if (fail && g_mem_frees == 2) return fail;
    return 0;
}
CUresult cuMemsetD32_v2(CUdeviceptr dst, unsigned int val, size_t count) {
    uint32_t *p = (uint32_t *)(uintptr_t)dst;
    for (size_t i = 0; i < count; i++) p[i] = val;
    return 0;
}
CUresult cuMemcpyHtoD_v2(CUdeviceptr dst, const void *src, size_t bytes) {
    memcpy((void *)(uintptr_t)dst, src, bytes);
    return 0;
}
CUresult cuMemcpyDtoH_v2(void *dst, CUdeviceptr src, size_t bytes) {
    memcpy(dst, (const void *)(uintptr_t)src, bytes);
    return 0;
}
CUresult cuModuleLoadData(CUmodule *mod, const void *img) {
    (void)img;
    *mod = (CUmodule)(uintptr_t)(0x200 + (uintptr_t)g_cur_ctx);
    return 0;
}
CUresult cuModuleUnload(CUmodule mod) {
    (void)mod;
    if (g_last_ctx_failed) g_bad_op_after_ctx_fail++;
    g_mod_unloads++;
    int fail = env_int("FAIL_MODULE_UNLOAD");
    if (fail && g_mod_unloads == 1) return fail;
    return 0;
}
CUresult cuModuleGetFunction(CUfunction *fn, CUmodule mod, const char *name) {
    (void)mod;
    if (strcmp(name, "mean_loss_kernel") == 0) {
        *fn = (CUfunction)(uintptr_t)0x301;
    } else {
        *fn = (CUfunction)(uintptr_t)0x300;
    }
    return 0;
}
CUresult cuLaunchKernel(CUfunction f,
                        unsigned int gx, unsigned int gy, unsigned int gz,
                        unsigned int bx, unsigned int by, unsigned int bz,
                        unsigned int shared, CUstream s,
                        void **params, void **extra) {
    (void)gx; (void)gy; (void)gz; (void)bx; (void)by; (void)bz;
    (void)shared; (void)s; (void)extra;
    if ((uintptr_t)f == 0x301) {
        int dev = (int)((uintptr_t)g_cur_ctx - 0x100);
        if (dev >= 0 && dev < 8) {
            int step = g_step_per_gpu[dev]++;
            CUdeviceptr slot = *(CUdeviceptr *)params[1];
            float *out = (float *)(uintptr_t)slot;
            int nan_step = env_int("INJECT_NAN_STEP");
            int inf_step = env_int("INJECT_INF_STEP");
            if (nan_step && dev == 1 && step == nan_step) {
                *out = NAN;
            } else if (inf_step && dev == 0 && step == inf_step) {
                *out = INFINITY;
            } else {
                *out = 3.6f - 0.2f * (float)step + 0.01f * (float)dev;
            }
        }
    }
    return 0;
}
CUresult cuStreamCreate(CUstream *s, unsigned int flags) {
    (void)flags;
    *s = (CUstream)(uintptr_t)(0x400 + (uintptr_t)g_cur_ctx);
    return 0;
}
CUresult cuStreamDestroy_v2(CUstream s) {
    (void)s;
    if (g_last_ctx_failed) g_bad_op_after_ctx_fail++;
    g_stream_destroys++;
    int fail = env_int("FAIL_STREAM_DESTROY");
    if (fail && g_stream_destroys == 1) return fail;
    return 0;
}
CUresult cuStreamSynchronize(CUstream s) { (void)s; return 0; }

int cublasCreate_v2(cublasHandle_t *h) {
    *h = (cublasHandle_t)(uintptr_t)(0x700 + (uintptr_t)g_cur_ctx);
    return 0;
}
int cublasDestroy_v2(cublasHandle_t h) {
    (void)h;
    if (g_last_ctx_failed) g_bad_op_after_ctx_fail++;
    g_cublas_destroys++;
    int fail = env_int("FAIL_CUBLAS_DESTROY");
    if (fail && g_cublas_destroys == 1) return fail;
    return 0;
}
int cublasSetStream_v2(cublasHandle_t h, CUstream s) { (void)h; (void)s; return 0; }
int cublasGemmEx(cublasHandle_t h, int ta, int tb, int m, int n, int k,
                 const void *alpha, const void *A, int Atype, int lda,
                 const void *B, int Btype, int ldb, const void *beta,
                 void *C, int Ctype, int ldc, int computeType, int algo) {
    (void)h; (void)ta; (void)tb; (void)m; (void)n; (void)k;
    (void)alpha; (void)A; (void)Atype; (void)lda;
    (void)B; (void)Btype; (void)ldb; (void)beta;
    (void)C; (void)Ctype; (void)ldc; (void)computeType; (void)algo;
    return 0;
}

static int g_nvrtc_destroys = 0;

int nvrtcCreateProgram(nvrtcProgram *prog, const char *src, const char *name,
                       int nheaders, const char *const *headers, const char *const *inames) {
    (void)src; (void)name; (void)nheaders; (void)headers; (void)inames;
    *prog = (nvrtcProgram)(uintptr_t)0x800;
    return 0;
}
int nvrtcCompileProgram(nvrtcProgram prog, int nopts, const char *const *opts) {
    (void)prog; (void)nopts; (void)opts;
    return env_int("FAIL_NVRTC_COMPILE");
}
int nvrtcGetProgramLogSize(nvrtcProgram prog, size_t *sz) {
    (void)prog;
    int fail = env_int("FAIL_NVRTC_LOG_SIZE");
    if (fail) return fail;
    *sz = strlen("stub compile error") + 1;
    return 0;
}
int nvrtcGetProgramLog(nvrtcProgram prog, char *log) {
    (void)prog;
    int fail = env_int("FAIL_NVRTC_LOG");
    if (fail) return fail;
    strcpy(log, "stub compile error");
    return 0;
}
int nvrtcGetPTXSize(nvrtcProgram prog, size_t *sz) { (void)prog; *sz = 4; return 0; }
int nvrtcGetPTX(nvrtcProgram prog, char *ptx) { (void)prog; memcpy(ptx, "PTX", 4); return 0; }
int nvrtcDestroyProgram(nvrtcProgram *prog) {
    if (prog && *prog) g_nvrtc_destroys++;
    if (prog) *prog = NULL;
    return 0;
}

int curandCreateGenerator(curandGenerator_t *gen, int type) {
    (void)type;
    *gen = (curandGenerator_t)(uintptr_t)0x900;
    return 0;
}
int curandSetPseudoRandomGeneratorSeed(curandGenerator_t gen, unsigned long long seed) {
    (void)gen; (void)seed;
    return 0;
}
int curandGenerateNormal(curandGenerator_t gen, float *out, size_t n, float mean, float stddev) {
    (void)gen;
    for (size_t i = 0; i < n; i++) out[i] = mean + stddev * (float)((i % 7) - 3) * 0.1f;
    return 0;
}
int curandDestroyGenerator(curandGenerator_t gen) { (void)gen; return 0; }

__attribute__((destructor))
static void dump_counters(void) {
    fprintf(stderr,
            "STUB_COUNTERS peer_en=%d peer_dis=%d mem_allocs=%d mem_frees=%d streams=%d cublas=%d mods=%d ctxs=%d bad_after_ctx=%d nvrtc_destroys=%d\n",
            g_peer_enables, g_peer_disables, g_mem_allocs, g_mem_frees,
            g_stream_destroys, g_cublas_destroys, g_mod_unloads,
            g_ctx_destroys, g_bad_op_after_ctx_fail, g_nvrtc_destroys);
}
"""


def _build_probe(tmpdir: Path) -> Path:
    stub = tmpdir / "stub.c"
    probe = tmpdir / "cuda_ddp_training_parity"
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
            "-I",
            str(ROOT / "tools"),
            str(SOURCE),
            str(stub),
            "-ldl",
            "-lm",
            "-o",
            str(probe),
        ],
        check=True,
        timeout=60,
    )
    return probe


class CudaDdpTrainingParityTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls._tmpdir = tempfile.TemporaryDirectory(prefix="nvdriver-ddp-train-")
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

    def _assert_all_cleaned_up(self, stderr: str):
        c = self._counters(stderr)
        self.assertEqual(c["peer_en"], 2)
        self.assertEqual(c["peer_dis"], 2)
        self.assertGreater(c["mem_allocs"], 0)
        self.assertEqual(c["mem_allocs"], c["mem_frees"])
        self.assertEqual(c["streams"], 2)
        self.assertEqual(c["cublas"], 2)
        self.assertEqual(c["mods"], 2)
        self.assertEqual(c["ctxs"], 2)
        self.assertEqual(c["bad_after_ctx"], 0)

    def test_baseline_passes_and_frees_all_gpu_resources(self):
        res, report = self._run_probe()
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertTrue(report["passed"])
        self.assertEqual(report["rc_teardown"], 0)
        self.assertTrue(report["all_weights_synced"])
        self.assertTrue(report["strictly_decreasing"])
        self.assertTrue(report["weights_finite"])
        self.assertEqual(len(report["losses"]), 8)
        self.assertEqual(len(report["per_gpu_losses"]), 2)
        self._assert_all_cleaned_up(res.stderr)

    def test_non_finite_losses_emit_valid_json_null_and_fail(self):
        for env_key, gpu_idx, step_idx in (("INJECT_NAN_STEP", 1, 3), ("INJECT_INF_STEP", 0, 7)):
            with self.subTest(env_key=env_key, step_idx=step_idx):
                res, report = self._run_probe({env_key: str(step_idx)})
                self.assertEqual(res.returncode, 1)
                self.assertFalse(report["passed"])
                self.assertFalse(report["strictly_decreasing"])
                self.assertIsNone(report["losses"][step_idx])
                self.assertIsNone(report["per_gpu_losses"][gpu_idx][step_idx])
                if step_idx == 7:
                    self.assertIsNone(report["loss_step_7"])
                self._assert_all_cleaned_up(res.stderr)

    def test_teardown_failures_gate_passed_before_json_and_finish_cleanup(self):
        for env_key in (
            "FAIL_PEER_DISABLE",
            "FAIL_CUBLAS_DESTROY",
            "FAIL_STREAM_DESTROY",
            "FAIL_MODULE_UNLOAD",
            "FAIL_MEM_FREE",
            "FAIL_CTX_DESTROY",
        ):
            with self.subTest(env_key=env_key):
                res, report = self._run_probe({env_key: "700"})
                self.assertEqual(res.returncode, 1)
                self.assertFalse(report["passed"])
                self.assertEqual(report["rc_teardown"], 700)
                self._assert_all_cleaned_up(res.stderr)

    def test_teardown_ctx_switch_failure_skips_wrong_ctx_ops_and_destroys_all_ctxs(self):
        # Call #1 in teardown is GPU 1's peer-disable ctx switch; call #2 is GPU 0's resource teardown ctx switch.
        res, report = self._run_probe({"FAIL_TEARDOWN_CTX_AT": "2"})
        self.assertEqual(res.returncode, 1)
        self.assertFalse(report["passed"])
        self.assertEqual(report["rc_teardown"], 700)
        c = self._counters(res.stderr)
        self.assertEqual(c["bad_after_ctx"], 0)
        self.assertEqual(c["ctxs"], 2)
        self.assertEqual(c["streams"], 1)
        self.assertEqual(c["cublas"], 1)

    def test_nvrtc_compile_failure_handles_log_errors_and_destroys_program(self):
        cases = (
            ({"FAIL_NVRTC_COMPILE": "6"}, True),
            ({"FAIL_NVRTC_COMPILE": "6", "FAIL_NVRTC_LOG_SIZE": "1"}, False),
            ({"FAIL_NVRTC_COMPILE": "6", "FAIL_NVRTC_LOG": "1"}, False),
        )
        for extra_env, expect_log in cases:
            with self.subTest(extra_env=extra_env):
                env = dict(os.environ, **extra_env)
                res = subprocess.run(
                    [str(self.probe)],
                    capture_output=True,
                    text=True,
                    env=env,
                    check=False,
                    timeout=30,
                )
                self.assertEqual(res.returncode, 1)
                self.assertIn("NVRTC compile failed (6)", res.stderr)
                if expect_log:
                    self.assertIn("stub compile error", res.stderr)
                else:
                    self.assertNotIn("stub compile error", res.stderr)
                c = self._counters(res.stderr)
                self.assertEqual(c["nvrtc_destroys"], 1)


if __name__ == "__main__":
    unittest.main()
