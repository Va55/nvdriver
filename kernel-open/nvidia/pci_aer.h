// SPDX-License-Identifier: MIT
#ifndef NV_RS_PCI_AER_H
#define NV_RS_PCI_AER_H

#define NV_RS_PM_QUARANTINE_NONE             0u
#define NV_RS_PM_QUARANTINE_PERMANENT        2u
#define NV_RS_PM_QUARANTINE_BOOT_IN_PROGRESS 3u
#define NV_RS_PM_QUARANTINE_UNCONFIRMED      4u

struct nv_rs_pci;

extern u32 nv_rs_gpu_pm_quarantine_state_for_pci(u32 gpu_id, struct nv_rs_pci *lease, bool nonblocking);

static inline bool nv_rs_aer_quarantine_pending(u32 state)
{
    return state == NV_RS_PM_QUARANTINE_UNCONFIRMED ||
           state == NV_RS_PM_QUARANTINE_BOOT_IN_PROGRESS;
}

static inline u32 nv_rs_aer_wait_quarantine(u32 gpu_id, struct nv_rs_pci *lease, unsigned long deadline,
                                            wait_queue_head_t *boot_wait, wait_queue_head_t *rmapi_wait)
{
    u32 state = nv_rs_gpu_pm_quarantine_state_for_pci(gpu_id, lease, true);

    while (nv_rs_aer_quarantine_pending(state) && time_before(jiffies, deadline)) {
        long remaining = (long)(deadline - jiffies);
        wait_queue_head_t *queue = state == NV_RS_PM_QUARANTINE_UNCONFIRMED ? rmapi_wait : boot_wait;
        u32 pending = state;

        if (!queue || remaining <= 0 ||
            !wait_event_timeout(*queue,
                                (state = nv_rs_gpu_pm_quarantine_state_for_pci(gpu_id, lease, true)) != pending,
                                (unsigned long)remaining))
            break;
    }
    return nv_rs_aer_quarantine_pending(state) ? NV_RS_PM_QUARANTINE_UNCONFIRMED : state;
}

#endif
