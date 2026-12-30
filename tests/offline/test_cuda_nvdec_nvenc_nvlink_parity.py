"""Offline tests for tools/cuda_nvdec_nvenc_nvlink_parity.c lifecycle and dlclose paths."""
from __future__ import annotations

import json
import os
from pathlib import Path
import shlex
import subprocess
import tempfile
import unittest

try:
    from ._process_group import run_process_group
except ImportError:
    from _process_group import run_process_group

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "tools" / "cuda_nvdec_nvenc_nvlink_parity.c"

STUB_C = r"""
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

typedef int CUresult;
typedef int CUdevice;
typedef void *CUcontext;
typedef void *CUvideodecoder;
typedef void *CUvideoctxlock;
typedef uint32_t NVENCSTATUS;

typedef struct {
    uint32_t Data1;
    uint16_t Data2;
    uint16_t Data3;
    uint8_t Data4[8];
} NV_GUID;

static const NV_GUID MOCK_GUID_H264 = {
    0x6bc82762u, 0x4e63u, 0x4ca4u, {0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf}
};

typedef struct {
    uint32_t version;
    uint32_t reserved;
    void *fn[318];
} NV_ENCODE_API_FUNCTION_LIST_LOCAL;

typedef struct {
    uint32_t hRoot;
    uint32_t hObjectParent;
    uint32_t hObjectNew;
    uint32_t hClass;
    uint64_t pAllocParms;
    uint64_t pRightsRequested;
    uint32_t paramsSize;
    uint32_t flags;
    uint32_t status;
    uint32_t pad;
} NVOS64_PARAMS;

typedef struct {
    uint32_t hClient;
    uint32_t hObject;
    uint32_t cmd;
    uint32_t flags;
    uint64_t params;
    uint32_t paramsSize;
    uint32_t status;
} NVOS54_PARAMS;

typedef struct {
    uint32_t hRoot;
    uint32_t hObjectParent;
    uint32_t hObjectOld;
    uint32_t status;
} NVOS00_PARAMS;

static int g_h_cuda = 1;
static int g_h_cuvid = 2;
static int g_h_nvenc = 3;
static const int MOCK_CTL_FD = 777;

static int g_open_cuda = 0, g_close_cuda = 0;
static int g_open_cuvid = 0, g_close_cuvid = 0;
static int g_open_nvenc = 0, g_close_nvenc = 0;
static int g_ctl_open = 0, g_ctl_close = 0;
static int g_cuvid_create_calls = 0, g_cuvid_lock_destroy_calls = 0;
static int g_ctx_destroyed = 0;
static int g_cuda_closed_after_ctx = 0;
static int g_closed_cuda = 0, g_closed_cuvid = 0, g_closed_nvenc = 0;
static int g_used_after_close = 0;

static void emit_summary(void) {
    fprintf(stderr,
            "STUB_SUMMARY cuda=%d/%d cuvid=%d/%d nvenc=%d/%d ctl=%d/%d "
            "cuvid_create=%d cuvid_lock_destroy=%d cuda_closed_after_ctx=%d used_after_close=%d\n",
            g_open_cuda, g_close_cuda, g_open_cuvid, g_close_cuvid,
            g_open_nvenc, g_close_nvenc, g_ctl_open, g_ctl_close,
            g_cuvid_create_calls, g_cuvid_lock_destroy_calls, g_cuda_closed_after_ctx,
            g_used_after_close);
}

void *__real_dlopen(const char *filename, int flags);
int __real_dlclose(void *handle);
void *__real_dlsym(void *handle, const char *symbol);
int __real_open(const char *path, int oflag, ...);
int __real_close(int fd);
int __real_ioctl(int fd, unsigned long req, ...);

void *__wrap_dlopen(const char *filename, int flags) {
    static int registered = 0;
    if (!registered) {
        atexit(emit_summary);
        registered = 1;
    }
    if (filename && strstr(filename, "libcuda")) {
        g_open_cuda++;
        g_closed_cuda = 0;
        return &g_h_cuda;
    }
    if (filename && strstr(filename, "libnvcuvid")) {
        g_open_cuvid++;
        g_closed_cuvid = 0;
        return &g_h_cuvid;
    }
    if (filename && strstr(filename, "libnvidia-encode")) {
        g_open_nvenc++;
        g_closed_nvenc = 0;
        return &g_h_nvenc;
    }
    return __real_dlopen(filename, flags);
}

int __wrap_dlclose(void *handle) {
    if (handle == &g_h_cuda) {
        g_close_cuda++;
        g_closed_cuda = 1;
        if (g_ctx_destroyed) g_cuda_closed_after_ctx = 1;
        return 0;
    }
    if (handle == &g_h_cuvid) {
        g_close_cuvid++;
        g_closed_cuvid = 1;
        return 0;
    }
    if (handle == &g_h_nvenc) {
        g_close_nvenc++;
        g_closed_nvenc = 1;
        return 0;
    }
    return __real_dlclose(handle);
}

void *__wrap_dlsym(void *handle, const char *symbol) {
    if (handle == &g_h_cuda) {
        if (g_closed_cuda) g_used_after_close++;
        const char *missing = getenv("MISSING_CUDA_SYM");
        if (missing && strcmp(missing, symbol) == 0) return NULL;
        return __real_dlsym(RTLD_DEFAULT, symbol);
    }
    if (handle == &g_h_cuvid) {
        if (g_closed_cuvid) g_used_after_close++;
        return __real_dlsym(RTLD_DEFAULT, symbol);
    }
    if (handle == &g_h_nvenc) {
        if (g_closed_nvenc) g_used_after_close++;
        return __real_dlsym(RTLD_DEFAULT, symbol);
    }
    return __real_dlsym(handle, symbol);
}

int __wrap_open(const char *path, int oflag, ...) {
    if (path && strcmp(path, "/dev/nvidiactl") == 0) {
        g_ctl_open++;
        return MOCK_CTL_FD;
    }
    mode_t mode = 0;
    if (oflag & O_CREAT) {
        va_list ap;
        va_start(ap, oflag);
        mode = (mode_t)va_arg(ap, int);
        va_end(ap);
    }
    return __real_open(path, oflag, mode);
}

int __wrap_close(int fd) {
    if (fd == MOCK_CTL_FD) {
        g_ctl_close++;
        return 0;
    }
    return __real_close(fd);
}

int __wrap_ioctl(int fd, unsigned long req, ...) {
    va_list ap;
    va_start(ap, req);
    void *arg = va_arg(ap, void *);
    va_end(ap);
    if (fd != MOCK_CTL_FD) {
        return __real_ioctl(fd, req, arg);
    }
    unsigned int nr = _IOC_NR(req);
    if (nr == 0x2b) { /* NV_ESC_RM_ALLOC */
        NVOS64_PARAMS *p = (NVOS64_PARAMS *)arg;
        if (p->hClass == 0x0u) p->hObjectNew = 0xc1000001u;
        p->status = 0;
        return 0;
    }
    if (nr == 0x2a) { /* NV_ESC_RM_CONTROL */
        NVOS54_PARAMS *p = (NVOS54_PARAMS *)arg;
        if (p->cmd == 0x00000214u && p->params) {
            uint32_t *ids = (uint32_t *)(uintptr_t)p->params;
            ids[0] = 0x100u;
        }
        p->status = 0;
        return 0;
    }
    if (nr == 0x29) { /* NV_ESC_RM_FREE */
        NVOS00_PARAMS *p = (NVOS00_PARAMS *)arg;
        p->status = getenv("FAIL_RM_FREE") ? 0x25u : 0u;
        return 0;
    }
    errno = EINVAL;
    return -1;
}

/* CUDA mocks */
CUresult cuInit(unsigned int flags) {
    (void)flags;
    if (g_closed_cuda) g_used_after_close++;
    return getenv("FAIL_CUDA_INIT") ? 100 : 0;
}
CUresult cuDeviceGet(CUdevice *dev, int ordinal) {
    if (g_closed_cuda) g_used_after_close++;
    *dev = ordinal;
    return 0;
}
CUresult cuDeviceGetName(char *name, int len, CUdevice dev) {
    (void)dev;
    if (g_closed_cuda) g_used_after_close++;
    snprintf(name, (size_t)len, "Mock V100");
    return 0;
}
CUresult cuCtxCreate_v2(CUcontext *ctx, unsigned int flags, CUdevice dev) {
    (void)flags; (void)dev;
    if (g_closed_cuda) g_used_after_close++;
    *ctx = (void *)(uintptr_t)0x1000u;
    return 0;
}
CUresult cuCtxDestroy_v2(CUcontext ctx) {
    (void)ctx;
    if (g_closed_cuda) g_used_after_close++;
    g_ctx_destroyed = 1;
    return getenv("FAIL_CTX_DESTROY") ? 709 : 0;
}

/* CUVID mocks */
CUresult cuvidGetDecoderCaps(void *caps) {
    (void)caps;
    if (g_closed_cuvid) g_used_after_close++;
    return 0;
}
CUresult cuvidCtxLockCreate(CUvideoctxlock *lock, CUcontext ctx) {
    (void)ctx;
    if (g_closed_cuvid) g_used_after_close++;
    if (getenv("NULL_CUVID_LOCK")) {
        *lock = NULL;
        return 0;
    }
    *lock = (void *)(uintptr_t)0x2000u;
    return 0;
}
CUresult cuvidCtxLockDestroy(CUvideoctxlock lock) {
    (void)lock;
    if (g_closed_cuvid) g_used_after_close++;
    g_cuvid_lock_destroy_calls++;
    return 0;
}
CUresult cuvidCreateDecoder(CUvideodecoder *dec, void *dci) {
    (void)dci;
    if (g_closed_cuvid) g_used_after_close++;
    g_cuvid_create_calls++;
    *dec = (void *)(uintptr_t)0x3000u;
    return 0;
}
CUresult cuvidDestroyDecoder(CUvideodecoder dec) {
    (void)dec;
    if (g_closed_cuvid) g_used_after_close++;
    return getenv("FAIL_CUVID_DESTROY") ? 701 : 0;
}

/* NVENC mocks */
static NVENCSTATUS mock_open_session(void *params, void **enc) {
    (void)params;
    if (g_closed_nvenc) g_used_after_close++;
    *enc = (void *)(uintptr_t)0x4000u;
    return 0;
}
static NVENCSTATUS mock_guid_count(void *enc, uint32_t *cnt) {
    (void)enc;
    if (g_closed_nvenc) g_used_after_close++;
    *cnt = 1;
    return 0;
}
static NVENCSTATUS mock_guids(void *enc, NV_GUID *guids, uint32_t sz, uint32_t *out) {
    (void)enc;
    if (g_closed_nvenc) g_used_after_close++;
    if (sz < 1) return 8;
    guids[0] = MOCK_GUID_H264;
    *out = 1;
    return 0;
}
static NVENCSTATUS mock_caps(void *enc, NV_GUID guid, void *cp, int *val) {
    (void)enc; (void)guid; (void)cp;
    if (g_closed_nvenc) g_used_after_close++;
    *val = 4096;
    return 0;
}
static NVENCSTATUS mock_destroy(void *enc) {
    (void)enc;
    if (g_closed_nvenc) g_used_after_close++;
    return getenv("FAIL_NVENC_DESTROY") ? 12u : 0u;
}
NVENCSTATUS NvEncodeAPIGetMaxSupportedVersion(uint32_t *ver) {
    if (g_closed_nvenc) g_used_after_close++;
    *ver = (12u << 4) | 2u;
    return 0;
}
NVENCSTATUS NvEncodeAPICreateInstance(NV_ENCODE_API_FUNCTION_LIST_LOCAL *fl) {
    if (g_closed_nvenc) g_used_after_close++;
    fl->fn[1] = (void *)mock_guid_count;
    fl->fn[4] = (void *)mock_guids;
    fl->fn[7] = (void *)mock_caps;
    fl->fn[27] = (void *)mock_destroy;
    fl->fn[29] = (void *)mock_open_session;
    return 0;
}
"""


def _parse_summary(stderr: str) -> dict[str, str]:
    for line in reversed(stderr.splitlines()):
        if line.startswith("STUB_SUMMARY "):
            return dict(tok.split("=", 1) for tok in line.split()[1:])
    raise AssertionError(f"missing STUB_SUMMARY in stderr:\n{stderr}")


class CudaNvdecNvencNvlinkParityTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls._td = tempfile.TemporaryDirectory(prefix="nvdec_nvenc_nvlink_test_")
        cls.addClassCleanup(cls._td.cleanup)
        tmp = Path(cls._td.name)
        stub_c = tmp / "stub.c"
        stub_c.write_text(STUB_C, encoding="utf-8")
        cls._bin = tmp / "cuda_nvdec_nvenc_nvlink_parity"
        cc = shlex.split(os.environ.get("CC", "cc")) or ["cc"]
        run_process_group(
            [
                *cc,
                "-O2",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-UNDEBUG",
                "-rdynamic",
                "-Wl,--wrap=dlopen",
                "-Wl,--wrap=dlclose",
                "-Wl,--wrap=dlsym",
                "-Wl,--wrap=open",
                "-Wl,--wrap=close",
                "-Wl,--wrap=ioctl",
                str(SOURCE),
                str(stub_c),
                "-ldl",
                "-o",
                str(cls._bin),
            ],
            check=True,
            timeout=60,
        )

    def _run(self, extra_env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
        env = dict(os.environ)
        for k in (
            "MISSING_CUDA_SYM",
            "FAIL_CUDA_INIT",
            "NULL_CUVID_LOCK",
            "FAIL_CUVID_DESTROY",
            "FAIL_NVENC_DESTROY",
            "FAIL_RM_FREE",
            "FAIL_CTX_DESTROY",
        ):
            env.pop(k, None)
        if extra_env:
            env.update(extra_env)
        res = run_process_group(
            [str(self._bin)],
            env=env,
            capture_output=True,
            text=True,
            check=False,
            timeout=15,
        )
        self.assertNotIn("runtime error:", res.stderr or "", res.stderr)
        return res

    def test_clean_run_closes_all_libraries_and_ctl_fd(self) -> None:
        res = self._run()
        self.assertEqual(res.returncode, 0, res.stderr)
        report = json.loads(res.stdout)
        self.assertTrue(report["passed"])
        self.assertEqual(report["ctx_destroy_rc"], 0)
        self.assertEqual(report["rm_free_rc"], 0)
        summary = _parse_summary(res.stderr)
        self.assertEqual(summary["cuda"], "1/1")
        self.assertEqual(summary["cuvid"], "1/1")
        self.assertEqual(summary["nvenc"], "1/1")
        self.assertEqual(summary["ctl"], "1/1")
        self.assertEqual(summary["cuda_closed_after_ctx"], "1")
        self.assertEqual(summary["used_after_close"], "0")

    def test_early_exits_dlclose_libcuda(self) -> None:
        res_sym = self._run({"MISSING_CUDA_SYM": "cuCtxDestroy_v2"})
        self.assertEqual(res_sym.returncode, 1)
        self.assertEqual(json.loads(res_sym.stdout)["error"], "missing_cuda_symbols")
        summary_sym = _parse_summary(res_sym.stderr)
        self.assertEqual(summary_sym["cuda"], "1/1")
        self.assertEqual(summary_sym["used_after_close"], "0")

        res_init = self._run({"FAIL_CUDA_INIT": "1"})
        self.assertEqual(res_init.returncode, 1)
        self.assertEqual(json.loads(res_init.stdout)["error"], "cuda_init_failed")
        summary_init = _parse_summary(res_init.stderr)
        self.assertEqual(summary_init["cuda"], "1/1")
        self.assertEqual(summary_init["used_after_close"], "0")

    def test_null_cuvid_lock_skips_decoder_and_fails_closed(self) -> None:
        res = self._run({"NULL_CUVID_LOCK": "1"})
        self.assertEqual(res.returncode, 1)
        report = json.loads(res.stdout)
        self.assertFalse(report["passed"])
        self.assertEqual(report["nvdec"]["create_rc"], -1)
        self.assertEqual(report["nvdec"]["lock_destroy_rc"], -1)
        summary = _parse_summary(res.stderr)
        self.assertEqual(summary["cuvid_create"], "0")
        self.assertEqual(summary["cuvid_lock_destroy"], "0")
        self.assertEqual(summary["cuvid"], "1/1")
        self.assertEqual(summary["nvenc"], "1/1")
        self.assertEqual(summary["cuda"], "1/1")
        self.assertEqual(summary["used_after_close"], "0")

    def test_teardown_failures_fail_passed_and_still_close_handles(self) -> None:
        for env_var in ("FAIL_CUVID_DESTROY", "FAIL_NVENC_DESTROY", "FAIL_RM_FREE", "FAIL_CTX_DESTROY"):
            with self.subTest(env_var=env_var):
                res = self._run({env_var: "1"})
                self.assertEqual(res.returncode, 1)
                report = json.loads(res.stdout)
                self.assertFalse(report["passed"])
                expected = {
                    "FAIL_CTX_DESTROY": (report["ctx_destroy_rc"], 709),
                    "FAIL_RM_FREE": (report["rm_free_rc"], 0x25),
                    "FAIL_CUVID_DESTROY": (report["nvdec"]["destroy_rc"], 701),
                    "FAIL_NVENC_DESTROY": (report["nvenc"]["destroy_rc"], 12),
                }
                actual, want = expected[env_var]
                self.assertEqual(actual, want)
                summary = _parse_summary(res.stderr)
                self.assertEqual(summary["cuda"], "1/1")
                self.assertEqual(summary["cuvid"], "1/1")
                self.assertEqual(summary["nvenc"], "1/1")
                self.assertEqual(summary["ctl"], "1/1")
                self.assertEqual(summary["used_after_close"], "0")


if __name__ == "__main__":
    unittest.main()
