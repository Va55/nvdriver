# SPDX-License-Identifier: MIT
"""Offline CPU-stub tests for tools/cuda_rc_recovery_parity.c."""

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
SOURCE = ROOT / "tools" / "cuda_rc_recovery_parity.c"

STUB_C = r"""
#define _GNU_SOURCE
#include <dlfcn.h>
#include <signal.h>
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

static int g_ctx_creates = 0;
static int g_ctx_destroys = 0;
static int g_mem_frees = 0;
static int g_mod_unloads = 0;
static int g_fault_pending = 0;
static int g_saw_fault = 0;

CUresult cuInit(unsigned int flags) { (void)flags; return 0; }
CUresult cuDeviceGet(CUdevice *d, int ord) { *d = ord; return 0; }
CUresult cuDeviceGetAttribute(int *val, int attr, CUdevice dev) {
    (void)dev;
    if (attr == 75) { *val = 7; return 0; }
    if (attr == 76) { *val = 0; return 0; }
    *val = 0;
    return 0;
}
CUresult cuCtxCreate_v2(CUcontext *ctx, unsigned int flags, CUdevice dev) {
    (void)flags; (void)dev;
    g_ctx_creates++;
    if (g_ctx_creates == 2 && env_int("FAIL_SAME_PROC_CREATE")) {
        return env_int("FAIL_SAME_PROC_CREATE");
    }
    *ctx = (CUcontext)(uintptr_t)(0x100 + g_ctx_creates);
    return 0;
}
CUresult cuCtxDestroy_v2(CUcontext ctx) {
    (void)ctx;
    g_ctx_destroys++;
    if (g_ctx_destroys == 2 && env_int("FAIL_CTX2_DESTROY")) {
        return env_int("FAIL_CTX2_DESTROY");
    }
    if (g_ctx_destroys == 1 && !g_saw_fault && env_int("FAIL_CHILD_CTX_DESTROY")) {
        return env_int("FAIL_CHILD_CTX_DESTROY");
    }
    return 0;
}
CUresult cuCtxSynchronize(void) {
    if (g_fault_pending) {
        if (env_int("TRIGGER_FAULT_WATCHDOG")) {
            raise(SIGALRM);
        }
        g_fault_pending = 0;
        return 700; /* CUDA_ERROR_ILLEGAL_ADDRESS */
    }
    return 0;
}
CUresult cuMemAlloc_v2(CUdeviceptr *dptr, size_t bytes) {
    void *p = calloc(1, bytes);
    if (!p) return 2;
    *dptr = (CUdeviceptr)(uintptr_t)p;
    return 0;
}
CUresult cuMemFree_v2(CUdeviceptr dptr) {
    g_mem_frees++;
    free((void *)(uintptr_t)dptr);
    if (env_int("FAIL_PHASE1_FREE") && g_mem_frees == 1) {
        return env_int("FAIL_PHASE1_FREE");
    }
    return 0;
}
CUresult cuMemcpyDtoH_v2(void *dst, CUdeviceptr src, size_t bytes) {
    memcpy(dst, (const void *)(uintptr_t)src, bytes);
    return 0;
}
CUresult cuModuleLoadData(CUmodule *mod, const void *img) {
    (void)img;
    static int mid = 0;
    *mod = (CUmodule)(uintptr_t)(0x200 + (++mid));
    return 0;
}
CUresult cuModuleUnload(CUmodule mod) {
    (void)mod;
    g_mod_unloads++;
    if (env_int("FAIL_PHASE1_UNLOAD") && g_mod_unloads == 1) {
        return env_int("FAIL_PHASE1_UNLOAD");
    }
    return 0;
}
CUresult cuModuleGetFunction(CUfunction *fn, CUmodule mod, const char *name) {
    (void)mod;
    if (strcmp(name, "fill_pattern_u32") == 0) *fn = (CUfunction)(uintptr_t)1;
    else if (strcmp(name, "trigger_illegal_write") == 0) *fn = (CUfunction)(uintptr_t)2;
    else return 500;
    return 0;
}
CUresult cuLaunchKernel(CUfunction f,
                        unsigned int gx, unsigned int gy, unsigned int gz,
                        unsigned int bx, unsigned int by, unsigned int bz,
                        unsigned int shared, CUstream stream,
                        void **params, void **extra) {
    (void)gx; (void)gy; (void)gz; (void)bx; (void)by; (void)bz;
    (void)shared; (void)stream; (void)extra;
    if ((uintptr_t)f == 1) {
        uint32_t *out = (uint32_t *)(uintptr_t)(*(CUdeviceptr *)params[0]);
        uint32_t count = *(uint32_t *)params[1];
        uint32_t seed = *(uint32_t *)params[2];
        for (uint32_t i = 0; i < count; i++) {
            out[i] = (i * 2654435761u) ^ seed ^ 0xA5A55A5Au;
        }
        return 0;
    }
    if ((uintptr_t)f == 2) {
        g_fault_pending = 1;
        g_saw_fault = 1;
        return 0;
    }
    return 500;
}
"""


def _build_probe(tmpdir: Path) -> Path:
    stub = tmpdir / "stub.c"
    probe = tmpdir / "cuda_rc_recovery_parity"
    stub.write_text(STUB_C, encoding="utf-8")
    subprocess.run(
        [
            *cc_cmd(),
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
            "-o",
            str(probe),
        ],
        check=True,
        timeout=60,
    )
    return probe


class CudaRcRecoveryParityTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls._tmpdir = tempfile.TemporaryDirectory(prefix="nvdriver-rc-recovery-")
        cls.addClassCleanup(cls._tmpdir.cleanup)
        cls.probe = _build_probe(Path(cls._tmpdir.name))

    def _run_probe(self, *args, extra_env=None):
        env = dict(os.environ)
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            [str(self.probe), *args],
            capture_output=True,
            text=True,
            env=env,
            check=False,
            timeout=15,
        )

    def test_baseline_same_proc_recovery_passes(self):
        res = self._run_probe()
        self.assertEqual(res.returncode, 0, res.stderr)
        report = json.loads(res.stdout)
        self.assertTrue(report["passed"])
        self.assertTrue(report["phase1_ok"])
        self.assertEqual(report["fault_sync_rc"], 700)
        self.assertTrue(report["same_proc_ok"])
        self.assertFalse(report["fresh_proc_ok"])
        self.assertTrue(report["phase3_ok"])

    def test_phase1_memfree_and_unload_errors_fail(self):
        for env_key in ("FAIL_PHASE1_FREE", "FAIL_PHASE1_UNLOAD"):
            with self.subTest(env_key=env_key):
                res = self._run_probe(extra_env={env_key: "719"})
                self.assertEqual(res.returncode, 1)
                self.assertIn("Phase 1 failed: rc=719", res.stderr)
        res = self._run_probe(extra_env={"FAIL_PHASE1_FREE": "718", "FAIL_PHASE1_UNLOAD": "719"})
        self.assertEqual(res.returncode, 1)
        self.assertIn("Phase 1 failed: rc=718", res.stderr)

    def test_fault_sync_watchdog_reports_timeout(self):
        res = self._run_probe(extra_env={"TRIGGER_FAULT_WATCHDOG": "1"})
        self.assertEqual(res.returncode, 124, res.stderr)
        self.assertEqual(json.loads(res.stdout), {"passed": False, "error": "watchdog_timeout"})

    def test_ctx2_destroy_failure_marks_same_proc_failed_and_falls_back(self):
        res = self._run_probe(extra_env={"FAIL_CTX2_DESTROY": "719"})
        self.assertEqual(res.returncode, 0, res.stderr)
        report = json.loads(res.stdout)
        self.assertFalse(report["same_proc_ok"])
        self.assertEqual(report["same_proc_run_rc"], 719)
        self.assertTrue(report["fresh_proc_ok"])
        self.assertTrue(report["passed"])

    def test_phase3_child_ctx_destroy_failure_fails_fresh_proc_recovery(self):
        res = self._run_probe(
            extra_env={"FAIL_SAME_PROC_CREATE": "700", "FAIL_CHILD_CTX_DESTROY": "719"}
        )
        self.assertEqual(res.returncode, 1)
        report = json.loads(res.stdout)
        self.assertFalse(report["same_proc_ok"])
        self.assertFalse(report["fresh_proc_ok"])
        self.assertFalse(report["phase3_ok"])
        self.assertFalse(report["passed"])


if __name__ == "__main__":
    unittest.main()
