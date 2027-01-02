/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_DMABUF_P2P_H
#define NV_RS_DMABUF_P2P_H

#include <linux/list.h>
#include <linux/mm_types.h>
#include <linux/types.h>

struct pci_dev;
struct dma_buf;
struct dma_buf_attachment;
struct vm_area_struct;
struct nv_rs_dmabuf_priv;

/* Page size enum matching NVIDIA GPUDirect RDMA P2P contract (64 KiB pages). */
#define NV_RS_P2P_PAGE_SIZE_64KB 0x00010000u

/* Upper bound on RM memory objects per exported dma-buf (mirrors stock 128-per-batch
 * multi-ioctl export up to 64K chunks = 128 GiB of 2 MiB VMM allocations). */
#define NV_RS_DMABUF_MAX_OBJECTS 65536u
/* Upper bound on BAR1 extents per export call (a non-contiguous allocation has several). */
#define NV_RS_DMABUF_MAX_EXTENTS (1u << 20)

struct nv_rs_p2p_page {
    u64 physical_address;
    u32 registers_volatile;
};

struct nv_rs_p2p_page_table {
    u32 version;
    u32 page_size;
    u32 entries;
    struct nv_rs_p2p_page **pages;
};

/* One physically contiguous piece of exported video memory. `bar1_phys` is a BAR1 bus
 * address for a static export, or the VRAM physical offset while a deferred export is
 * waiting for its first map. */
struct nv_rs_dmabuf_extent {
    phys_addr_t bar1_phys;
    u64 size;
};

/* Matches the Rust DmabufRange: a BAR1 offset, or a VRAM offset while placement is deferred. */
struct nv_rs_dmabuf_range {
    u64 bar1_offset;
    u64 size;
};

/* What an export's extents are, and what placing them needs (Rust BAR1_PLACED, BAR1_DEFERRED_*). */
enum nv_rs_dmabuf_bar1 {
    NV_RS_DMABUF_BAR1_PLACED = 0,           /* the extents are BAR1 bus addresses */
    NV_RS_DMABUF_BAR1_DEFERRED_STATIC = 1,  /* VRAM offsets, all inside the static 1:1 window */
    NV_RS_DMABUF_BAR1_DEFERRED_DYNAMIC = 2, /* VRAM offsets, some need the dynamic window */
};

/* The video backing of one exported RM memory object, pinned by the export (the Rust
 * DmabufPin): freeing the memory handle by any route leaves the frames allocated until the
 * dma-buf is released, as the original's export keeps its own reference to the memory. */
struct nv_rs_dmabuf_pin {
    u32 gpu;
    u32 scatter_id;
    u64 offset;
    u64 bytes;
    u64 dyn_bar1_cookie;
    u32 bar1_deferred; /* enum nv_rs_dmabuf_bar1 */
    /* Non-zero when the export uses the pre-GSP runtime BAR1 identity window, which
     * is retired when the runtime stops (revoked with dynamic BAR1 pins). */
    u32 runtime_bar1;
};

/* NVreg_GrdmaPciTopoCheckOverride */
unsigned int nv_rs_dmabuf_topo_check_override(void);

/* Export a single GPU BAR1/VRAM window as a mainline Linux dma-buf for P2PDMA
 * (ConnectX RDMA NICs, NVMe GPUDirect Storage / io_uring, PCIe FPGAs).
 * -EAGAIN: the GPU is runtime-suspended, or still recovering from a failed runtime resume
 * (rtd3_enable=1). The export neither wakes it nor waits for it, because `pdev` may have been
 * bound again; the caller resumes the binding it holds, which waits for a recovery, and retries. */
struct dma_buf *nv_rs_dmabuf_export_bar1(struct pci_dev *pdev,
                                         u64 bar1_offset,
                                         u64 size);

/* Export a single GPU BAR1/VRAM window directly as a userspace dma-buf fd; -EAGAIN as above. */
int nv_rs_dmabuf_export_bar1_fd(struct pci_dev *pdev,
                                u64 bar1_offset,
                                u64 size);

/* Create a new multi-extent dma-buf for NV_ESC_EXPORT_TO_DMABUF_FD (index == 0) from the first
 * num_pins objects (their pins and the extents they resolved to). Call with nv_rs_rmapi_lock
 * held, in the critical section that took the pins. On success the dma-buf owns the pins and
 * drops them when it is released; on failure they stay the caller's. Reserve its fd with
 * nv_rs_dmabuf_reserve_fd() after dropping the lock. */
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
                                           u32 num_pins);

/* A new dma-buf's fd is reserved before the reply is copied to the caller and installed only once
 * it has been: a reply that does not arrive leaves no fd, and no pin, behind. */
struct nv_rs_dmabuf_pending {
    struct dma_buf *dmabuf; /* NULL: nothing pending */
    int fd;
};

/* Reserve an O_CLOEXEC fd of the caller for `dmabuf` (from nv_rs_dmabuf_export_create() or
 * nv_rs_dmabuf_export_bar1()) and keep both in `pending`; returns the fd, or a negative errno
 * after dropping the reference. */
int nv_rs_dmabuf_reserve_fd(struct nv_rs_dmabuf_pending *pending, struct dma_buf *dmabuf);

/* After the reply copy: install the reserved fd if the reply reached the caller (`delivered`),
 * else release it and the dma-buf. Nothing to do when nothing is pending. */
void nv_rs_dmabuf_publish_fd(struct nv_rs_dmabuf_pending *pending, bool delivered);

/* Append the next batch of objects (index > 0) to an in-progress dma-buf fd. Call with
 * nv_rs_rmapi_lock held, like nv_rs_dmabuf_export_create(); the same pin ownership applies. */
int nv_rs_dmabuf_export_append_fd(int fd,
                                  u64 owner,
                                  u32 h_client,
                                  u32 gpu_id,
                                  u32 total_objects,
                                  u32 index,
                                  const struct nv_rs_dmabuf_extent *extents,
                                  u32 num_extents,
                                  const struct nv_rs_dmabuf_pin *pins,
                                  u32 num_pins);

/* A PCI device that is going away, from nv_rs_dmabuf_revoke_pdev() to
 * nv_rs_dmabuf_removal_done(): no dma-buf can be created over it in between. Lives on the
 * remover's stack. */
struct nv_rs_dmabuf_removal {
    struct list_head list;
    struct pci_dev *pdev;
};

/* Revoke the exports of a PCI device that is going away: refuse new exports over it, then
 * invalidate importer mappings, wait for their fences to retire and for every mapping to be
 * unmapped, and zap CPU mappings. Call without nv_rs_rmapi_lock, so RM calls do not wait behind
 * the importers. Then, with the lock held and before the GPU leaves the RM, drop their pins
 * (nv_rs_dmabuf_drop_pdev_pins(), which never waits), and once the device is gone end the
 * removal. Freeing exported memory needs no revoke: the export's pin keeps it. */
void nv_rs_dmabuf_revoke_pdev(struct pci_dev *pdev, struct nv_rs_dmabuf_removal *removal);
void nv_rs_dmabuf_revoke_all_pdev(struct pci_dev *pdev);
void nv_rs_dmabuf_revoke_dyn_bar1(struct pci_dev *pdev);
/* Whether an export of any GPU exists. */
bool nv_rs_dmabuf_any_live(void);
/* The static BAR1 window now ends at static_end: revoke the exports with an address above it. As
 * with a removal, the caller then drops their pins under nv_rs_rmapi_lock. */
void nv_rs_dmabuf_revoke_bar1_above(struct pci_dev *pdev, u64 static_end);
void nv_rs_dmabuf_drop_pdev_pins(struct pci_dev *pdev);
void nv_rs_dmabuf_removal_done(struct nv_rs_dmabuf_removal *removal);
#define NV_RS_DMABUF_BLOCK_AER            (1u << 0)
#define NV_RS_DMABUF_BLOCK_PM             (1u << 1)
#define NV_RS_DMABUF_BLOCK_AER_DISCONNECT (1u << 2)
#define NV_RS_DMABUF_BLOCK_RUNTIME        (1u << 3)
#define NV_RS_DMABUF_BLOCK_ALL            (NV_RS_DMABUF_BLOCK_AER | NV_RS_DMABUF_BLOCK_PM | NV_RS_DMABUF_BLOCK_RUNTIME)

int nv_rs_dmabuf_register_block_pdev(struct pci_dev *pdev);
void nv_rs_dmabuf_unregister_block_pdev(struct pci_dev *pdev);
void nv_rs_dmabuf_block_pdev(struct pci_dev *pdev, bool blocked);
void nv_rs_dmabuf_block_pdev_reason(struct pci_dev *pdev, u32 reason_mask, bool blocked);
u64 nv_rs_dmabuf_block_pdev_pm(struct pci_dev *pdev);
int nv_rs_dmabuf_aer_init(void);
void nv_rs_dmabuf_invalidate_pdev_nowait(struct pci_dev *pdev);
int nv_rs_dmabuf_quiesce_pdev_bounded(struct pci_dev *pdev, unsigned long deadline,
                                      bool permanent);
void nv_rs_dmabuf_commit_pdev_suspend(struct pci_dev *pdev);
int nv_rs_dmabuf_commit_pdev_suspend_bounded(struct pci_dev *pdev, unsigned long deadline);
void nv_rs_dmabuf_restore_pdev(struct pci_dev *pdev);
void nv_rs_dmabuf_restore_unblocked_pdev(struct pci_dev *pdev);
u64 nv_rs_dmabuf_block_pdev_runtime(struct pci_dev *pdev, bool *was_held);
void nv_rs_dmabuf_mark_runtime_committed(struct pci_dev *pdev, u64 expected_rt_gen);
bool nv_rs_dmabuf_rollback_runtime_bounded(struct pci_dev *pdev, unsigned long deadline,
                                           u64 expected_rt_gen);
bool nv_rs_dmabuf_restore_runtime_bounded(struct pci_dev *pdev, unsigned long deadline,
                                          u64 expected_rt_gen);
void nv_rs_dmabuf_restore_runtime_gen(struct pci_dev *pdev, u64 expected_rt_gen);
void nv_rs_dmabuf_restore_pdev_bounded(struct pci_dev *pdev, unsigned long deadline,
                                       u64 expected_pm_gen);
void nv_rs_dmabuf_restore_aer_pdev(struct pci_dev *pdev);
void nv_rs_dmabuf_flush_aer_invalidations(void);

/* External dma-buf (DRM PRIME vidmem) revoke-list registration and guard helpers. */
struct nv_rs_dmabuf_priv *nv_rs_dmabuf_ext_register(struct pci_dev *pdev,
                                                    struct dma_buf *dmabuf,
                                                    loff_t mmap_offset,
                                                    loff_t mmap_size);
int nv_rs_dmabuf_ext_attach_check(struct nv_rs_dmabuf_priv *priv,
                                  struct dma_buf_attachment *attachment);
int nv_rs_dmabuf_ext_map_begin(struct nv_rs_dmabuf_priv *priv);
void nv_rs_dmabuf_ext_mark_peer_mapped(struct nv_rs_dmabuf_priv *priv);
void nv_rs_dmabuf_ext_map_end(struct nv_rs_dmabuf_priv *priv);
bool nv_rs_dmabuf_ext_is_unavailable(struct nv_rs_dmabuf_priv *priv);
bool nv_rs_dmabuf_ext_is_cpu_unavailable(struct nv_rs_dmabuf_priv *priv);
vm_fault_t nv_rs_dmabuf_ext_fault_pfn(struct nv_rs_dmabuf_priv *priv,
                                      struct vm_area_struct *vma,
                                      unsigned long address,
                                      unsigned long pfn);
bool nv_rs_dmabuf_ext_try_get(struct dma_buf *dmabuf);
int nv_rs_dmabuf_ext_revoke_bar1(struct nv_rs_dmabuf_priv *priv,
                                 struct dma_buf *dmabuf,
                                 unsigned long deadline,
                                 bool permanent);
void nv_rs_dmabuf_ext_commit_bar1(struct nv_rs_dmabuf_priv *priv, bool permanent);
int nv_rs_dmabuf_ext_commit_bar1_until(struct dma_buf *dmabuf,
                                       struct nv_rs_dmabuf_priv *priv,
                                       bool permanent,
                                       bool has_deadline,
                                       unsigned long deadline);
int nv_rs_dmabuf_ext_restore_bar1_until(struct nv_rs_dmabuf_priv *priv,
                                        bool has_deadline, unsigned long deadline);
void nv_rs_dmabuf_ext_restore_bar1(struct nv_rs_dmabuf_priv *priv);
void nv_rs_dmabuf_ext_release(struct nv_rs_dmabuf_priv *priv);

/* Pins handed back by released dma-bufs are dropped from a work item that takes
 * nv_rs_rmapi_lock (a dma-buf can be released with that lock held). Flush it before the RM
 * state goes away. */
void nv_rs_dmabuf_flush_unpins(void);

/* Drop pins (rmapi_node.c, over the Rust memory table); _locked: nv_rs_rmapi_lock is held. */
void nv_rs_dmabuf_unpin_pins_locked(const struct nv_rs_dmabuf_pin *pins, u32 num_pins);
void nv_rs_dmabuf_unpin_pins(const struct nv_rs_dmabuf_pin *pins, u32 num_pins);

/* GPUDirect RDMA P2P page-table helpers over GPU BAR1 physical bus addresses. */
int nv_rs_p2p_get_pages(struct pci_dev *pdev,
                        u64 bar1_offset,
                        u64 length,
                        struct nv_rs_p2p_page_table **page_table);
int nv_rs_p2p_put_pages(struct nv_rs_p2p_page_table *page_table);
int nv_rs_p2p_free_page_table(struct nv_rs_p2p_page_table *page_table);

#endif /* NV_RS_DMABUF_P2P_H */
