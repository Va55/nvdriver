// SPDX-License-Identifier: LicenseRef-MITNC-1.1
/* The idle sleep described in idle_power.h. */
#include <linux/atomic.h>
#include <linux/delay.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/pci.h>
#include <linux/pm_runtime.h>
#include <linux/rwsem.h>
#include <linux/spinlock.h>
#include <linux/wait.h>
#include <linux/workqueue.h>
#include "acpi_power_adapter.h"
#include "dmabuf_p2p.h"
#include "gpu_owner.h"
#include "idle_power.h"
#include "pci_adapter.h"
#include "rmapi_node.h"
#include "uvm_node.h"

#if defined(CONFIG_PM) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_PM_RUNTIME))

#define NV_RS_IDLE_GPUS 32 /* as NV_RS_RMAPI_MAX_GPUS; also the bits of nv_rs_idle_get_all() */
/* After the programs' mappings are gone: work that was submitted just before ends, or its program touches the GPU again.
 * GC6_BAR1_BLOCKER_CHECK_AND_METHOD_FLUSH_TIME (580.178.04 dynamic-power.c). */
#define NV_RS_IDLE_SETTLE_MS 200

static unsigned int rtd3_idle_check_ms = 5000;
module_param(rtd3_idle_check_ms, uint, 0644);
MODULE_PARM_DESC(rtd3_idle_check_ms, "rtd3_idle=1: milliseconds between two looks at an open GPU; it sleeps after it was found unused twice in a row (default: 5000, as stock; at least 1000)");
/* GCOFF_DYNAMIC_PM_MAX_FB_SIZE_MB (580.178.04 dynamic-power.c) */
static unsigned int rtd3_idle_vram_mb = 1024;
module_param(rtd3_idle_vram_mb, uint, 0644);
MODULE_PARM_DESC(rtd3_idle_vram_mb, "rtd3_idle=1: a GPU whose programs use more video memory than this many MiB stays awake (default: 1024, as stock's limit; 0: it never sleeps)");

extern u32 nv_rs_ga10x_idle_blockers(u32 gpu_id, u64 vram_limit);
extern bool nv_rs_ga10x_asleep(u32 gpu_id);
extern bool nv_rs_ga10x_not_back(u32 gpu_id);
extern bool nv_rs_ga10x_can_sleep(u32 gpu_id);
extern void nv_rs_ga10x_sleep_reserve(u32 gpu_id, bool reserve);
extern bool nv_rs_ga10x_sleep_quiesce(u32 gpu_id);
extern bool nv_rs_ga10x_sleep_end(u32 gpu_id);
extern bool nv_rs_idle_observe(void *policy, u64 activity, u32 blockers);
extern void nv_rs_modeset_notify_suspend(u32 gpu_id);
extern void nv_rs_modeset_notify_resume(u32 gpu_id);

struct nv_rs_idle_gpu {
    struct pci_dev *pdev; /* NULL: free */
    struct nv_rs_pci *pci;
    u32 gpu_id;
    bool stopping;
    unsigned int failed;  /* wake-ups in a row that did not power the GPU on */
    bool restarting;      /* it lost its state and waits for the restart: no call may take it for usable meanwhile */
    bool notify;          /* the KMS module waits for the GPU, which a restart has to bring back first */
    bool entered;         /* the suspend saved it and turned it off, whatever became of it since */
    bool sleeping;        /* from before the references are lent until the GPU is back */
    bool used;            /* between the last two looks */
    u32 blockers;
    u64 policy[2];        /* nv_rs_core::gpu::rtd3_pm::IdlePolicy */
    atomic64_t activity;
    atomic64_t takes;     /* every nv_rs_idle_get*(), also those that are no use */
    u64 takes_checked;    /* `takes` before the last look for blockers */
    u64 activity_checked; /* `activity` when the attempt began */
    atomic64_t sleeps;
    atomic_t users;       /* references that nv_rs_idle_get*() gave out */
    struct delayed_work look;
    struct work_struct resumed;
    bool sleep_held;      /* the system sleep's runtime PM reference; under nv_rs_idle_lock */
};

static struct nv_rs_idle_gpu nv_rs_idle_gpus[NV_RS_IDLE_GPUS];
/* Readers look a GPU up; arm and disarm write. nv_rs_idle_lock guards the same for those that cannot sleep. */
static DECLARE_RWSEM(nv_rs_idle_sem);
static DEFINE_SPINLOCK(nv_rs_idle_lock);
static DECLARE_WAIT_QUEUE_HEAD(nv_rs_idle_users_wq);
static atomic_t nv_rs_idle_count;
/* A slot is not given to another GPU while this is held. Unlike with nv_rs_idle_sem, the holder may wait for the work items
 * of a slot, which take that themselves: a removal that waits to write it would stop them. */
static DEFINE_MUTEX(nv_rs_idle_slots_lock);
static DEFINE_MUTEX(nv_rs_idle_kms_lock);
/* An attempt and the restart worker's look at a GPU that sleeps do not run together: the worker would un-pause the
 * mappings that the attempt takes away. Neither holds it for the other's callbacks that take device_lock(). */
static DEFINE_MUTEX(nv_rs_idle_attempt_lock);
static u32 (*nv_rs_idle_kms_blockers)(u32 gpu_id);

static bool nv_rs_idle_is(const struct nv_rs_idle_gpu *g, const struct pci_dev *pdev)
{
    return pdev && READ_ONCE(g->pdev) == pdev;
}

static struct nv_rs_idle_gpu *nv_rs_idle_find(const struct pci_dev *pdev)
{
    unsigned int i;

    for (i = 0; i < NV_RS_IDLE_GPUS; i++)
        if (nv_rs_idle_is(&nv_rs_idle_gpus[i], pdev))
            return &nv_rs_idle_gpus[i];
    return NULL;
}

static u32 nv_rs_idle_look_blockers(struct nv_rs_idle_gpu *g)
{
    u32 blockers = 0;

    g->takes_checked = atomic64_read_acquire(&g->takes); /* before the usage count; pairs with nv_rs_idle_take() */
    if (!nv_rs_pci_pm_only_lendable(g->pci, 1)) /* the caller's */
        blockers |= NV_RS_IDLE_BLOCK_PM_HELD;
    if (nv_rs_uvm_gpu_in_use(g->gpu_id))
        blockers |= NV_RS_IDLE_BLOCK_UVM;
    if (nv_rs_dmabuf_any_live())
        blockers |= NV_RS_IDLE_BLOCK_DMABUF;
    mutex_lock(&nv_rs_idle_kms_lock);
    if (nv_rs_idle_kms_blockers)
        blockers |= nv_rs_idle_kms_blockers(g->gpu_id);
    mutex_unlock(&nv_rs_idle_kms_lock);
    return blockers | nv_rs_ga10x_idle_blockers(g->gpu_id, (u64)READ_ONCE(rtd3_idle_vram_mb) << 20);
}

/* Gives the programs the GPU back after an attempt that did not put it to sleep. False: only a restart does. */
static bool nv_rs_idle_undo(struct nv_rs_idle_gpu *g)
{
    nv_rs_ga10x_sleep_reserve(g->gpu_id, false);
    if (!nv_rs_ga10x_sleep_end(g->gpu_id)) {
        dev_err(&g->pdev->dev, "idle sleep: the programs' channels did not come back; the GPU is restarted without them\n");
        WRITE_ONCE(g->notify, true); /* both first: the restart may be done at once */
        WRITE_ONCE(g->restarting, true);
        nv_rs_pm_restart_soon();
        return false;
    }
    return true;
}

/* The GPU was unused twice. Takes the programs' mappings away, and when none of them misses the GPU while its work ends,
 * puts it to sleep. `activity` is from before the look that found it unused: what came since is a use. The caller holds a
 * runtime PM reference and gets it back. */
static void nv_rs_idle_try(struct nv_rs_idle_gpu *g, u64 activity)
{
    struct device *dev = &g->pdev->dev;

    flush_work(&g->resumed);
    g->activity_checked = activity;
    nv_rs_rmapi_pause_user_mappings(g->gpu_id, true);
    msleep(NV_RS_IDLE_SETTLE_MS);
    if (atomic64_read(&g->activity) != activity || READ_ONCE(g->stopping)) {
        nv_rs_idle_undo(g);
        return;
    }
    nv_rs_ga10x_sleep_reserve(g->gpu_id, true);
    /* This also stops the connector poll, which would wait for the GPU while the GPU waits for it. */
    nv_rs_modeset_notify_suspend(g->gpu_id);
    if (nv_rs_ga10x_sleep_quiesce(g->gpu_id) && !nv_rs_idle_look_blockers(g)) {
        g->entered = false;
        WRITE_ONCE(g->sleeping, true);
        nv_rs_pci_pm_lend(g->pci);
        pm_runtime_put_noidle(dev);
        pm_runtime_suspend(dev);
        pm_runtime_get_noresume(dev);
        /* Not by its result: that is -EAGAIN also when the GPU slept and a fault that came meanwhile (a deferred resume)
         * woke it at once. From nv_rs_idle_entered() on, the wake-up cleans up, also when it has to be tried again. */
        if (READ_ONCE(g->entered)) {
            atomic64_inc(&g->sleeps);
            return;
        }
        nv_rs_pci_pm_unlend(g->pci);
        WRITE_ONCE(g->sleeping, false);
    }
    if (nv_rs_idle_undo(g))
        nv_rs_modeset_notify_resume(g->gpu_id);
}

static void nv_rs_idle_attempt(struct nv_rs_idle_gpu *g, u64 activity)
{
    mutex_lock(&nv_rs_idle_attempt_lock);
    nv_rs_idle_try(g, activity);
    mutex_unlock(&nv_rs_idle_attempt_lock);
}

static void nv_rs_idle_queue_look(struct nv_rs_idle_gpu *g)
{
    if (!READ_ONCE(g->stopping))
        queue_delayed_work(system_freezable_wq, &g->look,
                           msecs_to_jiffies(max(READ_ONCE(rtd3_idle_check_ms), 1000u)));
}

static void nv_rs_idle_look_fn(struct work_struct *work)
{
    struct nv_rs_idle_gpu *g = container_of(to_delayed_work(work), struct nv_rs_idle_gpu, look);

    if (READ_ONCE(g->stopping))
        return;
    /* Zero: suspended without a program, by the PM core. A later open wakes it, and it is looked at again then. */
    if (nv_rs_pci_dev_power_get_if_active(g->pdev) > 0) {
        u64 activity = atomic64_read(&g->activity);

        WRITE_ONCE(g->used, activity != g->policy[0]);
        WRITE_ONCE(g->blockers, nv_rs_idle_look_blockers(g));
        if (READ_ONCE(g->notify) && !READ_ONCE(g->restarting) && !(g->blockers & NV_RS_IDLE_BLOCK_UNSUPPORTED))
            nv_rs_idle_resumed(g->pdev, true); /* after a restart that failed, an open started it */
        if (nv_rs_idle_observe(g->policy, activity, g->blockers))
            nv_rs_idle_attempt(g, activity);
        pm_runtime_put_noidle(&g->pdev->dev);
        pm_request_idle(&g->pdev->dev);
    }
    nv_rs_idle_queue_look(g);
}

/* Outside the PM callback, where a task that it waits for could itself wait for the GPU. It has a runtime PM reference from
 * nv_rs_idle_resumed(), because the last program may close the GPU before it runs. */
static void nv_rs_idle_resumed_fn(struct work_struct *work)
{
    struct nv_rs_idle_gpu *g = container_of(work, struct nv_rs_idle_gpu, resumed);

    nv_rs_ga10x_sleep_reserve(g->gpu_id, false); /* what GSP-RM's own save took */
    /* This waits for a wake-up that still runs, and wakes a GPU that came back with the system for the PM core, too. */
    if (nv_rs_pci_power_get(g->pci)) {
        WRITE_ONCE(g->notify, true); /* for the next time that it is back */
    } else {
        /* what the firmware sent during the sleep reached nobody */
        nv_rs_acpi_sync_initial(g->pci);
        nv_rs_acpi_request_dnotifier(g->pci);
        nv_rs_modeset_notify_resume(g->gpu_id);
        nv_rs_pci_power_put_autosuspend(g->pci);
    }
    nv_rs_pci_power_put_autosuspend(g->pci);
}

bool nv_rs_idle_is_sleep(struct pci_dev *pdev)
{
    struct nv_rs_idle_gpu *g = nv_rs_idle_find(pdev);

    return g && READ_ONCE(g->sleeping);
}

/* The restart worker holds this from its look at a GPU until it has acted on it, so no attempt starts meanwhile. */
void nv_rs_idle_restart_lock(void)
{
    mutex_lock(&nv_rs_idle_attempt_lock);
}

void nv_rs_idle_restart_unlock(void)
{
    mutex_unlock(&nv_rs_idle_attempt_lock);
}

/* Whether the restart worker has to act on the GPU: not while it is in an idle sleep that lost nothing. Under
 * nv_rs_idle_restart_lock(), so an attempt cannot begin between this look and the restart. */
bool nv_rs_idle_restart_wanted(struct pci_dev *pdev)
{
    struct nv_rs_idle_gpu *g = nv_rs_idle_find(pdev);

    return !g || !READ_ONCE(g->sleeping) || READ_ONCE(g->restarting);
}

/* The state of the GPU in an idle sleep is lost: it must be restarted, and the restart worker acts on it. */
void nv_rs_idle_restart_due(struct pci_dev *pdev)
{
    struct nv_rs_idle_gpu *g = nv_rs_idle_find(pdev);

    if (g)
        WRITE_ONCE(g->restarting, true);
}

void nv_rs_idle_entered(struct pci_dev *pdev)
{
    struct nv_rs_idle_gpu *g = nv_rs_idle_find(pdev);

    if (g)
        WRITE_ONCE(g->entered, true);
}

/* A call that came and went after the last look for blockers may have left one, and a program that touched a mapping wants
 * the GPU. What comes later waits for the end of the suspend that asks this, or wakes the GPU after it. */
bool nv_rs_idle_was_taken(struct pci_dev *pdev)
{
    struct nv_rs_idle_gpu *g = nv_rs_idle_find(pdev);

    return !g || (u64)atomic64_read(&g->takes) != g->takes_checked ||
           (u64)atomic64_read(&g->activity) != g->activity_checked;
}

void nv_rs_idle_resumed(struct pci_dev *pdev, bool back)
{
    struct nv_rs_idle_gpu *g = nv_rs_idle_find(pdev);

    if (!g)
        return;
    if (READ_ONCE(g->sleeping)) {
        g->failed = 0;
        nv_rs_pci_pm_unlend(g->pci);
        WRITE_ONCE(g->notify, true);
        WRITE_ONCE(g->sleeping, false);
    }
    if (!back)
        WRITE_ONCE(g->restarting, true);
    if (back && READ_ONCE(g->notify)) {
        WRITE_ONCE(g->notify, false);
        nv_rs_pci_power_get_noresume(g->pci); /* the work's */
        if (!queue_work(system_freezable_wq, &g->resumed))
            nv_rs_pci_power_put(g->pci); /* it has one already */
    }
}

/* A failed restart leaves the GPU to the next open, which tries to start it, so calls go on. The KMS module hears of the
 * GPU when a look finds it running. */
void nv_rs_idle_restarted(struct pci_dev *pdev, bool back)
{
    struct nv_rs_idle_gpu *g = nv_rs_idle_find(pdev);

    if (!g)
        return;
    nv_rs_idle_resumed(pdev, back);
    WRITE_ONCE(g->restarting, false);
}

unsigned int nv_rs_idle_wake_failed(struct pci_dev *pdev)
{
    struct nv_rs_idle_gpu *g = nv_rs_idle_find(pdev);

    return g ? ++g->failed : 1;
}

int nv_rs_idle_arm(struct pci_dev *pdev, struct nv_rs_gpu_owner *owner, u32 gpu_id)
{
    struct nv_rs_pci *pci = nv_rs_gpu_owner_pci_get(owner);
    struct nv_rs_idle_gpu *g = NULL;
    unsigned int i;

    if (!pci)
        return -ENODEV;
    down_write(&nv_rs_idle_sem);
    for (i = 0; i < NV_RS_IDLE_GPUS && !g; i++)
        if (!nv_rs_idle_gpus[i].pdev)
            g = &nv_rs_idle_gpus[i];
    if (!g) {
        up_write(&nv_rs_idle_sem);
        nv_rs_pci_put(pci);
        return -ENOSPC;
    }
    memset(g, 0, sizeof(*g));
    g->pci = pci;
    g->gpu_id = gpu_id;
    g->blockers = NV_RS_IDLE_BLOCK_UNSUPPORTED; /* known once GSP-RM runs */
    INIT_DELAYED_WORK(&g->look, nv_rs_idle_look_fn);
    INIT_WORK(&g->resumed, nv_rs_idle_resumed_fn);
    spin_lock_irq(&nv_rs_idle_lock);
    WRITE_ONCE(g->pdev, pdev);
    spin_unlock_irq(&nv_rs_idle_lock);
    atomic_inc(&nv_rs_idle_count);
    nv_rs_idle_queue_look(g);
    up_write(&nv_rs_idle_sem);
    return 0;
}

/* Whoever comes first gives the reference back: the end of the system sleep, or the removal of the GPU. */
static void nv_rs_idle_sleep_release(struct nv_rs_idle_gpu *g)
{
    bool held;

    spin_lock_irq(&nv_rs_idle_lock);
    held = g->sleep_held;
    g->sleep_held = false;
    spin_unlock_irq(&nv_rs_idle_lock);
    if (held)
        nv_rs_pci_power_put_autosuspend(g->pci);
}

void nv_rs_idle_disarm(struct pci_dev *pdev)
{
    struct nv_rs_idle_gpu *g = nv_rs_idle_find(pdev);
    struct nv_rs_pci *pci;

    if (!g)
        return;
    pci = g->pci; /* another GPU may take the slot as soon as it is free */
    down_write(&nv_rs_idle_sem); /* no new user from here on */
    spin_lock_irq(&nv_rs_idle_lock);
    WRITE_ONCE(g->stopping, true);
    spin_unlock_irq(&nv_rs_idle_lock);
    up_write(&nv_rs_idle_sem);
    cancel_delayed_work_sync(&g->look);
    if (cancel_work_sync(&g->resumed))
        nv_rs_pci_power_put(g->pci);
    /* without the semaphore: a user may ask for the GPU again inside its call */
    wait_event(nv_rs_idle_users_wq, atomic_read(&g->users) == 0);
    atomic_dec(&nv_rs_idle_count);
    mutex_lock(&nv_rs_idle_slots_lock);
    nv_rs_idle_sleep_release(g);
    down_write(&nv_rs_idle_sem);
    spin_lock_irq(&nv_rs_idle_lock);
    WRITE_ONCE(g->pdev, NULL);
    spin_unlock_irq(&nv_rs_idle_lock);
    up_write(&nv_rs_idle_sem);
    mutex_unlock(&nv_rs_idle_slots_lock);
    nv_rs_pci_put(pci);
}

/* A GPU that does not come back gives no reference and sets `missed`. One that is gone for good does not: its removal ends
 * the calls for it. */
static u32 nv_rs_idle_take(u32 gpu_id, bool all, bool *missed)
{
    u32 taken = 0;
    unsigned int i;
    int error;

    if (!atomic_read(&nv_rs_idle_count))
        return 0;
    might_sleep();
    down_read(&nv_rs_idle_sem);
    for (i = 0; i < NV_RS_IDLE_GPUS; i++) {
        struct nv_rs_idle_gpu *g = &nv_rs_idle_gpus[i];

        if (!g->pdev || g->stopping || (!all && g->gpu_id != gpu_id))
            continue;
        if (all)
            atomic64_inc(&g->activity);
        /* Suspended without a program, as without rtd3_idle: a call for another GPU leaves it off. */
        if (all && !READ_ONCE(g->sleeping) && !nv_rs_pci_pm_any_open(g->pci))
            continue;
        error = nv_rs_pci_power_get(g->pci);
        if (error) {
            *missed |= error != -ENODEV;
            continue;
        }
        if (nv_rs_ga10x_not_back(g->gpu_id) || READ_ONCE(g->restarting)) /* it has power but lost its state: a release still needs the power */
            *missed = true;
        /* After the reference: a look for blockers that counts this take also sees the reference, or what it left. */
        atomic64_inc_return(&g->takes);
        atomic_inc(&g->users);
        taken |= 1u << i;
    }
    up_read(&nv_rs_idle_sem);
    return taken;
}

u32 nv_rs_idle_get_all(void)
{
    bool missed = false;

    return nv_rs_idle_take(0, true, &missed);
}
EXPORT_SYMBOL(nv_rs_idle_get_all);

u32 nv_rs_idle_get(u32 gpu_id)
{
    bool missed = false;

    return nv_rs_idle_take(gpu_id, false, &missed);
}
EXPORT_SYMBOL(nv_rs_idle_get);

static int nv_rs_idle_take_or_fail(u32 gpu_id, bool all, u32 *taken)
{
    bool missed = false;

    *taken = nv_rs_idle_take(gpu_id, all, &missed);
    if (!missed)
        return 0;
    nv_rs_idle_put_all(*taken);
    *taken = 0;
    return -EIO;
}

/* Fails closed for every open GPU: which of them a call reaches is known only once it is decoded, and much of the RM's
 * own bookkeeping would succeed for a GPU that is off. */
int nv_rs_idle_enter(u32 *taken)
{
    return nv_rs_idle_take_or_fail(0, true, taken);
}
EXPORT_SYMBOL(nv_rs_idle_enter);

int nv_rs_idle_enter_gpu(u32 gpu_id, u32 *taken)
{
    return nv_rs_idle_take_or_fail(gpu_id, false, taken);
}
EXPORT_SYMBOL(nv_rs_idle_enter_gpu);

void nv_rs_idle_put_all(u32 taken)
{
    while (taken) {
        struct nv_rs_idle_gpu *g = &nv_rs_idle_gpus[__ffs(taken)];

        taken &= taken - 1;
        nv_rs_pci_power_put_autosuspend(g->pci);
        if (atomic_dec_and_test(&g->users))
            wake_up_all(&nv_rs_idle_users_wq);
    }
}
EXPORT_SYMBOL(nv_rs_idle_put_all);

void nv_rs_idle_fault(u32 gpu_id)
{
    unsigned long flags;
    unsigned int i;

    spin_lock_irqsave(&nv_rs_idle_lock, flags);
    for (i = 0; i < NV_RS_IDLE_GPUS; i++) {
        struct nv_rs_idle_gpu *g = &nv_rs_idle_gpus[i];

        if (!g->pdev || g->stopping || g->gpu_id != gpu_id)
            continue;
        atomic64_inc(&g->activity);
        pm_request_resume(&g->pdev->dev);
    }
    spin_unlock_irqrestore(&nv_rs_idle_lock, flags);
}

void nv_rs_idle_register_kms_blockers(u32 (*fn)(u32 gpu_id))
{
    mutex_lock(&nv_rs_idle_kms_lock);
    nv_rs_idle_kms_blockers = fn;
    mutex_unlock(&nv_rs_idle_kms_lock);
}
EXPORT_SYMBOL(nv_rs_idle_register_kms_blockers);

/* Turns the references of nv_rs_idle_get_all() into the system sleep's. They are no users: a removal waits for those with
 * the device's lock held, which the PM notifier needs before it can end the sleep. */
static void nv_rs_idle_sleep_hold(u32 taken)
{
    unsigned int i;

    for (i = 0; i < NV_RS_IDLE_GPUS; i++) {
        struct nv_rs_idle_gpu *g = &nv_rs_idle_gpus[i];
        bool hold;

        if (!(taken & (1u << i)))
            continue;
        spin_lock_irq(&nv_rs_idle_lock);
        hold = !g->stopping && !g->sleep_held;
        if (hold)
            g->sleep_held = true;
        spin_unlock_irq(&nv_rs_idle_lock);
        if (!hold)
            nv_rs_idle_put_all(1u << i);
        else if (atomic_dec_and_test(&g->users))
            wake_up_all(&nv_rs_idle_users_wq);
    }
}

void nv_rs_idle_system_sleep(bool begin)
{
    unsigned int i;

    /* One that does not come back is left out: the system sleep has its own way for a GPU that is off already
     * (nv_rs_pm_system_suspend), and refusing would keep the machine awake in a closed bag. */
    if (begin) {
        nv_rs_idle_sleep_hold(nv_rs_idle_get_all());
        mutex_lock(&nv_rs_idle_slots_lock);
        for (i = 0; i < NV_RS_IDLE_GPUS; i++) {
            struct nv_rs_idle_gpu *g = &nv_rs_idle_gpus[i];

            if (!READ_ONCE(g->pdev))
                continue;
            cancel_delayed_work_sync(&g->look); /* it uses the same reservation as the system sleep */
            flush_work(&g->resumed);
        }
        mutex_unlock(&nv_rs_idle_slots_lock);
        return;
    }
    down_read(&nv_rs_idle_sem);
    for (i = 0; i < NV_RS_IDLE_GPUS; i++) {
        struct nv_rs_idle_gpu *g = &nv_rs_idle_gpus[i];

        if (!g->pdev || g->stopping)
            continue;
        if (READ_ONCE(g->sleeping) && !nv_rs_ga10x_asleep(g->gpu_id)) {
            /* it came back with the system */
            nv_rs_idle_resumed(g->pdev, !nv_rs_ga10x_not_back(g->gpu_id));
            pm_request_resume(&g->pdev->dev);
        }
        nv_rs_idle_sleep_release(g);
        nv_rs_idle_queue_look(g);
    }
    up_read(&nv_rs_idle_sem);
}

bool nv_rs_idle_status(u32 gpu_id, struct nv_rs_idle_status *out)
{
    unsigned long flags;
    unsigned int i;
    bool armed = false;

    spin_lock_irqsave(&nv_rs_idle_lock, flags);
    for (i = 0; i < NV_RS_IDLE_GPUS; i++) {
        struct nv_rs_idle_gpu *g = &nv_rs_idle_gpus[i];

        if (!g->pdev || g->gpu_id != gpu_id)
            continue;
        armed = true;
        if (out)
            *out = (struct nv_rs_idle_status){
                .asleep = nv_rs_ga10x_asleep(gpu_id),
                .used = READ_ONCE(g->used),
                .blockers = READ_ONCE(g->blockers),
                .sleeps = atomic64_read(&g->sleeps),
            };
    }
    spin_unlock_irqrestore(&nv_rs_idle_lock, flags);
    return armed;
}

/* A pause does not find a mapping before the kernel has linked it, which is after its mmap() has returned. So on a GPU that
 * can sleep, no page comes before the first fault, which looks for a pause. For mmap(): does not sleep. */
bool nv_rs_idle_maps_by_fault(u32 gpu_id)
{
    return nv_rs_idle_armed(gpu_id) && nv_rs_ga10x_can_sleep(gpu_id);
}

bool nv_rs_idle_armed(u32 gpu_id)
{
    return atomic_read(&nv_rs_idle_count) && nv_rs_idle_status(gpu_id, NULL);
}
#endif
