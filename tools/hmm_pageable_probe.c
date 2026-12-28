/* HMM pageable-memory probe: launches native_hello.sm70.cubin with a pageable (mmap)
 * output buffer, verifies GPU writes / CPU writes across 8 rounds, and reports the
 * device-memory delta while the buffer is mapped, to distinguish HMM migration.
 *
 * Build: cc -O2 -Wall -Wextra tools/hmm_pageable_probe.c -ldl -o target/hardware-hello/hmm_probe
 * Run:   target/hardware-hello/hmm_probe <native_hello.sm70.cubin>
 *        (under the nvdriver namespace launcher, with the target userspace's LD_LIBRARY_PATH)
 *
 * Attribute 88 is CU_DEVICE_ATTRIBUTE_PAGEABLE_MEMORY_ACCESS, 101 is
 * CU_DEVICE_ATTRIBUTE_PAGEABLE_MEMORY_ACCESS_USES_HOST_PAGE_TABLES. */
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>

typedef int (*fn_init)(unsigned);
typedef int (*fn_devget)(int *, int);
typedef int (*fn_attr)(int *, int, int);
typedef int (*fn_ctx_create)(void **, unsigned, int);
typedef int (*fn_ctx_destroy)(void *);
typedef int (*fn_mod_load)(void **, const char *);
typedef int (*fn_mod_unload)(void *);
typedef int (*fn_mod_getfn)(void **, void *, const char *);
typedef int (*fn_launch)(void *, unsigned, unsigned, unsigned, unsigned, unsigned, unsigned,
                         unsigned, void *, void **, void **);
typedef int (*fn_sync)(void);
typedef int (*fn_meminfo)(size_t *, size_t *);
typedef int (*fn_errname)(int, const char **);

static void *sym(void *lib, const char *name) {
    void *p = dlsym(lib, name);
    if (!p) fprintf(stderr, "missing symbol: %s\n", name);
    return p;
}

int main(int argc, char **argv) {
    if (argc < 2) { fprintf(stderr, "usage: %s <native_hello.sm70.cubin>\n", argv[0]); return 2; }
    void *lib = dlopen("libcuda.so.1", RTLD_NOW);
    if (!lib) { fprintf(stderr, "dlopen libcuda.so.1 failed: %s\n", dlerror()); return 2; }
    fn_init cuInit = sym(lib, "cuInit");
    fn_devget cuDeviceGet = sym(lib, "cuDeviceGet");
    fn_attr cuDeviceGetAttribute = sym(lib, "cuDeviceGetAttribute");
    fn_ctx_create cuCtxCreate = sym(lib, "cuCtxCreate_v2");
    fn_ctx_destroy cuCtxDestroy = sym(lib, "cuCtxDestroy_v2");
    fn_mod_load cuModuleLoad = sym(lib, "cuModuleLoad");
    fn_mod_unload cuModuleUnload = sym(lib, "cuModuleUnload");
    fn_mod_getfn cuModuleGetFunction = sym(lib, "cuModuleGetFunction");
    fn_launch cuLaunchKernel = sym(lib, "cuLaunchKernel");
    fn_sync cuCtxSynchronize = sym(lib, "cuCtxSynchronize");
    fn_meminfo cuMemGetInfo = sym(lib, "cuMemGetInfo_v2");
    fn_errname cuGetErrorName = sym(lib, "cuGetErrorName");
    if (!cuInit || !cuDeviceGet || !cuDeviceGetAttribute || !cuCtxCreate || !cuCtxDestroy ||
        !cuModuleLoad || !cuModuleGetFunction || !cuLaunchKernel || !cuCtxSynchronize ||
        !cuMemGetInfo || !cuGetErrorName) return 2;
#define CHK(expr) do { int _r = (expr); if (_r != 0) { const char *_n = "?"; cuGetErrorName(_r, &_n); \
        fprintf(stderr, "FAIL %s: %d (%s)\n", #expr, _r, _n); return 1; } } while (0)
    CHK(cuInit(0));
    int dev = 0;
    CHK(cuDeviceGet(&dev, 0));
    int pma = -1, hostpt = -1;
    char pb[32], hb[32];
    int rpma = cuDeviceGetAttribute(&pma, 88, dev);
    int rhost = cuDeviceGetAttribute(&hostpt, 101, dev);
    if (rpma == 0) snprintf(pb, sizeof pb, "%d", pma); else snprintf(pb, sizeof pb, "unknown");
    if (rhost == 0) snprintf(hb, sizeof hb, "%d", hostpt); else snprintf(hb, sizeof hb, "unknown");
    if (rpma != 0 || rhost != 0) {
        const char *np = "?";
        const char *nh = "?";
        if (rpma != 0) { cuGetErrorName(rpma, &np); printf("PAGEABLE ATTR 88: cuDeviceGetAttribute rc=%d (%s)\n", rpma, np); }
        if (rhost != 0) { cuGetErrorName(rhost, &nh); printf("PAGEABLE ATTR 101: cuDeviceGetAttribute rc=%d (%s)\n", rhost, nh); }
    }
    printf("PAGEABLE: pageableMemoryAccess=%s usesHostPageTables=%s\n", pb, hb);
    fflush(stdout);
    void *ctx = NULL;
    CHK(cuCtxCreate(&ctx, 0, dev));
    void *mod = NULL;
    CHK(cuModuleLoad(&mod, argv[1]));
    void *fn = NULL;
    CHK(cuModuleGetFunction(&fn, mod, "native_hello"));
    size_t free0 = 0, total0 = 0;
    CHK(cuMemGetInfo(&free0, &total0));
    const size_t bytes = 16u << 20; /* 16 MiB pageable */
    const unsigned count_all = (unsigned)(bytes / 4);
    const unsigned count_half = count_all / 2;
    unsigned int *buf = mmap(NULL, bytes, PROT_READ | PROT_WRITE,
                             MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (buf == MAP_FAILED) { perror("mmap"); return 1; }
    for (size_t i = 0; i < bytes / 4; i++) buf[i] = 0xAA000000u + (unsigned)i;
    int ok = 1;
    for (unsigned round = 0; round < 8 && ok; round++) {
        unsigned seed = 0x12340000u + round;
        uint64_t out = (uint64_t)(uintptr_t)buf;
        unsigned cnt = count_all;
        void *args[3] = { &out, &seed, &cnt };
        CHK(cuLaunchKernel(fn, (cnt + 255) / 256, 1, 1, 256, 1, 1, 0, NULL, args, NULL));
        CHK(cuCtxSynchronize());
        for (unsigned i = 0; i < cnt; i++) {
            unsigned exp = seed ^ (i * 0x9e3779b9u);
            if (buf[i] != exp) { printf("ROUND %u GPU-WRITE MISMATCH at %u: %08x != %08x\n", round, i, buf[i], exp); ok = 0; break; }
        }
        if (!ok) break;
        /* CPU writes the second half, then a half-size kernel rewrites the first half. */
        for (unsigned i = count_half; i < count_all; i++) buf[i] = 0xC0DE0000u ^ (i + round);
        unsigned seed2 = 0x56780000u + round;
        cnt = count_half;
        void *args2[3] = { &out, &seed2, &cnt };
        CHK(cuLaunchKernel(fn, (cnt + 255) / 256, 1, 1, 256, 1, 1, 0, NULL, args2, NULL));
        CHK(cuCtxSynchronize());
        for (unsigned i = 0; i < count_half; i++) {
            unsigned exp = seed2 ^ (i * 0x9e3779b9u);
            if (buf[i] != exp) { printf("ROUND %u GPU2 MISMATCH at %u\n", round, i); ok = 0; break; }
        }
        for (unsigned i = count_half; ok && i < count_all; i++) {
            if (buf[i] != (0xC0DE0000u ^ (i + round))) { printf("ROUND %u CPU-WRITE LOST at %u\n", round, i); ok = 0; break; }
        }
        if (!ok) break;
        printf("round %u ok\n", round);
        fflush(stdout);
    }
    size_t free1 = 0, total1 = 0;
    CHK(cuMemGetInfo(&free1, &total1));
    long long delta_kb = ((long long)free0 - (long long)free1) / 1024;
    printf("VRAM: free_before=%zu KiB free_after=%zu KiB delta_used=%lld KiB (%.2f MiB)\n",
           free0 / 1024, free1 / 1024, delta_kb, delta_kb / 1024.0);
    printf("HMM_PROBE RESULT: %s (delta=%.2f MiB)\n", ok ? "PASS" : "FAIL", delta_kb / 1024.0);
    munmap(buf, bytes);
    if (mod) cuModuleUnload(mod);
    cuCtxDestroy(ctx);
    return ok ? 0 : 1;
}
