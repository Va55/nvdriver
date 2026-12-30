#!/usr/bin/env python3
"""Offline CPU-stub regression tests for tools/cuda_dynamic_scale_stress.c."""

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
SOURCE = ROOT / "tools" / "cuda_dynamic_scale_stress.c"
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
typedef void *CUstream;
typedef void *CUevent;
typedef uint64_t CUdeviceptr;

extern void *__real_dlopen(const char *path, int flags);
void *__wrap_dlopen(const char *path, int flags) {
    if (path && strstr(path, "libcuda")) {
        return __real_dlopen(NULL, RTLD_NOW);
    }
    return __real_dlopen(path, flags);
}

static int env_int(const char *name) {
    const char *v = getenv(name);
    return (v && *v) ? atoi(v) : 0;
}

#define MAX_TRACK 1024
typedef struct {
    void *alive[MAX_TRACK];
    void *owner[MAX_TRACK];
    int live;
    int invalid_d;
    int overflow;
} HandleTrack;

static HandleTrack g_ctx_track, g_mod_track, g_mem_track, g_stream_track, g_ev_track;
static CUcontext g_cur_ctx = NULL;
static int g_wrong_ctx = 0;

static void track_add(HandleTrack *t, void *h, void *owner) {
    if (t->live < MAX_TRACK) {
        t->alive[t->live] = h;
        t->owner[t->live] = owner;
        t->live++;
    } else {
        t->overflow++;
    }
}
static int track_remove(HandleTrack *t, void *h, int check_owner) {
    for (int i = 0; i < t->live; i++) {
        if (t->alive[i] == h) {
            int wrong = (check_owner && t->owner[i] != g_cur_ctx);
            if (wrong) g_wrong_ctx++;
            t->live--;
            t->alive[i] = t->alive[t->live];
            t->owner[i] = t->owner[t->live];
            return wrong ? -1 : 0;
        }
    }
    t->invalid_d++;
    return -2;
}

static int g_ctx_c = 0, g_ctx_d = 0;
static int g_mod_c = 0, g_mod_d = 0;
static int g_mem_c = 0, g_mem_d = 0;
static int g_stream_c = 0, g_stream_d = 0;
static int g_ev_c = 0, g_ev_d = 0;
static int g_ctx_bind_calls = 0;
static int g_last_ctx_failed = 0;
static int g_bad_op_after_ctx_fail = 0;

CUresult cuInit(unsigned int flags) { (void)flags; return 0; }
CUresult cuDeviceGetCount(int *c) { *c = 4; return 0; }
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
    g_last_ctx_failed = 0;
    CUcontext h = (CUcontext)(uintptr_t)(0x1000 + (++g_ctx_c));
    track_add(&g_ctx_track, h, NULL);
    g_cur_ctx = h;
    *ctx = h;
    return 0;
}
CUresult cuCtxDestroy_v2(CUcontext ctx) {
    track_remove(&g_ctx_track, ctx, 0);
    if (g_cur_ctx == ctx) g_cur_ctx = NULL;
    g_ctx_d++;
    int at = env_int("FAIL_CTX_DESTROY_AT");
    if (at && g_ctx_d == at) return 700;
    return 0;
}
CUresult cuCtxSetCurrent(CUcontext ctx) {
    g_ctx_bind_calls++;
    int at = env_int("FAIL_CTX_BIND_AT");
    int from = env_int("FAIL_CTX_BIND_FROM");
    if ((at && g_ctx_bind_calls == at) || (from && g_ctx_bind_calls >= from)) {
        g_last_ctx_failed = 1;
        return 701;
    }
    g_last_ctx_failed = 0;
    g_cur_ctx = ctx;
    return 0;
}
CUresult cuCtxSynchronize(void) { return 0; }

CUresult cuModuleLoadData(CUmodule *mod, const void *img) {
    (void)img;
    if (!g_cur_ctx) { g_wrong_ctx++; return 201; }
    *mod = (CUmodule)(uintptr_t)(0x2000 + (++g_mod_c));
    track_add(&g_mod_track, *mod, g_cur_ctx);
    return 0;
}
static CUresult destroy_bound_handle(HandleTrack *track, void *handle, int *count, const char *failure) {
    int tr = track_remove(track, handle, 1);
    if (g_last_ctx_failed) g_bad_op_after_ctx_fail++;
    (*count)++;
    if (tr == -1) return 201;
    int at = env_int(failure);
    if (at && *count == at) return 700;
    return 0;
}
CUresult cuModuleUnload(CUmodule mod) {
    return destroy_bound_handle(&g_mod_track, mod, &g_mod_d, "FAIL_MOD_UNLOAD_AT");
}
CUresult cuModuleGetFunction(CUfunction *fn, CUmodule mod, const char *name) {
    (void)mod;
    if (strcmp(name, "scale_xform") != 0) return 500;
    *fn = (CUfunction)(uintptr_t)0x3000;
    return 0;
}
CUresult cuMemAlloc_v2(CUdeviceptr *dptr, size_t bytes) {
    if (!g_cur_ctx) { g_wrong_ctx++; return 201; }
    void *p = calloc(1, bytes ? bytes : 1);
    if (!p) return 2;
    g_mem_c++;
    track_add(&g_mem_track, p, g_cur_ctx);
    *dptr = (CUdeviceptr)(uintptr_t)p;
    return 0;
}
CUresult cuMemAllocManaged(CUdeviceptr *dptr, size_t bytes, unsigned int flags) {
    (void)flags;
    return cuMemAlloc_v2(dptr, bytes);
}
CUresult cuMemFree_v2(CUdeviceptr dptr) {
    void *p = (void *)(uintptr_t)dptr;
    int tr = track_remove(&g_mem_track, p, 1);
    if (g_last_ctx_failed) g_bad_op_after_ctx_fail++;
    g_mem_d++;
    free(p);
    if (tr == -1) return 201;
    int at = env_int("FAIL_MEM_FREE_AT");
    if (at && g_mem_d == at) return 700;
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
CUresult cuStreamCreate(CUstream *s, unsigned int flags) {
    (void)flags;
    if (!g_cur_ctx) { g_wrong_ctx++; return 201; }
    *s = (CUstream)(uintptr_t)(0x4000 + (++g_stream_c));
    track_add(&g_stream_track, *s, g_cur_ctx);
    return 0;
}
CUresult cuStreamDestroy_v2(CUstream s) {
    return destroy_bound_handle(&g_stream_track, s, &g_stream_d, "FAIL_STREAM_DESTROY_AT");
}
CUresult cuStreamSynchronize(CUstream s) { (void)s; return 0; }
CUresult cuEventCreate(CUevent *e, unsigned int flags) {
    (void)flags;
    if (!g_cur_ctx) { g_wrong_ctx++; return 201; }
    *e = (CUevent)(uintptr_t)(0x5000 + (++g_ev_c));
    track_add(&g_ev_track, *e, g_cur_ctx);
    return 0;
}
CUresult cuEventDestroy_v2(CUevent e) {
    return destroy_bound_handle(&g_ev_track, e, &g_ev_d, "FAIL_EV_DESTROY_AT");
}
CUresult cuEventRecord(CUevent e, CUstream s) { (void)e; (void)s; return 0; }
CUresult cuEventSynchronize(CUevent e) { (void)e; return 0; }

CUresult cuLaunchKernel(CUfunction f, unsigned int gx, unsigned int gy, unsigned int gz,
                        unsigned int bx, unsigned int by, unsigned int bz,
                        unsigned int shared, CUstream s, void **params, void **extra) {
    (void)f; (void)gx; (void)gy; (void)gz; (void)bx; (void)by; (void)bz;
    (void)shared; (void)s; (void)extra;
    uint32_t *buf = (uint32_t *)(uintptr_t)(*(uint64_t *)params[0]);
    uint32_t xor_mask = *(uint32_t *)params[1];
    uint32_t add_val = *(uint32_t *)params[2];
    uint32_t count = *(uint32_t *)params[3];
    for (uint32_t i = 0; i < count; i++) {
        buf[i] = (buf[i] ^ xor_mask) + add_val;
    }
    return 0;
}

__attribute__((destructor))
static void dump_counters(void) {
    int track_overflow = g_ctx_track.overflow + g_mod_track.overflow +
                         g_mem_track.overflow + g_stream_track.overflow +
                         g_ev_track.overflow;
    fprintf(stderr, "STUB_COUNTERS ctx=%d/%d mod=%d/%d mem=%d/%d stream=%d/%d ev=%d/%d "
            "bad_after_ctx=%d/0 wrong_ctx=%d/0 track_overflow=%d/0 "
            "live_ctx=%d/0 invalid_ctx_d=%d/0 live_mod=%d/0 invalid_mod_d=%d/0 "
            "live_mem=%d/0 invalid_mem_d=%d/0 live_stream=%d/0 invalid_stream_d=%d/0 "
            "live_ev=%d/0 invalid_ev_d=%d/0\n",
            g_ctx_c, g_ctx_d, g_mod_c, g_mod_d, g_mem_c, g_mem_d,
            g_stream_c, g_stream_d, g_ev_c, g_ev_d,
            g_bad_op_after_ctx_fail, g_wrong_ctx, track_overflow,
            g_ctx_track.live, g_ctx_track.invalid_d,
            g_mod_track.live, g_mod_track.invalid_d,
            g_mem_track.live, g_mem_track.invalid_d,
            g_stream_track.live, g_stream_track.invalid_d,
            g_ev_track.live, g_ev_track.invalid_d);
}
"""


def _build_probe(tmpdir: Path) -> Path:
    stub = tmpdir / "stub.c"
    exe = tmpdir / "cuda_dynamic_scale_stress"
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


@unittest.skipUnless(bool(CC_CMD) and shutil.which(CC_CMD[0]) is not None, "needs a C compiler")
class CudaDynamicScaleStressTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls._tmpdir = tempfile.TemporaryDirectory(prefix="nvdriver-dyn-scale-")
        cls.addClassCleanup(cls._tmpdir.cleanup)
        cls.exe = _build_probe(Path(cls._tmpdir.name))

    def _run(self, extra_env=None):
        env = dict(os.environ)
        if extra_env:
            env.update(extra_env)
        res = subprocess.run(
            [str(self.exe)],
            capture_output=True,
            text=True,
            env=env,
            check=False,
            timeout=30,
        )
        return res, json.loads(res.stdout)

    def _counters(self, stderr: str) -> dict[str, str]:
        for line in stderr.splitlines():
            if line.startswith("STUB_COUNTERS "):
                return dict(item.split("=", 1) for item in line.split()[1:])
        self.fail(f"missing STUB_COUNTERS in stderr: {stderr!r}")

    def _assert_all_balanced(self, stderr: str) -> dict[str, str]:
        f = self._counters(stderr)
        for k, v in f.items():
            c, d = v.split("/")
            self.assertEqual(c, d, f"leaked {k}: {f}")
        return f

    def test_baseline_passes_all_4_phases_with_zero_leaks(self) -> None:
        res, report = self._run()
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertTrue(report["passed"])
        self.assertEqual(report["rc_teardown"], 0)
        self.assertEqual(report["gpu_count"], 4)
        self.assertEqual(report["small_bufs_total"], 640)
        self.assertEqual(report["managed_ranges_total"], 48)
        self.assertEqual(report["total_contexts"], 48)
        self.assertEqual(report["total_streams"], 96)
        self.assertEqual(report["total_events"], 384)
        f = self._assert_all_balanced(res.stderr)
        self.assertEqual(f["ctx"], "52/52")
        self.assertEqual(f["mem"], "736/736")
        self.assertEqual(f["stream"], "96/96")
        self.assertEqual(f["ev"], "384/384")

    def test_teardown_failures_gate_passed_and_finish_cleanup(self) -> None:
        cases = (
            ({"FAIL_MEM_FREE_AT": "1"}, "phase1_free"),
            ({"FAIL_MEM_FREE_AT": "641"}, "phase2_free"),
            ({"FAIL_MOD_UNLOAD_AT": "1"}, "base_module_unload"),
            ({"FAIL_CTX_DESTROY_AT": "1"}, "base_ctx_destroy"),
            ({"FAIL_EV_DESTROY_AT": "1"}, "phase3_ev_destroy"),
            ({"FAIL_STREAM_DESTROY_AT": "1"}, "phase3_stream_destroy"),
            ({"FAIL_MOD_UNLOAD_AT": "5"}, "phase3_mod_unload"),
            ({"FAIL_CTX_DESTROY_AT": "5"}, "phase3_ctx_destroy"),
        )
        for extra_env, want_step in cases:
            with self.subTest(want_step=want_step):
                res, report = self._run(extra_env)
                self.assertEqual(res.returncode, 1)
                self.assertFalse(report["passed"])
                self.assertEqual(report["rc_teardown"], 700)
                self.assertEqual(report["cu_result"], 700)
                self.assertEqual(report["failed_step"], want_step)
                self.assertEqual(report["managed_ranges_total"], 0 if want_step == "phase1_free" else 48)
                contexts = 24 if want_step.startswith("phase3_") else 0
                self.assertEqual(report["total_contexts"], contexts)
                self.assertEqual(report["total_streams"], contexts * 2)
                self.assertEqual(report["total_events"], contexts * 8)
                self._assert_all_balanced(res.stderr)

    def test_failed_ctx_bind_skips_ctx_ops_destroys_contexts_and_skips_later_phases(self) -> None:
        cases = (
            ({"FAIL_CTX_BIND_FROM": "1925"}, "phase1_free_ctx", "4/4", "640/0", "4/0"),
            ({"FAIL_CTX_BIND_AT": "2665"}, "phase2_free_ctx", "4/4", "688/687", "4/4"),
            ({"FAIL_CTX_BIND_AT": "2713"}, "base_cleanup_ctx", "4/4", "688/688", "4/3"),
            ({"FAIL_CTX_BIND_AT": "2765"}, "phase3_cleanup_ctx", "28/28", "712/711", "28/27"),
        )
        for extra_env, want_step, want_ctx, want_mem, want_mod in cases:
            with self.subTest(want_step=want_step):
                res, report = self._run(extra_env)
                self.assertEqual(res.returncode, 1)
                self.assertFalse(report["passed"])
                self.assertEqual(report["rc_teardown"], 701)
                self.assertEqual(report["cu_result"], 701)
                self.assertEqual(report["failed_step"], want_step)
                f = self._counters(res.stderr)
                self.assertEqual(f["ctx"], want_ctx, f)
                self.assertEqual(f["mem"], want_mem, f)
                self.assertEqual(f["mod"], want_mod, f)
                if want_step == "phase3_cleanup_ctx":
                    self.assertEqual(f["stream"], "48/46", f)
                    self.assertEqual(f["ev"], "192/184", f)
                self.assertEqual(f["bad_after_ctx"], "0/0", f)
                for key in (
                    "wrong_ctx",
                    "track_overflow",
                    "live_ctx",
                    "invalid_ctx_d",
                    "invalid_mod_d",
                    "invalid_mem_d",
                    "invalid_stream_d",
                    "invalid_ev_d",
                ):
                    self.assertEqual(f[key], "0/0", f)


if __name__ == "__main__":
    unittest.main()
