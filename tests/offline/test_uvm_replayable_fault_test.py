#!/usr/bin/env python3
"""Offline CPU-stub regression tests for tools/uvm_replayable_fault_test.c."""

from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "tools" / "uvm_replayable_fault_test.c"
sys.path.insert(0, str(ROOT / "tests" / "vm"))
from cc_helper import cc_cmd  # noqa: E402

CC_CMD = cc_cmd()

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

static int g_dlopen_calls = 0, g_dlclose_calls = 0;

extern void *__real_dlopen(const char *path, int flags);
extern int __real_dlclose(void *handle);
void *__wrap_dlopen(const char *path, int flags) {
    if (path && strstr(path, "libcuda")) {
        g_dlopen_calls++;
        return __real_dlopen(NULL, RTLD_NOW);
    }
    return __real_dlopen(path, flags);
}
int __wrap_dlclose(void *handle) {
    g_dlclose_calls++;
    return __real_dlclose(handle);
}

static int env_int(const char *name) {
    const char *v = getenv(name);
    return (v && *v) ? atoi(v) : 0;
}

static int g_mem_allocs = 0, g_mem_frees = 0;
static int g_mod_loads = 0, g_mod_unloads = 0;
static int g_ctx_creates = 0, g_ctx_destroys = 0;

CUresult cuInit(unsigned int flags) { (void)flags; return 0; }
CUresult cuDeviceGet(CUdevice *d, int ord) { *d = ord; return 0; }
CUresult cuDeviceGetByPCIBusId(CUdevice *d, const char *bdf) { (void)bdf; *d = 0; return 0; }
CUresult cuDeviceGetAttribute(int *val, int attr, CUdevice dev) {
    (void)dev;
    if (attr == 75) { *val = 7; return 0; }
    if (attr == 76) { *val = 0; return 0; }
    *val = 1;
    return 0;
}
CUresult cuCtxCreate_v2(CUcontext *ctx, unsigned int flags, CUdevice dev) {
    (void)flags; (void)dev;
    g_ctx_creates++;
    *ctx = (CUcontext)(uintptr_t)0x100;
    return 0;
}
CUresult cuCtxDestroy_v2(CUcontext ctx) {
    (void)ctx;
    g_ctx_destroys++;
    return env_int("FAIL_CTX_DESTROY");
}
CUresult cuCtxSynchronize(void) { return 0; }

CUresult cuMemAllocManaged(CUdeviceptr *dptr, size_t bytes, unsigned int flags) {
    (void)flags;
    int fail_at = env_int("FAIL_ALLOC_AT");
    if (fail_at && (g_mem_allocs + 1) == fail_at) return 2;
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
    if (fail && g_mem_frees == 1) return fail;
    return 0;
}
CUresult cuModuleLoadData(CUmodule *mod, const void *img) {
    (void)img;
    g_mod_loads++;
    *mod = (CUmodule)(uintptr_t)(0x200 + g_mod_loads);
    return 0;
}
CUresult cuModuleUnload(CUmodule mod) {
    (void)mod;
    g_mod_unloads++;
    int fail = env_int("FAIL_MOD_UNLOAD");
    if (fail && g_mod_unloads == 1) return fail;
    return 0;
}
CUresult cuModuleGetFunction(CUfunction *fn, CUmodule mod, const char *name) {
    (void)mod;
    if (strcmp(name, "multipage_uvm_rw") == 0) *fn = (CUfunction)(uintptr_t)1;
    else if (strcmp(name, "shmem_atomic_sum") == 0) *fn = (CUfunction)(uintptr_t)2;
    else return 500;
    return 0;
}
CUresult cuLaunchKernel(CUfunction f, unsigned int gx, unsigned int gy, unsigned int gz,
                        unsigned int bx, unsigned int by, unsigned int bz,
                        unsigned int shared, void *stream, void **params, void **extra) {
    (void)gy; (void)gz; (void)by; (void)bz; (void)shared; (void)stream; (void)extra;
    if ((uintptr_t)f == 1) {
        uint32_t *base = (uint32_t *)(uintptr_t)(*(CUdeviceptr *)params[0]);
        uint32_t *sum = (uint32_t *)(uintptr_t)(*(CUdeviceptr *)params[1]);
        for (unsigned int p = 0; p < gx; p++) {
            for (unsigned int t = 0; t < bx; t++) {
                uint32_t idx = p * 1024u + t;
                base[idx] = (base[idx] ^ 0xA5A55A5Au) + p;
            }
            sum[0] += p + 1u;
        }
    } else if ((uintptr_t)f == 2) {
        uint32_t *out = (uint32_t *)(uintptr_t)(*(CUdeviceptr *)params[0]);
        uint32_t scale = *(uint32_t *)params[1];
        for (unsigned int b = 0; b < gx; b++) {
            uint32_t bsum = 0;
            for (unsigned int t = 0; t < bx; t++) {
                bsum += t + b + scale;
            }
            out[0] += bsum;
            out[1 + b] = bsum;
        }
    } else {
        return 500;
    }
    return 0;
}

__attribute__((destructor))
static void dump_counters(void) {
    fprintf(stderr, "STUB_COUNTERS mem=%d/%d mods=%d/%d ctxs=%d/%d dl=%d/%d\n",
            g_mem_allocs, g_mem_frees, g_mod_loads, g_mod_unloads,
            g_ctx_creates, g_ctx_destroys, g_dlopen_calls, g_dlclose_calls);
}
"""


def _build_probe(tmpdir: Path) -> Path:
    stub = tmpdir / "stub.c"
    exe = tmpdir / "uvm_replayable_fault_test"
    stub.write_text(STUB_C, encoding="utf-8")
    subprocess.run(
        [
            *CC_CMD,
            "-O2",
            "-Wall",
            "-Wextra",
            "-Wshadow",
            "-Werror",
            "-rdynamic",
            "-Wl,--wrap=dlopen",
            "-Wl,--wrap=dlclose",
            "-I",
            str(ROOT / "tools"),
            str(SOURCE),
            str(stub),
            "-ldl",
            "-o",
            str(exe),
        ],
        check=True,
        timeout=60,
    )
    return exe


_EXPLICIT_CC = bool(os.environ.get("CC", "").strip())


@unittest.skipUnless(
    _EXPLICIT_CC or (bool(CC_CMD) and shutil.which(CC_CMD[0]) is not None),
    "needs a C compiler",
)
class UvmReplayableFaultTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls._tmpdir = tempfile.TemporaryDirectory(prefix="nvdriver-uvm-fault-")
        cls.addClassCleanup(cls._tmpdir.cleanup)
        cls.exe = _build_probe(Path(cls._tmpdir.name))

    def _run(self, *args: str, extra_env=None):
        env = dict(os.environ)
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            [str(self.exe), *args],
            capture_output=True,
            text=True,
            env=env,
            check=False,
            timeout=30,
        )

    def _assert_balanced(self, stderr: str, *, want_mem: str = "3/3", want_mods: str = "2/2") -> None:
        for line in stderr.splitlines():
            if line.startswith("STUB_COUNTERS "):
                f = dict(item.split("=", 1) for item in line.split()[1:])
                self.assertEqual(f["mem"], want_mem, line)
                self.assertEqual(f["mods"], want_mods, line)
                self.assertEqual(f["ctxs"], "1/1", line)
                dl_o, dl_c = f["dl"].split("/")
                self.assertGreaterEqual(int(dl_o), 1, line)
                self.assertEqual(dl_o, dl_c, line)
                return
        self.fail(f"missing STUB_COUNTERS in stderr: {stderr!r}")

    def test_baseline_passes_with_exact_golden_shmem_digest(self) -> None:
        for argv in ((), ("0000:89:00.0",)):
            with self.subTest(argv=argv):
                res = self._run(*argv)
                self.assertEqual(res.returncode, 0, res.stderr)
                report = json.loads(res.stdout)
                self.assertTrue(report["passed"])
                self.assertTrue(report["multipage_ok"])
                self.assertTrue(report["shmem_ok"])
                self.assertEqual(report["block_sum"], 2080)
                self.assertEqual(report["shmem_total"], 2719744)
                self.assertEqual(report["uvm_managed_digest"], "0x5050221f")
                self.assertEqual(report["rc_teardown"], 0)
                self._assert_balanced(res.stderr)

    def test_teardown_failures_gate_passed_and_finish_cleanup(self) -> None:
        cases = (
            ({"FAIL_MOD_UNLOAD": "700", "FAIL_ALLOC_AT": "3"}, "2/2", "1/1"),
            ({"FAIL_MEM_FREE": "700", "FAIL_ALLOC_AT": "3"}, "2/2", "1/1"),
            ({"FAIL_CTX_DESTROY": "700"}, "3/3", "2/2"),
        )
        for extra_env, want_mem, want_mods in cases:
            with self.subTest(extra_env=extra_env):
                res = self._run(extra_env=extra_env)
                self.assertEqual(res.returncode, 1)
                report = json.loads(res.stdout)
                self.assertFalse(report["passed"])
                self.assertEqual(report["rc_teardown"], 700)
                self._assert_balanced(res.stderr, want_mem=want_mem, want_mods=want_mods)

    def test_simultaneous_teardown_errors_preserve_first_error_and_finish_cleanup(self) -> None:
        res = self._run(
            extra_env={
                "FAIL_MOD_UNLOAD": "701",
                "FAIL_MEM_FREE": "702",
                "FAIL_CTX_DESTROY": "703",
                "FAIL_ALLOC_AT": "3",
            }
        )
        self.assertEqual(res.returncode, 1)
        report = json.loads(res.stdout)
        self.assertFalse(report["passed"])
        self.assertEqual(report["rc_teardown"], 701)
        self._assert_balanced(res.stderr, want_mem="2/2", want_mods="1/1")

    def test_bad_cli_args_exit_2(self) -> None:
        for argv in (("",), ("-h",), ("a", "b")):
            with self.subTest(argv=argv):
                res = self._run(*argv)
                self.assertEqual(res.returncode, 2)


if __name__ == "__main__":
    unittest.main()
