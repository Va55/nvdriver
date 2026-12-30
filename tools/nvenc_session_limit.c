/* Where NVENC encoder initialisation stops in one process, and what memory looks like at that point (#3292).
 *
 * Opens HEVC encoders one at a time on one CUDA context, set up as in the report: preset P1, low latency, NV12,
 * CBR 4 Mbit/s, GOP 50, no B frames, 25 fps. Each gets BUFFERS input and bitstream buffers. No picture is encoded.
 * The first failure ends the run. Two JSON lines are printed: the measurement, then the teardown.
 *
 * Build:
 *   cc -O2 -Wall -Wextra tools/nvenc_session_limit.c -ldl -o target/hardware-hello/nvenc-session-limit
 * Run (each call with its own timeout; note the commit of the loaded module):
 *   timeout 120 target/hardware-hello/nvenc-session-limit --pci-bdf 0000:01:00.0 --size 720x576
 *   timeout 120 target/hardware-hello/nvenc-session-limit --pci-bdf 0000:01:00.0 --size 1280x720
 *   sudo dmesg | grep -E 'BAR1|nvidia_rs: rt '
 *
 * Reading the result:
 *   - "stopped_at" null: all --max encoders initialised.
 *   - "samples" are [encoders, video memory used, BAR1 used] in bytes, from NVML, starting before the first encoder.
 *   - "alloc_after_rc" is a 16 MiB cuMemAlloc right after the failure. 0 means that this much was still free; compare
 *     "fb_used" with "fb_total" to see whether the card was nearly full.
 *   - A non-zero status for `RM_MAP_MEMORY`, `RM_ALLOC` or `RM_CONTROL` identifies a failed ioctl. For
 *     `RM_MAP_MEMORY`, check the mapping target and failure path before attributing it to BAR1. Client or handle
 *     validation and system memory mappings can produce the same log entry. These lines are rate limited and need
 *     runtime_engines. "uptime" is the failed attempt's time on the clock of the kernel log, to within its drift.
 *   - --ballast-mib N holds N MiB of video memory from before the first encoder. A lower count with "fb_used"
 *     still far below "fb_total" shows sensitivity to ballast. Allocation placement and a shared allocation
 *     budget could both explain the drop.
 */
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#include "nvenc_abi.h"

#define MAX_SESSIONS 256u
#define MAX_BUFFERS 64u
#define PROBE_BYTES ((size_t)16 << 20)

enum {
    NV_ENC_TUNING_INFO_LOW_LATENCY = 2,
    NV_ENC_PARAMS_RC_CBR = 0x2,
    FN_GET_LAST_ERROR_STRING = 37,
    /* 32-bit words of NV_ENC_RC_PARAMS */
    RC_MODE = 1,
    RC_AVERAGE_BIT_RATE = 5,
};

/* NV_ENC_PRESET_P1_GUID: {fc0a8d3e-45f8-4cf8-80c7-298871590ebf} */
static const NV_GUID GUID_PRESET_P1 = {
    0xfc0a8d3eu, 0x45f8u, 0x4cf8u, {0x80, 0xc7, 0x29, 0x88, 0x71, 0x59, 0x0e, 0xbf}
};

typedef const char *(*PNVENCGETLASTERRORSTRING)(void *);
typedef CUresult (*fn_cuMemAlloc_v2)(CUdeviceptr *, size_t);
typedef CUresult (*fn_cuMemFree_v2)(CUdeviceptr);

/* nvmlMemory_t is {total, free, used}, nvmlBAR1Memory_t {bar1Total, bar1Free, bar1Used}. */
typedef struct { unsigned long long total, free, used; } NvmlMemory;
typedef int (*fn_nvmlInit)(void);
typedef int (*fn_nvmlByBdf)(const char *, void **);
typedef int (*fn_nvmlMemory)(void *, NvmlMemory *);

typedef struct { void *device; fn_nvmlMemory fb, bar1; } Nvml;
typedef struct { NvmlMemory fb, bar1; int fb_ok, bar1_ok; } Sample;
typedef struct { void *encoder, *inputs[MAX_BUFFERS], *outputs[MAX_BUFFERS]; } Session;

typedef struct {
    PNVENCOPENENCODESESSIONEX open;
    PNVENCGETENCODEPRESETCONFIGEX preset;
    PNVENCINITIALIZEENCODER init;
    PNVENCCREATEINPUTBUFFER create_in;
    PNVENCDESTROYINPUTBUFFER destroy_in;
    PNVENCCREATEBITSTREAMBUFFER create_out;
    PNVENCDESTROYBITSTREAMBUFFER destroy_out;
    PNVENCDESTROYENCODER destroy;
    PNVENCGETLASTERRORSTRING last_error;
} Api;

static Session sessions[MAX_SESSIONS];
static Sample samples[MAX_SESSIONS + 1];

static Sample take_sample(const Nvml *nvml) {
    Sample s = {0};
    s.fb_ok = nvml->fb && nvml->fb(nvml->device, &s.fb) == 0;
    s.bar1_ok = nvml->bar1 && nvml->bar1(nvml->device, &s.bar1) == 0;
    return s;
}

static void print_bytes(int ok, unsigned long long value) {
    if (ok) printf("%llu", value);
    else printf("null");
}

static void print_string(const char *s) {
    if (!s) {
        printf("null");
        return;
    }
    putchar('"');
    for (; *s; ++s) {
        unsigned char c = (unsigned char)*s;
        if (c == '"' || c == '\\') printf("\\%c", c);
        else if (c < 0x20 || c > 0x7e) printf("\\u%04x", c);
        else putchar(c);
    }
    putchar('"');
}

static double uptime(void) {
    struct timespec ts = {0};
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (double)ts.tv_sec + (double)ts.tv_nsec / 1e9;
}

/* Takes one encoder as far as it goes. What was created stays in `s` for teardown, also after a failure. */
static NVENCSTATUS start_session(const Api *api, CUcontext ctx, uint32_t w, uint32_t h, uint32_t buffers,
                                 Session *s, const char **step) {
    NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_L op = {
        .version = NVENC_STRUCT_VER(1), .deviceType = NV_ENC_DEVICE_TYPE_CUDA,
        .device = ctx, .apiVersion = NVENC_API_VER,
    };
    *step = "open";
    NVENCSTATUS st = api->open(&op, &s->encoder);
    if (st) return st;
    if (!s->encoder) return NV_ENC_ERR_INVALID_PARAM;

    NV_ENC_PRESET_CONFIG_L pc = {.version = NVENC_STRUCT_VER(4) | (1u << 31)};
    pc.presetCfg.version = NVENC_STRUCT_VER(7) | (1u << 31);
    *step = "preset";
    st = api->preset(s->encoder, GUID_CODEC_HEVC, GUID_PRESET_P1, NV_ENC_TUNING_INFO_LOW_LATENCY, &pc);
    if (st) return st;
    pc.presetCfg.gopLength = 50;
    pc.presetCfg.frameIntervalP = 1;
    pc.presetCfg.rcParams[RC_MODE] = NV_ENC_PARAMS_RC_CBR;
    pc.presetCfg.rcParams[RC_AVERAGE_BIT_RATE] = 4000000;

    NV_ENC_INITIALIZE_PARAMS_L ip = {
        .version = NVENC_STRUCT_VER(5) | (1u << 31),
        .encodeGUID = GUID_CODEC_HEVC, .presetGUID = GUID_PRESET_P1,
        .encodeWidth = w, .encodeHeight = h, .darWidth = w, .darHeight = h,
        .frameRateNum = 25, .frameRateDen = 1, .enablePTD = 1,
        .encodeConfig = &pc.presetCfg, .tuningInfo = NV_ENC_TUNING_INFO_LOW_LATENCY,
    };
    *step = "initialize";
    st = api->init(s->encoder, &ip);
    for (uint32_t i = 0; !st && i < buffers; ++i) {
        NV_ENC_CREATE_INPUT_BUFFER_L in = {
            .version = NVENC_STRUCT_VER(1), .width = w, .height = h, .bufferFmt = NV_ENC_BUFFER_FORMAT_NV12,
        };
        *step = "input_buffer";
        st = api->create_in(s->encoder, &in);
        st = store_created_buffer(st, in.inputBuffer, &s->inputs[i]);
        if (st) break;
        NV_ENC_CREATE_BITSTREAM_BUFFER_L out = {.version = NVENC_STRUCT_VER(1)};
        *step = "bitstream_buffer";
        st = api->create_out(s->encoder, &out);
        st = store_created_buffer(st, out.bitstreamBuffer, &s->outputs[i]);
    }
    return st;
}

/* Buffers first: libnvcuvid can crash when an encoder with many live buffers is destroyed (#3292). */
static uint32_t stop_session(const Api *api, Session *s) {
    uint32_t errors = 0;
    if (!s->encoder) return 0;
    for (uint32_t i = 0; i < MAX_BUFFERS; ++i) {
        if (s->inputs[i]) errors += api->destroy_in(s->encoder, s->inputs[i]) != 0;
        if (s->outputs[i]) errors += api->destroy_out(s->encoder, s->outputs[i]) != 0;
    }
    return errors + (api->destroy(s->encoder) != 0);
}

/* Optional: without NVML the samples are null. */
static Nvml open_nvml(const char *bdf) {
    Nvml n = {0};
    void *lib = dlopen("libnvidia-ml.so.1", RTLD_NOW);
    if (!lib) return n;
    fn_nvmlInit init = (fn_nvmlInit)dlsym(lib, "nvmlInit_v2");
    fn_nvmlByBdf by_bdf = (fn_nvmlByBdf)dlsym(lib, "nvmlDeviceGetHandleByPciBusId_v2");
    if (!init || !by_bdf || init() != 0 || by_bdf(bdf, &n.device) != 0) return n;
    n.fb = (fn_nvmlMemory)dlsym(lib, "nvmlDeviceGetMemoryInfo");
    n.bar1 = (fn_nvmlMemory)dlsym(lib, "nvmlDeviceGetBAR1MemoryInfo");
    return n;
}

static int parse_u32(const char *s, uint32_t min, uint32_t max, char end, uint32_t *out, const char **rest) {
    char *stop = NULL;
    if (*s < '0' || *s > '9') return 0;
    unsigned long v = strtoul(s, &stop, 10);
    if (*stop != end || v < min || v > max) return 0;
    *out = (uint32_t)v;
    if (rest) *rest = stop + 1;
    return 1;
}

static int setup_error(const char *what, int rc) {
    printf("{\"error\":\"%s\",\"rc\":%d}\n", what, rc);
    return 1;
}

int main(int argc, char **argv) {
    const char *bdf = NULL;
    uint32_t w = 720, h = 576, max = 64, buffers = 4, ballast_mib = 0;
    int valid = argc % 2 == 1;
    for (int i = 1; valid && i + 1 < argc; i += 2) {
        const char *value = argv[i + 1], *height = NULL;
        if (!strcmp(argv[i], "--pci-bdf")) {
            bdf = value;
            valid = valid_bdf(bdf);
        } else if (!strcmp(argv[i], "--size")) {
            valid = parse_u32(value, 1, 8192, 'x', &w, &height) && parse_u32(height, 1, 8192, 0, &h, NULL);
        } else if (!strcmp(argv[i], "--max")) {
            valid = parse_u32(value, 1, MAX_SESSIONS, 0, &max, NULL);
        } else if (!strcmp(argv[i], "--buffers")) {
            valid = parse_u32(value, 0, MAX_BUFFERS, 0, &buffers, NULL);
        } else if (!strcmp(argv[i], "--ballast-mib")) {
            valid = parse_u32(value, 0, 1u << 20, 0, &ballast_mib, NULL);
        } else {
            valid = 0;
        }
    }
    if (!valid || !bdf) {
        fprintf(stderr, "usage: %s --pci-bdf dddd:bb:dd.f [--size WxH] [--max 1..%u] [--buffers 0..%u] "
                "[--ballast-mib N]\n", argv[0], MAX_SESSIONS, MAX_BUFFERS);
        return 2;
    }

    void *cuda = dlopen("libcuda.so.1", RTLD_NOW | RTLD_GLOBAL);
    void *nvenc = dlopen("libnvidia-encode.so.1", RTLD_NOW);
    if (!cuda || !nvenc) return setup_error("dlopen", 0);
    fn_cuInit cu_init = (fn_cuInit)dlsym(cuda, "cuInit");
    fn_cuCtxCreate_v2 ctx_create = (fn_cuCtxCreate_v2)dlsym(cuda, "cuCtxCreate_v2");
    fn_cuCtxDestroy_v2 ctx_destroy = (fn_cuCtxDestroy_v2)dlsym(cuda, "cuCtxDestroy_v2");
    fn_cuMemAlloc_v2 mem_alloc = (fn_cuMemAlloc_v2)dlsym(cuda, "cuMemAlloc_v2");
    fn_cuMemFree_v2 mem_free = (fn_cuMemFree_v2)dlsym(cuda, "cuMemFree_v2");
    fn_NvEncodeAPICreateInstance create =
        (fn_NvEncodeAPICreateInstance)dlsym(nvenc, "NvEncodeAPICreateInstance");
    if (!cu_init || !ctx_create || !ctx_destroy || !mem_alloc || !mem_free || !create)
        return setup_error("missing_symbol", 0);

    NV_ENCODE_API_FUNCTION_LIST_L fl = {.version = NVENC_STRUCT_VER(2)};
    NVENCSTATUS st = create(&fl);
    if (st) return setup_error("nvenc_instance", (int)st);
    Api api = {
        .open = (PNVENCOPENENCODESESSIONEX)fl.fn[FN_OPEN_ENCODE_SESSION_EX],
        .preset = (PNVENCGETENCODEPRESETCONFIGEX)fl.fn[FN_GET_ENCODE_PRESET_CONFIG_EX],
        .init = (PNVENCINITIALIZEENCODER)fl.fn[FN_INITIALIZE_ENCODER],
        .create_in = (PNVENCCREATEINPUTBUFFER)fl.fn[FN_CREATE_INPUT_BUFFER],
        .destroy_in = (PNVENCDESTROYINPUTBUFFER)fl.fn[FN_DESTROY_INPUT_BUFFER],
        .create_out = (PNVENCCREATEBITSTREAMBUFFER)fl.fn[FN_CREATE_BITSTREAM_BUFFER],
        .destroy_out = (PNVENCDESTROYBITSTREAMBUFFER)fl.fn[FN_DESTROY_BITSTREAM_BUFFER],
        .destroy = (PNVENCDESTROYENCODER)fl.fn[FN_DESTROY_ENCODER],
        .last_error = (PNVENCGETLASTERRORSTRING)fl.fn[FN_GET_LAST_ERROR_STRING],
    };
    if (!api.open || !api.preset || !api.init || !api.create_in || !api.destroy_in || !api.create_out ||
        !api.destroy_out || !api.destroy)
        return setup_error("nvenc_functions", 0);

    CUdevice dev = 0;
    CUcontext ctx = NULL;
    char observed[32];
    CUresult cr = cu_init(0);
    if (!cr) cr = select_device(bdf, NULL, (fn_cuDeviceGetByPCIBusId)dlsym(cuda, "cuDeviceGetByPCIBusId"),
                                (fn_cuDeviceGetPCIBusId)dlsym(cuda, "cuDeviceGetPCIBusId"), &dev, observed);
    if (cr) return setup_error("cuda_device", cr);
    cr = ctx_create(&ctx, 0, dev);
    if (cr) return setup_error("cuda_context", cr);
    CUdeviceptr ballast = 0, probe = 0;
    if (ballast_mib) cr = mem_alloc(&ballast, (size_t)ballast_mib << 20);
    if (cr) {
        (void)ctx_destroy(ctx);
        return setup_error("ballast", cr);
    }

    Nvml nvml = open_nvml(bdf);
    samples[0] = take_sample(&nvml);
    uint32_t ok = 0;
    const char *step = NULL;
    double before = 0, after = 0;
    for (; ok < max; ++ok) {
        before = uptime();
        st = start_session(&api, ctx, w, h, buffers, &sessions[ok], &step);
        after = uptime();
        if (st) break;
        samples[ok + 1] = take_sample(&nvml);
    }

    printf("{\"pci_bdf\":\"%s\",\"pid\":%ld,\"size\":\"%ux%u\",\"buffers\":%u,\"ballast_mib\":%u,\"requested\":%u,"
           "\"initialised\":%u,\"stopped_at\":", observed, (long)getpid(), w, h, buffers, ballast_mib, max, ok);
    if (st) {
        void *failed = sessions[ok].encoder;
        const char *text = api.last_error && failed ? api.last_error(failed) : NULL;
        Sample s = take_sample(&nvml);
        cr = mem_alloc(&probe, PROBE_BYTES);
        printf("{\"step\":\"%s\",\"status\":%u,\"text\":", step, st);
        print_string(text);
        printf(",\"uptime\":[%.6f,%.6f],\"fb_used\":", before, after);
        print_bytes(s.fb_ok, s.fb.used);
        printf(",\"bar1_used\":");
        print_bytes(s.bar1_ok, s.bar1.used);
        printf(",\"alloc_after_rc\":%d}", cr);
    } else {
        printf("null");
    }
    printf(",\"fb_total\":");
    print_bytes(samples[0].fb_ok, samples[0].fb.total);
    printf(",\"bar1_total\":");
    print_bytes(samples[0].bar1_ok, samples[0].bar1.total);
    printf(",\"samples\":[");
    for (uint32_t i = 0; i <= ok; ++i) {
        printf("%s[%u,", i ? "," : "", i);
        print_bytes(samples[i].fb_ok, samples[i].fb.used);
        putchar(',');
        print_bytes(samples[i].bar1_ok, samples[i].bar1.used);
        putchar(']');
    }
    printf("]}\n");
    fflush(stdout); /* keep the measurement if teardown crashes or hangs */

    uint32_t errors = 0;
    for (uint32_t i = 0; i < max; ++i) errors += stop_session(&api, &sessions[i]);
    if (probe) errors += mem_free(probe) != 0;
    if (ballast) errors += mem_free(ballast) != 0;
    errors += ctx_destroy(ctx) != 0;
    printf("{\"teardown_errors\":%u}\n", errors);
    return errors != 0;
}
