"""Exercise R580 SET_MODE target validation and reply copy with the real ioctl handler."""

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
if str(ROOT / "tests/vm") not in sys.path:
    sys.path.insert(0, str(ROOT / "tests/vm"))
from cc_helper import cc_cmd, run_probe  # noqa: E402


def handler():
    src = (ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c").read_text()
    start = src.index("static long nv_rs_modeset_set_mode(")
    helper = src.rfind("struct nv_rs_kms_set_mode_targets {", 0, start)
    return src[helper if helper >= 0 else start:src.index("\n}", start) + 2]


MOCK = r"""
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
#define GFP_KERNEL 0
#define GFP_KERNEL_ACCOUNT 1
#define NV_RS_KMS_MAX_HEADS 4
#define NV_RS_KMS_MAX_CONNECTORS 16
struct nv_rs_kms_ioctl_params { u64 address; u32 size; };
#define READ_ONCE(v) (v)
#define NV_RS_KMS_CLIENT_580 0u
#define NV_RS_KMS_CMD_SET_MODE 9u
static const u32 sizes[] = {171936, 187808, 190880};
#define nv_rs_nvkms_param_size(cmd, abi) (sizes[abi])
struct nv_rs_modeset_file { int lock; u32 abi; };
struct nv_rs_kms_device { bool disp_bar0, hw_channels_ready; struct { bool cpu_va; } core_pb; };
struct nv_rs_kms_device_slot {
    u32 rm_device_id, num_disps, num_heads, num_conns;
    bool conns_valid;
    struct { u32 dpy_id; } conns[16];
    struct nv_rs_kms_device *kms_dev;
};
static struct nv_rs_kms_device hw = { true, true, {true} };
static struct nv_rs_kms_device_slot slot = {
    .num_disps = 1, .num_heads = 2, .num_conns = 2, .conns_valid = true,
    .conns = { {1}, {4} }, .kms_dev = &hw
};
static int nv_rs_modeset_owner_lock, nv_rs_kms_lock, locks, refs, allocations;
static bool owner = true, removed, fail_alloc, fail_write;
static bool revoke, fail_header, drop_slot, gone;
static int fail_read, copied;
static u32 grants;
static int attempts;
static u32 allowed[8][4];
static inline __attribute__((unused)) u8 nv_rs_nvkms_perm_has_head(
    u64 file, u32 rm, u32 sd, u32 head, u32 dpys, u8 layers)
{
    assert(file && rm == slot.rm_device_id && locks == 2 && !refs);
    assert(sd < 8 && head < 4 && !layers && grants == 2 && !owner);
    return (allowed[sd][head] & dpys) != 0;
}
static void mutex_lock(int *m) { assert(!*m); *m = 1; locks++; }
static void mutex_unlock(int *m) { assert(*m); *m = 0; locks--; }
#define nv_rs_nvkms_validate_set_mode(a, s, abi, h, m) ((h) && (m) ? 0 : -EINVAL)
#define nv_rs_modeset_find_device_locked(f, h) ((h) == 1 && !gone ? &slot : NULL)
#define nv_rs_modeset_is_owner_locked(f, dev) owner
#define nv_rs_nvkms_perm_has(f, id, type) (grants == (type))
static struct nv_rs_kms_device *kms_dev_get(struct nv_rs_kms_device *d) {
    if (removed || !d) return NULL;
    refs++;
    return d;
}
static void kms_close_device(struct nv_rs_kms_device *d) { assert(d && refs == 1); refs--; }
#define nv_rs_modeset_get_device_info(f,h,id,nd,nh,dev) \
    (*(nd) = slot.num_disps, (*(dev) = kms_dev_get(&hw)) != NULL)
static inline __attribute__((unused)) void *kvmalloc(size_t n, int flags) {
    assert(!locks && !refs && flags == GFP_KERNEL_ACCOUNT);
    assert(n <= 19504);
    attempts++;
    if (fail_alloc) return NULL;
    allocations++;
    return malloc(n);
}
static inline __attribute__((unused)) void kvfree(void *p) { if (p) allocations--; free(p); }
static u8 wire[171936];
static int reads, writes;
static int copy_from_user(void *p, const void *src, size_t n) {
    assert(!refs && !locks);
    if (!reads) {
        copied = 0;
        assert(src == wire && n == 12);
        if (fail_header) return 1;
    } else {
        if (revoke) owner = false;
        if (drop_slot) gone = true;
    }
    assert(src == wire + copied && n && copied + n <= 155992);
    if (++reads == fail_read) return 1;
    copied += n;
    memcpy(p, src, n);
    return 0;
}
static inline __attribute__((unused)) int copy_to_user(void *dst, const void *p, size_t n) {
    assert(!refs && !locks && dst == wire + 155992 && n == 15944);
    writes++;
    if (fail_write) return 1;
    memcpy(dst, p, n);
    return 0;
}
"""

CASES = r"""
static void put(u32 off, u32 v) { memcpy(wire + off, &v, 4); }
static u32 status(u32 off) { u32 v; memcpy(&v, wire + 155992 + off, 4); return v; }
static long submit_abi(u32 abi, u32 size) {
    struct nv_rs_modeset_file f = { .abi = abi };
    struct nv_rs_kms_ioctl_params p = { (uintptr_t)wire, size };
    memset(wire + 155992, 0xa5, 15944);
    reads = writes = attempts = 0;
    long rc = nv_rs_modeset_set_mode(&f, &p);
    assert(!refs && !locks && !allocations && reads <= 9 && writes <= 1 && attempts <= 1);
    if (reads == 9 && !fail_read) assert(copied == 155992);
    if (abi) assert(!writes && !attempts && reads <= 1);
    return rc;
}
static long submit(void) { return submit_abi(0, sizeof(wire)); }
int main(void) {
    put(0, 1); put(8, 1);
    /* Invalid or unauthorized headers must not trigger a body copy or allocation. */
    fail_alloc = true;
    owner = false;
    assert(submit() == -EPERM && !attempts && reads == 1 && !writes);
    owner = true;
    put(0, 2);
    assert(submit() == -EINVAL && !attempts && reads == 1 && !writes);
    put(0, 1);
    fail_header = true;
    assert(submit() == -EFAULT && !attempts && !writes);
    fail_header = fail_alloc = false;
    /* Dropping ownership while the body is copied invalidates the first check. */
    revoke = true;
    assert(submit() == -EPERM && attempts == 1 && reads == 9 && !writes);
    revoke = false;
    owner = true; drop_slot = true;
    assert(submit() == -EINVAL && reads == 9 && !writes);
    drop_slot = gone = owner = false;
    grants = 2;
    put(16, 3); put(24, 5);
    allowed[0][0] = 1;
    /* A dry run ignores per-head permissions. A commit needs every requested
     * display ID on head 0 and a nonempty grant to disable head 1. */
    assert(submit() == 0 && writes == 1);
    put(4, 1);
    assert(submit() == -EPERM && writes == 1 && status(16) == 7 && status(512) == 7);
    allowed[0][0] = 5; allowed[0][1] = 4;
    assert(submit() == -ENODEV && !writes); /* no hardware commits */
    put(24, 8);
    assert(submit() == -EPERM && writes == 1 && status(16) == 7 && !status(512));
    grants = 3; /* SUB_OWNER has all display IDs, so invalid dpy wins */
    assert(submit() == -EPERM && writes == 1 && status(16) == 2);
    put(4, 0); put(24, 5);
    assert(submit() == 0 && writes == 1);
    grants = 0;
    owner = true;
    /* R580 Linux returns EPERM for a failed target check even with a full reply. */
    put(16, 7); /* head 2 is absent */
    put(24, 5); put(24 + 4872, 8); /* head 1 names an unreported display */
    assert(submit() == -EPERM);
    assert(writes == 1 && !status(0) && status(8) == 1 && !status(16) && status(512) == 2);
    put(16, 1);
    put(8, 0x101);
    assert(submit() == -EPERM && status(0) == 1);
    put(8, 2);
    assert(submit() == -EPERM && status(0) == 1);
    put(8, 1); put(16, 0x10);
    assert(submit() == -EPERM && !status(0) && status(8) == 1);
    put(16, 3);
    assert(submit() == -EPERM && !status(8) && status(512) == 2);
    put(16, 1);
    put(16 + 7 * 19496 + 32, 0x5aa5a55a); /* unused data must not leak into the reply */
    put(16 + 19496, 0xffffffffu); /* unrequested display and head are ignored */
    assert(submit() == 0 && reads == 9 && writes == 1);
    for (int i = 155992; i < 171936; i++) assert(!wire[i]);
    slot.conns_valid = false;
    put(24, 1);
    put(8, 0x101); /* invalid display known before the connector check */
    assert(submit() == -EPERM && writes == 1 && status(0) == 1 && !status(16));
    put(8, 3); put(16, 5); /* absent display and head after the connector check */
    assert(submit() == -EPERM && writes == 1 && status(0) == 1 && status(8) == 1);
    put(8, 1); put(16, 1);
    assert(submit() == -ENODEV && !writes);
    put(24, 0); /* disable does not need a connector */
    assert(submit() == 0);
    slot.conns_valid = true;
    put(4, 1);
    assert(submit() == -ENODEV && !writes);
    put(4, 0);
    owner = false;
    assert(submit() == -EPERM && !writes);
    owner = true; removed = true;
    assert(submit() == -ENODEV && !writes);
    /* The slot can outlive a KMS reference during removal. */
    put(8, 3); put(16, 5); put(24, 8);
    assert(submit() == -EPERM && writes == 1 && status(0) == 1 && status(8) == 1 && status(16) == 2);
    slot.conns_valid = false;
    assert(submit() == -EPERM && writes == 1 && status(0) == 1 && status(8) == 1 && !status(16));
    fail_write = true;
    assert(submit() == -EPERM && writes == 1);
    fail_write = false;
    put(8, 1); put(16, 1); put(24, 0);
    slot.conns_valid = true;
    removed = false; hw.hw_channels_ready = false;
    assert(submit() == -ENODEV && !writes);
    hw.hw_channels_ready = true; fail_alloc = true;
    assert(submit() == -EPERM && reads == 1 && !writes);
    fail_alloc = false;
    for (fail_read = 2; fail_read <= 9; fail_read++)
        assert(submit() == -EPERM && reads == fail_read && !writes);
    fail_read = 0; fail_write = true;
    assert(submit() == -EPERM && writes == 1);
    /* 615 and 620 still validate just the common header and display mask. */
    fail_write = false;
    put(16, 0x10);
    for (u32 abi = 1; abi <= 2; abi++) {
        assert(submit_abi(abi, sizeof(wire)) == -EINVAL && !reads);
        put(8, 1);
        assert(submit_abi(abi, sizes[abi]) == 0 && reads == 1);
        put(8, 3);
        assert(submit_abi(abi, sizes[abi]) == -EINVAL && reads == 1);
        removed = true;
        assert(submit_abi(abi, sizes[abi]) == -ENODEV && reads == 1);
        removed = false;
    }
    return 0;
}
"""


class SetModeTargets(unittest.TestCase):
    def test_validate_selected_targets_and_return_status(self):
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "set-mode"
            subprocess.run([*cc_cmd(), "-Wall", "-Werror", "-x", "c", "-", "-o", str(probe)],
                           input=MOCK + handler() + CASES, text=True, check=True)
            run_probe(probe, "set-mode", cwd=tmp)


if __name__ == "__main__":
    unittest.main()
