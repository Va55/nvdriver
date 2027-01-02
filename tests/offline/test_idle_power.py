#!/usr/bin/env python3
"""Runs kernel-open/nvidia/idle_power.c, and the lending of references from pci_adapter.c, on a small fake runtime PM core."""
import pathlib
import re
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
NVIDIA = ROOT / "kernel-open/nvidia"

LINUX = r"""
#pragma once
#include <assert.h>
#include <asm/errno.h> /* errno.h would read the fake linux/errno.h */
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
typedef uint8_t u8; typedef uint32_t u32; typedef uint64_t u64;
#define CONFIG_PM 1
#define __init
#define MODULE_PARM_DESC(a, b) struct unused_##a
#define module_param(a, b, c) struct unused_param_##a
#define EXPORT_SYMBOL(a) struct unused_export_##a
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define max(a, b) ((a) > (b) ? (a) : (b))
#define container_of(p, t, m) ((t *)((char *)(p) - offsetof(t, m)))
#define might_sleep() do { } while (0)
#define WARN_ON_ONCE(x) (x)
#define __ffs(x) ((unsigned)__builtin_ctz(x))
#define dev_err(d, ...) ((void)(d), errors++)
#define dev_warn(d, ...) ((void)(d))
static int errors;
typedef struct { int v; } atomic_t; typedef struct { long v; } atomic64_t;
#define atomic_read(a) ((a)->v)
#define atomic_inc(a) ((a)->v++)
#define atomic_dec(a) ((a)->v--)
#define atomic_dec_and_test(a) (--(a)->v == 0)
#define atomic64_read(a) ((a)->v)
#define atomic64_inc(a) ((a)->v++)
#define atomic64_inc_return(a) (++(a)->v)
#define atomic64_read_acquire(a) ((a)->v)
#define DEFINE_SPINLOCK(n) int n
#define DEFINE_MUTEX(n) int n
#define DECLARE_RWSEM(n) int n
#define DECLARE_WAIT_QUEUE_HEAD(n) int n
/* One task: a lock that is taken twice would hang the driver. */
#define TAKE(l) do { assert(!(l)); (l) = 1; } while (0)
#define DROP(l) do { assert(l); (l) = 0; } while (0)
#define spin_lock_irq(l) TAKE(*(l))
#define spin_unlock_irq(l) DROP(*(l))
#define spin_lock_irqsave(l, f) do { (void)(f); (f) = 0; TAKE(*(l)); } while (0)
#define spin_unlock_irqrestore(l, f) do { (void)(f); DROP(*(l)); } while (0)
#define mutex_lock(l) TAKE(*(l))
#define mutex_unlock(l) DROP(*(l))
#define down_read(l) TAKE(*(l))
#define up_read(l) DROP(*(l))
#define down_write(l) TAKE(*(l))
static void (*on_up_write)(void);
#define up_write(l) do { DROP(*(l)); if (on_up_write) on_up_write(); } while (0)
#define wait_event(q, c) assert(c)
#define wake_up_all(q) ((void)(q))
struct work_struct { void (*fn)(struct work_struct *); bool queued; };
struct delayed_work { struct work_struct work; };
#define to_delayed_work(w) container_of(w, struct delayed_work, work)
#define INIT_WORK(w, f) (*(w) = (struct work_struct){ .fn = (f) })
#define INIT_DELAYED_WORK(w, f) INIT_WORK(&(w)->work, f)
#define system_freezable_wq 0
#define msecs_to_jiffies(x) (x)
static bool set_queued(struct work_struct *w, bool queued) { bool was = w->queued; w->queued = queued; return was; }
#define queue_work(q, w) (!set_queued(w, true))
#define queue_delayed_work(q, w, d) ((w)->work.queued = true)
#define cancel_work_sync(w) set_queued(w, false)
static void no_sem(void);
/* the work items take the semaphore */
#define cancel_delayed_work_sync(w) (no_sem(), (w)->work.queued = false)
static void run(struct work_struct *w) { if (w->queued) { w->queued = false; w->fn(w); } }
#define flush_work(w) run(w)

struct device { struct { atomic_t usage_count; } power; bool suspended; };
#define usage power.usage_count.v
struct pci_dev { struct device dev; };
struct nv_rs_pci { struct pci_dev *pdev; unsigned int pm_lendable, pm_lent; };
struct nv_rs_gpu_owner { struct nv_rs_pci *pci; };

static struct pci_dev gpu, other_gpu;
static int other_wakes, other_error;
static struct nv_rs_pci pci = { .pdev = &gpu };
static struct nv_rs_gpu_owner owner = { .pci = &pci };
static int suspend_result, save_calls;
static bool deferred_resume, resume_requested, paused, polling = true, no_power;

int runtime_suspend(void);
int runtime_resume(void);
static int resume(struct device *d)
{
    int error;
    if (d == &other_gpu.dev) {
        if (!other_error)
            other_wakes += d->suspended, d->suspended = false;
        return other_error;
    }
    error = !d->suspended ? 0 : no_power ? -EIO : runtime_resume();
    if (!error)
        d->suspended = false;
    return error;
}
static void pm_runtime_get_noresume(struct device *d) { d->usage++; }
static void (*after_scan)(void);
static void pm_runtime_put_noidle(struct device *d) { assert(d->usage > 0); d->usage--; }
static void pm_request_idle(struct device *d) { (void)d; }
static void pm_request_resume(struct device *d) { resume_requested = d->suspended; }
static int pm_runtime_suspend(struct device *d)
{
    int error;
    if (after_scan)
        after_scan();
    if (d->usage)
        return -EAGAIN;
    error = runtime_suspend();
    if (!error)
        d->suspended = true;
    if (!error && deferred_resume) { /* rpm_suspend(): a request that came during the callback */
        deferred_resume = false;
        resume(d);
        return -EAGAIN;
    }
    return error;
}
static void (*before_get)(void);
static int nv_rs_pci_power_get(struct nv_rs_pci *p)
{
    int error;
    if (before_get)
        before_get();
    error = resume(&p->pdev->dev);
    if (!error)
        p->pdev->dev.usage++;
    return error;
}
static void nv_rs_pci_power_put(struct nv_rs_pci *p) { pm_runtime_put_noidle(&p->pdev->dev); }
static void nv_rs_pci_power_get_noresume(struct nv_rs_pci *p) { p->pdev->dev.usage++; }
static void nv_rs_pci_power_put_autosuspend(struct nv_rs_pci *p) { nv_rs_pci_power_put(p); }
static int nv_rs_pci_dev_power_get_if_active(struct pci_dev *p)
{
    if (p->dev.suspended)
        return 0;
    return ++p->dev.usage;
}
static struct nv_rs_pci *nv_rs_gpu_owner_pci_get(struct nv_rs_gpu_owner *o) { return o->pci; }
static struct nv_rs_pci *put;
static void nv_rs_pci_put(struct nv_rs_pci *p) { put = p; }
"""

MOCKS = r"""
static u32 blockers;
static bool asleep, uvm, dmabuf, quiet = true, end_ok = true;
static u64 used;
static int restarts;
static void (*while_settling)(void);
#define msleep(ms) do { assert((ms) == 200 && paused); if (while_settling) while_settling(); } while (0)
static bool nv_rs_uvm_gpu_in_use(u32 id) { return uvm; }
static bool nv_rs_dmabuf_any_live(void) { return dmabuf; }
static void nv_rs_rmapi_pause_user_mappings(u32 id, bool p) { assert(id == 7); paused = p; }
/* somebody has to keep the GPU on while it is told */
static void nv_rs_acpi_sync_initial(struct nv_rs_pci *p) { assert(!p->pdev->dev.suspended && p->pdev->dev.usage); }
static void nv_rs_acpi_request_dnotifier(struct nv_rs_pci *p) { (void)p; }
"""

TEST = r"""
static void (*during_look)(void);
u32 nv_rs_ga10x_idle_blockers(u32 id, u64 limit)
{
    if (id == 8)
        return NV_RS_IDLE_BLOCK_UNSUPPORTED;
    assert(id == 7);
    if (during_look)
        during_look();
    return blockers | (limit && used <= limit ? 0 : NV_RS_IDLE_BLOCK_VRAM);
}
static bool lost;
bool nv_rs_ga10x_can_sleep(u32 id) { return id == 7; }
bool nv_rs_ga10x_asleep(u32 id) { return id == 7 && asleep; }
bool nv_rs_ga10x_not_back(u32 id) { return id == 7 && (asleep || lost); }
void nv_rs_ga10x_sleep_reserve(u32 id, bool r) { }
bool nv_rs_ga10x_sleep_quiesce(u32 id) { return quiet; }
static int ends;
bool nv_rs_ga10x_sleep_end(u32 id) { ends++; if (end_ok) paused = false; return end_ok; }
static int kms_suspends;
void nv_rs_modeset_notify_suspend(u32 id) { polling = false; kms_suspends++; }

void nv_rs_modeset_notify_resume(u32 id) { assert(!gpu.dev.suspended && gpu.dev.usage); polling = true; }
void nv_rs_pm_restart_soon(void) { restarts++; }
/* the policy itself is tested in rtd3_pm.rs */
bool nv_rs_idle_observe(void *policy, u64 activity, u32 b)
{
    u64 *p = policy;
    bool unused = p[0] == activity && !b, ready = unused && p[1];
    p[0] = activity;
    p[1] = unused && !ready;
    return ready;
}
int runtime_suspend(void)
{
    assert(nv_rs_idle_is_sleep(&gpu) && paused && !polling);
    if (nv_rs_idle_was_taken(&gpu))
        return -EBUSY;
    save_calls++;
    if (!suspend_result) {
        asleep = true;
        nv_rs_idle_entered(&gpu);
    }
    return suspend_result;
}
static int resumes;
int runtime_resume(void) { resumes++; asleep = false; paused = false; nv_rs_idle_resumed(&gpu, !lost); return 0; }

static struct nv_rs_idle_gpu *g = &nv_rs_idle_gpus[0];
static void look(int times) { while (times--) run(&g->look.work); }
static void awake_with(int opens)
{
    run(&g->resumed);
    assert(!gpu.dev.suspended && !paused && polling && !nv_rs_idle_is_sleep(&gpu));
    assert(gpu.dev.usage == opens && pci.pm_lendable == opens && !pci.pm_lent);
}
static void asleep_now(void)
{
    assert(gpu.dev.suspended && asleep && paused && gpu.dev.usage == 0 && pci.pm_lent == pci.pm_lendable);
}
/* another GPU is probed as soon as the slot is free */
static struct nv_rs_pci other_pci = { .pdev = &other_gpu };
static void probe_other(void)
{
    if (g->pdev)
        return;
    on_up_write = NULL;
    assert(nv_rs_idle_arm(other_pci.pdev, &(struct nv_rs_gpu_owner){ .pci = &other_pci }, 8) == 0);
    assert(g->pci == &other_pci);
}
static void no_sem(void) { assert(!nv_rs_idle_sem); }
static void touch(void) { nv_rs_idle_fault(7); }
/* the restart worker cannot act on the GPU meanwhile */
static void settling_locked(void) { assert(nv_rs_idle_attempt_lock == 1); }
static u64 takes_at_get;
static void count_takes(void) { takes_at_get = g->takes.v; }
static void kms_call(void) { nv_rs_idle_put_all(nv_rs_idle_get(7)); }
static void call(void) { nv_rs_idle_put_all(nv_rs_idle_get_all()); }

int main(void)
{
    struct nv_rs_idle_status status;
    u32 taken;

    /* two programs have the GPU open */
    for (int i = 0; i < 2; i++) {
        nv_rs_pci_power_get(&pci);
        nv_rs_pci_pm_lendable_add(&pci);
    }
    assert(nv_rs_idle_get_all() == 0 && !nv_rs_idle_armed(7));
    assert(nv_rs_idle_arm(&gpu, &owner, 7) == 0 && nv_rs_idle_armed(7) && !nv_rs_idle_armed(8));
    assert(nv_rs_idle_status(7, &status) && status.blockers == NV_RS_IDLE_BLOCK_UNSUPPORTED); /* until it is known */

    /* the second unused look puts it to sleep, and a call wakes it */
    /* only a GPU that can sleep and is armed maps by fault, from the start */
    assert(nv_rs_idle_maps_by_fault(7) && !nv_rs_idle_maps_by_fault(8));
    look(1);
    awake_with(2);
    while_settling = settling_locked;
    look(1);
    while_settling = NULL;
    asleep_now();
    assert(nv_rs_idle_status(7, &status) && status.asleep && status.sleeps == 1);
    taken = nv_rs_idle_get_all();
    assert(taken == 1 && gpu.dev.usage == 4); /* the programs', this call's and the work's that tells of it */
    nv_rs_idle_put_all(taken);
    awake_with(2);

    /* an access to a mapping only asks for it */
    look(3);
    asleep_now();
    touch();
    assert(resume_requested && gpu.dev.suspended);
    resume(&gpu.dev);
    awake_with(2);

    /* a program that closes it while it sleeps does not give its reference back twice */
    look(3);
    asleep_now();
    if (nv_rs_pci_pm_lendable_drop_locked(&pci))
        nv_rs_pci_power_put(&pci);
    call();
    awake_with(1);

    /* calls between the looks keep it awake; a KMS operation does not count */
    for (int i = 0; i < 5; i++) { call(); look(1); }
    awake_with(1);
    look(1);
    nv_rs_idle_put_all(nv_rs_idle_get(7));
    assert(nv_rs_idle_get(8) == 0);
    look(1);
    asleep_now();
    call();
    awake_with(1);

    /* used while the work settles */
    save_calls = kms_suspends = 0;
    while_settling = touch;
    look(6);
    while_settling = call;
    look(6);
    while_settling = NULL;
    assert(!save_calls && !kms_suspends);
    awake_with(1);

    /* every blocker keeps it awake */
    look(1);
    uvm = true; look(4); awake_with(1); uvm = false;
    dmabuf = true; look(4); awake_with(1); dmabuf = false;
    blockers = NV_RS_IDLE_BLOCK_ENGINE; look(4); awake_with(1); blockers = 0;
    used = 1025ull << 20; look(4); awake_with(1);
    assert(nv_rs_idle_status(7, &status) && status.blockers == NV_RS_IDLE_BLOCK_VRAM);
    used = 1024ull << 20;
    rtd3_idle_vram_mb = 0; look(4); awake_with(1); rtd3_idle_vram_mb = 1024;
    quiet = false; look(4); awake_with(1); quiet = true;
    assert(!save_calls);

    /* `on` in power/control: the programs are not disturbed for a sleep that cannot come */
    kms_suspends = 0;
    gpu.dev.usage++;
    look(4);
    assert(!kms_suspends && nv_rs_idle_status(7, &status) && status.blockers == NV_RS_IDLE_BLOCK_PM_HELD);
    gpu.dev.usage--;
    /* a KMS call that comes and goes after the last look for blockers */
    after_scan = kms_call;
    look(4);
    after_scan = NULL;
    assert(kms_suspends && !save_calls);
    awake_with(1);
    /* the same, when the call was let go on between its start and its reference */
    {
        u64 before = g->takes.v;

        before_get = count_takes;
        kms_call();
        before_get = NULL;
        assert(takes_at_get == before && (u64)g->takes.v == before + 1);
    }
    /* a program that polls is named */
    call();
    look(1);
    assert(nv_rs_idle_status(7, &status) && status.used && !status.blockers);
    look(1);
    assert(nv_rs_idle_status(7, &status) && !status.used);

    /* a program touches a mapping during the save: it slept and woke, and is cleaned up once */
    ends = resumes = 0;
    deferred_resume = true;
    look(1);
    assert(resumes == 1 && !ends && g->sleeps.v > 0);
    awake_with(1);
    /* the same, but it does not power on: the mappings stay away and the next use wakes it */
    deferred_resume = no_power = true;
    look(2);
    asleep_now();
    assert(nv_rs_idle_is_sleep(&gpu) && !ends);
    /* a program's call is refused meanwhile, and leaves no reference */
    assert(nv_rs_idle_enter(&taken) == -EIO && gpu.dev.usage == 0);
    no_power = false;
    assert(nv_rs_idle_enter(&taken) == 0 && taken == 1);
    nv_rs_idle_put_all(taken);
    awake_with(1);
    /* a program touches a mapping after the last look for blockers, before the suspend */
    save_calls = 0;
    after_scan = touch;
    look(4);
    after_scan = NULL;
    assert(!save_calls);
    awake_with(1);

    /* a program's call during the look that finds it unused */
    kms_suspends = 0;
    look(1);
    during_look = call;
    look(1);
    during_look = NULL;
    assert(!kms_suspends && !save_calls);
    awake_with(1);
    /* it wakes without its state: the KMS module hears of it only after the restart */
    look(2);
    look(asleep ? 0 : 1);
    asleep_now();
    lost = true;
    resume(&gpu.dev);
    run(&g->resumed);
    assert(!gpu.dev.suspended && !polling && !pci.pm_lent && !nv_rs_idle_is_sleep(&gpu));
    lost = false; /* the restart has taken it down and boots it: still not usable */
    assert(nv_rs_idle_enter(&taken) == -EIO && nv_rs_idle_enter_gpu(7, &taken) == -EIO && gpu.dev.usage == 1);
    nv_rs_idle_restarted(&gpu, false); /* it failed: an open may try again, and the KMS module still waits */
    assert(!g->resumed.queued && nv_rs_idle_enter(&taken) == 0);
    nv_rs_idle_put_all(taken);
    blockers = NV_RS_IDLE_BLOCK_UNSUPPORTED;
    look(1);
    assert(!g->resumed.queued && !polling);
    blockers = 0; /* an open started it */
    look(1);
    assert(g->resumed.queued);
    awake_with(1);
    nv_rs_idle_restarted(&gpu, true); /* another restart owes nothing */
    assert(!g->resumed.queued);

    /* a suspend that fails gives everything back; one whose channels stay off restarts the GPU */
    suspend_result = -EBUSY;
    look(4);
    assert(save_calls && !restarts);
    awake_with(1);
    end_ok = false;
    look(3);
    assert(restarts && !gpu.dev.suspended && gpu.dev.usage == 1 && !pci.pm_lent && !polling);
    end_ok = true; paused = false;
    assert(nv_rs_idle_enter(&taken) == -EIO);
    nv_rs_idle_restarted(&gpu, true);
    awake_with(1);
    suspend_result = 0;

    /* a system sleep finds it awake and stops the looks */
    look(3);
    asleep_now();
    nv_rs_idle_system_sleep(true);
    assert(!gpu.dev.suspended && gpu.dev.usage == 2 && !g->look.work.queued);
    assert(!g->users.v); /* a removal meanwhile does not wait for the end of the sleep */
    nv_rs_idle_system_sleep(true);
    assert(gpu.dev.usage == 2 && !g->users.v);
    nv_rs_idle_system_sleep(false);
    assert(g->look.work.queued);
    awake_with(1);

    /* the KMS module closes its open while the GPU does not wake */
    look(3);
    asleep_now();
    no_power = true;
    assert(nv_rs_idle_get(7) == 0 && nv_rs_idle_enter_gpu(7, &taken) == -EIO && !taken);
    nv_rs_pci_pm_lendable_remove(&pci);
    nv_rs_pci_power_put(&pci);
    assert(gpu.dev.usage == 0 && !pci.pm_lendable && !pci.pm_lent);
    no_power = false;
    call();
    awake_with(0);
    lost = true; /* it woke without its state: nothing new, but a release keeps its power */
    assert(nv_rs_idle_enter_gpu(7, &taken) == -EIO && !taken && gpu.dev.usage == 0);
    taken = nv_rs_idle_get(7);
    assert(taken && gpu.dev.usage == 1);
    nv_rs_idle_put_all(taken);
    lost = false;

    /* a system sleep that begins while it does not wake, and brings it back */
    nv_rs_pci_power_get(&pci);
    nv_rs_pci_pm_lendable_add(&pci);
    look(3);
    asleep_now();
    /* the restart worker leaves it alone, until its state is lost */
    nv_rs_idle_restart_lock();
    assert(!nv_rs_idle_restart_wanted(&gpu) && nv_rs_idle_restart_wanted(&other_gpu));
    nv_rs_idle_restart_due(&gpu);
    assert(nv_rs_idle_restart_wanted(&gpu));
    g->restarting = false;
    nv_rs_idle_restart_unlock();
    no_power = true;
    nv_rs_idle_system_sleep(true);
    assert(gpu.dev.suspended && gpu.dev.usage == 0 && !g->look.work.queued);
    no_power = asleep = paused = false; /* the system resume restores it, without the runtime PM callback */
    resume_requested = false;
    nv_rs_idle_system_sleep(false);
    assert(resume_requested && !nv_rs_idle_is_sleep(&gpu) && gpu.dev.usage == 2 && !pci.pm_lent); /* one is the work's */
    gpu.dev.suspended = false; /* the runtime resume finds nothing to do */
    awake_with(1);

    /* the last program closes the GPU before the work that tells of the wake-up runs: that keeps it on */
    look(3);
    asleep_now();
    touch();
    resume(&gpu.dev);
    assert(g->resumed.queued && gpu.dev.usage == 2);
    nv_rs_pci_pm_lendable_remove(&pci);
    nv_rs_pci_power_put(&pci);
    assert(pm_runtime_suspend(&gpu.dev) == -EAGAIN && !polling);
    awake_with(0);
    nv_rs_pci_power_get(&pci);
    nv_rs_pci_pm_lendable_add(&pci);
    /* queued twice before it runs, it has one reference */
    WRITE_ONCE(g->notify, true);
    nv_rs_idle_resumed(&gpu, true);
    WRITE_ONCE(g->notify, true);
    nv_rs_idle_resumed(&gpu, true);
    assert(g->resumed.queued && gpu.dev.usage == 2);
    awake_with(1);
    /* the GPU does not get power for it: it is told at the next wake-up */
    look(3);
    asleep_now();
    touch();
    resume(&gpu.dev);
    gpu.dev.suspended = no_power = true;
    run(&g->resumed);
    assert(!polling && gpu.dev.usage == 1 && g->notify);
    gpu.dev.suspended = no_power = false;
    nv_rs_idle_resumed(&gpu, true);
    awake_with(1);

    /* with a second GPU that cannot sleep this way */
    assert(nv_rs_idle_arm(&other_gpu, &(struct nv_rs_gpu_owner){ .pci = &other_pci }, 8) == 0);
    other_gpu.dev.suspended = true; /* no program has it open */
    assert(nv_rs_idle_enter(&taken) == 0 && taken == 1 && !other_wakes);
    nv_rs_idle_put_all(taken);
    assert(nv_rs_idle_enter_gpu(8, &taken) == 0 && taken == 2 && other_wakes == 1); /* its own KMS operation */
    nv_rs_idle_put_all(taken);
    nv_rs_pci_power_get(&other_pci);
    nv_rs_pci_pm_lendable_add(&other_pci);
    for (int i = 0; i < 4; i++)
        run(&nv_rs_idle_gpus[1].look.work);
    assert(!other_gpu.dev.suspended && other_gpu.dev.usage == 1 && !other_pci.pm_lent);
    assert(nv_rs_idle_enter(&taken) == 0 && taken == 3);
    nv_rs_idle_put_all(taken);
    assert(!nv_rs_idle_maps_by_fault(8)); /* armed, but it cannot sleep */
    /* one of two fails: the call is refused and the other one's reference given back; a release goes on with it */
    other_error = -EIO;
    assert(nv_rs_idle_enter(&taken) == -EIO && !taken && gpu.dev.usage == 1);
    assert(nv_rs_idle_enter_gpu(7, &taken) == 0 && taken == 1);
    nv_rs_idle_put_all(taken);
    taken = nv_rs_idle_get_all();
    assert(taken == 1);
    nv_rs_idle_put_all(taken);
    other_error = -ENODEV; /* unplugged: the calls for the first go on */
    assert(nv_rs_idle_enter(&taken) == 0 && taken == 1);
    nv_rs_idle_put_all(taken);
    other_error = 0;
    nv_rs_idle_system_sleep(true);
    assert(other_gpu.dev.usage == 2 && gpu.dev.usage == 2);
    nv_rs_idle_disarm(&other_gpu); /* removed during the system sleep: it gives that reference back, once */
    assert(other_gpu.dev.usage == 1);
    nv_rs_idle_system_sleep(false);
    assert(other_gpu.dev.usage == 1 && gpu.dev.usage == 1);
    nv_rs_pci_pm_lendable_remove(&other_pci);
    nv_rs_pci_power_put(&other_pci);
    nv_rs_pci_pm_lendable_remove(&pci);
    nv_rs_pci_power_put(&pci);
    awake_with(0);

    /* the removal */
    nv_rs_pci_power_get(&pci);
    WRITE_ONCE(g->notify, true); /* with the work still waiting, whose reference goes with it */
    nv_rs_idle_resumed(&gpu, true);
    assert(g->resumed.queued && gpu.dev.usage == 2);
    on_up_write = probe_other;
    nv_rs_idle_disarm(&gpu);
    assert(put == &pci && !nv_rs_idle_armed(7) && nv_rs_idle_armed(8));
    assert(gpu.dev.usage == 1); /* the removal's own */
    nv_rs_idle_disarm(other_pci.pdev);
    assert(put == &other_pci && nv_rs_idle_get_all() == 0 && !g->look.work.queued);
    return 0;
}
"""


class IdlePower(unittest.TestCase):
    def test_idle_sleep(self):
        adapter = (NVIDIA / "pci_adapter.c").read_text()
        start = adapter.index("void nv_rs_pci_pm_lendable_add(")
        lending = adapter[start:adapter.index("/* The caller has a reference to `p` for the call. The hold takes none:", start)]
        source = re.sub(r'^#include "(?!idle_power\.h).*\n', "", (NVIDIA / "idle_power.c").read_text(), flags=re.M)
        with tempfile.TemporaryDirectory() as tmp:
            out = pathlib.Path(tmp)
            (out / "linux").mkdir()
            for name in set(re.findall(r"#include <linux/(.*)>", source)) | {"types.h", "errno.h"}:
                (out / "linux" / name).write_text('#include "../fake.h"\n')
            (out / "fake.h").write_text(LINUX)
            (out / "test.c").write_text(
                '#include "fake.h"\nstatic DEFINE_SPINLOCK(nv_rs_pci_pm_hold_lock);\n'
                + re.sub(r"^void", "static void", lending, flags=re.M) + MOCKS + source + TEST)
            flags = ["-std=gnu11", "-g", "-fsanitize=address,undefined", "-Wall", "-Werror", "-Wno-unused-parameter",
                     "-Wno-unused-function", "-Wno-unused-variable"]
            subprocess.run(["cc", *flags, "-I", tmp, "-I", str(NVIDIA), str(out / "test.c"), "-o", str(out / "test")],
                           check=True)
            subprocess.run([str(out / "test")], check=True)

    def test_blocker_bits_match_the_rust_policy(self):
        rust = (ROOT / "src/nvidia/src/gpu/rtd3_pm.rs").read_text()
        bits = dict(re.findall(r"pub const (\w+): u32 = 1 << (\d+);", rust))
        header = dict(re.findall(r"#define NV_RS_IDLE_BLOCK_(\w+) \(1u << (\d+)\)", (NVIDIA / "idle_power.h").read_text()))
        self.assertTrue(bits)
        self.assertEqual(bits, header)


if __name__ == "__main__":
    unittest.main()
