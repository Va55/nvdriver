#!/usr/bin/env python3
"""Offline CPU-stub regression tests for tools/cuda_large_vram_parity.c."""

from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "tools" / "cuda_large_vram_parity.c"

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
typedef void *CUgraphNode;
typedef void *CUgraphExec;
typedef uint64_t CUdeviceptr;
typedef void *cublasHandle_t;
typedef int cufftHandle;

typedef struct {
    CUfunction func;
    unsigned int gridDimX, gridDimY, gridDimZ;
    unsigned int blockDimX, blockDimY, blockDimZ;
    unsigned int sharedMemBytes;
    void **kernelParams;
    void **extra;
} CUDA_KERNEL_NODE_PARAMS_LOCAL;

typedef struct {
    size_t srcXInBytes, srcY, srcZ, srcLOD;
    int srcMemoryType;
    const void *srcHost;
    CUdeviceptr srcDevice;
    void *srcArray;
    void *reserved0;
    size_t srcPitch, srcHeight;
    size_t dstXInBytes, dstY, dstZ, dstLOD;
    int dstMemoryType;
    void *dstHost;
    CUdeviceptr dstDevice;
    void *dstArray;
    void *reserved1;
    size_t dstPitch, dstHeight;
    size_t WidthInBytes, Height, Depth;
} CUDA_MEMCPY3D_LOCAL;

static void *const LIB_CUDA_TOK = (void *)(uintptr_t)0x1001;
static void *const LIB_CUBLAS_TOK = (void *)(uintptr_t)0x1002;
static void *const LIB_CUFFT_TOK = (void *)(uintptr_t)0x1003;

static int env_int(const char *name) {
    const char *v = getenv(name);
    return (v && *v) ? atoi(v) : 0;
}

static size_t env_size(const char *name) {
    const char *v = getenv(name);
    return (v && *v) ? (size_t)strtoull(v, NULL, 10) : 0;
}

static int g_dlopen_cuda = 0, g_dlclose_cuda = 0;
static int g_dlopen_cublas = 0, g_dlclose_cublas = 0;
static int g_dlopen_cufft = 0, g_dlclose_cufft = 0;

extern void *__real_dlopen(const char *path, int flags);
extern int __real_dlclose(void *handle);
extern void *__real_dlsym(void *handle, const char *sym);
extern void *__real_malloc(size_t size);

static void *self_handle(void) {
    static void *h = NULL;
    if (!h) {
        h = __real_dlopen(NULL, RTLD_NOW);
    }
    return h;
}

/* Simulated dlopen failures bypass the loader's dlerror state. */
char *__wrap_dlerror(void) {
    return "stub loader error";
}

void *__wrap_dlopen(const char *path, int flags) {
    if (path) {
        if (strstr(path, "libcuda")) {
            if (env_int("FAIL_DLOPEN_CUDA")) return NULL;
            g_dlopen_cuda++;
            return LIB_CUDA_TOK;
        }
        if (strstr(path, "libcublas")) {
            if (env_int("FAIL_DLOPEN_CUBLAS")) return NULL;
            g_dlopen_cublas++;
            return LIB_CUBLAS_TOK;
        }
        if (strstr(path, "libcufft")) {
            if (env_int("FAIL_DLOPEN_CUFFT")) return NULL;
            g_dlopen_cufft++;
            return LIB_CUFFT_TOK;
        }
    }
    return __real_dlopen(path, flags);
}

void *__wrap_dlsym(void *handle, const char *sym) {
    if (handle == LIB_CUDA_TOK || handle == LIB_CUBLAS_TOK || handle == LIB_CUFFT_TOK) {
        return __real_dlsym(self_handle(), sym);
    }
    return __real_dlsym(handle, sym);
}

int __wrap_dlclose(void *handle) {
    if (handle == LIB_CUDA_TOK) {
        g_dlclose_cuda++;
        return 0;
    }
    if (handle == LIB_CUBLAS_TOK) {
        g_dlclose_cublas++;
        return 0;
    }
    if (handle == LIB_CUFFT_TOK) {
        g_dlclose_cufft++;
        return 0;
    }
    return __real_dlclose(handle);
}

void *__wrap_malloc(size_t size) {
    size_t fail_sz = env_size("FAIL_MALLOC_SIZE");
    if (fail_sz && size == fail_sz) {
        return NULL;
    }
    return __real_malloc(size);
}

static int g_mem_allocs = 0, g_mem_frees = 0;
static int g_cublas_destroys = 0, g_cufft_destroys = 0;
static int g_stream_destroys = 0, g_graph_destroys = 0, g_gexec_destroys = 0;
static int g_mod_unloads = 0, g_ctx_destroys = 0;
static CUgraphNode g_last_node = NULL;

typedef struct {
    int is_memcpy;
    CUdeviceptr src;
    CUdeviceptr dst;
    uint32_t count;
    uint32_t step;
    size_t bytes;
} GraphOp;

#define MAX_GRAPH_OPS 1024
static GraphOp g_ops[MAX_GRAPH_OPS];
static int g_n_ops = 0;

static float f16_to_f32_simple(uint16_t h) {
    switch (h) {
    case 0x3400u: return  0.25f;
    case 0x3800u: return  0.50f;
    case 0x3A00u: return  0.75f;
    case 0x3C00u: return  1.00f;
    case 0xB400u: return -0.25f;
    case 0xB800u: return -0.50f;
    case 0xBA00u: return -0.75f;
    default:      return  0.00f;
    }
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
    return env_int("FAIL_CTX_DESTROY");
}
CUresult cuCtxSetCurrent(CUcontext ctx) {
    (void)ctx;
    return env_int("FAIL_CTX_SET_CURRENT");
}
CUresult cuCtxSynchronize(void) { return 0; }
CUresult cuMemGetInfo_v2(size_t *free_b, size_t *total_b) {
    /* Report 2 GiB free so Test 1 takes the vram_4g_skipped path offline without 4.5 GiB RAM. */
    *free_b = 2ULL * 1024ULL * 1024ULL * 1024ULL;
    *total_b = 4ULL * 1024ULL * 1024ULL * 1024ULL;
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
static int g_fft_forward_done = 0;
CUresult cuMemcpyDtoH_v2(void *dst, CUdeviceptr src, size_t bytes) {
    memcpy(dst, (const void *)(uintptr_t)src, bytes);
    if (g_fft_forward_done) {
        /* Damage only the host copy. The inverse still sees the correct spectrum. */
        float *bins = dst;
        if (env_int("INJECT_FFT_FORWARD_NAN")) bins[bytes / sizeof(float) - 1] = NAN;
        if (env_int("INJECT_FFT_FORWARD_INF")) bins[0] = INFINITY;
    }
    return 0;
}
CUresult cuMemcpyDtoD_v2(CUdeviceptr dst, CUdeviceptr src, size_t bytes) {
    memcpy((void *)(uintptr_t)dst, (const void *)(uintptr_t)src, bytes);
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
    return env_int("FAIL_MOD_UNLOAD");
}
CUresult cuModuleGetFunction(CUfunction *fn, CUmodule mod, const char *name) {
    (void)mod;
    if (strcmp(name, "fill_vram_u32") == 0) *fn = (CUfunction)(uintptr_t)0x301;
    else if (strcmp(name, "graph_lcg_step") == 0) *fn = (CUfunction)(uintptr_t)0x302;
    else return 500;
    return 0;
}
CUresult cuLaunchKernel(CUfunction f, unsigned int gx, unsigned int gy, unsigned int gz,
                        unsigned int bx, unsigned int by, unsigned int bz,
                        unsigned int shared, CUstream s, void **params, void **extra) {
    (void)f; (void)gx; (void)gy; (void)gz; (void)bx; (void)by; (void)bz;
    (void)shared; (void)s; (void)params; (void)extra;
    return 0;
}
CUresult cuStreamCreate(CUstream *s, unsigned int flags) {
    (void)flags;
    *s = (CUstream)(uintptr_t)0x400;
    return 0;
}
CUresult cuStreamSynchronize(CUstream s) { (void)s; return 0; }
CUresult cuStreamDestroy_v2(CUstream s) {
    (void)s;
    g_stream_destroys++;
    return env_int("FAIL_STREAM_DESTROY");
}
CUresult cuGraphCreate(CUgraph *g, unsigned int flags) {
    (void)flags;
    g_n_ops = 0;
    g_last_node = NULL;
    *g = (CUgraph)(uintptr_t)0x500;
    return 0;
}
CUresult cuGraphAddKernelNode(CUgraphNode *node, CUgraph g, const CUgraphNode *deps,
                              size_t ndeps, const CUDA_KERNEL_NODE_PARAMS_LOCAL *params) {
    (void)g;
    if (g_n_ops == 0) {
        if (ndeps != 0 || deps != NULL) return 1;
    } else {
        if (ndeps != 1 || deps == NULL || deps[0] != g_last_node) return 1;
    }
    if (g_n_ops >= MAX_GRAPH_OPS) return 2;
    GraphOp *op = &g_ops[g_n_ops++];
    op->is_memcpy = 0;
    op->src = *(CUdeviceptr *)params->kernelParams[0];
    op->dst = *(CUdeviceptr *)params->kernelParams[1];
    op->count = *(uint32_t *)params->kernelParams[2];
    op->step = *(uint32_t *)params->kernelParams[3];
    *node = (CUgraphNode)(uintptr_t)(0x1000 + g_n_ops);
    g_last_node = *node;
    return 0;
}
CUresult cuGraphAddMemcpyNode(CUgraphNode *node, CUgraph g, const CUgraphNode *deps,
                              size_t ndeps, const CUDA_MEMCPY3D_LOCAL *mc, CUcontext ctx) {
    (void)g; (void)ctx;
    if (g_n_ops == 0) {
        if (ndeps != 0 || deps != NULL) return 1;
    } else {
        if (ndeps != 1 || deps == NULL || deps[0] != g_last_node) return 1;
    }
    if (g_n_ops >= MAX_GRAPH_OPS) return 2;
    GraphOp *op = &g_ops[g_n_ops++];
    op->is_memcpy = 1;
    op->src = mc->srcDevice;
    op->dst = mc->dstDevice;
    op->bytes = mc->WidthInBytes;
    *node = (CUgraphNode)(uintptr_t)(0x1000 + g_n_ops);
    g_last_node = *node;
    return 0;
}
CUresult cuGraphInstantiateWithFlags(CUgraphExec *ge, CUgraph g, unsigned long long flags) {
    (void)g; (void)flags;
    *ge = (CUgraphExec)(uintptr_t)0x600;
    return 0;
}
CUresult cuGraphLaunch(CUgraphExec ge, CUstream s) {
    (void)ge; (void)s;
    for (int i = 0; i < g_n_ops; i++) {
        GraphOp *op = &g_ops[i];
        if (op->is_memcpy) {
            memcpy((void *)(uintptr_t)op->dst, (const void *)(uintptr_t)op->src, op->bytes);
        } else {
            const uint32_t *src = (const uint32_t *)(uintptr_t)op->src;
            uint32_t *dst = (uint32_t *)(uintptr_t)op->dst;
            for (uint32_t j = 0; j < op->count; j++) {
                dst[j] = (src[j] * 1664525u + 1013904223u) ^ op->step;
            }
        }
    }
    return 0;
}
CUresult cuGraphExecDestroy(CUgraphExec ge) {
    (void)ge;
    g_gexec_destroys++;
    return env_int("FAIL_GEXEC_DESTROY");
}
CUresult cuGraphDestroy(CUgraph g) {
    (void)g;
    g_graph_destroys++;
    return env_int("FAIL_GRAPH_DESTROY");
}

int cublasCreate_v2(cublasHandle_t *h) { *h = (cublasHandle_t)(uintptr_t)0x700; return 0; }
int cublasDestroy_v2(cublasHandle_t h) {
    (void)h;
    g_cublas_destroys++;
    return env_int("FAIL_CUBLAS_DESTROY");
}
int cublasGemmEx(cublasHandle_t h, int ta, int tb, int m, int n, int k,
                 const void *alpha, const void *A, int Atype, int lda,
                 const void *B, int Btype, int ldb, const void *beta,
                 void *C, int Ctype, int ldc, int computeType, int algo) {
    (void)h; (void)ta; (void)tb; (void)alpha; (void)Atype;
    (void)Btype; (void)beta; (void)Ctype; (void)computeType; (void)algo;
    const uint16_t *a = (const uint16_t *)A;
    const uint16_t *b = (const uint16_t *)B;
    float *c = (float *)C;
    if (m != 2048 || n != 2048 || k != 2048 || lda != m || ldb != k || ldc != m) return 1;
    /* Compute two full columns from the supplied matrices. Reuse a result
     * only after checking that the corresponding column of B repeats. */
    for (int col = 0; col < n; col++) {
        if (col >= 2) {
            if (memcmp(b + col * ldb, b + (col % 2) * ldb, k * sizeof(*b))) return 1;
            memcpy(c + col * ldc, c + (col % 2) * ldc, m * sizeof(*c));
            continue;
        }
        for (int r = 0; r < m; r++) {
            double acc = 0.0;
            for (int kk = 0; kk < k; kk++) {
                float va = f16_to_f32_simple(a[kk * lda + r]);
                float vb = f16_to_f32_simple(b[col * ldb + kk]);
                acc += (double)va * (double)vb;
            }
            c[col * ldc + r] = (float)acc;
        }
    }
    if (env_int("INJECT_GEMM_ZERO")) c[1] = 0;
    if (env_int("INJECT_GEMM_NAN")) c[1024 * ldc + 513] = NAN;
    if (env_int("INJECT_GEMM_INF")) c[(n - 1) * ldc + m - 2] = INFINITY;
    return 0;
}

enum { SIDE = 64, N3 = SIDE * SIDE * SIDE };
int cufftPlan3d(cufftHandle *plan, int nx, int ny, int nz, int type) {
    (void)type;
    if (nx != SIDE || ny != SIDE || nz != SIDE) return 1;
    g_fft_forward_done = 0;
    *plan = 42;
    return 0;
}
/* Independent direct DFT, one axis at a time, for the probe's in-place plan. */
int cufftExecC2C(cufftHandle plan, void *in, void *out, int dir) {
    if (plan != 42 || in != out || dir != (g_fft_forward_done ? 1 : -1)) return 1;
    g_fft_forward_done = dir == -1;
    float *data = out;
    if (env_int("INJECT_FFT_NOOP")) {
        /* The original mock could pass with just a scaled copy on the inverse. */
        if (dir == 1) {
            for (int i = 0; i < 2 * N3; i++) data[i] *= N3;
        }
        return 0;
    }
    if (env_int("INJECT_FFT_REVERSE")) dir = -dir;
    double re[SIDE], im[SIDE];
    for (int i = 0; i < SIDE; i++) {
        double phase = dir * 2 * acos(-1) * i / SIDE;
        re[i] = cos(phase);
        im[i] = sin(phase);
    }
    for (int stride = 1; stride < N3; stride *= SIDE) {
        for (int base = 0; base < N3; base++) {
            if ((base / stride) % SIDE) continue;
            float line[SIDE][2];
            for (int i = 0; i < SIDE; i++)
                memcpy(line[i], data + 2 * (base + i * stride), sizeof(line[i]));
            for (int k = 0; k < SIDE; k++) {
                double r = 0, s = 0;
                for (int i = 0; i < SIDE; i++) {
                    int j = (i * k) % SIDE;
                    r += line[i][0] * re[j] - line[i][1] * im[j];
                    s += line[i][0] * im[j] + line[i][1] * re[j];
                }
                data[2 * (base + k * stride)] = (float)r;
                data[2 * (base + k * stride) + 1] = (float)s;
            }
        }
    }
    if (!g_fft_forward_done && env_int("INJECT_FFT_NAN")) data[0] = NAN;
    return 0;
}
int cufftDestroy(cufftHandle plan) {
    (void)plan;
    g_cufft_destroys++;
    return env_int("FAIL_CUFFT_DESTROY");
}

__attribute__((destructor))
static void dump_counters(void) {
    fprintf(stderr,
            "STUB_COUNTERS mem_allocs=%d mem_frees=%d cublas=%d cufft=%d streams=%d graphs=%d gexecs=%d mods=%d ctxs=%d "
            "dlopen_cuda=%d dlclose_cuda=%d dlopen_cublas=%d dlclose_cublas=%d dlopen_cufft=%d dlclose_cufft=%d\n",
            g_mem_allocs, g_mem_frees, g_cublas_destroys, g_cufft_destroys,
            g_stream_destroys, g_graph_destroys, g_gexec_destroys,
            g_mod_unloads, g_ctx_destroys,
            g_dlopen_cuda, g_dlclose_cuda, g_dlopen_cublas, g_dlclose_cublas,
            g_dlopen_cufft, g_dlclose_cufft);
}
"""


def _build_probe(tmpdir: Path) -> Path:
    stub = tmpdir / "stub.c"
    exe = tmpdir / "cuda_large_vram_parity"
    stub.write_text(STUB_C, encoding="utf-8")
    cc = os.environ.get("CC", "cc")
    subprocess.run(
        [
            cc,
            "-O2",
            "-Wall",
            "-Wextra",
            "-Wshadow",
            "-Werror",
            "-rdynamic",
            "-Wl,--wrap=dlopen",
            "-Wl,--wrap=dlerror",
            "-Wl,--wrap=dlsym",
            "-Wl,--wrap=dlclose",
            "-Wl,--wrap=malloc",
            "-I",
            str(ROOT / "tools"),
            str(SOURCE),
            str(stub),
            "-ldl",
            "-lm",
            "-o",
            str(exe),
        ],
        check=True,
        timeout=60,
    )
    return exe


@unittest.skipUnless(shutil.which(os.environ.get("CC", "cc")), "needs a C compiler")
class CudaLargeVramParityTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls._tmpdir = tempfile.TemporaryDirectory(prefix="nvdriver-large-vram-")
        cls.addClassCleanup(cls._tmpdir.cleanup)
        cls.exe = _build_probe(Path(cls._tmpdir.name))

    def _run_raw(self, extra_env=None):
        env = dict(os.environ)
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            [str(self.exe)],
            capture_output=True,
            text=True,
            env=env,
            check=False,
            timeout=30,
        )

    def _run_probe(self, extra_env=None):
        res = self._run_raw(extra_env)
        return res, json.loads(res.stdout)

    def _parse_counters(self, stderr: str) -> dict[str, int]:
        for line in stderr.splitlines():
            if line.startswith("STUB_COUNTERS "):
                return {k: int(v) for k, v in (item.split("=", 1) for item in line.split()[1:])}
        self.fail(f"missing STUB_COUNTERS in stderr: {stderr!r}")

    def _assert_all_freed(self, stderr: str) -> None:
        c = self._parse_counters(stderr)
        self.assertGreater(c["mem_allocs"], 0)
        self.assertEqual(c["mem_allocs"], c["mem_frees"], c)
        self.assertEqual(c["cublas"], 1, c)
        self.assertEqual(c["cufft"], 1, c)
        self.assertEqual(c["streams"], 1, c)
        self.assertEqual(c["graphs"], 1, c)
        self.assertEqual(c["gexecs"], 1, c)
        self.assertEqual(c["mods"], 1, c)
        self.assertEqual(c["ctxs"], 1, c)
        self.assertGreaterEqual(c["dlopen_cuda"], 1, c)
        self.assertEqual(c["dlopen_cuda"], c["dlclose_cuda"], c)
        self.assertEqual(c["dlopen_cublas"], 1, c)
        self.assertEqual(c["dlclose_cublas"], 1, c)
        self.assertEqual(c["dlopen_cufft"], 1, c)
        self.assertEqual(c["dlclose_cufft"], 1, c)

    def test_baseline_runs_gemm_cufft_graph512_and_skips_4g_on_small_vram(self) -> None:
        res, report = self._run_probe()
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertTrue(report["passed"])
        self.assertTrue(report["vram_4g_skipped"])
        self.assertTrue(report["gemm2048_ok"])
        # Valid digest recorded in docs/FIELD-REPORT-tesla-p100-stock-baseline.md.
        self.assertEqual(report["gemm2048_digest"], "0x0a1c9dc5")
        self.assertTrue(report["cufft3d_ok"])
        self.assertTrue(report["graph512_ok"])
        self.assertEqual(report["rc_teardown"], 0)
        self._assert_all_freed(res.stderr)

    def test_gemm_rejects_errors_outside_the_old_sample(self) -> None:
        for key, coord in (
            ("INJECT_GEMM_ZERO", "(1,0)"),
            ("INJECT_GEMM_NAN", "(513,1024)"),
            ("INJECT_GEMM_INF", "(2046,2047)"),
        ):
            with self.subTest(key=key):
                res, report = self._run_probe({key: "1"})
                self.assertEqual(res.returncode, 1, res.stderr)
                self.assertFalse(report["gemm2048_ok"])
                self.assertFalse(report["passed"])
                self.assertNotEqual(report["gemm2048_digest"], "0x0a1c9dc5")
                self.assertIn(f"GEMM mismatch at {coord}", res.stderr)
                self.assertEqual(report["rc_teardown"], 0)
                self._assert_all_freed(res.stderr)

    def test_cufft_nan_fails_cufft3d_ok_and_passed(self) -> None:
        res, report = self._run_probe({"INJECT_FFT_NAN": "1"})
        self.assertEqual(res.returncode, 1)
        self.assertFalse(report["passed"])
        self.assertFalse(report["cufft3d_ok"])
        self.assertEqual(report["rc_teardown"], 0)
        self._assert_all_freed(res.stderr)

    def test_forward_spectrum_matters_even_with_a_good_round_trip(self) -> None:
        for key in ("INJECT_FFT_REVERSE", "INJECT_FFT_NOOP", "INJECT_FFT_FORWARD_NAN", "INJECT_FFT_FORWARD_INF"):
            with self.subTest(key=key):
                res, report = self._run_probe({key: "1"})
                self.assertEqual(res.returncode, 1, res.stderr)
                self.assertFalse(report["passed"])
                self.assertFalse(report["cufft3d_ok"])
                self.assertIn("cuFFT forward mismatch", res.stderr)
                self.assertNotIn("round-trip mismatch", res.stderr)
                self.assertEqual(report["rc_teardown"], 0)
                self._assert_all_freed(res.stderr)

    def test_teardown_failures_emit_json_gate_passed_and_finish_cleanup(self) -> None:
        for env_key in (
            "FAIL_CUBLAS_DESTROY",
            "FAIL_CUFFT_DESTROY",
            "FAIL_STREAM_DESTROY",
            "FAIL_GEXEC_DESTROY",
            "FAIL_GRAPH_DESTROY",
            "FAIL_MEM_FREE",
            "FAIL_MOD_UNLOAD",
            "FAIL_CTX_DESTROY",
        ):
            with self.subTest(env_key=env_key):
                res, report = self._run_probe({env_key: "700"})
                self.assertEqual(res.returncode, 1)
                self.assertFalse(report["passed"])
                self.assertEqual(report["rc_teardown"], 700)
                self._assert_all_freed(res.stderr)

    def test_library_load_failures_close_prior_libraries(self) -> None:
        res = self._run_raw({"FAIL_DLOPEN_CUBLAS": "1"})
        self.assertEqual(res.returncode, 2, res.stderr)
        c = self._parse_counters(res.stderr)
        self.assertEqual(c["dlopen_cuda"], 1, c)
        self.assertEqual(c["dlclose_cuda"], 1, c)
        self.assertEqual(c["dlopen_cublas"], 0, c)
        self.assertEqual(c["dlclose_cublas"], 0, c)
        self.assertEqual(c["dlopen_cufft"], 0, c)
        self.assertEqual(c["dlclose_cufft"], 0, c)

        res = self._run_raw({"FAIL_DLOPEN_CUFFT": "1"})
        self.assertEqual(res.returncode, 2, res.stderr)
        c = self._parse_counters(res.stderr)
        self.assertEqual(c["dlopen_cuda"], 1, c)
        self.assertEqual(c["dlclose_cuda"], 1, c)
        self.assertEqual(c["dlopen_cublas"], 1, c)
        self.assertEqual(c["dlclose_cublas"], 1, c)
        self.assertEqual(c["dlopen_cufft"], 0, c)
        self.assertEqual(c["dlclose_cufft"], 0, c)

    def test_host_allocation_failures_release_cuda_and_libraries(self) -> None:
        # 8 MiB: GEMM hGA (before cuMemAlloc); 2 MiB: cuFFT h3_in (after GEMM freed);
        # 64 KiB: Graph512 h_g0 (after GEMM + cuFFT freed).
        cases = [
            ("8388608", 1, 0),
            ("2097152", 1, 0),
            ("65536", 1, 1),
        ]
        for size_str, exp_cublas, exp_cufft in cases:
            with self.subTest(malloc_size=size_str):
                res = self._run_raw({"FAIL_MALLOC_SIZE": size_str})
                self.assertEqual(res.returncode, 2, res.stderr)
                c = self._parse_counters(res.stderr)
                self.assertEqual(c["mem_allocs"], c["mem_frees"], c)
                self.assertEqual(c["cublas"], exp_cublas, c)
                self.assertEqual(c["cufft"], exp_cufft, c)
                self.assertEqual(c["mods"], 1, c)
                self.assertEqual(c["ctxs"], 1, c)
                self.assertGreaterEqual(c["dlopen_cuda"], 1, c)
                self.assertEqual(c["dlopen_cuda"], c["dlclose_cuda"], c)
                self.assertEqual(c["dlopen_cublas"], 1, c)
                self.assertEqual(c["dlclose_cublas"], 1, c)
                self.assertEqual(c["dlopen_cufft"], 1, c)
                self.assertEqual(c["dlclose_cufft"], 1, c)

    def test_cublas_destroy_and_ctx_restore_failure_preserves_teardown_json(self) -> None:
        for env, expected_rc in (
            ({"FAIL_CUBLAS_DESTROY": "7", "FAIL_CTX_SET_CURRENT": "201"}, 7),
            ({"FAIL_CTX_SET_CURRENT": "201"}, 201),
        ):
            with self.subTest(env=env):
                res, data = self._run_probe(env)
                self.assertEqual(res.returncode, 1, res.stderr)
                self.assertFalse(data["passed"])
                self.assertEqual(data["rc_teardown"], expected_rc)
                self.assertFalse(data["cufft3d_ok"])
                self.assertFalse(data["graph512_ok"])
                c = self._parse_counters(res.stderr)
                self.assertEqual(c["mem_allocs"], c["mem_frees"], c)
                self.assertEqual(c["cublas"], 1, c)
                self.assertEqual(c["cufft"], 0, c)
                self.assertEqual(c["mods"], 1, c)
                self.assertEqual(c["ctxs"], 1, c)
                self.assertEqual(c["dlopen_cuda"], c["dlclose_cuda"], c)
                self.assertEqual(c["dlopen_cublas"], 1, c)
                self.assertEqual(c["dlclose_cublas"], 1, c)
                self.assertEqual(c["dlopen_cufft"], 1, c)
                self.assertEqual(c["dlclose_cufft"], 1, c)


if __name__ == "__main__":
    unittest.main()
