"""Static guard: the native modeset ioctls copy from and to user memory before they take a KMS reference.

The GPU's removal waits for every reference of the KMS device. A user copy made while one is held can wait on a
page fault that never resolves, and the removal then waits with it. The ioctls that copy something besides
their request header (the EDID override of the dynamic display query, the zero reply of NOTIFY_VBLANK, the
per-head headers of FLIP, and the ENABLE_VBLANK_SEM_CONTROL handle) must therefore do that copy before
nv_rs_modeset_get_device_info() or kms_dev_get(), or after they dropped the reference. ENABLE also drops
nv_rs_modeset_owner_lock and f->lock around that copy.
"""

from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
if str(ROOT / "tests/vm") not in sys.path:
    sys.path.insert(0, str(ROOT / "tests/vm"))
from cc_helper import cc_cmd, run_probe  # noqa: E402

MODESET_SOURCE = ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"


def function_body(source: str, signature: str) -> str:
    start = source.index(signature)
    return source[start : source.index("\n}\n", start) + 3]


def strip_c_comments(source: str) -> str:
    """Drops /* */ and // comments (the checks look at code only); string literals here hold no comment markers."""
    return re.sub(r"/\*.*?\*/|//[^\n]*", "", source, flags=re.S)


class UserCopyBeforeKmsRefTests(unittest.TestCase):
    def setUp(self) -> None:
        self.source = strip_c_comments(MODESET_SOURCE.read_text(encoding="utf-8"))

    def test_notify_vblank_writes_its_reply_before_the_reference(self) -> None:
        body = function_body(self.source, "static long nv_rs_modeset_notify_vblank(")
        reply = body.index("copy_to_user((u8 __user *)(uintptr_t)p->address + 16u, &zero")
        self.assertLess(reply, body.index("nv_rs_modeset_get_device_info("))
        # the waiter is published only after the reply was written
        self.assertLess(reply, body.index("list_add_tail(&waiter->link"))
        self.assertEqual(body.count("copy_to_user("), 1)

    def test_flip_reads_the_head_headers_before_the_reference(self) -> None:
        body = function_body(self.source, "static long nv_rs_modeset_flip(")
        headers = body.index("nv_rs_modeset_read_flip_heads(")
        self.assertLess(headers, body.index("nv_rs_modeset_get_device_info("))

    def test_set_mode_and_flip_compare_the_size_before_they_read(self) -> None:
        for name in ("set_mode", "flip"):
            body = function_body(self.source, f"static long nv_rs_modeset_{name}(")
            size = body.index(f"p->size != nv_rs_nvkms_param_size(NV_RS_KMS_CMD_{name.upper()}, abi)")
            self.assertLess(size, body.index("copy_from_user("), name)

    def test_flip_validates_all_heads_on_one_snapshot(self) -> None:
        body = "\n".join(function_body(self.source, start) for start in (
            "static int nv_rs_modeset_read_flip_heads(", "static long nv_rs_modeset_flip("))
        preamble = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define __user
#define NV_RS_KMS_MAX_HEADS 4
#define GFP_KERNEL 0
#define READ_ONCE(x) (x)
#define NV_RS_KMS_CLIENT_620 2u
#define NV_RS_KMS_CMD_FLIP 15u
#define nv_rs_nvkms_param_size(cmd, abi) ((void)(abi), (cmd) == NV_RS_KMS_CMD_FLIP ? 3112u : 0u)
struct nv_rs_modeset_file { int lock; u32 abi; };
struct nv_rs_kms_ioctl_params { u64 address; u32 size; };
struct nv_rs_kms_device_slot { u32 rm_device_id; };
struct nv_rs_kms_device { bool disp_bar0, hw_channels_ready; struct { bool cpu_va; } core_pb; };
static struct nv_rs_kms_device_slot slot;
static struct nv_rs_kms_device kms = {true, true, {true}};
static int refs, gets, locks, allocated, fail_alloc, copies;
#define UNREADABLE ((const void *)8)
static size_t readable;
static u32 records[4][4488 / 4];
#define mutex_lock(p) (++locks)
#define mutex_unlock(p) (--locks)
#define nv_rs_modeset_find_device_locked(f, h) (&slot)
#define nv_rs_modeset_is_owner_locked(f, dev) true
#define nv_rs_nvkms_perm_has(...) false
#define nv_rs_nvkms_validate_flip(...) ((int)sizeof(records[0]))
#define nv_rs_modeset_get_device_info(f, h, id, n, heads, dev) \
    (++gets, ++refs, *(heads) = 3, *(dev) = &kms, true)
#define kms_close_device(dev) (--refs)
#define kvzalloc(n, flags) (fail_alloc ? NULL : (++allocated, calloc(1, n)))
#define kvfree(ptr) do { --allocated; free(ptr); } while (0)
static int copy_from_user(void *dst, const void *src, size_t size)
{
    assert(!refs && !locks);
    ++copies;
    if (src == UNREADABLE || (src == records && size > readable))
        return 1;
    memcpy(dst, src, size);
    return 0;
}
"""
        cases = r"""
static void check(u32 count, int commit, int expected)
{
    /* NvKmsFlipRequest, 580.178.04: pFlipHead at +8, count at +16. */
    struct { u32 device, pad; u64 ptr; u32 count; u8 commit; u8 reserved[3]; } req =
        {1, 0, (uintptr_t)records, count, commit, {0}};
    struct nv_rs_kms_ioctl_params params = { (uintptr_t)&req, 3112 };
    struct nv_rs_modeset_file f = {0};
    assert(nv_rs_modeset_flip(&f, &params) == expected);
    assert(!refs && !locks && !allocated);
}
int main(void)
{
    readable = sizeof(records);
    records[0][1] = 2;
    records[1][1] = 0;
    records[2][1] = 1;
    check(1, 0, 0);
    check(3, 0, 0);
    check(3, 1, -ENODEV);
    records[2][1] = 2;
    check(3, 0, -EINVAL);
    check(3, 1, -EINVAL);
    records[2][1] = 3;
    check(3, 0, -EINVAL);
    records[2][1] = UINT32_MAX;
    check(3, 0, -EINVAL);
    records[2][1] = 1;
    records[1][0] = 1;
    check(3, 0, -EINVAL);
    records[1][0] = 0;
    gets = 0;
    readable = sizeof(records[0]) * 3 - 1;
    check(3, 0, -EFAULT);
    fail_alloc = 1;
    check(1, 0, -ENOMEM);
    assert(!gets);
    /* the size is compared before the request is read: a wrong one is -EINVAL even where nothing is readable */
    {
        static const u32 sizes[] = { 0, 12, 24, 32, 3104, 3111, 3113 };
        struct nv_rs_modeset_file f = {0};
        struct nv_rs_kms_ioctl_params params = { (uintptr_t)UNREADABLE, 3112 };
        assert(nv_rs_modeset_flip(&f, &params) == -EFAULT);
        copies = 0;
        for (size_t i = 0; i < sizeof(sizes) / sizeof(sizes[0]); i++) {
            params.size = sizes[i];
            assert(nv_rs_modeset_flip(&f, &params) == -EINVAL);
        }
        assert(!copies);
    }
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "flip"
            subprocess.run([*cc_cmd(), "-Wall", "-Werror", "-x", "c", "-", "-o", str(probe)],
                           input=preamble + body + cases, text=True, check=True)
            run_probe(probe, "nvkms_flip_heads", cwd=tmp)

    def test_enable_vblank_sem_copies_the_handle_outside_the_modeset_locks(self) -> None:
        body = function_body(self.source, "static long nv_rs_modeset_enable_vblank_sem_control(")
        copy = body.index("copy_to_user((u8 __user *)(uintptr_t)p->address + 24u, &handle")
        drop_file = body.rindex("mutex_unlock(&f->lock);", 0, copy)
        drop_owner = body.rindex("mutex_unlock(&nv_rs_modeset_owner_lock);", 0, copy)
        get_info = body.index("nv_rs_modeset_get_device_info(")
        relock_owner = body.index("mutex_lock(&nv_rs_modeset_owner_lock);", get_info)
        relock_file = body.index("mutex_lock(&f->lock);", get_info)
        publish = body.index("list_add(&s->dev_link")
        self.assertLess(drop_file, copy)
        self.assertLess(drop_owner, copy)
        self.assertLess(copy, get_info)
        self.assertLess(get_info, relock_owner)
        self.assertLess(relock_owner, relock_file)
        self.assertLess(relock_file, publish)
        self.assertEqual(body.count("copy_to_user("), 1)
        self.assertEqual(body.count("kms_dev_get("), 0)

    def test_dynamic_query_drops_the_reference_before_the_edid_override(self) -> None:
        body = function_body(self.source, "static long nv_rs_modeset_query_dpy_dynamic_data(")
        get = body.index("kms_dev_get(")
        override = body.index("(const u8 __user *)(uintptr_t)p->address + 22u")
        drop = body.index("if (kms_dev && (!connected || ignore_edid || override_edid)) {")
        self.assertLess(get, drop)
        # the guarded block does exactly this, unconditionally: release the reference, then forget it; and it ends
        # before the override copy
        open_brace = body.index("{", drop)
        block_end = body.index("\n\t}\n", drop)
        statements = " ".join(body[open_brace + 1 : block_end].split())
        self.assertEqual(statements, "kms_close_device(kms_dev); kms_dev = NULL;")
        self.assertLess(block_end, override)


if __name__ == "__main__":
    unittest.main()
