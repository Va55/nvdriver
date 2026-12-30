"""Host regression tests for NVKMS VALIDATE_MODE_INDEX and VALIDATE_MODE replies (#1576).

Exercises the real nv_rs_modeset_validate_mode_index() and nv_rs_modeset_validate_mode()
handlers extracted directly from kernel-open/nvidia-modeset/nvidia_rs_modeset.c together
with kernel-open/nvidia-modeset/nvkms_mode_reply.h under -Wall -Werror.
"""

from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
DRIVER = ROOT / "kernel-open/nvidia-modeset"

import sys
sys.path.insert(0, str(ROOT / "tests/vm"))
from _nvkms_test_stubs import extract_c_block, extract_client_and_color_defines
from cc_helper import cc_cmd, run_probe
from test_drm_wayland_syncobj import extract_function

MOCK = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;

#define __user
#define GFP_KERNEL 0
#define READ_ONCE(x) (x)
#define BUILD_BUG_ON(x) _Static_assert(!(x), #x)
#define NV_RS_KMS_EDID_MAX_BYTES 2048U
#define div_u64(a, b) ((a) / (b))
#define scnprintf nvkms_reply_scnprintf

static int allocated;
static int alloc_fail_at;
static int alloc_seq;
static void *mock_kzalloc(size_t n)
{
    alloc_seq++;
    if (alloc_fail_at > 0 && alloc_seq == alloc_fail_at)
        return NULL;
    void *p = calloc(1, n ? n : 1);
    assert(p != NULL);
    allocated++;
    return p;
}
static void mock_kfree(void *p)
{
    if (p) {
        assert(allocated > 0);
        allocated--;
        free(p);
    }
}
#define kzalloc(n, flags) ((void)(flags), mock_kzalloc(n))
#define kfree(p) mock_kfree(p)

static int nv_rs_kms_lock;
static int *active_file_lock_ptr;
#define mutex_lock(l) (++*(l))
#define mutex_unlock(l) (--*(l))

struct nv_rs_kms_ioctl_params {
    uintptr_t address;
    u32 size;
};
struct nv_rs_kms_dp_sink {
    int state;
};
struct nv_rs_kms_device {
    int refs;
    struct {
        u32 core_channel_class;
    } caps;
};

static struct nv_rs_kms_device mock_kms;
#define kms_dev_get(dev) ((dev) ? (++(dev)->refs, (dev)) : NULL)
#define kms_close_device(dev) do { assert((dev)->refs > 0); --(dev)->refs; } while (0)

static uintptr_t fail_copy_to_addr;
static unsigned long fail_copy_to_prefix; /* if > 0, copy prefix bytes before returning residual */
static unsigned long copy_to_calls;
static unsigned long mock_copy_from_user(void *dst, const void *src, unsigned long n)
{
    assert(mock_kms.refs == 0 && nv_rs_kms_lock == 0 &&
           (!active_file_lock_ptr || *active_file_lock_ptr == 0));
    assert(src != NULL);
    memcpy(dst, src, n);
    return 0;
}
static unsigned long mock_copy_to_user(void *dst, const void *src, unsigned long n)
{
    assert(mock_kms.refs == 0 && nv_rs_kms_lock == 0 &&
           (!active_file_lock_ptr || *active_file_lock_ptr == 0));
    assert(dst != NULL);
    copy_to_calls++;
    if (fail_copy_to_addr && (uintptr_t)dst == fail_copy_to_addr) {
        if (fail_copy_to_prefix > 0 && fail_copy_to_prefix < n) {
            memcpy(dst, src, fail_copy_to_prefix);
            return n - fail_copy_to_prefix;
        }
        return n;
    }
    memcpy(dst, src, n);
    return 0;
}
#define copy_from_user mock_copy_from_user
#define copy_to_user mock_copy_to_user

#include "nvkms_mode_reply.h"
"""

FIXTURE = r"""
struct nv_rs_kms_device_slot {
    u32 num_disps;
    u32 num_conns;
    struct nv_rs_kms_device *kms_dev;
    struct nv_rs_kms_connector_info conns[2];
};
struct nv_rs_modeset_file {
    int lock;
    struct nv_rs_kms_device_slot dev;
    u32 abi;
};

#define nv_rs_modeset_find_device_locked(f, h) ((h) == 1U ? &(f)->dev : NULL)
#define nv_rs_nvkms_validate_mode_index(...) 0
#define nv_rs_nvkms_validate_mode(...) 0
#define nv_rs_connector_signal(ci) ((ci)->type == NV_RS_KMS_CONN_DP ? 3U : 2U)
#define ca_use_rgb8(dev, dpy, type) false
#define kms_dp_sink_load(dev, dpy, out) ((out)->state = (int)(dpy))

/* Host-fixture exception (AGENTS.md §4): this offline C-only probe cannot link the Rust
 * nv_rs_core crate, so it mirrors validate_mode_timing() in src/nvidia/src/nvkms/modes.rs:250-279. */
static int nv_rs_nvkms_mode_validate(const struct nv_rs_nvkms_mode_timing *mt,
                                     u32 max_w, u32 max_h, u32 max_pclk)
{
    if (!mt || mt->hdisplay == 0U || mt->vdisplay == 0U ||
        mt->hsync_start <= mt->hdisplay || mt->hsync_end <= mt->hsync_start ||
        mt->htotal <= mt->hsync_end || mt->htotal > 0x7fffU || mt->vtotal > 0x7fffU ||
        mt->vsync_start < mt->vdisplay ||
        (mt->vsync_start == mt->vdisplay && (mt->flags & 0x10U) == 0U) ||
        mt->vsync_end <= mt->vsync_start || mt->vtotal <= mt->vsync_end ||
        mt->hdisplay > max_w || mt->vdisplay > max_h ||
        mt->pixel_clock_khz == 0U || mt->pixel_clock_khz > max_pclk)
        return -EINVAL;
    return 0;
}

static int nv_rs_nvkms_output_bpc(const u8 *edid, u32 edid_len, bool dp, const u8 color[16])
{
    (void)edid; (void)edid_len; (void)dp;
    if (color[0] == 99U)
        return -EINVAL;
    return color[12] ? (int)color[8] : 0;
}

static int kms_validate_mode_locked(struct nv_rs_kms_device *dev, u32 dpy, u32 type, u32 sor,
                                    const struct nv_rs_kms_mode_timings *mode,
                                    const struct nv_rs_kms_dp_sink *sink, bool is_10bpc)
{
    (void)dev; (void)dpy; (void)type; (void)sor; (void)mode; (void)sink; (void)is_10bpc;
    return 0;
}

static u8 mock_edid[256];
static u32 mock_edid_len;
static int kms_get_edid(struct nv_rs_kms_device *dev, u32 dpy_id,
                        u8 *buf, u32 cap, u32 *out_len)
{
    assert(dev == &mock_kms && dev->refs == 1 && dpy_id == 4U);
    if (mock_edid_len > 0U && mock_edid_len <= cap) {
        memcpy(buf, mock_edid, mock_edid_len);
        *out_len = mock_edid_len;
    } else {
        *out_len = 0U;
    }
    return 0;
}

/*
 * Checked host-fixture vectors matching Rust nv_rs_core::nvkms::modes::{parse_dtd,
 * extract_edid_sync_limits} (tested directly by cargo test nvkms::modes).
 */
static struct nv_rs_nvkms_mode_timing mock_modes[2];
static u32 mock_mode_count;
static u32 mock_edid_limits[4];
static u8 mock_edid_limits_valid;

static int nv_rs_nvkms_mode_from_edid(const u8 *edid, u32 len, u32 idx,
                                      struct nv_rs_nvkms_mode_timing *out)
{
    (void)edid; (void)len;
    if (idx >= mock_mode_count)
        return 1;
    *out = mock_modes[idx];
    return 0;
}

static u8 nv_rs_nvkms_edid_sync_limits(const u8 *edid, u32 len, u32 out_limits[4])
{
    (void)edid; (void)len;
    if (!mock_edid_limits_valid) {
        memset(out_limits, 0, 16);
        return 0U;
    }
    memcpy(out_limits, mock_edid_limits, 16);
    return 1U;
}
"""

CASES = r"""
static void finalize_edid_checksum(u8 edid[128])
{
    u8 sum = 0U;
    for (u32 i = 0U; i < 127U; i++)
        sum = (u8)(sum + edid[i]);
    edid[127] = (u8)(0U - sum);
}

static void encode_dtd(u8 *d, u16 pclk10, u16 hact, u16 hblk, u16 vact, u16 vblk,
                       u16 hsync_off, u16 hsync_w, u16 vsync_off, u16 vsync_w, u8 flags)
{
    d[0] = (u8)(pclk10 & 0xffU);
    d[1] = (u8)(pclk10 >> 8);
    d[2] = (u8)(hact & 0xffU);
    d[3] = (u8)(hblk & 0xffU);
    d[4] = (u8)(((hact >> 4) & 0xf0U) | ((hblk >> 8) & 0x0fU));
    d[5] = (u8)(vact & 0xffU);
    d[6] = (u8)(vblk & 0xffU);
    d[7] = (u8)(((vact >> 4) & 0xf0U) | ((vblk >> 8) & 0x0fU));
    d[8] = (u8)(hsync_off & 0xffU);
    d[9] = (u8)(hsync_w & 0xffU);
    d[10] = (u8)(((vsync_off & 0x0fU) << 4) | (vsync_w & 0x0fU));
    d[11] = (u8)((((hsync_off >> 8) & 0x03U) << 6) |
                 (((hsync_w >> 8) & 0x03U) << 4) |
                 (((vsync_off >> 4) & 0x03U) << 2) |
                 ((vsync_w >> 4) & 0x03U));
    d[17] = flags;
}

static void set_rtx4090_fixture(bool with_drl)
{
    static const u8 hdr[8] = { 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00 };
    memset(mock_edid, 0, sizeof(mock_edid));
    memcpy(mock_edid, hdr, 8);
    mock_edid[18] = 1U;
    mock_edid[19] = 4U;
    /* Real DTD for 3440x1440@99.99Hz: pclk=543.50 MHz, H 3440/3488/3520/3576,
     * V 1440/1443/1453/1520, digital separate +H -V (flags=0x1a). */
    encode_dtd(mock_edid + 54, 54350U, 3440U, 136U, 1440U, 80U, 48U, 32U, 3U, 10U, 0x1aU);
    if (with_drl) {
        u8 *d1 = mock_edid + 72;
        d1[0] = 0U; d1[1] = 0U; d1[2] = 0U; d1[3] = 0xfdU;
        d1[5] = 48U; d1[6] = 100U; d1[7] = 152U; d1[8] = 152U; d1[9] = 60U;
        mock_edid_limits[0] = 152000U;
        mock_edid_limits[1] = 152000U;
        mock_edid_limits[2] = 48000U;
        mock_edid_limits[3] = 100000U;
    } else {
        /* Single DTD -> single H/V frequency matching Rust modes::parse_dtd (99990 mHz). */
        mock_edid_limits[0] = 151985U;
        mock_edid_limits[1] = 151985U;
        mock_edid_limits[2] = 99990U;
        mock_edid_limits[3] = 99990U;
    }
    finalize_edid_checksum(mock_edid);
    mock_edid_len = 128U;
    mock_edid_limits_valid = 1U;

    mock_mode_count = 1U;
    memset(mock_modes, 0, sizeof(mock_modes));
    mock_modes[0].pixel_clock_khz = 543500U;
    mock_modes[0].hdisplay = 3440U;
    mock_modes[0].hsync_start = 3488U;
    mock_modes[0].hsync_end = 3520U;
    mock_modes[0].htotal = 3576U;
    mock_modes[0].vdisplay = 1440U;
    mock_modes[0].vsync_start = 1443U;
    mock_modes[0].vsync_end = 1453U;
    mock_modes[0].vtotal = 1520U;
    mock_modes[0].refresh_mhz = 99990U;
    mock_modes[0].flags = 0x09U; /* +H -V */
    mock_modes[0].preferred = 1U;
    mock_modes[0].source = 1U;
}

static void set_interlaced_1080i_fixture(void)
{
    static const u8 hdr[8] = { 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00 };
    memset(mock_edid, 0, sizeof(mock_edid));
    memcpy(mock_edid, hdr, 8);
    mock_edid[18] = 1U;
    mock_edid[19] = 4U;
    /* 1920x1080i @ 60.000 Hz: pclk=74.25 MHz, 2200 x 562 field lines (vtotal=1125 in Rust,
     * wire vTotal=1124 after vt &= ~1; stock half-line rate = 60000 mHz). */
    encode_dtd(mock_edid + 54, 7425U, 1920U, 280U, 540U, 22U, 88U, 44U, 2U, 5U, 0x9eU);
    finalize_edid_checksum(mock_edid);
    mock_edid_len = 128U;
    mock_edid_limits[0] = 33750U;
    mock_edid_limits[1] = 33750U;
    mock_edid_limits[2] = 60000U;
    mock_edid_limits[3] = 60000U;
    mock_edid_limits_valid = 1U;

    mock_mode_count = 1U;
    memset(mock_modes, 0, sizeof(mock_modes));
    mock_modes[0].pixel_clock_khz = 74250U;
    mock_modes[0].hdisplay = 1920U;
    mock_modes[0].hsync_start = 2008U;
    mock_modes[0].hsync_end = 2052U;
    mock_modes[0].htotal = 2200U;
    mock_modes[0].vdisplay = 1080U;
    mock_modes[0].vsync_start = 1084U;
    mock_modes[0].vsync_end = 1094U;
    mock_modes[0].vtotal = 1125U;
    mock_modes[0].refresh_mhz = 60000U;
    mock_modes[0].flags = 0x15U; /* +H +V Interlace */
    mock_modes[0].preferred = 1U;
    mock_modes[0].source = 1U;
}

static u64 rd64(const u8 *p) { u64 v; memcpy(&v, p, sizeof(v)); return v; }
static u32 rd32(const u8 *p) { u32 v; memcpy(&v, p, sizeof(v)); return v; }
static u16 rd16(const u8 *p) { u16 v; memcpy(&v, p, sizeof(v)); return v; }
static void wr32(u8 *p, u32 v) { memcpy(p, &v, sizeof(v)); }
static void wr64(u8 *p, u64 v) { memcpy(p, &v, sizeof(v)); }

static void check_usage_layer(const u8 *usage, u32 layer, u8 want_usable,
                              u16 want_scale, u32 want_taps, u64 want_fmts)
{
    const u8 *e = usage + layer * 24U;
    assert(e[0] == want_usable);
    assert(rd16(e + 4U) == want_scale);
    assert(rd16(e + 6U) == want_scale);
    assert(rd32(e + 8U) == want_taps);
    assert(e[12] == 0U);
    assert(rd64(e + 16U) == want_fmts);
}

static void check_zero_usage(const u8 *usage)
{
    for (u32 j = 0U; j < 192U; j++)
        assert(usage[j] == 0U);
}

static void check_cmd8_rejected(struct nv_rs_modeset_file *file,
                                const struct nv_rs_kms_ioctl_params *vp,
                                const u8 *rep)
{
    assert(nv_rs_modeset_validate_mode(file, vp) == 0);
    assert(rep[0] == 0U);
    check_zero_usage(rep + 160U);
}

static void check_sync_range(const u8 *r, u32 want_src, u32 want_cnt, u32 want_low, u32 want_high)
{
    assert(rd32(r + 0U) == want_src);
    assert(rd32(r + 4U) == want_cnt);
    if (want_cnt > 0U) {
        assert(rd32(r + 8U) == want_high);
        assert(rd32(r + 12U) == want_low);
    }
}

static void seed_valid_mode_timings(u8 *dst, u64 pclk_hz, u32 rrx1k,
                                    u16 hv, u16 hss, u16 hse, u16 ht,
                                    u16 vv, u16 vss, u16 vse, u16 vt,
                                    u8 interlaced, u8 double_scan,
                                    u8 hpos, u8 hneg, u8 vpos, u8 vneg, u8 hdmi3d)
{
    const u16 t[] = { hv, hss, hse, ht, 0U, vv, vss, vse, vt };
    memset(dst, 0, 48);
    wr64(dst + 0U, pclk_hz);
    wr32(dst + 8U, rrx1k);
    memcpy(dst + 12U, t, sizeof(t));
    dst[34] = interlaced;
    dst[35] = double_scan;
    dst[36] = hpos;
    dst[37] = hneg;
    dst[38] = vpos;
    dst[39] = vneg;
    dst[40] = hdmi3d;
}

int main(void)
{
    struct nv_rs_modeset_file file = {
        .dev = { .num_disps = 1, .num_conns = 2, .kms_dev = &mock_kms },
        .abi = NV_RS_KMS_CLIENT_580,
    };
    active_file_lock_ptr = &file.lock;
    file.dev.conns[1].dpy_id = 4U;
    file.dev.conns[1].type = NV_RS_KMS_CONN_DP;
    file.dev.conns[1].sor_index = 0U;

    /* 1. RTX 4090 (AD102, core class 0xc77d) stock parity across 580/615/620 ABIs. */
    mock_kms.caps.core_channel_class = 0xc77dU;
    set_rtx4090_fixture(true);

    for (u32 abi = NV_RS_KMS_CLIENT_580; abi <= NV_RS_KMS_CLIENT_620; abi++) {
        u8 buf[736];
        char info_str[2048];
        const u32 req_len = (abi == NV_RS_KMS_CLIENT_580) ? 0xd0U : 0xe0U;
        struct nv_rs_kms_ioctl_params p = { (uintptr_t)buf, req_len + 0x200U };

        file.abi = abi;
        memset(buf, 0, sizeof(buf));
        memset(buf + req_len, 0xa5, 0x200U); /* seed stale reply */
        memset(info_str, 0x5a, sizeof(info_str));
        wr32(buf + 0U, 1U);
        wr32(buf + 4U, 1U);
        wr32(buf + 8U, 4U);
        wr32(buf + req_len - 20U, 0U); /* modeIndex = 0 */
        wr32(buf + req_len - 16U, (u32)sizeof(info_str));
        wr64(buf + req_len - 8U, (u64)(uintptr_t)info_str);

        assert(nv_rs_modeset_validate_mode_index(&file, &p) == 0);
        assert(!allocated && !mock_kms.refs && !file.lock && !nv_rs_kms_lock);

        const u8 *rep = buf + req_len;
        assert(rep[0] == 0U && rep[1] == 1U);
        check_sync_range(rep + 88U + 4U, 2U, 1U, 152000U, 152000U);
        check_sync_range(rep + 88U + 76U, 2U, 1U, 48000U, 100000U);
        for (u32 layer = 0U; layer < 8U; layer++)
            check_usage_layer(rep + 312U, layer, 1U, 1024U, 1U, 0x9ffffefffULL);
        u32 written = rd32(rep + 308U);
        assert(written > 1U && written <= sizeof(info_str));
        assert(info_str[written - 1U] == '\0');
        assert(strlen(info_str) + 1U == written);
        assert(strstr(info_str, "3440 x 1440 @ 100 Hz\n") != NULL);
        assert(strstr(info_str, "  Pixel Clock      : 543.50 MHz\n") != NULL);
        assert(strstr(info_str, "  HRes, HSyncStart : 3440, 3488\n") != NULL);
        assert(strstr(info_str, "  HSyncEnd, HTotal : 3520, 3576\n") != NULL);
        assert(strstr(info_str, "  VRes, VSyncStart : 1440, 1443\n") != NULL);
        assert(strstr(info_str, "  VSyncEnd, VTotal : 1453, 1520\n") != NULL);
        assert(strstr(info_str, "  Sync Polarity    : +H -V \n") != NULL);
        assert(strstr(info_str, "Mode is rejected") == NULL);

        /* VALIDATE_MODE with the exact timings returned above. */
        const u32 mode_at = (abi == NV_RS_KMS_CLIENT_580) ? 0xc0U : 0xd0U;
        const u32 vm_req = mode_at + 0x60U;
        const u32 vm_rep = (abi == NV_RS_KMS_CLIENT_620) ? 0x168U : 0x160U;
        u8 vbuf[664];
        struct nv_rs_kms_ioctl_params vp = { (uintptr_t)vbuf, vm_req + vm_rep };

        memset(vbuf, 0, sizeof(vbuf));
        memset(vbuf + vm_req, 0xa5, vm_rep);
        memset(info_str, 0x5a, sizeof(info_str));
        wr32(vbuf + 0U, 1U);
        wr32(vbuf + 4U, 1U);
        wr32(vbuf + 8U, 4U);
        memcpy(vbuf + mode_at, rep + 8U, 48U);
        wr32(vbuf + vm_req - 16U, (u32)sizeof(info_str));
        wr64(vbuf + vm_req - 8U, (u64)(uintptr_t)info_str);

        assert(nv_rs_modeset_validate_mode(&file, &vp) == 0);
        assert(!allocated && !mock_kms.refs && !file.lock && !nv_rs_kms_lock);
        const u8 *vrep = vbuf + vm_req;
        assert(vrep[0] == 1U);
        check_sync_range(vrep + 4U + 4U, 2U, 1U, 152000U, 152000U);
        check_sync_range(vrep + 4U + 76U, 2U, 1U, 48000U, 100000U);
        for (u32 layer = 0U; layer < 8U; layer++)
            check_usage_layer(vrep + 160U, layer, 1U, 1024U, 1U, 0x9ffffefffULL);
        written = rd32(vrep + 152U);
        assert(written > 1U && written <= sizeof(info_str));
        assert(info_str[written - 1U] == '\0');
        assert(strstr(info_str, "3440 x 1440 @ 100 Hz\n") != NULL);
    }

    /* 2. Hardware class format masks (0, EVO2 0x987d, C37D, C57D, C77D, CA7D) & depth filter. */
    file.abi = NV_RS_KMS_CLIENT_580;
    {
        u8 buf[720];
        struct nv_rs_kms_ioctl_params p = { (uintptr_t)buf, 720U };
        const struct { u32 cls; u64 fmts; } nvdisp_cases[] = {
            { 0x0000U, 0x800000fffULL },
            { 0xc37dU, 0x800000fffULL },
            { 0xc57dU, 0x9ffffefffULL },
            { 0xc77dU, 0x9ffffefffULL },
            { 0xca7dU, 0x9ffffefffULL },
        };

        for (u32 k = 0U; k < sizeof(nvdisp_cases) / sizeof(nvdisp_cases[0]); k++) {
            mock_kms.caps.core_channel_class = nvdisp_cases[k].cls;
            memset(buf, 0, sizeof(buf));
            wr32(buf + 0U, 1U); wr32(buf + 4U, 1U); wr32(buf + 8U, 4U);
            assert(nv_rs_modeset_validate_mode_index(&file, &p) == 0);
            for (u32 layer = 0U; layer < 8U; layer++)
                check_usage_layer(buf + 0xd0U + 312U, layer, 1U, 1024U, 1U, nvdisp_cases[k].fmts);
        }

        /* EVO2 Pascal 0x987d: layer 0 main, layer 1 overlay, layers 2..7 unusable, vTaps=0. */
        mock_kms.caps.core_channel_class = 0x987dU;
        memset(buf, 0, sizeof(buf));
        wr32(buf + 0U, 1U); wr32(buf + 4U, 1U); wr32(buf + 8U, 4U);
        assert(nv_rs_modeset_validate_mode_index(&file, &p) == 0);
        check_usage_layer(buf + 0xd0U + 312U, 0U, 1U, 1024U, 0U, 0x800000fffULL);
        check_usage_layer(buf + 0xd0U + 312U, 1U, 1U, 1024U, 0U, 0x800000cf6ULL);
        for (u32 layer = 2U; layer < 8U; layer++)
            check_usage_layer(buf + 0xd0U + 312U, layer, 0U, 0U, 0U, 0ULL);

        /* maxUsageBoundPixelDepth filtering on Ada C77D. */
        mock_kms.caps.core_channel_class = 0xc77dU;
        memset(buf, 0, sizeof(buf));
        wr32(buf + 0U, 1U); wr32(buf + 4U, 1U); wr32(buf + 8U, 4U);
        buf[12U + 168U + 0U] = 32U; /* <= 32 bpp */
        buf[12U + 168U + 1U] = 7U;  /* < 8 bpp -> 0 formats -> unusable */
        buf[12U + 168U + 2U] = 0U;  /* 0 = unconstrained */
        assert(nv_rs_modeset_validate_mode_index(&file, &p) == 0);
        check_usage_layer(buf + 0xd0U + 312U, 0U, 1U, 1024U, 1U, 0x1e7ffe3ffULL);
        check_usage_layer(buf + 0xd0U + 312U, 1U, 0U, 0U, 0U, 0ULL);
        check_usage_layer(buf + 0xd0U + 312U, 2U, 1U, 1024U, 1U, 0x9ffffefffULL);
    }

    /* 3. Single-DTD fallback without 0xFD & interlaced 1080i parity on BOTH cmd 7 and cmd 8. */
    {
        u8 buf[720], vbuf[640];
        char info_str[1024];
        struct nv_rs_kms_ioctl_params p = { (uintptr_t)buf, 720U };
        struct nv_rs_kms_ioctl_params vp = { (uintptr_t)vbuf, 640U };

        /* Single 3440x1440 DTD -> single-frequency EDID range 151985..151985 Hz, 99990..99990 mHz. */
        set_rtx4090_fixture(false);
        memset(buf, 0, sizeof(buf));
        wr32(buf + 0U, 1U); wr32(buf + 4U, 1U); wr32(buf + 8U, 4U);
        assert(nv_rs_modeset_validate_mode_index(&file, &p) == 0);
        check_sync_range(buf + 0xd0U + 88U + 4U, 2U, 1U, 151985U, 151985U);
        check_sync_range(buf + 0xd0U + 88U + 76U, 2U, 1U, 99990U, 99990U);

        /* Interlaced 1920x1080i @ 60.000 Hz on HDMI (isolated from DP interlaced transport
         * eligibility): cmd 7 & cmd 8 agree on 33750 Hz / 60000 mHz, and cmd 7 logs wire
         * vTotal=1124 (not 1125) and "Extra            : Interlace". */
        file.dev.conns[1].type = NV_RS_KMS_CONN_HDMI;
        set_interlaced_1080i_fixture();
        memset(buf, 0, sizeof(buf));
        memset(info_str, 0x5a, sizeof(info_str));
        wr32(buf + 0U, 1U); wr32(buf + 4U, 1U); wr32(buf + 8U, 4U);
        wr32(buf + 0xd0U - 16U, (u32)sizeof(info_str));
        wr64(buf + 0xd0U - 8U, (u64)(uintptr_t)info_str);
        assert(nv_rs_modeset_validate_mode_index(&file, &p) == 0);
        assert(buf[0xd0U + 1U] == 1U);
        check_sync_range(buf + 0xd0U + 88U + 4U, 2U, 1U, 33750U, 33750U);
        check_sync_range(buf + 0xd0U + 88U + 76U, 2U, 1U, 60000U, 60000U);
        assert(strstr(info_str, "1920 x 1080 @ 60 Hz\n") != NULL);
        assert(strstr(info_str, "  VSyncEnd, VTotal : 1094, 1124\n") != NULL);
        assert(strstr(info_str, "  Extra            : Interlace\n") != NULL);

        memset(vbuf, 0, sizeof(vbuf));
        wr32(vbuf + 0U, 1U); wr32(vbuf + 4U, 1U); wr32(vbuf + 8U, 4U);
        memcpy(vbuf + 0xc0U, buf + 0xd0U + 8U, 48U);
        assert(nv_rs_modeset_validate_mode(&file, &vp) == 0);
        assert(vbuf[0x120U] == 1U);
        check_sync_range(vbuf + 0x120U + 4U + 4U, 2U, 1U, 33750U, 33750U);
        check_sync_range(vbuf + 0x120U + 4U + 76U, 2U, 1U, 60000U, 60000U);

        /* MAJOR 1: Rejected whole EDID (mock limits all 0) lets CLIENT_AFTER_EDID win and
         * reject a 60 Hz mode outside V 70-80 Hz (valid=0, all 192 usage bytes 0) on both
         * cmd 7 and cmd 8; whereas an eligible EDID 1.4 (continuous-freq bit clear) with
         * inverted nonzero endpoints [30000, 80000, 120000, 50000] still selects EDID without
         * imposing an extra min <= max rejection (nvkms-dpy.c:1083-1091). */
        mock_edid_limits[0] = 0U; mock_edid_limits[1] = 0U;
        mock_edid_limits[2] = 0U; mock_edid_limits[3] = 0U;
        memset(buf, 0, sizeof(buf));
        wr32(buf + 0U, 1U); wr32(buf + 4U, 1U); wr32(buf + 8U, 4U);
        wr32(buf + 12U + 12U + 76U + 0U, 3U); /* CLIENT_AFTER_EDID */
        wr32(buf + 12U + 12U + 76U + 4U, 1U);
        wr32(buf + 12U + 12U + 76U + 8U, 80000U);
        wr32(buf + 12U + 12U + 76U + 12U, 70000U);
        assert(nv_rs_modeset_validate_mode_index(&file, &p) == 0);
        assert(buf[0xd0U + 1U] == 0U);
        check_sync_range(buf + 0xd0U + 88U + 76U, 3U, 1U, 70000U, 80000U);
        check_zero_usage(buf + 0xd0U + 312U);

        memset(vbuf, 0, sizeof(vbuf));
        wr32(vbuf + 0U, 1U); wr32(vbuf + 4U, 1U); wr32(vbuf + 8U, 4U);
        wr32(vbuf + 12U + 12U + 4U + 0U, 1U); /* H CLIENT_BEFORE_EDID 60-80 kHz */
        wr32(vbuf + 12U + 12U + 4U + 4U, 1U);
        wr32(vbuf + 12U + 12U + 4U + 8U, 80000U);
        wr32(vbuf + 12U + 12U + 4U + 12U, 60000U);
        wr32(vbuf + 12U + 12U + 76U + 0U, 3U); /* V CLIENT_AFTER_EDID 70-80 Hz */
        wr32(vbuf + 12U + 12U + 76U + 4U, 1U);
        wr32(vbuf + 12U + 12U + 76U + 8U, 80000U);
        wr32(vbuf + 12U + 12U + 76U + 12U, 70000U);
        seed_valid_mode_timings(vbuf + 0xc0U, 148500000ULL, 60000U,
                                1920U, 2008U, 2052U, 2200U,
                                1080U, 1084U, 1089U, 1125U,
                                0U, 0U, 1U, 0U, 1U, 0U, 0U);
        check_cmd8_rejected(&file, &vp, vbuf + 0x120U);
        check_sync_range(vbuf + 0x120U + 4U + 4U, 1U, 1U, 60000U, 80000U);
        check_sync_range(vbuf + 0x120U + 4U + 76U, 3U, 1U, 70000U, 80000U);

        /* MAJOR 2a: Zero-HFP 1080p60 DTD yields EDID limits [67500, 67500, 60000, 60000],
         * displacing an excluding V CLIENT_AFTER_EDID 70-80 Hz -> EDID V wins, valid=1, usage set. */
        mock_edid_limits[0] = 67500U; mock_edid_limits[1] = 67500U;
        mock_edid_limits[2] = 60000U; mock_edid_limits[3] = 60000U;
        assert(nv_rs_modeset_validate_mode(&file, &vp) == 0);
        assert(vbuf[0x120U] == 1U);
        check_sync_range(vbuf + 0x120U + 4U + 4U, 1U, 1U, 60000U, 80000U);
        check_sync_range(vbuf + 0x120U + 4U + 76U, 2U, 1U, 60000U, 60000U);
        check_usage_layer(vbuf + 0x120U + 160U, 0U, 1U, 1024U, 1U, 0x9ffffefffULL);

        /* MAJOR 2b: VTB-EXT 1080p60 + 720p50 yields EDID limits [37500, 67500, 50000, 60000],
         * displacing V CLIENT_AFTER_EDID 55-65 Hz on a 720p50 request -> EDID H/V win, valid=1. */
        mock_edid_limits[0] = 37500U; mock_edid_limits[1] = 67500U;
        mock_edid_limits[2] = 50000U; mock_edid_limits[3] = 60000U;
        memset(vbuf, 0, sizeof(vbuf));
        wr32(vbuf + 0U, 1U); wr32(vbuf + 4U, 1U); wr32(vbuf + 8U, 4U);
        wr32(vbuf + 12U + 12U + 76U + 0U, 3U); /* V CLIENT_AFTER_EDID 55-65 Hz */
        wr32(vbuf + 12U + 12U + 76U + 4U, 1U);
        wr32(vbuf + 12U + 12U + 76U + 8U, 65000U);
        wr32(vbuf + 12U + 12U + 76U + 12U, 55000U);
        seed_valid_mode_timings(vbuf + 0xc0U, 74250000ULL, 50000U,
                                1280U, 1720U, 1760U, 1980U,
                                720U, 725U, 730U, 750U,
                                0U, 0U, 1U, 0U, 1U, 0U, 0U);
        assert(nv_rs_modeset_validate_mode(&file, &vp) == 0);
        assert(vbuf[0x120U] == 1U);
        check_sync_range(vbuf + 0x120U + 4U + 4U, 2U, 1U, 37500U, 67500U);
        check_sync_range(vbuf + 0x120U + 4U + 76U, 2U, 1U, 50000U, 60000U);
        check_usage_layer(vbuf + 0x120U + 160U, 0U, 1U, 1024U, 1U, 0x9ffffefffULL);

        /* Restore vbuf for the inverted-EDID check below. */
        memset(vbuf, 0, sizeof(vbuf));
        wr32(vbuf + 0U, 1U); wr32(vbuf + 4U, 1U); wr32(vbuf + 8U, 4U);
        wr32(vbuf + 12U + 12U + 76U + 0U, 3U);
        wr32(vbuf + 12U + 12U + 76U + 4U, 1U);
        wr32(vbuf + 12U + 12U + 76U + 8U, 80000U);
        wr32(vbuf + 12U + 12U + 76U + 12U, 70000U);
        seed_valid_mode_timings(vbuf + 0xc0U, 148500000ULL, 60000U,
                                1920U, 2008U, 2052U, 2200U,
                                1080U, 1084U, 1089U, 1125U,
                                0U, 0U, 1U, 0U, 1U, 0U, 0U);

        mock_edid_limits[0] = 30000U; mock_edid_limits[1] = 80000U;
        mock_edid_limits[2] = 120000U; mock_edid_limits[3] = 50000U;
        assert(nv_rs_modeset_validate_mode_index(&file, &p) == 0);
        assert(buf[0xd0U + 1U] == 1U);
        check_sync_range(buf + 0xd0U + 88U + 4U, 2U, 1U, 30000U, 80000U);
        check_sync_range(buf + 0xd0U + 88U + 76U, 2U, 1U, 120000U, 50000U);
        check_usage_layer(buf + 0xd0U + 312U, 0U, 1U, 1024U, 1U, 0x9ffffefffULL);

        assert(nv_rs_modeset_validate_mode(&file, &vp) == 0);
        assert(vbuf[0x120U] == 1U);
        check_sync_range(vbuf + 0x120U + 4U + 4U, 2U, 1U, 30000U, 80000U);
        check_sync_range(vbuf + 0x120U + 4U + 76U, 2U, 1U, 120000U, 50000U);
        check_usage_layer(vbuf + 0x120U + 160U, 0U, 1U, 1024U, 1U, 0x9ffffefffULL);
        file.dev.conns[1].type = NV_RS_KMS_CONN_DP;
    }

    /* 4. validSyncs resolution before enforcement (MAJOR 2) & tail preservation (MINOR 5). */
    set_rtx4090_fixture(true);
    {
        u8 buf[720], vbuf[640];
        struct nv_rs_kms_ioctl_params p = { (uintptr_t)buf, 720U };
        struct nv_rs_kms_ioctl_params vp = { (uintptr_t)vbuf, 640U };

        /* 4a. Displaced CLIENT_AFTER_EDID (out-of-range 70-80 Hz, 100-120 kHz, 2 ranges with
         *     sentinel range[1]): EDID wins on BOTH cmd 7 and cmd 8 -> mode VALID, full usage,
         *     EDID published, and trailing range[1] bytes preserved (MINOR 5). */
        memset(buf, 0, sizeof(buf));
        wr32(buf + 0U, 1U); wr32(buf + 4U, 1U); wr32(buf + 8U, 4U);
        /* HSync CLIENT_AFTER_EDID, 2 valid ranges */
        wr32(buf + 12U + 12U + 4U + 0U, 3U);
        wr32(buf + 12U + 12U + 4U + 4U, 2U);
        wr32(buf + 12U + 12U + 4U + 8U, 120000U);
        wr32(buf + 12U + 12U + 4U + 12U, 100000U);
        wr32(buf + 12U + 12U + 4U + 16U, 125000U); /* sentinel range[1].high */
        wr32(buf + 12U + 12U + 4U + 20U, 121000U); /* sentinel range[1].low */
        /* VRefresh CLIENT_AFTER_EDID, 2 valid ranges */
        wr32(buf + 12U + 12U + 76U + 0U, 3U);
        wr32(buf + 12U + 12U + 76U + 4U, 2U);
        wr32(buf + 12U + 12U + 76U + 8U, 80000U);
        wr32(buf + 12U + 12U + 76U + 12U, 70000U);
        wr32(buf + 12U + 12U + 76U + 16U, 85000U); /* sentinel range[1].high */
        wr32(buf + 12U + 12U + 76U + 20U, 81000U); /* sentinel range[1].low */
        assert(nv_rs_modeset_validate_mode_index(&file, &p) == 0);
        assert(buf[0xd0U + 1U] == 1U);
        check_usage_layer(buf + 0xd0U + 312U, 0U, 1U, 1024U, 1U, 0x9ffffefffULL);
        check_sync_range(buf + 0xd0U + 88U + 4U, 2U, 1U, 152000U, 152000U);
        check_sync_range(buf + 0xd0U + 88U + 76U, 2U, 1U, 48000U, 100000U);
        /* Full 72-byte preservation check on unused tail range[1]. */
        assert(rd32(buf + 0xd0U + 88U + 4U + 16U) == 125000U);
        assert(rd32(buf + 0xd0U + 88U + 4U + 20U) == 121000U);
        assert(rd32(buf + 0xd0U + 88U + 76U + 16U) == 85000U);
        assert(rd32(buf + 0xd0U + 88U + 76U + 20U) == 81000U);

        /* Repeat same displaced CLIENT_AFTER_EDID on cmd 8 -> VALID. */
        memset(vbuf, 0, sizeof(vbuf));
        wr32(vbuf + 0U, 1U); wr32(vbuf + 4U, 1U); wr32(vbuf + 8U, 4U);
        memcpy(vbuf + 12U, buf + 12U, 176U);
        memcpy(vbuf + 0xc0U, buf + 0xd0U + 8U, 48U);
        assert(nv_rs_modeset_validate_mode(&file, &vp) == 0);
        assert(vbuf[0x120U] == 1U);
        check_usage_layer(vbuf + 0x120U + 160U, 0U, 1U, 1024U, 1U, 0x9ffffefffULL);
        assert(rd32(vbuf + 0x120U + 4U + 76U + 16U) == 85000U);

        /* 4b. Now set ignoreEdidSource=1 on BOTH cmd 7 and cmd 8 -> CLIENT_AFTER_EDID wins
         *     and REJECTS the 100 Hz mode (usage zeroed). */
        buf[12U + 12U + 0U] = 1U;
        assert(nv_rs_modeset_validate_mode_index(&file, &p) == 0);
        assert(buf[0xd0U + 1U] == 0U);
        check_sync_range(buf + 0xd0U + 88U + 4U, 3U, 2U, 100000U, 120000U);
        check_sync_range(buf + 0xd0U + 88U + 76U, 3U, 2U, 70000U, 80000U);
        check_zero_usage(buf + 0xd0U + 312U);

        vbuf[12U + 12U + 0U] = 1U;
        check_cmd8_rejected(&file, &vp, vbuf + 0x120U);

        /* 4c. Invalid CLIENT_BEFORE_EDID (high < low, sentinel range[1]) WITHOUT bypass flags:
         *     resolver zeroes all 72 bytes and falls back to CONSERVATIVE_DEFAULTS -> mode VALID
         *     with full usage, and range[1] is zeroed (while NONE with sentinel preserves range[1]). */
        memset(buf, 0, sizeof(buf));
        wr32(buf + 0U, 1U); wr32(buf + 4U, 1U); wr32(buf + 8U, 4U);
        buf[12U + 12U + 0U] = 1U; /* ignoreEdidSource = TRUE */
        /* HSync: NONE with sentinel range[1] -> CONSERVATIVE_DEFAULTS preserves range[1]. */
        wr32(buf + 12U + 12U + 4U + 16U, 0x11223344U);
        wr32(buf + 12U + 12U + 4U + 20U, 0x00112233U);
        /* VRefresh: invalid CLIENT_BEFORE_EDID (high < low) with sentinel range[1] -> zeroed. */
        wr32(buf + 12U + 12U + 76U + 0U, 1U);
        wr32(buf + 12U + 12U + 76U + 4U, 1U);
        wr32(buf + 12U + 12U + 76U + 8U, 40000U);
        wr32(buf + 12U + 12U + 76U + 12U, 60000U);
        wr32(buf + 12U + 12U + 76U + 16U, 0x55667788U);
        assert(nv_rs_modeset_validate_mode_index(&file, &p) == 0);
        assert(buf[0xd0U + 1U] == 1U);
        check_usage_layer(buf + 0xd0U + 312U, 0U, 1U, 1024U, 1U, 0x9ffffefffULL);
        check_sync_range(buf + 0xd0U + 88U + 4U, 4U, 1U, 28000U, 55000U);
        assert(rd32(buf + 0xd0U + 88U + 4U + 16U) == 0x11223344U);
        assert(rd32(buf + 0xd0U + 88U + 4U + 20U) == 0x00112233U);
        check_sync_range(buf + 0xd0U + 88U + 76U, 4U, 1U, 43000U, 72000U);
        for (u32 j = 16U; j < 72U; j++)
            assert(buf[0xd0U + 88U + 76U + j] == 0U);
    }

    /* 5. Invalid mode: valid=0, validSyncs populated, modeUsage ALL ZEROS, infoString notes rejection. */
    {
        u8 buf[720];
        char info_str[512];
        struct nv_rs_kms_ioctl_params p = { (uintptr_t)buf, 720U };

        memset(buf, 0, sizeof(buf));
        memset(info_str, 0x5a, sizeof(info_str));
        wr32(buf + 0U, 1U); wr32(buf + 4U, 1U); wr32(buf + 8U, 4U);
        wr32(buf + 12U + 4U, 1U); /* unsupported stereoMode -> rejected */
        wr32(buf + 0xd0U - 16U, (u32)sizeof(info_str));
        wr64(buf + 0xd0U - 8U, (u64)(uintptr_t)info_str);
        assert(nv_rs_modeset_validate_mode_index(&file, &p) == 0);
        assert(buf[0xd0U + 0U] == 0U && buf[0xd0U + 1U] == 0U);
        check_sync_range(buf + 0xd0U + 88U + 4U, 2U, 1U, 152000U, 152000U);
        check_zero_usage(buf + 0xd0U + 312U);
        u32 written = rd32(buf + 0xd0U + 308U);
        assert(written > 1U && info_str[written - 1U] == '\0');
        assert(strstr(info_str, "Mode is rejected:") != NULL);
    }

    /* 6. End-of-list & NULL pInfoString no-write cases (MAJOR 1). */
    {
        u8 buf[720], vbuf[640];
        char info_str[64];
        struct nv_rs_kms_ioctl_params p = { (uintptr_t)buf, 720U };
        struct nv_rs_kms_ioctl_params vp = { (uintptr_t)vbuf, 640U };

        /* Cmd 7 end-of-list with writable buffer: buffer untouched, end=1, written=0. */
        memset(buf, 0, sizeof(buf));
        memset(info_str, 0x7c, sizeof(info_str));
        wr32(buf + 0U, 1U); wr32(buf + 4U, 1U); wr32(buf + 8U, 4U);
        wr32(buf + 0xd0U - 20U, 99U);
        wr32(buf + 0xd0U - 16U, (u32)sizeof(info_str));
        wr64(buf + 0xd0U - 8U, (u64)(uintptr_t)info_str);
        assert(nv_rs_modeset_validate_mode_index(&file, &p) == 0);
        assert(buf[0xd0U + 0U] == 1U && buf[0xd0U + 1U] == 0U);
        assert(rd32(buf + 0xd0U + 308U) == 0U);
        for (u32 j = 0U; j < sizeof(info_str); j++)
            assert(info_str[j] == 0x7c);

        /* Cmd 7 end-of-list with NULL pInfoString & size=64 -> succeeds (no copy due). */
        wr64(buf + 0xd0U - 8U, 0ULL);
        assert(nv_rs_modeset_validate_mode_index(&file, &p) == 0);
        assert(buf[0xd0U + 0U] == 1U && rd32(buf + 0xd0U + 308U) == 0U);

        /* Cmd 8 with size=1 & NULL pInfoString -> succeeds (0 bytes due, nvkms-modepool.c:174). */
        memset(vbuf, 0, sizeof(vbuf));
        wr32(vbuf + 0U, 1U); wr32(vbuf + 4U, 1U); wr32(vbuf + 8U, 4U);
        seed_valid_mode_timings(vbuf + 0xc0U, 543500000ULL, 99990U,
                                3440U, 3488U, 3520U, 3576U,
                                1440U, 1443U, 1453U, 1520U,
                                0U, 0U, 1U, 0U, 0U, 1U, 0U);
        wr32(vbuf + 0x120U - 16U, 1U);
        wr64(vbuf + 0x120U - 8U, 0ULL);
        assert(nv_rs_modeset_validate_mode(&file, &vp) == 0);
        assert(vbuf[0x120U] == 1U && rd32(vbuf + 0x120U + 152U) == 0U);
    }

    /* 7. Prep failures, copy-out partial/full faults, NULL write-due, unknown dpy, OOM (MAJOR 1 & 7). */
    {
        u8 buf[720], vbuf[640];
        char tiny[64];
        struct nv_rs_kms_ioctl_params p = { (uintptr_t)buf, 720U };
        struct nv_rs_kms_ioctl_params vp = { (uintptr_t)vbuf, 640U };

        /* size == 0 with garbage pointer succeeds without touching pointer. */
        memset(buf, 0, sizeof(buf));
        wr32(buf + 0U, 1U); wr32(buf + 4U, 1U); wr32(buf + 8U, 4U);
        wr32(buf + 0xd0U - 16U, 0U);
        wr64(buf + 0xd0U - 8U, 0xdeadbeefULL);
        assert(nv_rs_modeset_validate_mode_index(&file, &p) == 0);
        assert(rd32(buf + 0xd0U + 308U) == 0U);

        /* Prep failure: size > 2048 -> -EPERM, stale reply bytes untouched. */
        memset(buf + 0xd0U, 0xa5, 0x200U);
        wr32(buf + 0xd0U - 16U, 2049U);
        wr64(buf + 0xd0U - 8U, (u64)(uintptr_t)tiny);
        assert(nv_rs_modeset_validate_mode_index(&file, &p) == -EPERM);
        for (u32 j = 0U; j < 0x200U; j++)
            assert(buf[0xd0U + j] == 0xa5);

        /* Prep failure: u64 pointer wraparound boundary -> -EPERM, stale reply untouched. */
        wr32(buf + 0xd0U - 16U, 32U);
        wr64(buf + 0xd0U - 8U, (~(u64)0) - 15ULL);
        assert(nv_rs_modeset_validate_mode_index(&file, &p) == -EPERM);
        for (u32 j = 0U; j < 0x200U; j++)
            assert(buf[0xd0U + j] == 0xa5);

        /* NULL pInfoString when bytes ARE due -> clears infoStringLenWritten=0, STILL writes
         * main reply over stale 0xa5 bytes, returns -EPERM. */
        wr32(buf + 0xd0U - 16U, 32U);
        wr64(buf + 0xd0U - 8U, 0ULL);
        assert(nv_rs_modeset_validate_mode_index(&file, &p) == -EPERM);
        assert(buf[0xd0U + 0U] == 0U && buf[0xd0U + 1U] == 1U);
        assert(rd32(buf + 0xd0U + 308U) == 0U);
        check_usage_layer(buf + 0xd0U + 312U, 0U, 1U, 1024U, 1U, 0x9ffffefffULL);

        /* Truncation with size=1 (cmd 7 writes NUL) and size=32. */
        memset(tiny, 0x5a, sizeof(tiny));
        wr32(buf + 0xd0U - 16U, 1U);
        wr64(buf + 0xd0U - 8U, (u64)(uintptr_t)tiny);
        assert(nv_rs_modeset_validate_mode_index(&file, &p) == 0);
        assert(rd32(buf + 0xd0U + 308U) == 1U && tiny[0] == '\0' && tiny[1] == 0x5a);

        memset(tiny, 0x5a, sizeof(tiny));
        wr32(buf + 0xd0U - 16U, 32U);
        wr64(buf + 0xd0U - 8U, (u64)(uintptr_t)tiny);
        assert(nv_rs_modeset_validate_mode_index(&file, &p) == 0);
        assert(rd32(buf + 0xd0U + 308U) == 32U && tiny[31] == '\0' && strlen(tiny) == 31U);

        /* Partial fault on pInfoString: clears infoStringLenWritten=0, STILL overwrites stale
         * main reply, returns -EPERM, zero leaks. */
        memset(buf + 0xd0U, 0xa5, 0x200U);
        memset(tiny, 0x5a, sizeof(tiny));
        fail_copy_to_addr = (uintptr_t)tiny;
        fail_copy_to_prefix = 8U;
        assert(nv_rs_modeset_validate_mode_index(&file, &p) == -EPERM);
        fail_copy_to_addr = 0U;
        fail_copy_to_prefix = 0U;
        assert(tiny[0] == '3' && tiny[8] == 0x5a); /* partial write observed */
        assert(buf[0xd0U + 0U] == 0U && buf[0xd0U + 1U] == 1U);
        assert(rd32(buf + 0xd0U + 308U) == 0U);
        assert(!allocated && !mock_kms.refs);

        /* Full fault on main reply copy -> returns -EPERM, zero leaks. */
        fail_copy_to_addr = (uintptr_t)(buf + 0xd0U);
        assert(nv_rs_modeset_validate_mode_index(&file, &p) == -EPERM);
        fail_copy_to_addr = 0U;
        assert(!allocated && !mock_kms.refs);

        /* Partial fault on main reply copy -> returns -EPERM, zero leaks. */
        memset(buf + 0xd0U, 0xa5, 0x200U);
        fail_copy_to_addr = (uintptr_t)(buf + 0xd0U);
        fail_copy_to_prefix = 16U;
        assert(nv_rs_modeset_validate_mode_index(&file, &p) == -EPERM);
        fail_copy_to_addr = 0U;
        fail_copy_to_prefix = 0U;
        assert(buf[0xd0U + 1U] == 1U && buf[0xd0U + 16U] == 0xa5);
        assert(!allocated && !mock_kms.refs);

        /* Unknown display ID in cmd 7 & cmd 8 after prep: writes ZEROED reply over stale
         * 0xa5 bytes and returns -EPERM (nvkms.c:2007-2015,2061-2069,5164-5217). */
        memset(buf, 0, sizeof(buf));
        wr32(buf + 0U, 1U); wr32(buf + 4U, 1U); wr32(buf + 8U, 8U);
        memset(buf + 0xd0U, 0xa5, 0x200U);
        assert(nv_rs_modeset_validate_mode_index(&file, &p) == -EPERM);
        for (u32 j = 0U; j < 0x200U; j++)
            assert(buf[0xd0U + j] == 0U);
        assert(!allocated && !mock_kms.refs);

        memset(vbuf, 0, sizeof(vbuf));
        wr32(vbuf + 0U, 1U); wr32(vbuf + 4U, 1U); wr32(vbuf + 8U, 8U);
        memset(vbuf + 0x120U, 0xa5, 0x160U);
        assert(nv_rs_modeset_validate_mode(&file, &vp) == -EPERM);
        for (u32 j = 0U; j < 0x160U; j++)
            assert(vbuf[0x120U + j] == 0U);
        assert(!allocated && !mock_kms.refs);

        /* Allocation failures on each kzalloc call in cmd 7 and cmd 8 return -ENOMEM cleanly. */
        memset(buf, 0, sizeof(buf));
        wr32(buf + 0U, 1U); wr32(buf + 4U, 1U); wr32(buf + 8U, 4U);
        wr32(buf + 0xd0U - 16U, 64U);
        wr64(buf + 0xd0U - 8U, (u64)(uintptr_t)tiny);
        for (int fail_idx = 1; fail_idx <= 4; fail_idx++) {
            alloc_seq = 0;
            alloc_fail_at = fail_idx;
            assert(nv_rs_modeset_validate_mode_index(&file, &p) == -ENOMEM);
            assert(!allocated && !mock_kms.refs && !file.lock && !nv_rs_kms_lock);
        }
        alloc_fail_at = 0;

        memset(vbuf, 0, sizeof(vbuf));
        wr32(vbuf + 0U, 1U); wr32(vbuf + 4U, 1U); wr32(vbuf + 8U, 4U);
        seed_valid_mode_timings(vbuf + 0xc0U, 543500000ULL, 99990U,
                                3440U, 3488U, 3520U, 3576U,
                                1440U, 1443U, 1453U, 1520U,
                                0U, 0U, 1U, 0U, 0U, 1U, 0U);
        wr32(vbuf + 0x120U - 16U, 64U);
        wr64(vbuf + 0x120U - 8U, (u64)(uintptr_t)tiny);
        for (int fail_idx = 1; fail_idx <= 4; fail_idx++) {
            alloc_seq = 0;
            alloc_fail_at = fail_idx;
            assert(nv_rs_modeset_validate_mode(&file, &vp) == -ENOMEM);
            assert(!allocated && !mock_kms.refs && !file.lock && !nv_rs_kms_lock);
        }
        alloc_fail_at = 0;
    }

    /* 8. Stock timing summary rounding, DoubleScan, HDMI 3D, UINT32_MAX refresh, 615 color reject (MINOR 6). */
    {
        u8 vbuf[640];
        char info_str[1024];
        struct nv_rs_kms_ioctl_params vp = { (uintptr_t)vbuf, 640U };

        /* Non-multiple-of-10 kHz clock 148506000 Hz -> 148.51 MHz, DoubleScan, UINT32_MAX refresh. */
        memset(vbuf, 0, sizeof(vbuf));
        memset(info_str, 0x5a, sizeof(info_str));
        wr32(vbuf + 0U, 1U); wr32(vbuf + 4U, 1U); wr32(vbuf + 8U, 4U);
        seed_valid_mode_timings(vbuf + 0xc0U, 148506000ULL, 0xffffffffU,
                                1920U, 2008U, 2052U, 2200U,
                                1080U, 1084U, 1089U, 1125U,
                                0U, 1U, 1U, 0U, 1U, 0U, 0U);
        wr32(vbuf + 0x120U - 16U, (u32)sizeof(info_str));
        wr64(vbuf + 0x120U - 8U, (u64)(uintptr_t)info_str);
        assert(nv_rs_modeset_validate_mode(&file, &vp) == 0);
        assert(vbuf[0x120U] == 1U);
        assert(strstr(info_str, "1920 x 1080 @ 4294967 Hz\n") != NULL);
        assert(strstr(info_str, "  Pixel Clock      : 148.51 MHz\n") != NULL);
        assert(strstr(info_str, "  Extra            : DoubleScan\n") != NULL);

        /* MAJOR 2: Interlaced frame-packed HDMI 3D is unconditionally rejected (both with
         * DoubleScan set and clear): ioctl succeeds, valid=0, all 192 usage bytes 0, timing
         * summary retained, and stock rejection line logged (nvkms-modepool.c:1535-1539). */
        for (u8 dscan = 0U; dscan <= 1U; dscan++) {
            memset(vbuf, 0, sizeof(vbuf));
            memset(info_str, 0x5a, sizeof(info_str));
            wr32(vbuf + 0U, 1U); wr32(vbuf + 4U, 1U); wr32(vbuf + 8U, 4U);
            seed_valid_mode_timings(vbuf + 0xc0U, 148500000ULL, 47952U,
                                    1920U, 2008U, 2052U, 2200U,
                                    1080U, 1084U, 1089U, 1125U,
                                    1U, dscan, 1U, 0U, 1U, 0U, 1U);
            wr32(vbuf + 0x120U - 16U, (u32)sizeof(info_str));
            wr64(vbuf + 0x120U - 8U, (u64)(uintptr_t)info_str);
            check_cmd8_rejected(&file, &vp, vbuf + 0x120U);
            assert(strstr(info_str, "1920 x 1080 @ 48 Hz (HDMI 3D)\n") != NULL);
            assert(strstr(info_str, "  Pixel Clock      : 74.25 MHz (HDMI 3D)\n") != NULL);
            assert(strstr(info_str, dscan ? "  Extra            : Interlace DoubleScan\n"
                                          : "  Extra            : Interlace\n") != NULL);
            assert(strstr(info_str, "Mode is rejected: Interlaced frame packed HDMI 3D modes are not supported..\n") != NULL);
            assert(rd32(vbuf + 0x120U + 152U) == (u32)(strlen(info_str) + 1U));
        }

        /* Progressive HDMI 3D: valid=1, layers populated, pixel clock halved to 74.25 MHz (HDMI 3D). */
        memset(vbuf, 0, sizeof(vbuf));
        memset(info_str, 0x5a, sizeof(info_str));
        wr32(vbuf + 0U, 1U); wr32(vbuf + 4U, 1U); wr32(vbuf + 8U, 4U);
        seed_valid_mode_timings(vbuf + 0xc0U, 148500000ULL, 24000U,
                                1920U, 2008U, 2052U, 2200U,
                                1080U, 1084U, 1089U, 1125U,
                                0U, 0U, 1U, 0U, 1U, 0U, 1U);
        wr32(vbuf + 0x120U - 16U, (u32)sizeof(info_str));
        wr64(vbuf + 0x120U - 8U, (u64)(uintptr_t)info_str);
        assert(nv_rs_modeset_validate_mode(&file, &vp) == 0);
        assert(vbuf[0x120U] == 1U);
        for (u32 layer = 0U; layer < 8U; layer++)
            check_usage_layer(vbuf + 0x120U + 160U, layer, 1U, 1024U, 1U, 0x9ffffefffULL);
        assert(strstr(info_str, "1920 x 1080 @ 24 Hz (HDMI 3D)\n") != NULL);
        assert(strstr(info_str, "  Pixel Clock      : 74.25 MHz (HDMI 3D)\n") != NULL);
        assert(strstr(info_str, "Mode is rejected") == NULL);

        /* 615 ABI rejected output color: valid=0, modeUsage zeroed, infoString explains rejection. */
        {
            u8 vbuf615[656];
            char info615[512];
            struct nv_rs_kms_ioctl_params vp615 = { (uintptr_t)vbuf615, sizeof(vbuf615) };

            file.abi = NV_RS_KMS_CLIENT_615;
            memset(vbuf615, 0, sizeof(vbuf615));
            memset(info615, 0x5a, sizeof(info615));
            wr32(vbuf615 + 0U, 1U); wr32(vbuf615 + 4U, 1U); wr32(vbuf615 + 8U, 4U);
            vbuf615[0xbcU + 0U] = 99U; /* triggers mock output_bpc -EINVAL */
            vbuf615[0xbcU + 4U] = 1U;
            seed_valid_mode_timings(vbuf615 + 0xd0U, 543500000ULL, 99990U,
                                    3440U, 3488U, 3520U, 3576U,
                                    1440U, 1443U, 1453U, 1520U,
                                    0U, 0U, 1U, 0U, 0U, 1U, 0U);
            wr32(vbuf615 + 0x130U - 16U, (u32)sizeof(info615));
            wr64(vbuf615 + 0x130U - 8U, (u64)(uintptr_t)info615);
            check_cmd8_rejected(&file, &vp615, vbuf615 + 0x130U);
            assert(strstr(info615, "Requested output color is unsupported") != NULL);
            file.abi = NV_RS_KMS_CLIENT_580;
        }

        /* Over-limit htotal/vtotal (> 0x7fff, modes.rs:265-267) on cmd 8 -> valid=0, modeUsage zeroed. */
        {
            const u16 bad_totals[2][2] = { { 32768U, 1125U }, { 2200U, 32768U } };

            for (u32 k = 0U; k < 2U; k++) {
                memset(vbuf, 0, sizeof(vbuf));
                memset(vbuf + 0x120U, 0xa5, 0x160U);
                wr32(vbuf + 0U, 1U); wr32(vbuf + 4U, 1U); wr32(vbuf + 8U, 4U);
                seed_valid_mode_timings(vbuf + 0xc0U, 148500000ULL, 60000U,
                                        1920U, 2008U, 2052U, bad_totals[k][0],
                                        1080U, 1084U, 1089U, bad_totals[k][1],
                                        0U, 0U, 1U, 0U, 1U, 0U, 0U);
                check_cmd8_rejected(&file, &vp, vbuf + 0x120U);
            }
        }
    }

    assert(!allocated && !mock_kms.refs && !file.lock && !nv_rs_kms_lock);
    return 0;
}
"""


class ValidateModeReplyTests(unittest.TestCase):
    def test_validate_mode_reply_parity(self):
        source = (DRIVER / "nvidia_rs_modeset.c").read_text()
        abi = (DRIVER / "nv_rs_kms_abi.h").read_text()

        defines = extract_client_and_color_defines(source)
        functions = "\n".join(extract_function(source, start) for start in (
            "static u32 nv_rs_kms_client_disp(",
            "static int nv_rs_modeset_dpy_index_locked(",
            "static bool nv_rs_frequency_in_ranges(",
            "static bool nv_rs_modeset_check_mode_validation(",
            "static void nv_rs_modeset_encode_nv_mode_timings(",
            "static struct nv_rs_kms_device *nv_rs_modeset_get_dpy(",
            "static bool nv_rs_modeset_output_color_valid(",
            "static long nv_rs_modeset_copy_validate_reply(",
            "static long nv_rs_modeset_validate_begin(",
            "static int nv_rs_modeset_validate_alloc_info(",
            "static long nv_rs_modeset_validate_finish(",
            "static long nv_rs_modeset_validate_mode_index(",
            "static long nv_rs_modeset_validate_mode(",
        ))
        parts = (
            MOCK,
            extract_c_block(abi, "enum nv_rs_kms_connector_type {"),
            extract_c_block(abi, "struct nv_rs_kms_connector_info {"),
            extract_c_block(abi, "struct nv_rs_kms_mode_timings {"),
            extract_c_block(source, "struct nv_rs_nvkms_mode_timing {"),
            extract_c_block(source, "struct nv_rs_modeset_validate_ctx {"),
            defines,
            FIXTURE,
            functions,
            CASES,
        )
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "probe"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", f"-I{DRIVER}", "-x", "c", "-", "-o", str(probe)],
                input="\n".join(parts),
                text=True,
                check=True,
                timeout=60,
            )
            run_probe(probe, "modeset_validate_mode_reply", cwd=tmp)


if __name__ == "__main__":
    unittest.main()
