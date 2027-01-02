// SPDX-License-Identifier: LicenseRef-MITNC-1.1
/*
 * Native Linux dma-buf + P2PDMA export over GPU BAR1/VRAM bus addresses.
 *
 * Linux's dma-buf subsystem exports dma_buf_* as EXPORT_SYMBOL_GPL, so the
 * stock divergence SD-5225: Linux dma-buf backend is gated behind NV_RS_GPL_DMABUF. The GPUDirect RDMA
 * P2P page-table helpers (nv_rs_p2p_*) at the bottom of this file are pure
 * non-GPL and always enabled.
 */
#include <linux/err.h>
#include <linux/mm.h>
#include <linux/module.h>
#include <linux/pci.h>
#include <linux/slab.h>
#include "dmabuf_p2p.h"
#include "pci_adapter.h"
#include "rmapi_node.h"

#ifdef NV_RS_GPL_DMABUF
#include <linux/atomic.h>
#include <linux/completion.h>
#include <linux/dma-buf.h>
#include <linux/dma-mapping.h>
#include <linux/dma-resv.h>
#include <linux/err.h>
#include <linux/file.h>
#include <linux/fs.h>
#include <linux/kref.h>
#include <linux/list.h>
#include <linux/mm.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/pci-p2pdma.h>
#include <linux/pci.h>
#include <linux/pci-p2pdma.h>
#include <linux/pm_runtime.h>
#include <linux/scatterlist.h>
#include <linux/sched.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/version.h>
#include <linux/vmalloc.h>
#include <linux/wait.h>
#include <linux/workqueue.h>
#include <linux/workqueue.h>
#include "dmabuf_p2p.h"
#include "pci_adapter.h"
#include "rmapi_node.h"

#if defined(NV_RS_HAVE_MODULE_IMPORT_NS_STR) || LINUX_VERSION_CODE >= KERNEL_VERSION(6, 13, 0)
MODULE_IMPORT_NS("DMA_BUF");
#elif LINUX_VERSION_CODE >= KERNEL_VERSION(5, 16, 0) || defined(RHEL_RELEASE_CODE)
MODULE_IMPORT_NS(DMA_BUF);
#endif

/* Keep each sg_dma_len well under U32_MAX and strictly PAGE_SIZE-aligned. */
#define NV_RS_DMABUF_MAX_SEG_SIZE (1ULL << 30)

struct nv_rs_dmabuf_aer_zap_work;
struct nv_rs_dmabuf_inv_work;

struct nv_rs_dmabuf_priv {
    struct list_head list;
    struct mutex lock;
    struct dma_buf *dmabuf;
    struct pci_dev *pdev;
    bool pm_held;
    u64 owner;
    u32 h_client;
    u32 gpu_id;
    u32 total_objects;
    u32 filled_objects;
    u64 total_size;
    u64 filled_size;
    bool allow_mmap;
    bool revoked;
    bool peer_suspended;
    bool suspended;
    bool peer_mapped;
    bool external;
    /* Optional f_mapping byte range for GEM exports sharing dev->anon_inode->i_mapping. */
    loff_t mmap_offset;
    loff_t mmap_size;
    /* live importer mappings (map_dma_buf not yet unmapped); a revoke waits for 0 */
    u32 mapped;
    wait_queue_head_t unmap_wq;
    /* the BAR1 pieces, in dma-buf offset order (an object may have several) */
    struct nv_rs_dmabuf_extent *extents;
    u32 num_extents;
    u32 cap_extents;
    /* one pin per filled object (NULL for the raw BAR1 export); dropped on release, or by
     * a revoke (pins_dropped) */
    struct nv_rs_dmabuf_pin *pins;
    u32 cap_pins;
    bool pins_dropped;
    /* true when at least one pin holds or will need a dynamic BAR1 translation (revoked on runtime stop) */
    bool has_dyn_bar1;
    /* true when at least one pin uses the pre-GSP runtime BAR1 identity window, which is
     * cleared on runtime stop (revoked together with dynamic BAR1 pins) */
    bool has_runtime_bar1;
    /* hybrid export: extents are VRAM offsets until the first map/mmap places them in BAR1 */
    bool bar1_deferred;
    /* BAR1 bus addresses while a deferred export is held; NULL otherwise */
    struct nv_rs_dmabuf_extent *placed;
    u32 num_placed;
    u32 bar1_holds;
    u64 bar1_cookie;
    /* the revoke has invalidated the importers (used by the revoker only) */
    bool revoke_invalidated;
    /* monotonic export id assigned at list insertion so queued AER work skips post-rebind exports */
    u64 export_seq;
    /* set once CPU mappings have been zapped for AER disconnect */
    bool aer_zap_done;
    /* Active deferred CPU zap / importer invalidation (under nv_rs_dmabuf_block_lock). */
    struct nv_rs_dmabuf_aer_zap_work *pending_zap;
    struct nv_rs_dmabuf_inv_work *pending_inv;
    /* Intrusive zero-allocation deferred dma_buf_put queue (under nv_rs_dmabuf_put_lock). */
    struct list_head put_link;
    unsigned int deferred_puts;
    bool put_queued;
};

static DEFINE_MUTEX(nv_rs_dmabuf_revoke_lock);
static DEFINE_MUTEX(nv_rs_dmabuf_list_lock);
static LIST_HEAD(nv_rs_dmabuf_list);
/* struct nv_rs_dmabuf_removal entries, under nv_rs_dmabuf_list_lock */
static LIST_HEAD(nv_rs_dmabuf_removals);
static atomic_t nv_rs_dmabuf_live_count = ATOMIC_INIT(0);
bool nv_rs_dmabuf_any_live(void)
{
    return atomic_read(&nv_rs_dmabuf_live_count) != 0;
}
static const struct nv_rs_dmabuf_extent *nv_rs_dmabuf_map_extents(const struct nv_rs_dmabuf_priv *priv,
                                                                  u32 *num);
static int nv_rs_dmabuf_bar1_get_locked(struct nv_rs_dmabuf_priv *priv);
static void nv_rs_dmabuf_bar1_put_locked(struct nv_rs_dmabuf_priv *priv);
static void nv_rs_dmabuf_bar1_release_locked(struct nv_rs_dmabuf_priv *priv);
extern void nv_rs_rmapi_node_lock(void);
extern void nv_rs_rmapi_node_unlock(void);
extern u32 nv_rs_rmapi_dmabuf_bar1_map(u32 gpu_id, const struct nv_rs_dmabuf_range *vram, u32 n,
                                       struct nv_rs_dmabuf_range *out, u32 max_ranges,
                                       u64 *cookie_out, u32 *num_out);
extern void nv_rs_rmapi_dmabuf_bar1_unmap(u32 gpu_id, u64 cookie);
/* Monotonic export sequence assigned under nv_rs_dmabuf_list_lock at registration. */
static atomic64_t nv_rs_dmabuf_export_seq = ATOMIC64_INIT(0);
/* Bumped, under nv_rs_dmabuf_list_lock, by each release once it has left nv_rs_dmabuf_list. */
static atomic_t nv_rs_dmabuf_release_seq = ATOMIC_INIT(0);
static DECLARE_WAIT_QUEUE_HEAD(nv_rs_dmabuf_release_wq);

#define NV_RS_DMABUF_MAX_BLOCKED_PDEVS 64
/* Dedicated spinlock so AER error containment and PM suspend can close peer admission
 * immediately without acquiring nv_rs_dmabuf_list_lock, priv->lock, or RM/modeset locks. */
static DEFINE_SPINLOCK(nv_rs_dmabuf_block_lock);
struct nv_rs_dmabuf_blocked_slot {
    struct pci_dev *pdev;
    u32 reasons;
    u64 aer_disconnect_seq;
    u64 pm_gen;
    u64 runtime_gen;
    bool runtime_established;
};
static struct nv_rs_dmabuf_blocked_slot nv_rs_dmabuf_blocked_pdevs[NV_RS_DMABUF_MAX_BLOCKED_PDEVS];
struct nv_rs_dmabuf_blocked_overflow_node {
    struct list_head list;
    struct pci_dev *pdev;
    u32 reasons;
    u64 aer_disconnect_seq;
    u64 pm_gen;
    u64 runtime_gen;
    bool runtime_established;
    bool persistent;
};
static LIST_HEAD(nv_rs_dmabuf_blocked_overflow);
/* Monotonic generation for PM suspend admission blocks (under nv_rs_dmabuf_block_lock). */
static u64 nv_rs_dmabuf_pm_gen_seq;
/* Monotonic generation for runtime quiesce admission blocks (under nv_rs_dmabuf_block_lock). */
static u64 nv_rs_dmabuf_runtime_gen_seq;
/* Non-zero while an overflow GFP_KERNEL allocation is in flight; closes
 * admission immediately without delaying AER containment on memory reclaim. */
static unsigned int nv_rs_dmabuf_overflow_pending;
/* Permanent fail-closed latch if an unregistered overflow allocation under GFP_KERNEL fails. */
static bool nv_rs_dmabuf_blocked_all;

static bool nv_rs_dmabuf_mutex_lock_until(struct mutex *lock, unsigned long deadline);
static bool nv_rs_dmabuf_resv_lock_until(struct dma_resv *resv, unsigned long deadline);
static bool nv_rs_dmabuf_resv_lock_until_flag(struct dma_resv *resv, unsigned long deadline,
                                              const bool *stop_flag);
static unsigned long nv_rs_dmabuf_rem_jiffies(unsigned long deadline, unsigned long cap);
static int nv_rs_dmabuf_zap_cpu_mappings_bounded(struct dma_buf *dmabuf,
                                                 struct nv_rs_dmabuf_priv *priv,
                                                 unsigned long deadline,
                                                 bool mark_aer_zap);
static int nv_rs_dmabuf_invalidate_bounded(struct dma_buf *dmabuf,
                                           struct nv_rs_dmabuf_priv *priv,
                                           unsigned long deadline,
                                           bool permanent);

static bool nv_rs_dmabuf_pdev_blocked_reason_mode(const struct pci_dev *pdev,
                                                  u32 reason_mask,
                                                  bool include_pending)
{
    struct nv_rs_dmabuf_blocked_overflow_node *ov;
    unsigned long flags;
    bool blocked;
    unsigned int i;

    if (!pdev)
        return true;

    spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
    blocked = nv_rs_dmabuf_blocked_all ||
              (include_pending && nv_rs_dmabuf_overflow_pending > 0);
    for (i = 0; !blocked && i < NV_RS_DMABUF_MAX_BLOCKED_PDEVS; i++) {
        if (nv_rs_dmabuf_blocked_pdevs[i].pdev == pdev &&
            (nv_rs_dmabuf_blocked_pdevs[i].reasons & reason_mask))
            blocked = true;
    }
    if (!blocked) {
        list_for_each_entry(ov, &nv_rs_dmabuf_blocked_overflow, list) {
            if (ov->pdev == pdev && (ov->reasons & reason_mask)) {
                blocked = true;
                break;
            }
        }
    }
    spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
    return blocked;
}

static bool nv_rs_dmabuf_pdev_blocked_reason(const struct pci_dev *pdev, u32 reason_mask)
{
    return nv_rs_dmabuf_pdev_blocked_reason_mode(pdev, reason_mask, true);
}

static bool nv_rs_dmabuf_pdev_aer_disconnect_ceiling(const struct pci_dev *pdev, u64 *out_seq)
{
    struct nv_rs_dmabuf_blocked_overflow_node *ov;
    unsigned long flags;
    bool found = false;
    u64 seq = 0;
    unsigned int i;

    if (!pdev)
        return false;

    spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
    for (i = 0; i < NV_RS_DMABUF_MAX_BLOCKED_PDEVS; i++) {
        if (nv_rs_dmabuf_blocked_pdevs[i].pdev == pdev &&
            (nv_rs_dmabuf_blocked_pdevs[i].reasons & NV_RS_DMABUF_BLOCK_AER_DISCONNECT)) {
            seq = nv_rs_dmabuf_blocked_pdevs[i].aer_disconnect_seq;
            found = true;
            break;
        }
    }
    if (!found) {
        list_for_each_entry(ov, &nv_rs_dmabuf_blocked_overflow, list) {
            if (ov->pdev == pdev &&
                (ov->reasons & NV_RS_DMABUF_BLOCK_AER_DISCONNECT)) {
                seq = ov->aer_disconnect_seq;
                found = true;
                break;
            }
        }
    }
    spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);

    if (found && out_seq)
        *out_seq = seq;
    return found;
}

static bool nv_rs_dmabuf_export_aer_disconnected(const struct nv_rs_dmabuf_priv *priv)
{
    struct nv_rs_dmabuf_blocked_overflow_node *ov;
    const struct pci_dev *pdev = priv ? priv->pdev : NULL;
    unsigned long flags;
    bool blocked = false;
    unsigned int i;

    if (!pdev)
        return true;

    /* Scope NV_RS_DMABUF_BLOCK_AER_DISCONNECT to exports created at or before
     * the disconnect sequence ceiling so fresh exports admitted after a PCI
     * resume on the same bound device do not SIGBUS on fault. */
    spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
    if (nv_rs_dmabuf_blocked_all || nv_rs_dmabuf_overflow_pending > 0) {
        blocked = true;
    } else {
        for (i = 0; i < NV_RS_DMABUF_MAX_BLOCKED_PDEVS; i++) {
            if (nv_rs_dmabuf_blocked_pdevs[i].pdev == pdev) {
                if (nv_rs_dmabuf_blocked_pdevs[i].reasons & NV_RS_DMABUF_BLOCK_AER_DISCONNECT)
                    blocked = priv->export_seq <= nv_rs_dmabuf_blocked_pdevs[i].aer_disconnect_seq;
                goto out_unlock;
            }
        }
        list_for_each_entry(ov, &nv_rs_dmabuf_blocked_overflow, list) {
            if (ov->pdev == pdev) {
                if (ov->reasons & NV_RS_DMABUF_BLOCK_AER_DISCONNECT)
                    blocked = priv->export_seq <= ov->aer_disconnect_seq;
                break;
            }
        }
    }
out_unlock:
    spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
    return blocked;
}

static void nv_rs_dmabuf_clear_blocked_slot(struct nv_rs_dmabuf_blocked_slot *slot)
{
    slot->pdev = NULL;
    slot->reasons = 0;
    slot->aer_disconnect_seq = 0;
    slot->pm_gen = 0;
    slot->runtime_gen = 0;
    slot->runtime_established = false;
}

static void nv_rs_dmabuf_mark_aer_disconnect_locked(struct pci_dev *pdev, u64 max_export_seq)
{
    struct nv_rs_dmabuf_blocked_overflow_node *ov;
    int free_slot = -1;
    unsigned int i;

    lockdep_assert_held(&nv_rs_dmabuf_block_lock);
    for (i = 0; i < NV_RS_DMABUF_MAX_BLOCKED_PDEVS; i++) {
        struct nv_rs_dmabuf_blocked_slot *slot = &nv_rs_dmabuf_blocked_pdevs[i];

        if (slot->pdev == pdev) {
            slot->reasons |= NV_RS_DMABUF_BLOCK_AER_DISCONNECT;
            if (max_export_seq > slot->aer_disconnect_seq)
                slot->aer_disconnect_seq = max_export_seq;
            return;
        }
        if (free_slot < 0 && !slot->pdev)
            free_slot = (int)i;
    }
    list_for_each_entry(ov, &nv_rs_dmabuf_blocked_overflow, list) {
        if (ov->pdev == pdev) {
            ov->reasons |= NV_RS_DMABUF_BLOCK_AER_DISCONNECT;
            if (max_export_seq > ov->aer_disconnect_seq)
                ov->aer_disconnect_seq = max_export_seq;
            return;
        }
    }
    if (free_slot >= 0) {
        struct nv_rs_dmabuf_blocked_slot *slot = &nv_rs_dmabuf_blocked_pdevs[free_slot];

        slot->pdev = pdev;
        slot->reasons = NV_RS_DMABUF_BLOCK_AER_DISCONNECT;
        slot->aer_disconnect_seq = max_export_seq;
        slot->pm_gen = 0;
        slot->runtime_gen = 0;
        slot->runtime_established = false;
    } else {
        /* Fail closed when the 64-slot table is full and the device has no overflow node. */
        nv_rs_dmabuf_blocked_all = true;
    }
}

static bool nv_rs_dmabuf_pdev_blocked_self(const struct pci_dev *pdev)
{
    return nv_rs_dmabuf_pdev_blocked_reason_mode(pdev, NV_RS_DMABUF_BLOCK_ALL, false);
}

int nv_rs_dmabuf_register_block_pdev(struct pci_dev *pdev)
{
    struct nv_rs_dmabuf_blocked_overflow_node *ov, *node;
    unsigned long flags;

    if (!pdev)
        return -EINVAL;
    /* Preallocate a persistent tracking node at probe time so probed GPUs
     * never allocate or trip the overflow latch during AER/PM containment. */
    node = kzalloc(sizeof(*node), GFP_KERNEL);
    if (!node)
        return -ENOMEM;
    node->pdev = pdev;
    node->persistent = true;

    spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
    list_for_each_entry(ov, &nv_rs_dmabuf_blocked_overflow, list) {
        if (ov->pdev == pdev) {
            ov->persistent = true;
            spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
            kfree(node);
            return 0;
        }
    }
    list_add_tail(&node->list, &nv_rs_dmabuf_blocked_overflow);
    spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
    return 0;
}

void nv_rs_dmabuf_unregister_block_pdev(struct pci_dev *pdev)
{
    struct nv_rs_dmabuf_blocked_overflow_node *ov, *tmp;
    unsigned long flags;
    unsigned int i;

    if (!pdev)
        return;
    spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
    for (i = 0; i < NV_RS_DMABUF_MAX_BLOCKED_PDEVS; i++) {
        if (nv_rs_dmabuf_blocked_pdevs[i].pdev == pdev)
            nv_rs_dmabuf_clear_blocked_slot(&nv_rs_dmabuf_blocked_pdevs[i]);
    }
    list_for_each_entry_safe(ov, tmp, &nv_rs_dmabuf_blocked_overflow, list) {
        if (ov->pdev == pdev) {
            list_del(&ov->list);
            kfree(ov);
        }
    }
    spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
}

static bool nv_rs_dmabuf_pdev_blocked(const struct pci_dev *pdev)
{
    return nv_rs_dmabuf_pdev_blocked_reason(pdev, NV_RS_DMABUF_BLOCK_ALL);
}

static u64 nv_rs_dmabuf_block_pdev_reason_gen_out(struct pci_dev *pdev, u32 reason_mask,
                                                  bool blocked, bool *rt_was_held_out)
{
    struct nv_rs_dmabuf_blocked_overflow_node *ov, *tmp, *prealloc = NULL;
    unsigned long flags;
    int free_slot = -1;
    unsigned int i;
    u64 assigned_gen = 0;
    u64 assigned_rt_gen = 0;

    if (rt_was_held_out)
        *rt_was_held_out = false;
    if (!pdev || !reason_mask)
        return 0;

    spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
    if (blocked) {
        bool present = false;
        bool need_alloc = false;

        if (reason_mask & NV_RS_DMABUF_BLOCK_PM)
            assigned_gen = ++nv_rs_dmabuf_pm_gen_seq;
        if (reason_mask & NV_RS_DMABUF_BLOCK_RUNTIME)
            assigned_rt_gen = ++nv_rs_dmabuf_runtime_gen_seq;

        for (i = 0; i < NV_RS_DMABUF_MAX_BLOCKED_PDEVS; i++) {
            if (nv_rs_dmabuf_blocked_pdevs[i].pdev == pdev) {
                bool had_rt = !!(nv_rs_dmabuf_blocked_pdevs[i].reasons & NV_RS_DMABUF_BLOCK_RUNTIME);

                if (rt_was_held_out && had_rt && nv_rs_dmabuf_blocked_pdevs[i].runtime_established)
                    *rt_was_held_out = true;
                nv_rs_dmabuf_blocked_pdevs[i].reasons |= reason_mask;
                if (assigned_gen)
                    nv_rs_dmabuf_blocked_pdevs[i].pm_gen = assigned_gen;
                if (assigned_rt_gen) {
                    nv_rs_dmabuf_blocked_pdevs[i].runtime_gen = assigned_rt_gen;
                    if (!had_rt)
                        nv_rs_dmabuf_blocked_pdevs[i].runtime_established = false;
                }
                present = true;
                break;
            }
            if (free_slot < 0 && !nv_rs_dmabuf_blocked_pdevs[i].pdev)
                free_slot = (int)i;
        }
        if (!present) {
            list_for_each_entry(ov, &nv_rs_dmabuf_blocked_overflow, list) {
                if (ov->pdev == pdev) {
                    bool had_rt = !!(ov->reasons & NV_RS_DMABUF_BLOCK_RUNTIME);

                    if (rt_was_held_out && had_rt && ov->runtime_established)
                        *rt_was_held_out = true;
                    ov->reasons |= reason_mask;
                    if (assigned_gen)
                        ov->pm_gen = assigned_gen;
                    if (assigned_rt_gen) {
                        ov->runtime_gen = assigned_rt_gen;
                        if (!had_rt)
                            ov->runtime_established = false;
                    }
                    present = true;
                    break;
                }
            }
        }
        if (!present) {
            if (free_slot >= 0) {
                nv_rs_dmabuf_blocked_pdevs[free_slot].pdev = pdev;
                nv_rs_dmabuf_blocked_pdevs[free_slot].reasons = reason_mask;
                nv_rs_dmabuf_blocked_pdevs[free_slot].aer_disconnect_seq = 0;
                nv_rs_dmabuf_blocked_pdevs[free_slot].pm_gen = assigned_gen;
                nv_rs_dmabuf_blocked_pdevs[free_slot].runtime_gen = assigned_rt_gen;
                nv_rs_dmabuf_blocked_pdevs[free_slot].runtime_established = false;
            } else {
                need_alloc = true;
            }
        }
        if (need_alloc) {
            /* Try non-blocking GFP_ATOMIC first so a full 64-slot table never
             * pushes AER into memory reclaim. Only if that fails do we raise
             * overflow_pending to close admission immediately and retry with
             * GFP_KERNEL outside the spinlock. */
            prealloc = kzalloc(sizeof(*prealloc), GFP_ATOMIC | __GFP_NOWARN);
            if (prealloc) {
                prealloc->pdev = pdev;
                prealloc->reasons = reason_mask;
                prealloc->pm_gen = assigned_gen;
                prealloc->runtime_gen = assigned_rt_gen;
                prealloc->runtime_established = false;
                list_add_tail(&prealloc->list, &nv_rs_dmabuf_blocked_overflow);
                prealloc = NULL;
            } else {
                nv_rs_dmabuf_overflow_pending++;
                spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
                prealloc = kzalloc(sizeof(*prealloc), GFP_KERNEL);
                spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
                nv_rs_dmabuf_overflow_pending--;
                present = false;
                free_slot = -1;
                for (i = 0; i < NV_RS_DMABUF_MAX_BLOCKED_PDEVS; i++) {
                    if (nv_rs_dmabuf_blocked_pdevs[i].pdev == pdev) {
                        bool had_rt = !!(nv_rs_dmabuf_blocked_pdevs[i].reasons &
                                         NV_RS_DMABUF_BLOCK_RUNTIME);

                        if (rt_was_held_out && had_rt &&
                            nv_rs_dmabuf_blocked_pdevs[i].runtime_established)
                            *rt_was_held_out = true;
                        nv_rs_dmabuf_blocked_pdevs[i].reasons |= reason_mask;
                        if (assigned_gen)
                            nv_rs_dmabuf_blocked_pdevs[i].pm_gen = assigned_gen;
                        if (assigned_rt_gen) {
                            nv_rs_dmabuf_blocked_pdevs[i].runtime_gen = assigned_rt_gen;
                            if (!had_rt)
                                nv_rs_dmabuf_blocked_pdevs[i].runtime_established = false;
                        }
                        present = true;
                        break;
                    }
                    if (free_slot < 0 && !nv_rs_dmabuf_blocked_pdevs[i].pdev)
                        free_slot = (int)i;
                }
                if (!present) {
                    list_for_each_entry(ov, &nv_rs_dmabuf_blocked_overflow, list) {
                        if (ov->pdev == pdev) {
                            bool had_rt = !!(ov->reasons & NV_RS_DMABUF_BLOCK_RUNTIME);

                            if (rt_was_held_out && had_rt && ov->runtime_established)
                                *rt_was_held_out = true;
                            ov->reasons |= reason_mask;
                            if (assigned_gen)
                                ov->pm_gen = assigned_gen;
                            if (assigned_rt_gen) {
                                ov->runtime_gen = assigned_rt_gen;
                                if (!had_rt)
                                    ov->runtime_established = false;
                            }
                            present = true;
                            break;
                        }
                    }
                }
                if (!present) {
                    if (free_slot >= 0) {
                        nv_rs_dmabuf_blocked_pdevs[free_slot].pdev = pdev;
                        nv_rs_dmabuf_blocked_pdevs[free_slot].reasons = reason_mask;
                        nv_rs_dmabuf_blocked_pdevs[free_slot].aer_disconnect_seq = 0;
                        nv_rs_dmabuf_blocked_pdevs[free_slot].pm_gen = assigned_gen;
                        nv_rs_dmabuf_blocked_pdevs[free_slot].runtime_gen = assigned_rt_gen;
                        nv_rs_dmabuf_blocked_pdevs[free_slot].runtime_established = false;
                    } else if (prealloc) {
                        prealloc->pdev = pdev;
                        prealloc->reasons = reason_mask;
                        prealloc->pm_gen = assigned_gen;
                        prealloc->runtime_gen = assigned_rt_gen;
                        prealloc->runtime_established = false;
                        list_add_tail(&prealloc->list, &nv_rs_dmabuf_blocked_overflow);
                        prealloc = NULL;
                    } else {
                        nv_rs_dmabuf_blocked_all = true;
                    }
                }
            }
        }
    } else {
        for (i = 0; i < NV_RS_DMABUF_MAX_BLOCKED_PDEVS; i++) {
            if (nv_rs_dmabuf_blocked_pdevs[i].pdev == pdev) {
                nv_rs_dmabuf_blocked_pdevs[i].reasons &= ~reason_mask;
                if (reason_mask & NV_RS_DMABUF_BLOCK_PM)
                    nv_rs_dmabuf_blocked_pdevs[i].pm_gen = 0;
                if (reason_mask & NV_RS_DMABUF_BLOCK_RUNTIME) {
                    nv_rs_dmabuf_blocked_pdevs[i].runtime_gen = 0;
                    nv_rs_dmabuf_blocked_pdevs[i].runtime_established = false;
                }
                if (reason_mask & NV_RS_DMABUF_BLOCK_AER_DISCONNECT)
                    nv_rs_dmabuf_blocked_pdevs[i].aer_disconnect_seq = 0;
                if (!nv_rs_dmabuf_blocked_pdevs[i].reasons)
                    nv_rs_dmabuf_clear_blocked_slot(&nv_rs_dmabuf_blocked_pdevs[i]);
            }
        }
        list_for_each_entry_safe(ov, tmp, &nv_rs_dmabuf_blocked_overflow, list) {
            if (ov->pdev == pdev) {
                ov->reasons &= ~reason_mask;
                if (reason_mask & NV_RS_DMABUF_BLOCK_PM)
                    ov->pm_gen = 0;
                if (reason_mask & NV_RS_DMABUF_BLOCK_RUNTIME) {
                    ov->runtime_gen = 0;
                    ov->runtime_established = false;
                }
                if (!ov->reasons && !ov->persistent) {
                    list_del(&ov->list);
                    kfree(ov);
                }
            }
        }
    }
    spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
    kfree(prealloc);
    return (reason_mask == NV_RS_DMABUF_BLOCK_RUNTIME) ? assigned_rt_gen : assigned_gen;
}

static u64 nv_rs_dmabuf_block_pdev_reason_gen(struct pci_dev *pdev, u32 reason_mask, bool blocked)
{
    return nv_rs_dmabuf_block_pdev_reason_gen_out(pdev, reason_mask, blocked, NULL);
}

u64 nv_rs_dmabuf_block_pdev_runtime(struct pci_dev *pdev, bool *was_held)
{
    return nv_rs_dmabuf_block_pdev_reason_gen_out(pdev, NV_RS_DMABUF_BLOCK_RUNTIME,
                                                  true, was_held);
}

/* silent-ok: nv_rs_dmabuf_block_pdev_reason_gen returns a u64 block generation, not an error status */
void nv_rs_dmabuf_block_pdev_reason(struct pci_dev *pdev, u32 reason_mask, bool blocked)
{
    (void)nv_rs_dmabuf_block_pdev_reason_gen(pdev, reason_mask, blocked);
}

u64 nv_rs_dmabuf_block_pdev_pm(struct pci_dev *pdev)
{
    return nv_rs_dmabuf_block_pdev_reason_gen(pdev, NV_RS_DMABUF_BLOCK_PM, true);
}

void nv_rs_dmabuf_block_pdev(struct pci_dev *pdev, bool blocked)
{
    nv_rs_dmabuf_block_pdev_reason(pdev, NV_RS_DMABUF_BLOCK_AER, blocked);
}

/* Opt-in load-time flag permitting verified drain-on-notify unpinned dynamic peer2peer
 * importers (amdgpu, mlx5_core ODP RDMA, nvme) when dma_buf_attach_revocable() is unavailable
 * or not set. Kept off by default so strict bounded-time revoke semantics remain the default
 * on GPU removal. */
static bool dmabuf_p2p_dynamic;
module_param(dmabuf_p2p_dynamic, bool, 0444);
MODULE_PARM_DESC(dmabuf_p2p_dynamic,
                 "Allow verified drain-on-notify unpinned dynamic peer2peer dma-buf importers (amdgpu/mlx5_core/nvme) without dma_buf_attach_revocable (default: 0)");

static inline void nv_rs_dmabuf_invalidate(struct dma_buf *dmabuf)
{
#ifdef NV_RS_HAVE_DMABUF_INVALIDATE_MAPPINGS
    dma_buf_invalidate_mappings(dmabuf);
#else
    dma_buf_move_notify(dmabuf);
#endif
}

static inline bool nv_rs_dmabuf_try_get(struct dma_buf *dmabuf)
{
    if (!dmabuf || !dmabuf->file)
        return false;
#ifdef NV_RS_HAVE_GET_FILE_ACTIVE
    return get_file_active(&dmabuf->file) != NULL;
#else
    return atomic_long_inc_not_zero(&dmabuf->file->f_count) != 0;
#endif
}

static bool nv_rs_dmabuf_importer_drains_on_notify(struct dma_buf_attachment *attachment)
{
    const char *drv_name;

    if (!attachment->dev || !attachment->dev->driver || !attachment->dev->driver->name)
        return false;
    drv_name = attachment->dev->driver->name;
    /* Only admit unpinned dynamic importers verified to call dma_buf_unmap_attachment()
     * from move_notify/invalidate_mappings so nv_rs_dmabuf_wait_idle() drains in bounded
     * time on GPU removal:
     * - amdgpu: amdgpu_dma_buf_move_notify -> ttm_bo_validate({}) -> amdgpu_ttm_backend_unbind
     * - mlx5_core (mlx5_ib ODP): mlx5_ib_dmabuf_invalidate_cb -> ib_umem_dmabuf_unmap_pages
     *   (pinned ib_umem_dmabuf_attach_pinned_ops is rejected in nv_rs_dmabuf_pin())
     * - nvme: drains I/O and unmaps synchronously on invalidation
     * Intel xe's Linux <= 6.12 move_notify evicts to XE_PL_SYSTEM without unmapping the
     * exporter scatterlist, so xe and other unverified drivers require
     * dma_buf_attach_revocable(). */
    return strcmp(drv_name, "amdgpu") == 0 ||
           strcmp(drv_name, "mlx5_core") == 0 ||
           strcmp(drv_name, "nvme") == 0;
}

static bool nv_rs_dmabuf_attach_allowed(struct dma_buf_attachment *attachment)
{
#if defined(NV_RS_HAVE_DMABUF_ATTACH_REVOCABLE)
    if (dma_buf_attach_revocable(attachment))
        return true;
#endif
    if (!dmabuf_p2p_dynamic || !attachment->importer_ops)
        return false;
#if defined(NV_RS_HAVE_DMABUF_OPS_INVALIDATE_MAPPINGS)
    if (!attachment->importer_ops->invalidate_mappings)
        return false;
#else
    if (!attachment->importer_ops->move_notify)
        return false;
#endif
    return nv_rs_dmabuf_importer_drains_on_notify(attachment);
}

/* Stock's option of the same name (580.178.04 nv-reg.h:930-946); 0 differs (stock divergence SD-45). */
static unsigned int grdma_pci_topo_check_override;
module_param_named(NVreg_GrdmaPciTopoCheckOverride, grdma_pci_topo_check_override, uint, 0444);
MODULE_PARM_DESC(NVreg_GrdmaPciTopoCheckOverride,
                 "PCI topology check for dma-buf importers (0 = warn, default; 1 = allow silently; 2 = refuse all)");

unsigned int nv_rs_dmabuf_topo_check_override(void)
{
    return grdma_pci_topo_check_override;
}

/* Whether `dev` may import. Where the platform does not route peer-to-peer traffic, its DMA can be dropped or go
 * astray without an error. The kernel's list of platforms that do misses many that work, so this only warns. */
static bool nv_rs_dmabuf_topology_allowed(struct pci_dev *gpu, struct device *dev)
{
    if (grdma_pci_topo_check_override == 1)
        return true;
    if (grdma_pci_topo_check_override == 2)
        return false;
#if defined(CONFIG_X86)
    /* A virtual machine does not show the real topology. */
    if (boot_cpu_has(X86_FEATURE_HYPERVISOR))
        return true;
#endif
    /* Without CONFIG_PCI_P2PDMA the kernel has no list, and its stub always says no. */
    if (IS_ENABLED(CONFIG_PCI_P2PDMA) && dev_is_pci(dev) && pci_p2pdma_distance(gpu, dev, false) < 0)
        dev_warn_ratelimited(&gpu->dev,
                             "dma-buf: the kernel does not list the PCIe path to %s as safe for peer-to-peer DMA: if data is wrong or missing, this is the likely cause (NVreg_GrdmaPciTopoCheckOverride=1 silences this)\n",
                             dev_name(dev));
    return true;
}

static int nv_rs_dmabuf_attach(struct dma_buf *dmabuf,
                               struct dma_buf_attachment *attachment)
{
    struct nv_rs_dmabuf_priv *priv = dmabuf->priv;
    bool revoked;

    if (!attachment || !attachment->dev || !priv)
        return -EINVAL;
    /* The scatterlist carries BAR1 bus addresses with no struct page: only importers that
     * declared they handle peer-to-peer memory (importer_ops->allow_peer2peer) may map it. */
    if (!attachment->peer2peer)
        return -EOPNOTSUPP;
    /* The GPU can go away under the importer (revoke): by default only revocable importers
     * (dma_buf_attach_revocable()) may attach. With dmabuf_p2p_dynamic=1, verified
     * drain-on-notify dynamic importers (amdgpu, mlx5_core ODP RDMA, nvme) may also attach
     * for cross-vendor PCIe P2P and are drained via nv_rs_dmabuf_invalidate() on GPU removal. */
    if (!nv_rs_dmabuf_attach_allowed(attachment))
        return -EOPNOTSUPP;
    if (!nv_rs_dmabuf_topology_allowed(priv->pdev, attachment->dev))
        return -EOPNOTSUPP;

    mutex_lock(&priv->lock);
    revoked = priv->revoked || priv->peer_suspended || priv->suspended ||
              nv_rs_dmabuf_export_aer_disconnected(priv) ||
              nv_rs_dmabuf_pdev_blocked(priv->pdev);
    mutex_unlock(&priv->lock);
    return revoked ? -ENODEV : 0;
}

static void nv_rs_dmabuf_detach(struct dma_buf *dmabuf,
                                struct dma_buf_attachment *attachment)
{
    (void)dmabuf;
    (void)attachment;
}

static unsigned int nv_rs_dmabuf_count_segments_locked(const struct nv_rs_dmabuf_priv *priv)
{
    const struct nv_rs_dmabuf_extent *extents;
    unsigned int segs = 0;
    u32 i = 0, num = 0;

    extents = nv_rs_dmabuf_map_extents(priv, &num);
    if (!extents)
        return 0;
    while (i < num) {
        phys_addr_t run_phys = extents[i].bar1_phys;
        u64 run_len = extents[i].size;

        i++;
        while (i < num &&
               extents[i].bar1_phys == run_phys + (phys_addr_t)run_len) {
            run_len += extents[i].size;
            i++;
        }
        segs += (unsigned int)DIV_ROUND_UP_ULL(run_len, NV_RS_DMABUF_MAX_SEG_SIZE);
    }
    return segs;
}

static struct sg_table *nv_rs_dmabuf_map(struct dma_buf_attachment *attachment,
                                         enum dma_data_direction dir)
{
    struct nv_rs_dmabuf_priv *priv = attachment ? attachment->dmabuf->priv : NULL;
    struct sg_table *sgt = NULL;
    struct scatterlist *sg;
    unsigned int n_segs, mapped = 0;
    u32 i = 0;
    int err;

    if (!priv || !priv->pdev || !pci_device_is_present(priv->pdev))
        return ERR_PTR(-ENODEV);

    if (priv->bar1_deferred)
        nv_rs_rmapi_node_lock();
    mutex_lock(&priv->lock);
    err = -ENODEV;
    if (priv->revoked || priv->peer_suspended || priv->suspended ||
        nv_rs_dmabuf_export_aer_disconnected(priv) ||
        nv_rs_dmabuf_pdev_blocked(priv->pdev))
        goto out_unlock;
    err = -EINVAL;
    if (priv->total_objects == 0 ||
        priv->filled_objects != priv->total_objects ||
        priv->filled_size != priv->total_size)
        goto out_unlock;
    err = nv_rs_dmabuf_bar1_get_locked(priv);
    if (err)
        goto out_unlock;

    err = -EINVAL;
    n_segs = nv_rs_dmabuf_count_segments_locked(priv);
    if (n_segs == 0)
        goto out_put;

    err = -ENOMEM;
    sgt = kzalloc(sizeof(*sgt), GFP_KERNEL);
    if (!sgt)
        goto out_put;

    err = sg_alloc_table(sgt, n_segs, GFP_KERNEL);
    if (err)
        goto out_free;

    sg = sgt->sgl;
    {
        const struct nv_rs_dmabuf_extent *extents;
        u32 num = 0;

        extents = nv_rs_dmabuf_map_extents(priv, &num);
        while (i < num) {
            phys_addr_t run_phys = extents[i].bar1_phys;
            u64 run_len = extents[i].size;

            i++;
            while (i < num &&
                   extents[i].bar1_phys == run_phys + (phys_addr_t)run_len) {
                run_len += extents[i].size;
                i++;
            }

            while (run_len > 0) {
                u64 chunk = min_t(u64, run_len, NV_RS_DMABUF_MAX_SEG_SIZE);
                dma_addr_t dma_addr = dma_map_resource(attachment->dev, run_phys,
                                                       chunk, dir,
                                                       DMA_ATTR_SKIP_CPU_SYNC);
                if (dma_mapping_error(attachment->dev, dma_addr)) {
                    struct scatterlist *u_sg;
                    unsigned int j;

                    for_each_sg(sgt->sgl, u_sg, mapped, j) {
                        dma_unmap_resource(attachment->dev, sg_dma_address(u_sg),
                                           sg_dma_len(u_sg), dir,
                                           DMA_ATTR_SKIP_CPU_SYNC);
                    }
                    sg_free_table(sgt);
                    err = -EIO;
                    goto out_free;
                }

                sg_assign_page(sg, NULL);
                sg->offset = 0;
                sg->length = 0;
                sg_dma_address(sg) = dma_addr;
                sg_dma_len(sg) = (unsigned int)chunk;
                mapped++;
                sg = sg_next(sg);

                run_phys += (phys_addr_t)chunk;
                run_len -= chunk;
            }
        }
    }

    sgt->nents = mapped;
    WRITE_ONCE(priv->mapped, priv->mapped + 1);
    mutex_unlock(&priv->lock);
    if (priv->bar1_deferred)
        nv_rs_rmapi_node_unlock();
    return sgt;

out_free:
    kfree(sgt);
out_put:
    nv_rs_dmabuf_bar1_put_locked(priv);
out_unlock:
    mutex_unlock(&priv->lock);
    if (priv->bar1_deferred)
        nv_rs_rmapi_node_unlock();
    return ERR_PTR(err);
}

static void nv_rs_dmabuf_unmap(struct dma_buf_attachment *attachment,
                               struct sg_table *sgt,
                               enum dma_data_direction dir)
{
    struct nv_rs_dmabuf_priv *priv = attachment ? attachment->dmabuf->priv : NULL;
    struct scatterlist *sg;
    unsigned int i;

    if (!attachment || !sgt || !sgt->sgl)
        return;

    for_each_sgtable_dma_sg(sgt, sg, i) {
        dma_unmap_resource(attachment->dev, sg_dma_address(sg),
                           sg_dma_len(sg), dir, DMA_ATTR_SKIP_CPU_SYNC);
    }
    sg_free_table(sgt);
    kfree(sgt);

    if (priv) {
        if (priv->bar1_deferred)
            nv_rs_rmapi_node_lock();
        mutex_lock(&priv->lock);
        if (priv->mapped) {
            nv_rs_dmabuf_bar1_put_locked(priv);
            WRITE_ONCE(priv->mapped, priv->mapped - 1);
            if (!priv->mapped)
                wake_up_all(&priv->unmap_wq);
        }
        mutex_unlock(&priv->lock);
        if (priv->bar1_deferred)
            nv_rs_rmapi_node_unlock();
    }
}

/* CPU mappings are filled in at fault time, not at mmap time: the kernel links a new VMA into
 * the file's i_mmap only after .mmap returns, so a revoke racing an mmap could not zap pages
 * inserted by .mmap itself (unmap_mapping_range would not see the VMA yet). A fault always
 * comes after the link, and it checks `revoked` under priv->lock, which the revoke sets before
 * it zaps: every page is either zapped or never inserted. */
static vm_fault_t nv_rs_dmabuf_vm_fault(struct vm_fault *vmf)
{
    struct vm_area_struct *vma = vmf->vma;
    struct nv_rs_dmabuf_priv *priv = vma->vm_private_data;
    u64 off = (u64)vmf->pgoff << PAGE_SHIFT, cursor = 0;
    vm_fault_t ret = VM_FAULT_SIGBUS;
    u32 i;

    if (!priv)
        return VM_FAULT_SIGBUS;
    mutex_lock(&priv->lock);
    if (!priv->revoked && !priv->suspended &&
        !nv_rs_dmabuf_export_aer_disconnected(priv) &&
        off < priv->total_size) {
        const struct nv_rs_dmabuf_extent *extents;
        u32 num = 0;

        extents = nv_rs_dmabuf_map_extents(priv, &num);
        if (extents) {
            for (i = 0; i < num; i++) {
                u64 len = extents[i].size;

                if (off < cursor + len) {
                    phys_addr_t phys = extents[i].bar1_phys + (phys_addr_t)(off - cursor);

                    ret = vmf_insert_pfn(vma, vmf->address, phys >> PAGE_SHIFT);
                    break;
                }
                cursor += len;
            }
        }
    }
    mutex_unlock(&priv->lock);
    return ret;
}

static void nv_rs_dmabuf_vm_open(struct vm_area_struct *vma)
{
    struct nv_rs_dmabuf_priv *priv = vma->vm_private_data;

    mutex_lock(&priv->lock);
    if (priv->bar1_deferred && !WARN_ON_ONCE(!priv->bar1_holds))
        priv->bar1_holds++;
    mutex_unlock(&priv->lock);
}

static void nv_rs_dmabuf_vm_close(struct vm_area_struct *vma)
{
    struct nv_rs_dmabuf_priv *priv = vma->vm_private_data;

    if (!priv->bar1_deferred)
        return;
    nv_rs_rmapi_node_lock();
    mutex_lock(&priv->lock);
    nv_rs_dmabuf_bar1_put_locked(priv);
    mutex_unlock(&priv->lock);
    nv_rs_rmapi_node_unlock();
}

static const struct vm_operations_struct nv_rs_dmabuf_vm_ops = {
    .open = nv_rs_dmabuf_vm_open,
    .close = nv_rs_dmabuf_vm_close,
    .fault = nv_rs_dmabuf_vm_fault,
};

static int nv_rs_dmabuf_mmap(struct dma_buf *dmabuf, struct vm_area_struct *vma)
{
    struct nv_rs_dmabuf_priv *priv = dmabuf->priv;
    u64 req_off, req_len;
    int ret = 0;

    if (!priv)
        return -EINVAL;

    if (priv->bar1_deferred)
        nv_rs_rmapi_node_lock();
    mutex_lock(&priv->lock);
    if (!priv->allow_mmap) {
        ret = -EPERM;
        goto out_unlock;
    }
    if (priv->revoked || priv->suspended ||
        nv_rs_dmabuf_export_aer_disconnected(priv) ||
        nv_rs_dmabuf_pdev_blocked_reason(priv->pdev, NV_RS_DMABUF_BLOCK_AER)) {
        ret = -ENODEV;
        goto out_unlock;
    }
    if (priv->filled_objects != priv->total_objects ||
        priv->filled_size != priv->total_size) {
        ret = -EINVAL;
        goto out_unlock;
    }

    /* Shared mappings only: a private one may be COW (VM_MAYWRITE without VM_SHARED, the fd is
     * O_RDWR), and vmf_insert_pfn() BUG()s on a COW VM_PFNMAP mapping. */
    if (!(vma->vm_flags & VM_SHARED)) {
        ret = -EINVAL;
        goto out_unlock;
    }
    req_off = (u64)vma->vm_pgoff << PAGE_SHIFT;
    req_len = (u64)(vma->vm_end - vma->vm_start);
    if (req_len == 0 || req_off >= priv->total_size || req_len > priv->total_size - req_off) {
        ret = -EINVAL;
        goto out_unlock;
    }
    ret = nv_rs_dmabuf_bar1_get_locked(priv);
    if (ret)
        goto out_unlock;

    vma->vm_page_prot = pgprot_writecombine(vma->vm_page_prot);
#if defined(NV_RS_HAVE_VMA_FLAGS_SET_WORD)
    vma_flags_set_word(&vma->flags, VM_IO | VM_PFNMAP | VM_DONTEXPAND | VM_DONTDUMP);
#elif defined(NV_RS_HAVE_VM_FLAGS_SET) || LINUX_VERSION_CODE >= KERNEL_VERSION(6, 3, 0)
    vm_flags_set(vma, VM_IO | VM_PFNMAP | VM_DONTEXPAND | VM_DONTDUMP);
#else
    vma->vm_flags |= VM_IO | VM_PFNMAP | VM_DONTEXPAND | VM_DONTDUMP;
#endif
    vma->vm_ops = &nv_rs_dmabuf_vm_ops;
    vma->vm_private_data = priv;

out_unlock:
    mutex_unlock(&priv->lock);
    if (priv->bar1_deferred)
        nv_rs_rmapi_node_unlock();
    return ret;
}

/* Keeps the GPU of a new dma-buf out of runtime suspend. It never resumes the GPU: the PCI device
 * may have been bound again since the caller chose it. -EAGAIN asks the caller to wake its binding. */
static int nv_rs_dmabuf_pm_hold(struct nv_rs_dmabuf_priv *priv)
{
    int rc = nv_rs_pci_dev_power_get_if_active(priv->pdev);

    /* Negative: runtime PM is disabled, so there is nothing to hold, unless its error recovery is
     * about to enable it again. */
    if (rc == 0 || (rc < 0 && nv_rs_pci_dev_pm_may_need_wake(priv->pdev)))
        return -EAGAIN;
    priv->pm_held = rc > 0;
    return 0;
}

static void nv_rs_dmabuf_pm_drop(struct nv_rs_dmabuf_priv *priv)
{
    if (priv->pm_held) {
        priv->pm_held = false;
        nv_rs_pci_dev_power_put_autosuspend(priv->pdev);
    }
}

static void nv_rs_dmabuf_free_priv(struct nv_rs_dmabuf_priv *priv)
{
    WARN_ON_ONCE(priv->bar1_deferred && priv->placed);
    nv_rs_dmabuf_pm_drop(priv);
    pci_dev_put(priv->pdev);
    kvfree(priv->placed);
    kvfree(priv->pins);
    kvfree(priv->extents);
    mutex_destroy(&priv->lock);
    kfree(priv);
}

/* Released dma-bufs whose pins are still held wait here (on their `list`) for the work item to
 * drop the pins under nv_rs_rmapi_lock: a dma-buf can be released with that lock held (the last
 * reference may be the one a revoke or an append took). */
static LIST_HEAD(nv_rs_dmabuf_unpin_list);
static DEFINE_SPINLOCK(nv_rs_dmabuf_unpin_lock);

static void nv_rs_dmabuf_unpin_work_fn(struct work_struct *work)
{
    for (;;) {
        struct nv_rs_dmabuf_priv *priv;

        spin_lock(&nv_rs_dmabuf_unpin_lock);
        priv = list_first_entry_or_null(&nv_rs_dmabuf_unpin_list, struct nv_rs_dmabuf_priv, list);
        if (priv)
            list_del_init(&priv->list);
        spin_unlock(&nv_rs_dmabuf_unpin_lock);
        if (!priv)
            break;
        nv_rs_rmapi_node_lock();
        mutex_lock(&priv->lock);
        nv_rs_dmabuf_bar1_release_locked(priv);
        mutex_unlock(&priv->lock);
        nv_rs_dmabuf_unpin_pins_locked(priv->pins, priv->filled_objects);
        nv_rs_rmapi_node_unlock();
        nv_rs_dmabuf_free_priv(priv);
    }
}
static DECLARE_WORK(nv_rs_dmabuf_unpin_work, nv_rs_dmabuf_unpin_work_fn);

void nv_rs_dmabuf_flush_unpins(void)
{
    flush_work(&nv_rs_dmabuf_unpin_work);
}

static void nv_rs_dmabuf_release(struct dma_buf *dmabuf)
{
    struct nv_rs_dmabuf_priv *priv = dmabuf->priv;

    if (!priv)
        return;

    /* Leaving the list and queuing the unpin happen in one hold of the list lock: a GPU-removal
     * revoke that finds the dma-buf gone from the list then finds its pins queued, and flushes
     * them before the GPU leaves the RM. Without pins the runtime-PM hold goes here too, before
     * the device can be bound again. The count drops last: a revoke that reads 0 skips the lock. */
    mutex_lock(&nv_rs_dmabuf_list_lock);
    if (!list_empty(&priv->list))
        list_del_init(&priv->list);
    if (priv->pins && priv->filled_objects && !priv->pins_dropped) {
        spin_lock(&nv_rs_dmabuf_unpin_lock);
        list_add_tail(&priv->list, &nv_rs_dmabuf_unpin_list);
        spin_unlock(&nv_rs_dmabuf_unpin_lock);
        schedule_work(&nv_rs_dmabuf_unpin_work);
        priv = NULL;
    } else {
        nv_rs_dmabuf_pm_drop(priv);
    }
    atomic_dec(&nv_rs_dmabuf_live_count);
    atomic_inc(&nv_rs_dmabuf_release_seq);
    mutex_unlock(&nv_rs_dmabuf_list_lock);
    wake_up_all(&nv_rs_dmabuf_release_wq);
    if (priv)
        nv_rs_dmabuf_free_priv(priv);
}

/* pin/unpin make this a dynamic exporter. Before 6.16 ("dma-buf: stop mapping sg_tables on
 * attach") a static exporter with a dynamic importer gets its mapping cached at attach time, and
 * the importer's unmap of the cached table never reaches unmap_dma_buf: `mapped` would stay up
 * until detach and a revoke would wait for it. A placement does not move while an importer has it
 * mapped, so a pin has nothing to hold in place — however, non-revocable pinned importers (such as ib_umem_dmabuf_attach_pinned_ops
 * with a warning-only move_notify, or kernels without CONFIG_DMABUF_MOVE_NOTIFY) cannot drain
 * their mappings on revoke. Only allow pin() when dma_buf_attach_revocable() guarantees bounded
 * revocation; verified drain-on-notify unpinned dynamic peer2peer importers (amdgpu,
 * mlx5_core ODP RDMA, nvme) do not call pin() and remain admitted when dmabuf_p2p_dynamic=1. */
static int nv_rs_dmabuf_pin(struct dma_buf_attachment *attachment)
{
#if defined(NV_RS_HAVE_DMABUF_ATTACH_REVOCABLE)
    if (dma_buf_attach_revocable(attachment))
        return 0;
#endif
    return -EOPNOTSUPP;
}

static void nv_rs_dmabuf_unpin(struct dma_buf_attachment *attachment)
{
}

static const struct dma_buf_ops nv_rs_dmabuf_ops = {
    .attach = nv_rs_dmabuf_attach,
    .pin = nv_rs_dmabuf_pin,
    .unpin = nv_rs_dmabuf_unpin,
    .detach = nv_rs_dmabuf_detach,
    .map_dma_buf = nv_rs_dmabuf_map,
    .unmap_dma_buf = nv_rs_dmabuf_unmap,
    .mmap = nv_rs_dmabuf_mmap,
    .release = nv_rs_dmabuf_release,
};

/* Validate a batch of extents against the bytes the dma-buf still has room for; returns its size
 * or 0 when it does not fit. */
static u64 nv_rs_dmabuf_batch_size(const struct nv_rs_dmabuf_extent *extents, u32 num_extents,
                                   u64 room)
{
    u64 batch = 0;
    u32 i;

    for (i = 0; i < num_extents; i++) {
        if (extents[i].size == 0 || (extents[i].size & (PAGE_SIZE - 1)) ||
            (extents[i].bar1_phys & (PAGE_SIZE - 1)) || extents[i].size > room - batch)
            return 0;
        batch += extents[i].size;
    }
    return batch;
}

/* Make room for `more` extents after the filled ones. */
static int nv_rs_dmabuf_reserve_extents(struct nv_rs_dmabuf_priv *priv, u32 more)
{
    struct nv_rs_dmabuf_extent *grown;
    u32 cap;

    /* the whole dma-buf, not only one call's batch: appends would otherwise grow it unbounded */
    if (more > NV_RS_DMABUF_MAX_EXTENTS - priv->num_extents)
        return -EINVAL;
    if (priv->num_extents + more <= priv->cap_extents)
        return 0;
    cap = min_t(u32, max_t(u32, priv->num_extents + more, priv->cap_extents * 2),
                NV_RS_DMABUF_MAX_EXTENTS);
    grown = kvmalloc_array(cap, sizeof(*grown), GFP_KERNEL_ACCOUNT);
    if (!grown)
        return -ENOMEM;
    if (priv->num_extents)
        memcpy(grown, priv->extents, (size_t)priv->num_extents * sizeof(*grown));
    kvfree(priv->extents);
    priv->extents = grown;
    priv->cap_extents = cap;
    return 0;
}

/* Room for `more` pins after the filled ones. The array grows with the objects actually
 * appended, not to the declared total up front: an export left incomplete holds only what it
 * was given. Charged to the caller's memory cgroup, as the extents are. */
static int nv_rs_dmabuf_reserve_pins(struct nv_rs_dmabuf_priv *priv, u32 more)
{
    struct nv_rs_dmabuf_pin *grown;
    u32 cap;

    if (more > priv->total_objects - priv->filled_objects)
        return -EINVAL;
    if (priv->filled_objects + more <= priv->cap_pins)
        return 0;
    cap = min_t(u32, max_t(u32, priv->filled_objects + more, priv->cap_pins * 2),
                priv->total_objects);
    grown = kvmalloc_array(cap, sizeof(*grown), GFP_KERNEL_ACCOUNT);
    if (!grown)
        return -ENOMEM;
    if (priv->filled_objects)
        memcpy(grown, priv->pins, (size_t)priv->filled_objects * sizeof(*grown));
    kvfree(priv->pins);
    priv->pins = grown;
    priv->cap_pins = cap;
    return 0;
}

static bool nv_rs_dmabuf_pins_have_dyn_bar1(const struct nv_rs_dmabuf_pin *pins, u32 num_pins)
{
    u32 i;

    if (!pins)
        return false;
    for (i = 0; i < num_pins; i++) {
        if (pins[i].dyn_bar1_cookie != 0 ||
            pins[i].bar1_deferred == NV_RS_DMABUF_BAR1_DEFERRED_DYNAMIC)
            return true;
    }
    return false;
}

static bool nv_rs_dmabuf_pins_have_runtime_bar1(const struct nv_rs_dmabuf_pin *pins, u32 num_pins)
{
    u32 i;

    if (!pins)
        return false;
    for (i = 0; i < num_pins; i++) {
        if (pins[i].runtime_bar1)
            return true;
    }
    return false;
}

/* True while the GPU's pre-GSP runtime BAR1 identity window is published. */
static bool nv_rs_dmabuf_runtime_static_live(struct pci_dev *pdev)
{
    u64 static_limit = 0;

    return nv_rs_rmapi_pdev_bar1_static_limit(pdev, &static_limit) && static_limit != 0;
}

/* The extents of one dma-buf are all VRAM offsets or all bus addresses: a VRAM offset taken for a bus address
 * would hand out system memory. */
static bool nv_rs_dmabuf_pins_deferred_is(const struct nv_rs_dmabuf_pin *pins, u32 num_pins,
                                          bool deferred)
{
    u32 i;

    for (i = 0; i < num_pins; i++) {
        if ((pins[i].bar1_deferred != NV_RS_DMABUF_BAR1_PLACED) != deferred)
            return false;
    }
    return true;
}

/* Lock order: mmap_lock -> dma_resv -> nv_rs_rmapi_lock -> priv->lock. An importer maps and
 * unmaps with the reservation held; .mmap and VMA close run under mmap_lock.
 * stock divergence SD-34: a CPU mmap places the export and holds it, not only an importer map. */

/* Releases a deferred BAR1 placement. With nv_rs_rmapi_lock and priv->lock held. */
static void nv_rs_dmabuf_bar1_release_locked(struct nv_rs_dmabuf_priv *priv)
{
    if (!priv->placed)
        return;
    nv_rs_rmapi_dmabuf_bar1_unmap(priv->gpu_id, priv->bar1_cookie);
    kvfree(priv->placed);
    priv->placed = NULL;
    priv->num_placed = 0;
    priv->bar1_cookie = 0;
}

/* Places a deferred export into BAR1 on the first hold. Later holds reuse that placement.
 * With nv_rs_rmapi_lock and priv->lock held. */
static int nv_rs_dmabuf_bar1_get_locked(struct nv_rs_dmabuf_priv *priv)
{
    struct nv_rs_dmabuf_range *vram;
    struct nv_rs_dmabuf_range *bar1;
    struct nv_rs_dmabuf_extent *placed;
    resource_size_t bar1_start, bar1_len;
    u64 cookie = 0;
    u32 n = 0, cap, i;
    u32 st;

    if (!priv->bar1_deferred)
        return 0;
    if (priv->bar1_holds) {
        if (priv->bar1_holds == U32_MAX)
            return -EOVERFLOW;
        priv->bar1_holds++;
        return 0;
    }
    if (!priv->pdev || !pci_device_is_present(priv->pdev))
        return -ENODEV;
    bar1_start = pci_resource_start(priv->pdev, nv_rs_pci_bar_index(priv->pdev, 1));
    bar1_len = pci_resource_len(priv->pdev, nv_rs_pci_bar_index(priv->pdev, 1));
    if (!bar1_start)
        return -ENODEV;

    vram = kvmalloc_array(priv->num_extents, sizeof(*vram), GFP_KERNEL);
    if (!vram)
        return -ENOMEM;
    for (i = 0; i < priv->num_extents; i++) {
        vram[i].bar1_offset = (u64)priv->extents[i].bar1_phys;
        vram[i].size = priv->extents[i].size;
    }

    cap = priv->num_extents;
    for (;;) {
        bar1 = kvmalloc_array(cap, sizeof(*bar1), GFP_KERNEL);
        if (!bar1) {
            kvfree(vram);
            return -ENOMEM;
        }
        st = nv_rs_rmapi_dmabuf_bar1_map(priv->gpu_id, vram, priv->num_extents, bar1, cap,
                                         &cookie, &n);
        if (st != 0x00000002u)
            break;
        kvfree(bar1);
        if (n <= cap || n > NV_RS_DMABUF_MAX_EXTENTS) {
            kvfree(vram);
            return -EOPNOTSUPP;
        }
        cap = n;
    }
    kvfree(vram);
    if (st == 0x00000051u) {
        kvfree(bar1);
        return -ENOMEM;
    }
    if (st == 0x0000001au) {
        kvfree(bar1);
        return -ENOSPC;
    }
    if (st == 0x00000056u) {
        kvfree(bar1);
        return -ENODEV;
    }
    if (st != 0) {
        kvfree(bar1);
        return -EIO;
    }

    placed = kvmalloc_array(n, sizeof(*placed), GFP_KERNEL);
    if (!placed) {
        nv_rs_rmapi_dmabuf_bar1_unmap(priv->gpu_id, cookie);
        kvfree(bar1);
        return -ENOMEM;
    }
    for (i = 0; i < n; i++) {
        if ((bar1[i].bar1_offset & (PAGE_SIZE - 1)) || bar1[i].bar1_offset >= (u64)bar1_len ||
            bar1[i].size > (u64)bar1_len - bar1[i].bar1_offset) {
            nv_rs_rmapi_dmabuf_bar1_unmap(priv->gpu_id, cookie);
            kvfree(placed);
            kvfree(bar1);
            return -EIO;
        }
        placed[i].bar1_phys = bar1_start + (resource_size_t)bar1[i].bar1_offset;
        placed[i].size = bar1[i].size;
    }
    kvfree(bar1);
    priv->placed = placed;
    priv->num_placed = n;
    priv->bar1_cookie = cookie;
    priv->bar1_holds = 1;
    return 0;
}

static void nv_rs_dmabuf_bar1_put_locked(struct nv_rs_dmabuf_priv *priv)
{
    if (!priv->bar1_deferred || WARN_ON_ONCE(!priv->bar1_holds))
        return;
    if (--priv->bar1_holds == 0)
        nv_rs_dmabuf_bar1_release_locked(priv);
}

static const struct nv_rs_dmabuf_extent *nv_rs_dmabuf_map_extents(const struct nv_rs_dmabuf_priv *priv,
                                                                  u32 *num)
{
    if (priv->bar1_deferred) {
        *num = priv->num_placed;
        return priv->placed;
    }
    *num = priv->num_extents;
    return priv->extents;
}

/* pins == NULL is the raw BAR1 export (no RM memory, one object). */
static bool nv_rs_dmabuf_removing_locked_reason(struct pci_dev *pdev, u32 reason_mask)
{
    struct nv_rs_dmabuf_removal *r;

    lockdep_assert_held(&nv_rs_dmabuf_list_lock);
    if (nv_rs_dmabuf_pdev_blocked_reason(pdev, reason_mask))
        return true;
    list_for_each_entry(r, &nv_rs_dmabuf_removals, list) {
        if (r->pdev == pdev)
            return true;
    }
    return false;
}

enum nv_rs_dmabuf_revoke_scope {
    NV_RS_DMABUF_REVOKE_ALL = 0,
    NV_RS_DMABUF_REVOKE_DYN_BAR1,
    NV_RS_DMABUF_REVOKE_BAR1_ABOVE,
};

static bool nv_rs_dmabuf_removing_locked(struct pci_dev *pdev)
{
    return nv_rs_dmabuf_removing_locked_reason(pdev, NV_RS_DMABUF_BLOCK_ALL);
}

/* Whether a BAR1 address of the export lies outside the static window [0, static_end). A deferred
 * export without a hold has none: its next map places it by the border of that time. A hold with a
 * cookie reaches into the dynamic window by design; the runtime stop revokes it. With priv->lock
 * held. */
static bool nv_rs_dmabuf_bar1_above_locked(const struct nv_rs_dmabuf_priv *priv,
                                           resource_size_t bar1_start,
                                           u64 static_end)
{
    const struct nv_rs_dmabuf_extent *extents;
    u32 num = 0, i;

    if (priv->has_dyn_bar1 || priv->bar1_cookie)
        return false;
    extents = nv_rs_dmabuf_map_extents(priv, &num);
    if (!extents)
        return false;
    if (!bar1_start)
        return true;
    for (i = 0; i < num; i++) {
        u64 phys = (u64)extents[i].bar1_phys;
        u64 off;

        if (phys < (u64)bar1_start)
            return true;
        off = phys - (u64)bar1_start;
        if (off >= static_end || extents[i].size > static_end - off)
            return true;
    }
    return false;
}

static bool nv_rs_dmabuf_matches_revoke(struct nv_rs_dmabuf_priv *priv,
                                        struct pci_dev *pdev,
                                        enum nv_rs_dmabuf_revoke_scope scope,
                                        resource_size_t bar1_start,
                                        u64 static_end)
{
    bool match = false;

    if (priv->pdev != pdev)
        return false;
    /* A map or its release changes the placement under priv->lock. */
    mutex_lock(&priv->lock);
    switch (scope) {
    case NV_RS_DMABUF_REVOKE_ALL:
        match = true;
        break;
    case NV_RS_DMABUF_REVOKE_DYN_BAR1:
        /* An export that was all static when it was created is placed in the dynamic window if the
         * border has moved below it since: then only the cookie tells. A pin in the pre-GSP
         * runtime BAR1 identity window is retired with the runtime, so it revokes here too
         * (stock divergence SD-5159). */
        match = priv->has_dyn_bar1 || priv->bar1_cookie || priv->has_runtime_bar1;
        break;
    case NV_RS_DMABUF_REVOKE_BAR1_ABOVE:
        match = nv_rs_dmabuf_bar1_above_locked(priv, bar1_start, static_end);
        break;
    }
    mutex_unlock(&priv->lock);
    return match;
}

static struct dma_buf *nv_rs_dmabuf_create_internal(
    struct pci_dev *pdev,
    u64 owner,
    u32 h_client,
    u32 gpu_id,
    u32 total_objects,
    u64 total_size,
    bool allow_mmap,
    const struct nv_rs_dmabuf_extent *extents,
    u32 num_extents,
    const struct nv_rs_dmabuf_pin *pins,
    u32 num_pins)
{
    DEFINE_DMA_BUF_EXPORT_INFO(exp_info);
    struct nv_rs_dmabuf_priv *priv;
    struct dma_buf *dmabuf;
    u64 batch_size;
    bool has_dyn_bar1;
    int error;
    bool has_runtime_bar1;

    if (!pins)
        num_pins = total_objects;
    if (!pdev || !extents || total_objects == 0 ||
        total_objects > NV_RS_DMABUF_MAX_OBJECTS ||
        num_extents == 0 || num_pins == 0 || num_pins > total_objects ||
        total_size == 0 || (total_size & (PAGE_SIZE - 1)))
        return ERR_PTR(-EINVAL);
    if (pins && !nv_rs_dmabuf_pins_deferred_is(pins, num_pins, pins[0].bar1_deferred != 0))
        return ERR_PTR(-EINVAL);

    batch_size = nv_rs_dmabuf_batch_size(extents, num_extents, total_size);
    if (batch_size == 0 || (num_pins == total_objects && batch_size != total_size))
        return ERR_PTR(-EINVAL);

    priv = kzalloc(sizeof(*priv), GFP_KERNEL_ACCOUNT);
    if (!priv)
        return ERR_PTR(-ENOMEM);
    INIT_LIST_HEAD(&priv->list);
    INIT_LIST_HEAD(&priv->put_link);
    mutex_init(&priv->lock);
    init_waitqueue_head(&priv->unmap_wq);
    if (nv_rs_dmabuf_reserve_extents(priv, num_extents))
        goto err_free;
    if (pins) {
        priv->total_objects = total_objects;
        if (nv_rs_dmabuf_reserve_pins(priv, num_pins))
            goto err_free;
        memcpy(priv->pins, pins, (size_t)num_pins * sizeof(*pins));
    }

    priv->pdev = pci_dev_get(pdev);
    priv->owner = owner;
    priv->h_client = h_client;
    priv->gpu_id = gpu_id;
    priv->total_objects = total_objects;
    priv->filled_objects = num_pins;
    priv->total_size = total_size;
    priv->filled_size = batch_size;
    priv->allow_mmap = allow_mmap;
    has_dyn_bar1 = nv_rs_dmabuf_pins_have_dyn_bar1(pins, num_pins);
    has_runtime_bar1 = nv_rs_dmabuf_pins_have_runtime_bar1(pins, num_pins);
    priv->has_dyn_bar1 = has_dyn_bar1;
    priv->bar1_deferred = pins && pins[0].bar1_deferred;
    priv->has_runtime_bar1 = has_runtime_bar1;
    memcpy(priv->extents, extents, (size_t)num_extents * sizeof(*extents));
    priv->num_extents = num_extents;

    exp_info.ops = &nv_rs_dmabuf_ops;
    exp_info.size = total_size;
    exp_info.flags = O_RDWR | O_CLOEXEC;
    exp_info.priv = priv;

    /* Held from the removal/runtime-live/static-limit check to the list insertion: a removal,
     * dynamic-BAR1 runtime revoke, or hybrid static-limit publication either already closed
     * admission (refused here) or runs later and finds the dma-buf listed. */
    mutex_lock(&nv_rs_dmabuf_list_lock);
    if (nv_rs_dmabuf_removing_locked(pdev) ||
        (has_dyn_bar1 && !nv_rs_rmapi_dyn_bar1_is_live(gpu_id)) ||
        (has_runtime_bar1 && !nv_rs_dmabuf_runtime_static_live(pdev))) {
        mutex_unlock(&nv_rs_dmabuf_list_lock);
        /* the pins go back to the caller */
        nv_rs_dmabuf_free_priv(priv);
        return ERR_PTR(-ENODEV);
    }
    if (!pins) {
        u64 static_limit = 0;

        if (nv_rs_rmapi_pdev_bar1_static_limit(pdev, &static_limit)) {
            resource_size_t bar1_start =
                pci_resource_start(pdev, nv_rs_pci_bar_index(pdev, 1));
            bool above;

            mutex_lock(&priv->lock);
            above = nv_rs_dmabuf_bar1_above_locked(priv, bar1_start, static_limit);
            mutex_unlock(&priv->lock);
            if (above) {
                mutex_unlock(&nv_rs_dmabuf_list_lock);
                nv_rs_dmabuf_free_priv(priv);
                return ERR_PTR(-ERANGE);
            }
        }
    }
    /* Taken and, if the export fails, given back under the list lock, as in the release. */
    error = nv_rs_dmabuf_pm_hold(priv);
    if (error) {
        mutex_unlock(&nv_rs_dmabuf_list_lock);
        nv_rs_dmabuf_free_priv(priv);
        return ERR_PTR(error);
    }
    dmabuf = dma_buf_export(&exp_info);
    if (IS_ERR(dmabuf)) {
        nv_rs_dmabuf_pm_drop(priv);
        mutex_unlock(&nv_rs_dmabuf_list_lock);
        nv_rs_dmabuf_free_priv(priv);
        return dmabuf;
    }

    priv->dmabuf = dmabuf;
    priv->export_seq = (u64)atomic64_inc_return(&nv_rs_dmabuf_export_seq);
    atomic_inc(&nv_rs_dmabuf_live_count);
    list_add_tail(&priv->list, &nv_rs_dmabuf_list);
    mutex_unlock(&nv_rs_dmabuf_list_lock);
    return dmabuf;

err_free:
    kvfree(priv->pins);
    kvfree(priv->extents);
    mutex_destroy(&priv->lock);
    kfree(priv);
    return ERR_PTR(-ENOMEM);
}

struct dma_buf *nv_rs_dmabuf_export_create(struct pci_dev *pdev,
                                           u64 owner,
                                           u32 h_client,
                                           u32 gpu_id,
                                           u32 total_objects,
                                           u64 total_size,
                                           bool allow_mmap,
                                           const struct nv_rs_dmabuf_extent *extents,
                                           u32 num_extents,
                                           const struct nv_rs_dmabuf_pin *pins,
                                           u32 num_pins)
{
    if (!pins)
        return ERR_PTR(-EINVAL);
    return nv_rs_dmabuf_create_internal(pdev, owner, h_client, gpu_id, total_objects,
                                        total_size, allow_mmap, extents, num_extents, pins,
                                        num_pins);
}

int nv_rs_dmabuf_reserve_fd(struct nv_rs_dmabuf_pending *pending, struct dma_buf *dmabuf)
{
    int fd = get_unused_fd_flags(O_CLOEXEC);

    if (fd < 0) {
        dma_buf_put(dmabuf);
        return fd;
    }
    pending->dmabuf = dmabuf;
    pending->fd = fd;
    return fd;
}

void nv_rs_dmabuf_publish_fd(struct nv_rs_dmabuf_pending *pending, bool delivered)
{
    if (!pending->dmabuf)
        return;
    if (delivered) {
        fd_install(pending->fd, pending->dmabuf->file);
    } else {
        put_unused_fd(pending->fd);
        dma_buf_put(pending->dmabuf);
    }
    pending->dmabuf = NULL;
}

int nv_rs_dmabuf_export_append_fd(int fd,
                                  u64 owner,
                                  u32 h_client,
                                  u32 gpu_id,
                                  u32 total_objects,
                                  u32 index,
                                  const struct nv_rs_dmabuf_extent *extents,
                                  u32 num_extents,
                                  const struct nv_rs_dmabuf_pin *pins,
                                  u32 num_pins)
{
    struct dma_buf *dmabuf;
    struct nv_rs_dmabuf_priv *priv;
    u64 batch_size;
    bool batch_has_dyn;
    bool batch_has_runtime;
    bool list_locked = false;
    int ret = 0;

    if (fd < 0 || !extents || num_extents == 0 || !pins || num_pins == 0)
        return -EINVAL;

    dmabuf = dma_buf_get(fd);
    if (IS_ERR(dmabuf))
        return PTR_ERR(dmabuf);

    if (dmabuf->ops != &nv_rs_dmabuf_ops || !dmabuf->priv) {
        dma_buf_put(dmabuf);
        return -EINVAL;
    }

    batch_has_dyn = nv_rs_dmabuf_pins_have_dyn_bar1(pins, num_pins);
    batch_has_runtime = nv_rs_dmabuf_pins_have_runtime_bar1(pins, num_pins);
    priv = dmabuf->priv;
    if (batch_has_dyn || batch_has_runtime) {
        mutex_lock(&nv_rs_dmabuf_list_lock);
        list_locked = true;
    }
    mutex_lock(&priv->lock);
    if (priv->revoked || priv->peer_suspended || priv->suspended ||
        nv_rs_dmabuf_pdev_blocked(priv->pdev) ||
        (batch_has_dyn && !nv_rs_rmapi_dyn_bar1_is_live(gpu_id)) ||
        ((batch_has_runtime || priv->has_runtime_bar1) &&
         !nv_rs_dmabuf_runtime_static_live(priv->pdev))) {
        ret = -ENODEV;
        goto out_unlock;
    }
    if (!priv->pins || priv->owner != owner || priv->h_client != h_client ||
        priv->gpu_id != gpu_id || priv->total_objects != total_objects ||
        index != priv->filled_objects ||
        num_pins > priv->total_objects - priv->filled_objects ||
        !nv_rs_dmabuf_pins_deferred_is(pins, num_pins, priv->bar1_deferred)) {
        ret = -EINVAL;
        goto out_unlock;
    }

    batch_size = nv_rs_dmabuf_batch_size(extents, num_extents,
                                         priv->total_size - priv->filled_size);
    if (batch_size == 0 ||
        (priv->filled_objects + num_pins == priv->total_objects &&
         priv->filled_size + batch_size != priv->total_size)) {
        ret = -EINVAL;
        goto out_unlock;
    }
    ret = nv_rs_dmabuf_reserve_extents(priv, num_extents);
    if (ret)
        goto out_unlock;
    ret = nv_rs_dmabuf_reserve_pins(priv, num_pins);
    if (ret)
        goto out_unlock;

    /* Publish has_dyn_bar1 / has_runtime_bar1 only after all fallible reservations succeed,
     * while still holding list_lock -> priv->lock so a failed append leaves a static-only
     * export intact and a committed runtime append cannot escape a concurrent runtime revoke
     * scan. */
    if (batch_has_dyn)
        priv->has_dyn_bar1 = true;
    if (batch_has_runtime)
        priv->has_runtime_bar1 = true;

    memcpy(&priv->extents[priv->num_extents], extents, (size_t)num_extents * sizeof(*extents));
    priv->num_extents += num_extents;
    memcpy(&priv->pins[index], pins, (size_t)num_pins * sizeof(*pins));
    priv->filled_objects += num_pins;
    priv->filled_size += batch_size;

out_unlock:
    mutex_unlock(&priv->lock);
    if (list_locked)
        mutex_unlock(&nv_rs_dmabuf_list_lock);
    dma_buf_put(dmabuf);
    return ret;
}

/* dma_buf_invalidate_mappings() returning does not mean the importers stopped (see its
 * kernel-doc): wait until the fences on the reservation object retire, then until every
 * mapping has been unmapped. Only revocable importers can attach, and they unmap in bounded
 * time after the invalidation; the NVMe dma-buf I/O path has already drained its I/O and
 * unmapped when the invalidation returns. Map refuses a revoked buffer, so the count only
 * falls. */
static void nv_rs_dmabuf_zap_cpu_mappings(struct nv_rs_dmabuf_priv *priv)
{
    struct dma_buf *dmabuf = priv ? priv->dmabuf : NULL;

    if (!dmabuf || !dmabuf->file || !dmabuf->file->f_mapping)
        return;
    unmap_mapping_range(dmabuf->file->f_mapping,
                        priv->mmap_size ? priv->mmap_offset : 0,
                        priv->mmap_size, 1);
}

static long nv_rs_dmabuf_resv_wait(struct dma_buf *dmabuf, long timeout)
{
#ifdef NV_RS_HAVE_DMA_RESV_USAGE
    return dma_resv_wait_timeout(dmabuf->resv, DMA_RESV_USAGE_BOOKKEEP, false, timeout);
#else
    return dma_resv_wait_timeout(dmabuf->resv, true, false, timeout);
#endif
}

static void nv_rs_dmabuf_wait_idle(struct dma_buf *dmabuf, struct nv_rs_dmabuf_priv *priv)
{
    if (priv && priv->external) {
        /* External PRIME vidmem exports are retried until fully invalidated,
         * fence-drained, and unmapped by nv_rs_ms_cb_remove() immediately below;
         * do not stall RMAPI removal ahead of modeset unregistration. */
        return;
    }
    nv_rs_dmabuf_resv_wait(dmabuf, MAX_SCHEDULE_TIMEOUT);
    if (priv) {
        while (!wait_event_timeout(priv->unmap_wq, READ_ONCE(priv->mapped) == 0, 10 * HZ))
            pr_warn("nvidia_rs: dma-buf revoke: still waiting for %u importer mapping(s) to be unmapped\n",
                    READ_ONCE(priv->mapped));
    }
}

/* Dma-bufs revoked by nv_rs_dmabuf_revoke_all() that still hold pins, each with a reference,
 * until nv_rs_dmabuf_drop_pdev_pins() drops the pins under nv_rs_rmapi_lock. */
static LIST_HEAD(nv_rs_dmabuf_revoked_list);

/* Whether a matching dma-buf over `pdev` is still on the live list. After the revoke's scan
 * only those whose last reference was already going remain: their release has not reached the
 * list yet. */
static bool nv_rs_dmabuf_pdev_listed(struct pci_dev *pdev,
                                     enum nv_rs_dmabuf_revoke_scope scope,
                                     resource_size_t bar1_start,
                                     u64 static_end,
                                     int *seq)
{
    struct nv_rs_dmabuf_priv *priv;
    bool listed = false;

    mutex_lock(&nv_rs_dmabuf_list_lock);
    *seq = atomic_read(&nv_rs_dmabuf_release_seq);
    list_for_each_entry(priv, &nv_rs_dmabuf_list, list) {
        if (nv_rs_dmabuf_matches_revoke(priv, pdev, scope, bar1_start, static_end)) {
            listed = true;
            break;
        }
    }
    mutex_unlock(&nv_rs_dmabuf_list_lock);
    return listed;
}

/* Revokes every matching dma-buf over `pdev` in passes, so that one slow importer does not keep
 * the others reading: first mark them all revoked (attach, map and faults refuse from then on)
 * and zap their CPU mappings, then invalidate their importers (those whose reservation object is
 * free first), and only then wait for each to go idle. One that still holds pins goes on the
 * revoked list with its reference. Admission is already closed before entering (device removal,
 * dyn_bar1_runtime_live=false, or dyn_bar1_static_end published; an export of video memory also
 * needs a started GPU to resolve it, whose window ends where it was published), so a single scan
 * finds them all; one already being released is waited for until its release has queued its pins, which the
 * caller flushes. */
static void nv_rs_dmabuf_revoke_all(struct pci_dev *pdev,
                                    enum nv_rs_dmabuf_revoke_scope scope,
                                    u64 static_end)
{
    struct nv_rs_dmabuf_priv *priv, *tmp;
    resource_size_t bar1_start = 0;
    LIST_HEAD(revoking);
    int seq;

    if (scope == NV_RS_DMABUF_REVOKE_BAR1_ABOVE)
        bar1_start = pci_resource_start(pdev, nv_rs_pci_bar_index(pdev, 1));

    mutex_lock(&nv_rs_dmabuf_revoke_lock);
    if (!atomic_read(&nv_rs_dmabuf_live_count)) {
        mutex_unlock(&nv_rs_dmabuf_revoke_lock);
        return;
    }

    mutex_lock(&nv_rs_dmabuf_list_lock);
    list_for_each_entry_safe(priv, tmp, &nv_rs_dmabuf_list, list) {
        if (!nv_rs_dmabuf_matches_revoke(priv, pdev, scope, bar1_start, static_end))
            continue;
        mutex_lock(&priv->lock);
        priv->revoked = true;
        mutex_unlock(&priv->lock);
        /* A dma-buf with no reference left stays listed until its release takes it off. */
        if (nv_rs_dmabuf_try_get(priv->dmabuf))
            list_move_tail(&priv->list, &revoking);
    }
    mutex_unlock(&nv_rs_dmabuf_list_lock);

    /* Zap CPU mappings (bAllowMmap): a later access faults, sees `revoked` and gets SIGBUS
     * instead of reaching a GPU that is gone. This takes no lock an importer holds. */
    list_for_each_entry(priv, &revoking, list)
        nv_rs_dmabuf_zap_cpu_mappings(priv);
    /* Invalidate the importers' mappings, first of the dma-bufs whose reservation object is
     * free, so that one an importer holds does not delay the others. */
    list_for_each_entry(priv, &revoking, list) {
        struct dma_buf *dmabuf = priv->dmabuf;

        if (!dma_resv_trylock(dmabuf->resv))
            continue;
        nv_rs_dmabuf_invalidate(dmabuf);
        WRITE_ONCE(priv->revoke_invalidated, true);
        dma_resv_unlock(dmabuf->resv);
    }
    {
        unsigned long ext_resv_deadline = jiffies + 5 * HZ;

        list_for_each_entry(priv, &revoking, list) {
            struct dma_buf *dmabuf = priv->dmabuf;

            if (READ_ONCE(priv->revoke_invalidated))
                continue;
            if (priv->external) {
                if (!nv_rs_dmabuf_resv_lock_until(dmabuf->resv, ext_resv_deadline)) {
                    pr_warn("nvidia_rs: dma-buf revoke: timed out locking external export reservation; deferring to bounded modeset drain\n");
                    continue;
                }
            } else {
                dma_resv_lock(dmabuf->resv, NULL);
            }
            nv_rs_dmabuf_invalidate(dmabuf);
            WRITE_ONCE(priv->revoke_invalidated, true);
            dma_resv_unlock(dmabuf->resv);
        }
    }

    /* The references held keep release away from priv->list until the dma_buf_put below. */
    list_for_each_entry_safe(priv, tmp, &revoking, list) {
        struct dma_buf *dmabuf = priv->dmabuf;

        nv_rs_dmabuf_wait_idle(dmabuf, priv);
        /* Importers are drained and mappings revoked; retire the runtime-PM hold now so a
         * lingering revoked dma-buf fd from an old binding cannot block RTD3 after rebind. */
        mutex_lock(&priv->lock);
        nv_rs_dmabuf_pm_drop(priv);
        mutex_unlock(&priv->lock);
        /* Nothing reaches the memory any more: its frames may go with the GPU. */
        mutex_lock(&nv_rs_dmabuf_list_lock);
        list_del_init(&priv->list);
        if (priv->pins && !priv->pins_dropped) {
            list_add_tail(&priv->list, &nv_rs_dmabuf_revoked_list);
            mutex_unlock(&nv_rs_dmabuf_list_lock);
            continue;
        }
        mutex_unlock(&nv_rs_dmabuf_list_lock);
        dma_buf_put(dmabuf);
    }

    while (nv_rs_dmabuf_pdev_listed(pdev, scope, bar1_start, static_end, &seq))
        wait_event(nv_rs_dmabuf_release_wq, atomic_read(&nv_rs_dmabuf_release_seq) != seq);
    mutex_unlock(&nv_rs_dmabuf_revoke_lock);
}

void nv_rs_dmabuf_revoke_pdev(struct pci_dev *pdev, struct nv_rs_dmabuf_removal *removal)
{
    removal->pdev = pdev;
    mutex_lock(&nv_rs_dmabuf_list_lock);
    list_add_tail(&removal->list, &nv_rs_dmabuf_removals);
    mutex_unlock(&nv_rs_dmabuf_list_lock);

    nv_rs_dmabuf_revoke_all(pdev, NV_RS_DMABUF_REVOKE_ALL, 0);
}

void nv_rs_dmabuf_revoke_all_pdev(struct pci_dev *pdev)
{
    if (!pdev)
        return;
    nv_rs_dmabuf_revoke_all(pdev, NV_RS_DMABUF_REVOKE_ALL, 0);
}

void nv_rs_dmabuf_revoke_dyn_bar1(struct pci_dev *pdev)
{
    if (!pdev)
        return;
    nv_rs_dmabuf_revoke_all(pdev, NV_RS_DMABUF_REVOKE_DYN_BAR1, 0);
}

void nv_rs_dmabuf_revoke_bar1_above(struct pci_dev *pdev, u64 static_end)
{
    if (!pdev)
        return;
    nv_rs_dmabuf_revoke_all(pdev, NV_RS_DMABUF_REVOKE_BAR1_ABOVE, static_end);
}

#define NV_RS_DMABUF_STACK_BATCH 32
#define NV_RS_DMABUF_MAX_ALLOC_BATCH 4096U

static struct workqueue_struct *nv_rs_dmabuf_aer_wq;
static bool nv_rs_dmabuf_aer_exiting;

/* Defer potentially final dma_buf_put() calls off bounded AER/PM callers so
 * nv_rs_dmabuf_release() cannot block on nv_rs_dmabuf_list_lock past deadline. */
static DEFINE_SPINLOCK(nv_rs_dmabuf_put_lock);
static LIST_HEAD(nv_rs_dmabuf_put_list);
static void nv_rs_dmabuf_put_work_fn(struct work_struct *work)
{
    (void)work;
    for (;;) {
        struct nv_rs_dmabuf_priv *priv;
        struct dma_buf *dmabuf;
        unsigned int puts;
        unsigned long flags;

        spin_lock_irqsave(&nv_rs_dmabuf_put_lock, flags);
        priv = list_first_entry_or_null(&nv_rs_dmabuf_put_list,
                                        struct nv_rs_dmabuf_priv,
                                        put_link);
        if (!priv) {
            spin_unlock_irqrestore(&nv_rs_dmabuf_put_lock, flags);
            break;
        }
        list_del_init(&priv->put_link);
        dmabuf = priv->dmabuf;
        puts = priv->deferred_puts;
        priv->deferred_puts = 0;
        priv->put_queued = false;
        spin_unlock_irqrestore(&nv_rs_dmabuf_put_lock, flags);

        while (puts--)
            dma_buf_put(dmabuf);
    }
}
static DECLARE_WORK(nv_rs_dmabuf_put_work, nv_rs_dmabuf_put_work_fn);

static void nv_rs_dmabuf_put_dmabuf_deferred(struct nv_rs_dmabuf_priv *priv)
{
    unsigned long flags;
    bool need_queue = false;

    if (!priv)
        return;
    spin_lock_irqsave(&nv_rs_dmabuf_put_lock, flags);
    priv->deferred_puts++;
    if (!priv->put_queued) {
        priv->put_queued = true;
        list_add_tail(&priv->put_link, &nv_rs_dmabuf_put_list);
        need_queue = true;
    }
    spin_unlock_irqrestore(&nv_rs_dmabuf_put_lock, flags);
    if (need_queue)
        schedule_work(&nv_rs_dmabuf_put_work);
}

struct nv_rs_dmabuf_aer_slot {
    struct work_struct work;
    struct pci_dev *pdev;
    u64 max_export_seq;
    bool queued;
};
static struct nv_rs_dmabuf_aer_slot nv_rs_dmabuf_aer_slots[NV_RS_DMABUF_MAX_BLOCKED_PDEVS];
static void nv_rs_dmabuf_aer_fallback_work_fn(struct work_struct *work);
static DECLARE_WORK(nv_rs_dmabuf_aer_fallback_work, nv_rs_dmabuf_aer_fallback_work_fn);

struct nv_rs_dmabuf_batch_entry {
    struct dma_buf *dmabuf;
    struct nv_rs_dmabuf_priv *priv;
};

/* nv_rs_dmabuf_list is strictly appended in ascending export_seq order under
 * nv_rs_dmabuf_list_lock, so advancing cursor_seq yields forward O(N) traversal.
 * Store the registered `priv` alongside `dmabuf` because external DRM PRIME
 * vidmem exports keep `struct drm_gem_object *` in `dmabuf->priv`. */
static size_t nv_rs_dmabuf_collect_batch_locked(struct pci_dev *pdev,
                                                u64 max_export_seq,
                                                u64 *cursor_seq,
                                                bool native_only,
                                                bool skip_invalidated,
                                                struct nv_rs_dmabuf_batch_entry *batch,
                                                size_t cap,
                                                bool *out_more)
{
    struct nv_rs_dmabuf_priv *priv;
    size_t n = 0;

    lockdep_assert_held(&nv_rs_dmabuf_list_lock);
    *out_more = false;
    list_for_each_entry(priv, &nv_rs_dmabuf_list, list) {
        if ((pdev && priv->pdev != pdev) || priv->export_seq > max_export_seq)
            continue;
        if (priv->export_seq <= *cursor_seq)
            continue;
        if (native_only && priv->external)
            continue;
        if (!pdev) {
            u64 disc_seq = 0;
            bool selected = READ_ONCE(priv->revoked) ||
                            (nv_rs_dmabuf_pdev_aer_disconnect_ceiling(priv->pdev, &disc_seq) &&
                             priv->export_seq <= disc_seq);

            if (!selected ||
                (READ_ONCE(priv->aer_zap_done) &&
                 READ_ONCE(priv->revoke_invalidated)))
                continue;
        }
        if (skip_invalidated && READ_ONCE(priv->revoke_invalidated))
            continue;
        if (!nv_rs_dmabuf_try_get(priv->dmabuf))
            continue;
        batch[n].dmabuf = priv->dmabuf;
        batch[n].priv = priv;
        n++;
        *cursor_seq = priv->export_seq;
        if (n == cap) {
            *out_more = true;
            break;
        }
    }
    return n;
}

static struct nv_rs_dmabuf_batch_entry *nv_rs_dmabuf_alloc_batch(
    struct nv_rs_dmabuf_batch_entry *stack_batch,
    size_t *out_cap)
{
    int live = atomic_read(&nv_rs_dmabuf_live_count);
    size_t want;
    struct nv_rs_dmabuf_batch_entry *buf;

    if (live <= NV_RS_DMABUF_STACK_BATCH) {
        *out_cap = NV_RS_DMABUF_STACK_BATCH;
        return stack_batch;
    }
    want = min_t(size_t, (size_t)live + 16U, NV_RS_DMABUF_MAX_ALLOC_BATCH);
    buf = kvmalloc_array(want, sizeof(*buf), GFP_NOWAIT | __GFP_NOWARN);
    if (!buf) {
        *out_cap = NV_RS_DMABUF_STACK_BATCH;
        return stack_batch;
    }
    *out_cap = want;
    return buf;
}

static void nv_rs_dmabuf_aer_drain(struct pci_dev *pdev, u64 max_export_seq)
{
    struct nv_rs_dmabuf_batch_entry stack_batch[NV_RS_DMABUF_STACK_BATCH];
    struct nv_rs_dmabuf_batch_entry *batch;
    size_t cap;
    unsigned long resv_deadline;
    u64 cursor_seq = 0;
    bool more = true;

    if (!atomic_read(&nv_rs_dmabuf_live_count))
        return;

    batch = nv_rs_dmabuf_alloc_batch(stack_batch, &cap);
    resv_deadline = jiffies + 5 * HZ;
    while (more && !READ_ONCE(nv_rs_dmabuf_aer_exiting)) {
        size_t i, n, retry_n = 0;

        mutex_lock(&nv_rs_dmabuf_list_lock);
        n = nv_rs_dmabuf_collect_batch_locked(pdev, max_export_seq, &cursor_seq,
                                              false, true, batch, cap, &more);
        mutex_unlock(&nv_rs_dmabuf_list_lock);
        if (!n)
            break;

        for (i = 0; i < n; i++) {
            struct dma_buf *dmabuf = batch[i].dmabuf;
            struct nv_rs_dmabuf_priv *priv = batch[i].priv;

            if (!READ_ONCE(priv->revoked)) {
                mutex_lock(&priv->lock);
                WRITE_ONCE(priv->revoked, true);
                mutex_unlock(&priv->lock);
            }
            if (!READ_ONCE(priv->aer_zap_done)) {
                nv_rs_dmabuf_zap_cpu_mappings(priv);
                WRITE_ONCE(priv->aer_zap_done, true);
            }
            if (!READ_ONCE(nv_rs_dmabuf_aer_exiting) &&
                nv_rs_dmabuf_resv_lock_until_flag(dmabuf->resv, resv_deadline,
                                                  &nv_rs_dmabuf_aer_exiting)) {
                if (!READ_ONCE(priv->revoke_invalidated)) {
                    nv_rs_dmabuf_invalidate(dmabuf);
                    WRITE_ONCE(priv->revoke_invalidated, true);
                }
                dma_resv_unlock(dmabuf->resv);
                nv_rs_dmabuf_put_dmabuf_deferred(priv);
            } else if (!READ_ONCE(nv_rs_dmabuf_aer_exiting)) {
                batch[retry_n++] = batch[i];
            } else {
                nv_rs_dmabuf_put_dmabuf_deferred(priv);
            }
        }

        if (retry_n && !READ_ONCE(nv_rs_dmabuf_aer_exiting)) {
            unsigned long retry_deadline;

            schedule_timeout_uninterruptible(max_t(unsigned long, 1, msecs_to_jiffies(10)));
            retry_deadline = jiffies + 5 * HZ;
            for (i = 0; i < retry_n; i++) {
                struct dma_buf *dmabuf = batch[i].dmabuf;
                struct nv_rs_dmabuf_priv *priv = batch[i].priv;

                if (!READ_ONCE(nv_rs_dmabuf_aer_exiting) &&
                    nv_rs_dmabuf_resv_lock_until_flag(dmabuf->resv, retry_deadline,
                                                      &nv_rs_dmabuf_aer_exiting)) {
                    if (!READ_ONCE(priv->revoke_invalidated)) {
                        nv_rs_dmabuf_invalidate(dmabuf);
                        WRITE_ONCE(priv->revoke_invalidated, true);
                    }
                    dma_resv_unlock(dmabuf->resv);
                } else {
                    pr_warn("nvidia_rs: dma-buf AER async invalidation timed out locking reservation; deferring to removal\n");
                }
                nv_rs_dmabuf_put_dmabuf_deferred(priv);
            }
        } else {
            for (i = 0; i < retry_n; i++)
                nv_rs_dmabuf_put_dmabuf_deferred(batch[i].priv);
        }
    }
    if (batch != stack_batch)
        kvfree(batch);
}

static void nv_rs_dmabuf_aer_fallback_work_fn(struct work_struct *work)
{
    (void)work;
    nv_rs_dmabuf_aer_drain(NULL, U64_MAX);
}

static void nv_rs_dmabuf_aer_work_fn(struct work_struct *work)
{
    struct nv_rs_dmabuf_aer_slot *slot =
        container_of(work, struct nv_rs_dmabuf_aer_slot, work);
    unsigned long flags;
    struct pci_dev *pdev;
    u64 max_export_seq;

    spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
    pdev = slot->pdev;
    max_export_seq = slot->max_export_seq;
    slot->pdev = NULL;
    slot->max_export_seq = 0;
    slot->queued = false;
    spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);

    if (!pdev)
        return;

    nv_rs_dmabuf_aer_drain(pdev, max_export_seq);
    pci_dev_put(pdev);
}

struct nv_rs_dmabuf_pm_restore_slot {
    struct work_struct work;
    struct pci_dev *pdev;
    u64 pm_gen;
    bool queued;
};
static struct nv_rs_dmabuf_pm_restore_slot
    nv_rs_dmabuf_pm_restore_slots[NV_RS_DMABUF_MAX_BLOCKED_PDEVS];
static struct nv_rs_dmabuf_pm_restore_slot
    nv_rs_dmabuf_rt_restore_slots[NV_RS_DMABUF_MAX_BLOCKED_PDEVS];

static void nv_rs_dmabuf_restore_pm_gen(struct pci_dev *pdev, u64 expected_pm_gen,
                                        bool has_deadline, unsigned long deadline);
static bool nv_rs_dmabuf_restore_runtime_gen_impl(struct pci_dev *pdev, u64 expected_rt_gen,
                                                  bool has_deadline, unsigned long deadline,
                                                  bool is_failure_rollback);

static void nv_rs_dmabuf_rt_restore_work_fn(struct work_struct *work)
{
    struct nv_rs_dmabuf_pm_restore_slot *slot =
        container_of(work, struct nv_rs_dmabuf_pm_restore_slot, work);
    struct pci_dev *pdev;
    unsigned long flags;
    u64 rt_gen;

    spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
    pdev = slot->pdev;
    rt_gen = slot->pm_gen;
    if (!pdev) {
        slot->pm_gen = 0;
        slot->queued = false;
        spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
        return;
    }
    spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);

    /* Keep the slot bound to `pdev` until restore completes so another GPU
     * cannot enqueue onto this still-running work item and stall behind it. */
    for (;;) {
        (void)nv_rs_dmabuf_restore_runtime_gen_impl(pdev, rt_gen, false, 0, true);
        spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
        if (slot->pm_gen > rt_gen) {
            rt_gen = slot->pm_gen;
            spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
            continue;
        }
        slot->pdev = NULL;
        slot->pm_gen = 0;
        slot->queued = false;
        spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
        break;
    }
    pci_dev_put(pdev);
}

static void nv_rs_dmabuf_pm_restore_work_fn(struct work_struct *work)
{
    struct nv_rs_dmabuf_pm_restore_slot *slot =
        container_of(work, struct nv_rs_dmabuf_pm_restore_slot, work);
    struct pci_dev *pdev;
    unsigned long flags;
    u64 pm_gen;

    spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
    pdev = slot->pdev;
    pm_gen = slot->pm_gen;
    slot->pdev = NULL;
    slot->pm_gen = 0;
    slot->queued = false;
    spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);

    if (!pdev)
        return;

    nv_rs_dmabuf_restore_pm_gen(pdev, pm_gen, false, 0);
    pci_dev_put(pdev);
}

int nv_rs_dmabuf_aer_init(void)
{
    unsigned long flags;
    unsigned int i;

    if (!nv_rs_dmabuf_aer_wq) {
        nv_rs_dmabuf_aer_wq = alloc_workqueue("nv_rs_dmabuf_aer", WQ_UNBOUND, 0);
        if (!nv_rs_dmabuf_aer_wq)
            return -ENOMEM;
    }
    spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
    nv_rs_dmabuf_aer_exiting = false;
    for (i = 0; i < NV_RS_DMABUF_MAX_BLOCKED_PDEVS; i++) {
        INIT_WORK(&nv_rs_dmabuf_aer_slots[i].work, nv_rs_dmabuf_aer_work_fn);
        nv_rs_dmabuf_aer_slots[i].pdev = NULL;
        nv_rs_dmabuf_aer_slots[i].max_export_seq = 0;
        nv_rs_dmabuf_aer_slots[i].queued = false;
        INIT_WORK(&nv_rs_dmabuf_pm_restore_slots[i].work, nv_rs_dmabuf_pm_restore_work_fn);
        nv_rs_dmabuf_pm_restore_slots[i].pdev = NULL;
        nv_rs_dmabuf_pm_restore_slots[i].pm_gen = 0;
        nv_rs_dmabuf_pm_restore_slots[i].queued = false;
        INIT_WORK(&nv_rs_dmabuf_rt_restore_slots[i].work, nv_rs_dmabuf_rt_restore_work_fn);
        nv_rs_dmabuf_rt_restore_slots[i].pdev = NULL;
        nv_rs_dmabuf_rt_restore_slots[i].pm_gen = 0;
        nv_rs_dmabuf_rt_restore_slots[i].queued = false;
    }
    spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
    return 0;
}

/* Non-blocking invalidation for AER timeout / perm-failure DISCONNECT exits: uses
 * mutex_trylock on both nv_rs_dmabuf_list_lock and priv->lock to mark uncontended
 * exports revoked without blocking, then defers all CPU mapping zaps
 * (unmap_mapping_range / i_mmap_lock_write) and importer move_notify / drain callbacks
 * to the preallocated work slot bound to max_export_seq so PCI recovery receives
 * PCI_ERS_RESULT_DISCONNECT without stalling behind VMA or export locks. */
void nv_rs_dmabuf_invalidate_pdev_nowait(struct pci_dev *pdev)
{
    unsigned long flags;
    unsigned int i;
    u64 max_export_seq;
    bool queued = false;

    if (!pdev || !atomic_read(&nv_rs_dmabuf_live_count))
        return;

    if (mutex_trylock(&nv_rs_dmabuf_list_lock)) {
        struct nv_rs_dmabuf_priv *priv;

        list_for_each_entry(priv, &nv_rs_dmabuf_list, list) {
            if (priv->pdev != pdev)
                continue;
            if (!mutex_trylock(&priv->lock))
                continue;
            WRITE_ONCE(priv->revoked, true);
            mutex_unlock(&priv->lock);
        }
        mutex_unlock(&nv_rs_dmabuf_list_lock);
    }

    max_export_seq = (u64)atomic64_read(&nv_rs_dmabuf_export_seq);
    spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
    if (!nv_rs_dmabuf_aer_exiting) {
        /* Record the initiating device and sequence ceiling before queuing on either
         * path so native VM faults fail closed immediately even when priv->lock is
         * contended, and fallback drain never revokes exports on a healthy peer GPU. */
        nv_rs_dmabuf_mark_aer_disconnect_locked(pdev, max_export_seq);
        if (nv_rs_dmabuf_aer_wq) {
            int free_slot = -1;

            for (i = 0; i < NV_RS_DMABUF_MAX_BLOCKED_PDEVS; i++) {
                struct nv_rs_dmabuf_aer_slot *s = &nv_rs_dmabuf_aer_slots[i];

                if (s->queued && s->pdev == pdev) {
                    if (max_export_seq > s->max_export_seq)
                        s->max_export_seq = max_export_seq;
                    queued = true;
                    break;
                }
                if (free_slot < 0 && !s->queued && !s->pdev)
                    free_slot = (int)i;
            }
            if (!queued && free_slot >= 0) {
                struct nv_rs_dmabuf_aer_slot *s = &nv_rs_dmabuf_aer_slots[free_slot];

                s->pdev = pci_dev_get(pdev);
                s->max_export_seq = max_export_seq;
                s->queued = true;
                queue_work(nv_rs_dmabuf_aer_wq, &s->work);
                queued = true;
            }
        }
        if (!queued) {
            schedule_work(&nv_rs_dmabuf_aer_fallback_work);
        }
    }
    spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);

    if (!queued)
        pr_warn("nvidia_rs: dma-buf AER async invalidation queue unavailable; scheduled fallback zap work\n");
}

/* Bounded synchronous drain of native (!external) BAR1 dma-buf exports before AER
 * votes PCI_ERS_RESULT_NEED_RESET (`permanent == true`) or live-GPU PM suspend commits
 * (`permanent == false`). Uses bounded lock waits on both nv_rs_dmabuf_list_lock and
 * priv->lock (outside list_lock) and forward O(N) batching. Returns -EBUSY if any
 * lock wait or export drain fails to complete before `deadline`. */
int nv_rs_dmabuf_quiesce_pdev_bounded(struct pci_dev *pdev, unsigned long deadline,
                                      bool permanent)
{
    struct nv_rs_dmabuf_batch_entry stack_batch[NV_RS_DMABUF_STACK_BATCH];
    struct nv_rs_dmabuf_batch_entry *batch;
    size_t cap;
    u64 cursor_seq = 0;
    bool more = true;
    int ret = 0;

    if (!pdev || !atomic_read(&nv_rs_dmabuf_live_count))
        return 0;

    batch = nv_rs_dmabuf_alloc_batch(stack_batch, &cap);
    while (more) {
        size_t i, n;

        if (!time_after(deadline, jiffies) ||
            !nv_rs_dmabuf_mutex_lock_until(&nv_rs_dmabuf_list_lock, deadline)) {
            ret = -EBUSY;
            break;
        }
        n = nv_rs_dmabuf_collect_batch_locked(pdev, U64_MAX, &cursor_seq,
                                              true, false, batch, cap, &more);
        mutex_unlock(&nv_rs_dmabuf_list_lock);
        if (!n)
            break;

        for (i = 0; i < n; i++) {
            struct dma_buf *dmabuf = batch[i].dmabuf;
            struct nv_rs_dmabuf_priv *priv = batch[i].priv;
            bool had_peer;
            unsigned long rem;
            long fence_rc;
            bool fences_done;

            if (!time_after(deadline, jiffies) ||
                !nv_rs_dmabuf_mutex_lock_until(&priv->lock, deadline)) {
                ret = -EBUSY;
                nv_rs_dmabuf_put_dmabuf_deferred(priv);
                continue;
            }
            if (permanent) {
                WRITE_ONCE(priv->revoked, true);
                WRITE_ONCE(priv->peer_suspended, false);
                WRITE_ONCE(priv->suspended, false);
            } else if (!priv->revoked) {
                WRITE_ONCE(priv->peer_suspended, true);
            }
            had_peer = priv->peer_mapped || READ_ONCE(priv->mapped) > 0;
            mutex_unlock(&priv->lock);

            if (permanent) {
                if (nv_rs_dmabuf_zap_cpu_mappings_bounded(dmabuf, priv, deadline, true)) {
                    ret = -EBUSY;
                    nv_rs_dmabuf_put_dmabuf_deferred(priv);
                    continue;
                }
            } else if (!had_peer && nv_rs_dmabuf_resv_wait(dmabuf, 0) > 0) {
                nv_rs_dmabuf_put_dmabuf_deferred(priv);
                continue;
            }

            if (nv_rs_dmabuf_invalidate_bounded(dmabuf, priv, deadline, permanent)) {
                ret = -EBUSY;
                nv_rs_dmabuf_put_dmabuf_deferred(priv);
                continue;
            }

            rem = nv_rs_dmabuf_rem_jiffies(deadline, 5 * HZ);
            fence_rc = nv_rs_dmabuf_resv_wait(dmabuf, (long)rem);
            rem = nv_rs_dmabuf_rem_jiffies(deadline, 10 * HZ);
            (void)wait_event_timeout(priv->unmap_wq, READ_ONCE(priv->mapped) == 0, rem);
            fences_done = (fence_rc > 0) || (nv_rs_dmabuf_resv_wait(dmabuf, 0) > 0);
            if (READ_ONCE(priv->mapped) > 0 || !fences_done)
                ret = -EBUSY;
            nv_rs_dmabuf_put_dmabuf_deferred(priv);
        }
    }
    if (batch != stack_batch)
        kvfree(batch);
    return ret;
}

/* Run unmap_mapping_range() off the AER thread so i_mmap rwsem contention
 * cannot stall the deadline-bounded suspend commit past PCI's reset budget. */
struct nv_rs_dmabuf_aer_zap_work {
    struct work_struct work;
    struct completion done;
    struct kref ref;
    struct dma_buf *dmabuf;
    struct nv_rs_dmabuf_priv *priv;
    bool mark_aer_zap;
};

static void nv_rs_dmabuf_aer_zap_free(struct kref *ref)
{
    kfree(container_of(ref, struct nv_rs_dmabuf_aer_zap_work, ref));
}

static void nv_rs_dmabuf_aer_zap_work_fn(struct work_struct *work)
{
    struct nv_rs_dmabuf_aer_zap_work *zw =
        container_of(work, struct nv_rs_dmabuf_aer_zap_work, work);
    unsigned long flags;

    spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
    if (zw->priv && zw->priv->pending_zap == zw)
        zw->priv->pending_zap = NULL;
    spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
    nv_rs_dmabuf_zap_cpu_mappings(zw->priv);
    if (READ_ONCE(zw->mark_aer_zap))
        WRITE_ONCE(zw->priv->aer_zap_done, true);
    complete_all(&zw->done);
    dma_buf_put(zw->dmabuf);
    kref_put(&zw->ref, nv_rs_dmabuf_aer_zap_free);
}

static int nv_rs_dmabuf_zap_cpu_mappings_bounded(struct dma_buf *dmabuf,
                                                 struct nv_rs_dmabuf_priv *priv,
                                                 unsigned long deadline,
                                                 bool mark_aer_zap)
{
    struct nv_rs_dmabuf_aer_zap_work *zw = NULL, *cand = NULL;
    unsigned long flags, now, waited;

    if (!dmabuf || !dmabuf->file || !dmabuf->file->f_mapping) {
        if (mark_aer_zap && priv)
            WRITE_ONCE(priv->aer_zap_done, true);
        return 0;
    }
    if (!time_after(deadline, jiffies))
        return -EBUSY;

    spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
    if (nv_rs_dmabuf_aer_exiting || !nv_rs_dmabuf_aer_wq) {
        spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
        return -EBUSY;
    }
    if (priv && priv->pending_zap) {
        zw = priv->pending_zap;
        if (mark_aer_zap)
            WRITE_ONCE(zw->mark_aer_zap, true);
        kref_get(&zw->ref);
    }
    spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);

    if (!zw) {
        cand = kzalloc(sizeof(*cand), GFP_NOWAIT | __GFP_NOWARN);
        if (!cand)
            return -EBUSY;
        kref_init(&cand->ref);
        kref_get(&cand->ref);
        init_completion(&cand->done);
        INIT_WORK(&cand->work, nv_rs_dmabuf_aer_zap_work_fn);
        cand->dmabuf = dmabuf;
        cand->priv = priv;
        cand->mark_aer_zap = mark_aer_zap;

        spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
        if (nv_rs_dmabuf_aer_exiting || !nv_rs_dmabuf_aer_wq) {
            spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
            kfree(cand);
            return -EBUSY;
        }
        if (priv && priv->pending_zap) {
            zw = priv->pending_zap;
            if (mark_aer_zap)
                WRITE_ONCE(zw->mark_aer_zap, true);
            kref_get(&zw->ref);
            spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
            kfree(cand);
        } else {
            get_dma_buf(dmabuf);
            zw = cand;
            if (priv)
                priv->pending_zap = zw;
            queue_work(nv_rs_dmabuf_aer_wq, &zw->work);
            spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
        }
    }

    now = jiffies;
    if (!time_after(deadline, now)) {
        kref_put(&zw->ref, nv_rs_dmabuf_aer_zap_free);
        return -EBUSY;
    }
    waited = wait_for_completion_timeout(&zw->done, deadline - now);
    kref_put(&zw->ref, nv_rs_dmabuf_aer_zap_free);
    return waited ? 0 : -EBUSY;
}

/* Run importer invalidation off bounded quiesce callers so synchronous
 * importer callbacks (e.g. amdgpu ttm_bo_validate, mlx5 ODP, nvme drain)
 * cannot block the caller past its deadline. At most one pending work item
 * is kept per export under nv_rs_dmabuf_block_lock so retries reuse it. */
struct nv_rs_dmabuf_inv_work {
    struct work_struct work;
    struct completion done;
    struct kref ref;
    struct dma_buf *dmabuf;
    struct nv_rs_dmabuf_priv *priv;
    bool permanent;
    bool aborted;
    bool needs_rerun;
};

static void nv_rs_dmabuf_inv_free(struct kref *ref)
{
    kfree(container_of(ref, struct nv_rs_dmabuf_inv_work, ref));
}

static void nv_rs_dmabuf_inv_work_fn(struct work_struct *work)
{
    struct nv_rs_dmabuf_inv_work *iw =
        container_of(work, struct nv_rs_dmabuf_inv_work, work);
    unsigned long flags;
    bool locked, permanent_seen = false;

retry:
    WRITE_ONCE(iw->needs_rerun, false);
    locked = false;
    while (!READ_ONCE(nv_rs_dmabuf_aer_exiting)) {
        if (!READ_ONCE(iw->permanent) && iw->priv &&
            !READ_ONCE(iw->priv->peer_suspended) &&
            !READ_ONCE(iw->priv->suspended) &&
            !READ_ONCE(iw->priv->revoked))
            break;
        if (dma_resv_trylock(iw->dmabuf->resv)) {
            locked = true;
            break;
        }
        schedule_timeout_uninterruptible(1);
    }
    if (locked) {
        bool perm = READ_ONCE(iw->permanent);
        bool skip = !perm && iw->priv &&
                    !READ_ONCE(iw->priv->peer_suspended) &&
                    !READ_ONCE(iw->priv->suspended) &&
                    !READ_ONCE(iw->priv->revoked);

        if (!skip) {
            if (!perm || !iw->priv ||
                !READ_ONCE(iw->priv->revoke_invalidated)) {
                nv_rs_dmabuf_invalidate(iw->dmabuf);
                if (iw->priv && (perm || READ_ONCE(iw->permanent))) {
                    WRITE_ONCE(iw->priv->revoke_invalidated, true);
                    permanent_seen = true;
                } else if (perm || READ_ONCE(iw->permanent)) {
                    permanent_seen = true;
                }
            } else {
                permanent_seen = true;
            }
        }
        /* Clear pending_inv before releasing dmabuf->resv so any later quiesce
         * after restore + re-map creates fresh work rather than reusing this
         * completed decision, and re-run if another caller attached mid-flight. */
        spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
        if ((READ_ONCE(iw->needs_rerun) ||
             (READ_ONCE(iw->permanent) && !permanent_seen)) &&
            !READ_ONCE(nv_rs_dmabuf_aer_exiting)) {
            spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
            dma_resv_unlock(iw->dmabuf->resv);
            goto retry;
        }
        if (iw->priv && iw->priv->pending_inv == iw)
            iw->priv->pending_inv = NULL;
        spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
        dma_resv_unlock(iw->dmabuf->resv);
    } else {
        spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
        if ((READ_ONCE(iw->needs_rerun) || READ_ONCE(iw->permanent)) &&
            !READ_ONCE(nv_rs_dmabuf_aer_exiting)) {
            spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
            goto retry;
        }
        if (READ_ONCE(nv_rs_dmabuf_aer_exiting))
            WRITE_ONCE(iw->aborted, true);
        if (iw->priv && iw->priv->pending_inv == iw)
            iw->priv->pending_inv = NULL;
        spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
    }

    complete_all(&iw->done);
    dma_buf_put(iw->dmabuf);
    kref_put(&iw->ref, nv_rs_dmabuf_inv_free);
}

static int nv_rs_dmabuf_invalidate_bounded(struct dma_buf *dmabuf,
                                           struct nv_rs_dmabuf_priv *priv,
                                           unsigned long deadline,
                                           bool permanent)
{
    struct nv_rs_dmabuf_inv_work *iw = NULL, *cand = NULL;
    unsigned long flags, now, waited;

    if (!dmabuf || !dmabuf->resv)
        return 0;
    if (!time_after(deadline, jiffies))
        return -EBUSY;

    spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
    if (nv_rs_dmabuf_aer_exiting || !nv_rs_dmabuf_aer_wq) {
        spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
        return -EBUSY;
    }
    if (priv && priv->pending_inv) {
        iw = priv->pending_inv;
        if (permanent)
            WRITE_ONCE(iw->permanent, true);
        WRITE_ONCE(iw->needs_rerun, true);
        kref_get(&iw->ref);
    }
    spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);

    if (!iw) {
        cand = kzalloc(sizeof(*cand), GFP_NOWAIT | __GFP_NOWARN);
        if (!cand)
            return -EBUSY;
        kref_init(&cand->ref);
        kref_get(&cand->ref);
        init_completion(&cand->done);
        INIT_WORK(&cand->work, nv_rs_dmabuf_inv_work_fn);
        cand->dmabuf = dmabuf;
        cand->priv = priv;
        cand->permanent = permanent;

        spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
        if (nv_rs_dmabuf_aer_exiting || !nv_rs_dmabuf_aer_wq) {
            spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
            kfree(cand);
            return -EBUSY;
        }
        if (priv && priv->pending_inv) {
            iw = priv->pending_inv;
            if (permanent)
                WRITE_ONCE(iw->permanent, true);
            WRITE_ONCE(iw->needs_rerun, true);
            kref_get(&iw->ref);
            spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
            kfree(cand);
        } else {
            get_dma_buf(dmabuf);
            iw = cand;
            if (priv)
                priv->pending_inv = iw;
            queue_work(nv_rs_dmabuf_aer_wq, &iw->work);
            spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
        }
    }

    now = jiffies;
    if (!time_after(deadline, now)) {
        kref_put(&iw->ref, nv_rs_dmabuf_inv_free);
        return -EBUSY;
    }
    waited = wait_for_completion_timeout(&iw->done, deadline - now);
    if (waited && READ_ONCE(iw->aborted))
        waited = 0;
    kref_put(&iw->ref, nv_rs_dmabuf_inv_free);
    return waited ? 0 : -EBUSY;
}

/* Commit reversible PM suspend on native (!external) exports after peer drain
 * succeeded: blocks CPU mmap/faults and zaps CPU mappings without setting `revoked`. */
static int nv_rs_dmabuf_commit_pdev_suspend_mode(struct pci_dev *pdev,
                                                 bool has_deadline,
                                                 unsigned long deadline)
{
    struct nv_rs_dmabuf_batch_entry stack_batch[NV_RS_DMABUF_STACK_BATCH];
    struct nv_rs_dmabuf_batch_entry *batch;
    size_t cap;
    u64 cursor_seq = 0;
    bool more = true;
    int ret = 0;

    if (!pdev || !atomic_read(&nv_rs_dmabuf_live_count))
        return 0;

    batch = nv_rs_dmabuf_alloc_batch(stack_batch, &cap);
    while (more) {
        size_t i, n;

        if (has_deadline) {
            if (!time_after(deadline, jiffies) ||
                !nv_rs_dmabuf_mutex_lock_until(&nv_rs_dmabuf_list_lock, deadline)) {
                ret = -EBUSY;
                break;
            }
        } else {
            mutex_lock(&nv_rs_dmabuf_list_lock);
        }
        n = nv_rs_dmabuf_collect_batch_locked(pdev, U64_MAX, &cursor_seq,
                                              true, false, batch, cap, &more);
        mutex_unlock(&nv_rs_dmabuf_list_lock);
        if (!n)
            break;

        for (i = 0; i < n; i++) {
            struct dma_buf *dmabuf = batch[i].dmabuf;
            struct nv_rs_dmabuf_priv *priv = batch[i].priv;

            if (has_deadline) {
                if (!time_after(deadline, jiffies) ||
                    !nv_rs_dmabuf_mutex_lock_until(&priv->lock, deadline)) {
                    ret = -EBUSY;
                    nv_rs_dmabuf_put_dmabuf_deferred(priv);
                    continue;
                }
            } else {
                mutex_lock(&priv->lock);
            }
            if (!priv->revoked)
                priv->suspended = true;
            mutex_unlock(&priv->lock);
            if (has_deadline) {
                if (nv_rs_dmabuf_zap_cpu_mappings_bounded(dmabuf, priv, deadline, false)) {
                    size_t j;

                    ret = -EBUSY;
                    nv_rs_dmabuf_put_dmabuf_deferred(priv);
                    for (j = i + 1; j < n; j++)
                        nv_rs_dmabuf_put_dmabuf_deferred(batch[j].priv);
                    break;
                }
            } else {
                nv_rs_dmabuf_zap_cpu_mappings(priv);
            }
            nv_rs_dmabuf_put_dmabuf_deferred(priv);
        }
        if (ret)
            break;
    }
    if (batch != stack_batch)
        kvfree(batch);
    return ret;
}

/* silent-ok: unbounded (has_deadline=false) suspend commit cannot return -EBUSY */
void nv_rs_dmabuf_commit_pdev_suspend(struct pci_dev *pdev)
{
    (void)nv_rs_dmabuf_commit_pdev_suspend_mode(pdev, false, 0);
}

int nv_rs_dmabuf_commit_pdev_suspend_bounded(struct pci_dev *pdev, unsigned long deadline)
{
    return nv_rs_dmabuf_commit_pdev_suspend_mode(pdev, true, deadline);
}

/* Revert `clear_reason` admission block and per-export suspend flags without
 * clearing `priv->revoked` or any remaining block reason (e.g. PM vs AER). */
static void nv_rs_dmabuf_restore_reason(struct pci_dev *pdev, u32 clear_reason)
{
    struct nv_rs_dmabuf_batch_entry stack_batch[NV_RS_DMABUF_STACK_BATCH];
    struct nv_rs_dmabuf_batch_entry *batch;
    size_t cap;
    u64 cursor_seq = 0;
    bool more = true;

    if (!pdev)
        return;
    nv_rs_dmabuf_block_pdev_reason(pdev, clear_reason, false);
    /* Ignore another GPU's transient overflow allocation so an unrelated
     * device's PM/AER resume never leaves its native exports suspended. */
    if (nv_rs_dmabuf_pdev_blocked_self(pdev) || !atomic_read(&nv_rs_dmabuf_live_count))
        return;

    batch = nv_rs_dmabuf_alloc_batch(stack_batch, &cap);
    while (more) {
        size_t i, n;

        mutex_lock(&nv_rs_dmabuf_list_lock);
        n = nv_rs_dmabuf_collect_batch_locked(pdev, U64_MAX, &cursor_seq,
                                              true, false, batch, cap, &more);
        mutex_unlock(&nv_rs_dmabuf_list_lock);
        if (!n)
            break;

        for (i = 0; i < n; i++) {
            struct dma_buf *dmabuf = batch[i].dmabuf;
            struct nv_rs_dmabuf_priv *priv = batch[i].priv;

            mutex_lock(&priv->lock);
            if (!priv->revoked && !nv_rs_dmabuf_pdev_blocked_self(pdev)) {
                WRITE_ONCE(priv->peer_suspended, false);
                WRITE_ONCE(priv->suspended, false);
            }
            mutex_unlock(&priv->lock);
            dma_buf_put(dmabuf);
        }
    }
    if (batch != stack_batch)
        kvfree(batch);
}

static bool nv_rs_dmabuf_pm_gen_state_locked(const struct pci_dev *pdev,
                                             u64 expected_pm_gen,
                                             bool *other_blocked)
{
    struct nv_rs_dmabuf_blocked_overflow_node *ov;
    unsigned int i;
    u32 reasons = 0;
    u64 cur_gen = 0;

    *other_blocked = nv_rs_dmabuf_blocked_all;
    for (i = 0; i < NV_RS_DMABUF_MAX_BLOCKED_PDEVS; i++) {
        if (nv_rs_dmabuf_blocked_pdevs[i].pdev == pdev) {
            reasons |= nv_rs_dmabuf_blocked_pdevs[i].reasons;
            if (nv_rs_dmabuf_blocked_pdevs[i].pm_gen)
                cur_gen = nv_rs_dmabuf_blocked_pdevs[i].pm_gen;
        }
    }
    list_for_each_entry(ov, &nv_rs_dmabuf_blocked_overflow, list) {
        if (ov->pdev == pdev) {
            reasons |= ov->reasons;
            if (ov->pm_gen)
                cur_gen = ov->pm_gen;
        }
    }
    if (reasons & ~NV_RS_DMABUF_BLOCK_PM)
        *other_blocked = true;
    return expected_pm_gen != 0 &&
           (reasons & NV_RS_DMABUF_BLOCK_PM) &&
           cur_gen == expected_pm_gen;
}

static void nv_rs_dmabuf_clear_pm_if_gen(struct pci_dev *pdev, u64 expected_pm_gen)
{
    struct nv_rs_dmabuf_blocked_overflow_node *ov, *tmp;
    unsigned long flags;
    unsigned int i;

    spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
    for (i = 0; i < NV_RS_DMABUF_MAX_BLOCKED_PDEVS; i++) {
        if (nv_rs_dmabuf_blocked_pdevs[i].pdev == pdev &&
            nv_rs_dmabuf_blocked_pdevs[i].pm_gen == expected_pm_gen) {
            nv_rs_dmabuf_blocked_pdevs[i].reasons &= ~NV_RS_DMABUF_BLOCK_PM;
            nv_rs_dmabuf_blocked_pdevs[i].pm_gen = 0;
            if (!nv_rs_dmabuf_blocked_pdevs[i].reasons)
                nv_rs_dmabuf_clear_blocked_slot(&nv_rs_dmabuf_blocked_pdevs[i]);
        }
    }
    list_for_each_entry_safe(ov, tmp, &nv_rs_dmabuf_blocked_overflow, list) {
        if (ov->pdev == pdev && ov->pm_gen == expected_pm_gen) {
            ov->reasons &= ~NV_RS_DMABUF_BLOCK_PM;
            ov->pm_gen = 0;
            if (!ov->reasons && !ov->persistent) {
                list_del(&ov->list);
                kfree(ov);
            }
        }
    }
    spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
}

static void nv_rs_dmabuf_queue_pm_restore(struct pci_dev *pdev, u64 pm_gen)
{
    unsigned long flags;
    unsigned int i;
    int free_slot = -1;
    bool queued = false;

    spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
    if (!nv_rs_dmabuf_aer_exiting && nv_rs_dmabuf_aer_wq) {
        for (i = 0; i < NV_RS_DMABUF_MAX_BLOCKED_PDEVS; i++) {
            struct nv_rs_dmabuf_pm_restore_slot *s = &nv_rs_dmabuf_pm_restore_slots[i];

            if (s->queued && s->pdev == pdev) {
                if (pm_gen > s->pm_gen)
                    s->pm_gen = pm_gen;
                queued = true;
                break;
            }
            if (free_slot < 0 && !s->queued && !s->pdev)
                free_slot = (int)i;
        }
        if (!queued && free_slot >= 0) {
            struct nv_rs_dmabuf_pm_restore_slot *s = &nv_rs_dmabuf_pm_restore_slots[free_slot];

            s->pdev = pci_dev_get(pdev);
            s->pm_gen = pm_gen;
            s->queued = true;
            queue_work(nv_rs_dmabuf_aer_wq, &s->work);
            queued = true;
        }
    }
    spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);

    if (!queued)
        pr_warn("nvidia_rs: dma-buf deferred PM rollback queue unavailable; keeping PM block until resume\n");
}

/* Deadline-aware PM suspend rollback scoped to `expected_pm_gen`. Keeps
 * NV_RS_DMABUF_BLOCK_PM set and defers cleanup to nv_rs_dmabuf_aer_wq if any
 * lock wait exceeds `deadline`, without ever clearing a newer suspend block. */
static void nv_rs_dmabuf_restore_pm_gen(struct pci_dev *pdev, u64 expected_pm_gen,
                                        bool has_deadline, unsigned long deadline)
{
    struct nv_rs_dmabuf_batch_entry stack_batch[NV_RS_DMABUF_STACK_BATCH];
    struct nv_rs_dmabuf_batch_entry *batch;
    size_t cap;
    unsigned long flags;
    u64 cursor_seq = 0;
    bool more = true, match, other_blocked = false, deferred = false;

    if (!pdev || !expected_pm_gen)
        return;
    spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
    match = nv_rs_dmabuf_pm_gen_state_locked(pdev, expected_pm_gen, &other_blocked);
    spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
    if (!match)
        return;
    if (other_blocked || !atomic_read(&nv_rs_dmabuf_live_count)) {
        if (has_deadline) {
            nv_rs_dmabuf_queue_pm_restore(pdev, expected_pm_gen);
            return;
        }
        nv_rs_dmabuf_clear_pm_if_gen(pdev, expected_pm_gen);
        if (!nv_rs_dmabuf_pdev_blocked_self(pdev))
            nv_rs_dmabuf_restore_reason(pdev, 0);
        return;
    }

    batch = nv_rs_dmabuf_alloc_batch(stack_batch, &cap);
    while (more) {
        size_t i, n;

        if (has_deadline) {
            if (!time_after(deadline, jiffies) ||
                !nv_rs_dmabuf_mutex_lock_until(&nv_rs_dmabuf_list_lock, deadline)) {
                deferred = true;
                break;
            }
        } else {
            mutex_lock(&nv_rs_dmabuf_list_lock);
        }
        n = nv_rs_dmabuf_collect_batch_locked(pdev, U64_MAX, &cursor_seq,
                                              true, false, batch, cap, &more);
        mutex_unlock(&nv_rs_dmabuf_list_lock);
        if (!n)
            break;

        for (i = 0; i < n; i++) {
            struct dma_buf *dmabuf = batch[i].dmabuf;
            struct nv_rs_dmabuf_priv *priv = batch[i].priv;

            if (has_deadline) {
                if (!time_after(deadline, jiffies) ||
                    !nv_rs_dmabuf_mutex_lock_until(&priv->lock, deadline)) {
                    size_t j;

                    deferred = true;
                    for (j = i; j < n; j++)
                        nv_rs_dmabuf_put_dmabuf_deferred(batch[j].priv);
                    break;
                }
            } else {
                mutex_lock(&priv->lock);
            }
            spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
            match = nv_rs_dmabuf_pm_gen_state_locked(pdev, expected_pm_gen, &other_blocked);
            if (match && !other_blocked && !priv->revoked) {
                WRITE_ONCE(priv->peer_suspended, false);
                WRITE_ONCE(priv->suspended, false);
            }
            spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
            mutex_unlock(&priv->lock);
            if (has_deadline)
                nv_rs_dmabuf_put_dmabuf_deferred(priv);
            else
                dma_buf_put(dmabuf);
            if (!match) {
                size_t j;

                for (j = i + 1; j < n; j++) {
                    if (has_deadline)
                        nv_rs_dmabuf_put_dmabuf_deferred(batch[j].priv);
                    else
                        dma_buf_put(batch[j].dmabuf);
                }
                more = false;
                break;
            }
        }
        if (deferred || !match)
            break;
    }
    if (batch != stack_batch)
        kvfree(batch);
    if (deferred || (has_deadline && match)) {
        nv_rs_dmabuf_queue_pm_restore(pdev, expected_pm_gen);
    } else if (match) {
        nv_rs_dmabuf_clear_pm_if_gen(pdev, expected_pm_gen);
        if (!nv_rs_dmabuf_pdev_blocked_self(pdev))
            nv_rs_dmabuf_restore_reason(pdev, 0);
    }
}

void nv_rs_dmabuf_restore_pdev(struct pci_dev *pdev)
{
    nv_rs_dmabuf_restore_reason(pdev, NV_RS_DMABUF_BLOCK_PM);
}

void nv_rs_dmabuf_mark_runtime_committed(struct pci_dev *pdev, u64 expected_rt_gen)
{
    struct nv_rs_dmabuf_blocked_overflow_node *ov;
    unsigned long flags;
    unsigned int i;

    if (!pdev || !expected_rt_gen)
        return;
    spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
    for (i = 0; i < NV_RS_DMABUF_MAX_BLOCKED_PDEVS; i++) {
        if (nv_rs_dmabuf_blocked_pdevs[i].pdev == pdev &&
            (nv_rs_dmabuf_blocked_pdevs[i].reasons & NV_RS_DMABUF_BLOCK_RUNTIME) &&
            nv_rs_dmabuf_blocked_pdevs[i].runtime_gen == expected_rt_gen)
            nv_rs_dmabuf_blocked_pdevs[i].runtime_established = true;
    }
    list_for_each_entry(ov, &nv_rs_dmabuf_blocked_overflow, list) {
        if (ov->pdev == pdev &&
            (ov->reasons & NV_RS_DMABUF_BLOCK_RUNTIME) &&
            ov->runtime_gen == expected_rt_gen)
            ov->runtime_established = true;
    }
    spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
}

static bool nv_rs_dmabuf_runtime_gen_state_locked(const struct pci_dev *pdev,
                                                  u64 expected_rt_gen,
                                                  bool *other_blocked,
                                                  bool *established_out)
{
    struct nv_rs_dmabuf_blocked_overflow_node *ov;
    unsigned int i;
    u32 reasons = 0;
    u64 cur_gen = 0;
    bool established = false;

    *other_blocked = nv_rs_dmabuf_blocked_all;
    for (i = 0; i < NV_RS_DMABUF_MAX_BLOCKED_PDEVS; i++) {
        if (nv_rs_dmabuf_blocked_pdevs[i].pdev == pdev) {
            reasons |= nv_rs_dmabuf_blocked_pdevs[i].reasons;
            if (nv_rs_dmabuf_blocked_pdevs[i].runtime_gen) {
                cur_gen = nv_rs_dmabuf_blocked_pdevs[i].runtime_gen;
                established = nv_rs_dmabuf_blocked_pdevs[i].runtime_established;
            }
        }
    }
    list_for_each_entry(ov, &nv_rs_dmabuf_blocked_overflow, list) {
        if (ov->pdev == pdev) {
            reasons |= ov->reasons;
            if (ov->runtime_gen) {
                cur_gen = ov->runtime_gen;
                established = ov->runtime_established;
            }
        }
    }
    if (reasons & ~NV_RS_DMABUF_BLOCK_RUNTIME)
        *other_blocked = true;
    if (established_out)
        *established_out = established;
    return expected_rt_gen != 0 &&
           (reasons & NV_RS_DMABUF_BLOCK_RUNTIME) &&
           cur_gen == expected_rt_gen;
}

static void nv_rs_dmabuf_set_runtime_established_locked(struct pci_dev *pdev,
                                                        u64 expected_rt_gen,
                                                        bool established)
{
    struct nv_rs_dmabuf_blocked_overflow_node *ov;
    unsigned int i;

    for (i = 0; i < NV_RS_DMABUF_MAX_BLOCKED_PDEVS; i++) {
        if (nv_rs_dmabuf_blocked_pdevs[i].pdev == pdev &&
            nv_rs_dmabuf_blocked_pdevs[i].runtime_gen == expected_rt_gen)
            nv_rs_dmabuf_blocked_pdevs[i].runtime_established = established;
    }
    list_for_each_entry(ov, &nv_rs_dmabuf_blocked_overflow, list) {
        if (ov->pdev == pdev && ov->runtime_gen == expected_rt_gen)
            ov->runtime_established = established;
    }
}

static bool nv_rs_dmabuf_try_clear_runtime_if_gen(struct pci_dev *pdev,
                                                  u64 expected_rt_gen,
                                                  bool require_other_blocked)
{
    struct nv_rs_dmabuf_blocked_overflow_node *ov, *tmp;
    unsigned long flags;
    unsigned int i;

    spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
    if (require_other_blocked) {
        bool other_blocked = nv_rs_dmabuf_blocked_all;

        for (i = 0; i < NV_RS_DMABUF_MAX_BLOCKED_PDEVS && !other_blocked; i++) {
            if (nv_rs_dmabuf_blocked_pdevs[i].pdev == pdev &&
                (nv_rs_dmabuf_blocked_pdevs[i].reasons & ~NV_RS_DMABUF_BLOCK_RUNTIME))
                other_blocked = true;
        }
        list_for_each_entry(ov, &nv_rs_dmabuf_blocked_overflow, list) {
            if (ov->pdev == pdev && (ov->reasons & ~NV_RS_DMABUF_BLOCK_RUNTIME)) {
                other_blocked = true;
                break;
            }
        }
        if (!other_blocked) {
            spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
            return false;
        }
    }
    for (i = 0; i < NV_RS_DMABUF_MAX_BLOCKED_PDEVS; i++) {
        if (nv_rs_dmabuf_blocked_pdevs[i].pdev == pdev &&
            nv_rs_dmabuf_blocked_pdevs[i].runtime_gen == expected_rt_gen) {
            nv_rs_dmabuf_blocked_pdevs[i].reasons &= ~NV_RS_DMABUF_BLOCK_RUNTIME;
            nv_rs_dmabuf_blocked_pdevs[i].runtime_gen = 0;
            nv_rs_dmabuf_blocked_pdevs[i].runtime_established = false;
            if (!nv_rs_dmabuf_blocked_pdevs[i].reasons)
                nv_rs_dmabuf_clear_blocked_slot(&nv_rs_dmabuf_blocked_pdevs[i]);
        }
    }
    list_for_each_entry_safe(ov, tmp, &nv_rs_dmabuf_blocked_overflow, list) {
        if (ov->pdev == pdev && ov->runtime_gen == expected_rt_gen) {
            ov->reasons &= ~NV_RS_DMABUF_BLOCK_RUNTIME;
            ov->runtime_gen = 0;
            ov->runtime_established = false;
            if (!ov->reasons && !ov->persistent) {
                list_del(&ov->list);
                kfree(ov);
            }
        }
    }
    spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
    return true;
}

/* silent-ok: require_other_blocked=false always clears and returns true */
static void nv_rs_dmabuf_clear_runtime_if_gen(struct pci_dev *pdev, u64 expected_rt_gen)
{
    (void)nv_rs_dmabuf_try_clear_runtime_if_gen(pdev, expected_rt_gen, false);
}

static bool nv_rs_dmabuf_queue_rt_restore(struct pci_dev *pdev, u64 rt_gen)
{
    unsigned long flags;
    unsigned int i;
    int free_slot = -1;
    bool queued = false;

    spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
    if (!nv_rs_dmabuf_aer_exiting && nv_rs_dmabuf_aer_wq) {
        for (i = 0; i < NV_RS_DMABUF_MAX_BLOCKED_PDEVS; i++) {
            struct nv_rs_dmabuf_pm_restore_slot *s = &nv_rs_dmabuf_rt_restore_slots[i];

            if (s->queued && s->pdev == pdev) {
                if (rt_gen > s->pm_gen)
                    s->pm_gen = rt_gen;
                queued = true;
                break;
            }
            if (free_slot < 0 && !s->queued && !s->pdev)
                free_slot = (int)i;
        }
        if (!queued && free_slot >= 0) {
            struct nv_rs_dmabuf_pm_restore_slot *s = &nv_rs_dmabuf_rt_restore_slots[free_slot];

            s->pdev = pci_dev_get(pdev);
            s->pm_gen = rt_gen;
            s->queued = true;
            queue_work(nv_rs_dmabuf_aer_wq, &s->work);
            queued = true;
        }
    }
    spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);

    if (!queued)
        pr_warn("nvidia_rs: dma-buf deferred runtime rollback queue unavailable; keeping runtime block\n");
    return queued;
}

static bool nv_rs_dmabuf_restore_runtime_gen_impl(struct pci_dev *pdev, u64 expected_rt_gen,
                                                  bool has_deadline, unsigned long deadline,
                                                  bool is_failure_rollback)
{
    struct nv_rs_dmabuf_batch_entry stack_batch[NV_RS_DMABUF_STACK_BATCH];
    struct nv_rs_dmabuf_batch_entry *batch;
    size_t cap;
    unsigned long flags;
    u64 cursor_seq = 0;
    bool more = true, match, other_blocked = false, established = false, deferred = false;
    bool skipped_for_other_block = false;

    if (!pdev || !expected_rt_gen)
        return true;
    spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
    match = nv_rs_dmabuf_runtime_gen_state_locked(pdev, expected_rt_gen, &other_blocked,
                                                  &established);
    if (match && is_failure_rollback && established)
        match = false;
    else if (match && !is_failure_rollback)
        nv_rs_dmabuf_set_runtime_established_locked(pdev, expected_rt_gen, false);
    spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
    if (!match)
        return true;
    if (other_blocked || !atomic_read(&nv_rs_dmabuf_live_count)) {
        if (has_deadline) {
            if (nv_rs_dmabuf_try_clear_runtime_if_gen(pdev, expected_rt_gen, other_blocked))
                return true;
            return nv_rs_dmabuf_queue_rt_restore(pdev, expected_rt_gen);
        }
        nv_rs_dmabuf_clear_runtime_if_gen(pdev, expected_rt_gen);
        if (!nv_rs_dmabuf_pdev_blocked_self(pdev))
            nv_rs_dmabuf_restore_reason(pdev, 0);
        return true;
    }

    batch = nv_rs_dmabuf_alloc_batch(stack_batch, &cap);
    while (more) {
        size_t i, n;

        if (has_deadline) {
            if (!time_after(deadline, jiffies) ||
                !nv_rs_dmabuf_mutex_lock_until(&nv_rs_dmabuf_list_lock, deadline)) {
                deferred = true;
                break;
            }
        } else {
            mutex_lock(&nv_rs_dmabuf_list_lock);
        }
        n = nv_rs_dmabuf_collect_batch_locked(pdev, U64_MAX, &cursor_seq,
                                              true, false, batch, cap, &more);
        mutex_unlock(&nv_rs_dmabuf_list_lock);
        if (!n)
            break;

        for (i = 0; i < n; i++) {
            struct dma_buf *dmabuf = batch[i].dmabuf;
            struct nv_rs_dmabuf_priv *priv = batch[i].priv;

            if (has_deadline) {
                if (!time_after(deadline, jiffies) ||
                    !nv_rs_dmabuf_mutex_lock_until(&priv->lock, deadline)) {
                    size_t j;

                    deferred = true;
                    for (j = i; j < n; j++)
                        nv_rs_dmabuf_put_dmabuf_deferred(batch[j].priv);
                    break;
                }
            } else {
                mutex_lock(&priv->lock);
            }
            spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
            match = nv_rs_dmabuf_runtime_gen_state_locked(pdev, expected_rt_gen, &other_blocked,
                                                          &established);
            if (is_failure_rollback && established)
                match = false;
            if (match && !other_blocked && !priv->revoked) {
                WRITE_ONCE(priv->peer_suspended, false);
                WRITE_ONCE(priv->suspended, false);
            } else if (match && other_blocked && !priv->revoked) {
                skipped_for_other_block = true;
            }
            spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);
            mutex_unlock(&priv->lock);
            if (has_deadline)
                nv_rs_dmabuf_put_dmabuf_deferred(priv);
            else
                dma_buf_put(dmabuf);
            if (!match) {
                size_t j;

                for (j = i + 1; j < n; j++) {
                    if (has_deadline)
                        nv_rs_dmabuf_put_dmabuf_deferred(batch[j].priv);
                    else
                        dma_buf_put(batch[j].dmabuf);
                }
                more = false;
                break;
            }
        }
        if (deferred || !match)
            break;
    }
    if (batch != stack_batch)
        kvfree(batch);
    if (deferred) {
        return nv_rs_dmabuf_queue_rt_restore(pdev, expected_rt_gen);
    } else if (match) {
        if (has_deadline) {
            if (!nv_rs_dmabuf_try_clear_runtime_if_gen(pdev, expected_rt_gen,
                                                       skipped_for_other_block))
                return nv_rs_dmabuf_queue_rt_restore(pdev, expected_rt_gen);
        } else {
            nv_rs_dmabuf_clear_runtime_if_gen(pdev, expected_rt_gen);
            if (!nv_rs_dmabuf_pdev_blocked_self(pdev))
                nv_rs_dmabuf_restore_reason(pdev, 0);
        }
    }
    return true;
}

bool nv_rs_dmabuf_rollback_runtime_bounded(struct pci_dev *pdev, unsigned long deadline,
                                           u64 expected_rt_gen)
{
    return nv_rs_dmabuf_restore_runtime_gen_impl(pdev, expected_rt_gen, true, deadline, true);
}

bool nv_rs_dmabuf_restore_runtime_bounded(struct pci_dev *pdev, unsigned long deadline,
                                          u64 expected_rt_gen)
{
    return nv_rs_dmabuf_restore_runtime_gen_impl(pdev, expected_rt_gen, true, deadline, false);
}

/* silent-ok: unbounded (has_deadline=false) runtime restore never defers and returns true */
void nv_rs_dmabuf_restore_runtime_gen(struct pci_dev *pdev, u64 expected_rt_gen)
{
    (void)nv_rs_dmabuf_restore_runtime_gen_impl(pdev, expected_rt_gen, false, 0, false);
}

void nv_rs_dmabuf_restore_unblocked_pdev(struct pci_dev *pdev)
{
    nv_rs_dmabuf_restore_reason(pdev, 0);
}

void nv_rs_dmabuf_restore_pdev_bounded(struct pci_dev *pdev, unsigned long deadline,
                                       u64 expected_pm_gen)
{
    nv_rs_dmabuf_restore_pm_gen(pdev, expected_pm_gen, true, deadline);
}

void nv_rs_dmabuf_restore_aer_pdev(struct pci_dev *pdev)
{
    nv_rs_dmabuf_restore_reason(pdev, NV_RS_DMABUF_BLOCK_AER);
}

void nv_rs_dmabuf_flush_aer_invalidations(void)
{
    struct workqueue_struct *wq;
    unsigned long flags;

    spin_lock_irqsave(&nv_rs_dmabuf_block_lock, flags);
    nv_rs_dmabuf_aer_exiting = true;
    wq = nv_rs_dmabuf_aer_wq;
    nv_rs_dmabuf_aer_wq = NULL;
    spin_unlock_irqrestore(&nv_rs_dmabuf_block_lock, flags);

    if (wq)
        destroy_workqueue(wq);
    cancel_work_sync(&nv_rs_dmabuf_aer_fallback_work);
    flush_work(&nv_rs_dmabuf_put_work);
}

void nv_rs_dmabuf_drop_pdev_pins(struct pci_dev *pdev)
{
    struct nv_rs_dmabuf_priv *priv, *tmp;
    LIST_HEAD(drop);

    mutex_lock(&nv_rs_dmabuf_list_lock);
    list_for_each_entry_safe(priv, tmp, &nv_rs_dmabuf_revoked_list, list) {
        if (priv->pdev == pdev)
            list_move_tail(&priv->list, &drop);
    }
    mutex_unlock(&nv_rs_dmabuf_list_lock);

    list_for_each_entry_safe(priv, tmp, &drop, list) {
        list_del_init(&priv->list);
        mutex_lock(&priv->lock);
        nv_rs_dmabuf_bar1_release_locked(priv);
        mutex_unlock(&priv->lock);
        nv_rs_dmabuf_unpin_pins_locked(priv->pins, priv->filled_objects);
        priv->pins_dropped = true;
        dma_buf_put(priv->dmabuf);
    }
}

void nv_rs_dmabuf_removal_done(struct nv_rs_dmabuf_removal *removal)
{
    mutex_lock(&nv_rs_dmabuf_list_lock);
    list_del(&removal->list);
    mutex_unlock(&nv_rs_dmabuf_list_lock);
}

struct nv_rs_dmabuf_priv *nv_rs_dmabuf_ext_register(struct pci_dev *pdev,
                                                    struct dma_buf *dmabuf,
                                                    loff_t mmap_offset,
                                                    loff_t mmap_size)
{
    struct nv_rs_dmabuf_priv *priv;

    if (!pdev || !dmabuf)
        return ERR_PTR(-EINVAL);

    priv = kzalloc(sizeof(*priv), GFP_KERNEL_ACCOUNT);
    if (!priv)
        return ERR_PTR(-ENOMEM);
    INIT_LIST_HEAD(&priv->list);
    INIT_LIST_HEAD(&priv->put_link);
    mutex_init(&priv->lock);
    init_waitqueue_head(&priv->unmap_wq);
    priv->pdev = pci_dev_get(pdev);
    priv->dmabuf = dmabuf;
    priv->external = true;
    priv->mmap_offset = mmap_offset;
    priv->mmap_size = mmap_size;

    mutex_lock(&nv_rs_dmabuf_list_lock);
    if (nv_rs_dmabuf_removing_locked(pdev) || !pci_device_is_present(pdev)) {
        mutex_unlock(&nv_rs_dmabuf_list_lock);
        nv_rs_dmabuf_free_priv(priv);
        return ERR_PTR(-ENODEV);
    }
    priv->export_seq = (u64)atomic64_inc_return(&nv_rs_dmabuf_export_seq);
    atomic_inc(&nv_rs_dmabuf_live_count);
    list_add_tail(&priv->list, &nv_rs_dmabuf_list);
    mutex_unlock(&nv_rs_dmabuf_list_lock);
    return priv;
}
EXPORT_SYMBOL(nv_rs_dmabuf_ext_register);

bool nv_rs_dmabuf_ext_is_cpu_unavailable(struct nv_rs_dmabuf_priv *priv)
{
    bool unavailable;

    if (!priv || !priv->pdev || !pci_device_is_present(priv->pdev))
        return true;
    mutex_lock(&nv_rs_dmabuf_list_lock);
    mutex_lock(&priv->lock);
    unavailable = priv->revoked ||
                  nv_rs_dmabuf_removing_locked_reason(priv->pdev, NV_RS_DMABUF_BLOCK_AER);
    mutex_unlock(&priv->lock);
    mutex_unlock(&nv_rs_dmabuf_list_lock);
    return unavailable;
}
EXPORT_SYMBOL(nv_rs_dmabuf_ext_is_cpu_unavailable);

bool nv_rs_dmabuf_ext_is_unavailable(struct nv_rs_dmabuf_priv *priv)
{
    bool unavailable;

    if (!priv || !priv->pdev || !pci_device_is_present(priv->pdev))
        return true;
    mutex_lock(&nv_rs_dmabuf_list_lock);
    mutex_lock(&priv->lock);
    unavailable = priv->revoked || priv->suspended ||
                  nv_rs_dmabuf_export_aer_disconnected(priv) ||
                  nv_rs_dmabuf_removing_locked(priv->pdev);
    mutex_unlock(&priv->lock);
    mutex_unlock(&nv_rs_dmabuf_list_lock);
    return unavailable;
}
EXPORT_SYMBOL(nv_rs_dmabuf_ext_is_unavailable);

int nv_rs_dmabuf_ext_attach_check(struct nv_rs_dmabuf_priv *priv,
                                  struct dma_buf_attachment *attachment)
{
    if (!attachment || !attachment->dev)
        return -EINVAL;
    if (!attachment->peer2peer)
        return -EOPNOTSUPP;
#if defined(NV_RS_HAVE_DMABUF_ATTACH_REVOCABLE)
    if (!dma_buf_attach_revocable(attachment))
        return -EOPNOTSUPP;
#else
    return -EOPNOTSUPP;
#endif
    if (nv_rs_dmabuf_ext_is_unavailable(priv))
        return -ENODEV;
    /* Verify PCIe peer-to-peer reachability before admitting foreign attachments. */
    if (attachment->dev != &priv->pdev->dev &&
        pci_p2pdma_distance(priv->pdev, attachment->dev, false) < 0)
        return -EOPNOTSUPP;
    return 0;
}
EXPORT_SYMBOL(nv_rs_dmabuf_ext_attach_check);

int nv_rs_dmabuf_ext_map_begin(struct nv_rs_dmabuf_priv *priv)
{
    if (!priv || !priv->pdev || !pci_device_is_present(priv->pdev))
        return -ENODEV;
    mutex_lock(&nv_rs_dmabuf_list_lock);
    mutex_lock(&priv->lock);
    if (priv->revoked || priv->suspended ||
        nv_rs_dmabuf_export_aer_disconnected(priv) ||
        nv_rs_dmabuf_removing_locked(priv->pdev)) {
        mutex_unlock(&priv->lock);
        mutex_unlock(&nv_rs_dmabuf_list_lock);
        return -ENODEV;
    }
    WRITE_ONCE(priv->mapped, priv->mapped + 1);
    mutex_unlock(&priv->lock);
    mutex_unlock(&nv_rs_dmabuf_list_lock);
    return 0;
}
EXPORT_SYMBOL(nv_rs_dmabuf_ext_map_begin);

void nv_rs_dmabuf_ext_mark_peer_mapped(struct nv_rs_dmabuf_priv *priv)
{
    if (!priv)
        return;
    mutex_lock(&priv->lock);
    priv->peer_mapped = true;
    mutex_unlock(&priv->lock);
}
EXPORT_SYMBOL(nv_rs_dmabuf_ext_mark_peer_mapped);

void nv_rs_dmabuf_ext_map_end(struct nv_rs_dmabuf_priv *priv)
{
    if (!priv)
        return;
    mutex_lock(&priv->lock);
    if (priv->mapped) {
        WRITE_ONCE(priv->mapped, priv->mapped - 1);
        if (!priv->mapped)
            wake_up_all(&priv->unmap_wq);
    }
    mutex_unlock(&priv->lock);
}
EXPORT_SYMBOL(nv_rs_dmabuf_ext_map_end);

/* Fault-time PFN insertion under priv->lock so revoke sees every VMA in i_mmap
 * after setting revoked=true and before unmap_mapping_range(). Note: reversible peer
 * prepare (`priv->suspended`) does not block CPU VMAs; commit sets `mem->bar1_suspended`
 * in drm and zaps the shared inode mapping before device quiesce completes. */
vm_fault_t nv_rs_dmabuf_ext_fault_pfn(struct nv_rs_dmabuf_priv *priv,
                                      struct vm_area_struct *vma,
                                      unsigned long address,
                                      unsigned long pfn)
{
    vm_fault_t ret = VM_FAULT_SIGBUS;

    if (!priv)
        return VM_FAULT_SIGBUS;
    mutex_lock(&priv->lock);
    if (!priv->revoked && priv->pdev &&
        !nv_rs_dmabuf_export_aer_disconnected(priv) &&
        !nv_rs_dmabuf_pdev_blocked_reason(priv->pdev, NV_RS_DMABUF_BLOCK_AER) &&
        pci_device_is_present(priv->pdev))
        ret = vmf_insert_pfn(vma, address, pfn);
    mutex_unlock(&priv->lock);
    return ret;
}
EXPORT_SYMBOL(nv_rs_dmabuf_ext_fault_pfn);

bool nv_rs_dmabuf_ext_try_get(struct dma_buf *dmabuf)
{
    return nv_rs_dmabuf_try_get(dmabuf);
}
EXPORT_SYMBOL(nv_rs_dmabuf_ext_try_get);

static unsigned long nv_rs_dmabuf_rem_jiffies(unsigned long deadline, unsigned long cap)
{
    unsigned long now = jiffies;

    if (!time_after(deadline, now))
        return 0;
    return min_t(unsigned long, deadline - now, cap);
}

static bool nv_rs_dmabuf_mutex_lock_until(struct mutex *lock, unsigned long deadline)
{
    while (!mutex_trylock(lock)) {
        if (!time_after(deadline, jiffies))
            return false;
        schedule_timeout_uninterruptible(1);
    }
    return true;
}

static bool nv_rs_dmabuf_resv_lock_until_flag(struct dma_resv *resv, unsigned long deadline,
                                              const bool *stop_flag)
{
    while (!dma_resv_trylock(resv)) {
        if ((stop_flag && READ_ONCE(*stop_flag)) || !time_after(deadline, jiffies))
            return false;
        schedule_timeout_uninterruptible(1);
    }
    return true;
}

static bool nv_rs_dmabuf_resv_lock_until(struct dma_resv *resv, unsigned long deadline)
{
    return nv_rs_dmabuf_resv_lock_until_flag(resv, deadline, NULL);
}

/* Invalidates peer mappings and drains map_begin/map_end users when KMS quiesces or
 * permanently revokes BAR1 backing (suspend vs GPU removal/lost). When `permanent` is
 * false, sets `suspended` and checks peer presence before checking `deadline` or taking
 * `dmabuf->resv`, so unmapped exports do not fail reversible quiesce on reservation
 * contention. Returns -EBUSY if budget expires or an active peer export still has live
 * mappings or pending fences. */
int nv_rs_dmabuf_ext_revoke_bar1(struct nv_rs_dmabuf_priv *priv,
                                 struct dma_buf *dmabuf,
                                 unsigned long deadline,
                                 bool permanent)
{
    bool had_peer = false;
    int ret = 0;

    if (!dmabuf)
        return 0;

    if (priv) {
        if (!nv_rs_dmabuf_mutex_lock_until(&priv->lock, deadline))
            return -EBUSY;
        if (permanent) {
            WRITE_ONCE(priv->revoked, true);
            WRITE_ONCE(priv->suspended, false);
        } else if (!priv->revoked) {
            WRITE_ONCE(priv->suspended, true);
        }
        had_peer = priv->peer_mapped || priv->mapped > 0;
        mutex_unlock(&priv->lock);
        if (permanent && nv_rs_dmabuf_zap_cpu_mappings_bounded(dmabuf, priv, deadline, true))
            return -EBUSY;
    }

    if (priv && !had_peer)
        return 0;

    if (nv_rs_dmabuf_invalidate_bounded(dmabuf, priv, deadline, permanent))
        return -EBUSY;

    if (had_peer && priv) {
        unsigned long rem = nv_rs_dmabuf_rem_jiffies(deadline, 5 * HZ);
        long fence_rc = nv_rs_dmabuf_resv_wait(dmabuf, (long)rem);
        bool fences_done;

        if (fence_rc == 0)
            pr_warn("nvidia_rs: dma-buf bar1 revoke: fence wait timed out with %u mapping(s)\n",
                    READ_ONCE(priv->mapped));
        rem = nv_rs_dmabuf_rem_jiffies(deadline, 10 * HZ);
        if (!wait_event_timeout(priv->unmap_wq, READ_ONCE(priv->mapped) == 0, rem))
            pr_warn("nvidia_rs: dma-buf bar1 revoke: timed out waiting for %u importer mapping(s)\n",
                    READ_ONCE(priv->mapped));
        fences_done = (fence_rc > 0) || (nv_rs_dmabuf_resv_wait(dmabuf, 0) > 0);
        if (READ_ONCE(priv->mapped) > 0 || !fences_done) {
            ret = -EBUSY;
        } else if (nv_rs_dmabuf_mutex_lock_until(&priv->lock, deadline)) {
            if (!priv->mapped)
                priv->peer_mapped = false;
            mutex_unlock(&priv->lock);
        }
    } else if (!priv && dmabuf->resv) {
        unsigned long rem = nv_rs_dmabuf_rem_jiffies(deadline, 5 * HZ);
        long fence_rc = nv_rs_dmabuf_resv_wait(dmabuf, (long)rem);

        if (fence_rc == 0 && nv_rs_dmabuf_resv_wait(dmabuf, 0) <= 0)
            ret = -EBUSY;
    }
    return ret;
}
EXPORT_SYMBOL(nv_rs_dmabuf_ext_revoke_bar1);

int nv_rs_dmabuf_ext_commit_bar1_until(struct dma_buf *dmabuf,
                                       struct nv_rs_dmabuf_priv *priv,
                                       bool permanent,
                                       bool has_deadline,
                                       unsigned long deadline)
{
    if (!priv)
        return 0;
    if (permanent) {
        if (has_deadline) {
            if (!time_after(deadline, jiffies) ||
                !nv_rs_dmabuf_mutex_lock_until(&priv->lock, deadline))
                return -EBUSY;
        } else {
            mutex_lock(&priv->lock);
        }
        WRITE_ONCE(priv->revoked, true);
        WRITE_ONCE(priv->suspended, false);
        mutex_unlock(&priv->lock);
    }
    if (has_deadline)
        return nv_rs_dmabuf_zap_cpu_mappings_bounded(dmabuf ? dmabuf : priv->dmabuf,
                                                     priv, deadline, permanent);
    nv_rs_dmabuf_zap_cpu_mappings(priv);
    return 0;
}
EXPORT_SYMBOL(nv_rs_dmabuf_ext_commit_bar1_until);

/* silent-ok: unbounded (has_deadline=false) external BAR1 commit cannot fail */
void nv_rs_dmabuf_ext_commit_bar1(struct nv_rs_dmabuf_priv *priv, bool permanent)
{
    (void)nv_rs_dmabuf_ext_commit_bar1_until(NULL, priv, permanent, false, 0);
}
EXPORT_SYMBOL(nv_rs_dmabuf_ext_commit_bar1);

int nv_rs_dmabuf_ext_restore_bar1_until(struct nv_rs_dmabuf_priv *priv,
                                        bool has_deadline,
                                        unsigned long deadline)
{
    if (!priv)
        return 0;
    if (has_deadline) {
        if (!time_after(deadline, jiffies) ||
            !nv_rs_dmabuf_mutex_lock_until(&priv->lock, deadline))
            return -EBUSY;
    } else {
        mutex_lock(&priv->lock);
    }
    if (!priv->revoked)
        WRITE_ONCE(priv->suspended, false);
    mutex_unlock(&priv->lock);
    return 0;
}
EXPORT_SYMBOL(nv_rs_dmabuf_ext_restore_bar1_until);

/* silent-ok: unbounded (has_deadline=false) external BAR1 restore cannot fail */
void nv_rs_dmabuf_ext_restore_bar1(struct nv_rs_dmabuf_priv *priv)
{
    (void)nv_rs_dmabuf_ext_restore_bar1_until(priv, false, 0);
}
EXPORT_SYMBOL(nv_rs_dmabuf_ext_restore_bar1);

void nv_rs_dmabuf_ext_release(struct nv_rs_dmabuf_priv *priv)
{
    if (!priv)
        return;
    mutex_lock(&nv_rs_dmabuf_list_lock);
    if (!list_empty(&priv->list))
        list_del_init(&priv->list);
    atomic_dec(&nv_rs_dmabuf_live_count);
    atomic_inc(&nv_rs_dmabuf_release_seq);
    mutex_unlock(&nv_rs_dmabuf_list_lock);
    wake_up_all(&nv_rs_dmabuf_release_wq);
    nv_rs_dmabuf_free_priv(priv);
}
EXPORT_SYMBOL(nv_rs_dmabuf_ext_release);

struct dma_buf *nv_rs_dmabuf_export_bar1(struct pci_dev *pdev,
                                         u64 bar1_offset,
                                         u64 size)
{
    resource_size_t bar1_start, bar1_len;
    struct nv_rs_dmabuf_extent ext;
    u64 static_limit = 0;

    if (!pdev || size == 0 || (size & (PAGE_SIZE - 1)) || (bar1_offset & (PAGE_SIZE - 1)))
        return ERR_PTR(-EINVAL);
    /* No object of the RM stands behind a raw offset: nothing would keep its memory in place. */
    if (nv_rs_rmapi_gtt_evict_enabled())
        return ERR_PTR(-EOPNOTSUPP);

    bar1_start = pci_resource_start(pdev, nv_rs_pci_bar_index(pdev, 1));
    bar1_len = pci_resource_len(pdev, nv_rs_pci_bar_index(pdev, 1));
    if (!bar1_start || bar1_offset >= (u64)bar1_len || size > (u64)bar1_len - bar1_offset)
        return ERR_PTR(-ERANGE);
    if (nv_rs_rmapi_pdev_bar1_static_limit(pdev, &static_limit) &&
        (bar1_offset >= static_limit || size > static_limit - bar1_offset))
        return ERR_PTR(-ERANGE);

    ext.bar1_phys = bar1_start + (resource_size_t)bar1_offset;
    ext.size = size;

    return nv_rs_dmabuf_create_internal(pdev, 0, 0, 0, 1, size, false, &ext, 1, NULL, 0);
}
EXPORT_SYMBOL(nv_rs_dmabuf_export_bar1);

int nv_rs_dmabuf_export_bar1_fd(struct pci_dev *pdev,
                                u64 bar1_offset,
                                u64 size)
{
    struct dma_buf *dmabuf;
    int fd;

    dmabuf = nv_rs_dmabuf_export_bar1(pdev, bar1_offset, size);
    if (IS_ERR(dmabuf))
        return PTR_ERR(dmabuf);

    fd = dma_buf_fd(dmabuf, O_RDWR | O_CLOEXEC);
    if (fd < 0)
        dma_buf_put(dmabuf);
    return fd;
}
EXPORT_SYMBOL(nv_rs_dmabuf_export_bar1_fd);
#else /* !NV_RS_GPL_DMABUF */
unsigned int nv_rs_dmabuf_topo_check_override(void) { return 0; }
struct dma_buf *nv_rs_dmabuf_export_bar1(struct pci_dev *pdev, u64 bar1_offset, u64 size)
{ (void)pdev; (void)bar1_offset; (void)size; return ERR_PTR(-EOPNOTSUPP); }
EXPORT_SYMBOL(nv_rs_dmabuf_export_bar1);
int nv_rs_dmabuf_export_bar1_fd(struct pci_dev *pdev, u64 bar1_offset, u64 size)
{ (void)pdev; (void)bar1_offset; (void)size; return -EOPNOTSUPP; }
EXPORT_SYMBOL(nv_rs_dmabuf_export_bar1_fd);
struct dma_buf *nv_rs_dmabuf_export_create(struct pci_dev *pdev, u64 owner, u32 h_client,
    u32 gpu_id, u32 total_objects, u64 total_size, bool allow_mmap,
    const struct nv_rs_dmabuf_extent *extents, u32 num_extents,
    const struct nv_rs_dmabuf_pin *pins, u32 num_pins)
{
    (void)pdev; (void)owner; (void)h_client; (void)gpu_id; (void)total_objects;
    (void)total_size; (void)allow_mmap; (void)extents; (void)num_extents;
    (void)pins; (void)num_pins;
    return ERR_PTR(-EOPNOTSUPP);
}
int nv_rs_dmabuf_reserve_fd(struct nv_rs_dmabuf_pending *pending, struct dma_buf *dmabuf)
{ (void)pending; (void)dmabuf; return -EOPNOTSUPP; }
void nv_rs_dmabuf_publish_fd(struct nv_rs_dmabuf_pending *pending, bool delivered)
{ (void)pending; (void)delivered; }
int nv_rs_dmabuf_export_append_fd(int fd, u64 owner, u32 h_client, u32 gpu_id,
    u32 total_objects, u32 index, const struct nv_rs_dmabuf_extent *extents,
    u32 num_extents, const struct nv_rs_dmabuf_pin *pins, u32 num_pins)
{
    (void)fd; (void)owner; (void)h_client; (void)gpu_id; (void)total_objects;
    (void)index; (void)extents; (void)num_extents; (void)pins; (void)num_pins;
    return -EOPNOTSUPP;
}
void nv_rs_dmabuf_revoke_pdev(struct pci_dev *pdev, struct nv_rs_dmabuf_removal *removal)
{ (void)pdev; if (removal) { INIT_LIST_HEAD(&removal->list); removal->pdev = pdev; } }
void nv_rs_dmabuf_revoke_all_pdev(struct pci_dev *pdev) { (void)pdev; }
void nv_rs_dmabuf_revoke_dyn_bar1(struct pci_dev *pdev) { (void)pdev; }
bool nv_rs_dmabuf_any_live(void) { return false; }
void nv_rs_dmabuf_revoke_bar1_above(struct pci_dev *pdev, u64 static_end) { (void)pdev; (void)static_end; }
void nv_rs_dmabuf_drop_pdev_pins(struct pci_dev *pdev) { (void)pdev; }
void nv_rs_dmabuf_removal_done(struct nv_rs_dmabuf_removal *removal) { (void)removal; }
int nv_rs_dmabuf_register_block_pdev(struct pci_dev *pdev) { (void)pdev; return 0; }
void nv_rs_dmabuf_unregister_block_pdev(struct pci_dev *pdev) { (void)pdev; }
void nv_rs_dmabuf_block_pdev(struct pci_dev *pdev, bool blocked) { (void)pdev; (void)blocked; }
void nv_rs_dmabuf_block_pdev_reason(struct pci_dev *pdev, u32 reason_mask, bool blocked)
{ (void)pdev; (void)reason_mask; (void)blocked; }
u64 nv_rs_dmabuf_block_pdev_pm(struct pci_dev *pdev) { (void)pdev; return 0; }
int nv_rs_dmabuf_aer_init(void) { return 0; }
void nv_rs_dmabuf_invalidate_pdev_nowait(struct pci_dev *pdev) { (void)pdev; }
int nv_rs_dmabuf_quiesce_pdev_bounded(struct pci_dev *pdev, unsigned long deadline, bool permanent)
{ (void)pdev; (void)deadline; (void)permanent; return 0; }
void nv_rs_dmabuf_commit_pdev_suspend(struct pci_dev *pdev) { (void)pdev; }
int nv_rs_dmabuf_commit_pdev_suspend_bounded(struct pci_dev *pdev, unsigned long deadline)
{ (void)pdev; (void)deadline; return 0; }
void nv_rs_dmabuf_restore_pdev(struct pci_dev *pdev) { (void)pdev; }
void nv_rs_dmabuf_restore_unblocked_pdev(struct pci_dev *pdev) { (void)pdev; }
u64 nv_rs_dmabuf_block_pdev_runtime(struct pci_dev *pdev, bool *was_held)
{ (void)pdev; if (was_held) *was_held = false; return 0; }
void nv_rs_dmabuf_mark_runtime_committed(struct pci_dev *pdev, u64 expected_rt_gen)
{ (void)pdev; (void)expected_rt_gen; }
bool nv_rs_dmabuf_rollback_runtime_bounded(struct pci_dev *pdev, unsigned long deadline, u64 expected_rt_gen)
{ (void)pdev; (void)deadline; (void)expected_rt_gen; return true; }
bool nv_rs_dmabuf_restore_runtime_bounded(struct pci_dev *pdev, unsigned long deadline, u64 expected_rt_gen)
{ (void)pdev; (void)deadline; (void)expected_rt_gen; return true; }
void nv_rs_dmabuf_restore_runtime_gen(struct pci_dev *pdev, u64 expected_rt_gen)
{ (void)pdev; (void)expected_rt_gen; }
void nv_rs_dmabuf_restore_pdev_bounded(struct pci_dev *pdev, unsigned long deadline, u64 expected_pm_gen)
{ (void)pdev; (void)deadline; (void)expected_pm_gen; }
void nv_rs_dmabuf_restore_aer_pdev(struct pci_dev *pdev) { (void)pdev; }
void nv_rs_dmabuf_flush_aer_invalidations(void) {}
struct nv_rs_dmabuf_priv *nv_rs_dmabuf_ext_register(struct pci_dev *pdev, struct dma_buf *dmabuf,
    loff_t mmap_offset, loff_t mmap_size)
{ (void)pdev; (void)dmabuf; (void)mmap_offset; (void)mmap_size; return ERR_PTR(-EOPNOTSUPP); }
EXPORT_SYMBOL(nv_rs_dmabuf_ext_register);
int nv_rs_dmabuf_ext_attach_check(struct nv_rs_dmabuf_priv *priv, struct dma_buf_attachment *attachment)
{ (void)priv; (void)attachment; return -EOPNOTSUPP; }
EXPORT_SYMBOL(nv_rs_dmabuf_ext_attach_check);
int nv_rs_dmabuf_ext_map_begin(struct nv_rs_dmabuf_priv *priv) { (void)priv; return -EOPNOTSUPP; }
EXPORT_SYMBOL(nv_rs_dmabuf_ext_map_begin);
void nv_rs_dmabuf_ext_mark_peer_mapped(struct nv_rs_dmabuf_priv *priv) { (void)priv; }
EXPORT_SYMBOL(nv_rs_dmabuf_ext_mark_peer_mapped);
void nv_rs_dmabuf_ext_map_end(struct nv_rs_dmabuf_priv *priv) { (void)priv; }
EXPORT_SYMBOL(nv_rs_dmabuf_ext_map_end);
bool nv_rs_dmabuf_ext_is_unavailable(struct nv_rs_dmabuf_priv *priv) { (void)priv; return true; }
EXPORT_SYMBOL(nv_rs_dmabuf_ext_is_unavailable);
bool nv_rs_dmabuf_ext_is_cpu_unavailable(struct nv_rs_dmabuf_priv *priv) { (void)priv; return true; }
EXPORT_SYMBOL(nv_rs_dmabuf_ext_is_cpu_unavailable);
vm_fault_t nv_rs_dmabuf_ext_fault_pfn(struct nv_rs_dmabuf_priv *priv, struct vm_area_struct *vma,
    unsigned long address, unsigned long pfn)
{ (void)priv; (void)vma; (void)address; (void)pfn; return VM_FAULT_SIGBUS; }
EXPORT_SYMBOL(nv_rs_dmabuf_ext_fault_pfn);
bool nv_rs_dmabuf_ext_try_get(struct dma_buf *dmabuf) { (void)dmabuf; return false; }
EXPORT_SYMBOL(nv_rs_dmabuf_ext_try_get);
int nv_rs_dmabuf_ext_revoke_bar1(struct nv_rs_dmabuf_priv *priv, struct dma_buf *dmabuf,
    unsigned long deadline, bool permanent)
{ (void)priv; (void)dmabuf; (void)deadline; (void)permanent; return 0; }
EXPORT_SYMBOL(nv_rs_dmabuf_ext_revoke_bar1);
void nv_rs_dmabuf_ext_commit_bar1(struct nv_rs_dmabuf_priv *priv, bool permanent)
{ (void)priv; (void)permanent; }
EXPORT_SYMBOL(nv_rs_dmabuf_ext_commit_bar1);
int nv_rs_dmabuf_ext_commit_bar1_until(struct dma_buf *dmabuf, struct nv_rs_dmabuf_priv *priv,
    bool permanent, bool has_deadline, unsigned long deadline)
{ (void)dmabuf; (void)priv; (void)permanent; (void)has_deadline; (void)deadline; return 0; }
EXPORT_SYMBOL(nv_rs_dmabuf_ext_commit_bar1_until);
int nv_rs_dmabuf_ext_restore_bar1_until(struct nv_rs_dmabuf_priv *priv,
    bool has_deadline, unsigned long deadline)
{ (void)priv; (void)has_deadline; (void)deadline; return 0; }
EXPORT_SYMBOL(nv_rs_dmabuf_ext_restore_bar1_until);
void nv_rs_dmabuf_ext_restore_bar1(struct nv_rs_dmabuf_priv *priv) { (void)priv; }
EXPORT_SYMBOL(nv_rs_dmabuf_ext_restore_bar1);
void nv_rs_dmabuf_ext_release(struct nv_rs_dmabuf_priv *priv) { (void)priv; }
EXPORT_SYMBOL(nv_rs_dmabuf_ext_release);
void nv_rs_dmabuf_flush_unpins(void) {}
#endif /* NV_RS_GPL_DMABUF */

int nv_rs_p2p_get_pages(struct pci_dev *pdev,
                        u64 bar1_offset,
                        u64 length,
                        struct nv_rs_p2p_page_table **page_table)
{
    resource_size_t bar1_start, bar1_len;
    struct nv_rs_p2p_page_table *pt;
    u64 count, i;

    if (!pdev || !page_table || length == 0)
        return -EINVAL;
    /* As nv_rs_dmabuf_export_bar1. */
    if (nv_rs_rmapi_gtt_evict_enabled())
        return -EOPNOTSUPP;
    if ((bar1_offset & (NV_RS_P2P_PAGE_SIZE_64KB - 1)) ||
        (length & (NV_RS_P2P_PAGE_SIZE_64KB - 1)))
        return -EINVAL;

    bar1_start = pci_resource_start(pdev, nv_rs_pci_bar_index(pdev, 1));
    bar1_len = pci_resource_len(pdev, nv_rs_pci_bar_index(pdev, 1));
    if (!bar1_start || bar1_offset >= (u64)bar1_len || length > (u64)bar1_len - bar1_offset)
        return -ERANGE;

    count = length / NV_RS_P2P_PAGE_SIZE_64KB;
    if (count == 0 || count > (1ULL << 20))
        return -EINVAL;

    pt = kzalloc(sizeof(*pt), GFP_KERNEL);
    if (!pt)
        return -ENOMEM;

    pt->pages = kcalloc((size_t)count, sizeof(struct nv_rs_p2p_page *), GFP_KERNEL);
    if (!pt->pages) {
        kfree(pt);
        return -ENOMEM;
    }

    pt->version = 0x00010000u;
    pt->page_size = NV_RS_P2P_PAGE_SIZE_64KB;
    pt->entries = (u32)count;

    for (i = 0; i < count; i++) {
        pt->pages[i] = kzalloc(sizeof(struct nv_rs_p2p_page), GFP_KERNEL);
        if (!pt->pages[i]) {
            pt->entries = (u32)i;
            nv_rs_p2p_free_page_table(pt);
            return -ENOMEM;
        }
        pt->pages[i]->physical_address =
            (u64)bar1_start + bar1_offset + i * NV_RS_P2P_PAGE_SIZE_64KB;
        pt->pages[i]->registers_volatile = 0;
    }

    *page_table = pt;
    return 0;
}
EXPORT_SYMBOL(nv_rs_p2p_get_pages);

int nv_rs_p2p_free_page_table(struct nv_rs_p2p_page_table *page_table)
{
    u32 i;
    if (!page_table)
        return -EINVAL;
    if (page_table->pages) {
        for (i = 0; i < page_table->entries; i++)
            kfree(page_table->pages[i]);
        kfree(page_table->pages);
    }
    kfree(page_table);
    return 0;
}
EXPORT_SYMBOL(nv_rs_p2p_free_page_table);

int nv_rs_p2p_put_pages(struct nv_rs_p2p_page_table *page_table)
{
    return nv_rs_p2p_free_page_table(page_table);
}
EXPORT_SYMBOL(nv_rs_p2p_put_pages);
