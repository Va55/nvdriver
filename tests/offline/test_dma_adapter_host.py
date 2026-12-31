"""Host C unit tests compiling unmodified kernel-open/nvidia/dma_adapter.c."""

from __future__ import annotations

import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
KERNEL_NVIDIA = ROOT / "kernel-open" / "nvidia"

MOCK_HEADERS = {
    "linux/types.h": r"""
#ifndef MOCK_LINUX_TYPES_H
#define MOCK_LINUX_TYPES_H
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef unsigned long long u64;
typedef long long s64;
typedef unsigned long long dma_addr_t;
typedef unsigned int gfp_t;
#define READ_ONCE(x) (*(const volatile __typeof__(x) *)&(x))
#define WRITE_ONCE(x, val) do { *(volatile __typeof__(x) *)&(x) = (val); } while (0)
#endif
""",
    "linux/list.h": r"""
#ifndef MOCK_LINUX_LIST_H
#define MOCK_LINUX_LIST_H
struct list_head { struct list_head *next, *prev; };
#endif
""",
    "linux/overflow.h": r"""
#ifndef MOCK_LINUX_OVERFLOW_H
#define MOCK_LINUX_OVERFLOW_H
#define check_add_overflow(a, b, d) __builtin_add_overflow((a), (b), (d))
#endif
""",
    "linux/atomic.h": r"""
#ifndef MOCK_LINUX_ATOMIC_H
#define MOCK_LINUX_ATOMIC_H
#include <linux/types.h>
typedef struct { int counter; } atomic_t;
typedef struct { s64 counter; } atomic64_t;
#define ATOMIC_INIT(v) { (v) }
#define ATOMIC64_INIT(v) { (v) }
static inline int atomic_read(const atomic_t *v) { return v->counter; }
static inline int atomic_inc_return(atomic_t *v) { return ++v->counter; }
static inline void atomic_dec(atomic_t *v) { --v->counter; }
static inline s64 atomic64_read(const atomic64_t *v) { return v->counter; }
static inline s64 atomic64_cmpxchg(atomic64_t *v, s64 old, s64 new_val)
{
    s64 cur = v->counter;
    if (cur == old)
        v->counter = new_val;
    return cur;
}
#endif
""",
    "linux/mutex.h": r"""
#ifndef MOCK_LINUX_MUTEX_H
#define MOCK_LINUX_MUTEX_H
#include <assert.h>
struct mutex { int locked; int destroyed; };
#define DEFINE_MUTEX(name) struct mutex name = { 0, 0 }
static inline void mutex_init(struct mutex *m) { m->locked = 0; m->destroyed = 0; }
static inline void mutex_lock(struct mutex *m) { assert(!m->destroyed && !m->locked); m->locked = 1; }
static inline void mutex_unlock(struct mutex *m) { assert(!m->destroyed && m->locked); m->locked = 0; }
static inline void mutex_destroy(struct mutex *m) { assert(!m->locked); m->destroyed = 1; }
#endif
""",
    "linux/kernel.h": r"""
#ifndef MOCK_LINUX_KERNEL_H
#define MOCK_LINUX_KERNEL_H
#include <limits.h>
#include <stdbool.h>
#include <stddef.h>
#include <linux/types.h>
#define S64_MAX LLONG_MAX
#define BUILD_BUG_ON(cond) _Static_assert(!(cond), "BUILD_BUG_ON failed")
#define max_t(type, a, b) ((type)(a) > (type)(b) ? (type)(a) : (type)(b))
#define container_of(ptr, type, member) \
    ((type *)((char *)(ptr) - offsetof(type, member)))
static inline bool is_power_of_2(unsigned long long n) { return n != 0 && (n & (n - 1)) == 0; }
#endif
""",
    "linux/mm.h": r"""
#ifndef MOCK_LINUX_MM_H
#define MOCK_LINUX_MM_H
#define PAGE_SHIFT 12
#define PAGE_SIZE (1UL << PAGE_SHIFT)
#define GFP_KERNEL 0u
#endif
""",
    "linux/slab.h": r"""
#ifndef MOCK_LINUX_SLAB_H
#define MOCK_LINUX_SLAB_H
#include <stddef.h>
#include <linux/types.h>
void *kzalloc(size_t size, gfp_t flags);
void kfree(const void *ptr);
#endif
""",
    "linux/device.h": r"""
#ifndef MOCK_LINUX_DEVICE_H
#define MOCK_LINUX_DEVICE_H
#include <linux/types.h>
struct device {
    u64 *dma_mask;
    u64 coherent_dma_mask;
    int refcount;
};
struct device *get_device(struct device *dev);
void put_device(struct device *dev);
void mock_dev_log(const struct device *dev, const char *level, const char *fmt, ...);
#define dev_warn(dev, ...) mock_dev_log((dev), "warn", __VA_ARGS__)
#define dev_warn_ratelimited(dev, ...) dev_warn((dev), __VA_ARGS__)
#define dev_err(dev, ...) mock_dev_log((dev), "err", __VA_ARGS__)
#define dev_info_ratelimited(dev, ...) mock_dev_log((dev), "info", __VA_ARGS__)
#endif
""",
    "linux/module.h": r"""
#ifndef MOCK_LINUX_MODULE_H
#define MOCK_LINUX_MODULE_H
#include <stdbool.h>
struct module { int refcount; };
extern struct module mock_this_module;
#define THIS_MODULE (&mock_this_module)
bool try_module_get(struct module *m);
void module_put(struct module *m);
#endif
""",
    "linux/dma-mapping.h": r"""
#ifndef MOCK_LINUX_DMA_MAPPING_H
#define MOCK_LINUX_DMA_MAPPING_H
#include <stddef.h>
#include <linux/types.h>
#include <linux/device.h>
#define DMA_BIT_MASK(n) (((n) == 64) ? ~0ULL : ((1ULL << (n)) - 1ULL))
void *dma_alloc_coherent(struct device *dev, size_t size, dma_addr_t *dma_handle, gfp_t gfp);
void dma_free_coherent(struct device *dev, size_t size, void *cpu_addr, dma_addr_t dma_handle);
void dma_rmb(void);
void dma_wmb(void);
void mb(void);
#endif
""",
    "asm/cacheflush.h": r"""
#ifndef MOCK_ASM_CACHEFLUSH_H
#define MOCK_ASM_CACHEFLUSH_H
void clflushopt(volatile void *p);
#endif
""",
    "asm/processor.h": r"""
#ifndef MOCK_ASM_PROCESSOR_H
#define MOCK_ASM_PROCESSOR_H
struct cpuinfo_x86 { unsigned short x86_clflush_size; };
extern struct cpuinfo_x86 boot_cpu_data;
#endif
""",
}

HARNESS_C = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <linux/types.h>
#include <linux/device.h>
#include <linux/dma-mapping.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/slab.h>
#ifdef CONFIG_X86
#include <asm/cacheflush.h>
#include <asm/processor.h>
#endif
#include "pci_adapter.h"
#include "dma_adapter.h"
#include "dma_context_storage.h"

struct nv_rs_dma_context;

struct nv_rs_pci {
    struct device dev;
    int refcount;
    bool allow_get;
    bool removed;
    int dma_acquire_rc;
    int dma_acquires;
    int dma_releases;
    int quiesce_rc;
    int quiesce_calls;
    struct nv_rs_dma_context *abandoned_dma;
};

static unsigned int mock_dma_slots = 0;
bool nvdriver_pci_has_retained_claim(struct device *dev) { (void)dev; return false; }
unsigned int nvdriver_pci_release_retained_after_flr(struct device *dev) { (void)dev; return 0; }

bool nvdriver_pci_dma_reserve_slot(void)
{
    if (mock_dma_slots >= 160)
        return false;
    mock_dma_slots++;
    return true;
}

void nvdriver_pci_dma_return_slot(void)
{
    assert(mock_dma_slots > 0);
    mock_dma_slots--;
}

unsigned int nvdriver_pci_dma_reserved_count(void)
{
    return mock_dma_slots;
}

struct module mock_this_module = { .refcount = 1 };
#ifdef CONFIG_X86
struct cpuinfo_x86 boot_cpu_data = { .x86_clflush_size = 64 };
#endif

static bool mock_allow_module_get = true;
static int mock_kzalloc_fail_at = 0;
static int mock_kzalloc_calls = 0;
static int mock_live_kzalloc = 0;

static dma_addr_t mock_dma_queue[16];
static int mock_dma_queue_len = 0;
static int mock_dma_queue_pos = 0;
static dma_addr_t mock_dma_next = 0x200000ULL;
static bool mock_dma_always_bad = false;
static bool mock_dma_fail = false;
static int mock_dma_live = 0;
static int mock_dma_alloc_calls = 0;
static int mock_dma_free_calls = 0;
static bool mock_remove_during_alloc = false;
static struct nv_rs_pci *mock_active_pci = NULL;

static int mock_rmb_calls = 0;
static int mock_wmb_calls = 0;
static int mock_mb_calls = 0;
static int mock_warn_logs = 0;
static int mock_err_logs = 0;
static int mock_info_logs = 0;

#ifdef CONFIG_X86
enum mock_sync_event_kind {
    MOCK_SYNC_MB = 1,
    MOCK_SYNC_WMB = 2,
    MOCK_SYNC_RMB = 3,
    MOCK_SYNC_CLFLUSH = 4,
};

struct mock_sync_event {
    enum mock_sync_event_kind kind;
    unsigned long addr;
};

static struct mock_sync_event mock_flush_trace[64];
#endif
static size_t mock_flush_count = 0;

struct device *get_device(struct device *dev)
{
    if (dev)
        dev->refcount++;
    return dev;
}

void put_device(struct device *dev)
{
    if (dev) {
        assert(dev->refcount > 0);
        dev->refcount--;
    }
}

void mock_dev_log(const struct device *dev, const char *level, const char *fmt, ...)
{
    (void)dev;
    (void)fmt;
    if (strcmp(level, "warn") == 0)
        mock_warn_logs++;
    else if (strcmp(level, "err") == 0)
        mock_err_logs++;
    else if (strcmp(level, "info") == 0)
        mock_info_logs++;
}

bool try_module_get(struct module *m)
{
    if (!mock_allow_module_get)
        return false;
    m->refcount++;
    return true;
}

void module_put(struct module *m)
{
    assert(m->refcount > 0);
    m->refcount--;
}

bool nv_rs_pci_get(struct nv_rs_pci *pci)
{
    if (!pci || !pci->allow_get)
        return false;
    pci->refcount++;
    return true;
}

void nv_rs_pci_put(struct nv_rs_pci *pci)
{
    assert(pci && pci->refcount > 0);
    pci->refcount--;
}

struct device *nv_rs_pci_device(struct nv_rs_pci *pci)
{
    return pci ? &pci->dev : NULL;
}

bool nv_rs_pci_is_removed(struct nv_rs_pci *pci)
{
    return pci ? pci->removed : true;
}

int nv_rs_pci_dma_acquire(struct nv_rs_pci *pci, u32 bits)
{
    (void)bits;
    if (pci->dma_acquire_rc)
        return pci->dma_acquire_rc;
    pci->dma_acquires++;
    return 0;
}

void nv_rs_pci_dma_release(struct nv_rs_pci *pci)
{
    assert(pci->dma_acquires > pci->dma_releases);
    pci->dma_releases++;
}

void nv_rs_pci_abandon_dma_context(struct nv_rs_pci *pci, struct nv_rs_dma_context *ctx,
                                   struct nv_rs_dma_context **next)
{
    *next = pci->abandoned_dma;
    pci->abandoned_dma = ctx;
    nv_rs_pci_dma_release(pci);
}

int nv_rs_pci_quiesce_retained_dma(struct nv_rs_pci *pci)
{
    pci->quiesce_calls++;
    return pci->quiesce_rc;
}

void *kzalloc(size_t size, gfp_t flags)
{
    void *p;
    (void)flags;
    mock_kzalloc_calls++;
    if (mock_kzalloc_fail_at > 0 && mock_kzalloc_calls == mock_kzalloc_fail_at)
        return NULL;
    p = calloc(1, size ? size : 1);
    if (p)
        mock_live_kzalloc++;
    return p;
}

void kfree(const void *ptr)
{
    if (!ptr)
        return;
    assert(mock_live_kzalloc > 0);
    mock_live_kzalloc--;
    free((void *)ptr);
}

void *dma_alloc_coherent(struct device *dev, size_t size, dma_addr_t *dma_handle, gfp_t gfp)
{
    void *p;
    (void)dev;
    (void)gfp;
    mock_dma_alloc_calls++;
    if (mock_dma_fail)
        return NULL;
    p = malloc(size ? size : 1);
    if (!p)
        return NULL;
    /* Fill with non-zero pattern to prove adapter zeroes coherent buffers */
    memset(p, 0x5a, size);
    if (mock_dma_always_bad) {
        *dma_handle = 0xbad00000ULL + ((u64)mock_dma_alloc_calls * 0x1000ULL);
    } else if (mock_dma_queue_pos < mock_dma_queue_len) {
        *dma_handle = mock_dma_queue[mock_dma_queue_pos++];
    } else {
        *dma_handle = mock_dma_next;
        mock_dma_next += (size > 0x10000 ? size : 0x10000);
    }
    mock_dma_live++;
    if (mock_remove_during_alloc && mock_active_pci)
        mock_active_pci->removed = true;
    return p;
}

void dma_free_coherent(struct device *dev, size_t size, void *cpu_addr, dma_addr_t dma_handle)
{
    (void)dev;
    (void)size;
    (void)dma_handle;
    assert(cpu_addr != NULL);
    assert(mock_dma_live > 0);
    mock_dma_live--;
    mock_dma_free_calls++;
    free(cpu_addr);
}

#ifdef CONFIG_X86
static void record_flush_event(enum mock_sync_event_kind kind, unsigned long addr)
{
    assert(mock_flush_count < sizeof(mock_flush_trace) / sizeof(mock_flush_trace[0]));
    mock_flush_trace[mock_flush_count].kind = kind;
    mock_flush_trace[mock_flush_count].addr = addr;
    mock_flush_count++;
}

void clflushopt(volatile void *p) { record_flush_event(MOCK_SYNC_CLFLUSH, (unsigned long)p); }
#endif

void dma_rmb(void)
{
    mock_rmb_calls++;
#ifdef CONFIG_X86
    record_flush_event(MOCK_SYNC_RMB, 0);
#endif
}

void dma_wmb(void)
{
    mock_wmb_calls++;
#ifdef CONFIG_X86
    record_flush_event(MOCK_SYNC_WMB, 0);
#endif
}

void mb(void)
{
    mock_mb_calls++;
#ifdef CONFIG_X86
    record_flush_event(MOCK_SYNC_MB, 0);
#endif
}

#include "dma_adapter.c"

static void init_pci(struct nv_rs_pci *pci, u64 *mask)
{
    *mask = DMA_BIT_MASK(40);
    memset(pci, 0, sizeof(*pci));
    pci->dev.dma_mask = mask;
    pci->dev.coherent_dma_mask = *mask;
    pci->allow_get = true;
    mock_active_pci = pci;
}

static void reset_mocks(void)
{
    mock_allow_module_get = true;
    mock_kzalloc_fail_at = 0;
    mock_kzalloc_calls = 0;
    mock_dma_queue_len = 0;
    mock_dma_queue_pos = 0;
    mock_dma_next = 0x200000ULL;
    mock_dma_always_bad = false;
    mock_dma_fail = false;
    mock_dma_alloc_calls = 0;
    mock_dma_free_calls = 0;
    mock_remove_during_alloc = false;
    mock_rmb_calls = 0;
    mock_wmb_calls = 0;
    mock_mb_calls = 0;
    mock_warn_logs = 0;
    mock_err_logs = 0;
    mock_info_logs = 0;
    mock_flush_count = 0;
}

static void test_context_create_and_platform_dev(void)
{
    struct nv_rs_pci pci;
    u64 mask;
    struct nv_rs_dma_context *ctx = NULL;

    reset_mocks();
    init_pci(&pci, &mask);

    assert(nv_rs_dma_context_create(&pci, 40, NULL) == -EINVAL);
    assert(nv_rs_dma_context_create(NULL, 40, &ctx) == -ENODEV);

    pci.allow_get = false;
    assert(nv_rs_dma_context_create(&pci, 40, &ctx) == -ENODEV);
    pci.allow_get = true;

    pci.dma_acquire_rc = -EPERM;
    assert(nv_rs_dma_context_create(&pci, 40, &ctx) == -EPERM);
    assert(pci.refcount == 0);
    pci.dma_acquire_rc = 0;

    assert(nv_rs_dma_context_create(&pci, 0, &ctx) == -EINVAL);
    assert(nv_rs_dma_context_create(&pci, 65, &ctx) == -EINVAL);
    assert(pci.refcount == 0 && pci.dma_acquires == pci.dma_releases);

    pci.removed = true;
    assert(nv_rs_dma_context_create(&pci, 40, &ctx) == -ENODEV);
    assert(pci.refcount == 0 && pci.dma_acquires == pci.dma_releases);
    pci.removed = false;

    /* Mask exceeding device coherent/dma mask -> -ERANGE */
    assert(nv_rs_dma_context_create(&pci, 48, &ctx) == -ERANGE);
    assert(pci.refcount == 0 && pci.dma_acquires == pci.dma_releases);

    /* kzalloc OOM */
    mock_kzalloc_fail_at = 1;
    assert(nv_rs_dma_context_create(&pci, 40, &ctx) == -ENOMEM);
    assert(ctx == NULL && pci.refcount == 0 && pci.dma_acquires == pci.dma_releases);
    mock_kzalloc_fail_at = 0;

    /* Platform device path (no PCI lease, no quarantine token consumed) */
    assert(nv_rs_dma_context_create_dev(&pci.dev, 40, NULL) == -EINVAL);
    assert(nv_rs_dma_context_create_dev(NULL, 40, &ctx) == -ENODEV);
    unsigned int before_tokens = nv_rs_dma_retained_count();
    assert(nv_rs_dma_context_create_dev(&pci.dev, 40, &ctx) == 0);
    assert(pci.dev.refcount == 1 && nv_rs_dma_retained_count() == before_tokens);
    /* abandon_pci on platform context is a no-op returning 0 */
    assert(nv_rs_dma_context_abandon_pci(ctx) == 0);
    assert(nv_rs_dma_context_close(ctx) == 0);
    assert(pci.dev.refcount == 0 && mock_live_kzalloc == 0);
}

#ifdef CONFIG_X86
static void assert_sync_trace(const void *base, u64 offset, u64 bytes, bool for_device)
{
    unsigned long start = ((unsigned long)base + (unsigned long)offset) & ~63UL;
    unsigned long end = (unsigned long)base + (unsigned long)offset + (unsigned long)bytes;
    size_t idx = 0;

    if (!for_device) {
        assert(idx < mock_flush_count && mock_flush_trace[idx].kind == MOCK_SYNC_RMB);
        idx++;
    }
    assert(idx < mock_flush_count && mock_flush_trace[idx].kind == MOCK_SYNC_MB);
    idx++;
    for (unsigned long p = start; p < end; p += 64UL, idx++) {
        assert(idx < mock_flush_count);
        assert(mock_flush_trace[idx].kind == MOCK_SYNC_CLFLUSH);
        assert(mock_flush_trace[idx].addr == p);
    }
    assert(idx < mock_flush_count && mock_flush_trace[idx].kind == MOCK_SYNC_MB);
    idx++;
    if (for_device) {
        assert(idx < mock_flush_count && mock_flush_trace[idx].kind == MOCK_SYNC_WMB);
        idx++;
    }
    assert(mock_flush_count == idx);
}
#endif

static void test_pri_error_avoidance_and_data_ops(void)
{
    struct nv_rs_pci pci;
    u64 mask;
    struct nv_rs_dma_context *ctx = NULL;
    struct nv_rs_dma_backing b;
    struct nv_rs_dma_mapping m;
    u8 rbuf[32], wbuf[32];
    u32 word = 0;
    void *cpu_ptr = NULL;
    u64 cpu_bytes = 0;

    reset_mocks();
    init_pci(&pci, &mask);
    assert(nv_rs_dma_context_create(&pci, 40, &ctx) == 0);
    assert(nv_rs_dma_retained_count() == 1);

    /* Skip two 0xbadXXXXX addresses, then accept 0x400000 */
    mock_dma_queue[0] = 0xbad01000ULL;
    mock_dma_queue[1] = 0xbadf8000ULL;
    mock_dma_queue[2] = 0x400000ULL;
    mock_dma_queue_len = 3;
    mock_dma_queue_pos = 0;

    assert(nv_rs_dma_allocate(ctx, 4096, 4096, &b) == 0);
    assert(mock_dma_alloc_calls == 3 && mock_dma_free_calls == 2 && mock_dma_live == 1);
    assert(mock_info_logs == 1);
    assert(nv_rs_dma_context_live(ctx) == 1);

    /* Verify newly allocated coherent backing was zeroed despite 0x5a fill */
    memset(rbuf, 0xff, sizeof(rbuf));
    assert(nv_rs_dma_read(ctx, &b, 0, rbuf, sizeof(rbuf)) == 0);
    for (size_t i = 0; i < sizeof(rbuf); i++)
        assert(rbuf[i] == 0);

    /* Write and read back */
    for (size_t i = 0; i < sizeof(wbuf); i++)
        wbuf[i] = (u8)(0x30 + i);
    assert(nv_rs_dma_write(ctx, &b, 16, wbuf, sizeof(wbuf)) == 0);
    assert(nv_rs_dma_read(ctx, &b, 16, rbuf, sizeof(rbuf)) == 0);
    assert(memcmp(rbuf, wbuf, sizeof(wbuf)) == 0);

    /* Out-of-bounds / overflow rejected */
    assert(nv_rs_dma_read(ctx, &b, 4090, rbuf, 16) == -EINVAL);
    assert(nv_rs_dma_write(ctx, &b, ~0ULL - 4, wbuf, 8) == -EINVAL);

    /* Map and test double-map, cpu_ptr, shared words, sync_device/cpu, flush_sysmem */
    assert(nv_rs_dma_map(ctx, &b, &m) == 0);
    assert(m.address == 0x400000ULL && m.bytes == 4096 && m.token == b.token);
    assert(nv_rs_dma_map(ctx, &b, &m) == -EBUSY);
    assert(nv_rs_dma_release(ctx, &b) == -EBUSY);
    assert(nv_rs_dma_context_close(ctx) == -EBUSY);

    assert(nv_rs_dma_cpu_ptr(ctx, &b, &m, &cpu_ptr, &cpu_bytes) == 0);
    assert(cpu_ptr != NULL && cpu_bytes == 4096);

    assert(nv_rs_dma_write_word(ctx, &b, &m, 3, 0x11223344u) == -EINVAL); /* unaligned */
    assert(nv_rs_dma_write_word(ctx, &b, &m, 64, 0xdeadbeefu) == 0);
    assert(nv_rs_dma_read_word(ctx, &b, &m, 64, &word) == 0 && word == 0xdeadbeefu);

    mock_flush_count = 0;
    mock_mb_calls = 0;
    mock_wmb_calls = 0;
    assert(nv_rs_dma_sync_device(ctx, &b, &m, 10, 120) == 0);
    assert(mock_wmb_calls == 1);
#ifdef CONFIG_X86
    assert_sync_trace(cpu_ptr, 10, 120, true);
#endif
    mock_flush_count = 0;
    mock_mb_calls = 0;
    mock_rmb_calls = 0;
    assert(nv_rs_dma_sync_cpu(ctx, &b, &m, 10, 120) == 0);
    assert(mock_rmb_calls == 1);
#ifdef CONFIG_X86
    assert_sync_trace(cpu_ptr, 10, 120, false);
#endif
    assert(nv_rs_dma_sync_cpu(ctx, &b, &m, 0, 0) == -EINVAL);

    int mb_before = mock_mb_calls;
    assert(nv_rs_dma_flush_sysmem(ctx, &b) == 0);
    assert(mock_mb_calls == mb_before + 1);

    /* Unmap and release */
    assert(nv_rs_dma_unmap(ctx, &b, &m) == 0);
    assert(nv_rs_dma_release(ctx, &b) == 0);
    assert(mock_dma_live == 0 && nv_rs_dma_context_live(ctx) == 0);

    /* Exhaustive 0xbadXXXXX refusal frees all held buffers and returns -ENOMEM */
    mock_dma_always_bad = true;
    assert(nv_rs_dma_allocate(ctx, 256 * 1024, 4096, &b) == -ENOMEM);
    assert(mock_dma_live == 0 && mock_err_logs == 1);
    mock_dma_always_bad = false;

    /* Unaligned DMA address -> -ERANGE and frees immediately */
    mock_dma_queue[0] = 0x201000ULL;
    mock_dma_queue_len = 1;
    mock_dma_queue_pos = 0;
    assert(nv_rs_dma_allocate(ctx, 4096, 8192, &b) == -ERANGE);
    assert(mock_dma_live == 0);

    /* Device removed racing during alloc -> -ENODEV and frees immediately */
    mock_remove_during_alloc = true;
    assert(nv_rs_dma_allocate(ctx, 4096, 4096, &b) == -ENODEV);
    assert(mock_dma_live == 0);
    mock_remove_during_alloc = false;
    pci.removed = false;

    assert(nv_rs_dma_context_close(ctx) == 0);
    assert(nv_rs_dma_retained_count() == 0 && pci.refcount == 0 && mock_live_kzalloc == 0);
}

static void test_force_close_and_abandon_retained_lifecycle(void)
{
    struct nv_rs_pci pci, other_pci;
    u64 mask, other_mask;
    struct nv_rs_dma_context *ctx = NULL;
    struct nv_rs_dma_backing b;
    struct nv_rs_dma_mapping m;
    unsigned int freed = 99;

    reset_mocks();
    init_pci(&pci, &mask);
    init_pci(&other_pci, &other_mask);

    /* Force close frees live allocations and returns quarantine token */
    assert(nv_rs_dma_context_create(&pci, 40, &ctx) == 0);
    assert(nv_rs_dma_allocate(ctx, 4096, 4096, &b) == 0);
    assert(nv_rs_dma_map(ctx, &b, &m) == 0);
    assert(nv_rs_dma_context_force_close(ctx, &freed) == 0);
    assert(freed == 1 && mock_dma_live == 0 && nv_rs_dma_retained_count() == 0);
    assert(pci.refcount == 0 && mock_live_kzalloc == 0);

    /* Abandon PCI: quiesce failure fails closed and preserves PCI lease */
    assert(nv_rs_dma_context_create(&pci, 40, &ctx) == 0);
    assert(nv_rs_dma_allocate(ctx, 4096, 4096, &b) == 0);
    assert(nv_rs_dma_map(ctx, &b, &m) == 0);
    pci.quiesce_rc = -EBUSY;
    assert(nv_rs_dma_context_abandon_pci(ctx) == -EBUSY);
    assert(pci.refcount == 1 && pci.dma_acquires == pci.dma_releases + 1);
    assert(!nv_rs_has_retained(&pci.dev));

    /* Quiesce succeeds -> PCI lease released, PCI claim owns ctx */
    pci.quiesce_rc = 0;
    assert(nv_rs_dma_context_abandon_pci(ctx) == 0);
    assert(pci.refcount == 0 && pci.dma_acquires == pci.dma_releases);
    assert(pci.abandoned_dma == ctx);
    assert(nv_rs_dma_retained_count() == 1);

    /* Abandoned context refuses close/force_close/unmap/release/allocate/map */
    assert(nv_rs_dma_context_close(ctx) == -ENODEV);
    assert(nv_rs_dma_context_force_close(ctx, &freed) == -ENODEV);
    assert(nv_rs_dma_unmap(ctx, &b, &m) == -ENODEV);
    assert(nv_rs_dma_release(ctx, &b) == -ENODEV);
    assert(nv_rs_dma_allocate(ctx, 4096, 4096, &b) == -ENODEV);

    /* Reaping abandoned contexts for an unrelated device does nothing */
    assert(nv_rs_dma_context_reap_abandoned(other_pci.abandoned_dma) == 0);
    assert(mock_dma_live == 1);

    /* Reaping abandoned contexts for pci frees slots and returns token */
    assert(nv_rs_dma_context_reap_abandoned(pci.abandoned_dma) == 1);
    pci.abandoned_dma = NULL;
    assert(mock_dma_live == 0 && nv_rs_dma_retained_count() == 0);
    assert(mock_live_kzalloc == 0);

    /* Quarantine token cap (NV_RS_DMA_MAX_ABANDONED = 160) returns -EBUSY */
    mock_dma_slots = NV_RS_DMA_MAX_ABANDONED;
    assert(!nv_rs_dma_retention_available());
    assert(nv_rs_dma_context_create(&pci, 40, &ctx) == -EBUSY);
    assert(pci.refcount == 0 && pci.dma_acquires == pci.dma_releases);
    mock_dma_slots = 0;
    assert(nv_rs_dma_retention_available());
}

int main(void)
{
    test_context_create_and_platform_dev();
    test_pri_error_avoidance_and_data_ops();
    test_force_close_and_abandon_retained_lifecycle();
    printf("PASS dma_adapter host unit tests\n");
    return 0;
}
"""


def _compile_and_run(case: unittest.TestCase, extra_flags: list[str]) -> None:
    with tempfile.TemporaryDirectory(prefix="nv-rs-dma-adapter-") as tmp:
        tmp_path = Path(tmp)
        inc_root = tmp_path / "include"
        for rel, content in MOCK_HEADERS.items():
            path = inc_root / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content, encoding="utf-8")

        harness = tmp_path / "harness.c"
        harness.write_text(HARNESS_C, encoding="utf-8")
        binary = tmp_path / "dma_adapter_test"

        compile_res = subprocess.run(
            [
                "cc",
                "-std=gnu11",
                "-O2",
                "-UNDEBUG",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-Wmissing-prototypes",
                "-Wstrict-prototypes",
                f"-I{inc_root}",
                f"-I{KERNEL_NVIDIA}",
                *extra_flags,
                str(harness),
                "-o",
                str(binary),
            ],
            capture_output=True,
            text=True,
            check=False,
            timeout=60,
        )
        case.assertEqual(
            compile_res.returncode,
            0,
            f"compile failed ({extra_flags}):\nstdout:\n{compile_res.stdout}\nstderr:\n{compile_res.stderr}",
        )

        run_res = subprocess.run(
            [str(binary)],
            capture_output=True,
            text=True,
            check=False,
            timeout=30,
        )
        case.assertEqual(
            run_res.returncode,
            0,
            f"binary failed ({extra_flags}):\nstdout:\n{run_res.stdout}\nstderr:\n{run_res.stderr}",
        )
        case.assertIn("PASS dma_adapter host unit tests", run_res.stdout)


class DmaAdapterHostTests(unittest.TestCase):
    def test_dma_adapter_x86_mode(self) -> None:
        _compile_and_run(self, ["-DCONFIG_X86=1"])

    def test_dma_adapter_non_x86_mode(self) -> None:
        _compile_and_run(self, [])


if __name__ == "__main__":
    unittest.main()
