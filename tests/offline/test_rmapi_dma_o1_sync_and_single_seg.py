"""Host C verification of rmapi_node O(1) needs-sync and single-segment DMA lifecycle.

Compiles the exact production functions extracted from `kernel-open/nvidia/rmapi_node.c`
(`nv_rs_rmapi_dma_span_base`, `nv_rs_rmapi_dma_map_whole`,
`nv_rs_rmapi_dma_single_sg_base`, `nv_rs_dev_dma_skip_sync_safe`,
`nv_rs_dma_check_needs_sync`, `nv_rs_dma_check_whole_sg_sync`,
`nv_rs_rmapi_dma_copy_encoded`, `nv_rs_rmapi_dma_fill_contiguous`,
`nv_rs_rmapi_dma_try_single_span`, `nv_rs_rmapi_dma_read_mapped`,
`nv_rs_rmapi_os_page_dma`, `nv_rs_rmapi_os_page_dma_peek_batch`,
`nv_rs_rmapi_os_page_dma_batch_impl`, `nv_rs_rmapi_os_page_dma_batch`,
`nv_rs_rmapi_os_dma_single_seg`, `nv_rs_rmapi_dma_unmap_whole_discard`, and the cleanup of a
failed attempt behind `nv_rs_rmapi_dma_map_unmap_pending_unlock`) against minimal host stubs, under both
`NV_RS_HAVE_DMA_DEV_NEED_SYNC` (Linux 6.10+) and pre-6.10 builds.

The lifecycle harness replaces `nv_rs_dma_addr_needs_sync` by a probe that counts its calls. A second harness compiles
the production predicate and the sync checks over a model of the kernel's DMA layer.
The width test compares the default DMA check used by UVM with a separate width lookup and negotiation.
"""

from __future__ import annotations

import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
RMAPI_NODE_C = ROOT / "kernel-open/nvidia/rmapi_node.c"


def extract_c_function(source: str, name: str, *, static_only: bool = True) -> str:
    prefix = r"static[^\n;]*" if static_only else r"(?:static\s+)?[^\n;]*"
    pattern = re.compile(
        rf"(?m)^{prefix}\b{re.escape(name)}\s*\([^;]*?\)\s*\n\{{",
        re.DOTALL,
    )
    match = pattern.search(source)
    if match is None:
        raise AssertionError(f"function {name} not found in {RMAPI_NODE_C}")
    idx = match.end() - 1
    depth = 0
    in_str = False
    in_chr = False
    in_line_comment = False
    in_block_comment = False
    escape = False
    n = len(source)
    while idx < n:
        ch = source[idx]
        nxt = source[idx + 1] if idx + 1 < n else ""
        if in_line_comment:
            if ch == "\n":
                in_line_comment = False
        elif in_block_comment:
            if ch == "*" and nxt == "/":
                in_block_comment = False
                idx += 1
        elif in_str:
            if escape:
                escape = False
            elif ch == "\\":
                escape = True
            elif ch == '"':
                in_str = False
        elif in_chr:
            if escape:
                escape = False
            elif ch == "\\":
                escape = True
            elif ch == "'":
                in_chr = False
        else:
            if ch == "/" and nxt == "/":
                in_line_comment = True
                idx += 1
            elif ch == "/" and nxt == "*":
                in_block_comment = True
                idx += 1
            elif ch == '"':
                in_str = True
            elif ch == "'":
                in_chr = True
            elif ch == "{":
                depth += 1
            elif ch == "}":
                depth -= 1
                if depth == 0:
                    return source[match.start() : idx + 1]
        idx += 1
    raise AssertionError(f"unterminated function {name}")


def extract_c_struct(source: str, name: str) -> str:
    match = re.search(rf"(?ms)^struct {re.escape(name)} \{{.*?^\}};", source)
    if match is None:
        raise AssertionError(f"struct {name} not found in {RMAPI_NODE_C}")
    return match.group(0)


HARNESS_TYPES = r"""
#include <assert.h>
#include <limits.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint32_t u32;
typedef uint64_t u64;
typedef uint64_t dma_addr_t;

#define PAGE_SHIFT 12u
#define PAGE_SIZE  (1ULL << PAGE_SHIFT)
#define PAGE_MASK  (~(PAGE_SIZE - 1ULL))
#define U64_MAX    UINT64_MAX
#define BITS_PER_LONG (sizeof(unsigned long) * 8u)
#define BITS_TO_LONGS(nr) (((nr) + BITS_PER_LONG - 1u) / BITS_PER_LONG)
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define GFP_KERNEL 0u
#define DMA_ATTR_SKIP_CPU_SYNC (1UL << 5)

#define NV_RS_STATUS_BUSY_RETRY       0x00000003u
#define NV_RS_STATUS_INVALID_ADDRESS  0x0000001eu
#define NV_RS_STATUS_INVALID_ARGUMENT 0x0000001fu
#define NV_RS_STATUS_NO_MEMORY        0x00000051u
#define NV_RS_STATUS_NOT_SUPPORTED    0x00000056u
#define NV_RS_STATUS_OBJECT_NOT_FOUND 0x00000057u
#define NV_RS_DMA_SCAN_BUDGET         256u
#define NV_RS_DMA_MAX_SEGMENT_SIZE    0x80000000u
#define pr_debug(...) ((void)0)

struct list_head {
    struct list_head *next, *prev;
};

static inline void INIT_LIST_HEAD(struct list_head *list)
{
    list->next = list;
    list->prev = list;
}

static inline void list_add(struct list_head *entry, struct list_head *head)
{
    entry->next = head->next;
    entry->prev = head;
    head->next->prev = entry;
    head->next = entry;
}

static inline void list_del_init(struct list_head *entry)
{
    entry->next->prev = entry->prev;
    entry->prev->next = entry->next;
    INIT_LIST_HEAD(entry);
}

struct mutex {
    int locked;
};


static inline void mutex_lock(struct mutex *m)
{
    assert(m->locked == 0);
    m->locked = 1;
}

static inline void mutex_unlock(struct mutex *m)
{
    assert(m->locked == 1);
    m->locked = 0;
}

static inline bool test_bit(unsigned long nr, const unsigned long *addr)
{
    return ((addr[nr / BITS_PER_LONG] >> (nr % BITS_PER_LONG)) & 1UL) != 0;
}

static inline void *kvcalloc(size_t n, size_t size, unsigned int gfp)
{
    (void)gfp;
    return calloc(n, size);
}

static inline void kvfree(const void *p)
{
    free((void *)p);
}

struct page {
    u64 pfn;
};

static inline u64 page_to_phys(const struct page *p)
{
    return p->pfn << PAGE_SHIFT;
}

struct device {
    bool coherent;
    bool swiotlb_force_bounce;
    bool is_pci;
    bool dma_need_sync;
    int refcnt;
};

struct pci_dev {
    struct device dev;
    bool untrusted;
};

static inline bool dev_is_dma_coherent(struct device *dev)
{
    return dev->coherent;
}

static inline bool is_swiotlb_force_bounce(struct device *dev)
{
    return dev->swiotlb_force_bounce;
}

static inline bool dev_is_pci(struct device *dev)
{
    return dev->is_pci;
}

static inline struct pci_dev *to_pci_dev(struct device *dev)
{
    return (struct pci_dev *)((char *)dev - offsetof(struct pci_dev, dev));
}

#ifdef NV_RS_HAVE_DMA_DEV_NEED_SYNC
static inline bool dma_dev_need_sync(const struct device *dev)
{
    return dev->dma_need_sync;
}
#endif

static inline void put_device(struct device *dev)
{
    assert(dev->refcnt > 0);
    dev->refcnt--;
}

struct scatterlist {
    dma_addr_t dma_address;
    unsigned int dma_length;
};

struct sg_table {
    struct scatterlist *sgl;
    unsigned int nents;
    unsigned int orig_nents;
};

#define sg_dma_address(sg) ((sg)->dma_address)
#define sg_dma_len(sg)     ((sg)->dma_length)
static inline struct scatterlist *sg_next(struct scatterlist *sg)
{
    return sg + 1;
}

#define for_each_sgtable_dma_sg(sgt, sg, i) \
    for ((i) = 0, (sg) = (sgt)->sgl; (i) < (sgt)->nents; (i)++, (sg)++)

struct nv_rs_rmapi_alloc {
    u64 token;
    u64 count;
    struct page **pages;
    bool external_dma;
    u32 external_gpu_id;
    u64 *external_dma_addrs;
    bool user_pinned;
    bool contiguous;
    int refs; /* users besides the registry */
};

struct nv_rs_dma_check_ctx {
    const struct nv_rs_rmapi_alloc *alloc;
    u64 offset;
    u64 length;
    bool needs_sync;
};

struct nv_rs_rmapi_dma_map {
    struct device *dev;
    int dir;
    u64 alloc_token;
    u32 gpu_id;
    bool contiguous;
    bool user_pinned;
    u64 charge;
    u64 reserved;
    u64 count;
    struct sg_table sgt;
    struct page *sg_pad_page;
    u64 sg_pad_charge;
    bool unlocked;
    bool sg_mapped;
    u64 map_bytes;
    bool coherent;
    bool needs_sync;
    bool sg_sync_verified;
    unsigned long mapped_min_pfn;
    unsigned long mapped_max_pfn;
    u64 mapped_pages_count;
    u64 mapped_pfn_gen;
    unsigned long *sorted_mapped_pfns;
    u64 sorted_mapped_count;
    u64 sorted_mapped_charge;
    unsigned long *mapped_pfn_bits;
    unsigned long *mapped_pfn_ranks;
    u64 mapped_pfn_charge;
    struct nv_rs_rmapi_alloc *pending_owner_alloc;
    struct list_head pending_unmap_node;
    u64 encoded[];
};

"""

HARNESS_MOCKS = r"""
static struct mutex nv_rs_rmapi_alloc_lock = { 0 };

static u64 g_sync_probe_calls;
static u64 g_bounce_pfn = U64_MAX;
static dma_addr_t g_last_addrs[4];
static u64 g_last_pfns[4];
static u64 g_last_offs[4];

static bool nv_rs_dma_addr_needs_sync(struct device *dev, dma_addr_t addr,
                                      struct page *page, u64 in_page_off)
{
    (void)dev;
    if (g_sync_probe_calls < 4) {
        g_last_addrs[g_sync_probe_calls] = addr;
        g_last_pfns[g_sync_probe_calls] = page->pfn;
        g_last_offs[g_sync_probe_calls] = in_page_off;
    }
    g_sync_probe_calls++;
    return page->pfn == g_bounce_pfn;
}

/* Lifecycle harness state for `nv_rs_rmapi_os_page_dma_batch_impl`. */
enum mock_whole_mode {
    WHOLE_FAIL = 0,
    WHOLE_SINGLE_SG = 1,
    WHOLE_MULTI_SG = 2,
    WHOLE_GIVEN = 3, /* the test filled g_mock_sgl and g_mock_nents */
};

static struct nv_rs_rmapi_alloc *g_active_alloc;
static struct device *g_active_dev;
static struct nv_rs_rmapi_dma_map *g_reg_dm;
static struct scatterlist g_mock_sgl[2];
static unsigned int g_mock_nents;
static bool g_dev_gone;
static enum mock_whole_mode g_whole_mode = WHOLE_SINGLE_SG;
/* The step that runs out of memory, and how many more times it does. */
enum mock_oom_site {
    OOM_CHARGE_MAP,
    OOM_MAP_ALLOC,
    OOM_REG_INSERT,
};
static enum mock_oom_site g_oom_site;
static int g_oom_left;
/* Map pages charged now: admitted fresh, and taken from the record's own reservation. */
static u64 g_charged_fresh, g_charged_reserved;
static u64 g_charged_token, g_last_charged_token, g_returned_token;
static int g_return_map_charge_calls;
static u32 g_per_page_rc;
static int g_pending_unmap_rc;
static u64 g_pending_first, g_pending_end; /* pages the pending unmap covers */
static u32 g_whole_sync_admit_rc;
static u32 g_admit_rc;
static bool g_page_dma_set;
static dma_addr_t g_page_dma; /* what dma_map_page returns when g_page_dma_set */
static u64 g_mapped_page_bytes; /* bytes dma_map_page has mapped now */
static int g_charge_map_calls;
static int g_map_whole_calls;
static int g_reg_insert_calls;
static int g_reg_remove_calls;
static int g_unmap_pending_calls;
static int g_mapped_tables; /* scatterlists mapped now */
static int g_live_tables;   /* scatterlists allocated now */
static int g_discard_calls;
static int g_per_page_calls;
static u64 nv_rs_rmapi_extra_charge_need;
static bool nv_rs_rmapi_extra_charge_user_pinned;

static bool mock_out_of_memory(enum mock_oom_site site)
{
    if (g_oom_left == 0 || g_oom_site != site)
        return false;
    g_oom_left--;
    return true;
}

static struct nv_rs_rmapi_dma_map *nv_rs_rmapi_dma_map_alloc(u64 count)
{
    struct nv_rs_rmapi_dma_map *dm;

    if (mock_out_of_memory(OOM_MAP_ALLOC))
        return NULL;
    dm = calloc(1, sizeof(*dm) + (size_t)count * sizeof(dm->encoded[0]));
    assert(dm != NULL);
    return dm;
}

static struct device *nv_rs_rmapi_gpu_device_get(u32 gpu_id)
{
    (void)gpu_id;
    if (g_active_dev)
        g_active_dev->refcnt++;
    return g_active_dev;
}

static void nv_rs_rmapi_gpu_ensure_default_dma(u32 gpu_id)
{
    (void)gpu_id;
}

static bool nv_rs_rmapi_gpu_device_live(u32 gpu_id, struct device *dev)
{
    (void)gpu_id;
    return dev != NULL && dev == g_active_dev && !g_dev_gone;
}

static struct nv_rs_rmapi_alloc *nv_rs_rmapi_alloc_find(u64 token)
{
    if (g_active_alloc && g_active_alloc->token == token)
        return g_active_alloc;
    return NULL;
}

static struct nv_rs_rmapi_dma_map *nv_rs_dma_reg_find(const struct nv_rs_rmapi_alloc *alloc,
                                                     u32 gpu_id, struct device *dev)
{
    if (g_reg_dm && g_reg_dm->alloc_token == alloc->token &&
        g_reg_dm->gpu_id == gpu_id && g_reg_dm->dev == dev)
        return g_reg_dm;
    return NULL;
}

static int nv_rs_rmapi_has_pending_dma_unmap_budget_locked(const struct nv_rs_rmapi_alloc *alloc,
                                                           u64 start, u64 count, size_t *budget)
{
    (void)alloc; (void)budget;
    return start < g_pending_end && start + count > g_pending_first ? g_pending_unmap_rc : 0;
}

static u32 nv_rs_rmapi_dma_can_admit_range_budget_locked(const struct nv_rs_rmapi_alloc *alloc,
                                                         struct nv_rs_rmapi_dma_map *exclude,
                                                         u64 start, u64 count,
                                                         bool needs_sync, size_t *budget)
{
    (void)exclude; (void)budget;
    if (g_admit_rc != 0)
        return g_admit_rc;
    /* Simulate full-allocation sorted-PFN index budget exhaustion for sync-required whole-range
     * admission (`start == 0 && count == alloc->count`), while subrange admission succeeds. */
    if (needs_sync && start == 0 && count == alloc->count && g_whole_sync_admit_rc != 0)
        return g_whole_sync_admit_rc;
    return 0;
}

static u64 nv_rs_rmapi_dma_array_pages(u64 count)
{
    return count ? 3 : 0;
}

static u64 nv_rs_rmapi_total_pool_pages(void) { return 0; }
static u64 nv_rs_rmapi_total_max_pages(void) { return 1024; }
static u64 nv_rs_rmapi_memory_max_pages(void) { return 1024; }

static bool nv_rs_alloc_reg_charge_map(u64 token, u64 map_pages, bool pinned,
                                       u64 pool, u64 total_max, u64 mem_max, u64 *reserved)
{
    (void)pinned; (void)pool; (void)total_max; (void)mem_max;
    g_charge_map_calls++;
    if (mock_out_of_memory(OOM_CHARGE_MAP))
        return false;
    assert(token != 0);
    assert(g_charged_reserved == 0 || g_charged_token == token);
    g_charged_token = token;
    g_last_charged_token = token;
    *reserved = 1;
    g_charged_reserved += 1;
    g_charged_fresh += map_pages - 1;
    return true;
}

static u64 nv_rs_alloc_reg_map_fresh_need(u64 token, u64 map_pages)
{
    (void)token; (void)map_pages;
    return 0;
}

static bool nv_rs_rmapi_pool_fit_fresh(u64 fresh, bool pinned)
{
    (void)fresh; (void)pinned;
    return false;
}

static void nv_rs_alloc_reg_uncharge_extra(u64 pages, bool pinned)
{
    (void)pinned;
    assert(pages <= g_charged_fresh);
    g_charged_fresh -= pages;
}

static void nv_rs_alloc_reg_return_map_charge(u64 token, u64 pages, bool pinned)
{
    (void)pinned;
    assert(token != 0 && token == g_charged_token);
    assert(pages <= g_charged_reserved);
    g_return_map_charge_calls++;
    g_returned_token = token;
    g_charged_reserved -= pages;
    if (g_charged_reserved == 0)
        g_charged_token = 0;
}

static int nv_rs_rmapi_alloc_dma_dir(const struct nv_rs_rmapi_alloc *alloc)
{
    (void)alloc;
    return 0;
}

/* What the production `nv_rs_rmapi_dma_map_whole` works on. */
static int sg_alloc_table_from_pages_segment(struct sg_table *sgt, struct page **pages, unsigned int count,
                                             unsigned int offset, unsigned long size,
                                             unsigned int max_segment, unsigned int gfp)
{
    (void)pages; (void)max_segment; (void)gfp;
    assert(offset == 0 && size == (unsigned long)count << PAGE_SHIFT);
    g_map_whole_calls++;
    if (g_whole_mode == WHOLE_FAIL)
        return -1;
    if (g_whole_mode == WHOLE_SINGLE_SG) {
        g_mock_nents = 1;
        g_mock_sgl[0].dma_address = 0x80000000ULL;
        g_mock_sgl[0].dma_length = (unsigned int)size;
    } else if (g_whole_mode == WHOLE_MULTI_SG) {
        /* split evenly across 2 non-adjacent DMA segments */
        assert(count >= 4 && count % 2 == 0);
        g_mock_nents = 2;
        g_mock_sgl[0].dma_address = 0x40000000ULL;
        g_mock_sgl[1].dma_address = 0x50000000ULL;
        g_mock_sgl[0].dma_length = g_mock_sgl[1].dma_length = (unsigned int)(size / 2);
    }
    sgt->sgl = g_mock_sgl;
    sgt->nents = g_mock_nents;
    sgt->orig_nents = g_mock_nents;
    g_live_tables++;
    return 0;
}

static int dma_map_sgtable(struct device *dev, struct sg_table *sgt, int dir, unsigned long attrs)
{
    (void)dev; (void)sgt; (void)dir; (void)attrs;
    g_mapped_tables++;
    return 0;
}

static u32 nv_rs_dma_reg_insert(const struct nv_rs_rmapi_alloc *alloc, u32 gpu_id,
                                struct device *dev, struct nv_rs_rmapi_dma_map *dm,
                                bool needs_sync)
{
    (void)alloc; (void)gpu_id; (void)dev; (void)needs_sync;
    g_reg_insert_calls++;
    if (mock_out_of_memory(OOM_REG_INSERT))
        return NV_RS_STATUS_NO_MEMORY;
    assert(g_reg_dm == NULL);
    g_reg_dm = dm;
    return 0;
}

static void nv_rs_dma_reg_remove(const struct nv_rs_rmapi_alloc *alloc, u32 gpu_id,
                                 struct device *dev)
{
    (void)alloc; (void)gpu_id; (void)dev;
    g_reg_remove_calls++;
    g_reg_dm = NULL;
}

static void nv_rs_dma_reg_clear_needs_sync(const struct nv_rs_rmapi_alloc *alloc, u32 gpu_id,
                                           struct device *dev)
{
    (void)alloc; (void)gpu_id; (void)dev;
}

/* No mapping of this harness gets the guard page of SD-26 (test_rmapi_amdv1_nl7_guard.py covers those). */
static bool nv_rs_rmapi_dma_try_pad_amdv1_sgt(struct nv_rs_rmapi_dma_map *dm, struct page **pages, u64 *bytes_nl7_out)
{
    (void)dm; (void)pages;
    *bytes_nl7_out = 0;
    return false;
}

static void __free_page(struct page *page)
{
    (void)page;
    assert(!"no guard page");
}

/* What the production cleanup (`nv_rs_rmapi_dma_map_unmap_pending_unlock` and its callees) works on. */
static struct list_head nv_rs_rmapi_pending_unmap_list = {
    &nv_rs_rmapi_pending_unmap_list, &nv_rs_rmapi_pending_unmap_list
};
static u32 nv_rs_rmapi_total_pending_dma_unmaps;
static bool nv_rs_rmapi_pending_unmap_had_busy;
#define WARN_ON_ONCE(cond) assert(!(cond))

static void dma_unmap_sgtable(struct device *dev, struct sg_table *sgt, int dir, unsigned long attrs)
{
    (void)dir;
    assert(dev->refcnt > 1 && sgt->nents != 0 && attrs == DMA_ATTR_SKIP_CPU_SYNC);
    if (nv_rs_rmapi_alloc_lock.locked) {
        /* `nv_rs_rmapi_dma_map_whole` or `nv_rs_rmapi_dma_unmap_whole_discard` drops a table that is not used, before
         * anyone else can see the record */
        assert(nv_rs_rmapi_total_pending_dma_unmaps == 0 && g_reg_dm == NULL && g_mapped_tables == 1);
        g_mapped_tables--;
        return;
    }
    /* unlocked, and visible to lookups that would alias these pages */
    assert(nv_rs_rmapi_alloc_lock.locked == 0 && nv_rs_rmapi_total_pending_dma_unmaps == 1);
    assert(nv_rs_rmapi_pending_unmap_list.next != &nv_rs_rmapi_pending_unmap_list);
    assert(g_mapped_tables == 1);
    g_mapped_tables--;
}

static void sg_free_table(struct sg_table *sgt)
{
    assert(sgt->sgl == g_mock_sgl && g_live_tables > 0);
    sgt->sgl = NULL; /* all the kernel clears; g_mock_sgl is static */
    g_live_tables--;
}

static bool nv_rs_alloc_reg_retain_ptr(struct nv_rs_rmapi_alloc *alloc)
{
    alloc->refs++;
    return true;
}

static bool nv_rs_alloc_reg_put_ptr(struct nv_rs_rmapi_alloc *alloc, u64 *charge)
{
    (void)charge;
    assert(alloc->refs > 0);
    alloc->refs--;
    return false;
}

static void nv_rs_rmapi_alloc_destroy(struct nv_rs_rmapi_alloc *alloc, u64 charge)
{
    (void)alloc; (void)charge;
    assert(!"the registry still holds the allocation");
}

static void nv_rs_rmapi_pending_unmap_wake(bool kick_events)
{
    assert(!kick_events);
}

static bool nv_rs_rmapi_extra_charge_try_reclaim(u32 rc, int *attempt, u64 fresh_map,
                                                 bool dm_pinned, u64 extra_need,
                                                 bool extra_pinned)
{
    (void)rc; (void)attempt; (void)fresh_map; (void)dm_pinned;
    (void)extra_need; (void)extra_pinned;
    return false;
}

static dma_addr_t dma_map_page(struct device *dev, struct page *page, size_t off,
                               size_t size, int dir)
{
    (void)dev; (void)off; (void)dir;
    g_mapped_page_bytes += size;
    return g_page_dma_set ? g_page_dma : page_to_phys(page);
}

static bool dma_mapping_error(struct device *dev, dma_addr_t addr)
{
    (void)dev; (void)addr;
    return false;
}

static void dma_unmap_page_attrs(struct device *dev, dma_addr_t addr, size_t size,
                                 int dir, unsigned long attrs)
{
    (void)dev; (void)dir; (void)attrs;
    assert(size <= g_mapped_page_bytes && (!g_page_dma_set || addr == g_page_dma));
    g_mapped_page_bytes -= size;
}

static u32 nv_rs_rmapi_dma_mark_needs_sync_range_peers_locked(
    const struct nv_rs_rmapi_alloc *alloc, u32 gpu_id, struct nv_rs_rmapi_dma_map *dm,
    u64 start, u64 count, unsigned long *bits, size_t *budget)
{
    (void)alloc; (void)gpu_id; (void)dm; (void)start; (void)count; (void)bits; (void)budget;
    return 0;
}

/* The scalar lookup's variants of the helpers above. */
static int nv_rs_rmapi_has_pending_dma_unmap_locked(const struct nv_rs_rmapi_alloc *alloc, u64 start, u64 count)
{
    return nv_rs_rmapi_has_pending_dma_unmap_budget_locked(alloc, start, count, NULL);
}

static u32 nv_rs_rmapi_dma_can_admit_range_locked(const struct nv_rs_rmapi_alloc *alloc,
                                                  struct nv_rs_rmapi_dma_map *exclude,
                                                  u64 start, u64 count, bool needs_sync)
{
    return nv_rs_rmapi_dma_can_admit_range_budget_locked(alloc, exclude, start, count, needs_sync, NULL);
}

static u32 nv_rs_rmapi_dma_mark_needs_sync_range_locked(const struct nv_rs_rmapi_alloc *alloc, u32 gpu_id,
                                                        struct nv_rs_rmapi_dma_map *dm, u64 start, u64 count)
{
    return nv_rs_rmapi_dma_mark_needs_sync_range_peers_locked(alloc, gpu_id, dm, start, count, NULL, NULL);
}

static u64 nv_rs_rmapi_dma_sg_pages(u64 count) { return count ? 1 : 0; }
static u64 nv_rs_rmapi_dma_map_pages(u64 count)
{
    return nv_rs_rmapi_dma_array_pages(count) + nv_rs_rmapi_dma_sg_pages(count);
}

static void nv_rs_rmapi_dma_map_note_page_mapped(struct nv_rs_rmapi_dma_map *dm,
                                                 const struct nv_rs_rmapi_alloc *alloc, u64 page)
{
    (void)alloc; (void)page;
    dm->mapped_pages_count++;
}

static void nv_rs_rmapi_dma_map_drop_pfn_bits(struct nv_rs_rmapi_dma_map *dm)
{
    (void)dm;
}

static u32 nv_rs_rmapi_os_page_dma_batch_per_page_locked(
    const struct nv_rs_rmapi_alloc *alloc, u32 gpu_id, struct nv_rs_rmapi_dma_map *dm,
    u64 start_page, u64 count, u64 *dmas_out, bool created,
    unsigned long *newly_mapped_bits, u64 *newly_mapped_count, size_t *scan_budget)
{
    u64 i;
    (void)gpu_id; (void)newly_mapped_bits; (void)newly_mapped_count;
    g_per_page_calls++;
    /* On a record that already exists production checks every page it maps. This mock checks the request at once, so
     * production's unwind of the pages mapped before the conflict is not covered here. */
    if (!created && nv_rs_rmapi_has_pending_dma_unmap_budget_locked(alloc, start_page, count, scan_budget))
        return NV_RS_STATUS_BUSY_RETRY;
    if (g_per_page_rc != 0)
        return g_per_page_rc;
    for (i = 0; i < count; i++) {
        u64 addr = 0x90000000ULL + ((start_page + i) << PAGE_SHIFT);
        dm->encoded[start_page + i] = addr + 1;
        dmas_out[i] = addr;
    }
    return 0;
}
"""

# From here on a call of the cleanup or of the discard is counted; a macro does not expand inside itself.
COUNT_CLEANUPS = r"""
#define nv_rs_rmapi_dma_map_unmap_pending_unlock(alloc, dm, attrs) \
    (g_unmap_pending_calls++, nv_rs_rmapi_dma_map_unmap_pending_unlock(alloc, dm, attrs))
#define nv_rs_rmapi_dma_unmap_whole_discard(dm) (g_discard_calls++, nv_rs_rmapi_dma_unmap_whole_discard(dm))
"""

HARNESS_MAIN = r"""
static struct nv_rs_rmapi_dma_map *alloc_dm(u64 count)
{
    struct nv_rs_rmapi_dma_map *dm = nv_rs_rmapi_dma_map_alloc(count);
    dm->count = count;
    return dm;
}

static void reset_probes(u64 bounce_pfn)
{
    g_sync_probe_calls = 0;
    g_bounce_pfn = bounce_pfn;
    memset(g_last_addrs, 0, sizeof(g_last_addrs));
    memset(g_last_pfns, 0, sizeof(g_last_pfns));
    memset(g_last_offs, 0, sizeof(g_last_offs));
}

static void reset_lifecycle(struct device *dev, struct nv_rs_rmapi_alloc *alloc)
{
    if (g_reg_dm) {
        put_device(g_reg_dm->dev);
        free(g_reg_dm);
        g_reg_dm = NULL;
    }
    g_active_dev = dev;
    g_active_alloc = alloc;
    g_whole_mode = WHOLE_SINGLE_SG;
    g_oom_left = 0;
    g_charged_fresh = 0;
    g_charged_reserved = 0;
    g_charged_token = 0;
    g_last_charged_token = 0;
    g_returned_token = 0;
    g_return_map_charge_calls = 0;
    g_per_page_rc = 0;
    g_pending_unmap_rc = 0;
    g_pending_first = 0;
    g_pending_end = U64_MAX;
    g_whole_sync_admit_rc = 0;
    g_admit_rc = 0;
    g_dev_gone = false;
    g_page_dma_set = false;
    g_mapped_page_bytes = 0;
    g_charge_map_calls = 0;
    g_map_whole_calls = 0;
    g_reg_insert_calls = 0;
    g_reg_remove_calls = 0;
    g_unmap_pending_calls = 0;
    g_mapped_tables = 0;
    g_live_tables = 0;
    g_discard_calls = 0;
    g_per_page_calls = 0;
}

enum { TABLE_PAGES = 8 };
#define P(n) ((u64)(n) << PAGE_SHIFT)
#define SEG  0x80000000ULL

/* The address contract: a range of a record's single DMA segment at `base`, through every lookup. */
static const struct {
    u64 base, record_pages, start, count;
    u32 rc;
} span_cases[] = {
    { SEG, 8, 0, 8, 0 },
    { SEG, 8, 0, 1, 0 },
    { SEG, 8, 3, 4, 0 },
    { SEG, 8, 7, 1, 0 },
    { 0, 8, 0, 8, 0 },
    /* no pages */
    { SEG, 8, 0, 0, NV_RS_STATUS_INVALID_ARGUMENT },
    { SEG, 8, 8, 0, NV_RS_STATUS_INVALID_ARGUMENT },
    /* outside the allocation, also where start + count or start << PAGE_SHIFT wraps */
    { SEG, 8, 0, 9, NV_RS_STATUS_INVALID_ARGUMENT },
    { SEG, 8, 7, 2, NV_RS_STATUS_INVALID_ARGUMENT },
    { SEG, 8, 8, 1, NV_RS_STATUS_INVALID_ARGUMENT },
    { SEG, 8, 9, 1, NV_RS_STATUS_INVALID_ARGUMENT },
    { SEG, 8, 1, U64_MAX, NV_RS_STATUS_INVALID_ARGUMENT },
    { SEG, 8, U64_MAX, 1, NV_RS_STATUS_INVALID_ARGUMENT },
    { SEG, 8, U64_MAX, U64_MAX, NV_RS_STATUS_INVALID_ARGUMENT },
    { SEG, 8, 1ULL << 52, 1, NV_RS_STATUS_INVALID_ARGUMENT },
    /* inside the allocation, outside the record */
    { SEG, 4, 3, 1, 0 },
    { SEG, 4, 3, 2, NV_RS_STATUS_INVALID_ARGUMENT },
    { SEG, 4, 4, 1, NV_RS_STATUS_INVALID_ARGUMENT },
    /* the end of the range is the last address that fits */
    { 0 - P(9), 8, 0, 8, 0 },
    { 0 - P(9), 8, 7, 1, 0 },
    { 0 - P(8), 8, 0, 7, 0 },
    { 0 - P(8), 8, 6, 1, 0 },
    /* the end is 2^64 */
    { 0 - P(8), 8, 0, 8, NV_RS_STATUS_INVALID_ADDRESS },
    { 0 - P(8), 8, 7, 1, NV_RS_STATUS_INVALID_ADDRESS },
    { 0 - P(1), 8, 0, 1, NV_RS_STATUS_INVALID_ADDRESS },
    /* the start wraps: to 0, and to an aligned address behind it */
    { 0 - P(1), 8, 1, 1, NV_RS_STATUS_INVALID_ADDRESS },
    { 0 - P(1), 8, 5, 2, NV_RS_STATUS_INVALID_ADDRESS },
    /* only the end wraps */
    { 0 - P(4), 8, 2, 4, NV_RS_STATUS_INVALID_ADDRESS },
    /* not page-aligned */
    { SEG + 1, 8, 0, 1, NV_RS_STATUS_INVALID_ADDRESS },
    { SEG + 0x800, 8, 3, 4, NV_RS_STATUS_INVALID_ADDRESS },
    { SEG + 0x800, 8, 8, 1, NV_RS_STATUS_INVALID_ARGUMENT },
};

/* The scatterlists a whole-allocation mapping can come back with. One that does not give every page an address is
 * dropped, and the pages are mapped one by one. */
static const struct {
    struct scatterlist seg[2];
    unsigned int nents;
    bool used;
    u32 probe_rc;
} table_cases[] = {
    { { { SEG, P(8) } }, 1, true, 0 },
    { { { SEG, P(9) } }, 1, true, 0 },
    { { { 0 - P(9), P(8) } }, 1, true, 0 },
    { { { 0 - P(8), P(8) } }, 1, false, NV_RS_STATUS_NOT_SUPPORTED },
    { { { 0 - P(1), P(8) } }, 1, false, NV_RS_STATUS_NOT_SUPPORTED },
    { { { SEG + 0x800, P(8) } }, 1, false, NV_RS_STATUS_NOT_SUPPORTED },
    { { { SEG, P(7) } }, 1, false, NV_RS_STATUS_NOT_SUPPORTED },
    { { { SEG, P(7) + 0x800 } }, 1, false, NV_RS_STATUS_NOT_SUPPORTED },
    { { { SEG, P(8) + 0x800 } }, 1, false, NV_RS_STATUS_NOT_SUPPORTED },
    { { { SEG, P(4) }, { 2 * SEG, P(4) } }, 2, true, NV_RS_STATUS_NOT_SUPPORTED },
    { { { SEG, P(4) }, { 0 - P(5), P(4) } }, 2, true, NV_RS_STATUS_NOT_SUPPORTED },
    { { { SEG, P(4) }, { 0 - P(1), P(4) } }, 2, false, NV_RS_STATUS_NOT_SUPPORTED },
    { { { SEG, P(4) }, { 2 * SEG + 8, P(4) } }, 2, false, NV_RS_STATUS_NOT_SUPPORTED },
    { { { SEG, P(4) }, { 2 * SEG, P(3) + 0x800 } }, 2, false, NV_RS_STATUS_NOT_SUPPORTED },
    { { { SEG, P(4) + 0x800 }, { 2 * SEG, P(4) } }, 2, false, NV_RS_STATUS_NOT_SUPPORTED },
    { { { SEG, P(8) }, { 2 * SEG, 0x800 } }, 2, false, NV_RS_STATUS_NOT_SUPPORTED },
    { { { SEG, 0 }, { 2 * SEG, P(8) } }, 2, false, NV_RS_STATUS_NOT_SUPPORTED },
    { { { SEG, P(8) }, { 2 * SEG, 0 } }, 2, false, NV_RS_STATUS_NOT_SUPPORTED },
};

/* The statuses decided before a record is read. */
enum refusal {
    NO_OUTPUT, UNKNOWN_TOKEN, IMPORTED, IMPORTED_BY_OTHER_GPU, NO_DEVICE, DEVICE_GONE, SYNC_CONFLICT,
};
static const struct {
    enum refusal why;
    u32 probe_rc, batch_rc;
} refusal_cases[] = {
    { NO_OUTPUT, NV_RS_STATUS_INVALID_ARGUMENT, NV_RS_STATUS_INVALID_ARGUMENT },
    { UNKNOWN_TOKEN, NV_RS_STATUS_INVALID_ARGUMENT, NV_RS_STATUS_INVALID_ARGUMENT },
    { IMPORTED, NV_RS_STATUS_NOT_SUPPORTED, 0 },
    { IMPORTED_BY_OTHER_GPU, NV_RS_STATUS_INVALID_ARGUMENT, NV_RS_STATUS_INVALID_ARGUMENT },
    { NO_DEVICE, NV_RS_STATUS_NOT_SUPPORTED, 0 },
    { DEVICE_GONE, NV_RS_STATUS_INVALID_ARGUMENT, NV_RS_STATUS_INVALID_ARGUMENT },
    { SYNC_CONFLICT, NV_RS_STATUS_NOT_SUPPORTED, NV_RS_STATUS_NOT_SUPPORTED },
};

enum record_kind { RECORD_SG, RECORD_CONTIGUOUS, RECORD_COHERENT, RECORD_KINDS };
#define CANARY 0xfeedfacecafebeefULL

static void check_span_cases(struct device *dev, struct nv_rs_rmapi_alloc *alloc)
{
    for (size_t c = 0; c < ARRAY_SIZE(span_cases); c++) {
        const u64 base = span_cases[c].base, start = span_cases[c].start, count = span_cases[c].count;
        const u64 first = base + P(start);
        const u32 want = span_cases[c].rc;

        for (int kind = 0; kind < RECORD_KINDS; kind++) {
            struct scatterlist segment = { base, (unsigned int)P(span_cases[c].record_pages) };
            u64 one = CANARY, out[TABLE_PAGES];
            struct nv_rs_rmapi_dma_map *dm;
            u32 rc = 99;

            reset_lifecycle(dev, alloc);
            dm = alloc_dm(TABLE_PAGES);
            dm->dev = nv_rs_rmapi_gpu_device_get(0);
            dm->alloc_token = alloc->token;
            dm->count = kind == RECORD_COHERENT ? 1 : span_cases[c].record_pages;
            if (kind == RECORD_SG) {
                dm->sg_mapped = true;
                dm->sgt = (struct sg_table){ .sgl = &segment, .nents = 1, .orig_nents = 1 };
            } else {
                dm->contiguous = kind == RECORD_CONTIGUOUS;
                dm->map_bytes = kind == RECORD_COHERENT ? P(span_cases[c].record_pages) : 0;
                for (u64 i = 0; i < dm->count; i++)
                    dm->encoded[i] = base + P(i) + 1;
            }
            g_reg_dm = dm;

            assert(nv_rs_rmapi_dma_try_single_span(dm, start, count, &one, &rc));
            assert(rc == want && one == (want ? CANARY : first));

            one = CANARY;
            assert(nv_rs_rmapi_os_dma_single_seg(0, alloc->token, start, count, &one) == want);
            assert(one == (want ? CANARY : first));

            for (int peek = 0; peek < 2; peek++) {
                for (u64 i = 0; i < TABLE_PAGES; i++)
                    out[i] = CANARY;
                rc = peek ? nv_rs_rmapi_os_page_dma_peek_batch(0, alloc->token, start, count, out) :
                            nv_rs_rmapi_os_page_dma_batch(0, alloc->token, start, count, out);
                assert(rc == want);
                for (u64 i = 0; i < TABLE_PAGES; i++)
                    assert(out[i] == (!want && i < count ? first + P(i) : CANARY));
            }
            if (count == 1) {
                one = CANARY;
                assert(nv_rs_rmapi_os_page_dma(0, alloc->token, start, &one) == want);
                assert(one == (want ? CANARY : first));
            }
            /* the record that was there is still there */
            assert(g_reg_dm == dm && g_reg_remove_calls == 0 && g_charge_map_calls == 0);
            assert(dev->refcnt == 2 && nv_rs_rmapi_alloc_lock.locked == 0);
        }
    }
}

static void check_table_cases(struct device *dev, struct nv_rs_rmapi_alloc *alloc)
{
    for (size_t c = 0; c < ARRAY_SIZE(table_cases); c++) {
        const bool used = table_cases[c].used;
        u64 one = CANARY, out[TABLE_PAGES];
        u32 rc;

        reset_lifecycle(dev, alloc);
        reset_probes(U64_MAX);
        g_whole_mode = WHOLE_GIVEN;
        g_mock_nents = table_cases[c].nents;
        memcpy(g_mock_sgl, table_cases[c].seg, sizeof(g_mock_sgl));

        rc = nv_rs_rmapi_os_dma_single_seg(0, alloc->token, 0, TABLE_PAGES, &one);
        assert(rc == table_cases[c].probe_rc && one == (rc ? CANARY : table_cases[c].seg[0].dma_address));
        assert((g_reg_dm != NULL) == used && g_mapped_tables == used && dev->refcnt == 1 + used);
        assert(g_live_tables == used);
        assert(g_charged_fresh == (used ? 2 : 0) && g_charged_reserved == used);

        assert(nv_rs_rmapi_os_page_dma_batch(0, alloc->token, 0, TABLE_PAGES, out) == 0);
        assert(g_map_whole_calls == (used ? 1 : 2) && g_per_page_calls == !used);
        assert(g_reg_dm != NULL && g_reg_dm->sg_mapped == used && g_mapped_tables == used);
        for (u64 i = 0, seg = 0, left = 0, addr = 0; used && i < TABLE_PAGES; i++, left--, addr += PAGE_SIZE) {
            if (left == 0) {
                addr = table_cases[c].seg[seg].dma_address;
                left = table_cases[c].seg[seg++].dma_length >> PAGE_SHIFT;
            }
            assert(out[i] == addr);
        }
    }
}

static void check_refusal_cases(struct device *dev, struct nv_rs_rmapi_alloc *alloc)
{
    static u64 imported[TABLE_PAGES];

    for (size_t c = 0; c < ARRAY_SIZE(refusal_cases); c++) {
        const enum refusal why = refusal_cases[c].why;
        const u64 token = alloc->token + (why == UNKNOWN_TOKEN);
        u64 one = CANARY, out[TABLE_PAGES];

        reset_lifecycle(why == NO_DEVICE ? NULL : dev, alloc);
        g_dev_gone = why == DEVICE_GONE;
        g_admit_rc = why == SYNC_CONFLICT ? NV_RS_STATUS_NOT_SUPPORTED : 0;
        alloc->external_dma = why == IMPORTED || why == IMPORTED_BY_OTHER_GPU;
        alloc->external_gpu_id = why == IMPORTED_BY_OTHER_GPU;
        alloc->external_dma_addrs = imported;
        assert(nv_rs_rmapi_os_dma_single_seg(0, token, 0, TABLE_PAGES, why == NO_OUTPUT ? NULL : &one) ==
               refusal_cases[c].probe_rc);
        assert(one == CANARY);
        assert(nv_rs_rmapi_os_page_dma_batch(0, token, 0, TABLE_PAGES, why == NO_OUTPUT ? NULL : out) ==
               refusal_cases[c].batch_rc);
        assert(g_reg_dm == NULL && g_charge_map_calls == 0 && g_map_whole_calls == 0);
        assert(dev->refcnt == 1 && nv_rs_rmapi_alloc_lock.locked == 0);
    }
    alloc->external_dma = false;
    alloc->external_dma_addrs = NULL;
}

/* A physically contiguous allocation whose one `dma_map_page` ends at 2^64: page 0 has an address, the last page has
 * none. A lookup that made the record for the refused range takes it down again. */
static void check_contiguous_creation(struct device *dev, struct nv_rs_rmapi_alloc *alloc)
{
    static const struct { u64 start, count; u32 rc; } cases[] = {
        { 0, TABLE_PAGES, NV_RS_STATUS_INVALID_ADDRESS },
        { TABLE_PAGES - 1, 1, NV_RS_STATUS_INVALID_ADDRESS },
        { 0, 1, 0 },
    };

    alloc->contiguous = true;
    for (size_t c = 0; c < ARRAY_SIZE(cases); c++) {
        for (int scalar = 0; scalar < 1 + (cases[c].count == 1); scalar++) {
            const bool kept = cases[c].rc == 0;
            u64 out[TABLE_PAGES] = { CANARY };
            u32 rc;

            reset_lifecycle(dev, alloc);
            reset_probes(U64_MAX);
            g_whole_mode = WHOLE_FAIL;
            g_page_dma_set = true;
            g_page_dma = 0 - P(TABLE_PAGES);
            rc = scalar ? nv_rs_rmapi_os_page_dma(0, alloc->token, cases[c].start, out) :
                          nv_rs_rmapi_os_page_dma_batch(0, alloc->token, cases[c].start, cases[c].count, out);
            assert(rc == cases[c].rc && out[0] == (rc ? CANARY : g_page_dma));
            assert((g_reg_dm != NULL) == kept && dev->refcnt == 1 + kept);
            assert(g_mapped_page_bytes == (kept ? P(TABLE_PAGES) : 0));
            assert(kept || (g_charged_fresh == 0 && g_charged_reserved == 0));
        }
    }
    alloc->contiguous = false;
}

/* A discarded record holds nothing of its scatterlist, also not that every page of it was found clean: with other pages
 * bounced, the next mapping of the same record is walked again. */
static void check_discard(struct device *dev, struct nv_rs_rmapi_alloc *alloc)
{
    struct nv_rs_rmapi_dma_map *dm;

    reset_lifecycle(dev, alloc);
    dev->dma_need_sync = true;
    dm = alloc_dm(TABLE_PAGES);
    dm->dev = nv_rs_rmapi_gpu_device_get(0);
    mutex_lock(&nv_rs_rmapi_alloc_lock);

    g_whole_mode = WHOLE_MULTI_SG;
    reset_probes(U64_MAX);
    assert(nv_rs_rmapi_dma_map_whole(dm, alloc->pages) && g_mapped_tables == 1);
    assert(!nv_rs_dma_check_whole_sg_sync(alloc, dm) && dm->sg_sync_verified);
    dm->needs_sync = true;

    for (int again = 0; again < 2; again++) { /* a record without a scatterlist is left alone */
        nv_rs_rmapi_dma_unmap_whole_discard(dm);
        assert(g_mapped_tables == 0 && g_live_tables == 0 && !dm->sg_mapped && !dm->needs_sync && !dm->sg_sync_verified);
        assert(dm->sgt.sgl == NULL && dm->sgt.nents == 0);
        for (u64 i = 0; i < TABLE_PAGES; i++)
            assert(dm->encoded[i] == 0);
    }

    reset_probes(alloc->pages[TABLE_PAGES - 1]->pfn);
    assert(nv_rs_rmapi_dma_map_whole(dm, alloc->pages));
    assert(nv_rs_dma_check_whole_sg_sync(alloc, dm) && g_sync_probe_calls == TABLE_PAGES);

    nv_rs_rmapi_dma_unmap_whole_discard(dm);
    mutex_unlock(&nv_rs_rmapi_alloc_lock);
    put_device(dm->dev);
    free(dm);
    dev->dma_need_sync = false;
}

int main(void)
{
    struct pci_dev pdev;
    memset(&pdev, 0, sizeof(pdev));
    pdev.dev.coherent = true;
    pdev.dev.swiotlb_force_bounce = false;
    pdev.dev.is_pci = true;
    pdev.dev.dma_need_sync = false;
    pdev.dev.refcnt = 1;
    pdev.untrusted = false;

    /* 1. `nv_rs_dev_dma_skip_sync_safe` predicate matrix. */
#ifdef NV_RS_HAVE_DMA_DEV_NEED_SYNC
    assert(nv_rs_dev_dma_skip_sync_safe(&pdev.dev) == true);
    pdev.dev.dma_need_sync = true;
    assert(nv_rs_dev_dma_skip_sync_safe(&pdev.dev) == false);
    pdev.dev.dma_need_sync = false;
#else
    assert(nv_rs_dev_dma_skip_sync_safe(&pdev.dev) == false);
#endif
    assert(nv_rs_dev_dma_skip_sync_safe(NULL) == false);
    pdev.dev.coherent = false;
    assert(nv_rs_dev_dma_skip_sync_safe(&pdev.dev) == false);
    pdev.dev.coherent = true;
    pdev.dev.swiotlb_force_bounce = true;
    assert(nv_rs_dev_dma_skip_sync_safe(&pdev.dev) == false);
    pdev.dev.swiotlb_force_bounce = false;
    pdev.untrusted = true;
    assert(nv_rs_dev_dma_skip_sync_safe(&pdev.dev) == false);
    pdev.untrusted = false;

    /* 2. Sync-check invariant: O(1) when kernel guarantees `!dma_dev_need_sync(dev)` or
     *    after full creation-time verification (`sg_sync_verified`), and full walk detecting
     *    any bounced interior page (`0x10000ULL + 512`) whenever `dma_dev_need_sync(dev)` is
     *    true (enforced by Linux SWIOTLB via `dma_reset_need_sync(dev)`) or on pre-6.10. */
    enum { N_PAGES = 1024 };
    struct page backing[N_PAGES];
    struct page *page_ptrs[N_PAGES];
    for (u64 i = 0; i < N_PAGES; i++) {
        backing[i].pfn = 0x10000ULL + i;
        page_ptrs[i] = &backing[i];
    }
    struct nv_rs_rmapi_alloc alloc = {
        .token = 0x42,
        .count = N_PAGES,
        .pages = page_ptrs,
    };
    struct scatterlist sgl_one[1] = {
        { .dma_address = 0x80000000ULL, .dma_length = N_PAGES * PAGE_SIZE },
    };
    struct nv_rs_rmapi_dma_map *dm = alloc_dm(N_PAGES);
    dm->dev = &pdev.dev;
    dm->sg_mapped = true;
    dm->sgt.sgl = sgl_one;
    dm->sgt.nents = 1;
    dm->sgt.orig_nents = 1;

    /* 2a. Interior page bounced (`0x10000ULL + 512`): SWIOTLB clears `dma_skip_sync`, so
     *     `dma_dev_need_sync(dev) == true`. Must walk and catch interior page 512! */
    pdev.dev.dma_need_sync = true;
    reset_probes(0x10000ULL + 512);
    assert(nv_rs_dma_check_whole_sg_sync(&alloc, dm) == true);
    assert(g_sync_probe_calls == 513);
    assert(dm->sg_sync_verified == false);

    /* The live mapping keeps its bounced page when a raised DMA mask sets the skip-sync flag again. */
    dm->needs_sync = true;
    pdev.dev.dma_need_sync = false;
    for (u64 pg = 511; pg <= 512; pg++) {
        struct nv_rs_dma_check_ctx bounced = {
            .alloc = &alloc, .offset = pg << PAGE_SHIFT, .length = 8, .needs_sync = false,
        };

        reset_probes(0x10000ULL + 512);
        nv_rs_dma_check_needs_sync(dm, &bounced);
        assert(bounced.needs_sync == (pg == 512) && g_sync_probe_calls == 1);
    }
    dm->needs_sync = false;

    /* 2b. Clean single-SG on skip-sync device (6.10+) vs full-walk + cached O(1) (pre-6.10). */
    pdev.dev.dma_need_sync = false;
    reset_probes(U64_MAX);
    assert(nv_rs_dma_check_whole_sg_sync(&alloc, dm) == false);
    assert(dm->sg_sync_verified == true);
#ifdef NV_RS_HAVE_DMA_DEV_NEED_SYNC
    assert(g_sync_probe_calls == 1 && g_last_pfns[0] == backing[0].pfn && g_last_addrs[0] == 0x80000000ULL);
#else
    assert(g_sync_probe_calls == N_PAGES);
#endif

    /* Subsequent sync checks on verified immutable SG are O(1) (0 probes) on ALL kernels. */
    struct nv_rs_dma_check_ctx ctx = {
        .alloc = &alloc,
        .offset = (3ULL << PAGE_SHIFT) + 0x123ULL,
        .length = 0x100ULL,
        .needs_sync = false,
    };
    reset_probes(0x10000ULL + 512);
    nv_rs_dma_check_needs_sync(dm, &ctx);
    assert(ctx.needs_sync == false);
    assert(g_sync_probe_calls == 0);

    /* 2c. Unverified single-SG under skip-sync still fails closed on a short sg_dma_len or a truncated alloc->count
     *     (an unaligned dma_base: PREDICATE_MAIN). */
    dm->sg_sync_verified = false;
    ctx.offset = 0;
    ctx.length = N_PAGES * PAGE_SIZE;
    sgl_one[0].dma_length = (N_PAGES - 1) * PAGE_SIZE;
    ctx.needs_sync = false;
    reset_probes(U64_MAX);
    nv_rs_dma_check_needs_sync(dm, &ctx);
#ifdef NV_RS_HAVE_DMA_DEV_NEED_SYNC
    assert(ctx.needs_sync == true);
    assert(g_sync_probe_calls == 0);
#endif
    sgl_one[0].dma_length = N_PAGES * PAGE_SIZE;

    alloc.count = 10;
    ctx.needs_sync = false;
    reset_probes(U64_MAX);
    nv_rs_dma_check_needs_sync(dm, &ctx);
    assert(ctx.needs_sync == true);
    alloc.count = N_PAGES;

    /* 2d. Multi-segment SG walks every page at creation time even when skip-sync is true,
     *     detecting an interior bounced page in segment 1, and caches clean multi-SG too. */
    struct scatterlist sgl_two[2] = {
        { .dma_address = 0x80000000ULL, .dma_length = 4 * PAGE_SIZE },
        { .dma_address = 0x90000000ULL, .dma_length = 4 * PAGE_SIZE },
    };
    dm->sgt.sgl = sgl_two;
    dm->sgt.nents = 2;
    dm->sgt.orig_nents = 2;
    dm->count = 8;
    dm->sg_sync_verified = false;
    alloc.count = 8;
    reset_probes(0x10000ULL + 5);
    assert(nv_rs_dma_check_whole_sg_sync(&alloc, dm) == true);
    assert(g_sync_probe_calls == 6);
    assert(dm->sg_sync_verified == false);

    reset_probes(U64_MAX);
    assert(nv_rs_dma_check_whole_sg_sync(&alloc, dm) == false);
    assert(g_sync_probe_calls == 8);
    assert(dm->sg_sync_verified == true);

    /* A later range check, here across the two segments, asks nothing about any page. */
    ctx.offset = 3 * PAGE_SIZE + 0x10;
    ctx.length = 2 * PAGE_SIZE;
    ctx.needs_sync = false;
    reset_probes(0x10000ULL + 4);
    nv_rs_dma_check_needs_sync(dm, &ctx);
    assert(ctx.needs_sync == false);
    assert(g_sync_probe_calls == 0);
    alloc.count = N_PAGES;

    /* 3. `nv_rs_rmapi_dma_try_single_span` & `nv_rs_rmapi_dma_read_mapped`. */
    u64 base = 0;
    u32 rc = 99;
    u64 out[8];

    dm->count = N_PAGES;
    dm->sgt.sgl = sgl_one;
    dm->sgt.nents = 1;
    assert(nv_rs_rmapi_dma_try_single_span(dm, 5, 4, &base, &rc) == true);
    assert(rc == 0 && base == 0x80000000ULL + (5ULL << PAGE_SHIFT));
    assert(nv_rs_rmapi_dma_read_mapped(dm, 5, 4, out, false, &rc) == true);
    assert(rc == 0);
    for (u64 i = 0; i < 4; i++)
        assert(out[i] == 0x80000000ULL + ((5ULL + i) << PAGE_SHIFT));

    assert(nv_rs_rmapi_dma_try_single_span(dm, N_PAGES - 1, 2, &base, &rc) == true);
    assert(rc == NV_RS_STATUS_INVALID_ARGUMENT);

    /* Multi-SG record with two non-adjacent DMA segments (even defensively with `contiguous` set)
     * MUST NOT take the arithmetic single-span fast path; it must read `dm->encoded[]` directly. */
    dm->sg_mapped = true;
    dm->contiguous = true;
    dm->sgt.sgl = sgl_two;
    dm->sgt.nents = 2;
    for (u64 i = 0; i < 4; i++)
        dm->encoded[i] = 0x40000000ULL + (i << PAGE_SHIFT) + 1;
    for (u64 i = 0; i < 4; i++)
        dm->encoded[4 + i] = 0x50000000ULL + (i << PAGE_SHIFT) + 1;
    assert(nv_rs_rmapi_dma_try_single_span(dm, 0, 8, &base, &rc) == false);
    assert(nv_rs_rmapi_dma_read_mapped(dm, 0, 8, out, false, &rc) == true);
    assert(rc == 0);
    for (u64 i = 0; i < 4; i++)
        assert(out[i] == 0x40000000ULL + (i << PAGE_SHIFT));
    for (u64 i = 0; i < 4; i++)
        assert(out[4 + i] == 0x50000000ULL + (i << PAGE_SHIFT));

    /* Non-SG contiguous record (`!dm->sg_mapped && dm->contiguous`) matches `dm->encoded[]`. */
    dm->sg_mapped = false;
    dm->contiguous = true;
    for (u64 i = 0; i < 8; i++)
        dm->encoded[i] = 0x60000000ULL + (i << PAGE_SHIFT) + 1;
    assert(nv_rs_rmapi_dma_try_single_span(dm, 2, 3, &base, &rc) == true);
    assert(rc == 0 && base == 0x60002000ULL);
    assert(nv_rs_rmapi_dma_read_mapped(dm, 2, 3, out, false, &rc) == true);
    assert(rc == 0);
    for (u64 i = 0; i < 3; i++)
        assert(out[i] == dm->encoded[2 + i] - 1);

    dm->contiguous = false;
    dm->map_bytes = 3 * PAGE_SIZE;
    dm->encoded[0] = 0x70000000ULL + 1;
    assert(nv_rs_rmapi_dma_try_single_span(dm, 1, 2, &base, &rc) == true);
    assert(rc == 0 && base == 0x70001000ULL);
    assert(nv_rs_rmapi_dma_try_single_span(dm, 2, 2, &base, &rc) == true);
    assert(rc == NV_RS_STATUS_INVALID_ARGUMENT);

    dm->map_bytes = 0;
    assert(nv_rs_rmapi_dma_try_single_span(dm, 0, 2, &base, &rc) == false);
    free(dm);

    /* 4. Full lifecycle tests of `nv_rs_rmapi_os_dma_single_seg` and
     *    `nv_rs_rmapi_os_page_dma_batch` (`nv_rs_rmapi_os_page_dma_batch_impl`). */
    enum { LIFE_PAGES = 8 };
    struct nv_rs_rmapi_alloc life_alloc = {
        .token = 0x100,
        .count = LIFE_PAGES,
        .pages = page_ptrs,
    };
    const u64 CANARY0 = 0xfeedfacecafebeefULL;
    const u64 CANARY1 = 0xdeadbeef12345678ULL;
    u64 probe_buf[2];
    u64 batch_out[LIFE_PAGES];

    /* 4a. Single-SG creation via `nv_rs_rmapi_os_dma_single_seg` writes exactly 1 word
     *     (preserving trailing canary) and publishes a verified SG map. */
    reset_lifecycle(&pdev.dev, &life_alloc);
    reset_probes(U64_MAX);
    g_whole_mode = WHOLE_SINGLE_SG;
    probe_buf[0] = CANARY0;
    probe_buf[1] = CANARY1;
    rc = nv_rs_rmapi_os_dma_single_seg(0, life_alloc.token, 2, 4, &probe_buf[0]);
    assert(rc == 0);
    assert(probe_buf[0] == 0x80000000ULL + (2ULL << PAGE_SHIFT));
    assert(probe_buf[1] == CANARY1);
    assert(g_reg_dm != NULL && g_reg_dm->sg_mapped && g_reg_dm->sg_sync_verified);
    assert(g_charge_map_calls == 1 && g_map_whole_calls == 1 && g_reg_insert_calls == 1);
    assert(g_reg_remove_calls == 0 && g_unmap_pending_calls == 0 && g_discard_calls == 0);
    assert(pdev.dev.refcnt == 2); /* caller baseline (1) + published dm (1) */
    assert(nv_rs_rmapi_alloc_lock.locked == 0);

    /* 4b. Newly created multi-SG mapping survives `NOT_SUPPORTED` from
     *     `nv_rs_rmapi_os_dma_single_seg` (canary untouched), and the immediately following
     *     `nv_rs_rmapi_os_page_dma_batch` reuses it with ZERO remapping and ZERO double-charging. */
    reset_lifecycle(&pdev.dev, &life_alloc);
    reset_probes(U64_MAX);
    g_whole_mode = WHOLE_MULTI_SG;
    probe_buf[0] = CANARY0;
    probe_buf[1] = CANARY1;
    rc = nv_rs_rmapi_os_dma_single_seg(0, life_alloc.token, 0, LIFE_PAGES, &probe_buf[0]);
    assert(rc == NV_RS_STATUS_NOT_SUPPORTED);
    assert(probe_buf[0] == CANARY0 && probe_buf[1] == CANARY1);
    assert(g_reg_dm != NULL && g_reg_dm->sg_mapped && g_reg_dm->sgt.nents == 2);
    assert(g_charge_map_calls == 1 && g_map_whole_calls == 1 && g_reg_insert_calls == 1);
    assert(g_reg_remove_calls == 0 && g_unmap_pending_calls == 0 && g_discard_calls == 0);
    assert(pdev.dev.refcnt == 2);

    memset(batch_out, 0, sizeof(batch_out));
    rc = nv_rs_rmapi_os_page_dma_batch(0, life_alloc.token, 0, LIFE_PAGES, batch_out);
    assert(rc == 0);
    assert(g_charge_map_calls == 1 && g_map_whole_calls == 1 && g_reg_insert_calls == 1);
    assert(g_per_page_calls == 0);
    for (u64 i = 0; i < LIFE_PAGES / 2; i++)
        assert(batch_out[i] == 0x40000000ULL + (i << PAGE_SHIFT));
    for (u64 i = 0; i < LIFE_PAGES / 2; i++)
        assert(batch_out[LIFE_PAGES / 2 + i] == 0x50000000ULL + (i << PAGE_SHIFT));
    assert(pdev.dev.refcnt == 2);

    /* Calling single-seg again on the pre-existing multi-SG returns NOT_SUPPORTED without detaching. */
    probe_buf[0] = CANARY0;
    probe_buf[1] = CANARY1;
    rc = nv_rs_rmapi_os_dma_single_seg(0, life_alloc.token, 0, LIFE_PAGES, &probe_buf[0]);
    assert(rc == NV_RS_STATUS_NOT_SUPPORTED);
    assert(probe_buf[0] == CANARY0 && probe_buf[1] == CANARY1);
    assert(g_reg_dm != NULL && g_reg_remove_calls == 0 && g_unmap_pending_calls == 0);
    assert(pdev.dev.refcnt == 2);

    /* 4c. Newly created non-SG mapping (`map_whole` failed -> `!dm->sg_mapped`) returning
     *     `NOT_SUPPORTED` from `nv_rs_rmapi_os_dma_single_seg` MUST be detached and unmapped. */
    reset_lifecycle(&pdev.dev, &life_alloc);
    reset_probes(U64_MAX);
    g_whole_mode = WHOLE_FAIL;
    probe_buf[0] = CANARY0;
    probe_buf[1] = CANARY1;
    rc = nv_rs_rmapi_os_dma_single_seg(0, life_alloc.token, 0, LIFE_PAGES, &probe_buf[0]);
    assert(rc == NV_RS_STATUS_NOT_SUPPORTED);
    assert(probe_buf[0] == CANARY0 && probe_buf[1] == CANARY1);
    assert(g_reg_dm == NULL);
    assert(g_reg_remove_calls == 1 && g_unmap_pending_calls == 1);
    assert(pdev.dev.refcnt == 1);
    assert(nv_rs_rmapi_alloc_lock.locked == 0);

    /* 4e. Newly created batch per-page failure detaches and unmaps cleanly. */
    reset_lifecycle(&pdev.dev, &life_alloc);
    reset_probes(U64_MAX);
    g_whole_mode = WHOLE_FAIL;
    g_per_page_rc = NV_RS_STATUS_NO_MEMORY;
    rc = nv_rs_rmapi_os_page_dma_batch(0, life_alloc.token, 0, LIFE_PAGES, batch_out);
    assert(rc == NV_RS_STATUS_NO_MEMORY);
    assert(g_reg_dm == NULL && g_reg_remove_calls == 1 && g_unmap_pending_calls == 1);
    assert(pdev.dev.refcnt == 1);

    /* 4f. Single-page allocation short-circuits `nv_rs_rmapi_os_dma_single_seg` without charging. */
    life_alloc.count = 1;
    reset_lifecycle(&pdev.dev, &life_alloc);
    probe_buf[0] = CANARY0;
    probe_buf[1] = CANARY1;
    rc = nv_rs_rmapi_os_dma_single_seg(0, life_alloc.token, 0, 1, &probe_buf[0]);
    assert(rc == NV_RS_STATUS_NOT_SUPPORTED);
    assert(probe_buf[0] == CANARY0 && probe_buf[1] == CANARY1);
    assert(g_charge_map_calls == 0 && g_map_whole_calls == 0 && g_reg_dm == NULL);
    assert(pdev.dev.refcnt == 1);

    /* 4g. Whole-range sorted-PFN index OOM on a non-coherent device for a 1024-page
     *     (2 x 512-page UVM fallback window) allocation causes `nv_rs_rmapi_os_dma_single_seg`
     *     to decline with `NOT_SUPPORTED` so the real 512-page UVM fallback windows succeed
     *     cleanly via per-page admission (`optional_whole == true`), while a <=512-page
     *     allocation whose first fallback window still spans the whole allocation gets the
     *     pre-PR `NO_MEMORY` for that window and succeeds once `fetch_window_dmas`
     *     (uvm_node.rs) halves it. */
    static u64 big_out[512];
    life_alloc.count = N_PAGES;
    life_alloc.user_pinned = true;
    pdev.dev.coherent = false;
    reset_lifecycle(&pdev.dev, &life_alloc);
    reset_probes(U64_MAX);
    g_whole_sync_admit_rc = NV_RS_STATUS_NO_MEMORY;
    probe_buf[0] = CANARY0;
    probe_buf[1] = CANARY1;
    rc = nv_rs_rmapi_os_dma_single_seg(0, life_alloc.token, 0, N_PAGES, &probe_buf[0]);
    assert(rc == NV_RS_STATUS_NOT_SUPPORTED);
    assert(probe_buf[0] == CANARY0 && probe_buf[1] == CANARY1);
    assert(g_charge_map_calls == 0 && g_map_whole_calls == 0 && g_reg_dm == NULL);
    assert(pdev.dev.refcnt == 1);
    assert(nv_rs_rmapi_alloc_lock.locked == 0);

    /* Real UVM `map_external_sysmem_runs_source` fallback: two 512-page windows `[0, 512)`
     * and `[512, 1024)` both succeed without requiring the whole-allocation sorted-PFN index. */
    memset(big_out, 0, sizeof(big_out));
    rc = nv_rs_rmapi_os_page_dma_batch(0, life_alloc.token, 0, 512, big_out);
    assert(rc == 0);
    assert(g_reg_dm != NULL && !g_reg_dm->sg_mapped && g_per_page_calls == 1);
    assert(big_out[0] == 0x90000000ULL && big_out[511] == 0x90000000ULL + (511ULL << PAGE_SHIFT));
    assert(pdev.dev.refcnt == 2);

    memset(big_out, 0, sizeof(big_out));
    rc = nv_rs_rmapi_os_page_dma_batch(0, life_alloc.token, 512, 512, big_out);
    assert(rc == 0);
    assert(g_per_page_calls == 2);
    assert(big_out[0] == 0x90000000ULL + (512ULL << PAGE_SHIFT) &&
           big_out[511] == 0x90000000ULL + (1023ULL << PAGE_SHIFT));
    assert(pdev.dev.refcnt == 2);

    /* <= 512-page allocation where the first fallback window covers the whole allocation:
     * single-seg declines (`NOT_SUPPORTED`) and the full-range batch returns `NO_MEMORY`. */
    life_alloc.count = LIFE_PAGES;
    reset_lifecycle(&pdev.dev, &life_alloc);
    reset_probes(U64_MAX);
    g_whole_sync_admit_rc = NV_RS_STATUS_NO_MEMORY;
    rc = nv_rs_rmapi_os_dma_single_seg(0, life_alloc.token, 0, LIFE_PAGES, &probe_buf[0]);
    assert(rc == NV_RS_STATUS_NOT_SUPPORTED && g_reg_dm == NULL && pdev.dev.refcnt == 1);
    rc = nv_rs_rmapi_os_page_dma_batch(0, life_alloc.token, 0, LIFE_PAGES, batch_out);
    assert(rc == NV_RS_STATUS_NO_MEMORY && g_reg_dm == NULL && pdev.dev.refcnt == 1);
    for (u64 start = 0; start < LIFE_PAGES; start += LIFE_PAGES / 2) {
        rc = nv_rs_rmapi_os_page_dma_batch(0, life_alloc.token, start, LIFE_PAGES / 2, batch_out);
        assert(rc == 0 && g_reg_dm != NULL && !g_reg_dm->sg_mapped && pdev.dev.refcnt == 2);
        for (u64 i = 0; i < LIFE_PAGES / 2; i++)
            assert(batch_out[i] == 0x90000000ULL + ((start + i) << PAGE_SHIFT));
    }

    /* 4h. Post-`map_whole` bounce admission OOM on a coherent device for a 1024-page
     *     allocation unwinds `dm` and declines with `NOT_SUPPORTED` so both 512-page
     *     UVM fallback windows succeed cleanly. */
    life_alloc.count = N_PAGES;
    pdev.dev.coherent = true;
    pdev.dev.dma_need_sync = true; /* force per-page whole-SG bounce check */
    reset_lifecycle(&pdev.dev, &life_alloc);
    reset_probes(backing[3].pfn); /* interior page bounces -> dm_needs_sync == true */
    g_whole_mode = WHOLE_SINGLE_SG;
    g_whole_sync_admit_rc = NV_RS_STATUS_NO_MEMORY;
    probe_buf[0] = CANARY0;
    probe_buf[1] = CANARY1;
    rc = nv_rs_rmapi_os_dma_single_seg(0, life_alloc.token, 0, N_PAGES, &probe_buf[0]);
    assert(rc == NV_RS_STATUS_NOT_SUPPORTED);
    assert(probe_buf[0] == CANARY0 && probe_buf[1] == CANARY1);
    assert(g_reg_dm == NULL && g_unmap_pending_calls == 1);
    assert(pdev.dev.refcnt == 1);
    assert(nv_rs_rmapi_alloc_lock.locked == 0);

    memset(big_out, 0, sizeof(big_out));
    rc = nv_rs_rmapi_os_page_dma_batch(0, life_alloc.token, 0, 512, big_out);
    assert(rc == 0 && g_reg_dm != NULL && g_discard_calls == 1 && g_per_page_calls == 1);
    assert(big_out[0] == 0x90000000ULL && big_out[511] == 0x90000000ULL + (511ULL << PAGE_SHIFT));
    assert(pdev.dev.refcnt == 2);

    memset(big_out, 0, sizeof(big_out));
    rc = nv_rs_rmapi_os_page_dma_batch(0, life_alloc.token, 512, 512, big_out);
    assert(rc == 0 && g_per_page_calls == 2);
    assert(big_out[0] == 0x90000000ULL + (512ULL << PAGE_SHIFT) &&
           big_out[511] == 0x90000000ULL + (1023ULL << PAGE_SHIFT));
    assert(pdev.dev.refcnt == 2);
    life_alloc.count = LIFE_PAGES;

    /* 4i. A pending unmap somewhere in the span only makes the probe decline, before anything is mapped or
     *     charged; the lookup that maps the affected pages still reports it. Negative results are handled by
     *     the callers although today's helper returns only 0 or 1. */
    static const struct { int pend; u32 batch_rc; } pending_cases[] = {
        { 1, NV_RS_STATUS_BUSY_RETRY },
        { -1, NV_RS_STATUS_NO_MEMORY },
    };
    pdev.dev.dma_need_sync = false;
    for (size_t c = 0; c < ARRAY_SIZE(pending_cases); c++) {
        reset_lifecycle(&pdev.dev, &life_alloc);
        reset_probes(U64_MAX);
        g_pending_unmap_rc = pending_cases[c].pend;
        probe_buf[0] = CANARY0;
        rc = nv_rs_rmapi_os_dma_single_seg(0, life_alloc.token, 0, LIFE_PAGES, &probe_buf[0]);
        assert(rc == NV_RS_STATUS_NOT_SUPPORTED && probe_buf[0] == CANARY0);
        rc = nv_rs_rmapi_os_page_dma_batch(0, life_alloc.token, 0, LIFE_PAGES, batch_out);
        assert(rc == pending_cases[c].batch_rc);
        assert(g_charge_map_calls == 0 && g_map_whole_calls == 0 && g_reg_dm == NULL);
        assert(pdev.dev.refcnt == 1 && nv_rs_rmapi_alloc_lock.locked == 0);
    }

    /* Pending unmap on a few pages of the second 512-page window only: the probe over all 1024 pages declines,
     * the first window maps page by page (no scatterlist over the pending pages), the second is refused while
     * the teardown is pending and mapped once it has finished. */
    life_alloc.count = N_PAGES;
    reset_lifecycle(&pdev.dev, &life_alloc);
    reset_probes(U64_MAX);
    g_pending_unmap_rc = 1;
    g_pending_first = 700;
    g_pending_end = 708;
    probe_buf[0] = CANARY0;
    rc = nv_rs_rmapi_os_dma_single_seg(0, life_alloc.token, 0, N_PAGES, &probe_buf[0]);
    assert(rc == NV_RS_STATUS_NOT_SUPPORTED && probe_buf[0] == CANARY0);
    assert(g_charge_map_calls == 0 && g_reg_dm == NULL && pdev.dev.refcnt == 1);
    rc = nv_rs_rmapi_os_page_dma_batch(0, life_alloc.token, 0, 512, big_out);
    assert(rc == 0 && big_out[511] == 0x90000000ULL + (511ULL << PAGE_SHIFT));
    assert(g_map_whole_calls == 0 && g_reg_dm != NULL && !g_reg_dm->sg_mapped);
    rc = nv_rs_rmapi_os_page_dma_batch(0, life_alloc.token, 512, 512, big_out);
    assert(rc == NV_RS_STATUS_BUSY_RETRY);
    assert(g_reg_dm != NULL && g_reg_dm->encoded[511] != 0 && g_reg_dm->encoded[512] == 0);
    g_pending_unmap_rc = 0;
    rc = nv_rs_rmapi_os_page_dma_batch(0, life_alloc.token, 512, 512, big_out);
    assert(rc == 0 && big_out[511] == 0x90000000ULL + (1023ULL << PAGE_SHIFT));
    assert(g_charge_map_calls == 1 && g_reg_insert_calls == 1 && pdev.dev.refcnt == 2);
    assert(nv_rs_rmapi_alloc_lock.locked == 0);
    life_alloc.count = LIFE_PAGES;

    /* 4j. Production `dm->contiguous` constructor (`alloc->contiguous == true`, `map_whole` fails):
     *     single whole-range `dma_map_page` sets `dm->contiguous && !dm->sg_mapped` and populates
     *     every `dm->encoded[i]` consecutively; subsequent single-seg probe and batch read match
     *     `dm->encoded[i] - 1` identically across the entire allocation. */
    life_alloc.contiguous = true;
    life_alloc.user_pinned = false;
    pdev.dev.coherent = true;
    pdev.dev.dma_need_sync = false;
    reset_lifecycle(&pdev.dev, &life_alloc);
    reset_probes(U64_MAX);
    g_whole_mode = WHOLE_FAIL;
    memset(batch_out, 0, sizeof(batch_out));
    rc = nv_rs_rmapi_os_page_dma_batch(0, life_alloc.token, 0, LIFE_PAGES, batch_out);
    assert(rc == 0);
    assert(g_reg_dm != NULL && g_reg_dm->contiguous && !g_reg_dm->sg_mapped);
    assert(g_per_page_calls == 0);
    for (u64 i = 0; i < LIFE_PAGES; i++) {
        u64 expected = (backing[0].pfn + i) << PAGE_SHIFT;
        assert(g_reg_dm->encoded[i] == expected + 1);
        assert(batch_out[i] == expected);
    }
    probe_buf[0] = CANARY0;
    probe_buf[1] = CANARY1;
    rc = nv_rs_rmapi_os_dma_single_seg(0, life_alloc.token, 3, 4, &probe_buf[0]);
    assert(rc == 0);
    assert(probe_buf[0] == g_reg_dm->encoded[3] - 1);
    assert(probe_buf[1] == CANARY1);
    memset(batch_out, 0, sizeof(batch_out));
    rc = nv_rs_rmapi_os_page_dma_batch(0, life_alloc.token, 3, 4, batch_out);
    assert(rc == 0);
    for (u64 i = 0; i < 4; i++)
        assert(batch_out[i] == g_reg_dm->encoded[3 + i] - 1);
    life_alloc.contiguous = false;

    /* 4k. A probe that runs out of memory (map charge, map allocation or registry insert) returns `NO_MEMORY` and
     *     leaves no mapping, record, charge or device reference behind. The batched lookups UVM falls back to
     *     (`fetch_window_dmas`, uvm_node.rs) then map the range: at once when only the probe failed, in halves when
     *     the first window fails too. */
    static const struct { enum mock_oom_site site; int refunds; int unmaps; } oom_cases[] = {
        { OOM_CHARGE_MAP, 0, 0 },
        { OOM_MAP_ALLOC,  1, 0 },
        { OOM_REG_INSERT, 1, 1 }, /* the scatterlist was mapped already */
    };
    for (size_t c = 0; c < ARRAY_SIZE(oom_cases); c++) {
        for (int failures = 1; failures <= 2; failures++) {
            u64 step = (u64)LIFE_PAGES / (u64)failures;

            reset_lifecycle(&pdev.dev, &life_alloc);
            reset_probes(U64_MAX);
            g_oom_site = oom_cases[c].site;
            g_oom_left = failures;
            probe_buf[0] = CANARY0;
            for (int call = 1; call <= failures; call++) {
                g_last_charged_token = 0;
                g_returned_token = 0;
                rc = call == 1 ?
                     nv_rs_rmapi_os_dma_single_seg(0, life_alloc.token, 0, LIFE_PAGES, &probe_buf[0]) :
                     nv_rs_rmapi_os_page_dma_batch(0, life_alloc.token, 0, LIFE_PAGES, batch_out);
                assert(rc == NV_RS_STATUS_NO_MEMORY && probe_buf[0] == CANARY0);
                assert(g_reg_dm == NULL && g_charged_fresh == 0 && g_charged_reserved == 0);
                assert(g_charged_token == 0);
                assert(g_return_map_charge_calls == call * oom_cases[c].refunds);
                if (oom_cases[c].refunds) {
                    assert(g_last_charged_token == life_alloc.token);
                    assert(g_returned_token == life_alloc.token);
                } else {
                    assert(g_last_charged_token == 0 && g_returned_token == 0);
                }
                assert(g_mapped_tables == 0 && g_live_tables == 0 && life_alloc.refs == 0);
                assert(nv_rs_rmapi_total_pending_dma_unmaps == 0);
                assert(nv_rs_rmapi_pending_unmap_list.next == &nv_rs_rmapi_pending_unmap_list);
                assert(g_map_whole_calls == call * oom_cases[c].unmaps);
                assert(g_unmap_pending_calls == call * oom_cases[c].unmaps);
                assert(pdev.dev.refcnt == 1 && nv_rs_rmapi_alloc_lock.locked == 0);
            }
            for (u64 start = 0; start < LIFE_PAGES; start += step) {
                rc = nv_rs_rmapi_os_page_dma_batch(0, life_alloc.token, start, step, batch_out);
                assert(rc == 0);
                for (u64 i = 0; i < step; i++)
                    assert(batch_out[i] == 0x80000000ULL + ((start + i) << PAGE_SHIFT));
                assert(g_reg_dm != NULL && g_reg_dm->sg_mapped);
                assert(g_charged_fresh == 2 && g_charged_reserved == 1);
                assert(g_charged_token == life_alloc.token && g_last_charged_token == life_alloc.token);
                assert(pdev.dev.refcnt == 2 && nv_rs_rmapi_alloc_lock.locked == 0);
            }
            assert(g_return_map_charge_calls == failures * oom_cases[c].refunds);
            assert(g_unmap_pending_calls == failures * oom_cases[c].unmaps);
        }
    }

    /* 5. The contract stated at `nv_rs_rmapi_os_dma_single_seg`, case by case. */
    check_span_cases(&pdev.dev, &life_alloc);
    check_table_cases(&pdev.dev, &life_alloc);
    check_refusal_cases(&pdev.dev, &life_alloc);
    check_contiguous_creation(&pdev.dev, &life_alloc);
    check_discard(&pdev.dev, &life_alloc);

    reset_lifecycle(NULL, NULL);
    assert(pdev.dev.refcnt == 1);
    return 0;
}
"""


# The production predicate over a model of the kernel's DMA layer: what the IOMMU translates, where the SWIOTLB pool lies,
# and the skip-sync flag, which a bounce clears (swiotlb_tbl_map_single) and dma_set_mask sets again.
PREDICATE_KERNEL = r"""
typedef u64 phys_addr_t;

#define CONFIG_IOMMU_API 1
enum { IOMMU_DOMAIN_IDENTITY = 4, IOMMU_DOMAIN_DMA = 3 };
struct iommu_domain {
    int type;
};

enum { PAGES = 6, SEGMENTS = 3 };
#define P(n)     ((u64)(n) << PAGE_SHIFT)
#define IOVA     0xf0000000ULL
#define RAM_PFN  0x10000ULL
#define POOL     0x3000000ULL /* physical address of the SWIOTLB pool */

static struct iommu_domain g_domain;
static bool g_no_domain;
static phys_addr_t g_translation[PAGES]; /* of IOVA + P(i); 0: not mapped */
static u64 g_translations;               /* calls of iommu_iova_to_phys */

static struct iommu_domain *iommu_get_domain_for_dev(struct device *dev)
{
    (void)dev;
    return g_no_domain ? NULL : &g_domain;
}

static phys_addr_t iommu_iova_to_phys(struct iommu_domain *domain, dma_addr_t iova)
{
    assert(domain == &g_domain && domain->type == IOMMU_DOMAIN_DMA && (iova & ~PAGE_MASK) == 0);
    assert(iova >= IOVA && iova < IOVA + P(PAGES));
    g_translations++;
    return g_translation[(iova - IOVA) >> PAGE_SHIFT];
}

/* kernel/dma/mapping.c: a direct mapping is looked up in the pool, dma-iommu always says yes. */
static bool __dma_need_sync(struct device *dev, dma_addr_t addr)
{
    if (!g_no_domain && g_domain.type != IOMMU_DOMAIN_IDENTITY)
        return true;
    return !dev->coherent || (addr >= POOL && addr < POOL + P(PAGES));
}

static bool dma_need_sync(struct device *dev, dma_addr_t addr)
{
#ifdef NV_RS_HAVE_DMA_DEV_NEED_SYNC
    return dma_dev_need_sync(dev) ? __dma_need_sync(dev, addr) : false;
#else
    return __dma_need_sync(dev, addr);
#endif
}
"""

PREDICATE_MAIN = r"""
enum bus { NO_IOMMU, IDENTITY, TRANSLATED };
enum { NONE = -1, ALL = -2 }; /* instead of a page number */

/* One mapping of PAGES pages; `split` DMA segments, page `bounced` lies in the SWIOTLB pool. `padded`: the first segment
 * starts with a guard page (SD-26), one page below IOVA. Nothing may ask about that address (iommu_iova_to_phys). */
static const struct sync_case {
    enum bus bus;
    int split, bounced;
    bool non_coherent, untrusted, force_bounce;
    bool flag_set_again; /* dma_set_mask() ran after the bounce */
    bool padded;
    bool needs_sync;
} sync_cases[] = {
    /* nothing bounced */
    { .bus = NO_IOMMU,   .split = 1, .bounced = NONE },
    { .bus = NO_IOMMU,   .split = 3, .bounced = NONE },
    { .bus = IDENTITY,   .split = 1, .bounced = NONE },
    { .bus = TRANSLATED, .split = 1, .bounced = NONE },
    { .bus = TRANSLATED, .split = 3, .bounced = NONE },
    { .bus = TRANSLATED, .split = 1, .bounced = NONE, .untrusted = true },
    /* the device does not snoop the CPU's caches */
    { .bus = NO_IOMMU,   .split = 1, .bounced = NONE, .non_coherent = true, .needs_sync = true },
    { .bus = TRANSLATED, .split = 1, .bounced = NONE, .non_coherent = true, .needs_sync = true },
    { .bus = TRANSLATED, .split = 3, .bounced = NONE, .non_coherent = true, .needs_sync = true },
    /* one page in the middle bounced */
    { .bus = NO_IOMMU,   .split = 3, .bounced = 3, .needs_sync = true },
    { .bus = IDENTITY,   .split = 3, .bounced = 3, .needs_sync = true },
    { .bus = TRANSLATED, .split = 3, .bounced = 3, .needs_sync = true },
    { .bus = TRANSLATED, .split = 1, .bounced = 3, .needs_sync = true },
    { .bus = TRANSLATED, .split = 1, .bounced = PAGES - 1, .untrusted = true, .needs_sync = true },
    /* every page bounced */
    { .bus = NO_IOMMU,   .split = 1, .bounced = ALL, .needs_sync = true },
    { .bus = NO_IOMMU,   .split = 1, .bounced = ALL, .force_bounce = true, .needs_sync = true },
    { .bus = TRANSLATED, .split = 1, .bounced = ALL, .needs_sync = true },
    /* an IOMMU still tells where the pages are when the flag does not */
    { .bus = TRANSLATED, .split = 1, .bounced = ALL, .flag_set_again = true, .needs_sync = true },
    { .bus = TRANSLATED, .split = 3, .bounced = 3, .flag_set_again = true, .needs_sync = true },
    /* behind a guard page; a segment that holds it holds no bounced page, since the kernel does not merge those */
    { .bus = TRANSLATED, .split = 1, .bounced = NONE, .padded = true },
    { .bus = TRANSLATED, .split = 3, .bounced = NONE, .padded = true },
    { .bus = TRANSLATED, .split = 1, .bounced = NONE, .padded = true, .non_coherent = true, .needs_sync = true },
    { .bus = TRANSLATED, .split = 3, .bounced = 3, .padded = true, .needs_sync = true },
    { .bus = TRANSLATED, .split = 3, .bounced = 3, .padded = true, .flag_set_again = true, .needs_sync = true },
};

static bool check_page(struct nv_rs_rmapi_dma_map *dm, struct nv_rs_rmapi_alloc *alloc, u64 page)
{
    struct nv_rs_dma_check_ctx ctx = { .alloc = alloc, .offset = P(page) + 0x10, .length = 8 };

    nv_rs_dma_check_needs_sync(dm, &ctx);
    return ctx.needs_sync;
}

static void run_sync_case(const struct sync_case *c)
{
    struct pci_dev pdev = { .untrusted = c->untrusted };
    struct device *dev = &pdev.dev;
    struct page backing[PAGES], *pages[PAGES], guard = { .pfn = 0x777 };
    struct scatterlist sgl[SEGMENTS];
    struct nv_rs_rmapi_alloc alloc = { .count = PAGES, .pages = pages };
    struct nv_rs_rmapi_dma_map *dm = calloc(1, sizeof(*dm) + PAGES * sizeof(dm->encoded[0]));
    const u64 seg_pages = PAGES / (u64)c->split;

    assert(dm != NULL);
    dev->is_pci = true;
    dev->coherent = !c->non_coherent;
    dev->swiotlb_force_bounce = c->force_bounce;
    dev->dma_need_sync = c->non_coherent || (c->bounced != NONE && !c->flag_set_again);
    g_no_domain = c->bus == NO_IOMMU;
    g_domain.type = c->bus == IDENTITY ? IOMMU_DOMAIN_IDENTITY : IOMMU_DOMAIN_DMA;
    for (u64 i = 0; i < PAGES; i++) {
        const bool bounced = c->bounced == ALL || c->bounced == (int)i;

        backing[i].pfn = RAM_PFN + i;
        pages[i] = &backing[i];
        g_translation[i] = bounced ? POOL + P(i) : page_to_phys(&backing[i]);
    }
    for (u64 s = 0; s < (u64)c->split; s++) {
        const u64 first = s * seg_pages;

        /* without translation the device uses the physical address: a segment with a bounced page is in the pool */
        sgl[s].dma_address = c->bus == TRANSLATED ? IOVA + P(first) : page_to_phys(&backing[first]);
        if (c->bus != TRANSLATED && (c->bounced == ALL || (c->bounced >= 0 && (u64)c->bounced / seg_pages == s)))
            sgl[s].dma_address = POOL + P(first);
        sgl[s].dma_length = (unsigned int)P(seg_pages);
    }
    if (c->padded) {
        sgl[0].dma_address -= PAGE_SIZE;
        sgl[0].dma_length += (unsigned int)PAGE_SIZE;
        dm->sg_pad_page = &guard;
    }
    dm->dev = dev;
    dm->count = PAGES;
    dm->sg_mapped = true;
    dm->sgt.sgl = sgl;
    dm->sgt.nents = dm->sgt.orig_nents = (unsigned int)c->split;

    g_translations = 0;
    assert(nv_rs_dma_check_whole_sg_sync(&alloc, dm) == c->needs_sync);
    assert(dm->sg_sync_verified == !c->needs_sync);
#ifdef NV_RS_HAVE_DMA_DEV_NEED_SYNC
    if (c->bus == TRANSLATED && c->split == 1 && !c->needs_sync)
        assert(g_translations == (c->untrusted ? PAGES : 1));
#endif
    if (!c->needs_sync) {
        /* Another mapping of the device bounces later. This one did not move: the remembered answer costs nothing and
         * is the one the walk gives. */
        dev->dma_need_sync = true;
        g_translations = 0;
        for (u64 i = 0; i < PAGES; i++)
            assert(!check_page(dm, &alloc, i));
        assert(g_translations == 0);
        dm->sg_sync_verified = false;
        for (u64 i = 0; i < PAGES; i++)
            assert(!check_page(dm, &alloc, i));
    } else {
        /* as the callers record it: every later check walks, whatever the flag says */
        dm->needs_sync = true;
        if (c->bus == TRANSLATED && !c->non_coherent) {
            dev->dma_need_sync = false;
            for (u64 i = 0; i < PAGES; i++)
                assert(check_page(dm, &alloc, i) == (c->bounced == ALL || c->bounced == (int)i));
        }
    }
    free(dm);
}

/* The conditions of the predicate, one page at a time. */
static void check_one_page(void)
{
    struct pci_dev pdev = { .dev = { .is_pci = true, .coherent = true } };
    struct device *dev = &pdev.dev;
    struct page page = { .pfn = RAM_PFN };
    struct page *pages[1] = { &page };
    struct scatterlist sgl[1] = { { .dma_address = IOVA + 0x100, .dma_length = PAGE_SIZE } };
    struct nv_rs_rmapi_alloc alloc = { .count = 1, .pages = pages };
    struct nv_rs_rmapi_dma_map dm = { .dev = dev, .count = 1, .sg_mapped = true, .sgt = { sgl, 1, 1 } };

    g_no_domain = false;
    g_domain.type = IOMMU_DOMAIN_DMA;
    g_translation[0] = page_to_phys(&page);
    assert(!nv_rs_dma_addr_needs_sync(dev, IOVA, &page, 0));
    assert(!nv_rs_dma_addr_needs_sync(dev, IOVA + 0x234, &page, 0x234));
    assert(nv_rs_dma_addr_needs_sync(NULL, IOVA, &page, 0));
    assert(nv_rs_dma_addr_needs_sync(dev, IOVA, NULL, 0));
    assert(nv_rs_dma_addr_needs_sync(dev, IOVA + 0x100, &page, 0));
    assert(nv_rs_dma_check_whole_sg_sync(&alloc, &dm) && !dm.sg_sync_verified); /* the same through the shortcut */
    page.pfn = 0;
    g_translation[0] = 0; /* not mapped, not "page 0" */
    assert(nv_rs_dma_addr_needs_sync(dev, IOVA, &page, 0));
}

int main(void)
{
    for (size_t c = 0; c < ARRAY_SIZE(sync_cases); c++)
        run_sync_case(&sync_cases[c]);
    check_one_page();
    return 0;
}
"""


WIDTH_KERNEL = r"""
#define NV_RS_RMAPI_MAX_GPUS 2
#define DMA_BIT_MASK(n) (UINT64_MAX >> (64 - (n)))
static struct mutex nv_rs_rmapi_gpu_dev_lock;
static unsigned int lookups, widened;
#define spin_lock_irqsave(l, f) do { mutex_lock(l); (f) = ++lookups; } while (0)
#define spin_unlock_irqrestore(l, f) do { assert((f) == lookups); mutex_unlock(l); } while (0)
static struct device gpu;
static u64 mask;
static struct nv_rs_pci { int refs; } pci;
static struct {
    bool live;
    u32 gpu_id, dma_bits;
    struct device *dev;
    struct nv_rs_pci *owner;
} nv_rs_rmapi_gpu_nodes[NV_RS_RMAPI_MAX_GPUS] = {
    {true, 1, 32, NULL, NULL}, {true, 2, 0, &gpu, &pci}
};
static u64 dma_get_mask(struct device *dev)
{
    assert(dev == &gpu && nv_rs_rmapi_gpu_dev_lock.locked);
    return mask;
}
static struct nv_rs_pci *nv_rs_gpu_owner_pci_get(struct nv_rs_pci *p)
{
    assert(p == &pci && nv_rs_rmapi_gpu_dev_lock.locked);
    p->refs++;
    return p;
}
static int nv_rs_pci_widen_dma(struct nv_rs_pci *p, unsigned int bits)
{
    assert(p == &pci && p->refs == 1 && !nv_rs_rmapi_gpu_dev_lock.locked);
    widened = bits;
    return 0;
}
static void nv_rs_pci_put(struct nv_rs_pci *p) { assert(p == &pci && p->refs == 1); p->refs--; }
"""

WIDTH_MAIN = r"""
int main(void)
{
    const struct { unsigned int bits, widen_from_32; } widths[] = {
        {0, 47}, {32, 0}, {40, 40}, {47, 47}, {64, 64}
    };
    for (size_t i = 0; i < ARRAY_SIZE(widths); i++) {
        nv_rs_rmapi_gpu_nodes[1].dma_bits = widths[i].bits;
        for (int ready = 0; ready < 2; ready++) {
            unsigned int expected = ready ? 0 : widths[i].widen_from_32;
            mask = ready ? UINT64_MAX : DMA_BIT_MASK(32);
            lookups = widened = 0;
            nv_rs_rmapi_gpu_negotiate_dma(2, nv_rs_rmapi_gpu_dma_bits(2));
            assert(lookups == 2 && widened == expected && !pci.refs);
            lookups = widened = 0;
            nv_rs_rmapi_gpu_ensure_default_dma(2);
            assert(lookups == 1 && widened == expected && !pci.refs);
        }
    }
    /* The node was removed after the caller acquired its device reference. */
    nv_rs_rmapi_gpu_nodes[1].live = false;
    mask = lookups = widened = 0;
    nv_rs_rmapi_gpu_ensure_default_dma(2);
    assert(lookups == 1 && !widened && !pci.refs && !nv_rs_rmapi_gpu_dev_lock.locked);
    return 0;
}
"""


class TestRmapiDmaO1SyncAndSingleSeg(unittest.TestCase):
    def test_default_dma_width(self) -> None:
        source = RMAPI_NODE_C.read_text(encoding="utf-8")
        extracted = "\n\n".join(
            extract_c_function(source, fn, static_only=False)
            for fn in (
                "nv_rs_rmapi_gpu_dma_bits",
                "nv_rs_rmapi_gpu_negotiate_dma_width",
                "nv_rs_rmapi_gpu_negotiate_dma",
                "nv_rs_rmapi_gpu_ensure_default_dma",
            )
        )
        self._compile_and_run("\n".join((HARNESS_TYPES, WIDTH_KERNEL, extracted, WIDTH_MAIN)),
                              ["-Wno-unused-function"])

    def _run_lifecycle_harness(self, extra_cflags: list[str]) -> None:
        source = RMAPI_NODE_C.read_text(encoding="utf-8")
        cleanup_fns = (
            "nv_rs_rmapi_dma_free_sg_pad",
            "nv_rs_rmapi_dma_sg_uncharge",
            "nv_rs_rmapi_dma_drop_sgt_locked",
            "nv_rs_rmapi_return_map_charge",
            "nv_rs_rmapi_dma_map_free_locked",
            "nv_rs_rmapi_uncharge_extra",
            "nv_rs_rmapi_dma_map_has_mappings",
            "nv_rs_rmapi_dma_map_unmap_hw",
            "nv_rs_rmapi_dma_map_free_unmapped",
            "nv_rs_rmapi_dma_map_unmap_pending_unlock",
            "nv_rs_rmapi_dma_unmap_whole_discard",
        )
        static_fns = (
            "nv_rs_rmapi_dma_sg_lead_bytes",
            "nv_rs_dma_sg_walk_start",
            "nv_rs_dma_sg_walk_next",
            "nv_rs_rmapi_dma_span_base",
            "nv_rs_rmapi_dma_load_segments",
            "nv_rs_rmapi_dma_map_whole",
            "nv_rs_rmapi_dma_single_sg_base",
            "nv_rs_dev_dma_skip_sync_safe",
            "nv_rs_dma_mapped_addr_needs_sync",
            "nv_rs_dma_check_needs_sync",
            "nv_rs_dma_check_whole_sg_sync",
            "nv_rs_rmapi_dma_copy_encoded",
            "nv_rs_rmapi_dma_fill_contiguous",
            "nv_rs_rmapi_dma_try_single_span",
            "nv_rs_rmapi_dma_read_mapped",
            "nv_rs_rmapi_dma_admit_refusal",
            "nv_rs_rmapi_os_page_dma_batch_impl",
        )
        public_fns = (
            "nv_rs_rmapi_os_page_dma",
            "nv_rs_rmapi_os_page_dma_peek_batch",
            "nv_rs_rmapi_os_page_dma_batch",
            "nv_rs_rmapi_os_dma_single_seg",
        )
        extracted = "\n\n".join(
            [*(extract_c_function(source, fn, static_only=True) for fn in cleanup_fns),
             COUNT_CLEANUPS,
             *(extract_c_function(source, fn, static_only=True) for fn in static_fns),
             *(extract_c_function(source, fn, static_only=False) for fn in public_fns)]
        )
        walk = extract_c_struct(source, "nv_rs_dma_sg_walk")
        self._compile_and_run("\n".join((HARNESS_TYPES, HARNESS_MOCKS, walk, extracted, HARNESS_MAIN)), extra_cflags)

    def _run_predicate_source(self, kernel_stubs: str, main_src: str, extra_cflags: list[str]) -> None:
        source = RMAPI_NODE_C.read_text(encoding="utf-8")
        extracted = "\n\n".join(
            extract_c_function(source, fn)
            for fn in (
                "nv_rs_dev_dma_skip_sync_safe",
                "nv_rs_dma_addr_needs_sync",
                "nv_rs_dma_mapped_addr_needs_sync",
                "nv_rs_rmapi_dma_sg_lead_bytes",
                "nv_rs_dma_sg_walk_start",
                "nv_rs_dma_sg_walk_next",
                "nv_rs_rmapi_dma_single_sg_base",
                "nv_rs_dma_check_needs_sync",
                "nv_rs_dma_check_whole_sg_sync",
            )
        )
        # HARNESS_TYPES also holds helpers only the lifecycle harness calls.
        walk = extract_c_struct(source, "nv_rs_dma_sg_walk")
        self._compile_and_run("\n".join((HARNESS_TYPES, kernel_stubs, walk, extracted, main_src)),
                              ["-Wno-unused-function", *extra_cflags])

    def _run_predicate_harness(self, extra_cflags: list[str]) -> None:
        self._run_predicate_source(PREDICATE_KERNEL, PREDICATE_MAIN, extra_cflags)

    def _run_non_gpl_iommu_harness(self, extra_cflags: list[str]) -> None:
        non_gpl_main = r"""
static bool check_range(struct nv_rs_rmapi_dma_map *dm, struct nv_rs_rmapi_alloc *alloc,
                        u64 offset, u64 length)
{
    struct nv_rs_dma_check_ctx ctx = { .alloc = alloc, .offset = offset, .length = length };

    nv_rs_dma_check_needs_sync(dm, &ctx);
    return ctx.needs_sync;
}

int main(void)
{
    struct pci_dev pdev = { .dev = { .is_pci = true, .coherent = true, .dma_need_sync = false } };
    struct device *dev = &pdev.dev;
    struct page backing[PAGES], *pages[PAGES];
    struct scatterlist sgl[1];
    struct nv_rs_rmapi_alloc alloc = { .count = PAGES, .pages = pages };

    for (u64 i = 0; i < PAGES; i++) {
        backing[i].pfn = RAM_PFN + i;
        pages[i] = &backing[i];
    }

    /* 1. Translating IOVA (IOVA != page_to_phys(page)) with coherent, trusted,
     *    !force_bounce, !dma_dev_need_sync. */
#ifdef NV_RS_HAVE_DMA_DEV_NEED_SYNC
    assert(!nv_rs_dma_addr_needs_sync(dev, IOVA, &backing[0], 0));
    assert(!nv_rs_dma_addr_needs_sync(dev, IOVA + 0x234, &backing[0], 0x234));
#else
    assert(nv_rs_dma_addr_needs_sync(dev, IOVA, &backing[0], 0));
    assert(nv_rs_dma_addr_needs_sync(dev, IOVA + 0x234, &backing[0], 0x234));
#endif

    /* 2. Fail closed on NULL, offset mismatch, non-coherent, force_bounce, untrusted,
     *    or dma_dev_need_sync == true. */
    assert(nv_rs_dma_addr_needs_sync(NULL, IOVA, &backing[0], 0));
    assert(nv_rs_dma_addr_needs_sync(dev, IOVA, NULL, 0));
    assert(nv_rs_dma_addr_needs_sync(dev, IOVA + 0x100, &backing[0], 0));
    dev->coherent = false;
    assert(nv_rs_dma_addr_needs_sync(dev, IOVA, &backing[0], 0));
    dev->coherent = true;
    dev->swiotlb_force_bounce = true;
    assert(nv_rs_dma_addr_needs_sync(dev, IOVA, &backing[0], 0));
    dev->swiotlb_force_bounce = false;
    pdev.untrusted = true;
    assert(nv_rs_dma_addr_needs_sync(dev, IOVA, &backing[0], 0));
    pdev.untrusted = false;
    dev->dma_need_sync = true;
    assert(nv_rs_dma_addr_needs_sync(dev, IOVA, &backing[0], 0));
    dev->dma_need_sync = false;

    /* 3. Whole-SG verification caches sg_sync_verified=true on clean translating IOVA
     *    when NV_RS_HAVE_DMA_DEV_NEED_SYNC is available, and fails closed otherwise. */
    sgl[0].dma_address = IOVA;
    sgl[0].dma_length = (unsigned int)P(PAGES);
    struct nv_rs_rmapi_dma_map *dm_sg = calloc(1, sizeof(*dm_sg) + PAGES * sizeof(dm_sg->encoded[0]));
    assert(dm_sg != NULL);
    dm_sg->dev = dev;
    dm_sg->count = PAGES;
    dm_sg->sg_mapped = true;
    dm_sg->sgt.sgl = sgl;
    dm_sg->sgt.nents = dm_sg->sgt.orig_nents = 1;
#ifdef NV_RS_HAVE_DMA_DEV_NEED_SYNC
    assert(!nv_rs_dma_check_whole_sg_sync(&alloc, dm_sg));
    assert(dm_sg->sg_sync_verified == true);
#else
    assert(nv_rs_dma_check_whole_sg_sync(&alloc, dm_sg));
    assert(dm_sg->sg_sync_verified == false);
#endif

    /* 4. Already-flagged dm->needs_sync=true mappings must fail closed on overlapping
     *    ranges even if dma_set_mask() later clears dma_need_sync, while unmapped
     *    non-overlapping pages remain false. */
    dm_sg->sg_sync_verified = false;
    dm_sg->needs_sync = true;
    dev->dma_need_sync = false;
    assert(check_range(dm_sg, &alloc, P(2), 8) == true);
    free(dm_sg);

    struct nv_rs_rmapi_dma_map *dm_contig = calloc(1, sizeof(*dm_contig) + PAGES * sizeof(dm_contig->encoded[0]));
    assert(dm_contig != NULL);
    dm_contig->dev = dev;
    dm_contig->count = 2;
    dm_contig->contiguous = true;
    dm_contig->needs_sync = true;
    dm_contig->encoded[0] = IOVA + 1;
    assert(check_range(dm_contig, &alloc, 0, 8) == true);
    assert(check_range(dm_contig, &alloc, P(3), 8) == false);
    free(dm_contig);

    struct nv_rs_rmapi_dma_map *dm_pp = calloc(1, sizeof(*dm_pp) + PAGES * sizeof(dm_pp->encoded[0]));
    assert(dm_pp != NULL);
    dm_pp->dev = dev;
    dm_pp->count = PAGES;
    dm_pp->needs_sync = true;
    dm_pp->encoded[2] = IOVA + P(2) + 1;
    assert(check_range(dm_pp, &alloc, P(2), 8) == true);
    assert(check_range(dm_pp, &alloc, P(3), 8) == false);
    free(dm_pp);

    return 0;
}
"""
        self._run_predicate_source(
            PREDICATE_KERNEL,
            non_gpl_main,
            ["-D__KERNEL__", "-UNV_RS_GPL_IOMMU", "-DCONFIG_IOMMU_API=1", *extra_cflags],
        )

    def _compile_and_run(self, full_src: str, extra_cflags: list[str]) -> None:
        out_dir = ROOT / "target/pci-bridge"
        out_dir.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory() as tmp, tempfile.TemporaryDirectory(dir=out_dir) as work:
            src_path = Path(tmp) / "rmapi_dma_o1_sync_test.c"
            bin_path = Path(work) / "rmapi_dma_o1_sync_test"
            src_path.write_text(full_src, encoding="utf-8")
            cc = os.environ.get("CC", "cc")
            compile_proc = subprocess.run(
                [cc, "-std=c11", "-Wall", "-Wextra", "-Werror", *extra_cflags, str(src_path), "-o", str(bin_path)],
                check=False, capture_output=True,
                text=True,
            )
            self.assertEqual(compile_proc.returncode, 0, compile_proc.stderr)
            run_proc = subprocess.run([str(bin_path)], check=False, capture_output=True, text=True, timeout=10)
            self.assertEqual(run_proc.returncode, 0, run_proc.stderr)

    def test_with_dma_dev_need_sync(self) -> None:
        self._run_lifecycle_harness(["-DNV_RS_HAVE_DMA_DEV_NEED_SYNC=1"])

    def test_without_dma_dev_need_sync(self) -> None:
        self._run_lifecycle_harness([])

    def test_production_predicate_with_dma_dev_need_sync(self) -> None:
        self._run_predicate_harness(["-DNV_RS_HAVE_DMA_DEV_NEED_SYNC=1"])

    def test_production_predicate_without_dma_dev_need_sync(self) -> None:
        self._run_predicate_harness([])

    def test_non_gpl_translating_iommu_skip_sync(self) -> None:
        self._run_non_gpl_iommu_harness(["-DNV_RS_HAVE_DMA_DEV_NEED_SYNC=1"])
        self._run_non_gpl_iommu_harness([])


if __name__ == "__main__":
    unittest.main()
