"""Offline tests for exact PCI BDF device selection in UVM test tools (#2201)."""
from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

_VM_TESTS = str(Path(__file__).resolve().parents[2] / "tests/vm")
if _VM_TESTS not in sys.path:
    sys.path.insert(0, _VM_TESTS)
from cc_helper import cc_cmd  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
PREFETCH_SRC = ROOT / "tools/uvm_prefetch_advise_test.c"
FAULT_SRC = ROOT / "tools/uvm_replayable_fault_test.c"

MOCK_LIBCUDA_C = r"""
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

__attribute__((constructor))
static void mock_cuda_loaded(void) {
    fprintf(stderr, "cuda_loaded\n");
}

int cuInit(unsigned int flags) {
    (void)flags;
    return 0;
}

int cuDeviceGet(int *dev, int ordinal) {
    fprintf(stderr, "ordinal:%d\n", ordinal);
    *dev = ordinal;
    return 0;
}

int cuDeviceGetByPCIBusId(int *dev, const char *bdf) {
    fprintf(stderr, "requested:%s\n", bdf);
    if (strcmp(bdf, "0000:0a:00.0") != 0) {
        return 101; /* CUDA_ERROR_INVALID_DEVICE */
    }
    *dev = 7;
    return 0;
}

int cuCtxCreate_v2(void **ctx, unsigned int flags, int dev) {
    (void)ctx;
    (void)flags;
    fprintf(stderr, "context:%d\n", dev);
    return 999; /* Stop cleanly right after device selection */
}

int cuCtxDestroy_v2(void *ctx) { (void)ctx; return 0; }
int cuCtxSynchronize(void) { return 0; }
int cuStreamCreate(void **s, unsigned int flags) { (void)s; (void)flags; return 0; }
int cuStreamDestroy_v2(void *s) { (void)s; return 0; }
int cuStreamSynchronize(void *s) { (void)s; return 0; }
int cuMemAllocManaged(uint64_t *p, size_t n, unsigned int f) { (void)p; (void)n; (void)f; return 0; }
int cuMemFree_v2(uint64_t p) { (void)p; return 0; }
int cuMemAdvise(uint64_t p, size_t n, int a, int d) { (void)p; (void)n; (void)a; (void)d; return 0; }
int cuMemPrefetchAsync(uint64_t p, size_t n, int d, void *s) { (void)p; (void)n; (void)d; (void)s; return 0; }
int cuMemRangeGetAttribute(void *d, size_t ds, int a, uint64_t p, size_t c) {
    (void)d; (void)ds; (void)a; (void)p; (void)c; return 0;
}
int cuMemRangeGetAttributes(void **d, size_t *ds, int *a, size_t na, uint64_t p, size_t c) {
    (void)d; (void)ds; (void)a; (void)na; (void)p; (void)c; return 0;
}
int cuModuleLoadData(void **m, const void *img) { (void)m; (void)img; return 0; }
int cuModuleUnload(void *m) { (void)m; return 0; }
int cuModuleGetFunction(void **fn, void *m, const char *n) { (void)fn; (void)m; (void)n; return 0; }
int cuLaunchKernel(
    void *f, unsigned int gx, unsigned int gy, unsigned int gz,
    unsigned int bx, unsigned int by, unsigned int bz, unsigned int smem,
    void *s, void **kp, void **ex
) {
    (void)f; (void)gx; (void)gy; (void)gz; (void)bx; (void)by; (void)bz;
    (void)smem; (void)s; (void)kp; (void)ex;
    return 0;
}
"""


COMPILE_TIMEOUT = 60


class UvmExactDeviceTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.tmp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.tmp.cleanup)
        cls.root = Path(cls.tmp.name)
        cc = cc_cmd()
        cls.bins = {}
        for name, src in (("prefetch", PREFETCH_SRC), ("fault", FAULT_SRC)):
            out = cls.root / name
            subprocess.run(
                [*cc, "-O2", "-Wall", "-Wextra", "-Werror", str(src), "-ldl", "-o", str(out)],
                check=True,
                timeout=COMPILE_TIMEOUT,
            )
            cls.bins[name] = out
        stub_src = cls.root / "mock_libcuda.c"
        stub_src.write_text(MOCK_LIBCUDA_C)
        cls.libdir = cls.root / "lib"
        cls.libdir.mkdir()
        subprocess.run(
            [
                *cc, "-shared", "-fPIC", "-Wall", "-Wextra", "-Werror",
                str(stub_src), "-o", str(cls.libdir / "libcuda.so.1"),
            ],
            check=True,
            timeout=COMPILE_TIMEOUT,
        )

    def _run_tool(self, name: str, *args: str) -> subprocess.CompletedProcess[str]:
        env = {**os.environ, "LD_LIBRARY_PATH": str(self.libdir)}
        env.pop("LD_PRELOAD", None)
        return subprocess.run(
            [str(self.bins[name]), *args],
            env=env,
            capture_output=True,
            text=True,
            check=False,
            timeout=5,
        )

    def test_missing_bdf_fails_without_gpu0_fallback(self) -> None:
        for name in ("prefetch", "fault"):
            with self.subTest(tool=name):
                res = self._run_tool(name, "ffff:ff:1f.7")
                self.assertEqual(res.returncode, 1)
                report = json.loads(res.stdout)
                self.assertEqual(
                    report,
                    {
                        "passed": False,
                        "failed_call": "cuDeviceGetByPCIBusId(&dev, bdf)",
                        "status": 101,
                    },
                )
                self.assertIn("requested:ffff:ff:1f.7", res.stderr)
                self.assertNotIn("ordinal:", res.stderr)
                self.assertNotIn("context:", res.stderr)

    def test_valid_bdf_selects_requested_device(self) -> None:
        for name in ("prefetch", "fault"):
            with self.subTest(tool=name):
                res = self._run_tool(name, "0000:0a:00.0")
                self.assertEqual(res.returncode, 1)
                report = json.loads(res.stdout)
                self.assertEqual(report["failed_call"], "cuCtxCreate(&ctx, 0, dev)")
                self.assertIn("requested:0000:0a:00.0", res.stderr)
                self.assertIn("context:7", res.stderr)
                self.assertNotIn("ordinal:", res.stderr)

    def test_empty_bdf_argument_is_rejected(self) -> None:
        for name, args, expected_err in (
            ("prefetch", ("",), "empty PCI BDF argument"),
            ("prefetch", ("", "0000:0a:00.0"), "empty PCI BDF argument"),
            ("fault", ("",), "usage:"),
        ):
            with self.subTest(tool=name, args=args):
                res = self._run_tool(name, *args)
                self.assertEqual(res.returncode, 2)
                self.assertIn(expected_err, res.stderr)
                self.assertNotIn("cuda_loaded", res.stderr)
                self.assertNotIn("requested:", res.stderr)
                self.assertNotIn("ordinal:", res.stderr)
                self.assertNotIn("context:", res.stderr)

    def test_omitted_bdf_uses_device_zero(self) -> None:
        for name in ("prefetch", "fault"):
            with self.subTest(tool=name):
                res = self._run_tool(name)
                self.assertEqual(res.returncode, 1)
                report = json.loads(res.stdout)
                self.assertEqual(report["failed_call"], "cuCtxCreate(&ctx, 0, dev)")
                self.assertIn("ordinal:0", res.stderr)
                self.assertIn("context:0", res.stderr)
                self.assertNotIn("requested:", res.stderr)


if __name__ == "__main__":
    unittest.main()
