"""Host C unit tests compiling unmodified kernel-open/nvidia/dmabuf_p2p.c.

Compiles unmodified kernel-open/nvidia/dmabuf_p2p.c (with real dmabuf_p2p.h,
pci_adapter.h, and rmapi_node.h) against deterministic host mocks and verifies:
- Raw BAR1 export validation (alignment, gtt_evict refusal, BAR1/static_limit
  range checks, runtime-PM -EAGAIN deferral, and dma_buf_fd error unwind).
- Multi-batch export (export_create + export_append_fd + reserve_fd / publish_fd
  rollback vs commit), rejecting incomplete map/mmap and mismatched metadata or
  mixed deferred/placed pins.
- Attachment policy (peer2peer, revocable vs dynamic allowlist amdgpu/mlx5_core/
  nvme vs unverified driver, pin() gating, topology override).
- Scatterlist coalescing of adjacent physical extents, >1 GiB segment splitting
  at NV_RS_DMABUF_MAX_SEG_SIZE, mid-map dma_mapping_error unwind, and unmap_wq
  wakeup on unmap.
- Deferred BAR1 placement (0x00000002 buffer-too-small retry loop, hold
  refcounting across map + mmap + vm_open/vm_close, unmap on last hold).
- CPU mmap + fault PFN lookup across multi-extent exports, VM_SHARED check, and
  VM_FAULT_SIGBUS after revocation.
- Scoped revocation (revoke_pdev blocking admission until removal_done,
  trylock/lock reservation invalidation order, revoke_dyn_bar1 sparing static
  exports, revoke_bar1_above sparing in-window exports, drop_pdev_pins and
  deferred release unpin work).
- GPUDirect RDMA nv_rs_p2p_get_pages / put_pages / free_page_table validation,
  64 KiB page table encoding, and OOM unwind.
"""

from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
NVIDIA_DIR = ROOT / "kernel-open/nvidia"
DMABUF_C = NVIDIA_DIR / "dmabuf_p2p.c"
SUBPROCESS_TIMEOUT = 60


MOCK_TYPES_H = r"""
#ifndef _MOCK_LINUX_TYPES_H
#define _MOCK_LINUX_TYPES_H
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>
#include <sys/types.h>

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
typedef unsigned long pgprot_t;

#define GFP_KERNEL 0U
#define GFP_KERNEL_ACCOUNT 0U
#define GFP_ATOMIC 0U
#define GFP_NOWAIT 0U
#define __GFP_NOWARN 0U
#define U32_MAX 0xffffffffU
#define U64_MAX 0xffffffffffffffffULL
#define EBUSY 16
#define jiffies 100UL
#define time_after(a, b) ((long)((b) - (a)) < 0)
static inline unsigned long msecs_to_jiffies(unsigned int m) { return m; }
static inline void schedule_timeout_uninterruptible(long t) { (void)t; }
#ifndef __aligned_u64
#define __aligned_u64 __u64 __attribute__((aligned(8)))
#endif
typedef uint32_t __u32;
typedef uint64_t __u64;
typedef int32_t __s32;
typedef int64_t __s64;

#define PAGE_SHIFT 12U
#define PAGE_SIZE (1UL << PAGE_SHIFT)
#define HZ 250
#define MAX_SCHEDULE_TIMEOUT 0x7fffffffL

#define O_RDWR 2
#define O_CLOEXEC 02000000

#define DIV_ROUND_UP_ULL(ll, d) (((unsigned long long)(ll) + (d) - 1ULL) / (d))
#define min_t(type, a, b) ((type)(a) < (type)(b) ? (type)(a) : (type)(b))
#define max_t(type, a, b) ((type)(a) > (type)(b) ? (type)(a) : (type)(b))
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

#ifndef EPERM
#define EPERM 1
#endif
#ifndef EIO
#define EIO 5
#endif
#ifndef EAGAIN
#define EAGAIN 11
#endif
#ifndef ENOMEM
#define ENOMEM 12
#endif
#ifndef ENODEV
#define ENODEV 19
#endif
#ifndef EINVAL
#define EINVAL 22
#endif
#ifndef ENOSPC
#define ENOSPC 28
#endif
#ifndef ERANGE
#define ERANGE 34
#endif
#ifndef EOVERFLOW
#define EOVERFLOW 75
#endif
#ifndef EOPNOTSUPP
#define EOPNOTSUPP 95
#endif

#define WARN_ON_ONCE(cond) ({ int __c = !!(cond); __c; })
#define pr_warn(...) ((void)0)
#define dev_warn_ratelimited(dev, ...) ((void)(dev))
#define lockdep_assert_held(lock) ((void)(lock))

#endif
"""

MOCK_ERR_H = r"""
#ifndef _MOCK_LINUX_ERR_H
#define _MOCK_LINUX_ERR_H
#include <linux/types.h>
#define MAX_ERRNO 4095
static inline bool IS_ERR(const void *ptr) { return (uintptr_t)ptr >= (uintptr_t)-MAX_ERRNO; }
static inline void *ERR_PTR(long error) { return (void *)(intptr_t)error; }
static inline long PTR_ERR(const void *ptr) { return (long)(intptr_t)ptr; }
#endif
"""

MOCK_LIST_H = r"""
#ifndef _MOCK_LINUX_LIST_H
#define _MOCK_LINUX_LIST_H
#include <linux/types.h>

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
#define list_first_entry_or_null(ptr, type, member) \
    (!list_empty(ptr) ? list_first_entry(ptr, type, member) : NULL)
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
#endif
"""

MOCK_ATOMIC_H = r"""
#ifndef _MOCK_LINUX_ATOMIC_H
#define _MOCK_LINUX_ATOMIC_H
typedef struct {
    int counter;
} atomic_t;
typedef struct {
    long long counter;
} atomic64_t;
typedef struct {
    long counter;
} atomic_long_t;
#define ATOMIC_INIT(i) { (i) }
#define ATOMIC64_INIT(i) { (i) }
static inline int atomic_read(const atomic_t *v) { return v->counter; }
static inline void atomic_set(atomic_t *v, int i) { v->counter = i; }
static inline void atomic_inc(atomic_t *v) { v->counter++; }
static inline void atomic_dec(atomic_t *v) { v->counter--; }
static inline int atomic_dec_and_test(atomic_t *v) { return --v->counter == 0; }
static inline long long atomic64_read(const atomic64_t *v) { return v->counter; }
static inline long long atomic64_inc_return(atomic64_t *v) { return ++v->counter; }
static inline long atomic_long_inc_not_zero(atomic_long_t *v)
{
    if (v->counter == 0)
        return 0;
    v->counter++;
    return 1;
}
#endif
"""

MOCK_MUTEX_H = r"""
#ifndef _MOCK_LINUX_MUTEX_H
#define _MOCK_LINUX_MUTEX_H
struct mutex {
    int locked;
};
#define DEFINE_MUTEX(name) struct mutex name = { 0 }
static inline void mutex_init(struct mutex *m) { m->locked = 0; }
static inline void mutex_destroy(struct mutex *m) { (void)m; }
void mock_mutex_lock(struct mutex *m);
void mock_mutex_unlock(struct mutex *m);
static inline void mutex_lock(struct mutex *m) { mock_mutex_lock(m); }
static inline bool mutex_trylock(struct mutex *m) { if (m->locked) return false; mock_mutex_lock(m); return true; }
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
static inline void spin_lock(spinlock_t *l) { l->locked++; }
static inline void spin_unlock(spinlock_t *l) { l->locked--; }
#define spin_lock_irqsave(l, f) do { (void)(f); spin_lock(l); } while (0)
#define spin_unlock_irqrestore(l, f) do { (void)(f); spin_unlock(l); } while (0)
#endif
"""

MOCK_SLAB_H = r"""
#ifndef _MOCK_LINUX_SLAB_H
#define _MOCK_LINUX_SLAB_H
#include <linux/types.h>
void *mock_alloc(size_t size, int zero);
void mock_free(const void *p);
static inline void *kzalloc(size_t size, gfp_t gfp) { (void)gfp; return mock_alloc(size, 1); }
static inline void *kcalloc(size_t n, size_t size, gfp_t gfp) { (void)gfp; return mock_alloc(n * size, 1); }
static inline void *kvmalloc_array(size_t n, size_t size, gfp_t gfp) { (void)gfp; return mock_alloc(n * size, 0); }
static inline void kfree(const void *p) { mock_free(p); }
static inline void kvfree(const void *p) { mock_free(p); }
#endif
"""

MOCK_WAIT_H = r"""
#ifndef _MOCK_LINUX_WAIT_H
#define _MOCK_LINUX_WAIT_H
#include <linux/types.h>
typedef struct {
    int wake_count;
} wait_queue_head_t;
#define DECLARE_WAIT_QUEUE_HEAD(name) wait_queue_head_t name = { 0 }
static inline void init_waitqueue_head(wait_queue_head_t *wq) { wq->wake_count = 0; }
static inline void wake_up_all(wait_queue_head_t *wq) { wq->wake_count++; }
#define wait_event(wq, cond) do { (void)(wq); while (!(cond)) {} } while (0)
#define wait_event_timeout(wq, cond, timeout) ({ (void)(wq); (void)(timeout); (cond) ? 1L : 0L; })
#endif
"""

MOCK_WORKQUEUE_H = r"""
#ifndef _MOCK_LINUX_WORKQUEUE_H
#define _MOCK_LINUX_WORKQUEUE_H
#include <linux/types.h>
struct work_struct;
typedef void (*work_func_t)(struct work_struct *work);
struct work_struct {
    work_func_t func;
    bool pending;
};
#define WQ_UNBOUND (1U << 1)
struct workqueue_struct { int dummy; };
static inline struct workqueue_struct *alloc_workqueue(const char *fmt, unsigned int flags, int max_active)
{ (void)fmt; (void)flags; (void)max_active; static struct workqueue_struct wq; return &wq; }
static inline void destroy_workqueue(struct workqueue_struct *wq) { (void)wq; }
#define DECLARE_WORK(n, f) struct work_struct n = { .func = (f), .pending = false }
static inline void INIT_WORK(struct work_struct *w, work_func_t fn) { w->func = fn; w->pending = false; }
static inline bool queue_work(struct workqueue_struct *wq, struct work_struct *w)
{ (void)wq; if (w->func) w->func(w); return true; }
static inline bool cancel_work_sync(struct work_struct *w) { (void)w; return false; }
bool schedule_work(struct work_struct *work);
bool flush_work(struct work_struct *work);
#endif
"""

MOCK_VERSION_H = r"""
#ifndef _MOCK_LINUX_VERSION_H
#define _MOCK_LINUX_VERSION_H
#define KERNEL_VERSION(a, b, c) (((a) << 16) + ((b) << 8) + (c))
#define LINUX_VERSION_CODE KERNEL_VERSION(6, 8, 0)
#endif
"""

MOCK_MODULE_H = r"""
#ifndef _MOCK_LINUX_MODULE_H
#define _MOCK_LINUX_MODULE_H
#include <linux/spinlock.h>
#define MODULE_IMPORT_NS(ns)
#define EXPORT_SYMBOL(sym)
#define module_param(name, type, perm)
#define module_param_named(name, value, type, perm)
#define MODULE_PARM_DESC(name, desc)
#endif
"""

MOCK_FS_H = r"""
#ifndef _MOCK_LINUX_FS_H
#define _MOCK_LINUX_FS_H
#include <linux/atomic.h>
struct address_space {
    int zapped;
};
struct file {
    atomic_long_t f_count;
    struct address_space *f_mapping;
    void *private_data;
};
#endif
"""

MOCK_FILE_H = r"""
#ifndef _MOCK_LINUX_FILE_H
#define _MOCK_LINUX_FILE_H
#include <linux/fs.h>
int get_unused_fd_flags(unsigned int flags);
void put_unused_fd(unsigned int fd);
void fd_install(unsigned int fd, struct file *file);
#endif
"""

MOCK_MM_H = r"""
#ifndef _MOCK_LINUX_MM_H
#define _MOCK_LINUX_MM_H
#include <linux/fs.h>
#include <linux/types.h>

#define VM_SHARED 0x00000008UL
#define VM_IO 0x00004000UL
#define VM_PFNMAP 0x00000400UL
#define VM_DONTEXPAND 0x00040000UL
#define VM_DONTDUMP 0x04000000UL

#define VM_FAULT_SIGBUS 0x0002U
#define VM_FAULT_NOPAGE 0x0100U

struct vm_area_struct;
struct vm_fault {
    struct vm_area_struct *vma;
    unsigned long address;
    unsigned long pgoff;
};

struct vm_operations_struct {
    void (*open)(struct vm_area_struct *area);
    void (*close)(struct vm_area_struct *area);
    vm_fault_t (*fault)(struct vm_fault *vmf);
};

struct vm_area_struct {
    unsigned long vm_start;
    unsigned long vm_end;
    unsigned long vm_flags;
    unsigned long vm_pgoff;
    pgprot_t vm_page_prot;
    const struct vm_operations_struct *vm_ops;
    void *vm_private_data;
};

static inline void vm_flags_set(struct vm_area_struct *vma, unsigned long flags)
{
    vma->vm_flags |= flags;
}
static inline pgprot_t pgprot_writecombine(pgprot_t prot)
{
    return prot | 0x100UL;
}
vm_fault_t vmf_insert_pfn(struct vm_area_struct *vma, unsigned long addr, unsigned long pfn);
void unmap_mapping_range(struct address_space *mapping, long long holebegin, long long holelen, int even_cows);
#endif
"""

MOCK_PCI_H = r"""
#ifndef _MOCK_LINUX_PCI_H
#define _MOCK_LINUX_PCI_H
#include <linux/types.h>

struct device_driver {
    const char *name;
};

struct device {
    const char *name;
    struct device_driver *driver;
    bool is_pci;
};

struct resource {
    resource_size_t start;
    resource_size_t len;
};

struct pci_dev {
    struct device dev;
    int refcount;
    bool present;
    struct resource resource[8];
};

static inline const char *dev_name(const struct device *dev) { return dev->name ? dev->name : "dev"; }
static inline bool dev_is_pci(const struct device *dev) { return dev->is_pci; }
static inline bool pci_device_is_present(struct pci_dev *pdev) { return pdev->present; }
static inline resource_size_t pci_resource_start(struct pci_dev *pdev, int bar) { return pdev->resource[bar].start; }
static inline resource_size_t pci_resource_len(struct pci_dev *pdev, int bar) { return pdev->resource[bar].len; }
struct pci_dev *pci_dev_get(struct pci_dev *pdev);
void pci_dev_put(struct pci_dev *pdev);
#endif
"""

MOCK_PCI_P2PDMA_H = r"""
#ifndef _MOCK_LINUX_PCI_P2PDMA_H
#define _MOCK_LINUX_PCI_P2PDMA_H
#include <linux/pci.h>
int pci_p2pdma_distance(struct pci_dev *provider, struct device *client, bool verbose);
#endif
"""

MOCK_DMA_MAPPING_H = r"""
#ifndef _MOCK_LINUX_DMA_MAPPING_H
#define _MOCK_LINUX_DMA_MAPPING_H
#include <linux/pci.h>
#include <linux/types.h>

#define DMA_ATTR_SKIP_CPU_SYNC (1UL << 5)

enum dma_data_direction {
    DMA_BIDIRECTIONAL = 0,
    DMA_TO_DEVICE = 1,
    DMA_FROM_DEVICE = 2,
};

dma_addr_t dma_map_resource(struct device *dev, phys_addr_t phys_addr, size_t size,
                            enum dma_data_direction dir, unsigned long attrs);
void dma_unmap_resource(struct device *dev, dma_addr_t addr, size_t size,
                        enum dma_data_direction dir, unsigned long attrs);
int dma_mapping_error(struct device *dev, dma_addr_t dma_addr);
#endif
"""

MOCK_SCATTERLIST_H = r"""
#ifndef _MOCK_LINUX_SCATTERLIST_H
#define _MOCK_LINUX_SCATTERLIST_H
#include <linux/types.h>

struct page;
struct scatterlist {
    struct page *page;
    unsigned int offset;
    unsigned int length;
    dma_addr_t dma_address;
    unsigned int dma_length;
};

struct sg_table {
    struct scatterlist *sgl;
    unsigned int nents;
    unsigned int orig_nents;
};

#define sg_dma_address(sg) ((sg)->dma_address)
#define sg_dma_len(sg) ((sg)->dma_length)
static inline void sg_assign_page(struct scatterlist *sg, struct page *page) { sg->page = page; }
static inline struct scatterlist *sg_next(struct scatterlist *sg) { return sg + 1; }

#define for_each_sg(sglist, sg, nr, __i) \
    for (__i = 0, sg = (sglist); __i < (nr); __i++, sg = sg_next(sg))
#define for_each_sgtable_dma_sg(sgt, sg, i) for_each_sg((sgt)->sgl, sg, (sgt)->nents, i)

int sg_alloc_table(struct sg_table *table, unsigned int nents, gfp_t gfp_mask);
void sg_free_table(struct sg_table *table);
#endif
"""

MOCK_DMA_RESV_H = r"""
#ifndef _MOCK_LINUX_DMA_RESV_H
#define _MOCK_LINUX_DMA_RESV_H
#include <linux/types.h>

enum dma_resv_usage {
    DMA_RESV_USAGE_BOOKKEEP = 3,
};

struct dma_resv {
    int locked;
    bool contend_trylock;
    int wait_calls;
};

bool dma_resv_trylock(struct dma_resv *obj);
void dma_resv_lock(struct dma_resv *obj, void *ctx);
void dma_resv_unlock(struct dma_resv *obj);
long dma_resv_wait_timeout(struct dma_resv *obj, enum dma_resv_usage usage, bool intr, unsigned long timeout);
#endif
"""

MOCK_DMA_BUF_H = r"""
#ifndef _MOCK_LINUX_DMA_BUF_H
#define _MOCK_LINUX_DMA_BUF_H
#include <linux/dma-mapping.h>
#include <linux/dma-resv.h>
#include <linux/fs.h>
#include <linux/mm.h>
#include <linux/pci.h>
#include <linux/scatterlist.h>
#include <linux/types.h>

struct dma_buf;
struct dma_buf_attachment;

struct dma_buf_attach_ops {
    bool allow_peer2peer;
    void (*move_notify)(struct dma_buf_attachment *attach);
    void (*invalidate_mappings)(struct dma_buf_attachment *attach);
};

struct dma_buf_attachment {
    struct dma_buf *dmabuf;
    struct device *dev;
    bool peer2peer;
    bool revocable;
    const struct dma_buf_attach_ops *importer_ops;
};

struct dma_buf_ops {
    int (*attach)(struct dma_buf *, struct dma_buf_attachment *);
    int (*pin)(struct dma_buf_attachment *attach);
    void (*unpin)(struct dma_buf_attachment *attach);
    void (*detach)(struct dma_buf *, struct dma_buf_attachment *);
    struct sg_table *(*map_dma_buf)(struct dma_buf_attachment *, enum dma_data_direction);
    void (*unmap_dma_buf)(struct dma_buf_attachment *, struct sg_table *, enum dma_data_direction);
    int (*mmap)(struct dma_buf *, struct vm_area_struct *);
    void (*release)(struct dma_buf *);
};

struct dma_buf {
    size_t size;
    struct file *file;
    const struct dma_buf_ops *ops;
    struct dma_resv *resv;
    void *priv;
    struct dma_buf_attachment *active_attach;
    struct sg_table *active_sgt;
};
static inline void get_dma_buf(struct dma_buf *dmabuf)
{
    if (dmabuf && dmabuf->file)
        dmabuf->file->f_count.counter++;
}

struct dma_buf_export_info {
    const struct dma_buf_ops *ops;
    size_t size;
    int flags;
    void *priv;
};

#define DEFINE_DMA_BUF_EXPORT_INFO(name) struct dma_buf_export_info name = { 0 }

static inline bool dma_buf_attach_revocable(struct dma_buf_attachment *attach)
{
    return attach->revocable;
}

struct dma_buf *dma_buf_export(const struct dma_buf_export_info *exp_info);
int dma_buf_fd(struct dma_buf *dmabuf, int flags);
struct dma_buf *dma_buf_get(int fd);
void dma_buf_put(struct dma_buf *dmabuf);
void dma_buf_invalidate_mappings(struct dma_buf *dmabuf);
void dma_buf_move_notify(struct dma_buf *dmabuf);
#endif
"""

MOCK_EMPTY_H = "/* mock header */\n"

HARNESS_C = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <linux/atomic.h>
#include <linux/dma-buf.h>
#include <linux/dma-mapping.h>
#include <linux/dma-resv.h>
#include <linux/err.h>
#include <linux/file.h>
#include <linux/fs.h>
#include <linux/list.h>
#include <linux/mm.h>
#include <linux/mutex.h>
#include <linux/pci-p2pdma.h>
#include <linux/pci.h>
#include <linux/scatterlist.h>
#include <linux/slab.h>
#include <linux/types.h>
#include <linux/wait.h>
#include <linux/workqueue.h>

#include "dmabuf_p2p.h"
#include "pci_adapter.h"
#include "rmapi_node.h"

/* External Rust callbacks expected by dmabuf_p2p.c */
void nv_rs_rmapi_node_lock(void);
void nv_rs_rmapi_node_unlock(void);
u32 nv_rs_rmapi_dmabuf_bar1_map(u32 gpu_id, const struct nv_rs_dmabuf_range *vram, u32 n,
                                struct nv_rs_dmabuf_range *out, u32 max_ranges,
                                u64 *cookie_out, u32 *num_out);
void nv_rs_rmapi_dmabuf_bar1_unmap(u32 gpu_id, u64 cookie);

/* ---------------- Global mock state ---------------- */

static int mock_live_allocs = 0;
static int mock_fail_alloc_at = -1;
static int mock_alloc_seq = 0;
static int mock_mutex_depth = 0;
static int mock_rmapi_lock_depth = 0;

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

void mock_mutex_lock(struct mutex *m)
{
    assert(m->locked == 0);
    m->locked = 1;
    mock_mutex_depth++;
}

void mock_mutex_unlock(struct mutex *m)
{
    assert(m->locked == 1);
    m->locked = 0;
    mock_mutex_depth--;
}

void nv_rs_rmapi_node_lock(void)
{
    assert(mock_rmapi_lock_depth == 0);
    mock_rmapi_lock_depth = 1;
}

void nv_rs_rmapi_node_unlock(void)
{
    assert(mock_rmapi_lock_depth == 1);
    mock_rmapi_lock_depth = 0;
}

/* ---------------- PCI & PM mocks ---------------- */

static int mock_pm_get_rc = 1;
static bool mock_pm_may_wake = false;
static int mock_pm_puts = 0;
static bool mock_gtt_evict = false;
static bool mock_dyn_bar1_live = true;
static bool mock_has_static_limit = false;
static u64 mock_static_limit = 0;

struct pci_dev *pci_dev_get(struct pci_dev *pdev)
{
    if (pdev)
        pdev->refcount++;
    return pdev;
}

void pci_dev_put(struct pci_dev *pdev)
{
    if (pdev) {
        assert(pdev->refcount > 0);
        pdev->refcount--;
    }
}

int nv_rs_pci_bar_index(struct pci_dev *pdev, unsigned int bar)
{
    (void)pdev;
    return (int)bar;
}

int nv_rs_pci_dev_power_get_if_active(struct pci_dev *pdev)
{
    (void)pdev;
    return mock_pm_get_rc;
}

bool nv_rs_pci_dev_pm_may_need_wake(struct pci_dev *pdev)
{
    (void)pdev;
    return mock_pm_may_wake;
}

void nv_rs_pci_dev_power_put_autosuspend(struct pci_dev *pdev)
{
    (void)pdev;
    mock_pm_puts++;
}

bool nv_rs_rmapi_gtt_evict_enabled(void) { return mock_gtt_evict; }
bool nv_rs_rmapi_dyn_bar1_is_live(u32 gpu_id) { (void)gpu_id; return mock_dyn_bar1_live; }
bool nv_rs_rmapi_pdev_bar1_static_limit(struct pci_dev *pdev, u64 *limit_out)
{
    (void)pdev;
    if (!mock_has_static_limit)
        return false;
    *limit_out = mock_static_limit;
    return true;
}

int pci_p2pdma_distance(struct pci_dev *provider, struct device *client, bool verbose)
{
    (void)provider;
    (void)client;
    (void)verbose;
    return 1;
}

/* ---------------- Deferred BAR1 & pin mocks ---------------- */

static int mock_bar1_map_calls = 0;
static int mock_bar1_unmap_calls = 0;
static bool mock_bar1_split_retry = false;
static u64 mock_bar1_last_unmap_cookie = 0;

u32 nv_rs_rmapi_dmabuf_bar1_map(u32 gpu_id, const struct nv_rs_dmabuf_range *vram, u32 n,
                                struct nv_rs_dmabuf_range *out, u32 max_ranges,
                                u64 *cookie_out, u32 *num_out)
{
    (void)gpu_id;
    assert(mock_rmapi_lock_depth == 1);
    mock_bar1_map_calls++;
    if (mock_bar1_split_retry && n == 1 && max_ranges < 2) {
        /* Force the 0x00000002 buffer-too-small retry path to reallocate cap=2. */
        *num_out = 2;
        return 0x00000002u;
    }
    if (mock_bar1_split_retry && n == 1) {
        u64 half = vram[0].size / 2;
        out[0].bar1_offset = 0x20000ULL;
        out[0].size = half;
        out[1].bar1_offset = 0x40000ULL;
        out[1].size = vram[0].size - half;
        *num_out = 2;
        *cookie_out = 0x9001ULL;
        return 0;
    }
    for (u32 i = 0; i < n; i++) {
        out[i].bar1_offset = vram[i].bar1_offset;
        out[i].size = vram[i].size;
    }
    *num_out = n;
    *cookie_out = 0x7777ULL;
    return 0;
}

void nv_rs_rmapi_dmabuf_bar1_unmap(u32 gpu_id, u64 cookie)
{
    (void)gpu_id;
    assert(mock_rmapi_lock_depth == 1);
    mock_bar1_unmap_calls++;
    mock_bar1_last_unmap_cookie = cookie;
}

static int mock_unpin_locked_calls = 0;
static u32 mock_unpin_locked_total_pins = 0;

void nv_rs_dmabuf_unpin_pins_locked(const struct nv_rs_dmabuf_pin *pins, u32 num_pins)
{
    (void)pins;
    assert(mock_rmapi_lock_depth == 1);
    mock_unpin_locked_calls++;
    mock_unpin_locked_total_pins += num_pins;
}

/* ---------------- Workqueue, FD, dma_buf, resv, SG, DMA, MM mocks ---------------- */

static struct work_struct *mock_pending_work = NULL;

bool schedule_work(struct work_struct *work)
{
    work->pending = true;
    mock_pending_work = work;
    return true;
}

bool flush_work(struct work_struct *work)
{
    if (work->pending) {
        work->pending = false;
        work->func(work);
    }
    return true;
}

#define MAX_MOCK_FDS 16
static struct file *mock_fd_table[MAX_MOCK_FDS];
static bool mock_fd_reserved[MAX_MOCK_FDS];
static bool mock_fd_fail = false;

int get_unused_fd_flags(unsigned int flags)
{
    (void)flags;
    if (mock_fd_fail)
        return -ENOSPC;
    for (int i = 3; i < MAX_MOCK_FDS; i++) {
        if (!mock_fd_reserved[i] && !mock_fd_table[i]) {
            mock_fd_reserved[i] = true;
            return i;
        }
    }
    return -ENOSPC;
}

void put_unused_fd(unsigned int fd)
{
    assert(fd < MAX_MOCK_FDS && mock_fd_reserved[fd] && !mock_fd_table[fd]);
    mock_fd_reserved[fd] = false;
}

void fd_install(unsigned int fd, struct file *file)
{
    assert(fd < MAX_MOCK_FDS && mock_fd_reserved[fd] && !mock_fd_table[fd]);
    mock_fd_table[fd] = file;
}

static void mock_close_fd(int fd)
{
    assert(fd >= 0 && fd < MAX_MOCK_FDS && mock_fd_table[fd]);
    struct dma_buf *db = mock_fd_table[fd]->private_data;
    mock_fd_table[fd] = NULL;
    mock_fd_reserved[fd] = false;
    dma_buf_put(db);
}

struct dma_buf *dma_buf_export(const struct dma_buf_export_info *exp_info)
{
    struct dma_buf *db = calloc(1, sizeof(*db));
    struct file *f = calloc(1, sizeof(*f));
    struct address_space *m = calloc(1, sizeof(*m));
    struct dma_resv *r = calloc(1, sizeof(*r));
    assert(db && f && m && r);
    f->f_count.counter = 1;
    f->f_mapping = m;
    f->private_data = db;
    db->size = exp_info->size;
    db->ops = exp_info->ops;
    db->priv = exp_info->priv;
    db->file = f;
    db->resv = r;
    return db;
}

int dma_buf_fd(struct dma_buf *dmabuf, int flags)
{
    int fd = get_unused_fd_flags((unsigned int)flags);
    if (fd < 0)
        return fd;
    fd_install((unsigned int)fd, dmabuf->file);
    return fd;
}

struct dma_buf *dma_buf_get(int fd)
{
    if (fd < 0 || fd >= MAX_MOCK_FDS || !mock_fd_table[fd])
        return ERR_PTR(-EINVAL);
    struct dma_buf *db = mock_fd_table[fd]->private_data;
    db->file->f_count.counter++;
    return db;
}

void dma_buf_put(struct dma_buf *dmabuf)
{
    assert(dmabuf && dmabuf->file && dmabuf->file->f_count.counter > 0);
    if (--dmabuf->file->f_count.counter == 0) {
        if (dmabuf->ops && dmabuf->ops->release)
            dmabuf->ops->release(dmabuf);
        free(dmabuf->resv);
        free(dmabuf->file->f_mapping);
        free(dmabuf->file);
        free(dmabuf);
    }
}

static int mock_invalidate_calls = 0;
static int mock_invalidate_trylock_order[4];
static int mock_invalidate_order_len = 0;

void dma_buf_invalidate_mappings(struct dma_buf *dmabuf)
{
    assert(dmabuf->resv->locked == 1);
    mock_invalidate_calls++;
    if (mock_invalidate_order_len < 4)
        mock_invalidate_trylock_order[mock_invalidate_order_len++] = dmabuf->resv->contend_trylock ? 2 : 1;
    if (dmabuf->active_attach && dmabuf->active_sgt) {
        struct dma_buf_attachment *att = dmabuf->active_attach;
        struct sg_table *sgt = dmabuf->active_sgt;
        dmabuf->active_attach = NULL;
        dmabuf->active_sgt = NULL;
        dmabuf->ops->unmap_dma_buf(att, sgt, DMA_BIDIRECTIONAL);
    }
}

void dma_buf_move_notify(struct dma_buf *dmabuf)
{
    dma_buf_invalidate_mappings(dmabuf);
}

bool dma_resv_trylock(struct dma_resv *obj)
{
    if (obj->contend_trylock)
        return false;
    assert(obj->locked == 0);
    obj->locked = 1;
    return true;
}

void dma_resv_lock(struct dma_resv *obj, void *ctx)
{
    (void)ctx;
    assert(obj->locked == 0);
    obj->locked = 1;
}

void dma_resv_unlock(struct dma_resv *obj)
{
    assert(obj->locked == 1);
    obj->locked = 0;
}

long dma_resv_wait_timeout(struct dma_resv *obj, enum dma_resv_usage usage, bool intr, unsigned long timeout)
{
    (void)usage;
    (void)intr;
    (void)timeout;
    obj->wait_calls++;
    return 1;
}

int sg_alloc_table(struct sg_table *table, unsigned int nents, gfp_t gfp_mask)
{
    (void)gfp_mask;
    table->sgl = calloc(nents, sizeof(struct scatterlist));
    if (!table->sgl)
        return -ENOMEM;
    table->nents = nents;
    table->orig_nents = nents;
    return 0;
}

void sg_free_table(struct sg_table *table)
{
    free(table->sgl);
    table->sgl = NULL;
    table->nents = 0;
    table->orig_nents = 0;
}

static int mock_dma_map_res_calls = 0;
static int mock_dma_unmap_res_calls = 0;
static int mock_dma_fail_on_call = -1;

dma_addr_t dma_map_resource(struct device *dev, phys_addr_t phys_addr, size_t size,
                            enum dma_data_direction dir, unsigned long attrs)
{
    (void)dev;
    (void)size;
    (void)dir;
    assert(attrs == DMA_ATTR_SKIP_CPU_SYNC);
    mock_dma_map_res_calls++;
    if (mock_dma_fail_on_call > 0 && mock_dma_map_res_calls == mock_dma_fail_on_call)
        return (dma_addr_t)~0ULL;
    return (dma_addr_t)(phys_addr + 0x1000000000ULL);
}

void dma_unmap_resource(struct device *dev, dma_addr_t addr, size_t size,
                        enum dma_data_direction dir, unsigned long attrs)
{
    (void)dev;
    (void)addr;
    (void)size;
    (void)dir;
    assert(attrs == DMA_ATTR_SKIP_CPU_SYNC);
    mock_dma_unmap_res_calls++;
}

int dma_mapping_error(struct device *dev, dma_addr_t dma_addr)
{
    (void)dev;
    return dma_addr == (dma_addr_t)~0ULL;
}

static unsigned long mock_last_inserted_pfn = 0;
static int mock_insert_pfn_calls = 0;

vm_fault_t vmf_insert_pfn(struct vm_area_struct *vma, unsigned long addr, unsigned long pfn)
{
    (void)vma;
    (void)addr;
    mock_insert_pfn_calls++;
    mock_last_inserted_pfn = pfn;
    return VM_FAULT_NOPAGE;
}

void unmap_mapping_range(struct address_space *mapping, long long holebegin, long long holelen, int even_cows)
{
    (void)holebegin;
    (void)holelen;
    (void)even_cows;
    mapping->zapped++;
}

/* ---------------- Helper to build a mock PCI GPU ---------------- */

static struct pci_dev make_gpu(resource_size_t bar1_start, resource_size_t bar1_len)
{
    struct pci_dev pdev;
    memset(&pdev, 0, sizeof(pdev));
    pdev.dev.name = "0000:01:00.0";
    pdev.dev.is_pci = true;
    pdev.refcount = 1;
    pdev.present = true;
    pdev.resource[1].start = bar1_start;
    pdev.resource[1].len = bar1_len;
    return pdev;
}

/* ---------------- Test cases ---------------- */

static void test_raw_bar1_export_and_pm(void)
{
    struct pci_dev gpu = make_gpu(0xe000000000ULL, 0x10000000ULL);

    assert(PTR_ERR(nv_rs_dmabuf_export_bar1(NULL, 0, 4096)) == -EINVAL);
    assert(PTR_ERR(nv_rs_dmabuf_export_bar1(&gpu, 0, 0)) == -EINVAL);
    assert(PTR_ERR(nv_rs_dmabuf_export_bar1(&gpu, 1, 4096)) == -EINVAL);
    assert(PTR_ERR(nv_rs_dmabuf_export_bar1(&gpu, 0, 4097)) == -EINVAL);

    mock_gtt_evict = true;
    assert(PTR_ERR(nv_rs_dmabuf_export_bar1(&gpu, 0, 4096)) == -EOPNOTSUPP);
    mock_gtt_evict = false;

    /* Out of BAR1 range or above static_limit -> -ERANGE. */
    assert(PTR_ERR(nv_rs_dmabuf_export_bar1(&gpu, 0x10000000ULL, 4096)) == -ERANGE);
    mock_has_static_limit = true;
    mock_static_limit = 0x100000ULL;
    assert(PTR_ERR(nv_rs_dmabuf_export_bar1(&gpu, 0x100000ULL, 4096)) == -ERANGE);
    mock_has_static_limit = false;

    /* Runtime-suspended GPU returns -EAGAIN without leaking pci_dev ref. */
    mock_pm_get_rc = 0;
    assert(PTR_ERR(nv_rs_dmabuf_export_bar1(&gpu, 0, 4096)) == -EAGAIN);
    assert(gpu.refcount == 1 && !nv_rs_dmabuf_any_live());
    mock_pm_get_rc = 1;

    /* dma_buf_fd error drops the exported dma_buf cleanly. */
    mock_fd_fail = true;
    assert(nv_rs_dmabuf_export_bar1_fd(&gpu, 0, 4096) == -ENOSPC);
    assert(gpu.refcount == 1 && !nv_rs_dmabuf_any_live());
    mock_fd_fail = false;

    /* Happy path raw BAR1 fd export + close drops PM hold and frees priv. */
    mock_pm_puts = 0;
    int fd = nv_rs_dmabuf_export_bar1_fd(&gpu, 0x2000, 0x4000);
    assert(fd >= 3 && nv_rs_dmabuf_any_live() && gpu.refcount == 2);
    mock_close_fd(fd);
    assert(!nv_rs_dmabuf_any_live() && gpu.refcount == 1 && mock_pm_puts == 1);
}

static void test_multibatch_sg_coalesce_split_and_mmap(void)
{
    struct pci_dev gpu = make_gpu(0xe000000000ULL, 0x100000000ULL);
    struct device_driver drv = { .name = "nvme" };
    struct device importer_dev = { .name = "0000:02:00.0", .driver = &drv, .is_pci = true };

    /* 2-batch export: total_objects=2, total_size=1.5 GiB (two adjacent 768 MiB extents -> coalesced -> split into 1 GiB + 512 MiB!). */
    const u64 sz1 = 768ULL << 20;
    const u64 sz2 = 768ULL << 20;
    struct nv_rs_dmabuf_extent ext1 = { .bar1_phys = 0xe000000000ULL, .size = sz1 };
    struct nv_rs_dmabuf_extent ext2 = { .bar1_phys = 0xe000000000ULL + sz1, .size = sz2 };
    struct nv_rs_dmabuf_pin pin1 = { .gpu = 1, .offset = 0, .bytes = sz1, .bar1_deferred = NV_RS_DMABUF_BAR1_PLACED };
    struct nv_rs_dmabuf_pin pin2 = { .gpu = 1, .offset = sz1, .bytes = sz2, .bar1_deferred = NV_RS_DMABUF_BAR1_PLACED };

    struct dma_buf *db = nv_rs_dmabuf_export_create(&gpu, 0xaa, 0x11, 1, 2, sz1 + sz2, true, &ext1, 1, &pin1, 1);
    assert(!IS_ERR(db));

    /* Reserve + publish(false) must roll back fd and dmabuf. */
    struct nv_rs_dmabuf_pending pending = { 0 };
    int tmp_fd = nv_rs_dmabuf_reserve_fd(&pending, db);
    assert(tmp_fd >= 3);
    nv_rs_dmabuf_publish_fd(&pending, false);
    nv_rs_dmabuf_flush_unpins();
    assert(!nv_rs_dmabuf_any_live() && mock_unpin_locked_total_pins == 1);

    /* Recreate, reserve + publish(true). */
    mock_unpin_locked_total_pins = 0;
    db = nv_rs_dmabuf_export_create(&gpu, 0xaa, 0x11, 1, 2, sz1 + sz2, true, &ext1, 1, &pin1, 1);
    assert(!IS_ERR(db));
    int fd = nv_rs_dmabuf_reserve_fd(&pending, db);
    assert(fd >= 3);
    nv_rs_dmabuf_publish_fd(&pending, true);

    /* Attachment checks: non-peer2peer refused, non-revocable refused, revocable admitted. */
    struct dma_buf_attachment att = { .dmabuf = db, .dev = &importer_dev, .peer2peer = false, .revocable = true };
    assert(db->ops->attach(db, &att) == -EOPNOTSUPP);
    att.peer2peer = true;
    att.revocable = false;
    assert(db->ops->attach(db, &att) == -EOPNOTSUPP);
    assert(db->ops->pin(&att) == -EOPNOTSUPP);
    att.revocable = true;
    assert(db->ops->attach(db, &att) == 0);
    assert(db->ops->pin(&att) == 0);

    /* Incomplete batch cannot be mapped or mmapped yet (-EINVAL). */
    assert(PTR_ERR(db->ops->map_dma_buf(&att, DMA_BIDIRECTIONAL)) == -EINVAL);

    /* Wrong owner/index refused on append; valid second batch completes export. */
    assert(nv_rs_dmabuf_export_append_fd(fd, 0xbb, 0x11, 1, 2, 1, &ext2, 1, &pin2, 1) == -EINVAL);
    assert(nv_rs_dmabuf_export_append_fd(fd, 0xaa, 0x11, 1, 2, 0, &ext2, 1, &pin2, 1) == -EINVAL);
    assert(nv_rs_dmabuf_export_append_fd(fd, 0xaa, 0x11, 1, 2, 1, &ext2, 1, &pin2, 1) == 0);

    /* Mid-map dma_mapping_error on 2nd segment must unmap 1st segment and return -EIO! */
    mock_dma_map_res_calls = 0;
    mock_dma_unmap_res_calls = 0;
    mock_dma_fail_on_call = 2;
    assert(PTR_ERR(db->ops->map_dma_buf(&att, DMA_BIDIRECTIONAL)) == -EIO);
    assert(mock_dma_map_res_calls == 2 && mock_dma_unmap_res_calls == 1);
    mock_dma_fail_on_call = -1;

    /* Valid map coalesces 768 MiB + 768 MiB -> 1.5 GiB and splits into 1 GiB + 512 MiB (2 segments). */
    struct sg_table *sgt = db->ops->map_dma_buf(&att, DMA_BIDIRECTIONAL);
    assert(!IS_ERR(sgt) && sgt->nents == 2);
    assert(sg_dma_len(&sgt->sgl[0]) == (1U << 30));
    assert(sg_dma_len(&sgt->sgl[1]) == (512U << 20));
    db->ops->unmap_dma_buf(&att, sgt, DMA_BIDIRECTIONAL);

    /* CPU mmap requires VM_SHARED and maps with expected VM flags. */
    struct vm_area_struct vma = {
        .vm_start = 0x10000,
        .vm_end = 0x12000,
        .vm_flags = 0,
        .vm_pgoff = (unsigned long)(sz1 >> PAGE_SHIFT),
    };
    assert(db->ops->mmap(db, &vma) == -EINVAL);
    vma.vm_flags = VM_SHARED;
    assert(db->ops->mmap(db, &vma) == 0);
    assert((vma.vm_flags & (VM_IO | VM_PFNMAP | VM_DONTEXPAND | VM_DONTDUMP)) ==
           (VM_IO | VM_PFNMAP | VM_DONTEXPAND | VM_DONTDUMP));

    mock_close_fd(fd);
    nv_rs_dmabuf_flush_unpins();
    assert(!nv_rs_dmabuf_any_live() && mock_unpin_locked_total_pins == 2 && gpu.refcount == 1);

    /* Non-adjacent extents: faulting into the 2nd extent must resolve its disjoint BAR1 PFN. */
    struct nv_rs_dmabuf_extent gap_exts[2] = {
        { .bar1_phys = 0xe000010000ULL, .size = 0x2000ULL },
        { .bar1_phys = 0xe000500000ULL, .size = 0x2000ULL },
    };
    struct nv_rs_dmabuf_pin gap_pin = {
        .gpu = 1, .offset = 0, .bytes = 0x4000ULL, .bar1_deferred = NV_RS_DMABUF_BAR1_PLACED,
    };
    mock_unpin_locked_total_pins = 0;
    struct dma_buf *db_gap = nv_rs_dmabuf_export_create(
        &gpu, 0xaa, 0x12, 1, 1, 0x4000ULL, true, gap_exts, 2, &gap_pin, 1);
    assert(!IS_ERR(db_gap));
    struct vm_area_struct vma_gap = {
        .vm_start = 0x10000,
        .vm_end = 0x12000,
        .vm_flags = VM_SHARED,
        .vm_pgoff = 2,
    };
    assert(db_gap->ops->mmap(db_gap, &vma_gap) == 0);
    struct vm_fault vmf_gap = { .vma = &vma_gap, .address = 0x11000, .pgoff = 3 };
    mock_insert_pfn_calls = 0;
    assert(vma_gap.vm_ops->fault(&vmf_gap) == VM_FAULT_NOPAGE);
    assert(mock_insert_pfn_calls == 1 &&
           mock_last_inserted_pfn == ((0xe000500000ULL + PAGE_SIZE) >> PAGE_SHIFT));
    dma_buf_put(db_gap);
    nv_rs_dmabuf_flush_unpins();
    assert(!nv_rs_dmabuf_any_live() && mock_unpin_locked_total_pins == 1 && gpu.refcount == 1);
}

static void test_deferred_bar1_and_scoped_revocation(void)
{
    struct pci_dev gpu = make_gpu(0xe000000000ULL, 0x10000000ULL);
    struct device importer_dev = { .name = "0000:03:00.0", .is_pci = true };

    /* 1. Deferred BAR1 export with 0x2 split-retry + vm_open/vm_close refcounting. */
    struct nv_rs_dmabuf_extent vram_ext = { .bar1_phys = 0x8000ULL, .size = 0x4000ULL };
    struct nv_rs_dmabuf_pin def_pin = {
        .gpu = 2, .offset = 0x8000ULL, .bytes = 0x4000ULL,
        .bar1_deferred = NV_RS_DMABUF_BAR1_DEFERRED_DYNAMIC,
    };
    struct dma_buf *db_def = nv_rs_dmabuf_export_create(&gpu, 1, 2, 2, 1, 0x4000ULL, true, &vram_ext, 1, &def_pin, 1);
    assert(!IS_ERR(db_def));

    mock_bar1_split_retry = true;
    mock_bar1_map_calls = 0;
    mock_bar1_unmap_calls = 0;
    struct vm_area_struct vma = { .vm_start = 0x20000, .vm_end = 0x24000, .vm_flags = VM_SHARED, .vm_pgoff = 0 };
    assert(db_def->ops->mmap(db_def, &vma) == 0);
    assert(mock_bar1_map_calls == 2); /* 1st call returned 0x2 (too small), 2nd succeeded with cap=2 */
    /* Duplicate VMA via vm_open increments bar1_holds; first vm_close must NOT unmap yet. */
    vma.vm_ops->open(&vma);
    vma.vm_ops->close(&vma);
    assert(mock_bar1_unmap_calls == 0);
    vma.vm_ops->close(&vma);
    assert(mock_bar1_unmap_calls == 1 && mock_bar1_last_unmap_cookie == 0x9001ULL);
    mock_bar1_split_retry = false;

    /* Open a separate live VMA on db_def (keeping priv->placed active) and verify fault before revocation. */
    struct vm_area_struct vma_live = { .vm_start = 0x30000, .vm_end = 0x34000, .vm_flags = VM_SHARED, .vm_pgoff = 0 };
    assert(db_def->ops->mmap(db_def, &vma_live) == 0);
    struct vm_fault vmf_live = { .vma = &vma_live, .address = 0x30000, .pgoff = 0 };
    mock_insert_pfn_calls = 0;
    assert(vma_live.vm_ops->fault(&vmf_live) == VM_FAULT_NOPAGE);
    assert(mock_insert_pfn_calls == 1);

    /* 2. Three static exports: db_lo (busy) and db_free (free) inside [0, 0x100000), db_hi above 0x100000. */
    struct nv_rs_dmabuf_extent lo_ext = { .bar1_phys = 0xe000010000ULL, .size = 0x4000ULL };
    struct nv_rs_dmabuf_extent lo_ext2 = { .bar1_phys = 0xe000020000ULL, .size = 0x4000ULL };
    struct nv_rs_dmabuf_extent hi_ext = { .bar1_phys = 0xe000200000ULL, .size = 0x4000ULL };
    struct nv_rs_dmabuf_pin st_pin = { .gpu = 2, .offset = 0, .bytes = 0x4000ULL, .bar1_deferred = NV_RS_DMABUF_BAR1_PLACED };
    struct dma_buf *db_lo = nv_rs_dmabuf_export_create(&gpu, 1, 2, 2, 1, 0x4000ULL, true, &lo_ext, 1, &st_pin, 1);
    struct dma_buf *db_free = nv_rs_dmabuf_export_create(&gpu, 1, 3, 2, 1, 0x4000ULL, true, &lo_ext2, 1, &st_pin, 1);
    struct dma_buf *db_hi = nv_rs_dmabuf_export_create(&gpu, 1, 4, 2, 1, 0x4000ULL, true, &hi_ext, 1, &st_pin, 1);
    assert(!IS_ERR(db_lo) && !IS_ERR(db_free) && !IS_ERR(db_hi));

    /* revoke_dyn_bar1 revokes db_def only; open vma_live (still placed!) must now fault SIGBUS. */
    nv_rs_dmabuf_revoke_dyn_bar1(&gpu);
    assert(vma_live.vm_ops->fault(&vmf_live) == VM_FAULT_SIGBUS);
    assert(mock_insert_pfn_calls == 1);
    vma_live.vm_ops->close(&vma_live);

    struct dma_buf_attachment att_def = { .dmabuf = db_def, .dev = &importer_dev, .peer2peer = true, .revocable = true };
    struct dma_buf_attachment att_lo = { .dmabuf = db_lo, .dev = &importer_dev, .peer2peer = true, .revocable = true };
    struct dma_buf_attachment att_free = { .dmabuf = db_free, .dev = &importer_dev, .peer2peer = true, .revocable = true };
    struct dma_buf_attachment att_hi = { .dmabuf = db_hi, .dev = &importer_dev, .peer2peer = true, .revocable = true };
    assert(db_def->ops->attach(db_def, &att_def) == -ENODEV);
    assert(db_lo->ops->attach(db_lo, &att_lo) == 0);
    assert(db_free->ops->attach(db_free, &att_free) == 0);
    assert(db_hi->ops->attach(db_hi, &att_hi) == 0);

    /* revoke_bar1_above(0x100000) revokes db_hi only; db_lo and db_free stay live. */
    nv_rs_dmabuf_revoke_bar1_above(&gpu, 0x100000ULL);
    assert(db_hi->ops->attach(db_hi, &att_hi) == -ENODEV);
    assert(db_lo->ops->attach(db_lo, &att_lo) == 0);
    assert(db_free->ops->attach(db_free, &att_free) == 0);

    /* Map db_lo (listed first, contended) and db_free (listed second, uncontended);
     * revoke_pdev must invalidate uncontended db_free before blocking on db_lo. */
    struct sg_table *sgt_lo = db_lo->ops->map_dma_buf(&att_lo, DMA_BIDIRECTIONAL);
    struct sg_table *sgt_free = db_free->ops->map_dma_buf(&att_free, DMA_BIDIRECTIONAL);
    assert(!IS_ERR(sgt_lo) && !IS_ERR(sgt_free));
    db_lo->active_attach = &att_lo;
    db_lo->active_sgt = sgt_lo;
    db_lo->resv->contend_trylock = true; /* exercise blocking dma_resv_lock second pass */
    db_free->active_attach = &att_free;
    db_free->active_sgt = sgt_free;
    db_free->resv->contend_trylock = false; /* invalidated on first trylock pass */

    struct nv_rs_dmabuf_removal removal;
    mock_invalidate_calls = 0;
    mock_invalidate_order_len = 0;
    nv_rs_dmabuf_revoke_pdev(&gpu, &removal);
    assert(mock_invalidate_calls == 2 && mock_invalidate_order_len == 2);
    assert(mock_invalidate_trylock_order[0] == 1 && mock_invalidate_trylock_order[1] == 2);
    assert(db_lo->file->f_mapping->zapped == 1 && db_lo->resv->wait_calls == 1);
    assert(db_free->file->f_mapping->zapped == 1 && db_free->resv->wait_calls == 1);
    /* New export during removal is refused with -ENODEV. */
    assert(PTR_ERR(nv_rs_dmabuf_export_bar1(&gpu, 0, 4096)) == -ENODEV);

    /* drop_pdev_pins drops all 4 revoked exports' pins under RM API lock. */
    mock_unpin_locked_total_pins = 0;
    nv_rs_rmapi_node_lock();
    nv_rs_dmabuf_drop_pdev_pins(&gpu);
    nv_rs_rmapi_node_unlock();
    assert(mock_unpin_locked_total_pins == 4);

    nv_rs_dmabuf_removal_done(&removal);

    dma_buf_put(db_def);
    dma_buf_put(db_hi);
    dma_buf_put(db_free);
    dma_buf_put(db_lo);
    nv_rs_dmabuf_flush_unpins();
    assert(!nv_rs_dmabuf_any_live() && gpu.refcount == 1);
}

static void test_dmabuf_runtime_bar1_static_window(void)
{
    struct pci_dev gpu = make_gpu(0xe000000000ULL, 0x100000ULL);
    struct device importer_dev = { .name = "0000:04:00.0", .is_pci = true };
    struct nv_rs_dmabuf_extent rt_ext = { .bar1_phys = 0x20000000ULL, .size = 0x4000ULL };
    struct nv_rs_dmabuf_extent st_ext = { .bar1_phys = 0xe000010000ULL, .size = 0x4000ULL };
    struct nv_rs_dmabuf_pin rt_pin = { .gpu = 2, .offset = 0, .bytes = 0x4000ULL, .bar1_deferred = NV_RS_DMABUF_BAR1_PLACED, .runtime_bar1 = 1 };
    struct nv_rs_dmabuf_pin st_pin = { .gpu = 2, .offset = 0, .bytes = 0x4000ULL, .bar1_deferred = NV_RS_DMABUF_BAR1_PLACED };
    struct nv_rs_dmabuf_removal removal;

    /* A runtime-window pin is refused while the static window is not live. */
    mock_has_static_limit = false;
    assert(IS_ERR(nv_rs_dmabuf_export_create(&gpu, 1, 2, 2, 1, 0x4000ULL, true, &rt_ext, 1, &rt_pin, 1)));

    mock_has_static_limit = true;
    mock_static_limit = 0x100000ULL;
    struct dma_buf *db_rt = nv_rs_dmabuf_export_create(&gpu, 1, 2, 2, 1, 0x4000ULL, true, &rt_ext, 1, &rt_pin, 1);
    struct dma_buf *db_st = nv_rs_dmabuf_export_create(&gpu, 1, 3, 2, 1, 0x4000ULL, true, &st_ext, 1, &st_pin, 1);
    assert(!IS_ERR(db_rt) && !IS_ERR(db_st));

    /* Retiring the dynamic BAR1 revokes the runtime-window export; the plain static export stays live. */
    nv_rs_dmabuf_revoke_dyn_bar1(&gpu);
    struct dma_buf_attachment att_rt = { .dmabuf = db_rt, .dev = &importer_dev, .peer2peer = true, .revocable = true };
    struct dma_buf_attachment att_st = { .dmabuf = db_st, .dev = &importer_dev, .peer2peer = true, .revocable = true };
    assert(db_rt->ops->attach(db_rt, &att_rt) == -ENODEV);
    assert(db_st->ops->attach(db_st, &att_st) == 0);

    mock_has_static_limit = false;
    nv_rs_dmabuf_revoke_pdev(&gpu, &removal);
    nv_rs_rmapi_node_lock();
    nv_rs_dmabuf_drop_pdev_pins(&gpu);
    nv_rs_rmapi_node_unlock();
    nv_rs_dmabuf_removal_done(&removal);

    dma_buf_put(db_rt);
    dma_buf_put(db_st);
    nv_rs_dmabuf_flush_unpins();
    assert(!nv_rs_dmabuf_any_live() && gpu.refcount == 1);
    mock_static_limit = 0;
}

static void test_p2p_page_tables(void)
{
    struct pci_dev gpu = make_gpu(0xe000000000ULL, 0x100000ULL);
    struct nv_rs_p2p_page_table *pt = NULL;

    assert(nv_rs_p2p_get_pages(NULL, 0, NV_RS_P2P_PAGE_SIZE_64KB, &pt) == -EINVAL);
    assert(nv_rs_p2p_get_pages(&gpu, 0, 0, &pt) == -EINVAL);
    assert(nv_rs_p2p_get_pages(&gpu, 4096, NV_RS_P2P_PAGE_SIZE_64KB, &pt) == -EINVAL);
    assert(nv_rs_p2p_get_pages(&gpu, 0, 4096, &pt) == -EINVAL);
    assert(nv_rs_p2p_get_pages(&gpu, 0x100000ULL, NV_RS_P2P_PAGE_SIZE_64KB, &pt) == -ERANGE);
    assert(nv_rs_p2p_free_page_table(NULL) == -EINVAL);

    mock_gtt_evict = true;
    assert(nv_rs_p2p_get_pages(&gpu, 0, NV_RS_P2P_PAGE_SIZE_64KB, &pt) == -EOPNOTSUPP);
    mock_gtt_evict = false;

    /* OOM on 3rd page allocation unwinds earlier allocations with 0 leaks. */
    mock_alloc_seq = 0;
    mock_fail_alloc_at = 4; /* pt(1), pages[](2), page[0](3), page[1](4 -> FAIL) */
    assert(nv_rs_p2p_get_pages(&gpu, 0, 3 * NV_RS_P2P_PAGE_SIZE_64KB, &pt) == -ENOMEM);
    assert(mock_live_allocs == 0);
    mock_fail_alloc_at = -1;

    assert(nv_rs_p2p_get_pages(&gpu, NV_RS_P2P_PAGE_SIZE_64KB, 3 * NV_RS_P2P_PAGE_SIZE_64KB, &pt) == 0);
    assert(pt != NULL && pt->version == 0x00010000u && pt->page_size == NV_RS_P2P_PAGE_SIZE_64KB && pt->entries == 3);
    for (u32 i = 0; i < 3; i++) {
        assert(pt->pages[i]->physical_address == 0xe000000000ULL + (i + 1ULL) * NV_RS_P2P_PAGE_SIZE_64KB);
        assert(pt->pages[i]->registers_volatile == 0);
    }
    assert(nv_rs_p2p_put_pages(pt) == 0);
    assert(mock_live_allocs == 0);
}

int main(void)
{
    assert(nv_rs_dmabuf_topo_check_override() == 0);
    test_raw_bar1_export_and_pm();
    test_multibatch_sg_coalesce_split_and_mmap();
    test_deferred_bar1_and_scoped_revocation();
    test_dmabuf_runtime_bar1_static_window();
    test_p2p_page_tables();
    assert(mock_live_allocs == 0);
    assert(mock_mutex_depth == 0);
    assert(mock_rmapi_lock_depth == 0);
    puts("OK");
    return 0;
}
"""


def _write_mock_headers(inc_dir: Path) -> None:
    linux_dir = inc_dir / "linux"
    linux_dir.mkdir(parents=True)
    headers = {
        "atomic.h": MOCK_ATOMIC_H,
        "kref.h": (
            "#ifndef _MOCK_LINUX_KREF_H\n"
            "#define _MOCK_LINUX_KREF_H\n"
            "#include <linux/atomic.h>\n"
            "struct kref { atomic_t refcount; };\n"
            "static inline void kref_init(struct kref *k) { atomic_set(&k->refcount, 1); }\n"
            "static inline void kref_get(struct kref *k) { atomic_inc(&k->refcount); }\n"
            "static inline int kref_put(struct kref *k, void (*rel)(struct kref *))\n"
            "{ if (atomic_dec_and_test(&k->refcount)) { rel(k); return 1; } return 0; }\n"
            "#endif\n"
        ),
        "completion.h": (
            "#ifndef _MOCK_LINUX_COMPLETION_H\n"
            "#define _MOCK_LINUX_COMPLETION_H\n"
            "#include <linux/types.h>\n"
            "struct completion { unsigned int done; };\n"
            "static inline void init_completion(struct completion *x) { x->done = 0; }\n"
            "static inline void complete(struct completion *x) { x->done++; }\n"
            "static inline void complete_all(struct completion *x) { x->done = ~0U; }\n"
            "static inline unsigned long wait_for_completion_timeout(struct completion *x, unsigned long t)\n"
            "{ (void)t; return x->done ? 1UL : 0UL; }\n"
            "#endif\n"
        ),
        "mm_types.h": (
            "#ifndef _MOCK_LINUX_MM_TYPES_H\n"
            "#define _MOCK_LINUX_MM_TYPES_H\n"
            "#include <linux/types.h>\n"
            "struct mm_struct { int dummy; };\n"
            "#endif\n"
        ),
        "dma-buf.h": MOCK_DMA_BUF_H,
        "dma-mapping.h": MOCK_DMA_MAPPING_H,
        "dma-resv.h": MOCK_DMA_RESV_H,
        "err.h": MOCK_ERR_H,
        "file.h": MOCK_FILE_H,
        "fs.h": MOCK_FS_H,
        "list.h": MOCK_LIST_H,
        "mm.h": MOCK_MM_H,
        "module.h": MOCK_MODULE_H,
        "mutex.h": MOCK_MUTEX_H,
        "pci-p2pdma.h": MOCK_PCI_P2PDMA_H,
        "pci.h": MOCK_PCI_H,
        "pm_runtime.h": MOCK_EMPTY_H,
        "sched.h": (
            "#ifndef _MOCK_LINUX_SCHED_H\n"
            "#define _MOCK_LINUX_SCHED_H\n"
            "#include <linux/types.h>\n"
            "#endif\n"
        ),
        "scatterlist.h": MOCK_SCATTERLIST_H,
        "slab.h": MOCK_SLAB_H,
        "spinlock.h": MOCK_SPINLOCK_H,
        "types.h": MOCK_TYPES_H,
        "version.h": MOCK_VERSION_H,
        "vmalloc.h": MOCK_EMPTY_H,
        "wait.h": MOCK_WAIT_H,
        "workqueue.h": MOCK_WORKQUEUE_H,
    }
    for name, content in headers.items():
        (linux_dir / name).write_text(content, encoding="utf-8")


class DmabufP2pHostTests(unittest.TestCase):
    def test_dmabuf_p2p_export_map_mmap_revoke_and_p2p(self) -> None:
        compiler = shutil.which("cc")
        if not compiler:
            self.skipTest("requires cc")
        with tempfile.TemporaryDirectory() as tmp:
            td = Path(tmp)
            inc_dir = td / "include"
            _write_mock_headers(inc_dir)
            harness = td / "harness.c"
            harness.write_text(HARNESS_C, encoding="utf-8")
            binary = td / "dmabuf_p2p_test"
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
                "-Wno-unused-parameter",
                "-DCONFIG_PCI_P2PDMA=1",
                "-DNV_RS_GPL_DMABUF=1",
                "-DNV_RS_HAVE_DMABUF_ATTACH_REVOCABLE=1",
                "-DNV_RS_HAVE_DMABUF_INVALIDATE_MAPPINGS=1",
                "-DNV_RS_HAVE_DMA_RESV_USAGE=1",
                "-I",
                str(inc_dir),
                "-I",
                str(NVIDIA_DIR),
                str(DMABUF_C),
                str(harness),
                "-o",
                str(binary),
            ]
            subprocess.run(cmd, check=True, timeout=SUBPROCESS_TIMEOUT)
            res = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=SUBPROCESS_TIMEOUT)
            self.assertEqual(res.stdout.strip(), "OK")

    def test_dmabuf_p2p_default_backend_compiles(self) -> None:
        # Without NV_RS_GPL_DMABUF the Linux dma-buf backend is replaced by -EOPNOTSUPP stubs.
        # Compile only: the stubs must build with the same mocks and -Werror.
        compiler = shutil.which("cc")
        if not compiler:
            self.skipTest("requires cc")
        with tempfile.TemporaryDirectory() as tmp:
            td = Path(tmp)
            inc_dir = td / "include"
            _write_mock_headers(inc_dir)
            obj = td / "dmabuf_p2p_default.o"
            cmd = [
                compiler,
                "-std=gnu11",
                "-O2",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-Wmissing-prototypes",
                "-Wstrict-prototypes",
                "-Wno-unused-parameter",
                "-DCONFIG_PCI_P2PDMA=1",
                "-I",
                str(inc_dir),
                "-I",
                str(NVIDIA_DIR),
                "-c",
                str(DMABUF_C),
                "-o",
                str(obj),
            ]
            subprocess.run(cmd, check=True, timeout=SUBPROCESS_TIMEOUT)
            # The stubs return -EOPNOTSUPP without any dma-buf call: no dma_buf_* symbol may be left undefined.
            nm = shutil.which("nm")
            if nm:
                undefined = subprocess.run([nm, "-u", str(obj)], capture_output=True, text=True,
                                           check=True, timeout=SUBPROCESS_TIMEOUT).stdout
                self.assertNotIn("dma_buf_", undefined)


if __name__ == "__main__":
    unittest.main()
