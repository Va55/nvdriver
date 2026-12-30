// SPDX-License-Identifier: MIT
/*
 * Live test of nvidia_rs's dma-buf export by CUDA device pointer (tools/nv_rs_dmabuf.h), which bypasses
 * libcuda's DMA_BUF_SUPPORTED gate.
 *
 *   1. cuMemAlloc 4 MiB, fill pattern A with cuMemcpyHtoD
 *   2. export the whole allocation (mmap allowed); fd size == 4 MiB
 *   3. mmap the dma-buf: it must read pattern A (proves the fd is that VRAM)
 *   4. write pattern B through the mmap; cuMemcpyDtoH must read pattern B
 *   5. export a 1 MiB sub-range at +1 MiB; its mmap must match the same bytes
 *   6. an unmapped GPU address and an unaligned size must be refused, and so must a MAP_PRIVATE mmap; an export
 *      whose reply cannot be copied back (the ioctl argument on a read-only page) fails with EFAULT and leaves
 *      no fd behind
 *   7. the dma-buf keeps its memory: a cuMemCreate/cuMemMap allocation is exported and mmap()ed, then
 *      unmapped and released (an RM free). The old mapping must still read what was written, and a new
 *      allocation of the same size must not get that VRAM: writes through the old mapping must not show
 *      up in it
 *
 * A 60 s watchdog fails the run (exit 124) if a CUDA call or the export ioctl stalls.
 *
 * Build: gcc -O2 -Wall -Wextra -o target/cuda_dmabuf_uvm_export_test tools/cuda_dmabuf_uvm_export_test.c -ldl
 * Run:   cuda_dmabuf_uvm_export_test /path/to/libcuda.so.1
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <dirent.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <unistd.h>

#include "nv_rs_dmabuf.h"

typedef int CUresult;
typedef int CUdevice;
typedef void *CUcontext;
typedef uint64_t CUdeviceptr;

static CUresult (*p_cuInit)(unsigned);
static CUresult (*p_cuDeviceGet)(CUdevice *, int);
static CUresult (*p_cuCtxCreate_v2)(CUcontext *, unsigned, CUdevice);
static CUresult (*p_cuCtxSynchronize)(void);
static CUresult (*p_cuMemAlloc_v2)(CUdeviceptr *, size_t);
static CUresult (*p_cuMemFree_v2)(CUdeviceptr);
static CUresult (*p_cuMemcpyHtoD_v2)(CUdeviceptr, const void *, size_t);
static CUresult (*p_cuMemcpyDtoH_v2)(void *, CUdeviceptr, size_t);
static CUresult (*p_cuCtxDestroy_v2)(CUcontext);

/* cuMem* VMM: releasing the handle is always an RM free (no CUDA pool in between) */
typedef struct { int type; int id; } CUmemLocation;
typedef struct {
    int type;
    int requestedHandleTypes;
    CUmemLocation location;
    void *win32HandleMetaData;
    struct { unsigned char compressionType, gpuDirectRDMACapable; unsigned short usage; unsigned char reserved[4]; } allocFlags;
} CUmemAllocationProp;
typedef struct { CUmemLocation location; int flags; } CUmemAccessDesc;
static CUresult (*p_cuMemGetAllocationGranularity)(size_t *, const CUmemAllocationProp *, int);
static CUresult (*p_cuMemCreate)(uint64_t *, size_t, const CUmemAllocationProp *, unsigned long long);
static CUresult (*p_cuMemAddressReserve)(CUdeviceptr *, size_t, size_t, CUdeviceptr, unsigned long long);
static CUresult (*p_cuMemMap)(CUdeviceptr, size_t, size_t, uint64_t, unsigned long long);
static CUresult (*p_cuMemSetAccess)(CUdeviceptr, size_t, const CUmemAccessDesc *, size_t);
static CUresult (*p_cuMemUnmap)(CUdeviceptr, size_t);
static CUresult (*p_cuMemRelease)(uint64_t);
static CUresult (*p_cuMemAddressFree)(CUdeviceptr, size_t);

static sigjmp_buf fault_jmp;
static void on_fault(int sig)
{
    siglongjmp(fault_jmp, sig);
}

/* 0 when reading the byte faulted with SIGBUS/SIGSEGV, 1 when it read fine */
static int readable(volatile const uint8_t *p, uint8_t *out)
{
    struct sigaction sa = { .sa_handler = on_fault }, old_bus, old_segv;
    int sig, ok;

    sigemptyset(&sa.sa_mask);
    sigaction(SIGBUS, &sa, &old_bus);
    sigaction(SIGSEGV, &sa, &old_segv);
    sig = sigsetjmp(fault_jmp, 1);
    if (sig == 0) {
        *out = *p;
        ok = 1;
    } else {
        ok = 0;
    }
    sigaction(SIGBUS, &old_bus, NULL);
    sigaction(SIGSEGV, &old_segv, NULL);
    return ok;
}

#define WATCHDOG_SECS 60

static void on_alarm(int sig)
{
    static const char msg[] = "RESULT: FAIL (watchdog timeout)\n";
    ssize_t unused = write(STDOUT_FILENO, msg, sizeof(msg) - 1);

    (void)sig;
    (void)unused;
    _exit(124);
}

#define SZ (4u << 20)
#define SUB_OFF (1u << 20)
#define SUB_SZ (1u << 20)

#define LOAD(lib, n) do { p_##n = dlsym(lib, #n); if (!p_##n) { fprintf(stderr, "dlsym %s\n", #n); return 1; } } while (0)
#define CK(e) do { CUresult r_ = (e); if (r_) { fprintf(stderr, "FAIL: %s -> CUresult=%d\n", #e, r_); return 1; } } while (0)

static int fails;
static void result(const char *name, int ok, const char *detail)
{
    printf("%s: %s%s%s\n", ok ? "PASS" : "FAIL", name, detail ? " - " : "", detail ? detail : "");
    if (!ok)
        fails++;
}

static int count_fds(void)
{
    DIR *d = opendir("/proc/self/fd");
    struct dirent *e;
    int n = 0;

    if (!d)
        return -1;
    while ((e = readdir(d)) != NULL)
        n += e->d_name[0] >= '0' && e->d_name[0] <= '9';
    closedir(d);
    return n - 1; /* the directory's own fd */
}

/* The export of [va, va + size) with its ioctl argument on a read-only page: the driver reads the request
 * but cannot write the reply. Uses the UVM/RM fd pair that exports it normally. Returns 1 if that call failed
 * with EFAULT and the process has as many fds as before it, 0 otherwise (detail in msg). */
static int lost_reply_leaves_no_fd(uint64_t va, uint64_t size, char *msg, size_t len)
{
    static const char *const uvm_names[] = { "nvidia-uvm", "nvidia-rs-uvm", NULL };
    static const char *const rm_names[] = { "nvidiactl", "nvidia-rs-rmapi-ctl", NULL };
    int uvm[NV_RS_DMABUF_MAX_FDS], rm[NV_RS_DMABUF_MAX_FDS];
    int n_uvm = nv_rs_dmabuf_find_fds(uvm_names, uvm, NV_RS_DMABUF_MAX_FDS);
    int n_rm = nv_rs_dmabuf_find_fds(rm_names, rm, NV_RS_DMABUF_MAX_FDS);
    long page = sysconf(_SC_PAGESIZE);
    int i, j;

    if (page <= 0) {
        snprintf(msg, len, "sysconf(_SC_PAGESIZE) failed");
        return 0;
    }

    for (i = 0; i < n_uvm; i++) {
        for (j = 0; j < n_rm; j++) {
            struct nv_rs_uvm_export_dmabuf_params p = { .va = va, .size = size, .fd = -1, .rm_fd = rm[j] };
            struct nv_rs_uvm_export_dmabuf_params *ro;
            int before, after, rc, err;

            if (ioctl(uvm[i], NV_RS_UVM_EXPORT_DMABUF, &p) != 0)
                break;
            if (p.status != 0 || p.fd < 0)
                continue;
            close(p.fd);
            ro = mmap(NULL, (size_t)page, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            if (ro == MAP_FAILED) {
                snprintf(msg, len, "mmap: %s", strerror(errno));
                return 0;
            }
            p.fd = -1;
            *ro = p;
            if (mprotect(ro, (size_t)page, PROT_READ) != 0) {
                err = errno;
                munmap(ro, (size_t)page);
                snprintf(msg, len, "mprotect: %s", strerror(err));
                return 0;
            }
            before = count_fds();
            rc = ioctl(uvm[i], NV_RS_UVM_EXPORT_DMABUF, ro);
            err = errno;
            after = count_fds();
            munmap(ro, (size_t)page);
            snprintf(msg, len, "ioctl %d (%s), fds %d -> %d", rc, rc ? strerror(err) : "ok", before, after);
            return rc == -1 && err == EFAULT && before == after;
        }
    }
    snprintf(msg, len, "no UVM/RM fd pair exports it");
    return 0;
}

static size_t first_diff(const uint8_t *a, const uint8_t *b, size_t n)
{
    for (size_t i = 0; i < n; i++)
        if (a[i] != b[i])
            return i;
    return n;
}

int main(int argc, char **argv)
{
    const char *libpath = argc > 1 ? argv[1] : "libcuda.so.1";
    void *lib = dlopen(libpath, RTLD_NOW);
    CUdevice dev;
    CUcontext ctx;
    CUdeviceptr d = 0;
    uint8_t *a = malloc(SZ), *b = malloc(SZ), *back = malloc(SZ);
    uint32_t st = 0;
    char msg[256];
    int fd, fd2;

    struct sigaction alarm_sa;
    memset(&alarm_sa, 0, sizeof(alarm_sa));
    alarm_sa.sa_handler = on_alarm;
    sigemptyset(&alarm_sa.sa_mask);
    sigaction(SIGALRM, &alarm_sa, NULL);
    alarm(WATCHDOG_SECS);
    if (!lib) {
        fprintf(stderr, "dlopen %s: %s\n", libpath, dlerror());
        free(a); free(b); free(back);
        return 1;
    }
    if (!a || !b || !back) {
        free(a); free(b); free(back);
        dlclose(lib);
        return 1;
    }
    LOAD(lib, cuInit); LOAD(lib, cuDeviceGet); LOAD(lib, cuCtxCreate_v2); LOAD(lib, cuCtxSynchronize);
    LOAD(lib, cuMemAlloc_v2); LOAD(lib, cuMemFree_v2); LOAD(lib, cuMemcpyHtoD_v2); LOAD(lib, cuMemcpyDtoH_v2);
    LOAD(lib, cuCtxDestroy_v2);
    LOAD(lib, cuMemGetAllocationGranularity); LOAD(lib, cuMemCreate); LOAD(lib, cuMemAddressReserve);
    LOAD(lib, cuMemMap); LOAD(lib, cuMemSetAccess); LOAD(lib, cuMemUnmap); LOAD(lib, cuMemRelease);
    LOAD(lib, cuMemAddressFree);

    CK(p_cuInit(0));
    CK(p_cuDeviceGet(&dev, 0));
    CK(p_cuCtxCreate_v2(&ctx, 0, dev));
    CK(p_cuMemAlloc_v2(&d, SZ));
    printf("cuMemAlloc: 0x%llx (%u bytes)\n", (unsigned long long)d, SZ);
    for (size_t i = 0; i < SZ; i++) {
        a[i] = (uint8_t)(i * 7 + 1 + (i >> 12));
        b[i] = (uint8_t)~(i * 13 + 5 + (i >> 9));
    }
    CK(p_cuMemcpyHtoD_v2(d, a, SZ));
    CK(p_cuCtxSynchronize());

    /* 2. export */
    fd = nv_rs_export_dmabuf(d, SZ, NV_RS_DMABUF_ALLOW_MMAP, &st);
    snprintf(msg, sizeof(msg), "fd=%d status=0x%x errno=%d", fd, st, fd < 0 ? errno : 0);
    result("export whole allocation", fd >= 0, msg);
    if (fd < 0) {
        (void)p_cuMemFree_v2(d);
        (void)p_cuCtxDestroy_v2(ctx);
        free(a); free(b); free(back);
        dlclose(lib);
        printf("RESULT: FAIL (%d)\n", fails);
        return 1;
    }
    {
        off_t end = lseek(fd, 0, SEEK_END);
        snprintf(msg, sizeof(msg), "lseek(SEEK_END)=%lld", (long long)end);
        result("dma-buf size", end == (off_t)SZ, msg);
        lseek(fd, 0, SEEK_SET);
    }

    /* 3. read through the dma-buf */
    {
        uint8_t *m = mmap(NULL, SZ, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if (m == MAP_FAILED) {
            snprintf(msg, sizeof(msg), "mmap errno=%d (%s)", errno, strerror(errno));
            result("mmap dma-buf", 0, msg);
        } else {
            size_t at;
            memcpy(back, m, SZ);
            at = first_diff(back, a, SZ);
            snprintf(msg, sizeof(msg), at == SZ ? "4 MiB match" : "first diff at 0x%zx: got %02x want %02x",
                     at, at < SZ ? back[at] : 0, at < SZ ? a[at] : 0);
            result("dma-buf reads what CUDA wrote", at == SZ, msg);

            /* 4. write through the dma-buf, read back with CUDA */
            memcpy(m, b, SZ);
            __sync_synchronize(); /* a locked instruction: drains the write-combining buffers on x86 */
            CK(p_cuCtxSynchronize());
            CK(p_cuMemcpyDtoH_v2(back, d, SZ));
            at = first_diff(back, b, SZ);
            snprintf(msg, sizeof(msg), at == SZ ? "4 MiB match" : "first diff at 0x%zx: got %02x want %02x",
                     at, at < SZ ? back[at] : 0, at < SZ ? b[at] : 0);
            result("CUDA reads what the dma-buf wrote", at == SZ, msg);
            munmap(m, SZ);
        }
    }

    /* 5. sub-range */
    fd2 = nv_rs_export_dmabuf(d + SUB_OFF, SUB_SZ, NV_RS_DMABUF_ALLOW_MMAP, &st);
    snprintf(msg, sizeof(msg), "fd=%d status=0x%x", fd2, st);
    result("export 1 MiB sub-range at +1 MiB", fd2 >= 0, msg);
    if (fd2 >= 0) {
        uint8_t *m = mmap(NULL, SUB_SZ, PROT_READ, MAP_SHARED, fd2, 0);
        if (m == MAP_FAILED) {
            result("mmap sub-range", 0, strerror(errno));
        } else {
            size_t at = first_diff(m, b + SUB_OFF, SUB_SZ);
            snprintf(msg, sizeof(msg), at == SUB_SZ ? "1 MiB match" : "first diff at +0x%zx", at);
            result("sub-range is the right VRAM", at == SUB_SZ, msg);
            munmap(m, SUB_SZ);
        }
        close(fd2);
    }

    /* 6. refusals */
    /* (not d + SZ: CUDA may sub-allocate from a larger RM allocation, so that can be mapped too) */
    fd2 = nv_rs_export_dmabuf(0x10000, 0x1000, 0, &st);
    snprintf(msg, sizeof(msg), "fd=%d status=0x%x", fd2, st);
    result("unmapped GPU address refused", fd2 < 0, msg);
    if (fd2 >= 0) close(fd2);
    fd2 = nv_rs_export_dmabuf(d, 100, 0, &st);
    snprintf(msg, sizeof(msg), "fd=%d status=0x%x", fd2, st);
    result("unaligned size refused", fd2 < 0, msg);
    if (fd2 >= 0) close(fd2);
    {
        /* a private (COW) mapping of a PFN-mapped dma-buf must be refused, not faulted in */
        void *pm = mmap(NULL, SUB_SZ, PROT_READ, MAP_PRIVATE, fd, 0);
        snprintf(msg, sizeof(msg), "%s", pm == MAP_FAILED ? strerror(errno) : "mapped");
        result("MAP_PRIVATE mmap refused", pm == MAP_FAILED && errno == EINVAL, msg);
        if (pm != MAP_FAILED)
            munmap(pm, SUB_SZ);
    }
    {
        int ok = lost_reply_leaves_no_fd(d, SZ, msg, sizeof(msg));
        result("a reply that cannot be copied back leaves no fd", ok, msg);
    }

    /* 7. the dma-buf keeps its memory after the RM free */
    {
        CUmemAllocationProp prop = { .type = 1 /* PINNED */, .location = { 1 /* DEVICE */, dev } };
        CUmemAccessDesc acc = { .location = { 1, dev }, .flags = 3 /* PROT_READWRITE */ };
        size_t gran = 0, vsz, i;
        uint64_t h = 0, h2 = 0;
        CUdeviceptr va = 0, va2 = 0;
        uint8_t *m, *fresh, v = 0;
        int vfd;

        CK(p_cuMemGetAllocationGranularity(&gran, &prop, 0));
        if (gran == 0) {
            result("cuMemGetAllocationGranularity non-zero", 0, "granularity=0");
        } else {
            vsz = (SUB_SZ + gran - 1) / gran * gran;
            CK(p_cuMemCreate(&h, vsz, &prop, 0));
            CK(p_cuMemAddressReserve(&va, vsz, 0, 0, 0));
            CK(p_cuMemMap(va, vsz, 0, h, 0));
            CK(p_cuMemSetAccess(va, vsz, &acc, 1));
            vfd = nv_rs_export_dmabuf(va, vsz, NV_RS_DMABUF_ALLOW_MMAP, &st);
            m = vfd >= 0 ? mmap(NULL, vsz, PROT_READ | PROT_WRITE, MAP_SHARED, vfd, 0) : MAP_FAILED;
            fresh = malloc(vsz);
            if (m == MAP_FAILED || !fresh) {
                snprintf(msg, sizeof(msg), "export fd=%d status=0x%x, mmap %s", vfd, st, strerror(errno));
                result("mmap of a cuMemMap export", 0, msg);
                if (m != MAP_FAILED)
                    munmap(m, vsz);
                {
                    CUresult rc;
                    if ((rc = p_cuMemUnmap(va, vsz)) != 0) {
                        snprintf(msg, sizeof(msg), "cuMemUnmap failed: %d", rc);
                        result("cleanup cuMemUnmap", 0, msg);
                    }
                    if ((rc = p_cuMemRelease(h)) != 0) {
                        snprintf(msg, sizeof(msg), "cuMemRelease failed: %d", rc);
                        result("cleanup cuMemRelease", 0, msg);
                    }
                    if ((rc = p_cuMemAddressFree(va, vsz)) != 0) {
                        snprintf(msg, sizeof(msg), "cuMemAddressFree failed: %d", rc);
                        result("cleanup cuMemAddressFree", 0, msg);
                    }
                }
            } else {
                int before, after, untouched = 1;

                m[0] = 0x3c;
                __sync_synchronize();
                before = readable(m, &v) && v == 0x3c;
                CK(p_cuMemUnmap(va, vsz));
                CK(p_cuMemRelease(h));
                CK(p_cuMemAddressFree(va, vsz));
                after = readable(m, &v) && v == 0x3c;
                /* a new allocation of the same size, filled with 0x5a; then 0x77 through the old mapping */
                CK(p_cuMemCreate(&h2, vsz, &prop, 0));
                CK(p_cuMemAddressReserve(&va2, vsz, 0, 0, 0));
                CK(p_cuMemMap(va2, vsz, 0, h2, 0));
                CK(p_cuMemSetAccess(va2, vsz, &acc, 1));
                memset(fresh, 0x5a, vsz);
                CK(p_cuMemcpyHtoD_v2(va2, fresh, vsz));
                if (after)
                    memset(m, 0x77, vsz);
                __sync_synchronize();
                CK(p_cuMemcpyDtoH_v2(fresh, va2, vsz));
                for (i = 0; i < vsz; i++) {
                    if (fresh[i] != 0x5a) {
                        untouched = 0;
                        break;
                    }
                }
                snprintf(msg, sizeof(msg), "before the free: %s; after: %s; new allocation %s",
                         before ? "readable" : "NOT readable",
                         after ? "still holds the data" : "lost the data or faults",
                         untouched ? "untouched" : "CHANGED by writes to the freed export");
                result("the dma-buf keeps freed memory", before && after && untouched, msg);
                munmap(m, vsz);
                CK(p_cuMemUnmap(va2, vsz));
                CK(p_cuMemRelease(h2));
                CK(p_cuMemAddressFree(va2, vsz));
            }
            free(fresh);
            if (vfd >= 0)
                close(vfd);
        }
    }

    close(fd);
    CK(p_cuMemFree_v2(d));
    CK(p_cuCtxDestroy_v2(ctx));
    free(a);
    free(b);
    free(back);
    dlclose(lib);
    printf("RESULT: %s (%d failed)\n", fails ? "FAIL" : "PASS", fails);
    return fails ? 1 : 0;
}
