/* NVML clock VF offset probe (#3315 check): asks the loaded libnvidia-ml.so.1 for
 * the GPC/memory VF offsets and their min/max through the 0x2080_9029/0x2080_9030
 * path; prints each call's NVML return code and the value it filled.
 * Build: cc -O2 -Wall -Wextra nvml_vf_probe.c -ldl -o nvml_vf_probe
 * Run under the namespace launcher with the userspace's LD_LIBRARY_PATH. */
#include <dlfcn.h>
#include <stdio.h>

typedef int (*fn_init)(void);
typedef int (*fn_shutdown)(void);
typedef int (*fn_count)(unsigned *);
typedef int (*fn_handle)(unsigned, void **);
typedef int (*fn_get1)(void *, int *);
typedef int (*fn_get2)(void *, int *, int *);
typedef const char *(*fn_errstr)(int);

static void *sym(void *lib, const char *n) {
    void *p = dlsym(lib, n);
    if (!p) fprintf(stderr, "missing symbol: %s\n", n);
    return p;
}

int main(void) {
    void *lib = dlopen("libnvidia-ml.so.1", RTLD_NOW);
    if (!lib) { fprintf(stderr, "dlopen libnvidia-ml.so.1 failed: %s\n", dlerror()); return 2; }
    fn_init init = sym(lib, "nvmlInit_v2");
    fn_shutdown shut = sym(lib, "nvmlShutdown");
    fn_count count = sym(lib, "nvmlDeviceGetCount_v2");
    fn_handle handle = sym(lib, "nvmlDeviceGetHandleByIndex_v2");
    fn_get1 gpc = sym(lib, "nvmlDeviceGetGpcClkVfOffset");
    fn_get1 mem = sym(lib, "nvmlDeviceGetMemClkVfOffset");
    fn_get2 gpcmm = sym(lib, "nvmlDeviceGetGpcClkMinMaxVfOffset");
    fn_get2 memmm = sym(lib, "nvmlDeviceGetMemClkMinMaxVfOffset");
    fn_errstr errstr = sym(lib, "nvmlErrorString");
    if (!init || !shut || !count || !handle || !gpc || !mem || !gpcmm || !memmm) return 2;
    int rc = init();
    printf("nvmlInit_v2 rc=%d (%s)\n", rc, errstr ? errstr(rc) : "?");
    if (rc != 0) return 1;
    unsigned n = 0;
    rc = count(&n);
    printf("device count rc=%d n=%u\n", rc, n);
    if (rc != 0) { shut(); return 1; }
    int failed = 0;
    void *dev = NULL;
    rc = handle(0, &dev);
    printf("handle[0] rc=%d (%s)\n", rc, errstr ? errstr(rc) : "?");
    if (rc != 0) {
        failed = 1;
    } else {
        int v = -999, lo = -999, hi = -999;
        rc = gpc(dev, &v);
        printf("GetGpcClkVfOffset rc=%d (%s) offset=%d\n", rc, errstr ? errstr(rc) : "?", v);
        if (rc != 0) failed = 1;
        v = -999;
        rc = mem(dev, &v);
        printf("GetMemClkVfOffset rc=%d (%s) offset=%d\n", rc, errstr ? errstr(rc) : "?", v);
        /* rc 3 (NVML_ERROR_NOT_SUPPORTED) is the documented answer for this getter on
         * 620.85.02 on this chip; any other non-zero rc is an unexpected failure. */
        if (rc != 0 && rc != 3) failed = 1;
        rc = gpcmm(dev, &lo, &hi);
        printf("GetGpcClkMinMaxVfOffset rc=%d (%s) min=%d max=%d\n", rc, errstr ? errstr(rc) : "?", lo, hi);
        if (rc != 0) failed = 1;
        lo = hi = -999;
        rc = memmm(dev, &lo, &hi);
        printf("GetMemClkMinMaxVfOffset rc=%d (%s) min=%d max=%d\n", rc, errstr ? errstr(rc) : "?", lo, hi);
        if (rc != 0) failed = 1;
    }
    shut();
    return failed ? 1 : 0;
}
