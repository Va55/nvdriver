"""Exercise the connector indices and names returned by the standalone NVKMS query handlers."""

from pathlib import Path
import subprocess
import tempfile
import unittest

if __package__:
    from ._nvkms_test_stubs import ZERO_EDID_SYNC_LIMITS_STUB
    from .cc_helper import cc_cmd, run_probe
    from .test_nvkms_boot_displays import discovery_helpers
else:
    from _nvkms_test_stubs import ZERO_EDID_SYNC_LIMITS_STUB
    from cc_helper import cc_cmd, run_probe
    from test_nvkms_boot_displays import discovery_helpers

ROOT = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-modeset"
MOCK = r'''
#include <assert.h>
#include <stdint.h>
#include <stdbool.h>
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <stdlib.h>
typedef uint64_t u64;
typedef uint32_t u32;
typedef uint16_t u16;
typedef uint8_t u8;
#define U32_MAX UINT32_MAX
#define div_u64(a, b) ((a) / (b))
#define __user
#define READ_ONCE(x) (x)
#include "nvkms_mode_reply.h"
/* No user copy may run while the query holds a KMS reference: the GPU's removal waits for every one of them. */
static int kms_refs;
#define copy_from_user(d, s, n) (assert(kms_refs == 0), memcpy(d, s, n), 0)
#define copy_to_user copy_from_user
#define mutex_lock(l) ((void)0)
#define mutex_unlock(l) ((void)0)
#define nv_rs_nvkms_validate_query_dpy_dynamic_data(...) 0
#define nv_rs_nvkms_validate_query_connector_static_data(addr, size, dev, disp, conn) \
    ((dev) && (disp) && (conn) ? 0 : -EINVAL)
#define nv_rs_nvkms_validate_query_connector_dynamic_data nv_rs_nvkms_validate_query_connector_static_data
#define kvzalloc(n,g) calloc(1,n)
#define kzalloc kvzalloc
#define kfree free
#define kvfree free
static bool retiring;
#define kms_dev_get(x) (retiring ? NULL : (x) ? (kms_refs++, (x)) : (x))
#define kms_close_device(x) ((void)(x), assert(kms_refs > 0), kms_refs--)
static u32 edid_dpy;
#define kms_get_edid(kms, dpy, ...) (edid_dpy = (dpy), 0)
/* Standalone host C probe cannot link the Rust nv_rs_core module (AGENTS.md §4 host-fixture
 * exception), so it mirrors validate_mode_index()'s nonzero-handle and envelope-size checks
 * from src/nvidia/src/nvkms/mod.rs:1445-1461 locally. */
static int nv_rs_nvkms_validate_mode_index(u64 address, u32 size, bool since_615,
                                           u32 dev_h, u32 disp_h, u32 dpy_id) {
    return (!address || size != (since_615 ? 736u : 720u) || !dev_h || !disp_h || !dpy_id)
        ? -EINVAL : 0;
}
#define nv_rs_nvkms_validate_mode(...) 0
#define nv_rs_nvkms_mode_from_edid(buf,len,...) ((void)(len), -EINVAL)
''' + ZERO_EDID_SYNC_LIMITS_STUB + r'''
#define nv_rs_modeset_check_mode_validation(...) false
#define nv_rs_modeset_output_color_valid(...) true
#define nv_rs_modeset_encode_nv_mode_timings(...) ((void)0)
#define scnprintf snprintf
#define strscpy(d,s,n) snprintf(d,n,"%s",s)
#define NV_RS_KMS_EDID_MAX_BYTES 2048
#define NVDISP_SOR_PROTO_DP_A 0x8U
#define NVDISP_SOR_PROTO_DP_B 0x9U
static size_t nv_rs_nvkms_edid_name(const u8 *edid, u32 len, u8 *name, size_t max) {
    return len >= 128 && edid[57] == 0xfc
        ? (size_t)snprintf((char *)name, max, "%.13s", (const char *)edid + 59) : 0;
}
'''
FIXTURE = r'''
struct nv_rs_kms_device { int unused; struct { u32 core_channel_class; } caps; };
static struct nv_rs_kms_device mock_kms;
struct nv_rs_kms_device_slot { u32 num_disps, num_conns; struct nv_rs_kms_device *kms_dev; struct nv_rs_kms_connector_info conns[8]; };
struct nv_rs_modeset_file { struct nv_rs_kms_device_slot dev; u32 abi; };
struct nv_rs_kms_ioctl_params { uintptr_t address; u32 size; };
#define nv_rs_modeset_find_device_locked(f, h) ((h) == 1 ? &(f)->dev : NULL)
'''
CASES = r'''
/* offsetof() in struct NvKmsQueryDpyDynamicDataReply, compiled from nvkms-api.h of 580.178.04, 615.71.09 and 620.73.04
 * (620.85.02 and 621.73.03 are identical to the last). 615 and 620 have the same offsets here. The two layouts
 * agree up to physicalDimensions. */
struct reply_layout { u32 size, edid_size, edid_valid, edid_native_did, edid_buffer; };
static const struct reply_layout layout_580 = {0x8910, 0xce, 0xd0, 0, 0xd1};
static const struct reply_layout layout_615 = {0x8918, 0xd6, 0xd8, 0xd9, 0xda};

static void check_connector_lookup(struct nv_rs_modeset_file *file, u32 device, u32 disp, u32 connector, int expected) {
    const u32 handles[] = {device, disp, connector};
    u32 buf[12];
    struct nv_rs_kms_ioctl_params p = {(uintptr_t)buf, 0};
    for (int dynamic = 0; dynamic <= 1; dynamic++) {
        __typeof__(&nv_rs_modeset_query_connector_static_data) query =
            dynamic ? nv_rs_modeset_query_connector_dynamic_data : nv_rs_modeset_query_connector_static_data;
        p.size = dynamic ? 20 : 44;
        memset(buf, 0xa5, sizeof(buf));
        memcpy(buf, handles, sizeof(handles));
        assert(query(file, &p) == expected);
        assert(memcmp(buf, handles, sizeof(handles)) == 0 && buf[p.size / 4] == 0xa5a5a5a5);
        if (!expected) {
            assert(buf[3] == (dynamic ? 1u : file->dev.conns[connector - 1].dpy_id));
        } else {
            for (u32 j = 3; j < p.size / 4; j++) assert(buf[j] == 0);
        }
        /* Wrong sizes fail before nvKmsIoctl has a reply to copy. */
        u32 saved[12];
        memset(buf + 3, 0xa5, sizeof(buf) - sizeof(handles));
        memcpy(saved, buf, sizeof(buf));
        p.size--;
        assert(query(file, &p) == -EPERM);
        assert(memcmp(buf, saved, sizeof(buf)) == 0);
    }
}

static void check_reply_layout(struct nv_rs_modeset_file *file, u32 abi) {
    const struct reply_layout *l = abi != NV_RS_KMS_CLIENT_580 ? &layout_615 : &layout_580;
    static u8 buf[0x818 + 0x8918];
    u8 *reply = buf + 0x818, *edid = buf + 22;
    struct nv_rs_kms_ioctl_params p = {(uintptr_t)buf, 0x818 + l->size};
    u16 size;
    u32 pclk;

    memset(buf, 0, sizeof(buf));
    file->abi = abi;
    buf[0] = 1; buf[4] = 1; buf[8] = 1; buf[14] = 1; buf[20] = 128;
    memset(edid + 1, 0xff, 6); edid[21] = 60; edid[22] = 34;
    for (u32 j = 0; j < 127; j++) edid[127] -= edid[j];
    memset(reply, 0xaa, l->size);
    assert(nv_rs_modeset_query_dpy_dynamic_data(file, &p) == 0);
    memcpy(&pclk, reply + 0x80, sizeof(pclk));
    assert(pclk != 0 && reply[0x84] == 1 && reply[0x85] == 0 && reply[0x86] == 34 && reply[0x87] == 60);
    memcpy(&size, reply + l->edid_size, sizeof(size));
    assert(size == 128 && reply[l->edid_valid] == 1);
    assert(abi == NV_RS_KMS_CLIENT_580 || reply[l->edid_native_did] == 0);
    assert(memcmp(reply + l->edid_buffer, edid, 128) == 0);
    /* every other field after physicalDimensions is reported as 0 */
    for (u32 j = 0x88; j < l->size; j++)
        assert((j >= l->edid_size && j < l->edid_buffer + 128) || reply[j] == 0);
    p.size = 0x818 + (abi != NV_RS_KMS_CLIENT_580 ? layout_580.size : layout_615.size);
    assert(nv_rs_modeset_query_dpy_dynamic_data(file, &p) == -EINVAL);
    file->abi = NV_RS_KMS_CLIENT_580;
}

/* Every release has a dispHandle word at +4. Stock 620 goes straight from
 * deviceHandle to dpyId in these handlers. */
static void check_dpy_lookup(struct nv_rs_modeset_file *file, u32 abi,
                             u32 device, u32 disp, u32 dpy,
                             int expected, int val_expected) {
    static u8 buf[37168];
    const u32 handles[] = {device, disp, dpy};
    struct nv_rs_kms_ioctl_params p = {(uintptr_t)buf, abi != NV_RS_KMS_CLIENT_580 ? 37168 : 37160};
    file->abi = abi;
    memset(buf, 0, sizeof(buf));
    memcpy(buf, handles, sizeof(handles));
    edid_dpy = 0;
    assert(nv_rs_modeset_query_dpy_dynamic_data(file, &p) == expected);
    assert(edid_dpy == (expected == 0 ? (dpy & -dpy) : 0));
    assert(kms_refs == 0);

    p.size = abi != NV_RS_KMS_CLIENT_580 ? 736 : 720;
    edid_dpy = 0;
    assert(nv_rs_modeset_validate_mode_index(file, &p) == val_expected);
    assert(edid_dpy == (expected == 0 ? (dpy & -dpy) : 0));
    /* Only a known display with no more modes returns a successful end. */
    assert(buf[p.size - 512] == (expected == 0));
    assert(kms_refs == 0);
}

int main(void) {
    struct nv_rs_modeset_file file = { .dev = { .num_disps = 1, .num_conns = 8, .kms_dev = &mock_kms } };
    const u32 types[] = {NV_RS_KMS_CONN_HDMI, NV_RS_KMS_CONN_DP, NV_RS_KMS_CONN_DP, NV_RS_KMS_CONN_VGA,
                         NV_RS_KMS_CONN_EDP, NV_RS_KMS_CONN_DP, NV_RS_KMS_CONN_DVI, NV_RS_KMS_CONN_HDMI};
    /* As stock nvkms: one connector per display ID, numbered in display-ID order. Display IDs
     * 1 and 5 share DP++ port 9: 1 drives DP and 5 drives TMDS, so 5 is DP-3 with a TMDS
     * signal and isDP 0. Display ID 2 has no OR info and falls back to its class. */
    const u32 legacy[] = {0, 1, 2, 0, 3, 4, 5, 6}, index[] = {0, 0, 1, 0, 2, 3, 0, 1};
    const u32 physical[] = {2, 9, U32_MAX, 8, 10, 9, 12, 9};
    const u32 location[] = {2, 9, U32_MAX, 8, 10, 9, 12, 9};
    const u32 or_type[] = {2, 2, 0, 1, 2, 2, 2, 2}, or_proto[] = {1, 8, U32_MAX, 0, 9, 1, 1, 1};
    const u32 signal[] = {2, 3, 3, 0, 3, 2, 2, 2}, is_dp[] = {0, 1, 1, 0, 1, 0, 0, 0};
    const char *names[] = {"HDMI-0", "DP-0", "DP-1", "VGA-0", "DP-2", "DP-3", "DVI-D-0", "HDMI-1"};
    for (u32 i = 0; i < 8; i++) {
        struct nv_rs_kms_connector_info *ci = &file.dev.conns[i];
        ci->dpy_id = 1u << i; ci->physical_index = physical[i]; ci->type = types[i]; ci->connected = 1;
        ci->physical_location = location[i]; ci->or_type = or_type[i]; ci->or_protocol = or_proto[i];
    }
    for (u32 i = 0; i < 8; i++) {
        u32 static_buf[11] = {1, 1, i + 1};
        struct nv_rs_kms_ioctl_params s = {(uintptr_t)static_buf, sizeof(static_buf)};
        u8 dynamic_buf[37160] = {0}, *edid = dynamic_buf + 22;
        struct nv_rs_kms_ioctl_params d = {(uintptr_t)dynamic_buf, sizeof(dynamic_buf)};
        const char *name = (char *)dynamic_buf + 0x818;
        dynamic_buf[0] = 1; dynamic_buf[4] = 1; dynamic_buf[8] = 1u << i;
        assert(nv_rs_modeset_query_dpy_dynamic_data(&file, &d) == 0);
        assert(strcmp(name, names[i]) == 0);
        assert(nv_rs_modeset_query_connector_static_data(&file, &s) == 0);
        assert(static_buf[5] == legacy[i] && static_buf[7] == index[i] && static_buf[9] == (physical[i] == U32_MAX ? i : physical[i]));
        assert(static_buf[8] == signal[i] && ((u8 *)static_buf)[16] == is_dp[i]);
        assert(((u8 *)static_buf)[17] == 0 && ((u8 *)static_buf)[18] == 1);
        assert(static_buf[10] == (location[i] == U32_MAX ? 0 : location[i]));
        dynamic_buf[14] = 1; dynamic_buf[20] = 128;
        memset(edid + 1, 0xff, 6); edid[57] = 0xfc;
        memcpy(edid + 59, "ABCDEFGHIJKLM", 13);
        for (u32 j = 0; j < 127; j++) edid[127] -= edid[j];
        assert(nv_rs_modeset_query_dpy_dynamic_data(&file, &d) == 0);
        char expected[32];
        snprintf(expected, sizeof(expected), "ABCDEFGHIJKLM (%s)", names[i]);
        assert(strcmp(name, expected) == 0);
        assert(kms_refs == 0);
    }
    for (u32 abi = NV_RS_KMS_CLIENT_580; abi <= NV_RS_KMS_CLIENT_620; abi++) {
        const int without_disp = abi == NV_RS_KMS_CLIENT_620 ? 0 : -EINVAL;
        const int without_disp_eperm = abi == NV_RS_KMS_CLIENT_620 ? 0 : -EPERM;
        file.abi = abi;
        check_connector_lookup(&file, 1, 1, 8, 0);
        check_connector_lookup(&file, 1, 0, 2, without_disp_eperm);
        check_connector_lookup(&file, 1, U32_MAX, 8, without_disp_eperm);
        check_connector_lookup(&file, 1, 1, 0, -EPERM);
        check_connector_lookup(&file, 1, 1, 9, -EPERM);
        check_connector_lookup(&file, 2, 1, 1, -EPERM);
        file.dev.num_disps = 0;
        check_connector_lookup(&file, 1, 1, 1, -EPERM);
        file.dev.num_disps = 1;
        check_reply_layout(&file, abi);
        check_dpy_lookup(&file, abi, 1, 1, 128, 0, 0);
        check_dpy_lookup(&file, abi, 1, 0, 128, without_disp, without_disp);
        check_dpy_lookup(&file, abi, 1, U32_MAX, 1, without_disp, without_disp_eperm);
        check_dpy_lookup(&file, abi, 1, 1, 256, -EINVAL, -EPERM);
        /* nvGetDpyEvoFromDispEvo selects the first matching display. */
        check_dpy_lookup(&file, abi, 1, 1, 3, 0, 0);
        check_dpy_lookup(&file, abi, 1, 1, 256 | 128, 0, 0);
        check_dpy_lookup(&file, abi, 2, 1, 1, -EINVAL, -EPERM);
        retiring = true;
        check_dpy_lookup(&file, abi, 1, 1, 1, -EINVAL, -EPERM);
        retiring = false;
    }
}
'''


class ConnectorNamesTests(unittest.TestCase):
    def test_connector_ordinal_and_display_name(self):
        abi = (ROOT / "nv_rs_kms_abi.h").read_text()
        start = abi.index("enum nv_rs_kms_connector_type {")
        end = abi.index("};", abi.index("struct nv_rs_kms_connector_info {", start)) + 2
        code = (ROOT / "nvidia_rs_modeset.c").read_text()
        static_query = code.index("static long nv_rs_modeset_query_connector_static_data(")
        helper = code.find("struct nv_rs_connector_class {")
        dynamic_connector = code.index("static long nv_rs_modeset_query_connector_dynamic_data(")
        dynamic_query = code.index("static long nv_rs_modeset_query_dpy_dynamic_data(")
        lookup = code.index("static int nv_rs_modeset_dpy_index_locked(")
        releases = "\n".join(
            line for line in code.splitlines()
            if line.startswith(("#define NV_RS_KMS_CLIENT_", "#define NV_RS_OR_TYPE_", "#define NV_RS_OR_PROTO_"))
        )
        since_615 = code.index("static bool nv_rs_kms_client_since_615(")
        client_disp = code.index("static u32 nv_rs_kms_client_disp(")
        modes = code.index("struct nv_rs_nvkms_mode_timing {")
        get_dpy = code.index("static struct nv_rs_kms_device *nv_rs_modeset_get_dpy(")
        val_ctx = code.index("struct nv_rs_modeset_validate_ctx {")
        copy_reply = code.index("static long nv_rs_modeset_copy_validate_reply(")
        val_begin = code.index("static long nv_rs_modeset_validate_begin(")
        val_alloc = code.index("static int nv_rs_modeset_validate_alloc_info(")
        val_finish = code.index("static long nv_rs_modeset_validate_finish(")
        index_query = code.index("static long nv_rs_modeset_validate_mode_index(")
        parts = [MOCK, abi[start:end], releases, FIXTURE, code[helper:static_query],
                 code[since_615:code.index("\n}", since_615) + 2],
                 code[client_disp:code.index("\n}", client_disp) + 2],
                 discovery_helpers(code),
                 code[dynamic_connector:code.index("\n}", dynamic_connector) + 2],
                 code[lookup:code.index("\n}", lookup) + 2],
                 code[modes:code.index("\n};", modes) + 3],
                 code[get_dpy:code.index("\n}", get_dpy) + 2],
                 code[val_ctx:code.index("\n};", val_ctx) + 3],
                 code[copy_reply:code.index("\n}", copy_reply) + 2],
                 code[val_begin:code.index("\n}", val_begin) + 2],
                 code[val_alloc:code.index("\n}", val_alloc) + 2],
                 code[val_finish:code.index("\n}", val_finish) + 2],
                 code[index_query:code.index("\n}", index_query) + 2],
                 code[static_query:code.index("\n}", static_query) + 2],
                 code[dynamic_query:code.index("\n}", dynamic_query) + 2], CASES]
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "probe"
            subprocess.run([*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", f"-I{ROOT}", "-x", "c", "-", "-o", str(probe)],
                           input="\n".join(parts), text=True, check=True, timeout=60)
            run_probe(probe, "connector_ordinal_and_display_name", cwd=tmp)


if __name__ == "__main__":
    unittest.main()
