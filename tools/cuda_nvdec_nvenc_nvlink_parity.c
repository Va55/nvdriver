/* Side-by-side GV100 NVDEC / NVENC Video Engine & NVLink / HSHUB Telemetry parity suite.
 *
 * Exercises:
 *   1. Real unmodified libnvcuvid.so.1:
 *      - cuvidGetDecoderCaps across H.264 / HEVC / VP9 (8-bit, 10-bit, 12-bit)
 *      - cuvidCtxLockCreate / cuvidCreateDecoder (H.264 256x256) / cuvidDestroyDecoder / cuvidCtxLockDestroy
 *   2. Real unmodified libnvidia-encode.so.1:
 *      - NvEncodeAPIGetMaxSupportedVersion + NvEncodeAPICreateInstance
 *      - nvEncOpenEncodeSessionEx (CUDA context)
 *      - nvEncGetEncodeGUIDCount / nvEncGetEncodeGUIDs
 *      - nvEncGetEncodeCaps (H.264 & HEVC: max width/height, B-frames, 10-bit, etc.)
 *      - nvEncDestroyEncoder
 *   3. Direct RM NVLink / HSHUB / PCIe Bus telemetry ioctls on /dev/nvidiactl:
 *      - NV2080_CTRL_CMD_NVLINK_GET_NVLINK_CAPS (0x20803001, 48 B)
 *      - NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS (0x20803002, 13344 B)
 *      - NV2080_CTRL_CMD_BUS_GET_INFO_V2 (0x20801823, 420 B)
 *
 * Build: cc -O2 -Wall -Wextra tools/cuda_nvdec_nvenc_nvlink_parity.c -ldl -o target/hardware-hello/cuda-nvdec-nvenc-nvlink-parity
 * Run:   target/hardware-hello/cuda-nvdec-nvenc-nvlink-parity
 */
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

/* ---------------- Minimal CUDA Driver API declarations ---------------- */
typedef int CUresult;
typedef int CUdevice;
typedef void *CUcontext;

typedef CUresult (*fn_cuInit)(unsigned int);
typedef CUresult (*fn_cuDeviceGet)(CUdevice *, int);
typedef CUresult (*fn_cuDeviceGetName)(char *, int, CUdevice);
typedef CUresult (*fn_cuCtxCreate_v2)(CUcontext *, unsigned int, CUdevice);
typedef CUresult (*fn_cuCtxDestroy_v2)(CUcontext);

/* ---------------- Minimal CUVID (libnvcuvid.so.1) ABI ---------------- */
typedef void *CUvideodecoder;
typedef void *CUvideoctxlock;

enum {
    CUDA_VIDEO_CODEC_H264 = 4,
    CUDA_VIDEO_CODEC_HEVC = 8,
    CUDA_VIDEO_CODEC_VP9  = 10,
};

enum {
    CUDA_VIDEO_CHROMA_420 = 1,
};

typedef struct {
    int eCodecType;
    int eChromaFormat;
    unsigned int nBitDepthMinus8;
    unsigned int reserved1[3];
    unsigned char bIsSupported;
    unsigned char nNumNVDECs;
    unsigned short nOutputFormatMask;
    unsigned int nMaxWidth;
    unsigned int nMaxHeight;
    unsigned int nMaxMBCount;
    unsigned short nMinWidth;
    unsigned short nMinHeight;
    unsigned char bIsHistogramSupported;
    unsigned char nCounterBitDepth;
    unsigned short nMaxHistogramBins;
    unsigned int reserved3[10];
} CUVIDDECODECAPS_LOCAL;

typedef struct {
    unsigned long ulWidth;
    unsigned long ulHeight;
    unsigned long ulNumDecodeSurfaces;
    int CodecType;
    int ChromaFormat;
    unsigned long ulCreationFlags;
    unsigned long bitDepthMinus8;
    unsigned long ulIntraDecodeOnly;
    unsigned long ulMaxWidth;
    unsigned long ulMaxHeight;
    unsigned long Reserved1;
    struct {
        short left;
        short top;
        short right;
        short bottom;
    } display_area;
    int OutputFormat;
    int DeinterlaceMode;
    unsigned long ulTargetWidth;
    unsigned long ulTargetHeight;
    unsigned long ulNumOutputSurfaces;
    CUvideoctxlock vidLock;
    struct {
        short left;
        short top;
        short right;
        short bottom;
    } target_rect;
    unsigned long enableHistogram;
    unsigned long Reserved2[4];
} CUVIDDECODECREATEINFO_LOCAL;

typedef CUresult (*fn_cuvidGetDecoderCaps)(CUVIDDECODECAPS_LOCAL *);
typedef CUresult (*fn_cuvidCtxLockCreate)(CUvideoctxlock *, CUcontext);
typedef CUresult (*fn_cuvidCtxLockDestroy)(CUvideoctxlock);
typedef CUresult (*fn_cuvidCreateDecoder)(CUvideodecoder *, CUVIDDECODECREATEINFO_LOCAL *);
typedef CUresult (*fn_cuvidDestroyDecoder)(CUvideodecoder);

/* ---------------- Minimal NVENC (libnvidia-encode.so.1) ABI ---------------- */
typedef uint32_t NVENCSTATUS;

typedef struct {
    uint32_t Data1;
    uint16_t Data2;
    uint16_t Data3;
    uint8_t  Data4[8];
} NV_GUID;

static const NV_GUID GUID_H264 = {
    0x6bc82762u, 0x4e63u, 0x4ca4u, {0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf}
};
static const NV_GUID GUID_HEVC = {
    0x790cdc88u, 0x4522u, 0x4d7bu, {0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03}
};

typedef struct {
    uint32_t version;
    uint32_t deviceType; /* 1 = NV_ENC_DEVICE_TYPE_CUDA */
    void    *device;
    void    *reserved;
    uint32_t apiVersion;
    uint32_t reserved1[253];
    void    *reserved2[64];
} NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_LOCAL;

typedef struct {
    uint32_t version;
    uint32_t capsToQuery;
    uint32_t reserved[62];
} NV_ENC_CAPS_PARAM_LOCAL;

typedef NVENCSTATUS (*PNVENCGETENCODEGUIDCOUNT)(void *encoder, uint32_t *encodeGUIDCount);
typedef NVENCSTATUS (*PNVENCGETENCODEGUIDS)(void *encoder, NV_GUID *GUIDs, uint32_t guidArraySize, uint32_t *GUIDCount);
typedef NVENCSTATUS (*PNVENCGETENCODECAPS)(void *encoder, NV_GUID encodeGUID, NV_ENC_CAPS_PARAM_LOCAL *capsParam, int *capsVal);
typedef NVENCSTATUS (*PNVENCDESTROYENCODER)(void *encoder);
typedef NVENCSTATUS (*PNVENCOPENENCODESESSIONEX)(NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_LOCAL *openSessionExParams, void **encoder);

typedef struct {
    uint32_t version;
    uint32_t reserved;
    void    *fn[318];
} NV_ENCODE_API_FUNCTION_LIST_LOCAL;

/* Indices into NV_ENCODE_API_FUNCTION_LIST_LOCAL.fn[] */
enum {
    NVENC_FN_GET_ENCODE_GUID_COUNT = 1,
    NVENC_FN_GET_ENCODE_GUIDS      = 4,
    NVENC_FN_GET_ENCODE_CAPS       = 7,
    NVENC_FN_DESTROY_ENCODER       = 27,
    NVENC_FN_OPEN_ENCODE_SESSION_EX = 29,
};

/* NV_ENC_CAPS enum values */
enum {
    NV_ENC_CAPS_NUM_MAX_BFRAMES       = 0,
    NV_ENC_CAPS_WIDTH_MAX             = 16,
    NV_ENC_CAPS_HEIGHT_MAX            = 17,
    NV_ENC_CAPS_MB_NUM_MAX            = 31,
    NV_ENC_CAPS_WIDTH_MIN             = 45,
    NV_ENC_CAPS_HEIGHT_MIN            = 46,
    NV_ENC_CAPS_SUPPORT_10BIT_ENCODE  = 39,
};

typedef NVENCSTATUS (*fn_NvEncodeAPIGetMaxSupportedVersion)(uint32_t *version);
typedef NVENCSTATUS (*fn_NvEncodeAPICreateInstance)(NV_ENCODE_API_FUNCTION_LIST_LOCAL *functionList);

static uint32_t nvenc_api_version(uint32_t max_ver) {
    uint32_t major = max_ver >> 4;
    uint32_t minor = max_ver & 0xfu;
    return major | (minor << 24);
}

static uint32_t nvenc_struct_version(uint32_t api_ver, uint32_t struct_ver) {
    return api_ver | (struct_ver << 16) | (0x7u << 28);
}

static int has_encoder_guid(const NV_GUID *guids, uint32_t count, const NV_GUID *codec) {
    for (uint32_t i = 0; i < count; ++i) {
        if (memcmp(&guids[i], codec, sizeof(*codec)) == 0) return 1;
    }
    return 0;
}

static void format_guid(const NV_GUID *g, char *out, size_t n) {
    snprintf(out, n, "%08x-%04x-%04x-%02x%02x-%02x%02x%02x%02x%02x%02x",
             g->Data1, g->Data2, g->Data3,
             g->Data4[0], g->Data4[1], g->Data4[2], g->Data4[3],
             g->Data4[4], g->Data4[5], g->Data4[6], g->Data4[7]);
}

/* ---------------- Direct RM ioctl helpers ---------------- */
#define NV_IOCTL_MAGIC 'F'
#define NV_ESC_RM_FREE    0x29
#define NV_ESC_RM_CONTROL 0x2a
#define NV_ESC_RM_ALLOC   0x2b

typedef struct {
    uint32_t hRoot;
    uint32_t hObjectParent;
    uint32_t hObjectNew;
    uint32_t hClass;
    uint64_t pAllocParms;
    uint64_t pRightsRequested;
    uint32_t paramsSize;
    uint32_t flags;
    uint32_t status;
    uint32_t pad;
} NVOS64_PARAMS;

typedef struct {
    uint32_t hClient;
    uint32_t hObject;
    uint32_t cmd;
    uint32_t flags;
    uint64_t params;
    uint32_t paramsSize;
    uint32_t status;
} NVOS54_PARAMS;

typedef struct {
    uint32_t hRoot;
    uint32_t hObjectParent;
    uint32_t hObjectOld;
    uint32_t status;
} NVOS00_PARAMS;

static uint32_t rm_alloc(int fd, uint32_t root, uint32_t parent, uint32_t obj, uint32_t cls,
                         void *params, uint32_t size, uint32_t *out_obj) {
    NVOS64_PARAMS p;
    memset(&p, 0, sizeof(p));
    p.hRoot = root;
    p.hObjectParent = parent;
    p.hObjectNew = obj;
    p.hClass = cls;
    p.pAllocParms = (uint64_t)(uintptr_t)params;
    p.paramsSize = size;
    if (ioctl(fd, _IOWR(NV_IOCTL_MAGIC, NV_ESC_RM_ALLOC, NVOS64_PARAMS), &p) < 0) {
        return 0xffff0000u | (uint32_t)errno;
    }
    if (out_obj) *out_obj = p.hObjectNew;
    return p.status;
}

static uint32_t rm_control(int fd, uint32_t client, uint32_t obj, uint32_t cmd,
                           void *params, uint32_t size) {
    NVOS54_PARAMS p;
    memset(&p, 0, sizeof(p));
    p.hClient = client;
    p.hObject = obj;
    p.cmd = cmd;
    p.params = (uint64_t)(uintptr_t)params;
    p.paramsSize = size;
    if (ioctl(fd, _IOWR(NV_IOCTL_MAGIC, NV_ESC_RM_CONTROL, NVOS54_PARAMS), &p) < 0) {
        return 0xffff0000u | (uint32_t)errno;
    }
    return p.status;
}

static uint32_t rm_free(int fd, uint32_t root, uint32_t parent, uint32_t obj) {
    NVOS00_PARAMS p;
    memset(&p, 0, sizeof(p));
    p.hRoot = root;
    p.hObjectParent = parent;
    p.hObjectOld = obj;
    if (ioctl(fd, _IOWR(NV_IOCTL_MAGIC, NV_ESC_RM_FREE, NVOS00_PARAMS), &p) < 0) {
        return 0xffff0000u | (uint32_t)errno;
    }
    return p.status;
}

static void record_rm_free(uint32_t *first_err, int fd, uint32_t root, uint32_t parent, uint32_t obj) {
    uint32_t fr = rm_free(fd, root, parent, obj);
    if (fr != 0 && *first_err == 0) {
        *first_err = fr;
    }
}

int main(int argc, char **argv) {
    if (argc != 1) {
        fprintf(stderr, "usage: %s\n", argv[0]);
        return 2;
    }
    int passed = 1;

    /* 1. Initialize CUDA context via unmodified libcuda.so.1 */
    void *libcuda = dlopen("libcuda.so.1", RTLD_NOW | RTLD_GLOBAL);
    if (!libcuda) {
        fprintf(stderr, "dlopen(libcuda.so.1) failed: %s\n", dlerror());
        return 1;
    }
    fn_cuInit p_cuInit = (fn_cuInit)dlsym(libcuda, "cuInit");
    fn_cuDeviceGet p_cuDeviceGet = (fn_cuDeviceGet)dlsym(libcuda, "cuDeviceGet");
    fn_cuDeviceGetName p_cuDeviceGetName = (fn_cuDeviceGetName)dlsym(libcuda, "cuDeviceGetName");
    fn_cuCtxCreate_v2 p_cuCtxCreate = (fn_cuCtxCreate_v2)dlsym(libcuda, "cuCtxCreate_v2");
    fn_cuCtxDestroy_v2 p_cuCtxDestroy = (fn_cuCtxDestroy_v2)dlsym(libcuda, "cuCtxDestroy_v2");
    if (!p_cuInit || !p_cuDeviceGet || !p_cuDeviceGetName ||
        !p_cuCtxCreate || !p_cuCtxDestroy) {
        printf("{\"passed\":false,\"error\":\"missing_cuda_symbols\"}\n");
        dlclose(libcuda);
        return 1;
    }

    CUresult cr = p_cuInit(0);
    CUdevice dev = 0;
    CUcontext ctx = NULL;
    char dev_name[128] = {0};
    if (cr == 0) cr = p_cuDeviceGet(&dev, 0);
    if (cr == 0) cr = p_cuDeviceGetName(dev_name, sizeof(dev_name), dev);
    if (cr == 0) cr = p_cuCtxCreate(&ctx, 0, dev);
    if (cr != 0) {
        printf("{\"passed\":false,\"error\":\"cuda_init_failed\",\"cu_rc\":%d}\n", cr);
        dlclose(libcuda);
        return 1;
    }

    /* 2. NVDEC via real unmodified libnvcuvid.so.1 */
    void *libcuvid = dlopen("libnvcuvid.so.1", RTLD_NOW);
    int cuvid_loaded = (libcuvid != NULL);
    struct {
        const char *name;
        int codec;
        unsigned int bit_depth_minus8;
        int rc;
        CUVIDDECODECAPS_LOCAL caps;
    } dec_queries[5] = {
        {"h264_8bit",  CUDA_VIDEO_CODEC_H264, 0, -1, {0}},
        {"hevc_8bit",  CUDA_VIDEO_CODEC_HEVC, 0, -1, {0}},
        {"hevc_10bit", CUDA_VIDEO_CODEC_HEVC, 2, -1, {0}},
        {"hevc_12bit", CUDA_VIDEO_CODEC_HEVC, 4, -1, {0}},
        {"vp9_8bit",   CUDA_VIDEO_CODEC_VP9,  0, -1, {0}},
    };
    int cuvid_lock_rc = -1;
    int cuvid_create_rc = -1;
    int cuvid_destroy_rc = -1;
    int cuvid_lock_destroy_rc = -1;

    if (libcuvid) {
        fn_cuvidGetDecoderCaps p_getCaps = (fn_cuvidGetDecoderCaps)dlsym(libcuvid, "cuvidGetDecoderCaps");
        fn_cuvidCtxLockCreate p_lockCreate = (fn_cuvidCtxLockCreate)dlsym(libcuvid, "cuvidCtxLockCreate");
        fn_cuvidCtxLockDestroy p_lockDestroy = (fn_cuvidCtxLockDestroy)dlsym(libcuvid, "cuvidCtxLockDestroy");
        fn_cuvidCreateDecoder p_createDec = (fn_cuvidCreateDecoder)dlsym(libcuvid, "cuvidCreateDecoder");
        fn_cuvidDestroyDecoder p_destroyDec = (fn_cuvidDestroyDecoder)dlsym(libcuvid, "cuvidDestroyDecoder");

        for (int i = 0; i < 5; i++) {
            memset(&dec_queries[i].caps, 0, sizeof(dec_queries[i].caps));
            dec_queries[i].caps.eCodecType = dec_queries[i].codec;
            dec_queries[i].caps.eChromaFormat = CUDA_VIDEO_CHROMA_420;
            dec_queries[i].caps.nBitDepthMinus8 = dec_queries[i].bit_depth_minus8;
            dec_queries[i].rc = p_getCaps ? p_getCaps(&dec_queries[i].caps) : -999;
            if (dec_queries[i].rc != 0) passed = 0;
        }

        CUvideoctxlock lock = NULL;
        cuvid_lock_rc = p_lockCreate ? p_lockCreate(&lock, ctx) : -999;
        if (cuvid_lock_rc == 0 && lock) {
            CUVIDDECODECREATEINFO_LOCAL dci;
            memset(&dci, 0, sizeof(dci));
            dci.ulWidth = 256;
            dci.ulHeight = 256;
            dci.ulNumDecodeSurfaces = 4;
            dci.CodecType = CUDA_VIDEO_CODEC_H264;
            dci.ChromaFormat = CUDA_VIDEO_CHROMA_420;
            dci.ulCreationFlags = 0; /* cudaVideoCreate_PreferCUVID */
            dci.bitDepthMinus8 = 0;
            dci.ulMaxWidth = 256;
            dci.ulMaxHeight = 256;
            dci.display_area.right = 256;
            dci.display_area.bottom = 256;
            dci.OutputFormat = 0; /* NV12 */
            dci.DeinterlaceMode = 0; /* Weave */
            dci.ulTargetWidth = 256;
            dci.ulTargetHeight = 256;
            dci.ulNumOutputSurfaces = 2;
            dci.vidLock = lock;
            dci.target_rect.right = 256;
            dci.target_rect.bottom = 256;

            CUvideodecoder dec = NULL;
            cuvid_create_rc = p_createDec ? p_createDec(&dec, &dci) : -999;
            if (cuvid_create_rc == 0 && dec) {
                cuvid_destroy_rc = p_destroyDec ? p_destroyDec(dec) : -999;
            }
            cuvid_lock_destroy_rc = p_lockDestroy ? p_lockDestroy(lock) : -999;
        }
        if (cuvid_lock_rc != 0 || cuvid_create_rc != 0 ||
            cuvid_destroy_rc != 0 || cuvid_lock_destroy_rc != 0) {
            passed = 0;
        }
        dlclose(libcuvid);
    } else {
        passed = 0;
    }

    /* 3. NVENC via real unmodified libnvidia-encode.so.1 */
    void *libnvenc = dlopen("libnvidia-encode.so.1", RTLD_NOW);
    int nvenc_loaded = (libnvenc != NULL);
    uint32_t nvenc_max_ver = 0;
    uint32_t nvenc_max_ver_rc = 999;
    uint32_t nvenc_create_inst_rc = 999;
    uint32_t nvenc_open_rc = 999;
    uint32_t nvenc_guid_count_rc = 999;
    uint32_t nvenc_guids_rc = 999;
    uint32_t nvenc_destroy_rc = 999;
    uint32_t nvenc_guid_count = 0;
    uint32_t nvenc_guids_returned = 0;
    NV_GUID nvenc_guids[16];
    memset(nvenc_guids, 0, sizeof(nvenc_guids));

    const uint32_t cap_ids[6] = {
        NV_ENC_CAPS_NUM_MAX_BFRAMES,
        NV_ENC_CAPS_WIDTH_MAX,
        NV_ENC_CAPS_HEIGHT_MAX,
        NV_ENC_CAPS_SUPPORT_10BIT_ENCODE,
        NV_ENC_CAPS_WIDTH_MIN,
        NV_ENC_CAPS_HEIGHT_MIN,
    };
    int h264_caps[6] = {-1, -1, -1, -1, -1, -1};
    int hevc_caps[6] = {-1, -1, -1, -1, -1, -1};
    uint32_t h264_caps_rc[6] = {999, 999, 999, 999, 999, 999};
    uint32_t hevc_caps_rc[6] = {999, 999, 999, 999, 999, 999};

    if (libnvenc) {
        fn_NvEncodeAPIGetMaxSupportedVersion p_getMaxVer =
            (fn_NvEncodeAPIGetMaxSupportedVersion)dlsym(libnvenc, "NvEncodeAPIGetMaxSupportedVersion");
        fn_NvEncodeAPICreateInstance p_createInst =
            (fn_NvEncodeAPICreateInstance)dlsym(libnvenc, "NvEncodeAPICreateInstance");

        if (p_getMaxVer) {
            nvenc_max_ver_rc = p_getMaxVer(&nvenc_max_ver);
        }
        if (nvenc_max_ver_rc == 0 && p_createInst) {
            uint32_t api_ver = nvenc_api_version(nvenc_max_ver);
            NV_ENCODE_API_FUNCTION_LIST_LOCAL fl;
            memset(&fl, 0, sizeof(fl));
            fl.version = nvenc_struct_version(api_ver, 2);
            nvenc_create_inst_rc = p_createInst(&fl);
            if (nvenc_create_inst_rc == 0) {
                PNVENCOPENENCODESESSIONEX p_open =
                    (PNVENCOPENENCODESESSIONEX)fl.fn[NVENC_FN_OPEN_ENCODE_SESSION_EX];
                PNVENCGETENCODEGUIDCOUNT p_getCount =
                    (PNVENCGETENCODEGUIDCOUNT)fl.fn[NVENC_FN_GET_ENCODE_GUID_COUNT];
                PNVENCGETENCODEGUIDS p_getGuids =
                    (PNVENCGETENCODEGUIDS)fl.fn[NVENC_FN_GET_ENCODE_GUIDS];
                PNVENCGETENCODECAPS p_getCaps =
                    (PNVENCGETENCODECAPS)fl.fn[NVENC_FN_GET_ENCODE_CAPS];
                PNVENCDESTROYENCODER p_destroy =
                    (PNVENCDESTROYENCODER)fl.fn[NVENC_FN_DESTROY_ENCODER];

                NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_LOCAL op;
                memset(&op, 0, sizeof(op));
                op.version = nvenc_struct_version(api_ver, 1);
                op.deviceType = 1; /* CUDA */
                op.device = ctx;
                op.apiVersion = api_ver;

                void *encoder = NULL;
                nvenc_open_rc = (p_open && p_getCount && p_getGuids && p_getCaps && p_destroy)
                    ? p_open(&op, &encoder) : 999;
                if (nvenc_open_rc == 0 && encoder) {
                    nvenc_guid_count_rc = p_getCount(encoder, &nvenc_guid_count);
                    const uint32_t capacity = sizeof(nvenc_guids) / sizeof(nvenc_guids[0]);
                    if (nvenc_guid_count_rc == 0 && nvenc_guid_count > 0 && nvenc_guid_count <= capacity) {
                        nvenc_guids_rc = p_getGuids(encoder, nvenc_guids, nvenc_guid_count, &nvenc_guids_returned);
                        if (nvenc_guids_rc != 0 || nvenc_guids_returned != nvenc_guid_count)
                            nvenc_guids_returned = 0;
                    }
                    /* NvEncGetEncodeCaps requires a GUID from NvEncGetEncodeGUIDs.
                     * Leave absent codecs unqueried and require at least one target. */
                    int h264 = has_encoder_guid(nvenc_guids, nvenc_guids_returned, &GUID_H264);
                    int hevc = has_encoder_guid(nvenc_guids, nvenc_guids_returned, &GUID_HEVC);
                    if (!h264 && !hevc) passed = 0;
                    for (int i = 0; i < 6; i++) {
                        NV_ENC_CAPS_PARAM_LOCAL cp;
                        memset(&cp, 0, sizeof(cp));
                        cp.version = nvenc_struct_version(api_ver, 1);
                        cp.capsToQuery = cap_ids[i];
                        if (h264) h264_caps_rc[i] = p_getCaps(encoder, GUID_H264, &cp, &h264_caps[i]);
                        if (hevc) hevc_caps_rc[i] = p_getCaps(encoder, GUID_HEVC, &cp, &hevc_caps[i]);
                        if ((h264 && h264_caps_rc[i] != 0) || (hevc && hevc_caps_rc[i] != 0)) passed = 0;
                    }
                    nvenc_destroy_rc = p_destroy(encoder);
                }
            }
        }
        if (nvenc_max_ver_rc != 0 || nvenc_create_inst_rc != 0 || nvenc_open_rc != 0 ||
            nvenc_guid_count_rc != 0 || nvenc_guids_rc != 0 || nvenc_destroy_rc != 0) {
            passed = 0;
        }
        dlclose(libnvenc);
    } else {
        passed = 0;
    }

    /* 4. Direct RM NVLink & Bus Telemetry ioctls */
    uint32_t rm_caps_status = 0xffffffffu;
    uint32_t rm_status_status = 0xffffffffu;
    uint32_t rm_bus_status = 0xffffffffu;
    uint32_t rm_free_status = 0;
    uint32_t nvlink_caps_words[12] = {0};
    uint32_t nvlink_status_enabled_mask = 0;
    uint32_t nvlink_status_mask_len = 0;
    uint64_t nvlink_status_mask_bits = 0;
    uint32_t bus_vals[10] = {0};
    const uint32_t bus_indices[10] = {0x0, 0x2, 0x3, 0x6, 0x7, 0xb, 0xf, 0x10, 0x2c, 0x2d};

    int ctl_fd = open("/dev/nvidiactl", O_RDWR);
    if (ctl_fd >= 0) {
        uint32_t hClient = 0;
        uint32_t st = rm_alloc(ctl_fd, 0, 0, 0, 0x0, NULL, 0, &hClient);
        if (st == 0 && hClient != 0) {
            /* Query probed GPU IDs: 0x00000214 (384 bytes) */
            uint32_t gpu_ids[96];
            memset(gpu_ids, 0xff, sizeof(gpu_ids));
            st = rm_control(ctl_fd, hClient, hClient, 0x00000214u, gpu_ids, sizeof(gpu_ids));
            uint32_t gpu_id = (st == 0) ? gpu_ids[0] : 0xffffffffu;
            if (gpu_id != 0xffffffffu) {
                /* Attach GPU: 0x00000215 (132 bytes) */
                uint32_t attach_ids[33];
                memset(attach_ids, 0xff, sizeof(attach_ids));
                attach_ids[0] = gpu_id;
                attach_ids[32] = 0;
                st = rm_control(ctl_fd, hClient, hClient, 0x00000215u, attach_ids, sizeof(attach_ids));
                /* Allocate NV01_DEVICE_0 (0x80, 56 bytes) */
                uint8_t dev_params[56];
                memset(dev_params, 0, sizeof(dev_params));
                uint32_t hDev = 0x10001u;
                if (st == 0) {
                    st = rm_alloc(ctl_fd, hClient, hClient, hDev, 0x0080u, dev_params, sizeof(dev_params), NULL);
                }
                if (st == 0) {
                    /* Allocate NV20_SUBDEVICE_0 (0x2080) */
                    uint32_t sub_params[1] = {0};
                    uint32_t hSub = 0x20001u;
                    st = rm_alloc(ctl_fd, hClient, hDev, hSub, 0x2080u, sub_params, sizeof(sub_params), NULL);
                    if (st == 0) {
                        /* NV2080_CTRL_CMD_NVLINK_GET_NVLINK_CAPS (0x20803001, 48 bytes) */
                        uint8_t caps_buf[48];
                        memset(caps_buf, 0, sizeof(caps_buf));
                        rm_caps_status = rm_control(ctl_fd, hClient, hSub, 0x20803001u, caps_buf, sizeof(caps_buf));
                        memcpy(nvlink_caps_words, caps_buf, sizeof(nvlink_caps_words));

                        /* NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS (0x20803002, 13344 bytes) */
                        uint8_t *status_buf = (uint8_t *)calloc(1, 13344);
                        if (status_buf) {
                            rm_status_status = rm_control(ctl_fd, hClient, hSub, 0x20803002u, status_buf, 13344);
                            memcpy(&nvlink_status_enabled_mask, status_buf + 0, 4);
                            memcpy(&nvlink_status_mask_len, status_buf + 8, 4);
                            memcpy(&nvlink_status_mask_bits, status_buf + 16, 8);
                            free(status_buf);
                        }

                        /* NV2080_CTRL_CMD_BUS_GET_INFO_V2 (0x20801823, 420 bytes) */
                        uint8_t bus_buf[420];
                        memset(bus_buf, 0, sizeof(bus_buf));
                        uint32_t cnt = 10;
                        memcpy(bus_buf, &cnt, 4);
                        for (uint32_t i = 0; i < cnt; i++) {
                            memcpy(bus_buf + 4 + 8 * i, &bus_indices[i], 4);
                        }
                        rm_bus_status = rm_control(ctl_fd, hClient, hSub, 0x20801823u, bus_buf, sizeof(bus_buf));
                        for (uint32_t i = 0; i < cnt; i++) {
                            memcpy(&bus_vals[i], bus_buf + 8 + 8 * i, 4);
                        }

                        record_rm_free(&rm_free_status, ctl_fd, hClient, hDev, hSub);
                    }
                    record_rm_free(&rm_free_status, ctl_fd, hClient, hClient, hDev);
                }
            }
            record_rm_free(&rm_free_status, ctl_fd, hClient, hClient, hClient);
        }
        close(ctl_fd);
    }
    if (rm_caps_status != 0 || rm_status_status != 0 || rm_bus_status != 0 || rm_free_status != 0) {
        passed = 0;
    }

    CUresult ctx_destroy_rc = p_cuCtxDestroy(ctx);
    if (ctx_destroy_rc != 0) {
        passed = 0;
    }
    dlclose(libcuda);

    /* Emit compact single-line JSON for run_vfio_guest.py */
    printf("{\"passed\":%s,\"device\":\"%s\",\"ctx_destroy_rc\":%d,\"rm_free_rc\":%u,\"nvdec\":{\"loaded\":%s,\"lock_rc\":%d,\"create_rc\":%d,\"destroy_rc\":%d,\"lock_destroy_rc\":%d,\"caps\":{",
           passed ? "true" : "false", dev_name, ctx_destroy_rc, rm_free_status,
           cuvid_loaded ? "true" : "false",
           cuvid_lock_rc, cuvid_create_rc, cuvid_destroy_rc, cuvid_lock_destroy_rc);
    for (int i = 0; i < 5; i++) {
        const CUVIDDECODECAPS_LOCAL *c = &dec_queries[i].caps;
        printf("%s\"%s\":{\"rc\":%d,\"supported\":%u,\"num_nvdecs\":%u,\"out_mask\":%u,\"max_w\":%u,\"max_h\":%u,\"max_mb\":%u,\"min_w\":%u,\"min_h\":%u}",
               i ? "," : "", dec_queries[i].name, dec_queries[i].rc,
               c->bIsSupported, c->nNumNVDECs, c->nOutputFormatMask,
               c->nMaxWidth, c->nMaxHeight, c->nMaxMBCount,
               c->nMinWidth, c->nMinHeight);
    }
    printf("}},\"nvenc\":{\"loaded\":%s,\"max_ver_rc\":%u,\"max_ver\":%u,\"create_inst_rc\":%u,\"open_rc\":%u,\"guid_count_rc\":%u,\"guid_count\":%u,\"guids_rc\":%u,\"destroy_rc\":%u,\"guids\":[",
           nvenc_loaded ? "true" : "false",
           nvenc_max_ver_rc, nvenc_max_ver, nvenc_create_inst_rc,
           nvenc_open_rc, nvenc_guid_count_rc, nvenc_guid_count,
           nvenc_guids_rc, nvenc_destroy_rc);
    for (uint32_t i = 0; i < nvenc_guids_returned; i++) {
        char gstr[64];
        format_guid(&nvenc_guids[i], gstr, sizeof(gstr));
        printf("%s\"%s\"", i ? "," : "", gstr);
    }
    printf("],\"h264_caps\":{\"max_bframes\":[%u,%d],\"max_w\":[%u,%d],\"max_h\":[%u,%d],\"ten_bit\":[%u,%d],\"min_w\":[%u,%d],\"min_h\":[%u,%d]}",
           h264_caps_rc[0], h264_caps[0], h264_caps_rc[1], h264_caps[1],
           h264_caps_rc[2], h264_caps[2], h264_caps_rc[3], h264_caps[3],
           h264_caps_rc[4], h264_caps[4], h264_caps_rc[5], h264_caps[5]);
    printf(",\"hevc_caps\":{\"max_bframes\":[%u,%d],\"max_w\":[%u,%d],\"max_h\":[%u,%d],\"ten_bit\":[%u,%d],\"min_w\":[%u,%d],\"min_h\":[%u,%d]}}",
           hevc_caps_rc[0], hevc_caps[0], hevc_caps_rc[1], hevc_caps[1],
           hevc_caps_rc[2], hevc_caps[2], hevc_caps_rc[3], hevc_caps[3],
           hevc_caps_rc[4], hevc_caps[4], hevc_caps_rc[5], hevc_caps[5]);
    printf(",\"nvlink\":{\"caps_rc\":%u,\"caps_words\":[", rm_caps_status);
    for (int i = 0; i < 12; i++) {
        printf("%s%u", i ? "," : "", nvlink_caps_words[i]);
    }
    printf("],\"status_rc\":%u,\"status_enabled_mask\":%u,\"status_mask_len\":%u,\"status_mask_bits\":%llu}",
           rm_status_status, nvlink_status_enabled_mask, nvlink_status_mask_len,
           (unsigned long long)nvlink_status_mask_bits);
    printf(",\"bus\":{\"rc\":%u,\"vals\":[", rm_bus_status);
    for (int i = 0; i < 10; i++) {
        printf("%s%u", i ? "," : "", bus_vals[i]);
    }
    printf("]}}\n");

    return passed ? 0 : 1;
}
