"""VALIDATE_MODE of a 615 or later client is answered for the output color that the request names."""

import subprocess
import tempfile
import unittest
from pathlib import Path

if __package__:
    from ._nvkms_test_stubs import (
        ZERO_EDID_SYNC_LIMITS_STUB,
        extract_c_block,
        extract_client_and_color_defines,
    )
    from .cc_helper import cc_cmd, run_probe
    from .test_drm_wayland_syncobj import extract_function
else:
    from _nvkms_test_stubs import (
        ZERO_EDID_SYNC_LIMITS_STUB,
        extract_c_block,
        extract_client_and_color_defines,
    )
    from cc_helper import cc_cmd, run_probe
    from test_drm_wayland_syncobj import extract_function

DRIVER = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-modeset"
MOCK = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdio.h>
#include <stdint.h>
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
#define NV_RS_KMS_EDID_MAX_BYTES 2048
#define div_u64(a, b) ((a) / (b))
static int allocated;
#define kzalloc(n, flags) (++allocated, calloc(1, n))
#define kfree(ptr) do { if (ptr) { --allocated; free(ptr); } } while (0)
static int nv_rs_kms_lock;
#define mutex_lock(l) (++*(l))
#define mutex_unlock(l) (--*(l))
struct nv_rs_kms_ioctl_params { uintptr_t address; u32 size; };
struct nv_rs_kms_dp_sink { int state; };
struct nv_rs_kms_device { int refs; struct { u32 core_channel_class; } caps; };
static struct nv_rs_kms_device kms;
#define kms_dev_get(dev) (++(dev)->refs, (dev))
#define kms_close_device(dev) (--(dev)->refs)
/* No user copy may run while a KMS reference is held. */
#define copy_from_user(d, s, n) (assert(!kms.refs), memcpy(d, s, n), 0)
#define copy_to_user copy_from_user
#include "nvkms_mode_reply.h"
"""
FIXTURE = r"""
struct nv_rs_kms_device_slot {
    u32 num_disps, num_conns; struct nv_rs_kms_device *kms_dev; struct nv_rs_kms_connector_info conns[2];
};
struct nv_rs_modeset_file { int lock; struct nv_rs_kms_device_slot dev; u32 abi; };
#define nv_rs_modeset_find_device_locked(f, h) ((h) == 1 ? &(f)->dev : NULL)
#define nv_rs_modeset_has_disp(f, h, disp) ((h) == 1 && (disp) == 1)
#define nv_rs_nvkms_validate_mode_index(...) 0
#define nv_rs_nvkms_validate_mode(...) 0
""" + ZERO_EDID_SYNC_LIMITS_STUB + r"""
#define scnprintf snprintf
static int nv_rs_nvkms_mode_from_edid(const u8 *edid, u32 len, u32 index, struct nv_rs_nvkms_mode_timing *out)
{
    assert(edid[0] == 7 && len == 128);
    if (index != 0)
        return 1;
    *out = (struct nv_rs_nvkms_mode_timing){
        .pixel_clock_khz = 594000, .hdisplay = 3840, .htotal = 4400,
        .vdisplay = 2160, .vtotal = 2250, .refresh_mhz = 60000, .source = 1,
    };
    return 0;
}
static bool timings_ok = true;
#define nv_rs_modeset_check_mode_validation(...) timings_ok
#define nv_rs_connector_signal(ci) ((ci)->type == NV_RS_KMS_CONN_DP ? 3u : 2u)
static bool rgb8;
#define ca_use_rgb8(dev, dpy, type) rgb8
#define kms_get_edid(dev, dpy, buf, cap, len) (assert((dev)->refs == 1 && (dpy) == 4u), *(len) = 128, *(buf) = 7, 0)
#define kms_dp_sink_load(dev, dpy, out) ((out)->state = (int)(dpy))

/* The Rust side's answer (nv_rs_core::nvkms::modes::requested_output_bpc), and what it was asked. */
static int answer, asked;
static u8 asked_color[16];
static int nv_rs_nvkms_output_bpc(const u8 *edid, u32 edid_len, bool dp, const u8 color[16])
{
    assert(edid[0] == 7 && edid_len == 128 && dp);
    asked++;
    memcpy(asked_color, color, sizeof(asked_color));
    return answer;
}
static int link_rc, links;
static bool link_10bpc;
static int kms_validate_mode_locked(struct nv_rs_kms_device *dev, u32 dpy, u32 type, u32 sor,
                                    const struct nv_rs_kms_mode_timings *mode,
                                    const struct nv_rs_kms_dp_sink *sink, bool is_10bpc)
{
    assert(dev == &kms && nv_rs_kms_lock == 1 && dpy == 4 && type == NV_RS_KMS_CONN_DP && sor == 2);
    assert(sink->state == 4 && mode->pixel_clock_khz == 594000 && mode->hdisplay == 3840 && mode->vtotal == 2250);
    links++;
    link_10bpc = is_10bpc;
    return link_rc;
}
"""
CASES = r"""
static struct nv_rs_modeset_file file = { .dev = { .num_disps = 1, .num_conns = 2, .kms_dev = &kms } };
/* offsetof() of NvKmsValidateModeParams: dpyOutputColor at 0xbc, mode and reply per release, from the headers of
 * 580.178.04, 615.71.09 and 620.70.06 */
static const struct { u32 mode, reply, size; } layout[] = {
    {0xc0, 0x120, 640}, {0xd0, 0x130, 656}, {0xd0, 0x130, 664},
};

static u8 requested_format = 1, requested_bpc = 10;
static int validate(u32 abi, u32 dpy, bool format, bool bpc)
{
    static u8 buf[664];
    const u32 handles[] = {1, 1, dpy};
    const u64 pclk = 594000000ULL;
    const u16 timings[] = {3840, 4016, 4104, 4400, 0, 2160, 2168, 2178, 2250};
    struct nv_rs_kms_ioctl_params p = {(uintptr_t)buf, layout[abi].size};
    long rc;

    memset(buf, 0, sizeof(buf));
    memcpy(buf, handles, sizeof(handles));
    if (abi != NV_RS_KMS_CLIENT_580) {
        buf[0xbc] = requested_format; buf[0xc0] = format;
        buf[0xc4] = requested_bpc; buf[0xc8] = bpc;
    }
    memcpy(buf + layout[abi].mode, &pclk, sizeof(pclk));
    memcpy(buf + layout[abi].mode + 12, timings, sizeof(timings));
    memset(buf + layout[abi].reply, 0xa5, layout[abi].size - layout[abi].reply);
    file.abi = abi;
    asked = links = 0;
    rc = nv_rs_modeset_validate_mode(&file, &p);
    assert(!allocated && !kms.refs && !file.lock && !nv_rs_kms_lock);
    if (rc == -EPERM)
        for (u32 i = layout[abi].reply; i < layout[abi].size; i++)
            assert(buf[i] == 0);
    return rc ? (int)rc : buf[layout[abi].reply];
}

static void check_indexed_mode(u32 abi)
{
    u8 buf[736] = { [0] = 1, [4] = 1, [8] = 4 };
    const u32 offset = abi == NV_RS_KMS_CLIENT_580 ? 208 : 224;
    struct nv_rs_kms_ioctl_params p = {(uintptr_t)buf, offset + 512};
    u8 *reply = buf + offset;
    u8 mode[80];
    const u64 clock = 594000000ULL;

    file.abi = abi;
    answer = 0;
    timings_ok = true;
    assert(nv_rs_modeset_validate_mode_index(&file, &p) == 0);
    assert(!reply[0] && reply[1] && !strcmp((char *)reply + 56, "3840x2160"));
    assert(!memcmp(reply + 8, &clock, sizeof(clock)));
    memcpy(mode, reply + 8, sizeof(mode));

    /* A rejected timing or output color leaves the selected mode in the reply. */
    for (int color = 0; color <= (abi != NV_RS_KMS_CLIENT_580); color++) {
        timings_ok = color;
        answer = color ? -EINVAL : 0;
        if (color) {
            buf[0xbc] = 1; /* YCbCr 4:2:2 */
            buf[0xc0] = 1; /* formatSpecified */
            asked = links = 0;
        }
        memset(reply, 0xa5, 512);
        assert(nv_rs_modeset_validate_mode_index(&file, &p) == 0);
        assert(!reply[0] && !reply[1] && !memcmp(reply + 8, mode, sizeof(mode)));
        if (color)
            assert(asked == 1 && !links && asked_color[0] == 1 && asked_color[4] == 1);
    }
    timings_ok = true;
    buf[offset - 20] = 1;
    assert(nv_rs_modeset_validate_mode_index(&file, &p) == 0);
    assert(reply[0] && !reply[1] && !memcmp(reply + 8, (u8[80]){0}, 80));
    assert(!allocated && !kms.refs && !file.lock && !nv_rs_kms_lock);
}

int main(void)
{
    struct nv_rs_kms_connector_info *ci = &file.dev.conns[1];

    /* R580 VALIDATE_MODE requires 640 bytes; a 636-byte request publishes no reply. */
    u8 short_580[640] = {0};
    const u32 handles_580[] = {1, 1, 4};
    const u32 reply_580 = layout[NV_RS_KMS_CLIENT_580].reply;
    struct nv_rs_kms_ioctl_params short_params = {(uintptr_t)short_580, 636};
    file.abi = NV_RS_KMS_CLIENT_580;
    memcpy(short_580, handles_580, sizeof(handles_580));
    memset(short_580 + reply_580, 0xa5, sizeof(short_580) - reply_580);
    assert(nv_rs_modeset_validate_mode(&file, &short_params) == -EINVAL);
    for (u32 i = reply_580; i < sizeof(short_580); i++)
        assert(short_580[i] == 0xa5);

    ci->dpy_id = 4; ci->type = NV_RS_KMS_CONN_DP; ci->sor_index = 2;
    for (u32 abi = NV_RS_KMS_CLIENT_580; abi <= NV_RS_KMS_CLIENT_620; abi++) {
        check_indexed_mode(abi);
        /* no color named: answered from the timings, as for a 580 client */
        assert(validate(abi, 4, false, false) == 1 && !asked && !links);
        if (abi == NV_RS_KMS_CLIENT_580)
            continue;
        /* As in requested_output_bpc, RGB succeeds and YCbCr 4:2:2 fails
         * even when the client names no depth. Neither needs a link check. */
        requested_format = 0;
        answer = 0;
        assert(validate(abi, 4, true, false) == 1 && asked == 1 && !links);
        assert(asked_color[0] == 0 && asked_color[4] == 1 && asked_color[8] == 10 && !asked_color[12]);
        requested_format = 1;
        answer = -EINVAL;
        assert(validate(abi, 4, true, false) == 0 && asked == 1 && !links);
        assert(asked_color[0] == 1 && asked_color[4] == 1 && asked_color[8] == 10 && !asked_color[12]);
        assert(validate(abi, 4, true, true) == 0 && asked == 1 && !links);
        /* a depth it can have, when the link carries the mode with it */
        answer = 10;
        assert(validate(abi, 4, false, true) == 1 && links == 1 && link_10bpc);
        assert(asked == 1 && !asked_color[4] && asked_color[8] == 10 && asked_color[12] == 1);
        link_rc = -EINVAL;
        assert(validate(abi, 4, false, true) == 0 && links == 1);
        link_rc = 0;
        requested_bpc = 8;
        answer = 8;
        assert(validate(abi, 4, false, true) == 1 && links == 1 && !link_10bpc);
        assert(asked == 1 && !asked_color[4] && asked_color[8] == 8 && asked_color[12] == 1);
        /* a link that ca_rgb8 holds at 8 bits */
        rgb8 = true;
        assert(validate(abi, 4, false, true) == 1);
        requested_bpc = 10;
        answer = 10;
        assert(validate(abi, 4, false, true) == 0 && !links);
        rgb8 = false;
        /* a display that the device does not have */
        assert(validate(abi, 8, false, true) == -EPERM && !asked);
        /* timings that are refused anyway */
        timings_ok = false;
        assert(validate(abi, 4, true, true) == 0 && !asked);
        timings_ok = true;
    }
    return 0;
}
"""


class OutputColorTests(unittest.TestCase):
    def test_the_requested_color_decides(self):
        source = (DRIVER / "nvidia_rs_modeset.c").read_text()
        abi = (DRIVER / "nv_rs_kms_abi.h").read_text()

        defines = extract_client_and_color_defines(source)
        functions = "\n".join(extract_function(source, start) for start in (
            "static u32 nv_rs_kms_client_disp(",
            "static int nv_rs_modeset_dpy_index_locked(",
            "static struct nv_rs_kms_device *nv_rs_modeset_get_dpy(",
            "static bool nv_rs_modeset_output_color_valid(",
            "static void nv_rs_modeset_encode_nv_mode_timings(",
            "static long nv_rs_modeset_copy_validate_reply(",
            "static long nv_rs_modeset_validate_begin(",
            "static int nv_rs_modeset_validate_alloc_info(",
            "static long nv_rs_modeset_validate_finish(",
            "static long nv_rs_modeset_validate_mode_index(",
            "static long nv_rs_modeset_validate_mode(",
        ))
        parts = (MOCK, extract_c_block(abi, "enum nv_rs_kms_connector_type {"),
                 extract_c_block(abi, "struct nv_rs_kms_connector_info {"),
                 extract_c_block(abi, "struct nv_rs_kms_mode_timings {"),
                 extract_c_block(source, "struct nv_rs_nvkms_mode_timing {"),
                 extract_c_block(source, "struct nv_rs_modeset_validate_ctx {"),
                 defines, FIXTURE, functions, CASES)
        with tempfile.TemporaryDirectory() as directory:
            probe = Path(directory) / "probe"
            subprocess.run([*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", f"-I{DRIVER}", "-x", "c", "-", "-o", str(probe)],
                           input="\n".join(parts), text=True, check=True)
            run_probe(probe, "nvkms_output_color", cwd=directory)


if __name__ == "__main__":
    unittest.main()
