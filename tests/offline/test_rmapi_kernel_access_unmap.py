"""Kernel accesses to client memory while a DMA unmap of it is in flight, in rmapi_node.c.

Compiles the production functions that unmap an allocation, write into client memory and read it, against host stubs
with a bounce buffer of their own. During the unlocked part of the unmap the kernel writes into the same pages.
"""

import subprocess
import tempfile
import unittest
from pathlib import Path

if __package__:
    from .test_rmapi_amdv1_nl7_guard import RMAPI_NODE_C, extract_c_function
else:
    from test_rmapi_amdv1_nl7_guard import RMAPI_NODE_C, extract_c_function

STUBS = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>
typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
typedef u64 dma_addr_t;
#define U64_MAX UINT64_MAX
#define PAGE_SHIFT 12
#define PAGE_SIZE 4096UL
#define DMA_ATTR_SKIP_CPU_SYNC (1UL << 5)
#define NV_RS_STATUS_NO_MEMORY 0x51u
#define NV_RS_STATUS_INVALID_ARGUMENT 0x1fu
#define smp_wmb() __atomic_thread_fence(__ATOMIC_RELEASE)
#define wmb() smp_wmb()
#define WRITE_ONCE(x, v) (*(volatile __typeof__(x) *)&(x) = (v))
struct device { bool coherent; };
#define dev_is_dma_coherent(dev) ((dev)->coherent)
struct list_head { struct list_head *next, *prev; };
static struct list_head nv_rs_rmapi_pending_unmap_list = {
    &nv_rs_rmapi_pending_unmap_list, &nv_rs_rmapi_pending_unmap_list,
};
static void list_add(struct list_head *entry, struct list_head *head)
{
    entry->next = head->next;
    entry->prev = head;
    head->next->prev = entry;
    head->next = entry;
}
static void list_del_init(struct list_head *entry)
{
    entry->prev->next = entry->next;
    entry->next->prev = entry->prev;
    entry->next = entry->prev = entry;
}
enum dma_data_direction { DMA_BIDIRECTIONAL };
struct nv_rs_dma_sync_ctx {
    u64 offset;
    u64 length;
    u32 gpu_id;
    bool filter_gpu;
    enum dma_data_direction dir;
};
struct nv_rs_rmapi_alloc { bool external_dma, writable; u64 count; void *kernel; };
struct sg_table { int unused; };
struct nv_rs_rmapi_dma_map {
    struct device *dev;
    enum dma_data_direction dir;
    u32 gpu_id;
    bool coherent, needs_sync, sg_mapped, contiguous;
    u64 map_bytes, count, mapped_pages_count;
    struct sg_table sgt;
    struct list_head pending_unmap_node;
    struct nv_rs_rmapi_alloc *pending_owner_alloc;
    u64 encoded[4];
};
static u32 nv_rs_rmapi_total_pending_dma_unmaps;
static bool nv_rs_rmapi_pending_unmap_had_busy;
static bool locked;
#define mutex_lock(lock) do { assert(!locked); locked = true; } while (0)
#define mutex_unlock(lock) do { assert(locked); locked = false; } while (0)

/* Two pages of client memory and what the device sees of them: address 0x1000 + offset. */
static u8 pages[2 * PAGE_SIZE], bounce[2 * PAGE_SIZE];
static struct nv_rs_rmapi_alloc memory = { .writable = true, .count = 2 };
static struct nv_rs_rmapi_dma_map map, *registered;
static void copy_back(dma_addr_t addr, size_t size)
{
    assert(addr >= 0x1000 && addr - 0x1000 + size <= sizeof(pages));
    memcpy(pages + addr - 0x1000, bounce + addr - 0x1000, size);
}
static u64 synced;
static void dma_sync_single_for_cpu(struct device *dev, dma_addr_t addr, size_t size, enum dma_data_direction dir)
{
    (void)dev; (void)dir;
    assert(locked);
    synced += size;
    copy_back(addr, size);
}
static void dma_sync_single_for_device(struct device *dev, dma_addr_t addr, size_t size, enum dma_data_direction dir)
{
    (void)dev; (void)addr; (void)size; (void)dir;
}
/* An unmap starts with a kernel write into the page, and copies back only when it is asked to. */
static void kernel_writes(void);
static u64 unmapped;
static void dma_unmap_page_attrs(struct device *dev, dma_addr_t addr, size_t size, enum dma_data_direction dir,
                                 unsigned long attrs)
{
    (void)dir;
    assert(!locked);
    if (!unmapped)
        kernel_writes();
    unmapped += size;
    if (!(attrs & DMA_ATTR_SKIP_CPU_SYNC) && (map.needs_sync || !dev->coherent))
        copy_back(addr, size);
}
static void dma_unmap_sgtable(struct device *dev, struct sg_table *sgt, enum dma_data_direction dir,
                              unsigned long attrs)
{
    (void)sgt;
    dma_unmap_page_attrs(dev, 0x1000, sizeof(pages), dir, attrs);
}
/* One piece per page; tests/offline/test_rmapi_amdv1_nl7_guard.py runs the real walk, which refuses a range that does
 * not fit the address arithmetic. */
struct nv_rs_dma_sg_walk { dma_addr_t addr; size_t len; u64 pos, end; };
static bool nv_rs_dma_sg_walk_start(struct nv_rs_dma_sg_walk *walk, struct nv_rs_rmapi_dma_map *dm, u64 start, u64 len)
{
    assert(dm->sg_mapped && !(start & (PAGE_SIZE - 1)) && start + len <= sizeof(pages));
    walk->pos = start;
    walk->end = start + len;
    return true;
}
static bool nv_rs_dma_sg_walk_next(struct nv_rs_dma_sg_walk *walk)
{
    if (walk->pos >= walk->end)
        return false;
    walk->addr = 0x1000 + walk->pos;
    walk->len = PAGE_SIZE;
    walk->pos += PAGE_SIZE;
    return true;
}

static struct nv_rs_rmapi_alloc *nv_rs_rmapi_alloc_find(u64 token) { return token == 7 ? &memory : NULL; }
static struct nv_rs_rmapi_dma_map *nv_rs_dma_reg_pop_for_alloc(struct nv_rs_rmapi_alloc *alloc)
{
    struct nv_rs_rmapi_dma_map *dm = registered;

    assert(locked && alloc == &memory);
    registered = NULL;
    return dm;
}
static void nv_rs_rmapi_pending_unmap_wake(bool kick_events) { assert(!locked && !kick_events); }
static unsigned freed;
static void nv_rs_rmapi_dma_map_free_unmapped(struct nv_rs_rmapi_dma_map *dm) { freed += dm == &map; }
static void *nv_rs_rmapi_kernel_map_pages(struct nv_rs_rmapi_alloc *alloc) { (void)alloc; return pages; }
static bool nv_rs_rmapi_kernel_is_wc(const struct nv_rs_rmapi_alloc *alloc) { (void)alloc; return false; }
static void nv_rs_dma_sync_range_cpu(void *dm, void *ctx) { (void)dm; (void)ctx; }
static void nv_rs_dma_sync_range_dev(void *dm, void *ctx) { (void)dm; (void)ctx; }
static void nv_rs_dma_reg_for_each_alloc(struct nv_rs_rmapi_alloc *alloc, void (*call)(void *, void *), void *ctx)
{
    (void)alloc; (void)call; (void)ctx;
    assert(locked && !registered);
}
static void nv_rs_rmapi_sync_bounced_range_locked(struct nv_rs_rmapi_alloc *alloc,
                                                  const struct nv_rs_dma_sync_ctx *direct, bool for_device)
{
    (void)alloc; (void)direct; (void)for_device;
}
"""

CASES = r"""
static struct device coherent = { true }, noncoherent = { false };
static unsigned writes;

/* In the unlocked part of the unmap: the write is made at once, and a read finds what the device wrote. */
static void kernel_writes(void)
{
    u8 read[8];

    assert(nv_rs_rmapi_total_pending_dma_unmaps == 1 && map.pending_owner_alloc == &memory);
    assert(!nv_rs_rmapi_os_kernel_read(3, 7, 64, read, 6) && !memcmp(read, "device", 6));
    assert(!nv_rs_rmapi_os_kernel_write(3, 7, PAGE_SIZE - 4, (const u8 *)"notifier", 8));
    writes++;
}

int main(void)
{
    for (int shape = 0; shape < 4; shape++) {
        for (int kind = 0; kind < 3; kind++) {
            /* a coherent device: unbounced, bounced; a device that is not cache-coherent */
            memset(&map, 0, sizeof(map));
            map.dev = kind == 2 ? &noncoherent : &coherent;
            map.needs_sync = kind == 1;
            map.count = map.mapped_pages_count = 2;
            map.encoded[0] = 0x1000 + 1;
            map.encoded[1] = 0x1000 + PAGE_SIZE + 1;
            map.sg_mapped = shape == 0;
            map.map_bytes = shape == 1 ? sizeof(pages) : 0;
            map.contiguous = shape == 2;
            memset(pages, 0, sizeof(pages));
            memset(bounce, 0, sizeof(bounce));
            memcpy((kind ? bounce : pages) + 64, "device", 6);
            memcpy((kind ? bounce : pages) + PAGE_SIZE + 64, "wrote", 5);
            registered = &map;
            synced = unmapped = freed = writes = 0;

            nv_rs_rmapi_alloc_unmap_dma(&memory);
            assert(!locked && writes == 1 && freed == 1 && !nv_rs_rmapi_total_pending_dma_unmaps);
            /* copied back once, under the lock, and only where the unmap would have copied */
            assert(unmapped == sizeof(pages) && synced == (kind ? sizeof(pages) : 0));
            assert(!memcmp(pages + 64, "device", 6) && !memcmp(pages + PAGE_SIZE + 64, "wrote", 5));
            assert(!memcmp(pages + PAGE_SIZE - 4, "notifier", 8));
        }
    }
    /* a map without mappings has nothing to copy back or to unmap */
    memset(&map, 0, sizeof(map));
    map.dev = &noncoherent;
    registered = &map;
    synced = unmapped = freed = 0;
    nv_rs_rmapi_alloc_unmap_dma(&memory);
    assert(freed == 1 && !synced && !unmapped);
    return 0;
}
"""


class KernelAccessDuringUnmapTests(unittest.TestCase):
    def test_an_unmap_in_flight_neither_refuses_nor_undoes_a_kernel_write(self) -> None:
        source = RMAPI_NODE_C.read_text(encoding="utf-8")
        functions = "\n\n".join(extract_c_function(source, name) for name in (
            "nv_rs_rmapi_dma_map_has_mappings",
            "nv_rs_rmapi_dma_map_unmap_hw",
            "nv_rs_dma_sync_range",
            "nv_rs_rmapi_dma_map_copy_back_locked",
            "nv_rs_rmapi_alloc_unmap_dma",
            "nv_rs_rmapi_kernel_mapped_locked",
            "nv_rs_rmapi_os_kernel_write",
            "nv_rs_rmapi_os_kernel_read",
        ))
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "kernel-access-unmap"
            subprocess.run(["cc", "-std=gnu11", "-Wall", "-Wextra", "-Werror", "-fno-strict-aliasing", "-x", "c", "-",
                            "-o", str(probe)], input=f"{STUBS}\n{functions}\n{CASES}", text=True, check=True,
                           timeout=60)
            subprocess.run([str(probe)], check=True, timeout=10)

    def test_every_unlocked_unmap_copies_back_first(self) -> None:
        source = RMAPI_NODE_C.read_text(encoding="utf-8")
        for name in ("nv_rs_rmapi_alloc_unmap_dma", "nv_rs_rmapi_allocs_unmap_dev"):
            body = extract_c_function(source, name)
            self.assertLess(body.index("unmap_attrs = nv_rs_rmapi_dma_map_copy_back_locked(dm);"),
                            body.index("nv_rs_rmapi_dma_map_unmap_hw(dm, unmap_attrs);"), name)
        # the other one only rolls back maps that the device never used
        calls = source.split("nv_rs_rmapi_dma_map_unmap_pending_unlock(")[2:]
        self.assertGreater(len(calls), 0)
        for call in calls:
            self.assertIn("DMA_ATTR_SKIP_CPU_SYNC", call[:call.index(";")])


if __name__ == "__main__":
    unittest.main()
