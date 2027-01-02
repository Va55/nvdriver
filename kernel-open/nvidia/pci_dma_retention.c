// SPDX-License-Identifier: LicenseRef-MITNC-1.1
#if !defined(NV_RS_PCI_HOST_FIXTURE) && !defined(NV_RS_DMA_HOST_FIXTURE)
#include <linux/device/bus.h>
#include <linux/dma-mapping.h>
#include <linux/dma-map-ops.h>
#include <linux/io.h>
#include <linux/iommu.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/pci.h>
#include <linux/slab.h>
#endif
#include "dma_adapter.h"
#include "dma_context_storage.h"

/* #1038: 32 runtime owners with four contexts each, plus 32 transient contexts.
 * The claim retention module owns the budget so it survives driver reloads. */
#define NV_RS_DMA_MAX_ABANDONED 160
static DEFINE_MUTEX(dma_budget_lock);
static unsigned int dma_slots;

bool nvdriver_pci_dma_reserve_slot(void)
{
    bool reserved;

    mutex_lock(&dma_budget_lock);
    reserved = dma_slots < NV_RS_DMA_MAX_ABANDONED;
    if (reserved)
        ++dma_slots;
    mutex_unlock(&dma_budget_lock);
    return reserved;
}

void nvdriver_pci_dma_return_slot(void)
{
    mutex_lock(&dma_budget_lock);
    --dma_slots;
    mutex_unlock(&dma_budget_lock);
}

unsigned int nvdriver_pci_dma_reserved_count(void)
{
    unsigned int count;

    mutex_lock(&dma_budget_lock);
    count = dma_slots;
    mutex_unlock(&dma_budget_lock);
    return count;
}

#ifndef NV_RS_DMA_HOST_FIXTURE
#include "pci_dma_retention.h"

static DEFINE_MUTEX(claim_lock);
static struct nv_rs_pci_claim *retained_claims;

int nvdriver_pci_drain_dma(struct pci_dev *pdev)
{
    u16 command, status;

    if (!pci_is_pcie(pdev))
        return -ENODEV;
    pci_clear_master(pdev);
    if (nv_rs_pci_read_disabled_command(pdev, &command))
        return -EIO;
    if (!pci_wait_for_pending_transaction(pdev)) {
        dev_warn(&pdev->dev, "DMA transactions still pending after bus mastering was cleared\n");
        return -ETIMEDOUT;
    }
    if (pcie_capability_read_word(pdev, PCI_EXP_DEVSTA, &status) ||
        status == U16_MAX || (status & PCI_EXP_DEVSTA_TRPND))
        return -EIO;
    return 0;
}

static int nv_rs_pci_confirm_claim_idle(struct nv_rs_pci_claim *claim);

void nvdriver_pci_reap_claim_dma(struct nv_rs_pci_claim *claim)
{
    if (!claim->dma || nv_rs_pci_confirm_claim_idle(claim))
        return;
    nv_rs_dma_context_reap_abandoned(claim->dma);
    claim->dma = NULL;
}

static void nv_rs_pci_free_claim(struct nv_rs_pci_claim *claim)
{
    struct pci_dev *pdev = claim->pdev;

    if (claim->bar2) pci_iounmap(pdev, claim->bar2);
    if (claim->bar1_wc) iounmap(claim->bar1_wc);
    if (claim->bar2_wc) iounmap(claim->bar2_wc);
    if (claim->bar1) pci_iounmap(pdev, claim->bar1);
    pci_iounmap(pdev, claim->bar0);
    if (pci_is_enabled(pdev))
        pci_disable_device(pdev);
    pci_release_region(pdev, 0);
    if (claim->devinit_dma_retained)
        dev_info(&pdev->dev, "Devinit DMA cleanup complete; BAR0 released\n");
    pci_dev_put(pdev);
    kfree(claim);
}

static void nv_rs_pci_pin_claim(void)
{
#ifdef NV_RS_PCI_HOST_FIXTURE
    ++fixture_pci_claim_refs;
#else
    __module_get(THIS_MODULE);
#endif
}

static void nv_rs_pci_unpin_claim(void)
{
#ifdef NV_RS_PCI_HOST_FIXTURE
    --fixture_pci_claim_refs;
#else
    module_put(THIS_MODULE);
#endif
}

static bool nv_rs_pci_claim_dma_config_matches(struct nv_rs_pci_claim *claim)
{
    struct device *dev = &claim->pdev->dev;
    if (claim->dma_ops == get_dma_ops(dev) &&
/* stock divergence SD-5223: non-GPL IOMMU domain and bus-notifier fallbacks. */
#if defined(NV_RS_GPL_IOMMU) || !defined(__KERNEL__)
        claim->dma_domain == iommu_get_domain_for_dev(dev) &&
#else
        claim->dma_domain == NULL &&
#endif
        claim->dma_ranges == dev->dma_range_map)
        return true;
    dev_warn(dev, "Retained DMA cleanup refused: original DMA configuration unavailable. "
             "If it cannot be restored, reboot is required to release the claim.\n");
    return false;
}

static int nv_rs_pci_confirm_claim_idle(struct nv_rs_pci_claim *claim)
{
    struct pci_dev *pdev = claim->pdev;
    if (!nv_rs_pci_claim_dma_config_matches(claim))
        return -EBUSY;
    if (pci_dev_is_disconnected(pdev))
        return 0;
    /* A bus-master drain or config/boot0 FLR check alone does not prove GSP firmware
     * has halted; keep the claim pinned whenever DMA allocations are still retained
     * until explicit firmware-halt proof is established (or the device disconnects). */
    return -EBUSY;
}

void nvdriver_pci_release_claim(struct nv_rs_pci_claim *claim)
{
    if (!claim->dma) {
        nv_rs_pci_free_claim(claim);
        return;
    }
    mutex_lock(&claim_lock);
    if (!nv_rs_pci_confirm_claim_idle(claim)) {
        nvdriver_pci_reap_claim_dma(claim);
        dev_info(&claim->pdev->dev, "Retained DMA cleanup complete; releasing BAR0\n");
        nv_rs_pci_free_claim(claim);
        mutex_unlock(&claim_lock);
        return;
    }
    nv_rs_pci_pin_claim();
    if (claim->direct_dma)
        dev_warn(&claim->pdev->dev, "GSP DMA and BAR0 claim retained pending disconnect\n");
    else
        dev_warn(&claim->pdev->dev, "GSP DMA and BAR0 claim quarantined; original binding DMA configuration required\n");
    claim->next = retained_claims;
    retained_claims = claim;
    mutex_unlock(&claim_lock);
}

int nvdriver_pci_recover_claim(struct pci_dev *pdev)
{
    struct nv_rs_pci_claim **link, *claim;
    int error = 0;

    mutex_lock(&claim_lock);
    for (link = &retained_claims; (claim = *link); link = &claim->next) {
        if (claim->pdev != pdev)
            continue;
        error = nv_rs_pci_confirm_claim_idle(claim);
        if (!error) {
            *link = claim->next;
            nvdriver_pci_reap_claim_dma(claim);
            dev_info(&pdev->dev, "Retained DMA cleanup complete; releasing BAR0\n");
            nv_rs_pci_free_claim(claim);
            nv_rs_pci_unpin_claim();
        }
        break;
    }
    mutex_unlock(&claim_lock);
    return error;
}

bool nvdriver_pci_has_retained_claim(struct device *dev)
{
    struct nv_rs_pci_claim *claim;
    bool found = false;
    mutex_lock(&claim_lock);
    for (claim = retained_claims; claim; claim = claim->next) {
        if (&claim->pdev->dev == dev && claim->dma) { found = true; break; }
    }
    mutex_unlock(&claim_lock);
    return found;
}
/*
 * Callers must hold the PCI device lock immediately after a completed root-initiated FLR
 * (release_retained_store -> nv_rs_pci_flr_unbound). That FLR provides firmware-halt proof, so
 * this path intentionally bypasses nv_rs_pci_confirm_claim_idle() while still verifying
 * nv_rs_pci_claim_dma_config_matches() before freeing backing memory.
 */
unsigned int nvdriver_pci_release_retained_after_flr(struct device *dev)
{
    struct nv_rs_pci_claim **link, *claim;
    unsigned int freed = 0;
    mutex_lock(&claim_lock);
    for (link = &retained_claims; (claim = *link); ) {
        if (&claim->pdev->dev != dev || !claim->dma || !nv_rs_pci_claim_dma_config_matches(claim)) {
            link = &claim->next;
            continue;
        }
        *link = claim->next;
        nv_rs_dma_context_reap_abandoned(claim->dma);
        claim->dma = NULL;
        nv_rs_pci_free_claim(claim);
        nv_rs_pci_unpin_claim();
        ++freed;
    }
    mutex_unlock(&claim_lock);
    return freed;
}

static inline void nv_rs_pci_claim_bus_event(struct pci_dev *pdev, unsigned long event)
{
    if (event == BUS_NOTIFY_UNBOUND_DRIVER || event == BUS_NOTIFY_DEL_DEVICE)
        nvdriver_pci_recover_claim(pdev);
}

#if !defined(NV_RS_PCI_HOST_FIXTURE) && !defined(NV_RS_PCI_TEST_EDU)
EXPORT_SYMBOL(nvdriver_pci_dma_reserve_slot);
EXPORT_SYMBOL(nvdriver_pci_dma_return_slot);
EXPORT_SYMBOL(nvdriver_pci_dma_reserved_count);
EXPORT_SYMBOL(nvdriver_pci_drain_dma);
EXPORT_SYMBOL(nvdriver_pci_reap_claim_dma);
EXPORT_SYMBOL(nvdriver_pci_release_claim);
EXPORT_SYMBOL(nvdriver_pci_recover_claim);
EXPORT_SYMBOL(nvdriver_pci_has_retained_claim);
EXPORT_SYMBOL(nvdriver_pci_release_retained_after_flr);

static int nv_rs_pci_claim_notify(struct notifier_block *notifier, unsigned long event, void *data)
{
    nv_rs_pci_claim_bus_event(to_pci_dev(data), event);
    return NOTIFY_DONE;
}

static struct notifier_block claim_notifier = {
    .notifier_call = nv_rs_pci_claim_notify,
};

static int __init nv_rs_pci_claim_init(void)
{
#ifdef NV_RS_GPL_BUS_NOTIFIER
    return bus_register_notifier(&pci_bus_type, &claim_notifier);
#else
    return 0;
#endif
}

static void __exit nv_rs_pci_claim_exit(void)
{
#ifdef NV_RS_GPL_BUS_NOTIFIER
    bus_unregister_notifier(&pci_bus_type, &claim_notifier);
#endif
}

module_init(nv_rs_pci_claim_init);
module_exit(nv_rs_pci_claim_exit);
MODULE_LICENSE("Dual MIT/GPL");
MODULE_DESCRIPTION("PCI GSP DMA claim retention across nvidia_rs unload");
#endif
#else
bool nvdriver_pci_has_retained_claim(struct device *dev) { (void)dev; return false; }
unsigned int nvdriver_pci_release_retained_after_flr(struct device *dev) { (void)dev; return 0; }
#endif
