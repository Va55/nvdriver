/* SPDX-License-Identifier: MIT */
/*
 * Pure NVKMS VALIDATE_MODE / VALIDATE_MODE_INDEX reply helpers shared by
 * nvidia_rs_modeset and offline host tests.
 *
 * Matches stock 580.178.04 (and 615/620 wire layouts):
 *  - NvKmsValidateModeIndexReply / NvKmsValidateModeReply field offsets
 *    (src/nvidia-modeset/interface/nvkms-api.h)
 *  - nvAssignDefaultUsageBounds / FilterFormatsByPixelDepth /
 *    nvInitScalingUsageBounds (src/nvidia-modeset/src/nvkms-evo.c)
 *  - nvHwFormatFromKmsFormat{90,C3,C5,C6} / EvoOverlayFormatFromKmsFormat91
 *    (src/nvidia-modeset/src/nvkms-evo2.c, nvkms-evo3.c, nvkms-evo4.c)
 *  - nvKmsSurfaceMemoryFormatInfo depth table
 *    (src/nvidia-modeset/lib/nvkms-format.c)
 *  - nvDpySetValidSyncsEvo / ValidateFrequencyRanges / DpySetValidSyncsHelper
 *    (src/nvidia-modeset/src/nvkms-dpy.c)
 *  - InfoStringPrepUserCommon / LogModeValidationBegin /
 *    nvEvoLogModeValidationModeTimings / LogModeValidationEnd
 *    (src/nvidia-modeset/src/nvkms.c, nvkms-modepool.c, nvkms-utils.c,
 *     nv_mode_timings.h, nv_mode_timings_utils.h)
 */
#ifndef NV_RS_NVKMS_MODE_REPLY_H
#define NV_RS_NVKMS_MODE_REPLY_H

#if defined(__KERNEL__)
#include <linux/errno.h>
#include <linux/kernel.h>
#include <linux/math64.h>
#include <linux/string.h>
#include <linux/types.h>
typedef u64 nvkms_reply_u64_t;
#else
#include <errno.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
typedef uint64_t nvkms_reply_u64_t;
#endif

#define NVKMS_MODE_VAL_MAX_INFO_STRING_LEN  2048U
#define NVKMS_MODE_VAL_MAX_LAYERS           8U
#define NVKMS_MODE_VAL_MAX_SYNC_RANGES      8U
#define NVKMS_MODE_VAL_VALID_SYNCS_SIZE     148U
#define NVKMS_MODE_VAL_FREQ_RANGES_SIZE     72U
#define NVKMS_MODE_VAL_USAGE_BOUNDS_SIZE    192U
#define NVKMS_MODE_VAL_LAYER_USAGE_STRIDE   24U

#define NVKMS_MODE_VAL_SCALE_FACTOR_1X      1024U
#define NVKMS_MODE_VAL_SCALER_1TAP          0U
#define NVKMS_MODE_VAL_SCALER_2TAPS         1U

#define NVKMS_SYNC_SOURCE_NONE                  0U
#define NVKMS_SYNC_SOURCE_CLIENT_BEFORE_EDID    1U
#define NVKMS_SYNC_SOURCE_EDID                  2U
#define NVKMS_SYNC_SOURCE_CLIENT_AFTER_EDID     3U
#define NVKMS_SYNC_SOURCE_CONSERVATIVE_DEFAULTS 4U

/* Offsets inside NvKmsModeValidationParams (176 B, at req+12 in 580/615/620). */
#define NVKMS_MV_VALID_SYNCS_OFF            12U
#define NVKMS_MV_MAX_PIXEL_DEPTH_OFF        168U

/* Offsets inside NvKmsValidateModeIndexReply (512 B in 580/615/620). */
#define NVKMS_VAL_IDX_REP_VALID_SYNCS       88U
#define NVKMS_VAL_IDX_REP_INFO_LEN          308U
#define NVKMS_VAL_IDX_REP_MODE_USAGE        312U

/* Offsets inside NvKmsValidateModeReply (352 B in 580/615, 360 B in 620). */
#define NVKMS_VAL_MODE_REP_VALID_SYNCS      4U
#define NVKMS_VAL_MODE_REP_INFO_LEN         152U
#define NVKMS_VAL_MODE_REP_MODE_USAGE       160U

/*
 * Hardware surface format masks (bit N = enum NvKmsSurfaceMemoryFormat value N):
 *  - EVO2 main (nvHwFormatFromKmsFormat90) & Volta C37D (nvHwFormatFromKmsFormatC3):
 *      bits 0..11 + bit 35 (RF16_XF16) = 0x800000fff
 *  - EVO2 overlay (EvoOverlayFormatFromKmsFormat91):
 *      bits 1,2,4,5,6,7,10,11,35 = 0x800000cf6
 *  - NVDisplay Turing..Blackwell dGPU (nvHwFormatFromKmsFormatC5 / C6 without
 *    SOC-only 3-plane planar YUV bits 33..34):
 *      bits 0..11 + bits 13..32 + bit 35 = 0x9ffffefff
 */
#define NVKMS_FMTS_EVO2_MAIN        0x0000000800000fffULL
#define NVKMS_FMTS_EVO2_OVERLAY     0x0000000800000cf6ULL
#define NVKMS_FMTS_NVDISP_C3        0x0000000800000fffULL
#define NVKMS_FMTS_NVDISP_C5_PLUS   0x00000009ffffefffULL

#define NVKMS_SURFACE_FORMAT_COUNT  36U

static inline uint64_t nvkms_reply_div_u64(uint64_t n, uint32_t d)
{
#if defined(__KERNEL__)
	return div_u64(n, d);
#else
	return n / (uint64_t)d;
#endif
}

static inline size_t nvkms_reply_scnprintf(char *buf, size_t size, const char *fmt, ...)
{
	va_list args;
	int n;

	if (!buf || size == 0U)
		return 0U;
	va_start(args, fmt);
#if defined(__KERNEL__)
	n = vscnprintf(buf, size, fmt, args);
#else
	n = vsnprintf(buf, size, fmt, args);
	if (n < 0) {
		buf[0] = '\0';
		n = 0;
	} else if ((size_t)n >= size) {
		n = (int)(size - 1U);
	}
#endif
	va_end(args);
	return (size_t)n;
}

/*
 * Stock InfoStringPrepUserCommon (nvkms.c:1900-1927): infoStringSize is at
 * req_len - 16 and pInfoString at req_len - 8 in both VALIDATE_MODE_INDEX and
 * VALIDATE_MODE across 580, 615, and 620.
 *
 * NULL passes pointer-width round-trip (nvkms-ioctl.h:68-71) so calls that
 * write zero bytes (size 1 on cmd 8, end-of-list on cmd 7) still succeed.
 * Also guards against u64 pointer wraparound (stock divergence SD-4863).
 */
static inline int nvkms_parse_info_string_req(const uint8_t *req, uint32_t req_len,
					      uint32_t *out_size, nvkms_reply_u64_t *out_ptr)
{
	uint32_t info_size = 0;
	uint64_t p_info = 0;

	if (!req || req_len < 16U)
		return -EPERM;
	memcpy(&info_size, req + req_len - 16U, sizeof(info_size));
	memcpy(&p_info, req + req_len - 8U, sizeof(p_info));
	if (info_size == 0U) {
		*out_size = 0U;
		*out_ptr = 0ULL;
		return 0;
	}
	if (info_size > NVKMS_MODE_VAL_MAX_INFO_STRING_LEN ||
	    p_info != (uint64_t)(uintptr_t)p_info ||
	    p_info > (~(uint64_t)0) - (uint64_t)info_size)
		return -EPERM;
	*out_size = info_size;
	*out_ptr = p_info;
	return 0;
}

/* Exact depth table from stock 580.178.04 nvkms-format.c (indices 0..35). */
static inline uint64_t nvkms_filter_formats_by_depth(uint64_t formats, uint8_t max_depth)
{
	static const uint8_t format_depth[NVKMS_SURFACE_FORMAT_COUNT] = {
		/*  0 I8                */   8,
		/*  1 A1R5G5B5          */  16,
		/*  2 X1R5G5B5          */  15,
		/*  3 R5G6B5            */  16,
		/*  4 A8R8G8B8          */  32,
		/*  5 X8R8G8B8          */  24,
		/*  6 A2B10G10R10       */  32,
		/*  7 X2B10G10R10       */  30,
		/*  8 A8B8G8R8          */  32,
		/*  9 X8B8G8R8          */  24,
		/* 10 RF16GF16BF16AF16  */  64,
		/* 11 R16G16B16A16      */  64,
		/* 12 RF32GF32BF32AF32  */ 128,
		/* 13 Y8_U8__Y8_V8_N422 */  16,
		/* 14 U8_Y8__V8_Y8_N422 */  16,
		/* 15 Y8___U8V8_N444    */  24,
		/* 16 Y8___V8U8_N444    */  24,
		/* 17 Y8___U8V8_N422    */  16,
		/* 18 Y8___V8U8_N422    */  16,
		/* 19 Y8___U8V8_N420    */  12,
		/* 20 Y8___V8U8_N420    */  12,
		/* 21 Y10___U10V10_N444 */  30,
		/* 22 Y10___V10U10_N444 */  30,
		/* 23 Y10___U10V10_N422 */  20,
		/* 24 Y10___V10U10_N422 */  20,
		/* 25 Y10___U10V10_N420 */  15,
		/* 26 Y10___V10U10_N420 */  15,
		/* 27 Y12___U12V12_N444 */  36,
		/* 28 Y12___V12U12_N444 */  36,
		/* 29 Y12___U12V12_N422 */  24,
		/* 30 Y12___V12U12_N422 */  24,
		/* 31 Y12___U12V12_N420 */  18,
		/* 32 Y12___V12U12_N420 */  18,
		/* 33 Y8___U8___V8_N444 */  24,
		/* 34 Y8___U8___V8_N420 */  12,
		/* 35 RF16GF16BF16XF16  */  64,
	};
	uint64_t filtered = 0ULL;
	uint32_t fmt;

	if (max_depth == 0U)
		return formats;
	for (fmt = 0U; fmt < NVKMS_SURFACE_FORMAT_COUNT; fmt++) {
		uint64_t bit = 1ULL << fmt;

		if ((formats & bit) != 0ULL && format_depth[fmt] <= max_depth)
			filtered |= bit;
	}
	return filtered;
}

/*
 * Populates struct NvKmsUsageBounds (192 B = 8 * 24 B) matching stock
 * nvAssignDefaultUsageBounds() on discrete EVO2 / NVDisplay GPUs.
 * Derives static per-class discrete caps without mapping NVC*73_DISP_CAPABILITIES
 * or invoking RM IMP (stock divergence SD-4863).
 */
static inline void nvkms_fill_mode_usage(uint8_t dst[NVKMS_MODE_VAL_USAGE_BOUNDS_SIZE],
					 uint32_t core_class,
					 const uint8_t max_depth[NVKMS_MODE_VAL_MAX_LAYERS])
{
	bool is_evo2 = (core_class != 0U && core_class < 0xc37dU);
	uint32_t v_taps = is_evo2 ? NVKMS_MODE_VAL_SCALER_1TAP : NVKMS_MODE_VAL_SCALER_2TAPS;
	uint16_t scale_1x = NVKMS_MODE_VAL_SCALE_FACTOR_1X;
	uint32_t layer;

	memset(dst, 0, NVKMS_MODE_VAL_USAGE_BOUNDS_SIZE);
	for (layer = 0U; layer < NVKMS_MODE_VAL_MAX_LAYERS; layer++) {
		uint64_t base_fmts;
		uint64_t fmts;
		uint8_t *ent = dst + layer * NVKMS_MODE_VAL_LAYER_USAGE_STRIDE;

		if (is_evo2) {
			if (layer == 0U)
				base_fmts = NVKMS_FMTS_EVO2_MAIN;
			else if (layer == 1U)
				base_fmts = NVKMS_FMTS_EVO2_OVERLAY;
			else
				base_fmts = 0ULL;
		} else if (core_class >= 0xc57dU) {
			base_fmts = NVKMS_FMTS_NVDISP_C5_PLUS;
		} else {
			base_fmts = NVKMS_FMTS_NVDISP_C3;
		}

		fmts = nvkms_filter_formats_by_depth(base_fmts,
						     max_depth ? max_depth[layer] : 0U);
		if (fmts == 0ULL)
			continue;

		ent[0] = 1U; /* usable = TRUE */
		memcpy(ent + 4U, &scale_1x, sizeof(scale_1x)); /* maxVDownscaleFactor */
		memcpy(ent + 6U, &scale_1x, sizeof(scale_1x)); /* maxHDownscaleFactor */
		memcpy(ent + 8U, &v_taps, sizeof(v_taps));     /* vTaps */
		ent[12] = 0U;                                  /* vUpscalingAllowed = FALSE */
		memcpy(ent + 16U, &fmts, sizeof(fmts));        /* supportedSurfaceMemoryFormats */
	}
}

/* Stock ValidateFrequencyRanges (nvkms-dpy.c:1017-1037). */
static inline bool nvkms_freq_ranges_valid(const uint8_t ranges[NVKMS_MODE_VAL_FREQ_RANGES_SIZE])
{
	uint32_t num_ranges = 0U, i;

	memcpy(&num_ranges, ranges + 4U, sizeof(num_ranges));
	if (num_ranges >= NVKMS_MODE_VAL_MAX_SYNC_RANGES)
		return false;
	for (i = 0U; i < num_ranges; i++) {
		uint32_t high = 0U, low = 0U;

		memcpy(&high, ranges + 8U + i * 8U, sizeof(high));
		memcpy(&low, ranges + 12U + i * 8U, sizeof(low));
		if (high < low || high == 0U)
			return false;
	}
	return true;
}

static inline uint64_t nvkms_hz_to_khz(uint64_t hz)
{
	return (hz <= (~(uint64_t)0) - 500ULL) ?
	       nvkms_reply_div_u64(hz + 500ULL, 1000U) :
	       nvkms_reply_div_u64(hz, 1000U);
}

static inline bool nvkms_sync_source_val_is_client(uint32_t source)
{
	return source == NVKMS_SYNC_SOURCE_CLIENT_BEFORE_EDID ||
	       source == NVKMS_SYNC_SOURCE_CLIENT_AFTER_EDID;
}

static inline bool nvkms_sync_source_is_client(const uint8_t ranges[NVKMS_MODE_VAL_FREQ_RANGES_SIZE])
{
	uint32_t source = 0U;

	memcpy(&source, ranges, sizeof(source));
	return nvkms_sync_source_val_is_client(source);
}

/*
 * Overwrites only source, numRanges=1, and range[0] while preserving trailing
 * bytes of the 72-byte buffer, matching stock DpySetValidSyncsHelper
 * (nvkms-dpy.c:1087-1091, 1107-1121).
 */
static inline void nvkms_write_first_sync_range(uint8_t ranges[NVKMS_MODE_VAL_FREQ_RANGES_SIZE],
						uint32_t source, uint32_t low, uint32_t high)
{
	uint32_t one = 1U;

	memcpy(ranges + 0U, &source, sizeof(source));
	memcpy(ranges + 4U, &one, sizeof(one));
	memcpy(ranges + 8U, &high, sizeof(high)); /* range[0].high */
	memcpy(ranges + 12U, &low, sizeof(low));  /* range[0].low */
}

/* Stock DpySetValidSyncsHelper (nvkms-dpy.c:1040-1121). */
static inline void nvkms_resolve_freq_ranges(uint8_t ranges[NVKMS_MODE_VAL_FREQ_RANGES_SIZE],
					     bool ignore_edid,
					     uint32_t edid_min, uint32_t edid_max,
					     bool is_horiz)
{
	uint32_t source = 0U;

	memcpy(&source, ranges, sizeof(source));
	if (nvkms_sync_source_val_is_client(source)) {
		if (!nvkms_freq_ranges_valid(ranges)) {
			memset(ranges, 0, NVKMS_MODE_VAL_FREQ_RANGES_SIZE);
			source = NVKMS_SYNC_SOURCE_NONE;
		}
	}

	if (source == NVKMS_SYNC_SOURCE_CLIENT_BEFORE_EDID)
		return;

	/* Stock DpySetValidSyncsHelper (nvkms-dpy.c:1083-1091) tests only nonzero
	 * endpoints here; whole-EDID strong range validation runs earlier in Rust. */
	if (!ignore_edid && edid_min != 0U && edid_max != 0U) {
		nvkms_write_first_sync_range(ranges, NVKMS_SYNC_SOURCE_EDID,
					     edid_min, edid_max);
		return;
	}

	if (source == NVKMS_SYNC_SOURCE_CLIENT_AFTER_EDID)
		return;

	nvkms_write_first_sync_range(ranges, NVKMS_SYNC_SOURCE_CONSERVATIVE_DEFAULTS,
				     is_horiz ? 28000U : 43000U,
				     is_horiz ? 55000U : 72000U);
}

/*
 * Stock nvDpySetValidSyncsEvo (nvkms-dpy.c:1147-1161); resolves reply.validSyncs
 * from Rust-extracted EDID limits (edid_limits = [min_h, max_h, min_v, max_v])
 * before validation so enforcement and reply publication share one resolution.
 */
static inline void nvkms_fill_valid_syncs(uint8_t dst[NVKMS_MODE_VAL_VALID_SYNCS_SIZE],
					  const uint8_t req_valid_syncs[NVKMS_MODE_VAL_VALID_SYNCS_SIZE],
					  const uint32_t edid_limits[4])
{
	bool ignore_edid;

	memcpy(dst, req_valid_syncs, NVKMS_MODE_VAL_VALID_SYNCS_SIZE);
	ignore_edid = dst[0] != 0U;
	nvkms_resolve_freq_ranges(dst + 4U, ignore_edid,
				  edid_limits ? edid_limits[0] : 0U,
				  edid_limits ? edid_limits[1] : 0U, true);
	nvkms_resolve_freq_ranges(dst + 76U, ignore_edid,
				  edid_limits ? edid_limits[2] : 0U,
				  edid_limits ? edid_limits[3] : 0U, false);
}

/*
 * Unaligned-safe reader for the ten scalar timing fields at offsets 0..28 of
 * the 48-byte stock NvModeTimings wire struct. Shared by mode validation
 * (which clamps pixel clock at 2,400,000 kHz) and info-string formatting
 * (which formats the raw wire pixel clock).
 */
struct nvkms_wire_mode_timings {
	uint64_t pclk_hz;
	uint32_t refresh_mhz;
	uint16_t hvisible;
	uint16_t hsync_start;
	uint16_t hsync_end;
	uint16_t htotal;
	uint16_t vvisible;
	uint16_t vsync_start;
	uint16_t vsync_end;
	uint16_t vtotal;
};

static inline void nvkms_read_wire_mode_timings(const uint8_t wire[48],
						struct nvkms_wire_mode_timings *out)
{
	memcpy(&out->pclk_hz, wire + 0U, sizeof(out->pclk_hz));
	memcpy(&out->refresh_mhz, wire + 8U, sizeof(out->refresh_mhz));
	memcpy(&out->hvisible, wire + 12U, sizeof(out->hvisible));
	memcpy(&out->hsync_start, wire + 14U, sizeof(out->hsync_start));
	memcpy(&out->hsync_end, wire + 16U, sizeof(out->hsync_end));
	memcpy(&out->htotal, wire + 18U, sizeof(out->htotal));
	memcpy(&out->vvisible, wire + 22U, sizeof(out->vvisible));
	memcpy(&out->vsync_start, wire + 24U, sizeof(out->vsync_start));
	memcpy(&out->vsync_end, wire + 26U, sizeof(out->vsync_end));
	memcpy(&out->vtotal, wire + 28U, sizeof(out->vtotal));
}

/*
 * Formats stock LogModeValidationBegin + nvEvoLogModeValidationModeTimings +
 * LogModeValidationEnd (nvkms-modepool.c:901-987, nv_mode_timings.h:154,
 * nv_mode_timings_utils.h:55-56) from the canonical 48-byte NvModeTimings wire
 * struct into buf[0..buf_size-1], using widened u64 refresh rounding and reduced
 * rejection summaries without IMP/viewport lines (stock divergence SD-4863).
 * Returns bytes written including terminating '\0' (0 when buf_size == 0 or
 * when off == 0 && !write_if_empty).
 */
static inline uint32_t nvkms_format_mode_info_string(char *buf, uint32_t buf_size,
						     const uint8_t wire[48],
						     bool valid,
						     bool write_if_empty,
						     const char *reject_reason)
{
	struct nvkms_wire_mode_timings wt;
	uint64_t pclk_khz, pclk_adj, pclk_mhz;
	uint32_t hz, pclk_frac;
	bool interlaced, double_scan, hdmi3d;
	const char *extra = NULL;
	size_t off = 0U;

	if (!buf || buf_size == 0U || !wire)
		return 0U;
	nvkms_read_wire_mode_timings(wire, &wt);
	interlaced = wire[34] != 0U;
	double_scan = wire[35] != 0U;
	hdmi3d = wire[40] != 0U;

	/* Stock HzToKHz ((hz + 500) / 1000) + NV_VA_DIV_1000_POINT_2 ((khz + 4) / 1000, ((khz + 4) % 1000) / 10). */
	pclk_khz = nvkms_hz_to_khz(wt.pclk_hz);
	if (hdmi3d)
		pclk_khz >>= 1;
	pclk_adj = (pclk_khz <= (~(uint64_t)0) - 4ULL) ? (pclk_khz + 4ULL) : pclk_khz;
	pclk_mhz = nvkms_reply_div_u64(pclk_adj, 1000U);
	pclk_frac = (uint32_t)((pclk_adj - pclk_mhz * 1000ULL) / 10ULL);
	hz = (uint32_t)nvkms_reply_div_u64((uint64_t)wt.refresh_mhz + 500ULL, 1000U);

	if (interlaced && double_scan)
		extra = "Interlace DoubleScan";
	else if (interlaced)
		extra = "Interlace";
	else if (double_scan)
		extra = "DoubleScan";

	buf[0] = '\0';
	off += nvkms_reply_scnprintf(buf + off, buf_size - off,
				     "%u x %u @ %u Hz%s\n"
				     "  Pixel Clock      : %llu.%02u MHz%s\n"
				     "  HRes, HSyncStart : %4u, %4u\n"
				     "  HSyncEnd, HTotal : %4u, %4u\n"
				     "  VRes, VSyncStart : %4u, %4u\n"
				     "  VSyncEnd, VTotal : %4u, %4u\n"
				     "  Sync Polarity    : %s%s%s%s\n",
				     (unsigned int)wt.hvisible, (unsigned int)wt.vvisible, hz,
				     hdmi3d ? " (HDMI 3D)" : "",
				     (unsigned long long)pclk_mhz, pclk_frac,
				     hdmi3d ? " (HDMI 3D)" : "",
				     (unsigned int)wt.hvisible, (unsigned int)wt.hsync_start,
				     (unsigned int)wt.hsync_end, (unsigned int)wt.htotal,
				     (unsigned int)wt.vvisible, (unsigned int)wt.vsync_start,
				     (unsigned int)wt.vsync_end, (unsigned int)wt.vtotal,
				     wire[36] ? "+H " : "",
				     wire[37] ? "-H " : "",
				     wire[38] ? "+V " : "",
				     wire[39] ? "-V " : "");
	if (extra && off < buf_size)
		off += nvkms_reply_scnprintf(buf + off, buf_size - off,
					     "  Extra            : %s\n", extra);
	if (!valid && off < buf_size)
		off += nvkms_reply_scnprintf(buf + off, buf_size - off,
					     "Mode is rejected: %s.\n",
					     reject_reason ? reject_reason : "Unknown failure");
	/* Stock nvkms-modepool.c:128 (ValidateModeIndex) writes len+1 whenever
	 * infoStringSize > 0, whereas nvkms-modepool.c:174 (ValidateMode) writes
	 * len+1 only when infoString.length > 0. */
	if (off == 0U && !write_if_empty)
		return 0U;
	return (uint32_t)(off + 1U);
}

/*
 * Populates modeUsage (only when valid) and optional infoString +
 * infoStringLenWritten after validSyncs has already been resolved into reply.
 */
static inline void nvkms_fill_validate_reply_tail(
	uint8_t *reply, uint32_t info_len_off, uint32_t mode_usage_off,
	const uint8_t *mv, uint32_t core_class, bool valid,
	const uint8_t wire_timings[48], char *info_buf, uint32_t info_size,
	bool write_if_empty, const char *reject_reason, uint32_t *out_info_written)
{
	uint32_t written = 0U;

	if (valid)
		nvkms_fill_mode_usage(reply + mode_usage_off,
				      core_class,
				      mv + NVKMS_MV_MAX_PIXEL_DEPTH_OFF);
	if (info_buf && info_size > 0U) {
		written = nvkms_format_mode_info_string(
			info_buf, info_size, wire_timings,
			valid, write_if_empty, reject_reason);
		memcpy(reply + info_len_off, &written, sizeof(written));
	}
	*out_info_written = written;
}

#endif /* NV_RS_NVKMS_MODE_REPLY_H */
