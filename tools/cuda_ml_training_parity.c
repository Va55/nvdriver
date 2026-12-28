/* Real End-to-End FP16/FP32 Tensor Core Transformer-FFN / MLP Training Loop Parity Test.
 *
 * Uses unmodified NVIDIA CUDA libraries via dlopen:
 *   - libcuda.so.1      (CUDA Driver API + CUDA Graph capture & replay)
 *   - cuBLAS (cublasGemmEx with CUBLAS_COMPUTE_32F_FAST_16F Tensor Cores)
 *   - NVRTC (runtime CUDA C++ -> PTX compilation)
 *   - libcurand.so.10   (CURAND_RNG_PSEUDO_PHILOX4_32_10 weight & batch init)
 *
 * Build:
 *   cc -O2 -Wall -Wextra tools/cuda_ml_training_parity.c -ldl -lm -o target/hardware-hello/cuda-ml-training-parity
 */
#include <dlfcn.h>
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "cuda_parity_math_libs.h"

typedef int CUresult;
typedef int CUdevice;
typedef void *CUcontext;
typedef void *CUmodule;
typedef void *CUfunction;
typedef void *CUstream;
typedef void *CUgraph;
typedef void *CUgraphExec;
typedef uint64_t CUdeviceptr;

typedef void *cublasHandle_t;
typedef void *curandGenerator_t;
typedef void *nvrtcProgram;

#define CUBLAS_OP_N 0
#define CUBLAS_OP_T 1
#define CUDA_R_32F 0
#define CUDA_R_16F 2
#define CUBLAS_COMPUTE_32F_FAST_16F 74
#define CUBLAS_GEMM_DEFAULT_TENSOR_OP 99
#define CURAND_RNG_PSEUDO_PHILOX4_32_10 161
#define CU_STREAM_NON_BLOCKING 1
#define CU_STREAM_CAPTURE_MODE_GLOBAL 0

#define BATCH_SIZE 64
#define D_MODEL 256
#define D_FF 512
#define NUM_CLASSES 32
#define NUM_STEPS 10

static void *must_sym(void *lib, const char *name) {
    void *sym = dlsym(lib, name);
    if (!sym) {
        fprintf(stderr, "dlsym(%s) failed: %s\n", name, dlerror());
        exit(2);
    }
    return sym;
}

static void *must_malloc(size_t bytes) {
    void *p = malloc(bytes ? bytes : 1);
    if (!p) {
        fprintf(stderr, "malloc(%zu) failed\n", bytes);
        exit(2);
    }
    return p;
}

#define CHECK_CU(expr)                                                     \
    do {                                                                   \
        CUresult _r = (expr);                                              \
        if (_r != 0) {                                                     \
            fprintf(stderr, "CUDA error %d at %s:%d: %s\n",                \
                    _r, __FILE__, __LINE__, #expr);                        \
            exit(1);                                                       \
        }                                                                  \
    } while (0)

#define CHECK_LIB(expr)                                                    \
    do {                                                                   \
        int _r = (expr);                                                   \
        if (_r != 0) {                                                     \
            fprintf(stderr, "Library error %d at %s:%d: %s\n",             \
                    _r, __FILE__, __LINE__, #expr);                        \
            exit(1);                                                       \
        }                                                                  \
    } while (0)

static void record_first_rc(int *dst, int rc, const char *what) {
    if (rc != 0) {
        fprintf(stderr, "Teardown error %d in %s\n", rc, what);
        if (*dst == 0) *dst = rc;
    }
}

static void print_json_float(float v) {
    if (isfinite(v)) {
        printf("%.6f", v);
    } else {
        printf("null");
    }
}

/* NVRTC CUDA C++ training kernels compiled at runtime */
static const char TRAINING_KERNELS_CU[] =
    "__device__ __forceinline__ unsigned short f32_to_f16_bits(float x) {\n"
    "    unsigned short h;\n"
    "    asm(\"cvt.rn.f16.f32 %0, %1;\" : \"=h\"(h) : \"f\"(x));\n"
    "    return h;\n"
    "}\n"
    "__device__ __forceinline__ float f16_to_f32_bits(unsigned short h) {\n"
    "    float x;\n"
    "    asm(\"cvt.f32.f16 %0, %1;\" : \"=f\"(x) : \"h\"(h));\n"
    "    return x;\n"
    "}\n"
    "\n"
    "extern \"C\" __global__ void cast_f32_to_f16(const float *in, unsigned short *out, int n) {\n"
    "    int i = blockIdx.x * blockDim.x + threadIdx.x;\n"
    "    if (i < n) out[i] = f32_to_f16_bits(in[i]);\n"
    "}\n"
    "\n"
    "extern \"C\" __global__ void cast_f16_to_f32(const unsigned short *in, float *out, int n) {\n"
    "    int i = blockIdx.x * blockDim.x + threadIdx.x;\n"
    "    if (i < n) out[i] = f16_to_f32_bits(in[i]);\n"
    "}\n"
    "\n"
    "extern \"C\" __global__ void layernorm_fwd(\n"
    "    const float *x, const float *gamma, const float *beta,\n"
    "    float *y, float *mean_out, float *rstd_out, int B, int D, float eps\n"
    ") {\n"
    "    int b = blockIdx.x;\n"
    "    if (b >= B) return;\n"
    "    int tid = threadIdx.x;\n"
    "    __shared__ float sdata[256];\n"
    "    const float *row = x + b * D;\n"
    "    float sum = 0.0f;\n"
    "    for (int i = tid; i < D; i += blockDim.x) sum += row[i];\n"
    "    sdata[tid] = sum;\n"
    "    __syncthreads();\n"
    "    for (int s = blockDim.x >> 1; s > 0; s >>= 1) {\n"
    "        if (tid < s) sdata[tid] += sdata[tid + s];\n"
    "        __syncthreads();\n"
    "    }\n"
    "    float mean = sdata[0] / (float)D;\n"
    "    __syncthreads();\n"
    "    float vsum = 0.0f;\n"
    "    for (int i = tid; i < D; i += blockDim.x) {\n"
    "        float d = row[i] - mean;\n"
    "        vsum += d * d;\n"
    "    }\n"
    "    sdata[tid] = vsum;\n"
    "    __syncthreads();\n"
    "    for (int s = blockDim.x >> 1; s > 0; s >>= 1) {\n"
    "        if (tid < s) sdata[tid] += sdata[tid + s];\n"
    "        __syncthreads();\n"
    "    }\n"
    "    float rstd = rsqrtf(sdata[0] / (float)D + eps);\n"
    "    if (tid == 0) {\n"
    "        mean_out[b] = mean;\n"
    "        rstd_out[b] = rstd;\n"
    "    }\n"
    "    float *yrow = y + b * D;\n"
    "    for (int i = tid; i < D; i += blockDim.x) {\n"
    "        float norm = (row[i] - mean) * rstd;\n"
    "        yrow[i] = norm * gamma[i] + beta[i];\n"
    "    }\n"
    "}\n"
    "\n"
    "extern \"C\" __global__ void layernorm_bwd_dx(\n"
    "    const float *dy, const float *x, const float *mean_in, const float *rstd_in,\n"
    "    const float *gamma, float *dx, int B, int D\n"
    ") {\n"
    "    int b = blockIdx.x;\n"
    "    if (b >= B) return;\n"
    "    int tid = threadIdx.x;\n"
    "    __shared__ float s1[256];\n"
    "    __shared__ float s2[256];\n"
    "    const float *xrow = x + b * D;\n"
    "    const float *dyrow = dy + b * D;\n"
    "    float mean = mean_in[b];\n"
    "    float rstd = rstd_in[b];\n"
    "    float sum1 = 0.0f, sum2 = 0.0f;\n"
    "    for (int i = tid; i < D; i += blockDim.x) {\n"
    "        float xhat = (xrow[i] - mean) * rstd;\n"
    "        float g = dyrow[i] * gamma[i];\n"
    "        sum1 += g;\n"
    "        sum2 += g * xhat;\n"
    "    }\n"
    "    s1[tid] = sum1;\n"
    "    s2[tid] = sum2;\n"
    "    __syncthreads();\n"
    "    for (int s = blockDim.x >> 1; s > 0; s >>= 1) {\n"
    "        if (tid < s) {\n"
    "            s1[tid] += s1[tid + s];\n"
    "            s2[tid] += s2[tid + s];\n"
    "        }\n"
    "        __syncthreads();\n"
    "    }\n"
    "    float mean_g = s1[0] / (float)D;\n"
    "    float mean_gx = s2[0] / (float)D;\n"
    "    float *dxrow = dx + b * D;\n"
    "    for (int i = tid; i < D; i += blockDim.x) {\n"
    "        float xhat = (xrow[i] - mean) * rstd;\n"
    "        float g = dyrow[i] * gamma[i];\n"
    "        dxrow[i] = (g - mean_g - xhat * mean_gx) * rstd;\n"
    "    }\n"
    "}\n"
    "\n"
    "extern \"C\" __global__ void layernorm_bwd_dgamma_dbeta(\n"
    "    const float *dy, const float *x, const float *mean_in, const float *rstd_in,\n"
    "    float *dgamma, float *dbeta, int B, int D\n"
    ") {\n"
    "    int d = blockIdx.x * blockDim.x + threadIdx.x;\n"
    "    if (d >= D) return;\n"
    "    float sg = 0.0f, sb = 0.0f;\n"
    "    for (int b = 0; b < B; b++) {\n"
    "        float xhat = (x[b * D + d] - mean_in[b]) * rstd_in[b];\n"
    "        float g = dy[b * D + d];\n"
    "        sg += g * xhat;\n"
    "        sb += g;\n"
    "    }\n"
    "    dgamma[d] = sg;\n"
    "    dbeta[d] = sb;\n"
    "}\n"
    "\n"
    "extern \"C\" __global__ void add_bias_gelu_fwd(\n"
    "    const float *in, const float *bias, float *pre_out, float *out, int B, int F\n"
    ") {\n"
    "    int idx = blockIdx.x * blockDim.x + threadIdx.x;\n"
    "    int total = B * F;\n"
    "    if (idx >= total) return;\n"
    "    float x = in[idx] + bias[idx % F];\n"
    "    pre_out[idx] = x;\n"
    "    const float k = 0.7978845608f;\n"
    "    float c = k * (x + 0.044715f * x * x * x);\n"
    "    float t = tanhf(c);\n"
    "    out[idx] = 0.5f * x * (1.0f + t);\n"
    "}\n"
    "\n"
    "extern \"C\" __global__ void gelu_bwd(\n"
    "    const float *dout, const float *pre_in, float *dpre_out, int n\n"
    ") {\n"
    "    int idx = blockIdx.x * blockDim.x + threadIdx.x;\n"
    "    if (idx >= n) return;\n"
    "    float x = pre_in[idx];\n"
    "    const float k = 0.7978845608f;\n"
    "    float x2 = x * x;\n"
    "    float c = k * (x + 0.044715f * x * x2);\n"
    "    float t = tanhf(c);\n"
    "    float sech2 = 1.0f - t * t;\n"
    "    float dc_dx = k * (1.0f + 0.134145f * x2);\n"
    "    float dgelu = 0.5f * (1.0f + t) + 0.5f * x * sech2 * dc_dx;\n"
    "    dpre_out[idx] = dout[idx] * dgelu;\n"
    "}\n"
    "\n"
    "extern \"C\" __global__ void add_residual_bias(\n"
    "    const float *x, const float *h, const float *bias, float *out, int B, int D\n"
    ") {\n"
    "    int idx = blockIdx.x * blockDim.x + threadIdx.x;\n"
    "    if (idx >= B * D) return;\n"
    "    out[idx] = x[idx] + h[idx] + bias[idx % D];\n"
    "}\n"
    "\n"
    "extern \"C\" __global__ void add_bias_inplace(float *y, const float *bias, int B, int C) {\n"
    "    int idx = blockIdx.x * blockDim.x + threadIdx.x;\n"
    "    if (idx >= B * C) return;\n"
    "    y[idx] += bias[idx % C];\n"
    "}\n"
    "\n"
    "extern \"C\" __global__ void reduce_bias_grad(const float *dy, float *db, int B, int C) {\n"
    "    int c = blockIdx.x * blockDim.x + threadIdx.x;\n"
    "    if (c >= C) return;\n"
    "    float s = 0.0f;\n"
    "    for (int b = 0; b < B; b++) s += dy[b * C + c];\n"
    "    db[c] = s;\n"
    "}\n"
    "\n"
    "extern \"C\" __global__ void softmax_ce_fwd_bwd(\n"
    "    const float *logits, const int *targets, float *dlogits, float *sample_loss, int B, int C\n"
    ") {\n"
    "    int b = blockIdx.x;\n"
    "    if (b >= B) return;\n"
    "    int tid = threadIdx.x;\n"
    "    if (tid >= C) return;\n"
    "    __shared__ float smax[64];\n"
    "    __shared__ float ssum[64];\n"
    "    float val = logits[b * C + tid];\n"
    "    smax[tid] = val;\n"
    "    __syncthreads();\n"
    "    for (int s = C >> 1; s > 0; s >>= 1) {\n"
    "        if (tid < s && smax[tid + s] > smax[tid]) smax[tid] = smax[tid + s];\n"
    "        __syncthreads();\n"
    "    }\n"
    "    float m = smax[0];\n"
    "    float e = expf(val - m);\n"
    "    ssum[tid] = e;\n"
    "    __syncthreads();\n"
    "    for (int s = C >> 1; s > 0; s >>= 1) {\n"
    "        if (tid < s) ssum[tid] += ssum[tid + s];\n"
    "        __syncthreads();\n"
    "    }\n"
    "    float denom = ssum[0];\n"
    "    float prob = e / denom;\n"
    "    int tgt = targets[b];\n"
    "    if (tid == tgt) {\n"
    "        sample_loss[b] = -logf(fmaxf(prob, 1e-12f));\n"
    "    }\n"
    "    float target_ind = (tid == tgt) ? 1.0f : 0.0f;\n"
    "    dlogits[b * C + tid] = (prob - target_ind) / (float)B;\n"
    "}\n"
    "\n"
    "extern \"C\" __global__ void mean_loss_kernel(const float *sample_loss, float *loss_out, int B) {\n"
    "    if (threadIdx.x == 0 && blockIdx.x == 0) {\n"
    "        float s = 0.0f;\n"
    "        for (int b = 0; b < B; b++) s += sample_loss[b];\n"
    "        loss_out[0] = s / (float)B;\n"
    "    }\n"
    "}\n"
    "\n"
    "extern \"C\" __global__ void adamw_step(\n"
    "    float *w, const float *g, float *m, float *v, const int *step_ptr,\n"
    "    int n, float lr, float beta1, float beta2, float eps, float wd\n"
    ") {\n"
    "    int i = blockIdx.x * blockDim.x + threadIdx.x;\n"
    "    if (i >= n) return;\n"
    "    int step = step_ptr[0];\n"
    "    float gi = g[i];\n"
    "    float mi = beta1 * m[i] + (1.0f - beta1) * gi;\n"
    "    float vi = beta2 * v[i] + (1.0f - beta2) * gi * gi;\n"
    "    m[i] = mi;\n"
    "    v[i] = vi;\n"
    "    float bc1 = 1.0f - powf(beta1, (float)step);\n"
    "    float bc2 = 1.0f - powf(beta2, (float)step);\n"
    "    float mhat = mi / bc1;\n"
    "    float vhat = vi / bc2;\n"
    "    float wi = w[i];\n"
    "    wi -= lr * wd * wi;\n"
    "    wi -= lr * mhat / (sqrtf(vhat) + eps);\n"
    "    w[i] = wi;\n"
    "}\n"
    "\n"
    "extern \"C\" __global__ void inc_step_kernel(int *step_ptr) {\n"
    "    if (threadIdx.x == 0 && blockIdx.x == 0) {\n"
    "        step_ptr[0] += 1;\n"
    "    }\n"
    "}\n";

typedef struct {
    CUresult (*cuLaunchKernel)(CUfunction, unsigned int, unsigned int, unsigned int,
                               unsigned int, unsigned int, unsigned int,
                               unsigned int, CUstream, void **, void **);
    int (*cublasGemmEx)(cublasHandle_t, int, int, int, int, int,
                        const void *, const void *, int, int,
                        const void *, int, int,
                        const void *, void *, int, int, int, int);
    cublasHandle_t bh;
    CUstream stream;

    CUfunction fn_cast_f32_f16;
    CUfunction fn_cast_f16_f32;
    CUfunction fn_ln_fwd;
    CUfunction fn_ln_bwd_dx;
    CUfunction fn_ln_bwd_dg;
    CUfunction fn_bias_gelu_fwd;
    CUfunction fn_gelu_bwd;
    CUfunction fn_res_bias;
    CUfunction fn_add_bias;
    CUfunction fn_reduce_bias;
    CUfunction fn_softmax_ce;
    CUfunction fn_mean_loss;
    CUfunction fn_adamw;
    CUfunction fn_inc_step;

    /* Data */
    CUdeviceptr d_x, d_targets, d_step, d_sample_loss, d_loss;

    /* Master FP32 parameters + grads + AdamW m, v */
    CUdeviceptr d_gamma1, d_beta1, d_w1, d_b1, d_w2, d_b2, d_gamma2, d_beta2, d_w3, d_b3;
    CUdeviceptr d_dgamma1, d_dbeta1, d_dw1, d_db1, d_dw2, d_db2, d_dgamma2, d_dbeta2, d_dw3, d_db3;
    CUdeviceptr d_m[10], d_v[10];

    /* FP16 weight & activation buffers for Tensor Core GEMMs */
    CUdeviceptr d_w1_h, d_w2_h, d_w3_h;
    CUdeviceptr d_x_ln1, d_x_ln1_h, d_mean1, d_rstd1;
    CUdeviceptr d_h1_raw, d_h1_pre, d_h1, d_h1_h;
    CUdeviceptr d_h2_raw, d_res;
    CUdeviceptr d_x_ln2, d_x_ln2_h, d_mean2, d_rstd2;
    CUdeviceptr d_logits;

    /* Backward activation buffers */
    CUdeviceptr d_dlogits, d_dlogits_h;
    CUdeviceptr d_dx_ln2, d_dres, d_dres_h;
    CUdeviceptr d_dh1, d_dh1_pre, d_dh1_pre_h;
    CUdeviceptr d_dx_ln1, d_dx;
} TrainState;

static void launch_1d(TrainState *s, CUfunction fn, int n, void **args) {
    unsigned int threads = 256;
    unsigned int blocks = (unsigned int)((n + (int)threads - 1) / (int)threads);
    CHECK_CU(s->cuLaunchKernel(fn, blocks, 1, 1, threads, 1, 1, 0, s->stream, args, NULL));
}

static void launch_cast_f32_f16(TrainState *s, CUdeviceptr in, CUdeviceptr out, int n) {
    void *args[] = {&in, &out, &n};
    launch_1d(s, s->fn_cast_f32_f16, n, args);
}

static void launch_adamw(TrainState *s, CUdeviceptr w, CUdeviceptr g,
                         CUdeviceptr m, CUdeviceptr v, int n, float wd) {
    float lr = 3e-3f, beta1 = 0.9f, beta2 = 0.999f, eps = 1e-8f;
    void *args[] = {&w, &g, &m, &v, &s->d_step, &n, &lr, &beta1, &beta2, &eps, &wd};
    launch_1d(s, s->fn_adamw, n, args);
}

/* Row-major C[M, N] = A[M, K] @ B[K, N] (FP16 -> FP32 Tensor Core) */
static void gemm_fwd_f16_f32(TrainState *s, CUdeviceptr A, CUdeviceptr B, CUdeviceptr C,
                             int M, int N, int K) {
    float alpha = 1.0f, beta = 0.0f;
    CHECK_LIB(s->cublasGemmEx(
        s->bh, CUBLAS_OP_N, CUBLAS_OP_N, N, M, K, &alpha,
        (const void *)(uintptr_t)B, CUDA_R_16F, N,
        (const void *)(uintptr_t)A, CUDA_R_16F, K,
        &beta, (void *)(uintptr_t)C, CUDA_R_32F, N,
        CUBLAS_COMPUTE_32F_FAST_16F, CUBLAS_GEMM_DEFAULT_TENSOR_OP));
}

/* Row-major dW[K, N] = A[M, K]^T @ dC[M, N] (FP16 -> FP32 Tensor Core) */
static void gemm_dw_f16_f32(TrainState *s, CUdeviceptr A, CUdeviceptr dC, CUdeviceptr dW,
                            int M, int N, int K) {
    float alpha = 1.0f, beta = 0.0f;
    CHECK_LIB(s->cublasGemmEx(
        s->bh, CUBLAS_OP_N, CUBLAS_OP_T, N, K, M, &alpha,
        (const void *)(uintptr_t)dC, CUDA_R_16F, N,
        (const void *)(uintptr_t)A, CUDA_R_16F, K,
        &beta, (void *)(uintptr_t)dW, CUDA_R_32F, N,
        CUBLAS_COMPUTE_32F_FAST_16F, CUBLAS_GEMM_DEFAULT_TENSOR_OP));
}

/* Row-major dA[M, K] = dC[M, N] @ B[K, N]^T (FP16 -> FP32 Tensor Core) */
static void gemm_da_f16_f32(TrainState *s, CUdeviceptr dC, CUdeviceptr B, CUdeviceptr dA,
                            int M, int N, int K) {
    float alpha = 1.0f, beta = 0.0f;
    CHECK_LIB(s->cublasGemmEx(
        s->bh, CUBLAS_OP_T, CUBLAS_OP_N, K, M, N, &alpha,
        (const void *)(uintptr_t)B, CUDA_R_16F, N,
        (const void *)(uintptr_t)dC, CUDA_R_16F, N,
        &beta, (void *)(uintptr_t)dA, CUDA_R_32F, K,
        CUBLAS_COMPUTE_32F_FAST_16F, CUBLAS_GEMM_DEFAULT_TENSOR_OP));
}

static void enqueue_training_step(TrainState *s) {
    int B = BATCH_SIZE, D = D_MODEL, F = D_FF, C = NUM_CLASSES;
    float ln_eps = 1e-5f;

    /* 1. LayerNorm 1 forward */
    {
        void *args[] = {&s->d_x, &s->d_gamma1, &s->d_beta1, &s->d_x_ln1,
                        &s->d_mean1, &s->d_rstd1, &B, &D, &ln_eps};
        CHECK_CU(s->cuLaunchKernel(s->fn_ln_fwd, (unsigned int)B, 1, 1, 256, 1, 1, 0, s->stream, args, NULL));
    }

    /* 2. Cast X_ln1 & W1 to FP16, then Tensor Core GEMM: H1_raw[B, F] = X_ln1_h @ W1_h */
    launch_cast_f32_f16(s, s->d_x_ln1, s->d_x_ln1_h, B * D);
    launch_cast_f32_f16(s, s->d_w1, s->d_w1_h, D * F);
    gemm_fwd_f16_f32(s, s->d_x_ln1_h, s->d_w1_h, s->d_h1_raw, B, F, D);

    /* 3. Add bias1 + GELU forward */
    {
        void *args[] = {&s->d_h1_raw, &s->d_b1, &s->d_h1_pre, &s->d_h1, &B, &F};
        launch_1d(s, s->fn_bias_gelu_fwd, B * F, args);
    }

    /* 4. Cast H1 & W2 to FP16, then Tensor Core GEMM: H2_raw[B, D] = H1_h @ W2_h */
    launch_cast_f32_f16(s, s->d_h1, s->d_h1_h, B * F);
    launch_cast_f32_f16(s, s->d_w2, s->d_w2_h, F * D);
    gemm_fwd_f16_f32(s, s->d_h1_h, s->d_w2_h, s->d_h2_raw, B, D, F);

    /* 5. Residual + bias2: Res = X + H2_raw + b2 */
    {
        void *args[] = {&s->d_x, &s->d_h2_raw, &s->d_b2, &s->d_res, &B, &D};
        launch_1d(s, s->fn_res_bias, B * D, args);
    }

    /* 6. LayerNorm 2 forward */
    {
        void *args[] = {&s->d_res, &s->d_gamma2, &s->d_beta2, &s->d_x_ln2,
                        &s->d_mean2, &s->d_rstd2, &B, &D, &ln_eps};
        CHECK_CU(s->cuLaunchKernel(s->fn_ln_fwd, (unsigned int)B, 1, 1, 256, 1, 1, 0, s->stream, args, NULL));
    }

    /* 7. Cast X_ln2 & W3 to FP16, then Tensor Core GEMM: Logits[B, C] = X_ln2_h @ W3_h + b3 */
    launch_cast_f32_f16(s, s->d_x_ln2, s->d_x_ln2_h, B * D);
    launch_cast_f32_f16(s, s->d_w3, s->d_w3_h, D * C);
    gemm_fwd_f16_f32(s, s->d_x_ln2_h, s->d_w3_h, s->d_logits, B, C, D);
    {
        void *args[] = {&s->d_logits, &s->d_b3, &B, &C};
        launch_1d(s, s->fn_add_bias, B * C, args);
    }

    /* 8. Softmax + Cross-Entropy loss & dLogits */
    {
        void *args[] = {&s->d_logits, &s->d_targets, &s->d_dlogits, &s->d_sample_loss, &B, &C};
        CHECK_CU(s->cuLaunchKernel(s->fn_softmax_ce, (unsigned int)B, 1, 1, (unsigned int)C, 1, 1, 0, s->stream, args, NULL));
    }
    {
        void *args[] = {&s->d_sample_loss, &s->d_loss, &B};
        CHECK_CU(s->cuLaunchKernel(s->fn_mean_loss, 1, 1, 1, 1, 1, 1, 0, s->stream, args, NULL));
    }

    /* 9. Backward through Classifier Head */
    {
        void *args[] = {&s->d_dlogits, &s->d_db3, &B, &C};
        launch_1d(s, s->fn_reduce_bias, C, args);
    }
    launch_cast_f32_f16(s, s->d_dlogits, s->d_dlogits_h, B * C);
    gemm_dw_f16_f32(s, s->d_x_ln2_h, s->d_dlogits_h, s->d_dw3, B, C, D);
    gemm_da_f16_f32(s, s->d_dlogits_h, s->d_w3_h, s->d_dx_ln2, B, C, D);

    /* 10. Backward through LayerNorm 2 */
    {
        void *args[] = {&s->d_dx_ln2, &s->d_res, &s->d_mean2, &s->d_rstd2,
                        &s->d_gamma2, &s->d_dres, &B, &D};
        CHECK_CU(s->cuLaunchKernel(s->fn_ln_bwd_dx, (unsigned int)B, 1, 1, 256, 1, 1, 0, s->stream, args, NULL));
    }
    {
        void *args[] = {&s->d_dx_ln2, &s->d_res, &s->d_mean2, &s->d_rstd2,
                        &s->d_dgamma2, &s->d_dbeta2, &B, &D};
        launch_1d(s, s->fn_ln_bwd_dg, D, args);
    }

    /* 11. Backward through FFN Layer 2 */
    {
        void *args[] = {&s->d_dres, &s->d_db2, &B, &D};
        launch_1d(s, s->fn_reduce_bias, D, args);
    }
    launch_cast_f32_f16(s, s->d_dres, s->d_dres_h, B * D);
    gemm_dw_f16_f32(s, s->d_h1_h, s->d_dres_h, s->d_dw2, B, D, F);
    gemm_da_f16_f32(s, s->d_dres_h, s->d_w2_h, s->d_dh1, B, D, F);

    /* 12. Backward through GELU + FFN Layer 1 */
    {
        int n = B * F;
        void *args[] = {&s->d_dh1, &s->d_h1_pre, &s->d_dh1_pre, &n};
        launch_1d(s, s->fn_gelu_bwd, n, args);
    }
    {
        void *args[] = {&s->d_dh1_pre, &s->d_db1, &B, &F};
        launch_1d(s, s->fn_reduce_bias, F, args);
    }
    launch_cast_f32_f16(s, s->d_dh1_pre, s->d_dh1_pre_h, B * F);
    gemm_dw_f16_f32(s, s->d_x_ln1_h, s->d_dh1_pre_h, s->d_dw1, B, F, D);
    gemm_da_f16_f32(s, s->d_dh1_pre_h, s->d_w1_h, s->d_dx_ln1, B, F, D);

    /* 13. Backward through LayerNorm 1 */
    {
        void *args[] = {&s->d_dx_ln1, &s->d_x, &s->d_mean1, &s->d_rstd1,
                        &s->d_gamma1, &s->d_dx, &B, &D};
        CHECK_CU(s->cuLaunchKernel(s->fn_ln_bwd_dx, (unsigned int)B, 1, 1, 256, 1, 1, 0, s->stream, args, NULL));
    }
    {
        void *args[] = {&s->d_dx_ln1, &s->d_x, &s->d_mean1, &s->d_rstd1,
                        &s->d_dgamma1, &s->d_dbeta1, &B, &D};
        launch_1d(s, s->fn_ln_bwd_dg, D, args);
    }

    /* 14. AdamW optimizer step on all 10 parameter tensors */
    launch_adamw(s, s->d_w1, s->d_dw1, s->d_m[0], s->d_v[0], D * F, 1e-2f);
    launch_adamw(s, s->d_b1, s->d_db1, s->d_m[1], s->d_v[1], F, 0.0f);
    launch_adamw(s, s->d_w2, s->d_dw2, s->d_m[2], s->d_v[2], F * D, 1e-2f);
    launch_adamw(s, s->d_b2, s->d_db2, s->d_m[3], s->d_v[3], D, 0.0f);
    launch_adamw(s, s->d_w3, s->d_dw3, s->d_m[4], s->d_v[4], D * C, 1e-2f);
    launch_adamw(s, s->d_b3, s->d_db3, s->d_m[5], s->d_v[5], C, 0.0f);
    launch_adamw(s, s->d_gamma1, s->d_dgamma1, s->d_m[6], s->d_v[6], D, 0.0f);
    launch_adamw(s, s->d_beta1, s->d_dbeta1, s->d_m[7], s->d_v[7], D, 0.0f);
    launch_adamw(s, s->d_gamma2, s->d_dgamma2, s->d_m[8], s->d_v[8], D, 0.0f);
    launch_adamw(s, s->d_beta2, s->d_dbeta2, s->d_m[9], s->d_v[9], D, 0.0f);

    /* 15. Increment device step counter for next AdamW bias correction */
    {
        void *args[] = {&s->d_step};
        CHECK_CU(s->cuLaunchKernel(s->fn_inc_step, 1, 1, 1, 1, 1, 1, 0, s->stream, args, NULL));
    }
}

static uint32_t fnv1a_update_floats(uint32_t h, const float *buf, size_t count) {
    for (size_t i = 0; i < count; i++) {
        uint32_t bits = 0;
        memcpy(&bits, &buf[i], sizeof(bits));
        h ^= bits;
        h *= 16777619u;
    }
    return h;
}

int main(void) {
    void *cuda_lib = dlopen("libcuda.so.1", RTLD_NOW);
    if (!cuda_lib) {
        fprintf(stderr, "dlopen libcuda.so.1 failed: %s\n", dlerror());
        return 2;
    }
    void *cublas_lib = open_parity_cublas();
    if (!cublas_lib) {
        fprintf(stderr, "dlopen cuBLAS failed: %s\n", dlerror());
        return 2;
    }
    int nvrtc_major = 0;
    void *nvrtc_lib = open_parity_nvrtc(&nvrtc_major);
    if (!nvrtc_lib) {
        fprintf(stderr, "dlopen NVRTC failed: %s\n", dlerror());
        return 2;
    }
    void *curand_lib = dlopen("libcurand.so.10", RTLD_NOW);
    if (!curand_lib) {
        fprintf(stderr, "dlopen libcurand.so.10 failed: %s\n", dlerror());
        return 2;
    }

    /* Resolve CUDA Driver API symbols */
    CUresult (*cuInit)(unsigned int) = must_sym(cuda_lib, "cuInit");
    CUresult (*cuDeviceGet)(CUdevice *, int) = must_sym(cuda_lib, "cuDeviceGet");
    CUresult (*cuDeviceGetAttribute)(int *, int, CUdevice) = must_sym(cuda_lib, "cuDeviceGetAttribute");
    CUresult (*cuCtxCreate)(CUcontext *, unsigned int, CUdevice) = must_sym(cuda_lib, "cuCtxCreate_v2");
    CUresult (*cuCtxDestroy)(CUcontext) = must_sym(cuda_lib, "cuCtxDestroy_v2");
    CUresult (*cuCtxSynchronize)(void) = must_sym(cuda_lib, "cuCtxSynchronize");
    CUresult (*cuMemAlloc)(CUdeviceptr *, size_t) = must_sym(cuda_lib, "cuMemAlloc_v2");
    CUresult (*cuMemFree)(CUdeviceptr) = must_sym(cuda_lib, "cuMemFree_v2");
    CUresult (*cuMemsetD32)(CUdeviceptr, unsigned int, size_t) = must_sym(cuda_lib, "cuMemsetD32_v2");
    CUresult (*cuMemcpyHtoD)(CUdeviceptr, const void *, size_t) = must_sym(cuda_lib, "cuMemcpyHtoD_v2");
    CUresult (*cuMemcpyDtoH)(void *, CUdeviceptr, size_t) = must_sym(cuda_lib, "cuMemcpyDtoH_v2");
    CUresult (*cuModuleLoadData)(CUmodule *, const void *) = must_sym(cuda_lib, "cuModuleLoadData");
    CUresult (*cuModuleUnload)(CUmodule) = must_sym(cuda_lib, "cuModuleUnload");
    CUresult (*cuModuleGetFunction)(CUfunction *, CUmodule, const char *) = must_sym(cuda_lib, "cuModuleGetFunction");
    CUresult (*cuStreamCreate)(CUstream *, unsigned int) = must_sym(cuda_lib, "cuStreamCreate");
    CUresult (*cuStreamDestroy)(CUstream) = must_sym(cuda_lib, "cuStreamDestroy_v2");
    CUresult (*cuStreamSynchronize)(CUstream) = must_sym(cuda_lib, "cuStreamSynchronize");
    CUresult (*cuStreamBeginCapture)(CUstream, int) = must_sym(cuda_lib, "cuStreamBeginCapture_v2");
    CUresult (*cuStreamEndCapture)(CUstream, CUgraph *) = must_sym(cuda_lib, "cuStreamEndCapture");
    CUresult (*cuGraphInstantiateWithFlags)(CUgraphExec *, CUgraph, unsigned long long) =
        must_sym(cuda_lib, "cuGraphInstantiateWithFlags");
    CUresult (*cuGraphLaunch)(CUgraphExec, CUstream) = must_sym(cuda_lib, "cuGraphLaunch");
    CUresult (*cuGraphExecDestroy)(CUgraphExec) = must_sym(cuda_lib, "cuGraphExecDestroy");
    CUresult (*cuGraphDestroy)(CUgraph) = must_sym(cuda_lib, "cuGraphDestroy");

    /* Resolve cuBLAS symbols */
    int (*cublasCreate)(cublasHandle_t *) = must_sym(cublas_lib, "cublasCreate_v2");
    int (*cublasDestroy)(cublasHandle_t) = must_sym(cublas_lib, "cublasDestroy_v2");
    int (*cublasSetStream)(cublasHandle_t, CUstream) = must_sym(cublas_lib, "cublasSetStream_v2");

    /* Resolve NVRTC symbols */
    int (*nvrtcCreateProgram)(nvrtcProgram *, const char *, const char *, int,
                              const char *const *, const char *const *) = must_sym(nvrtc_lib, "nvrtcCreateProgram");
    int (*nvrtcCompileProgram)(nvrtcProgram, int, const char *const *) = must_sym(nvrtc_lib, "nvrtcCompileProgram");
    int (*nvrtcGetProgramLogSize)(nvrtcProgram, size_t *) = must_sym(nvrtc_lib, "nvrtcGetProgramLogSize");
    int (*nvrtcGetProgramLog)(nvrtcProgram, char *) = must_sym(nvrtc_lib, "nvrtcGetProgramLog");
    int (*nvrtcGetPTXSize)(nvrtcProgram, size_t *) = must_sym(nvrtc_lib, "nvrtcGetPTXSize");
    int (*nvrtcGetPTX)(nvrtcProgram, char *) = must_sym(nvrtc_lib, "nvrtcGetPTX");
    int (*nvrtcDestroyProgram)(nvrtcProgram *) = must_sym(nvrtc_lib, "nvrtcDestroyProgram");

    /* Resolve cuRAND symbols */
    int (*curandCreateGenerator)(curandGenerator_t *, int) = must_sym(curand_lib, "curandCreateGenerator");
    int (*curandSetSeed)(curandGenerator_t, unsigned long long) =
        must_sym(curand_lib, "curandSetPseudoRandomGeneratorSeed");
    int (*curandGenerateNormal)(curandGenerator_t, float *, size_t, float, float) =
        must_sym(curand_lib, "curandGenerateNormal");
    int (*curandDestroyGenerator)(curandGenerator_t) = must_sym(curand_lib, "curandDestroyGenerator");

    CHECK_CU(cuInit(0));
    CUdevice dev = 0;
    CHECK_CU(cuDeviceGet(&dev, 0));
    int cc_major = 0, cc_minor = 0;
    CHECK_CU(cuDeviceGetAttribute(&cc_major, 75 /* COMPUTE_CAPABILITY_MAJOR */, dev));
    CHECK_CU(cuDeviceGetAttribute(&cc_minor, 76 /* COMPUTE_CAPABILITY_MINOR */, dev));
    CUcontext ctx = NULL;
    CHECK_CU(cuCtxCreate(&ctx, 0, dev));

    TrainState st;
    memset(&st, 0, sizeof(st));
    st.cuLaunchKernel = must_sym(cuda_lib, "cuLaunchKernel");
    st.cublasGemmEx = must_sym(cublas_lib, "cublasGemmEx");

    /* Compile training kernels at runtime with NVRTC */
    nvrtcProgram prog = NULL;
    /* CUDA 13 NVRTC dropped the Volta target. */
    char arch_opt[48];
    snprintf(arch_opt, sizeof(arch_opt), "--gpu-architecture=compute_%d", nvrtc_major >= 13 ? 75 : 70);
    /* GPUs before Volta reject PTX for an architecture above their own. */
    if (cc_major < 7)
        snprintf(arch_opt, sizeof(arch_opt), "--gpu-architecture=compute_%d%d", cc_major, cc_minor);
    const char *nvrtc_opts[] = {arch_opt};
    CHECK_LIB(nvrtcCreateProgram(&prog, TRAINING_KERNELS_CU, "ml_training_kernels.cu", 0, NULL, NULL));
    int compile_rc = nvrtcCompileProgram(prog, 1, nvrtc_opts);
    if (compile_rc != 0) {
        fprintf(stderr, "NVRTC compile failed (%d)\n", compile_rc);
        size_t log_sz = 0;
        if (nvrtcGetProgramLogSize(prog, &log_sz) == 0 && log_sz > 0 && log_sz < SIZE_MAX) {
            char *log = calloc(log_sz + 1, 1);
            if (log && nvrtcGetProgramLog(prog, log) == 0)
                fprintf(stderr, "%s\n", log);
            free(log);
        }
        (void)nvrtcDestroyProgram(&prog);
        (void)cuCtxDestroy(ctx);
        return 1;
    }
    size_t ptx_sz = 0;
    CHECK_LIB(nvrtcGetPTXSize(prog, &ptx_sz));
    char *ptx = must_malloc(ptx_sz + 1);
    CHECK_LIB(nvrtcGetPTX(prog, ptx));
    ptx[ptx_sz] = '\0';
    CHECK_LIB(nvrtcDestroyProgram(&prog));

    CUmodule mod = NULL;
    CHECK_CU(cuModuleLoadData(&mod, ptx));
    free(ptx);

    CHECK_CU(cuModuleGetFunction(&st.fn_cast_f32_f16, mod, "cast_f32_to_f16"));
    CHECK_CU(cuModuleGetFunction(&st.fn_cast_f16_f32, mod, "cast_f16_to_f32"));
    CHECK_CU(cuModuleGetFunction(&st.fn_ln_fwd, mod, "layernorm_fwd"));
    CHECK_CU(cuModuleGetFunction(&st.fn_ln_bwd_dx, mod, "layernorm_bwd_dx"));
    CHECK_CU(cuModuleGetFunction(&st.fn_ln_bwd_dg, mod, "layernorm_bwd_dgamma_dbeta"));
    CHECK_CU(cuModuleGetFunction(&st.fn_bias_gelu_fwd, mod, "add_bias_gelu_fwd"));
    CHECK_CU(cuModuleGetFunction(&st.fn_gelu_bwd, mod, "gelu_bwd"));
    CHECK_CU(cuModuleGetFunction(&st.fn_res_bias, mod, "add_residual_bias"));
    CHECK_CU(cuModuleGetFunction(&st.fn_add_bias, mod, "add_bias_inplace"));
    CHECK_CU(cuModuleGetFunction(&st.fn_reduce_bias, mod, "reduce_bias_grad"));
    CHECK_CU(cuModuleGetFunction(&st.fn_softmax_ce, mod, "softmax_ce_fwd_bwd"));
    CHECK_CU(cuModuleGetFunction(&st.fn_mean_loss, mod, "mean_loss_kernel"));
    CHECK_CU(cuModuleGetFunction(&st.fn_adamw, mod, "adamw_step"));
    CHECK_CU(cuModuleGetFunction(&st.fn_inc_step, mod, "inc_step_kernel"));

    CHECK_CU(cuStreamCreate(&st.stream, CU_STREAM_NON_BLOCKING));
    CHECK_LIB(cublasCreate(&st.bh));
    CHECK_LIB(cublasSetStream(st.bh, st.stream));

    const size_t B = BATCH_SIZE, D = D_MODEL, F = D_FF, C = NUM_CLASSES;
    const size_t param_counts[10] = {D * F, F, F * D, D, D * C, C, D, D, D, D};

    /* Allocate data & loss buffers */
    CHECK_CU(cuMemAlloc(&st.d_x, B * D * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_targets, B * sizeof(int)));
    CHECK_CU(cuMemAlloc(&st.d_step, sizeof(int)));
    CHECK_CU(cuMemAlloc(&st.d_sample_loss, B * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_loss, sizeof(float)));

    /* Allocate parameters, grads, and AdamW moments */
    CHECK_CU(cuMemAlloc(&st.d_w1, D * F * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_b1, F * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_w2, F * D * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_b2, D * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_w3, D * C * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_b3, C * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_gamma1, D * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_beta1, D * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_gamma2, D * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_beta2, D * sizeof(float)));

    CHECK_CU(cuMemAlloc(&st.d_dw1, D * F * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_db1, F * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_dw2, F * D * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_db2, D * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_dw3, D * C * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_db3, C * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_dgamma1, D * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_dbeta1, D * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_dgamma2, D * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_dbeta2, D * sizeof(float)));

    for (int i = 0; i < 10; i++) {
        CHECK_CU(cuMemAlloc(&st.d_m[i], param_counts[i] * sizeof(float)));
        CHECK_CU(cuMemAlloc(&st.d_v[i], param_counts[i] * sizeof(float)));
        CHECK_CU(cuMemsetD32(st.d_m[i], 0, param_counts[i]));
        CHECK_CU(cuMemsetD32(st.d_v[i], 0, param_counts[i]));
    }

    /* Allocate FP16 weight & activation buffers */
    CHECK_CU(cuMemAlloc(&st.d_w1_h, D * F * sizeof(uint16_t)));
    CHECK_CU(cuMemAlloc(&st.d_w2_h, F * D * sizeof(uint16_t)));
    CHECK_CU(cuMemAlloc(&st.d_w3_h, D * C * sizeof(uint16_t)));
    CHECK_CU(cuMemAlloc(&st.d_x_ln1, B * D * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_x_ln1_h, B * D * sizeof(uint16_t)));
    CHECK_CU(cuMemAlloc(&st.d_mean1, B * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_rstd1, B * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_h1_raw, B * F * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_h1_pre, B * F * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_h1, B * F * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_h1_h, B * F * sizeof(uint16_t)));
    CHECK_CU(cuMemAlloc(&st.d_h2_raw, B * D * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_res, B * D * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_x_ln2, B * D * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_x_ln2_h, B * D * sizeof(uint16_t)));
    CHECK_CU(cuMemAlloc(&st.d_mean2, B * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_rstd2, B * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_logits, B * C * sizeof(float)));

    /* Backward activation buffers */
    CHECK_CU(cuMemAlloc(&st.d_dlogits, B * C * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_dlogits_h, B * C * sizeof(uint16_t)));
    CHECK_CU(cuMemAlloc(&st.d_dx_ln2, B * D * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_dres, B * D * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_dres_h, B * D * sizeof(uint16_t)));
    CHECK_CU(cuMemAlloc(&st.d_dh1, B * F * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_dh1_pre, B * F * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_dh1_pre_h, B * F * sizeof(uint16_t)));
    CHECK_CU(cuMemAlloc(&st.d_dx_ln1, B * D * sizeof(float)));
    CHECK_CU(cuMemAlloc(&st.d_dx, B * D * sizeof(float)));

    /* Initialize weights & synthetic training batch using cuRAND Philox4x32-10 */
    curandGenerator_t gen = NULL;
    CHECK_LIB(curandCreateGenerator(&gen, CURAND_RNG_PSEUDO_PHILOX4_32_10));
    CHECK_LIB(curandSetSeed(gen, 20261126ULL));
    CHECK_LIB(curandGenerateNormal(gen, (float *)(uintptr_t)st.d_w1, D * F, 0.0f, 0.0625f));
    CHECK_LIB(curandGenerateNormal(gen, (float *)(uintptr_t)st.d_w2, F * D, 0.0f, 0.0442f));
    CHECK_LIB(curandGenerateNormal(gen, (float *)(uintptr_t)st.d_w3, D * C, 0.0f, 0.0625f));
    CHECK_LIB(curandGenerateNormal(gen, (float *)(uintptr_t)st.d_x, B * D, 0.0f, 1.0f));
    CHECK_LIB(curandDestroyGenerator(gen));

    /* Zero biases & betas, set gammas to 1.0, set targets and step=1 */
    CHECK_CU(cuMemsetD32(st.d_b1, 0, F));
    CHECK_CU(cuMemsetD32(st.d_b2, 0, D));
    CHECK_CU(cuMemsetD32(st.d_b3, 0, C));
    CHECK_CU(cuMemsetD32(st.d_beta1, 0, D));
    CHECK_CU(cuMemsetD32(st.d_beta2, 0, D));
    float ones[D_MODEL];
    for (int i = 0; i < D_MODEL; i++) ones[i] = 1.0f;
    CHECK_CU(cuMemcpyHtoD(st.d_gamma1, ones, sizeof(ones)));
    CHECK_CU(cuMemcpyHtoD(st.d_gamma2, ones, sizeof(ones)));

    int targets[BATCH_SIZE];
    for (int b = 0; b < BATCH_SIZE; b++) targets[b] = b % NUM_CLASSES;
    CHECK_CU(cuMemcpyHtoD(st.d_targets, targets, sizeof(targets)));
    int init_step = 1;
    CHECK_CU(cuMemcpyHtoD(st.d_step, &init_step, sizeof(init_step)));

    /* Also exercise FP16 -> FP32 cast kernel once as a round-trip sanity check */
    launch_cast_f32_f16(&st, st.d_gamma1, st.d_x_ln1_h, D_MODEL);
    {
        int n = D_MODEL;
        void *args[] = {&st.d_x_ln1_h, &st.d_x_ln1, &n};
        launch_1d(&st, st.fn_cast_f16_f32, n, args);
    }
    CHECK_CU(cuCtxSynchronize());

    float losses[NUM_STEPS];
    memset(losses, 0, sizeof(losses));

    /* Step 0: Eager execution on non-blocking stream (warms up cuBLAS + kernels) */
    enqueue_training_step(&st);
    CHECK_CU(cuStreamSynchronize(st.stream));
    CHECK_CU(cuMemcpyDtoH(&losses[0], st.d_loss, sizeof(float)));

    /* Capture steady-state training step into a CUDA Graph */
    CUgraph graph = NULL;
    CUgraphExec graph_exec = NULL;
    CHECK_CU(cuStreamBeginCapture(st.stream, CU_STREAM_CAPTURE_MODE_GLOBAL));
    enqueue_training_step(&st);
    CHECK_CU(cuStreamEndCapture(st.stream, &graph));
    CHECK_CU(cuGraphInstantiateWithFlags(&graph_exec, graph, 0));

    /* Steps 1..9: Replay captured CUDA Graph */
    for (int step = 1; step < NUM_STEPS; step++) {
        CHECK_CU(cuGraphLaunch(graph_exec, st.stream));
        CHECK_CU(cuStreamSynchronize(st.stream));
        CHECK_CU(cuMemcpyDtoH(&losses[step], st.d_loss, sizeof(float)));
    }

    int rc_teardown = 0;
    record_first_rc(&rc_teardown, cuGraphExecDestroy(graph_exec), "cuGraphExecDestroy");
    record_first_rc(&rc_teardown, cuGraphDestroy(graph), "cuGraphDestroy");

    /* Compute FNV-1a digest over all final FP32 master parameters */
    CUdeviceptr params[10] = {
        st.d_w1, st.d_b1, st.d_w2, st.d_b2, st.d_w3,
        st.d_b3, st.d_gamma1, st.d_beta1, st.d_gamma2, st.d_beta2
    };
    uint32_t weight_digest = 2166136261u;
    int finite_ok = 1;
    size_t max_elems = D * F;
    float *hbuf = must_malloc(max_elems * sizeof(float));
    for (int p = 0; p < 10; p++) {
        CHECK_CU(cuMemcpyDtoH(hbuf, params[p], param_counts[p] * sizeof(float)));
        for (size_t i = 0; i < param_counts[p]; i++) {
            if (!isfinite(hbuf[i])) finite_ok = 0;
        }
        weight_digest = fnv1a_update_floats(weight_digest, hbuf, param_counts[p]);
    }
    free(hbuf);

    int losses_finite = 1;
    int strictly_decreasing = 1;
    for (int step = 0; step < NUM_STEPS; step++) {
        if (!isfinite(losses[step])) losses_finite = 0;
        if (step > 0 && !(losses[step] < losses[step - 1])) strictly_decreasing = 0;
    }
    int loss_decreased = (losses_finite && losses[NUM_STEPS - 1] < losses[0]);

    /* Cleanup before emitting JSON so teardown failures gate passed and never
     * exit non-zero after printing {"passed":true}. Continue through every
     * release even if an earlier call fails. */
    record_first_rc(&rc_teardown, cublasDestroy(st.bh), "cublasDestroy");
    record_first_rc(&rc_teardown, cuStreamDestroy(st.stream), "cuStreamDestroy");
    record_first_rc(&rc_teardown, cuModuleUnload(mod), "cuModuleUnload");

    CUdeviceptr all_ptrs[] = {
        st.d_x, st.d_targets, st.d_step, st.d_sample_loss, st.d_loss,
        st.d_w1, st.d_b1, st.d_w2, st.d_b2, st.d_w3, st.d_b3,
        st.d_gamma1, st.d_beta1, st.d_gamma2, st.d_beta2,
        st.d_dw1, st.d_db1, st.d_dw2, st.d_db2, st.d_dw3, st.d_db3,
        st.d_dgamma1, st.d_dbeta1, st.d_dgamma2, st.d_dbeta2,
        st.d_w1_h, st.d_w2_h, st.d_w3_h,
        st.d_x_ln1, st.d_x_ln1_h, st.d_mean1, st.d_rstd1,
        st.d_h1_raw, st.d_h1_pre, st.d_h1, st.d_h1_h,
        st.d_h2_raw, st.d_res,
        st.d_x_ln2, st.d_x_ln2_h, st.d_mean2, st.d_rstd2,
        st.d_logits, st.d_dlogits, st.d_dlogits_h,
        st.d_dx_ln2, st.d_dres, st.d_dres_h,
        st.d_dh1, st.d_dh1_pre, st.d_dh1_pre_h,
        st.d_dx_ln1, st.d_dx
    };
    for (size_t i = 0; i < sizeof(all_ptrs) / sizeof(all_ptrs[0]); i++) {
        record_first_rc(&rc_teardown, cuMemFree(all_ptrs[i]), "cuMemFree");
    }
    for (int i = 0; i < 10; i++) {
        record_first_rc(&rc_teardown, cuMemFree(st.d_m[i]), "cuMemFree(d_m)");
        record_first_rc(&rc_teardown, cuMemFree(st.d_v[i]), "cuMemFree(d_v)");
    }
    record_first_rc(&rc_teardown, cuCtxDestroy(ctx), "cuCtxDestroy");

    int passed = (finite_ok && losses_finite && loss_decreased &&
                  strictly_decreasing && rc_teardown == 0);

    /* Emit clean JSON */
    printf("{\"workload\":\"fp16_fp32_transformer_ffn_training\","
           "\"batch\":%d,\"d_model\":%d,\"d_ff\":%d,\"num_classes\":%d,\"steps\":%d,"
           "\"graph_replays\":%d,\"losses\":[",
           BATCH_SIZE, D_MODEL, D_FF, NUM_CLASSES, NUM_STEPS, NUM_STEPS - 1);
    for (int step = 0; step < NUM_STEPS; step++) {
        if (step > 0) printf(",");
        print_json_float(losses[step]);
    }
    printf("],\"loss_step_0\":");
    print_json_float(losses[0]);
    printf(",\"loss_step_9\":");
    print_json_float(losses[NUM_STEPS - 1]);
    printf(",\"strictly_decreasing\":%s,\"weights_finite\":%s,"
           "\"weight_digest\":\"0x%08x\",\"rc_teardown\":%d,\"passed\":%s}\n",
           strictly_decreasing ? "true" : "false",
           finite_ok ? "true" : "false",
           weight_digest,
           rc_teardown,
           passed ? "true" : "false");

    return passed ? 0 : 1;
}
