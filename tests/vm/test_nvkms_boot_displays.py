"""Exercise QUERY_DISP's firmware boot mask across mocked connector snapshots."""

import ctypes
import errno
from pathlib import Path
import subprocess
import tempfile
import unittest

if __package__:
    from .cc_helper import cc_cmd
else:
    from cc_helper import cc_cmd

SOURCE = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"

MOCK = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
typedef uint32_t u32;
typedef uint8_t u8;
#define __user
#define READ_ONCE(x) (x)
#define NV_RS_KMS_MAX_CONNECTORS 16
#define GFP_KERNEL 0
#define NV_KMS_H_DISP_COMMON 0x73
#define kcalloc(count, size, flags) calloc(count, size)
#define kfree free
#define mutex_lock(p) ((void)(p))
#define mutex_unlock(p) ((void)(p))
#define strscpy(out, s, size) snprintf(out, size, "%s", s)
#include <stdio.h>
struct nv_rs_kms_device { u32 boot_display_mask; };
struct nv_rs_kms_connector_info { u32 dpy_id; bool connected; };
struct nv_rs_kms_device_slot { u32 num_disps, num_conns; bool conns_valid;
    struct nv_rs_kms_device *kms_dev; struct nv_rs_kms_connector_info conns[16]; };
struct nv_rs_modeset_file { int lock; u32 abi; struct nv_rs_kms_device_slot slot; };
struct nv_rs_kms_ioctl_params { uintptr_t address; u32 size; };
static u32 current_connections, boot_mask, rm_status, probes;
static u32 fail_copy_size, queries;
static bool refuse_ref, empty_inventory;
static int copy_to_user(void *dst, const void *src, size_t n) {
    if (n == fail_copy_size) return 1;
    memcpy(dst, src, n);
    return 0;
}
#define copy_from_user copy_to_user
#define kms_dev_get(d) (refuse_ref ? NULL : (d))
#define kms_close_device(d) ((void)(d))
/* Mock the one-based handle check in validate_query_disp after client ABI translation. */
#define nv_rs_nvkms_validate_query_disp(addr, size, exists, disp, count) \
    ((exists) && (disp) && (disp) <= (count) ? 0 : -EINVAL)
static struct nv_rs_kms_device_slot *nv_rs_modeset_find_device_locked(struct nv_rs_modeset_file *f, u32 h) {
    return h == 1 ? &f->slot : NULL;
}
static int kms_query_connectors(struct nv_rs_kms_device *dev, struct nv_rs_kms_connector_info *out,
                                u32 n, u32 *count) {
    (void)dev;
    queries++;
    if (empty_inventory) {
        *count = 0;
        return 0;
    }
    assert(n >= 3);
    for (u32 i = 0; i < 3; i++)
        out[i] = (struct nv_rs_kms_connector_info){1U << i, !!(current_connections & (1U << i))};
    *count = 3;
    return 0;
}
static u32 kms_rm_control(u32 client, u32 object, u32 cmd, void *data, u32 len) {
    u32 *p = data;
    assert(client == 1 && object == NV_KMS_H_DISP_COMMON && cmd == 0x73011e && len == 8);
    assert(p[0] == 0 && p[1] == 0);
    probes++;
    p[1] = boot_mask;
    return rm_status;
}
"""


def function(source, prefix):
    start = source.index(prefix)
    return source[start:source.index("\n}\n", start) + 2]  # not the "\n} while (0)" of a macro in the body


def discovery_helpers(source):
    prefixes = ("static bool nv_rs_modeset_discovery_request(", "static long nv_rs_modeset_discovery_reply(")
    return "\n".join(function(source, prefix) for prefix in prefixes if prefix in source)


class BootDisplaysTests(unittest.TestCase):
    def test_disconnect_and_hotplug_do_not_redefine_boot_outputs(self):
        source = SOURCE.read_text()
        init = function(source, "static void kms_init_rm_display_session(")
        selected = "\n".join(line for line in init.splitlines() if "kms_get_boot_displays(" in line)
        self.assertIn("kms_get_boot_displays(", selected)
        prefix = "static u32 kms_get_boot_displays("
        helper = function(source, prefix) if prefix in source else ""
        define = "\n".join(line for line in source.splitlines() if line.startswith(
            "#define NV0073_CMD_SYSTEM_GET_BOOT_DISPLAYS"))
        clients = "\n".join(line for line in source.splitlines() if line.startswith("#define NV_RS_KMS_CLIENT_"))
        query = "\n".join((clients, function(source, "static u32 nv_rs_kms_client_abi("),
                           function(source, "static u32 nv_rs_kms_client_disp("), discovery_helpers(source),
                           function(source, "static long nv_rs_modeset_query_disp(")))
        wrapper = r"""
u32 run(u32 mask, u32 status, u32 connected) {
    u32 req[43] = {1, 1};
    struct nv_rs_kms_ioctl_params p = {(uintptr_t)req, sizeof(req)};
    struct nv_rs_kms_device device = {0}, *dev = &device;
    struct nv_rs_modeset_file file = {.slot = {.num_disps = 1, .kms_dev = dev}};
    u32 h_client = 1;
    (void)h_client;
    boot_mask = mask; rm_status = status; probes = 0;
""" + selected + r"""
    current_connections = 7;
    assert(nv_rs_modeset_query_disp(&file, &p) == 0);
    assert(req[2] == 7 && req[6] == 3);
    current_connections = connected;
    assert(nv_rs_modeset_query_disp(&file, &p) == 0);
    assert(req[2] == 7 && req[6] == 3);
    return req[3];
}
u32 num_probes(void) { return probes; }
int discover(const char *version, u32 *buf, u32 num_disps, u32 fault_size,
             bool removing, bool empty) {
    struct nv_rs_kms_ioctl_params p = {(uintptr_t)buf, 172};
    struct nv_rs_kms_device dev = {.boot_display_mask = 2};
    struct nv_rs_modeset_file file = {.abi = nv_rs_kms_client_abi(version),
                                      .slot = {.num_disps = num_disps, .kms_dev = &dev}};
    queries = 0;
    refuse_ref = removing;
    empty_inventory = empty;
    fail_copy_size = fault_size;
    int rc = nv_rs_modeset_query_disp(&file, &p);
    refuse_ref = empty_inventory = false;
    fail_copy_size = 0;
    if (removing)
        assert(queries == 0);
    if (empty && !removing)
        assert(queries == 1);
    return rc;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            lib = Path(tmp) / "query.so"
            subprocess.run([*cc_cmd(), "-shared", "-fPIC", "-Wall", "-Werror",
                            "-Wno-unused-but-set-variable", "-Wno-unused-function", "-x", "c",
                            "-", "-o", str(lib)], input="\n".join((MOCK, define, helper, query, wrapper)),
                           text=True, check=True)
            test = ctypes.CDLL(str(lib))
            test.discover.argtypes = [ctypes.c_char_p, ctypes.POINTER(ctypes.c_uint32),
                                      ctypes.c_uint32, ctypes.c_uint32,
                                      ctypes.c_bool, ctypes.c_bool]
            cases = ((1, 1, 1), (1, 0, 1), (1, 2, 1), (1, 0xffffffff, 1), (2, 1, 1), (1, 1, 0))
            untouched = [0xa5a5a5a5] * 41
            for version, needs_disp in ((b"580.178.04", True), (b"615.71.09", True),
                                        (b"620.85.02", False), (b"621.73.03", False)):
                for device, disp, count in cases:
                    with self.subTest(version=version, device=device, disp=disp, count=count):
                        buf = (ctypes.c_uint32 * 43)(device, disp, *untouched)
                        ok = device == 1 and count == 1 and (disp == 1 or not needs_disp)
                        self.assertEqual(test.discover(version, buf, count, 0, False, False),
                                         0 if ok else -errno.EPERM)
                        self.assertEqual(buf[:2], [device, disp])
                        if ok:
                            self.assertEqual(buf[2:10], [7, 2, 0, 0, 3, 1, 2, 3])
                        else:
                            self.assertEqual(buf[2:], [0] * 41)
                for disp in ((1,) if needs_disp else (0, 1, 0xffffffff)):
                    with self.subTest(version=version, disp=disp, removing=True):
                        buf = (ctypes.c_uint32 * 43)(1, disp, *untouched)
                        rc = test.discover(version, buf, 1, 0, True, False)
                        self.assertEqual(rc, -errno.EPERM)
                        self.assertEqual(buf[:], [1, disp] + [0] * 41)
                    with self.subTest(version=version, disp=disp, empty=True):
                        buf = (ctypes.c_uint32 * 43)(1, disp, *untouched)
                        self.assertEqual(test.discover(version, buf, 1, 0, False, True), 0)
                        self.assertEqual(buf[:7], [1, disp, 0, 2, 0, 0, 0])
                for fault_size in (8, 164):  # Request read or reply write.
                    with self.subTest(version=version, fault_size=fault_size):
                        buf = (ctypes.c_uint32 * 43)(1, 1, *untouched)
                        self.assertEqual(test.discover(version, buf, 1, fault_size, False, False),
                                         -errno.EPERM)
                        self.assertEqual(buf[:], [1, 1, *untouched])
            for mask, status in [(0, 0), (2, 0), (5, 0), (5, 0x56)]:
                for connected in [0, 1, 2, 7]:
                    with self.subTest(mask=mask, status=status, connected=connected):
                        self.assertEqual(test.run(mask, status, connected), 0 if status else mask)
                        self.assertEqual(test.num_probes(), 1)


if __name__ == "__main__":
    unittest.main()
