/* CPU-only CUDA, NVENC and NVML for test_nvenc_session_limit.py: tools/nvenc_session_limit.c with no library or device.
 * Each encoder takes 8 MiB of video memory and BAR1. LIMIT_STEP fails once LIMIT_AT encoders have passed it. */
#include <dlfcn.h>
static void *lookup(void *lib, const char *name);
static void *open_library(const char *name);
#define dlopen(name, flags) open_library(name)
#define dlsym(lib, name) lookup(lib, name)
#define main limit_main
#include "../../tools/nvenc_session_limit.c"
#undef main
#undef dlopen
#undef dlsym

/* sizeof from the public 11.1 nvEncodeAPI.h (LP64). */
_Static_assert(sizeof(NV_ENC_CREATE_INPUT_BUFFER_L) == 776, "input buffer size");
_Static_assert(sizeof(NV_ENC_CREATE_BITSTREAM_BUFFER_L) == 776, "bitstream buffer size");

static int opened, live, buffers_live, passed[4], tokens[MAX_SESSIONS];
static unsigned long long allocated;
static int failed;

static int is(const char *key, const char *value) {
    const char *v = getenv(key);
    return v && !strcmp(v, value);
}

static NVENCSTATUS gate(int index, const char *name) {
    const char *at = getenv("LIMIT_AT");
    if (is("LIMIT_STEP", name) && at && passed[index] == atoi(at)) {
        failed = 1;
        return 10;
    }
    passed[index]++;
    return 0;
}

static CUresult init(unsigned int flags) { return (int)flags; }
static CUresult by_bdf(CUdevice *dev, const char *bdf) { *dev = 0; return bdf[0] != '0'; }
static CUresult get_bdf(char *out, int n, CUdevice dev) {
    snprintf(out, (size_t)n, "0000:0%d:00.0", is("STUB", "other-device") ? 9 : dev + 1);
    return 0;
}
static CUresult ctx_new(CUcontext *ctx, unsigned int flags, CUdevice dev) {
    *ctx = &tokens;
    return (int)flags + dev;
}
/* A context destroyed with something still in it fails the run. */
static CUresult ctx_free(CUcontext ctx) { return ctx != &tokens || live || buffers_live || allocated; }
static CUresult mem_new(CUdeviceptr *p, size_t bytes) {
    if (failed && bytes != (16u << 20)) return 1;
    if (is("STUB", "vram-full")) return 2;
    allocated += bytes;
    *p = bytes;
    return 0;
}
static CUresult mem_del(CUdeviceptr p) { allocated -= p; return 0; }

static NVENCSTATUS enc_open(NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_L *p, void **enc) {
    if (p->device != &tokens || p->version != 0x7101000bu) return 15;
    NVENCSTATUS st = gate(0, "open");
    if (st) return st;
    tokens[opened] = 1;
    *enc = &tokens[opened++];
    live++;
    return 0;
}
static NVENCSTATUS enc_preset(void *enc, NV_GUID codec, NV_GUID preset, uint32_t tuning, NV_ENC_PRESET_CONFIG_L *cfg) {
    return enc && codec.Data1 == 0x790cdc88u && preset.Data1 == 0xfc0a8d3eu && tuning == 2 &&
           cfg->version == 0xf104000bu && cfg->presetCfg.version == 0xf107000bu ? 0 : 15;
}
static NVENCSTATUS enc_init(void *enc, NV_ENC_INITIALIZE_PARAMS_L *p) {
    const NV_ENC_CONFIG_L *c = p->encodeConfig;
    if (!enc || p->tuningInfo != 2 || p->encodeWidth != 1280 || p->encodeHeight != 720 || c->gopLength != 50 ||
        c->rcParams[1] != 2 || c->rcParams[5] != 4000000)
        return 8;
    return gate(1, "initialize");
}
static NVENCSTATUS in_new(void *enc, NV_ENC_CREATE_INPUT_BUFFER_L *p) {
    NVENCSTATUS st = gate(2, "input_buffer");
    if (!st) { p->inputBuffer = enc; buffers_live++; }
    return st;
}
static NVENCSTATUS out_new(void *enc, NV_ENC_CREATE_BITSTREAM_BUFFER_L *p) {
    NVENCSTATUS st = gate(3, "bitstream_buffer");
    if (!st) { p->bitstreamBuffer = enc; buffers_live++; }
    return st;
}
static NVENCSTATUS buffer_del(void *enc, void *buffer) {
    if (enc != buffer || !*(int *)enc) return 15;
    buffers_live--;
    return 0;
}
static NVENCSTATUS enc_del(void *enc) {
    if (!enc) return 15;
    *(int *)enc = 0;
    live--;
    return 0;
}
static const char *last_error(void *enc) { return enc ? "no \"memory\"\n" : NULL; }

static NVENCSTATUS instance(NV_ENCODE_API_FUNCTION_LIST_L *fl) {
    if (is("STUB", "instance-error")) return 15;
    fl->fn[FN_OPEN_ENCODE_SESSION_EX] = enc_open;
    fl->fn[FN_GET_ENCODE_PRESET_CONFIG_EX] = enc_preset;
    fl->fn[FN_INITIALIZE_ENCODER] = enc_init;
    fl->fn[FN_CREATE_INPUT_BUFFER] = in_new;
    fl->fn[FN_DESTROY_INPUT_BUFFER] = buffer_del;
    fl->fn[FN_CREATE_BITSTREAM_BUFFER] = out_new;
    fl->fn[FN_DESTROY_BITSTREAM_BUFFER] = buffer_del;
    fl->fn[FN_DESTROY_ENCODER] = enc_del;
    fl->fn[FN_GET_LAST_ERROR_STRING] = last_error;
    return 0;
}

static int nvml_init(void) { return 0; }
static int nvml_device(const char *bdf, void **dev) { *dev = &tokens; return !bdf; }
static int nvml_fb(void *dev, NvmlMemory *m) {
    m->total = 8ull << 30;
    m->used = allocated + ((unsigned long long)live << 23);
    return !dev;
}
static int nvml_bar1(void *dev, NvmlMemory *m) {
    m->total = 256ull << 20;
    m->used = (unsigned long long)live << 23;
    return !dev || is("STUB", "no-bar1");
}

static void *open_library(const char *name) {
    return is("STUB", "no-nvml") && !strcmp(name, "libnvidia-ml.so.1") ? NULL : &tokens;
}

static void *lookup(void *lib, const char *name) {
    static const struct { const char *name; void *fn; } table[] = {
        {"cuInit", init}, {"cuDeviceGetByPCIBusId", by_bdf}, {"cuDeviceGetPCIBusId", get_bdf},
        {"cuCtxCreate_v2", ctx_new}, {"cuCtxDestroy_v2", ctx_free},
        {"cuMemAlloc_v2", mem_new}, {"cuMemFree_v2", mem_del}, {"NvEncodeAPICreateInstance", instance},
        {"nvmlInit_v2", nvml_init}, {"nvmlDeviceGetHandleByPciBusId_v2", nvml_device},
        {"nvmlDeviceGetMemoryInfo", nvml_fb}, {"nvmlDeviceGetBAR1MemoryInfo", nvml_bar1},
    };
    (void)lib;
    for (size_t i = 0; i < sizeof(table) / sizeof(table[0]); ++i)
        if (!strcmp(name, table[i].name)) return table[i].fn;
    abort();
}

int main(int argc, char **argv) { return limit_main(argc, argv); }
