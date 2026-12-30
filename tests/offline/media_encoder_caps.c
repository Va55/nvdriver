/* Exercise the complete report with no shared libraries or device calls.
 * The bitstream fixture uses a different NVENC API and has no RM queries. */
#include <dlfcn.h>
#include <fcntl.h>
#include <sys/ioctl.h>
#include <unistd.h>

static void *lookup(const char *name);
static int fake_ioctl(int fd, unsigned long request, void *arg);
#define dlopen(name, flags) ((void *)1)
#define dlsym(lib, name) lookup(name)
#define dlclose(lib) ((void)(lib))
#define open(path, flags) 42
#define ioctl fake_ioctl
#define close(fd) ((void)(fd))
#include "../../tools/cuda_nvdec_nvenc_nvlink_parity.c"

static int scenario(const char *value) {
    const char *selected = getenv("CAPS_TEST");
    return selected && !strcmp(selected, value);
}

/* Keep the unrelated telemetry and decoder stages successful unless injected. */
static int fake_ioctl(int fd, unsigned long request, void *arg) {
    if (fd != 42) abort();
    if (_IOC_NR(request) == NV_ESC_RM_ALLOC) {
        NVOS64_PARAMS *p = arg;
        if (!p->hObjectNew) p->hObjectNew = 1;
    } else if (_IOC_NR(request) == NV_ESC_RM_CONTROL) {
        NVOS54_PARAMS *p = arg;
        memset((void *)(uintptr_t)p->params, 0, p->paramsSize);
    } else if (_IOC_NR(request) == NV_ESC_RM_FREE) {
        NVOS00_PARAMS *p = arg;
        fputs("rm_free\n", stderr);
        if (scenario("rm-free-error") && p->hObjectOld == 0x20001u) {
            p->status = 0x57u;
        }
    }
    return 0;
}

static CUresult init(unsigned int flags) { return (int)flags; }
static CUresult device(CUdevice *dev, int ordinal) { *dev = ordinal; return 0; }
static CUresult name(char *buf, int n, CUdevice dev) {
    if (scenario("name-error")) return 101;
    snprintf(buf, n, "mock %d", dev);
    return 0;
}
static CUresult context(CUcontext *ctx, unsigned int flags, CUdevice dev) {
    *ctx = (void *)1;
    return flags || dev;
}
static CUresult release(void *obj) { return !obj; }
static CUresult release_ctx(void *obj) { return scenario("ctx-destroy-error") ? 700 : !obj; }
static CUresult release_lock(void *obj) { return scenario("lock-destroy-error") ? 700 : !obj; }
static CUresult lock(CUvideoctxlock *result, CUcontext ctx) { *result = ctx; return 0; }
static CUresult decoder(CUvideodecoder *result, CUVIDDECODECREATEINFO_LOCAL *info) {
    *result = info->vidLock;
    return 0;
}
static CUresult decoder_caps(CUVIDDECODECAPS_LOCAL *caps) { caps->bIsSupported = 1; return 0; }

static NVENCSTATUS version(uint32_t *ver) { *ver = (12u << 4) | 2u; return 0; }
static NVENCSTATUS session(NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_LOCAL *op, void **enc) {
    *enc = op->device;
    return 0;
}
static NVENCSTATUS count(void *enc, uint32_t *n) {
    (void)enc;
    if (scenario("empty")) *n = 0;
    else *n = scenario("oversize") ? 17 : 2;
    return scenario("count-error") ? 8 : 0;
}
static NVENCSTATUS enumerate(void *enc, NV_GUID *guids, uint32_t size, uint32_t *n) {
    (void)enc;
    if (size < 2) abort();
    guids[0] = GUID_HEVC;
    guids[1] = GUID_H264;
    /* Same prefix, different GUID. */
    if (scenario("h264-only") || scenario("neither")) guids[0].Data4[7] ^= 1;
    if (scenario("hevc-only") || scenario("neither")) guids[1].Data4[7] ^= 1;
    *n = scenario("short") ? 1 : scenario("overrun") ? size + 1 : size;
    return scenario("list-error") ? 8 : 0;
}
static NVENCSTATUS caps(void *enc, NV_GUID codec, NV_ENC_CAPS_PARAM_LOCAL *p, int *out) {
    (void)enc;
    int h264 = codec.Data1 == GUID_H264.Data1;
    fprintf(stderr, "%s:%u\n", h264 ? "h264" : "hevc", p->capsToQuery);
    if (h264 && scenario("h264-error") && p->capsToQuery == NV_ENC_CAPS_WIDTH_MAX) return 8;
    if (!h264 && scenario("hevc-error") && p->capsToQuery == NV_ENC_CAPS_HEIGHT_MIN) return 20;
    *out = 0;
    return 0;
}
static NVENCSTATUS destroy(void *enc) { fputs("destroy\n", stderr); return !enc; }
static NVENCSTATUS instance(NV_ENCODE_API_FUNCTION_LIST_LOCAL *fl) {
    fl->fn[NVENC_FN_OPEN_ENCODE_SESSION_EX] = session;
    fl->fn[NVENC_FN_GET_ENCODE_GUID_COUNT] = count;
    fl->fn[NVENC_FN_GET_ENCODE_GUIDS] = enumerate;
    fl->fn[NVENC_FN_GET_ENCODE_CAPS] = caps;
    fl->fn[NVENC_FN_DESTROY_ENCODER] = destroy;
    return 0;
}

static void *lookup(const char *symbol) {
    if (!strcmp(symbol, "cuInit")) return init;
    if (!strcmp(symbol, "cuDeviceGet")) return device;
    if (!strcmp(symbol, "cuDeviceGetName")) return name;
    if (!strcmp(symbol, "cuCtxCreate_v2")) return context;
    if (!strcmp(symbol, "cuCtxDestroy_v2")) return release_ctx;
    if (!strcmp(symbol, "cuvidGetDecoderCaps")) return decoder_caps;
    if (!strcmp(symbol, "cuvidCtxLockCreate")) return lock;
    if (!strcmp(symbol, "cuvidCreateDecoder")) return decoder;
    if (!strcmp(symbol, "cuvidDestroyDecoder")) return release;
    if (!strcmp(symbol, "cuvidCtxLockDestroy")) return release_lock;
    if (!strcmp(symbol, "NvEncodeAPIGetMaxSupportedVersion")) return version;
    if (!strcmp(symbol, "NvEncodeAPICreateInstance")) return instance;
    abort();
}
