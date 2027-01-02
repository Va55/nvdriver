"""Host C verification of AMD-Vi NextLevel=7 guard-page padding in rmapi_node.c.

Compiles the exact production functions extracted from `kernel-open/nvidia/rmapi_node.c`
(`nv_rs_rmapi_dma_free_sg_pad`, `nv_rs_rmapi_dma_sg_lead_bytes`,
`nv_rs_dev_translating_domain`, `nv_rs_dev_iommu_is_amd_vi`,
`nv_rs_dev_has_amdv1_8k_iommu`, `nv_rs_sg_amdv1_nl7_bytes`, `nv_rs_rmapi_dma_sg_table_pages`,
`nv_rs_rmapi_dma_try_pad_amdv1_sgt`, `nv_rs_rmapi_dma_drop_sgt_locked`,
`nv_rs_rmapi_dma_span_base`, `nv_rs_rmapi_dma_load_segments`, `nv_rs_rmapi_dma_map_whole`,
`nv_rs_rmapi_dma_single_sg_base`, `nv_rs_rmapi_dma_unmap_whole_discard`,
`nv_rs_dma_sg_walk_start`, `nv_rs_dma_sg_walk_next`, `nv_rs_dma_sync_range`,
`nv_rs_dev_dma_skip_sync_safe`, `nv_rs_dma_check_needs_sync`,
`nv_rs_dma_check_whole_sg_sync`, `nv_rs_rmapi_os_page_dma`,
`nv_rs_rmapi_os_page_dma_batch`, `nv_rs_rmapi_os_dma_single_seg` and their cleanup) against minimal host stubs, under both
`CONFIG_IOMMU_API` and non-IOMMU builds. The scatterlist stub chains its tables
as Linux does, so code that steps from entry to entry without `sg_next()` fails.
"""

from __future__ import annotations

from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

_VM_TESTS = str(Path(__file__).resolve().parents[2] / "tests/vm")
if _VM_TESTS not in sys.path:
    sys.path.insert(0, _VM_TESTS)
from cc_helper import cc_cmd  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
RMAPI_NODE_C = ROOT / "kernel-open/nvidia/rmapi_node.c"


def extract_c_function(source: str, name: str) -> str:
    pattern = re.compile(
        rf"(?m)^(?:static|u32)[^\n;]*\b{re.escape(name)}\s*\([^;]*?\)\s*\n\{{",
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


HARNESS_PREFIX = r"""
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
typedef uint64_t phys_addr_t;

#define PAGE_SHIFT 12u
#define PAGE_SIZE  (1ULL << PAGE_SHIFT)
#define PAGE_MASK  (~(PAGE_SIZE - 1ULL))
#define U64_MAX    UINT64_MAX

#define GFP_KERNEL              0u
#define __GFP_ZERO              1u
#define DMA_ATTR_SKIP_CPU_SYNC  1UL
#define NV_RS_DMA_MAX_SEGMENT_SIZE 0x80000000u

#define IOMMU_DOMAIN_IDENTITY 2u
#define IOMMU_DOMAIN_DMA      3u

#define DIV_ROUND_UP_ULL(n, d) (((n) + (d) - 1ULL) / (d))
#define ALIGN(x, a)      (((x) + ((a) - 1ULL)) & ~((a) - 1ULL))
#define ALIGN_DOWN(x, a) ((x) & ~((a) - 1ULL))
#define struct_size(p, member, n) (sizeof(*(p)) + sizeof((p)->member[0]) * (size_t)(n))
#define min_t(type, a, b) ((type)(a) < (type)(b) ? (type)(a) : (type)(b))
static inline int no_printk(const char *fmt, ...) { (void)fmt; return 0; }
#define pr_debug(fmt, ...) no_printk(fmt, __VA_ARGS__)

enum dma_data_direction {
    DMA_BIDIRECTIONAL = 0,
    DMA_TO_DEVICE = 1,
};

struct page {
    u64 pfn;
};

struct iommu_domain {
    unsigned int type;
    unsigned long pgsize_bitmap;
};

struct device;

/* linux/iommu.h: the IOMMU instance a device is linked to, and that instance's class device. */
struct iommu_device {
    struct device *dev;
};

struct dev_iommu {
    struct iommu_device *iommu_dev;
};

struct device {
    const char *name;
    struct dev_iommu *iommu;
    struct iommu_domain *domain;
    int refs; /* taken by nv_rs_rmapi_gpu_device_get() */
    struct pci_dev *pci;
    bool skip_sync; /* the kernel's skip-sync flag */
};
struct pci_dev {
    unsigned int untrusted : 1;
};
#define dev_is_pci(d) ((d)->pci != NULL)
#define to_pci_dev(d) ((d)->pci)
#define NV_RS_HAVE_DMA_DEV_NEED_SYNC 1
static inline bool dma_dev_need_sync(const struct device *dev) { return !dev->skip_sync; }
static inline bool is_swiotlb_force_bounce(struct device *dev) { (void)dev; return false; }

#ifdef CONFIG_IOMMU_API
static inline const char *dev_name(const struct device *dev) { return dev->name; }
/* linux/dma-mapping.h: 4 GiB unless a driver sets another one */
static unsigned long g_seg_boundary = 0xffffffffUL;
static inline unsigned long dma_get_seg_boundary(struct device *dev) { (void)dev; return g_seg_boundary; }
static inline size_t str_has_prefix(const char *str, const char *prefix)
{
    size_t len = strlen(prefix);

    return strncmp(str, prefix, len) == 0 ? len : 0;
}
static inline struct iommu_domain *iommu_get_domain_for_dev(struct device *dev)
{
    return dev->domain;
}
static inline u64 page_to_pfn(const struct page *p) { return p->pfn; }
#endif

/* `page_link` holds a page, or the next chunk with SG_CHAIN, and SG_END on the last entry (linux/scatterlist.h). */
#define SG_CHAIN 1UL
#define SG_END   2UL
struct scatterlist {
    unsigned long page_link;
    unsigned int offset;
    unsigned int length;
    dma_addr_t dma_address;
    unsigned int dma_length;
};
#define SG_PER_CHUNK (PAGE_SIZE / sizeof(struct scatterlist))

struct sg_table {
    struct scatterlist *sgl;
    unsigned int nents;
    unsigned int orig_nents;
};

#ifdef CONFIG_IOMMU_API
static inline struct page *sg_page(const struct scatterlist *sg)
{
    assert(!(sg->page_link & SG_CHAIN));
    return (struct page *)(sg->page_link & ~(SG_CHAIN | SG_END));
}
static inline phys_addr_t sg_phys(const struct scatterlist *sg)
{
    return (sg_page(sg)->pfn << PAGE_SHIFT) + sg->offset;
}
#endif
static inline struct scatterlist *sg_next(struct scatterlist *sg)
{
    if (sg->page_link & SG_END)
        return NULL;
    sg++;
    if (sg->page_link & SG_CHAIN)
        sg = (struct scatterlist *)(sg->page_link & ~(SG_CHAIN | SG_END));
    return sg;
}
static inline void sg_set_page(struct scatterlist *sg, struct page *page,
                               unsigned int len, unsigned int offset)
{
    assert(!(sg->page_link & SG_CHAIN));
    sg->page_link = (sg->page_link & SG_END) | (unsigned long)page;
    sg->length = len;
    sg->offset = offset;
}

#define sg_dma_address(sg) ((sg)->dma_address)
#define sg_dma_len(sg)     ((sg)->dma_length)
#define for_each_sgtable_sg(sgt, sg, i) \
    for ((i) = 0, (sg) = (sgt)->sgl; (i) < (sgt)->orig_nents; (i)++, (sg) = sg_next(sg))
#define for_each_sgtable_dma_sg(sgt, sg, i) \
    for ((i) = 0, (sg) = (sgt)->sgl; (i) < (sgt)->nents; (i)++, (sg) = sg_next(sg))

static int g_live_pad_pages;
static int g_live_sg_tables;
static u64 g_live_sg_chunks; /* pages of scatterlist storage */
static u64 g_budget_limit = 100000;
static u64 g_extra_charged;
static u64 g_returned_reserved;
static unsigned int g_alloc_page_calls;
static bool g_fail_alloc_page;
static bool g_fail_sg_alloc;
#ifdef CONFIG_IOMMU_API
static u64 g_pad_pfn_queue[8];
static unsigned int g_pad_pfn_idx;
static unsigned int g_pad_pfn_count;
#endif
static bool g_fail_dma_map;
static bool g_fail_dma_map_when_padded;
/* How many of the next mappings succeed but leave the trailing page short by g_short_dma_bytes. */
static unsigned int g_short_dma_maps;
static u64 g_short_dma_bytes = PAGE_SIZE;
static unsigned int g_dma_unmap_calls;
static int g_live_dma_maps;
static u64 g_peak_extra_charged;
static unsigned int g_dma_map_calls;
static bool g_multi_dma_seg;
static bool g_dma_offset_map; /* every CPU segment is a DMA segment at its physical address + DMA_OFFSET */
#define DMA_OFFSET 0x800000000ULL
static u64 g_multi_dma_seg0_len;
static bool g_multi_dma_seg0_empty;
#define USUAL_IOVA 0x100000000ULL
static dma_addr_t g_dma_iova_base = USUAL_IOVA;
/* Not 0: after this many mappings the segments are the usual ones again, one from USUAL_IOVA on. */
static unsigned int g_layout_maps;

static u64 nv_rs_rmapi_total_pool_pages(void) { return 0; }
static u64 nv_rs_rmapi_total_max_pages(void) { return g_budget_limit; }
static u64 nv_rs_rmapi_memory_max_pages(void) { return g_budget_limit; }

static int *g_ledger_lock; /* set: the ledger and the registry must be used with this lock held */
static void (*g_on_dma)(void); /* at every map and unmap of a scatterlist */

static bool nv_rs_alloc_reg_charge_extra(u64 pages, bool user_pinned,
                                         u64 pool_pages, u64 total_max, u64 mem_max)
{
    assert(!g_ledger_lock || *g_ledger_lock);
    (void)user_pinned;
    (void)pool_pages;
    (void)total_max;
    if (g_extra_charged + pages > mem_max)
        return false;
    g_extra_charged += pages;
    if (g_extra_charged > g_peak_extra_charged)
        g_peak_extra_charged = g_extra_charged;
    return true;
}

static void nv_rs_alloc_reg_uncharge_extra(u64 pages, bool user_pinned)
{
    assert(!g_ledger_lock || *g_ledger_lock);
    (void)user_pinned;
    assert(pages <= g_extra_charged);
    /* Storage-before-refund invariant: remaining admitted charge must always cover
     * every still-live guard page and no overlapping second SG table may still exist. */
    assert(g_live_sg_tables <= 1);
    assert(g_extra_charged - pages >= (u64)g_live_pad_pages);
    g_extra_charged -= pages;
}

/* The driver's two wrappers take the lock themselves. */
static void set_ledger_lock(int locked)
{
    if (g_ledger_lock) {
        assert(*g_ledger_lock != locked);
        *g_ledger_lock = locked;
    }
}

static void nv_rs_rmapi_uncharge_extra(u64 pages, bool user_pinned)
{
    set_ledger_lock(1);
    nv_rs_alloc_reg_uncharge_extra(pages, user_pinned);
    set_ledger_lock(0);
}

static void nv_rs_alloc_reg_return_map_charge(u64 token, u64 pages, bool user_pinned)
{
    assert(!g_ledger_lock || *g_ledger_lock);
    (void)token;
    (void)user_pinned;
    g_returned_reserved += pages;
}

static void nv_rs_rmapi_return_map_charge(u64 token, u64 pages, bool user_pinned)
{
    set_ledger_lock(1);
    nv_rs_alloc_reg_return_map_charge(token, pages, user_pinned);
    set_ledger_lock(0);
}

static void put_device(struct device *dev) { dev->refs--; }
static void kvfree(const void *p) { free((void *)p); }

#ifdef CONFIG_IOMMU_API
static struct page *alloc_page(unsigned int gfp)
{
    struct page *p;
    assert((gfp & __GFP_ZERO) != 0);
    g_alloc_page_calls++;
    if (g_fail_alloc_page)
        return NULL;
    p = calloc(1, sizeof(*p));
    assert(p != NULL);
    if (g_pad_pfn_idx < g_pad_pfn_count)
        p->pfn = g_pad_pfn_queue[g_pad_pfn_idx++];
    else
        p->pfn = 0x900000ULL + (u64)g_live_pad_pages * 17ULL;
    g_live_pad_pages++;
    return p;
}
#endif

static void __free_page(struct page *p)
{
    assert(p != NULL && g_live_pad_pages > 0);
    g_live_pad_pages--;
    free(p);
}

static int sg_alloc_table(struct sg_table *sgt, unsigned int nents, unsigned int gfp)
{
    (void)gfp;
    if (g_fail_sg_alloc)
        return -12;
    /* __sg_alloc_table(): page-sized chunks, whose last entry links to the next one unless the table ends there */
    struct scatterlist *link = NULL;
    unsigned int left = nents;

    while (left) {
        unsigned int slots = left > SG_PER_CHUNK ? (unsigned int)SG_PER_CHUNK : left;
        unsigned int used = left > SG_PER_CHUNK ? slots - 1 : slots;
        struct scatterlist *chunk = calloc(slots, sizeof(*chunk));

        assert(chunk != NULL);
        g_live_sg_chunks++;
        if (link)
            link->page_link = (unsigned long)chunk | SG_CHAIN;
        else
            sgt->sgl = chunk;
        link = &chunk[slots - 1];
        left -= used;
        if (!left)
            link->page_link = SG_END;
    }
    sgt->orig_nents = nents;
    sgt->nents = nents;
    g_live_sg_tables++;
    return 0;
}

static void sg_free_table(struct sg_table *sgt)
{
    struct scatterlist *chunk = sgt->sgl;
    unsigned int left = sgt->orig_nents;

    assert(sgt->sgl != NULL && g_live_sg_tables > 0);
    while (left > SG_PER_CHUNK) {
        struct scatterlist *next =
            (struct scatterlist *)(chunk[SG_PER_CHUNK - 1].page_link & ~(SG_CHAIN | SG_END));

        free(chunk);
        g_live_sg_chunks--;
        chunk = next;
        left -= (unsigned int)SG_PER_CHUNK - 1;
    }
    free(chunk);
    g_live_sg_chunks--;
    sgt->sgl = NULL;
    sgt->nents = 0;
    sgt->orig_nents = 0;
    g_live_sg_tables--;
}

/* The index behind the run of adjacent PFNs that starts at `pages[i]`. */
static unsigned int pfn_run_end(struct page **pages, unsigned int n_pages, unsigned int i)
{
    do
        i++;
    while (i < n_pages && pages[i]->pfn == pages[i - 1]->pfn + 1);
    return i;
}

static int sg_alloc_table_from_pages_segment(struct sg_table *sgt, struct page **pages,
                                             unsigned int n_pages, unsigned int offset,
                                             unsigned long size, unsigned int max_segment,
                                             unsigned int gfp)
{
    struct scatterlist *sg;
    unsigned int runs = 0, i, end;
    (void)offset;
    (void)size;
    (void)max_segment;
    (void)gfp;
    for (i = 0; i < n_pages; i = pfn_run_end(pages, n_pages, i))
        runs++;
    if (sg_alloc_table(sgt, runs, gfp))
        return -12;
    sg = sgt->sgl;
    for (i = 0; i < n_pages; i = end) {
        end = pfn_run_end(pages, n_pages, i);
        sg_set_page(sg, pages[i], (end - i) * (unsigned int)PAGE_SIZE, 0);
        sg = sg_next(sg);
    }
    return 0;
}

static int dma_map_sgtable(struct device *dev, struct sg_table *sgt,
                           enum dma_data_direction dir, unsigned long attrs)
{
    struct scatterlist *sg;
    u64 total = 0;
    unsigned int i;
    (void)dev;
    (void)dir;
    (void)attrs;
    g_dma_map_calls++;
    if (g_on_dma)
        g_on_dma();
    if (g_fail_dma_map)
        return -5;
    for_each_sgtable_sg(sgt, sg, i)
        total += sg->length;
    if (g_fail_dma_map_when_padded && total > (8192ULL << PAGE_SHIFT))
        return -12;
    g_live_dma_maps++;
    if (g_short_dma_maps) {
        g_short_dma_maps--;
        total -= g_short_dma_bytes;
    }
    if (g_dma_offset_map) {
        sgt->nents = sgt->orig_nents;
        for_each_sgtable_sg(sgt, sg, i) {
            const struct page *page = (const struct page *)(sg->page_link & ~(SG_CHAIN | SG_END));

            sg->dma_address = DMA_OFFSET + (page->pfn << PAGE_SHIFT);
            sg->dma_length = sg->length;
        }
    } else if (!g_multi_dma_seg) {
        sgt->nents = 1;
        sgt->sgl[0].dma_address = g_dma_iova_base;
        sgt->sgl[0].dma_length = (unsigned int)total;
    } else {
        /* Two DMA segments: first holds `g_multi_dma_seg0_len` (or `SG[0]` when 0),
         * second holds the remainder at a distinct non-contiguous IOVA. */
        u64 first_len = g_multi_dma_seg0_empty ? 0 :
                        g_multi_dma_seg0_len ? g_multi_dma_seg0_len : (u64)sgt->sgl[0].length;
        assert(total > first_len && sgt->orig_nents >= 2);
        sgt->nents = 2;
        sgt->sgl[0].dma_address = g_dma_iova_base;
        sgt->sgl[0].dma_length = (unsigned int)first_len;
        sgt->sgl[1].dma_address = g_dma_iova_base + 0x40000000ULL;
        sgt->sgl[1].dma_length = (unsigned int)(total - first_len);
    }
    if (g_layout_maps && --g_layout_maps == 0) {
        g_multi_dma_seg = g_multi_dma_seg0_empty = false;
        g_multi_dma_seg0_len = 0;
        g_dma_iova_base = USUAL_IOVA;
    }
    return 0;
}

static void dma_unmap_sgtable(struct device *dev, struct sg_table *sgt,
                              enum dma_data_direction dir, unsigned long attrs)
{
    (void)dev;
    (void)dir;
    (void)attrs;
    /* The table is unmapped once, while it still exists. */
    assert(sgt->sgl != NULL && g_live_dma_maps > 0);
    if (g_on_dma)
        g_on_dma();
    g_live_dma_maps--;
    g_dma_unmap_calls++;
}

struct nv_rs_rmapi_alloc {
    u64 token;
    u64 count;
    struct page **pages;
    bool external_dma;
    u32 external_gpu_id;
    u64 *external_dma_addrs;
    bool user_pinned;
    bool contiguous;
};

struct list_head {
    struct list_head *next, *prev;
};

struct nv_rs_dma_sync_ctx {
    u64 offset;
    u64 length;
    u32 gpu_id;
    bool filter_gpu;
};

struct nv_rs_dma_check_ctx {
    const struct nv_rs_rmapi_alloc *alloc;
    u64 offset;
    u64 length;
    bool needs_sync;
};

@DMA_MAP_STRUCT@

struct sync_rec {
    dma_addr_t addr;
    size_t size;
    bool for_device;
};
struct check_rec {
    dma_addr_t addr;
    u64 pfn;
    u64 in_page_off;
};

static u64 g_sync_calls;
static dma_addr_t g_first_sync_addr;
static struct sync_rec g_sync_log[16];
static u64 g_check_calls;
static dma_addr_t g_first_check_addr;
static u64 g_first_check_pfn;
static struct check_rec g_check_log[16];
static dma_addr_t g_bounced_addr; /* the one page that needs a sync, 0 for none */

static void log_sync(struct device *dev, dma_addr_t addr, size_t size, enum dma_data_direction dir, bool for_device)
{
    (void)dev;
    (void)dir;
    if (g_sync_calls == 0)
        g_first_sync_addr = addr;
    if (g_sync_calls < 16) {
        g_sync_log[g_sync_calls].addr = addr;
        g_sync_log[g_sync_calls].size = size;
        g_sync_log[g_sync_calls].for_device = for_device;
    }
    g_sync_calls++;
}

static void dma_sync_single_for_device(struct device *dev, dma_addr_t addr,
                                       size_t size, enum dma_data_direction dir)
{
    log_sync(dev, addr, size, dir, true);
}

static void dma_sync_single_for_cpu(struct device *dev, dma_addr_t addr,
                                    size_t size, enum dma_data_direction dir)
{
    log_sync(dev, addr, size, dir, false);
}

static bool nv_rs_dma_addr_needs_sync(struct device *dev, dma_addr_t addr,
                                      struct page *page, u64 in_page_off)
{
    (void)dev;
    if (g_check_calls == 0) {
        g_first_check_addr = addr;
        g_first_check_pfn = page->pfn;
    }
    if (g_check_calls < 16) {
        g_check_log[g_check_calls].addr = addr;
        g_check_log[g_check_calls].pfn = page->pfn;
        g_check_log[g_check_calls].in_page_off = in_page_off;
    }
    g_check_calls++;
    return g_bounced_addr != 0 && addr == g_bounced_addr;
}

/* What the two lookups need besides the functions above. The registry holds one map. */
#define NV_RS_STATUS_BUSY_RETRY       0x00000003u
#define NV_RS_STATUS_INVALID_ADDRESS  0x0000001eu
#define NV_RS_STATUS_INVALID_ARGUMENT 0x0000001fu
#define NV_RS_STATUS_NO_MEMORY        0x00000051u
#define NV_RS_STATUS_NOT_SUPPORTED    0x00000056u
#define NV_RS_DMA_SCAN_BUDGET         256u
#define BITS_PER_LONG (sizeof(unsigned long) * 8u)
#define BITS_TO_LONGS(nr) (((nr) + BITS_PER_LONG - 1u) / BITS_PER_LONG)
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define WARN_ON_ONCE(cond) assert(!(cond))

struct mutex {
    int locked;
};
static struct mutex nv_rs_rmapi_alloc_lock;
static struct list_head nv_rs_rmapi_pending_unmap_list = {
    &nv_rs_rmapi_pending_unmap_list, &nv_rs_rmapi_pending_unmap_list
};
static u32 nv_rs_rmapi_total_pending_dma_unmaps;
static bool nv_rs_rmapi_pending_unmap_had_busy;
static u64 nv_rs_rmapi_extra_charge_need;
static bool nv_rs_rmapi_extra_charge_user_pinned;

static struct nv_rs_rmapi_alloc *g_alloc;
static struct device *g_gpu;
static struct nv_rs_rmapi_dma_map *g_registered;
static u64 g_record_reserved; /* map pages the record was admitted with and has not handed to a map */
static bool g_fail_map_alloc, g_fail_insert, g_gpu_gone, g_fail_retain;
static int g_alloc_refs, g_wakes;
static u32 g_whole_sync_rc; /* why a synced map of the whole allocation is refused; 0: it is not */

static void mutex_lock(struct mutex *m) { assert(!m->locked); m->locked = 1; }
static void (*g_on_unlock)(void); /* while the lock is still held */
static void mutex_unlock(struct mutex *m)
{
    assert(m->locked);
    if (g_on_unlock)
        g_on_unlock();
    m->locked = 0;
}
static void INIT_LIST_HEAD(struct list_head *list) { list->next = list; list->prev = list; }
static void list_add(struct list_head *entry, struct list_head *head)
{
    entry->next = head->next;
    entry->prev = head;
    head->next->prev = entry;
    head->next = entry;
}
static void list_del_init(struct list_head *entry)
{
    entry->next->prev = entry->prev;
    entry->prev->next = entry->next;
    INIT_LIST_HEAD(entry);
}
static bool test_bit(unsigned long nr, const unsigned long *addr)
{
    return ((addr[nr / BITS_PER_LONG] >> (nr % BITS_PER_LONG)) & 1UL) != 0;
}
static void *kvcalloc(size_t n, size_t size, unsigned int gfp) { (void)gfp; return calloc(n, size); }
static phys_addr_t page_to_phys(const struct page *page) { return page->pfn << PAGE_SHIFT; }
static bool dev_is_dma_coherent(struct device *dev) { (void)dev; return true; }
static dma_addr_t dma_map_page(struct device *dev, struct page *page, size_t offset, size_t size,
                               enum dma_data_direction dir)
{
    (void)dev; (void)offset; (void)size; (void)dir;
    g_live_dma_maps++;
    return DMA_OFFSET + page_to_phys(page);
}
static bool dma_mapping_error(struct device *dev, dma_addr_t addr) { (void)dev; (void)addr; return false; }
static void dma_unmap_page_attrs(struct device *dev, dma_addr_t addr, size_t size, enum dma_data_direction dir,
                                 unsigned long attrs)
{
    (void)dev; (void)addr; (void)size; (void)dir; (void)attrs;
    g_live_dma_maps--;
}
static struct device *nv_rs_rmapi_gpu_device_get(u32 gpu_id) { (void)gpu_id; g_gpu->refs++; return g_gpu; }
static void nv_rs_rmapi_gpu_ensure_default_dma(u32 gpu_id) { (void)gpu_id; }
static bool nv_rs_rmapi_gpu_device_live(u32 gpu_id, struct device *dev)
{
    (void)gpu_id;
    return dev == g_gpu && !g_gpu_gone;
}
static struct nv_rs_rmapi_alloc *nv_rs_rmapi_alloc_find(u64 token) { return token == g_alloc->token ? g_alloc : NULL; }
static enum dma_data_direction nv_rs_rmapi_alloc_dma_dir(const struct nv_rs_rmapi_alloc *alloc)
{
    (void)alloc;
    return DMA_BIDIRECTIONAL;
}
static struct nv_rs_rmapi_dma_map *nv_rs_rmapi_dma_map_alloc(u64 count)
{
    return g_fail_map_alloc ? NULL : calloc(1, struct_size((struct nv_rs_rmapi_dma_map *)NULL, encoded, count));
}
static struct nv_rs_rmapi_dma_map *nv_rs_dma_reg_find(const struct nv_rs_rmapi_alloc *alloc, u32 gpu_id,
                                                     struct device *dev)
{
    (void)alloc; (void)gpu_id; (void)dev;
    return g_registered;
}
static u32 nv_rs_dma_reg_insert(const struct nv_rs_rmapi_alloc *alloc, u32 gpu_id, struct device *dev,
                                struct nv_rs_rmapi_dma_map *dm, bool needs_sync)
{
    (void)alloc; (void)gpu_id; (void)dev; (void)needs_sync;
    assert(nv_rs_rmapi_alloc_lock.locked);
    if (g_fail_insert)
        return NV_RS_STATUS_NO_MEMORY;
    g_registered = dm;
    return 0;
}
static void nv_rs_dma_reg_remove(const struct nv_rs_rmapi_alloc *alloc, u32 gpu_id, struct device *dev)
{
    (void)alloc; (void)gpu_id; (void)dev;
    g_registered = NULL;
}
static void nv_rs_dma_reg_clear_needs_sync(const struct nv_rs_rmapi_alloc *alloc, u32 gpu_id, struct device *dev)
{
    (void)alloc; (void)gpu_id; (void)dev;
}
/* AllocLedger::charge_map: the record's reservation first, the rest from the budget. */
static bool nv_rs_alloc_reg_charge_map(u64 token, u64 map_pages, bool user_pinned, u64 pool_pages, u64 total_max,
                                       u64 mem_max, u64 *reserved)
{
    u64 own = map_pages < g_record_reserved ? map_pages : g_record_reserved;

    assert(token == g_alloc->token && nv_rs_rmapi_alloc_lock.locked);
    if (!nv_rs_alloc_reg_charge_extra(map_pages - own, user_pinned, pool_pages, total_max, mem_max))
        return false;
    g_record_reserved -= own;
    *reserved = own;
    return true;
}
static u64 nv_rs_alloc_reg_map_fresh_need(u64 token, u64 map_pages) { (void)token; (void)map_pages; return 0; }
static bool nv_rs_rmapi_pool_fit_fresh(u64 fresh, bool user_pinned) { (void)fresh; (void)user_pinned; return false; }
static bool nv_rs_rmapi_extra_charge_try_reclaim(u32 rc, int *attempt, u64 fresh_map, bool dm_pinned, u64 extra_need,
                                                 bool extra_pinned)
{
    (void)rc; (void)attempt; (void)fresh_map; (void)dm_pinned; (void)extra_need; (void)extra_pinned;
    return false;
}
static int nv_rs_rmapi_has_pending_dma_unmap_locked(const struct nv_rs_rmapi_alloc *alloc, u64 start, u64 count)
{
    (void)alloc; (void)start; (void)count;
    return 0;
}
static int nv_rs_rmapi_has_pending_dma_unmap_budget_locked(const struct nv_rs_rmapi_alloc *alloc, u64 start,
                                                           u64 count, size_t *budget)
{
    (void)budget;
    return nv_rs_rmapi_has_pending_dma_unmap_locked(alloc, start, count);
}
static u32 nv_rs_rmapi_dma_can_admit_range_locked(const struct nv_rs_rmapi_alloc *alloc,
                                                  struct nv_rs_rmapi_dma_map *exclude, u64 start, u64 count,
                                                  bool needs_sync)
{
    (void)exclude; (void)start;
    return needs_sync && count == alloc->count ? g_whole_sync_rc : 0;
}
static u32 nv_rs_rmapi_dma_can_admit_range_budget_locked(const struct nv_rs_rmapi_alloc *alloc,
                                                         struct nv_rs_rmapi_dma_map *exclude, u64 start, u64 count,
                                                         bool needs_sync, size_t *budget)
{
    (void)budget;
    return nv_rs_rmapi_dma_can_admit_range_locked(alloc, exclude, start, count, needs_sync);
}
static u32 nv_rs_rmapi_dma_mark_needs_sync_range_locked(const struct nv_rs_rmapi_alloc *alloc, u32 gpu_id,
                                                        struct nv_rs_rmapi_dma_map *dm, u64 start, u64 count)
{
    (void)alloc; (void)gpu_id; (void)dm; (void)start; (void)count;
    return 0;
}
static u32 nv_rs_rmapi_dma_mark_needs_sync_range_peers_locked(const struct nv_rs_rmapi_alloc *alloc, u32 gpu_id,
                                                              struct nv_rs_rmapi_dma_map *dm, u64 start, u64 count,
                                                              unsigned long *bits, size_t *budget)
{
    (void)bits; (void)budget;
    return nv_rs_rmapi_dma_mark_needs_sync_range_locked(alloc, gpu_id, dm, start, count);
}
static void nv_rs_rmapi_dma_map_drop_pfn_bits(struct nv_rs_rmapi_dma_map *dm) { (void)dm; }
static void nv_rs_rmapi_dma_map_note_page_mapped(struct nv_rs_rmapi_dma_map *dm, const struct nv_rs_rmapi_alloc *alloc,
                                                 u64 page_index)
{
    (void)alloc; (void)page_index;
    dm->mapped_pages_count++;
}
static u32 nv_rs_rmapi_os_page_dma_batch_per_page_locked(const struct nv_rs_rmapi_alloc *alloc, u32 gpu_id,
                                                         struct nv_rs_rmapi_dma_map *dm, u64 start_page, u64 count,
                                                         u64 *dmas_out, bool created, unsigned long *new_bits,
                                                         u64 *new_count, size_t *budget)
{
    (void)gpu_id; (void)created; (void)new_bits; (void)new_count; (void)budget;
    for (u64 i = start_page; i < start_page + count; i++) {
        if (!dm->encoded[i]) {
            dm->encoded[i] = dma_map_page(dm->dev, alloc->pages[i], 0, PAGE_SIZE, dm->dir) + 1;
            nv_rs_rmapi_dma_map_note_page_mapped(dm, alloc, i);
        }
        *dmas_out++ = dm->encoded[i] - 1;
    }
    return 0;
}
static bool nv_rs_alloc_reg_retain_ptr(struct nv_rs_rmapi_alloc *alloc)
{
    assert(alloc == g_alloc && nv_rs_rmapi_alloc_lock.locked);
    if (g_fail_retain)
        return false;
    g_alloc_refs++;
    return true;
}
static bool nv_rs_alloc_reg_put_ptr(struct nv_rs_rmapi_alloc *alloc, u64 *charge)
{
    (void)charge;
    assert(alloc == g_alloc && nv_rs_rmapi_alloc_lock.locked && g_alloc_refs > 0);
    g_alloc_refs--;
    return false;
}
static void nv_rs_rmapi_alloc_destroy(struct nv_rs_rmapi_alloc *alloc, u64 charge)
{
    (void)alloc; (void)charge;
    assert(!"the registry still holds the allocation");
}
static void nv_rs_rmapi_pending_unmap_wake(bool kick_events) { assert(!kick_events); g_wakes++; }
#define LIST_HEAD(name) struct list_head name = { &(name), &(name) }
#define list_del list_del_init
#define list_for_each_entry(pos, head, member)                                                   \
    for (pos = (void *)((char *)(head)->next - offsetof(__typeof__(*pos), member));              \
         &pos->member != (head);                                                                 \
         pos = (void *)((char *)pos->member.next - offsetof(__typeof__(*pos), member)))
"""

HARNESS_MAIN = r"""
static struct nv_rs_rmapi_dma_map *alloc_dm(struct device *dev, u64 count)
{
    struct nv_rs_rmapi_dma_map *dm =
        calloc(1, sizeof(*dm) + (size_t)count * sizeof(dm->encoded[0]));
    assert(dm != NULL);
    dm->dev = dev;
    dm->dir = DMA_BIDIRECTIONAL;
    dm->count = count;
    dm->charge = nv_rs_rmapi_dma_map_pages(count); /* as a single-page lookup pays; the tests of the price set others */
    return dm;
}

static void build_contig_pages(struct page *backing, struct page **ptrs,
                               u64 count, u64 start_pfn)
{
    for (u64 i = 0; i < count; i++) {
        backing[i].pfn = start_pfn + i;
        ptrs[i] = &backing[i];
    }
}

static bool all_encoded_clear(const struct nv_rs_rmapi_dma_map *dm)
{
    for (u64 i = 0; i < dm->count; i++)
        if (dm->encoded[i] != 0)
            return false;
    return true;
}

/* One lookup of `count` pages of `g_alloc` with `own` map pages reserved by the record and `budget` pages of headroom. */
static u32 look_up(bool batch, u64 own, u64 budget, u64 *dmas)
{
    g_record_reserved = own;
    g_returned_reserved = 0;
    g_budget_limit = budget;
    return batch ? nv_rs_rmapi_os_page_dma_batch(7, g_alloc->token, 1, 4, dmas) :
                   nv_rs_rmapi_os_page_dma(7, g_alloc->token, 1, dmas);
}

/* What the record and the budget hold after `look_up(.., own, ..)`, and that nothing else is left without a map. */
static void check_ledger(u64 own)
{
    const struct nv_rs_rmapi_dma_map *dm = g_registered;

    assert(g_record_reserved + g_returned_reserved + (dm ? dm->reserved : 0) == own);
    assert(g_extra_charged == (dm ? dm->charge - dm->reserved + dm->sg_pad_charge : 0));
    assert(g_gpu->refs == (dm ? 1 : 0) && !nv_rs_rmapi_alloc_lock.locked);
    if (!dm)
        assert(g_live_dma_maps == 0 && g_live_sg_tables == 0 && g_live_sg_chunks == 0 && g_live_pad_pages == 0);
}

static void use_alloc(struct nv_rs_rmapi_alloc *alloc, struct device *dev, struct page **pages, u64 count)
{
    *alloc = (struct nv_rs_rmapi_alloc){ .token = 0x42, .count = count, .pages = pages };
    g_alloc = alloc;
    g_gpu = dev;
    g_gpu->refs = 0; /* the maps above never took their reference */
}

/* Unmaps and frees the registered map; the record and the budget have everything back afterwards. */
static void drop_registered(u64 own)
{
    struct nv_rs_rmapi_dma_map *dm = g_registered;

    mutex_lock(&nv_rs_rmapi_alloc_lock);
    g_registered = NULL;
    nv_rs_rmapi_dma_map_unmap_pending_unlock(g_alloc, dm, DMA_ATTR_SKIP_CPU_SYNC);
    check_ledger(own);
}

static void check_lookups(struct device *dev, struct page **pages, u64 count, bool pads)
{
    static struct nv_rs_rmapi_alloc alloc;
    const u64 array = nv_rs_rmapi_dma_array_pages(count), with_table = nv_rs_rmapi_dma_map_pages(count);
    const u64 owns[] = { 0, 1, with_table - array, array - 1, array, with_table - 1, with_table };

    use_alloc(&alloc, dev, pages, count);
    for (int batch = 0; batch < 2; batch++) {
        for (size_t o = 0; o < ARRAY_SIZE(owns); o++) {
            /* The single-page lookup pays for the scatterlist as well, the batched one for the page addresses. */
            const u64 paid = batch ? array : with_table;
            const u64 own = owns[o], fresh = paid > own ? paid - own : 0;
            u64 dmas[4] = { 0 };

            /* One page short of the whole price: refused, and nothing is held. */
            if (fresh) {
                assert(look_up(batch, own, fresh - 1, dmas) == NV_RS_STATUS_NO_MEMORY);
                check_ledger(own);
            }
            /* No memory for the map, then none for its registry entry with the scatterlist mapped. */
            g_fail_map_alloc = true;
            assert(look_up(batch, own, fresh, dmas) == NV_RS_STATUS_NO_MEMORY);
            check_ledger(own);
            g_fail_map_alloc = false;
            g_fail_insert = true;
            assert(look_up(batch, own, 100000, dmas) == NV_RS_STATUS_NO_MEMORY);
            check_ledger(own);
            g_fail_insert = false;
            for (int whole = 0; whole < 2; whole++) {
                g_fail_dma_map = !whole;
                assert(look_up(batch, own, whole && pads ? 100000 : fresh, dmas) == 0);
                assert(g_registered && g_registered->sg_mapped == whole);
                assert((g_registered->sg_pad_page != NULL) == (whole && pads));
                assert(g_registered->charge == (whole ? paid : array));
                check_ledger(own);
                /* The map exists now: another lookup is free, also without any headroom. */
                g_budget_limit = 0;
                {
                    u64 again[4], own_left = g_record_reserved, extra = g_extra_charged;

                    assert((batch ? nv_rs_rmapi_os_page_dma_batch(7, alloc.token, 1, 4, again) :
                                    nv_rs_rmapi_os_page_dma(7, alloc.token, 1, again)) == 0);
                    assert(again[0] == dmas[0] && (!batch || again[3] == dmas[3]));
                    assert(g_record_reserved == own_left && g_extra_charged == extra);
                }
                drop_registered(own);
            }
        }
    }
    g_budget_limit = 100000;
}

/* What the two guard-page fields cost a map that has no guard page (stock divergence SD-26): they take the place of two
 * page addresses, so the page count whose addresses filled the last page exactly without them, and the one below it,
 * need one page more. Every other count costs what it did. check_lookups() holds both lookups to that price: admitted
 * with exactly that much headroom, refused with one page less. */
static void check_header_cost(struct device *dev, struct page **pages)
{
    const struct nv_rs_rmapi_dma_map *dm = NULL;
    const u64 without = offsetof(struct nv_rs_rmapi_dma_map, encoded) -
                        sizeof(dm->sg_pad_page) - sizeof(dm->sg_pad_charge);

    /* SD-26 names these numbers: whoever changes the header has to correct them there too. */
    assert(without == 216 && offsetof(struct nv_rs_rmapi_dma_map, encoded) == 232);
    assert((PAGE_SIZE - without) / sizeof(u64) == 485);
    for (u64 filled = 1; filled <= 2; filled++) {
        const u64 full = (filled * PAGE_SIZE - without) / sizeof(u64);

        assert(without + full * sizeof(u64) == filled * PAGE_SIZE);
        assert(nv_rs_rmapi_dma_array_pages(full - 2) == filled);
        assert(nv_rs_rmapi_dma_array_pages(full - 1) == filled + 1);
        assert(nv_rs_rmapi_dma_array_pages(full) == filled + 1);
        assert(nv_rs_rmapi_dma_array_pages(full + 1) == filled + 1); /* as without the fields */
        for (u64 count = full - 2; count <= full + 1; count++)
            check_lookups(dev, pages, count, false);
    }
}

/* A batched lookup with headroom for the page addresses alone, 17 pages for 32 MiB: admitted on every IOMMU, with the
 * unpadded scatterlist or, when that fails, page by page. */
static void check_array_only_headroom(struct device *dev, struct page **pages, u64 count)
{
    static struct nv_rs_rmapi_alloc alloc;
    const u64 array = nv_rs_rmapi_dma_array_pages(count);

    use_alloc(&alloc, dev, pages, count);
    for (int fail = 0; fail < 3; fail++) {
        u64 dmas[4] = { 0 };

        g_fail_sg_alloc = fail == 1;
        g_fail_dma_map = fail == 2;
        assert(look_up(true, 0, array, dmas) == 0);
        g_fail_sg_alloc = false;
        g_fail_dma_map = false;
        assert(g_registered != NULL && g_registered->sg_mapped == (fail == 0));
        assert(g_registered->sg_pad_page == NULL && g_registered->sg_pad_charge == 0);
        for (u64 i = 0; i < 4; i++)
            assert(dmas[i] == (fail ? DMA_OFFSET + page_to_phys(pages[1 + i]) :
                                      g_dma_iova_base + ((1 + i) << PAGE_SHIFT)));
        assert(g_registered->charge == array && g_registered->reserved == 0 && g_extra_charged == array);
        assert(g_live_dma_maps == (fail ? 4 : 1));
        check_ledger(0);
        drop_registered(0);
        assert(g_extra_charged == 0 && g_returned_reserved == 0);
    }
    g_budget_limit = 100000;
}

/* The scatterlist maps, one page of it needs CPU syncs, and that is refused for the whole allocation: the scatterlist
 * goes with its guard page and what that cost. The lookup maps its own pages one by one then; a contiguous allocation
 * has no such fallback. */
static void check_refused_sync(struct device *dev, struct page **pages, u64 count, bool pads)
{
    static struct nv_rs_rmapi_alloc alloc;
    const u64 array = nv_rs_rmapi_dma_array_pages(count), owns[] = { 0, nv_rs_rmapi_dma_map_pages(count) };

    use_alloc(&alloc, dev, pages, count);
    g_bounced_addr = g_dma_iova_base + (pads ? PAGE_SIZE : 0) + ((count - 1) << PAGE_SHIFT); /* the last page */
    g_whole_sync_rc = NV_RS_STATUS_NOT_SUPPORTED;
    for (int variant = 0; variant < 4; variant++) {
        const bool batch = variant & 1;

        alloc.contiguous = variant & 2;
        for (size_t o = 0; o < ARRAY_SIZE(owns); o++) {
            const u64 looked_up = batch ? 4 : 1;
            u64 dmas[4] = { 0 };
            u32 rc;

            g_alloc_page_calls = 0;
            g_dma_map_calls = 0;
            g_dma_unmap_calls = 0;
            rc = look_up(batch, owns[o], 100000, dmas);
            assert((g_alloc_page_calls != 0) == pads);
            assert(g_dma_map_calls == 1 && g_dma_unmap_calls == 1);
            assert(g_live_pad_pages == 0 && g_live_sg_tables == 0 && g_live_sg_chunks == 0);
            if (alloc.contiguous) {
                assert(rc == NV_RS_STATUS_NOT_SUPPORTED && g_registered == NULL);
                check_ledger(owns[o]);
                continue;
            }
            assert(rc == 0 && g_registered != NULL && !g_registered->sg_mapped && !g_registered->needs_sync);
            assert(g_registered->sg_pad_page == NULL && g_registered->sg_pad_charge == 0);
            assert(g_registered->charge == array && (u64)g_live_dma_maps == looked_up);
            for (u64 i = 0; i < looked_up; i++)
                assert(dmas[i] == DMA_OFFSET + page_to_phys(pages[1 + i]));
            check_ledger(owns[o]);
            drop_registered(owns[o]);
        }
    }
    g_bounced_addr = 0;
    g_whole_sync_rc = 0;
    g_budget_limit = 100000;
}

static bool g_gone_in_map; /* the GPU is removed while its map is being made */

/* A map or unmap without the lock: removal of this GPU waits for it, removal of another one does not. */
static void check_unlocked_dma(void)
{
    static struct device other;

    assert(!nv_rs_rmapi_alloc_lock.locked && g_alloc_refs > 0);
    mutex_lock(&nv_rs_rmapi_alloc_lock);
    assert(nv_rs_rmapi_has_pending_unmap_for_dev_locked(g_gpu));
    assert(!nv_rs_rmapi_has_pending_unmap_for_dev_locked(&other));
    mutex_unlock(&nv_rs_rmapi_alloc_lock);
    if (g_gone_in_map)
        g_gpu_gone = true;
}

/* Removal of the GPU can look whenever the lock is free: it has to find every live map. */
static void check_map_is_known(void)
{
    assert(g_live_dma_maps == 0 || g_registered || nv_rs_rmapi_has_pending_unmap_for_dev_locked(g_gpu));
}

/* The map of a new allocation: made without the lock, and after every outcome nothing is left but the map. */
static void check_gtt_map(struct device *dev, struct page **pages, u64 count, bool pads)
{
    enum { MAPPED, ONE_PAGE, GONE, NO_REFERENCE, NO_BUDGET, NO_RECORD, NO_DMA_MAP, NEEDS_SYNC, GONE_IN_MAP, NO_INSERT,
           OUTCOMES };
    static struct nv_rs_rmapi_alloc alloc;
    const u64 array = nv_rs_rmapi_dma_array_pages(count);
    const u64 owns[] = { 0, 1, array, nv_rs_rmapi_dma_map_pages(count) };

    use_alloc(&alloc, dev, pages, count);
    g_ledger_lock = &nv_rs_rmapi_alloc_lock.locked;
    g_on_dma = check_unlocked_dma;
    for (int outcome = 0; outcome < OUTCOMES; outcome++) {
        for (size_t o = 0; o < ARRAY_SIZE(owns); o++) {
            const bool tried = outcome == MAPPED || outcome > NO_RECORD;

            if (outcome == NO_BUDGET && owns[o] >= array)
                continue;
            alloc.count = outcome == ONE_PAGE ? 1 : count;
            g_gpu_gone = outcome == GONE;
            g_fail_retain = outcome == NO_REFERENCE;
            g_fail_map_alloc = outcome == NO_RECORD;
            g_fail_dma_map = outcome == NO_DMA_MAP;
            g_bounced_addr = outcome == NEEDS_SYNC ? g_dma_iova_base + (pads ? PAGE_SIZE : 0) : 0;
            g_gone_in_map = outcome == GONE_IN_MAP;
            g_fail_insert = outcome == NO_INSERT;
            g_record_reserved = owns[o];
            g_returned_reserved = 0;
            g_budget_limit = outcome == NO_BUDGET ? 0 : 100000;
            g_wakes = 0;
            g_dma_map_calls = 0;
            g_on_unlock = check_map_is_known;
            nv_rs_rmapi_gtt_map_unlocked(7, alloc.token);
            g_on_unlock = NULL;
            g_fail_retain = false;
            assert((g_registered != NULL) == (outcome == MAPPED) && (g_dma_map_calls != 0) == tried);
            assert((g_wakes != 0) == (tried || outcome == NO_RECORD) && g_alloc_refs == 0);
            check_ledger(owns[o]);
            g_gpu_gone = false;
            mutex_lock(&nv_rs_rmapi_alloc_lock);
            assert(!nv_rs_rmapi_has_pending_unmap_for_dev_locked(dev));
            mutex_unlock(&nv_rs_rmapi_alloc_lock);
            if (outcome == MAPPED) {
                u64 dmas[4];

                assert(!g_registered->unlocked && g_registered->sg_mapped);
                assert((g_registered->sg_pad_page != NULL) == pads && g_dma_map_calls == 1);
                assert(nv_rs_rmapi_os_page_dma_batch(7, alloc.token, 0, 4, dmas) == 0 && g_dma_map_calls == 1);
                for (u64 i = 0; i < 4; i++)
                    assert(dmas[i] == g_dma_iova_base + (((pads ? 1 : 0) + i) << PAGE_SHIFT));
                drop_registered(owns[o]);
            }
        }
    }
    g_fail_insert = g_gone_in_map = false;
    g_ledger_lock = NULL;
    g_on_dma = NULL;
    g_budget_limit = 100000;
}

#ifdef CONFIG_IOMMU_API
/* One single-segment lookup of the pages from `start` on with an empty registry, `budget` pages of headroom and nothing
 * reserved by the record. */
static u32 look_up_single(u64 start, u64 budget, u64 *base)
{
    g_record_reserved = 0;
    g_returned_reserved = 0;
    g_budget_limit = budget;
    g_check_calls = 0;
    g_alloc_page_calls = 0;
    g_dma_map_calls = 0;
    *base = 0;
    return nv_rs_rmapi_os_dma_single_seg(7, g_alloc->token, start, g_alloc->count - start, base);
}

/* The single-segment lookup of a buffer that gets a guard page. */
static void check_single_seg(struct device *dev, struct page **pages, u64 count)
{
    static struct nv_rs_rmapi_alloc alloc;
    const u64 array = nv_rs_rmapi_dma_array_pages(count);
    const u64 peak = array + 4, keep = 2; /* two candidates and two tables; the guard page and its table */
    u64 base, dmas[4];

    use_alloc(&alloc, dev, pages, count);

    /* The answer is the address behind the guard page, and the batched lookup reads the same record. With one page of
     * headroom less there is no guard page, and that is no reason to decline. The skip-sync flag leaves one page to ask
     * about: page 0 of the allocation, at its own address. */
    for (int fits = 0; fits < 2; fits++) {
        for (int skip_sync = 0; skip_sync < 2; skip_sync++) {
            const u64 page0 = USUAL_IOVA + (fits ? PAGE_SIZE : 0);

            dev->skip_sync = skip_sync;
            assert(look_up_single(3, peak - 1 + (u64)fits, &base) == 0 && base == page0 + 3 * PAGE_SIZE);
            assert(g_registered && (g_registered->sg_pad_page != NULL) == fits && g_registered->sg_sync_verified);
            assert(g_check_calls == (skip_sync ? 1 : count));
            assert(g_check_log[0].addr == page0 && g_check_log[0].pfn == pages[0]->pfn && !g_check_log[0].in_page_off);
            assert(g_extra_charged == array + (fits ? keep : 0));
            check_ledger(0);
            assert(nv_rs_rmapi_os_page_dma_batch(7, alloc.token, count - 4, 4, dmas) == 0);
            for (u64 i = 0; i < 4; i++)
                assert(dmas[i] == page0 + ((count - 4 + i) << PAGE_SHIFT));
            /* the segment is one page longer than the allocation, but that is the guard page */
            assert(nv_rs_rmapi_os_dma_single_seg(7, alloc.token, 0, count + 1, &base) == NV_RS_STATUS_INVALID_ARGUMENT);
            assert(g_dma_map_calls == 1);
            drop_registered(0);
        }
    }
    dev->skip_sync = false;

    /* No memory for the registry slot: the guard page and what it cost go with the table. */
    g_fail_insert = true;
    assert(look_up_single(3, 100000, &base) == NV_RS_STATUS_NO_MEMORY && base == 0 && g_alloc_page_calls == 1);
    check_ledger(0);
    g_fail_insert = false;

    /* The last page needs a sync, and that is refused for the whole range: the lookup declines, also when the refusal
     * was no memory, and leaves nothing behind. A request for a part of the pages drops the table on another path.
     * A guard page in a bounce buffer needs no sync. */
    for (int refusal = 0; refusal < 4; refusal++) {
        g_whole_sync_rc = refusal & 1 ? NV_RS_STATUS_NO_MEMORY : NV_RS_STATUS_NOT_SUPPORTED;
        g_bounced_addr = USUAL_IOVA + (count << PAGE_SHIFT);
        assert(look_up_single(refusal & 2 ? 3 : 0, 100000, &base) == NV_RS_STATUS_NOT_SUPPORTED && base == 0);
        assert(g_registered == NULL && g_alloc_page_calls == 1);
        check_ledger(0);
    }
    g_bounced_addr = USUAL_IOVA;
    assert(look_up_single(3, 100000, &base) == 0 && g_registered->sg_pad_page && g_registered->sg_sync_verified);
    drop_registered(0);
    g_whole_sync_rc = 0;
    g_bounced_addr = 0;

    /* Several segments, the first of them the guard page alone or with three pages: declined, and the record with its
     * guard page stays for the batched lookup. */
    for (u64 beside = 0; beside <= 3; beside += 3) {
        g_multi_dma_seg = true;
        g_multi_dma_seg0_len = (1 + beside) * PAGE_SIZE;
        assert(look_up_single(3, 100000, &base) == NV_RS_STATUS_NOT_SUPPORTED && base == 0);
        assert(g_registered && g_registered->sg_pad_page && g_registered->sgt.nents == 2);
        assert(g_registered->sg_sync_verified && g_check_calls == count);
        check_ledger(0);
        assert(nv_rs_rmapi_os_page_dma_batch(7, alloc.token, 0, 4, dmas) == 0 && g_dma_map_calls == 1);
        for (u64 i = 0; i < 4; i++)
            assert(dmas[i] == (i < beside ? USUAL_IOVA + ((1 + i) << PAGE_SHIFT) :
                                            USUAL_IOVA + 0x40000000ULL + ((i - beside) << PAGE_SHIFT)));
        drop_registered(0);
    }
    g_multi_dma_seg = false;
    g_multi_dma_seg0_len = 0;

    /* The padded table is one page short: the segment is as long as the allocation, but the guard page is part of it.
     * The unpadded one is mapped and asked about on its own: the address found clean or bounced is its, and the price is
     * that of a map without a guard page. */
    for (int bounced = 0; bounced < 2; bounced++) {
        g_short_dma_bytes = PAGE_SIZE;
        g_short_dma_maps = 1;
        g_bounced_addr = bounced ? USUAL_IOVA + ((count - 1) << PAGE_SHIFT) : 0;
        assert(look_up_single(3, 100000, &base) == 0 && base == USUAL_IOVA + 3 * PAGE_SIZE);
        assert(g_alloc_page_calls == 1 && g_dma_map_calls == 2 && g_registered->sg_pad_page == NULL);
        assert(g_registered->needs_sync == bounced && g_registered->sg_sync_verified == !bounced);
        assert(g_check_calls == count && g_check_log[0].addr == USUAL_IOVA && g_extra_charged == array);
        check_ledger(0);
        drop_registered(0);
    }
    g_bounced_addr = 0;
    g_budget_limit = 100000;
}

/* What was found out about one table is not carried over to the next one of the same record. */
static void check_verdict_goes_with_table(struct device *dev, struct page **pages, u64 count)
{
    struct nv_rs_rmapi_alloc alloc = { .count = count, .pages = pages };
    struct nv_rs_rmapi_dma_map *dm = alloc_dm(dev, count);

    assert(nv_rs_rmapi_dma_map_whole(dm, pages) && dm->sg_pad_page);
    assert(!nv_rs_dma_check_whole_sg_sync(&alloc, dm) && dm->sg_sync_verified);
    nv_rs_rmapi_dma_unmap_whole_discard(dm);
    assert(!dm->sg_sync_verified);

    /* also inside nv_rs_rmapi_dma_map_whole(), from the refused padded table to the unpadded one */
    dm->sg_sync_verified = true;
    g_short_dma_bytes = PAGE_SIZE;
    g_short_dma_maps = 1;
    assert(nv_rs_rmapi_dma_map_whole(dm, pages) && !dm->sg_pad_page && !dm->sg_sync_verified);
    g_bounced_addr = USUAL_IOVA + PAGE_SIZE; /* page 0 of the padded table, page 1 of this one */
    assert(nv_rs_dma_check_whole_sg_sync(&alloc, dm) && !dm->sg_sync_verified);
    g_bounced_addr = 0;
    nv_rs_rmapi_dma_unmap_whole_discard(dm);
    free(dm);
}

/* The length test of the skip-sync shortcut: a segment as long as the allocation is one page short behind a guard page. */
static void check_shortcut_length(struct device *dev, struct page **pages, u64 count)
{
    struct nv_rs_rmapi_alloc alloc = { .count = count, .pages = pages };
    struct nv_rs_rmapi_dma_map *dm = alloc_dm(dev, count);

    dev->skip_sync = true;
    assert(nv_rs_rmapi_dma_map_whole(dm, pages) && dm->sg_pad_page && dm->sgt.nents == 1);
    for (int whole = 0; whole < 2; whole++) {
        dm->sgt.sgl->dma_length = (unsigned int)((count + (u64)whole) << PAGE_SHIFT);
        assert(nv_rs_dma_check_whole_sg_sync(&alloc, dm) == !whole && dm->sg_sync_verified == whole);
    }
    dev->skip_sync = false;
    nv_rs_rmapi_dma_unmap_whole_discard(dm);
    free(dm);
}
#endif

int main(void)
{
    struct iommu_domain dom_amdv1 = {
        .type = IOMMU_DOMAIN_DMA,
        .pgsize_bitmap = PAGE_SIZE | (PAGE_SIZE << 1) | (PAGE_SIZE << 9),
    };
    struct iommu_domain dom_vtd = {
        .type = IOMMU_DOMAIN_DMA,
        .pgsize_bitmap = PAGE_SIZE | (PAGE_SIZE << 9),
    };
    struct iommu_domain dom_ident = {
        .type = IOMMU_DOMAIN_IDENTITY,
        .pgsize_bitmap = PAGE_SIZE | (PAGE_SIZE << 1),
    };
    /* The names the kernel's IOMMU drivers register their instances under. */
    struct device ivhd = { .name = "ivhd0" };
    struct device dmar = { .name = "dmar0" };
    struct device viommu = { .name = "0000:00:03.0" };
    struct iommu_device amd_iommu = { .dev = &ivhd };
    struct iommu_device intel_iommu = { .dev = &dmar };
    struct iommu_device virtio_iommu = { .dev = &viommu };
    struct dev_iommu on_amd = { .iommu_dev = &amd_iommu };
    struct dev_iommu on_intel = { .iommu_dev = &intel_iommu };
    struct dev_iommu on_virtio = { .iommu_dev = &virtio_iommu };
    struct device dev_amd = { .iommu = &on_amd, .domain = &dom_amdv1 };
    struct device dev_vtd = { .iommu = &on_intel, .domain = &dom_vtd };
    /* An unaffected translating domain with exactly the AMD-Vi v1 capabilities. */
    struct device dev_virtio = { .iommu = &on_virtio, .domain = &dom_amdv1 };
    struct device dev_ident = { .iommu = &on_amd, .domain = &dom_ident };
    struct device dev_none = { .domain = NULL };

#ifdef CONFIG_IOMMU_API
    /* 1. IOMMU capability gate. */
    assert(nv_rs_dev_has_amdv1_8k_iommu(&dev_amd) == true);
    assert(nv_rs_dev_has_amdv1_8k_iommu(&dev_vtd) == false);
    assert(nv_rs_dev_has_amdv1_8k_iommu(&dev_ident) == false);
    assert(nv_rs_dev_has_amdv1_8k_iommu(&dev_none) == false);
    assert(nv_rs_dev_has_amdv1_8k_iommu(NULL) == false);
    assert(nv_rs_dev_has_amdv1_8k_iommu(&dev_virtio) == false);
    {
        /* AMD-Vi without 8 KiB pages (v2 tables, or v1 limited to 4 KiB). */
        struct device dev_amd_v2 = { .iommu = &on_amd, .domain = &dom_vtd };
        /* A domain whose IOMMU instance is not known is not assumed to be AMD-Vi. */
        struct iommu_device unnamed = { .dev = NULL };
        struct dev_iommu on_none = { .iommu_dev = NULL };
        struct dev_iommu on_unnamed = { .iommu_dev = &unnamed };
        struct device dev_no_iommu = { .iommu = NULL, .domain = &dom_amdv1 };
        struct device dev_no_instance = { .iommu = &on_none, .domain = &dom_amdv1 };
        struct device dev_unnamed = { .iommu = &on_unnamed, .domain = &dom_amdv1 };

        assert(nv_rs_dev_has_amdv1_8k_iommu(&dev_amd_v2) == false);
        assert(nv_rs_dev_has_amdv1_8k_iommu(&dev_no_iommu) == false);
        assert(nv_rs_dev_has_amdv1_8k_iommu(&dev_no_instance) == false);
        assert(nv_rs_dev_has_amdv1_8k_iommu(&dev_unnamed) == false);
    }
#endif

    /* Allocate reusable 32 MiB (8192 pages) backing array. */
    enum { N_32M = 8192 };
    struct page *backing = calloc(N_32M, sizeof(*backing));
    struct page **ptrs = calloc(N_32M, sizeof(*ptrs));
    assert(backing && ptrs);

    /* 2. Small (< 32 MiB, e.g. 2 MiB = 512 pages) buffer shifted by 8 KiB is NEVER padded. */
    build_contig_pages(backing, ptrs, 512, 0x100002ULL);
    struct nv_rs_rmapi_dma_map *dm_small = alloc_dm(&dev_amd, 512);
    assert(nv_rs_rmapi_dma_map_whole(dm_small, ptrs) == true);
    assert(dm_small->sg_pad_page == NULL);
    assert(nv_rs_rmapi_dma_sg_lead_bytes(dm_small) == 0);
    nv_rs_rmapi_dma_unmap_whole_discard(dm_small);
    free(dm_small);
    assert(g_live_pad_pages == 0 && g_live_sg_tables == 0);

    /* 3. 32 MiB buffer shifted by 8 KiB (start_pfn = 0x100002 -> bit 12 matches 0, bit 13 differs):
     *    100% NextLevel=7 (`8 KiB .. 256 KiB`), +4 KiB shift reduces NL7 to 0. */
    build_contig_pages(backing, ptrs, N_32M, 0x100002ULL);

    /* 3a. Intel VT-d & identity domains never pad. */
    struct nv_rs_rmapi_dma_map *dm_vtd = alloc_dm(&dev_vtd, N_32M);
    assert(nv_rs_rmapi_dma_map_whole(dm_vtd, ptrs) == true);
    assert(dm_vtd->sg_pad_page == NULL);
    nv_rs_rmapi_dma_unmap_whole_discard(dm_vtd);
    free(dm_vtd);

    /* 3a'. Nor does another IOMMU that advertises 8 KiB pages; its DMA base keeps its alignment. */
    {
        struct nv_rs_rmapi_dma_map *dm_virtio = alloc_dm(&dev_virtio, N_32M);
        u64 base = 0;

        assert(nv_rs_rmapi_dma_map_whole(dm_virtio, ptrs) == true);
        assert(dm_virtio->sg_pad_page == NULL);
        assert(nv_rs_rmapi_dma_single_sg_base(dm_virtio, &base) == true && base == g_dma_iova_base);
        nv_rs_rmapi_dma_unmap_whole_discard(dm_virtio);
        free(dm_virtio);
    }

    /* 3a''. Nor does an untrusted PCI device on AMD-Vi: the kernel maps its entries one by one. A trusted one does. */
    for (unsigned int untrusted = 0; untrusted < 2; untrusted++) {
        struct pci_dev pdev = { .untrusted = untrusted };
        struct device dev_pci = { .iommu = &on_amd, .domain = &dom_amdv1, .pci = &pdev };
        struct nv_rs_rmapi_dma_map *dm_pci = alloc_dm(&dev_pci, N_32M);

        assert(nv_rs_rmapi_dma_map_whole(dm_pci, ptrs) == true);
#ifdef CONFIG_IOMMU_API
        assert((dm_pci->sg_pad_page != NULL) == !untrusted);
#endif
        nv_rs_rmapi_dma_unmap_whole_discard(dm_pci);
        free(dm_pci);
    }

    struct nv_rs_rmapi_dma_map *dm_id = alloc_dm(&dev_ident, N_32M);
    assert(nv_rs_rmapi_dma_map_whole(dm_id, ptrs) == true);
    assert(dm_id->sg_pad_page == NULL);
    nv_rs_rmapi_dma_unmap_whole_discard(dm_id);
    free(dm_id);

    /* 3b. AMD-Vi translating domain pads, offsets base/sync/check by PAGE_SIZE, frees cleanly. */
    struct nv_rs_rmapi_dma_map *dm = alloc_dm(&dev_amd, N_32M);
    assert(nv_rs_rmapi_dma_map_whole(dm, ptrs) == true);
    {
        u64 base = 0;
        u64 expected_lead =
#ifdef CONFIG_IOMMU_API
            PAGE_SIZE;
        assert(dm->sg_pad_page != NULL);
        assert(g_live_pad_pages == 1);
#else
            0;
        (void)dev_none;
        assert(dm->sg_pad_page == NULL);
#endif
        assert(nv_rs_rmapi_dma_sg_lead_bytes(dm) == expected_lead);
        assert(nv_rs_rmapi_dma_single_sg_base(dm, &base) == true);
        assert(base == g_dma_iova_base + expected_lead);

        /* Sync range starts at real page 0 -> DMA addr = g_dma_iova_base + expected_lead. */
        struct nv_rs_dma_sync_ctx sctx = { .offset = 0, .length = 2 * PAGE_SIZE, .filter_gpu = false };
        g_sync_calls = 0;
        g_first_sync_addr = 0;
        nv_rs_dma_sync_range(dm, &sctx, true);
        assert(g_sync_calls == 2 && g_first_sync_addr == g_dma_iova_base + expected_lead);

        /* Check needs_sync maps real page 0 to g_dma_iova_base + expected_lead & pages[0]. */
        struct nv_rs_rmapi_alloc alloc = { .count = N_32M, .pages = ptrs };
        struct nv_rs_dma_check_ctx cctx = { .alloc = &alloc, .offset = 0, .length = 2 * PAGE_SIZE, .needs_sync = false };
        g_check_calls = 0;
        g_first_check_addr = 0;
        g_first_check_pfn = 0;
        nv_rs_dma_check_needs_sync(dm, &cctx);
        assert(cctx.needs_sync == false && g_check_calls == 2);
        assert(g_first_check_addr == g_dma_iova_base + expected_lead && g_first_check_pfn == 0x100002ULL);

#ifdef CONFIG_IOMMU_API
        /* Overflow guard on sync_range returns without syncing. */
        sctx.offset = U64_MAX - 0x100ULL;
        sctx.length = 0x100ULL;
        g_sync_calls = 0;
        nv_rs_dma_sync_range(dm, &sctx, true);
        assert(g_sync_calls == 0);

        /* Overflow guard on check_needs_sync fails closed (`needs_sync = true`). */
        cctx.offset = U64_MAX - 0x100ULL;
        cctx.length = 0x100ULL;
        cctx.needs_sync = false;
        nv_rs_dma_check_needs_sync(dm, &cctx);
        assert(cctx.needs_sync == true);
#endif
    }
    nv_rs_rmapi_dma_unmap_whole_discard(dm);
    assert(dm->sg_pad_page == NULL && g_live_pad_pages == 0 && g_live_sg_tables == 0);
    free(dm);

    /* 3c. 512 CPU segments of 16 pages, each its own DMA segment: the table has several chunks, and the addresses, the
     *     sync and the needs-sync check follow its links, with the guard page (which moves every entry by one) and
     *     without. */
    {
        enum { RUN = 16 };
        struct device *devs[2] = { &dev_amd, &dev_vtd };
        struct nv_rs_rmapi_alloc alloc = { .count = N_32M, .pages = ptrs };

        for (u64 run = 0; run < N_32M / RUN; run++)
            build_contig_pages(backing + run * RUN, ptrs + run * RUN, RUN, 0x100002ULL + run * 4 * RUN);
        g_dma_offset_map = true;
        for (int d = 0; d < 2; d++) {
            dm = alloc_dm(devs[d], N_32M);
            assert(nv_rs_rmapi_dma_map_whole(dm, ptrs) == true);
#ifdef CONFIG_IOMMU_API
            assert((dm->sg_pad_page != NULL) == (d == 0));
#endif
            assert(dm->sgt.nents == N_32M / RUN + (dm->sg_pad_page ? 1 : 0) && g_live_sg_chunks == 5);
            for (u64 p = 0; p < N_32M; p++)
                assert(dm->encoded[p] == DMA_OFFSET + (ptrs[p]->pfn << PAGE_SHIFT) + 1);
            /* the entries before and after the first link, whichever run they hold */
            for (u64 run = SG_PER_CHUNK - 2; run <= SG_PER_CHUNK; run++) {
                u64 first = run * RUN - 4;
                struct nv_rs_dma_sync_ctx sctx = { .offset = first * PAGE_SIZE + 0x40, .length = 8 * PAGE_SIZE };
                struct nv_rs_dma_check_ctx cctx = {
                    .alloc = &alloc, .offset = sctx.offset, .length = sctx.length,
                };

                g_sync_calls = 0;
                nv_rs_dma_sync_range(dm, &sctx, true);
                g_check_calls = 0;
                nv_rs_dma_check_needs_sync(dm, &cctx);
                assert(g_sync_calls == 9 && g_check_calls == 9 && !cctx.needs_sync);
                for (u64 i = 0; i < 9; i++) {
                    u64 in_page = i ? 0 : 0x40;
                    dma_addr_t addr = DMA_OFFSET + (ptrs[first + i]->pfn << PAGE_SHIFT) + in_page;

                    assert(g_sync_log[i].addr == addr && g_check_log[i].addr == addr);
                    assert(g_sync_log[i].size == (i == 0 ? PAGE_SIZE - 0x40 : i == 8 ? 0x40 : PAGE_SIZE));
                    assert(g_check_log[i].pfn == ptrs[first + i]->pfn && g_check_log[i].in_page_off == in_page);
                }
            }
            nv_rs_rmapi_dma_unmap_whole_discard(dm);
            free(dm);
            assert(g_live_pad_pages == 0 && g_live_sg_chunks == 0 && g_extra_charged == 0);
        }
        g_dma_offset_map = false;
        build_contig_pages(backing, ptrs, N_32M, 0x100002ULL);
    }

#ifdef CONFIG_IOMMU_API
    /* 4. Adjacent-PFN retry: first pad PFN == pages[0] - 1 retried once -> succeeds. */
    g_pad_pfn_queue[0] = 0x100001ULL; /* adjacent to 0x100002 */
    g_pad_pfn_queue[1] = 0x555555ULL;
    g_pad_pfn_idx = 0;
    g_pad_pfn_count = 2;
    dm = alloc_dm(&dev_amd, N_32M);
    assert(nv_rs_rmapi_dma_map_whole(dm, ptrs) == true);
    assert(dm->sg_pad_page != NULL && dm->sg_pad_page->pfn == 0x555555ULL && g_live_pad_pages == 1);
    nv_rs_rmapi_dma_unmap_whole_discard(dm);
    free(dm);
    assert(g_live_pad_pages == 0 && g_live_sg_tables == 0);

    /* 4b. Both pad PFNs adjacent -> both freed, falls back unpadded cleanly. */
    g_pad_pfn_queue[0] = 0x100001ULL;
    g_pad_pfn_queue[1] = 0x100001ULL;
    g_pad_pfn_idx = 0;
    g_pad_pfn_count = 2;
    dm = alloc_dm(&dev_amd, N_32M);
    assert(nv_rs_rmapi_dma_map_whole(dm, ptrs) == true);
    assert(dm->sg_pad_page == NULL && g_live_pad_pages == 0);
    nv_rs_rmapi_dma_unmap_whole_discard(dm);
    free(dm);
    g_pad_pfn_count = 0;

    /* 5. Clean >= 512 KiB / 2 MiB THP buffer (start_pfn aligned to 2 MiB = 512 pages):
     *    bytes_nl7 == 0, fast_large == 32 MiB -> NEVER padded. */
    build_contig_pages(backing, ptrs, N_32M, 0x200000ULL);
    dm = alloc_dm(&dev_amd, N_32M);
    assert(nv_rs_rmapi_dma_map_whole(dm, ptrs) == true);
    assert(dm->sg_pad_page == NULL && g_live_pad_pages == 0);
    nv_rs_rmapi_dma_unmap_whole_discard(dm);
    free(dm);

    /* 5b. Predominantly 2 MiB THP (75% clean 2M + 25% - 1M = 21.875% NL7): THP guard protects it. */
    /* First 6144 pages (24 MiB) clean 2M aligned; last 2048 pages split: 1536 (6 MiB) shifted +8K NL7, 512 clean 2M. */
    build_contig_pages(backing, ptrs, 6144, 0x200000ULL);
    build_contig_pages(backing + 6144, ptrs + 6144, 1536, 0x300002ULL);
    build_contig_pages(backing + 7680, ptrs + 7680, 512, 0x400000ULL);
    dm = alloc_dm(&dev_amd, N_32M);
    assert(nv_rs_rmapi_dma_map_whole(dm, ptrs) == true);
    assert(dm->sg_pad_page == NULL && g_live_pad_pages == 0);
    nv_rs_rmapi_dma_unmap_whole_discard(dm);
    free(dm);

    /* 5c. Predominantly 2 MiB THP (20 MiB = 62.5% aligned THP + 12 MiB = 37.5% NL7):
     *     even though bytes_nl7 >= 25% of total_bytes, fast_large > 50% must prevent
     *     padding from splitting the aligned THP region into 4 KiB PTEs. */
    build_contig_pages(backing, ptrs, 5120, 0x200000ULL);
    build_contig_pages(backing + 5120, ptrs + 5120, 3072, 0x300002ULL);
    dm = alloc_dm(&dev_amd, N_32M);
    assert(nv_rs_rmapi_dma_map_whole(dm, ptrs) == true);
    assert(dm->sg_pad_page == NULL && g_live_pad_pages == 0);
    nv_rs_rmapi_dma_unmap_whole_discard(dm);
    free(dm);

    /* 6. Mixed-parity buffer (12 MiB even NL7 + 20 MiB odd 4K): +4 KiB shift would increase NL7
     *    (padded_nl7 = 20 MiB - 8 KiB > bytes_nl7 = 12 MiB), so NOT padded. */
    build_contig_pages(backing, ptrs, 3072, 0x100002ULL);
    build_contig_pages(backing + 3072, ptrs + 3072, 5120, 0x300003ULL);
    dm = alloc_dm(&dev_amd, N_32M);
    assert(nv_rs_rmapi_dma_map_whole(dm, ptrs) == true);
    assert(dm->sg_pad_page == NULL && g_live_pad_pages == 0);
    nv_rs_rmapi_dma_unmap_whole_discard(dm);
    free(dm);

    /* 7a. Multi-segment DMA table with guard alone in segment 0 skips guard page. */
    build_contig_pages(backing, ptrs, N_32M, 0x100002ULL);
    g_multi_dma_seg = true;
    g_multi_dma_seg0_len = 0;
    dm = alloc_dm(&dev_amd, N_32M);
    assert(nv_rs_rmapi_dma_map_whole(dm, ptrs) == true);
    assert(dm->sg_pad_page != NULL && dm->sgt.nents == 2);
    assert(dm->encoded[0] == (g_dma_iova_base + 0x40000000ULL) + 1);
    assert(dm->encoded[N_32M - 1] == (g_dma_iova_base + 0x40000000ULL + ((N_32M - 1) << PAGE_SHIFT)) + 1);
    nv_rs_rmapi_dma_unmap_whole_discard(dm);
    free(dm);

    /* 7b. Multi-segment DMA table where segment 0 holds BOTH the 4 KiB guard page and the
     *     first 3 real pages (`4 * PAGE_SIZE` at `seg0_base`), while segment 1 holds real
     *     pages `3..N_32M` at `seg1_base`: verify encoded addresses, cross-segment sync
     *     ranges (for device & for CPU), and cross-segment needs-sync page/addr pairing. */
    g_multi_dma_seg0_len = 4 * PAGE_SIZE;
    dm = alloc_dm(&dev_amd, N_32M);
    assert(nv_rs_rmapi_dma_map_whole(dm, ptrs) == true);
    {
        dma_addr_t seg0_base = g_dma_iova_base;
        dma_addr_t seg1_base = g_dma_iova_base + 0x40000000ULL;
        struct nv_rs_rmapi_alloc alloc = { .count = N_32M, .pages = ptrs };
        /* Request `[2*PAGE + 0x200, 5*PAGE + 0x300)` spans real pages 2 (end of seg0),
         * 3, 4, and 5 (start of seg1). */
        struct nv_rs_dma_sync_ctx sctx = {
            .offset = 2 * PAGE_SIZE + 0x200ULL,
            .length = 3 * PAGE_SIZE + 0x100ULL,
            .filter_gpu = false,
        };
        struct nv_rs_dma_check_ctx cctx = {
            .alloc = &alloc,
            .offset = sctx.offset,
            .length = sctx.length,
            .needs_sync = false,
        };

        assert(dm->sg_pad_page != NULL && dm->sgt.nents == 2);
        assert(dm->encoded[0] == (seg0_base + 1 * PAGE_SIZE) + 1);
        assert(dm->encoded[1] == (seg0_base + 2 * PAGE_SIZE) + 1);
        assert(dm->encoded[2] == (seg0_base + 3 * PAGE_SIZE) + 1);
        assert(dm->encoded[3] == seg1_base + 1);
        assert(dm->encoded[4] == (seg1_base + 1 * PAGE_SIZE) + 1);
        assert(dm->encoded[N_32M - 1] == (seg1_base + ((N_32M - 4) << PAGE_SHIFT)) + 1);

        for (int pass = 0; pass < 2; pass++) {
            g_sync_calls = 0;
            nv_rs_dma_sync_range(dm, &sctx, pass == 0);
            assert(g_sync_calls == 4);
            for (int i = 0; i < 4; i++)
                assert(g_sync_log[i].for_device == (pass == 0));
            assert(g_sync_log[0].addr == seg0_base + 3 * PAGE_SIZE + 0x200ULL &&
                   g_sync_log[0].size == PAGE_SIZE - 0x200ULL);
            assert(g_sync_log[1].addr == seg1_base && g_sync_log[1].size == PAGE_SIZE);
            assert(g_sync_log[2].addr == seg1_base + PAGE_SIZE && g_sync_log[2].size == PAGE_SIZE);
            assert(g_sync_log[3].addr == seg1_base + 2 * PAGE_SIZE &&
                   g_sync_log[3].size == 0x300ULL);
        }

        g_check_calls = 0;
        nv_rs_dma_check_needs_sync(dm, &cctx);
        assert(cctx.needs_sync == false && g_check_calls == 4);
        assert(g_check_log[0].addr == seg0_base + 3 * PAGE_SIZE + 0x200ULL &&
               g_check_log[0].pfn == 0x100002ULL + 2 && g_check_log[0].in_page_off == 0x200ULL);
        assert(g_check_log[1].addr == seg1_base &&
               g_check_log[1].pfn == 0x100002ULL + 3 && g_check_log[1].in_page_off == 0);
        assert(g_check_log[2].addr == seg1_base + PAGE_SIZE &&
               g_check_log[2].pfn == 0x100002ULL + 4 && g_check_log[2].in_page_off == 0);
        assert(g_check_log[3].addr == seg1_base + 2 * PAGE_SIZE &&
               g_check_log[3].pfn == 0x100002ULL + 5 && g_check_log[3].in_page_off == 0);

        /* A bounced page is reported, and the check stops there. */
        g_bounced_addr = seg1_base;
        g_check_calls = 0;
        nv_rs_dma_check_needs_sync(dm, &cctx);
        assert(cctx.needs_sync == true && g_check_calls == 2);
        g_bounced_addr = 0;

        /* A request past the allocation's pages fails closed, without looking at a page that does not exist. */
        alloc.count = 4;
        cctx.needs_sync = false;
        g_check_calls = 0;
        nv_rs_dma_check_needs_sync(dm, &cctx);
        assert(cctx.needs_sync == true && g_check_calls == 2);
    }
    nv_rs_rmapi_dma_unmap_whole_discard(dm);
    free(dm);
    g_multi_dma_seg = false;
    g_multi_dma_seg0_len = 0;
    assert(g_live_pad_pages == 0 && g_live_sg_tables == 0);

    /* 8. dma_map_sgtable failure frees both sgt and sg_pad_page, retries unpadded, and
     *    returns false cleanly with zero leak when unpadded also fails. */
    g_fail_dma_map = true;
    g_dma_map_calls = 0;
    dm = alloc_dm(&dev_amd, N_32M);
    assert(nv_rs_rmapi_dma_map_whole(dm, ptrs) == false);
    assert(g_dma_map_calls == 2); /* padded attempt + unpadded fallback attempt */
    assert(dm->sg_pad_page == NULL &&
           g_live_pad_pages == 0 && g_live_sg_tables == 0 && g_extra_charged == 0);
    free(dm);
    g_fail_dma_map = false;

    /* 8b. Arch Minor #2: when DMA mapping rejects ONLY the enlarged padded span,
     *     nv_rs_rmapi_dma_map_whole() retries unpadded and preserves whole-buffer adjacency! */
    g_fail_dma_map_when_padded = true;
    g_dma_map_calls = 0;
    dm = alloc_dm(&dev_amd, N_32M);
    assert(nv_rs_rmapi_dma_map_whole(dm, ptrs) == true);
    assert(g_dma_map_calls == 2);
    assert(dm->sg_mapped == true && dm->sg_pad_page == NULL &&
           g_live_pad_pages == 0 && g_extra_charged == 0);
    {
        u64 base = 0;
        assert(nv_rs_rmapi_dma_single_sg_base(dm, &base) && base == g_dma_iova_base);
    }
    nv_rs_rmapi_dma_unmap_whole_discard(dm);
    free(dm);
    g_fail_dma_map_when_padded = false;

    /* 8c. The padded table maps but its segments leave the last page uncovered (by a full page
     *     or by 1 byte): it is unmapped, the addresses already read back are cleared, the guard
     *     page and its charge go once, and the unpadded table is mapped instead. Both segment
     *     layouts read addresses back before failing. */
    for (int multi = 0; multi < 2; multi++) {
        static const u64 short_cases[2] = { PAGE_SIZE, 1ULL };

        if (multi) {
            /* The stub splits a table only when it has a second entry to put the split in. */
            build_contig_pages(backing + N_32M / 2, ptrs + N_32M / 2, N_32M / 2, 0x300002ULL);
        }
        for (int sc = 0; sc < 2; sc++) {
            u64 base = 0;

            g_multi_dma_seg = multi != 0;
            g_multi_dma_seg0_len = 4 * PAGE_SIZE;
            g_short_dma_bytes = short_cases[sc];
            g_short_dma_maps = 1;
            g_dma_map_calls = 0;
            g_dma_unmap_calls = 0;
            g_alloc_page_calls = 0;
            dm = alloc_dm(&dev_amd, N_32M);
            assert(nv_rs_rmapi_dma_map_whole(dm, ptrs) == true);
            assert(g_dma_map_calls == 2 && g_dma_unmap_calls == 1 && g_live_dma_maps == 1);
            assert(g_alloc_page_calls == 1 && g_live_pad_pages == 0 && g_live_sg_tables == 1);
            assert(dm->sg_mapped == true && dm->sg_pad_page == NULL &&
                   g_extra_charged == 0);
            if (multi) {
                assert(dm->encoded[0] == g_dma_iova_base + 1);
                assert(dm->encoded[4] == g_dma_iova_base + 0x40000000ULL + 1);
                assert(dm->encoded[N_32M - 1] ==
                       g_dma_iova_base + 0x40000000ULL + ((N_32M - 5ULL) << PAGE_SHIFT) + 1);
            } else {
                assert(all_encoded_clear(dm));
                assert(nv_rs_rmapi_dma_single_sg_base(dm, &base) && base == g_dma_iova_base);
            }
            nv_rs_rmapi_dma_unmap_whole_discard(dm);
            assert(all_encoded_clear(dm) && g_dma_unmap_calls == 2 && g_live_dma_maps == 0);
            free(dm);
        }
    }

    /* 8d. Both attempts leave the last page uncovered: both are unmapped and nothing is left for
     *     the per-page fallback to trip over. */
    g_short_dma_bytes = PAGE_SIZE;
    for (int multi = 0; multi < 2; multi++) {
        g_multi_dma_seg = multi != 0;
        g_short_dma_maps = 2;
        g_dma_map_calls = 0;
        g_dma_unmap_calls = 0;
        g_alloc_page_calls = 0;
        dm = alloc_dm(&dev_amd, N_32M);
        assert(nv_rs_rmapi_dma_map_whole(dm, ptrs) == false);
        assert(g_dma_map_calls == 2 && g_dma_unmap_calls == 2 && g_live_dma_maps == 0);
        assert(g_alloc_page_calls == 1 && g_live_pad_pages == 0 && g_live_sg_tables == 0);
        assert(dm->sg_mapped == false && dm->sg_pad_page == NULL &&
               g_extra_charged == 0 && all_encoded_clear(dm));
        free(dm);
    }

    /* 8e. An unusable DMA segment refuses a table with a guard page, and the unpadded one is mapped instead. One
     *     without a guard page is held to the same rule: when its segments are no better, nothing stays mapped. */
    build_contig_pages(backing, ptrs, N_32M, 0x100002ULL);
    build_contig_pages(backing + N_32M / 2, ptrs + N_32M / 2, N_32M / 2, 0x300002ULL);
    {
        const dma_addr_t usual = USUAL_IOVA, last_page = 0 - (dma_addr_t)PAGE_SIZE;
        const struct { bool multi, empty; u64 seg0_len; dma_addr_t base; } unusable[] = {
            { true, false, 4 * PAGE_SIZE + 0x800ULL, usual }, /* two that meet inside a page */
            /* two that meet inside the guard page: the first real page would start at an unaligned address */
            { true, false, 0x800ULL, usual },
            { false, false, 0, usual + 0x800ULL },
            { true, true, 0, usual }, /* an empty one before the one with the guard page */
            { false, false, 0, last_page }, /* the address behind the guard page would be 0 */
            { true, false, 4 * PAGE_SIZE, last_page - 0x40000000ULL }, /* the same in the second segment */
        };

        for (size_t c = 0; c < ARRAY_SIZE(unusable); c++) {
            for (unsigned int refused = 1; refused <= 2; refused++) {
                const bool used = refused == 1; /* the unpadded table */
                u64 base = 0;

                g_multi_dma_seg = unusable[c].multi;
                g_multi_dma_seg0_len = unusable[c].seg0_len;
                g_multi_dma_seg0_empty = unusable[c].empty;
                g_dma_iova_base = unusable[c].base;
                g_layout_maps = refused;
                g_dma_map_calls = 0;
                g_dma_unmap_calls = 0;
                g_alloc_page_calls = 0;
                dm = alloc_dm(&dev_amd, N_32M);
                assert(nv_rs_rmapi_dma_map_whole(dm, ptrs) == used && dm->sg_mapped == used);
                assert(g_dma_map_calls == 2 && g_dma_unmap_calls == refused && g_alloc_page_calls == 1);
                assert(dm->sg_pad_page == NULL && dm->sg_pad_charge == 0 && g_live_pad_pages == 0);
                assert(g_extra_charged == 0 && g_live_sg_tables == used && g_live_dma_maps == used);
                assert(all_encoded_clear(dm));
                assert(nv_rs_rmapi_dma_single_sg_base(dm, &base) == used && base == (used ? USUAL_IOVA : 0));
                nv_rs_rmapi_dma_unmap_whole_discard(dm);
                free(dm);
            }
        }
    }
    assert(g_live_dma_maps == 0 && g_live_sg_tables == 0 && g_live_pad_pages == 0 && g_extra_charged == 0);
    build_contig_pages(backing, ptrs, N_32M, 0x100002ULL);

    /* 9. The guard page is admitted by its peak: two candidates, and both tables (one page each here) as far as the map
     *    did not pay for a table. A single-page lookup did, a batched one did not. One page less refuses the padding
     *    without allocating a guard page, and the unpadded table is mapped. */
    for (int batch = 0; batch < 2; batch++) {
        const u64 peak = batch ? 4 : 2, keep = batch ? 2 : 1;

        for (int fits = 0; fits < 2; fits++) {
            g_budget_limit = peak - 1 + (u64)fits;
            g_alloc_page_calls = 0;
            g_peak_extra_charged = 0;
            dm = alloc_dm(&dev_amd, N_32M);
            if (batch)
                dm->charge = nv_rs_rmapi_dma_array_pages(N_32M);
            assert(nv_rs_rmapi_dma_map_whole(dm, ptrs) == true);
            assert((dm->sg_pad_page != NULL) == fits && g_alloc_page_calls == (unsigned int)fits);
            assert(g_peak_extra_charged == (fits ? peak : 0) && g_extra_charged == (fits ? keep : 0));
            nv_rs_rmapi_dma_unmap_whole_discard(dm);
            assert(g_extra_charged == 0);
            free(dm);
        }
    }
    g_budget_limit = 100000;

    /* 10. alloc_page OOM & sg_alloc_table failure free pad storage before refunding charge. */
    g_fail_alloc_page = true;
    dm = alloc_dm(&dev_amd, N_32M);
    assert(nv_rs_rmapi_dma_map_whole(dm, ptrs) == true);
    assert(dm->sg_pad_page == NULL &&
           g_live_pad_pages == 0 && g_extra_charged == 0);
    nv_rs_rmapi_dma_unmap_whole_discard(dm);
    free(dm);
    g_fail_alloc_page = false;

    {
        u64 bytes_nl7 = 0;
        dm = alloc_dm(&dev_amd, N_32M);
        assert(sg_alloc_table_from_pages_segment(&dm->sgt, ptrs, N_32M, 0,
                                                 (unsigned long)N_32M << PAGE_SHIFT,
                                                 NV_RS_DMA_MAX_SEGMENT_SIZE, GFP_KERNEL) == 0);
        g_fail_sg_alloc = true;
        assert(nv_rs_rmapi_dma_try_pad_amdv1_sgt(dm, ptrs, &bytes_nl7) == false);
        assert(dm->sg_pad_page == NULL &&
               g_live_pad_pages == 0 && g_extra_charged == 0);
        g_fail_sg_alloc = false;
        sg_free_table(&dm->sgt);
        free(dm);
    }

    /* 11. Normal teardown via nv_rs_rmapi_dma_map_free_unmapped frees pad before refunding. */
    dm = alloc_dm(&dev_amd, N_32M);
    dm->reserved = dm->charge;
    dm->alloc_token = 77;
    assert(nv_rs_rmapi_dma_map_whole(dm, ptrs) == true);
    assert(dm->sg_pad_page != NULL && g_extra_charged == 1);
    dma_unmap_sgtable(dm->dev, &dm->sgt, dm->dir, 0); /* by its caller, unlocked */
    nv_rs_rmapi_dma_map_free_unmapped(dm);
    assert(g_live_pad_pages == 0 && g_live_sg_tables == 0 && g_extra_charged == 0 &&
           g_returned_reserved == nv_rs_rmapi_dma_map_pages(N_32M));

    /* 12. The storage of a chained table: nv_rs_rmapi_dma_sg_table_pages() is what sg_alloc_table() really allocates. */
    {
        const unsigned int ppsg = (unsigned int)SG_PER_CHUNK;
        struct page syn_pg = { .pfn = 0x100002ULL };
        struct page *syn_ptrs[1] = { &syn_pg };
        struct scatterlist *sg;
        unsigned int i;
        u64 bytes_nl7 = 0;

        for (unsigned int n = 1; n <= 4 * ppsg; n++) {
            struct sg_table sgt;

            assert(sg_alloc_table(&sgt, n, GFP_KERNEL) == 0);
            assert(nv_rs_rmapi_dma_sg_table_pages(n) == g_live_sg_chunks);
            sg_free_table(&sgt);
            assert(g_live_sg_chunks == 0);
        }

        /* 12a. orig_nents = 2*ppsg - 1 (exact total = N_32M pages) in a batched lookup, which paid for no table: the
         *      old one has 2 pages, the one with the guard page 3, so the peak is 2 + 2 + 3 = 7 and 1 + 3 stay. */
        {
            unsigned int n255 = 2 * ppsg - 1;
            u64 rem_pages = N_32M;

            assert(n255 <= N_32M / 2);
            dm = alloc_dm(&dev_amd, N_32M);
            dm->charge = nv_rs_rmapi_dma_array_pages(N_32M);
            assert(sg_alloc_table(&dm->sgt, n255, GFP_KERNEL) == 0);
            for_each_sgtable_sg(&dm->sgt, sg, i) {
                u64 seg_pages = (i + 1 < n255) ? (N_32M / n255) : rem_pages;
                rem_pages -= seg_pages;
                sg_set_page(sg, &syn_pg, (unsigned int)(seg_pages << PAGE_SHIFT), 0);
            }
            assert(rem_pages == 0);

            g_budget_limit = 6;
            assert(nv_rs_rmapi_dma_try_pad_amdv1_sgt(dm, syn_ptrs, &bytes_nl7) == false);
            assert(dm->sg_pad_page == NULL && g_extra_charged == 0 && g_live_sg_chunks == 2);

            g_budget_limit = 7;
            g_peak_extra_charged = 0;
            assert(nv_rs_rmapi_dma_try_pad_amdv1_sgt(dm, syn_ptrs, &bytes_nl7) == true);
            assert(g_peak_extra_charged == 7 && g_extra_charged == 4 && g_live_sg_chunks == 3);
            nv_rs_rmapi_dma_drop_sgt_locked(dm, false);
            assert(g_extra_charged == 0);
            free(dm);
        }

        /* 12b. A fragmented allocation of 4 GiB less one page, which with the guard page just fits in one DMA segment
         *      boundary window: 4,096 two-page NL7 runs (32 MiB, the threshold) and 1,040,384 single
         *      pages. The table reserved with the record (nv_rs_rmapi_dma_sg_pages(count)) leaves out the link entries,
         *      33 pages here; the padding pays for them. */
        {
            const u64 n = (1ULL << 20) - 1;
            const unsigned int nl7_runs = 4096U;
            const unsigned int orig_nents = (unsigned int)n - nl7_runs;
            const u64 paid = nv_rs_rmapi_dma_map_pages(n) - nv_rs_rmapi_dma_array_pages(n);
            const u64 table = nv_rs_rmapi_dma_sg_table_pages((u64)orig_nents + 1ULL);
            const u64 peak = 2ULL + 2ULL * table - paid; /* the entry more does not start another chunk */
            u64 sum_bytes = 0;

            dm = calloc(1, sizeof(*dm));
            assert(dm != NULL);
            dm->dev = &dev_amd;
            dm->dir = DMA_BIDIRECTIONAL;
            dm->count = n;
            dm->charge = nv_rs_rmapi_dma_map_pages(n);
            assert(sg_alloc_table(&dm->sgt, orig_nents, GFP_KERNEL) == 0);
            for_each_sgtable_sg(&dm->sgt, sg, i) {
                sg_set_page(sg, &syn_pg, (i < nl7_runs ? 2U : 1U) * (unsigned int)PAGE_SIZE, 0);
                sum_bytes += sg->length;
            }
            assert(sum_bytes == (n << PAGE_SHIFT));

            /* A window one page smaller would be crossed: no guard page, and nothing is charged for trying. */
            g_budget_limit = 100000;
            g_seg_boundary -= PAGE_SIZE;
            g_alloc_page_calls = 0;
            assert(nv_rs_rmapi_dma_try_pad_amdv1_sgt(dm, syn_ptrs, &bytes_nl7) == false);
            assert(g_alloc_page_calls == 0 && dm->sg_pad_page == NULL && g_extra_charged == 0);
            g_seg_boundary += PAGE_SIZE;

            /* One page short of the peak refuses padding without allocating a guard page. */
            g_budget_limit = peak - 1;
            g_alloc_page_calls = 0;
            assert(nv_rs_rmapi_dma_try_pad_amdv1_sgt(dm, syn_ptrs, &bytes_nl7) == false);
            assert(g_alloc_page_calls == 0 && dm->sg_pad_page == NULL && g_extra_charged == 0);
            assert(g_live_sg_chunks == table && table == paid + 33);

            /* The exact peak admits it; the guard page and the 33 pages stay charged. */
            g_budget_limit = peak;
            g_peak_extra_charged = 0;
            assert(nv_rs_rmapi_dma_try_pad_amdv1_sgt(dm, syn_ptrs, &bytes_nl7) == true);
            assert(g_peak_extra_charged == peak && g_extra_charged == 34 && g_live_pad_pages == 1);
            assert(g_live_sg_chunks == table);
            nv_rs_rmapi_dma_drop_sgt_locked(dm, false);
            assert(dm->sg_pad_page == NULL && g_live_pad_pages == 0 && g_extra_charged == 0);
            free(dm);
            g_budget_limit = 100000;
        }
    }
#else
    (void)g_alloc_page_calls;
    (void)g_fail_alloc_page;
    (void)g_fail_dma_map_when_padded;
    (void)g_peak_extra_charged;
    (void)nv_rs_rmapi_total_pool_pages;
    (void)nv_rs_rmapi_total_max_pages;
    (void)nv_rs_rmapi_memory_max_pages;
    (void)nv_rs_alloc_reg_charge_extra;

    /* A mapping that leaves a page uncovered, of a table that was never padded, is dropped, not retried. */
    g_short_dma_maps = 1;
    g_dma_map_calls = 0;
    g_dma_unmap_calls = 0;
    dm = alloc_dm(&dev_amd, N_32M);
    assert(nv_rs_rmapi_dma_map_whole(dm, ptrs) == false);
    assert(g_dma_map_calls == 1 && g_dma_unmap_calls == 1);
    assert(dm->sg_mapped == false && all_encoded_clear(dm) && g_live_sg_tables == 0);
    free(dm);

    g_dma_map_calls = 0;
    dm = alloc_dm(&dev_amd, N_32M);
    dm->reserved = dm->charge;
    dm->alloc_token = 77;
    assert(nv_rs_rmapi_dma_map_whole(dm, ptrs) == true);
    assert(g_dma_map_calls == 1);
    assert(dm->sg_pad_page == NULL && g_extra_charged == 0);
    dma_unmap_sgtable(dm->dev, &dm->sgt, dm->dir, 0); /* by its caller, unlocked */
    nv_rs_rmapi_dma_map_free_unmapped(dm);
    assert(g_live_pad_pages == 0 && g_live_sg_tables == 0 && g_extra_charged == 0 &&
           g_returned_reserved == nv_rs_rmapi_dma_map_pages(N_32M));
#endif

    /* 13. What the lookups pay, and the ledger after every outcome. */
    for (u64 i = 0; i < 1024; i++) /* no two adjacent: the longest table for this many pages */
        backing[i].pfn = 0x100000ULL + 2 * i;
    check_lookups(&dev_vtd, ptrs, 1024, false);
    check_header_cost(&dev_vtd, ptrs);
    build_contig_pages(backing, ptrs, N_32M, 0x100002ULL);
#ifdef CONFIG_IOMMU_API
    check_lookups(&dev_amd, ptrs, N_32M, true);
#endif
    check_array_only_headroom(&dev_vtd, ptrs, N_32M);
    check_array_only_headroom(&dev_virtio, ptrs, N_32M);
    check_array_only_headroom(&dev_amd, ptrs, N_32M);
    check_refused_sync(&dev_vtd, ptrs, N_32M, false);
    check_gtt_map(&dev_vtd, ptrs, N_32M, false);
#ifdef CONFIG_IOMMU_API
    check_refused_sync(&dev_amd, ptrs, N_32M, true);
    check_gtt_map(&dev_amd, ptrs, N_32M, true);

    /* 14. The single-segment lookup and the remembered sync verdict with a guard page. */
    check_single_seg(&dev_amd, ptrs, N_32M);
    check_verdict_goes_with_table(&dev_amd, ptrs, N_32M);
    check_shortcut_length(&dev_amd, ptrs, N_32M);
#endif

    free(ptrs);
    free(backing);
    assert(g_live_pad_pages == 0 && g_live_sg_tables == 0 && g_extra_charged == 0);
    assert(g_live_dma_maps == 0);
    return 0;
}
"""


class TestRmapiAmdv1Nl7Guard(unittest.TestCase):
    def _run_c_harness(self, extra_cflags: list[str]) -> None:
        source = RMAPI_NODE_C.read_text(encoding="utf-8")
        fns = [
            "nv_rs_rmapi_dma_array_pages",
            "nv_rs_rmapi_dma_sg_pages",
            "nv_rs_rmapi_dma_map_pages",
            "nv_rs_rmapi_dma_free_sg_pad",
            "nv_rs_rmapi_dma_sg_lead_bytes",
            "nv_rs_dma_sg_walk_start",
            "nv_rs_dma_sg_walk_next",
            "nv_rs_rmapi_dma_map_free_unmapped",
        ]
        if "-DCONFIG_IOMMU_API=1" in extra_cflags:
            fns.extend([
                "nv_rs_dev_translating_domain",
                "nv_rs_dev_iommu_is_amd_vi",
                "nv_rs_dev_has_amdv1_8k_iommu",
                "nv_rs_sg_amdv1_nl7_bytes",
                "nv_rs_rmapi_dma_sg_table_pages",
                "nv_rs_rmapi_dma_sg_charge",
            ])
        fns.extend([
            "nv_rs_rmapi_dma_sg_uncharge",
            "nv_rs_rmapi_dma_try_pad_amdv1_sgt",
            "nv_rs_rmapi_dma_drop_sgt_locked",
            "nv_rs_rmapi_dma_span_base",
            "nv_rs_rmapi_dma_load_segments",
            "nv_rs_rmapi_dma_map_whole",
            "nv_rs_rmapi_dma_single_sg_base",
            "nv_rs_rmapi_dma_unmap_whole_discard",
            "nv_rs_dma_sync_range",
            "nv_rs_dev_dma_skip_sync_safe",
            "nv_rs_dma_mapped_addr_needs_sync",
            "nv_rs_dma_check_needs_sync",
            "nv_rs_dma_check_whole_sg_sync",
            "nv_rs_rmapi_dma_map_free_locked",
            "nv_rs_rmapi_dma_map_has_mappings",
            "nv_rs_rmapi_dma_map_unmap_hw",
            "nv_rs_rmapi_dma_map_unmap_pending_unlock",
            "nv_rs_rmapi_dma_copy_encoded",
            "nv_rs_rmapi_dma_fill_contiguous",
            "nv_rs_rmapi_dma_try_single_span",
            "nv_rs_rmapi_dma_read_mapped",
            "nv_rs_rmapi_os_page_dma",
            "nv_rs_rmapi_dma_admit_refusal",
            "nv_rs_rmapi_os_page_dma_batch_impl",
            "nv_rs_rmapi_os_page_dma_batch",
            "nv_rs_rmapi_os_dma_single_seg",
        ])
        gtt_fns = [
            "nv_rs_rmapi_has_pending_unmap_for_dev_locked",
            "nv_rs_rmapi_alloc_put",
            "nv_rs_rmapi_gtt_map_unlocked",
        ]
        def struct(name: str) -> str:
            match = re.search(rf"(?ms)^struct {name} \{{.*?^\}};", source)
            self.assertIsNotNone(match, name)
            return match.group(0)

        extracted = "\n\n".join([struct("nv_rs_dma_sg_walk"), *(extract_c_function(source, fn) for fn in fns),
                                 struct("nv_rs_rmapi_gtt_mapping"), "static LIST_HEAD(nv_rs_rmapi_gtt_mappings);",
                                 *(extract_c_function(source, fn) for fn in gtt_fns)])
        # the record's header size decides how many pages its addresses take: use the production declaration
        self.assertEqual(HARNESS_PREFIX.count("@DMA_MAP_STRUCT@"), 1)
        prefix = HARNESS_PREFIX.replace("@DMA_MAP_STRUCT@", struct("nv_rs_rmapi_dma_map"))
        full_src = "\n".join((prefix, extracted, HARNESS_MAIN))
        out_dir = ROOT / "target/pci-bridge"
        out_dir.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory() as tmp, tempfile.TemporaryDirectory(dir=out_dir) as work:
            src_path = Path(tmp) / "rmapi_amdv1_nl7_test.c"
            bin_path = Path(work) / "rmapi_amdv1_nl7_test"
            src_path.write_text(full_src, encoding="utf-8")
            compile_proc = subprocess.run(
                [*cc_cmd(), "-UNDEBUG", "-std=c11", "-Wall", "-Wextra", "-Werror", *extra_cflags, str(src_path), "-o", str(bin_path)],
                capture_output=True,
                text=True,
                check=False,
                timeout=60,
            )
            self.assertEqual(compile_proc.returncode, 0, compile_proc.stderr)
            run_proc = subprocess.run([str(bin_path)], capture_output=True, text=True, check=False, timeout=10)
            self.assertEqual(run_proc.returncode, 0, run_proc.stderr)

    def test_with_iommu_api(self) -> None:
        self._run_c_harness(["-DCONFIG_IOMMU_API=1"])

    def test_without_iommu_api(self) -> None:
        self._run_c_harness([])


if __name__ == "__main__":
    unittest.main()
