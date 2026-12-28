/* Simultaneous N-way cyclic P2P read stress test (512 KiB per GPU in a single
 * concurrent wave, 0->1->2->3->0 with no bipartite splitting) to verify hardware
 * GV100 PCIe P2P Mailbox (`NV_MMU_VER2_PTE_APERTURE_PEER_MEMORY`) eliminates
 * PCIe Non-Posted BAR1 Read completion timeouts (`0xffffffff`).
 *
 * Build: cc -O2 -Wall -Wextra tools/cuda_p2p_cyclic_read_stress.c -ldl -o target/hardware-hello/cuda-p2p-cyclic-read-stress
 */
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "cuda_ptx_target.h"

#define MAX_GPUS 16
#define WORDS (131072u) /* 512 KiB = 131072 x u32 */
#define BYTES ((size_t)WORDS * sizeof(uint32_t))
#define ROUNDS 8

enum { CUDA_ERROR_PEER_ACCESS_UNSUPPORTED = 217 };

typedef int CUresult;
typedef int CUdevice;
typedef void *CUcontext;
typedef void *CUmodule;
typedef void *CUfunction;
typedef uint64_t CUdeviceptr;

static const char PTX_MODULE[] =
    ".version 6.0\n"
    ".target sm_70\n"
    ".address_size 64\n"
    "\n"
    ".visible .entry p2p_cyclic_read(\n"
    "    .param .u64 peer_src_ptr,\n"
    "    .param .u64 local_dst_ptr,\n"
    "    .param .u32 round_xor,\n"
    "    .param .u32 count\n"
    ") {\n"
    "    .reg .u32 %r<9>;\n"
    "    .reg .u64 %rd<6>;\n"
    "    .reg .pred %p<2>;\n"
    "    mov.u32 %r1, %ctaid.x;\n"
    "    mov.u32 %r2, %ntid.x;\n"
    "    mov.u32 %r3, %tid.x;\n"
    "    mad.lo.u32 %r4, %r1, %r2, %r3;\n"
    "    ld.param.u32 %r5, [count];\n"
    "    setp.ge.u32 %p1, %r4, %r5;\n"
    "    @%p1 bra DONE;\n"
    "    ld.param.u64 %rd1, [peer_src_ptr];\n"
    "    ld.param.u64 %rd2, [local_dst_ptr];\n"
    "    ld.param.u32 %r6, [round_xor];\n"
    "    mul.wide.u32 %rd3, %r4, 4;\n"
    "    add.u64 %rd4, %rd1, %rd3;\n"
    "    add.u64 %rd5, %rd2, %rd3;\n"
    "    ld.global.u32 %r7, [%rd4];\n"
    "    xor.b32 %r8, %r7, %r6;\n"
    "    st.global.u32 [%rd5], %r8;\n"
    "DONE:\n"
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

#define LOAD_SYM(handle, name, ret, args)                  \
    typedef ret (*fn_##name##_t) args;                     \
    fn_##name##_t p_##name = (fn_##name##_t)dlsym(handle, #name); \
    if (!p_##name) {                                       \
        fprintf(stderr, "missing symbol %s\n", #name);     \
        dlclose(handle);                                   \
        return 2;                                          \
    }

/* Name failed calls in the main test chain; the optional PTX capability query falls back
 * independently. Early failures otherwise leave zero mismatches and digests (#522). */
static CUresult report(CUresult rc, const char *call, int gpu) {
    if (rc != 0) fprintf(stderr, "GPU %d: %s failed with %d\n", gpu, call, rc);
    return rc;
}
#define CALL(gpu, name, args) report(p_##name args, #name, gpu)

static void record_teardown(CUresult *first_err, CUresult rc) {
    if (rc != 0 && *first_err == 0) *first_err = rc;
}

int main(void) {
    void *lib = dlopen("libcuda.so.1", RTLD_NOW | RTLD_LOCAL);
    if (!lib) {
        fprintf(stderr, "dlopen libcuda.so.1 failed: %s\n", dlerror());
        return 2;
    }
    LOAD_SYM(lib, cuInit, CUresult, (unsigned int));
    LOAD_SYM(lib, cuDeviceGetCount, CUresult, (int *));
    LOAD_SYM(lib, cuDeviceGet, CUresult, (CUdevice *, int));
    LOAD_SYM(lib, cuCtxCreate_v2, CUresult, (CUcontext *, unsigned int, CUdevice));
    LOAD_SYM(lib, cuCtxDestroy_v2, CUresult, (CUcontext));
    LOAD_SYM(lib, cuCtxSetCurrent, CUresult, (CUcontext));
    LOAD_SYM(lib, cuCtxSynchronize, CUresult, (void));
    LOAD_SYM(lib, cuMemAlloc_v2, CUresult, (CUdeviceptr *, size_t));
    LOAD_SYM(lib, cuMemFree_v2, CUresult, (CUdeviceptr));
    LOAD_SYM(lib, cuMemcpyHtoD_v2, CUresult, (CUdeviceptr, const void *, size_t));
    LOAD_SYM(lib, cuMemcpyDtoH_v2, CUresult, (void *, CUdeviceptr, size_t));
    LOAD_SYM(lib, cuModuleLoadData, CUresult, (CUmodule *, const void *));
    LOAD_SYM(lib, cuModuleGetFunction, CUresult, (CUfunction *, CUmodule, const char *));
    LOAD_SYM(lib, cuModuleUnload, CUresult, (CUmodule));
    LOAD_SYM(lib, cuLaunchKernel, CUresult,
             (CUfunction, unsigned int, unsigned int, unsigned int,
              unsigned int, unsigned int, unsigned int, unsigned int,
              void *, void **, void **));
    LOAD_SYM(lib, cuDeviceCanAccessPeer, CUresult, (int *, CUdevice, CUdevice));
    LOAD_SYM(lib, cuCtxEnablePeerAccess, CUresult, (CUcontext, unsigned int));
    LOAD_SYM(lib, cuCtxDisablePeerAccess, CUresult, (CUcontext));

    CUresult rc = CALL(-1, cuInit, (0));
    int ngpus = 0;
    if (rc == 0) rc = CALL(-1, cuDeviceGetCount, (&ngpus));
    if (rc != 0 || ngpus < 2 || ngpus > MAX_GPUS) {
        printf("{\"passed\":false,\"rc\":%d,\"device_count\":%d}\n", rc, ngpus);
        dlclose(lib);
        return 1;
    }

    CUdevice devs[MAX_GPUS];
    CUcontext ctxs[MAX_GPUS];
    CUmodule mods[MAX_GPUS];
    CUfunction fns[MAX_GPUS];
    CUdeviceptr d_src[MAX_GPUS];
    CUdeviceptr d_dst[MAX_GPUS];
    memset(ctxs, 0, sizeof(ctxs));
    memset(mods, 0, sizeof(mods));
    memset(d_src, 0, sizeof(d_src));
    memset(d_dst, 0, sizeof(d_dst));

    uint32_t *h_buf = (uint32_t *)malloc(BYTES);
    uint32_t *h_out = (uint32_t *)malloc(BYTES);
    if (!h_buf || !h_out) {
        fprintf(stderr, "malloc(%zu) failed\n", (size_t)BYTES);
        free(h_buf);
        free(h_out);
        dlclose(lib);
        return 2;
    }

    for (int g = 0; g < ngpus && rc == 0; g++) {
        rc = CALL(g, cuDeviceGet, (&devs[g], g));
        if (rc == 0) rc = CALL(g, cuCtxCreate_v2, (&ctxs[g], 0, devs[g]));
        /* One copy per GPU: their architectures can differ. */
        char ptx[sizeof(PTX_MODULE)];
        memcpy(ptx, PTX_MODULE, sizeof(ptx));
        if (rc == 0) ptx_retarget_for_device(ptx, devs[g]);
        if (rc == 0) rc = CALL(g, cuModuleLoadData, (&mods[g], ptx));
        if (rc == 0) rc = CALL(g, cuModuleGetFunction, (&fns[g], mods[g], "p2p_cyclic_read"));
        if (rc == 0) rc = CALL(g, cuMemAlloc_v2, (&d_src[g], BYTES));
        if (rc == 0) rc = CALL(g, cuMemAlloc_v2, (&d_dst[g], BYTES));
        if (rc == 0) {
            for (uint32_t i = 0; i < WORDS; i++) {
                h_buf[i] = ((uint32_t)(g + 1) << 24) ^ (i * 2654435761u) ^ 0x5a3c9617u;
            }
            rc = CALL(g, cuMemcpyHtoD_v2, (d_src[g], h_buf, BYTES));
        }
    }

    int unsupported_source = -1, unsupported_peer = -1;
    int peer_enabled[MAX_GPUS];
    memset(peer_enabled, 0, sizeof(peer_enabled));
    for (int g = 0; g < ngpus && rc == 0; g++) {
        int peer = (g + 1) % ngpus;
        int can = 0;
        rc = CALL(g, cuDeviceCanAccessPeer, (&can, devs[g], devs[peer]));
        if (rc == 0 && !can) {
            unsupported_source = g;
            unsupported_peer = peer;
            fprintf(stderr, "Peer access is unsupported from GPU %d to GPU %d\n", g, peer);
            rc = CUDA_ERROR_PEER_ACCESS_UNSUPPORTED;
        }
        if (rc == 0) rc = CALL(g, cuCtxSetCurrent, (ctxs[g]));
        if (rc == 0) rc = CALL(g, cuCtxEnablePeerAccess, (ctxs[peer], 0));
        if (rc == 0) peer_enabled[g] = 1;
    }

    int total_mismatches = 0;
    int total_ff_timeouts = 0;
    int per_gpu_mismatches[MAX_GPUS];
    int per_gpu_ff[MAX_GPUS];
    uint64_t per_gpu_digest[MAX_GPUS];
    memset(per_gpu_mismatches, 0, sizeof(per_gpu_mismatches));
    memset(per_gpu_ff, 0, sizeof(per_gpu_ff));
    memset(per_gpu_digest, 0, sizeof(per_gpu_digest));

    for (int round = 0; round < ROUNDS && rc == 0; round++) {
        uint32_t rxor = 0x13579bdfu * (uint32_t)(round + 1);
        /* Single simultaneous wave: all N GPUs launch concurrent reads from (g+1)%N! */
        for (int g = 0; g < ngpus && rc == 0; g++) {
            int peer = (g + 1) % ngpus;
            rc = CALL(g, cuCtxSetCurrent, (ctxs[g]));
            if (rc == 0) {
                uint32_t cnt = WORDS;
                CUdeviceptr src_ptr = d_src[peer];
                void *params[4] = {&src_ptr, &d_dst[g], &rxor, &cnt};
                rc = CALL(g, cuLaunchKernel, (fns[g], WORDS / 256, 1, 1, 256, 1, 1, 0, NULL, params, NULL));
            }
        }
        for (int g = 0; g < ngpus && rc == 0; g++) {
            rc = CALL(g, cuCtxSetCurrent, (ctxs[g]));
            if (rc == 0) rc = CALL(g, cuCtxSynchronize, ());
        }
        for (int g = 0; g < ngpus && rc == 0; g++) {
            int peer = (g + 1) % ngpus;
            rc = CALL(g, cuCtxSetCurrent, (ctxs[g]));
            if (rc == 0) rc = CALL(g, cuMemcpyDtoH_v2, (h_out, d_dst[g], BYTES));
            if (rc == 0) {
                for (uint32_t i = 0; i < WORDS; i++) {
                    uint32_t exp = (((uint32_t)(peer + 1) << 24) ^ (i * 2654435761u) ^ 0x5a3c9617u) ^ rxor;
                    if (h_out[i] != exp) {
                        per_gpu_mismatches[g]++;
                        total_mismatches++;
                        if ((h_out[i] ^ rxor) == 0xffffffffu) {
                            per_gpu_ff[g]++;
                            total_ff_timeouts++;
                        }
                    }
                }
                if (round == ROUNDS - 1) {
                    per_gpu_digest[g] = fnv1a_64(h_out, BYTES);
                }
            }
        }
    }

    CUresult rc_teardown = 0;
    for (int g = 0; g < ngpus; g++) {
        if (peer_enabled[g]) {
            CUresult cr = CALL(g, cuCtxSetCurrent, (ctxs[g]));
            record_teardown(&rc_teardown, cr);
            if (cr == 0) {
                record_teardown(&rc_teardown, CALL(g, cuCtxDisablePeerAccess, (ctxs[(g + 1) % ngpus])));
            }
        }
    }
    for (int g = 0; g < ngpus; g++) {
        if (ctxs[g]) {
            CUresult cr = CALL(g, cuCtxSetCurrent, (ctxs[g]));
            record_teardown(&rc_teardown, cr);
            if (cr == 0) {
                if (d_src[g]) record_teardown(&rc_teardown, CALL(g, cuMemFree_v2, (d_src[g])));
                if (d_dst[g]) record_teardown(&rc_teardown, CALL(g, cuMemFree_v2, (d_dst[g])));
                if (mods[g]) record_teardown(&rc_teardown, CALL(g, cuModuleUnload, (mods[g])));
            }
            record_teardown(&rc_teardown, CALL(g, cuCtxDestroy_v2, (ctxs[g])));
        }
    }

    int passed = (rc == 0 && rc_teardown == 0 && total_mismatches == 0 && total_ff_timeouts == 0);
    printf("{\"passed\":%s,\"rc\":%d,\"rc_teardown\":%d,\"device_count\":%d,\"bytes_per_gpu\":%zu,\"rounds\":%d,"
           "\"total_mismatches\":%d,\"total_ff_timeouts\":%d,\"per_gpu_mismatches\":[",
           passed ? "true" : "false", rc, rc_teardown, ngpus, (size_t)BYTES, ROUNDS,
           total_mismatches, total_ff_timeouts);
    for (int g = 0; g < ngpus; g++) {
        if (g > 0) printf(",");
        printf("%d", per_gpu_mismatches[g]);
    }
    printf("],\"per_gpu_ff_timeouts\":[");
    for (int g = 0; g < ngpus; g++) {
        if (g > 0) printf(",");
        printf("%d", per_gpu_ff[g]);
    }
    printf("],\"per_gpu_digests\":[");
    for (int g = 0; g < ngpus; g++) {
        if (g > 0) printf(",");
        printf("\"0x%016llx\"", (unsigned long long)per_gpu_digest[g]);
    }
    printf("]");
    if (unsupported_source >= 0) {
        printf(",\"unsupported_peer_access\":{\"source_gpu\":%d,\"peer_gpu\":%d}",
               unsupported_source, unsupported_peer);
    }
    printf("}\n");

    free(h_buf);
    free(h_out);
    dlclose(lib);
    return passed ? 0 : 1;
}
