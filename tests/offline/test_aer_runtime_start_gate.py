"""Offline C-compile unit test for the AER recovery gate in nv_rs_gpu_owner_runtime_start()."""

from __future__ import annotations

import subprocess
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests/kernel-module-gate"))
from c_fixture import CSource, compiled_c_harness

FIXTURE = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef uint32_t u32;
typedef uint64_t u64;
typedef int atomic_t;

struct nv_rs_pci {
    int dummy;
    bool aer_recovering;
};

struct task_struct {
    int refs;
};

struct completion {
    bool done;
};

struct wait_queue_head {
    int dummy;
};

typedef struct wait_queue_head wait_queue_head_t;

struct mutex {
    bool locked;
};

struct nv_rs_gpu_owner {
    struct nv_rs_pci *pci;
    void *gpu;
    struct mutex runtime_lock;
    struct completion runtime_ready;
    struct completion runtime_stop;
    struct completion runtime_stopped;
    struct completion runtime_gr_reset_done;
    struct completion runtime_hshub_done;
    wait_queue_head_t runtime_wq;
    wait_queue_head_t runtime_bar1_restore_wq;
    atomic_t runtime_bar1_restoring;
    atomic_t runtime_starting;
    enum nv_rs_worker_state worker_state;
    struct task_struct *runtime_task;
    bool runtime_started;
    bool runtime_parked;
    bool runtime_short_wait;
    bool runtime_idle_poll;
    bool runtime_stop_req;
    bool runtime_stopping;
    bool aer_recovering;
    bool aer_quarantine_queued;
    atomic_t runtime_gr_reset_state;
    int runtime_gr_reset_rc;
    int runtime_error;
};

#define NV_RS_MAX_RUNTIME_OWNERS 8
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define smp_load_acquire(p) (*(p))
#define smp_store_release(p, v) (*(p) = (v))
#define smp_mb__after_atomic() do {} while (0)
#define atomic_inc(p) (++(*(p)))
#define atomic_dec(p) (--(*(p)))
#define atomic_dec_and_test(p) (--(*(p)) == 0)
#define atomic_read(p) (*(p))
#define atomic_set(p, v) (*(p) = (v))
#define wait_event(wq, cond) do { \
    (void)(wq); \
    wait_restore_calls++; \
    if (clear_restoring_on_wait && aer_hook_owner) \
        aer_hook_owner->runtime_bar1_restoring = 0; \
    assert(cond); \
} while (0)
#define wake_up_all(wq) do { (void)(wq); wake_restore_calls++; } while (0)
#define IS_ERR(p) ((p) == NULL)
#define PTR_ERR(p) (-ENOMEM)

static bool runtime_engines = true;
static struct mutex runtime_owner_lock;
static struct nv_rs_gpu_owner *nv_rs_runtime_owners[NV_RS_MAX_RUNTIME_OWNERS];
static struct task_struct *nv_rs_runtime_tasks[NV_RS_MAX_RUNTIME_OWNERS];
static struct task_struct fake_task;

static int pci_get_calls;
static int pci_put_calls;
static int power_get_calls;
static int power_put_calls;
static int kthread_create_calls;
static bool kthread_create_fails;
static int restore_calls;
static int wait_restore_calls;
static int wake_restore_calls;
static bool clear_restoring_on_wait;
static int userd_ready_pm_gen_calls;
static u64 test_pm_bar1_gen;
static bool bump_pm_gen_on_verify;
static u32 test_gpu_id;
static u64 test_runtime_bar1_seq;
static u32 restore_last_gpu_id;
static u64 restore_last_seq;
static bool restore_saw_lock_held;
static bool restore_saw_started;
static bool set_aer_on_power_get;
static bool set_aer_on_runtime_lock;
static bool set_aer_on_runtime_ready;
static bool pm_lost_latched;
static bool set_aer_on_pm_lost_verify;
static struct nv_rs_gpu_owner *aer_hook_owner;

static void nv_rs_pci_set_aer_recovering(struct nv_rs_pci *p, bool recovering)
{
    if (p)
        p->aer_recovering = recovering;
}
static bool nv_rs_pci_is_aer_recovering(struct nv_rs_pci *p)
{
    return p ? p->aer_recovering : false;
}
static void nv_rs_gpu_owner_set_aer_recovering(struct nv_rs_gpu_owner *owner, bool recovering);
struct device;
static struct device *nv_rs_pci_device(struct nv_rs_pci *p) { (void)p; return NULL; }
static void nv_rs_hwmon_worker_stop(struct device *dev) { (void)dev; }

static void mutex_lock(struct mutex *m)
{
    assert(!m->locked);
    if (set_aer_on_runtime_lock && aer_hook_owner && m == &aer_hook_owner->runtime_lock) {
        set_aer_on_runtime_lock = false;
        nv_rs_gpu_owner_set_aer_recovering(aer_hook_owner, true);
    }
    m->locked = true;
}

static void mutex_unlock(struct mutex *m)
{
    assert(m->locked);
    m->locked = false;
}

static void init_completion(struct completion *c) { c->done = false; }
static void reinit_completion(struct completion *c) { c->done = false; }
static void init_waitqueue_head(wait_queue_head_t *q) { q->dummy = 0; }

static struct nv_rs_pci *nv_rs_gpu_owner_pci_get(struct nv_rs_gpu_owner *owner)
{
    pci_get_calls++;
    return owner->pci;
}

static void nv_rs_pci_put(struct nv_rs_pci *pci)
{
    assert(pci != NULL);
    pci_put_calls++;
}

static u32 nv_rs_pci_gpu_id(struct nv_rs_pci *pci) { (void)pci; return test_gpu_id; }
static bool nv_rs_rmapi_pm_lost_latched(u32 gpu_id)
{
    (void)gpu_id;
    return pm_lost_latched;
}
static bool nv_rs_gpu_owner_pm_lost_verified(struct nv_rs_gpu_owner *owner, u32 gpu_id)
{
    (void)gpu_id;
    if (set_aer_on_pm_lost_verify) {
        set_aer_on_pm_lost_verify = false;
        nv_rs_gpu_owner_set_aer_recovering(owner, true);
        return true;
    }
    if (bump_pm_gen_on_verify) {
        bump_pm_gen_on_verify = false;
        test_pm_bar1_gen++;
        return true;
    }
    return false;
}
static int nv_rs_gpu_owner_runtime_stop_locked(struct nv_rs_gpu_owner *owner,
                                               unsigned int timeout_ms, bool wait_forever,
                                               unsigned long deadline, bool *out_retired)
{
    (void)owner;
    (void)timeout_ms;
    (void)wait_forever;
    (void)deadline;
    if (out_retired)
        *out_retired = true;
    return 0;
}
static u64 nv_rs_rmapi_pm_bar1_gen(u32 gpu_id)
{
    (void)gpu_id;
    return test_pm_bar1_gen;
}
static bool nv_rs_rmapi_runtime_userd_ready_pm_gen(u32 gpu_id, u64 expected_pm_gen)
{
    (void)gpu_id;
    userd_ready_pm_gen_calls++;
    return expected_pm_gen == test_pm_bar1_gen;
}
static u64 nv_rs_rmapi_runtime_bar1_seq(u32 gpu_id)
{
    (void)gpu_id;
    return test_runtime_bar1_seq;
}
static void nv_rs_rmapi_restore_runtime_bar1_seq(u32 gpu_id, u64 seq)
{
    restore_calls++;
    restore_last_gpu_id = gpu_id;
    restore_last_seq = seq;
    if (aer_hook_owner) {
        restore_saw_lock_held = aer_hook_owner->runtime_lock.locked;
        restore_saw_started = aer_hook_owner->runtime_started;
    }
}

static int nv_rs_pci_power_get(struct nv_rs_pci *pci)
{
    assert(pci != NULL);
    power_get_calls++;
    if (set_aer_on_power_get) {
        set_aer_on_power_get = false;
        nv_rs_gpu_owner_set_aer_recovering(aer_hook_owner, true);
    }
    return 0;
}

static void nv_rs_pci_power_put(struct nv_rs_pci *pci)
{
    assert(pci != NULL);
    power_put_calls++;
}

static bool nv_rs_pci_is_suspended(struct nv_rs_pci *pci) { (void)pci; return false; }
static bool nv_rs_pci_is_pm_resume_caller(struct nv_rs_pci *pci) { (void)pci; return false; }
static bool nv_rs_pci_is_pm_resuming_current(struct nv_rs_pci *pci) { (void)pci; return false; }
static void nv_rs_pci_pm_resume_set_rt_task(struct nv_rs_pci *pci, struct task_struct *t)
{
    (void)pci;
    (void)t;
}
static bool nv_rs_gpu_pm_is_suspended(void *gpu) { (void)gpu; return false; }
static bool nv_rs_gpu_pm_is_runtime_suspended(void *gpu) { (void)gpu; return false; }
static bool nv_rs_gpu_owner_runtime_reclaim_locked(struct nv_rs_gpu_owner *owner)
{
    assert(owner->runtime_lock.locked);
    return true;
}

static int runtime_kthread_fn(void *data) { (void)data; return 0; }

static struct task_struct *kthread_create(int (*fn)(void *), void *data, const char *fmt, int slot)
{
    (void)fn;
    (void)data;
    (void)fmt;
    (void)slot;
    kthread_create_calls++;
    if (kthread_create_fails)
        return NULL;
    fake_task.refs = 1;
    return &fake_task;
}

static void wake_up_process(struct task_struct *t) { (void)t; }
static void wait_for_completion(struct completion *c)
{
    if (set_aer_on_runtime_ready && aer_hook_owner && c == &aer_hook_owner->runtime_ready) {
        set_aer_on_runtime_ready = false;
        nv_rs_gpu_owner_set_aer_recovering(aer_hook_owner, true);
    }
    c->done = true;
}
static int kthread_stop(struct task_struct *t) { (void)t; return 0; }
"""

CHECKS = r"""
static struct nv_rs_pci pci;

static void reset_counters(void)
{
    pci = (struct nv_rs_pci){ 0 };
    pci_get_calls = 0;
    pci_put_calls = 0;
    power_get_calls = 0;
    power_put_calls = 0;
    kthread_create_calls = 0;
    kthread_create_fails = false;
    restore_calls = 0;
    userd_ready_pm_gen_calls = 0;
    test_pm_bar1_gen = 5u;
    bump_pm_gen_on_verify = false;
    test_gpu_id = 0;
    test_runtime_bar1_seq = 0;
    restore_last_gpu_id = 0;
    restore_last_seq = 0;
    restore_saw_lock_held = true;
    restore_saw_started = false;
    set_aer_on_power_get = false;
    set_aer_on_runtime_lock = false;
    set_aer_on_runtime_ready = false;
    aer_hook_owner = NULL;
    for (int i = 0; i < NV_RS_MAX_RUNTIME_OWNERS; i++) {
        nv_rs_runtime_owners[i] = NULL;
        nv_rs_runtime_tasks[i] = NULL;
    }
}

int main(void)
{
    struct nv_rs_gpu_owner owner;

    owner = (struct nv_rs_gpu_owner){ .worker_state = 99 };
    assert(!nv_rs_gpu_owner_worker_state(&owner));

    /* 1. Fast path: aer_recovering already set refuses start with -EAGAIN
     *    before acquiring PCI lease or runtime-PM power reference. */
    reset_counters();
    owner = (struct nv_rs_gpu_owner){ .pci = &pci, .gpu = &pci };
    nv_rs_gpu_owner_set_aer_recovering(&owner, true);
    assert(nv_rs_gpu_owner_runtime_start(&owner) == -EAGAIN);
    assert(pci_get_calls == 0 && pci_put_calls == 0);
    assert(power_get_calls == 0 && power_put_calls == 0);
    assert(kthread_create_calls == 0);
    assert(!owner.runtime_lock.locked);

    /* 2. Race window: aer_recovering becomes true after fast-path check and
     *    before runtime_lock is acquired. The locked check must return -EAGAIN,
     *    release runtime_lock, power ref, and PCI lease, and never spawn a worker. */
    reset_counters();
    owner = (struct nv_rs_gpu_owner){ .pci = &pci, .gpu = &pci };
    set_aer_on_power_get = true;
    aer_hook_owner = &owner;
    assert(nv_rs_gpu_owner_runtime_start(&owner) == -EAGAIN);
    assert(pci_get_calls == 1 && pci_put_calls == 1);
    assert(power_get_calls == 1 && power_put_calls == 1);
    assert(kthread_create_calls == 0);
    assert(!owner.runtime_lock.locked);

    /* 3. Lock-boundary race: aer_recovering becomes true right as runtime_lock
     *    is acquired (after any unlocked check before mutex_lock). Moving the
     *    check outside runtime_lock fails this case. */
    reset_counters();
    owner = (struct nv_rs_gpu_owner){ .pci = &pci, .gpu = &pci };
    set_aer_on_runtime_lock = true;
    aer_hook_owner = &owner;
    assert(nv_rs_gpu_owner_runtime_start(&owner) == -EAGAIN);
    assert(pci_get_calls == 1 && pci_put_calls == 1);
    assert(power_get_calls == 1 && power_put_calls == 1);
    assert(kthread_create_calls == 0);
    assert(!owner.runtime_lock.locked);

    /* 4. Same lock-boundary race even when runtime_started is still true:
     *    aer_recovering takes precedence under runtime_lock and returns -EAGAIN
     *    instead of 0. */
    reset_counters();
    owner = (struct nv_rs_gpu_owner){ .pci = &pci, .gpu = &pci, .runtime_started = true };
    set_aer_on_runtime_lock = true;
    aer_hook_owner = &owner;
    assert(nv_rs_gpu_owner_runtime_start(&owner) == -EAGAIN);
    assert(pci_get_calls == 1 && pci_put_calls == 1);
    assert(power_get_calls == 1 && power_put_calls == 1);
    assert(kthread_create_calls == 0);
    assert(!owner.runtime_lock.locked);

    /* 5. Once AER recovery completes (aer_recovering cleared), start proceeds.
     *    Synchronous BAR1 restore runs only after runtime_started is published
     *    and runtime_lock is released so AER's bounded stop never waits on NVKMS. */
    reset_counters();
    test_gpu_id = 0x42u;
    test_runtime_bar1_seq = 7u;
    owner = (struct nv_rs_gpu_owner){ .pci = &pci, .gpu = &pci };
    aer_hook_owner = &owner;
    nv_rs_gpu_owner_set_aer_recovering(&owner, true);
    assert(nv_rs_gpu_owner_runtime_start(&owner) == -EAGAIN);
    assert(restore_calls == 0);
    nv_rs_gpu_owner_set_aer_recovering(&owner, false);
    owner.runtime_short_wait = true;
    owner.runtime_idle_poll = true;
    assert(nv_rs_gpu_owner_runtime_start(&owner) == 0);
    /* The new worker tells only changes of the pace, and begins with the normal one. */
    assert(!owner.runtime_short_wait && !owner.runtime_idle_poll);
    assert(pci_get_calls == 1 && pci_put_calls == 1);
    assert(power_get_calls == 1 && power_put_calls == 1);
    assert(kthread_create_calls == 1);
    assert(owner.runtime_started);
    assert(!owner.runtime_lock.locked);
    assert(restore_calls == 1);
    assert(restore_last_gpu_id == 0x42u);
    assert(restore_last_seq == 7u);
    assert(!restore_saw_lock_held);
    assert(restore_saw_started);
    assert(owner.worker_state == NV_RS_WORKER_STARTED);
    assert(owner.runtime_bar1_restoring == 0);
    assert(wake_restore_calls == 1);

    /* 5b. Concurrent starter seeing runtime_bar1_restoring > 0 waits outside
     *     runtime_lock until restoration completes before returning success. */
    wait_restore_calls = 0;
    clear_restoring_on_wait = true;
    owner.runtime_bar1_restoring = 1;
    assert(nv_rs_gpu_owner_runtime_start(&owner) == 0);
    assert(wait_restore_calls == 1);
    assert(owner.runtime_bar1_restoring == 0);
    assert(!owner.runtime_lock.locked);
    clear_restoring_on_wait = false;

    /* 7. If AER begins while startup waits for runtime_ready, startup still
     *    publishes runtime_started and unlocks runtime_lock so AER can retire
     *    the worker, while skipping BAR1 restore. */
    reset_counters();
    test_gpu_id = 0x43u;
    test_runtime_bar1_seq = 9u;
    owner = (struct nv_rs_gpu_owner){ .pci = &pci, .gpu = &pci };
    aer_hook_owner = &owner;
    set_aer_on_runtime_ready = true;
    assert(nv_rs_gpu_owner_runtime_start(&owner) == 0);
    assert(owner.runtime_started);
    assert(owner.worker_state == NV_RS_WORKER_STARTED && pci.aer_recovering);
    assert(!owner.runtime_lock.locked);
    assert(restore_calls == 0);

    /* 6. If AER starts during the unlocked PM-lost verification window, startup
     *    rechecks aer_recovering after reacquiring runtime_lock and returns -EAGAIN. */
    reset_counters();
    pm_lost_latched = true;
    set_aer_on_pm_lost_verify = true;
    owner = (struct nv_rs_gpu_owner){
        .pci = &pci,
        .gpu = &pci,
        .runtime_started = true,
        .runtime_task = &fake_task,
    };
    assert(nv_rs_gpu_owner_runtime_start(&owner) == -EAGAIN);
    assert(userd_ready_pm_gen_calls == 0);
    assert(pci_get_calls == 1 && pci_put_calls == 1);
    assert(power_get_calls == 1 && power_put_calls == 1);
    assert(kthread_create_calls == 0);
    assert(!owner.runtime_lock.locked);

    /* 8. If PM BAR1 generation advances during PM-lost verification (even before
     *    aer_recovering is observed), generation-checked ready rejects the stale
     *    update and startup returns -EAGAIN without spawning a worker. */
    reset_counters();
    bump_pm_gen_on_verify = true;
    owner = (struct nv_rs_gpu_owner){
        .pci = &pci,
        .gpu = &pci,
        .runtime_started = false,
    };
    assert(nv_rs_gpu_owner_runtime_start(&owner) == -EAGAIN);
    assert(userd_ready_pm_gen_calls == 1);
    assert(pci_get_calls == 1 && pci_put_calls == 1);
    assert(power_get_calls == 1 && power_put_calls == 1);
    assert(kthread_create_calls == 0);
    assert(!owner.runtime_lock.locked);
    pm_lost_latched = false;

    /* Failed slot allocation and failed task creation both retire starting. */
    struct nv_rs_gpu_owner peer = { 0 };
    for (int create = 0; create <= 1; create++) {
        reset_counters();
        kthread_create_fails = create;
        if (!create)
            for (int i = 0; i < NV_RS_MAX_RUNTIME_OWNERS; i++)
                nv_rs_runtime_owners[i] = &peer;
        owner = (struct nv_rs_gpu_owner){ .pci = &pci, .gpu = &pci };
        assert(nv_rs_gpu_owner_runtime_start(&owner) == (create ? -ENOMEM : -ENOSPC));
        assert(owner.worker_state == NV_RS_WORKER_STOPPED);
        assert(owner.runtime_starting == 0 && !owner.runtime_lock.locked);
        assert(kthread_create_calls == create);
        assert(nv_rs_runtime_owners[0] == (create ? NULL : &peer));
        assert(pci_get_calls == 1 && pci_put_calls == 1);
        assert(power_get_calls == 1 && power_put_calls == 1);
    }
    return 0;
}
"""


class AerRuntimeStartGateTests(unittest.TestCase):
    def test_aer_recovering_blocks_runtime_start_fast_and_locked(self) -> None:
        owner = CSource(ROOT / "kernel-open/nvidia/gpu_owner.c")
        start = owner.text.index("enum nv_rs_worker_state {")
        src_text = "\n".join((
            owner.text[start:owner.text.index("\n};", start) + 3],
            FIXTURE,
            owner.function("void nv_rs_gpu_owner_set_aer_recovering("),
            owner.function("bool nv_rs_gpu_owner_aer_recovering("),
            owner.function("int nv_rs_gpu_owner_runtime_start("),
            owner.function("const char *nv_rs_gpu_owner_worker_state("),
            CHECKS,
        ))
        with compiled_c_harness("aer_runtime_start_gate", src_text, ("-std=c11",)) as binary:
            subprocess.run([str(binary)], check=True, timeout=5)

LIFECYCLE_FIXTURE = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int atomic_t;
typedef int pci_channel_state_t;
typedef int pci_ers_result_t;
#define pci_channel_io_normal 1
#define pci_channel_io_frozen 2
#define pci_channel_io_perm_failure 3
#define PCI_ERS_RESULT_DISCONNECT 1
#define PCI_ERS_RESULT_NEED_RESET 2
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define smp_load_acquire(p) (*(p))
#define smp_store_release(p, v) (*(p) = (v))
#define atomic_read(p) (*(p))
#define completion_done(c) ((c)->done)
#define msecs_to_jiffies(x) (x)
#define dev_err(dev, fmt, ...) do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
#define dev_warn(dev, fmt, ...) ((void)0)
#define dev_info(dev, fmt, ...) ((void)0)
struct mutex { bool locked; };
struct device { int dummy; };
struct pci_dev { struct device dev; };
struct nv_rs_pci {
    struct pci_dev *pdev; struct mutex access; bool removed, aer_mmio_blocked;
    u32 *bar0; u64 length;
};
struct completion { bool done; };
struct task_struct { int dummy; };
struct nv_rs_gpu_owner {
    struct nv_rs_pci *pci; void *gpu; struct mutex runtime_lock;
    struct completion runtime_stopped; atomic_t runtime_starting;
    struct task_struct *runtime_task; bool runtime_started;
    bool runtime_stopping; bool aer_recovering; bool aer_quarantine_queued; bool open_removing; int key;
};
static struct nv_rs_gpu_owner *aer_owner;
static bool diagnostic_lock_available = true;
static bool stop_result = true;
static bool stop_saw_closed, stop_saw_frozen, retire_on_mmio_error;
static unsigned int stop_ms;
static int first_open_calls, stop_calls, master_clear_calls, diag_skip_calls;
static bool bus_master;
static int invalidate_calls;
static bool first_open_saw_runtime_lock, first_open_worker_lock_would_block;
static bool set_aer_on_runtime_trylock;
bool nv_rs_gpu_owner_aer_recovering(const struct nv_rs_gpu_owner *);
void nv_rs_gpu_owner_set_aer_recovering(struct nv_rs_gpu_owner *, bool);
static struct device *nv_rs_pci_device(struct nv_rs_pci *pci) { return &pci->pdev->dev; }
static void nv_rs_pci_set_aer_recovering(struct nv_rs_pci *pci, bool recovering)
{ if (pci && aer_owner && aer_owner->pci == pci) aer_owner->aer_recovering = recovering; }
static bool nv_rs_pci_is_aer_recovering(const struct nv_rs_pci *pci)
{ return pci && aer_owner && aer_owner->pci == pci && aer_owner->aer_recovering; }
static void nv_rs_hwmon_worker_stop(struct device *dev) { assert(dev); }
static struct nv_rs_gpu_owner *pci_get_drvdata(struct pci_dev *pdev) { (void)pdev; return aer_owner; }
static void mutex_lock(struct mutex *m) { assert(!m->locked); m->locked = true; }
static bool mutex_trylock(struct mutex *m)
{
    if (m->locked) return false;
    m->locked = true;
    if (set_aer_on_runtime_trylock && aer_owner && m == &aer_owner->runtime_lock) {
        set_aer_on_runtime_trylock = false;
        aer_owner->aer_recovering = true;
    }
    return true;
}
static void mutex_unlock(struct mutex *m) { assert(m->locked); m->locked = false; }
static bool pci_dev_is_disconnected(struct pci_dev *pdev) { (void)pdev; return false; }
static struct nv_rs_pci *nv_rs_gpu_owner_pci_get(struct nv_rs_gpu_owner *o) { return o ? o->pci : NULL; }
static void nv_rs_pci_put(struct nv_rs_pci *p) { (void)p; }
static bool nv_rs_gpu_owner_trylock_diagnostic_open(struct nv_rs_gpu_owner *o)
{ (void)o; if (!diagnostic_lock_available) return false; diagnostic_lock_available = false; return true; }
static void nv_rs_gpu_owner_unlock_diagnostic_open(struct nv_rs_gpu_owner *o) { (void)o; diagnostic_lock_available = true; }
static void nv_rs_pci_revoke_bus_master_locked(struct nv_rs_pci *p) { assert(p->access.locked); }
static u32 nv_rs_pdev_gpu_id(struct pci_dev *p) { (void)p; return 0x100; }
static bool diagnostic_quarantine_ready = true;
static bool nv_rs_gpu_owner_aer_quarantine_diagnostic(struct nv_rs_gpu_owner *o, unsigned long deadline)
{
    (void)o; (void)deadline;
    diag_skip_calls++;
    return diagnostic_quarantine_ready;
}
static int nv_rs_pci_read32(struct nv_rs_pci *, u64, u32 *);
static bool nv_rs_gpu_owner_runtime_stop_bounded(struct nv_rs_gpu_owner *o, unsigned int ms)
{
    stop_calls++;
    stop_ms = ms;
    stop_saw_closed = o->pci->removed;
    stop_saw_frozen = o->pci->aer_mmio_blocked;
    if (retire_on_mmio_error) {
        u32 reg;
        assert(nv_rs_pci_read32(o->pci, 0, &reg) == -ENODEV);
    }
    return stop_result && !o->runtime_lock.locked;
}
static void pci_clear_master(struct pci_dev *p) { (void)p; bus_master = false; master_clear_calls++; }
static void nv_rs_open_trace(const char *s) { (void)s; }
#define NV_RS_DMABUF_BLOCK_AER 1
#define HZ 1000
static unsigned long jiffies, release_access_at;
#define time_after_eq(a, b) ((long)((a) - (b)) >= 0)
static void usleep_range(unsigned long lo, unsigned long hi)
{
    assert(lo <= hi);
    if (++jiffies == release_access_at)
        mutex_unlock(&aer_owner->pci->access);
}
static bool drain_ok;
static bool retirement_pending;
static int native_drain_error;
static int restore_calls, revoke_lost_calls;
static void nv_rs_gpu_owner_set_aer_drain_ok(struct nv_rs_gpu_owner *o, bool ok) { (void)o; drain_ok = ok; }
static void nv_rs_dmabuf_block_pdev_reason(struct pci_dev *p, u32 reason, bool on) { (void)p; (void)reason; (void)on; }
static void nv_rs_dmabuf_invalidate_pdev_nowait(struct pci_dev *p) { (void)p; invalidate_calls++; }
static int nv_rs_dmabuf_quiesce_pdev_bounded(struct pci_dev *p, unsigned long d, bool f)
{ (void)p; (void)d; (void)f; return native_drain_error; }
static int nv_rs_dmabuf_commit_pdev_suspend_bounded(struct pci_dev *p, unsigned long d) { (void)p; (void)d; return 0; }
static void nv_rs_dmabuf_restore_aer_pdev(struct pci_dev *p) { (void)p; restore_calls++; }
static void nv_rs_rmapi_block_pm_bar1_admission(u32 id) { (void)id; }
static bool nv_rs_rmapi_runtime_retirement_pending(u32 id, bool allow_defer) { (void)id; (void)allow_defer; return retirement_pending; }
static void nv_rs_rmapi_schedule_revoke_lost(u32 id) { (void)id; revoke_lost_calls++; }
static unsigned long bar1_deadline;
static int nv_rs_rmapi_revoke_runtime_userd_bounded(u32 id, bool lost, unsigned long d)
{ (void)id; (void)lost; bar1_deadline = d; return 0; }
static int nv_rs_rmapi_commit_pm_bar1_suspend_bounded(u32 id, unsigned long d) { (void)id; (void)d; return 0; }
static void nv_rs_rmapi_restore_bar1_suspend(u32 id) { (void)id; restore_calls++; }
static bool nv_rs_gpu_pm_is_suspended(void *p) { (void)p; return false; }
static bool nv_rs_gpu_pm_has_resume_failed(void *p) { (void)p; return false; }
static int nv_rs_gpu_first_open(const int *key)
{
    (void)key; first_open_calls++;
    first_open_saw_runtime_lock = aer_owner->runtime_lock.locked;
    first_open_worker_lock_would_block = !mutex_trylock(&aer_owner->runtime_lock);
    if (!first_open_worker_lock_would_block) mutex_unlock(&aer_owner->runtime_lock);
    return 0;
}
static void writeb(u8 value, void *dst) { *(u8 *)dst = value; }
static u8 readb(const void *src) { return *(const u8 *)src; }
static void writel(u32 value, u32 *dst) { *dst = value; }
static u32 readl(u32 *src) { return *src; }
"""

LIFECYCLE_CHECKS = r"""
int main(void)
{
    struct pci_dev pdev = { 0 };
    u32 reg = 0;
    struct nv_rs_pci pci = { .pdev = &pdev, .bar0 = &reg, .length = sizeof(reg) };
    struct nv_rs_gpu_owner owner = { .pci = &pci, .gpu = &pci };
    int rc;
    aer_owner = &owner;

    /* Worker acquired runtime_lock first: diagnostic first-open is refused. */
    owner.runtime_lock.locked = true;
    rc = open_gpu_locked(&owner);
    assert(rc == -EBUSY && first_open_calls == 0);
    owner.runtime_lock.locked = false;
    /* Diagnostic first-open owns the lock throughout its lifecycle work. */
    rc = open_gpu_locked(&owner);
    assert(rc == 0 && first_open_calls == 1);
    assert(first_open_saw_runtime_lock && first_open_worker_lock_would_block);
    assert(!owner.runtime_lock.locked);
    /* AER racing after the quick check is caught under runtime_lock. */
    owner.aer_recovering = false;
    set_aer_on_runtime_trylock = true;
    rc = open_gpu_locked(&owner);
    assert(rc == -EBUSY && first_open_calls == 1 && !owner.runtime_lock.locked);
    owner.aer_recovering = false;
    /* A ready worker session still opens without another first-open. */
    owner.runtime_started = true;
    rc = open_gpu_locked(&owner);
    assert(rc == 0 && first_open_calls == 1 && !owner.runtime_lock.locked);
    owner.runtime_started = false;

    /* Confirmed stop keeps the existing AER recovery behavior. */
    stop_result = true; diagnostic_lock_available = true;
    rc = nv_rs_aer_error_detected(&pdev, pci_channel_io_normal);
    assert(rc == PCI_ERS_RESULT_NEED_RESET && !pci.removed && owner.aer_recovering && drain_ok);
    assert(stop_ms == 10000 && !stop_saw_closed && !stop_saw_frozen);
    nv_rs_aer_resume(&pdev);
    assert(!owner.aer_recovering && !pci.removed && !drain_ok && restore_calls == 2);

    /* Timeout closes access before returning, and late retirement cannot reopen it. */
    stop_result = false; diagnostic_lock_available = true;
    rc = nv_rs_aer_error_detected(&pdev, 0);
    assert(rc == PCI_ERS_RESULT_DISCONNECT && pci.removed && owner.aer_recovering && !drain_ok);
    assert(revoke_lost_calls == 1);
    assert(nv_rs_pci_write32(&pci, 0, 0x12345678) == -ENODEV);
    stop_result = true;
    nv_rs_aer_resume(&pdev);
    assert(owner.aer_recovering && pci.removed && restore_calls == 2);
    assert(nv_rs_pci_write32(&pci, 0, 0x87654321) == -ENODEV);

    /* The stop in resume runs out of time after slot_reset enabled Bus Master: DMA and mappings go too. */
    pci.removed = false; owner.aer_recovering = false; diagnostic_lock_available = true;
    rc = nv_rs_aer_error_detected(&pdev, 0);
    assert(rc == PCI_ERS_RESULT_NEED_RESET && !pci.removed);
    bus_master = true; stop_result = false; revoke_lost_calls = 0; invalidate_calls = 0;
    nv_rs_aer_resume(&pdev);
    assert(owner.aer_recovering && pci.removed && restore_calls == 2);
    assert(!bus_master && revoke_lost_calls == 1 && invalidate_calls == 1);

    /* A diagnostic open that ends in time (runtime_lock free) keeps recovery possible. */
    pci.removed = false; owner.aer_recovering = false;
    stop_result = true; diagnostic_lock_available = false;
    rc = nv_rs_aer_error_detected(&pdev, 0);
    assert(rc == PCI_ERS_RESULT_NEED_RESET && !pci.removed && diag_skip_calls == 1);

    /* One that still holds runtime_lock at the deadline is an unconfirmed stop. */
    owner.aer_recovering = false; owner.runtime_lock.locked = true;
    rc = nv_rs_aer_error_detected(&pdev, pci_channel_io_frozen);
    assert(rc == PCI_ERS_RESULT_DISCONNECT && pci.removed && diag_skip_calls == 2);
    assert(stop_saw_frozen && stop_ms <= 250);
    owner.runtime_lock.locked = false;

    /* Both link failures abort the runtime poll before the worker deadline. */
    pci.removed = false; owner.aer_recovering = false;
    jiffies = 1000;
    reg = UINT32_MAX;
    retire_on_mmio_error = true; diagnostic_lock_available = true;
    rc = nv_rs_aer_error_detected(&pdev, pci_channel_io_frozen);
    assert(rc == PCI_ERS_RESULT_NEED_RESET && drain_ok && !pci.removed);
    assert(stop_saw_frozen && !stop_saw_closed && stop_ms <= 250);
    assert(bar1_deadline == 1000 + stop_ms);
    assert(nv_rs_pci_write32(&pci, 0, 0x12345678) == -ENODEV && reg == UINT32_MAX);
    nv_rs_pci_set_aer_mmio_blocked(&pci, false);
    assert(nv_rs_pci_read32(&pci, 0, &reg) == 0);
    assert(owner.aer_recovering);

    /* A stuck MMIO holder cannot block the permanent close or a subsequent poll. */
    pci.access.locked = true;
    rc = nv_rs_aer_error_detected(&pdev, pci_channel_io_perm_failure);
    assert(rc == PCI_ERS_RESULT_DISCONNECT && pci.removed && !drain_ok);
    assert(stop_saw_closed && stop_ms <= 250 && pci.access.locked);
    pci.access.locked = false;

    /* A joined worker is insufficient if retirement or peer drain is incomplete. */
    pci.removed = false;
    retirement_pending = true;
    bar1_deadline = 0;
    rc = nv_rs_aer_error_detected(&pdev, pci_channel_io_frozen);
    assert(rc == PCI_ERS_RESULT_DISCONNECT && pci.removed && !drain_ok && bar1_deadline == 0);
    pci.removed = false;
    retirement_pending = false;
    native_drain_error = -EBUSY;
    rc = nv_rs_aer_error_detected(&pdev, pci_channel_io_frozen);
    assert(rc == PCI_ERS_RESULT_DISCONNECT && pci.removed && !drain_ok && bar1_deadline != 0);

    pci.removed = false;
    native_drain_error = 0;
    diagnostic_lock_available = false;
    diagnostic_quarantine_ready = false;
    bar1_deadline = 0;
    rc = nv_rs_aer_error_detected(&pdev, pci_channel_io_frozen);
    assert(rc == PCI_ERS_RESULT_DISCONNECT && pci.removed && !drain_ok && bar1_deadline == 0);
    /* Exercise the real access drain with a transient holder and a wedged
     * holder on each channel state. The worker has already returned. */
    diagnostic_lock_available = true;
    diagnostic_quarantine_ready = true;
    retire_on_mmio_error = false;
    for (int state = pci_channel_io_normal; state <= pci_channel_io_frozen; state++) {
        pci.removed = false;
        pci.aer_mmio_blocked = false;
        pci.access.locked = true;
        unsigned long started = jiffies;
        release_access_at = started + 1;
        rc = nv_rs_aer_error_detected(&pdev, state);
        assert(rc == PCI_ERS_RESULT_NEED_RESET && jiffies == release_access_at && !pci.removed);
        pci.access.locked = true;
        started = jiffies;
        release_access_at = 0;
        rc = nv_rs_aer_error_detected(&pdev, state);
        assert(rc == PCI_ERS_RESULT_DISCONNECT && pci.removed && pci.access.locked);
        assert(jiffies - started == stop_ms);
        pci.access.locked = false;
    }
    return 0;
}
"""


class GpuLifecycleAndAerTests(unittest.TestCase):
    def test_slot_reset_refuses_a_closed_lease_before_reenabling_device(self) -> None:
        driver = CSource(ROOT / "kernel-open/nvidia/pci_driver.c")
        body = driver.function("static pci_ers_result_t nv_rs_aer_slot_reset(")
        self.assertLess(body.index("nv_rs_aer_access_closed(owner)"), body.index("pci_enable_device_mem(pdev)"))
        self.assertIn("nv_rs_pci_aer_restore_bus_master(lease)", body)
        self.assertNotIn("nv_rs_pci_bus_master(lease, true)", body)

    def test_open_lifecycle_and_aer_fail_closed(self) -> None:
        owner = CSource(ROOT / "kernel-open/nvidia/gpu_owner.c")
        adapter = CSource(ROOT / "kernel-open/nvidia/pci_adapter.c")
        driver = CSource(ROOT / "kernel-open/nvidia/pci_driver.c")
        src_text = "\n".join((
            LIFECYCLE_FIXTURE,
            owner.function("static bool nv_rs_runtime_stop_pending("),
            owner.function("static int nv_rs_open_admission("),
            owner.function("static int open_gpu_locked("),
            adapter.function("bool nv_rs_pci_is_removed("),
            adapter.function("bool nv_rs_pci_is_aer_mmio_blocked("),
            adapter.function("static bool nv_rs_pci_mmio_unavailable("),
            adapter.function("static bool nv_rs_pci_lock_mmio("),
            adapter.function("void nv_rs_pci_close_access("),
            adapter.function("void nv_rs_pci_set_aer_mmio_blocked("),
            adapter.function("bool nv_rs_pci_aer_quiesce_until("),
            adapter.function("static int nv_rs_pci_access("),
            adapter.function("int nv_rs_pci_read32("),
            adapter.function("int nv_rs_pci_write32("),
            driver.function("static bool nv_rs_aer_access_closed("),
            driver.function("static void nv_rs_aer_close_access("),
            driver.function("static pci_ers_result_t nv_rs_aer_disconnect("),
            driver.define("NV_RS_AER_OFFLINE_TIMEOUT_MS"),
            driver.function("static pci_ers_result_t nv_rs_aer_error_detected("),
            driver.function("static void nv_rs_aer_resume("),
            owner.function("void nv_rs_gpu_owner_set_aer_recovering("),
            owner.function("bool nv_rs_gpu_owner_aer_recovering("),
            LIFECYCLE_CHECKS,
        ))
        with compiled_c_harness("gpu_lifecycle_aer", src_text, ("-std=c11",)) as binary:
            subprocess.run([str(binary)], check=True, timeout=5)


if __name__ == "__main__":
    unittest.main()
