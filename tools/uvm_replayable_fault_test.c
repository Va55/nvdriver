/* Multi-page GV100 UVM replayable page-fault parity test for comparing stock
 * nvidia.ko+nvidia-uvm.ko (0000:88:00.0) against nvidia_rs.ko (0000:89:00.0).
 *
 * Build: cc -O2 -Wall -Wextra tools/uvm_replayable_fault_test.c -ldl -o target/hardware-hello/uvm-replayable-fault-test
 * Run:   target/hardware-hello/uvm-replayable-fault-test <pci_bdf>
 */
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "cuda_ptx_target.h"

typedef int CUresult;
typedef int CUdevice;
typedef void *CUcontext;
typedef void *CUmodule;
typedef void *CUfunction;
typedef uint64_t CUdeviceptr;

/* 64 blocks x 256 threads touching 64 distinct 4 KiB pages (256 KiB total):
 * Each thread reads CPU-initialized word, transforms it, writes it back, and
 * thread 0 of each block atomically adds block_id+1 into out[0]. */
static char PTX_MULTIPAGE_FAULT[] =
    ".version 6.0\n"
    ".target sm_70\n"
    ".address_size 64\n"
    ".visible .entry multipage_uvm_rw(\n"
    "    .param .u64 base_ptr,\n"
    "    .param .u64 sum_ptr\n"
    ") {\n"
    "    .reg .u32 %r<8>;\n"
    "    .reg .u64 %rd<6>;\n"
    "    .reg .pred %p<2>;\n"
    "    ld.param.u64 %rd1, [base_ptr];\n"
    "    ld.param.u64 %rd2, [sum_ptr];\n"
    "    mov.u32 %r1, %ctaid.x;\n"
    "    mov.u32 %r2, %tid.x;\n"
    "    shl.b32 %r3, %r1, 10;\n"       /* block * 1024 u32s = block * 4096 bytes */
    "    add.u32 %r3, %r3, %r2;\n"      /* 4 words per thread stride: tid.x + k*256 */
    "    mul.wide.u32 %rd3, %r3, 4;\n"
    "    add.u64 %rd4, %rd1, %rd3;\n"
    "    ld.global.u32 %r4, [%rd4];\n"
    "    xor.b32 %r5, %r4, 0xA5A55A5A;\n"
    "    add.u32 %r5, %r5, %r1;\n"
    "    st.global.u32 [%rd4], %r5;\n"
    "    setp.eq.u32 %p1, %r2, 0;\n"
    "    @!%p1 bra DONE;\n"
    "    add.u32 %r6, %r1, 1;\n"
    "    atom.global.add.u32 %r7, [%rd2], %r6;\n"
    "DONE:\n"
    "    ret;\n"
    "}\n";

/* Exact shmem_atomic_sum kernel from cuda_parity_suite.c */
static char PTX_SHMEM_ATOMIC[] =
    ".version 6.0\n"
    ".target sm_70\n"
    ".address_size 64\n"
    ".visible .entry shmem_atomic_sum(\n"
    "    .param .u64 out_ptr,\n"
    "    .param .u32 scale\n"
    ") {\n"
    "    .shared .align 4 .u32 sdata[256];\n"
    "    .reg .u32 %r<12>;\n"
    "    .reg .u64 %rd<6>;\n"
    "    .reg .pred %p<4>;\n"
    "    ld.param.u64 %rd1, [out_ptr];\n"
    "    ld.param.u32 %r1, [scale];\n"
    "    mov.u32 %r2, %tid.x;\n"
    "    mov.u32 %r3, %ctaid.x;\n"
    "    add.u32 %r4, %r2, %r3;\n"
    "    add.u32 %r4, %r4, %r1;\n"
    "    mul.wide.u32 %rd2, %r2, 4;\n"
    "    mov.u64 %rd3, sdata;\n"
    "    add.u64 %rd3, %rd3, %rd2;\n"
    "    st.shared.u32 [%rd3], %r4;\n"
    "    bar.sync 0;\n"
    "    setp.ne.u32 %p1, %r2, 0;\n"
    "    @%p1 bra DONE;\n"
    "    mov.u32 %r5, 0;\n"
    "    mov.u32 %r6, 0;\n"
    "LOOP:\n"
    "    mul.wide.u32 %rd4, %r6, 4;\n"
    "    mov.u64 %rd5, sdata;\n"
    "    add.u64 %rd5, %rd5, %rd4;\n"
    "    ld.shared.u32 %r7, [%rd5];\n"
    "    add.u32 %r5, %r5, %r7;\n"
    "    add.u32 %r6, %r6, 1;\n"
    "    setp.lt.u32 %p2, %r6, 256;\n"
    "    @%p2 bra LOOP;\n"
    "    atom.global.add.u32 %r8, [%rd1], %r5;\n"
    "    add.u32 %r9, %r3, 1;\n"
    "    mul.wide.u32 %rd4, %r9, 4;\n"
    "    add.u64 %rd4, %rd1, %rd4;\n"
    "    st.global.u32 [%rd4], %r5;\n"
    "DONE:\n"
    "    ret;\n"
    "}\n";

#define CHECK(expr) do { \
    CUresult _r = (expr); \
    if (_r != 0) { \
        fprintf(stderr, "FAIL %s: status=%d\n", #expr, _r); \
        printf("{\"passed\":false,\"failed_call\":\"%s\",\"status\":%d}\n", #expr, _r); \
        return 1; \
    } \
} while (0)

static void record_first_rc(CUresult *dst, CUresult rc, const char *what) {
    if (rc != 0) {
        fprintf(stderr, "Teardown error %d in %s\n", rc, what);
        if (*dst == 0) *dst = rc;
    }
}

static void *must_sym(void *h, const char *name) {
    void *p = dlsym(h, name);
    if (!p) {
        fprintf(stderr, "missing symbol: %s\n", name);
        exit(2);
    }
    return p;
}

int main(int argc, char **argv) {
    if (argc > 2 || (argc == 2 && (argv[1][0] == '-' || argv[1][0] == '\0'))) {
        fprintf(stderr, "usage: %s [pci-bdf]\n", argv[0]);
        return 2;
    }
    const char *bdf = (argc > 1) ? argv[1] : "";
    void *lib = dlopen("libcuda.so.1", RTLD_NOW | RTLD_GLOBAL);
    if (!lib) {
        fprintf(stderr, "dlopen libcuda.so.1 failed: %s\n", dlerror());
        return 2;
    }

    CUresult (*cuInit)(unsigned int) = must_sym(lib, "cuInit");
    CUresult (*cuDeviceGet)(CUdevice *, int) = must_sym(lib, "cuDeviceGet");
    CUresult (*cuDeviceGetByPCIBusId)(CUdevice *, const char *) = must_sym(lib, "cuDeviceGetByPCIBusId");
    CUresult (*cuCtxCreate)(CUcontext *, unsigned int, CUdevice) = must_sym(lib, "cuCtxCreate_v2");
    CUresult (*cuCtxDestroy)(CUcontext) = must_sym(lib, "cuCtxDestroy_v2");
    CUresult (*cuCtxSynchronize)(void) = must_sym(lib, "cuCtxSynchronize");
    CUresult (*cuMemAllocManaged)(CUdeviceptr *, size_t, unsigned int) = must_sym(lib, "cuMemAllocManaged");
    CUresult (*cuMemFree)(CUdeviceptr) = must_sym(lib, "cuMemFree_v2");
    CUresult (*cuModuleLoadData)(CUmodule *, const void *) = must_sym(lib, "cuModuleLoadData");
    CUresult (*cuModuleUnload)(CUmodule) = must_sym(lib, "cuModuleUnload");
    CUresult (*cuModuleGetFunction)(CUfunction *, CUmodule, const char *) = must_sym(lib, "cuModuleGetFunction");
    CUresult (*cuLaunchKernel)(CUfunction, unsigned int, unsigned int, unsigned int,
                               unsigned int, unsigned int, unsigned int, unsigned int,
                               void *, void **, void **) = must_sym(lib, "cuLaunchKernel");

    CHECK(cuInit(0));
    CUdevice dev = 0;
    if (bdf[0] != '\0') {
        CHECK(cuDeviceGetByPCIBusId(&dev, bdf));
    } else {
        CHECK(cuDeviceGet(&dev, 0));
    }
    ptx_retarget_for_device(PTX_MULTIPAGE_FAULT, dev);
    ptx_retarget_for_device(PTX_SHMEM_ATOMIC, dev);

    CUcontext ctx = NULL;
    CHECK(cuCtxCreate(&ctx, 0, dev));

    /* Test 1: 64-page (256 KiB) on-demand UVM replayable fault test */
    const size_t num_pages = 64;
    const size_t bytes = num_pages * 4096u;
    CUdeviceptr d_pages = 0, d_sum = 0;
    CHECK(cuMemAllocManaged(&d_pages, bytes, 1 /* CU_MEM_ATTACH_GLOBAL */));
    CHECK(cuMemAllocManaged(&d_sum, 4096u, 1));

    volatile uint32_t *h_pages = (volatile uint32_t *)(uintptr_t)d_pages;
    volatile uint32_t *h_sum = (volatile uint32_t *)(uintptr_t)d_sum;
    h_sum[0] = 0;
    for (size_t p = 0; p < num_pages; p++) {
        for (size_t t = 0; t < 256; t++) {
            uint32_t idx = (uint32_t)(p * 1024u + t);
            h_pages[idx] = 0x13570000u ^ idx;
        }
    }

    CUresult rc_teardown = 0;

    CUmodule mod1 = NULL;
    CUfunction fn1 = NULL;
    CHECK(cuModuleLoadData(&mod1, PTX_MULTIPAGE_FAULT));
    CHECK(cuModuleGetFunction(&fn1, mod1, "multipage_uvm_rw"));
    void *args1[2] = { &d_pages, &d_sum };
    CHECK(cuLaunchKernel(fn1, (unsigned int)num_pages, 1, 1, 256, 1, 1, 0, NULL, args1, NULL));
    CHECK(cuCtxSynchronize());
    record_first_rc(&rc_teardown, cuModuleUnload(mod1), "cuModuleUnload(mod1)");

    uint32_t multipage_mismatches = 0;
    uint32_t multipage_digest = 2166136261u;
    for (size_t p = 0; p < num_pages; p++) {
        for (size_t t = 0; t < 256; t++) {
            uint32_t idx = (uint32_t)(p * 1024u + t);
            uint32_t expected = ((0x13570000u ^ idx) ^ 0xA5A55A5Au) + (uint32_t)p;
            uint32_t got = h_pages[idx];
            if (got != expected)
                multipage_mismatches++;
            multipage_digest ^= got;
            multipage_digest *= 16777619u;
        }
    }
    uint32_t block_sum = h_sum[0];
    uint32_t expected_block_sum = (uint32_t)(num_pages * (num_pages + 1) / 2); /* 2080 */
    int multipage_ok = (multipage_mismatches == 0 && block_sum == expected_block_sum);

    record_first_rc(&rc_teardown, cuMemFree(d_sum), "cuMemFree(d_sum)");
    record_first_rc(&rc_teardown, cuMemFree(d_pages), "cuMemFree(d_pages)");

    /* Test 2: Exact shmem_atomic_sum on 64 KiB managed allocation */
    uint32_t uvm_managed_digest = 2166136261u;
    uint32_t shmem_total = 0;
    int shmem_ok = 0;
    if (rc_teardown == 0) {
        CUdeviceptr d_uvm = 0;
        CHECK(cuMemAllocManaged(&d_uvm, 65536u, 1));
        volatile uint32_t *uptr = (volatile uint32_t *)(uintptr_t)d_uvm;
        memset((void *)(uintptr_t)d_uvm, 0, 65536u);

        CUmodule mod2 = NULL;
        CUfunction fn2 = NULL;
        CHECK(cuModuleLoadData(&mod2, PTX_SHMEM_ATOMIC));
        CHECK(cuModuleGetFunction(&fn2, mod2, "shmem_atomic_sum"));
        uint32_t scale = 7u;
        void *args2[2] = { &d_uvm, &scale };
        CHECK(cuLaunchKernel(fn2, 64, 1, 1, 256, 1, 1, 0, NULL, args2, NULL));
        CHECK(cuCtxSynchronize());
        record_first_rc(&rc_teardown, cuModuleUnload(mod2), "cuModuleUnload(mod2)");

        for (size_t i = 0; i < 65; i++) {
            uvm_managed_digest ^= uptr[i];
            uvm_managed_digest *= 16777619u;
        }
        shmem_total = uptr[0];
        shmem_ok = (shmem_total == 2719744u && uvm_managed_digest == 0x5050221fu);

        record_first_rc(&rc_teardown, cuMemFree(d_uvm), "cuMemFree(d_uvm)");
    }
    record_first_rc(&rc_teardown, cuCtxDestroy(ctx), "cuCtxDestroy");
    dlclose(lib);

    int passed = (multipage_ok && shmem_ok && rc_teardown == 0);
    printf("{\"passed\":%s,\"multipage_ok\":%s,\"multipage_pages\":%zu,\"multipage_mismatches\":%u,"
           "\"block_sum\":%u,\"multipage_digest\":\"0x%08x\","
           "\"shmem_ok\":%s,\"shmem_total\":%u,\"uvm_managed_digest\":\"0x%08x\","
           "\"rc_teardown\":%d}\n",
           passed ? "true" : "false",
           multipage_ok ? "true" : "false", num_pages, multipage_mismatches,
           block_sum, multipage_digest,
           shmem_ok ? "true" : "false", shmem_total, uvm_managed_digest,
           rc_teardown);
    return passed ? 0 : 1;
}
