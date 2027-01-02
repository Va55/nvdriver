// SPDX-License-Identifier: LicenseRef-MITNC-1.1
/* Opt-in ownership path. A bound PCI device is not a CUDA-ready GPU. */
#include <linux/pci.h>
#include <linux/ctype.h>
#include <linux/delay.h>
#include <linux/jiffies.h>
#include <linux/kernel.h>
#include <linux/limits.h>
#include <linux/list.h>
#include <linux/pm.h>
#include <linux/pm_runtime.h>
#include <linux/power_supply.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/string.h>
#include <linux/suspend.h>
#include <linux/sysfs.h>
#include <linux/wait.h>
#include <linux/workqueue.h>
#include "dma_adapter.h"
#include "dmabuf_p2p.h"
#include "pci_adapter.h"
#include "nv_rs_pci_id.h"
#ifdef KBUILD_MODNAME
#define nv_rs_sysfs_emit(buf, fmt, ...) scnprintf((buf), PAGE_SIZE, fmt, ##__VA_ARGS__)
#else
#define nv_rs_sysfs_emit(buf, fmt, ...) sysfs_emit((buf), fmt, ##__VA_ARGS__)
#endif
static struct pci_driver nv_rs_driver;
#include "pci_driver.h"
#include "pci_aer.h"
#include "entry_gate.h"
#include "idle_power.h"
#include "platform_driver.h"
#include "sriov_reveal.h"
#include "gpu_owner.h"
#include "rmapi_node.h"
#include "gsp_log_adapter.h"
#include "hwmon_adapter.h"
#include "acpi_power_adapter.h"
#include "modeset_iface_exports.h"
#include "uvm_node.h"
#include "dmabuf_p2p.h"
extern bool nv_rs_pci_admitted(u8 class, u32 subclass, u16 vendor, u16 device,
                               u16 subvendor, u16 subdevice, bool named);
extern int nv_rs_gpu_pm_suspend_begin(void *storage, u32 action,
                                      bool runtime_was_active, u32 *out_gpu_id);
extern void nv_rs_gpu_pm_suspend_rollback(void *storage);
extern int nv_rs_gpu_pm_resume_begin(void *storage, u32 *out_flags,
                                     u32 *out_gpu_id);
extern void nv_rs_gpu_pm_system_slept(void *storage);
extern void nv_rs_gpu_pm_resume_finish(void *storage);
extern void nv_rs_gpu_pm_resume_fail(void *storage);
extern bool nv_rs_gpu_pm_is_suspended(const void *storage);
extern bool nv_rs_gpu_pm_is_runtime_suspended(const void *storage);
extern bool nv_rs_gpu_pm_has_resume_failed(const void *storage);
extern u32 nv_rs_gpu_pm_resume_count(const void *storage);
extern bool nv_rs_gpu_is_diagnostic_only(const void *storage);
extern u32 nv_rs_gpu_chip_id(const void *storage);
extern int nv_rs_gpu_pm_runtime_suspend(void *storage, bool runtime_was_active,
                                        const bool *worker_parked);
extern int nv_rs_gpu_pm_runtime_resume_begin(void *storage, u32 *out_flags);
extern void nv_rs_gpu_pm_runtime_resume_finish(void *storage);
extern int nv_rs_gpu_pm_verify_alive(void *storage);
extern bool nv_rs_ga10x_gsp_alive(u32 gpu_id);
extern void nv_rs_ga10x_sleep_perf_boosts(u32 gpu_id, bool asleep);
extern bool nv_rs_ga10x_sleep_quiesce(u32 gpu_id);
extern bool nv_rs_ga10x_sleep_supported(u32 gpu_id);
extern bool nv_rs_ga10x_sleep_end(u32 gpu_id);
extern void nv_rs_ga10x_sleep_reserve(u32 gpu_id, bool reserve);
extern bool nv_rs_ga10x_sleep_outgrown(u32 gpu_id);
extern int nv_rs_ga10x_sleep_save(u32 gpu_id, bool hibernate);
extern int nv_rs_ga10x_sleep_restore(u32 gpu_id, bool powered);
extern void nv_rs_ga10x_sleep_discard(u32 gpu_id);
extern bool nv_rs_ga10x_asleep(u32 gpu_id);
extern int nv_rs_gpu_pm_suspend_cleanup(u32 gpu_id, bool removing);
extern void nv_rs_gpu_pm_mark_suspend_teardown_skipped(u32 gpu_id);
extern void nv_rs_gpu_pm_forget_heap_zero(u32 gpu_id);
extern u32 nv_rs_gpu_pm_quarantine_state(u32 gpu_id);
extern bool nv_rs_rmapi_runtime_retirement_pending(u32 gpu_id, bool allow_frozen_defer);
extern bool nv_rs_rmapi_aer_finish_retirement(struct nv_rs_pci *lease, u32 gpu_id,
                                              unsigned int timeout_ms);
extern int nv_rs_gpu_pm_retry_retained_cleanup(u32 gpu_id);
extern void nv_rs_modeset_notify_suspend(u32 gpu_id);
extern void nv_rs_modeset_notify_resume(u32 gpu_id);
/* stock divergence SD-5223: non-GPL PM/SR-IOV/FLR fallbacks. */
#if defined(CONFIG_PM) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_PM_RUNTIME))
static void nv_rs_pm_queue_modeset_resume(struct nv_rs_gpu_owner *owner);
#endif

#define NV_RS_PM_ACTION_HIBERNATE 0u
#define NV_RS_PM_ACTION_STANDBY   1u
#define NV_RS_PM_RESUME_RESTART_RUNTIME (1u << 1)
#define NV_RS_PM_RESUME_FROM_SYSTEM     (1u << 2)
/* The modeset module asks before it hands out memory: what a program maps on such a GPU is never freed (stock
 * divergence SD-182). BOOT_IN_PROGRESS, in which frees are refused too, normally passes and refuses no buffer. */
bool nv_rs_modeset_gpu_quarantined(u32 gpu_id);
bool nv_rs_modeset_gpu_quarantined(u32 gpu_id)
{
    return nv_rs_gpu_pm_quarantine_state(gpu_id) == NV_RS_PM_QUARANTINE_PERMANENT;
}
#ifdef NV_RS_PCI_TEST_EDU
static char *pci_target = "";
#else
static char *pci_target = "*";
#endif
module_param(pci_target, charp, 0400);
MODULE_PARM_DESC(pci_target, "Explicit BDF (or comma-separated BDF list, or * [default]) for ownership/bring-up; empty acquires no GPUs");
/* stock divergence SD-83: opt-in, and only while no client has the GPU open. */
static bool rtd3_enable = false;
module_param(rtd3_enable, bool, 0444);
MODULE_PARM_DESC(rtd3_enable, "Opt-in runtime PM (RTD3 / D3cold) autosuspend for mobile dGPUs (default: 0)");
static unsigned int rtd3_delay_ms = 500;
module_param(rtd3_delay_ms, uint, 0444);
MODULE_PARM_DESC(rtd3_delay_ms, "RTD3 autosuspend idle delay in ms when rtd3_enable=1 (default: 500)");
/* stock divergence SD-83 */
static bool rtd3_idle;
module_param(rtd3_idle, bool, 0444);
MODULE_PARM_DESC(rtd3_idle, "With rtd3_enable=1: also power a GPU off that programs have open but do not use, and keep their state in system memory meanwhile (GB20x with 580, AD10x with 615; experimental; default: 0)");

/* stock divergence SD-170 */
static int s2idle_keep_gpu;
module_param(s2idle_keep_gpu, int, 0644);
MODULE_PARM_DESC(s2idle_keep_gpu, "Leave the GPU powered during suspend-to-idle, so the programs on it survive: 1 = on AC power if a CUDA program uses it, 2 = whatever uses it, and refuse S3 (default: 0)");
/* stock divergence SD-190 */
static int sleep_save_vram;
/* It was a bool, so the bare name and the letters of a bool still work. A bool that began with a digit was read by that
 * digit alone ("02" was off): only 0, 1 and 2 themselves are taken, or an old setting could turn on more than it did. */
static int nv_rs_sleep_save_vram_set(const char *val, const struct kernel_param *kp)
{
    int mode = 1;

    if (val && isdigit(*val)) {
        mode = *val - '0';
        if (mode > 2 || (val[1] && strcmp(val + 1, "\n")))
            return -EINVAL;
    } else if (val) {
        bool on;
        int error = kstrtobool(val, &on);

        if (error)
            return error;
        mode = on;
    }
    WRITE_ONCE(*(int *)kp->arg, mode);
    return 0;
}
static const struct kernel_param_ops nv_rs_sleep_save_vram_ops = {
    .flags = KERNEL_PARAM_OPS_FL_NOARG,
    .set = nv_rs_sleep_save_vram_set,
    .get = param_get_int,
};
module_param_cb(sleep_save_vram, &nv_rs_sleep_save_vram_ops, &sleep_save_vram, 0644);
MODULE_PARM_DESC(sleep_save_vram, "Save the video memory and the GSP-RM state of a GPU to system memory during suspend and hibernation, so the programs on it survive: 1 = if a CUDA program uses it, 2 = whatever uses it (GB20x with 580, AD10x with 615; experimental; default: 0)");

static inline bool nv_rs_rtd3_active(void)
{
/* stock divergence SD-5223: non-GPL PM/SR-IOV/FLR fallbacks. */
#if defined(CONFIG_PM) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_PM_RUNTIME))
    return rtd3_enable && rtd3_delay_ms <= (unsigned int)INT_MAX;
#else
    return false;
#endif
}

static u32 nv_rs_pdev_gpu_id(struct pci_dev *pdev)
{
    if (!pdev || !pdev->bus)
        return 0;
    return nv_rs_pci_dev_id32(pdev);
}

static bool nv_rs_pci_target_matches(const char *target, const char *bdf)
{
    size_t bdf_len;
    const char *p;

    if (!target || !target[0] || !bdf)
        return false;
    if (target[0] == '*' && target[1] == '\0')
        return true;
    bdf_len = strlen(bdf);
    p = target;
    while (*p) {
        const char *comma = strchr(p, ',');
        size_t tok_len = comma ? (size_t)(comma - p) : strlen(p);
        if (tok_len == bdf_len && strncmp(p, bdf, bdf_len) == 0)
            return true;
        if (!comma)
            break;
        p = comma + 1;
    }
    return false;
}
/* Register reads for the RM API device node: the locked BAR0 read of the PCI lease. The
 * node only reads (rmapi_node.h); the lease reference taken at probe is dropped by it. */
static int nv_rs_pci_rmapi_read32(void *cookie, u64 offset, u32 *value)
{
    return nv_rs_pci_read32(cookie, offset, value);
}
static void nv_rs_pci_rmapi_release(void *cookie)
{
    nv_rs_pci_put(cookie);
}
#if defined(CONFIG_PCI_IOV) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_SRIOV))
static struct pci_driver nv_rs_driver;
static struct workqueue_struct *nv_rs_sriov_wq;
static DEFINE_MUTEX(nv_rs_sriov_guard_lock);
static LIST_HEAD(nv_rs_sriov_disabling_list);
static DECLARE_WAIT_QUEUE_HEAD(nv_rs_sriov_drain_wq);

struct nv_rs_sriov_disable_work {
    struct delayed_work dwork;
    struct list_head node;
    struct pci_dev *pdev;
};

static bool nv_rs_sriov_disabling_empty(void)
{
    bool empty;

    mutex_lock(&nv_rs_sriov_guard_lock);
    empty = list_empty(&nv_rs_sriov_disabling_list);
    mutex_unlock(&nv_rs_sriov_guard_lock);
    return empty;
}

static void nv_rs_sriov_drain_and_destroy_wq(void)
{
    if (!nv_rs_sriov_wq)
        return;
    /* Wait for all tracked deferred VF teardowns (including any armed 10 ms
     * delayed_work retry timers) to complete and unlink themselves before
     * calling destroy_workqueue(), since destroy_workqueue() on Linux 6.6
     * does not drain timer-pending delayed work. */
    wait_event(nv_rs_sriov_drain_wq, nv_rs_sriov_disabling_empty());
    destroy_workqueue(nv_rs_sriov_wq);
    nv_rs_sriov_wq = NULL;
}

static bool nv_rs_sriov_teardown_pending(const struct pci_dev *pdev)
{
    struct nv_rs_sriov_disable_work *dw;
    bool pending = false;

    mutex_lock(&nv_rs_sriov_guard_lock);
    list_for_each_entry(dw, &nv_rs_sriov_disabling_list, node) {
        if (dw->pdev == pdev) {
            pending = true;
            break;
        }
    }
    mutex_unlock(&nv_rs_sriov_guard_lock);
    return pending;
}
#endif

static int nv_rs_probe(struct pci_dev *pdev, const struct pci_device_id *id)
{
    struct nv_rs_gpu_owner *owner;
    struct nv_rs_pci *lease;
    struct nv_rs_probe_info info;
    bool worker_gv100;
    int error, hwmon_error;
    (void)id;
    if (!nv_rs_pci_target_matches(pci_target, pci_name(pdev))) return -ENODEV;
#if defined(CONFIG_PCI_IOV) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_SRIOV))
    if (nv_rs_sriov_teardown_pending(pdev)) {
        dev_info(&pdev->dev,
                 "deferring PF probe while prior deferred SR-IOV teardown is in progress\n");
        return -EBUSY;
    }
#endif
    if (!nv_rs_pci_admitted((pdev->class >> 16) & 0xff,
            (pdev->class >> 8) & 0xff, pdev->vendor, pdev->device,
            pdev->subsystem_vendor, pdev->subsystem_device,
            strcmp(pci_target, "*") != 0)) {
        dev_info(&pdev->dev,
                 "nvdriver: pci_admitted rejected class=0x%02x subclass=0x%02x vendor=0x%04x device=0x%04x subsys=0x%04x:0x%04x\n",
                 (pdev->class >> 16) & 0xff, (pdev->class >> 8) & 0xff,
                 pdev->vendor, pdev->device,
                 pdev->subsystem_vendor, pdev->subsystem_device);
        return -ENODEV;
    }
    /* Stock 580.178.04 nv_pci_probe ignores VFs unless built as a vGPU host. A VF shares
     * its PF's bus, and often its slot: the GPU ID, which leaves out the function. */
    if (pdev->is_virtfn) {
        dev_info(&pdev->dev, "nvdriver: ignoring probe of SR-IOV virtual function\n");
        return -ENODEV;
    }
    error = nv_rs_pci_open(pdev, &lease);
    if (error) return error;
    nv_rs_sriov_maybe_unhide_msix(pdev);
#if defined(CONFIG_PCI_IOV) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_SRIOV))
    if (nv_rs_sriov_is_armed() && nv_rs_sriov_is_target_dev(pdev) && !pdev->is_physfn) {
        dev_warn(&pdev->dev,
                 "sriov_reveal: SR-IOV is uninitialized on this device (is_physfn=0); "
                 "verify hardware support and follow the approved SR-IOV bring-up procedure before enabling VFs\n");
    }
#endif
    error = nv_rs_pci_read32(lease, 0, &info.boot0);
    if (error) goto fail_lease;
    error = nv_rs_pci_read32(lease, 4, &info.boot1);
    if (error) goto fail_lease;
    error = nv_rs_pci_read32(lease, 0xa00, &info.boot42);
    if (error) goto fail_lease;
    if (info.boot0 == U32_MAX || info.boot42 == U32_MAX ||
        (info.boot0 >> 20) == 0xbadU || (info.boot42 >> 20) == 0xbadU) {
        error = -ENODEV; goto fail_lease;
    }
    info.vendor = pdev->vendor; info.device = pdev->device;
    info.subvendor = pdev->subsystem_vendor; info.subdevice = pdev->subsystem_device;
    error = nv_rs_dmabuf_register_block_pdev(pdev);
    if (error) goto fail_lease;
    error = nv_rs_gpu_owner_create(lease, &info, &owner);
    if (error) {
        nv_rs_dmabuf_unregister_block_pdev(pdev);
        /* Nothing else says why the GPU stays unbound, e.g. -19 for a PCI ID not in the product table. */
        dev_warn(&pdev->dev, "nvdriver: GPU %04x:%04x (subsystem %04x:%04x, boot0 0x%08x) not bound: error %d\n",
                 info.vendor, info.device, info.subvendor, info.subdevice, info.boot0, error);
        goto fail_lease;
    }
    if (nv_rs_acpi_power_register(pdev) < 0)
        dev_warn(&pdev->dev, "failed to register ACPI power notifier\n");
    error = nv_rs_gpu_owner_register_open(owner);
    if (error) {
        nv_rs_acpi_power_unregister(pdev);
        nv_rs_gpu_owner_remove(owner);
        nv_rs_dmabuf_unregister_block_pdev(pdev);
        return error;
    }
    pci_set_drvdata(pdev, owner);
    nv_rs_modeset_dma_note_gpu_probe(pdev, nv_rs_pdev_gpu_id(pdev),
                                     nv_rs_gpu_owner_session_id(owner));
#if defined(CONFIG_PM_SLEEP) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_PM_RUNTIME))
    /* Honor nv_rs_pmops_prepare()'s return value in pci_pm_prepare() so a
     * failed system resume can disable direct_complete while cleanly
     * runtime-suspended GPUs still preserve direct_complete. */
    dev_pm_set_driver_flags(&pdev->dev, DPM_FLAG_SMART_PREPARE);
#endif
    /* Publishing the RM owner admits first open. Its worker may reach
     * readiness before probe continues, so give that callback its slot now. */
    worker_gv100 = nv_rs_hwmon_uses_worker_gv100(pdev->vendor, pdev->device);
    if (worker_gv100)
        hwmon_error = nv_rs_hwmon_register(pdev);
    /* RM API inventory (NV_ESC_CARD_INFO, probed ids). Failure only hides the GPU there. */
    error = nv_rs_rmapi_node_gpu_add_owned(pdev, info.boot0, owner);
    if (error < 0)
        dev_warn(&pdev->dev, "not listed on the RM API control node (%d)\n", error);
    else {
        nv_rs_gpu_owner_set_rm_minor(owner, error);
        if (nv_rs_pci_get(lease) &&
            nv_rs_rmapi_node_gpu_reader(pdev, nv_rs_pci_rmapi_read32, nv_rs_pci_rmapi_release, lease))
            nv_rs_pci_put(lease);
        nv_rs_rmapi_node_gpu_runtime(pdev, owner);
    }
    if (!worker_gv100)
        hwmon_error = nv_rs_hwmon_register(pdev);
    if (hwmon_error == 0)
        nv_rs_rmapi_hwmon_registered(nv_rs_pdev_gpu_id(pdev));
    if (hwmon_error < 0)
        dev_warn(&pdev->dev, "failed to register /sys/class/hwmon sensor node\n");
    nv_rs_gsp_log_register(pdev, nv_rs_pdev_gpu_id(pdev));
    dev_info(&pdev->dev,
             nv_rs_runtime_engines()
                 ? "Rust PCI/DMA preparation complete; runtime engines armed for first open\n"
                 : "Rust PCI/DMA preparation complete; runtime_engines=0 (engine initialization and CUDA disabled)\n");
/* stock divergence SD-5223: non-GPL PM/SR-IOV/FLR fallbacks. */
#if defined(CONFIG_PM) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_PM_RUNTIME))
    /* Without rtd3_enable runtime PM stays off: probe keeps local_pci_probe's usage reference and
     * never allows runtime PM. A runtime suspend forgets the client heap zero, so RTD3 re-zeroes
     * the whole heap (~95 GiB on GB202) per resume. */
    if (nv_rs_rtd3_active()) {
        nv_rs_rmapi_set_rtd3_enabled(nv_rs_pdev_gpu_id(pdev), true);
        pm_runtime_set_autosuspend_delay(&pdev->dev, (int)rtd3_delay_ms);
        pm_runtime_use_autosuspend(&pdev->dev);
        pm_runtime_mark_last_busy(&pdev->dev);
        pm_runtime_allow(&pdev->dev);
        pm_runtime_put_autosuspend(&pdev->dev);
        dev_info(&pdev->dev, "RTD3 runtime PM armed (autosuspend=%u ms, d3cold_allowed=%u)\n",
                 rtd3_delay_ms, pdev->d3cold_allowed ? 1u : 0u);
        if (rtd3_idle) {
            error = nv_rs_idle_arm(pdev, owner, nv_rs_pdev_gpu_id(pdev));
            if (error)
                dev_warn(&pdev->dev, "rtd3_idle=1: no idle sleep (%d)\n", error);
        }
    } else if (rtd3_enable) {
        dev_warn(&pdev->dev,
                 "invalid rtd3_delay_ms=%u (> INT_MAX); leaving RTD3 runtime PM disabled\n",
                 rtd3_delay_ms);
    }
#endif
    return 0;
fail_lease:
    nv_rs_pci_mark_removed(lease);
    nv_rs_pci_put(lease);
    return error;
}
#if defined(CONFIG_PCI_IOV) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_SRIOV))
static void nv_rs_sriov_disable_work_fn(struct work_struct *work)
{
    struct nv_rs_sriov_disable_work *dw =
        container_of(to_delayed_work(work), struct nv_rs_sriov_disable_work, dwork);
    struct pci_dev *pdev = dw->pdev;
    bool should_disable;

    /* Acquire device_lock without blocking so we never stall the workqueue or
     * ABBA-deadlock with concurrent PF removal (pci_rescan_remove_lock ->
     * device_lock). If device_lock is busy (e.g., nv_rs_remove() is still
     * unwinding inside device_release_driver() after clearing pdev->driver),
     * requeue this work item and keep dw->node on nv_rs_sriov_disabling_list
     * until we acquire device_lock and decide whether disable is needed.
     * Never hold device_lock across pci_disable_sriov()/sriov_del_vfs(). */
    if (!device_trylock(&pdev->dev)) {
        queue_delayed_work(nv_rs_sriov_wq, &dw->dwork, msecs_to_jiffies(10));
        return;
    }

    should_disable = !pdev->driver && pdev->is_physfn && pci_num_vf(pdev) > 0;
    device_unlock(&pdev->dev);

    if (should_disable) {
        if (pci_vfs_assigned(pdev)) {
            dev_warn(&pdev->dev,
                     "leaving %d assigned SR-IOV VF(s) enabled after PF unbind\n",
                     pci_num_vf(pdev));
        } else {
            pci_disable_sriov(pdev);
        }
    }

    mutex_lock(&nv_rs_sriov_guard_lock);
    list_del(&dw->node);
    mutex_unlock(&nv_rs_sriov_guard_lock);
    wake_up_all(&nv_rs_sriov_drain_wq);

    pci_dev_put(pdev);
    kfree(dw);
}
#endif

static void nv_rs_remove(struct pci_dev *pdev)
{
    struct nv_rs_gpu_owner *owner = pci_get_drvdata(pdev);
    int rmapi_stop_err = 0;
    bool rmapi_runtime_stopped = false;

    /* A GPU unplugged during system sleep gets no resume callback: without this its closed gate would never open. */
    nv_rs_gate_open(&pdev->dev);
    if (!owner) return;
/* stock divergence SD-5223: non-GPL PM/SR-IOV/FLR fallbacks. */
#if defined(CONFIG_PM) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_PM_RUNTIME))
    if (nv_rs_rtd3_active()) {
        pm_runtime_get_sync(&pdev->dev);
        nv_rs_idle_disarm(pdev);
        pm_runtime_forbid(&pdev->dev);
        pm_runtime_dont_use_autosuspend(&pdev->dev);
    }
#endif
#if defined(CONFIG_PCI_IOV) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_SRIOV))
    if (pdev->is_physfn && pci_num_vf(pdev) > 0) {
        if (pci_vfs_assigned(pdev)) {
            dev_warn(&pdev->dev,
                     "removing PF with %d assigned VFs enabled; leaving assigned VFs intact\n",
                     pci_num_vf(pdev));
        } else if (nv_rs_sriov_wq) {
            /* Defer pci_disable_sriov() to nv_rs_sriov_wq while recording pdev on
             * nv_rs_sriov_disabling_list BEFORE returning so rebind cannot race
             * teardown and neither .remove() nor the worker holds device_lock
             * across pci_disable_sriov()/sriov_del_vfs(). */
            struct nv_rs_sriov_disable_work *dw = kzalloc(sizeof(*dw), GFP_KERNEL);
            if (dw) {
                INIT_DELAYED_WORK(&dw->dwork, nv_rs_sriov_disable_work_fn);
                INIT_LIST_HEAD(&dw->node);
                dw->pdev = pci_dev_get(pdev);
                mutex_lock(&nv_rs_sriov_guard_lock);
                list_add_tail(&dw->node, &nv_rs_sriov_disabling_list);
                queue_delayed_work(nv_rs_sriov_wq, &dw->dwork, 0);
                mutex_unlock(&nv_rs_sriov_guard_lock);
            } else {
                dev_warn(&pdev->dev,
                         "failed to queue deferred SR-IOV disable for %d unassigned VFs; disable via sriov_numvfs=0 after rebind\n",
                         pci_num_vf(pdev));
            }
        }
    }
#endif
    /* No engines/IRQs are active during current preparation. Future runtime
     * must quiesce them before this final driver-reference handoff. */
    nv_rs_open_trace("remove-enter");
    nv_rs_acpi_power_unregister(pdev);
    nv_rs_hwmon_unregister(pdev);
    nv_rs_gsp_log_unregister(pdev);
    /* Block new diagnostic /dev/nvidia-rs-<bdf> opens and join any in-flight
     * diagnostic open before tearing down RMAPI/GA10x state so a diagnostic
     * open in BOOTING cannot publish ACTIVE via LeaveActive after ga10x::end. */
    nv_rs_gpu_owner_unregister_open(owner);
    /* Removed while it sleeps: drops what was saved, so that the teardown below finds the GPU. */
    if (nv_rs_ga10x_asleep(nv_rs_pdev_gpu_id(pdev)))
        (void)nv_rs_ga10x_sleep_restore(nv_rs_pdev_gpu_id(pdev), false);
    nv_rs_ga10x_sleep_reserve(nv_rs_pdev_gpu_id(pdev), false);
    rmapi_stop_err = nv_rs_rmapi_node_gpu_remove(pdev, &rmapi_runtime_stopped);
    pci_set_drvdata(pdev, NULL);
/* stock divergence SD-5223: non-GPL PM/SR-IOV/FLR fallbacks. */
#if defined(CONFIG_PM) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_PM_RUNTIME))
    {
        struct nv_rs_pci *lease = nv_rs_gpu_owner_pci_get(owner);
        /* Wait for any in-flight runtime PM callback to return before canceling
         * deferred runtime-PM error recovery so it cannot be re-scheduled. */
        pm_runtime_barrier(&pdev->dev);
        if (lease) {
            nv_rs_pci_pm_runtime_err_stop(lease);
            nv_rs_pci_put(lease);
        }
    }
#endif
    /* Ensure any runtime worker and any remaining diagnostic GA10x or native
     * GSP-RM session are torn down under nv_rs_rmapi_node_lock BEFORE
     * nv_rs_gpu_owner_remove() retires PCI access. */
    {
        u64 session_id = nv_rs_gpu_owner_session_id(owner);
        bool runtime_stopped = false;
        int stop_err = nv_rs_gpu_owner_runtime_stop_detail(owner, &runtime_stopped);
        u32 gpu_id = nv_rs_pdev_gpu_id(pdev);
        int clean_err = nv_rs_gpu_pm_suspend_cleanup(gpu_id, true);
        nv_rs_rmapi_node_release_power_slot(gpu_id);
        if (stop_err)
            dev_warn(&pdev->dev,
                     "runtime worker teardown reported error during remove (%d)\n",
                     stop_err);
        if (rmapi_stop_err != 0 && stop_err == 0)
            stop_err = rmapi_stop_err;
        runtime_stopped = runtime_stopped || rmapi_runtime_stopped;
        (void)runtime_stopped;
        if (clean_err)
            dev_warn(&pdev->dev,
                     "final GSP/GA10x teardown reported error during remove (%d)\n",
                     clean_err);
        /* A teardown that failed may have left the firmware able to keep writing through the
         * ctxdmas it still owns.  Parked display buffers of this PCI session must then not be
         * returned to the allocator, including by the drain that runs when this module unloads. */
        if (!nv_rs_modeset_dma_note_gpu_quiescence(gpu_id, session_id,
                                                   stop_err == 0 && clean_err == 0))
            dev_warn(&pdev->dev,
                     "modeset DMA quiescence verdict table full during remove for GPU 0x%x\n",
                     gpu_id);
        nv_rs_modeset_clear_disp_instmem(gpu_id);
    }
#ifndef NV_RS_PCI_TEST_EDU
    {
        struct nv_rs_pci *lease = nv_rs_gpu_owner_pci_get(owner);

        if (lease) {
            if (!nv_rs_rmapi_defer_pci_dma_unmap(lease))
                nv_rs_rmapi_unmap_pci_dma(lease);
            nv_rs_pci_put(lease);
        }
    }
#endif
    {
        struct nv_rs_pci *lease = nv_rs_gpu_owner_pci_get(owner);

        if (lease) {
            nv_rs_pci_pm_holds_retire_all(lease);
            nv_rs_pci_put(lease);
        }
    }
    nv_rs_dmabuf_block_pdev_reason(pdev, NV_RS_DMABUF_BLOCK_ALL, false);
    nv_rs_dmabuf_unregister_block_pdev(pdev);
    (void)nv_rs_gpu_owner_take_modeset_resume_pending(owner);
    nv_rs_gpu_owner_remove(owner);
    nv_rs_open_trace("remove-exit");
}

#if defined(CONFIG_PCI_IOV) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_SRIOV))
static int nv_rs_sriov_configure(struct pci_dev *pdev, int num_vfs)
{
    int error;
    int max_vfs;

    if (num_vfs < 0)
        return -EINVAL;
    if (num_vfs == 0) {
        if (pci_vfs_assigned(pdev)) {
            dev_warn(&pdev->dev, "cannot disable SR-IOV while VFs are assigned\n");
            return -EBUSY;
        }
        pci_disable_sriov(pdev);
        return 0;
    }

    if (!pdev->is_physfn) {
        dev_err(&pdev->dev,
                "SR-IOV is uninitialized on this device (is_physfn=0); "
                "verify hardware support and follow the approved SR-IOV bring-up procedure before enabling VFs\n");
        return -ENODEV;
    }

    max_vfs = nv_rs_sriov_effective_limit(pdev);
    if (max_vfs < 0) {
        dev_err(&pdev->dev,
                "failed to verify SR-IOV capability layout/InitialVFs (%d); refusing to enable VFs\n",
                max_vfs);
        return max_vfs;
    }
    if (max_vfs > 0 && num_vfs > max_vfs) {
        dev_err(&pdev->dev,
                "requested %d VFs exceeds effective SR-IOV limit %d (ARI=%d)\n",
                num_vfs, max_vfs,
                (pdev->bus && pci_ari_enabled(pdev->bus)) ? 1 : 0);
        return -ERANGE;
    }

    error = pci_enable_sriov(pdev, num_vfs);
    if (error)
        return error;
    return pci_num_vf(pdev);
}
#endif

/* stock divergence SD-5223: non-GPL PM/SR-IOV/FLR fallbacks. */
#if defined(CONFIG_PM) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_PM_RUNTIME))
static bool nv_rs_pm_runtime_can_retry(struct pci_dev *pdev)
{
    struct nv_rs_gpu_owner *owner;
    void *gpu;

    if (!pdev)
        return false;
    if (nv_rs_gpu_pm_quarantine_state(nv_rs_pdev_gpu_id(pdev)) ==
        NV_RS_PM_QUARANTINE_PERMANENT)
        return false;
    owner = pci_get_drvdata(pdev);
    if (!owner)
        return false;
    gpu = nv_rs_gpu_owner_state(owner);
    return nv_rs_gpu_pm_is_runtime_suspended(gpu) ||
           nv_rs_gpu_pm_is_suspended(gpu) ||
           nv_rs_ga10x_asleep(nv_rs_pdev_gpu_id(pdev));
}

static void nv_rs_pm_return_to_d3hot(struct pci_dev *pdev, bool disable_device)
{
    int pm_err;

    pci_clear_master(pdev);
    if (nv_rs_pci_save_state_master_disabled(pdev))
        dev_warn(&pdev->dev, "PM rollback could not save PCI state with Bus Master disabled\n");
    if (disable_device && pci_is_enabled(pdev))
        pci_disable_device(pdev);
    pm_err = pci_set_power_state(pdev, PCI_D3hot);
    if (pm_err || READ_ONCE(pdev->current_state) != PCI_D3hot) {
        dev_warn(&pdev->dev,
                 "PM rollback to D3hot did not complete (err=%d, state=%d); device left with bus mastering disabled\n",
                 pm_err, (int)READ_ONCE(pdev->current_state));
    }
}

static void nv_rs_pm_flush_runtime_err_recovery(struct nv_rs_gpu_owner *owner)
{
    struct nv_rs_pci *lease;

    if (!owner)
        return;
    lease = nv_rs_gpu_owner_pci_get(owner);
    if (!lease)
        return;
    nv_rs_pci_pm_runtime_err_flush(lease);
    nv_rs_pci_put(lease);
}

static void nv_rs_pm_schedule_runtime_err_recovery(struct nv_rs_gpu_owner *owner,
                                                   u32 gpu_id)
{
    struct nv_rs_pci *lease;

    if (!owner ||
        nv_rs_gpu_pm_quarantine_state(gpu_id) == NV_RS_PM_QUARANTINE_PERMANENT)
        return;
    lease = nv_rs_gpu_owner_pci_get(owner);
    if (!lease)
        return;
    nv_rs_pci_pm_runtime_err_schedule(lease, nv_rs_pm_runtime_can_retry);
    nv_rs_pci_put(lease);
}

static void nv_rs_pm_mark_runtime_suspended_for_retry(struct device *dev,
                                                      u32 gpu_id)
{
    int err;

    if (nv_rs_gpu_pm_quarantine_state(gpu_id) == NV_RS_PM_QUARANTINE_PERMANENT)
        return;

    /* System resume runs with runtime PM disabled by the PM core
     * (dpm_prepare / __device_suspend incremented disable_depth). Wrap with
     * pm_runtime_disable()/pm_runtime_enable() so this helper is also safe if
     * invoked outside dpm_resume(). Reconciling to RPM_SUSPENDED ensures a
     * device that was RPM_ACTIVE at system suspend invokes
     * nv_rs_pmops_runtime_resume() on the very next pm_runtime_resume_and_get()
     * with no async window, while preserving RPM_SUSPENDED (and clearing any
     * stale runtime_error) if the device was already runtime-suspended. */
    pm_runtime_disable(dev);
    err = pm_runtime_set_suspended(dev);
    pm_runtime_enable(dev);
    if (err) {
        dev_warn(dev,
                 "failed to reconcile runtime PM state to RPM_SUSPENDED after system resume failure (%d)\n",
                 err);
    }
}

static int nv_rs_pm_enter_d3hot(struct pci_dev *pdev, bool runtime)
{
    pci_power_t state;
    int error;

    pci_clear_master(pdev);
    error = nv_rs_pci_save_state_master_disabled(pdev);
    if (pci_is_enabled(pdev))
        pci_disable_device(pdev);
    if (error)
        return error;
    /* A runtime suspend leaves the power state to the PCI core, as stock's callback does: with the
     * configuration not marked saved, pci_pm_runtime_suspend() saves it, arms wake-up and enters
     * the state that the platform, the bridge and d3cold_allowed permit (D3cold or D3hot). */
    if (runtime) {
        pdev->state_saved = false;
        return 0;
    }
    error = pci_set_power_state(pdev, PCI_D3hot);
    if (error)
        return error;

    state = READ_ONCE(pdev->current_state);
    if (state != PCI_D3hot)
        dev_warn(&pdev->dev,
                 "PM suspend did not reach D3hot (state=%d); device left with bus mastering disabled\n",
                 (int)state);

    /* A device left in D0 is already quiesced. Resume still restores PCI
     * configuration and verifies the device before enabling Bus Master. */
    return state == PCI_D3hot || state == PCI_D0 ? 0 : -EIO;
}

static int nv_rs_pm_suspend_alive(struct pci_dev *pdev,
                                  struct nv_rs_gpu_owner *owner, u32 gpu_id,
                                  bool runtime)
{
    struct nv_rs_pci *lease = nv_rs_gpu_owner_pci_get(owner);
    int stop_err, clean_err;

    stop_err = nv_rs_gpu_owner_runtime_stop(owner);
    clean_err = nv_rs_gpu_pm_suspend_cleanup(gpu_id, false);
    nv_rs_modeset_clear_disp_instmem(gpu_id);
    if (stop_err)
        dev_warn(&pdev->dev, "runtime worker teardown reported error during PM suspend (%d)\n",
                 stop_err);
    if (clean_err)
        dev_warn(&pdev->dev, "diagnostic session cleanup reported error during PM suspend (%d)\n",
                 clean_err);

    nv_rs_pci_advance_suspend_dma_gen(lease);
    nv_rs_pci_put(lease);
    return nv_rs_pm_enter_d3hot(pdev, runtime);
}

static void nv_rs_pm_revoke_lost_bus_master(struct pci_dev *pdev,
                                            struct nv_rs_gpu_owner *owner,
                                            u32 gpu_id)
{
    struct nv_rs_pci *lease = nv_rs_gpu_owner_pci_get(owner);

    dev_warn(&pdev->dev, "GPU appears lost during PM suspend; skipping engine teardown\n");
    nv_rs_pci_revoke_bus_master_for_suspend(lease);
    nv_rs_pci_put(lease);
    nv_rs_gpu_pm_mark_suspend_teardown_skipped(gpu_id);
}

static int nv_rs_pm_suspend_lost(struct pci_dev *pdev,
                                 struct nv_rs_gpu_owner *owner, u32 gpu_id,
                                 bool runtime)
{
    nv_rs_pm_revoke_lost_bus_master(pdev, owner, gpu_id);
    nv_rs_modeset_clear_disp_instmem(gpu_id);
    if (!nv_rs_gpu_owner_runtime_stop_bounded(owner, 10000))
        dev_warn(&pdev->dev, "runtime worker did not retire during lost-GPU PM suspend\n");
    return nv_rs_pm_enter_d3hot(pdev, runtime);
}

static int nv_rs_pm_do_resume(struct device *dev);

/* Faithful 580.178.04 S3/S4 & RTD3 power-management lifecycle matching
 * nvidia/nv.c (nv_pmops_*, nvidia_suspend/resume, nvidia_transition_dynamic_power)
 * and nv-kernel.o_binary (rm_power_management @ 0x6ee4bd0,
 * rm_transition_dynamic_power @ 0x6ee4ee0). */
static int nv_rs_pm_do_suspend(struct device *dev, u32 action)
{
    struct pci_dev *pdev = to_pci_dev(dev);
    struct nv_rs_gpu_owner *owner = pci_get_drvdata(pdev);
    void *gpu;
    u32 gpu_id = 0;
    int decision, error;
    bool diagnostic_locked, lost;

    if (!owner)
        return 0;
    nv_rs_pm_flush_runtime_err_recovery(owner);
    gpu = nv_rs_gpu_owner_state(owner);
    decision = nv_rs_gpu_pm_suspend_begin(gpu, action,
                                          nv_rs_gpu_owner_runtime_active(owner), &gpu_id);
    if (decision < 0)
        return -EIO;
    if (decision == 0) {
        nv_rs_gpu_pm_forget_heap_zero(gpu_id);
        if (action == NV_RS_PM_ACTION_STANDBY && nv_rs_pci_save_state_master_disabled(pdev)) {
            nv_rs_pm_do_resume(dev);
            return -EIO;
        }
        return 0;
    }

    diagnostic_locked = nv_rs_gpu_owner_trylock_diagnostic_open(owner);
    if (!diagnostic_locked && nv_rs_gpu_pm_verify_alive(gpu) == 0) {
        nv_rs_gpu_pm_suspend_rollback(gpu);
        return -EBUSY;
    }

    nv_rs_modeset_notify_suspend(gpu_id);
    lost = !diagnostic_locked || nv_rs_gpu_pm_verify_alive(gpu) != 0;
    if (!lost) {
        unsigned long pm_deadline = jiffies + 10 * HZ;
        u64 pm_gen, rmapi_pm_gen, rmapi_runtime_seq = 0;
        int native_err = 0;

        pm_gen = nv_rs_dmabuf_block_pdev_pm(pdev);
        rmapi_pm_gen = nv_rs_rmapi_pm_bar1_begin(gpu_id, &rmapi_runtime_seq);
        error = nv_rs_rmapi_revoke_runtime_userd_bounded(gpu_id, false, pm_deadline);
        if (!error)
            native_err = nv_rs_dmabuf_quiesce_pdev_bounded(pdev, pm_deadline, false);
        if (error || native_err) {
            nv_rs_dmabuf_restore_pdev_bounded(pdev, pm_deadline, pm_gen);
            nv_rs_rmapi_rollback_pm_bar1_bounded(gpu_id, pm_deadline,
                                                 nv_rs_gpu_owner_runtime_active(owner),
                                                 rmapi_pm_gen, rmapi_runtime_seq);
            nv_rs_gpu_pm_suspend_rollback(gpu);
            nv_rs_pm_queue_modeset_resume(owner);
            if (diagnostic_locked)
                nv_rs_gpu_owner_unlock_diagnostic_open(owner);
            return -EBUSY;
        }
        nv_rs_dmabuf_commit_pdev_suspend(pdev);
        nv_rs_rmapi_commit_pm_bar1_suspend(gpu_id);
    } else {
        error = nv_rs_rmapi_revoke_runtime_userd(gpu_id, true);
        if (error) {
            dev_warn(dev,
                     "lost-GPU BAR1 peer drain incomplete during PM suspend (gpu_id=0x%08x, err=%d); refusing D3hot\n",
                     gpu_id, error);
            nv_rs_pm_revoke_lost_bus_master(pdev, owner, gpu_id);
            nv_rs_gpu_pm_suspend_rollback(gpu);
            nv_rs_pm_queue_modeset_resume(owner);
            if (diagnostic_locked)
                nv_rs_gpu_owner_unlock_diagnostic_open(owner);
            return -EBUSY;
        }
    }
    error = lost ? nv_rs_pm_suspend_lost(pdev, owner, gpu_id, false)
                 : nv_rs_pm_suspend_alive(pdev, owner, gpu_id, false);

    if (error)
        nv_rs_pm_do_resume(dev);
    if (diagnostic_locked)
        nv_rs_gpu_owner_unlock_diagnostic_open(owner);
    return error ? -EIO : 0;
}

/* Keep Bus Master disabled through resume's BAR0 and quarantine checks.
 * Restore it through the PCI lease after clearing suspend DMA revocation. */
static int nv_rs_pm_power_on_and_verify(struct device *dev,
                                        struct pci_dev *pdev,
                                        struct nv_rs_gpu_owner *owner,
                                        void *gpu,
                                        u32 gpu_id,
                                        u32 quarantine_state,
                                        bool *out_was_revoked)
{
    struct nv_rs_pci *lease;
    bool was_revoked = false;
    int error;

    if (out_was_revoked)
        *out_was_revoked = false;

    if (quarantine_state == NV_RS_PM_QUARANTINE_BOOT_IN_PROGRESS) {
        nv_rs_pm_return_to_d3hot(pdev, false);
        return -EBUSY;
    }

    pci_set_power_state(pdev, PCI_D0);
    pci_restore_state(pdev);
    error = pci_enable_device_mem(pdev);
    if (error) {
        dev_err(dev, "pci_enable_device_mem failed on PM resume (%d)\n", error);
        nv_rs_pm_return_to_d3hot(pdev, false);
        return -EIO;
    }
    pci_clear_master(pdev);
    error = nv_rs_gpu_pm_verify_alive(gpu);
    if (error) {
        dev_err(dev, "GPU BAR0 PMC_BOOT_0 verification failed on PM resume (%d)\n", error);
        nv_rs_pm_return_to_d3hot(pdev, true);
        return -EIO;
    }
    if (nv_rs_gpu_pm_quarantine_state(gpu_id) != NV_RS_PM_QUARANTINE_NONE) {
        dev_err(dev,
                "PM resume quarantine verification failed (gpu_id=0x%08x); leaving device in D3hot with bus mastering disabled\n",
                gpu_id);
        nv_rs_pm_return_to_d3hot(pdev, true);
        return -EIO;
    }
    lease = nv_rs_gpu_owner_pci_get(owner);
    if (!lease) {
        dev_err(dev,
                "PCI lease unavailable on PM resume (gpu_id=0x%08x); leaving device in D3hot with bus mastering disabled\n",
                gpu_id);
        nv_rs_pm_return_to_d3hot(pdev, true);
        return -EIO;
    }
    if (nv_rs_pci_is_suspend_dma_revoked(lease)) {
        if (!nv_rs_gpu_owner_runtime_stop_bounded(owner, 0) ||
            nv_rs_gpu_pm_quarantine_state(gpu_id) != NV_RS_PM_QUARANTINE_NONE) {
            nv_rs_pci_put(lease);
            dev_err(dev,
                    "PM resume cannot clear suspend DMA revocation (gpu_id=0x%08x); leaving device in D3hot with bus mastering disabled\n",
                    gpu_id);
            nv_rs_pm_return_to_d3hot(pdev, true);
            return -EIO;
        }
    }
    /* A diagnostic-only GPU keeps Bus Master off, so its DMA stays revoked too. */
    if (!nv_rs_gpu_is_diagnostic_only(gpu)) {
        was_revoked = nv_rs_pci_clear_suspend_dma_revoked(lease);
        error = nv_rs_pci_bus_master(lease, true);
        if (error) {
            if (was_revoked)
                nv_rs_pci_revoke_bus_master_for_suspend(lease);
            nv_rs_pci_put(lease);
            dev_err(dev,
                    "PM resume Bus Master restore via PCI lease failed (gpu_id=0x%08x, err=%d); leaving device in D3hot with bus mastering disabled\n",
                    gpu_id, error);
            nv_rs_pm_return_to_d3hot(pdev, true);
            return -EIO;
        }
    }
    nv_rs_pci_put(lease);
    if (out_was_revoked)
        *out_was_revoked = was_revoked;
    return 0;
}

static int nv_rs_pm_do_resume(struct device *dev)
{
    struct pci_dev *pdev = to_pci_dev(dev);
    struct nv_rs_gpu_owner *owner = pci_get_drvdata(pdev);
    void *gpu;
    u32 flags = 0;
    u32 gpu_id = 0;
    u32 quarantine_state;
    bool was_revoked = false;
    int decision, error;

    if (!owner)
        return 0;
    nv_rs_pm_flush_runtime_err_recovery(owner);
    gpu = nv_rs_gpu_owner_state(owner);
    decision = nv_rs_gpu_pm_resume_begin(gpu, &flags, &gpu_id);
    if (decision < 0)
        return -EIO;
    if (decision == 0)
        return 0;

    quarantine_state = nv_rs_gpu_pm_quarantine_state(gpu_id);
    if (quarantine_state == NV_RS_PM_QUARANTINE_PERMANENT) {
        nv_rs_gpu_pm_retry_retained_cleanup(gpu_id);
        nv_rs_pm_return_to_d3hot(pdev, false);
        nv_rs_gpu_pm_resume_fail(gpu);
        dev_err(dev,
                "refusing PM resume for permanently DMA-quarantined GSP session (gpu_id=0x%08x); leaving device in D3hot with bus mastering disabled\n",
                gpu_id);
        return -EIO;
    }
    {
        struct nv_rs_pci *lease = nv_rs_gpu_owner_pci_get(owner);
        bool suspend_revoked = lease && nv_rs_pci_is_suspend_dma_revoked(lease);
        if (lease)
            nv_rs_pci_put(lease);
        if (suspend_revoked) {
            /* Never re-enable Bus Master or clear lost-device state while a
             * pre-suspend runtime worker that missed the suspend stop deadline
             * has not yet retired and been joined. */
            if (!nv_rs_gpu_owner_runtime_stop_bounded(owner, 0)) {
                dev_warn(dev,
                         "pre-suspend runtime worker still active on PM resume (gpu_id=0x%08x); leaving device in D3hot with bus mastering disabled\n",
                         gpu_id);
                nv_rs_pm_return_to_d3hot(pdev, false);
                nv_rs_gpu_pm_resume_fail(gpu);
                nv_rs_pm_mark_runtime_suspended_for_retry(dev, gpu_id);
                return -EIO;
            }
            quarantine_state = nv_rs_gpu_pm_quarantine_state(gpu_id);
            if (quarantine_state == NV_RS_PM_QUARANTINE_PERMANENT) {
                nv_rs_gpu_pm_retry_retained_cleanup(gpu_id);
                nv_rs_pm_return_to_d3hot(pdev, false);
                nv_rs_gpu_pm_resume_fail(gpu);
                dev_err(dev,
                        "refusing PM resume for permanently DMA-quarantined GSP session (gpu_id=0x%08x); leaving device in D3hot with bus mastering disabled\n",
                        gpu_id);
                return -EIO;
            }
        }
    }

    error = nv_rs_pm_power_on_and_verify(dev, pdev, owner, gpu, gpu_id,
                                         quarantine_state, &was_revoked);
    if (error) {
        /* Preserve suspended / pending-resume state (never clear PM flags) and
         * reconcile Linux runtime PM to RPM_SUSPENDED (when retryable) so either
         * a subsequent system resume or the very next runtime PM wakeup retries
         * power-on instead of returning AlreadyRunning / Noop while in D3hot. */
        nv_rs_gpu_pm_resume_fail(gpu);
        nv_rs_pm_mark_runtime_suspended_for_retry(dev, gpu_id);
        return -EIO;
    }

    nv_rs_rmapi_runtime_userd_ready(gpu_id, true);
    if ((flags & NV_RS_PM_RESUME_RESTART_RUNTIME) && nv_rs_runtime_engines()) {
        struct nv_rs_pci *lease = nv_rs_gpu_owner_pci_get(owner);
        if (lease)
            nv_rs_pci_pm_resume_enter(lease);
        error = nv_rs_gpu_owner_runtime_start(owner);
        if (error && was_revoked && lease)
            nv_rs_pci_revoke_bus_master_for_suspend(lease);
        if (lease) {
            nv_rs_pci_pm_resume_leave(lease);
            nv_rs_pci_put(lease);
        }
        if (error) {
            dev_err(dev, "runtime engine bring-up failed on PM resume (%d)\n", error);
            nv_rs_rmapi_block_pm_bar1_admission(gpu_id);
            nv_rs_pm_return_to_d3hot(pdev, true);
            nv_rs_gpu_pm_resume_fail(gpu);
            nv_rs_pm_mark_runtime_suspended_for_retry(dev, gpu_id);
            return -EIO;
        }
    }

    if (was_revoked)
        nv_rs_rmapi_engine_events_later();
    nv_rs_gpu_pm_resume_finish(gpu);
    /* Hardware is back in D0 and PmState is active; reconcile Linux runtime PM
     * to RPM_ACTIVE so a subsequent suspend does not direct_complete-skip a
     * running GPU if an earlier failed resume had marked it RPM_SUSPENDED. */
    pm_runtime_disable(dev);
    (void)pm_runtime_set_active(dev);
    pm_runtime_enable(dev);
    /* Notify modeset and restore non-dynamic BAR1 after GPU and runtime engines resume. */
    nv_rs_rmapi_restore_bar1_suspend(gpu_id);
    nv_rs_dmabuf_restore_pdev(pdev);
    (void)nv_rs_gpu_owner_take_modeset_resume_pending(owner);
    nv_rs_modeset_notify_resume(gpu_id);
    return 0;
}

/* nv_rs_gate_timeouts() when the devices were prepared for the current sleep attempt. */
static unsigned int nv_rs_pm_gate_timeouts;

/* Initialised, and not powered down by this driver, also not with its state saved (sleep_save_vram): during a system
 * sleep, a GPU that stays on. */
static bool nv_rs_pm_running(struct pci_dev *pdev, struct nv_rs_gpu_owner *owner)
{
    return !nv_rs_gpu_pm_is_suspended(nv_rs_gpu_owner_state(owner)) && nv_rs_gpu_owner_runtime_active(owner) &&
           !nv_rs_ga10x_asleep(nv_rs_pdev_gpu_id(pdev));
}

/* The GSP-RM that holds the programs' state is still the one that was booted, and the GPU answers. In this order: the
 * second test takes the operation mutex, which the runtime worker of a GPU without GSP-RM holds until it is stopped. */
static bool nv_rs_pm_session_alive(struct pci_dev *pdev, struct nv_rs_gpu_owner *owner)
{
    return nv_rs_ga10x_gsp_alive(nv_rs_pdev_gpu_id(pdev)) &&
           nv_rs_gpu_pm_verify_alive(nv_rs_gpu_owner_state(owner)) == 0;
}

static int nv_rs_pm_save_state(struct pci_dev *pdev)
{
    int error = pci_save_state(pdev);

    if (error)
        pdev->state_saved = false; /* set before the part that failed */
    return error;
}

/* The state a suspend in progress leads to; PM_SUSPEND_ON in a hibernation. */
static suspend_state_t nv_rs_pm_target(void)
{
#ifdef CONFIG_SUSPEND
    return pm_suspend_target_state;
#else
    return PM_SUSPEND_ON;
#endif
}

/* Not while video memory is exported to another device, which could use its addresses during the sleep: only the teardown
 * takes them back. */
static bool nv_rs_pm_can_save(struct pci_dev *pdev, struct nv_rs_gpu_owner *owner)
{
    int save = READ_ONCE(sleep_save_vram);

    return save && !nv_rs_dmabuf_any_live() && nv_rs_pm_running(pdev, owner) &&
           (save == 2 || nv_rs_uvm_gpu_in_use(nv_rs_pdev_gpu_id(pdev))) &&
           nv_rs_pm_session_alive(pdev, owner) && nv_rs_ga10x_sleep_supported(nv_rs_pdev_gpu_id(pdev));
}

#if defined(CONFIG_PM_SLEEP) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_PM_RUNTIME))
static int nv_rs_pmops_prepare(struct device *dev)
{
    struct pci_dev *pdev = to_pci_dev(dev);
    struct nv_rs_gpu_owner *owner = pci_get_drvdata(pdev);
    void *gpu;

    /* every device is prepared, one after another, before the first one suspends */
    nv_rs_pm_gate_timeouts = nv_rs_gate_timeouts();
    if (!owner)
        return 1;
    /* No device is suspended yet: a sleep that is refused here costs nothing. */
    if (READ_ONCE(s2idle_keep_gpu) == 2 && nv_rs_pm_target() > PM_SUSPEND_TO_IDLE && nv_rs_pm_running(pdev, owner) &&
        nv_rs_pm_session_alive(pdev, owner)) {
        dev_warn(dev, "s2idle_keep_gpu=2: only suspend-to-idle keeps the programs on this GPU; sleep refused\n");
        return -EBUSY;
    }
    /* Also when s2idle_keep_gpu=1 would leave the GPU on now: unplugged before .suspend, it is saved after all. With 2
     * it stays on in any case. */
    if (nv_rs_pm_can_save(pdev, owner) &&
        !(READ_ONCE(s2idle_keep_gpu) == 2 && nv_rs_pm_target() == PM_SUSPEND_TO_IDLE) &&
        nv_rs_ga10x_sleep_outgrown(nv_rs_pdev_gpu_id(pdev))) {
        dev_warn(dev, "sleep_save_vram: the programs took more video memory than there is room for; sleep refused, try again\n");
        return -EBUSY;
    }
    /* The noirq phase saves the PCI state of a GPU that stays on, when other GPUs are torn down already. An error (no
     * buffer for it) is there from the start, so try it now. */
    if (READ_ONCE(s2idle_keep_gpu) && nv_rs_pm_running(pdev, owner)) {
        int error = nv_rs_pm_save_state(pdev);

        if (error)
            return error;
        pdev->state_saved = false;
    }
    gpu = nv_rs_gpu_owner_state(owner);
    /* With DPM_FLAG_SMART_PREPARE set at probe, returning 0 forces
     * pci_pm_prepare() to disable direct_complete so a GPU whose prior system
     * resume failed (and was marked RPM_SUSPENDED for runtime retry) still
     * executes suspend/resume callbacks on the next suspend-to-idle cycle.
     * Returning 1 lets pci_pm_prepare() fall through to pci_dev_keep_suspended()
     * so cleanly runtime-suspended GPUs preserve direct_complete. */
    if (nv_rs_gpu_pm_has_resume_failed(gpu) || nv_rs_gpu_pm_is_suspended(gpu))
        return 0;
    return 1;
}
#endif

/* Whether this suspend leaves the GPU running (s2idle_keep_gpu): suspend-to-idle does not cut its power, and a
 * teardown would end the programs that use it. */
static bool nv_rs_pm_stays_on(struct pci_dev *pdev, struct nv_rs_gpu_owner *owner)
{
    int keep = READ_ONCE(s2idle_keep_gpu);

    return keep && nv_rs_pm_target() == PM_SUSPEND_TO_IDLE && nv_rs_pm_running(pdev, owner) &&
           (keep == 2 ||
            (power_supply_is_system_supplied() > 0 && /* a desktop has no AC adapter device and counts as supplied */
             nv_rs_uvm_gpu_in_use(nv_rs_pdev_gpu_id(pdev)))) &&
           nv_rs_pm_session_alive(pdev, owner);
}

/* Saves the video memory and the GSP-RM state of a GPU (sleep_save_vram). When this fails the GPU is torn down as in
 * every other suspend. */
static bool nv_rs_pm_saved(struct pci_dev *pdev, struct nv_rs_gpu_owner *owner, bool hibernate)
{
    u32 gpu_id = nv_rs_pdev_gpu_id(pdev);
    int error;

    if (!nv_rs_pm_can_save(pdev, owner))
        return false;
    nv_rs_modeset_notify_suspend(gpu_id);
    error = nv_rs_ga10x_sleep_save(gpu_id, hibernate);
    if (error) {
        /* the teardown stops the display again, unless it is refused and the GPU runs on */
        nv_rs_modeset_notify_resume(gpu_id);
        dev_warn(&pdev->dev, "video memory not saved (%d): the sleep ends the programs that use the GPU\n", error);
    }
    return error == 0;
}

static int nv_rs_pm_power_on_saved(struct device *dev, struct pci_dev *pdev, struct nv_rs_gpu_owner *owner)
{
    return nv_rs_pm_power_on_and_verify(dev, pdev, owner, nv_rs_gpu_owner_state(owner), nv_rs_pdev_gpu_id(pdev),
                                        NV_RS_PM_QUARANTINE_NONE, NULL);
}

/* With the GPU powered on: what was saved returns, or the GPU starts anew without its programs. */
static int nv_rs_pm_restore_saved(struct device *dev, struct pci_dev *pdev)
{
    u32 gpu_id = nv_rs_pdev_gpu_id(pdev);

    if (nv_rs_ga10x_sleep_restore(gpu_id, true) == 0) {
        struct nv_rs_pci *lease = nv_rs_gpu_owner_pci_get(pci_get_drvdata(pdev));

        /* as after a start: what the firmware sent during the sleep reached nobody */
        nv_rs_acpi_sync_initial(lease);
        nv_rs_acpi_request_dnotifier(lease);
        nv_rs_pci_put(lease);
        nv_rs_modeset_notify_resume(gpu_id);
        return 0;
    }
    dev_err(dev, "the saved GPU state did not return: restarting the GPU without its programs\n");
    if (nv_rs_pm_do_suspend(dev, NV_RS_PM_ACTION_STANDBY))
        return -EIO;
    return nv_rs_pm_do_resume(dev) ? -EIO : 0;
}

/* The counterpart of nv_rs_pm_saved(). A GPU that does not power on is left asleep: a teardown now would take it for lost
 * and quarantine it until a reboot. The entry gate opens once the GPU is back. If it is not, nv_rs_pmops_complete() tries
 * again and opens it. */
static int nv_rs_pm_resume_saved(struct device *dev, struct pci_dev *pdev, struct nv_rs_gpu_owner *owner)
{
    int error = nv_rs_pm_power_on_saved(dev, pdev, owner);

    if (!error)
        error = nv_rs_pm_restore_saved(dev, pdev);
    if (!error)
        nv_rs_gate_open(dev);
    return error;
}

static void nv_rs_pm_restart_fn(struct work_struct *work);
static DECLARE_DELAYED_WORK(nv_rs_pm_restart_work, nv_rs_pm_restart_fn);

static void nv_rs_pm_resume_work_fn(struct work_struct *work);
static DECLARE_WORK(nv_rs_pm_resume_work, nv_rs_pm_resume_work_fn);

static DEFINE_SPINLOCK(nv_rs_pm_wq_lock);
static bool nv_rs_pm_wq_stopping;

static void nv_rs_pm_allow_work(void)
{
    unsigned long flags;

    spin_lock_irqsave(&nv_rs_pm_wq_lock, flags);
    nv_rs_pm_wq_stopping = false;
    spin_unlock_irqrestore(&nv_rs_pm_wq_lock, flags);
}

static void nv_rs_pm_stop_and_drain_work(void)
{
    unsigned long flags;

    spin_lock_irqsave(&nv_rs_pm_wq_lock, flags);
    nv_rs_pm_wq_stopping = true;
    spin_unlock_irqrestore(&nv_rs_pm_wq_lock, flags);
    cancel_delayed_work_sync(&nv_rs_pm_restart_work);
    cancel_work_sync(&nv_rs_pm_resume_work);
}

static void nv_rs_pm_queue_resume_work(void)
{
    unsigned long flags;

    spin_lock_irqsave(&nv_rs_pm_wq_lock, flags);
    if (!nv_rs_pm_wq_stopping)
        queue_work(system_freezable_wq, &nv_rs_pm_resume_work);
    spin_unlock_irqrestore(&nv_rs_pm_wq_lock, flags);
}

static int nv_rs_pm_drain_modeset_resume(struct device *dev, void *data)
{
    struct pci_dev *pdev = to_pci_dev(dev);
    struct nv_rs_gpu_owner *owner;
    u32 gpu_id = 0;
    bool run = false;

    (void)data;
    device_lock(dev);
    owner = pci_get_drvdata(pdev);
    if (owner && nv_rs_gpu_owner_take_modeset_resume_pending(owner)) {
        gpu_id = nv_rs_pdev_gpu_id(pdev);
        run = true;
    }
    device_unlock(dev);
    if (run)
        nv_rs_modeset_notify_resume(gpu_id);
    return 0;
}

static void nv_rs_pm_resume_work_fn(struct work_struct *work)
{
    int ret;

    (void)work;
    ret = driver_for_each_device(&nv_rs_driver.driver, NULL, NULL,
                                 nv_rs_pm_drain_modeset_resume);
    /* The drain callback always returns zero, and this worker cannot propagate errors. */
    (void)ret;
}

static void nv_rs_pm_queue_modeset_resume(struct nv_rs_gpu_owner *owner)
{
    if (!owner)
        return;
    nv_rs_gpu_owner_set_modeset_resume_pending(owner);
    nv_rs_pm_queue_resume_work();
}

static void nv_rs_pm_queue_restart(unsigned int delay_ms)
{
    unsigned long flags;

    spin_lock_irqsave(&nv_rs_pm_wq_lock, flags);
    if (!nv_rs_pm_wq_stopping)
        queue_delayed_work(system_freezable_wq, &nv_rs_pm_restart_work, msecs_to_jiffies(delay_ms));
    spin_unlock_irqrestore(&nv_rs_pm_wq_lock, flags);
}

static void nv_rs_pm_restart_later(void)
{
    nv_rs_pm_queue_restart(5000);
}

void nv_rs_pm_restart_soon(void)
{
    nv_rs_pm_queue_restart(0);
}

/* A hibernation image was made while a GPU was saved: the GPU stays off while it is written. The image itself has this
 * unset. */
static bool nv_rs_pm_image_made;

/* The second try. After it the programs' state is given up, because they run on, and the GPU is restarted when it powers
 * on. */
static void nv_rs_pm_resume_last(struct device *dev, struct pci_dev *pdev, struct nv_rs_gpu_owner *owner)
{
    u32 gpu_id = nv_rs_pdev_gpu_id(pdev);

    if (nv_rs_pm_resume_saved(dev, pdev, owner) == 0 || !nv_rs_ga10x_asleep(gpu_id))
        return;
    dev_err(dev, "the GPU does not power on: its programs are lost, and it is tried again until it does\n");
    nv_rs_ga10x_sleep_discard(gpu_id);
    nv_rs_rmapi_fail_user_mappings(gpu_id);
    nv_rs_idle_restart_due(pdev);
    nv_rs_pm_restart_later();
}

#if defined(CONFIG_PM_SLEEP) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_PM_RUNTIME))
/* All devices are back and the user tasks still frozen, so nobody waits at the gate for the second try. The PM core calls
 * this after .thaw too, before the image is written. */
static void nv_rs_pmops_complete(struct device *dev)
{
    struct pci_dev *pdev = to_pci_dev(dev);
    struct nv_rs_gpu_owner *owner = pci_get_drvdata(pdev);

    if (!owner)
        return;
    if (nv_rs_ga10x_asleep(nv_rs_pdev_gpu_id(pdev))) {
        if (nv_rs_pm_image_made)
            return;
        nv_rs_pm_resume_last(dev, pdev, owner);
    }
    nv_rs_gate_open(dev);
}
#endif

/* Restarts a GPU whose channels a failed restore left off, because an open of the diagnostic node held it and its teardown
 * was refused. False when the GPU is still held. The caller holds the device's lock and opens the gate afterwards. */
static bool nv_rs_pm_restart_blocked(struct device *dev, struct nv_rs_gpu_owner *owner, bool wait)
{
    if (nv_rs_ga10x_sleep_end(nv_rs_pdev_gpu_id(to_pci_dev(dev))))
        return true;
    if ((wait && !nv_rs_gpu_owner_wait_diagnostic_open(owner, 5000)) || nv_rs_gate_close(dev, NV_RS_GATE_DRAIN_MS) ||
        nv_rs_pm_do_suspend(dev, NV_RS_PM_ACTION_STANDBY))
        return false;
    if (nv_rs_pm_do_resume(dev))
        dev_err(dev, "the GPU did not start again after the sleep\n");
    return true;
}

/* The same for a GPU that did not power on after a sleep. The gate, which all GPUs share, closes only once it does. */
static bool nv_rs_pm_restart_asleep(struct device *dev, struct pci_dev *pdev, struct nv_rs_gpu_owner *owner)
{
    if (nv_rs_pm_power_on_saved(dev, pdev, owner))
        return false;
    if (nv_rs_gate_close(dev, NV_RS_GATE_DRAIN_MS)) {
        nv_rs_pm_return_to_d3hot(pdev, true);
        return false;
    }
    return nv_rs_pm_restore_saved(dev, pdev) == 0;
}

static int nv_rs_pm_restart_one(struct device *dev, void *blocked)
{
    struct pci_dev *pdev = to_pci_dev(dev);
    struct nv_rs_gpu_owner *owner;

    device_lock(dev);
    owner = pci_get_drvdata(pdev);
    /* The worker visits every GPU: an idle sleep that lost nothing stays asleep until a use wakes it. The look and the
     * restart are under the idle sleep's lock, so an idle attempt does not start on the GPU meanwhile. */
    nv_rs_idle_restart_lock();
    if (owner && nv_rs_idle_restart_wanted(pdev)) {
        if (nv_rs_ga10x_asleep(nv_rs_pdev_gpu_id(pdev)) ? !nv_rs_pm_restart_asleep(dev, pdev, owner)
                                                        : !nv_rs_pm_restart_blocked(dev, owner, false))
            *(bool *)blocked = true;
        else
            nv_rs_idle_restarted(pdev, !nv_rs_gpu_pm_has_resume_failed(nv_rs_gpu_owner_state(owner)));
        nv_rs_gate_open(dev);
    }
    nv_rs_idle_restart_unlock();
    device_unlock(dev);
    return 0;
}

/* Tries until every GPU is back. The next sleep cancels it before it prepares the GPUs. */
static void nv_rs_pm_restart_fn(struct work_struct *work)
{
    bool blocked = false;

    (void)work;
    if (driver_for_each_device(&nv_rs_driver.driver, NULL, &blocked, nv_rs_pm_restart_one) || blocked)
        nv_rs_pm_restart_later();
}

/* The two passes over the GPUs before a sleep. One GPU is saved, the first that gets the memory for it, so those that a
 * CUDA program uses go first. The second pass takes every GPU that the first did not: a program that starts to use one
 * in between changes nothing. */
struct nv_rs_pm_passes {
    bool second;
    unsigned int taken;
    u32 gpu_ids[32]; /* what the first took; more GPUs than that wait for the second */
};

static bool nv_rs_pm_turn(struct nv_rs_pm_passes *passes, u32 gpu_id)
{
    unsigned int i;

    if (passes->second) {
        for (i = 0; i < passes->taken; i++)
            if (passes->gpu_ids[i] == gpu_id)
                return false;
        return true;
    }
    if (passes->taken == ARRAY_SIZE(passes->gpu_ids) || !nv_rs_uvm_gpu_in_use(gpu_id))
        return false;
    passes->gpu_ids[passes->taken++] = gpu_id;
    return true;
}

/* Around a sleep, while the programs are not frozen. Before it: allocates the memory for what will be saved, and lets
 * the GPU work of the programs end. After it: gives the programs the GPU back in case the sleep stopped before the GPU's
 * turn. A hibernation that fails after its snapshot has not resumed a saved GPU either (nv_rs_pmops_thaw).
 * The kernel does not tell yet which suspend it will be, so this also runs before one that leaves the GPU powered
 * (s2idle_keep_gpu). `passes` is a struct nv_rs_pm_passes before the sleep and NULL after it. */
static int nv_rs_pm_quiesce(struct device *dev, void *passes)
{
    struct pci_dev *pdev = to_pci_dev(dev);
    u32 gpu_id = nv_rs_pdev_gpu_id(pdev);
    struct nv_rs_gpu_owner *owner;

    device_lock(dev);
    owner = pci_get_drvdata(pdev);
    if (owner && !passes) {
        if (nv_rs_ga10x_asleep(gpu_id)) {
            /* neither .restore nor .complete has tried it after an image was made: two tries here */
            if (!nv_rs_pm_image_made)
                nv_rs_pm_restart_later();
            else if (nv_rs_pm_resume_saved(dev, pdev, owner) && nv_rs_ga10x_asleep(gpu_id))
                nv_rs_pm_resume_last(dev, pdev, owner);
        }
        nv_rs_ga10x_sleep_reserve(gpu_id, false);
        /* A failed restore whose teardown was refused, because a diagnostic open held the GPU: once more after that. */
        if (!nv_rs_ga10x_asleep(gpu_id)) {
            if (nv_rs_pm_restart_blocked(dev, owner, true)) {
                nv_rs_idle_restarted(pdev, !nv_rs_gpu_pm_has_resume_failed(nv_rs_gpu_owner_state(owner)));
            } else {
                dev_err(dev, "the GPU is not restarted yet: the programs that use it stay blocked meanwhile\n");
                nv_rs_pm_restart_later();
            }
        }
    } else if (owner && READ_ONCE(sleep_save_vram) && !nv_rs_pm_turn(passes, gpu_id)) {
        ; /* the other pass is for this GPU */
    } else if (owner && nv_rs_pm_can_save(pdev, owner)) {
        nv_rs_ga10x_sleep_reserve(gpu_id, true);
        if (!nv_rs_ga10x_sleep_quiesce(gpu_id)) {
            nv_rs_ga10x_sleep_reserve(gpu_id, false); /* another GPU may use it */
            dev_warn(dev, "the GPU did not get idle: a sleep that powers it off ends the programs that use it\n");
        }
    } else if (owner && READ_ONCE(sleep_save_vram) && nv_rs_pm_running(pdev, owner)) {
        dev_info(dev, "sleep_save_vram: this GPU is not saved (dma-buf exports %d, CUDA program %d, can be saved %d)\n",
                 nv_rs_dmabuf_any_live(), nv_rs_uvm_gpu_in_use(gpu_id), nv_rs_ga10x_sleep_supported(gpu_id));
    }
    if (!passes)
        nv_rs_gate_open(dev);
    device_unlock(dev);
    return 0;
}

static int nv_rs_pm_notify(struct notifier_block *block, unsigned long event, void *data)
{
    bool prepare = event == PM_SUSPEND_PREPARE || event == PM_HIBERNATION_PREPARE;
    struct nv_rs_pm_passes passes = { 0 };
    int error;

    (void)block;
    (void)data;
    if (prepare) {
        nv_rs_idle_system_sleep(true);
        cancel_delayed_work_sync(&nv_rs_pm_restart_work);
        cancel_work_sync(&nv_rs_pm_resume_work);
    }
    else if (event != PM_POST_SUSPEND && event != PM_POST_HIBERNATION)
        return NOTIFY_DONE;
    error = driver_for_each_device(&nv_rs_driver.driver, NULL, prepare ? &passes : NULL, nv_rs_pm_quiesce);
    if (prepare && !error) {
        passes.second = true;
        error = driver_for_each_device(&nv_rs_driver.driver, NULL, &passes, nv_rs_pm_quiesce);
    }
    nv_rs_pm_image_made = false;
    if (!prepare || error) /* a notifier that fails gets no second call */
        nv_rs_idle_system_sleep(false);
    if (!prepare)
        nv_rs_pm_queue_resume_work();
    return notifier_from_errno(error);
}

static struct notifier_block nv_rs_pm_notifier = { .notifier_call = nv_rs_pm_notify };

/* System sleep closes the entry gate from here until the resume, as stock holds nv_system_pm_lock for writing (with a
 * bounded wait: stock divergence SD-39). The callbacks run after user tasks are frozen: closing it earlier (a PM
 * notifier) could leave a task asleep at the gate that another one waits for uninterruptibly, and the freezer would
 * give up. */
static int nv_rs_pm_system_suspend(struct device *dev, u32 action)
{
    struct pci_dev *pdev = to_pci_dev(dev);
    struct nv_rs_gpu_owner *owner = pci_get_drvdata(pdev);
    int error = nv_rs_gate_close(dev, NV_RS_GATE_DRAIN_MS);

    if (error) {
        dev_warn(dev, "system sleep refused: a call into the driver did not finish in %u ms (%d)\n",
                 NV_RS_GATE_DRAIN_MS, error);
        return error;
    }
    /* Another GPU suspending in parallel gave up, so the machine stays awake: keep the programs' work on this one. */
    if (nv_rs_gate_timeouts() != nv_rs_pm_gate_timeouts) {
        nv_rs_gate_open(dev);
        dev_warn(dev, "system sleep refused: it was refused for another GPU\n");
        return -EBUSY;
    }
    /* It did not power on after the last sleep and is still off. Without a good copy of its configuration the PCI core
     * takes one itself. */
    if (owner && nv_rs_ga10x_asleep(nv_rs_pdev_gpu_id(pdev))) {
        if (nv_rs_pci_save_state_master_disabled(pdev))
            dev_warn(dev, "the PCI configuration of the GPU that is off could not be saved\n");
        return 0;
    }
    /* The gate stays closed meanwhile. */
    if (action == NV_RS_PM_ACTION_STANDBY && owner && nv_rs_pm_stays_on(pdev, owner)) {
        dev_info(dev, "programs use the GPU: it stays powered during suspend-to-idle\n");
        nv_rs_ga10x_sleep_perf_boosts(nv_rs_pdev_gpu_id(pdev), true);
        return 0;
    }
    if (owner && nv_rs_pm_saved(pdev, owner, action == NV_RS_PM_ACTION_HIBERNATE)) {
        error = nv_rs_pm_enter_d3hot(pdev, false);
        if (error)
            (void)nv_rs_pm_resume_saved(dev, pdev, owner);
        return error;
    }
    error = nv_rs_pm_do_suspend(dev, action);
    if (error)
        nv_rs_gate_open(dev);
    return error;
}

/* Opens the gate whatever the resume returns: the calls then find the GPU as it is, instead of sleeping for ever. */
static int nv_rs_pm_system_resume(struct device *dev)
{
    struct pci_dev *pdev = to_pci_dev(dev);
    struct nv_rs_gpu_owner *owner = pci_get_drvdata(pdev);
    int error;

    if (owner && nv_rs_ga10x_asleep(nv_rs_pdev_gpu_id(pdev)))
        return nv_rs_pm_resume_saved(dev, pdev, owner);
    if (owner)
        nv_rs_gpu_pm_system_slept(nv_rs_gpu_owner_state(owner));
    error = nv_rs_pm_do_resume(dev);

    nv_rs_gate_open(dev);
    return error ? -EIO : 0;
}

static int nv_rs_pmops_suspend(struct device *dev)
{
    return nv_rs_pm_system_suspend(dev, NV_RS_PM_ACTION_STANDBY);
}

/* With its state saved, the PCI core leaves a device and its bridge in D0. pci_pm_resume() writes a saved state back,
 * which switches MSI off and on under the running GPU, so it exists only between these two: a sleep that is given up
 * after .suspend has none. */
static int nv_rs_pmops_suspend_noirq(struct device *dev)
{
    struct pci_dev *pdev = to_pci_dev(dev);
    struct nv_rs_gpu_owner *owner = pci_get_drvdata(pdev);

    return owner && nv_rs_pm_running(pdev, owner) ? nv_rs_pm_save_state(pdev) : 0;
}

static int nv_rs_pmops_resume_noirq(struct device *dev)
{
    struct pci_dev *pdev = to_pci_dev(dev);
    struct nv_rs_gpu_owner *owner = pci_get_drvdata(pdev);

    if (owner && nv_rs_pm_running(pdev, owner))
        pdev->state_saved = false;
    return 0;
}

static int nv_rs_pmops_resume(struct device *dev)
{
    struct pci_dev *pdev = to_pci_dev(dev);
    struct nv_rs_gpu_owner *owner = pci_get_drvdata(pdev);
    bool stayed_on = owner && nv_rs_pm_running(pdev, owner);

    /* A GPU that stayed on needs no resume, unless it was lost meanwhile: then it ends as in a suspend. A sleep that is
     * given up later also comes here: the PM core resumes every device whose .suspend succeeded. */
    if (stayed_on && nv_rs_pm_session_alive(pdev, owner)) {
        nv_rs_ga10x_sleep_perf_boosts(nv_rs_pdev_gpu_id(pdev), false);
    } else if (stayed_on) {
        dev_err(dev, "the GPU did not stay powered during suspend-to-idle\n");
        if (nv_rs_pm_do_suspend(dev, NV_RS_PM_ACTION_STANDBY)) {
            nv_rs_gate_open(dev);
            return -EIO;
        }
    }
    return nv_rs_pm_system_resume(dev);
}

/* Before a snapshot of the system memory, which then has the saved video memory in it. The kernel that loads an image
 * calls this too; in a test_resume its GPU is still off. */
static int nv_rs_pmops_freeze(struct device *dev)
{
    return nv_rs_pm_system_suspend(dev, NV_RS_PM_ACTION_HIBERNATE);
}

/* The image is written now, or the snapshot failed. A hibernation that fails from here on gets no other callback before
 * user tasks run: a saved GPU stays off, with the gate closed, until nv_rs_pm_quiesce() wakes it. */
static int nv_rs_pmops_thaw(struct device *dev)
{
    struct pci_dev *pdev = to_pci_dev(dev);

    if (pci_get_drvdata(pdev) && nv_rs_ga10x_asleep(nv_rs_pdev_gpu_id(pdev)))
        nv_rs_pm_image_made = true;
    else
        nv_rs_gate_open(dev);
    return 0;
}

static int nv_rs_pmops_poweroff(struct device *dev)
{
    (void)dev;
    return 0;
}

static int nv_rs_pmops_restore(struct device *dev)
{
    return nv_rs_pm_system_resume(dev);
}

static int nv_rs_pmops_runtime_resume(struct device *dev);

/* An idle sleep (idle_power.h): the programs' mappings are gone and GR0 is quiet. What is saved stays valid until
 * nv_rs_pm_idle_resume(): nothing reaches the GPU without waking it. */
static int nv_rs_pm_idle_suspend(struct pci_dev *pdev, u32 gpu_id)
{
    int error;

    if (nv_rs_dmabuf_any_live() || nv_rs_idle_was_taken(pdev))
        return -EBUSY;
    error = nv_rs_ga10x_sleep_save(gpu_id, false);
    if (error) {
        dev_warn(&pdev->dev, "idle sleep: not saved (%d), the GPU stays on\n", error);
        return -EBUSY; /* nv_rs_idle_try() gives the programs the GPU back */
    }
    error = nv_rs_pm_enter_d3hot(pdev, true);
    if (error)
        dev_warn(&pdev->dev, "idle sleep: the PCI configuration was not saved (%d)\n", error);
    nv_rs_idle_entered(pdev);
    return 0; /* saved and disabled: only a resume brings it back */
}

static int nv_rs_pm_idle_resume(struct device *dev, struct pci_dev *pdev, struct nv_rs_gpu_owner *owner, u32 gpu_id)
{
    int error = nv_rs_pm_power_on_saved(dev, pdev, owner);

    if (error) {
        /* The next use tries again. After a second failure the programs' state is given up, as after a system sleep
         * (nv_rs_pm_resume_last), and the GPU is restarted when it powers on. */
        if (nv_rs_idle_wake_failed(pdev) == 2) {
            dev_err(dev, "idle sleep: the GPU does not power on: its programs are lost, and it is tried again until it does\n");
            nv_rs_ga10x_sleep_discard(gpu_id);
            nv_rs_rmapi_fail_user_mappings(gpu_id);
            nv_rs_idle_restart_due(pdev);
            nv_rs_pm_restart_later();
        }
        nv_rs_pm_schedule_runtime_err_recovery(owner, gpu_id);
        return -EIO;
    }
    if (nv_rs_ga10x_sleep_restore(gpu_id, true) || !nv_rs_ga10x_sleep_end(gpu_id)) {
        /* Not from here: the restart changes the runtime PM state, which waits for this callback. */
        dev_err(dev, "idle sleep: the saved GPU state did not return: restarting the GPU without its programs\n");
        nv_rs_idle_resumed(pdev, false);
        nv_rs_pm_restart_soon();
        return 0;
    }
    nv_rs_idle_resumed(pdev, true);
    return 0;
}

static int nv_rs_pmops_runtime_suspend(struct device *dev)
{
    struct pci_dev *pdev = to_pci_dev(dev);
    struct nv_rs_gpu_owner *owner = pci_get_drvdata(pdev);
    void *gpu;
    u32 gpu_id;
    int decision, error = 0;

    if (!owner)
        return 0;
    if (nv_rs_ga10x_asleep(nv_rs_pdev_gpu_id(pdev)))
        return -EBUSY; /* off since a sleep, until nv_rs_pm_restart_fn() brings it back */
    if (!nv_rs_gpu_owner_trylock_diagnostic_open(owner))
        return -EBUSY;

    gpu = nv_rs_gpu_owner_state(owner);
    gpu_id = nv_rs_pdev_gpu_id(pdev);
    if (nv_rs_idle_is_sleep(pdev)) {
        error = nv_rs_pm_idle_suspend(pdev, gpu_id);
        nv_rs_gpu_owner_unlock_diagnostic_open(owner);
        return error;
    }
    decision = nv_rs_gpu_pm_runtime_suspend(gpu, nv_rs_gpu_owner_runtime_active(owner),
                                            nv_rs_gpu_owner_runtime_pm_parked(owner));
    if (decision == 1) {
        if (nv_rs_gpu_pm_verify_alive(gpu)) {
            error = nv_rs_rmapi_revoke_runtime_userd(gpu_id, true);
            if (error) {
                dev_warn(dev,
                         "lost-GPU BAR1 peer drain incomplete during runtime PM suspend (gpu_id=0x%08x, err=%d); refusing D3hot\n",
                         gpu_id, error);
                nv_rs_pm_revoke_lost_bus_master(pdev, owner, gpu_id);
                nv_rs_gpu_pm_runtime_resume_finish(gpu);
                nv_rs_gpu_owner_unlock_diagnostic_open(owner);
                return -EBUSY;
            }
            error = nv_rs_pm_suspend_lost(pdev, owner, gpu_id, true);
        } else {
            unsigned long pm_deadline = jiffies + 10 * HZ;
            u64 pm_gen, rmapi_pm_gen, rmapi_runtime_seq = 0;
            int native_err = 0;

            pm_gen = nv_rs_dmabuf_block_pdev_pm(pdev);
            rmapi_pm_gen = nv_rs_rmapi_pm_bar1_begin(gpu_id, &rmapi_runtime_seq);
            error = nv_rs_rmapi_revoke_runtime_userd_bounded(gpu_id, false, pm_deadline);
            if (!error)
                native_err = nv_rs_dmabuf_quiesce_pdev_bounded(pdev, pm_deadline, false);
            if (error || native_err) {
                nv_rs_dmabuf_restore_pdev_bounded(pdev, pm_deadline, pm_gen);
                nv_rs_rmapi_rollback_pm_bar1_bounded(gpu_id, pm_deadline,
                                                     nv_rs_gpu_owner_runtime_active(owner),
                                                     rmapi_pm_gen, rmapi_runtime_seq);
                nv_rs_gpu_pm_runtime_resume_finish(gpu);
                nv_rs_gpu_owner_unlock_diagnostic_open(owner);
                return -EBUSY;
            }
            nv_rs_dmabuf_commit_pdev_suspend(pdev);
            nv_rs_rmapi_commit_pm_bar1_suspend(gpu_id);
            error = nv_rs_pm_suspend_alive(pdev, owner, gpu_id, true);
        }
        if (error)
            error = nv_rs_pmops_runtime_resume(dev) ? -EIO : -EBUSY;
    } else if (decision < 0) {
        error = decision == -EAGAIN ? -EAGAIN : -EIO;
    }
    nv_rs_gpu_owner_unlock_diagnostic_open(owner);
    return error;
}

static int nv_rs_pmops_runtime_resume(struct device *dev)
{
    struct pci_dev *pdev = to_pci_dev(dev);
    struct nv_rs_gpu_owner *owner = pci_get_drvdata(pdev);
    void *gpu;
    u32 flags = 0;
    u32 gpu_id;
    u32 quarantine_state;
    int decision, error;

    if (!owner)
        return 0;
    gpu_id = nv_rs_pdev_gpu_id(pdev);
    if (nv_rs_idle_is_sleep(pdev) && nv_rs_ga10x_asleep(gpu_id))
        return nv_rs_pm_idle_resume(dev, pdev, owner, gpu_id);
    quarantine_state = nv_rs_gpu_pm_quarantine_state(gpu_id);
    if (quarantine_state == NV_RS_PM_QUARANTINE_PERMANENT) {
        nv_rs_gpu_pm_retry_retained_cleanup(gpu_id);
        nv_rs_pm_return_to_d3hot(pdev, false);
        dev_err(dev,
                "refusing runtime PM resume for permanently DMA-quarantined GSP session (gpu_id=0x%08x); leaving device in D3hot with bus mastering disabled\n",
                gpu_id);
        return -EIO;
    }
    {
        struct nv_rs_pci *lease = nv_rs_gpu_owner_pci_get(owner);
        bool suspend_revoked = lease && nv_rs_pci_is_suspend_dma_revoked(lease);
        if (lease)
            nv_rs_pci_put(lease);
        if (suspend_revoked) {
            if (!nv_rs_gpu_owner_runtime_stop_bounded(owner, 0)) {
                dev_warn(dev,
                         "pre-suspend runtime worker still active on runtime PM resume (gpu_id=0x%08x); leaving device in D3hot with bus mastering disabled\n",
                         gpu_id);
                nv_rs_pm_return_to_d3hot(pdev, false);
                nv_rs_pm_schedule_runtime_err_recovery(owner, gpu_id);
                return -EIO;
            }
            quarantine_state = nv_rs_gpu_pm_quarantine_state(gpu_id);
            if (quarantine_state == NV_RS_PM_QUARANTINE_PERMANENT) {
                nv_rs_gpu_pm_retry_retained_cleanup(gpu_id);
                nv_rs_pm_return_to_d3hot(pdev, false);
                dev_err(dev,
                        "refusing runtime PM resume for permanently DMA-quarantined GSP session (gpu_id=0x%08x); leaving device in D3hot with bus mastering disabled\n",
                        gpu_id);
                return -EIO;
            }
        }
    }
    gpu = nv_rs_gpu_owner_state(owner);
    decision = nv_rs_gpu_pm_runtime_resume_begin(gpu, &flags);
    if (decision < 0)
        return -EIO;
    if (decision == 1) {
        bool was_revoked = false;
        error = nv_rs_pm_power_on_and_verify(dev, pdev, owner, gpu, gpu_id,
                                             quarantine_state, &was_revoked);
        if (error) {
            /* Keep runtime-suspended state and restart_runtime intent intact when
             * power-on, retained-DMA recovery, BAR0 liveness, or lease verification
             * fails (device is back in D3hot with bus mastering disabled) and schedule
             * post-callback PM runtime error recovery so a later runtime resume invokes
             * this callback again. */
            nv_rs_pm_schedule_runtime_err_recovery(owner, gpu_id);
            return -EIO;
        }
        nv_rs_rmapi_runtime_userd_ready(gpu_id, true);
        if ((flags & NV_RS_PM_RESUME_RESTART_RUNTIME) && nv_rs_runtime_engines()) {
            struct nv_rs_pci *lease = nv_rs_gpu_owner_pci_get(owner);
            if (lease)
                nv_rs_pci_pm_resume_enter(lease);
            error = nv_rs_gpu_owner_runtime_start(owner);
            if (error && was_revoked && lease)
                nv_rs_pci_revoke_bus_master_for_suspend(lease);
            if (lease) {
                nv_rs_pci_pm_resume_leave(lease);
                nv_rs_pci_put(lease);
            }
            if (error) {
                dev_err(dev, "runtime engine bring-up failed on runtime PM resume (%d)\n",
                        error);
                nv_rs_rmapi_block_pm_bar1_admission(gpu_id);
                nv_rs_pm_return_to_d3hot(pdev, true);
                nv_rs_pm_schedule_runtime_err_recovery(owner, gpu_id);
                return -EIO;
            }
        }
        if (was_revoked)
            nv_rs_rmapi_engine_events_later();
        nv_rs_gpu_pm_runtime_resume_finish(gpu);
        nv_rs_rmapi_restore_bar1_suspend(gpu_id);
        nv_rs_dmabuf_restore_pdev(pdev);
        if (flags & NV_RS_PM_RESUME_FROM_SYSTEM)
            nv_rs_modeset_notify_resume(gpu_id);
    }
    return 0;
}

static const struct dev_pm_ops nv_rs_pm_ops = {
#if defined(CONFIG_PM_SLEEP) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_PM_RUNTIME))
    .prepare         = nv_rs_pmops_prepare,
    .complete        = nv_rs_pmops_complete,
#endif
    .suspend         = nv_rs_pmops_suspend,
    .resume          = nv_rs_pmops_resume,
    .suspend_noirq   = nv_rs_pmops_suspend_noirq,
    .resume_noirq    = nv_rs_pmops_resume_noirq,
    .freeze          = nv_rs_pmops_freeze,
    .thaw            = nv_rs_pmops_thaw,
    .poweroff        = nv_rs_pmops_poweroff,
    .restore         = nv_rs_pmops_restore,
    .runtime_suspend = nv_rs_pmops_runtime_suspend,
    .runtime_resume  = nv_rs_pmops_runtime_resume,
};
#endif /* CONFIG_PM */

/* Match stock 580.178.04 nv_pci_shutdown (nvidia/nv-pci.c:786-816): detach
 * modeset first (nvidia_modeset_remove), keep Bus Master enabled while the
 * bounded runtime-worker stop cleanly unloads any active GSP session, then
 * clear Bus Master Enable once the stop completes or its deadline expires. */
extern bool nv_rs_modeset_unregister_gpu(u32 gpu_id);
static void nv_rs_shutdown(struct pci_dev *pdev)
{
    struct nv_rs_gpu_owner *owner = pci_get_drvdata(pdev);
    if (owner) {
        /* shutdown does not wait for modeset opens: stock nv_pci_shutdown calls nv_pci_remove_helper with
         * block_if_gpu_in_use = false (615.71.09 nv-pci.c:2739, 2985) */
        (void)nv_rs_modeset_unregister_gpu(nv_rs_pdev_gpu_id(pdev));
        (void)nv_rs_gpu_owner_runtime_stop_bounded(owner, 3000);
    }
    pci_clear_master(pdev);
    udelay(1);
}

static bool nv_rs_aer_access_closed(struct nv_rs_gpu_owner *owner)
{
    struct nv_rs_pci *lease = nv_rs_gpu_owner_pci_get(owner);
    bool closed = true;

    if (lease) {
        closed = nv_rs_pci_is_removed(lease);
        nv_rs_pci_put(lease);
    }
    return closed;
}

static void nv_rs_aer_close_access(struct nv_rs_gpu_owner *owner)
{
    struct nv_rs_pci *lease = nv_rs_gpu_owner_pci_get(owner);

    if (lease) {
        nv_rs_pci_close_access(lease);
        nv_rs_pci_put(lease);
    }
}

static pci_ers_result_t nv_rs_aer_disconnect(struct pci_dev *pdev,
                                             struct nv_rs_gpu_owner *owner, u32 gpu_id)
{
    nv_rs_aer_close_access(owner);
    if (gpu_id)
        nv_rs_rmapi_schedule_revoke_lost(gpu_id);
    nv_rs_dmabuf_invalidate_pdev_nowait(pdev);
    return PCI_ERS_RESULT_DISCONNECT;
}

#define NV_RS_AER_OFFLINE_TIMEOUT_MS 250

static pci_ers_result_t nv_rs_aer_error_detected(struct pci_dev *pdev,
                                                 pci_channel_state_t state)
{
    struct nv_rs_gpu_owner *owner = pci_get_drvdata(pdev);
    struct nv_rs_pci *lease = nv_rs_gpu_owner_pci_get(owner);
    u32 gpu_id = owner ? nv_rs_pdev_gpu_id(pdev) : 0;
    bool permanent_failure = state == pci_channel_io_perm_failure;
    bool link_down = permanent_failure || state == pci_channel_io_frozen;
    /* Stock divergence SD-5185. Give an offline link one short budget for
     * worker retirement and peer-mapping drain before the recovery vote. */
    unsigned int stop_ms = link_down ? NV_RS_AER_OFFLINE_TIMEOUT_MS : 10000;
    unsigned long aer_deadline = jiffies + msecs_to_jiffies(stop_ms);
    bool worker_stopped = true;
    bool access_quiesced = true;
    bool diagnostic_quarantined = true;

    dev_err(&pdev->dev, "nvidia_rs: PCIe AER error detected (state=%d)\n", state);
    /* Contain DMA immediately before waiting on the runtime worker, bound the
     * wait so PCIe AER receives the recovery decision promptly, and reassert
     * Bus Master clear afterward in case an in-flight bring-up re-enabled it.
     * Close peer DMA-BUF admission and PM BAR1 admission immediately under
     * lightweight spinlocks so early disconnect exits and reversible -EBUSY
     * drain fallbacks cannot reopen a mapping window. */
    pci_clear_master(pdev);
    if (owner) {
        nv_rs_gpu_owner_set_aer_drain_ok(owner, false);
        if (permanent_failure)
            nv_rs_pci_close_access(lease);
        else if (link_down)
            nv_rs_pci_set_aer_mmio_blocked(lease, true);
        nv_rs_gpu_owner_set_aer_recovering(owner, true);
    }
    nv_rs_dmabuf_block_pdev_reason(pdev, NV_RS_DMABUF_BLOCK_AER, true);
    if (gpu_id)
        nv_rs_rmapi_block_pm_bar1_admission(gpu_id);
    if (owner) {
        bool diagnostic_busy, revoke_dma = false;

        diagnostic_busy = !nv_rs_gpu_owner_trylock_diagnostic_open(owner);
        if (!diagnostic_busy)
            nv_rs_gpu_owner_unlock_diagnostic_open(owner);
        else
            revoke_dma = !nv_rs_pci_aer_quiesce_until(lease, true, jiffies);
        /* runtime_lock also covers diagnostic first-open. Retry a deferred DMA
         * revoke only once the worker and diagnostic first-open have retired. */
        worker_stopped = nv_rs_gpu_owner_runtime_stop_bounded(owner, stop_ms);
        if (worker_stopped)
            access_quiesced = nv_rs_pci_aer_quiesce_until(lease, revoke_dma, aer_deadline);
        if (diagnostic_busy)
            diagnostic_quarantined = nv_rs_gpu_owner_aer_quarantine_diagnostic(
                owner, worker_stopped && access_quiesced ? aer_deadline : jiffies);
    }
    if (lease)
        nv_rs_pci_put(lease);
    pci_clear_master(pdev);
    /* Refuse slot reset if the runtime worker did not retire before the
     * deadline so the PCI core never resets the device while the worker can
     * still issue MMIO or re-enable Bus Master. Check this before perm-failure
     * revocation so AER never blocks on nv_rs_modeset_bar1_revoke_lock held
     * by the timed-out worker. */
    if (!worker_stopped || !access_quiesced || !diagnostic_quarantined ||
        (gpu_id && nv_rs_rmapi_runtime_retirement_pending(gpu_id, link_down && !permanent_failure))) {
        const char *reason = !worker_stopped ? "runtime worker or diagnostic open did not retire" :
                             !access_quiesced ? "PCI access still busy" :
                             !diagnostic_quarantined ? "diagnostic DMA quarantine still pending" :
                             "runtime engine retirement still pending";

        dev_err(&pdev->dev,
                "nvidia_rs: %s during AER; disconnecting device\n", reason);
        goto err_disconnect;
    }
    if (permanent_failure) {
        if (gpu_id) {
            int lost_err = nv_rs_rmapi_revoke_runtime_userd_bounded(gpu_id, true,
                                                                    aer_deadline);
            if (lost_err) {
                dev_warn(&pdev->dev,
                         "nvidia_rs: bounded permanent BAR1 revoke timed out during AER perm-failure (gpu_id=0x%08x, err=%d); scheduling async completion\n",
                         gpu_id, lost_err);
                nv_rs_rmapi_schedule_revoke_lost(gpu_id);
            }
        }
        nv_rs_dmabuf_invalidate_pdev_nowait(pdev);
        return PCI_ERS_RESULT_DISCONNECT;
    }
    /* Drain all foreign DMA-BUF BAR1 mappings (modeset PRIME and native P2P) and
     * fences before requesting slot reset so an importer cannot access BAR1 across
     * PCIe link reset. Bound lock waits so cross-GPU contention cannot stall AER. */
    if (!link_down)
        aer_deadline = jiffies + msecs_to_jiffies(stop_ms);
    {
        int bar1_err = 0;
        int native_err;

        if (gpu_id)
            bar1_err = nv_rs_rmapi_revoke_runtime_userd_bounded(gpu_id, false, aer_deadline);
        native_err = nv_rs_dmabuf_quiesce_pdev_bounded(pdev, aer_deadline, false);
        if (bar1_err || native_err) {
            dev_err(&pdev->dev,
                    "nvidia_rs: peer DMA-BUF BAR1 drain incomplete during AER (gpu_id=0x%08x, bar1_err=%d, native_err=%d); disconnecting device\n",
                    gpu_id, bar1_err, native_err);
            goto err_disconnect;
        }
        /* Always commit CPU-suspend containment before voting NEED_RESET, even
         * when diagnostic contention occurred at error_detected entry, so no
         * GEM/DMA-BUF CPU PTEs or new faults remain active across reset. */
        if (gpu_id &&
            nv_rs_rmapi_commit_pm_bar1_suspend_bounded(gpu_id, aer_deadline)) {
            dev_err(&pdev->dev,
                    "nvidia_rs: BAR1 suspend commit timed out during AER (gpu_id=0x%08x); disconnecting device\n",
                    gpu_id);
            goto err_disconnect;
        }
        if (nv_rs_dmabuf_commit_pdev_suspend_bounded(pdev, aer_deadline)) {
            dev_err(&pdev->dev,
                    "nvidia_rs: native DMA-BUF suspend commit timed out during AER (gpu_id=0x%08x); disconnecting device\n",
                    gpu_id);
            goto err_disconnect;
        }
    }
    if (owner)
        nv_rs_gpu_owner_set_aer_drain_ok(owner, true);
    return PCI_ERS_RESULT_NEED_RESET;

err_disconnect:
    return nv_rs_aer_disconnect(pdev, owner, gpu_id);
}

static DECLARE_WAIT_QUEUE_HEAD(nv_rs_aer_boot_wait);

static bool nv_rs_aer_bus_master_disabled(struct pci_dev *pdev)
{
    u16 cmd;

    return !pci_read_config_word(pdev, PCI_COMMAND, &cmd) &&
           cmd != U16_MAX && !(cmd & PCI_COMMAND_MASTER);
}

void nv_rs_pci_notify_boot_ended(void)
{
    wake_up_all(&nv_rs_aer_boot_wait);
}

static u32 nv_rs_aer_quarantine_state(u32 gpu_id, struct nv_rs_pci *lease, unsigned long deadline)
{
    return nv_rs_aer_wait_quarantine(gpu_id, lease, deadline, &nv_rs_aer_boot_wait, NULL);
}

static pci_ers_result_t nv_rs_aer_slot_reset(struct pci_dev *pdev)
{
    const unsigned int timeout_ms = 10000;
    struct nv_rs_gpu_owner *owner = pci_get_drvdata(pdev);
    u32 gpu_id = nv_rs_pdev_gpu_id(pdev);
    unsigned long deadline = jiffies + msecs_to_jiffies(timeout_ms);
    struct nv_rs_pci *lease = NULL;
    u32 quarantine_state;
    void *gpu;
    bool was_frozen, diagnostic_only, was_revoked = false;
    int bm_err;

    /* Bus Master stays off from here on, so the device cannot DMA while the bounded waits below run. Every
     * failure path below leaves it off; only the final restore turns it back on. */
    pci_clear_master(pdev);
    /* Refuse to restore Bus Master if error_detected did not complete a full
     * BAR1/native drain and suspend commit for this recovery attempt, or if a
     * stop that ran out of time closed the access for the rest of this binding. */
    if (!owner || !nv_rs_gpu_owner_aer_drain_ok(owner) || nv_rs_aer_access_closed(owner)) {
        dev_err(&pdev->dev,
                "nvidia_rs: AER error_detected did not complete BAR1 drain, or the access is closed, before slot_reset; disconnecting device\n");
        goto err_disconnect;
    }
    /* An admitted diagnostic open can still be on its way to reserving a boot slot. It waits only for the
     * time left in the shared recovery deadline. */
    {
        unsigned long now = jiffies;
        unsigned int diag_ms = time_before(now, deadline) ? jiffies_to_msecs(deadline - now) : 0;

        if (!nv_rs_gpu_owner_wait_diagnostic_open(owner, diag_ms)) {
            dev_err(&pdev->dev, "nvidia_rs: diagnostic open did not retire during AER slot_reset; disconnecting device\n");
            goto err_disconnect;
        }
    }
    lease = nv_rs_gpu_owner_pci_get(owner);
    if (!lease) {
        dev_err(&pdev->dev,
                "nvidia_rs: PCI lease unavailable on AER slot_reset (gpu_id=0x%08x); keeping bus mastering disabled and disconnecting device\n",
                gpu_id);
        goto err_disconnect;
    }
    quarantine_state = nv_rs_aer_quarantine_state(gpu_id, lease, deadline);
    if (quarantine_state == NV_RS_PM_QUARANTINE_PERMANENT) {
        if (!nv_rs_aer_bus_master_disabled(pdev)) {
            dev_err(&pdev->dev,
                    "nvidia_rs: could not confirm Bus Master disabled on AER slot_reset; disconnecting device\n");
            goto err_put_lease;
        }
        nv_rs_gpu_pm_retry_retained_cleanup(gpu_id);
        dev_err(&pdev->dev,
                "nvidia_rs: refusing AER slot_reset for permanently DMA-quarantined GSP session (gpu_id=0x%08x); disconnecting device\n",
                gpu_id);
        goto err_put_lease;
    }
    if (quarantine_state != NV_RS_PM_QUARANTINE_NONE) {
        dev_err(&pdev->dev,
                "nvidia_rs: GA10x boot did not retire during AER slot_reset (gpu_id=0x%08x, state=%u); disconnecting device\n",
                gpu_id, quarantine_state);
        goto err_put_lease;
    }

    if (pci_enable_device_mem(pdev)) {
        pci_clear_master(pdev);
        goto err_put_lease;
    }

    pci_clear_master(pdev);

    quarantine_state = nv_rs_aer_quarantine_state(gpu_id, lease, deadline);
    if (quarantine_state != NV_RS_PM_QUARANTINE_NONE) {
        dev_err(&pdev->dev,
                "nvidia_rs: AER slot_reset found DMA quarantine (gpu_id=0x%08x, state=%u); disconnecting device\n",
                gpu_id, quarantine_state);
        goto err_disable;
    }

    gpu = nv_rs_gpu_owner_state(owner);
    was_frozen = nv_rs_pci_is_aer_mmio_blocked(lease);
    /* The PCI reset is complete, even on kernels that still report a frozen
     * channel. Keep runtime and peer mappings inadmissible until resume. */
    nv_rs_pci_set_aer_mmio_blocked(lease, false);
    if (nv_rs_gpu_pm_verify_alive(gpu)) {
        dev_err(&pdev->dev,
                "nvidia_rs: GPU BAR0 PMC_BOOT_0 verification failed on AER slot_reset (gpu_id=0x%08x); disconnecting device\n",
                gpu_id);
        goto err_disable;
    }

    if (was_frozen) {
        if (!nv_rs_aer_bus_master_disabled(pdev) ||
            !nv_rs_rmapi_aer_finish_retirement(lease, gpu_id, timeout_ms) ||
            !nv_rs_aer_bus_master_disabled(pdev)) {
            dev_err(&pdev->dev,
                    "nvidia_rs: AER slot_reset could not complete frozen engine retirement with Bus Master disabled (gpu_id=0x%08x)\n",
                    gpu_id);
            goto err_disable;
        }
    }
    /* Verify again after the retirement retry and before enabling any DMA. */
    if (nv_rs_rmapi_runtime_retirement_pending(gpu_id, false) ||
        nv_rs_aer_quarantine_state(gpu_id, lease, deadline) != NV_RS_PM_QUARANTINE_NONE) {
        dev_err(&pdev->dev,
                "nvidia_rs: engine retirement or DMA quarantine persists after AER slot_reset (gpu_id=0x%08x)\n",
                gpu_id);
        goto err_disable;
    }

    diagnostic_only = nv_rs_gpu_is_diagnostic_only(gpu);
    if (nv_rs_pci_is_suspend_dma_revoked(lease)) {
        if (!nv_rs_gpu_owner_runtime_stop_bounded(owner, 0) ||
            nv_rs_aer_quarantine_state(gpu_id, lease, deadline) != NV_RS_PM_QUARANTINE_NONE ||
            nv_rs_rmapi_runtime_retirement_pending(gpu_id, false)) {
            dev_err(&pdev->dev,
                    "nvidia_rs: AER slot_reset cannot clear suspend DMA revocation (gpu_id=0x%08x); keeping bus mastering disabled and disconnecting device\n",
                    gpu_id);
            goto err_disable;
        }
        /* A diagnostic-only GPU keeps Bus Master off and its DMA revoked. */
        if (!diagnostic_only)
            was_revoked = nv_rs_pci_clear_suspend_dma_revoked(lease);
    }
    if (!diagnostic_only) {
        bm_err = nv_rs_pci_aer_restore_bus_master(lease);
        if (bm_err) {
            if (was_revoked)
                nv_rs_pci_revoke_bus_master_for_suspend(lease);
            dev_err(&pdev->dev,
                    "nvidia_rs: AER slot_reset Bus Master restore via PCI lease failed (gpu_id=0x%08x, err=%d)\n",
                    gpu_id, bm_err);
            goto err_disable;
        }
    }
    nv_rs_pci_put(lease);
    if (was_revoked)
        nv_rs_rmapi_engine_events_later();
    nv_rs_rmapi_runtime_userd_ready(gpu_id, true);
    return PCI_ERS_RESULT_RECOVERED;

err_disable:
    /* Slot reset may have reopened MMIO. Close the lease before joining any
     * access admitted since the error_detected drain. */
    if (!lease)
        lease = nv_rs_gpu_owner_pci_get(owner);
    if (lease)
        nv_rs_pci_close_access(lease);
    pci_clear_master(pdev);
    if (!nv_rs_pci_aer_quiesce_until(lease, false,
                                     jiffies + msecs_to_jiffies(NV_RS_AER_OFFLINE_TIMEOUT_MS))) {
        dev_warn(&pdev->dev,
                 "nvidia_rs: PCI access drain unconfirmed after failed AER slot_reset; leaving memory decoding enabled\n");
    } else if (pci_is_enabled(pdev)) {
        pci_disable_device(pdev);
    }
err_put_lease:
    if (lease)
        nv_rs_pci_put(lease);
err_disconnect:
    return nv_rs_aer_disconnect(pdev, owner, gpu_id);
}

static void nv_rs_aer_resume(struct pci_dev *pdev)
{
    struct nv_rs_gpu_owner *owner = pci_get_drvdata(pdev);

    if (owner) {
        u32 gpu_id = nv_rs_pdev_gpu_id(pdev);

        /* A bridge recovery vote may still reach this callback after this
         * function disconnected. Leave its worker join to removal. */
        if (nv_rs_aer_access_closed(owner) ||
            !nv_rs_gpu_owner_runtime_stop_bounded(owner, 10000)) {
            /* slot_reset may have enabled Bus Master again. A closed lease refuses to set it. */
            pci_clear_master(pdev);
            nv_rs_aer_disconnect(pdev, owner, gpu_id);
            dev_warn(&pdev->dev,
                     "nvidia_rs: AER stop was not confirmed or PCI access stayed closed; leaving recovery closed\n");
            return;
        }
        /* Restore native DMA-BUF admission before NVKMS so a contended global
         * KMS lock cannot leave native DMA-BUFs blocked after slot reset. Keep
         * aer_recovering set until both restores complete so runtime startup
         * cannot proceed while BAR1 restore is still pending. */
        nv_rs_dmabuf_restore_aer_pdev(pdev);
        if (gpu_id)
            nv_rs_rmapi_restore_bar1_suspend(gpu_id);
        nv_rs_gpu_owner_set_aer_drain_ok(owner, false);
        nv_rs_gpu_owner_set_aer_recovering(owner, false);
    } else {
        nv_rs_dmabuf_restore_aer_pdev(pdev);
    }
    dev_info(&pdev->dev, "nvidia_rs: PCIe AER resume complete\n");
}

static const struct pci_error_handlers nv_rs_err_handlers = {
    .error_detected = nv_rs_aer_error_detected,
    .slot_reset     = nv_rs_aer_slot_reset,
    .resume         = nv_rs_aer_resume,
};

static const struct pci_device_id nv_rs_ids[] = {
    { .vendor = 0x10de, .device = PCI_ANY_ID, .subvendor = PCI_ANY_ID,
      .subdevice = PCI_ANY_ID, .class = PCI_BASE_CLASS_DISPLAY << 16,
      .class_mask = 0xff0000 },
    {0}
};
/* No MODULE_DEVICE_TABLE: do not autoload/compete for devices by product list. */

/* RM node init finishes before PCI registration. Unregistering the PCI driver
 * drains these readers before RM node exit clears its ownership records. */
#define NV_RS_DRIVER_VALUE_RO(name, format, value)                      \
    static ssize_t name##_show(struct device_driver *driver, char *buf) \
    {                                                                  \
        return nv_rs_sysfs_emit(buf, format "\n", value);                     \
    }                                                                  \
    static DRIVER_ATTR_RO(name)

NV_RS_DRIVER_VALUE_RO(selected_profile, "%s", nv_rs_rmapi_selected_profile());
NV_RS_DRIVER_VALUE_RO(configured_major_supported, "%d", nv_rs_rmapi_driver_version_supported());
NV_RS_DRIVER_VALUE_RO(standard_nodes_registered, "%d", nv_rs_rmapi_owns_standard_nodes());
NV_RS_DRIVER_VALUE_RO(owns_nvidia_procfs, "%d", nv_rs_rmapi_owns_nvidia_procfs());
#undef NV_RS_DRIVER_VALUE_RO

/* `echo 0000:01:00.0 > /sys/bus/pci/drivers/nvidia_rs/release_retained`: resets an unbound GPU by FLR and then frees
 * the memory that failed teardowns kept from it, whose module pins make rmmod fail (stock divergence SD-49). Root
 * asks for it by name; the driver never resets a GPU for this on its own. The quarantine of the slot itself lasts
 * until the module is reloaded. */
static ssize_t release_retained_store(struct device_driver *driver, const char *buf, size_t count)
{
#if defined(KBUILD_MODNAME) && !defined(NV_RS_GPL_FLR)
    (void)driver; (void)buf; (void)count;
    return -EOPNOTSUPP;
#else
    struct device *dev = bus_find_device_by_name(&pci_bus_type, NULL, buf);
    struct pci_dev *pdev;
    unsigned int freed = 0;
    bool flr_done = false;
    int error;

    if (!dev)
        return -ENODEV;
    pdev = to_pci_dev(dev);
    /* Any PCI function can be named here: one that nothing was kept for, or another driver's, is not even woken.
     * Asked again under the device lock. */
    if (!nv_rs_has_retained(dev)) {
        error = -ENOENT;
        goto out;
    }
    /* With an upstream bridge that may sleep, nothing read from the GPU could be trusted. */
    error = pm_runtime_resume_and_get(dev);
    if (error)
        goto out;
    /* Not pci_dev_lock(): Linux 5.15 does not export it. */
    if (!pci_dev_trylock(pdev)) {
        error = -EBUSY;
        goto out_put;
    }
#if defined(CONFIG_PCI_IOV) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_SRIOV))
    /* The FLR would take the virtual functions down with it. */
    if (pci_num_vf(pdev) > 0 || nv_rs_sriov_teardown_pending(pdev))
        error = -EBUSY;
    else
#endif
        error = nv_rs_has_retained(dev) ? nv_rs_pci_flr_unbound(pdev) : -ENOENT;
    /* The display buffers parked for this GPU go back when the module unloads, as after a confirmed stop. Recorded
     * before anything is freed, because a second write finds nothing kept and could not make up for it. */
    if (!error && !nv_rs_modeset_dma_note_gpu_quiescence(nv_rs_pdev_gpu_id(pdev), 0, true))
        error = -ENOSPC;
    if (!error) {
        flr_done = true;
        nv_rs_modeset_clear_disp_instmem(nv_rs_pdev_gpu_id(pdev));
        freed = nv_rs_free_retained(dev);
        if (nv_rs_has_retained(dev))
            error = -EBUSY;
    }
    pci_dev_unlock(pdev);
out_put:
    pm_runtime_put_noidle(dev);
out:
    if (error && flr_done)
        dev_warn(dev, "nvidia_rs: FLR done, %u retained sets freed, but retained memory remains (%d)\n",
                 freed, error);
    else if (error)
        dev_warn(dev, "nvidia_rs: release_retained refused or failed (%d); nothing was freed\n", error);
    else
        dev_info(dev, "nvidia_rs: FLR done, %u retained sets freed; reload nvidia_rs before binding this GPU again\n",
                 freed);
    put_device(dev);
    return error ? error : count;
#endif /* NV_RS_GPL_FLR */
}
static DRIVER_ATTR_WO(release_retained);
static struct attribute *nv_rs_driver_attrs[] = {
    &driver_attr_release_retained.attr,
    &driver_attr_selected_profile.attr,
    &driver_attr_configured_major_supported.attr,
    &driver_attr_standard_nodes_registered.attr,
    &driver_attr_owns_nvidia_procfs.attr,
    NULL
};
ATTRIBUTE_GROUPS(nv_rs_driver);

/* The driver core adds dev_groups after probe and drains active reads before
 * .remove drops drvdata. The callbacks can read the owner without taking the
 * device lock or acquiring a runtime/PCI reference. Each file is independent. */
#define NV_RS_BINDING_SHOW(_name, _emit)                                         \
    static ssize_t _name##_show(struct device *dev,                              \
                                struct device_attribute *attr, char *buf)       \
    {                                                                           \
        struct nv_rs_gpu_owner *owner = pci_get_drvdata(to_pci_dev(dev));         \
                                                                                \
        if (!owner)                                                             \
            return -ENODEV;                                                      \
        return (_emit);                                                         \
    }

#define NV_RS_BINDING_ATTR_RO(_name, _emit)                                      \
    NV_RS_BINDING_SHOW(_name, _emit)                                              \
    static DEVICE_ATTR_RO(_name)

#define NV_RS_BINDING_VALUE_RO(_name, _format, _value) \
    NV_RS_BINDING_ATTR_RO(_name, nv_rs_sysfs_emit(buf, _format "\n", (_value)))

NV_RS_BINDING_VALUE_RO(chip_id, "0x%x", nv_rs_gpu_chip_id(nv_rs_gpu_owner_state(owner)));
NV_RS_BINDING_VALUE_RO(diagnostic_only, "%d",
                       nv_rs_gpu_is_diagnostic_only(nv_rs_gpu_owner_state(owner)));
/* Probe arms RTD3 on every successful binding when these load-only parameters allow it. */
NV_RS_BINDING_VALUE_RO(rtd3_armed, "%d", nv_rs_rtd3_active());
NV_RS_BINDING_VALUE_RO(system_resume_failed, "%d",
                       nv_rs_gpu_pm_has_resume_failed(nv_rs_gpu_owner_state(owner)));
NV_RS_BINDING_VALUE_RO(resume_count, "%u", nv_rs_gpu_pm_resume_count(nv_rs_gpu_owner_state(owner)));
NV_RS_BINDING_VALUE_RO(aer_recovering, "%d", nv_rs_gpu_owner_aer_recovering(owner));
#undef NV_RS_BINDING_VALUE_RO

static ssize_t nv_rs_emit_worker_state(const struct nv_rs_gpu_owner *owner, char *buf)
{
    const char *state = nv_rs_gpu_owner_worker_state(owner);

    return state ? nv_rs_sysfs_emit(buf, "%s\n", state) : -ENODATA;
}
NV_RS_BINDING_ATTR_RO(worker_state, nv_rs_emit_worker_state(owner, buf));

/* Read the current runtime's saved BAR1 observation (stock divergence SD-5029). */
static ssize_t nv_rs_emit_bar1_static_bytes(const struct nv_rs_gpu_owner *owner, char *buf)
{
    u64 bytes;
    int error = nv_rs_gpu_owner_read_bar1_static_bytes(owner, &bytes);

    return error ? error : nv_rs_sysfs_emit(buf, "%llu\n", (unsigned long long)bytes);
}
NV_RS_BINDING_ATTR_RO(bar1_static_bytes, nv_rs_emit_bar1_static_bytes(owner, buf));
#undef NV_RS_BINDING_ATTR_RO

/* Stock divergence SD-243. Report effective capacity and client heap counts from one publication. */
struct nv_rs_vram_attribute {
    struct device_attribute dev_attr;
    size_t offset;
};

static ssize_t nv_rs_emit_vram(const struct nv_rs_gpu_owner *owner,
                             struct device_attribute *attr, char *buf)
{
    const struct nv_rs_vram_attribute *vram =
        container_of(attr, struct nv_rs_vram_attribute, dev_attr);
    struct nv_rs_client_vram_snapshot snapshot;
    const u64 *value;
    int error;

    error = nv_rs_gpu_owner_read_client_vram(owner, &snapshot);
    if (error)
        return error;

    value = (const u64 *)((const char *)&snapshot + vram->offset);
    return nv_rs_sysfs_emit(buf, "%llu\n", (unsigned long long)*value);
}
NV_RS_BINDING_SHOW(nv_rs_vram, nv_rs_emit_vram(owner, attr, buf))
#undef NV_RS_BINDING_SHOW

#define NV_RS_VRAM_ATTR_RO(_name, _field)                                            \
    static struct nv_rs_vram_attribute nv_rs_attr_##_name = {                        \
        .dev_attr = __ATTR(_name, 0444, nv_rs_vram_show, NULL),                       \
        .offset = offsetof(struct nv_rs_client_vram_snapshot, _field),              \
    }

NV_RS_VRAM_ATTR_RO(vram_snapshot_seq, revision);
NV_RS_VRAM_ATTR_RO(vram_total_bytes, effective_total);
NV_RS_VRAM_ATTR_RO(vram_heap_total_bytes, heap_total);
NV_RS_VRAM_ATTR_RO(vram_heap_free_bytes, heap_free);
NV_RS_VRAM_ATTR_RO(vram_largest_free_bytes, largest_free);
#undef NV_RS_VRAM_ATTR_RO

static umode_t nv_rs_binding_attr_visible(struct kobject *kobj, struct attribute *attr, int index)
{
    struct device_attribute *dev_attr = container_of(attr, struct device_attribute, attr);
    struct pci_dev *pdev = to_pci_dev(kobj_to_dev(kobj));

    /* Match the verified VRAM publisher's PCI IDs. Hwmon has its own admission policy. */
    if (dev_attr->show == nv_rs_vram_show &&
        (pdev->vendor != PCI_VENDOR_ID_NVIDIA || (pdev->device != 0x1dba && pdev->device != 0x1db4)))
        return 0;
    return attr->mode;
}

static struct attribute *nv_rs_binding_attrs[] = {
    &dev_attr_chip_id.attr,
    &dev_attr_diagnostic_only.attr,
    &dev_attr_rtd3_armed.attr,
    &dev_attr_system_resume_failed.attr,
    &dev_attr_resume_count.attr,
    &dev_attr_aer_recovering.attr,
    &dev_attr_worker_state.attr,
    &dev_attr_bar1_static_bytes.attr,
    &nv_rs_attr_vram_snapshot_seq.dev_attr.attr,
    &nv_rs_attr_vram_total_bytes.dev_attr.attr,
    &nv_rs_attr_vram_heap_total_bytes.dev_attr.attr,
    &nv_rs_attr_vram_heap_free_bytes.dev_attr.attr,
    &nv_rs_attr_vram_largest_free_bytes.dev_attr.attr,
    NULL
};
static const struct attribute_group nv_rs_binding_group = {
    .name = "nvdriver",
    .attrs = nv_rs_binding_attrs,
    .is_visible = nv_rs_binding_attr_visible,
};
static const struct attribute_group *nv_rs_binding_groups[] = {
    &nv_rs_binding_group,
    NULL
};

static struct pci_driver nv_rs_driver = {
    .name = "nvidia_rs", .id_table = nv_rs_ids,
    .probe = nv_rs_probe, .remove = nv_rs_remove,
#if defined(CONFIG_PCI_IOV) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_SRIOV))
    .sriov_configure = nv_rs_sriov_configure,
#endif
    .shutdown = nv_rs_shutdown,
    .err_handler = &nv_rs_err_handlers,
    .groups = nv_rs_driver_groups,
    .dev_groups = nv_rs_binding_groups,
/* stock divergence SD-5223: non-GPL PM/SR-IOV/FLR fallbacks. */
#if defined(CONFIG_PM) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_PM_RUNTIME))
    .driver.pm = &nv_rs_pm_ops,
#endif
};
int nv_rs_pci_driver_register(void)
{
    int error;
#if defined(CONFIG_PCI_IOV) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_SRIOV))
    nv_rs_sriov_wq = alloc_ordered_workqueue("nv_rs_sriov", 0);
    if (!nv_rs_sriov_wq)
        return -ENOMEM;
#endif
    error = nv_rs_gpu_owner_queue_init();
    if (error) {
#if defined(CONFIG_PCI_IOV) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_SRIOV))
        nv_rs_sriov_drain_and_destroy_wq();
#endif
        return error;
    }
    nv_rs_acpi_power_init();
/* stock divergence SD-5223: non-GPL PM/SR-IOV/FLR fallbacks. */
#if defined(CONFIG_PM) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_PM_RUNTIME))
    nv_rs_pm_allow_work();
#endif
    error = pci_register_driver(&nv_rs_driver);
    if (error) {
        nv_rs_gsp_clk_override_exit();
        nv_rs_laptop_tgp_exit();
        nv_rs_acpi_power_exit();
#if defined(CONFIG_PCI_IOV) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_SRIOV))
        nv_rs_sriov_drain_and_destroy_wq();
#endif
        nv_rs_gpu_owner_queue_destroy();
        return error;
    }
    error = nv_rs_platform_driver_register();
    if (error) {
/* stock divergence SD-5223: non-GPL PM/SR-IOV/FLR fallbacks. */
#if defined(CONFIG_PM) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_PM_RUNTIME))
        nv_rs_pm_stop_and_drain_work();
#endif
        nv_rs_rmapi_stop_backing_reclaim();
        pci_unregister_driver(&nv_rs_driver);
        nv_rs_gsp_clk_override_exit();
        nv_rs_laptop_tgp_exit();
        nv_rs_acpi_power_exit();
#if defined(CONFIG_PCI_IOV) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_SRIOV))
        nv_rs_sriov_drain_and_destroy_wq();
#endif
        nv_rs_gpu_owner_queue_destroy();
        nv_rs_pci_ro_exit();
        return error;
    }
/* stock divergence SD-5223: non-GPL PM/SR-IOV/FLR fallbacks. */
#if defined(CONFIG_PM) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_PM_RUNTIME))
    (void)register_pm_notifier(&nv_rs_pm_notifier); /* cannot fail */
#endif
    return 0;
}
void nv_rs_pci_driver_unregister(void)
{
/* stock divergence SD-5223: non-GPL PM/SR-IOV/FLR fallbacks. */
#if defined(CONFIG_PM) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_PM_RUNTIME))
    (void)unregister_pm_notifier(&nv_rs_pm_notifier);
    /* Block new queueing and drain both PM workers while nv_rs_driver is still registered. */
    nv_rs_pm_stop_and_drain_work();
#endif
    nv_rs_rmapi_stop_backing_reclaim();
    nv_rs_platform_driver_unregister();
    pci_unregister_driver(&nv_rs_driver);
    nv_rs_gsp_clk_override_exit();
    nv_rs_laptop_tgp_exit();
    nv_rs_acpi_power_exit();
#if defined(CONFIG_PCI_IOV) && (!defined(KBUILD_MODNAME) || defined(NV_RS_GPL_SRIOV))
    nv_rs_sriov_drain_and_destroy_wq();
#endif
    /* External GPU leases and active/unrestored GV100 P0/VOLT recovery slots
     * pin THIS_MODULE so rmmod returns -EBUSY until the same die rebinds with
     * verified restoration or completes a verified cold reset (a permanently
     * removed die keeps the pin until host reboot). PCI DMA also pins the module
     * until the function is unbound and any retained DMA drains or disconnects. */
    nv_rs_gpu_owner_queue_destroy();
    nv_rs_pci_ro_exit();
}
