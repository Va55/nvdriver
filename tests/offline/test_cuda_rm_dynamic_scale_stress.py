#!/usr/bin/env python3
"""Offline unit tests for tools/cuda_rm_dynamic_scale_stress.c."""

from __future__ import annotations

import json
import os
import pathlib
import shutil
import subprocess
import tempfile
import unittest

REPO = pathlib.Path(__file__).resolve().parents[2]
TOOL_SRC = REPO / "tools" / "cuda_rm_dynamic_scale_stress.c"

STUB_C = r"""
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
typedef void *CUstream;
typedef void *CUevent;
typedef uint64_t CUdeviceptr;

static int g_ctx_created = 0;
static int g_ctx_destroyed = 0;
static int g_live_ctxs = 0;
static int g_max_live_ctxs = 0;
static uint8_t g_ctx_alive[256];
static int g_invalid_ctx_destroys = 0;

static int g_mod_loaded = 0;
static int g_mod_unloaded = 0;

static int g_buf_allocs = 0;
static int g_buf_frees = 0;
static int g_live_bufs = 0;
static int g_max_live_bufs = 0;

static int g_stream_created = 0;
static int g_stream_destroyed = 0;
static int g_live_streams = 0;
static int g_max_live_streams = 0;

static int g_event_created = 0;
static int g_event_destroyed = 0;
static int g_live_events = 0;
static int g_max_live_events = 0;

static int g_set_current_calls = 0;
static int g_dlopen_calls = 0;
static int g_dlclose_calls = 0;
static int g_injected_once = 0;

static int want_fail(const char *name) {
    const char *env = getenv("FAIL_STEP");
    return env && strcmp(env, name) == 0;
}

static void report_counts(void) {
    const char *path = getenv("COUNTS_FILE");
    if (!path) return;
    FILE *f = fopen(path, "w");
    if (!f) return;
    fprintf(
        f,
        "{\"ctx_created\":%d,\"ctx_destroyed\":%d,\"live_ctxs\":%d,\"max_live_ctxs\":%d,"
        "\"invalid_ctx_destroys\":%d,"
        "\"mod_loaded\":%d,\"mod_unloaded\":%d,"
        "\"buf_allocs\":%d,\"buf_frees\":%d,\"max_live_bufs\":%d,"
        "\"stream_created\":%d,\"stream_destroyed\":%d,\"max_live_streams\":%d,"
        "\"event_created\":%d,\"event_destroyed\":%d,\"max_live_events\":%d,"
        "\"dlopen_calls\":%d,\"dlclose_calls\":%d}\n",
        g_ctx_created, g_ctx_destroyed, g_live_ctxs, g_max_live_ctxs,
        g_invalid_ctx_destroys,
        g_mod_loaded, g_mod_unloaded,
        g_buf_allocs, g_buf_frees, g_max_live_bufs,
        g_stream_created, g_stream_destroyed, g_max_live_streams,
        g_event_created, g_event_destroyed, g_max_live_events,
        g_dlopen_calls, g_dlclose_calls
    );
    fclose(f);
}

void *__real_dlopen(const char *filename, int flags);
int __real_dlclose(void *handle);

static int g_atexit_registered = 0;

void *__wrap_dlopen(const char *filename, int flags) {
    if (filename && strstr(filename, "libcuda")) {
        g_dlopen_calls++;
        if (!g_atexit_registered) {
            g_atexit_registered = 1;
            atexit(report_counts);
        }
        return __real_dlopen(NULL, RTLD_NOW);
    }
    return __real_dlopen(filename, flags);
}

int __wrap_dlclose(void *handle) {
    g_dlclose_calls++;
    return __real_dlclose(handle);
}

CUresult cuInit(unsigned int flags) {
    (void)flags;
    return 0;
}

CUresult cuDeviceGetCount(int *count) {
    *count = 1;
    return 0;
}

CUresult cuDeviceGet(CUdevice *dev, int ordinal) {
    *dev = ordinal;
    return 0;
}

CUresult cuDeviceGetAttribute(int *pi, int attrib, CUdevice dev) {
    (void)dev;
    if (attrib == 75) {
        *pi = 7;
        return 0;
    }
    if (attrib == 76) {
        *pi = 0;
        return 0;
    }
    *pi = 0;
    return 0;
}

CUresult cuCtxCreate_v2(CUcontext *pctx, unsigned int flags, CUdevice dev) {
    (void)flags;
    (void)dev;
    int idx = g_ctx_created;
    if (idx < 0 || idx >= 256) return 2;
    g_ctx_created++;
    g_ctx_alive[idx] = 1;
    g_live_ctxs++;
    if (g_live_ctxs > g_max_live_ctxs) g_max_live_ctxs = g_live_ctxs;
    *pctx = (CUcontext)(uintptr_t)(0x1001 + idx);
    return 0;
}

CUresult cuCtxDestroy_v2(CUcontext ctx) {
    uintptr_t raw = (uintptr_t)ctx;
    if (raw < 0x1001 || raw >= 0x1001 + 256) {
        g_invalid_ctx_destroys++;
        return 201;
    }
    size_t idx = (size_t)(raw - 0x1001);
    if (!g_ctx_alive[idx]) {
        g_invalid_ctx_destroys++;
        return 201;
    }
    g_ctx_alive[idx] = 0;
    g_ctx_destroyed++;
    g_live_ctxs--;
    if (want_fail("phase1_ctx_destroy") && g_ctx_destroyed == 1 && !g_injected_once) {
        g_injected_once = 1;
        return 701;
    }
    if (want_fail("phase2_ctx_destroy") && g_ctx_destroyed == 2 && !g_injected_once) {
        g_injected_once = 1;
        return 709;
    }
    return 0;
}

CUresult cuCtxSetCurrent(CUcontext ctx) {
    (void)ctx;
    g_set_current_calls++;
    /* Wave 0 has 6 launch + 6 verify = 12 calls before the first cleanup call (#13). */
    if (want_fail("phase2_cleanup_ctx") && g_set_current_calls == 13 && !g_injected_once) {
        g_injected_once = 1;
        return 704;
    }
    return 0;
}

CUresult cuCtxSynchronize(void) {
    return 0;
}

CUresult cuModuleLoadData(CUmodule *mod, const void *image) {
    (void)image;
    g_mod_loaded++;
    *mod = (CUmodule)(uintptr_t)(0x2000 + g_mod_loaded);
    return 0;
}

CUresult cuModuleUnload(CUmodule mod) {
    (void)mod;
    g_mod_unloaded++;
    if (want_fail("phase1_mod_unload") && g_mod_unloaded == 1 && !g_injected_once) {
        g_injected_once = 1;
        return 702;
    }
    if (want_fail("phase2_mod_unload") && g_mod_unloaded == 2 && !g_injected_once) {
        g_injected_once = 1;
        return 708;
    }
    return 0;
}

CUresult cuModuleGetFunction(CUfunction *hfunc, CUmodule hmod, const char *name) {
    (void)hmod;
    (void)name;
    *hfunc = (CUfunction)(uintptr_t)0x3001;
    return 0;
}

CUresult cuMemAlloc_v2(CUdeviceptr *dptr, size_t bytesize) {
    /* Phase 1 allocates 3,200 x 2 MiB but only touches the first 1 KiB. */
    size_t backing = bytesize > 4096u ? 4096u : bytesize;
    void *p = calloc(1, backing ? backing : 1);
    if (!p) return 2;
    g_buf_allocs++;
    g_live_bufs++;
    if (g_live_bufs > g_max_live_bufs) g_max_live_bufs = g_live_bufs;
    *dptr = (CUdeviceptr)(uintptr_t)p;
    return 0;
}

CUresult cuMemFree_v2(CUdeviceptr dptr) {
    free((void *)(uintptr_t)dptr);
    g_buf_frees++;
    g_live_bufs--;
    if (want_fail("phase1_free") && g_buf_frees == 1 && !g_injected_once) {
        g_injected_once = 1;
        return 700;
    }
    if (want_fail("phase2_free") && g_buf_frees == 3201 && !g_injected_once) {
        g_injected_once = 1;
        return 705;
    }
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

CUresult cuStreamCreate(CUstream *phStream, unsigned int flags) {
    (void)flags;
    g_stream_created++;
    g_live_streams++;
    if (g_live_streams > g_max_live_streams) g_max_live_streams = g_live_streams;
    *phStream = (CUstream)(uintptr_t)(0x40000 + g_stream_created);
    return 0;
}

CUresult cuStreamDestroy_v2(CUstream hStream) {
    (void)hStream;
    g_stream_destroyed++;
    g_live_streams--;
    if (want_fail("phase2_stream_destroy") && g_stream_destroyed == 1 && !g_injected_once) {
        g_injected_once = 1;
        return 707;
    }
    return 0;
}

CUresult cuStreamSynchronize(CUstream hStream) {
    (void)hStream;
    return 0;
}

CUresult cuEventCreate(CUevent *phEvent, unsigned int flags) {
    (void)flags;
    g_event_created++;
    g_live_events++;
    if (g_live_events > g_max_live_events) g_max_live_events = g_live_events;
    *phEvent = (CUevent)(uintptr_t)(0x80000 + g_event_created);
    return 0;
}

CUresult cuEventDestroy_v2(CUevent hEvent) {
    (void)hEvent;
    g_event_destroyed++;
    g_live_events--;
    if (want_fail("phase2_ev_destroy") && g_event_destroyed == 1 && !g_injected_once) {
        g_injected_once = 1;
        return 706;
    }
    return 0;
}

CUresult cuEventRecord(CUevent hEvent, CUstream hStream) {
    (void)hEvent;
    (void)hStream;
    return 0;
}

CUresult cuEventSynchronize(CUevent hEvent) {
    (void)hEvent;
    return 0;
}

CUresult cuLaunchKernel(
    CUfunction f,
    unsigned int gx, unsigned int gy, unsigned int gz,
    unsigned int bx, unsigned int by, unsigned int bz,
    unsigned int shared, CUstream stream, void **params, void **extra
) {
    (void)f; (void)gy; (void)gz; (void)by; (void)bz;
    (void)shared; (void)stream; (void)extra;
    uint64_t ptr = *(const uint64_t *)params[0];
    uint32_t xor_mask = *(const uint32_t *)params[1];
    uint32_t add_val = *(const uint32_t *)params[2];
    uint32_t count = *(const uint32_t *)params[3];
    uint32_t *buf = (uint32_t *)(uintptr_t)ptr;
    uint32_t threads = gx * bx;
    uint32_t limit = threads < count ? threads : count;
    for (uint32_t i = 0; i < limit; i++) {
        buf[i] = (buf[i] ^ xor_mask) + add_val;
    }
    return 0;
}
"""


@unittest.skipUnless(shutil.which("cc"), "needs a C compiler")
class CudaRmDynamicScaleStressTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls._tmpdir = tempfile.TemporaryDirectory(prefix="cuda_rm_scale_test_")
        tmp = pathlib.Path(cls._tmpdir.name)
        stub_c = tmp / "stub.c"
        stub_c.write_text(STUB_C, encoding="utf-8")
        cls.binary = tmp / "cuda_rm_dynamic_scale_stress"
        cmd = [
            "cc",
            "-O2",
            "-Wall",
            "-Wextra",
            "-Wshadow",
            "-Werror",
            "-rdynamic",
            "-Wl,--wrap=dlopen",
            "-Wl,--wrap=dlclose",
            str(TOOL_SRC),
            str(stub_c),
            "-ldl",
            "-o",
            str(cls.binary),
        ]
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=30, check=False)
        if proc.returncode != 0:
            raise AssertionError(
                f"compile failed ({proc.returncode}):\nSTDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}"
            )

    @classmethod
    def tearDownClass(cls) -> None:
        cls._tmpdir.cleanup()

    def _run_probe(self, fail_step: str | None = None) -> tuple[subprocess.CompletedProcess[str], dict, dict]:
        counts_path = pathlib.Path(self._tmpdir.name) / f"counts_{fail_step or 'ok'}.json"
        if counts_path.exists():
            counts_path.unlink()
        env = os.environ.copy()
        env["COUNTS_FILE"] = str(counts_path)
        if fail_step is not None:
            env["FAIL_STEP"] = fail_step
        else:
            env.pop("FAIL_STEP", None)
        proc = subprocess.run(
            [str(self.binary)],
            capture_output=True,
            text=True,
            env=env,
            timeout=30,
            check=False,
        )
        payload = json.loads(proc.stdout.strip())
        counts = json.loads(counts_path.read_text(encoding="utf-8"))
        return proc, payload, counts

    def test_baseline_passes_both_phases_with_zero_leaks(self) -> None:
        proc, payload, counts = self._run_probe()
        self.assertEqual(proc.returncode, 0, msg=proc.stderr)
        self.assertTrue(payload["passed"])
        self.assertEqual(payload["rc_teardown"], 0)
        self.assertNotIn("failed_step", payload)
        self.assertEqual(payload["device_bufs_total"], 3200)
        self.assertEqual(payload["waves"], 12)
        self.assertEqual(payload["simultaneous_contexts"], 6)
        self.assertEqual(payload["total_contexts"], 72)
        self.assertEqual(payload["simultaneous_streams"], 288)
        self.assertEqual(payload["total_streams"], 3456)
        self.assertEqual(payload["simultaneous_events"], 1152)
        self.assertEqual(payload["total_events"], 13824)
        self.assertRegex(payload["digest"], r"^0x[0-9a-f]{16}$")

        self.assertEqual(counts["buf_allocs"], 3272)
        self.assertEqual(counts["buf_frees"], 3272)
        self.assertEqual(counts["max_live_bufs"], 3200)
        self.assertEqual(counts["ctx_created"], 73)
        self.assertEqual(counts["ctx_destroyed"], 73)
        self.assertEqual(counts["live_ctxs"], 0)
        self.assertEqual(counts["invalid_ctx_destroys"], 0)
        self.assertEqual(counts["max_live_ctxs"], 6)
        self.assertEqual(counts["mod_loaded"], 73)
        self.assertEqual(counts["mod_unloaded"], 73)
        self.assertEqual(counts["stream_created"], 3456)
        self.assertEqual(counts["stream_destroyed"], 3456)
        self.assertEqual(counts["max_live_streams"], 288)
        self.assertEqual(counts["event_created"], 13824)
        self.assertEqual(counts["event_destroyed"], 13824)
        self.assertEqual(counts["max_live_events"], 1152)
        self.assertGreaterEqual(counts["dlopen_calls"], 1)
        self.assertEqual(counts["dlclose_calls"], counts["dlopen_calls"])

    def test_teardown_failures_gate_passed_and_finish_cleanup(self) -> None:
        cases = [
            ("phase1_free", 700, 3272, 73, 3456, 13824),
            ("phase1_mod_unload", 702, 3272, 73, 3456, 13824),
            ("phase1_ctx_destroy", 701, 3272, 73, 3456, 13824),
            ("phase2_cleanup_ctx", 704, 3271, 72, 3408, 13632),
            ("phase2_free", 705, 3272, 73, 3456, 13824),
            ("phase2_ev_destroy", 706, 3272, 73, 3456, 13824),
            ("phase2_stream_destroy", 707, 3272, 73, 3456, 13824),
            ("phase2_mod_unload", 708, 3272, 73, 3456, 13824),
            ("phase2_ctx_destroy", 709, 3272, 73, 3456, 13824),
        ]
        for step, expected_rc, exp_frees, exp_mods, exp_streams, exp_events in cases:
            with self.subTest(step=step):
                proc, payload, counts = self._run_probe(fail_step=step)
                self.assertEqual(proc.returncode, 1)
                self.assertFalse(payload["passed"])
                self.assertEqual(payload["rc_teardown"], expected_rc)
                self.assertEqual(payload["failed_step"], step)
                self.assertEqual(counts["ctx_destroyed"], 73)
                self.assertEqual(counts["live_ctxs"], 0)
                self.assertEqual(counts["invalid_ctx_destroys"], 0)
                self.assertEqual(counts["buf_frees"], exp_frees)
                self.assertEqual(counts["mod_unloaded"], exp_mods)
                self.assertEqual(counts["stream_destroyed"], exp_streams)
                self.assertEqual(counts["event_destroyed"], exp_events)
                self.assertGreaterEqual(counts["dlopen_calls"], 1)
                self.assertEqual(counts["dlclose_calls"], counts["dlopen_calls"])


if __name__ == "__main__":
    unittest.main()
