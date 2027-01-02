#!/usr/bin/env python3
"""Host-side unit tests compiling unmodified kernel-open/nvidia-modeset/nvidia_rs_modeset.c."""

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
    "mock_modeset_state.h": textwrap.dedent(
        r"""
        #ifndef MOCK_MODESET_STATE_H
        #define MOCK_MODESET_STATE_H

        #include <assert.h>
        #ifdef static_assert
        #undef static_assert
        #endif
        #define __NV_MOCK_SA_1(expr) _Static_assert(expr, #expr)
        #define __NV_MOCK_SA_2(expr, msg) _Static_assert(expr, msg)
        #define __NV_MOCK_SA_PICK(_1, _2, name, ...) name
        #define static_assert(...) __NV_MOCK_SA_PICK(__VA_ARGS__, __NV_MOCK_SA_2, __NV_MOCK_SA_1)(__VA_ARGS__)
        #include <asm-generic/errno.h>
        #include <asm-generic/ioctl.h>
        #include <inttypes.h>
        #include <limits.h>
        #include <stdarg.h>
        #include <stdbool.h>
        #include <stddef.h>
        #include <stdint.h>
        #include <stdio.h>
        #include <stdlib.h>
        #include <string.h>
        #include <sys/types.h>

        typedef uint8_t  u8;
        typedef uint16_t u16;
        typedef uint32_t u32;
        typedef unsigned long long u64;
        typedef int8_t   s8;
        typedef int16_t  s16;
        typedef int32_t  s32;
        typedef long long s64;
        typedef u8  __u8;
        typedef u16 __u16;
        typedef u32 __u32;
        typedef u64 __u64;
        typedef s32 __s32;
        typedef s64 __s64;
        typedef u64 dma_addr_t;
        typedef u64 phys_addr_t;
        typedef unsigned int gfp_t;
        typedef unsigned short umode_t;
        typedef unsigned int __poll_t;
        typedef s64 ktime_t;

        #define __KERNEL__ 1
        #define __init
        #define __exit
        #define __user
        #define __iomem
        #define __force
        #define __maybe_unused __attribute__((unused))
        #define __aligned(x) __attribute__((aligned(x)))
        #define __packed __attribute__((packed))
        #define noinline __attribute__((noinline))
        #define likely(x)   __builtin_expect(!!(x), 1)
        #define unlikely(x) __builtin_expect(!!(x), 0)
        #define READ_ONCE(x) (*(volatile __typeof__(x) *)&(x))
        #define WRITE_ONCE(x, val) do { *(volatile __typeof__(x) *)&(x) = (val); } while (0)
        #define smp_mb()  __sync_synchronize()
        #define smp_rmb() __sync_synchronize()
        #define smp_wmb() __sync_synchronize()
        #define smp_mb__after_atomic() __sync_synchronize()
        #define smp_load_acquire(p) ({ __typeof__(*(p)) __v = READ_ONCE(*(p)); smp_mb(); __v; })
        #define smp_store_release(p, v) do { smp_mb(); WRITE_ONCE(*(p), (v)); } while (0)
        #define mb()      __sync_synchronize()
        #define rmb()     __sync_synchronize()
        #define wmb()     __sync_synchronize()
        #define barrier() __asm__ __volatile__("" ::: "memory")
        #define BUILD_BUG_ON(cond) ((void)sizeof(char[1 - 2 * !!(cond)]))
        #define container_of(ptr, type, member) \
            ((type *)((char *)(ptr) - offsetof(type, member)))
        #define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
        #define BIT(nr) (1UL << (nr))
        #define BIT_ULL(nr) (1ULL << (nr))
        #define U16_MAX ((u16)~0U)
        #define U32_MAX ((u32)~0U)
        #define U64_MAX ((u64)~0ULL)
        #define PAGE_SHIFT 12
        #define PAGE_SIZE  (1UL << PAGE_SHIFT)
        #define PAGE_MASK  (~(PAGE_SIZE - 1UL))
        #define PAGE_ALIGN(x) (((x) + PAGE_SIZE - 1UL) & PAGE_MASK)
        #define MAX_ORDER 10
        #define HZ 250
        #define NSEC_PER_SEC 1000000000LL
        #define NSEC_PER_MSEC 1000000LL
        #define NSEC_PER_USEC 1000LL
        #define LINUX_VERSION_CODE 0x060800
        #define KERNEL_VERSION(a, b, c) (((a) << 16) + ((b) << 8) + (c))
        #define GFP_KERNEL 0u
        #define GFP_ATOMIC 1u
        #define __GFP_ZERO 2u
        #define __GFP_NOWARN 4u
        #define __GFP_HIGHMEM 8u
        #define __GFP_ACCOUNT 16u
        #define GFP_NOWAIT 32u
        #define GFP_KERNEL_ACCOUNT (GFP_KERNEL | __GFP_ACCOUNT)
        #define WQ_UNBOUND 1u
        #define WQ_HIGHPRI 2u
        #define DMA_BIDIRECTIONAL 0
        #define DMA_TO_DEVICE 1
        #define DMA_FROM_DEVICE 2
        #define DMA_ATTR_SKIP_CPU_SYNC (1UL << 5)
        #define MISC_DYNAMIC_MINOR 255
        #define EPOLLIN     0x00000001u
        #define EPOLLRDNORM 0x00000040u
        #define EPOLLERR    0x00000008u
        #define EPOLLHUP    0x00000010u

        #define DRM_MODE_FLAG_PHSYNC    (1u << 0)
        #define DRM_MODE_FLAG_NHSYNC    (1u << 1)
        #define DRM_MODE_FLAG_PVSYNC    (1u << 2)
        #define DRM_MODE_FLAG_NVSYNC    (1u << 3)
        #define DRM_MODE_FLAG_INTERLACE (1u << 4)
        #define DRM_MODE_FLAG_DBLSCAN   (1u << 5)

        #define min(a, b) ((a) < (b) ? (a) : (b))
        #define max(a, b) ((a) > (b) ? (a) : (b))
        #define min_t(type, a, b) ((type)(a) < (type)(b) ? (type)(a) : (type)(b))
        #define max_t(type, a, b) ((type)(a) > (type)(b) ? (type)(a) : (type)(b))
        #define clamp_t(type, v, lo, hi) min_t(type, max_t(type, v, lo), hi)
        #define DIV_ROUND_UP(n, d) (((n) + (d) - 1) / (d))
        #define DIV_ROUND_CLOSEST(x, d) (((x) + ((d) / 2)) / (d))
        #define DIV_ROUND_CLOSEST_ULL(x, d) (((u64)(x) + ((u64)(d) / 2ULL)) / (u64)(d))
        #define ALIGN(x, a) (((x) + (a) - 1) & ~((__typeof__(x))(a) - 1))
        #define IS_ALIGNED(x, a) (((x) & ((__typeof__(x))(a) - 1)) == 0)
        #define is_power_of_2(n) ((n) != 0 && (((n) & ((n) - 1)) == 0))
        static inline u64 div_u64(u64 dividend, u32 divisor) { return dividend / divisor; }
        static inline u64 div64_u64(u64 dividend, u64 divisor) { return dividend / divisor; }
        static inline u64 div64_u64_rem(u64 dividend, u64 divisor, u64 *rem) {
            *rem = dividend % divisor;
            return dividend / divisor;
        }
        static inline unsigned int hweight32(u32 w) { return (unsigned int)__builtin_popcount(w); }
        static inline unsigned long __ffs(unsigned long word) { return (unsigned long)__builtin_ctzl(word); }
        static inline int fls(unsigned int x) { return x ? (32 - __builtin_clz(x)) : 0; }
        static inline int check_mul_overflow(u64 a, u64 b, u64 *d) {
            return __builtin_mul_overflow(a, b, d);
        }
        static inline int check_add_overflow(u64 a, u64 b, u64 *d) {
            return __builtin_add_overflow(a, b, d);
        }
        static inline ssize_t strscpy(char *dest, const char *src, size_t count) {
            if (count == 0) return -E2BIG;
            size_t len = strlen(src);
            if (len >= count) {
                memcpy(dest, src, count - 1);
                dest[count - 1] = '\0';
                return -E2BIG;
            }
            memcpy(dest, src, len + 1);
            return (ssize_t)len;
        }
        static inline int vscnprintf(char *buf, size_t size, const char *fmt, va_list ap) {
            if (!size) return 0;
            int n = vsnprintf(buf, size, fmt, ap);
            if (n < 0) return 0;
            return (size_t)n >= size ? (int)(size - 1) : n;
        }
        static inline int scnprintf(char *buf, size_t size, const char *fmt, ...) {
            va_list ap;
            va_start(ap, fmt);
            int n = vscnprintf(buf, size, fmt, ap);
            va_end(ap);
            return n;
        }

        static inline void *ERR_PTR(long error) { return (void *)(intptr_t)error; }
        static inline long PTR_ERR(const void *ptr) { return (long)(intptr_t)ptr; }
        static inline bool IS_ERR(const void *ptr) { return (uintptr_t)ptr >= (uintptr_t)-4095L; }
        static inline bool IS_ERR_OR_NULL(const void *ptr) { return !ptr || IS_ERR(ptr); }

        #define pr_info(fmt, ...)  do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
        #define pr_warn(fmt, ...)  do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
        #define pr_err(fmt, ...)   do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
        #define pr_debug(fmt, ...) do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
        #define pr_info_ratelimited(fmt, ...) do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
        #define pr_warn_ratelimited(fmt, ...) do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
        #define pr_err_ratelimited(fmt, ...)  do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
        #define pr_info_once(fmt, ...)        do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
        #define pr_warn_once(fmt, ...)        do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
        #define WARN_ON(cond) ({ int __c = !!(cond); __c; })
        #define WARN_ON_ONCE(cond) WARN_ON(cond)

        #define EXPORT_SYMBOL(sym)
        #define EXPORT_SYMBOL_GPL(sym)
        #define MODULE_LICENSE(x)
        #define MODULE_DESCRIPTION(x)
        #define MODULE_AUTHOR(x)
        #define MODULE_IMPORT_NS(ns)
        #define MODULE_PARM_DESC(name, desc)
        #define module_param(name, type, perm) \
            __typeof__(name) *mock_param_##name(void) { return &name; }
        #define module_param_named(ext, var, type, perm) \
            __typeof__(var) *mock_param_##ext(void) { return &var; }
        #define module_init(fn) int mock_modeset_module_init(void) { return fn(); }
        #define module_exit(fn) void mock_modeset_module_exit(void) { fn(); }

        /* ---- Bitmaps ---- */
        #define BITS_PER_LONG (sizeof(unsigned long) * 8)
        #define BITS_TO_LONGS(nr) DIV_ROUND_UP(nr, BITS_PER_LONG)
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
            bool old = test_bit(nr, addr); set_bit(nr, addr); return old;
        }
        static inline bool test_and_clear_bit(unsigned long nr, unsigned long *addr) {
            bool old = test_bit(nr, addr); clear_bit(nr, addr); return old;
        }
        static inline void bitmap_zero(unsigned long *dst, unsigned int nbits) {
            memset(dst, 0, BITS_TO_LONGS(nbits) * sizeof(unsigned long));
        }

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
        static inline void list_splice_tail(struct list_head *list, struct list_head *head) {
            if (!list_empty(list)) {
                struct list_head *first = list->next, *last = list->prev, *at = head->prev;
                first->prev = at; at->next = first;
                last->next = head; head->prev = last;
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

        /* ---- Atomics, Refcounts, Locks, Rwsem, Completion, Waitqueue, Workqueues, Hrtimer ---- */
        typedef struct { int counter; } atomic_t;
        typedef struct { s64 counter; } atomic64_t;
        typedef struct { long counter; } atomic_long_t;
        typedef struct { atomic_t refs; } refcount_t;
        #define ATOMIC_INIT(i) { (i) }
        #define ATOMIC64_INIT(i) { (i) }
        #define ATOMIC_LONG_INIT(i) { (i) }
        static inline int atomic_read(const atomic_t *v) { return READ_ONCE(v->counter); }
        static inline void atomic_set(atomic_t *v, int i) { WRITE_ONCE(v->counter, i); }
        static inline int atomic_inc_return(atomic_t *v) { return ++v->counter; }
        static inline int atomic_dec_return(atomic_t *v) { return --v->counter; }
        static inline bool atomic_dec_and_test(atomic_t *v) { return --v->counter == 0; }
        static inline void atomic_inc(atomic_t *v) { v->counter++; }
        static inline void atomic_dec(atomic_t *v) { v->counter--; }
        static inline void atomic_or(int i, atomic_t *v) { v->counter |= i; }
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
        static inline void atomic64_inc(atomic64_t *v) { v->counter++; }
        static inline s64 atomic64_inc_return(atomic64_t *v) { return ++v->counter; }
        static inline s64 atomic64_add_return(s64 i, atomic64_t *v) { v->counter += i; return v->counter; }
        static inline void atomic64_sub(s64 i, atomic64_t *v) { v->counter -= i; }
        static inline s64 atomic64_xchg(atomic64_t *v, s64 n) {
            s64 cur = v->counter; v->counter = n; return cur;
        }
        static inline long atomic_long_inc_return(atomic_long_t *v) { return ++v->counter; }
        static inline void refcount_set(refcount_t *r, int n) { atomic_set(&r->refs, n); }
        static inline void refcount_inc(refcount_t *r) {
            assert(atomic_read(&r->refs) > 0);
            r->refs.counter++;
        }
        static inline bool refcount_inc_not_zero(refcount_t *r) {
            if (atomic_read(&r->refs) == 0) return false;
            r->refs.counter++;
            return true;
        }
        static inline void refcount_dec(refcount_t *r) {
            assert(atomic_read(&r->refs) > 0);
            r->refs.counter--;
        }
        static inline bool refcount_dec_and_test(refcount_t *r) {
            assert(atomic_read(&r->refs) > 0);
            return --r->refs.counter == 0;
        }

        struct mutex { int locked; const char *name; };
        #define DEFINE_MUTEX(x) struct mutex x = { 0, #x }
        static inline void mutex_init(struct mutex *m) { m->locked = 0; m->name = "dyn"; }
        static inline void mutex_destroy(struct mutex *m) { assert(m->locked == 0); }

        typedef struct { int locked; } spinlock_t;
        #define DEFINE_SPINLOCK(x) spinlock_t x = { 0 }
        static inline void spin_lock_init(spinlock_t *l) { l->locked = 0; }
        #define lockdep_assert_held(l) do { (void)(l); } while (0)

        struct rw_semaphore { int readers; int writer; };
        #define DECLARE_RWSEM(x) struct rw_semaphore x = { 0, 0 }
        static inline void init_rwsem(struct rw_semaphore *s) { s->readers = 0; s->writer = 0; }

        struct completion { unsigned int done; };
        static inline void init_completion(struct completion *c) { c->done = 0; }
        static inline void complete(struct completion *c) { c->done++; }
        static inline void complete_all(struct completion *c) { c->done = 1; }
        static inline bool completion_done(struct completion *c) { return c->done != 0; }
        static inline void wait_for_completion(struct completion *c) { assert(c->done != 0); }
        static inline long wait_for_completion_timeout(struct completion *c, unsigned long t) {
            (void)t; return c->done ? 1L : 0L;
        }

        typedef struct { int wakes; } wait_queue_head_t;
        #define DECLARE_WAIT_QUEUE_HEAD(x) wait_queue_head_t x = { 0 }
        static inline void init_waitqueue_head(wait_queue_head_t *q) { q->wakes = 0; }
        static inline void wake_up(wait_queue_head_t *q) { q->wakes++; }
        static inline void wake_up_all(wait_queue_head_t *q) { q->wakes++; }
        static inline void wake_up_interruptible(wait_queue_head_t *q) { q->wakes++; }
        static inline void wake_up_interruptible_all(wait_queue_head_t *q) { q->wakes++; }
        #define wait_event(wq, cond) do { assert(cond); (void)(wq); } while (0)
        #define wait_event_timeout(wq, cond, t) ((cond) ? 1L : 0L)

        struct poll_table_struct;
        typedef struct poll_table_struct poll_table;
        static inline void poll_wait(void *filp, wait_queue_head_t *wq, poll_table *p) {
            (void)filp; (void)wq; (void)p;
        }

        struct work_struct;
        typedef void (*work_func_t)(struct work_struct *work);
        struct work_struct { work_func_t func; };
        struct delayed_work { struct work_struct work; };
        struct workqueue_struct { int id; };
        extern struct workqueue_struct *system_freezable_wq;
        #define INIT_WORK(w, f) do { (w)->func = (f); } while (0)
        #define INIT_DELAYED_WORK(dw, f) do { (dw)->work.func = (f); } while (0)
        #define DECLARE_WORK(n, f) struct work_struct n = { .func = (f) }
        #define DECLARE_DELAYED_WORK(n, f) struct delayed_work n = { .work = { .func = (f) } }
        static inline signed long schedule_timeout_uninterruptible(signed long timeout) {
            (void)timeout;
            return 0;
        }
        static inline struct delayed_work *to_delayed_work(struct work_struct *work) {
            return container_of(work, struct delayed_work, work);
        }

        enum hrtimer_restart { HRTIMER_NORESTART = 0, HRTIMER_RESTART = 1 };
        enum hrtimer_mode { HRTIMER_MODE_ABS = 0, HRTIMER_MODE_REL = 1 };
        #define CLOCK_MONOTONIC 1
        struct hrtimer {
            enum hrtimer_restart (*function)(struct hrtimer *);
            ktime_t expires;
            bool active;
        };
        static inline ktime_t ms_to_ktime(u64 ms) { return (ktime_t)(ms * NSEC_PER_MSEC); }
        static inline ktime_t ns_to_ktime(u64 ns) { return (ktime_t)ns; }
        static inline ktime_t ktime_set(const s64 secs, const unsigned long nsecs) {
            return secs * NSEC_PER_SEC + (ktime_t)nsecs;
        }
        static inline ktime_t ktime_get(void);
        static inline ktime_t ktime_sub(const ktime_t lhs, const ktime_t rhs) { return lhs - rhs; }
        static inline ktime_t ktime_add_us(const ktime_t kt, const u64 usec) {
            return kt + (ktime_t)(usec * NSEC_PER_USEC);
        }
        static inline bool ktime_after(const ktime_t cmp1, const ktime_t cmp2) { return cmp1 > cmp2; }
        static inline s64 ktime_to_ns(ktime_t kt) { return kt; }
        static inline s64 ktime_to_ms(ktime_t kt) { return kt / NSEC_PER_MSEC; }
        static inline u64 ktime_get_ns(void) { return (u64)ktime_get(); }
        static inline u64 ktime_get_mono_fast_ns(void) { return (u64)ktime_get(); }
        static inline u64 ktime_get_boottime_ns(void) { return (u64)ktime_get(); }

        /* ---- IDR / IDA ---- */
        #define MOCK_IDR_CAP 64
        struct idr { void *slots[MOCK_IDR_CAP]; };
        #define DEFINE_IDR(name) struct idr name = { { NULL } }
        static inline void idr_init(struct idr *idr) { memset(idr, 0, sizeof(*idr)); }
        static inline void idr_destroy(struct idr *idr) { (void)idr; }

        struct ida { u64 mask; };
        static inline void ida_init(struct ida *ida) { ida->mask = 0; }
        static inline void ida_destroy(struct ida *ida) { ida->mask = 0; }
        static inline int ida_alloc_range(struct ida *ida, unsigned int min_id, unsigned int max_id, gfp_t gfp) {
            (void)gfp;
            unsigned int hi = max_id >= 64 ? 63u : max_id;
            for (unsigned int i = min_id; i <= hi; i++) {
                if (!(ida->mask & (1ULL << i))) {
                    ida->mask |= (1ULL << i);
                    return (int)i;
                }
            }
            return -ENOSPC;
        }
        static inline void ida_free(struct ida *ida, unsigned int id) {
            if (id < 64) ida->mask &= ~(1ULL << id);
        }

        /* ---- Kernel structs (kobj, module, pages, sg, pci, dma-buf, miscdev, fs) ---- */
        struct kobject { struct kobject *parent; };
        struct module_kobject { struct kobject kobj; };
        struct module {
            int refs;
            struct module_kobject mkobj;
        };

        struct page {
            void *addr;
            u64 pfn;
            int refs;
        };
        struct scatterlist {
            dma_addr_t dma_address;
            unsigned int dma_length;
            unsigned int length;
            unsigned int offset;
            struct page *page;
        };
        struct sg_table {
            struct scatterlist *sgl;
            unsigned int nents;
            unsigned int orig_nents;
        };
        #define sg_dma_address(sg) ((sg)->dma_address)
        #define sg_dma_len(sg) ((sg)->dma_length)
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
            u16 vendor;
            u16 device;
            u32 class;
            int refs;
        };
        #define PCI_CLASS_MULTIMEDIA_HD_AUDIO 0x0403
        #define dev_is_pci(d) ((d) && (d)->bus == &pci_bus_type)
        #define to_pci_dev(d) container_of(d, struct pci_dev, dev)
        #define PCI_DEVFN(slot, func) ((((slot) & 0x1f) << 3) | ((func) & 0x07))
        #define PCI_SLOT(devfn) (((devfn) >> 3) & 0x1f)
        #define PCI_FUNC(devfn) ((devfn) & 0x07)
        static inline int pci_domain_nr(struct pci_bus *bus) { return bus ? bus->domain_nr : 0; }
        static inline struct pci_dev *pci_get_slot(struct pci_bus *bus, unsigned int devfn) {
            (void)bus; (void)devfn; return NULL;
        }
        static inline struct device *get_device(struct device *dev) {
            if (dev) dev->refs++;
            return dev;
        }
        static inline void put_device(struct device *dev) {
            if (dev && dev->refs > 0) dev->refs--;
        }
        static inline void pci_dev_put(struct pci_dev *pdev) {
            if (pdev && pdev->refs > 0) pdev->refs--;
        }

        #ifndef S_IFMT
        #define S_IFMT  0170000u
        #define S_IFCHR 0020000u
        #define S_ISCHR(m) (((m) & S_IFMT) == S_IFCHR)
        #endif
        struct inode {
            umode_t i_mode;
            unsigned int i_major;
        };
        static inline unsigned int imajor(const struct inode *inode) {
            return inode ? inode->i_major : 0;
        }
        struct file;
        struct file_operations {
            struct module *owner;
            int (*open)(struct inode *, struct file *);
            int (*release)(struct inode *, struct file *);
            __poll_t (*poll)(struct file *, poll_table *);
            long (*unlocked_ioctl)(struct file *, unsigned int, unsigned long);
            long (*compat_ioctl)(struct file *, unsigned int, unsigned long);
        };
        struct file {
            struct inode *f_inode;
            const struct file_operations *f_op;
            void *private_data;
            int refs;
        };
        static inline struct inode *file_inode(const struct file *f) { return f->f_inode; }
        struct miscdevice {
            int minor;
            const char *name;
            const struct file_operations *fops;
            umode_t mode;
        };

        struct dma_buf {
            size_t size;
            void *priv;
            int refs;
        };
        struct dma_buf_attachment {
            struct dma_buf *dmabuf;
            struct device *dev;
        };

        struct task_struct {
            char comm[16];
            int pid;
            int tgid;
        };

        /* ---- Shared Mock State ---- */
        #define MOCK_MAX_FDS 32
        #define MOCK_MAX_PAGES 64
        #define MOCK_MAX_IRQ_SLOTS 16

        struct nv_rs_modeset_callbacks;
        struct nv_rs_modeset_gpu_info;
        struct nv_rs_kms_gpu_caps;

        struct mock_irq_slot {
            bool used;
            u32 kind;
            u32 gpu_id;
            u32 head_or_dpy_mask;
            unsigned long callback_fn;
            unsigned long user_data;
        };

        struct mock_modeset_state {
            /* Lock / ref / alloc tracking */
            int active_mutex_locks;
            int active_spinlocks;
            int active_rwsem_reads;
            int active_rwsem_writes;
            int live_allocs;
            int total_page_allocs;
            int alloc_pages_calls;
            int total_mod_refs;
            int total_file_refs;
            int active_iomaps;
            int active_hrtimers;
            int active_rm_gpu_opens;
            int active_rm_bar1_maps;

            /* Time */
            unsigned long jiffies_val;
            ktime_t ktime_ns;

            /* Module & sysfs & miscdev */
            struct kobject modules_root_kobj;
            struct module this_mod;
            struct task_struct current_task;
            struct miscdevice *misc_devs[4];
            int misc_reg_count;
            int sysfs_link_created;
            int sysfs_link_removed;

            /* Registered callbacks from nvidia_rs_modeset */
            const struct nv_rs_modeset_callbacks *captured_rm_cbs;
            int (*captured_bar1_revoke_fn)(u32 gpu_id, u32 op, bool has_deadline, unsigned long deadline);
            int rm_get_ops_calls;
            u32 rm_get_ops_rc;
            bool rm_alloc_ok;
            u32 rm_root_alloc_calls;
            u32 rm_vidmem_alloc_calls;

            /* Mock GPUs & caps */
            u32 gpu_count;
            u32 gpu_ids[4];
            void *gpu_os_ptrs[4];
            u8 caps_display_present;
            u8 caps_is_gsp_rm;
            u8 caps_max_heads;
            u8 caps_max_sors;
            u8 caps_max_windows;
            u8 caps_page_kind;
            u8 caps_page_kind_gen;
            u8 caps_sector_layout;
            u32 caps_core_class;
            u32 caps_window_class;
            u64 caps_bar1_phys;
            u64 caps_bar1_size;

            /* Call counters & injections */
            int open_gpu_calls;
            u32 last_open_gpu_id;
            int close_gpu_calls;
            int open_gpu_rc;
            int vram_alloc_calls;
            int vram_free_calls;
            int vram_alloc_rc;
            u8  vram_bar1_mappable;
            u64 vram_static_bar1_phys;
            int bar1_map_calls;
            int bar1_unmap_calls;
            int bar1_map_rc;
            u64 next_bar1_cookie;
            int register_kms_pages_calls;
            int register_external_sgt_calls;
            int set_drm_master_calls;
            u32 last_drm_master_gpu;
            u32 last_drm_master_pid;
            u64 last_drm_master_start;
            int dma_alloc_calls;
            int dma_free_calls;
            int dma_park_calls;
            int sysmem_park_calls;

            /* IRQ callback slots */
            struct mock_irq_slot irq_slots[MOCK_MAX_IRQ_SLOTS];
            int irq_reg_rc;
            bool irq_arm_ret;
            struct hrtimer *last_hrtimer;

            /* Files / dmabufs for fget() */
            struct file *fds[MOCK_MAX_FDS];
            struct dma_buf *dmabuf_fds[MOCK_MAX_FDS];

            /* NVKMS Rust FFI tracking */
            int ownership_grab_calls;
            int ownership_release_calls;
            int ownership_rel_file_calls;
            u64 owner_file_id;
            u32 owner_dev_handle;
            int perm_grant_calls;
            int perm_revoke_calls;
            int state_rel_dev_calls;
            int state_rel_file_calls;
            int sg_alloc_calls;
            int sg_free_calls;
            u32 next_sg_handle;
            int force_validate_rc;

            /* Workqueues */
            struct work_struct *last_queued_work;
            struct delayed_work *last_delayed_work;
            bool run_work_inline;

            /* Pages */
            struct page pages[MOCK_MAX_PAGES];
            bool page_used[MOCK_MAX_PAGES];
            u8 page_mem[MOCK_MAX_PAGES][PAGE_SIZE];
        };

        extern struct mock_modeset_state M;
        #define THIS_MODULE (&M.this_mod)
        #define current (&M.current_task)
        #define jiffies (M.jiffies_val)

        static inline ktime_t ktime_get(void) { return M.ktime_ns; }
        static inline unsigned long msecs_to_jiffies(unsigned int m) { return m; }
        static inline bool time_after(unsigned long a, unsigned long b) { return (long)(b - a) < 0; }
        static inline bool time_after_eq(unsigned long a, unsigned long b) { return (long)(a - b) >= 0; }
        static inline void msleep(unsigned int ms) { M.jiffies_val += ms; }
        static inline void mdelay(unsigned int ms) { M.jiffies_val += ms; }
        static inline void udelay(unsigned int us) { (void)us; }
        static inline void usleep_range(unsigned long a, unsigned long b) { (void)a; (void)b; }
        static inline int task_pid_nr(struct task_struct *t) { return t->pid; }
        static inline int task_tgid_nr(struct task_struct *t) { return t->tgid; }
        static inline void get_random_bytes(void *buf, size_t n) {
            u8 *b = buf;
            for (size_t i = 0; i < n; i++) b[i] = (u8)(0x5au + i);
        }
        static inline u64 get_random_u64(void) { return 0x123456789abcdef0ULL; }
        static inline u32 get_random_u32(void) { return 0x12345678u; }
        static inline int pm_runtime_get_sync(struct device *d) { (void)d; return 0; }
        static inline int pm_runtime_resume_and_get(struct device *d) { (void)d; return 0; }
        static inline int pm_runtime_put_autosuspend(struct device *d) { (void)d; return 0; }
        static inline int pm_runtime_put(struct device *d) { (void)d; return 0; }

        void mock_modeset_reset(void);
        void mock_modeset_assert_clean(void);
        void mock_run_delayed_work(struct delayed_work *dwork);

        /* Kernel mock function declarations */
        void mutex_lock(struct mutex *m);
        int mutex_trylock(struct mutex *m);
        void mutex_unlock(struct mutex *m);
        bool mutex_is_locked(struct mutex *m);
        void spin_lock(spinlock_t *l);
        void spin_unlock(spinlock_t *l);
        void _spin_lock_irqsave(spinlock_t *l, unsigned long *f);
        void _spin_unlock_irqrestore(spinlock_t *l, unsigned long f);
        #define spin_lock_irqsave(l, f) _spin_lock_irqsave((l), &(f))
        #define spin_unlock_irqrestore(l, f) _spin_unlock_irqrestore((l), (f))
        void down_read(struct rw_semaphore *s);
        void up_read(struct rw_semaphore *s);
        void down_write(struct rw_semaphore *s);
        void up_write(struct rw_semaphore *s);

        void *kmalloc(size_t size, gfp_t gfp);
        void *kzalloc(size_t size, gfp_t gfp);
        void *kcalloc(size_t n, size_t size, gfp_t gfp);
        void *kmalloc_array(size_t n, size_t size, gfp_t gfp);
        void *kvmalloc(size_t size, gfp_t gfp);
        void *kvzalloc(size_t size, gfp_t gfp);
        void *kvmalloc_array(size_t n, size_t size, gfp_t gfp);
        void *kvcalloc(size_t n, size_t size, gfp_t gfp);
        void *vmalloc(unsigned long size);
        void *vzalloc(unsigned long size);
        void kfree(const void *p);
        void kvfree(const void *p);
        void vfree(const void *p);

        static inline int get_order(unsigned long size) {
            int order = 0;
            unsigned long pages = (size + PAGE_SIZE - 1UL) >> PAGE_SHIFT;
            while ((1UL << order) < pages) order++;
            return order;
        }
        struct page *alloc_page(gfp_t gfp);
        struct page *alloc_pages(gfp_t gfp, unsigned int order);
        void split_page(struct page *page, unsigned int order);
        void __free_page(struct page *page);
        void get_page(struct page *page);
        void put_page(struct page *page);
        void *page_address(const struct page *page);
        void *kmap_local_page(struct page *page);
        void kunmap_local(const void *addr);
        typedef struct { u64 pgprot; } pgprot_t;
        #define __pgprot(x) ((pgprot_t){ (x) })
        #define PAGE_KERNEL __pgprot(0x1ULL)
        static inline pgprot_t pgprot_writecombine(pgprot_t p) { return __pgprot(p.pgprot | 0x10ULL); }
        static inline pgprot_t pgprot_noncached(pgprot_t p) { return __pgprot(p.pgprot | 0x20ULL); }
        void *vmap(struct page **pages, unsigned int count, unsigned long flags, pgprot_t prot);
        void vunmap(const void *addr);
        #define VM_MAP 0x0004u
        void __iomem *ioremap(phys_addr_t phys, size_t size);
        void __iomem *ioremap_wc(phys_addr_t phys, size_t size);
        void iounmap(volatile void __iomem *addr);
        u32 readl(const volatile void __iomem *addr);
        void writel(u32 val, volatile void __iomem *addr);
        u32 ioread32(const void __iomem *addr);
        void iowrite32(u32 val, void __iomem *addr);

        bool try_module_get(struct module *m);
        void module_put(struct module *m);

        struct workqueue_struct *alloc_workqueue(const char *fmt, unsigned int flags, int max_active, ...);
        void destroy_workqueue(struct workqueue_struct *wq);
        bool queue_work(struct workqueue_struct *wq, struct work_struct *work);
        bool queue_delayed_work(struct workqueue_struct *wq, struct delayed_work *dwork, unsigned long delay);
        bool mod_delayed_work(struct workqueue_struct *wq, struct delayed_work *dwork, unsigned long delay);
        bool cancel_delayed_work(struct delayed_work *dwork);
        bool cancel_delayed_work_sync(struct delayed_work *dwork);
        bool flush_work(struct work_struct *work);
        void flush_workqueue(struct workqueue_struct *wq);
        bool cancel_work_sync(struct work_struct *work);

        void hrtimer_init(struct hrtimer *timer, int clock_id, enum hrtimer_mode mode);
        void hrtimer_start(struct hrtimer *timer, ktime_t tim, enum hrtimer_mode mode);
        int hrtimer_cancel(struct hrtimer *timer);
        int hrtimer_try_to_cancel(struct hrtimer *timer);
        u64 hrtimer_forward_now(struct hrtimer *timer, ktime_t interval);

        int idr_alloc(struct idr *idr, void *ptr, int start, int end, gfp_t gfp);
        void *idr_find(const struct idr *idr, unsigned long id);
        void *idr_remove(struct idr *idr, unsigned long id);

        int misc_register(struct miscdevice *misc);
        void misc_deregister(struct miscdevice *misc);
        int sysfs_create_link_nowarn(struct kobject *kobj, struct kobject *target, const char *name);
        void sysfs_remove_link(struct kobject *kobj, const char *name);

        size_t copy_from_user(void *to, const void __user *from, size_t n);
        size_t copy_to_user(void __user *to, const void *from, size_t n);
        struct file *fget(unsigned int fd);
        void fput(struct file *file);
        struct dma_buf *dma_buf_get(int fd);
        void dma_buf_put(struct dma_buf *dmabuf);
        struct dma_buf_attachment *dma_buf_attach(struct dma_buf *dmabuf, struct device *dev);
        void dma_buf_detach(struct dma_buf *dmabuf, struct dma_buf_attachment *attach);
        struct sg_table *dma_buf_map_attachment(struct dma_buf_attachment *attach, int dir);
        void dma_buf_unmap_attachment(struct dma_buf_attachment *attach, struct sg_table *sgt, int dir);
        int sg_alloc_table_from_pages(struct sg_table *sgt, struct page **pages,
                                      unsigned int n_pages, unsigned int offset,
                                      unsigned long size, gfp_t gfp);
        void sg_free_table(struct sg_table *sgt);
        int dma_map_sgtable(struct device *dev, struct sg_table *sgt, int dir, unsigned long attrs);
        void dma_unmap_sgtable(struct device *dev, struct sg_table *sgt, int dir, unsigned long attrs);
        void dma_sync_sgtable_for_device(struct device *dev, struct sg_table *sgt, int dir);
        void dma_sync_sgtable_for_cpu(struct device *dev, struct sg_table *sgt, int dir);

        #endif
        """
    ),
    "linux/atomic.h": '#include "mock_modeset_state.h"\n',
    "linux/bitmap.h": '#include "mock_modeset_state.h"\n',
    "linux/delay.h": '#include "mock_modeset_state.h"\n',
    "linux/dma-buf.h": '#include "mock_modeset_state.h"\n',
    "linux/dma-mapping.h": '#include "mock_modeset_state.h"\n',
    "linux/errno.h": '#include "mock_modeset_state.h"\n',
    "linux/file.h": '#include "mock_modeset_state.h"\n',
    "linux/fs.h": '#include "mock_modeset_state.h"\n',
    "linux/highmem.h": '#include "mock_modeset_state.h"\n',
    "linux/hrtimer.h": '#include "mock_modeset_state.h"\n',
    "linux/idr.h": '#include "mock_modeset_state.h"\n',
    "linux/io.h": '#include "mock_modeset_state.h"\n',
    "linux/ioctl.h": '#include "mock_modeset_state.h"\n',
    "linux/kernel.h": '#include "mock_modeset_state.h"\n',
    "linux/ktime.h": '#include "mock_modeset_state.h"\n',
    "linux/list.h": '#include "mock_modeset_state.h"\n',
    "linux/math64.h": '#include "mock_modeset_state.h"\n',
    "linux/miscdevice.h": '#include "mock_modeset_state.h"\n',
    "linux/mm.h": '#include "mock_modeset_state.h"\n',
    "linux/module.h": '#include "mock_modeset_state.h"\n',
    "linux/mutex.h": '#include "mock_modeset_state.h"\n',
    "linux/pci.h": '#include "mock_modeset_state.h"\n',
    "linux/pm_runtime.h": '#include "mock_modeset_state.h"\n',
    "linux/poll.h": '#include "mock_modeset_state.h"\n',
    "linux/printk.h": '#include "mock_modeset_state.h"\n',
    "linux/random.h": '#include "mock_modeset_state.h"\n',
    "linux/refcount.h": '#include "mock_modeset_state.h"\n',
    "linux/rwsem.h": '#include "mock_modeset_state.h"\n',
    "linux/scatterlist.h": '#include "mock_modeset_state.h"\n',
    "linux/slab.h": '#include "mock_modeset_state.h"\n',
    "linux/spinlock.h": '#include "mock_modeset_state.h"\n',
    "linux/string.h": '#include "mock_modeset_state.h"\n',
    "linux/sysfs.h": '#include "mock_modeset_state.h"\n',
    "linux/types.h": '#include "mock_modeset_state.h"\n',
    "linux/uaccess.h": '#include "mock_modeset_state.h"\n',
    "linux/version.h": '#include "mock_modeset_state.h"\n',
    "linux/vmalloc.h": '#include "mock_modeset_state.h"\n',
    "linux/wait.h": '#include "mock_modeset_state.h"\n',
    "linux/workqueue.h": '#include "mock_modeset_state.h"\n',
    "uapi/drm/drm_mode.h": '#include "mock_modeset_state.h"\n',
}

MOCK_SUPPORT_C = textwrap.dedent(
    r"""
    #include "mock_modeset_state.h"
    #include "nv_rs_kms_abi.h"

    struct mock_modeset_state M;
    struct bus_type pci_bus_type = { .name = "pci" };
    static struct workqueue_struct g_kms_wq = { 1 };
    struct workqueue_struct *system_freezable_wq = &g_kms_wq;
    static struct work_struct *g_pending_works[32];
    static int g_pending_work_count = 0;
    static struct delayed_work *g_pending_dworks[16];
    static int g_pending_dwork_count = 0;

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

    void mock_modeset_reset(void)
    {
        memset(&M, 0, sizeof(M));
        M.jiffies_val = 1000;
        M.ktime_ns = 1000000000LL;
        M.this_mod.mkobj.kobj.parent = &M.modules_root_kobj;
        snprintf(M.current_task.comm, sizeof(M.current_task.comm), "modeset_test");
        M.current_task.pid = 777;
        M.current_task.tgid = 777;
        M.gpu_count = 1;
        M.gpu_ids[0] = 0x101u;
        M.caps_display_present = 1;
        M.caps_is_gsp_rm = 0;
        M.caps_max_heads = 2;
        M.caps_max_sors = 2;
        M.caps_max_windows = 2;
        M.caps_page_kind = 0xfe;
        M.caps_page_kind_gen = 2;
        M.caps_sector_layout = 1;
        M.caps_core_class = 0xc97du;
        M.caps_window_class = 0xc97eu;
        M.caps_bar1_phys = 0xe0000000ULL;
        M.caps_bar1_size = 0x10000000ULL;
        M.vram_bar1_mappable = 1;
        M.vram_static_bar1_phys = 0;
        M.next_bar1_cookie = 100;
        M.next_sg_handle = 500;
        M.irq_arm_ret = true;
        M.run_work_inline = true;
        for (int i = 0; i < MOCK_MAX_PAGES; i++) {
            M.pages[i].addr = M.page_mem[i];
            M.pages[i].pfn = 0x40000ULL + (u64)i;
            M.pages[i].refs = 0;
            M.page_used[i] = false;
        }
        g_pending_work_count = 0;
        g_pending_dwork_count = 0;
    }

    void mock_modeset_assert_clean(void)
    {
        assert(M.active_mutex_locks == 0);
        assert(M.active_spinlocks == 0);
        assert(M.active_rwsem_reads == 0);
        assert(M.active_rwsem_writes == 0);
        assert(M.total_page_allocs == 0);
        assert(M.total_mod_refs == 0);
        assert(M.total_file_refs == 0);
        assert(M.active_iomaps == 0);
        assert(M.active_hrtimers == 0);
        assert(M.active_rm_gpu_opens == 0);
        assert(M.active_rm_bar1_maps == 0);
        for (int i = 0; i < MOCK_MAX_IRQ_SLOTS; i++)
            assert(!M.irq_slots[i].used);
        assert(M.live_allocs == 0);
        assert(g_pending_work_count == 0);
        assert(g_pending_dwork_count == 0);
    }

    /* ---- Locks & Rwsem ---- */
    void mutex_lock(struct mutex *m) { assert(m->locked == 0); m->locked = 1; M.active_mutex_locks++; }
    int mutex_trylock(struct mutex *m) { if (m->locked) return 0; m->locked = 1; M.active_mutex_locks++; return 1; }
    void mutex_unlock(struct mutex *m) { assert(m->locked == 1); m->locked = 0; M.active_mutex_locks--; drain_pending_works(); }
    bool mutex_is_locked(struct mutex *m) { return m->locked != 0; }
    void spin_lock(spinlock_t *l) { assert(l->locked == 0); l->locked = 1; M.active_spinlocks++; }
    void spin_unlock(spinlock_t *l) { assert(l->locked == 1); l->locked = 0; M.active_spinlocks--; drain_pending_works(); }
    void _spin_lock_irqsave(spinlock_t *l, unsigned long *f) { *f = 0; spin_lock(l); }
    void _spin_unlock_irqrestore(spinlock_t *l, unsigned long f) { (void)f; spin_unlock(l); }
    void down_read(struct rw_semaphore *s) { assert(s->writer == 0); s->readers++; M.active_rwsem_reads++; }
    void up_read(struct rw_semaphore *s) { assert(s->readers > 0); s->readers--; M.active_rwsem_reads--; }
    void down_write(struct rw_semaphore *s) { assert(s->readers == 0 && s->writer == 0); s->writer = 1; M.active_rwsem_writes++; }
    void up_write(struct rw_semaphore *s) { assert(s->writer == 1); s->writer = 0; M.active_rwsem_writes--; }

    /* ---- Memory & Pages & I/O ---- */
    void *kmalloc(size_t size, gfp_t gfp) { return kzalloc(size, gfp); }
    void *kzalloc(size_t size, gfp_t gfp) {
        (void)gfp;
        void *p = calloc(1, size ? size : 1);
        if (p) M.live_allocs++;
        return p;
    }
    void *kcalloc(size_t n, size_t size, gfp_t gfp) { return kzalloc(n * size, gfp); }
    void *kmalloc_array(size_t n, size_t size, gfp_t gfp) { return kzalloc(n * size, gfp); }
    void *kvmalloc(size_t size, gfp_t gfp) { return kzalloc(size, gfp); }
    void *kvzalloc(size_t size, gfp_t gfp) { return kzalloc(size, gfp); }
    void *kvmalloc_array(size_t n, size_t size, gfp_t gfp) { return kzalloc(n * size, gfp); }
    void *kvcalloc(size_t n, size_t size, gfp_t gfp) { return kzalloc(n * size, gfp); }
    void *vmalloc(unsigned long size) { return kzalloc(size, GFP_KERNEL); }
    void *vzalloc(unsigned long size) { return kzalloc(size, GFP_KERNEL); }
    void kfree(const void *p) {
        if (!p) return;
        assert(M.live_allocs > 0);
        M.live_allocs--;
        free((void *)p);
    }
    void kvfree(const void *p) { kfree(p); }
    void vfree(const void *p) { kfree(p); }

    struct page *alloc_pages(gfp_t gfp, unsigned int order) {
        (void)gfp;
        M.alloc_pages_calls++;
        if (order > 6) return NULL;
        int n = 1 << order;
        for (int i = 0; i <= MOCK_MAX_PAGES - n; i++) {
            bool ok = true;
            for (int j = 0; j < n; j++) {
                if (M.page_used[i + j]) { ok = false; break; }
            }
            if (ok) {
                for (int j = 0; j < n; j++) {
                    M.page_used[i + j] = true;
                    M.pages[i + j].refs = 1;
                    memset(M.page_mem[i + j], 0, PAGE_SIZE);
                    M.total_page_allocs++;
                }
                return &M.pages[i];
            }
        }
        return NULL;
    }
    void split_page(struct page *page, unsigned int order) { (void)page; (void)order; }
    struct page *alloc_page(gfp_t gfp) { return alloc_pages(gfp, 0); }
    void __free_page(struct page *page) {
        if (!page) return;
        int idx = (int)(page - M.pages);
        assert(idx >= 0 && idx < MOCK_MAX_PAGES);
        assert(M.page_used[idx] && page->refs > 0);
        page->refs--;
        if (page->refs == 0) {
            M.page_used[idx] = false;
            M.total_page_allocs--;
        }
    }
    void get_page(struct page *page) { assert(page && page->refs > 0); page->refs++; }
    void put_page(struct page *page) { __free_page(page); }
    void *page_address(const struct page *page) { return page ? page->addr : NULL; }
    void *kmap_local_page(struct page *page) { return page ? page->addr : NULL; }
    void kunmap_local(const void *addr) { (void)addr; }
    void *vmap(struct page **pages, unsigned int count, unsigned long flags, pgprot_t prot) {
        (void)count; (void)flags; (void)prot;
        return pages && pages[0] ? pages[0]->addr : NULL;
    }
    void vunmap(const void *addr) { (void)addr; }
    void __iomem *ioremap(phys_addr_t phys, size_t size) {
        (void)phys;
        void *p = kzalloc(size ? size : PAGE_SIZE, GFP_KERNEL);
        if (p) M.active_iomaps++;
        return p;
    }
    void __iomem *ioremap_wc(phys_addr_t phys, size_t size) { return ioremap(phys, size); }
    void iounmap(volatile void __iomem *addr) {
        if (!addr) return;
        assert(M.active_iomaps > 0);
        M.active_iomaps--;
        kfree((const void *)addr);
    }
    u32 readl(const volatile void __iomem *addr) { return *(const volatile u32 *)addr; }
    void writel(u32 val, volatile void __iomem *addr) { *(volatile u32 *)addr = val; }
    u32 ioread32(const void __iomem *addr) { return *(const volatile u32 *)addr; }
    void iowrite32(u32 val, void __iomem *addr) { *(volatile u32 *)addr = val; }

    bool try_module_get(struct module *m) { m->refs++; M.total_mod_refs++; return true; }
    void module_put(struct module *m) { assert(m->refs > 0); m->refs--; M.total_mod_refs--; }

    /* ---- Workqueues & Hrtimers ---- */
    struct workqueue_struct *alloc_workqueue(const char *fmt, unsigned int flags, int max_active, ...) {
        (void)fmt; (void)flags; (void)max_active;
        return &g_kms_wq;
    }
    void destroy_workqueue(struct workqueue_struct *wq) { (void)wq; drain_pending_works(); }
    bool queue_work(struct workqueue_struct *wq, struct work_struct *work) {
        (void)wq;
        M.last_queued_work = work;
        if (M.run_work_inline && work && work->func) {
            if (M.active_spinlocks > 0 || M.active_mutex_locks > 0) {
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
        }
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
    bool mod_delayed_work(struct workqueue_struct *wq, struct delayed_work *dwork, unsigned long delay) {
        (void)wq; (void)delay;
        bool was_pending = pending_dwork_add(dwork);
        M.last_delayed_work = dwork;
        return was_pending;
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
    void flush_workqueue(struct workqueue_struct *wq) { (void)wq; drain_pending_works(); }
    bool cancel_work_sync(struct work_struct *work) { (void)work; return false; }

    void hrtimer_init(struct hrtimer *timer, int clock_id, enum hrtimer_mode mode) {
        (void)clock_id; (void)mode;
        memset(timer, 0, sizeof(*timer));
    }
    void hrtimer_start(struct hrtimer *timer, ktime_t tim, enum hrtimer_mode mode) {
        (void)mode;
        if (!timer->active) {
            timer->active = true;
            M.active_hrtimers++;
        }
        timer->expires = tim;
        M.last_hrtimer = timer;
    }
    int hrtimer_cancel(struct hrtimer *timer) {
        if (timer->active) {
            timer->active = false;
            assert(M.active_hrtimers > 0);
            M.active_hrtimers--;
            return 1;
        }
        return 0;
    }
    int hrtimer_try_to_cancel(struct hrtimer *timer) { return hrtimer_cancel(timer); }
    u64 hrtimer_forward_now(struct hrtimer *timer, ktime_t interval) {
        timer->expires = M.ktime_ns + interval;
        return 1;
    }

    /* ---- IDR ---- */
    int idr_alloc(struct idr *idr, void *ptr, int start, int end, gfp_t gfp) {
        (void)gfp;
        int hi = (end <= 0 || end > MOCK_IDR_CAP) ? MOCK_IDR_CAP : end;
        for (int i = start < 0 ? 0 : start; i < hi; i++) {
            if (!idr->slots[i]) {
                idr->slots[i] = ptr;
                return i;
            }
        }
        return -ENOSPC;
    }
    void *idr_find(const struct idr *idr, unsigned long id) {
        if (id >= MOCK_IDR_CAP) return NULL;
        return idr->slots[id];
    }
    void *idr_remove(struct idr *idr, unsigned long id) {
        if (id >= MOCK_IDR_CAP) return NULL;
        void *p = idr->slots[id];
        idr->slots[id] = NULL;
        return p;
    }

    /* ---- Miscdev & Sysfs & User I/O & Files ---- */
    int misc_register(struct miscdevice *misc) {
        assert(M.misc_reg_count < 4);
        M.misc_devs[M.misc_reg_count++] = misc;
        return 0;
    }
    void misc_deregister(struct miscdevice *misc) {
        for (int i = 0; i < M.misc_reg_count; i++) {
            if (M.misc_devs[i] == misc) {
                M.misc_devs[i] = M.misc_devs[--M.misc_reg_count];
                return;
            }
        }
        assert(0 && "misc_deregister unknown device");
    }
    int sysfs_create_link_nowarn(struct kobject *kobj, struct kobject *target, const char *name) {
        (void)kobj; (void)target; (void)name;
        M.sysfs_link_created++;
        return 0;
    }
    void sysfs_remove_link(struct kobject *kobj, const char *name) {
        (void)kobj; (void)name;
        M.sysfs_link_removed++;
    }
    size_t copy_from_user(void *to, const void __user *from, size_t n) {
        if (!from) return n;
        memcpy(to, from, n);
        return 0;
    }
    size_t copy_to_user(void __user *to, const void *from, size_t n) {
        if (!to) return n;
        memcpy(to, from, n);
        return 0;
    }
    struct file *fget(unsigned int fd) {
        if (fd >= MOCK_MAX_FDS || !M.fds[fd]) return NULL;
        M.fds[fd]->refs++;
        M.total_file_refs++;
        return M.fds[fd];
    }
    void fput(struct file *file) {
        if (!file) return;
        assert(file->refs > 0 && M.total_file_refs > 0);
        file->refs--;
        M.total_file_refs--;
    }
    struct dma_buf *dma_buf_get(int fd) {
        if (fd < 0 || fd >= MOCK_MAX_FDS || !M.dmabuf_fds[fd]) return ERR_PTR(-EBADF);
        M.dmabuf_fds[fd]->refs++;
        return M.dmabuf_fds[fd];
    }
    void dma_buf_put(struct dma_buf *dmabuf) {
        if (!dmabuf) return;
        assert(dmabuf->refs > 0);
        dmabuf->refs--;
    }
    struct dma_buf_attachment *dma_buf_attach(struct dma_buf *dmabuf, struct device *dev) {
        struct dma_buf_attachment *a = kzalloc(sizeof(*a), GFP_KERNEL);
        if (!a) return ERR_PTR(-ENOMEM);
        a->dmabuf = dmabuf;
        a->dev = dev;
        return a;
    }
    void dma_buf_detach(struct dma_buf *dmabuf, struct dma_buf_attachment *attach) {
        (void)dmabuf;
        kfree(attach);
    }
    struct sg_table *dma_buf_map_attachment(struct dma_buf_attachment *attach, int dir) {
        (void)attach; (void)dir;
        struct sg_table *sgt = kzalloc(sizeof(*sgt), GFP_KERNEL);
        sgt->sgl = kzalloc(sizeof(struct scatterlist), GFP_KERNEL);
        sgt->nents = 1;
        sgt->orig_nents = 1;
        sgt->sgl[0].dma_address = 0x70000000ULL;
        sgt->sgl[0].dma_length = PAGE_SIZE;
        return sgt;
    }
    void dma_buf_unmap_attachment(struct dma_buf_attachment *attach, struct sg_table *sgt, int dir) {
        (void)attach; (void)dir;
        if (sgt) { kfree(sgt->sgl); kfree(sgt); }
    }
    int sg_alloc_table_from_pages(struct sg_table *sgt, struct page **pages,
                                  unsigned int n_pages, unsigned int offset,
                                  unsigned long size, gfp_t gfp) {
        (void)offset; (void)size; (void)gfp;
        sgt->sgl = kzalloc(sizeof(struct scatterlist) * n_pages, GFP_KERNEL);
        if (!sgt->sgl) return -ENOMEM;
        sgt->nents = n_pages;
        sgt->orig_nents = n_pages;
        for (unsigned int i = 0; i < n_pages; i++) {
            sgt->sgl[i].page = pages[i];
            sgt->sgl[i].dma_address = pages[i]->pfn << PAGE_SHIFT;
            sgt->sgl[i].dma_length = PAGE_SIZE;
            sgt->sgl[i].length = PAGE_SIZE;
        }
        return 0;
    }
    void sg_free_table(struct sg_table *sgt) {
        if (sgt && sgt->sgl) { kfree(sgt->sgl); sgt->sgl = NULL; }
    }
    int dma_map_sgtable(struct device *dev, struct sg_table *sgt, int dir, unsigned long attrs) {
        (void)dev; (void)sgt; (void)dir; (void)attrs; return 0;
    }
    void dma_unmap_sgtable(struct device *dev, struct sg_table *sgt, int dir, unsigned long attrs) {
        (void)dev; (void)sgt; (void)dir; (void)attrs;
    }
    void dma_sync_sgtable_for_device(struct device *dev, struct sg_table *sgt, int dir) {
        (void)dev; (void)sgt; (void)dir;
    }
    void dma_sync_sgtable_for_cpu(struct device *dev, struct sg_table *sgt, int dir) {
        (void)dev; (void)sgt; (void)dir;
    }

    /* ---- nvidia_rs.ko exports ---- */
    u16 nv_rs_device_file_initial_mode(void) { return 0666; }
    void nv_rs_trace_emit_line(u32 cat, const char *fmt, ...) { (void)cat; (void)fmt; }
    void nv_rs_trace_fail(const char *module, const char *func, s64 value, u32 budget_ms) {
        (void)module; (void)func; (void)value; (void)budget_ms;
    }
    void nv_rs_trace_semsurf(u32 kind, u64 obj, u64 index, u64 a, u64 b, s32 status) {
        (void)kind; (void)obj; (void)index; (void)a; (void)b; (void)status;
    }
    bool nv_rs_modeset_dma_gpu_stop_confirmed(u32 gpu_id) { (void)gpu_id; return true; }
    bool nv_rs_modeset_gpu_quarantined(u32 gpu_id) { (void)gpu_id; return false; }
    bool nv_rs_modeset_dma_gpu_session_stop_confirmed(u32 gpu_id, u64 sid) { (void)gpu_id; (void)sid; return true; }
    u64 nv_rs_modeset_dma_gpu_current_session(u32 gpu_id) { (void)gpu_id; return 1; }
    bool nv_rs_modeset_save_disp_instmem(u32 gpu_id, u32 cfg, u32 addr) {
        (void)gpu_id; (void)cfg; (void)addr; return true;
    }
    bool nv_rs_modeset_get_disp_instmem(u32 gpu_id, u32 *out_cfg, u32 *out_addr) {
        (void)gpu_id; (void)out_cfg; (void)out_addr; return false;
    }
    void nv_rs_irq_stats_dump(void) {}

    u32 nv_rs_modeset_get_rm_ops(void *rm_ops) {
        (void)rm_ops;
        M.rm_get_ops_calls++;
        return M.rm_get_ops_rc;
    }
    int nv_rs_modeset_alloc_stack(void **sp) { *sp = (void *)0x1234UL; return 0; }
    void nv_rs_modeset_free_stack(void *sp) { (void)sp; }
    u32 nv_rs_modeset_enumerate_gpus(void *gpu_info) {
        struct nv_rs_modeset_gpu_info *infos = gpu_info;
        for (u32 i = 0; i < M.gpu_count; i++) {
            memset(&infos[i], 0, sizeof(infos[i]));
            infos[i].gpu_id = M.gpu_ids[i];
            infos[i].pci_info.bus = (u8)(0x10 + i);
            infos[i].os_device_ptr = M.gpu_os_ptrs[i];
        }
        return M.gpu_count;
    }
    int nv_rs_modeset_open_gpu(u32 gpu_id, void *sp) {
        (void)sp;
        M.open_gpu_calls++;
        M.last_open_gpu_id = gpu_id;
        if (M.open_gpu_rc == 0)
            M.active_rm_gpu_opens++;
        return M.open_gpu_rc;
    }
    static int lendable_opens;
    void nv_rs_rmapi_kernel_open_lendable(u32 gpu_id, bool lendable) {
        (void)gpu_id;
        assert(M.active_rm_gpu_opens > 0);
        lendable_opens += lendable ? 1 : -1;
        assert(lendable_opens >= 0);
    }
    void nv_rs_modeset_close_gpu(u32 gpu_id, void *sp) {
        (void)gpu_id; (void)sp;
        assert(M.active_rm_gpu_opens > 0);
        M.active_rm_gpu_opens--;
        M.close_gpu_calls++;
    }
    void nv_rs_modeset_op(void *sp, void *ops_cmd) {
        (void)sp;
        u32 op = *(const u32 *)ops_cmd;
        if (op == NV_RS_RM_OP_FREE) {
            struct nv_rs_rm_free_cmd *c = ops_cmd;
            c->status = 0; /* NV_OK */
        } else if (op == 0x15u /* NV_RM_OP_ALLOC */) {
            struct {
                u32 op, pad, h_root, h_parent, h_new, h_class;
                u64 p_alloc_params, p_rights_requested;
                u32 params_size, flags, status, pad2;
            } *c = ops_cmd;
            if (c->h_class == 0x0000u) {
                c->h_new = 0xc1000001u + M.rm_root_alloc_calls++;
                c->status = 0;
            } else if (M.rm_alloc_ok) {
                if (c->h_class == 0x0040u && c->p_alloc_params && c->params_size >= 0x58u) {
                    u8 *mp = (u8 *)(uintptr_t)c->p_alloc_params;
                    u64 off = 0x200000ULL * (u64)(++M.rm_vidmem_alloc_calls);
                    memcpy(mp + 0x50, &off, sizeof(off));
                }
                c->status = 0;
            } else {
                c->status = 0x56u; /* NV_ERR_NOT_SUPPORTED */
            }
        } else if (op == 0x36u /* NV_RM_OP_CONTROL */) {
            struct {
                u32 op, pad, h_client, h_object, cmd, flags;
                u64 params;
                u32 params_size, status;
            } *c = ops_cmd;
            if (c->cmd == 0x00000205u && c->params && c->params_size >= 16u) {
                u32 *id_info = (u32 *)(uintptr_t)c->params;
                c->status = 0x57u; /* NV_ERR_OBJECT_NOT_FOUND */
                for (u32 i = 0; i < M.gpu_count; i++) {
                    if (M.gpu_ids[i] == id_info[0]) {
                        id_info[2] = i;
                        id_info[3] = 0;
                        c->status = 0;
                        break;
                    }
                }
            } else {
                c->status = 0x56u; /* NV_ERR_NOT_SUPPORTED */
            }
        } else if (op == 0x37u /* NV_RM_OP_DUP_OBJECT */) {
            struct {
                u32 op, pad, h_client, h_parent, h_object;
                u32 h_client_src, h_object_src, flags, status, pad2;
            } *c = ops_cmd;
            c->status = 0;
        }
    }
    int nv_rs_modeset_set_callbacks(const void *cb) {
        M.captured_rm_cbs = cb;
        return 0;
    }
    int nv_rs_modeset_query_gpu_caps(u32 gpu_id, void *out_caps) {
        struct nv_rs_kms_gpu_caps *c = out_caps;
        memset(c, 0, sizeof(*c));
        c->gpu_id = gpu_id;
        c->display_present = M.caps_display_present;
        c->is_gsp_rm = M.caps_is_gsp_rm;
        c->max_heads = M.caps_max_heads;
        c->max_sors = M.caps_max_sors;
        c->max_windows = M.caps_max_windows;
        c->generic_page_kind = M.caps_page_kind;
        c->page_kind_generation = M.caps_page_kind_gen;
        c->sector_layout = M.caps_sector_layout;
        c->core_channel_class = M.caps_core_class;
        c->window_channel_class = M.caps_window_class;
        c->bar1_phys = M.caps_bar1_phys;
        c->bar1_size = M.caps_bar1_size;
        c->os_device_ptr = M.gpu_os_ptrs[0];
        return 0;
    }
    int nv_rs_modeset_query_bound_gpu_caps(u32 gpu_id, void *out_caps) {
        return nv_rs_modeset_query_gpu_caps(gpu_id, out_caps);
    }
    int nv_rs_modeset_register_irq_callback(u32 kind, u32 gpu_id, u32 head_or_dpy_mask,
                                            u32 rg_line_num, unsigned long callback_fn,
                                            unsigned long user_data, bool *out_armed) {
        (void)rg_line_num;
        if (M.irq_reg_rc < 0) return M.irq_reg_rc;
        for (int i = 1; i < MOCK_MAX_IRQ_SLOTS; i++) {
            if (!M.irq_slots[i].used) {
                M.irq_slots[i].used = true;
                M.irq_slots[i].kind = kind;
                M.irq_slots[i].gpu_id = gpu_id;
                M.irq_slots[i].head_or_dpy_mask = head_or_dpy_mask;
                M.irq_slots[i].callback_fn = callback_fn;
                M.irq_slots[i].user_data = user_data;
                if (out_armed) *out_armed = M.irq_arm_ret;
                return i;
            }
        }
        return -ENOSPC;
    }
    bool nv_rs_modeset_unregister_irq_callback(u32 slot) {
        if (slot < MOCK_MAX_IRQ_SLOTS && M.irq_slots[slot].used) {
            M.irq_slots[slot].used = false;
            return true;
        }
        return false;
    }
    int nv_rs_modeset_rearm_vblank_intr(u32 gpu_id, u32 head) { (void)gpu_id; (void)head; return 0; }
    int nv_rs_modeset_vram_alloc(u32 gpu_id, u64 size, u64 align, u32 flags,
                                 struct nv_rs_modeset_vram_alloc *out) {
        (void)gpu_id; (void)align; (void)flags;
        M.vram_alloc_calls++;
        if (M.vram_alloc_rc) return M.vram_alloc_rc;
        memset(out, 0, sizeof(*out));
        out->vram_offset = 0x100000ULL * (u64)M.vram_alloc_calls;
        out->bar1_phys = M.vram_static_bar1_phys;
        out->size = size;
        out->token = 0x7000ULL + (u64)M.vram_alloc_calls;
        out->pte_kind = 0xfe;
        out->bar1_mappable = M.vram_bar1_mappable;
        return 0;
    }
    void nv_rs_modeset_vram_free(u32 gpu_id, u64 token) {
        (void)gpu_id; (void)token;
        M.vram_free_calls++;
    }
    int nv_rs_modeset_vram_bar1_info(u32 gpu_id, u64 vram_offset, u64 size, u64 *out_bar1_phys) {
        (void)gpu_id; (void)vram_offset; (void)size;
        if (M.vram_static_bar1_phys) {
            *out_bar1_phys = M.vram_static_bar1_phys;
            return 0;
        }
        return -ENOENT;
    }
    int nv_rs_modeset_bar1_map(u32 gpu_id, u64 vram_offset, u64 size,
                               u64 *out_bar1_phys, u64 *out_cookie) {
        (void)gpu_id; (void)size;
        M.bar1_map_calls++;
        if (M.bar1_map_rc) return M.bar1_map_rc;
        *out_bar1_phys = 0xe1000000ULL + vram_offset;
        *out_cookie = M.next_bar1_cookie++;
        M.active_rm_bar1_maps++;
        return 0;
    }
    void nv_rs_modeset_bar1_unmap(u32 gpu_id, u64 cookie) {
        (void)gpu_id; (void)cookie;
        assert(M.active_rm_bar1_maps > 0);
        M.active_rm_bar1_maps--;
        M.bar1_unmap_calls++;
    }
    void nv_rs_modeset_register_bar1_revoke(int (*fn)(u32 gpu_id, u32 op, bool has_deadline, unsigned long deadline)) {
        M.captured_bar1_revoke_fn = fn;
    }
    int nv_rs_modeset_query_rm_mem(u32 h_client, u32 h_memory, struct nv_rs_modeset_vram_alloc *out) {
        (void)h_client; (void)h_memory; (void)out; return -ENOENT;
    }
    int nv_rs_modeset_import_rm_file(u32 h_client, struct file *filp, u32 h_parent, u32 *h_object) {
        (void)h_client; (void)filp; (void)h_parent; (void)h_object; return -ENOENT;
    }
    int nv_rs_modeset_acquire_rm_sysmem_pages_v2(u32 h_client, u32 h_memory,
                                                 struct page ***out_pages, u32 *out_page_count,
                                                 u64 *out_size, u32 *out_cache, u64 *out_pin_token) {
        (void)h_client; (void)h_memory; (void)out_pages; (void)out_page_count;
        (void)out_size; (void)out_cache; (void)out_pin_token;
        return -ENOENT;
    }
    int nv_rs_modeset_read_semsurf(u32 h_client, u32 h_semsurf, u64 index, u64 *out_value) {
        (void)h_client; (void)h_semsurf; (void)index; (void)out_value; return -ENOENT;
    }
    int nv_rs_rmapi_register_kms_pages(u32 client, u32 device, u32 handle,
                                       u32 gpu_id, struct page *const *pages, u32 page_count) {
        (void)client; (void)device; (void)handle; (void)gpu_id; (void)pages; (void)page_count;
        M.register_kms_pages_calls++;
        return 0;
    }
    int nv_rs_rmapi_register_external_sgt(u32 client, u32 device, u32 handle, u32 gpu_id,
                                          const struct sg_table *sgt, u64 size,
                                          void (*release_fn)(void *), void *release_priv,
                                          struct module *release_owner) {
        (void)client; (void)device; (void)handle; (void)gpu_id; (void)sgt; (void)size;
        M.register_external_sgt_calls++;
        if (release_fn) release_fn(release_priv);
        if (release_owner) module_put(release_owner);
        return 0;
    }
    void nv_rs_rmapi_os_release_kms_pages(u64 token) { (void)token; }
    int nv_rs_modeset_dma_alloc(u32 gpu_id, u64 size, struct nv_rs_modeset_dma_buf *out) {
        (void)gpu_id;
        M.dma_alloc_calls++;
        memset(out, 0, sizeof(*out));
        out->cpu_va = kzalloc(size ? size : PAGE_SIZE, GFP_KERNEL);
        out->dma_addr = 0x80000000ULL;
        out->size = size;
        out->os_handle = out->cpu_va;
        return out->cpu_va ? 0 : -ENOMEM;
    }
    void nv_rs_modeset_dma_free(struct nv_rs_modeset_dma_buf *buf) {
        M.dma_free_calls++;
        kfree(buf->os_handle);
        memset(buf, 0, sizeof(*buf));
    }
    void nv_rs_modeset_dma_park(struct nv_rs_modeset_dma_buf *buf, u32 gpu_id, u32 h_client) {
        (void)gpu_id; (void)h_client;
        M.dma_park_calls++;
        kfree(buf->os_handle);
        memset(buf, 0, sizeof(*buf));
    }
    u32 nv_rs_modeset_dma_reclaim(u32 gpu_id) { (void)gpu_id; return 0; }
    void nv_rs_modeset_dma_release_client(u32 gpu_id, u64 session_id, u32 h_client) { (void)gpu_id; (void)session_id; (void)h_client; }
    void nv_rs_modeset_sysmem_park(struct nv_rs_modeset_sysmem_park *p, u32 gpu_id, u32 h_client) {
        (void)p; (void)gpu_id; (void)h_client;
        M.sysmem_park_calls++;
    }
    u32 nv_rs_modeset_gsp_register_mem(u32 g, u32 c, u32 d, u32 m, u32 cl, u64 pa, u64 sz, u32 pk, u32 fl) {
        (void)g; (void)c; (void)d; (void)m; (void)cl; (void)pa; (void)sz; (void)pk; (void)fl; return 0;
    }
    u32 nv_rs_modeset_gsp_alloc_ctxdma(u32 g, u32 c, u32 d, u32 sd, u32 h, u32 m, u32 fl, u64 o, u64 l) {
        (void)g; (void)c; (void)d; (void)sd; (void)h; (void)m; (void)fl; (void)o; (void)l; return 0;
    }
    u32 nv_rs_modeset_gsp_bind_ctxdma(u32 g, u32 c, u32 ch, u32 h) {
        (void)g; (void)c; (void)ch; (void)h; return 0;
    }
    u32 nv_rs_modeset_gsp_detach_pushbuf(u32 g, u32 c, u32 cl, u32 inst) {
        (void)g; (void)c; (void)cl; (void)inst; return 0;
    }
    void nv_rs_gpu_nice_set_drm_master(u32 gpu_id, u32 pid, u64 start_time) {
        M.set_drm_master_calls++;
        M.last_drm_master_gpu = gpu_id;
        M.last_drm_master_pid = pid;
        M.last_drm_master_start = start_time;
    }
    int nv_rs_modeset_plan_dp_dsc(const u8 *a, u32 b, const u8 *c, u32 d, const void *e, void *f) {
        (void)a; (void)b; (void)c; (void)d; (void)e; (void)f; return -EOPNOTSUPP;
    }
    int nv_rs_modeset_calc_dp_sst_watermark(const u8 *a, u32 b, u32 c, u32 d, u64 e, u32 f, u32 g, u32 h,
                                            u32 *tu, u32 *wm, u32 *hb, u32 *vb) {
        (void)a; (void)b; (void)c; (void)d; (void)e; (void)f; (void)g; (void)h;
        *tu = 32; *wm = 8; *hb = 64; *vb = 64; return 0;
    }
    unsigned int nv_rs_modeset_audio_dynamic_power_get(struct pci_dev *h, struct device **d, unsigned int m) {
        (void)h; (void)d; (void)m; return 0;
    }
    void nv_rs_modeset_audio_dynamic_power_put(struct device **d, unsigned int c) { (void)d; (void)c; }

    /* ---- Rust NVKMS validator & state FFI mocks ---- */
    u32 nv_rs_nvkms_param_size_580(u32 cmd) {
        static const u32 sizes[66] = {
            1512u, 8u, 172u, 44u, 20u, 92u, 37160u, 720u, 640u, 171936u,
            52u, 20u, 72u, 20u, 36u, 3112u, 20u, 152u, 16u, 16u,
            12u, 12u, 32u, 24u, 40u, 32u, 24u, 40u, 20u, 24u,
            16u, 32u, 48u, 8u, 8u, 32u, 24u, 1196u, 8u, 8u,
            144u, 140u, 144u, 36u, 12u, 12u, 40u, 12u, 2568u, 1032u,
            32u, 16u, 12u, 12u, 24u, 16u, 12u, 20u, 20u, 20u,
            328u, 32u, 16u, 16u, 12u, 8u,
        };
        return cmd < 66u ? sizes[cmd] : 0u;
    }
    int nv_rs_nvkms_cmd_from_620(u32 cmd) { return cmd < 66u ? (int)cmd : -EOPNOTSUPP; }
    u32 nv_rs_nvkms_param_size(u32 cmd, u32 abi) {
        (void)abi;
        return nv_rs_nvkms_param_size_580(cmd);
    }
    int nv_rs_nvkms_cmd_from_615(u32 cmd) { return nv_rs_nvkms_cmd_from_620(cmd); }
    bool nv_rs_nvkms_cmd_size_since_615(u32 cmd, u32 size) {
        u32 expected = nv_rs_nvkms_param_size_580(cmd);
        return expected != 0u && size == expected;
    }
    u32 nv_rs_nvkms_dpy_attr_from_615(u32 attr) { return attr; }
    int nv_rs_nvkms_output_bpc(const u8 *edid, u32 edid_len, bool dp, const u8 color[16]) {
        (void)edid; (void)edid_len; (void)dp; (void)color;
        return 8;
    }
    int nv_rs_nvkms_validate_alloc_device(u64 a, u32 s, u32 r, u32 m) { (void)a; (void)s; (void)r; (void)m; return M.force_validate_rc; }
    int nv_rs_nvkms_validate_event_interest(u64 a, u32 s, u32 m) { (void)a; (void)s; (void)m; return M.force_validate_rc; }
    int nv_rs_nvkms_validate_alloc_swap_group(u64 a, u32 s, bool since_615, const u32 *hm) {
        return M.force_validate_rc;
    }
    int nv_rs_nvkms_validate_free_device(u64 a, u32 s, u32 d) { (void)a; (void)s; (void)d; return M.force_validate_rc; }
    int nv_rs_nvkms_validate_query_disp(u64 a, u32 s, u8 e, u32 dh, u32 n) { (void)a; (void)s; (void)e; (void)dh; (void)n; return M.force_validate_rc; }
    int nv_rs_nvkms_validate_query_framelock(u64 a, u32 s, u32 f, u32 n) { (void)a; (void)s; (void)f; (void)n; return M.force_validate_rc; }
    int nv_rs_nvkms_validate_get_next_event(u64 a, u32 s) { (void)a; (void)s; return M.force_validate_rc; }
    int nv_rs_nvkms_validate_free_swap_group(u64 a, u32 s, u32 d, u32 sg) { (void)a; (void)s; (void)d; (void)sg; return M.force_validate_rc; }
    int nv_rs_nvkms_ownership_grab(u32 rm_id, u64 fid, u32 dh) {
        (void)rm_id;
        M.ownership_grab_calls++;
        if (M.owner_file_id && M.owner_file_id != fid) return -EBUSY;
        M.owner_file_id = fid;
        M.owner_dev_handle = dh;
        return 0;
    }
    int nv_rs_nvkms_ownership_release(u32 rm_id, u64 fid, u32 dh) {
        (void)rm_id; (void)dh;
        M.ownership_release_calls++;
        if (M.owner_file_id == fid) { M.owner_file_id = 0; M.owner_dev_handle = 0; }
        return 0;
    }
    u8 nv_rs_nvkms_ownership_is_owner(u32 rm_id, u64 fid, u32 dh) {
        (void)rm_id;
        return (M.owner_file_id == fid && M.owner_dev_handle == dh) ? 1 : 0;
    }
    void nv_rs_nvkms_ownership_release_device(u64 fid, u32 dh) {
        if (M.owner_file_id == fid && M.owner_dev_handle == dh) { M.owner_file_id = 0; M.owner_dev_handle = 0; }
    }
    void nv_rs_nvkms_ownership_release_file(u64 fid) {
        M.ownership_rel_file_calls++;
        if (M.owner_file_id == fid) { M.owner_file_id = 0; M.owner_dev_handle = 0; }
    }
    int nv_rs_nvkms_surface_register(u64 f, u32 d, u32 r, u8 u, s32 fd, u64 o, u32 p, u64 sz,
                                     u32 w, u32 h, u32 l, u32 fm, u32 it, u64 bt, u32 *out) {
        (void)f; (void)d; (void)r; (void)u; (void)fd; (void)o; (void)p; (void)sz;
        (void)w; (void)h; (void)l; (void)fm; (void)it; (void)bt; *out = 1; return 0;
    }
    int nv_rs_nvkms_surface_unregister(u64 f, u32 d, u32 s, u8 sk) { (void)f; (void)d; (void)s; (void)sk; return 0; }
    int nv_rs_nvkms_surface_grant(u64 f, u32 d, u32 s, u64 g) { (void)f; (void)d; (void)s; (void)g; return 0; }
    int nv_rs_nvkms_surface_grant_rm_device(u64 g, u32 *r) { (void)g; *r = 0; return 0; }
    int nv_rs_nvkms_surface_acquire(u64 f, u32 d, u32 r, u64 g, u32 *o) { (void)f; (void)d; (void)r; (void)g; *o = 1; return 0; }
    int nv_rs_nvkms_surface_release(u64 f, u32 d, u32 s) { (void)f; (void)d; (void)s; return 0; }
    void nv_rs_nvkms_surface_release_device(u64 f, u32 d) { (void)f; (void)d; }
    void nv_rs_nvkms_surface_release_file(u64 f) { (void)f; }
    u64 nv_rs_nvkms_surface_pop_reaped_backing(void) { return 0; }
    int nv_rs_nvkms_validate_fbcon_disabled_userspace(u64 a, u32 s, u8 e) { (void)a; (void)s; return e ? 0 : -EINVAL; }
    int nv_rs_nvkms_validate_set_cursor_image(u64 a, u32 s, u32 d, u32 dp, u32 h) { (void)a; (void)s; (void)d; (void)dp; (void)h; return 0; }
    int nv_rs_nvkms_validate_move_cursor(u64 a, u32 s, u32 d, u32 dp, u32 h) { (void)a; (void)s; (void)d; (void)dp; (void)h; return 0; }
    int nv_rs_nvkms_validate_set_lut(u64 a, u32 s, u32 d, u32 dp, u32 h) { (void)a; (void)s; (void)d; (void)dp; (void)h; return 0; }
    int nv_rs_nvkms_validate_check_lut_notifier(u64 a, u32 s, u32 d, u32 dp, u32 h) { (void)a; (void)s; (void)d; (void)dp; (void)h; return 0; }
    int nv_rs_nvkms_validate_idle_base_channel(u64 a, u32 s, u32 d) { (void)a; (void)s; (void)d; return 0; }
    int nv_rs_nvkms_validate_declare_dynamic_dpy_interest(u64 a, u32 s) { return 0; }
    int nv_rs_nvkms_validate_grant_permissions(u64 a, u32 s, bool since_615, u32 d, s32 fd, u32 pt) {
        return 0;
    }
    int nv_rs_nvkms_validate_acquire_permissions(u64 a, u32 s, bool since_615, u32 d, s32 fd) {
        return 0;
    }
    int nv_rs_nvkms_validate_revoke_permissions(u64 a, u32 s, bool since_615, u32 d, u32 pt) {
        return 0;
    }
    int nv_rs_nvkms_validate_query_dpy_crc32(u64 a, u32 s, u32 d, u32 dp, u32 id) { (void)a; (void)s; (void)d; (void)dp; (void)id; return 0; }
    int nv_rs_nvkms_validate_join_swap_group(u64 a, u32 s, u32 d, u32 sg) { (void)a; (void)s; (void)d; (void)sg; return 0; }
    int nv_rs_nvkms_validate_leave_swap_group(u64 a, u32 s, u32 d, u32 sg) { (void)a; (void)s; (void)d; (void)sg; return 0; }
    int nv_rs_nvkms_validate_set_swap_group_clip_list(u64 a, u32 s, u32 d, u32 sg, u32 n) { (void)a; (void)s; (void)d; (void)sg; (void)n; return 0; }
    int nv_rs_nvkms_validate_enable_vblank_sync_object(u64 a, u32 s, u32 d, u32 dp, u32 h) { (void)a; (void)s; (void)d; (void)dp; (void)h; return 0; }
    int nv_rs_nvkms_validate_disable_vblank_sync_object(u64 a, u32 s, u32 d, u32 dp, u32 h) { (void)a; (void)s; (void)d; (void)dp; (void)h; return 0; }
    int nv_rs_nvkms_validate_notify_vblank(u64 a, u32 s, u32 d, u32 dp, u32 h) { (void)a; (void)s; (void)d; (void)dp; (void)h; return 0; }
    int nv_rs_nvkms_validate_query_connector_static_data(u64 a, u32 s, u32 d, u32 dp, u32 c) { (void)a; (void)s; (void)d; (void)dp; (void)c; return 0; }
    int nv_rs_nvkms_validate_query_connector_dynamic_data(u64 a, u32 s, u32 d, u32 dp, u32 c) { (void)a; (void)s; (void)d; (void)dp; (void)c; return 0; }
    int nv_rs_nvkms_validate_query_dpy_static_data(u64 a, u32 s, bool since_615, u32 d, u32 dp, u32 id) {
        return 0;
    }
    int nv_rs_nvkms_validate_query_dpy_dynamic_data(u64 a, u32 s, bool b, u32 d, u32 dp, u32 id) { (void)a; (void)s; (void)b; (void)d; (void)dp; (void)id; return 0; }
    int nv_rs_nvkms_validate_mode_index(u64 a, u32 s, bool b, u32 d, u32 dp, u32 id) { (void)a; (void)s; (void)b; (void)d; (void)dp; (void)id; return 0; }
    int nv_rs_nvkms_validate_mode(u64 a, u32 s, u32 abi, u32 d, u32 dp, u32 id) {
        return 0;
    }
    int nv_rs_nvkms_validate_set_mode(u64 a, u32 s, u32 abi, u32 d, u32 m) {
        return 0;
    }
    int nv_rs_nvkms_validate_flip(u64 a, u32 s, u32 abi, u32 d, u64 p_flip_head, u32 num_flip_heads) {
        return 0;
    }
    int nv_rs_nvkms_validate_set_dpy_attribute(u64 a, u32 s, u32 d, u32 dp, u32 id) { (void)a; (void)s; (void)d; (void)dp; (void)id; return 0; }
    int nv_rs_nvkms_validate_get_dpy_attribute(u64 a, u32 s, u32 d, u32 dp, u32 id) { (void)a; (void)s; (void)d; (void)dp; (void)id; return 0; }
    int nv_rs_nvkms_validate_get_dpy_attribute_valid_values(u64 a, u32 s, u32 d, u32 dp, u32 id) { (void)a; (void)s; (void)d; (void)dp; (void)id; return 0; }
    int nv_rs_nvkms_validate_set_disp_attribute(u64 a, u32 s, u32 d, u32 dp) { (void)a; (void)s; (void)d; (void)dp; return 0; }
    int nv_rs_nvkms_validate_get_disp_attribute(u64 a, u32 s, u32 d, u32 dp) { (void)a; (void)s; (void)d; (void)dp; return 0; }
    int nv_rs_nvkms_validate_get_disp_attribute_valid_values(u64 a, u32 s, u32 d, u32 dp) { (void)a; (void)s; (void)d; (void)dp; return 0; }
    int nv_rs_nvkms_validate_set_framelock_attribute(u64 a, u32 s, u32 fl) { (void)a; (void)s; (void)fl; return 0; }
    int nv_rs_nvkms_validate_get_framelock_attribute(u64 a, u32 s, u32 fl) { (void)a; (void)s; (void)fl; return 0; }
    int nv_rs_nvkms_validate_get_framelock_attr_valid_values(u64 a, u32 s, u32 fl) { (void)a; (void)s; (void)fl; return 0; }
    int nv_rs_nvkms_validate_clear_unicast_event(u64 a, u32 s, s32 fd) { (void)a; (void)s; (void)fd; return 0; }
    int nv_rs_nvkms_validate_get_3dvision_dongle_param_bytes(u64 a, u32 s, u32 d, u32 dp) { (void)a; (void)s; (void)d; (void)dp; return 0; }
    int nv_rs_nvkms_validate_set_3dvision_aegis_params(u64 a, u32 s, u32 d, u32 dp) { (void)a; (void)s; (void)d; (void)dp; return 0; }
    int nv_rs_nvkms_validate_set_layer_position(u64 a, u32 s, u32 d, u32 dp, u32 h) { (void)a; (void)s; (void)d; (void)dp; (void)h; return 0; }
    int nv_rs_nvkms_validate_register_deferred_request_fifo(u64 a, u32 s, u32 d, u32 sf) { (void)a; (void)s; (void)d; (void)sf; return 0; }
    int nv_rs_nvkms_validate_unregister_deferred_request_fifo(u64 a, u32 s, u32 d, u32 ff) { (void)a; (void)s; (void)d; (void)ff; return 0; }
    int nv_rs_nvkms_validate_grant_swap_group(u64 a, u32 s, u32 d, u32 sg, s32 fd) { (void)a; (void)s; (void)d; (void)sg; (void)fd; return 0; }
    int nv_rs_nvkms_validate_acquire_swap_group(u64 a, u32 s, u32 d, s32 fd) { (void)a; (void)s; (void)d; (void)fd; return 0; }
    int nv_rs_nvkms_validate_release_swap_group(u64 a, u32 s, u32 d, u32 sg) { (void)a; (void)s; (void)d; (void)sg; return 0; }
    int nv_rs_nvkms_validate_switch_mux(u64 a, u32 s, u32 d, u32 dp) { (void)a; (void)s; (void)d; (void)dp; return 0; }
    int nv_rs_nvkms_validate_get_mux_state(u64 a, u32 s, u32 d, u32 dp) { (void)a; (void)s; (void)d; (void)dp; return 0; }
    int nv_rs_nvkms_validate_vblank_sem_control(u64 a, u32 s, u32 c, u32 d, u32 dp) { (void)a; (void)s; (void)c; (void)d; (void)dp; return 0; }
    u8 nv_rs_nvkms_vblank_sem_offset_ok(u64 off, u64 sz) { return off + 4 <= sz ? 1 : 0; }
    u32 nv_rs_nvkms_vblank_sem_action(u32 rc, u32 prc, u32 fl, u64 vc, u64 pvc) {
        (void)rc; (void)prc; (void)fl; (void)vc; (void)pvc; return 0;
    }
    int nv_rs_nvkms_validate_vrr_semaphore_request(u64 a, u32 s, u32 d) { (void)a; (void)s; (void)d; return 0; }
    int nv_rs_nvkms_mode_from_edid(const u8 *e, u32 l, u32 idx, void *out) { (void)e; (void)l; (void)idx; (void)out; return -ENOENT; }
    int nv_rs_nvkms_mode_validate(const void *t, u32 mw, u32 mh, u32 mp) { (void)t; (void)mw; (void)mh; (void)mp; return 0; }
    u32 nv_rs_nvkms_edid_name(const u8 *e, u32 l, u8 *out, u32 cap) {
        (void)e; (void)l;
        if (cap > 8) { memcpy(out, "VIRTUAL", 8); return 7; }
        return 0;
    }
    /* Host-fixture exception (AGENTS.md §4): this harness compiles the driver and mock as separate
     * translation units so it needs an external linker symbol and NULL-guards out, unlike the inline
     * VM macro in tests/vm/_nvkms_test_stubs.py. */
    u8 nv_rs_nvkms_edid_sync_limits(const u8 *e, u32 l, u32 out[4]) {
        (void)e; (void)l;
        if (out) memset(out, 0, 4u * sizeof(u32));
        return 0;
    }
    u8 nv_rs_nvkms_surface_exists(u64 f, u32 d, u32 s) { (void)f; (void)d; (void)s; return 0; }
    u64 nv_rs_nvkms_surface_backing(u64 f, u32 d, u32 s) { (void)f; (void)d; (void)s; return 0; }
    int nv_rs_nvkms_validate_flip_580(u64 a, u32 s, u32 d, u64 pf, u32 n) { (void)a; (void)s; (void)d; (void)pf; (void)n; return 0; }
    int nv_rs_nvkms_event_interest_ok(u64 a, u32 s, bool since_615, u32 m) {
        return 0;
    }
    int nv_rs_nvkms_perm_grant(u64 of, u32 od, u32 rm, u64 gf, u32 pt, const u8 *pl, u8 sub) {
        (void)of; (void)od; (void)rm; (void)gf; (void)pt; (void)pl; (void)sub;
        M.perm_grant_calls++;
        return 0;
    }
    int nv_rs_nvkms_perm_grant_rm_dev(u64 gf, u32 *rm) { (void)gf; *rm = 0; return 0; }
    int nv_rs_nvkms_perm_acquire(u64 af, u32 ad, u32 rm, u64 gf, u32 *pt, u8 *pl, u64 *tok) {
        (void)af; (void)ad; (void)rm; (void)gf; (void)pl; *pt = 0; *tok = 1; return 0;
    }
    int nv_rs_nvkms_perm_commit(u64 gf, u64 tok) { (void)gf; (void)tok; return 0; }
    void nv_rs_nvkms_perm_rollback(u64 af, u32 ad, u64 gf, u64 tok) { (void)af; (void)ad; (void)gf; (void)tok; }
    int nv_rs_nvkms_perm_revoke_expl(u64 of, u32 rm, u32 pt, const u8 *pl) {
        (void)of; (void)rm; (void)pt; (void)pl; M.perm_revoke_calls++; return 0;
    }
    int nv_rs_nvkms_perm_revoke(u64 of, u32 rm, u32 tm, u32 dm) {
        (void)of; (void)rm; (void)tm; (void)dm; M.perm_revoke_calls++; return 0;
    }
    u8 nv_rs_nvkms_perm_has(u64 f, u32 rm, u32 pt) { (void)f; (void)rm; (void)pt; return 1; }
    u8 nv_rs_nvkms_perm_has_head(u64 f, u32 rm, u32 di, u32 h, u32 hm, u8 rl) {
        (void)f; (void)rm; (void)di; (void)h; (void)hm; (void)rl; return 1;
    }
    int nv_rs_nvkms_fifo_register(u64 f, u32 d, u32 s, u32 *out) { (void)f; (void)d; (void)s; *out = 1; return 0; }
    int nv_rs_nvkms_fifo_unregister(u64 f, u32 d, u32 ff) { (void)f; (void)d; (void)ff; return 0; }
    int nv_rs_nvkms_sg_alloc(u64 of, u32 od, u32 rm, const u32 *hm, u32 nd, u32 nh, u32 *out) {
        (void)of; (void)od; (void)rm; (void)hm; (void)nd; (void)nh;
        M.sg_alloc_calls++;
        *out = M.next_sg_handle++;
        return 0;
    }
    int nv_rs_nvkms_sg_free(u64 of, u32 d, u32 h) { (void)of; (void)d; (void)h; M.sg_free_calls++; return 0; }
    int nv_rs_nvkms_sg_grant(u64 of, u32 d, u32 h, u64 gf) { (void)of; (void)d; (void)h; (void)gf; return 0; }
    int nv_rs_nvkms_sg_grant_rm_dev(u64 gf, u32 *rm) { (void)gf; *rm = 0; return 0; }
    int nv_rs_nvkms_sg_acquire(u64 af, u32 ad, u32 rm, u64 gf, u32 *h, u64 *tok) {
        (void)af; (void)ad; (void)rm; (void)gf; *h = 1; *tok = 1; return 0;
    }
    void nv_rs_nvkms_sg_commit(u64 gf, u64 tok) { (void)gf; (void)tok; }
    void nv_rs_nvkms_sg_rollback(u64 gf, u64 af, u32 d, u32 h, u64 tok) { (void)gf; (void)af; (void)d; (void)h; (void)tok; }
    int nv_rs_nvkms_sg_release(u64 af, u32 d, u32 h) { (void)af; (void)d; (void)h; return 0; }
    int nv_rs_nvkms_sg_join(u64 f, u32 d, u32 h, u32 m) { (void)f; (void)d; (void)h; (void)m; return 0; }
    int nv_rs_nvkms_sg_leave(u64 f, u32 d, u32 h, u32 m) { (void)f; (void)d; (void)h; (void)m; return 0; }
    int nv_rs_nvkms_sg_set_clip(u64 f, u32 d, u32 h, u32 n) { (void)f; (void)d; (void)h; (void)n; return 0; }
    int nv_rs_nvkms_dpy_attr_set(u32 r, u32 d, u32 a, s64 v) { (void)r; (void)d; (void)a; (void)v; return 0; }
    int nv_rs_nvkms_dpy_attr_get(u32 r, u32 d, u32 a, s64 *v) { (void)r; (void)d; (void)a; *v = 0; return 0; }
    int nv_rs_nvkms_dpy_attr_valid(u32 a, void *v) { (void)a; memset(v, 0, 24); return 0; }
    int nv_rs_nvkms_disp_attr_set(u32 r, u32 d, u32 a, s64 v) { (void)r; (void)d; (void)a; (void)v; return 0; }
    int nv_rs_nvkms_disp_attr_get(u32 r, u32 d, u32 a, s64 *v) { (void)r; (void)d; (void)a; *v = 0; return 0; }
    int nv_rs_nvkms_disp_attr_valid(u32 a, void *v) { (void)a; memset(v, 0, 24); return 0; }
    int nv_rs_nvkms_vblank_sync_en(u64 f, u32 d, u32 r, u32 h, u32 *out) { (void)f; (void)d; (void)r; (void)h; *out = 1; return 0; }
    int nv_rs_nvkms_vblank_sync_dis(u64 f, u32 d, u32 h, u32 v) { (void)f; (void)d; (void)h; (void)v; return 0; }
    int nv_rs_nvkms_mux_switch(u32 r, u32 t) { (void)r; (void)t; return 0; }
    int nv_rs_nvkms_mux_get(u32 r, u32 *s) { (void)r; *s = 0; return 0; }
    int nv_rs_nvkms_decode_crc32_notifier(const u32 *w, u32 *c, u32 *r, u32 *o) {
        (void)w; *c = 0x1111u; *r = 0x2222u; *o = 0x3333u; return 0;
    }
    void nv_rs_nvkms_state_rel_dev(u64 f, u32 d) { (void)f; (void)d; M.state_rel_dev_calls++; }
    void nv_rs_nvkms_state_rel_file(u64 f) { (void)f; M.state_rel_file_calls++; }
    """
)

TEST_HARNESS_C = textwrap.dedent(
    r"""
    #include "mock_modeset_state.h"
    #include "nv_rs_kms_abi.h"

    extern int mock_modeset_module_init(void);
    extern void mock_modeset_module_exit(void);
    extern bool *mock_param_virtual_display(void);
    extern unsigned int *mock_param_virtual_heads(void);
    extern unsigned int *mock_param_max_alloc_mb(void);
    extern bool *mock_param_modeset_sysfs_compat(void);

    /* Exported KAPI functions from nvidia_rs_modeset.c */
    extern void nv_rs_kms_boot_route(struct nv_rs_kms_device *dev, u32 *head, u32 *dpy, u32 *side_mask);
    extern int nv_rs_kms_semsurf_advance(struct nv_rs_kms_semsurf *ss, u64 index, u64 pre, u64 post);
    extern bool nv_rs_kms_semsurf_cancel_advances(struct nv_rs_kms_semsurf *ss);

    /* Helper tracking DRM callbacks delivered by nvidia_rs_modeset.c */
    static int g_drm_probe_calls;
    static int g_drm_remove_calls;
    static int g_drm_suspend_calls;
    static int g_drm_resume_calls;
    static int g_drm_hotplug_calls;
    static int g_drm_vblank_calls;
    static u32 g_last_vblank_head;

    static void drm_cb_probe(u32 gpu_id) { (void)gpu_id; g_drm_probe_calls++; }
    static void drm_cb_remove(u32 gpu_id) { (void)gpu_id; g_drm_remove_calls++; }
    static void drm_cb_suspend(u32 gpu_id) { (void)gpu_id; g_drm_suspend_calls++; }
    static void drm_cb_resume(u32 gpu_id) { (void)gpu_id; g_drm_resume_calls++; }
    static void drm_cb_hotplug(u32 gpu_id, u32 dpy) { (void)gpu_id; (void)dpy; g_drm_hotplug_calls++; }
    static void drm_cb_vblank(u32 gpu_id, u32 head) { (void)gpu_id; g_drm_vblank_calls++; g_last_vblank_head = head; }

    static const struct nv_rs_kms_drm_callbacks g_drm_cbs = {
        .gpu_probe = drm_cb_probe,
        .gpu_remove = drm_cb_remove,
        .gpu_suspend = drm_cb_suspend,
        .gpu_resume = drm_cb_resume,
        .hotplug = drm_cb_hotplug,
        .vblank = drm_cb_vblank,
    };

    static void reset_drm_cb_counters(void) {
        g_drm_probe_calls = 0;
        g_drm_remove_calls = 0;
        g_drm_suspend_calls = 0;
        g_drm_resume_calls = 0;
        g_drm_hotplug_calls = 0;
        g_drm_vblank_calls = 0;
        g_last_vblank_head = 0;
    }

    static void test_init_kapi_and_enum(void)
    {
        mock_modeset_reset();

        /* Invalid virtual_heads rejected cleanly */
        *mock_param_virtual_heads() = 0;
        assert(mock_modeset_module_init() == -EINVAL);
        *mock_param_virtual_heads() = NV_RS_KMS_MAX_HEADS + 1;
        assert(mock_modeset_module_init() == -EINVAL);

        /* Valid virtual_display init registers both miscdevs, sysfs link, RM cbs & BAR1 revoke */
        *mock_param_virtual_display() = true;
        *mock_param_virtual_heads() = 2;
        *mock_param_modeset_sysfs_compat() = true;
        assert(mock_modeset_module_init() == 0);
        assert(M.rm_get_ops_calls == 1);
        assert(M.misc_reg_count == 2);
        assert(M.sysfs_link_created == 1);
        assert(M.captured_rm_cbs != NULL);
        assert(M.captured_bar1_revoke_fn != NULL);

        /* KAPI v2 ABI checks */
        struct nv_rs_kms_ops ops;
        assert(nv_rs_kms_get_ops_v2(&ops, NV_RS_KMS_ABI_VERSION + 1, sizeof(ops),
                                    sizeof(struct nv_rs_kms_head_commit)) == -EINVAL);
        assert(nv_rs_kms_get_ops_v2(&ops, NV_RS_KMS_ABI_VERSION, sizeof(ops) - 1,
                                    sizeof(struct nv_rs_kms_head_commit)) == -EINVAL);
        assert(nv_rs_kms_get_ops_v2(&ops, NV_RS_KMS_ABI_VERSION, sizeof(ops),
                                    sizeof(struct nv_rs_kms_head_commit)) == 0);
        assert(ops.enumerate_gpus && ops.open_device && ops.alloc_memory && ops.semsurf_create);

        /* Enumerate GPUs */
        u32 ids[4] = { 0 };
        assert(ops.enumerate_gpus(ids, 4) == 1 && ids[0] == 0x101u);

        /* Open device twice -> shares same refcounted kms_device */
        struct nv_rs_kms_device *d1 = NULL, *d2 = NULL;
        assert(ops.open_device(0x101u, &d1) == 0 && d1 != NULL);
        assert(ops.open_device(0x101u, &d2) == 0 && d2 == d1);

        /* Caps, virtual connectors, EDID, mode validation, boot route, set_drm_master */
        struct nv_rs_kms_gpu_caps caps;
        assert(ops.get_gpu_caps(d1, &caps) == 0);
        assert(caps.gpu_id == 0x101u && caps.max_heads == 2);

        struct nv_rs_kms_connector_info conns[4];
        u32 nconns = 0;
        assert(ops.query_connectors(d1, conns, 4, &nconns) == 0 && nconns == 1);
        assert(conns[0].dpy_id == 1u && conns[0].connected == 1);

        /* Pure virtual device (gpu_id=0) exposes virtual_heads connectors */
        struct nv_rs_kms_device *vdev = NULL;
        assert(ops.open_device(0u, &vdev) == 0 && vdev != NULL);
        assert(ops.query_connectors(vdev, conns, 4, &nconns) == 0 && nconns == 2);
        assert(conns[0].dpy_id == 1u && conns[1].dpy_id == 2u);
        ops.close_device(vdev);

        u8 edid[256];
        u32 edid_len = 0;
        assert(ops.get_edid(d1, 1u, edid, sizeof(edid), &edid_len) == 0 && edid_len >= 128);
        assert(ops.get_edid(d1, 0x8000u, edid, sizeof(edid), &edid_len) == -ENODATA);

        struct nv_rs_kms_mode_timings tm = {
            .pixel_clock_khz = 148500, .hdisplay = 1920, .hsync_start = 2008,
            .hsync_end = 2052, .htotal = 2200, .vdisplay = 1080,
            .vsync_start = 1084, .vsync_end = 1089, .vtotal = 1125,
        };
        assert(ops.validate_mode(d1, 1u, NV_RS_KMS_CONN_VIRTUAL, 0, &tm, 0) == 0);

        u32 bh = 99, bd = 99, bs = 99;
        nv_rs_kms_boot_route(d1, &bh, &bd, &bs);
        assert(bh == 0u && bd == 0u && bs == 0u);
        ops.set_drm_master(0x101u, 1234u, 5555ULL);
        assert(M.set_drm_master_calls == 1 && M.last_drm_master_pid == 1234u);

        ops.close_device(d2);
        ops.close_device(d1);

        mock_modeset_module_exit();
        assert(M.misc_reg_count == 0);
        assert(M.sysfs_link_removed == 1);
        assert(M.captured_rm_cbs == NULL);
        assert(M.captured_bar1_revoke_fn == NULL);
        mock_modeset_assert_clean();
    }

    struct test_bar1_revoker {
        struct nv_rs_kms_bar1_revoker base;
        int fired;
    };
    static int on_bar1_revoke(struct nv_rs_kms_bar1_revoker *rev,
                              unsigned long deadline, bool permanent) {
        struct test_bar1_revoker *tr = container_of(rev, struct test_bar1_revoker, base);
        (void)deadline;
        assert(permanent);
        tr->fired++;
        return 0;
    }
    static void register_bar1_revoker(struct nv_rs_kms_memory *mem, struct test_bar1_revoker *rev) {
        rev->base = (struct nv_rs_kms_bar1_revoker){ .revoke = on_bar1_revoke };
        rev->fired = 0;
        INIT_LIST_HEAD(&rev->base.link);
        mutex_lock(&mem->bar1_revoke_lock);
        list_add_tail(&rev->base.link, &mem->bar1_revokers);
        mutex_unlock(&mem->bar1_revoke_lock);
    }

    static void test_memory_and_bar1_revocation(void)
    {
        mock_modeset_reset();
        reset_drm_cb_counters();
        M.rm_alloc_ok = true;
        M.caps_core_class = 0;
        *mock_param_virtual_display() = true;
        *mock_param_virtual_heads() = 1;
        *mock_param_max_alloc_mb() = 4; /* 4 MiB cap */
        assert(mock_modeset_module_init() == 0);

        struct nv_rs_kms_ops ops;
        assert(nv_rs_kms_get_ops_v2(&ops, NV_RS_KMS_ABI_VERSION, sizeof(ops),
                                    sizeof(struct nv_rs_kms_head_commit)) == 0);
        assert(ops.set_drm_callbacks(&g_drm_cbs) == 0);

        struct nv_rs_kms_device *dev = NULL;
        assert(ops.open_device(0x101u, &dev) == 0);

        /* Allocation above max_alloc_mb fails before reaching the page allocator */
        int alloc_calls_before = M.alloc_pages_calls;
        assert(ops.alloc_memory(dev, 8ULL * 1024ULL * 1024ULL, 0, 0, NV_RS_KMS_ALLOC_FORCE_SYSMEM) == NULL);
        assert(M.alloc_pages_calls == alloc_calls_before);

        /* 1. Sysmem allocation within cap succeeds via page allocator + export/import + disown */
        struct nv_rs_kms_memory *sysm = ops.alloc_memory(dev, PAGE_SIZE * 2, 0, 0, NV_RS_KMS_ALLOC_FORCE_SYSMEM);
        assert(sysm != NULL && sysm->is_vidmem == 0 && sysm->page_count == 2);
        assert(M.alloc_pages_calls > alloc_calls_before);
        u64 hid = 0;
        assert(ops.export_memory(dev, sysm, &hid) == 0 && hid != 0);
        struct nv_rs_kms_memory *imp = ops.import_memory(dev, hid, PAGE_SIZE * 2);
        assert(imp == sysm);
        ops.free_memory(dev, imp); /* drop import ref */

        /* 2. Dynamic BAR1 vidmem allocation (RM 0x0040 + nv_rs_modeset_bar1_map) */
        M.vram_static_bar1_phys = 0;
        M.bar1_map_rc = 0;
        struct nv_rs_kms_memory *dynm = ops.alloc_memory(dev, PAGE_SIZE, 0, 0, 0);
        assert(dynm != NULL && dynm->is_vidmem == 1 && dynm->bar1_phys == 0);
        assert(ops.map_bar1(dev, dynm) == 0); /* the first CPU mapping asks for it */
        assert(dynm->bar1_cookie != 0 && dynm->bar1_phys != 0);
        struct test_bar1_revoker dyn_rev;
        register_bar1_revoker(dynm, &dyn_rev);

        /* 3. Static BAR1 vidmem allocation (vram_static_bar1_phys != 0 -> bar1_cookie == 0) */
        M.vram_static_bar1_phys = 0xe8000000ULL;
        struct nv_rs_kms_memory *statm = ops.alloc_memory(dev, PAGE_SIZE, 0, 0, 0);
        assert(statm != NULL && statm->is_vidmem == 1 && ops.map_bar1(dev, statm) == 0);
        assert(statm->bar1_cookie == 0 && statm->bar1_phys == 0xe8000000ULL);
        struct test_bar1_revoker stat_rev;
        register_bar1_revoker(statm, &stat_rev);

        /* Dynamic BAR1 revoke (NV_RS_BAR1_OP_REVOKE_DYN = 4): revokes dynm ONLY, preserves statm */
        assert(M.captured_bar1_revoke_fn(0x101u, 4U, false, 0) == 0);
        assert(dyn_rev.fired == 1 && dynm->bar1_revoked == true && dynm->bar1_zap_done == true);
        assert(stat_rev.fired == 0 && statm->bar1_revoked == false);

        /* Permanent PCI removal callback: revokes statm too & notifies DRM remove */
        M.captured_rm_cbs->remove(0x101u);
        assert(g_drm_remove_calls == 1);
        assert(stat_rev.fired == 1 && statm->bar1_revoked == true && statm->bar1_zap_done == true);

        /* Disown sysmem, close device, verify pages remain usable across close_device, then free with dev=NULL */
        u8 *p0 = (u8 *)page_address(sysm->pages[0]);
        u8 *p1 = (u8 *)page_address(sysm->pages[1]);
        assert(p0 != NULL && p1 != NULL);
        p0[0] = 0x5au;
        p1[PAGE_SIZE - 1] = 0xa5u;
        ops.disown_memory(dev, sysm);
        ops.free_memory(dev, statm);
        ops.free_memory(dev, dynm);
        ops.close_device(dev);

        assert(M.total_page_allocs == 2);
        assert(sysm->page_count == 2 && sysm->pages != NULL);
        assert(M.page_used[sysm->pages[0] - M.pages] && M.page_used[sysm->pages[1] - M.pages]);
        assert(((u8 *)page_address(sysm->pages[0]))[0] == 0x5au);
        assert(((u8 *)page_address(sysm->pages[1]))[PAGE_SIZE - 1] == 0xa5u);
        ((u8 *)page_address(sysm->pages[0]))[1] = 0x3cu;
        assert(((u8 *)page_address(sysm->pages[0]))[1] == 0x3cu);

        ops.free_memory(NULL, sysm);
        assert(M.total_page_allocs == 0);
        ops.set_drm_callbacks(NULL);

        mock_modeset_module_exit();
        mock_modeset_assert_clean();
    }

    struct waiter_ctx {
        int fired;
        int last_err;
    };
    static void on_semsurf_waiter(void *ctx, int err) {
        struct waiter_ctx *wc = ctx;
        wc->fired++;
        wc->last_err = err;
    }

    static void test_semsurf_and_permissions(void)
    {
        mock_modeset_reset();
        *mock_param_virtual_display() = true;
        *mock_param_virtual_heads() = 1;
        assert(mock_modeset_module_init() == 0);

        struct nv_rs_kms_ops ops;
        assert(nv_rs_kms_get_ops_v2(&ops, NV_RS_KMS_ABI_VERSION, sizeof(ops),
                                    sizeof(struct nv_rs_kms_head_commit)) == 0);
        struct nv_rs_kms_device *dev = NULL;
        assert(ops.open_device(0x101u, &dev) == 0);

        /* Create local semsurf, read initial 0, arm waiter on value=5 */
        struct nv_rs_kms_semsurf *ss = ops.semsurf_create(dev, PAGE_SIZE);
        assert(ss != NULL);
        u64 val = 99;
        assert(ops.semsurf_read(ss, 0, &val) == 0 && val == 0);

        struct waiter_ctx wc1 = { 0, -1 };
        struct nv_rs_kms_semsurf_waiter *w1 = NULL;
        assert(ops.semsurf_register_waiter(ss, 0, 5, on_semsurf_waiter, &wc1, &w1) == 0 && w1 != NULL);
        assert(wc1.fired == 0);

        /* Signal below threshold does not fire waiter; signal at 5 fires waiter */
        assert(ops.semsurf_signal(ss, 0, 3) == 0 && wc1.fired == 0);
        assert(ops.semsurf_signal(ss, 0, 5) == 0 && wc1.fired == 1 && wc1.last_err == 0);
        assert(ops.semsurf_read(ss, 0, &val) == 0 && val == 5);

        /* Waiter on already-reached value returns 1 immediately */
        struct waiter_ctx wc2 = { 0, -1 };
        struct nv_rs_kms_semsurf_waiter *w2 = NULL;
        assert(ops.semsurf_register_waiter(ss, 0, 5, on_semsurf_waiter, &wc2, &w2) == 1);

        /* Cancel armed waiter before signal */
        struct waiter_ctx wc3 = { 0, -1 };
        struct nv_rs_kms_semsurf_waiter *w3 = NULL;
        assert(ops.semsurf_register_waiter(ss, 0, 20, on_semsurf_waiter, &wc3, &w3) == 0 && w3 != NULL);
        assert(ops.semsurf_cancel_waiter(ss, w3) == true);
        assert(ops.semsurf_cancel_waiter(ss, w3) == false); /* already canceled */

        /* nv_rs_kms_semsurf_advance: invalid pre>=post -> -EINVAL; deferred pre->post cascades into waiter */
        assert(nv_rs_kms_semsurf_advance(ss, 0, 10, 10) == -EINVAL);
        struct waiter_ctx wc4 = { 0, -1 };
        struct nv_rs_kms_semsurf_waiter *w4 = NULL;
        assert(ops.semsurf_register_waiter(ss, 0, 12, on_semsurf_waiter, &wc4, &w4) == 0);
        assert(nv_rs_kms_semsurf_advance(ss, 0, 10, 12) == 0);
        assert(wc4.fired == 0);
        assert(ops.semsurf_signal(ss, 0, 10) == 0);
        assert(wc4.fired == 1 && wc4.last_err == 0);
        assert(ops.semsurf_read(ss, 0, &val) == 0 && val == 12);

        /* Arm pending advance on 50->51 and cancel via nv_rs_kms_semsurf_cancel_advances */
        assert(nv_rs_kms_semsurf_advance(ss, 0, 50, 51) == 0);
        assert(nv_rs_kms_semsurf_cancel_advances(ss) == true);
        assert(ops.semsurf_signal(ss, 0, 50) == 0);
        assert(ops.semsurf_read(ss, 0, &val) == 0 && val == 50); /* advance was canceled */
        assert(wc3.fired == 0); /* canceled waiter must not fire when crossing threshold 20 */

        ops.semsurf_destroy(dev, ss);

        /* Permissions: unsupported type=1 rejected; MODESET type=2 granted, revoked, released */
        const struct file_operations *fops = M.misc_devs[0]->fops;
        struct inode ino = { 0 };
        struct file grant_file = { .f_op = fops, .refs = 1 };
        assert(fops->open(&ino, &grant_file) == 0);
        M.fds[7] = &grant_file;

        u64 issuer = (1ULL << 63) | 42ULL;
        assert(ops.grant_permissions(dev, issuer, 7, 1u, 1u) == -EINVAL);
        assert(ops.grant_permissions(dev, issuer, 7, 1u, 2u) == 0);
        assert(M.perm_grant_calls == 1);
        assert(ops.revoke_permissions(dev, issuer, 1u, 2u) == 0);
        assert(M.perm_revoke_calls == 1);
        ops.release_issuer_permissions(issuer);
        assert(M.state_rel_file_calls == 1);

        M.fds[7] = NULL;
        assert(fops->release(&ino, &grant_file) == 0);

        ops.close_device(dev);
        mock_modeset_module_exit();
        mock_modeset_assert_clean();
    }

    static void test_rm_callbacks_vblank_and_commit(void)
    {
        mock_modeset_reset();
        reset_drm_cb_counters();
        *mock_param_virtual_display() = true;
        *mock_param_virtual_heads() = 2;
        assert(mock_modeset_module_init() == 0);

        struct nv_rs_kms_ops ops;
        assert(nv_rs_kms_get_ops_v2(&ops, NV_RS_KMS_ABI_VERSION, sizeof(ops),
                                    sizeof(struct nv_rs_kms_head_commit)) == 0);
        assert(ops.set_drm_callbacks(&g_drm_cbs) == 0);

        /* RM callbacks forward to DRM callbacks and control removing latch */
        struct nv_rs_modeset_gpu_info ginfo = { .gpu_id = 0x101u };
        M.captured_rm_cbs->suspend(0x101u);
        assert(g_drm_suspend_calls == 1);
        M.captured_rm_cbs->resume(0x101u);
        assert(g_drm_resume_calls == 1);

        /* After remove, open_device for that GPU is refused with -ENODEV; probe re-admits it */
        M.captured_rm_cbs->remove(0x101u);
        assert(g_drm_remove_calls == 1);
        struct nv_rs_kms_device *dev = NULL;
        assert(ops.open_device(0x101u, &dev) == -ENODEV);
        M.captured_rm_cbs->probe(&ginfo);
        assert(g_drm_probe_calls == 1);
        assert(ops.open_device(0x101u, &dev) == 0 && dev != NULL);

        /* Real GPU vblank fallback uses delayed_work */
        assert(ops.enable_vblank(dev, 0) == 0);
        assert(M.last_delayed_work != NULL);
        mock_run_delayed_work(M.last_delayed_work);
        assert(g_drm_vblank_calls == 1 && g_last_vblank_head == 0);
        assert(M.last_delayed_work != NULL); /* re-armed by vblank work */
        ops.disable_vblank(dev, 0);
        assert(M.last_delayed_work == NULL);

        /* Virtual GPU (gpu_id=0) vblank uses hrtimer -> queues vblank_work -> rearms hrtimer */
        struct nv_rs_kms_device *vdev = NULL;
        assert(ops.open_device(0u, &vdev) == 0 && vdev != NULL);
        assert(ops.enable_vblank(vdev, 1) == 0);
        assert(M.last_hrtimer != NULL && M.last_hrtimer->active && M.active_hrtimers == 1);
        ktime_t prev_expires = M.last_hrtimer->expires;
        M.last_hrtimer->active = false;
        M.active_hrtimers--;
        M.last_delayed_work = NULL;
        assert(M.last_hrtimer->function(M.last_hrtimer) == HRTIMER_NORESTART);
        assert(M.last_delayed_work != NULL);
        M.ktime_ns += 20 * NSEC_PER_MSEC;
        mock_run_delayed_work(M.last_delayed_work);
        assert(g_drm_vblank_calls == 2 && g_last_vblank_head == 1);
        assert(g_drm_hotplug_calls == 0);
        assert(M.last_hrtimer->active && M.active_hrtimers == 1);
        assert(M.last_hrtimer->expires > prev_expires);
        ops.disable_vblank(vdev, 1);
        assert(M.active_hrtimers == 0 && !M.last_hrtimer->active);
        ops.close_device(vdev);

        /* Virtual commit_head & move_cursor */
        struct nv_rs_kms_head_commit hc;
        memset(&hc, 0, sizeof(hc));
        hc.head = 0;
        hc.enable = 1;
        hc.dpy_id = 1u;
        hc.connector_type = NV_RS_KMS_CONN_VIRTUAL;
        hc.mode.pixel_clock_khz = 148500;
        hc.mode.hdisplay = 1920; hc.mode.htotal = 2200;
        hc.mode.vdisplay = 1080; hc.mode.vtotal = 1125;
        assert(ops.commit_head(dev, &hc) == 0);
        assert(ops.move_cursor(dev, 0, 100, 200) == -EINVAL);

        ops.close_device(dev);
        ops.set_drm_callbacks(NULL);
        mock_modeset_module_exit();
        mock_modeset_assert_clean();
    }

    static void test_chardev_ioctl_and_poll(void)
    {
        mock_modeset_reset();
        M.gpu_count = 2;
        M.gpu_ids[0] = 0x101u;
        M.gpu_ids[1] = 0x202u;
        *mock_param_virtual_display() = true;
        *mock_param_virtual_heads() = 2;
        assert(mock_modeset_module_init() == 0);

        const struct file_operations *fops = M.misc_devs[0]->fops;
        struct inode ino = { 0 };
        struct file filp = { .f_op = fops, .refs = 1 };
        assert(fops->open(&ino, &filp) == 0);

        /* Empty event queue -> poll returns 0 */
        assert(fops->poll(&filp, NULL) == 0);

        /* Unknown ioctl cmd -> -ENOTTY */
        assert(fops->unlocked_ioctl(&filp, 0xdeadbeefu, 0) == -ENOTTY);

        /* ALLOC_DEVICE (cmd=0, 580 ABI = 1512 bytes) targeting non-zero GPU instance 1 (0x202u) */
        u8 alloc_buf[1512];
        memset(alloc_buf, 0, sizeof(alloc_buf));
        snprintf((char *)alloc_buf, 32, "580.178.04");
        u32 req_rm_device_id = 1u;
        memcpy(alloc_buf + 32u, &req_rm_device_id, sizeof(req_rm_device_id));
        struct nv_rs_nvkms_ioctl_params ip = {
            .cmd = 99u,
            .size = 64u,
            .address = (u64)(uintptr_t)alloc_buf,
        };
        assert(fops->unlocked_ioctl(&filp, NV_RS_NVKMS_IOCTL_IOWR, (unsigned long)(uintptr_t)&ip) == -EINVAL);

        ip.cmd = 0u;
        ip.size = sizeof(alloc_buf);
        ip.address = (u64)(uintptr_t)alloc_buf;
        assert(fops->unlocked_ioctl(&filp, NV_RS_NVKMS_IOCTL_IOWR, (unsigned long)(uintptr_t)&ip) == 0);
        u32 *reply = (u32 *)(alloc_buf + 624u);
        u32 status = reply[0];
        u32 dev_handle = reply[1];
        u32 num_heads = reply[3];
        u32 num_disps = reply[4];
        assert(status == 0 && dev_handle != 0 && num_heads == 2 && num_disps >= 1);
        assert(M.last_open_gpu_id == 0x202u);

        /* DECLARE_EVENT_INTEREST (cmd=33) */
        u32 ev_int[2] = { 0x3u, 0u };
        ip.cmd = 33u; ip.size = sizeof(ev_int); ip.address = (u64)(uintptr_t)ev_int;
        assert(fops->unlocked_ioctl(&filp, NV_RS_NVKMS_IOCTL_IOWR, (unsigned long)(uintptr_t)&ip) == 0);

        /* GET_NEXT_EVENT (cmd=32) on empty queue -> reply clears valid byte (offset 8) to 0 */
        u8 ev_buf[48];
        memset(ev_buf, 0xaa, sizeof(ev_buf));
        ip.cmd = 32u; ip.size = sizeof(ev_buf); ip.address = (u64)(uintptr_t)ev_buf;
        assert(fops->unlocked_ioctl(&filp, NV_RS_NVKMS_IOCTL_IOWR, (unsigned long)(uintptr_t)&ip) == 0);
        assert(ev_buf[8] == 0);

        /* ALLOC_SWAP_GROUP without ownership -> -EPERM */
        u32 sg_alloc[10];
        memset(sg_alloc, 0, sizeof(sg_alloc));
        sg_alloc[0] = dev_handle;
        sg_alloc[1] = 1u;
        ip.cmd = 46u; ip.size = sizeof(sg_alloc); ip.address = (u64)(uintptr_t)sg_alloc;
        assert(fops->unlocked_ioctl(&filp, NV_RS_NVKMS_IOCTL_IOWR, (unsigned long)(uintptr_t)&ip) == -EPERM);

        /* GRAB_OWNERSHIP (cmd=38), then ALLOC_SWAP_GROUP / FREE_SWAP_GROUP, then RELEASE_OWNERSHIP */
        u32 own_buf[2] = { dev_handle, 0u };
        ip.cmd = 38u; ip.size = sizeof(own_buf); ip.address = (u64)(uintptr_t)own_buf;
        assert(fops->unlocked_ioctl(&filp, NV_RS_NVKMS_IOCTL_IOWR, (unsigned long)(uintptr_t)&ip) == 0);
        assert(M.ownership_grab_calls == 1);

        ip.cmd = 46u; ip.size = sizeof(sg_alloc); ip.address = (u64)(uintptr_t)sg_alloc;
        assert(fops->unlocked_ioctl(&filp, NV_RS_NVKMS_IOCTL_IOWR, (unsigned long)(uintptr_t)&ip) == 0);
        assert(M.sg_alloc_calls == 1 && sg_alloc[9] >= 500u);

        u32 sg_free[3] = { dev_handle, sg_alloc[9], 0u };
        ip.cmd = 47u; ip.size = sizeof(sg_free); ip.address = (u64)(uintptr_t)sg_free;
        assert(fops->unlocked_ioctl(&filp, NV_RS_NVKMS_IOCTL_IOWR, (unsigned long)(uintptr_t)&ip) == 0);
        assert(M.sg_free_calls == 1);

        ip.cmd = 39u; ip.size = sizeof(own_buf); ip.address = (u64)(uintptr_t)own_buf;
        assert(fops->unlocked_ioctl(&filp, NV_RS_NVKMS_IOCTL_IOWR, (unsigned long)(uintptr_t)&ip) == 0);
        assert(M.ownership_release_calls == 1);

        /* FRAMEBUFFER_CONSOLE_DISABLED (cmd=65) */
        u32 fbcon_buf[2] = { dev_handle, 0u };
        ip.cmd = 65u; ip.size = sizeof(fbcon_buf); ip.address = (u64)(uintptr_t)fbcon_buf;
        assert(fops->unlocked_ioctl(&filp, NV_RS_NVKMS_IOCTL_IOWR, (unsigned long)(uintptr_t)&ip) == 0);

        /* FREE_DEVICE (cmd=1) */
        u32 free_buf[2] = { dev_handle, 0u };
        ip.cmd = 1u; ip.size = sizeof(free_buf); ip.address = (u64)(uintptr_t)free_buf;
        assert(fops->unlocked_ioctl(&filp, NV_RS_NVKMS_IOCTL_IOWR, (unsigned long)(uintptr_t)&ip) == 0);
        assert(M.state_rel_dev_calls >= 1);

        /* Release file -> cleans up file ownership & state */
        assert(fops->release(&ino, &filp) == 0);
        assert(M.ownership_rel_file_calls == 1);
        assert(M.state_rel_file_calls == 1);

        mock_modeset_module_exit();
        mock_modeset_assert_clean();
    }

    int main(void)
    {
        char name[64];
        if (!fgets(name, sizeof(name), stdin))
            return 2;
        size_t len = strlen(name);
        while (len > 0 && (name[len - 1] == '\n' || name[len - 1] == '\r'))
            name[--len] = '\0';

        if (strcmp(name, "init_kapi_enum") == 0) {
            test_init_kapi_and_enum();
        } else if (strcmp(name, "memory_bar1_revoke") == 0) {
            test_memory_and_bar1_revocation();
        } else if (strcmp(name, "semsurf_and_perms") == 0) {
            test_semsurf_and_permissions();
        } else if (strcmp(name, "rm_callbacks_vblank") == 0) {
            test_rm_callbacks_vblank_and_commit();
        } else if (strcmp(name, "chardev_ioctl_poll") == 0) {
            test_chardev_ioctl_and_poll();
        } else {
            fprintf(stderr, "unknown test case: %s\n", name);
            return 3;
        }
        return 0;
    }
    """
)


class ModesetHostTests(unittest.TestCase):
    _tmpdir: tempfile.TemporaryDirectory[str]
    _binary: pathlib.Path

    @classmethod
    def setUpClass(cls) -> None:
        cls._tmpdir = tempfile.TemporaryDirectory(prefix="nv_rs_modeset_host_")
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
        cls._binary = work / "modeset_host_test"

        cmd = cc_cmd() + [
            "-std=gnu11",
            "-UNDEBUG",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-Wno-unused-parameter",
            "-Wno-unused-function",
            f"-I{inc}",
            f"-I{REPO_ROOT / 'kernel-open' / 'nvidia-modeset'}",
            f"-I{REPO_ROOT / 'kernel-open' / 'common'}",
            str(REPO_ROOT / "kernel-open" / "nvidia-modeset" / "nvidia_rs_modeset.c"),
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
                f"nvidia_rs_modeset.c host compile failed ({res.returncode}):\n"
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
                f"nvidia_rs_modeset host test '{name}' failed ({exc.returncode}):\n"
                f"STDOUT:\n{exc.stdout}\nSTDERR:\n{exc.stderr}"
            )

    def test_init_kapi_and_enum(self) -> None:
        self._run_case("init_kapi_enum")

    def test_memory_and_bar1_revocation(self) -> None:
        self._run_case("memory_bar1_revoke")

    def test_semsurf_and_permissions(self) -> None:
        self._run_case("semsurf_and_perms")

    def test_rm_callbacks_vblank_and_commit(self) -> None:
        self._run_case("rm_callbacks_vblank")

    def test_chardev_ioctl_and_poll(self) -> None:
        self._run_case("chardev_ioctl_poll")


if __name__ == "__main__":
    unittest.main()
