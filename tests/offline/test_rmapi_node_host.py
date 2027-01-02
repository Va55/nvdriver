#!/usr/bin/env python3
"""Host-side unit tests compiling unmodified kernel-open/nvidia/rmapi_node.c."""

from __future__ import annotations

import pathlib
import re
import subprocess
import sys
import tempfile
import textwrap
import unittest

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO_ROOT / "tests" / "vm"))
from cc_helper import cc_cmd, run_probe  # noqa: E402

MOCK_HEADERS: dict[str, str] = {
    "mock_rmapi_state.h": textwrap.dedent(
        r"""
        #ifndef MOCK_RMAPI_STATE_H
        #define MOCK_RMAPI_STATE_H

        #include <assert.h>
        #include <asm-generic/errno.h>
        #include <asm-generic/ioctl.h>
        #include <ctype.h>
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
        typedef u64 resource_size_t;
        typedef unsigned int gfp_t;
        typedef unsigned short umode_t;
        typedef unsigned int __poll_t;
        typedef unsigned long vm_flags_t;
        typedef unsigned int vm_fault_t;
        typedef s64 ktime_t;
        typedef u32 compat_uptr_t;

        #define __KERNEL__ 1
        #define CONFIG_PROC_FS 1
        #define CONFIG_IOMMU_API 1
        #define __init
        #define __exit
        #define __user
        #define __iomem
        #define __force
        #define __rcu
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
        #define U8_MAX  ((u8)~0U)
        #define U16_MAX ((u16)~0U)
        #define U32_MAX ((u32)~0U)
        #define U64_MAX ((u64)~0ULL)
        #define S32_MAX ((s32)0x7fffffff)
        #define PAGE_SHIFT 12
        #define PAGE_SIZE  (1UL << PAGE_SHIFT)
        #define PAGE_MASK  (~(PAGE_SIZE - 1UL))
        #define PAGE_ALIGN(x) (((x) + PAGE_SIZE - 1UL) & PAGE_MASK)
        #define offset_in_page(p) ((unsigned long)(p) & ~PAGE_MASK)
        #define PFN_PHYS(x) ((phys_addr_t)(x) << PAGE_SHIFT)
        #define PHYS_PFN(x) ((unsigned long)((x) >> PAGE_SHIFT))
        #define ARCH_KMALLOC_MINALIGN 8
        #define MAX_ORDER 10
        #define MAX_PAGE_ORDER 10
        #define HZ 250
        #define NSEC_PER_SEC 1000000000LL
        #define NSEC_PER_MSEC 1000000LL
        #define NSEC_PER_USEC 1000LL
        #define LINUX_VERSION_CODE 0x060800
        #define KERNEL_VERSION(a, b, c) (((a) << 16) + ((b) << 8) + (c))
        #define UTS_RELEASE "6.8.0-mock"
        #define UTS_VERSION "#1 SMP MOCK"
        #ifndef ERESTARTSYS
        #define ERESTARTSYS 512
        #endif

        #define GFP_KERNEL 0u
        #define GFP_NOWAIT 0x2u
        #define GFP_ATOMIC 1u
        #define __GFP_ZERO 2u
        #define __GFP_NOWARN 4u
        #define __GFP_HIGHMEM 8u
        #define __GFP_ACCOUNT 16u
        #define __GFP_COMP 32u
        #define __GFP_NORETRY 64u
        #define __GFP_RETRY_MAYFAIL 128u
        #define __GFP_DMA32 256u
        #define GFP_USER 512u
        #define GFP_KERNEL_ACCOUNT (GFP_KERNEL | __GFP_ACCOUNT)
        static inline bool gfpflags_allow_blocking(gfp_t gfp_flags) {
            return !(gfp_flags & GFP_ATOMIC);
        }
        #define WQ_UNBOUND 1u
        #define WQ_HIGHPRI 2u
        #define WQ_MEM_RECLAIM 4u
        enum dma_data_direction {
            DMA_BIDIRECTIONAL = 0,
            DMA_TO_DEVICE = 1,
            DMA_FROM_DEVICE = 2,
            DMA_NONE = 3,
        };
        #define DMA_ATTR_SKIP_CPU_SYNC (1UL << 5)
        #define DMA_BIT_MASK(n) (((n) == 64) ? ~0ULL : ((1ULL << (n)) - 1ULL))
        #define IOMMU_DOMAIN_IDENTITY 2u
        #define MISC_DYNAMIC_MINOR 255
        #define EPOLLIN     0x00000001u
        #define EPOLLPRI    0x00000002u
        #define EPOLLRDNORM 0x00000040u
        #define EPOLLERR    0x00000008u
        #define EPOLLHUP    0x00000010u

        #define VM_READ       0x00000001UL
        #define VM_WRITE      0x00000002UL
        #define VM_EXEC       0x00000004UL
        #define VM_SHARED     0x00000008UL
        #define VM_MAYWRITE   0x00000020UL
        #define VM_MAYSHARE   0x00000080UL
        #define VM_IO         0x00004000UL
        #define VM_DONTEXPAND 0x00040000UL
        #define VM_PFNMAP     0x00000400UL
        #define VM_MIXEDMAP   0x10000000UL
        #define VM_DONTCOPY   0x00020000UL
        #define VM_DONTDUMP   0x04000000UL
        #define VM_WIPEONFORK 0x08000000UL
        #define VM_FAULT_OOM     0x0001u
        #define VM_FAULT_SIGBUS  0x0002u
        #define VM_FAULT_NOPAGE  0x0100u
        #define VM_FAULT_RETRY   0x0400u
        #define VM_FAULT_ERROR   (VM_FAULT_OOM | VM_FAULT_SIGBUS)
        #define FAULT_FLAG_ALLOW_RETRY 0x04u
        #define FOLL_WRITE    0x01u
        #define FOLL_LONGTERM 0x10u
        #define CAP_SYS_ADMIN 21
        #define CAP_SYS_NICE  23
        #define CAP_IPC_LOCK  14
        #define RLIMIT_MEMLOCK 8
        #define O_CLOEXEC  02000000
        #define O_NONBLOCK 00004000
        #define O_RDWR     00000002
        #define LOOKUP_FOLLOW 1u
        #define MAX_LFS_FILESIZE ((loff_t)0x7fffffffffffffffLL)
        #ifndef S_ISREG
        #define S_ISREG(m) (((m) & 0170000) == 0100000)
        #endif
        #define IORESOURCE_ROM_SHADOW (1UL << 28)
        #define PCI_ROM_RESOURCE 6
        #define PCI_BASE_CLASS_DISPLAY 0x03
        #define PCI_CLASS_BRIDGE_HOST 0x0600
        #define PCI_ANY_ID (~0u)
        #define PCI_VENDOR_ID_NVIDIA 0x10de
        #define PCI_EXP_LNKSTA 0x12
        #define PCI_EXP_LNKCAP 0x0c
        #define PCI_EXP_DEVCTL 0x08
        #define PCI_EXP_LNKSTA_CLS 0x000fu
        #define PCI_EXP_LNKSTA_NLW 0x03f0u
        #define PCI_EXP_LNKSTA_NLW_SHIFT 4
        #define NUMA_NO_NODE (-1)
        #define SHRINK_STOP (~0UL)
        #define SHRINK_EMPTY (~0UL - 1UL)
        #define DEFAULT_SEEKS 2
        #define TASK_COMM_LEN 16
        #define TASK_UNINTERRUPTIBLE 2
        #define PIDTYPE_PID 0
        #define PIDTYPE_TGID 1
        #define PID_MAX_LIMIT 4194304
        #define VERIFY_WRITE 1
        #define MAX_ERRNO 4095
        #define MKDEV(ma, mi) (((dev_t)(ma) << 20) | ((dev_t)(mi) & 0xfffff))
        #define MAJOR(dev) ((unsigned int)((dev) >> 20))
        #define MINOR(dev) ((unsigned int)((dev) & 0xfffff))

        #define min(a, b) ((a) < (b) ? (a) : (b))
        #define max(a, b) ((a) > (b) ? (a) : (b))
        #define min_t(type, a, b) ((type)(a) < (type)(b) ? (type)(a) : (type)(b))
        #define max_t(type, a, b) ((type)(a) > (type)(b) ? (type)(a) : (type)(b))
        #define clamp_t(type, v, lo, hi) min_t(type, max_t(type, v, lo), hi)
        #define swap(a, b) do { __typeof__(a) __tmp = (a); (a) = (b); (b) = __tmp; } while (0)
        #define DIV_ROUND_UP(n, d) (((n) + (d) - 1) / (d))
        #define ALIGN(x, a) (((x) + (a) - 1) & ~((__typeof__(x))(a) - 1))
        #define ALIGN_DOWN(x, a) ((x) & ~((__typeof__(x))(a) - 1))
        #define IS_ALIGNED(x, a) (((x) & ((__typeof__(x))(a) - 1)) == 0)
        #define is_power_of_2(n) ((n) != 0 && (((n) & ((n) - 1)) == 0))
        static inline size_t array_size(size_t a, size_t b) {
            size_t out;
            return __builtin_mul_overflow(a, b, &out) ? SIZE_MAX : out;
        }
        static inline size_t __size_add(size_t a, size_t b) {
            size_t out;
            return __builtin_add_overflow(a, b, &out) ? SIZE_MAX : out;
        }
        #define struct_size(p, member, count) \
            __size_add(sizeof(*(p)), array_size((size_t)(count), sizeof((p)->member[0])))
        static inline void __user *u64_to_user_ptr(u64 x) { return (void __user *)(uintptr_t)x; }
        static inline u64 div_u64(u64 dividend, u32 divisor) { return dividend / divisor; }
        static inline u64 div64_u64(u64 dividend, u64 divisor) { return dividend / divisor; }
        static inline unsigned int hweight32(u32 w) { return (unsigned int)__builtin_popcount(w); }
        static inline unsigned int hweight64(u64 w) { return (unsigned int)__builtin_popcountll(w); }
        static inline unsigned long __ffs(unsigned long word) { return (unsigned long)__builtin_ctzl(word); }
        static inline int fls(unsigned int x) { return x ? (32 - __builtin_clz(x)) : 0; }
        static inline int check_mul_overflow(u64 a, u64 b, u64 *d) { return __builtin_mul_overflow(a, b, d); }
        static inline int check_add_overflow(u64 a, u64 b, u64 *d) { return __builtin_add_overflow(a, b, d); }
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
        static inline int scnprintf(char *buf, size_t size, const char *fmt, ...) {
            if (!size) return 0;
            va_list ap;
            va_start(ap, fmt);
            int n = vsnprintf(buf, size, fmt, ap);
            va_end(ap);
            if (n < 0) return 0;
            return (size_t)n >= size ? (int)(size - 1) : n;
        }
        static inline int kstrtou32(const char *s, unsigned int base, u32 *res) {
            char *end = NULL;
            unsigned long v = strtoul(s, &end, (int)base);
            if (end == s) return -EINVAL;
            *res = (u32)v;
            return 0;
        }
        static inline int kstrtos32(const char *s, unsigned int base, s32 *res) {
            char *end = NULL;
            long v = strtol(s, &end, (int)base);
            if (end == s) return -EINVAL;
            *res = (s32)v;
            return 0;
        }
        static inline int kstrtoint(const char *s, unsigned int base, int *res) {
            s32 v = 0;
            int rc = kstrtos32(s, base, &v);
            if (rc == 0) *res = (int)v;
            return rc;
        }
        static inline int kstrtouint(const char *s, unsigned int base, unsigned int *res) {
            u32 v = 0;
            int rc = kstrtou32(s, base, &v);
            if (rc == 0) *res = (unsigned int)v;
            return rc;
        }
        static inline int kstrtoul(const char *s, unsigned int base, unsigned long *res) {
            char *end = NULL;
            unsigned long v = strtoul(s, &end, (int)base);
            if (end == s) return -EINVAL;
            *res = v;
            return 0;
        }
        static inline int kstrtobool(const char *s, bool *res) {
            if (!s) return -EINVAL;
            if (s[0] == '1' || s[0] == 'y' || s[0] == 'Y') { *res = true; return 0; }
            if (s[0] == '0' || s[0] == 'n' || s[0] == 'N') { *res = false; return 0; }
            return -EINVAL;
        }
        static inline char *skip_spaces(const char *str) {
            while (*str && isspace((unsigned char)*str)) str++;
            return (char *)str;
        }
        static inline char *strim(char *s) {
            while (*s && isspace((unsigned char)*s)) s++;
            size_t len = strlen(s);
            while (len > 0 && isspace((unsigned char)s[len - 1])) s[--len] = '\0';
            return s;
        }
        static inline void sort(void *base, size_t num, size_t size,
                                int (*cmp)(const void *, const void *),
                                void (*swap_func)(void *, void *, int)) {
            (void)swap_func;
            qsort(base, num, size, cmp);
        }

        static inline void *ERR_PTR(long error) { return (void *)(intptr_t)error; }
        static inline long PTR_ERR(const void *ptr) { return (long)(intptr_t)ptr; }
        static inline bool IS_ERR(const void *ptr) { return (uintptr_t)ptr >= (uintptr_t)-4095L; }
        static inline bool IS_ERR_OR_NULL(const void *ptr) { return !ptr || IS_ERR(ptr); }

        #define pr_info(fmt, ...)  do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
        #define pr_warn(fmt, ...)  do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
        #define pr_err(fmt, ...)   do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
        #define pr_debug(fmt, ...) do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
        #define pr_notice(fmt, ...) do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
        #define pr_info_ratelimited(fmt, ...) do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
        #define pr_warn_ratelimited(fmt, ...) do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
        #define pr_err_ratelimited(fmt, ...)  do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
        #define pr_info_once(fmt, ...)        do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
        #define pr_warn_once(fmt, ...)        do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
        #define pr_err_once(fmt, ...)         do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
        struct ratelimit_state { int interval; int burst; };
        #define DEFINE_RATELIMIT_STATE(name, iv, br) struct ratelimit_state name = { (iv), (br) }
        static inline int __ratelimit(struct ratelimit_state *rs) { (void)rs; return 1; }
        #define dev_warn(dev, fmt, ...)       do { (void)(dev); if (0) printf(fmt, ##__VA_ARGS__); } while (0)
        #define WARN_ON(cond) ({ int __c = !!(cond); __c; })
        #define WARN_ON_ONCE(cond) WARN_ON(cond)

        #define EXPORT_SYMBOL(sym)
        #define EXPORT_SYMBOL_GPL(sym)
        #define MODULE_LICENSE(x)
        #define MODULE_DESCRIPTION(x)
        #define MODULE_PARM_DESC(name, desc)
        #define module_param(name, type, perm)
        #define module_param_named(ext, var, type, perm)
        #define module_param_cb(name, ops, arg, perm) \
            static const void *const __nv_rs_param_ops_##name __attribute__((unused)) = (ops)
        struct kernel_param { void *arg; };
        struct kernel_param_ops {
            int (*set)(const char *val, const struct kernel_param *kp);
            int (*get)(char *buffer, const struct kernel_param *kp);
        };
        static inline int param_get_charp(char *buf, const struct kernel_param *kp) {
            const char *s = *(const char **)kp->arg;
            return snprintf(buf, 256, "%s\n", s ? s : "");
        }
        static inline int param_get_int(char *buf, const struct kernel_param *kp) {
            return snprintf(buf, 32, "%d\n", *(int *)kp->arg);
        }
        static inline int param_set_int(const char *val, const struct kernel_param *kp) {
            return kstrtoint(val, 0, (int *)kp->arg);
        }
        static inline int param_get_uint(char *buf, const struct kernel_param *kp) {
            return snprintf(buf, 32, "%u\n", *(unsigned int *)kp->arg);
        }
        static inline int param_set_uint(const char *val, const struct kernel_param *kp) {
            return kstrtouint(val, 0, (unsigned int *)kp->arg);
        }
        static inline int param_get_bool(char *buf, const struct kernel_param *kp) {
            return snprintf(buf, 8, "%c\n", *(bool *)kp->arg ? 'Y' : 'N');
        }
        static inline int param_set_bool(const char *val, const struct kernel_param *kp) {
            return kstrtobool(val, (bool *)kp->arg);
        }

        /* ---- Bitmaps ---- */
        #define BITS_PER_LONG (sizeof(unsigned long) * 8)
        #define BITS_TO_LONGS(nr) DIV_ROUND_UP(nr, BITS_PER_LONG)
        #define DECLARE_BITMAP(name, bits) unsigned long name[BITS_TO_LONGS(bits)]
        static inline void set_bit(unsigned long nr, unsigned long *addr) {
            addr[nr / BITS_PER_LONG] |= (1UL << (nr % BITS_PER_LONG));
        }
        static inline void __set_bit(unsigned long nr, unsigned long *addr) { set_bit(nr, addr); }
        static inline void clear_bit(unsigned long nr, unsigned long *addr) {
            addr[nr / BITS_PER_LONG] &= ~(1UL << (nr % BITS_PER_LONG));
        }
        static inline bool test_bit(unsigned long nr, const unsigned long *addr) {
            return (addr[nr / BITS_PER_LONG] & (1UL << (nr % BITS_PER_LONG))) != 0;
        }
        static inline bool test_and_set_bit(unsigned long nr, unsigned long *addr) {
            bool old = test_bit(nr, addr); set_bit(nr, addr); return old;
        }
        static inline bool __test_and_set_bit(unsigned long nr, unsigned long *addr) {
            return test_and_set_bit(nr, addr);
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

        /* ---- Atomics, Refcounts, kref, Locks, Completion, Waitqueue, Workqueues ---- */
        typedef struct { int counter; } atomic_t;
        typedef struct { s64 counter; } atomic64_t;
        typedef struct { long counter; } atomic_long_t;
        typedef struct { atomic_t refs; } refcount_t;
        struct kref { refcount_t refcount; };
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
        static inline void atomic_add(int i, atomic_t *v) { v->counter += i; }
        static inline void atomic_sub(int i, atomic_t *v) { v->counter -= i; }
        static inline int atomic_add_return(int i, atomic_t *v) { v->counter += i; return v->counter; }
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
        static inline void atomic64_dec(atomic64_t *v) { v->counter--; }
        static inline s64 atomic64_inc_return(atomic64_t *v) { return ++v->counter; }
        static inline s64 atomic64_add_return(s64 i, atomic64_t *v) { v->counter += i; return v->counter; }
        static inline void atomic64_add(s64 i, atomic64_t *v) { v->counter += i; }
        static inline void atomic64_sub(s64 i, atomic64_t *v) { v->counter -= i; }
        static inline s64 atomic64_xchg(atomic64_t *v, s64 n) {
            s64 cur = v->counter; v->counter = n; return cur;
        }
        static inline s64 atomic64_cmpxchg(atomic64_t *v, s64 old, s64 n) {
            s64 cur = v->counter;
            if (cur == old) v->counter = n;
            return cur;
        }
        static inline bool atomic_long_inc_not_zero(atomic_long_t *v) {
            if (v->counter == 0) return false;
            v->counter++;
            return true;
        }
        #define cmpxchg(ptr, old, new_val) ({ \
            __typeof__(*(ptr)) __old = (old); \
            __typeof__(*(ptr)) __cur = *(ptr); \
            if (__cur == __old) *(ptr) = (new_val); \
            __cur; \
        })
        #define cmpxchg64(ptr, old, new_val) cmpxchg(ptr, old, new_val)
        static inline void refcount_set(refcount_t *r, int n) { atomic_set(&r->refs, n); }
        static inline void refcount_inc(refcount_t *r) { assert(atomic_read(&r->refs) > 0); r->refs.counter++; }
        static inline bool refcount_inc_not_zero(refcount_t *r) {
            if (atomic_read(&r->refs) == 0) return false;
            r->refs.counter++;
            return true;
        }
        static inline bool refcount_dec_and_test(refcount_t *r) {
            assert(atomic_read(&r->refs) > 0);
            return --r->refs.counter == 0;
        }
        static inline void kref_init(struct kref *k) { refcount_set(&k->refcount, 1); }
        static inline void kref_get(struct kref *k) { refcount_inc(&k->refcount); }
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
        #define lockdep_assert_held(l) assert((l)->locked != 0)
        #define lockdep_is_held(l) ((l)->locked != 0)

        struct rw_semaphore { int readers; int writer; };
        #define DECLARE_RWSEM(x) struct rw_semaphore x = { 0, 0 }
        static inline void init_rwsem(struct rw_semaphore *s) { s->readers = 0; s->writer = 0; }

        struct completion { unsigned int done; };
        static inline void init_completion(struct completion *c) { c->done = 0; }
        static inline void complete(struct completion *c) { c->done++; }
        static inline void complete_all(struct completion *c) { c->done = 1; }
        static inline bool completion_done(struct completion *c) { return c->done != 0; }
        static inline void wait_for_completion(struct completion *c) { assert(c->done != 0); }
        static inline unsigned long wait_for_completion_timeout(struct completion *c, unsigned long t) {
            return c->done ? (t ? t : 1UL) : 0UL;
        }

        typedef struct { int wakes; } wait_queue_head_t;
        typedef struct { int dummy; } wait_queue_entry_t;
        #define DECLARE_WAIT_QUEUE_HEAD(x) wait_queue_head_t x = { 0 }
        #define DEFINE_WAIT(name) wait_queue_entry_t name = { 0 }
        static inline void init_waitqueue_head(wait_queue_head_t *q) { q->wakes = 0; }
        static inline bool waitqueue_active(wait_queue_head_t *q) { (void)q; return false; }
        static inline void prepare_to_wait(wait_queue_head_t *q, wait_queue_entry_t *w, int state) {
            (void)q; (void)w; (void)state;
        }
        static inline void finish_wait(wait_queue_head_t *q, wait_queue_entry_t *w) { (void)q; (void)w; }
        static inline void schedule(void) {}
        static inline void wake_up(wait_queue_head_t *q) { q->wakes++; }
        static inline void wake_up_all(wait_queue_head_t *q) { q->wakes++; }
        static inline void wake_up_interruptible(wait_queue_head_t *q) { q->wakes++; }
        static inline void wake_up_interruptible_all(wait_queue_head_t *q) { q->wakes++; }
        static inline void wake_up_interruptible_poll(wait_queue_head_t *q, __poll_t key) {
            (void)key; q->wakes++;
        }
        #define wait_event(wq, cond) do { assert(cond); (void)(wq); } while (0)
        #define wait_event_interruptible(wq, cond) ({ assert(cond); (void)(wq); 0; })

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
        extern struct workqueue_struct *system_wq;
        extern struct workqueue_struct *system_unbound_wq;
        extern struct workqueue_struct *system_freezable_wq;
        #define INIT_WORK(w, f) do { (w)->func = (f); } while (0)
        #define INIT_DELAYED_WORK(dw, f) do { (dw)->work.func = (f); } while (0)
        #define DECLARE_WORK(n, f) struct work_struct n = { .func = (f) }
        #define DECLARE_DELAYED_WORK(n, f) struct delayed_work n = { .work = { .func = (f) } }
        static inline struct delayed_work *to_delayed_work(struct work_struct *work) {
            return container_of(work, struct delayed_work, work);
        }

        struct rcu_head { void *next; };
        static inline void rcu_read_lock(void) {}
        static inline void rcu_read_unlock(void) {}
        static inline void synchronize_rcu(void) {}
        #define rcu_dereference(p) (p)
        #define rcu_assign_pointer(p, v) do { (p) = (v); } while (0)
        #define kfree_rcu(ptr, field) do { (void)&(ptr)->field; kfree(ptr); } while (0)

        /* ---- CPU / x86 / screen_info / shrinker / procfs / seq_file / sysfs / cdev ---- */
        struct cpuinfo_x86 {
            u8 x86;
            u8 x86_vendor;
            u8 x86_model;
            u8 x86_stepping;
            u16 x86_cache_size;
            u16 x86_clflush_size;
            u16 x86_max_cores;
            char x86_model_id[64];
        };
        extern struct cpuinfo_x86 boot_cpu_data;
        #define X86_VENDOR_INTEL 0
        #define X86_VENDOR_AMD   2
        #define X86_FEATURE_SSE  1
        #define X86_FEATURE_SSE2 2
        #define X86_FEATURE_PAT  3
        #define X86_FEATURE_AVX  4
        #define X86_FEATURE_AVX2 5
        #define X86_FEATURE_CLFLUSH 6
        static inline bool boot_cpu_has(int bit) { (void)bit; return true; }
        static inline bool pat_enabled(void) { return true; }
        extern unsigned int tsc_khz;
        static inline unsigned int num_online_cpus(void) { return 4; }
        static inline unsigned int num_possible_cpus(void) { return 4; }
        static inline int numa_node_id(void) { return 0; }
        static inline int dev_to_node(void *dev) { (void)dev; return 0; }
        static inline void cond_resched(void) {}

        struct screen_info {
            u32 lfb_base;
            u32 ext_lfb_base;
            u32 lfb_size;
            u16 lfb_width;
            u16 lfb_height;
            u16 lfb_depth;
            u16 lfb_linelength;
            u32 capabilities;
        };
        #define VIDEO_CAPABILITY_64BIT_BASE (1u << 1)
        extern struct screen_info screen_info;

        struct shrink_control { gfp_t gfp_mask; unsigned long nr_to_scan; };
        struct shrinker {
            unsigned long (*count_objects)(struct shrinker *, struct shrink_control *);
            unsigned long (*scan_objects)(struct shrinker *, struct shrink_control *);
            long batch;
            int seeks;
            void *private_data;
            bool registered;
        };

        struct kobject { struct kobject *parent; };
        struct module_kobject { struct kobject kobj; };
        struct module { int refs; struct module_kobject mkobj; };

        struct seq_file {
            void *private;
            char buf[2048];
            size_t count;
        };
        static inline void seq_printf(struct seq_file *m, const char *fmt, ...) {
            if (!m || m->count >= sizeof(m->buf) - 1) return;
            va_list ap;
            va_start(ap, fmt);
            int n = vsnprintf(m->buf + m->count, sizeof(m->buf) - m->count, fmt, ap);
            va_end(ap);
            if (n > 0) {
                size_t rem = sizeof(m->buf) - 1 - m->count;
                m->count += (size_t)n < rem ? (size_t)n : rem;
            }
        }
        static inline void seq_puts(struct seq_file *m, const char *s) { seq_printf(m, "%s", s); }
        static inline void seq_putc(struct seq_file *m, char c) { seq_printf(m, "%c", c); }

        struct inode;
        struct file;
        struct qstr {
            const unsigned char *name;
            u32 len;
        };
        struct dentry {
            spinlock_t d_lock;
            struct qstr d_name;
        };
        struct path {
            struct dentry *dentry;
        };
        struct proc_dir_entry {
            char name[64];
            void *data;
            int (*show)(struct seq_file *, void *);
            int live;
            struct proc_dir_entry *parent;
            struct list_head children;
            struct list_head sibling;
        };
        struct proc_ops {
            int (*proc_open)(struct inode *, struct file *);
            ssize_t (*proc_read)(struct file *, char __user *, size_t, loff_t *);
            ssize_t (*proc_write)(struct file *, const char __user *, size_t, loff_t *);
            loff_t (*proc_lseek)(struct file *, loff_t, int);
            int (*proc_release)(struct inode *, struct file *);
        };
        static inline int single_open(struct file *f, int (*show)(struct seq_file *, void *), void *data) {
            (void)f; (void)show; (void)data; return 0;
        }
        static inline int single_release(struct inode *i, struct file *f) { (void)i; (void)f; return 0; }
        static inline ssize_t seq_read(struct file *f, char __user *b, size_t s, loff_t *p) {
            (void)f; (void)b; (void)s; (void)p; return 0;
        }
        static inline loff_t seq_lseek(struct file *f, loff_t o, int w) { (void)f; (void)o; (void)w; return 0; }
        static inline int nonseekable_open(struct inode *i, struct file *f) { (void)i; (void)f; return 0; }
        static inline void *pde_data(const struct inode *i);

        /* ---- Pages / MM / VM / SG / PCI / Device / Cdev / Miscdev / PID / Cred ---- */
        typedef struct { u64 pgprot; } pgprot_t;
        #define pgprot_val(x) ((x).pgprot)
        #define __pgprot(x) ((pgprot_t){ (x) })
        #define PAGE_KERNEL __pgprot(0x1ULL)
        static inline pgprot_t vm_get_page_prot(vm_flags_t vm_flags) { return __pgprot((u64)vm_flags); }
        static inline pgprot_t pgprot_writecombine(pgprot_t p) { return __pgprot(p.pgprot | 0x10ULL); }
        static inline pgprot_t pgprot_noncached(pgprot_t p) { return __pgprot(p.pgprot | 0x20ULL); }
        static inline pgprot_t pgprot_decrypted(pgprot_t p) { return p; }
        #define VM_MAP 0x0004u

        struct page {
            void *addr;
            u64 pfn;
            int refs;
            int nid;
            int order;
        };
        static inline int page_count(struct page *page) { return page ? page->refs : 0; }
        static inline bool PageCompound(struct page *page) { (void)page; return false; }
        static inline bool PageHighMem(struct page *page) { (void)page; return false; }
        static inline bool PageSlab(struct page *page) { (void)page; return false; }
        static inline void clear_page(void *addr) { if (addr) memset(addr, 0, PAGE_SIZE); }
        static inline void clear_highpage(struct page *page) { if (page && page->addr) memset(page->addr, 0, PAGE_SIZE); }
        static inline bool is_vmalloc_addr(const void *x) { (void)x; return false; }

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
        #define sg_page(sg) ((sg)->page)
        static inline phys_addr_t sg_phys(const struct scatterlist *sg) {
            return (sg && sg->page) ? ((sg->page->pfn << PAGE_SHIFT) + sg->offset) : 0;
        }
        static inline void sg_set_page(struct scatterlist *sg, struct page *page,
                                       unsigned int len, unsigned int offset) {
            sg->page = page;
            sg->length = len;
            sg->offset = offset;
        }
        static inline struct scatterlist *sg_next(struct scatterlist *sg) { return sg + 1; }
        #define for_each_sg(sgl, sg, nr, i) for ((i) = 0, (sg) = (sgl); (i) < (nr); (i)++, (sg)++)
        #define for_each_sgtable_sg(sgt, sg, i) for_each_sg((sgt)->sgl, sg, (sgt)->orig_nents, i)
        #define for_each_sgtable_dma_sg(sgt, sg, i) for_each_sg((sgt)->sgl, sg, (sgt)->nents, i)

        #define DIV_ROUND_UP_ULL(ll, d) (((u64)(ll) + (u64)(d) - 1ULL) / (u64)(d))
        static inline size_t str_has_prefix(const char *str, const char *prefix) {
            size_t len = strlen(prefix);
            return (str && strncmp(str, prefix, len) == 0) ? len : 0;
        }

        struct bus_type { const char *name; };
        extern struct bus_type pci_bus_type;
        struct device;
        struct iommu_device { struct device *dev; };
        struct dev_iommu { struct iommu_device *iommu_dev; };
        struct iommu_domain { unsigned int type; unsigned long pgsize_bitmap; };
        struct device {
            struct bus_type *bus;
            int refs;
            const char *init_name;
            void *driver_data;
            struct dev_iommu *iommu;
            u64 bus_dma_limit;
            u64 dma_mask_val;
        };
        static inline const char *dev_name(const struct device *dev) {
            return (dev && dev->init_name) ? dev->init_name : "";
        }
        static inline unsigned long dma_get_seg_boundary(struct device *dev) {
            (void)dev; return ~0UL;
        }
        struct resource {
            resource_size_t start;
            resource_size_t end;
            const char *name;
            unsigned long flags;
            struct resource *child;
        };
        static inline resource_size_t resource_size(const struct resource *res) {
            return res->end >= res->start ? (res->end - res->start + 1) : 0;
        }
        struct pci_bus {
            unsigned char number;
            int domain_nr;
            struct pci_dev *self;
        };
        struct pci_dev {
            struct device dev;
            struct pci_bus *bus;
            unsigned int devfn;
            u8 pcie_type;
            u16 vendor;
            u16 device;
            u16 subsystem_vendor;
            u16 subsystem_device;
            u8 revision;
            u32 class;
            u32 irq;
            u64 dma_mask;
            bool untrusted;
            struct resource resource[11];
            int refs;
        };
        #define CONFIG_PCI 1
        #define dev_is_pci(d) ((d) && (d)->bus == &pci_bus_type)
        #define to_pci_dev(d) container_of(d, struct pci_dev, dev)
        #define PCI_DEVFN(slot, func) ((((slot) & 0x1f) << 3) | ((func) & 0x07))
        #define PCI_SLOT(devfn) (((devfn) >> 3) & 0x1f)
        #define PCI_FUNC(devfn) ((devfn) & 0x07)
        #define PCI_EXP_TYPE_ROOT_PORT 0x4
        static inline bool pci_is_pcie(struct pci_dev *dev) { (void)dev; return true; }
        static inline u16 pci_dev_id(struct pci_dev *dev) { return (dev->bus->number << 8) | dev->devfn; }
        static inline u64 pci_get_dsn(struct pci_dev *dev) { (void)dev; return 0ULL; }
        static inline int pci_domain_nr(struct pci_bus *bus) { return bus ? bus->domain_nr : 0; }
        static inline resource_size_t pci_resource_start(struct pci_dev *p, int bar) { return p->resource[bar].start; }
        static inline resource_size_t pci_resource_end(struct pci_dev *p, int bar) { return p->resource[bar].end; }
        static inline resource_size_t pci_resource_len(struct pci_dev *p, int bar) {
            return p->resource[bar].end >= p->resource[bar].start && p->resource[bar].end ?
                (p->resource[bar].end - p->resource[bar].start + 1) : 0;
        }
        static inline unsigned long pci_resource_flags(struct pci_dev *p, int bar) { return p->resource[bar].flags; }

        struct class { const char *name; char *(*devnode)(const struct device *dev, umode_t *mode); };
        struct file_operations;
        struct cdev {
            struct module *owner;
            const struct file_operations *ops;
            dev_t dev;
            unsigned int count;
            bool added;
        };
        struct miscdevice {
            int minor;
            const char *name;
            const struct file_operations *fops;
            struct device *parent;
            umode_t mode;
        };
        struct address_space { int dummy; };
        struct inode {
            umode_t i_mode;
            dev_t i_rdev;
            struct address_space *i_mapping;
            void *i_private;
        };
        static inline void *pde_data(const struct inode *i) { return i ? i->i_private : NULL; }
        static inline unsigned int iminor(const struct inode *i) { return MINOR(i->i_rdev); }
        static inline unsigned int imajor(const struct inode *i) { return MAJOR(i->i_rdev); }

        typedef struct { u32 val; } kuid_t;
        typedef struct { u32 val; } kgid_t;
        typedef struct { u64 val; } kernel_cap_t;
        #define KUIDT_INIT(v) ((kuid_t){ (v) })
        #define KGIDT_INIT(v) ((kgid_t){ (v) })
        static inline u32 __kuid_val(kuid_t uid) { return uid.val; }
        struct user_namespace { int dummy; };
        extern struct user_namespace init_user_ns;
        struct cred {
            kuid_t uid;
            kuid_t euid;
            kgid_t gid;
            struct user_namespace *user_ns;
            kernel_cap_t cap_effective;
        };
        static inline bool cap_raised(kernel_cap_t c, int flag) {
            return (c.val & (1ULL << flag)) != 0;
        }

        struct vm_area_struct;
        struct vm_fault {
            struct vm_area_struct *vma;
            unsigned long pgoff;
            unsigned long address;
            unsigned int flags;
            struct page *page;
        };
        struct vm_operations_struct {
            void (*open)(struct vm_area_struct *vma);
            void (*close)(struct vm_area_struct *vma);
            vm_fault_t (*fault)(struct vm_fault *vmf);
        };
        struct vm_area_struct {
            unsigned long vm_start;
            unsigned long vm_end;
            unsigned long vm_pgoff;
            vm_flags_t vm_flags;
            pgprot_t vm_page_prot;
            const struct vm_operations_struct *vm_ops;
            void *vm_private_data;
            struct file *vm_file;
            struct mm_struct *vm_mm;
        };
        struct file_operations {
            struct module *owner;
            int (*open)(struct inode *, struct file *);
            int (*release)(struct inode *, struct file *);
            __poll_t (*poll)(struct file *, poll_table *);
            long (*unlocked_ioctl)(struct file *, unsigned int, unsigned long);
            long (*compat_ioctl)(struct file *, unsigned int, unsigned long);
            int (*mmap)(struct file *, struct vm_area_struct *);
        };
        struct file {
            struct inode *f_inode;
            struct address_space *f_mapping;
            const struct file_operations *f_op;
            const struct cred *f_cred;
            struct path f_path;
            unsigned int f_flags;
            atomic_long_t f_count;
            void *private_data;
            int refs;
        };
        static inline struct inode *file_inode(const struct file *f) { return f->f_inode; }
        static inline bool file_ns_capable(const struct file *file, struct user_namespace *ns, int cap) {
            if (!file || !file->f_cred) return true;
            return file->f_cred->user_ns == ns && cap_raised(file->f_cred->cap_effective, cap);
        }

        struct pid_namespace { int level; };
        extern struct pid_namespace init_pid_ns;
        struct pid { int nr; int refs; };
        struct signal_struct { int dummy; };
        struct mm_struct {
            int mmap_read_locks;
            int mm_count;
            atomic64_t pinned_vm;
        };
        struct vma_iterator { int done; };
        #define VMA_ITERATOR(name, mm, addr) struct vma_iterator name = { .done = 0 }; (void)(mm); (void)(addr)
        #define for_each_vma(vmi, vma) for ((vma) = NULL; (vmi).done != 0; (vmi).done = 0)
        static inline struct vm_area_struct *find_vma(struct mm_struct *mm, unsigned long addr) {
            (void)mm; (void)addr; return NULL;
        }
        static inline struct vm_area_struct *find_vma_intersection(struct mm_struct *mm,
                                                                   unsigned long start_addr,
                                                                   unsigned long end_addr) {
            (void)mm; (void)start_addr; (void)end_addr; return NULL;
        }
        struct task_struct {
            char comm[TASK_COMM_LEN];
            int pid;
            int tgid;
            int exit_state;
            u64 start_time;
            u64 start_boottime;
            int prio;
            struct mm_struct *mm;
            struct task_struct *group_leader;
            struct signal_struct *signal;
            const struct cred *cred;
            struct pid_namespace *ns;
            void *files;
        };
        #define __for_each_thread(sig, t) for ((t) = NULL; 0 && (sig) != NULL; )
        static inline bool pid_alive(const struct task_struct *p) { return p != NULL; }
        static inline const struct cred *__task_cred(const struct task_struct *t) { return t->cred; }
        static inline void task_lock(struct task_struct *p) { (void)p; }
        static inline void task_unlock(struct task_struct *p) { (void)p; }
        static inline u32 from_kuid_munged(void *ns, kuid_t uid) { (void)ns; return uid.val; }
        static inline void *current_user_ns(void) { return &init_user_ns; }
        static inline int task_nice(const struct task_struct *t) { (void)t; return 0; }
        static inline int task_pid_nr(struct task_struct *t) { return t->pid; }
        static inline int task_tgid_nr(struct task_struct *t) { return t->tgid; }
        static inline int task_pid_vnr(struct task_struct *t) { return t->pid; }
        static inline int task_tgid_vnr(struct task_struct *t) { return t->tgid; }
        static inline struct pid_namespace *task_active_pid_ns(struct task_struct *t) {
            return t && t->ns ? t->ns : &init_pid_ns;
        }
        static inline kuid_t current_uid(void) { return KUIDT_INIT(1000); }
        static inline kuid_t current_euid(void) { return KUIDT_INIT(1000); }
        static inline bool uid_eq(kuid_t a, kuid_t b) { return a.val == b.val; }
        static inline int get_task_comm(char *buf, struct task_struct *t) {
            snprintf(buf, TASK_COMM_LEN, "%s", t->comm);
            return 0;
        }

        struct nv_rs_pci {
            struct pci_dev *pdev;
            struct device *dev;
            int id;
        };
        struct nv_rs_gpu_owner {
            int refs;
            int starts;
            int stops;
        };
        struct nv_rs_rmapi_gpu;

        /* ---- Shared Mock State ---- */
        #define MOCK_MAX_FDS 32
        #define MOCK_MAX_PAGES 128
        #define MOCK_MAX_PIDS 16

        struct mock_rmapi_state {
            /* Lock / ref / alloc tracking */
            int active_mutex_locks;
            int active_spinlocks;
            int active_rwsem_reads;
            int active_rwsem_writes;
            int live_allocs;
            int total_page_allocs;
            int total_mod_refs;
            int total_file_refs;
            int total_dev_refs;
            int total_pid_refs;
            int active_iomaps;
            int active_proc_entries;
            int active_cdevs;
            int active_misc_devs;
            int active_shrinkers;

            /* Time & globals */
            unsigned long jiffies_val;
            struct kobject modules_root_kobj;
            struct module this_mod;
            struct task_struct current_task;
            struct mm_struct current_mm;
            struct cred current_cred;
            struct signal_struct current_signal;
            struct miscdevice *misc_devs[8];
            struct cdev *cdevs[8];
            int cdev_count;
            struct { bool live; dev_t devt; char name[32]; } class_devs[16];
            int device_create_err; /* device_create() fails with it when non-zero */
            int misc_register_err; /* misc_register() fails with it when non-zero */
            bool gate_closed; /* nv_rs_gate_try_enter() fails with -EAGAIN */

            /* Files / PIDs */
            struct file *fds[MOCK_MAX_FDS];
            struct pid pid_pool[MOCK_MAX_PIDS];

            /* Rust RMAPI FFI call counters & state */
            u8 fake_rmapi_state[4096];
            int rmapi_init_calls;
            int gpu_add_calls;
            int gpu_remove_calls;
            int gpu_open_calls;
            int gpu_release_calls;
            int gpu_ext_client_calls;
            int attach_reg_calls;
            int prepare_calls;
            int execute_calls;
            int close_calls;
            int modeset_reg_calls;
            int modeset_unreg_calls;
            int modeset_retire_calls;
            int slot_activate_calls;
            int slot_deactivate_calls;
            int pci_widen_dma_calls;
            unsigned int last_widen_dma_bits;
            bool pci_suspend_dma_revoked;
            bool runtime_engines_enabled;
            struct nv_rs_pci owner_pci_stub;
            int gpu_nice_drm_master_calls;
            u32 last_drm_master_pid;
            int rc_recover_fault_calls;
            int rc_recover_pgraph_calls;
            u64 rc_recover_pgraph_inst_ptrs[8];
            int rc_abandon_pgraph_calls;
            bool rc_pgraph_retry_ret;
            bool rc_pgraph_stale_ret;
            int reg_ext_user_pages_calls;
            int uvm_reclaim_calls;
            int uvm_drain_calls;
            int uvm_retire_pci_dma_calls;
            struct device *last_uvm_retire_dev;
            int uvm_unmap_gpu_dev_calls;
            struct device *last_uvm_unmap_dev;
            int dma_map_page_calls;
            int dma_unmap_page_calls;
            struct device *last_dma_unmap_dev;
            int dma_map_sgtable_calls;
            int dma_unmap_sgtable_calls;
            bool idle_pstate_enabled;
            u8 laptop_tgp_allow_override;
            u32 laptop_tgp_gen;
            u32 laptop_tgp_target_mw;
            struct proc_dir_entry *proc_entries[64];
            int proc_entry_count;
            u32 attach_reg_count;
            bool needs_attach_regs;
            int prepare_ret;
            int execute_ret;
            u32 last_execute_escape;
            u32 next_minor;

            /* Workqueues */
            struct work_struct *last_queued_work;
            struct delayed_work *last_delayed_work;
            bool run_work_inline;
            int active_workqueues;

            /* Power holds, PCI handles, dmabuf pin-drop & user IO mapping tracking */
            int pci_power_holds;
            int pci_power_get_calls;
            int pci_power_put_calls;
            int pci_handle_refs;
            int dmabuf_drop_pins_calls;
            struct pci_dev *last_dmabuf_drop_pdev;
            int remap_pfn_range_calls;
            struct vm_area_struct *last_remap_vma;
            unsigned long last_remap_addr;
            unsigned long last_remap_pfn;
            unsigned long last_remap_size;
            pgprot_t last_remap_prot;
            int vmf_insert_pfn_calls;
            unsigned long last_vmf_pfn;
            int unmap_mapping_range_calls;
            struct address_space *last_unmap_mapping;
            loff_t last_unmap_begin;
            loff_t last_unmap_len;
            int last_unmap_even_cows;
            bool mock_io_map_valid;
            u64 mock_io_map_owner;
            u64 mock_io_map_phys;
            u64 mock_io_map_bytes;

            /* Pages */
            struct page pages[MOCK_MAX_PAGES];
            bool page_used[MOCK_MAX_PAGES];
            u8 page_mem[MOCK_MAX_PAGES][PAGE_SIZE];
        };

        extern struct mock_rmapi_state M;
        #define THIS_MODULE (&M.this_mod)
        #define current (&M.current_task)
        #define jiffies (M.jiffies_val)

        static inline unsigned long msecs_to_jiffies(unsigned int m) { return m; }
        static inline bool time_after(unsigned long a, unsigned long b) { return (long)(b - a) < 0; }
        static inline bool time_before(unsigned long a, unsigned long b) { return time_after(b, a); }
        static inline bool time_after_eq(unsigned long a, unsigned long b) { return (long)(a - b) >= 0; }
        static inline void msleep(unsigned int ms) { M.jiffies_val += ms; }
        static inline signed long schedule_timeout_uninterruptible(signed long t) { (void)t; return 0; }
        static inline void udelay(unsigned long us) { (void)us; }
        static inline void usleep_range(unsigned long a, unsigned long b) { (void)a; (void)b; }
        static inline bool capable(int cap) { (void)cap; return true; }
        static inline unsigned long rlimit(unsigned int r) { (void)r; return 64UL << 20; }
        static inline bool signal_pending(struct task_struct *t) { (void)t; return false; }
        static inline unsigned long totalram_pages(void) { return 1024UL * 1024UL; }
        static inline unsigned long si_mem_available(void) { return 512UL * 1024UL; }
        static inline bool cc_platform_has(int attr) { (void)attr; return false; }
        #define CC_ATTR_GUEST_MEM_ENCRYPT 1

        void mock_rmapi_reset(void);
        void mock_rmapi_assert_clean(void);
        int mock_pending_work_count(void);
        void mock_flush_pending_works(void);
        bool mock_render_proc(const char *name, struct seq_file *seq);
        int mock_active_alloc_count(void);

        /* Kernel mock function declarations */
        void mutex_lock(struct mutex *m);
        int mutex_lock_interruptible(struct mutex *m);
        bool mutex_trylock(struct mutex *m);
        void mutex_unlock(struct mutex *m);
        bool mutex_is_locked(struct mutex *m);
        void spin_lock(spinlock_t *l);
        void spin_unlock(spinlock_t *l);
        void _spin_lock_irqsave(spinlock_t *l, unsigned long *f);
        void _spin_unlock_irqrestore(spinlock_t *l, unsigned long f);
        #define spin_lock_irqsave(l, f) _spin_lock_irqsave((l), &(f))
        #define spin_unlock_irqrestore(l, f) _spin_unlock_irqrestore((l), (f))
        void down_read(struct rw_semaphore *s);
        int down_read_trylock(struct rw_semaphore *s);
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
        struct page *alloc_pages_node(int nid, gfp_t gfp, unsigned int order);
        void split_page(struct page *page, unsigned int order);
        void __free_page(struct page *page);
        void __free_pages(struct page *page, unsigned int order);
        void release_pages(struct page **pages, int nr);
        void get_page(struct page *page);
        void put_page(struct page *page);
        bool pfn_valid(unsigned long pfn);
        struct page *pfn_to_page(unsigned long pfn);
        struct page *virt_to_page(const void *addr);
        struct page *vmalloc_to_page(const void *addr);
        u64 page_to_pfn(const struct page *page);
        phys_addr_t page_to_phys(const struct page *page);
        void *page_address(const struct page *page);
        int page_to_nid(const struct page *page);
        void *kmap_local_page(struct page *page);
        void kunmap_local(const void *addr);
        void *vmap(struct page **pages, unsigned int count, unsigned long flags, pgprot_t prot);
        void vunmap(const void *addr);
        int set_pages_array_uc(struct page **pages, int addrinarray);
        int set_pages_array_wc(struct page **pages, int addrinarray);
        int set_pages_array_wb(struct page **pages, int addrinarray);
        int set_memory_uc(unsigned long addr, int numpages);
        int set_memory_wc(unsigned long addr, int numpages);
        int set_memory_wb(unsigned long addr, int numpages);
        int arch_io_reserve_memtype_wc(resource_size_t start, resource_size_t size);
        void arch_io_free_memtype_wc(resource_size_t start, resource_size_t size);
        void __iomem *ioremap(phys_addr_t phys, size_t size);
        void __iomem *ioremap_wc(phys_addr_t phys, size_t size);
        void iounmap(volatile void __iomem *addr);
        u32 readl(const volatile void __iomem *addr);
        void writel(u32 val, volatile void __iomem *addr);

        void __module_get(struct module *m);
        bool try_module_get(struct module *m);
        void module_put(struct module *m);

        struct workqueue_struct *alloc_workqueue(const char *fmt, unsigned int flags, int max_active, ...);
        void destroy_workqueue(struct workqueue_struct *wq);
        bool queue_work(struct workqueue_struct *wq, struct work_struct *work);
        bool queue_delayed_work(struct workqueue_struct *wq, struct delayed_work *dwork, unsigned long delay);
        bool mod_delayed_work(struct workqueue_struct *wq, struct delayed_work *dwork, unsigned long delay);
        bool schedule_work(struct work_struct *work);
        bool schedule_delayed_work(struct delayed_work *dwork, unsigned long delay);
        bool cancel_work_sync(struct work_struct *work);
        bool cancel_delayed_work(struct delayed_work *dwork);
        bool cancel_delayed_work_sync(struct delayed_work *dwork);
        bool flush_work(struct work_struct *work);
        bool flush_delayed_work(struct delayed_work *dwork);
        void flush_workqueue(struct workqueue_struct *wq);

        int register_chrdev_region(dev_t from, unsigned int count, const char *name);
        int alloc_chrdev_region(dev_t *dev, unsigned int baseminor, unsigned int count, const char *name);
        void unregister_chrdev_region(dev_t from, unsigned int count);
        void cdev_init(struct cdev *cdev, const struct file_operations *fops);
        int cdev_add(struct cdev *p, dev_t dev, unsigned int count);
        void cdev_del(struct cdev *p);
        struct class *class_create(const char *name);
        void class_destroy(struct class *cls);
        struct device *device_create(const struct class *cls, struct device *parent, dev_t devt,
                                     void *drvdata, const char *fmt, ...);
        void device_destroy(const struct class *cls, dev_t devt);
        long class_dev(const char *name);
        struct device *get_device(struct device *dev);
        void put_device(struct device *dev);
        struct pci_dev *pci_dev_get(struct pci_dev *pdev);
        static inline struct pci_dev *pci_upstream_bridge(struct pci_dev *pdev) {
            return pdev->bus ? pdev->bus->self : NULL;
        }
        static inline struct pci_dev *pcie_find_root_port(struct pci_dev *pdev) {
            for (; pdev; pdev = pci_upstream_bridge(pdev)) {
                if (pdev->pcie_type == PCI_EXP_TYPE_ROOT_PORT)
                    return pdev;
            }
            return NULL;
        }
        void pci_dev_put(struct pci_dev *pdev);
        struct pci_dev *pci_get_class(unsigned int class, struct pci_dev *from);
        struct pci_dev *pci_get_domain_bus_and_slot(int domain, unsigned int bus, unsigned int devfn);
        int pcie_capability_read_word(struct pci_dev *dev, int pos, u16 *val);
        int pcie_capability_read_dword(struct pci_dev *dev, int pos, u32 *val);
        int pci_read_config_word(const struct pci_dev *dev, int where, u16 *val);
        int pci_read_config_dword(const struct pci_dev *dev, int where, u32 *val);
        int dma_set_mask_and_coherent(struct device *dev, u64 mask);
        u64 dma_get_mask(struct device *dev);
        bool dev_is_dma_coherent(struct device *dev);
        bool is_swiotlb_active(struct device *dev);
        bool is_swiotlb_force_bounce(struct device *dev);
        bool dma_need_sync(struct device *dev, dma_addr_t dma_addr);
        struct iommu_domain *iommu_get_domain_for_dev(struct device *dev);
        phys_addr_t iommu_iova_to_phys(struct iommu_domain *domain, dma_addr_t iova);
        int sg_alloc_table(struct sg_table *sgt, unsigned int nents, gfp_t gfp);
        int sg_alloc_table_from_pages(struct sg_table *sgt, struct page **pages,
                                      unsigned int n_pages, unsigned int offset,
                                      unsigned long size, gfp_t gfp);
        int sg_alloc_table_from_pages_segment(struct sg_table *sgt, struct page **pages,
                                              unsigned int n_pages, unsigned int offset,
                                              unsigned long size, unsigned int max_segment,
                                              gfp_t gfp);
        void sg_free_table(struct sg_table *sgt);
        int dma_map_sgtable(struct device *dev, struct sg_table *sgt, enum dma_data_direction dir, unsigned long attrs);
        void dma_unmap_sgtable(struct device *dev, struct sg_table *sgt, enum dma_data_direction dir, unsigned long attrs);
        void dma_sync_sgtable_for_device(struct device *dev, struct sg_table *sgt, enum dma_data_direction dir);
        void dma_sync_sgtable_for_cpu(struct device *dev, struct sg_table *sgt, enum dma_data_direction dir);
        void dma_sync_single_for_device(struct device *dev, dma_addr_t addr, size_t size, enum dma_data_direction dir);
        void dma_sync_single_for_cpu(struct device *dev, dma_addr_t addr, size_t size, enum dma_data_direction dir);
        dma_addr_t dma_map_page(struct device *dev, struct page *page, size_t offset, size_t size, enum dma_data_direction dir);
        dma_addr_t dma_map_page_attrs(struct device *dev, struct page *page, size_t offset, size_t size,
                                      enum dma_data_direction dir, unsigned long attrs);
        void dma_unmap_page(struct device *dev, dma_addr_t addr, size_t size, enum dma_data_direction dir);
        void dma_unmap_page_attrs(struct device *dev, dma_addr_t addr, size_t size,
                                  enum dma_data_direction dir, unsigned long attrs);
        int dma_mapping_error(struct device *dev, dma_addr_t dma_addr);
        void *dma_alloc_coherent(struct device *dev, size_t size, dma_addr_t *dma_handle, gfp_t gfp);
        void dma_free_coherent(struct device *dev, size_t size, void *cpu_addr, dma_addr_t dma_handle);
        int dma_mmap_coherent(struct device *dev, struct vm_area_struct *vma, void *cpu_addr,
                              dma_addr_t dma_addr, size_t size);

        int misc_register(struct miscdevice *misc);
        void misc_deregister(struct miscdevice *misc);
        int sysfs_create_link_nowarn(struct kobject *kobj, struct kobject *target, const char *name);
        void sysfs_remove_link(struct kobject *kobj, const char *name);

        int kern_path(const char *name, unsigned int flags, struct path *path);
        void path_put(const struct path *path);
        struct proc_dir_entry *proc_mkdir(const char *name, struct proc_dir_entry *parent);
        struct proc_dir_entry *proc_mkdir_mode(const char *name, umode_t mode, struct proc_dir_entry *parent);
        struct proc_dir_entry *proc_create(const char *name, umode_t mode,
                                           struct proc_dir_entry *parent,
                                           const struct proc_ops *proc_ops);
        struct proc_dir_entry *proc_create_data(const char *name, umode_t mode,
                                                struct proc_dir_entry *parent,
                                                const struct proc_ops *proc_ops, void *data);
        struct proc_dir_entry *proc_create_single(const char *name, umode_t mode,
                                                  struct proc_dir_entry *parent,
                                                  int (*show)(struct seq_file *, void *));
        struct proc_dir_entry *proc_create_single_data(const char *name, umode_t mode,
                                                       struct proc_dir_entry *parent,
                                                       int (*show)(struct seq_file *, void *), void *data);
        void proc_remove(struct proc_dir_entry *de);
        void remove_proc_subtree(const char *name, struct proc_dir_entry *parent);
        void remove_proc_entry(const char *name, struct proc_dir_entry *parent);

        struct shrinker *shrinker_alloc(unsigned int flags, const char *fmt, ...);
        void shrinker_register(struct shrinker *shrinker);
        void shrinker_free(struct shrinker *shrinker);

        bool access_ok(const void __user *addr, unsigned long size);
        size_t copy_from_user(void *to, const void __user *from, size_t n);
        size_t copy_to_user(void __user *to, const void *from, size_t n);
        long copy_to_user_nofault(void __user *dst, const void *src, size_t size);
        int iterate_fd(void *files, unsigned int n,
                       int (*f)(const void *, struct file *, unsigned int), const void *p);
        int get_unused_fd_flags(unsigned int flags);
        void put_unused_fd(unsigned int fd);
        void fd_install(unsigned int fd, struct file *file);
        struct file *fget(unsigned int fd);
        struct file *get_file(struct file *file);
        void fput(struct file *file);
        void mmgrab(struct mm_struct *mm);
        void mmdrop(struct mm_struct *mm);
        void mmap_read_lock(struct mm_struct *mm);
        void mmap_read_unlock(struct mm_struct *mm);
        long pin_user_pages(unsigned long start, unsigned long nr_pages, unsigned int gup_flags, struct page **pages);
        long pin_user_pages_fast(unsigned long start, int nr_pages, unsigned int gup_flags, struct page **pages);
        void unpin_user_pages(struct page **pages, unsigned long npages);
        void unpin_user_pages_dirty_lock(struct page **pages, unsigned long npages, bool make_dirty);
        int remap_pfn_range(struct vm_area_struct *vma, unsigned long addr, unsigned long pfn,
                            unsigned long size, pgprot_t prot);
        vm_fault_t vmf_insert_pfn(struct vm_area_struct *vma, unsigned long addr, unsigned long pfn);
        vm_fault_t vmf_insert_pfn_prot(struct vm_area_struct *vma, unsigned long addr, unsigned long pfn, pgprot_t prot);
        int vm_insert_page(struct vm_area_struct *vma, unsigned long addr, struct page *page);
        void unmap_mapping_range(struct address_space *mapping, loff_t holebegin, loff_t holelen, int even_cows);
        void zap_vma_ptes(struct vm_area_struct *vma, unsigned long address, unsigned long size);
        void vm_flags_set(struct vm_area_struct *vma, vm_flags_t flags);
        void vm_flags_clear(struct vm_area_struct *vma, vm_flags_t flags);

        struct pid *find_vpid(int nr);
        struct pid *find_pid_ns(int nr, struct pid_namespace *ns);
        struct pid *find_get_pid(int nr);
        struct pid *task_tgid(struct task_struct *task);
        struct pid *get_task_pid(struct task_struct *task, int type);
        struct pid *get_pid(struct pid *pid);
        void put_pid(struct pid *pid);
        int pid_nr_ns(struct pid *pid, struct pid_namespace *ns);
        int pid_vnr(struct pid *pid);
        struct task_struct *pid_task(struct pid *pid, int type);
        struct task_struct *get_pid_task(struct pid *pid, int type);
        void put_task_struct(struct task_struct *t);

        #endif
        """
    ),
    "linux/acpi.h": '#include "mock_rmapi_state.h"\n',
    "linux/atomic.h": '#include "mock_rmapi_state.h"\n',
    "linux/bitops.h": '#include "mock_rmapi_state.h"\n',
    "linux/cache.h": '#include "mock_rmapi_state.h"\n',
    "linux/capability.h": '#include "mock_rmapi_state.h"\n',
    "linux/cdev.h": '#include "mock_rmapi_state.h"\n',
    "linux/compat.h": '#include "mock_rmapi_state.h"\n',
    "linux/cpumask.h": '#include "mock_rmapi_state.h"\n',
    "linux/cred.h": '#include "mock_rmapi_state.h"\n',
    "linux/ctype.h": '#include "mock_rmapi_state.h"\n',
    "linux/delay.h": '#include "mock_rmapi_state.h"\n',
    "linux/device.h": '#include "mock_rmapi_state.h"\n',
    "linux/dma-map-ops.h": '#include "mock_rmapi_state.h"\n',
    "linux/dma-mapping.h": '#include "mock_rmapi_state.h"\n',
    "linux/fdtable.h": '#include "mock_rmapi_state.h"\n',
    "linux/file.h": '#include "mock_rmapi_state.h"\n',
    "linux/fs.h": '#include "mock_rmapi_state.h"\n',
    "linux/highmem.h": '#include "mock_rmapi_state.h"\n',
    "linux/io.h": '#include "mock_rmapi_state.h"\n',
    "linux/ioctl.h": '#include "mock_rmapi_state.h"\n',
    "linux/iommu.h": '#include "mock_rmapi_state.h"\n',
    "linux/list.h": '#include "mock_rmapi_state.h"\n',
    "linux/lockdep.h": '#include "mock_rmapi_state.h"\n',
    "linux/miscdevice.h": '#include "mock_rmapi_state.h"\n',
    "linux/mm.h": '#include "mock_rmapi_state.h"\n',
    "linux/mm_types.h": '#include "mock_rmapi_state.h"\n',
    "linux/module.h": '#include "mock_rmapi_state.h"\n',
    "linux/mutex.h": '#include "mock_rmapi_state.h"\n',
    "linux/namei.h": '#include "mock_rmapi_state.h"\n',
    "linux/pagemap.h": '#include "mock_rmapi_state.h"\n',
    "linux/pci.h": '#include "mock_rmapi_state.h"\n',
    "linux/pid.h": '#include "mock_rmapi_state.h"\n',
    "linux/pid_namespace.h": '#include "mock_rmapi_state.h"\n',
    "linux/poll.h": '#include "mock_rmapi_state.h"\n',
    "linux/printk.h": '#include "mock_rmapi_state.h"\n',
    "linux/proc_fs.h": '#include "mock_rmapi_state.h"\n',
    "linux/ratelimit.h": '#include "mock_rmapi_state.h"\n',
    "linux/rcupdate.h": '#include "mock_rmapi_state.h"\n',
    "linux/refcount.h": '#include "mock_rmapi_state.h"\n',
    "linux/scatterlist.h": '#include "mock_rmapi_state.h"\n',
    "linux/sched.h": '#include "mock_rmapi_state.h"\n',
    "linux/sched/signal.h": '#include "mock_rmapi_state.h"\n',
    "linux/sched/task.h": '#include "mock_rmapi_state.h"\n',
    "linux/screen_info.h": '#include "mock_rmapi_state.h"\n',
    "linux/seq_file.h": '#include "mock_rmapi_state.h"\n',
    "linux/shrinker.h": '#include "mock_rmapi_state.h"\n',
    "linux/slab.h": '#include "mock_rmapi_state.h"\n',
    "linux/sort.h": '#include "mock_rmapi_state.h"\n',
    "linux/spinlock.h": '#include "mock_rmapi_state.h"\n',
    "linux/string.h": '#include "mock_rmapi_state.h"\n',
    "linux/swiotlb.h": '#include "mock_rmapi_state.h"\n',
    "linux/sysfb.h": '#include "mock_rmapi_state.h"\n',
    "linux/sysfs.h": '#include "mock_rmapi_state.h"\n',
    "linux/topology.h": '#include "mock_rmapi_state.h"\n',
    "linux/types.h": '#include "mock_rmapi_state.h"\n',
    "linux/uaccess.h": '#include "mock_rmapi_state.h"\n',
    "linux/version.h": '#include "mock_rmapi_state.h"\n',
    "linux/vmalloc.h": '#include "mock_rmapi_state.h"\n',
    "linux/vmstat.h": '#include "mock_rmapi_state.h"\n',
    "linux/wait.h": '#include "mock_rmapi_state.h"\n',
    "linux/workqueue.h": '#include "mock_rmapi_state.h"\n',
    "asm/cpufeature.h": '#include "mock_rmapi_state.h"\n',
    "asm/memtype.h": '#include "mock_rmapi_state.h"\n',
    "asm/processor.h": '#include "mock_rmapi_state.h"\n',
    "asm/set_memory.h": '#include "mock_rmapi_state.h"\n',
    "asm/tsc.h": '#include "mock_rmapi_state.h"\n',
    "generated/compile.h": '#define LINUX_COMPILER "gcc mock"\n',
}

MOCK_SUPPORT_C = textwrap.dedent(
    r"""
    #include "mock_rmapi_state.h"
    #include "acpi_power_adapter.h"
    #include "dmabuf_p2p.h"
    #include "entry_gate.h"
    #include "gpu_owner.h"
    #include "ioctl_policy.h"
    #include "nv_rs_vm_flags.h"
    #include "nv_rs_wq.h"
    #include "pci_adapter.h"
    #include "procfs_params.h"
    #include "registry_adapter.h"
    #include "rmapi_node.h"
    #include "uvm_node.h"

    struct mock_rmapi_state M;
    struct nv_rs_pcie_port last_added_root_port;
    struct bus_type pci_bus_type = { .name = "pci" };
    struct cpuinfo_x86 boot_cpu_data = {
        .x86 = 6, .x86_vendor = X86_VENDOR_INTEL, .x86_model = 85, .x86_stepping = 4,
        .x86_cache_size = 256, .x86_clflush_size = 64, .x86_max_cores = 4,
        .x86_model_id = "Mock Xeon",
    };
    unsigned int tsc_khz = 2400000u;
    struct screen_info screen_info;
    struct pid_namespace init_pid_ns = { .level = 0 };
    struct user_namespace init_user_ns = { .dummy = 0 };
    static struct workqueue_struct g_wq = { 1 };
    struct workqueue_struct *system_wq = &g_wq;
    struct workqueue_struct *system_unbound_wq = &g_wq;
    struct workqueue_struct *system_freezable_wq = &g_wq;
    static struct work_struct *g_pending_works[32];
    static int g_pending_work_count = 0;
    static struct delayed_work *g_pending_dworks[16];
    static int g_pending_dwork_count = 0;
    static struct class g_devnode_class = { .name = "nvidia-rs-compat" };

    struct mock_alloc_slot {
        bool used;
        bool freed;
        u64 token;
        void *ptr;
        u64 refs;
        u64 charge;
    };
    struct mock_dma_slot {
        bool used;
        void *alloc_ptr;
        u32 gpu_id;
        void *dev_ptr;
        void *dm_ptr;
        bool needs_sync;
    };
    static struct mock_alloc_slot g_alloc_slots[16];
    static struct mock_dma_slot g_dma_slots[16];
    static u64 g_next_alloc_tok = 1;

    static void drain_pending_works_force(bool force) {
        if ((!force && !M.run_work_inline) || M.active_spinlocks > 0 || M.active_mutex_locks > 0)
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

    static void drain_pending_works(void) { drain_pending_works_force(false); }
    int mock_pending_work_count(void) { return g_pending_work_count; }
    void mock_flush_pending_works(void) {
        assert(M.active_spinlocks == 0 && M.active_mutex_locks == 0);
        drain_pending_works_force(true);
    }

    bool mock_render_proc(const char *name, struct seq_file *seq) {
        memset(seq, 0, sizeof(*seq));
        for (int i = 0; i < M.proc_entry_count; i++) {
            struct proc_dir_entry *de = M.proc_entries[i];
            if (de && de->live && de->show && strcmp(de->name, name) == 0) {
                seq->private = de->data;
                return de->show(seq, NULL) == 0;
            }
        }
        return false;
    }

    void mock_rmapi_reset(void)
    {
        memset(&M, 0, sizeof(M));
        memset(&screen_info, 0, sizeof(screen_info));
        memset(g_alloc_slots, 0, sizeof(g_alloc_slots));
        memset(g_dma_slots, 0, sizeof(g_dma_slots));
        g_next_alloc_tok = 1;
        M.jiffies_val = 1000;
        M.this_mod.mkobj.kobj.parent = &M.modules_root_kobj;
        snprintf(M.current_task.comm, sizeof(M.current_task.comm), "rmapi_test");
        M.current_task.pid = 4242;
        M.current_task.tgid = 4242;
        M.current_task.start_time = 100000ULL;
        M.current_task.start_boottime = 100000ULL;
        M.current_task.mm = &M.current_mm;
        M.current_task.group_leader = &M.current_task;
        M.current_task.signal = &M.current_signal;
        M.current_cred.uid = KUIDT_INIT(1000);
        M.current_cred.euid = KUIDT_INIT(1000);
        M.current_cred.gid = KGIDT_INIT(1000);
        M.current_cred.user_ns = &init_user_ns;
        M.current_cred.cap_effective.val = ~0ULL;
        M.current_task.cred = &M.current_cred;
        M.current_task.ns = &init_pid_ns;
        M.run_work_inline = true;
        for (int i = 0; i < MOCK_MAX_PAGES; i++) {
            M.pages[i].addr = M.page_mem[i];
            M.pages[i].pfn = 0x50000ULL + (u64)i;
            M.pages[i].refs = 0;
            M.page_used[i] = false;
        }
        for (int i = 0; i < MOCK_MAX_PIDS; i++) {
            M.pid_pool[i].nr = (i == 0) ? 4242 : (99 + i);
            M.pid_pool[i].refs = 0;
        }
        g_pending_work_count = 0;
        g_pending_dwork_count = 0;
    }

    void mock_rmapi_assert_clean(void)
    {
        assert(M.active_mutex_locks == 0);
        assert(M.active_spinlocks == 0);
        assert(M.active_rwsem_reads == 0);
        assert(M.active_rwsem_writes == 0);
        assert(M.total_page_allocs == 0);
        assert(M.total_mod_refs == 0);
        assert(M.total_file_refs == 0);
        assert(M.total_dev_refs == 0);
        assert(M.total_pid_refs == 0);
        assert(M.active_iomaps == 0);
        assert(M.active_proc_entries == 0);
        assert(M.proc_entry_count == 0);
        assert(M.active_cdevs == 0);
        for (int i = 0; i < 16; i++) assert(!M.class_devs[i].live);
        assert(M.active_misc_devs == 0);
        assert(M.active_shrinkers == 0);
        assert(M.active_workqueues == 0);
        assert(M.pci_power_holds == 0);
        assert(M.pci_handle_refs == 0);
        assert(!M.mock_io_map_valid);
        assert(M.live_allocs == 0);
        assert(M.current_mm.mm_count == 0);
        assert(M.current_mm.mmap_read_locks == 0);
        assert(atomic64_read(&M.current_mm.pinned_vm) == 0);
        assert(g_pending_work_count == 0);
        assert(g_pending_dwork_count == 0);
        for (int i = 0; i < 16; i++) {
            assert(!g_alloc_slots[i].used);
            assert(!g_dma_slots[i].used);
        }
    }

    int mock_active_alloc_count(void)
    {
        int n = 0;
        for (int i = 0; i < 16; i++)
            if (g_alloc_slots[i].used)
                n++;
        return n;
    }

    /* ---- Locks ---- */
    void mutex_lock(struct mutex *m) { assert(m->locked == 0); m->locked = 1; M.active_mutex_locks++; }
    int mutex_lock_interruptible(struct mutex *m) { mutex_lock(m); return 0; }
    bool mutex_trylock(struct mutex *m) {
        if (m->locked) return false;
        m->locked = 1; M.active_mutex_locks++; return true;
    }
    void mutex_unlock(struct mutex *m) { assert(m->locked == 1); m->locked = 0; M.active_mutex_locks--; drain_pending_works(); }
    bool mutex_is_locked(struct mutex *m) { return m->locked != 0; }
    void spin_lock(spinlock_t *l) { assert(l->locked == 0); l->locked = 1; M.active_spinlocks++; }
    void spin_unlock(spinlock_t *l) { assert(l->locked == 1); l->locked = 0; M.active_spinlocks--; drain_pending_works(); }
    void _spin_lock_irqsave(spinlock_t *l, unsigned long *f) { *f = 0; spin_lock(l); }
    void _spin_unlock_irqrestore(spinlock_t *l, unsigned long f) { (void)f; spin_unlock(l); }
    void down_read(struct rw_semaphore *s) { assert(s->writer == 0); s->readers++; M.active_rwsem_reads++; }
    int down_read_trylock(struct rw_semaphore *s) {
        if (s->writer != 0) return 0;
        s->readers++; M.active_rwsem_reads++; return 1;
    }
    void up_read(struct rw_semaphore *s) { assert(s->readers > 0); s->readers--; M.active_rwsem_reads--; }
    void down_write(struct rw_semaphore *s) { assert(s->readers == 0 && s->writer == 0); s->writer = 1; M.active_rwsem_writes++; }
    void up_write(struct rw_semaphore *s) { assert(s->writer == 1); s->writer = 0; M.active_rwsem_writes--; }

    /* ---- Memory / Pages / I/O ---- */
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

    struct page *alloc_pages_node(int nid, gfp_t gfp, unsigned int order) {
        (void)nid; (void)gfp;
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
                    M.pages[i + j].order = (j == 0) ? (int)order : 0;
                    memset(M.page_mem[i + j], 0, PAGE_SIZE);
                    M.total_page_allocs++;
                }
                return &M.pages[i];
            }
        }
        return NULL;
    }
    struct page *alloc_pages(gfp_t gfp, unsigned int order) { return alloc_pages_node(0, gfp, order); }
    struct page *alloc_page(gfp_t gfp) { return alloc_pages(gfp, 0); }
    void split_page(struct page *page, unsigned int order) {
        if (!page) return;
        int n = 1 << order;
        for (int i = 0; i < n; i++) page[i].order = 0;
    }
    void __free_page(struct page *page) {
        if (!page) return;
        int idx = (int)(page - M.pages);
        assert(idx >= 0 && idx < MOCK_MAX_PAGES && M.page_used[idx] && page->refs > 0);
        page->refs--;
        if (page->refs == 0) {
            M.page_used[idx] = false;
            M.total_page_allocs--;
        }
    }
    void __free_pages(struct page *page, unsigned int order) {
        if (!page) return;
        int n = 1 << order;
        for (int i = 0; i < n; i++) __free_page(page + i);
    }
    void release_pages(struct page **pages, int nr) {
        for (int i = 0; i < nr; i++) put_page(pages[i]);
    }
    void get_page(struct page *page) { assert(page && page->refs > 0); page->refs++; }
    void put_page(struct page *page) { __free_page(page); }
    bool pfn_valid(unsigned long pfn) {
        return pfn >= 0x50000UL && pfn < 0x50000UL + MOCK_MAX_PAGES;
    }
    struct page *pfn_to_page(unsigned long pfn) {
        assert(pfn_valid(pfn));
        return &M.pages[pfn - 0x50000UL];
    }
    struct page *virt_to_page(const void *addr) {
        for (int i = 0; i < MOCK_MAX_PAGES; i++) {
            const u8 *base = M.page_mem[i];
            if ((const u8 *)addr >= base && (const u8 *)addr < base + PAGE_SIZE)
                return &M.pages[i];
        }
        return &M.pages[0];
    }
    struct page *vmalloc_to_page(const void *addr) { return virt_to_page(addr); }
    u64 page_to_pfn(const struct page *page) { return page ? page->pfn : 0; }
    phys_addr_t page_to_phys(const struct page *page) { return page ? (page->pfn << PAGE_SHIFT) : 0; }
    void *page_address(const struct page *page) { return page ? page->addr : NULL; }
    int page_to_nid(const struct page *page) { return page ? page->nid : 0; }
    void *kmap_local_page(struct page *page) { return page ? page->addr : NULL; }
    void kunmap_local(const void *addr) { (void)addr; }
    void *vmap(struct page **pages, unsigned int count, unsigned long flags, pgprot_t prot) {
        (void)count; (void)flags; (void)prot;
        return pages && pages[0] ? pages[0]->addr : NULL;
    }
    void vunmap(const void *addr) { (void)addr; }
    int set_pages_array_uc(struct page **pages, int n) { (void)pages; (void)n; return 0; }
    int set_pages_array_wc(struct page **pages, int n) { (void)pages; (void)n; return 0; }
    int set_pages_array_wb(struct page **pages, int n) { (void)pages; (void)n; return 0; }
    int set_memory_uc(unsigned long a, int n) { (void)a; (void)n; return 0; }
    int set_memory_wc(unsigned long a, int n) { (void)a; (void)n; return 0; }
    int set_memory_wb(unsigned long a, int n) { (void)a; (void)n; return 0; }
    int arch_io_reserve_memtype_wc(resource_size_t start, resource_size_t size) {
        (void)start; (void)size; return 0;
    }
    void arch_io_free_memtype_wc(resource_size_t start, resource_size_t size) {
        (void)start; (void)size;
    }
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

    void __module_get(struct module *m) { m->refs++; M.total_mod_refs++; }
    bool try_module_get(struct module *m) { m->refs++; M.total_mod_refs++; return true; }
    void module_put(struct module *m) { assert(m->refs > 0); m->refs--; M.total_mod_refs--; }

    /* ---- Workqueues ---- */
    struct workqueue_struct *alloc_workqueue(const char *fmt, unsigned int flags, int max_active, ...) {
        (void)fmt; (void)flags; (void)max_active;
        M.active_workqueues++;
        return &g_wq;
    }
    void destroy_workqueue(struct workqueue_struct *wq) {
        assert(wq != NULL && M.active_workqueues > 0);
        M.active_workqueues--;
        drain_pending_works();
    }
    bool queue_work(struct workqueue_struct *wq, struct work_struct *work) {
        (void)wq;
        M.last_queued_work = work;
        if (!work || !work->func)
            return false;
        if (!M.run_work_inline || M.active_spinlocks > 0 || M.active_mutex_locks > 0) {
            for (int i = 0; i < g_pending_work_count; i++)
                if (g_pending_works[i] == work) return false;
            assert(g_pending_work_count < 32);
            g_pending_works[g_pending_work_count++] = work;
            return true;
        }
        work->func(work);
        drain_pending_works();
        return true;
    }
    bool queue_delayed_work(struct workqueue_struct *wq, struct delayed_work *dwork, unsigned long delay) {
        (void)wq; (void)delay;
        M.last_delayed_work = dwork;
        for (int i = 0; i < g_pending_dwork_count; i++)
            if (g_pending_dworks[i] == dwork) return false;
        assert(g_pending_dwork_count < 16);
        g_pending_dworks[g_pending_dwork_count++] = dwork;
        return true;
    }
    bool mod_delayed_work(struct workqueue_struct *wq, struct delayed_work *dwork, unsigned long delay) {
        (void)wq; (void)delay;
        M.last_delayed_work = dwork;
        for (int i = 0; i < g_pending_dwork_count; i++)
            if (g_pending_dworks[i] == dwork) return true;
        assert(g_pending_dwork_count < 16);
        g_pending_dworks[g_pending_dwork_count++] = dwork;
        return false;
    }
    bool schedule_work(struct work_struct *work) { return queue_work(system_wq, work); }
    bool schedule_delayed_work(struct delayed_work *dwork, unsigned long delay) {
        return queue_delayed_work(system_wq, dwork, delay);
    }
    bool cancel_work_sync(struct work_struct *work) {
        bool found = false;
        for (int i = 0; i < g_pending_work_count; i++) {
            if (g_pending_works[i] == work) {
                for (int j = i + 1; j < g_pending_work_count; j++)
                    g_pending_works[j - 1] = g_pending_works[j];
                g_pending_work_count--;
                found = true;
                break;
            }
        }
        if (M.last_queued_work == work) M.last_queued_work = NULL;
        return found;
    }
    bool cancel_delayed_work(struct delayed_work *dwork) {
        bool found = false;
        for (int i = 0; i < g_pending_dwork_count; i++) {
            if (g_pending_dworks[i] == dwork) {
                for (int j = i + 1; j < g_pending_dwork_count; j++)
                    g_pending_dworks[j - 1] = g_pending_dworks[j];
                g_pending_dwork_count--;
                found = true;
                break;
            }
        }
        if (M.last_delayed_work == dwork) {
            M.last_delayed_work = g_pending_dwork_count > 0
                ? g_pending_dworks[g_pending_dwork_count - 1]
                : NULL;
        }
        return found;
    }
    bool cancel_delayed_work_sync(struct delayed_work *dwork) { return cancel_delayed_work(dwork); }
    bool flush_work(struct work_struct *work) { (void)work; drain_pending_works(); return true; }
    bool flush_delayed_work(struct delayed_work *dwork) { (void)dwork; drain_pending_works(); return true; }
    void flush_workqueue(struct workqueue_struct *wq) { (void)wq; drain_pending_works(); }

    /* ---- Chrdev / Class / Device / PCI / DMA / Miscdev / Procfs / Shrinker ---- */
    int register_chrdev_region(dev_t from, unsigned int count, const char *name) {
        (void)from; (void)count; (void)name; return 0;
    }
    int alloc_chrdev_region(dev_t *dev, unsigned int baseminor, unsigned int count, const char *name) {
        (void)count; (void)name;
        *dev = MKDEV(240, baseminor);
        return 0;
    }
    void unregister_chrdev_region(dev_t from, unsigned int count) { (void)from; (void)count; }
    void cdev_init(struct cdev *cdev, const struct file_operations *fops) {
        memset(cdev, 0, sizeof(*cdev));
        cdev->ops = fops;
    }
    int cdev_add(struct cdev *p, dev_t dev, unsigned int count) {
        p->dev = dev; p->count = count; p->added = true;
        M.active_cdevs++;
        if (M.cdev_count < 8) M.cdevs[M.cdev_count++] = p;
        return 0;
    }
    void cdev_del(struct cdev *p) {
        if (p->added) {
            p->added = false;
            assert(M.active_cdevs > 0);
            M.active_cdevs--;
        }
    }
    struct class *class_create(const char *name) { (void)name; return &g_devnode_class; }
    void class_destroy(struct class *cls) { (void)cls; }
    struct device *device_create(const struct class *cls, struct device *parent, dev_t devt,
                                 void *drvdata, const char *fmt, ...) {
        (void)cls; (void)parent; (void)drvdata;
        if (M.device_create_err)
            return ERR_PTR(M.device_create_err);
        for (int i = 0; i < 16; i++) {
            if (M.class_devs[i].live) continue;
            va_list args;
            va_start(args, fmt);
            vsnprintf(M.class_devs[i].name, sizeof(M.class_devs[i].name), fmt, args);
            va_end(args);
            M.class_devs[i].devt = devt;
            M.class_devs[i].live = true;
            return (struct device *)0x1000UL;
        }
        assert(!"too many class devices");
        return NULL;
    }
    void device_destroy(const struct class *cls, dev_t devt) {
        (void)cls;
        for (int i = 0; i < 16; i++)
            if (M.class_devs[i].live && M.class_devs[i].devt == devt) {
                M.class_devs[i].live = false;
                return;
            }
        assert(!"device_destroy without a device");
    }
    /* The device number of a live node, -1 without one. */
    long class_dev(const char *name) {
        for (int i = 0; i < 16; i++)
            if (M.class_devs[i].live && strcmp(M.class_devs[i].name, name) == 0) return (long)M.class_devs[i].devt;
        return -1;
    }
    struct device *get_device(struct device *dev) {
        if (dev) { dev->refs++; M.total_dev_refs++; }
        return dev;
    }
    void put_device(struct device *dev) {
        if (!dev) return;
        assert(dev->refs > 0 && M.total_dev_refs > 0);
        dev->refs--; M.total_dev_refs--;
    }
    struct pci_dev *pci_dev_get(struct pci_dev *pdev) {
        if (pdev) get_device(&pdev->dev);
        return pdev;
    }
    void pci_dev_put(struct pci_dev *pdev) {
        if (pdev) put_device(&pdev->dev);
    }
    struct pci_dev *pci_get_class(unsigned int class, struct pci_dev *from) { (void)class; (void)from; return NULL; }
    struct pci_dev *pci_get_domain_bus_and_slot(int d, unsigned int b, unsigned int df) {
        (void)d; (void)b; (void)df; return NULL;
    }
    int pcie_capability_read_word(struct pci_dev *dev, int pos, u16 *val) { (void)dev; (void)pos; *val = 0; return 0; }
    int pcie_capability_read_dword(struct pci_dev *dev, int pos, u32 *val) { (void)dev; (void)pos; *val = 0; return 0; }
    int pci_read_config_word(const struct pci_dev *dev, int where, u16 *val) { (void)dev; (void)where; *val = 0; return 0; }
    int pci_read_config_dword(const struct pci_dev *dev, int where, u32 *val) { (void)dev; (void)where; *val = 0; return 0; }
    int dma_set_mask_and_coherent(struct device *dev, u64 mask) {
        if (dev) dev->dma_mask_val = mask;
        return 0;
    }
    u64 dma_get_mask(struct device *dev) {
        return (dev && dev->dma_mask_val) ? dev->dma_mask_val : DMA_BIT_MASK(47);
    }
    bool dev_is_dma_coherent(struct device *dev) { (void)dev; return true; }
    bool is_swiotlb_active(struct device *dev) { (void)dev; return false; }
    bool is_swiotlb_force_bounce(struct device *dev) { (void)dev; return false; }
    bool dma_need_sync(struct device *dev, dma_addr_t dma_addr) { (void)dev; (void)dma_addr; return false; }
    struct iommu_domain *iommu_get_domain_for_dev(struct device *dev) { (void)dev; return NULL; }
    phys_addr_t iommu_iova_to_phys(struct iommu_domain *domain, dma_addr_t iova) {
        (void)domain; return (phys_addr_t)iova;
    }
    int sg_alloc_table(struct sg_table *sgt, unsigned int nents, gfp_t gfp) {
        sgt->sgl = kcalloc(nents, sizeof(struct scatterlist), gfp);
        if (!sgt->sgl) return -ENOMEM;
        sgt->nents = nents; sgt->orig_nents = nents;
        return 0;
    }
    int sg_alloc_table_from_pages(struct sg_table *sgt, struct page **pages, unsigned int n_pages,
                                  unsigned int offset, unsigned long size, gfp_t gfp) {
        (void)offset; (void)size;
        int rc = sg_alloc_table(sgt, n_pages, gfp);
        if (rc) return rc;
        for (unsigned int i = 0; i < n_pages; i++) {
            sgt->sgl[i].page = pages[i];
            sgt->sgl[i].dma_address = pages[i]->pfn << PAGE_SHIFT;
            sgt->sgl[i].dma_length = PAGE_SIZE;
            sgt->sgl[i].length = PAGE_SIZE;
        }
        return 0;
    }
    int sg_alloc_table_from_pages_segment(struct sg_table *sgt, struct page **pages,
                                          unsigned int n_pages, unsigned int offset,
                                          unsigned long size, unsigned int max_segment,
                                          gfp_t gfp) {
        (void)max_segment;
        return sg_alloc_table_from_pages(sgt, pages, n_pages, offset, size, gfp);
    }
    void sg_free_table(struct sg_table *sgt) {
        if (sgt && sgt->sgl) { kfree(sgt->sgl); sgt->sgl = NULL; }
    }
    int dma_map_sgtable(struct device *dev, struct sg_table *sgt, enum dma_data_direction dir, unsigned long attrs) {
        (void)dev; (void)sgt; (void)dir; (void)attrs;
        M.dma_map_sgtable_calls++;
        return 0;
    }
    void dma_unmap_sgtable(struct device *dev, struct sg_table *sgt, enum dma_data_direction dir, unsigned long attrs) {
        (void)sgt; (void)dir; (void)attrs;
        M.dma_unmap_sgtable_calls++;
        M.last_dma_unmap_dev = dev;
    }
    void dma_sync_sgtable_for_device(struct device *dev, struct sg_table *sgt, enum dma_data_direction dir) {
        (void)dev; (void)sgt; (void)dir;
    }
    void dma_sync_sgtable_for_cpu(struct device *dev, struct sg_table *sgt, enum dma_data_direction dir) {
        (void)dev; (void)sgt; (void)dir;
    }
    void dma_sync_single_for_device(struct device *dev, dma_addr_t addr, size_t size, enum dma_data_direction dir) {
        (void)dev; (void)addr; (void)size; (void)dir;
    }
    void dma_sync_single_for_cpu(struct device *dev, dma_addr_t addr, size_t size, enum dma_data_direction dir) {
        (void)dev; (void)addr; (void)size; (void)dir;
    }
    dma_addr_t dma_map_page(struct device *dev, struct page *page, size_t offset, size_t size, enum dma_data_direction dir) {
        (void)dev; (void)size; (void)dir;
        M.dma_map_page_calls++;
        return (page->pfn << PAGE_SHIFT) + offset;
    }
    dma_addr_t dma_map_page_attrs(struct device *dev, struct page *page, size_t offset, size_t size,
                                  enum dma_data_direction dir, unsigned long attrs) {
        (void)attrs;
        return dma_map_page(dev, page, offset, size, dir);
    }
    void dma_unmap_page(struct device *dev, dma_addr_t addr, size_t size, enum dma_data_direction dir) {
        (void)addr; (void)size; (void)dir;
        M.dma_unmap_page_calls++;
        M.last_dma_unmap_dev = dev;
    }
    void dma_unmap_page_attrs(struct device *dev, dma_addr_t addr, size_t size,
                              enum dma_data_direction dir, unsigned long attrs) {
        (void)attrs;
        dma_unmap_page(dev, addr, size, dir);
    }
    int dma_mapping_error(struct device *dev, dma_addr_t dma_addr) { (void)dev; return dma_addr == 0; }
    void *dma_alloc_coherent(struct device *dev, size_t size, dma_addr_t *dma_handle, gfp_t gfp) {
        (void)dev;
        void *p = kzalloc(size, gfp);
        *dma_handle = p ? 0x90000000ULL : 0;
        return p;
    }
    void dma_free_coherent(struct device *dev, size_t size, void *cpu_addr, dma_addr_t dma_handle) {
        (void)dev; (void)size; (void)dma_handle; kfree(cpu_addr);
    }
    int dma_mmap_coherent(struct device *dev, struct vm_area_struct *vma, void *cpu_addr,
                          dma_addr_t dma_addr, size_t size) {
        (void)dev; (void)vma; (void)cpu_addr; (void)dma_addr; (void)size; return 0;
    }

    int misc_register(struct miscdevice *misc) {
        if (M.misc_register_err)
            return M.misc_register_err;
        assert(M.active_misc_devs < 8);
        M.misc_devs[M.active_misc_devs++] = misc;
        return 0;
    }
    void misc_deregister(struct miscdevice *misc) {
        for (int i = 0; i < M.active_misc_devs; i++) {
            if (M.misc_devs[i] == misc) {
                M.misc_devs[i] = M.misc_devs[--M.active_misc_devs];
                return;
            }
        }
        assert(0 && "misc_deregister unknown");
    }
    int sysfs_create_link_nowarn(struct kobject *kobj, struct kobject *target, const char *name) {
        (void)kobj; (void)target; (void)name; return 0;
    }
    void sysfs_remove_link(struct kobject *kobj, const char *name) { (void)kobj; (void)name; }

    int kern_path(const char *name, unsigned int flags, struct path *path) {
        (void)name; (void)flags;
        if (path) path->dentry = NULL;
        return -ENOENT;
    }
    void path_put(const struct path *path) { (void)path; }
    struct proc_dir_entry *proc_mkdir(const char *name, struct proc_dir_entry *parent) {
        struct proc_dir_entry *de = kzalloc(sizeof(*de), GFP_KERNEL);
        snprintf(de->name, sizeof(de->name), "%s", name);
        de->live = 1;
        de->parent = parent;
        INIT_LIST_HEAD(&de->children);
        INIT_LIST_HEAD(&de->sibling);
        if (parent)
            list_add_tail(&de->sibling, &parent->children);
        M.active_proc_entries++;
        assert(M.proc_entry_count < 64);
        M.proc_entries[M.proc_entry_count++] = de;
        return de;
    }
    struct proc_dir_entry *proc_mkdir_mode(const char *name, umode_t mode, struct proc_dir_entry *parent) {
        (void)mode; return proc_mkdir(name, parent);
    }
    struct proc_dir_entry *proc_create(const char *name, umode_t mode, struct proc_dir_entry *parent,
                                       const struct proc_ops *proc_ops) {
        return proc_create_data(name, mode, parent, proc_ops, NULL);
    }
    struct proc_dir_entry *proc_create_data(const char *name, umode_t mode, struct proc_dir_entry *parent,
                                            const struct proc_ops *proc_ops, void *data) {
        (void)mode; (void)proc_ops;
        struct proc_dir_entry *de = proc_mkdir(name, parent);
        de->data = data;
        return de;
    }
    struct proc_dir_entry *proc_create_single(const char *name, umode_t mode, struct proc_dir_entry *parent,
                                              int (*show)(struct seq_file *, void *)) {
        return proc_create_single_data(name, mode, parent, show, NULL);
    }
    struct proc_dir_entry *proc_create_single_data(const char *name, umode_t mode, struct proc_dir_entry *parent,
                                                   int (*show)(struct seq_file *, void *), void *data) {
        struct proc_dir_entry *de = proc_create_data(name, mode, parent, NULL, data);
        de->show = show;
        return de;
    }
    void proc_remove(struct proc_dir_entry *de) {
        if (!de) return;
        struct proc_dir_entry *child, *tmp;
        list_for_each_entry_safe(child, tmp, &de->children, sibling)
            proc_remove(child);
        if (de->parent)
            list_del_init(&de->sibling);
        assert(de->live == 1 && M.active_proc_entries > 0);
        de->live = 0;
        M.active_proc_entries--;
        for (int i = 0; i < M.proc_entry_count; i++) {
            if (M.proc_entries[i] == de) {
                M.proc_entries[i] = M.proc_entries[--M.proc_entry_count];
                break;
            }
        }
        kfree(de);
    }
    void remove_proc_subtree(const char *name, struct proc_dir_entry *parent) { (void)name; (void)parent; }
    void remove_proc_entry(const char *name, struct proc_dir_entry *parent) { (void)name; (void)parent; }

    struct shrinker *shrinker_alloc(unsigned int flags, const char *fmt, ...) {
        (void)flags; (void)fmt;
        struct shrinker *s = kzalloc(sizeof(*s), GFP_KERNEL);
        if (s) M.active_shrinkers++;
        return s;
    }
    void shrinker_register(struct shrinker *s) { if (s) s->registered = true; }
    void shrinker_free(struct shrinker *s) {
        if (!s) return;
        assert(M.active_shrinkers > 0);
        M.active_shrinkers--;
        kfree(s);
    }

    bool access_ok(const void __user *addr, unsigned long size) {
        (void)size; return addr != NULL;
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
    long copy_to_user_nofault(void __user *dst, const void *src, size_t size) {
        if (!dst) return -EFAULT;
        memcpy(dst, src, size);
        return 0;
    }
    int iterate_fd(void *files, unsigned int n,
                   int (*f)(const void *, struct file *, unsigned int), const void *p) {
        (void)files;
        for (unsigned int i = n; i < MOCK_MAX_FDS; i++) {
            if (M.fds[i]) {
                int rc = f(p, M.fds[i], i);
                if (rc) return rc;
            }
        }
        return 0;
    }
    int get_unused_fd_flags(unsigned int flags) {
        (void)flags;
        for (int i = 3; i < MOCK_MAX_FDS; i++)
            if (!M.fds[i]) return i;
        return -EMFILE;
    }
    void put_unused_fd(unsigned int fd) { (void)fd; }
    void fd_install(unsigned int fd, struct file *file) { assert(fd < MOCK_MAX_FDS); M.fds[fd] = file; }
    struct file *fget(unsigned int fd) {
        if (fd >= MOCK_MAX_FDS || !M.fds[fd]) return NULL;
        M.fds[fd]->refs++;
        M.total_file_refs++;
        return M.fds[fd];
    }
    struct file *get_file(struct file *file) {
        if (file) { file->refs++; M.total_file_refs++; }
        return file;
    }
    void fput(struct file *file) {
        if (!file) return;
        assert(file->refs > 0 && M.total_file_refs > 0);
        file->refs--;
        M.total_file_refs--;
    }
    void mmgrab(struct mm_struct *mm) { mm->mm_count++; }
    void mmdrop(struct mm_struct *mm) { assert(mm->mm_count > 0); mm->mm_count--; }
    void mmap_read_lock(struct mm_struct *mm) { mm->mmap_read_locks++; }
    void mmap_read_unlock(struct mm_struct *mm) { assert(mm->mmap_read_locks > 0); mm->mmap_read_locks--; }
    long pin_user_pages(unsigned long start, unsigned long nr_pages, unsigned int gup_flags, struct page **pages) {
        (void)start; (void)gup_flags;
        for (unsigned long i = 0; i < nr_pages; i++) {
            pages[i] = alloc_page(GFP_KERNEL);
            if (!pages[i]) return (long)i;
        }
        return (long)nr_pages;
    }
    long pin_user_pages_fast(unsigned long start, int nr_pages, unsigned int gup_flags, struct page **pages) {
        return pin_user_pages(start, (unsigned long)nr_pages, gup_flags, pages);
    }
    void unpin_user_pages(struct page **pages, unsigned long npages) {
        for (unsigned long i = 0; i < npages; i++) put_page(pages[i]);
    }
    void unpin_user_pages_dirty_lock(struct page **pages, unsigned long npages, bool make_dirty) {
        (void)make_dirty; unpin_user_pages(pages, npages);
    }
    int remap_pfn_range(struct vm_area_struct *vma, unsigned long addr, unsigned long pfn,
                        unsigned long size, pgprot_t prot) {
        M.remap_pfn_range_calls++;
        M.last_remap_vma = vma;
        M.last_remap_addr = addr;
        M.last_remap_pfn = pfn;
        M.last_remap_size = size;
        M.last_remap_prot = prot;
        return 0;
    }
    vm_fault_t vmf_insert_pfn(struct vm_area_struct *vma, unsigned long addr, unsigned long pfn) {
        (void)vma; (void)addr; (void)pfn; return VM_FAULT_NOPAGE;
    }
    vm_fault_t vmf_insert_pfn_prot(struct vm_area_struct *vma, unsigned long addr, unsigned long pfn, pgprot_t prot) {
        (void)vma; (void)addr; (void)prot;
        M.vmf_insert_pfn_calls++;
        M.last_vmf_pfn = pfn;
        return VM_FAULT_NOPAGE;
    }
    int vm_insert_page(struct vm_area_struct *vma, unsigned long addr, struct page *page) {
        (void)vma; (void)addr; (void)page; return 0;
    }
    void unmap_mapping_range(struct address_space *m, loff_t h, loff_t l, int e) {
        M.unmap_mapping_range_calls++;
        M.last_unmap_mapping = m;
        M.last_unmap_begin = h;
        M.last_unmap_len = l;
        M.last_unmap_even_cows = e;
    }
    void zap_vma_ptes(struct vm_area_struct *vma, unsigned long addr, unsigned long size) { (void)vma; (void)addr; (void)size; }
    void vm_flags_set(struct vm_area_struct *vma, vm_flags_t flags) { vma->vm_flags |= flags; }
    void vm_flags_clear(struct vm_area_struct *vma, vm_flags_t flags) { vma->vm_flags &= ~flags; }

    struct pid *find_vpid(int nr) {
        for (int i = 0; i < MOCK_MAX_PIDS; i++)
            if (M.pid_pool[i].nr == nr) return &M.pid_pool[i];
        return NULL;
    }
    struct pid *find_pid_ns(int nr, struct pid_namespace *ns) {
        (void)ns; return find_vpid(nr);
    }
    struct pid *find_get_pid(int nr) {
        struct pid *p = find_vpid(nr);
        return p ? get_pid(p) : NULL;
    }
    struct pid *task_tgid(struct task_struct *task) {
        return task ? find_vpid(task->tgid) : NULL;
    }
    struct pid *get_task_pid(struct task_struct *task, int type) {
        (void)type;
        struct pid *p = task ? find_vpid(task->tgid) : NULL;
        return p ? get_pid(p) : NULL;
    }
    struct pid *get_pid(struct pid *pid) {
        if (pid) { pid->refs++; M.total_pid_refs++; }
        return pid;
    }
    void put_pid(struct pid *pid) {
        if (!pid) return;
        assert(pid->refs > 0 && M.total_pid_refs > 0);
        pid->refs--; M.total_pid_refs--;
    }
    int pid_nr_ns(struct pid *pid, struct pid_namespace *ns) { (void)ns; return pid ? pid->nr : 0; }
    int pid_vnr(struct pid *pid) { return pid ? pid->nr : 0; }
    struct task_struct *pid_task(struct pid *pid, int type) { (void)pid; (void)type; return &M.current_task; }
    struct task_struct *get_pid_task(struct pid *pid, int type) { (void)pid; (void)type; return &M.current_task; }
    void put_task_struct(struct task_struct *t) { (void)t; }

    /* ---- C adapter stubs (entry_gate, gpu_owner, dmabuf_p2p, pci_adapter, procfs_params, etc.) ---- */
    int nv_rs_gate_init(void) { return 0; }
    void nv_rs_gate_destroy(void) {}
    int nv_rs_gate_enter(void) { return 0; }
    int nv_rs_gate_try_enter(void) { return M.gate_closed ? -EAGAIN : 0; }
    void nv_rs_gate_enter_release(void) {}
    void nv_rs_gate_exit(void) {}
    int nv_rs_gpu_owner_open(struct nv_rs_gpu_owner *o) { if (o) o->starts++; return 0; }
    void nv_rs_gpu_owner_close(struct nv_rs_gpu_owner *o) { if (o) o->stops++; }
    void nv_rs_gpu_owner_get(struct nv_rs_gpu_owner *o) { if (o) o->refs++; }
    void nv_rs_gpu_owner_put(struct nv_rs_gpu_owner *o) { if (o && o->refs > 0) o->refs--; }
    int nv_rs_gpu_owner_runtime_start(struct nv_rs_gpu_owner *o) { if (o) o->starts++; return 0; }
    int nv_rs_gpu_owner_runtime_stop(struct nv_rs_gpu_owner *o) { if (o) o->stops++; return 0; }
    int nv_rs_gpu_owner_runtime_stop_detail(struct nv_rs_gpu_owner *o, bool *s) { if (s) *s = false; return nv_rs_gpu_owner_runtime_stop(o); }
    int nv_rs_gpu_owner_read_client_vram(const struct nv_rs_gpu_owner *owner,
                                        struct nv_rs_client_vram_snapshot *out) {
        (void)owner;
        (void)out;
        return -ENODATA;
    }
    struct nv_rs_pci *nv_rs_gpu_owner_pci_get(struct nv_rs_gpu_owner *o) {
        if (!o)
            return NULL;
        M.pci_handle_refs++;
        return &M.owner_pci_stub;
    }
    void nv_rs_pci_put(struct nv_rs_pci *pci) {
        if (!pci)
            return;
        assert(M.pci_handle_refs > 0);
        M.pci_handle_refs--;
    }
    struct device *nv_rs_pci_device(struct nv_rs_pci *pci) { return pci ? pci->dev : NULL; }
    int nv_rs_pci_bar_index(struct pci_dev *pdev, unsigned int bar) { (void)pdev; return (int)bar; }
    bool nv_rs_pci_resizable_bar_enabled(void) { return false; }
    u32 nv_rs_pci_relaxed_ordering_mode(void) { return 0; }
    bool nv_rs_pci_atomic_ops_enabled(struct nv_rs_pci *pci) { (void)pci; return false; }
    bool nv_rs_pci_atomic_ops_root_route(struct nv_rs_pci *pci) { (void)pci; return false; }
    int nv_rs_pci_power_get(struct nv_rs_pci *pci) {
        (void)pci;
        M.pci_power_get_calls++;
        M.pci_power_holds++;
        return 0;
    }
    void nv_rs_pci_power_put_autosuspend(struct nv_rs_pci *pci) {
        (void)pci;
        assert(M.pci_power_holds > 0);
        M.pci_power_put_calls++;
        M.pci_power_holds--;
    }
    int nv_rs_pci_pm_hold_acquire(struct nv_rs_pci *pci, struct nv_rs_pci_pm_hold *hold) {
        if (!hold)
            return -EINVAL;
        if (!hold->active) {
            int rc = nv_rs_pci_power_get(pci);
            if (rc != 0)
                return rc;
            hold->pci = pci;
            hold->active = true;
        }
        return 0;
    }
    void nv_rs_pci_pm_lendable_add(struct nv_rs_pci *pci) { (void)pci; }
    void nv_rs_pci_pm_lendable_remove(struct nv_rs_pci *pci) { (void)pci; }
    void nv_rs_pci_pm_hold_release(struct nv_rs_pci_pm_hold *hold) {
        if (hold && hold->active) {
            nv_rs_pci_power_put_autosuspend(hold->pci);
            hold->pci = NULL;
            hold->active = false;
        }
    }
    int nv_rs_pci_widen_dma(struct nv_rs_pci *pci, unsigned int bits) {
        (void)pci;
        M.pci_widen_dma_calls++;
        M.last_widen_dma_bits = bits;
        return 0;
    }
    bool nv_rs_pci_is_suspend_dma_revoked(struct nv_rs_pci *pci) {
        (void)pci;
        return M.pci_suspend_dma_revoked;
    }
    void nv_rs_pci_dma_unmap_all(struct nv_rs_pci *pci) { (void)pci; }

    unsigned int nv_rs_dmabuf_topo_check_override(void) { return 0; }
    struct dma_buf *nv_rs_dmabuf_export_bar1(struct pci_dev *p, u64 off, u64 sz) {
        (void)p; (void)off; (void)sz; return ERR_PTR(-EOPNOTSUPP);
    }
    struct dma_buf *nv_rs_dmabuf_export_create(struct pci_dev *p, u64 o, u32 c, u32 g, u32 to, u64 ts,
                                               bool am, const struct nv_rs_dmabuf_extent *e, u32 ne,
                                               const struct nv_rs_dmabuf_pin *pins, u32 np) {
        (void)p; (void)o; (void)c; (void)g; (void)to; (void)ts; (void)am; (void)e; (void)ne; (void)pins; (void)np;
        return ERR_PTR(-EOPNOTSUPP);
    }
    int nv_rs_dmabuf_reserve_fd(struct nv_rs_dmabuf_pending *pending, struct dma_buf *dmabuf) {
        (void)pending; (void)dmabuf; return -EOPNOTSUPP;
    }
    void nv_rs_dmabuf_publish_fd(struct nv_rs_dmabuf_pending *pending, bool delivered) {
        (void)pending; (void)delivered;
    }
    int nv_rs_dmabuf_export_append_fd(int fd, u64 o, u32 c, u32 g, u32 to, u32 idx,
                                      const struct nv_rs_dmabuf_extent *e, u32 ne,
                                      const struct nv_rs_dmabuf_pin *pins, u32 np) {
        (void)fd; (void)o; (void)c; (void)g; (void)to; (void)idx; (void)e; (void)ne; (void)pins; (void)np;
        return -EOPNOTSUPP;
    }
    void nv_rs_dmabuf_revoke_pdev(struct pci_dev *p, struct nv_rs_dmabuf_removal *r) { (void)p; (void)r; }
    void nv_rs_dmabuf_revoke_all_pdev(struct pci_dev *p) { (void)p; }
    void nv_rs_dmabuf_revoke_dyn_bar1(struct pci_dev *p) { (void)p; }
    void nv_rs_dmabuf_revoke_bar1_above(struct pci_dev *p, u64 se) { (void)p; (void)se; }
    void nv_rs_dmabuf_drop_pdev_pins(struct pci_dev *p) {
        M.dmabuf_drop_pins_calls++;
        M.last_dmabuf_drop_pdev = p;
    }
    void nv_rs_dmabuf_removal_done(struct nv_rs_dmabuf_removal *r) { (void)r; }
    int nv_rs_dmabuf_aer_init(void) { return 0; }
    void nv_rs_dmabuf_flush_aer_invalidations(void) {}
    int nv_rs_dmabuf_quiesce_pdev_bounded(struct pci_dev *p, unsigned long d, bool perm) {
        (void)p; (void)d; (void)perm; return 0;
    }
    u64 nv_rs_dmabuf_block_pdev_runtime(struct pci_dev *p, bool *was_held) {
        (void)p;
        if (was_held) *was_held = false;
        return 1ULL;
    }
    void nv_rs_dmabuf_mark_runtime_committed(struct pci_dev *p, u64 gen) { (void)p; (void)gen; }
    bool nv_rs_dmabuf_rollback_runtime_bounded(struct pci_dev *p, unsigned long d, u64 gen) {
        (void)p; (void)d; (void)gen; return true;
    }
    bool nv_rs_dmabuf_restore_runtime_bounded(struct pci_dev *p, unsigned long d, u64 gen) {
        (void)p; (void)d; (void)gen; return true;
    }
    void nv_rs_dmabuf_flush_unpins(void) {}

    bool nv_rs_acpi_nvpcf_present(void) { return false; }
    u32 nv_rs_registry_msi_options(const char **g, const char **pd) {
        if (g) *g = NULL;
        if (pd) *pd = NULL;
        return 0;
    }
    bool nv_rs_runtime_engines(void) { return M.runtime_engines_enabled; }
    bool nv_rs_live_pci_irq(void) { return false; }
    bool nv_rs_dyn_bar1_p2p(void) { return false; }
    bool nv_rs_unlock_ada_tensor(void) { return false; }
    bool nv_rs_unlock_ada_tpc(void) { return false; }
    bool nv_rs_unlock_nvenc_sessions(void) { return false; }
    bool nv_rs_disable_cuda_p2(void) { return false; }
    int nv_rs_gpc_clk_offset_mhz(void) { return 0; }
    int nv_rs_mem_clk_offset_mhz(void) { return 0; }
    u32 nv_rs_gpc_clk_max_mhz(void) { return 0; }
    bool nv_rs_disable_ecc(void) { return false; }
    bool nv_rs_unpriv_profiling(void) { return false; }
    bool nv_rs_idle_pstate(void) { return M.idle_pstate_enabled; }
    u32 nv_rs_idle_pstate_delay_s(void) { return 0; }
    u32 nv_rs_idle_pstate_gpc_khz(void) { return 0; }
    bool nv_rs_nvlink_enabled(void) { return false; }
    void nv_rs_laptop_tgp_snapshot(struct nv_rs_laptop_tgp_snapshot *out) {
        if (!out) return;
        memset(out, 0, sizeof(*out));
        out->allow_override = M.laptop_tgp_allow_override;
        out->gen = M.laptop_tgp_gen;
        out->target_mw = M.laptop_tgp_target_mw;
    }

    int nv_rs_procfs_params_show(struct seq_file *m, void *v) { (void)m; (void)v; return 0; }
    int nv_rs_registry_read_u32(const char *k, u32 *v) { (void)k; (void)v; return -ENOENT; }
    void nv_rs_trace_rm_op(u32 c, u32 e, u32 id, u32 st) { (void)c; (void)e; (void)id; (void)st; }
    void nv_rs_trace_rm_alloc(u32 c, u32 o, u32 id, u32 st, u64 sz) { (void)c; (void)o; (void)id; (void)st; (void)sz; }
    void nv_rs_trace_fail(const char *m, const char *f, s64 v, u32 b) { (void)m; (void)f; (void)v; (void)b; }
    void nv_rs_trace_emit_line(u32 c, const char *fmt, ...) { (void)c; (void)fmt; }
    bool nv_rs_uvm_gpu_in_use(u32 gpu_id) { (void)gpu_id; return false; }
    void nv_rs_uvm_vid_area_ending(u32 gpu_id) { (void)gpu_id; }
    void nv_rs_uvm_hmm_gpu_quiesced(u32 gpu_id) { (void)gpu_id; }
    void nv_rs_uvm_unmap_gpu_dev(struct device *dev) {
        M.uvm_unmap_gpu_dev_calls++;
        M.last_uvm_unmap_dev = dev;
    }
    void nv_rs_uvm_retire_pci_dma(struct device *dev) {
        M.uvm_retire_pci_dma_calls++;
        M.last_uvm_retire_dev = dev;
    }
    void nv_rs_uvm_reclaim_backings(void) { M.uvm_reclaim_calls++; }
    bool nv_rs_uvm_drain_deferred_work(void) { M.uvm_drain_calls++; return false; }
    int nv_rs_acpi_power_state(struct pci_dev *p) { (void)p; return 0; }

    /* ---- Rust alloc/DMA registry & sysmem/event FFI mocks ---- */
    bool nv_rs_alloc_reg_insert(void *a, u64 c, u64 ch, u64 mc, bool up, u64 *tok) {
        (void)c; (void)mc; (void)up;
        for (int i = 0; i < 16; i++) {
            if (!g_alloc_slots[i].used) {
                u64 t = g_next_alloc_tok++;
                g_alloc_slots[i].used = true;
                g_alloc_slots[i].freed = false;
                g_alloc_slots[i].token = t;
                g_alloc_slots[i].ptr = a;
                g_alloc_slots[i].refs = 1;
                g_alloc_slots[i].charge = ch;
                if (tok) *tok = t;
                return true;
            }
        }
        return false;
    }
    bool nv_rs_alloc_reg_reserve(u64 c, bool up, bool pr, u64 pp, u64 tm, u64 mm) {
        (void)c; (void)up; (void)pr; (void)pp; (void)tm; (void)mm; return true;
    }
    void nv_rs_alloc_reg_unreserve(u64 c, bool up) { (void)c; (void)up; }
    bool nv_rs_alloc_reg_reserve_map(u64 p, bool up, u64 pp, u64 tm, u64 mm) {
        (void)p; (void)up; (void)pp; (void)tm; (void)mm; return true;
    }
    void nv_rs_alloc_reg_unreserve_map(u64 p, bool up) { (void)p; (void)up; }
    void nv_rs_alloc_reg_pool_popped(u64 p) { (void)p; }
    u64 nv_rs_alloc_reg_pool_claim(void) { return 0; }
    u64 nv_rs_alloc_reg_reserved_pages(void) { return 0; }
    bool nv_rs_alloc_reg_pool_trim_target(u64 c, u64 mp, u64 pp, u64 tm, u64 mm, u64 *out) {
        (void)c; (void)mp; (void)pp; (void)tm; (void)mm;
        if (out) *out = 0;
        return false;
    }
    bool nv_rs_alloc_reg_pool_trim_target_fresh(u64 p, bool up, u64 pp, u64 tm, u64 mm, u64 *out) {
        (void)p; (void)up; (void)pp; (void)tm; (void)mm;
        if (out) *out = 0;
        return false;
    }
    bool nv_rs_alloc_reg_charge_extra(u64 p, bool up, u64 pp, u64 tm, u64 mm) {
        (void)p; (void)up; (void)pp; (void)tm; (void)mm; return true;
    }
    void nv_rs_alloc_reg_uncharge_extra(u64 p, bool up) { (void)p; (void)up; }
    void nv_rs_alloc_reg_release_charge(u64 ch, bool up) { (void)ch; (void)up; }
    bool nv_rs_alloc_reg_charge_map(u64 t, u64 p, bool up, u64 pp, u64 tm, u64 mm, u64 *ot) {
        (void)t; (void)p; (void)up; (void)pp; (void)tm; (void)mm;
        if (ot) *ot = 0;
        return true;
    }
    u64 nv_rs_alloc_reg_map_fresh_need(u64 t, u64 p) { (void)t; (void)p; return 0; }
    void nv_rs_alloc_reg_return_map_charge(u64 t, u64 p, bool up) { (void)t; (void)p; (void)up; }
    bool nv_rs_alloc_reg_charge_shared(u64 p, u64 pp, u64 tm, u64 mm) {
        (void)p; (void)pp; (void)tm; (void)mm; return true;
    }
    void nv_rs_alloc_reg_uncharge_shared(u64 p) { (void)p; }
    void *nv_rs_alloc_reg_find(u64 t) {
        for (int i = 0; i < 16; i++)
            if (g_alloc_slots[i].used && !g_alloc_slots[i].freed && g_alloc_slots[i].token == t)
                return g_alloc_slots[i].ptr;
        return NULL;
    }
    void *nv_rs_alloc_reg_retain(u64 t) {
        for (int i = 0; i < 16; i++) {
            if (g_alloc_slots[i].used && !g_alloc_slots[i].freed && g_alloc_slots[i].token == t) {
                g_alloc_slots[i].refs++;
                return g_alloc_slots[i].ptr;
            }
        }
        return NULL;
    }
    void *nv_rs_alloc_reg_retain_any(u64 t) {
        for (int i = 0; i < 16; i++) {
            if (g_alloc_slots[i].used && g_alloc_slots[i].token == t) {
                g_alloc_slots[i].refs++;
                return g_alloc_slots[i].ptr;
            }
        }
        return NULL;
    }
    bool nv_rs_alloc_reg_retain_ptr(void *a) {
        for (int i = 0; i < 16; i++) {
            if (g_alloc_slots[i].used && g_alloc_slots[i].ptr == a) {
                g_alloc_slots[i].refs++;
                return true;
            }
        }
        return false;
    }
    static bool mock_alloc_slot_put(int i, void **op, u64 *oc) {
        assert(g_alloc_slots[i].refs > 0);
        if (op) *op = g_alloc_slots[i].ptr;
        g_alloc_slots[i].refs--;
        if (g_alloc_slots[i].refs == 0) {
            if (oc) *oc = g_alloc_slots[i].charge;
            g_alloc_slots[i].used = false;
            return true;
        }
        return false;
    }
    bool nv_rs_alloc_reg_mark_freed_and_put(u64 t, void **op, u64 *oc) {
        if (op) *op = NULL;
        if (oc) *oc = 0;
        for (int i = 0; i < 16; i++) {
            if (g_alloc_slots[i].used && !g_alloc_slots[i].freed && g_alloc_slots[i].token == t) {
                g_alloc_slots[i].freed = true;
                return mock_alloc_slot_put(i, op, oc);
            }
        }
        return false;
    }
    bool nv_rs_alloc_reg_put_token(u64 t, void **op, u64 *oc) {
        if (op) *op = NULL;
        if (oc) *oc = 0;
        for (int i = 0; i < 16; i++)
            if (g_alloc_slots[i].used && g_alloc_slots[i].token == t)
                return mock_alloc_slot_put(i, op, oc);
        return false;
    }
    bool nv_rs_alloc_reg_put_ptr(void *a, u64 *oc) {
        if (oc) *oc = 0;
        for (int i = 0; i < 16; i++)
            if (g_alloc_slots[i].used && g_alloc_slots[i].ptr == a)
                return mock_alloc_slot_put(i, NULL, oc);
        return false;
    }
    void nv_rs_alloc_reg_for_each(void (*cb)(void *, void *), void *ctx) {
        for (int i = 0; i < 16; i++)
            if (g_alloc_slots[i].used) cb(g_alloc_slots[i].ptr, ctx);
    }
    u64 nv_rs_alloc_reg_total_pages(void) { return 0; }
    void *nv_rs_alloc_reg_pop_any(u64 *oc) {
        if (oc) *oc = 0;
        for (int i = 0; i < 16; i++) {
            if (g_alloc_slots[i].used) {
                void *p = g_alloc_slots[i].ptr;
                if (oc) *oc = g_alloc_slots[i].charge;
                g_alloc_slots[i].used = false;
                return p;
            }
        }
        return NULL;
    }
    void *nv_rs_alloc_reg_abandon(u64 t) {
        for (int i = 0; i < 16; i++) {
            if (g_alloc_slots[i].used && g_alloc_slots[i].token == t) {
                void *p = g_alloc_slots[i].ptr;
                g_alloc_slots[i].used = false;
                return p;
            }
        }
        return NULL;
    }
    void nv_rs_alloc_reg_release_storage(void) {}

    u64 nv_rs_pinned_area_bytes(u64 s, u64 e, u64 vs, u64 ve) {
        u64 lo = s > vs ? s : vs;
        u64 hi = e < ve ? e : ve;
        return hi > lo ? (hi - lo) : 0;
    }
    u32 nv_rs_pinned_range_cache(u64 rb, u64 ub, u64 wb) {
        (void)rb;
        if (ub) return 1;
        if (wb) return 2;
        return 0;
    }
    bool nv_rs_pinned_sources_add(void **ow, u64 *oc, void **sr, u64 *sc, u64 cap,
                                  void *o, void *const *h, u64 hc) {
        (void)ow; (void)oc; (void)sr; (void)sc; (void)cap; (void)o; (void)h; (void)hc;
        return true;
    }

    void *nv_rs_dma_reg_find(void *a, u32 g, void *d) {
        for (int i = 0; i < 16; i++)
            if (g_dma_slots[i].used && g_dma_slots[i].alloc_ptr == a &&
                g_dma_slots[i].gpu_id == g && g_dma_slots[i].dev_ptr == d)
                return g_dma_slots[i].dm_ptr;
        return NULL;
    }
    bool nv_rs_dma_reg_can_admit(void *a, void *ex, bool ns) { (void)a; (void)ex; (void)ns; return true; }
    u32 nv_rs_dma_reg_insert(void *a, u32 g, void *d, void *dm, bool ns) {
        for (int i = 0; i < 16; i++) {
            if (!g_dma_slots[i].used) {
                g_dma_slots[i].used = true;
                g_dma_slots[i].alloc_ptr = a;
                g_dma_slots[i].gpu_id = g;
                g_dma_slots[i].dev_ptr = d;
                g_dma_slots[i].dm_ptr = dm;
                g_dma_slots[i].needs_sync = ns;
                return 0;
            }
        }
        return 0x00000051u; /* NV_ERR_NO_MEMORY */
    }
    bool nv_rs_dma_reg_mark_needs_sync(void *a, u32 g, void *d) {
        for (int i = 0; i < 16; i++)
            if (g_dma_slots[i].used && g_dma_slots[i].alloc_ptr == a &&
                g_dma_slots[i].gpu_id == g && g_dma_slots[i].dev_ptr == d) {
                g_dma_slots[i].needs_sync = true;
                return true;
            }
        return false;
    }
    bool nv_rs_dma_reg_clear_needs_sync(void *a, u32 g, void *d) {
        for (int i = 0; i < 16; i++)
            if (g_dma_slots[i].used && g_dma_slots[i].alloc_ptr == a &&
                g_dma_slots[i].gpu_id == g && g_dma_slots[i].dev_ptr == d) {
                g_dma_slots[i].needs_sync = false;
                return true;
            }
        return false;
    }
    bool nv_rs_dma_reg_has_any_needs_sync(void) {
        for (int i = 0; i < 16; i++)
            if (g_dma_slots[i].used && g_dma_slots[i].needs_sync) return true;
        return false;
    }
    size_t nv_rs_dma_reg_slot_len(void) { return 16; }
    bool nv_rs_dma_reg_entry_at(size_t i, void **oa, void **od, void **odm, bool *ons) {
        if (i >= 16 || !g_dma_slots[i].used) return false;
        if (oa) *oa = g_dma_slots[i].alloc_ptr;
        if (od) *od = g_dma_slots[i].dev_ptr;
        if (odm) *odm = g_dma_slots[i].dm_ptr;
        if (ons) *ons = g_dma_slots[i].needs_sync;
        return true;
    }
    void *nv_rs_dma_reg_remove(void *a, u32 g, void *d) {
        for (int i = 0; i < 16; i++) {
            if (g_dma_slots[i].used && g_dma_slots[i].alloc_ptr == a &&
                g_dma_slots[i].gpu_id == g && g_dma_slots[i].dev_ptr == d) {
                void *dm = g_dma_slots[i].dm_ptr;
                g_dma_slots[i].used = false;
                return dm;
            }
        }
        return NULL;
    }
    void *nv_rs_dma_reg_pop_for_alloc(void *a) {
        for (int i = 0; i < 16; i++) {
            if (g_dma_slots[i].used && g_dma_slots[i].alloc_ptr == a) {
                void *dm = g_dma_slots[i].dm_ptr;
                g_dma_slots[i].used = false;
                return dm;
            }
        }
        return NULL;
    }
    void *nv_rs_dma_reg_pop_for_dev(void *d) {
        for (int i = 0; i < 16; i++) {
            if (g_dma_slots[i].used && g_dma_slots[i].dev_ptr == d) {
                void *dm = g_dma_slots[i].dm_ptr;
                g_dma_slots[i].used = false;
                return dm;
            }
        }
        return NULL;
    }
    void nv_rs_dma_reg_for_each_alloc(void *a, void (*cb)(void *, void *), void *ctx) {
        for (int i = 0; i < 16; i++)
            if (g_dma_slots[i].used && g_dma_slots[i].alloc_ptr == a)
                cb(g_dma_slots[i].dm_ptr, ctx);
    }

    int nv_rs_sysmem_make_uncached(struct page **p, u64 c) { (void)p; (void)c; return 0; }
    int nv_rs_sysmem_make_wc(struct page **p, u64 c) { (void)p; (void)c; return 0; }
    bool nv_rs_sysmem_may_release(struct page **p, u64 c, bool u) { (void)p; (void)c; (void)u; return true; }
    u32 nv_rs_gpu_events(void *n, u32 g, u32 m) { (void)n; (void)g; (void)m; return 0; }
    u32 nv_rs_gpu_events_retry(void *n, void *out, u32 cap) { (void)n; (void)out; (void)cap; return 0; }
    void nv_rs_gpu_events_dispatch_modeset(const void *items, u32 count) { (void)items; (void)count; }
    u32 nv_rs_gpu_acquire_pending_kcb_refs(u32 start_slot) { (void)start_slot; return 0; }
    void nv_rs_gpu_dispatch_pending_kcbs(u32 slot_mask) { (void)slot_mask; }
    void nv_rs_ga10x_take_pending_kcb_joins(void *out) { if (out) memset(out, 0, 36); }
    void nv_rs_ga10x_finish_pending_kcb_joins(const void *batch) { (void)batch; }

    /* ---- Rust RMAPI FFI mocks ---- */
    void nv_rs_rmapi_rollback_os_desc(void *n, u32 c, u32 h, u64 id) { (void)n; (void)c; (void)h; (void)id; }
    size_t nv_rs_rmapi_state_size(void) { return sizeof(M.fake_rmapi_state); }
    size_t nv_rs_rmapi_state_align(void) { return 8; }
    int nv_rs_rmapi_init(void *node) { (void)node; M.rmapi_init_calls++; return 0; }
    int nv_rs_rmapi_gpu_add(void *node, const struct nv_rs_rmapi_gpu *gpu) {
        (void)node;
        last_added_root_port = gpu->root_port;
        M.gpu_add_calls++;
        return (int)(M.next_minor++);
    }
    int nv_rs_rmapi_gpu_remove(void *node, u32 d, u8 b, u8 s) { (void)node; (void)d; (void)b; (void)s; M.gpu_remove_calls++; return 0; }
    void nv_rs_rmapi_gpu_release_power_slot(u32 g) { (void)g; }
    void nv_rs_rmapi_gpu_inforom_remove(u32 g, u8 f) { (void)g; (void)f; }
    int nv_rs_rmapi_gpu_minor(void *n, u32 d, u8 b, u8 s) { (void)n; (void)d; (void)b; (void)s; return 0; }
    int nv_rs_rmapi_gpu_uuid(void *n, u32 g, u8 *u) { (void)n; (void)g; memset(u, 0xaa, 16); return 0; }
    int nv_rs_rmapi_gpu_vbios_version(void *n, u32 g, u32 *r, u32 *o) { (void)n; (void)g; *r = 0x90000100u; *o = 1; return 0; }
    const char *nv_rs_device_name(u16 d, u16 sv, u16 sd, size_t *l) {
        (void)d; (void)sv; (void)sd; if (l) *l = 10; return "Tesla V100";
    }
    int nv_rs_rmapi_prepare(void *n, u64 o, u64 fo, bool a, bool cn, u32 ga, u32 esc, u8 *top, size_t tl,
                            u64 *addr, size_t *len, int *res) {
        (void)n; (void)o; (void)fo; (void)a; (void)cn; (void)ga; (void)esc; (void)top; (void)tl;
        M.prepare_calls++;
        *addr = 0; *len = 0; *res = 0;
        return M.prepare_ret;
    }
    int nv_rs_rmapi_prepare_alloc(bool cn, const u8 *top, size_t tl, u64 *addr, size_t *len) {
        (void)cn; (void)top; (void)tl; *addr = 0; *len = 0; return 0;
    }
    int nv_rs_rmapi_nested_plan(const u8 *top, size_t tl, const u8 *p, size_t pl, u64 *in, u64 *out, size_t *len) {
        (void)top; (void)tl; (void)p; (void)pl; *in = 0; *out = 0; *len = 0; return 0;
    }
    bool nv_rs_rmapi_os_desc_request(u32 esc, const u8 *top, size_t len, bool cn, void *out) {
        (void)esc; (void)top; (void)len; (void)cn; (void)out; return false;
    }
    int nv_rs_rmapi_execute(void *n, u64 o, u64 fo, bool a, bool cn, u32 ga, u32 esc, u8 *top, size_t tl,
                            u8 *p, size_t pl, u8 *ne, size_t nl, void *w, u32 *wc, void *od, u32 *bm) {
        (void)n; (void)o; (void)fo; (void)a; (void)cn; (void)ga; (void)top; (void)tl;
        (void)p; (void)pl; (void)ne; (void)nl; (void)w; (void)od;
        M.execute_calls++;
        M.last_execute_escape = esc;
        if (wc) *wc = 0;
        if (bm) *bm = 580;
        return M.execute_ret;
    }
    size_t nv_rs_rmapi_reserve_build_version(void) { return 0; }
    void nv_rs_rmapi_finish_build_version(size_t r, u32 m) { (void)r; (void)m; }
    int nv_rs_rmapi_gpu_open(void *n, u32 m) { (void)n; (void)m; M.gpu_open_calls++; return 0; }
    int nv_rs_rmapi_gpu_external_client(void *n, u32 m, u32 inc) { (void)n; (void)m; (void)inc; M.gpu_ext_client_calls++; return 0; }
    bool nv_rs_ga10x_pending_tgp_restore_for_probe(u64 dsn, u32 *st) { (void)dsn; if (st) *st = 0; return false; }
    u32 nv_rs_rmapi_attach_register_count(void) { return M.attach_reg_count; }
    u32 nv_rs_rmapi_attach_register(void *n, u32 m, u32 idx, bool *opt) {
        (void)n; (void)m; if (opt) *opt = false; return 0x1373a0u + idx * 4u;
    }
    bool nv_rs_rmapi_gpu_needs_registers(void *n, u32 m) { (void)n; (void)m; return M.needs_attach_regs; }
    int nv_rs_rmapi_gpu_attach_registers(void *n, u32 m, const u32 *v, u32 c) {
        (void)n; (void)m; (void)v; (void)c; M.attach_reg_calls++; return 0;
    }
    int nv_rs_rmapi_set_cpu_info(void *n, const void *i) { (void)n; (void)i; return 0; }
    int nv_rs_rmapi_set_host_bridge(void *n, u16 v, u16 d) { (void)n; (void)v; (void)d; return 0; }
    int nv_rs_rmapi_set_force_p2p(void *n, u32 m) { (void)n; (void)m; return 0; }
    int nv_rs_rmapi_set_v100_cilp(void *n, u32 e) { (void)n; (void)e; return 0; }
    int nv_rs_rmapi_set_v100_bar1_p2p(void *n, u32 e) { (void)n; (void)e; return 0; }
    u32 nv_rs_v100_cilp(void) { return 0; }
    bool nv_rs_rmapi_set_gsp_abi(u32 v) { (void)v; return true; }
    void nv_rs_rmapi_set_strict_version_check(bool s) { (void)s; }
    size_t nv_rs_rmapi_get_driver_version(char *v, size_t l) { return (size_t)snprintf(v, l, "580.178.04"); }
    void nv_rs_rmapi_set_driver_version(const char *v, size_t l) { (void)v; (void)l; }
    int nv_rs_rmapi_hint_caller_version(void *n, u64 fo, u32 p, const char *v, size_t l) {
        (void)n; (void)fo; (void)p; (void)v; (void)l; return 0;
    }
    bool nv_rs_rmapi_driver_version_supported(void) { return true; }
    int nv_rs_profile_select(const u8 *v, size_t l, u8 *ver, size_t vl, u32 *oi) {
        (void)v; (void)l; (void)ver; (void)vl; if (oi) *oi = 0; return 0;
    }
    bool nv_rs_ga10x_gsp_enabled(void) { return false; }
    const char *nv_rs_ga10x_gsp_rm(void) { return ""; }
    int nv_rs_rmapi_gpu_release(void *n, u32 m) { (void)n; (void)m; M.gpu_release_calls++; return 0; }
    u32 nv_rs_rmapi_register_fd(bool a, bool b, bool c, bool d) { (void)a; (void)b; (void)c; (void)d; return 0; }
    u32 nv_rs_rmapi_resolve_dmabuf_object(void *n, u64 o, u64 co, bool a, u32 hc, u32 hm, u64 off, u64 sz,
                                          void *out, struct nv_rs_dmabuf_range *r, u32 mr, struct nv_rs_dmabuf_pin *pin) {
        (void)n; (void)o; (void)co; (void)a; (void)hc; (void)hm; (void)off; (void)sz;
        (void)out; (void)r; (void)mr; (void)pin; return 0x57u;
    }
    void nv_rs_rmapi_dmabuf_unpin(void *n, const struct nv_rs_dmabuf_pin *p) { (void)n; (void)p; }
    int nv_rs_rmapi_copy_fault(u32 e, u8 *t, size_t l, bool o) { (void)e; (void)t; (void)l; (void)o; return -EFAULT; }
    bool nv_rs_rmapi_nested_copy_out(const u8 *t, size_t l) { (void)t; (void)l; return false; }
    bool nv_rs_rmapi_params_copy_out(u32 e, const u8 *t, size_t l) { (void)e; (void)t; (void)l; return false; }
    int nv_rs_rmapi_close(void *n, u64 o) { (void)n; (void)o; M.close_calls++; return 0; }
    u32 nv_rs_rmapi_drain_uvm_unpins(void) { return 0; }
    u32 nv_rs_rmapi_rc_recover_fault(u32 g, u64 ip, u32 xid, bool mc, u32 *ch, u32 *tsg, u32 *diag, bool *retry) {
        (void)g; (void)ip; (void)xid; (void)mc;
        M.rc_recover_fault_calls++;
        if (ch) *ch = 1;
        if (tsg) *tsg = 2;
        if (diag) *diag = 0;
        if (retry) *retry = false;
        return 0;
    }
    u32 nv_rs_rmapi_rc_recover_pgraph_fault(u32 g, u64 rg, u64 ip, u32 xid, u32 mfi,
                                            u32 *ch, u32 *tsg, u32 *diag, bool *stale, bool *retry) {
        (void)g; (void)rg; (void)xid; (void)mfi;
        if (M.rc_recover_pgraph_calls < 8)
            M.rc_recover_pgraph_inst_ptrs[M.rc_recover_pgraph_calls] = ip;
        M.rc_recover_pgraph_calls++;
        if (ch) *ch = 3;
        if (tsg) *tsg = 4;
        if (diag) *diag = 0;
        if (stale) *stale = M.rc_pgraph_stale_ret;
        if (retry) *retry = M.rc_pgraph_retry_ret;
        return 0;
    }
    void nv_rs_rmapi_rc_abandon_pgraph_fault(u32 g, u64 rg, u64 ip, u32 xid) {
        (void)g; (void)rg; (void)ip; (void)xid; M.rc_abandon_pgraph_calls++;
    }
    void nv_rs_rmapi_mmu_fault_text(u32 g, u64 va, u32 info, char *out, size_t len) {
        (void)g; (void)va; (void)info; snprintf(out, len, "mock fault");
    }
    void nv_rs_rmapi_service_interrupts_for_gpu(u32 g) { (void)g; }
    void nv_rs_rmapi_hbm_slot_reclaim(void *n, u32 g) { (void)n; (void)g; }
    bool nv_rs_modeset_register_gpu(u32 g, u32 d, u8 b, u8 s, u8 f, void *od) {
        (void)g; (void)d; (void)b; (void)s; (void)f; (void)od; M.modeset_reg_calls++; return true;
    }
    bool nv_rs_modeset_unregister_gpu(u32 g) { (void)g; M.modeset_unreg_calls++; return true; }
    bool nv_rs_modeset_retire_gpu(u32 g) { (void)g; M.modeset_retire_calls++; return true; }
    u8 nv_rs_uvm_dma_bits_for_boot0(u32 b) { (void)b; return 47; }
    int nv_rs_gpu_nice_set_policy(void *n, int a, int d, int p, bool dr) { (void)n; (void)a; (void)d; (void)p; (void)dr; return 0; }
    void nv_rs_gpu_nice_get_policy(void *n, u32 *a, u32 *d, u32 *p, u32 *pi, u32 *ts) {
        (void)n; *a = 0; *d = 0; *p = 0; *pi = 0; *ts = 0;
    }
    void nv_rs_gpu_nice_refresh_fallbacks(void *n) { (void)n; }
    int nv_rs_gpu_nice_get_row(void *n, u32 i, void *o) { (void)n; (void)i; (void)o; return -ENOENT; }
    u32 nv_rs_gpu_nice_active_count(void *n) { (void)n; return 0; }
    bool nv_rs_gpu_nice_has_tracked(void *n) { (void)n; return false; }
    u32 nv_rs_gpu_nice_list_pids(void *n, u32 *o, u32 c) { (void)n; (void)o; (void)c; return 0; }
    int nv_rs_gpu_nice_query_pid(void *n, u32 p, u64 st, u32 *u, s32 *en, s32 *ln, u8 *ho) {
        (void)n; (void)p; (void)st; (void)u; (void)en; (void)ln; (void)ho; return -ENOENT;
    }
    s32 nv_rs_gpu_nice_preview_nice(void *n, u32 p, u64 st, s32 ln, const u8 *c, size_t cl, bool dc, bool ig) {
        (void)n; (void)p; (void)st; (void)ln; (void)c; (void)cl; (void)dc; (void)ig; return 0;
    }
    int nv_rs_gpu_nice_set_pid(void *n, u32 p, u64 st, u32 u, const u8 *c, size_t cl, int dc, s32 ln, s32 ov, bool clr, int ad) {
        (void)n; (void)p; (void)st; (void)u; (void)c; (void)cl; (void)dc; (void)ln; (void)ov; (void)clr; (void)ad; return 0;
    }
    int nv_rs_gpu_nice_sync_pid(void *n, u32 p, u64 st, u32 u, s32 ln, const u8 *c, size_t cl, int dc, bool al, bool dr) {
        (void)n; (void)p; (void)st; (void)u; (void)ln; (void)c; (void)cl; (void)dc; (void)al; (void)dr; return 0;
    }
    void nv_rs_gpu_nice_drain(void *n, bool tb) { (void)n; (void)tb; }
    int nv_rs_gpu_nice_desktop_comm(void *n, bool add, const u8 *nm, size_t l) { (void)n; (void)add; (void)nm; (void)l; return 0; }
    size_t nv_rs_gpu_nice_copy_custom_comms(void *n, u8 *o, size_t c) { (void)n; (void)o; (void)c; return 0; }
    int nv_rs_gpu_nice_drm_master(void *n, u32 g, u32 p, u64 st) {
        (void)n; (void)g; (void)st; M.gpu_nice_drm_master_calls++; M.last_drm_master_pid = p; return 0;
    }
    u32 nv_rs_rusd_refresh(void *n) { (void)n; return 0; }
    bool nv_rs_sample_channels(void) { return false; }
    void nv_rs_return_mapped(void) {}
    int nv_rs_file_map_insert_alloc(u64 o, void *a, u64 pi, u32 p, u32 c, u64 sz) {
        (void)o; (void)a; (void)pi; (void)p; (void)c; (void)sz; return 0;
    }
    int nv_rs_file_map_insert_io(u64 o, u64 ip, u64 ib, u32 p, u32 c) { (void)o; (void)ip; (void)ib; (void)p; (void)c; return 0; }
    int nv_rs_file_map_insert_io_scatter(u64 o, void *sp, u64 ib, u32 p, u32 c) { (void)o; (void)sp; (void)ib; (void)p; (void)c; return 0; }
    struct mock_file_map_record {
        u64 owner;
        void *alloc_ptr;
        u64 page_index;
        u64 io_phys;
        u64 io_bytes;
        u32 protection;
        u32 caching;
        bool is_io;
    };
    bool nv_rs_file_map_get(u64 o, void *out) {
        if (!M.mock_io_map_valid || o == 0 || M.mock_io_map_owner == 0 || o != M.mock_io_map_owner)
            return false;
        if (out) {
            struct mock_file_map_record *rec = (struct mock_file_map_record *)out;
            memset(rec, 0, sizeof(*rec));
            rec->owner = M.mock_io_map_owner;
            rec->io_phys = M.mock_io_map_phys;
            rec->io_bytes = M.mock_io_map_bytes;
            rec->is_io = true;
        }
        return true;
    }
    bool nv_rs_file_map_take(u64 o, void *out) {
        if (!nv_rs_file_map_get(o, out))
            return false;
        M.mock_io_map_valid = false;
        return true;
    }
    void *nv_rs_file_map_remove(u64 o) { (void)o; return NULL; }
    u32 nv_rs_gpu_slot_activate(u32 m, u32 g, u64 b0, u64 b0s, u64 b1, u64 b1s) {
        (void)m; (void)g; (void)b0; (void)b0s; (void)b1; (void)b1s; M.slot_activate_calls++; return 1;
    }
    u32 nv_rs_gpu_slot_deactivate(u32 m) { (void)m; M.slot_deactivate_calls++; return 1; }
    bool nv_rs_gpu_slot_is_live_gen(u32 m, u32 g) { (void)m; (void)g; return true; }
    bool nv_rs_gpu_slot_set_numa(u32 m, s32 s) { (void)m; (void)s; return true; }
    bool nv_rs_gpu_slot_validate_bar0(u32 m, u32 g, u64 o, u64 l, u64 *p) { (void)m; (void)g; (void)o; (void)l; (void)p; return false; }
    bool nv_rs_gpu_slot_validate_bar1(u32 m, u32 g, u64 ao, u64 al, u64 ro, u64 *ip, u64 *ua) {
        (void)m; (void)g; (void)ao; (void)al; (void)ro; (void)ip; (void)ua; return false;
    }
    bool nv_rs_sysmem_pool_push(void *page) { (void)page; return false; }
    u32 nv_rs_sysmem_pool_pop_batch(struct page **out, u32 limit) { (void)out; (void)limit; return 0; }
    void *nv_rs_sysmem_pool_pop_for_trim(u64 retain) { (void)retain; return NULL; }
    u64 nv_rs_sysmem_pool_len(void) { return 0; }
    void nv_rs_sysmem_pool_release_storage(void) {}
    void nv_rs_rmapi_commit_client_vram(void) {}
    bool nv_rs_rmapi_memory_report(u32 g, u32 p, void *o) { (void)g; (void)p; memset(o, 0, 48); return true; }
    u32 nv_rs_rmapi_reg_ext_user_pages(u32 c, u32 d, u32 h, u32 g, u64 t, u64 b) {
        (void)c; (void)d; (void)h; (void)g; (void)t; (void)b; M.reg_ext_user_pages_calls++; return 0;
    }
    """
)

TEST_HARNESS_C = textwrap.dedent(
    r"""
    #include "mock_rmapi_state.h"
    #include "rmapi_node.h"

    extern struct nv_rs_pcie_port last_added_root_port;

    extern void nv_rs_gpu_nice_set_drm_master(u32 gpu_id, u32 pid, u64 start_time);
    extern void nv_rs_rmapi_dyn_bar1_ready(u32 gpu_id, u64 static_end);
    extern void nv_rs_rmapi_bar1_static_ready(u32 gpu_id, u64 static_end);
    extern void nv_rs_rmapi_bar1_static_clear(u32 gpu_id);
    extern void nv_rs_rmapi_node_lock(void);
    extern void nv_rs_rmapi_node_unlock(void);
    extern u32 nv_rs_rmapi_os_alloc_pages(u64 count, u64 page, bool contiguous, u32 cache, u64 *token);
    extern void nv_rs_rmapi_os_free_pages(u64 token);
    extern u32 nv_rs_rmapi_os_page_dma(u32 gpu_id, u64 token, u64 page_index, u64 *dma_out);
    extern bool nv_rs_file_map_get(u64 owner, void *out);

    struct reader_ctx {
        int reads;
        int released;
    };
    static int test_read32(void *cookie, u64 offset, u32 *value) {
        struct reader_ctx *rc = cookie;
        rc->reads++;
        *value = 0x12340000u | (u32)(offset & 0xffffu);
        return 0;
    }
    static void test_release(void *cookie) {
        struct reader_ctx *rc = cookie;
        rc->released++;
    }

    static u32 bdf_gpu_id(u32 domain, u8 bus, u8 slot) {
        return ((domain & 0xffffu) << 16) | ((u32)bus << 8) | ((u32)slot << 3);
    }

    static struct nv_rs_rmapi_gpu_desc make_desc(struct device *dev, struct reader_ctx *rc,
                                                 struct nv_rs_gpu_owner *owner) {
        struct nv_rs_rmapi_gpu_desc d;
        memset(&d, 0, sizeof(d));
        d.dev = dev;
        d.domain = 0;
        d.bus = 0x18;
        d.slot = 0;
        d.function = 0;
        d.vendor = PCI_VENDOR_ID_NVIDIA;
        d.device = 0x1db5;
        d.subsystem_vendor = PCI_VENDOR_ID_NVIDIA;
        d.subsystem = 0x1249;
        d.revision = 0xa1;
        d.pci_class = 0x030200;
        d.irq = 42;
        d.bar0 = 0xd0000000ULL;
        d.bar0_size = 0x01000000ULL;
        d.bar1 = 0xe0000000ULL;
        d.bar1_size = 0x10000000ULL;
        d.bar2 = 0xf0000000ULL;
        d.bar2_size = 0x02000000ULL;
        d.boot0 = 0x140000a1u;
        d.dma_bits = 47;
        d.read32 = test_read32;
        d.release = test_release;
        d.cookie = rc;
        d.owner = owner;
        return d;
    }

    static void test_init_gpu_add_remove_and_telemetry(void)
    {
        mock_rmapi_reset();
        M.runtime_engines_enabled = true;
        M.idle_pstate_enabled = true;
        M.laptop_tgp_allow_override = 1;
        M.laptop_tgp_gen = 1;
        M.laptop_tgp_target_mw = 150000;
        assert(nv_rs_rmapi_node_init() == 0);
        assert(M.rmapi_init_calls == 1);
        assert(M.active_misc_devs >= 1);
        assert(M.active_shrinkers >= 1);

        struct device gdev = { .refs = 1, .dma_mask_val = DMA_BIT_MASK(32) };
        struct reader_ctx rctx = { 0, 0 };
        struct nv_rs_gpu_owner owner = { .refs = 1 };
        struct nv_rs_rmapi_gpu_desc desc = make_desc(&gdev, &rctx, &owner);
        int minor = nv_rs_rmapi_node_gpu_add_desc(&desc);
        assert(minor == 0);
        assert(M.gpu_add_calls == 1);
        assert(last_added_root_port.vendor == 0 && last_added_root_port.device == 0
               && last_added_root_port.bdf == 0);
        assert(M.slot_activate_calls == 1);
        assert(M.modeset_reg_calls == 1);

        u32 gpu_id = bdf_gpu_id(0, 0x18, 0);
        struct device *got = nv_rs_rmapi_gpu_device_get(gpu_id);
        assert(got == &gdev);
        put_device(got);

        /* Power telemetry & DMA bit negotiation (clamped to desc.dma_bits=47, skipped when already wide) */
        nv_rs_rmapi_update_power_telemetry(gpu_id, 1, 5, 12, 250000);
        nv_rs_rmapi_set_power_cap_mw(gpu_id, 220000);
        nv_rs_rmapi_set_laptop_tgp_status(gpu_id, 3, 150000, 0, 1, 150000, 0, false);
        nv_rs_rmapi_set_tensor_fp32_rate(gpu_id, 2);
        nv_rs_rmapi_set_gcx_support(gpu_id, true, false);
        nv_rs_rmapi_set_rtd3_enabled(gpu_id, true);

        struct seq_file seq;
        assert(mock_render_proc("information", &seq));
        assert(strstr(seq.buf, "Tensor FP32-Acc Rate: \t full\n") != NULL);
        assert(mock_render_proc("power", &seq));
        assert(strstr(seq.buf, "Runtime D3 status:          Enabled (coarse-grained)\n") != NULL);
        assert(strstr(seq.buf, " Video Memory Self Refresh: Supported\n") != NULL);
        assert(strstr(seq.buf, " Video Memory Off:          Not Supported\n") != NULL);
        assert(strstr(seq.buf, "Idle P-State Governor:      low-power\n") != NULL);
        assert(strstr(seq.buf, "Idle P-State Transitions:   5\n") != NULL);
        assert(strstr(seq.buf, "Idle P-State Total Seconds: 12\n") != NULL);
        assert(strstr(seq.buf, "Power Limit Override:       220.000 W (220000 mW)\n") != NULL);
        assert(strstr(seq.buf, "Laptop TGP Override:        Applied (150000 mW, target 150000 mW)\n") != NULL);

        assert(nv_rs_rmapi_gpu_dma_bits(gpu_id) == 47);
        nv_rs_rmapi_gpu_negotiate_dma(gpu_id, 52);
        assert(M.pci_widen_dma_calls == 1 && M.last_widen_dma_bits == 47);
        gdev.dma_mask_val = DMA_BIT_MASK(47);
        nv_rs_rmapi_gpu_negotiate_dma(gpu_id, 40);
        assert(M.pci_widen_dma_calls == 1); /* already >= 40 bits */

        nv_rs_rmapi_node_gpu_remove_by_bdf(0, 0x18, 0);
        assert(rctx.released == 1);
        assert(M.gpu_remove_calls == 1);
        assert(M.slot_deactivate_calls == 1);
        /* Two-phase modeset removal: once before RM/GSP teardown and once after runtime stop. */
        assert(M.modeset_unreg_calls == 2);
        assert(M.modeset_retire_calls == 2);

        nv_rs_rmapi_node_exit();
        mock_rmapi_assert_clean();
    }

    static void test_probe_forwards_root_port(void)
    {
        mock_rmapi_reset();
        assert(nv_rs_rmapi_node_init() == 0);

        struct pci_bus host = { .domain_nr = 7, .number = 0x20 };
        struct pci_dev root = {
            .bus = &host, .devfn = PCI_DEVFN(3, 1),
            .vendor = 0x8086, .device = 0x6f08, .pcie_type = PCI_EXP_TYPE_ROOT_PORT,
        };
        struct pci_bus switch_bus = { .domain_nr = 7, .number = 0x21, .self = &root };
        struct pci_dev upstream = { .bus = &switch_bus, .vendor = 0x10b5, .device = 0x8747 };
        struct pci_bus downstream_bus = { .domain_nr = 7, .number = 0x22, .self = &upstream };
        struct pci_dev downstream = { .bus = &downstream_bus, .vendor = 0x10b5, .device = 0x8747 };
        struct pci_bus gpu_bus = { .domain_nr = 7, .number = 0x23, .self = &downstream };
        struct pci_dev gpu = {
            .dev = { .bus = &pci_bus_type, .refs = 1, .dma_mask_val = DMA_BIT_MASK(47) },
            .bus = &gpu_bus, .vendor = 0x10de, .device = 0x1db5, .class = 0x030200,
        };

        assert(nv_rs_rmapi_node_gpu_add(&gpu, 0x140000a1u) == 0);
        assert(M.gpu_add_calls == 1);
        assert(last_added_root_port.vendor == 0x8086);
        assert(last_added_root_port.device == 0x6f08);
        assert(last_added_root_port.bdf == 0x00072019u);

        nv_rs_rmapi_node_gpu_remove_by_bdf(7, 0x23, 0);
        nv_rs_rmapi_node_exit();
        mock_rmapi_assert_clean();
    }

    static void test_ctl_gpu_open_events_and_kernel_open(void)
    {
        mock_rmapi_reset();
        M.needs_attach_regs = true;
        M.attach_reg_count = 2;
        M.runtime_engines_enabled = true;
        assert(nv_rs_rmapi_node_init() == 0);

        struct device gdev = { .refs = 1 };
        struct reader_ctx rctx = { 0, 0 };
        struct nv_rs_gpu_owner owner = { .refs = 1 };
        struct nv_rs_rmapi_gpu_desc desc = make_desc(&gdev, &rctx, &owner);
        assert(nv_rs_rmapi_node_gpu_add_desc(&desc) == 0);

        /* Find control miscdevice */
        struct miscdevice *ctl_misc = NULL;
        for (int i = 0; i < M.active_misc_devs; i++) {
            if (strcmp(M.misc_devs[i]->name, "nvidia-rs-rmapi-ctl") == 0)
                ctl_misc = M.misc_devs[i];
        }
        assert(ctl_misc != NULL && ctl_misc->fops != NULL);

        /* Open control node */
        struct inode ctl_ino = { 0 };
        struct file ctl_file = { .f_inode = &ctl_ino, .f_op = ctl_misc->fops, .refs = 1 };
        assert(ctl_misc->fops->open(&ctl_ino, &ctl_file) == 0);
        u64 ctl_owner = nv_rs_rmapi_os_file_owner(&ctl_file);
        assert(ctl_owner != 0);
        M.fds[5] = &ctl_file;
        assert(nv_rs_rmapi_os_ctl_fd_owner(5) == ctl_owner);

        /* Poll empty -> 0; dataless post -> one-shot EPOLLPRI | EPOLLIN; data event -> persistent */
        assert(ctl_misc->fops->poll(&ctl_file, NULL) == 0);
        nv_rs_rmapi_file_post(ctl_owner);
        assert(ctl_misc->fops->poll(&ctl_file, NULL) == (EPOLLPRI | EPOLLIN));
        assert(ctl_misc->fops->poll(&ctl_file, NULL) == 0);
        assert(nv_rs_rmapi_file_post_data(ctl_owner, 0xabcdu, 1u, 0x1122u, 0x33u) == true);
        assert(ctl_misc->fops->poll(&ctl_file, NULL) == (EPOLLPRI | EPOLLIN));
        assert(ctl_misc->fops->poll(&ctl_file, NULL) == (EPOLLPRI | EPOLLIN));

        /* Kernel open / close GPU (external & non-external) */
        u32 gpu_id = bdf_gpu_id(0, 0x18, 0);
        assert(M.pci_power_holds == 0);
        assert(nv_rs_rmapi_kernel_open_gpu(gpu_id, true) == 0);
        assert(M.gpu_open_calls == 1);
        assert(M.pci_power_holds == 1 && M.pci_power_get_calls == 1);
        assert(rctx.reads == 2); /* attach registers read on first open */
        assert(M.attach_reg_calls == 1);
        assert(owner.starts == 1);
        nv_rs_rmapi_kernel_close_gpu(gpu_id, true);
        assert(M.gpu_release_calls == 1);
        assert(M.pci_power_holds == 0 && M.pci_power_put_calls == 1);

        M.fds[5] = NULL;
        assert(ctl_misc->fops->release(&ctl_ino, &ctl_file) == 0);
        assert(M.close_calls == 1);

        nv_rs_rmapi_node_gpu_remove_by_bdf(0, 0x18, 0);
        assert(owner.stops == 1); /* runtime stop runs on GPU removal */
        nv_rs_rmapi_node_exit();
        mock_rmapi_assert_clean();
    }

    static void test_pgraph_rc_reserve_schedule_cancel_and_purge(void)
    {
        mock_rmapi_reset();
        assert(nv_rs_rmapi_node_init() == 0);

        struct device gdev = { .refs = 1 };
        struct reader_ctx rctx = { 0, 0 };
        struct nv_rs_gpu_owner owner = { .refs = 1 };
        struct nv_rs_rmapi_gpu_desc desc = make_desc(&gdev, &rctx, &owner);
        assert(nv_rs_rmapi_node_gpu_add_desc(&desc) == 0);
        u32 gpu_id = bdf_gpu_id(0, 0x18, 0);

        /* 1. Reserve slot & schedule PGRAPH RC fault inline -> recovers cleanly */
        u64 epoch = nv_rs_rmapi_pgraph_rc_reserve_slot(gpu_id, false);
        assert(epoch != 0);
        nv_rs_rmapi_schedule_pgraph_rc_fault(gpu_id, 1ULL, 0x100000ULL, 13u, 0x1u, 0x2u, 0x3u, 0ULL, epoch);
        assert(M.rc_recover_pgraph_calls == 1);
        assert(M.rc_recover_pgraph_inst_ptrs[0] == 0x100000ULL);
        assert(mock_pending_work_count() == 0);

        /* 2. Deferred scheduling + cancel by inst_ptr skips canceled entry when worker runs */
        M.run_work_inline = false;
        u64 e1 = nv_rs_rmapi_pgraph_rc_reserve_slot(gpu_id, false);
        u64 e2 = nv_rs_rmapi_pgraph_rc_reserve_slot(gpu_id, false);
        assert(e1 != 0 && e2 != 0);
        nv_rs_rmapi_schedule_pgraph_rc_fault(gpu_id, 1ULL, 0x200000ULL, 13u, 0x1u, 0x2u, 0x3u, 0ULL, e1);
        nv_rs_rmapi_schedule_pgraph_rc_fault(gpu_id, 1ULL, 0x300000ULL, 31u, 0x1u, 0x2u, 0x3u, 0ULL, e2);
        assert(mock_pending_work_count() == 1);
        nv_rs_rmapi_cancel_pgraph_rc_faults_for_inst(gpu_id, 0x200000ULL);
        mock_flush_pending_works();
        assert(mock_pending_work_count() == 0);
        assert(M.rc_recover_pgraph_calls == 2); /* 0x200000 canceled, 0x300000 recovered */
        assert(M.rc_recover_pgraph_inst_ptrs[1] == 0x300000ULL);

        /* 3. Purge clears queued fault without recovering */
        u64 e3 = nv_rs_rmapi_pgraph_rc_reserve_slot(gpu_id, false);
        assert(e3 != 0);
        nv_rs_rmapi_schedule_pgraph_rc_fault(gpu_id, 1ULL, 0x380000ULL, 31u, 0x1u, 0x2u, 0x3u, 0ULL, e3);
        assert(mock_pending_work_count() == 1);
        nv_rs_rmapi_purge_pgraph_rc_gpu(gpu_id);
        mock_flush_pending_works();
        assert(mock_pending_work_count() == 0);
        assert(M.rc_recover_pgraph_calls == 2);

        /* 4. Synchronous RC fault & release_slots */
        u64 e4 = nv_rs_rmapi_pgraph_rc_reserve_slot(gpu_id, true);
        assert(e4 != 0);
        nv_rs_rmapi_pgraph_rc_release_slots(gpu_id, e4, 1);
        /* Verify release_slots restored full 64-slot capacity before GPU removal */
        for (int i = 0; i < 64; i++)
            assert(nv_rs_rmapi_pgraph_rc_reserve_slot(gpu_id, false) != 0);
        assert(nv_rs_rmapi_pgraph_rc_reserve_slot(gpu_id, false) == 0);
        nv_rs_rmapi_purge_pgraph_rc_gpu(gpu_id);
        assert(nv_rs_rmapi_handle_rc_fault(gpu_id, 0x400000ULL, 0xdead0000ULL, 31u) == 0);
        assert(M.rc_recover_fault_calls == 1);

        M.run_work_inline = true;
        nv_rs_rmapi_node_gpu_remove_by_bdf(0, 0x18, 0);
        nv_rs_rmapi_node_exit();
        mock_rmapi_assert_clean();
    }

    static void test_user_mappings_and_bar1_lifecycle(void)
    {
        mock_rmapi_reset();
        assert(nv_rs_rmapi_node_init() == 0);

        struct pci_dev gpdev;
        memset(&gpdev, 0, sizeof(gpdev));
        gpdev.dev.bus = &pci_bus_type;
        gpdev.dev.refs = 1;
        gpdev.dev.dma_mask_val = DMA_BIT_MASK(47);
        gpdev.device = 0x1db5;
        M.owner_pci_stub.dev = &gpdev.dev;
        struct reader_ctx rctx = { 0, 0 };
        struct nv_rs_gpu_owner owner = { .refs = 1 };
        struct nv_rs_rmapi_gpu_desc desc = make_desc(&gpdev.dev, &rctx, &owner);
        assert(nv_rs_rmapi_node_gpu_add_desc(&desc) == 0);
        u32 gpu_id = bdf_gpu_id(0, 0x18, 0);

        /* Dynamic BAR1 live/pm_lost latch & suspend-DMA revocation propagation */
        assert(nv_rs_rmapi_dyn_bar1_is_live(gpu_id) == false);
        nv_rs_rmapi_dyn_bar1_ready(gpu_id, 0x08000000ULL);
        assert(nv_rs_rmapi_dyn_bar1_is_live(gpu_id) == true);
        assert(nv_rs_rmapi_gpu_is_suspend_dma_revoked(gpu_id) == false);

        M.pci_suspend_dma_revoked = true;
        assert(nv_rs_rmapi_gpu_is_suspend_dma_revoked(gpu_id) == true);
        M.pci_suspend_dma_revoked = false;

        /* Revoke with pm_lost=true blocks dyn_bar1_ready until verified_pm_resume clears latch */
        nv_rs_rmapi_revoke_runtime_userd(gpu_id, true);
        assert(nv_rs_rmapi_dyn_bar1_is_live(gpu_id) == false);
        nv_rs_rmapi_dyn_bar1_ready(gpu_id, 0x08000000ULL);
        assert(nv_rs_rmapi_dyn_bar1_is_live(gpu_id) == false);

        nv_rs_rmapi_runtime_userd_ready(gpu_id, true);
        nv_rs_rmapi_dyn_bar1_ready(gpu_id, 0x08000000ULL);
        assert(nv_rs_rmapi_dyn_bar1_is_live(gpu_id) == true);

        nv_rs_rmapi_bar1_static_ready(gpu_id, 0x10000000ULL);
        assert(nv_rs_rmapi_dyn_bar1_is_live(gpu_id) == false);
        nv_rs_rmapi_bar1_static_clear(gpu_id);

        /* Open GPU file, install IO mmap, and verify pause/unpause/fail fault transitions */
        /* The first character device that module init adds serves the per-GPU nodes. */
        assert(M.cdev_count > 0 && M.cdevs[0]->count == 32);
        const struct file_operations *gpu_fops = M.cdevs[0]->ops;
        assert(class_dev("nvidia-rs-rmapi-gpu0") == (long)M.cdevs[0]->dev);

        struct address_space gpu_mapping = { 0 };
        struct inode gpu_ino = { .i_rdev = 0 };
        struct file gpu_file = {
            .f_inode = &gpu_ino,
            .f_op = gpu_fops,
            .f_mapping = &gpu_mapping,
            .refs = 1,
        };
        assert(M.pci_power_holds == 0);
        assert(gpu_fops->open(&gpu_ino, &gpu_file) == 0);
        assert(M.pci_power_holds == 1);
        u64 gpu_owner = (u64)(uintptr_t)gpu_file.private_data;
        assert(gpu_owner != 0);

        M.mock_io_map_valid = true;
        M.mock_io_map_owner = gpu_owner;
        M.mock_io_map_phys = 0xd0001000ULL;
        M.mock_io_map_bytes = 2 * PAGE_SIZE;

        /* A second GPU file has a distinct owner and must not see gpu_file's mapping */
        struct address_space gpu_mapping2 = { 0 };
        struct file gpu_file2 = {
            .f_inode = &gpu_ino,
            .f_op = gpu_fops,
            .f_mapping = &gpu_mapping2,
            .refs = 1,
        };
        assert(gpu_fops->open(&gpu_ino, &gpu_file2) == 0);
        assert(M.pci_power_holds == 2);
        u64 gpu_owner2 = (u64)(uintptr_t)gpu_file2.private_data;
        assert(gpu_owner2 != 0 && gpu_owner2 != gpu_owner);
        assert(!nv_rs_file_map_get(gpu_owner2, NULL));
        struct vm_area_struct vma2;
        memset(&vma2, 0, sizeof(vma2));
        vma2.vm_start = 0x70010000UL;
        vma2.vm_end = 0x70010000UL + 2 * PAGE_SIZE;
        vma2.vm_flags = VM_SHARED;
        vma2.vm_file = &gpu_file2;
        assert(gpu_fops->mmap(&gpu_file2, &vma2) != 0);
        assert(gpu_fops->release(&gpu_ino, &gpu_file2) == 0);
        assert(M.pci_power_holds == 1);
        assert(M.mock_io_map_valid);

        assert(M.remap_pfn_range_calls == 0);
        struct vm_area_struct vma;
        memset(&vma, 0, sizeof(vma));
        vma.vm_start = 0x70000000UL;
        vma.vm_end = 0x70000000UL + 2 * PAGE_SIZE;
        vma.vm_flags = VM_SHARED;
        vma.vm_file = &gpu_file;
        assert(gpu_fops->mmap(&gpu_file, &vma) == 0);
        assert(M.remap_pfn_range_calls == 1);
        assert(M.last_remap_vma == &vma);
        assert(M.last_remap_addr == 0x70000000UL);
        assert(M.last_remap_pfn == (0xd0001000ULL >> PAGE_SHIFT));
        assert(M.last_remap_size == 2 * PAGE_SIZE);
        assert(pgprot_val(M.last_remap_prot) ==
               pgprot_val(pgprot_noncached(vm_get_page_prot(VM_SHARED))));
        assert(pgprot_val(M.last_remap_prot) == pgprot_val(vma.vm_page_prot));
        assert(vma.vm_ops != NULL && vma.vm_ops->fault != NULL);

        struct vm_fault vmf;
        memset(&vmf, 0, sizeof(vmf));
        vmf.vma = &vma;
        vmf.address = vma.vm_start;
        vmf.pgoff = vma.vm_pgoff;

        /* Normal fault inserts the BAR0 page PFN */
        assert(vma.vm_ops->fault(&vmf) == VM_FAULT_NOPAGE);
        assert(M.vmf_insert_pfn_calls == 1);
        assert(M.last_vmf_pfn == (0xd0001000ULL >> PAGE_SHIFT));

        /* Pause revokes active mapping range and suppresses PFN insertion while returning NOPAGE */
        int unmaps_before = M.unmap_mapping_range_calls;
        nv_rs_rmapi_pause_user_mappings(gpu_id, true);
        assert(M.unmap_mapping_range_calls == unmaps_before + 1);
        assert(M.last_unmap_mapping == &gpu_mapping);
        assert(M.last_unmap_begin == (loff_t)(vma.vm_pgoff << PAGE_SHIFT));
        assert(M.last_unmap_len == (loff_t)(2 * PAGE_SIZE));
        assert(M.last_unmap_even_cows == 1);
        assert(vma.vm_ops->fault(&vmf) == VM_FAULT_NOPAGE);
        assert(M.vmf_insert_pfn_calls == 1);

        /* Resume allows faulting the IO page back in */
        nv_rs_rmapi_pause_user_mappings(gpu_id, false);
        assert(vma.vm_ops->fault(&vmf) == VM_FAULT_NOPAGE);
        assert(M.vmf_insert_pfn_calls == 2);

        /* Permanent fail causes subsequent faults to return VM_FAULT_SIGBUS */
        nv_rs_rmapi_fail_user_mappings(gpu_id);
        assert(vma.vm_ops->fault(&vmf) == VM_FAULT_SIGBUS);
        assert(M.vmf_insert_pfn_calls == 2);

        /* Drop revoked dmabuf pins forwards the GPU's exact pci_dev */
        M.dmabuf_drop_pins_calls = 0;
        M.last_dmabuf_drop_pdev = NULL;
        nv_rs_rmapi_node_lock();
        nv_rs_rmapi_drop_revoked_dmabuf_pins(gpu_id);
        nv_rs_rmapi_node_unlock();
        assert(M.dmabuf_drop_pins_calls == 1 && M.last_dmabuf_drop_pdev == &gpdev);

        assert(gpu_fops->release(&gpu_ino, &gpu_file) == 0);
        assert(M.pci_power_holds == 0);
        assert(!M.mock_io_map_valid);

        /* PCI DMA retire / unmap against real registered sysmem DMA mappings & UVM hooks */
        u64 alloc_tok = 0, dma_addr = 0;
        assert(nv_rs_rmapi_os_alloc_pages(1, PAGE_SIZE, false, 0, &alloc_tok) == 0);
        assert(alloc_tok != 0 && M.total_page_allocs == 1 && mock_active_alloc_count() == 1);
        assert(nv_rs_rmapi_os_page_dma(gpu_id, alloc_tok, 0, &dma_addr) == 0);
        assert(dma_addr != 0 && M.dma_map_page_calls == 1 && M.dma_unmap_page_calls == 0);

        struct nv_rs_pci pci_stub = { .id = 1, .dev = &gpdev.dev };
        nv_rs_rmapi_retire_pci_dma(&pci_stub);
        assert(M.dma_unmap_page_calls == 1 && M.last_dma_unmap_dev == &gpdev.dev);
        assert(M.uvm_retire_pci_dma_calls == 1 && M.last_uvm_retire_dev == &gpdev.dev);

        dma_addr = 0;
        assert(nv_rs_rmapi_os_page_dma(gpu_id, alloc_tok, 0, &dma_addr) == 0);
        assert(dma_addr != 0 && M.dma_map_page_calls == 2);
        nv_rs_rmapi_unmap_pci_dma(&pci_stub);
        assert(M.dma_unmap_page_calls == 2 && M.last_dma_unmap_dev == &gpdev.dev);
        assert(M.uvm_unmap_gpu_dev_calls == 1 && M.last_uvm_unmap_dev == &gpdev.dev);

        nv_rs_rmapi_os_free_pages(alloc_tok);
        assert(M.total_page_allocs == 0 && mock_active_alloc_count() == 0);

        nv_rs_rmapi_node_gpu_remove_by_bdf(0, 0x18, 0);
        nv_rs_rmapi_node_exit();
        mock_rmapi_assert_clean();
    }

    static void test_pid_gpu_nice_and_console_helpers(void)
    {
        mock_rmapi_reset();
        assert(nv_rs_rmapi_node_init() == 0);

        /* PID helpers */
        assert(nv_rs_rmapi_os_in_init_pid_ns() == true);
        assert(nv_rs_rmapi_os_ns_pid(100) == 100);
        u64 ph = nv_rs_rmapi_os_get_pid(100);
        assert(ph != 0);
        assert(nv_rs_rmapi_os_pid_ns_nr(ph) == 100);
        nv_rs_rmapi_os_put_pid(ph);
        assert(M.total_pid_refs == 0);

        /* gpu_nice DRM master forwarding */
        nv_rs_gpu_nice_set_drm_master(0x1800u, 7777u, 99999ULL);
        assert(M.gpu_nice_drm_master_calls == 1 && M.last_drm_master_pid == 7777u);

        /* Primary VGA & BAR child framebuffer console overlap checks */
        struct pci_dev pdev;
        memset(&pdev, 0, sizeof(pdev));
        pdev.resource[1].start = 0xe0000000ULL;
        pdev.resource[1].end = 0xefffffffULL;
        assert(nv_rs_rmapi_primary_vga(&pdev) == false);
        pdev.resource[PCI_ROM_RESOURCE].flags = IORESOURCE_ROM_SHADOW;
        assert(nv_rs_rmapi_primary_vga(&pdev) == true);

        struct resource fb_child = {
            .start = 0xe0000000ULL,
            .end = 0xe07fffffULL,
            .name = "efifb",
        };
        pdev.resource[1].child = &fb_child;
        assert(nv_rs_rmapi_console_size(&pdev) == 0x00800000ULL);
        fb_child.name = "not_console";
        assert(nv_rs_rmapi_console_size(&pdev) == 0);

        /* Mode / evict / reclaim helpers */
        assert(nv_rs_device_file_initial_mode() != 0);
        (void)nv_rs_rmapi_owns_standard_nodes();
        (void)nv_rs_rmapi_gtt_evict_enabled();
        (void)nv_rs_rmapi_evict_mapped_enabled();
        nv_rs_rmapi_stop_backing_reclaim();

        nv_rs_rmapi_node_exit();
        mock_rmapi_assert_clean();
    }

    static struct miscdevice *find_misc(const char *name)
    {
        for (int i = 0; i < M.active_misc_devs; i++)
            if (strcmp(M.misc_devs[i]->name, name) == 0)
                return M.misc_devs[i];
        return NULL;
    }

    /* /dev/nvidia-rs-rmapi-gpu<minor> is a device of the class with the node's own major number, or a misc device when
     * no class device can be made. Without either no node appears and libcuda sees no GPU (#5465). */
    static void test_gpu_node_class_device_or_misc_fallback(void)
    {
        struct pci_dev gpdev;
        struct reader_ctx rctx = { 0, 0 };
        struct nv_rs_gpu_owner owner = { .refs = 1 };
        struct nv_rs_rmapi_gpu_desc desc;
        int misc_before;

        memset(&gpdev, 0, sizeof(gpdev));
        gpdev.dev.bus = &pci_bus_type;
        gpdev.dev.refs = 1;
        gpdev.dev.dma_mask_val = DMA_BIT_MASK(47);
        gpdev.device = 0x1db5;

        mock_rmapi_reset();
        M.owner_pci_stub.dev = &gpdev.dev;
        assert(nv_rs_rmapi_node_init() == 0);
        misc_before = M.active_misc_devs;
        desc = make_desc(&gpdev.dev, &rctx, &owner);
    #if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_CLASS_DEVICE)
        /* The class device: the node's own major and the GPU's minor, no misc device. */
        assert(nv_rs_rmapi_node_gpu_add_desc(&desc) == 0);
        assert(M.cdev_count > 0 && M.cdevs[0]->count == 32);
        assert(class_dev("nvidia-rs-rmapi-gpu0") == (long)M.cdevs[0]->dev);
        assert(find_misc("nvidia-rs-rmapi-gpu0") == NULL && M.active_misc_devs == misc_before);
        nv_rs_rmapi_node_gpu_remove_by_bdf(0, 0x18, 0);
        assert(class_dev("nvidia-rs-rmapi-gpu0") == -1);
        assert(M.active_misc_devs == misc_before);
        nv_rs_rmapi_node_exit();
        mock_rmapi_assert_clean();

        /* device_create fails: the misc fallback below. */
        mock_rmapi_reset();
        M.owner_pci_stub.dev = &gpdev.dev;
        assert(nv_rs_rmapi_node_init() == 0);
        M.device_create_err = -ENOMEM;
        rctx = (struct reader_ctx){ 0, 0 };
        desc = make_desc(&gpdev.dev, &rctx, &owner);
    #endif
        /* No class device (a default KBUILD build, or device_create failed): a misc device with the same name, the
         * configured file mode and the PCI device as parent, so udev, the VFIO guest init and bind_dev_nodes.sh find
         * /dev/nvidia-rs-rmapi-gpu0 as before. */
        assert(nv_rs_rmapi_node_gpu_add_desc(&desc) == 0);
        assert(class_dev("nvidia-rs-rmapi-gpu0") == -1);
        assert(M.active_misc_devs == misc_before + 1);
        struct miscdevice *misc = find_misc("nvidia-rs-rmapi-gpu0");
        assert(misc != NULL && misc->fops != NULL);
        assert(misc->minor == MISC_DYNAMIC_MINOR);
        assert(misc->mode == nv_rs_device_file_initial_mode());
        assert(misc->parent == &gpdev.dev);

        /* misc_open() leaves the miscdevice in private_data, and the inode has the misc minor, not the GPU's. */
        struct address_space gpu_mapping = { 0 };
        struct inode gpu_ino = { .i_rdev = MKDEV(10, 123) };
        struct file gpu_file = {
            .f_inode = &gpu_ino,
            .f_op = misc->fops,
            .f_mapping = &gpu_mapping,
            .refs = 1,
            .private_data = misc,
        };
        /* misc_open() holds misc_mtx: a closed gate is -EAGAIN, not a wait. */
        M.gate_closed = true;
        assert(misc->fops->open(&gpu_ino, &gpu_file) == -EAGAIN);
        assert(M.pci_power_holds == 0);
        M.gate_closed = false;
        assert(misc->fops->open(&gpu_ino, &gpu_file) == 0);
        assert(M.pci_power_holds == 1);
        assert(gpu_file.private_data != NULL && gpu_file.private_data != (void *)misc);
        assert(misc->fops->release(&gpu_ino, &gpu_file) == 0);
        assert(M.pci_power_holds == 0);

        /* GPU removal deregisters it. */
        nv_rs_rmapi_node_gpu_remove_by_bdf(0, 0x18, 0);
        assert(find_misc("nvidia-rs-rmapi-gpu0") == NULL && M.active_misc_devs == misc_before);

        /* misc_register fails too: the add fails and leaves no node and no GPU behind. */
        M.misc_register_err = -EBUSY;
        M.next_minor = 0; /* the Rust side hands out the removed GPU's minor again */
        rctx = (struct reader_ctx){ 0, 0 };
        desc = make_desc(&gpdev.dev, &rctx, &owner);
        assert(nv_rs_rmapi_node_gpu_add_desc(&desc) == -EBUSY);
        assert(find_misc("nvidia-rs-rmapi-gpu0") == NULL && M.active_misc_devs == misc_before);
        assert(class_dev("nvidia-rs-rmapi-gpu0") == -1);
        assert(nv_rs_rmapi_gpu_device_get(bdf_gpu_id(0, 0x18, 0)) == NULL);
        M.misc_register_err = 0;

        /* The minor is free again, and a node still left at module exit is deregistered there. */
        M.next_minor = 0;
        rctx = (struct reader_ctx){ 0, 0 };
        desc = make_desc(&gpdev.dev, &rctx, &owner);
        assert(nv_rs_rmapi_node_gpu_add_desc(&desc) == 0);
        assert(find_misc("nvidia-rs-rmapi-gpu0") != NULL);
        nv_rs_rmapi_node_exit();
        assert(find_misc("nvidia-rs-rmapi-gpu0") == NULL);
        mock_rmapi_assert_clean();
    }

    int main(void)
    {
        char name[64];
        if (!fgets(name, sizeof(name), stdin))
            return 2;
        size_t len = strlen(name);
        while (len > 0 && (name[len - 1] == '\n' || name[len - 1] == '\r'))
            name[--len] = '\0';

        if (strcmp(name, "init_gpu_telemetry") == 0) {
            test_init_gpu_add_remove_and_telemetry();
        } else if (strcmp(name, "probe_root_port") == 0) {
            test_probe_forwards_root_port();
        } else if (strcmp(name, "ctl_open_events") == 0) {
            test_ctl_gpu_open_events_and_kernel_open();
        } else if (strcmp(name, "pgraph_rc") == 0) {
            test_pgraph_rc_reserve_schedule_cancel_and_purge();
        } else if (strcmp(name, "mappings_bar1") == 0) {
            test_user_mappings_and_bar1_lifecycle();
        } else if (strcmp(name, "pid_nice_console") == 0) {
            test_pid_gpu_nice_and_console_helpers();
        } else if (strcmp(name, "gpu_node_class_or_misc") == 0) {
            test_gpu_node_class_device_or_misc_fallback();
        } else {
            fprintf(stderr, "unknown test case: %s\n", name);
            return 3;
        }
        return 0;
    }
    """
)


class RmapiNodeHostTests(unittest.TestCase):
    _tmpdir: tempfile.TemporaryDirectory[str]
    _binary: pathlib.Path

    @classmethod
    def setUpClass(cls) -> None:
        cls._tmpdir = tempfile.TemporaryDirectory(prefix="nv_rs_rmapi_node_host_")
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
        cls._binary = work / "rmapi_node_host_test"

        cmd = cc_cmd() + [
            "-std=gnu11",
            "-UNDEBUG",
            "-DCONFIG_PROC_FS=1",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-Wno-trigraphs",
            "-Wno-unused-parameter",
            f"-I{inc}",
            f"-I{REPO_ROOT / 'kernel-open' / 'nvidia'}",
            f"-I{REPO_ROOT / 'kernel-open' / 'common'}",
            str(REPO_ROOT / "kernel-open" / "nvidia" / "rmapi_node.c"),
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
                f"rmapi_node.c host compile failed ({res.returncode}):\n"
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
                f"rmapi_node host test '{name}' failed ({exc.returncode}):\n"
                f"STDOUT:\n{exc.stdout}\nSTDERR:\n{exc.stderr}"
            )

    def test_init_gpu_add_remove_and_telemetry(self) -> None:
        self._run_case("init_gpu_telemetry")

    def test_probe_forwards_root_port(self) -> None:
        self._run_case("probe_root_port")

    def test_ctl_gpu_open_events_and_kernel_open(self) -> None:
        self._run_case("ctl_open_events")

    def test_pgraph_rc_reserve_schedule_cancel_and_purge(self) -> None:
        self._run_case("pgraph_rc")

    def test_user_mappings_and_bar1_lifecycle(self) -> None:
        self._run_case("mappings_bar1")

    def test_pid_gpu_nice_and_console_helpers(self) -> None:
        self._run_case("pid_nice_console")

    def test_gpu_node_class_device_or_misc_fallback(self) -> None:
        self._run_case("gpu_node_class_or_misc")


def _c_function(name: str) -> str:
    source = (REPO_ROOT / "kernel-open" / "nvidia" / "rmapi_node.c").read_text(encoding="utf-8")
    match = re.search(rf"(?m)^(?:static )?(?:void|int) {name}\([^;{{]*?\)\n\{{[\s\S]*?\n\}}\n", source)
    assert match is not None, name
    return match.group()


class GpuNodeBuildConfigTests(unittest.TestCase):
    """Which node /dev/nvidia-rs-rmapi-gpu<N> becomes in each build (#5465).

    A default KBUILD build has no class device (no -DNV_RS_GPL_CLASS_DEVICE=1). Before the misc fallback it made no
    node at all, so the VFIO guest init and bind_dev_nodes.sh bound no /dev/nvidia<N> and libcuda saw no GPU.
    The host harness above runs the class path and, with device_create failing, the misc fallback; this checks that the
    preprocessor leaves the fallback in the builds that cannot make a class device."""

    FUNCTIONS = ("nv_rs_rmapi_gpu_devnode_create", "nv_rs_rmapi_gpu_devnode_destroy")

    def _preprocess(self, *defines: str) -> dict[str, str]:
        out = {}
        for name in self.FUNCTIONS:
            res = subprocess.run(
                cc_cmd() + ["-E", "-P", "-x", "c", *defines, "-"],
                input=_c_function(name),
                check=True,
                capture_output=True,
                text=True,
                timeout=60,
            )
            out[name] = res.stdout
        return out

    def test_default_kbuild_build_registers_a_misc_device(self) -> None:
        body = self._preprocess('-DKBUILD_MODNAME="nvidia_rs"')
        create, destroy = body[self.FUNCTIONS[0]], body[self.FUNCTIONS[1]]
        self.assertNotIn("device_create(", create)
        self.assertIn("misc_register(&node->misc)", create)
        self.assertIn("node->misc.fops = &nv_rs_rmapi_gpu_misc_operations;", create)
        self.assertIn("node->misc.mode = nv_rs_device_file_initial_mode();", create)
        self.assertIn("node->misc.parent = parent;", create)
        self.assertIn('"nvidia-rs-rmapi-gpu%d", minor', create)
        self.assertNotIn("device_destroy(", destroy)
        self.assertIn("misc_deregister(&node->misc)", destroy)

    def test_class_device_builds_keep_the_misc_fallback(self) -> None:
        for defines in (('-DKBUILD_MODNAME="nvidia_rs"', "-DNV_RS_GPL_CLASS_DEVICE=1"), ()):
            with self.subTest(defines=defines):
                body = self._preprocess(*defines)
                create, destroy = body[self.FUNCTIONS[0]], body[self.FUNCTIONS[1]]
                self.assertIn("device_create(nv_rs_compat_class, parent,", create)
                self.assertLess(create.index("device_create("), create.index("misc_register(&node->misc)"))
                self.assertIn("misc_deregister(&node->misc)", destroy)
                self.assertIn("device_destroy(nv_rs_compat_class, nv_rs_rmapi_own_gpu_devno", destroy)

    def test_add_remove_and_exit_use_the_helpers(self) -> None:
        source = (REPO_ROOT / "kernel-open" / "nvidia" / "rmapi_node.c").read_text(encoding="utf-8")
        add = _c_function("nv_rs_rmapi_node_gpu_add_desc")
        self.assertIn("result = nv_rs_rmapi_gpu_devnode_create(node, desc->dev, minor);", add)
        self.assertNotIn("nv_rs_rmapi_own_gpu_devno", add)
        self.assertIn(
            "nv_rs_rmapi_gpu_devnode_destroy(&nv_rs_rmapi_gpu_nodes[minor], minor);",
            _c_function("nv_rs_rmapi_node_gpu_remove_dev"),
        )
        self.assertIn(
            "nv_rs_rmapi_gpu_devnode_destroy(&nv_rs_rmapi_gpu_nodes[gpu], gpu);",
            _c_function("nv_rs_rmapi_node_exit"),
        )
        # Only the helpers make or remove the node.
        self.assertEqual(source.count("nv_rs_rmapi_own_gpu_devno + (unsigned int)"), 2)
        self.assertEqual(source.count("misc_register(&node->misc)"), 1)
        self.assertEqual(source.count("misc_deregister(&node->misc)"), 1)
        # misc_open() holds misc_mtx: the misc node's open must not sleep on the gate.
        misc_open = _c_function("nv_rs_rmapi_gpu_misc_open_entry")
        self.assertIn("nv_rs_gate_try_enter()", misc_open)
        self.assertNotIn("nv_rs_gate_enter()", misc_open)


if __name__ == "__main__":
    unittest.main()
