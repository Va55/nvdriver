#!/usr/bin/env python3
"""Host tests for HDMI Forum SCDS (HF-VSDB / HF-SCDB) parsing, NV0073
SET_HDMI_SINK_CAPS (0x00730293) emission, and scrambling/FRL-aware HDMI mode
validation (#1867)."""
from __future__ import annotations

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
if str(ROOT / "tests/vm") not in sys.path:
    sys.path.insert(0, str(ROOT / "tests/vm"))
from cc_helper import KMS_DP_SLEEP_RESTORE_STUBS, cc_cmd, run_probe  # noqa: E402

MODESET_DIR = ROOT / "kernel-open/nvidia-modeset"
MODESET_SOURCE = MODESET_DIR / "nvidia_rs_modeset.c"


def extract_function(source: str, signature: str) -> str:
    pos = 0
    while True:
        start = source.index(signature, pos)
        semi = source.find(";", start)
        brace = source.find("{", start)
        if brace != -1 and (semi == -1 or brace < semi):
            break
        pos = start + len(signature)
    depth = 0
    in_body = False
    for idx in range(start, len(source)):
        ch = source[idx]
        if ch == "{":
            depth += 1
            in_body = True
        elif ch == "}":
            depth -= 1
            if in_body and depth == 0:
                return source[start : idx + 1]
    raise RuntimeError(f"unterminated function: {signature}")


HARNESS_HEADER = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;

#include "dp_sink_caps.h"
#include "hdmi_sink_caps.h"

#define GFP_KERNEL 0
#define U32_MAX 0xffffffffU
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define is_power_of_2(x) ((x) != 0U && (((x) & ((x) - 1U)) == 0U))
#define __ffs(x) ((u32)__builtin_ctz(x))
#define min_t(t, a, b) ((t)(a) < (t)(b) ? (t)(a) : (t)(b))
static bool mock_alloc_fail;
static void *mock_kzalloc(size_t sz) { return mock_alloc_fail ? NULL : calloc(1, sz); }
#define kzalloc(sz, gfp) mock_kzalloc((sz))
#define kfree(p) free(p)
static inline u64 div_u64(u64 n, u32 d) { return n / d; }

#define NV_KMS_H_DISP_COMMON 0x00080003U
#define NV_RS_KMS_EDID_MAX_BYTES 2048U
#define NV_RS_KMS_CONN_DP   1U
#define NV_RS_KMS_CONN_HDMI 2U
#define NV_RS_KMS_CONN_EDP  3U
#define NV0073_CMD_SPECIFIC_GET_EDID_V2     0x00730245U
#define NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE 0x00730273U
#define NV0073_CMD_SPECIFIC_SET_HDMI_FRL_CFG 0x0073029aU
#define NV0073_DP_GET_CAPS_SIZE_620 64U
#define NV_DPCD14_DSC_CAPS_LEN 16U
#define NVDISP_SOR_PROTO_DP_A 0x8U
#define NVDISP_SOR_PROTO_DP_B 0x9U

struct mutex { bool held; };
static void mutex_lock(struct mutex *m) { assert(!m->held); m->held = true; }
static void mutex_unlock(struct mutex *m) { assert(m->held); m->held = false; }
#define lockdep_assert_held(m) assert((m)->held)
static struct mutex nv_rs_dp_sink_lock;

struct nv0073_specific_get_edid_v2_params {
    u32 sub_device_instance;
    u32 display_id;
    u32 buffer_size;
    u32 flags;
    u8  edid_buffer[NV_RS_KMS_EDID_MAX_BYTES];
};
struct nv_rs_kms_mode_timings {
    u32 pixel_clock_khz, hdisplay, hsync_start, hsync_end, htotal;
    u32 vdisplay, vsync_start, vsync_end, vtotal, flags;
};
struct nv_rs_dp_dsc_mode {
    u64 pclk_hz;
    u32 core_class, hactive, htotal, vactive, bpc;
    u8 sink_fec_cap, sink_max_link_bw, sink_max_lanes;
};
struct nv_rs_dp_dsc_plan {
    u32 dsc_enabled, link_bw, lane_count;
};
struct nv_rs_kms_device {
    u32 h_client;
    u32 hdmi_dpy_mask;
    u32 hdmi_pending_disable_mask;
    bool rm_disp_ready, has_physical_connectors, dp_manual_enabled, dp_uhbr_capable;
    struct { bool is_gsp_rm; u32 core_channel_class, max_sors; } caps;
    struct nv_rs_kms_dp_sink dp_sink[32];
    struct nv_rs_kms_hdmi_sink hdmi_sink[32];
    u32 dp_sink_gen[32];
    u32 hdmi_sink_gen[32];
    struct mutex conn_probe_lock, dp_aux_lock[32];
};

static u32 fail_logs;
static inline u32 kms_fail_stub(u32 st, ...) { fail_logs++; return st; }
#define kms_fail(st, fmt, ...) kms_fail_stub((u32)(st), (fmt), ##__VA_ARGS__)

struct rm_call_rec {
    u32 cmd;
    u32 dpy_id;
    u32 arg;
    u32 size;
};
static struct rm_call_rec rm_log[32];
static u32 rm_log_n;
static u8 mock_edid[512];
static u32 mock_edid_len;
static u32 mock_edid_rc;
static u32 mock_caps_rc;
static u32 mock_enable_rc;
static u32 mock_disable_rc;
static u32 mock_frl_rc;
static struct nv_rs_kms_device *mock_bump_dev_on_enable;
static u32 mock_bump_dpy_on_enable;
static u32 kms_dp_sink_begin_obs(struct nv_rs_kms_device *dev, u32 dpy_id);

static u32 kms_rm_control(u32 client, u32 object, u32 cmd, void *params, u32 size)
{
    u8 *p = (u8 *)params;
    assert(client != 0U && object == NV_KMS_H_DISP_COMMON);
    if (cmd == NV0073_CMD_SPECIFIC_GET_EDID_V2) {
        struct nv0073_specific_get_edid_v2_params *e = params;
        assert(size == sizeof(*e));
        if (mock_edid_rc != 0U)
            return mock_edid_rc;
        assert(mock_edid_len <= e->buffer_size);
        memcpy(e->edid_buffer, mock_edid, mock_edid_len);
        e->buffer_size = mock_edid_len;
        return 0U;
    }
    assert(rm_log_n < ARRAY_SIZE(rm_log));
    rm_log[rm_log_n].cmd = cmd;
    memcpy(&rm_log[rm_log_n].dpy_id, p + 4, 4);
    if (cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE)
        rm_log[rm_log_n].arg = p[8];
    else
        memcpy(&rm_log[rm_log_n].arg, p + 8, 4);
    rm_log[rm_log_n].size = size;
    rm_log_n++;
    if (cmd == NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS)
        return mock_caps_rc;
    if (cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE) {
        if (p[8] == 0U)
            return mock_disable_rc;
        if (mock_bump_dev_on_enable) {
            (void)kms_dp_sink_begin_obs(mock_bump_dev_on_enable, mock_bump_dpy_on_enable);
            mock_bump_dev_on_enable = NULL;
        }
        return mock_enable_rc;
    }
    if (cmd == NV0073_CMD_SPECIFIC_SET_HDMI_FRL_CFG)
        return mock_frl_rc;
    return 0U;
}

/* Stubs for DP-only paths inside kms_validate_mode_locked (never called for HDMI). */
static bool nvdisp_fourcc_is_10bpc(u32 fmt) { return fmt == 0x30335241U; /* AR30 */ }
static bool ca_use_rgb8(const struct nv_rs_kms_device *d, u32 dpy, u32 ct) {
    (void)d; (void)dpy; (void)ct; return false;
}
static u32 kms_query_or_protocol_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 ct, u64 hz) {
    (void)d; (void)dpy; (void)ct; (void)hz; assert(0); return 0U;
}
static bool kms_query_dp_caps_gsp(struct nv_rs_kms_device *d, u32 s, u8 *c, u32 *l) {
    (void)d; (void)s; (void)c; (void)l; assert(0); return false;
}
static u64 kms_dp14_uncomp_cap_bps_margin(u32 bw, u32 l) { (void)bw; (void)l; assert(0); return 0ULL; }
static u64 kms_dp14_uncomp_cap_mbps(u32 bw, u32 l) { (void)bw; (void)l; assert(0); return 0ULL; }
static bool kms_dp_select_sst_rate(const u8 *a, u32 b, bool c, bool d, u32 e, u32 f,
                                   const struct nv_rs_kms_mode_timings *m, u64 p, u64 r, bool b10,
                                   u32 *x1, u32 *x2, u32 *x3, u32 *x4, u32 *x5, int *rc) {
    (void)a; (void)b; (void)c; (void)d; (void)e; (void)f; (void)m; (void)p; (void)r; (void)b10;
    (void)x1; (void)x2; (void)x3; (void)x4; (void)x5; (void)rc; assert(0); return false;
}
static bool kms_dp2x_uhbr_has_rate(u32 m, u32 l, u64 r) { (void)m; (void)l; (void)r; assert(0); return false; }
static int nv_rs_modeset_plan_dp_dsc(const u8 *a, u32 b, const u8 *c, u32 d,
                                     const struct nv_rs_dp_dsc_mode *m, struct nv_rs_dp_dsc_plan *p) {
    (void)a; (void)b; (void)c; (void)d; (void)m; (void)p; assert(0); return -EINVAL;
}
static void kms_dp_sink_load(struct nv_rs_kms_device *dev, u32 dpy_id, struct nv_rs_kms_dp_sink *out) {
    (void)dev; (void)dpy_id; memset(out, 0, sizeof(*out));
}

static void kms_hdmi_sink_load(struct nv_rs_kms_device *dev, u32 dpy_id,
                               struct nv_rs_kms_hdmi_sink *out);
static bool kms_hdmi_sink_load_current(struct nv_rs_kms_device *dev, u32 dpy_id,
                                       struct nv_rs_kms_hdmi_sink *out, u32 *out_gen);
static bool kms_hdmi_obs_gen_matches(struct nv_rs_kms_device *dev, u32 dpy_id,
                                     u32 expected_gen);
static bool kms_set_hdmi_sink_caps_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
                                       const struct nv_rs_kms_hdmi_sink *sink);
"""

TEST_MAIN = r"""
static void finalize_edid_block(u8 *blk)
{
    u8 sum = 0U;
    for (u32 i = 0U; i < 127U; i++)
        sum = (u8)(sum + blk[i]);
    blk[127] = (u8)(0U - sum);
}

static void init_base_edid(u8 *edid, u8 ext_count)
{
    static const u8 magic[8] = { 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00 };
    memset(edid, 0, (1U + ext_count) * 128U);
    memcpy(edid, magic, sizeof(magic));
    edid[0x12] = 1U;
    edid[0x13] = 3U;
    edid[0x7e] = ext_count;
    finalize_edid_block(edid);
}

static void write_cta_hf_vsdb(u8 *ext, u8 version, u8 max_tmds_5mhz,
                              u8 flags5, u8 flags6, bool with_dsc, u8 dsc_byte)
{
    u8 pos = 4U;
    memset(ext, 0, 128U);
    ext[0] = 0x02U; /* CTA-861 */
    ext[1] = 0x03U; /* rev 3 */
    /* Place an HDMI 1.4 VSDB first so the parser must walk past earlier blocks. */
    ext[pos++] = (3U << 5) | 5U;
    ext[pos++] = 0x03U; ext[pos++] = 0x0cU; ext[pos++] = 0x00U;
    ext[pos++] = 0x10U; ext[pos++] = 0x00U;
    /* HF-VSDB (OUI 0xC45DD8). */
    u8 db_len = with_dsc ? 11U : 7U;
    ext[pos++] = (u8)((3U << 5) | db_len);
    ext[pos++] = 0xd8U; ext[pos++] = 0x5dU; ext[pos++] = 0xc4U;
    ext[pos++] = version;
    ext[pos++] = max_tmds_5mhz;
    ext[pos++] = flags5;
    ext[pos++] = flags6;
    if (with_dsc) {
        ext[pos++] = 0x00U; /* byte 8 */
        ext[pos++] = 0x00U; /* byte 9 */
        ext[pos++] = 0x00U; /* byte 10 */
        ext[pos++] = dsc_byte; /* byte 11: bit 7 = DSC_1p2 */
    }
    ext[2] = pos;
    finalize_edid_block(ext);
}

static void write_cta_hf_scdb(u8 *ext, u8 max_tmds_5mhz, u8 flags5, u8 flags6)
{
    u8 pos = 4U;
    memset(ext, 0, 128U);
    ext[0] = 0x02U;
    ext[1] = 0x03U;
    /* CTA-861-G extended tag 0x79 (HF-SCDB): ext tag + 2 reserved bytes + SCDS v1. */
    ext[pos++] = (7U << 5) | 7U;
    ext[pos++] = 0x79U;
    ext[pos++] = 0x00U; /* reserved */
    ext[pos++] = 0x00U; /* reserved */
    ext[pos++] = 0x01U; /* version 1 */
    ext[pos++] = max_tmds_5mhz;
    ext[pos++] = flags5;
    ext[pos++] = flags6;
    ext[2] = pos;
    finalize_edid_block(ext);
}

static void write_malformed_short_hf_scdb(u8 *ext, u8 max_tmds_5mhz, u8 flags5, u8 flags6)
{
    u8 pos = 4U;
    memset(ext, 0, 128U);
    ext[0] = 0x02U;
    ext[1] = 0x03U;
    /* Invalid 5-byte HF-SCDB omitting the two reserved bytes after 0x79. */
    ext[pos++] = (7U << 5) | 5U;
    ext[pos++] = 0x79U;
    ext[pos++] = 0x01U;
    ext[pos++] = max_tmds_5mhz;
    ext[pos++] = flags5;
    ext[pos++] = flags6;
    ext[2] = pos;
    finalize_edid_block(ext);
}

int main(void)
{
    struct nv_rs_kms_hdmi_sink sink;
    struct nv_rs_kms_device dev;
    struct nv_rs_kms_mode_timings m_1080p = { .pixel_clock_khz = 148500U, .hdisplay = 1920U, .vdisplay = 1080U };
    struct nv_rs_kms_mode_timings m_4k30  = { .pixel_clock_khz = 297000U, .hdisplay = 3840U, .vdisplay = 2160U };
    struct nv_rs_kms_mode_timings m_4k60  = { .pixel_clock_khz = 594000U, .hdisplay = 3840U, .vdisplay = 2160U };
    struct nv_rs_kms_mode_timings m_4k120 = { .pixel_clock_khz = 1188000U, .hdisplay = 3840U, .vdisplay = 2160U };
    struct nv_rs_kms_mode_timings m_over  = { .pixel_clock_khz = 1800000U, .hdisplay = 7680U, .vdisplay = 4320U };
    u8 edid[256];
    bool out_10bpc = false;

    /* 1. HDMI 1.4 EDID (no HF-VSDB): caps == 0, <=340 MHz allowed, >340 MHz rejected. */
    init_base_edid(edid, 0U);
    assert(kms_parse_hdmi_sink_caps_from_edid(edid, 128U, &sink));
    assert(sink.probed && sink.edid_valid && !sink.scdc_present && sink.max_tmds_mhz == 0U);
    assert(kms_pack_hdmi_sink_caps(&sink, true) == 0U);
    assert(kms_hdmi_mode_allowed(&sink, 0xc67dU, 148500000ULL));
    assert(kms_hdmi_mode_allowed(&sink, 0xc67dU, 340000000ULL));
    assert(!kms_hdmi_mode_allowed(&sink, 0xc67dU, 340000001ULL));
    assert(!kms_hdmi_mode_allowed(&sink, 0xc67dU, 594000000ULL));

    /* 2. HDMI 2.0 HF-VSDB (600 MHz, SCDC_Present=1, LTE_340=0): caps == 0x05. */
    init_base_edid(edid, 1U);
    write_cta_hf_vsdb(edid + 128, 1U, 120U, 0x80U, 0x00U, false, 0U);
    assert(kms_parse_hdmi_sink_caps_from_edid(edid, 256U, &sink));
    assert(sink.edid_valid && sink.scdc_present && !sink.lte_340_scrambling);
    assert(sink.max_tmds_mhz == 600U && sink.max_frl_rate == 0U && !sink.dsc_1p2);
    assert(kms_pack_hdmi_sink_caps(&sink, false) == 0x05U);
    assert(kms_pack_hdmi_sink_caps(&sink, true) == 0x05U);
    assert(kms_hdmi_mode_allowed(&sink, 0xc57dU, 594000000ULL));
    assert(!kms_hdmi_mode_allowed(&sink, 0xc67dU, 600000001ULL));

    /* 3. HDMI 2.0 sink with Max_TMDS=450 MHz + SCDC + LTE_340: caps == 0x07, caps clock at 450 MHz. */
    write_cta_hf_vsdb(edid + 128, 1U, 90U, 0x88U, 0x00U, false, 0U);
    assert(kms_parse_hdmi_sink_caps_from_edid(edid, 256U, &sink));
    assert(kms_pack_hdmi_sink_caps(&sink, false) == 0x07U);
    assert(kms_hdmi_mode_allowed(&sink, 0xc67dU, 450000000ULL));
    assert(!kms_hdmi_mode_allowed(&sink, 0xc67dU, 594000000ULL));

    /* 4. Missing SCDC_Present rejects >340 MHz scrambling even if Max_TMDS_Character_Rate != 0. */
    write_cta_hf_vsdb(edid + 128, 1U, 120U, 0x00U, 0x00U, false, 0U);
    assert(kms_parse_hdmi_sink_caps_from_edid(edid, 256U, &sink));
    assert(kms_pack_hdmi_sink_caps(&sink, false) == 0x01U);
    assert(!kms_hdmi_mode_allowed(&sink, 0xc67dU, 594000000ULL));

    /* 5. HDMI 2.1 HF-VSDB (600 MHz, SCDC, Max_FRL_Rate=5 (40G), DSC_1p2=1):
     *    Turing (no FRL) strips FRL/DSC bits -> 0x05 and rejects >600 MHz;
     *    Ampere+ (FRL) packs 0x05 | (5<<3) | 0x40 | 0x80 = 0xed and allows 4K120 (1188 MHz). */
    write_cta_hf_vsdb(edid + 128, 1U, 120U, 0x80U, 0x50U, true, 0x80U);
    assert(kms_parse_hdmi_sink_caps_from_edid(edid, 256U, &sink));
    assert(sink.max_frl_rate == 5U && sink.dsc_1p2);
    assert(kms_pack_hdmi_sink_caps(&sink, false) == 0x05U);
    assert(kms_pack_hdmi_sink_caps(&sink, true) == (0x05U | (5U << 3) | 0x40U | 0x80U));
    assert(!kms_hdmi_mode_allowed(&sink, 0xc57dU, 1188000000ULL));
    assert(kms_hdmi_mode_allowed(&sink, 0xc67dU, 1188000000ULL));
    assert(kms_hdmi_mode_allowed(&sink, 0xc67dU, 1480000000ULL));
    assert(!kms_hdmi_mode_allowed(&sink, 0xc67dU, 1480000001ULL)); /* needs rate 6, sink max is 5 */

    /* 6. CTA-861-G HF-SCDB (extended tag 0x79 + 2 reserved bytes + SCDS v1) decodes
     *    identically, malformed 5-byte blocks omitting reserved bytes are ignored, and
     *    reserved FRL >= 7 clamps to 0. */
    write_cta_hf_scdb(edid + 128, 120U, 0x80U, 0x40U);
    assert(kms_parse_hdmi_sink_caps_from_edid(edid, 256U, &sink));
    assert(sink.scdc_present && sink.max_tmds_mhz == 600U && sink.max_frl_rate == 4U);
    write_malformed_short_hf_scdb(edid + 128, 120U, 0x80U, 0x40U);
    assert(kms_parse_hdmi_sink_caps_from_edid(edid, 256U, &sink));
    assert(sink.edid_valid && !sink.scdc_present && sink.max_tmds_mhz == 0U && sink.max_frl_rate == 0U);
    write_cta_hf_scdb(edid + 128, 120U, 0x80U, 0x70U); /* reserved rate 7 */
    assert(kms_parse_hdmi_sink_caps_from_edid(edid, 256U, &sink));
    assert(sink.max_frl_rate == 0U);

    /* 7. Bad base checksum, bad extension checksum, and wrong HF-VSDB version are handled safely. */
    write_cta_hf_vsdb(edid + 128, 2U, 120U, 0x80U, 0x00U, false, 0U); /* version 2 != 1 */
    assert(kms_parse_hdmi_sink_caps_from_edid(edid, 256U, &sink));
    assert(sink.edid_valid && !sink.scdc_present && sink.max_tmds_mhz == 0U);
    write_cta_hf_vsdb(edid + 128, 1U, 120U, 0x80U, 0x00U, false, 0U);
    edid[255] ^= 0x01U; /* corrupt ext checksum */
    assert(kms_parse_hdmi_sink_caps_from_edid(edid, 256U, &sink));
    assert(sink.edid_valid && !sink.scdc_present);
    edid[127] ^= 0x01U; /* corrupt base checksum */
    assert(!kms_parse_hdmi_sink_caps_from_edid(edid, 256U, &sink));
    assert(sink.probed && !sink.edid_valid);
    assert(kms_hdmi_mode_allowed(&sink, 0xc67dU, 340000000ULL));
    assert(!kms_hdmi_mode_allowed(&sink, 0xc67dU, 340000001ULL));

    /* 8. End-to-end device probe, stale generation rejection, 10bpc->8bpc downgrade,
     *    SET_HDMI_SINK_CAPS before SET_HDMI_ENABLE, and disconnect reset to caps=0. */
    memset(&dev, 0, sizeof(dev));
    dev.h_client = 0xc1d00000U;
    dev.rm_disp_ready = true;
    dev.has_physical_connectors = true;
    dev.hdmi_dpy_mask = 0x2000U;
    dev.caps.is_gsp_rm = true;
    dev.caps.core_channel_class = 0xc67dU;
    dev.caps.max_sors = 4U;

    /* Probe HDMI 2.0 600 MHz sink on dpy 0x2000. */
    init_base_edid(mock_edid, 1U);
    write_cta_hf_vsdb(mock_edid + 128, 1U, 120U, 0x80U, 0x00U, false, 0U);
    mock_edid_len = 256U;
    mock_edid_rc = 0U;
    rm_log_n = 0U;
    u32 gen1 = kms_dp_sink_begin_obs(&dev, 0x2000U);
    kms_hdmi_refresh_sink_caps_gsp(&dev, 0x2000U, true, gen1);
    assert(rm_log_n == 1U);
    assert(rm_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS);
    assert(rm_log[0].dpy_id == 0x2000U && rm_log[0].arg == 0x05U && rm_log[0].size == 12U);

    /* Stale observation (gen1 after a newer gen2 bump) is dropped without sending RM control. */
    u32 gen2 = kms_dp_sink_begin_obs(&dev, 0x2000U);
    kms_hdmi_refresh_sink_caps_gsp(&dev, 0x2000U, false, gen1);
    assert(rm_log_n == 1U);

    /* While gen2 is still pending (dp_sink_gen != hdmi_sink_gen), precheck and
     * kms_enable_hdmi_gsp both return -EBUSY (retryable by DRM) before RM calls. */
    bool aux_held = false;
    rm_log_n = 0U;
    assert(kms_hdmi_precheck_gsp(&dev, 0x2000U, 594000000ULL) == -EBUSY);
    assert(kms_enable_hdmi_gsp(&dev, 0x2000U, true, 594000000ULL, &aux_held) == -EBUSY);
    assert(!aux_held && !kms_dp_aux_mutex(&dev, 0x2000U)->held);
    assert(rm_log_n == 0U);
    /* Complete gen2 refresh so hdmi_sink_gen catches up to dp_sink_gen. */
    kms_hdmi_refresh_sink_caps_gsp(&dev, 0x2000U, true, gen2);
    assert(rm_log_n == 1U && rm_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS && rm_log[0].arg == 0x05U);

    /* Validate modes against the HDMI 2.0 sink:
     * - 4K60 8bpc (594 MHz) passes.
     * - 4K60 10bpc (AR30 -> 742.5 MHz > 600 MHz, no FRL) downgrades cleanly to 8bpc!
     * - 4K120 8bpc (1188 MHz) fails.
     * - Stock 580.178.04 hdmiTmds10BpcMaxPClkMHz = 324 MHz on Ampere+ (C6..CC), 0 on C5/C3:
     *   324 MHz AR30 stays 10bpc on Ampere+, 325 MHz AR30 downgrades to 8bpc on C6..CC,
     *   Turing (C57D) / Volta (C37D) keep 10bpc at 325/400 MHz, and FRL (>600 MHz) stays 10bpc. */
    out_10bpc = true;
    assert(kms_validate_output_bpc_locked(&dev, 0x2000U, NV_RS_KMS_CONN_HDMI, 0U,
                                          &m_4k60, 0x34325241U /* AR24 */, &out_10bpc) == 0);
    assert(!out_10bpc);
    out_10bpc = true;
    assert(kms_validate_output_bpc_locked(&dev, 0x2000U, NV_RS_KMS_CONN_HDMI, 0U,
                                          &m_4k60, 0x30335241U /* AR30 */, &out_10bpc) == 0);
    assert(!out_10bpc); /* downgraded from 10bpc to 8bpc */
    assert(kms_validate_output_bpc_locked(&dev, 0x2000U, NV_RS_KMS_CONN_HDMI, 0U,
                                          &m_4k120, 0x34325241U, &out_10bpc) == -EINVAL);
    {
        static const u32 ampere_plus_cores[] = {
            0xc67dU, 0xc77dU, 0xc97dU, 0xca7dU, 0xcb7dU, 0xcc7dU
        };
        static const u32 pre_ampere_cores[] = { 0xc37dU, 0xc57dU };
        struct nv_rs_kms_mode_timings m_324 = { .pixel_clock_khz = 324000U, .hdisplay = 2560U, .vdisplay = 1440U };
        struct nv_rs_kms_mode_timings m_325 = { .pixel_clock_khz = 325000U, .hdisplay = 2560U, .vdisplay = 1440U };
        struct nv_rs_kms_mode_timings m_400 = { .pixel_clock_khz = 400000U, .hdisplay = 3440U, .vdisplay = 1440U };
        u32 saved_class = dev.caps.core_channel_class;
        size_t i;

        for (i = 0; i < sizeof(ampere_plus_cores) / sizeof(ampere_plus_cores[0]); i++) {
            u32 cls = ampere_plus_cores[i];
            assert(kms_hdmi_tmds_10bpc_max_pclk_hz(cls) == 324000000ULL);
            assert(kms_hdmi_tmds_10bpc_allowed(cls, 324000000ULL, 405000000ULL));
            assert(!kms_hdmi_tmds_10bpc_allowed(cls, 324001000ULL, 405001250ULL));
            assert(!kms_hdmi_tmds_10bpc_allowed(cls, 325000000ULL, 406250000ULL));
            assert(!kms_hdmi_tmds_10bpc_allowed(cls, 480000000ULL, 600000000ULL));
            assert(kms_hdmi_tmds_10bpc_allowed(cls, 481000000ULL, 601250000ULL)); /* FRL */

            dev.caps.core_channel_class = cls;
            out_10bpc = false;
            assert(kms_validate_output_bpc_locked(&dev, 0x2000U, NV_RS_KMS_CONN_HDMI, 0U,
                                                  &m_324, 0x30335241U /* AR30 */, &out_10bpc) == 0);
            assert(out_10bpc);
            out_10bpc = true;
            assert(kms_validate_output_bpc_locked(&dev, 0x2000U, NV_RS_KMS_CONN_HDMI, 0U,
                                                  &m_325, 0x30335241U /* AR30 */, &out_10bpc) == 0);
            assert(!out_10bpc); /* >324 MHz TMDS 10bpc downgrades to 8bpc */
            out_10bpc = true;
            assert(kms_validate_output_bpc_locked(&dev, 0x2000U, NV_RS_KMS_CONN_HDMI, 0U,
                                                  &m_325, 0x34325241U /* AR24 */, &out_10bpc) == 0);
            assert(!out_10bpc); /* 8bpc untouched */
        }
        for (i = 0; i < sizeof(pre_ampere_cores) / sizeof(pre_ampere_cores[0]); i++) {
            u32 cls = pre_ampere_cores[i];
            assert(kms_hdmi_tmds_10bpc_max_pclk_hz(cls) == 0ULL);
            assert(kms_hdmi_tmds_10bpc_allowed(cls, 400000000ULL, 500000000ULL));

            dev.caps.core_channel_class = cls;
            out_10bpc = false;
            assert(kms_validate_output_bpc_locked(&dev, 0x2000U, NV_RS_KMS_CONN_HDMI, 0U,
                                                  &m_325, 0x30335241U /* AR30 */, &out_10bpc) == 0);
            assert(out_10bpc);
            out_10bpc = false;
            assert(kms_validate_output_bpc_locked(&dev, 0x2000U, NV_RS_KMS_CONN_HDMI, 0U,
                                                  &m_400, 0x30335241U /* AR30 */, &out_10bpc) == 0);
            assert(out_10bpc);
        }
        /* Unprobed sink on Ampere+ still enforces the 324 MHz GPU core limit for 10bpc TMDS. */
        dev.caps.core_channel_class = 0xc67dU;
        out_10bpc = true;
        assert(kms_validate_output_bpc_locked(&dev, 0x4000U, NV_RS_KMS_CONN_HDMI, 0U,
                                              &m_325, 0x30335241U /* AR30 */, &out_10bpc) == 0);
        assert(!out_10bpc);
        /* HDMI 2.1 FRL sink: 4K60 10bpc (594 MHz -> 742.5 MHz FRL > 600 MHz) stays 10bpc,
         * while 325 MHz 10bpc (406.25 MHz <= 600 MHz TMDS) still downgrades to 8bpc. */
        write_cta_hf_vsdb(mock_edid + 128, 1U, 120U, 0x80U, 0x50U, true, 0x80U);
        u32 gen_frl = kms_dp_sink_begin_obs(&dev, 0x2000U);
        kms_hdmi_refresh_sink_caps_gsp(&dev, 0x2000U, true, gen_frl);
        out_10bpc = false;
        assert(kms_validate_output_bpc_locked(&dev, 0x2000U, NV_RS_KMS_CONN_HDMI, 0U,
                                              &m_4k60, 0x30335241U /* AR30 */, &out_10bpc) == 0);
        assert(out_10bpc);
        out_10bpc = true;
        assert(kms_validate_output_bpc_locked(&dev, 0x2000U, NV_RS_KMS_CONN_HDMI, 0U,
                                              &m_325, 0x30335241U /* AR30 */, &out_10bpc) == 0);
        assert(!out_10bpc);
        /* Restore HDMI 2.0 600 MHz EDID for subsequent tests. */
        write_cta_hf_vsdb(mock_edid + 128, 1U, 120U, 0x80U, 0x00U, false, 0U);
        u32 gen_restore = kms_dp_sink_begin_obs(&dev, 0x2000U);
        kms_hdmi_refresh_sink_caps_gsp(&dev, 0x2000U, true, gen_restore);
        dev.caps.core_channel_class = saved_class;
    }

    /* kms_enable_hdmi_gsp(..., true, tmds_hz, &aux_held) revalidates against the current
     * sink snapshot, sends SET_HDMI_SINK_CAPS before SET_HDMI_ENABLE, and keeps AUX held until
     * kms_hdmi_unlock_aux(); kms_enable_hdmi_gsp(..., false, 0, NULL) sends only DISABLE. */
    rm_log_n = 0U;
    assert(kms_enable_hdmi_gsp(&dev, 0x2000U, true, 594000000ULL, &aux_held) == 0);
    assert(aux_held && kms_dp_aux_mutex(&dev, 0x2000U)->held);
    kms_hdmi_unlock_aux(&dev, 0x2000U);
    assert(!kms_dp_aux_mutex(&dev, 0x2000U)->held);
    assert(rm_log_n == 2U);
    assert(rm_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS && rm_log[0].arg == 0x05U);
    assert(rm_log[1].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE && rm_log[1].arg == 1U);
    assert(kms_enable_hdmi_gsp(&dev, 0x2000U, false, 0ULL, NULL) == 0);
    assert(!kms_dp_aux_mutex(&dev, 0x2000U)->held);
    assert(rm_log_n == 3U);
    assert(rm_log[2].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE && rm_log[2].arg == 0U);

    /* If SET_HDMI_SINK_CAPS fails in RM for >340 MHz scrambling/FRL, both precheck and
     * kms_enable_hdmi_gsp return -EIO without SET_HDMI_ENABLE. For <=340 MHz HDMI 1.4 modes
     * (no scrambling needed), refusal logs and does not veto. */
    rm_log_n = 0U;
    mock_caps_rc = 0x56U;
    assert(kms_hdmi_precheck_gsp(&dev, 0x2000U, 594000000ULL) == -EIO);
    assert(rm_log_n == 1U && rm_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS);
    rm_log_n = 0U;
    assert(kms_enable_hdmi_gsp(&dev, 0x2000U, true, 594000000ULL, &aux_held) == -EIO);
    assert(!aux_held && !kms_dp_aux_mutex(&dev, 0x2000U)->held);
    assert(rm_log_n == 1U && rm_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS);
    rm_log_n = 0U;
    assert(kms_hdmi_precheck_gsp(&dev, 0x2000U, 148500000ULL) == 0);
    assert(kms_enable_hdmi_gsp(&dev, 0x2000U, true, 148500000ULL, NULL) == 0);
    assert(!kms_dp_aux_mutex(&dev, 0x2000U)->held);
    assert(rm_log_n == 3U && rm_log[2].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE);
    mock_caps_rc = 0U;

    /* If a hotplug bumps dp_sink_gen DURING SET_HDMI_ENABLE, kms_enable_hdmi_gsp
     * returns -EBUSY, unlocks AUX, and rolls back RM state via SET_HDMI_ENABLE(0). */
    rm_log_n = 0U;
    mock_bump_dev_on_enable = &dev;
    mock_bump_dpy_on_enable = 0x2000U;
    assert(kms_enable_hdmi_gsp(&dev, 0x2000U, true, 594000000ULL, &aux_held) == -EBUSY);
    assert(!aux_held && !kms_dp_aux_mutex(&dev, 0x2000U)->held);
    assert(dev.hdmi_pending_disable_mask == 0U);
    assert(rm_log_n == 3U);
    assert(rm_log[1].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE && rm_log[1].arg == 1U);
    assert(rm_log[2].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE && rm_log[2].arg == 0U);
    /* Complete the hotplug refresh that arrived during enable so subsequent tests have a settled gen. */
    u32 settled_gen = kms_dp_sink_begin_obs(&dev, 0x2000U);
    kms_hdmi_refresh_sink_caps_gsp(&dev, 0x2000U, true, settled_gen);

    /* If rollback SET_HDMI_ENABLE(0) itself fails, the failure is logged, tracked in
     * hdmi_pending_disable_mask, and drained once RM accepts the retry. */
    rm_log_n = 0U;
    fail_logs = 0U;
    mock_disable_rc = 0x56U;
    mock_bump_dev_on_enable = &dev;
    mock_bump_dpy_on_enable = 0x2000U;
    assert(kms_enable_hdmi_gsp(&dev, 0x2000U, true, 594000000ULL, &aux_held) == -EBUSY);
    assert(!aux_held && !kms_dp_aux_mutex(&dev, 0x2000U)->held);
    assert(dev.hdmi_pending_disable_mask == 0x2000U);
    assert(rm_log_n == 3U && rm_log[2].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE && rm_log[2].arg == 0U);
    assert(fail_logs >= 2U);
    assert(!kms_hdmi_drain_pending_disable(&dev, 0U));
    assert(dev.hdmi_pending_disable_mask == 0x2000U);
    mock_disable_rc = 0U;
    assert(kms_hdmi_drain_pending_disable(&dev, 0U));
    assert(dev.hdmi_pending_disable_mask == 0U);
    settled_gen = kms_dp_sink_begin_obs(&dev, 0x2000U);
    kms_hdmi_refresh_sink_caps_gsp(&dev, 0x2000U, true, settled_gen);

    /* If SET_HDMI_ENABLE fails in RM, kms_enable_hdmi_gsp returns -EIO. */
    rm_log_n = 0U;
    mock_enable_rc = 0x56U;
    assert(kms_enable_hdmi_gsp(&dev, 0x2000U, true, 594000000ULL, &aux_held) == -EIO);
    assert(!aux_held && !kms_dp_aux_mutex(&dev, 0x2000U)->held);
    assert(rm_log_n == 2U && rm_log[1].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE);
    mock_enable_rc = 0U;

    /* Short-buffer EDID read (req_len=128 < 2048) returns gen=0 without advancing dp_sink_gen,
     * so it neither overwrites cached caps nor invalidates a pending full refresh. */
    rm_log_n = 0U;
    u32 pending_full_gen = kms_dp_sink_begin_obs(&dev, 0x2000U);
    mutex_lock(kms_dp_aux_mutex(&dev, 0x2000U));
    u32 short_gen = kms_hdmi_begin_edid_obs_locked(&dev, 0x2000U, 128U);
    assert(short_gen == 0U);
    kms_hdmi_note_edid_locked(&dev, 0x2000U, mock_edid, 128U, 128U, short_gen);
    mutex_unlock(kms_dp_aux_mutex(&dev, 0x2000U));
    assert(rm_log_n == 0U);
    /* Pending full refresh started before the short read still matches dp_sink_gen and publishes. */
    kms_hdmi_refresh_sink_caps_gsp(&dev, 0x2000U, true, pending_full_gen);
    assert(rm_log_n == 1U && rm_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS && rm_log[0].arg == 0x05U);

    /* Full EDID observation sampled before a disconnect is rejected as stale after disconnect bump. */
    rm_log_n = 0U;
    mutex_lock(kms_dp_aux_mutex(&dev, 0x2000U));
    u32 full_gen = kms_hdmi_begin_edid_obs_locked(&dev, 0x2000U, 2048U);
    assert(full_gen != 0U);
    mutex_unlock(kms_dp_aux_mutex(&dev, 0x2000U));
    gen2 = kms_dp_sink_begin_obs(&dev, 0x2000U);
    mutex_lock(kms_dp_aux_mutex(&dev, 0x2000U));
    kms_hdmi_note_edid_locked(&dev, 0x2000U, mock_edid, 256U, 2048U, full_gen);
    mutex_unlock(kms_dp_aux_mutex(&dev, 0x2000U));
    assert(rm_log_n == 0U);

    /* EDID allocation failure during refresh clears previous HDMI 2.0 caps and publishes caps=0. */
    rm_log_n = 0U;
    mock_alloc_fail = true;
    kms_hdmi_refresh_sink_caps_gsp(&dev, 0x2000U, true, gen2);
    mock_alloc_fail = false;
    assert(rm_log_n == 1U);
    assert(rm_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS && rm_log[0].arg == 0U);
    assert(kms_validate_output_bpc_locked(&dev, 0x2000U, NV_RS_KMS_CONN_HDMI, 0U,
                                          &m_4k60, 0x34325241U, &out_10bpc) == -EINVAL);
    /* Enabling a previously accepted 594 MHz mode after caps dropped to 0 is rejected before RM enable. */
    rm_log_n = 0U;
    assert(kms_enable_hdmi_gsp(&dev, 0x2000U, true, 594000000ULL, &aux_held) == -EINVAL);
    assert(!aux_held && !kms_dp_aux_mutex(&dev, 0x2000U)->held);
    assert(rm_log_n == 0U);

    /* Re-probe HDMI 2.0 sink, then disconnect clears cached caps and sends SET_HDMI_SINK_CAPS(0). */
    u32 gen3 = kms_dp_sink_begin_obs(&dev, 0x2000U);
    kms_hdmi_refresh_sink_caps_gsp(&dev, 0x2000U, true, gen3);
    assert(rm_log_n == 1U && rm_log[0].arg == 0x05U);
    rm_log_n = 0U;
    u32 gen4 = kms_dp_sink_begin_obs(&dev, 0x2000U);
    kms_hdmi_refresh_sink_caps_gsp(&dev, 0x2000U, false, gen4);
    assert(rm_log_n == 1U);
    assert(rm_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS && rm_log[0].arg == 0U);
    assert(kms_validate_output_bpc_locked(&dev, 0x2000U, NV_RS_KMS_CONN_HDMI, 0U,
                                          &m_4k60, 0x34325241U, &out_10bpc) == -EINVAL);
    assert(kms_validate_output_bpc_locked(&dev, 0x2000U, NV_RS_KMS_CONN_HDMI, 0U,
                                          &m_1080p, 0x34325241U, &out_10bpc) == 0);
    /* 4K30 10bpc (371.25 MHz > 340 MHz) downgrades to 8bpc (297 MHz <= 340 MHz). */
    out_10bpc = true;
    assert(kms_validate_output_bpc_locked(&dev, 0x2000U, NV_RS_KMS_CONN_HDMI, 0U,
                                          &m_4k30, 0x30335241U, &out_10bpc) == 0);
    assert(!out_10bpc);

    /* FRL training refuses clocks exceeding 48 Gbps (>1780 MHz) instead of clamping. */
    rm_log_n = 0U;
    assert(!kms_train_hdmi_frl_gsp(&dev, 0x2000U, (u64)m_over.pixel_clock_khz * 1000ULL));
    assert(rm_log_n == 0U);
    assert(kms_train_hdmi_frl_gsp(&dev, 0x2000U, (u64)m_4k120.pixel_clock_khz * 1000ULL));
    assert(rm_log_n == 1U && rm_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_FRL_CFG && rm_log[0].arg == 5U);

    /* Pre-GSP (is_gsp_rm == false) never emits SET_HDMI_SINK_CAPS. */
    dev.caps.is_gsp_rm = false;
    rm_log_n = 0U;
    assert(kms_enable_hdmi_gsp(&dev, 0x2000U, true, 148500000ULL, &aux_held) == 0);
    assert(!aux_held && !kms_dp_aux_mutex(&dev, 0x2000U)->held);
    assert(rm_log_n == 1U && rm_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE);

    return 0;
}
"""


COMMIT_HARNESS_HEADER = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int32_t s32;

#include "dp_sink_caps.h"
#include "hdmi_sink_caps.h"

#define GFP_KERNEL 0
#define U32_MAX 0xffffffffU
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define BIT(n) (1U << (n))
#define is_power_of_2(x) ((x) != 0U && (((x) & ((x) - 1U)) == 0U))
#define __ffs(x) ((u32)__builtin_ctz(x))
#define min_t(t, a, b) ((t)(a) < (t)(b) ? (t)(a) : (t)(b))
#define __iomem
#define msleep(ms) do { (void)(ms); } while (0)
#define pr_info(...) do {} while (0)
#define pr_warn(...) do {} while (0)
#define pr_warn_ratelimited(...) do {} while (0)
static inline u64 div_u64(u64 n, u32 d) { return n / d; }
static inline u32 readl(const volatile void *addr) { return *(const volatile u32 *)addr; }

#define NV_RS_KMS_MAX_HEADS 4U
#define NV_RS_KMS_ELD_MAX_BYTES 96U
#define NV_KMS_H_DISP_COMMON 0x00080003U
#define NV_RS_KMS_CONN_UNKNOWN 0U
#define NV_RS_KMS_CONN_DP   1U
#define NV_RS_KMS_CONN_HDMI 2U
#define NV_RS_KMS_CONN_EDP  3U
#define NV_RS_KMS_CONN_DVI  4U
#define NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE           0x00730273U
#define NV0073_CMD_SPECIFIC_SET_HDMI_AUDIO_MUTESTREAM 0x00730275U
#define NV0073_CMD_SPECIFIC_OR_GET_INFO               0x0073028bU
#define NV0073_CMD_SPECIFIC_SET_HDMI_FRL_CFG          0x0073029aU
#define NV0073_CMD_DFP_SET_ELD_AUDIO_CAPS             0x00731144U
#define NV0073_CMD_DFP_SET_AUDIO_ENABLE               0x00731150U
#define NV0073_CMD_DP_SET_AUDIO_MUTESTREAM            0x00731359U
#define NV_KMS_AUDIO_CLEANUP_ELD        (1U << 0)
#define NV_KMS_AUDIO_CLEANUP_MUTE       (1U << 1)
#define NV_KMS_AUDIO_CLEANUP_DP_DISABLE (1U << 2)

#define NVDISP_SOR_NONE 0xffffffffU
#define NVDISP_SOR_PROTO_SINGLE_TMDS_A 0x1U
#define NVDISP_SOR_PROTO_SINGLE_TMDS_B 0x2U
#define NVDISP_SOR_PROTO_DUAL_TMDS 0x5U
#define NVDISP_SOR_PROTO_DP_A 0x8U
#define NVDISP_SOR_PROTO_DP_B 0x9U
#define NVDISP_SOR_PROTO_HDMI_FRL 0xcU
#define NVDISP_CORE_HEAD_BASE 0x2000U
#define NVDISP_CORE_HEAD_STRIDE 0x400U
#define NV_UDISP_CHANNEL_STRIDE 0x1000U
#define NVDISP_WIN_COMMIT_BYTES 256U
#define NVDISP_CORE_UPDATE 0x0200U
#define NVDISP_CORE_SOR_SET_CTRL_BASE 0x0300U
#define NVDISP_CORE_WIN_SET_CTRL_BASE 0x1000U
#define NVDISP_CORE_WIN_FMT_BOUNDS_OFF 0x04U
#define NVDISP_CORE_WIN_MAX_SCALE_OFF 0x08U
#define NVDISP_CORE_WIN_USAGE_BOUNDS_OFF 0x0cU
#define NVDISP_SCALE_FACTOR_1X_XY 0x00100010U
#define NVDISP_HEAD_SET_CONTROL 0x0000U
#define NVDISP_HEAD_SET_CONTROL_OR 0x0004U
#define NVDISP_HEAD_SET_OUTPUT_SCALER 0x0008U
#define NVDISP_HEAD_SET_PCLK_CFG 0x000cU
#define NVDISP_HEAD_SET_DISPLAY_ID0 0x0010U
#define NVDISP_HEAD_SET_PCLK_FREQ 0x0014U
#define NVDISP_HEAD_SET_PCLK_FREQ_HI 0x0018U
#define NVDISP_HEAD_SET_PCLK_MAX 0x001cU
#define NVDISP_HEAD_SET_PCLK_MAX_HI 0x0020U
#define NVDISP_HEAD_SET_MAX_OUT_SCALE 0x0024U
#define NVDISP_HEAD_SET_USAGE_BOUNDS 0x0028U
#define NVDISP_HEAD_SET_RASTER_SIZE 0x002cU
#define NVDISP_HEAD_SET_RASTER_SYNC 0x0030U
#define NVDISP_HEAD_SET_RASTER_BLK_END 0x0034U
#define NVDISP_HEAD_SET_RASTER_BLK_ST 0x0038U
#define NVDISP_HEAD_SET_MIN_FRAME_IDLE 0x003cU
#define NVDISP_HEAD_SET_HBLANK_DELAY 0x0040U
#define NVDISP_HEAD_SET_VP_POINT_IN 0x0044U
#define NVDISP_HEAD_SET_VP_SIZE_IN 0x0048U
#define NVDISP_HEAD_SET_VP_OUT_ADJUST 0x004cU
#define NVDISP_HEAD_SET_VP_SIZE_OUT 0x0050U
#define NVDISP_HEAD_SET_CTRL_CURSOR 0x0054U
#define NVDISP_WIN_SET_SIZE 0x0100U
#define NVDISP_WIN_SET_STORAGE 0x0104U
#define NVDISP_WIN_SET_PARAMS 0x0108U
#define NVDISP_WIN_SET_PLANAR_STRG0 0x010cU
#define NVDISP_WIN_SET_SURF_HI_ISO0 0x0110U
#define NVDISP_WIN_SET_SURF_LO_ISO0 0x0114U
#define NVDISP_WIN_SET_CTX_DMA_ISO0 0x0118U
#define NVDISP_WIN_SET_OFFSET_ISO0 0x011cU
#define NVDISP_WIN_SET_POINT_IN0 0x0120U
#define NVDISP_WIN_SET_CROPPED_SIZE_IN 0x0124U
#define NVDISP_WIN_SET_SIZE_OUT 0x0128U
#define NVDISP_WIN_SET_CONTROL 0x012cU
#define NVDISP_WIN_PRESENT_CTRL_IMMEDIATE 0x10U
#define NVDISP_WIN_PRESENT_CTRL_NON_TEARING 0x01U

struct mutex { bool held; };
static void mutex_lock(struct mutex *m) { assert(!m->held); m->held = true; }
static void mutex_unlock(struct mutex *m) { assert(m->held); m->held = false; }
#define lockdep_assert_held(m) assert((m)->held)
static struct mutex nv_rs_dp_sink_lock;
struct nv_rs_modeset_dma_buf { void *cpu_va; };
struct nv_rs_kms_memory {
    u64 handle_id, size, vram_offset;
    u8 block_linear, is_vidmem, has_surface_params;
    bool no_scanout;
    void *pages;
    u32 surface_layout, log2_gobs_per_block_y, pitch_in_blocks, rm_ctxdma_handle, rm_mem_handle;
};
#include "nv_rs_surface_valid.h"
struct nv_rs_kms_mode_timings {
    u32 pixel_clock_khz, hdisplay, hsync_start, hsync_end, htotal;
    u32 vdisplay, vsync_start, vsync_end, vtotal, flags;
};
struct nv_rs_dp_dsc_plan { u32 dsc_enabled, link_bw, lane_count; };
struct nv_rs_kms_head_state {
    bool hw_active, hw_detach_pending, hw_disable_cleanup_pending, hw_win_off, hw_win_off_unconfirmed;
    bool hw_dsc_enabled, hw_10bpc, hw_audio_active;
    u32 hw_dpy_id, hw_sor, hw_sor_proto, hw_fb_format, hw_cursor_w;
    u64 hw_cursor_handle_id;
    struct nv_rs_kms_mode_timings hw_mode;
    struct nv_rs_dp_dsc_plan hw_dsc_plan, pending_dsc_plan;
    u32 hw_audio_dpy_id, hw_audio_conn_type;
    u8 hw_audio_eld[NV_RS_KMS_ELD_MAX_BYTES], hw_audio_eld_len, hw_audio_max_freq;
    u32 hw_audio_cleanup_mask, hw_audio_cleanup_dpy_id, hw_audio_cleanup_conn_type;
    u32 hw_pending_cleanup_dpy_mask;
};
struct nv_rs_kms_head_commit {
    u32 head, dpy_id, connector_type, sor_index;
    u8 enable, tearing;
    struct nv_rs_kms_mode_timings mode;
    struct nv_rs_kms_memory *primary_mem, *cursor_mem;
    u64 primary_dma_addr, fb_modifier;
    u32 fb_width, fb_height, fb_pitch, fb_format, fb_offset;
    u32 src_x, src_y, src_w, src_h;
    s32 cursor_x, cursor_y;
    u32 cursor_w, cursor_h;
    u8 audio_eld[NV_RS_KMS_ELD_MAX_BYTES], audio_eld_len, audio_max_freq;
};
struct nv_rs_kms_device {
    u32 h_client, num_heads, ca_boot_dpy, ca_boot_head, ca_boot_sor;
    u32 hdmi_pending_disable_mask;
    bool hw_channels_ready, core_ch_ready, rm_disp_ready, has_physical_connectors, connector_probe_ok;
    bool win_ready[NV_RS_KMS_MAX_HEADS], cursor_ready[NV_RS_KMS_MAX_HEADS];
    struct {
        bool is_gsp_rm;
        u32 core_channel_class, window_channel_class, cursor_channel_class, max_sors;
        u32 core_user_offset, win_user_offset[NV_RS_KMS_MAX_HEADS];
        u8 generic_page_kind, page_kind_generation, sector_layout;
        void *os_device_ptr;
    } caps;
    void *disp_bar0;
    struct nv_rs_modeset_dma_buf core_pb, win_pb[NV_RS_KMS_MAX_HEADS];
    u32 core_put, win_put[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_kms_dp_sink dp_sink[32];
    struct nv_rs_kms_hdmi_sink hdmi_sink[32];
    u32 dp_sink_gen[32], hdmi_sink_gen[32];
    struct mutex conn_probe_lock, dp_aux_lock[32];
};

static u32 fail_logs;
static inline u32 kms_fail_stub(u32 st, ...) { fail_logs++; return st; }
#define kms_fail(st, fmt, ...) kms_fail_stub((u32)(st), (fmt), ##__VA_ARGS__)

struct rm_ev { u32 cmd, dpy_id, arg; bool aux_held; };
static struct rm_ev ev_log[64];
static u32 ev_n;
static u32 mock_enable_rc, mock_disable_rc, mock_frl_rc;
static struct nv_rs_kms_device *g_dev;
static u32 g_watch_dpy;
static struct nv_rs_kms_device *mock_bump_dev_on_enable;
static u32 mock_bump_dpy_on_enable;
static bool aux_held_at_kickoff, aux_held_at_core_idle, aux_held_at_packets, aux_held_at_audio_en;
static u32 kickoff_calls, core_idle_calls, packet_calls;
static u32 pb_room_fail_after;
static u32 pb_room_calls;
static u32 kms_dp_sink_begin_obs(struct nv_rs_kms_device *dev, u32 dpy_id);
static struct mutex *kms_dp_aux_mutex(struct nv_rs_kms_device *dev, u32 dpy_id);

static u32 kms_rm_control(u32 client, u32 object, u32 cmd, void *params, u32 size)
{
    u8 *p = (u8 *)params;
    u32 dpy = 0U, arg = 0U;
    (void)client; (void)object; (void)size;
    if (size >= 8U)
        memcpy(&dpy, p + 4, 4);
    if (cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE ||
        cmd == NV0073_CMD_SPECIFIC_SET_HDMI_AUDIO_MUTESTREAM ||
        cmd == NV0073_CMD_DFP_SET_AUDIO_ENABLE)
        arg = p[8];
    else if (cmd == NV0073_CMD_DFP_SET_ELD_AUDIO_CAPS)
        memcpy(&arg, p + 0x70, 4);
    else if (size >= 12U)
        memcpy(&arg, p + 8, 4);
    if (cmd == NV0073_CMD_SPECIFIC_OR_GET_INFO) {
        u32 sor_type = 2U, proto = NVDISP_SOR_PROTO_SINGLE_TMDS_A;
        memcpy(p + 0x0c, &sor_type, 4);
        memcpy(p + 0x10, &proto, 4);
        return 0U;
    }
    assert(ev_n < ARRAY_SIZE(ev_log));
    ev_log[ev_n].cmd = cmd;
    ev_log[ev_n].dpy_id = dpy;
    ev_log[ev_n].arg = arg;
    ev_log[ev_n].aux_held = g_dev && g_watch_dpy ? kms_dp_aux_mutex(g_dev, g_watch_dpy)->held : false;
    ev_n++;
    if (cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE) {
        if (p[8] == 0U)
            return mock_disable_rc;
        if (mock_bump_dev_on_enable) {
            (void)kms_dp_sink_begin_obs(mock_bump_dev_on_enable, mock_bump_dpy_on_enable);
            mock_bump_dev_on_enable = NULL;
        }
        return mock_enable_rc;
    }
    if (cmd == NV0073_CMD_SPECIFIC_SET_HDMI_FRL_CFG)
        return mock_frl_rc;
    return 0U;
}

static u32 kms_sor_protocol_for_conn(u32 ct) { (void)ct; return NVDISP_SOR_PROTO_SINGLE_TMDS_A; }
static bool nvdisp_core_is_c9_plus(const struct nv_rs_kms_device *d) { return d->caps.core_channel_class >= 0xc97dU; }
static u32 nvdisp_head_base(const struct nv_rs_kms_device *d, u32 head) { return 0x2000U + head * (nvdisp_core_is_c9_plus(d) ? 0x800U : 0x400U); }
static bool kms_audio_returns(const struct nv_rs_kms_head_state *hs, u32 dpy_id, bool audio_returns) {
    u32 cur_dpy = hs->hw_audio_active ? hs->hw_audio_dpy_id : hs->hw_audio_cleanup_dpy_id;
    return audio_returns && cur_dpy == dpy_id;
}
static bool nvdisp_fourcc_is_10bpc(u32 f) { return f == 0x30335241U; }
static u32 nvdisp_fourcc_to_hw_fmt(u32 c, u32 f) { (void)c; (void)f; return 0xcfU; }
static bool ca_use_rgb8(const struct nv_rs_kms_device *d, u32 dpy, u32 ct) { (void)d; (void)dpy; (void)ct; return false; }
static bool ca_check_route(const struct nv_rs_kms_device *d, u32 dpy, u32 h) { (void)d; (void)dpy; (void)h; return false; }
static bool ca_firmware_head(const struct nv_rs_kms_device *d, u32 h) { (void)d; (void)h; return false; }
static bool ca_dp_route_matches(u32 c, u32 h) { (void)c; (void)h; return false; }
static const bool ca_multi = false;
struct ca_boot_state { u32 sor, window, display, cursor; };
static int ca_secondary_tile(void *c, u32 h, u32 w) { (void)c; (void)h; (void)w; return 0; }
static void ca_restore_boot(struct nv_rs_kms_device *d, u32 h, const struct ca_boot_state *b) { (void)d; (void)h; (void)b; }
static void ca_independent_core_update(struct nv_rs_kms_device *d, u32 h) { (void)d; (void)h; }
static int kms_hw_quiesce_heads_for_enable(struct nv_rs_kms_device *d, u32 h, u32 dpy, bool audio_returns) {
    (void)dpy; (void)audio_returns;
    d->heads[h].hw_active = false;
    d->heads[h].hw_detach_pending = false;
    return 0;
}
static void kms_dp_clear_disconnected(struct nv_rs_kms_device *d, u32 dpy) { (void)d; (void)dpy; }
__KMS_DP_SLEEP_RESTORE_STUBS__
static u32 kms_dp_pending_dsc_mask(struct nv_rs_kms_device *d) { (void)d; return 0U; }
static bool kms_dp_teardown_dsc_gsp(struct nv_rs_kms_device *d, u32 dpy) { (void)d; (void)dpy; return true; }
static void kms_dp_update_head_cleanup(struct nv_rs_kms_head_state *hs, u32 a, u32 c) { (void)hs; (void)a; (void)c; }
static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *d, u32 a, u32 b, u32 c) { (void)d; (void)a; (void)b; (void)c; }
static bool kms_dp_drain_head_pending_mask(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, u32 dpy) { (void)d; (void)hs; (void)dpy; return true; }
static void kms_dp_record_rollback_cleanup(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, u32 dpy) { (void)d; (void)hs; (void)dpy; }
static bool nvdisp_win_resolve_src_rect(const struct nv_rs_kms_head_commit *c, u32 *xy, u32 *wh) { (void)c; *xy = 0U; *wh = 0U; return true; }
static bool kms_hw_window_usable(const struct nv_rs_kms_device *d, u32 h) { (void)d; (void)h; return false; }
static bool kms_scanout_vram_unresolved(const struct nv_rs_kms_memory *m) { (void)m; return false; }
static u32 kms_assign_sor_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 fb) { (void)d; (void)dpy; return fb; }
static bool kms_train_dp_link_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 s, u32 h, u32 p,
                                  const struct nv_rs_kms_mode_timings *m, u64 hz, bool b10,
                                  bool pdsc, struct nv_rs_dp_dsc_plan *out) {
    (void)d; (void)dpy; (void)s; (void)h; (void)p; (void)m; (void)hz; (void)b10; (void)pdsc; (void)out; return true;
}
static int kms_validate_output_bpc_locked(struct nv_rs_kms_device *d, u32 dpy, u32 ct, u32 s,
                                          const struct nv_rs_kms_mode_timings *m, u32 fmt, bool *b10) {
    (void)d; (void)dpy; (void)ct; (void)s; (void)m; (void)fmt; *b10 = false; return 0;
}
static int kms_hw_detach_head_core(struct nv_rs_kms_device *d, u32 h, bool audio_returns) { (void)d; (void)h; (void)audio_returns; return 0; }
static bool kms_hw_head_off_needed(const struct nv_rs_kms_head_state *hs) { (void)hs; return false; }
static void kms_hw_disable_window_if_needed(struct nv_rs_kms_device *d, u32 h, void *w) { (void)d; (void)h; (void)w; }
static void kms_hw_push_dsc_core(struct nv_rs_kms_device *d, u32 hb, const struct nv_rs_dp_dsc_plan *p) { (void)d; (void)hb; (void)p; }
static void kms_hw_push_cursor_core(struct nv_rs_kms_device *d, u32 hb, const struct nv_rs_kms_head_commit *c) { (void)d; (void)hb; (void)c; }
static void kms_hw_push_window_off(struct nv_rs_kms_device *d, u32 h) { (void)d; (void)h; }
static void kms_hw_kick_window_update(struct nv_rs_kms_device *d, u32 h, void *w, bool off) { (void)d; (void)h; (void)w; (void)off; }
static void kms_hw_cursor_imm_move(struct nv_rs_kms_device *d, u32 h, s32 x, s32 y) { (void)d; (void)h; (void)x; (void)y; }
static void kms_rearm_head_vblank_irq(struct nv_rs_kms_device *d, u32 h) { (void)d; (void)h; }
static bool nvdisp_pb_wait_idle(void *c, u32 put) { (void)c; (void)put; return true; }
static bool nvdisp_win_wait_off(struct nv_rs_kms_device *d, void *c) { (void)d; (void)c; return true; }
static void nvdisp_pb_push1(struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 m, u32 d) { (void)pb; (void)m; (void)d; *put += 8U; }
static bool nvdisp_pb_make_room(void *c, struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 n) {
    (void)c; (void)pb; (void)put; (void)n;
    pb_room_calls++;
    if (pb_room_fail_after != 0U && pb_room_calls >= pb_room_fail_after)
        return false;
    return true;
}
static void nvdisp_pb_kickoff(void *c, u32 put) {
    (void)c; (void)put;
    kickoff_calls++;
    aux_held_at_kickoff = g_dev && g_watch_dpy ? kms_dp_aux_mutex(g_dev, g_watch_dpy)->held : false;
}
static bool kms_wait_core_idle_gsp(struct nv_rs_kms_device *d) {
    (void)d;
    core_idle_calls++;
    aux_held_at_core_idle = g_dev && g_watch_dpy ? kms_dp_aux_mutex(g_dev, g_watch_dpy)->held : false;
    return true;
}
static void kms_send_hdmi_packets_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 h) {
    (void)d; (void)dpy; (void)h;
    packet_calls++;
    aux_held_at_packets = g_dev && g_watch_dpy ? kms_dp_aux_mutex(g_dev, g_watch_dpy)->held : false;
}
static void *kms_hda_sibling_get(struct nv_rs_kms_device *d) { (void)d; return NULL; }
struct device { int dummy; };
struct pci_dev { struct device dev; };
static int pm_runtime_resume_and_get(struct device *d) { (void)d; return 0; }
static void pm_runtime_put_autosuspend(struct device *d) { (void)d; }
static void pci_dev_put(struct pci_dev *p) { (void)p; }
static u32 kms_set_eld_audio_caps_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
                                      const u8 *eld, u32 eld_len, u32 max_freq,
                                      u32 ctrl, u32 device_entry) {
    u8 params[120];
    (void)eld; (void)eld_len; (void)max_freq; (void)device_entry;
    memset(params, 0, sizeof(params));
    memcpy(params + 0x04, &dpy_id, 4);
    memcpy(params + 0x70, &ctrl, 4);
    if (ctrl == 0x3U && g_dev && g_watch_dpy)
        aux_held_at_audio_en = kms_dp_aux_mutex(g_dev, g_watch_dpy)->held;
    return kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
                          NV0073_CMD_DFP_SET_ELD_AUDIO_CAPS, params, sizeof(params));
}
"""

COMMIT_TEST_MAIN = r"""
int main(void)
{
    static u8 dummy_bar0[0x4000];
    static u32 dummy_pb[64];
    struct nv_rs_kms_device dev;
    struct nv_rs_kms_head_commit c;
    struct nv_rs_kms_hdmi_sink sink;
    u32 gen;

    memset(&dev, 0, sizeof(dev));
    dev.h_client = 0xc1d00001U;
    dev.num_heads = 1U;
    dev.hw_channels_ready = true;
    dev.core_ch_ready = true;
    dev.rm_disp_ready = true;
    dev.has_physical_connectors = true;
    dev.caps.is_gsp_rm = true;
    dev.caps.core_channel_class = 0xc67dU;
    dev.caps.max_sors = 4U;
    dev.disp_bar0 = dummy_bar0;
    dev.core_pb.cpu_va = dummy_pb;
    g_dev = &dev;
    g_watch_dpy = 0x2000U;

    /* Seed settled HDMI 2.1 FRL-capable sink (scdc=1, max_tmds=600, max_frl=5). */
    memset(&sink, 0, sizeof(sink));
    sink.probed = true;
    sink.edid_valid = true;
    sink.scdc_present = true;
    sink.max_tmds_mhz = 600U;
    sink.max_frl_rate = 5U;
    gen = kms_dp_sink_begin_obs(&dev, 0x2000U);
    assert(kms_hdmi_sink_store(&dev, 0x2000U, &sink, gen));

    /* A. Full HDMI 4K60 commit: AUX mutex is held across SET_HDMI_SINK_CAPS,
     * SET_HDMI_ENABLE(1), and Core nvdisp_pb_kickoff, then released BEFORE
     * kms_wait_core_idle_gsp, HDMI packets, and audio enable. */
    memset(&c, 0, sizeof(c));
    c.head = 0U;
    c.enable = 1U;
    c.dpy_id = 0x2000U;
    c.connector_type = NV_RS_KMS_CONN_HDMI;
    c.mode.pixel_clock_khz = 594000U;
    c.mode.hdisplay = 3840U; c.mode.htotal = 4400U;
    c.mode.vdisplay = 2160U; c.mode.vtotal = 2250U;
    c.audio_eld[0] = 0x10U;
    c.audio_eld_len = 24U;
    c.audio_max_freq = 3U;

    ev_n = 0U; kickoff_calls = 0U; core_idle_calls = 0U; packet_calls = 0U;
    aux_held_at_kickoff = false; aux_held_at_core_idle = true;
    aux_held_at_packets = true; aux_held_at_audio_en = true;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
    assert(!kms_dp_aux_mutex(&dev, 0x2000U)->held);
    assert(kickoff_calls == 1U && aux_held_at_kickoff);
    assert(core_idle_calls == 1U && !aux_held_at_core_idle);
    assert(packet_calls == 1U && !aux_held_at_packets);
    assert(!aux_held_at_audio_en);
    assert(dev.heads[0].hw_active && dev.heads[0].hw_audio_active);
    assert(dev.heads[0].hw_audio_dpy_id == 0x2000U && dev.heads[0].hw_audio_eld_len == 24U);
    /* Verify both SET_HDMI_SINK_CAPS (enable path) and SET_HDMI_ENABLE(1) ran under AUX. */
    assert(ev_n >= 3U);
    assert(ev_log[1].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS && ev_log[1].aux_held);
    assert(ev_log[2].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE && ev_log[2].arg == 1U && ev_log[2].aux_held);
    assert(fail_logs == 0U);

    /* B. Hotplug bumps dp_sink_gen DURING SET_HDMI_ENABLE: returns -EBUSY (retryable
     * by DRM), unlocks AUX, rolls back via SET_HDMI_ENABLE(0); if rollback fails,
     * hdmi_pending_disable_mask retains the display until a disable retries and clears it. */
    dev.heads[0].hw_active = false;
    dev.heads[0].hw_dpy_id = 0U;
    ev_n = 0U; kickoff_calls = 0U;
    fail_logs = 0U;
    mock_disable_rc = 0x56U;
    mock_bump_dev_on_enable = &dev;
    mock_bump_dpy_on_enable = 0x2000U;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EBUSY);
    assert(!kms_dp_aux_mutex(&dev, 0x2000U)->held);
    assert(kickoff_calls == 0U && !dev.heads[0].hw_active);
    assert(dev.hdmi_pending_disable_mask == 0x2000U);
    /* Logged: the stale enable, the RM refusal and the failed rollback. */
    assert(fail_logs >= 3U);
    /* Head disable retries the pending rollback disable and returns -EBUSY while RM refuses. */
    {
        struct nv_rs_kms_head_commit off;
        memset(&off, 0, sizeof(off));
        off.head = 0U;
        off.enable = 0U;
        assert(kms_hw_commit_head(&dev, &off, NULL, NULL) == -EBUSY);
        assert(dev.hdmi_pending_disable_mask == 0x2000U);
        mock_disable_rc = 0U;
        assert(kms_hw_commit_head(&dev, &off, NULL, NULL) == 0);
        assert(dev.hdmi_pending_disable_mask == 0U);
    }
    /* Re-settle generation after the simulated hotplug bump. */
    gen = kms_dp_sink_begin_obs(&dev, 0x2000U);
    assert(kms_hdmi_sink_store(&dev, 0x2000U, &sink, gen));

    /* C. HDMI 2.1 FRL commit where FRL training fails after SET_HDMI_ENABLE(1):
     * rollback calls SET_HDMI_ENABLE(0) WHILE HOLDING AUX, unlocks AUX, clears hw_active,
     * and returns -EIO. */
    dev.heads[0].hw_active = false;
    dev.heads[0].hw_audio_active = false;
    dev.heads[0].hw_dpy_id = 0U;
    c.mode.pixel_clock_khz = 1188000U;
    c.mode.hdisplay = 3840U; c.mode.htotal = 4400U;
    c.mode.vdisplay = 2160U; c.mode.vtotal = 2250U;
    ev_n = 0U; kickoff_calls = 0U;
    mock_frl_rc = 0x56U;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EIO);
    mock_frl_rc = 0U;
    assert(!kms_dp_aux_mutex(&dev, 0x2000U)->held);
    assert(kickoff_calls == 0U && !dev.heads[0].hw_active && dev.hdmi_pending_disable_mask == 0U);
    assert(ev_n >= 4U);
    assert(ev_log[ev_n - 3U].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE &&
           ev_log[ev_n - 3U].arg == 1U && ev_log[ev_n - 3U].aux_held);
    assert(ev_log[ev_n - 2U].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_FRL_CFG &&
           ev_log[ev_n - 2U].aux_held);
    assert(ev_log[ev_n - 1U].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE &&
           ev_log[ev_n - 1U].arg == 0U && ev_log[ev_n - 1U].aux_held);

    /* D. HDMI commit where Core pb_make_room fails after SET_HDMI_ENABLE(1):
     * rollback sends SET_HDMI_ENABLE(0) under AUX, unlocks AUX, returns -EBUSY. */
    c.mode.pixel_clock_khz = 594000U;
    ev_n = 0U; kickoff_calls = 0U; pb_room_calls = 0U; pb_room_fail_after = 2U;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EBUSY);
    pb_room_fail_after = 0U;
    assert(!kms_dp_aux_mutex(&dev, 0x2000U)->held);
    assert(kickoff_calls == 0U && !dev.heads[0].hw_active && dev.hdmi_pending_disable_mask == 0U);
    assert(ev_n >= 3U);
    assert(ev_log[ev_n - 1U].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE &&
           ev_log[ev_n - 1U].arg == 0U && ev_log[ev_n - 1U].aux_held);

    return 0;
}
"""


class HdmiSinkCapsTests(unittest.TestCase):
    def test_hdmi_scds_parsing_packing_and_scrambling_mode_filter(self) -> None:
        source = MODESET_SOURCE.read_text()
        funcs = [
            extract_function(source, sig)
            for sig in (
                "static struct mutex *kms_dp_aux_mutex(",
                "static int kms_dp_sink_index(",
                "static u32 kms_dp_sink_bump_obs_locked(",
                "static u32 kms_dp_sink_begin_obs(",
                "static bool kms_set_hdmi_sink_caps_gsp(",
                "static int kms_hdmi_validate_and_publish_locked(",
                "static int kms_hdmi_precheck_gsp(",
                "static int kms_set_hdmi_enable_rm(",
                "static void kms_hdmi_unlock_aux(",
                "static void kms_hdmi_rollback_disable_locked(",
                "static int kms_enable_hdmi_gsp(",
                "static bool kms_hdmi_drain_pending_disable(",
                "static bool kms_train_hdmi_frl_gsp(",
                "static bool kms_hdmi_sink_store(",
                "static void kms_hdmi_sink_load(",
                "static bool kms_hdmi_sink_load_current(",
                "static bool kms_hdmi_obs_gen_matches(",
                "static void kms_hdmi_refresh_sink_caps_locked(",
                "static void kms_hdmi_refresh_sink_caps_gsp(",
                "static u32 kms_hdmi_begin_edid_obs_locked(",
                "static void kms_hdmi_note_edid_locked(",
                "static int kms_validate_mode_locked(",
                "static int kms_validate_output_bpc_locked(",
            )
        ]
        program = "\n\n".join([HARNESS_HEADER, *funcs, TEST_MAIN])
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "hdmi_sink_caps_probe"
            subprocess.run(
                [
                    *cc_cmd(), "-std=gnu11", "-Wall", "-Wextra", "-Werror",
                    f"-I{MODESET_DIR}", "-x", "c", "-", "-o", str(probe),
                ],
                input=program,
                text=True,
                check=True,
            )
            run_probe(probe, "hdmi_sink_caps_probe", cwd=tmp)

    def test_hdmi_commit_head_aux_lock_and_rollback(self) -> None:
        source = MODESET_SOURCE.read_text()
        funcs = [
            extract_function(source, sig)
            for sig in (
                "static struct mutex *kms_dp_aux_mutex(",
                "static int kms_dp_sink_index(",
                "static u32 kms_dp_sink_bump_obs_locked(",
                "static u32 kms_dp_sink_begin_obs(",
                "static bool kms_hdmi_sink_store(",
                "static bool kms_hdmi_sink_load_current(",
                "static bool kms_hdmi_obs_gen_matches(",
                "static bool kms_set_hdmi_sink_caps_gsp(",
                "static int kms_hdmi_validate_and_publish_locked(",
                "static int kms_hdmi_precheck_gsp(",
                "static int kms_set_hdmi_enable_rm(",
                "static void kms_hdmi_unlock_aux(",
                "static void kms_hdmi_rollback_disable_locked(",
                "static int kms_enable_hdmi_gsp(",
                "static bool kms_hdmi_drain_pending_disable(",
                "static u32 kms_set_hdmi_audio_mute_gsp(",
                "static u32 kms_set_dp_audio_mute_gsp(",
                "static u32 kms_set_dfp_audio_enable_gsp(",
                "static void kms_audio_disable_head(",
                "static void kms_audio_enable_head(",
                "static u32 kms_query_or_protocol_gsp(",
                "static bool kms_train_hdmi_frl_gsp(",
                "static int kms_hw_commit_head(",
            )
        ]
        program = "\n\n".join(
            [
                COMMIT_HARNESS_HEADER.replace("__KMS_DP_SLEEP_RESTORE_STUBS__", KMS_DP_SLEEP_RESTORE_STUBS),
                *funcs,
                COMMIT_TEST_MAIN,
            ]
        )
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "hdmi_commit_probe"
            subprocess.run(
                [
                    *cc_cmd(), "-std=gnu11", "-Wall", "-Wextra", "-Werror",
                    "-Wno-unused-function", "-Wno-unused-variable", "-Wno-unused-parameter",
                    f"-I{MODESET_DIR}", "-x", "c", "-", "-o", str(probe),
                ],
                input=program,
                text=True,
                check=True,
            )
            run_probe(probe, "hdmi_commit_probe", cwd=tmp)


if __name__ == "__main__":
    unittest.main()
