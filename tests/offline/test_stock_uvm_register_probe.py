#!/usr/bin/env python3
"""Offline unit tests for tools/stock_uvm_register_probe.c."""

from __future__ import annotations

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "tools" / "stock_uvm_register_probe.c"

MOCK_C = r"""
#define _GNU_SOURCE
#include <errno.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

#define NV_IOCTL_MAGIC 'F'
#define NV_ESC_RM_ALLOC    0x2b
#define NV_ESC_RM_CONTROL  0x2a
#define NV_ESC_RM_FREE     0x29

#define UVM_INITIALIZE     0x30000001U
#define UVM_REGISTER_GPU   37U
#define UVM_UNREGISTER_GPU 38U

typedef struct {
    uint32_t hRoot, hObjectParent, hObjectNew, hClass;
    uint64_t pAllocParms;
    uint32_t paramsSize, status;
} nv_rm_alloc_t;

typedef struct {
    uint32_t hClient, hObject, cmd, flags;
    uint64_t params;
    uint32_t paramsSize, status;
} nv_rm_control_t;

typedef struct {
    uint32_t hRoot, hObjectParent, hObjectOld, status;
} nv_rm_free_t;

typedef struct {
    uint32_t index, flags, length;
    uint8_t data[256];
} nv2080_gid_info_t;

typedef struct {
    uint64_t flags;
    uint32_t rmStatus, pad;
} uvm_init_params_t;

typedef struct {
    uint8_t gpu_uuid[16];
    uint8_t numaEnabled;
    uint8_t pad0[3];
    int32_t numaNodeId;
    int32_t rmCtrlFd;
    uint32_t hClient, hSmcPartRef, rmStatus;
} uvm_register_gpu_params_t;

typedef struct {
    uint8_t gpu_uuid[16];
    uint32_t rmStatus;
} uvm_unregister_gpu_params_t;

static int env_int(const char *name) {
    const char *v = getenv(name);
    return (v && *v) ? atoi(v) : 0;
}

static uint32_t env_u32(const char *name) {
    const char *v = getenv(name);
    return (v && *v) ? (uint32_t)strtoul(v, NULL, 0) : 0u;
}

static int g_ctl_fd = -1;
static int g_gpu_fd = -1;
static int g_uvm_fd = -1;
static int g_rm_frees = 0;
static int g_uvm_inits = 0;
static int g_uvm_regs = 0;
static int g_uvm_unregs = 0;
static uint8_t g_reg_uuid[16];

extern int __real_open(const char *path, int flags, ...);
int __wrap_open(const char *path, int flags, ...) {
    if (path && strcmp(path, "/dev/nvidiactl") == 0) {
        g_ctl_fd = dup(0);
        return g_ctl_fd;
    }
    if (path && strcmp(path, "/dev/nvidia0") == 0) {
        g_gpu_fd = dup(0);
        return g_gpu_fd;
    }
    if (path && (strcmp(path, "/dev/stock-nvidia-uvm") == 0 || strcmp(path, "/dev/custom-uvm") == 0)) {
        if (env_int("FAIL_OPEN_UVM")) {
            errno = ENOENT;
            return -1;
        }
        g_uvm_fd = dup(0);
        return g_uvm_fd;
    }
    mode_t mode = 0;
    if (flags & 0100) {
        va_list ap;
        va_start(ap, flags);
        mode = (mode_t)va_arg(ap, int);
        va_end(ap);
        return __real_open(path, flags, mode);
    }
    return __real_open(path, flags);
}

extern int __real_ioctl(int fd, unsigned long req, ...);
int __wrap_ioctl(int fd, unsigned long req, ...) {
    va_list ap;
    va_start(ap, req);
    void *arg = va_arg(ap, void *);
    va_end(ap);

    if (fd == g_ctl_fd) {
        if (req == _IOWR(NV_IOCTL_MAGIC, NV_ESC_RM_ALLOC, nv_rm_alloc_t)) {
            nv_rm_alloc_t *p = (nv_rm_alloc_t *)arg;
            uint32_t fail_cls = env_u32("FAIL_RM_ALLOC_CLASS");
            if (fail_cls && p->hClass == fail_cls) {
                if (env_int("FAIL_RM_ALLOC_IOCTL")) {
                    errno = EIO;
                    return -1;
                }
                p->status = 0x1f;
                return 0;
            }
            if (p->hClass == 0x0041) p->hObjectNew = 0xc1d00001u;
            p->status = 0;
            return 0;
        }
        if (req == _IOWR(NV_IOCTL_MAGIC, NV_ESC_RM_CONTROL, nv_rm_control_t)) {
            nv_rm_control_t *c = (nv_rm_control_t *)arg;
            if (env_int("FAIL_GID_IOCTL")) {
                errno = EIO;
                return -1;
            }
            uint32_t gid_st = env_u32("FAIL_GID_STATUS");
            if (gid_st) {
                c->status = gid_st;
                return 0;
            }
            nv2080_gid_info_t *gid = (nv2080_gid_info_t *)(uintptr_t)c->params;
            const char *mode = getenv("GID_MODE");
            if (mode && strcmp(mode, "binary") == 0) {
                for (int i = 0; i < 16; i++) gid->data[i] = (uint8_t)(0xA0 + i);
                gid->length = 16;
            } else if (mode && strcmp(mode, "bad") == 0) {
                memcpy(gid->data, "GPU-1234-truncated", 18);
                gid->length = 18;
            } else {
                const char *s = "GPU-01020304-0506-0708-090a-0b0c0d0e0f10";
                memcpy(gid->data, s, strlen(s) + 1);
                gid->length = (uint32_t)(strlen(s) + 1);
            }
            c->status = 0;
            return 0;
        }
        if (req == _IOWR(NV_IOCTL_MAGIC, NV_ESC_RM_FREE, nv_rm_free_t)) {
            nv_rm_free_t *fr = (nv_rm_free_t *)arg;
            g_rm_frees++;
            if (env_int("FAIL_RM_FREE_IOCTL")) {
                errno = EIO;
                return -1;
            }
            fr->status = (uint32_t)env_int("FAIL_RM_FREE_STATUS");
            return 0;
        }
    }
    if (fd == g_uvm_fd) {
        if (req == UVM_INITIALIZE) {
            uvm_init_params_t *p = (uvm_init_params_t *)arg;
            g_uvm_inits++;
            p->rmStatus = (uint32_t)env_int("FAIL_UVM_INIT_STATUS");
            return 0;
        }
        if (req == UVM_REGISTER_GPU) {
            uvm_register_gpu_params_t *p = (uvm_register_gpu_params_t *)arg;
            g_uvm_regs++;
            memcpy(g_reg_uuid, p->gpu_uuid, 16);
            p->rmStatus = (uint32_t)env_int("FAIL_UVM_REG_STATUS");
            return 0;
        }
        if (req == UVM_UNREGISTER_GPU) {
            uvm_unregister_gpu_params_t *p = (uvm_unregister_gpu_params_t *)arg;
            g_uvm_unregs++;
            p->rmStatus = (uint32_t)env_int("FAIL_UVM_UNREG_STATUS");
            return 0;
        }
    }
    return __real_ioctl(fd, req, arg);
}

__attribute__((destructor))
static void dump_counters(void) {
    fprintf(stderr, "MOCK_UVM rm_frees=%d inits=%d regs=%d unregs=%d uuid=",
            g_rm_frees, g_uvm_inits, g_uvm_regs, g_uvm_unregs);
    for (int i = 0; i < 16; i++) fprintf(stderr, "%02x", g_reg_uuid[i]);
    fprintf(stderr, "\n");
}
"""


def _build_probe(tmpdir: Path) -> Path:
    mock_c = tmpdir / "mock.c"
    exe = tmpdir / "stock_uvm_register_probe"
    mock_c.write_text(MOCK_C, encoding="utf-8")
    cc = os.environ.get("CC", "cc")
    subprocess.run(
        [
            cc,
            "-O2",
            "-Wall",
            "-Wextra",
            "-Wshadow",
            "-Werror",
            "-Wl,--wrap=open",
            "-Wl,--wrap=ioctl",
            str(SOURCE),
            str(mock_c),
            "-o",
            str(exe),
        ],
        check=True,
        timeout=60,
    )
    return exe


@unittest.skipUnless(shutil.which("cc"), "needs a C compiler")
class StockUvmRegisterProbeTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls._tmpdir = tempfile.TemporaryDirectory(prefix="nvdriver-uvm-reg-probe-")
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

    def _counters(self, stderr: str) -> dict[str, str]:
        for line in stderr.splitlines():
            if line.startswith("MOCK_UVM "):
                return dict(item.split("=", 1) for item in line.split()[1:])
        self.fail(f"missing MOCK_UVM in stderr: {stderr!r}")

    def test_ascii_and_binary_uuid_round_trip(self) -> None:
        for mode, want_uuid in (
            ("ascii", "0102030405060708090a0b0c0d0e0f10"),
            ("binary", "a0a1a2a3a4a5a6a7a8a9aaabacadaeaf"),
        ):
            with self.subTest(mode=mode):
                res = self._run("/dev/custom-uvm", extra_env={"GID_MODE": mode})
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertIn(f"GPU0 UUID (bin): {want_uuid}", res.stdout)
                c = self._counters(res.stderr)
                self.assertEqual(c["rm_frees"], "1")
                self.assertEqual(c["inits"], "1")
                self.assertEqual(c["regs"], "1")
                self.assertEqual(c["unregs"], "1")
                self.assertEqual(c["uuid"], want_uuid)

    def test_early_failures_still_free_rm_client(self) -> None:
        cases = (
            ({"FAIL_RM_ALLOC_CLASS": "0x0041"}, 2, "0", "0", "0", "0"),
            ({"FAIL_RM_ALLOC_CLASS": "0x0041", "FAIL_RM_ALLOC_IOCTL": "1"}, 2, "0", "0", "0", "0"),
            ({"FAIL_RM_ALLOC_CLASS": "0x0080"}, 3, "1", "0", "0", "0"),
            ({"FAIL_RM_ALLOC_CLASS": "0x2080"}, 4, "1", "0", "0", "0"),
            ({"FAIL_GID_IOCTL": "1"}, 5, "1", "0", "0", "0"),
            ({"FAIL_GID_STATUS": "0x1f"}, 5, "1", "0", "0", "0"),
            ({"GID_MODE": "bad"}, 5, "1", "0", "0", "0"),
            ({"FAIL_OPEN_UVM": "1"}, 6, "1", "0", "0", "0"),
            ({"FAIL_UVM_INIT_STATUS": "1"}, 7, "1", "1", "0", "0"),
            ({"FAIL_UVM_REG_STATUS": "2"}, 8, "1", "1", "1", "0"),
            ({"FAIL_UVM_UNREG_STATUS": "3"}, 9, "1", "1", "1", "1"),
        )
        for extra_env, want_rc, rm_frees, inits, regs, unregs in cases:
            with self.subTest(extra_env=extra_env):
                res = self._run(extra_env=extra_env)
                self.assertEqual(res.returncode, want_rc, res.stderr)
                c = self._counters(res.stderr)
                self.assertEqual(c["rm_frees"], rm_frees)
                self.assertEqual(c["inits"], inits)
                self.assertEqual(c["regs"], regs)
                self.assertEqual(c["unregs"], unregs)

    def test_rm_free_failure_returns_exit_10_and_preserves_earlier_error(self) -> None:
        for extra_env in (
            {"FAIL_RM_FREE_STATUS": "5"},
            {"FAIL_RM_FREE_IOCTL": "1"},
        ):
            with self.subTest(extra_env=extra_env):
                res = self._run(extra_env=extra_env)
                self.assertEqual(res.returncode, 10)
                self.assertIn("RM_FREE(", res.stderr)
                c = self._counters(res.stderr)
                self.assertEqual(c["rm_frees"], "1")

        # Earlier failure (exit 8) must be preserved even when RM_FREE also fails.
        for free_env in (
            {"FAIL_RM_FREE_STATUS": "5"},
            {"FAIL_RM_FREE_IOCTL": "1"},
        ):
            with self.subTest(preserved=free_env):
                env = {"FAIL_UVM_REG_STATUS": "2", **free_env}
                res = self._run(extra_env=env)
                self.assertEqual(res.returncode, 8, res.stderr)
                self.assertIn("RM_FREE(", res.stderr)
                c = self._counters(res.stderr)
                self.assertEqual(c["rm_frees"], "1")

    def test_empty_path_rejected_with_usage_exit_2(self) -> None:
        res = self._run("")
        self.assertEqual(res.returncode, 2)
        self.assertIn("usage:", res.stderr)


if __name__ == "__main__":
    unittest.main()
