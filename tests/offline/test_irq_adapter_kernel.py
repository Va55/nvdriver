#!/usr/bin/env python3
"""Host C unit tests for unmodified kernel-open/nvidia/irq_adapter.c in non-fixture kernel mode.

Complements tests/irq-mock/test.c (which compiles with -DNV_RS_IRQ_HOST_FIXTURE and
compiles out atomic accounting, nv_rs_irq_stats_dump, nv_rs_irq_cold_capabilities, and
nv_rs_irq_msix_boot_timeout) by compiling irq_adapter.c against minimal mock Linux
headers without NV_RS_IRQ_HOST_FIXTURE.
"""
from __future__ import annotations

from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests/vm"))
from cc_helper import cc_cmd, run_probe  # noqa: E402

NVIDIA_DIR = ROOT / "kernel-open/nvidia"
IRQ_ADAPTER_C = NVIDIA_DIR / "irq_adapter.c"
SUBPROCESS_TIMEOUT = 60

MOCK_TYPES_H = r"""
#ifndef _MOCK_LINUX_TYPES_H
#define _MOCK_LINUX_TYPES_H
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <errno.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int32_t s32;
typedef int64_t s64;
typedef unsigned int gfp_t;

#define GFP_KERNEL 0u
#define READ_ONCE(var) (var)
#define WRITE_ONCE(var, val) ((var) = (val))
#define smp_load_acquire(p) (*(p))
#define smp_store_release(p, v) (*(p) = (v))

typedef struct {
    int val;
} atomic_t;

static inline void atomic_inc(atomic_t *v) { v->val++; }
static inline int atomic_read(const atomic_t *v) { return v->val; }
#endif
"""

MOCK_PCI_H = r"""
#ifndef _MOCK_LINUX_PCI_H
#define _MOCK_LINUX_PCI_H
#include <linux/types.h>

struct device {
    const char *name;
};

struct pci_dev {
    struct device dev;
    unsigned int msix_cap;
    unsigned int msi_cap;
    unsigned int irq;
    bool msix_enabled;
    bool msi_enabled;
};

#define PCI_IRQ_INTX   (1U << 0)
#define PCI_IRQ_MSI    (1U << 1)
#define PCI_IRQ_MSIX   (1U << 2)
#define PCI_IRQ_LEGACY PCI_IRQ_INTX

static inline struct pci_dev *to_pci_dev(struct device *dev)
{
    return (struct pci_dev *)dev;
}

int pci_alloc_irq_vectors(struct pci_dev *pdev, unsigned int min_vecs,
                          unsigned int max_vecs, unsigned int flags);
void pci_free_irq_vectors(struct pci_dev *pdev);
int pci_irq_vector(struct pci_dev *pdev, unsigned int nr);
int pci_msix_vec_count(struct pci_dev *pdev);
void pci_intx(struct pci_dev *pdev, int enable);
void dev_warn_ratelimited(const struct device *dev, const char *fmt, ...);
void pr_info(const char *fmt, ...);
#endif
"""

MOCK_INTERRUPT_H = r"""
#ifndef _MOCK_LINUX_INTERRUPT_H
#define _MOCK_LINUX_INTERRUPT_H
#include <linux/types.h>

typedef enum {
    IRQ_NONE = 0,
    IRQ_HANDLED = 1,
    IRQ_WAKE_THREAD = 2,
} irqreturn_t;

typedef irqreturn_t (*irq_handler_t)(int, void *);

#define IRQF_SHARED    0x00000080UL
#define IRQF_NO_AUTOEN 0x00040000UL

int request_threaded_irq(unsigned int irq, irq_handler_t handler,
                         irq_handler_t thread_fn, unsigned long irqflags,
                         const char *devname, void *dev_id);
void free_irq(unsigned int irq, void *dev_id);
void enable_irq(unsigned int irq);
void disable_irq(unsigned int irq);
void disable_irq_nosync(unsigned int irq);
bool synchronize_hardirq(unsigned int irq);
void synchronize_irq(unsigned int irq);
#endif
"""

MOCK_SLAB_H = r"""
#ifndef _MOCK_LINUX_SLAB_H
#define _MOCK_LINUX_SLAB_H
#include <linux/types.h>
void *kzalloc(size_t size, gfp_t flags);
void kfree(const void *ptr);
#endif
"""

MOCK_MUTEX_H = r"""
#ifndef _MOCK_LINUX_MUTEX_H
#define _MOCK_LINUX_MUTEX_H
struct mutex {
    int locked;
};
void mutex_init(struct mutex *m);
void mutex_lock(struct mutex *m);
void mutex_unlock(struct mutex *m);
#endif
"""

MOCK_SPINLOCK_H = r"""
#ifndef _MOCK_LINUX_SPINLOCK_H
#define _MOCK_LINUX_SPINLOCK_H
typedef struct {
    int locked;
} spinlock_t;
#define DEFINE_SPINLOCK(x) spinlock_t x = { 0 }
void spin_lock_init(spinlock_t *l);
void mock_spin_lock(spinlock_t *l);
void mock_spin_unlock(spinlock_t *l);
#define spin_lock_irqsave(l, flags) do { (flags) = 0; mock_spin_lock(l); } while (0)
#define spin_unlock_irqrestore(l, flags) do { (void)(flags); mock_spin_unlock(l); } while (0)
#endif
"""

MOCK_MODULE_H = r"""
#ifndef _MOCK_LINUX_MODULE_H
#define _MOCK_LINUX_MODULE_H
#include <linux/types.h>
struct module {
    int refcount;
};
extern struct module mock_this_module;
#define THIS_MODULE (&mock_this_module)
#define EXPORT_SYMBOL(sym)
bool try_module_get(struct module *m);
void module_put(struct module *m);
#endif
"""

MOCK_VERSION_H = "#ifndef _MOCK_LINUX_VERSION_H\n#define _MOCK_LINUX_VERSION_H\n#endif\n"

MOCK_LIST_H = r"""
#ifndef _MOCK_LINUX_LIST_H
#define _MOCK_LINUX_LIST_H
struct list_head {
    struct list_head *next, *prev;
};
#endif
"""

HARNESS_C = r"""
#include <assert.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <linux/interrupt.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/pci.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include "gpu_owner.h"
#include "pci_adapter.h"
#include "irq_adapter.h"

struct nv_rs_pci {
    struct pci_dev pdev;
    int refcount;
    bool removed;
};

/* ---------------- Mock Linux kernel state ---------------- */

struct module mock_this_module = { .refcount = 0 };
static bool mock_try_module_get_ok = true;
static bool mock_is_runtime_kthread = false;

bool try_module_get(struct module *m)
{
    if (!mock_try_module_get_ok)
        return false;
    m->refcount++;
    return true;
}

void module_put(struct module *m)
{
    assert(m->refcount > 0);
    m->refcount--;
}

bool nv_rs_is_runtime_kthread(void)
{
    return mock_is_runtime_kthread;
}

static int mock_live_allocs = 0;

void *kzalloc(size_t size, gfp_t flags)
{
    (void)flags;
    void *p = calloc(1, size);
    if (p)
        mock_live_allocs++;
    return p;
}

void kfree(const void *ptr)
{
    if (!ptr)
        return;
    assert(mock_live_allocs > 0);
    mock_live_allocs--;
    free((void *)ptr);
}

static int mock_mutex_depth = 0;
void mutex_init(struct mutex *m) { m->locked = 0; }
void mutex_lock(struct mutex *m) { assert(!m->locked); m->locked = 1; mock_mutex_depth++; }
void mutex_unlock(struct mutex *m) { assert(m->locked); m->locked = 0; mock_mutex_depth--; }

static int mock_spinlock_depth = 0;
static spinlock_t *mock_held_spinlock = NULL;
void spin_lock_init(spinlock_t *l) { l->locked = 0; }
void mock_spin_lock(spinlock_t *l) {
    assert(!l->locked);
    l->locked = 1;
    mock_spinlock_depth++;
    mock_held_spinlock = l;
}
void mock_spin_unlock(spinlock_t *l) {
    assert(l->locked);
    l->locked = 0;
    mock_spinlock_depth--;
    if (mock_held_spinlock == l)
        mock_held_spinlock = NULL;
}

static bool mock_pci_get_ok = true;
bool nv_rs_pci_get(struct nv_rs_pci *pci)
{
    if (!mock_pci_get_ok || !pci)
        return false;
    pci->refcount++;
    return true;
}
void nv_rs_pci_put(struct nv_rs_pci *pci)
{
    assert(pci && pci->refcount > 0);
    pci->refcount--;
}
bool nv_rs_pci_is_removed(struct nv_rs_pci *pci) { return pci->removed; }
bool nv_rs_pci_is_aer_mmio_blocked(struct nv_rs_pci *pci) { (void)pci; return false; }
struct device *nv_rs_pci_device(struct nv_rs_pci *pci) { return &pci->pdev.dev; }

/* PCI IRQ mock */
static int mock_msix_vec_count_ret = 4;
static int mock_msix_vec_count_calls = 0;
static int mock_alloc_vectors_active = 0;
static unsigned int mock_alloc_mode_allow = PCI_IRQ_MSIX | PCI_IRQ_MSI | PCI_IRQ_INTX;
static unsigned int mock_alloc_attempts[8];
static int mock_alloc_attempt_count = 0;
static int mock_pci_intx_calls = 0;
static int mock_pci_intx_last = -1;

static void reset_alloc_attempts(void)
{
    memset(mock_alloc_attempts, 0, sizeof(mock_alloc_attempts));
    mock_alloc_attempt_count = 0;
}

int pci_msix_vec_count(struct pci_dev *pdev)
{
    (void)pdev;
    mock_msix_vec_count_calls++;
    return mock_msix_vec_count_ret;
}

int pci_alloc_irq_vectors(struct pci_dev *pdev, unsigned int min_vecs,
                          unsigned int max_vecs, unsigned int flags)
{
    if (mock_alloc_attempt_count < (int)(sizeof(mock_alloc_attempts) / sizeof(mock_alloc_attempts[0])))
        mock_alloc_attempts[mock_alloc_attempt_count++] = flags;
    pdev->msix_enabled = false;
    pdev->msi_enabled = false;
    if ((flags & PCI_IRQ_MSIX) && (mock_alloc_mode_allow & PCI_IRQ_MSIX)) {
        pdev->msix_enabled = true;
        mock_alloc_vectors_active = (int)max_vecs;
        return (int)max_vecs;
    }
    if ((flags & PCI_IRQ_MSI) && (mock_alloc_mode_allow & PCI_IRQ_MSI)) {
        pdev->msi_enabled = true;
        mock_alloc_vectors_active = 1;
        return 1;
    }
    if ((flags & PCI_IRQ_INTX) && (mock_alloc_mode_allow & PCI_IRQ_INTX)) {
        mock_alloc_vectors_active = 1;
        return 1;
    }
    (void)min_vecs;
    return -ENOSPC;
}

void pci_free_irq_vectors(struct pci_dev *pdev)
{
    assert(mock_alloc_vectors_active > 0);
    pdev->msix_enabled = false;
    pdev->msi_enabled = false;
    mock_alloc_vectors_active = 0;
}

int pci_irq_vector(struct pci_dev *pdev, unsigned int nr)
{
    (void)pdev;
    return 100 + (int)nr;
}

void pci_intx(struct pci_dev *pdev, int enable)
{
    (void)pdev;
    mock_pci_intx_calls++;
    mock_pci_intx_last = enable;
}

/* Threaded IRQ registration mock */
struct mock_irq_slot {
    bool active;
    unsigned int irq;
    irq_handler_t top;
    irq_handler_t thread;
    unsigned long flags;
    void *cookie;
    int enabled;
    int sync_calls;
    int hard_sync_calls;
};

static struct mock_irq_slot mock_irqs[NV_RS_IRQ_MAX_VECTORS];
static int mock_enable_irq_calls = 0;
static int mock_disable_irq_calls = 0;
static int mock_sync_irq_calls = 0;

static struct mock_irq_slot *find_irq_slot(unsigned int irq)
{
    for (unsigned int i = 0; i < NV_RS_IRQ_MAX_VECTORS; i++) {
        if (mock_irqs[i].active && mock_irqs[i].irq == irq)
            return &mock_irqs[i];
    }
    return NULL;
}

int request_threaded_irq(unsigned int irq, irq_handler_t handler,
                         irq_handler_t thread_fn, unsigned long irqflags,
                         const char *devname, void *dev_id)
{
    assert(devname && strcmp(devname, "nvidia_rs") == 0);
    for (unsigned int i = 0; i < NV_RS_IRQ_MAX_VECTORS; i++) {
        if (!mock_irqs[i].active) {
            mock_irqs[i].active = true;
            mock_irqs[i].irq = irq;
            mock_irqs[i].top = handler;
            mock_irqs[i].thread = thread_fn;
            mock_irqs[i].flags = irqflags;
            mock_irqs[i].cookie = dev_id;
            mock_irqs[i].enabled = (irqflags & IRQF_NO_AUTOEN) ? 0 : 1;
            mock_irqs[i].sync_calls = 0;
            mock_irqs[i].hard_sync_calls = 0;
            return 0;
        }
    }
    return -ENOSPC;
}

void free_irq(unsigned int irq, void *dev_id)
{
    struct mock_irq_slot *s = find_irq_slot(irq);
    assert(s && s->cookie == dev_id);
    if (s->hard_sync_calls)
        assert(s->sync_calls > 0);
    memset(s, 0, sizeof(*s));
}

void enable_irq(unsigned int irq)
{
    struct mock_irq_slot *s = find_irq_slot(irq);
    assert(s);
    s->enabled++;
    mock_enable_irq_calls++;
}

void disable_irq_nosync(unsigned int irq)
{
    struct mock_irq_slot *s = find_irq_slot(irq);
    assert(s);
    assert(s->enabled > 0);
    s->enabled--;
}

void disable_irq(unsigned int irq)
{
    disable_irq_nosync(irq);
    mock_disable_irq_calls++;
}

bool synchronize_hardirq(unsigned int irq)
{
    struct mock_irq_slot *s = find_irq_slot(irq);
    assert(s);
    s->hard_sync_calls++;
    return true;
}

void synchronize_irq(unsigned int irq)
{
    struct mock_irq_slot *s = find_irq_slot(irq);
    assert(s);
    s->sync_calls++;
    mock_sync_irq_calls++;
}

/* Logging capture */
static char mock_log_buf[4096];
static size_t mock_log_len = 0;
static int mock_dev_warn_calls = 0;
static char mock_last_warn[256];

static void reset_logs(void)
{
    mock_log_len = 0;
    mock_log_buf[0] = '\0';
}

void pr_info(const char *fmt, ...)
{
    va_list ap;
    va_start(ap, fmt);
    int n = vsnprintf(mock_log_buf + mock_log_len, sizeof(mock_log_buf) - mock_log_len, fmt, ap);
    va_end(ap);
    if (n > 0) {
        size_t avail = sizeof(mock_log_buf) - mock_log_len - 1;
        mock_log_len += (size_t)n < avail ? (size_t)n : avail;
    }
}

void dev_warn_ratelimited(const struct device *dev, const char *fmt, ...)
{
    assert(dev != NULL);
    mock_dev_warn_calls++;
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(mock_last_warn, sizeof(mock_last_warn), fmt, ap);
    va_end(ap);
}

/* HAL callback fixtures */
struct hal_ctx {
    int mask_calls;
    int unmask_calls;
    int custom_unmask_calls;
    int custom_unmask_lock_depth;
    spinlock_t *custom_unmask_lock;
    spinlock_t *top_lock;
    int top_calls;
    int thread_calls;
    int mask_ret;
    int unmask_ret;
    unsigned int top_ret;
    unsigned int last_top_vec;
    unsigned int last_thread_vec;
};

static void assert_no_active_irqs(void)
{
    for (unsigned int i = 0; i < NV_RS_IRQ_MAX_VECTORS; i++)
        assert(!mock_irqs[i].active);
}

static int hal_mask(void *c)
{
    struct hal_ctx *h = c;
    h->mask_calls++;
    return h->mask_ret;
}

static int hal_unmask(void *c)
{
    struct hal_ctx *h = c;
    h->unmask_calls++;
    return h->unmask_ret;
}

static int hal_custom_unmask(void *c)
{
    struct hal_ctx *h = c;
    h->custom_unmask_calls++;
    h->custom_unmask_lock_depth = mock_spinlock_depth;
    h->custom_unmask_lock = mock_held_spinlock;
    return h->unmask_ret;
}

static unsigned int hal_top(void *c, unsigned int vec)
{
    struct hal_ctx *h = c;
    assert(mock_spinlock_depth == 1 && mock_held_spinlock != NULL);
    h->top_lock = mock_held_spinlock;
    h->top_calls++;
    h->last_top_vec = vec;
    return h->top_ret;
}

static void hal_thread(void *c, unsigned int vec)
{
    struct hal_ctx *h = c;
    assert(mock_spinlock_depth == 0);
    h->thread_calls++;
    h->last_thread_vec = vec;
}

static int mock_retire_calls = 0;
static const void *mock_retire_expected_owner = NULL;
static bool mock_retire_owner_matched = false;
static void mock_retire_cb(void *owner)
{
    mock_retire_calls++;
    mock_retire_owner_matched = (owner == mock_retire_expected_owner);
}

/* ---------------- Test cases ---------------- */

static void test_cold_capabilities_and_boot_timeout(void)
{
    struct nv_rs_pci pci = {
        .pdev = { .dev = { .name = "0000:01:00.0" }, .msix_cap = 0x90, .msi_cap = 0x68, .irq = 17 },
        .refcount = 1,
        .removed = false,
    };
    unsigned int msix = 99;
    bool msi = false, legacy = false;

    /* NULL argument guards */
    assert(nv_rs_irq_cold_capabilities(NULL, true, &msix, &msi, &legacy) == -EINVAL);
    assert(nv_rs_irq_cold_capabilities(&pci, true, NULL, &msi, &legacy) == -EINVAL);
    assert(nv_rs_irq_cold_capabilities(&pci, true, &msix, NULL, &legacy) == -EINVAL);
    assert(nv_rs_irq_cold_capabilities(&pci, true, &msix, &msi, NULL) == -EINVAL);

    /* Removed PCI device -> -ENODEV */
    pci.removed = true;
    assert(nv_rs_irq_cold_capabilities(&pci, true, &msix, &msi, &legacy) == -ENODEV);
    pci.removed = false;

    /* query_msix=false skips pci_msix_vec_count even when msix_cap != 0 */
    mock_msix_vec_count_calls = 0;
    assert(nv_rs_irq_cold_capabilities(&pci, false, &msix, &msi, &legacy) == 0);
    assert(mock_msix_vec_count_calls == 0 && msix == 0 && msi && legacy);

    /* Negative pci_msix_vec_count propagates distinct error (-EIO) */
    mock_msix_vec_count_ret = -EIO;
    assert(nv_rs_irq_cold_capabilities(&pci, true, &msix, &msi, &legacy) == -EIO);
    assert(mock_msix_vec_count_calls == 1);

    /* Positive capabilities reported accurately */
    mock_msix_vec_count_ret = 4;
    assert(nv_rs_irq_cold_capabilities(&pci, true, &msix, &msi, &legacy) == 0);
    assert(msix == 4 && msi && legacy);

    /* Absent capabilities */
    pci.pdev.msix_cap = 0;
    pci.pdev.msi_cap = 0;
    pci.pdev.irq = 0;
    assert(nv_rs_irq_cold_capabilities(&pci, true, &msix, &msi, &legacy) == 0);
    assert(msix == 0 && !msi && !legacy);

    /* Boot timeout helper: NULL safe, logs progress byte when non-NULL */
    mock_dev_warn_calls = 0;
    nv_rs_irq_msix_boot_timeout(NULL, 0xab);
    assert(mock_dev_warn_calls == 0);
    nv_rs_irq_msix_boot_timeout(&pci, 0xab);
    assert(mock_dev_warn_calls == 1 && strstr(mock_last_warn, "0xab") != NULL);
}

static void test_accounting_arm_with_and_stats_dump(void)
{
    struct nv_rs_pci pci = {
        .pdev = { .dev = { .name = "0000:02:00.0" }, .msix_cap = 0x90, .msi_cap = 0x68, .irq = 19 },
        .refcount = 1,
        .removed = false,
    };
    struct hal_ctx h = { 0 };
    const struct nv_rs_irq_ops ops = {
        .mask = hal_mask, .unmask = hal_unmask, .top = hal_top, .thread = hal_thread,
    };
    struct nv_rs_irq *owner = NULL;

    mock_alloc_mode_allow = PCI_IRQ_MSIX;
    mock_is_runtime_kthread = false;
    assert(nv_rs_irq_register_cold_pci(&pci, 1, 2, true, true, &owner) == 0);
    assert(owner != NULL && nv_rs_irq_vectors(owner) == 2 && nv_rs_irq_mode(owner) == NV_RS_IRQ_MSIX);
    assert(mock_this_module.refcount == 1 && pci.refcount == 2);

    /* Unbound owner refuses arming until bound; duplicate bind returns -EBUSY */
    assert(nv_rs_irq_arm(owner) == -EOPNOTSUPP);
    assert(nv_rs_irq_bind(owner, &ops, &h) == 0 && h.mask_calls == 1);
    assert(nv_rs_irq_bind(owner, &ops, &h) == -EBUSY);

    /* Firing top half before arming drops interrupt without calling ops.top */
    struct mock_irq_slot *s0 = find_irq_slot(100);
    struct mock_irq_slot *s1 = find_irq_slot(101);
    assert(s0 && s1 && (s0->flags & IRQF_NO_AUTOEN) && s0->enabled == 0);
    assert(s0->top(100, s0->cookie) == IRQ_NONE);
    assert(h.top_calls == 0);

    /* arm_with matching bound == ops.unmask runs custom unmask under top_lock */
    mock_enable_irq_calls = 0;
    assert(nv_rs_irq_arm_with(owner, hal_unmask, hal_custom_unmask) == 0);
    assert(mock_enable_irq_calls == 2 && s0->enabled == 1 && s1->enabled == 1);
    assert(h.custom_unmask_calls == 1 && h.custom_unmask_lock_depth == 1 && h.unmask_calls == 0);
    assert(nv_rs_irq_arm(owner) == -EBUSY);

    /* Dispatch all three top-half outcomes + thread handler */
    h.top_ret = NV_RS_IRQ_HANDLED;
    assert(s0->top(100, s0->cookie) == IRQ_HANDLED);
    assert(h.custom_unmask_lock != NULL && h.custom_unmask_lock == h.top_lock);
    h.top_ret = NV_RS_IRQ_WAKE_THREAD;
    assert(s0->top(100, s0->cookie) == IRQ_WAKE_THREAD);
    assert(s0->thread(100, s0->cookie) == IRQ_HANDLED);
    assert(h.thread_calls == 1 && h.last_thread_vec == 0);
    h.top_ret = NV_RS_IRQ_NONE;
    assert(s0->top(100, s0->cookie) == IRQ_NONE);
    h.top_ret = NV_RS_IRQ_HANDLED;
    assert(s1->top(101, s1->cookie) == IRQ_HANDLED && h.last_top_vec == 1);

    /* Removed PCI short-circuits both top and thread handlers */
    pci.removed = true;
    assert(s0->top(100, s0->cookie) == IRQ_NONE);
    assert(s0->thread(100, s0->cookie) == IRQ_NONE);
    assert(h.top_calls == 4 && h.thread_calls == 1);
    pci.removed = false;

    /* Dump stats and assert exact per-vector, totals, and armed lines */
    reset_logs();
    nv_rs_irq_stats_dump();
    assert(strstr(mock_log_buf, "irq vector 0 calls=5 handled=2 none=3 thread=2\n") != NULL);
    assert(strstr(mock_log_buf, "irq vector 1 calls=1 handled=1 none=0 thread=0\n") != NULL);
    assert(strstr(mock_log_buf, "irq vector 2 ") == NULL);
    assert(strstr(mock_log_buf, "irq totals calls=6 handled=3 none=3 thread=2\n") != NULL);
    assert(strstr(mock_log_buf, "irq armed vectors=2 mode=1 (msix=1 msi=2 intx=4)\n") != NULL);

    /* Close with retire callback */
    mock_retire_calls = 0;
    mock_retire_expected_owner = owner;
    mock_retire_owner_matched = false;
    assert(nv_rs_irq_close_notify(owner, mock_retire_cb) == 0);
    assert(mock_retire_calls == 1 && mock_retire_owner_matched);
    assert(mock_alloc_vectors_active == 0 && mock_live_allocs == 0);
    assert(mock_this_module.refcount == 0 && pci.refcount == 1);
}

static void test_lost_irq_sync_before_close(void)
{
    struct nv_rs_pci pci = { .pdev = { .msix_cap = 0x90 }, .refcount = 1 };
    struct hal_ctx h = { 0 };
    const struct nv_rs_irq_ops ops = {
        .mask = hal_mask, .unmask = hal_unmask, .top = hal_top, .thread = hal_thread,
    };
    struct nv_rs_irq *owner = NULL;

    mock_alloc_mode_allow = PCI_IRQ_MSIX;
    assert(nv_rs_irq_register_cold_pci(&pci, 1, 2, true, true, &owner) == 0);
    assert(nv_rs_irq_bind(owner, &ops, &h) == 0);
    assert(nv_rs_irq_arm(owner) == 0);
    int full_syncs = mock_sync_irq_calls;
    int disables = mock_disable_irq_calls;

    /* Only the hardirq path is drained here. The later close joins the threads. */
    assert(nv_rs_irq_quiesce_hardirq_lost(owner) == 0);
    for (unsigned int irq = 100; irq <= 101; irq++) {
        struct mock_irq_slot *s = find_irq_slot(irq);
        assert(s && s->enabled == 0 && s->hard_sync_calls == 1);
        assert(s->sync_calls == 0);
    }
    assert(mock_sync_irq_calls == full_syncs && mock_disable_irq_calls == disables);
    assert(nv_rs_irq_close_lost(owner) == 0);
    assert(mock_sync_irq_calls >= full_syncs + 2 && mock_disable_irq_calls == disables);
    assert_no_active_irqs();
    assert(pci.refcount == 1);
}

static void test_arm_rollback_and_forced_unload_teardown(void)
{
    struct nv_rs_pci pci = {
        .pdev = { .dev = { .name = "0000:03:00.0" }, .msix_cap = 0x90, .msi_cap = 0x68, .irq = 21 },
        .refcount = 1,
        .removed = false,
    };
    struct hal_ctx h = { 0 };
    const struct nv_rs_irq_ops ops = {
        .mask = hal_mask, .unmask = hal_unmask, .top = hal_top, .thread = hal_thread,
    };
    struct nv_rs_irq *owner = NULL;

    /* 1. Runtime kthread prepare (unpinned) + arm failure rollback (mask ok vs mask fail). */
    mock_is_runtime_kthread = true;
    mock_alloc_mode_allow = PCI_IRQ_MSIX;
    assert(nv_rs_irq_prepare(&pci, NV_RS_IRQ_MSIX, 2, &ops, &h, &owner) == 0);
    assert(mock_this_module.refcount == 0);
    struct mock_irq_slot *s0 = find_irq_slot(100);
    struct mock_irq_slot *s1 = find_irq_slot(101);
    assert(s0 && s1);

    h.unmask_ret = -EIO;
    h.mask_ret = 0;
    mock_disable_irq_calls = 0;
    assert(nv_rs_irq_arm(owner) == -EIO);
    assert(mock_disable_irq_calls == 2 && s0->enabled == 0 && s1->enabled == 0); /* rolled back cleanly */

    h.unmask_ret = -EIO;
    h.mask_ret = -EBUSY;
    mock_disable_irq_calls = 0;
    assert(nv_rs_irq_arm(owner) == -EBUSY);
    assert(mock_disable_irq_calls == 2 && s0->enabled == 0 && s1->enabled == 0); /* fail-closed disarm while latching mask_required */

    /* 2. Failed quiesce on unpinned owner acquires module pin when try_module_get succeeds. */
    mock_try_module_get_ok = true;
    assert(nv_rs_irq_close(owner) == -EBUSY);
    assert(mock_this_module.refcount == 1);

    /* Close lost bypasses hardware mask and frees cleanly. */
    assert(nv_rs_irq_close_lost(owner) == 0);
    assert(mock_this_module.refcount == 0 && mock_live_allocs == 0 && pci.refcount == 1);

    /* 3. Forced unload teardown for MSI-X (unpinned + mask fails + try_module_get fails):
     *    disables MSI-X lines via disable_irq, never calls pci_intx, invokes retire. */
    h.mask_ret = 0;
    h.unmask_ret = 0;
    assert(nv_rs_irq_prepare(&pci, NV_RS_IRQ_MSIX, 2, &ops, &h, &owner) == 0);
    assert(nv_rs_irq_arm(owner) == 0);
    h.mask_ret = -EIO;
    mock_try_module_get_ok = false;
    mock_disable_irq_calls = 0;
    mock_pci_intx_calls = 0;
    mock_retire_calls = 0;
    assert(nv_rs_irq_close_notify(owner, mock_retire_cb) == 0);
    assert(mock_disable_irq_calls == 2 && mock_pci_intx_calls == 0 && mock_retire_calls == 1);
    assert(mock_live_allocs == 0 && mock_alloc_vectors_active == 0 && pci.refcount == 1);

    /* 4. Forced unload teardown for shared INTx (unpinned + mask fails + try_module_get fails):
     *    calls pci_intx(pdev, 0), NEVER calls disable_irq on shared line, invokes retire. */
    mock_alloc_mode_allow = PCI_IRQ_INTX;
    h.mask_ret = 0;
    assert(nv_rs_irq_prepare_cold_pci(&pci, 0, 0, false, true, &ops, &h, &owner) == 0);
    assert(nv_rs_irq_mode(owner) == NV_RS_IRQ_INTX && nv_rs_irq_vectors(owner) == 1);
    assert(nv_rs_irq_arm(owner) == 0);
    h.mask_ret = -EIO;
    mock_try_module_get_ok = false;
    mock_disable_irq_calls = 0;
    mock_pci_intx_calls = 0;
    mock_pci_intx_last = -1;
    mock_retire_calls = 0;
    assert(nv_rs_irq_close_notify(owner, mock_retire_cb) == 0);
    assert(mock_pci_intx_calls == 1 && mock_pci_intx_last == 0 && mock_disable_irq_calls == 0);
    assert(mock_retire_calls == 1 && mock_live_allocs == 0 && pci.refcount == 1);

    /* 5. Cold PCI fallback order: exact MSI-X (clamped to NV_RS_IRQ_MAX_VECTORS) -> single MSI -> INTx,
     *    and -EIO when neither MSI/MSI-X nor legacy INTx is permitted. */
    h.mask_ret = 0;
    mock_try_module_get_ok = true;
    assert(nv_rs_irq_prepare_cold_pci(&pci, 0, 0, false, false, &ops, &h, &owner) == -EIO);
    assert(owner == NULL);

    /* All three modes allowed -> MSI-X tried first and selected immediately. */
    reset_alloc_attempts();
    mock_alloc_mode_allow = PCI_IRQ_MSIX | PCI_IRQ_MSI | PCI_IRQ_INTX;
    assert(nv_rs_irq_prepare_cold_pci(&pci, 1, NV_RS_IRQ_MAX_VECTORS + 4, true, true, &ops, &h, &owner) == 0);
    assert(mock_alloc_attempt_count == 1 && mock_alloc_attempts[0] == PCI_IRQ_MSIX);
    assert(nv_rs_irq_mode(owner) == NV_RS_IRQ_MSIX && nv_rs_irq_vectors(owner) == NV_RS_IRQ_MAX_VECTORS);
    assert(nv_rs_irq_close(owner) == 0);
    assert_no_active_irqs();

    /* MSI + INTx allowed (MSI-X fails) -> tries MSI-X first, then falls back to MSI (never INTx). */
    reset_alloc_attempts();
    mock_alloc_mode_allow = PCI_IRQ_MSI | PCI_IRQ_INTX;
    assert(nv_rs_irq_prepare_cold_pci(&pci, 1, 2, true, true, &ops, &h, &owner) == 0);
    assert(mock_alloc_attempt_count == 2 &&
           mock_alloc_attempts[0] == PCI_IRQ_MSIX &&
           mock_alloc_attempts[1] == PCI_IRQ_MSI);
    assert(nv_rs_irq_mode(owner) == NV_RS_IRQ_MSI && nv_rs_irq_vectors(owner) == 1);
    assert(nv_rs_irq_close(owner) == 0);
    assert_no_active_irqs();

    /* Only INTx allowed -> tries MSI-X, then MSI, then falls back to INTx. */
    reset_alloc_attempts();
    mock_alloc_mode_allow = PCI_IRQ_INTX;
    assert(nv_rs_irq_prepare_cold_pci(&pci, 1, 2, true, true, &ops, &h, &owner) == 0);
    assert(mock_alloc_attempt_count == 3 &&
           mock_alloc_attempts[0] == PCI_IRQ_MSIX &&
           mock_alloc_attempts[1] == PCI_IRQ_MSI &&
           mock_alloc_attempts[2] == PCI_IRQ_INTX);
    assert(nv_rs_irq_mode(owner) == NV_RS_IRQ_INTX && nv_rs_irq_vectors(owner) == 1);
    assert(nv_rs_irq_close(owner) == 0);
    assert_no_active_irqs();

    mock_try_module_get_ok = true;
    mock_is_runtime_kthread = false;
}

int main(void)
{
    test_cold_capabilities_and_boot_timeout();
    test_accounting_arm_with_and_stats_dump();
    test_lost_irq_sync_before_close();
    test_arm_rollback_and_forced_unload_teardown();
    assert_no_active_irqs();
    assert(mock_live_allocs == 0);
    assert(mock_alloc_vectors_active == 0);
    assert(mock_this_module.refcount == 0);
    assert(mock_mutex_depth == 0);
    assert(mock_spinlock_depth == 0);
    assert(mock_held_spinlock == NULL);
    puts("OK");
    return 0;
}
"""


def _write_mock_headers(inc_dir: Path) -> None:
    linux_dir = inc_dir / "linux"
    linux_dir.mkdir(parents=True)
    for name, content in (
        ("linux/types.h", MOCK_TYPES_H),
        ("linux/pci.h", MOCK_PCI_H),
        ("linux/interrupt.h", MOCK_INTERRUPT_H),
        ("linux/slab.h", MOCK_SLAB_H),
        ("linux/mutex.h", MOCK_MUTEX_H),
        ("linux/spinlock.h", MOCK_SPINLOCK_H),
        ("linux/module.h", MOCK_MODULE_H),
        ("linux/version.h", MOCK_VERSION_H),
        ("linux/list.h", MOCK_LIST_H),
    ):
        (inc_dir / name).write_text(content, encoding="utf-8")


class IrqAdapterKernelHostTests(unittest.TestCase):
    def test_irq_adapter_kernel_mode_paths(self) -> None:
        compiler = cc_cmd()
        if not shutil.which(compiler[0]):
            self.skipTest(f"requires {compiler[0]}")
        with tempfile.TemporaryDirectory() as tmp:
            td = Path(tmp)
            inc_dir = td / "include"
            _write_mock_headers(inc_dir)
            harness = td / "harness.c"
            harness.write_text(HARNESS_C, encoding="utf-8")
            binary = td / "irq_adapter_kernel_test"
            cmd = [
                *compiler,
                "-std=gnu11",
                "-O2",
                "-UNDEBUG",
                "-Wall",
                "-Wextra",
                "-Wshadow",
                "-Werror",
                "-Wmissing-prototypes",
                "-Wstrict-prototypes",
                "-I",
                str(inc_dir),
                "-I",
                str(NVIDIA_DIR),
                str(IRQ_ADAPTER_C),
                str(harness),
                "-o",
                str(binary),
            ]
            subprocess.run(cmd, check=True, timeout=SUBPROCESS_TIMEOUT)
            res = run_probe(
                binary,
                "irq_adapter_kernel",
                timeout=SUBPROCESS_TIMEOUT,
                capture_output=True,
                text=True,
            )
            self.assertEqual(res.stdout.strip(), "OK")


if __name__ == "__main__":
    unittest.main()
