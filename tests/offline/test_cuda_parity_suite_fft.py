# SPDX-License-Identifier: MIT
"""Run the 1D and 2D cuFFT section of the CUDA parity suite on the CPU."""

from pathlib import Path
import runpy
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
cc_cmd = runpy.run_path(str(ROOT / "tests/vm/cc_helper.py"))["cc_cmd"]


HARNESS = r"""
#include <complex.h>
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef float *CUdeviceptr;
typedef struct plan { int rows, cols; } *cufftHandle;
#define CHECK(call) ((void)(call))
#define must_malloc malloc
#define must_calloc calloc
#define cuMemAlloc(p, n) (*(p) = malloc(n))
#define cuMemFree free
#define cuMemcpyHtoD(d, s, bytes) (original = (s), memcpy(d, s, bytes))
#define cuCtxSetCurrent(ctx) 0
#define cufftPlan1d(p, n, ...) (*(p) = &(struct plan){1, n})
#define cufftPlan2d(p, x, y, ...) (*(p) = &(struct plan){x, y})
#define cufftDestroy(plan) 0

/* The large-VRAM stub only handles a fixed cube. For these two plans use
 * a direct complex DFT on each row, then each column. */
static void transform(float *data, int n, int stride, int dir) {
    double complex input[n], roots[n];
    for (int j = 0; j < n; j++) {
        input[j] = data[2*j*stride] + I * data[2*j*stride + 1];
        roots[j] = cexp(I * dir * 2 * acos(-1) * j / n);
    }
    for (int k = 0; k < n; k++) {
        double complex z = 0;
        for (int j = 0; j < n; j++) z += input[j] * roots[j*k % n];
        data[2*k*stride] = creal(z);
        data[2*k*stride + 1] = cimag(z);
    }
}

static int target_rank, readback_dir;
static const float *original;
static const char *mode;
static void cufftExecC2C(cufftHandle p, float *in, float *out, int dir) {
    if (in != out) abort();
    readback_dir = target_rank == (p->rows == 1 ? 1 : 2) ? dir : 0;
    if (readback_dir && !strcmp(mode, "reverse")) dir = -dir;
    for (int r = 0; r < p->rows; r++) transform(out + 2*r*p->cols, p->cols, 1, dir);
    if (p->rows > 1)
        for (int c = 0; c < p->cols; c++) transform(out + 2*c, p->rows, p->cols, dir);
}

static void cuMemcpyDtoH(float *dst, const float *src, size_t bytes) {
    /* Alter only the requested host copy so the device-side inverse is independent. */
    if (readback_dir < 0 && !strcmp(mode, "stale")) src = original;
    memcpy(dst, src, bytes);
    if (readback_dir < 0 && !strcmp(mode, "rounded"))
        for (size_t j = 0; j < bytes / sizeof(float); j++) dst[j] = nextafterf(dst[j], INFINITY);
    if (readback_dir < 0 && !strcmp(mode, "nan")) dst[bytes / sizeof(float) - 1] = NAN;
    if (readback_dir < 0 && !strcmp(mode, "inf")) dst[0] = INFINITY;
    if (readback_dir > 0 && !strcmp(mode, "inverse")) dst[0] = NAN;
}

int main(int argc, char **argv) {
    if (argc != 3) return 2;
    target_rank = atoi(argv[1]);
    mode = argv[2];
    uint32_t cufft_digest, cufft2d_digest;
    int cufft_ok = 0, cufft2d_ok = 0;
    SUITE_FFT
    (void)cufft_digest;
    (void)cufft2d_digest;
    printf("%d %d\n", cufft_ok, cufft2d_ok);
}
"""


class CudaParitySuiteFftTests(unittest.TestCase):
    def test_direction_and_finite_readbacks(self):
        # Both plans are inline in main. Keep their inputs, calls and verdicts together.
        source = (ROOT / "tools/cuda_parity_suite.c").read_text(encoding="utf-8")
        start = source.index("const int FN =")
        end = source.index("free(h2_in);", start) + len("free(h2_in);")
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "fft"
            subprocess.run([*cc_cmd(), "-O2", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-lm", "-o", str(exe)],
                           input=HARNESS.replace("SUITE_FFT", source[start:end]), text=True, timeout=30, check=True)
            valid = ("clean", "rounded")
            for rank in (1, 2):
                for mode in (*valid, "reverse", "stale", "nan", "inf", "inverse"):
                    with self.subTest(rank=rank, mode=mode):
                        result = subprocess.run([str(exe), str(rank), mode], text=True, capture_output=True,
                                                check=True, timeout=10)
                        expected = ["1", "1"]
                        if mode not in valid:
                            expected[rank - 1] = "0"
                        self.assertEqual(result.stdout.split(), expected, result.stderr)


if __name__ == "__main__":
    unittest.main()
