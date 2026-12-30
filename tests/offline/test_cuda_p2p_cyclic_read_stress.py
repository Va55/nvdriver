"""Offline tests for tools/cuda_p2p_cyclic_read_stress.c teardown and dlclose paths."""
from __future__ import annotations

import json
import os
from pathlib import Path
import shlex
import subprocess
import tempfile
import unittest

try:
    from ._process_group import run_process_group
except ImportError:
    from _process_group import run_process_group

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "tools" / "cuda_p2p_cyclic_read_stress.c"

STUB_C = r"""
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef int CUresult;
typedef int CUdevice;
typedef void *CUcontext;
typedef void *CUmodule;
typedef void *CUfunction;
typedef uint64_t CUdeviceptr;

static int g_dlopen_calls = 0;
static int g_dlclose_calls = 0;
static int g_disable_peer_calls = 0;
static int g_mem_free_calls = 0;
static int g_mod_unload_calls = 0;
static int g_ctx_destroy_calls = 0;
static int g_rounds_done = 0;
static int g_set_current_after_rounds = 0;
static CUcontext g_current_ctx = NULL;
static struct {
    CUcontext owner;
    void *ptr;
} g_allocs[16];
static int g_alloc_count = 0;

static int env_eq(const char *name, const char *val) {
    const char *v = getenv(name);
    return v && strcmp(v, val) == 0;
}

static void emit_summary(void) {
    fprintf(stderr,
            "STUB_SUMMARY dlopen=%d dlclose=%d disable_peer=%d mem_free=%d mod_unload=%d ctx_destroy=%d\n",
            g_dlopen_calls, g_dlclose_calls, g_disable_peer_calls,
            g_mem_free_calls, g_mod_unload_calls, g_ctx_destroy_calls);
}

void *__real_dlopen(const char *filename, int flags);
int __real_dlclose(void *handle);
void *__real_dlsym(void *handle, const char *symbol);
void *__real_malloc(size_t size);

static int g_fake_handle = 1;
static int g_after_devcount = 0;
static int g_host_malloc_calls = 0;

void *__wrap_malloc(size_t size) {
    const char *fail_at = getenv("FAIL_HOST_MALLOC");
    if (fail_at && g_after_devcount) {
        g_host_malloc_calls++;
        if (g_host_malloc_calls == atoi(fail_at)) {
            return NULL;
        }
    }
    return __real_malloc(size);
}

void *__wrap_dlopen(const char *filename, int flags) {
    if (filename && strstr(filename, "libcuda")) {
        static int registered = 0;
        if (!registered) {
            atexit(emit_summary);
            registered = 1;
        }
        g_dlopen_calls++;
        return &g_fake_handle;
    }
    return __real_dlopen(filename, flags);
}

int __wrap_dlclose(void *handle) {
    if (handle == &g_fake_handle) {
        g_dlclose_calls++;
        return 0;
    }
    return __real_dlclose(handle);
}

void *__wrap_dlsym(void *handle, const char *symbol) {
    if (handle == &g_fake_handle) {
        const char *missing = getenv("MISSING_SYM");
        if (missing && strcmp(missing, symbol) == 0) {
            return NULL;
        }
        return __real_dlsym(RTLD_DEFAULT, symbol);
    }
    return __real_dlsym(handle, symbol);
}

CUresult cuInit(unsigned int flags) {
    (void)flags;
    return getenv("FAIL_INIT") ? 100 : 0;
}

CUresult cuDeviceGetCount(int *count) {
    if (getenv("FAIL_DEVCOUNT")) {
        *count = 0;
        return 101;
    }
    const char *override = getenv("DEVCOUNT_VAL");
    *count = override ? atoi(override) : 2;
    g_after_devcount = 1;
    return 0;
}

CUresult cuDeviceGet(CUdevice *dev, int ordinal) {
    *dev = ordinal;
    return 0;
}

CUresult cuDeviceGetAttribute(int *pi, int attrib, CUdevice dev) {
    (void)attrib;
    (void)dev;
    *pi = 7;
    return 0;
}

CUresult cuCtxCreate_v2(CUcontext *ctx, unsigned int flags, CUdevice dev) {
    (void)flags;
    *ctx = (void *)(uintptr_t)(0x1000u + (unsigned)dev);
    g_current_ctx = *ctx;
    return 0;
}

CUresult cuCtxDestroy_v2(CUcontext ctx) {
    g_ctx_destroy_calls++;
    for (int i = 0; i < g_alloc_count; i++) {
        if (g_allocs[i].owner == ctx && g_allocs[i].ptr) {
            free(g_allocs[i].ptr);
            g_allocs[i].ptr = NULL;
        }
    }
    if (g_ctx_destroy_calls == 1 && env_eq("FAIL_TEARDOWN", "ctx_destroy")) {
        return 709;
    }
    return 0;
}

CUresult cuCtxSetCurrent(CUcontext ctx) {
    g_current_ctx = ctx;
    if (g_rounds_done >= 8) {
        g_set_current_after_rounds++;
        if (g_set_current_after_rounds == 1 && env_eq("FAIL_TEARDOWN", "disable_ctx")) {
            return 201;
        }
        if (g_set_current_after_rounds == 3 && env_eq("FAIL_TEARDOWN", "free_ctx")) {
            return 202;
        }
    }
    return 0;
}

CUresult cuCtxSynchronize(void) {
    return 0;
}

CUresult cuMemAlloc_v2(CUdeviceptr *ptr, size_t bytes) {
    void *p = calloc(1, bytes);
    if (!p) return 2;
    if (g_alloc_count < 16) {
        g_allocs[g_alloc_count].owner = g_current_ctx;
        g_allocs[g_alloc_count].ptr = p;
        g_alloc_count++;
    }
    *ptr = (CUdeviceptr)(uintptr_t)p;
    return 0;
}

CUresult cuMemFree_v2(CUdeviceptr ptr) {
    g_mem_free_calls++;
    void *p = (void *)(uintptr_t)ptr;
    for (int i = 0; i < g_alloc_count; i++) {
        if (g_allocs[i].ptr == p) {
            g_allocs[i].ptr = NULL;
            break;
        }
    }
    free(p);
    if (g_mem_free_calls == 1 && env_eq("FAIL_TEARDOWN", "mem_free")) {
        return 700;
    }
    return 0;
}

CUresult cuMemcpyHtoD_v2(CUdeviceptr dst, const void *src, size_t bytes) {
    memcpy((void *)(uintptr_t)dst, src, bytes);
    return 0;
}

CUresult cuMemcpyDtoH_v2(void *dst, CUdeviceptr src, size_t bytes) {
    memcpy(dst, (const void *)(uintptr_t)src, bytes);
    if (g_current_ctx == (void *)(uintptr_t)0x1001u) {
        g_rounds_done++;
    }
    return 0;
}

CUresult cuModuleLoadData(CUmodule *mod, const void *image) {
    (void)image;
    *mod = (void *)(uintptr_t)0x2000u;
    return 0;
}

CUresult cuModuleGetFunction(CUfunction *fn, CUmodule mod, const char *name) {
    (void)mod;
    (void)name;
    *fn = (void *)(uintptr_t)0x3000u;
    return 0;
}

CUresult cuModuleUnload(CUmodule mod) {
    (void)mod;
    g_mod_unload_calls++;
    if (g_mod_unload_calls == 1 && env_eq("FAIL_TEARDOWN", "module_unload")) {
        return 705;
    }
    return 0;
}

CUresult cuLaunchKernel(CUfunction fn,
                        unsigned int gx, unsigned int gy, unsigned int gz,
                        unsigned int bx, unsigned int by, unsigned int bz,
                        unsigned int shm, void *stream, void **params, void **extra) {
    (void)fn; (void)gx; (void)gy; (void)gz;
    (void)bx; (void)by; (void)bz; (void)shm; (void)stream; (void)extra;
    const uint32_t *src = (const uint32_t *)(uintptr_t)(*(const CUdeviceptr *)params[0]);
    uint32_t *dst = (uint32_t *)(uintptr_t)(*(const CUdeviceptr *)params[1]);
    uint32_t rxor = *(const uint32_t *)params[2];
    uint32_t cnt = *(const uint32_t *)params[3];
    /* On GPU 0, return its own source instead of GPU 1's without a CUDA error. */
    if (getenv("WRONG_PEER") && g_current_ctx == (void *)(uintptr_t)0x1000u) {
        src = g_allocs[0].ptr;
    }
    for (uint32_t i = 0; i < cnt; i++) {
        dst[i] = src[i] ^ rxor;
    }
    return 0;
}

CUresult cuDeviceCanAccessPeer(int *can, CUdevice dev, CUdevice peer) {
    (void)dev;
    (void)peer;
    *can = 1;
    return 0;
}

CUresult cuCtxEnablePeerAccess(CUcontext peer, unsigned int flags) {
    (void)peer;
    (void)flags;
    return 0;
}

CUresult cuCtxDisablePeerAccess(CUcontext peer) {
    (void)peer;
    g_disable_peer_calls++;
    if (g_disable_peer_calls == 1 && env_eq("FAIL_TEARDOWN", "disable_peer")) {
        return 704;
    }
    return 0;
}
"""


def _parse_summary(stderr: str) -> dict[str, int]:
    for line in reversed(stderr.splitlines()):
        if line.startswith("STUB_SUMMARY "):
            out: dict[str, int] = {}
            for tok in line.split()[1:]:
                k, v = tok.split("=", 1)
                out[k] = int(v)
            return out
    raise AssertionError(f"missing STUB_SUMMARY in stderr:\n{stderr}")


class CudaP2pCyclicReadStressTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls._td = tempfile.TemporaryDirectory(prefix="p2p_cyclic_test_")
        cls.addClassCleanup(cls._td.cleanup)
        tmp = Path(cls._td.name)
        stub_c = tmp / "stub.c"
        stub_c.write_text(STUB_C, encoding="utf-8")
        cls._bin = tmp / "cuda_p2p_cyclic_read_stress"
        cc = shlex.split(os.environ.get("CC", "cc")) or ["cc"]
        run_process_group(
            [
                *cc,
                "-O2",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-UNDEBUG",
                "-rdynamic",
                "-Wl,--wrap=dlopen",
                "-Wl,--wrap=dlclose",
                "-Wl,--wrap=dlsym",
                "-Wl,--wrap=malloc",
                str(SOURCE),
                str(stub_c),
                "-ldl",
                "-o",
                str(cls._bin),
            ],
            check=True,
            timeout=60,
        )

    def _run(self, extra_env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
        env = dict(os.environ)
        for k in (
            "FAIL_INIT",
            "MISSING_SYM",
            "FAIL_TEARDOWN",
            "FAIL_DEVCOUNT",
            "DEVCOUNT_VAL",
            "FAIL_HOST_MALLOC",
            "WRONG_PEER",
        ):
            env.pop(k, None)
        if extra_env:
            env.update(extra_env)
        res = run_process_group(
            [str(self._bin)],
            env=env,
            capture_output=True,
            text=True,
            check=False,
            timeout=15,
        )
        self.assertNotIn("runtime error:", res.stderr or "", res.stderr)
        return res

    def test_clean_run_releases_all_resources_and_dlcloses(self) -> None:
        res = self._run()
        self.assertEqual(res.returncode, 0, res.stderr)
        report = json.loads(res.stdout)
        self.assertTrue(report["passed"])
        self.assertEqual(report["rc"], 0)
        self.assertEqual(report["rc_teardown"], 0)
        summary = _parse_summary(res.stderr)
        self.assertGreaterEqual(summary["dlopen"], 1)
        self.assertEqual(summary["dlclose"], summary["dlopen"])
        self.assertEqual(summary["disable_peer"], 2)
        self.assertEqual(summary["mem_free"], 4)
        self.assertEqual(summary["mod_unload"], 2)
        self.assertEqual(summary["ctx_destroy"], 2)

    def test_wrong_peer_data_fails_even_when_cuda_calls_succeed(self) -> None:
        clean = json.loads(self._run().stdout)
        res = self._run({"WRONG_PEER": "1"})
        self.assertEqual(res.returncode, 1, res.stderr)
        report = json.loads(res.stdout)
        self.assertFalse(report["passed"])
        self.assertEqual(report["rc"], 0)
        self.assertEqual(report["rc_teardown"], 0)
        self.assertEqual(report["total_ff_timeouts"], 0)
        self.assertEqual(report["total_mismatches"], 8 * 131072)
        self.assertEqual(report["per_gpu_mismatches"], [8 * 131072, 0])
        # In the clean run each GPU reads the other GPU's source.
        gpu1_source, gpu0_source = clean["per_gpu_digests"]
        self.assertNotEqual(gpu1_source, gpu0_source)
        self.assertEqual(report["per_gpu_digests"], [gpu0_source, gpu0_source])

    def test_teardown_errors_are_reported_and_cleanup_completes(self) -> None:
        cases = [
            ("disable_peer", 704, 2, 4, 2, 2),
            ("disable_ctx", 201, 1, 4, 2, 2),
            ("free_ctx", 202, 2, 2, 1, 2),
            ("mem_free", 700, 2, 4, 2, 2),
            ("module_unload", 705, 2, 4, 2, 2),
            ("ctx_destroy", 709, 2, 4, 2, 2),
        ]
        for mode, want_rc, want_dis, want_free, want_unld, want_ctx in cases:
            with self.subTest(mode=mode):
                res = self._run({"FAIL_TEARDOWN": mode})
                self.assertEqual(res.returncode, 1, res.stderr)
                report = json.loads(res.stdout)
                self.assertFalse(report["passed"])
                self.assertEqual(report["rc"], 0)
                self.assertEqual(report["rc_teardown"], want_rc)
                summary = _parse_summary(res.stderr)
                self.assertGreaterEqual(summary["dlopen"], 1)
                self.assertEqual(summary["dlclose"], summary["dlopen"])
                self.assertEqual(summary["disable_peer"], want_dis)
                self.assertEqual(summary["mem_free"], want_free)
                self.assertEqual(summary["mod_unload"], want_unld)
                self.assertEqual(summary["ctx_destroy"], want_ctx)

    def test_early_exit_paths_dlclose_libcuda(self) -> None:
        res_init = self._run({"FAIL_INIT": "1"})
        self.assertEqual(res_init.returncode, 1)
        self.assertEqual(json.loads(res_init.stdout)["rc"], 100)
        summary_init = _parse_summary(res_init.stderr)
        self.assertEqual(summary_init["dlopen"], 1)
        self.assertEqual(summary_init["dlclose"], 1)

        res_sym = self._run({"MISSING_SYM": "cuCtxDisablePeerAccess"})
        self.assertEqual(res_sym.returncode, 2)
        summary_sym = _parse_summary(res_sym.stderr)
        self.assertEqual(summary_sym["dlopen"], 1)
        self.assertEqual(summary_sym["dlclose"], 1)

        res_cnt_err = self._run({"FAIL_DEVCOUNT": "1"})
        self.assertEqual(res_cnt_err.returncode, 1)
        self.assertEqual(json.loads(res_cnt_err.stdout)["rc"], 101)
        summary_cnt_err = _parse_summary(res_cnt_err.stderr)
        self.assertEqual(summary_cnt_err["dlopen"], 1)
        self.assertEqual(summary_cnt_err["dlclose"], 1)

        res_cnt_one = self._run({"DEVCOUNT_VAL": "1"})
        self.assertEqual(res_cnt_one.returncode, 1)
        self.assertEqual(json.loads(res_cnt_one.stdout)["device_count"], 1)
        summary_cnt_one = _parse_summary(res_cnt_one.stderr)
        self.assertEqual(summary_cnt_one["dlopen"], 1)
        self.assertEqual(summary_cnt_one["dlclose"], 1)

        for fail_idx in ("1", "2"):
            with self.subTest(fail_host_malloc=fail_idx):
                res_oom = self._run({"FAIL_HOST_MALLOC": fail_idx})
                self.assertEqual(res_oom.returncode, 2)
                summary_oom = _parse_summary(res_oom.stderr)
                self.assertEqual(summary_oom["dlopen"], 1)
                self.assertEqual(summary_oom["dlclose"], 1)


if __name__ == "__main__":
    unittest.main()
