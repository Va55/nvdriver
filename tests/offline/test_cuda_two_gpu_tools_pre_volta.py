"""Offline tests for the GPU architecture that the CUDA programs for two or more GPUs load or compile.

Each program is built together with a small stand-in for the CUDA libraries that has two GPUs. The
stand-in reports a compute capability for each and prints the architecture of what the program loads
or compiles. Volta and newer must get what they always got, older GPUs their own architecture.
"""
from __future__ import annotations

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]

HARNESS = r"""
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static int ok(void) { return 0; }

static int count(int *n) { *n = 2; return 0; }

/* Device handles that are no ordinals: a program has to pass on the handle it got. */
static int device(int *dev, int ordinal) { *dev = 40 + ordinal; return 0; }

static int uuid(unsigned char *out, int dev) { memset(out, dev, 16); return 0; }

static int memory(size_t *size, int dev) { (void)dev; *size = 1; return 0; }

static int attribute(int *value, int attr, int dev) {
    int cc = dev == 40 ? atoi(getenv("CC0")) : dev == 41 ? atoi(getenv("CC1")) : 99;
    *value = attr == 75 ? cc / 10 : attr == 76 ? cc % 10 : 0;
    return 0;
}

/* The first load succeeds and the second one fails: no program goes on to its GPU work. */
static int load(void **module, const char *ptx) {
    static int loads;
    const char *target = strstr(ptx, ".target ");
    fprintf(stderr, "arch:%.13s\n", target ? target : "none");
    *module = NULL;
    return loads++ ? 218 : 0;
}

/* A compile error ends the training program. */
static int compile(void *program, int options, const char *const *option) {
    (void)program;
    for (int i = 0; i < options; i++) fprintf(stderr, "arch:%s\n", option[i]);
    return 6;
}

static void *mock_dlopen(const char *name, int flags) {
    const char *nvrtc = strstr(name, "libnvrtc") ? getenv("NVRTC") : NULL;
    (void)flags;
    return nvrtc && strcmp(name, nvrtc) != 0 ? NULL : (void *)ok;
}

static void *mock_dlsym(void *lib, const char *name) {
    (void)lib;
    if (strcmp(name, "cuDeviceGetCount") == 0) return (void *)count;
    if (strcmp(name, "cuDeviceGet") == 0) return (void *)device;
    if (strcmp(name, "cuDeviceGetUuid") == 0) return (void *)uuid;
    if (strcmp(name, "cuDeviceTotalMem_v2") == 0) return (void *)memory;
    if (strcmp(name, "cuDeviceGetAttribute") == 0) return (void *)attribute;
    if (strcmp(name, "cuModuleLoadData") == 0) return (void *)load;
    if (strcmp(name, "nvrtcCompileProgram") == 0) return (void *)compile;
    return (void *)ok;
}

__attribute__((unused)) static int mock_dlclose(void *lib) { (void)lib; return 0; }

#define dlopen mock_dlopen
#define dlsym mock_dlsym
#define dlclose mock_dlclose
#include "TOOL_PATH"
"""


@unittest.skipUnless(shutil.which("cc"), "needs a C compiler")
class CudaTwoGpuToolsPreVoltaTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.tmp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.tmp.cleanup)

    def _arches(self, tool: str, cc0: str, cc1: str, **env: str) -> list[str]:
        exe = Path(self.tmp.name) / tool
        if not exe.exists():
            src = exe.with_suffix(".c")
            staged = exe.with_suffix(".tmp")
            src.write_text(HARNESS.replace("TOOL_PATH", str(ROOT / "tools" / (tool + ".c"))), encoding="utf-8")
            try:
                subprocess.run(["cc", "-O1", "-Wall", str(src), "-ldl", "-lm", "-o", str(staged)], check=True, timeout=60)
                staged.replace(exe)
            except BaseException:
                staged.unlink(missing_ok=True)
                raise
        run = subprocess.run([str(exe)], env={**os.environ, "CC0": cc0, "CC1": cc1, **env},
                             capture_output=True, text=True, timeout=10, check=False)
        self.assertEqual(run.returncode, 1, run.stderr)
        return [line[len("arch:"):] for line in run.stderr.splitlines() if line.startswith("arch:")]

    def test_each_gpu_loads_ptx_for_itself(self) -> None:
        for tool in ("cuda_p2p_cyclic_read_stress", "cuda_multigpu_parity", "cuda_vmm_p2p_parity"):
            for cc, want in ((("60", "60"), ("60", "60")), (("61", "60"), ("61", "60")),
                             (("52", "86"), ("52", "70")), (("70", "61"), ("70", "61")),
                             (("70", "70"), ("70", "70")), (("86", "90"), ("70", "70"))):
                with self.subTest(tool=tool, cc=cc):
                    self.assertEqual(self._arches(tool, *cc), [f".target sm_{arch}" for arch in want])

    def test_training_compiles_for_the_oldest_gpu(self) -> None:
        for cc, nvrtc, want in ((("60", "60"), "libnvrtc.so.12", "60"), (("61", "60"), "libnvrtc.so.12", "60"),
                                (("60", "61"), "libnvrtc.so.12", "60"), (("86", "52"), "libnvrtc.so.11.2", "52"),
                                (("70", "70"), "libnvrtc.so.11.2", "70"), (("86", "90"), "libnvrtc.so.12", "70"),
                                (("70", "86"), "libnvrtc.so.13", "75"), (("86", "90"), "libnvrtc.so.13", "75")):
            with self.subTest(cc=cc, nvrtc=nvrtc):
                self.assertEqual(self._arches("cuda_ddp_training_parity", *cc, NVRTC=nvrtc),
                                 [f"--gpu-architecture=compute_{want}"])


if __name__ == "__main__":
    unittest.main()
