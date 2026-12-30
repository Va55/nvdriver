/* SPDX-License-Identifier: MIT */
/*
 * Pure HDMI Forum SCDS (HF-VSDB / HF-SCDB) EDID parsing, NV0073
 * SET_HDMI_SINK_CAPS (0x00730293) packing, and scrambling/FRL mode filtering
 * shared by nvidia_rs_modeset and host tests.
 *
 * Bit layout and packing verified directly against stock 580.178.04:
 * - nv-modeset-kernel.o_binary: _nv003229kms (nvSendHdmiCapsToRm),
 *   _nv003309kms / _nv003338kms (HF-VSDB OUI 0xC45DD8 v1 parser)
 * - nv-kernel.o_binary: _nv025547rm (0x00730293 handler),
 *   _nv059536rm / _nv059541rm / _nv059540rm / _nv059538rm
 */
#ifndef NV_RS_HDMI_SINK_CAPS_H
#define NV_RS_HDMI_SINK_CAPS_H

#if defined(__KERNEL__)
#include <linux/types.h>
#include <linux/string.h>
#else
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
#endif

/* NV0073_CTRL_CMD_SPECIFIC_SET_HDMI_SINK_CAPS (0x00730293, 12 bytes). */
#define NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS          0x00730293U
#define NV0073_HDMI_SINK_CAPS_GT_340MHZ_CLOCK_SUPPORTED (1U << 0)
#define NV0073_HDMI_SINK_CAPS_LTE_340MHZ_SCRAMBLING     (1U << 1)
#define NV0073_HDMI_SINK_CAPS_SCDC_SUPPORTED            (1U << 2)
#define NV0073_HDMI_SINK_CAPS_MAX_FRL_RATE_SHIFT        3U
#define NV0073_HDMI_SINK_CAPS_MAX_FRL_RATE_MASK         (0x7U << 3)
#define NV0073_HDMI_SINK_CAPS_DSC_12_SUPPORTED          (1U << 6)
#define NV0073_HDMI_SINK_CAPS_DSC_MAX_FRL_SHIFT         7U

#define KMS_HDMI_14_MAX_TMDS_HZ         340000000ULL
#define KMS_HDMI_20_MAX_TMDS_HZ         600000000ULL
#define KMS_HDMI_TMDS_10BPC_MAX_PCLK_HZ 324000000ULL
#define KMS_HDMI_FRL_MAX_PCLK_HZ        1780000000ULL

/* Per-display cached HDMI sink capabilities parsed from EDID SCDS. */
struct nv_rs_kms_hdmi_sink {
	bool probed;             /* true once EDID was parsed or confirmed absent */
	bool edid_valid;         /* true when a valid base EDID block was parsed */
	bool scdc_present;       /* HF-VSDB/HF-SCDB flags bit 7 (SCDC_Present) */
	bool lte_340_scrambling; /* HF-VSDB/HF-SCDB flags bit 3 (LTE_340Mcsc_scramble) */
	bool dsc_1p2;            /* HF-VSDB/HF-SCDB DSC flags bit 7 (DSC_1p2) */
	uint16_t max_tmds_mhz;   /* Max_TMDS_Character_Rate * 5 MHz (0 if unset / <=340) */
	uint8_t max_frl_rate;    /* Max_FRL_Rate (0=none, 1..6=3G3L..12G4L) */
};

static inline bool kms_edid_block_checksum_ok(const uint8_t *blk)
{
	uint8_t sum = 0U;
	uint32_t i;

	if (!blk)
		return false;
	for (i = 0U; i < 128U; i++)
		sum = (uint8_t)(sum + blk[i]);
	return sum == 0U;
}

static inline void kms_decode_hdmi_scds_payload(const uint8_t *scds,
						uint32_t scds_len,
						struct nv_rs_kms_hdmi_sink *out)
{
	uint8_t frl_raw;

	/* scds[0]=Version(1), scds[1]=Max_TMDS_Character_Rate,
	 * scds[2]=SCDC/scrambling flags, scds[3]=Max_FRL_Rate[7:4]. */
	out->max_tmds_mhz = (uint16_t)scds[1] * 5U;
	out->scdc_present = (scds[2] & 0x80U) != 0U;
	out->lte_340_scrambling = (scds[2] & 0x08U) != 0U;
	frl_raw = (uint8_t)((scds[3] >> 4) & 0x0fU);
	out->max_frl_rate = (frl_raw <= 6U) ? frl_raw : 0U;
	if (scds_len >= 8U)
		out->dsc_1p2 = (scds[7] & 0x80U) != 0U;
}

/* Parse HDMI Forum Sink Capability Data Structure from either HF-VSDB
 * (CTA tag 3, IEEE OUI 0xC45DD8, version 1) or HF-SCDB (CTA extended tag 0x79,
 * version 1). Always sets out->probed = true; returns true when base EDID is valid. */
static inline bool kms_parse_hdmi_sink_caps_from_edid(const uint8_t *edid,
						      uint32_t edid_len,
						      struct nv_rs_kms_hdmi_sink *out)
{
	static const uint8_t edid_magic[8] = {
		0x00U, 0xffU, 0xffU, 0xffU, 0xffU, 0xffU, 0xffU, 0x00U
	};
	uint32_t ext_blocks, avail_ext, b;

	if (!out)
		return false;
	memset(out, 0, sizeof(*out));
	out->probed = true;

	if (!edid || edid_len < 128U)
		return false;
	if (memcmp(edid, edid_magic, sizeof(edid_magic)) != 0 ||
	    !kms_edid_block_checksum_ok(edid))
		return false;

	out->edid_valid = true;
	avail_ext = (edid_len / 128U) - 1U;
	ext_blocks = (edid[0x7e] < avail_ext) ? (uint32_t)edid[0x7e] : avail_ext;

	for (b = 0U; b < ext_blocks; b++) {
		const uint8_t *blk = edid + (b + 1U) * 128U;
		uint32_t dtd_off, pos;

		if (!kms_edid_block_checksum_ok(blk))
			continue;
		/* CTA-861 extension tag (0x02), revision >= 3 carries Data Block Collection. */
		if (blk[0] != 0x02U || blk[1] < 0x03U)
			continue;
		dtd_off = blk[2];
		if (dtd_off <= 4U || dtd_off > 127U)
			continue;

		pos = 4U;
		while (pos < dtd_off) {
			uint8_t hdr = blk[pos];
			uint32_t tag = (hdr >> 5) & 0x7U;
			uint32_t db_len = hdr & 0x1fU;
			const uint8_t *p;

			if (pos + 1U + db_len > dtd_off)
				break;
			p = blk + pos + 1U;
			/* HDMI Forum VSDB: tag 3, IEEE OUI 0xC45DD8 (LE: d8 5d c4), v1. */
			if (tag == 3U && db_len >= 7U &&
			    p[0] == 0xd8U && p[1] == 0x5dU && p[2] == 0xc4U &&
			    p[3] == 0x01U) {
				kms_decode_hdmi_scds_payload(p + 3U, db_len - 3U, out);
				return true;
			}
			/* CTA-861-G HF-SCDB: extended tag 7, code 0x79, 2 reserved bytes, v1
			 * (stock _nv003302kms checks db_len > 6 and reads SCDS from block+4 = p+3). */
			if (tag == 7U && db_len >= 7U &&
			    p[0] == 0x79U && p[3] == 0x01U) {
				kms_decode_hdmi_scds_payload(p + 3U, db_len - 3U, out);
				return true;
			}
			pos += 1U + db_len;
		}
	}
	return true;
}

/* Pack NV0073_CTRL_SPECIFIC_SET_HDMI_SINK_CAPS_PARAMS.caps exactly as stock
 * nvSendHdmiCapsToRm (_nv003229kms in 580.178.04 nv-modeset-kernel.o_binary). */
static inline uint32_t kms_pack_hdmi_sink_caps(const struct nv_rs_kms_hdmi_sink *sink,
					       bool gpu_supports_frl)
{
	uint32_t caps = 0U;

	if (!sink || !sink->edid_valid)
		return 0U;
	if (sink->scdc_present)
		caps |= NV0073_HDMI_SINK_CAPS_SCDC_SUPPORTED;
	if (sink->max_tmds_mhz != 0U)
		caps |= NV0073_HDMI_SINK_CAPS_GT_340MHZ_CLOCK_SUPPORTED;
	if (sink->lte_340_scrambling)
		caps |= NV0073_HDMI_SINK_CAPS_LTE_340MHZ_SCRAMBLING;
	if (gpu_supports_frl) {
		uint32_t frl = (sink->max_frl_rate <= 6U) ? (uint32_t)sink->max_frl_rate : 0U;

		caps |= (frl << NV0073_HDMI_SINK_CAPS_MAX_FRL_RATE_SHIFT) &
			NV0073_HDMI_SINK_CAPS_MAX_FRL_RATE_MASK;
		if (sink->dsc_1p2)
			caps |= NV0073_HDMI_SINK_CAPS_DSC_12_SUPPORTED |
				(1U << NV0073_HDMI_SINK_CAPS_DSC_MAX_FRL_SHIFT);
	}
	return caps;
}

/* Minimum 4-lane HDMI 2.1 FRL rate code (3..6) required to carry an effective
 * 24bpp-equivalent pixel clock (`pclk * bpc / 8`), or 0 if it exceeds 48 Gbps.
 * Shared by HDMI mode validation and FRL training. */
static inline uint32_t kms_hdmi_frl_required_rate(uint64_t eff_pclk_hz)
{
	/* 4L@6G (~21.3G) ~880M, 4L@8G (~28.4G) ~1180M,
	 * 4L@10G (~35.5G) ~1480M, 4L@12G (~42.6G) ~1780M. */
	if (eff_pclk_hz > KMS_HDMI_FRL_MAX_PCLK_HZ)
		return 0U;
	if (eff_pclk_hz > 1480000000ULL)
		return 6U; /* 4 lanes @ 12 Gbps (48G) */
	if (eff_pclk_hz > 1180000000ULL)
		return 5U; /* 4 lanes @ 10 Gbps (40G) */
	if (eff_pclk_hz > 880000000ULL)
		return 4U; /* 4 lanes @ 8 Gbps (32G) */
	return 3U; /* 4 lanes @ 6 Gbps (24G) */
}

/* Scrambling- and FRL-aware HDMI mode filter. Returns true if the effective
 * TMDS character clock `tmds_hz` (`pclk * bpc / 8`) is supported by `sink`
 * and `core_channel_class`. An unprobed sink passes so callers that have not
 * yet queried EDID are not falsely rejected; once probed, >340 MHz TMDS
 * requires SCDC + HF-VSDB Max_TMDS_Character_Rate, and >600 MHz requires
 * Ampere+ HDMI 2.1 FRL (`core_channel_class >= 0xc67d`) and matching sink FRL. */
static inline bool kms_hdmi_mode_allowed(const struct nv_rs_kms_hdmi_sink *sink,
					 uint32_t core_channel_class,
					 uint64_t tmds_hz)
{
	uint64_t max_tmds_hz;
	uint32_t need_frl;

	if (!sink || !sink->probed)
		return true;
	if (tmds_hz <= KMS_HDMI_14_MAX_TMDS_HZ)
		return true;
	if (!sink->edid_valid)
		return false;
	if (tmds_hz <= KMS_HDMI_20_MAX_TMDS_HZ) {
		if (!sink->scdc_present || sink->max_tmds_mhz <= 340U)
			return false;
		max_tmds_hz = (uint64_t)(sink->max_tmds_mhz > 600U ?
					 600U : sink->max_tmds_mhz) * 1000000ULL;
		return tmds_hz <= max_tmds_hz;
	}
	if (core_channel_class < 0xc67dU)
		return false;
	need_frl = kms_hdmi_frl_required_rate(tmds_hz);
	return need_frl != 0U && sink->max_frl_rate >= need_frl;
}

/* Stock 580.178.04 nvkms-hal.c hdmiTmds10BpcMaxPClkMHz: 324 MHz for NVDisplay
 * cores from Ampere on (C6/C7/C9/CA/CB/CC, core_channel_class >= 0xc67d),
 * 0 (no separate ceiling) for C5 (Turing), C3 (Volta), and earlier. */
static inline uint64_t kms_hdmi_tmds_10bpc_max_pclk_hz(uint32_t core_channel_class)
{
	return (core_channel_class >= 0xc67dU) ? KMS_HDMI_TMDS_10BPC_MAX_PCLK_HZ : 0ULL;
}

/* Stock 580.178.04 nvkms-hdmi.c:2107-2119 refuses 10 bpc RGB over HDMI TMDS
 * when the unscaled pixel clock exceeds hdmiTmds10BpcMaxPClkMHz. Modes above
 * KMS_HDMI_20_MAX_TMDS_HZ use HDMI 2.1 FRL rather than TMDS and are exempt. */
static inline bool kms_hdmi_tmds_10bpc_allowed(uint32_t core_channel_class,
					       uint64_t pclk_hz,
					       uint64_t tmds_hz)
{
	uint64_t max_pclk_hz;

	if (tmds_hz > KMS_HDMI_20_MAX_TMDS_HZ)
		return true;
	max_pclk_hz = kms_hdmi_tmds_10bpc_max_pclk_hz(core_channel_class);
	return max_pclk_hz == 0ULL || pclk_hz <= max_pclk_hz;
}

#endif
