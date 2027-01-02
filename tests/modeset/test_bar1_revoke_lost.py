#!/usr/bin/env python3
"""A lost GPU revokes all video memory, also what has no BAR1 address yet: kms_map_bar1 must not map it later.
The other revocations have nothing to do there. Runs the driver's own kms_revoke_bar1_deadline."""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests/offline"))
from _modeset_source import extract_function  # noqa: E402

HARNESS = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
typedef uint32_t u32; typedef uint64_t u64;
struct list_head { struct list_head *next; };
struct mutex { int held; };
#define container_of(p, t, m) ((t *)((char *)(p) - offsetof(t, m)))
#define list_for_each_entry(p, h, m) \
    for (p = container_of((h)->next, __typeof__(*p), m); &p->m != (h); p = container_of(p->m.next, __typeof__(*p), m))
#define jiffies 0UL
#define time_after(a, b) ((a) > (b))
#define GFP_KERNEL 0
#define GFP_NOWAIT 0
#define __GFP_NOWARN 0
#define kzalloc(n, gfp) calloc(1, n)
#define kfree free
struct nv_rs_kms_bar1_quiesce_state { int unused; };
struct nv_rs_kms_memory {
    bool is_vidmem, bar1_zap_done, bar1_revoked, bar1_peer_suspended;
    u64 bar1_phys, bar1_cookie, bar1_revoke_pass; u32 refcount;
};
struct nv_rs_kms_mem_entry { struct list_head link; struct nv_rs_kms_memory mem; };
struct nv_rs_kms_device { struct list_head link, mem_list; u32 gpu_id, refcount; u64 bar1_revoke_epoch; };
static struct mutex nv_rs_kms_lock;
static struct list_head nv_rs_kms_devices;
static u64 kms_bar1_revoke_pass;
static void mutex_lock(struct mutex *l) { assert(!l->held); l->held = 1; }
static void mutex_unlock(struct mutex *l) { assert(l->held); l->held = 0; }
static bool kms_mutex_lock_until(struct mutex *l, unsigned long d) { (void)d; mutex_lock(l); return true; }
static void *kms_bar1_quiesce_find_locked(u32 gpu) { (void)gpu; return &nv_rs_kms_devices; }
static int kms_bar1_quiesce_update_locked(u32 gpu, bool set, bool runtime, struct nv_rs_kms_bar1_quiesce_state **spare,
                                          bool *active, bool *prev, u64 *seq)
{ (void)gpu; (void)set; (void)runtime; (void)spare; (void)active; *prev = false; *seq = 1; return 0; }
static void kms_bar1_restore_reset_dev_locked(struct nv_rs_kms_device *d) { (void)d; }
static int kms_zap_mem_bar1_revokers_until(struct nv_rs_kms_memory *m, unsigned long d, bool permanent)
{ (void)d; assert(!nv_rs_kms_lock.held); *(permanent ? &m->bar1_revoked : &m->bar1_peer_suspended) = true; return 0; }
static void kms_release_bar1_refs(struct nv_rs_kms_device *d, struct nv_rs_kms_mem_entry *e, bool limited, unsigned long end)
{ (void)limited; (void)end; d->refcount--; e->mem.refcount--; }
static bool kms_restore_bar1_until(u32 g, bool r, bool l, unsigned long d, u64 s, bool o, bool *c)
{ (void)g; (void)r; (void)l; (void)d; (void)s; (void)o; (void)c; abort(); }
static void kms_schedule_bar1_rollback(u32 g, bool r, u64 s, bool o) { (void)g; (void)r; (void)s; (void)o; abort(); }
"""

MAIN = r"""
int main(void)
{
    /* sysmem, not mapped yet, static address, dynamic window */
    struct nv_rs_kms_mem_entry e[4] = {
        { .mem = { .refcount = 1 } }, { .mem = { .refcount = 1, .is_vidmem = true } },
        { .mem = { .refcount = 1, .is_vidmem = true, .bar1_phys = 0x1000 } },
        { .mem = { .refcount = 1, .is_vidmem = true, .bar1_phys = 0x2000, .bar1_cookie = 5 } },
    };
    struct nv_rs_kms_device dev = { .gpu_id = 7, .refcount = 1 };

    nv_rs_kms_devices.next = &dev.link; dev.link.next = &nv_rs_kms_devices;
    dev.mem_list.next = &e[0].link;
    for (int i = 0; i < 4; i++) e[i].link.next = i < 3 ? &e[i + 1].link : &dev.mem_list;

    assert(kms_revoke_bar1_deadline(7, true, false, false, true, 10) == 0); /* suspend */
    for (int i = 0; i < 4; i++) assert(e[i].mem.bar1_peer_suspended == (i >= 2) && !e[i].mem.bar1_revoked);
    assert(kms_revoke_bar1_deadline(7, false, true, false, true, 10) == 0); /* dynamic windows */
    for (int i = 0; i < 4; i++) assert(e[i].mem.bar1_revoked == (i == 3));
    assert(kms_revoke_bar1_deadline(7, true, true, false, true, 10) == 0); /* GPU lost */
    for (int i = 0; i < 4; i++) assert(e[i].mem.bar1_revoked == (i >= 1) && e[i].mem.refcount == 1);
    assert(dev.refcount == 1 && dev.bar1_revoke_epoch == 3);
    return 0;
}
"""


class RevokeLost(unittest.TestCase):
    def test_a_lost_gpu_revokes_memory_without_a_bar1_address(self):
        source = (ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c").read_text()
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "t"
            subprocess.run(["cc", "-std=gnu11", "-UNDEBUG", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                           input=HARNESS + extract_function(source, "static int kms_revoke_bar1_deadline(") + MAIN,
                           text=True, check=True)
            subprocess.run([str(exe)], check=True, timeout=30)


if __name__ == "__main__":
    unittest.main()
