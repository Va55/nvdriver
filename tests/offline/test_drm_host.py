#!/usr/bin/env python3
"""Host C unit tests compiling unmodified kernel-open/nvidia-drm/nvidia_rs_drm.c.

Compiles the real standalone DRM/KMS/GEM/PRIME/Syncobj driver TU against real
repo headers (nv_rs_kms_abi.h, nv_rs_trace_emit.h) and mock Linux/DRM headers
with -Wall -Wextra -Werror -UNDEBUG, and exercises:
  1. Module init/exit, compat_drm_name toggle, placeholder->live GPU
     replacement, KMS callbacks (suspend/resume/hotplug/vblank/remove).
  2. Core DRM_IOCTL_NVIDIA_* queries (dev_info, client_cap, unique_id, dmabuf/
     fence supported, CRC32/V2, dpy<->connector, grant/revoke permissions),
     DRM master set/drop, and file open/postclose.
  3. GEM lifecycle (NVKMS vidmem/sysmem and usermemory), mmap + BAR1 WC
     fault & revocation, fbdev_ttm revocable BAR1 vmap/vunmap, pin/sg_table,
     and GPU-removal KMS detach (disown sysmem vs free vidmem).
  4. SEMSURF fence context creation, waiter firing, timeout force-complete,
     fence wait callback & signal, dma_resv attach, syncobj timeline export
     (SD-14 chain cleanup), syncobj_get_syncfd (point matching + SD-14 stub).
  5. Framebuffer validation (modifiers and 64B pitch), dumb buffer routing
     (fbdev_ttm dynamic-BAR1 sysmem retry), primary/cursor plane atomic_check,
     async cursor move, connector detect/EDID/mode_valid (pre-C97D 31-bit pclk
     limit), and CRTC vblank.
"""

from __future__ import annotations

import pathlib
import subprocess
import sys
import tempfile
import textwrap
import unittest

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO_ROOT / "tests" / "vm"))
from cc_helper import cc_cmd, run_probe  # noqa: E402

MOCK_HEADERS: dict[str, str] = {
    "mock_drm_state.h": textwrap.dedent(
        r"""
        #ifndef MOCK_DRM_STATE_H
        #define MOCK_DRM_STATE_H

        #include <assert.h>
        #include <asm-generic/errno.h>
        #include <asm-generic/ioctl.h>
        #include <limits.h>
        #include <stdarg.h>
        #include <stdbool.h>
        #include <stddef.h>
        #include <stdint.h>
        #include <stdio.h>
        #include <stdlib.h>
        #include <string.h>
        #include <sys/types.h>

        typedef uint8_t u8;
        typedef uint16_t u16;
        typedef uint32_t u32;
        typedef unsigned long long u64;
        typedef int8_t s8;
        typedef int16_t s16;
        typedef int32_t s32;
        typedef long long s64;
        typedef u64 dma_addr_t;
        typedef u64 phys_addr_t;
        typedef unsigned long vm_flags_t;
        typedef unsigned int vm_fault_t;
        typedef unsigned int gfp_t;
        typedef u16 umode_t;

        #define __user
        #define __iomem
        #define __init
        #define __exit
        #define __aligned(x) __attribute__((aligned(x)))
        #define likely(x) __builtin_expect(!!(x), 1)
        #define unlikely(x) __builtin_expect(!!(x), 0)
        #define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
        #define BIT(n) (1UL << (n))
        #define PAGE_SHIFT 12
        #define PAGE_SIZE (1UL << PAGE_SHIFT)
        #define PAGE_MASK (~(PAGE_SIZE - 1UL))
        #define ALIGN(x, a) (((x) + ((a) - 1)) & ~((__typeof__(x))((a) - 1)))
        #define PAGE_ALIGN(x) ALIGN((x), PAGE_SIZE)
        #define DIV_ROUND_UP(n, d) (((n) + (d) - 1) / (d))
        #define DIV_ROUND_UP_ULL(n, d) (((u64)(n) + (u64)(d) - 1ULL) / (u64)(d))
        #define SZ_1G (1ULL << 30)
        #define READ_ONCE(x) (*(volatile __typeof__(x) *)&(x))
        #define WRITE_ONCE(x, v) (*(volatile __typeof__(x) *)&(x) = (v))
        #define cmpxchg(ptr, old, new_val) ({ \
            __typeof__(*(ptr)) _old = (old); \
            __typeof__(*(ptr)) _cur = *(ptr); \
            if (_cur == _old) *(ptr) = (new_val); \
            _cur; \
        })
        #define min(a, b) ((a) < (b) ? (a) : (b))
        #define max(a, b) ((a) > (b) ? (a) : (b))
        #define min_t(type, a, b) ((type)(a) < (type)(b) ? (type)(a) : (type)(b))
        #define container_of(ptr, type, member) \
            ((type *)((char *)(ptr) - offsetof(type, member)))
        #define check_mul_overflow(a, b, d) __builtin_mul_overflow((a), (b), (d))
        #define check_add_overflow(a, b, d) __builtin_add_overflow((a), (b), (d))
        #define U32_MAX (~0U)
        #define U64_MAX (~0ULL)
        #define S32_MAX ((s32)0x7fffffff)
        #define LONG_MAX __LONG_MAX__
        #define HZ 1000

        #define KERNEL_VERSION(a, b, c) (((a) << 16) + ((b) << 8) + (c))
        #define LINUX_VERSION_CODE KERNEL_VERSION(6, 12, 0)
        #define NV_RS_KBUILD_PROBED 1
        #define NV_RS_HAVE_LINUX_IOSYS_MAP_H 1
        #define NV_RS_HAVE_DRM_IOSYS_MAP 1
        #define NV_RS_HAVE_LINUX_APERTURE_H 1
        #define NV_RS_HAVE_DRM_FBDEV_TTM_H 1
        #define NV_RS_HAVE_DRM_FB_CREATE_FORMAT_INFO 1
        #define NV_RS_HAVE_DRM_EDID_READ_CUSTOM 1
        #define NV_RS_HAVE_DRM_DISPLAY_INFO_HAS_AUDIO 1
        #define NV_RS_HAVE_DMA_RESV_RESERVE_FENCES 1
        #define NV_RS_HAVE_DMA_RESV_ADD_FENCE 1
        #define NV_RS_HAVE_DMA_FENCE_INIT64 1
        #define NV_RS_HAVE_VM_FLAGS_SET 1
        #define NV_RS_HAVE_MODULE_IMPORT_NS_STR 1
        #define DRM_FBDEV_TTM_DRIVER_OPS .fbdev_probe = mock_drm_fbdev_probe

        #define ERESTARTSYS 512
        #define GFP_KERNEL 0x1u
        #define GFP_NOWAIT 0x2u
        #define __GFP_ZERO 0x4u
        #define __GFP_NOWARN 0x8u
        #define WQ_UNBOUND 0x2u
        enum dma_data_direction {
            DMA_BIDIRECTIONAL = 0,
            DMA_TO_DEVICE = 1,
            DMA_FROM_DEVICE = 2,
            DMA_NONE = 3,
        };
        #define FOLL_WRITE 0x1u
        #define FOLL_LONGTERM 0x2u
        #define O_CLOEXEC 02000000
        #define RLIMIT_MEMLOCK 8

        #define VM_READ       0x00000001UL
        #define VM_WRITE      0x00000002UL
        #define VM_SHARED     0x00000008UL
        #define VM_IO         0x00004000UL
        #define VM_DONTEXPAND 0x00040000UL
        #define VM_PFNMAP     0x00000400UL
        #define VM_DONTDUMP   0x04000000UL
        #define VM_MAP        0x00000004UL
        #define VM_FAULT_SIGBUS 0x0002u
        #define VM_FAULT_NOPAGE 0x0100u

        #define PCI_VENDOR_ID_NVIDIA 0x10de
        #define PCI_ANY_ID (~0u)
        #define PCI_BASE_CLASS_DISPLAY 0x03
        #define PCI_SLOT(devfn) (((devfn) >> 3) & 0x1f)

        #define CAP_IPC_LOCK  14
        #define CAP_SYS_ADMIN 21

        #define MAX_ERRNO 4095
        static inline void *ERR_PTR(long error) { return (void *)(intptr_t)error; }
        static inline long PTR_ERR(const void *ptr) { return (long)(intptr_t)ptr; }
        static inline bool IS_ERR(const void *ptr) {
            return (uintptr_t)ptr >= (uintptr_t)-MAX_ERRNO;
        }
        static inline bool IS_ERR_OR_NULL(const void *ptr) {
            return !ptr || IS_ERR(ptr);
        }
        static inline void *ERR_CAST(const void *ptr) { return (void *)ptr; }
        static inline int WARN_ON(int cond) { return cond ? 1 : 0; }

        #define pr_info(fmt, ...) do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
        #define pr_warn(fmt, ...) pr_info(fmt, ##__VA_ARGS__)
        #define pr_warn_ratelimited(fmt, ...) pr_info(fmt, ##__VA_ARGS__)
        #define pr_err(fmt, ...) pr_info(fmt, ##__VA_ARGS__)
        #define pr_err_ratelimited(fmt, ...) pr_info(fmt, ##__VA_ARGS__)
        #define pr_debug(fmt, ...) pr_info(fmt, ##__VA_ARGS__)

        /* Module macros exposing static params and init/exit */
        #define MODULE_IMPORT_NS(ns)
        #define MODULE_LICENSE(l)
        #define MODULE_DESCRIPTION(d)
        #define MODULE_PARM_DESC(name, desc)
        #define module_param(name, type, perm) \
            __typeof__(name) *mock_param_##name(void) { return &name; }
        #define module_init(fn) int mock_drm_module_init(void) { return fn(); }
        #define module_exit(fn) void mock_drm_module_exit(void) { fn(); }

        /* ---- Lists ---- */
        struct list_head { struct list_head *next, *prev; };
        #define LIST_HEAD_INIT(name) { &(name), &(name) }
        #define LIST_HEAD(name) struct list_head name = LIST_HEAD_INIT(name)
        static inline void INIT_LIST_HEAD(struct list_head *list) {
            list->next = list; list->prev = list;
        }
        static inline bool list_empty(const struct list_head *head) {
            return head->next == head;
        }
        static inline void __list_add(struct list_head *n, struct list_head *prev, struct list_head *next) {
            next->prev = n; n->next = next; n->prev = prev; prev->next = n;
        }
        static inline void list_add(struct list_head *n, struct list_head *head) {
            __list_add(n, head, head->next);
        }
        static inline void list_add_tail(struct list_head *n, struct list_head *head) {
            __list_add(n, head->prev, head);
        }
        static inline void list_del(struct list_head *entry) {
            entry->next->prev = entry->prev; entry->prev->next = entry->next;
            entry->next = entry; entry->prev = entry;
        }
        static inline void list_del_init(struct list_head *entry) { list_del(entry); }
        static inline void list_move_tail(struct list_head *entry, struct list_head *head) {
            list_del(entry); list_add_tail(entry, head);
        }
        static inline void list_splice_init(struct list_head *list, struct list_head *head) {
            if (!list_empty(list)) {
                struct list_head *first = list->next, *last = list->prev, *at = head->next;
                first->prev = head; head->next = first;
                last->next = at; at->prev = last;
                INIT_LIST_HEAD(list);
            }
        }
        #define list_entry(ptr, type, member) container_of(ptr, type, member)
        #define list_first_entry(ptr, type, member) list_entry((ptr)->next, type, member)
        #define list_first_entry_or_null(ptr, type, member) \
            (!list_empty(ptr) ? list_first_entry(ptr, type, member) : NULL)
        #define list_next_entry(pos, member) list_entry((pos)->member.next, __typeof__(*(pos)), member)
        #define list_for_each_entry(pos, head, member) \
            for (pos = list_first_entry(head, __typeof__(*(pos)), member); \
                 &pos->member != (head); \
                 pos = list_next_entry(pos, member))
        #define list_for_each_entry_safe(pos, n, head, member) \
            for (pos = list_first_entry(head, __typeof__(*(pos)), member), \
                 n = list_next_entry(pos, member); \
                 &pos->member != (head); \
                 pos = n, n = list_next_entry(n, member))

        /* ---- Atomics, Refcounts, Locks, Completion, Workqueues, SRCU ---- */
        typedef struct { int counter; } atomic_t;
        typedef struct { s64 counter; } atomic64_t;
        typedef struct { atomic_t refs; } refcount_t;
        #define ATOMIC_INIT(i) { (i) }
        #define ATOMIC64_INIT(i) { (i) }
        static inline int atomic_read(const atomic_t *v) { return READ_ONCE(v->counter); }
        static inline void atomic_set(atomic_t *v, int i) { WRITE_ONCE(v->counter, i); }
        static inline int atomic_cmpxchg(atomic_t *v, int old, int n) {
            int cur = v->counter;
            if (cur == old) v->counter = n;
            return cur;
        }
        static inline int atomic_xchg(atomic_t *v, int n) {
            int cur = v->counter; v->counter = n; return cur;
        }
        static inline s64 atomic64_read(const atomic64_t *v) { return READ_ONCE(v->counter); }
        static inline void atomic64_set(atomic64_t *v, s64 i) { WRITE_ONCE(v->counter, i); }
        static inline s64 atomic64_inc_return(atomic64_t *v) { return ++v->counter; }
        static inline s64 atomic64_add_return(s64 i, atomic64_t *v) { v->counter += i; return v->counter; }
        static inline void atomic64_sub(s64 i, atomic64_t *v) { v->counter -= i; }
        static inline s64 atomic64_xchg(atomic64_t *v, s64 n) {
            s64 cur = v->counter; v->counter = n; return cur;
        }
        static inline void refcount_set(refcount_t *r, int n) { atomic_set(&r->refs, n); }
        static inline void refcount_inc(refcount_t *r) {
            assert(atomic_read(&r->refs) > 0);
            r->refs.counter++;
        }
        static inline void refcount_dec(refcount_t *r) {
            assert(atomic_read(&r->refs) > 0);
            r->refs.counter--;
        }
        static inline bool refcount_dec_and_test(refcount_t *r) {
            assert(atomic_read(&r->refs) > 0);
            return --r->refs.counter == 0;
        }
        struct kref { refcount_t refcount; };
        static inline void kref_init(struct kref *k) { refcount_set(&k->refcount, 1); }
        static inline void kref_get(struct kref *k) { refcount_inc(&k->refcount); }
        static inline int kref_get_unless_zero(struct kref *k) {
            if (atomic_read(&k->refcount.refs) == 0)
                return 0;
            refcount_inc(&k->refcount);
            return 1;
        }
        static inline int kref_put(struct kref *k, void (*release)(struct kref *)) {
            if (refcount_dec_and_test(&k->refcount)) {
                release(k);
                return 1;
            }
            return 0;
        }

        struct mutex { int locked; const char *name; };
        #define DEFINE_MUTEX(x) struct mutex x = { 0, #x }
        static inline void mutex_init(struct mutex *m) { m->locked = 0; m->name = "dyn"; }
        static inline void mutex_destroy(struct mutex *m) { assert(m->locked == 0); }

        typedef struct { int locked; } spinlock_t;
        #define DEFINE_SPINLOCK(x) spinlock_t x = { 0 }
        static inline void spin_lock_init(spinlock_t *l) { l->locked = 0; }
        #define lockdep_assert_held(l) do { (void)(l); } while (0)

        struct completion { unsigned int done; };
        static inline void init_completion(struct completion *c) { c->done = 0; }
        static inline void complete(struct completion *c) { c->done++; }
        static inline void complete_all(struct completion *c) { c->done = 1; }
        static inline bool completion_done(struct completion *c) { return c->done != 0; }
        static inline void wait_for_completion(struct completion *c) { assert(c->done != 0); }
        static inline unsigned long wait_for_completion_timeout(struct completion *c, unsigned long t) {
            return c->done ? (t ? t : 1UL) : 0UL;
        }
        static inline long wait_for_completion_interruptible_timeout(struct completion *c, unsigned long t) {
            (void)t;
            return c->done ? 1L : 0L;
        }

        typedef struct { int wakes; } wait_queue_head_t;
        #define DECLARE_WAIT_QUEUE_HEAD(x) wait_queue_head_t x = { 0 }
        static inline void init_waitqueue_head(wait_queue_head_t *q) { q->wakes = 0; }
        static inline void wake_up(wait_queue_head_t *q) { q->wakes++; }
        static inline void wake_up_all(wait_queue_head_t *q) { q->wakes++; }
        #define wait_event(wq, cond) do { assert(cond); (void)(wq); } while (0)
        #define wait_event_timeout(wq, cond, timeout) ({ (void)(wq); (cond) ? ((timeout) ? (timeout) : 1UL) : 0UL; })

        struct srcu_struct { int readers; };
        #define DEFINE_STATIC_SRCU(name) static struct srcu_struct name = { 0 }
        static inline void rcu_read_lock(void) {}
        static inline void rcu_read_unlock(void) {}

        struct work_struct;
        typedef void (*work_func_t)(struct work_struct *work);
        struct work_struct { work_func_t func; };
        struct delayed_work { struct work_struct work; };
        struct workqueue_struct { int id; };
        extern struct workqueue_struct *system_wq;
        extern struct workqueue_struct *system_unbound_wq;
        #define INIT_WORK(w, f) do { (w)->func = (f); } while (0)
        #define DECLARE_WORK(n, f) struct work_struct n = { .func = (f) }
        #define INIT_DELAYED_WORK(dw, f) do { (dw)->work.func = (f); } while (0)

        /* ---- Basic kernel structs ---- */
        typedef struct { u64 pgprot; } pgprot_t;
        #define pgprot_val(x) ((x).pgprot)
        #define __pgprot(x) ((pgprot_t){ (x) })
        #define PAGE_KERNEL __pgprot(0x1ULL)
        static inline pgprot_t pgprot_writecombine(pgprot_t p) { return __pgprot(p.pgprot | 0x10ULL); }
        static inline pgprot_t pgprot_noncached(pgprot_t p) { return __pgprot(p.pgprot | 0x20ULL); }

        #define DMA_ATTR_SKIP_CPU_SYNC (1UL << 5)

        struct page {
            void *addr;
            u64 pfn;
            int refs;
        };
        struct scatterlist {
            dma_addr_t dma_address;
            unsigned int dma_length;
            unsigned int length;
            struct page *page;
        };
        struct sg_table {
            struct scatterlist *sgl;
            unsigned int nents;
            unsigned int orig_nents;
        };
        #define sg_dma_address(sg) ((sg)->dma_address)
        #define sg_dma_len(sg) ((sg)->dma_length)
        static inline void sg_set_page(struct scatterlist *sg, struct page *page,
                                       unsigned int len, unsigned int offset) {
            (void)offset;
            sg->page = page;
            sg->length = len;
        }
        #define for_each_sg(sgl, sg, nr, i) \
            for ((i) = 0, (sg) = (sgl); (i) < (nr); (i)++, (sg)++)
        #define for_each_sgtable_sg(sgt, sg, i) \
            for_each_sg((sgt)->sgl, sg, (sgt)->orig_nents, i)

        struct bus_type { const char *name; };
        extern struct bus_type pci_bus_type;

        struct device {
            struct bus_type *bus;
            int refs;
        };
        struct pci_bus { unsigned char number; int domain_nr; };
        struct pci_dev {
            struct device dev;
            struct pci_bus *bus;
            unsigned int devfn;
            u32 class;
            int refs;
        };
        #define to_pci_dev(d) container_of(d, struct pci_dev, dev)
        static inline int pci_domain_nr(struct pci_bus *bus) { return bus ? bus->domain_nr : 0; }

        struct platform_device {
            struct device dev;
            char name[32];
        };

        struct module { int refs; };
        struct address_space { int dummy; };
        struct inode { struct address_space *i_mapping; };
        struct file;
        struct vm_area_struct;
        struct file_operations {
            int (*mmap)(struct file *, struct vm_area_struct *);
        };
        struct file {
            const struct file_operations *f_op;
            void *private_data;
            int refs;
        };
        struct mm_struct {
            int mmap_read_locks;
            int mm_count;
            int mm_users;
            atomic64_t pinned_vm;
        };
        struct task_struct {
            struct mm_struct *mm;
            struct task_struct *group_leader;
            int tgid;
            u64 start_time;
            u64 start_boottime;
            struct { int dummy; } *files;
        };
        struct vm_area_struct;
        struct vm_fault {
            struct vm_area_struct *vma;
            unsigned long pgoff;
            unsigned long address;
            struct page *page;
        };
        struct vm_operations_struct {
            vm_fault_t (*fault)(struct vm_fault *vmf);
            void (*open)(struct vm_area_struct *vma);
            void (*close)(struct vm_area_struct *vma);
        };
        struct vm_area_struct {
            unsigned long vm_start;
            unsigned long vm_end;
            unsigned long vm_pgoff;
            vm_flags_t vm_flags;
            pgprot_t vm_page_prot;
            const struct vm_operations_struct *vm_ops;
            void *vm_private_data;
        };

        struct iosys_map {
            union {
                void __iomem *vaddr_iomem;
                void *vaddr;
            };
            bool is_iomem;
        };
        static inline void iosys_map_set_vaddr(struct iosys_map *m, void *v) {
            m->vaddr = v; m->is_iomem = false;
        }
        static inline void iosys_map_set_vaddr_iomem(struct iosys_map *m, void __iomem *v) {
            m->vaddr_iomem = v; m->is_iomem = true;
        }
        static inline void iosys_map_clear(struct iosys_map *m) {
            m->vaddr = NULL; m->is_iomem = false;
        }

        /* ---- DMA-Fence / DMA-Resv / DMA-Buf / Sync-File ---- */
        struct dma_fence;
        struct dma_fence_ops {
            const char *(*get_driver_name)(struct dma_fence *fence);
            const char *(*get_timeline_name)(struct dma_fence *fence);
            void (*release)(struct dma_fence *fence);
            bool use_64bit_seqno;
        };
        struct dma_fence_cb;
        typedef void (*dma_fence_func_t)(struct dma_fence *fence, struct dma_fence_cb *cb);
        struct dma_fence_cb {
            struct list_head node;
            dma_fence_func_t func;
        };
        struct dma_fence {
            spinlock_t *lock;
            const struct dma_fence_ops *ops;
            u64 context;
            u64 seqno;
            int error;
            bool signaled;
            refcount_t refcount;
            struct list_head cb_list;
        };
        struct dma_fence_chain {
            struct dma_fence base;
            struct dma_fence *fence;
            u64 point;
        };
        enum dma_resv_usage {
            DMA_RESV_USAGE_WRITE = 0,
            DMA_RESV_USAGE_READ  = 1,
        };
        struct dma_resv {
            int locked;
            int attach_count;
            struct dma_fence *last_fence;
            enum dma_resv_usage last_usage;
        };
        struct dma_buf;
        struct dma_buf_attachment;
        struct dma_buf_ops {
            int (*attach)(struct dma_buf *, struct dma_buf_attachment *);
            void (*detach)(struct dma_buf *, struct dma_buf_attachment *);
            int (*pin)(struct dma_buf_attachment *);
            void (*unpin)(struct dma_buf_attachment *);
            struct sg_table *(*map_dma_buf)(struct dma_buf_attachment *, enum dma_data_direction);
            void (*unmap_dma_buf)(struct dma_buf_attachment *, struct sg_table *, enum dma_data_direction);
            void (*release)(struct dma_buf *);
            int (*mmap)(struct dma_buf *, struct vm_area_struct *);
            int (*vmap)(struct dma_buf *, struct iosys_map *);
            void (*vunmap)(struct dma_buf *, struct iosys_map *);
        };
        struct dma_buf_export_info {
            const char *exp_name;
            struct module *owner;
            const struct dma_buf_ops *ops;
            size_t size;
            int flags;
            struct dma_resv *resv;
            void *priv;
        };
        #define DEFINE_DMA_BUF_EXPORT_INFO(name) \
            struct dma_buf_export_info name = { .exp_name = "mock", .owner = THIS_MODULE }
        struct dma_buf {
            struct file *file;
            const struct dma_buf_ops *ops;
            size_t size;
            void *priv;
            int refs;
        };
        struct dma_buf_attachment {
            struct dma_buf *dmabuf;
            struct device *dev;
        };
        struct sync_file {
            struct file *file;
            struct dma_fence *fence;
        };

        /* ---- DRM Core Structs & Constants ---- */
        #define DRIVER_GEM              0x1u
        #define DRIVER_MODESET          0x2u
        #define DRIVER_RENDER           0x4u
        #define DRIVER_ATOMIC           0x8u
        #define DRIVER_SYNCOBJ          0x10u
        #define DRIVER_SYNCOBJ_TIMELINE 0x20u

        #define DRM_IOCTL_BASE 'd'
        #define DRM_COMMAND_BASE 0x40
        #define DRM_IO(nr) _IO(DRM_IOCTL_BASE, nr)
        #define DRM_IOR(nr, type) _IOR(DRM_IOCTL_BASE, nr, type)
        #define DRM_IOW(nr, type) _IOW(DRM_IOCTL_BASE, nr, type)
        #define DRM_IOWR(nr, type) _IOWR(DRM_IOCTL_BASE, nr, type)
        #define DRM_RENDER_ALLOW 0x1u
        #define DRM_MASTER       0x2u

        #define DRM_CLIENT_CAP_STEREO_3D        1
        #define DRM_CLIENT_CAP_UNIVERSAL_PLANES 2
        #define DRM_CLIENT_CAP_ATOMIC           3

        #define DRM_FORMAT_XRGB8888       0x34325258u
        #define DRM_FORMAT_ARGB8888       0x34325241u
        #define DRM_FORMAT_XBGR8888       0x34324258u
        #define DRM_FORMAT_ABGR8888       0x34324241u
        #define DRM_FORMAT_ABGR2101010    0x30334241u
        #define DRM_FORMAT_XBGR2101010    0x30334258u
        #define DRM_FORMAT_ABGR16161616F  0x48344241u
        #define DRM_FORMAT_XBGR16161616F  0x48344258u
        #define DRM_FORMAT_RGB565         0x36314752u

        #define DRM_FORMAT_MOD_LINEAR  0ULL
        #define DRM_FORMAT_MOD_INVALID 0x00ffffffffffffffULL
        #define DRM_FORMAT_MOD_NVIDIA_BLOCK_LINEAR_2D(c, s, g, k, h) \
            ((0x03ULL << 56) | (((u64)(c) & 0x7ULL) << 23) | (((u64)(s) & 0x1ULL) << 22) | \
             (((u64)(g) & 0x3ULL) << 20) | (((u64)(k) & 0xffULL) << 12) | 0x10ULL | ((u64)(h) & 0xfULL))

        #define DRM_MODE_FB_MODIFIERS (1u << 1)
        #define DRM_MODE_BLEND_PREMULTI 0
        #define DRM_MODE_CONNECTOR_DisplayPort 10
        #define DRM_MODE_CONNECTOR_HDMIA       11
        #define DRM_MODE_CONNECTOR_eDP         14
        #define DRM_MODE_CONNECTOR_DVID        3
        #define DRM_MODE_CONNECTOR_VGA         1
        #define DRM_MODE_ENCODER_DAC           1
        #define DRM_MODE_ENCODER_TMDS          2
        #define DRM_CONNECTOR_POLL_HPD         1
        #define DRM_PLANE_COMMIT_ACTIVE_ONLY   1
        #define DRM_MODE_FLAG_NHSYNC (1u << 1)
        #define DRM_MODE_FLAG_NVSYNC (1u << 3)
        #define DRM_MODE_PAGE_FLIP_ASYNC (1u << 1)

        enum drm_plane_type {
            DRM_PLANE_TYPE_OVERLAY = 0,
            DRM_PLANE_TYPE_PRIMARY = 1,
            DRM_PLANE_TYPE_CURSOR  = 2,
        };
        enum drm_connector_status {
            connector_status_connected = 1,
            connector_status_disconnected = 2,
            connector_status_unknown = 3,
        };
        enum drm_mode_status {
            MODE_OK = 0,
            MODE_CLOCK_HIGH = 1,
            MODE_CLOCK_LOW = 2,
        };

        struct drm_device;
        struct drm_file;
        struct drm_gem_object;
        struct drm_framebuffer;
        struct drm_crtc;
        struct drm_plane;
        struct drm_encoder;
        struct drm_connector;
        struct drm_atomic_state;
        struct drm_display_mode;

        struct drm_mode_object { u32 id; };
        struct drm_vma_offset_node { unsigned long start; };
        static inline unsigned long drm_vma_node_start(const struct drm_vma_offset_node *n) { return n->start; }
        static inline u64 drm_vma_node_offset_addr(const struct drm_vma_offset_node *n) {
            return (u64)n->start << PAGE_SHIFT;
        }

        struct drm_rect { int x1, y1, x2, y2; };
        struct drm_display_mode {
            int clock;
            u16 hdisplay, hsync_start, hsync_end, htotal;
            u16 vdisplay, vsync_start, vsync_end, vtotal;
            u32 flags;
        };

        struct drm_format_info {
            u32 format;
            u8 num_planes;
            u8 cpp[4];
            u8 hsub;
            u8 vsub;
        };

        struct drm_mode_fb_cmd2 {
            u32 fb_id;
            u32 width, height;
            u32 pixel_format;
            u32 flags;
            u32 handles[4];
            u32 pitches[4];
            u32 offsets[4];
            u64 modifier[4];
        };

        struct drm_mode_create_dumb {
            u32 height, width, bpp, flags;
            u32 handle, pitch;
            u64 size;
        };

        struct drm_minor { int index; };
        struct drm_file {
            struct file *filp;
            void *driver_priv;
            bool stereo_allowed;
            bool universal_planes;
            bool atomic;
            bool is_master;
        };

        struct drm_gem_object_funcs {
            void (*free)(struct drm_gem_object *obj);
            int (*open)(struct drm_gem_object *obj, struct drm_file *file);
            void (*close)(struct drm_gem_object *obj, struct drm_file *file);
            struct dma_buf *(*export)(struct drm_gem_object *obj, int flags);
            int (*pin)(struct drm_gem_object *obj);
            struct sg_table *(*get_sg_table)(struct drm_gem_object *obj);
            int (*vmap)(struct drm_gem_object *obj, struct iosys_map *map);
            void (*vunmap)(struct drm_gem_object *obj, struct iosys_map *map);
            int (*mmap)(struct drm_gem_object *obj, struct vm_area_struct *vma);
            const struct vm_operations_struct *vm_ops;
        };

        struct drm_gem_object {
            struct drm_device *dev;
            size_t size;
            const struct drm_gem_object_funcs *funcs;
            struct drm_vma_offset_node vma_node;
            struct dma_resv *resv;
            struct dma_resv _resv;
            struct dma_buf_attachment *import_attach;
            struct dma_buf *dma_buf;
            struct kref refcount;
            u32 handle;
        };

        struct drm_framebuffer_funcs {
            void (*destroy)(struct drm_framebuffer *fb);
            int (*create_handle)(struct drm_framebuffer *fb, struct drm_file *file_priv, unsigned int *handle);
        };
        struct drm_framebuffer {
            struct drm_mode_object base;
            struct drm_device *dev;
            const struct drm_framebuffer_funcs *funcs;
            const struct drm_format_info *format;
            struct drm_gem_object *obj[4];
            u32 width, height;
            u32 pitches[4];
            u32 offsets[4];
            u64 modifier;
            u32 flags;
        };

        struct drm_modeset_lock { int locked; };
        struct drm_modeset_acquire_ctx { int dummy; };
        struct drm_crtc_commit { struct completion hw_done; };
        struct drm_pending_vblank_event { int id; };
        struct drm_crtc_state {
            struct drm_crtc *crtc;
            bool enable;
            bool active;
            bool mode_changed;
            bool active_changed;
            bool connectors_changed;
            bool async_flip;
            struct drm_display_mode mode;
            struct drm_display_mode adjusted_mode;
            struct drm_pending_vblank_event *event;
            struct drm_crtc_commit *commit;
            u32 plane_mask;
            u32 connector_mask;
        };
        struct drm_crtc_funcs {
            int (*set_config)(void *);
            int (*page_flip)(void *);
            void (*destroy)(struct drm_crtc *);
            void (*reset)(struct drm_crtc *);
            struct drm_crtc_state *(*atomic_duplicate_state)(struct drm_crtc *);
            void (*atomic_destroy_state)(struct drm_crtc *, struct drm_crtc_state *);
            int (*enable_vblank)(struct drm_crtc *);
            void (*disable_vblank)(struct drm_crtc *);
        };
        struct drm_crtc_helper_funcs {
            int (*atomic_check)(struct drm_crtc *, struct drm_atomic_state *);
            void (*atomic_begin)(struct drm_crtc *, struct drm_atomic_state *);
            void (*atomic_flush)(struct drm_crtc *, struct drm_atomic_state *);
            void (*atomic_enable)(struct drm_crtc *, struct drm_atomic_state *);
            void (*atomic_disable)(struct drm_crtc *, struct drm_atomic_state *);
        };
        struct drm_crtc {
            struct drm_mode_object base;
            struct drm_device *dev;
            struct drm_modeset_lock mutex;
            struct drm_plane *primary;
            struct drm_plane *cursor;
            const struct drm_crtc_funcs *funcs;
            const struct drm_crtc_helper_funcs *helper_private;
            struct drm_crtc_state *state;
            unsigned int index;
            struct list_head head;
        };
        static inline u32 drm_crtc_mask(const struct drm_crtc *c) { return 1U << c->index; }
        static inline bool drm_atomic_crtc_needs_modeset(const struct drm_crtc_state *s) {
            return s->mode_changed || s->active_changed || s->connectors_changed;
        }

        struct drm_plane_state {
            struct drm_plane *plane;
            struct drm_crtc *crtc;
            struct drm_framebuffer *fb;
            struct dma_fence *fence;
            s32 crtc_x, crtc_y;
            u32 crtc_w, crtc_h;
            u32 src_x, src_y, src_w, src_h;
            struct drm_rect src, dst;
            bool visible;
        };
        struct drm_plane_funcs {
            int (*update_plane)(void *);
            int (*disable_plane)(void *);
            void (*destroy)(struct drm_plane *);
            void (*reset)(struct drm_plane *);
            struct drm_plane_state *(*atomic_duplicate_state)(struct drm_plane *);
            void (*atomic_destroy_state)(struct drm_plane *, struct drm_plane_state *);
            bool (*format_mod_supported)(struct drm_plane *, u32, u64);
        };
        struct drm_plane_helper_funcs {
            int (*prepare_fb)(struct drm_plane *, struct drm_plane_state *);
            int (*atomic_check)(struct drm_plane *, struct drm_atomic_state *);
            void (*atomic_update)(struct drm_plane *, struct drm_atomic_state *);
            int (*atomic_async_check)(struct drm_plane *, struct drm_atomic_state *);
            void (*atomic_async_update)(struct drm_plane *, struct drm_atomic_state *);
        };
        struct drm_plane {
            struct drm_mode_object base;
            struct drm_device *dev;
            enum drm_plane_type type;
            const struct drm_plane_funcs *funcs;
            const struct drm_plane_helper_funcs *helper_private;
            struct drm_plane_state *state;
            struct list_head head;
        };

        struct drm_encoder_funcs {
            void (*destroy)(struct drm_encoder *);
        };
        struct drm_encoder {
            struct drm_device *dev;
            u32 possible_crtcs;
            const struct drm_encoder_funcs *funcs;
        };

        struct drm_display_info {
            bool has_audio;
        };
        struct drm_connector_state {
            struct drm_connector *connector;
            struct drm_crtc *crtc;
        };
        struct drm_connector_funcs {
            enum drm_connector_status (*detect)(struct drm_connector *, bool);
            int (*fill_modes)(struct drm_connector *, u32, u32);
            void (*destroy)(struct drm_connector *);
            void (*reset)(struct drm_connector *);
            struct drm_connector_state *(*atomic_duplicate_state)(struct drm_connector *);
            void (*atomic_destroy_state)(struct drm_connector *, struct drm_connector_state *);
        };
        struct drm_connector_helper_funcs {
            int (*get_modes)(struct drm_connector *);
            enum drm_mode_status (*mode_valid)(struct drm_connector *, struct drm_display_mode *);
        };
        struct drm_connector {
            struct drm_mode_object base;
            struct drm_device *dev;
            const struct drm_connector_funcs *funcs;
            const struct drm_connector_helper_funcs *helper_private;
            struct drm_connector_state *state;
            struct drm_encoder *encoder;
            struct drm_display_info display_info;
            enum drm_connector_status status;
            u8 polled;
            u8 eld[128];
            int connector_type;
            struct list_head head;
        };
        struct drm_connector_list_iter {
            struct drm_device *dev;
            struct list_head *cur;
        };
        struct drm_edid { int dummy; };
        struct edid { u8 raw[128]; };

        struct drm_atomic_state {
            struct drm_device *dev;
            struct drm_modeset_acquire_ctx *acquire_ctx;
            bool allow_modeset;
            bool async_update;
            bool legacy_cursor_update;
            struct drm_plane *planes[8];
            struct drm_plane_state *old_plane_states[8];
            struct drm_plane_state *new_plane_states[8];
            int num_planes;
            struct drm_crtc *crtcs[4];
            struct drm_crtc_state *new_crtc_states[4];
            int num_crtcs;
            struct drm_connector *conns[8];
            struct drm_connector_state *new_conn_states[8];
            int num_conns;
        };

        struct drm_mode_config_funcs {
            struct drm_framebuffer *(*fb_create)(struct drm_device *, struct drm_file *,
                                                 const struct drm_format_info *,
                                                 const struct drm_mode_fb_cmd2 *);
            int (*atomic_check)(struct drm_device *, struct drm_atomic_state *);
            int (*atomic_commit)(struct drm_device *, struct drm_atomic_state *, bool);
        };
        struct drm_mode_config_helper_funcs {
            void (*atomic_commit_tail)(struct drm_atomic_state *);
        };
        struct drm_mode_config {
            struct mutex mutex;
            struct drm_modeset_lock connection_mutex;
            int min_width, min_height, max_width, max_height;
            int cursor_width, cursor_height;
            int preferred_depth;
            int prefer_shadow;
            bool async_page_flip;
            bool allow_fb_modifiers;
            const struct drm_mode_config_funcs *funcs;
            const struct drm_mode_config_helper_funcs *helper_private;
            struct list_head plane_list;
            struct list_head crtc_list;
            struct list_head connector_list;
        };

        struct drm_client_dev {
            struct drm_file *file;
        };
        struct drm_fb_helper {
            struct drm_client_dev client;
        };

        typedef int drm_ioctl_t(struct drm_device *dev, void *data, struct drm_file *file_priv);
        struct drm_ioctl_desc {
            unsigned int cmd;
            u32 flags;
            drm_ioctl_t *func;
            const char *name;
        };
        #define DRM_IOCTL_DEF_DRV(ioctl, _func, _flags) \
            { .cmd = DRM_IOCTL_##ioctl, .func = (_func), .flags = (_flags), .name = #ioctl }
        #define DEFINE_DRM_GEM_FOPS(name) static const struct file_operations name = { 0 }

        struct drm_driver {
            u32 driver_features;
            int (*open)(struct drm_device *, struct drm_file *);
            void (*postclose)(struct drm_device *, struct drm_file *);
            void (*master_set)(struct drm_device *, struct drm_file *, bool);
            void (*master_drop)(struct drm_device *, struct drm_file *);
            void (*release)(struct drm_device *);
            const struct file_operations *fops;
            const struct drm_ioctl_desc *ioctls;
            int num_ioctls;
            int (*prime_handle_to_fd)(struct drm_device *, struct drm_file *, u32, u32, int *);
            int (*prime_fd_to_handle)(struct drm_device *, struct drm_file *, int, u32 *);
            struct drm_gem_object *(*gem_prime_import)(struct drm_device *, struct dma_buf *);
            struct drm_gem_object *(*gem_prime_import_sg_table)(struct drm_device *,
                                                                struct dma_buf_attachment *,
                                                                struct sg_table *);
            int (*dumb_create)(struct drm_file *, struct drm_device *, struct drm_mode_create_dumb *);
            int (*fbdev_probe)(struct drm_fb_helper *, void *);
            const char *name;
            const char *desc;
            const char *date;
            int major, minor, patchlevel;
        };

        struct drm_device {
            void *dev_private;
            struct drm_driver *driver;
            struct device *dev;
            struct drm_minor *primary;
            struct inode *anon_inode;
            struct drm_mode_config mode_config;
            struct drm_fb_helper *fb_helper;
            spinlock_t event_lock;
            bool unplugged;
            int refs;
            int enter_depth;
        };

        struct drm_syncobj {
            int refs;
            struct dma_fence *fence;
            u64 point;
        };

        #define drm_for_each_plane(plane, dev) \
            list_for_each_entry(plane, &(dev)->mode_config.plane_list, head)
        #define drm_for_each_crtc(crtc, dev) \
            list_for_each_entry(crtc, &(dev)->mode_config.crtc_list, head)
        #define drm_for_each_connector_iter(conn, iter) \
            for ((conn) = list_first_entry(&(iter)->dev->mode_config.connector_list, struct drm_connector, head); \
                 &(conn)->head != &(iter)->dev->mode_config.connector_list; \
                 (conn) = list_next_entry((conn), head))

        /* ---- Shared Mock State ---- */
        #define MOCK_MAX_HANDLES 64
        #define MOCK_MAX_SYNCOBJS 16
        #define MOCK_MAX_FDS 32
        #define MOCK_MAX_PAGES 64

        struct nv_rs_kms_drm_callbacks;
        struct nv_rs_kms_memory;
        struct nv_rs_kms_device { u32 gpu_id; bool closed; };
        struct nv_rs_kms_semsurf { u64 size; u64 value; int destroyed; };
        struct nv_rs_kms_semsurf_waiter {
            void (*cb)(void *ctx, int err);
            void *ctx;
            u64 index;
            u64 wait_value;
            bool cancelled;
        };

        struct mock_drm_state {
            /* Lock / ref / alloc tracking */
            int active_mutex_locks;
            int active_spinlocks;
            int active_srcu_locks;
            int active_resv_locks;
            int live_allocs;
            int total_dev_refs;
            int total_pci_refs;
            int total_page_refs;
            int total_mod_refs;
            int total_syncobj_refs;
            int total_fence_allocs;
            int active_iomaps;
            int drm_dev_enter_depth;

            /* Time */
            unsigned long jiffies_val;

            /* Module / KMS ops mocks */
            struct module this_mod;
            struct task_struct current_task;
            struct mm_struct current_mm;
            int kms_get_ops_rc;
            u32 enum_gpu_ids[4];
            u32 enum_gpu_count;
            const struct nv_rs_kms_drm_callbacks *captured_cbs;
            bool cbs_registered;
            struct drm_driver *captured_driver;
            struct drm_device *registered_devs[8];
            int registered_dev_count;
            struct pci_dev *fallback_pci;

            /* KMS caps & connectors */
            u8 caps_display_present;
            u8 caps_max_heads;
            u8 caps_page_kind;
            u8 caps_page_kind_gen;
            u8 caps_sector_layout;
            u32 caps_core_class;
            u32 caps_window_class;
            void *caps_os_dev_ptr;
            u32 boot_head;
            u32 boot_dpy;
            u32 boot_sides;
            u32 conn_count;
            u32 conn_dpy_ids[4];
            u32 conn_types[4];
            u8 conn_connected[4];
            u32 conn_phys_idx[4];
            u32 conn_phys_loc[4];
            u32 conn_or_type[4];
            u32 conn_or_proto[4];
            u32 conn_possible_heads[4];
            u32 conn_ddc_partners[4];

            /* KMS call counters & injections */
            int open_dev_calls;
            int close_dev_calls;
            int alloc_mem_calls;
            struct nv_rs_kms_memory *last_alloc_mem;
            u32 last_alloc_flags;
            bool alloc_vidmem;
            u64 alloc_bar1_phys;
            u64 alloc_bar1_cookie;
            u32 alloc_rm_ctxdma;
            bool alloc_fail;
            int free_mem_calls;
            int disown_mem_calls;
            int prepare_scanout_calls;
            int prepare_scanout_rc;
            int enable_vblank_calls;
            int disable_vblank_calls;
            int get_crc32_rc;
            u32 crc_comp, crc_rg, crc_out;
            int get_edid_rc;
            u32 last_get_edid_dpy_id;
            u32 get_edid_len;
            u8 edid_data[256];
            bool mock_edid_has_audio;
            u8 mock_edid_eld[96];
            int validate_mode_rc;
            int validate_mode_calls;
            u32 last_validate_dpy_id;
            int move_cursor_calls;
            int move_cursor_rc;
            int grant_perm_calls;
            u64 last_grant_issuer;
            int revoke_perm_calls;
            int release_issuer_calls;
            int set_drm_master_calls;
            u32 last_master_pid;
            int aperture_remove_calls;
            int fbdev_setup_calls;
            int atomic_shutdown_calls;
            int poll_disable_calls;
            int poll_enable_calls;
            int hotplug_event_calls;
            int vblank_handle_calls;
            int unmap_range_calls;
            int vmf_insert_pfn_calls;
            unsigned long last_inserted_pfn;

            /* GEM handles, syncobjs, sync_file fds */
            struct drm_gem_object *handles[MOCK_MAX_HANDLES];
            struct drm_syncobj *syncobjs[MOCK_MAX_SYNCOBJS];
            struct file *fds[MOCK_MAX_FDS];
            struct dma_fence *sync_fds[MOCK_MAX_FDS];
            bool syncobj_return_null_fence;
            bool fail_fence_chain_alloc;
            int fence_chains_live;
            int sync_files_created;

            /* SEMSURF mocks */
            struct nv_rs_kms_semsurf *last_semsurf;
            struct nv_rs_kms_semsurf_waiter *last_waiter;
            int semsurf_create_calls;
            int semsurf_destroy_calls;
            int semsurf_signal_calls;
            int semsurf_register_waiter_calls;
            int semsurf_register_waiter_rc;
            int semsurf_cancel_waiter_calls;
            u64 semsurf_read_val;
            u64 last_semsurf_signaled_val;
            bool semsurf_cancel_advances_ret;
            int semsurf_advance_calls;

            /* Head commit recording */
            int commit_head_calls;
            u32 last_commit_head;
            u32 last_commit_dpy_id;
            u8 last_commit_enable;
            u8 last_commit_audio_eld_len;
            u8 last_commit_audio_eld[96];
            u32 last_commit_hdisplay;
            u32 last_commit_vdisplay;
            u32 last_commit_pclk;
            void *last_commit_primary_mem;
            u32 last_commit_fb_w;
            u32 last_commit_fb_h;
            u32 last_commit_fb_pitch;
            u32 last_commit_fb_format;
            void *last_commit_cursor_mem;
            s32 last_commit_cursor_x;
            s32 last_commit_cursor_y;

            /* Workqueues */
            struct work_struct *last_queued_work;
            struct delayed_work *last_delayed_work;
            bool run_work_inline;

            /* Pages */
            struct page pages[MOCK_MAX_PAGES];
            u8 page_mem[MOCK_MAX_PAGES][PAGE_SIZE];
            bool fail_pin_user_pages;
        };

        extern struct mock_drm_state M;
        #define THIS_MODULE (&M.this_mod)
        #define current (&M.current_task)
        #define jiffies (M.jiffies_val)

        static inline unsigned long msecs_to_jiffies(unsigned int m) { return m; }
        static inline bool time_after(unsigned long a, unsigned long b) { return (long)(b - a) < 0; }
        static inline bool time_after_eq(unsigned long a, unsigned long b) { return (long)(a - b) >= 0; }
        static inline void usleep_range(unsigned long a, unsigned long b) { (void)a; (void)b; }
        static inline void rcu_barrier(void) {}
        static inline bool capable(int cap) { (void)cap; return true; }
        static inline unsigned long rlimit(unsigned int r) { (void)r; return 64UL << 20; }
        static inline int task_tgid_nr(struct task_struct *t) { return t->tgid; }
        static inline bool signal_pending(struct task_struct *t) { (void)t; return false; }

        void mock_drm_reset(void);
        void mock_drm_assert_clean(void);
        void mock_run_delayed_work(struct delayed_work *dwork);

        /* Kernel & DRM mock declarations */
        int mock_drm_fbdev_probe(struct drm_fb_helper *fbh, void *sizes);
        void mutex_lock(struct mutex *m);
        int mutex_trylock(struct mutex *m);
        void mutex_unlock(struct mutex *m);
        static inline signed long schedule_timeout_uninterruptible(signed long t) { (void)t; return 0; }
        void spin_lock(spinlock_t *l);
        void spin_unlock(spinlock_t *l);
        void _spin_lock_irqsave(spinlock_t *l, unsigned long *f);
        void _spin_unlock_irqrestore(spinlock_t *l, unsigned long f);
        #define spin_lock_irqsave(l, f) _spin_lock_irqsave((l), &(f))
        #define spin_unlock_irqrestore(l, f) _spin_unlock_irqrestore((l), (f))
        int srcu_read_lock(struct srcu_struct *sp);
        void srcu_read_unlock(struct srcu_struct *sp, int idx);
        void synchronize_srcu(struct srcu_struct *sp);

        void *kzalloc(size_t size, gfp_t gfp);
        void *kcalloc(size_t n, size_t size, gfp_t gfp);
        void *kvmalloc_array(size_t n, size_t size, gfp_t gfp);
        void *kvcalloc(size_t n, size_t size, gfp_t gfp);
        void kfree(const void *p);
        void kvfree(const void *p);

        void *vmap(struct page **pages, unsigned int count, unsigned long flags, pgprot_t prot);
        void vunmap(const void *addr);
        void __iomem *ioremap_wc(phys_addr_t phys, size_t size);
        void iounmap(volatile void __iomem *addr);
        u32 ioread32(const void __iomem *addr);
        static inline u32 readl(const volatile void __iomem *addr) { return *(const volatile u32 *)addr; }

        bool try_module_get(struct module *m);
        void module_put(struct module *m);

        struct workqueue_struct *alloc_workqueue(const char *fmt, unsigned int flags, int max_active, ...);
        void destroy_workqueue(struct workqueue_struct *wq);
        bool queue_work(struct workqueue_struct *wq, struct work_struct *work);
        bool queue_delayed_work(struct workqueue_struct *wq, struct delayed_work *dwork, unsigned long delay);
        bool cancel_delayed_work(struct delayed_work *dwork);
        bool cancel_delayed_work_sync(struct delayed_work *dwork);
        bool flush_work(struct work_struct *work);
        static inline bool schedule_work(struct work_struct *w) { return queue_work(NULL, w); }
        static inline bool schedule_delayed_work(struct delayed_work *dw, unsigned long d) { return queue_delayed_work(NULL, dw, d); }
        static inline void flush_workqueue(struct workqueue_struct *wq) { (void)wq; }

        size_t copy_from_user(void *to, const void __user *from, size_t n);
        size_t copy_to_user(void __user *to, const void *from, size_t n);
        int get_unused_fd_flags(unsigned int flags);
        void put_unused_fd(unsigned int fd);
        void fd_install(unsigned int fd, struct file *file);
        void fput(struct file *file);
        int iterate_fd(void *files, unsigned int n, int (*f)(const void *, struct file *, unsigned int), const void *p);
        void mmgrab(struct mm_struct *mm);
        void mmdrop(struct mm_struct *mm);
        void mmap_read_lock(struct mm_struct *mm);
        void mmap_read_unlock(struct mm_struct *mm);
        long pin_user_pages(unsigned long start, unsigned long nr_pages, unsigned int gup_flags, struct page **pages);
        static inline long pin_user_pages_fast(unsigned long start, int nr_pages, unsigned int gup_flags, struct page **pages) {
            return pin_user_pages(start, (unsigned long)nr_pages, gup_flags, pages);
        }
        void unpin_user_pages(struct page **pages, unsigned long npages);
        void get_page(struct page *page);
        void put_page(struct page *page);
        u64 page_to_pfn(const struct page *page);
        pgprot_t vm_get_page_prot(vm_flags_t flags);
        void vm_flags_set(struct vm_area_struct *vma, vm_flags_t flags);
        void vm_flags_clear(struct vm_area_struct *vma, vm_flags_t flags);
        vm_fault_t vmf_insert_pfn(struct vm_area_struct *vma, unsigned long addr, unsigned long pfn);
        void unmap_mapping_range(struct address_space *mapping, loff_t holebegin, loff_t holelen, int even_cows);

        struct pci_dev *pci_dev_get(struct pci_dev *pdev);
        void pci_dev_put(struct pci_dev *pdev);
        struct pci_dev *pci_get_device(unsigned int vendor, unsigned int device, struct pci_dev *from);
        struct platform_device *platform_device_register_simple(const char *name, int id, const void *res, unsigned int num);
        void platform_device_unregister(struct platform_device *pdev);
        void aperture_remove_conflicting_pci_devices(struct pci_dev *pdev, const char *name);
        void dma_unmap_sgtable(struct device *dev, struct sg_table *sgt, int dir, unsigned long attrs);
        int dma_map_sgtable(struct device *dev, struct sg_table *sgt, int dir, unsigned long attrs);
        static inline void dma_sync_sgtable_for_device(struct device *dev, struct sg_table *sgt, int dir) {
            (void)dev; (void)sgt; (void)dir;
        }
        static inline dma_addr_t dma_map_resource(struct device *dev, phys_addr_t phys_addr, size_t size,
                                                  enum dma_data_direction dir, unsigned long attrs) {
            (void)dev; (void)size; (void)dir; (void)attrs;
            return (dma_addr_t)phys_addr;
        }
        static inline void dma_unmap_resource(struct device *dev, dma_addr_t addr, size_t size,
                                              enum dma_data_direction dir, unsigned long attrs) {
            (void)dev; (void)addr; (void)size; (void)dir; (void)attrs;
        }
        static inline int dma_mapping_error(struct device *dev, dma_addr_t dma_addr) {
            (void)dev;
            return dma_addr == (dma_addr_t)~0ULL;
        }
        int sg_alloc_table(struct sg_table *sgt, unsigned int nents, gfp_t gfp);
        void sg_free_table(struct sg_table *sgt);
        void dma_buf_put(struct dma_buf *dmabuf);
        int dma_buf_mmap(struct dma_buf *dmabuf, struct vm_area_struct *vma, unsigned long pgoff);

        u64 dma_fence_context_alloc(unsigned int num);
        void dma_fence_init64(struct dma_fence *fence, const struct dma_fence_ops *ops,
                              spinlock_t *lock, u64 context, u64 seqno);
        void dma_fence_free(struct dma_fence *fence);
        struct dma_fence *dma_fence_get(struct dma_fence *fence);
        struct dma_fence *dma_fence_get_rcu(struct dma_fence *fence);
        void dma_fence_put(struct dma_fence *fence);
        struct dma_fence *dma_fence_get_stub(void);
        void dma_fence_set_error(struct dma_fence *fence, int error);
        int dma_fence_signal(struct dma_fence *fence);
        int dma_fence_add_callback(struct dma_fence *fence, struct dma_fence_cb *cb, dma_fence_func_t func);
        bool dma_fence_remove_callback(struct dma_fence *fence, struct dma_fence_cb *cb);
        struct dma_fence_chain *dma_fence_chain_alloc(void);
        void dma_fence_chain_free(struct dma_fence_chain *chain);
        int dma_resv_lock(struct dma_resv *obj, void *ctx);
        void dma_resv_unlock(struct dma_resv *obj);
        int dma_resv_reserve_fences(struct dma_resv *obj, unsigned int num_fences);
        void dma_resv_add_fence(struct dma_resv *obj, struct dma_fence *fence, enum dma_resv_usage usage);
        struct sync_file *sync_file_create(struct dma_fence *fence);
        struct dma_fence *sync_file_get_fence(int fd);

        struct drm_device *drm_dev_alloc(const struct drm_driver *driver, struct device *parent);
        void drm_dev_get(struct drm_device *dev);
        void drm_dev_put(struct drm_device *dev);
        int drm_dev_register(struct drm_device *dev, unsigned long flags);
        void drm_dev_unplug(struct drm_device *dev);
        bool drm_dev_enter(struct drm_device *dev, int *idx);
        void drm_dev_exit(int idx);
        bool drm_is_current_master(struct drm_file *fpriv);
        static inline int drm_modeset_lock(struct drm_modeset_lock *l, struct drm_modeset_acquire_ctx *ctx) {
            (void)l; (void)ctx; return 0;
        }

        int drm_gem_object_init(struct drm_device *dev, struct drm_gem_object *obj, size_t size);
        void drm_gem_object_release(struct drm_gem_object *obj);
        void drm_gem_object_get(struct drm_gem_object *obj);
        void drm_gem_object_put(struct drm_gem_object *obj);
        int drm_gem_handle_create(struct drm_file *file_priv, struct drm_gem_object *obj, u32 *handlep);
        struct drm_gem_object *drm_gem_object_lookup(struct drm_file *filp, u32 handle);
        int drm_gem_create_mmap_offset(struct drm_gem_object *obj);
        struct dma_buf *drm_gem_prime_export(struct drm_gem_object *obj, int flags);
        struct dma_buf *drm_gem_dmabuf_export(struct drm_device *dev, struct dma_buf_export_info *exp_info);
        void drm_gem_dmabuf_release(struct dma_buf *dma_buf);
        int drm_gem_dmabuf_vmap(struct dma_buf *dma_buf, struct iosys_map *map);
        void drm_gem_dmabuf_vunmap(struct dma_buf *dma_buf, struct iosys_map *map);
        struct drm_gem_object *drm_gem_prime_import(struct drm_device *dev, struct dma_buf *dma_buf);
        int drm_gem_prime_handle_to_fd(struct drm_device *dev, struct drm_file *file_priv, u32 handle, u32 flags, int *prime_fd);
        int drm_gem_prime_fd_to_handle(struct drm_device *dev, struct drm_file *file_priv, int prime_fd, u32 *handle);
        struct sg_table *drm_prime_pages_to_sg(struct drm_device *dev, struct page **pages, unsigned int nr_pages);
        void drm_prime_gem_destroy(struct drm_gem_object *obj, struct sg_table *sg);
        void drm_gem_vm_open(struct vm_area_struct *vma);
        void drm_gem_vm_close(struct vm_area_struct *vma);
        int drm_gem_plane_helper_prepare_fb(struct drm_plane *plane, struct drm_plane_state *state);

        struct drm_syncobj *drm_syncobj_find(struct drm_file *file_priv, u32 handle);
        void drm_syncobj_put(struct drm_syncobj *syncobj);
        void drm_syncobj_add_point(struct drm_syncobj *syncobj, struct dma_fence_chain *chain,
                                   struct dma_fence *fence, u64 point);
        int drm_syncobj_find_fence(struct drm_file *file_priv, u32 handle, u64 point, u64 flags,
                                   struct dma_fence **fence);

        void drm_mode_config_init(struct drm_device *dev);
        void drm_mode_config_cleanup(struct drm_device *dev);
        void drm_mode_config_reset(struct drm_device *dev);
        int drm_universal_plane_init(struct drm_device *dev, struct drm_plane *plane, u32 possible_crtcs,
                                     const struct drm_plane_funcs *funcs, const u32 *formats,
                                     unsigned int format_count, const u64 *format_modifiers,
                                     enum drm_plane_type type, const char *name, ...);
        void drm_plane_helper_add(struct drm_plane *plane, const struct drm_plane_helper_funcs *funcs);
        void drm_plane_cleanup(struct drm_plane *plane);
        int drm_plane_create_blend_mode_property(struct drm_plane *plane, unsigned int supported_modes);
        int drm_crtc_init_with_planes(struct drm_device *dev, struct drm_crtc *crtc,
                                      struct drm_plane *primary, struct drm_plane *cursor,
                                      const struct drm_crtc_funcs *funcs, const char *name, ...);
        void drm_crtc_helper_add(struct drm_crtc *crtc, const struct drm_crtc_helper_funcs *funcs);
        void drm_crtc_cleanup(struct drm_crtc *crtc);
        struct drm_crtc *drm_crtc_find(struct drm_device *dev, struct drm_file *file_priv, u32 id);
        bool drm_crtc_handle_vblank(struct drm_crtc *crtc);
        int drm_crtc_vblank_get(struct drm_crtc *crtc);
        void drm_crtc_vblank_on(struct drm_crtc *crtc);
        void drm_crtc_vblank_off(struct drm_crtc *crtc);
        void drm_crtc_arm_vblank_event(struct drm_crtc *crtc, struct drm_pending_vblank_event *e);
        void drm_crtc_send_vblank_event(struct drm_crtc *crtc, struct drm_pending_vblank_event *e);
        int drm_vblank_init(struct drm_device *dev, unsigned int num_crtcs);

        int drm_encoder_init(struct drm_device *dev, struct drm_encoder *encoder,
                             const struct drm_encoder_funcs *funcs, int encoder_type, const char *name, ...);
        void drm_encoder_cleanup(struct drm_encoder *encoder);
        int drm_connector_init(struct drm_device *dev, struct drm_connector *connector,
                               const struct drm_connector_funcs *funcs, int connector_type);
        void drm_connector_helper_add(struct drm_connector *connector, const struct drm_connector_helper_funcs *funcs);
        void drm_connector_cleanup(struct drm_connector *connector);
        int drm_connector_attach_encoder(struct drm_connector *connector, struct drm_encoder *encoder);
        struct drm_connector *drm_connector_lookup(struct drm_device *dev, struct drm_file *file_priv, u32 id);
        void drm_connector_put(struct drm_connector *connector);
        void drm_connector_list_iter_begin(struct drm_device *dev, struct drm_connector_list_iter *iter);
        void drm_connector_list_iter_end(struct drm_connector_list_iter *iter);

        const struct drm_edid *drm_edid_read_custom(struct drm_connector *connector,
                                                    int (*read_block)(void *, u8 *, unsigned int, size_t),
                                                    void *context);
        int drm_edid_connector_update(struct drm_connector *connector, const struct drm_edid *drm_edid);
        int drm_edid_connector_add_modes(struct drm_connector *connector);
        void drm_edid_free(const struct drm_edid *drm_edid);
        int drm_add_modes_noedid(struct drm_connector *connector, int max_hdisplay, int max_vdisplay);
        void drm_set_preferred_mode(struct drm_connector *connector, int hpref, int vpref);
        int drm_helper_probe_single_connector_modes(struct drm_connector *connector, u32 maxX, u32 maxY);

        u64 drm_format_info_min_pitch(const struct drm_format_info *info, int plane, u64 buffer_width);
        void drm_helper_mode_fill_fb_struct(struct drm_device *dev, struct drm_framebuffer *fb,
                                            const struct drm_format_info *info,
                                            const struct drm_mode_fb_cmd2 *mode_cmd);
        int drm_framebuffer_init(struct drm_device *dev, struct drm_framebuffer *fb,
                                 const struct drm_framebuffer_funcs *funcs);
        void drm_framebuffer_cleanup(struct drm_framebuffer *fb);

        int drm_atomic_helper_check(struct drm_device *dev, struct drm_atomic_state *state);
        int drm_atomic_helper_commit(struct drm_device *dev, struct drm_atomic_state *state, bool nonblock);
        int drm_atomic_helper_shutdown(struct drm_device *dev);
        int drm_atomic_helper_check_plane_state(struct drm_plane_state *plane_state,
                                                const struct drm_crtc_state *crtc_state,
                                                int min_scale, int max_scale,
                                                bool can_position, bool can_update_disabled);
        struct drm_plane_state *drm_atomic_get_new_plane_state(const struct drm_atomic_state *s, struct drm_plane *p);
        struct drm_plane_state *drm_atomic_get_old_plane_state(const struct drm_atomic_state *s, struct drm_plane *p);
        struct drm_crtc_state *drm_atomic_get_new_crtc_state(const struct drm_atomic_state *s, struct drm_crtc *c);
        struct drm_connector_state *drm_atomic_get_new_connector_state(const struct drm_atomic_state *s, struct drm_connector *c);
        int drm_atomic_helper_update_plane(void *a);
        int drm_atomic_helper_disable_plane(void *a);
        void drm_atomic_helper_plane_reset(struct drm_plane *plane);
        struct drm_plane_state *drm_atomic_helper_plane_duplicate_state(struct drm_plane *plane);
        void drm_atomic_helper_plane_destroy_state(struct drm_plane *plane, struct drm_plane_state *state);
        int drm_atomic_helper_set_config(void *a);
        int drm_atomic_helper_page_flip(void *a);
        void __drm_atomic_helper_crtc_reset(struct drm_crtc *crtc, struct drm_crtc_state *state);
        void __drm_atomic_helper_crtc_duplicate_state(struct drm_crtc *crtc, struct drm_crtc_state *state);
        void __drm_atomic_helper_crtc_destroy_state(struct drm_crtc_state *state);
        void drm_atomic_helper_crtc_reset(struct drm_crtc *crtc);
        struct drm_crtc_state *drm_atomic_helper_crtc_duplicate_state(struct drm_crtc *crtc);
        void drm_atomic_helper_crtc_destroy_state(struct drm_crtc *crtc, struct drm_crtc_state *state);
        void drm_atomic_helper_connector_reset(struct drm_connector *conn);
        struct drm_connector_state *drm_atomic_helper_connector_duplicate_state(struct drm_connector *conn);
        void drm_atomic_helper_connector_destroy_state(struct drm_connector *conn, struct drm_connector_state *state);
        void drm_atomic_helper_commit_modeset_disables(struct drm_device *dev, struct drm_atomic_state *s);
        void drm_atomic_helper_commit_modeset_enables(struct drm_device *dev, struct drm_atomic_state *s);
        void drm_atomic_helper_commit_planes(struct drm_device *dev, struct drm_atomic_state *s, u32 flags);
        void drm_atomic_helper_fake_vblank(struct drm_atomic_state *s);
        void drm_atomic_helper_commit_hw_done(struct drm_atomic_state *s);
        void drm_atomic_helper_wait_for_flip_done(struct drm_device *dev, struct drm_atomic_state *s);
        void drm_atomic_helper_cleanup_planes(struct drm_device *dev, struct drm_atomic_state *s);

        void drm_kms_helper_poll_init(struct drm_device *dev);
        void drm_kms_helper_poll_fini(struct drm_device *dev);
        void drm_kms_helper_poll_disable(struct drm_device *dev);
        void drm_kms_helper_poll_enable(struct drm_device *dev);
        void drm_kms_helper_hotplug_event(struct drm_device *dev);
        void drm_fbdev_ttm_setup(struct drm_device *dev, unsigned int preferred_bpp);

        #endif
        """
    ),
    "linux/atomic.h": '#include "mock_drm_state.h"\n',
    "linux/capability.h": '#include "mock_drm_state.h"\n',
    "linux/completion.h": '#include "mock_drm_state.h"\n',
    "linux/delay.h": '#include "mock_drm_state.h"\n',
    "linux/dma-buf.h": '#include "mock_drm_state.h"\n',
    "linux/dma-mapping.h": '#include "mock_drm_state.h"\n',
    "linux/dma-fence.h": '#include "mock_drm_state.h"\n',
    "linux/dma-fence-chain.h": '#include "mock_drm_state.h"\n',
    "linux/dma-resv.h": '#include "mock_drm_state.h"\n',
    "linux/fdtable.h": '#include "mock_drm_state.h"\n',
    "linux/file.h": '#include "mock_drm_state.h"\n',
    "linux/ioctl.h": '#include "mock_drm_state.h"\n',
    "linux/iosys-map.h": '#include "mock_drm_state.h"\n',
    "linux/kref.h": '#include "mock_drm_state.h"\n',
    "linux/limits.h": '#include "mock_drm_state.h"\n',
    "linux/list.h": '#include "mock_drm_state.h"\n',
    "linux/mm.h": '#include "mock_drm_state.h"\n',
    "linux/mm_types.h": '#include "mock_drm_state.h"\n',
    "linux/module.h": '#include "mock_drm_state.h"\n',
    "linux/mutex.h": '#include "mock_drm_state.h"\n',
    "linux/overflow.h": '#include "mock_drm_state.h"\n',
    "linux/pci.h": '#include "mock_drm_state.h"\n',
    "linux/platform_device.h": '#include "mock_drm_state.h"\n',
    "linux/refcount.h": '#include "mock_drm_state.h"\n',
    "linux/sched/mm.h": '#include "mock_drm_state.h"\n',
    "linux/sched/signal.h": '#include "mock_drm_state.h"\n',
    "linux/slab.h": '#include "mock_drm_state.h"\n',
    "linux/spinlock.h": '#include "mock_drm_state.h"\n',
    "linux/srcu.h": '#include "mock_drm_state.h"\n',
    "linux/sync_file.h": '#include "mock_drm_state.h"\n',
    "linux/timer.h": '#include "mock_drm_state.h"\n',
    "linux/types.h": '#include "mock_drm_state.h"\n',
    "linux/uaccess.h": '#include "mock_drm_state.h"\n',
    "linux/version.h": '#include "mock_drm_state.h"\n',
    "linux/vmalloc.h": '#include "mock_drm_state.h"\n',
    "linux/workqueue.h": '#include "mock_drm_state.h"\n',
    "linux/aperture.h": '#include "mock_drm_state.h"\n',
    "drm/drm_atomic.h": '#include "mock_drm_state.h"\n',
    "drm/drm_atomic_helper.h": '#include "mock_drm_state.h"\n',
    "drm/drm_blend.h": '#include "mock_drm_state.h"\n',
    "drm/drm_connector.h": '#include "mock_drm_state.h"\n',
    "drm/drm_crtc.h": '#include "mock_drm_state.h"\n',
    "drm/drm_drv.h": '#include "mock_drm_state.h"\n',
    "drm/drm_edid.h": '#include "mock_drm_state.h"\n',
    "drm/drm_encoder.h": '#include "mock_drm_state.h"\n',
    "drm/drm_file.h": '#include "mock_drm_state.h"\n',
    "drm/drm_fourcc.h": '#include "mock_drm_state.h"\n',
    "drm/drm_framebuffer.h": '#include "mock_drm_state.h"\n',
    "drm/drm_gem.h": '#include "mock_drm_state.h"\n',
    "drm/drm_gem_atomic_helper.h": '#include "mock_drm_state.h"\n',
    "drm/drm_gem_framebuffer_helper.h": '#include "mock_drm_state.h"\n',
    "drm/drm_ioctl.h": '#include "mock_drm_state.h"\n',
    "drm/drm_mode_config.h": '#include "mock_drm_state.h"\n',
    "drm/drm_modeset_helper.h": '#include "mock_drm_state.h"\n',
    "drm/drm_plane.h": '#include "mock_drm_state.h"\n',
    "drm/drm_prime.h": '#include "mock_drm_state.h"\n',
    "drm/drm_probe_helper.h": '#include "mock_drm_state.h"\n',
    "drm/drm_syncobj.h": '#include "mock_drm_state.h"\n',
    "drm/drm_vblank.h": '#include "mock_drm_state.h"\n',
    "drm/drm_fb_helper.h": '#include "mock_drm_state.h"\n',
    "drm/drm_fbdev_ttm.h": '#include "mock_drm_state.h"\n',
}

MOCK_SUPPORT_C = textwrap.dedent(
    r"""
    #include "mock_drm_state.h"
    #include "nv_rs_kms_abi.h"

    struct mock_drm_state M;
    struct bus_type pci_bus_type = { .name = "pci" };
    static struct workqueue_struct g_fence_wq = { 1 };
    struct workqueue_struct *system_wq = &g_fence_wq;
    struct workqueue_struct *system_unbound_wq = &g_fence_wq;
    static struct address_space g_anon_mapping = { 0 };
    static struct inode g_anon_inode = { .i_mapping = &g_anon_mapping };
    static struct drm_minor g_primary_minor = { .index = 0 };
    static struct dma_fence g_stub_fence;
    static u64 g_next_fence_ctx = 1;
    static u32 g_next_obj_id = 100;
    static struct work_struct *g_pending_works[32];
    static int g_pending_work_count = 0;
    static struct delayed_work *g_pending_dworks[16];
    static int g_pending_dwork_count = 0;

    static const char *stub_drv_name(struct dma_fence *f) { (void)f; return "stub"; }
    static const char *stub_tl_name(struct dma_fence *f) { (void)f; return "stub"; }
    static void stub_release(struct dma_fence *f) { (void)f; }
    static const struct dma_fence_ops g_stub_ops = {
        .get_driver_name = stub_drv_name,
        .get_timeline_name = stub_tl_name,
        .release = stub_release,
    };

    void mock_drm_reset(void)
    {
        memset(&M, 0, sizeof(M));
        M.jiffies_val = 1000;
        M.current_task.mm = &M.current_mm;
        M.current_task.group_leader = &M.current_task;
        M.current_task.tgid = 4242;
        M.current_task.start_time = 987654321ULL;
        M.current_task.start_boottime = 987654321ULL;
        M.caps_display_present = 1;
        M.caps_max_heads = 2;
        M.caps_page_kind = 0xfe;
        M.caps_page_kind_gen = 2;
        M.caps_sector_layout = 1;
        M.caps_core_class = 0xc97dU;
        M.caps_window_class = 0xc97eU;
        M.conn_count = 1;
        M.conn_dpy_ids[0] = 0x100u;
        M.conn_types[0] = NV_RS_KMS_CONN_DP;
        M.conn_connected[0] = 1;
        M.alloc_vidmem = true;
        M.alloc_bar1_phys = 0xe0000000ULL;
        M.alloc_rm_ctxdma = 0xcafe0001u;
        M.get_edid_rc = -ENOENT;
        M.run_work_inline = true;
        for (int i = 0; i < MOCK_MAX_PAGES; i++) {
            M.pages[i].addr = M.page_mem[i];
            M.pages[i].pfn = 0x20000ULL + (u64)i;
        }
        memset(&g_stub_fence, 0, sizeof(g_stub_fence));
        g_stub_fence.ops = &g_stub_ops;
        g_stub_fence.signaled = true;
        refcount_set(&g_stub_fence.refcount, 1000);
        INIT_LIST_HEAD(&g_stub_fence.cb_list);
        g_next_obj_id = 100;
        g_pending_work_count = 0;
        g_pending_dwork_count = 0;
    }

    void mock_drm_assert_clean(void)
    {
        assert(M.active_mutex_locks == 0);
        assert(M.active_spinlocks == 0);
        assert(M.active_srcu_locks == 0);
        assert(M.active_resv_locks == 0);
        assert(M.drm_dev_enter_depth == 0);
        assert(M.total_pci_refs == 0);
        assert(M.total_page_refs == 0);
        assert(M.total_mod_refs == 0);
        assert(M.total_syncobj_refs == 0);
        assert(M.fence_chains_live == 0);
        assert(M.active_iomaps == 0);
        assert(atomic64_read(&M.current_mm.pinned_vm) == 0);
        assert(M.current_mm.mm_count == 0);
        assert(M.current_mm.mmap_read_locks == 0);
        assert(atomic_read(&g_stub_fence.refcount.refs) == 1000);
        assert(M.live_allocs == 0);
        assert(g_pending_work_count == 0);
        assert(g_pending_dwork_count == 0);
    }

    static void drain_pending_works(void) {
        if (!M.run_work_inline || M.active_spinlocks > 0 || M.active_mutex_locks > 0)
            return;
        while (g_pending_work_count > 0) {
            struct work_struct *w = g_pending_works[0];
            for (int i = 1; i < g_pending_work_count; i++)
                g_pending_works[i - 1] = g_pending_works[i];
            g_pending_work_count--;
            if (w && w->func)
                w->func(w);
        }
    }

    int mock_drm_fbdev_probe(struct drm_fb_helper *fbh, void *sizes) { (void)fbh; (void)sizes; return 0; }

    /* ---- Locks & SRCU ---- */
    void mutex_lock(struct mutex *m) { assert(m->locked == 0); m->locked = 1; M.active_mutex_locks++; }
    int mutex_trylock(struct mutex *m) {
        if (m->locked) return 0;
        m->locked = 1;
        M.active_mutex_locks++;
        return 1;
    }
    void mutex_unlock(struct mutex *m) { assert(m->locked == 1); m->locked = 0; M.active_mutex_locks--; drain_pending_works(); }
    void spin_lock(spinlock_t *l) { assert(l->locked == 0); l->locked = 1; M.active_spinlocks++; }
    void spin_unlock(spinlock_t *l) { assert(l->locked == 1); l->locked = 0; M.active_spinlocks--; drain_pending_works(); }
    void _spin_lock_irqsave(spinlock_t *l, unsigned long *f) { *f = 0; spin_lock(l); }
    void _spin_unlock_irqrestore(spinlock_t *l, unsigned long f) { (void)f; spin_unlock(l); }
    int srcu_read_lock(struct srcu_struct *sp) { sp->readers++; M.active_srcu_locks++; return 1; }
    void srcu_read_unlock(struct srcu_struct *sp, int idx) {
        (void)idx; assert(sp->readers > 0); sp->readers--; M.active_srcu_locks--;
    }
    void synchronize_srcu(struct srcu_struct *sp) { assert(sp->readers == 0); }

    /* ---- Memory & I/O ---- */
    void *kzalloc(size_t size, gfp_t gfp) {
        (void)gfp;
        void *p = calloc(1, size ? size : 1);
        if (p) M.live_allocs++;
        return p;
    }
    void *kcalloc(size_t n, size_t size, gfp_t gfp) { return kzalloc(n * size, gfp); }
    void *kvmalloc_array(size_t n, size_t size, gfp_t gfp) { return kzalloc(n * size, gfp); }
    void *kvcalloc(size_t n, size_t size, gfp_t gfp) { return kzalloc(n * size, gfp); }
    void kfree(const void *p) {
        if (!p) return;
        assert(M.live_allocs > 0);
        M.live_allocs--;
        free((void *)p);
    }
    void kvfree(const void *p) { kfree(p); }

    void *vmap(struct page **pages, unsigned int count, unsigned long flags, pgprot_t prot) {
        (void)count; (void)flags; (void)prot;
        return pages && pages[0] ? pages[0]->addr : NULL;
    }
    void vunmap(const void *addr) { (void)addr; }
    void __iomem *ioremap_wc(phys_addr_t phys, size_t size) {
        (void)phys;
        void *p = kzalloc(size ? size : PAGE_SIZE, GFP_KERNEL);
        if (p) M.active_iomaps++;
        return p;
    }
    void iounmap(volatile void __iomem *addr) {
        if (!addr) return;
        assert(M.active_iomaps > 0);
        M.active_iomaps--;
        kfree((const void *)addr);
    }
    u32 ioread32(const void __iomem *addr) { return *(const volatile u32 *)addr; }

    bool try_module_get(struct module *m) { m->refs++; M.total_mod_refs++; return true; }
    void module_put(struct module *m) { assert(m->refs > 0); m->refs--; M.total_mod_refs--; }

    struct workqueue_struct *alloc_workqueue(const char *fmt, unsigned int flags, int max_active, ...) {
        (void)fmt; (void)flags; (void)max_active;
        return &g_fence_wq;
    }
    void destroy_workqueue(struct workqueue_struct *wq) { (void)wq; drain_pending_works(); }
    bool queue_work(struct workqueue_struct *wq, struct work_struct *work) {
        (void)wq;
        M.last_queued_work = work;
        if (!work || !work->func)
            return false;
        if (!M.run_work_inline || M.active_spinlocks > 0 || M.active_mutex_locks > 0) {
            for (int i = 0; i < g_pending_work_count; i++) {
                if (g_pending_works[i] == work)
                    return false;
            }
            assert(g_pending_work_count < 32);
            g_pending_works[g_pending_work_count++] = work;
            return true;
        }
        work->func(work);
        drain_pending_works();
        return true;
    }
    static bool pending_dwork_add(struct delayed_work *dwork) {
        if (!dwork) return false;
        for (int i = 0; i < g_pending_dwork_count; i++) {
            if (g_pending_dworks[i] == dwork)
                return true;
        }
        assert(g_pending_dwork_count < 16);
        g_pending_dworks[g_pending_dwork_count++] = dwork;
        return false;
    }
    static bool pending_dwork_remove(struct delayed_work *dwork) {
        for (int i = 0; i < g_pending_dwork_count; i++) {
            if (g_pending_dworks[i] == dwork) {
                g_pending_dworks[i] = g_pending_dworks[--g_pending_dwork_count];
                return true;
            }
        }
        return false;
    }
    void mock_run_delayed_work(struct delayed_work *dwork) {
        assert(dwork != NULL && dwork->work.func != NULL);
        pending_dwork_remove(dwork);
        if (M.last_delayed_work == dwork)
            M.last_delayed_work = g_pending_dwork_count > 0
                ? g_pending_dworks[g_pending_dwork_count - 1]
                : NULL;
        dwork->work.func(&dwork->work);
    }
    bool queue_delayed_work(struct workqueue_struct *wq, struct delayed_work *dwork, unsigned long delay) {
        (void)wq; (void)delay;
        bool was_pending = pending_dwork_add(dwork);
        M.last_delayed_work = dwork;
        return !was_pending;
    }
    bool cancel_delayed_work(struct delayed_work *dwork) {
        bool was_pending = pending_dwork_remove(dwork);
        if (M.last_delayed_work == dwork)
            M.last_delayed_work = g_pending_dwork_count > 0
                ? g_pending_dworks[g_pending_dwork_count - 1]
                : NULL;
        return was_pending;
    }
    bool cancel_delayed_work_sync(struct delayed_work *dwork) { return cancel_delayed_work(dwork); }
    bool flush_work(struct work_struct *work) { (void)work; drain_pending_works(); return true; }

    size_t copy_from_user(void *to, const void __user *from, size_t n) { memcpy(to, from, n); return 0; }
    size_t copy_to_user(void __user *to, const void *from, size_t n) { memcpy(to, from, n); return 0; }

    int get_unused_fd_flags(unsigned int flags) {
        (void)flags;
        for (int i = 3; i < MOCK_MAX_FDS; i++) {
            if (!M.fds[i] && !M.sync_fds[i])
                return i;
        }
        return -EMFILE;
    }
    void put_unused_fd(unsigned int fd) { (void)fd; }
    void fd_install(unsigned int fd, struct file *file) {
        assert(fd < MOCK_MAX_FDS);
        M.fds[fd] = file;
    }
    void fput(struct file *file) {
        if (!file) return;
        assert(file->refs > 0);
        file->refs--;
        if (file->refs == 0) {
            struct sync_file *sf = file->private_data;
            if (sf && sf->fence)
                dma_fence_put(sf->fence);
            kfree(sf);
            kfree(file);
        }
    }
    int iterate_fd(void *files, unsigned int n, int (*f)(const void *, struct file *, unsigned int), const void *p) {
        (void)files; (void)n; (void)f; (void)p;
        return 0;
    }
    void mmgrab(struct mm_struct *mm) { mm->mm_count++; }
    void mmdrop(struct mm_struct *mm) { assert(mm->mm_count > 0); mm->mm_count--; }
    void mmap_read_lock(struct mm_struct *mm) { mm->mmap_read_locks++; }
    void mmap_read_unlock(struct mm_struct *mm) { assert(mm->mmap_read_locks > 0); mm->mmap_read_locks--; }
    long pin_user_pages(unsigned long start, unsigned long nr_pages, unsigned int gup_flags, struct page **pages) {
        (void)start; (void)gup_flags;
        if (M.fail_pin_user_pages)
            return -EFAULT;
        if (nr_pages > MOCK_MAX_PAGES)
            return -ENOMEM;
        for (unsigned long i = 0; i < nr_pages; i++) {
            pages[i] = &M.pages[i];
            M.pages[i].refs++;
            M.total_page_refs++;
        }
        return (long)nr_pages;
    }
    void unpin_user_pages(struct page **pages, unsigned long npages) {
        for (unsigned long i = 0; i < npages; i++)
            put_page(pages[i]);
    }
    void get_page(struct page *page) { page->refs++; M.total_page_refs++; }
    void put_page(struct page *page) { assert(page->refs > 0); page->refs--; M.total_page_refs--; }
    u64 page_to_pfn(const struct page *page) { return page->pfn; }
    pgprot_t vm_get_page_prot(vm_flags_t flags) { return __pgprot((flags & VM_WRITE) ? 3ULL : 1ULL); }
    void vm_flags_set(struct vm_area_struct *vma, vm_flags_t flags) { vma->vm_flags |= flags; }
    void vm_flags_clear(struct vm_area_struct *vma, vm_flags_t flags) { vma->vm_flags &= ~flags; }
    vm_fault_t vmf_insert_pfn(struct vm_area_struct *vma, unsigned long addr, unsigned long pfn) {
        (void)vma; (void)addr;
        M.vmf_insert_pfn_calls++;
        M.last_inserted_pfn = pfn;
        return VM_FAULT_NOPAGE;
    }
    void unmap_mapping_range(struct address_space *mapping, loff_t holebegin, loff_t holelen, int even_cows) {
        (void)mapping; (void)holebegin; (void)holelen; (void)even_cows;
        M.unmap_range_calls++;
    }

    struct pci_dev *pci_dev_get(struct pci_dev *pdev) {
        if (pdev) { pdev->refs++; M.total_pci_refs++; }
        return pdev;
    }
    void pci_dev_put(struct pci_dev *pdev) {
        if (!pdev) return;
        assert(pdev->refs > 0);
        pdev->refs--;
        M.total_pci_refs--;
    }
    struct pci_dev *pci_get_device(unsigned int vendor, unsigned int device, struct pci_dev *from) {
        (void)vendor; (void)device;
        if (!from && M.fallback_pci)
            return pci_dev_get(M.fallback_pci);
        return NULL;
    }
    struct platform_device *platform_device_register_simple(const char *name, int id, const void *res, unsigned int num) {
        (void)id; (void)res; (void)num;
        struct platform_device *pd = kzalloc(sizeof(*pd), GFP_KERNEL);
        snprintf(pd->name, sizeof(pd->name), "%s", name);
        return pd;
    }
    void platform_device_unregister(struct platform_device *pdev) { kfree(pdev); }
    void aperture_remove_conflicting_pci_devices(struct pci_dev *pdev, const char *name) {
        (void)pdev; (void)name;
        M.aperture_remove_calls++;
    }
    int dma_map_sgtable(struct device *dev, struct sg_table *sgt, int dir, unsigned long attrs) {
        (void)dev; (void)sgt; (void)dir; (void)attrs;
        return 0;
    }
    void dma_unmap_sgtable(struct device *dev, struct sg_table *sgt, int dir, unsigned long attrs) {
        (void)dev; (void)sgt; (void)dir; (void)attrs;
    }
    int sg_alloc_table(struct sg_table *sgt, unsigned int nents, gfp_t gfp) {
        sgt->sgl = kcalloc(nents ? nents : 1, sizeof(*sgt->sgl), gfp);
        if (!sgt->sgl) return -ENOMEM;
        sgt->nents = nents;
        sgt->orig_nents = nents;
        return 0;
    }
    void sg_free_table(struct sg_table *sgt) {
        if (sgt && sgt->sgl) {
            kfree(sgt->sgl);
            sgt->sgl = NULL;
        }
    }
    void dma_buf_put(struct dma_buf *dmabuf) {
        if (!dmabuf) return;
        assert(dmabuf->refs > 0);
        dmabuf->refs--;
        if (dmabuf->refs == 0) {
            if (dmabuf->ops && dmabuf->ops->release)
                dmabuf->ops->release(dmabuf);
            else
                kfree(dmabuf);
        }
    }
    int dma_buf_mmap(struct dma_buf *dmabuf, struct vm_area_struct *vma, unsigned long pgoff) {
        (void)dmabuf; (void)vma; (void)pgoff;
        return 0;
    }

    /* ---- External vidmem dma-buf revoke-list mocks (dmabuf_p2p.h) ---- */
    struct nv_rs_dmabuf_priv { int dummy; };
    struct nv_rs_dmabuf_priv *nv_rs_dmabuf_ext_register(struct pci_dev *pdev,
                                                        struct dma_buf *dmabuf,
                                                        loff_t mmap_offset,
                                                        loff_t mmap_size) {
        (void)pdev; (void)dmabuf; (void)mmap_offset; (void)mmap_size;
        return kzalloc(sizeof(struct nv_rs_dmabuf_priv), GFP_KERNEL);
    }
    int nv_rs_dmabuf_ext_attach_check(struct nv_rs_dmabuf_priv *priv,
                                      struct dma_buf_attachment *attachment) {
        (void)priv; (void)attachment;
        return 0;
    }
    int nv_rs_dmabuf_ext_map_begin(struct nv_rs_dmabuf_priv *priv) { (void)priv; return 0; }
    void nv_rs_dmabuf_ext_mark_peer_mapped(struct nv_rs_dmabuf_priv *priv) { (void)priv; }
    void nv_rs_dmabuf_ext_map_end(struct nv_rs_dmabuf_priv *priv) { (void)priv; }
    bool nv_rs_dmabuf_ext_is_unavailable(struct nv_rs_dmabuf_priv *priv) { (void)priv; return false; }
    bool nv_rs_dmabuf_ext_is_cpu_unavailable(struct nv_rs_dmabuf_priv *priv) { (void)priv; return false; }
    vm_fault_t nv_rs_dmabuf_ext_fault_pfn(struct nv_rs_dmabuf_priv *priv,
                                          struct vm_area_struct *vma,
                                          unsigned long address,
                                          unsigned long pfn) {
        (void)priv;
        return vmf_insert_pfn(vma, address, pfn);
    }
    bool nv_rs_dmabuf_ext_try_get(struct dma_buf *dmabuf) {
        if (!dmabuf || dmabuf->refs <= 0) return false;
        dmabuf->refs++;
        return true;
    }
    int nv_rs_dmabuf_ext_revoke_bar1(struct nv_rs_dmabuf_priv *priv,
                                     struct dma_buf *dmabuf,
                                     unsigned long deadline,
                                     bool permanent) {
        (void)priv; (void)dmabuf; (void)deadline; (void)permanent;
        return 0;
    }
    int nv_rs_dmabuf_ext_commit_bar1_until(struct dma_buf *dmabuf,
                                           struct nv_rs_dmabuf_priv *priv,
                                           bool permanent,
                                           bool has_deadline,
                                           unsigned long deadline) {
        (void)dmabuf; (void)priv; (void)permanent; (void)has_deadline; (void)deadline;
        return 0;
    }
    int nv_rs_dmabuf_ext_restore_bar1_until(struct nv_rs_dmabuf_priv *priv,
                                            bool has_deadline, unsigned long deadline) {
        (void)priv; (void)has_deadline; (void)deadline;
        return 0;
    }
    void nv_rs_dmabuf_ext_release(struct nv_rs_dmabuf_priv *priv) { kfree(priv); }

    /* ---- DMA-Fence / Resv / Sync-File ---- */
    u64 dma_fence_context_alloc(unsigned int num) {
        u64 c = g_next_fence_ctx;
        g_next_fence_ctx += num;
        return c;
    }
    void dma_fence_init64(struct dma_fence *fence, const struct dma_fence_ops *ops,
                          spinlock_t *lock, u64 context, u64 seqno) {
        fence->ops = ops;
        fence->lock = lock;
        fence->context = context;
        fence->seqno = seqno;
        fence->error = 0;
        fence->signaled = false;
        refcount_set(&fence->refcount, 1);
        INIT_LIST_HEAD(&fence->cb_list);
        M.total_fence_allocs++;
    }
    void dma_fence_free(struct dma_fence *fence) { kfree(fence); }
    struct dma_fence *dma_fence_get(struct dma_fence *fence) {
        if (fence) refcount_inc(&fence->refcount);
        return fence;
    }
    struct dma_fence *dma_fence_get_rcu(struct dma_fence *fence) {
        if (!fence || atomic_read(&fence->refcount.refs) <= 0)
            return NULL;
        refcount_inc(&fence->refcount);
        return fence;
    }
    void dma_fence_put(struct dma_fence *fence) {
        if (!fence) return;
        if (refcount_dec_and_test(&fence->refcount)) {
            if (fence->ops && fence->ops->release)
                fence->ops->release(fence);
            else
                kfree(fence);
        }
    }
    struct dma_fence *dma_fence_get_stub(void) { return dma_fence_get(&g_stub_fence); }
    void dma_fence_set_error(struct dma_fence *fence, int error) { fence->error = error; }
    int dma_fence_signal(struct dma_fence *fence) {
        unsigned long flags = 0;
        if (fence->lock)
            spin_lock_irqsave(fence->lock, flags);
        if (fence->signaled) {
            if (fence->lock)
                spin_unlock_irqrestore(fence->lock, flags);
            return -EINVAL;
        }
        fence->signaled = true;
        struct dma_fence_cb *cb, *tmp;
        list_for_each_entry_safe(cb, tmp, &fence->cb_list, node) {
            list_del_init(&cb->node);
            cb->func(fence, cb);
        }
        if (fence->lock)
            spin_unlock_irqrestore(fence->lock, flags);
        return 0;
    }
    int dma_fence_add_callback(struct dma_fence *fence, struct dma_fence_cb *cb, dma_fence_func_t func) {
        if (fence->signaled)
            return -ENOENT;
        cb->func = func;
        list_add_tail(&cb->node, &fence->cb_list);
        return 0;
    }
    bool dma_fence_remove_callback(struct dma_fence *fence, struct dma_fence_cb *cb) {
        (void)fence;
        if (list_empty(&cb->node))
            return false;
        list_del_init(&cb->node);
        return true;
    }
    struct dma_fence_chain *dma_fence_chain_alloc(void) {
        if (M.fail_fence_chain_alloc)
            return NULL;
        struct dma_fence_chain *c = kzalloc(sizeof(*c), GFP_KERNEL);
        if (c) M.fence_chains_live++;
        return c;
    }
    void dma_fence_chain_free(struct dma_fence_chain *chain) {
        if (!chain) return;
        assert(M.fence_chains_live > 0);
        M.fence_chains_live--;
        kfree(chain);
    }
    int dma_resv_lock(struct dma_resv *obj, void *ctx) {
        (void)ctx;
        assert(obj != NULL);
        assert(obj->locked == 0);
        obj->locked = 1;
        M.active_resv_locks++;
        return 0;
    }
    void dma_resv_unlock(struct dma_resv *obj) {
        assert(obj != NULL);
        assert(obj->locked == 1);
        assert(M.active_resv_locks > 0);
        obj->locked = 0;
        M.active_resv_locks--;
    }
    int dma_resv_reserve_fences(struct dma_resv *obj, unsigned int num_fences) { (void)obj; (void)num_fences; return 0; }
    void dma_resv_add_fence(struct dma_resv *obj, struct dma_fence *fence, enum dma_resv_usage usage) {
        obj->attach_count++;
        if (obj->last_fence)
            dma_fence_put(obj->last_fence);
        obj->last_fence = dma_fence_get(fence);
        obj->last_usage = usage;
    }
    struct sync_file *sync_file_create(struct dma_fence *fence) {
        struct sync_file *sf = kzalloc(sizeof(*sf), GFP_KERNEL);
        struct file *f = kzalloc(sizeof(*f), GFP_KERNEL);
        f->refs = 1;
        f->private_data = sf;
        sf->file = f;
        sf->fence = dma_fence_get(fence);
        M.sync_files_created++;
        return sf;
    }
    struct dma_fence *sync_file_get_fence(int fd) {
        if (fd < 0 || fd >= MOCK_MAX_FDS)
            return NULL;
        if (M.sync_fds[fd])
            return dma_fence_get(M.sync_fds[fd]);
        if (M.fds[fd] && M.fds[fd]->private_data) {
            struct sync_file *sf = M.fds[fd]->private_data;
            return sf->fence ? dma_fence_get(sf->fence) : NULL;
        }
        return NULL;
    }

    /* ---- DRM Core Mocks ---- */
    struct drm_device *drm_dev_alloc(const struct drm_driver *driver, struct device *parent) {
        struct drm_device *dev = kzalloc(sizeof(*dev), GFP_KERNEL);
        dev->driver = (struct drm_driver *)driver;
        dev->dev = parent;
        dev->primary = &g_primary_minor;
        dev->anon_inode = &g_anon_inode;
        dev->refs = 1;
        M.total_dev_refs++;
        M.captured_driver = (struct drm_driver *)driver;
        return dev;
    }
    void drm_dev_get(struct drm_device *dev) { dev->refs++; M.total_dev_refs++; }
    void drm_dev_put(struct drm_device *dev) {
        if (!dev) return;
        assert(dev->refs > 0);
        dev->refs--;
        M.total_dev_refs--;
        if (dev->refs == 0) {
            if (dev->driver && dev->driver->release)
                dev->driver->release(dev);
            kfree(dev);
        }
    }
    int drm_dev_register(struct drm_device *dev, unsigned long flags) {
        (void)flags;
        assert(M.registered_dev_count < 8);
        M.registered_devs[M.registered_dev_count++] = dev;
        return 0;
    }
    void drm_dev_unplug(struct drm_device *dev) { dev->unplugged = true; }
    bool drm_dev_enter(struct drm_device *dev, int *idx) {
        if (dev->unplugged)
            return false;
        *idx = 1;
        dev->enter_depth++;
        M.drm_dev_enter_depth++;
        return true;
    }
    void drm_dev_exit(int idx) {
        (void)idx;
        assert(M.drm_dev_enter_depth > 0);
        M.drm_dev_enter_depth--;
    }
    bool drm_is_current_master(struct drm_file *fpriv) { return fpriv && fpriv->is_master; }

    int drm_gem_object_init(struct drm_device *dev, struct drm_gem_object *obj, size_t size) {
        obj->dev = dev;
        obj->size = size;
        obj->resv = &obj->_resv;
        obj->vma_node.start = 0x1000UL;
        kref_init(&obj->refcount);
        return 0;
    }
    void drm_gem_object_release(struct drm_gem_object *obj) {
        assert(obj != NULL);
        assert(!obj->_resv.locked);
        assert(!obj->resv || !obj->resv->locked);
        if (obj->_resv.last_fence) {
            dma_fence_put(obj->_resv.last_fence);
            obj->_resv.last_fence = NULL;
        }
    }
    void drm_gem_object_get(struct drm_gem_object *obj) { kref_get(&obj->refcount); }
    void drm_gem_object_put(struct drm_gem_object *obj) {
        if (!obj) return;
        if (refcount_dec_and_test(&obj->refcount.refcount)) {
            if (obj->funcs && obj->funcs->free)
                obj->funcs->free(obj);
        }
    }
    int drm_gem_handle_create(struct drm_file *file_priv, struct drm_gem_object *obj, u32 *handlep) {
        for (u32 i = 1; i < MOCK_MAX_HANDLES; i++) {
            if (!M.handles[i]) {
                M.handles[i] = obj;
                obj->handle = i;
                drm_gem_object_get(obj);
                if (obj->funcs && obj->funcs->open) {
                    int ret = obj->funcs->open(obj, file_priv);
                    if (ret) {
                        M.handles[i] = NULL;
                        drm_gem_object_put(obj);
                        return ret;
                    }
                }
                *handlep = i;
                return 0;
            }
        }
        return -ENOMEM;
    }
    struct drm_gem_object *drm_gem_object_lookup(struct drm_file *filp, u32 handle) {
        (void)filp;
        if (handle == 0 || handle >= MOCK_MAX_HANDLES || !M.handles[handle])
            return NULL;
        drm_gem_object_get(M.handles[handle]);
        return M.handles[handle];
    }
    int drm_gem_create_mmap_offset(struct drm_gem_object *obj) {
        obj->vma_node.start = 0x2000UL + (unsigned long)obj->handle * 0x100UL;
        return 0;
    }
    struct dma_buf *drm_gem_prime_export(struct drm_gem_object *obj, int flags) {
        (void)flags;
        struct dma_buf *db = kzalloc(sizeof(*db), GFP_KERNEL);
        db->size = obj->size;
        db->priv = obj;
        db->refs = 1;
        return db;
    }
    struct dma_buf *drm_gem_dmabuf_export(struct drm_device *dev, struct dma_buf_export_info *exp_info) {
        (void)dev;
        struct dma_buf *db = kzalloc(sizeof(*db), GFP_KERNEL);
        if (!db) return ERR_PTR(-ENOMEM);
        db->ops = exp_info->ops;
        db->size = exp_info->size;
        db->priv = exp_info->priv;
        db->refs = 1;
        if (exp_info->priv)
            drm_gem_object_get((struct drm_gem_object *)exp_info->priv);
        return db;
    }
    void drm_gem_dmabuf_release(struct dma_buf *dma_buf) {
        if (!dma_buf) return;
        if (dma_buf->priv)
            drm_gem_object_put((struct drm_gem_object *)dma_buf->priv);
        kfree(dma_buf);
    }
    int drm_gem_dmabuf_vmap(struct dma_buf *dma_buf, struct iosys_map *map) {
        struct drm_gem_object *obj = dma_buf ? dma_buf->priv : NULL;
        return (obj && obj->funcs && obj->funcs->vmap) ? obj->funcs->vmap(obj, map) : -EINVAL;
    }
    void drm_gem_dmabuf_vunmap(struct dma_buf *dma_buf, struct iosys_map *map) {
        struct drm_gem_object *obj = dma_buf ? dma_buf->priv : NULL;
        if (obj && obj->funcs && obj->funcs->vunmap)
            obj->funcs->vunmap(obj, map);
    }
    struct drm_gem_object *drm_gem_prime_import(struct drm_device *dev, struct dma_buf *dma_buf) {
        (void)dev; (void)dma_buf;
        return ERR_PTR(-EOPNOTSUPP);
    }
    int drm_gem_prime_handle_to_fd(struct drm_device *dev, struct drm_file *file_priv, u32 handle, u32 flags, int *prime_fd) {
        (void)dev; (void)file_priv; (void)handle; (void)flags; *prime_fd = 9; return 0;
    }
    int drm_gem_prime_fd_to_handle(struct drm_device *dev, struct drm_file *file_priv, int prime_fd, u32 *handle) {
        (void)dev; (void)file_priv; (void)prime_fd; *handle = 1; return 0;
    }
    struct sg_table *drm_prime_pages_to_sg(struct drm_device *dev, struct page **pages, unsigned int nr_pages) {
        (void)dev;
        struct sg_table *sgt = kzalloc(sizeof(*sgt), GFP_KERNEL);
        sgt->sgl = kzalloc(sizeof(struct scatterlist) * (nr_pages ? nr_pages : 1), GFP_KERNEL);
        sgt->nents = nr_pages;
        sgt->orig_nents = nr_pages;
        for (unsigned int i = 0; i < nr_pages; i++) {
            sgt->sgl[i].page = pages[i];
            sgt->sgl[i].dma_address = (u64)pages[i]->pfn << PAGE_SHIFT;
            sgt->sgl[i].dma_length = PAGE_SIZE;
            sgt->sgl[i].length = PAGE_SIZE;
        }
        return sgt;
    }
    void drm_prime_gem_destroy(struct drm_gem_object *obj, struct sg_table *sg) { (void)obj; (void)sg; }
    void drm_gem_vm_open(struct vm_area_struct *vma) { (void)vma; }
    void drm_gem_vm_close(struct vm_area_struct *vma) { (void)vma; }
    int drm_gem_plane_helper_prepare_fb(struct drm_plane *plane, struct drm_plane_state *state) {
        (void)plane; (void)state; return 0;
    }

    struct drm_syncobj *drm_syncobj_find(struct drm_file *file_priv, u32 handle) {
        (void)file_priv;
        if (handle == 0 || handle >= MOCK_MAX_SYNCOBJS || !M.syncobjs[handle])
            return NULL;
        M.syncobjs[handle]->refs++;
        M.total_syncobj_refs++;
        return M.syncobjs[handle];
    }
    void drm_syncobj_put(struct drm_syncobj *syncobj) {
        if (!syncobj) return;
        assert(syncobj->refs > 0);
        syncobj->refs--;
        M.total_syncobj_refs--;
    }
    void drm_syncobj_add_point(struct drm_syncobj *syncobj, struct dma_fence_chain *chain,
                               struct dma_fence *fence, u64 point) {
        if (syncobj->fence)
            dma_fence_put(syncobj->fence);
        syncobj->fence = dma_fence_get(fence);
        syncobj->point = point;
        dma_fence_chain_free(chain);
    }
    int drm_syncobj_find_fence(struct drm_file *file_priv, u32 handle, u64 point, u64 flags,
                               struct dma_fence **fence) {
        (void)file_priv; (void)flags;
        if (handle == 0 || handle >= MOCK_MAX_SYNCOBJS || !M.syncobjs[handle])
            return -ENOENT;
        if (point != 0 && point > M.syncobjs[handle]->point)
            return -EINVAL;
        if (M.syncobj_return_null_fence) {
            *fence = NULL;
            return 0;
        }
        if (!M.syncobjs[handle]->fence)
            return -EINVAL;
        *fence = dma_fence_get(M.syncobjs[handle]->fence);
        return 0;
    }

    /* ---- KMS Mode Config & Atomic Helpers ---- */
    void drm_mode_config_init(struct drm_device *dev) {
        mutex_init(&dev->mode_config.mutex);
        INIT_LIST_HEAD(&dev->mode_config.plane_list);
        INIT_LIST_HEAD(&dev->mode_config.crtc_list);
        INIT_LIST_HEAD(&dev->mode_config.connector_list);
    }
    void drm_mode_config_cleanup(struct drm_device *dev) {
        struct drm_plane *p, *pt;
        list_for_each_entry_safe(p, pt, &dev->mode_config.plane_list, head) {
            kfree(p->state);
            p->state = NULL;
            list_del_init(&p->head);
        }
        struct drm_crtc *c, *ct;
        list_for_each_entry_safe(c, ct, &dev->mode_config.crtc_list, head) {
            if (c->state && c->funcs && c->funcs->atomic_destroy_state)
                c->funcs->atomic_destroy_state(c, c->state);
            else
                kfree(c->state);
            c->state = NULL;
            list_del_init(&c->head);
        }
        struct drm_connector *cn, *cnt;
        list_for_each_entry_safe(cn, cnt, &dev->mode_config.connector_list, head) {
            kfree(cn->state);
            cn->state = NULL;
            list_del_init(&cn->head);
        }
    }
    void drm_mode_config_reset(struct drm_device *dev) {
        struct drm_plane *p;
        drm_for_each_plane(p, dev) {
            if (!p->state) p->state = kzalloc(sizeof(*p->state), GFP_KERNEL);
        }
        struct drm_crtc *c;
        drm_for_each_crtc(c, dev) {
            if (!c->state && c->funcs && c->funcs->reset)
                c->funcs->reset(c);
            else if (!c->state)
                c->state = kzalloc(sizeof(*c->state), GFP_KERNEL);
        }
        struct drm_connector *cn;
        list_for_each_entry(cn, &dev->mode_config.connector_list, head) {
            if (!cn->state) cn->state = kzalloc(sizeof(*cn->state), GFP_KERNEL);
        }
    }
    int drm_universal_plane_init(struct drm_device *dev, struct drm_plane *plane, u32 possible_crtcs,
                                 const struct drm_plane_funcs *funcs, const u32 *formats,
                                 unsigned int format_count, const u64 *format_modifiers,
                                 enum drm_plane_type type, const char *name, ...) {
        (void)possible_crtcs; (void)formats; (void)format_count; (void)format_modifiers; (void)name;
        plane->base.id = g_next_obj_id++;
        plane->dev = dev;
        plane->type = type;
        plane->funcs = funcs;
        list_add_tail(&plane->head, &dev->mode_config.plane_list);
        return 0;
    }
    void drm_plane_helper_add(struct drm_plane *plane, const struct drm_plane_helper_funcs *funcs) {
        plane->helper_private = funcs;
    }
    void drm_plane_cleanup(struct drm_plane *plane) { (void)plane; }
    int drm_plane_create_blend_mode_property(struct drm_plane *plane, unsigned int supported_modes) {
        (void)plane; (void)supported_modes; return 0;
    }
    int drm_crtc_init_with_planes(struct drm_device *dev, struct drm_crtc *crtc,
                                  struct drm_plane *primary, struct drm_plane *cursor,
                                  const struct drm_crtc_funcs *funcs, const char *name, ...) {
        (void)name;
        static unsigned int idx_gen;
        crtc->base.id = g_next_obj_id++;
        crtc->dev = dev;
        crtc->primary = primary;
        crtc->cursor = cursor;
        crtc->funcs = funcs;
        crtc->index = (idx_gen++) & 3u;
        list_add_tail(&crtc->head, &dev->mode_config.crtc_list);
        return 0;
    }
    void drm_crtc_helper_add(struct drm_crtc *crtc, const struct drm_crtc_helper_funcs *funcs) {
        crtc->helper_private = funcs;
    }
    void drm_crtc_cleanup(struct drm_crtc *crtc) { (void)crtc; }
    struct drm_crtc *drm_crtc_find(struct drm_device *dev, struct drm_file *file_priv, u32 id) {
        (void)file_priv;
        struct drm_crtc *c;
        drm_for_each_crtc(c, dev) {
            if (c->base.id == id)
                return c;
        }
        return NULL;
    }
    bool drm_crtc_handle_vblank(struct drm_crtc *crtc) { (void)crtc; M.vblank_handle_calls++; return true; }
    int drm_crtc_vblank_get(struct drm_crtc *crtc) { (void)crtc; return 0; }
    void drm_crtc_vblank_on(struct drm_crtc *crtc) { (void)crtc; }
    void drm_crtc_vblank_off(struct drm_crtc *crtc) { (void)crtc; }
    void drm_crtc_arm_vblank_event(struct drm_crtc *crtc, struct drm_pending_vblank_event *e) { (void)crtc; (void)e; }
    void drm_crtc_send_vblank_event(struct drm_crtc *crtc, struct drm_pending_vblank_event *e) { (void)crtc; (void)e; }
    int drm_vblank_init(struct drm_device *dev, unsigned int num_crtcs) { (void)dev; (void)num_crtcs; return 0; }

    int drm_encoder_init(struct drm_device *dev, struct drm_encoder *encoder,
                         const struct drm_encoder_funcs *funcs, int encoder_type, const char *name, ...) {
        (void)encoder_type; (void)name;
        encoder->dev = dev;
        encoder->funcs = funcs;
        return 0;
    }
    void drm_encoder_cleanup(struct drm_encoder *encoder) { (void)encoder; }
    int drm_connector_init(struct drm_device *dev, struct drm_connector *connector,
                           const struct drm_connector_funcs *funcs, int connector_type) {
        connector->base.id = g_next_obj_id++;
        connector->dev = dev;
        connector->funcs = funcs;
        connector->connector_type = connector_type;
        list_add_tail(&connector->head, &dev->mode_config.connector_list);
        return 0;
    }
    void drm_connector_helper_add(struct drm_connector *connector, const struct drm_connector_helper_funcs *funcs) {
        connector->helper_private = funcs;
    }
    void drm_connector_cleanup(struct drm_connector *connector) { (void)connector; }
    int drm_connector_attach_encoder(struct drm_connector *connector, struct drm_encoder *encoder) {
        connector->encoder = encoder; return 0;
    }
    struct drm_connector *drm_connector_lookup(struct drm_device *dev, struct drm_file *file_priv, u32 id) {
        (void)file_priv;
        struct drm_connector *c;
        list_for_each_entry(c, &dev->mode_config.connector_list, head) {
            if (c->base.id == id)
                return c;
        }
        return NULL;
    }
    void drm_connector_put(struct drm_connector *connector) { (void)connector; }
    void drm_connector_list_iter_begin(struct drm_device *dev, struct drm_connector_list_iter *iter) {
        iter->dev = dev; iter->cur = NULL;
    }
    void drm_connector_list_iter_end(struct drm_connector_list_iter *iter) { (void)iter; }

    static struct drm_edid g_mock_edid = { 1 };
    const struct drm_edid *drm_edid_read_custom(struct drm_connector *connector,
                                                int (*read_block)(void *, u8 *, unsigned int, size_t),
                                                void *context) {
        (void)connector;
        u8 blk[128];
        if (read_block(context, blk, 0, sizeof(blk)) != 0)
            return NULL;
        return &g_mock_edid;
    }
    int drm_edid_connector_update(struct drm_connector *connector, const struct drm_edid *drm_edid) {
        if (drm_edid) {
            connector->display_info.has_audio = M.mock_edid_has_audio;
            memset(connector->eld, 0, sizeof(connector->eld));
            memcpy(connector->eld, M.mock_edid_eld, sizeof(M.mock_edid_eld));
        } else {
            connector->display_info.has_audio = false;
            memset(connector->eld, 0, sizeof(connector->eld));
        }
        return 0;
    }
    int drm_edid_connector_add_modes(struct drm_connector *connector) { (void)connector; return 2; }
    void drm_edid_free(const struct drm_edid *drm_edid) { (void)drm_edid; }
    int drm_add_modes_noedid(struct drm_connector *connector, int max_hdisplay, int max_vdisplay) {
        (void)connector; (void)max_hdisplay; (void)max_vdisplay; return 1;
    }
    void drm_set_preferred_mode(struct drm_connector *connector, int hpref, int vpref) {
        (void)connector; (void)hpref; (void)vpref;
    }
    int drm_helper_probe_single_connector_modes(struct drm_connector *connector, u32 maxX, u32 maxY) {
        (void)maxX; (void)maxY;
        return connector->helper_private && connector->helper_private->get_modes
               ? connector->helper_private->get_modes(connector) : 0;
    }

    u64 drm_format_info_min_pitch(const struct drm_format_info *info, int plane, u64 buffer_width) {
        return buffer_width * (u64)info->cpp[plane];
    }
    void drm_helper_mode_fill_fb_struct(struct drm_device *dev, struct drm_framebuffer *fb,
                                        const struct drm_format_info *info,
                                        const struct drm_mode_fb_cmd2 *mode_cmd) {
        fb->dev = dev;
        fb->format = info;
        fb->width = mode_cmd->width;
        fb->height = mode_cmd->height;
        for (int i = 0; i < 4; i++) {
            fb->pitches[i] = mode_cmd->pitches[i];
            fb->offsets[i] = mode_cmd->offsets[i];
        }
        fb->modifier = mode_cmd->modifier[0];
        fb->flags = mode_cmd->flags;
    }
    int drm_framebuffer_init(struct drm_device *dev, struct drm_framebuffer *fb,
                             const struct drm_framebuffer_funcs *funcs) {
        fb->base.id = g_next_obj_id++;
        fb->dev = dev;
        fb->funcs = funcs;
        return 0;
    }
    void drm_framebuffer_cleanup(struct drm_framebuffer *fb) { (void)fb; }

    int drm_atomic_helper_check(struct drm_device *dev, struct drm_atomic_state *state) {
        (void)dev; (void)state; return 0;
    }
    int drm_atomic_helper_commit(struct drm_device *dev, struct drm_atomic_state *state, bool nonblock) {
        (void)dev; (void)state; (void)nonblock; return 0;
    }
    int drm_atomic_helper_shutdown(struct drm_device *dev) { (void)dev; M.atomic_shutdown_calls++; return 0; }
    int drm_atomic_helper_check_plane_state(struct drm_plane_state *ps, const struct drm_crtc_state *cs,
                                            int min_scale, int max_scale, bool can_pos, bool can_upd) {
        (void)ps; (void)cs; (void)min_scale; (void)max_scale; (void)can_pos; (void)can_upd; return 0;
    }
    struct drm_plane_state *drm_atomic_get_new_plane_state(const struct drm_atomic_state *s, struct drm_plane *p) {
        for (int i = 0; i < s->num_planes; i++)
            if (s->planes[i] == p) return s->new_plane_states[i];
        return NULL;
    }
    struct drm_plane_state *drm_atomic_get_old_plane_state(const struct drm_atomic_state *s, struct drm_plane *p) {
        for (int i = 0; i < s->num_planes; i++)
            if (s->planes[i] == p) return s->old_plane_states[i];
        return NULL;
    }
    struct drm_crtc_state *drm_atomic_get_new_crtc_state(const struct drm_atomic_state *s, struct drm_crtc *c) {
        for (int i = 0; i < s->num_crtcs; i++)
            if (s->crtcs[i] == c) return s->new_crtc_states[i];
        return NULL;
    }
    struct drm_connector_state *drm_atomic_get_new_connector_state(const struct drm_atomic_state *s, struct drm_connector *c) {
        for (int i = 0; i < s->num_conns; i++)
            if (s->conns[i] == c) return s->new_conn_states[i];
        return NULL;
    }
    int drm_atomic_helper_update_plane(void *a) { (void)a; return 0; }
    int drm_atomic_helper_disable_plane(void *a) { (void)a; return 0; }
    void drm_atomic_helper_plane_reset(struct drm_plane *p) { (void)p; }
    struct drm_plane_state *drm_atomic_helper_plane_duplicate_state(struct drm_plane *p) { (void)p; return NULL; }
    void drm_atomic_helper_plane_destroy_state(struct drm_plane *p, struct drm_plane_state *s) { (void)p; kfree(s); }
    int drm_atomic_helper_set_config(void *a) { (void)a; return 0; }
    int drm_atomic_helper_page_flip(void *a) { (void)a; return 0; }
    void __drm_atomic_helper_crtc_reset(struct drm_crtc *c, struct drm_crtc_state *s) {
        c->state = s; s->crtc = c;
    }
    void __drm_atomic_helper_crtc_duplicate_state(struct drm_crtc *c, struct drm_crtc_state *s) {
        *s = *c->state;
    }
    void __drm_atomic_helper_crtc_destroy_state(struct drm_crtc_state *s) { (void)s; }
    void drm_atomic_helper_crtc_reset(struct drm_crtc *c) { (void)c; }
    struct drm_crtc_state *drm_atomic_helper_crtc_duplicate_state(struct drm_crtc *c) { (void)c; return NULL; }
    void drm_atomic_helper_crtc_destroy_state(struct drm_crtc *c, struct drm_crtc_state *s) { (void)c; kfree(s); }
    void drm_atomic_helper_connector_reset(struct drm_connector *c) { (void)c; }
    struct drm_connector_state *drm_atomic_helper_connector_duplicate_state(struct drm_connector *c) { (void)c; return NULL; }
    void drm_atomic_helper_connector_destroy_state(struct drm_connector *c, struct drm_connector_state *s) { (void)c; kfree(s); }
    void drm_atomic_helper_commit_modeset_disables(struct drm_device *d, struct drm_atomic_state *s) { (void)d; (void)s; }
    void drm_atomic_helper_commit_modeset_enables(struct drm_device *d, struct drm_atomic_state *s) { (void)d; (void)s; }
    void drm_atomic_helper_commit_planes(struct drm_device *d, struct drm_atomic_state *s, u32 f) { (void)d; (void)s; (void)f; }
    void drm_atomic_helper_fake_vblank(struct drm_atomic_state *s) { (void)s; }
    void drm_atomic_helper_commit_hw_done(struct drm_atomic_state *s) { (void)s; }
    void drm_atomic_helper_wait_for_flip_done(struct drm_device *d, struct drm_atomic_state *s) { (void)d; (void)s; }
    void drm_atomic_helper_cleanup_planes(struct drm_device *d, struct drm_atomic_state *s) { (void)d; (void)s; }

    void drm_kms_helper_poll_init(struct drm_device *dev) { (void)dev; }
    void drm_kms_helper_poll_fini(struct drm_device *dev) { (void)dev; }
    void drm_kms_helper_poll_disable(struct drm_device *dev) { (void)dev; M.poll_disable_calls++; }
    void drm_kms_helper_poll_enable(struct drm_device *dev) { (void)dev; M.poll_enable_calls++; }
    void drm_kms_helper_hotplug_event(struct drm_device *dev) { (void)dev; M.hotplug_event_calls++; }
    void drm_fbdev_ttm_setup(struct drm_device *dev, unsigned int preferred_bpp) {
        (void)dev; (void)preferred_bpp; M.fbdev_setup_calls++;
    }

    /* ---- Rust validation & KMS ABI mocks ---- */
    int nv_rs_drm_validate_gem_alloc_nvkms(u8 modeset_enabled, u16 pad0, u32 pad1,
                                           u64 memory_size, u64 page_size, u64 *out_aligned_size) {
        if (!modeset_enabled) return -EOPNOTSUPP;
        if (pad0 || pad1 || memory_size == 0) return -EINVAL;
        if (memory_size > U64_MAX - (page_size - 1)) return -EINVAL;
        *out_aligned_size = ALIGN(memory_size, page_size);
        return 0;
    }
    int nv_rs_drm_validate_gem_import_userspace(u64 address, u64 size, u64 page_size, u64 *out_pages_count) {
        if (!address || !size || (address & (page_size - 1)) || (size & (page_size - 1)))
            return -EINVAL;
        *out_pages_count = size / page_size;
        return 0;
    }
    int nv_rs_drm_validate_gem_export_dmabuf(u8 modeset_enabled, u32 pad, u32 obj_type,
                                             u64 nvkms_params_ptr, u64 nvkms_params_size) {
        if (!modeset_enabled) return -EOPNOTSUPP;
        if (pad || !nvkms_params_ptr || nvkms_params_size == 0) return -EINVAL;
        return (obj_type == 0 || obj_type == 1) ? 0 : -EINVAL;
    }
    int nv_rs_drm_validate_semsurf_export_to_syncobj_point(u8 modeset_enabled, u32 ctx_type, u8 syncobj_found) {
        if (!modeset_enabled) return -EOPNOTSUPP;
        if (ctx_type != 3 || !syncobj_found) return -EINVAL;
        return 0;
    }
    int nv_rs_drm_validate_syncobj_get_syncfd(u8 modeset_enabled, u8 syncobj_found) {
        if (!modeset_enabled) return -EOPNOTSUPP;
        return syncobj_found ? 0 : -ENOENT;
    }
    bool nv_rs_rmapi_sgt_needs_sync(struct pci_dev *pdev, struct sg_table *sgt) {
        (void)pdev; (void)sgt; return false;
    }
    bool nv_rs_kms_semsurf_cancel_advances(struct nv_rs_kms_semsurf *ss) {
        (void)ss; return M.semsurf_cancel_advances_ret;
    }
    int nv_rs_kms_semsurf_advance(struct nv_rs_kms_semsurf *ss, u64 index, u64 pre, u64 post) {
        (void)ss; (void)index; (void)pre;
        assert(M.active_spinlocks == 0);
        M.semsurf_advance_calls++;
        M.last_semsurf_signaled_val = post;
        return 0;
    }
    void nv_rs_kms_boot_route(struct nv_rs_kms_device *dev, u32 *head, u32 *dpy, u32 *side_mask) {
        (void)dev;
        *head = M.boot_head;
        *dpy = M.boot_dpy;
        *side_mask = M.boot_sides;
    }

    /* KMS ops callbacks */
    static u32 kms_enumerate_gpus(u32 *ids, u32 max_gpus) {
        u32 n = min(M.enum_gpu_count, max_gpus);
        for (u32 i = 0; i < n; i++) ids[i] = M.enum_gpu_ids[i];
        return n;
    }
    static int kms_set_drm_callbacks(const struct nv_rs_kms_drm_callbacks *cb) {
        if (cb) { M.captured_cbs = cb; M.cbs_registered = true; }
        else { M.captured_cbs = NULL; M.cbs_registered = false; }
        return 0;
    }
    static int kms_open_device(u32 gpu_id, struct nv_rs_kms_device **out) {
        M.open_dev_calls++;
        struct nv_rs_kms_device *kd = kzalloc(sizeof(*kd), GFP_KERNEL);
        kd->gpu_id = gpu_id;
        *out = kd;
        return 0;
    }
    static void kms_close_device(struct nv_rs_kms_device *dev) {
        M.close_dev_calls++;
        kfree(dev);
    }
    static int kms_get_gpu_caps(struct nv_rs_kms_device *dev, struct nv_rs_kms_gpu_caps *caps) {
        memset(caps, 0, sizeof(*caps));
        caps->gpu_id = dev->gpu_id;
        caps->display_present = M.caps_display_present;
        caps->max_heads = M.caps_max_heads;
        caps->generic_page_kind = M.caps_page_kind;
        caps->page_kind_generation = M.caps_page_kind_gen;
        caps->sector_layout = M.caps_sector_layout;
        caps->core_channel_class = M.caps_core_class;
        caps->window_channel_class = M.caps_window_class;
        caps->os_device_ptr = M.caps_os_dev_ptr;
        return 0;
    }
    static int kms_query_bound_gpu(u32 gpu_id, struct nv_rs_kms_gpu_caps *caps) {
        struct nv_rs_kms_device tmp = { .gpu_id = gpu_id };
        return kms_get_gpu_caps(&tmp, caps);
    }
    static int kms_query_connectors(struct nv_rs_kms_device *dev, struct nv_rs_kms_connector_info *out,
                                    u32 max_conns, u32 *out_count) {
        (void)dev;
        u32 n = min(M.conn_count, max_conns);
        for (u32 i = 0; i < n; i++) {
            memset(&out[i], 0, sizeof(out[i]));
            out[i].dpy_id = M.conn_dpy_ids[i];
            out[i].type = M.conn_types[i];
            out[i].connected = M.conn_connected[i];
            out[i].possible_heads = M.conn_possible_heads[i] ? M.conn_possible_heads[i] : 0x3u;
            out[i].physical_index = M.conn_phys_idx[i];
            out[i].physical_location = M.conn_phys_loc[i];
            out[i].or_type = M.conn_or_type[i];
            out[i].or_protocol = M.conn_or_proto[i];
            out[i].ddc_partners = M.conn_ddc_partners[i];
        }
        *out_count = n;
        return 0;
    }
    static int kms_get_edid(struct nv_rs_kms_device *dev, u32 dpy_id, u8 *buf, u32 buf_len, u32 *out_len) {
        (void)dev;
        M.last_get_edid_dpy_id = dpy_id;
        if (M.get_edid_rc) return M.get_edid_rc;
        u32 n = min(M.get_edid_len, buf_len);
        memcpy(buf, M.edid_data, n);
        *out_len = n;
        return 0;
    }
    static struct nv_rs_kms_memory *kms_alloc_memory(struct nv_rs_kms_device *dev, u64 size,
                                                     u8 bl, u8 comp, u32 flags) {
        (void)dev;
        M.alloc_mem_calls++;
        M.last_alloc_flags = flags;
        if (M.alloc_fail) return NULL;
        struct nv_rs_kms_memory *m = kzalloc(sizeof(*m), GFP_KERNEL);
        m->handle_id = 0xabc000ULL + (u64)M.alloc_mem_calls;
        m->size = size;
        m->page_count = (u32)(size >> PAGE_SHIFT);
        m->block_linear = bl;
        m->compressible = comp;
        mutex_init(&m->bar1_lock);
        mutex_init(&m->bar1_revoke_lock);
        INIT_LIST_HEAD(&m->bar1_revokers);
        bool force_sysmem = (flags & NV_RS_KMS_ALLOC_FORCE_SYSMEM) != 0;
        if (M.alloc_vidmem && !force_sysmem) {
            m->is_vidmem = 1;
            m->bar1_phys = M.alloc_bar1_phys;
            m->bar1_cookie = M.alloc_bar1_cookie;
            m->rm_ctxdma_handle = M.alloc_rm_ctxdma;
        } else {
            m->is_vidmem = 0;
            m->rm_ctxdma_handle = M.alloc_rm_ctxdma;
            u32 np = m->page_count ? m->page_count : 1;
            if (np > MOCK_MAX_PAGES) np = MOCK_MAX_PAGES;
            m->pages = kzalloc(sizeof(struct page *) * np, GFP_KERNEL);
            for (u32 i = 0; i < np; i++) m->pages[i] = &M.pages[i];
            m->page_count = np;
        }
        M.last_alloc_mem = m;
        return m;
    }
    static struct nv_rs_kms_memory *kms_import_memory(struct nv_rs_kms_device *dev, u64 id, u64 size) {
        (void)id;
        return kms_alloc_memory(dev, size, 0, 0, 0);
    }
    static struct nv_rs_kms_memory *kms_import_memory_fd(struct nv_rs_kms_device *dev, u32 fd, u64 size, u8 is_vidmem) {
        (void)fd;
        return kms_alloc_memory(dev, size, 0, 0, is_vidmem ? 0 : NV_RS_KMS_ALLOC_FORCE_SYSMEM);
    }
    static int kms_export_memory(struct nv_rs_kms_device *dev, struct nv_rs_kms_memory *mem, u64 *out_id) {
        (void)dev;
        *out_id = mem->handle_id;
        return 0;
    }
    static int kms_export_memory_fd(struct nv_rs_kms_device *dev, struct nv_rs_kms_memory *mem, u32 fd) {
        (void)dev; (void)mem; (void)fd;
        return 0;
    }
    static int kms_export_dmabuf_sgt_fd(struct nv_rs_kms_device *dev, const struct sg_table *sgt, u64 size,
                                        u32 fd, void (*rel)(void *), void *priv, struct module *owner) {
        (void)dev; (void)sgt; (void)size; (void)fd;
        if (rel) rel(priv);
        if (owner) module_put(owner);
        return 0;
    }
    static int kms_map_bar1(struct nv_rs_kms_device *dev, struct nv_rs_kms_memory *mem) {
        (void)dev;
        return mem->bar1_phys ? 0 : -ENOMEM; /* the allocation sets it */
    }

    static void kms_free_memory(struct nv_rs_kms_device *dev, struct nv_rs_kms_memory *mem) {
        (void)dev;
        M.free_mem_calls++;
        kfree(mem->pages);
        kfree(mem);
    }
    static void kms_disown_memory(struct nv_rs_kms_device *dev, struct nv_rs_kms_memory *mem) {
        (void)dev; (void)mem;
        M.disown_mem_calls++;
    }
    static int kms_commit_head(struct nv_rs_kms_device *dev, const struct nv_rs_kms_head_commit *c) {
        (void)dev;
        M.commit_head_calls++;
        M.last_commit_head = c->head;
        M.last_commit_dpy_id = c->dpy_id;
        M.last_commit_enable = c->enable;
        M.last_commit_audio_eld_len = c->audio_eld_len;
        memcpy(M.last_commit_audio_eld, c->audio_eld, sizeof(M.last_commit_audio_eld));
        M.last_commit_hdisplay = c->mode.hdisplay;
        M.last_commit_vdisplay = c->mode.vdisplay;
        M.last_commit_pclk = c->mode.pixel_clock_khz;
        M.last_commit_primary_mem = c->primary_mem;
        M.last_commit_fb_w = c->fb_width;
        M.last_commit_fb_h = c->fb_height;
        M.last_commit_fb_pitch = c->fb_pitch;
        M.last_commit_fb_format = c->fb_format;
        M.last_commit_cursor_mem = c->cursor_mem;
        M.last_commit_cursor_x = c->cursor_x;
        M.last_commit_cursor_y = c->cursor_y;
        return 0;
    }
    static int kms_move_cursor(struct nv_rs_kms_device *dev, u32 head, s32 x, s32 y) {
        (void)dev; (void)head; (void)x; (void)y;
        M.move_cursor_calls++;
        return M.move_cursor_rc;
    }
    static int kms_validate_mode(struct nv_rs_kms_device *dev, u32 dpy, u32 type, u32 sor,
                                 const struct nv_rs_kms_mode_timings *tm, u32 fmt) {
        (void)dev; (void)type; (void)sor; (void)tm; (void)fmt;
        M.validate_mode_calls++;
        M.last_validate_dpy_id = dpy;
        return M.validate_mode_rc;
    }
    static int kms_enable_vblank(struct nv_rs_kms_device *dev, u32 head) {
        (void)dev; (void)head; M.enable_vblank_calls++; return 0;
    }
    static void kms_disable_vblank(struct nv_rs_kms_device *dev, u32 head) {
        (void)dev; (void)head; M.disable_vblank_calls++;
    }
    static int kms_get_crc32(struct nv_rs_kms_device *dev, u32 head, u32 *c, u32 *r, u32 *o) {
        (void)dev; (void)head;
        if (M.get_crc32_rc) return M.get_crc32_rc;
        *c = M.crc_comp; *r = M.crc_rg; *o = M.crc_out;
        return 0;
    }
    static struct nv_rs_kms_semsurf *kms_semsurf_create(struct nv_rs_kms_device *dev, u64 size) {
        (void)dev;
        M.semsurf_create_calls++;
        struct nv_rs_kms_semsurf *ss = kzalloc(sizeof(*ss), GFP_KERNEL);
        ss->size = size;
        M.last_semsurf = ss;
        return ss;
    }
    static struct nv_rs_kms_semsurf *kms_semsurf_import(struct nv_rs_kms_device *dev, u32 c, u32 o, u64 size) {
        (void)c; (void)o;
        return kms_semsurf_create(dev, size);
    }
    static void kms_semsurf_destroy(struct nv_rs_kms_device *dev, struct nv_rs_kms_semsurf *ss) {
        (void)dev;
        M.semsurf_destroy_calls++;
        kfree(ss);
    }
    static int kms_semsurf_read(struct nv_rs_kms_semsurf *ss, u64 index, u64 *value) {
        (void)ss; (void)index;
        *value = M.semsurf_read_val;
        return 0;
    }
    static int kms_semsurf_signal(struct nv_rs_kms_semsurf *ss, u64 index, u64 value) {
        (void)ss; (void)index;
        M.semsurf_signal_calls++;
        M.last_semsurf_signaled_val = value;
        return 0;
    }
    static int kms_semsurf_register_waiter(struct nv_rs_kms_semsurf *ss, u64 index, u64 wait_value,
                                           nv_rs_kms_semsurf_cb_t cb, void *ctx,
                                           struct nv_rs_kms_semsurf_waiter **out_waiter) {
        (void)ss;
        M.semsurf_register_waiter_calls++;
        if (M.semsurf_register_waiter_rc)
            return M.semsurf_register_waiter_rc;
        if (M.semsurf_read_val >= wait_value)
            return 1;
        struct nv_rs_kms_semsurf_waiter *w = kzalloc(sizeof(*w), GFP_KERNEL);
        w->cb = cb; w->ctx = ctx; w->index = index; w->wait_value = wait_value;
        M.last_waiter = w;
        *out_waiter = w;
        return 0;
    }
    static bool kms_semsurf_cancel_waiter(struct nv_rs_kms_semsurf *ss, struct nv_rs_kms_semsurf_waiter *w) {
        (void)ss;
        M.semsurf_cancel_waiter_calls++;
        if (!w) return false;
        if (M.last_waiter == w) M.last_waiter = NULL;
        kfree(w);
        return true;
    }
    static int kms_grant_permissions(struct nv_rs_kms_device *dev, u64 issuer_id, s32 fd, u32 dpy, u32 type) {
        (void)dev; (void)fd; (void)dpy; (void)type;
        M.grant_perm_calls++;
        M.last_grant_issuer = issuer_id;
        return 0;
    }
    static int kms_revoke_permissions(struct nv_rs_kms_device *dev, u64 issuer_id, u32 dpy, u32 type) {
        (void)dev; (void)issuer_id; (void)dpy; (void)type;
        M.revoke_perm_calls++;
        return 0;
    }
    static void kms_release_issuer_permissions(u64 issuer_id) {
        (void)issuer_id;
        M.release_issuer_calls++;
    }
    static int kms_prepare_scanout(struct nv_rs_kms_device *dev, struct nv_rs_kms_memory *mem) {
        (void)dev; (void)mem;
        M.prepare_scanout_calls++;
        return M.prepare_scanout_rc;
    }
    static void kms_set_drm_master(u32 gpu_id, u32 pid, u64 start_time) {
        (void)gpu_id; (void)start_time;
        M.set_drm_master_calls++;
        M.last_master_pid = pid;
    }

    int nv_rs_kms_get_ops_v2(struct nv_rs_kms_ops *out, u32 abi_version,
                             size_t ops_size, size_t head_commit_size) {
        assert(abi_version == NV_RS_KMS_ABI_VERSION);
        assert(ops_size == sizeof(*out));
        assert(head_commit_size == sizeof(struct nv_rs_kms_head_commit));
        if (M.kms_get_ops_rc) return M.kms_get_ops_rc;
        memset(out, 0, sizeof(*out));
        out->enumerate_gpus = kms_enumerate_gpus;
        out->set_drm_callbacks = kms_set_drm_callbacks;
        out->open_device = kms_open_device;
        out->close_device = kms_close_device;
        out->get_gpu_caps = kms_get_gpu_caps;
        out->query_connectors = kms_query_connectors;
        out->get_edid = kms_get_edid;
        out->alloc_memory = kms_alloc_memory;
        out->import_memory = kms_import_memory;
        out->import_memory_fd = kms_import_memory_fd;
        out->export_memory = kms_export_memory;
        out->export_memory_fd = kms_export_memory_fd;
        out->export_dmabuf_sgt_fd = kms_export_dmabuf_sgt_fd;
        out->free_memory = kms_free_memory;
        out->map_bar1 = kms_map_bar1;
        out->disown_memory = kms_disown_memory;
        out->commit_head = kms_commit_head;
        out->move_cursor = kms_move_cursor;
        out->validate_mode = kms_validate_mode;
        out->enable_vblank = kms_enable_vblank;
        out->disable_vblank = kms_disable_vblank;
        out->get_crc32 = kms_get_crc32;
        out->semsurf_create = kms_semsurf_create;
        out->semsurf_import = kms_semsurf_import;
        out->semsurf_destroy = kms_semsurf_destroy;
        out->semsurf_read = kms_semsurf_read;
        out->semsurf_signal = kms_semsurf_signal;
        out->semsurf_register_waiter = kms_semsurf_register_waiter;
        out->semsurf_cancel_waiter = kms_semsurf_cancel_waiter;
        out->grant_permissions = kms_grant_permissions;
        out->revoke_permissions = kms_revoke_permissions;
        out->release_issuer_permissions = kms_release_issuer_permissions;
        out->prepare_scanout = kms_prepare_scanout;
        out->set_drm_master = kms_set_drm_master;
        out->query_bound_gpu = kms_query_bound_gpu;
        return 0;
    }
    """
)

TEST_HARNESS_C = textwrap.dedent(
    r"""
    #include "mock_drm_state.h"
    #include "nv_rs_kms_abi.h"

    extern int mock_drm_module_init(void);
    extern void mock_drm_module_exit(void);
    extern bool *mock_param_modeset(void);
    extern bool *mock_param_fbdev(void);
    extern bool *mock_param_compat_drm_name(void);

    /* Exact UAPI mirrors matching nvidia_rs_drm.c */
    struct uapi_get_dev_info {
        u32 gpu_id, mig_device, primary_index, supports_alloc;
        u32 generic_page_kind, page_kind_generation, sector_layout;
        u32 supports_sync_fd, supports_semsurf;
    };
    struct uapi_client_cap { u64 capability; u64 value; };
    struct uapi_unique_id { u64 id; };
    struct uapi_crc32 { u32 crtc_id; u32 crc32; };
    struct uapi_crc_entry { u32 value; u8 supported; u8 p0; u16 p1; };
    struct uapi_crc32_v2 {
        u32 crtc_id;
        struct uapi_crc_entry comp, rg, out;
    };
    struct uapi_dpy_for_conn { u32 connectorId; u32 dpyId; };
    struct uapi_conn_for_dpy { u32 dpyId; u32 connectorId; };
    struct uapi_grant_perm { s32 fd; u32 dpyId; u32 type; };
    struct uapi_revoke_perm { u32 dpyId; u32 type; };
    struct uapi_alloc_nvkms {
        u32 handle; u8 block_linear; u8 compressible; u16 __pad0;
        u64 memory_size; u32 flags; u32 __pad1;
    };
    struct uapi_import_user { u64 size; u64 address; u32 handle; };
    struct uapi_map_offset { u32 handle; u32 __pad; u64 offset; };
    struct uapi_identify { u32 handle; u32 object_type; };
    struct uapi_semsurf_ctx {
        u64 index; u64 nvkms_params_ptr; u64 nvkms_params_size;
        u32 handle; u32 __pad;
    };
    struct uapi_semsurf_fence_create {
        u32 fence_context_handle; u32 timeout_value_ms;
        u64 wait_value; s32 fd; u32 __pad;
    };
    struct uapi_semsurf_fence_wait {
        u32 fence_context_handle; s32 fd; u64 pre_wait_value; u64 post_wait_value;
    };
    struct uapi_semsurf_fence_attach {
        u32 handle; u32 fence_context_handle;
        u32 timeout_value_ms; u32 shared; u64 wait_value;
    };
    struct uapi_export_syncobj {
        u32 fence_context_handle; u32 syncobj_handle; u64 wait_value; u64 syncobj_point;
    };
    struct uapi_syncobj_syncfd {
        u32 syncobj_handle; s32 fd; u64 syncobj_point;
    };

    static drm_ioctl_t *find_ioctl(struct drm_driver *drv, unsigned int nr)
    {
        for (int i = 0; i < drv->num_ioctls; i++) {
            if ((unsigned int)_IOC_NR(drv->ioctls[i].cmd) == (unsigned int)(DRM_COMMAND_BASE + nr))
                return drv->ioctls[i].func;
        }
        assert(0 && "ioctl not found");
        return NULL;
    }

    static void close_handle(struct drm_file *fp, u32 handle)
    {
        assert(handle > 0 && handle < MOCK_MAX_HANDLES && M.handles[handle] != NULL);
        struct drm_gem_object *obj = M.handles[handle];
        M.handles[handle] = NULL;
        if (obj->funcs && obj->funcs->close)
            obj->funcs->close(obj, fp);
        drm_gem_object_put(obj);
    }

    static void close_fd(int fd)
    {
        assert(fd >= 0 && fd < MOCK_MAX_FDS && M.fds[fd] != NULL);
        struct file *f = M.fds[fd];
        M.fds[fd] = NULL;
        fput(f);
    }

    static void zap_mem_bar1_revokers(struct nv_rs_kms_memory *mem)
    {
        struct nv_rs_kms_bar1_revoker *rev, *tmp;
        LIST_HEAD(local);

        mutex_lock(&mem->bar1_lock);
        mem->bar1_revoked = true;
        mutex_unlock(&mem->bar1_lock);

        mutex_lock(&mem->bar1_revoke_lock);
        list_splice_init(&mem->bar1_revokers, &local);
        mutex_unlock(&mem->bar1_revoke_lock);

        list_for_each_entry_safe(rev, tmp, &local, link) {
            list_del_init(&rev->link);
            if (rev->revoke)
                assert(rev->revoke(rev, jiffies + HZ, true) == 0);
        }
    }

    static void test_init_probe_and_callbacks(void)
    {
        mock_drm_reset();
        struct pci_dev pdev;
        struct pci_bus pbus = { .number = 0x10, .domain_nr = 0 };
        memset(&pdev, 0, sizeof(pdev));
        pdev.dev.bus = &pci_bus_type;
        pdev.bus = &pbus;
        pdev.devfn = 0;
        pdev.class = (PCI_BASE_CLASS_DISPLAY << 16);

        /* Start with 0 enumerated GPUs -> placeholder created; then live gpu_probe replaces it */
        M.enum_gpu_count = 0;
        M.caps_os_dev_ptr = NULL;
        *mock_param_compat_drm_name() = false;
        *mock_param_fbdev() = true;
        assert(mock_drm_module_init() == 0);
        assert(M.captured_driver != NULL);
        assert(strcmp(M.captured_driver->name, "nvidia-rs-drm") == 0);
        assert((M.captured_driver->driver_features & (DRIVER_MODESET | DRIVER_ATOMIC)) ==
               (DRIVER_MODESET | DRIVER_ATOMIC));
        assert(M.registered_dev_count == 1);
        assert(M.fbdev_setup_calls == 1);
        assert(M.aperture_remove_calls == 0); /* platform placeholder has no pdev */

        /* Live GPU probe for same gpu_id=0 with real PCI device replaces placeholder & removes aperture */
        M.caps_os_dev_ptr = &pdev.dev;
        M.captured_cbs->gpu_probe(0);
        assert(M.registered_dev_count == 2);
        assert(M.aperture_remove_calls == 1);
        assert(M.close_dev_calls == 1); /* old placeholder KMS closed */

        /* Suspend, resume, hotplug, vblank callbacks */
        M.captured_cbs->gpu_suspend(0);
        assert(M.poll_disable_calls == 1);
        M.captured_cbs->gpu_resume(0);
        assert(M.poll_enable_calls == 1 && M.hotplug_event_calls == 1);
        M.captured_cbs->hotplug(0, 0x100u);
        assert(M.hotplug_event_calls == 2);
        M.captured_cbs->vblank(0, 0);
        assert(M.vblank_handle_calls == 1);
        /* Out-of-range head does not trigger vblank */
        M.captured_cbs->vblank(0, 9);
        assert(M.vblank_handle_calls == 1);

        /* gpu_remove tears down device cleanly */
        M.captured_cbs->gpu_remove(0);
        assert(M.close_dev_calls == 2);

        mock_drm_module_exit();
        assert(!M.cbs_registered);
        mock_drm_assert_clean();
    }

    static void test_ioctls_and_master(void)
    {
        mock_drm_reset();
        M.enum_gpu_count = 1;
        M.enum_gpu_ids[0] = 0x101u;
        M.boot_head = 1; /* register head 1 first */
        assert(mock_drm_module_init() == 0);
        struct drm_device *dev = M.registered_devs[0];
        struct drm_driver *drv = M.captured_driver;

        struct file f1 = { .refs = 1 };
        struct drm_file fp;
        memset(&fp, 0, sizeof(fp));
        fp.filp = &f1;
        fp.stereo_allowed = true;
        fp.universal_planes = true;
        fp.atomic = true;
        fp.is_master = true;
        assert(drv->open(dev, &fp) == 0);

        /* Unique ID */
        struct uapi_unique_id uid = { 0 };
        assert(find_ioctl(drv, 0x18)(dev, &uid, &fp) == 0);
        assert(uid.id > 0);

        /* GET_DEV_INFO */
        struct uapi_get_dev_info info;
        assert(find_ioctl(drv, 0x03)(dev, &info, &fp) == 0);
        assert(info.gpu_id == 0x101u && info.supports_alloc == 1 && info.supports_semsurf == 1);
        assert(info.generic_page_kind == 0xfe && info.page_kind_generation == 2 && info.sector_layout == 1);

        /* GET_CLIENT_CAPABILITY */
        struct uapi_client_cap cap = { .capability = DRM_CLIENT_CAP_ATOMIC };
        assert(find_ioctl(drv, 0x08)(dev, &cap, &fp) == 0 && cap.value == 1);
        cap.capability = 999;
        assert(find_ioctl(drv, 0x08)(dev, &cap, &fp) == -EINVAL);

        /* DMABUF_SUPPORTED & FENCE_SUPPORTED */
        assert(find_ioctl(drv, 0x0f)(dev, NULL, &fp) == 0);
        assert(find_ioctl(drv, 0x04)(dev, NULL, &fp) == 0);

        /* CRC32 & CRC32_V2 */
        struct drm_crtc *first_crtc = list_first_entry(&dev->mode_config.crtc_list, struct drm_crtc, head);
        M.crc_comp = 0x1111u; M.crc_rg = 0x2222u; M.crc_out = 0x3333u;
        struct uapi_crc32 crc = { .crtc_id = first_crtc->base.id };
        assert(find_ioctl(drv, 0x00)(dev, &crc, &fp) == 0 && crc.crc32 == 0x1111u);

        struct uapi_crc32_v2 crc2 = { .crtc_id = first_crtc->base.id };
        assert(find_ioctl(drv, 0x0c)(dev, &crc2, &fp) == 0);
        assert(crc2.comp.supported == 1 && crc2.comp.value == 0x1111u);
        assert(crc2.rg.supported == 1 && crc2.rg.value == 0x2222u);
        assert(crc2.out.supported == 1 && crc2.out.value == 0x3333u);

        M.get_crc32_rc = -EOPNOTSUPP;
        assert(find_ioctl(drv, 0x0c)(dev, &crc2, &fp) == 0);
        assert(crc2.comp.supported == 0 && crc2.rg.supported == 0 && crc2.out.supported == 0);
        M.get_crc32_rc = 0;

        /* DPY <-> CONNECTOR */
        struct drm_connector *conn = list_first_entry(&dev->mode_config.connector_list, struct drm_connector, head);
        struct uapi_dpy_for_conn dfc = { .connectorId = conn->base.id };
        assert(find_ioctl(drv, 0x10)(dev, &dfc, &fp) == 0 && dfc.dpyId == 0x100u);
        struct uapi_conn_for_dpy cfd = { .dpyId = 0x100u };
        assert(find_ioctl(drv, 0x11)(dev, &cfd, &fp) == 0 && cfd.connectorId == conn->base.id);
        cfd.dpyId = 0xdeadbeefu;
        assert(find_ioctl(drv, 0x11)(dev, &cfd, &fp) == -EINVAL);

        /* Permissions grant/revoke & issuer bit 63 */
        struct uapi_grant_perm gp = { .fd = 3, .dpyId = 0x100u, .type = 1 };
        assert(find_ioctl(drv, 0x12)(dev, &gp, &fp) == 0);
        assert(M.grant_perm_calls == 1 && M.last_grant_issuer == ((1ULL << 63) | uid.id));
        struct uapi_revoke_perm rp = { .dpyId = 0x100u, .type = 1 };
        assert(find_ioctl(drv, 0x13)(dev, &rp, &fp) == 0 && M.revoke_perm_calls == 1);

        /* Master set & drop (modeset=1, fbdev=0 -> atomic shutdown on drop) */
        drv->master_set(dev, &fp, true);
        drv->master_set(dev, &fp, false);
        drv->master_drop(dev, &fp);
        assert(M.atomic_shutdown_calls == 1);

        drv->postclose(dev, &fp);
        assert(M.release_issuer_calls == 1);

        mock_drm_module_exit();
        mock_drm_assert_clean();
    }

    static void test_gem_mmap_vmap_and_bar1_revoke(void)
    {
        mock_drm_reset();
        M.enum_gpu_count = 1;
        M.enum_gpu_ids[0] = 0x202u;
        assert(mock_drm_module_init() == 0);
        struct drm_device *dev = M.registered_devs[0];
        struct drm_driver *drv = M.captured_driver;

        struct file f1 = { .refs = 1 };
        struct drm_file fp;
        memset(&fp, 0, sizeof(fp));
        fp.filp = &f1;
        drm_dev_get(dev);
        assert(drv->open(dev, &fp) == 0);

        /* 1. Vidmem NVKMS GEM: alloc, identify, map_offset, mmap, BAR1 fault, BAR1 revoke -> SIGBUS */
        M.alloc_vidmem = true;
        M.alloc_bar1_phys = 0xe1000000ULL;
        struct uapi_alloc_nvkms ap = { .memory_size = PAGE_SIZE * 2, .block_linear = 0 };
        assert(find_ioctl(drv, 0x0b)(dev, &ap, &fp) == 0 && ap.handle > 0);
        struct drm_gem_object *vid_obj = M.handles[ap.handle];
        struct nv_rs_kms_memory *vid_mem = M.last_alloc_mem;

        struct uapi_identify idp = { .handle = ap.handle };
        assert(find_ioctl(drv, 0x0e)(dev, &idp, &fp) == 0 && idp.object_type == 0);

        struct uapi_map_offset mop = { .handle = ap.handle };
        assert(find_ioctl(drv, 0x0a)(dev, &mop, &fp) == 0 && mop.offset != 0);

        /* Non-fbdev vidmem refuses kernel vmap and pin/get_sg_table */
        struct iosys_map map;
        assert(vid_obj->funcs->vmap(vid_obj, &map) == -EOPNOTSUPP);
        assert(vid_obj->funcs->pin(vid_obj) == -EOPNOTSUPP);
        assert(PTR_ERR(vid_obj->funcs->get_sg_table(vid_obj)) == -EOPNOTSUPP);

        /* mmap requires VM_SHARED */
        struct vm_area_struct vma;
        memset(&vma, 0, sizeof(vma));
        vma.vm_start = 0x100000UL;
        vma.vm_end = 0x102000UL;
        vma.vm_pgoff = drm_vma_node_start(&vid_obj->vma_node);
        vma.vm_flags = VM_READ | VM_WRITE;
        vma.vm_private_data = vid_obj;
        assert(vid_obj->funcs->mmap(vid_obj, &vma) == -EINVAL);

        vma.vm_flags |= VM_SHARED;
        assert(vid_obj->funcs->mmap(vid_obj, &vma) == 0);
        assert((vma.vm_flags & (VM_IO | VM_PFNMAP | VM_DONTEXPAND | VM_DONTDUMP)) ==
               (VM_IO | VM_PFNMAP | VM_DONTEXPAND | VM_DONTDUMP));
        assert(M.active_iomaps == 1); /* bar1_wc registered */

        struct vm_fault vmf = { .vma = &vma, .pgoff = vma.vm_pgoff + 1, .address = vma.vm_start + PAGE_SIZE };
        assert(vma.vm_ops->fault(&vmf) == VM_FAULT_NOPAGE);
        assert(M.last_inserted_pfn == (0xe1000000ULL >> PAGE_SHIFT) + 1);

        /* Direct BAR1 revocation via kms_mem->bar1_revokers (nv_rs_gem_revoke_bar1) */
        zap_mem_bar1_revokers(vid_mem);
        assert(M.active_iomaps == 0);
        assert(M.unmap_range_calls >= 1);
        assert(vma.vm_ops->fault(&vmf) == VM_FAULT_SIGBUS);

        /* Re-test with fbdev_ttm dumb buffer: revocable BAR1 vmap -> nv_rs_fbdev_revoke_bar1 */
        struct drm_file fb_fp;
        memset(&fb_fp, 0, sizeof(fb_fp)); /* filp == NULL -> kernel client */
        struct drm_fb_helper fbh = { .client = { .file = &fb_fp } };
        dev->fb_helper = &fbh;
        struct drm_mode_create_dumb dumb = { .width = 64, .height = 64, .bpp = 32 };
        assert(drv->dumb_create(&fb_fp, dev, &dumb) == 0 && dumb.handle > 0);
        struct drm_gem_object *fb_obj = M.handles[dumb.handle];
        struct nv_rs_kms_memory *fb_mem = M.last_alloc_mem;
        assert(fb_obj->funcs->vmap(fb_obj, &map) == 0 && map.is_iomem);
        assert(M.active_iomaps == 1);
        fb_obj->funcs->vunmap(fb_obj, &map);
        /* vunmap leaves BAR1 ioremap cached until revocation or free */
        assert(M.active_iomaps == 1);
        zap_mem_bar1_revokers(fb_mem);
        assert(M.active_iomaps == 0);
        assert(fb_obj->funcs->vmap(fb_obj, &map) == -ENODEV);
        dev->fb_helper = NULL;

        /* 2. Sysmem NVKMS GEM: vmap caches kmap_addr, pin & get_sg_table succeed, GPU removal disowns it */
        M.alloc_vidmem = false;
        struct uapi_alloc_nvkms sp = { .memory_size = PAGE_SIZE };
        assert(find_ioctl(drv, 0x0b)(dev, &sp, &fp) == 0 && sp.handle > 0);
        struct drm_gem_object *sys_obj = M.handles[sp.handle];
        assert(sys_obj->funcs->vmap(sys_obj, &map) == 0 && !map.is_iomem);
        assert(sys_obj->funcs->pin(sys_obj) == 0);
        struct sg_table *sgt = sys_obj->funcs->get_sg_table(sys_obj);
        assert(!IS_ERR(sgt) && sgt->nents == 1);
        sg_free_table(sgt);
        kfree(sgt);

        /* 3. Usermemory import: pin, mmap, fault, close */
        struct uapi_import_user iu = { .address = 0x500000ULL, .size = PAGE_SIZE * 2 };
        assert(find_ioctl(drv, 0x02)(dev, &iu, &fp) == 0 && iu.handle > 0);
        struct drm_gem_object *u_obj = M.handles[iu.handle];
        struct vm_area_struct uvma;
        memset(&uvma, 0, sizeof(uvma));
        uvma.vm_start = 0x200000UL;
        uvma.vm_end = 0x202000UL;
        uvma.vm_pgoff = drm_vma_node_start(&u_obj->vma_node);
        uvma.vm_flags = VM_SHARED | VM_READ | VM_WRITE;
        uvma.vm_private_data = u_obj;
        assert(u_obj->funcs->mmap(u_obj, &uvma) == 0);
        struct vm_fault uvmf = { .vma = &uvma, .pgoff = uvma.vm_pgoff, .address = uvma.vm_start };
        assert(uvma.vm_ops->fault(&uvmf) == 0 && uvmf.page != NULL);
        put_page(uvmf.page);

        /* Trigger GPU removal while sys_obj & vid_obj are live: vid_obj freed now, sys_obj disowned */
        M.captured_cbs->gpu_remove(0x202u);
        assert(M.disown_mem_calls == 1);
        assert(M.free_mem_calls >= 2); /* vid_obj + fb_obj freed immediately on detach */

        /* Subsequent BAR1 fault sees no kms_dev -> SIGBUS */
        assert(vma.vm_ops->fault(&vmf) == VM_FAULT_SIGBUS);

        close_handle(&fp, iu.handle);
        close_handle(&fp, sp.handle);
        close_handle(&fb_fp, dumb.handle);
        close_handle(&fp, ap.handle);
        drv->postclose(dev, &fp);
        drm_dev_put(dev);

        mock_drm_module_exit();
        mock_drm_assert_clean();
    }

    static void test_semsurf_and_syncobj_fences(void)
    {
        mock_drm_reset();
        M.enum_gpu_count = 1;
        M.enum_gpu_ids[0] = 0x303u;
        assert(mock_drm_module_init() == 0);
        struct drm_device *dev = M.registered_devs[0];
        struct drm_driver *drv = M.captured_driver;

        struct file f1 = { .refs = 1 };
        struct drm_file fp;
        memset(&fp, 0, sizeof(fp));
        fp.filp = &f1;
        assert(drv->open(dev, &fp) == 0);

        /* Create SEMSURF fence context */
        struct uapi_semsurf_ctx ctxp;
        memset(&ctxp, 0, sizeof(ctxp));
        ctxp.index = 0;
        assert(find_ioctl(drv, 0x14)(dev, &ctxp, &fp) == 0 && ctxp.handle > 0);
        assert(M.semsurf_create_calls == 1);

        /* Create SEMSURF fence for wait_value=5 while current value=0 -> arms waiter */
        M.semsurf_read_val = 0;
        struct uapi_semsurf_fence_create fcp = {
            .fence_context_handle = ctxp.handle,
            .wait_value = 5,
            .timeout_value_ms = 1000,
            .fd = -1,
        };
        assert(find_ioctl(drv, 0x15)(dev, &fcp, &fp) == 0 && fcp.fd >= 3);
        assert(M.semsurf_register_waiter_calls == 1 && M.last_waiter != NULL);

        /* Fire waiter callback -> signals fence */
        struct nv_rs_kms_semsurf_waiter *w = M.last_waiter;
        M.last_waiter = NULL;
        w->cb(w->ctx, 0);
        kfree(w);
        struct sync_file *sf = M.fds[fcp.fd]->private_data;
        assert(sf->fence->signaled == true && sf->fence->error == 0);
        close_fd(fcp.fd);

        /* Create another fence and expire it via timeout_work -> signaled with -ETIMEDOUT */
        struct uapi_semsurf_fence_create fcp2 = {
            .fence_context_handle = ctxp.handle,
            .wait_value = 10,
            .timeout_value_ms = 500,
            .fd = -1,
        };
        assert(find_ioctl(drv, 0x15)(dev, &fcp2, &fp) == 0 && fcp2.fd >= 3);
        assert(M.last_delayed_work != NULL);
        mock_run_delayed_work(M.last_delayed_work);
        sf = M.fds[fcp2.fd]->private_data;
        assert(sf->fence->signaled == true && sf->fence->error == -ETIMEDOUT);
        close_fd(fcp2.fd);

        /* SEMSURF_FENCE_ATTACH to a GEM object's dma_resv */
        struct uapi_alloc_nvkms ap = { .memory_size = PAGE_SIZE };
        assert(find_ioctl(drv, 0x0b)(dev, &ap, &fp) == 0);
        M.semsurf_read_val = 20; /* already reached -> register_waiter returns 1, fence signals immediately */
        M.last_waiter = NULL;
        struct uapi_semsurf_fence_attach fap = {
            .handle = ap.handle,
            .fence_context_handle = ctxp.handle,
            .wait_value = 20,
        };
        assert(find_ioctl(drv, 0x17)(dev, &fap, &fp) == 0);
        assert(M.last_waiter == NULL);
        assert(M.handles[ap.handle]->_resv.attach_count == 1);
        assert(M.handles[ap.handle]->_resv.last_fence->signaled == true);

        /* SEMSURF_FENCE_WAIT on an external unsignaled fence -> firing input fence signals semsurf */
        struct dma_fence *in_fence = kzalloc(sizeof(*in_fence), GFP_KERNEL);
        spinlock_t in_lock = { 0 };
        dma_fence_init64(in_fence, NULL, &in_lock, 99, 1);
        M.sync_fds[20] = in_fence;
        struct uapi_semsurf_fence_wait fwp = {
            .fence_context_handle = ctxp.handle,
            .fd = 20,
            .pre_wait_value = 20,
            .post_wait_value = 21,
        };
        assert(find_ioctl(drv, 0x16)(dev, &fwp, &fp) == 0);
        assert(dma_fence_signal(in_fence) == 0);
        assert(M.semsurf_advance_calls >= 1 && M.last_semsurf_signaled_val == 21);
        M.sync_fds[20] = NULL;
        dma_fence_put(in_fence);

        /* SEMSURF_EXPORT_TO_SYNCOBJ_POINT + SD-14 error cleanup + SYNCOBJ_GET_SYNCFD (including NULL stub) */
        struct drm_syncobj so;
        memset(&so, 0, sizeof(so));
        so.refs = 1;
        M.syncobjs[1] = &so;

        /* SD-14: waiter registration error frees chain without leaking */
        M.semsurf_read_val = 0;
        M.semsurf_register_waiter_rc = -ENOMEM;
        struct uapi_export_syncobj esp = {
            .fence_context_handle = ctxp.handle,
            .syncobj_handle = 1,
            .wait_value = 50,
            .syncobj_point = 7,
        };
        assert(find_ioctl(drv, 0x1d)(dev, &esp, &fp) == -ENOMEM);
        assert(M.fence_chains_live == 0);
        M.semsurf_register_waiter_rc = 0;

        /* Successful export to syncobj timeline point */
        M.semsurf_read_val = 50;
        assert(find_ioctl(drv, 0x1d)(dev, &esp, &fp) == 0);
        assert(so.point == 7 && so.fence != NULL);

        /* SYNCOBJ_GET_SYNCFD rejects future point 8 (> 7), accepts earlier point 6 and exact point 7 */
        struct uapi_syncobj_syncfd sfp_bad = { .syncobj_handle = 1, .fd = -1, .syncobj_point = 8 };
        assert(find_ioctl(drv, 0x1e)(dev, &sfp_bad, &fp) == -EINVAL && sfp_bad.fd == -1);
        struct uapi_syncobj_syncfd sfp_earlier = { .syncobj_handle = 1, .fd = -1, .syncobj_point = 6 };
        assert(find_ioctl(drv, 0x1e)(dev, &sfp_earlier, &fp) == 0 && sfp_earlier.fd >= 3);
        close_fd(sfp_earlier.fd);
        struct uapi_syncobj_syncfd sfp = { .syncobj_handle = 1, .fd = -1, .syncobj_point = 7 };
        assert(find_ioctl(drv, 0x1e)(dev, &sfp, &fp) == 0 && sfp.fd >= 3);
        close_fd(sfp.fd);

        M.syncobj_return_null_fence = true;
        sfp.fd = -1;
        assert(find_ioctl(drv, 0x1e)(dev, &sfp, &fp) == 0 && sfp.fd >= 3);
        sf = M.fds[sfp.fd]->private_data;
        assert(sf->fence->signaled == true);
        close_fd(sfp.fd);
        M.syncobj_return_null_fence = false;

        dma_fence_put(so.fence);
        so.fence = NULL;
        M.syncobjs[1] = NULL;
        assert(so.refs == 1);

        close_handle(&fp, ap.handle);
        close_handle(&fp, ctxp.handle);
        drv->postclose(dev, &fp);

        mock_drm_module_exit();
        mock_drm_assert_clean();
    }

    static void test_fb_dumb_atomic_and_connectors(void)
    {
        mock_drm_reset();
        M.enum_gpu_count = 1;
        M.enum_gpu_ids[0] = 0x404u;
        M.caps_core_class = 0xc67dU;   /* pre-C97D: 31-bit pclk limit applies */
        M.caps_window_class = 0xc67eU; /* pre-C97E: windowed display */
        assert(mock_drm_module_init() == 0);
        struct drm_device *dev = M.registered_devs[0];
        struct drm_driver *drv = M.captured_driver;

        struct file f1 = { .refs = 1 };
        struct drm_file fp;
        memset(&fp, 0, sizeof(fp));
        fp.filp = &f1;
        assert(drv->open(dev, &fp) == 0);

        /* 1. Dumb create: invalid dims rejected; dynamic BAR1 fbdev_ttm retries to forced sysmem */
        struct drm_mode_create_dumb bad_dumb = { .width = 0, .height = 64, .bpp = 32 };
        assert(drv->dumb_create(&fp, dev, &bad_dumb) == -EINVAL);

        struct drm_file fb_fp;
        memset(&fb_fp, 0, sizeof(fb_fp));
        struct drm_fb_helper fbh = { .client = { .file = &fb_fp } };
        dev->fb_helper = &fbh;
        M.alloc_vidmem = true;
        M.alloc_bar1_cookie = 0x1234ULL; /* dynamic BAR1 -> fbdev_mem_needs_sysmem returns true */
        struct drm_mode_create_dumb fb_dumb = { .width = 100, .height = 64, .bpp = 32 };
        assert(drv->dumb_create(&fb_fp, dev, &fb_dumb) == 0);
        assert(fb_dumb.pitch == 512); /* ALIGN(100*4, 256) */
        assert((M.last_alloc_flags & NV_RS_KMS_ALLOC_FORCE_SYSMEM) != 0);
        close_handle(&fb_fp, fb_dumb.handle);
        M.alloc_bar1_cookie = 0;
        dev->fb_helper = NULL;

        /* 2. Framebuffer create validation: compressible mod rejected, unaligned BL pitch rejected, valid linear accepted */
        struct uapi_alloc_nvkms ap = { .memory_size = 64 * 1024 };
        assert(find_ioctl(drv, 0x0b)(dev, &ap, &fp) == 0);
        void *primary_mem = M.last_alloc_mem;
        struct drm_format_info fmt = { .format = DRM_FORMAT_XRGB8888, .num_planes = 1, .cpp = { 4, 0, 0, 0 }, .hsub = 1, .vsub = 1 };
        struct drm_mode_fb_cmd2 cmd;
        memset(&cmd, 0, sizeof(cmd));
        cmd.width = 64;
        cmd.height = 64;
        cmd.pixel_format = DRM_FORMAT_XRGB8888;
        cmd.handles[0] = ap.handle;
        cmd.pitches[0] = 256;

        /* Compressible NVIDIA modifier rejected */
        cmd.flags = DRM_MODE_FB_MODIFIERS;
        cmd.modifier[0] = DRM_FORMAT_MOD_NVIDIA_BLOCK_LINEAR_2D(1, 1, 2, 0xfe, 4);
        assert(PTR_ERR(dev->mode_config.funcs->fb_create(dev, &fp, &fmt, &cmd)) == -EINVAL);

        /* Valid BL modifier with unaligned pitch (260 % 64 != 0) rejected */
        cmd.modifier[0] = DRM_FORMAT_MOD_NVIDIA_BLOCK_LINEAR_2D(0, 1, 2, 0xfe, 4);
        cmd.pitches[0] = 260;
        assert(PTR_ERR(dev->mode_config.funcs->fb_create(dev, &fp, &fmt, &cmd)) == -EINVAL);

        /* Valid linear FB succeeds & calls prepare_scanout */
        cmd.modifier[0] = DRM_FORMAT_MOD_LINEAR;
        cmd.pitches[0] = 256;
        struct drm_framebuffer *fb = dev->mode_config.funcs->fb_create(dev, &fp, &fmt, &cmd);
        assert(!IS_ERR(fb) && M.prepare_scanout_calls == 1);

        /* Distinct second FB for cursor so CRTC commit checks distinguish primary vs cursor memory */
        struct uapi_alloc_nvkms ap_cur = { .memory_size = 64 * 1024 };
        assert(find_ioctl(drv, 0x0b)(dev, &ap_cur, &fp) == 0);
        void *cursor_mem = M.last_alloc_mem;
        assert(primary_mem != NULL && cursor_mem != NULL && primary_mem != cursor_mem);
        struct drm_mode_fb_cmd2 cmd_cur = cmd;
        cmd_cur.handles[0] = ap_cur.handle;
        struct drm_framebuffer *cur_fb = dev->mode_config.funcs->fb_create(dev, &fp, &fmt, &cmd_cur);
        assert(!IS_ERR(cur_fb) && M.prepare_scanout_calls == 2);

        /* 3. Primary & Cursor plane atomic_check + cursor async check/update */
        struct drm_crtc *crtc = list_first_entry(&dev->mode_config.crtc_list, struct drm_crtc, head);
        struct drm_plane *primary = crtc->primary;
        struct drm_plane *cursor = crtc->cursor;
        struct drm_crtc_state *saved_crtc_st = crtc->state;
        if (!crtc->state)
            crtc->funcs->reset(crtc);
        struct drm_crtc_state *cs = crtc->funcs->atomic_duplicate_state(crtc);
        assert(cs != NULL);
        memset(cs, 0, sizeof(*cs));
        cs->crtc = crtc;
        cs->enable = true;
        cs->active = true;
        cs->adjusted_mode.hdisplay = 1920;
        cs->adjusted_mode.vdisplay = 1080;
        cs->adjusted_mode.clock = 148500;

        /* Primary rejects fractional src_x (low 16 bits nonzero) */
        struct drm_plane_state ps;
        memset(&ps, 0, sizeof(ps));
        ps.plane = primary;
        ps.crtc = crtc;
        ps.fb = fb;
        ps.src_x = 1; /* fractional 16.16 */
        ps.src_w = 64u << 16;
        ps.src_h = 64u << 16;
        struct drm_atomic_state st;
        memset(&st, 0, sizeof(st));
        st.dev = dev;
        st.planes[0] = primary;
        st.new_plane_states[0] = &ps;
        st.num_planes = 1;
        st.crtcs[0] = crtc;
        st.new_crtc_states[0] = cs;
        st.num_crtcs = 1;
        assert(primary->helper_private->atomic_check(primary, &st) == -EINVAL);
        ps.src_x = 0;
        assert(primary->helper_private->atomic_check(primary, &st) == 0);

        /* Cursor rejects non-square / invalid size (48x48) and accepts 64x64 */
        struct drm_plane_state cps;
        memset(&cps, 0, sizeof(cps));
        cps.plane = cursor;
        cps.crtc = crtc;
        cps.fb = cur_fb;
        cps.crtc_w = 48;
        cps.crtc_h = 48;
        st.planes[0] = cursor;
        st.new_plane_states[0] = &cps;
        assert(cursor->helper_private->atomic_check(cursor, &st) == -EINVAL);
        cps.crtc_w = 64;
        cps.crtc_h = 64;
        assert(cursor->helper_private->atomic_check(cursor, &st) == 0);

        /* Async cursor update calls nv_kms.move_cursor */
        cps.visible = true;
        cps.crtc_x = 120;
        cps.crtc_y = 240;
        cursor->helper_private->atomic_async_update(cursor, &st);
        assert(M.move_cursor_calls == 1);
        assert(cursor->state->crtc_x == 120 && cursor->state->crtc_y == 240);

        /* 4. Connector detect, get_modes (EDID & no-EDID), mode_valid (31-bit pclk limit), CRTC vblank */
        struct drm_connector *conn = list_first_entry(&dev->mode_config.connector_list, struct drm_connector, head);
        assert(conn->funcs->detect(conn, true) == connector_status_connected);
        M.conn_connected[0] = 0;
        assert(conn->funcs->detect(conn, true) == connector_status_disconnected);

        /* No-EDID fallback returns 1 mode; valid EDID returns 2 modes */
        M.get_edid_rc = -ENOENT;
        assert(conn->helper_private->get_modes(conn) == 1);
        M.get_edid_rc = 0;
        M.get_edid_len = 128;
        assert(conn->helper_private->get_modes(conn) == 2);

        /* mode_valid: <=0 clock -> MODE_CLOCK_LOW; pre-C97D > 2,147,483 kHz -> MODE_CLOCK_HIGH */
        struct drm_display_mode dm = { .clock = 0, .hdisplay = 1920, .vdisplay = 1080 };
        assert(conn->helper_private->mode_valid(conn, &dm) == MODE_CLOCK_LOW);
        dm.clock = 2147484; /* > 0x7fffffff Hz */
        assert(conn->helper_private->mode_valid(conn, &dm) == MODE_CLOCK_HIGH);
        dm.clock = 148500;
        assert(conn->helper_private->mode_valid(conn, &dm) == MODE_OK);
        M.validate_mode_rc = -EINVAL;
        assert(conn->helper_private->mode_valid(conn, &dm) == MODE_CLOCK_HIGH);
        M.validate_mode_rc = 0;

        /* CRTC atomic_check, active atomic_flush, and atomic_disable */
        cs->enable = true;
        cs->active = true;
        cs->mode_changed = true;
        cs->adjusted_mode = dm;
        cs->adjusted_mode.clock = 0;
        assert(crtc->helper_private->atomic_check(crtc, &st) == -EINVAL);
        cs->adjusted_mode.clock = 148500;
        assert(crtc->helper_private->atomic_check(crtc, &st) == 0);

        struct drm_connector_state conn_st;
        memset(&conn_st, 0, sizeof(conn_st));
        conn_st.connector = conn;
        conn_st.crtc = crtc;
        struct drm_connector_state *saved_conn_st = conn->state;
        struct drm_plane_state *saved_prim_st = primary->state;
        struct drm_plane_state *saved_cur_st = cursor->state;
        struct drm_crtc_state *reset_crtc_st = crtc->state;
        conn->state = &conn_st;
        ps.visible = true;
        ps.crtc_w = fb->width;
        ps.crtc_h = fb->height;
        ps.src_w = fb->width << 16;
        ps.src_h = fb->height << 16;
        st.planes[0] = primary;
        st.new_plane_states[0] = &ps;
        st.planes[1] = cursor;
        st.new_plane_states[1] = &cps;
        st.num_planes = 2;
        crtc->state = cs;
        primary->state = &ps;
        cursor->state = &cps;

        M.commit_head_calls = 0;
        crtc->helper_private->atomic_flush(crtc, &st);
        assert(M.commit_head_calls == 1);
        assert(M.last_commit_head == 0);
        assert(M.last_commit_dpy_id == 0x100u);
        assert(M.last_commit_enable == 1);
        assert(M.last_commit_hdisplay == 1920 && M.last_commit_vdisplay == 1080);
        assert(M.last_commit_pclk == 148500);
        assert(M.last_commit_primary_mem == primary_mem);
        assert(M.last_commit_fb_w == fb->width && M.last_commit_fb_h == fb->height);
        assert(M.last_commit_fb_pitch == fb->pitches[0]);
        assert(M.last_commit_fb_format == fb->format->format);
        assert(M.last_commit_cursor_mem == cursor_mem);
        assert(M.last_commit_primary_mem != M.last_commit_cursor_mem);
        assert(M.last_commit_cursor_x == 120 && M.last_commit_cursor_y == 240);

        crtc->helper_private->atomic_disable(crtc, &st);
        assert(M.commit_head_calls == 2);
        assert(M.last_commit_head == 0 && M.last_commit_enable == 0);
        conn->state = saved_conn_st;
        crtc->state = saved_crtc_st;
        if (!saved_crtc_st && reset_crtc_st)
            crtc->funcs->atomic_destroy_state(crtc, reset_crtc_st);
        crtc->funcs->atomic_destroy_state(crtc, cs);
        primary->state = saved_prim_st;
        cursor->state = saved_cur_st;

        /* CRTC vblank enable/disable */
        assert(crtc->funcs->enable_vblank(crtc) == 0 && M.enable_vblank_calls == 1);
        crtc->funcs->disable_vblank(crtc);
        assert(M.disable_vblank_calls == 1);

        cur_fb->funcs->destroy(cur_fb);
        fb->funcs->destroy(fb);
        close_handle(&fp, ap_cur.handle);
        close_handle(&fp, ap.handle);
        drv->postclose(dev, &fp);

        mock_drm_module_exit();
        mock_drm_assert_clean();
    }

    static u32 count_drm_connectors(struct drm_device *dev)
    {
        struct drm_connector *c;
        u32 n = 0;

        list_for_each_entry(c, &dev->mode_config.connector_list, head)
            n++;
        return n;
    }

    static void test_dpp_partner_connectors(void)
    {
        struct drm_device *dev;
        struct drm_connector *c0, *c1;

        /* 1. Two DP++ partner pairs matching GA104M 10de:249d (TMDS listed before DP
         *    on pair 0 to verify DP sibling wins as primary regardless of order). */
        mock_drm_reset();
        M.enum_gpu_count = 1;
        M.enum_gpu_ids[0] = 0x100u;
        M.conn_count = 4;
        M.conn_dpy_ids[0] = 0x200u;
        M.conn_dpy_ids[1] = 0x100u;
        M.conn_dpy_ids[2] = 0x400u;
        M.conn_dpy_ids[3] = 0x800u;
        for (int i = 0; i < 4; i++) {
            M.conn_types[i] = NV_RS_KMS_CONN_DP;
            M.conn_connected[i] = 0;
            M.conn_or_type[i] = NV_RS_KMS_OR_TYPE_SOR;
        }
        M.conn_phys_idx[0] = 1u; M.conn_phys_loc[0] = 1u; M.conn_ddc_partners[0] = 0x100u;
        M.conn_or_proto[0] = NV_RS_KMS_SOR_PROTO_SINGLE_TMDS_A;
        M.conn_phys_idx[1] = 1u; M.conn_phys_loc[1] = 1u; M.conn_ddc_partners[1] = 0x200u;
        M.conn_or_proto[1] = NV_RS_KMS_SOR_PROTO_DP_A;
        M.conn_phys_idx[2] = 0u; M.conn_phys_loc[2] = 0u; M.conn_ddc_partners[2] = 0x800u;
        M.conn_or_proto[2] = NV_RS_KMS_SOR_PROTO_DP_B;
        M.conn_phys_idx[3] = 0u; M.conn_phys_loc[3] = 0u; M.conn_ddc_partners[3] = 0x400u;
        M.conn_or_proto[3] = NV_RS_KMS_SOR_PROTO_SINGLE_TMDS_B;

        assert(mock_drm_module_init() == 0);
        dev = M.registered_devs[0];
        assert(count_drm_connectors(dev) == 2u);
        c0 = list_first_entry(&dev->mode_config.connector_list, struct drm_connector, head);
        c1 = list_next_entry(c0, head);

        /* Verify initial active dpy_id on each connector is its DP sibling (0x100, 0x400) */
        M.get_edid_rc = 0;
        M.get_edid_len = 128;
        M.last_get_edid_dpy_id = 0u;
        assert(c0->helper_private->get_modes(c0) >= 1 && M.last_get_edid_dpy_id == 0x100u);
        M.last_get_edid_dpy_id = 0u;
        assert(c1->helper_private->get_modes(c1) >= 1 && M.last_get_edid_dpy_id == 0x400u);

        /* Verify both sibling display IDs resolve to the same grouped connector via ioctl 0x11 */
        struct drm_driver *drv = M.captured_driver;
        struct file f1 = { .refs = 1 };
        struct drm_file fp;
        memset(&fp, 0, sizeof(fp));
        fp.filp = &f1;
        assert(drv->open(dev, &fp) == 0);
        struct uapi_conn_for_dpy q = { .dpyId = 0x100u };
        assert(find_ioctl(drv, 0x11)(dev, &q, &fp) == 0 && q.connectorId == c0->base.id);
        q = (struct uapi_conn_for_dpy){ .dpyId = 0x200u };
        assert(find_ioctl(drv, 0x11)(dev, &q, &fp) == 0 && q.connectorId == c0->base.id);
        q = (struct uapi_conn_for_dpy){ .dpyId = 0x400u };
        assert(find_ioctl(drv, 0x11)(dev, &q, &fp) == 0 && q.connectorId == c1->base.id);
        q = (struct uapi_conn_for_dpy){ .dpyId = 0x800u };
        assert(find_ioctl(drv, 0x11)(dev, &q, &fp) == 0 && q.connectorId == c1->base.id);

        /* Set up CRTC flush harness on c0 to distinguish ordinary flips vs atomic modesets */
        struct drm_crtc *crtc = list_first_entry(&dev->mode_config.crtc_list, struct drm_crtc, head);
        struct drm_crtc_state *saved_crtc_st = crtc->state;
        if (!crtc->state)
            crtc->funcs->reset(crtc);
        struct drm_crtc_state *reset_crtc_st = crtc->state;
        struct drm_crtc_state *cs = crtc->funcs->atomic_duplicate_state(crtc);
        assert(cs != NULL);
        memset(cs, 0, sizeof(*cs));
        struct drm_connector_state conn_st;
        struct drm_atomic_state st;
        memset(&conn_st, 0, sizeof(conn_st));
        memset(&st, 0, sizeof(st));
        cs->crtc = crtc;
        cs->enable = true;
        cs->active = true;
        cs->adjusted_mode = (struct drm_display_mode){ .clock = 148500, .hdisplay = 1920, .vdisplay = 1080 };
        st.num_crtcs = 1;
        st.crtcs[0] = crtc;
        st.new_crtc_states[0] = cs;
        conn_st.connector = c0;
        conn_st.crtc = crtc;
        struct drm_connector_state *saved_conn_st = c0->state;
        c0->state = &conn_st;
        crtc->state = cs;

        /* Hotplug passive DP++ adapter on TMDS sibling 0x200:
         * - get_modes() sees 0x200
         * - format-only flip (allow_modeset=false) commits programmed route 0x100; it validates no mode, because
         *   the link depth stays (stock divergence SD-1964c)
         * - legacy SETPLANE and cursor updates (allow_modeset=true, no connector in state)
         *   keep programmed route 0x100
         * - identical-mode modeset (allow_modeset=true, connector in state) marks mode_changed,
         *   validates 0x200, and promotes/commits 0x200 */
        struct uapi_alloc_nvkms ap_old = { .memory_size = 64 * 1024 };
        struct uapi_alloc_nvkms ap_new = { .memory_size = 64 * 1024 };
        assert(find_ioctl(drv, 0x0b)(dev, &ap_old, &fp) == 0);
        assert(find_ioctl(drv, 0x0b)(dev, &ap_new, &fp) == 0);
        struct drm_format_info fmt_old = { .format = DRM_FORMAT_XRGB8888, .num_planes = 1, .cpp = { 4, 0, 0, 0 }, .hsub = 1, .vsub = 1 };
        struct drm_format_info fmt_new = { .format = 0x34325241u, .num_planes = 1, .cpp = { 4, 0, 0, 0 }, .hsub = 1, .vsub = 1 };
        struct drm_mode_fb_cmd2 cmd_old, cmd_new;
        memset(&cmd_old, 0, sizeof(cmd_old));
        cmd_old.width = 64;
        cmd_old.height = 64;
        cmd_old.pixel_format = DRM_FORMAT_XRGB8888;
        cmd_old.handles[0] = ap_old.handle;
        cmd_old.pitches[0] = 256;
        cmd_new = cmd_old;
        cmd_new.pixel_format = 0x34325241u;
        cmd_new.handles[0] = ap_new.handle;
        struct drm_framebuffer *fb_old = dev->mode_config.funcs->fb_create(dev, &fp, &fmt_old, &cmd_old);
        struct drm_framebuffer *fb_new = dev->mode_config.funcs->fb_create(dev, &fp, &fmt_new, &cmd_new);
        assert(!IS_ERR(fb_old) && !IS_ERR(fb_new));
        struct drm_plane_state old_ps = { .fb = fb_old };
        struct drm_plane_state new_ps = { .fb = fb_new };
        struct drm_plane primary = { .state = &old_ps };
        struct drm_plane *saved_primary = crtc->primary;
        crtc->primary = &primary;
        st.num_planes = 1;
        st.planes[0] = &primary;
        st.old_plane_states[0] = &old_ps;
        st.new_plane_states[0] = &new_ps;

        /* Probe initial active DP sibling 0x100 with Sink A audio ELD ("SNKA"). */
        u8 eld_a[96] = { 0 };
        eld_a[0] = (2u << 3);
        eld_a[2] = 7u;
        eld_a[4] = (3u << 5) | 4u;
        eld_a[5] = (1u << 4);
        memcpy(eld_a + 20, "SNKA", 4);
        eld_a[24] = 0x09; eld_a[25] = 0x07; eld_a[26] = 0x07;
        u8 eld_b[96] = { 0 };
        memcpy(eld_b, eld_a, sizeof(eld_b));
        memcpy(eld_b + 20, "SNKB", 4);

        M.mock_edid_has_audio = true;
        memcpy(M.mock_edid_eld, eld_a, sizeof(eld_a));
        M.last_get_edid_dpy_id = 0u;
        assert(c0->helper_private->get_modes(c0) >= 1 && M.last_get_edid_dpy_id == 0x100u);

        /* Hotplug passive DP++ adapter on TMDS sibling 0x200 with Sink B audio ELD ("SNKB"):
         * - get_modes() sees 0x200 and updates connector ELD to SNKB
         * - format-only flip (allow_modeset=false) keeps programmed route 0x100 AND SNKA ELD
         * - legacy SETPLANE and cursor updates keep 0x100 AND SNKA ELD
         * - identical-mode modeset (allow_modeset=true, connector in state) promotes 0x200 AND SNKB ELD */
        M.conn_connected[0] = 1u;
        assert(c0->funcs->detect(c0, true) == connector_status_connected);
        memcpy(M.mock_edid_eld, eld_b, sizeof(eld_b));
        M.last_get_edid_dpy_id = 0u;
        assert(c0->helper_private->get_modes(c0) >= 1 && M.last_get_edid_dpy_id == 0x200u);

        st.allow_modeset = false;
        st.legacy_cursor_update = false;
        st.num_conns = 0;
        cs->mode_changed = false;
        M.validate_mode_calls = 0;
        M.last_validate_dpy_id = 0u;
        assert(dev->mode_config.funcs->atomic_check(dev, &st) == 0 && !cs->mode_changed);
        assert(crtc->helper_private->atomic_check(crtc, &st) == 0);
        assert(M.validate_mode_calls == 0);
        M.commit_head_calls = 0;
        M.last_commit_dpy_id = 0u;
        crtc->helper_private->atomic_flush(crtc, &st);
        assert(M.commit_head_calls == 1 && M.last_commit_dpy_id == 0x100u);
        assert(M.last_commit_audio_eld_len == 96u && memcmp(M.last_commit_audio_eld + 20, "SNKA", 4) == 0);
        assert(M.last_commit_audio_eld[8] == 0x00u && M.last_commit_audio_eld[9] == 0x01u);

        /* Legacy SETPLANE (allow_modeset=true, no connector in state) keeps 0x100 and SNKA. */
        st.allow_modeset = true;
        st.legacy_cursor_update = false;
        st.num_conns = 0;
        cs->mode_changed = false;
        M.validate_mode_calls = 0;
        M.last_validate_dpy_id = 0u;
        assert(dev->mode_config.funcs->atomic_check(dev, &st) == 0 && !cs->mode_changed);
        assert(crtc->helper_private->atomic_check(crtc, &st) == 0);
        assert(M.validate_mode_calls == 0);
        crtc->helper_private->atomic_flush(crtc, &st);
        assert(M.commit_head_calls == 2 && M.last_commit_dpy_id == 0x100u);
        assert(M.last_commit_audio_eld_len == 96u && memcmp(M.last_commit_audio_eld + 20, "SNKA", 4) == 0);

        /* Legacy cursor update (allow_modeset=true, legacy_cursor_update=true) keeps 0x100 and SNKA. */
        st.allow_modeset = true;
        st.legacy_cursor_update = true;
        st.num_conns = 1;
        st.conns[0] = c0;
        st.new_conn_states[0] = &conn_st;
        cs->mode_changed = false;
        M.validate_mode_calls = 0;
        M.last_validate_dpy_id = 0u;
        assert(dev->mode_config.funcs->atomic_check(dev, &st) == 0 && !cs->mode_changed);
        assert(crtc->helper_private->atomic_check(crtc, &st) == 0);
        assert(M.validate_mode_calls == 0);
        crtc->helper_private->atomic_flush(crtc, &st);
        assert(M.commit_head_calls == 3 && M.last_commit_dpy_id == 0x100u);
        assert(M.last_commit_audio_eld_len == 96u && memcmp(M.last_commit_audio_eld + 20, "SNKA", 4) == 0);

        /* Identical-mode modeset (allow_modeset=true, connector in state) promotes 0x200 and SNKB. */
        st.allow_modeset = true;
        st.legacy_cursor_update = false;
        st.num_conns = 1;
        st.conns[0] = c0;
        st.new_conn_states[0] = &conn_st;
        cs->mode_changed = false;
        M.validate_mode_calls = 0;
        M.last_validate_dpy_id = 0u;
        assert(dev->mode_config.funcs->atomic_check(dev, &st) == 0 && cs->mode_changed);
        assert(crtc->helper_private->atomic_check(crtc, &st) == 0);
        assert(M.validate_mode_calls == 1 && M.last_validate_dpy_id == 0x200u);
        crtc->helper_private->atomic_flush(crtc, &st);
        assert(M.commit_head_calls == 4 && M.last_commit_dpy_id == 0x200u);
        assert(M.last_commit_audio_eld_len == 96u && memcmp(M.last_commit_audio_eld + 20, "SNKB", 4) == 0);
        assert(M.last_commit_audio_eld[8] == 0x00u && M.last_commit_audio_eld[9] == 0x02u);
        /* Both sibling IDs still resolve to c0 after promotion */
        q = (struct uapi_conn_for_dpy){ .dpyId = 0x100u };
        assert(find_ioctl(drv, 0x11)(dev, &q, &fp) == 0 && q.connectorId == c0->base.id);

        /* Switch to native DP on primary sibling 0x100: ordinary flip stays on 0x200/SNKB until modeset */
        M.conn_connected[0] = 0u;
        M.conn_connected[1] = 1u;
        assert(c0->funcs->detect(c0, true) == connector_status_connected);
        memcpy(M.mock_edid_eld, eld_a, sizeof(eld_a));
        M.last_get_edid_dpy_id = 0u;
        assert(c0->helper_private->get_modes(c0) >= 1 && M.last_get_edid_dpy_id == 0x100u);
        st.allow_modeset = false;
        st.num_conns = 0;
        cs->mode_changed = false;
        assert(dev->mode_config.funcs->atomic_check(dev, &st) == 0 && !cs->mode_changed);
        assert(crtc->helper_private->atomic_check(crtc, &st) == 0);
        crtc->helper_private->atomic_flush(crtc, &st);
        assert(M.commit_head_calls == 5 && M.last_commit_dpy_id == 0x200u);
        assert(M.last_commit_audio_eld_len == 96u && memcmp(M.last_commit_audio_eld + 20, "SNKB", 4) == 0);
        assert(M.last_commit_audio_eld[8] == 0x00u && M.last_commit_audio_eld[9] == 0x02u);
        st.allow_modeset = true;
        st.num_conns = 1;
        st.conns[0] = c0;
        st.new_conn_states[0] = &conn_st;
        cs->mode_changed = false;
        assert(dev->mode_config.funcs->atomic_check(dev, &st) == 0 && cs->mode_changed);
        assert(crtc->helper_private->atomic_check(crtc, &st) == 0);
        crtc->helper_private->atomic_flush(crtc, &st);
        assert(M.commit_head_calls == 6 && M.last_commit_dpy_id == 0x100u);
        assert(M.last_commit_audio_eld_len == 96u && memcmp(M.last_commit_audio_eld + 20, "SNKA", 4) == 0);
        assert(M.last_commit_audio_eld[8] == 0x00u && M.last_commit_audio_eld[9] == 0x01u);

        /* Forced detect returning to 0x100 between atomic_check (which validated 0x200)
         * and nonblocking atomic_flush: flush still programs the validated 0x200 route
         * (without leaking 0x100's SNKA ELD into unprobed 0x200) while keeping 0x100
         * pending for the next modeset. */
        M.conn_connected[1] = 0u;
        M.conn_connected[0] = 1u;
        assert(c0->funcs->detect(c0, true) == connector_status_connected);
        st.allow_modeset = true;
        st.legacy_cursor_update = false;
        st.num_conns = 1;
        st.conns[0] = c0;
        st.new_conn_states[0] = &conn_st;
        cs->mode_changed = false;
        M.validate_mode_calls = 0;
        M.last_validate_dpy_id = 0u;
        assert(dev->mode_config.funcs->atomic_check(dev, &st) == 0 && cs->mode_changed);
        assert(crtc->helper_private->atomic_check(crtc, &st) == 0);
        assert(M.validate_mode_calls == 1 && M.last_validate_dpy_id == 0x200u);
        M.conn_connected[0] = 0u;
        M.conn_connected[1] = 1u;
        assert(c0->funcs->detect(c0, true) == connector_status_connected);
        crtc->helper_private->atomic_flush(crtc, &st);
        assert(M.commit_head_calls == 7 && M.last_commit_dpy_id == 0x200u);
        assert(M.last_commit_audio_eld_len == 0u);
        memcpy(M.mock_edid_eld, eld_a, sizeof(eld_a));
        M.last_get_edid_dpy_id = 0u;
        assert(c0->helper_private->get_modes(c0) >= 1 && M.last_get_edid_dpy_id == 0x100u);
        /* Subsequent flip keeps programmed 0x200 without leaking SNKA; next modeset promotes 0x100/SNKA. */
        st.allow_modeset = false;
        st.num_conns = 0;
        cs->mode_changed = false;
        assert(dev->mode_config.funcs->atomic_check(dev, &st) == 0 && !cs->mode_changed);
        assert(crtc->helper_private->atomic_check(crtc, &st) == 0);
        crtc->helper_private->atomic_flush(crtc, &st);
        assert(M.commit_head_calls == 8 && M.last_commit_dpy_id == 0x200u);
        assert(M.last_commit_audio_eld_len == 0u);
        st.allow_modeset = true;
        st.num_conns = 1;
        st.conns[0] = c0;
        st.new_conn_states[0] = &conn_st;
        cs->mode_changed = false;
        assert(dev->mode_config.funcs->atomic_check(dev, &st) == 0 && cs->mode_changed);
        assert(crtc->helper_private->atomic_check(crtc, &st) == 0);
        crtc->helper_private->atomic_flush(crtc, &st);
        assert(M.commit_head_calls == 9 && M.last_commit_dpy_id == 0x100u);
        assert(M.last_commit_audio_eld_len == 96u && memcmp(M.last_commit_audio_eld + 20, "SNKA", 4) == 0);
        assert(M.last_commit_audio_eld[8] == 0x00u && M.last_commit_audio_eld[9] == 0x01u);

        /* Nonblocking modeset swaps state before flush: a plane-only check running
         * in that gap inherits the modeset's validated 0x200/SNKB snapshot via
         * duplicate_state so both flushes program 0x200 with SNKB. */
        M.conn_connected[1] = 0u;
        M.conn_connected[0] = 1u;
        assert(c0->funcs->detect(c0, true) == connector_status_connected);
        memcpy(M.mock_edid_eld, eld_b, sizeof(eld_b));
        assert(c0->helper_private->get_modes(c0) >= 1 && M.last_get_edid_dpy_id == 0x200u);
        st.allow_modeset = true;
        st.legacy_cursor_update = false;
        st.num_conns = 1;
        st.conns[0] = c0;
        st.new_conn_states[0] = &conn_st;
        cs->mode_changed = false;
        assert(dev->mode_config.funcs->atomic_check(dev, &st) == 0 && cs->mode_changed);
        assert(crtc->helper_private->atomic_check(crtc, &st) == 0);
        crtc->state = cs;
        struct drm_crtc_state *flip_cs = crtc->funcs->atomic_duplicate_state(crtc);
        assert(flip_cs != NULL);
        flip_cs->mode_changed = false;
        struct drm_atomic_state flip_st = st;
        flip_st.allow_modeset = false;
        flip_st.num_conns = 0;
        flip_st.new_crtc_states[0] = flip_cs;
        assert(dev->mode_config.funcs->atomic_check(dev, &flip_st) == 0 && !flip_cs->mode_changed);
        assert(crtc->helper_private->atomic_check(crtc, &flip_st) == 0);
        crtc->helper_private->atomic_flush(crtc, &st);
        assert(M.commit_head_calls == 10 && M.last_commit_dpy_id == 0x200u);
        assert(M.last_commit_audio_eld_len == 96u && memcmp(M.last_commit_audio_eld + 20, "SNKB", 4) == 0);
        assert(M.last_commit_audio_eld[8] == 0x00u && M.last_commit_audio_eld[9] == 0x02u);
        crtc->helper_private->atomic_flush(crtc, &flip_st);
        assert(M.commit_head_calls == 11 && M.last_commit_dpy_id == 0x200u);
        assert(M.last_commit_audio_eld_len == 96u && memcmp(M.last_commit_audio_eld + 20, "SNKB", 4) == 0);
        assert(M.last_commit_audio_eld[8] == 0x00u && M.last_commit_audio_eld[9] == 0x02u);
        crtc->funcs->atomic_destroy_state(crtc, flip_cs);

        /* Forced detect returning to 0x200 after modeset #1 (validating 0x100) swaps state
         * (before flush), followed by modeset #2 check (which snapshots 0x200 and SNKB with
         * promote_pending_route=true): modeset #1 flush commits 0x100 with SNKA and leaves
         * 0x200/SNKB pending; modeset #2 flush commits 0x200 with SNKB and syncs info back. */
        M.conn_connected[0] = 0u;
        M.conn_connected[1] = 1u;
        assert(c0->funcs->detect(c0, true) == connector_status_connected);
        memcpy(M.mock_edid_eld, eld_a, sizeof(eld_a));
        assert(c0->helper_private->get_modes(c0) >= 1 && M.last_get_edid_dpy_id == 0x100u);
        st.allow_modeset = true;
        st.num_conns = 1;
        cs->mode_changed = false;
        assert(dev->mode_config.funcs->atomic_check(dev, &st) == 0 && cs->mode_changed);
        assert(crtc->helper_private->atomic_check(crtc, &st) == 0);
        crtc->state = cs;
        M.conn_connected[1] = 0u;
        M.conn_connected[0] = 1u;
        assert(c0->funcs->detect(c0, true) == connector_status_connected);
        memcpy(M.mock_edid_eld, eld_b, sizeof(eld_b));
        assert(c0->helper_private->get_modes(c0) >= 1 && M.last_get_edid_dpy_id == 0x200u);
        struct drm_crtc_state *ms2_cs = crtc->funcs->atomic_duplicate_state(crtc);
        assert(ms2_cs != NULL);
        ms2_cs->mode_changed = false;
        struct drm_atomic_state ms2_st = st;
        ms2_st.new_crtc_states[0] = ms2_cs;
        assert(dev->mode_config.funcs->atomic_check(dev, &ms2_st) == 0 && ms2_cs->mode_changed);
        assert(crtc->helper_private->atomic_check(crtc, &ms2_st) == 0);
        crtc->helper_private->atomic_flush(crtc, &st);
        assert(M.commit_head_calls == 12 && M.last_commit_dpy_id == 0x100u);
        assert(M.last_commit_audio_eld_len == 96u && memcmp(M.last_commit_audio_eld + 20, "SNKA", 4) == 0);
        assert(M.last_commit_audio_eld[8] == 0x00u && M.last_commit_audio_eld[9] == 0x01u);
        crtc->helper_private->atomic_flush(crtc, &ms2_st);
        assert(M.commit_head_calls == 13 && M.last_commit_dpy_id == 0x200u);
        assert(M.last_commit_audio_eld_len == 96u && memcmp(M.last_commit_audio_eld + 20, "SNKB", 4) == 0);
        assert(M.last_commit_audio_eld[8] == 0x00u && M.last_commit_audio_eld[9] == 0x02u);
        /* The committed route (not the pending-preferred EDID route) is 0x200. */
        struct uapi_dpy_for_conn committed = { .connectorId = c0->base.id };
        assert(find_ioctl(drv, 0x10)(dev, &committed, &fp) == 0 && committed.dpyId == 0x200u);
        M.last_get_edid_dpy_id = 0u;
        assert(c0->helper_private->get_modes(c0) >= 1 && M.last_get_edid_dpy_id == 0x200u);
        crtc->funcs->atomic_destroy_state(crtc, ms2_cs);
        /* Restore 0x100 with SNKA for same-ID reprobe and final unplug assertions. */
        M.conn_connected[0] = 0u;
        M.conn_connected[1] = 1u;
        assert(c0->funcs->detect(c0, true) == connector_status_connected);
        memcpy(M.mock_edid_eld, eld_a, sizeof(eld_a));
        M.mock_edid_has_audio = true;
        assert(c0->helper_private->get_modes(c0) >= 1 && M.last_get_edid_dpy_id == 0x100u);
        cs->mode_changed = true;
        assert(crtc->helper_private->atomic_check(crtc, &st) == 0);
        crtc->helper_private->atomic_flush(crtc, &st);
        assert(M.commit_head_calls == 14 && M.last_commit_dpy_id == 0x100u);
        assert(M.last_commit_audio_eld_len == 96u && memcmp(M.last_commit_audio_eld + 20, "SNKA", 4) == 0);
        crtc->state = cs;

        /* Same-ID reprobe updates ELD on inherited plane-only flips without modeset:
         * - SNKA -> SNKB reprobe on 0x100 commits SNKB on the next plane-only flip
         * - no-audio reprobe on 0x100 clears audio_eld_len to 0 on the next flip
         * - probing pending sibling 0x200 with audio does not leak into 0x100 flips */
        memcpy(M.mock_edid_eld, eld_b, sizeof(eld_b));
        M.last_get_edid_dpy_id = 0u;
        assert(c0->helper_private->get_modes(c0) >= 1 && M.last_get_edid_dpy_id == 0x100u);
        struct drm_crtc_state *eld_cs = crtc->funcs->atomic_duplicate_state(crtc);
        assert(eld_cs != NULL);
        eld_cs->mode_changed = false;
        struct drm_atomic_state eld_st = st;
        eld_st.allow_modeset = false;
        eld_st.num_conns = 0;
        eld_st.new_crtc_states[0] = eld_cs;
        assert(dev->mode_config.funcs->atomic_check(dev, &eld_st) == 0 && !eld_cs->mode_changed);
        assert(crtc->helper_private->atomic_check(crtc, &eld_st) == 0);
        crtc->helper_private->atomic_flush(crtc, &eld_st);
        assert(M.commit_head_calls == 15 && M.last_commit_dpy_id == 0x100u);
        assert(M.last_commit_audio_eld_len == 96u && memcmp(M.last_commit_audio_eld + 20, "SNKB", 4) == 0);
        assert(M.last_commit_audio_eld[8] == 0x00u && M.last_commit_audio_eld[9] == 0x01u);

        M.mock_edid_has_audio = false;
        M.last_get_edid_dpy_id = 0u;
        assert(c0->helper_private->get_modes(c0) >= 1 && M.last_get_edid_dpy_id == 0x100u);
        eld_cs->mode_changed = false;
        assert(dev->mode_config.funcs->atomic_check(dev, &eld_st) == 0 && !eld_cs->mode_changed);
        assert(crtc->helper_private->atomic_check(crtc, &eld_st) == 0);
        crtc->helper_private->atomic_flush(crtc, &eld_st);
        assert(M.commit_head_calls == 16 && M.last_commit_dpy_id == 0x100u);
        assert(M.last_commit_audio_eld_len == 0u);

        M.conn_connected[1] = 0u;
        M.conn_connected[0] = 1u;
        assert(c0->funcs->detect(c0, true) == connector_status_connected);
        M.mock_edid_has_audio = true;
        memcpy(M.mock_edid_eld, eld_a, sizeof(eld_a));
        M.last_get_edid_dpy_id = 0u;
        assert(c0->helper_private->get_modes(c0) >= 1 && M.last_get_edid_dpy_id == 0x200u);
        eld_cs->mode_changed = false;
        assert(dev->mode_config.funcs->atomic_check(dev, &eld_st) == 0 && !eld_cs->mode_changed);
        assert(crtc->helper_private->atomic_check(crtc, &eld_st) == 0);
        crtc->helper_private->atomic_flush(crtc, &eld_st);
        assert(M.commit_head_calls == 17 && M.last_commit_dpy_id == 0x100u);
        assert(M.last_commit_audio_eld_len == 0u);
        crtc->funcs->atomic_destroy_state(crtc, eld_cs);

        /* Regression: if 0x200 is checked with SNKB, then re-probed no-audio into
         * pending_eld, then forced detect reverts to 0x100 before flush (invalidating
         * pending_eld.valid), promotion must NOT restore stale SNKB into route_eld;
         * the next plane-only flip on 0x200 must keep audio_eld_len == 0. */
        M.conn_connected[1] = 0u;
        M.conn_connected[0] = 1u;
        assert(c0->funcs->detect(c0, true) == connector_status_connected);
        M.mock_edid_has_audio = true;
        memcpy(M.mock_edid_eld, eld_b, sizeof(eld_b));
        assert(c0->helper_private->get_modes(c0) >= 1 && M.last_get_edid_dpy_id == 0x200u);
        st.allow_modeset = true;
        st.legacy_cursor_update = false;
        st.num_conns = 1;
        cs->mode_changed = false;
        assert(dev->mode_config.funcs->atomic_check(dev, &st) == 0 && cs->mode_changed);
        assert(crtc->helper_private->atomic_check(crtc, &st) == 0);
        crtc->state = cs;
        M.mock_edid_has_audio = false;
        assert(c0->helper_private->get_modes(c0) >= 1 && M.last_get_edid_dpy_id == 0x200u);
        M.conn_connected[0] = 0u;
        M.conn_connected[1] = 1u;
        assert(c0->funcs->detect(c0, true) == connector_status_connected);
        crtc->helper_private->atomic_flush(crtc, &st);
        assert(M.commit_head_calls == 18 && M.last_commit_dpy_id == 0x200u);
        struct drm_crtc_state *rev_cs = crtc->funcs->atomic_duplicate_state(crtc);
        assert(rev_cs != NULL);
        rev_cs->mode_changed = false;
        struct drm_atomic_state rev_st = st;
        rev_st.allow_modeset = false;
        rev_st.num_conns = 0;
        rev_st.new_crtc_states[0] = rev_cs;
        assert(dev->mode_config.funcs->atomic_check(dev, &rev_st) == 0 && !rev_cs->mode_changed);
        assert(crtc->helper_private->atomic_check(crtc, &rev_st) == 0);
        crtc->helper_private->atomic_flush(crtc, &rev_st);
        assert(M.commit_head_calls == 19 && M.last_commit_dpy_id == 0x200u);
        assert(M.last_commit_audio_eld_len == 0u);
        crtc->funcs->atomic_destroy_state(crtc, rev_cs);
        M.conn_connected[0] = 0u;
        M.conn_connected[1] = 1u;
        assert(c0->funcs->detect(c0, true) == connector_status_connected);

        crtc->primary = saved_primary;
        fb_new->funcs->destroy(fb_new);
        fb_old->funcs->destroy(fb_old);
        close_handle(&fp, ap_new.handle);
        close_handle(&fp, ap_old.handle);

        /* Unplug both -> disconnected, back on primary DP dpy_id */
        M.conn_connected[1] = 0u;
        assert(c0->funcs->detect(c0, true) == connector_status_disconnected);
        M.last_get_edid_dpy_id = 0u;
        assert(c0->helper_private->get_modes(c0) >= 1 && M.last_get_edid_dpy_id == 0x100u);

        c0->state = saved_conn_st;
        crtc->state = saved_crtc_st;
        if (!saved_crtc_st && reset_crtc_st)
            crtc->funcs->atomic_destroy_state(crtc, reset_crtc_st);
        crtc->funcs->atomic_destroy_state(crtc, cs);
        drv->postclose(dev, &fp);
        mock_drm_module_exit();
        mock_drm_assert_clean();

        /* 2. Without OR info (or_type=0), mutual ddc_partners with valid matching
         *    (physical_index, physical_location) still collapses into 1 connector. */
        mock_drm_reset();
        M.enum_gpu_count = 1;
        M.enum_gpu_ids[0] = 0x100u;
        M.conn_count = 2;
        M.conn_dpy_ids[0] = 0x100u; M.conn_ddc_partners[0] = 0x200u;
        M.conn_dpy_ids[1] = 0x200u; M.conn_ddc_partners[1] = 0x100u;
        for (int i = 0; i < 2; i++) {
            M.conn_types[i] = NV_RS_KMS_CONN_DP;
            M.conn_phys_idx[i] = 1u;
            M.conn_phys_loc[i] = 1u;
            M.conn_or_type[i] = 0u;
        }
        assert(mock_drm_module_init() == 0);
        assert(count_drm_connectors(M.registered_devs[0]) == 1u);
        mock_drm_module_exit();
        mock_drm_assert_clean();

        /* 3. Negative guards: two DP_A entries stay separate; unknown physical_index stays separate. */
        mock_drm_reset();
        M.enum_gpu_count = 1;
        M.enum_gpu_ids[0] = 0x100u;
        M.conn_count = 2;
        M.conn_dpy_ids[0] = 0x100u; M.conn_ddc_partners[0] = 0x200u;
        M.conn_dpy_ids[1] = 0x200u; M.conn_ddc_partners[1] = 0x100u;
        for (int i = 0; i < 2; i++) {
            M.conn_types[i] = NV_RS_KMS_CONN_DP;
            M.conn_phys_idx[i] = 1u;
            M.conn_phys_loc[i] = 1u;
            M.conn_or_type[i] = NV_RS_KMS_OR_TYPE_SOR;
            M.conn_or_proto[i] = NV_RS_KMS_SOR_PROTO_DP_A;
        }
        assert(mock_drm_module_init() == 0);
        assert(count_drm_connectors(M.registered_devs[0]) == 2u);
        mock_drm_module_exit();
        mock_drm_assert_clean();

        mock_drm_reset();
        M.enum_gpu_count = 1;
        M.enum_gpu_ids[0] = 0x100u;
        M.conn_count = 2;
        M.conn_dpy_ids[0] = 0x100u; M.conn_ddc_partners[0] = 0x200u;
        M.conn_dpy_ids[1] = 0x200u; M.conn_ddc_partners[1] = 0x100u;
        for (int i = 0; i < 2; i++) {
            M.conn_types[i] = NV_RS_KMS_CONN_DP;
            M.conn_phys_idx[i] = U32_MAX;
            M.conn_phys_loc[i] = 1u;
            M.conn_or_type[i] = 0u;
        }
        assert(mock_drm_module_init() == 0);
        assert(count_drm_connectors(M.registered_devs[0]) == 2u);
        mock_drm_module_exit();
        mock_drm_assert_clean();

        /* 4. Overlapping possible_heads intersects for the shared encoder;
         *    disjoint possible_heads prevents pairing. */
        mock_drm_reset();
        M.enum_gpu_count = 1;
        M.enum_gpu_ids[0] = 0x100u;
        M.conn_count = 2;
        M.conn_dpy_ids[0] = 0x100u; M.conn_ddc_partners[0] = 0x200u;
        M.conn_dpy_ids[1] = 0x200u; M.conn_ddc_partners[1] = 0x100u;
        M.conn_possible_heads[0] = 0x3u;
        M.conn_possible_heads[1] = 0x1u;
        for (int i = 0; i < 2; i++) {
            M.conn_types[i] = NV_RS_KMS_CONN_DP;
            M.conn_phys_idx[i] = 1u;
            M.conn_phys_loc[i] = 1u;
            M.conn_or_type[i] = NV_RS_KMS_OR_TYPE_SOR;
            M.conn_or_proto[i] = i == 0 ? NV_RS_KMS_SOR_PROTO_DP_A
                                        : NV_RS_KMS_SOR_PROTO_SINGLE_TMDS_A;
        }
        assert(mock_drm_module_init() == 0);
        assert(count_drm_connectors(M.registered_devs[0]) == 1u);
        c0 = list_first_entry(&M.registered_devs[0]->mode_config.connector_list,
                              struct drm_connector, head);
        assert(c0->encoder && c0->encoder->possible_crtcs == 0x1u);
        mock_drm_module_exit();
        mock_drm_assert_clean();

        mock_drm_reset();
        M.enum_gpu_count = 1;
        M.enum_gpu_ids[0] = 0x100u;
        M.conn_count = 2;
        M.conn_dpy_ids[0] = 0x100u; M.conn_ddc_partners[0] = 0x200u;
        M.conn_dpy_ids[1] = 0x200u; M.conn_ddc_partners[1] = 0x100u;
        M.conn_possible_heads[0] = 0x1u;
        M.conn_possible_heads[1] = 0x2u;
        for (int i = 0; i < 2; i++) {
            M.conn_types[i] = NV_RS_KMS_CONN_DP;
            M.conn_phys_idx[i] = 1u;
            M.conn_phys_loc[i] = 1u;
            M.conn_or_type[i] = NV_RS_KMS_OR_TYPE_SOR;
            M.conn_or_proto[i] = i == 0 ? NV_RS_KMS_SOR_PROTO_DP_A
                                        : NV_RS_KMS_SOR_PROTO_SINGLE_TMDS_A;
        }
        assert(mock_drm_module_init() == 0);
        assert(count_drm_connectors(M.registered_devs[0]) == 2u);
        mock_drm_module_exit();
        mock_drm_assert_clean();
    }

    int main(int argc, char **argv)
    {
        char buf[64] = { 0 };
        const char *name = NULL;

        if (argc >= 2) {
            name = argv[1];
        } else if (fgets(buf, sizeof(buf), stdin) != NULL) {
            buf[strcspn(buf, "\r\n")] = '\0';
            if (buf[0] != '\0')
                name = buf;
        }
        if (!name || strcmp(name, "init_probe") == 0)
            test_init_probe_and_callbacks();
        else if (strcmp(name, "ioctls_master") == 0)
            test_ioctls_and_master();
        else if (strcmp(name, "gem_bar1") == 0)
            test_gem_mmap_vmap_and_bar1_revoke();
        else if (strcmp(name, "semsurf_syncobj") == 0)
            test_semsurf_and_syncobj_fences();
        else if (strcmp(name, "fb_atomic_conn") == 0)
            test_fb_dumb_atomic_and_connectors();
        else if (strcmp(name, "dpp_partners") == 0)
            test_dpp_partner_connectors();
        else {
            fprintf(stderr, "unknown test case: %s\n", name);
            return 2;
        }
        return 0;
    }
    """
)


class DrmHostTests(unittest.TestCase):
    _tmpdir: tempfile.TemporaryDirectory[str]
    _binary: pathlib.Path

    @classmethod
    def setUpClass(cls) -> None:
        cls._tmpdir = tempfile.TemporaryDirectory(prefix="nv_rs_drm_host_")
        cls.addClassCleanup(cls._tmpdir.cleanup)
        work = pathlib.Path(cls._tmpdir.name)
        inc = work / "include"
        for rel, content in MOCK_HEADERS.items():
            dest = inc / rel
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_text(content, encoding="utf-8")

        support_c = work / "mock_support.c"
        support_c.write_text(MOCK_SUPPORT_C, encoding="utf-8")
        harness_c = work / "test_harness.c"
        harness_c.write_text(TEST_HARNESS_C, encoding="utf-8")
        cls._binary = work / "drm_host_test"

        cmd = cc_cmd() + [
            "-std=gnu11",
            "-UNDEBUG",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-Wno-unused-parameter",
            f"-I{inc}",
            f"-I{REPO_ROOT / 'kernel-open' / 'nvidia-modeset'}",
            f"-I{REPO_ROOT / 'kernel-open' / 'common'}",
            str(REPO_ROOT / "kernel-open" / "nvidia-drm" / "nvidia_rs_drm.c"),
            str(support_c),
            str(harness_c),
            "-o",
            str(cls._binary),
        ]
        res = subprocess.run(
            cmd,
            check=False,
            capture_output=True,
            text=True,
            timeout=60,
        )
        if res.returncode != 0:
            raise AssertionError(
                f"nvidia_rs_drm.c host compile failed ({res.returncode}):\n"
                f"STDOUT:\n{res.stdout}\nSTDERR:\n{res.stderr}"
            )

    def _run_case(self, name: str) -> None:
        try:
            run_probe(
                self._binary,
                name,
                input=f"{name}\n",
                capture_output=True,
                text=True,
                timeout=30,
            )
        except subprocess.CalledProcessError as exc:
            self.fail(
                f"nvidia_rs_drm host test '{name}' failed ({exc.returncode}):\n"
                f"STDOUT:\n{exc.stdout}\nSTDERR:\n{exc.stderr}"
            )

    def test_init_probe_and_callbacks(self) -> None:
        self._run_case("init_probe")

    def test_ioctls_and_master(self) -> None:
        self._run_case("ioctls_master")

    def test_gem_mmap_vmap_and_bar1_revoke(self) -> None:
        self._run_case("gem_bar1")

    def test_semsurf_and_syncobj_fences(self) -> None:
        self._run_case("semsurf_syncobj")

    def test_fb_dumb_atomic_and_connectors(self) -> None:
        self._run_case("fb_atomic_conn")

    def test_dpp_partner_connectors(self) -> None:
        self._run_case("dpp_partners")


if __name__ == "__main__":
    unittest.main()
