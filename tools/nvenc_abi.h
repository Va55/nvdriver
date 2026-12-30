/* Minimal CUDA driver API and NVENC API v11.1 ABI shared by the encoder tools, with their device selection. */
#ifndef NV_RS_TOOLS_NVENC_ABI_H
#define NV_RS_TOOLS_NVENC_ABI_H

#include <stdint.h>
#include <string.h>
#include <strings.h>

/* ---------------- Minimal CUDA Driver API ---------------- */
typedef int CUresult;
typedef int CUdevice;
typedef void *CUcontext;
typedef unsigned long long CUdeviceptr;

typedef CUresult (*fn_cuInit)(unsigned int);
typedef CUresult (*fn_cuDeviceGet)(CUdevice *, int);
typedef CUresult (*fn_cuDeviceGetByPCIBusId)(CUdevice *, const char *);
typedef CUresult (*fn_cuDeviceGetPCIBusId)(char *, int, CUdevice);
typedef CUresult (*fn_cuDeviceGetName)(char *, int, CUdevice);
typedef CUresult (*fn_cuCtxCreate_v2)(CUcontext *, unsigned int, CUdevice);
typedef CUresult (*fn_cuCtxDestroy_v2)(CUcontext);
typedef CUresult (*fn_cuMemcpyDtoH_v2)(void *, CUdeviceptr, size_t);

/* ---------------- Minimal NVENC API v11.1 ABI ---------------- */
typedef uint32_t NVENCSTATUS;

typedef struct {
    uint32_t Data1;
    uint16_t Data2;
    uint16_t Data3;
    uint8_t  Data4[8];
} NV_GUID;

static const NV_GUID GUID_CODEC_H264 = {
    0x6bc82762u, 0x4e63u, 0x4ca4u, {0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf}
};
/* NV_ENC_CODEC_HEVC_GUID: {790cdc88-4522-4d7b-9425-bda9975f7603} */
static const NV_GUID GUID_CODEC_HEVC = {
    0x790cdc88u, 0x4522u, 0x4d7bu, {0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03}
};
/* NV_ENC_PRESET_P4_GUID: {90a7b826-df06-4862-b9d2-cd6d73a08681} */
static const NV_GUID GUID_PRESET_P4 = {
    0x90a7b826u, 0xdf06u, 0x4862u, {0xb9, 0xd2, 0xcd, 0x6d, 0x73, 0xa0, 0x86, 0x81}
};
/* NV_ENC_PRESET_DEFAULT_GUID (deprecated legacy): {b2dfd148-2b6e-439a-8b99-b310a3b90754} */
static const NV_GUID GUID_PRESET_DEFAULT = {
    0xb2dfd148u, 0x2b6eu, 0x439au, {0x8b, 0x99, 0xb3, 0x10, 0xa3, 0xb9, 0x07, 0x54}
};

/* NVENC API v11.1 version helpers */
#define NVENC_API_MAJOR 11u
#define NVENC_API_MINOR 1u
#define NVENC_API_VER   (NVENC_API_MAJOR | (NVENC_API_MINOR << 24))
#define NVENC_STRUCT_VER(sv) (NVENC_API_VER | ((sv) << 16) | (0x7u << 28))

enum {
    NV_ENC_ERR_INVALID_PARAM = 8,
    NV_ENC_ERR_OUT_OF_MEMORY = 10,
    NV_ENC_ERR_NEED_MORE_INPUT = 17,
    NV_ENC_DEVICE_TYPE_CUDA = 1,
    NV_ENC_BUFFER_FORMAT_NV12 = 0x00000001,
    NV_ENC_PIC_STRUCT_FRAME = 0x01,
    NV_ENC_PIC_FLAG_FORCEIDR = 0x02,
    NV_ENC_PIC_FLAG_EOS = 0x08,
    NV_ENC_TUNING_INFO_HIGH_QUALITY = 1,
    NV_ENC_PARAMS_RC_CONSTQP = 0x0,
};

typedef struct {
    uint32_t version;
    uint32_t deviceType;
    void    *device;
    void    *reserved;
    uint32_t apiVersion;
    uint32_t reserved1[253];
    void    *reserved2[64];
} NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_L;

/* Opaque-padded NV_ENC_CONFIG (v7 in API 11.1): total size matches SDK v11.1 */
typedef struct {
    uint32_t version;
    NV_GUID  profileGUID;
    uint32_t gopLength;
    int32_t  frameIntervalP;
    uint32_t monoChromeEncoding;
    uint32_t frameFieldMode;
    uint32_t mvPrecision;
    /* Preserve the full preset across the query and initialization. The
     * 11.1 codec union includes a tail of 64 pointers for both H.264 and HEVC. */
    uint32_t rcParams[32];
    struct {
        uint32_t words[320];
        void *pointers[64];
    } encodeCodecConfig;
    uint32_t reserved[278];
    void    *reserved2[64];
} NV_ENC_CONFIG_L;

typedef struct {
    uint32_t       version;
    NV_ENC_CONFIG_L presetCfg;
    uint32_t       reserved1[255];
    void          *reserved2[64];
} NV_ENC_PRESET_CONFIG_L;

typedef struct {
    uint32_t        version;
    NV_GUID         encodeGUID;
    NV_GUID         presetGUID;
    uint32_t        encodeWidth;
    uint32_t        encodeHeight;
    uint32_t        darWidth;
    uint32_t        darHeight;
    uint32_t        frameRateNum;
    uint32_t        frameRateDen;
    uint32_t        enableEncodeAsync;
    uint32_t        enablePTD;
    uint32_t        flags; /* reportSliceOffsets/enableSubFrameWrite/etc */
    uint32_t        privDataSize;
    void           *privData;
    NV_ENC_CONFIG_L *encodeConfig;
    uint32_t        maxEncodeWidth;
    uint32_t        maxEncodeHeight;
    uint32_t        maxMEHintCountsPerBlock[8]; /* 2 * 16 B */
    uint32_t        tuningInfo;
    uint32_t        bufferFormat;
    uint32_t        reserved1[287];
    void           *reserved2[64];
} NV_ENC_INITIALIZE_PARAMS_L;

typedef struct {
    uint32_t version;
    uint32_t width;
    uint32_t height;
    uint32_t memoryHeap;
    uint32_t bufferFmt;
    uint32_t reserved;
    void    *inputBuffer;
    void    *pSysMemBuffer;
    uint32_t reserved1[57];
    void    *reserved2[63];
} NV_ENC_CREATE_INPUT_BUFFER_L;

typedef struct {
    uint32_t version;
    uint32_t size;
    uint32_t memoryHeap;
    uint32_t reserved;
    void    *bitstreamBuffer;
    void    *bitstreamBufferPtr;
    uint32_t reserved1[58];
    void    *reserved2[64];
} NV_ENC_CREATE_BITSTREAM_BUFFER_L;

typedef struct {
    uint32_t version;
    uint32_t flags; /* doNotWait:1 */
    void    *inputBuffer;
    void    *bufferDataPtr;
    uint32_t pitch;
    uint32_t reserved1[251];
    void    *reserved2[64];
} NV_ENC_LOCK_INPUT_BUFFER_L;

typedef struct {
    uint32_t version;
    uint32_t flags; /* doNotWait:1, ltrFrame:1 */
    void    *outputBitstream;
    uint32_t *sliceOffsets;
    uint32_t frameIdx;
    uint32_t hwEncodeStatus;
    uint32_t numSlices;
    uint32_t bitstreamSizeInBytes;
    uint64_t outputTimeStamp;
    uint64_t outputDuration;
    void    *bitstreamBufferPtr;
    uint32_t pictureType;
    uint32_t pictureStruct;
    uint32_t frameAvgQP;
    uint32_t frameSatd;
    uint32_t ltrFrameIdx;
    uint32_t ltrFrameBitmap;
    uint32_t reserved[13];
    uint32_t intraMBCount;
    uint32_t interMBCount;
    int32_t  averageMVX;
    int32_t  averageMVY;
    uint32_t reserved1[219];
    void    *reserved2[64];
} NV_ENC_LOCK_BITSTREAM_L;

typedef struct {
    uint32_t version;
    uint32_t inputWidth;
    uint32_t inputHeight;
    uint32_t inputPitch;
    uint32_t encodePicFlags;
    uint32_t frameIdx;
    uint64_t inputTimeStamp;
    uint64_t inputDuration;
    void    *inputBuffer;
    void    *outputBitstream;
    void    *completionEvent;
    uint32_t bufferFmt;
    uint32_t pictureStruct;
    uint32_t pictureType;
    /* codecPicParams (256 u32s) + meHintCounts + etc */
    uint8_t  tail[4096];
} NV_ENC_PIC_PARAMS_L;

typedef struct {
    uint32_t version;
    uint32_t reserved;
    void    *fn[318];
} NV_ENCODE_API_FUNCTION_LIST_L;

enum {
    FN_GET_ENCODE_PRESET_CONFIG_EX = 39,
    FN_GET_ENCODE_PRESET_CONFIG    = 10,
    FN_INITIALIZE_ENCODER          = 11,
    FN_CREATE_INPUT_BUFFER         = 12,
    FN_DESTROY_INPUT_BUFFER        = 13,
    FN_CREATE_BITSTREAM_BUFFER     = 14,
    FN_DESTROY_BITSTREAM_BUFFER    = 15,
    FN_ENCODE_PICTURE              = 16,
    FN_LOCK_BITSTREAM              = 17,
    FN_UNLOCK_BITSTREAM            = 18,
    FN_LOCK_INPUT_BUFFER           = 19,
    FN_UNLOCK_INPUT_BUFFER         = 20,
    FN_DESTROY_ENCODER             = 27,
    FN_OPEN_ENCODE_SESSION_EX      = 29,
};

typedef NVENCSTATUS (*fn_NvEncodeAPICreateInstance)(NV_ENCODE_API_FUNCTION_LIST_L *);
typedef NVENCSTATUS (*PNVENCOPENENCODESESSIONEX)(NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_L *, void **);
typedef NVENCSTATUS (*PNVENCGETENCODEPRESETCONFIG)(void *, NV_GUID, NV_GUID, NV_ENC_PRESET_CONFIG_L *);
typedef NVENCSTATUS (*PNVENCGETENCODEPRESETCONFIGEX)(void *, NV_GUID, NV_GUID, uint32_t, NV_ENC_PRESET_CONFIG_L *);
typedef NVENCSTATUS (*PNVENCINITIALIZEENCODER)(void *, NV_ENC_INITIALIZE_PARAMS_L *);
typedef NVENCSTATUS (*PNVENCCREATEINPUTBUFFER)(void *, NV_ENC_CREATE_INPUT_BUFFER_L *);
typedef NVENCSTATUS (*PNVENCDESTROYINPUTBUFFER)(void *, void *);
typedef NVENCSTATUS (*PNVENCCREATEBITSTREAMBUFFER)(void *, NV_ENC_CREATE_BITSTREAM_BUFFER_L *);
typedef NVENCSTATUS (*PNVENCDESTROYBITSTREAMBUFFER)(void *, void *);
typedef NVENCSTATUS (*PNVENCENCODEPICTURE)(void *, NV_ENC_PIC_PARAMS_L *);
typedef NVENCSTATUS (*PNVENCLOCKBITSTREAM)(void *, NV_ENC_LOCK_BITSTREAM_L *);
typedef NVENCSTATUS (*PNVENCUNLOCKBITSTREAM)(void *, void *);
typedef NVENCSTATUS (*PNVENCLOCKINPUTBUFFER)(void *, NV_ENC_LOCK_INPUT_BUFFER_L *);
typedef NVENCSTATUS (*PNVENCUNLOCKINPUTBUFFER)(void *, void *);
typedef NVENCSTATUS (*PNVENCDESTROYENCODER)(void *);

static inline NVENCSTATUS store_created_buffer(NVENCSTATUS status, void *buffer, void **slot) {
    if (status) return status;
    if (!buffer) return NV_ENC_ERR_INVALID_PARAM;
    *slot = buffer;
    return 0;
}

/* Canonical PCI BDF, with a 16-bit domain and no shortened aliases. */
static inline int valid_bdf(const char *s) {
    if (!s || strlen(s) != 12 || s[4] != ':' || s[7] != ':' || s[10] != '.')
        return 0;
    for (size_t i = 0; i < 12; ++i) {
        if (i == 4 || i == 7 || i == 10) continue;
        if (!strchr("0123456789abcdefABCDEF", s[i])) return 0;
    }
    return s[8] <= '1' && s[8] >= '0' && s[11] >= '0' && s[11] <= '7';
}

/* The explicit-target path must never silently select CUDA ordinal zero. */
static inline CUresult select_device(const char *requested, fn_cuDeviceGet ordinal,
                                     fn_cuDeviceGetByPCIBusId by_bdf,
                                     fn_cuDeviceGetPCIBusId get_bdf,
                                     CUdevice *dev, char observed[32]) {
    memset(observed, 0, 32);
    if (requested && (!valid_bdf(requested) || !by_bdf || !get_bdf)) return -1;
    if (!requested && !ordinal) return -1;
    CUresult rc = requested ? by_bdf(dev, requested) : ordinal(dev, 0);
    if (rc != 0) return rc;
    if (!get_bdf) return requested ? -1 : 0;
    rc = get_bdf(observed, 32, *dev);
    if (rc != 0 || !memchr(observed, 0, 32) || !valid_bdf(observed)) {
        observed[0] = 0;
        return requested ? (rc ? rc : -1) : 0;
    }
    if (requested && strcasecmp(requested, observed) != 0) return -1;
    return 0;
}

#endif
