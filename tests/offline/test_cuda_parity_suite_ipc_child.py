#!/usr/bin/env python3
"""Offline regression tests for IPC/multi-process child helpers in tools/cuda_parity_suite.c."""

from __future__ import annotations

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SUITE = ROOT / "tools" / "cuda_parity_suite.c"

HARNESS_C = r"""
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static void *mock_dlopen(const char *path, int flags);
static void *mock_dlsym(void *handle, const char *sym);
static int mock_dlclose(void *handle);
static ssize_t mock_read(int fd, void *buf, size_t count);
static ssize_t mock_write(int fd, const void *buf, size_t count);
static pid_t mock_waitpid(pid_t pid, int *status, int options);

#define dlopen mock_dlopen
#define dlsym mock_dlsym
#define dlclose mock_dlclose
#define read mock_read
#define write mock_write
#define waitpid mock_waitpid
#define main parity_suite_main
#include "SUITE_PATH"
#undef main
#undef dlopen
#undef dlsym
#undef dlclose
#undef read
#undef write
#undef waitpid

typedef struct { unsigned char reserved[64]; } TestIpcMemHandle;
typedef struct { unsigned char reserved[64]; } TestIpcEventHandle;

static uint32_t g_ipc_mem_buf[1024];
static uint32_t g_ind_mem_buf[1024];
static int g_ctx_creates = 0;
static int g_ctx_destroys = 0;
static int g_ev_opens = 0;
static int g_ev_destroys = 0;
static int g_ipc_opens = 0;
static int g_ipc_closes = 0;
static int g_mem_allocs = 0;
static int g_mem_frees = 0;
static int g_dlcloses = 0;

static const char *g_missing_sym = NULL;
static int g_fail_ipc_open = 0;
static int g_fail_ipc_ev_sync = 0;
static int g_fail_ipc_close = 0;
static int g_fail_ev_destroy = 0;
static int g_fail_ctx_destroy = 0;
static int g_fail_mem_free = 0;
static int g_fail_memset = 0;

static void reset_state(void) {
    memset(g_ipc_mem_buf, 0, sizeof(g_ipc_mem_buf));
    g_ipc_mem_buf[0] = 0x42420000u;
    memset(g_ind_mem_buf, 0, sizeof(g_ind_mem_buf));
    g_ctx_creates = g_ctx_destroys = 0;
    g_ev_opens = g_ev_destroys = 0;
    g_ipc_opens = g_ipc_closes = 0;
    g_mem_allocs = g_mem_frees = 0;
    g_dlcloses = 0;
    g_missing_sym = NULL;
    g_fail_ipc_open = g_fail_ipc_ev_sync = g_fail_ipc_close = 0;
    g_fail_ev_destroy = g_fail_ctx_destroy = g_fail_mem_free = g_fail_memset = 0;
}

static CUresult stub_cuInit(unsigned int flags) { (void)flags; return 0; }
static CUresult stub_cuDeviceGet(CUdevice *d, int ord) { *d = ord; return 0; }
static CUresult stub_cuDeviceGetByPCIBusId(CUdevice *d, const char *bdf) { (void)bdf; *d = 0; return 0; }
static CUresult stub_cuCtxCreate_v2(CUcontext *c, unsigned int f, CUdevice d) {
    (void)f; (void)d;
    g_ctx_creates++;
    *c = (CUcontext)(uintptr_t)0x100;
    return 0;
}
static CUresult stub_cuCtxDestroy_v2(CUcontext c) {
    (void)c;
    g_ctx_destroys++;
    return g_fail_ctx_destroy;
}
static CUresult stub_cuIpcOpenMemHandle_v2(CUdeviceptr *p, TestIpcMemHandle h, unsigned int f) {
    (void)h; (void)f;
    if (g_fail_ipc_open) return g_fail_ipc_open;
    g_ipc_opens++;
    *p = (CUdeviceptr)(uintptr_t)g_ipc_mem_buf;
    return 0;
}
static CUresult stub_cuIpcCloseMemHandle(CUdeviceptr p) {
    (void)p;
    g_ipc_closes++;
    return g_fail_ipc_close;
}
static CUresult stub_cuIpcOpenEventHandle(CUevent *e, TestIpcEventHandle h) {
    (void)h;
    g_ev_opens++;
    *e = (CUevent)(uintptr_t)0x200;
    return 0;
}
static CUresult stub_cuEventSynchronize(CUevent e) {
    (void)e;
    return g_fail_ipc_ev_sync;
}
static CUresult stub_cuEventDestroy_v2(CUevent e) {
    (void)e;
    g_ev_destroys++;
    return g_fail_ev_destroy;
}
static CUresult stub_cuMemAlloc_v2(CUdeviceptr *p, size_t sz) {
    (void)sz;
    g_mem_allocs++;
    *p = (CUdeviceptr)(uintptr_t)g_ind_mem_buf;
    return 0;
}
static CUresult stub_cuMemFree_v2(CUdeviceptr p) {
    (void)p;
    g_mem_frees++;
    return g_fail_mem_free;
}
static CUresult stub_cuMemsetD32_v2(CUdeviceptr p, unsigned int v, size_t n) {
    if (g_fail_memset) return g_fail_memset;
    uint32_t *dst = (uint32_t *)(uintptr_t)p;
    for (size_t i = 0; i < n; i++) dst[i] = v;
    return 0;
}
static CUresult stub_cuMemcpyDtoH_v2(void *dst, CUdeviceptr src, size_t bytes) {
    memcpy(dst, (const void *)(uintptr_t)src, bytes);
    return 0;
}
static CUresult stub_cuCtxSynchronize(void) { return 0; }

static void *mock_dlopen(const char *path, int flags) {
    (void)path; (void)flags;
    return (void *)(uintptr_t)0x1;
}
static int mock_dlclose(void *handle) {
    (void)handle;
    g_dlcloses++;
    return 0;
}
static void *mock_dlsym(void *handle, const char *sym) {
    (void)handle;
    if (g_missing_sym && strcmp(g_missing_sym, sym) == 0) return NULL;
    if (strcmp(sym, "cuInit") == 0) return (void *)stub_cuInit;
    if (strcmp(sym, "cuDeviceGet") == 0) return (void *)stub_cuDeviceGet;
    if (strcmp(sym, "cuDeviceGetByPCIBusId") == 0) return (void *)stub_cuDeviceGetByPCIBusId;
    if (strcmp(sym, "cuCtxCreate_v2") == 0) return (void *)stub_cuCtxCreate_v2;
    if (strcmp(sym, "cuCtxDestroy_v2") == 0) return (void *)stub_cuCtxDestroy_v2;
    if (strcmp(sym, "cuIpcOpenMemHandle_v2") == 0) return (void *)stub_cuIpcOpenMemHandle_v2;
    if (strcmp(sym, "cuIpcCloseMemHandle") == 0) return (void *)stub_cuIpcCloseMemHandle;
    if (strcmp(sym, "cuIpcOpenEventHandle") == 0) return (void *)stub_cuIpcOpenEventHandle;
    if (strcmp(sym, "cuEventSynchronize") == 0) return (void *)stub_cuEventSynchronize;
    if (strcmp(sym, "cuEventDestroy_v2") == 0) return (void *)stub_cuEventDestroy_v2;
    if (strcmp(sym, "cuMemAlloc_v2") == 0) return (void *)stub_cuMemAlloc_v2;
    if (strcmp(sym, "cuMemFree_v2") == 0) return (void *)stub_cuMemFree_v2;
    if (strcmp(sym, "cuMemsetD32_v2") == 0) return (void *)stub_cuMemsetD32_v2;
    if (strcmp(sym, "cuMemcpyDtoH_v2") == 0) return (void *)stub_cuMemcpyDtoH_v2;
    if (strcmp(sym, "cuCtxSynchronize") == 0) return (void *)stub_cuCtxSynchronize;
    return NULL;
}

static int g_read_eintr_left = 0;
static int g_write_eintr_left = 0;
static int g_waitpid_eintr_left = 0;
static size_t g_read_max_chunk = 0;
static size_t g_write_max_chunk = 0;
static int g_read_force_err = 0;
static int g_write_force_err = 0;
static int g_read_calls = 0;
static int g_write_calls = 0;
static int g_waitpid_calls = 0;

static void reset_io_mocks(void) {
    g_read_eintr_left = g_write_eintr_left = g_waitpid_eintr_left = 0;
    g_read_max_chunk = g_write_max_chunk = 0;
    g_read_force_err = g_write_force_err = 0;
    g_read_calls = g_write_calls = g_waitpid_calls = 0;
}

static ssize_t mock_read(int fd, void *buf, size_t count) {
    g_read_calls++;
    if (g_read_eintr_left > 0) {
        g_read_eintr_left--;
        errno = EINTR;
        return -1;
    }
    if (g_read_force_err) {
        errno = g_read_force_err;
        return -1;
    }
    if (g_read_max_chunk && count > g_read_max_chunk) count = g_read_max_chunk;
    return read(fd, buf, count);
}

static ssize_t mock_write(int fd, const void *buf, size_t count) {
    g_write_calls++;
    if (g_write_eintr_left > 0) {
        g_write_eintr_left--;
        errno = EINTR;
        return -1;
    }
    if (g_write_force_err) {
        errno = g_write_force_err;
        return -1;
    }
    if (g_write_max_chunk && count > g_write_max_chunk) count = g_write_max_chunk;
    return write(fd, buf, count);
}

static pid_t mock_waitpid(pid_t pid, int *status, int options) {
    g_waitpid_calls++;
    if (g_waitpid_eintr_left > 0) {
        g_waitpid_eintr_left--;
        errno = EINTR;
        return -1;
    }
    return waitpid(pid, status, options);
}

#define CHECK_EQ(a, b) do { \
    if ((a) != (b)) { \
        fprintf(stderr, "FAIL %s:%d: %s (%ld) != %s (%ld)\n", \
                __FILE__, __LINE__, #a, (long)(a), #b, (long)(b)); \
        return 1; \
    } \
} while (0)

int main(void) {
    unsigned char hbytes[128];
    memset(hbytes, 0x5A, sizeof(hbytes));

    /* 1. IPC child happy path */
    reset_state();
    CHECK_EQ(run_ipc_child_cuda("dev:0", hbytes), 0);
    CHECK_EQ(g_ipc_mem_buf[0], 0xBEEF7777u);
    CHECK_EQ(g_ipc_closes, 1);
    CHECK_EQ(g_ev_destroys, 1);
    CHECK_EQ(g_ctx_destroys, 1);
    CHECK_EQ(g_dlcloses, 1);

    /* 2. IPC child cleans up event + ctx when cuIpcOpenMemHandle_v2 fails */
    reset_state();
    g_fail_ipc_open = 700;
    CHECK_EQ(run_ipc_child_cuda("dev:0", hbytes), 1);
    CHECK_EQ(g_ipc_closes, 0);
    CHECK_EQ(g_ev_destroys, 1);
    CHECK_EQ(g_ctx_destroys, 1);

    /* 3. IPC child fails safely without NULL deref when optional symbols are missing */
    const char *missing_syms[] = {
        "cuMemcpyDtoH_v2", "cuMemsetD32_v2", "cuCtxSynchronize",
        "cuIpcCloseMemHandle", "cuEventDestroy_v2", "cuCtxDestroy_v2"
    };
    for (size_t i = 0; i < sizeof(missing_syms) / sizeof(missing_syms[0]); i++) {
        reset_state();
        g_missing_sym = missing_syms[i];
        CHECK_EQ(run_ipc_child_cuda("dev:0", hbytes), 1);
        CHECK_EQ(g_dlcloses, 1);
    }

    /* 4. IPC child teardown failure turns status from 0 to 1 while finishing cleanup */
    reset_state();
    g_fail_ipc_close = 700;
    CHECK_EQ(run_ipc_child_cuda("dev:0", hbytes), 1);
    CHECK_EQ(g_ev_destroys, 1);
    CHECK_EQ(g_ctx_destroys, 1);

    reset_state();
    g_fail_ev_destroy = 700;
    CHECK_EQ(run_ipc_child_cuda("dev:0", hbytes), 1);
    CHECK_EQ(g_ipc_closes, 1);
    CHECK_EQ(g_ctx_destroys, 1);

    reset_state();
    g_fail_ctx_destroy = 700;
    CHECK_EQ(run_ipc_child_cuda("dev:0", hbytes), 1);
    CHECK_EQ(g_ipc_closes, 1);
    CHECK_EQ(g_ev_destroys, 1);

    /* 5. IPC child returns 2 when event sync fails but mem IPC + teardown succeed */
    reset_state();
    g_fail_ipc_ev_sync = 600;
    CHECK_EQ(run_ipc_child_cuda("dev:0", hbytes), 2);
    CHECK_EQ(g_ipc_closes, 1);
    CHECK_EQ(g_ev_destroys, 1);
    CHECK_EQ(g_ctx_destroys, 1);

    /* 6. Independent child happy path */
    reset_state();
    CHECK_EQ(run_independent_cuda_child("dev:0"), 0);
    CHECK_EQ(g_mem_frees, 1);
    CHECK_EQ(g_ctx_destroys, 1);

    /* 7. Independent child cleans up on mid-lifecycle failure (cuMemsetD32_v2) */
    reset_state();
    g_fail_memset = 700;
    CHECK_EQ(run_independent_cuda_child("dev:0"), 15);
    CHECK_EQ(g_mem_frees, 1);
    CHECK_EQ(g_ctx_destroys, 1);

    /* 8. Independent child reports teardown failures (cuMemFree_v2=18, cuCtxDestroy_v2=19) */
    reset_state();
    g_fail_mem_free = 700;
    CHECK_EQ(run_independent_cuda_child("dev:0"), 18);
    CHECK_EQ(g_ctx_destroys, 1);

    reset_state();
    g_fail_ctx_destroy = 700;
    CHECK_EQ(run_independent_cuda_child("dev:0"), 19);
    CHECK_EQ(g_mem_frees, 1);

    /* 9. read_all/write_all handle forced short chunks, EINTR retries, EOF, and non-EINTR errors */
    int pfd[2];
    CHECK_EQ(pipe(pfd), 0);
    unsigned char out_buf[128], in_buf[128];
    for (int i = 0; i < 128; i++) out_buf[i] = (unsigned char)i;

    reset_io_mocks();
    g_write_eintr_left = 2;
    g_write_max_chunk = 17; /* ceil(128 / 17) = 8 writes + 2 EINTR = 10 calls */
    CHECK_EQ(write_all(pfd[1], out_buf, 128), 0);
    CHECK_EQ(g_write_calls, 10);

    g_read_eintr_left = 2;
    g_read_max_chunk = 13; /* ceil(128 / 13) = 10 reads + 2 EINTR = 12 calls */
    CHECK_EQ(read_all(pfd[0], in_buf, 128), 0);
    CHECK_EQ(g_read_calls, 12);
    CHECK_EQ(memcmp(out_buf, in_buf, 128), 0);

    reset_io_mocks();
    g_write_force_err = EIO;
    CHECK_EQ(write_all(pfd[1], out_buf, 16), -1);
    CHECK_EQ(g_write_calls, 1);

    reset_io_mocks();
    g_read_force_err = EIO;
    CHECK_EQ(read_all(pfd[0], in_buf, 16), -1);
    CHECK_EQ(g_read_calls, 1);

    reset_io_mocks();
    close(pfd[1]);
    CHECK_EQ(read_all(pfd[0], in_buf, 1), -1);
    close(pfd[0]);

    /* 10. waitpid_eintr retries across EINTR and preserves child exit status */
    reset_io_mocks();
    g_waitpid_eintr_left = 2;
    pid_t wp = fork();
    CHECK_EQ(wp >= 0, 1);
    if (wp == 0) _exit(42);
    int wst = 0;
    CHECK_EQ(waitpid_eintr(wp, &wst), wp);
    CHECK_EQ(WIFEXITED(wst), 1);
    CHECK_EQ(WEXITSTATUS(wst), 42);
    CHECK_EQ(g_waitpid_calls, 3);

    /* 11. Forked IPC + independent children: independent child closes inherited IPC pipe
     *     fds so closing parent p2c[1] delivers immediate EOF to IPC child without hanging. */
    reset_io_mocks();
    reset_state();
    int p2c[2], c2p[2];
    CHECK_EQ(pipe(p2c), 0);
    CHECK_EQ(pipe(c2p), 0);
    pid_t ipc_pid = fork();
    CHECK_EQ(ipc_pid >= 0, 1);
    if (ipc_pid == 0) {
        close(p2c[1]); close(c2p[0]);
        unsigned char child_hb[128];
        uint8_t status = 1;
        if (read_all(p2c[0], child_hb, 128) == 0) {
            status = run_ipc_child_cuda("dev:0", child_hb);
        }
        (void)write_all(c2p[1], &status, 1);
        close(p2c[0]); close(c2p[1]);
        _exit(status);
    }
    close(p2c[0]); close(c2p[1]);

    pid_t ind_pid = fork();
    CHECK_EQ(ind_pid >= 0, 1);
    if (ind_pid == 0) {
        close(p2c[1]); close(c2p[0]);
        int rc = run_independent_cuda_child("dev:0");
        /* Keep independent child briefly alive while parent closes p2c[1] to prove
         * closing inherited pipe ends prevents holding IPC child's stdin open. */
        usleep(50000);
        _exit(rc);
    }

    /* Close parent write end without sending handles: IPC child must see EOF immediately. */
    close(p2c[1]);
    uint8_t eof_st = 99;
    CHECK_EQ(read_all(c2p[0], &eof_st, 1), 0);
    CHECK_EQ(eof_st, 1);
    close(c2p[0]);
    int ipc_st = 0, ind_st = 0;
    CHECK_EQ(waitpid_eintr(ipc_pid, &ipc_st), ipc_pid);
    CHECK_EQ(WIFEXITED(ipc_st), 1);
    CHECK_EQ(WEXITSTATUS(ipc_st), eof_st);
    CHECK_EQ(waitpid_eintr(ind_pid, &ind_st), ind_pid);
    CHECK_EQ(WIFEXITED(ind_st), 1);
    CHECK_EQ(WEXITSTATUS(ind_st), 0);

    /* 12. Forked IPC child happy-path round-trip and exit-status match */
    reset_io_mocks();
    reset_state();
    CHECK_EQ(pipe(p2c), 0);
    CHECK_EQ(pipe(c2p), 0);
    ipc_pid = fork();
    CHECK_EQ(ipc_pid >= 0, 1);
    if (ipc_pid == 0) {
        close(p2c[1]); close(c2p[0]);
        unsigned char child_hb[128];
        uint8_t status = 1;
        if (read_all(p2c[0], child_hb, 128) == 0) {
            status = run_ipc_child_cuda("dev:0", child_hb);
        }
        (void)write_all(c2p[1], &status, 1);
        close(p2c[0]); close(c2p[1]);
        _exit(status);
    }
    close(p2c[0]); close(c2p[1]);
    CHECK_EQ(write_all(p2c[1], hbytes, 128), 0);
    uint8_t ok_st = 99;
    CHECK_EQ(read_all(c2p[0], &ok_st, 1), 0);
    CHECK_EQ(ok_st, 0);
    close(p2c[1]); close(c2p[0]);
    ipc_st = 0;
    CHECK_EQ(waitpid_eintr(ipc_pid, &ipc_st), ipc_pid);
    CHECK_EQ(WIFEXITED(ipc_st), 1);
    CHECK_EQ(WEXITSTATUS(ipc_st), ok_st);

    printf("ALL_OK\n");
    return 0;
}
"""


@unittest.skipUnless(shutil.which("cc"), "needs a C compiler")
class CudaParitySuiteIpcChildTests(unittest.TestCase):
    def test_suite_compiles_with_wshadow_werror(self) -> None:
        with tempfile.TemporaryDirectory(prefix="nvdriver-parity-shadow-") as tmp:
            out = Path(tmp) / "cuda_parity_suite"
            cc = os.environ.get("CC", "cc")
            res = subprocess.run(
                [cc, "-O2", "-Wall", "-Wextra", "-Wshadow", "-Werror",
                 "-I", str(ROOT / "tools"), str(SUITE), "-ldl", "-o", str(out)],
                capture_output=True,
                text=True,
                check=False,
                timeout=60,
            )
            self.assertEqual(res.returncode, 0, res.stderr)

    def test_ipc_and_independent_child_helpers(self) -> None:
        with tempfile.TemporaryDirectory(prefix="nvdriver-parity-ipc-") as tmp:
            src = Path(tmp) / "harness.c"
            exe = Path(tmp) / "harness"
            src.write_text(HARNESS_C.replace("SUITE_PATH", str(SUITE)), encoding="utf-8")
            cc = os.environ.get("CC", "cc")
            build = subprocess.run(
                [cc, "-O1", "-Wall", "-Wextra", "-Wno-unused-function",
                 "-I", str(ROOT / "tools"), str(src), "-ldl", "-o", str(exe)],
                capture_output=True,
                text=True,
                check=False,
                timeout=60,
            )
            self.assertEqual(build.returncode, 0, build.stderr)
            run = subprocess.run(
                [str(exe)],
                capture_output=True,
                text=True,
                check=False,
                timeout=30,
            )
            self.assertEqual(run.returncode, 0, run.stderr)
            self.assertEqual(run.stdout.strip(), "ALL_OK")


if __name__ == "__main__":
    unittest.main()
