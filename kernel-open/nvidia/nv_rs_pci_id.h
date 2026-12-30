/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_PCI_ID_H
#define NV_RS_PCI_ID_H

#include <linux/pci.h>
#include <linux/types.h>

/* RM's 32-bit PCI device id, domain 31:16, bus 15:8, slot 7:0: the gpu_id every module keys a GPU by. */
static inline u32 nv_rs_pci_dev_id32(const struct pci_dev *pdev)
{
    return (((u32)pci_domain_nr(pdev->bus) & 0xffffu) << 16) |
           ((u32)pdev->bus->number << 8) |
           (u32)PCI_SLOT(pdev->devfn);
}

#endif /* NV_RS_PCI_ID_H */
