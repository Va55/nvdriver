# SPDX-License-Identifier: MIT
"""Offline CPU-stub tests for allreduce readback context selection and teardown in cuda_multigpu_parity.c."""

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
SOURCE = ROOT / "tools" / "cuda_multigpu_parity.c"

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

typedef struct { unsigned char bytes[16]; } CUuuid_local;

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

static int g_ctx_set_calls = 0;
static int g_alloc_count = 0;
static int g_free_count = 0;
static int g_mod_loads = 0;
static int g_mod_unloads = 0;
static int g_ctx_creates = 0;
static int g_ctx_destroys = 0;
static int g_peer_enables = 0;
static int g_peer_disables = 0;
static int g_last_ctx_failed = 0;
static int g_dtoh_after_failed_ctx = 0;

/* Track phases by counting kernel launches:
 *   1..2: initial vec_transform on GPU 0, 1
 *   3..4: memcpy_allreduce vec_add on GPU 0, 1
 *   5..6: direct_p2p_allreduce p2p_ring_accum on GPU 0, 1
 *   7..8: direct_p2p_store p2p_direct_store on GPU 0, 1
 */
static int g_launch_seq = 0;
static int g_phase_ctx_seen = 0;

CUresult cuInit(unsigned int flags) { (void)flags; return 0; }
CUresult cuDeviceGetCount(int *c) { *c = 2; return 0; }
CUresult cuDeviceGet(CUdevice *d, int ord) { *d = ord; return 0; }
CUresult cuDeviceGetName(char *name, int len, CUdevice dev) {
    snprintf(name, (size_t)len, "StubGPU-%d", dev);
    return 0;
}
CUresult cuDeviceGetUuid(CUuuid_local *u, CUdevice dev) {
    memset(u, 0, sizeof(*u));
    u->bytes[15] = (unsigned char)(dev + 1);
    return 0;
}
CUresult cuDeviceTotalMem_v2(size_t *bytes, CUdevice dev) {
    (void)dev;
    *bytes = 16ULL * 1024 * 1024 * 1024;
    return 0;
}
CUresult cuDeviceGetPCIBusId(char *bdf, int len, CUdevice dev) {
    snprintf(bdf, (size_t)len, "0000:0%d:00.0", dev + 1);
    return 0;
}
CUresult cuDeviceGetAttribute(int *val, int attr, CUdevice dev) {
    (void)dev;
    if (attr == 75) { *val = 7; return 0; }
    if (attr == 76) { *val = 0; return 0; }
    *val = 0;
    return 0;
}
CUresult cuCtxCreate_v2(CUcontext *ctx, unsigned int flags, CUdevice dev) {
    (void)flags;
    g_ctx_creates++;
    *ctx = (CUcontext)(uintptr_t)(0x100 + dev);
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
    (void)ctx;
    g_ctx_set_calls++;
    g_last_ctx_failed = 0;
    /* Once the first context is destroyed, the only switch left is GPU 1 teardown. */
    int teardown_fail = env_int("FAIL_TEARDOWN_CTX");
    if (teardown_fail && g_ctx_destroys == 1) return teardown_fail;
    /* After each phase finishes its 2 launches + 2 syncs (2 ctx switches),
     * the next ctx switch is the readback loop for GPU 0 (3rd ctx switch after launches). */
    int target_phase = env_int("FAIL_READBACK_CTX_PHASE");
    if (target_phase > 0) {
        int expected_launches = target_phase == 1 ? 4 : (target_phase == 2 ? 6 : 8);
        if (g_launch_seq == expected_launches) {
            g_phase_ctx_seen++;
            if (g_phase_ctx_seen == 3) {
                g_last_ctx_failed = 1;
                return 201;
            }
        }
    }
    return 0;
}
CUresult cuCtxSynchronize(void) { return 0; }
CUresult cuDeviceCanAccessPeer(int *can, CUdevice a, CUdevice b) {
    (void)a; (void)b;
    *can = 1;
    return 0;
}
CUresult cuCtxEnablePeerAccess(CUcontext peer, unsigned int flags) {
    (void)peer; (void)flags;
    g_peer_enables++;
    return 0;
}
CUresult cuCtxDisablePeerAccess(CUcontext peer) {
    (void)peer;
    g_peer_disables++;
    int fail = env_int("FAIL_PEER_DISABLE");
    if (fail && g_peer_disables == 1) return fail;
    return 0;
}
CUresult cuModuleLoadData(CUmodule *mod, const void *img) {
    (void)img;
    *mod = (CUmodule)(uintptr_t)(0x200 + (++g_mod_loads));
    return 0;
}
CUresult cuModuleUnload(CUmodule mod) {
    (void)mod;
    g_mod_unloads++;
    int fail = env_int("FAIL_MODULE_UNLOAD");
    if (fail && g_mod_unloads == 1) return fail;
    return 0;
}
CUresult cuModuleGetFunction(CUfunction *fn, CUmodule mod, const char *name) {
    (void)mod;
    if (strcmp(name, "vec_transform") == 0) *fn = (CUfunction)(uintptr_t)1;
    else if (strcmp(name, "vec_add") == 0) *fn = (CUfunction)(uintptr_t)2;
    else if (strcmp(name, "p2p_ring_accum") == 0) *fn = (CUfunction)(uintptr_t)3;
    else if (strcmp(name, "p2p_direct_store") == 0) *fn = (CUfunction)(uintptr_t)4;
    else return 500;
    return 0;
}
CUresult cuMemAlloc_v2(CUdeviceptr *dptr, size_t bytes) {
    void *p = calloc(1, bytes);
    if (!p) return 2;
    g_alloc_count++;
    *dptr = (CUdeviceptr)(uintptr_t)p;
    return 0;
}
CUresult cuMemFree_v2(CUdeviceptr dptr) {
    g_free_count++;
    free((void *)(uintptr_t)dptr);
    int fail_at = env_int("FAIL_ALLREDUCE_FREE");
    if (fail_at && g_launch_seq == 4 && g_free_count == 5) {
        return fail_at;
    }
    return 0;
}
CUresult cuMemcpyHtoD_v2(CUdeviceptr dst, const void *src, size_t bytes) {
    memcpy((void *)(uintptr_t)dst, src, bytes);
    return 0;
}
CUresult cuMemcpyDtoH_v2(void *dst, CUdeviceptr src, size_t bytes) {
    if (g_last_ctx_failed) {
        g_dtoh_after_failed_ctx++;
    }
    memcpy(dst, (const void *)(uintptr_t)src, bytes);
    return 0;
}
CUresult cuMemcpyDtoD_v2(CUdeviceptr dst, CUdeviceptr src, size_t bytes) {
    memcpy((void *)(uintptr_t)dst, (const void *)(uintptr_t)src, bytes);
    return 0;
}
CUresult cuMemcpyPeer(CUdeviceptr dst, CUcontext dst_ctx, CUdeviceptr src, CUcontext src_ctx, size_t bytes) {
    (void)dst_ctx; (void)src_ctx;
    memcpy((void *)(uintptr_t)dst, (const void *)(uintptr_t)src, bytes);
    return 0;
}
CUresult cuLaunchKernel(CUfunction f,
                        unsigned int gx, unsigned int gy, unsigned int gz,
                        unsigned int bx, unsigned int by, unsigned int bz,
                        unsigned int shared, void *stream,
                        void **params, void **extra) {
    (void)gx; (void)gy; (void)gz; (void)bx; (void)by; (void)bz;
    (void)shared; (void)stream; (void)extra;
    g_launch_seq++;
    uintptr_t kind = (uintptr_t)f;
    if (kind == 1) {
        const uint32_t *in = (const uint32_t *)(uintptr_t)(*(CUdeviceptr *)params[0]);
        uint32_t *out = (uint32_t *)(uintptr_t)(*(CUdeviceptr *)params[1]);
        uint32_t xm = *(uint32_t *)params[2];
        uint32_t av = *(uint32_t *)params[3];
        uint32_t n = *(uint32_t *)params[4];
        for (uint32_t i = 0; i < n; i++) out[i] = (in[i] ^ xm) + av;
    } else if (kind == 2) {
        uint32_t *acc = (uint32_t *)(uintptr_t)(*(CUdeviceptr *)params[0]);
        const uint32_t *src = (const uint32_t *)(uintptr_t)(*(CUdeviceptr *)params[1]);
        uint32_t n = *(uint32_t *)params[2];
        for (uint32_t i = 0; i < n; i++) acc[i] += src[i];
    } else if (kind == 3) {
        const uint32_t *peer = (const uint32_t *)(uintptr_t)(*(CUdeviceptr *)params[0]);
        uint32_t *acc = (uint32_t *)(uintptr_t)(*(CUdeviceptr *)params[1]);
        uint32_t *dst = (uint32_t *)(uintptr_t)(*(CUdeviceptr *)params[2]);
        uint32_t n = *(uint32_t *)params[3];
        for (uint32_t i = 0; i < n; i++) {
            uint32_t v = peer[i];
            acc[i] += v;
            dst[i] = v;
        }
    } else if (kind == 4) {
        const uint32_t *src = (const uint32_t *)(uintptr_t)(*(CUdeviceptr *)params[0]);
        uint32_t *dst = (uint32_t *)(uintptr_t)(*(CUdeviceptr *)params[1]);
        uint32_t n = *(uint32_t *)params[2];
        for (uint32_t i = 0; i < n; i++) dst[i] = src[i];
    } else {
        return 500;
    }
    return 0;
}

__attribute__((destructor))
static void dump_counters(void) {
    fprintf(stderr,
            "STUB_COUNTERS allocs=%d/%d mods=%d/%d ctxs=%d/%d peers=%d/%d bad_dtoh=%d\n",
            g_alloc_count, g_free_count,
            g_mod_loads, g_mod_unloads,
            g_ctx_creates, g_ctx_destroys,
            g_peer_enables, g_peer_disables,
            g_dtoh_after_failed_ctx);
}
"""


def _build_probe(tmpdir: Path) -> Path:
    stub = tmpdir / "stub.c"
    probe = tmpdir / "cuda_multigpu_parity"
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


class CudaMultigpuAllreduceTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls._tmpdir = tempfile.TemporaryDirectory(prefix="nvdriver-multigpu-")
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

    def _parse_counters(self, stderr: str) -> dict[str, str]:
        for line in stderr.splitlines():
            if line.startswith("STUB_COUNTERS "):
                return dict(item.split("=", 1) for item in line.split()[1:])
        self.fail(f"missing STUB_COUNTERS in stderr: {stderr!r}")

    def test_baseline_passes_and_cleans_up_everything(self):
        res, report = self._run_probe()
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertTrue(report["passed"])
        self.assertEqual(report["rc_teardown"], 0)
        self.assertTrue(report["p2p"]["memcpy_allreduce"]["ok"])
        self.assertTrue(report["p2p"]["direct_p2p_allreduce"]["ok"])
        self.assertTrue(report["p2p"]["direct_p2p_store"]["ok"])
        counters = self._parse_counters(res.stderr)
        for key in ("allocs", "mods", "ctxs", "peers"):
            a, b = counters[key].split("/")
            self.assertEqual(a, b, f"leaked {key}: {counters}")
        self.assertEqual(counters["bad_dtoh"], "0")

    def test_readback_ctx_failure_blocks_dtoh_and_fails_phase(self):
        for phase, field in (
            ("1", "memcpy_allreduce"),
            ("2", "direct_p2p_allreduce"),
            ("3", "direct_p2p_store"),
        ):
            with self.subTest(field=field):
                res, report = self._run_probe({"FAIL_READBACK_CTX_PHASE": phase})
                self.assertEqual(res.returncode, 1)
                self.assertFalse(report["passed"])
                self.assertFalse(report["p2p"][field]["ok"])
                self.assertEqual(report["p2p"][field]["rc"], 201)
                counters = self._parse_counters(res.stderr)
                self.assertEqual(counters["bad_dtoh"], "0")
                for key in ("allocs", "mods", "ctxs", "peers"):
                    a, b = counters[key].split("/")
                    self.assertEqual(a, b, f"leaked {key}: {counters}")

    def test_teardown_failures_fail_passed_and_finish_cleanup(self):
        for failures, code in (
            ({"FAIL_ALLREDUCE_FREE": "700"}, 700),
            ({"FAIL_PEER_DISABLE": "704"}, 704),
            ({"FAIL_CTX_DESTROY": "700"}, 700),
            ({"FAIL_MODULE_UNLOAD": "205"}, 205),
            ({"FAIL_MODULE_UNLOAD": "205", "FAIL_CTX_DESTROY": "700"}, 205),
        ):
            with self.subTest(failures=failures):
                res, report = self._run_probe(failures)
                self.assertEqual(res.returncode, 1)
                self.assertFalse(report["passed"])
                self.assertEqual(report["rc_teardown"], code)
                counters = self._parse_counters(res.stderr)
                for key in ("allocs", "mods", "ctxs", "peers"):
                    a, b = counters[key].split("/")
                    self.assertEqual(a, b, f"leaked {key}: {counters}")

    def test_teardown_context_failure_still_destroys_both_contexts(self):
        res, report = self._run_probe({"FAIL_TEARDOWN_CTX": "201"})
        self.assertEqual(res.returncode, 1)
        self.assertFalse(report["passed"])
        self.assertEqual(report["rc_teardown"], 201)
        counters = self._parse_counters(res.stderr)
        self.assertEqual(counters["mods"], "2/1")
        self.assertEqual(counters["ctxs"], "2/2")


if __name__ == "__main__":
    unittest.main()
