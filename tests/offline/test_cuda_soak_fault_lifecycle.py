# SPDX-License-Identifier: MIT
"""Offline CPU-stub tests for tools/cuda_soak_fault_lifecycle_test.c."""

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
SOURCE = ROOT / "tools" / "cuda_soak_fault_lifecycle_test.c"

STUB_C = r"""
#define _GNU_SOURCE
#include <dlfcn.h>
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

static int g_spin_pending = 0;
static int g_fault_pending = 0;
static int g_mem_frees = 0;
static int g_mod_unloads = 0;
static int g_ctx_destroys = 0;

CUresult cuInit(unsigned int flags) { (void)flags; return 0; }
CUresult cuDeviceGetCount(int *c) { *c = 2; return 0; }
CUresult cuDeviceGet(CUdevice *d, int ord) { *d = ord; return 0; }
CUresult cuDeviceGetAttribute(int *val, int attr, CUdevice dev) {
    (void)dev;
    if (attr == 75) { *val = 7; return 0; }
    if (attr == 76) { *val = 0; return 0; }
    *val = 0;
    return 0;
}
CUresult cuCtxCreate_v2(CUcontext *ctx, unsigned int flags, CUdevice dev) {
    (void)flags;
    *ctx = (CUcontext)(uintptr_t)(0x100 + dev);
    return 0;
}
CUresult cuCtxDestroy_v2(CUcontext ctx) {
    (void)ctx;
    g_ctx_destroys++;
    int fail = env_int("FAIL_LAUNCH_CTX_DESTROY");
    return fail ? fail : 0;
}
CUresult cuCtxSynchronize(void) {
    if (g_spin_pending) {
        g_spin_pending = 0;
        sleep(5);
        return 0;
    }
    if (g_fault_pending) {
        g_fault_pending = 0;
        return 700;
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
    int fail = env_int("FAIL_LAUNCH_MEMFREE");
    return fail ? fail : 0;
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
    int fail = env_int("FAIL_LAUNCH_UNLOAD");
    return fail ? fail : 0;
}
CUresult cuModuleGetFunction(CUfunction *fn, CUmodule mod, const char *name) {
    (void)mod;
    if (strcmp(name, "fill_pattern_u32") == 0) *fn = (CUfunction)(uintptr_t)1;
    else if (strcmp(name, "spin_kernel") == 0) *fn = (CUfunction)(uintptr_t)2;
    else if (strcmp(name, "trigger_illegal_write") == 0) *fn = (CUfunction)(uintptr_t)3;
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
        g_spin_pending = 1;
        return 0;
    }
    if ((uintptr_t)f == 3) {
        g_fault_pending = 1;
        return 0;
    }
    return 500;
}

__attribute__((destructor))
static void dump_counters(void) {
    if (env_int("REPORT_TEARDOWN")) {
        fprintf(stderr, "TEARDOWN free=%d unload=%d destroy=%d\n",
                g_mem_frees, g_mod_unloads, g_ctx_destroys);
    }
}
"""


def _build_probe(tmpdir: Path) -> Path:
    stub = tmpdir / "stub.c"
    probe = tmpdir / "cuda_soak_fault_lifecycle_test"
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


class CudaSoakFaultLifecycleTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls._tmpdir = tempfile.TemporaryDirectory(prefix="nvdriver-soak-lifecycle-")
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
            timeout=20,
        )

    def test_full_three_phase_soak_passes(self):
        res = self._run_probe("--rounds", "2", "--words", "64", "--timeout", "15")
        self.assertEqual(res.returncode, 0, res.stderr)
        report = json.loads(res.stdout)
        self.assertTrue(report["passed"])
        self.assertEqual(report["gpu_count"], 2)
        self.assertEqual(report["rounds"], 2)
        self.assertTrue(report["sigkill_recovered"])
        self.assertTrue(report["xid31_recovered"])

    def test_worker_launch_teardown_errors_fail_and_complete_cleanup(self):
        for env_key in (
            "FAIL_LAUNCH_MEMFREE",
            "FAIL_LAUNCH_UNLOAD",
            "FAIL_LAUNCH_CTX_DESTROY",
        ):
            with self.subTest(env_key=env_key):
                res = self._run_probe(
                    "--worker-launch",
                    "0",
                    "64",
                    "1234",
                    extra_env={env_key: "700", "REPORT_TEARDOWN": "1"},
                )
                self.assertEqual(res.returncode, 17, res.stderr)
                self.assertIn("TEARDOWN free=1 unload=1 destroy=1", res.stderr)

    def test_soak_phase1_fails_when_worker_teardown_fails(self):
        res = self._run_probe(
            "--rounds",
            "1",
            "--words",
            "64",
            "--timeout",
            "15",
            extra_env={"FAIL_LAUNCH_CTX_DESTROY": "700"},
        )
        self.assertEqual(res.returncode, 1)
        report = json.loads(res.stdout)
        self.assertFalse(report["passed"])
        self.assertEqual(report["error"], "phase1_worker_failed")
        self.assertEqual(report["code"], 17)


if __name__ == "__main__":
    unittest.main()
