"""Offline tests for the GPU architecture that three CUDA reference programs compile for.

Each program is built together with a small stand-in for the CUDA libraries. The stand-in reports
a compute capability for the selected device and prints the architecture of what it is asked to
load or compile. Volta and newer must get what they always got, older GPUs their own architecture.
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

static int device_by_bus_id(int *dev, const char *bdf) {
    (void)bdf;
    *dev = 7;
    return 0;
}

/* Only the selected device has the capability under test. */
static int attribute(int *value, int attr, int dev) {
    int selected = getenv("BY_BDF") ? 7 : 0;
    int cc = dev == selected ? atoi(getenv("CC_UNDER_TEST")) : 99;
    if (attr != 75 && attr != 76) return 1;
    *value = attr == 75 ? cc / 10 : cc % 10;
    return 0;
}

static int alloc_managed(uint64_t *p, size_t n, unsigned int flags) {
    (void)flags;
    *p = (uint64_t)(uintptr_t)calloc(1, n);
    return *p ? 0 : 2;
}

static int load(void **module, const char *ptx) {
    const char *target = strstr(ptx, ".target ");
    *module = NULL;
    fprintf(stderr, "arch:%.13s\n", target ? target : "none");
    return 0;
}

/* Stop here: a compile error ends the training program. */
static int compile(void *program, int count, const char *const *options) {
    (void)program;
    for (int i = 0; i < count; i++) fprintf(stderr, "arch:%s\n", options[i]);
    return 6;
}

static void *mock_dlopen(const char *name, int flags) {
    const char *nvrtc = strstr(name, "libnvrtc") ? getenv("NVRTC") : NULL;
    (void)flags;
    return nvrtc && strcmp(name, nvrtc) != 0 ? NULL : (void *)ok;
}

static void *mock_dlsym(void *lib, const char *name) {
    (void)lib;
    if (strcmp(name, "cuDeviceGetByPCIBusId") == 0) return (void *)device_by_bus_id;
    if (strcmp(name, "cuDeviceGetAttribute") == 0) return (void *)attribute;
    if (strcmp(name, "cuMemAllocManaged") == 0) return (void *)alloc_managed;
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
class CudaToolsPreVoltaTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.tmp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.tmp.cleanup)

    def _arches(self, tool: str, cc: str, *args: str, **env: str) -> list[str]:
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
        run = subprocess.run([str(exe), *args], env={**os.environ, "CC_UNDER_TEST": cc, **env},
                             capture_output=True, text=True, timeout=10, check=False)
        return [line[len("arch:"):] for line in run.stderr.splitlines() if line.startswith("arch:")]

    def test_uvm_tools_retarget_every_module_to_the_selected_device(self) -> None:
        for tool, modules in (("uvm_prefetch_advise_test", 1), ("uvm_replayable_fault_test", 2)):
            for cc, want in (("52", "sm_52"), ("60", "sm_60"), ("61", "sm_61"), ("70", "sm_70"), ("86", "sm_70")):
                with self.subTest(tool=tool, cc=cc):
                    self.assertEqual(self._arches(tool, cc), [f".target {want}"] * modules)
                    self.assertEqual(self._arches(tool, cc, "0000:0a:00.0", BY_BDF="1"), [f".target {want}"] * modules)

    def test_training_compiles_for_the_device(self) -> None:
        for cc, nvrtc, want in (("60", "libnvrtc.so.12", "60"), ("52", "libnvrtc.so.11.2", "52"),
                                ("70", "libnvrtc.so.11.2", "70"), ("86", "libnvrtc.so.12", "70"),
                                ("86", "libnvrtc.so.13", "75")):
            with self.subTest(cc=cc, nvrtc=nvrtc):
                self.assertEqual(self._arches("cuda_ml_training_parity", cc, NVRTC=nvrtc),
                                 [f"--gpu-architecture=compute_{want}"])


if __name__ == "__main__":
    unittest.main()
