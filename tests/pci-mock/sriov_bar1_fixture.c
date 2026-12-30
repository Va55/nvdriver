/* Host fixture for the SR-IOV PF branch of nv_rs_pci_open(): which cards may lose BAR1 size (#1120). */
#define NV_RS_PCI_HOST_FIXTURE
#define NV_RS_PCI_TEST_REBAR
#define NV_RS_PCI_TEST_SRIOV
#include "../../../kernel-open/nvidia/pci_adapter.c"
#include <stdio.h>

static struct pci_driver own = {"nvidia_rs"};
static struct pci_dev bridge;
static struct pci_bus bus = {&bridge};
static unsigned int checks;
#define CHECK(v) do { assert(v); checks++; } while (0)

static void place(struct resource *r, resource_size_t start, resource_size_t len, unsigned long flags)
{
    r->start = start;
    r->end = start + len - 1;
    r->flags = IORESOURCE_MEM | flags;
    r->parent = &mock_bridge_window;
}

/* An SR-IOV PF with three VF BARs (VF Region 0/2/4), with BAR0 as 32-bit or 64-bit. */
static struct pci_dev pf(bool bar0_64, resource_size_t bar1_len, bool vf_assigned)
{
    struct pci_dev p = {0};
    int bar1 = bar0_64 ? 2 : 1;

    p.driver = &own;
    p.vendor = 0x10de;
    p.class = 0x030200;
    p.references = 1;
    p.bus = &bus;
    p.is_physfn = true;
    p.start = 0x100000;
    p.length = sizeof mmio;
    p.flags = IORESOURCE_MEM | (bar0_64 ? IORESOURCE_MEM_64 : 0);
    place(&p.resource[0], p.start, p.length, p.flags);
    place(&p.resource[bar1], 0x2000000000ULL, bar1_len, IORESOURCE_MEM_64);
    place(&p.resource[bar1 + 2], 0x2ef064000000ULL, 32ULL << 20, IORESOURCE_MEM_64);
    for (int i = 0; i < 6; i += 2) {
        struct resource *vf = &p.resource[PCI_IOV_RESOURCES + i];

        place(vf, 0x300000000000ULL + ((u64)i << 36), 16ULL << 20, IORESOURCE_MEM_64);
        if (!vf_assigned) {
            vf->flags |= IORESOURCE_UNSET;
            vf->parent = NULL;
        }
    }
    return p;
}

static void reset_mocks(struct pci_dev *p, int reveal_target)
{
    current = p;
    rebar_possible_sizes = (1UL << 8) | (1UL << 14) | (1UL << 17); /* 256M, 16G, 128G */
    rebar_vga_default = NULL;
    rebar_video_primary = false;
    rebar_pci_cmd = PCI_COMMAND_MEMORY;
    rebar_cmd_writes = rebar_releases = rebar_resize_calls = 0;
    rebar_enospc_above_size = rebar_resize_error_size = -1;
    rebar_cmd_write_fail_at = 0;
    pf_assign_count = 0;
    mock_total_vfs = 48;
    mock_num_vfs = 0;
    mock_reveal_target = reveal_target;
    dev_errs = 0;
}

static void expect_open(struct pci_dev *p, int bar1, resource_size_t bar1_len, bool shrunk)
{
    struct nv_rs_pci *lease = NULL;

    CHECK(!nv_rs_pci_open(p, &lease));
    CHECK(pci_resource_len(p, bar1) == bar1_len);
    CHECK(nv_rs_pci_bar_is_assigned(p, bar1) && nv_rs_pci_bar_is_assigned(p, bar1 + 2));
    CHECK(rebar_resize_calls == (shrunk ? 1 : 0));
    CHECK(rebar_releases == (shrunk ? 2 : 0));
    CHECK(rebar_cmd_writes == (shrunk ? 2 : 0));
    CHECK(rebar_pci_cmd == PCI_COMMAND_MEMORY && dev_errs == 0);
    nv_rs_pci_put(lease);
}

int main(void)
{
    struct pci_dev p;
    struct nv_rs_pci *lease = NULL;

    /* GB202 (64-bit BAR0), firmware left the VF BARs unassigned: BAR1 stays at 128 GiB. */
    p = pf(true, 128ULL << 30, false);
    reset_mocks(&p, 0);
    expect_open(&p, 2, 128ULL << 30, false);
    CHECK(pf_assign_count == 3); /* the VF BARs are still tried in the free space */

    /* GB202 with every VF BAR assigned by firmware (the host in #1120). */
    p = pf(true, 128ULL << 30, true);
    reset_mocks(&p, 0);
    expect_open(&p, 2, 128ULL << 30, false);
    CHECK(pf_assign_count == 0);

    /* The same rule for a PF with a 32-bit BAR0. */
    p = pf(false, 16ULL << 30, false);
    reset_mocks(&p, 0);
    expect_open(&p, 1, 16ULL << 30, false);

    /* The reveal layout could not be read: do not move the PF's BARs. */
    p = pf(false, 16ULL << 30, false);
    reset_mocks(&p, -EIO);
    expect_open(&p, 1, 16ULL << 30, false);

    /* A GA10x PF opted in through sriov_bdfs still shrinks to 256 MiB. */
    p = pf(false, 16ULL << 30, false);
    reset_mocks(&p, 1);
    expect_open(&p, 1, 256ULL << 20, true);

    /* ... but not while VFs are enabled. */
    p = pf(false, 16ULL << 30, false);
    reset_mocks(&p, 1);
    mock_num_vfs = 1;
    expect_open(&p, 1, 16ULL << 30, false);

    /* The opted-in shrink finds no space: both PF BARs are placed again at their old size. */
    p = pf(false, 16ULL << 30, false);
    reset_mocks(&p, 1);
    rebar_enospc_above_size = 7;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(rebar_resize_calls == 1 && rebar_releases == 2);
    CHECK(pci_resource_len(&p, 1) == (16ULL << 30));
    CHECK(nv_rs_pci_bar_is_assigned(&p, 1) && nv_rs_pci_bar_is_assigned(&p, 3));
    CHECK(rebar_pci_cmd == PCI_COMMAND_MEMORY && dev_errs == 0);
    nv_rs_pci_put(lease);

    /* PCI_COMMAND cannot be written back after the shrink: the probe fails. */
    p = pf(false, 16ULL << 30, false);
    reset_mocks(&p, 1);
    rebar_cmd_write_fail_at = 2;
    lease = NULL;
    CHECK(nv_rs_pci_open(&p, &lease) == -EIO);
    CHECK(lease == NULL && rebar_cmd_writes == 2 && dev_errs == 1);

    CHECK(allocations == 0 && warnings == 0);
    printf("{\"production_sriov_bar1_checks\":%u,\"physical_device_access\":false}\n", checks);
    return 0;
}
