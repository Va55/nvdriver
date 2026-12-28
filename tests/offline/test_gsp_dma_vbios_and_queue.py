"""Host C unit tests compiling unmodified kernel-open/nvidia/gsp_dma_adapter.c.

Exercises the GSP message-queue allocator/sync/abandonment helpers, PCI info
extraction, and BAR0 PROM VBIOS parser (NVGI v1/v2/v3 RFRD prefix skipping,
PCIR/NPDS/RGIS + NPDE sub-image walking, unaligned PROM word-straddling reads,
and PCI Expansion ROM BAR fallback) that are not covered by the radix3-only
slice test.
"""

from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
NVIDIA_DIR = ROOT / "kernel-open/nvidia"
GSP_DMA_C = NVIDIA_DIR / "gsp_dma_adapter.c"
SUBPROCESS_TIMEOUT = 60


MOCK_TYPES_H = r"""
#ifndef _MOCK_LINUX_TYPES_H
#define _MOCK_LINUX_TYPES_H
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
typedef uint64_t dma_addr_t;
typedef uint64_t resource_size_t;
typedef unsigned int gfp_t;

#define GFP_KERNEL 0U
#define __GFP_ZERO 1U

#define PAGE_SHIFT 12U
#define PAGE_SIZE (1UL << PAGE_SHIFT)
#define TASK_SIZE_MAX 0x00007fffffffe000ULL

#define __iomem
#define BUILD_BUG_ON(cond) ((void)sizeof(char[1 - 2 * !!(cond)]))
#define min(a, b) ((a) < (b) ? (a) : (b))
#define min_t(type, a, b) ((type)(a) < (type)(b) ? (type)(a) : (type)(b))
#define container_of(ptr, type, member) \
    ((type *)((char *)(ptr) - offsetof(type, member)))

#endif
"""

MOCK_LIST_H = r"""
#ifndef _MOCK_LINUX_LIST_H
#define _MOCK_LINUX_LIST_H
struct list_head {
    struct list_head *next;
    struct list_head *prev;
};
#endif
"""

MOCK_ERRNO_H = r"""
#ifndef _MOCK_LINUX_ERRNO_H
#define _MOCK_LINUX_ERRNO_H
#ifndef ENOENT
#define ENOENT 2
#endif
#ifndef EIO
#define EIO 5
#endif
#ifndef ENOMEM
#define ENOMEM 12
#endif
#ifndef ENODEV
#define ENODEV 19
#endif
#ifndef EINVAL
#define EINVAL 22
#endif
#ifndef EFBIG
#define EFBIG 27
#endif
#ifndef ENOSPC
#define ENOSPC 28
#endif
#ifndef ERANGE
#define ERANGE 34
#endif
#endif
"""

MOCK_DEVICE_H = r"""
#ifndef _MOCK_LINUX_DEVICE_H
#define _MOCK_LINUX_DEVICE_H
struct device {
    int id;
};
void mock_dev_info(const struct device *dev, const char *fmt, ...);
#define dev_info(dev, fmt, ...) mock_dev_info((dev), (fmt), ##__VA_ARGS__)
#endif
"""

MOCK_DMA_MAPPING_H = r"""
#ifndef _MOCK_LINUX_DMA_MAPPING_H
#define _MOCK_LINUX_DMA_MAPPING_H
#include <linux/device.h>
#include <linux/types.h>
struct page;
enum dma_data_direction {
    DMA_BIDIRECTIONAL = 0,
    DMA_TO_DEVICE = 1,
};
void *dma_alloc_coherent(struct device *dev, size_t size, dma_addr_t *dma_handle, gfp_t gfp);
void dma_free_coherent(struct device *dev, size_t size, void *cpu_addr, dma_addr_t dma_handle);
dma_addr_t dma_map_page(struct device *dev, struct page *page, size_t offset, size_t size,
                        enum dma_data_direction dir);
int dma_mapping_error(struct device *dev, dma_addr_t dma_addr);
void dma_unmap_page(struct device *dev, dma_addr_t dma_addr, size_t size, enum dma_data_direction dir);
#endif
"""

MOCK_MM_H = r"""
#ifndef _MOCK_LINUX_MM_H
#define _MOCK_LINUX_MM_H
#include <linux/types.h>
struct page {
    unsigned char data[PAGE_SIZE];
};
struct page *alloc_page(gfp_t gfp);
void __free_page(struct page *page);
void *page_address(const struct page *page);
#endif
"""

MOCK_PCI_H = r"""
#ifndef _MOCK_LINUX_PCI_H
#define _MOCK_LINUX_PCI_H
#include <linux/types.h>
#include <string.h>

#define PCI_ROM_RESOURCE 6
#define IORESOURCE_ROM_SHADOW 0x00020000UL
#define PCI_SLOT(devfn) (((devfn) >> 3) & 0x1fU)
#define PCI_FUNC(devfn) ((devfn) & 0x07U)

struct pci_bus {
    u32 domain_nr;
    u8 number;
};

struct resource {
    u64 start;
    unsigned long flags;
};

struct pci_dev {
    struct pci_bus *bus;
    unsigned int devfn;
    u16 vendor;
    u16 device;
    u16 subsystem_vendor;
    u16 subsystem_device;
    u8 revision;
    struct resource resource[8];
};

static inline int pci_domain_nr(struct pci_bus *bus) { return (int)bus->domain_nr; }
static inline u64 pci_resource_start(struct pci_dev *pdev, int bar) { return pdev->resource[bar].start; }
void __iomem *pci_map_rom(struct pci_dev *pdev, size_t *size);
void pci_unmap_rom(struct pci_dev *pdev, void __iomem *rom);
static inline void memcpy_fromio(void *dst, const volatile void __iomem *src, size_t count)
{
    memcpy(dst, (const void *)src, count);
}
#endif
"""

MOCK_SLAB_H = r"""
#ifndef _MOCK_LINUX_SLAB_H
#define _MOCK_LINUX_SLAB_H
#include <linux/types.h>
void *mock_alloc(size_t size, int zero);
void mock_free(const void *p);
static inline void *kzalloc(size_t size, gfp_t gfp) { (void)gfp; return mock_alloc(size, 1); }
static inline void *kvcalloc(size_t n, size_t size, gfp_t gfp) { (void)gfp; return mock_alloc(n * size, 1); }
static inline void kfree(const void *p) { mock_free(p); }
static inline void kvfree(const void *p) { mock_free(p); }
#endif
"""

MOCK_STRING_H = r"""
#ifndef _MOCK_LINUX_STRING_H
#define _MOCK_LINUX_STRING_H
#include <string.h>
#endif
"""

MOCK_VMALLOC_H = r"""
#ifndef _MOCK_LINUX_VMALLOC_H
#define _MOCK_LINUX_VMALLOC_H
#endif
"""

MOCK_BARRIER_H = r"""
#ifndef _MOCK_ASM_BARRIER_H
#define _MOCK_ASM_BARRIER_H
void mock_dma_wmb(void);
void mock_dma_rmb(void);
#define dma_wmb() mock_dma_wmb()
#define dma_rmb() mock_dma_rmb()
#endif
"""

HARNESS_C = r"""
#include <assert.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <asm/barrier.h>
#include <linux/device.h>
#include <linux/dma-mapping.h>
#include <linux/errno.h>
#include <linux/mm.h>
#include <linux/pci.h>
#include <linux/slab.h>
#include <linux/types.h>

#include "dma_adapter.h"
#include "gsp_dma_adapter.h"
#include "pci_adapter.h"

/* ---------------- Global mock state ---------------- */

struct nv_rs_pci {
    struct device dev;
    struct pci_dev *pdev;
    int refcount;
    bool get_fails;
    bool removed;
};

static int mock_live_allocs = 0;
static int mock_live_coherent = 0;
static int mock_coherent_fail = 0;
static int mock_wmb_calls = 0;
static int mock_rmb_calls = 0;
static int mock_dev_info_calls = 0;
static struct nv_rs_retained *mock_retained_head = NULL;
static int mock_retain_calls = 0;

void *mock_alloc(size_t size, int zero)
{
    void *p = zero ? calloc(1, size ? size : 1) : malloc(size ? size : 1);
    if (p)
        mock_live_allocs++;
    return p;
}

void mock_free(const void *p)
{
    if (!p)
        return;
    assert(mock_live_allocs > 0);
    mock_live_allocs--;
    free((void *)p);
}

void mock_dma_wmb(void) { mock_wmb_calls++; }
void mock_dma_rmb(void) { mock_rmb_calls++; }
void mock_dev_info(const struct device *dev, const char *fmt, ...)
{
    (void)dev;
    (void)fmt;
    mock_dev_info_calls++;
}

void *dma_alloc_coherent(struct device *dev, size_t size, dma_addr_t *dma_handle, gfp_t gfp)
{
    (void)dev;
    (void)gfp;
    if (mock_coherent_fail)
        return NULL;
    void *p = malloc(size);
    if (!p)
        return NULL;
    /* Poison non-zero before allocation so we verify gsp_queue_alloc clears it. */
    memset(p, 0xaa, size);
    *dma_handle = 0x80000000ULL + ((u64)(uintptr_t)p & 0x00fff000ULL);
    mock_live_coherent++;
    return p;
}

void dma_free_coherent(struct device *dev, size_t size, void *cpu_addr, dma_addr_t dma_handle)
{
    (void)dev;
    (void)size;
    (void)dma_handle;
    assert(mock_live_coherent > 0);
    mock_live_coherent--;
    free(cpu_addr);
}

struct page *alloc_page(gfp_t gfp)
{
    return (gfp & __GFP_ZERO) ? calloc(1, sizeof(struct page)) : malloc(sizeof(struct page));
}
void __free_page(struct page *page) { free(page); }
void *page_address(const struct page *page) { return (void *)page->data; }

dma_addr_t dma_map_page(struct device *dev, struct page *page, size_t offset, size_t size,
                        enum dma_data_direction dir)
{
    (void)dev;
    (void)offset;
    (void)size;
    (void)dir;
    return 0x40000000ULL + ((u64)(uintptr_t)page & 0xffff000ULL);
}
int dma_mapping_error(struct device *dev, dma_addr_t dma_addr)
{
    (void)dev;
    return dma_addr == (dma_addr_t)~0ULL;
}
void dma_unmap_page(struct device *dev, dma_addr_t dma_addr, size_t size, enum dma_data_direction dir)
{
    (void)dev;
    (void)dma_addr;
    (void)size;
    (void)dir;
}

void nv_rs_retain(struct nv_rs_retained *r, struct device *dev, void (*free_fn)(struct nv_rs_retained *))
{
    r->dev = dev;
    r->free = free_fn;
    r->next = mock_retained_head;
    mock_retained_head = r;
    mock_retain_calls++;
}

bool nv_rs_pci_get(struct nv_rs_pci *pci)
{
    if (!pci || pci->get_fails)
        return false;
    pci->refcount++;
    return true;
}

void nv_rs_pci_put(struct nv_rs_pci *pci)
{
    assert(pci != NULL && pci->refcount > 0);
    pci->refcount--;
}

struct device *nv_rs_pci_device(struct nv_rs_pci *pci) { return &pci->dev; }
void *nv_rs_pci_pdev(struct nv_rs_pci *pci) { return pci->pdev; }
bool nv_rs_pci_is_removed(struct nv_rs_pci *pci) { return pci->removed; }

int nv_rs_pci_bar_index(struct pci_dev *pdev, unsigned int bar)
{
    (void)pdev;
    /* Standard NVIDIA 64-bit BAR layout: BAR0=0, BAR1=1, BAR3(bar=2)=3. */
    return bar == 2 ? 3 : (int)bar;
}

/* ---------------- PROM & Expansion ROM mocks ---------------- */

static u8 mock_prom[0x20000]; /* 128 KiB window within 1 MiB PROM aperture */
static int mock_prom_err = 0;
static u8 mock_exp_rom[4096];
static size_t mock_exp_rom_size = 0;
static bool mock_exp_rom_present = false;
static int mock_exp_rom_map_balance = 0;

static void prom_write_u8(size_t off, u8 v) { mock_prom[off] = v; }
static void prom_write_u16(size_t off, u16 v)
{
    mock_prom[off] = (u8)(v & 0xffU);
    mock_prom[off + 1] = (u8)((v >> 8) & 0xffU);
}
static void prom_write_u32(size_t off, u32 v)
{
    mock_prom[off] = (u8)(v & 0xffU);
    mock_prom[off + 1] = (u8)((v >> 8) & 0xffU);
    mock_prom[off + 2] = (u8)((v >> 16) & 0xffU);
    mock_prom[off + 3] = (u8)((v >> 24) & 0xffU);
}

int nv_rs_pci_read32(struct nv_rs_pci *pci, u64 offset, u32 *value)
{
    (void)pci;
    if (mock_prom_err)
        return mock_prom_err;
    assert(offset >= 0x300000ULL && (offset & 3ULL) == 0);
    size_t rel = (size_t)(offset - 0x300000ULL);
    if (rel + 4 > sizeof(mock_prom))
        return -EIO;
    *value = (u32)mock_prom[rel] | ((u32)mock_prom[rel + 1] << 8) |
             ((u32)mock_prom[rel + 2] << 16) | ((u32)mock_prom[rel + 3] << 24);
    return 0;
}

void __iomem *pci_map_rom(struct pci_dev *pdev, size_t *size)
{
    (void)pdev;
    if (!mock_exp_rom_present) {
        *size = 0;
        return NULL;
    }
    mock_exp_rom_map_balance++;
    *size = mock_exp_rom_size;
    return mock_exp_rom;
}

void pci_unmap_rom(struct pci_dev *pdev, void __iomem *rom)
{
    (void)pdev;
    assert(rom == mock_exp_rom);
    assert(mock_exp_rom_map_balance > 0);
    mock_exp_rom_map_balance--;
}

/* ---------------- Test cases ---------------- */

static void test_gsp_queue_lifecycle(void)
{
    struct nv_rs_pci pci = { .dev = { .id = 1 }, .refcount = 1 };
    u64 pt_dma = 1;
    u8 *vmap = (u8 *)0x1;
    size_t total_bytes = 1;
    u32 pt_entries = 1;
    void *handle = (void *)0x1;

    /* Invalid arguments & alignment/bounds checks. */
    assert(nv_rs_gsp_queue_alloc(NULL, 8192, 8192, &pt_dma, &vmap, &total_bytes, &pt_entries, &handle) == -EINVAL);
    assert(nv_rs_gsp_queue_alloc(&pci, 4096, 8192, &pt_dma, &vmap, &total_bytes, &pt_entries, &handle) == -EINVAL);
    assert(nv_rs_gsp_queue_alloc(&pci, 8192, 4096, &pt_dma, &vmap, &total_bytes, &pt_entries, &handle) == -EINVAL);
    assert(nv_rs_gsp_queue_alloc(&pci, 8193, 8192, &pt_dma, &vmap, &total_bytes, &pt_entries, &handle) == -EINVAL);
    /* Exceeding 512 total 4 KiB entries (512 data pages + 1 PT page = 513 > 512) -> -EINVAL. */
    assert(nv_rs_gsp_queue_alloc(&pci, 1024 * 1024, 1024 * 1024, &pt_dma, &vmap, &total_bytes, &pt_entries, &handle) == -EINVAL);
    assert(pci.refcount == 1);

    /* Removed device & failed pci_get -> -ENODEV without leaking refcount. */
    pci.get_fails = true;
    assert(nv_rs_gsp_queue_alloc(&pci, 8192, 8192, &pt_dma, &vmap, &total_bytes, &pt_entries, &handle) == -ENODEV);
    pci.get_fails = false;
    pci.removed = true;
    assert(nv_rs_gsp_queue_alloc(&pci, 8192, 8192, &pt_dma, &vmap, &total_bytes, &pt_entries, &handle) == -ENODEV);
    assert(pci.refcount == 1);
    pci.removed = false;

    /* Coherent DMA failure frees q and releases PCI ref. */
    mock_coherent_fail = 1;
    assert(nv_rs_gsp_queue_alloc(&pci, 8192, 8192, &pt_dma, &vmap, &total_bytes, &pt_entries, &handle) == -ENOMEM);
    assert(pci.refcount == 1 && mock_live_allocs == 0 && mock_live_coherent == 0);
    mock_coherent_fail = 0;

    /* Standard 256 KiB CMDQ + 512 KiB STATQ = 192 data pages + 1 PT page = 193 entries. */
    mock_wmb_calls = 0;
    mock_rmb_calls = 0;
    mock_dev_info_calls = 0;
    assert(nv_rs_gsp_queue_alloc(&pci, 256 * 1024, 512 * 1024, &pt_dma, &vmap, &total_bytes, &pt_entries, &handle) == 0);
    assert(pci.refcount == 2);
    assert(pt_entries == 193);
    assert(total_bytes == 193 * 4096);
    assert(mock_wmb_calls == 1 && mock_dev_info_calls == 2);

    const u64 *pt = (const u64 *)vmap;
    for (u32 i = 0; i < pt_entries; i++)
        assert(pt[i] == pt_dma + ((u64)i << 12));
    /* Remaining bytes in PT page and data pages must be zeroed. */
    assert(pt[193] == 0);
    assert(vmap[4096] == 0 && vmap[total_bytes - 1] == 0);

    /* Sync barriers & out-of-bounds/zero-len/NULL no-ops. */
    nv_rs_gsp_queue_sync_write(NULL);
    nv_rs_gsp_queue_sync_write_range(handle, 0, 0);
    nv_rs_gsp_queue_sync_write_range(handle, total_bytes, 4);
    nv_rs_gsp_queue_sync_page(handle, total_bytes);
    assert(mock_wmb_calls == 1);

    nv_rs_gsp_queue_sync_write(handle);
    nv_rs_gsp_queue_sync_write_range(handle, 4096, 64);
    nv_rs_gsp_queue_sync_page(handle, 4096);
    assert(mock_wmb_calls == 4);

    nv_rs_gsp_queue_sync_read(NULL);
    nv_rs_gsp_queue_sync_read_range(handle, 0, 0);
    nv_rs_gsp_queue_sync_read_range(handle, total_bytes, 4);
    assert(mock_rmb_calls == 0);

    nv_rs_gsp_queue_sync_read(handle);
    nv_rs_gsp_queue_sync_read_range(handle, 4096, 64);
    assert(mock_rmb_calls == 2);

    /* Abandon PCI drops lease once, retains buffer, and retained callback frees all memory. */
    mock_retained_head = NULL;
    mock_retain_calls = 0;
    nv_rs_gsp_queue_abandon_pci(NULL);
    nv_rs_gsp_queue_abandon_pci(handle);
    nv_rs_gsp_queue_abandon_pci(handle); /* idempotent second call */
    assert(mock_retain_calls == 1 && pci.refcount == 1);
    assert(mock_retained_head != NULL && mock_retained_head->dev == &pci.dev);
    mock_retained_head->free(mock_retained_head);
    mock_retained_head = NULL;
    assert(mock_live_allocs == 0 && mock_live_coherent == 0);

    /* Normal alloc + direct free path. */
    assert(nv_rs_gsp_queue_alloc(&pci, 8192, 8192, &pt_dma, &vmap, &total_bytes, &pt_entries, &handle) == 0);
    assert(pt_entries == 5 && pci.refcount == 2);
    nv_rs_gsp_queue_free(NULL);
    nv_rs_gsp_queue_free(handle);
    assert(pci.refcount == 1 && mock_live_allocs == 0 && mock_live_coherent == 0);
}

static void test_gsp_pci_info(void)
{
    struct pci_bus bus = { .domain_nr = 3, .number = 0xb3 };
    struct pci_dev pdev = {
        .bus = &bus,
        .devfn = (0x0cU << 3) | 0x02U,
        .vendor = 0x10de,
        .device = 0x2684,
        .subsystem_vendor = 0x10de,
        .subsystem_device = 0x1685,
        .revision = 0xa1,
    };
    pdev.resource[0].start = 0xf6000000ULL;
    pdev.resource[1].start = 0xe000000000ULL;
    pdev.resource[3].start = 0xf4000000ULL;
    pdev.resource[PCI_ROM_RESOURCE].flags = IORESOURCE_ROM_SHADOW;

    struct nv_rs_pci pci = { .pdev = &pdev, .refcount = 1 };
    struct nv_rs_gsp_pci_info info;

    assert(nv_rs_gsp_pci_info(NULL, &info) == -EINVAL);
    assert(nv_rs_gsp_pci_info(&pci, NULL) == -EINVAL);
    pci.removed = true;
    assert(nv_rs_gsp_pci_info(&pci, &info) == -ENODEV);
    pci.removed = false;
    pci.pdev = NULL;
    assert(nv_rs_gsp_pci_info(&pci, &info) == -ENODEV);
    pci.pdev = &pdev;

    assert(nv_rs_gsp_pci_info(&pci, &info) == 0);
    assert(info.bar0_phys == 0xf6000000ULL);
    assert(info.bar1_phys == 0xe000000000ULL);
    assert(info.bar2_phys == 0xf4000000ULL);
    assert(info.max_user_va == TASK_SIZE_MAX);
    assert(info.host_page_size == PAGE_SIZE);
    assert(info.domain == 3 && info.bus == 0xb3 && info.device == 0x0c && info.function == 0x02);
    assert(info.vendor_id == 0x10de && info.device_id == 0x2684);
    assert(info.subvendor_id == 0x10de && info.subdevice_id == 0x1685 && info.revision_id == 0xa1);
    assert(info.is_primary == 1);

    pdev.resource[PCI_ROM_RESOURCE].flags = 0;
    assert(nv_rs_gsp_pci_info(&pci, &info) == 0);
    assert(info.is_primary == 0);
}

static void write_pcir_image(size_t base, u16 sig, u16 pcir_rel, u32 pcir_sig, u16 pcir_len,
                             u16 img_blocks, u8 indicator)
{
    prom_write_u16(base, sig);
    prom_write_u16(base + 0x18U, pcir_rel);
    size_t pcir = base + pcir_rel;
    prom_write_u32(pcir, pcir_sig);
    prom_write_u16(pcir + 0x0aU, pcir_len);
    prom_write_u16(pcir + 0x10U, img_blocks);
    prom_write_u8(pcir + 0x15U, indicator);
}

static void test_gsp_read_vbios(void)
{
    struct pci_dev pdev = { 0 };
    struct nv_rs_pci pci = { .pdev = &pdev, .refcount = 1 };
    u8 dst[4096];
    size_t out_bytes = 99;

    /* Invalid arguments and removed device. */
    assert(nv_rs_gsp_read_vbios(NULL, dst, sizeof(dst), &out_bytes) == -EINVAL);
    assert(nv_rs_gsp_read_vbios(&pci, NULL, sizeof(dst), &out_bytes) == -EINVAL);
    assert(nv_rs_gsp_read_vbios(&pci, dst, 511, &out_bytes) == -EINVAL);
    assert(nv_rs_gsp_read_vbios(&pci, dst, sizeof(dst), NULL) == -EINVAL);
    pci.removed = true;
    assert(nv_rs_gsp_read_vbios(&pci, dst, sizeof(dst), &out_bytes) == -ENODEV);
    pci.removed = false;

    /* 1. Direct ROM (0xaa55) with 2 images (PCIR + NPDS), including unaligned pcir_rel (byte_off == 3). */
    memset(mock_prom, 0, sizeof(mock_prom));
    mock_prom_err = 0;
    mock_exp_rom_present = false;
    /* Image 0: 1 block (512 B), pcir_rel = 0x23 (unaligned -> exercises word-straddling prom_read_u16/u32). */
    write_pcir_image(0, 0xaa55U, 0x23U, 0x52494350U /* PCIR */, 0x18U, 1, 0x00U);
    prom_write_u32(0x1fcU, 0x11223344U);
    /* Image 1 at 512: 2 blocks (1024 B), NPDS signature, last_img = 1. */
    write_pcir_image(512, 0xaa55U, 0x40U, 0x5344504eU /* NPDS */, 0x18U, 2, 0x80U);
    prom_write_u32(512 + 1020, 0xaabbccddU);

    assert(nv_rs_gsp_read_vbios(&pci, dst, sizeof(dst), &out_bytes) == 0);
    assert(out_bytes == 1536);
    assert(dst[0] == 0x55 && dst[1] == 0xaa);
    assert(dst[0x1fc] == 0x44 && dst[0x1ff] == 0x11);
    assert(dst[512 + 1020] == 0xdd && dst[512 + 1023] == 0xaa);

    /* 2. NVGI v2 prefix + NPDE (npde_len > 0x0a overriding last_img=0 -> second image with RGIS). */
    memset(mock_prom, 0, sizeof(mock_prom));
    prom_write_u32(0, 0x4947564eU); /* "NVGI" */
    /* w1: ver=2 at bits[15:8], ptr_base=0x100 at bits[30:16] -> ptr_off=0x104 holds bios_start=0x400. */
    prom_write_u32(4, (2U << 8) | (0x100U << 16));
    prom_write_u32(0x104, 0x400U);
    /* Image 0 at 0x400: PCIR says last_img=1 & blocks=3, but NPDE (len=0x10) overrides last_img=0 & blocks=1. */
    write_pcir_image(0x400, 0x4e56U, 0x40U, 0x52494350U, 0x18U, 3, 0x80U);
    size_t npde0 = (0x400 + 0x40U + 0x18U + 0xfU) & ~0xfULL; /* 0x460 */
    prom_write_u32(npde0, 0x4544504eU); /* "NPDE" */
    prom_write_u16(npde0 + 4, 0x0100U); /* rev */
    prom_write_u16(npde0 + 6, 0x0010U); /* len > 0x0a */
    prom_write_u16(npde0 + 8, 1U);      /* sub-image blocks = 1 */
    prom_write_u8(npde0 + 0x0a, 0x00U); /* last_img = 0 */
    /* Image 1 at 0x600: RGIS, blocks=1, last_img=1. */
    write_pcir_image(0x600, 0xaa55U, 0x40U, 0x53494752U /* RGIS */, 0x18U, 1, 0x80U);
    prom_write_u32(0x600 + 508, 0xdeadbeefU);

    assert(nv_rs_gsp_read_vbios(&pci, dst, sizeof(dst), &out_bytes) == 0);
    assert(out_bytes == 1024);
    assert(dst[0] == 0x56 && dst[1] == 0x4e);
    assert(dst[512 + 508] == 0xef && dst[512 + 511] == 0xde);

    /* 3. NVGI v3 (RFRD) prefix + short NPDE (npde_len == 0x0a clearing last_img when img_blocks > npde_sub). */
    memset(mock_prom, 0, sizeof(mock_prom));
    prom_write_u32(0, 0x4947564eU);
    prom_write_u32(4, 3U << 8);      /* ver = 3 */
    prom_write_u32(8, 0x200U);       /* w2 -> rfrd_base pointer at 0x200 */
    prom_write_u32(0x200, 0x1000U);  /* rfrd_base = 0x1000 */
    prom_write_u32(0x2000, 0x44524652U); /* "RFRD" at rfrd_base + 0x1000 */
    prom_write_u32(0x2008, 0x3000U);     /* bios_start = 0x3000 */
    write_pcir_image(0x3000, 0xbb77U, 0x40U, 0x52494350U, 0x18U, 2, 0x80U);
    size_t npde_short = (0x3000 + 0x40U + 0x18U + 0xfU) & ~0xfULL;
    prom_write_u32(npde_short, 0x4544504eU);
    prom_write_u16(npde_short + 4, 0x0101U);
    prom_write_u16(npde_short + 6, 0x000aU); /* len <= 0x0a */
    prom_write_u16(npde_short + 8, 1U);      /* npde_sub=1 < img_blocks=2 -> clears last_img */
    write_pcir_image(0x3200, 0xaa55U, 0x40U, 0x52494350U, 0x18U, 2, 0x80U);
    prom_write_u32(0x3200 + 1020, 0xcafebabeU);

    assert(nv_rs_gsp_read_vbios(&pci, dst, sizeof(dst), &out_bytes) == 0);
    assert(out_bytes == 1536);
    assert(dst[0] == 0x77 && dst[1] == 0xbb);
    assert(dst[512 + 1020] == 0xbe && dst[512 + 1023] == 0xca);

    /* 4. Invalid PROM falls back to PCI Expansion ROM BAR when present, and returns error when absent. */
    memset(mock_prom, 0xff, 64);
    mock_exp_rom_present = false;
    assert(nv_rs_gsp_read_vbios(&pci, dst, sizeof(dst), &out_bytes) == -ENOENT);
    assert(out_bytes == 0);

    /* Expansion ROM smaller than 512 bytes must still be unmapped and rejected. */
    mock_exp_rom_present = true;
    mock_exp_rom_size = 256;
    assert(nv_rs_gsp_read_vbios(&pci, dst, sizeof(dst), &out_bytes) == -ENOENT);
    assert(mock_exp_rom_map_balance == 0 && out_bytes == 0);

    /* Valid Expansion ROM fallback copies min(rom_sz, max_bytes) and unmaps ROM. */
    memset(mock_exp_rom, 0x5a, sizeof(mock_exp_rom));
    mock_exp_rom[0] = 0x55;
    mock_exp_rom[1] = 0xaa;
    mock_exp_rom_size = 2048;
    assert(nv_rs_gsp_read_vbios(&pci, dst, 1024, &out_bytes) == 0);
    assert(mock_exp_rom_map_balance == 0 && out_bytes == 1024);
    assert(dst[0] == 0x55 && dst[1] == 0xaa && dst[1023] == 0x5a);
}

int main(void)
{
    test_gsp_queue_lifecycle();
    test_gsp_pci_info();
    test_gsp_read_vbios();
    nv_rs_gsp_log(NULL, 0, 0, 0);
    assert(mock_live_allocs == 0);
    assert(mock_live_coherent == 0);
    assert(mock_exp_rom_map_balance == 0);
    puts("OK");
    return 0;
}
"""


def _write_mock_headers(inc_dir: Path) -> None:
    linux_dir = inc_dir / "linux"
    asm_dir = inc_dir / "asm"
    linux_dir.mkdir(parents=True)
    asm_dir.mkdir(parents=True)
    linux_headers = {
        "device.h": MOCK_DEVICE_H,
        "dma-mapping.h": MOCK_DMA_MAPPING_H,
        "errno.h": MOCK_ERRNO_H,
        "list.h": MOCK_LIST_H,
        "mm.h": MOCK_MM_H,
        "pci.h": MOCK_PCI_H,
        "slab.h": MOCK_SLAB_H,
        "string.h": MOCK_STRING_H,
        "types.h": MOCK_TYPES_H,
        "vmalloc.h": MOCK_VMALLOC_H,
    }
    for name, content in linux_headers.items():
        (linux_dir / name).write_text(content, encoding="utf-8")
    (asm_dir / "barrier.h").write_text(MOCK_BARRIER_H, encoding="utf-8")


class GspDmaVbiosAndQueueHostTests(unittest.TestCase):
    def test_gsp_dma_vbios_pci_info_and_queue(self) -> None:
        compiler = shutil.which("cc")
        if not compiler:
            self.skipTest("requires cc")
        with tempfile.TemporaryDirectory() as tmp:
            td = Path(tmp)
            inc_dir = td / "include"
            _write_mock_headers(inc_dir)
            harness = td / "harness.c"
            harness.write_text(HARNESS_C, encoding="utf-8")
            binary = td / "gsp_dma_test"
            cmd = [
                compiler,
                "-std=gnu11",
                "-O2",
                "-UNDEBUG",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-Wmissing-prototypes",
                "-Wstrict-prototypes",
                "-I",
                str(inc_dir),
                "-I",
                str(NVIDIA_DIR),
                str(GSP_DMA_C),
                str(harness),
                "-o",
                str(binary),
            ]
            subprocess.run(cmd, check=True, timeout=SUBPROCESS_TIMEOUT)
            res = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=SUBPROCESS_TIMEOUT)
            self.assertEqual(res.stdout.strip(), "OK")


if __name__ == "__main__":
    unittest.main()
