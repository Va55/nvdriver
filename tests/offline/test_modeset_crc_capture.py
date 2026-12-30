#!/usr/bin/env python3
"""Compiled-C tests of the NVKMS CRC query: kms_capture_crc32 and its waits, and who may ask.

- every wait of one query ends within the 9 s of stock's three notifier timeouts, because commit_lock is held;
- a capture left armed is remembered, and every core update clears both interlock words;
- C9+ cores take the notifier as an address (EvoSetCoreNotifierSurfaceAddressAndControlC9, 620.85.02 nvkms-evo4.c);
- QUERY_DPY_CRC32 is for the modeset owner and sub-owner (stock QueryDpyCRC32), and no lock that other files need
  is held while the display engine is waited for.
"""

import re
import subprocess
import tempfile
import unittest
from pathlib import Path

SOURCE = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"

COMMON = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
typedef uint8_t u8; typedef uint32_t u32; typedef uint64_t u64;
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define pr_warn_ratelimited(...) ((void)0)
"""

CAPTURE = r"""
#define wmb() ((void)0)
#define time_after(a, b) ((long)((b) - (a)) < 0)
#define msecs_to_jiffies(ms) ((unsigned long)(ms))
#define NV_KMS_H_SYNC_PB_CTX 0x99U
struct pb { void *cpu_va; u32 size; u64 dma_addr; };
struct nv_rs_kms_head_state {
    bool hw_active, crc_notifier_ready, crc_stop_pending;
    u32 crc_notifier_ctxdma, hw_sor_proto, hw_sor;
    struct pb crc_notifier_buf;
};
struct nv_rs_kms_device {
    void *disp_bar0; bool hw_channels_ready, notify_ready;
    struct pb core_pb, notify_pb; u32 core_put, notify_slot;
    struct nv_rs_kms_head_state heads[4];
};
static unsigned long jiffies = 1000;
static u32 notifier[4 * NVDISP_NOTIFIER_SLOTS], crc[336], room;
static u32 methods[256], values[256], pushed;
#define C9_NOTIFIER 0x1fffff000ULL /* the slots cross no 4 GiB line, but the high word is in use */
/* the engine: update n completes latency[n] ms after its kickoff; -1 is never */
static long latency[8], crc_done = 1;
static struct { unsigned long at; u32 slot; bool pending; } upd[8]; static int updates;
static bool c9;
static bool nvdisp_core_is_c9_plus(const struct nv_rs_kms_device *d) { (void)d; return c9; }
static u32 nvdisp_head_base(const struct nv_rs_kms_device *d, u32 h) { (void)d; return 0x2000U + h * 0x400U; }
static bool nvdisp_pb_make_room(void *c, struct pb *p, u32 *put, u32 n) {
    (void)c; (void)p; (void)put; room = n; pushed = 0; return true;
}
static void nvdisp_pb_push1(struct pb *p, u32 *put, u32 m, u32 v) {
    (void)p; (void)put; assert(pushed < 256U); methods[pushed] = m; values[pushed++] = v;
}
static void nvdisp_pb_kickoff(void *c, u32 put) {
    (void)c; (void)put;
    if (methods[pushed - 1U] != NVDISP_CORE_UPDATE) return;
    /* stock UpdateCoreC3: an update clears the interlocks the channel still holds */
    assert(methods[pushed - 3U] == 0x218U && values[pushed - 3U] == 0U);
    assert(methods[pushed - 2U] == 0x21cU && values[pushed - 2U] == 0U);
    assert(updates < 8);
    assert(methods[pushed - 4U] == 0x20cU && (values[pushed - 4U] >> 12) == 1U);
    upd[updates].pending = latency[updates] >= 0; upd[updates].slot = (values[pushed - 4U] >> 4) & 0xffU;
    if (c9) {
        /* clc97d.h: the control word has no offset field; target 3 is coherent system memory, bit 0 enables it */
        u64 addr = (u64)values[pushed - 6U] << 32 | (values[pushed - 5U] & ~0xfU);

        assert(methods[pushed - 6U] == 0x260U && methods[pushed - 5U] == 0x264U);
        assert((values[pushed - 5U] & 0xfU) == 0xdU && values[pushed - 4U] == 0x1000U);
        assert(addr >= C9_NOTIFIER && addr < C9_NOTIFIER + sizeof(notifier));
        upd[updates].slot = (u32)(addr - C9_NOTIFIER) / 16U;
    }
    upd[updates].at = jiffies + (unsigned long)latency[updates]; updates++;
}
static void usleep_range(unsigned long a, unsigned long b) {
    (void)b; jiffies += a / 1000U;
    for (int i = 0; i < updates; i++) if (upd[i].pending && !time_after(upd[i].at, jiffies)) {
        notifier[upd[i].slot * 4U] = 2U << 30; upd[i].pending = false; if (crc_done) crc[0] = (1U << 16) | 1U;
    }
}
"""

CAPTURE_MAIN = r"""
static struct nv_rs_kms_device dev;
static int run(bool pending, const long *l, unsigned long *took) {
    unsigned long t0 = jiffies; int rc;
    memset(&dev, 0, sizeof(dev)); memcpy(latency, l, sizeof(latency));
    updates = 0; memset(upd, 0, sizeof(upd)); memset(notifier, 0, sizeof(notifier));
    dev.disp_bar0 = &dev; dev.hw_channels_ready = dev.notify_ready = true;
    dev.core_pb.cpu_va = &dev; dev.notify_pb.cpu_va = notifier;
    dev.heads[1] = (struct nv_rs_kms_head_state){ .hw_active = true, .crc_notifier_ready = true,
        .crc_stop_pending = pending, .crc_notifier_ctxdma = 5, .crc_notifier_buf = { crc, sizeof(crc) } };
    rc = kms_capture_crc32(&dev, 1);
    *took = jiffies - t0;
    assert(pushed * 8U <= room);
    return rc;
}
int main(void) {
    unsigned long t;
    const long quick[8] = { 10, 10, 10, 10, 10, 10, 10, 10 };
    const long slow[8] = { 2900, 2900, 2900, 2900, 2900, 2900, 2900, 2900 };
    const long start_lost[8] = { 10, -1, 10, 10, 10, 10, 10, 10 };
    const long start_late[8] = { 3500, -1, -1, -1, -1, -1, -1, -1 };
    const long never[8] = { -1, -1, -1, -1, -1, -1, -1, -1 };

    assert(run(false, quick, &t) == 0 && updates == 2 && !dev.heads[1].crc_stop_pending && t < 100);
    assert(run(true, quick, &t) == 0 && updates == 3 && !dev.heads[1].crc_stop_pending);
    /* nothing completes: the start and the stop time out, and the head stays marked */
    assert(run(false, never, &t) == -ETIMEDOUT && dev.heads[1].crc_stop_pending && t <= 6010);
    assert(run(true, never, &t) == -ETIMEDOUT && updates == 1 && dev.heads[1].crc_stop_pending && t <= 3010);
    /* an old stop to retry, and a start that nobody saw complete */
    assert(run(true, start_lost, &t) == -ETIMEDOUT && updates == 3 && !dev.heads[1].crc_stop_pending);
    /* the start completes while the stop is waited for: that must not pass for the stop */
    assert(run(false, start_late, &t) == -ETIMEDOUT && updates == 2 && dev.heads[1].crc_stop_pending);
    assert(dev.notify_slot == 2U);
    /* each update just makes it: the retry of an older stop comes out of the same 9 s */
    crc_done = 0;
    assert(run(false, slow, &t) == -ETIMEDOUT && t <= 9010);
    assert(run(true, slow, &t) == -ETIMEDOUT && t <= 9010);
    assert(updates == 3 && !dev.heads[1].crc_stop_pending);

    /* C9+: the slot is in the address, a lost update moves on to the next one, and both words go back to 0 */
    c9 = true; updates = 0; jiffies = 1000;
    memset(&dev, 0, sizeof(dev)); memset(upd, 0, sizeof(upd)); memset(notifier, 0, sizeof(notifier));
    dev.notify_pb = (struct pb){ .cpu_va = notifier, .dma_addr = C9_NOTIFIER };
    latency[0] = 10; latency[1] = -1; latency[2] = 10;
    for (u32 i = 0; i < 3U; i++) {
        pushed = 0;
        assert(kms_core_update_sync(&dev, jiffies + 3000U) == (i != 1U));
        assert(upd[i].slot == (i == 2U) && dev.notify_slot == (i >= 1U));
        assert(pushed * 8U == KMS_CORE_SYNC_BYTES);
        assert(methods[6] == 0x260U && methods[7] == 0x264U && methods[8] == 0x20cU);
        assert(values[6] == 0U && values[7] == 0U && values[8] == 0U);
    }
    return 0;
}
"""

QUERY = r"""
#define __user
#define GFP_KERNEL 0
struct mutex { int locked; };
static void mutex_lock(struct mutex *m) { assert(!m->locked); m->locked = 1; }
static void mutex_unlock(struct mutex *m) { assert(m->locked); m->locked = 0; }
struct nv_rs_kms_ioctl_params { u64 address; u32 size; };
struct nv_rs_kms_device { int refs; };
struct nv_rs_kms_device_slot { u32 rm_device_id, handle; };
struct nv_rs_modeset_file { struct mutex lock; };
static struct mutex nv_rs_modeset_owner_lock;
static struct nv_rs_kms_device kms;
static struct nv_rs_kms_device_slot slot = { 3, 1 };
static bool owner, sub_owner; static int captures;
static int copy_from_user(void *d, const void *s, size_t n) { memcpy(d, s, n); return 0; }
static int copy_to_user(void *d, const void *s, size_t n) { memcpy(d, s, n); return 0; }
static int nv_rs_nvkms_validate_query_dpy_crc32(u64 a, u32 s, u32 d, u32 i, u32 h) { (void)a; (void)s; (void)d; (void)i; (void)h; return 0; }
static bool nv_rs_modeset_has_disp_head(struct nv_rs_modeset_file *f, u32 d, u32 i, u32 h) { (void)f; (void)d; (void)i; (void)h; return true; }
static struct nv_rs_kms_device_slot *nv_rs_modeset_find_device_locked(struct nv_rs_modeset_file *f, u32 h) {
    assert(f->lock.locked); return h == slot.handle ? &slot : NULL;
}
static bool nv_rs_modeset_is_owner_locked(const struct nv_rs_modeset_file *f, const struct nv_rs_kms_device_slot *d) {
    (void)f; (void)d; assert(nv_rs_modeset_owner_lock.locked); return owner;
}
static u8 nv_rs_nvkms_perm_has(u64 f, u32 id, u32 type) { (void)f; return id == 3U && type == 3U && sub_owner; }
static bool nv_rs_modeset_get_device_info(struct nv_rs_modeset_file *f, u32 h, u32 *a, u32 *b, u32 *c, struct nv_rs_kms_device **o) {
    (void)f; (void)h; (void)a; (void)b; (void)c; kms.refs++; *o = &kms; return true;
}
static void kms_close_device(struct nv_rs_kms_device *d) { d->refs--; }
static struct nv_rs_modeset_file file;
static int kms_get_crc32(struct nv_rs_kms_device *d, u32 h, u32 *c, u32 *r, u32 *o) {
    (void)d; (void)h; captures++;
    assert(!nv_rs_modeset_owner_lock.locked && !file.lock.locked); /* it waits for seconds */
    *c = 1; *r = 2; *o = 3; return 0;
}
"""

QUERY_MAIN = r"""
int main(void) {
    u32 buf[9] = { 1, 1, 0 };
    struct nv_rs_kms_ioctl_params p = { (u64)(uintptr_t)buf, 36 };

    assert(nv_rs_modeset_query_dpy_crc32(&file, &p) == -EPERM && captures == 0 && kms.refs == 0 && buf[3] == 0);
    owner = true;
    assert(nv_rs_modeset_query_dpy_crc32(&file, &p) == 0 && captures == 1 && kms.refs == 0);
    assert(buf[3] == 1 && buf[5] == 2 && buf[7] == 3);
    owner = false; sub_owner = true;
    assert(nv_rs_modeset_query_dpy_crc32(&file, &p) == 0 && captures == 2 && kms.refs == 0);
    return 0;
}
"""


def cut(source, name):
    return re.search(r"^static [^;{}]*?\b" + name + r"\([^;{}]*\)\n\{\n.*?^\}\n", source, re.M | re.S).group(0)


class CrcCapture(unittest.TestCase):
    def run_c(self, code):
        with tempfile.TemporaryDirectory() as tmp:
            src, exe = Path(tmp) / "t.c", Path(tmp) / "t"
            src.write_text(code)
            subprocess.run(["cc", "-std=gnu11", "-O1", "-Wall", "-Werror", "-Wno-unused-function", "-Wno-unused-variable",
                            "-o", str(exe), str(src)], check=True)
            subprocess.run([str(exe)], check=True, timeout=30)

    def test_waits_share_stocks_budget(self):
        source = SOURCE.read_text()
        defines = "".join(re.findall(r"^#define (?:NVDISP_|KMS_CORE_SYNC_)\w+ .*\n", source, re.M))
        self.run_c(COMMON + defines + CAPTURE + "".join(cut(source, name) for name in (
            "kms_notifier_wait", "kms_core_notifier_finished", "kms_crc_notifier_done",
            "kms_push_notifier_addr_c9", "kms_core_update_sync",
            "kms_crc_stop", "kms_capture_crc32")) + CAPTURE_MAIN)

    def test_only_an_owner_may_query(self):
        source = SOURCE.read_text()
        self.run_c(COMMON + "#include <stddef.h>\n" + QUERY
                   + "".join(cut(source, name) for name in ("nv_rs_modeset_file_is_owner", "nv_rs_modeset_query_dpy_crc32")
                             if re.search(r"\b" + name + r"\(", source)) + QUERY_MAIN)


if __name__ == "__main__":
    unittest.main()
