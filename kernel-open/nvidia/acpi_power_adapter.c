// SPDX-License-Identifier: LicenseRef-MITNC-1.1
/* ACPI AC-adapter (_PSR) and GPU D-notifier (0xD1..0xD5) power-source bridge
 * matching OpenRM 580.178.04 nv-acpi.c / osapi.c / osinit.c / kern_perf_pwr.c. */
#include <linux/acpi.h>
#include <linux/atomic.h>
#include <linux/jiffies.h>
#include <linux/mutex.h>
#include <linux/pci.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/types.h>
#include <linux/uuid.h>
#include <linux/workqueue.h>
#include "acpi_power_adapter.h"
#include "idle_power.h"
#include "nv_rs_nongpl.h"
#include "nv_rs_pci_id.h"
#include "nv_rs_wq.h"
#include "pci_adapter.h"

#if defined(CONFIG_ACPI) && defined(CONFIG_X86)

extern void nv_rs_rmapi_node_lock(void);
extern void nv_rs_rmapi_node_unlock(void);
extern int nv_rs_ga10x_set_power_source(u32 gpu_id,
                                        u32 on_battery,
                                        u32 *out_aux_state,
                                        bool *out_has_aux);
extern int nv_rs_ga10x_set_aux_power_state(u32 gpu_id,
                                           u32 aux_state,
                                           u32 *out_aux_state,
                                           bool *out_has_aux);
extern void nv_rs_laptop_tgp_on_power_transition(bool reset_budget, bool queue_immediate,
                                                 bool force_rollback);
extern void nv_rs_ga10x_nvpcf_event(void);

#define NV_RS_ACPI_MAX_GPUS 32
#define NV_RS_PSR_RETRY_MS  250u
#define NV_RS_PSR_MAX_RETRIES 4u

#define NV_RS_ACPI_POWER_SOURCE_BUS_CHANGE 0x00u
#define NV_RS_ACPI_POWER_SOURCE_CHANGE     0x80u
#define NV_RS_ACPI_NOTIFY_POWER_LEVEL_D1   0xd1u
#define NV_RS_ACPI_NOTIFY_POWER_LEVEL_D5   0xd5u
/* ACPI 6.5 B.6: an output was switched by the user, and a display was plugged in or out. */
#define NV_RS_ACPI_NOTIFY_DISPLAY_SWITCH   0x80u
#define NV_RS_ACPI_NOTIFY_DISPLAY_CHANGE   0x81u
#define NV_RS_ACPI_NVPCF_EVENT_CHANGE      0xc0u
#define NV_RS_NVPCF_DSM_REV                0x200u

#define NV_RS_GPS_2X_REV                   0x200u
#define NV_RS_GPS_1X_REV                   0x100u
#define NV_RS_GPS_FUNC_REQUESTDXSTATE      0x12u
#define NV_RS_GPS_FUNC_GETCALLBACKS        0x13u

#define NV_RS_NBCI_REV                     0x102u
#define NV_RS_NBCI_FUNC_CALLBACKS          0x13u
#define NV_RS_NVHG_REV                     0x102u
#define NV_RS_NVHG_FUNC_CALLBACKS          0x13u
#define NV_RS_MXM_REV                      0x300u
#define NV_RS_MXM_FUNC_MXCB                0x19u

#define NV_RS_CALLBACKS_POSTPOWERSTATE_BIT (1u << 2)
#define NV_RS_DSM_ERROR_UNSPECIFIED        0x80000001u
#define NV_RS_DSM_ERROR_PARM_INVALID       0x80000003u

static const guid_t nv_rs_gps_guid = GUID_INIT(
    0xA3132D01u, 0x8CDAu, 0x49BAu,
    0xA5u, 0x2Eu, 0xBCu, 0x9Du, 0x46u, 0xDFu, 0x6Bu, 0x81u);
static const guid_t nv_rs_nbci_guid = GUID_INIT(
    0xD4A50B75u, 0x65C7u, 0x46F7u,
    0xBFu, 0xB7u, 0x41u, 0x51u, 0x4Cu, 0xEAu, 0x02u, 0x44u);
static const guid_t nv_rs_nvhg_guid = GUID_INIT(
    0x9D95A0A0u, 0x0060u, 0x4D48u,
    0xB3u, 0x4Du, 0x7Eu, 0x5Fu, 0xEAu, 0x12u, 0x9Fu, 0xD4u);
static const guid_t nv_rs_mxm_guid = GUID_INIT(
    0x4004A400u, 0x917Du, 0x4CF2u,
    0xB8u, 0x9Cu, 0x79u, 0xB6u, 0x2Fu, 0xD5u, 0x56u, 0x65u);
static const guid_t nv_rs_nvpcf_guid = GUID_INIT(
    0x36b49710u, 0x2483u, 0x11e7u,
    0x95u, 0x98u, 0x08u, 0x00u, 0x20u, 0x0cu, 0x9au, 0x66u);

struct nv_rs_acpi_slot {
    bool in_use;
    bool removing;
    bool notify_installed;
    bool post_cb_valid;
    bool psr_synced;
    bool psr_failed_valid;
    u32 gpu_id;
    u32 psr_last_ac;
    u32 psr_failed_ac;
    u8 psr_retries;
    u8 dnot_retries;
    int pending_aux;
    int last_aux; /* level of the last D-notifier, -1 before the first one */
    spinlock_t dnot_lock;
    struct pci_dev *pdev;
    acpi_handle dev_handle;
    guid_t post_cb_guid;
    u32 post_cb_rev;
    u32 post_cb_subfunc;
    struct delayed_work dnot_work;
};

static DEFINE_MUTEX(acpi_slots_lock);
static struct nv_rs_acpi_slot acpi_slots[NV_RS_ACPI_MAX_GPUS];

static acpi_handle psr_device_handle;
static bool psr_handler_installed;
static DEFINE_MUTEX(psr_state_lock);
static bool psr_logged;
static u32 psr_logged_ac;
static u8 psr_read_retries;
static bool psr_failed_tgp;
static atomic_t psr_exiting = ATOMIC_INIT(0);

static DEFINE_MUTEX(nvpcf_lock);
static acpi_handle nvpcf_device_handle;
static bool nvpcf_handler_installed;
static atomic_t nvpcf_present = ATOMIC_INIT(0);
static atomic_t nvpcf_event_count = ATOMIC_INIT(0);
#ifdef KBUILD_MODNAME
static atomic_t psr_in_flight = ATOMIC_INIT(0);
static DECLARE_WAIT_QUEUE_HEAD(psr_idle_wq);
#endif

static void nv_rs_acpi_psr_work_fn(struct work_struct *work);
#ifdef KBUILD_MODNAME
static DECLARE_DELAYED_WORK(psr_work, nv_rs_acpi_psr_work_fn);
#else
static DECLARE_WORK(psr_work, nv_rs_acpi_psr_work_fn);
#endif
static void nv_rs_acpi_psr_retry_fn(struct work_struct *work);
static DECLARE_DELAYED_WORK(psr_retry_work, nv_rs_acpi_psr_retry_fn);

static int nv_rs_acpi_eval_dsm_u32(acpi_handle handle,
                                   const guid_t *guid,
                                   u32 rev,
                                   u32 subfunc,
                                   u32 arg_val,
                                   u32 *out_val)
{
    union acpi_object argv4;
    union acpi_object *obj;
    u32 in_buf = arg_val;
    int rc = -ENODATA;

    if (!handle || !acpi_check_dsm(handle, guid, rev, BIT_ULL(subfunc)))
        return -ENODEV;

    argv4.buffer.type = ACPI_TYPE_BUFFER;
    argv4.buffer.length = sizeof(in_buf);
    argv4.buffer.pointer = (u8 *)&in_buf;
    obj = acpi_evaluate_dsm(handle, guid, rev, subfunc, &argv4);
    if (!obj)
        return -EIO;

    if (obj->type == ACPI_TYPE_BUFFER && obj->buffer.length >= sizeof(u32) &&
        obj->buffer.pointer) {
        u32 val = 0;

        memcpy(&val, obj->buffer.pointer, sizeof(val));
        if (val >= NV_RS_DSM_ERROR_UNSPECIFIED && val <= NV_RS_DSM_ERROR_PARM_INVALID) {
            rc = -EIO;
        } else {
            if (out_val)
                *out_val = val;
            rc = 0;
        }
    } else if (obj->type == ACPI_TYPE_INTEGER) {
        u32 val = (u32)obj->integer.value;

        if (val >= NV_RS_DSM_ERROR_UNSPECIFIED && val <= NV_RS_DSM_ERROR_PARM_INVALID) {
            rc = -EIO;
        } else {
            if (out_val)
                *out_val = val;
            rc = 0;
        }
    }
    ACPI_FREE(obj);
    return rc;
}

static void nv_rs_acpi_probe_post_cb(acpi_handle handle,
                                     bool *out_valid,
                                     guid_t *out_guid,
                                     u32 *out_rev,
                                     u32 *out_subfunc)
{
    static const struct {
        const guid_t *guid;
        u32 rev;
        u32 subfunc;
        bool is_gps_1x;
    } cands[] = {
        { &nv_rs_nbci_guid, NV_RS_NBCI_REV, NV_RS_NBCI_FUNC_CALLBACKS, false },
        { &nv_rs_nvhg_guid, NV_RS_NVHG_REV, NV_RS_NVHG_FUNC_CALLBACKS, false },
        { &nv_rs_mxm_guid,  NV_RS_MXM_REV,  NV_RS_MXM_FUNC_MXCB,       false },
        { &nv_rs_gps_guid,  NV_RS_GPS_2X_REV, NV_RS_GPS_FUNC_GETCALLBACKS, false },
        { &nv_rs_gps_guid,  NV_RS_GPS_1X_REV, NV_RS_GPS_FUNC_GETCALLBACKS, true },
    };
    bool gps_2x_ok = false;
    size_t i;

    *out_valid = false;
    if (!handle)
        return;

    for (i = 0; i < ARRAY_SIZE(cands); i++) {
        u32 mask = 0;
        if (cands[i].is_gps_1x && gps_2x_ok)
            continue;
        if (nv_rs_acpi_eval_dsm_u32(handle, cands[i].guid,
                                    cands[i].rev, cands[i].subfunc, 0, &mask) == 0) {
            if (cands[i].rev == NV_RS_GPS_2X_REV && cands[i].guid == &nv_rs_gps_guid)
                gps_2x_ok = true;
            if (mask & NV_RS_CALLBACKS_POSTPOWERSTATE_BIT) {
                *out_valid = true;
                *out_guid = *cands[i].guid;
                *out_rev = cands[i].rev;
                *out_subfunc = cands[i].subfunc;
            }
        }
    }
}

static void nv_rs_acpi_post_cb_for_pdev(struct pci_dev *pdev, u32 aux_power_state)
{
    bool valid = false;
    guid_t guid = GUID_INIT(0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0);
    u32 rev = 0;
    u32 subfunc = 0;
    acpi_handle handle = NULL;
    int i;

    if (!pdev)
        return;

    mutex_lock(&acpi_slots_lock);
    for (i = 0; i < NV_RS_ACPI_MAX_GPUS; i++) {
        struct nv_rs_acpi_slot *slot = &acpi_slots[i];
        if (slot->in_use && !slot->removing && slot->pdev == pdev) {
            valid = slot->post_cb_valid;
            handle = slot->dev_handle;
            guid = slot->post_cb_guid;
            rev = slot->post_cb_rev;
            subfunc = slot->post_cb_subfunc;
            break;
        }
    }
    mutex_unlock(&acpi_slots_lock);

    if (valid && handle) {
        u32 arg = NV_RS_CALLBACKS_POSTPOWERSTATE_BIT | ((aux_power_state & 0xfu) << 4);
        (void)nv_rs_acpi_eval_dsm_u32(handle, &guid, rev, subfunc, arg, NULL);
    }
}

static void nv_rs_acpi_dnot_work_fn(struct work_struct *work)
{
    struct nv_rs_acpi_slot *slot = container_of(to_delayed_work(work),
                                                struct nv_rs_acpi_slot,
                                                dnot_work);
    unsigned long flags;
    int aux;
    u8 retries;
    u32 post_aux = 0;
    bool has_aux = false;
    bool requeue;
    int rc;

    for (;;) {
        if (READ_ONCE(slot->removing) || atomic_read(&psr_exiting))
            return;

        spin_lock_irqsave(&slot->dnot_lock, flags);
        aux = slot->pending_aux;
        slot->pending_aux = -1;
        retries = slot->dnot_retries;
        spin_unlock_irqrestore(&slot->dnot_lock, flags);

        if (aux < 0)
            return;

        dev_info(&slot->pdev->dev,
                 "nvidia_rs: ACPI D-notifier P%d -> AUX_POWER_STATE\n", aux);
        nv_rs_rmapi_node_lock();
        if (READ_ONCE(slot->removing)) {
            nv_rs_rmapi_node_unlock();
            return;
        }
        rc = nv_rs_ga10x_set_aux_power_state(slot->gpu_id, (u32)aux, &post_aux, &has_aux);
        nv_rs_rmapi_node_unlock();

        if (rc == 0) {
            if (has_aux && !READ_ONCE(slot->removing))
                nv_rs_acpi_post_cb_for_pdev(slot->pdev, post_aux);
            continue;
        }
        if (rc == -ENODEV || rc == -EOPNOTSUPP)
            continue;

        requeue = false;
        spin_lock_irqsave(&slot->dnot_lock, flags);
        if (slot->pending_aux < 0 && retries < NV_RS_PSR_MAX_RETRIES) {
            slot->pending_aux = aux;
            slot->dnot_retries = retries + 1;
            requeue = true;
            if (!READ_ONCE(slot->removing) && !atomic_read(&psr_exiting))
                queue_delayed_work(NV_RS_SYSTEM_PERCPU_WQ, &slot->dnot_work,
                                   msecs_to_jiffies(NV_RS_PSR_RETRY_MS));
        }
        spin_unlock_irqrestore(&slot->dnot_lock, flags);

        if (requeue && !READ_ONCE(slot->removing) && !atomic_read(&psr_exiting))
            return;
    }
}

static void nv_rs_acpi_dev_notify(acpi_handle handle, u32 event_type, void *data)
{
    struct nv_rs_acpi_slot *slot = data;
    unsigned long flags;
    (void)handle;

    if (!slot || READ_ONCE(slot->removing) || atomic_read(&psr_exiting))
        return;

    if (event_type >= NV_RS_ACPI_NOTIFY_POWER_LEVEL_D1 &&
        event_type <= NV_RS_ACPI_NOTIFY_POWER_LEVEL_D5) {
        spin_lock_irqsave(&slot->dnot_lock, flags);
        slot->pending_aux = (int)(event_type - NV_RS_ACPI_NOTIFY_POWER_LEVEL_D1);
        slot->last_aux = slot->pending_aux;
        slot->dnot_retries = 0;
        nv_rs_mod_delayed_work(NV_RS_SYSTEM_PERCPU_WQ, &slot->dnot_work, 0);
        spin_unlock_irqrestore(&slot->dnot_lock, flags);
    } else if (event_type == NV_RS_ACPI_NOTIFY_DISPLAY_SWITCH || event_type == NV_RS_ACPI_NOTIFY_DISPLAY_CHANGE) {
        /* A GPU in an idle sleep sees no monitor come or go; once it is back, DRM looks at its connectors. */
        nv_rs_idle_fault(slot->gpu_id);
    }
}

static int nv_rs_acpi_eval_psr(acpi_handle handle, u32 *ac_plugged)
{
    unsigned long long val = 0;
    acpi_status ast;

    if (!ac_plugged || !handle)
        return -ENODEV;

    ast = acpi_evaluate_integer(handle, "_PSR", NULL, &val);
    if (ACPI_FAILURE(ast))
        return -EIO;

    *ac_plugged = (val == 1ULL) ? 1u : 0u;
    return 0;
}

static int nv_rs_acpi_get_powersource(u32 *ac_plugged)
{
    return nv_rs_acpi_eval_psr(READ_ONCE(psr_device_handle), ac_plugged);
}

/* Must be called with psr_state_lock held and a pci_dev_get reference on pdev. */
static void nv_rs_acpi_deliver_psr_slot_locked(struct nv_rs_acpi_slot *slot,
                                               struct pci_dev *pdev,
                                               u32 gpu_id,
                                               u32 ac_plugged,
                                               bool *out_need_retry,
                                               u32 *out_post_aux,
                                               bool *out_has_aux,
                                               int *out_rc)
{
    u32 on_battery = ac_plugged ? 0u : 1u;
    u32 post_aux = 0;
    bool has_aux = false;
    int rc;

    nv_rs_rmapi_node_lock();
    rc = nv_rs_ga10x_set_power_source(gpu_id, on_battery, &post_aux, &has_aux);
    nv_rs_rmapi_node_unlock();

    mutex_lock(&acpi_slots_lock);
    if (slot->in_use && !slot->removing && slot->pdev == pdev) {
        if (rc == 0 || rc == -EOPNOTSUPP) {
            slot->psr_synced = true;
            slot->psr_last_ac = ac_plugged;
            slot->psr_failed_valid = false;
            slot->psr_retries = 0;
        } else if (rc != -ENODEV) {
            slot->psr_synced = false;
            if (!slot->psr_failed_valid || slot->psr_failed_ac != ac_plugged) {
                slot->psr_failed_valid = true;
                slot->psr_failed_ac = ac_plugged;
                slot->psr_retries = 1;
            } else if (slot->psr_retries < 255u) {
                slot->psr_retries++;
            }
            if (slot->psr_retries < NV_RS_PSR_MAX_RETRIES)
                *out_need_retry = true;
        }
    }
    mutex_unlock(&acpi_slots_lock);

    *out_post_aux = post_aux;
    *out_has_aux = has_aux;
    *out_rc = rc;
}

/* Shared fail-closed `_PSR` read-error handler; caller must hold `psr_state_lock`. */
static bool nv_rs_acpi_record_psr_err_locked(int psr_rc, bool reset_budget)
{
    bool need_retry = false;

    psr_failed_tgp = true;
    if (psr_rc == -EIO && psr_read_retries < NV_RS_PSR_MAX_RETRIES) {
        psr_read_retries++;
        need_retry = true;
    }
    /* Fail closed under psr_state_lock so error publication is strictly ordered with
     * subsequent healthy _PSR samples. */
    nv_rs_laptop_tgp_on_power_transition(reset_budget, true, true);
    return need_retry;
}

static void nv_rs_acpi_psr_sync_all(bool is_retry)
{
    struct pci_dev *post_pdevs[NV_RS_ACPI_MAX_GPUS];
    u32 post_aux[NV_RS_ACPI_MAX_GPUS];
    int post_count = 0;
    u32 ac_plugged = 0;
    bool need_retry = false;
    bool skipped_tgp_reconcile = false;
    bool recovered_from_psr_err = false;
    int i;

    if (atomic_read(&psr_exiting))
        return;

    mutex_lock(&psr_state_lock);
    if (atomic_read(&psr_exiting)) {
        mutex_unlock(&psr_state_lock);
        return;
    }
    if (!is_retry)
        psr_read_retries = 0;

    {
        int psr_rc = nv_rs_acpi_get_powersource(&ac_plugged);
        if (psr_rc != 0) {
            need_retry = nv_rs_acpi_record_psr_err_locked(psr_rc, !is_retry);
            mutex_unlock(&psr_state_lock);
            if (need_retry && !atomic_read(&psr_exiting))
                queue_delayed_work(NV_RS_SYSTEM_PERCPU_WQ, &psr_retry_work,
                                   msecs_to_jiffies(NV_RS_PSR_RETRY_MS));
            return;
        }
    }
    psr_read_retries = 0;
    recovered_from_psr_err = psr_failed_tgp;
    psr_failed_tgp = false;

    if (!psr_logged || psr_logged_ac != ac_plugged || recovered_from_psr_err) {
        if (!psr_logged || psr_logged_ac != ac_plugged) {
            psr_logged = true;
            psr_logged_ac = ac_plugged;
            pr_info("nvidia_rs: AC power source %s\n", ac_plugged ? "online" : "offline");
        }
        /* Reset per-GPU apply budgets and, on _PSR recovery, immediately queue TGP
         * reconciliation regardless of PMU cache or slot retry exhaustion. */
        nv_rs_laptop_tgp_on_power_transition(true, recovered_from_psr_err, false);
    }

    for (i = 0; i < NV_RS_ACPI_MAX_GPUS; i++) {
        struct pci_dev *pdev = NULL;
        u32 gpu_id = 0;
        u32 slot_aux = 0;
        bool has_aux = false;
        int rc = 0;

        if (atomic_read(&psr_exiting))
            break;

        mutex_lock(&acpi_slots_lock);
        if (acpi_slots[i].in_use && !acpi_slots[i].removing && acpi_slots[i].pdev) {
            bool already_synced = acpi_slots[i].psr_synced &&
                                  acpi_slots[i].psr_last_ac == ac_plugged;
            bool retry_exhausted = is_retry &&
                                   acpi_slots[i].psr_failed_valid &&
                                   acpi_slots[i].psr_failed_ac == ac_plugged &&
                                   acpi_slots[i].psr_retries >= NV_RS_PSR_MAX_RETRIES;
            if (!already_synced && !retry_exhausted) {
                gpu_id = acpi_slots[i].gpu_id;
                pdev = pci_dev_get(acpi_slots[i].pdev);
            } else if (already_synced && !recovered_from_psr_err) {
                /* Reconcile TGP whenever the PMU cache already matches _PSR (e.g. after a brief
                 * DC unplug where the TGP worker restored the baseline without updating PMU)
                 * without issuing duplicate PMU power-source RPCs. */
                skipped_tgp_reconcile = true;
            }
        }
        mutex_unlock(&acpi_slots_lock);

        if (!pdev)
            continue;

        nv_rs_acpi_deliver_psr_slot_locked(&acpi_slots[i], pdev, gpu_id, ac_plugged,
                                           &need_retry, &slot_aux, &has_aux, &rc);
        if (rc == 0 && has_aux && post_count < NV_RS_ACPI_MAX_GPUS) {
            post_pdevs[post_count] = pdev;
            post_aux[post_count] = slot_aux;
            post_count++;
        } else {
            pci_dev_put(pdev);
        }
    }
    mutex_unlock(&psr_state_lock);

    if (skipped_tgp_reconcile)
        nv_rs_laptop_tgp_on_power_transition(!is_retry, true, false);

    for (i = 0; i < post_count; i++) {
        nv_rs_acpi_post_cb_for_pdev(post_pdevs[i], post_aux[i]);
        pci_dev_put(post_pdevs[i]);
    }

    if (need_retry && !atomic_read(&psr_exiting))
        queue_delayed_work(NV_RS_SYSTEM_PERCPU_WQ, &psr_retry_work, msecs_to_jiffies(NV_RS_PSR_RETRY_MS));
}

static void nv_rs_acpi_psr_work_fn(struct work_struct *work)
{
    (void)work;
#ifdef KBUILD_MODNAME
    atomic_inc(&psr_in_flight);
#endif
    nv_rs_acpi_psr_sync_all(false);

    /* Some firmware notifies before _PSR reflects the new source. Recheck even
     * when the first read succeeded and matched the last delivered value. */
    if (!atomic_read(&psr_exiting))
        nv_rs_mod_delayed_work(NV_RS_SYSTEM_PERCPU_WQ, &psr_retry_work,
                               msecs_to_jiffies(NV_RS_PSR_RETRY_MS));
#ifdef KBUILD_MODNAME
    if (atomic_dec_and_test(&psr_in_flight))
        wake_up_all(&psr_idle_wq);
#endif
}

static void nv_rs_acpi_psr_retry_fn(struct work_struct *work)
{
    (void)work;
#ifdef KBUILD_MODNAME
    atomic_inc(&psr_in_flight);
#endif
    nv_rs_acpi_psr_sync_all(true);
#ifdef KBUILD_MODNAME
    if (atomic_dec_and_test(&psr_in_flight))
        wake_up_all(&psr_idle_wq);
#endif
}

static void nv_rs_acpi_psr_notify(acpi_handle handle, u32 event_type, void *data)
{
    (void)handle;
    (void)data;

    if (atomic_read(&psr_exiting))
        return;
    if (event_type == NV_RS_ACPI_POWER_SOURCE_CHANGE ||
        event_type == NV_RS_ACPI_POWER_SOURCE_BUS_CHANGE) {
#ifdef KBUILD_MODNAME
        queue_delayed_work(NV_RS_SYSTEM_PERCPU_WQ, &psr_work, 0);
#else
        queue_work(NV_RS_SYSTEM_PERCPU_WQ, &psr_work);
#endif
    }
}

static void nv_rs_acpi_nvpcf_notify(acpi_handle handle, u32 event_type, void *data)
{
    (void)handle;
    (void)data;

    if (atomic_read(&psr_exiting))
        return;
    if (event_type == NV_RS_ACPI_NVPCF_EVENT_CHANGE) {
        atomic_inc(&nvpcf_event_count);
        pr_info_ratelimited("nvidia_rs: ACPI NVPCF power-mode change event (0x%x)\n", event_type);
        /* rm_acpi_nvpcf_notify: one NVPCF_EVENTS post per notify, under the RM API lock. */
        nv_rs_rmapi_node_lock();
        nv_rs_ga10x_nvpcf_event();
        nv_rs_rmapi_node_unlock();
    }
}

static acpi_status nv_rs_acpi_find_psr_cb(acpi_handle handle,
                                          u32 nest_level,
                                          void *ctx,
                                          void **ret)
{
    acpi_handle method_handle = NULL;
    (void)nest_level;
    (void)ctx;
    (void)ret;

    if (!psr_device_handle && ACPI_SUCCESS(acpi_get_handle(handle, "_PSR", &method_handle))) {
        psr_device_handle = handle;
        return AE_CTRL_TERMINATE;
    }
    return AE_OK;
}

int nv_rs_acpi_power_init(void)
{
    acpi_status ast;

    atomic_set(&psr_exiting, 0);
    mutex_lock(&psr_state_lock);
    psr_logged = false;
    psr_logged_ac = 0;
    psr_read_retries = 0;
    psr_failed_tgp = false;
    mutex_unlock(&psr_state_lock);

    WRITE_ONCE(psr_device_handle, NULL);
    WRITE_ONCE(psr_handler_installed, false);

    ast = acpi_walk_namespace(ACPI_TYPE_DEVICE, ACPI_ROOT_OBJECT,
                              ACPI_UINT32_MAX, nv_rs_acpi_find_psr_cb,
                              NULL, NULL, NULL);
    (void)ast;

    if (psr_device_handle) {
        ast = acpi_install_notify_handler(psr_device_handle, ACPI_ALL_NOTIFY,
                                          nv_rs_acpi_psr_notify, NULL);
        if (ACPI_SUCCESS(ast))
            WRITE_ONCE(psr_handler_installed, true);
        else
            pr_warn("nvidia_rs: failed to install ACPI _PSR notifier (0x%x)\n", ast);
    }

    mutex_lock(&nvpcf_lock);
    nvpcf_device_handle = NULL;
    nvpcf_handler_installed = false;
    atomic_set(&nvpcf_present, 0);
    atomic_set(&nvpcf_event_count, 0);
    if (ACPI_SUCCESS(acpi_get_handle(NULL, "\\_SB.NPCF", &nvpcf_device_handle)) &&
        nvpcf_device_handle) {
        atomic_set(&nvpcf_present, 1);
        ast = acpi_install_notify_handler(nvpcf_device_handle, ACPI_DEVICE_NOTIFY,
                                          nv_rs_acpi_nvpcf_notify, NULL);
        if (ACPI_SUCCESS(ast))
            nvpcf_handler_installed = true;
        else
            pr_warn("nvidia_rs: failed to install ACPI NVPCF notifier (0x%x)\n", ast);
    }
    mutex_unlock(&nvpcf_lock);
    return 0;
}

void nv_rs_acpi_power_exit(void)
{
    acpi_handle nvpcf_handle = NULL;
    bool nvpcf_installed = false;

    atomic_set(&psr_exiting, 1);
    mutex_lock(&nvpcf_lock);
    atomic_set(&nvpcf_present, 0);
    nvpcf_handle = nvpcf_device_handle;
    nvpcf_installed = nvpcf_handler_installed;
    nvpcf_device_handle = NULL;
    nvpcf_handler_installed = false;
    mutex_unlock(&nvpcf_lock);
    if (nvpcf_installed && nvpcf_handle)
        acpi_remove_notify_handler(nvpcf_handle, ACPI_DEVICE_NOTIFY, nv_rs_acpi_nvpcf_notify);

    if (READ_ONCE(psr_handler_installed) && psr_device_handle) {
        acpi_remove_notify_handler(psr_device_handle, ACPI_ALL_NOTIFY,
                                   nv_rs_acpi_psr_notify);
        WRITE_ONCE(psr_handler_installed, false);
    }
#ifdef KBUILD_MODNAME
    cancel_delayed_work_sync(&psr_work);
#else
    cancel_work_sync(&psr_work);
#endif
    cancel_delayed_work_sync(&psr_retry_work);
    WRITE_ONCE(psr_device_handle, NULL);
}

int nv_rs_acpi_power_register(struct pci_dev *pdev)
{
    struct nv_rs_acpi_slot *slot = NULL;
    acpi_handle handle;
    bool post_cb_valid = false;
    guid_t post_cb_guid = GUID_INIT(0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0);
    u32 post_cb_rev = 0;
    u32 post_cb_subfunc = 0;
    acpi_status ast;
    int i;

    if (!pdev)
        return -EINVAL;

    handle = ACPI_HANDLE(&pdev->dev);
    if (handle)
        nv_rs_acpi_probe_post_cb(handle, &post_cb_valid, &post_cb_guid,
                                 &post_cb_rev, &post_cb_subfunc);

    mutex_lock(&acpi_slots_lock);
    for (i = 0; i < NV_RS_ACPI_MAX_GPUS; i++) {
        if (!acpi_slots[i].in_use) {
            slot = &acpi_slots[i];
            slot->in_use = true;
            WRITE_ONCE(slot->removing, false);
            slot->notify_installed = false;
            slot->post_cb_valid = post_cb_valid;
            slot->post_cb_guid = post_cb_guid;
            slot->post_cb_rev = post_cb_rev;
            slot->post_cb_subfunc = post_cb_subfunc;
            slot->psr_synced = false;
            slot->psr_failed_valid = false;
            slot->psr_last_ac = 0;
            slot->psr_failed_ac = 0;
            slot->psr_retries = 0;
            slot->dnot_retries = 0;
            slot->pending_aux = -1;
            slot->last_aux = -1;
            spin_lock_init(&slot->dnot_lock);
            slot->gpu_id = nv_rs_pci_dev_id32(pdev);
            slot->pdev = pdev;
            slot->dev_handle = handle;
            INIT_DELAYED_WORK(&slot->dnot_work, nv_rs_acpi_dnot_work_fn);
            break;
        }
    }
    mutex_unlock(&acpi_slots_lock);

    if (!slot)
        return -ENOSPC;

    if (handle) {
        ast = acpi_install_notify_handler(handle, ACPI_DEVICE_NOTIFY,
                                          nv_rs_acpi_dev_notify, slot);
        if (ACPI_SUCCESS(ast)) {
            slot->notify_installed = true;
        } else {
            dev_warn(&pdev->dev,
                     "nvidia_rs: failed to install ACPI device notifier (0x%x)\n", ast);
        }
    }
    return 0;
}

void nv_rs_acpi_power_unregister(struct pci_dev *pdev)
{
    struct nv_rs_acpi_slot *slot = NULL;
    acpi_handle handle = NULL;
    bool notify_installed = false;
    int i;

    if (!pdev)
        return;

    mutex_lock(&acpi_slots_lock);
    for (i = 0; i < NV_RS_ACPI_MAX_GPUS; i++) {
        if (acpi_slots[i].in_use && acpi_slots[i].pdev == pdev) {
            slot = &acpi_slots[i];
            WRITE_ONCE(slot->removing, true);
            handle = slot->dev_handle;
            notify_installed = slot->notify_installed;
            slot->notify_installed = false;
            break;
        }
    }
    mutex_unlock(&acpi_slots_lock);

    if (!slot)
        return;

    if (notify_installed && handle)
        acpi_remove_notify_handler(handle, ACPI_DEVICE_NOTIFY, nv_rs_acpi_dev_notify);

    cancel_delayed_work_sync(&slot->dnot_work);
#ifdef KBUILD_MODNAME
    wait_event(psr_idle_wq, atomic_read(&psr_in_flight) == 0);
#else
    flush_work(&psr_work);
    flush_work(&psr_retry_work.work);
#endif

    mutex_lock(&acpi_slots_lock);
    slot->pdev = NULL;
    slot->dev_handle = NULL;
    slot->post_cb_valid = false;
    slot->psr_synced = false;
    slot->psr_failed_valid = false;
    slot->psr_last_ac = 0;
    slot->psr_failed_ac = 0;
    slot->psr_retries = 0;
    slot->dnot_retries = 0;
    slot->pending_aux = -1;
    slot->last_aux = -1;
    slot->in_use = false;
    mutex_unlock(&acpi_slots_lock);
}

void nv_rs_acpi_invalidate_gpu(u32 gpu_id)
{
    int i;

    mutex_lock(&acpi_slots_lock);
    for (i = 0; i < NV_RS_ACPI_MAX_GPUS; i++) {
        if (acpi_slots[i].in_use && acpi_slots[i].gpu_id == gpu_id) {
            acpi_slots[i].psr_synced = false;
            acpi_slots[i].psr_failed_valid = false;
            acpi_slots[i].psr_retries = 0;
        }
    }
    mutex_unlock(&acpi_slots_lock);
}

void nv_rs_acpi_sync_initial(struct nv_rs_pci *pci)
{
    struct pci_dev *pdev = pci ? nv_rs_pci_pdev(pci) : NULL;
    struct pci_dev *pdev_ref = NULL;
    struct nv_rs_acpi_slot *slot = NULL;
    u32 ac_plugged = 0;
    u32 gpu_id = 0;
    u32 post_aux = 0;
    bool has_aux = false;
    bool need_retry = false;
    int rc = 0;
    int psr_rc;
    int i;

    if (!pdev || atomic_read(&psr_exiting))
        return;

    mutex_lock(&psr_state_lock);
    if (atomic_read(&psr_exiting)) {
        mutex_unlock(&psr_state_lock);
        return;
    }

    mutex_lock(&acpi_slots_lock);
    for (i = 0; i < NV_RS_ACPI_MAX_GPUS; i++) {
        if (acpi_slots[i].in_use && !acpi_slots[i].removing && acpi_slots[i].pdev == pdev) {
            slot = &acpi_slots[i];
            /* New GSP-RM runtime instance: never keep prior instance's cached _PSR sync. */
            slot->psr_synced = false;
            slot->psr_failed_valid = false;
            slot->psr_retries = 0;
            gpu_id = slot->gpu_id;
            pdev_ref = pci_dev_get(pdev);
            break;
        }
    }
    mutex_unlock(&acpi_slots_lock);

    if (!pdev_ref) {
        mutex_unlock(&psr_state_lock);
        return;
    }

    psr_read_retries = 0;
    psr_rc = nv_rs_acpi_get_powersource(&ac_plugged);
    if (psr_rc != 0) {
        need_retry = nv_rs_acpi_record_psr_err_locked(psr_rc, true);
        mutex_unlock(&psr_state_lock);
        if (need_retry && !atomic_read(&psr_exiting))
            queue_delayed_work(NV_RS_SYSTEM_PERCPU_WQ, &psr_retry_work, msecs_to_jiffies(NV_RS_PSR_RETRY_MS));
        pci_dev_put(pdev_ref);
        return;
    }
    psr_read_retries = 0;
    if (psr_failed_tgp) {
        psr_failed_tgp = false;
        nv_rs_laptop_tgp_on_power_transition(true, true, false);
    }

    nv_rs_acpi_deliver_psr_slot_locked(slot, pdev_ref, gpu_id, ac_plugged,
                                       &need_retry, &post_aux, &has_aux, &rc);
    mutex_unlock(&psr_state_lock);

    if (rc == 0 && has_aux)
        nv_rs_acpi_post_cb_for_pdev(pdev_ref, post_aux);
    if (need_retry && !atomic_read(&psr_exiting))
        queue_delayed_work(NV_RS_SYSTEM_PERCPU_WQ, &psr_retry_work, msecs_to_jiffies(NV_RS_PSR_RETRY_MS));
    pci_dev_put(pdev_ref);
}

/* A new GSP-RM instance knows no power level, and one that arrived while the GPU was off reached nobody. Not every
 * firmware answers the request below, so the last level is applied again (stock divergence SD-5274). An answer comes as
 * a new D-notifier and replaces it. */
static void nv_rs_acpi_replay_dnotifier(struct pci_dev *pdev)
{
    unsigned long flags;
    int i;

    mutex_lock(&acpi_slots_lock);
    for (i = 0; i < NV_RS_ACPI_MAX_GPUS; i++) {
        struct nv_rs_acpi_slot *slot = &acpi_slots[i];
        bool replay;

        if (!slot->in_use || slot->removing || slot->pdev != pdev)
            continue;
        spin_lock_irqsave(&slot->dnot_lock, flags);
        replay = slot->last_aux >= 0;
        if (replay) {
            slot->pending_aux = slot->last_aux;
            slot->dnot_retries = 0;
        }
        spin_unlock_irqrestore(&slot->dnot_lock, flags);
        /* under acpi_slots_lock: an unregister sets `removing` there before it cancels the work */
        if (replay && !atomic_read(&psr_exiting))
            mod_delayed_work(NV_RS_SYSTEM_PERCPU_WQ, &slot->dnot_work, 0);
        break;
    }
    mutex_unlock(&acpi_slots_lock);
}

void nv_rs_acpi_request_dnotifier(struct nv_rs_pci *pci)
{
    struct pci_dev *pdev = pci ? nv_rs_pci_pdev(pci) : NULL;
    acpi_handle handle = pdev ? ACPI_HANDLE(&pdev->dev) : NULL;

    if (!handle)
        return;
    nv_rs_acpi_replay_dnotifier(pdev);
    (void)nv_rs_acpi_eval_dsm_u32(handle, &nv_rs_gps_guid,
                                  NV_RS_GPS_2X_REV, NV_RS_GPS_FUNC_REQUESTDXSTATE,
                                  0, NULL);
}

bool nv_rs_acpi_nvpcf_present(void)
{
    return atomic_read(&nvpcf_present) != 0 && !atomic_read(&psr_exiting);
}

int nv_rs_acpi_eval_nvpcf_dsm(u32 subfunc,
                              const u8 *in_buf,
                              u16 in_len,
                              u8 *out_buf,
                              u16 *inout_len)
{
    union acpi_object argv4;
    union acpi_object *obj;
    u8 zero_arg[4] = { 0, 0, 0, 0 };
    u8 *tmp_in = NULL;
    u16 cap;
    int rc = -EOPNOTSUPP;

    if (!out_buf || !inout_len || *inout_len == 0)
        return -EINVAL;
    if (in_len > 0 && !in_buf)
        return -EINVAL;
    if (subfunc >= 64u)
        return -EINVAL;

    cap = *inout_len;
    if (in_len > 0) {
        tmp_in = kmemdup(in_buf, in_len, GFP_KERNEL);
        if (!tmp_in)
            return -ENOMEM;
        argv4.buffer.type = ACPI_TYPE_BUFFER;
        argv4.buffer.length = in_len;
        argv4.buffer.pointer = tmp_in;
    } else {
        argv4.buffer.type = ACPI_TYPE_BUFFER;
        argv4.buffer.length = sizeof(zero_arg);
        argv4.buffer.pointer = zero_arg;
    }

    mutex_lock(&nvpcf_lock);
    if (!nvpcf_device_handle || atomic_read(&psr_exiting)) {
        mutex_unlock(&nvpcf_lock);
        kfree(tmp_in);
        return -ENODEV;
    }
    if (subfunc != 0u &&
        !acpi_check_dsm(nvpcf_device_handle, &nv_rs_nvpcf_guid,
                        NV_RS_NVPCF_DSM_REV, BIT_ULL(subfunc))) {
        mutex_unlock(&nvpcf_lock);
        kfree(tmp_in);
        return -EOPNOTSUPP;
    }
    obj = acpi_evaluate_dsm(nvpcf_device_handle, &nv_rs_nvpcf_guid,
                            NV_RS_NVPCF_DSM_REV, subfunc, &argv4);
    mutex_unlock(&nvpcf_lock);
    kfree(tmp_in);

    if (!obj)
        return -EIO;

    if (obj->type == ACPI_TYPE_BUFFER && obj->buffer.pointer) {
        u32 len = obj->buffer.length;
        if (len == sizeof(u32)) {
            u32 err_val = 0;
            memcpy(&err_val, obj->buffer.pointer, sizeof(err_val));
            if (err_val >= NV_RS_DSM_ERROR_UNSPECIFIED &&
                err_val <= NV_RS_DSM_ERROR_PARM_INVALID) {
                ACPI_FREE(obj);
                return -EIO;
            }
        }
        if (len > cap) {
            rc = -ENOSPC;
        } else {
            memcpy(out_buf, obj->buffer.pointer, len);
            *inout_len = (u16)len;
            rc = 0;
        }
    } else if (obj->type == ACPI_TYPE_INTEGER) {
        u32 val = (u32)obj->integer.value;
        if (val >= NV_RS_DSM_ERROR_UNSPECIFIED && val <= NV_RS_DSM_ERROR_PARM_INVALID) {
            rc = -EIO;
        } else if (cap < sizeof(u32)) {
            rc = -ENOSPC;
        } else {
            memcpy(out_buf, &val, sizeof(val));
            *inout_len = (u16)sizeof(u32);
            rc = 0;
        }
    }
    ACPI_FREE(obj);
    return rc;
}

bool nv_rs_acpi_is_ac_online(void)
{
    acpi_handle psr;
    u32 ac_plugged = 0;

    /* Fail closed when exiting or when ACPI AC unplug notifications are unavailable. */
    if (atomic_read(&psr_exiting) || !READ_ONCE(psr_handler_installed))
        return false;
    psr = READ_ONCE(psr_device_handle);
    if (!psr)
        return false;
    return nv_rs_acpi_eval_psr(psr, &ac_plugged) == 0 && ac_plugged == 1u;
}

#else

int nv_rs_acpi_power_init(void) { return 0; }
void nv_rs_acpi_power_exit(void) {}
int nv_rs_acpi_power_register(struct pci_dev *pdev) { (void)pdev; return 0; }
void nv_rs_acpi_power_unregister(struct pci_dev *pdev) { (void)pdev; }
void nv_rs_acpi_sync_initial(struct nv_rs_pci *pci) { (void)pci; }
void nv_rs_acpi_invalidate_gpu(u32 gpu_id) { (void)gpu_id; }
void nv_rs_acpi_request_dnotifier(struct nv_rs_pci *pci) { (void)pci; }
bool nv_rs_acpi_nvpcf_present(void) { return false; }
int nv_rs_acpi_eval_nvpcf_dsm(u32 subfunc,
                              const u8 *in_buf,
                              u16 in_len,
                              u8 *out_buf,
                              u16 *inout_len)
{
    (void)subfunc;
    (void)in_buf;
    (void)in_len;
    (void)out_buf;
    (void)inout_len;
    return -EOPNOTSUPP;
}
bool nv_rs_acpi_is_ac_online(void) { return false; }

#endif
