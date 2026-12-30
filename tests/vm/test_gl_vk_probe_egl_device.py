#!/usr/bin/env python3
"""--egl-device search of tools/ioctl_capture/desktop_gl_vk_probe.c against stub libEGL/libGLESv2 (no GPU, no device node).

STUB_DEVICES lists the renderer of each EGL device, STUB_BAD the 1-based devices that read back wrong pixels.
STUB_FAIL injects a failed call while leaving the pixels correct."""
import os
import subprocess
import tempfile

if __package__:
    from .cc_helper import cc_cmd
else:
    from cc_helper import cc_cmd

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

EGL = r'''
#include <stdlib.h>
#include <string.h>
#include <stdio.h>
#include <stdint.h>
typedef unsigned int EGLBoolean;
static void *cur;
static EGLBoolean step(const char *op) {
    const char *fail = getenv("STUB_FAIL");
    printf("step=%s\n", op);
    return !fail || strcmp(fail, op);
}
void *eglCreateSync(void *d, unsigned type, const intptr_t *attrs) { (void)type; (void)attrs; return d; }
EGLBoolean eglDestroySync(void *d, void *s) { (void)d; (void)s; return step("eglDestroySync"); }
int dup_fence(void *d, void *s) { (void)d; (void)s; return -1; }
void *stub_current(void) { return cur; }
static int ndev(void) { const char *s = getenv("STUB_DEVICES"); int n = s && *s; for (; s && *s; s++) n += *s == ','; return n; }
EGLBoolean eglQueryDevicesEXT(int max, void **devs, int *num) {
    int n = ndev(); if (num) *num = n;
    for (int i = 0; devs && i < n && i < max; i++) devs[i] = (void *)(long)(i + 1);
    return 1; }
const char *eglQueryDeviceStringEXT(void *d, int name) { (void)d; (void)name; return NULL; }
void *eglGetProcAddress(const char *n) {
    if (!strcmp(n, "eglDupNativeFenceFDANDROID") && getenv("STUB_SYNC")) return dup_fence;
    if (!strcmp(n, "eglQueryDevicesEXT")) return eglQueryDevicesEXT;
    if (!strcmp(n, "eglQueryDeviceStringEXT")) return eglQueryDeviceStringEXT;
    return NULL; }
void *eglGetPlatformDisplay(unsigned p, void *dev, const intptr_t *a) { (void)p; (void)a; return dev; }
int eglGetError(void) { return 0x3000; }
EGLBoolean eglInitialize(void *d, int *a, int *b) { (void)d; *a = 1; *b = 5; return 1; }
EGLBoolean eglTerminate(void *d) { (void)d; return step("eglTerminate"); }
const char *eglQueryString(void *d, int n) { (void)d; (void)n; return "stub"; }
EGLBoolean eglBindAPI(unsigned a) { (void)a; return step("eglBindAPI"); }
EGLBoolean eglChooseConfig(void *d, const int *a, void **c, int n, int *num) { (void)d; (void)a; (void)n; *c = (void *)1; *num = 1; return 1; }
void *eglCreatePbufferSurface(void *d, void *c, const int *a) { (void)d; (void)c; (void)a; return (void *)1; }
void *eglCreateContext(void *d, void *c, void *s, const int *a) { (void)d; (void)c; (void)s; (void)a; return (void *)1; }
EGLBoolean eglMakeCurrent(void *d, void *s, void *r, void *c) { (void)r; (void)c; cur = s ? d : NULL; return s || step("unbind"); }
EGLBoolean eglDestroyContext(void *d, void *c) { (void)d; (void)c; return step("eglDestroyContext"); }
EGLBoolean eglDestroySurface(void *d, void *s) { (void)d; (void)s; return step("eglDestroySurface"); }
'''
GBM = r'''
#include <stdlib.h>
#include <stdint.h>
void *gbm_create_device(int fd) { (void)fd; return (void *)1; }
void gbm_device_destroy(void *g) { (void)g; }
const char *gbm_device_get_backend_name(void *g) { (void)g; return "stub"; }
void *gbm_bo_create(void *g, uint32_t w, uint32_t h, uint32_t f, uint32_t u) { (void)g; (void)w; (void)h; (void)f; (void)u; return getenv("STUB_BO_FAIL") ? NULL : (void *)1; }
void gbm_bo_destroy(void *b) { (void)b; }
int gbm_bo_get_fd(void *b) { (void)b; return getenv("STUB_FD_FAIL") ? -1 : 0; }
uint32_t gbm_bo_get_stride(void *b) {
    (void)b; const char *s = getenv("STUB_STRIDE"); return s ? strtoul(s, NULL, 0) : 1024; }
#ifndef STUB_NO_MODIFIER
uint64_t gbm_bo_get_modifier(void *b) {
    (void)b; const char *s = getenv("STUB_MODIFIER"); return s ? strtoull(s, NULL, 0) : 0; }
#endif
'''
GLES = r'''
#include <stdlib.h>
#include <string.h>
#include <stdio.h>
extern void *stub_current(void);
static const char *field(const char *list, int idx, char *buf) {
    const char *p = list; for (int i = 1; i < idx && p; i++) { p = strchr(p, ','); if (p) p++; }
    if (!p) return ""; size_t n = strcspn(p, ","); memcpy(buf, p, n); buf[n] = 0; return buf; }
static int is_bad(int idx) { const char *s = getenv("STUB_BAD"); char b[16]; snprintf(b, sizeof b, "%d", idx);
    for (const char *p = s; p && *p; ) { size_t n = strcspn(p, ","); if (n == strlen(b) && !strncmp(p, b, n)) return 1; p += n + (p[n] ? 1 : 0); } return 0; }
const unsigned char *glGetString(unsigned n) {
    static char buf[128]; if (n != 0x1F01) return (const unsigned char *)"OpenGL ES 3.2 stub";
    return (const unsigned char *)field(getenv("STUB_DEVICES"), (int)(long)stub_current(), buf); }
void glClearColor(float r, float g, float b, float a) { (void)r; (void)g; (void)b; (void)a; }
void glClear(unsigned m) { (void)m; }
static unsigned error;
void glFinish(void) {
    const char *fail = getenv("STUB_FAIL");
    if (stub_current() == (void *)1 && fail && !strcmp(fail, "glFinish")) error = 0x0505;
}
unsigned glGetError(void) { unsigned e = error; error = 0; return e; }
void glReadPixels(int x, int y, int w, int h, unsigned f, unsigned t, void *out) {
    (void)x; (void)y; (void)f; (void)t; unsigned char *p = out; int bad = is_bad((int)(long)stub_current());
    for (int i = 0; i < w * h; i++) { p[4*i] = bad ? 0 : 64; p[4*i+1] = bad ? 0 : 128; p[4*i+2] = bad ? 0 : 191; p[4*i+3] = 255; } }
'''


def must(cond, msg):
    if not cond:
        raise AssertionError(msg)


def main():
    with tempfile.TemporaryDirectory() as d:
        for name, src in (("egl.c", EGL), ("gles.c", GLES), ("gbm.c", GBM)):
            with open(os.path.join(d, name), "w") as f:
                f.write(src)
        cc = cc_cmd()
        compile_timeout = 60
        subprocess.run(
            [*cc, "-shared", "-fPIC", "-o", os.path.join(d, "libEGL.so.1"), os.path.join(d, "egl.c")],
            check=True,
            timeout=compile_timeout,
        )
        subprocess.run(
            [
                *cc, "-shared", "-fPIC", "-o", os.path.join(d, "libGLESv2.so.2"), os.path.join(d, "gles.c"),
                os.path.join(d, "libEGL.so.1"), "-Xlinker", "-rpath", "-Xlinker", d,
            ],
            check=True,
            timeout=compile_timeout,
        )

        def build_gbm(*flags):
            subprocess.run(
                [*cc, *flags, "-shared", "-fPIC", "-o", os.path.join(d, "libgbm.so.1"), os.path.join(d, "gbm.c")],
                check=True,
                timeout=compile_timeout,
            )

        build_gbm()
        exe = os.path.join(d, "probe")
        subprocess.run(
            [*cc, "-O0", "-Wall", "-Wextra", "-Werror", "-o", exe,
             os.path.join(ROOT, "tools/ioctl_capture/desktop_gl_vk_probe.c"), "-ldl"],
            check=True,
            timeout=compile_timeout,
        )

        def probe(devices, bad, *args, **extra):
            env = {"PATH": os.environ["PATH"], "LD_LIBRARY_PATH": d, "STUB_DEVICES": devices, "STUB_BAD": bad, **extra}
            return subprocess.run(
                [exe, *args],
                capture_output=True,
                text=True,
                check=False,
                timeout=10,
                env=env,
            )

        def run(devices, bad, *args):
            cp = probe(devices, bad, "--egl-device", *args)
            line = [x for x in cp.stdout.splitlines() if x.startswith("gles_result=")]
            return cp.returncode, (line[0] if line else "")

        # F6: the GBM path must not print PASS when the buffer or its dma-buf export failed (node: a plain file, no device)
        node = os.path.join(d, "node"); open(node, "w").close()

        def gbm(**extra):
            cp = probe("NVIDIA A", "", node, "--expect-renderer", "NVIDIA", **extra)
            return cp.returncode, [x for x in cp.stdout.splitlines() if x.startswith("gles_result=")]

        must(gbm() == (0, ["gles_result=PASS renderer=NVIDIA A"]), f"gbm healthy: {gbm()}")
        must(gbm(STUB_BO_FAIL="1") == (10, ["gles_result=FAIL renderer=NVIDIA A"]), f"gbm bo fail: {gbm(STUB_BO_FAIL='1')}")
        must(gbm(STUB_FD_FAIL="1") == (10, ["gles_result=FAIL renderer=NVIDIA A"]), f"gbm fd fail: {gbm(STUB_FD_FAIL='1')}")
        must(gbm(STUB_FAIL="glFinish") == (7, ["gles_result=FAIL renderer=NVIDIA A"]), "GBM ignored GL error")
        result = gbm(STUB_STRIDE="1023", STUB_FAIL="eglTerminate")
        must(result == (7, ["gles_result=FAIL renderer=NVIDIA A"]), f"GBM masked cleanup failure: {result}")
        must(gbm(STUB_SYNC="1") == (0, ["gles_result=PASS renderer=NVIDIA A"]), "optional fence unavailable")

        # A second device cannot hide a render or cleanup failure on a matching GPU.
        cleanup = ["unbind", "eglDestroyContext", "eglDestroySurface", "eglTerminate"]
        for step in ("eglBindAPI", "glFinish", "eglDestroySync", *cleanup):
            bind = step == "eglBindAPI"
            cp = probe("NVIDIA A" if bind else "NVIDIA A,NVIDIA B", "", "--egl-device",
                       "--expect-renderer", "NVIDIA", STUB_FAIL=step, STUB_SYNC="1")
            trace = [line[5:] for line in cp.stdout.splitlines() if line.startswith("step=")]
            expected = ["eglBindAPI", "eglTerminate"] if bind else ["eglBindAPI", "eglDestroySync", *cleanup]
            must(trace == expected, f"{step} cleanup: {trace}")
            renderer = "none" if bind else "NVIDIA A"
            diagnostic = "0x505" if step == "glFinish" else step
            must(cp.returncode == (4 if bind else 7) and diagnostic in cp.stderr
                 and f"gles_result=FAIL renderer={renderer}" in cp.stdout.splitlines(), f"{step}: {cp}")
        # sanity: a healthy expected device passes
        must(run("NVIDIA A", "", "--expect-renderer", "NVIDIA") == (0, "gles_result=PASS renderer=NVIDIA A"), "healthy")
        # F1 (a): two matching devices, the first reads back wrong pixels: final, later device cannot turn it into PASS
        r = run("NVIDIA A,NVIDIA B", "1", "--expect-renderer", "NVIDIA")
        must(r == (7, "gles_result=FAIL renderer=NVIDIA A"), f"two matching, first bad: {r}")
        # without an expectation a later llvmpipe device does not hide the failure either
        r = run("NVIDIA A,llvmpipe", "1")
        must(r == (7, "gles_result=FAIL renderer=NVIDIA A"), f"no expectation, first bad: {r}")
        # F1 (b): expected device bad, second device a renderer mismatch: exit 7 and the expected device's name
        r = run("NVIDIA A,llvmpipe", "1", "--expect-renderer", "NVIDIA")
        must(r == (7, "gles_result=FAIL renderer=NVIDIA A"), f"bad then mismatch: {r}")
        # reverse order: a mismatching device first, then the expected one with wrong pixels
        r = run("AMD X,NVIDIA A", "2", "--expect-renderer", "NVIDIA")
        must(r == (7, "gles_result=FAIL renderer=NVIDIA A"), f"mismatch then bad: {r}")
        # a mismatching device with wrong pixels does not end the search; the expected one can still pass
        r = run("llvmpipe,NVIDIA A", "1", "--expect-renderer", "NVIDIA")
        must(r == (0, "gles_result=PASS renderer=NVIDIA A"), f"other bad, expected good: {r}")
        # only mismatching devices: renderer mismatch (8)
        r = run("AMD X", "", "--expect-renderer", "NVIDIA")
        must(r[0] == 8, f"mismatch only: {r}")

        # A linear 256-pixel XRGB8888 row needs 1024 bytes. Other layouts are opaque.
        for stride, modifier, rc in ((0, "0", 10), (1023, "0", 10), (1024, "0", 0), (1280, "0", 0),
                                     (512, "0x300000000606014", 0), (512, "0xffffffffffffff", 0)):
            result = gbm(STUB_STRIDE=str(stride), STUB_MODIFIER=modifier)
            verdict = "FAIL" if rc else "PASS"
            must(result == (rc, [f"gles_result={verdict} renderer=NVIDIA A"]),
                 f"stride={stride} modifier={modifier}: {result}")

        # Report DRM_FORMAT_MOD_INVALID when the optional query is unavailable.
        build_gbm("-DSTUB_NO_MODIFIER")
        cp = subprocess.run([exe, node], capture_output=True, text=True, timeout=10,
                            env={"LD_LIBRARY_PATH": d, "STUB_DEVICES": "NVIDIA A", "STUB_STRIDE": "512"})
        must(cp.returncode == 0 and "stride=512 modifier=0xffffffffffffff " in cp.stdout,
             f"missing modifier query: {cp}")
    print("gl_vk_probe egl-device: ok")


if __name__ == "__main__":
    main()
