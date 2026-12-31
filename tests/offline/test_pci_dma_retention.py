#!/usr/bin/env python3
"""Host-fixture C unit tests for kernel-open/nvidia/pci_dma_retention.c."""

from __future__ import annotations

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
NVIDIA_INC = ROOT / "kernel-open" / "nvidia"

MOCK_TYPES_H = """\
#ifndef _MOCK_LINUX_TYPES_H
#define _MOCK_LINUX_TYPES_H
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
typedef uint16_t u16; typedef uint32_t u32; typedef uint64_t u64; typedef uint64_t dma_addr_t;
#define __iomem
#endif
"""

HARNESS_C = """\
#include <linux/types.h>
#define U16_MAX 0xffffu
#define PCI_COMMAND 0x04
#define PCI_COMMAND_MASTER 0x0004
#define PCI_EXP_DEVSTA 0x0a
#define PCI_EXP_DEVSTA_TRPND 0x0020
#define BUS_NOTIFY_UNBOUND_DRIVER 0x0006
#define BUS_NOTIFY_DEL_DEVICE 0x0002
struct mutex { bool locked; };
#define DEFINE_MUTEX(name) struct mutex name = { false }
static inline void mutex_lock(struct mutex *m) { assert(!m->locked); m->locked = true; }
static inline void mutex_unlock(struct mutex *m) { assert(m->locked); m->locked = false; }
static inline void mutex_destroy(struct mutex *m) { assert(!m->locked); }
struct bus_dma_region { int id; }; struct dma_map_ops { int id; }; struct iommu_domain { int id; };
struct device {
    const struct dma_map_ops *dma_ops;
    const struct iommu_domain *dma_domain;
    const struct bus_dma_region *dma_range_map;
    bool iommu_mapped;
};
struct pci_dev { struct device dev; bool disconnected; int enable_cnt, puts, disables, regions, iounmaps; };
static int fixture_pci_claim_refs, dma_free_calls, kfree_calls, dev_warn_calls;
static bool mock_is_pcie = true;
static int mock_wait_pending = 1;
static u16 mock_devsta = 0;
static inline const struct dma_map_ops *get_dma_ops(struct device *d) { return d->dma_ops; }
static inline const struct iommu_domain *iommu_get_domain_for_dev(struct device *d) { return d->dma_domain; }
static inline bool device_iommu_mapped(struct device *d) { return d->iommu_mapped; }
static inline bool pci_dev_is_disconnected(const struct pci_dev *p) { return p->disconnected; }
static inline bool pci_is_pcie(struct pci_dev *p) { (void)p; return mock_is_pcie; }
static inline void pci_clear_master(struct pci_dev *p) { (void)p; }
static inline int pci_read_config_word(struct pci_dev *p, int w, u16 *v) { (void)p; (void)w; *v = 0; return 0; }
static inline int pci_wait_for_pending_transaction(struct pci_dev *p) { (void)p; return mock_wait_pending; }
static inline int pcie_capability_read_word(struct pci_dev *p, int w, u16 *v) { (void)p; (void)w; *v = mock_devsta; return 0; }
static inline void pci_iounmap(struct pci_dev *p, void __iomem *a) { (void)a; p->iounmaps++; }
static inline void iounmap(void __iomem *a) { (void)a; }
static inline bool pci_is_enabled(struct pci_dev *p) { return p->enable_cnt > 0; }
static inline void pci_disable_device(struct pci_dev *p) { assert(p->enable_cnt > 0); p->enable_cnt--; p->disables++; }
static inline void pci_release_region(struct pci_dev *p, int b) { assert(b == 0); p->regions++; }
static inline void pci_dev_put(struct pci_dev *p) { p->puts++; }
static inline void dma_free_coherent(struct device *d, size_t s, void *c, dma_addr_t a)
{ (void)d; (void)s; (void)c; (void)a; dma_free_calls++; }
static inline void kfree(const void *p) { kfree_calls++; free((void *)p); }
#define dev_info(d, ...) do { (void)(d); } while (0)
#define dev_warn(d, ...) do { (void)(d); ++dev_warn_calls; } while (0)
#include "pci_dma_retention.c"

static struct nv_rs_pci_claim *make_claim(struct pci_dev *pdev, bool with_dma)
{
    struct nv_rs_pci_claim *c = calloc(1, sizeof(*c));
    assert(c);
    c->pdev = pdev;
    pdev->enable_cnt = 1;
    c->bar0 = (void *)(uintptr_t)0x1000;
    nv_rs_pci_capture_claim_dma(c);
    if (with_dma) {
        struct nv_rs_dma_context *ctx = calloc(1, sizeof(*ctx));
        assert(ctx && (ctx->retention_slot = nvdriver_pci_dma_reserve_slot()));
        ctx->device = &pdev->dev;
        ctx->slots[0].cpu = (void *)(uintptr_t)0x2000;
        ctx->slots[0].allocated = 4096;
        c->dma = ctx;
    }
    return c;
}

int main(void)
{
    /* 1. Slot budget reservation, exhaustion at 160, and return. */
    assert(nvdriver_pci_dma_reserved_count() == 0);
    for (unsigned int i = 0; i < NV_RS_DMA_MAX_ABANDONED; i++) assert(nvdriver_pci_dma_reserve_slot());
    assert(nvdriver_pci_dma_reserved_count() == 160 && !nvdriver_pci_dma_reserve_slot());
    for (unsigned int i = 0; i < NV_RS_DMA_MAX_ABANDONED; i++) nvdriver_pci_dma_return_slot();
    assert(nvdriver_pci_dma_reserved_count() == 0);

    /* 2. release_claim: NULL dma frees immediately (0 pins); non-NULL pins & queues. */
    struct dma_map_ops ops_a = { 1 }, ops_b = { 2 }; struct iommu_domain dom_a = { 1 }, dom_b = { 2 };
    struct bus_dma_region rng_a = { 1 }, rng_b = { 2 }; struct pci_dev pdev = { .dev = { &ops_a, &dom_a, &rng_a, true } };
    nvdriver_pci_release_claim(make_claim(&pdev, false));
    assert(fixture_pci_claim_refs == 0 && !retained_claims && pdev.puts == 1 && dma_free_calls == 0);
    nvdriver_pci_release_claim(make_claim(&pdev, true));
    assert(fixture_pci_claim_refs == 1 && retained_claims && nvdriver_pci_dma_reserved_count() == 1);

    /* 3. DMA-config mismatch refuses recovery (-EBUSY); stays pinned & un-reaped. */
    pdev.disconnected = true;
    pdev.dev.dma_ops = &ops_b; assert(nvdriver_pci_recover_claim(&pdev) == -EBUSY); pdev.dev.dma_ops = &ops_a;
    pdev.dev.dma_domain = &dom_b; assert(nvdriver_pci_recover_claim(&pdev) == -EBUSY); pdev.dev.dma_domain = &dom_a;
    pdev.dev.dma_range_map = &rng_b; assert(nvdriver_pci_recover_claim(&pdev) == -EBUSY); pdev.dev.dma_range_map = &rng_a;
    assert(fixture_pci_claim_refs == 1 && retained_claims && dma_free_calls == 0);

    /* 4. Connected retained claim refuses recovery (-EBUSY); stays pinned & un-reaped. */
    pdev.disconnected = false;
    assert(nvdriver_pci_recover_claim(&pdev) == -EBUSY);
    assert(fixture_pci_claim_refs == 1 && retained_claims && dma_free_calls == 0);

    /* 5. Disconnect reclamation returns 0, reaps DMA, frees claim, balances pin/unpin. */
    pdev.disconnected = true;
    assert(nvdriver_pci_recover_claim(&pdev) == 0);
    assert(fixture_pci_claim_refs == 0 && !retained_claims && dma_free_calls == 1);
    assert(nvdriver_pci_dma_reserved_count() == 0 && pdev.puts == 2);

    /* 6. Bus notifiers (DEL_DEVICE / UNBOUND_DRIVER) reclaim on disconnect with 0 pins. */
    const unsigned long events[] = { BUS_NOTIFY_DEL_DEVICE, BUS_NOTIFY_UNBOUND_DRIVER };
    for (size_t i = 0; i < 2; i++) {
        pdev.disconnected = false;
        nvdriver_pci_release_claim(make_claim(&pdev, true));
        nv_rs_pci_claim_bus_event(&pdev, events[i]);
        assert(fixture_pci_claim_refs == 1 && retained_claims);
        pdev.disconnected = true;
        nv_rs_pci_claim_bus_event(&pdev, events[i]);
        assert(fixture_pci_claim_refs == 0 && !retained_claims && nvdriver_pci_dma_reserved_count() == 0);
    }
    assert(dma_free_calls == 3 && pdev.puts == 4 && kfree_calls > 0);

    /* 7. Already-disconnected release reaps & frees immediately without pinning. */
    pdev.disconnected = true;
    nvdriver_pci_release_claim(make_claim(&pdev, true));
    assert(fixture_pci_claim_refs == 0 && !retained_claims && dma_free_calls == 4 &&
           nvdriver_pci_dma_reserved_count() == 0 && pdev.puts == 5);

    /* 8. nvdriver_pci_drain_dma reports -ETIMEDOUT via dev_warn and checks non-PCIe / TRPND. */
    assert(nvdriver_pci_drain_dma(&pdev) == 0);
    mock_is_pcie = false;
    assert(nvdriver_pci_drain_dma(&pdev) == -ENODEV);
    mock_is_pcie = true;
    int warns_before = dev_warn_calls;
    mock_wait_pending = 0;
    assert(nvdriver_pci_drain_dma(&pdev) == -ETIMEDOUT);
    assert(dev_warn_calls == warns_before + 1);
    mock_wait_pending = 1;
    mock_devsta = PCI_EXP_DEVSTA_TRPND;
    assert(nvdriver_pci_drain_dma(&pdev) == -EIO);
    mock_devsta = 0;

    /* 9. Post-FLR claim query & release: device isolation, DMA-config mismatch refusal, and release. */
    struct pci_dev pdev2 = { .dev = { &ops_a, &dom_a, &rng_a, true }, .disconnected = false };
    pdev.disconnected = false;
    nvdriver_pci_release_claim(make_claim(&pdev, true));
    nvdriver_pci_release_claim(make_claim(&pdev2, true));
    assert(fixture_pci_claim_refs == 2 && nvdriver_pci_dma_reserved_count() == 2);
    assert(nvdriver_pci_has_retained_claim(&pdev.dev) && nvdriver_pci_has_retained_claim(&pdev2.dev));
    /* Mismatched DMA config refuses release, logs warning, and leaves claim + pin intact. */
    warns_before = dev_warn_calls;
    pdev.dev.dma_ops = &ops_b;
    assert(nvdriver_pci_release_retained_after_flr(&pdev.dev) == 0);
    assert(dev_warn_calls == warns_before + 1 && nvdriver_pci_has_retained_claim(&pdev.dev));
    assert(fixture_pci_claim_refs == 2 && nvdriver_pci_dma_reserved_count() == 2);
    /* Restored DMA config releases only pdev's claim and leaves pdev2 isolated & pinned. */
    pdev.dev.dma_ops = &ops_a;
    assert(nvdriver_pci_release_retained_after_flr(&pdev.dev) == 1);
    assert(!nvdriver_pci_has_retained_claim(&pdev.dev) && nvdriver_pci_has_retained_claim(&pdev2.dev));
    assert(fixture_pci_claim_refs == 1 && nvdriver_pci_dma_reserved_count() == 1);
    assert(nvdriver_pci_release_retained_after_flr(&pdev2.dev) == 1);
    assert(!nvdriver_pci_has_retained_claim(&pdev2.dev) && fixture_pci_claim_refs == 0 &&
           nvdriver_pci_dma_reserved_count() == 0 && !retained_claims);

    /* 10. Claim release skips pci_disable_device() when device is already disabled (enable_cnt == 0),
     * preventing underflow to -1 after RTD3/system-resume rollback or AER disconnect. */
    {
        struct pci_dev pdev_dis = { .dev = { &ops_a, &dom_a, &rng_a, true }, .disconnected = false, .enable_cnt = 0 };
        int dma_before = dma_free_calls;
        struct nv_rs_pci_claim *c = make_claim(&pdev_dis, false);
        pdev_dis.enable_cnt = 0; /* already disabled by PM rollback / AER disconnect */
        nvdriver_pci_release_claim(c);
        assert(pdev_dis.enable_cnt == 0 && pdev_dis.disables == 0 &&
               pdev_dis.regions == 1 && pdev_dis.puts == 1);

        struct nv_rs_pci_claim *c_ret = make_claim(&pdev_dis, true);
        pdev_dis.enable_cnt = 0;
        nvdriver_pci_release_claim(c_ret);
        assert(fixture_pci_claim_refs == 1 && retained_claims);
        pdev_dis.disconnected = true;
        assert(nvdriver_pci_recover_claim(&pdev_dis) == 0);
        assert(pdev_dis.enable_cnt == 0 && pdev_dis.disables == 0 &&
               fixture_pci_claim_refs == 0 && dma_free_calls == dma_before + 1 &&
               pdev_dis.regions == 2 && pdev_dis.puts == 2);
    }
    return 0;
}
"""


class PciDmaRetentionTests(unittest.TestCase):
    def test_pci_dma_retention_host_fixture(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            inc = Path(tmp) / "include"
            (inc / "linux").mkdir(parents=True)
            (inc / "linux" / "types.h").write_text(MOCK_TYPES_H)
            src, binary = Path(tmp) / "test.c", Path(tmp) / "test"
            src.write_text(HARNESS_C)
            subprocess.run(
                [os.environ.get("CC", "cc"), "-std=c11", "-Wall", "-Wextra", "-Werror",
                 "-DNV_RS_PCI_HOST_FIXTURE", f"-I{inc}", f"-I{NVIDIA_INC}", str(src), "-o", str(binary)],
                check=True,
            )
            subprocess.run([str(binary)], check=True, timeout=5)


if __name__ == "__main__":
    unittest.main()
