"""Compiled-C regression tests for NVDisplay window surface validation (#2492).

Verifies stock 580.178.04 parity in nvidia_rs_modeset.c across all eight
NVDisplay Core/Window pairs (seven distinct Window classes: Volta NVC37E,
Turing NVC57E, Ampere/Ada NVC67E, Blackwell NVC97E..NVCC7E):
1. nvdisp_fourcc_to_hw_fmt() maps the nine advertised single-plane RGB formats
   (including XBGR2101010 -> 0x22 on NVC37E vs 0xd1 on NVC57E+) and returns 0
   for genuinely unknown fourccs as well as formats outside this implementation's
   local RGB subset (YUV/1555, stock divergence SD-4866).
2. nvdisp_win_resolve_src_rect() rejects NULL arguments, zero/oversized surface
   dimensions (> 0xffff), UINT_MAX origins/extents, and out-of-range crops while
   accepting exact last-pixel crops.
3. kms_hw_commit_head() rejects backed zero-width/zero-height commits before
   window-off (while still turning the window off for genuine no-primary commits),
   enforces 256B linear pitch alignment (max 0x7ff00) vs 64B BL pitch alignment
   (max 0x7ffc0), preserves 32x32 pitch=128->256 cursor normalization and
   imported implicit BL parameters, validates full pitched extent (including
   over-4-GiB extents) and 1 KiB offset alignment, and accepts only strict
   device-advertised modifiers — all atomically before Core/Window mutation.
4. NVDISP_WIN_SET_SIZE preserves all 16 width/height bits on NVC57E..NVCC7E.
"""

import sys
import unittest
from pathlib import Path

if str(Path(__file__).resolve().parent) not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
from _modeset_source import (
    KMS_FAIL_NOOP_STUB,
    KMS_DP_SLEEP_RESTORE_STUBS,
    KMS_HDMI_COMMIT_NOOP_STUBS,
    KMS_HW_DETACH_HEAD_CORE_STUB,
    KMS_HW_QUIESCE_HEADS_FOR_ENABLE_STUB,
    REPO_ROOT,
    compile_and_run_c,
    extract_block,
    extract_function,
)

MODESET_SOURCE = REPO_ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"

# Host-C fixture declarations below mirror only the minimal kernel KMS types and
# helper stubs needed to compile the extracted driver functions on the host without
# kernel headers (AGENTS.md §4).
HARNESS_PREFIX = r"""
#include <assert.h>
#include <errno.h>
#include <limits.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef int32_t s32;
typedef uint64_t u64;

#define __iomem
#define BIT(n) (1U << (n))
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define min_t(type, a, b) ((type)(a) < (type)(b) ? (type)(a) : (type)(b))
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define pr_warn_ratelimited(...) ((void)0)
#define pr_info(...) ((void)0)
#define pr_warn(...) ((void)0)
#define udelay(us) ((void)(us))
#define msleep(ms) ((void)(ms))

#define __KERNEL__ 1
#define NV_RS_KMS_MAX_HEADS 8U
#define NV_RS_KMS_ELD_MAX_BYTES 96U
#define NV_RS_KMS_CONN_DP 1U
#define NV_RS_KMS_CONN_HDMI 2U
#define NV_RS_KMS_CONN_EDP 3U

static bool ca_multi = false;
static bool ca_rgb8 = false;
static u64 div_u64(u64 a, u32 b) { return a / b; }
static u32 readl(const void *p) { (void)p; return 0U; }

/* Extracted directly from nvidia_rs_modeset.c below: */
__EXTRACTED_DEFINES__

struct nv_rs_kms_mode_timings {
    u32 pixel_clock_khz, hdisplay, hsync_start, hsync_end, htotal;
    u32 vdisplay, vsync_start, vsync_end, vtotal, flags;
};

struct nv_rs_kms_memory {
    u64 handle_id;
    u64 size;
    u8 block_linear;
    u8 is_vidmem;
    u8 has_surface_params;
    bool no_scanout;
    void *pages;
    u32 rm_mem_handle;
    u32 surface_layout;
    u32 log2_gobs_per_block_y;
    u32 pitch_in_blocks;
    u64 vram_offset;
    u32 rm_ctxdma_handle;
};

#include "nv_rs_surface_valid.h"

struct nv_rs_kms_mem_entry {
    u32 pad;
    struct nv_rs_kms_memory mem;
    u8 scanout_vram_valid;
};

struct nv_rs_modeset_dma_buf { void *cpu_va; };

struct nv_rs_dp_dsc_plan {
    u8 dsc_enabled;
    u32 dsc_ctrl_val;
    u32 dsc_pps_ctrl_val;
    u32 dsc_pps_head_val;
    u32 pps[NVDISP_HEAD_DSC_PPS_DWORDS];
};

struct nv_rs_kms_head_state {
    u8 active;
    u32 dpy_id, flip_seq;
    bool hw_win_off, hw_win_off_unconfirmed;
    bool hw_active, hw_detach_pending, hw_disable_cleanup_pending;
    bool hw_dsc_enabled, hw_10bpc, crc_notifier_ready, hw_audio_active;
    u32 hw_dpy_id, hw_pending_cleanup_dpy_mask, hw_sor, hw_sor_proto;
    u32 hw_cursor_w, hw_fb_format, crc_notifier_ctxdma;
    u32 hw_audio_dpy_id, hw_audio_cleanup_mask, hw_audio_cleanup_dpy_id;
    int vblank_irq_slot;
    bool vblank_irq_armed;
    u8 hw_audio_eld[NV_RS_KMS_ELD_MAX_BYTES], hw_audio_eld_len, hw_audio_max_freq;
    u64 hw_cursor_handle_id;
    struct nv_rs_kms_mode_timings mode, hw_mode;
    struct nv_rs_dp_dsc_plan hw_dsc_plan, pending_dsc_plan;
};

struct nv_rs_kms_device {
    bool rm_open;
    u32 gpu_id;
    bool rm_disp_ready, connector_probe_ok, has_physical_connectors, hw_channels_ready;
    bool dp_manual_enabled;
    u32 h_client;
    u32 ca_boot_dpy, ca_boot_head, ca_boot_sor, num_heads;
    struct {
        u32 core_channel_class;
        u32 window_channel_class;
        u32 cursor_channel_class;
        u32 max_sors;
        u8 generic_page_kind;
        u8 page_kind_generation;
        u8 sector_layout;
        bool is_gsp_rm;
    } caps;
    void __iomem *disp_bar0;
    bool notify_ready;
    struct nv_rs_modeset_dma_buf core_pb, win_pb[NV_RS_KMS_MAX_HEADS];
    u32 core_put, win_put[NV_RS_KMS_MAX_HEADS];
    bool win_ready[NV_RS_KMS_MAX_HEADS], cursor_ready[NV_RS_KMS_MAX_HEADS];
    u32 dsc_teardown_sink_mask, dsc_teardown_fec_mask, dsc_teardown_fec_ready_mask;
    u32 dsc_disconnected_mask, hdmi_pending_disable_mask;
    u64 dsc_teardown_gen;
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
};

struct nv_rs_kms_head_commit {
    u32 head, dpy_id, connector_type, sor_index;
    u8 enable, tearing;
    struct nv_rs_kms_mode_timings mode;
    struct nv_rs_kms_memory *primary_mem;
    u64 primary_dma_addr;
    u32 fb_width, fb_height, fb_pitch, fb_format, fb_offset;
    u64 fb_modifier;
    u32 src_x, src_y, src_w, src_h;
    struct nv_rs_kms_memory *cursor_mem;
    s32 cursor_x, cursor_y;
    u32 cursor_w, cursor_h;
    u8 audio_eld[NV_RS_KMS_ELD_MAX_BYTES], audio_eld_len, audio_max_freq;
};

struct ca_boot_state { u32 sor, window, display, cursor; };

static u32 core_kickoffs = 0;
static u32 win_kickoffs = 0;
static u32 win_off_calls = 0;
static u32 link_train_calls = 0;
static u32 make_room_calls = 0;
static struct { u32 m, d; } win_log[64];
static u32 win_log_n = 0;

static void reset_logs(void) {
    core_kickoffs = 0;
    win_kickoffs = 0;
    win_off_calls = 0;
    link_train_calls = 0;
    make_room_calls = 0;
    win_log_n = 0;
    memset(win_log, 0, sizeof(win_log));
}

static bool win_log_find(u32 method, u32 *out_data) {
    for (u32 i = 0; i < win_log_n; i++) {
        if (win_log[i].m == method) {
            if (out_data)
                *out_data = win_log[i].d;
            return true;
        }
    }
    return false;
}

static bool nvdisp_core_is_c9_plus(const struct nv_rs_kms_device *dev) {
    return dev->caps.core_channel_class >= 0xc97dU;
}
static u32 nvdisp_head_base(const struct nv_rs_kms_device *dev, u32 head) {
    return NVDISP_CORE_HEAD_BASE + head * (nvdisp_core_is_c9_plus(dev) ? 0x800U : 0x400U);
}
static bool nvdisp_pb_make_room(void *c, struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 n) {
    (void)c; (void)pb; (void)put; (void)n;
    make_room_calls++;
    return true;
}
static void nvdisp_pb_push1(struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 m, u32 d) {
    if (pb->cpu_va == (void *)(uintptr_t)0x2000 && win_log_n < ARRAY_SIZE(win_log)) {
        win_log[win_log_n].m = m;
        win_log[win_log_n].d = d;
        win_log_n++;
    }
    *put += 8U;
}
static void nvdisp_pb_kickoff(void *c, u32 put) {
    (void)put;
    if (c == (void *)(uintptr_t)0x100000)
        core_kickoffs++;
    else
        win_kickoffs++;
}
static void kms_hw_push_window_off(struct nv_rs_kms_device *d, u32 h) {
    (void)d; (void)h;
    win_off_calls++;
}
static void kms_hw_kick_window_update(struct nv_rs_kms_device *d, u32 h, void *ctrl, bool off) {
    d->heads[h].hw_win_off = off;
    nvdisp_pb_push1(&d->win_pb[h], &d->win_put[h], NVDISP_WIN_UPDATE, 1U);
    nvdisp_pb_kickoff(ctrl, d->win_put[h]);
}
__KMS_HW_DETACH_HEAD_CORE_STUB__
static void kms_audio_disable_head(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, bool pre) {
    (void)d; (void)hs; (void)pre;
}
static void kms_audio_enable_head(struct nv_rs_kms_device *d, u32 h, struct nv_rs_kms_head_state *hs,
                                  const struct nv_rs_kms_head_commit *c) {
    (void)d; (void)h; (void)hs; (void)c;
}
static bool kms_dp_drain_head_pending_mask(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, u32 m) {
    (void)d; (void)hs; (void)m; return true;
}
static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *d, u32 a, u32 b, u32 c) {
    (void)d; (void)a; (void)b; (void)c;
}
static u32 kms_dp_pending_dsc_mask(const struct nv_rs_kms_device *d) { (void)d; return 0U; }
static bool kms_dp_teardown_dsc_gsp(struct nv_rs_kms_device *d, u32 dpy) { (void)d; (void)dpy; return true; }
static void kms_dp_update_head_cleanup(struct nv_rs_kms_head_state *hs, u32 a, u32 b) {
    (void)hs; (void)a; (void)b;
}
static bool ca_use_rgb8(const struct nv_rs_kms_device *d, u32 dpy, u32 ct) {
    (void)d; (void)dpy; (void)ct; return false;
}
static int kms_validate_output_bpc_locked(struct nv_rs_kms_device *d, u32 dpy, u32 ct, u32 sor,
                                          const struct nv_rs_kms_mode_timings *m, u32 fmt, bool *out_10bpc) {
    (void)d; (void)dpy; (void)ct; (void)sor; (void)m; (void)fmt;
    if (out_10bpc)
        *out_10bpc = false;
    return 0;
}
static int ca_check_route(const struct nv_rs_kms_device *d, u32 dpy, u32 h) {
    (void)d; (void)dpy; (void)h; return 0;
}
static bool ca_firmware_head(const struct nv_rs_kms_device *d, u32 h) {
    (void)d; (void)h; return false;
}
static bool ca_dp_route_matches(u32 ctrl, u32 h) { (void)ctrl; (void)h; return false; }
static int ca_secondary_tile(void __iomem *core, u32 h, u32 win) {
    (void)core; (void)h; (void)win; return 0;
}
static void ca_restore_boot(struct nv_rs_kms_device *d, u32 h, const struct ca_boot_state *b) {
    (void)d; (void)h; (void)b;
}
static void ca_independent_core_update(struct nv_rs_kms_device *d, u32 h) { (void)d; (void)h; }
__KMS_HW_QUIESCE_HEADS_FOR_ENABLE_STUB__
static void kms_dp_clear_disconnected(struct nv_rs_kms_device *d, u32 dpy) { (void)d; (void)dpy; }
__KMS_DP_SLEEP_RESTORE_STUBS__
static void kms_dp_record_rollback_cleanup(struct nv_rs_kms_device *d,
                                           struct nv_rs_kms_head_state *hs, u32 dpy) {
    (void)d; (void)hs; (void)dpy;
}
static u32 kms_assign_sor_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 fb) { (void)d; (void)dpy; return fb; }
static u32 kms_query_or_protocol_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 ct, u64 hz) {
    (void)d; (void)dpy; (void)ct; (void)hz; return NVDISP_SOR_PROTO_DP_A;
}
static bool kms_train_dp_link_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 sor, u32 h, u32 p,
                                  const struct nv_rs_kms_mode_timings *m, u64 hz, bool bpc10,
                                  bool prev_dsc, struct nv_rs_dp_dsc_plan *out_plan) {
    (void)d; (void)dpy; (void)sor; (void)h; (void)p; (void)m; (void)hz; (void)bpc10; (void)prev_dsc;
    link_train_calls++;
    memset(out_plan, 0, sizeof(*out_plan));
    return true;
}
__KMS_FAIL_NOOP_STUB__
__KMS_HDMI_COMMIT_NOOP_STUBS__
static void kms_hw_push_dsc_core(struct nv_rs_kms_device *d, u32 hbase, const struct nv_rs_dp_dsc_plan *p) {
    (void)d; (void)hbase; (void)p;
}
static void kms_hw_push_cursor_core(struct nv_rs_kms_device *d, u32 hbase, const struct nv_rs_kms_head_commit *c) {
    (void)d; (void)hbase; (void)c;
}
static bool kms_wait_core_idle_gsp(struct nv_rs_kms_device *d) { (void)d; return true; }
static void kms_send_hdmi_packets_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 h) { (void)d; (void)dpy; (void)h; }
static bool kms_rearm_head_vblank_irq(struct nv_rs_kms_device *d, u32 h) { (void)d; (void)h; return true; }
static void kms_hw_cursor_imm_move(struct nv_rs_kms_device *d, u32 h, s32 x, s32 y) {
    (void)d; (void)h; (void)x; (void)y;
}
"""


HARNESS_MAIN = r"""
static void init_dev(struct nv_rs_kms_device *dev, u32 core_cls, u32 win_cls) {
    bool is_volta = (win_cls == 0xc37eU);
    memset(dev, 0, sizeof(*dev));
    dev->rm_disp_ready = true;
    dev->connector_probe_ok = true;
    dev->has_physical_connectors = true;
    dev->hw_channels_ready = true;
    dev->num_heads = 4U;
    dev->caps.core_channel_class = core_cls;
    dev->caps.window_channel_class = win_cls;
    dev->caps.max_sors = 4U;
    dev->caps.generic_page_kind = is_volta ? 0xfeU : 0x06U;
    dev->caps.page_kind_generation = is_volta ? 0U : 2U;
    dev->caps.sector_layout = 1U;
    dev->disp_bar0 = (void *)(uintptr_t)0x100000;
    dev->core_pb.cpu_va = (void *)(uintptr_t)0x1000;
    dev->win_ready[0] = true;
    dev->win_pb[0].cpu_va = (void *)(uintptr_t)0x2000;
}

static struct nv_rs_kms_head_commit make_commit(struct nv_rs_kms_memory *mem) {
    struct nv_rs_kms_head_commit c;
    memset(&c, 0, sizeof(c));
    c.head = 0U;
    c.enable = 1U;
    c.dpy_id = 0x2000U;
    c.connector_type = NV_RS_KMS_CONN_DP;
    c.sor_index = 0U;
    c.mode.pixel_clock_khz = 148500U;
    c.mode.hdisplay = 1920U;
    c.mode.hsync_start = 2008U;
    c.mode.hsync_end = 2052U;
    c.mode.htotal = 2200U;
    c.mode.vdisplay = 1080U;
    c.mode.vsync_start = 1084U;
    c.mode.vsync_end = 1089U;
    c.mode.vtotal = 1125U;
    c.primary_mem = mem;
    c.fb_width = 1920U;
    c.fb_height = 1080U;
    c.fb_pitch = 1920U * 4U;
    c.fb_format = NV_DRM_FMT_XRGB8888;
    c.fb_modifier = 0ULL;
    c.fb_offset = 0U;
    return c;
}

static void assert_rejected_atomically(struct nv_rs_kms_device *dev,
                                       const struct nv_rs_kms_head_commit *c) {
    struct nv_rs_kms_head_state before = dev->heads[0];
    u32 core_put_before = dev->core_put;
    u32 win_put_before = dev->win_put[0];

    reset_logs();
    assert(kms_hw_commit_head(dev, c, NULL, NULL) == -EINVAL);
    assert(make_room_calls == 0U);
    assert(core_kickoffs == 0U);
    assert(win_kickoffs == 0U);
    assert(win_off_calls == 0U);
    assert(link_train_calls == 0U);
    assert(win_log_n == 0U);
    assert(dev->core_put == core_put_before);
    assert(dev->win_put[0] == win_put_before);
    assert(memcmp(&dev->heads[0], &before, sizeof(before)) == 0);
}

int main(void) {
    static const struct { u32 core_cls, win_cls; } classes[] = {
        { 0xc37dU, 0xc37eU }, /* Volta */
        { 0xc57dU, 0xc57eU }, /* Turing */
        { 0xc67dU, 0xc67eU }, /* Ampere */
        { 0xc77dU, 0xc67eU }, /* Ada (shares NVC67E Window class) */
        { 0xc97dU, 0xc97eU }, /* Blackwell GB10x */
        { 0xca7dU, 0xca7eU }, /* Blackwell GB20x */
        { 0xcb7dU, 0xcb7eU }, /* Blackwell+ CB */
        { 0xcc7dU, 0xcc7eU }, /* Blackwell+ CC */
    };

    /* 1. Direct nvdisp_fourcc_to_hw_fmt() checks across all eight pairs. */
    for (size_t i = 0; i < ARRAY_SIZE(classes); i++) {
        u32 wcls = classes[i].win_cls;
        assert(nvdisp_fourcc_to_hw_fmt(wcls, NV_DRM_FMT_RGB565) == 0xe8U);
        assert(nvdisp_fourcc_to_hw_fmt(wcls, NV_DRM_FMT_ARGB8888) == 0xcfU);
        assert(nvdisp_fourcc_to_hw_fmt(wcls, NV_DRM_FMT_XRGB8888) == 0xe6U);
        assert(nvdisp_fourcc_to_hw_fmt(wcls, NV_DRM_FMT_ABGR8888) == 0xd5U);
        assert(nvdisp_fourcc_to_hw_fmt(wcls, NV_DRM_FMT_XBGR8888) == 0xf9U);
        assert(nvdisp_fourcc_to_hw_fmt(wcls, NV_DRM_FMT_ABGR2101010) == 0xd1U);
        assert(nvdisp_fourcc_to_hw_fmt(wcls, NV_DRM_FMT_XBGR2101010) ==
               ((wcls == 0xc37eU) ? 0x22U : 0xd1U));
        assert(nvdisp_fourcc_to_hw_fmt(wcls, NV_DRM_FMT_ABGR16161616F) == 0xcaU);
        assert(nvdisp_fourcc_to_hw_fmt(wcls, NV_DRM_FMT_XBGR16161616F) == 0xcaU);

        /* Genuinely unknown / invalid fourccs return 0 (never silent 0xe6). */
        assert(nvdisp_fourcc_to_hw_fmt(wcls, 0U) == 0U);
        assert(nvdisp_fourcc_to_hw_fmt(wcls, 0xffffffffU) == 0U);
        assert(nvdisp_fourcc_to_hw_fmt(wcls, NV_FOURCC('B', 'A', 'D', '!')) == 0U);

        /* Valid DRM fourccs unmapped by both stock 580 and this driver (stock
         * maps AB30/XB30 rather than AR30/XR30, and has no C8 DRM mapping). */
        assert(nvdisp_fourcc_to_hw_fmt(wcls, NV_FOURCC('C', '8', ' ', ' ')) == 0U);
        assert(nvdisp_fourcc_to_hw_fmt(wcls, NV_FOURCC('A', 'R', '3', '0')) == 0U);
        assert(nvdisp_fourcc_to_hw_fmt(wcls, NV_FOURCC('X', 'R', '3', '0')) == 0U);

        /* Formats supported on stock NVDisplay but outside this implementation's
         * 9-format RGB subset (stock divergence SD-4866) are also cleanly rejected. */
        assert(nvdisp_fourcc_to_hw_fmt(wcls, NV_FOURCC('N', 'V', '1', '2')) == 0U);
        assert(nvdisp_fourcc_to_hw_fmt(wcls, NV_FOURCC('Y', 'U', 'Y', 'V')) == 0U);
        assert(nvdisp_fourcc_to_hw_fmt(wcls, NV_FOURCC('A', 'R', '1', '5')) == 0U);
    }

    /* 2. Direct nvdisp_win_resolve_src_rect() NULL, 16-bit surface, and UINT_MAX boundary checks. */
    {
        u32 xy = 0U, wh = 0U;
        struct nv_rs_kms_head_commit c;
        memset(&c, 0, sizeof(c));
        assert(nvdisp_win_resolve_src_rect(NULL, &xy, &wh) == -EINVAL);
        assert(nvdisp_win_resolve_src_rect(&c, NULL, &wh) == -EINVAL);
        assert(nvdisp_win_resolve_src_rect(&c, &xy, NULL) == -EINVAL);
        assert(nvdisp_win_resolve_src_rect(&c, &xy, &wh) == -EINVAL);

        c.fb_width = 0x10000U; c.fb_height = 1080U; c.src_w = 1920U; c.src_h = 1080U;
        assert(nvdisp_win_resolve_src_rect(&c, &xy, &wh) == -EINVAL);
        c.fb_width = 1920U; c.fb_height = 0x10000U; c.src_w = 1920U; c.src_h = 1080U;
        assert(nvdisp_win_resolve_src_rect(&c, &xy, &wh) == -EINVAL);

        /* UINT_MAX origins and extents must not wrap into valid coordinates. */
        c.fb_width = 1920U; c.fb_height = 1080U;
        c.src_x = UINT_MAX; c.src_y = 0U; c.src_w = 1U; c.src_h = 1U;
        assert(nvdisp_win_resolve_src_rect(&c, &xy, &wh) == -EINVAL);
        c.src_x = 0U; c.src_y = UINT_MAX; c.src_w = 1U; c.src_h = 1U;
        assert(nvdisp_win_resolve_src_rect(&c, &xy, &wh) == -EINVAL);
        c.src_x = 0U; c.src_y = 0U; c.src_w = UINT_MAX; c.src_h = 1U;
        assert(nvdisp_win_resolve_src_rect(&c, &xy, &wh) == -EINVAL);
        c.src_x = 0U; c.src_y = 0U; c.src_w = 1U; c.src_h = UINT_MAX;
        assert(nvdisp_win_resolve_src_rect(&c, &xy, &wh) == -EINVAL);

        /* Exact last-pixel crop passes; 1 pixel beyond fails. */
        c.fb_width = 0xffffU; c.fb_height = 0xffffU;
        c.src_x = 0xffffU - 1920U; c.src_y = 0xffffU - 1080U;
        c.src_w = 1920U; c.src_h = 1080U;
        assert(nvdisp_win_resolve_src_rect(&c, &xy, &wh) == 0);
        assert(xy == (((0xffffU - 1080U) << 16) | (0xffffU - 1920U)));
        assert(wh == ((1080U << 16) | 1920U));
        c.src_x = 0xffffU - 1919U;
        assert(nvdisp_win_resolve_src_rect(&c, &xy, &wh) == -EINVAL);
        c.src_x = 0xffffU - 1920U; c.src_y = 0xffffU - 1079U;
        assert(nvdisp_win_resolve_src_rect(&c, &xy, &wh) == -EINVAL);

        /* Full-FB 32768px exceeds 15-bit SET_SIZE_IN_WIDTH, so src_w=0 fails. */
        c.fb_width = 0x8000U; c.fb_height = 1080U; c.src_x = 0U; c.src_y = 0U;
        c.src_w = 0U; c.src_h = 0U;
        assert(nvdisp_win_resolve_src_rect(&c, &xy, &wh) == -EINVAL);
    }

    /* 3. End-to-end kms_hw_commit_head() checks across every NVDisplay generation. */
    for (size_t i = 0; i < ARRAY_SIZE(classes); i++) {
        struct nv_rs_kms_device dev;
        struct nv_rs_kms_mem_entry fb_entry = {
            .mem = {
                .handle_id = 1U,
                .size = 16ULL * 1024ULL * 1024ULL * 1024ULL, /* 16 GiB for wide/max tests */
                .is_vidmem = 1U,
                .vram_offset = 0x100000ULL,
                .rm_ctxdma_handle = 0x5678U,
            },
            .scanout_vram_valid = 1U,
        };
        struct nv_rs_kms_head_commit c;
        u32 val = 0U;
        bool is_volta = (classes[i].win_cls == 0xc37eU);
        u64 dev_bl_h4 = nv_rs_surface_encode_bl_mod(
            0U, 1U, is_volta ? 0U : 2U, is_volta ? 0xfeU : 0x06U, 4U);

        init_dev(&dev, classes[i].core_cls, classes[i].win_cls);

        /* Establish an active head first so every rejection below also proves the
         * active head is never detached, blanked, retrained, or mutated on -EINVAL. */
        c = make_commit(&fb_entry.mem);
        reset_logs();
        assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
        assert(dev.heads[0].hw_active && core_kickoffs == 1U && win_kickoffs == 1U);
        assert(win_log_find(NVDISP_WIN_SET_PARAMS, &val) && val == 0xe6U);
        assert(win_log_find(NVDISP_WIN_SET_SIZE, &val) && val == ((1080U << 16) | 1920U));

        /* 3a. Backed zero-width / zero-height commits must NEVER bypass validation
         *     and blank the active window via win_off (memory AND DMA-only backing). */
        c = make_commit(&fb_entry.mem);
        c.mode.hdisplay = 2560U; /* pending mode change must not enter Core either */
        c.fb_width = 0U;
        assert_rejected_atomically(&dev, &c);
        c = make_commit(&fb_entry.mem);
        c.mode.hdisplay = 2560U;
        c.fb_height = 0U;
        assert_rejected_atomically(&dev, &c);

        c = make_commit(NULL);
        c.primary_dma_addr = 0x200000ULL;
        c.mode.hdisplay = 2560U;
        c.fb_width = 0U;
        assert_rejected_atomically(&dev, &c);
        c = make_commit(NULL);
        c.primary_dma_addr = 0x200000ULL;
        c.mode.hdisplay = 2560U;
        c.fb_height = 0U;
        assert_rejected_atomically(&dev, &c);

        /* 3b. Unknown fourccs, unmapped DRM fourccs (AR30), and local-subset
         *     omissions (NV12, SD-4866) fail atomically even on a mode change. */
        c = make_commit(&fb_entry.mem);
        c.mode.hdisplay = 2560U;
        c.fb_format = 0U;
        assert_rejected_atomically(&dev, &c);
        c.fb_format = NV_FOURCC('B', 'A', 'D', '!');
        assert_rejected_atomically(&dev, &c);
        c.fb_format = NV_FOURCC('A', 'R', '3', '0'); /* valid DRM format unmapped by stock 580 */
        assert_rejected_atomically(&dev, &c);
        c.fb_format = NV_FOURCC('N', 'V', '1', '2'); /* local-subset SD-4866 */
        assert_rejected_atomically(&dev, &c);

        /* 3c. XBGR2101010 uses 0x22 on Volta C37E and 0xd1 on Turing+ C57E..CC7E. */
        c = make_commit(&fb_entry.mem);
        c.fb_format = NV_DRM_FMT_XBGR2101010;
        reset_logs();
        assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
        assert(win_log_find(NVDISP_WIN_SET_PARAMS, &val) &&
               val == (is_volta ? 0x22U : 0xd1U));

        /* 3d. Class-specific surface width/height limits and 16-bit SET_SIZE encoding. */
        c = make_commit(&fb_entry.mem);
        c.fb_format = NV_DRM_FMT_RGB565; /* 2 Bpp */
        c.src_w = 1920U;
        c.src_h = 1080U;

        /* Volta max 0x7fff (32767) passes on all classes. */
        c.fb_width = 0x7fffU;
        c.fb_height = 1080U;
        c.fb_pitch = 0x10000U; /* 65536 >= 32767 * 2, 256B-aligned */
        reset_logs();
        assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
        assert(win_log_find(NVDISP_WIN_SET_SIZE, &val) && val == ((1080U << 16) | 0x7fffU));
        assert(win_log_find(NVDISP_WIN_SET_PARAMS, &val) && val == 0xe8U);

        /* 32768 (0x8000): rejected on Volta C37E; preserved (NOT wrapped to 0!) on Turing+. */
        c.fb_width = 0x8000U;
        c.fb_height = 1080U;
        c.fb_pitch = 0x10000U;
        if (is_volta) {
            assert_rejected_atomically(&dev, &c);
            c.fb_width = 1920U; c.fb_height = 0x8000U; c.fb_pitch = 3840U;
            assert_rejected_atomically(&dev, &c);
        } else {
            reset_logs();
            assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
            assert(win_log_find(NVDISP_WIN_SET_SIZE, &val) && val == ((1080U << 16) | 0x8000U));

            c.fb_width = 0xffffU;
            c.fb_height = 0xffffU;
            c.fb_pitch = 0x20000U; /* 131072 >= 65535 * 2, 256B-aligned */
            reset_logs();
            assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
            assert(win_log_find(NVDISP_WIN_SET_SIZE, &val) && val == 0xffffffffU);
        }

        /* 65536 (0x10000) width or height rejected on ALL classes. */
        c.fb_width = 0x10000U; c.fb_height = 1080U; c.fb_pitch = 0x20000U;
        assert_rejected_atomically(&dev, &c);
        c.fb_width = 1920U; c.fb_height = 0x10000U; c.fb_pitch = 3840U;
        assert_rejected_atomically(&dev, &c);

        /* 3e. Linear 256B pitch alignment (max 0x7ff00) vs explicit BL 64B alignment (max 0x7ffc0). */
        c = make_commit(&fb_entry.mem);
        c.fb_pitch = 0U;
        assert_rejected_atomically(&dev, &c);
        c.fb_pitch = 63U;
        assert_rejected_atomically(&dev, &c);
        c.fb_pitch = 1920U * 4U + 32U; /* non-64B aligned */
        assert_rejected_atomically(&dev, &c);
        c.fb_pitch = 1920U * 4U - 256U; /* 256B aligned, but < fb_width * 4 */
        assert_rejected_atomically(&dev, &c);
        c.fb_pitch = 0x80000U; /* exceeds 13-bit SET_PLANAR_STORAGE_PITCH */
        assert_rejected_atomically(&dev, &c);

        /* Same non-256B multiple (7744 = 7680 + 64, and 15424 for 3840x2160):
         * REJECTED under linear layout, ACCEPTED under explicit BL layout! */
        c = make_commit(&fb_entry.mem);
        c.fb_modifier = 0ULL;
        c.fb_pitch = 7744U;
        assert_rejected_atomically(&dev, &c);
        c.fb_modifier = dev_bl_h4;
        reset_logs();
        assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
        assert(win_log_find(NVDISP_WIN_SET_PLANAR_STRG0, &val) && val == (7744U >> 6));
        assert(win_log_find(NVDISP_WIN_SET_STORAGE, &val) && val == 4U);

        c = make_commit(&fb_entry.mem);
        c.fb_width = 3840U; c.fb_height = 2160U; c.src_w = 1920U; c.src_h = 1080U;
        c.fb_pitch = 15424U;
        c.fb_modifier = 0ULL;
        assert_rejected_atomically(&dev, &c);
        c.fb_modifier = dev_bl_h4;
        reset_logs();
        assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
        assert(win_log_find(NVDISP_WIN_SET_PLANAR_STRG0, &val) && val == (15424U >> 6));

        /* Distinct maxima: linear max 0x7ff00 (encodes 0x1ffc) vs explicit BL max 0x7ffc0 (0x1fff). */
        c = make_commit(&fb_entry.mem);
        c.fb_modifier = 0ULL;
        c.fb_pitch = 0x7ffc0U; /* mod 256 == 192 -> invalid for pitch-linear! */
        assert_rejected_atomically(&dev, &c);
        c.fb_pitch = 0x7ff40U; /* mod 256 == 64 -> invalid for pitch-linear! */
        assert_rejected_atomically(&dev, &c);
        c.fb_pitch = 0x7ff00U; /* largest 256B-aligned linear pitch <= 0x7ffc0 */
        reset_logs();
        assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
        assert(win_log_find(NVDISP_WIN_SET_PLANAR_STRG0, &val) && val == 0x1ffcU);

        c.fb_modifier = dev_bl_h4;
        c.fb_pitch = 0x7ffc0U; /* largest 64B-aligned BL pitch (8191 * 64) */
        reset_logs();
        assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
        assert(win_log_find(NVDISP_WIN_SET_PLANAR_STRG0, &val) && val == 0x1fffU);
        c.fb_pitch = 0x80000U;
        assert_rejected_atomically(&dev, &c);

        /* 32x32 linear pitch=128 -> 256 cursor normalization (stock nvidia-drm-fb.c:229-232). */
        {
            struct nv_rs_kms_mem_entry cur32 = fb_entry;
            cur32.mem.size = 8192ULL;
            c = make_commit(&cur32.mem);
            c.fb_width = 32U; c.fb_height = 32U; c.fb_pitch = 128U; c.fb_modifier = 0ULL;
            reset_logs();
            assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
            assert(win_log_find(NVDISP_WIN_SET_PLANAR_STRG0, &val) && val == 4U);
            /* 4096 B is too small for normalized 256B rows (32 * 256 = 8192). */
            cur32.mem.size = 4096ULL;
            assert_rejected_atomically(&dev, &c);
        }

        /* Implicit imported BL (NvKmsKapiPrivSurfaceParams): overrides DRM pitch=7680
         * with pitch_in_blocks=121 (7744 B) and log2_gobs_per_block_y=2! */
        {
            struct nv_rs_kms_mem_entry imp = fb_entry;
            imp.mem.block_linear = 1U;
            imp.mem.has_surface_params = 1U;
            imp.mem.surface_layout = NV_RS_SURFACE_LAYOUT_BLOCK_LINEAR;
            imp.mem.log2_gobs_per_block_y = 2U;
            imp.mem.pitch_in_blocks = 121U; /* 7744 B */
            imp.mem.size = 1080ULL * 7744ULL;

            c = make_commit(&imp.mem);
            c.fb_modifier = NV_RS_DRM_MOD_INVALID;
            c.fb_pitch = 7680U; /* DRM pitch differs from imported pitch_in_blocks * 64 */
            reset_logs();
            assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
            assert(win_log_find(NVDISP_WIN_SET_STORAGE, &val) && val == 2U);
            assert(win_log_find(NVDISP_WIN_SET_PLANAR_STRG0, &val) && val == 121U);

            /* Backing sized only for DRM's 7680 pitch is too small for imported 7744 pitch. */
            imp.mem.size = 1080ULL * 7680ULL;
            assert_rejected_atomically(&dev, &c);

            /* Reverse pitch: caller fb_pitch (7744) > imported pitch_in_blocks * 64 (120 * 64 = 7680).
             * Exact fit 1080 * 7680 = 8,294,400 passes and encodes 120; 1B short fails. */
            imp.mem.pitch_in_blocks = 120U;
            c.fb_pitch = 7744U;
            imp.mem.size = 1080ULL * 7680ULL;
            reset_logs();
            assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
            assert(win_log_find(NVDISP_WIN_SET_STORAGE, &val) && val == 2U);
            assert(win_log_find(NVDISP_WIN_SET_PLANAR_STRG0, &val) && val == 120U);
            imp.mem.size = 1080ULL * 7680ULL - 1ULL;
            assert_rejected_atomically(&dev, &c);

            c.fb_pitch = 7680U;
            imp.mem.pitch_in_blocks = 121U;
            imp.mem.size = 16ULL * 1024ULL * 1024ULL;

            /* Invalid imported parameters reject atomically. */
            imp.mem.pitch_in_blocks = 0U;
            assert_rejected_atomically(&dev, &c);
            imp.mem.pitch_in_blocks = 119U; /* 7616 < 1920 * 4 */
            assert_rejected_atomically(&dev, &c);
            imp.mem.pitch_in_blocks = 0x2000U; /* > 0x1fff */
            assert_rejected_atomically(&dev, &c);
            imp.mem.pitch_in_blocks = 121U;
            imp.mem.log2_gobs_per_block_y = 6U;
            assert_rejected_atomically(&dev, &c);
            imp.mem.log2_gobs_per_block_y = 2U;
            imp.mem.surface_layout = 2U;
            assert_rejected_atomically(&dev, &c);
            imp.mem.surface_layout = 0x100U;
            assert_rejected_atomically(&dev, &c);

            /* Imported implicit pitch (surface_layout=PITCH) enforces 256B linear alignment. */
            imp.mem.surface_layout = NV_RS_SURFACE_LAYOUT_PITCH;
            imp.mem.block_linear = 0U;
            c.fb_pitch = 7744U;
            assert_rejected_atomically(&dev, &c);
            c.fb_pitch = 7680U;
            reset_logs();
            assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
            assert(win_log_find(NVDISP_WIN_SET_PLANAR_STRG0, &val) && val == (7680U >> 6));
            assert(win_log_find(NVDISP_WIN_SET_STORAGE, &val) &&
                   val == (classes[i].win_cls >= 0xc67eU ? 0x00U : 0x10U));

            /* Locally allocated BL fallback (has_surface_params=0, block_linear=1, SD-4866b):
             * defaults to log2_gobs_y=4 and 64B-aligned caller pitch. */
            imp.mem.has_surface_params = 0U;
            imp.mem.block_linear = 1U;
            c.fb_pitch = 7744U;
            reset_logs();
            assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
            assert(win_log_find(NVDISP_WIN_SET_STORAGE, &val) && val == 4U);
            assert(win_log_find(NVDISP_WIN_SET_PLANAR_STRG0, &val) && val == (7744U >> 6));
            c.fb_pitch = 7712U;
            assert_rejected_atomically(&dev, &c);
        }

        /* RGB565 (2 Bpp): 3840 (256B-aligned) passes, 3584 (< 3840) rejects. */
        c = make_commit(&fb_entry.mem);
        c.fb_format = NV_DRM_FMT_RGB565;
        c.fb_pitch = 3584U;
        assert_rejected_atomically(&dev, &c);
        c.fb_pitch = 3840U;
        reset_logs();
        assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);

        /* FP16 (8 Bpp): 15104 rejects, 15360 passes; 65535*8 > 0x7ffc0 rejects on C5+. */
        c = make_commit(&fb_entry.mem);
        c.fb_format = NV_DRM_FMT_ABGR16161616F;
        c.fb_pitch = 15104U;
        assert_rejected_atomically(&dev, &c);
        c.fb_pitch = 15360U;
        reset_logs();
        assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
        assert(win_log_find(NVDISP_WIN_SET_PARAMS, &val) && val == 0xcaU);
        if (!is_volta) {
            c.fb_width = 0xffffU; c.fb_height = 1080U;
            c.src_w = 1920U; c.src_h = 1080U;
            c.fb_modifier = dev_bl_h4;
            c.fb_pitch = 0x7ffc0U; /* 524224 < 65535 * 8 (524280) */
            assert_rejected_atomically(&dev, &c);
        }

        /* 3f. Full pitched extent (height * pitch) and 1 KiB offset alignment. */
        {
            struct nv_rs_kms_mem_entry exact = fb_entry;
            /* 64x16 pitch=4352: omitted final-row padding (65536) fails; exact 69632 passes. */
            exact.mem.size = 65536ULL;
            c = make_commit(&exact.mem);
            c.fb_width = 64U; c.fb_height = 16U; c.fb_pitch = 4352U;
            assert_rejected_atomically(&dev, &c);
            exact.mem.size = 69631ULL;
            assert_rejected_atomically(&dev, &c);
            exact.mem.size = 69632ULL;
            reset_logs();
            assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);

            /* Nonzero aligned offset: exact fit passes, 1 byte short fails. */
            c.fb_offset = 4096U;
            exact.mem.size = 69632ULL + 4095ULL;
            assert_rejected_atomically(&dev, &c);
            exact.mem.size = 69632ULL + 4096ULL;
            reset_logs();
            assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
            if (classes[i].win_cls < 0xc97eU) {
                assert(win_log_find(NVDISP_WIN_SET_OFFSET_ISO0, &val) && val == (4096U >> 8));
            } else {
                assert(win_log_find(NVDISP_WIN_SET_SURF_LO_ISO0, &val) &&
                       (val & ~0xfU) == (u32)(0x100000ULL + 4096U));
            }

            /* Large aligned offset (0xfffffc00U) with sufficient backing passes; 1B short fails. */
            c.fb_offset = 0xfffffc00U;
            exact.mem.size = (u64)0xfffffc00U + 69632ULL - 1ULL;
            assert_rejected_atomically(&dev, &c);
            exact.mem.size = (u64)0xfffffc00U + 69632ULL;
            reset_logs();
            assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);

            /* Over-4-GiB extent (16385 * 0x40000 = 0x100040000): must not wrap u32. */
            c = make_commit(&exact.mem);
            c.fb_width = 64U; c.fb_height = 16385U; c.fb_pitch = 0x40000U;
            c.src_w = 64U; c.src_h = 64U;
            exact.mem.size = 0x100000000ULL;
            assert_rejected_atomically(&dev, &c);
            exact.mem.size = 0x100040000ULL;
            reset_logs();
            assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
        }

        c = make_commit(&fb_entry.mem);
        static const u32 bad_offsets[] = { 1U, 16U, 64U, 256U, 512U, 1023U, 1025U };
        for (size_t j = 0; j < ARRAY_SIZE(bad_offsets); j++) {
            c.fb_offset = bad_offsets[j];
            assert_rejected_atomically(&dev, &c);
        }

        /* 3g. Strict explicit modifier decoding (vendor, layout, sector, gen, kind, c=0, reserved=0, h<=5). */
        c = make_commit(&fb_entry.mem);
        for (u8 gob = 0U; gob <= 5U; gob++) {
            c.fb_modifier = nv_rs_surface_encode_bl_mod(
                0U, 1U, is_volta ? 0U : 2U, is_volta ? 0xfeU : 0x06U, gob);
            reset_logs();
            assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
            assert(win_log_find(NVDISP_WIN_SET_STORAGE, &val) && val == gob);
        }
        /* Reserved block heights (6..15) rejected atomically. */
        c.fb_modifier = nv_rs_surface_encode_bl_mod(
            0U, 1U, is_volta ? 0U : 2U, is_volta ? 0xfeU : 0x06U, 6U);
        assert_rejected_atomically(&dev, &c);
        c.fb_modifier = nv_rs_surface_encode_bl_mod(
            0U, 1U, is_volta ? 0U : 2U, is_volta ? 0xfeU : 0x06U, 15U);
        assert_rejected_atomically(&dev, &c);
        /* Compressible BL modifier (c != 0) rejected atomically. */
        c.fb_modifier = nv_rs_surface_encode_bl_mod(
            1U, 1U, is_volta ? 0U : 2U, is_volta ? 0xfeU : 0x06U, 4U);
        assert_rejected_atomically(&dev, &c);
        /* Foreign vendor (Intel=0x01, AMD=0x02) rejected atomically. */
        c.fb_modifier = (0x01ULL << 56) | 0x10ULL | 4ULL;
        assert_rejected_atomically(&dev, &c);
        c.fb_modifier = (0x02ULL << 56) | 1ULL;
        assert_rejected_atomically(&dev, &c);
        /* NVIDIA vendor without BL layout bit (bit 4 clear) rejected atomically. */
        c.fb_modifier = (0x03ULL << 56);
        assert_rejected_atomically(&dev, &c);
        c.fb_modifier = (0x03ULL << 56) | 4ULL;
        assert_rejected_atomically(&dev, &c);
        /* Mismatched kind/gen (Volta 0xfe/0 vs Turing+ 0x06/2) and wrong sector rejected. */
        c.fb_modifier = nv_rs_surface_encode_bl_mod(
            0U, 1U, is_volta ? 2U : 0U, is_volta ? 0x06U : 0xfeU, 4U);
        assert_rejected_atomically(&dev, &c);
        c.fb_modifier = nv_rs_surface_encode_bl_mod(
            0U, 0U, is_volta ? 0U : 2U, is_volta ? 0xfeU : 0x06U, 4U);
        assert_rejected_atomically(&dev, &c);
        /* Reserved payload bits set on otherwise valid BL modifier rejected atomically. */
        c.fb_modifier = dev_bl_h4 | (1ULL << 5);
        assert_rejected_atomically(&dev, &c);
        c.fb_modifier = dev_bl_h4 | (1ULL << 28);
        assert_rejected_atomically(&dev, &c);
        c.fb_modifier = dev_bl_h4 | (1ULL << 55);
        assert_rejected_atomically(&dev, &c);
        /* Internal implicit sentinel (NV_RS_DRM_MOD_INVALID) remains valid. */
        c.fb_modifier = NV_RS_DRM_MOD_INVALID;
        reset_logs();
        assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);

        /* 3h. Genuine no-primary commit (no memory, no DMA addr, 0x0) still turns window off. */
        c = make_commit(NULL);
        c.fb_width = 0U;
        c.fb_height = 0U;
        c.fb_pitch = 0U;
        c.fb_format = 0U;
        reset_logs();
        assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
        assert(win_off_calls == 1U);
        assert(win_kickoffs == 1U);
        assert(dev.heads[0].hw_win_off);
    }

    return 0;
}
"""


class TestModesetWinSurfaceValidation(unittest.TestCase):
    def test_compiled_window_surface_validation_all_generations(self) -> None:
        source = MODESET_SOURCE.read_text(encoding="utf-8")
        defines = extract_block(
            source,
            "#define NV_UDISP_NVDISP_CORE_BASE",
            "#define NV_DRM_FMT_XBGR16161616F NV_FOURCC('X', 'B', '4', 'H')",
        )
        prefix = (
            HARNESS_PREFIX.replace("__EXTRACTED_DEFINES__", defines)
            .replace("__KMS_HW_DETACH_HEAD_CORE_STUB__", KMS_HW_DETACH_HEAD_CORE_STUB)
            .replace("__KMS_HW_QUIESCE_HEADS_FOR_ENABLE_STUB__", KMS_HW_QUIESCE_HEADS_FOR_ENABLE_STUB)
            .replace("__KMS_FAIL_NOOP_STUB__", KMS_FAIL_NOOP_STUB)
            .replace("__KMS_DP_SLEEP_RESTORE_STUBS__", KMS_DP_SLEEP_RESTORE_STUBS)
            .replace("__KMS_HDMI_COMMIT_NOOP_STUBS__", KMS_HDMI_COMMIT_NOOP_STUBS)
        )
        funcs = "\n".join(
            [
                extract_function(source, "static bool kms_hw_window_usable("),
                extract_function(source, "static bool kms_scanout_vram_unresolved("),
                extract_function(source, "static bool nvdisp_fourcc_is_10bpc("),
                extract_function(source, "static u32 nvdisp_fourcc_to_hw_fmt("),
                extract_function(source, "static int nvdisp_win_resolve_src_rect("),
                extract_function(source, "static bool kms_audio_returns("),
                extract_function(source, "static int kms_hw_commit_head("),
            ]
        )
        compile_and_run_c(
            self,
            "test_win_surface_validation",
            prefix + "\n" + funcs + "\n" + HARNESS_MAIN,
        )


if __name__ == "__main__":
    unittest.main()
