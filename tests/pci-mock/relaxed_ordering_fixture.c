/* Host fixture exercising PCIe Relaxed Ordering (NVreg_EnablePCIERelaxedOrderingMode). */
#define NV_RS_PCI_HOST_FIXTURE
#define NV_RS_PCI_TEST_RELAXED_ORDERING
#include "../../kernel-open/nvidia/pci_adapter.c"
#include <stdio.h>

static struct pci_driver own = {"nvidia_rs"};
static unsigned int checks;
#define CHECK(v) do { assert(v); checks++; } while (0)

static struct pci_dev base_pcie_gpu(void)
{
    struct pci_dev p = {0};
    p.driver = &own;
    p.vendor = 0x10de;
    p.class = 0x030000;
    p.references = 1;
    p.start = 0x100000;
    p.length = sizeof mmio;
    p.flags = IORESOURCE_MEM;
    p.pcie = true;
    p.device_control = 0x0020; /* MaxPayloadSize=256B, RELAX_EN=0 */
    return p;
}

static void reset_counters(void)
{
    (void)current;
    dev_infos = 0;
    dev_warns = 0;
    fail_at = 0;
    kzalloc_calls = 0;
    kzalloc_fail_at = 0;
}

int main(void)
{
    struct pci_dev p, sw, rp;
    struct pci_bus gpu_bus, sw_bus;
    struct nv_rs_pci *lease = NULL;

    /* 1. Default mode 0: leaves PCI_EXP_DEVCTL untouched. */
    enable_pcie_relaxed_ordering = 0;
    CHECK(nv_rs_pci_relaxed_ordering_mode() == 0);
    p = base_pcie_gpu();
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.device_control == 0x0020);
    CHECK(p.devctl_sets == 0 && p.devctl_clears == 0);
    CHECK(dev_infos == 0 && dev_warns == 0);
    nv_rs_pci_put(lease);
    CHECK(p.devctl_clears == 0);

    /* 2. Mode 1 on clean PCIe GPU: sets RELAX_EN, verifies readback, restores on release. */
    enable_pcie_relaxed_ordering = 1;
    CHECK(nv_rs_pci_relaxed_ordering_mode() == 1);
    p = base_pcie_gpu();
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.device_control == (0x0020 | PCI_EXP_DEVCTL_RELAX_EN));
    CHECK(p.devctl_sets == 1 && p.devctl_clears == 0);
    CHECK(dev_infos == 1 && dev_warns == 0);
    nv_rs_pci_put(lease);
    CHECK(p.device_control == 0x0020);
    CHECK(p.devctl_clears == 1);

    /* 3. Mode 1 when firmware already enabled RELAX_EN: leaves bit set on release. */
    p = base_pcie_gpu();
    p.device_control = 0x0020 | PCI_EXP_DEVCTL_RELAX_EN;
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.device_control == (0x0020 | PCI_EXP_DEVCTL_RELAX_EN));
    CHECK(p.devctl_sets == 0 && p.devctl_clears == 0);
    CHECK(dev_infos == 1 && dev_warns == 0);
    nv_rs_pci_put(lease);
    CHECK(p.device_control == (0x0020 | PCI_EXP_DEVCTL_RELAX_EN));
    CHECK(p.devctl_clears == 0);

    /* 4. Mode 1 on device flagged NO_RELAXED_ORDERING: skips and warns. */
    p = base_pcie_gpu();
    p.dev_flags = PCI_DEV_FLAGS_NO_RELAXED_ORDERING;
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.device_control == 0x0020);
    CHECK(p.devctl_sets == 0 && dev_warns == 1);
    nv_rs_pci_put(lease);
    CHECK(p.devctl_clears == 0);

    /* 5. Mode 1 behind 2-hop upstream root port with NO_RELAXED_ORDERING quirk: skips. */
    rp = (struct pci_dev){ .dev_flags = PCI_DEV_FLAGS_NO_RELAXED_ORDERING };
    sw_bus = (struct pci_bus){ .self = &rp };
    sw = (struct pci_dev){ .bus = &sw_bus };
    gpu_bus = (struct pci_bus){ .self = &sw };
    p = base_pcie_gpu();
    p.bus = &gpu_bus;
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.device_control == 0x0020);
    CHECK(p.devctl_sets == 0 && dev_warns == 1);
    nv_rs_pci_put(lease);

    /* 6. Mode 2 (force) overrides upstream NO_RELAXED_ORDERING quirk and still restores on close. */
    enable_pcie_relaxed_ordering = 2;
    CHECK(nv_rs_pci_relaxed_ordering_mode() == 2);
    p = base_pcie_gpu();
    p.bus = &gpu_bus;
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.device_control == (0x0020 | PCI_EXP_DEVCTL_RELAX_EN));
    CHECK(p.devctl_sets == 1 && dev_infos == 1 && dev_warns == 0);
    nv_rs_pci_put(lease);
    CHECK(p.device_control == 0x0020);
    CHECK(p.devctl_clears == 1);

    /* 7. Non-PCIe device skips cleanly in both mode 1 and mode 2. */
    p = base_pcie_gpu();
    p.pcie = false;
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.devctl_sets == 0 && dev_infos == 1 && dev_warns == 0);
    nv_rs_pci_put(lease);
    CHECK(p.devctl_clears == 0);

    /* 8. Hardwired-0 RELAX_EN (readback does not stick): warns and skips clear on close. */
    enable_pcie_relaxed_ordering = 1;
    p = base_pcie_gpu();
    p.devctl_ignore_set = true;
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.devctl_sets == 1 && dev_warns == 1);
    nv_rs_pci_put(lease);
    CHECK(p.devctl_clears == 0);

    /* 9. Disconnected device on teardown skips config clear cleanly. */
    p = base_pcie_gpu();
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.device_control == (0x0020 | PCI_EXP_DEVCTL_RELAX_EN));
    p.disconnected = true;
    nv_rs_pci_put(lease);
    CHECK(p.devctl_clears == 0);

    /* 10. Read/write config errors warn without failing probe or clearing on close. */
    p = base_pcie_gpu();
    p.devctl_read_error = -EIO;
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.devctl_sets == 0 && dev_warns == 1);
    nv_rs_pci_put(lease);
    CHECK(p.devctl_clears == 0);

    p = base_pcie_gpu();
    p.devctl_write_error = -EIO;
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.devctl_sets == 1 && dev_warns == 1);
    nv_rs_pci_put(lease);
    CHECK(p.devctl_clears == 0);

    /* 11. Unsupported mode (> 2) is rejected and never bypasses topology checks. */
    enable_pcie_relaxed_ordering = 3;
    CHECK(nv_rs_pci_relaxed_ordering_mode() == 0);
    p = base_pcie_gpu();
    p.bus = &gpu_bus;
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(!nv_rs_pci_relaxed_ordering_active(lease));
    CHECK(p.device_control == 0x0020);
    CHECK(p.devctl_sets == 0 && dev_warns == 1);
    nv_rs_pci_put(lease);
    CHECK(p.devctl_clears == 0);

    /* 12. Successful set followed by verification readback failure retains restore obligation. */
    enable_pcie_relaxed_ordering = 1;
    p = base_pcie_gpu();
    p.devctl_read_fail_at = 2; /* initial read succeeds, post-set verification read fails */
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.device_control == (0x0020 | PCI_EXP_DEVCTL_RELAX_EN));
    CHECK(p.devctl_sets == 1 && dev_warns == 1);
    CHECK(!nv_rs_pci_relaxed_ordering_active(lease));
    nv_rs_pci_put(lease);
    CHECK(p.device_control == 0x0020);
    CHECK(p.devctl_clears == 1);

    /* 13. Failed clear on release retries, warns, and preserves restoration ownership
     * across subsequent opens (both when reopened in mode 1 and when reopened in mode 0). */
    p = base_pcie_gpu();
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(nv_rs_pci_relaxed_ordering_active(lease));
    p.devctl_write_error = -EIO;
    nv_rs_pci_put(lease);
    CHECK(p.devctl_clears == 2 && dev_warns == 1);
    CHECK((p.device_control & PCI_EXP_DEVCTL_RELAX_EN) != 0);
    CHECK(!nv_rs_pci_relaxed_ordering_active(NULL));

    /* Reopen same device in mode 1 after config writes recover: must NOT mistake the stale
     * bit for firmware-owned, so closing this lease clears RELAX_EN back to 0x0020. */
    p.devctl_write_error = 0;
    p.devctl_sets = 0;
    p.devctl_clears = 0;
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(nv_rs_pci_relaxed_ordering_active(lease));
    CHECK(p.devctl_sets == 0);
    nv_rs_pci_put(lease);
    CHECK(p.devctl_clears == 1);
    CHECK(p.device_control == 0x0020);

    /* Repeat failed release clear, then reopen in mode 0: deferred clear runs on open. */
    p = base_pcie_gpu();
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    p.devctl_write_error = -EIO;
    nv_rs_pci_put(lease);
    CHECK((p.device_control & PCI_EXP_DEVCTL_RELAX_EN) != 0);
    p.devctl_write_error = 0;
    p.devctl_clears = 0;
    enable_pcie_relaxed_ordering = 0;
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(!nv_rs_pci_relaxed_ordering_active(lease));
    CHECK(p.devctl_clears == 1);
    CHECK(p.device_control == 0x0020);
    nv_rs_pci_put(lease);

    /* 14. Topology chains deeper than 32 hops fail closed in mode 1, while mode 2 still overrides. */
    {
        struct pci_dev bridges[34];
        struct pci_bus buses[34];
        unsigned int i;

        memset(bridges, 0, sizeof(bridges));
        memset(buses, 0, sizeof(buses));
        for (i = 0; i < 34; i++) {
            buses[i].self = &bridges[i];
            if (i + 1 < 34)
                bridges[i].bus = &buses[i + 1];
        }
        p = base_pcie_gpu();
        p.bus = &buses[0];
        enable_pcie_relaxed_ordering = 1;
        reset_counters();
        CHECK(!nv_rs_pci_open(&p, &lease));
        CHECK(!nv_rs_pci_relaxed_ordering_active(lease));
        CHECK(p.device_control == 0x0020);
        CHECK(p.devctl_sets == 0 && dev_warns == 1);
        nv_rs_pci_put(lease);

        enable_pcie_relaxed_ordering = 2;
        reset_counters();
        CHECK(!nv_rs_pci_open(&p, &lease));
        CHECK(nv_rs_pci_relaxed_ordering_active(lease));
        CHECK(p.device_control == (0x0020 | PCI_EXP_DEVCTL_RELAX_EN));
        nv_rs_pci_put(lease);
        CHECK(p.device_control == 0x0020);
    }

    /* 15. Recovery-slot OOM skips enabling RELAX_EN rather than mutating without recovery storage. */
    enable_pcie_relaxed_ordering = 1;
    p = base_pcie_gpu();
    reset_counters();
    kzalloc_fail_at = 3; /* 1 = struct nv_rs_pci, 2 = struct nv_rs_pci_claim, 3 = struct nv_rs_ro_pending */
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(!nv_rs_pci_relaxed_ordering_active(lease));
    CHECK(p.device_control == 0x0020);
    CHECK(p.devctl_sets == 0 && dev_warns == 1);
    nv_rs_pci_put(lease);
    CHECK(p.references == 1);

    /* 16. More than 32 distinct failed devices all retain restoration ownership and pin pci_dev
     * until cleared on reopen or drained by nv_rs_pci_ro_exit(). */
    {
        struct pci_dev devs[40];
        unsigned int i;

        enable_pcie_relaxed_ordering = 1;
        for (i = 0; i < 40; i++) {
            devs[i] = base_pcie_gpu();
            reset_counters();
            CHECK(!nv_rs_pci_open(&devs[i], &lease));
            CHECK(nv_rs_pci_relaxed_ordering_active(lease));
            devs[i].devctl_write_error = -EIO;
            nv_rs_pci_put(lease);
            /* Pending entry holds an extra pci_dev_get() reference preventing pointer reuse. */
            CHECK(devs[i].references == 2);
            CHECK((devs[i].device_control & PCI_EXP_DEVCTL_RELAX_EN) != 0);
        }
        /* Reopen the 40th device (beyond old 32-entry cap) in mode 1: retains ownership and clears. */
        devs[39].devctl_write_error = 0;
        devs[39].devctl_sets = 0;
        devs[39].devctl_clears = 0;
        reset_counters();
        CHECK(!nv_rs_pci_open(&devs[39], &lease));
        CHECK(nv_rs_pci_relaxed_ordering_active(lease));
        CHECK(devs[39].references == 2); /* lease holds ref; pending-list ref dropped */
        nv_rs_pci_put(lease);
        CHECK(devs[39].references == 1);
        CHECK(devs[39].devctl_clears == 1);
        CHECK(devs[39].device_control == 0x0020);

        /* Module unload retries unbound devices, skips devices claimed by another driver,
         * and drops every pinned pci_dev reference cleanly. */
        devs[0].driver = NULL;
        devs[0].devctl_write_error = 0;
        devs[0].devctl_clears = 0;
        devs[1].driver = &own; /* simulated other driver now owns devs[1] */
        devs[1].devctl_write_error = 0;
        devs[1].devctl_clears = 0;
        nv_rs_pci_ro_exit();
        CHECK(devs[0].devctl_clears == 1 && devs[0].device_control == 0x0020);
        CHECK(devs[1].devctl_clears == 0 && (devs[1].device_control & PCI_EXP_DEVCTL_RELAX_EN));
        for (i = 0; i < 40; i++)
            CHECK(devs[i].references == 1);
    }

    /* 17. All-ones (0xffff) DEVCTL config readback is treated as unreadable, not active RO. */
    enable_pcie_relaxed_ordering = 1;
    p = base_pcie_gpu();
    p.device_control = 0xffff;
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(!nv_rs_pci_relaxed_ordering_active(lease));
    CHECK(p.devctl_sets == 0 && dev_warns == 1);
    nv_rs_pci_put(lease);

    CHECK(allocations == 0);
    printf("{\"production_relaxed_ordering_checks\":%u,\"physical_device_access\":false}\n", checks);
    return 0;
}
