#!/usr/bin/env python3
"""Compiled-C test of dma-bufs over a static BAR1 window that shrinks.

The map, hold and revoke functions are taken from dmabuf_p2p.c. When the static window ends lower than before, an export
with an address above the new end is revoked, its importer is drained and its pin is dropped; every other one stays.
"""

import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from test_drm_master_lifecycle import cc_cmd, extract_function  # noqa: E402

NVIDIA = Path(__file__).resolve().parents[2] / "kernel-open/nvidia"

STUBS = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef uint32_t u32;
typedef uint64_t u64, resource_size_t, phys_addr_t;
typedef struct { int v; } atomic_t, wait_queue_head_t;
struct mutex { int held; };
struct list_head { struct list_head *next, *prev; };
struct address_space { int zapped; };
struct file { int refs; struct address_space *f_mapping; };
struct dma_resv { int held; };
struct dma_buf { struct file *file; struct dma_resv *resv; void *priv; };
struct pci_dev { u64 bar1; };

#define PAGE_SIZE 4096ULL
#define GFP_KERNEL 0
#define U32_MAX UINT32_MAX
#define HZ 1
static unsigned long jiffies = 1;
#define MAX_SCHEDULE_TIMEOUT 0
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define WARN_ON_ONCE(x) (assert(!(x)), false)
#define pr_warn(...) abort()
#define kvmalloc_array(n, size, gfp) malloc((n) * (size))
#define kvfree(p) free(p)
#define DEFINE_MUTEX(m) struct mutex m
#define mutex_lock(m) (assert(!(m)->held), (void)((m)->held = 1))
#define mutex_unlock(m) (assert((m)->held), (void)((m)->held = 0))
#define atomic_read(a) ((a)->v)
#define ATOMIC_INIT(n) { n }
#define wait_event(wq, cond) assert(cond)
#define wait_event_timeout(wq, cond, t) (assert(cond), 1)
#define dma_resv_wait_timeout(resv, a, b, t) ((void)(resv))
#define dma_resv_lock(r, ctx) mutex_lock(r)
#define dma_resv_trylock(r) ((r)->held ? 0 : ((r)->held = 1))
#define dma_resv_unlock(r) mutex_unlock(r)
#define unmap_mapping_range(m, a, b, c) ((void)(m)->zapped++)
#define nv_rs_pci_bar_index(pdev, n) (n)
#define pci_resource_start(pdev, n) ((pdev)->bar1)
#define pci_resource_len(pdev, n) (256ULL << 20)
#define pci_device_is_present(pdev) true

#define LIST_HEAD(l) struct list_head l = { &(l), &(l) }
#define INIT_LIST_HEAD(l) ((l)->next = (l)->prev = (l))
#define list_entry(p, t, m) ((t *)((char *)(p) - offsetof(t, m)))
#define list_for_each_entry(p, h, m) \
    for (p = list_entry((h)->next, __typeof__(*p), m); &p->m != (h); p = list_entry(p->m.next, __typeof__(*p), m))
#define list_for_each_entry_safe(p, n, h, m) \
    for (p = list_entry((h)->next, __typeof__(*p), m), n = list_entry(p->m.next, __typeof__(*p), m); &p->m != (h); \
         p = n, n = list_entry(n->m.next, __typeof__(*n), m))
static void list_del_init(struct list_head *e)
{
    e->prev->next = e->next;
    e->next->prev = e->prev;
    INIT_LIST_HEAD(e);
}
static void list_add_tail(struct list_head *e, struct list_head *h)
{
    e->prev = h->prev;
    e->next = h;
    h->prev->next = e;
    h->prev = e;
}
static void list_move_tail(struct list_head *e, struct list_head *h) { list_del_init(e); list_add_tail(e, h); }
"""

MOCKS = r"""
static DEFINE_MUTEX(nv_rs_dmabuf_revoke_lock);
static DEFINE_MUTEX(nv_rs_dmabuf_list_lock);
static struct mutex node_lock;
static LIST_HEAD(nv_rs_dmabuf_list);
static LIST_HEAD(nv_rs_dmabuf_revoked_list);
static atomic_t nv_rs_dmabuf_live_count = { 1 }, nv_rs_dmabuf_release_seq;
static int unpinned, unplaced;
/* the static window ends here; a piece above it is placed at DYN, with a cookie */
static u64 border;
#define MIB (1ULL << 20)
#define DYN (200 * MIB)

static u32 nv_rs_rmapi_dmabuf_bar1_map(u32 gpu, const struct nv_rs_dmabuf_range *vram, u32 n,
                                       struct nv_rs_dmabuf_range *out, u32 max, u64 *cookie, u32 *num)
{
    (void)gpu;
    assert(node_lock.held && n == 1 && max >= 1);
    out[0] = vram[0];
    *num = 1;
    *cookie = 0;
    if (vram[0].bar1_offset + vram[0].size > border) {
        out[0].bar1_offset = DYN;
        *cookie = 7;
    }
    return 0;
}
static void nv_rs_rmapi_dmabuf_bar1_unmap(u32 gpu, u64 cookie)
{
    (void)gpu; (void)cookie;
    assert(node_lock.held);
    unplaced++;
}
static void nv_rs_dmabuf_unpin_pins_locked(const struct nv_rs_dmabuf_pin *pins, u32 n)
{
    (void)pins;
    assert(node_lock.held);
    unpinned += (int)n;
}
static void nv_rs_dmabuf_pm_drop(struct nv_rs_dmabuf_priv *priv) { priv->pm_held = false; }
static bool nv_rs_dmabuf_try_get(struct dma_buf *d) { return d->file->refs ? ++d->file->refs : false; }
static bool nv_rs_dmabuf_resv_lock_until(struct dma_resv *r, unsigned long deadline) { (void)deadline; return dma_resv_trylock(r) != 0; }
static long nv_rs_dmabuf_resv_wait(struct dma_buf *d, long timeout) { (void)d; (void)timeout; return 1; }
static void dma_buf_put(struct dma_buf *d) { d->file->refs--; }
static void nv_rs_dmabuf_bar1_put_locked(struct nv_rs_dmabuf_priv *priv);
/* An importer stops and unmaps when it is told: nv_rs_dmabuf_unmap() without the scatterlist. */
static void nv_rs_dmabuf_invalidate(struct dma_buf *d)
{
    struct nv_rs_dmabuf_priv *priv = d->priv;

    assert(d->resv->held && priv->revoked);
    if (!priv->mapped)
        return;
    mutex_lock(&node_lock);
    mutex_lock(&priv->lock);
    nv_rs_dmabuf_bar1_put_locked(priv);
    priv->mapped--;
    mutex_unlock(&priv->lock);
    mutex_unlock(&node_lock);
}
"""

FUNCTIONS = [
    "static const struct nv_rs_dmabuf_extent *nv_rs_dmabuf_map_extents(",
    "static void nv_rs_dmabuf_bar1_release_locked(",
    "static int nv_rs_dmabuf_bar1_get_locked(",
    "static void nv_rs_dmabuf_bar1_put_locked(",
    "static bool nv_rs_dmabuf_bar1_above_locked(",
    "static bool nv_rs_dmabuf_matches_revoke(",
    "static void nv_rs_dmabuf_zap_cpu_mappings(",
    "static void nv_rs_dmabuf_wait_idle(",
    "static bool nv_rs_dmabuf_pdev_listed(",
    "static void nv_rs_dmabuf_revoke_all(",
    "void nv_rs_dmabuf_revoke_all_pdev(",
    "void nv_rs_dmabuf_revoke_dyn_bar1(",
    "void nv_rs_dmabuf_revoke_bar1_above(",
    "void nv_rs_dmabuf_drop_pdev_pins(",
]

MAIN = r"""
static struct pci_dev gpu = { 0x100000000ULL }, other = { 0x100000000ULL };

struct export {
    struct nv_rs_dmabuf_priv priv;
    struct nv_rs_dmabuf_extent ext;
    struct nv_rs_dmabuf_pin pin;
    struct dma_buf buf;
    struct file file;
    struct address_space mapping;
    struct dma_resv resv;
};

/* `deferred`: the extent is a video memory offset, else a bus address. */
static void export(struct export *e, struct pci_dev *pdev, u64 at, bool deferred, bool pinned)
{
    memset(e, 0, sizeof(*e));
    e->file = (struct file){ 1, &e->mapping };
    e->buf = (struct dma_buf){ &e->file, &e->resv, &e->priv };
    e->ext.bar1_phys = at + (deferred ? 0 : pdev->bar1);
    e->ext.size = MIB;
    e->priv.dmabuf = &e->buf;
    e->priv.pdev = pdev;
    e->priv.extents = &e->ext;
    e->priv.num_extents = 1;
    e->priv.bar1_deferred = deferred;
    e->priv.filled_objects = 1;
    e->priv.pins = pinned ? &e->pin : NULL;
    list_add_tail(&e->priv.list, &nv_rs_dmabuf_list);
}

static void map(struct export *e)
{
    mutex_lock(&node_lock);
    mutex_lock(&e->priv.lock);
    assert(nv_rs_dmabuf_bar1_get_locked(&e->priv) == 0);
    e->priv.mapped++;
    mutex_unlock(&e->priv.lock);
    mutex_unlock(&node_lock);
}

static void drop_pins(void)
{
    mutex_lock(&node_lock);
    nv_rs_dmabuf_drop_pdev_pins(&gpu);
    mutex_unlock(&node_lock);
}

static void expect(const struct export *e, bool revoked)
{
    assert(e->priv.revoked == revoked);
    assert(e->priv.pins_dropped == (revoked && e->priv.pins));
    assert(e->priv.mapped == 0 || !revoked);
    assert(!revoked || !e->priv.placed);
    assert(e->mapping.zapped == revoked);
    assert(e->file.refs == 1);
}

int main(void)
{
    static struct export raw_low, raw_high, pin_low, pin_edge, pin_high, held_low, held_high, cpu_high;
    static struct export idle_high, dynamic, foreign;

    /* The whole of BAR1 is static. */
    border = 256 * MIB;
    export(&raw_low, &gpu, 10 * MIB, false, false);
    export(&raw_high, &gpu, 100 * MIB, false, false);
    export(&pin_low, &gpu, 63 * MIB, false, true);
    export(&pin_edge, &gpu, 64 * MIB - PAGE_SIZE, false, true);
    export(&pin_high, &gpu, 100 * MIB, false, true);
    export(&held_low, &gpu, 10 * MIB, true, true);
    export(&held_high, &gpu, 100 * MIB, true, true);
    export(&cpu_high, &gpu, 100 * MIB, true, true);
    export(&idle_high, &gpu, 100 * MIB, true, true);
    export(&foreign, &other, 100 * MIB, false, true);
    map(&pin_low);
    map(&pin_high);
    map(&held_low);
    map(&held_high);
    /* a CPU mapping holds the placement without an importer */
    map(&cpu_high);
    cpu_high.priv.mapped = 0;

    /* The next start of the GPU ends the static window at 64 MiB. */
    border = 64 * MIB;
    nv_rs_dmabuf_revoke_bar1_above(&gpu, border);
    assert(unpinned == 0);
    drop_pins();
    expect(&raw_low, false);
    expect(&raw_high, true);
    expect(&pin_low, false);
    expect(&pin_edge, true);
    expect(&pin_high, true);
    expect(&held_low, false);
    expect(&held_high, true);
    expect(&cpu_high, true);
    expect(&idle_high, false);
    expect(&foreign, false);
    assert(unpinned == 4 && unplaced == 2);
    /* The VMA is closed after the revoke has released the placement. */
    mutex_lock(&cpu_high.priv.lock);
    nv_rs_dmabuf_bar1_put_locked(&cpu_high.priv);
    mutex_unlock(&cpu_high.priv.lock);
    assert(cpu_high.priv.bar1_holds == 0 && unplaced == 2);

    /* An idle export follows the border: it is now placed in the dynamic window. The same border again leaves it
     * alone, like an export that was created for that window; a stop of the window revokes both, and only them. */
    export(&dynamic, &gpu, 100 * MIB, true, true);
    dynamic.priv.has_dyn_bar1 = true;
    map(&dynamic);
    map(&idle_high);
    assert(idle_high.priv.placed[0].bar1_phys == gpu.bar1 + DYN && idle_high.priv.bar1_cookie == 7);
    nv_rs_dmabuf_revoke_bar1_above(&gpu, border);
    drop_pins();
    expect(&idle_high, false);
    expect(&dynamic, false);
    nv_rs_dmabuf_revoke_dyn_bar1(&gpu);
    drop_pins();
    expect(&idle_high, true);
    expect(&dynamic, true);
    expect(&pin_low, false);
    expect(&held_low, false);
    expect(&foreign, false);
    assert(unpinned == 6 && unplaced == 4);

    /* Slot reset retires the engine while DMA is disabled. Permanently
     * revoke the static exports that survived the reversible runtime stop. */
    nv_rs_dmabuf_revoke_all_pdev(&gpu);
    drop_pins();
    expect(&raw_low, true);
    expect(&pin_low, true);
    expect(&held_low, true);
    expect(&foreign, false);
    puts("ok");
    return 0;
}
"""


def extract_type(source: str, start: str) -> str:
    begin = source.index(start)
    return source[begin : source.index("\n};\n", begin) + 4]


class DmabufBar1BorderTest(unittest.TestCase):
    def test_a_lower_border_revokes_what_lies_above_it(self) -> None:
        source = (NVIDIA / "dmabuf_p2p.c").read_text()
        header = (NVIDIA / "dmabuf_p2p.h").read_text()
        types = [
            extract_type(header, f"struct nv_rs_dmabuf_{name} {{") for name in ("extent", "range", "pin")
        ]
        types.append(extract_type(source, "struct nv_rs_dmabuf_priv {"))
        types.append(extract_type(source, "enum nv_rs_dmabuf_revoke_scope {"))
        types += re.findall(r"^#define NV_RS_DMABUF_MAX_EXTENTS .*$", header, re.M)
        code = "\n".join([STUBS, *types, MOCKS, *(extract_function(source, f) for f in FUNCTIONS), MAIN])
        with tempfile.TemporaryDirectory() as tmp:
            src, exe = Path(tmp) / "border.c", Path(tmp) / "border"
            src.write_text(code)
            flags = ["-std=gnu11", "-Wall", "-Wextra", "-Werror", "-g", "-fsanitize=address,undefined"]
            built = subprocess.run([*cc_cmd(), *flags, str(src), "-o", str(exe)], check=False, capture_output=True, text=True)
            self.assertEqual(built.returncode, 0, built.stderr)
            run = subprocess.run([str(exe)], check=False, capture_output=True, text=True, timeout=60)
            self.assertEqual((run.returncode, run.stdout), (0, "ok\n"), run.stderr)


if __name__ == "__main__":
    unittest.main()
