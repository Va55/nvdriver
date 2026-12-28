/* GV100 UVM cuMemAdvise + cuMemPrefetchAsync + cuMemRangeGetAttribute parity test
 * for comparing stock nvidia.ko+nvidia-uvm.ko (0000:b2:00.0) against nvidia_rs.ko (0000:b3:00.0).
 *
 * Build: cc -O2 -Wall -Wextra tools/uvm_prefetch_advise_test.c -ldl -o target/hardware-hello/uvm-prefetch-advise-test
 * Run:   target/hardware-hello/uvm-prefetch-advise-test [pci_bdf] [--mode full|prefetched-only|unprefetched-only]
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
typedef void *CUstream;
typedef void *CUmodule;
typedef void *CUfunction;
typedef uint64_t CUdeviceptr;

#define CU_DEVICE_CPU ((CUdevice)-1)
#define CU_DEVICE_INVALID ((CUdevice)-2)

#define CU_MEM_ATTACH_GLOBAL 1u

#define CU_MEM_ADVISE_SET_READ_MOSTLY 1
#define CU_MEM_ADVISE_UNSET_READ_MOSTLY 2
#define CU_MEM_ADVISE_SET_PREFERRED_LOCATION 3
#define CU_MEM_ADVISE_UNSET_PREFERRED_LOCATION 4
#define CU_MEM_ADVISE_SET_ACCESSED_BY 5
#define CU_MEM_ADVISE_UNSET_ACCESSED_BY 6

#define CU_MEM_RANGE_ATTRIBUTE_READ_MOSTLY 1
#define CU_MEM_RANGE_ATTRIBUTE_PREFERRED_LOCATION 2
#define CU_MEM_RANGE_ATTRIBUTE_ACCESSED_BY 3
#define CU_MEM_RANGE_ATTRIBUTE_LAST_PREFETCH_LOCATION 4

/* 64 blocks x 256 threads touching 64 distinct 4 KiB pages (256 KiB total):
 * Each thread reads word, XORs with salt, adds block_id, writes back, and
 * thread 0 of each block atomically adds block_id+1 into sum_ptr[0]. */
static char PTX_MULTIPAGE_RW[] =
    ".version 6.0\n"
    ".target sm_70\n"
    ".address_size 64\n"
    ".visible .entry multipage_uvm_rw(\n"
    "    .param .u64 base_ptr,\n"
    "    .param .u64 sum_ptr,\n"
    "    .param .u32 salt\n"
    ") {\n"
    "    .reg .u32 %r<9>;\n"
    "    .reg .u64 %rd<6>;\n"
    "    .reg .pred %p<2>;\n"
    "    ld.param.u64 %rd1, [base_ptr];\n"
    "    ld.param.u64 %rd2, [sum_ptr];\n"
    "    ld.param.u32 %r8, [salt];\n"
    "    mov.u32 %r1, %ctaid.x;\n"
    "    mov.u32 %r2, %tid.x;\n"
    "    shl.b32 %r3, %r1, 10;\n"
    "    add.u32 %r3, %r3, %r2;\n"
    "    mul.wide.u32 %rd3, %r3, 4;\n"
    "    add.u64 %rd4, %rd1, %rd3;\n"
    "    ld.global.u32 %r4, [%rd4];\n"
    "    xor.b32 %r5, %r4, %r8;\n"
    "    add.u32 %r5, %r5, %r1;\n"
    "    st.global.u32 [%rd4], %r5;\n"
    "    setp.eq.u32 %p1, %r2, 0;\n"
    "    @!%p1 bra DONE;\n"
    "    add.u32 %r6, %r1, 1;\n"
    "    atom.global.add.u32 %r7, [%rd2], %r6;\n"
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

static uint32_t fnv1a_pages(const volatile uint32_t *buf, size_t num_pages) {
    uint32_t h = 2166136261u;
    for (size_t p = 0; p < num_pages; p++) {
        for (size_t t = 0; t < 256; t++) {
            uint32_t idx = (uint32_t)(p * 1024u + t);
            h ^= buf[idx];
            h *= 16777619u;
        }
    }
    return h;
}

int main(int argc, char **argv) {
    const char *bdf = "";
    const char *mode = "full";
    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--mode") == 0) {
            if (i + 1 >= argc) {
                fprintf(stderr, "missing value for --mode (expected full, prefetched-only, or unprefetched-only)\n");
                return 2;
            }
            mode = argv[++i];
        } else if (argv[i][0] == '-') {
            fprintf(stderr, "unknown option: %s\n", argv[i]);
            return 2;
        } else if (argv[i][0] == '\0') {
            fprintf(stderr, "empty PCI BDF argument\n");
            return 2;
        } else if (bdf[0] != '\0') {
            fprintf(stderr, "unexpected extra positional argument: %s\n", argv[i]);
            return 2;
        } else {
            bdf = argv[i];
        }
    }
    if (strcmp(mode, "full") != 0 && strcmp(mode, "prefetched-only") != 0 &&
        strcmp(mode, "unprefetched-only") != 0) {
        fprintf(stderr, "unknown --mode '%s' (expected full, prefetched-only, or unprefetched-only)\n", mode);
        return 2;
    }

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
    CUresult (*cuStreamCreate)(CUstream *, unsigned int) = must_sym(lib, "cuStreamCreate");
    CUresult (*cuStreamDestroy)(CUstream) = must_sym(lib, "cuStreamDestroy_v2");
    CUresult (*cuStreamSynchronize)(CUstream) = must_sym(lib, "cuStreamSynchronize");
    CUresult (*cuMemAllocManaged)(CUdeviceptr *, size_t, unsigned int) = must_sym(lib, "cuMemAllocManaged");
    CUresult (*cuMemFree)(CUdeviceptr) = must_sym(lib, "cuMemFree_v2");
    CUresult (*cuMemAdvise)(CUdeviceptr, size_t, int, CUdevice) = must_sym(lib, "cuMemAdvise");
    CUresult (*cuMemPrefetchAsync)(CUdeviceptr, size_t, CUdevice, CUstream) = must_sym(lib, "cuMemPrefetchAsync");
    CUresult (*cuMemRangeGetAttribute)(void *, size_t, int, CUdeviceptr, size_t) = must_sym(lib, "cuMemRangeGetAttribute");
    CUresult (*cuMemRangeGetAttributes)(void **, size_t *, int *, size_t, CUdeviceptr, size_t) = must_sym(lib, "cuMemRangeGetAttributes");
    CUresult (*cuModuleLoadData)(CUmodule *, const void *) = must_sym(lib, "cuModuleLoadData");
    CUresult (*cuModuleUnload)(CUmodule) = must_sym(lib, "cuModuleUnload");
    CUresult (*cuModuleGetFunction)(CUfunction *, CUmodule, const char *) = must_sym(lib, "cuModuleGetFunction");
    CUresult (*cuLaunchKernel)(CUfunction, unsigned int, unsigned int, unsigned int,
                               unsigned int, unsigned int, unsigned int, unsigned int,
                               CUstream, void **, void **) = must_sym(lib, "cuLaunchKernel");

    CHECK(cuInit(0));
    CUdevice dev = 0;
    if (bdf[0] != '\0') {
        CHECK(cuDeviceGetByPCIBusId(&dev, bdf));
    } else {
        CHECK(cuDeviceGet(&dev, 0));
    }
    ptx_retarget_for_device(PTX_MULTIPAGE_RW, dev);

    CUcontext ctx = NULL;
    CHECK(cuCtxCreate(&ctx, 0, dev));

    CUstream stream = NULL;
    CHECK(cuStreamCreate(&stream, 0));

    CUmodule mod = NULL;
    CUfunction fn = NULL;
    CHECK(cuModuleLoadData(&mod, PTX_MULTIPAGE_RW));
    CHECK(cuModuleGetFunction(&fn, mod, "multipage_uvm_rw"));

    const size_t num_pages = 64;
    const size_t bytes = num_pages * 4096u; /* 256 KiB */
    const uint32_t expected_block_sum = (uint32_t)(num_pages * (num_pages + 1) / 2); /* 2080 */

    if (strcmp(mode, "prefetched-only") == 0 || strcmp(mode, "unprefetched-only") == 0) {
        int do_prefetch = (strcmp(mode, "prefetched-only") == 0);
        CUdeviceptr d_pages = 0, d_sum = 0;
        CHECK(cuMemAllocManaged(&d_pages, bytes, CU_MEM_ATTACH_GLOBAL));
        CHECK(cuMemAllocManaged(&d_sum, 4096u, CU_MEM_ATTACH_GLOBAL));

        volatile uint32_t *h_pages = (volatile uint32_t *)(uintptr_t)d_pages;
        volatile uint32_t *h_sum = (volatile uint32_t *)(uintptr_t)d_sum;
        h_sum[0] = 0;
        for (size_t p = 0; p < num_pages; p++) {
            for (size_t t = 0; t < 256; t++) {
                uint32_t idx = (uint32_t)(p * 1024u + t);
                h_pages[idx] = 0x24680000u ^ idx;
            }
        }

        if (do_prefetch) {
            CHECK(cuMemPrefetchAsync(d_pages, bytes, dev, stream));
            CHECK(cuMemPrefetchAsync(d_sum, 4096u, dev, stream));
        }
        uint32_t salt = 0xA5A55A5Au;
        void *args[3] = { &d_pages, &d_sum, &salt };
        CHECK(cuLaunchKernel(fn, (unsigned int)num_pages, 1, 1, 256, 1, 1, 0, stream, args, NULL));
        CHECK(cuStreamSynchronize(stream));

        uint32_t mismatches = 0;
        for (size_t p = 0; p < num_pages; p++) {
            for (size_t t = 0; t < 256; t++) {
                uint32_t idx = (uint32_t)(p * 1024u + t);
                uint32_t expected = ((0x24680000u ^ idx) ^ salt) + (uint32_t)p;
                if (h_pages[idx] != expected)
                    mismatches++;
            }
        }
        uint32_t digest = fnv1a_pages(h_pages, num_pages);
        uint32_t sum = h_sum[0];
        CUresult rc_teardown = 0;
        record_first_rc(&rc_teardown, cuMemFree(d_sum), "cuMemFree(d_sum)");
        record_first_rc(&rc_teardown, cuMemFree(d_pages), "cuMemFree(d_pages)");
        record_first_rc(&rc_teardown, cuModuleUnload(mod), "cuModuleUnload");
        record_first_rc(&rc_teardown, cuStreamDestroy(stream), "cuStreamDestroy");
        record_first_rc(&rc_teardown, cuCtxDestroy(ctx), "cuCtxDestroy");
        dlclose(lib);

        int ok = (mismatches == 0 && sum == expected_block_sum && rc_teardown == 0);
        printf("{\"passed\":%s,\"mode\":\"%s\",\"mismatches\":%u,\"sum\":%u,\"digest\":\"0x%08x\",\"rc_teardown\":%d}\n",
               ok ? "true" : "false", mode, mismatches, sum, digest, rc_teardown);
        return ok ? 0 : 1;
    }

    /* Full mode: test cuMemAdvise + cuMemRangeGetAttribute(s) + round-trip cuMemPrefetchAsync */
    CUdeviceptr d_buf = 0, d_sum = 0;
    CHECK(cuMemAllocManaged(&d_buf, bytes, CU_MEM_ATTACH_GLOBAL));
    CHECK(cuMemAllocManaged(&d_sum, 4096u, CU_MEM_ATTACH_GLOBAL));

    /* Phase 1: Initial attributes before any advise/prefetch */
    int init_read_mostly = -99;
    CUdevice init_pref_loc = -99;
    CUdevice init_last_prefetch = -99;
    CHECK(cuMemRangeGetAttribute(&init_read_mostly, sizeof(init_read_mostly),
                                 CU_MEM_RANGE_ATTRIBUTE_READ_MOSTLY, d_buf, bytes));
    CHECK(cuMemRangeGetAttribute(&init_pref_loc, sizeof(init_pref_loc),
                                 CU_MEM_RANGE_ATTRIBUTE_PREFERRED_LOCATION, d_buf, bytes));
    CHECK(cuMemRangeGetAttribute(&init_last_prefetch, sizeof(init_last_prefetch),
                                 CU_MEM_RANGE_ATTRIBUTE_LAST_PREFETCH_LOCATION, d_buf, bytes));

    /* Phase 2: cuMemAdvise SET_* + cuMemRangeGetAttribute / cuMemRangeGetAttributes */
    CHECK(cuMemAdvise(d_buf, bytes, CU_MEM_ADVISE_SET_PREFERRED_LOCATION, dev));
    CHECK(cuMemAdvise(d_buf, bytes, CU_MEM_ADVISE_SET_ACCESSED_BY, dev));
    CHECK(cuMemAdvise(d_buf, bytes, CU_MEM_ADVISE_SET_READ_MOSTLY, dev));

    int set_read_mostly = -99;
    CUdevice set_pref_loc = -99;
    CUdevice set_accessed_by[4] = { -99, -99, -99, -99 };
    void *attr_ptrs[3] = { &set_read_mostly, &set_pref_loc, set_accessed_by };
    size_t attr_sizes[3] = { sizeof(set_read_mostly), sizeof(set_pref_loc), sizeof(set_accessed_by) };
    int attr_ids[3] = {
        CU_MEM_RANGE_ATTRIBUTE_READ_MOSTLY,
        CU_MEM_RANGE_ATTRIBUTE_PREFERRED_LOCATION,
        CU_MEM_RANGE_ATTRIBUTE_ACCESSED_BY,
    };
    CHECK(cuMemRangeGetAttributes(attr_ptrs, attr_sizes, attr_ids, 3, d_buf, bytes));

    /* Also test CPU preferred location on second half (sub-range split) */
    CHECK(cuMemAdvise(d_buf + bytes / 2, bytes / 2, CU_MEM_ADVISE_SET_PREFERRED_LOCATION, CU_DEVICE_CPU));
    CUdevice sub0_pref_loc = -99, sub1_pref_loc = -99;
    CHECK(cuMemRangeGetAttribute(&sub0_pref_loc, sizeof(sub0_pref_loc),
                                 CU_MEM_RANGE_ATTRIBUTE_PREFERRED_LOCATION, d_buf, bytes / 2));
    CHECK(cuMemRangeGetAttribute(&sub1_pref_loc, sizeof(sub1_pref_loc),
                                 CU_MEM_RANGE_ATTRIBUTE_PREFERRED_LOCATION, d_buf + bytes / 2, bytes / 2));

    /* Phase 3: cuMemAdvise UNSET_* + verify attributes cleared */
    CHECK(cuMemAdvise(d_buf, bytes, CU_MEM_ADVISE_UNSET_READ_MOSTLY, dev));
    CHECK(cuMemAdvise(d_buf, bytes, CU_MEM_ADVISE_UNSET_ACCESSED_BY, dev));
    CHECK(cuMemAdvise(d_buf, bytes, CU_MEM_ADVISE_UNSET_PREFERRED_LOCATION, dev));

    int unset_read_mostly = -99;
    CUdevice unset_pref_loc = -99;
    CUdevice unset_accessed_by[4] = { -99, -99, -99, -99 };
    CHECK(cuMemRangeGetAttribute(&unset_read_mostly, sizeof(unset_read_mostly),
                                 CU_MEM_RANGE_ATTRIBUTE_READ_MOSTLY, d_buf, bytes));
    CHECK(cuMemRangeGetAttribute(&unset_pref_loc, sizeof(unset_pref_loc),
                                 CU_MEM_RANGE_ATTRIBUTE_PREFERRED_LOCATION, d_buf, bytes));
    CHECK(cuMemRangeGetAttribute(unset_accessed_by, sizeof(unset_accessed_by),
                                 CU_MEM_RANGE_ATTRIBUTE_ACCESSED_BY, d_buf, bytes));

    int advise_ok = (init_read_mostly == 0 && init_pref_loc == CU_DEVICE_INVALID &&
                     init_last_prefetch == CU_DEVICE_INVALID &&
                     set_read_mostly == 1 && set_pref_loc == dev &&
                     set_accessed_by[0] == dev &&
                     sub0_pref_loc == dev && sub1_pref_loc == CU_DEVICE_CPU &&
                     unset_read_mostly == 0 && unset_pref_loc == CU_DEVICE_INVALID &&
                     unset_accessed_by[0] == CU_DEVICE_INVALID);

    /* Phase 4: CPU init -> cuMemPrefetchAsync(GPU) -> SM70 kernel #1 -> cuMemPrefetchAsync(CPU) */
    volatile uint32_t *h_buf = (volatile uint32_t *)(uintptr_t)d_buf;
    volatile uint32_t *h_sum = (volatile uint32_t *)(uintptr_t)d_sum;
    h_sum[0] = 0;
    for (size_t p = 0; p < num_pages; p++) {
        for (size_t t = 0; t < 256; t++) {
            uint32_t idx = (uint32_t)(p * 1024u + t);
            h_buf[idx] = 0x13570000u ^ idx;
        }
    }

    CHECK(cuMemPrefetchAsync(d_buf, bytes, dev, stream));
    CHECK(cuMemPrefetchAsync(d_sum, 4096u, dev, stream));

    CUdevice after_gpu_prefetch = -99;
    CHECK(cuMemRangeGetAttribute(&after_gpu_prefetch, sizeof(after_gpu_prefetch),
                                 CU_MEM_RANGE_ATTRIBUTE_LAST_PREFETCH_LOCATION, d_buf, bytes));

    uint32_t salt1 = 0xA5A55A5Au;
    void *args1[3] = { &d_buf, &d_sum, &salt1 };
    CHECK(cuLaunchKernel(fn, (unsigned int)num_pages, 1, 1, 256, 1, 1, 0, stream, args1, NULL));

    CHECK(cuMemPrefetchAsync(d_buf, bytes, CU_DEVICE_CPU, stream));
    CHECK(cuMemPrefetchAsync(d_sum, 4096u, CU_DEVICE_CPU, stream));
    CHECK(cuStreamSynchronize(stream));

    CUdevice after_cpu_prefetch = -99;
    CHECK(cuMemRangeGetAttribute(&after_cpu_prefetch, sizeof(after_cpu_prefetch),
                                 CU_MEM_RANGE_ATTRIBUTE_LAST_PREFETCH_LOCATION, d_buf, bytes));

    uint32_t pass1_mismatches = 0;
    for (size_t p = 0; p < num_pages; p++) {
        for (size_t t = 0; t < 256; t++) {
            uint32_t idx = (uint32_t)(p * 1024u + t);
            uint32_t expected = ((0x13570000u ^ idx) ^ salt1) + (uint32_t)p;
            if (h_buf[idx] != expected)
                pass1_mismatches++;
        }
    }
    uint32_t pass1_digest = fnv1a_pages(h_buf, num_pages);
    uint32_t pass1_sum = h_sum[0];

    /* Phase 5: Modify on CPU -> cuMemPrefetchAsync(GPU) -> SM70 kernel #2 -> verify digest */
    h_sum[0] = 0;
    for (size_t p = 0; p < num_pages; p++) {
        for (size_t t = 0; t < 256; t++) {
            uint32_t idx = (uint32_t)(p * 1024u + t);
            h_buf[idx] = h_buf[idx] + 0x01010101u;
        }
    }

    CHECK(cuMemPrefetchAsync(d_buf, bytes, dev, stream));
    CHECK(cuMemPrefetchAsync(d_sum, 4096u, dev, stream));

    uint32_t salt2 = 0x5A5AA5A5u;
    void *args2[3] = { &d_buf, &d_sum, &salt2 };
    CHECK(cuLaunchKernel(fn, (unsigned int)num_pages, 1, 1, 256, 1, 1, 0, stream, args2, NULL));
    CHECK(cuMemPrefetchAsync(d_buf, bytes, CU_DEVICE_CPU, stream));
    CHECK(cuMemPrefetchAsync(d_sum, 4096u, CU_DEVICE_CPU, stream));
    CHECK(cuStreamSynchronize(stream));

    uint32_t pass2_mismatches = 0;
    for (size_t p = 0; p < num_pages; p++) {
        for (size_t t = 0; t < 256; t++) {
            uint32_t idx = (uint32_t)(p * 1024u + t);
            uint32_t after1 = ((0x13570000u ^ idx) ^ salt1) + (uint32_t)p;
            uint32_t expected = ((after1 + 0x01010101u) ^ salt2) + (uint32_t)p;
            if (h_buf[idx] != expected)
                pass2_mismatches++;
        }
    }
    uint32_t pass2_digest = fnv1a_pages(h_buf, num_pages);
    uint32_t pass2_sum = h_sum[0];

    int prefetch_ok = (after_gpu_prefetch == dev && after_cpu_prefetch == CU_DEVICE_CPU &&
                       pass1_mismatches == 0 && pass1_sum == expected_block_sum &&
                       pass2_mismatches == 0 && pass2_sum == expected_block_sum);

    CUresult rc_teardown = 0;
    record_first_rc(&rc_teardown, cuMemFree(d_sum), "cuMemFree(d_sum)");
    record_first_rc(&rc_teardown, cuMemFree(d_buf), "cuMemFree(d_buf)");
    record_first_rc(&rc_teardown, cuModuleUnload(mod), "cuModuleUnload");
    record_first_rc(&rc_teardown, cuStreamDestroy(stream), "cuStreamDestroy");
    record_first_rc(&rc_teardown, cuCtxDestroy(ctx), "cuCtxDestroy");
    dlclose(lib);

    int passed = (advise_ok && prefetch_ok && rc_teardown == 0);
    printf("{\"passed\":%s,\"advise_ok\":%s,\"prefetch_ok\":%s,"
           "\"init_read_mostly\":%d,\"init_pref_loc\":%d,\"init_last_prefetch\":%d,"
           "\"set_read_mostly\":%d,\"set_pref_loc\":%d,\"set_accessed_by0\":%d,"
           "\"sub0_pref_loc\":%d,\"sub1_pref_loc\":%d,"
           "\"unset_read_mostly\":%d,\"unset_pref_loc\":%d,\"unset_accessed_by0\":%d,"
           "\"after_gpu_prefetch\":%d,\"after_cpu_prefetch\":%d,"
           "\"pass1_mismatches\":%u,\"pass1_sum\":%u,\"pass1_digest\":\"0x%08x\","
           "\"pass2_mismatches\":%u,\"pass2_sum\":%u,\"pass2_digest\":\"0x%08x\","
           "\"rc_teardown\":%d}\n",
           passed ? "true" : "false",
           advise_ok ? "true" : "false",
           prefetch_ok ? "true" : "false",
           init_read_mostly, init_pref_loc, init_last_prefetch,
           set_read_mostly, set_pref_loc, set_accessed_by[0],
           sub0_pref_loc, sub1_pref_loc,
           unset_read_mostly, unset_pref_loc, unset_accessed_by[0],
           after_gpu_prefetch, after_cpu_prefetch,
           pass1_mismatches, pass1_sum, pass1_digest,
           pass2_mismatches, pass2_sum, pass2_digest,
           rc_teardown);
    return passed ? 0 : 1;
}
