#!/usr/bin/env python3
"""Host C unit tests compiling unmodified kernel-open/nvidia/uvm_node.c.

Compiles the real kernel adapter against mock Linux kernel headers and real
repo headers (uvm_node.h, hmm_adapter.h, rmapi_node.h, dmabuf_p2p.h,
entry_gate.h, gpu_bridge.h, gpu_owner.h, nv_rs_vm_flags.h, nv_rs_wq.h) and
exercises:
  1. Fault poll refcounting, legacy/R620/abandon/shutdown, and 16-pass worker.
  2. Page-table page streaming vs coherent DMA fallback, write64/batch syncs,
     fault ring alloc/free, CPU-to-DMA cache/race/unmap/retire.
  3. Module init/exit (chardev vs misc, sysfs compat, module_config bits),
     open/release, entry_gate, two-phase ioctl lock escalation, UVM_INITIALIZE /
     UVM_MM_INITIALIZE mm lifecycle, pageable UVM_MIGRATE, and UVM_EXPORT_DMABUF.
  4. mmap, x86 _PAGE_DIRTY prot handling, insert_page / alloc_insert_pages, and
     semaphore/eager VMA split, rollback, fork, mremap, and close semantics.
  5. HMM fault pass, invalidation, range_taken, vid_area_ending, gpu_quiesced,
     procfs deferred reap/publish, and nvidia_uvm module notifier yield.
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
    "mock_state.h": textwrap.dedent(
        r"""
        #ifndef MOCK_STATE_H
        #define MOCK_STATE_H

        #include <assert.h>
        #include <asm-generic/errno.h>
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
        #define likely(x) __builtin_expect(!!(x), 1)
        #define unlikely(x) __builtin_expect(!!(x), 0)
        #define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
        #define BIT(n) (1UL << (n))
        #define PAGE_SHIFT 12
        #define PAGE_SIZE (1UL << PAGE_SHIFT)
        #define PAGE_MASK (~(PAGE_SIZE - 1UL))
        #define PAGE_ALIGN(x) (((x) + PAGE_SIZE - 1UL) & PAGE_MASK)
        #define ARCH_KMALLOC_MINALIGN 64u
        #define DMA_BIT_MASK(n) (((n) == 64) ? ~0ULL : ((1ULL << (n)) - 1ULL))
        #define PFN_PHYS(x) ((phys_addr_t)(x) << PAGE_SHIFT)
        #define READ_ONCE(x) (*(volatile __typeof__(x) *)&(x))
        #define WRITE_ONCE(x, v) (*(volatile __typeof__(x) *)&(x) = (v))
        #define smp_wmb() __sync_synchronize()
        #define min(a, b) ((a) < (b) ? (a) : (b))
        #define max(a, b) ((a) > (b) ? (a) : (b))
        #define min_t(type, a, b) ((type)(a) < (type)(b) ? (type)(a) : (type)(b))
        #define container_of(ptr, type, member) \
            ((type *)((char *)(ptr) - offsetof(type, member)))

        #define __IS_ENABLED_1 1
        #define __IS_ENABLED_0 0
        #define __IS_ENABLED_CAT(a, b) a##b
        #define __IS_ENABLED_EVAL(v) __IS_ENABLED_CAT(__IS_ENABLED_, v)
        #define IS_ENABLED(opt) (__IS_ENABLED_EVAL(opt) == 1)

        #define CONFIG_MMU_NOTIFIER 1
        #define CONFIG_HMM_MIRROR 1
        #define CONFIG_DEVICE_PRIVATE 1
        #define CONFIG_MEMCG 0
        #define NV_RS_HAVE_MIGRATE_DEVICE_RANGE 1
        #define NV_RS_HAVE_VM_INSERT_PAGES 1
        #define NV_RS_HAVE_VM_FLAGS_SET 1
        #if defined(__x86_64__) || defined(__i386__)
        #define CONFIG_X86 1
        #endif

        #define KERNEL_VERSION(a, b, c) (((a) << 16) + ((b) << 8) + (c))
        #define LINUX_VERSION_CODE KERNEL_VERSION(6, 12, 0)

        #define ERESTARTSYS 512
        #define GFP_KERNEL 0x1u
        #define GFP_KERNEL_ACCOUNT 0x2u
        #define __GFP_ZERO 0x4u
        #define __GFP_DIRECT_RECLAIM 0x8u
        #define __GFP_NOWARN 0x10u
        #define NUMA_NO_NODE (-1)

        #define S_IFDIR 0040000
        #define S_IRUGO 00444
        #define S_IXUGO 00111

        #define DMA_BIDIRECTIONAL 0
        #define DMA_TO_DEVICE 1

        #define VM_READ       0x00000001UL
        #define VM_WRITE      0x00000002UL
        #define VM_SHARED     0x00000008UL
        #define VM_DONTCOPY   0x00020000UL
        #define VM_DONTEXPAND 0x00040000UL
        #define VM_MIXEDMAP   0x10000000UL
        #define VM_WIPEONFORK 0x00100000UL
        #define VM_FAULT_SIGBUS 0x0002u

        #define _PAGE_RW    (1ULL << 1)
        #define _PAGE_DIRTY (1ULL << 6)

        #define MODULE_STATE_LIVE   0
        #define MODULE_STATE_COMING 1
        #define MODULE_STATE_GOING  2
        #define NOTIFY_DONE 0

        #define MISC_DYNAMIC_MINOR 255

        #define MAX_ERRNO 4095
        static inline void *ERR_PTR(long error) { return (void *)(intptr_t)error; }
        static inline long PTR_ERR(const void *ptr) { return (long)(intptr_t)ptr; }
        static inline bool IS_ERR(const void *ptr) {
            return (uintptr_t)ptr >= (uintptr_t)-MAX_ERRNO;
        }
        static inline void *u64_to_user_ptr(u64 x) { return (void *)(uintptr_t)x; }
        static inline int WARN_ON(int cond) { return cond ? 1 : 0; }

        #define pr_info(fmt, ...) do { M.log_lines++; if (0) printf(fmt, ##__VA_ARGS__); } while (0)
        #define pr_debug(fmt, ...) do { M.debug_lines++; if (0) printf(fmt, ##__VA_ARGS__); } while (0)
        #define pr_info_once(fmt, ...) pr_info(fmt, ##__VA_ARGS__)
        #define pr_info_ratelimited(fmt, ...) pr_info(fmt, ##__VA_ARGS__)
        #define pr_warn(fmt, ...) pr_info(fmt, ##__VA_ARGS__)
        #define pr_warn_once(fmt, ...) pr_info(fmt, ##__VA_ARGS__)
        #define pr_warn_ratelimited(fmt, ...) pr_info(fmt, ##__VA_ARGS__)
        #define pr_err(fmt, ...) pr_info(fmt, ##__VA_ARGS__)
        #define pr_err_ratelimited(fmt, ...) pr_info(fmt, ##__VA_ARGS__)

        /* ---- Bitmaps ---- */
        #define BITS_PER_LONG (sizeof(unsigned long) * 8)
        #define BITS_TO_LONGS(nr) (((nr) + BITS_PER_LONG - 1) / BITS_PER_LONG)
        #define DECLARE_BITMAP(name, bits) unsigned long name[BITS_TO_LONGS(bits)]

        static inline void set_bit(unsigned long nr, unsigned long *addr) {
            addr[nr / BITS_PER_LONG] |= (1UL << (nr % BITS_PER_LONG));
        }
        static inline void clear_bit(unsigned long nr, unsigned long *addr) {
            addr[nr / BITS_PER_LONG] &= ~(1UL << (nr % BITS_PER_LONG));
        }
        static inline bool test_bit(unsigned long nr, const unsigned long *addr) {
            return (addr[nr / BITS_PER_LONG] & (1UL << (nr % BITS_PER_LONG))) != 0;
        }
        static inline bool test_and_set_bit(unsigned long nr, unsigned long *addr) {
            bool old = test_bit(nr, addr);
            set_bit(nr, addr);
            return old;
        }
        static inline bool test_and_clear_bit(unsigned long nr, unsigned long *addr) {
            bool old = test_bit(nr, addr);
            clear_bit(nr, addr);
            return old;
        }
        static inline void bitmap_zero(unsigned long *dst, unsigned int nbits) {
            memset(dst, 0, BITS_TO_LONGS(nbits) * sizeof(unsigned long));
        }
        static inline bool bitmap_empty(const unsigned long *src, unsigned int nbits) {
            unsigned int words = BITS_TO_LONGS(nbits);
            for (unsigned int i = 0; i < words; i++) {
                if (src[i])
                    return false;
            }
            return true;
        }

        /* ---- Lists ---- */
        struct list_head {
            struct list_head *next, *prev;
        };
        #define LIST_HEAD_INIT(name) { &(name), &(name) }
        #define LIST_HEAD(name) struct list_head name = LIST_HEAD_INIT(name)
        static inline void INIT_LIST_HEAD(struct list_head *list) {
            list->next = list;
            list->prev = list;
        }
        static inline bool list_empty(const struct list_head *head) {
            return head->next == head;
        }
        static inline void __list_add(struct list_head *n, struct list_head *prev,
                                      struct list_head *next) {
            next->prev = n;
            n->next = next;
            n->prev = prev;
            prev->next = n;
        }
        static inline void list_add(struct list_head *n, struct list_head *head) {
            __list_add(n, head, head->next);
        }
        static inline void list_add_tail(struct list_head *n, struct list_head *head) {
            __list_add(n, head->prev, head);
        }
        static inline void list_del(struct list_head *entry) {
            entry->next->prev = entry->prev;
            entry->prev->next = entry->next;
            entry->next = entry;
            entry->prev = entry;
        }
        static inline void list_splice_tail_init(struct list_head *list,
                                                 struct list_head *head) {
            if (!list_empty(list)) {
                struct list_head *first = list->next;
                struct list_head *last = list->prev;
                struct list_head *at = head->prev;
                first->prev = at;
                at->next = first;
                last->next = head;
                head->prev = last;
                INIT_LIST_HEAD(list);
            }
        }
        #define list_entry(ptr, type, member) container_of(ptr, type, member)
        #define list_first_entry(ptr, type, member) list_entry((ptr)->next, type, member)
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

        /* ---- Atomics, locks, workqueues ---- */
        typedef struct { int counter; } atomic_t;
        typedef struct { s64 counter; } atomic64_t;
        #define ATOMIC_INIT(i) { (i) }
        static inline int atomic_read(const atomic_t *v) { return READ_ONCE(v->counter); }
        static inline void atomic_set(atomic_t *v, int i) { WRITE_ONCE(v->counter, i); }
        static inline void atomic_or(int i, atomic_t *v) {
            WRITE_ONCE(v->counter, READ_ONCE(v->counter) | i);
        }
        static inline void atomic_andnot(int i, atomic_t *v) {
            WRITE_ONCE(v->counter, READ_ONCE(v->counter) & ~i);
        }
        static inline s64 atomic64_read(const atomic64_t *v) { return READ_ONCE(v->counter); }
        static inline void atomic64_set(atomic64_t *v, s64 i) { WRITE_ONCE(v->counter, i); }

        struct mutex { int locked; const char *name; };
        #define DEFINE_MUTEX(x) struct mutex x = { 0, #x }
        static inline void mutex_init(struct mutex *m) {
            m->locked = 0;
            m->name = "init";
        }
        struct spinlock { int locked; };
        typedef struct spinlock spinlock_t;
        #define DEFINE_SPINLOCK(n) spinlock_t n = { 0 }
        struct rw_semaphore { int readers; int writers; };
        struct wait_queue_head { int wake_calls; };
        typedef struct wait_queue_head wait_queue_head_t;

        static inline void init_rwsem(struct rw_semaphore *sem) {
            sem->readers = 0;
            sem->writers = 0;
        }
        static inline void spin_lock_init(spinlock_t *l) { l->locked = 0; }
        static inline void init_waitqueue_head(wait_queue_head_t *q) { q->wake_calls = 0; }

        struct work_struct;
        typedef void (*work_func_t)(struct work_struct *work);
        struct work_struct { work_func_t func; bool pending; };
        struct delayed_work { struct work_struct work; };
        struct workqueue_struct { int id; };

        #define DECLARE_WORK(n, f) struct work_struct n = { .func = (f), .pending = false }
        #define DECLARE_DELAYED_WORK(n, f) struct delayed_work n = { .work = { .func = (f), .pending = false } }

        extern struct workqueue_struct *system_unbound_wq;
        extern struct workqueue_struct *system_wq;

        typedef struct { u64 pgprot; } pgprot_t;
        #define pgprot_val(x) ((x).pgprot)
        #define __pgprot(x) ((pgprot_t){ (x) })

        struct page {
            void *addr;
            u64 pfn;
            int refs;
            unsigned int order;
            bool allocated;
            bool split;
        };

        struct device {
            u64 dma_mask;
            u64 bus_dma_limit;
            bool swiotlb_force;
            bool translating_iommu;
            bool is_pci;
            int numa_node;
            int refs;
        };

        struct pci_dev { struct device dev; };
        struct class { int dummy; };
        struct cdev { int added; };
        struct kset { int dummy; };
        struct kobject {
            struct kobject *parent;
            struct kset *kset;
            const char *name;
        };
        struct module;
        struct module_kobject {
            struct kobject kobj;
            struct module *mod;
        };
        struct module {
            char name[64];
            int state;
            struct module_kobject mkobj;
        };
        struct notifier_block {
            int (*notifier_call)(struct notifier_block *, unsigned long, void *);
        };
        struct address_space_operations { int dummy; };
        struct address_space {
            struct inode *host;
            const struct address_space_operations *a_ops;
        };
        struct inode {
            struct address_space *i_mapping;
        };
        struct vm_area_struct;
        struct file_operations;
        struct file {
            const struct file_operations *f_op;
            struct address_space *f_mapping;
            void *private_data;
            int refs;
        };
        struct file_operations {
            struct module *owner;
            int (*open)(struct inode *, struct file *);
            int (*release)(struct inode *, struct file *);
            int (*mmap)(struct file *, struct vm_area_struct *);
            long (*unlocked_ioctl)(struct file *, unsigned int, unsigned long);
            long (*compat_ioctl)(struct file *, unsigned int, unsigned long);
        };
        struct miscdevice {
            int minor;
            const char *name;
            const struct file_operations *fops;
            umode_t mode;
        };
        struct mm_struct {
            atomic_t mm_users;
            int mm_count;
            int mmap_read_locks;
            int id;
        };
        struct fs_struct { int id; };
        struct dentry { int id; };
        struct vfsmount { int id; };
        struct path {
            struct vfsmount *mnt;
            struct dentry *dentry;
        };
        struct pid { int nr; };
        struct pid_namespace { int id; };
        enum pid_type { PIDTYPE_PID };
        struct task_struct {
            struct mm_struct *mm;
            struct fs_struct *fs;
            int refs;
            int locked;
        };
        struct vm_fault { unsigned long address; };
        struct vm_operations_struct {
            void (*open)(struct vm_area_struct *);
            void (*close)(struct vm_area_struct *);
            int (*mremap)(struct vm_area_struct *);
            vm_fault_t (*fault)(struct vm_fault *);
        };
        struct vm_area_struct {
            unsigned long vm_start;
            unsigned long vm_end;
            unsigned long vm_pgoff;
            vm_flags_t vm_flags;
            pgprot_t vm_page_prot;
            struct mm_struct *vm_mm;
            struct file *vm_file;
            const struct vm_operations_struct *vm_ops;
            void *vm_private_data;
        };
        struct seq_file {
            void *private;
            char buf[512];
            size_t len;
        };
        struct proc_dir_entry {
            char name[64];
            char target[64];
            struct proc_dir_entry *parent;
            int (*show)(struct seq_file *, void *);
            void *data;
            bool removed;
        };

        /* Module param hook: exposes static module_param variables to test TU */
        #define module_param(name, type, perm) \
            __typeof__(name) *mock_param_##name(void) { return &name; }
        #define module_param_named(ext_name, var, type, perm) \
            __typeof__(var) *mock_param_##ext_name(void) { return &var; }
        #define MODULE_PARM_DESC(name, desc)

        /* ---- Shared mock control state ---- */
        #define MOCK_MAX_PAGES 512
        #define MOCK_MAX_DMA_LEDGER 64
        #define MOCK_MAX_PROCS 128

        struct mock_dma_entry {
            bool used;
            bool detached;
            void *cpu_ptr;
            struct page *page;
            u32 gpu_id;
            struct device *dev;
            u64 dma;
        };

        struct mock_state {
            /* Lock accounting */
            int active_mutex_locks;
            int active_spinlocks;
            int active_rwsem_readers;
            int active_rwsem_writers;
            int active_mmap_read_locks;
            int rmapi_node_locked;
            int rm_api_locked;
            int hmm_locked;
            bool fail_rmapi_trylock;
            bool fail_uvm_trylock_once;
            int fail_mutex_interruptible;
            int fail_rmapi_interruptible;
            bool lock_order_violation;

            /* Live allocation/refcount accounting */
            int live_allocs;
            int total_dev_refs;
            int total_page_refs;
            int total_file_refs;
            int total_mm_count;
            int total_mm_users;

            /* Time */
            unsigned long jiffies_val;
            int msleep_calls;
            int msleep_jiffies_step;

            /* Entry gate */
            int gate_enter_rc;
            int gate_depth;
            int gate_enter_calls;
            int gate_release_calls;
            int gate_exit_calls;

            /* Module / chardev / misc / sysfs */
            struct module this_mod;
            struct kobject mod_parent;
            struct kset mod_kset;
            struct module *stock_uvm_mod;
            struct class dev_class;
            bool owns_standard_nodes;
            bool devnode_class_null;
            int chrdev_add_rc;
            int device_create_rc;
            int misc_register_rc;
            int sysfs_link_rc;
            int register_mod_nb_rc;
            bool chrdev_registered;
            bool misc_registered;
            bool sysfs_linked;
            const struct file_operations *captured_fops;
            struct notifier_block *captured_mod_nb;
            u32 last_module_config_bits;
            int module_config_calls;

            /* Workqueues */
            struct delayed_work *last_delayed_work;
            int queue_delayed_calls;
            int cancel_delayed_calls;
            struct work_struct *last_queued_work;
            struct work_struct *last_cancelled_work;
            int queue_work_calls;
            int schedule_work_calls;
            int flush_work_calls;
            int cancel_work_calls;
            bool run_reap_on_flush;
            int live_dma_maps;
            struct {
                bool used;
                struct device *dev;
                dma_addr_t addr;
                size_t size;
                int dir;
            } stream_maps[64];
            int live_hmm_dma_maps;
            struct {
                bool used;
                void *dev;
                u64 dma;
            } hmm_maps[64];

            /* Fault poll / worker mocks */
            int replayable_calls;
            int replayable_cancelled_remaining;
            u32 replayable_gpu_id;
            u64 replayable_inst_ptr;
            u64 replayable_va;
            int rc_recover_calls;
            bool rc_recover_retry;
            int requeue_cancelled_calls;
            int r620_calls;
            bool r620_last_uvm_held;
            bool r620_saw_rmapi_locked;
            u32 r620_return_raw;
            int drain_deferred_frees_calls;
            bool drain_deferred_frees_rc;
            int queue_backing_reclaim_calls;

            /* Page / DMA mocks */
            struct page pages[MOCK_MAX_PAGES];
            u8 page_mem[MOCK_MAX_PAGES][PAGE_SIZE];
            u64 next_dma_addr;
            bool fail_alloc_page;
            bool fail_high_order_alloc;
            bool fail_dma_map;
            bool fail_dma_coherent;
            int dma_map_calls;
            int dma_unmap_calls;
            int dma_coherent_allocs;
            int dma_coherent_frees;
            int dma_last_map_dir;
            int dma_last_unmap_dir;
            int dma_sync_cpu_calls;
            int dma_sync_dev_calls;
            struct device *dma_sync_cpu_last_dev;
            dma_addr_t dma_sync_cpu_last_addr;
            size_t dma_sync_cpu_last_size;
            int dma_sync_cpu_last_dir;
            struct device *dma_sync_dev_last_dev;
            dma_addr_t dma_sync_dev_last_addr;
            size_t dma_sync_dev_last_size;
            int dma_sync_dev_last_dir;
            int split_page_calls;
            struct device *gpu_dev_map[8];
            int default_dma_calls;
            struct mock_dma_entry dma_ledger[MOCK_MAX_DMA_LEDGER];
            int force_dma_insert_rc;
            u64 force_dma_existing;
            int retire_gpu_page_trees_calls;

            /* UVM file / ioctl mocks */
            size_t file_size;
            size_t file_align;
            u8 file_template[256];
            int file_init_rc;
            char caller_lib_ver[32];
            int file_init_calls;
            bool file_init_saw_rmapi_locked;
            void *last_file_init_state;
            int file_release_calls;
            int route_size_rc;
            size_t route_size_val;
            int file_ioctl_calls;
            int file_ioctl_rc_seq[4];
            bool file_ioctl_rm_locked[4];
            bool file_ioctl_mm_same;
            void *file_ioctl_mm_other;
            bool file_ioctl_mm_live;
            bool file_mm_enabled;
            bool file_pageable_access;
            bool file_is_mm;
            bool file_mm_enabled_after_init;
            bool file_is_mm_after_mm_init;
            int file_mm_shutdown_calls;
            int file_refuse_pageable_calls;
            int file_tools_copy_calls;
            u64 file_sema_serial;
            int file_sema_release_calls;
            u32 file_sema_release_rc;
            u64 file_sema_last_serial;
            int fail_copy_from_user;
            int fail_copy_to_user;
            bool runtime_engines;
            /* Lines at info level or above, and at debug level. */
            unsigned log_lines, debug_lines;

            /* fd table for fget */
            struct file *fd_table[16];

            /* Export dmabuf mocks */
            int external_obj_rc;
            u32 ext_client;
            u32 ext_object;
            u64 ext_offset;
            int export_dmabuf_rc;
            u32 export_dmabuf_status;
            int dmabuf_publish_calls;
            bool dmabuf_last_install;

            /* VMA / mmap mocks */
            int file_mmap_rc;
            u8 file_mmap_kind;
            bool file_mmap_last_shared_rw;
            bool file_mmap_last_same_mm;
            int vm_insert_page_calls;
            int vm_insert_pages_calls;
            unsigned long vm_insert_pages_leftover;
            int vm_insert_rc;
            int unmap_range_calls;
            loff_t last_unmap_offset;
            u64 last_unmap_len;
            int vma_split_rc;
            int vma_split_calls;
            u64 last_split_boundary;
            int vma_unsplit_calls;
            u64 last_unsplit_boundary;
            int vma_closed_calls;
            bool vma_closed_ret;
            u64 vma_closed_full_start;
            u64 vma_closed_full_end;
            bool vma_closed_last_exiting;
            int vma_remap_calls;

            /* HMM mocks */
            int hmm_register_mm_rc;
            int hmm_register_mm_try_rc;
            int hmm_register_mm_calls;
            int hmm_notifier_insert_rc;
            int hmm_notifier_insert_calls;
            int hmm_notifier_remove_calls;
            u64 last_hmm_cookie;
            int hmm_vma_check_rc;
            u64 hmm_vma_start;
            u64 hmm_vma_end;
            bool hmm_vma_writable;
            bool hmm_vma_io_pfnmap;
            bool hmm_vma_range_valid_ret;
            int hmm_make_resident_cpu_rc;
            int hmm_make_resident_cpu_calls;
            int hmm_vma_eligible_rc;
            int hmm_vma_eligible_calls;
            int hmm_range_fault_rc;
            u64 hmm_fault_pfn;
            unsigned long hmm_fault_seq;
            bool hmm_read_retry_ret;
            int hmm_clear_pte_calls;
            bool hmm_clear_pte_ret;
            int hmm_tlb_inv_calls;
            bool hmm_tlb_inv_ret;
            bool hmm_gpu_ending_ret;
            bool hmm_gpu_flushable_ret;
            int hmm_gpu_flushable_countdown;
            int hmm_prepare_calls;
            int hmm_resolved_calls;
            u32 hmm_resolved_ret;
            bool hmm_resolved_last_requeue;
            u64 hmm_resolved_last_dma;
            bool hmm_pending_ret;
            int hmm_next_remaining;
            void *hmm_next_state;
            u32 hmm_next_gpu_id;
            u64 hmm_next_va_space;
            u64 hmm_next_addr;
            bool hmm_next_write;
            bool hmm_next_migrations;
            int hmm_dma_map_calls;
            int hmm_dma_unmap_calls;
            int hmm_pfn_get_calls;
            int hmm_pfn_put_calls;
            int hmm_kept_release_calls;
            int vid_area_lost_calls;
            int lost_trees_stopped_calls;

            /* Procfs mocks */
            bool proc_tree_exists_ret;
            int proc_mkdir_fail_at;
            int proc_mkdir_calls;
            int proc_symlink_fail_at;
            int proc_symlink_calls;
            int proc_create_single_fail;
            int proc_remove_calls;
            struct proc_dir_entry procs[MOCK_MAX_PROCS];
            int proc_count;
            int proc_publish_pending_calls;
            u32 proc_publish_pending_from;
            int proc_unpublish_all_calls;
            int init_task_has_fs;

            /* Current task */
            struct task_struct current_task;
            struct task_struct init_task_obj;
            struct fs_struct init_fs_obj;
            struct pid init_pid_obj;
        };

        extern struct mock_state M;
        extern struct pid_namespace init_pid_ns;

        #define THIS_MODULE (&M.this_mod)
        #define current (&M.current_task)
        #define jiffies (M.jiffies_val)

        static inline unsigned long msecs_to_jiffies(unsigned int m) { return m; }
        static inline bool time_after(unsigned long a, unsigned long b) {
            return (long)(b - a) < 0;
        }
        static inline void msleep(unsigned int msecs) {
            M.msleep_calls++;
            M.jiffies_val += M.msleep_jiffies_step ? (unsigned long)M.msleep_jiffies_step : msecs;
        }
        static inline void cond_resched(void) {}
        static inline unsigned long totalram_pages(void) { return 262144UL; }
        static inline int numa_mem_id(void) { return 3; }

        void mock_reset(void);
        void mock_assert_clean_locks(void);
        void mock_assert_clean_refs(void);

        /* Kernel primitives implemented in mock_support.c */
        void mutex_lock(struct mutex *m);
        int mutex_lock_interruptible(struct mutex *m);
        int mutex_trylock(struct mutex *m);
        void mutex_unlock(struct mutex *m);
        void spin_lock(spinlock_t *l);
        void spin_unlock(spinlock_t *l);
        void down_read(struct rw_semaphore *s);
        void up_read(struct rw_semaphore *s);
        void down_write(struct rw_semaphore *s);
        void downgrade_write(struct rw_semaphore *s);
        void wake_up(wait_queue_head_t *q);

        void *kzalloc(size_t size, gfp_t gfp);
        void *kvmalloc(size_t size, gfp_t gfp);
        void *kvzalloc(size_t size, gfp_t gfp);
        void kfree(const void *p);
        void kvfree(const void *p);

        struct page *alloc_pages(gfp_t gfp, unsigned int order);
        struct page *alloc_page(gfp_t gfp);
        void split_page(struct page *page, unsigned int order);
        void __free_pages(struct page *page, unsigned int order);
        void __free_page(struct page *page);
        void free_page(unsigned long addr);
        void free_pages(unsigned long addr, unsigned int order);
        void *page_address(const struct page *page);
        u64 page_to_pfn(const struct page *page);
        struct page *virt_to_page(const void *addr);
        void get_page(struct page *page);
        void put_page(struct page *page);

        void put_device(struct device *dev);
        int dev_to_node(struct device *dev);
        bool dev_is_pci(struct device *dev);
        u64 dma_get_mask(struct device *dev);
        bool is_swiotlb_force_bounce(struct device *dev);
        dma_addr_t dma_map_page(struct device *dev, struct page *page,
                                size_t offset, size_t size, int dir);
        void dma_unmap_page(struct device *dev, dma_addr_t addr, size_t size, int dir);
        bool dma_mapping_error(struct device *dev, dma_addr_t addr);
        void *dma_alloc_coherent(struct device *dev, size_t size, dma_addr_t *dma_handle, gfp_t gfp);
        void dma_free_coherent(struct device *dev, size_t size, void *cpu_addr, dma_addr_t dma_handle);
        void dma_sync_single_for_cpu(struct device *dev, dma_addr_t addr, size_t size, int dir);
        void dma_sync_single_for_device(struct device *dev, dma_addr_t addr, size_t size, int dir);

        bool schedule_work(struct work_struct *work);
        bool queue_work(struct workqueue_struct *wq, struct work_struct *work);
        bool queue_delayed_work(struct workqueue_struct *wq, struct delayed_work *dwork, unsigned long delay);
        bool cancel_work_sync(struct work_struct *work);
        bool cancel_delayed_work_sync(struct delayed_work *dwork);
        bool flush_work(struct work_struct *work);
        static inline bool flush_delayed_work(struct delayed_work *dwork)
        {
            return flush_work(&dwork->work);
        }

        size_t copy_from_user(void *to, const void __user *from, size_t n);
        size_t copy_to_user(void __user *to, const void *from, size_t n);
        struct file *fget(unsigned int fd);
        void fput(struct file *file);
        void mmgrab(struct mm_struct *mm);
        void mmdrop(struct mm_struct *mm);
        bool mmget_not_zero(struct mm_struct *mm);
        void mmput(struct mm_struct *mm);
        void mmap_read_lock(struct mm_struct *mm);
        bool mmap_read_trylock(struct mm_struct *mm);
        void mmap_read_unlock(struct mm_struct *mm);
        void address_space_init_once(struct address_space *mapping);
        pgprot_t vm_get_page_prot(vm_flags_t vm_flags);
        void vm_flags_set(struct vm_area_struct *vma, vm_flags_t flags);
        void vm_flags_clear(struct vm_area_struct *vma, vm_flags_t flags);
        int vm_insert_page(struct vm_area_struct *vma, unsigned long addr, struct page *page);
        int vm_insert_pages(struct vm_area_struct *vma, unsigned long addr, struct page **pages, unsigned long *num);
        void unmap_mapping_range(struct address_space *mapping, loff_t holebegin, loff_t holelen, int even_cows);

        int misc_register(struct miscdevice *misc);
        void misc_deregister(struct miscdevice *misc);
        struct device *device_create(const struct class *cls, struct device *parent,
                                     dev_t devt, void *drvdata, const char *fmt, ...);
        void device_unregister(struct device *dev);
        void cdev_del(struct cdev *p);
        void unregister_chrdev_region(dev_t from, unsigned int count);
        int sysfs_create_link_nowarn(struct kobject *kobj, struct kobject *target, const char *name);
        void sysfs_remove_link(struct kobject *kobj, const char *name);
        struct kobject *kset_find_obj(struct kset *kset, const char *name);
        void kobject_put(struct kobject *kobj);
        int register_module_notifier(struct notifier_block *nb);
        int unregister_module_notifier(struct notifier_block *nb);

        struct proc_dir_entry *proc_mkdir_mode(const char *name, umode_t mode, struct proc_dir_entry *parent);
        struct proc_dir_entry *proc_symlink(const char *name, struct proc_dir_entry *parent, const char *dest);
        struct proc_dir_entry *proc_create_single_data(const char *name, umode_t mode,
                                                       struct proc_dir_entry *parent,
                                                       int (*show)(struct seq_file *, void *), void *data);
        void proc_remove(struct proc_dir_entry *de);
        void seq_write(struct seq_file *seq, const void *data, size_t len);

        void rcu_read_lock(void);
        void rcu_read_unlock(void);
        struct pid *find_pid_ns(int nr, struct pid_namespace *ns);
        struct task_struct *pid_task(struct pid *pid, enum pid_type type);
        void get_task_struct(struct task_struct *t);
        void put_task_struct(struct task_struct *t);
        void task_lock(struct task_struct *t);
        void task_unlock(struct task_struct *t);
        void get_fs_root(struct fs_struct *fs, struct path *root);
        int vfs_path_lookup(struct dentry *dentry, struct vfsmount *mnt,
                            const char *name, unsigned int flags, struct path *path);
        void path_put(const struct path *path);

        static inline unsigned int ilog2(unsigned int n) {
            unsigned int r = 0;
            while (n >>= 1)
                r++;
            return r;
        }
        static inline unsigned int get_order(unsigned long size) {
            unsigned int order = 0;
            unsigned long pages = (size + PAGE_SIZE - 1UL) >> PAGE_SHIFT;
            while ((1UL << order) < pages)
                order++;
            return order;
        }

        #define wait_event(wq, cond) do { assert(cond); (void)(wq); } while (0)
        static inline int fatal_signal_pending(struct task_struct *p) {
            (void)p;
            return 0;
        }

        #endif
        """
    ),
    "linux/atomic.h": '#include "mock_state.h"\n',
    "linux/cdev.h": '#include "mock_state.h"\n',
    "linux/delay.h": '#include "mock_state.h"\n',
    "linux/device.h": '#include "mock_state.h"\n',
    "linux/dma-mapping.h": '#include "mock_state.h"\n',
    "linux/errno.h": '#include "mock_state.h"\n',
    "linux/file.h": '#include "mock_state.h"\n',
    "linux/fs.h": '#include "mock_state.h"\n',
    "linux/fs_struct.h": '#include "mock_state.h"\n',
    "linux/jiffies.h": '#include "mock_state.h"\n',
    "linux/log2.h": '#include "mock_state.h"\n',
    "linux/memcontrol.h": '#include "mock_state.h"\n',
    "linux/miscdevice.h": '#include "mock_state.h"\n',
    "linux/version.h": '#include "mock_state.h"\n',
    "linux/mm.h": '#include "mock_state.h"\n',
    "linux/module.h": '#include "mock_state.h"\n',
    "linux/mutex.h": '#include "mock_state.h"\n',
    "linux/namei.h": '#include "mock_state.h"\n',
    "linux/numa.h": '#include "mock_state.h"\n',
    "linux/pid.h": '#include "mock_state.h"\n',
    "linux/pid_namespace.h": '#include "mock_state.h"\n',
    "linux/rcupdate.h": '#include "mock_state.h"\n',
    "linux/pci.h": '#include "mock_state.h"\n',
    "linux/proc_fs.h": '#include "mock_state.h"\n',
    "linux/rwsem.h": '#include "mock_state.h"\n',
    "linux/sched.h": '#include "mock_state.h"\n',
    "linux/sched/mm.h": '#include "mock_state.h"\n',
    "linux/sched/signal.h": '#include "mock_state.h"\n',
    "linux/sched/task.h": '#include "mock_state.h"\n',
    "linux/seq_file.h": '#include "mock_state.h"\n',
    "linux/spinlock.h": '#include "mock_state.h"\n',
    "linux/wait.h": '#include "mock_state.h"\n',
    "linux/slab.h": '#include "mock_state.h"\n',
    "linux/swiotlb.h": '#include "mock_state.h"\n',
    "linux/sysfs.h": '#include "mock_state.h"\n',
    "linux/types.h": '#include "mock_state.h"\n',
    "linux/mm_types.h": '#include "mock_state.h"\n',
    "linux/uaccess.h": '#include "mock_state.h"\n',
    "linux/vmalloc.h": '#include "mock_state.h"\n',
    "linux/workqueue.h": '#include "mock_state.h"\n',
    "linux/list.h": '#include "mock_state.h"\n',
}

MOCK_SUPPORT_C = textwrap.dedent(
    r"""
    #include "mock_state.h"
    #include "dmabuf_p2p.h"
    #include "entry_gate.h"
    #include "gpu_bridge.h"
    #include "gpu_owner.h"
    #include "hmm_adapter.h"
    #include "rmapi_node.h"
    #include "uvm_node.h"

    struct mock_state M;
    struct pid_namespace init_pid_ns = { 1 };
    static struct workqueue_struct g_unbound_wq = { 1 };
    static struct workqueue_struct g_percpu_wq = { 2 };
    struct workqueue_struct *system_unbound_wq = &g_unbound_wq;
    struct workqueue_struct *system_wq = &g_percpu_wq;

    /* Forward declarations for Rust-side symbols referenced by uvm_node.c */
    struct nv_rs_external_map_diagnostic {
        const char *stage;
        s32 gpu_minor;
        u64 mapped_bytes;
    };
    struct nv_rs_uvm_cpu_dma_record {
        void *cpu_ptr;
        struct page *page;
        u32 gpu_id;
        struct device *dev;
        u64 dma;
    };
    struct nv_rs_hmm_pte_slot { u64 words[8]; };
    struct nv_rs_hmm_notifier { u64 cookie; u64 start; u64 length; bool active; };
    struct nv_rs_hmm_devmem { u32 gpu_id; bool dead; bool has_roots; };
    struct nv_rs_hmm_root { int dummy; };
    struct nv_rs_hmm_migration { int dummy; };
    struct nv_rs_uvm_procfs_names {
        char parent_dir[48];
        char gpu_dir[16];
        char id_link[16];
        char instance_link[48];
        char link_target[64];
    };

    void mock_reset(void)
    {
        memset(&M, 0, sizeof(M));
        M.dma_last_map_dir = -1;
        M.dma_last_unmap_dir = -1;
        M.dma_sync_cpu_last_dir = -1;
        M.dma_sync_dev_last_dir = -1;
        M.jiffies_val = 1000;
        M.next_dma_addr = 0x100000000ULL;
        M.file_size = 64;
        M.file_align = 8;
        memset(M.file_template, 0x5a, sizeof(M.file_template));
        M.route_size_val = 64;
        M.owns_standard_nodes = true;
        M.hmm_clear_pte_ret = true;
        M.hmm_tlb_inv_ret = true;
        M.hmm_gpu_flushable_ret = true;
        M.hmm_vma_range_valid_ret = true;
        M.hmm_resolved_ret = 1; /* NV_RS_HMM_MAPPED */
        M.vma_closed_ret = true;
        M.this_mod.mkobj.kobj.parent = &M.mod_parent;
        M.this_mod.mkobj.kobj.kset = &M.mod_kset;
        M.this_mod.mkobj.mod = &M.this_mod;
        M.init_task_has_fs = 1;
        M.init_task_obj.fs = &M.init_fs_obj;
        M.init_pid_obj.nr = 1;
        for (int i = 0; i < MOCK_MAX_PAGES; i++) {
            M.pages[i].addr = M.page_mem[i];
            M.pages[i].pfn = 0x10000ULL + (u64)i;
        }
    }

    void mock_assert_clean_locks(void)
    {
        assert(!M.lock_order_violation);
        assert(M.active_mutex_locks == 0);
        assert(M.active_spinlocks == 0);
        assert(M.active_rwsem_readers == 0);
        assert(M.active_rwsem_writers == 0);
        assert(M.active_mmap_read_locks == 0);
        assert(M.rmapi_node_locked == 0);
        assert(M.rm_api_locked == 0);
        assert(M.hmm_locked == 0);
        assert(M.gate_depth == 0);
    }

    void mock_assert_clean_refs(void)
    {
        assert(M.total_dev_refs == 0);
        assert(M.total_page_refs == 0);
        assert(M.total_file_refs == 0);
        assert(M.total_mm_count == 0);
        assert(M.total_mm_users == 0);
        assert(M.live_allocs == 0);
        assert(M.live_dma_maps == 0);
        assert(M.live_hmm_dma_maps == 0);
    }

    /* ---- Lock primitives ---- */
    void mutex_lock(struct mutex *m)
    {
        assert(m->locked == 0);
        m->locked = 1;
        M.active_mutex_locks++;
    }
    int mutex_lock_interruptible(struct mutex *m)
    {
        if (M.fail_mutex_interruptible) {
            M.fail_mutex_interruptible--;
            return -EINTR;
        }
        mutex_lock(m);
        return 0;
    }
    int mutex_trylock(struct mutex *m)
    {
        if (m->locked)
            return 0;
        if (M.fail_uvm_trylock_once) {
            M.fail_uvm_trylock_once = false;
            return 0;
        }
        m->locked = 1;
        M.active_mutex_locks++;
        return 1;
    }
    void mutex_unlock(struct mutex *m)
    {
        assert(m->locked == 1);
        m->locked = 0;
        M.active_mutex_locks--;
    }
    void spin_lock(spinlock_t *l)
    {
        assert(l->locked == 0);
        l->locked = 1;
        M.active_spinlocks++;
    }
    void spin_unlock(spinlock_t *l)
    {
        assert(l->locked == 1);
        l->locked = 0;
        M.active_spinlocks--;
    }
    void down_read(struct rw_semaphore *s)
    {
        assert(s->writers == 0);
        s->readers++;
        M.active_rwsem_readers++;
    }
    void up_read(struct rw_semaphore *s)
    {
        assert(s->readers > 0);
        s->readers--;
        M.active_rwsem_readers--;
    }
    void down_write(struct rw_semaphore *s)
    {
        assert(s->readers == 0 && s->writers == 0);
        s->writers = 1;
        M.active_rwsem_writers++;
    }
    void downgrade_write(struct rw_semaphore *s)
    {
        assert(s->writers == 1 && s->readers == 0);
        s->writers = 0;
        s->readers = 1;
        M.active_rwsem_writers--;
        M.active_rwsem_readers++;
    }
    void wake_up(wait_queue_head_t *q) { q->wake_calls++; }

    /* RM API / node locks with strict RM -> UVM lock order enforcement */
    void nv_rs_rm_api_lock(void)
    {
        assert(M.rm_api_locked == 0);
        assert(M.rmapi_node_locked == 0);
        M.rm_api_locked = 1;
    }
    void nv_rs_rm_api_unlock(void)
    {
        assert(M.rm_api_locked == 1);
        M.rm_api_locked = 0;
    }
    void nv_rs_rmapi_node_lock(void)
    {
        if (M.active_mutex_locks != 0)
            M.lock_order_violation = true;
        assert(M.rmapi_node_locked == 0);
        M.rmapi_node_locked = 1;
    }
    int nv_rs_rmapi_node_lock_interruptible(void)
    {
        if (M.fail_rmapi_interruptible) {
            M.fail_rmapi_interruptible--;
            return -ERESTARTSYS;
        }
        nv_rs_rmapi_node_lock();
        return 0;
    }
    int nv_rs_rmapi_node_trylock(void)
    {
        if (M.rmapi_node_locked || M.fail_rmapi_trylock)
            return 0;
        if (M.active_mutex_locks != 0)
            M.lock_order_violation = true;
        M.rmapi_node_locked = 1;
        return 1;
    }
    void nv_rs_rmapi_node_unlock(void)
    {
        assert(M.rmapi_node_locked == 1);
        M.rmapi_node_locked = 0;
    }

    /* ---- Entry gate ---- */
    int nv_rs_gate_enter(void)
    {
        M.gate_enter_calls++;
        if (M.gate_enter_rc)
            return M.gate_enter_rc;
        M.gate_depth++;
        return 0;
    }
    void nv_rs_gate_enter_release(void)
    {
        M.gate_release_calls++;
        M.gate_depth++;
    }
    void nv_rs_gate_exit(void)
    {
        assert(M.gate_depth > 0);
        M.gate_depth--;
        M.gate_exit_calls++;
    }
    bool nv_rs_gate_closing(void) { return false; }

    /* ---- Heap & Pages ---- */
    void *kzalloc(size_t size, gfp_t gfp)
    {
        (void)gfp;
        void *p = calloc(1, size ? size : 1);
        if (p)
            M.live_allocs++;
        return p;
    }
    void *kvmalloc(size_t size, gfp_t gfp) { return kzalloc(size, gfp); }
    void *kvzalloc(size_t size, gfp_t gfp) { return kzalloc(size, gfp); }
    void kfree(const void *p)
    {
        if (!p)
            return;
        assert(M.live_allocs > 0);
        M.live_allocs--;
        free((void *)p);
    }
    void kvfree(const void *p) { kfree(p); }

    struct page *alloc_pages(gfp_t gfp, unsigned int order)
    {
        unsigned int count = 1u << order;
        if (M.fail_alloc_page)
            return NULL;
        if (order > 0 && M.fail_high_order_alloc)
            return NULL;
        for (unsigned int i = 0; i + count <= MOCK_MAX_PAGES; i++) {
            bool ok = true;
            for (unsigned int j = 0; j < count; j++) {
                if (M.pages[i + j].allocated) {
                    ok = false;
                    break;
                }
            }
            if (!ok)
                continue;
            for (unsigned int j = 0; j < count; j++) {
                M.pages[i + j].allocated = true;
                M.pages[i + j].order = (j == 0) ? order : 0;
                M.pages[i + j].split = false;
                M.pages[i + j].refs = 1;
                M.total_page_refs++;
                if (gfp & __GFP_ZERO)
                    memset(M.pages[i + j].addr, 0, PAGE_SIZE);
            }
            return &M.pages[i];
        }
        return NULL;
    }
    struct page *alloc_page(gfp_t gfp) { return alloc_pages(gfp, 0); }
    void split_page(struct page *page, unsigned int order)
    {
        M.split_page_calls++;
        unsigned int count = 1u << order;
        for (unsigned int i = 0; i < count; i++) {
            page[i].order = 0;
            page[i].split = true;
        }
    }
    void __free_pages(struct page *page, unsigned int order)
    {
        unsigned int count = 1u << order;
        assert(page >= M.pages && page + count <= M.pages + MOCK_MAX_PAGES);
        for (unsigned int i = 0; i < count; i++) {
            assert(page[i].allocated && page[i].refs == 1);
            page[i].allocated = false;
            page[i].refs = 0;
            M.total_page_refs--;
        }
    }
    void __free_page(struct page *page) { __free_pages(page, 0); }
    void free_page(unsigned long addr)
    {
        if (!addr)
            return;
        __free_page(virt_to_page((const void *)(uintptr_t)addr));
    }
    void free_pages(unsigned long addr, unsigned int order)
    {
        if (!addr)
            return;
        __free_pages(virt_to_page((const void *)(uintptr_t)addr), order);
    }
    void *page_address(const struct page *page) { return page->addr; }
    u64 page_to_pfn(const struct page *page) { return page->pfn; }
    struct page *virt_to_page(const void *addr)
    {
        for (int i = 0; i < MOCK_MAX_PAGES; i++) {
            if (M.pages[i].addr == addr)
                return &M.pages[i];
        }
        assert(0 && "virt_to_page on unknown address");
        return NULL;
    }
    void get_page(struct page *page)
    {
        assert(page->refs >= 1);
        page->refs++;
        M.total_page_refs++;
    }
    void put_page(struct page *page)
    {
        assert(page->refs >= 1);
        page->refs--;
        M.total_page_refs--;
    }

    /* ---- Device & DMA ---- */
    void put_device(struct device *dev)
    {
        if (!dev)
            return;
        assert(dev->refs > 0);
        dev->refs--;
        M.total_dev_refs--;
    }
    int dev_to_node(struct device *dev) { return dev ? dev->numa_node : NUMA_NO_NODE; }
    bool dev_is_pci(struct device *dev) { return dev && dev->is_pci; }
    u64 dma_get_mask(struct device *dev) { return dev->dma_mask; }
    bool is_swiotlb_force_bounce(struct device *dev) { return dev && dev->swiotlb_force; }
    dma_addr_t dma_map_page(struct device *dev, struct page *page,
                            size_t offset, size_t size, int dir)
    {
        (void)page; (void)offset;
        M.dma_map_calls++;
        M.dma_last_map_dir = dir;
        if (M.fail_dma_map)
            return ~0ULL;
        dma_addr_t d = M.next_dma_addr;
        M.next_dma_addr += PAGE_SIZE;
        bool stored = false;
        for (size_t i = 0; i < ARRAY_SIZE(M.stream_maps); i++) {
            if (!M.stream_maps[i].used) {
                M.stream_maps[i].used = true;
                M.stream_maps[i].dev = dev;
                M.stream_maps[i].addr = d;
                M.stream_maps[i].size = size;
                M.stream_maps[i].dir = dir;
                stored = true;
                break;
            }
        }
        assert(stored);
        M.live_dma_maps++;
        return d;
    }
    void dma_unmap_page(struct device *dev, dma_addr_t addr, size_t size, int dir)
    {
        bool found = false;
        for (size_t i = 0; i < ARRAY_SIZE(M.stream_maps); i++) {
            if (M.stream_maps[i].used &&
                M.stream_maps[i].dev == dev &&
                M.stream_maps[i].addr == addr &&
                M.stream_maps[i].size == size &&
                M.stream_maps[i].dir == dir) {
                M.stream_maps[i].used = false;
                found = true;
                break;
            }
        }
        assert(found);
        assert(M.live_dma_maps > 0);
        M.live_dma_maps--;
        M.dma_unmap_calls++;
        M.dma_last_unmap_dir = dir;
    }
    bool dma_mapping_error(struct device *dev, dma_addr_t addr)
    {
        (void)dev;
        return addr == ~0ULL;
    }
    void *dma_alloc_coherent(struct device *dev, size_t size, dma_addr_t *dma_handle, gfp_t gfp)
    {
        (void)dev; (void)gfp;
        if (M.fail_dma_coherent)
            return NULL;
        void *p = kzalloc(size, gfp);
        if (!p)
            return NULL;
        M.dma_coherent_allocs++;
        *dma_handle = M.next_dma_addr;
        M.next_dma_addr += PAGE_ALIGN(size);
        return p;
    }
    void dma_free_coherent(struct device *dev, size_t size, void *cpu_addr, dma_addr_t dma_handle)
    {
        (void)dev; (void)size; (void)dma_handle;
        M.dma_coherent_frees++;
        kfree(cpu_addr);
    }
    void dma_sync_single_for_cpu(struct device *dev, dma_addr_t addr, size_t size, int dir)
    {
        M.dma_sync_cpu_last_dev = dev;
        M.dma_sync_cpu_last_addr = addr;
        M.dma_sync_cpu_last_size = size;
        M.dma_sync_cpu_last_dir = dir;
        M.dma_sync_cpu_calls++;
    }
    void dma_sync_single_for_device(struct device *dev, dma_addr_t addr, size_t size, int dir)
    {
        M.dma_sync_dev_last_dev = dev;
        M.dma_sync_dev_last_addr = addr;
        M.dma_sync_dev_last_size = size;
        M.dma_sync_dev_last_dir = dir;
        M.dma_sync_dev_calls++;
    }

    /* ---- Workqueues ---- */
    bool schedule_work(struct work_struct *work)
    {
        M.schedule_work_calls++;
        M.last_queued_work = work;
        if (work)
            work->pending = true;
        return true;
    }
    bool queue_work(struct workqueue_struct *wq, struct work_struct *work)
    {
        (void)wq;
        M.queue_work_calls++;
        M.last_queued_work = work;
        if (work)
            work->pending = true;
        return true;
    }
    bool queue_delayed_work(struct workqueue_struct *wq, struct delayed_work *dwork, unsigned long delay)
    {
        (void)wq;
        M.queue_delayed_calls++;
        M.last_delayed_work = dwork;
        if (delay == 0 && dwork)
            M.last_queued_work = &dwork->work;
        return true;
    }
    bool cancel_work_sync(struct work_struct *work)
    {
        M.cancel_work_calls++;
        M.last_cancelled_work = work;
        bool was_pending = work && work->pending;
        if (work)
            work->pending = false;
        return was_pending;
    }
    bool cancel_delayed_work_sync(struct delayed_work *dwork)
    {
        (void)dwork;
        M.cancel_delayed_calls++;
        return true;
    }
    bool flush_work(struct work_struct *work)
    {
        M.flush_work_calls++;
        if (M.run_reap_on_flush && work && work->func) {
            work->pending = false;
            work->func(work);
        }
        return true;
    }

    /* ---- Usercopy, fd, mm, VMA ---- */
    size_t copy_from_user(void *to, const void __user *from, size_t n)
    {
        if (M.fail_copy_from_user)
            return n;
        memcpy(to, from, n);
        return 0;
    }
    size_t copy_to_user(void __user *to, const void *from, size_t n)
    {
        if (M.fail_copy_to_user)
            return n;
        memcpy(to, from, n);
        return 0;
    }
    struct file *fget(unsigned int fd)
    {
        if (fd >= ARRAY_SIZE(M.fd_table) || !M.fd_table[fd])
            return NULL;
        M.fd_table[fd]->refs++;
        M.total_file_refs++;
        return M.fd_table[fd];
    }
    void fput(struct file *file)
    {
        if (!file)
            return;
        assert(file->refs > 0);
        file->refs--;
        M.total_file_refs--;
    }
    void mmgrab(struct mm_struct *mm)
    {
        mm->mm_count++;
        M.total_mm_count++;
    }
    void mmdrop(struct mm_struct *mm)
    {
        assert(mm->mm_count > 0);
        mm->mm_count--;
        M.total_mm_count--;
    }
    bool mmget_not_zero(struct mm_struct *mm)
    {
        if (atomic_read(&mm->mm_users) <= 0)
            return false;
        atomic_set(&mm->mm_users, atomic_read(&mm->mm_users) + 1);
        M.total_mm_users++;
        return true;
    }
    void mmput(struct mm_struct *mm)
    {
        assert(atomic_read(&mm->mm_users) > 0);
        atomic_set(&mm->mm_users, atomic_read(&mm->mm_users) - 1);
        M.total_mm_users--;
    }
    void mmap_read_lock(struct mm_struct *mm)
    {
        mm->mmap_read_locks++;
        M.active_mmap_read_locks++;
    }
    bool mmap_read_trylock(struct mm_struct *mm)
    {
        mm->mmap_read_locks++;
        M.active_mmap_read_locks++;
        return true;
    }
    void mmap_read_unlock(struct mm_struct *mm)
    {
        assert(mm->mmap_read_locks > 0);
        assert(M.active_mmap_read_locks > 0);
        mm->mmap_read_locks--;
        M.active_mmap_read_locks--;
    }
    void address_space_init_once(struct address_space *mapping) { (void)mapping; }
    pgprot_t vm_get_page_prot(vm_flags_t vm_flags)
    {
        u64 val = 0x1ULL;
        if (vm_flags & VM_WRITE)
            val |= _PAGE_RW;
        return __pgprot(val);
    }
    void vm_flags_set(struct vm_area_struct *vma, vm_flags_t flags) { vma->vm_flags |= flags; }
    void vm_flags_clear(struct vm_area_struct *vma, vm_flags_t flags) { vma->vm_flags &= ~flags; }
    int vm_insert_page(struct vm_area_struct *vma, unsigned long addr, struct page *page)
    {
        (void)vma; (void)addr; (void)page;
        M.vm_insert_page_calls++;
        return M.vm_insert_rc;
    }
    int vm_insert_pages(struct vm_area_struct *vma, unsigned long addr, struct page **pages, unsigned long *num)
    {
        (void)vma; (void)addr; (void)pages;
        M.vm_insert_pages_calls++;
        if (M.vm_insert_rc)
            return M.vm_insert_rc;
        *num = M.vm_insert_pages_leftover;
        return 0;
    }
    void unmap_mapping_range(struct address_space *mapping, loff_t holebegin, loff_t holelen, int even_cows)
    {
        (void)mapping; (void)even_cows;
        M.unmap_range_calls++;
        M.last_unmap_offset = holebegin;
        M.last_unmap_len = (u64)holelen;
    }

    /* ---- Device / sysfs / module notifier ---- */
    int misc_register(struct miscdevice *misc)
    {
        if (M.misc_register_rc)
            return M.misc_register_rc;
        M.misc_registered = true;
        M.captured_fops = misc->fops;
        return 0;
    }
    void misc_deregister(struct miscdevice *misc)
    {
        (void)misc;
        assert(M.misc_registered);
        M.misc_registered = false;
    }
    struct device *device_create(const struct class *cls, struct device *parent,
                                 dev_t devt, void *drvdata, const char *fmt, ...)
    {
        (void)cls; (void)parent; (void)devt; (void)drvdata; (void)fmt;
        if (M.device_create_rc)
            return ERR_PTR(M.device_create_rc);
        static struct device g_chrdev;
        return &g_chrdev;
    }
    void device_unregister(struct device *dev) { (void)dev; }
    void cdev_del(struct cdev *p) { p->added = 0; }
    void unregister_chrdev_region(dev_t from, unsigned int count)
    {
        (void)from; (void)count;
        M.chrdev_registered = false;
    }
    int sysfs_create_link_nowarn(struct kobject *kobj, struct kobject *target, const char *name)
    {
        (void)kobj; (void)target; (void)name;
        if (M.sysfs_link_rc)
            return M.sysfs_link_rc;
        M.sysfs_linked = true;
        return 0;
    }
    void sysfs_remove_link(struct kobject *kobj, const char *name)
    {
        (void)kobj; (void)name;
        assert(M.sysfs_linked);
        M.sysfs_linked = false;
    }
    struct kobject *kset_find_obj(struct kset *kset, const char *name)
    {
        (void)kset;
        if (M.stock_uvm_mod && strcmp(name, "nvidia_uvm") == 0)
            return &M.stock_uvm_mod->mkobj.kobj;
        return NULL;
    }
    void kobject_put(struct kobject *kobj) { (void)kobj; }
    int register_module_notifier(struct notifier_block *nb)
    {
        if (M.register_mod_nb_rc)
            return M.register_mod_nb_rc;
        M.captured_mod_nb = nb;
        return 0;
    }
    int unregister_module_notifier(struct notifier_block *nb)
    {
        assert(M.captured_mod_nb == nb);
        M.captured_mod_nb = NULL;
        return 0;
    }

    /* ---- Procfs & VFS ---- */
    struct proc_dir_entry *proc_mkdir_mode(const char *name, umode_t mode, struct proc_dir_entry *parent)
    {
        (void)mode;
        M.proc_mkdir_calls++;
        if (M.proc_mkdir_fail_at > 0 && M.proc_mkdir_calls == M.proc_mkdir_fail_at)
            return NULL;
        assert(M.proc_count < MOCK_MAX_PROCS);
        struct proc_dir_entry *de = &M.procs[M.proc_count++];
        memset(de, 0, sizeof(*de));
        snprintf(de->name, sizeof(de->name), "%s", name);
        de->parent = parent;
        return de;
    }
    struct proc_dir_entry *proc_symlink(const char *name, struct proc_dir_entry *parent, const char *dest)
    {
        M.proc_symlink_calls++;
        if (M.proc_symlink_fail_at > 0 && M.proc_symlink_calls == M.proc_symlink_fail_at)
            return NULL;
        assert(M.proc_count < MOCK_MAX_PROCS);
        struct proc_dir_entry *de = &M.procs[M.proc_count++];
        memset(de, 0, sizeof(*de));
        snprintf(de->name, sizeof(de->name), "%s", name);
        snprintf(de->target, sizeof(de->target), "%s", dest);
        de->parent = parent;
        return de;
    }
    struct proc_dir_entry *proc_create_single_data(const char *name, umode_t mode,
                                                   struct proc_dir_entry *parent,
                                                   int (*show)(struct seq_file *, void *), void *data)
    {
        (void)mode;
        if (M.proc_create_single_fail)
            return NULL;
        assert(M.proc_count < MOCK_MAX_PROCS);
        struct proc_dir_entry *de = &M.procs[M.proc_count++];
        memset(de, 0, sizeof(*de));
        snprintf(de->name, sizeof(de->name), "%s", name);
        de->parent = parent;
        de->show = show;
        de->data = data;
        return de;
    }
    void proc_remove(struct proc_dir_entry *de)
    {
        if (!de)
            return;
        assert(M.active_mutex_locks == 0);
        assert(M.rmapi_node_locked == 0);
        de->removed = true;
        M.proc_remove_calls++;
    }
    void seq_write(struct seq_file *seq, const void *data, size_t len)
    {
        if (len >= sizeof(seq->buf))
            len = sizeof(seq->buf) - 1;
        memcpy(seq->buf, data, len);
        seq->buf[len] = '\0';
        seq->len = len;
    }

    void rcu_read_lock(void) {}
    void rcu_read_unlock(void) {}
    struct pid *find_pid_ns(int nr, struct pid_namespace *ns)
    {
        (void)ns;
        return nr == 1 ? &M.init_pid_obj : NULL;
    }
    struct task_struct *pid_task(struct pid *pid, enum pid_type type)
    {
        (void)type;
        return pid == &M.init_pid_obj ? &M.init_task_obj : NULL;
    }
    void get_task_struct(struct task_struct *t) { t->refs++; }
    void put_task_struct(struct task_struct *t) { assert(t->refs > 0); t->refs--; }
    void task_lock(struct task_struct *t) { assert(t->locked == 0); t->locked = 1; }
    void task_unlock(struct task_struct *t) { assert(t->locked == 1); t->locked = 0; }
    void get_fs_root(struct fs_struct *fs, struct path *root)
    {
        (void)fs;
        static struct dentry d = { 1 };
        static struct vfsmount v = { 1 };
        root->dentry = &d;
        root->mnt = &v;
    }
    int vfs_path_lookup(struct dentry *dentry, struct vfsmount *mnt,
                        const char *name, unsigned int flags, struct path *path)
    {
        (void)dentry; (void)mnt; (void)name; (void)flags;
        assert(M.active_mutex_locks == 0 && M.rmapi_node_locked == 0);
        if (!M.proc_tree_exists_ret)
            return -ENOENT;
        path->dentry = dentry;
        path->mnt = mnt;
        return 0;
    }
    void path_put(const struct path *path) { (void)path; }

    /* ---- Repo C adapter mocks (rmapi_node, dmabuf_p2p, gpu_owner, hmm_adapter) ---- */
    bool nv_rs_runtime_engines(void) { return M.runtime_engines; }
    bool nv_rs_rmapi_owns_standard_nodes(void) { return M.owns_standard_nodes; }
    u16 nv_rs_device_file_initial_mode(void) { return 0666; }
    struct class *nv_rs_devnode_class(void) { return M.devnode_class_null ? NULL : &M.dev_class; }
    int nv_rs_chrdev_add(struct cdev *cdev, const struct file_operations *fops, dev_t *devno,
                         unsigned int served, unsigned int minors, const char *name)
    {
        (void)served; (void)minors; (void)name;
        if (M.chrdev_add_rc)
            return M.chrdev_add_rc;
        cdev->added = 1;
        *devno = 0x00c30000u;
        M.chrdev_registered = true;
        M.captured_fops = fops;
        return 0;
    }
    struct device *nv_rs_rmapi_gpu_device_get(u32 gpu_id)
    {
        if (gpu_id >= ARRAY_SIZE(M.gpu_dev_map) || !M.gpu_dev_map[gpu_id])
            return NULL;
        M.gpu_dev_map[gpu_id]->refs++;
        M.total_dev_refs++;
        return M.gpu_dev_map[gpu_id];
    }
    void nv_rs_rmapi_gpu_ensure_default_dma(u32 gpu_id)
    {
        assert(gpu_id < ARRAY_SIZE(M.gpu_dev_map) && M.gpu_dev_map[gpu_id]);
        assert(M.gpu_dev_map[gpu_id]->refs > 0);
        M.default_dma_calls++;
    }
    bool nv_rs_dev_has_translating_iommu(struct device *dev) { return dev && dev->translating_iommu; }
    size_t nv_rs_rmapi_detect_caller_lib_version(char *out, size_t out_cap)
    {
        assert(M.rmapi_node_locked == 0);
        size_t len = strlen(M.caller_lib_ver);
        if (len >= out_cap)
            len = out_cap - 1;
        if (len) {
            memcpy(out, M.caller_lib_ver, len);
            out[len] = '\0';
        }
        return len;
    }
    int nv_rs_rmapi_export_dmabuf_object(int rm_fd, u32 h_client, u32 h_memory, u64 offset,
                                         u64 size, bool allow_mmap, u32 *status_out,
                                         struct nv_rs_dmabuf_pending *pending)
    {
        (void)rm_fd; (void)h_client; (void)h_memory; (void)offset; (void)size; (void)allow_mmap;
        *status_out = M.export_dmabuf_status;
        pending->fd = M.export_dmabuf_rc;
        return M.export_dmabuf_rc;
    }
    void nv_rs_dmabuf_publish_fd(struct nv_rs_dmabuf_pending *pending, bool install)
    {
        (void)pending;
        M.dmabuf_publish_calls++;
        M.dmabuf_last_install = install;
    }

    /* ---- Rust UVM / RM callbacks ---- */
    size_t nv_rs_uvm_file_size(void) { return M.file_size; }
    size_t nv_rs_uvm_file_align(void) { return M.file_align; }
    const void *nv_rs_uvm_file_template(void) { return M.file_template; }
    void nv_rs_uvm_set_module_config(u32 bits)
    {
        M.module_config_calls++;
        M.last_module_config_bits = bits;
    }
    int nv_rs_uvm_file_init(void *file, const char *caller_version, size_t len)
    {
        (void)caller_version; (void)len;
        M.file_init_calls++;
        M.file_init_saw_rmapi_locked = (M.rmapi_node_locked == 1);
        M.last_file_init_state = file;
        return M.file_init_rc;
    }
    bool nv_rs_uvm_file_open_module(const void *file) { (void)file; return true; }
    int nv_rs_uvm_file_route_size(const void *file, u32 command, size_t *size)
    {
        (void)file; (void)command;
        *size = M.route_size_val;
        return M.route_size_rc;
    }
    int nv_rs_uvm_file_route_status_offset(const void *file, u32 command, size_t *offset)
    {
        (void)file; (void)command;
        *offset = 0;
        return 0;
    }
    int nv_rs_uvm_file_ioctl(void *file, u32 command, u8 *block, size_t length,
                             bool mm_same, void *mm_other, bool mm_live,
                             struct nv_rs_external_map_diagnostic *diagnostic, bool rm_lock_held)
    {
        (void)file; (void)block; (void)length; (void)diagnostic;
        int idx = M.file_ioctl_calls < 4 ? M.file_ioctl_calls : 3;
        M.file_ioctl_rm_locked[idx] = rm_lock_held;
        assert(rm_lock_held == (M.rmapi_node_locked == 1));
        M.file_ioctl_calls++;
        M.file_ioctl_mm_same = mm_same;
        M.file_ioctl_mm_other = mm_other;
        M.file_ioctl_mm_live = mm_live;
        int rc = M.file_ioctl_rc_seq[idx];
        if (command == 0x30000001u && rc == 0)
            M.file_mm_enabled = M.file_mm_enabled_after_init;
        if (command == 0x4bu && rc == 0)
            M.file_is_mm = M.file_is_mm_after_mm_init;
        return rc;
    }
    int nv_rs_uvm_file_tools_copy(void *file, u32 command, u8 *block, size_t length)
    {
        (void)file; (void)command; (void)block; (void)length;
        assert(M.active_mutex_locks == 0 && M.rmapi_node_locked == 0);
        M.file_tools_copy_calls++;
        return 0;
    }
    u64 nv_rs_uvm_file_semaphore_serial(void *file, u64 addr)
    {
        (void)file; (void)addr;
        return M.file_sema_serial;
    }
    u32 nv_rs_uvm_file_semaphore_release(void *file, u64 addr, u32 payload, u64 serial)
    {
        (void)file; (void)addr; (void)payload;
        M.file_sema_release_calls++;
        M.file_sema_last_serial = serial;
        return M.file_sema_release_rc;
    }
    bool nv_rs_uvm_file_mm_enabled(void *file) { (void)file; return M.file_mm_enabled; }
    bool nv_rs_uvm_file_pageable_access(void *file) { (void)file; return M.file_pageable_access; }
    bool nv_rs_uvm_file_is_mm(void *file) { (void)file; return M.file_is_mm; }
    void nv_rs_uvm_file_mm_shutdown(void *file) { (void)file; M.file_mm_shutdown_calls++; }
    void nv_rs_uvm_file_refuse_pageable(void *file) { (void)file; M.file_refuse_pageable_calls++; }
    int nv_rs_uvm_file_external_object(void *file, u64 va, u64 len, u32 *client, u32 *object, u64 *offset)
    {
        (void)file; (void)va; (void)len;
        *client = M.ext_client;
        *object = M.ext_object;
        *offset = M.ext_offset;
        return M.external_obj_rc;
    }
    int nv_rs_uvm_file_mmap(void *file, void *vma, u64 start, u64 end, u64 offset,
                            bool shared_rw, bool same_mm, u8 *kind_out)
    {
        (void)file; (void)vma; (void)start; (void)end; (void)offset;
        M.file_mmap_last_shared_rw = shared_rw;
        M.file_mmap_last_same_mm = same_mm;
        *kind_out = M.file_mmap_kind;
        return M.file_mmap_rc;
    }
    bool nv_rs_uvm_file_vma_closed(void *file, u64 start, u64 end, bool exiting,
                                   u64 *enclosing_start, u64 *enclosing_end)
    {
        (void)file; (void)start; (void)end;
        M.vma_closed_calls++;
        M.vma_closed_last_exiting = exiting;
        if (enclosing_start)
            *enclosing_start = M.vma_closed_full_start;
        if (enclosing_end)
            *enclosing_end = M.vma_closed_full_end;
        return M.vma_closed_ret;
    }
    int nv_rs_uvm_file_vma_split(void *file, u64 boundary)
    {
        (void)file;
        M.vma_split_calls++;
        M.last_split_boundary = boundary;
        return M.vma_split_rc;
    }
    void nv_rs_uvm_file_vma_unsplit(void *file, u64 boundary)
    {
        (void)file;
        M.vma_unsplit_calls++;
        M.last_unsplit_boundary = boundary;
    }
    int nv_rs_uvm_file_vma_remap_cpu(void *file, void *vma, u64 start, u64 end)
    {
        (void)file; (void)vma; (void)start; (void)end;
        M.vma_remap_calls++;
        return 0;
    }
    void nv_rs_uvm_file_release(void *file) { (void)file; M.file_release_calls++; }
    void nv_rs_uvm_node_cleanup(void) {}
    void nv_rs_uvm_retire_gpu_page_trees(struct device *dev)
    {
        (void)dev;
        M.retire_gpu_page_trees_calls++;
    }
    void nv_rs_uvm_vid_area_lost(u32 gpu_id) { (void)gpu_id; M.vid_area_lost_calls++; }
    void nv_rs_uvm_lost_trees_stopped(u32 gpu_id) { (void)gpu_id; M.lost_trees_stopped_calls++; }
    bool nv_rs_uvm_gpu_has_va_space(u32 gpu_id) { return gpu_id == 1; }
    bool nv_rs_uvm_drain_deferred_frees(void)
    {
        M.drain_deferred_frees_calls++;
        return M.drain_deferred_frees_rc;
    }
    void nv_rs_uvm_queue_backing_reclaim(bool retry)
    {
        (void)retry;
        M.queue_backing_reclaim_calls++;
    }
    u32 nv_rs_uvm_service_r620(bool uvm_held)
    {
        M.r620_calls++;
        M.r620_last_uvm_held = uvm_held;
        M.r620_saw_rmapi_locked = (M.rmapi_node_locked != 0);
        return M.r620_return_raw;
    }
    u32 nv_rs_uvm_service_replayable_faults(bool legacy, u32 *pages_mapped_out,
                                            u32 *replays_out, u32 *cancelled_gpu_id_out,
                                            u64 *cancelled_inst_ptr_out, u64 *cancelled_va_out,
                                            bool *keep_legacy_polling_out)
    {
        *keep_legacy_polling_out = legacy;
        M.replayable_calls++;
        *pages_mapped_out = 1;
        *replays_out = 1;
        if (M.replayable_cancelled_remaining > 0) {
            M.replayable_cancelled_remaining--;
            *cancelled_gpu_id_out = M.replayable_gpu_id;
            *cancelled_inst_ptr_out = M.replayable_inst_ptr;
            *cancelled_va_out = M.replayable_va;
            return 1;
        }
        return 0;
    }
    u32 nv_rs_rmapi_rc_recover_fault(u32 gpu_id, u64 inst_ptr, u32 xid_code,
                                     bool mmu_already_cancelled, u32 *ch_out, u32 *tsg_out,
                                     u32 *diag_out, bool *stale_out, bool *retry_out)
    {
        (void)gpu_id; (void)inst_ptr; (void)xid_code; (void)mmu_already_cancelled;
        M.rc_recover_calls++;
        *ch_out = 7;
        *tsg_out = 2;
        diag_out[0] = 1;
        *stale_out = false;
        *retry_out = M.rc_recover_retry;
        return 1;
    }
    void nv_rs_rmapi_requeue_replayable_cancelled(u32 gpu_id, u64 inst_ptr, u64 page_va)
    {
        (void)gpu_id; (void)inst_ptr; (void)page_va;
        M.requeue_cancelled_calls++;
    }

    /* ---- Rust CPU-DMA ledger mocks ---- */
    bool nv_rs_uvm_dma_find(void *cpu_ptr, u32 gpu_id, u64 *dma_out)
    {
        for (int i = 0; i < MOCK_MAX_DMA_LEDGER; i++) {
            if (M.dma_ledger[i].used && !M.dma_ledger[i].detached &&
                M.dma_ledger[i].cpu_ptr == cpu_ptr && M.dma_ledger[i].gpu_id == gpu_id) {
                *dma_out = M.dma_ledger[i].dma;
                return true;
            }
        }
        return false;
    }
    int nv_rs_uvm_dma_cached_prefix(void *const *cpu_pages, u32 gpu_id, u64 first_dma, u32 count)
    {
        int matched = 0;
        for (u32 i = 0; i < count; i++) {
            u64 d = 0;
            if (!nv_rs_uvm_dma_find(cpu_pages[i], gpu_id, &d) || d != first_dma + (u64)i * PAGE_SIZE)
                break;
            matched++;
        }
        return matched;
    }
    int nv_rs_uvm_dma_insert(void *cpu_ptr, struct page *page, u32 gpu_id,
                             struct device *dev, u64 dma, u64 *existing_dma_out)
    {
        if (M.force_dma_insert_rc != 0) {
            *existing_dma_out = M.force_dma_existing;
            return M.force_dma_insert_rc;
        }
        for (int i = 0; i < MOCK_MAX_DMA_LEDGER; i++) {
            if (!M.dma_ledger[i].used) {
                M.dma_ledger[i].used = true;
                M.dma_ledger[i].detached = false;
                M.dma_ledger[i].cpu_ptr = cpu_ptr;
                M.dma_ledger[i].page = page;
                M.dma_ledger[i].gpu_id = gpu_id;
                M.dma_ledger[i].dev = dev;
                M.dma_ledger[i].dma = dma;
                return 0;
            }
        }
        return -ENOMEM;
    }
    bool nv_rs_uvm_dma_pop_cpu(void *cpu_ptr, struct nv_rs_uvm_cpu_dma_record *out)
    {
        for (int i = 0; i < MOCK_MAX_DMA_LEDGER; i++) {
            if (M.dma_ledger[i].used && !M.dma_ledger[i].detached && M.dma_ledger[i].cpu_ptr == cpu_ptr) {
                out->cpu_ptr = M.dma_ledger[i].cpu_ptr;
                out->page = M.dma_ledger[i].page;
                out->gpu_id = M.dma_ledger[i].gpu_id;
                out->dev = M.dma_ledger[i].dev;
                out->dma = M.dma_ledger[i].dma;
                M.dma_ledger[i].used = false;
                return true;
            }
        }
        return false;
    }
    u32 nv_rs_uvm_dma_detach_dev(struct device *dev)
    {
        u32 cnt = 0;
        for (int i = 0; i < MOCK_MAX_DMA_LEDGER; i++) {
            if (M.dma_ledger[i].used && !M.dma_ledger[i].detached && M.dma_ledger[i].dev == dev) {
                M.dma_ledger[i].detached = true;
                cnt++;
            }
        }
        return cnt;
    }
    u32 nv_rs_uvm_dma_pop_detached_batch(u32 *head, struct nv_rs_uvm_cpu_dma_record *out, u32 capacity)
    {
        u32 n = 0;
        for (int i = 0; i < MOCK_MAX_DMA_LEDGER && n < capacity; i++) {
            if (M.dma_ledger[i].used && M.dma_ledger[i].detached) {
                out[n].cpu_ptr = M.dma_ledger[i].cpu_ptr;
                out[n].page = M.dma_ledger[i].page;
                out[n].gpu_id = M.dma_ledger[i].gpu_id;
                out[n].dev = M.dma_ledger[i].dev;
                out[n].dma = M.dma_ledger[i].dma;
                M.dma_ledger[i].used = false;
                M.dma_ledger[i].detached = false;
                n++;
            }
        }
        *head = (*head > n) ? (*head - n) : 0;
        return n;
    }
    u32 nv_rs_uvm_dma_pop_batch(struct nv_rs_uvm_cpu_dma_record *out, u32 capacity)
    {
        u32 n = 0;
        for (int i = 0; i < MOCK_MAX_DMA_LEDGER && n < capacity; i++) {
            if (M.dma_ledger[i].used) {
                out[n].cpu_ptr = M.dma_ledger[i].cpu_ptr;
                out[n].page = M.dma_ledger[i].page;
                out[n].gpu_id = M.dma_ledger[i].gpu_id;
                out[n].dev = M.dma_ledger[i].dev;
                out[n].dma = M.dma_ledger[i].dma;
                M.dma_ledger[i].used = false;
                n++;
            }
        }
        return n;
    }
    void nv_rs_uvm_dma_release_storage(void) {}

    /* ---- HMM adapter & Rust HMM mocks ---- */
    int nv_rs_hmm_register_mm(struct mm_struct *mm)
    {
        (void)mm;
        assert(M.active_mutex_locks == 1 && M.rmapi_node_locked == 0);
        M.hmm_register_mm_calls++;
        return M.hmm_register_mm_rc;
    }
    int nv_rs_hmm_register_mm_try(struct mm_struct *mm)
    {
        (void)mm;
        assert(M.active_mutex_locks == 1 && M.rmapi_node_locked == 0);
        M.hmm_register_mm_calls++;
        return M.hmm_register_mm_try_rc;
    }
    int nv_rs_hmm_notifier_insert(struct mm_struct *mm, u64 start, u64 length, u64 cookie,
                                  struct nv_rs_hmm_notifier **out)
    {
        (void)mm;
        M.hmm_notifier_insert_calls++;
        M.last_hmm_cookie = cookie;
        if (M.hmm_notifier_insert_rc)
            return M.hmm_notifier_insert_rc;
        struct nv_rs_hmm_notifier *n = kzalloc(sizeof(*n), GFP_KERNEL);
        n->cookie = cookie;
        n->start = start;
        n->length = length;
        n->active = true;
        *out = n;
        return 0;
    }
    void nv_rs_hmm_notifier_settle(struct nv_rs_hmm_notifier *notifier) { (void)notifier; }
    void nv_rs_hmm_notifier_remove(struct nv_rs_hmm_notifier *notifier)
    {
        assert(M.hmm_locked == 0);
        M.hmm_notifier_remove_calls++;
        kfree(notifier);
    }
    int nv_rs_hmm_vma_check(struct mm_struct *mm, u64 addr, u64 *vm_start, u64 *vm_end,
                            bool *writable, bool *io_pfnmap)
    {
        (void)mm; (void)addr;
        *vm_start = M.hmm_vma_start;
        *vm_end = M.hmm_vma_end;
        *writable = M.hmm_vma_writable;
        *io_pfnmap = M.hmm_vma_io_pfnmap;
        return M.hmm_vma_check_rc;
    }
    bool nv_rs_hmm_vma_range_valid(struct mm_struct *mm, u64 start, u64 length)
    {
        (void)mm; (void)start; (void)length;
        return M.hmm_vma_range_valid_ret;
    }
    int nv_rs_hmm_make_resident_cpu(struct mm_struct *mm, u64 start, u64 length)
    {
        (void)mm; (void)start; (void)length;
        M.hmm_make_resident_cpu_calls++;
        return M.hmm_make_resident_cpu_rc;
    }
    int nv_rs_hmm_vma_eligible_range(struct mm_struct *mm, u64 start, u64 length)
    {
        (void)mm; (void)start; (void)length;
        M.hmm_vma_eligible_calls++;
        return M.hmm_vma_eligible_rc;
    }
    int nv_rs_hmm_range_fault(struct nv_rs_hmm_notifier *notifier, u64 start, u64 npages,
                              bool write, u64 *pfns, unsigned long *seq)
    {
        (void)notifier; (void)start; (void)npages; (void)write;
        if (M.hmm_range_fault_rc)
            return M.hmm_range_fault_rc;
        *pfns = M.hmm_fault_pfn;
        *seq = M.hmm_fault_seq;
        return 0;
    }
    bool nv_rs_hmm_read_retry(struct nv_rs_hmm_notifier *notifier, unsigned long seq)
    {
        (void)notifier; (void)seq;
        return M.hmm_read_retry_ret;
    }
    void nv_rs_hmm_lock(void) { assert(M.hmm_locked == 0); M.hmm_locked = 1; }
    void nv_rs_hmm_unlock(void) { assert(M.hmm_locked == 1); M.hmm_locked = 0; }
    bool nv_rs_hmm_pfn_writable(u64 hmm_pfn) { return (hmm_pfn & 1ULL) != 0; }
    void nv_rs_hmm_pfn_get(u64 hmm_pfn) { (void)hmm_pfn; M.hmm_pfn_get_calls++; }
    void nv_rs_hmm_pfn_put(u64 hmm_pfn)
    {
        if (hmm_pfn)
            M.hmm_pfn_put_calls++;
    }
    u64 nv_rs_hmm_dma_map(u32 gpu_id, u64 hmm_pfn, void **dev_out)
    {
        (void)hmm_pfn;
        M.hmm_dma_map_calls++;
        void *dev = (gpu_id < ARRAY_SIZE(M.gpu_dev_map)) ? M.gpu_dev_map[gpu_id] : NULL;
        *dev_out = dev;
        u64 d = M.next_dma_addr;
        M.next_dma_addr += PAGE_SIZE;
        bool stored = false;
        for (size_t i = 0; i < ARRAY_SIZE(M.hmm_maps); i++) {
            if (!M.hmm_maps[i].used) {
                M.hmm_maps[i].used = true;
                M.hmm_maps[i].dev = dev;
                M.hmm_maps[i].dma = d;
                stored = true;
                break;
            }
        }
        assert(stored);
        M.live_hmm_dma_maps++;
        return d;
    }
    void nv_rs_hmm_dma_unmap(void *dev, u64 dma)
    {
        bool found = false;
        for (size_t i = 0; i < ARRAY_SIZE(M.hmm_maps); i++) {
            if (M.hmm_maps[i].used &&
                M.hmm_maps[i].dev == dev &&
                M.hmm_maps[i].dma == dma) {
                M.hmm_maps[i].used = false;
                found = true;
                break;
            }
        }
        assert(found);
        assert(M.live_hmm_dma_maps > 0);
        M.live_hmm_dma_maps--;
        M.hmm_dma_unmap_calls++;
    }
    bool nv_rs_uvm_hmm_clear_pte(const struct nv_rs_hmm_pte_slot *slot, u32 gpu_id)
    {
        (void)slot; (void)gpu_id;
        M.hmm_clear_pte_calls++;
        return M.hmm_clear_pte_ret;
    }
    bool nv_rs_uvm_hmm_tlb_invalidate(u32 gpu_id)
    {
        (void)gpu_id;
        M.hmm_tlb_inv_calls++;
        return M.hmm_tlb_inv_ret;
    }
    bool nv_rs_uvm_hmm_gpu_ending(u32 gpu_id) { (void)gpu_id; return M.hmm_gpu_ending_ret; }
    bool nv_rs_uvm_hmm_gpu_flushable(u32 gpu_id)
    {
        (void)gpu_id;
        if (M.hmm_gpu_flushable_countdown > 0) {
            M.hmm_gpu_flushable_countdown--;
            return M.hmm_gpu_flushable_countdown > 0;
        }
        return M.hmm_gpu_flushable_ret;
    }
    void nv_rs_uvm_hmm_prepare(u32 gpu_id, u64 va_space, u64 address)
    {
        (void)gpu_id; (void)va_space; (void)address;
        assert(M.hmm_locked == 0);
        M.hmm_prepare_calls++;
    }
    bool nv_rs_uvm_hmm_next(void **state, u32 *gpu_id, u64 *va_space, u64 *address,
                            bool *write, bool *migrations)
    {
        if (M.hmm_next_remaining <= 0)
            return false;
        M.hmm_next_remaining--;
        *state = M.hmm_next_state;
        *gpu_id = M.hmm_next_gpu_id;
        *va_space = M.hmm_next_va_space;
        *address = M.hmm_next_addr;
        *write = M.hmm_next_write;
        *migrations = M.hmm_next_migrations;
        return true;
    }
    u32 nv_rs_uvm_hmm_resolved(u32 gpu_id, u64 va_space, u64 address, bool write, u64 dma,
                               bool video, bool writable, bool requeue, struct nv_rs_hmm_pte_slot *slot)
    {
        (void)gpu_id; (void)va_space; (void)address; (void)write; (void)video; (void)writable;
        M.hmm_resolved_calls++;
        M.hmm_resolved_last_requeue = requeue;
        M.hmm_resolved_last_dma = dma;
        if (slot)
            slot->words[0] = dma;
        return M.hmm_resolved_ret;
    }
    void nv_rs_uvm_hmm_requeue_resolving(void) {}
    bool nv_rs_uvm_hmm_pending(void) { return M.hmm_pending_ret; }
    bool nv_rs_rmapi_has_ready_cancelled(void) { return false; }
    bool nv_rs_rmapi_owes_take_backfill(void) { return false; }
    void nv_rs_uvm_hmm_migrated_prepare(void *file, u32 gpu_id, u64 va_space, u64 tree_gen, u64 address)
    {
        (void)file; (void)gpu_id; (void)va_space; (void)tree_gen; (void)address;
    }
    u32 nv_rs_uvm_hmm_migrated_map(void *file, u32 gpu_id, u64 va_space, u64 tree_gen, u64 address, u64 vid,
                                   bool writable, struct nv_rs_hmm_pte_slot *slot)
    {
        (void)file; (void)gpu_id; (void)va_space; (void)tree_gen; (void)address; (void)vid; (void)writable; (void)slot;
        return 0;
    }
    u32 nv_rs_uvm_hmm_migrated_check(void *file, u32 gpu_id, u64 va_space, u64 tree_gen, u64 address)
    {
        (void)file; (void)gpu_id; (void)va_space; (void)tree_gen; (void)address;
        return 0;
    }
    bool nv_rs_uvm_hmm_migrate_target(void *file, u32 *gpu_id, u64 *va_space, u64 *tree_gen)
    {
        (void)file; (void)gpu_id; (void)va_space; (void)tree_gen;
        return false;
    }

    /* HMM H4 devmem/migration stubs */
    int nv_rs_hmm_devmem_get(u32 gpu_id, u64 size, struct nv_rs_hmm_devmem **out)
    {
        (void)gpu_id; (void)size; (void)out;
        return -ENODEV;
    }
    void nv_rs_hmm_devmem_put(struct nv_rs_hmm_devmem *devmem) { (void)devmem; }
    void nv_rs_hmm_devmem_exit(void) {}
    void nv_rs_hmm_devmem_set_dead(struct nv_rs_hmm_devmem *devmem) { devmem->dead = true; }
    bool nv_rs_hmm_devmem_dead(const struct nv_rs_hmm_devmem *devmem) { return devmem->dead; }
    bool nv_rs_hmm_devmem_has_roots(struct nv_rs_hmm_devmem *devmem) { return devmem->has_roots; }
    struct nv_rs_hmm_root *nv_rs_hmm_root_alloc(void) { return NULL; }
    void nv_rs_hmm_root_free(struct nv_rs_hmm_root *root) { (void)root; }
    int nv_rs_hmm_devmem_add_root(struct nv_rs_hmm_devmem *devmem, struct nv_rs_hmm_root *root, u64 offset, u32 handle)
    {
        (void)devmem; (void)root; (void)offset; (void)handle;
        return -EINVAL;
    }
    int nv_rs_hmm_devmem_alloc_page(struct nv_rs_hmm_devmem *devmem, u64 *offset)
    {
        (void)devmem; (void)offset;
        return -ENOMEM;
    }
    void nv_rs_hmm_devmem_free_page(struct nv_rs_hmm_devmem *devmem, u64 offset) { (void)devmem; (void)offset; }
    bool nv_rs_hmm_devmem_take_empty_root(struct nv_rs_hmm_devmem *devmem, u64 *offset, u32 *handle)
    {
        (void)devmem; (void)offset; (void)handle;
        return false;
    }
    bool nv_rs_hmm_must_use_sysmem(struct mm_struct *mm, u64 addr) { (void)mm; (void)addr; return true; }
    struct nv_rs_hmm_migration *nv_rs_hmm_migration_alloc(void) { return NULL; }
    void nv_rs_hmm_migration_free(struct nv_rs_hmm_migration *m) { (void)m; }
    int nv_rs_hmm_migrate_setup(struct nv_rs_hmm_migration *m, const struct nv_rs_hmm_devmem *devmem,
                                struct mm_struct *mm, u64 addr, const void *block)
    {
        (void)m; (void)devmem; (void)mm; (void)addr; (void)block;
        return NV_RS_HMM_MIGRATE_NONE;
    }
    u64 nv_rs_hmm_migrate_src_dma(const struct nv_rs_hmm_migration *m, u32 gpu_id, void **dev_out)
    {
        (void)m; (void)gpu_id; (void)dev_out;
        return 0;
    }
    void nv_rs_hmm_migrate_dst(struct nv_rs_hmm_migration *m, struct nv_rs_hmm_devmem *devmem, u64 offset)
    {
        (void)m; (void)devmem; (void)offset;
    }
    bool nv_rs_hmm_migrate_commit(struct nv_rs_hmm_migration *m) { (void)m; return false; }
    void nv_rs_hmm_migrate_finalize(struct nv_rs_hmm_migration *m) { (void)m; }
    u64 nv_rs_hmm_migrate_same_offset(const struct nv_rs_hmm_migration *m, const struct nv_rs_hmm_devmem *devmem)
    {
        (void)m; (void)devmem;
        return 0;
    }
    u64 nv_rs_hmm_devmem_hmm_pfn(const struct nv_rs_hmm_devmem *devmem, u64 offset)
    {
        (void)devmem; (void)offset;
        return 0;
    }
    void nv_rs_hmm_devmem_set_block(struct nv_rs_hmm_devmem *devmem, u64 offset, void *block)
    {
        (void)devmem; (void)offset; (void)block;
    }
    void nv_rs_hmm_pfn_unlink(u64 hmm_pfn, void *block) { (void)hmm_pfn; (void)block; }
    void nv_rs_hmm_migrate_drop_dst(struct nv_rs_hmm_migration *m) { (void)m; }
    void nv_rs_hmm_migrate_keep(struct nv_rs_hmm_migration *m, u32 gpu_id, void *dev, u64 dma)
    {
        (void)m; (void)gpu_id; (void)dev; (void)dma;
    }
    bool nv_rs_hmm_migrate_reserve_keep(struct nv_rs_hmm_migration *m) { (void)m; return false; }
    void nv_rs_hmm_kept_release(u32 gpu_id) { (void)gpu_id; M.hmm_kept_release_calls++; }
    u32 nv_rs_hmm_devmem_evict(struct nv_rs_hmm_devmem *devmem,
                               bool (*evictable)(void *block, u64 hmm_pfn, void *ctx),
                               void *ctx, bool rm_locked)
    {
        (void)devmem; (void)evictable; (void)ctx; (void)rm_locked;
        return 0;
    }
    u64 nv_rs_uvm_hmm_vram_bytes(u32 gpu_id) { (void)gpu_id; return 0; }
    int nv_rs_uvm_hmm_vram_root_alloc(u32 gpu_id, u64 *offset, u32 *handle)
    {
        (void)gpu_id; (void)offset; (void)handle;
        return -ENOMEM;
    }
    void nv_rs_uvm_hmm_vram_root_free(u32 gpu_id, u32 handle) { (void)gpu_id; (void)handle; }
    bool nv_rs_uvm_hmm_vram_roots_held(u32 gpu_id) { (void)gpu_id; return false; }
    int nv_rs_uvm_hmm_copy(u32 gpu_id, u64 dst, bool dst_video, u64 src, bool src_video, u64 size)
    {
        (void)gpu_id; (void)dst; (void)dst_video; (void)src; (void)src_video; (void)size;
        return -EIO;
    }

    /* Procfs Rust callbacks */
    size_t nv_rs_uvm_procfs_format_info(u32 id_value, const u8 *uuid, u64 retained_count,
                                        int closest_cpu_numa_node, char *out, size_t cap)
    {
        (void)uuid;
        int n = snprintf(out, cap, "id=%u retained=%llu numa=%d\n",
                         id_value, (unsigned long long)retained_count, closest_cpu_numa_node);
        return n > 0 ? (size_t)n : 0;
    }
    void nv_rs_uvm_procfs_publish_pending(u32 from)
    {
        M.proc_publish_pending_calls++;
        M.proc_publish_pending_from = from;
    }
    void nv_rs_uvm_procfs_unpublish_all(void) { M.proc_unpublish_all_calls++; }
    """
)

TEST_HARNESS_C = textwrap.dedent(
    r"""
    #include "mock_state.h"
    #include "hmm_adapter.h"
    #include "uvm_node.h"

    /* Exported functions from uvm_node.c not declared in uvm_node.h */
    extern bool nv_rs_uvm_trylock(void);
    extern void nv_rs_uvm_unlock(void);
    extern bool nv_rs_uvm_drain_deferred_work(void);
    extern void nv_rs_uvm_r620_fault_lock(void);
    extern void nv_rs_uvm_r620_fault_unlock(void);
    extern void *nv_rs_uvm_dev_get(u32 gpu_id);
    extern void nv_rs_uvm_dev_put(void *dev_ptr);
    extern int nv_rs_uvm_alloc_pt_page_for_dev(void *dev_ptr, u64 *dma_out, void **cpu_out, bool *coherent_out);
    extern void nv_rs_uvm_free_pt_page_for_dev(void *dev_ptr, void *cpu_ptr, u64 dma_addr, bool coherent);
    extern void nv_rs_uvm_sync_pt_block_for_cpu(void *dev_ptr, u64 dma_addr, bool coherent,
                                                u32 table_bytes, u32 offset, u32 bytes);
    extern int nv_rs_uvm_alloc_pt_block_for_dev(void *dev_ptr, u32 bytes, u64 *dma_out,
                                                void **cpu_out, bool *coherent_out);
    extern void nv_rs_uvm_free_pt_block_for_dev(void *dev_ptr, u32 bytes, void *cpu_ptr,
                                                u64 dma_addr, bool coherent);
    extern bool nv_rs_uvm_write64_block_for_dev(void *dev_ptr, void *cpu_ptr, u64 dma_addr,
                                                bool coherent, u32 table_bytes, u32 offset, u64 val);
    extern bool nv_rs_uvm_write64_batch_block_for_dev(void *dev_ptr, void *cpu_ptr, u64 dma_addr,
                                                      bool coherent, u32 table_bytes,
                                                      u32 first_offset, const u64 *vals, u32 count);
    extern bool nv_rs_uvm_zero64_batch_block_for_dev(void *dev_ptr, void *cpu_ptr, u64 dma_addr,
                                                     bool coherent, u32 table_bytes,
                                                     u32 first_offset, u32 count);
    extern int nv_rs_uvm_alloc_pt_page(u64 *phys_out, void **cpu_out);
    extern void nv_rs_uvm_free_pt_page(void *cpu_ptr);
    extern int nv_rs_uvm_alloc_fault_ring(u32 gpu_id, u32 entries, u64 *dma_out, void **cpu_out, void **dev_out);
    extern void nv_rs_uvm_free_fault_ring(void *dev_ptr, void *cpu_ptr, u64 dma_addr, u32 entries);
    extern u64 nv_rs_uvm_cpu_to_phys(void *cpu_ptr);
    extern u64 nv_rs_uvm_cpu_to_dma(u32 gpu_id, void *cpu_ptr);
    extern int nv_rs_uvm_cached_dma_prefix(u32 gpu_id, void *const *cpu_pages, u64 first_dma, u32 count);
    extern void nv_rs_uvm_fault_poll_start(void);
    extern void nv_rs_uvm_fault_poll_stop(void);
    extern void nv_rs_uvm_fault_poll_r620(bool on);
    extern bool nv_rs_uvm_write64_for_dev(void *dev_ptr, void *cpu_ptr, u64 dma_addr,
                                          bool coherent, u32 offset, u64 val);
    extern void nv_rs_uvm_sync_pt_for_cpu(void *dev_ptr, u64 dma_addr, bool coherent,
                                          u32 offset, u32 bytes);
    extern bool nv_rs_uvm_write64_batch_for_dev(void *dev_ptr, void *cpu_ptr, u64 dma_addr,
                                                bool coherent, u32 first_offset,
                                                const u64 *vals, u32 count);
    extern bool nv_rs_uvm_zero64_batch_for_dev(void *dev_ptr, void *cpu_ptr, u64 dma_addr,
                                               bool coherent, u32 first_offset, u32 count);
    extern void nv_rs_uvm_write32(void *cpu_ptr, u32 offset, u32 val);
    extern int nv_rs_uvm_insert_page(void *vma_ptr, u64 addr, void *cpu_ptr);
    extern int nv_rs_uvm_alloc_insert_pages(void *vma_ptr, u64 addr, void **cpu_out, u32 count);
    extern void *nv_rs_uvm_kvzalloc(size_t size);
    extern void nv_rs_uvm_kvfree(void *ptr);
    extern void nv_rs_uvm_tools_lock(void);
    extern void nv_rs_uvm_tools_unlock(void);
    extern size_t nv_rs_uvm_copy_to_user(u64 user, const void *src, size_t len);
    extern size_t nv_rs_uvm_copy_from_user(void *dst, u64 user, size_t len);
    extern bool nv_rs_uvm_pt_location_vid(void);

    struct nv_rs_uvm_procfs_names {
        char parent_dir[48];
        char gpu_dir[16];
        char id_link[16];
        char instance_link[48];
        char link_target[64];
    };
    extern int nv_rs_uvm_procfs_add_gpu(u32 slot, u32 id_value, u32 gpu_id, const u8 *uuid, u64 retained,
                                        const struct nv_rs_uvm_procfs_names *names);
    extern void nv_rs_uvm_procfs_set_retained(u32 slot, u64 count);
    extern void nv_rs_uvm_procfs_remove_gpu(u32 slot);

    /* Module param accessors generated by mock module_param macros */
    extern bool *mock_param_uvm_hmm_migration(void);
    extern char **mock_param_uvm_page_table_location(void);
    extern bool *mock_param_uvm_sysfs_compat(void);
    extern int *mock_param_uvm_enable_va_space_mm(void);
    extern bool *mock_param_uvm_disable_hmm(void);

    /* Mirror of nv_rs_uvm_export_dmabuf_params in uvm_node.c */
    struct test_export_dmabuf_params {
        u64 va;
        u64 size;
        u32 flags;
        s32 fd;
        u32 status;
        s32 rm_fd;
    };

    static void init_dummy_inode(struct inode *ino, struct address_space *as,
                                 struct address_space_operations *aops)
    {
        memset(ino, 0, sizeof(*ino));
        memset(as, 0, sizeof(*as));
        memset(aops, 0, sizeof(*aops));
        as->a_ops = aops;
        ino->i_mapping = as;
    }

    static void test_fault_poll_and_worker(void)
    {
        mock_reset();
        assert(nv_rs_uvm_node_init() == 0);
        assert(M.chrdev_registered && M.sysfs_linked);
        assert(M.last_module_config_bits == 0x7u); /* MMU_NOTIFIERS | CONFIG_HMM | ENABLE_VA_SPACE_MM */

        /* R620 refcounting: two registrations keep active until both drop */
        nv_rs_uvm_fault_poll_r620(true);
        assert(M.queue_delayed_calls == 1);
        assert(M.last_delayed_work != NULL);
        nv_rs_uvm_fault_poll_r620(true);
        assert(M.queue_delayed_calls == 2);
        nv_rs_uvm_fault_poll_r620(false);
        assert(M.cancel_delayed_calls == 0);

        /* Legacy start + stop while R620 is active: does NOT cancel worker */
        nv_rs_uvm_fault_poll_start();
        nv_rs_uvm_fault_poll_stop();
        assert(M.cancel_delayed_calls == 0);

        /* Worker tick with R620 only: runs R620 pass without RM lock and requeues */
        M.r620_return_raw = 3;
        int q_before = M.queue_delayed_calls;
        M.last_delayed_work->work.func(&M.last_delayed_work->work);
        assert(M.r620_calls == 1);
        assert(M.r620_last_uvm_held == true);
        assert(M.r620_saw_rmapi_locked == false);
        assert(M.queue_delayed_calls == q_before + 1);

        /* R620 abandon drops last reference WITHOUT calling cancel_delayed_work_sync */
        nv_rs_uvm_fault_poll_r620_abandon();
        assert(M.cancel_delayed_calls == 0);
        /* Worker tick sees active==0 and returns immediately without requeue */
        q_before = M.queue_delayed_calls;
        M.last_delayed_work->work.func(&M.last_delayed_work->work);
        assert(M.r620_calls == 1);
        assert(M.queue_delayed_calls == q_before);

        /* Legacy worker 16-pass cap for cancelled faults */
        nv_rs_uvm_fault_poll_start();
        M.replayable_calls = 0;
        M.rc_recover_calls = 0;
        M.replayable_cancelled_remaining = 20;
        M.replayable_gpu_id = 0x00010203u;
        M.replayable_inst_ptr = 0xdeadbeef000ULL;
        M.replayable_va = 0x7f001000ULL;
        M.rc_recover_retry = false;
        M.last_delayed_work->work.func(&M.last_delayed_work->work);
        assert(M.replayable_calls == 16);
        assert(M.rc_recover_calls == 16);
        assert(M.requeue_cancelled_calls == 0);

        /* Retry breaks out after 1 pass and requeues cancelled fault */
        M.replayable_calls = 0;
        M.rc_recover_calls = 0;
        M.replayable_cancelled_remaining = 5;
        M.rc_recover_retry = true;
        M.last_delayed_work->work.func(&M.last_delayed_work->work);
        assert(M.replayable_calls == 1);
        assert(M.rc_recover_calls == 1);
        assert(M.requeue_cancelled_calls == 1);

        /* Unattributable cancelled fault (inst_ptr == 0, gpu_id != 0) skips rc_recover */
        M.replayable_calls = 0;
        M.rc_recover_calls = 0;
        M.replayable_cancelled_remaining = 2;
        M.replayable_inst_ptr = 0;
        M.rc_recover_retry = false;
        M.last_delayed_work->work.func(&M.last_delayed_work->work);
        assert(M.replayable_calls == 3); /* 2 cancelled + 1 clean drain */
        assert(M.rc_recover_calls == 0);

        /* Deferred drain work schedules backing reclaim when pending */
        M.drain_deferred_frees_rc = true;
        nv_rs_uvm_schedule_deferred_drain();
        assert(M.schedule_work_calls == 1);
        struct work_struct *drain_work = M.last_queued_work;
        assert(drain_work != NULL && drain_work->pending);
        drain_work->pending = false;
        drain_work->func(drain_work);
        assert(M.drain_deferred_frees_calls == 1);
        assert(M.queue_backing_reclaim_calls == 1);

        /* Re-arm drain work before exit so teardown must cancel that exact work item */
        nv_rs_uvm_schedule_deferred_drain();
        assert(drain_work->pending);

        /* R620 fault lock/unlock balance */
        nv_rs_uvm_r620_fault_lock();
        nv_rs_uvm_r620_fault_unlock();

        /* Shutdown on node exit stops worker, cancels drain work, and prevents subsequent start/r620 */
        M.last_cancelled_work = NULL;
        nv_rs_uvm_node_exit();
        assert(M.last_cancelled_work == drain_work && !drain_work->pending);
        q_before = M.queue_delayed_calls;
        int c_before = M.cancel_delayed_calls;
        nv_rs_uvm_fault_poll_start();
        nv_rs_uvm_fault_poll_r620(true);
        assert(M.queue_delayed_calls == q_before);
        assert(M.cancel_delayed_calls == c_before + 1);

        mock_assert_clean_locks();
        mock_assert_clean_refs();
    }

    /* Tables larger than a page (Maxwell): the same direction and the same syncs over their whole size. */
    static void test_pt_blocks_dma(void)
    {
        const u32 bytes = 256 * 1024;
        const u32 last = bytes - sizeof(u64);
        struct device dev;
        u64 dma = 0, batch[2] = { 0xaaaULL, 0xbbbULL };
        void *cpu = NULL;
        bool coherent = true;

        mock_reset();
        memset(&dev, 0, sizeof(dev));
        dev.dma_mask = DMA_BIT_MASK(40);
        dev.is_pci = true;

        assert(nv_rs_uvm_alloc_pt_block_for_dev(&dev, bytes, &dma, &cpu, &coherent) == 0);
        assert(!coherent && cpu != NULL && M.dma_map_calls == 1);
        assert(M.dma_last_map_dir == DMA_BIDIRECTIONAL);
        /* All of it is allocated and mapped, not its first page */
        assert(virt_to_page(cpu)->order == get_order(bytes));
        assert(M.stream_maps[0].used && M.stream_maps[0].addr == dma && M.stream_maps[0].size == bytes);

        /* Past the first 4 KiB, up to the last entry */
        assert(nv_rs_uvm_write64_block_for_dev(&dev, cpu, dma, false, bytes, last, 0x1122ULL));
        assert(*(u64 *)((u8 *)cpu + last) == 0x1122ULL);
        assert(M.dma_sync_cpu_calls == 1 && M.dma_sync_dev_calls == 1);
        assert(M.dma_sync_cpu_last_addr == dma + last && M.dma_sync_cpu_last_size == sizeof(u64) &&
               M.dma_sync_cpu_last_dir == DMA_BIDIRECTIONAL);
        assert(M.dma_sync_dev_last_addr == dma + last && M.dma_sync_dev_last_size == sizeof(u64) &&
               M.dma_sync_dev_last_dir == DMA_BIDIRECTIONAL);

        /* A batch across a 4 KiB boundary */
        assert(nv_rs_uvm_write64_batch_block_for_dev(&dev, cpu, dma, false, bytes, PAGE_SIZE - 8, batch, 2));
        assert(*(u64 *)((u8 *)cpu + PAGE_SIZE) == 0xbbbULL);
        assert(M.dma_sync_cpu_calls == 2 && M.dma_sync_dev_calls == 2);
        assert(M.dma_sync_cpu_last_addr == dma + PAGE_SIZE - 8 && M.dma_sync_cpu_last_size == 16);
        assert(M.dma_sync_dev_last_addr == dma + PAGE_SIZE - 8 && M.dma_sync_dev_last_size == 16);
        M.dma_sync_cpu_last_size = M.dma_sync_dev_last_size = 0;
        M.dma_sync_cpu_last_addr = M.dma_sync_dev_last_addr = 0;
        assert(nv_rs_uvm_zero64_batch_block_for_dev(&dev, cpu, dma, false, bytes, PAGE_SIZE - 8, 2));
        assert(*(u64 *)((u8 *)cpu + PAGE_SIZE) == 0);
        assert(M.dma_sync_cpu_calls == 3 && M.dma_sync_dev_calls == 3);
        assert(M.dma_sync_cpu_last_addr == dma + PAGE_SIZE - 8 && M.dma_sync_cpu_last_size == 16);
        assert(M.dma_sync_dev_last_addr == dma + PAGE_SIZE - 8 && M.dma_sync_dev_last_size == 16);

        /* No table, past the end, or misaligned: nothing is stored or synced, and the caller is told */
        assert(!nv_rs_uvm_write64_block_for_dev(&dev, NULL, dma, false, bytes, 0, 1));
        assert(!nv_rs_uvm_write64_block_for_dev(&dev, cpu, dma, false, bytes, bytes, 1));
        assert(!nv_rs_uvm_write64_block_for_dev(&dev, cpu, dma, false, bytes, 4, 1));
        assert(!nv_rs_uvm_write64_block_for_dev(&dev, cpu, dma, false, 4, 0, 1));
        assert(!nv_rs_uvm_write64_batch_block_for_dev(&dev, NULL, dma, false, bytes, 0, batch, 2));
        assert(!nv_rs_uvm_write64_batch_block_for_dev(&dev, cpu, dma, false, bytes, 0, NULL, 2));
        assert(!nv_rs_uvm_write64_batch_block_for_dev(&dev, cpu, dma, false, bytes, last, batch, 2));
        assert(!nv_rs_uvm_zero64_batch_block_for_dev(&dev, NULL, dma, false, bytes, 0, 2));
        assert(!nv_rs_uvm_zero64_batch_block_for_dev(&dev, cpu, dma, false, bytes, last, 2));
        assert(!nv_rs_uvm_zero64_batch_block_for_dev(&dev, cpu, dma, false, bytes, 4, 1));
        assert(*(u64 *)cpu == 0 && *(u64 *)((u8 *)cpu + last) == 0x1122ULL);
        assert(M.dma_sync_cpu_calls == 3 && M.dma_sync_dev_calls == 3);

        /* Before the CPU reads what a GPU wrote: past the first 4 KiB, up to the last entry, and not past the end */
        M.dma_sync_cpu_last_dir = -1;
        nv_rs_uvm_sync_pt_block_for_cpu(&dev, dma, false, bytes, PAGE_SIZE, 2 * PAGE_SIZE);
        assert(M.dma_sync_cpu_calls == 4 && M.dma_sync_cpu_last_dev == &dev);
        assert(M.dma_sync_cpu_last_addr == dma + PAGE_SIZE && M.dma_sync_cpu_last_size == 2 * PAGE_SIZE &&
               M.dma_sync_cpu_last_dir == DMA_BIDIRECTIONAL);
        nv_rs_uvm_sync_pt_block_for_cpu(&dev, dma, false, bytes, last, sizeof(u64));
        assert(M.dma_sync_cpu_calls == 5);
        assert(M.dma_sync_cpu_last_addr == dma + last && M.dma_sync_cpu_last_size == sizeof(u64));
        nv_rs_uvm_sync_pt_block_for_cpu(&dev, dma, false, bytes, last, 2 * sizeof(u64));
        nv_rs_uvm_sync_pt_block_for_cpu(&dev, dma, false, bytes, bytes, sizeof(u64));
        nv_rs_uvm_sync_pt_block_for_cpu(&dev, dma, true, bytes, PAGE_SIZE, sizeof(u64));
        nv_rs_uvm_sync_pt_block_for_cpu(NULL, dma, false, bytes, PAGE_SIZE, sizeof(u64));
        assert(M.dma_sync_cpu_calls == 5 && M.dma_sync_dev_calls == 3);

        nv_rs_uvm_free_pt_block_for_dev(&dev, bytes, cpu, dma, false);
        assert(M.dma_unmap_calls == 1 && M.dma_last_unmap_dir == DMA_BIDIRECTIONAL);

        /* The address the mapping returns is checked, not the physical one: a block that ends at the device's limit
         * stays, one that runs past it is unmapped whole and a coherent block takes its place */
        const u64 limits[2][2] = { { DMA_BIT_MASK(40), 0 }, { DMA_BIT_MASK(47), DMA_BIT_MASK(40) } };
        for (u32 i = 0; i < 2; i++) {
            for (u32 size = PAGE_SIZE; size <= bytes; size = size == PAGE_SIZE ? bytes : 2 * bytes) {
                int unmaps = M.dma_unmap_calls, coherents = M.dma_coherent_allocs;

                dev.dma_mask = limits[i][0];
                dev.bus_dma_limit = limits[i][1];
                M.next_dma_addr = (1ULL << 40) - size;
                assert(nv_rs_uvm_alloc_pt_block_for_dev(&dev, size, &dma, &cpu, &coherent) == 0);
                assert(!coherent && dma == (1ULL << 40) - size);
                nv_rs_uvm_free_pt_block_for_dev(&dev, size, cpu, dma, false);
                assert(M.dma_unmap_calls == unmaps + 1 && M.dma_coherent_allocs == coherents);

                M.next_dma_addr = (1ULL << 40) - size + PAGE_SIZE;
                assert(nv_rs_uvm_alloc_pt_block_for_dev(&dev, size, &dma, &cpu, &coherent) == 0);
                assert(coherent && M.dma_coherent_allocs == coherents + 1);
                assert(M.dma_unmap_calls == unmaps + 2 && M.live_dma_maps == 0);
                nv_rs_uvm_free_pt_block_for_dev(&dev, size, cpu, dma, true);
            }
        }
        dev.dma_mask = DMA_BIT_MASK(40);
        dev.bus_dma_limit = 0;
        M.dma_coherent_allocs = M.dma_coherent_frees = 0;

        /* Bounced: one coherent block; and without a device: plain pages */
        dev.swiotlb_force = true;
        assert(nv_rs_uvm_alloc_pt_block_for_dev(&dev, bytes, &dma, &cpu, &coherent) == 0);
        assert(coherent && M.dma_coherent_allocs == 1);
        nv_rs_uvm_write64_block_for_dev(&dev, cpu, dma, true, bytes, last, 1);
        assert(M.dma_sync_cpu_calls == 5 && M.dma_sync_dev_calls == 3);
        nv_rs_uvm_free_pt_block_for_dev(&dev, bytes, cpu, dma, true);
        assert(M.dma_coherent_frees == 1);
        assert(nv_rs_uvm_alloc_pt_block_for_dev(NULL, bytes, &dma, &cpu, &coherent) == 0);
        assert(!coherent && cpu != NULL && virt_to_page(cpu)->order == get_order(bytes));
        nv_rs_uvm_free_pt_block_for_dev(NULL, bytes, cpu, dma, false);
        mock_assert_clean_refs();
    }

    static void test_pt_pages_dma_and_fault_ring(void)
    {
        mock_reset();
        struct device dev;
        memset(&dev, 0, sizeof(dev));
        dev.dma_mask = DMA_BIT_MASK(40);
        dev.is_pci = true;
        M.gpu_dev_map[1] = &dev;

        /* Direct DMA checks: mask, bus_dma_limit, swiotlb_force_bounce */
        assert(nv_rs_uvm_dma_maps_directly(&dev, 0x10000000ULL));
        dev.bus_dma_limit = 0x10000fffULL;
        assert(nv_rs_uvm_dma_maps_directly(&dev, 0x10000000ULL));
        assert(!nv_rs_uvm_dma_maps_directly(&dev, 0x10001000ULL));
        dev.bus_dma_limit = 0;
        dev.swiotlb_force = true;
        assert(!nv_rs_uvm_dma_maps_directly(&dev, 0x10000000ULL));
        dev.swiotlb_force = false;

        /* Invalid args */
        u64 dma = 0;
        void *cpu = NULL;
        bool coherent = true;
        assert(nv_rs_uvm_alloc_pt_page_for_dev(&dev, NULL, &cpu, &coherent) == -EINVAL);
        assert(nv_rs_uvm_alloc_pt_page(NULL, &cpu) == -EINVAL);

        /* Widened >32-bit mask -> streaming DMA path (bidirectional for GPU CE writes) */
        assert(nv_rs_uvm_alloc_pt_page_for_dev(&dev, &dma, &cpu, &coherent) == 0);
        assert(!coherent && cpu != NULL && dma >= 0x100000000ULL);
        assert(M.dma_map_calls == 1 && M.dma_coherent_allocs == 0);
        assert(M.dma_last_map_dir == DMA_BIDIRECTIONAL);

        /* Streaming write64 / write64_batch / zero64_batch sync & verify backing memory */
        nv_rs_uvm_write64_for_dev(&dev, cpu, dma, false, 16, 0x1122334455667788ULL);
        assert(*(u64 *)((u8 *)cpu + 16) == 0x1122334455667788ULL);
        assert(M.dma_sync_cpu_calls == 1 && M.dma_sync_dev_calls == 1);
        assert(M.dma_sync_cpu_last_dev == &dev && M.dma_sync_cpu_last_addr == dma + 16 &&
               M.dma_sync_cpu_last_size == sizeof(u64) && M.dma_sync_cpu_last_dir == DMA_BIDIRECTIONAL);
        assert(M.dma_sync_dev_last_dev == &dev && M.dma_sync_dev_last_addr == dma + 16 &&
               M.dma_sync_dev_last_size == sizeof(u64) && M.dma_sync_dev_last_dir == DMA_BIDIRECTIONAL);

        u64 batch[3] = { 0xaaaULL, 0xbbbULL, 0xcccULL };
        M.dma_sync_cpu_last_dir = -1;
        M.dma_sync_dev_last_dir = -1;
        nv_rs_uvm_write64_batch_for_dev(&dev, cpu, dma, false, 64, batch, 3);
        assert(((u64 *)((u8 *)cpu + 64))[0] == 0xaaaULL);
        assert(((u64 *)((u8 *)cpu + 64))[2] == 0xcccULL);
        assert(M.dma_sync_cpu_calls == 2 && M.dma_sync_dev_calls == 2);
        assert(M.dma_sync_cpu_last_dev == &dev && M.dma_sync_cpu_last_addr == dma + 64 &&
               M.dma_sync_cpu_last_size == 3 * sizeof(u64) && M.dma_sync_cpu_last_dir == DMA_BIDIRECTIONAL);
        assert(M.dma_sync_dev_last_dev == &dev && M.dma_sync_dev_last_addr == dma + 64 &&
               M.dma_sync_dev_last_size == 3 * sizeof(u64) && M.dma_sync_dev_last_dir == DMA_BIDIRECTIONAL);

        /* Unaligned / OOB / NULL vals are refused without syncing */
        assert(!nv_rs_uvm_write64_batch_for_dev(&dev, cpu, dma, false, 68, batch, 1));
        assert(!nv_rs_uvm_write64_batch_for_dev(&dev, cpu, dma, false, 0, NULL, 1));
        assert(!nv_rs_uvm_write64_for_dev(&dev, cpu, dma, false, PAGE_SIZE, 1));
        assert(M.dma_sync_cpu_calls == 2 && M.dma_sync_dev_calls == 2);

        M.dma_sync_cpu_last_dir = -1;
        M.dma_sync_dev_last_dir = -1;
        nv_rs_uvm_zero64_batch_for_dev(&dev, cpu, dma, false, 64, 3);
        assert(((u64 *)((u8 *)cpu + 64))[0] == 0 && ((u64 *)((u8 *)cpu + 64))[2] == 0);
        assert(M.dma_sync_cpu_calls == 3 && M.dma_sync_dev_calls == 3);
        assert(M.dma_sync_cpu_last_dev == &dev && M.dma_sync_cpu_last_addr == dma + 64 &&
               M.dma_sync_cpu_last_size == 3 * sizeof(u64) && M.dma_sync_cpu_last_dir == DMA_BIDIRECTIONAL);
        assert(M.dma_sync_dev_last_dev == &dev && M.dma_sync_dev_last_addr == dma + 64 &&
               M.dma_sync_dev_last_size == 3 * sizeof(u64) && M.dma_sync_dev_last_dir == DMA_BIDIRECTIONAL);

        /* Explicit CPU sync for GPU-written page-table slices */
        M.dma_sync_cpu_last_dir = -1;
        nv_rs_uvm_sync_pt_for_cpu(&dev, dma, false, 32, 16);
        assert(M.dma_sync_cpu_calls == 4 && M.dma_sync_dev_calls == 3);
        assert(M.dma_sync_cpu_last_dev == &dev && M.dma_sync_cpu_last_addr == dma + 32 &&
               M.dma_sync_cpu_last_size == 16 && M.dma_sync_cpu_last_dir == DMA_BIDIRECTIONAL);

        M.dma_sync_cpu_last_dir = -1;
        nv_rs_uvm_sync_pt_for_cpu(&dev, dma, false, 0, PAGE_SIZE);
        assert(M.dma_sync_cpu_calls == 5 && M.dma_sync_dev_calls == 3);
        assert(M.dma_sync_cpu_last_addr == dma && M.dma_sync_cpu_last_size == PAGE_SIZE &&
               M.dma_sync_cpu_last_dir == DMA_BIDIRECTIONAL);

        M.dma_sync_cpu_last_dir = -1;
        nv_rs_uvm_sync_pt_for_cpu(&dev, dma, false, PAGE_SIZE - 16, 16);
        assert(M.dma_sync_cpu_calls == 6 && M.dma_sync_dev_calls == 3);
        assert(M.dma_sync_cpu_last_addr == dma + PAGE_SIZE - 16 && M.dma_sync_cpu_last_size == 16 &&
               M.dma_sync_cpu_last_dir == DMA_BIDIRECTIONAL);

        /* Invalid / empty sync ranges are ignored without calling dma_sync_single_for_cpu */
        nv_rs_uvm_sync_pt_for_cpu(NULL, dma, false, 0, 16);
        nv_rs_uvm_sync_pt_for_cpu(&dev, dma, false, 0, 0);
        nv_rs_uvm_sync_pt_for_cpu(&dev, dma, false, PAGE_SIZE, 1);
        nv_rs_uvm_sync_pt_for_cpu(&dev, dma, false, PAGE_SIZE + 8, 8);
        nv_rs_uvm_sync_pt_for_cpu(&dev, dma, false, PAGE_SIZE - 8, 16);
        nv_rs_uvm_sync_pt_for_cpu(&dev, dma, false, 16, UINT32_MAX);
        assert(M.dma_sync_cpu_calls == 6 && M.dma_sync_dev_calls == 3);

        nv_rs_uvm_write32(cpu, 0, 0x12345678u);
        assert(*(u32 *)cpu == 0x12345678u);
        M.dma_last_unmap_dir = -1;
        nv_rs_uvm_free_pt_page_for_dev(&dev, cpu, dma, false);
        assert(M.dma_unmap_calls == 1 && M.dma_last_unmap_dir == DMA_BIDIRECTIONAL);

        /* Coherent fallback when swiotlb_force=true or dma_mapping_error or 32-bit mask */
        dev.swiotlb_force = true;
        assert(nv_rs_uvm_alloc_pt_page_for_dev(&dev, &dma, &cpu, &coherent) == 0);
        assert(coherent && M.dma_coherent_allocs == 1);
        nv_rs_uvm_write64_for_dev(&dev, cpu, dma, true, 0, 0xfeedULL);
        assert(*(u64 *)cpu == 0xfeedULL);
        nv_rs_uvm_sync_pt_for_cpu(&dev, dma, true, 0, PAGE_SIZE);
        assert(M.dma_sync_cpu_calls == 6); /* coherent skips streaming sync */
        nv_rs_uvm_free_pt_page_for_dev(&dev, cpu, dma, true);
        assert(M.dma_coherent_frees == 1);
        dev.swiotlb_force = false;

        M.fail_dma_map = true;
        assert(nv_rs_uvm_alloc_pt_page_for_dev(&dev, &dma, &cpu, &coherent) == 0);
        assert(coherent && M.dma_coherent_allocs == 2);
        nv_rs_uvm_free_pt_page_for_dev(&dev, cpu, dma, true);
        M.fail_dma_map = false;

        /* dev == NULL fallback */
        assert(nv_rs_uvm_alloc_pt_page_for_dev(NULL, &dma, &cpu, &coherent) == 0);
        assert(!coherent && dma == nv_rs_uvm_cpu_to_phys(cpu));
        nv_rs_uvm_free_pt_page_for_dev(NULL, cpu, dma, false);

        /* Fault ring alloc/free: invalid, dev coherent, dev OOM, and dev==NULL */
        void *rdev = NULL;
        assert(nv_rs_uvm_alloc_fault_ring(1, 0, &dma, &cpu, &rdev) == -EINVAL);
        M.fail_dma_coherent = true;
        assert(nv_rs_uvm_alloc_fault_ring(1, 128, &dma, &cpu, &rdev) == -ENOMEM);
        assert(dev.refs == 0);
        M.fail_dma_coherent = false;

        assert(nv_rs_uvm_alloc_fault_ring(1, 128, &dma, &cpu, &rdev) == 0);
        assert(rdev == &dev && dev.refs == 1 && M.default_dma_calls == 2);
        nv_rs_uvm_free_fault_ring(rdev, cpu, dma, 128);
        assert(dev.refs == 0);

        /* Fault ring with no device (gpu_id=2) */
        assert(nv_rs_uvm_alloc_fault_ring(2, 256, &dma, &cpu, &rdev) == 0);
        assert(rdev == NULL && cpu != NULL);
        nv_rs_uvm_free_fault_ring(NULL, cpu, dma, 256);

        /* CPU-to-DMA caching, race handling, cached_dma_prefix, free_pt_page unmap, and >16-entry retire */
        u64 phys = 0;
        void *p0 = NULL;
        assert(nv_rs_uvm_alloc_pt_page(&phys, &p0) == 0);
        int checks_before = M.default_dma_calls;
        assert(nv_rs_uvm_cpu_to_dma(2, p0) == phys);
        assert(M.default_dma_calls == checks_before);
        u64 d0 = nv_rs_uvm_cpu_to_dma(1, p0);
        assert(d0 != 0 && dev.refs == 1);
        assert(M.default_dma_calls == checks_before + 1);
        int maps_before = M.dma_map_calls;
        assert(nv_rs_uvm_cpu_to_dma(1, p0) == d0);
        assert(M.dma_map_calls == maps_before); /* cache hit */
        assert(M.default_dma_calls == checks_before + 1);

        /* Race rc==1 returns existing and unmaps duplicate */
        void *p1 = NULL;
        assert(nv_rs_uvm_alloc_pt_page(&phys, &p1) == 0);
        M.force_dma_insert_rc = 1;
        M.force_dma_existing = 0x55550000ULL;
        int unmaps_before = M.dma_unmap_calls;
        M.dma_last_unmap_dir = -1;
        assert(nv_rs_uvm_cpu_to_dma(1, p1) == 0x55550000ULL);
        assert(M.dma_unmap_calls == unmaps_before + 1 && M.dma_last_unmap_dir == DMA_BIDIRECTIONAL);
        assert(dev.refs == 1);
        /* Insert error rc<0 returns 0 and cleans up */
        M.force_dma_insert_rc = -ENOMEM;
        M.dma_last_unmap_dir = -1;
        assert(nv_rs_uvm_cpu_to_dma(1, p1) == 0);
        assert(M.dma_unmap_calls == unmaps_before + 2 && M.dma_last_unmap_dir == DMA_BIDIRECTIONAL);
        M.force_dma_insert_rc = 0;

        /* cached_dma_prefix validation + hit */
        void *pages_arr[2] = { p0, p1 };
        assert(nv_rs_uvm_cached_dma_prefix(1, NULL, d0, 1) == -1);
        assert(nv_rs_uvm_cached_dma_prefix(1, pages_arr, d0, 0) == -1);
        assert(nv_rs_uvm_cached_dma_prefix(1, pages_arr, d0, 33) == -1);
        assert(nv_rs_uvm_cached_dma_prefix(1, pages_arr, d0, 2) == 1);

        /* free_pt_page unmaps p0 from ledger */
        nv_rs_uvm_free_pt_page(p0);
        assert(dev.refs == 0);
        nv_rs_uvm_free_pt_page(p1);

        /* Non-directly-mappable pages (swiotlb_force or above DMA limit) fail cleanly without mapping */
        void *p_bounce = NULL;
        u64 bounce_phys = 0;
        assert(nv_rs_uvm_alloc_pt_page(&bounce_phys, &p_bounce) == 0);
        maps_before = M.dma_map_calls;
        dev.swiotlb_force = true;
        assert(nv_rs_uvm_cpu_to_dma(1, p_bounce) == 0);
        assert(M.dma_map_calls == maps_before && dev.refs == 0);
        dev.swiotlb_force = false;
        dev.bus_dma_limit = bounce_phys - 1;
        assert(nv_rs_uvm_cpu_to_dma(1, p_bounce) == 0);
        assert(M.dma_map_calls == maps_before && dev.refs == 0);
        /* Behind a translating IOMMU the IOVA is allocated under the mask, so a page above the physical limit still maps;
         * swiotlb_force still rejects it */
        dev.translating_iommu = true;
        dev.bus_dma_limit = bounce_phys - 1;
        maps_before = M.dma_map_calls;
        dev.swiotlb_force = true;
        assert(nv_rs_uvm_cpu_to_dma(1, p_bounce) == 0);
        assert(M.dma_map_calls == maps_before && dev.refs == 0);
        dev.swiotlb_force = false;
        assert(nv_rs_uvm_cpu_to_dma(1, p_bounce) != 0);
        assert(M.dma_map_calls == maps_before + 1 && dev.refs == 1);
        nv_rs_uvm_free_pt_page(p_bounce);
        assert(dev.refs == 0);
        dev.translating_iommu = false;
        dev.bus_dma_limit = 0;

        /* Multi-batch retire (>16 entries) */
        void *bulk[20];
        checks_before = M.default_dma_calls;
        for (int i = 0; i < 20; i++) {
            assert(nv_rs_uvm_alloc_pt_page(&phys, &bulk[i]) == 0);
            assert(nv_rs_uvm_cpu_to_dma(1, bulk[i]) != 0);
        }
        assert(dev.refs == 20 && M.default_dma_calls == checks_before + 20);
        nv_rs_uvm_retire_pci_dma(&dev);
        assert(M.retire_gpu_page_trees_calls == 1);
        assert(dev.refs == 0);
        for (int i = 0; i < 20; i++)
            nv_rs_uvm_free_pt_page(bulk[i]);

        /* Budget & kvzalloc/kvfree + usercopy helpers */
        assert(nv_rs_uvm_eager_budget_bytes() == ((u64)262144ULL << PAGE_SHIFT) / 2);
        void *kv = nv_rs_uvm_kvzalloc(128);
        assert(kv != NULL);
        nv_rs_uvm_kvfree(kv);
        u32 src_val = 0xabcdef01u, dst_val = 0;
        assert(nv_rs_uvm_copy_to_user((u64)(uintptr_t)&dst_val, &src_val, sizeof(src_val)) == 0);
        assert(dst_val == 0xabcdef01u);
        u32 read_back = 0;
        assert(nv_rs_uvm_copy_from_user(&read_back, (u64)(uintptr_t)&dst_val, sizeof(read_back)) == 0);
        assert(read_back == 0xabcdef01u);

        assert(nv_rs_uvm_gpu_in_use(1) == true);
        assert(nv_rs_uvm_gpu_in_use(2) == false);

        mock_assert_clean_locks();
        mock_assert_clean_refs();
    }

    static void test_open_ioctl_mm_and_export_dmabuf(void)
    {
        mock_reset();
        /* Test module_config bits with params toggled & misc fallback when device_create fails */
        *mock_param_uvm_enable_va_space_mm() = 0;
        *mock_param_uvm_disable_hmm() = true;
        M.device_create_rc = -ENOMEM;
        assert(nv_rs_uvm_node_init() == 0);
        assert(!M.chrdev_registered && M.misc_registered);
        assert(M.last_module_config_bits == 0xbu); /* MMU_NOTIFIERS | CONFIG_HMM | DISABLE_HMM */

        /* pt_location_vid parameter parsing */
        *mock_param_uvm_page_table_location() = NULL;
        assert(nv_rs_uvm_pt_location_vid() == true);
        *mock_param_uvm_page_table_location() = "vid";
        assert(nv_rs_uvm_pt_location_vid() == true);
        *mock_param_uvm_page_table_location() = "sys";
        assert(nv_rs_uvm_pt_location_vid() == false);
        *mock_param_uvm_page_table_location() = "other";
        assert(nv_rs_uvm_pt_location_vid() == true);

        const struct file_operations *fops = M.captured_fops;
        assert(fops != NULL);

        struct inode ino;
        struct address_space as;
        struct address_space_operations aops;
        init_dummy_inode(&ino, &as, &aops);

        /* Open rejects oversized/misaligned file state */
        struct file bad_file;
        memset(&bad_file, 0, sizeof(bad_file));
        M.file_align = ARCH_KMALLOC_MINALIGN * 2;
        assert(fops->open(&ino, &bad_file) == -EINVAL);
        M.file_align = 8;
        M.file_init_rc = -EIO;
        assert(fops->open(&ino, &bad_file) == -EIO);
        M.file_init_rc = 0;
        assert(M.live_allocs == 0);

        /* Valid open of VA-space file and MM file */
        struct file va_file, mm_file;
        memset(&va_file, 0, sizeof(va_file));
        memset(&mm_file, 0, sizeof(mm_file));
        va_file.f_op = fops;
        mm_file.f_op = fops;
        snprintf(M.caller_lib_ver, sizeof(M.caller_lib_ver), "610.43.03");
        M.log_lines = M.debug_lines = 0;
        assert(fops->open(&ino, &va_file) == 0);
        assert(M.log_lines == 0 && M.debug_lines == 0);
        assert(M.file_init_saw_rmapi_locked);
        assert(va_file.private_data != NULL && va_file.f_mapping != NULL);
        /* With the engines on, a successful open is named once, at debug level. */
        M.runtime_engines = true;
        assert(fops->open(&ino, &mm_file) == 0);
        assert(M.log_lines == 0 && M.debug_lines == 1);
        M.runtime_engines = false;

        /* Entry gate rejection */
        M.gate_enter_rc = -ERESTARTSYS;
        u8 argbuf[128] = { 0 };
        assert(fops->unlocked_ioctl(&va_file, 0x22, (unsigned long)(uintptr_t)argbuf) == -ERESTARTSYS);
        assert(M.gate_exit_calls == 0);
        M.gate_enter_rc = 0;

        /* Two-phase escalation: UVM_FREE (0x22) starts without RM lock, returns 1, retries WITH RM lock */
        M.file_ioctl_calls = 0;
        M.file_ioctl_rc_seq[0] = 1;
        M.file_ioctl_rc_seq[1] = 0;
        assert(fops->unlocked_ioctl(&va_file, 0x22, (unsigned long)(uintptr_t)argbuf) == 0);
        assert(M.file_ioctl_calls == 2);
        assert(M.file_ioctl_rm_locked[0] == false);
        assert(M.file_ioctl_rm_locked[1] == true);
        assert(M.file_tools_copy_calls == 1);

        /* UVM_MIGRATE (0x33): len==0 skips RM lock; len>0 acquires RM lock up front */
        M.route_size_val = 0x50;
        memset(argbuf, 0, sizeof(argbuf));
        M.file_ioctl_calls = 0;
        M.file_ioctl_rc_seq[0] = 0;
        assert(fops->unlocked_ioctl(&va_file, 0x33, (unsigned long)(uintptr_t)argbuf) == 0);
        assert(M.file_ioctl_rm_locked[0] == false);

        u64 nonzero_len = PAGE_SIZE;
        memcpy(argbuf + 8, &nonzero_len, sizeof(nonzero_len));
        M.file_ioctl_calls = 0;
        assert(fops->unlocked_ioctl(&va_file, 0x33, (unsigned long)(uintptr_t)argbuf) == 0);
        assert(M.file_ioctl_rm_locked[0] == true);

        /* UVM_DISCARD (0x50): flags==0 skips RM lock; flags==1 acquires RM lock */
        memset(argbuf, 0, sizeof(argbuf));
        M.file_ioctl_calls = 0;
        assert(fops->unlocked_ioctl(&va_file, 0x50, (unsigned long)(uintptr_t)argbuf) == 0);
        assert(M.file_ioctl_rm_locked[0] == false);
        u64 discard_unmap = 1;
        memcpy(argbuf + 16, &discard_unmap, sizeof(discard_unmap));
        M.file_ioctl_calls = 0;
        assert(fops->unlocked_ioctl(&va_file, 0x50, (unsigned long)(uintptr_t)argbuf) == 0);
        assert(M.file_ioctl_rm_locked[0] == true);

        /* UVM_INITIALIZE with mm association + notifier registration failure refuses pageable */
        struct mm_struct proc_mm;
        memset(&proc_mm, 0, sizeof(proc_mm));
        atomic_set(&proc_mm.mm_users, 1);
        M.total_mm_users = 1;
        M.current_task.mm = &proc_mm;
        M.file_mm_enabled = false;
        M.file_mm_enabled_after_init = true;
        M.file_pageable_access = true;
        M.hmm_register_mm_rc = -ENOMEM;
        M.file_ioctl_calls = 0;
        M.file_ioctl_rc_seq[0] = 0;
        assert(fops->unlocked_ioctl(&va_file, 0x30000001u, (unsigned long)(uintptr_t)argbuf) == 0);
        assert(proc_mm.mm_count == 1);
        assert(M.hmm_register_mm_calls == 1);
        assert(M.file_refuse_pageable_calls == 1);

        /* UVM_MM_INITIALIZE: bind mm_file to va_file */
        M.fd_table[5] = &va_file;
        s32 target_fd = 5;
        memcpy(argbuf, &target_fd, sizeof(target_fd));
        M.file_is_mm = false;
        M.file_is_mm_after_mm_init = true;
        M.file_ioctl_calls = 0;
        M.file_ioctl_rc_seq[0] = 0;
        assert(fops->unlocked_ioctl(&mm_file, 0x4bu, (unsigned long)(uintptr_t)argbuf) == 0);
        assert(M.file_ioctl_mm_same == false && M.file_ioctl_mm_other != NULL && M.file_ioctl_mm_live == true);
        assert(va_file.refs == 1);
        assert(atomic_read(&proc_mm.mm_users) == 2);

        /* Pageable UVM_MIGRATE (CPU & GPU paths + async semaphore release + errno mapping) */
        M.route_size_val = 0x50;
        memset(argbuf, 0, sizeof(argbuf));
        u64 base = 0x400000ULL, len = PAGE_SIZE, sema = 0x800000ULL;
        u32 flags = 1u, payload = 0x42u;
        memcpy(argbuf, &base, sizeof(base));
        memcpy(argbuf + 8, &len, sizeof(len));
        memcpy(argbuf + 32, &flags, sizeof(flags));
        memcpy(argbuf + 40, &sema, sizeof(sema));
        memcpy(argbuf + 48, &payload, sizeof(payload));
        M.file_sema_serial = 99;
        M.file_sema_release_rc = 0;
        M.hmm_vma_range_valid_ret = true;
        M.hmm_make_resident_cpu_rc = 0;
        M.file_ioctl_calls = 0;
        M.file_ioctl_rc_seq[0] = 2; /* NV_RS_UVM_PAGEABLE_MIGRATE_CPU */
        assert(fops->unlocked_ioctl(&va_file, 0x33u, (unsigned long)(uintptr_t)argbuf) == 0);
        assert(M.hmm_make_resident_cpu_calls == 1);
        assert(M.file_sema_release_calls == 1 && M.file_sema_last_serial == 99);
        u32 rm_st = 999;
        memcpy(&rm_st, argbuf + 0x48, sizeof(rm_st));
        assert(rm_st == 0);

        /* GPU destination with uvm_hmm_migration=true checks eligible range instead of CPU resident */
        *mock_param_uvm_hmm_migration() = true;
        M.hmm_vma_eligible_rc = -ETIMEDOUT;
        M.file_ioctl_calls = 0;
        M.file_ioctl_rc_seq[0] = 3; /* NV_RS_UVM_PAGEABLE_MIGRATE_GPU */
        assert(fops->unlocked_ioctl(&va_file, 0x33u, (unsigned long)(uintptr_t)argbuf) == 0);
        assert(M.hmm_vma_eligible_calls == 1);
        memcpy(&rm_st, argbuf + 0x48, sizeof(rm_st));
        assert(rm_st == 0x65u); /* NV_ERR_TIMEOUT */
        *mock_param_uvm_hmm_migration() = false;

        /* NV_RS_UVM_EXPORT_DMABUF: invalid flags, missing object, success, and copy_to_user rollback */
        struct test_export_dmabuf_params ep;
        memset(&ep, 0, sizeof(ep));
        ep.va = 0x100000ULL;
        ep.size = PAGE_SIZE;
        ep.flags = 0x2u; /* invalid bit */
        assert(fops->unlocked_ioctl(&va_file, 0x4e520001u, (unsigned long)(uintptr_t)&ep) == 0);
        assert(ep.fd == -1 && ep.status == 0x1fu);

        ep.flags = 0x1u;
        M.external_obj_rc = -ENOENT;
        assert(fops->unlocked_ioctl(&va_file, 0x4e520001u, (unsigned long)(uintptr_t)&ep) == 0);
        assert(ep.fd == -1 && ep.status == 0x1eu);

        M.external_obj_rc = 0;
        M.ext_client = 0xc1d00001u;
        M.ext_object = 0x0b000002u;
        M.ext_offset = 0x2000ULL;
        M.export_dmabuf_rc = 17;
        M.export_dmabuf_status = 0;
        assert(fops->unlocked_ioctl(&va_file, 0x4e520001u, (unsigned long)(uintptr_t)&ep) == 0);
        assert(ep.fd == 17 && ep.status == 0 && M.dmabuf_last_install == true);

        M.fail_copy_to_user = 1;
        assert(fops->unlocked_ioctl(&va_file, 0x4e520001u, (unsigned long)(uintptr_t)&ep) == -EFAULT);
        assert(M.dmabuf_last_install == false);
        M.fail_copy_to_user = 0;

        /* Retain & release mm before closing mm_file */
        struct nv_rs_uvm_handle *va_handle = va_file.private_data;
        assert(nv_rs_uvm_mm_retain(va_handle) == &proc_mm);
        nv_rs_uvm_mm_release(va_handle);

        /* Release mm_file shuts down VA space, drops mmdrop + mmput + fput */
        assert(fops->release(&ino, &mm_file) == 0);
        assert(M.file_mm_shutdown_calls == 1);
        assert(proc_mm.mm_count == 0);
        assert(atomic_read(&proc_mm.mm_users) == 1);
        assert(va_file.refs == 0);
        assert(nv_rs_uvm_mm_retain(va_handle) == NULL);

        /* Drop process's own mm_users reference without erasing leak accounting and release va_file */
        mmput(&proc_mm);
        assert(fops->release(&ino, &va_file) == 0);
        nv_rs_uvm_node_exit();

        /* Restore params to defaults */
        *mock_param_uvm_enable_va_space_mm() = 1;
        *mock_param_uvm_disable_hmm() = false;
        *mock_param_uvm_page_table_location() = NULL;

        mock_assert_clean_locks();
        mock_assert_clean_refs();
    }

    static void test_mmap_vma_ops_and_insert_pages(void)
    {
        mock_reset();
        assert(nv_rs_uvm_node_init() == 0);
        const struct file_operations *fops = M.captured_fops;

        struct inode ino;
        struct address_space as;
        struct address_space_operations aops;
        init_dummy_inode(&ino, &as, &aops);

        struct file uvm_file;
        memset(&uvm_file, 0, sizeof(uvm_file));
        uvm_file.f_op = fops;
        assert(fops->open(&ino, &uvm_file) == 0);

        struct mm_struct mm1, mm2;
        memset(&mm1, 0, sizeof(mm1));
        memset(&mm2, 0, sizeof(mm2));
        atomic_set(&mm1.mm_users, 1);
        atomic_set(&mm2.mm_users, 1);

        /* 1. Semaphore VMA mmap + insert_page + x86 _PAGE_DIRTY + split disable */
        struct vm_area_struct vma;
        memset(&vma, 0, sizeof(vma));
        vma.vm_start = 0x10000000UL;
        vma.vm_end = 0x10020000UL;
        vma.vm_pgoff = 0x100UL;
        vma.vm_flags = VM_SHARED | VM_READ | VM_WRITE;
        vma.vm_mm = &mm1;
        vma.vm_file = &uvm_file;
        M.file_mmap_kind = 0; /* SEMAPHORE */
        M.file_mmap_rc = 0;
        assert(fops->mmap(&uvm_file, &vma) == 0);
        assert(nv_rs_uvm_vma_is_managed(&vma));
        assert((vma.vm_flags & (VM_MIXEDMAP | VM_DONTEXPAND | VM_DONTCOPY | VM_WIPEONFORK)) ==
               (VM_MIXEDMAP | VM_DONTEXPAND | VM_DONTCOPY | VM_WIPEONFORK));
        assert(M.file_mmap_last_shared_rw == true);

        /* insert_page sets _PAGE_DIRTY on writable x86 VMA, strips it on read-only VMA */
        u64 phys = 0;
        void *page0 = NULL;
        assert(nv_rs_uvm_alloc_pt_page(&phys, &page0) == 0);
        assert(nv_rs_uvm_insert_page(&vma, vma.vm_start, page0) == 0);
        assert(M.vm_insert_page_calls == 1);
#ifdef CONFIG_X86
        assert((pgprot_val(vma.vm_page_prot) & (_PAGE_RW | _PAGE_DIRTY)) == (_PAGE_RW | _PAGE_DIRTY));
#endif
        /* Simulate mprotect(PROT_READ) leaving stale _PAGE_DIRTY */
        vma.vm_flags &= ~VM_WRITE;
        vma.vm_page_prot = __pgprot(0x1ULL | _PAGE_DIRTY);
        assert(nv_rs_uvm_insert_page(&vma, vma.vm_start + PAGE_SIZE, page0) == 0);
#ifdef CONFIG_X86
        assert((pgprot_val(vma.vm_page_prot) & _PAGE_DIRTY) == 0);
#endif
        nv_rs_uvm_free_pt_page(page0);

        /* alloc_insert_pages: single-page path (<= 8 MiB), high-order split path (> 8 MiB), remaining->-EAGAIN */
        void *batch_pages[8] = { 0 };
        assert(nv_rs_uvm_alloc_insert_pages(&vma, vma.vm_start, batch_pages, 0) == -EINVAL);
        assert(nv_rs_uvm_alloc_insert_pages(&vma, vma.vm_start, batch_pages, 65) == -EINVAL);
        assert(nv_rs_uvm_alloc_insert_pages(&vma, vma.vm_start, batch_pages, 4) == 0);
        assert(M.split_page_calls == 0);
        for (int i = 0; i < 4; i++)
            nv_rs_uvm_free_pt_page(batch_pages[i]);

        vma.vm_end = vma.vm_start + (16UL << 20); /* > 8 MiB -> high-order blocks */
        memset(batch_pages, 0, sizeof(batch_pages));
        M.vm_insert_pages_leftover = 1;
        assert(nv_rs_uvm_alloc_insert_pages(&vma, vma.vm_start, batch_pages, 4) == -EAGAIN);
        assert(M.split_page_calls == 1);
        for (int i = 0; i < 4; i++)
            nv_rs_uvm_free_pt_page(batch_pages[i]);
        M.vm_insert_pages_leftover = 0;
        vma.vm_end = 0x10020000UL;

        /* Semaphore VMA same-mm split disables both VMAs and closes range */
        struct vm_area_struct split_sem = vma;
        split_sem.vm_start = 0x10010000UL;
        vma.vm_ops->open(&split_sem);
        assert(split_sem.vm_ops->fault(NULL) == VM_FAULT_SIGBUS);
        assert(vma.vm_ops->fault(NULL) == VM_FAULT_SIGBUS);
        assert(M.vma_closed_calls == 1);

        /* 2. Eager VMA: fork, mremap move, valid split + empty rollback unsplit, partial-close fallback, exit_mmap */
        struct vm_area_struct eager;
        memset(&eager, 0, sizeof(eager));
        eager.vm_start = 0x20000000UL;
        eager.vm_end = 0x20040000UL;
        eager.vm_pgoff = 0x200UL;
        eager.vm_flags = VM_SHARED | VM_READ | VM_WRITE;
        eager.vm_mm = &mm1;
        eager.vm_file = &uvm_file;
        M.file_mmap_kind = 2; /* EAGER */
        assert(fops->mmap(&uvm_file, &eager) == 0);

        /* Fork disables child VMA and forces VM_WIPEONFORK without zapping parent */
        struct vm_area_struct child = eager;
        child.vm_mm = &mm2;
        child.vm_flags &= ~VM_WIPEONFORK;
        int unmaps_before = M.unmap_range_calls;
        eager.vm_ops->open(&child);
        assert((child.vm_flags & VM_WIPEONFORK) != 0);
        assert(child.vm_ops->fault(NULL) == VM_FAULT_SIGBUS);
        assert(M.unmap_range_calls == unmaps_before);

        /* Non-split mremap move detaches dst without zapping, then .mremap zaps */
        struct vm_area_struct moved = eager;
        moved.vm_start = 0x30000000UL;
        moved.vm_end = 0x30040000UL;
        eager.vm_ops->open(&moved);
        assert(moved.vm_ops->fault(NULL) == VM_FAULT_SIGBUS);
        assert(M.unmap_range_calls == unmaps_before);
        assert(eager.vm_ops->mremap(&moved) == 0);
        assert(M.unmap_range_calls == unmaps_before + 1);

        /* Valid split calls vma_split(boundary), empty close calls vma_unsplit(boundary) */
        struct vm_area_struct right = eager;
        right.vm_start = 0x20020000UL;
        M.vma_split_rc = 0;
        eager.vm_ops->open(&right);
        assert(M.vma_split_calls == 1 && M.last_split_boundary == 0x20020000ULL);
        assert(right.vm_private_data != NULL && right.vm_private_data != eager.vm_private_data);

        /* Linux 6.1 rollback: empty VMA close calls vma_unsplit */
        right.vm_end = right.vm_start;
        right.vm_ops->close(&right);
        assert(M.vma_unsplit_calls == 1 && M.last_unsplit_boundary == 0x20020000ULL);

        /* Partial-close fallback: vma_closed returns false with full span -> zaps & closes full span */
        M.vma_closed_calls = 0;
        M.vma_closed_ret = false;
        M.vma_closed_full_start = 0x20000000ULL;
        M.vma_closed_full_end = 0x20040000ULL;
        unmaps_before = M.unmap_range_calls;
        eager.vm_ops->close(&eager);
        assert(M.vma_closed_calls == 2);
        assert(M.unmap_range_calls == unmaps_before + 2);
        M.vma_closed_ret = true;

        /* exit_mmap close (mm_users == 0): skips zap, passes exiting=true */
        struct vm_area_struct exiting_vma;
        memset(&exiting_vma, 0, sizeof(exiting_vma));
        exiting_vma.vm_start = 0x40000000UL;
        exiting_vma.vm_end = 0x40010000UL;
        exiting_vma.vm_pgoff = 0x400UL;
        exiting_vma.vm_flags = VM_SHARED | VM_READ | VM_WRITE;
        exiting_vma.vm_mm = &mm1;
        exiting_vma.vm_file = &uvm_file;
        assert(fops->mmap(&uvm_file, &exiting_vma) == 0);
        atomic_set(&mm1.mm_users, 0);
        unmaps_before = M.unmap_range_calls;
        exiting_vma.vm_ops->close(&exiting_vma);
        assert(M.unmap_range_calls == unmaps_before);
        assert(M.vma_closed_last_exiting == true);

        assert(fops->release(&ino, &uvm_file) == 0);
        nv_rs_uvm_node_exit();

        mock_assert_clean_locks();
        mock_assert_clean_refs();
    }

    static void test_hmm_lifecycle_and_procfs(void)
    {
        mock_reset();
        assert(nv_rs_uvm_node_init() == 0);
        const struct file_operations *fops = M.captured_fops;

        struct device pci_dev, soc_dev;
        memset(&pci_dev, 0, sizeof(pci_dev));
        memset(&soc_dev, 0, sizeof(soc_dev));
        pci_dev.is_pci = true;
        pci_dev.numa_node = 1;
        soc_dev.is_pci = false;
        soc_dev.numa_node = NUMA_NO_NODE;
        M.gpu_dev_map[1] = &pci_dev;
        M.gpu_dev_map[2] = &soc_dev;

        /* Open VA-space file and bind mm_file so mm_alive is true */
        struct inode ino;
        struct address_space as;
        struct address_space_operations aops;
        init_dummy_inode(&ino, &as, &aops);
        struct file va_file, mm_file;
        memset(&va_file, 0, sizeof(va_file));
        memset(&mm_file, 0, sizeof(mm_file));
        va_file.f_op = fops;
        mm_file.f_op = fops;
        assert(fops->open(&ino, &va_file) == 0);
        void *va_state = M.last_file_init_state;
        assert(va_state != NULL);
        assert(fops->open(&ino, &mm_file) == 0);

        struct mm_struct proc_mm;
        memset(&proc_mm, 0, sizeof(proc_mm));
        atomic_set(&proc_mm.mm_users, 1);
        M.total_mm_users = 1;
        M.current_task.mm = &proc_mm;
        M.file_mm_enabled = false;
        M.file_mm_enabled_after_init = true;
        M.file_pageable_access = true;
        M.hmm_register_mm_rc = 0;
        u8 argbuf[128] = { 0 };
        M.file_ioctl_calls = 0;
        M.file_ioctl_rc_seq[0] = 0;
        assert(fops->unlocked_ioctl(&va_file, 0x30000001u, (unsigned long)(uintptr_t)argbuf) == 0);
        M.fd_table[6] = &va_file;
        s32 tfd = 6;
        memcpy(argbuf, &tfd, sizeof(tfd));
        M.file_is_mm = false;
        M.file_is_mm_after_mm_init = true;
        M.file_ioctl_calls = 0;
        assert(fops->unlocked_ioctl(&mm_file, 0x4bu, (unsigned long)(uintptr_t)argbuf) == 0);

        /* Trigger HMM pass via fault worker: map one page at 0x20001000 */
        nv_rs_uvm_fault_poll_start();
        M.hmm_pending_ret = true;
        M.hmm_next_remaining = 1;
        M.hmm_next_state = va_state;
        M.hmm_next_gpu_id = 1;
        M.hmm_next_va_space = 0x77ULL;
        M.hmm_next_addr = 0x20001000ULL;
        M.hmm_next_write = true;
        M.hmm_next_migrations = false;
        M.hmm_vma_start = 0x20000000ULL;
        M.hmm_vma_end = 0x20200000ULL;
        M.hmm_vma_writable = true;
        M.hmm_vma_io_pfnmap = false;
        M.hmm_fault_pfn = 0x9001ULL;
        M.hmm_fault_seq = 1;
        M.hmm_resolved_ret = 1; /* NV_RS_HMM_MAPPED */
        M.last_delayed_work->work.func(&M.last_delayed_work->work);
        assert(M.hmm_notifier_insert_calls == 1 && M.last_hmm_cookie != 0);
        assert(M.hmm_prepare_calls == 1);
        assert(M.hmm_dma_map_calls == 1);
        assert(M.hmm_resolved_calls == 1 && M.hmm_resolved_last_requeue == false);
        M.hmm_pending_ret = false;

        /* Direct CPU invalidation callback retires the mapped page */
        nv_rs_hmm_lock();
        nv_rs_uvm_hmm_invalidate(M.last_hmm_cookie, 0x20001000ULL, 0x20002000ULL);
        nv_rs_hmm_unlock();
        assert(M.hmm_clear_pte_calls == 1);
        assert(M.hmm_tlb_inv_calls == 1);
        assert(M.hmm_dma_unmap_calls == 1);
        assert(M.hmm_pfn_get_calls == 1 && M.hmm_pfn_put_calls == 1);

        /* Remap and verify range_taken retires the page */
        M.hmm_pending_ret = true;
        M.hmm_next_remaining = 1;
        M.hmm_fault_pfn = 0x9002ULL;
        M.last_delayed_work->work.func(&M.last_delayed_work->work);
        M.hmm_pending_ret = false;
        assert(nv_rs_uvm_trylock());
        assert(nv_rs_uvm_hmm_range_taken(1, 0x77ULL, 0x20001000ULL, 0x20001fffULL) == true);
        nv_rs_uvm_unlock();
        assert(M.hmm_clear_pte_calls == 2);
        assert(M.hmm_tlb_inv_calls == 2);
        assert(M.hmm_dma_unmap_calls == 2);
        assert(M.hmm_pfn_get_calls == 1 && M.hmm_pfn_put_calls == 1);

        /* Remap again, then test ending-GPU vid_area_ending timeout -> held, then gpu_quiesced releases */
        M.hmm_pending_ret = true;
        M.hmm_next_remaining = 1;
        M.hmm_fault_pfn = 0x9003ULL;
        M.last_delayed_work->work.func(&M.last_delayed_work->work);
        M.hmm_pending_ret = false;
        assert(M.hmm_dma_map_calls == 3);

        M.hmm_tlb_inv_ret = false;
        M.hmm_gpu_ending_ret = true;
        M.hmm_gpu_flushable_ret = true;
        M.msleep_jiffies_step = 600;
        nv_rs_uvm_vid_area_ending(1);
        assert(M.vid_area_lost_calls == 1);
        assert(M.hmm_pfn_get_calls == 2); /* page held because TLB inv failed */
        assert(M.hmm_pfn_put_calls == 1);
        M.msleep_jiffies_step = 0;

        /* Quiesced drops held page, clears kept/lost, calls lost_trees_stopped + kept_release */
        nv_rs_uvm_hmm_gpu_quiesced(1);
        assert(M.hmm_pfn_put_calls == 2);
        assert(M.hmm_pfn_get_calls == M.hmm_pfn_put_calls);
        assert(M.hmm_dma_unmap_calls == M.hmm_dma_map_calls);
        assert(M.lost_trees_stopped_calls == 1);
        assert(M.hmm_kept_release_calls == 1);

        /* Procfs: stock nvidia_uvm LIVE in module_kset suppresses root creation */
        struct nv_rs_uvm_procfs_names names;
        memset(&names, 0, sizeof(names));
        snprintf(names.parent_dir, sizeof(names.parent_dir), "GPU-1111");
        snprintf(names.gpu_dir, sizeof(names.gpu_dir), "0");
        snprintf(names.id_link, sizeof(names.id_link), "0");
        snprintf(names.instance_link, sizeof(names.instance_link), "GI-1111");
        snprintf(names.link_target, sizeof(names.link_target), "GPU-1111/0");
        u8 uuid[16] = { 1, 2, 3, 4 };

        struct module stock_mod;
        memset(&stock_mod, 0, sizeof(stock_mod));
        snprintf(stock_mod.name, sizeof(stock_mod.name), "nvidia_uvm");
        stock_mod.mkobj.mod = &stock_mod;
        stock_mod.state = MODULE_STATE_LIVE;
        M.stock_uvm_mod = &stock_mod;
        assert(nv_rs_uvm_trylock());
        assert(nv_rs_uvm_procfs_add_gpu(0, 7, 1, uuid, 2, &names) == 1);
        /* Once stock module state is GOING, built-in procfs can publish */
        stock_mod.state = MODULE_STATE_GOING;
        assert(nv_rs_uvm_procfs_add_gpu(0, 7, 1, uuid, 2, &names) == 0);
        M.stock_uvm_mod = NULL;
        nv_rs_uvm_procfs_set_retained(0, 5);
        /* Verify info file formatting callback sees retained=5 and numa=1 */
        struct seq_file seq;
        memset(&seq, 0, sizeof(seq));
        for (int i = 0; i < M.proc_count; i++) {
            if (M.procs[i].show) {
                seq.private = M.procs[i].data;
                M.procs[i].show(&seq, NULL);
            }
        }
        assert(strstr(seq.buf, "id=7 retained=5 numa=1") != NULL);

        /* SoC GPU without NUMA node falls back to numa_mem_id() == 3 */
        snprintf(names.parent_dir, sizeof(names.parent_dir), "GPU-2222");
        assert(nv_rs_uvm_procfs_add_gpu(1, 8, 2, uuid, 1, &names) == 0);

        /* Remove slot 0 queues reap work; add_gpu while dying defers and returns 1 */
        nv_rs_uvm_procfs_remove_gpu(0);
        struct work_struct *reap_work = M.last_queued_work;
        assert(reap_work != NULL);
        assert(nv_rs_uvm_procfs_add_gpu(2, 9, 1, uuid, 1, &names) == 1);
        nv_rs_uvm_unlock();

        /* Running reap work removes dying entries and triggers publish_pending(from=2) */
        reap_work->func(reap_work);
        assert(M.proc_remove_calls >= 3);
        assert(M.proc_publish_pending_calls == 1 && M.proc_publish_pending_from == 2);

        /* Module notifier: nvidia_uvm COMING detaches live slot 1, unpublishes all, flushes reap */
        assert(M.captured_mod_nb != NULL);
        stock_mod.state = MODULE_STATE_COMING;
        M.run_reap_on_flush = true;
        assert(M.captured_mod_nb->notifier_call(M.captured_mod_nb, MODULE_STATE_COMING, &stock_mod) == NOTIFY_DONE);
        assert(M.proc_unpublish_all_calls == 1);
        assert(M.flush_work_calls == 1);

        /* While yielded, add_gpu skips root creation and returns 1 */
        assert(nv_rs_uvm_trylock());
        assert(nv_rs_uvm_procfs_add_gpu(0, 7, 1, uuid, 1, &names) == 1);
        nv_rs_uvm_unlock();

        /* GOING clears yield */
        stock_mod.state = MODULE_STATE_GOING;
        assert(M.captured_mod_nb->notifier_call(M.captured_mod_nb, MODULE_STATE_GOING, &stock_mod) == NOTIFY_DONE);

        /* Close files & exit (drop process's own mm_users ref without erasing leak accounting) */
        assert(fops->release(&ino, &mm_file) == 0);
        mmput(&proc_mm);
        assert(fops->release(&ino, &va_file) == 0);
        nv_rs_uvm_node_exit();

        mock_assert_clean_locks();
        mock_assert_clean_refs();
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
        if (!name) {
            test_fault_poll_and_worker();
            return 0;
        }
        if (strcmp(name, "fault_poll") == 0)
            test_fault_poll_and_worker();
        else if (strcmp(name, "pt_dma") == 0)
            test_pt_pages_dma_and_fault_ring();
        else if (strcmp(name, "pt_block") == 0)
            test_pt_blocks_dma();
        else if (strcmp(name, "ioctl_mm") == 0)
            test_open_ioctl_mm_and_export_dmabuf();
        else if (strcmp(name, "mmap_vma") == 0)
            test_mmap_vma_ops_and_insert_pages();
        else if (strcmp(name, "hmm_procfs") == 0)
            test_hmm_lifecycle_and_procfs();
        else {
            fprintf(stderr, "unknown test case: %s\n", name);
            return 2;
        }
        return 0;
    }
    """
)


class UvmNodeHostTests(unittest.TestCase):
    _tmpdir: tempfile.TemporaryDirectory[str]
    _binary: pathlib.Path

    @classmethod
    def setUpClass(cls) -> None:
        cls._tmpdir = tempfile.TemporaryDirectory(prefix="nv_rs_uvm_node_host_")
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
        cls._binary = work / "uvm_node_host_test"

        cmd = cc_cmd() + [
            "-std=gnu11",
            "-UNDEBUG",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-Wno-unused-parameter",
            "-DNV_RS_GPL_CLASS_DEVICE=1",
            "-DNV_RS_GPL_SYSFS=1",
            "-DNV_RS_GPL_MM_REF=1",
            "-DNV_RS_GPL_MEMCG=1",
            f"-I{inc}",
            f"-I{REPO_ROOT / 'kernel-open' / 'nvidia'}",
            str(REPO_ROOT / "kernel-open" / "nvidia" / "uvm_node.c"),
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
                f"uvm_node.c host compile failed ({res.returncode}):\n"
                f"STDOUT:\n{res.stdout}\nSTDERR:\n{res.stderr}"
            )

    def _run_case(self, name: str) -> None:
        try:
            res = run_probe(
                self._binary,
                name,
                input=f"{name}\n",
                capture_output=True,
                text=True,
                timeout=30,
            )
        except subprocess.CalledProcessError as exc:
            self.fail(
                f"uvm_node host test '{name}' failed ({exc.returncode}):\n"
                f"STDOUT:\n{exc.stdout}\nSTDERR:\n{exc.stderr}"
            )
        if "runtime error:" in (res.stderr or ""):
            self.fail(
                f"uvm_node host test '{name}' reported sanitizer error:\n"
                f"STDOUT:\n{res.stdout}\nSTDERR:\n{res.stderr}"
            )

    def test_fault_poll_and_worker(self) -> None:
        self._run_case("fault_poll")

    def test_pt_pages_dma_and_fault_ring(self) -> None:
        self._run_case("pt_dma")

    def test_pt_blocks_dma(self) -> None:
        self._run_case("pt_block")

    def test_pt_pages_use_bidirectional_dma_and_expose_cpu_sync(self) -> None:
        src = (REPO_ROOT / "kernel-open" / "nvidia" / "uvm_node.c").read_text(encoding="utf-8")
        self.assertIn("DMA_BIDIRECTIONAL", src)
        self.assertIn(
            "void nv_rs_uvm_sync_pt_for_cpu(void *dev_ptr, u64 dma_addr, bool coherent,\n"
            "                               u32 offset, u32 bytes);",
            src,
        )
        self.assertIn(
            "void nv_rs_uvm_sync_pt_for_cpu(void *dev_ptr, u64 dma_addr, bool coherent,\n"
            "                               u32 offset, u32 bytes)\n{",
            src,
        )

    def test_open_ioctl_mm_and_export_dmabuf(self) -> None:
        self._run_case("ioctl_mm")

    def test_mmap_vma_ops_and_insert_pages(self) -> None:
        self._run_case("mmap_vma")

    def test_hmm_lifecycle_and_procfs(self) -> None:
        self._run_case("hmm_procfs")


if __name__ == "__main__":
    unittest.main()
