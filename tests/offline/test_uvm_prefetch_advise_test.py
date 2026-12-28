#!/usr/bin/env python3
"""Offline CPU-stub regression tests for tools/uvm_prefetch_advise_test.c."""

from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "tools" / "uvm_prefetch_advise_test.c"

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
typedef void *CUstream;
typedef void *CUmodule;
typedef void *CUfunction;
typedef uint64_t CUdeviceptr;

#define CU_DEVICE_CPU ((CUdevice)-1)
#define CU_DEVICE_INVALID ((CUdevice)-2)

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
static int g_mod_unloads = 0, g_stream_destroys = 0, g_ctx_destroys = 0;
static int g_prefetches = 0;

/* Track per-half preferred location for the 256 KiB main buffer. */
static CUdeviceptr g_main_base = 0;
static size_t g_main_size = 0;
static int g_read_mostly = 0;
static CUdevice g_pref_lo = CU_DEVICE_INVALID;
static CUdevice g_pref_hi = CU_DEVICE_INVALID;
static CUdevice g_accessed_by = CU_DEVICE_INVALID;
static CUdevice g_last_prefetch = CU_DEVICE_INVALID;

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
    *ctx = (CUcontext)(uintptr_t)0x100;
    return 0;
}
CUresult cuCtxDestroy_v2(CUcontext ctx) {
    (void)ctx;
    g_ctx_destroys++;
    return env_int("FAIL_CTX_DESTROY");
}
CUresult cuStreamCreate(CUstream *s, unsigned int flags) {
    (void)flags;
    *s = (CUstream)(uintptr_t)0x200;
    return 0;
}
CUresult cuStreamDestroy_v2(CUstream s) {
    (void)s;
    g_stream_destroys++;
    return env_int("FAIL_STREAM_DESTROY");
}
CUresult cuStreamSynchronize(CUstream s) { (void)s; return 0; }

CUresult cuMemAllocManaged(CUdeviceptr *dptr, size_t bytes, unsigned int flags) {
    (void)flags;
    void *p = calloc(1, bytes ? bytes : 1);
    if (!p) return 2;
    g_mem_allocs++;
    *dptr = (CUdeviceptr)(uintptr_t)p;
    if (bytes > 4096u) {
        g_main_base = *dptr;
        g_main_size = bytes;
    }
    return 0;
}
CUresult cuMemFree_v2(CUdeviceptr dptr) {
    g_mem_frees++;
    free((void *)(uintptr_t)dptr);
    if (g_mem_frees == 1) {
        int fail = env_int("FAIL_MEM_FREE");
        if (fail) return fail;
    } else if (g_mem_frees == 2) {
        int fail2 = env_int("FAIL_MEM_FREE_2");
        if (fail2) return fail2;
    }
    return 0;
}

CUresult cuMemAdvise(CUdeviceptr ptr, size_t count, int advice, CUdevice dev) {
    int is_hi_only = (ptr == g_main_base + g_main_size / 2 && count == g_main_size / 2);
    switch (advice) {
    case 1: g_read_mostly = 1; break;
    case 2: g_read_mostly = 0; break;
    case 3:
        if (is_hi_only) { g_pref_hi = dev; }
        else { g_pref_lo = dev; g_pref_hi = dev; }
        break;
    case 4:
        if (is_hi_only) { g_pref_hi = CU_DEVICE_INVALID; }
        else { g_pref_lo = CU_DEVICE_INVALID; g_pref_hi = CU_DEVICE_INVALID; }
        break;
    case 5: g_accessed_by = dev; break;
    case 6: g_accessed_by = CU_DEVICE_INVALID; break;
    default: return 1;
    }
    return 0;
}

CUresult cuMemPrefetchAsync(CUdeviceptr ptr, size_t count, CUdevice dst, CUstream s) {
    (void)count; (void)s;
    g_prefetches++;
    if (ptr == g_main_base) g_last_prefetch = dst;
    return 0;
}

CUresult cuMemRangeGetAttribute(void *data, size_t data_size, int attr, CUdeviceptr ptr, size_t count) {
    if (attr == 1 && data_size >= sizeof(int)) {
        *(int *)data = g_read_mostly;
        return 0;
    }
    if (attr == 2 && data_size >= sizeof(CUdevice)) {
        if (ptr == g_main_base + g_main_size / 2 && count == g_main_size / 2) {
            *(CUdevice *)data = g_pref_hi;
        } else if (ptr == g_main_base && count == g_main_size / 2) {
            *(CUdevice *)data = g_pref_lo;
        } else {
            *(CUdevice *)data = (g_pref_lo == g_pref_hi) ? g_pref_lo : CU_DEVICE_INVALID;
        }
        return 0;
    }
    if (attr == 3 && data_size >= sizeof(CUdevice)) {
        CUdevice *arr = (CUdevice *)data;
        size_t n = data_size / sizeof(CUdevice);
        for (size_t i = 0; i < n; i++) arr[i] = CU_DEVICE_INVALID;
        arr[0] = g_accessed_by;
        return 0;
    }
    if (attr == 4 && data_size >= sizeof(CUdevice)) {
        *(CUdevice *)data = g_last_prefetch;
        return 0;
    }
    return 1;
}

CUresult cuMemRangeGetAttributes(void **data, size_t *sizes, int *attrs, size_t num,
                                 CUdeviceptr ptr, size_t count) {
    for (size_t i = 0; i < num; i++) {
        CUresult r = cuMemRangeGetAttribute(data[i], sizes[i], attrs[i], ptr, count);
        if (r != 0) return r;
    }
    return 0;
}

CUresult cuModuleLoadData(CUmodule *mod, const void *img) {
    (void)img;
    *mod = (CUmodule)(uintptr_t)0x300;
    return 0;
}
CUresult cuModuleUnload(CUmodule mod) {
    (void)mod;
    g_mod_unloads++;
    return env_int("FAIL_MOD_UNLOAD");
}
CUresult cuModuleGetFunction(CUfunction *fn, CUmodule mod, const char *name) {
    (void)mod;
    if (strcmp(name, "multipage_uvm_rw") != 0) return 500;
    *fn = (CUfunction)(uintptr_t)0x400;
    return 0;
}
CUresult cuLaunchKernel(CUfunction f, unsigned int gx, unsigned int gy, unsigned int gz,
                        unsigned int bx, unsigned int by, unsigned int bz,
                        unsigned int shared, CUstream s, void **params, void **extra) {
    (void)f; (void)gy; (void)gz; (void)by; (void)bz; (void)shared; (void)s; (void)extra;
    uint32_t *base = (uint32_t *)(uintptr_t)(*(CUdeviceptr *)params[0]);
    uint32_t *sum = (uint32_t *)(uintptr_t)(*(CUdeviceptr *)params[1]);
    uint32_t salt = *(uint32_t *)params[2];
    for (unsigned int p = 0; p < gx; p++) {
        for (unsigned int t = 0; t < bx; t++) {
            uint32_t idx = p * 1024u + t;
            base[idx] = (base[idx] ^ salt) + p;
        }
        sum[0] += p + 1u;
    }
    return 0;
}

__attribute__((destructor))
static void dump_counters(void) {
    fprintf(stderr, "STUB_COUNTERS mem=%d/%d mods=%d streams=%d ctxs=%d prefetches=%d dl=%d/%d\n",
            g_mem_allocs, g_mem_frees, g_mod_unloads, g_stream_destroys,
            g_ctx_destroys, g_prefetches, g_dlopen_calls, g_dlclose_calls);
}
"""


def _build_probe(tmpdir: Path) -> Path:
    stub = tmpdir / "stub.c"
    exe = tmpdir / "uvm_prefetch_advise_test"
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


@unittest.skipUnless(shutil.which("cc"), "needs a C compiler")
class UvmPrefetchAdviseTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls._tmpdir = tempfile.TemporaryDirectory(prefix="nvdriver-uvm-prefetch-")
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

    def _assert_freed(self, stderr: str) -> dict[str, str]:
        for line in stderr.splitlines():
            if line.startswith("STUB_COUNTERS "):
                f = dict(item.split("=", 1) for item in line.split()[1:])
                self.assertEqual(f["mem"], "2/2", line)
                self.assertEqual(f["mods"], "1", line)
                self.assertEqual(f["streams"], "1", line)
                self.assertEqual(f["ctxs"], "1", line)
                dl_o, dl_c = f["dl"].split("/")
                self.assertGreaterEqual(int(dl_o), 1, line)
                self.assertEqual(dl_o, dl_c, line)
                return f
        self.fail(f"missing STUB_COUNTERS in stderr: {stderr!r}")

    def test_full_mode_passes_and_verifies_advise_and_prefetch(self) -> None:
        res = self._run("--mode", "full")
        self.assertEqual(res.returncode, 0, res.stderr)
        report = json.loads(res.stdout)
        self.assertTrue(report["passed"])
        self.assertTrue(report["advise_ok"])
        self.assertTrue(report["prefetch_ok"])
        self.assertEqual(report["sub0_pref_loc"], 0)
        self.assertEqual(report["sub1_pref_loc"], -1)
        self.assertEqual(report["pass1_sum"], 2080)
        self.assertEqual(report["pass2_sum"], 2080)
        self.assertEqual(report["rc_teardown"], 0)
        f = self._assert_freed(res.stderr)
        self.assertEqual(f["prefetches"], "8")

    def test_prefetched_and_unprefetched_only_modes(self) -> None:
        for mode, want_prefetches in (("prefetched-only", "2"), ("unprefetched-only", "0")):
            with self.subTest(mode=mode):
                res = self._run("0000:01:00.0", "--mode", mode)
                self.assertEqual(res.returncode, 0, res.stderr)
                report = json.loads(res.stdout)
                self.assertTrue(report["passed"])
                self.assertEqual(report["mode"], mode)
                self.assertEqual(report["sum"], 2080)
                self.assertEqual(report["mismatches"], 0)
                self.assertEqual(report["rc_teardown"], 0)
                f = self._assert_freed(res.stderr)
                self.assertEqual(f["prefetches"], want_prefetches)

    def test_teardown_failures_gate_passed_and_finish_cleanup(self) -> None:
        for mode in ("full", "prefetched-only"):
            for env_key, rc in (
                ("FAIL_MEM_FREE", 701),
                ("FAIL_MEM_FREE_2", 702),
                ("FAIL_MOD_UNLOAD", 703),
                ("FAIL_STREAM_DESTROY", 704),
                ("FAIL_CTX_DESTROY", 705),
            ):
                with self.subTest(mode=mode, env_key=env_key):
                    res = self._run("--mode", mode, extra_env={env_key: str(rc)})
                    self.assertEqual(res.returncode, 1)
                    report = json.loads(res.stdout)
                    self.assertFalse(report["passed"])
                    self.assertEqual(report["rc_teardown"], rc)
                    self._assert_freed(res.stderr)

    def test_simultaneous_teardown_errors_preserve_first_error(self) -> None:
        for mode in ("full", "prefetched-only"):
            with self.subTest(mode=mode):
                res = self._run(
                    "--mode",
                    mode,
                    extra_env={
                        "FAIL_MEM_FREE_2": "712",
                        "FAIL_MOD_UNLOAD": "713",
                        "FAIL_STREAM_DESTROY": "714",
                        "FAIL_CTX_DESTROY": "715",
                    },
                )
                self.assertEqual(res.returncode, 1)
                report = json.loads(res.stdout)
                self.assertFalse(report["passed"])
                self.assertEqual(report["rc_teardown"], 712)
                self._assert_freed(res.stderr)

    def test_bad_cli_args_exit_2(self) -> None:
        for argv in (("--mode",), ("--mode", "invalid"), ("--bad",), ("",)):
            with self.subTest(argv=argv):
                res = self._run(*argv)
                self.assertEqual(res.returncode, 2)


if __name__ == "__main__":
    unittest.main()
