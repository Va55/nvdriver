"""Host C unit tests compiling unmodified kernel-open/nvidia/hmm_adapter.c.

Compiles hmm_adapter.c in both configurations:
1. Full HMM mirror + MMU notifier + device-private migration enabled, exercising
   VMA checks, interval notifier invalidation filtering and locking, CPU residency
   population, HMM range fault and DMA mapping, devmem pagemap pooling and 2 MiB
   root bitmap allocation, migration setup/commit/keep/release, migrate_to_ram CPU
   fault handling (including -ETIMEDOUT quarantine and dead-GPU zeroing), and
   devmem eviction.
2. Disabled (#else) stub configuration, verifying every fallback returns
   -EOPNOTSUPP or its safe default without warnings.
"""

from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
NVIDIA_DIR = ROOT / "kernel-open/nvidia"
HMM_C = NVIDIA_DIR / "hmm_adapter.c"
SUBPROCESS_TIMEOUT = 60


MOCK_TYPES_H = r"""
#ifndef _MOCK_LINUX_TYPES_H
#define _MOCK_LINUX_TYPES_H
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int32_t s32;
typedef int64_t s64;
typedef uint64_t dma_addr_t;
typedef uint64_t phys_addr_t;
typedef uint64_t resource_size_t;
typedef unsigned int gfp_t;
typedef unsigned int vm_fault_t;

#define GFP_KERNEL 0U
#define GFP_HIGHUSER_MOVABLE 0U

#define PAGE_SHIFT 12U
#define PAGE_SIZE (1UL << PAGE_SHIFT)
#define PAGE_MASK (~(PAGE_SIZE - 1UL))
#define PFN_PHYS(x) ((phys_addr_t)(x) << PAGE_SHIFT)

#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define IS_ALIGNED(x, a) (((x) & ((typeof(x))(a) - 1)) == 0)
#define min(a, b) ((a) < (b) ? (a) : (b))
#define min_t(type, a, b) ((type)(a) < (type)(b) ? (type)(a) : (type)(b))
#define READ_ONCE(x) (*(const volatile typeof(x) *)&(x))
#define WRITE_ONCE(x, v) (*(volatile typeof(x) *)&(x) = (v))

#define container_of(ptr, type, member) \
    ((type *)((char *)(ptr) - offsetof(type, member)))

#ifndef IS_ENABLED
#define __IS_ENABLED_1 1
#define __IS_ENABLED_0 0
#define __IS_ENABLED_CONCAT(x) __IS_ENABLED_##x
#define __IS_ENABLED_EXPAND(x) __IS_ENABLED_CONCAT(x)
#define IS_ENABLED(option) __IS_ENABLED_EXPAND(option)
#endif

struct list_head {
    struct list_head *next;
    struct list_head *prev;
};

#define LIST_HEAD_INIT(name) { &(name), &(name) }
#define LIST_HEAD(name) struct list_head name = LIST_HEAD_INIT(name)

static inline void INIT_LIST_HEAD(struct list_head *list)
{
    list->next = list;
    list->prev = list;
}

static inline bool list_empty(const struct list_head *head)
{
    return head->next == head;
}

static inline bool list_is_singular(const struct list_head *head)
{
    return !list_empty(head) && head->next == head->prev;
}

static inline void list_add_tail(struct list_head *entry, struct list_head *head)
{
    struct list_head *prev = head->prev;
    entry->next = head;
    entry->prev = prev;
    prev->next = entry;
    head->prev = entry;
}

static inline void list_del(struct list_head *entry)
{
    entry->prev->next = entry->next;
    entry->next->prev = entry->prev;
    entry->next = NULL;
    entry->prev = NULL;
}

static inline void list_del_init(struct list_head *entry)
{
    entry->prev->next = entry->next;
    entry->next->prev = entry->prev;
    INIT_LIST_HEAD(entry);
}

static inline void list_move_tail(struct list_head *entry, struct list_head *head)
{
    entry->prev->next = entry->next;
    entry->next->prev = entry->prev;
    list_add_tail(entry, head);
}

#define list_entry(ptr, type, member) container_of(ptr, type, member)
#define list_first_entry(ptr, type, member) list_entry((ptr)->next, type, member)
#define list_next_entry(pos, member) list_entry((pos)->member.next, typeof(*(pos)), member)

#define list_for_each_entry(pos, head, member) \
    for (pos = list_first_entry(head, typeof(*pos), member); \
         &pos->member != (head); \
         pos = list_next_entry(pos, member))

#define list_for_each_entry_safe(pos, n, head, member) \
    for (pos = list_first_entry(head, typeof(*pos), member), \
         n = list_next_entry(pos, member); \
         &pos->member != (head); \
         pos = n, n = list_next_entry(n, member))

#define MAX_ERRNO 4095
static inline bool IS_ERR(const void *ptr)
{
    return (uintptr_t)ptr >= (uintptr_t)-MAX_ERRNO;
}
static inline void *ERR_PTR(long error)
{
    return (void *)(intptr_t)error;
}
static inline long PTR_ERR(const void *ptr)
{
    return (long)(intptr_t)ptr;
}

#define WARN_ON(cond) ({ int __c = !!(cond); __c; })
#define pr_warn_ratelimited(...) ((void)0)

#endif
"""

MOCK_ERRNO_H = r"""
#ifndef _MOCK_LINUX_ERRNO_H
#define _MOCK_LINUX_ERRNO_H
#ifndef EIO
#define EIO 5
#endif
#ifndef ENOMEM
#define ENOMEM 12
#endif
#ifndef EFAULT
#define EFAULT 14
#endif
#ifndef EBUSY
#define EBUSY 16
#endif
#ifndef ENODEV
#define ENODEV 19
#endif
#ifndef EINVAL
#define EINVAL 22
#endif
#ifndef EOPNOTSUPP
#define EOPNOTSUPP 95
#endif
#ifndef ETIMEDOUT
#define ETIMEDOUT 110
#endif
#endif
"""

MOCK_BUILD_BUG_H = r"""
#ifndef _MOCK_LINUX_BUILD_BUG_H
#define _MOCK_LINUX_BUILD_BUG_H
#define static_assert(expr, ...) mock_static_assert(expr, ##__VA_ARGS__, #expr)
#define mock_static_assert(expr, msg, ...) _Static_assert(expr, msg)
#endif
"""

MOCK_MUTEX_H = r"""
#ifndef _MOCK_LINUX_MUTEX_H
#define _MOCK_LINUX_MUTEX_H
struct mutex {
    int locked;
};
#define DEFINE_MUTEX(name) struct mutex name = { 0 }
void mock_mutex_lock(struct mutex *m);
void mock_mutex_unlock(struct mutex *m);
static inline void mutex_lock(struct mutex *m) { mock_mutex_lock(m); }
static inline void mutex_unlock(struct mutex *m) { mock_mutex_unlock(m); }
#endif
"""

MOCK_SPINLOCK_H = r"""
#ifndef _MOCK_LINUX_SPINLOCK_H
#define _MOCK_LINUX_SPINLOCK_H
typedef struct {
    int locked;
} spinlock_t;
#define DEFINE_SPINLOCK(name) spinlock_t name = { 0 }
static inline void spin_lock_init(spinlock_t *l) { l->locked = 0; }
static inline void spin_lock(spinlock_t *l) { l->locked++; }
static inline void spin_unlock(spinlock_t *l) { l->locked--; }
#define spin_lock_irqsave(l, flags) do { (flags) = 0; (l)->locked++; } while (0)
#define spin_unlock_irqrestore(l, flags) do { (void)(flags); (l)->locked--; } while (0)
#endif
"""

MOCK_SLAB_H = r"""
#ifndef _MOCK_LINUX_SLAB_H
#define _MOCK_LINUX_SLAB_H
#include <linux/types.h>
void *mock_alloc(size_t size, int zero);
void mock_free(const void *p);
static inline void *kzalloc(size_t size, gfp_t gfp) { (void)gfp; return mock_alloc(size, 1); }
static inline void *kmalloc(size_t size, gfp_t gfp) { (void)gfp; return mock_alloc(size, 0); }
static inline void *kmalloc_array(size_t n, size_t size, gfp_t gfp) { (void)gfp; return mock_alloc(n * size, 0); }
static inline void *kvmalloc_array(size_t n, size_t size, gfp_t gfp) { (void)gfp; return mock_alloc(n * size, 0); }
static inline void kfree(const void *p) { mock_free(p); }
static inline void kvfree(const void *p) { mock_free(p); }
#endif
"""

MOCK_DEVICE_H = r"""
#ifndef _MOCK_LINUX_DEVICE_H
#define _MOCK_LINUX_DEVICE_H
struct device {
    int id;
    int refcount;
};
void put_device(struct device *dev);
#endif
"""

MOCK_DMA_MAPPING_H = r"""
#ifndef _MOCK_LINUX_DMA_MAPPING_H
#define _MOCK_LINUX_DMA_MAPPING_H
#include <linux/device.h>
#include <linux/types.h>
struct page;
enum dma_data_direction {
    DMA_BIDIRECTIONAL = 0,
};
dma_addr_t dma_map_page(struct device *dev, struct page *page, size_t offset, size_t size,
                        enum dma_data_direction dir);
int dma_mapping_error(struct device *dev, dma_addr_t dma_addr);
void dma_unmap_page(struct device *dev, dma_addr_t dma_addr, size_t size, enum dma_data_direction dir);
#endif
"""

MOCK_SCHED_H = r"""
#ifndef _MOCK_LINUX_SCHED_H
#define _MOCK_LINUX_SCHED_H
void cond_resched(void);
#endif
"""

MOCK_MM_H = r"""
#ifndef _MOCK_LINUX_MM_H
#define _MOCK_LINUX_MM_H
#include <linux/types.h>
#include <string.h>

#define VM_READ 0x00000001UL
#define VM_WRITE 0x00000002UL
#define VM_IO 0x00004000UL
#define VM_DONTEXPAND 0x00040000UL
#define VM_PFNMAP 0x00000400UL
#define VM_MIXEDMAP 0x10000000UL
#define VM_HUGETLB 0x00400000UL

#define FAULT_FLAG_WRITE 0x01U
#define FAULT_FLAG_REMOTE 0x80U
#define FOLL_WRITE 0x01U

#define VM_FAULT_OOM 0x0001U
#define VM_FAULT_SIGBUS 0x0002U
#define VM_FAULT_NOPAGE 0x0100U
#define VM_FAULT_ERROR (VM_FAULT_OOM | VM_FAULT_SIGBUS)

struct dev_pagemap;

struct page {
    unsigned long pfn;
    int refcount;
    int locked;
    bool is_zone_device;
    bool is_device_private;
    bool cleared;
    struct dev_pagemap *pgmap;
    void *zone_device_data;
};

struct folio {
    struct page page;
};

struct anon_vma {
    unsigned long num_children;
};

struct mm_struct {
    int mmap_lock;
    int mmap_write_locks;
};

struct vm_area_struct {
    unsigned long vm_start;
    unsigned long vm_end;
    unsigned long vm_flags;
    struct mm_struct *vm_mm;
    struct anon_vma *anon_vma;
    struct list_head anon_vma_chain;
    bool anonymous;
    bool dax;
    bool uffd_armed;
    bool uvm_managed;
};

struct vm_fault {
    struct vm_area_struct *vma;
    unsigned long address;
    struct page *page;
};

void mmap_write_lock(struct mm_struct *mm);
void mmap_write_unlock(struct mm_struct *mm);
int down_write_trylock(int *lock);
struct vm_area_struct *find_vma(struct mm_struct *mm, unsigned long addr);
struct vm_area_struct *find_vma_intersection(struct mm_struct *mm, unsigned long start, unsigned long end);
struct vm_area_struct *vma_lookup(struct mm_struct *mm, unsigned long addr);
vm_fault_t handle_mm_fault(struct vm_area_struct *vma, unsigned long address, unsigned int flags, void *regs);
int vm_fault_to_errno(vm_fault_t vm_fault, int foll_flags);
long get_user_pages_remote(struct mm_struct *mm, unsigned long start, unsigned long nr_pages,
                           unsigned int gup_flags, struct page **pages, int *locked);
struct page *alloc_page(gfp_t gfp);
void get_page(struct page *page);
void put_page(struct page *page);
void lock_page(struct page *page);
void unlock_page(struct page *page);
void clear_highpage(struct page *page);
unsigned long page_to_pfn(const struct page *page);
phys_addr_t page_to_phys(const struct page *page);
struct page *pfn_to_page(unsigned long pfn);
struct page *mock_zero_page(void);
#define ZERO_PAGE(vaddr) ((void)(vaddr), mock_zero_page())
bool is_zone_device_page(const struct page *page);
bool is_device_private_page(const struct page *page);
void zone_device_page_init(struct page *page);
bool vma_is_anonymous(struct vm_area_struct *vma);
bool vma_is_dax(const struct vm_area_struct *vma);
#endif
"""

MOCK_MMU_NOTIFIER_H = r"""
#ifndef _MOCK_LINUX_MMU_NOTIFIER_H
#define _MOCK_LINUX_MMU_NOTIFIER_H
#include <linux/mm.h>

enum mmu_notifier_event {
    MMU_NOTIFY_UNMAP = 0,
    MMU_NOTIFY_SOFT_DIRTY = 1,
    MMU_NOTIFY_RELEASE = 2,
    MMU_NOTIFY_MIGRATE = 3,
    MMU_NOTIFY_EXCLUSIVE = 4,
};

struct mmu_notifier_range {
    unsigned long start;
    unsigned long end;
    enum mmu_notifier_event event;
    const void *owner;
    bool blockable;
};

struct mmu_interval_notifier;
struct mmu_interval_notifier_ops {
    bool (*invalidate)(struct mmu_interval_notifier *mni, const struct mmu_notifier_range *range,
                       unsigned long cur_seq);
};

struct mmu_interval_notifier {
    struct mm_struct *mm;
    unsigned long start;
    unsigned long length;
    const struct mmu_interval_notifier_ops *ops;
    unsigned long invalidate_seq;
};

static inline bool mmu_notifier_range_blockable(const struct mmu_notifier_range *range)
{
    return range->blockable;
}

int __mmu_notifier_register(void *mn, struct mm_struct *mm);
int mmu_interval_notifier_insert(struct mmu_interval_notifier *mni, struct mm_struct *mm,
                                 unsigned long start, unsigned long length,
                                 const struct mmu_interval_notifier_ops *ops);
void mmu_interval_notifier_remove(struct mmu_interval_notifier *mni);
void mmu_interval_set_seq(struct mmu_interval_notifier *mni, unsigned long cur_seq);
unsigned long mmu_interval_read_begin(struct mmu_interval_notifier *mni);
bool mmu_interval_read_retry(struct mmu_interval_notifier *mni, unsigned long seq);
#endif
"""

MOCK_HMM_H = r"""
#ifndef _MOCK_LINUX_HMM_H
#define _MOCK_LINUX_HMM_H
#include <linux/mmu_notifier.h>

#define HMM_PFN_VALID (1ULL << 63)
#define HMM_PFN_WRITE (1ULL << 62)
#define HMM_PFN_REQ_FAULT (1UL << 0)
#define HMM_PFN_REQ_WRITE (1UL << 1)
#define HMM_PFN_MASK ((1ULL << 52) - 1ULL)

struct hmm_range {
    struct mmu_interval_notifier *notifier;
    unsigned long notifier_seq;
    unsigned long start;
    unsigned long end;
    unsigned long *hmm_pfns;
    unsigned long default_flags;
    unsigned long pfn_flags_mask;
    void *dev_private_owner;
};

int hmm_range_fault(struct hmm_range *range);
static inline struct page *hmm_pfn_to_page(unsigned long hmm_pfn)
{
    return pfn_to_page(hmm_pfn & HMM_PFN_MASK);
}
#endif
"""

MOCK_USERFAULTFD_K_H = r"""
#ifndef _MOCK_LINUX_USERFAULTFD_K_H
#define _MOCK_LINUX_USERFAULTFD_K_H
#include <linux/mm.h>
static inline bool userfaultfd_armed(struct vm_area_struct *vma)
{
    return vma->uffd_armed;
}
#endif
"""

MOCK_BITMAP_H = r"""
#ifndef _MOCK_LINUX_BITMAP_H
#define _MOCK_LINUX_BITMAP_H
#include <linux/types.h>
#define BITS_PER_LONG 64UL
#define BITS_TO_LONGS(nr) (((nr) + BITS_PER_LONG - 1UL) / BITS_PER_LONG)
#define DECLARE_BITMAP(name, bits) unsigned long name[BITS_TO_LONGS(bits)]

static inline unsigned long find_first_zero_bit(const unsigned long *addr, unsigned long size)
{
    for (unsigned long i = 0; i < size; i++) {
        if (!((addr[i / BITS_PER_LONG] >> (i % BITS_PER_LONG)) & 1UL))
            return i;
    }
    return size;
}

static inline unsigned long find_next_bit(const unsigned long *addr, unsigned long size, unsigned long offset)
{
    for (unsigned long i = offset; i < size; i++) {
        if ((addr[i / BITS_PER_LONG] >> (i % BITS_PER_LONG)) & 1UL)
            return i;
    }
    return size;
}

static inline void __set_bit(unsigned long nr, unsigned long *addr)
{
    addr[nr / BITS_PER_LONG] |= (1UL << (nr % BITS_PER_LONG));
}

static inline bool __test_and_clear_bit(unsigned long nr, unsigned long *addr)
{
    unsigned long mask = 1UL << (nr % BITS_PER_LONG);
    unsigned long *p = addr + (nr / BITS_PER_LONG);
    bool old = (*p & mask) != 0;
    *p &= ~mask;
    return old;
}

#define for_each_set_bit(bit, addr, size) \
    for ((bit) = find_next_bit((addr), (size), 0); \
         (bit) < (size); \
         (bit) = find_next_bit((addr), (size), (bit) + 1))
#endif
"""

MOCK_IOPORT_H = r"""
#ifndef _MOCK_LINUX_IOPORT_H
#define _MOCK_LINUX_IOPORT_H
#include <linux/types.h>

struct range {
    u64 start;
    u64 end;
};

static inline u64 range_len(const struct range *r)
{
    return r->end - r->start + 1ULL;
}

struct resource {
    resource_size_t start;
    resource_size_t end;
};

extern struct resource iomem_resource;
static inline resource_size_t resource_size(const struct resource *res)
{
    return res->end - res->start + 1ULL;
}
struct resource *request_free_mem_region(struct resource *base, unsigned long size, const char *name);
void release_mem_region(resource_size_t start, resource_size_t n);
#endif
"""

MOCK_MEMREMAP_H = r"""
#ifndef _MOCK_LINUX_MEMREMAP_H
#define _MOCK_LINUX_MEMREMAP_H
#include <linux/ioport.h>
#include <linux/mm.h>

#define NUMA_NO_NODE (-1)

enum memory_type {
    MEMORY_DEVICE_PRIVATE = 1,
};

struct dev_pagemap_ops {
    void (*page_free)(struct page *page);
    void (*folio_free)(struct folio *folio);
    vm_fault_t (*migrate_to_ram)(struct vm_fault *vmf);
};

struct dev_pagemap {
    enum memory_type type;
    struct range range;
    int nr_range;
    const struct dev_pagemap_ops *ops;
    void *owner;
};

void *memremap_pages(struct dev_pagemap *pgmap, int nid);
void memunmap_pages(struct dev_pagemap *pgmap);
#endif
"""

MOCK_MIGRATE_H = r"""
#ifndef _MOCK_LINUX_MIGRATE_H
#define _MOCK_LINUX_MIGRATE_H
#include <linux/mm.h>

#define MIGRATE_PFN_VALID (1UL << 0)
#define MIGRATE_PFN_MIGRATE (1UL << 1)
#define MIGRATE_PFN_SHIFT 6U

#define MIGRATE_VMA_SELECT_SYSTEM (1U << 0)
#define MIGRATE_VMA_SELECT_DEVICE_PRIVATE (1U << 1)
#define MIGRATE_VMA_SELECT_DEVICE_COHERENT (1U << 2)

struct migrate_vma {
    struct vm_area_struct *vma;
    unsigned long *dst;
    unsigned long *src;
    unsigned long start;
    unsigned long end;
    unsigned int flags;
    void *pgmap_owner;
    struct page *fault_page;
};

static inline unsigned long migrate_pfn(unsigned long pfn)
{
    return (pfn << MIGRATE_PFN_SHIFT) | MIGRATE_PFN_VALID;
}

static inline struct page *migrate_pfn_to_page(unsigned long mpfn)
{
    if (!(mpfn & MIGRATE_PFN_VALID))
        return NULL;
    return pfn_to_page(mpfn >> MIGRATE_PFN_SHIFT);
}

int migrate_vma_setup(struct migrate_vma *args);
void migrate_vma_pages(struct migrate_vma *args);
void migrate_vma_finalize(struct migrate_vma *args);
int migrate_device_range(unsigned long *src_pfns, unsigned long start, unsigned long npages);
void migrate_device_pages(unsigned long *src_pfns, unsigned long *dst_pfns, unsigned long npages);
void migrate_device_finalize(unsigned long *src_pfns, unsigned long *dst_pfns, unsigned long npages);
#endif
"""

MOCK_MODULE_H = r"""
#ifndef _MOCK_LINUX_MODULE_H
#define _MOCK_LINUX_MODULE_H
struct module {
    int refcount;
};
extern struct module mock_this_module;
#define THIS_MODULE (&mock_this_module)
void __module_get(struct module *m);
void module_put(struct module *m);
#endif
"""

MOCK_EMPTY_H = "/* mock header */\n"

HARNESS_FULL_C = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <linux/bitmap.h>
#include <linux/device.h>
#include <linux/dma-mapping.h>
#include <linux/errno.h>
#include <linux/hmm.h>
#include <linux/ioport.h>
#include <linux/memremap.h>
#include <linux/migrate.h>
#include <linux/mm.h>
#include <linux/mmu_notifier.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/sched.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/types.h>
#include <linux/userfaultfd_k.h>

#include "hmm_adapter.h"
#include "uvm_node.h"

void *nv_rs_uvm_dev_get(u32 gpu_id);
int nv_rs_rmapi_node_trylock(void);
void nv_rs_rmapi_node_unlock(void);

/* ---------------- Global mock state ---------------- */

struct resource iomem_resource = { 0, ~0ULL };
struct module mock_this_module = { 0 };

static int mock_live_allocs = 0;
static int mock_fail_alloc_at = -1;
static int mock_alloc_seq = 0;

void *mock_alloc(size_t size, int zero)
{
    mock_alloc_seq++;
    if (mock_fail_alloc_at > 0 && mock_alloc_seq == mock_fail_alloc_at)
        return NULL;
    void *p = zero ? calloc(1, size ? size : 1) : malloc(size ? size : 1);
    if (p)
        mock_live_allocs++;
    return p;
}

void mock_free(const void *p)
{
    if (!p)
        return;
    assert(mock_live_allocs > 0);
    mock_live_allocs--;
    free((void *)p);
}

static int mock_hmm_mutex_depth = 0;
void mock_mutex_lock(struct mutex *m)
{
    assert(m->locked == 0);
    m->locked = 1;
    mock_hmm_mutex_depth++;
}
void mock_mutex_unlock(struct mutex *m)
{
    assert(m->locked == 1);
    m->locked = 0;
    mock_hmm_mutex_depth--;
}

void cond_resched(void) {}

/* Page table pool for pfn_to_page / page_to_pfn */
#define MOCK_MAX_PAGES 2048
static struct page mock_pages[MOCK_MAX_PAGES];
static struct page mock_zero_pg;
static unsigned long mock_next_sys_pfn = 16;
static int mock_fail_alloc_page = 0;

static void mock_reset_pages(void)
{
    memset(mock_pages, 0, sizeof(mock_pages));
    for (unsigned long i = 0; i < MOCK_MAX_PAGES; i++)
        mock_pages[i].pfn = i;
    memset(&mock_zero_pg, 0, sizeof(mock_zero_pg));
    mock_zero_pg.pfn = 1;
    mock_zero_pg.refcount = 1;
    mock_next_sys_pfn = 16;
    mock_fail_alloc_page = 0;
}

struct page *mock_zero_page(void) { return &mock_zero_pg; }

struct page *pfn_to_page(unsigned long pfn)
{
    if (pfn == 1)
        return &mock_zero_pg;
    assert(pfn < MOCK_MAX_PAGES);
    return &mock_pages[pfn];
}

unsigned long page_to_pfn(const struct page *page) { return page->pfn; }
phys_addr_t page_to_phys(const struct page *page) { return PFN_PHYS(page->pfn); }
bool is_zone_device_page(const struct page *page) { return page->is_zone_device; }
bool is_device_private_page(const struct page *page) { return page->is_device_private; }
bool vma_is_anonymous(struct vm_area_struct *vma) { return vma->anonymous; }
bool vma_is_dax(const struct vm_area_struct *vma) { return vma->dax; }

void zone_device_page_init(struct page *page)
{
    page->refcount = 1;
    page->locked = 1;
}

struct page *alloc_page(gfp_t gfp)
{
    (void)gfp;
    if (mock_fail_alloc_page)
        return NULL;
    assert(mock_next_sys_pfn < 512);
    struct page *p = &mock_pages[mock_next_sys_pfn++];
    p->refcount = 1;
    p->locked = 0;
    p->cleared = false;
    p->is_zone_device = false;
    p->is_device_private = false;
    p->pgmap = NULL;
    p->zone_device_data = NULL;
    return p;
}

void get_page(struct page *page)
{
    assert(page != NULL);
    page->refcount++;
}

void put_page(struct page *page)
{
    assert(page != NULL);
    assert(page->refcount > 0);
    page->refcount--;
    if (page->refcount == 0 && page->is_zone_device && page->pgmap && page->pgmap->ops &&
        page->pgmap->ops->page_free) {
        page->pgmap->ops->page_free(page);
    }
}

void lock_page(struct page *page)
{
    assert(page->locked == 0);
    page->locked = 1;
}

void unlock_page(struct page *page)
{
    assert(page->locked == 1);
    page->locked = 0;
}

static int mock_clear_highpage_calls = 0;

void clear_highpage(struct page *page)
{
    page->cleared = true;
    mock_clear_highpage_calls++;
}

void __module_get(struct module *m) { m->refcount++; }
void module_put(struct module *m)
{
    assert(m->refcount > 0);
    m->refcount--;
}

/* ---------------- Device & DMA mocks ---------------- */

static struct device mock_dev = { .id = 7, .refcount = 1 };
static bool mock_dev_present = true;
static bool mock_dma_direct = true;
static bool mock_dma_fail = false;
static int mock_dma_map_calls = 0;
static int mock_dma_unmap_calls = 0;
static u64 mock_last_unmap_dma = 0;

void *nv_rs_uvm_dev_get(u32 gpu_id)
{
    (void)gpu_id;
    if (!mock_dev_present)
        return NULL;
    mock_dev.refcount++;
    return &mock_dev;
}

void put_device(struct device *dev)
{
    assert(dev == &mock_dev);
    assert(dev->refcount > 0);
    dev->refcount--;
}

bool nv_rs_uvm_dma_maps_directly(struct device *dev, u64 phys)
{
    (void)dev;
    (void)phys;
    return mock_dma_direct;
}

static int mock_active_dma_maps = 0;

dma_addr_t dma_map_page(struct device *dev, struct page *page, size_t offset, size_t size,
                        enum dma_data_direction dir)
{
    assert(dev == &mock_dev);
    assert(offset == 0 && size == PAGE_SIZE && dir == DMA_BIDIRECTIONAL);
    mock_dma_map_calls++;
    if (mock_dma_fail)
        return (dma_addr_t)~0ULL;
    mock_active_dma_maps++;
    return 0x10000000ULL + PFN_PHYS(page->pfn);
}

int dma_mapping_error(struct device *dev, dma_addr_t dma_addr)
{
    (void)dev;
    return dma_addr == (dma_addr_t)~0ULL;
}

void dma_unmap_page(struct device *dev, dma_addr_t dma_addr, size_t size, enum dma_data_direction dir)
{
    assert(dev == &mock_dev);
    assert(size == PAGE_SIZE && dir == DMA_BIDIRECTIONAL);
    assert(mock_active_dma_maps > 0);
    mock_active_dma_maps--;
    mock_dma_unmap_calls++;
    mock_last_unmap_dma = dma_addr;
}

/* ---------------- mm / VMA / fault / GUP mocks ---------------- */

#define MAX_MOCK_VMAS 8
static struct vm_area_struct mock_vmas[MAX_MOCK_VMAS];
static int mock_vma_count = 0;

void mmap_write_lock(struct mm_struct *mm)
{
    assert(mm->mmap_lock == 0);
    mm->mmap_lock = 1;
    mm->mmap_write_locks++;
}

void mmap_write_unlock(struct mm_struct *mm)
{
    assert(mm->mmap_lock == 1);
    mm->mmap_lock = 0;
}

int down_write_trylock(int *lock)
{
    if (*lock)
        return 0;
    *lock = 1;
    return 1;
}

struct vm_area_struct *find_vma(struct mm_struct *mm, unsigned long addr)
{
    (void)mm;
    struct vm_area_struct *best = NULL;
    for (int i = 0; i < mock_vma_count; i++) {
        if (mock_vmas[i].vm_end > addr) {
            if (!best || mock_vmas[i].vm_start < best->vm_start)
                best = &mock_vmas[i];
        }
    }
    return best;
}

struct vm_area_struct *find_vma_intersection(struct mm_struct *mm, unsigned long start, unsigned long end)
{
    struct vm_area_struct *vma = find_vma(mm, start);
    if (vma && end <= vma->vm_start)
        vma = NULL;
    return vma;
}

struct vm_area_struct *vma_lookup(struct mm_struct *mm, unsigned long addr)
{
    struct vm_area_struct *vma = find_vma(mm, addr);
    if (vma && addr < vma->vm_start)
        return NULL;
    return vma;
}

bool nv_rs_uvm_vma_is_managed(struct vm_area_struct *vma)
{
    return vma->uvm_managed;
}

static int mock_handle_fault_calls = 0;
static unsigned int mock_last_fault_flags = 0;
static vm_fault_t mock_handle_fault_ret = 0;

vm_fault_t handle_mm_fault(struct vm_area_struct *vma, unsigned long address, unsigned int flags, void *regs)
{
    (void)vma;
    (void)address;
    (void)regs;
    mock_handle_fault_calls++;
    mock_last_fault_flags = flags;
    return mock_handle_fault_ret;
}

int vm_fault_to_errno(vm_fault_t vm_fault, int foll_flags)
{
    (void)foll_flags;
    if (vm_fault & VM_FAULT_OOM)
        return -ENOMEM;
    return -EFAULT;
}

static int mock_gup_calls = 0;
static unsigned int mock_last_gup_flags = 0;
static long mock_gup_override = -999;

long get_user_pages_remote(struct mm_struct *mm, unsigned long start, unsigned long nr_pages,
                           unsigned int gup_flags, struct page **pages, int *locked)
{
    (void)mm;
    (void)start;
    (void)locked;
    mock_gup_calls++;
    mock_last_gup_flags = gup_flags;
    long n = (mock_gup_override != -999) ? mock_gup_override : (long)nr_pages;
    if (n < 0)
        return n;
    for (long i = 0; i < n; i++) {
        pages[i] = &mock_pages[10 + (unsigned long)i];
        pages[i]->refcount++;
    }
    return n;
}

/* ---------------- Notifier & HMM range fault mocks ---------------- */

static int mock_mmu_reg_ret = 0;
static int mock_mmu_reg_calls = 0;
static int mock_mni_insert_ret = 0;
static int mock_mni_remove_calls = 0;
static struct mmu_interval_notifier *mock_last_mni = NULL;
static unsigned long mock_read_begin_seq = 42;
static bool mock_read_retry_ret = false;
static int mock_hmm_fault_ret = 0;
static unsigned long mock_last_hmm_default_flags = 0;

int __mmu_notifier_register(void *mn, struct mm_struct *mm)
{
    assert(mn == NULL);
    assert(mm->mmap_lock == 1);
    mock_mmu_reg_calls++;
    return mock_mmu_reg_ret;
}

int mmu_interval_notifier_insert(struct mmu_interval_notifier *mni, struct mm_struct *mm,
                                 unsigned long start, unsigned long length,
                                 const struct mmu_interval_notifier_ops *ops)
{
    if (mock_mni_insert_ret)
        return mock_mni_insert_ret;
    mni->mm = mm;
    mni->start = start;
    mni->length = length;
    mni->ops = ops;
    mni->invalidate_seq = 0;
    mock_last_mni = mni;
    return 0;
}

void mmu_interval_notifier_remove(struct mmu_interval_notifier *mni)
{
    assert(mni != NULL);
    mock_mni_remove_calls++;
}

void mmu_interval_set_seq(struct mmu_interval_notifier *mni, unsigned long cur_seq)
{
    assert(mock_hmm_mutex_depth > 0);
    mni->invalidate_seq = cur_seq;
}

unsigned long mmu_interval_read_begin(struct mmu_interval_notifier *mni)
{
    (void)mni;
    return mock_read_begin_seq;
}

bool mmu_interval_read_retry(struct mmu_interval_notifier *mni, unsigned long seq)
{
    (void)mni;
    (void)seq;
    return mock_read_retry_ret;
}

int hmm_range_fault(struct hmm_range *range)
{
    mock_last_hmm_default_flags = range->default_flags;
    if (mock_hmm_fault_ret)
        return mock_hmm_fault_ret;
    unsigned long npages = (range->end - range->start) >> PAGE_SHIFT;
    for (unsigned long i = 0; i < npages; i++)
        range->hmm_pfns[i] = (20UL + i) | HMM_PFN_VALID | ((range->default_flags & HMM_PFN_REQ_WRITE) ? HMM_PFN_WRITE : 0);
    return 0;
}

static int mock_uvm_invalidate_calls = 0;
static u64 mock_uvm_invalidate_cookie = 0;
static u64 mock_uvm_invalidate_start = 0;
static u64 mock_uvm_invalidate_end = 0;

void nv_rs_uvm_hmm_invalidate(u64 cookie, u64 start, u64 end)
{
    /* Must be invoked while holding nv_rs_hmm_mutex. */
    assert(mock_hmm_mutex_depth > 0);
    mock_uvm_invalidate_calls++;
    mock_uvm_invalidate_cookie = cookie;
    mock_uvm_invalidate_start = start;
    mock_uvm_invalidate_end = end;
}

/* ---------------- Devmem / memremap / migrate mocks ---------------- */

static struct resource mock_res_pool[4];
static int mock_res_next = 0;
static int mock_active_mem_regions = 0;
static int mock_memremap_fail = 0;
static int mock_active_memremaps = 0;

struct resource *request_free_mem_region(struct resource *base, unsigned long size, const char *name)
{
    (void)base;
    (void)name;
    assert(mock_res_next < 4);
    /* Place device-private PFNs starting at PFN 512 so pfn_to_page fits inside mock_pages[2048]. */
    unsigned long start_pfn = 512UL + (unsigned long)mock_res_next * 512UL;
    struct resource *r = &mock_res_pool[mock_res_next++];
    r->start = PFN_PHYS(start_pfn);
    r->end = r->start + size - 1ULL;
    mock_active_mem_regions++;
    return r;
}

void release_mem_region(resource_size_t start, resource_size_t n)
{
    (void)start;
    (void)n;
    assert(mock_active_mem_regions > 0);
    mock_active_mem_regions--;
}

void *memremap_pages(struct dev_pagemap *pgmap, int nid)
{
    (void)nid;
    if (mock_memremap_fail)
        return ERR_PTR(-ENOMEM);
    unsigned long start_pfn = (unsigned long)(pgmap->range.start >> PAGE_SHIFT);
    unsigned long npages = (unsigned long)(range_len(&pgmap->range) >> PAGE_SHIFT);
    assert(start_pfn + npages <= MOCK_MAX_PAGES);
    for (unsigned long i = 0; i < npages; i++) {
        struct page *p = &mock_pages[start_pfn + i];
        p->is_zone_device = true;
        p->is_device_private = true;
        p->pgmap = pgmap;
    }
    mock_active_memremaps++;
    return (void *)0x12345678UL;
}

void memunmap_pages(struct dev_pagemap *pgmap)
{
    (void)pgmap;
    assert(mock_active_memremaps > 0);
    mock_active_memremaps--;
}

static int mock_rmapi_trylock_ret = 1;
static int mock_rmapi_lock_depth = 0;
int nv_rs_rmapi_node_trylock(void)
{
    if (!mock_rmapi_trylock_ret)
        return 0;
    mock_rmapi_lock_depth++;
    return 1;
}
void nv_rs_rmapi_node_unlock(void)
{
    assert(mock_rmapi_lock_depth > 0);
    mock_rmapi_lock_depth--;
}

static int mock_retire_calls = 0;
static bool mock_retire_results[4] = { true, true, true, true };
bool nv_rs_uvm_hmm_cpu_fault_retire(void *block, u64 address)
{
    (void)block;
    (void)address;
    assert(mock_hmm_mutex_depth > 0);
    int idx = mock_retire_calls++;
    return idx < 4 ? mock_retire_results[idx] : true;
}

static int mock_copy_calls = 0;
static int mock_copy_ret = 0;
static u64 mock_last_copy_dst = 0;
static u64 mock_last_copy_src = 0;
static bool mock_last_copy_dst_video = false;
static bool mock_last_copy_src_video = false;

int nv_rs_uvm_hmm_copy(u32 gpu_id, u64 dst, bool dst_video, u64 src, bool src_video, u64 size)
{
    (void)gpu_id;
    assert(size == PAGE_SIZE);
    assert(mock_rmapi_lock_depth > 0);
    mock_copy_calls++;
    mock_last_copy_dst = dst;
    mock_last_copy_src = src;
    mock_last_copy_dst_video = dst_video;
    mock_last_copy_src_video = src_video;
    return mock_copy_ret;
}

static int mock_migrate_setup_ret = 0;
static unsigned long mock_migrate_setup_src = 0;
static int mock_migrate_pages_calls = 0;
static int mock_migrate_finalize_calls = 0;
static bool mock_migrate_pages_drop_flag = false;

int migrate_vma_setup(struct migrate_vma *args)
{
    if (mock_migrate_setup_ret < 0)
        return mock_migrate_setup_ret;
    *args->src = mock_migrate_setup_src;
    return 0;
}

void migrate_vma_pages(struct migrate_vma *args)
{
    mock_migrate_pages_calls++;
    if (mock_migrate_pages_drop_flag)
        *args->src &= ~MIGRATE_PFN_MIGRATE;
}

void migrate_vma_finalize(struct migrate_vma *args)
{
    mock_migrate_finalize_calls++;
    if (*args->dst) {
        struct page *dp = migrate_pfn_to_page(*args->dst);
        if (dp && dp->locked)
            unlock_page(dp);
        if (dp && dp->refcount > 0 && !(*args->src & MIGRATE_PFN_MIGRATE))
            put_page(dp);
    }
    if ((*args->src & MIGRATE_PFN_MIGRATE) && *args->dst) {
        struct page *sp = migrate_pfn_to_page(*args->src);
        if (sp && sp->is_zone_device && sp->refcount > 0)
            put_page(sp);
    }
}

static int mock_migrate_dev_range_ret = 0;
static unsigned long mock_migrate_dev_src_flags = MIGRATE_PFN_MIGRATE;
static int mock_migrate_dev_pages_calls = 0;
static int mock_migrate_dev_finalize_calls = 0;

int migrate_device_range(unsigned long *src_pfns, unsigned long start, unsigned long npages)
{
    assert(npages == 1);
    if (mock_migrate_dev_range_ret)
        return mock_migrate_dev_range_ret;
    *src_pfns = migrate_pfn(start) | mock_migrate_dev_src_flags;
    return 0;
}

void migrate_device_pages(unsigned long *src_pfns, unsigned long *dst_pfns, unsigned long npages)
{
    (void)src_pfns;
    (void)dst_pfns;
    assert(npages == 1);
    mock_migrate_dev_pages_calls++;
}

void migrate_device_finalize(unsigned long *src_pfns, unsigned long *dst_pfns, unsigned long npages)
{
    assert(npages == 1);
    mock_migrate_dev_finalize_calls++;
    if (*dst_pfns) {
        struct page *dp = migrate_pfn_to_page(*dst_pfns);
        if (dp && dp->locked)
            unlock_page(dp);
    }
    if ((*src_pfns & MIGRATE_PFN_MIGRATE) && *dst_pfns) {
        struct page *sp = migrate_pfn_to_page(*src_pfns);
        if (sp && sp->refcount > 0)
            put_page(sp);
    }
}

/* ---------------- Test cases ---------------- */

static void test_vma_range_valid(void)
{
    struct mm_struct mm = { 0 };
    assert(!nv_rs_hmm_vma_range_valid(NULL, 0x1000, 0x1000));

    mock_vma_count = 2;
    mock_vmas[0] = (struct vm_area_struct){ .vm_start = 0x1000, .vm_end = 0x3000, .vm_mm = &mm };
    mock_vmas[1] = (struct vm_area_struct){ .vm_start = 0x3000, .vm_end = 0x5000, .vm_mm = &mm };

    assert(nv_rs_hmm_vma_range_valid(&mm, 0x1000, 0x2000));
    assert(nv_rs_hmm_vma_range_valid(&mm, 0x2000, 0x3000)); /* spans both contiguous VMAs */
    assert(!nv_rs_hmm_vma_range_valid(&mm, 0x0, 0x2000));   /* starts before first VMA */
    assert(!nv_rs_hmm_vma_range_valid(&mm, 0x4000, 0x2000)); /* extends past end */

    /* Introduce a 4 KiB hole between VMAs. */
    mock_vmas[1].vm_start = 0x4000;
    assert(!nv_rs_hmm_vma_range_valid(&mm, 0x2000, 0x3000));
}

static void test_register_mm(void)
{
    struct mm_struct mm = { 0 };
    assert(nv_rs_hmm_register_mm(NULL) == -EINVAL);
    assert(nv_rs_hmm_register_mm_try(NULL) == -EINVAL);

    mock_mmu_reg_calls = 0;
    mock_mmu_reg_ret = 0;
    assert(nv_rs_hmm_register_mm(&mm) == 0);
    assert(mock_mmu_reg_calls == 1);
    assert(mm.mmap_lock == 0);

    mm.mmap_lock = 1;
    assert(nv_rs_hmm_register_mm_try(&mm) == -EBUSY);
    assert(mock_mmu_reg_calls == 1);
    mm.mmap_lock = 0;
    mock_mmu_reg_ret = -ENOMEM;
    assert(nv_rs_hmm_register_mm_try(&mm) == -ENOMEM);
    assert(mock_mmu_reg_calls == 2);
    assert(mm.mmap_lock == 0);
    mock_mmu_reg_ret = 0;
}

static void test_notifier_and_invalidate(void)
{
    struct mm_struct mm = { 0 };
    struct nv_rs_hmm_notifier *n = NULL;

    assert(nv_rs_hmm_notifier_insert(NULL, 0x1000, 0x1000, 1, &n) == -EINVAL);
    assert(nv_rs_hmm_notifier_insert(&mm, 0x1000, 0, 1, &n) == -EINVAL);
    assert(nv_rs_hmm_notifier_insert(&mm, 0x1000, 0x1000, 1, NULL) == -EINVAL);

    mock_mni_insert_ret = -ENOMEM;
    assert(nv_rs_hmm_notifier_insert(&mm, 0x1000, 0x2000, 0xdeadbeefULL, &n) == -ENOMEM);
    assert(n == NULL);
    assert(mock_live_allocs == 0);

    mock_mni_insert_ret = 0;
    assert(nv_rs_hmm_notifier_insert(&mm, 0x1000, 0x2000, 0xdeadbeefULL, &n) == 0);
    assert(n != NULL && mock_last_mni != NULL && mock_last_mni->ops != NULL);

    /* SOFT_DIRTY and RELEASE: fast return true without seq update or UVM callback. */
    mock_uvm_invalidate_calls = 0;
    struct mmu_notifier_range r = {
        .start = 0x1000, .end = 0x2000, .event = MMU_NOTIFY_SOFT_DIRTY, .blockable = false,
    };
    assert(mock_last_mni->ops->invalidate(mock_last_mni, &r, 11) == true);
    assert(mock_last_mni->invalidate_seq == 0 && mock_uvm_invalidate_calls == 0);

    r.event = MMU_NOTIFY_RELEASE;
    assert(mock_last_mni->ops->invalidate(mock_last_mni, &r, 12) == true);
    assert(mock_last_mni->invalidate_seq == 0 && mock_uvm_invalidate_calls == 0);

    /* Self-owned MIGRATE/EXCLUSIVE advances seq under lock, skips UVM invalidate. */
    r.event = MMU_NOTIFY_MIGRATE;
    r.owner = nv_rs_hmm_devmem_owner_id();
    assert(mock_last_mni->ops->invalidate(mock_last_mni, &r, 13) == true);
    assert(mock_last_mni->invalidate_seq == 13 && mock_uvm_invalidate_calls == 0);

    r.event = MMU_NOTIFY_EXCLUSIVE;
    assert(mock_last_mni->ops->invalidate(mock_last_mni, &r, 14) == true);
    assert(mock_last_mni->invalidate_seq == 14 && mock_uvm_invalidate_calls == 0);

    /* Non-blockable foreign event returns false without updating seq or calling UVM. */
    r.event = MMU_NOTIFY_UNMAP;
    r.owner = NULL;
    r.blockable = false;
    assert(mock_last_mni->ops->invalidate(mock_last_mni, &r, 15) == false);
    assert(mock_last_mni->invalidate_seq == 14 && mock_uvm_invalidate_calls == 0);

    /* Blockable UNMAP advances seq and calls nv_rs_uvm_hmm_invalidate with exact cookie/range. */
    r.blockable = true;
    assert(mock_last_mni->ops->invalidate(mock_last_mni, &r, 16) == true);
    assert(mock_last_mni->invalidate_seq == 16);
    assert(mock_uvm_invalidate_calls == 1);
    assert(mock_uvm_invalidate_cookie == 0xdeadbeefULL);
    assert(mock_uvm_invalidate_start == 0x1000 && mock_uvm_invalidate_end == 0x2000);

    /* Foreign-owner MIGRATE still invalidates GPU PTEs. */
    int other_owner = 0;
    r.event = MMU_NOTIFY_MIGRATE;
    r.owner = &other_owner;
    assert(mock_last_mni->ops->invalidate(mock_last_mni, &r, 17) == true);
    assert(mock_last_mni->invalidate_seq == 17 && mock_uvm_invalidate_calls == 2);

    nv_rs_hmm_notifier_remove(NULL);
    mock_mni_remove_calls = 0;
    nv_rs_hmm_notifier_remove(n);
    assert(mock_mni_remove_calls == 1);
    assert(mock_live_allocs == 0);
}

static void test_vma_check_and_make_resident_cpu(void)
{
    struct mm_struct mm = { 0 };
    u64 vs = 0, ve = 0;
    bool writable = false, io_pfnmap = false;

    assert(nv_rs_hmm_vma_check(NULL, 0x1000, &vs, &ve, &writable, &io_pfnmap) == -EINVAL);

    mock_vma_count = 2;
    mock_vmas[0] = (struct vm_area_struct){
        .vm_start = 0x10000, .vm_end = 0x12000, .vm_flags = VM_READ | VM_WRITE, .vm_mm = &mm,
    };
    mock_vmas[1] = (struct vm_area_struct){
        .vm_start = 0x12000, .vm_end = 0x13000, .vm_flags = VM_READ | VM_PFNMAP, .vm_mm = &mm,
    };

    assert(nv_rs_hmm_vma_check(&mm, 0x10000, &vs, &ve, &writable, &io_pfnmap) == 0);
    assert(vs == 0x10000 && ve == 0x12000 && writable && !io_pfnmap);

    /* Reject userfaultfd, UVM-managed, and unreadable VMAs. */
    mock_vmas[0].uffd_armed = true;
    assert(nv_rs_hmm_vma_check(&mm, 0x10000, NULL, NULL, NULL, NULL) == -EFAULT);
    mock_vmas[0].uffd_armed = false;
    mock_vmas[0].uvm_managed = true;
    assert(nv_rs_hmm_vma_check(&mm, 0x10000, NULL, NULL, NULL, NULL) == -EFAULT);
    mock_vmas[0].uvm_managed = false;
    mock_vmas[0].vm_flags = VM_WRITE;
    assert(nv_rs_hmm_vma_check(&mm, 0x10000, NULL, NULL, NULL, NULL) == -EFAULT);
    mock_vmas[0].vm_flags = VM_READ | VM_WRITE;

    /* Eligible range does not fault pages. */
    mock_handle_fault_calls = 0;
    mock_gup_calls = 0;
    assert(nv_rs_hmm_vma_eligible_range(&mm, 0x10000, 0x3000) == 0);
    assert(mock_handle_fault_calls == 0 && mock_gup_calls == 0);

    /* make_resident_cpu: 2 pages in normal VMA (4 fault calls + 1 GUP) + 1 page in PFNMAP VMA (2 fault calls, no GUP). */
    mock_handle_fault_ret = 0;
    mock_gup_override = -999;
    assert(nv_rs_hmm_make_resident_cpu(&mm, 0x10000, 0x3000) == 0);
    assert(mock_handle_fault_calls == 6);
    assert(mock_last_fault_flags == (FAULT_FLAG_REMOTE | FAULT_FLAG_WRITE));
    assert(mock_gup_calls == 1);
    assert(mock_last_gup_flags == FOLL_WRITE);
    assert(mock_pages[10].refcount == 0 && mock_pages[11].refcount == 0);

    /* Short GUP must put_page all returned pages and return -ENOMEM. */
    mock_gup_override = 1;
    assert(nv_rs_hmm_make_resident_cpu(&mm, 0x10000, 0x2000) == -ENOMEM);
    assert(mock_pages[10].refcount == 0);
    mock_gup_override = -999;

    /* Fault OOM propagates -ENOMEM. */
    mock_handle_fault_ret = VM_FAULT_OOM;
    assert(nv_rs_hmm_make_resident_cpu(&mm, 0x10000, 0x1000) == -ENOMEM);
    mock_handle_fault_ret = 0;
}

static void test_range_fault_pfn_and_dma(void)
{
    struct mm_struct mm = { 0 };
    struct nv_rs_hmm_notifier *n = NULL;
    u64 pfns[2] = { 0, 0 };
    unsigned long seq = 999;

    assert(nv_rs_hmm_notifier_insert(&mm, 0x1000, 0x2000, 1, &n) == 0);
    assert(nv_rs_hmm_range_fault(NULL, 0x1000, 1, false, pfns, &seq) == -EINVAL);
    assert(nv_rs_hmm_range_fault(n, 0x1001, 1, false, pfns, &seq) == -EINVAL);
    assert(nv_rs_hmm_range_fault(n, 0x1000, 0, false, pfns, &seq) == -EINVAL);

    mock_hmm_fault_ret = -EBUSY;
    assert(nv_rs_hmm_range_fault(n, 0x1000, 2, true, pfns, &seq) == -EBUSY);
    assert(seq == 999);

    mock_hmm_fault_ret = 0;
    mock_read_begin_seq = 77;
    assert(nv_rs_hmm_range_fault(n, 0x1000, 2, true, pfns, &seq) == 0);
    assert(seq == 77);
    assert(mock_last_hmm_default_flags == (HMM_PFN_REQ_FAULT | HMM_PFN_REQ_WRITE));
    assert(nv_rs_hmm_pfn_writable(pfns[0]));
    assert(!nv_rs_hmm_pfn_writable(20ULL));

    assert(nv_rs_hmm_read_retry(NULL, 77) == true);
    mock_read_retry_ret = false;
    assert(nv_rs_hmm_read_retry(n, 77) == false);
    mock_read_retry_ret = true;
    assert(nv_rs_hmm_read_retry(n, 77) == true);

    nv_rs_hmm_pfn_get(20ULL); /* invalid: no-op */
    assert(mock_pages[20].refcount == 0);
    nv_rs_hmm_pfn_get(pfns[0]);
    assert(mock_pages[20].refcount == 1);
    nv_rs_hmm_pfn_put(pfns[0]);
    assert(mock_pages[20].refcount == 0);

    /* DMA map error paths must release device reference cleanly. */
    void *dev_out = (void *)0x1;
    assert(nv_rs_hmm_dma_map(0, pfns[0], NULL) == 0);
    assert(nv_rs_hmm_dma_map(0, 20ULL, &dev_out) == 0);

    int refs_before = mock_dev.refcount;
    mock_dma_direct = false;
    assert(nv_rs_hmm_dma_map(0, pfns[0], &dev_out) == 0);
    assert(dev_out == NULL && mock_dev.refcount == refs_before);

    mock_dma_direct = true;
    mock_dma_fail = true;
    assert(nv_rs_hmm_dma_map(0, pfns[0], &dev_out) == 0);
    assert(dev_out == NULL && mock_dev.refcount == refs_before);

    mock_dma_fail = false;
    u64 dma = nv_rs_hmm_dma_map(0, pfns[0], &dev_out);
    assert(dma == 0x10000000ULL + PFN_PHYS(20) && dev_out == &mock_dev);
    assert(mock_dev.refcount == refs_before + 1);
    nv_rs_hmm_dma_unmap(NULL, dma); /* no-op */
    nv_rs_hmm_dma_unmap(dev_out, dma);
    assert(mock_dev.refcount == refs_before);

    nv_rs_hmm_notifier_remove(n);
    assert(mock_live_allocs == 0);
}

static void test_devmem_roots_and_reuse(void)
{
    struct nv_rs_hmm_devmem *dm = NULL, *dm2 = NULL;
    const u64 sz = 4ULL << 20; /* 4 MiB = 2 roots */

    assert(nv_rs_hmm_devmem_get(0, 0, &dm) == -EINVAL);
    assert(nv_rs_hmm_devmem_get(0, 4097, &dm) == -EINVAL);
    assert(nv_rs_hmm_devmem_get(0, sz, NULL) == -EINVAL);

    /* memremap_pages failure cleans up mem_region and allocation. */
    mock_memremap_fail = 1;
    assert(nv_rs_hmm_devmem_get(0, sz, &dm) == -ENOMEM);
    assert(mock_active_mem_regions == 0 && mock_active_memremaps == 0 && mock_live_allocs == 0);
    mock_memremap_fail = 0;

    assert(nv_rs_hmm_devmem_get(1, sz, &dm) == 0);
    assert(dm != NULL && !nv_rs_hmm_devmem_dead(dm) && !nv_rs_hmm_devmem_has_roots(dm));

    struct nv_rs_hmm_root *root = nv_rs_hmm_root_alloc();
    assert(root != NULL);
    /* Alignment and bounds validation on add_root. */
    assert(nv_rs_hmm_devmem_add_root(dm, root, 0x1000, 99) == -EINVAL);
    assert(nv_rs_hmm_devmem_add_root(dm, root, sz, 99) == -EINVAL);
    assert(nv_rs_hmm_devmem_add_root(dm, root, 2ULL << 20, 42) == 0);
    assert(nv_rs_hmm_devmem_has_roots(dm));

    u64 off0 = 0, off1 = 0;
    assert(nv_rs_hmm_devmem_alloc_page(dm, &off0) == 0);
    assert(nv_rs_hmm_devmem_alloc_page(dm, &off1) == 0);
    assert(off0 == (2ULL << 20) && off1 == (2ULL << 20) + PAGE_SIZE);

    u64 taken_off = 0;
    u32 taken_handle = 0;
    assert(!nv_rs_hmm_devmem_take_empty_root(dm, &taken_off, &taken_handle));

    /* Double-free and out-of-range free must be ignored safely. */
    nv_rs_hmm_devmem_free_page(dm, 0);
    nv_rs_hmm_devmem_free_page(dm, off0);
    nv_rs_hmm_devmem_free_page(dm, off0);
    assert(!nv_rs_hmm_devmem_take_empty_root(dm, &taken_off, &taken_handle));
    nv_rs_hmm_devmem_free_page(dm, off1);

    assert(nv_rs_hmm_devmem_take_empty_root(dm, &taken_off, &taken_handle));
    assert(taken_off == (2ULL << 20) && taken_handle == 42);
    assert(!nv_rs_hmm_devmem_has_roots(dm));

    /* Mark dead, put back in unused pool, then reuse: dead resets to false! */
    nv_rs_hmm_devmem_set_dead(dm);
    assert(nv_rs_hmm_devmem_dead(dm));
    nv_rs_hmm_devmem_put(dm);
    assert(nv_rs_hmm_devmem_get(2, sz, &dm2) == 0);
    assert(dm2 == dm && !nv_rs_hmm_devmem_dead(dm2));

    nv_rs_hmm_devmem_put(dm2);
    nv_rs_hmm_devmem_exit();
    assert(mock_active_mem_regions == 0 && mock_active_memremaps == 0 && mock_live_allocs == 0);
}

static void test_must_use_sysmem(void)
{
    struct mm_struct mm = { 0 };
    struct anon_vma av = { .num_children = 1 };
    struct list_head node1, node2;

    mock_vma_count = 1;
    mock_vmas[0] = (struct vm_area_struct){
        .vm_start = 0x20000, .vm_end = 0x22000, .vm_flags = VM_READ | VM_WRITE,
        .vm_mm = &mm, .anon_vma = &av, .anonymous = true,
    };
    INIT_LIST_HEAD(&mock_vmas[0].anon_vma_chain);
    list_add_tail(&node1, &mock_vmas[0].anon_vma_chain);

    /* Clean private anon VMA can migrate to GPU. */
    assert(!nv_rs_hmm_must_use_sysmem(&mm, 0x20000));
    /* Missing VMA -> sysmem. */
    assert(nv_rs_hmm_must_use_sysmem(&mm, 0x10000));
    /* Parent with forked child -> sysmem. */
    av.num_children = 2;
    assert(nv_rs_hmm_must_use_sysmem(&mm, 0x20000));
    av.num_children = 1;
    /* Child with multiple anon_vma_chain entries -> sysmem. */
    list_add_tail(&node2, &mock_vmas[0].anon_vma_chain);
    assert(nv_rs_hmm_must_use_sysmem(&mm, 0x20000));
    list_del(&node2);
    /* File-backed / special / DAX -> sysmem. */
    mock_vmas[0].anonymous = false;
    assert(nv_rs_hmm_must_use_sysmem(&mm, 0x20000));
    mock_vmas[0].anonymous = true;
    mock_vmas[0].vm_flags |= VM_HUGETLB;
    assert(nv_rs_hmm_must_use_sysmem(&mm, 0x20000));
    mock_vmas[0].vm_flags = VM_READ | VM_WRITE;
    mock_vmas[0].dax = true;
    assert(nv_rs_hmm_must_use_sysmem(&mm, 0x20000));
}

static void test_migration_and_kept_release(void)
{
    struct mm_struct mm = { 0 };
    struct nv_rs_hmm_devmem *dm = NULL;
    struct nv_rs_hmm_root *root = NULL;
    struct nv_rs_hmm_migration *m = NULL;
    int block_a = 1, block_b = 2;

    mock_res_next = 0;
    assert(nv_rs_hmm_devmem_get(5, 2ULL << 20, &dm) == 0);
    root = nv_rs_hmm_root_alloc();
    assert(nv_rs_hmm_devmem_add_root(dm, root, 0, 100) == 0);

    mock_vma_count = 1;
    mock_vmas[0] = (struct vm_area_struct){
        .vm_start = 0x40000, .vm_end = 0x42000, .vm_flags = VM_READ | VM_WRITE, .vm_mm = &mm,
    };

    m = nv_rs_hmm_migration_alloc();
    assert(m != NULL);

    /* Missing VMA -> -EFAULT. */
    assert(nv_rs_hmm_migrate_setup(m, dm, &mm, 0x10000, &block_a) == -EFAULT);

    /* Empty anon page -> COPY, src_dma maps ZERO_PAGE(0). */
    mock_migrate_setup_ret = 0;
    mock_migrate_setup_src = MIGRATE_PFN_MIGRATE;
    assert(nv_rs_hmm_migrate_setup(m, dm, &mm, 0x40000, &block_a) == NV_RS_HMM_MIGRATE_COPY);
    void *dev = NULL;
    u64 dma = nv_rs_hmm_migrate_src_dma(m, 5, &dev);
    assert(dma == 0x10000000ULL + PFN_PHYS(1) && dev == &mock_dev);
    nv_rs_hmm_dma_unmap(dev, dma);

    /* Allocate dst page, set up dst, then drop_dst -> returns page to root and drops module pin. */
    u64 off = 0;
    assert(nv_rs_hmm_devmem_alloc_page(dm, &off) == 0);
    nv_rs_hmm_migrate_dst(m, dm, off);
    assert(mock_this_module.refcount == 1);
    nv_rs_hmm_migrate_drop_dst(m);
    assert(mock_this_module.refcount == 0);
    nv_rs_hmm_migrate_finalize(m);

    /* Enabled nv_rs_hmm_migrate_commit: cleared MIGRATE_PFN_MIGRATE returns false and frees dst page. */
    assert(nv_rs_hmm_devmem_alloc_page(dm, &off) == 0);
    mock_migrate_setup_src = MIGRATE_PFN_MIGRATE;
    assert(nv_rs_hmm_migrate_setup(m, dm, &mm, 0x40000, &block_a) == NV_RS_HMM_MIGRATE_COPY);
    nv_rs_hmm_migrate_dst(m, dm, off);
    assert(mock_this_module.refcount == 1);
    mock_migrate_pages_calls = 0;
    mock_migrate_finalize_calls = 0;
    mock_migrate_pages_drop_flag = true;
    assert(!nv_rs_hmm_migrate_commit(m));
    assert(mock_migrate_pages_calls == 1);
    nv_rs_hmm_migrate_finalize(m);
    mock_migrate_pages_drop_flag = false;
    assert(mock_migrate_finalize_calls == 1 && mock_this_module.refcount == 0);
    assert(pfn_to_page(nv_rs_hmm_devmem_pfn(dm, off))->refcount == 0);

    /* Enabled nv_rs_hmm_migrate_commit: preserved MIGRATE_PFN_MIGRATE returns true and commits dst page. */
    assert(nv_rs_hmm_devmem_alloc_page(dm, &off) == 0);
    mock_migrate_setup_src = MIGRATE_PFN_MIGRATE;
    assert(nv_rs_hmm_migrate_setup(m, dm, &mm, 0x40000, &block_a) == NV_RS_HMM_MIGRATE_COPY);
    nv_rs_hmm_migrate_dst(m, dm, off);
    assert(mock_this_module.refcount == 1);
    mock_migrate_pages_calls = 0;
    mock_migrate_finalize_calls = 0;
    assert(nv_rs_hmm_migrate_commit(m));
    assert(mock_migrate_pages_calls == 1);
    nv_rs_hmm_migrate_finalize(m);
    assert(mock_migrate_finalize_calls == 1 && mock_this_module.refcount == 1);
    struct page *committed_dp = pfn_to_page(nv_rs_hmm_devmem_pfn(dm, off));
    assert(committed_dp->refcount == 1 && !committed_dp->locked);
    put_page(committed_dp);
    assert(committed_dp->refcount == 0 && mock_this_module.refcount == 0);

    /* Re-allocate dst page, simulate -ETIMEDOUT keep on system page + dst page, release on gpu_id=5. */
    assert(nv_rs_hmm_devmem_alloc_page(dm, &off) == 0);
    struct page *sp = &mock_pages[30];
    sp->refcount = 1;
    mock_migrate_setup_src = migrate_pfn(sp->pfn) | MIGRATE_PFN_MIGRATE;
    assert(nv_rs_hmm_migrate_setup(m, dm, &mm, 0x40000, &block_a) == NV_RS_HMM_MIGRATE_COPY);
    assert(nv_rs_hmm_migrate_reserve_keep(m));
    dma = nv_rs_hmm_migrate_src_dma(m, 5, &dev);
    assert(dma != 0 && mock_active_dma_maps == 1);
    nv_rs_hmm_migrate_dst(m, dm, off);
    nv_rs_hmm_devmem_set_block(dm, off, &block_a);
    nv_rs_hmm_migrate_keep(m, 5, dev, dma);
    nv_rs_hmm_migrate_drop_dst(m);
    nv_rs_hmm_migrate_finalize(m);
    /* Page and its DMA mapping stay live (extra refcount + module pin). */
    assert(mock_active_dma_maps == 1 && sp->refcount == 2 && mock_this_module.refcount == 1);

    /* Releasing a different GPU ID must NOT release GPU 5's kept pages or DMA mapping. */
    nv_rs_hmm_kept_release(99);
    assert(mock_active_dma_maps == 1 && sp->refcount == 2 && mock_this_module.refcount == 1);

    /* Releasing GPU 5 unmaps DMA, drops both refs, frees devmem page & module pin. */
    mock_dma_unmap_calls = 0;
    nv_rs_hmm_kept_release(5);
    assert(mock_active_dma_maps == 0 && mock_dma_unmap_calls == 1 && sp->refcount == 1 && mock_this_module.refcount == 0);

    /* Same-devmem page belonging to block_a returns SAME; belonging to block_b returns NONE. */
    u64 pfn_dev = nv_rs_hmm_devmem_pfn(dm, 0);
    nv_rs_hmm_devmem_set_block(dm, 0, &block_a);
    mock_migrate_setup_src = migrate_pfn(pfn_dev) | MIGRATE_PFN_MIGRATE;
    assert(nv_rs_hmm_migrate_setup(m, dm, &mm, 0x40000, &block_a) == NV_RS_HMM_MIGRATE_SAME);
    assert(nv_rs_hmm_migrate_same_offset(m, dm) == 0);
    nv_rs_hmm_migrate_finalize(m);

    assert(nv_rs_hmm_migrate_setup(m, dm, &mm, 0x40000, &block_b) == NV_RS_HMM_MIGRATE_NONE);
    nv_rs_hmm_migrate_finalize(m);

    /* Unlink matching block clears zone_device_data, wrong block leaves it alone. */
    u64 hpfn = nv_rs_hmm_devmem_hmm_pfn(dm, 0);
    nv_rs_hmm_pfn_unlink(hpfn, &block_b);
    assert(pfn_to_page(pfn_dev)->zone_device_data == &block_a);
    nv_rs_hmm_pfn_unlink(hpfn, &block_a);
    assert(pfn_to_page(pfn_dev)->zone_device_data == NULL);

    nv_rs_hmm_migration_free(m);
    u64 roff = 0;
    u32 rhandle = 0;
    assert(nv_rs_hmm_devmem_take_empty_root(dm, &roff, &rhandle));
    nv_rs_hmm_devmem_put(dm);
    nv_rs_hmm_devmem_exit();
    assert(mock_live_allocs == 0 && mock_active_dma_maps == 0);
}

static bool evict_only_block(void *b, u64 hpfn, void *ctx)
{
    (void)hpfn;
    return b == ctx;
}

static bool evict_match_all(void *b, u64 hpfn, void *ctx)
{
    (void)b;
    (void)hpfn;
    (void)ctx;
    return true;
}

static void test_migrate_to_ram_and_evict(void)
{
    struct mm_struct mm = { 0 };
    struct nv_rs_hmm_devmem *dm = NULL;
    struct nv_rs_hmm_root *root = NULL;
    int block = 1;

    mock_res_next = 0;
    assert(nv_rs_hmm_devmem_get(7, 2ULL << 20, &dm) == 0);
    root = nv_rs_hmm_root_alloc();
    assert(nv_rs_hmm_devmem_add_root(dm, root, 0, 77) == 0);

    u64 off = 0;
    assert(nv_rs_hmm_devmem_alloc_page(dm, &off) == 0);
    u64 dev_pfn = nv_rs_hmm_devmem_pfn(dm, off);
    struct page *dev_pg = pfn_to_page(dev_pfn);
    dev_pg->refcount = 1;
    dev_pg->zone_device_data = &block;
    __module_get(THIS_MODULE);

    struct vm_area_struct vma = {
        .vm_start = 0x50000, .vm_end = 0x51000, .vm_flags = VM_READ | VM_WRITE, .vm_mm = &mm,
    };
    struct vm_fault vmf = { .vma = &vma, .address = 0x50000, .page = dev_pg };
    const struct dev_pagemap_ops *ops = dev_pg->pgmap->ops;
    assert(ops && ops->migrate_to_ram);

    /* 1. Retire fails before setup -> VM_FAULT_NOPAGE. */
    mock_retire_calls = 0;
    mock_retire_results[0] = false;
    assert(ops->migrate_to_ram(&vmf) == VM_FAULT_NOPAGE);
    assert(mock_retire_calls == 1 && mock_active_dma_maps == 0);

    /* 2. RM API trylock busy -> VM_FAULT_NOPAGE, DMA unmapped and dpage freed. */
    mock_retire_calls = 0;
    mock_retire_results[0] = true;
    mock_retire_results[1] = true;
    mock_migrate_setup_ret = 0;
    mock_migrate_setup_src = migrate_pfn(dev_pfn) | MIGRATE_PFN_MIGRATE;
    mock_rmapi_trylock_ret = 0;
    mock_dma_unmap_calls = 0;
    assert(ops->migrate_to_ram(&vmf) == VM_FAULT_NOPAGE);
    assert(mock_dma_unmap_calls == 1 && mock_active_dma_maps == 0);
    mock_rmapi_trylock_ret = 1;

    /* 3. Copy returns -ETIMEDOUT -> VM_FAULT_SIGBUS, both dpage, dev_pg, and DMA mapping kept. */
    mock_retire_calls = 0;
    mock_copy_calls = 0;
    mock_copy_ret = -ETIMEDOUT;
    assert(ops->migrate_to_ram(&vmf) == VM_FAULT_SIGBUS);
    assert(mock_copy_calls == 1);
    assert(dev_pg->refcount == 2 && mock_active_dma_maps == 1); /* original + kept_src + active DMA */

    /* 4. Subsequent fault when page is already kept and not isolated -> VM_FAULT_SIGBUS. */
    mock_retire_calls = 0;
    mock_migrate_setup_src = 0;
    assert(ops->migrate_to_ram(&vmf) == VM_FAULT_SIGBUS);
    assert(mock_active_dma_maps == 1);

    /* Release kept records for GPU 7: unmaps DMA and drops kept page ref. */
    nv_rs_hmm_kept_release(7);
    assert(dev_pg->refcount == 1 && mock_active_dma_maps == 0);

    /* 5. Happy path migrate_to_ram: retires twice, copies VRAM->sysmem, migrates, frees dev_pg. */
    mock_retire_calls = 0;
    mock_copy_calls = 0;
    mock_copy_ret = 0;
    mock_migrate_setup_src = migrate_pfn(dev_pfn) | MIGRATE_PFN_MIGRATE;
    mock_migrate_pages_calls = 0;
    assert(ops->migrate_to_ram(&vmf) == 0);
    assert(mock_retire_calls == 2 && mock_copy_calls == 1 && mock_migrate_pages_calls == 1);
    assert(!mock_last_copy_dst_video && mock_last_copy_src_video && mock_last_copy_src == off);
    assert(dev_pg->refcount == 0 && mock_this_module.refcount == 0 && mock_active_dma_maps == 0);

    /* 6. Devmem evict: allocate two pages; evict only matching block; test dead-GPU zeroing. */
    u64 off_a = 0, off_b = 0;
    assert(nv_rs_hmm_devmem_alloc_page(dm, &off_a) == 0);
    assert(nv_rs_hmm_devmem_alloc_page(dm, &off_b) == 0);
    struct page *pg_a = pfn_to_page(nv_rs_hmm_devmem_pfn(dm, off_a));
    struct page *pg_b = pfn_to_page(nv_rs_hmm_devmem_pfn(dm, off_b));
    pg_a->refcount = 1;
    pg_a->zone_device_data = &block;
    pg_b->refcount = 1;
    pg_b->zone_device_data = NULL;
    __module_get(THIS_MODULE);
    __module_get(THIS_MODULE);

    mock_copy_calls = 0;
    mock_migrate_dev_range_ret = 0;
    mock_migrate_dev_src_flags = MIGRATE_PFN_MIGRATE;
    /* Predicate matches only &block (pg_a). */
    assert(nv_rs_hmm_devmem_evict(dm, evict_only_block, &block, false) == 0);
    assert(mock_copy_calls == 1 && pg_a->refcount == 0 && pg_b->refcount == 1 && mock_active_dma_maps == 0);

    /* -ETIMEDOUT during eviction keeps both pages and DMA mapping until kept_release. */
    mock_copy_calls = 0;
    mock_copy_ret = -ETIMEDOUT;
    assert(nv_rs_hmm_devmem_evict(dm, evict_match_all, NULL, false) == 1);
    assert(mock_copy_calls == 1 && pg_b->refcount == 2 && mock_active_dma_maps == 1);
    nv_rs_hmm_kept_release(7);
    assert(pg_b->refcount == 1 && mock_active_dma_maps == 0);
    mock_copy_ret = 0;

    /* Dead GPU eviction skips copy/clear and leaves pg_b until its mapping goes. */
    nv_rs_hmm_devmem_set_dead(dm);
    mock_copy_calls = 0;
    mock_clear_highpage_calls = 0;
    assert(nv_rs_hmm_devmem_evict(dm, evict_match_all, NULL, true) == 0);
    assert(mock_copy_calls == 0 && mock_clear_highpage_calls == 0 && pg_b->refcount == 1 &&
           mock_this_module.refcount == 1 && mock_active_dma_maps == 0);
    put_page(pg_b);
    assert(pg_b->refcount == 0 && mock_this_module.refcount == 0 && mock_active_dma_maps == 0);

    u64 roff = 0;
    u32 rhandle = 0;
    assert(nv_rs_hmm_devmem_take_empty_root(dm, &roff, &rhandle));
    nv_rs_hmm_devmem_put(dm);
    nv_rs_hmm_devmem_exit();
    assert(mock_live_allocs == 0 && mock_active_dma_maps == 0);
}

int main(void)
{
    mock_reset_pages();
    test_vma_range_valid();
    test_register_mm();
    test_notifier_and_invalidate();
    test_vma_check_and_make_resident_cpu();
    test_range_fault_pfn_and_dma();
    test_devmem_roots_and_reuse();
    test_must_use_sysmem();
    test_migration_and_kept_release();
    test_migrate_to_ram_and_evict();
    assert(mock_hmm_mutex_depth == 0);
    assert(mock_rmapi_lock_depth == 0);
    assert(mock_live_allocs == 0);
    assert(mock_active_dma_maps == 0);
    puts("OK");
    return 0;
}
"""

HARNESS_STUBS_C = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdio.h>

#include <linux/errno.h>
#include <linux/mm.h>
#include <linux/mutex.h>
#include <linux/types.h>

#include "hmm_adapter.h"

void mock_mutex_lock(struct mutex *m) { m->locked = 1; }
void mock_mutex_unlock(struct mutex *m) { m->locked = 0; }
struct vm_area_struct *find_vma_intersection(struct mm_struct *mm, unsigned long start, unsigned long end)
{
    (void)mm;
    (void)start;
    (void)end;
    return NULL;
}

int main(void)
{
    struct mm_struct mm = { 0 };
    struct nv_rs_hmm_notifier *n = NULL;
    struct nv_rs_hmm_devmem *dm = NULL;
    u64 pfn = 0, off = 0;
    u32 handle = 0;
    unsigned long seq = 0;
    void *dev = NULL;

    assert(!nv_rs_hmm_vma_range_valid(NULL, 0, 4096));
    assert(nv_rs_hmm_register_mm(&mm) == -EOPNOTSUPP);
    assert(nv_rs_hmm_register_mm_try(&mm) == -EOPNOTSUPP);
    assert(nv_rs_hmm_notifier_insert(&mm, 0, 4096, 1, &n) == -EOPNOTSUPP);
    nv_rs_hmm_notifier_remove(NULL);
    assert(nv_rs_hmm_vma_check(&mm, 0, NULL, NULL, NULL, NULL) == -EOPNOTSUPP);
    assert(nv_rs_hmm_make_resident_cpu(&mm, 0, 4096) == -EOPNOTSUPP);
    assert(nv_rs_hmm_vma_eligible_range(&mm, 0, 4096) == -EOPNOTSUPP);
    assert(nv_rs_hmm_range_fault(NULL, 0, 1, false, &pfn, &seq) == -EOPNOTSUPP);
    assert(nv_rs_hmm_read_retry(NULL, 0) == true);
    assert(nv_rs_hmm_pfn_writable(0) == false);
    nv_rs_hmm_pfn_get(0);
    nv_rs_hmm_pfn_put(0);
    assert(nv_rs_hmm_dma_map(0, 0, &dev) == 0);
    nv_rs_hmm_dma_unmap(NULL, 0);

    assert(nv_rs_hmm_devmem_get(0, 4096, &dm) == -EOPNOTSUPP);
    nv_rs_hmm_devmem_put(NULL);
    assert(nv_rs_hmm_devmem_pfn(NULL, 0) == 0);
    assert(nv_rs_hmm_devmem_owner_id() == NULL);
    nv_rs_hmm_devmem_set_dead(NULL);
    assert(nv_rs_hmm_devmem_dead(NULL) == true);
    assert(nv_rs_hmm_devmem_has_roots(NULL) == false);
    assert(nv_rs_hmm_root_alloc() == NULL);
    nv_rs_hmm_root_free(NULL);
    assert(nv_rs_hmm_devmem_add_root(NULL, NULL, 0, 0) == -EOPNOTSUPP);
    assert(nv_rs_hmm_devmem_alloc_page(NULL, &off) == -EOPNOTSUPP);
    nv_rs_hmm_devmem_free_page(NULL, 0);
    assert(nv_rs_hmm_devmem_take_empty_root(NULL, &off, &handle) == false);
    assert(nv_rs_hmm_must_use_sysmem(&mm, 0) == true);
    assert(nv_rs_hmm_migration_alloc() == NULL);
    nv_rs_hmm_migration_free(NULL);
    assert(nv_rs_hmm_migrate_setup(NULL, NULL, &mm, 0, NULL) == -EOPNOTSUPP);
    assert(nv_rs_hmm_migrate_reserve_keep(NULL) == false);
    assert(nv_rs_hmm_migrate_src_dma(NULL, 0, &dev) == 0);
    assert(nv_rs_hmm_migrate_commit(NULL) == false);
    assert(nv_rs_hmm_devmem_evict(NULL, NULL, NULL, false) == 0);
    assert(nv_rs_hmm_migrate_same_offset(NULL, NULL) == 0);
    assert(nv_rs_hmm_devmem_hmm_pfn(NULL, 0) == 0);
    nv_rs_hmm_kept_release(0);
    nv_rs_hmm_devmem_exit();

    puts("OK");
    return 0;
}
"""


def _write_mock_headers(inc_dir: Path) -> None:
    linux_dir = inc_dir / "linux"
    linux_dir.mkdir(parents=True)
    headers = {
        "bitmap.h": MOCK_BITMAP_H,
        "build_bug.h": MOCK_BUILD_BUG_H,
        "device.h": MOCK_DEVICE_H,
        "dma-mapping.h": MOCK_DMA_MAPPING_H,
        "errno.h": MOCK_ERRNO_H,
        "fs.h": MOCK_EMPTY_H,
        "highmem.h": MOCK_EMPTY_H,
        "hmm.h": MOCK_HMM_H,
        "hugetlb.h": MOCK_EMPTY_H,
        "ioport.h": MOCK_IOPORT_H,
        "memremap.h": MOCK_MEMREMAP_H,
        "migrate.h": MOCK_MIGRATE_H,
        "mm.h": MOCK_MM_H,
        "mmu_notifier.h": MOCK_MMU_NOTIFIER_H,
        "module.h": MOCK_MODULE_H,
        "mutex.h": MOCK_MUTEX_H,
        "rmap.h": MOCK_EMPTY_H,
        "sched.h": MOCK_SCHED_H,
        "slab.h": MOCK_SLAB_H,
        "spinlock.h": MOCK_SPINLOCK_H,
        "types.h": MOCK_TYPES_H,
        "userfaultfd_k.h": MOCK_USERFAULTFD_K_H,
    }
    for name, content in headers.items():
        (linux_dir / name).write_text(content, encoding="utf-8")


class HmmAdapterHostTests(unittest.TestCase):
    def _compile_and_run(self, harness_src: str, extra_defines: list[str], extra_cflags: list[str] | None = None) -> None:
        compiler = shutil.which("cc")
        if not compiler:
            self.skipTest("requires cc")
        with tempfile.TemporaryDirectory() as tmp:
            td = Path(tmp)
            inc_dir = td / "include"
            _write_mock_headers(inc_dir)
            harness = td / "harness.c"
            harness.write_text(harness_src, encoding="utf-8")
            binary = td / "hmm_adapter_test"
            cmd = [
                compiler,
                "-std=gnu11",
                "-O2",
                "-UNDEBUG",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-Wmissing-prototypes",
                "-Wstrict-prototypes",
                *extra_defines,
                *(extra_cflags or []),
                "-I",
                str(inc_dir),
                "-I",
                str(NVIDIA_DIR),
                str(HMM_C),
                str(harness),
                "-o",
                str(binary),
            ]
            subprocess.run(cmd, check=True, timeout=SUBPROCESS_TIMEOUT)
            res = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=SUBPROCESS_TIMEOUT)
            self.assertEqual(res.stdout.strip(), "OK")

    def test_hmm_adapter_full_enabled(self) -> None:
        self._compile_and_run(
            HARNESS_FULL_C,
            [
                "-DCONFIG_HMM_MIRROR=1",
                "-DCONFIG_MMU_NOTIFIER=1",
                "-DCONFIG_DEVICE_PRIVATE=1",
                "-DNV_RS_HAVE_MIGRATE_DEVICE_RANGE=1",
            ],
        )

    def test_hmm_adapter_disabled_stubs(self) -> None:
        self._compile_and_run(
            HARNESS_STUBS_C,
            [
                "-DCONFIG_HMM_MIRROR=0",
                "-DCONFIG_MMU_NOTIFIER=0",
                "-DCONFIG_DEVICE_PRIVATE=0",
            ],
            extra_cflags=["-Wno-unused-parameter"],
        )

    def test_hmm_adapter_default_module_build_uses_stubs_even_when_hmm_configured(self) -> None:
        # Default KBUILD_MODNAME builds take the non-HMM fallback even if the kernel config enables HMM (SD-5247).
        self._compile_and_run(
            HARNESS_STUBS_C,
            [
                '-DKBUILD_MODNAME="nvidia_rs"',
                "-DCONFIG_HMM_MIRROR=1",
                "-DCONFIG_MMU_NOTIFIER=1",
                "-DCONFIG_DEVICE_PRIVATE=1",
                "-DNV_RS_HAVE_MIGRATE_DEVICE_RANGE=1",
            ],
            extra_cflags=["-Wno-unused-parameter"],
        )


if __name__ == "__main__":
    unittest.main()
