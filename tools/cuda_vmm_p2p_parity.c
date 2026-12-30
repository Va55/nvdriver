/* Multi-GPU CUDA VMM P2P (cuMemCreate + cuMemMap + Cross-GPU cuMemSetAccess),
 * VMM POSIX FD Export/Import IPC, and Multi-GPU Stream-Ordered Memory Pool
 * (cuMemAllocAsync + cuMemPoolSetAccess) parity test for comparing stock
 * nvidia.ko (580.178.04) against nvidia_rs.ko on 2 Tesla V100 GPUs inside a
 * disposable VFIO VM.
 *
 * Build: cc -O2 -Wall -Wextra tools/cuda_vmm_p2p_parity.c -ldl -o target/hardware-hello/cuda-vmm-p2p-parity
 * Run:   target/hardware-hello/cuda-vmm-p2p-parity
 */
#include <dlfcn.h>
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include "cuda_ptx_target.h"

typedef int CUresult;
typedef int CUdevice;
typedef void *CUcontext;
typedef void *CUmodule;
typedef void *CUfunction;
typedef void *CUstream;
typedef void *CUevent;
typedef void *CUmemoryPool;
typedef uint64_t CUdeviceptr;
typedef unsigned long long CUmemGenericAllocationHandle;

typedef struct {
    int type; /* 1 = CU_MEM_LOCATION_TYPE_DEVICE */
    int id;
} CUmemLocation_local;

typedef struct {
    int type;                 /* 1 = CU_MEM_ALLOCATION_TYPE_PINNED */
    int requestedHandleTypes; /* 0 = NONE, 1 = POSIX_FILE_DESCRIPTOR */
    CUmemLocation_local location;
    void *win32HandleMetaData;
    struct {
        unsigned char compressionType;
        unsigned char gpuDirectRDMACapable;
        unsigned short usage;
        unsigned char reserved[4];
    } allocFlags;
} CUmemAllocationProp_local;

typedef struct {
    CUmemLocation_local location;
    int flags; /* 0 = NONE, 1 = READ, 3 = READWRITE */
} CUmemAccessDesc_local;

enum {
    CU_DEVICE_ATTRIBUTE_HANDLE_TYPE_POSIX_FILE_DESCRIPTOR_SUPPORTED = 103,
    CU_DEVICE_ATTRIBUTE_MEMORY_POOLS_SUPPORTED = 115,
    CU_MEM_ALLOCATION_TYPE_PINNED = 1,
    CU_MEM_LOCATION_TYPE_DEVICE = 1,
    CU_MEM_HANDLE_TYPE_NONE = 0,
    CU_MEM_HANDLE_TYPE_POSIX_FILE_DESCRIPTOR = 1,
    CU_MEM_ACCESS_FLAGS_PROT_NONE = 0,
    CU_MEM_ACCESS_FLAGS_PROT_READ = 1,
    CU_MEM_ACCESS_FLAGS_PROT_READWRITE = 3,
    CU_MEM_ALLOC_GRANULARITY_MINIMUM = 0,
    CU_MEM_ALLOC_GRANULARITY_RECOMMENDED = 1,
};

/* SM70 PTX kernels:
 * 1. vmm_write_pattern(buf, count, xor_mask, mul_seed):
 *      buf[tid] = (tid * mul_seed) ^ xor_mask
 * 2. vmm_transform_inplace(buf, count, xor_mask, add_base):
 *      v = buf[tid]
 *      buf[tid] = (v ^ xor_mask) + (tid * 17u + add_base)
 */
static const char PTX_MODULE[] =
    ".version 6.0\n"
    ".target sm_70\n"
    ".address_size 64\n"
    "\n"
    ".visible .entry vmm_write_pattern(\n"
    "    .param .u64 buf_ptr,\n"
    "    .param .u32 count,\n"
    "    .param .u32 xor_mask,\n"
    "    .param .u32 mul_seed\n"
    ") {\n"
    "    .reg .u32 %r<10>;\n"
    "    .reg .u64 %rd<4>;\n"
    "    .reg .pred %p<2>;\n"
    "    mov.u32 %r1, %ctaid.x;\n"
    "    mov.u32 %r2, %ntid.x;\n"
    "    mov.u32 %r3, %tid.x;\n"
    "    mad.lo.u32 %r4, %r1, %r2, %r3;\n"
    "    ld.param.u32 %r5, [count];\n"
    "    setp.ge.u32 %p1, %r4, %r5;\n"
    "    @%p1 bra DONE_W;\n"
    "    ld.param.u64 %rd1, [buf_ptr];\n"
    "    ld.param.u32 %r6, [xor_mask];\n"
    "    ld.param.u32 %r7, [mul_seed];\n"
    "    mul.lo.u32 %r8, %r4, %r7;\n"
    "    xor.b32 %r9, %r8, %r6;\n"
    "    mul.wide.u32 %rd2, %r4, 4;\n"
    "    add.u64 %rd3, %rd1, %rd2;\n"
    "    st.global.u32 [%rd3], %r9;\n"
    "DONE_W:\n"
    "    ret;\n"
    "}\n"
    "\n"
    ".visible .entry vmm_transform_inplace(\n"
    "    .param .u64 buf_ptr,\n"
    "    .param .u32 count,\n"
    "    .param .u32 xor_mask,\n"
    "    .param .u32 add_base\n"
    ") {\n"
    "    .reg .u32 %r<12>;\n"
    "    .reg .u64 %rd<4>;\n"
    "    .reg .pred %p<2>;\n"
    "    mov.u32 %r1, %ctaid.x;\n"
    "    mov.u32 %r2, %ntid.x;\n"
    "    mov.u32 %r3, %tid.x;\n"
    "    mad.lo.u32 %r4, %r1, %r2, %r3;\n"
    "    ld.param.u32 %r5, [count];\n"
    "    setp.ge.u32 %p1, %r4, %r5;\n"
    "    @%p1 bra DONE_T;\n"
    "    ld.param.u64 %rd1, [buf_ptr];\n"
    "    ld.param.u32 %r6, [xor_mask];\n"
    "    ld.param.u32 %r7, [add_base];\n"
    "    mul.wide.u32 %rd2, %r4, 4;\n"
    "    add.u64 %rd3, %rd1, %rd2;\n"
    "    ld.global.u32 %r8, [%rd3];\n"
    "    xor.b32 %r9, %r8, %r6;\n"
    "    mul.lo.u32 %r10, %r4, 17;\n"
    "    add.u32 %r10, %r10, %r7;\n"
    "    add.u32 %r11, %r9, %r10;\n"
    "    st.global.u32 [%rd3], %r11;\n"
    "DONE_T:\n"
    "    ret;\n"
    "}\n";

static uint64_t fnv1a_64(const void *data, size_t len) {
    const uint8_t *p = (const uint8_t *)data;
    uint64_t h = 14695981039346656037ULL;
    for (size_t i = 0; i < len; i++) {
        h ^= (uint64_t)p[i];
        h *= 1099511628211ULL;
    }
    return h;
}

static uint32_t expected_elem(uint32_t i, uint32_t w_xor, uint32_t w_mul,
                              uint32_t t_xor, uint32_t t_add) {
    uint32_t v = (i * w_mul) ^ w_xor;
    return (v ^ t_xor) + (i * 17u + t_add);
}

static void record_first_rc(CUresult *dst, CUresult rc) {
    if (rc != 0 && *dst == 0) {
        *dst = rc;
    }
}

static int drain_stream(CUcontext ctx, CUstream stream, CUresult (*select_ctx)(CUcontext),
                        CUresult (*sync)(CUstream), CUresult *first_rc) {
    CUresult rc = select_ctx(ctx);
    if (rc == 0) rc = sync(stream);
    record_first_rc(first_rc, rc);
    return rc == 0;
}

#define LOAD_SYM(handle, name, ret, args) \
    typedef ret (*fn_##name##_t) args; \
    fn_##name##_t p_##name = (fn_##name##_t)dlsym(handle, #name); \
    if (!p_##name) { \
        fprintf(stderr, "missing symbol %s\n", #name); \
        return 2; \
    }

int main(int argc, char **argv) {
    if (argc != 1) {
        fprintf(stderr, "usage: %s\n", argv[0]);
        return 2;
    }
    void *lib = dlopen("libcuda.so.1", RTLD_NOW | RTLD_LOCAL);
    if (!lib) {
        fprintf(stderr, "dlopen libcuda.so.1 failed: %s\n", dlerror());
        return 2;
    }

    LOAD_SYM(lib, cuInit, CUresult, (unsigned int));
    LOAD_SYM(lib, cuDeviceGetCount, CUresult, (int *));
    LOAD_SYM(lib, cuDeviceGet, CUresult, (CUdevice *, int));
    LOAD_SYM(lib, cuDeviceGetAttribute, CUresult, (int *, int, CUdevice));
    LOAD_SYM(lib, cuDeviceGetPCIBusId, CUresult, (char *, int, CUdevice));
    LOAD_SYM(lib, cuDeviceCanAccessPeer, CUresult, (int *, CUdevice, CUdevice));
    LOAD_SYM(lib, cuCtxCreate_v2, CUresult, (CUcontext *, unsigned int, CUdevice));
    LOAD_SYM(lib, cuCtxDestroy_v2, CUresult, (CUcontext));
    LOAD_SYM(lib, cuCtxSetCurrent, CUresult, (CUcontext));
    LOAD_SYM(lib, cuCtxSynchronize, CUresult, (void));
    LOAD_SYM(lib, cuModuleLoadData, CUresult, (CUmodule *, const void *));
    LOAD_SYM(lib, cuModuleGetFunction, CUresult, (CUfunction *, CUmodule, const char *));
    LOAD_SYM(lib, cuModuleUnload, CUresult, (CUmodule));
    LOAD_SYM(lib, cuLaunchKernel, CUresult,
             (CUfunction, unsigned int, unsigned int, unsigned int,
              unsigned int, unsigned int, unsigned int, unsigned int,
              CUstream, void **, void **));
    LOAD_SYM(lib, cuMemcpyDtoH_v2, CUresult, (void *, CUdeviceptr, size_t));
    LOAD_SYM(lib, cuMemcpyDtoHAsync_v2, CUresult, (void *, CUdeviceptr, size_t, CUstream));
    LOAD_SYM(lib, cuStreamCreate, CUresult, (CUstream *, unsigned int));
    LOAD_SYM(lib, cuStreamDestroy_v2, CUresult, (CUstream));
    LOAD_SYM(lib, cuStreamSynchronize, CUresult, (CUstream));
    LOAD_SYM(lib, cuStreamWaitEvent, CUresult, (CUstream, CUevent, unsigned int));
    LOAD_SYM(lib, cuEventCreate, CUresult, (CUevent *, unsigned int));
    LOAD_SYM(lib, cuEventDestroy_v2, CUresult, (CUevent));
    LOAD_SYM(lib, cuEventRecord, CUresult, (CUevent, CUstream));

    /* VMM APIs */
    LOAD_SYM(lib, cuMemGetAllocationGranularity, CUresult,
             (size_t *, const CUmemAllocationProp_local *, int));
    LOAD_SYM(lib, cuMemAddressReserve, CUresult,
             (CUdeviceptr *, size_t, size_t, CUdeviceptr, unsigned long long));
    LOAD_SYM(lib, cuMemAddressFree, CUresult, (CUdeviceptr, size_t));
    LOAD_SYM(lib, cuMemCreate, CUresult,
             (CUmemGenericAllocationHandle *, size_t, const CUmemAllocationProp_local *, unsigned long long));
    LOAD_SYM(lib, cuMemRelease, CUresult, (CUmemGenericAllocationHandle));
    LOAD_SYM(lib, cuMemMap, CUresult,
             (CUdeviceptr, size_t, size_t, CUmemGenericAllocationHandle, unsigned long long));
    LOAD_SYM(lib, cuMemUnmap, CUresult, (CUdeviceptr, size_t));
    LOAD_SYM(lib, cuMemSetAccess, CUresult,
             (CUdeviceptr, size_t, const CUmemAccessDesc_local *, size_t));
    LOAD_SYM(lib, cuMemGetAccess, CUresult,
             (unsigned long long *, const CUmemLocation_local *, CUdeviceptr));
    LOAD_SYM(lib, cuMemExportToShareableHandle, CUresult,
             (void *, CUmemGenericAllocationHandle, int, unsigned long long));
    LOAD_SYM(lib, cuMemImportFromShareableHandle, CUresult,
             (CUmemGenericAllocationHandle *, void *, int));

    /* Stream-ordered memory pool APIs */
    LOAD_SYM(lib, cuDeviceGetDefaultMemPool, CUresult, (CUmemoryPool *, CUdevice));
    LOAD_SYM(lib, cuMemPoolSetAccess, CUresult,
             (CUmemoryPool, const CUmemAccessDesc_local *, size_t));
    LOAD_SYM(lib, cuMemPoolGetAccess, CUresult,
             (int *, CUmemoryPool, CUmemLocation_local *));
    LOAD_SYM(lib, cuMemAllocAsync, CUresult, (CUdeviceptr *, size_t, CUstream));
    LOAD_SYM(lib, cuMemFreeAsync, CUresult, (CUdeviceptr, CUstream));

    CUresult rc_init = p_cuInit(0);
    int dev_count = 0;
    CUresult rc_count = (rc_init == 0) ? p_cuDeviceGetCount(&dev_count) : rc_init;

    CUdevice dev0 = 0, dev1 = 0;
    char bdf0[32] = "", bdf1[32] = "";
    int can_p2p_01 = 0, can_p2p_10 = 0;
    int attr_fd0 = 0, attr_fd1 = 0;
    int attr_pool0 = 0, attr_pool1 = 0;
    CUcontext ctx0 = NULL, ctx1 = NULL;
    CUmodule mod0 = NULL, mod1 = NULL;
    CUfunction fn_w0 = NULL, fn_t0 = NULL, fn_w1 = NULL, fn_t1 = NULL;

    int setup_ok = 0;
    if (rc_init == 0 && rc_count == 0 && dev_count >= 2) {
        if (p_cuDeviceGet(&dev0, 0) == 0 && p_cuDeviceGet(&dev1, 1) == 0) {
            int queries_ok =
                p_cuDeviceGetPCIBusId(bdf0, sizeof(bdf0), dev0) == 0 &&
                p_cuDeviceGetPCIBusId(bdf1, sizeof(bdf1), dev1) == 0 &&
                p_cuDeviceCanAccessPeer(&can_p2p_01, dev0, dev1) == 0 &&
                p_cuDeviceCanAccessPeer(&can_p2p_10, dev1, dev0) == 0 &&
                p_cuDeviceGetAttribute(&attr_fd0, CU_DEVICE_ATTRIBUTE_HANDLE_TYPE_POSIX_FILE_DESCRIPTOR_SUPPORTED, dev0) == 0 &&
                p_cuDeviceGetAttribute(&attr_fd1, CU_DEVICE_ATTRIBUTE_HANDLE_TYPE_POSIX_FILE_DESCRIPTOR_SUPPORTED, dev1) == 0 &&
                p_cuDeviceGetAttribute(&attr_pool0, CU_DEVICE_ATTRIBUTE_MEMORY_POOLS_SUPPORTED, dev0) == 0 &&
                p_cuDeviceGetAttribute(&attr_pool1, CU_DEVICE_ATTRIBUTE_MEMORY_POOLS_SUPPORTED, dev1) == 0;

            /* One copy per GPU: their architectures can differ. */
            char ptx0[sizeof(PTX_MODULE)], ptx1[sizeof(PTX_MODULE)];
            memcpy(ptx0, PTX_MODULE, sizeof(ptx0));
            memcpy(ptx1, PTX_MODULE, sizeof(ptx1));
            ptx_retarget_for_device(ptx0, dev0);
            ptx_retarget_for_device(ptx1, dev1);

            if (p_cuCtxCreate_v2(&ctx0, 0, dev0) == 0 &&
                p_cuModuleLoadData(&mod0, ptx0) == 0 &&
                p_cuModuleGetFunction(&fn_w0, mod0, "vmm_write_pattern") == 0 &&
                p_cuModuleGetFunction(&fn_t0, mod0, "vmm_transform_inplace") == 0 &&
                p_cuCtxCreate_v2(&ctx1, 0, dev1) == 0 &&
                p_cuModuleLoadData(&mod1, ptx1) == 0 &&
                p_cuModuleGetFunction(&fn_w1, mod1, "vmm_write_pattern") == 0 &&
                p_cuModuleGetFunction(&fn_t1, mod1, "vmm_transform_inplace") == 0 &&
                queries_ok) {
                setup_ok = 1;
            }
        }
    }

    /* =====================================================================
     * TEST 1: Multi-GPU VMM P2P (4 MiB unified VA = 2 MiB GPU0 + 2 MiB GPU1)
     * ===================================================================== */
    size_t gran0 = 0, gran1 = 0, chunk_size = 0, total_vmm_bytes = 0;
    CUresult rc_vmm_gran0 = -1, rc_vmm_gran1 = -1;
    CUresult rc_vmm_reserve = -1, rc_vmm_create0 = -1, rc_vmm_create1 = -1;
    CUresult rc_vmm_map0 = -1, rc_vmm_map1 = -1, rc_vmm_setaccess = -1;
    CUresult rc_vmm_getaccess_00 = -1, rc_vmm_getaccess_01 = -1;
    CUresult rc_vmm_getaccess_10 = -1, rc_vmm_getaccess_11 = -1;
    unsigned long long ga_00 = 0, ga_01 = 0, ga_10 = 0, ga_11 = 0;
    CUresult rc_vmm_launch0 = -1, rc_vmm_sync0 = -1;
    CUresult rc_vmm_launch1 = -1, rc_vmm_sync1 = -1;
    CUresult rc_vmm_dtoh = -1;
    CUresult rc_vmm_unmap = -1, rc_vmm_rel0 = -1, rc_vmm_rel1 = -1, rc_vmm_freeva = -1;
    int vmm_p2p_mismatches = -1;
    int vmm_p2p_ok = 0;
    uint64_t vmm_p2p_digest = 0;
    uint64_t vmm_p2p_expected_digest = 0;

    if (setup_ok) {
        CUmemAllocationProp_local prop0, prop1;
        memset(&prop0, 0, sizeof(prop0));
        memset(&prop1, 0, sizeof(prop1));
        prop0.type = CU_MEM_ALLOCATION_TYPE_PINNED;
        prop0.requestedHandleTypes = CU_MEM_HANDLE_TYPE_NONE;
        prop0.location.type = CU_MEM_LOCATION_TYPE_DEVICE;
        prop0.location.id = dev0;

        prop1.type = CU_MEM_ALLOCATION_TYPE_PINNED;
        prop1.requestedHandleTypes = CU_MEM_HANDLE_TYPE_NONE;
        prop1.location.type = CU_MEM_LOCATION_TYPE_DEVICE;
        prop1.location.id = dev1;

        rc_vmm_gran0 = p_cuMemGetAllocationGranularity(&gran0, &prop0, CU_MEM_ALLOC_GRANULARITY_MINIMUM);
        rc_vmm_gran1 = p_cuMemGetAllocationGranularity(&gran1, &prop1, CU_MEM_ALLOC_GRANULARITY_MINIMUM);

        if (rc_vmm_gran0 == 0 && rc_vmm_gran1 == 0) {
            size_t base_gran = gran0 > gran1 ? gran0 : gran1;
            if (base_gran > 0 && base_gran <= SIZE_MAX / 4u) {
                chunk_size = 2u * 1024u * 1024u;
                if (chunk_size < base_gran) chunk_size = base_gran;
                chunk_size = ((chunk_size + base_gran - 1u) / base_gran) * base_gran;
                total_vmm_bytes = 2u * chunk_size;
            }
        }

        CUdeviceptr va = 0;
        CUmemGenericAllocationHandle h0 = 0, h1 = 0;
        if (total_vmm_bytes > 0) {
            rc_vmm_reserve = p_cuMemAddressReserve(&va, total_vmm_bytes, 0, 0, 0);
        }
        if (rc_vmm_reserve == 0) {
            rc_vmm_create0 = p_cuMemCreate(&h0, chunk_size, &prop0, 0);
            rc_vmm_create1 = p_cuMemCreate(&h1, chunk_size, &prop1, 0);
        }
        if (rc_vmm_reserve == 0 && rc_vmm_create0 == 0 && rc_vmm_create1 == 0) {
            rc_vmm_map0 = p_cuMemMap(va, chunk_size, 0, h0, 0);
            rc_vmm_map1 = p_cuMemMap(va + chunk_size, chunk_size, 0, h1, 0);
        }
        if (rc_vmm_map0 == 0 && rc_vmm_map1 == 0) {
            CUmemAccessDesc_local acc[2];
            memset(acc, 0, sizeof(acc));
            acc[0].location.type = CU_MEM_LOCATION_TYPE_DEVICE;
            acc[0].location.id = dev0;
            acc[0].flags = CU_MEM_ACCESS_FLAGS_PROT_READWRITE;
            acc[1].location.type = CU_MEM_LOCATION_TYPE_DEVICE;
            acc[1].location.id = dev1;
            acc[1].flags = CU_MEM_ACCESS_FLAGS_PROT_READWRITE;
            rc_vmm_setaccess = p_cuMemSetAccess(va, total_vmm_bytes, acc, 2);

            CUmemLocation_local loc0 = { CU_MEM_LOCATION_TYPE_DEVICE, dev0 };
            CUmemLocation_local loc1 = { CU_MEM_LOCATION_TYPE_DEVICE, dev1 };
            rc_vmm_getaccess_00 = p_cuMemGetAccess(&ga_00, &loc0, va);
            rc_vmm_getaccess_01 = p_cuMemGetAccess(&ga_01, &loc1, va);
            rc_vmm_getaccess_10 = p_cuMemGetAccess(&ga_10, &loc0, va + chunk_size);
            rc_vmm_getaccess_11 = p_cuMemGetAccess(&ga_11, &loc1, va + chunk_size);
        }

        if (rc_vmm_setaccess == 0) {
            uint32_t count = (uint32_t)(total_vmm_bytes / sizeof(uint32_t));
            uint32_t w_xor = 0xA5A55A5Au;
            uint32_t w_mul = 2654435761u;
            uint32_t t_xor = 0x3C3CC3C3u;
            uint32_t t_add = 0x13579BDFu;
            unsigned int block = 256u;
            unsigned int grid = (count + block - 1u) / block;

            /* GPU 0 writes to BOTH local GPU 0 half and remote GPU 1 half */
            rc_vmm_launch0 = p_cuCtxSetCurrent(ctx0);
            if (rc_vmm_launch0 == 0) {
                void *args0[] = { &va, &count, &w_xor, &w_mul };
                rc_vmm_launch0 = p_cuLaunchKernel(fn_w0, grid, 1, 1, block, 1, 1, 0, NULL, args0, NULL);
            }
            if (rc_vmm_launch0 == 0) {
                rc_vmm_sync0 = p_cuCtxSynchronize();
            }

            /* GPU 1 reads BOTH remote GPU 0 half and local GPU 1 half, transforms, writes back */
            if (rc_vmm_sync0 == 0) {
                rc_vmm_launch1 = p_cuCtxSetCurrent(ctx1);
                if (rc_vmm_launch1 == 0) {
                    void *args1[] = { &va, &count, &t_xor, &t_add };
                    rc_vmm_launch1 = p_cuLaunchKernel(fn_t1, grid, 1, 1, block, 1, 1, 0, NULL, args1, NULL);
                }
                if (rc_vmm_launch1 == 0) {
                    rc_vmm_sync1 = p_cuCtxSynchronize();
                }
            }

            if (rc_vmm_sync1 == 0) {
                uint32_t *h_out = (uint32_t *)malloc(total_vmm_bytes);
                uint32_t *h_exp = (uint32_t *)malloc(total_vmm_bytes);
                if (h_out && h_exp) {
                    memset(h_out, 0, total_vmm_bytes);
                    rc_vmm_dtoh = p_cuCtxSetCurrent(ctx0);
                    if (rc_vmm_dtoh == 0) {
                        rc_vmm_dtoh = p_cuMemcpyDtoH_v2(h_out, va, total_vmm_bytes);
                    }
                    if (rc_vmm_dtoh == 0) {
                        int mism = 0;
                        for (uint32_t i = 0; i < count; i++) {
                            h_exp[i] = expected_elem(i, w_xor, w_mul, t_xor, t_add);
                            if (h_out[i] != h_exp[i]) mism++;
                        }
                        vmm_p2p_mismatches = mism;
                        vmm_p2p_digest = fnv1a_64(h_out, total_vmm_bytes);
                        vmm_p2p_expected_digest = fnv1a_64(h_exp, total_vmm_bytes);
                        vmm_p2p_ok = (mism == 0 &&
                                      rc_vmm_getaccess_00 == 0 &&
                                      rc_vmm_getaccess_01 == 0 &&
                                      rc_vmm_getaccess_10 == 0 &&
                                      rc_vmm_getaccess_11 == 0 &&
                                      ga_00 == CU_MEM_ACCESS_FLAGS_PROT_READWRITE &&
                                      ga_01 == CU_MEM_ACCESS_FLAGS_PROT_READWRITE &&
                                      ga_10 == CU_MEM_ACCESS_FLAGS_PROT_READWRITE &&
                                      ga_11 == CU_MEM_ACCESS_FLAGS_PROT_READWRITE);
                    }
                }
                free(h_out);
                free(h_exp);
            }
        }

        if (rc_vmm_map0 == 0 && rc_vmm_map1 == 0) {
            rc_vmm_unmap = p_cuMemUnmap(va, total_vmm_bytes);
        } else if (rc_vmm_map0 == 0) {
            rc_vmm_unmap = p_cuMemUnmap(va, chunk_size);
        } else if (rc_vmm_map1 == 0) {
            rc_vmm_unmap = p_cuMemUnmap(va + chunk_size, chunk_size);
        }
        if (rc_vmm_create0 == 0) rc_vmm_rel0 = p_cuMemRelease(h0);
        if (rc_vmm_create1 == 0) rc_vmm_rel1 = p_cuMemRelease(h1);
        if (rc_vmm_reserve == 0) rc_vmm_freeva = p_cuMemAddressFree(va, total_vmm_bytes);
        if (rc_vmm_unmap != 0 || rc_vmm_rel0 != 0 || rc_vmm_rel1 != 0 || rc_vmm_freeva != 0) {
            vmm_p2p_ok = 0;
        }
    }

    /* =====================================================================
     * TEST 2a: VMM POSIX FD Export / Import IPC (cuMemExportToShareableHandle)
     * ===================================================================== */
    CUresult rc_fd_create = -1, rc_fd_export = -1, rc_fd_import = -1;
    CUresult rc_fd_map_exp = -1, rc_fd_map_imp = -1;
    CUresult rc_fd_set_exp = -1, rc_fd_set_imp = -1;
    CUresult rc_fd_launch0 = -1, rc_fd_sync0 = -1;
    CUresult rc_fd_launch1 = -1, rc_fd_sync1 = -1;
    CUresult rc_fd_dtoh = -1;
    CUresult rc_fd_teardown = 0;
    int vmm_ipc_fd_ok = 0;
    int vmm_ipc_fd_mismatches = -1;
    uint64_t vmm_ipc_fd_digest = 0;
    uint64_t vmm_ipc_fd_expected_digest = 0;

    if (setup_ok && chunk_size > 0) {
        CUmemAllocationProp_local prop_fd;
        memset(&prop_fd, 0, sizeof(prop_fd));
        prop_fd.type = CU_MEM_ALLOCATION_TYPE_PINNED;
        prop_fd.requestedHandleTypes = CU_MEM_HANDLE_TYPE_POSIX_FILE_DESCRIPTOR;
        prop_fd.location.type = CU_MEM_LOCATION_TYPE_DEVICE;
        prop_fd.location.id = dev0;

        CUmemGenericAllocationHandle h_exp = 0, h_imp = 0;
        int share_fd = -1;
        rc_fd_create = p_cuMemCreate(&h_exp, chunk_size, &prop_fd, 0);
        if (rc_fd_create == 0) {
            rc_fd_export = p_cuMemExportToShareableHandle(
                &share_fd, h_exp, CU_MEM_HANDLE_TYPE_POSIX_FILE_DESCRIPTOR, 0);
        }
        if (rc_fd_export == 0 && share_fd >= 0) {
            rc_fd_import = p_cuMemImportFromShareableHandle(
                &h_imp, (void *)(uintptr_t)share_fd, CU_MEM_HANDLE_TYPE_POSIX_FILE_DESCRIPTOR);
        }
        if (rc_fd_import == 0) {
            CUdeviceptr va_exp = 0, va_imp = 0;
            CUresult r1 = p_cuMemAddressReserve(&va_exp, chunk_size, 0, 0, 0);
            CUresult r2 = p_cuMemAddressReserve(&va_imp, chunk_size, 0, 0, 0);
            if (r1 == 0 && r2 == 0) {
                rc_fd_map_exp = p_cuMemMap(va_exp, chunk_size, 0, h_exp, 0);
                rc_fd_map_imp = p_cuMemMap(va_imp, chunk_size, 0, h_imp, 0);
                if (rc_fd_map_exp == 0 && rc_fd_map_imp == 0) {
                    CUmemAccessDesc_local acc0 = { { CU_MEM_LOCATION_TYPE_DEVICE, dev0 }, CU_MEM_ACCESS_FLAGS_PROT_READWRITE };
                    CUmemAccessDesc_local acc1 = { { CU_MEM_LOCATION_TYPE_DEVICE, dev1 }, CU_MEM_ACCESS_FLAGS_PROT_READWRITE };
                    rc_fd_set_exp = p_cuMemSetAccess(va_exp, chunk_size, &acc0, 1);
                    rc_fd_set_imp = p_cuMemSetAccess(va_imp, chunk_size, &acc1, 1);
                }
                if (rc_fd_set_exp == 0 && rc_fd_set_imp == 0) {
                    uint32_t count = (uint32_t)(chunk_size / sizeof(uint32_t));
                    uint32_t w_xor = 0x55AA33CCu;
                    uint32_t w_mul = 2246822519u;
                    uint32_t t_xor = 0xF0F00F0Fu;
                    uint32_t t_add = 0x2468ACE0u;
                    unsigned int block = 256u;
                    unsigned int grid = (count + block - 1u) / block;

                    rc_fd_launch0 = p_cuCtxSetCurrent(ctx0);
                    if (rc_fd_launch0 == 0) {
                        void *args0[] = { &va_exp, &count, &w_xor, &w_mul };
                        rc_fd_launch0 = p_cuLaunchKernel(fn_w0, grid, 1, 1, block, 1, 1, 0, NULL, args0, NULL);
                    }
                    if (rc_fd_launch0 == 0) rc_fd_sync0 = p_cuCtxSynchronize();

                    if (rc_fd_sync0 == 0) {
                        rc_fd_launch1 = p_cuCtxSetCurrent(ctx1);
                        if (rc_fd_launch1 == 0) {
                            void *args1[] = { &va_imp, &count, &t_xor, &t_add };
                            rc_fd_launch1 = p_cuLaunchKernel(fn_t1, grid, 1, 1, block, 1, 1, 0, NULL, args1, NULL);
                        }
                        if (rc_fd_launch1 == 0) rc_fd_sync1 = p_cuCtxSynchronize();
                    }

                    if (rc_fd_sync1 == 0) {
                        uint32_t *h_out = (uint32_t *)malloc(chunk_size);
                        uint32_t *h_exp_buf = (uint32_t *)malloc(chunk_size);
                        if (h_out && h_exp_buf) {
                            memset(h_out, 0, chunk_size);
                            rc_fd_dtoh = p_cuCtxSetCurrent(ctx0);
                            if (rc_fd_dtoh == 0) {
                                rc_fd_dtoh = p_cuMemcpyDtoH_v2(h_out, va_exp, chunk_size);
                            }
                            if (rc_fd_dtoh == 0) {
                                int mism = 0;
                                for (uint32_t i = 0; i < count; i++) {
                                    h_exp_buf[i] = expected_elem(i, w_xor, w_mul, t_xor, t_add);
                                    if (h_out[i] != h_exp_buf[i]) mism++;
                                }
                                vmm_ipc_fd_mismatches = mism;
                                vmm_ipc_fd_digest = fnv1a_64(h_out, chunk_size);
                                vmm_ipc_fd_expected_digest = fnv1a_64(h_exp_buf, chunk_size);
                                vmm_ipc_fd_ok = (mism == 0);
                            }
                        }
                        free(h_out);
                        free(h_exp_buf);
                    }
                }
                if (rc_fd_map_exp == 0) record_first_rc(&rc_fd_teardown, p_cuMemUnmap(va_exp, chunk_size));
                if (rc_fd_map_imp == 0) record_first_rc(&rc_fd_teardown, p_cuMemUnmap(va_imp, chunk_size));
            }
            if (r1 == 0) record_first_rc(&rc_fd_teardown, p_cuMemAddressFree(va_exp, chunk_size));
            if (r2 == 0) record_first_rc(&rc_fd_teardown, p_cuMemAddressFree(va_imp, chunk_size));
            record_first_rc(&rc_fd_teardown, p_cuMemRelease(h_imp));
        }
        if (share_fd >= 0 && close(share_fd) != 0) {
            record_first_rc(&rc_fd_teardown, -errno);
        }
        if (rc_fd_create == 0) record_first_rc(&rc_fd_teardown, p_cuMemRelease(h_exp));
        if (rc_fd_teardown != 0) vmm_ipc_fd_ok = 0;
    }

    /* =====================================================================
     * TEST 2b: Multi-GPU Stream-Ordered Pool (cuMemAllocAsync + cuMemPoolSetAccess)
     * ===================================================================== */
    CUresult rc_pool_get = -1, rc_pool_setaccess = -1, rc_pool_getaccess = -1;
    int pool_access_flags = -1;
    CUresult rc_pool_alloc = -1, rc_pool_launch0 = -1, rc_pool_launch1 = -1;
    CUresult rc_pool_dtoh = -1, rc_pool_free = -1, rc_pool_sync0 = -1, rc_pool_sync1 = -1;
    CUresult rc_pool_teardown = 0;
    int pool_p2p_mismatches = -1;
    int pool_p2p_ok = 0;
    uint64_t pool_p2p_digest = 0;
    uint64_t pool_p2p_expected_digest = 0;

    if (setup_ok) {
        CUmemoryPool pool0 = NULL;
        CUstream stream0 = NULL, stream1 = NULL;
        CUevent ev0 = NULL, ev1 = NULL;
        const size_t pool_bytes = 1024u * 1024u; /* 1 MiB */
        uint32_t count = (uint32_t)(pool_bytes / sizeof(uint32_t));
        uint32_t w_xor = 0x12345678u;
        uint32_t w_mul = 3266489917u;
        uint32_t t_xor = 0x9ABCDEF0u;
        uint32_t t_add = 0xCAFEBABEu;
        unsigned int block = 256u;
        unsigned int grid = (count + block - 1u) / block;

        rc_pool_get = p_cuCtxSetCurrent(ctx0);
        if (rc_pool_get == 0) {
            rc_pool_get = p_cuDeviceGetDefaultMemPool(&pool0, dev0);
        }
        if (rc_pool_get == 0) {
            CUmemAccessDesc_local acc1;
            memset(&acc1, 0, sizeof(acc1));
            acc1.location.type = CU_MEM_LOCATION_TYPE_DEVICE;
            acc1.location.id = dev1;
            acc1.flags = CU_MEM_ACCESS_FLAGS_PROT_READWRITE;
            rc_pool_setaccess = p_cuMemPoolSetAccess(pool0, &acc1, 1);

            CUmemLocation_local loc1 = { CU_MEM_LOCATION_TYPE_DEVICE, dev1 };
            rc_pool_getaccess = p_cuMemPoolGetAccess(&pool_access_flags, pool0, &loc1);
        }

        if (rc_pool_setaccess == 0) {
            CUdeviceptr d_pool = 0;
            int d_pool_free_attempted = 0;
            int gpu1_launched = 0;
            int stream1_synced = 0;
            CUresult rs0 = p_cuCtxSetCurrent(ctx0);
            CUresult re0 = -1;
            if (rs0 == 0) {
                rs0 = p_cuStreamCreate(&stream0, 0);
                re0 = p_cuEventCreate(&ev0, 0);
            }
            CUresult rs1 = p_cuCtxSetCurrent(ctx1);
            CUresult re1 = -1;
            if (rs1 == 0) {
                rs1 = p_cuStreamCreate(&stream1, 0);
                re1 = p_cuEventCreate(&ev1, 0);
            }

            if (rs0 == 0 && re0 == 0 && rs1 == 0 && re1 == 0) {
                rc_pool_alloc = p_cuCtxSetCurrent(ctx0);
                if (rc_pool_alloc == 0) {
                    rc_pool_alloc = p_cuMemAllocAsync(&d_pool, pool_bytes, stream0);
                }
                if (rc_pool_alloc == 0) {
                    void *args0[] = { &d_pool, &count, &w_xor, &w_mul };
                    rc_pool_launch0 = p_cuLaunchKernel(fn_w0, grid, 1, 1, block, 1, 1, 0, stream0, args0, NULL);
                    CUresult rc_ev0 = (rc_pool_launch0 == 0) ? p_cuEventRecord(ev0, stream0) : -1;

                    CUresult rc_wait0 = -1;
                    if (rc_ev0 == 0) {
                        rc_wait0 = p_cuCtxSetCurrent(ctx1);
                        if (rc_wait0 == 0) {
                            rc_wait0 = p_cuStreamWaitEvent(stream1, ev0, 0);
                        }
                    }
                    if (rc_wait0 == 0) {
                        void *args1[] = { &d_pool, &count, &t_xor, &t_add };
                        rc_pool_launch1 = p_cuLaunchKernel(fn_t1, grid, 1, 1, block, 1, 1, 0, stream1, args1, NULL);
                    }
                    gpu1_launched = (rc_pool_launch1 == 0);
                    CUresult rc_ev1 = gpu1_launched ? p_cuEventRecord(ev1, stream1) : -1;

                    rc_pool_sync1 = 0;
                    if (gpu1_launched && rc_ev1 != 0) {
                        stream1_synced = drain_stream(ctx1, stream1, p_cuCtxSetCurrent,
                                                      p_cuStreamSynchronize, &rc_pool_sync1);
                    }

                    uint32_t *h_out = (uint32_t *)malloc(pool_bytes);
                    uint32_t *h_exp = (uint32_t *)malloc(pool_bytes);
                    CUresult rc_ctx0 = p_cuCtxSetCurrent(ctx0);
                    CUresult rc_wait1 = -1;
                    if (rc_ctx0 == 0 && rc_ev1 == 0) {
                        rc_wait1 = p_cuStreamWaitEvent(stream0, ev1, 0);
                    }
                    if (gpu1_launched && !stream1_synced && (rc_ev1 != 0 || rc_wait1 != 0)) {
                        stream1_synced = drain_stream(ctx1, stream1, p_cuCtxSetCurrent,
                                                      p_cuStreamSynchronize, &rc_pool_sync1);
                        rc_ctx0 = p_cuCtxSetCurrent(ctx0);
                    }
                    if (rc_ctx0 == 0) {
                        if (h_out && h_exp && rc_wait1 == 0 && rc_ev1 == 0) {
                            memset(h_out, 0, pool_bytes);
                            rc_pool_dtoh = p_cuMemcpyDtoHAsync_v2(h_out, d_pool, pool_bytes, stream0);
                        }
                        if (!gpu1_launched || stream1_synced || (rc_ev1 == 0 && rc_wait1 == 0)) {
                            d_pool_free_attempted = 1;
                            rc_pool_free = p_cuMemFreeAsync(d_pool, stream0);
                        }
                        rc_pool_sync0 = p_cuStreamSynchronize(stream0);
                    }
                    if (!stream1_synced) {
                        stream1_synced = drain_stream(ctx1, stream1, p_cuCtxSetCurrent,
                                                      p_cuStreamSynchronize, &rc_pool_sync1);
                    }

                    if (h_out && h_exp &&
                        rc_pool_getaccess == 0 &&
                        rc_ev0 == 0 && rc_wait0 == 0 && rc_ev1 == 0 && rc_wait1 == 0 &&
                        rc_pool_launch0 == 0 && rc_pool_launch1 == 0 &&
                        rc_pool_dtoh == 0 && rc_pool_free == 0 &&
                        rc_pool_sync0 == 0 && rc_pool_sync1 == 0) {
                        int mism = 0;
                        for (uint32_t i = 0; i < count; i++) {
                            h_exp[i] = expected_elem(i, w_xor, w_mul, t_xor, t_add);
                            if (h_out[i] != h_exp[i]) mism++;
                        }
                        pool_p2p_mismatches = mism;
                        pool_p2p_digest = fnv1a_64(h_out, pool_bytes);
                        pool_p2p_expected_digest = fnv1a_64(h_exp, pool_bytes);
                        pool_p2p_ok = (mism == 0 &&
                                       pool_access_flags == CU_MEM_ACCESS_FLAGS_PROT_READWRITE);
                    }
                    free(h_out);
                    free(h_exp);
                }
            }

            if (gpu1_launched && !stream1_synced) {
                stream1_synced = drain_stream(ctx1, stream1, p_cuCtxSetCurrent,
                                              p_cuStreamSynchronize, &rc_pool_teardown);
            }
            if (ev0 || stream0 || (d_pool && !d_pool_free_attempted)) {
                CUresult tr = p_cuCtxSetCurrent(ctx0);
                record_first_rc(&rc_pool_teardown, tr);
                if (tr == 0) {
                    if (d_pool && !d_pool_free_attempted && (!gpu1_launched || stream1_synced)) {
                        d_pool_free_attempted = 1;
                        record_first_rc(&rc_pool_teardown, p_cuMemFreeAsync(d_pool, stream0));
                        record_first_rc(&rc_pool_teardown, p_cuStreamSynchronize(stream0));
                    }
                    if (ev0) record_first_rc(&rc_pool_teardown, p_cuEventDestroy_v2(ev0));
                    if (stream0) record_first_rc(&rc_pool_teardown, p_cuStreamDestroy_v2(stream0));
                }
            }
            if (ev1 || stream1) {
                CUresult tr = p_cuCtxSetCurrent(ctx1);
                record_first_rc(&rc_pool_teardown, tr);
                if (tr == 0) {
                    if (ev1) record_first_rc(&rc_pool_teardown, p_cuEventDestroy_v2(ev1));
                    if (stream1) record_first_rc(&rc_pool_teardown, p_cuStreamDestroy_v2(stream1));
                }
            }
            if (rc_pool_teardown != 0) pool_p2p_ok = 0;
        }
    }

    CUresult rc_teardown = 0;
    if (mod0) {
        CUresult tr = p_cuCtxSetCurrent(ctx0);
        record_first_rc(&rc_teardown, tr);
        if (tr == 0) record_first_rc(&rc_teardown, p_cuModuleUnload(mod0));
    }
    if (ctx0) record_first_rc(&rc_teardown, p_cuCtxDestroy_v2(ctx0));
    if (mod1) {
        CUresult tr = p_cuCtxSetCurrent(ctx1);
        record_first_rc(&rc_teardown, tr);
        if (tr == 0) record_first_rc(&rc_teardown, p_cuModuleUnload(mod1));
    }
    if (ctx1) record_first_rc(&rc_teardown, p_cuCtxDestroy_v2(ctx1));

    int passed = setup_ok && vmm_p2p_ok && pool_p2p_ok &&
                 (!attr_fd0 || vmm_ipc_fd_ok) && rc_teardown == 0;

    printf("{\"passed\":%s,\"rc_init\":%d,\"rc_count\":%d,\"rc_teardown\":%d,\"device_count\":%d,"
           "\"bdf0\":\"%s\",\"bdf1\":\"%s\",\"can_p2p_01\":%d,\"can_p2p_10\":%d,"
           "\"attr_fd0\":%d,\"attr_fd1\":%d,\"attr_pool0\":%d,\"attr_pool1\":%d,"
           "\"vmm_p2p_ok\":%s,\"vmm_p2p_digest\":\"0x%016llx\",\"vmm_p2p_expected_digest\":\"0x%016llx\","
           "\"vmm_p2p_mismatches\":%d,\"vmm_gran0\":%zu,\"vmm_gran1\":%zu,\"vmm_total_bytes\":%zu,"
           "\"vmm_rcs\":{\"gran0\":%d,\"gran1\":%d,\"reserve\":%d,\"create0\":%d,\"create1\":%d,"
           "\"map0\":%d,\"map1\":%d,\"setaccess\":%d,\"ga00\":%llu,\"ga01\":%llu,\"ga10\":%llu,\"ga11\":%llu,"
           "\"launch0\":%d,\"sync0\":%d,\"launch1\":%d,\"sync1\":%d,\"dtoh\":%d,"
           "\"unmap\":%d,\"rel0\":%d,\"rel1\":%d,\"freeva\":%d},"
           "\"vmm_ipc_fd_ok\":%s,\"vmm_ipc_fd_digest\":\"0x%016llx\",\"vmm_ipc_fd_expected_digest\":\"0x%016llx\","
           "\"vmm_ipc_fd_mismatches\":%d,"
           "\"vmm_ipc_fd_rcs\":{\"create\":%d,\"export\":%d,\"import\":%d,\"map_exp\":%d,\"map_imp\":%d,"
           "\"set_exp\":%d,\"set_imp\":%d,\"launch0\":%d,\"sync0\":%d,\"launch1\":%d,\"sync1\":%d,\"dtoh\":%d,\"teardown\":%d},"
           "\"pool_p2p_ok\":%s,\"pool_p2p_digest\":\"0x%016llx\",\"pool_p2p_expected_digest\":\"0x%016llx\","
           "\"pool_p2p_mismatches\":%d,\"pool_access_flags\":%d,"
           "\"pool_rcs\":{\"get\":%d,\"setaccess\":%d,\"getaccess\":%d,\"alloc\":%d,"
           "\"launch0\":%d,\"launch1\":%d,\"dtoh\":%d,\"free\":%d,\"sync0\":%d,\"sync1\":%d,\"teardown\":%d}}\n",
           passed ? "true" : "false", rc_init, rc_count, rc_teardown, dev_count,
           bdf0, bdf1, can_p2p_01, can_p2p_10,
           attr_fd0, attr_fd1, attr_pool0, attr_pool1,
           vmm_p2p_ok ? "true" : "false",
           (unsigned long long)vmm_p2p_digest, (unsigned long long)vmm_p2p_expected_digest,
           vmm_p2p_mismatches, gran0, gran1, total_vmm_bytes,
           rc_vmm_gran0, rc_vmm_gran1, rc_vmm_reserve, rc_vmm_create0, rc_vmm_create1,
           rc_vmm_map0, rc_vmm_map1, rc_vmm_setaccess, ga_00, ga_01, ga_10, ga_11,
           rc_vmm_launch0, rc_vmm_sync0, rc_vmm_launch1, rc_vmm_sync1, rc_vmm_dtoh,
           rc_vmm_unmap, rc_vmm_rel0, rc_vmm_rel1, rc_vmm_freeva,
           vmm_ipc_fd_ok ? "true" : "false",
           (unsigned long long)vmm_ipc_fd_digest, (unsigned long long)vmm_ipc_fd_expected_digest,
           vmm_ipc_fd_mismatches,
           rc_fd_create, rc_fd_export, rc_fd_import, rc_fd_map_exp, rc_fd_map_imp,
           rc_fd_set_exp, rc_fd_set_imp, rc_fd_launch0, rc_fd_sync0, rc_fd_launch1, rc_fd_sync1, rc_fd_dtoh, rc_fd_teardown,
           pool_p2p_ok ? "true" : "false",
           (unsigned long long)pool_p2p_digest, (unsigned long long)pool_p2p_expected_digest,
           pool_p2p_mismatches, pool_access_flags,
           rc_pool_get, rc_pool_setaccess, rc_pool_getaccess, rc_pool_alloc,
           rc_pool_launch0, rc_pool_launch1, rc_pool_dtoh, rc_pool_free, rc_pool_sync0, rc_pool_sync1, rc_pool_teardown);

    return passed ? 0 : 1;
}
