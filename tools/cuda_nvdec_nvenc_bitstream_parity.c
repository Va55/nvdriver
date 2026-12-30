/* Side-by-side GV100 NVENC & NVDEC Real Hardware Bitstream Encode/Decode Parity Test.
 *
 * Exercises REAL hardware frame execution on GV100 (Tesla V100):
 *   1. Unmodified libcuda.so.1:
 *      - cuInit -> cuDeviceGet -> cuCtxCreate_v2
 *   2. Unmodified libnvidia-encode.so.1 (NVENC hardware H.264 encode):
 *      - NvEncodeAPICreateInstance (API v11.1)
 *      - nvEncOpenEncodeSessionEx (CUDA context)
 *      - nvEncGetEncodePresetConfig (H.264 + NV_ENC_PRESET_DEFAULT_GUID)
 *      - nvEncInitializeEncoder (256x256, NV12, 4 deterministic frames, I+P, IDR/SPS/PPS)
 *      - nvEncCreateInputBuffer / nvEncLockInputBuffer / nvEncUnlockInputBuffer
 *      - nvEncCreateBitstreamBuffer / nvEncEncodePicture / flush EOS
 *      - nvEncLockBitstream / nvEncUnlockBitstream + concatenate and hash Annex-B output
 *   3. Unmodified libnvcuvid.so.1 (NVDEC hardware H.264 decode):
 *      - cuvidCtxLockCreate
 *      - cuvidCreateVideoParser (H.264) -> cuvidParseVideoData (real NVENC H.264 bitstream)
 *      - pfnSequenceCallback -> cuvidCreateDecoder (NV12, 256x256)
 *      - pfnDecodePicture -> cuvidDecodePicture
 *      - pfnDisplayPicture -> cuvidMapVideoFrame64 -> cuMemcpyDtoH_v2 -> FNV-1a 64-bit hash of NV12 Y+UV
 *      - cuvidUnmapVideoFrame64 -> cuvidDestroyVideoParser -> cuvidDestroyDecoder -> cuvidCtxLockDestroy
 *
 * Build:
 *   cc -O2 -Wall -Wextra tools/cuda_nvdec_nvenc_bitstream_parity.c -ldl -o target/hardware-hello/cuda-nvdec-nvenc-bitstream-parity
 * Run:
 *   target/hardware-hello/cuda-nvdec-nvenc-bitstream-parity --pci-bdf 0000:01:00.0
 *   Omit --pci-bdf only for legacy ordinal-zero testing; matched comparisons
 *   should always specify and verify the actual PCI device.
 */
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "nvenc_abi.h"

#define FRAME_W 256u
#define FRAME_H 256u
#define NUM_FRAMES 4u

/* ---------------- FNV-1a 64-bit hash ---------------- */
static uint64_t fnv1a_init(void) { return 0xcbf29ce484222325ULL; }
static uint64_t fnv1a_update(uint64_t h, const void *data, size_t len) {
    const uint8_t *p = (const uint8_t *)data;
    for (size_t i = 0; i < len; i++) {
        h ^= (uint64_t)p[i];
        h *= 0x100000001b3ULL;
    }
    return h;
}

static fn_cuMemcpyDtoH_v2 g_cuMemcpyDtoH = NULL;

/* Finish pending cleanup even when an earlier operation failed. */
static NVENCSTATUS first_nvenc_error(NVENCSTATUS previous, NVENCSTATUS current) {
    return previous ? previous : current;
}

/* Copy while the bitstream is locked. The caller commits the byte count and
 * hash only after a successful unlock, including when the allocation grew.
 * Note: real libnvidia-encode.so populates locked->hwEncodeStatus with a
 * hardware completion state (typically 2 on completed frames), not an
 * NVENCSTATUS error code; API errors are reported by nvEncLockBitstream (#1628). */
static NVENCSTATUS copy_locked_picture(const NV_ENC_LOCK_BITSTREAM_L *locked, uint8_t **data,
                                      size_t used, size_t *capacity) {
    size_t chunk = locked->bitstreamSizeInBytes;
    if (!chunk || !locked->bitstreamBufferPtr) return NV_ENC_ERR_INVALID_PARAM;
    if (chunk > SIZE_MAX - used) return NV_ENC_ERR_OUT_OF_MEMORY;
    size_t needed = used + chunk;
    if (needed > *capacity) {
        size_t new_cap = needed <= SIZE_MAX / 2u ? needed * 2u : needed;
        uint8_t *grown = realloc(*data, new_cap);
        if (!grown) return NV_ENC_ERR_OUT_OF_MEMORY;
        *data = grown;
        *capacity = new_cap;
    }
    memcpy(*data + used, locked->bitstreamBufferPtr, chunk);
    return 0;
}

/* ---------------- Minimal CUVID (libnvcuvid.so.1) ABI ---------------- */
typedef void *CUvideodecoder;
typedef void *CUvideoparser;
typedef void *CUvideoctxlock;

enum {
    CUDA_VIDEO_CODEC_H264 = 4,
    CUDA_VIDEO_CODEC_HEVC = 8,
    CUDA_VIDEO_CHROMA_420 = 1,
    CUDA_VIDEO_SURFACE_NV12 = 0,
    CUVID_PKT_ENDOFSTREAM = 0x01,
};

typedef struct {
    int codec;
    struct { unsigned int numerator; unsigned int denominator; } frame_rate;
    unsigned char progressive_sequence;
    unsigned char bit_depth_luma_minus8;
    unsigned char bit_depth_chroma_minus8;
    unsigned char min_num_decode_surfaces;
    unsigned int coded_width;
    unsigned int coded_height;
    struct { int left; int top; int right; int bottom; } display_area;
    int chroma_format;
    unsigned int bitrate;
    struct { int x; int y; } display_aspect_ratio;
    struct {
        unsigned char video_format : 3;
        unsigned char video_full_range_flag : 1;
        unsigned char reserved_zero_bits : 4;
        unsigned char color_primaries;
        unsigned char transfer_characteristics;
        unsigned char matrix_coefficients;
    } video_signal_description;
    unsigned int seqhdr_data_length;
} CUVIDEOFORMAT_L;

typedef struct {
    int picture_index;
    int progressive_frame;
    int top_field_first;
    int repeat_first_field;
    long long timestamp;
} CUVIDPARSERDISPINFO_L;

typedef struct {
    unsigned long flags;
    unsigned long payload_size;
    const unsigned char *payload;
    long long timestamp;
} CUVIDSOURCEDATAPACKET_L;

typedef struct {
    int progressive_frame;
    int second_field;
    int top_field_first;
    int unpaired_field;
    unsigned int reserved_flags;
    unsigned int reserved_zero;
    unsigned long long raw_input_dptr;
    unsigned int raw_input_pitch;
    unsigned int raw_input_format;
    unsigned long long raw_output_dptr;
    unsigned int raw_output_pitch;
    unsigned int Reserved1;
    void *output_stream;
    unsigned int Reserved[46];
    unsigned long long *histogram_dptr;
    void *Reserved2[1];
} CUVIDPROCPARAMS_L;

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
    struct { short left; short top; short right; short bottom; } display_area;
    int OutputFormat;
    int DeinterlaceMode;
    unsigned long ulTargetWidth;
    unsigned long ulTargetHeight;
    unsigned long ulNumOutputSurfaces;
    CUvideoctxlock vidLock;
    struct { short left; short top; short right; short bottom; } target_rect;
    unsigned long enableHistogram;
    unsigned long Reserved2[4];
} CUVIDDECODECREATEINFO_L;

typedef int (*PFNVIDSEQUENCECALLBACK)(void *, CUVIDEOFORMAT_L *);
typedef int (*PFNVIDDECODECALLBACK)(void *, void *);
typedef int (*PFNVIDDISPLAYCALLBACK)(void *, CUVIDPARSERDISPINFO_L *);

typedef struct {
    int CodecType;
    unsigned int ulMaxNumDecodeSurfaces;
    unsigned int ulClockRate;
    unsigned int ulErrorThreshold;
    unsigned int ulMaxDisplayDelay;
    unsigned int bAnnexb : 1;
    unsigned int uReserved : 31;
    unsigned int uReserved1[4];
    void *pUserData;
    PFNVIDSEQUENCECALLBACK pfnSequenceCallback;
    PFNVIDDECODECALLBACK   pfnDecodePicture;
    PFNVIDDISPLAYCALLBACK  pfnDisplayPicture;
    void *pfnGetOperatingPoint;
    void *pfnGetSEIMsg;
    void *pvReserved2[5];
    void *pExtVideoInfo;
} CUVIDPARSERPARAMS_L;

typedef CUresult (*fn_cuvidCtxLockCreate)(CUvideoctxlock *, CUcontext);
typedef CUresult (*fn_cuvidCtxLockDestroy)(CUvideoctxlock);
typedef CUresult (*fn_cuvidCreateDecoder)(CUvideodecoder *, CUVIDDECODECREATEINFO_L *);
typedef CUresult (*fn_cuvidDestroyDecoder)(CUvideodecoder);
typedef CUresult (*fn_cuvidDecodePicture)(CUvideodecoder, void *);
typedef CUresult (*fn_cuvidMapVideoFrame64)(CUvideodecoder, int, unsigned long long *, unsigned int *, CUVIDPROCPARAMS_L *);
typedef CUresult (*fn_cuvidUnmapVideoFrame64)(CUvideodecoder, unsigned long long);
typedef CUresult (*fn_cuvidCreateVideoParser)(CUvideoparser *, CUVIDPARSERPARAMS_L *);
typedef CUresult (*fn_cuvidParseVideoData)(CUvideoparser, CUVIDSOURCEDATAPACKET_L *);
typedef CUresult (*fn_cuvidDestroyVideoParser)(CUvideoparser);

typedef struct {
    CUvideoctxlock lock;
    CUvideodecoder dec;
    fn_cuvidCreateDecoder p_createDec;
    fn_cuvidDecodePicture p_decodePic;
    fn_cuvidMapVideoFrame64 p_mapFrame;
    fn_cuvidUnmapVideoFrame64 p_unmapFrame;
    unsigned int width;
    unsigned int height;
    int expected_codec;
    int seq_count;
    int dec_count;
    int disp_count;
    int last_err;
    uint64_t yuv_hash;
    uint64_t yuv_bytes;
    uint8_t  first_y_sample[8];
} DecodeState;

static int cb_sequence(void *user, CUVIDEOFORMAT_L *fmt) {
    DecodeState *st = (DecodeState *)user;
    if (!st || !fmt || !st->p_createDec) return 0;
    st->seq_count++;
    if (fmt->codec != st->expected_codec ||
        fmt->coded_width != FRAME_W || fmt->coded_height != FRAME_H ||
        fmt->chroma_format != CUDA_VIDEO_CHROMA_420 ||
        fmt->bit_depth_luma_minus8 != 0 || fmt->bit_depth_chroma_minus8 != 0) {
        fprintf(stderr, "Unexpected NVDEC sequence: codec=%d size=%ux%u chroma=%d depth=%u/%u\n",
                fmt->codec, fmt->coded_width, fmt->coded_height, fmt->chroma_format,
                8u + fmt->bit_depth_luma_minus8, 8u + fmt->bit_depth_chroma_minus8);
        st->last_err = -5;
        return 0;
    }
    st->width = fmt->coded_width;
    st->height = fmt->coded_height;
    if (!st->dec) {
        CUVIDDECODECREATEINFO_L dci;
        memset(&dci, 0, sizeof(dci));
        dci.ulWidth = fmt->coded_width;
        dci.ulHeight = fmt->coded_height;
        dci.ulNumDecodeSurfaces = fmt->min_num_decode_surfaces > 4 ? fmt->min_num_decode_surfaces : 4;
        dci.CodecType = fmt->codec;
        dci.ChromaFormat = fmt->chroma_format;
        dci.ulCreationFlags = 0; /* PreferCUVID */
        dci.bitDepthMinus8 = fmt->bit_depth_luma_minus8;
        dci.ulMaxWidth = fmt->coded_width;
        dci.ulMaxHeight = fmt->coded_height;
        dci.display_area.right = (short)fmt->coded_width;
        dci.display_area.bottom = (short)fmt->coded_height;
        dci.OutputFormat = CUDA_VIDEO_SURFACE_NV12;
        dci.DeinterlaceMode = 0;
        dci.ulTargetWidth = fmt->coded_width;
        dci.ulTargetHeight = fmt->coded_height;
        dci.ulNumOutputSurfaces = 2;
        dci.vidLock = st->lock;
        dci.target_rect.right = (short)fmt->coded_width;
        dci.target_rect.bottom = (short)fmt->coded_height;
        CUresult r = st->p_createDec(&st->dec, &dci);
        if (r != 0) {
            st->last_err = r;
            return 0;
        }
    }
    return fmt->min_num_decode_surfaces > 4 ? (int)fmt->min_num_decode_surfaces : 4;
}

static int cb_decode(void *user, void *pic_params) {
    DecodeState *st = (DecodeState *)user;
    if (!st || !st->dec || !st->p_decodePic) return 0;
    CUresult r = st->p_decodePic(st->dec, pic_params);
    if (r != 0) {
        st->last_err = r;
        return 0;
    }
    st->dec_count++;
    return 1;
}

static uint8_t synthetic_nv12_sample(uint32_t x, uint32_t y, uint32_t width, uint32_t height, uint32_t frame) {
    if (y >= height) {
        if (x & 1u) return (uint8_t)(160u - ((y - height + frame * 8u) & 0x3fu));
        return (uint8_t)(80u + ((x + frame * 12u) & 0x5fu));
    }
    uint32_t block = (((x + frame * 16u) >> 4) ^ ((y + frame * 8u) >> 4)) & 1u;
    uint32_t value = 32u + (x * 120u) / width + (block ? 64u : 0u);
    return (uint8_t)(value > 235u ? 235u : value);
}

static unsigned int sample_error(uint8_t sample, uint8_t expected) {
    int diff = sample - expected;
    return (unsigned int)(diff * diff);
}

/* Match Y, U and V independently, skipping row padding. A faint pattern
 * can still identify the right frame in a nearly black or badly tinted
 * image. Require it to fit better than the best constant for that plane. */
static int matches_synthetic_frame(const uint8_t *image, unsigned int pitch, int slot) {
    uint64_t errors[3][NUM_FRAMES] = {0};
    uint64_t sums[3] = {0}, squares[3] = {0};
    for (unsigned int y = 0; y < FRAME_H * 3 / 2; ++y) {
        for (unsigned int x = 0; x < FRAME_W; ++x) {
            unsigned int component = y < FRAME_H ? 0 : 1 + (x & 1u);
            uint8_t sample = image[(size_t)y * pitch + x];
            sums[component] += sample;
            squares[component] += sample * sample;
            for (unsigned int frame = 0; frame < NUM_FRAMES; ++frame) {
                uint8_t ref = synthetic_nv12_sample(x, y, FRAME_W, FRAME_H, frame);
                errors[component][frame] += sample_error(sample, ref);
            }
        }
    }
    for (unsigned int component = 0; component < 3; ++component) {
        /* The best constant is the decoded mean. Scale all squared errors
         * by the sample count to compare exactly, including ties. Each term
         * is bounded by (256 * 256 * 255)^2, and NV12 subsamples U and V 2x2. */
        uint64_t count = component ? FRAME_W * FRAME_H / 4 : FRAME_W * FRAME_H;
        uint64_t best_error = count * squares[component] - sums[component] * sums[component];
        int best_frame = -1;
        for (unsigned int frame = 0; frame < NUM_FRAMES; ++frame) {
            uint64_t error = count * errors[component][frame];
            if (error < best_error) {
                best_error = error;
                best_frame = (int)frame;
            } else if (error == best_error) {
                best_frame = -1;
            }
        }
        if (best_frame != slot) {
            fprintf(stderr, "NVDEC display slot %d does not match input %c (nearest=%d)\n",
                    slot, "YUV"[component], best_frame);
            return 0;
        }
    }
    return 1;
}

static int cb_display(void *user, CUVIDPARSERDISPINFO_L *disp) {
    DecodeState *st = (DecodeState *)user;
    if (!st || !st->dec || !disp) return 1;
    if (!st->p_mapFrame || !st->p_unmapFrame || !g_cuMemcpyDtoH) {
        st->last_err = -3;
        return 0;
    }
    CUVIDPROCPARAMS_L vpp;
    memset(&vpp, 0, sizeof(vpp));
    vpp.progressive_frame = disp->progressive_frame;
    vpp.top_field_first = disp->top_field_first;
    unsigned long long dptr = 0;
    unsigned int pitch = 0;
    CUresult r = st->p_mapFrame(st->dec, disp->picture_index, &dptr, &pitch, &vpp);
    if (r != 0) {
        st->last_err = r;
        return 0;
    }
    size_t plane_h = (size_t)st->height + (size_t)(st->height / 2u);
    if (st->width == 0 || st->height == 0 || pitch < st->width ||
        plane_h == 0 || (size_t)pitch > SIZE_MAX / plane_h) {
        st->p_unmapFrame(st->dec, dptr);
        st->last_err = -4;
        return 0;
    }
    size_t buf_sz = (size_t)pitch * plane_h;
    uint8_t *host = (uint8_t *)malloc(buf_sz);
    if (!host) {
        st->p_unmapFrame(st->dec, dptr);
        st->last_err = -2;
        return 0;
    }
    r = g_cuMemcpyDtoH(host, dptr, buf_sz);
    CUresult unmap_rc = st->p_unmapFrame(st->dec, dptr);
    if (r != 0 || unmap_rc != 0) {
        free(host);
        st->last_err = r ? r : unmap_rc;
        return 0;
    }
    if (st->width != FRAME_W || st->height != FRAME_H || !matches_synthetic_frame(host, pitch, st->disp_count)) {
        free(host);
        st->last_err = -6;
        return 0;
    }
    /* Hash only the active W x (H * 3 / 2) NV12 pixels (row-by-row, pitch-independent) */
    for (unsigned int y = 0; y < st->height; y++) {
        st->yuv_hash = fnv1a_update(st->yuv_hash, host + (size_t)y * pitch, st->width);
        st->yuv_bytes += st->width;
    }
    for (unsigned int y = 0; y < st->height / 2; y++) {
        st->yuv_hash = fnv1a_update(st->yuv_hash, host + (size_t)(st->height + y) * pitch, st->width);
        st->yuv_bytes += st->width;
    }
    if (st->disp_count == 0 && st->width >= 8) {
        memcpy(st->first_y_sample, host, 8);
    }
    free(host);
    st->disp_count++;
    return 1;
}

static void fill_synthetic_nv12(uint8_t *dst, uint32_t pitch, uint32_t w, uint32_t h, uint32_t frame_idx) {
    /* Deterministic gradient + moving checkerboard pattern */
    for (uint32_t y = 0; y < h + h / 2; y++) {
        uint8_t *row = dst + (size_t)y * pitch;
        for (uint32_t x = 0; x < w; x++) {
            row[x] = synthetic_nv12_sample(x, y, w, h, frame_idx);
        }
    }
}

int main(int argc, char **argv) {
    int use_hevc = 0;
    const char *requested_bdf = NULL;
    for (int i = 1; i < argc; ++i) {
        if (strcmp(argv[i], "--hevc") == 0 && !use_hevc) {
            use_hevc = 1;
        } else if (strcmp(argv[i], "--pci-bdf") == 0 && !requested_bdf &&
                   i + 1 < argc && valid_bdf(argv[i + 1])) {
            requested_bdf = argv[++i];
        } else {
            fprintf(stderr, "usage: %s [--hevc] [--pci-bdf dddd:bb:dd.f]\n", argv[0]);
            return 2;
        }
    }
    NV_GUID codec_guid = use_hevc ? GUID_CODEC_HEVC : GUID_CODEC_H264;
    int cuvid_codec = use_hevc ? CUDA_VIDEO_CODEC_HEVC : CUDA_VIDEO_CODEC_H264;
    const char *codec_name = use_hevc ? "hevc" : "h264";
    int passed = 1;

    /* 1. CUDA Init */
    void *libcuda = dlopen("libcuda.so.1", RTLD_NOW | RTLD_GLOBAL);
    if (!libcuda) {
        printf("{\"passed\":false,\"error\":\"dlopen_libcuda\"}\n");
        return 1;
    }
    fn_cuInit p_cuInit = (fn_cuInit)dlsym(libcuda, "cuInit");
    fn_cuDeviceGet p_cuDeviceGet = (fn_cuDeviceGet)dlsym(libcuda, "cuDeviceGet");
    fn_cuDeviceGetByPCIBusId p_by_bdf = (fn_cuDeviceGetByPCIBusId)dlsym(libcuda, "cuDeviceGetByPCIBusId");
    fn_cuDeviceGetPCIBusId p_get_bdf = (fn_cuDeviceGetPCIBusId)dlsym(libcuda, "cuDeviceGetPCIBusId");
    fn_cuDeviceGetName p_cuDeviceGetName = (fn_cuDeviceGetName)dlsym(libcuda, "cuDeviceGetName");
    fn_cuCtxCreate_v2 p_cuCtxCreate = (fn_cuCtxCreate_v2)dlsym(libcuda, "cuCtxCreate_v2");
    fn_cuCtxDestroy_v2 p_cuCtxDestroy = (fn_cuCtxDestroy_v2)dlsym(libcuda, "cuCtxDestroy_v2");
    g_cuMemcpyDtoH = (fn_cuMemcpyDtoH_v2)dlsym(libcuda, "cuMemcpyDtoH_v2");
    if (!p_cuInit || (!requested_bdf && !p_cuDeviceGet) || !p_cuDeviceGetName ||
        !p_cuCtxCreate || !p_cuCtxDestroy || !g_cuMemcpyDtoH) {
        printf("{\"passed\":false,\"error\":\"missing_cuda_symbols\"}\n");
        dlclose(libcuda);
        return 1;
    }

    CUdevice dev = 0;
    CUcontext ctx = NULL;
    char dev_name[128] = {0};
    CUresult cr = p_cuInit(0);
    char observed_bdf[32];
    if (cr == 0) cr = select_device(requested_bdf, p_cuDeviceGet, p_by_bdf,
                                    p_get_bdf, &dev, observed_bdf);
    if (cr != 0) {
        printf("{\"passed\":false,\"error\":\"cuda_device_selection\",\"cu_rc\":%d}\n", cr);
        dlclose(libcuda);
        return 1;
    }
    if (p_cuDeviceGetName(dev_name, sizeof(dev_name), dev) != 0) {
        dev_name[0] = '\0';
    } else {
        dev_name[sizeof(dev_name) - 1] = '\0';
    }
    cr = p_cuCtxCreate(&ctx, 0, dev);
    if (cr != 0) {
        printf("{\"passed\":false,\"error\":\"cuda_init\",\"cu_rc\":%d}\n", cr);
        dlclose(libcuda);
        return 1;
    }

    /* 2. NVENC Real Hardware H.264 Encode */
    void *libnvenc = dlopen("libnvidia-encode.so.1", RTLD_NOW);
    uint32_t enc_open_rc = 999, enc_preset_rc = 999, enc_init_rc = 999;
    uint32_t enc_inbuf_rc = 999, enc_bsbuf_rc = 999;
    uint32_t enc_frames = 0, enc_err_rc = 0;
    uint64_t bs_hash = fnv1a_init();
    size_t bs_cap = 256 * 1024;
    size_t bs_len = 0;
    uint8_t *bs_data = (uint8_t *)malloc(bs_cap);

    if (libnvenc && bs_data) {
        fn_NvEncodeAPICreateInstance p_createInst =
            (fn_NvEncodeAPICreateInstance)dlsym(libnvenc, "NvEncodeAPICreateInstance");
        NV_ENCODE_API_FUNCTION_LIST_L fl;
        memset(&fl, 0, sizeof(fl));
        fl.version = NVENC_STRUCT_VER(2);
        if (p_createInst && p_createInst(&fl) == 0) {
            PNVENCOPENENCODESESSIONEX p_open = (PNVENCOPENENCODESESSIONEX)fl.fn[FN_OPEN_ENCODE_SESSION_EX];
            PNVENCGETENCODEPRESETCONFIGEX p_presetEx = (PNVENCGETENCODEPRESETCONFIGEX)fl.fn[FN_GET_ENCODE_PRESET_CONFIG_EX];
            PNVENCGETENCODEPRESETCONFIG p_preset = (PNVENCGETENCODEPRESETCONFIG)fl.fn[FN_GET_ENCODE_PRESET_CONFIG];
            PNVENCINITIALIZEENCODER p_init = (PNVENCINITIALIZEENCODER)fl.fn[FN_INITIALIZE_ENCODER];
            PNVENCCREATEINPUTBUFFER p_createIn = (PNVENCCREATEINPUTBUFFER)fl.fn[FN_CREATE_INPUT_BUFFER];
            PNVENCDESTROYINPUTBUFFER p_destroyIn = (PNVENCDESTROYINPUTBUFFER)fl.fn[FN_DESTROY_INPUT_BUFFER];
            PNVENCCREATEBITSTREAMBUFFER p_createBs = (PNVENCCREATEBITSTREAMBUFFER)fl.fn[FN_CREATE_BITSTREAM_BUFFER];
            PNVENCDESTROYBITSTREAMBUFFER p_destroyBs = (PNVENCDESTROYBITSTREAMBUFFER)fl.fn[FN_DESTROY_BITSTREAM_BUFFER];
            PNVENCENCODEPICTURE p_encode = (PNVENCENCODEPICTURE)fl.fn[FN_ENCODE_PICTURE];
            PNVENCLOCKBITSTREAM p_lockBs = (PNVENCLOCKBITSTREAM)fl.fn[FN_LOCK_BITSTREAM];
            PNVENCUNLOCKBITSTREAM p_unlockBs = (PNVENCUNLOCKBITSTREAM)fl.fn[FN_UNLOCK_BITSTREAM];
            PNVENCLOCKINPUTBUFFER p_lockIn = (PNVENCLOCKINPUTBUFFER)fl.fn[FN_LOCK_INPUT_BUFFER];
            PNVENCUNLOCKINPUTBUFFER p_unlockIn = (PNVENCUNLOCKINPUTBUFFER)fl.fn[FN_UNLOCK_INPUT_BUFFER];
            PNVENCDESTROYENCODER p_destroy = (PNVENCDESTROYENCODER)fl.fn[FN_DESTROY_ENCODER];

            NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_L op;
            memset(&op, 0, sizeof(op));
            op.version = NVENC_STRUCT_VER(1);
            op.deviceType = NV_ENC_DEVICE_TYPE_CUDA;
            op.device = ctx;
            op.apiVersion = NVENC_API_VER;

            void *enc = NULL;
            if (p_open && p_init && p_createIn && p_destroyIn && p_createBs && p_destroyBs &&
                p_encode && p_lockBs && p_unlockBs && p_lockIn && p_unlockIn && p_destroy) {
                enc_open_rc = p_open(&op, &enc);
            }
            if (enc_open_rc == 0 && enc) {
                NV_ENC_PRESET_CONFIG_L pc;
                memset(&pc, 0, sizeof(pc));
                pc.version = NVENC_STRUCT_VER(4) | (1u << 31); /* NV_ENC_PRESET_CONFIG_VER */
                pc.presetCfg.version = NVENC_STRUCT_VER(7) | (1u << 31);
                NV_GUID chosen_preset = GUID_PRESET_P4;
                if (p_presetEx) {
                    enc_preset_rc = p_presetEx(enc, codec_guid, GUID_PRESET_P4, NV_ENC_TUNING_INFO_HIGH_QUALITY, &pc);
                }
                if (enc_preset_rc != 0 && p_preset) {
                    chosen_preset = GUID_PRESET_DEFAULT;
                    enc_preset_rc = p_preset(enc, codec_guid, GUID_PRESET_DEFAULT, &pc);
                }
                if (enc_preset_rc == 0) {
                    NV_ENC_CONFIG_L cfg = pc.presetCfg;
                    cfg.gopLength = NUM_FRAMES;
                    cfg.frameIntervalP = 1; /* IPPP, no B-frame reordering */

                    NV_ENC_INITIALIZE_PARAMS_L ip;
                    memset(&ip, 0, sizeof(ip));
                    ip.version = NVENC_STRUCT_VER(5) | (1u << 31);
                    ip.encodeGUID = codec_guid;
                    ip.presetGUID = chosen_preset;
                    ip.encodeWidth = FRAME_W;
                    ip.encodeHeight = FRAME_H;
                    ip.darWidth = FRAME_W;
                    ip.darHeight = FRAME_H;
                    ip.frameRateNum = 30;
                    ip.frameRateDen = 1;
                    ip.enableEncodeAsync = 0;
                    ip.enablePTD = 1;
                    ip.encodeConfig = &cfg;
                    ip.maxEncodeWidth = FRAME_W;
                    ip.maxEncodeHeight = FRAME_H;
                    ip.tuningInfo = NV_ENC_TUNING_INFO_HIGH_QUALITY;

                    enc_init_rc = p_init(enc, &ip);
                }
                if (enc_init_rc == 0) {
                    /* NVENC 11.1 requires at least four buffer pairs with no B
                     * frames. Keep one per picture for this four-frame probe. */
                    void *inputs[NUM_FRAMES] = {0}, *outputs[NUM_FRAMES] = {0};
                    for (uint32_t i = 0; i < NUM_FRAMES; ++i) {
                        NV_ENC_CREATE_INPUT_BUFFER_L cib = {
                            .version = NVENC_STRUCT_VER(1), .width = FRAME_W, .height = FRAME_H,
                            .bufferFmt = NV_ENC_BUFFER_FORMAT_NV12,
                        };
                        NVENCSTATUS st = p_createIn(enc, &cib);
                        enc_inbuf_rc = store_created_buffer(st, cib.inputBuffer, &inputs[i]);
                        if (enc_inbuf_rc) break;

                        NV_ENC_CREATE_BITSTREAM_BUFFER_L cbb = {.version = NVENC_STRUCT_VER(1)};
                        st = p_createBs(enc, &cbb);
                        enc_bsbuf_rc = store_created_buffer(st, cbb.bitstreamBuffer, &outputs[i]);
                        if (enc_bsbuf_rc) break;
                    }

                    int ready = enc_inbuf_rc == 0 && enc_bsbuf_rc == 0;
                    if (ready) {
                        for (uint32_t i = 0; i < NUM_FRAMES; i++) {
                            NV_ENC_LOCK_INPUT_BUFFER_L lib;
                            memset(&lib, 0, sizeof(lib));
                            lib.version = NVENC_STRUCT_VER(1);
                            lib.inputBuffer = inputs[i];
                            NVENCSTATUS st = p_lockIn(enc, &lib);
                            if (st != 0) { enc_err_rc = st; break; }
                            if (!lib.bufferDataPtr || lib.pitch < FRAME_W) {
                                (void)p_unlockIn(enc, inputs[i]);
                                enc_err_rc = NV_ENC_ERR_INVALID_PARAM;
                                break;
                            }
                            fill_synthetic_nv12((uint8_t *)lib.bufferDataPtr, lib.pitch, FRAME_W, FRAME_H, i);
                            st = p_unlockIn(enc, inputs[i]);
                            if (st != 0) { enc_err_rc = st; break; }

                            NV_ENC_PIC_PARAMS_L pp;
                            memset(&pp, 0, sizeof(pp));
                            pp.version = NVENC_STRUCT_VER(4) | (1u << 31);
                            pp.inputWidth = FRAME_W;
                            pp.inputHeight = FRAME_H;
                            pp.inputPitch = lib.pitch;
                            pp.encodePicFlags = (i == 0) ? NV_ENC_PIC_FLAG_FORCEIDR : 0;
                            pp.frameIdx = i;
                            pp.inputTimeStamp = i;
                            pp.inputBuffer = inputs[i];
                            pp.outputBitstream = outputs[i];
                            pp.bufferFmt = NV_ENC_BUFFER_FORMAT_NV12;
                            pp.pictureStruct = NV_ENC_PIC_STRUCT_FRAME;
                            st = p_encode(enc, &pp);
                            if (st != 0 && st != NV_ENC_ERR_NEED_MORE_INPUT) { enc_err_rc = st; break; }
                        }
                    }

                    /* Synchronous NVENC can buffer input. Flush before locking
                     * any deferred pictures, then read in submission order. */
                    NV_ENC_PIC_PARAMS_L eos = {
                        .version = NVENC_STRUCT_VER(4) | (1u << 31),
                        .encodePicFlags = NV_ENC_PIC_FLAG_EOS,
                    };
                    enc_err_rc = first_nvenc_error(enc_err_rc, p_encode(enc, &eos));
                    if (ready && !enc_err_rc) {
                        for (uint32_t i = 0; i < NUM_FRAMES; ++i) {
                            NV_ENC_LOCK_BITSTREAM_L lbs = {
                                .version = NVENC_STRUCT_VER(1), .outputBitstream = outputs[i],
                            };
                            enc_err_rc = p_lockBs(enc, &lbs);
                            if (enc_err_rc) break;
                            enc_err_rc = copy_locked_picture(&lbs, &bs_data, bs_len, &bs_cap);
                            enc_err_rc = first_nvenc_error(enc_err_rc, p_unlockBs(enc, outputs[i]));
                            if (enc_err_rc) break;
                            bs_hash = fnv1a_update(bs_hash, bs_data + bs_len, lbs.bitstreamSizeInBytes);
                            bs_len += lbs.bitstreamSizeInBytes;
                            enc_frames++;
                        }
                    }
                    for (uint32_t i = 0; i < NUM_FRAMES; ++i) {
                        if (outputs[i]) enc_err_rc = first_nvenc_error(enc_err_rc, p_destroyBs(enc, outputs[i]));
                        if (inputs[i]) enc_err_rc = first_nvenc_error(enc_err_rc, p_destroyIn(enc, inputs[i]));
                    }
                }
                enc_err_rc = first_nvenc_error(enc_err_rc, p_destroy(enc));
            }
        }
    }
    if (enc_open_rc != 0 || enc_preset_rc != 0 || enc_init_rc != 0 ||
        enc_inbuf_rc != 0 || enc_bsbuf_rc != 0 || enc_err_rc != 0 ||
        enc_frames != NUM_FRAMES || bs_len == 0) {
        passed = 0;
    }

    /* 3. NVDEC Real Hardware H.264 Decode of the NVENC bitstream */
    void *libcuvid = dlopen("libnvcuvid.so.1", RTLD_NOW);
    DecodeState dst;
    memset(&dst, 0, sizeof(dst));
    dst.expected_codec = cuvid_codec;
    dst.yuv_hash = fnv1a_init();
    int parser_create_rc = -1, parse_rc = -1, parse_eos_rc = -1;
    int parser_destroy_rc = -1, decoder_destroy_rc = -1, lock_destroy_rc = -1;

    if (libcuvid && bs_data && bs_len > 0) {
        fn_cuvidCtxLockCreate p_lockCreate = (fn_cuvidCtxLockCreate)dlsym(libcuvid, "cuvidCtxLockCreate");
        fn_cuvidCtxLockDestroy p_lockDestroy = (fn_cuvidCtxLockDestroy)dlsym(libcuvid, "cuvidCtxLockDestroy");
        dst.p_createDec = (fn_cuvidCreateDecoder)dlsym(libcuvid, "cuvidCreateDecoder");
        fn_cuvidDestroyDecoder p_destroyDec = (fn_cuvidDestroyDecoder)dlsym(libcuvid, "cuvidDestroyDecoder");
        dst.p_decodePic = (fn_cuvidDecodePicture)dlsym(libcuvid, "cuvidDecodePicture");
        dst.p_mapFrame = (fn_cuvidMapVideoFrame64)dlsym(libcuvid, "cuvidMapVideoFrame64");
        dst.p_unmapFrame = (fn_cuvidUnmapVideoFrame64)dlsym(libcuvid, "cuvidUnmapVideoFrame64");
        fn_cuvidCreateVideoParser p_createParser = (fn_cuvidCreateVideoParser)dlsym(libcuvid, "cuvidCreateVideoParser");
        fn_cuvidParseVideoData p_parseData = (fn_cuvidParseVideoData)dlsym(libcuvid, "cuvidParseVideoData");
        fn_cuvidDestroyVideoParser p_destroyParser = (fn_cuvidDestroyVideoParser)dlsym(libcuvid, "cuvidDestroyVideoParser");

        if (p_lockCreate && p_lockDestroy && dst.p_createDec && p_destroyDec &&
            dst.p_decodePic && dst.p_mapFrame && dst.p_unmapFrame &&
            p_createParser && p_parseData && p_destroyParser &&
            p_lockCreate(&dst.lock, ctx) == 0) {
            CUVIDPARSERPARAMS_L pp;
            memset(&pp, 0, sizeof(pp));
            pp.CodecType = cuvid_codec;
            pp.ulMaxNumDecodeSurfaces = 8;
            pp.ulMaxDisplayDelay = 0;
            pp.bAnnexb = 1;
            pp.pUserData = &dst;
            pp.pfnSequenceCallback = cb_sequence;
            pp.pfnDecodePicture = cb_decode;
            pp.pfnDisplayPicture = cb_display;

            CUvideoparser parser = NULL;
            parser_create_rc = p_createParser(&parser, &pp);
            if (parser_create_rc == 0 && parser) {
                CUVIDSOURCEDATAPACKET_L pkt;
                memset(&pkt, 0, sizeof(pkt));
                pkt.payload = bs_data;
                pkt.payload_size = bs_len;
                parse_rc = p_parseData(parser, &pkt);

                memset(&pkt, 0, sizeof(pkt));
                pkt.flags = CUVID_PKT_ENDOFSTREAM;
                parse_eos_rc = p_parseData(parser, &pkt);

                parser_destroy_rc = p_destroyParser(parser);
            }
            if (dst.dec) decoder_destroy_rc = p_destroyDec(dst.dec);
            lock_destroy_rc = p_lockDestroy(dst.lock);
        }
    }
    free(bs_data);
    CUresult context_destroy_rc = p_cuCtxDestroy(ctx);
    if (parser_create_rc != 0 || parse_rc != 0 || parse_eos_rc != 0 ||
        parser_destroy_rc != 0 || decoder_destroy_rc != 0 || lock_destroy_rc != 0 || context_destroy_rc != 0 ||
        dst.last_err != 0 || dst.dec_count != (int)NUM_FRAMES || dst.disp_count != (int)NUM_FRAMES) {
        passed = 0;
    }

    printf("{\"passed\":%s,\"codec\":\"%s\",\"device\":\"%s\",\"pci_bdf\":\"%s\",\"selection\":\"%s\","
           "\"context_destroy_rc\":%d,"
           "\"nvenc\":{\"open_rc\":%u,\"preset_rc\":%u,\"init_rc\":%u,\"inbuf_rc\":%u,\"bsbuf_rc\":%u,"
           "\"err_rc\":%u,\"frames\":%u,\"bitstream_bytes\":%zu,\"bitstream_hash\":\"%016llx\"},"
           "\"nvdec\":{\"parser_rc\":%d,\"parse_rc\":%d,\"eos_rc\":%d,\"last_err\":%d,"
           "\"parser_destroy_rc\":%d,\"decoder_destroy_rc\":%d,\"lock_destroy_rc\":%d,"
           "\"seq_count\":%d,\"dec_count\":%d,\"disp_count\":%d,\"w\":%u,\"h\":%u,"
           "\"yuv_bytes\":%llu,\"yuv_hash\":\"%016llx\","
           "\"first_y\":[%u,%u,%u,%u,%u,%u,%u,%u]}}\n",
           passed ? "true" : "false", codec_name, dev_name, observed_bdf, requested_bdf ? "explicit_bdf" : "ordinal_zero",
           context_destroy_rc, enc_open_rc, enc_preset_rc, enc_init_rc, enc_inbuf_rc, enc_bsbuf_rc,
           enc_err_rc, enc_frames, bs_len, (unsigned long long)bs_hash,
           parser_create_rc, parse_rc, parse_eos_rc, dst.last_err,
           parser_destroy_rc, decoder_destroy_rc, lock_destroy_rc,
           dst.seq_count, dst.dec_count, dst.disp_count, dst.width, dst.height,
           (unsigned long long)dst.yuv_bytes, (unsigned long long)dst.yuv_hash,
           dst.first_y_sample[0], dst.first_y_sample[1], dst.first_y_sample[2], dst.first_y_sample[3],
           dst.first_y_sample[4], dst.first_y_sample[5], dst.first_y_sample[6], dst.first_y_sample[7]);

    if (libcuvid) dlclose(libcuvid);
    if (libnvenc) dlclose(libnvenc);
    dlclose(libcuda);
    return passed ? 0 : 1;
}
