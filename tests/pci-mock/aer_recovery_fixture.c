// SPDX-License-Identifier: MIT
#include <assert.h>
#include <errno.h>
#include <limits.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>

typedef uint32_t u32;
typedef uint16_t u16;
typedef enum { BOOT_WAIT, RMAPI_WAIT } wait_queue_head_t;
static unsigned long jiffies;
static const wait_queue_head_t boot_wait = BOOT_WAIT, rmapi_wait = RMAPI_WAIT;
static struct {
    wait_queue_head_t queue;
    unsigned long tick;
    u32 state;
} release;
static unsigned int waits;
static u32 quarantine;

#define time_before(a, b) ((long)((a) - (b)) < 0)
#define time_before_eq(a, b) ((long)((a) - (b)) <= 0)

static void advance_to_wakeup(wait_queue_head_t queue, unsigned long expires)
{
    ++waits;
    if (release.queue == queue && time_before_eq(release.tick, expires)) {
        jiffies = release.tick;
        quarantine = release.state;
    } else {
        jiffies = expires;
    }
}

#define wait_event_timeout(queue, ready, remaining) \
    ((ready) || (advance_to_wakeup(queue, jiffies + (remaining)), (ready)))

#include "pci_aer.h"

struct nv_rs_pci { u32 gpu_id; };

u32 nv_rs_gpu_pm_quarantine_state_for_pci(u32 gpu_id, struct nv_rs_pci *lease, bool nonblocking)
{
    assert(nonblocking && gpu_id == lease->gpu_id);
    return quarantine;
}

typedef enum { PCI_ERS_RESULT_DISCONNECT, PCI_ERS_RESULT_NEED_RESET, PCI_ERS_RESULT_RECOVERED } pci_ers_result_t;

struct nv_rs_gpu_owner { bool bus_master; };
struct pci_dev {
    struct nv_rs_gpu_owner owner;
    int dev;
    bool enabled;
};

static struct nv_rs_pci recovery_lease = { .gpu_id = 42 };
static struct pci_dev recovery_device;
static unsigned int master_restores, lease_puts, retained_retries, userd_ready_calls;
static unsigned int revoke_lost_calls, dmabuf_invalidates;

#define PCI_COMMAND 0x04
#define PCI_COMMAND_MASTER 0x0004u
#define U16_MAX ((u16)0xffffu)
#define DECLARE_WAIT_QUEUE_HEAD(name) wait_queue_head_t name = BOOT_WAIT
#define wake_up_all(queue) ((void)(queue))
#define dev_err(...) ((void)0)
#define dev_warn(...) ((void)0)
#define NV_RS_AER_OFFLINE_TIMEOUT_MS 10000u
#define msecs_to_jiffies(ms) (ms)
#define jiffies_to_msecs(j) ((unsigned int)(j))
#define pci_get_drvdata(pdev) (&(pdev)->owner)
#define pci_clear_master(pdev) ((pdev)->owner.bus_master = false)
#define pci_read_config_word(pdev, where, val) \
    (assert((where) == PCI_COMMAND), *(val) = (pdev)->owner.bus_master ? PCI_COMMAND_MASTER : 0u, 0)
#define pci_enable_device_mem(pdev) (assert(!(pdev)->owner.bus_master), (pdev)->enabled = true, 0)
#define pci_is_enabled(pdev) ((pdev)->enabled)
#define pci_disable_device(pdev) (assert(!(pdev)->owner.bus_master), (pdev)->enabled = false)
#define nv_rs_pdev_gpu_id(pdev) (recovery_lease.gpu_id)
#define nv_rs_gpu_owner_aer_drain_ok(owner) (assert(owner), true)
#define nv_rs_aer_access_closed(owner) (assert(owner), false)
static unsigned int diagnostic_timeout;
#define nv_rs_gpu_owner_wait_diagnostic_open(owner, timeout) \
    (assert(owner), diagnostic_timeout = (timeout), true)
static bool lease_available = true;
#define nv_rs_gpu_owner_pci_get(owner) (assert(owner), lease_available ? &recovery_lease : NULL)
#define nv_rs_gpu_pm_retry_retained_cleanup(gpu_id) (assert((gpu_id) == recovery_lease.gpu_id), ++retained_retries)
#define nv_rs_pci_revoke_bus_master_for_suspend(lease) ((void)(lease))
#define nv_rs_pci_put(lease) (assert((lease) == &recovery_lease), ++lease_puts)
#define nv_rs_gpu_owner_state(owner) (owner)
#define nv_rs_gpu_is_diagnostic_only(gpu) (assert(gpu), false)
#define nv_rs_gpu_pm_verify_alive(gpu) (assert(gpu), 0)
#define nv_rs_pci_is_suspend_dma_revoked(lease) false
#define nv_rs_gpu_owner_runtime_stop_bounded(owner, timeout) ((void)(owner), (void)(timeout), true)
#define nv_rs_rmapi_runtime_retirement_pending(gpu_id, check) ((void)(gpu_id), (void)(check), false)
#define nv_rs_pci_is_aer_mmio_blocked(lease) ((void)(lease), false)
#define nv_rs_pci_set_aer_mmio_blocked(lease, blocked) ((void)(lease), (void)(blocked))
#define nv_rs_rmapi_aer_finish_retirement(lease, gpu_id, timeout) ((void)(lease), (void)(gpu_id), (void)(timeout), true)
#define nv_rs_pci_close_access(lease) ((void)(lease))
#define nv_rs_pci_aer_quiesce_until(lease, hard, deadline) ((void)(lease), (void)(hard), (void)(deadline), true)
#define nv_rs_pci_clear_suspend_dma_revoked(lease) ((void)(lease), false)
#define nv_rs_pci_aer_restore_bus_master(lease) (++master_restores, recovery_device.owner.bus_master = true, 0)
#define nv_rs_rmapi_engine_events_later() ((void)0)
#define nv_rs_rmapi_runtime_userd_ready(gpu_id, verified) \
    (assert((gpu_id) == recovery_lease.gpu_id && (verified)), ++userd_ready_calls)
#define nv_rs_rmapi_schedule_revoke_lost(gpu_id) (assert((gpu_id) == recovery_lease.gpu_id), ++revoke_lost_calls)
#define nv_rs_dmabuf_invalidate_pdev_nowait(pdev) (assert((pdev) == &recovery_device), ++dmabuf_invalidates)
static pci_ers_result_t nv_rs_aer_disconnect(struct pci_dev *pdev, struct nv_rs_gpu_owner *owner, u32 gpu_id)
{
    (void)owner;
    nv_rs_rmapi_schedule_revoke_lost(gpu_id);
    nv_rs_dmabuf_invalidate_pdev_nowait(pdev);
    return PCI_ERS_RESULT_DISCONNECT;
}

#include "aer_callbacks.inc"

static void test_aer_callbacks(void)
{
    jiffies = 100;
    quarantine = NV_RS_PM_QUARANTINE_PERMANENT;
    recovery_device.owner.bus_master = true;
    lease_puts = master_restores = retained_retries = revoke_lost_calls = dmabuf_invalidates = 0;
    assert(nv_rs_aer_slot_reset(&recovery_device) == PCI_ERS_RESULT_DISCONNECT);
    assert(diagnostic_timeout == 10000);
    assert(jiffies == 100 && !recovery_device.owner.bus_master && master_restores == 0 &&
           lease_puts == 1 && retained_retries == 1 && revoke_lost_calls == 1 && dmabuf_invalidates == 1);
    puts("PCI AER slot reset: permanent quarantine disconnects without waiting or restoring Bus Master");

    jiffies = 100;
    quarantine = NV_RS_PM_QUARANTINE_BOOT_IN_PROGRESS;
    release.queue = BOOT_WAIT;
    release.tick = 10200;
    release.state = NV_RS_PM_QUARANTINE_NONE;
    recovery_device.owner.bus_master = true;
    lease_puts = master_restores = 0;
    assert(nv_rs_aer_slot_reset(&recovery_device) == PCI_ERS_RESULT_DISCONNECT);
    assert(jiffies == 10100 && !recovery_device.owner.bus_master && master_restores == 0 && lease_puts == 1);

    jiffies = 100;
    quarantine = NV_RS_PM_QUARANTINE_BOOT_IN_PROGRESS;
    release.queue = BOOT_WAIT;
    release.tick = 500;
    release.state = NV_RS_PM_QUARANTINE_NONE;
    recovery_device.owner.bus_master = true;
    lease_puts = master_restores = userd_ready_calls = 0;
    assert(nv_rs_aer_slot_reset(&recovery_device) == PCI_ERS_RESULT_RECOVERED);
    assert(jiffies == 500 && recovery_device.owner.bus_master && master_restores == 1 &&
           lease_puts == 1 && userd_ready_calls == 1);
    puts("PCI AER slot reset: boot-in-progress wait enforces deadline and recovers on wakeup");

    /* Pre-enable !lease path clears Bus Master without dropping probe's pci_enable_device_mem ref. */
    lease_available = false;
    recovery_device.enabled = true;
    recovery_device.owner.bus_master = true;
    lease_puts = master_restores = 0;
    assert(nv_rs_aer_slot_reset(&recovery_device) == PCI_ERS_RESULT_DISCONNECT);
    assert(recovery_device.enabled && !recovery_device.owner.bus_master && lease_puts == 0 && master_restores == 0);
    lease_available = true;
}

int main(void)
{
    struct nv_rs_pci lease = { .gpu_id = 1 };
    wait_queue_head_t boot = boot_wait, rmapi = rmapi_wait;
    unsigned long deadline = 10;

    quarantine = NV_RS_PM_QUARANTINE_UNCONFIRMED;
    release.queue = RMAPI_WAIT;
    release.tick = 2;
    release.state = NV_RS_PM_QUARANTINE_NONE;
    for (unsigned int i = 0; i < 3; ++i) {
        assert(nv_rs_aer_wait_quarantine(lease.gpu_id, &lease, deadline, &boot, &rmapi) ==
               NV_RS_PM_QUARANTINE_NONE);
        assert(jiffies == release.tick && waits == i + 1);
        quarantine = NV_RS_PM_QUARANTINE_UNCONFIRMED;
        release.tick += 2;
    }

    /* Normal timeout: a pending state waits up to the deadline, then fails closed to UNCONFIRMED. */
    release.tick = deadline;
    release.state = NV_RS_PM_QUARANTINE_UNCONFIRMED;
    assert(nv_rs_aer_wait_quarantine(lease.gpu_id, &lease, deadline, &boot, &rmapi) ==
           NV_RS_PM_QUARANTINE_UNCONFIRMED);
    assert(jiffies == deadline && waits == 4);

    /* Expired deadline on entry (jiffies already at the deadline) still samples live state without sleeping:
     * NONE and PERMANENT are preserved, while pending states fail closed to UNCONFIRMED. */
    quarantine = NV_RS_PM_QUARANTINE_UNCONFIRMED;
    assert(nv_rs_aer_wait_quarantine(lease.gpu_id, &lease, deadline, &boot, &rmapi) ==
           NV_RS_PM_QUARANTINE_UNCONFIRMED);
    assert(jiffies == deadline && waits == 4);

    quarantine = NV_RS_PM_QUARANTINE_NONE;
    assert(nv_rs_aer_wait_quarantine(lease.gpu_id, &lease, deadline, &boot, &rmapi) ==
           NV_RS_PM_QUARANTINE_NONE);
    quarantine = NV_RS_PM_QUARANTINE_PERMANENT;
    assert(nv_rs_aer_wait_quarantine(lease.gpu_id, &lease, deadline, &boot, &rmapi) ==
           NV_RS_PM_QUARANTINE_PERMANENT);
    quarantine = NV_RS_PM_QUARANTINE_BOOT_IN_PROGRESS;
    assert(nv_rs_aer_wait_quarantine(lease.gpu_id, &lease, deadline, &boot, &rmapi) ==
           NV_RS_PM_QUARANTINE_UNCONFIRMED);
    assert(waits == 4);

    deadline += 10;
    quarantine = NV_RS_PM_QUARANTINE_BOOT_IN_PROGRESS;
    release.queue = BOOT_WAIT;
    release.tick = jiffies + 1;
    release.state = NV_RS_PM_QUARANTINE_PERMANENT;
    assert(nv_rs_aer_wait_quarantine(lease.gpu_id, &lease, deadline, &boot, &rmapi) ==
           NV_RS_PM_QUARANTINE_PERMANENT);
    assert(jiffies == release.tick && waits == 5);

    /* NULL rmapi_wait fails closed as UNCONFIRMED without sleeping. */
    quarantine = NV_RS_PM_QUARANTINE_UNCONFIRMED;
    assert(nv_rs_aer_wait_quarantine(lease.gpu_id, &lease, deadline, &boot, NULL) ==
           NV_RS_PM_QUARANTINE_UNCONFIRMED);
    assert(waits == 5);

    /* jiffies wrap-around across ULONG_MAX. */
    jiffies = ULONG_MAX - 5;
    deadline = jiffies + 10;
    quarantine = NV_RS_PM_QUARANTINE_BOOT_IN_PROGRESS;
    release.queue = BOOT_WAIT;
    release.tick = jiffies + 7;
    release.state = NV_RS_PM_QUARANTINE_NONE;
    assert(nv_rs_aer_wait_quarantine(lease.gpu_id, &lease, deadline, &boot, &rmapi) ==
           NV_RS_PM_QUARANTINE_NONE);
    assert(jiffies == release.tick && waits == 6);
    puts("PCI AER quarantine: 7 cases passed");
    test_aer_callbacks();
}
