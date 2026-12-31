#!/usr/bin/env python3
"""Compiled-C host regression test for DisplayPort/eDP DPMS (D0/D3) in nvidia_rs_modeset.c.

Extracts the REAL production functions from nvidia_rs_modeset.c — including the
real `kms_train_dp_link_locked()` and `kms_dp_teardown_dsc_locked()` (no stubbing
of link training or DSC teardown!) — and exercises them against a mock RM / DPCD
harness covering Stock 580.178.04 parity and every documented SD-4854 divergence:

1. Native DP 1.4 with extended wake timeout (0x2211): DPMS OFF (values 1=Standby,
   2=Suspend, 3=Off) grants 0x00119 = 1, writes 0x00600 = 2 (D3), calls
   MAIN_LINK_CTRL(POWERDOWN), syncs Core, and never calls SET_MONITOR_POWER.
   Also verifies unconditional 0x2211 reads on DP 1.2 sinks (B5).
2. B1 (CRITICAL): Real `kms_train_dp_link_locked()` on a DP 2.1 UHBR-capable GPU
   (`dp_uhbr_capable = true`, `!dp_manual_enabled`, uncompressed ceiling exceeded,
   non-DSC head): both DPMS ON wake (passes `&hs->pending_dsc_plan`) and a direct
   call with `out_plan == NULL` execute the manual-DP refusal branch with zero NULL
   dereference.
3. B2 (HIGH): Wake uses programmed `hs->hw_10bpc` rather than `hs->hw_fb_format`.
   A 10-bit framebuffer (`NV_DRM_FMT_ABGR2101010`) downgraded to 8 bpc at modeset
   (`hw_10bpc = false`) retrains cleanly at 8 bpc on both HBR2 and DP 2.1 UHBR-capable
   GPUs instead of falsely requesting 10 bpc; a true 10-bpc head (`hw_10bpc = true`)
   retrains at 10 bpc.
4. B3 (HIGH): `0x00600` DPCD write retries EVERY non-ACK result (`0x25`
   NV_ERR_INVALID_DATA, NACK with `st=0 reply=1`, zero-byte ACK `st=0 reply=0 sz=0`,
   other RM errors), guarantees at least 40 attempts even when `retry_ms = 20`
   (> 500 ms elapsed), honors full extended wake timeout (`wake_timeout_ms` up to
   5100 ms) within the 6000-try ceiling, and aborts cleanly if `dev->removing` becomes set.
5. B4 (HIGH): Stock EDID `disableDpcdPowerOff` WAR (AUO 0xAF06 0x109B/0x119B and
   HP 0xF022 0x192F — populated via `kms_get_edid` OR lazy `kms_dp_fetch_edid_war_locked`)
   bypasses `0x00600` AND returns early without `MAIN_LINK_CTRL(POWERDOWN)`. A non-WAR
   eDP panel whose `GET_EDP_DATA` has bit 1 (`0x2`) set STILL writes `0x00600 = D3` and
   powers down the main link. Also covers eDP panel-already-off, failed `GET_EDP_DATA`,
   failed eDP `MAIN_LINK_CTRL(POWERUP)`, and failed `0x00119` grant.
6. B5 (HIGH):
   - DP 1.0 sink (`DPCD rev 0x10`): DPMS OFF skips `0x00600`, still calls
     `MAIN_LINK_CTRL(POWERDOWN)` and returns 0; DPMS ON skips `0x00600` and retrains.
   - Disconnected sink (`connected == 0`, no active head): returns 0 immediately with
     ZERO AUX/RM/Core traffic.
   - Shared-SOR guard with two DP outputs (DP1 + DP2) sharing an SOR suppresses
     `MAIN_LINK_CTRL(POWERDOWN)`.
   - Failed `0x00600 = D3` skips `MAIN_LINK_CTRL(POWERDOWN)`, returns -EIO, and rolls
     back the DPMS attribute.
7. M1 (MEDIUM): Lost-link detection on DPMS ON even when `0x00600` reads D0 and
   `dp_link_down_mask == 0`: retrains when `NV0073_CMD_DP_GET_LINK_CONFIG` reports
   `laneCount == 0` OR DPCD `0x00202..0x00204` drops CR/EQ/SL or `interlaneAlignDone`,
   and skips retraining when the link is verified alive and locked.
8. M2 (MEDIUM): Probe/hotplug AUX failure during DPMS D3 (`dp_link_down_mask` set)
   preserves live sink caps (`dsc_ok`, `dsc[]`, `wake_timeout_ms`, `dpcd_rev`);
   physical unplug during D3 clears caps and `dp_link_down_mask`; waking a fake-capped
   connected sink refreshes live caps after D0 before link training runs.
9. M3 / N1 (MAJOR): Active DSC head wake whose replanned DSC differs, whose DSC
   link training fails, or where a non-DSC head unexpectedly engages DSC tears down
   sink DSC via real `kms_dp_teardown_dsc_locked()`, sets `hs->hw_detach_pending = true`,
   keeps `dp_link_down_mask` set, and rolls back the DPMS attribute; a repeated DPMS ON
   while `hw_detach_pending` is set continues returning `-EIO` with `dp_link_down_mask`
   armed and attribute rolled back until a modeset clears `hw_detach_pending`.
10. M4 / N6 / N9: `kms_dp_teardown_dsc_locked()` wakes a D3 sink to D0 across wake
    defers (even when `dev->removing` is set) before clearing `0x00160`, GPU FEC,
    and `0x00120`; and `kms_train_dp_link_gsp()` after eDP DPMS OFF sends
    `MAIN_LINK_CTRL(POWERUP)` + `0x00600 = D0` before link training.
11. Non-DP (HDMI) routing, removing/multi-bit guards, and strict per-output
    `dp_aux_lock` + lock release assertions on every return path.
"""

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
if str(ROOT / "tests/vm") not in sys.path:
    sys.path.insert(0, str(ROOT / "tests/vm"))
from cc_helper import cc_cmd, run_probe  # noqa: E402
from test_modeset_dp_dsc import (  # noqa: E402
    extract_block,
    extract_function,
    kms_fail_macro,
)


def extract_defines(source: str, prefixes: tuple[str, ...]) -> str:
    return "\n".join(line for line in source.splitlines() if line.startswith(prefixes))

MODESET_DIR = ROOT / "kernel-open/nvidia-modeset"
MODESET_SOURCE = MODESET_DIR / "nvidia_rs_modeset.c"

HARNESS_PREAMBLE = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#include "dp_sink_caps.h"

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef int32_t s32;
typedef uint64_t u64;
typedef int64_t s64;

#define __user
#define __iomem
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
static bool mock_kzalloc_fail = false;
static inline void *mock_kzalloc(size_t sz, int flags) {
    (void)flags;
    return mock_kzalloc_fail ? NULL : calloc(1, sz);
}
#define GFP_KERNEL 0
#define kzalloc(sz, flags) mock_kzalloc((sz), (flags))
#define kfree(p) free(p)
#define min_t(t, a, b) ((t)(a) < (t)(b) ? (t)(a) : (t)(b))
#define is_power_of_2(x) ((x) != 0U && ((x) & ((x) - 1U)) == 0U)
#define BIT(n) (1U << (n))
static inline u64 div_u64(u64 dividend, u32 divisor) { return dividend / divisor; }
static inline void mock_pr_ignore(const char *fmt, ...) { (void)fmt; }
#define pr_warn(...) mock_pr_ignore(__VA_ARGS__)
#define pr_info(...) mock_pr_ignore(__VA_ARGS__)
#define pr_warn_ratelimited(...) mock_pr_ignore(__VA_ARGS__)
#define NV_RS_KMS_MAX_HEADS 4U
#define NV_RS_KMS_EDID_MAX_BYTES 256U
#define NV_KMS_H_DISP_COMMON 0x00080003U
#define NV_KMS_H_NVDISPLAY   0x00080004U
#define NV_RS_KMS_ABI_FLAG_GMC (1U << 0)
#define NVC370_CMD_GET_CHANNEL_INFO           0xc3700104U
#define NV0073_CMD_SPECIFIC_GET_EDID_V2       0x00730245U
#define NV0073_CMD_SPECIFIC_SET_MONITOR_POWER 0x00730295U
#define NV0073_CMD_DFP_GET_INFO               0x00731140U
#define NV0073_CMD_DP_AUXCH_CTRL              0x00731341U
#define NV0073_CMD_DP_CTRL                    0x00731343U
#define NV0073_CMD_DP_MAIN_LINK_CTRL          0x00731356U
#define NV0073_CMD_DP_GET_LINK_CONFIG         0x00731360U
#define NV0073_CMD_DP_GET_EDP_DATA            0x00731361U
#define NV0073_CMD_DP_CONFIG_STREAM           0x00731362U
#define NV0073_CMD_DP_SET_MANUAL_DISPLAYPORT  0x00731365U
#define NV0073_CMD_DP_GET_CAPS                0x00731369U
#define NV0073_CMD_DP_CONFIGURE_FEC           0x0073137aU
#define NV0073_CMD_DP_NOTIFY_LT               0x0073138fU
#define NV0073_CMD_DP2X_LINK_TRAINING_CTRL    0x00731383U
#define NV5070_CMD_SET_SOR_FLUSH_MODE         0x50700457U
#define NV0073_DP_MAIN_LINK_CTRL_POWERDOWN             0x00000000U
#define NV0073_DP_MAIN_LINK_CTRL_POWERUP               0x00000001U
#define NV0073_DP_GET_EDP_DATA_PANEL_POWER_ON          (1U << 0)
#define NV0073_DP_GET_EDP_DATA_DPCD_POWER_STATE_D3     (1U << 2)
#define NV_ERR_BUSY_RETRY                     0x00000003U
#define NV_ERR_INVALID_DATA                   0x00000025U
#define NV_ERR_TIMEOUT                        0x00000065U
#define NV_ERR_TIMEOUT_RETRY                  0x00000066U
#define NVDISP_SOR_NONE                       0xffffffffU
#define NVDISP_SOR_PROTO_DP_A                 8U
#define NVDISP_SOR_PROTO_DP_B                 9U
#define NVDISP_SOR_PROTO_SINGLE_TMDS_A        1U
#define NV_RS_OR_TYPE_SOR                     2U
#define NV_RS_KMS_CONN_DP                     1U
#define NV_RS_KMS_CONN_HDMI                   2U
#define NV_RS_KMS_CONN_EDP                    3U
#define U32_MAX                               0xffffffffU
#define NV_DRM_FMT_XRGB8888                   0x34325258U
#define NV_DRM_FMT_ABGR2101010                0x30334241U
#define NV_DRM_FMT_XBGR2101010                0x30334258U
#define NV_DRM_FMT_ABGR16161616F              0x48344241U
#define NV_DRM_FMT_XBGR16161616F              0x48344258U
#define __ffs(x) ((u32)__builtin_ctz(x))

typedef int atomic_t;
static inline int atomic_read(const atomic_t *v) { return *v; }
static inline void atomic_inc(atomic_t *v) { (*v)++; }
static inline void atomic_or(int bits, atomic_t *v) { *v |= bits; }
struct work_struct { int pending; };
static int system_freezable_wq_obj;
#define system_freezable_wq (&system_freezable_wq_obj)
static inline bool queue_work(void *wq, struct work_struct *w) {
    (void)wq;
    w->pending = 1;
    return true;
}

struct mutex { int held; };
static inline void mutex_lock(struct mutex *m) { assert(m->held == 0); m->held = 1; }
static inline void mutex_unlock(struct mutex *m) { assert(m->held == 1); m->held = 0; }
static inline void lockdep_assert_held(const struct mutex *m) { assert(m->held == 1); }

static struct mutex nv_rs_modeset_owner_lock;
static struct mutex nv_rs_kms_lock;
static struct mutex nv_rs_dp_sink_lock;
static bool dp_notify_lt = false;

static u64 mock_now_ns = 1000000000ULL;
static u64 ktime_get_boottime_ns(void) { return mock_now_ns; }
static void usleep_range(unsigned long min_us, unsigned long max_us) {
    (void)max_us;
    mock_now_ns += (u64)min_us * 1000ULL;
}
static void msleep(unsigned int ms) {
    mock_now_ns += (u64)ms * 1000000ULL;
}
"""

HARNESS_HEADER = r"""
struct nv_rs_kms_connector_info {
    u32 dpy_id, physical_index, sor_index, possible_heads, type;
    u8 display_type, connected, internal;
    u32 physical_location, or_type, or_protocol, or_location, ddc_partners;
};

struct nv0073_specific_get_edid_v2_params {
    u32 sub_device_instance;
    u32 display_id;
    u32 buffer_size;
    u32 flags;
    u8  edid_buffer[NV_RS_KMS_EDID_MAX_BYTES];
};
static const u8 nv_rs_virtual_edid[128] = { 0 };

struct nv_rs_kms_mode_timings {
    u32 pixel_clock_khz;
    u32 hdisplay;
    u32 hsync_start;
    u32 hsync_end;
    u32 htotal;
    u32 vdisplay;
    u32 vsync_start;
    u32 vsync_end;
    u32 vtotal;
    u32 flags;
};

struct nv_rs_kms_gpu_caps {
    u32 core_channel_class;
    u32 rm_abi_flags;
};

struct nv_rs_kms_head_state {
    bool hw_active;
    bool hw_detach_pending;
    bool hw_dsc_enabled;
    bool hw_10bpc;
    u32 hw_dpy_id;
    u32 hw_pending_cleanup_dpy_mask;
    u32 hw_sor;
    u32 hw_sor_proto;
    u32 hw_fb_format;
    struct nv_rs_kms_mode_timings hw_mode;
    struct nv_rs_dp_dsc_plan hw_dsc_plan;
    struct nv_rs_dp_dsc_plan pending_dsc_plan;
};

struct nv_rs_kms_device {
    u32 h_client;
    u32 num_heads;
    u32 dp_dpy_mask;
    u32 edp_dpy_mask;
    u32 dp_link_down_mask;
    u32 dsc_teardown_sink_mask;
    u32 dsc_teardown_fec_mask;
    u32 dsc_teardown_fec_ready_mask;
    u32 dsc_teardown_sleep_mask;
    u32 dsc_disconnected_mask;
    u64 dsc_teardown_gen;
    bool removing;
    bool rm_disp_ready;
    bool has_physical_connectors;
    bool core_ch_ready;
    bool dp_manual_enabled;
    bool dp_uhbr_capable;
    struct nv_rs_kms_gpu_caps caps;
    struct nv_rs_kms_dp_sink dp_sink[32];
    u32 dp_sink_gen[32];
    struct work_struct hotplug_work;
    atomic_t hotplug_dpy_mask;
    atomic_t dp_unplug_seq[32];
    struct mutex conn_probe_lock;
    struct mutex commit_lock;
    struct mutex dp_aux_lock[32];
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
};

struct nv_rs_kms_ioctl_params { u64 address; u32 size; };
struct nv_rs_nvkms_attr_valid_values { u32 flags; s64 min_or_mask; s64 max_val; };
struct nv_rs_kms_device_slot {
    u32 gpu_id, rm_device_id, num_disps, num_heads;
    struct nv_rs_kms_device *kms_dev;
};
struct nv_rs_modeset_file {
    struct mutex lock;
    bool is_owner;
    struct nv_rs_kms_device_slot slot;
};

static u32 kms_virtual_connector_count(const struct nv_rs_kms_device *dev) {
    (void)dev;
    return 0U;
}

/* Recorded RM / DPCD events. */
enum { MAX_EVENTS = 1024 };
struct mock_event {
    u32 cmd;
    u32 dpy_id;
    u32 aux_cmd;
    u32 aux_addr;
    u8  aux_val;
    u32 arg;
};
static struct mock_event evs[MAX_EVENTS];
static u32 ev_n;
static struct nv_rs_kms_device *active_dev;

/* Configurable mock state. */
static u32 mock_gpu_cap_rate = 4U; /* 4=HBR3, 3=HBR2, 2=HBR, 1=RBR */
static u32 mock_gpu_dp_vers = 0U;
static u32 mock_gpu_uhbr_mask = 0U;
static u8  mock_dpcd_0e = 0x80U;
static u8  mock_dpcd_rev = 0x14U;
static u8  mock_dpcd_bw = 0x1eU;
static u8  mock_dpcd_lanes = 0x84U;
static bool mock_dpcd_probe_fail = false;
static bool mock_dpcd_dsc_ok = true;
static u8  mock_dpcd_dsc[16];
static u8  mock_dpcd_fec_cap = 0x01U;
static u8  mock_dpcd_2211 = 0x00U;
static bool mock_dpcd_2211_ok = true;
static u32 mock_dpcd_2211_reads = 0U;
static u8  mock_dpcd_600 = NV_DPCD_SET_POWER_VAL_D0_NORMAL;
static bool mock_dpcd_600_read_fail = false;
static u32 mock_dpcd_600_wr_fail_count = 0U;
static u32 mock_dpcd_600_wr_fail_st = NV_ERR_TIMEOUT;
static u32 mock_dpcd_600_wr_fail_reply = 0x2U;
static u32 mock_dpcd_600_wr_fail_sz = 0U;
static u32 mock_dpcd_600_wr_fail_retry_ms = 1U;
static u32 mock_dpcd_600_wr_remove_at = 0U;
static u32 mock_dpcd_600_wr_attempts = 0U;
static bool mock_dpcd_600_wr_fail_d3 = false;
static u32 mock_unplug_on_dsc_read = 0U;
static u32 mock_unplug_on_primary_fail = 0U;
static void kms_hotplug_irq_trampoline(unsigned long user_data, u32 dpy_mask, u32 unplug_mask);
static bool mock_rx_uhbr_ok = false;
static u32 mock_rx_uhbr_mask = 0U;
static u32 mock_dpcd_119_writes = 0U;
static u8  mock_dpcd_119_val = 0U;
static bool mock_dpcd_119_fail = false;
static bool mock_dpcd_160_need_d0 = false;
static bool mock_dpcd_160_fail = false;
static u32 mock_dpcd_160_writes = 0U;
static u8  mock_dpcd_160_last = 0xffU;
static u32 mock_dpcd_120_writes = 0U;
static u8  mock_dpcd_120_last = 0xffU;
static u32 mock_link_cfg_lanes = 4U;
static u32 mock_link_cfg_rc = 0U;
static u8  mock_lane_status[3] = { 0x77U, 0x77U, 0x01U };
static bool mock_lane_status_fail = false;
static u32 mock_dp_ctrl_calls = 0U;
static u32 mock_dp_ctrl_rc = 0U;
static u32 mock_dp_ctrl_trained_bw = 0U;
static u32 mock_dp_ctrl_trained_lanes = 0U;
static u32 mock_dp_ctrl_last_bw = 0U;
static u32 mock_dp_ctrl_last_lanes = 0U;
static bool mock_flush_enter_fail = false;
static u32 mock_dp2x_rc = 0U;
static u32 mock_dp2x_normal_err = 0U;
static u32 mock_dp2x_fake_err = 0U;
static u32 mock_hdmi_obs_gen = 0U;
static u32 mock_hdmi_begin_calls = 0U;
static u32 mock_hdmi_note_calls = 0U;
static u32 mock_hdmi_note_last_dpy = 0U;
static u32 mock_hdmi_note_last_len = 0U;
static u32 mock_hdmi_note_last_req = 0U;
static u32 mock_hdmi_note_last_gen = 0U;
static u8  mock_hdmi_note_last_byte8 = 0U;
static bool mock_hdmi_note_last_had_buf = false;
static u32 mock_dsc_plan_calls = 0U;
static u32 mock_dsc_plan_last_bpc = 0U;
static bool mock_dsc_plan_fail = false;
static u32 mock_dsc_plan_bw = 0x1eU;
static u32 mock_dsc_plan_lanes = 4U;
static u32 mock_dsc_plan_bpp_x16 = 128U;
static u32 mock_fec_off_calls = 0U;
static u32 mock_main_link_rc = 0U;
static u32 mock_main_link_powerdown_rc = 0U;
static u32 mock_edp_data_rc = 0U;
static u32 mock_edp_data = NV0073_DP_GET_EDP_DATA_PANEL_POWER_ON;
static u8  mock_edid[128];
static bool mock_edid_ok = true;
static u32 mock_edid_calls = 0U;
static u32 mock_set_monitor_power_rc = 0U;
static u32 mock_core_idle_calls = 0U;
static s64 mock_dpms_attr = 0;

static void reset_mock(struct nv_rs_kms_device *dev) {
    memset(evs, 0, sizeof(evs));
    ev_n = 0U;
    active_dev = dev;
    mock_now_ns = 1000000000ULL;
    mock_gpu_cap_rate = 4U;
    mock_gpu_dp_vers = 0U;
    mock_gpu_uhbr_mask = 0U;
    mock_dpcd_0e = 0x80U;
    mock_dpcd_rev = 0x14U;
    mock_dpcd_bw = 0x1eU;
    mock_dpcd_lanes = 0x84U;
    mock_dpcd_probe_fail = false;
    mock_dpcd_dsc_ok = true;
    memset(mock_dpcd_dsc, 0, sizeof(mock_dpcd_dsc));
    mock_dpcd_dsc[0] = 0x01U;
    mock_dpcd_dsc[1] = 0x12U;
    mock_dpcd_fec_cap = 0x01U;
    mock_dpcd_2211 = 0x00U;
    mock_dpcd_2211_ok = true;
    mock_dpcd_2211_reads = 0U;
    mock_dpcd_600 = NV_DPCD_SET_POWER_VAL_D0_NORMAL;
    mock_dpcd_600_read_fail = false;
    mock_dpcd_600_wr_fail_count = 0U;
    mock_dpcd_600_wr_fail_st = NV_ERR_TIMEOUT;
    mock_dpcd_600_wr_fail_reply = 0x2U;
    mock_dpcd_600_wr_fail_sz = 0U;
    mock_dpcd_600_wr_fail_retry_ms = 1U;
    mock_dpcd_600_wr_remove_at = 0U;
    mock_dpcd_600_wr_attempts = 0U;
    mock_dpcd_600_wr_fail_d3 = false;
    mock_unplug_on_dsc_read = 0U;
    mock_unplug_on_primary_fail = 0U;
    mock_rx_uhbr_ok = false;
    mock_rx_uhbr_mask = 0U;
    mock_dpcd_119_writes = 0U;
    mock_dpcd_119_val = 0U;
    mock_dpcd_119_fail = false;
    mock_dpcd_160_need_d0 = false;
    mock_dpcd_160_fail = false;
    mock_dpcd_160_writes = 0U;
    mock_dpcd_160_last = 0xffU;
    mock_dpcd_120_writes = 0U;
    mock_dpcd_120_last = 0xffU;
    mock_link_cfg_lanes = 4U;
    mock_link_cfg_rc = 0U;
    mock_lane_status[0] = 0x77U;
    mock_lane_status[1] = 0x77U;
    mock_lane_status[2] = 0x01U;
    mock_lane_status_fail = false;
    mock_dp_ctrl_calls = 0U;
    mock_dp_ctrl_rc = 0U;
    mock_dp_ctrl_trained_bw = 0U;
    mock_dp_ctrl_trained_lanes = 0U;
    mock_dp_ctrl_last_bw = 0U;
    mock_dp_ctrl_last_lanes = 0U;
    mock_flush_enter_fail = false;
    mock_dp2x_rc = 0U;
    mock_dp2x_normal_err = 0U;
    mock_dp2x_fake_err = 0U;
    mock_kzalloc_fail = false;
    mock_hdmi_obs_gen = 0U;
    mock_hdmi_begin_calls = 0U;
    mock_hdmi_note_calls = 0U;
    mock_hdmi_note_last_dpy = 0U;
    mock_hdmi_note_last_len = 0U;
    mock_hdmi_note_last_req = 0U;
    mock_hdmi_note_last_gen = 0U;
    mock_hdmi_note_last_byte8 = 0U;
    mock_hdmi_note_last_had_buf = false;
    mock_dsc_plan_calls = 0U;
    mock_dsc_plan_last_bpc = 0U;
    mock_dsc_plan_fail = false;
    mock_dsc_plan_bw = 0x1eU;
    mock_dsc_plan_lanes = 4U;
    mock_dsc_plan_bpp_x16 = 128U;
    mock_fec_off_calls = 0U;
    mock_main_link_rc = 0U;
    mock_main_link_powerdown_rc = 0U;
    mock_edp_data_rc = 0U;
    mock_edp_data = NV0073_DP_GET_EDP_DATA_PANEL_POWER_ON;
    memset(mock_edid, 0, sizeof(mock_edid));
    mock_edid[8] = 0x6DU; /* GSM (LG) generic non-WAR monitor */
    mock_edid[9] = 0x1EU;
    mock_edid[10] = 0x80U;
    mock_edid[11] = 0x5BU;
    mock_edid_ok = true;
    mock_edid_calls = 0U;
    mock_set_monitor_power_rc = 0U;
    mock_core_idle_calls = 0U;
    mock_dpms_attr = 0;
}

static void record_ev(u32 cmd, u32 dpy_id, u32 aux_cmd, u32 aux_addr, u8 aux_val, u32 arg) {
    if (ev_n < MAX_EVENTS) {
        evs[ev_n].cmd = cmd;
        evs[ev_n].dpy_id = dpy_id;
        evs[ev_n].aux_cmd = aux_cmd;
        evs[ev_n].aux_addr = aux_addr;
        evs[ev_n].aux_val = aux_val;
        evs[ev_n].arg = arg;
        ev_n++;
    }
}

static int find_ev(u32 cmd, u32 dpy_id, u32 aux_cmd, u32 aux_addr, u32 arg) {
    for (u32 i = 0U; i < ev_n; i++) {
        if (evs[i].cmd == cmd && evs[i].dpy_id == dpy_id &&
            evs[i].aux_cmd == aux_cmd && evs[i].aux_addr == aux_addr &&
            evs[i].arg == arg)
            return (int)i;
    }
    return -1;
}

static int nv_rs_modeset_plan_dp_dsc(const u8 *caps, u32 caps_len,
                                     const u8 *dpcd60, u32 dpcd60_len,
                                     const struct nv_rs_dp_dsc_mode *mode,
                                     struct nv_rs_dp_dsc_plan *out_plan) {
    (void)caps; (void)caps_len; (void)dpcd60; (void)dpcd60_len;
    mock_dsc_plan_calls++;
    mock_dsc_plan_last_bpc = mode->bpc;
    if (mock_dsc_plan_fail)
        return -EINVAL;
    memset(out_plan, 0, sizeof(*out_plan));
    out_plan->dsc_enabled = 1U;
    out_plan->link_bw = mode->sink_max_link_bw < mock_dsc_plan_bw
        ? mode->sink_max_link_bw : mock_dsc_plan_bw;
    out_plan->lane_count = mode->sink_max_lanes < mock_dsc_plan_lanes
        ? mode->sink_max_lanes : mock_dsc_plan_lanes;
    out_plan->bpp_x16 = mock_dsc_plan_bpp_x16;
    out_plan->slice_count = 4U;
    out_plan->tu_size = 64U;
    out_plan->watermark = 20U;
    out_plan->hblank_sym = 32U;
    out_plan->vblank_sym = 128U;
    return 0;
}

static int nv_rs_modeset_calc_dp_sst_watermark(const u8 *dp_caps_raw, u32 dp_caps_len,
                                               u32 link_bw, u32 lanes, u64 pclk_hz,
                                               u32 hactive, u32 htotal, u32 bpc,
                                               u32 *out_tu_size, u32 *out_watermark,
                                               u32 *out_hblank_sym, u32 *out_vblank_sym) {
    (void)dp_caps_raw; (void)dp_caps_len; (void)link_bw; (void)lanes;
    (void)pclk_hz; (void)hactive; (void)htotal; (void)bpc;
    *out_tu_size = 64U;
    *out_watermark = 16U;
    *out_hblank_sym = 32U;
    *out_vblank_sym = 128U;
    return 0;
}

static void kms_dp_log_connect_state(struct nv_rs_kms_device *d, u32 dpy, u32 c, u32 st) {
    (void)d; (void)dpy; (void)c; (void)st;
}
static void kms_dp_log_caps(u32 dpy, u8 a, bool eb, u8 bb, u8 bl, bool bo,
                            u8 xbw, u8 xl, bool xo, u32 bw, u32 ln, bool live) {
    (void)dpy; (void)a; (void)eb; (void)bb; (void)bl; (void)bo;
    (void)xbw; (void)xl; (void)xo; (void)bw; (void)ln; (void)live;
}
static int kms_dp_read_rx_uhbr_mask_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 *out) {
    (void)d; (void)dpy;
    if (!mock_rx_uhbr_ok) {
        *out = 0U;
        return -ENODEV;
    }
    *out = mock_rx_uhbr_mask;
    return 0;
}
static u32 kms_hdmi_begin_edid_obs_locked(struct nv_rs_kms_device *dev, u32 dpy_id, u32 req_len) {
    (void)req_len;
    assert(dev != NULL && dpy_id != 0U && (dpy_id & (dpy_id - 1U)) == 0U);
    assert(dev->dp_aux_lock[__ffs(dpy_id)].held == 1);
    if (mock_hdmi_obs_gen == 0U)
        return 0U;
    mock_hdmi_begin_calls++;
    return mock_hdmi_obs_gen;
}
static void kms_hdmi_note_edid_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
                                      const u8 *edid_buf, u32 edid_len, u32 req_len, u32 gen) {
    assert(dev != NULL && dpy_id != 0U && (dpy_id & (dpy_id - 1U)) == 0U);
    assert(dev->dp_aux_lock[__ffs(dpy_id)].held == 1);
    mock_hdmi_note_calls++;
    mock_hdmi_note_last_dpy = dpy_id;
    mock_hdmi_note_last_len = edid_len;
    mock_hdmi_note_last_req = req_len;
    mock_hdmi_note_last_gen = gen;
    mock_hdmi_note_last_had_buf = (edid_buf != NULL);
    mock_hdmi_note_last_byte8 = (edid_buf && edid_len > 8U) ? edid_buf[8] : 0U;
}

static u32 kms_rm_control(u32 h_client, u32 h_object, u32 cmd, void *params, u32 size) {
    u8 *p = (u8 *)params;

    assert(h_client != 0U);
    if (cmd == NVC370_CMD_GET_CHANNEL_INFO) {
        u32 *w = (u32 *)params;
        assert(h_object == NV_KMS_H_NVDISPLAY && size == 20U);
        mock_core_idle_calls++;
        record_ev(cmd, 0U, 0U, 0U, 0U, w[1]);
        w[4] = 1U; /* STATE_IDLE */
        return 0U;
    }
    if (cmd == NV0073_CMD_SPECIFIC_GET_EDID_V2) {
        struct nv0073_specific_get_edid_v2_params *edid =
            (struct nv0073_specific_get_edid_v2_params *)params;
        assert(h_object == NV_KMS_H_DISP_COMMON && size == sizeof(*edid));
        assert(active_dev != NULL);
        assert(edid->display_id != 0U && (edid->display_id & (edid->display_id - 1U)) == 0U);
        assert(active_dev->dp_aux_lock[__ffs(edid->display_id)].held == 1);
        mock_edid_calls++;
        record_ev(cmd, edid->display_id, 0U, 0U, 0U, 0U);
        if (!mock_edid_ok)
            return 0x1fU;
        memcpy(edid->edid_buffer, mock_edid, sizeof(mock_edid));
        edid->buffer_size = sizeof(mock_edid);
        return 0U;
    }
    if (cmd == NV0073_CMD_SPECIFIC_SET_MONITOR_POWER) {
        u32 dpy = 0U, pwr = 0U;
        assert(h_object == NV_KMS_H_DISP_COMMON && size == 20U);
        memcpy(&dpy, p + 4, 4);
        memcpy(&pwr, p + 8, 4);
        record_ev(cmd, dpy, 0U, 0U, 0U, pwr);
        return mock_set_monitor_power_rc;
    }
    if (cmd == NV0073_CMD_DP_MAIN_LINK_CTRL) {
        u32 *w = (u32 *)params;
        assert(h_object == NV_KMS_H_DISP_COMMON && size == 12U);
        assert(w[0] == 0U);
        record_ev(cmd, w[1], 0U, 0U, 0U, w[2]);
        if (w[2] == 0U && mock_main_link_powerdown_rc != 0U)
            return mock_main_link_powerdown_rc;
        return mock_main_link_rc;
    }
    if (cmd == NV0073_CMD_DP_GET_LINK_CONFIG) {
        u32 *w = (u32 *)params;
        assert(h_object == NV_KMS_H_DISP_COMMON && size == 24U);
        assert(w[0] == 0U);
        record_ev(cmd, w[1], 0U, 0U, 0U, mock_link_cfg_lanes);
        if (mock_link_cfg_rc != 0U)
            return mock_link_cfg_rc;
        w[2] = mock_link_cfg_lanes;
        w[3] = 0x14U;
        return 0U;
    }
    if (cmd == NV0073_CMD_DP_GET_EDP_DATA) {
        u32 *w = (u32 *)params;
        assert(h_object == NV_KMS_H_DISP_COMMON && size == 12U);
        assert(w[0] == 0U);
        record_ev(cmd, w[1], 0U, 0U, 0U, mock_edp_data);
        if (mock_edp_data_rc != 0U)
            return mock_edp_data_rc;
        w[2] = mock_edp_data;
        return 0U;
    }
    if (cmd == NV0073_CMD_DFP_GET_INFO) {
        assert(size == 16U);
        return 0U;
    }
    if (cmd == NV0073_CMD_DP_GET_CAPS) {
        assert(h_object == NV_KMS_H_DISP_COMMON && (size == 60U || size == 64U));
        memset(p + 8, 0, size - 8);
        memcpy(p + 0x08, &mock_gpu_cap_rate, 4);
        memcpy(p + 0x0c, &mock_gpu_dp_vers, 4);
        memcpy(p + 0x10, &mock_gpu_uhbr_mask, 4);
        return 0U;
    }
    if (cmd == NV0073_CMD_DP_SET_MANUAL_DISPLAYPORT) {
        record_ev(cmd, 0U, 0U, 0U, 0U, 0U);
        return 0U;
    }
    if (cmd == NV5070_CMD_SET_SOR_FLUSH_MODE) {
        u32 sor = 0U, head_mask = 0U;
        u8 enable = p[0x08];
        memcpy(&sor, p + 0x04, 4);
        memcpy(&head_mask, p + 0x0c, 4);
        record_ev(cmd, head_mask, sor, 0U, enable, p[0x09]);
        if (enable && mock_flush_enter_fail)
            return 0x1fU;
        return 0U;
    }
    if (cmd == NV0073_CMD_DP2X_LINK_TRAINING_CTRL) {
        u32 dpy = 0U, ctrl_cmd = 0U, data_in = 0U;
        assert(h_object == NV_KMS_H_DISP_COMMON && size == 24U);
        memcpy(&dpy, p + 0x04, 4);
        memcpy(&ctrl_cmd, p + 0x08, 4);
        memcpy(&data_in, p + 0x0c, 4);
        record_ev(cmd, dpy, ctrl_cmd, 0U, 0U, data_in);
        {
            const bool is_fake =
                (ctrl_cmd & NV0073_DP2X_CMD_FAKE_LINK_TRAINING_DONOT_TOGGLE_TRANSMISSION) != 0U;
            if (!is_fake && mock_dp2x_rc != 0U)
                return mock_dp2x_rc;
            if (!is_fake && mock_dp2x_normal_err != 0U)
                memcpy(p + 0x14, &mock_dp2x_normal_err, 4);
            if (is_fake && mock_dp2x_fake_err != 0U)
                memcpy(p + 0x14, &mock_dp2x_fake_err, 4);
        }
        return 0U;
    }
    if (cmd == NV0073_CMD_DP_CTRL) {
        u32 dpy = 0U, ctrl_cmd = 0U, data_in = 0U, data_out = 0U;
        assert(h_object == NV_KMS_H_DISP_COMMON && size == 28U);
        memcpy(&dpy, p + 0x04, 4);
        memcpy(&ctrl_cmd, p + 0x08, 4);
        memcpy(&data_in, p + 0x0c, 4);
        mock_dp_ctrl_calls++;
        mock_dp_ctrl_last_lanes = data_in & 0x1fU;
        mock_dp_ctrl_last_bw = (data_in >> 8) & 0xffU;
        record_ev(cmd, dpy, ctrl_cmd, 0U, 0U, data_in);
        if (mock_dp_ctrl_rc != 0U &&
            (ctrl_cmd & NV0073_DP_CMD_FAKE_LINK_TRAINING_DONOT_TOGGLE_TRANSMISSION) == 0U)
            return mock_dp_ctrl_rc;
        u32 bw = mock_dp_ctrl_trained_bw ? mock_dp_ctrl_trained_bw : mock_dp_ctrl_last_bw;
        u32 ln = mock_dp_ctrl_trained_lanes ? mock_dp_ctrl_trained_lanes : mock_dp_ctrl_last_lanes;
        data_out = (bw << 8) | ln;
        memcpy(p + 0x0c, &data_out, 4);
        return 0U;
    }
    if (cmd == NV0073_CMD_DP_CONFIGURE_FEC) {
        u32 dpy = 0U;
        memcpy(&dpy, p + 0x04, 4);
        record_ev(cmd, dpy, 0U, 0U, p[0x08], 0U);
        if (p[0x08] == 0U)
            mock_fec_off_calls++;
        return 0U;
    }
    if (cmd == NV0073_CMD_DP_CONFIG_STREAM) {
        record_ev(cmd, 0U, 0U, 0U, 0U, 0U);
        return 0U;
    }
    if (cmd == NV0073_CMD_DP_AUXCH_CTRL) {
        u32 dpy = 0U, aux_cmd = 0U, addr = 0U, sz_in = 0U;
        u32 sz_out = 0U, reply = 0U, retry_ms = 0U;
        assert(h_object == NV_KMS_H_DISP_COMMON && size == 48U);
        memcpy(&dpy, p + 0x04, 4);
        memcpy(&aux_cmd, p + 0x0c, 4);
        memcpy(&addr, p + 0x10, 4);
        memcpy(&sz_in, p + 0x24, 4);
        /* Verify exact per-display dp_aux_lock is held on every AUX transfer. */
        assert(active_dev != NULL);
        assert(dpy != 0U && (dpy & (dpy - 1U)) == 0U);
        assert(active_dev->dp_aux_lock[__ffs(dpy)].held == 1);

        u32 len = sz_in + 1U;
        if (aux_cmd == NV0073_DP_AUXCH_CMD_NATIVE_READ) {
            memset(p + 0x14, 0, 16);
            if (addr == NV_DPCD14_TRAINING_AUX_RD_INTERVAL) {
                if (mock_dpcd_probe_fail) {
                    if (mock_unplug_on_primary_fail != 0U) {
                        u32 unplug_bits = mock_unplug_on_primary_fail;
                        mock_unplug_on_primary_fail = 0U;
                        kms_hotplug_irq_trampoline((unsigned long)active_dev, 0U, unplug_bits);
                    }
                    return NV_ERR_INVALID_DATA;
                }
                p[0x14] = mock_dpcd_0e;
            } else if (addr == NV_DPCD_REV || addr == NV_DPCD14_EXTENDED_REV) {
                if (mock_dpcd_probe_fail)
                    return NV_ERR_INVALID_DATA;
                p[0x14] = mock_dpcd_rev;
                p[0x15] = mock_dpcd_bw;
                p[0x16] = mock_dpcd_lanes;
            } else if (addr == NV_DPCD14_DSC_CAPS_BASE) {
                if (mock_unplug_on_dsc_read != 0U) {
                    u32 unplug_bits = mock_unplug_on_dsc_read;
                    mock_unplug_on_dsc_read = 0U;
                    kms_hotplug_irq_trampoline((unsigned long)active_dev, 0U, unplug_bits);
                }
                if (!mock_dpcd_dsc_ok)
                    return 0x1fU;
                memcpy(p + 0x14, mock_dpcd_dsc, len <= 16U ? len : 16U);
            } else if (addr == NV_DPCD14_FEC_CAPABILITY) {
                if (!mock_dpcd_dsc_ok)
                    return 0x1fU;
                p[0x14] = mock_dpcd_fec_cap;
            } else if (addr == NV_DPCD14_EXTENDED_DPRX_SLEEP_WAKE_TIMEOUT_REQUEST) {
                mock_dpcd_2211_reads++;
                if (!mock_dpcd_2211_ok)
                    return 0x1fU;
                p[0x14] = mock_dpcd_2211;
            } else if (addr == NV_DPCD_LANE0_1_STATUS) {
                record_ev(cmd, dpy, aux_cmd, addr, mock_lane_status[0], mock_lane_status[2]);
                if (mock_lane_status_fail)
                    return NV_ERR_TIMEOUT;
                memcpy(p + 0x14, mock_lane_status, len <= 3U ? len : 3U);
            } else if (addr == NV_DPCD_SET_POWER) {
                record_ev(cmd, dpy, aux_cmd, addr, mock_dpcd_600, 0U);
                if (mock_dpcd_600_read_fail)
                    return NV_ERR_TIMEOUT;
                p[0x14] = mock_dpcd_600;
            } else {
                return 0x1fU;
            }
            sz_out = len;
            memcpy(p + 0x24, &sz_out, 4);
            memcpy(p + 0x28, &reply, 4);
            return 0U;
        }
        if (aux_cmd == NV0073_DP_AUXCH_CMD_NATIVE_WRITE) {
            u8 val = p[0x14];
            if (addr == NV_DPCD_EXTENDED_DPRX_WAKE_TIMEOUT) {
                mock_dpcd_119_writes++;
                mock_dpcd_119_val = val;
                record_ev(cmd, dpy, aux_cmd, addr, val, 0U);
                if (mock_dpcd_119_fail)
                    return NV_ERR_INVALID_DATA;
                sz_out = len;
                memcpy(p + 0x24, &sz_out, 4);
                memcpy(p + 0x28, &reply, 4);
                return 0U;
            }
            if (addr == NV_DPCD14_DSC_ENABLE) {
                record_ev(cmd, dpy, aux_cmd, addr, val, mock_dpcd_600);
                if (mock_dpcd_160_fail)
                    return NV_ERR_INVALID_DATA;
                if (mock_dpcd_160_need_d0 && mock_dpcd_600 != NV_DPCD_SET_POWER_VAL_D0_NORMAL)
                    return NV_ERR_TIMEOUT;
                mock_dpcd_160_writes++;
                mock_dpcd_160_last = val;
                sz_out = len;
                memcpy(p + 0x24, &sz_out, 4);
                memcpy(p + 0x28, &reply, 4);
                return 0U;
            }
            if (addr == NV_DPCD14_FEC_CONFIGURATION) {
                record_ev(cmd, dpy, aux_cmd, addr, val, mock_dpcd_600);
                if (mock_dpcd_160_need_d0 && mock_dpcd_600 != NV_DPCD_SET_POWER_VAL_D0_NORMAL)
                    return NV_ERR_TIMEOUT;
                mock_dpcd_120_writes++;
                mock_dpcd_120_last = val;
                sz_out = len;
                memcpy(p + 0x24, &sz_out, 4);
                memcpy(p + 0x28, &reply, 4);
                return 0U;
            }
            if (addr == NV_DPCD_SET_POWER) {
                mock_dpcd_600_wr_attempts++;
                record_ev(cmd, dpy, aux_cmd, addr, val, mock_dpcd_600_wr_attempts);
                if (mock_dpcd_600_wr_fail_d3 && val == NV_DPCD_SET_POWER_VAL_D3_PWRDWN)
                    return NV_ERR_TIMEOUT;
                if (mock_dpcd_600_wr_remove_at != 0U &&
                    mock_dpcd_600_wr_attempts >= mock_dpcd_600_wr_remove_at)
                    active_dev->removing = true;
                if (mock_dpcd_600_wr_fail_count > 0U) {
                    mock_dpcd_600_wr_fail_count--;
                    sz_out = mock_dpcd_600_wr_fail_sz;
                    reply = mock_dpcd_600_wr_fail_reply;
                    retry_ms = mock_dpcd_600_wr_fail_retry_ms;
                    memcpy(p + 0x24, &sz_out, 4);
                    memcpy(p + 0x28, &reply, 4);
                    memcpy(p + 0x2c, &retry_ms, 4);
                    return mock_dpcd_600_wr_fail_st;
                }
                mock_dpcd_600 = val;
                sz_out = len;
                memcpy(p + 0x24, &sz_out, 4);
                memcpy(p + 0x28, &reply, 4);
                return 0U;
            }
            return 0x1fU;
        }
    }
    return 0x1fU;
}

static unsigned long copy_from_user(void *dst, const void *src, unsigned long n) {
    memcpy(dst, src, n);
    return 0UL;
}
static unsigned long copy_to_user(void *dst, const void *src, unsigned long n) {
    memcpy(dst, src, n);
    return 0UL;
}
static void nv_rs_kms_client_dpy_attr(struct nv_rs_modeset_file *f, u32 *h, u32 *attr) {
    (void)f; (void)h; (void)attr;
}
static int nv_rs_nvkms_validate_set_dpy_attribute(u64 a, u32 s, u32 d, u32 h, u32 dpy) {
    (void)a; (void)s; (void)d; (void)h; (void)dpy; return 0;
}
static bool nv_rs_modeset_find_conn_type(struct nv_rs_modeset_file *f, u32 d, u32 h,
                                         u32 dpy, u32 *rm, u32 *ct) {
    (void)f; (void)d; (void)h; (void)dpy;
    if (rm) *rm = 0U;
    if (ct) *ct = 1U;
    return true;
}
static int nv_rs_nvkms_dpy_attr_valid(u32 attr, struct nv_rs_nvkms_attr_valid_values *vv) {
    (void)attr; vv->flags = 2U; vv->min_or_mask = 0; vv->max_val = 3; return 0;
}
static struct nv_rs_kms_device_slot *nv_rs_modeset_find_device_locked(
    struct nv_rs_modeset_file *f, u32 h) {
    (void)h; return &f->slot;
}
static bool nv_rs_modeset_is_owner_locked(struct nv_rs_modeset_file *f,
                                          struct nv_rs_kms_device_slot *s) {
    (void)s; return f->is_owner;
}
static bool nv_rs_modeset_perm_has_dpy_locked(struct nv_rs_modeset_file *f,
                                              struct nv_rs_kms_device_slot *s,
                                              u32 dh, u32 dpy) {
    (void)f; (void)s; (void)dh; (void)dpy; return false;
}
static int nv_rs_nvkms_dpy_attr_get(u32 r, u32 dpy, u32 attr, s64 *val) {
    (void)r; (void)dpy; assert(attr == 29U); *val = mock_dpms_attr; return 0;
}
static int nv_rs_nvkms_dpy_attr_set(u32 r, u32 dpy, u32 attr, s64 val) {
    (void)r; (void)dpy; assert(attr == 29U); mock_dpms_attr = val; return 0;
}
"""

HARNESS_MAIN = r"""
static void assert_all_locks_released(const struct nv_rs_kms_device *dev,
                                      const struct nv_rs_modeset_file *mf) {
    assert(nv_rs_modeset_owner_lock.held == 0);
    assert(nv_rs_kms_lock.held == 0);
    assert(nv_rs_dp_sink_lock.held == 0);
    assert(mf->lock.held == 0);
    assert(dev->commit_lock.held == 0);
    assert(dev->conn_probe_lock.held == 0);
    for (u32 i = 0U; i < 32U; i++)
        assert(dev->dp_aux_lock[i].held == 0);
}

static long send_dpms(struct nv_rs_modeset_file *mf, u32 dpy_id, s64 val) {
    struct { u32 dev_h, disp_h, dpy_id, attr; s64 val; u32 out_pad[2]; } req;
    struct nv_rs_kms_ioctl_params ip;

    memset(&req, 0, sizeof(req));
    req.dev_h = 1U;
    req.disp_h = 1U;
    req.dpy_id = dpy_id;
    req.attr = 29U;
    req.val = val;
    ip.address = (u64)(uintptr_t)&req;
    ip.size = 32U;
    return nv_rs_modeset_set_dpy_attribute(mf, &ip);
}

static void seed_sink_ex(struct nv_rs_kms_device *dev, u32 dpy_id, bool connected) {
    u32 gen = kms_dp_sink_begin_obs(dev, dpy_id);
    mutex_lock(kms_dp_aux_mutex(dev, dpy_id));
    kms_dp_refresh_sink_caps_locked(dev, dpy_id, connected, gen);
    mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
}

static void seed_sink(struct nv_rs_kms_device *dev, u32 dpy_id) {
    seed_sink_ex(dev, dpy_id, true);
}

static void reset_device(struct nv_rs_kms_device *dev, struct nv_rs_modeset_file *mf,
                         u32 dp1, u32 dp2, u32 edp) {
    memset(dev, 0, sizeof(*dev));
    memset(mf, 0, sizeof(*mf));
    dev->h_client = 0xc1d00001U;
    dev->num_heads = 2U;
    dev->dp_dpy_mask = dp1 | dp2 | edp;
    dev->edp_dpy_mask = edp;
    dev->rm_disp_ready = true;
    dev->has_physical_connectors = true;
    dev->core_ch_ready = true;
    dev->caps.core_channel_class = 0xc57dU;
    mf->is_owner = true;
    mf->slot.num_disps = 1U;
    mf->slot.num_heads = 2U;
    mf->slot.kms_dev = dev;
}

int main(void) {
    struct nv_rs_kms_device dev;
    struct nv_rs_modeset_file mf;
    const u32 DP   = 0x0800U; /* bit 11 */
    const u32 DP2  = 0x2000U; /* bit 13 */
    const u32 EDP  = 0x1000U; /* bit 12 */
    const u32 HDMI = 0x0400U; /* bit 10 */

    /* 1. Native DP 1.4 OFF (Off=3, Standby=1, Suspend=2) + unconditional 0x2211 read on DP 1.2:
     *    grants 0x00119 = 1, writes 0x00600 = 2 (D3), calls MAIN_LINK_CTRL(POWERDOWN),
     *    syncs Core, and never calls SET_MONITOR_POWER (0x00730295). */
    reset_device(&dev, &mf, DP, DP2, EDP);
    reset_mock(&dev);
    mock_dpcd_0e = 0x00U;
    mock_dpcd_rev = 0x12U; /* DP 1.2 without ext_block: still reads 0x2211 per stock */
    mock_dpcd_2211 = 3U;   /* 60 ms */
    seed_sink(&dev, DP);
    assert(mock_dpcd_2211_reads == 1U);
    assert(dev.dp_sink[11].state == KMS_DP_SINK_LIVE && dev.dp_sink[11].connected == 1U);
    assert(dev.dp_sink[11].dpcd_rev == 0x12U && dev.dp_sink[11].wake_timeout_ms == 60U);

    for (s64 off_val = 1; off_val <= 3; off_val++) {
        mock_dpcd_600 = NV_DPCD_SET_POWER_VAL_D0_NORMAL;
        mock_dpcd_119_writes = 0U;
        mock_core_idle_calls = 0U;
        ev_n = 0U;
        assert(send_dpms(&mf, DP, off_val) == 0);
        assert(mock_dpms_attr == off_val);
        assert(mock_core_idle_calls == 1U);
        assert(mock_dpcd_119_writes == 1U && mock_dpcd_119_val == 1U);
        assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D3_PWRDWN);
        bool saw_119 = false, saw_600_d3 = false, saw_ml_off = false, saw_mon_pwr = false;
        u32 idx_119 = 0U, idx_600 = 0U, idx_ml = 0U;
        for (u32 i = 0U; i < ev_n; i++) {
            if (evs[i].cmd == NV0073_CMD_DP_AUXCH_CTRL &&
                evs[i].aux_cmd == NV0073_DP_AUXCH_CMD_NATIVE_WRITE &&
                evs[i].aux_addr == NV_DPCD_EXTENDED_DPRX_WAKE_TIMEOUT) {
                saw_119 = true; idx_119 = i;
            }
            if (evs[i].cmd == NV0073_CMD_DP_AUXCH_CTRL &&
                evs[i].aux_cmd == NV0073_DP_AUXCH_CMD_NATIVE_WRITE &&
                evs[i].aux_addr == NV_DPCD_SET_POWER &&
                evs[i].aux_val == NV_DPCD_SET_POWER_VAL_D3_PWRDWN) {
                saw_600_d3 = true; idx_600 = i;
            }
            if (evs[i].cmd == NV0073_CMD_DP_MAIN_LINK_CTRL &&
                evs[i].arg == NV0073_DP_MAIN_LINK_CTRL_POWERDOWN) {
                saw_ml_off = true; idx_ml = i;
            }
            if (evs[i].cmd == NV0073_CMD_SPECIFIC_SET_MONITOR_POWER)
                saw_mon_pwr = true;
        }
        assert(saw_119 && saw_600_d3 && saw_ml_off && !saw_mon_pwr);
        assert(idx_119 < idx_600 && idx_600 < idx_ml);
        assert_all_locks_released(&dev, &mf);
    }

    /* 2. B1 (CRITICAL): Real kms_train_dp_link_locked() on DP 2.1 UHBR-capable GPU
     *    (dp_uhbr_capable=true, !dp_manual_enabled, non-DSC head exceeding nominal HBR limit):
     *    (a) DPMS ON wake passes &hs->pending_dsc_plan (never NULL) and fails cleanly with -EIO;
     *    (b) Direct kms_train_dp_link_locked(..., out_plan=NULL) also refuses cleanly without NULL write. */
    reset_device(&dev, &mf, DP, DP2, EDP);
    reset_mock(&dev);
    dev.dp_uhbr_capable = true;
    mock_gpu_dp_vers = 0x4U;
    mock_gpu_uhbr_mask = 0x1U; /* GPU supports UHBR, sink uhbr_known=0 -> eff_uhbr=0 */
    seed_sink(&dev, DP);
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dpy_id = DP;
    dev.heads[0].hw_sor = 0U;
    dev.heads[0].hw_sor_proto = NVDISP_SOR_PROTO_DP_A;
    dev.heads[0].hw_dsc_enabled = false;
    dev.heads[0].hw_fb_format = NV_DRM_FMT_ABGR2101010;
    dev.heads[0].hw_10bpc = true;
    dev.heads[0].hw_mode.hdisplay = 3840U;
    dev.heads[0].hw_mode.htotal = 4000U;
    dev.heads[0].hw_mode.vdisplay = 2160U;
    dev.heads[0].hw_mode.pixel_clock_khz = 1100000U; /* 33 Gbps > nominal HBR3 x4 (25.92 Gbps) */
    dev.dp_link_down_mask |= DP;
    mock_dpcd_600 = NV_DPCD_SET_POWER_VAL_D3_PWRDWN;
    mock_dpms_attr = 3;
    assert(send_dpms(&mf, DP, 0) == -EIO);
    assert(mock_dpms_attr == 3);
    assert((dev.dp_link_down_mask & DP) != 0U);
    assert_all_locks_released(&dev, &mf);
    /* Direct NULL out_plan check on the DP 2.1 refusal branch: */
    mutex_lock(&dev.commit_lock);
    mutex_lock(kms_dp_aux_mutex(&dev, DP));
    assert(!kms_train_dp_link_locked(&dev, DP, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                     &dev.heads[0].hw_mode, 1100000000ULL, true, false, NULL));
    mutex_unlock(kms_dp_aux_mutex(&dev, DP));
    mutex_unlock(&dev.commit_lock);
    assert_all_locks_released(&dev, &mf);

    /* 3. B2 (HIGH): 10-bit framebuffer downgraded to 8 bpc at modeset (hw_10bpc = false)
     *    on BOTH (a) DP 2.1 UHBR-capable GPU and (b) HBR2 sink: wake retrains at 8 bpc! */
    reset_device(&dev, &mf, DP, DP2, EDP);
    reset_mock(&dev);
    dev.dp_uhbr_capable = true;
    mock_gpu_dp_vers = 0x4U;
    mock_gpu_uhbr_mask = 0x1U;
    seed_sink(&dev, DP);
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dpy_id = DP;
    dev.heads[0].hw_sor = 1U;
    dev.heads[0].hw_sor_proto = NVDISP_SOR_PROTO_DP_A;
    dev.heads[0].hw_dsc_enabled = false;
    dev.heads[0].hw_fb_format = NV_DRM_FMT_ABGR2101010; /* 10-bit FB */
    dev.heads[0].hw_10bpc = false;                      /* downgraded to 8 bpc */
    dev.heads[0].hw_mode.hdisplay = 3840U;
    dev.heads[0].hw_mode.htotal = 4000U;
    dev.heads[0].hw_mode.vdisplay = 2160U;
    dev.heads[0].hw_mode.pixel_clock_khz = 1000000U; /* 8bpc=24 Gbps fits HBR3x4; 10bpc=30 Gbps does not */
    assert(send_dpms(&mf, DP, 3) == 0);
    mock_dp_ctrl_calls = 0U;
    assert(send_dpms(&mf, DP, 0) == 0);
    assert(mock_dp_ctrl_calls == 1U && mock_dp_ctrl_last_bw == 0x1eU && mock_dp_ctrl_last_lanes == 4U);
    assert((dev.dp_link_down_mask & DP) == 0U);
    assert_all_locks_released(&dev, &mf);

    /* 3b. HBR2 sink (5.4 Gbps x4 = 17.28 Gbps): 600 MHz 10-bit FB downgraded to 8 bpc
     *     (14.4 Gbps fits HBR2x4, 18 Gbps would need DSC) retrains uncompressed at 8 bpc: */
    reset_device(&dev, &mf, DP, DP2, EDP);
    reset_mock(&dev);
    mock_dpcd_bw = 0x14U; /* HBR2 */
    mock_dpcd_dsc_ok = false;
    seed_sink(&dev, DP);
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dpy_id = DP;
    dev.heads[0].hw_sor = 1U;
    dev.heads[0].hw_sor_proto = NVDISP_SOR_PROTO_DP_A;
    dev.heads[0].hw_dsc_enabled = false;
    dev.heads[0].hw_fb_format = NV_DRM_FMT_ABGR2101010;
    dev.heads[0].hw_10bpc = false;
    dev.heads[0].hw_mode.hdisplay = 3840U;
    dev.heads[0].hw_mode.htotal = 4000U;
    dev.heads[0].hw_mode.vdisplay = 2160U;
    dev.heads[0].hw_mode.pixel_clock_khz = 600000U; /* 8bpc=14.4 Gbps fits HBR2x4; 10bpc=18 Gbps does not */
    assert(send_dpms(&mf, DP, 3) == 0);
    mock_dp_ctrl_calls = 0U;
    assert(send_dpms(&mf, DP, 0) == 0);
    assert(mock_dp_ctrl_calls == 1U && mock_dp_ctrl_last_bw == 0x14U && mock_dp_ctrl_last_lanes == 4U);
    assert((dev.dp_link_down_mask & DP) == 0U);
    assert_all_locks_released(&dev, &mf);

    /* True 10-bpc DSC head (hw_10bpc = true) passes bpc=10 into DSC planner on wake: */
    reset_device(&dev, &mf, DP, DP2, EDP);
    reset_mock(&dev);
    seed_sink(&dev, DP);
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dpy_id = DP;
    dev.heads[0].hw_sor = 1U;
    dev.heads[0].hw_sor_proto = NVDISP_SOR_PROTO_DP_A;
    dev.heads[0].hw_dsc_enabled = true;
    dev.heads[0].hw_fb_format = NV_DRM_FMT_ABGR2101010;
    dev.heads[0].hw_10bpc = true;
    dev.heads[0].hw_mode.hdisplay = 3840U;
    dev.heads[0].hw_mode.htotal = 4000U;
    dev.heads[0].hw_mode.vdisplay = 2160U;
    dev.heads[0].hw_mode.pixel_clock_khz = 1000000U;
    dev.heads[0].hw_dsc_plan.dsc_enabled = 1U;
    dev.heads[0].hw_dsc_plan.link_bw = 0x1eU;
    dev.heads[0].hw_dsc_plan.lane_count = 4U;
    dev.heads[0].hw_dsc_plan.bpp_x16 = 128U;
    dev.heads[0].hw_dsc_plan.slice_count = 4U;
    dev.heads[0].hw_dsc_plan.tu_size = 64U;
    dev.heads[0].hw_dsc_plan.watermark = 20U;
    dev.heads[0].hw_dsc_plan.hblank_sym = 32U;
    dev.heads[0].hw_dsc_plan.vblank_sym = 128U;
    dev.dp_link_down_mask |= DP;
    mock_dpcd_600 = NV_DPCD_SET_POWER_VAL_D3_PWRDWN;
    mock_dsc_plan_calls = 0U;
    assert(send_dpms(&mf, DP, 0) == 0);
    assert(mock_dsc_plan_calls == 1U && mock_dsc_plan_last_bpc == 10U);
    assert_all_locks_released(&dev, &mf);

    /* 4. B3 (HIGH): 0x00600 retry policy:
     *    4a. NV_ERR_INVALID_DATA (0x25) recovers on retry (does NOT stop at attempt 1). */
    reset_device(&dev, &mf, DP, DP2, EDP);
    reset_mock(&dev);
    seed_sink(&dev, DP);
    mock_dpcd_600 = NV_DPCD_SET_POWER_VAL_D3_PWRDWN;
    mock_dpcd_600_wr_fail_count = 5U;
    mock_dpcd_600_wr_fail_st = NV_ERR_INVALID_DATA; /* 0x25 */
    mock_dpcd_600_wr_fail_reply = 0xffU;
    mock_dpcd_600_wr_fail_retry_ms = 0U;
    assert(send_dpms(&mf, DP, 0) == 0);
    assert(mock_dpcd_600_wr_attempts == 6U && mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D0_NORMAL);

    /*    4b. NACK reply with st=0 recovers on retry. */
    mock_dpcd_600 = NV_DPCD_SET_POWER_VAL_D3_PWRDWN;
    mock_dpcd_600_wr_attempts = 0U;
    mock_dpcd_600_wr_fail_count = 4U;
    mock_dpcd_600_wr_fail_st = 0U;
    mock_dpcd_600_wr_fail_reply = 0x1U; /* NACK */
    mock_dpcd_600_wr_fail_sz = 1U;
    assert(send_dpms(&mf, DP, 0) == 0);
    assert(mock_dpcd_600_wr_attempts == 5U);

    /*    4c. Zero-byte ACK (st=0, reply=0, sz=0) is rejected and retried. */
    mock_dpcd_600 = NV_DPCD_SET_POWER_VAL_D3_PWRDWN;
    mock_dpcd_600_wr_attempts = 0U;
    mock_dpcd_600_wr_fail_count = 3U;
    mock_dpcd_600_wr_fail_st = 0U;
    mock_dpcd_600_wr_fail_reply = 0x0U; /* ACK */
    mock_dpcd_600_wr_fail_sz = 0U;     /* zero bytes! */
    assert(send_dpms(&mf, DP, 0) == 0);
    assert(mock_dpcd_600_wr_attempts == 4U);

    /*    4d. 40-try floor is GUARANTEED even when retry_ms = 20 (> 500 ms total;
     *        must NOT stop at ~25 tries!). Also verify failed D3 skips MAIN_LINK_CTRL. */
    mock_dpcd_600 = NV_DPCD_SET_POWER_VAL_D0_NORMAL;
    mock_dpms_attr = 0;
    mock_dpcd_600_wr_attempts = 0U;
    mock_dpcd_600_wr_fail_count = 999U;
    mock_dpcd_600_wr_fail_st = NV_ERR_INVALID_DATA;
    mock_dpcd_600_wr_fail_reply = 0x2U;
    mock_dpcd_600_wr_fail_retry_ms = 20U;
    ev_n = 0U;
    assert(send_dpms(&mf, DP, 3) == -EIO);
    assert(mock_dpcd_600_wr_attempts == 40U);
    assert(mock_dpms_attr == 0);
    for (u32 i = 0U; i < ev_n; i++)
        assert(evs[i].cmd != NV0073_CMD_DP_MAIN_LINK_CTRL);

    /*    4e. Extended wake timeout (0x2211 = 0xff -> 5100 ms) runs past 40 tries until
     *        the full 5100 ms deadline elapses, both with retry_ms=0 AND with 1 ms defers
     *        (must NOT undercut 5100 ms at 200 or 600 tries). */
    reset_mock(&dev);
    mock_dpcd_2211 = 0xffU; /* 5100 ms */
    seed_sink(&dev, DP);
    assert(dev.dp_sink[11].wake_timeout_ms == 5100U);
    mock_dpcd_600 = NV_DPCD_SET_POWER_VAL_D3_PWRDWN;
    mock_dpcd_600_wr_attempts = 0U;
    mock_dpcd_600_wr_fail_count = 9999U;
    mock_dpcd_600_wr_fail_st = NV_ERR_TIMEOUT;
    mock_dpcd_600_wr_fail_reply = 0x2U;
    mock_dpcd_600_wr_fail_retry_ms = 0U;
    {
        u64 t0 = mock_now_ns;
        assert(send_dpms(&mf, DP, 0) == -EIO);
        assert(mock_dpcd_600_wr_attempts > 40U && mock_dpcd_600_wr_attempts <= 6000U);
        assert(mock_now_ns - t0 >= 5100000000ULL);
    }
    /* Same 5100 ms timeout with 1 ms defers: recovers at 5000 ms (5000 tries > 200/600). */
    mock_dpcd_600 = NV_DPCD_SET_POWER_VAL_D3_PWRDWN;
    mock_dpcd_600_wr_attempts = 0U;
    mock_dpcd_600_wr_fail_count = 5000U;
    mock_dpcd_600_wr_fail_retry_ms = 1U;
    {
        u64 t0 = mock_now_ns;
        assert(send_dpms(&mf, DP, 0) == 0);
        assert(mock_dpcd_600_wr_attempts == 5001U);
        assert(mock_now_ns - t0 == 5000000000ULL);
    }
    /* Exhausting the full 5100 ms at 1 ms defers returns -EIO at >= 5100 ms. */
    mock_dpcd_600 = NV_DPCD_SET_POWER_VAL_D3_PWRDWN;
    mock_dpcd_600_wr_attempts = 0U;
    mock_dpcd_600_wr_fail_count = 9999U;
    mock_dpcd_600_wr_fail_retry_ms = 1U;
    {
        u64 t0 = mock_now_ns;
        assert(send_dpms(&mf, DP, 0) == -EIO);
        assert(mock_dpcd_600_wr_attempts == 5101U);
        assert(mock_now_ns - t0 >= 5100000000ULL);
    }

    /*    4f. Mid-retry device removal breaks cleanly. */
    mock_dpcd_600_wr_attempts = 0U;
    mock_dpcd_600_wr_fail_count = 999U;
    mock_dpcd_600_wr_remove_at = 3U;
    assert(send_dpms(&mf, DP, 0) == -EIO);
    assert(mock_dpcd_600_wr_attempts == 3U);
    dev.removing = false;
    assert_all_locks_released(&dev, &mf);

    /* 5. B4 (HIGH): Stock EDID disableDpcdPowerOff WAR + early return, and eDP flows:
     *    5a. AUO 0xAF06 / 0x109B fetched lazily via kms_dp_fetch_edid_war_locked -> early return 0,
     *        NO 0x00600 write AND NO MAIN_LINK_CTRL(POWERDOWN). */
    reset_device(&dev, &mf, DP, DP2, EDP);
    reset_mock(&dev);
    seed_sink(&dev, EDP);
    mock_edid[8] = 0x06U; mock_edid[9] = 0xAFU;
    mock_edid[10] = 0x9BU; mock_edid[11] = 0x10U;
    mock_edp_data = NV0073_DP_GET_EDP_DATA_PANEL_POWER_ON;
    ev_n = 0U;
    assert(send_dpms(&mf, EDP, 3) == 0);
    assert(mock_edid_calls == 1U);
    assert(dev.dp_sink[12].edid_war_valid == 1U && dev.dp_sink[12].bypass_dpcd_off == 1U);
    assert(mock_dpcd_600_wr_attempts == 0U);
    for (u32 i = 0U; i < ev_n; i++)
        assert(evs[i].cmd != NV0073_CMD_DP_MAIN_LINK_CTRL);

    /*    5b. HP 0xF022 / 0x192F recorded via kms_get_edid() -> cached, early return 0 without re-reading EDID. */
    reset_device(&dev, &mf, DP, DP2, EDP);
    reset_mock(&dev);
    seed_sink(&dev, DP);
    mock_edid[8] = 0x22U; mock_edid[9] = 0xF0U;
    mock_edid[10] = 0x2FU; mock_edid[11] = 0x19U;
    {
        u8 edid_out[128];
        u32 edid_len = 0U;
        assert(kms_get_edid(&dev, DP, edid_out, sizeof(edid_out), &edid_len) == 0);
        assert(edid_len == 128U && mock_edid_calls == 1U);
    }
    ev_n = 0U;
    assert(send_dpms(&mf, DP, 3) == 0);
    assert(mock_edid_calls == 1U); /* used cached WAR flag */
    assert(mock_dpcd_600_wr_attempts == 0U);
    for (u32 i = 0U; i < ev_n; i++)
        assert(evs[i].cmd != NV0073_CMD_DP_MAIN_LINK_CTRL);

    /*    5c. Non-WAR eDP panel with RM bit 1 (0x2, previously misread as DPCD_POWER_OFF_DISABLE)
     *        MUST still write 0x00600 = D3 and power down main link (Stock never reads bit 1). */
    reset_device(&dev, &mf, DP, DP2, EDP);
    reset_mock(&dev);
    seed_sink(&dev, EDP);
    mock_edp_data = NV0073_DP_GET_EDP_DATA_PANEL_POWER_ON | (1U << 1);
    ev_n = 0U;
    assert(send_dpms(&mf, EDP, 3) == 0);
    assert(mock_dpcd_600_wr_attempts == 1U && mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D3_PWRDWN);
    assert(evs[ev_n - 1U].cmd == NV0073_CMD_DP_MAIN_LINK_CTRL &&
           evs[ev_n - 1U].arg == NV0073_DP_MAIN_LINK_CTRL_POWERDOWN);

    /*    5d. eDP OFF with confirmed-off panel suppresses POWERDOWN failure, whereas a
     *        failed GET_EDP_DATA query + failed POWERDOWN must propagate -EIO and roll back. */
    ev_n = 0U;
    mock_dpcd_600_wr_attempts = 0U;
    mock_edp_data = 0U;
    assert(send_dpms(&mf, EDP, 3) == 0);
    assert(mock_dpcd_600_wr_attempts == 0U);
    assert(evs[ev_n - 1U].cmd == NV0073_CMD_DP_MAIN_LINK_CTRL &&
           evs[ev_n - 1U].arg == NV0073_DP_MAIN_LINK_CTRL_POWERDOWN);

    mock_dpms_attr = 0;
    mock_main_link_powerdown_rc = 0x1fU;
    assert(send_dpms(&mf, EDP, 3) == 0);
    assert(mock_dpms_attr == 3 && (dev.dp_link_down_mask & EDP) != 0U);

    /* Repeated eDP OFF while panel power rail is still on but DPCD is already D3:
     * skips 0x600 write and succeeds even if redundant MAIN_LINK_CTRL(POWERDOWN) fails. */
    dev.dp_link_down_mask &= ~EDP;
    mock_dpms_attr = 3;
    mock_dpcd_600_wr_attempts = 0U;
    mock_edp_data = NV0073_DP_GET_EDP_DATA_PANEL_POWER_ON |
                    NV0073_DP_GET_EDP_DATA_DPCD_POWER_STATE_D3;
    assert(send_dpms(&mf, EDP, 3) == 0);
    assert(mock_dpcd_600_wr_attempts == 0U && mock_dpms_attr == 3);
    assert((dev.dp_link_down_mask & EDP) != 0U);

    dev.dp_link_down_mask &= ~EDP;
    mock_dpms_attr = 0;
    mock_edp_data = 0U;
    mock_edp_data_rc = 0x1fU;
    assert(send_dpms(&mf, EDP, 3) == -EIO);
    assert(mock_dpcd_600_wr_attempts == 0U);
    assert(mock_dpms_attr == 0 && (dev.dp_link_down_mask & EDP) == 0U);

    mock_main_link_powerdown_rc = 0U;
    ev_n = 0U;
    assert(send_dpms(&mf, EDP, 3) == 0);
    assert(mock_dpcd_600_wr_attempts == 0U);

    /*    5e. Failed eDP MAIN_LINK_CTRL(POWERUP) on ON returns -EIO and rolls back DPMS attr;
     *        when POWERUP succeeds, it runs BEFORE 0x00600 = D0 and retrains active head. */
    mock_dpms_attr = 3;
    mock_main_link_rc = 0x1fU;
    assert(send_dpms(&mf, EDP, 0) == -EIO);
    assert(mock_dpms_attr == 3 && mock_dpcd_600_wr_attempts == 0U);

    mock_main_link_rc = 0U;
    mock_edp_data_rc = 0U;
    mock_edp_data = NV0073_DP_GET_EDP_DATA_DPCD_POWER_STATE_D3;
    dev.heads[1].hw_active = true;
    dev.heads[1].hw_dpy_id = EDP;
    dev.heads[1].hw_sor = 0U;
    dev.heads[1].hw_sor_proto = NVDISP_SOR_PROTO_DP_B;
    dev.heads[1].hw_10bpc = false;
    dev.heads[1].hw_mode.hdisplay = 1920U;
    dev.heads[1].hw_mode.htotal = 2080U;
    dev.heads[1].hw_mode.vdisplay = 1080U;
    dev.heads[1].hw_mode.pixel_clock_khz = 148500U;
    ev_n = 0U;
    mock_dp_ctrl_calls = 0U;
    assert(send_dpms(&mf, EDP, 0) == 0);
    assert(mock_dpms_attr == 0 && mock_dp_ctrl_calls == 1U);
    {
        u32 idx_up = 999U, idx_d0 = 999U;
        for (u32 i = 0U; i < ev_n; i++) {
            if (evs[i].cmd == NV0073_CMD_DP_MAIN_LINK_CTRL &&
                evs[i].arg == NV0073_DP_MAIN_LINK_CTRL_POWERUP)
                idx_up = i;
            if (evs[i].cmd == NV0073_CMD_DP_AUXCH_CTRL &&
                evs[i].aux_cmd == NV0073_DP_AUXCH_CMD_NATIVE_WRITE &&
                evs[i].aux_addr == NV_DPCD_SET_POWER &&
                evs[i].aux_val == NV_DPCD_SET_POWER_VAL_D0_NORMAL)
                idx_d0 = i;
        }
        assert(idx_up < idx_d0 && idx_d0 < 999U);
    }

    /*    5f. Failed 0x00119 grant logs warning and still writes 0x00600 = D3. */
    reset_device(&dev, &mf, DP, DP2, EDP);
    reset_mock(&dev);
    mock_dpcd_2211 = 3U;
    seed_sink(&dev, DP);
    mock_dpcd_119_fail = true;
    assert(send_dpms(&mf, DP, 3) == 0);
    assert(mock_dpcd_119_writes >= 1U && mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D3_PWRDWN);
    assert_all_locks_released(&dev, &mf);

    /* 6. B5 (HIGH): DP 1.0 ON/OFF, Disconnected sink, Shared-SOR (DP1 + DP2):
     *    6a. DP 1.0 sink (DPCD rev 0x10): ON while awake skips DPCD 0x00600 read (even if
     *        0x600 would fail) and does not spuriously retrain; OFF skips 0x00600, STILL
     *        powers down main link, sets dp_link_down_mask, returns 0; ON after OFF skips
     *        0x00600 and retrains active head. */
    reset_device(&dev, &mf, DP, DP2, EDP);
    reset_mock(&dev);
    mock_dpcd_0e = 0x00U;
    mock_dpcd_rev = 0x10U;
    mock_dpcd_600_read_fail = true;
    seed_sink(&dev, DP);
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dpy_id = DP;
    dev.heads[0].hw_sor = 0U;
    dev.heads[0].hw_sor_proto = NVDISP_SOR_PROTO_DP_A;
    dev.heads[0].hw_10bpc = false;
    dev.heads[0].hw_mode.hdisplay = 1920U;
    dev.heads[0].hw_mode.htotal = 2080U;
    dev.heads[0].hw_mode.vdisplay = 1080U;
    dev.heads[0].hw_mode.pixel_clock_khz = 148500U;
    ev_n = 0U;
    mock_dp_ctrl_calls = 0U;
    assert(send_dpms(&mf, DP, 0) == 0);
    assert(mock_dp_ctrl_calls == 0U);
    for (u32 i = 0U; i < ev_n; i++)
        assert(!(evs[i].cmd == NV0073_CMD_DP_AUXCH_CTRL && evs[i].aux_addr == NV_DPCD_SET_POWER));
    ev_n = 0U;
    assert(send_dpms(&mf, DP, 3) == 0);
    assert(mock_dpcd_600_wr_attempts == 0U);
    assert((dev.dp_link_down_mask & DP) != 0U);
    {
        bool saw_ml_off = false;
        for (u32 i = 0U; i < ev_n; i++)
            if (evs[i].cmd == NV0073_CMD_DP_MAIN_LINK_CTRL &&
                evs[i].arg == NV0073_DP_MAIN_LINK_CTRL_POWERDOWN)
                saw_ml_off = true;
        assert(saw_ml_off);
    }
    mock_dp_ctrl_calls = 0U;
    assert(send_dpms(&mf, DP, 0) == 0);
    assert(mock_dpcd_600_wr_attempts == 0U && mock_dp_ctrl_calls == 1U);
    assert((dev.dp_link_down_mask & DP) == 0U);

    /*    6b. Disconnected sink (connected=0, no active head): returns 0 with ZERO AUX/RM calls. */
    reset_device(&dev, &mf, DP, DP2, EDP);
    reset_mock(&dev);
    seed_sink_ex(&dev, DP, false);
    ev_n = 0U;
    assert(send_dpms(&mf, DP, 3) == 0);
    assert(ev_n == 0U && mock_core_idle_calls == 0U);
    assert(send_dpms(&mf, DP, 0) == 0);
    assert(ev_n == 0U && mock_core_idle_calls == 0U);

    /*    6c. Shared-SOR guard with two DP outputs (DP + DP2) sharing SOR 2. */
    reset_device(&dev, &mf, DP, DP2, EDP);
    reset_mock(&dev);
    seed_sink(&dev, DP);
    seed_sink(&dev, DP2);
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dpy_id = DP;
    dev.heads[0].hw_sor = 2U;
    dev.heads[1].hw_active = true;
    dev.heads[1].hw_dpy_id = DP2;
    dev.heads[1].hw_sor = 2U;
    ev_n = 0U;
    assert(send_dpms(&mf, DP, 3) == 0);
    assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D3_PWRDWN);
    for (u32 i = 0U; i < ev_n; i++)
        assert(evs[i].cmd != NV0073_CMD_DP_MAIN_LINK_CTRL);
    assert_all_locks_released(&dev, &mf);

    /* 7. M1 (MEDIUM): Lost-link detection on DPMS ON when sink already reads D0
     *    and dp_link_down_mask == 0:
     *    7a. Healthy D0 + live RM lanes + locked DPCD 0x202..0x204 -> NO spurious retrain. */
    reset_device(&dev, &mf, DP, DP2, EDP);
    reset_mock(&dev);
    seed_sink(&dev, DP);
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dpy_id = DP;
    dev.heads[0].hw_sor = 0U;
    dev.heads[0].hw_sor_proto = NVDISP_SOR_PROTO_DP_A;
    dev.heads[0].hw_10bpc = false;
    dev.heads[0].hw_mode.hdisplay = 1920U;
    dev.heads[0].hw_mode.htotal = 2080U;
    dev.heads[0].hw_mode.vdisplay = 1080U;
    dev.heads[0].hw_mode.pixel_clock_khz = 148500U;
    mock_dp_ctrl_calls = 0U;
    assert(send_dpms(&mf, DP, 0) == 0);
    assert(mock_dp_ctrl_calls == 0U);

    /*    7b. RM GET_LINK_CONFIG reports laneCount == 0 -> retrains! */
    mock_link_cfg_lanes = 0U;
    assert(send_dpms(&mf, DP, 0) == 0);
    assert(mock_dp_ctrl_calls == 1U);

    /*    7c. DPCD 0x00202..0x00204 drops interlane align or lane 2 EQ -> retrains! */
    mock_link_cfg_lanes = 4U;
    mock_lane_status[2] = 0x00U; /* interlane align lost */
    assert(send_dpms(&mf, DP, 0) == 0);
    assert(mock_dp_ctrl_calls == 2U);
    mock_lane_status[2] = 0x01U;
    mock_lane_status[1] = 0x75U; /* lane 2 EQ lost */
    assert(send_dpms(&mf, DP, 0) == 0);
    assert(mock_dp_ctrl_calls == 3U);

    /*    7d. Externally sleeping sink (dp_link_down_mask == 0, 0x00600 == D3): D0 write
     *        succeeds, first retrain fails -> sends FAKE_LINK_TRAINING_DONOT_TOGGLE_TRANSMISSION
     *        at max link config BEFORE leaving SOR flush mode, returns -EIO with
     *        dp_link_down_mask latched so the next ON request STILL retrains even though
     *        0x00600 now reads D0 and lane status looks healthy. */
    ev_n = 0U;
    mock_dp_ctrl_calls = 0U;
    mock_lane_status[0] = 0x77U;
    mock_lane_status[1] = 0x77U;
    mock_lane_status[2] = 0x01U;
    dev.dp_link_down_mask = 0U;
    mock_dpcd_600 = NV_DPCD_SET_POWER_VAL_D3_PWRDWN;
    mock_dpms_attr = 3;
    mock_dp_ctrl_rc = 0x1fU;
    assert(send_dpms(&mf, DP, 0) == -EIO);
    assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D0_NORMAL);
    assert(mock_dp_ctrl_calls >= 2U);
    assert((dev.dp_link_down_mask & DP) != 0U);
    assert(mock_dpms_attr == 3);
    {
        u32 idx_fe = 999U, idx_real = 999U, idx_fake = 999U, idx_fx = 999U;
        for (u32 i = 0U; i < ev_n; i++) {
            if (evs[i].cmd == NV5070_CMD_SET_SOR_FLUSH_MODE && evs[i].aux_val == 1U && idx_fe == 999U)
                idx_fe = i;
            if (evs[i].cmd == NV0073_CMD_DP_CTRL &&
                (evs[i].aux_cmd & NV0073_DP_CMD_FAKE_LINK_TRAINING_DONOT_TOGGLE_TRANSMISSION) == 0U)
                idx_real = i;
            if (evs[i].cmd == NV0073_CMD_DP_CTRL &&
                (evs[i].aux_cmd & NV0073_DP_CMD_FAKE_LINK_TRAINING_DONOT_TOGGLE_TRANSMISSION) != 0U) {
                idx_fake = i;
                assert(((evs[i].arg >> 8) & 0xffU) == 0x1eU && (evs[i].arg & 0x1fU) == 4U);
            }
            if (evs[i].cmd == NV5070_CMD_SET_SOR_FLUSH_MODE && evs[i].aux_val == 0U && idx_fx == 999U)
                idx_fx = i;
        }
        assert(idx_fe < idx_real && idx_real < idx_fake && idx_fake < idx_fx && idx_fx < 999U);
    }
    /*    Detached head (hw_active == false) failed training must NOT send fake LT: */
    {
        dev.heads[0].hw_active = false;
        ev_n = 0U;
        mutex_lock(&dev.commit_lock);
        mutex_lock(kms_dp_aux_mutex(&dev, DP));
        assert(!kms_train_dp_link_locked(&dev, DP, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                         &dev.heads[0].hw_mode, 148500000ULL, false, false,
                                         &dev.heads[0].pending_dsc_plan));
        mutex_unlock(kms_dp_aux_mutex(&dev, DP));
        mutex_unlock(&dev.commit_lock);
        for (u32 i = 0U; i < ev_n; i++)
            assert(!(evs[i].cmd == NV0073_CMD_DP_CTRL &&
                     (evs[i].aux_cmd & NV0073_DP_CMD_FAKE_LINK_TRAINING_DONOT_TOGGLE_TRANSMISSION) != 0U));
        dev.heads[0].hw_active = true;
    }
    /*    7e. Uncompressed SST active head with !dp_manual_enabled must NOT train when flush
     *        mode entry is refused (dp_connectorimpl.cpp:6001): */
    {
        dev.dp_manual_enabled = false;
        ev_n = 0U;
        mock_dp_ctrl_calls = 0U;
        mock_dp_ctrl_rc = 0U;
        mock_flush_enter_fail = true;
        assert(send_dpms(&mf, DP, 0) == -EIO);
        assert(mock_dp_ctrl_calls == 0U);
        for (u32 i = 0U; i < ev_n; i++)
            assert(!(evs[i].cmd == NV5070_CMD_SET_SOR_FLUSH_MODE && evs[i].aux_val == 0U));
        mock_flush_enter_fail = false;
    }
    {
        u32 prev_calls = mock_dp_ctrl_calls;
        mock_dp_ctrl_rc = 0U;
        assert(send_dpms(&mf, DP, 0) == 0);
        assert(mock_dp_ctrl_calls == prev_calls + 1U);
    }
    assert((dev.dp_link_down_mask & DP) == 0U);
    assert(mock_dpms_attr == 0);
    assert_all_locks_released(&dev, &mf);

    /*    7f. Active DSC head failed DPMS wake: sends DP 1.x fake LT (without ENABLE_FEC_TRUE)
     *        BEFORE exiting SOR flush mode and marks hw_detach_pending = true. */
    reset_device(&dev, &mf, DP, DP2, EDP);
    reset_mock(&dev);
    seed_sink(&dev, DP);
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dpy_id = DP;
    dev.heads[0].hw_sor = 0U;
    dev.heads[0].hw_sor_proto = NVDISP_SOR_PROTO_DP_A;
    dev.heads[0].hw_dsc_enabled = true;
    dev.heads[0].hw_10bpc = true;
    dev.heads[0].hw_mode.hdisplay = 3840U;
    dev.heads[0].hw_mode.htotal = 4000U;
    dev.heads[0].hw_mode.vdisplay = 2160U;
    dev.heads[0].hw_mode.pixel_clock_khz = 1188000U;
    dev.dp_link_down_mask |= DP;
    mock_dpcd_600 = NV_DPCD_SET_POWER_VAL_D3_PWRDWN;
    mock_dpms_attr = 3;
    mock_dp_ctrl_rc = 0x1fU;
    ev_n = 0U;
    assert(send_dpms(&mf, DP, 0) == -EIO);
    assert(dev.heads[0].hw_detach_pending == true);
    {
        u32 idx_fe = 999U, idx_dsc = 999U, idx_fake = 999U, idx_fx = 999U;
        for (u32 i = 0U; i < ev_n; i++) {
            if (evs[i].cmd == NV5070_CMD_SET_SOR_FLUSH_MODE && evs[i].aux_val == 1U && idx_fe == 999U)
                idx_fe = i;
            if (evs[i].cmd == NV0073_CMD_DP_CTRL &&
                (evs[i].aux_cmd & NV0073_DP_CMD_ENABLE_FEC_TRUE) != 0U &&
                (evs[i].aux_cmd & NV0073_DP_CMD_FAKE_LINK_TRAINING_DONOT_TOGGLE_TRANSMISSION) == 0U)
                idx_dsc = i;
            if (evs[i].cmd == NV0073_CMD_DP_CTRL &&
                (evs[i].aux_cmd & NV0073_DP_CMD_FAKE_LINK_TRAINING_DONOT_TOGGLE_TRANSMISSION) != 0U) {
                idx_fake = i;
                assert((evs[i].aux_cmd & NV0073_DP_CMD_ENABLE_FEC_TRUE) == 0U);
            }
            if (evs[i].cmd == NV5070_CMD_SET_SOR_FLUSH_MODE && evs[i].aux_val == 0U && idx_fx == 999U)
                idx_fx = i;
        }
        assert(idx_fe < idx_dsc && idx_dsc < idx_fake && idx_fake < idx_fx && idx_fx < 999U);
    }
    assert_all_locks_released(&dev, &mf);

    /*    7g. Active UHBR (DP 2.x) head failed DPMS wake: sends 4-stage DP2X fake LT
     *        (NV0073_DP2X_CMD_FAKE_LINK_TRAINING_DONOT_TOGGLE_TRANSMISSION at max UHBR20 rate)
     *        BEFORE exiting SOR flush mode. */
    reset_device(&dev, &mf, DP, DP2, EDP);
    reset_mock(&dev);
    mock_gpu_dp_vers = 0x4U;
    mock_gpu_uhbr_mask = 0x5U; /* UHBR10 + UHBR20 */
    mock_rx_uhbr_ok = true;
    mock_rx_uhbr_mask = 0x5U;
    seed_sink(&dev, DP);
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dpy_id = DP;
    dev.heads[0].hw_sor = 0U;
    dev.heads[0].hw_sor_proto = NVDISP_SOR_PROTO_DP_A;
    dev.heads[0].hw_dsc_enabled = false;
    dev.heads[0].hw_10bpc = true;
    dev.heads[0].hw_mode.hdisplay = 3840U;
    dev.heads[0].hw_mode.htotal = 4000U;
    dev.heads[0].hw_mode.vdisplay = 2160U;
    dev.heads[0].hw_mode.pixel_clock_khz = 1100000U; /* 33 Gbps -> UHBR10 & UHBR20 eligible */
    dev.dp_link_down_mask |= DP;
    mock_dpcd_600 = NV_DPCD_SET_POWER_VAL_D3_PWRDWN;
    mock_dpms_attr = 3;
    mock_dp2x_rc = 0x1fU;
    mock_dp2x_fake_err = 0x1U; /* fake DP2X stages must continue despite non-zero reply err (M1) */
    ev_n = 0U;
    assert(send_dpms(&mf, DP, 0) == -EIO);
    {
        u32 idx_fe = 999U, idx_real = 999U, idx_fake_first = 999U, idx_fake_last = 0U, idx_fx = 999U;
        u32 fake_stages = 0U;
        for (u32 i = 0U; i < ev_n; i++) {
            if (evs[i].cmd == NV5070_CMD_SET_SOR_FLUSH_MODE && evs[i].aux_val == 1U && idx_fe == 999U)
                idx_fe = i;
            if (evs[i].cmd == NV0073_CMD_DP2X_LINK_TRAINING_CTRL &&
                (evs[i].aux_cmd & NV0073_DP2X_CMD_FAKE_LINK_TRAINING_DONOT_TOGGLE_TRANSMISSION) == 0U)
                idx_real = i;
            if (evs[i].cmd == NV0073_CMD_DP2X_LINK_TRAINING_CTRL &&
                (evs[i].aux_cmd & NV0073_DP2X_CMD_FAKE_LINK_TRAINING_DONOT_TOGGLE_TRANSMISSION) != 0U) {
                if (idx_fake_first == 999U)
                    idx_fake_first = i;
                idx_fake_last = i;
                fake_stages++;
                assert(evs[i].arg == ((0x0cU << 4) | 4U)); /* max UHBR20 x4 */
            }
            if (evs[i].cmd == NV5070_CMD_SET_SOR_FLUSH_MODE && evs[i].aux_val == 0U && idx_fx == 999U)
                idx_fx = i;
        }
        assert(fake_stages == 4U);
        assert(idx_fe < idx_real && idx_real < idx_fake_first && idx_fake_last < idx_fx && idx_fx < 999U);
    }
    assert_all_locks_released(&dev, &mf);

    /*    7h. Separate normal-stage UHBR reply-error test (st == 0, reply err != 0):
     *        normal DP2X stages MUST reject non-zero reply err even when RM status is 0,
     *        then run all 4 fake stages before the first flush exit. */
    mock_dpcd_600 = NV_DPCD_SET_POWER_VAL_D3_PWRDWN;
    mock_dpms_attr = 3;
    mock_dp2x_rc = 0U;
    mock_dp2x_normal_err = 0x1U;
    mock_dp2x_fake_err = 0x1U;
    ev_n = 0U;
    assert(send_dpms(&mf, DP, 0) == -EIO);
    {
        u32 idx_fe = 999U, idx_real = 999U, idx_fake_first = 999U, idx_fake_last = 0U, idx_fx = 999U;
        u32 normal_stages = 0U, fake_stages = 0U;
        for (u32 i = 0U; i < ev_n; i++) {
            if (evs[i].cmd == NV5070_CMD_SET_SOR_FLUSH_MODE && evs[i].aux_val == 1U && idx_fe == 999U)
                idx_fe = i;
            if (evs[i].cmd == NV0073_CMD_DP2X_LINK_TRAINING_CTRL &&
                (evs[i].aux_cmd & NV0073_DP2X_CMD_FAKE_LINK_TRAINING_DONOT_TOGGLE_TRANSMISSION) == 0U) {
                idx_real = i;
                normal_stages++;
            }
            if (evs[i].cmd == NV0073_CMD_DP2X_LINK_TRAINING_CTRL &&
                (evs[i].aux_cmd & NV0073_DP2X_CMD_FAKE_LINK_TRAINING_DONOT_TOGGLE_TRANSMISSION) != 0U) {
                if (idx_fake_first == 999U)
                    idx_fake_first = i;
                idx_fake_last = i;
                fake_stages++;
            }
            if (evs[i].cmd == NV5070_CMD_SET_SOR_FLUSH_MODE && evs[i].aux_val == 0U && idx_fx == 999U)
                idx_fx = i;
        }
        assert(normal_stages == 2U && fake_stages == 4U);
        assert(idx_fe < idx_real && idx_real < idx_fake_first && idx_fake_last < idx_fx && idx_fx < 999U);
    }
    assert_all_locks_released(&dev, &mf);

    /* 8. M2 (MEDIUM): Probe/hotplug failure during DPMS D3 preserves live sink caps;
     *    unplug clears caps & dp_link_down_mask; waking fake-capped connected sink refreshes caps. */
    reset_device(&dev, &mf, DP, DP2, EDP);
    reset_mock(&dev);
    mock_dpcd_2211 = 5U; /* 100 ms */
    seed_sink(&dev, DP);
    assert(dev.dp_sink[11].state == KMS_DP_SINK_LIVE && dev.dp_sink[11].dsc_ok == 1U);
    assert(dev.dp_sink[11].wake_timeout_ms == 100U);
    assert(send_dpms(&mf, DP, 3) == 0);
    assert((dev.dp_link_down_mask & DP) != 0U);
    /* Probe fails while in D3: live DSC + wake_timeout_ms MUST survive! */
    mock_dpcd_probe_fail = true;
    seed_sink(&dev, DP);
    assert(dev.dp_sink[11].state == KMS_DP_SINK_LIVE && dev.dp_sink[11].dsc_ok == 1U);
    assert(dev.dp_sink[11].wake_timeout_ms == 100U);
    /* N3: partial D3 probe failure (0x000e + 16-byte block succeed, but 0x2211/DSC/FEC fail)
     *     MUST preserve live DSC/FEC/wake-timeout caps while the same monitor sleeps (both
     *     when EDID matches and when EDID is unreadable in D3): */
    mock_dpcd_probe_fail = false;
    mock_dpcd_dsc_ok = false;
    mock_dpcd_2211_ok = false;
    seed_sink(&dev, DP);
    assert(dev.dp_sink[11].state == KMS_DP_SINK_LIVE && dev.dp_sink[11].dsc_ok == 1U);
    assert(dev.dp_sink[11].fec_cap == 1U && dev.dp_sink[11].wake_timeout_ms == 100U);
    mock_edid_ok = false;
    seed_sink(&dev, DP);
    assert(dev.dp_sink[11].state == KMS_DP_SINK_LIVE && dev.dp_sink[11].dsc_ok == 1U);
    assert(dev.dp_sink[11].fec_cap == 1U && dev.dp_sink[11].wake_timeout_ms == 100U);
    assert(dev.dp_sink[11].edid_id_valid == 1U && dev.dp_sink[11].edid_war_valid == 1U);
    mock_edid_ok = true;
    mock_dpcd_dsc_ok = true;
    mock_dpcd_2211_ok = true;
    /* 8b: Replacement monitor with different DPCD identity (DP 1.4 DSC -> DP 1.2 non-DSC,
     *     failed optional reads, NO unplug IRQ) MUST NOT inherit Monitor A's DSC/FEC/wake/WAR: */
    {
        mock_dpcd_0e = 0x00U;
        mock_dpcd_rev = 0x12U;
        mock_dpcd_dsc_ok = false;
        mock_dpcd_2211_ok = false;
        seed_sink(&dev, DP);
        assert(dev.dp_sink[11].state == KMS_DP_SINK_LIVE && dev.dp_sink[11].dpcd_rev == 0x12U);
        assert(dev.dp_sink[11].dsc_ok == 0U && dev.dp_sink[11].fec_cap == 0U);
        assert(dev.dp_sink[11].wake_timeout_ms == 0U);
        assert(dev.dp_sink[11].edid_war_valid == 0U && dev.dp_sink[11].edid_id_valid == 0U);
        /* Restore Monitor A and sleep again for 8c/8d. */
        mock_dpcd_0e = 0x80U;
        mock_dpcd_rev = 0x14U;
        mock_dpcd_2211 = 5U;
        mock_dpcd_dsc_ok = true;
        mock_dpcd_2211_ok = true;
        seed_sink(&dev, DP);
        assert(send_dpms(&mf, DP, 3) == 0);
        assert(dev.dp_sink[11].dsc_ok == 1U && dev.dp_sink[11].wake_timeout_ms == 100U);
        assert(dev.dp_sink[11].edid_id_valid == 1U && dev.dp_sink[11].bypass_dpcd_off == 0U);
    }
    /* 8c: Replacement monitor with IDENTICAL 16-byte DPCD block + failed optional reads,
     *     but different EDID identity (bytes 8..15, AUO WAR panel) MUST NOT inherit Monitor A's
     *     DSC/FEC/wake_timeout_ms AND picks up Monitor B's fresh EDID WAR: */
    {
        u8 saved_edid[128];
        memcpy(saved_edid, mock_edid, sizeof(saved_edid));
        mock_edid[8] = 0x06U;
        mock_edid[9] = 0xAFU;
        mock_edid[10] = 0x9BU;
        mock_edid[11] = 0x10U;
        mock_dpcd_dsc_ok = false;
        mock_dpcd_2211_ok = false;
        seed_sink(&dev, DP);
        assert(dev.dp_sink[11].state == KMS_DP_SINK_LIVE && dev.dp_sink[11].dpcd_rev == 0x14U);
        assert(dev.dp_sink[11].dsc_ok == 0U && dev.dp_sink[11].fec_cap == 0U);
        assert(dev.dp_sink[11].wake_timeout_ms == 0U);
        assert(dev.dp_sink[11].edid_war_valid == 1U && dev.dp_sink[11].bypass_dpcd_off == 1U);
        assert(dev.dp_sink[11].edid_id_valid == 1U &&
               memcmp(dev.dp_sink[11].edid_id, mock_edid + 8, 8) == 0);
        memcpy(mock_edid, saved_edid, sizeof(saved_edid));
        mock_dpcd_dsc_ok = true;
        mock_dpcd_2211_ok = true;
        seed_sink(&dev, DP);
        assert(send_dpms(&mf, DP, 3) == 0);
        assert(dev.dp_sink[11].dsc_ok == 1U && dev.dp_sink[11].wake_timeout_ms == 100U);
    }
    /* 8d: Single coalesced unplug+plug hotplug callback (both dpy_mask == DP AND
     *     unplug_mask == DP in one kms_hotplug_irq_trampoline call) MUST invalidate asleep
     *     cap preservation on BOTH primary-read failure and optional-read failure; meanwhile
     *     unplugging a different display (DP2) MUST keep sleeping Monitor A (DP) intact: */
    {
        /* Unplugging unrelated display DP2 does NOT disturb sleeping Monitor A on DP: */
        kms_hotplug_irq_trampoline((unsigned long)&dev, 0U, DP2);
        mock_dpcd_probe_fail = true;
        seed_sink(&dev, DP);
        assert(dev.dp_sink[11].state == KMS_DP_SINK_LIVE && dev.dp_sink[11].dsc_ok == 1U);
        assert(dev.dp_sink[11].wake_timeout_ms == 100U);
        mock_dpcd_probe_fail = false;
        mock_edid_ok = false;
        mock_dpcd_dsc_ok = false;
        mock_dpcd_2211_ok = false;
        seed_sink(&dev, DP);
        assert(dev.dp_sink[11].state == KMS_DP_SINK_LIVE && dev.dp_sink[11].dsc_ok == 1U);
        assert(dev.dp_sink[11].fec_cap == 1U && dev.dp_sink[11].wake_timeout_ms == 100U);
        mock_edid_ok = true;
        mock_dpcd_dsc_ok = true;
        mock_dpcd_2211_ok = true;

        /* Single coalesced callback carrying both plug=DP and unplug=DP invalidates primary-fail preservation: */
        kms_hotplug_irq_trampoline((unsigned long)&dev, DP, DP);
        mock_dpcd_probe_fail = true;
        seed_sink(&dev, DP);
        assert(dev.dp_sink[11].state == KMS_DP_SINK_FAKE && dev.dp_sink[11].dsc_ok == 0U);
        mock_dpcd_probe_fail = false;
        seed_sink(&dev, DP);
        assert(send_dpms(&mf, DP, 3) == 0);
        assert(dev.dp_sink[11].state == KMS_DP_SINK_LIVE && dev.dp_sink[11].dsc_ok == 1U);

        /* Single coalesced callback carrying both plug=DP and unplug=DP invalidates optional-fail preservation: */
        kms_hotplug_irq_trampoline((unsigned long)&dev, DP, DP);
        mock_edid_ok = false;
        mock_dpcd_dsc_ok = false;
        mock_dpcd_2211_ok = false;
        seed_sink(&dev, DP);
        assert(dev.dp_sink[11].state == KMS_DP_SINK_LIVE);
        assert(dev.dp_sink[11].dsc_ok == 0U && dev.dp_sink[11].fec_cap == 0U);
        assert(dev.dp_sink[11].wake_timeout_ms == 0U && dev.dp_sink[11].edid_war_valid == 0U);
        mock_edid_ok = true;
        mock_dpcd_dsc_ok = true;
        mock_dpcd_2211_ok = true;
        seed_sink(&dev, DP);
        assert(send_dpms(&mf, DP, 3) == 0);
    }
    /* 8e: Mid-refresh unplug-only IRQ firing AFTER keep_asleep was computed (during optional
     *     DSC read) MUST invalidate every preserved field (including UHBR) at publication time,
     *     and an unplug racing during a failed primary read MUST fall back to fake caps: */
    {
        mock_rx_uhbr_ok = true;
        mock_rx_uhbr_mask = 0x7U;
        seed_sink(&dev, DP);
        assert(send_dpms(&mf, DP, 3) == 0);
        assert(dev.dp_sink[11].state == KMS_DP_SINK_LIVE && dev.dp_sink[11].dsc_ok == 1U);
        assert(dev.dp_sink[11].wake_timeout_ms == 100U && dev.dp_sink[11].edid_war_valid == 1U);
        assert(dev.dp_sink[11].uhbr_known == 1U && dev.dp_sink[11].uhbr_mask == 0x7U);
        mock_edid_ok = false;
        mock_dpcd_dsc_ok = false;
        mock_dpcd_2211_ok = false;
        mock_rx_uhbr_ok = false;
        mock_unplug_on_dsc_read = DP;
        seed_sink(&dev, DP);
        assert(dev.dp_sink[11].state == KMS_DP_SINK_LIVE);
        assert(dev.dp_sink[11].dsc_ok == 0U && dev.dp_sink[11].fec_cap == 0U);
        assert(dev.dp_sink[11].wake_timeout_ms == 0U);
        assert(dev.dp_sink[11].edid_war_valid == 0U && dev.dp_sink[11].edid_id_valid == 0U);
        assert(dev.dp_sink[11].uhbr_known == 0U && dev.dp_sink[11].uhbr_mask == 0U);
        mock_edid_ok = true;
        mock_dpcd_dsc_ok = true;
        mock_dpcd_2211_ok = true;
        mock_rx_uhbr_ok = true;
        seed_sink(&dev, DP);
        assert(send_dpms(&mf, DP, 3) == 0);
        assert(dev.dp_sink[11].state == KMS_DP_SINK_LIVE && dev.dp_sink[11].uhbr_known == 1U);

        /* Unplug racing during a failed primary DPCD read aborts keep-live and stores fake: */
        mock_dpcd_probe_fail = true;
        mock_unplug_on_primary_fail = DP;
        seed_sink(&dev, DP);
        assert(dev.dp_sink[11].state == KMS_DP_SINK_FAKE);
        assert(dev.dp_sink[11].dsc_ok == 0U && dev.dp_sink[11].uhbr_known == 0U);
        mock_dpcd_probe_fail = false;
        mock_rx_uhbr_ok = false;
        mock_rx_uhbr_mask = 0U;
        seed_sink(&dev, DP);
        assert(send_dpms(&mf, DP, 3) == 0);
    }
    /* N2: a stale disconnect observation (old gen) MUST NOT clear dp_link_down_mask or live caps: */
    {
        u32 stale_gen = kms_dp_sink_begin_obs(&dev, DP);
        u32 fresh_gen = kms_dp_sink_begin_obs(&dev, DP);
        (void)fresh_gen;
        mutex_lock(kms_dp_aux_mutex(&dev, DP));
        kms_dp_refresh_sink_caps_locked(&dev, DP, false, stale_gen);
        mutex_unlock(kms_dp_aux_mutex(&dev, DP));
        assert(dev.dp_sink[11].state == KMS_DP_SINK_LIVE && dev.dp_sink[11].connected == 1U);
        assert((dev.dp_link_down_mask & DP) != 0U);
    }
    /* N4: truly disconnected sink (connected == 0 & dsc_disconnected_mask set) WITH an active
     *     head returns 0 immediately with zero AUX/RM/Core traffic for both OFF and ON: */
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dpy_id = DP;
    dev.heads[0].hw_sor = 0U;
    dev.heads[0].hw_sor_proto = NVDISP_SOR_PROTO_DP_A;
    dev.heads[0].hw_mode.hdisplay = 1920U;
    dev.heads[0].hw_mode.pixel_clock_khz = 148500U;
    dev.dp_sink[11].connected = 0U;
    dev.dsc_disconnected_mask |= DP;
    ev_n = 0U;
    mock_core_idle_calls = 0U;
    assert(send_dpms(&mf, DP, 3) == 0);
    assert(send_dpms(&mf, DP, 0) == 0);
    assert(ev_n == 0U && mock_core_idle_calls == 0U);
    /* R1: replugged monitor (kms_hotplug_work_fn refreshed sink.connected == 1 while
     *     dsc_disconnected_mask is still set until next probe/modeset) MUST NOT false-succeed:
     *     DPMS ON must issue 0x600 D0 traffic and retrain the active head, and DPMS OFF must
     *     write D3: */
    dev.dp_sink[11].connected = 1U;
    mock_dpcd_600 = NV_DPCD_SET_POWER_VAL_D3_PWRDWN;
    {
        u32 prev_ctrl = mock_dp_ctrl_calls;
        ev_n = 0U;
        assert(send_dpms(&mf, DP, 0) == 0);
        assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D0_NORMAL);
        assert(mock_dp_ctrl_calls == prev_ctrl + 1U);
        assert((dev.dp_link_down_mask & DP) == 0U);
        assert(ev_n > 0U);
        assert(send_dpms(&mf, DP, 3) == 0);
        assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D3_PWRDWN);
        assert((dev.dp_link_down_mask & DP) != 0U);
    }
    dev.dsc_disconnected_mask &= ~DP;
    dev.heads[0].hw_active = false;
    /* Unplug during D3 with current gen DOES clear caps & dp_link_down_mask: */
    seed_sink_ex(&dev, DP, false);
    assert(dev.dp_sink[11].state == KMS_DP_SINK_FAKE && dev.dp_sink[11].connected == 0U);
    assert((dev.dp_link_down_mask & DP) == 0U);
    /* Connected sink whose initial probe fell back to fake refreshes live caps after D0 wake: */
    mock_dpcd_probe_fail = true;
    seed_sink_ex(&dev, DP, true);
    assert(dev.dp_sink[11].state == KMS_DP_SINK_FAKE && dev.dp_sink[11].connected == 1U);
    mock_dpcd_probe_fail = false;
    mock_dpcd_600 = NV_DPCD_SET_POWER_VAL_D3_PWRDWN;
    assert(send_dpms(&mf, DP, 0) == 0);
    assert(dev.dp_sink[11].state == KMS_DP_SINK_LIVE && dev.dp_sink[11].dsc_ok == 1U);
    assert_all_locks_released(&dev, &mf);

    /* 9. M3 / N1 (MAJOR):
     *    9a. Active DSC head whose wake plan changes tears down sink DSC, sets hw_detach_pending,
     *        keeps dp_link_down_mask armed, rolls back DPMS attr, AND a second DPMS ON still
     *        returns -EIO with dp_link_down_mask armed and attr rolled back! */
    reset_device(&dev, &mf, DP, DP2, EDP);
    reset_mock(&dev);
    seed_sink(&dev, DP);
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dpy_id = DP;
    dev.heads[0].hw_sor = 0U;
    dev.heads[0].hw_sor_proto = NVDISP_SOR_PROTO_DP_A;
    dev.heads[0].hw_dsc_enabled = true;
    dev.heads[0].hw_10bpc = false;
    dev.heads[0].hw_mode.hdisplay = 3840U;
    dev.heads[0].hw_mode.htotal = 4000U;
    dev.heads[0].hw_mode.vdisplay = 2160U;
    dev.heads[0].hw_mode.pixel_clock_khz = 1100000U;
    dev.heads[0].hw_dsc_plan.dsc_enabled = 1U;
    dev.heads[0].hw_dsc_plan.link_bw = 0x1eU;
    dev.heads[0].hw_dsc_plan.lane_count = 4U;
    dev.heads[0].hw_dsc_plan.bpp_x16 = 128U;
    dev.heads[0].hw_dsc_plan.slice_count = 4U;
    dev.heads[0].hw_dsc_plan.tu_size = 64U;
    dev.heads[0].hw_dsc_plan.watermark = 20U;
    dev.heads[0].hw_dsc_plan.hblank_sym = 32U;
    dev.heads[0].hw_dsc_plan.vblank_sym = 128U;
    assert(send_dpms(&mf, DP, 3) == 0);
    /* Force a different replanned bpp on wake: */
    mock_dsc_plan_bpp_x16 = 144U;
    mock_dpcd_160_writes = 0U;
    mock_fec_off_calls = 0U;
    assert(send_dpms(&mf, DP, 0) == -EIO);
    assert(mock_dpms_attr == 3);
    assert(dev.heads[0].hw_detach_pending == true);
    assert((dev.dp_link_down_mask & DP) != 0U);
    assert(mock_dpcd_160_last == 0U && mock_fec_off_calls >= 1U);
    /* N1: Repeated DPMS ON before a modeset MUST still fail -EIO and NOT clear dp_link_down_mask! */
    assert(send_dpms(&mf, DP, 0) == -EIO);
    assert(mock_dpms_attr == 3);
    assert(dev.heads[0].hw_detach_pending == true);
    assert((dev.dp_link_down_mask & DP) != 0U);
    /* R4: Once a full modeset clears hw_detach_pending and commits the updated plan,
     *     DPMS ON succeeds again, retrains the link, and clears dp_link_down_mask: */
    dev.heads[0].hw_detach_pending = false;
    dev.heads[0].hw_dsc_plan.bpp_x16 = 144U;
    {
        u32 prev_ctrl = mock_dp_ctrl_calls;
        assert(send_dpms(&mf, DP, 0) == 0);
        assert(mock_dp_ctrl_calls == prev_ctrl + 1U);
    }
    assert(mock_dpms_attr == 0);
    assert((dev.dp_link_down_mask & DP) == 0U);
    assert_all_locks_released(&dev, &mf);

    /*    9b. Failed DSC training on wake tears down sink DSC, sets hw_detach_pending, AND
     *        repeated DPMS ON (even after link training would succeed) still returns -EIO! */
    reset_device(&dev, &mf, DP, DP2, EDP);
    reset_mock(&dev);
    seed_sink(&dev, DP);
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dpy_id = DP;
    dev.heads[0].hw_sor = 0U;
    dev.heads[0].hw_sor_proto = NVDISP_SOR_PROTO_DP_A;
    dev.heads[0].hw_dsc_enabled = true;
    dev.heads[0].hw_10bpc = false;
    dev.heads[0].hw_mode.hdisplay = 3840U;
    dev.heads[0].hw_mode.htotal = 4000U;
    dev.heads[0].hw_mode.vdisplay = 2160U;
    dev.heads[0].hw_mode.pixel_clock_khz = 1100000U;
    dev.heads[0].hw_dsc_plan.dsc_enabled = 1U;
    dev.heads[0].hw_dsc_plan.link_bw = 0x1eU;
    dev.heads[0].hw_dsc_plan.lane_count = 4U;
    dev.heads[0].hw_dsc_plan.bpp_x16 = 128U;
    dev.heads[0].hw_dsc_plan.slice_count = 4U;
    dev.heads[0].hw_dsc_plan.tu_size = 64U;
    dev.heads[0].hw_dsc_plan.watermark = 20U;
    dev.heads[0].hw_dsc_plan.hblank_sym = 32U;
    dev.heads[0].hw_dsc_plan.vblank_sym = 128U;
    assert(send_dpms(&mf, DP, 3) == 0);
    mock_dp_ctrl_rc = 0x1fU;
    assert(send_dpms(&mf, DP, 0) == -EIO);
    assert(mock_dpms_attr == 3 && dev.heads[0].hw_detach_pending == true);
    assert((dev.dp_link_down_mask & DP) != 0U);
    mock_dp_ctrl_rc = 0U;
    assert(send_dpms(&mf, DP, 0) == -EIO);
    assert(mock_dpms_attr == 3 && dev.heads[0].hw_detach_pending == true);
    assert((dev.dp_link_down_mask & DP) != 0U);
    assert_all_locks_released(&dev, &mf);

    /*    9c. Non-DSC head unexpectedly engaging DSC on wake tears down sink DSC, sets
     *        hw_detach_pending, returns -EIO, and repeated DPMS ON still returns -EIO! */
    reset_device(&dev, &mf, DP, DP2, EDP);
    reset_mock(&dev);
    seed_sink(&dev, DP);
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dpy_id = DP;
    dev.heads[0].hw_sor = 0U;
    dev.heads[0].hw_sor_proto = NVDISP_SOR_PROTO_DP_A;
    dev.heads[0].hw_dsc_enabled = false;
    dev.heads[0].hw_10bpc = false;
    dev.heads[0].hw_mode.hdisplay = 3840U;
    dev.heads[0].hw_mode.htotal = 4000U;
    dev.heads[0].hw_mode.vdisplay = 2160U;
    dev.heads[0].hw_mode.pixel_clock_khz = 1100000U; /* exceeds HBR3x4 -> wake engages DSC! */
    assert(send_dpms(&mf, DP, 3) == 0);
    assert(send_dpms(&mf, DP, 0) == -EIO);
    assert(mock_dpms_attr == 3 && dev.heads[0].hw_detach_pending == true);
    assert((dev.dp_link_down_mask & DP) != 0U);
    assert(mock_dpcd_160_last == 0U);
    assert(send_dpms(&mf, DP, 0) == -EIO);
    assert(mock_dpms_attr == 3 && (dev.dp_link_down_mask & DP) != 0U);
    assert_all_locks_released(&dev, &mf);

    /* 10. M4 / N9 / N6:
     *     10a. kms_dp_teardown_dsc_locked() wakes a D3 sink across AUX wake defers EVEN when
     *          dev.removing is true, then clears 0x00160, GPU FEC, and 0x00120. */
    reset_device(&dev, &mf, DP, DP2, EDP);
    reset_mock(&dev);
    mock_dpcd_2211 = 5U; /* 100 ms */
    seed_sink(&dev, DP);
    kms_dp_mark_dsc_cleanup(&dev, DP, DP, DP);
    assert(send_dpms(&mf, DP, 3) == 0);
    assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D3_PWRDWN);
    assert((dev.dp_link_down_mask & DP) != 0U);
    dev.removing = true;
    mock_dpcd_160_need_d0 = true; /* 0x00160 & 0x00120 fail if sink is still in D3! */
    mock_dpcd_600_wr_attempts = 0U;
    mock_dpcd_600_wr_fail_count = 8U; /* sink needs 8 wake defers before D0 ACK */
    mock_dpcd_600_wr_fail_st = NV_ERR_TIMEOUT;
    mock_dpcd_600_wr_fail_reply = 0x2U;
    mock_dpcd_600_wr_fail_retry_ms = 2U;
    mock_dpcd_160_writes = 0U;
    mock_dpcd_120_writes = 0U;
    mock_fec_off_calls = 0U;
    mutex_lock(kms_dp_aux_mutex(&dev, DP));
    assert(kms_dp_teardown_dsc_locked(&dev, DP) == true);
    mutex_unlock(kms_dp_aux_mutex(&dev, DP));
    dev.removing = false;
    assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D0_NORMAL);
    assert(mock_dpcd_600_wr_attempts == 9U);
    assert(mock_dpcd_160_writes == 1U && mock_dpcd_160_last == 0U);
    assert(mock_dpcd_120_writes == 1U && mock_dpcd_120_last == 0U);
    assert(mock_fec_off_calls == 1U);
    assert(dev.dsc_teardown_sink_mask == 0U && dev.dsc_teardown_fec_mask == 0U &&
           dev.dsc_teardown_fec_ready_mask == 0U);
    assert_all_locks_released(&dev, &mf);

    /*     10b. N6: eDP DPMS OFF followed directly by modeset training (kms_train_dp_link_gsp)
     *          powers up eDP main link AND wakes 0x00600 to D0 BEFORE DP_CTRL training! */
    reset_device(&dev, &mf, DP, DP2, EDP);
    reset_mock(&dev);
    seed_sink(&dev, EDP);
    assert(send_dpms(&mf, EDP, 3) == 0);
    assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D3_PWRDWN);
    assert((dev.dp_link_down_mask & EDP) != 0U);
    ev_n = 0U;
    {
        struct nv_rs_kms_mode_timings m = {
            .pixel_clock_khz = 148500U, .hdisplay = 1920U, .htotal = 2200U,
            .vdisplay = 1080U, .vtotal = 1125U,
        };
        struct nv_rs_dp_dsc_plan plan;
        memset(&plan, 0, sizeof(plan));
        mutex_lock(&dev.commit_lock);
        assert(kms_train_dp_link_gsp(&dev, EDP, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                     &m, 148500000ULL, false, false, &plan));
        mutex_unlock(&dev.commit_lock);
    }
    assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D0_NORMAL);
    assert((dev.dp_link_down_mask & EDP) == 0U);
    {
        int pu = find_ev(NV0073_CMD_DP_MAIN_LINK_CTRL, EDP, 0U, 0U, 1U);
        int d0 = -1, tr = -1;
        for (u32 i = 0U; i < ev_n; i++) {
            if (d0 < 0 &&
                evs[i].cmd == NV0073_CMD_DP_AUXCH_CTRL &&
                evs[i].dpy_id == EDP &&
                evs[i].aux_cmd == NV0073_DP_AUXCH_CMD_NATIVE_WRITE &&
                evs[i].aux_addr == NV_DPCD_SET_POWER &&
                evs[i].aux_val == NV_DPCD_SET_POWER_VAL_D0_NORMAL) {
                d0 = (int)i;
            }
            if (tr < 0 && evs[i].cmd == NV0073_CMD_DP_CTRL && evs[i].dpy_id == EDP)
                tr = (int)i;
        }
        assert(pu >= 0 && d0 > pu && tr > d0);
    }
    assert_all_locks_released(&dev, &mf);

    /*     10c. Post-detach / close cleanup via kms_dp_teardown_dsc_gsp() restores D3 (and
     *          eDP MAIN_LINK_CTRL POWERDOWN) after temporarily waking a DPMS-OFF sink, leaves
     *          an awake sink untouched, and still restores D3 when sink DSC clear fails. */
    reset_device(&dev, &mf, DP, DP2, EDP);
    reset_mock(&dev);
    mock_dpcd_2211 = 5U; /* 100 ms */
    seed_sink(&dev, DP);
    kms_dp_mark_dsc_cleanup(&dev, DP, DP, DP);
    assert(send_dpms(&mf, DP, 3) == 0);
    assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D3_PWRDWN);
    mock_dpcd_160_need_d0 = true;
    mock_dpcd_119_writes = 0U;
    mock_dpcd_160_writes = 0U;
    mock_dpcd_120_writes = 0U;
    mock_fec_off_calls = 0U;
    ev_n = 0U;
    assert(kms_dp_teardown_dsc_gsp(&dev, DP) == true);
    assert(mock_dpcd_160_writes == 1U && mock_dpcd_160_last == 0U);
    assert(mock_dpcd_120_writes == 1U && mock_dpcd_120_last == 0U);
    assert(mock_fec_off_calls == 1U);
    assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D3_PWRDWN);
    assert(mock_dpcd_119_writes == 1U);
    assert((dev.dp_link_down_mask & DP) != 0U);
    /* eDP post-detach cleanup after DPMS OFF balances POWERUP -> D0 -> clears -> D3 -> POWERDOWN: */
    seed_sink(&dev, EDP);
    kms_dp_mark_dsc_cleanup(&dev, EDP, EDP, EDP);
    assert(send_dpms(&mf, EDP, 3) == 0);
    assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D3_PWRDWN);
    ev_n = 0U;
    assert(kms_dp_teardown_dsc_gsp(&dev, EDP) == true);
    assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D3_PWRDWN);
    {
        int pu = find_ev(NV0073_CMD_DP_MAIN_LINK_CTRL, EDP, 0U, 0U, 1U);
        int pd = find_ev(NV0073_CMD_DP_MAIN_LINK_CTRL, EDP, 0U, 0U, 0U);
        assert(pu >= 0 && pd > pu);
    }
    /* Failed sink DSC clear (0x00160) on a sleeping sink STILL restores D3 before returning false: */
    kms_dp_mark_dsc_cleanup(&dev, DP, DP, DP);
    assert(send_dpms(&mf, DP, 3) == 0);
    assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D3_PWRDWN);
    mock_dpcd_160_fail = true;
    assert(kms_dp_teardown_dsc_gsp(&dev, DP) == false);
    mock_dpcd_160_fail = false;
    assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D3_PWRDWN);
    assert((dev.dsc_teardown_sink_mask & DP) != 0U);
    assert((dev.dp_link_down_mask & DP) != 0U);
    /*     10d. Failed D3 sleep restoration after successful DSC cleanup propagates false
     *          and retains dsc_teardown_sleep_mask so a subsequent kms_dp_teardown_dsc_gsp()
     *          retries D3 restoration without repeating 0x160/0x120; link-training teardown
     *          clears any pending sleep-restore obligation without writing D3. */
    kms_dp_mark_dsc_cleanup(&dev, DP, DP, DP);
    assert(send_dpms(&mf, DP, 3) == 0);
    assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D3_PWRDWN);
    mock_dpcd_160_writes = 0U;
    mock_dpcd_120_writes = 0U;
    mock_dpcd_600_wr_fail_d3 = true;
    assert(kms_dp_teardown_dsc_gsp(&dev, DP) == false);
    assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D0_NORMAL);
    assert(mock_dpcd_160_writes == 1U && mock_dpcd_120_writes == 1U);
    assert(dev.dsc_teardown_sink_mask == 0U && dev.dsc_teardown_fec_mask == 0U &&
           dev.dsc_teardown_fec_ready_mask == 0U);
    assert((dev.dsc_teardown_sleep_mask & DP) != 0U);
    assert((kms_dp_pending_dsc_mask(&dev) & DP) != 0U);
    /* Retry once D3 succeeds: restores D3 without re-issuing 0x160/0x120 and clears mask: */
    mock_dpcd_600_wr_fail_d3 = false;
    assert(kms_dp_teardown_dsc_gsp(&dev, DP) == true);
    assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D3_PWRDWN);
    assert(mock_dpcd_160_writes == 1U && mock_dpcd_120_writes == 1U);
    assert(dev.dsc_teardown_sleep_mask == 0U && kms_dp_pending_dsc_mask(&dev) == 0U);
    /* Link-training teardown (restore_sleep == false) retires pending sleep-restore mask: */
    kms_dp_mark_dsc_cleanup(&dev, DP, DP, DP);
    mock_dpcd_600_wr_fail_d3 = true;
    assert(kms_dp_teardown_dsc_gsp(&dev, DP) == false);
    mock_dpcd_600_wr_fail_d3 = false;
    assert((dev.dsc_teardown_sleep_mask & DP) != 0U);
    mock_dpcd_600_wr_attempts = 0U;
    mutex_lock(kms_dp_aux_mutex(&dev, DP));
    assert(kms_dp_teardown_dsc_locked(&dev, DP) == true);
    mutex_unlock(kms_dp_aux_mutex(&dev, DP));
    assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D0_NORMAL && mock_dpcd_600_wr_attempts == 0U);
    assert(dev.dsc_teardown_sleep_mask == 0U && kms_dp_pending_dsc_mask(&dev) == 0U);
    /* Failed eDP MAIN_LINK_CTRL(POWERDOWN) during sleep restoration also propagates false
     * and retries via dsc_teardown_sleep_mask without repeating 0x160/0x120: */
    seed_sink(&dev, EDP);
    kms_dp_mark_dsc_cleanup(&dev, EDP, EDP, EDP);
    assert(send_dpms(&mf, EDP, 3) == 0);
    assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D3_PWRDWN);
    mock_dpcd_160_writes = 0U;
    mock_dpcd_120_writes = 0U;
    mock_main_link_powerdown_rc = 0x1fU;
    assert(kms_dp_teardown_dsc_gsp(&dev, EDP) == false);
    assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D3_PWRDWN);
    assert(mock_dpcd_160_writes == 1U && mock_dpcd_120_writes == 1U);
    assert((dev.dsc_teardown_sleep_mask & EDP) != 0U);
    assert((kms_dp_pending_dsc_mask(&dev) & EDP) != 0U);
    mock_main_link_powerdown_rc = 0U;
    ev_n = 0U;
    assert(kms_dp_teardown_dsc_gsp(&dev, EDP) == true);
    assert(mock_dpcd_160_writes == 1U && mock_dpcd_120_writes == 1U);
    assert(find_ev(NV0073_CMD_DP_MAIN_LINK_CTRL, EDP, 0U, 0U, 0U) >= 0);
    assert(dev.dsc_teardown_sleep_mask == 0U && kms_dp_pending_dsc_mask(&dev) == 0U);
    /* Awake DP head teardown MUST NOT write 0x00600 or put the sink to sleep: */
    assert(send_dpms(&mf, DP, 0) == 0);
    assert((dev.dp_link_down_mask & DP) == 0U);
    kms_dp_mark_dsc_cleanup(&dev, DP, DP, DP);
    mock_dpcd_600_wr_attempts = 0U;
    assert(kms_dp_teardown_dsc_gsp(&dev, DP) == true);
    assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D0_NORMAL);
    assert(mock_dpcd_600_wr_attempts == 0U);
    assert_all_locks_released(&dev, &mf);

    /*     10e. Modeset abort after waking a DPMS-OFF sink restores D3/eDP sleep via
     *          dsc_teardown_sleep_mask + kms_dp_record_rollback_cleanup(), retains retry
     *          on D3 failure, skips sleep restore when another head owns the display, and
     *          handles post-training commit aborts by re-arming dp_link_down_mask unless
     *          disconnected. */
    {
        struct nv_rs_kms_mode_timings m = {
            .pixel_clock_khz = 148500U, .hdisplay = 1920U, .htotal = 2200U,
            .vdisplay = 1080U, .vtotal = 1125U,
        };
        struct nv_rs_dp_dsc_plan plan;

        /* 10e-1: Failed uncompressed SST modeset training on DPMS-OFF DP sink restores D3. */
        reset_device(&dev, &mf, DP, DP2, EDP);
        reset_mock(&dev);
        seed_sink(&dev, DP);
        assert(send_dpms(&mf, DP, 3) == 0);
        assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D3_PWRDWN);
        mock_dp_ctrl_rc = 0x1fU;
        memset(&plan, 0, sizeof(plan));
        mutex_lock(&dev.commit_lock);
        assert(!kms_train_dp_link_gsp(&dev, DP, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                      &m, 148500000ULL, false, false, &plan));
        assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D0_NORMAL);
        assert((dev.dsc_teardown_sleep_mask & DP) != 0U);
        assert((kms_dp_pending_dsc_mask(&dev) & DP) != 0U);
        kms_dp_record_rollback_cleanup(&dev, &dev.heads[0], DP);
        mutex_unlock(&dev.commit_lock);
        assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D3_PWRDWN);
        assert((dev.dp_link_down_mask & DP) != 0U);
        assert(dev.dsc_teardown_sleep_mask == 0U && dev.heads[0].hw_pending_cleanup_dpy_mask == 0U);

        /* 10e-2: Failed uncompressed SST modeset training on DPMS-OFF eDP restores D3 + POWERDOWN. */
        seed_sink(&dev, EDP);
        assert(send_dpms(&mf, EDP, 3) == 0);
        assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D3_PWRDWN);
        ev_n = 0U;
        mutex_lock(&dev.commit_lock);
        assert(!kms_train_dp_link_gsp(&dev, EDP, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                      &m, 148500000ULL, false, false, &plan));
        assert((dev.dsc_teardown_sleep_mask & EDP) != 0U);
        kms_dp_record_rollback_cleanup(&dev, &dev.heads[0], EDP);
        mutex_unlock(&dev.commit_lock);
        assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D3_PWRDWN);
        assert(find_ev(NV0073_CMD_DP_MAIN_LINK_CTRL, EDP, 0U, 0U, 0U) >= 0);
        assert(dev.dsc_teardown_sleep_mask == 0U && dev.heads[0].hw_pending_cleanup_dpy_mask == 0U);

        /* 10e-3: Failed D3 sleep restore during rollback retains retry obligation until retry succeeds. */
        mock_dpcd_600 = NV_DPCD_SET_POWER_VAL_D3_PWRDWN;
        mock_dpcd_600_wr_fail_d3 = true;
        mutex_lock(&dev.commit_lock);
        assert(!kms_train_dp_link_gsp(&dev, DP, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                      &m, 148500000ULL, false, false, &plan));
        kms_dp_record_rollback_cleanup(&dev, &dev.heads[0], DP);
        mutex_unlock(&dev.commit_lock);
        assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D0_NORMAL);
        assert((dev.dsc_teardown_sleep_mask & DP) != 0U);
        assert((dev.heads[0].hw_pending_cleanup_dpy_mask & DP) != 0U);
        mock_dpcd_600_wr_fail_d3 = false;
        assert(kms_dp_teardown_dsc_gsp(&dev, DP) == true);
        assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D3_PWRDWN);
        assert(dev.dsc_teardown_sleep_mask == 0U);

        /* 10e-4: Rollback skips sleep restore when another active head owns the display. */
        dev.heads[0].hw_pending_cleanup_dpy_mask = DP;
        dev.heads[1].hw_active = true;
        dev.heads[1].hw_dpy_id = DP;
        mock_dpcd_600 = NV_DPCD_SET_POWER_VAL_D0_NORMAL;
        kms_dp_mark_sleep_restore(&dev, DP, false);
        assert((dev.dsc_teardown_sleep_mask & DP) != 0U);
        kms_dp_record_rollback_cleanup(&dev, &dev.heads[0], DP);
        assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D0_NORMAL);
        assert((dev.heads[0].hw_pending_cleanup_dpy_mask & DP) == 0U);
        dev.heads[1].hw_active = false;
        dev.heads[1].hw_dpy_id = 0U;
        dev.dsc_teardown_sleep_mask = 0U;

        /* 10e-5: Post-training commit abort re-arms dp_link_down_mask and restores D3;
         *        disconnected sinks never get re-armed. */
        mock_dp_ctrl_rc = 0U;
        mock_dpcd_600 = NV_DPCD_SET_POWER_VAL_D3_PWRDWN;
        kms_dp_link_down_set(&dev, DP);
        mutex_lock(&dev.commit_lock);
        assert(kms_train_dp_link_gsp(&dev, DP, 0U, 0U, NVDISP_SOR_PROTO_DP_A,
                                     &m, 148500000ULL, false, false, &plan));
        assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D0_NORMAL);
        assert((dev.dp_link_down_mask & DP) == 0U);
        kms_dp_mark_sleep_restore(&dev, DP, true);
        assert((dev.dp_link_down_mask & DP) != 0U && (dev.dsc_teardown_sleep_mask & DP) != 0U);
        kms_dp_record_rollback_cleanup(&dev, &dev.heads[0], DP);
        mutex_unlock(&dev.commit_lock);
        assert(mock_dpcd_600 == NV_DPCD_SET_POWER_VAL_D3_PWRDWN);
        assert((dev.dp_link_down_mask & DP) != 0U && dev.dsc_teardown_sleep_mask == 0U);

        kms_dp_link_down_clear(&dev, DP);
        dev.dsc_disconnected_mask |= DP;
        kms_dp_mark_sleep_restore(&dev, DP, true);
        assert((dev.dp_link_down_mask & DP) == 0U && (dev.dsc_teardown_sleep_mask & DP) == 0U);
        dev.dsc_disconnected_mask &= ~DP;
        assert_all_locks_released(&dev, &mf);
    }

    /* 11. Non-DP (HDMI) routing, DP++ signal-protocol classification, removing device,
     *     and multi-bit displayId guards. */
    {
        struct nv_rs_kms_connector_info ci;

        memset(&ci, 0, sizeof(ci));
        ci.type = NV_RS_KMS_CONN_DP;
        ci.or_type = NV_RS_OR_TYPE_SOR;
        ci.or_protocol = NVDISP_SOR_PROTO_DP_A;
        assert(kms_connector_is_dp_signal(&ci));
        /* DP++ passive HDMI/DVI adapter: physical connector is DP, OR protocol is TMDS -> NOT DP! */
        ci.or_protocol = NVDISP_SOR_PROTO_SINGLE_TMDS_A;
        assert(!kms_connector_is_dp_signal(&ci));
        /* eDP on DP_B -> DP. */
        ci.type = NV_RS_KMS_CONN_EDP;
        ci.or_protocol = NVDISP_SOR_PROTO_DP_B;
        assert(kms_connector_is_dp_signal(&ci));
        /* Missing OR_GET_INFO (or_type == 0) falls back to connector type. */
        ci.or_type = 0U;
        ci.or_protocol = U32_MAX;
        assert(kms_connector_is_dp_signal(&ci));
        ci.type = NV_RS_KMS_CONN_HDMI;
        assert(!kms_connector_is_dp_signal(&ci));
    }
    reset_device(&dev, &mf, DP, DP2, EDP);
    reset_mock(&dev);
    assert(send_dpms(&mf, HDMI, 3) == 0);
    assert(mock_dpms_attr == 3);
    assert(ev_n == 1U && evs[0].cmd == NV0073_CMD_SPECIFIC_SET_MONITOR_POWER &&
           evs[0].dpy_id == HDMI && evs[0].arg == 0U);

    dev.removing = true;
    ev_n = 0U;
    assert(send_dpms(&mf, DP, 3) == -ENODEV);
    assert(ev_n == 0U);
    dev.removing = false;
    assert(send_dpms(&mf, DP | EDP, 3) == -EINVAL);
    assert(ev_n == 0U);
    assert_all_locks_released(&dev, &mf);

    /* 12. N1: kms_get_edid() routes HDMI EDID observation through kms_fetch_edid_rm_locked()
     *     on both success and -ENODATA, never bumps HDMI generation on -ENOMEM, and DP
     *     internal callers (note_hdmi == false) leave HDMI observation untouched. */
    {
        u8 edid_out[NV_RS_KMS_EDID_MAX_BYTES];
        u32 edid_len = 0U;

        reset_device(&dev, &mf, DP, DP2, EDP);
        reset_mock(&dev);
        mock_hdmi_obs_gen = 42U;
        mock_edid[8] = 0x5AU;

        /* 12a. Success: begin -> GET_EDID_V2 -> note(buf, 128, req, gen). */
        assert(kms_get_edid(&dev, HDMI, edid_out, sizeof(edid_out), &edid_len) == 0);
        assert(edid_len == 128U && edid_out[8] == 0x5AU);
        assert(mock_hdmi_begin_calls == 1U && mock_hdmi_note_calls == 1U);
        assert(mock_hdmi_note_last_dpy == HDMI && mock_hdmi_note_last_had_buf);
        assert(mock_hdmi_note_last_len == 128U && mock_hdmi_note_last_req == sizeof(edid_out));
        assert(mock_hdmi_note_last_gen == 42U && mock_hdmi_note_last_byte8 == 0x5AU);

        /* 12b. RM failure (-ENODATA): begin -> GET_EDID_V2 fail -> note(NULL, 0, req, gen). */
        mock_edid_ok = false;
        assert(kms_get_edid(&dev, HDMI, edid_out, sizeof(edid_out), &edid_len) == -ENODATA);
        assert(mock_hdmi_begin_calls == 2U && mock_hdmi_note_calls == 2U);
        assert(mock_hdmi_note_last_dpy == HDMI && !mock_hdmi_note_last_had_buf);
        assert(mock_hdmi_note_last_len == 0U && mock_hdmi_note_last_gen == 42U);

        /* 12c. OOM (-ENOMEM): returns BEFORE begin/note so HDMI generation never advances. */
        mock_edid_ok = true;
        mock_kzalloc_fail = true;
        assert(kms_get_edid(&dev, HDMI, edid_out, sizeof(edid_out), &edid_len) == -ENOMEM);
        assert(mock_hdmi_begin_calls == 2U && mock_hdmi_note_calls == 2U);
        mock_kzalloc_fail = false;

        /* 12d. DP WAR fetch passes note_hdmi=false: zero HDMI observation calls. */
        mutex_lock(kms_dp_aux_mutex(&dev, DP));
        (void)kms_dp_fetch_edid_war_locked(&dev, DP);
        mutex_unlock(kms_dp_aux_mutex(&dev, DP));
        assert(mock_hdmi_begin_calls == 2U && mock_hdmi_note_calls == 2U);
        assert_all_locks_released(&dev, &mf);
    }

    return 0;
}
"""


class ModesetDpDpmsTests(unittest.TestCase):
    def test_dp_and_edp_dpms_with_real_training_and_teardown(self):
        source = MODESET_SOURCE.read_text()
        defines = extract_defines(
            source,
            (
                "#define NV0073_DP_CMD_",
                "#define NV0073_DP2X_CMD_",
                "#define NV0073_DP_ERR_",
                "#define NV0073_DP_GET_CAPS_SIZE_",
                "#define NV0073_DP_AUXCH_CMD_",
                "#define NV_DPCD_",
                "#define NV_DPCD14_",
                "#define NV_DPCD20_",
                "#define KMS_DP_RX_CAPS_",
            ),
        )
        structs = extract_block(
            source,
            "struct nv_rs_dp_dsc_mode {",
            "\tu32 pps[32];\n};",
        )
        funcs = [
            kms_fail_macro(source),
            extract_function(source, "static bool kms_connector_is_dp_signal("),
            extract_function(source, "static void kms_hotplug_irq_trampoline("),
            extract_function(source, "static struct mutex *kms_dp_aux_mutex("),
            "static void kms_dp_sink_record_edid_war(struct nv_rs_kms_device *dev, u32 dpy_id, const u8 *edid, u32 len);",
            extract_function(source, "static int kms_fetch_edid_rm_locked("),
            extract_function(source, "static int kms_get_edid("),
            extract_function(source, "static bool kms_wait_core_idle_gsp("),
            extract_function(source, "static bool kms_set_sor_flush_mode_gsp("),
            extract_function(source, "static inline bool kms_dp_head_is_live("),
            extract_function(source, "static bool kms_dp2x_run_stages_gsp("),
            extract_function(source, "static bool kms_train_dp2x_uhbr_gsp("),
            extract_function(source, "static bool kms_query_dp_caps_gsp("),
            extract_function(source, "static int kms_dp_sink_index("),
            extract_function(source, "static void kms_dp_sink_make_fake("),
            extract_function(source, "static u32 kms_dp_sink_bump_obs_locked("),
            extract_function(source, "static u32 kms_dp_sink_begin_obs("),
            extract_function(source, "static inline bool kms_dp_link_down_test("),
            extract_function(source, "static inline void kms_dp_link_down_set("),
            extract_function(source, "static inline void kms_dp_link_down_clear("),
            extract_function(source, "static bool kms_dp_sink_store_checked("),
            extract_function(source, "static void kms_dp_sink_store("),
            extract_function(source, "static void kms_dp_sink_load("),
            extract_function(source, "static void kms_dp_sink_record_edid_war("),
            extract_function(source, "static inline bool kms_dp_aux_is_ack("),
            extract_function(source, "static inline bool kms_dp_aux_status_retryable("),
            extract_function(source, "static u32 kms_dp_aux_xfer_once_gsp("),
            extract_function(source, "static bool kms_dp_aux_transfer_gsp("),
            extract_function(source, "static u32 kms_dp_main_link_ctrl_gsp("),
            extract_function(source, "static bool kms_dp_get_edp_data_gsp("),
            extract_function(source, "static bool kms_dp_read_power_state_d0_locked("),
            extract_function(source, "static bool kms_dp_write_power_state_locked("),
            extract_function(source, "static bool kms_dp_link_is_lost_locked("),
            extract_function(source, "static bool kms_dp_fetch_edid_war_locked("),
            extract_function(source, "static bool kms_dp_configure_fec_gsp("),
            extract_function(source, "static bool kms_dp_set_sink_dsc_enable_gsp("),
            extract_function(source, "static bool kms_dp_clear_sink_fec_ready_gsp("),
            extract_function(source, "static bool kms_enable_dp_manual_mode_gsp("),
            extract_function(source, "static bool kms_dp_config_stream_sst_gsp("),
            extract_function(source, "static u32 kms_dp14_norm_link_bw("),
            extract_function(source, "static u64 kms_dp14_uncomp_cap_mbps("),
            extract_function(source, "static u64 kms_dp14_uncomp_cap_bps_margin("),
            extract_function(
                source,
                "static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *dev, u32 sink_bits,\n\t\t\t\t    u32 fec_bits, u32 fec_ready_bits)\n{",
            ),
            extract_function(source, "static u32 kms_dp_pending_dsc_mask_locked("),
            extract_function(source, "static void kms_dp_update_head_cleanup("),
            extract_function(
                source,
                "static u32 kms_dp_pending_dsc_mask(const struct nv_rs_kms_device *dev)\n{",
            ),
            extract_function(source, "static bool kms_dp_is_disconnected("),
            extract_function(source, "static void kms_dp_clear_disconnected("),
            extract_function(source, "static void kms_dp_mark_sleep_restore("),
            extract_function(source, "static bool kms_dp_wake_if_down_locked("),
            extract_function(source, "static bool kms_dp_restore_sleep_locked("),
            extract_function(source, "static bool kms_dp_teardown_dsc_locked_ex("),
            extract_function(source, "static bool kms_dp_teardown_dsc_locked("),
            extract_function(source, "static bool kms_dp_teardown_dsc_gsp("),
            extract_function(source, "static bool kms_dp_dpy_owned_by_other_head("),
            extract_function(source, "static void kms_dp_record_rollback_cleanup("),
            extract_function(source, "static bool kms_dp_select_sst_rate("),
            extract_function(source, "static u32 kms_dp_ctrl_gsp("),
            extract_function(source, "static bool kms_dp_notify_lt_send("),
            extract_function(source, "static u32 kms_dp_ornament_cmd("),
            extract_function(source, "static u32 kms_dp_ctrl_train("),
            extract_function(source, "static void kms_dp_fake_train_locked("),
            extract_function(source, "static bool kms_train_dp_link_locked("),
            extract_function(source, "static bool kms_dp_prepare_modeset_power_locked("),
            extract_function(source, "static bool kms_train_dp_link_gsp("),
            "static void kms_dp_refresh_sink_caps_locked(struct nv_rs_kms_device *dev, u32 dpy_id, bool connected, u32 gen);",
            extract_function(source, "static bool kms_dp_sor_shared_with_other_dpy_locked("),
            extract_function(source, "static bool kms_dp_head_active_on_dpy("),
            extract_function(source, "static int kms_dp_set_power_state_gsp("),
            extract_function(source, "static int kms_set_monitor_power_gsp("),
            extract_function(source, "static bool kms_dp_load_asleep_live_sink("),
            extract_function(source, "static bool kms_dp_keep_live_caps_while_asleep("),
            extract_function(source, "static bool kms_dp_edid_identity_matches_locked("),
            extract_function(source, "static void kms_dp_refresh_sink_caps_locked("),
            extract_function(source, "static long nv_rs_modeset_set_dpy_attribute("),
        ]
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "dp_dpms.c"
            exe = Path(tmp) / "dp_dpms"
            src.write_text(
                "\n\n".join(
                    [
                        HARNESS_PREAMBLE,
                        defines,
                        structs,
                        HARNESS_HEADER,
                        *funcs,
                        HARNESS_MAIN,
                    ]
                )
            )
            subprocess.run(
                [
                    *cc_cmd(),
                    "-std=gnu11",
                    "-Wall",
                    "-Werror",
                    f"-I{MODESET_DIR}",
                    "-o",
                    str(exe),
                    str(src),
                ],
                check=True,
                timeout=60,
            )
            run_probe(exe, "modeset_dp_dpms", cwd=tmp)

    def test_modeset_stores_programmed_output_bpc(self):
        commit_fn = extract_function(
            MODESET_SOURCE.read_text(), "static int kms_hw_commit_head("
        )
        self.assertEqual(commit_fn.count("hs->hw_10bpc = is_10bpc;"), 1)
        # Disable path + both rollback paths (stale DSC teardown, unified link/pushbuf failure) must clear hs->hw_10bpc.
        self.assertEqual(commit_fn.count("hs->hw_10bpc = false;"), 3)


if __name__ == "__main__":
    unittest.main()
