#!/usr/bin/env python3
"""Offline CPU-stub regression tests for tools/cuda_ml_training_parity.c."""

from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "tools" / "cuda_ml_training_parity.c"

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
typedef void *CUgraph;
typedef void *CUgraphExec;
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

static int g_mem_allocs = 0;
static int g_mem_frees = 0;
static int g_stream_destroys = 0;
static int g_cublas_destroys = 0;
static int g_mod_unloads = 0;
static int g_ctx_destroys = 0;
static int g_capturing = 0;
static int g_step_idx = 0;
static CUdeviceptr g_loss_ptr = 0;

static void update_stub_loss(void) {
    if (!g_loss_ptr) return;
    float *loss = (float *)(uintptr_t)g_loss_ptr;
    int nan_step = env_int("INJECT_NAN_STEP");
    int inf_step = env_int("INJECT_INF_STEP");
    if (nan_step && g_step_idx == nan_step) {
        *loss = NAN;
    } else if (inf_step && g_step_idx == inf_step) {
        *loss = INFINITY;
    } else {
        *loss = 3.5f - 0.15f * (float)g_step_idx;
    }
    g_step_idx++;
}

CUresult cuInit(unsigned int flags) { (void)flags; return 0; }
CUresult cuDeviceGet(CUdevice *d, int ord) { *d = ord; return 0; }
CUresult cuDeviceGetAttribute(int *val, int attr, CUdevice dev) {
    (void)dev;
    if (attr == 75) { *val = 7; return 0; }
    if (attr == 76) { *val = 0; return 0; }
    *val = 1;
    return 0;
}
CUresult cuCtxCreate_v2(CUcontext *ctx, unsigned int flags, CUdevice dev) {
    (void)flags; (void)dev;
    *ctx = (CUcontext)(uintptr_t)0x100;
    return 0;
}
CUresult cuCtxDestroy_v2(CUcontext ctx) {
    (void)ctx;
    g_ctx_destroys++;
    int fail = env_int("FAIL_CTX_DESTROY");
    return fail ? fail : 0;
}
CUresult cuCtxSynchronize(void) { return 0; }
CUresult cuMemAlloc_v2(CUdeviceptr *dptr, size_t bytes) {
    void *p = calloc(1, bytes ? bytes : 1);
    if (!p) return 2;
    g_mem_allocs++;
    *dptr = (CUdeviceptr)(uintptr_t)p;
    return 0;
}
CUresult cuMemFree_v2(CUdeviceptr dptr) {
    g_mem_frees++;
    free((void *)(uintptr_t)dptr);
    int fail = env_int("FAIL_MEM_FREE");
    if (fail && g_mem_frees == 3) return fail;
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
    *mod = (CUmodule)(uintptr_t)0x200;
    return 0;
}
CUresult cuModuleUnload(CUmodule mod) {
    (void)mod;
    g_mod_unloads++;
    int fail = env_int("FAIL_MODULE_UNLOAD");
    return fail ? fail : 0;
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
        /* mean_loss_kernel(sample_loss, loss_out, B) */
        g_loss_ptr = *(CUdeviceptr *)params[1];
        if (!g_capturing) update_stub_loss();
    }
    return 0;
}
CUresult cuStreamCreate(CUstream *s, unsigned int flags) {
    (void)flags;
    *s = (CUstream)(uintptr_t)0x400;
    return 0;
}
CUresult cuStreamDestroy_v2(CUstream s) {
    (void)s;
    g_stream_destroys++;
    int fail = env_int("FAIL_STREAM_DESTROY");
    return fail ? fail : 0;
}
CUresult cuStreamSynchronize(CUstream s) { (void)s; return 0; }
CUresult cuStreamBeginCapture_v2(CUstream s, int mode) {
    (void)s; (void)mode;
    g_capturing = 1;
    return 0;
}
CUresult cuStreamEndCapture(CUstream s, CUgraph *g) {
    (void)s;
    g_capturing = 0;
    *g = (CUgraph)(uintptr_t)0x500;
    return 0;
}
CUresult cuGraphInstantiateWithFlags(CUgraphExec *ge, CUgraph g, unsigned long long flags) {
    (void)g; (void)flags;
    *ge = (CUgraphExec)(uintptr_t)0x600;
    return 0;
}
CUresult cuGraphLaunch(CUgraphExec ge, CUstream s) {
    (void)ge; (void)s;
    update_stub_loss();
    return 0;
}
CUresult cuGraphExecDestroy(CUgraphExec ge) { (void)ge; return env_int("FAIL_GRAPH_EXEC_DESTROY"); }
CUresult cuGraphDestroy(CUgraph g) { (void)g; return env_int("FAIL_GRAPH_DESTROY"); }

int cublasCreate_v2(cublasHandle_t *h) { *h = (cublasHandle_t)(uintptr_t)0x700; return 0; }
int cublasDestroy_v2(cublasHandle_t h) {
    (void)h;
    g_cublas_destroys++;
    int fail = env_int("FAIL_CUBLAS_DESTROY");
    return fail ? fail : 0;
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
    *sz = env_int("FAIL_NVRTC_LOG_ALLOC") ? SIZE_MAX / 2 : strlen("stub compile error") + 1;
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
            "STUB_COUNTERS mem_allocs=%d mem_frees=%d streams=%d cublas=%d mods=%d ctxs=%d nvrtc_destroys=%d\n",
            g_mem_allocs, g_mem_frees, g_stream_destroys,
            g_cublas_destroys, g_mod_unloads, g_ctx_destroys, g_nvrtc_destroys);
}
"""


def _build_probe(tmpdir: Path) -> Path:
    stub = tmpdir / "stub.c"
    probe = tmpdir / "cuda_ml_training_parity"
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


class CudaMlTrainingParityTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls._tmpdir = tempfile.TemporaryDirectory(prefix="nvdriver-ml-train-")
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

    def _assert_all_cleaned_up(self, stderr: str):
        for line in stderr.splitlines():
            if line.startswith("STUB_COUNTERS "):
                c = {k: int(v) for k, v in (item.split("=", 1) for item in line.split()[1:])}
                self.assertGreater(c["mem_allocs"], 0)
                self.assertEqual(c["mem_allocs"], c["mem_frees"], line)
                self.assertEqual(c["streams"], 1, line)
                self.assertEqual(c["cublas"], 1, line)
                self.assertEqual(c["mods"], 1, line)
                self.assertEqual(c["ctxs"], 1, line)
                return
        self.fail(f"missing STUB_COUNTERS in stderr: {stderr!r}")

    def test_baseline_passes_and_frees_all_resources(self):
        res, report = self._run_probe()
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertTrue(report["passed"])
        self.assertEqual(report["rc_teardown"], 0)
        self.assertTrue(report["strictly_decreasing"])
        self.assertTrue(report["weights_finite"])
        self.assertEqual(len(report["losses"]), 10)
        self._assert_all_cleaned_up(res.stderr)

    def test_non_finite_losses_emit_valid_json_null_and_fail(self):
        for env_key, step_idx in (("INJECT_NAN_STEP", 5), ("INJECT_INF_STEP", 9)):
            with self.subTest(env_key=env_key, step_idx=step_idx):
                res, report = self._run_probe({env_key: str(step_idx)})
                self.assertEqual(res.returncode, 1)
                self.assertFalse(report["passed"])
                self.assertFalse(report["strictly_decreasing"])
                self.assertIsNone(report["losses"][step_idx])
                if step_idx == 9:
                    self.assertIsNone(report["loss_step_9"])
                self._assert_all_cleaned_up(res.stderr)

    def test_teardown_failures_gate_passed_before_json_and_finish_cleanup(self):
        for env_key in (
            "FAIL_GRAPH_EXEC_DESTROY",
            "FAIL_GRAPH_DESTROY",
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

    def test_nvrtc_compile_failure_handles_log_errors_and_cleans_up(self):
        cases = (
            ({"FAIL_NVRTC_COMPILE": "6"}, True),
            ({"FAIL_NVRTC_COMPILE": "6", "FAIL_NVRTC_LOG_SIZE": "1"}, False),
            ({"FAIL_NVRTC_COMPILE": "6", "FAIL_NVRTC_LOG": "1"}, False),
            ({"FAIL_NVRTC_COMPILE": "6", "FAIL_NVRTC_LOG_ALLOC": "1"}, False),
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
                for line in res.stderr.splitlines():
                    if line.startswith("STUB_COUNTERS "):
                        c = {k: int(v) for k, v in (item.split("=", 1) for item in line.split()[1:])}
                        self.assertEqual(c["nvrtc_destroys"], 1)
                        self.assertEqual(c["ctxs"], 1)
                        break
                else:
                    self.fail(f"missing STUB_COUNTERS in stderr: {res.stderr!r}")


if __name__ == "__main__":
    unittest.main()
