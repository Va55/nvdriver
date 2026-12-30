/* SPDX-License-Identifier: MIT */
/*
 * Pure DP sink-cap decisions shared by nvidia_rs_modeset and the host test.
 *
 * Stock DPCDHALImpl::parseAndReadCaps (ogkm-620.73.04
 * src/common/displayport/src/dp_configcaps.cpp) reads DPCD 0x000e first and
 * then one 16-byte block: 0x2200 when bit 7 is set, otherwise 0x0000. An
 * unknown link-rate byte is HBR. An invalid lane count becomes 1. Lane 0 is
 * valid. populateFakeDpcd() fills revision 1.1, maxLinkRate
 * dp2LinkRate_8_10Gbps (DPCD 0x1e) and 4 lanes when the sink does not answer.
 * The ceiling is min(that sink-or-fake value, the GPU cap). The GPU maximum
 * is never substituted for an unread sink.
 */
#ifndef NV_RS_DP_SINK_CAPS_H
#define NV_RS_DP_SINK_CAPS_H

#if defined(__KERNEL__)
#include <linux/types.h>
#else
#include <stdbool.h>
#include <stdint.h>
#endif

#define KMS_DP_FAKE_LINK_BW 0x1eU
#define KMS_DP_FAKE_LANES   4U
#define KMS_DP_FAKE_DPCD_REV 0x11U

#define KMS_DP_SINK_EMPTY 0U
#define KMS_DP_SINK_LIVE  1U
#define KMS_DP_SINK_FAKE  2U

/* DPCD power-state and extended wake-timeout registers (ogkm-580.178.04
 * dpcd.h:533,984 & dpcd14.h:451). */
#define NV_DPCD_EXTENDED_DPRX_WAKE_TIMEOUT                 0x00119U
#define NV_DPCD_EXTENDED_DPRX_WAKE_TIMEOUT_PERIOD_GRANTED  0x01U
#define NV_DPCD_LANE0_1_STATUS                             0x00202U
#define NV_DPCD_SET_POWER                                  0x00600U
#define NV_DPCD_SET_POWER_VAL_MASK                         0x07U
#define NV_DPCD_SET_POWER_VAL_D0_NORMAL                    0x01U
#define NV_DPCD_SET_POWER_VAL_D3_PWRDWN                    0x02U
#define NV_DPCD_SET_POWER_VAL_D3_AUX_ON                    0x05U
#define NV_DPCD14_EXTENDED_DPRX_SLEEP_WAKE_TIMEOUT_REQUEST 0x02211U

/* One display's cached sink. Production stores 32 of these on the device. */
struct nv_rs_kms_dp_sink {
	uint8_t state;
	uint8_t connected;
	uint8_t bw;
	uint8_t lanes;
	uint8_t dpcd_rev;
	uint8_t aux_rd;
	uint8_t base_bw;
	uint8_t base_lanes;
	uint8_t base_ok;
	uint8_t ext_bw;
	uint8_t ext_lanes;
	uint8_t ext_ok;
	uint8_t ext_block;
	uint8_t dsc_ok;
	uint8_t dsc[16];
	uint8_t fec_cap;
	uint8_t uhbr_known;
	uint8_t uhbr_mask;
	uint8_t phy_dpcd;
	uint8_t phy_dpcd_ok;
	uint8_t phy_rm;
	uint8_t phy_rm_ok;
	uint8_t edid_war_valid;
	uint8_t bypass_dpcd_off;
	uint8_t edid_id_valid;
	uint8_t edid_id[8];
	uint8_t cap_block[16];
	uint16_t wake_timeout_ms;
	uint32_t unplug_seq;
};

static inline bool kms_dp_ext_block_present(uint8_t aux_rd)
{
	return (aux_rd & 0x80U) != 0U;
}

/* Exact DPCD link-rate byte. Anything else is stock's HBR assumption. */
static inline uint32_t kms_dp_exact_link_bw(uint8_t raw)
{
	if (raw == 0x06U || raw == 0x0aU || raw == 0x14U || raw == 0x1eU)
		return raw;
	return 0x0aU;
}

/* IS_VALID_LANECOUNT is 0, 1, 2, 4, 8. SST maps 8 down to 4. Else 1. */
static inline uint32_t kms_dp_exact_lanes(uint8_t raw)
{
	uint32_t lanes = raw & 0x1fU;

	if (lanes == 0U || lanes == 1U || lanes == 2U || lanes == 4U)
		return lanes;
	if (lanes == 8U)
		return 4U;
	return 1U;
}

/* DPCD F0002h. Stock mapPhyRepeaterVal covers 0x80..0x04 (1..6); else 0. */
static inline uint32_t kms_dp_map_phy_repeater(uint8_t raw)
{
	switch (raw) {
	case 0x00U:
		return 0U;
	case 0x80U:
		return 1U;
	case 0x40U:
		return 2U;
	case 0x20U:
		return 3U;
	case 0x10U:
		return 4U;
	case 0x08U:
		return 5U;
	case 0x04U:
		return 6U;
	default:
		return 0U;
	}
}

struct kms_dp_ceiling {
	uint32_t bw;
	uint32_t lanes;
	bool fake;
};

/*
 * gpu_bw / gpu_lanes are the GPU maximum from DP_GET_CAPS. A sink that is
 * not LIVE contributes the fake DPCD constants, then both are min'd with
 * the GPU. gpu_lanes 0 means "no GPU lane cap supplied" and is ignored.
 */
static inline struct kms_dp_ceiling kms_dp_ceiling(uint32_t state,
						   uint32_t sink_bw,
						   uint32_t sink_lanes,
						   uint32_t gpu_bw,
						   uint32_t gpu_lanes)
{
	struct kms_dp_ceiling c;

	if (state != KMS_DP_SINK_LIVE) {
		c.fake = true;
		c.bw = KMS_DP_FAKE_LINK_BW;
		c.lanes = KMS_DP_FAKE_LANES;
	} else {
		c.fake = false;
		c.bw = sink_bw;
		c.lanes = sink_lanes;
	}
	if (c.bw > gpu_bw)
		c.bw = gpu_bw;
	if (gpu_lanes != 0U && c.lanes > gpu_lanes)
		c.lanes = gpu_lanes;
	return c;
}

/* req_bps >= margin does not fit. Margin is link_mbps * 1000 * 994. */
static inline bool kms_dp_uncomp_fits(uint64_t req_bps, uint32_t bw,
				      uint32_t lanes)
{
	uint64_t mbps;

	if ((bw != 0x06U && bw != 0x0aU && bw != 0x14U && bw != 0x1eU) ||
	    (lanes != 1U && lanes != 2U && lanes != 4U))
		return false;
	mbps = (uint64_t)bw * 216ULL * (uint64_t)lanes;
	return req_bps < mbps * 1000ULL * 994ULL;
}

/* Exact DPCDHALImpl::isAtLeastVersion(major, minor) (dp_configcaps.cpp). */
static inline bool kms_dp_rev_at_least(uint8_t rev, uint8_t major, uint8_t minor)
{
	uint8_t maj = (uint8_t)((rev >> 4) & 0x0fU);
	uint8_t min = (uint8_t)(rev & 0x0fU);

	return maj > major || (maj == major && min >= minor);
}

/* Stock DPCDHALImpl::setPowerState (dp_configcaps.cpp:1841-1893): DP 1.0 sinks
 * cannot be put to sleep via DPCD 0x00600; fake/empty slots inherit DP 1.1 from
 * populateFakeDpcd(). Unpopulated rev 0 on a live slot is treated as >= 1.1. */
static inline bool kms_dp_supports_power_state(uint8_t state, uint8_t dpcd_rev)
{
	if (state == KMS_DP_SINK_LIVE && dpcd_rev != 0U)
		return kms_dp_rev_at_least(dpcd_rev, 1U, 1U);
	return true;
}

/* Stock dp_configcaps.cpp:443-450: 0x2211 == 0 means 1 ms default, else raw * 20 ms. */
static inline uint16_t kms_dp_parse_wake_timeout_ms(uint8_t raw)
{
	if (raw == 0U)
		return 1U;
	return (uint16_t)raw * 20U;
}

/* Stock dp_configcaps.cpp:1826-1831: D0 uses extendedSleepWakeTimeoutRequestMs
 * clamped to >= 2 ms; D3 uses the 2 ms minimum. */
static inline uint16_t kms_dp_power_timeout_ms(bool on, uint16_t wake_timeout_ms)
{
	uint16_t ms = on ? wake_timeout_ms : 0U;

	return ms < 2U ? 2U : ms;
}

/* Stock dp_edid.h:129-143 & dp_wardatabase.cpp:250,273,395,401:
 * ManufID = (edid[9] << 8) | edid[8], ProductID = (edid[11] << 8) | edid[10].
 * AUO 0x109B/0x119B (Bug 1792962) and HP Z1 G2 0x192F (Bug 1643712) set
 * WARFlags.disableDpcdPowerOff so DPMS OFF returns early without writing
 * DPCD 0x00600 or powering down the main link. */
static inline bool kms_dp_edid_bypass_dpcd_power_off(const uint8_t *edid,
						     uint32_t len)
{
	uint16_t manuf_id, product_id;

	if (!edid || len < 12U)
		return false;
	manuf_id = (uint16_t)(((uint16_t)edid[9] << 8) | (uint16_t)edid[8]);
	product_id = (uint16_t)(((uint16_t)edid[11] << 8) | (uint16_t)edid[10]);
	if (manuf_id == 0xAF06U && (product_id == 0x109BU || product_id == 0x119BU))
		return true;
	if (manuf_id == 0xF022U && product_id == 0x192FU)
		return true;
	return false;
}

/* Records Stock's EDID disableDpcdPowerOff WAR (>= 12 B) and 8-byte EDID sink
 * identity (ManufID, ProductID, Serial: bytes 8..15, when >= 16 B) on a slot. */
static inline void kms_dp_sink_apply_edid(struct nv_rs_kms_dp_sink *slot,
					  const uint8_t *edid,
					  uint32_t len)
{
	uint32_t i;

	if (!slot || !edid || len < 12U)
		return;
	slot->bypass_dpcd_off = kms_dp_edid_bypass_dpcd_power_off(edid, len) ? 1U : 0U;
	slot->edid_war_valid = 1U;
	if (len >= 16U) {
		for (i = 0U; i < 8U; i++)
			slot->edid_id[i] = edid[8U + i];
		slot->edid_id_valid = 1U;
	}
}

/* True when a newly read 16-byte primary receiver-capability block matches the
 * cached live sink, preventing sleeping-sink capabilities from being merged into
 * a replacement monitor whose optional DPCD reads NACK or fail. */
static inline bool kms_dp_sink_identity_matches(const struct nv_rs_kms_dp_sink *prev,
						uint8_t aux_rd,
						uint8_t ext_block,
						const uint8_t block[16])
{
	uint32_t i;

	if (!prev || !block || prev->state != KMS_DP_SINK_LIVE)
		return false;
	if (prev->aux_rd != aux_rd || prev->ext_block != ext_block)
		return false;
	for (i = 0U; i < 16U; i++) {
		if (prev->cap_block[i] != block[i])
			return false;
	}
	return true;
}

#endif
