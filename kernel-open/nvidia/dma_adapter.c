// SPDX-License-Identifier: LicenseRef-MITNC-1.1
#ifdef NV_RS_DMA_HOST_FIXTURE
#include "dma_mock.h"
#else
#include <linux/atomic.h>
#include <linux/device.h>
#include <linux/dma-mapping.h>
#include <linux/errno.h>
#include <linux/kernel.h>
#include <linux/mm.h>
#ifdef CONFIG_X86
#include <asm/cacheflush.h>
#include <asm/processor.h>
#endif
#ifndef NV_RS_DMA_HOST_FIXTURE
#include <linux/module.h>
#endif
#include <linux/mutex.h>
#include <linux/overflow.h>
#include <linux/slab.h>
#include "pci_adapter.h"
#include "nv_rs_nongpl.h"
#endif
#include "dma_adapter.h"
#include "dma_context_storage.h"
#ifdef NV_RS_DMA_HOST_FIXTURE
#include "pci_dma_retention.c"
#endif
#define NV_RS_DMA_MAX_MASK_BITS 64
/*
 * GB20B needs one 133 MiB coherent allocation for the ZERO_FB GSP heap.
 * The TU10x firmware upload uses smaller requests. The
 * `kgspCreateRadix3` page tables are a separate 69,632-byte allocation for the
 * 580.178.04 TU10x container and the 30,469,792-byte `.fwimage` is requested page
 * by page, the 4 KiB addresses filling the level-2 PTEs, so the largest single
 * request on that path is one page. The cap is kept as a general upper sanity bound
 * for every caller of this adapter; the real limits remain the device DMA mask and
 * host fragmentation, which can still fail a request with -ENOMEM.
 */
#define NV_RS_DMA_MAX_BYTES (256UL * 1024 * 1024)
#ifndef NV_RS_DMA_MAX_ABANDONED
#define NV_RS_DMA_MAX_ABANDONED 160
#endif
static atomic64_t nv_rs_dma_next_token = ATOMIC64_INIT(1);
static DEFINE_MUTEX(nv_rs_retained_lock);
static struct nv_rs_retained *nv_rs_retained_list;

/* The module pin makes rmmod fail while the kept memory still exists, instead of
 * dropping it and resetting the accounting on the next load. */
void nv_rs_retain(struct nv_rs_retained *r, struct device *dev,
                  void (*free)(struct nv_rs_retained *))
{
    /* The module is unloading: the list goes with it, so nothing could ever free this set or drop its references. */
    if (!try_module_get(THIS_MODULE)) {
#ifndef NV_RS_DMA_HOST_FIXTURE
        dev_warn_ratelimited(dev,
                 "nvidia_rs: memory kept while the module unloads; it stays allocated until the next reboot\n");
#endif
        return;
    }
#ifdef NV_RS_DMA_HOST_FIXTURE
    r->dev = get_device(dev);
#else
    r->dev = nv_rs_dev_get(dev);
#endif
    r->free = free;
    mutex_lock(&nv_rs_retained_lock);
    r->next = nv_rs_retained_list;
    nv_rs_retained_list = r;
    mutex_unlock(&nv_rs_retained_lock);
}
bool nv_rs_has_retained(struct device *dev)
{
    struct nv_rs_retained *r;
    mutex_lock(&nv_rs_retained_lock);
    for (r = nv_rs_retained_list; r && r->dev != dev; r = r->next) {}
    mutex_unlock(&nv_rs_retained_lock);
    return r != NULL || nvdriver_pci_has_retained_claim(dev);
}
unsigned int nv_rs_free_retained(struct device *dev)
{
    struct nv_rs_retained **link = &nv_rs_retained_list, *r;
    unsigned int count = 0;
    mutex_lock(&nv_rs_retained_lock);
    while ((r = *link) != NULL) {
        if (r->dev != dev) { link = &r->next; continue; }
        *link = r->next;
        r->free(r);
#ifdef NV_RS_DMA_HOST_FIXTURE
        put_device(dev);
#else
        nv_rs_dev_put(dev);
#endif
        module_put(THIS_MODULE);
        ++count;
    }
    mutex_unlock(&nv_rs_retained_lock);
    count += nvdriver_pci_release_retained_after_flr(dev);
    return count;
}
static u64 allocate_token(void)
{
    s64 old = atomic64_read(&nv_rs_dma_next_token);
    for (;;) {
        s64 previous;
        if (old <= 0 || old == S64_MAX) return 0;
        previous = atomic64_cmpxchg(&nv_rs_dma_next_token, old, old + 1);
        if (previous == old) return (u64)old;
        old = previous;
    }
}
/*
 * A context is owned either through a PCI lease (ctx->pci != NULL: DMA user
 * count plus PCI reference) or, for platform GPUs such as Tegra194 GV11B,
 * through a plain struct device reference (ctx->pci == NULL).
 */
static void context_release_owner(struct device *dev, struct nv_rs_pci *pci)
{
    if (pci) {
        nv_rs_pci_dma_release(pci);
        nv_rs_pci_put(pci);
    } else {
#ifdef NV_RS_DMA_HOST_FIXTURE
        put_device(dev);
#else
        nv_rs_dev_put(dev);
#endif
    }
}
static bool context_removed(const struct nv_rs_dma_context *ctx)
{
    return ctx->pci_abandoned || (ctx->pci && nv_rs_pci_is_removed(ctx->pci));
}
/* Consumes the owner reference on failure. */
static int context_init(struct device *dev, struct nv_rs_pci *pci, unsigned int bits,
                        struct nv_rs_dma_context **result)
{
    struct nv_rs_dma_context *ctx;
    u64 mask;
    int error;
    if (!dev || bits == 0 || bits > NV_RS_DMA_MAX_MASK_BITS || !dev->dma_mask) {
        error = -EINVAL;
        goto fail;
    }
    if (pci && nv_rs_pci_is_removed(pci)) {
        error = -ENODEV;
        goto fail;
    }
    mask = DMA_BIT_MASK(bits);
    if (mask > *dev->dma_mask || mask > dev->coherent_dma_mask) {
        error = -ERANGE;
        goto fail;
    }
    ctx = kzalloc(sizeof(*ctx), GFP_KERNEL);
    if (!ctx) {
        error = -ENOMEM;
        goto fail;
    }
    if (pci && !nvdriver_pci_dma_reserve_slot()) {
        kfree(ctx);
        error = -EBUSY;
        goto fail;
    }
    ctx->retention_slot = pci != NULL;
    ctx->device = dev;
    ctx->pci = pci;
    mutex_init(&ctx->lock);
    ctx->mask = mask;
    *result = ctx;
    return 0;
fail:
    context_release_owner(dev, pci);
    return error;
}
static void context_destroy(struct nv_rs_dma_context *ctx)
{
    context_release_owner(ctx->device, ctx->pci);
    nv_rs_dma_free_context(ctx);
}
int nv_rs_dma_context_create(struct nv_rs_pci *pci, unsigned int bits,
                            struct nv_rs_dma_context **result)
{
    int error;
    BUILD_BUG_ON(sizeof(struct nv_rs_dma_backing) != 40);
    BUILD_BUG_ON(sizeof(struct nv_rs_dma_mapping) != 24);
    if (!result) return -EINVAL;
    *result = NULL;
    if (!pci || !nv_rs_pci_get(pci)) return -ENODEV;
    error = nv_rs_pci_dma_acquire(pci, bits);
    if (error) { nv_rs_pci_put(pci); return error; }
    return context_init(nv_rs_pci_device(pci), pci, bits, result);
}
int nv_rs_dma_context_create_dev(struct device *dev, unsigned int bits,
                                 struct nv_rs_dma_context **result)
{
    if (!result) return -EINVAL;
    *result = NULL;
    if (!dev) return -ENODEV;
#ifdef NV_RS_DMA_HOST_FIXTURE
    return context_init(get_device(dev), NULL, bits, result);
#else
    return context_init(nv_rs_dev_get(dev), NULL, bits, result);
#endif
}
int nv_rs_dma_context_close(struct nv_rs_dma_context *ctx)
{
    unsigned int i;
    if (!ctx) return -EINVAL;
    mutex_lock(&ctx->lock);
    /* Only nv_rs_free_retained() ends a retired context: it is on its list. */
    if (ctx->pci_abandoned) { mutex_unlock(&ctx->lock); return -ENODEV; }
    for (i = 0; i < NV_RS_DMA_SLOTS; ++i)
        if (ctx->slots[i].cpu) { mutex_unlock(&ctx->lock); return -EBUSY; }
    mutex_unlock(&ctx->lock);
    context_destroy(ctx);
    return 0;
}
int nv_rs_dma_context_force_close(struct nv_rs_dma_context *ctx, unsigned int *freed)
{
    unsigned int count;
    if (!ctx) return -EINVAL;
    mutex_lock(&ctx->lock);
    if (ctx->pci_abandoned) {
        mutex_unlock(&ctx->lock);
        return -ENODEV;
    }
    count = nv_rs_dma_release_context_allocations(ctx);
    mutex_unlock(&ctx->lock);
    if (freed) *freed = count;
    context_destroy(ctx);
    return 0;
}
unsigned int nv_rs_dma_context_live(struct nv_rs_dma_context *ctx)
{
    unsigned int i, count = 0;
    if (!ctx) return 0;
    mutex_lock(&ctx->lock);
    for (i = 0; i < NV_RS_DMA_SLOTS; ++i)
        if (ctx->slots[i].cpu) ++count;
    mutex_unlock(&ctx->lock);
    return count;
}
void nv_rs_dma_context_leaked(struct nv_rs_dma_context *ctx)
{
    bool abandoned;
    if (!ctx) return;
    mutex_lock(&ctx->lock);
    abandoned = ctx->pci_abandoned;
    mutex_unlock(&ctx->lock);
    if (abandoned) return;
    dev_warn(ctx->device,
             "nvidia_rs: a DMA context was dropped open with %u allocations; its memory and its device reference are kept\n",
             nv_rs_dma_context_live(ctx));
}
bool nv_rs_dma_retention_available(void)
{
    return nvdriver_pci_dma_reserved_count() < NV_RS_DMA_MAX_ABANDONED;
}
unsigned int nv_rs_dma_retained_count(void)
{
    return nvdriver_pci_dma_reserved_count();
}
int nv_rs_dma_context_abandon_pci(struct nv_rs_dma_context *ctx)
{
    struct nv_rs_pci *pci;
    unsigned int i, live = 0;
    int quiesce_err;
    if (!ctx) return -EINVAL;
    mutex_lock(&ctx->lock);
    for (i = 0; i < NV_RS_DMA_SLOTS; ++i)
        if (ctx->slots[i].cpu) ++live;
    pci = ctx->pci;
    if (!pci) {
        mutex_unlock(&ctx->lock);
        return 0;
    }
    /* An active lease still needs a verified drain. A removed lease can hand
     * off the context while keeping both the BAR claim and backing reserved. */
    quiesce_err = nv_rs_pci_quiesce_retained_dma(pci);
    if (quiesce_err && !nv_rs_pci_is_removed(pci)) {
        mutex_unlock(&ctx->lock);
        dev_warn_ratelimited(ctx->device,
                 "nvidia_rs: quarantined DMA context retaining %u allocations; PCIe DMA quiesce failed, keeping PCI lease\n",
                 live);
        return quiesce_err;
    }
    ctx->pci = NULL;
    ctx->pci_abandoned = true;
    mutex_unlock(&ctx->lock);
    dev_warn(ctx->device,
             "nvidia_rs: quarantined DMA context retaining %u allocations; backing held until removal and drain\n",
             live);
    nv_rs_pci_abandon_dma_context(pci, ctx, &ctx->next_abandoned);
    nv_rs_pci_put(pci);
    return 0;
}
static struct nv_rs_dma_slot *lookup(struct nv_rs_dma_context *ctx,
                                     const struct nv_rs_dma_backing *backing)
{
    unsigned int i;
    if (!backing || backing->token == 0 || backing->reserved != 0 || backing->coherent != 1)
        return NULL;
    for (i = 0; i < NV_RS_DMA_SLOTS; ++i) {
        struct nv_rs_dma_slot *s = &ctx->slots[i];
        if (s->cpu && s->token == backing->token &&
            backing->cpu_token == s->token && s->bytes == backing->bytes &&
            s->alignment == backing->alignment)
            return s;
    }
    return NULL;
}
static bool mapping_matches(const struct nv_rs_dma_slot *s,
                             const struct nv_rs_dma_mapping *mapping)
{
    return mapping && mapping->token == s->token && mapping->address == s->dma &&
           mapping->bytes == s->bytes;
}
/*
 * A failed register read returns 0xbadXXXXX (flcnretval.h: FLCN_BAR0_PRIV_PRI_ERROR_CODE 0xbad00000 with mask
 * 0xfff00000, which includes FLCN_CSB_PRIV_PRI_ERROR_CODE 0xbadf0000 with mask 0xffff0000). GPU firmware that reads
 * a buffer address from a register, such as the LibOS arguments in the GSP falcon's MAILBOX0, can take such an
 * address for that error. Only the low 32 bits are compared: the 32-bit DMA lease that a PCI GPU's probe takes and
 * keeps (kernel/gpu.rs, acquire) refuses wider coherent masks, so the high half is 0 and an address shifted right by 8 stays below
 * the pattern.
 */
#define NV_RS_PRI_ERROR_MASK 0xfff00000U
#define NV_RS_PRI_ERROR_CODE 0xbad00000U
/* A buffer kept aside; stored in its own first bytes. */
struct nv_rs_dma_held {
    struct nv_rs_dma_held *next;
    dma_addr_t dma;
};
/*
 * dma_alloc_coherent() without such an address (stock divergence SD-55). A refused buffer is held while the next one
 * is allocated, because the allocator would hand out the same address again, and freed before this returns. The
 * window holds at most `left` buffers of this size, so with a 32-bit mask only a lack of memory ends in NULL.
 */
static void *dma_alloc_outside_pri_error(struct device *dev, size_t bytes, dma_addr_t *dma)
{
    unsigned int left = (~NV_RS_PRI_ERROR_MASK + (unsigned long)bytes) / bytes, refused = 0;
    struct nv_rs_dma_held *held = NULL, *next;
    void *cpu;
    while ((cpu = dma_alloc_coherent(dev, bytes, dma, GFP_KERNEL)) != NULL &&
           ((u32)*dma & NV_RS_PRI_ERROR_MASK) == NV_RS_PRI_ERROR_CODE) {
        next = held;
        held = cpu;
        held->next = next;
        held->dma = *dma;
        if (refused++ == left) {
            dev_err(dev, "nvidia_rs: no DMA buffer of %zu bytes outside 0xbadXXXXX after %u tries (looks like a failed register read to GPU firmware)\n",
                    bytes, refused);
            cpu = NULL;
            break;
        }
    }
    if (refused && cpu)
        dev_info_ratelimited(dev, "nvidia_rs: %u DMA buffers at 0xbadXXXXX skipped (looks like a failed register read to GPU firmware)\n",
                 refused);
    for (; held; held = next) {
        next = held->next;
        dma_free_coherent(dev, bytes, held, held->dma);
    }
    return cpu;
}
int nv_rs_dma_allocate(struct nv_rs_dma_context *ctx, u64 bytes, u64 alignment,
                       struct nv_rs_dma_backing *result)
{
    unsigned int i;
    size_t allocated;
    u64 last, token;
    struct nv_rs_dma_slot *s;
    if (!ctx || !result || bytes == 0 || bytes > NV_RS_DMA_MAX_BYTES ||
        alignment < PAGE_SIZE || alignment > NV_RS_DMA_MAX_BYTES ||
        !is_power_of_2(alignment)) return -EINVAL;
    allocated = max_t(size_t, (size_t)bytes, (size_t)alignment);
    mutex_lock(&ctx->lock);
    if (context_removed(ctx)) { mutex_unlock(&ctx->lock); return -ENODEV; }
    token = allocate_token();
    if (!token) { mutex_unlock(&ctx->lock); return -ENOSPC; }
    for (i = 0; i < NV_RS_DMA_SLOTS && ctx->slots[i].cpu; ++i) {}
    if (i == NV_RS_DMA_SLOTS) { mutex_unlock(&ctx->lock); return -ENOSPC; }
    s = &ctx->slots[i];
    s->cpu = dma_alloc_outside_pri_error(ctx->device, allocated, &s->dma);
    if (!s->cpu) { mutex_unlock(&ctx->lock); return -ENOMEM; }
    if (context_removed(ctx)) {
        dma_free_coherent(ctx->device, allocated, s->cpu, s->dma);
        memset(s, 0, sizeof(*s)); mutex_unlock(&ctx->lock); return -ENODEV;
    }
    if (((u64)s->dma & (alignment - 1)) ||
        check_add_overflow((u64)s->dma, bytes - 1, &last) || last > ctx->mask) {
        dma_free_coherent(ctx->device, allocated, s->cpu, s->dma);
        memset(s, 0, sizeof(*s)); mutex_unlock(&ctx->lock); return -ERANGE;
    }
    s->token = token;
    s->bytes = bytes; s->alignment = alignment; s->allocated = allocated; s->mapped = false;
    /* Memory may contain data from earlier allocations; initialize before any
     * caller can publish mappings or DMA descriptors referencing this backing. */
    memset(s->cpu, 0, allocated);
    *result = (struct nv_rs_dma_backing){ .token = s->token, .cpu_token = s->token,
              .bytes = bytes, .alignment = alignment, .coherent = 1 };
    mutex_unlock(&ctx->lock); return 0;
}
int nv_rs_dma_map(struct nv_rs_dma_context *ctx, const struct nv_rs_dma_backing *b,
                  struct nv_rs_dma_mapping *result)
{
    struct nv_rs_dma_slot *s;
    if (!ctx || !result) return -EINVAL;
    mutex_lock(&ctx->lock);
    if (context_removed(ctx)) { mutex_unlock(&ctx->lock); return -ENODEV; }
    s = lookup(ctx, b);
    if (!s || s->mapped) { mutex_unlock(&ctx->lock); return s ? -EBUSY : -EINVAL; }
    /* dma_alloc_coherent already established the actual mapping. */
    dma_wmb(); /* Publish initialized coherent backing before handing out DMA identity. */
    s->mapped = true;
    *result = (struct nv_rs_dma_mapping){.token = s->token, .address = s->dma, .bytes = s->bytes};
    mutex_unlock(&ctx->lock); return 0;
}
#if defined(CONFIG_X86) || defined(NV_RS_DMA_HOST_FIXTURE)
#ifdef NV_RS_DMA_HOST_FIXTURE
#define nv_rs_dma_flush_mb() atomic_thread_fence(memory_order_seq_cst)
#else
#define nv_rs_dma_flush_mb() mb()
#endif
/*
 * dma_alloc_coherent() returns write-back cacheable memory on x86, where
 * the DMA layer treats the CPU and device views as coherent and its sync
 * operations are no-ops. Devices that issue PCIe No-Snoop DMA transactions
 * (e.g. GV100 ACR unload and Pascal PMU Devinit FBIF slots programmed as
 * NONCOHERENT_SYSMEM, #558) bypass CPU caches in both directions: No-Snoop
 * reads miss dirty CPU lines, and No-Snoop writes update DRAM without
 * invalidating clean or prefetched CPU cache lines. Flush and invalidate the
 * synced range with CLFLUSHOPT across both sync_device and sync_cpu.
 */
static void nv_rs_dma_flush_cache_range(const void *cpu, u64 offset, u64 bytes)
{
    unsigned long line = boot_cpu_data.x86_clflush_size ?
                         boot_cpu_data.x86_clflush_size : 64;
    unsigned long start = (unsigned long)cpu + (unsigned long)offset;
    unsigned long end = start + (unsigned long)bytes;
    unsigned long p;

    if (!cpu || !bytes)
        return;
    /* CLFLUSHOPT is weakly ordered with prior accesses; order them before
     * the flush/invalidate loop, matching clflush_cache_range(). */
    nv_rs_dma_flush_mb();
    for (p = start & ~(line - 1); p < end; p += line)
        clflushopt((void *)p);
    /* Keep the flush/invalidate ahead of subsequent doorbells or CPU reads. */
    nv_rs_dma_flush_mb();
}
#else
static void nv_rs_dma_flush_cache_range(const void *cpu, u64 offset, u64 bytes)
{
    (void)cpu;
    (void)offset;
    (void)bytes;
}
#endif

static int sync_range(struct nv_rs_dma_context *ctx, const struct nv_rs_dma_backing *b,
                      const struct nv_rs_dma_mapping *mapping, u64 offset, u64 bytes,
                      bool for_device)
{
    struct nv_rs_dma_slot *s;
    u64 end;
    if (!ctx || bytes == 0 || check_add_overflow(offset, bytes, &end)) return -EINVAL;
    mutex_lock(&ctx->lock); s = lookup(ctx, b);
    if (!s || !s->mapped || !mapping_matches(s, mapping) || end > s->bytes) {
        mutex_unlock(&ctx->lock); return -EINVAL;
    }
    /* Coherent memory needs no streaming DMA sync, but ordering remains explicit.
     * Neither barrier waits for GPU work; caller must retain in-flight pins.
     * On x86 the coherent allocation is write-back cacheable, so both for-device
     * and for-CPU syncs flush/invalidate the range for No-Snoop DMA (#558). */
    if (for_device) {
        nv_rs_dma_flush_cache_range(s->cpu, offset, bytes);
        dma_wmb();
    } else {
        dma_rmb();
        nv_rs_dma_flush_cache_range(s->cpu, offset, bytes);
    }
    mutex_unlock(&ctx->lock); return 0;
}
int nv_rs_dma_sync_device(struct nv_rs_dma_context *c, const struct nv_rs_dma_backing *b,
                          const struct nv_rs_dma_mapping *m, u64 o, u64 n)
{ return sync_range(c, b, m, o, n, true); }
int nv_rs_dma_sync_cpu(struct nv_rs_dma_context *c, const struct nv_rs_dma_backing *b,
                       const struct nv_rs_dma_mapping *m, u64 o, u64 n)
{ return sync_range(c, b, m, o, n, false); }
int nv_rs_dma_unmap(struct nv_rs_dma_context *ctx, const struct nv_rs_dma_backing *b,
                    const struct nv_rs_dma_mapping *mapping)
{
    struct nv_rs_dma_slot *s;
    if (!ctx) return -EINVAL;
    mutex_lock(&ctx->lock);
    if (ctx->pci_abandoned) { mutex_unlock(&ctx->lock); return -ENODEV; }
    s = lookup(ctx, b);
    if (!s || !s->mapped || !mapping_matches(s, mapping)) {
        mutex_unlock(&ctx->lock); return -EINVAL;
    }
    /* Logical unmap only: coherent mapping exists until release. No GPU or IOMMU
     * quiescence is implied. The owner must remove GPU PTEs and drain work first. */
    s->mapped = false;
    mutex_unlock(&ctx->lock); return 0;
}
int nv_rs_dma_release(struct nv_rs_dma_context *ctx, const struct nv_rs_dma_backing *b)
{
    struct nv_rs_dma_slot *s;
    if (!ctx) return -EINVAL;
    mutex_lock(&ctx->lock);
    if (ctx->pci_abandoned) { mutex_unlock(&ctx->lock); return -ENODEV; }
    s = lookup(ctx, b);
    if (!s || s->mapped) { mutex_unlock(&ctx->lock); return s ? -EBUSY : -EINVAL; }
    dma_free_coherent(ctx->device, s->allocated, s->cpu, s->dma);
    memset(s, 0, sizeof(*s)); mutex_unlock(&ctx->lock); return 0;
}

int nv_rs_dma_read(struct nv_rs_dma_context *ctx, const struct nv_rs_dma_backing *b,
                    u64 offset, void *destination, u64 bytes)
{
    struct nv_rs_dma_slot *s;
    u64 end;
    if (!ctx || (!destination && bytes) || check_add_overflow(offset, bytes, &end))
        return -EINVAL;
    mutex_lock(&ctx->lock); s = lookup(ctx, b);
    if (!s || end > s->bytes) { mutex_unlock(&ctx->lock); return -EINVAL; }
    if (bytes) {
        /* Coherent DMA allocations are already mapped non-cacheable/coherent on
         * non-coherent ARM64; only memory barriers are valid (never dma_sync_single_*). */
        dma_rmb();
        memcpy(destination, (char *)s->cpu + offset, (size_t)bytes);
    }
    mutex_unlock(&ctx->lock); return 0;
}
int nv_rs_dma_write(struct nv_rs_dma_context *ctx, const struct nv_rs_dma_backing *b,
                     u64 offset, const void *source, u64 bytes)
{
    struct nv_rs_dma_slot *s;
    u64 end;
    if (!ctx || (!source && bytes) || check_add_overflow(offset, bytes, &end))
        return -EINVAL;
    mutex_lock(&ctx->lock); s = lookup(ctx, b);
    if (!s || end > s->bytes) { mutex_unlock(&ctx->lock); return -EINVAL; }
    if (bytes) {
        memcpy((char *)s->cpu + offset, source, (size_t)bytes);
        dma_wmb();
    }
    mutex_unlock(&ctx->lock); return 0;
}

/* No implicit DMA ordering here: the owner must order valid/payload/GET using
 * sync_cpu/sync_device at the protocol boundaries, not before header reads. */
static int shared_word(struct nv_rs_dma_context *ctx, const struct nv_rs_dma_backing *b,
                       const struct nv_rs_dma_mapping *mapping, u64 offset,
                       u32 *value, bool write)
{
    struct nv_rs_dma_slot *s;
    u64 end;
    if (!ctx || !value || (offset & 3) || check_add_overflow(offset, 4ULL, &end))
        return -EINVAL;
    mutex_lock(&ctx->lock);
    if (context_removed(ctx)) { mutex_unlock(&ctx->lock); return -ENODEV; }
    s = lookup(ctx, b);
    if (!s || !s->mapped || !mapping_matches(s, mapping) || end > s->bytes) {
        mutex_unlock(&ctx->lock); return -EINVAL;
    }
    if (write) WRITE_ONCE(*(u32 *)((char *)s->cpu + offset), *value);
    else *value = READ_ONCE(*(u32 *)((char *)s->cpu + offset));
    mutex_unlock(&ctx->lock); return 0;
}
int nv_rs_dma_read_word(struct nv_rs_dma_context *ctx, const struct nv_rs_dma_backing *b,
                        const struct nv_rs_dma_mapping *m, u64 offset, u32 *value)
{ return shared_word(ctx, b, m, offset, value, false); }
int nv_rs_dma_write_word(struct nv_rs_dma_context *ctx, const struct nv_rs_dma_backing *b,
                         const struct nv_rs_dma_mapping *m, u64 offset, u32 value)
{ return shared_word(ctx, b, m, offset, &value, true); }

int nv_rs_dma_cpu_ptr(struct nv_rs_dma_context *ctx, const struct nv_rs_dma_backing *b,
                      const struct nv_rs_dma_mapping *m, void **cpu_out, u64 *bytes_out)
{
    struct nv_rs_dma_slot *s;
    if (!ctx || !cpu_out || !bytes_out)
        return -EINVAL;
    *cpu_out = NULL;
    *bytes_out = 0;
    mutex_lock(&ctx->lock);
    if (context_removed(ctx)) {
        mutex_unlock(&ctx->lock);
        return -ENODEV;
    }
    s = lookup(ctx, b);
    if (!s || !s->mapped || !mapping_matches(s, m)) {
        mutex_unlock(&ctx->lock);
        return -EINVAL;
    }
    *cpu_out = s->cpu;
    *bytes_out = s->bytes;
    mutex_unlock(&ctx->lock);
    return 0;
}

int nv_rs_dma_flush_sysmem(struct nv_rs_dma_context *ctx, const struct nv_rs_dma_backing *b)
{
    struct nv_rs_dma_slot *s;
    if (!ctx) return -EINVAL;
    mutex_lock(&ctx->lock); s = lookup(ctx, b);
    if (!s || !s->mapped) { mutex_unlock(&ctx->lock); return -EINVAL; }
    /* Exact580 SYSTEM_MEMORY kbusFlushSingle path: full CPU fence. Coherent DMA
     * allocations are already non-cacheable/coherent on ARM64. */
    mb();
    mutex_unlock(&ctx->lock); return 0;
}
