/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_PCI_DMA_RETENTION_H
#define NV_RS_PCI_DMA_RETENTION_H

struct bus_dma_region;
struct dma_map_ops;
struct iommu_domain;
struct nv_rs_dma_context;
struct pci_dev;

struct nv_rs_pci_claim {
    struct pci_dev *pdev;
    struct nv_rs_pci_claim *next;
    struct nv_rs_dma_context *dma;
    void __iomem *bar0, *bar1, *bar1_wc, *bar2, *bar2_wc;
    const struct dma_map_ops *dma_ops;
    const struct iommu_domain *dma_domain;
    const struct bus_dma_region *dma_ranges;
    char name[sizeof("nvidia_rs")];
    bool direct_dma;
    bool devinit_dma_retained;
};

int nvdriver_pci_drain_dma(struct pci_dev *pdev);
void nvdriver_pci_reap_claim_dma(struct nv_rs_pci_claim *claim);
void nvdriver_pci_release_claim(struct nv_rs_pci_claim *claim);
int nvdriver_pci_recover_claim(struct pci_dev *pdev);

static inline int nv_rs_pci_read_disabled_command(struct pci_dev *pdev, u16 *command)
{
    if (pci_read_config_word(pdev, PCI_COMMAND, command) ||
        *command == U16_MAX || (*command & PCI_COMMAND_MASTER))
        return -EIO;
    return 0;
}

static inline void nv_rs_pci_capture_claim_dma(struct nv_rs_pci_claim *claim)
{
    struct device *dev = &claim->pdev->dev;

    claim->dma_ops = get_dma_ops(dev);
#if defined(NV_RS_GPL_IOMMU) || !defined(__KERNEL__)
    claim->dma_domain = iommu_get_domain_for_dev(dev);
#else
    claim->dma_domain = NULL;
#endif
    claim->dma_ranges = dev->dma_range_map;
    claim->direct_dma = !claim->dma_ops && !device_iommu_mapped(dev) && !claim->dma_ranges;
}

#endif
