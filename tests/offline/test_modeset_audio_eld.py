"""Offline host-compiled tests for HDMI/DP audio ELD parsing and RM control payloads."""

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

if str(Path(__file__).resolve().parent) not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
from _modeset_source import extract_function  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
if str(ROOT / "tests/vm") not in sys.path:
    sys.path.insert(0, str(ROOT / "tests/vm"))
from cc_helper import cc_cmd, run_probe  # noqa: E402

DRM_C = ROOT / "kernel-open/nvidia-drm/nvidia_rs_drm.c"
MODESET_C = ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"
MODESET_IFACE_C = ROOT / "kernel-open/nvidia/modeset_iface_exports.c"


class ModesetAudioEldTests(unittest.TestCase):
    def test_eld_max_freq_and_modeset_rm_sequence(self) -> None:
        drm_src = DRM_C.read_text(encoding="utf-8")
        modeset_src = MODESET_C.read_text(encoding="utf-8")

        drm_fns = "\n\n".join(
            extract_function(drm_src, sig)
            for sig in (
                "static u8 nv_rs_eld_max_freq_code(",
                "static void nv_rs_fill_commit_audio_eld_from_raw(",
            )
        )
        modeset_fns = "\n\n".join(
            extract_function(modeset_src, sig)
            for sig in (
                "static u32 kms_set_hdmi_audio_mute_gsp(",
                "static u32 kms_set_dp_audio_mute_gsp(",
                "static u32 kms_set_dfp_audio_enable_gsp(",
                "static u32 kms_set_eld_audio_caps_gsp(",
                "static void kms_audio_disable_head(",
                "static void kms_audio_enable_head(",
            )
        )

        harness = (
            r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;

#define NV_RS_KMS_ELD_MAX_BYTES 96U
#define NV_KMS_H_DISP_COMMON 0x00080003U
#define NV0073_CMD_SPECIFIC_SET_HDMI_AUDIO_MUTESTREAM 0x00730275U
#define NV0073_CMD_DFP_SET_ELD_AUDIO_CAPS             0x00731144U
#define NV0073_CMD_DFP_SET_AUDIO_ENABLE               0x00731150U
#define NV0073_CMD_DP_SET_AUDIO_MUTESTREAM            0x00731359U
#define min_t(type, a, b) ((type)(a) < (type)(b) ? (type)(a) : (type)(b))
#define pr_info(...) do {} while (0)
#define pr_warn_ratelimited(...) do {} while (0)

enum nv_rs_kms_connector_type {
    NV_RS_KMS_CONN_UNKNOWN = 0,
    NV_RS_KMS_CONN_DP      = 1,
    NV_RS_KMS_CONN_HDMI    = 2,
    NV_RS_KMS_CONN_EDP     = 3,
    NV_RS_KMS_CONN_DVI     = 4,
};

struct device { int dummy; };
struct pci_dev { struct device dev; };

#define NV_RS_KMS_MAX_HEADS             4U
#define NV_KMS_AUDIO_CLEANUP_ELD        (1U << 0)
#define NV_KMS_AUDIO_CLEANUP_MUTE       (1U << 1)
#define NV_KMS_AUDIO_CLEANUP_DP_DISABLE (1U << 2)

struct nv_rs_kms_head_state {
    bool hw_audio_active;
    u32  hw_audio_dpy_id;
    u32  hw_audio_conn_type;
    u8   hw_audio_eld[NV_RS_KMS_ELD_MAX_BYTES];
    u8   hw_audio_eld_len;
    u8   hw_audio_max_freq;
    u32  hw_audio_cleanup_mask;
    u32  hw_audio_cleanup_dpy_id;
    u32  hw_audio_cleanup_conn_type;
};
struct nv_rs_kms_device {
    u32 h_client;
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
};
struct nv_rs_kms_head_commit {
    u32 dpy_id;
    u32 connector_type;
    u8  audio_eld[NV_RS_KMS_ELD_MAX_BYTES];
    u8  audio_eld_len;
    u8  audio_max_freq;
};
struct drm_connector { u8 eld[NV_RS_KMS_ELD_MAX_BYTES]; };
struct nv_rs_kms_connector_info {
    u32 type;
    bool internal;
};
struct nv_rs_drm_connector {
    struct drm_connector base;
    struct nv_rs_kms_connector_info info;
    bool edid_has_audio;
};

struct rm_call {
    u32 cmd;
    u32 size;
    u8  payload[128];
    int pm_active_at_call;
};

static struct rm_call calls[32];
static int call_count;
static u32 fail_cmd;
static struct pci_dev fake_hda;
static int pm_refcount;
static int pm_get_rc;
static int hda_puts;

static struct pci_dev *kms_hda_sibling_get(struct nv_rs_kms_device *dev)
{
    (void)dev;
    return &fake_hda;
}

static int pm_runtime_resume_and_get(struct device *dev)
{
    assert(dev == &fake_hda.dev);
    if (pm_get_rc < 0)
        return pm_get_rc;
    pm_refcount++;
    return pm_get_rc;
}

static void pm_runtime_put_autosuspend(struct device *dev)
{
    assert(dev == &fake_hda.dev);
    assert(pm_refcount > 0);
    pm_refcount--;
}

static void pci_dev_put(struct pci_dev *pdev)
{
    assert(pdev == &fake_hda);
    hda_puts++;
}

static u32 kms_rm_control(u32 h_client, u32 h_object, u32 cmd, void *params, u32 size)
{
    assert(h_client == 0xc1d00001U);
    assert(h_object == NV_KMS_H_DISP_COMMON);
    assert(call_count < 32);
    assert(size <= sizeof(calls[0].payload));
    calls[call_count].cmd = cmd;
    calls[call_count].size = size;
    memcpy(calls[call_count].payload, params, size);
    calls[call_count].pm_active_at_call = pm_refcount;
    call_count++;
    if (fail_cmd != 0U && cmd == fail_cmd)
        return 0x0000001fU;
    return 0U;
}

"""
            + drm_fns
            + "\n\n"
            + modeset_fns
            + r"""

static u32 rd32(const u8 *p)
{
    u32 v;
    memcpy(&v, p, sizeof(v));
    return v;
}

static struct nv_rs_kms_head_commit audio_commit(u32 type, u32 dpy_id, const u8 *eld)
{
    struct nv_rs_drm_connector conn = { .info.type = type, .edid_has_audio = true };
    struct nv_rs_kms_head_commit commit = { .dpy_id = dpy_id, .connector_type = type };

    memcpy(conn.base.eld, eld, sizeof(conn.base.eld));
    nv_rs_fill_commit_audio_eld_from_raw(conn.base.eld, conn.edid_has_audio,
                                         &conn.info, &commit);
    return commit;
}

int main(void)
{
    /* 1. Test nv_rs_eld_max_freq_code across CEA-861 ELD vectors. */
    u8 eld[96];
    memset(eld, 0, sizeof(eld));
    assert(nv_rs_eld_max_freq_code(eld, 0) == 3U);
    assert(nv_rs_eld_max_freq_code(eld, 20) == 3U); /* invalid ver 0 -> basic 48kHz */

    eld[0] = (2U << 3); /* ELD_Ver = 2 */
    eld[2] = 7U;        /* Baseline len = 28 bytes (total 32) */
    eld[4] = (3U << 5) | 4U; /* CEA v3, MNL = 4 ("TEST") */
    eld[5] = (2U << 4); /* 2 SADs, HDMI */
    memcpy(eld + 20, "TEST", 4);
    /* SAD 0 at offset 24: LPCM 2ch, 32/44.1/48 kHz (bits 0..2 = 0x07) */
    eld[24] = 0x09; eld[25] = 0x07; eld[26] = 0x07;
    /* SAD 1 at offset 27: LPCM 2ch, up to 96 kHz (bit 4 = 0x10) */
    eld[27] = 0x09; eld[28] = 0x17; eld[29] = 0x07;
    assert(nv_rs_eld_max_freq_code(eld, 32) == 5U);

    /* Upgrade SAD 1 to 192 kHz (bit 6 = 0x40). */
    eld[28] = 0x7f;
    assert(nv_rs_eld_max_freq_code(eld, 32) == 7U);

    /* Basic audio (0 SADs) -> 48 kHz (code 3). */
    eld[5] = 0U;
    assert(nv_rs_eld_max_freq_code(eld, 32) == 3U);

    /* 2. Test HDMI enable + disable sequence & exact byte layout. */
    struct nv_rs_kms_device dev = { .h_client = 0xc1d00001U };
    struct nv_rs_kms_head_state hs;
    eld[5] = 0x24U; /* Two SADs at up to 192 kHz, with a stale DP connection type. */
    const struct nv_rs_kms_head_commit hdmi = audio_commit(NV_RS_KMS_CONN_HDMI, 0x100U, eld);
    struct nv_rs_kms_head_commit commit = hdmi;
    eld[5] = 0x20U; /* Two SADs, HDMI */
    eld[9] = 0x01U; /* Port ID 0x100, little endian */
    memset(&hs, 0, sizeof(hs));

    call_count = 0; pm_refcount = 0; hda_puts = 0;
    kms_audio_enable_head(&dev, 0, &hs, &commit);
    assert(hs.hw_audio_active);
    assert(call_count == 2);
    assert(pm_refcount == 0 && hda_puts == 1);
    /* Call 0: HDMI unmute (0x00730275, 12B, dpy=+4, mute=+8=0). */
    assert(calls[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_AUDIO_MUTESTREAM);
    assert(calls[0].size == 12U);
    assert(rd32(calls[0].payload + 4) == 0x00000100U);
    assert(calls[0].payload[8] == 0U);
    /* Call 1: SET_ELD_AUDIO_CAPS (0x00731144, 120B) while HDA PM active. */
    assert(calls[1].cmd == NV0073_CMD_DFP_SET_ELD_AUDIO_CAPS);
    assert(calls[1].size == 120U);
    assert(calls[1].pm_active_at_call == 1);
    assert(rd32(calls[1].payload + 0x00) == 0U);
    assert(rd32(calls[1].payload + 0x04) == 0x00000100U);
    assert(rd32(calls[1].payload + 0x08) == 96U);
    assert(memcmp(calls[1].payload + 0x0c, eld, 96U) == 0);
    assert(rd32(calls[1].payload + 0x6c) == 7U && hs.hw_audio_max_freq == 7U);
    assert(rd32(calls[1].payload + 0x70) == 3U); /* PD=1 | ELDV=1 */
    assert(rd32(calls[1].payload + 0x74) == 0U); /* deviceEntry=0 */

    /* HDMI power-off disable: SET_ELD_AUDIO_CAPS(ctrl=0,len=0) -> HDMI mute=1. */
    call_count = 0;
    kms_audio_disable_head(&dev, &hs, false);
    assert(!hs.hw_audio_active);
    assert(call_count == 2);
    assert(calls[0].cmd == NV0073_CMD_DFP_SET_ELD_AUDIO_CAPS);
    assert(rd32(calls[0].payload + 0x08) == 0U);
    assert(rd32(calls[0].payload + 0x70) == 0U); /* PD=0, ELDV=0 */
    assert(calls[1].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_AUDIO_MUTESTREAM);
    assert(calls[1].payload[8] == 1U);

    /* 3. Test DP enable + pre-modeset disable sequence. */
    eld[28] = 0x17U; /* 96 kHz */
    const struct nv_rs_kms_head_commit dp = audio_commit(NV_RS_KMS_CONN_DP, 0x200U, eld);
    commit = dp;
    eld[5] = 0x24U; /* Two SADs, DisplayPort */
    eld[9] = 0x02U; /* Port ID 0x200, little endian */
    call_count = 0;
    kms_audio_enable_head(&dev, 1, &hs, &commit);
    assert(hs.hw_audio_active);
    assert(call_count == 3);
    assert(calls[0].cmd == NV0073_CMD_DFP_SET_AUDIO_ENABLE && calls[0].size == 12U && calls[0].payload[8] == 1U);
    assert(calls[1].cmd == NV0073_CMD_DP_SET_AUDIO_MUTESTREAM && calls[1].size == 12U && rd32(calls[1].payload + 8) == 0U);
    assert(calls[2].cmd == NV0073_CMD_DFP_SET_ELD_AUDIO_CAPS && rd32(calls[2].payload + 0x70) == 3U);
    assert(calls[2].size == 120U && rd32(calls[2].payload + 0x04) == 0x00000200U);
    assert(rd32(calls[2].payload + 0x08) == sizeof(eld));
    assert(memcmp(calls[2].payload + 0x0c, eld, sizeof(eld)) == 0);
    assert(rd32(calls[2].payload + 0x6c) == 5U && hs.hw_audio_max_freq == 5U);

    call_count = 0;
    kms_audio_disable_head(&dev, &hs, true);
    assert(!hs.hw_audio_active);
    assert(call_count == 3);
    assert(calls[0].cmd == NV0073_CMD_DFP_SET_ELD_AUDIO_CAPS && rd32(calls[0].payload + 0x70) == 1U); /* PD=1, ELDV=0 */
    assert(calls[1].cmd == NV0073_CMD_DP_SET_AUDIO_MUTESTREAM && rd32(calls[1].payload + 8) == 1U);
    assert(calls[2].cmd == NV0073_CMD_DFP_SET_AUDIO_ENABLE && calls[2].payload[8] == 0U);
    /* Pre-modeset kept PD=1, so the final PD=0 obligation remains pending until
     * replacement succeeds or a final disable sends ctrl=0. */
    assert(hs.hw_audio_cleanup_mask == NV_KMS_AUDIO_CLEANUP_ELD);
    assert(hs.hw_audio_cleanup_dpy_id == 0x00000200U);

    /* If replacement fails before kms_audio_enable_head, later final disable sends PD=0. */
    call_count = 0;
    kms_audio_disable_head(&dev, &hs, false);
    assert(call_count == 1);
    assert(calls[0].cmd == NV0073_CMD_DFP_SET_ELD_AUDIO_CAPS && rd32(calls[0].payload + 0x70) == 0U); /* PD=0, ELDV=0 */
    assert(hs.hw_audio_cleanup_mask == 0U && hs.hw_audio_cleanup_dpy_id == 0U);

    /* 4. eDP and DVI must never enable audio. */
    call_count = 0;
    commit.connector_type = NV_RS_KMS_CONN_EDP;
    kms_audio_enable_head(&dev, 0, &hs, &commit);
    commit.connector_type = NV_RS_KMS_CONN_DVI;
    kms_audio_enable_head(&dev, 0, &hs, &commit);
    assert(!hs.hw_audio_active && call_count == 0);

    /* 5. Partial enable failure must NOT mark active and must retain cleanup for progressed controls. */
    memset(&hs, 0, sizeof(hs));
    commit = dp;
    call_count = 0;
    fail_cmd = NV0073_CMD_DP_SET_AUDIO_MUTESTREAM;
    kms_audio_enable_head(&dev, 1, &hs, &commit);
    assert(!hs.hw_audio_active);
    assert(call_count == 2); /* DP enable succeeded, DP unmute failed -> ELD skipped */
    assert(hs.hw_audio_cleanup_mask == NV_KMS_AUDIO_CLEANUP_DP_DISABLE);
    assert(hs.hw_audio_cleanup_dpy_id == 0x00000200U);

    /* Retrying disable clears the partial DP enable once RM succeeds. */
    fail_cmd = 0U;
    call_count = 0;
    kms_audio_disable_head(&dev, &hs, false);
    assert(call_count == 1 && calls[0].cmd == NV0073_CMD_DFP_SET_AUDIO_ENABLE && calls[0].payload[8] == 0U);
    assert(hs.hw_audio_cleanup_mask == 0U && hs.hw_audio_cleanup_dpy_id == 0U);

    /* 6. Failed disable control retains pending cleanup bit until retried. */
    commit = hdmi;
    call_count = 0;
    kms_audio_enable_head(&dev, 0, &hs, &commit);
    assert(hs.hw_audio_active);

    call_count = 0;
    fail_cmd = NV0073_CMD_SPECIFIC_SET_HDMI_AUDIO_MUTESTREAM;
    kms_audio_disable_head(&dev, &hs, false);
    assert(!hs.hw_audio_active);
    assert(hs.hw_audio_cleanup_mask == NV_KMS_AUDIO_CLEANUP_MUTE);
    assert(hs.hw_audio_cleanup_dpy_id == 0x00000100U);

    fail_cmd = 0U;
    call_count = 0;
    kms_audio_disable_head(&dev, &hs, false);
    assert(call_count == 1 && calls[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_AUDIO_MUTESTREAM && calls[0].payload[8] == 1U);
    assert(hs.hw_audio_cleanup_mask == 0U && hs.hw_audio_cleanup_dpy_id == 0U);

    /* 7. Live ELD refresh failure on active HDMI preserves ELD + mute cleanup bits. */
    call_count = 0;
    kms_audio_enable_head(&dev, 0, &hs, &commit);
    assert(hs.hw_audio_active);
    fail_cmd = NV0073_CMD_DFP_SET_ELD_AUDIO_CAPS;
    call_count = 0;
    kms_audio_enable_head(&dev, 0, &hs, &commit);
    assert(!hs.hw_audio_active);
    assert(hs.hw_audio_cleanup_mask == (NV_KMS_AUDIO_CLEANUP_ELD | NV_KMS_AUDIO_CLEANUP_MUTE));
    assert(hs.hw_audio_cleanup_dpy_id == 0x00000100U);

    /* Switching to another display while prior cleanup still fails keeps old display ID intact. */
    commit = dp;
    kms_audio_enable_head(&dev, 0, &hs, &commit);
    assert(!hs.hw_audio_active);
    assert(hs.hw_audio_cleanup_dpy_id == 0x00000100U);
    assert(hs.hw_audio_cleanup_mask == NV_KMS_AUDIO_CLEANUP_ELD);

    /* Cross-head handoff transfers pending cleanup to successor if successor fails first control. */
    dev.heads[0] = hs;
    memset(&dev.heads[1], 0, sizeof(dev.heads[1]));
    commit = hdmi;
    fail_cmd = NV0073_CMD_SPECIFIC_SET_HDMI_AUDIO_MUTESTREAM;
    kms_audio_enable_head(&dev, 1, &dev.heads[1], &commit);
    assert(!dev.heads[1].hw_audio_active);
    assert(dev.heads[0].hw_audio_cleanup_mask == 0U && dev.heads[0].hw_audio_cleanup_dpy_id == 0U);
    assert(dev.heads[1].hw_audio_cleanup_mask == NV_KMS_AUDIO_CLEANUP_ELD);
    assert(dev.heads[1].hw_audio_cleanup_dpy_id == 0x00000100U);

    /* Retrying on successor clears transferred cleanup once RM succeeds. */
    fail_cmd = 0U;
    kms_audio_enable_head(&dev, 1, &dev.heads[1], &commit);
    assert(dev.heads[1].hw_audio_active);
    assert(dev.heads[1].hw_audio_cleanup_mask == 0U && dev.heads[1].hw_audio_cleanup_dpy_id == 0U);

    /* 8. Failed pm_runtime_get_sync skips SET_ELD_AUDIO_CAPS, balances PM refcount,
     *    releases HDA PCI ref, and preserves pending cleanup for retry. */
    pm_get_rc = -19; /* -ENODEV */
    call_count = 0;
    pm_refcount = 0;
    hda_puts = 0;
    kms_audio_disable_head(&dev, &dev.heads[1], false);
    assert(!dev.heads[1].hw_audio_active);
    assert(pm_refcount == 0 && hda_puts == 1);
    /* ELD skipped due to failed HDA resume -> ELD cleanup bit retained; HDMI mute still ran. */
    assert(call_count == 1 && calls[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_AUDIO_MUTESTREAM);
    assert(dev.heads[1].hw_audio_cleanup_mask == NV_KMS_AUDIO_CLEANUP_ELD);
    assert(dev.heads[1].hw_audio_cleanup_dpy_id == 0x00000100U);

    /* 9. Video handoff to another head WITHOUT eligible ELD still drains or adopts
     *    leftover display-scoped audio cleanup from the old head. */
    memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
    commit = hdmi;
    commit.audio_eld_len = 0U;
    /* While HDA resume still fails, adoption moves the pending obligation onto head 0. */
    kms_audio_enable_head(&dev, 0, &dev.heads[0], &commit);
    assert(dev.heads[1].hw_audio_cleanup_mask == 0U && dev.heads[1].hw_audio_cleanup_dpy_id == 0U);
    assert(dev.heads[0].hw_audio_cleanup_mask == NV_KMS_AUDIO_CLEANUP_ELD);
    assert(dev.heads[0].hw_audio_cleanup_dpy_id == 0x00000100U);
    /* Once HDA resume succeeds, disabling head 0 sends final PD=0 and clears the mask. */
    pm_get_rc = 0;
    call_count = 0;
    kms_audio_disable_head(&dev, &dev.heads[0], false);
    assert(call_count == 1 && calls[0].cmd == NV0073_CMD_DFP_SET_ELD_AUDIO_CAPS &&
           rd32(calls[0].payload + 0x70) == 0U);
    assert(dev.heads[0].hw_audio_cleanup_mask == 0U && dev.heads[0].hw_audio_cleanup_dpy_id == 0U);

    return 0;
}
"""
        )

        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "test_audio_eld"
            subprocess.run(
                [*cc_cmd(), "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input=harness,
                text=True,
                check=True,
            )
            run_probe(exe, "modeset_audio_eld", cwd=tmp)

    def test_eld_kernel_audio_dynamic_power_ordering(self) -> None:
        modeset_src = MODESET_C.read_text(encoding="utf-8")
        eld_fn = extract_function(modeset_src, "static u32 kms_set_eld_audio_caps_gsp(")

        harness = (
            r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;

#define NV_RS_KMS_ELD_MAX_BYTES 96U
#define NV_KMS_H_DISP_COMMON 0x00080003U
#define NV0073_CMD_DFP_SET_ELD_AUDIO_CAPS 0x00731144U
#define min_t(type, a, b) ((type)(a) < (type)(b) ? (type)(a) : (type)(b))

struct device { int dummy; };
struct pci_dev { struct device dev; };
struct nv_rs_kms_device {
    u32 h_client;
    u32 gpu_id;
};

static struct pci_dev fake_hda;
static struct pci_dev *ret_hda_pdev;
static struct device fake_codecs[2];
static int pm_refcount;
static int pm_get_rc;
static int hda_puts;
static int seq_no;
static int pm_get_seq;
static int pm_put_seq;
static int hda_put_seq;
static int dyn_get_calls;
static unsigned int dyn_get_ret;
static struct pci_dev *dyn_get_pdev;
static struct device **dyn_get_devs;
static unsigned int dyn_get_max_devs;
static int dyn_get_pm_ref_at_call;
static int dyn_get_seq;
static int dyn_put_calls;
static struct device **dyn_put_devs;
static unsigned int dyn_put_count;
static int dyn_put_pm_ref_at_call;
static int dyn_put_seq;
static int rm_calls;
static int rm_seq;

static struct pci_dev *kms_hda_sibling_get(struct nv_rs_kms_device *dev)
{
    (void)dev;
    return ret_hda_pdev;
}

static int pm_runtime_resume_and_get(struct device *dev)
{
    assert(dev == &fake_hda.dev);
    if (pm_get_rc < 0)
        return pm_get_rc;
    pm_refcount++;
    pm_get_seq = ++seq_no;
    return pm_get_rc;
}

static void pm_runtime_put_autosuspend(struct device *dev)
{
    assert(dev == &fake_hda.dev);
    assert(pm_refcount > 0);
    pm_refcount--;
    pm_put_seq = ++seq_no;
}

static void pci_dev_put(struct pci_dev *pdev)
{
    assert(pdev == &fake_hda);
    hda_puts++;
    hda_put_seq = ++seq_no;
}

unsigned int nv_rs_modeset_audio_dynamic_power_get(struct pci_dev *hda_pdev,
                                                   struct device **devs,
                                                   unsigned int max_devs)
{
    unsigned int i;

    dyn_get_calls++;
    dyn_get_pdev = hda_pdev;
    dyn_get_devs = devs;
    dyn_get_max_devs = max_devs;
    dyn_get_pm_ref_at_call = pm_refcount;
    dyn_get_seq = ++seq_no;
    for (i = 0U; i < dyn_get_ret && i < max_devs && i < 2U; i++)
        devs[i] = &fake_codecs[i];
    return dyn_get_ret;
}

void nv_rs_modeset_audio_dynamic_power_put(struct device **devs,
                                           unsigned int count)
{
    dyn_put_calls++;
    dyn_put_devs = devs;
    dyn_put_count = count;
    dyn_put_pm_ref_at_call = pm_refcount;
    dyn_put_seq = ++seq_no;
}

static u32 kms_rm_control(u32 h_client, u32 h_object, u32 cmd, void *params, u32 size)
{
    (void)params;
    assert(h_client == 0xc1d00001U);
    assert(h_object == NV_KMS_H_DISP_COMMON);
    assert(cmd == NV0073_CMD_DFP_SET_ELD_AUDIO_CAPS);
    assert(size == 120U);
    rm_calls++;
    rm_seq = ++seq_no;
    return 0U;
}

"""
            + eld_fn
            + r"""

static void reset_counters(struct pci_dev *sibling, int get_rc, unsigned int codec_cnt)
{
    ret_hda_pdev = sibling;
    pm_refcount = 0;
    pm_get_rc = get_rc;
    hda_puts = 0;
    seq_no = 0;
    pm_get_seq = 0;
    pm_put_seq = 0;
    hda_put_seq = 0;
    dyn_get_calls = 0;
    dyn_get_ret = codec_cnt;
    dyn_get_pdev = NULL;
    dyn_get_devs = NULL;
    dyn_get_max_devs = 0U;
    dyn_get_pm_ref_at_call = 0;
    dyn_get_seq = 0;
    dyn_put_calls = 0;
    dyn_put_devs = NULL;
    dyn_put_count = 0U;
    dyn_put_pm_ref_at_call = 0;
    dyn_put_seq = 0;
    rm_calls = 0;
    rm_seq = 0;
}

int main(void)
{
    struct nv_rs_kms_device dev = { .h_client = 0xc1d00001U, .gpu_id = 0x00002d00U };
    u8 eld[32];
    u32 st;

    memset(eld, 0x5a, sizeof(eld));

    /* 1. Success path with woken codecs:
     *    pm_runtime_resume_and_get(hda_pdev) -> _get(hda_pdev, ...) ->
     *    SET_ELD_AUDIO_CAPS -> _put(hda_codecs, n_codecs) ->
     *    pm_runtime_put_autosuspend(hda_pdev) -> pci_dev_put(hda_pdev). */
    reset_counters(&fake_hda, 0, 2U);
    st = kms_set_eld_audio_caps_gsp(&dev, 0x100U, eld, sizeof(eld), 7U, 3U, 0U);
    assert(st == 0U);
    assert(dyn_get_calls == 1 && dyn_get_pdev == &fake_hda);
    assert(dyn_get_max_devs == 8U && dyn_get_pm_ref_at_call == 1);
    assert(rm_calls == 1);
    assert(dyn_put_calls == 1 && dyn_put_devs == dyn_get_devs && dyn_put_count == 2U);
    assert(dyn_put_pm_ref_at_call == 1);
    assert(pm_get_seq > 0 && dyn_get_seq > pm_get_seq);
    assert(rm_seq > dyn_get_seq && dyn_put_seq > rm_seq);
    assert(pm_put_seq > dyn_put_seq && hda_put_seq > pm_put_seq);
    assert(pm_refcount == 0 && hda_puts == 1);

    /* 2. _get returns 0 codecs -> _put is skipped, ELD and parent PM still balanced. */
    reset_counters(&fake_hda, 0, 0U);
    st = kms_set_eld_audio_caps_gsp(&dev, 0x100U, eld, sizeof(eld), 7U, 3U, 0U);
    assert(st == 0U);
    assert(dyn_get_calls == 1 && rm_calls == 1 && dyn_put_calls == 0);
    assert(pm_refcount == 0 && hda_puts == 1);

    /* 3. No-sibling path (kms_hda_sibling_get returns NULL): neither _get nor _put
     *    is called, while SET_ELD_AUDIO_CAPS still runs. */
    reset_counters(NULL, 0, 0U);
    st = kms_set_eld_audio_caps_gsp(&dev, 0x100U, eld, sizeof(eld), 7U, 3U, 0U);
    assert(st == 0U);
    assert(dyn_get_calls == 0 && dyn_put_calls == 0);
    assert(pm_get_seq == 0 && pm_put_seq == 0 && hda_puts == 0);
    assert(rm_calls == 1);

    /* 4. Failed pm_runtime_resume_and_get skips _get, _put, and ELD RM control. */
    reset_counters(&fake_hda, -19, 2U);
    st = kms_set_eld_audio_caps_gsp(&dev, 0x100U, eld, sizeof(eld), 7U, 3U, 0U);
    assert(st == 0x00000059U);
    assert(dyn_get_calls == 0 && dyn_put_calls == 0 && rm_calls == 0);
    assert(pm_refcount == 0 && hda_puts == 1);

    return 0;
}
"""
        )

        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "test_audio_eld_kernel"
            subprocess.run(
                [*cc_cmd(), "-D__KERNEL__", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input=harness,
                text=True,
                check=True,
            )
            run_probe(exe, "eld_kernel_audio_dynamic_power_ordering", cwd=tmp)

    def test_audio_dynamic_power_codec_wake(self) -> None:
        iface_src = MODESET_IFACE_C.read_text(encoding="utf-8")
        iface_fns = "\n\n".join(
            extract_function(iface_src, sig)
            for sig in (
                "static int nv_rs_wake_hda_child(",
                "unsigned int nv_rs_modeset_audio_dynamic_power_get(",
                "void nv_rs_modeset_audio_dynamic_power_put(",
            )
        )

        harness = (
            r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;

#define CONFIG_PM_SLEEP 1
#define PCI_CLASS_MULTIMEDIA_HD_AUDIO 0x0403U

struct bus_type {
    const char *name;
};

struct device_driver {
    const char *name;
};

struct dev_pm_info {
    bool is_suspended;
};

struct device {
    const struct device_driver *driver;
    struct dev_pm_info power;
    const struct bus_type *bus;
    int kobj_refs;
    int pm_refs;
    int pm_get_rc;
};

struct pci_dev {
    unsigned int class;
    struct device dev;
};

struct nv_rs_hda_wake_ctx {
    struct device **devs;
    unsigned int max_devs;
    unsigned int count;
};

static struct pci_dev fake_hda_pdev;
static struct device *mock_children[8];
static unsigned int mock_num_children;
static int for_each_calls;
static int for_each_visited;
static int hda_lock_depth;
static int hda_lock_count;
static int hda_unlock_count;

static void device_lock(struct device *dev)
{
    assert(dev == &fake_hda_pdev.dev);
    assert(hda_lock_depth == 0);
    hda_lock_depth++;
    hda_lock_count++;
}

static void device_unlock(struct device *dev)
{
    assert(dev == &fake_hda_pdev.dev);
    assert(hda_lock_depth == 1);
    hda_lock_depth--;
    hda_unlock_count++;
}

static struct device *get_device(struct device *dev)
{
    assert(dev != NULL);
    dev->kobj_refs++;
    return dev;
}

static void put_device(struct device *dev)
{
    assert(dev != NULL);
    assert(dev->kobj_refs > 0);
    dev->kobj_refs--;
}

static int pm_runtime_resume_and_get(struct device *dev)
{
    assert(dev != NULL);
    assert(hda_lock_depth == 0);
    assert(dev->kobj_refs > 0);
    if (dev->pm_get_rc < 0)
        return dev->pm_get_rc;
    dev->pm_refs++;
    return 0;
}

static void pm_runtime_put_autosuspend(struct device *dev)
{
    assert(dev != NULL);
    assert(dev->pm_refs > 0);
    dev->pm_refs--;
}

static int device_for_each_child(struct device *parent, void *data,
                                 int (*fn)(struct device *dev, void *data))
{
    unsigned int i;

    assert(parent == &fake_hda_pdev.dev);
    assert(hda_lock_depth == 0);
    for_each_calls++;
    for (i = 0U; i < mock_num_children; i++) {
        int rc;

        for_each_visited++;
        rc = fn(mock_children[i], data);
        if (rc != 0)
            return rc;
    }
    return 0;
}

"""
            + iface_fns
            + r"""

static void reset_hda(const struct device_driver *drv)
{
    memset(&fake_hda_pdev, 0, sizeof(fake_hda_pdev));
    fake_hda_pdev.class = PCI_CLASS_MULTIMEDIA_HD_AUDIO << 8;
    fake_hda_pdev.dev.driver = drv;
    fake_hda_pdev.dev.power.is_suspended = false;
    mock_num_children = 0U;
    memset(mock_children, 0, sizeof(mock_children));
    for_each_calls = 0;
    for_each_visited = 0;
    hda_lock_depth = 0;
    hda_lock_count = 0;
    hda_unlock_count = 0;
}

int main(void)
{
    const struct device_driver hda_drv = { .name = "snd_hda_intel" };
    const struct device_driver other_drv = { .name = "vfio-pci" };
    const struct bus_type hdaudio_bus = { .name = "hdaudio" };
    const struct bus_type other_bus = { .name = "pci" };
    struct device codec0, codec1, codec2, non_hda_child, no_bus_child, sentinel;
    struct device *devs[4];
    unsigned int n;

    /* 1. "hdaudio" child woken with get_device + pm_runtime_resume_and_get while
     *    device_lock(&hda_pdev->dev) is unlocked; non-"hdaudio" & NULL-bus skipped;
     *    _put() balances PM and device refs and clears devs[]. */
    memset(&codec0, 0, sizeof(codec0));
    memset(&non_hda_child, 0, sizeof(non_hda_child));
    memset(&no_bus_child, 0, sizeof(no_bus_child));
    codec0.bus = &hdaudio_bus;
    non_hda_child.bus = &other_bus;
    no_bus_child.bus = NULL;
    memset(devs, 0, sizeof(devs));

    reset_hda(&hda_drv);
    mock_children[0] = &non_hda_child;
    mock_children[1] = &no_bus_child;
    mock_children[2] = &codec0;
    mock_num_children = 3U;

    n = nv_rs_modeset_audio_dynamic_power_get(&fake_hda_pdev, devs, 4U);
    assert(n == 1U && devs[0] == &codec0);
    assert(for_each_calls == 1 && for_each_visited == 3);
    assert(hda_lock_count == 1 && hda_unlock_count == 1 && hda_lock_depth == 0);
    assert(codec0.kobj_refs == 1 && codec0.pm_refs == 1);
    assert(non_hda_child.kobj_refs == 0 && non_hda_child.pm_refs == 0);
    assert(no_bus_child.kobj_refs == 0 && no_bus_child.pm_refs == 0);

    nv_rs_modeset_audio_dynamic_power_put(devs, n);
    assert(devs[0] == NULL);
    assert(codec0.kobj_refs == 0 && codec0.pm_refs == 0);

    /* 2. Failed pm_runtime_resume_and_get (-EACCES mid-probe / -ENODEV removing)
     *    drops get_device ref cleanly without entering devs[], while healthy
     *    sibling codec still gets collected. */
    memset(&codec0, 0, sizeof(codec0));
    memset(&codec1, 0, sizeof(codec1));
    memset(&codec2, 0, sizeof(codec2));
    codec0.bus = &hdaudio_bus;
    codec0.pm_get_rc = -EACCES;
    codec1.bus = &hdaudio_bus;
    codec1.pm_get_rc = -ENODEV;
    codec2.bus = &hdaudio_bus;
    codec2.pm_get_rc = 0;
    memset(devs, 0, sizeof(devs));

    reset_hda(&hda_drv);
    mock_children[0] = &codec0;
    mock_children[1] = &codec1;
    mock_children[2] = &codec2;
    mock_num_children = 3U;

    n = nv_rs_modeset_audio_dynamic_power_get(&fake_hda_pdev, devs, 4U);
    assert(n == 1U && devs[0] == &codec2);
    assert(codec0.kobj_refs == 0 && codec0.pm_refs == 0);
    assert(codec1.kobj_refs == 0 && codec1.pm_refs == 0);
    assert(codec2.kobj_refs == 1 && codec2.pm_refs == 1);
    nv_rs_modeset_audio_dynamic_power_put(devs, n);
    assert(codec2.kobj_refs == 0 && codec2.pm_refs == 0);

    /* 3. max_devs capacity limit triggers early exit (return 1) without OOB write. */
    memset(&codec0, 0, sizeof(codec0));
    memset(&codec1, 0, sizeof(codec1));
    memset(&codec2, 0, sizeof(codec2));
    memset(&sentinel, 0, sizeof(sentinel));
    codec0.bus = &hdaudio_bus;
    codec1.bus = &hdaudio_bus;
    codec2.bus = &hdaudio_bus;
    devs[0] = NULL;
    devs[1] = NULL;
    devs[2] = &sentinel;
    devs[3] = &sentinel;

    reset_hda(&hda_drv);
    mock_children[0] = &codec0;
    mock_children[1] = &codec1;
    mock_children[2] = &codec2;
    mock_num_children = 3U;

    n = nv_rs_modeset_audio_dynamic_power_get(&fake_hda_pdev, devs, 2U);
    assert(n == 2U && devs[0] == &codec0 && devs[1] == &codec1);
    assert(devs[2] == &sentinel && devs[3] == &sentinel);
    assert(for_each_visited == 3); /* stopped on 3rd child before touching codec2 */
    assert(codec0.kobj_refs == 1 && codec0.pm_refs == 1);
    assert(codec1.kobj_refs == 1 && codec1.pm_refs == 1);
    assert(codec2.kobj_refs == 0 && codec2.pm_refs == 0);
    nv_rs_modeset_audio_dynamic_power_put(devs, n);
    assert(devs[0] == NULL && devs[1] == NULL && devs[2] == &sentinel);
    assert(codec0.kobj_refs == 0 && codec0.pm_refs == 0);
    assert(codec1.kobj_refs == 0 && codec1.pm_refs == 0);

    /* 4. Suspended HDA controller -> skipped with balanced lock & zero children visited. */
    reset_hda(&hda_drv);
    fake_hda_pdev.dev.power.is_suspended = true;
    mock_children[0] = &codec0;
    mock_num_children = 1U;
    n = nv_rs_modeset_audio_dynamic_power_get(&fake_hda_pdev, devs, 4U);
    assert(n == 0U && for_each_calls == 0);
    assert(hda_lock_count == 1 && hda_unlock_count == 1 && hda_lock_depth == 0);

    /* 5. Non-snd_hda_intel driver (and NULL driver) -> skipped with balanced lock. */
    reset_hda(&other_drv);
    mock_children[0] = &codec0;
    mock_num_children = 1U;
    n = nv_rs_modeset_audio_dynamic_power_get(&fake_hda_pdev, devs, 4U);
    assert(n == 0U && for_each_calls == 0);
    assert(hda_lock_count == 1 && hda_unlock_count == 1 && hda_lock_depth == 0);

    reset_hda(NULL);
    n = nv_rs_modeset_audio_dynamic_power_get(&fake_hda_pdev, devs, 4U);
    assert(n == 0U && for_each_calls == 0);
    assert(hda_lock_count == 1 && hda_unlock_count == 1 && hda_lock_depth == 0);

    /* 6. Non-HDA-class function-1 -> skipped without locking. */
    reset_hda(&hda_drv);
    fake_hda_pdev.class = 0x0c0330U; /* USB xHCI instead of HD Audio */
    n = nv_rs_modeset_audio_dynamic_power_get(&fake_hda_pdev, devs, 4U);
    assert(n == 0U && for_each_calls == 0);
    assert(hda_lock_count == 0 && hda_unlock_count == 0 && hda_lock_depth == 0);

    /* 7. NULL hda_pdev / NULL devs / max_devs == 0 -> safe no-op. */
    reset_hda(&hda_drv);
    assert(nv_rs_modeset_audio_dynamic_power_get(NULL, devs, 4U) == 0U);
    assert(nv_rs_modeset_audio_dynamic_power_get(&fake_hda_pdev, NULL, 4U) == 0U);
    assert(nv_rs_modeset_audio_dynamic_power_get(&fake_hda_pdev, devs, 0U) == 0U);
    assert(hda_lock_count == 0 && hda_unlock_count == 0 && for_each_calls == 0);
    nv_rs_modeset_audio_dynamic_power_put(NULL, 1U);

    return 0;
}
"""
        )

        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "test_audio_dynamic_power"
            subprocess.run(
                [*cc_cmd(), "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input=harness,
                text=True,
                check=True,
            )
            run_probe(exe, "audio_dynamic_power_codec_wake", cwd=tmp)

    def test_hdmi_packet_bytes_and_core_idle_poll(self) -> None:
        src = MODESET_C.read_text(encoding="utf-8")
        fns = "\n\n".join(
            extract_function(src, sig)
            for sig in (
                "static bool kms_wait_core_idle_gsp(",
                "static u32 kms_set_od_packet_gsp(",
                "static void kms_send_hdmi_packets_gsp(",
            )
        )
        harness = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
typedef uint8_t u8;
typedef uint32_t u32;
#define NV_KMS_H_DISP_COMMON 0x00080003U
#define NV_KMS_H_NVDISPLAY 0x00080004U
#define NV0073_CMD_SPECIFIC_SET_OD_PACKET 0x00730288U
#define NVC370_CMD_GET_CHANNEL_INFO 0xc3700104U
#define pr_warn_ratelimited(fmt, head, avi, gcp) (warnings++, warned[0] = (head), warned[1] = (avi), warned[2] = (gcp))
#define kms_fail(rc, fmt, arg) (fails++, fail_rc = (int)(rc), fail_arg = (arg))
#define usleep_range(a, b) ((void)0)
struct nv_rs_kms_device { u32 h_client; struct { u32 core_channel_class; } caps; };
static int fail_rc;
static u32 fails, fail_arg;
static u32 warnings, warned[3], polls, idle_after, status, npkt;
static u32 pkt_status[2]; /* RM status of the AVI and the GCP packet */
static u8 pkt[2][60];
static u32 kms_rm_control(u32 client, u32 object, u32 cmd, void *params, u32 size)
{
    u32 *w = params;
    assert(client == 7U);
    if (cmd == NVC370_CMD_GET_CHANNEL_INFO) {
        assert(object == NV_KMS_H_NVDISPLAY && size == 20U && w[1] == 0xc77dU);
        w[4] = ++polls > idle_after ? 1U : 2U;
    } else {
        assert(object == NV_KMS_H_DISP_COMMON && cmd == NV0073_CMD_SPECIFIC_SET_OD_PACKET);
        assert(size == 60U && npkt < 2U);
        memcpy(pkt[npkt], params, size);
        return pkt_status[npkt++];
    }
    return status;
}
""" + fns + r"""
int main(void)
{
    struct nv_rs_kms_device dev = { 7U, { 0xc77dU } };
    /* Everything from +0x15 to the end of the 60 bytes: the packet, then zeros. */
    static const u8 avi[39] = { 0x82, 0x02, 0x0d, 0x6f }, gcp[39] = { 0x03, 0, 0, 0x10 };
    static const u32 fail[3][2] = { { 0x1fU, 0 }, { 0, 0x56U }, { 0x1fU, 0x56U } };
    u32 h[5], i;
    u8 sum = 0;

    idle_after = 3U;
    assert(kms_wait_core_idle_gsp(&dev) && polls == 4U && !fails);
    polls = 0; idle_after = ~0U;
    assert(!kms_wait_core_idle_gsp(&dev) && polls == 250U);
    /* The timeout is logged once, with the last state that RM reported. */
    assert(fails == 1U && fail_rc == -ETIMEDOUT && fail_arg == 2U);
    polls = 0; status = 0x56U;
    assert(!kms_wait_core_idle_gsp(&dev) && polls == 1U);
    assert(fails == 2U && fail_rc == 0x56 && fail_arg == 0x56U);

    status = 0;
    kms_send_hdmi_packets_gsp(&dev, 0x400U, 2U);
    assert(npkt == 2U && !warnings);
    memcpy(h, pkt[0], sizeof(h));
    assert(h[0] == 0 && h[1] == 0x400U && h[2] == 1U && h[3] == 17U && h[4] == 2U);
    assert(!pkt[0][0x14] && !memcmp(pkt[0] + 0x15, avi, sizeof(avi)));
    for (i = 0; i < 17U; i++)
        sum += pkt[0][0x15 + i];
    assert(sum == 0);
    memcpy(h, pkt[1], sizeof(h));
    assert(h[0] == 0 && h[1] == 0x400U && h[2] == 1U && h[3] == 10U && h[4] == 2U);
    assert(!pkt[1][0x14] && !memcmp(pkt[1] + 0x15, gcp, sizeof(gcp)));

    /* One failed packet is enough for a warning, which names both statuses; the other one is still sent. */
    for (i = 0; i < 3U; i++) {
        npkt = warnings = 0;
        memcpy(pkt_status, fail[i], sizeof(pkt_status));
        kms_send_hdmi_packets_gsp(&dev, 0x400U, 3U);
        assert(npkt == 2U && warnings == 1U);
        assert(warned[0] == 3U && warned[1] == fail[i][0] && warned[2] == fail[i][1]);
    }
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            c, exe = Path(tmp) / "t.c", Path(tmp) / "t"
            c.write_text(harness, encoding="utf-8")
            subprocess.run([*cc_cmd(), "-Wall", "-Wextra", "-Werror", "-o", str(exe), str(c)], check=True)
            run_probe(exe, "hdmi_packet_bytes_and_core_idle_poll", cwd=tmp)


if __name__ == "__main__":
    unittest.main()
