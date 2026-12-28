"""Host C unit tests compiling unmodified rom_fw_adapter.c and rom_acpi_adapter.c."""

from __future__ import annotations

from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
KERNEL_NVIDIA = ROOT / "kernel-open" / "nvidia"

MOCK_HEADERS = {
    "linux/types.h": r"""
#ifndef MOCK_LINUX_TYPES_H
#define MOCK_LINUX_TYPES_H
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef unsigned long long u64;
typedef long long s64;
typedef unsigned long long dma_addr_t;
typedef unsigned int gfp_t;
typedef unsigned long pteval_t;
typedef struct { pteval_t pte; } pte_t;
#define pte_val(x) ((x).pte)
#endif
""",
    "linux/list.h": r"""
#ifndef MOCK_LINUX_LIST_H
#define MOCK_LINUX_LIST_H
struct list_head { struct list_head *next, *prev; };
#endif
""",
    "linux/version.h": r"""
#ifndef MOCK_LINUX_VERSION_H
#define MOCK_LINUX_VERSION_H
#endif
""",
    "linux/overflow.h": r"""
#ifndef MOCK_LINUX_OVERFLOW_H
#define MOCK_LINUX_OVERFLOW_H
#define check_add_overflow(a, b, d) __builtin_add_overflow((a), (b), (d))
#endif
""",
    "linux/atomic.h": r"""
#ifndef MOCK_LINUX_ATOMIC_H
#define MOCK_LINUX_ATOMIC_H
#include <linux/types.h>
typedef struct { s64 counter; } atomic64_t;
#define ATOMIC64_INIT(v) { (v) }
static inline s64 atomic64_read(const atomic64_t *v) { return v->counter; }
static inline s64 atomic64_cmpxchg(atomic64_t *v, s64 old, s64 new_val)
{
    s64 cur = v->counter;
    if (cur == old)
        v->counter = new_val;
    return cur;
}
#endif
""",
    "linux/mutex.h": r"""
#ifndef MOCK_LINUX_MUTEX_H
#define MOCK_LINUX_MUTEX_H
#include <assert.h>
struct mutex { int locked; int destroyed; };
static inline void mutex_init(struct mutex *m) { m->locked = 0; m->destroyed = 0; }
static inline void mutex_lock(struct mutex *m) { assert(!m->destroyed && !m->locked); m->locked = 1; }
static inline void mutex_unlock(struct mutex *m) { assert(!m->destroyed && m->locked); m->locked = 0; }
static inline void mutex_destroy(struct mutex *m) { assert(!m->locked); m->destroyed = 1; }
#endif
""",
    "linux/kernel.h": r"""
#ifndef MOCK_LINUX_KERNEL_H
#define MOCK_LINUX_KERNEL_H
#include <limits.h>
#include <stdbool.h>
#include <stddef.h>
#include <linux/types.h>
#define S64_MAX LLONG_MAX
#define max_t(type, a, b) ((type)(a) > (type)(b) ? (type)(a) : (type)(b))
static inline bool is_power_of_2(unsigned long long n) { return n != 0 && (n & (n - 1)) == 0; }
#endif
""",
    "linux/mm.h": r"""
#ifndef MOCK_LINUX_MM_H
#define MOCK_LINUX_MM_H
#include <linux/types.h>
#define PAGE_SHIFT 12
#define PAGE_SIZE (1UL << PAGE_SHIFT)
#define MAX_PAGE_ORDER 10u
#define GFP_KERNEL 0u
#define __GFP_ZERO 1u
struct page {
    unsigned long pfn;
    void *vaddr;
    unsigned int order;
};
static inline unsigned int get_order(unsigned long size)
{
    unsigned int order = 0;
    unsigned long bytes = PAGE_SIZE;
    while (bytes < size) {
        bytes <<= 1;
        order++;
    }
    return order;
}
struct page *alloc_pages(gfp_t gfp, unsigned int order);
void __free_pages(struct page *page, unsigned int order);
void *page_address(const struct page *page);
unsigned long page_to_pfn(const struct page *page);
struct page *virt_to_page(const void *addr);
#endif
""",
    "linux/slab.h": r"""
#ifndef MOCK_LINUX_SLAB_H
#define MOCK_LINUX_SLAB_H
#include <stddef.h>
#include <linux/types.h>
void *kzalloc(size_t size, gfp_t flags);
void kfree(const void *ptr);
#endif
""",
    "linux/dma-mapping.h": r"""
#ifndef MOCK_LINUX_DMA_MAPPING_H
#define MOCK_LINUX_DMA_MAPPING_H
#include <linux/types.h>
#include <linux/mm.h>
enum dma_data_direction { DMA_BIDIRECTIONAL = 0, DMA_TO_DEVICE = 1 };
#define DMA_BIT_MASK(n) (((n) == 64) ? ~0ULL : ((1ULL << (n)) - 1ULL))
struct device { u64 *dma_mask; void *acpi_handle; };
dma_addr_t dma_map_page(struct device *dev, struct page *page, size_t offset,
                        size_t size, enum dma_data_direction dir);
int dma_mapping_error(struct device *dev, dma_addr_t addr);
void dma_unmap_page(struct device *dev, dma_addr_t addr, size_t size,
                    enum dma_data_direction dir);
void dma_sync_single_for_cpu(struct device *dev, dma_addr_t addr, size_t size,
                             enum dma_data_direction dir);
void dma_sync_single_for_device(struct device *dev, dma_addr_t addr, size_t size,
                                enum dma_data_direction dir);
void dma_wmb(void);
#endif
""",
    "asm/set_memory.h": r"""
#ifndef MOCK_ASM_SET_MEMORY_H
#define MOCK_ASM_SET_MEMORY_H
int set_memory_uc(unsigned long addr, int numpages);
int set_memory_wb(unsigned long addr, int numpages);
#endif
""",
    "asm/pgtable.h": r"""
#ifndef MOCK_ASM_PGTABLE_H
#define MOCK_ASM_PGTABLE_H
#include <linux/types.h>
#define _PAGE_PRESENT 0x1UL
#define _PAGE_PWT 0x8UL
#define _PAGE_PCD 0x10UL
#define _PAGE_PAT 0x80UL
#define _PAGE_PSE 0x80UL
#define _PAGE_PAT_LARGE 0x1000UL
#define _PAGE_CACHE_MASK (_PAGE_PWT | _PAGE_PCD | _PAGE_PAT)
#define _PAGE_CACHE_MODE_WB 0u
#define _PAGE_CACHE_MODE_UC_MINUS 2u
#define PG_LEVEL_4K 1u
#define PG_LEVEL_2M 2u
static inline unsigned long cachemode2protval(unsigned long mode)
{
    if (mode == _PAGE_CACHE_MODE_WB)
        return 0UL;
    if (mode == _PAGE_CACHE_MODE_UC_MINUS)
        return _PAGE_PCD;
    return _PAGE_PWT | _PAGE_PCD | _PAGE_PAT;
}
static inline pteval_t protval_large_2_4k(pteval_t val)
{
    pteval_t out = val & ~(_PAGE_PSE | _PAGE_PAT_LARGE);
    if (val & _PAGE_PAT_LARGE)
        out |= _PAGE_PAT;
    return out;
}
pte_t *lookup_address(unsigned long address, unsigned int *level);
#endif
""",
    "linux/string.h": r"""
#ifndef MOCK_LINUX_STRING_H
#define MOCK_LINUX_STRING_H
#include <string.h>
#endif
""",
    "linux/interrupt.h": r"""
#ifndef MOCK_LINUX_INTERRUPT_H
#define MOCK_LINUX_INTERRUPT_H
#include <stdbool.h>
bool in_interrupt(void);
bool irqs_disabled(void);
#endif
""",
    "linux/preempt.h": r"""
#ifndef MOCK_LINUX_PREEMPT_H
#define MOCK_LINUX_PREEMPT_H
#include <stdbool.h>
bool in_atomic(void);
#endif
""",
    "linux/acpi.h": r"""
#ifndef MOCK_LINUX_ACPI_H
#define MOCK_LINUX_ACPI_H
#include <stddef.h>
#include <linux/types.h>
#include <linux/dma-mapping.h>
typedef void *acpi_handle;
typedef unsigned int acpi_status;
#define AE_OK 0u
#define AE_ERROR 1u
#define ACPI_FAILURE(s) ((s) != AE_OK)
#define ACPI_ALLOCATE_BUFFER ((size_t)-1)
#define ACPI_TYPE_INTEGER 1u
#define ACPI_TYPE_BUFFER 3u
#define ACPI_HANDLE(dev) ((dev)->acpi_handle)
struct acpi_buffer { size_t length; void *pointer; };
union acpi_object {
    u32 type;
    struct { u32 type; u64 value; } integer;
    struct { u32 type; u32 length; u8 *pointer; } buffer;
};
struct acpi_object_list { u32 count; union acpi_object *pointer; };
acpi_status acpi_evaluate_object(acpi_handle handle, const char *pathname,
                                 struct acpi_object_list *external_params,
                                 struct acpi_buffer *return_buffer);
#endif
""",
}

ROM_FW_HARNESS_C = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <linux/types.h>
#include <linux/mm.h>
#include <linux/slab.h>
#include <linux/dma-mapping.h>
#include <asm/pgtable.h>
#include <asm/set_memory.h>
#include "pci_adapter.h"

struct nv_rs_pci {
    struct device dev;
    int refcount;
    bool allow_get;
    bool removed;
    int dma_acquire_rc;
    int dma_acquires;
    int dma_releases;
};

static int mock_kzalloc_fail_at = 0;
static int mock_kzalloc_calls = 0;
static int mock_live_kzalloc = 0;

static bool mock_alloc_pages_fail = false;
static bool mock_page_address_null = false;
static int mock_live_pages = 0;

static int mock_set_uc_rc = 0;
static int mock_set_wb_rc = 0;
static int mock_set_uc_calls = 0;
static int mock_set_wb_calls = 0;

static bool mock_dma_map_error = false;
static dma_addr_t mock_dma_addr = 0x100000ULL;
static int mock_dma_map_calls = 0;
static int mock_dma_unmap_calls = 0;
static int mock_sync_cpu_calls = 0;
static int mock_sync_dev_calls = 0;
static int mock_wmb_calls = 0;

#define MAX_MOCK_PAGES 128
static struct page mock_page_slots[MAX_MOCK_PAGES];
static pte_t mock_ptes[MAX_MOCK_PAGES];
static unsigned int mock_pte_level = PG_LEVEL_4K;
static void *mock_backing_base = NULL;
static size_t mock_backing_pages = 0;
static bool mock_lookup_null = false;
static bool mock_corrupt_pfn = false;

bool nv_rs_pci_get(struct nv_rs_pci *pci)
{
    if (!pci || !pci->allow_get)
        return false;
    pci->refcount++;
    return true;
}

void nv_rs_pci_put(struct nv_rs_pci *pci)
{
    assert(pci && pci->refcount > 0);
    pci->refcount--;
}

struct device *nv_rs_pci_device(struct nv_rs_pci *pci)
{
    return pci ? &pci->dev : NULL;
}

bool nv_rs_pci_is_removed(struct nv_rs_pci *pci)
{
    return pci ? pci->removed : true;
}

int nv_rs_pci_dma_acquire(struct nv_rs_pci *pci, u32 bits)
{
    (void)bits;
    if (pci->dma_acquire_rc)
        return pci->dma_acquire_rc;
    pci->dma_acquires++;
    return 0;
}

void nv_rs_pci_dma_release(struct nv_rs_pci *pci)
{
    assert(pci->dma_acquires > pci->dma_releases);
    pci->dma_releases++;
}

void *kzalloc(size_t size, gfp_t flags)
{
    void *p;
    (void)flags;
    mock_kzalloc_calls++;
    if (mock_kzalloc_fail_at > 0 && mock_kzalloc_calls == mock_kzalloc_fail_at)
        return NULL;
    p = calloc(1, size ? size : 1);
    if (p)
        mock_live_kzalloc++;
    return p;
}

void kfree(const void *ptr)
{
    if (!ptr)
        return;
    assert(mock_live_kzalloc > 0);
    mock_live_kzalloc--;
    free((void *)ptr);
}

static pteval_t mock_extra_pte_bits = 0;

struct page *alloc_pages(gfp_t gfp, unsigned int order)
{
    size_t pages = 1UL << order;
    void *buf;
    (void)gfp;
    if (mock_alloc_pages_fail || pages > MAX_MOCK_PAGES)
        return NULL;
    buf = calloc(pages, PAGE_SIZE);
    if (!buf)
        return NULL;
    mock_backing_base = buf;
    mock_backing_pages = pages;
    for (size_t i = 0; i < pages; i++) {
        mock_page_slots[i].pfn = 0x1000UL + i;
        mock_page_slots[i].vaddr = (u8 *)buf + i * PAGE_SIZE;
        mock_page_slots[i].order = order;
        mock_ptes[i].pte = _PAGE_PRESENT | cachemode2protval(_PAGE_CACHE_MODE_WB) |
                           (mock_pte_level > PG_LEVEL_4K ? _PAGE_PSE : 0UL) |
                           mock_extra_pte_bits;
    }
    mock_live_pages++;
    return &mock_page_slots[0];
}

void __free_pages(struct page *page, unsigned int order)
{
    assert(page == &mock_page_slots[0]);
    assert(page->order == order);
    assert(mock_live_pages > 0);
    mock_live_pages--;
    free(mock_backing_base);
    mock_backing_base = NULL;
    mock_backing_pages = 0;
}

void *page_address(const struct page *page)
{
    if (mock_page_address_null || !page)
        return NULL;
    return page->vaddr;
}

unsigned long page_to_pfn(const struct page *page)
{
    return page->pfn;
}

struct page *virt_to_page(const void *addr)
{
    uintptr_t base = (uintptr_t)mock_backing_base;
    uintptr_t a = (uintptr_t)addr;
    assert(mock_backing_base && a >= base);
    size_t idx = (a - base) / PAGE_SIZE;
    assert(idx < mock_backing_pages);
    if (mock_corrupt_pfn && idx == 0)
        return &mock_page_slots[mock_backing_pages > 1 ? 1 : 0];
    return &mock_page_slots[idx];
}

int set_memory_uc(unsigned long addr, int numpages)
{
    pteval_t mask = (mock_pte_level > PG_LEVEL_4K)
        ? (_PAGE_PWT | _PAGE_PCD | _PAGE_PAT_LARGE)
        : _PAGE_CACHE_MASK;
    (void)addr;
    mock_set_uc_calls++;
    if (mock_set_uc_rc)
        return mock_set_uc_rc;
    for (int i = 0; i < numpages && (size_t)i < mock_backing_pages; i++) {
        mock_ptes[i].pte = (mock_ptes[i].pte & ~mask) | cachemode2protval(_PAGE_CACHE_MODE_UC_MINUS);
        if (mock_pte_level > PG_LEVEL_4K)
            mock_ptes[i].pte |= _PAGE_PSE;
    }
    return 0;
}

int set_memory_wb(unsigned long addr, int numpages)
{
    pteval_t mask = (mock_pte_level > PG_LEVEL_4K)
        ? (_PAGE_PWT | _PAGE_PCD | _PAGE_PAT_LARGE)
        : _PAGE_CACHE_MASK;
    (void)addr;
    mock_set_wb_calls++;
    if (mock_set_wb_rc)
        return mock_set_wb_rc;
    for (int i = 0; i < numpages && (size_t)i < mock_backing_pages; i++) {
        mock_ptes[i].pte = (mock_ptes[i].pte & ~mask) | cachemode2protval(_PAGE_CACHE_MODE_WB);
        if (mock_pte_level > PG_LEVEL_4K)
            mock_ptes[i].pte |= _PAGE_PSE;
    }
    return 0;
}

pte_t *lookup_address(unsigned long address, unsigned int *level)
{
    uintptr_t base = (uintptr_t)mock_backing_base;
    if (mock_lookup_null || !mock_backing_base || address < base)
        return NULL;
    size_t idx = (address - base) / PAGE_SIZE;
    if (idx >= mock_backing_pages)
        return NULL;
    *level = mock_pte_level;
    return &mock_ptes[idx];
}

dma_addr_t dma_map_page(struct device *dev, struct page *page, size_t offset,
                        size_t size, enum dma_data_direction dir)
{
    (void)dev; (void)page; (void)offset; (void)size;
    assert(dir == DMA_TO_DEVICE);
    mock_dma_map_calls++;
    return mock_dma_map_error ? ~0ULL : mock_dma_addr;
}

int dma_mapping_error(struct device *dev, dma_addr_t addr)
{
    (void)dev;
    return addr == ~0ULL;
}

void dma_unmap_page(struct device *dev, dma_addr_t addr, size_t size,
                    enum dma_data_direction dir)
{
    (void)dev; (void)addr; (void)size;
    assert(dir == DMA_TO_DEVICE);
    mock_dma_unmap_calls++;
}

void dma_sync_single_for_cpu(struct device *dev, dma_addr_t addr, size_t size,
                             enum dma_data_direction dir)
{
    (void)dev; (void)addr; (void)size;
    assert(dir == DMA_TO_DEVICE);
    mock_sync_cpu_calls++;
}

void dma_sync_single_for_device(struct device *dev, dma_addr_t addr, size_t size,
                                enum dma_data_direction dir)
{
    (void)dev; (void)addr; (void)size;
    assert(dir == DMA_TO_DEVICE);
    mock_sync_dev_calls++;
}

void dma_wmb(void)
{
    mock_wmb_calls++;
}

#include "rom_fw_adapter.c"

static void reset_env(struct nv_rs_pci *pci, u64 *mask)
{
    *mask = DMA_BIT_MASK(40);
    memset(pci, 0, sizeof(*pci));
    pci->dev.dma_mask = mask;
    pci->allow_get = true;

    mock_kzalloc_fail_at = 0;
    mock_kzalloc_calls = 0;
    mock_alloc_pages_fail = false;
    mock_page_address_null = false;
    mock_set_uc_rc = 0;
    mock_set_wb_rc = 0;
    mock_set_uc_calls = 0;
    mock_set_wb_calls = 0;
    mock_dma_map_error = false;
    mock_dma_addr = 0x100000ULL;
    mock_dma_map_calls = 0;
    mock_dma_unmap_calls = 0;
    mock_sync_cpu_calls = 0;
    mock_sync_dev_calls = 0;
    mock_wmb_calls = 0;
    mock_pte_level = PG_LEVEL_4K;
    mock_lookup_null = false;
    mock_corrupt_pfn = false;
}

static void test_create_validation_and_unwind(void)
{
    struct nv_rs_pci pci;
    u64 mask;
    struct nv_rs_rom_fw *ctx = NULL;

    reset_env(&pci, &mask);
    assert(nv_rs_rom_fw_create(&pci, 40, PAGE_SIZE, NULL) == -EINVAL);
    assert(nv_rs_rom_fw_create(&pci, 31, PAGE_SIZE, &ctx) == -EINVAL);
    assert(nv_rs_rom_fw_create(&pci, 65, PAGE_SIZE, &ctx) == -EINVAL);
    assert(nv_rs_rom_fw_create(&pci, 40, 2048, &ctx) == -EINVAL);
    assert(nv_rs_rom_fw_create(&pci, 40, 6000, &ctx) == -EINVAL);
    assert(nv_rs_rom_fw_create(&pci, 40, ROM_FW_MAX_BYTES * 2, &ctx) == -EINVAL);
    assert(nv_rs_rom_fw_create(NULL, 40, PAGE_SIZE, &ctx) == -ENODEV);

    pci.allow_get = false;
    assert(nv_rs_rom_fw_create(&pci, 40, PAGE_SIZE, &ctx) == -ENODEV);
    pci.allow_get = true;

    pci.dma_acquire_rc = -EPERM;
    assert(nv_rs_rom_fw_create(&pci, 40, PAGE_SIZE, &ctx) == -EPERM);
    assert(pci.refcount == 0);
    pci.dma_acquire_rc = 0;

    /* Requested bits wider than device dma_mask fails and releases DMA + PCI */
    assert(nv_rs_rom_fw_create(&pci, 48, PAGE_SIZE, &ctx) == -ENODEV);
    assert(pci.refcount == 0 && pci.dma_acquires == pci.dma_releases);

    /* kzalloc OOM unwinds cleanly */
    mock_kzalloc_fail_at = 1;
    assert(nv_rs_rom_fw_create(&pci, 40, PAGE_SIZE, &ctx) == -ENOMEM);
    assert(ctx == NULL && pci.refcount == 0 && pci.dma_acquires == pci.dma_releases);
    mock_kzalloc_fail_at = 0;

    assert(nv_rs_rom_fw_close(NULL) == -EINVAL);
    assert(nv_rs_rom_fw_create(&pci, 40, PAGE_SIZE, &ctx) == 0);
    assert(ctx != NULL && pci.refcount == 1);
    assert(nv_rs_rom_fw_close(ctx) == 0);
    assert(pci.refcount == 0 && pci.dma_acquires == pci.dma_releases && mock_live_kzalloc == 0);
}

static void test_full_uc_lifecycle_and_wb_retry(void)
{
    struct nv_rs_pci pci;
    u64 mask;
    struct nv_rs_rom_fw *ctx = NULL;
    struct nv_rs_rom_fw_spec spec = {
        .bytes = 6000,
        .alignment = 0,
        .address_space = 1,
        .cpu_cache = 1,
        .physically_contiguous = 1,
        .reserved = 0,
        .flags = 0,
    };
    struct nv_rs_rom_fw_info info;
    u64 tok = 0, cookie = 0;
    u8 payload[6000];

    reset_env(&pci, &mask);
    for (size_t i = 0; i < sizeof(payload); i++)
        payload[i] = (u8)(i * 7 + 3);

    assert(nv_rs_rom_fw_create(&pci, 40, 8192, &ctx) == 0);

    /* Reject bad specs */
    struct nv_rs_rom_fw_spec bad = spec;
    bad.address_space = 2;
    assert(nv_rs_rom_fw_desc_create(ctx, &bad, &tok) == -EOPNOTSUPP);
    bad = spec;
    bad.cpu_cache = 2;
    assert(nv_rs_rom_fw_desc_create(ctx, &bad, &tok) == -EOPNOTSUPP);
    bad = spec;
    bad.bytes = 0;
    assert(nv_rs_rom_fw_desc_create(ctx, &bad, &tok) == -EINVAL);

    assert(nv_rs_rom_fw_desc_create(ctx, &spec, &tok) == 0 && tok != 0);
    /* Second descriptor while one active -> -EBUSY, close -> -EBUSY */
    u64 tok2 = 0;
    assert(nv_rs_rom_fw_desc_create(ctx, &spec, &tok2) == -EBUSY);
    assert(nv_rs_rom_fw_close(ctx) == -EBUSY);

    assert(nv_rs_rom_fw_tag(ctx, tok, 0x524f4d31u) == 0);
    assert(nv_rs_rom_fw_tag(ctx, tok + 1, 1) == -EINVAL);

    /* Large-page PTE path on x86 still passes verify_pages */
    mock_pte_level = PG_LEVEL_2M;
    assert(nv_rs_rom_fw_allocate(ctx, tok) == 0);
    assert(mock_live_pages == 1);
    assert(mock_dma_map_calls == 1);
#ifdef CONFIG_X86
    assert(mock_set_uc_calls == 1);
#endif

    /* Info fails before copy */
    assert(nv_rs_rom_fw_info(ctx, tok, &info) == -EINVAL);

    /* Map -> copy -> unmap -> info */
    assert(nv_rs_rom_fw_map(ctx, tok, 0, spec.bytes, 1, 3, &cookie) == 0 && cookie != 0);
    assert(mock_sync_cpu_calls == 1);
    /* Cannot free while mapped */
    assert(nv_rs_rom_fw_free(ctx, tok) == -EBUSY);
    /* Wrong cookie rejected */
    assert(nv_rs_rom_fw_copy(ctx, tok, cookie + 1, payload, spec.bytes) == -EINVAL);
    assert(nv_rs_rom_fw_copy(ctx, tok, cookie, payload, spec.bytes) == 0);
    assert(memcmp(mock_backing_base, payload, spec.bytes) == 0);

    assert(nv_rs_rom_fw_unmap(ctx, tok, cookie + 1) == -EINVAL);
    assert(nv_rs_rom_fw_unmap(ctx, tok, cookie) == 0);
    assert(mock_sync_dev_calls == 1 && mock_wmb_calls == 1);

    memset(&info, 0, sizeof(info));
    assert(nv_rs_rom_fw_info(ctx, tok, &info) == 0);
    assert(info.bytes == spec.bytes);
    assert(info.allocated_bytes == 8192);
    assert(info.dma_address == mock_dma_addr);
    assert(info.cpu_cache == 1 && info.address_space == 1);
    assert(info.physically_contiguous == 1 && info.tag == 0x524f4d31u && info.copied == 1);

    /* WB restore failure retains pages and blocks destroy until retry succeeds */
#ifdef CONFIG_X86
    mock_set_wb_rc = -EIO;
    assert(nv_rs_rom_fw_free(ctx, tok) == -EIO);
    assert(mock_dma_unmap_calls == 1);
    assert(mock_live_pages == 1);
    assert(nv_rs_rom_fw_destroy(ctx, tok) == -EBUSY);

    mock_set_wb_rc = 0;
#endif
    assert(nv_rs_rom_fw_free(ctx, tok) == 0);
    assert(mock_live_pages == 0);
    assert(nv_rs_rom_fw_destroy(ctx, tok) == 0);
    assert(nv_rs_rom_fw_close(ctx) == 0);
    assert(pci.refcount == 0 && mock_live_kzalloc == 0);
}

static void test_allocate_error_paths(void)
{
    struct nv_rs_pci pci;
    u64 mask;
    struct nv_rs_rom_fw *ctx = NULL;
    struct nv_rs_rom_fw_spec spec = {
        .bytes = 4096,
        .address_space = 1,
        .cpu_cache = 0,
        .physically_contiguous = 1,
    };
    u64 tok = 0;

    reset_env(&pci, &mask);
    assert(nv_rs_rom_fw_create(&pci, 40, 8192, &ctx) == 0);
    assert(nv_rs_rom_fw_desc_create(ctx, &spec, &tok) == 0);

    /* page_address() == NULL frees immediately without WB restore */
    mock_page_address_null = true;
    assert(nv_rs_rom_fw_allocate(ctx, tok) == -ENOMEM);
    assert(mock_live_pages == 0 && mock_set_wb_calls == 0);
    mock_page_address_null = false;

    /* Unaligned DMA address -> -ERANGE, cleanup via free unmaps and releases pages */
    mock_dma_addr = 0x101000ULL; /* not 8192-aligned */
    assert(nv_rs_rom_fw_allocate(ctx, tok) == -ERANGE);
    assert(mock_dma_map_calls == 1 && mock_live_pages == 1);
    assert(nv_rs_rom_fw_free(ctx, tok) == 0);
    assert(mock_dma_unmap_calls == 1 && mock_live_pages == 0);

    /* Aligned DMA address above the 40-bit mask -> -ERANGE. */
    mock_dma_addr = 1ULL << 40;
    assert(nv_rs_rom_fw_allocate(ctx, tok) == -ERANGE);
    assert(mock_dma_map_calls == 2 && mock_live_pages == 1);
    assert(nv_rs_rom_fw_free(ctx, tok) == 0);
    assert(mock_dma_unmap_calls == 2 && mock_live_pages == 0);

    /* DMA mapping error -> -EIO */
    mock_dma_map_error = true;
    assert(nv_rs_rom_fw_allocate(ctx, tok) == -EIO);
    assert(mock_live_pages == 1);
    assert(nv_rs_rom_fw_free(ctx, tok) == 0);
    assert(mock_live_pages == 0);
    mock_dma_map_error = false;

#ifdef CONFIG_X86
    /* PTE lookup failure during verify_pages marks restore_wb=true */
    mock_dma_addr = 0x100000ULL;
    mock_lookup_null = true;
    assert(nv_rs_rom_fw_allocate(ctx, tok) == -EIO);
    mock_lookup_null = false;
    assert(nv_rs_rom_fw_free(ctx, tok) == 0);
    assert(mock_set_wb_calls >= 1 && mock_live_pages == 0);

    /* 2M large-page PTE with _PAGE_PAT_LARGE maps to 4K _PAGE_PAT and fails WB verify */
    mock_pte_level = PG_LEVEL_2M;
    mock_extra_pte_bits = _PAGE_PAT_LARGE;
    assert(nv_rs_rom_fw_allocate(ctx, tok) == -EIO);
    mock_extra_pte_bits = 0;
    assert(nv_rs_rom_fw_free(ctx, tok) == 0);
    assert(mock_live_pages == 0);
    mock_pte_level = PG_LEVEL_4K;
#endif

    assert(nv_rs_rom_fw_destroy(ctx, tok) == 0);
    assert(nv_rs_rom_fw_close(ctx) == 0);
    assert(pci.refcount == 0 && mock_live_kzalloc == 0);
}

int main(void)
{
    test_create_validation_and_unwind();
    test_full_uc_lifecycle_and_wb_retry();
    test_allocate_error_paths();
    printf("PASS rom_fw_adapter host unit tests\n");
    return 0;
}
"""

ROM_ACPI_HARNESS_C = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <linux/types.h>
#include <linux/acpi.h>
#include <linux/slab.h>
#include <linux/interrupt.h>
#include <linux/preempt.h>
#include "pci_adapter.h"

struct nv_rs_pci {
    struct device dev;
    int refcount;
    bool allow_get;
    bool removed;
    bool remove_during_acpi;
};

static bool mock_in_irq = false;
static bool mock_irqs_off = false;
static bool mock_in_atomic = false;
static int mock_live_allocs = 0;

static acpi_status mock_acpi_rc = AE_OK;
static u32 mock_obj_type = ACPI_TYPE_BUFFER;
static u32 mock_buf_len = 0;
static u8 mock_rom_data[64];
static bool mock_buf_ptr_null = false;
static bool mock_return_null_obj = false;
static u64 mock_last_offset = 0;
static u64 mock_last_bytes = 0;
static struct nv_rs_pci *mock_active_pci = NULL;

bool nv_rs_pci_get(struct nv_rs_pci *pci)
{
    if (!pci || !pci->allow_get)
        return false;
    pci->refcount++;
    return true;
}

void nv_rs_pci_put(struct nv_rs_pci *pci)
{
    assert(pci && pci->refcount > 0);
    pci->refcount--;
}

struct device *nv_rs_pci_device(struct nv_rs_pci *pci)
{
    return pci ? &pci->dev : NULL;
}

bool nv_rs_pci_is_removed(struct nv_rs_pci *pci)
{
    return pci ? pci->removed : true;
}

bool in_interrupt(void) { return mock_in_irq; }
bool irqs_disabled(void) { return mock_irqs_off; }
bool in_atomic(void) { return mock_in_atomic; }

void *kzalloc(size_t size, gfp_t flags)
{
    void *p;
    (void)flags;
    p = calloc(1, size ? size : 1);
    if (p)
        mock_live_allocs++;
    return p;
}

void kfree(const void *ptr)
{
    if (!ptr)
        return;
    assert(mock_live_allocs > 0);
    mock_live_allocs--;
    free((void *)ptr);
}

acpi_status acpi_evaluate_object(acpi_handle handle, const char *pathname,
                                 struct acpi_object_list *external_params,
                                 struct acpi_buffer *return_buffer)
{
    union acpi_object *obj;
    assert(handle != NULL);
    assert(strcmp(pathname, "_ROM") == 0);
    assert(external_params && external_params->count == 2);
    assert(external_params->pointer[0].type == ACPI_TYPE_INTEGER);
    assert(external_params->pointer[1].type == ACPI_TYPE_INTEGER);
    mock_last_offset = external_params->pointer[0].integer.value;
    mock_last_bytes = external_params->pointer[1].integer.value;

    if (mock_active_pci && mock_active_pci->remove_during_acpi)
        mock_active_pci->removed = true;

    if (mock_return_null_obj) {
        return_buffer->pointer = NULL;
        return mock_acpi_rc;
    }
    obj = kzalloc(sizeof(*obj), 0);
    assert(obj != NULL);
    obj->type = mock_obj_type;
    obj->buffer.length = mock_buf_len;
    obj->buffer.pointer = mock_buf_ptr_null ? NULL : mock_rom_data;
    return_buffer->pointer = obj;
    return mock_acpi_rc;
}

#include "rom_acpi_adapter.c"

int main(void)
{
    struct nv_rs_pci pci;
    u8 dst[32];
    u32 st = 0xdeadbeefu;

    memset(&pci, 0, sizeof(pci));
    pci.allow_get = true;
    pci.dev.acpi_handle = (void *)0x1234;
    mock_active_pci = &pci;

    /* Common validation regardless of CONFIG_ACPI */
    assert(nv_rs_rom_acpi_read(&pci, 0, 16, dst, NULL) == -EINVAL);
    assert(nv_rs_rom_acpi_read(&pci, 0, 16, NULL, &st) == 0 && st == 0x3du);
    assert(nv_rs_rom_acpi_read(&pci, 0, 4097, dst, &st) == 0 && st == 0x1fu);
    assert(nv_rs_rom_acpi_read(NULL, 0, 16, dst, &st) == -ENODEV);

    pci.allow_get = false;
    assert(nv_rs_rom_acpi_read(&pci, 0, 16, dst, &st) == -ENODEV);
    pci.allow_get = true;

    pci.removed = true;
    assert(nv_rs_rom_acpi_read(&pci, 0, 16, dst, &st) == -ENODEV);
    assert(pci.refcount == 0);
    pci.removed = false;

#ifdef CONFIG_ACPI
    /* Missing ACPI handle -> 0x1f */
    pci.dev.acpi_handle = NULL;
    assert(nv_rs_rom_acpi_read(&pci, 0, 16, dst, &st) == 0 && st == 0x1fu && pci.refcount == 0);
    pci.dev.acpi_handle = (void *)0x1234;

    /* Atomic/IRQ context -> 0x56 */
    mock_in_irq = true;
    assert(nv_rs_rom_acpi_read(&pci, 0, 16, dst, &st) == 0 && st == 0x56u && pci.refcount == 0);
    mock_in_irq = false;

    mock_irqs_off = true;
    assert(nv_rs_rom_acpi_read(&pci, 0, 16, dst, &st) == 0 && st == 0x56u && pci.refcount == 0);
    mock_irqs_off = false;

    mock_in_atomic = true;
    assert(nv_rs_rom_acpi_read(&pci, 0, 16, dst, &st) == 0 && st == 0x56u && pci.refcount == 0);
    mock_in_atomic = false;

    /* ACPI_FAILURE frees returned object and sets 0xffff */
    mock_acpi_rc = AE_ERROR;
    assert(nv_rs_rom_acpi_read(&pci, 0x100, 16, dst, &st) == 0 && st == 0xffffu);
    assert(mock_live_allocs == 0 && pci.refcount == 0);
    mock_acpi_rc = AE_OK;

    /* Wrong type / short buffer / NULL buffer pointer -> 0xffff without leak */
    mock_obj_type = ACPI_TYPE_INTEGER;
    mock_buf_len = 16;
    assert(nv_rs_rom_acpi_read(&pci, 0, 16, dst, &st) == 0 && st == 0xffffu && mock_live_allocs == 0);

    mock_obj_type = ACPI_TYPE_BUFFER;
    mock_buf_len = 8;
    assert(nv_rs_rom_acpi_read(&pci, 0, 16, dst, &st) == 0 && st == 0xffffu && mock_live_allocs == 0);

    mock_buf_len = 16;
    mock_buf_ptr_null = true;
    assert(nv_rs_rom_acpi_read(&pci, 0, 16, dst, &st) == 0 && st == 0xffffu && mock_live_allocs == 0);
    mock_buf_ptr_null = false;

    /* Removal racing during ACPI call returns -ENODEV and frees output */
    pci.remove_during_acpi = true;
    assert(nv_rs_rom_acpi_read(&pci, 0, 16, dst, &st) == -ENODEV);
    assert(mock_live_allocs == 0 && pci.refcount == 0);
    pci.remove_during_acpi = false;
    pci.removed = false;

    /* Valid read copies ROM bytes and passes exact offset/bytes */
    for (int i = 0; i < 32; i++)
        mock_rom_data[i] = (u8)(0xa0 + i);
    mock_buf_len = 32;
    memset(dst, 0, sizeof(dst));
    assert(nv_rs_rom_acpi_read(&pci, 0x200, 16, dst, &st) == 0 && st == 0);
    assert(mock_last_offset == 0x200 && mock_last_bytes == 16);
    assert(memcmp(dst, mock_rom_data, 16) == 0);
    assert(mock_live_allocs == 0 && pci.refcount == 0);

    /* Zero-byte read with NULL buffer pointer succeeds */
    mock_buf_len = 0;
    mock_buf_ptr_null = true;
    assert(nv_rs_rom_acpi_read(&pci, 0, 0, dst, &st) == 0 && st == 0);
    assert(mock_live_allocs == 0 && pci.refcount == 0);
#else
    /* Non-ACPI build returns 0 with nv_status = 0x56 and releases PCI ref */
    assert(nv_rs_rom_acpi_read(&pci, 0, 16, dst, &st) == 0 && st == 0x56u);
    assert(pci.refcount == 0);
#endif

    printf("PASS rom_acpi_adapter host unit tests\n");
    return 0;
}
"""


def _write_mock_headers(inc_root: Path) -> None:
    for rel, content in MOCK_HEADERS.items():
        path = inc_root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")


def _compile_and_run(
    case: unittest.TestCase,
    harness_src: str,
    extra_flags: list[str],
    expected_banner: str,
) -> None:
    with tempfile.TemporaryDirectory(prefix="nv-rs-rom-adapters-") as tmp:
        tmp_path = Path(tmp)
        inc_root = tmp_path / "include"
        _write_mock_headers(inc_root)
        harness = tmp_path / "harness.c"
        harness.write_text(harness_src, encoding="utf-8")
        binary = tmp_path / "test_bin"

        compile_res = subprocess.run(
            [
                "cc",
                "-std=gnu11",
                "-O2",
                "-UNDEBUG",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-Wmissing-prototypes",
                "-Wstrict-prototypes",
                f"-I{inc_root}",
                f"-I{KERNEL_NVIDIA}",
                *extra_flags,
                str(harness),
                "-o",
                str(binary),
            ],
            capture_output=True,
            text=True,
            check=False,
            timeout=60,
        )
        case.assertEqual(
            compile_res.returncode,
            0,
            f"compile failed ({extra_flags}):\nstdout:\n{compile_res.stdout}\nstderr:\n{compile_res.stderr}",
        )

        run_res = subprocess.run(
            [str(binary)],
            capture_output=True,
            text=True,
            check=False,
            timeout=30,
        )
        case.assertEqual(
            run_res.returncode,
            0,
            f"binary failed ({extra_flags}):\nstdout:\n{run_res.stdout}\nstderr:\n{run_res.stderr}",
        )
        case.assertIn(expected_banner, run_res.stdout)


class RomFwAndAcpiAdapterHostTests(unittest.TestCase):
    def test_rom_fw_adapter_x86_mode(self) -> None:
        _compile_and_run(
            self,
            ROM_FW_HARNESS_C,
            ["-DCONFIG_X86=1"],
            "PASS rom_fw_adapter host unit tests",
        )

    def test_rom_fw_adapter_non_x86_mode(self) -> None:
        _compile_and_run(
            self,
            ROM_FW_HARNESS_C,
            [],
            "PASS rom_fw_adapter host unit tests",
        )

    def test_rom_acpi_adapter_acpi_enabled(self) -> None:
        _compile_and_run(
            self,
            ROM_ACPI_HARNESS_C,
            ["-DCONFIG_ACPI=1"],
            "PASS rom_acpi_adapter host unit tests",
        )

    def test_rom_acpi_adapter_acpi_disabled(self) -> None:
        _compile_and_run(
            self,
            ROM_ACPI_HARNESS_C,
            [],
            "PASS rom_acpi_adapter host unit tests",
        )


if __name__ == "__main__":
    unittest.main()
