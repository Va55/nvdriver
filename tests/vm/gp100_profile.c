// SPDX-License-Identifier: LicenseRef-MITNC-1.1
/* Guest-only GP100 profile: the production first open, flush page retirement and
 * removal of a Tesla P100, run on QEMU's EDU device behind a small register model.
 *
 * The model answers a register the way public sources describe it and records every
 * write. It is not a GPU: no engine, firmware, memory or timing stands behind it, so
 * it shows which steps the driver takes and in which order, not that a card accepts
 * them. A register without a rule here is not guessed: a write fails the test, a read
 * gets the error word of a register that is not there.
 *
 * Sources beside the rules: "Nouveau" is drivers/gpu/drm/nouveau/nvkm in Linux v6.12,
 * "OGKM" is NVIDIA's open-gpu-kernel-modules. */
#include <linux/iommu.h>
#include <linux/module.h>
#include "dma_adapter.h"
#include "gp100_profile.h"
#include "gpu_owner.h"
#include "pci_adapter.h"

/* The build renames these in every C file, so that Rust's calls arrive here. */
#undef nv_rs_pci_read32
#undef nv_rs_pci_write32
#undef nv_rs_pci_quiesce_dma
#undef nv_rs_dma_context_force_close
int nv_rs_pci_read32(struct nv_rs_pci *pci, u64 reg, u32 *value);
int nv_rs_pci_write32(struct nv_rs_pci *pci, u64 reg, u32 value);
int nv_rs_pci_quiesce_dma(struct nv_rs_pci *pci);
int nv_rs_dma_context_force_close(struct nv_rs_dma_context *context, unsigned int *freed);

bool vm_gp100;
module_param_named(gp100, vm_gp100, bool, 0400);

/* OGKM src/common/inc/swref/published/pascal/gp100/dev_pmc.h: NV_PMC_INTR_EN_SET(0),
 * write only, a written 1 enables that interrupt. Nouveau subdev/mc/gp100.c: which one
 * belongs to the replayable fault buffer. */
#define PMC_INTR_EN_SET 0x000160
#define PMC_INTR_FAULT 0x200
/* Nouveau subdev/top/gk104.c: the engine table, 64 words, type 0 is an unused word. */
#define PTOP_FIRST 0x022700
#define PTOP_LAST 0x0227fc
/* Nouveau subdev/pci/nv40.c: the PCI configuration space, seen from BAR0. */
#define PCI_CONFIG 0x088000
/* Nouveau subdev/fb/gf100.c: address >> 8 of the page a system memory flush writes to. */
#define FLUSH_PAGE 0x100c10
/* Nouveau subdev/acr/gm200.c: write 2 or 3, then read start or end of the protected
 * region. Address bits of zero stand for "no region". */
#define WPR_QUERY 0x100cd4
/* Nouveau subdev/fb/gp102.c (gp102_fb_vidmem_size): bits 9:4 << (bits 3:0 + 20). */
#define MEMORY_SIZE 0x100ce0
#define MEMORY_SIZE_16G 0x209
/* Nouveau subdev/devinit/gf100.c (gf100_devinit_preinit): devinit sets bit 1, and a suspend
 * clears it again. */
#define DEVINIT_STATE 0x02240c
#define DEVINIT_DONE 0x2
/* Nouveau engine/gr/gf100.c (gf100_gr_fecs_discover_image_size): data, method and
 * answer. falcon/gm200.c: 0x040 of a Falcon is its mailbox 0. */
#define FECS_MAILBOX0 0x409040
#define FECS_DATA 0x409500
#define FECS_METHOD 0x409504
#define FECS_ANSWER 0x409800
#define FECS_DISCOVER_IMAGE_SIZE 0x10
/* OGKM src/nvidia/generated/g_gpu_nvoc.h: GPU_READ_PRI_ERROR_CODE. */
#define PRI_ERROR 0xbad00000

/* Not a register: the driver gives the flush page's DMA memory back, value = pages. */
#define DMA_CLOSED U32_MAX

struct step {
    u32 reg, value;
    u32 flush_page;  /* what FLUSH_PAGE holds after this step */
    bool bus_master; /* from the function's real PCI command register */
};
/* The probe task makes every access of this load, so nothing here needs a lock. */
static struct step steps[32];
static unsigned int step_count, checks;
static u32 flush_page, wpr_query, memory_size, devinit_state;
static phys_addr_t flush_target; /* where flush_page led when the driver set it */
static bool bus_master_stuck, page_lost;
static int quiesce_error;
static struct iommu_domain *domain; /* NULL when device addresses are not translated */

static void __noreturn fail(int line)
{
    unsigned int i;

    for (i = 0; i < step_count; i++)
        pr_err("gp100 step %u: %08x = %08x, flush page %08x, bus master %u\n", i, steps[i].reg,
               steps[i].value, steps[i].flush_page, steps[i].bus_master);
    panic("NV_RS_VM_FAIL gp100_profile.c line %d", line);
}
#define CHECK(x) do { if (!(x)) fail(__LINE__); checks++; } while (0)

/* The memory that the IOMMU lets the device reach at the page, 0 for none. Without an
 * IOMMU there is nothing to look at: 0. */
static phys_addr_t page_target(u32 page)
{
    return domain ? iommu_iova_to_phys(domain, (u64)page << 8) : 0;
}

/* The page in the register still leads to the memory it led to when it was set. */
static bool page_kept(void)
{
    return !flush_page || !domain ||
           (flush_target && page_target(flush_page) == flush_target);
}

static void record(struct nv_rs_pci *pci, u32 reg, u32 value)
{
    u16 command = 0;

    if (step_count == ARRAY_SIZE(steps))
        fail(__LINE__);
    pci_read_config_word(to_pci_dev(nv_rs_pci_device(pci)), PCI_COMMAND, &command);
    if (!page_kept())
        page_lost = true;
    steps[step_count++] = (struct step){reg, value, flush_page, command & PCI_COMMAND_MASTER};
}

int nv_rs_pci_read32(struct nv_rs_pci *pci, u64 reg, u32 *value)
{
    int error;

    if (!vm_gp100)
        return nv_rs_pci_read32_inner(pci, reg, value);
    /* The production adapter decides first whether this device may still be read. */
    error = nv_rs_pci_read32_inner(pci, 0, value);
    if (error)
        return error;
    switch (reg) {
    case 0x000200: /* NV_PMC_ENABLE, dev_pmc.h: no engine is on. */
    case PTOP_FIRST ... PTOP_LAST:
    case FECS_MAILBOX0: /* FECS does not run and never answers. */
    case FECS_ANSWER:
        *value = 0;
        return 0;
    case PCI_CONFIG + PCI_COMMAND:
        pci_read_config_dword(to_pci_dev(nv_rs_pci_device(pci)), PCI_COMMAND, value);
        if (bus_master_stuck)
            *value |= PCI_COMMAND_MASTER;
        return 0;
    case FLUSH_PAGE:
        *value = flush_page;
        return 0;
    case WPR_QUERY:
        *value = wpr_query;
        return 0;
    case MEMORY_SIZE:
        *value = memory_size;
        return 0;
    case DEVINIT_STATE:
        *value = devinit_state;
        return 0;
    default:
        pr_warn("gp100: read of %06llx has no rule in gp100_profile.c\n", reg);
        *value = PRI_ERROR;
        return 0;
    }
}

int nv_rs_pci_write32(struct nv_rs_pci *pci, u64 reg, u32 value)
{
    int error;

    if (!vm_gp100)
        return nv_rs_pci_write32_inner(pci, reg, value);
    /* As for a read. 4 is EDU's own test register. */
    error = nv_rs_pci_write32_inner(pci, 4, value);
    if (error)
        return error;
    switch (reg) {
    case FLUSH_PAGE:
        /* The GPU can use the old page up to this write, and record() sees the new one. */
        if (!page_kept())
            page_lost = true;
        flush_page = value;
        flush_target = page_target(value);
        break;
    case WPR_QUERY:
        wpr_query = value;
        break;
    case PMC_INTR_EN_SET:
    case FECS_MAILBOX0:
    case FECS_DATA:
    case FECS_METHOD:
    case FECS_ANSWER:
        break;
    default:
        panic("NV_RS_VM_FAIL gp100: write of %08x to %06llx has no rule in gp100_profile.c",
              value, reg);
    }
    record(pci, reg, value);
    return 0;
}

/* EDU is a conventional PCI device, where the production function refuses. The same step
 * by the production bus master switch; the wait for pending PCIe transactions, which EDU
 * can not have, is left out and stands in as `quiesce_error`. */
int nv_rs_pci_quiesce_dma(struct nv_rs_pci *pci)
{
    int error;

    if (!vm_gp100)
        return nv_rs_pci_quiesce_dma_inner(pci);
    error = nv_rs_pci_bus_master(pci, false);
    return error ? error : quiesce_error;
}

static struct nv_rs_pci *gp100_pci;
int nv_rs_dma_context_force_close(struct nv_rs_dma_context *context, unsigned int *freed)
{
    if (vm_gp100)
        record(gp100_pci, DMA_CLOSED, nv_rs_dma_context_live(context));
    return nv_rs_dma_context_force_close_inner(context, freed);
}

/* The first step at or after `from` that writes `value` to `reg`. */
static unsigned int expect_step(unsigned int from, u32 reg, u32 value)
{
    for (; from < step_count; from++) {
        if (steps[from].reg == reg && steps[from].value == value) {
            checks++;
            return from;
        }
    }
    pr_err("gp100: no write of %08x to %08x\n", value, reg);
    fail(__LINE__);
}

static int open_gp100(const char *node)
{
    step_count = 0;
    return open_fixture_node(node);
}

/* The driver gave the GPU a page: 4 KiB aligned, below 4 GiB, mapped for the device. */
static u32 expect_page(unsigned int step)
{
    u32 page;

    CHECK(step < step_count && steps[step].reg == FLUSH_PAGE);
    page = steps[step].value;
    CHECK(page && IS_ALIGNED(page, 0x1000 >> 8) && page < 1U << 24);
    return page;
}

/* The register may only be cleared once the GPU can no longer write to memory, and the
 * page may only go back once the register is clear. */
static void expect_retired(unsigned int from, u32 page)
{
    from = expect_step(from, FLUSH_PAGE, 0);
    CHECK(!steps[from].bus_master);
    from = expect_step(from, DMA_CLOSED, 1);
    CHECK(!steps[from].flush_page);
    CHECK(!page_target(page));
}

/* The open fails before the first start step, and the page comes back. */
static void expect_refused(const char *node)
{
    u32 page;

    CHECK(open_gp100(node) == -EIO);
    page = expect_page(0);
    CHECK(step_count == 3);
    expect_retired(1, page);
}

/* A complete start and the retirement of its page. `from` is the step that sets the page. */
static void expect_start(unsigned int from)
{
    u32 page = expect_page(from);

    from = expect_step(from, WPR_QUERY, 2);
    CHECK(steps[from].bus_master);
    from = expect_step(from, WPR_QUERY, 3);
    from = expect_step(from, PMC_INTR_EN_SET, PMC_INTR_FAULT);
    from = expect_step(from, FECS_DATA, 0);
    from = expect_step(from, FECS_METHOD, FECS_DISCOVER_IMAGE_SIZE);
    CHECK(steps[from].bus_master && steps[from].flush_page == page);
    expect_retired(from, page);
}

void vm_gp100_profile(struct pci_dev *pdev)
{
    /* Nouveau engine/device/base.c: bits 28:20 of BOOT_0 are 0x130 for GP100. 0x15f8 is
     * the 16 GiB PCIe Tesla P100. As in the V100 fixture, revision fields are synthetic. */
    struct nv_rs_probe_info info = {0x10de, 0x15f8, 0x10de, 0, 0x130000a1, 0, 0x13000000};
    struct iommu_domain *found = iommu_get_domain_for_dev(&pdev->dev);
    struct nv_rs_gpu_owner *owner;
    struct nv_rs_pci *pci;
    char node[64];
    u32 page, value;
    int power_usage;

    if (found && (found->type == IOMMU_DOMAIN_DMA || found->type == IOMMU_DOMAIN_DMA_FQ))
        domain = found;
    CHECK(!nv_rs_pci_open(pdev, &pci));
    gp100_pci = pci;
    CHECK(!nv_rs_gpu_owner_queue_init());
    CHECK(nv_rs_pci_get(pci));
    CHECK(!nv_rs_gpu_owner_create(pci, &info, &owner));
    CHECK(!nv_rs_gpu_owner_register_open(owner));
    power_usage = vm_pci_power_usage(pci);
    snprintf(node, sizeof(node), "/dev/nvidia-rs-%s", dev_name(&pdev->dev));

    /* A card that nobody initialized, without and with a memory size. */
    memory_size = 0;
    expect_refused(node);
    memory_size = MEMORY_SIZE_16G;
    expect_refused(node);

    /* A good start, twice: the first one leaves nothing behind that stops the second. */
    devinit_state = DEVINIT_DONE;
    CHECK(!open_gp100(node));
    expect_start(0);
    CHECK(!open_gp100(node));
    expect_start(0);

    /* The GPU still reports bus mastering after the driver turned it off, and at the next
     * open its transactions do not end. It may write to the page, so the page must stay. */
    bus_master_stuck = true;
    CHECK(open_gp100(node) == -EIO);
    page = expect_page(0);
    CHECK(steps[step_count - 1].reg == FECS_METHOD);
    CHECK(flush_page == page && page_kept());
    bus_master_stuck = false;
    quiesce_error = -ETIMEDOUT;
    CHECK(open_gp100(node) == -ETIMEDOUT);
    CHECK(!step_count);
    CHECK(flush_page == page && page_kept());

    /* Once the GPU is quiet, the next open gives the old page back before it starts. */
    quiesce_error = 0;
    CHECK(!open_gp100(node));
    CHECK(step_count > 2 && steps[1].reg == DMA_CLOSED);
    expect_retired(0, page);
    expect_start(2);
    CHECK(!page_lost);

    /* Removal, in the order of the driver's unbind: first the runtime PM references of
     * the open files. The kernel releases the files of this task only after the probe, and
     * such a reference does not keep `pci`. Then no node, no register access, no owner. The
     * unload shows that no page or reference is left, because each would hold the module. */
    nv_rs_pci_pm_holds_retire_all(pci);
    CHECK(vm_pci_power_usage(pci) == power_usage);
    nv_rs_gpu_owner_remove(owner);
    CHECK(open_gp100(node) == -ENOENT);
    CHECK(nv_rs_pci_read32(pci, FLUSH_PAGE, &value) == -ENODEV);
    CHECK(nv_rs_pci_write32(pci, FLUSH_PAGE, 1) == -ENODEV);
    CHECK(!step_count && !flush_page);
    nv_rs_gpu_owner_queue_destroy();
    CHECK(!nv_rs_gpu_owner_pending());
    nv_rs_pci_mark_removed(pci);
    nv_rs_pci_put(pci);
    pr_info("NV_RS_VM_GP100_PASS {\"checks\":%u,\"iommu_dma_domain\":%s,\"gpu_parity\":false}\n",
            checks, domain ? "true" : "false");
}
