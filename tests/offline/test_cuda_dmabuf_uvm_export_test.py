#!/usr/bin/env python3
"""Offline unit tests for tools/cuda_dmabuf_uvm_export_test.c."""

from __future__ import annotations

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "tools" / "cuda_dmabuf_uvm_export_test.c"

STUB_C = r"""
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

#include "nv_rs_dmabuf.h"

typedef int CUresult;
typedef int CUdevice;
typedef void *CUcontext;
typedef uint64_t CUdeviceptr;

static int env_int(const char *name) {
    const char *v = getenv(name);
    return (v && *v) ? atoi(v) : 0;
}

static size_t env_size(const char *name) {
    const char *v = getenv(name);
    return (v && *v) ? (size_t)strtoull(v, NULL, 10) : 0;
}

static int g_uvm_fd = -1;
static int g_rm_fd = -1;
static int g_mem_allocs = 0, g_mem_frees = 0;
static int g_ctx_creates = 0, g_ctx_destroys = 0;
static int g_vmm_creates = 0, g_vmm_releases = 0;
static int g_vmm_reserves = 0, g_vmm_frees = 0;
static int g_vmm_maps = 0, g_vmm_unmaps = 0;
static int g_dmabuf_opens = 0, g_dmabuf_closes = 0;
static int g_dmabuf_mmaps = 0, g_dmabuf_munmaps = 0;

typedef struct {
    uint8_t *buf;
    size_t size;
    int refcnt;
    int is_vmm;
    uint64_t reserved_va;
    int vmm_handle_live;
    int vmm_va_reserved;
    int vmm_mapped;
} Backing;

typedef struct {
    int fd;
    Backing *backing;
    size_t off;
    size_t len;
    int active;
} DmabufFd;

#define MAX_BACKINGS 16
#define MAX_DMABUFS 16
static Backing g_backings[MAX_BACKINGS];
static int g_n_backings = 0;
static DmabufFd g_dmabufs[MAX_DMABUFS];
static void *g_ro_page = NULL;

static Backing *find_backing(uint64_t va, uint64_t size, size_t *out_off) {
    for (int i = 0; i < g_n_backings; i++) {
        if (!g_backings[i].buf) continue;
        uint64_t base = (uint64_t)(uintptr_t)g_backings[i].buf;
        if (va >= base && va + size <= base + g_backings[i].size) {
            *out_off = (size_t)(va - base);
            return &g_backings[i];
        }
    }
    return NULL;
}

static DmabufFd *find_dmabuf(int fd) {
    for (int i = 0; i < MAX_DMABUFS; i++) {
        if (g_dmabufs[i].active && g_dmabufs[i].fd == fd) return &g_dmabufs[i];
    }
    return NULL;
}

static void backing_put(Backing *b) {
    if (!b) return;
    b->refcnt--;
    if (b->refcnt <= 0 && b->buf) {
        free(b->buf);
        b->buf = NULL;
    }
}

extern void *__real_dlopen(const char *path, int flags);
void *__wrap_dlopen(const char *path, int flags) {
    if (path && strstr(path, "libcuda")) {
        return __real_dlopen(NULL, RTLD_NOW);
    }
    return __real_dlopen(path, flags);
}

extern ssize_t __real_readlink(const char *path, char *buf, size_t bufsiz);
ssize_t __wrap_readlink(const char *path, char *buf, size_t bufsiz) {
    if (path && strncmp(path, "/proc/self/fd/", 14) == 0) {
        int fd = atoi(path + 14);
        if (fd >= 0 && fd == g_uvm_fd) {
            const char *s = "/dev/nvidia-uvm";
            size_t n = strlen(s);
            if (n > bufsiz) n = bufsiz;
            memcpy(buf, s, n);
            return (ssize_t)n;
        }
        if (fd >= 0 && fd == g_rm_fd) {
            const char *s = "/dev/nvidiactl";
            size_t n = strlen(s);
            if (n > bufsiz) n = bufsiz;
            memcpy(buf, s, n);
            return (ssize_t)n;
        }
    }
    return __real_readlink(path, buf, bufsiz);
}

extern int __real_fstat(int fd, struct stat *st);
int __wrap_fstat(int fd, struct stat *st) {
    int r = __real_fstat(fd, st);
    if (r == 0 && (fd == g_uvm_fd || fd == g_rm_fd)) {
        st->st_mode = (st->st_mode & ~S_IFMT) | S_IFCHR;
    }
    return r;
}

extern int __real_mprotect(void *addr, size_t len, int prot);
int __wrap_mprotect(void *addr, size_t len, int prot) {
    if (env_int("FAIL_MPROTECT")) {
        errno = EACCES;
        return -1;
    }
    if (prot == PROT_READ) g_ro_page = addr;
    return __real_mprotect(addr, len, prot);
}

extern int __real_ioctl(int fd, unsigned long req, ...);
int __wrap_ioctl(int fd, unsigned long req, ...) {
    va_list ap;
    va_start(ap, req);
    void *arg = va_arg(ap, void *);
    va_end(ap);

    if (fd == g_uvm_fd && req == NV_RS_UVM_EXPORT_DMABUF) {
        if (g_ro_page && arg == g_ro_page) {
            errno = EFAULT;
            return -1;
        }
        struct nv_rs_uvm_export_dmabuf_params *p = (struct nv_rs_uvm_export_dmabuf_params *)arg;
        if (env_int("FAIL_EXPORT_ALL")) {
            p->status = 0x1e;
            p->fd = -1;
            return 0;
        }
        if ((p->va & 0xfffu) != 0 || (p->size & 0xfffu) != 0 || p->size == 0) {
            p->status = 0x1f;
            p->fd = -1;
            return 0;
        }
        size_t off = 0;
        Backing *b = find_backing(p->va, p->size, &off);
        if (!b || (b->is_vmm && env_int("FAIL_EXPORT_VMM"))) {
            p->status = 0x1e;
            p->fd = -1;
            return 0;
        }
        int dfd = dup(0);
        if (dfd < 0) {
            p->status = 0x1f;
            p->fd = -1;
            return 0;
        }
        for (int i = 0; i < MAX_DMABUFS; i++) {
            if (!g_dmabufs[i].active) {
                g_dmabufs[i].active = 1;
                g_dmabufs[i].fd = dfd;
                g_dmabufs[i].backing = b;
                g_dmabufs[i].off = off;
                g_dmabufs[i].len = (size_t)p->size;
                b->refcnt++;
                g_dmabuf_opens++;
                p->fd = dfd;
                p->status = 0;
                return 0;
            }
        }
        close(dfd);
        p->status = 0x1f;
        p->fd = -1;
        return 0;
    }
    return __real_ioctl(fd, req, arg);
}

extern off_t __real_lseek(int fd, off_t offset, int whence);
off_t __wrap_lseek(int fd, off_t offset, int whence) {
    DmabufFd *d = find_dmabuf(fd);
    if (d) {
        if (whence == SEEK_END) return (off_t)d->len;
        if (whence == SEEK_SET) return offset;
    }
    return __real_lseek(fd, offset, whence);
}

extern void *__real_mmap(void *addr, size_t len, int prot, int flags, int fd, off_t off);
void *__wrap_mmap(void *addr, size_t len, int prot, int flags, int fd, off_t off) {
    DmabufFd *d = find_dmabuf(fd);
    if (d) {
        if ((flags & MAP_PRIVATE) != 0) {
            errno = EINVAL;
            return MAP_FAILED;
        }
        if (d->backing->is_vmm && env_int("FAIL_VMM_MMAP")) {
            errno = ENOMEM;
            return MAP_FAILED;
        }
        g_dmabuf_mmaps++;
        return d->backing->buf + d->off;
    }
    return __real_mmap(addr, len, prot, flags, fd, off);
}

extern int __real_munmap(void *addr, size_t len);
int __wrap_munmap(void *addr, size_t len) {
    for (int i = 0; i < g_n_backings; i++) {
        if (g_backings[i].buf && addr >= (void *)g_backings[i].buf &&
            addr < (void *)(g_backings[i].buf + g_backings[i].size)) {
            g_dmabuf_munmaps++;
            return 0;
        }
    }
    if (addr == g_ro_page) g_ro_page = NULL;
    return __real_munmap(addr, len);
}

extern int __real_close(int fd);
int __wrap_close(int fd) {
    DmabufFd *d = find_dmabuf(fd);
    if (d) {
        d->active = 0;
        g_dmabuf_closes++;
        backing_put(d->backing);
    }
    return __real_close(fd);
}

extern void *__real_malloc(size_t size);
void *__wrap_malloc(size_t size) {
    size_t fail_sz = env_size("FAIL_MALLOC_SIZE");
    if (fail_sz && size == fail_sz) {
        errno = ENOMEM;
        return NULL;
    }
    return __real_malloc(size);
}

CUresult cuInit(unsigned int flags) {
    (void)flags;
    g_uvm_fd = dup(0);
    g_rm_fd = dup(0);
    return 0;
}
CUresult cuDeviceGet(CUdevice *d, int ord) { *d = ord; return 0; }
CUresult cuCtxCreate_v2(CUcontext *ctx, unsigned int flags, CUdevice dev) {
    (void)flags; (void)dev;
    g_ctx_creates++;
    *ctx = (CUcontext)(uintptr_t)0x100;
    return 0;
}
CUresult cuCtxDestroy_v2(CUcontext ctx) {
    (void)ctx;
    g_ctx_destroys++;
    if (g_uvm_fd >= 0) { __real_close(g_uvm_fd); g_uvm_fd = -1; }
    if (g_rm_fd >= 0) { __real_close(g_rm_fd); g_rm_fd = -1; }
    return 0;
}
CUresult cuCtxSynchronize(void) { return 0; }

CUresult cuMemAlloc_v2(CUdeviceptr *dptr, size_t bytes) {
    if (g_n_backings >= MAX_BACKINGS) return 2;
    void *p = NULL;
    if (posix_memalign(&p, 4096, bytes) != 0) return 2;
    memset(p, 0, bytes);
    Backing *b = &g_backings[g_n_backings++];
    b->buf = p;
    b->size = bytes;
    b->refcnt = 1;
    b->is_vmm = 0;
    g_mem_allocs++;
    *dptr = (CUdeviceptr)(uintptr_t)p;
    return 0;
}
CUresult cuMemFree_v2(CUdeviceptr dptr) {
    size_t off = 0;
    Backing *b = find_backing(dptr, 1, &off);
    g_mem_frees++;
    if (b) backing_put(b);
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

CUresult cuMemGetAllocationGranularity(size_t *gran, const void *prop, int opt) {
    (void)prop; (void)opt;
    *gran = env_int("ZERO_GRAN") ? 0u : (1024u * 1024u);
    return 0;
}
CUresult cuMemCreate(uint64_t *h, size_t size, const void *prop, unsigned long long flags) {
    (void)prop; (void)flags;
    if (g_n_backings >= MAX_BACKINGS) return 2;
    void *p = NULL;
    if (posix_memalign(&p, 4096, size) != 0) return 2;
    memset(p, 0, size);
    int idx = g_n_backings++;
    g_backings[idx].buf = p;
    g_backings[idx].size = size;
    g_backings[idx].refcnt = 1;
    g_backings[idx].is_vmm = 1;
    g_backings[idx].reserved_va = 0;
    g_backings[idx].vmm_handle_live = 1;
    g_backings[idx].vmm_va_reserved = 0;
    g_backings[idx].vmm_mapped = 0;
    g_vmm_creates++;
    *h = (uint64_t)(idx + 1);
    return 0;
}
CUresult cuMemAddressReserve(CUdeviceptr *va, size_t size, size_t align, CUdeviceptr addr, unsigned long long flags) {
    (void)align; (void)addr; (void)flags;
    if (g_n_backings <= 0) return 1;
    Backing *b = &g_backings[g_n_backings - 1];
    if (!b->is_vmm || b->size != size || b->vmm_va_reserved) return 1;
    b->reserved_va = (uint64_t)(uintptr_t)b->buf;
    b->vmm_va_reserved = 1;
    g_vmm_reserves++;
    *va = (CUdeviceptr)b->reserved_va;
    return 0;
}
CUresult cuMemMap(CUdeviceptr va, size_t size, size_t off, uint64_t h, unsigned long long flags) {
    (void)off; (void)flags;
    if (h == 0 || h > (uint64_t)g_n_backings) return 1;
    Backing *b = &g_backings[(int)(h - 1)];
    if (!b->is_vmm || !b->vmm_handle_live || !b->vmm_va_reserved || b->vmm_mapped) return 1;
    if (b->reserved_va != (uint64_t)va || b->size != size) return 1;
    b->vmm_mapped = 1;
    g_vmm_maps++;
    return 0;
}
CUresult cuMemSetAccess(CUdeviceptr va, size_t size, const void *desc, size_t count) {
    (void)va; (void)size; (void)desc; (void)count;
    return 0;
}
CUresult cuMemUnmap(CUdeviceptr va, size_t size) {
    for (int i = 0; i < g_n_backings; i++) {
        Backing *b = &g_backings[i];
        if (b->is_vmm && b->vmm_mapped && b->reserved_va == (uint64_t)va && b->size == size) {
            b->vmm_mapped = 0;
            g_vmm_unmaps++;
            return 0;
        }
    }
    return 1;
}
CUresult cuMemRelease(uint64_t h) {
    if (h == 0 || h > (uint64_t)g_n_backings) return 1;
    Backing *b = &g_backings[(int)(h - 1)];
    if (!b->is_vmm || !b->vmm_handle_live) return 1;
    b->vmm_handle_live = 0;
    g_vmm_releases++;
    backing_put(b);
    return 0;
}
CUresult cuMemAddressFree(CUdeviceptr va, size_t size) {
    for (int i = 0; i < g_n_backings; i++) {
        Backing *b = &g_backings[i];
        if (b->is_vmm && b->vmm_va_reserved && !b->vmm_mapped &&
            b->reserved_va == (uint64_t)va && b->size == size) {
            b->vmm_va_reserved = 0;
            b->reserved_va = 0;
            g_vmm_frees++;
            return 0;
        }
    }
    return 1;
}

__attribute__((destructor))
static void dump_counters(void) {
    fprintf(stderr,
            "STUB_COUNTERS mem=%d/%d ctx=%d/%d vmm_h=%d/%d vmm_va=%d/%d vmm_map=%d/%d dmabuf_fd=%d/%d dmabuf_map=%d/%d\n",
            g_mem_allocs, g_mem_frees, g_ctx_creates, g_ctx_destroys,
            g_vmm_creates, g_vmm_releases, g_vmm_reserves, g_vmm_frees,
            g_vmm_maps, g_vmm_unmaps, g_dmabuf_opens, g_dmabuf_closes,
            g_dmabuf_mmaps, g_dmabuf_munmaps);
}
"""


def _build_probe(tmpdir: Path) -> Path:
    stub = tmpdir / "stub.c"
    exe = tmpdir / "cuda_dmabuf_uvm_export_test"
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
            "-I",
            str(ROOT / "tools"),
            "-Wl,--wrap=dlopen",
            "-Wl,--wrap=readlink",
            "-Wl,--wrap=fstat",
            "-Wl,--wrap=ioctl",
            "-Wl,--wrap=mmap",
            "-Wl,--wrap=munmap",
            "-Wl,--wrap=mprotect",
            "-Wl,--wrap=lseek",
            "-Wl,--wrap=close",
            "-Wl,--wrap=malloc",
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
class CudaDmabufUvmExportTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls._tmpdir = tempfile.TemporaryDirectory(prefix="nvdriver-dmabuf-test-")
        cls.addClassCleanup(cls._tmpdir.cleanup)
        cls.exe = _build_probe(Path(cls._tmpdir.name))

    def _run(self, extra_env=None):
        env = dict(os.environ)
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            [str(self.exe), "libcuda.so.1"],
            capture_output=True,
            text=True,
            env=env,
            check=False,
            timeout=30,
        )

    def _assert_balanced(self, stderr: str):
        for line in stderr.splitlines():
            if line.startswith("STUB_COUNTERS "):
                fields = dict(item.split("=", 1) for item in line.split()[1:])
                for k, v in fields.items():
                    created, destroyed = v.split("/")
                    self.assertEqual(created, destroyed, f"leaked {k}: {line}")
                return fields
        self.fail(f"missing STUB_COUNTERS in stderr: {stderr!r}")

    def test_full_7_step_dmabuf_export_passes_and_frees_all_resources(self) -> None:
        res = self._run()
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertIn("RESULT: PASS (0 failed)", res.stdout)
        f = self._assert_balanced(res.stderr)
        self.assertEqual(f["vmm_h"], "2/2")
        self.assertEqual(f["dmabuf_fd"], "4/4")
        self.assertEqual(f["dmabuf_map"], "3/3")

    def test_early_export_failure_still_frees_cuda_mem_and_ctx(self) -> None:
        res = self._run({"FAIL_EXPORT_ALL": "1"})
        self.assertEqual(res.returncode, 1)
        self.assertIn("RESULT: FAIL (1)", res.stdout)
        f = self._assert_balanced(res.stderr)
        self.assertEqual(f["mem"], "1/1")
        self.assertEqual(f["ctx"], "1/1")

    def test_zero_granularity_fails_cleanly_without_div_zero(self) -> None:
        res = self._run({"ZERO_GRAN": "1"})
        self.assertEqual(res.returncode, 1)
        self.assertIn("FAIL: cuMemGetAllocationGranularity non-zero", res.stdout)
        self._assert_balanced(res.stderr)

    def test_step7_vmm_export_failure_still_releases_vmm_allocation(self) -> None:
        res = self._run({"FAIL_EXPORT_VMM": "1"})
        self.assertEqual(res.returncode, 1)
        self.assertIn("FAIL: mmap of a cuMemMap export", res.stdout)
        f = self._assert_balanced(res.stderr)
        self.assertEqual(f["vmm_h"], "1/1")
        self.assertEqual(f["vmm_va"], "1/1")
        self.assertEqual(f["vmm_map"], "1/1")
        self.assertEqual(f["dmabuf_fd"], "3/3")
        self.assertEqual(f["dmabuf_map"], "2/2")

    def test_step7_vmm_mmap_failure_closes_exported_fd_and_releases_vmm(self) -> None:
        res = self._run({"FAIL_VMM_MMAP": "1"})
        self.assertEqual(res.returncode, 1)
        self.assertIn("FAIL: mmap of a cuMemMap export", res.stdout)
        f = self._assert_balanced(res.stderr)
        self.assertEqual(f["vmm_h"], "1/1")
        self.assertEqual(f["vmm_va"], "1/1")
        self.assertEqual(f["vmm_map"], "1/1")
        self.assertEqual(f["dmabuf_fd"], "4/4")
        self.assertEqual(f["dmabuf_map"], "2/2")

    def test_step7_vmm_malloc_failure_unmaps_closes_exported_fd_and_releases_vmm(self) -> None:
        res = self._run({"FAIL_MALLOC_SIZE": str(1024 * 1024)})
        self.assertEqual(res.returncode, 1)
        self.assertIn("FAIL: mmap of a cuMemMap export", res.stdout)
        f = self._assert_balanced(res.stderr)
        self.assertEqual(f["vmm_h"], "1/1")
        self.assertEqual(f["vmm_va"], "1/1")
        self.assertEqual(f["vmm_map"], "1/1")
        self.assertEqual(f["dmabuf_fd"], "4/4")
        self.assertEqual(f["dmabuf_map"], "3/3")

    def test_mprotect_failure_fails_lost_reply_subtest(self) -> None:
        res = self._run({"FAIL_MPROTECT": "1"})
        self.assertEqual(res.returncode, 1)
        self.assertIn("FAIL: a reply that cannot be copied back leaves no fd - mprotect:", res.stdout)
        self._assert_balanced(res.stderr)


if __name__ == "__main__":
    unittest.main()
