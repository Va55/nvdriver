/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_PCI_ADAPTER_H
#define NV_RS_PCI_ADAPTER_H
#ifndef NV_RS_PCI_HOST_FIXTURE
#include <linux/list.h>
#include <linux/types.h>
#endif
struct pci_dev;
struct device;
struct task_struct;
struct nv_rs_pci;
struct nv_rs_dma_context;
/* Called only by this driver's PCI probe, after Linux has assigned ownership.
 * Does not initialize engines or claim CUDA readiness. */
int nv_rs_pci_open(struct pci_dev *pdev, struct nv_rs_pci **out);
/* Linux resource index of GPU BAR0 (0), BAR1 (1) or BAR3 (2); see pci_adapter.c. */
int nv_rs_pci_bar_index(struct pci_dev *pdev, unsigned int bar);
/* enable_resizable_bar: whether probe resizes BAR1 (false in builds without the ReBAR path). */
bool nv_rs_pci_resizable_bar_enabled(void);
/* NVreg_EnablePCIERelaxedOrderingMode: 0=off (stock default), 1=safe enable, 2=force enable. */
u32 nv_rs_pci_relaxed_ordering_mode(void);
/* Per-device authorization: true iff Relaxed Ordering is enabled and active on this PCI lease. */
bool nv_rs_pci_relaxed_ordering_active(struct nv_rs_pci *pci);
/* Per-device authorization: true iff pci_enable_atomic_ops_to_root(32|64) succeeded, the
 * endpoint itself advertises 32/64-bit AtomicOp completer support in PCI_EXP_DEVCAP2,
 * every intervening bridge supports AtomicOp routing without blocking egress, and the root
 * port does not block AtomicOp egress. */
bool nv_rs_pci_atomic_ops_enabled(struct nv_rs_pci *pci);
/* True iff nv_rs_pci_atomic_ops_enabled(pci) is true and the root port also advertises
 * PCI_EXP_DEVCAP2_ATOMIC_ROUTE for cross-root-port peer-to-peer AtomicOp routing. */
bool nv_rs_pci_atomic_ops_root_route(struct nv_rs_pci *pci);
/* Drain deferred Relaxed Ordering restore entries and drop their pci_dev references on module exit. */
void nv_rs_pci_ro_exit(void);
bool nv_rs_pci_get(struct nv_rs_pci *pci);
void nv_rs_pci_put(struct nv_rs_pci *pci);
struct device *nv_rs_pci_device(struct nv_rs_pci *pci);
void *nv_rs_pci_pdev(struct nv_rs_pci *pci);
bool nv_rs_pci_is_removed(struct nv_rs_pci *pci);
bool nv_rs_pci_is_disconnected(struct nv_rs_pci *pci);
bool nv_rs_pci_is_suspended(struct nv_rs_pci *pci);
/* Internal mapping metadata only. Caller retains the PCI lease throughout use;
 * mapped is this driver's kernel mapping, never a userspace-visible address.
 * Refuses missing mappings or current geometry that differs from the geometry
 * retained at mapping creation. Error paths leave the outputs unchanged. */
int nv_rs_pci_bar0_info(struct nv_rs_pci *,u64 *mapped,u64 *physical,u64 *bytes);
int nv_rs_pci_check_bar0_write32(struct nv_rs_pci *pci, u64 offset);
/* Caller quiesces engines/IRQs first; leases retain OS resources until drained.
 * `nv_rs_pci_finish_remove` reaps retained DMA only once the function is disconnected
 * (a bus-master drain alone does not prove GSP firmware has halted). */
void nv_rs_pci_mark_removed(struct nv_rs_pci *pci);
void nv_rs_pci_close_access(struct nv_rs_pci *pci);
void nv_rs_pci_set_aer_mmio_blocked(struct nv_rs_pci *pci, bool blocked);
bool nv_rs_pci_is_aer_mmio_blocked(struct nv_rs_pci *pci);
void nv_rs_pci_finish_remove(struct nv_rs_pci *pci);
int nv_rs_pci_power_get(struct nv_rs_pci *pci);
void nv_rs_pci_power_put(struct nv_rs_pci *pci);
void nv_rs_pci_power_put_autosuspend(struct nv_rs_pci *pci);
void nv_rs_pci_power_get_noresume(struct nv_rs_pci *pci);
int nv_rs_pci_dev_power_get_if_active(struct pci_dev *pdev);
bool nv_rs_pci_dev_pm_may_need_wake(struct pci_dev *pdev);
void nv_rs_pci_dev_power_put_autosuspend(struct pci_dev *pdev);
#ifndef NV_RS_PCI_HOST_FIXTURE
struct nv_rs_pci_pm_hold {
    struct list_head node;
    struct nv_rs_pci *pci;
    bool active;
};
int nv_rs_pci_pm_hold_acquire(struct nv_rs_pci *pci, struct nv_rs_pci_pm_hold *hold);
void nv_rs_pci_pm_hold_release(struct nv_rs_pci_pm_hold *hold);
void nv_rs_pci_pm_holds_retire_all(struct nv_rs_pci *pci);
void nv_rs_pci_pm_lendable_add(struct nv_rs_pci *pci);
void nv_rs_pci_pm_lendable_remove(struct nv_rs_pci *pci);
bool nv_rs_pci_pm_any_open(struct nv_rs_pci *pci);
bool nv_rs_pci_pm_only_lendable(struct nv_rs_pci *pci, unsigned int others);
void nv_rs_pci_pm_lend(struct nv_rs_pci *pci);
void nv_rs_pci_pm_unlend(struct nv_rs_pci *pci);
#endif
void nv_rs_pci_pm_resume_enter(struct nv_rs_pci *pci);
void nv_rs_pci_pm_resume_leave(struct nv_rs_pci *pci);
bool nv_rs_pci_is_pm_resuming_current(struct nv_rs_pci *pci);
bool nv_rs_pci_is_pm_resume_caller(struct nv_rs_pci *pci);
void nv_rs_pci_pm_resume_set_rt_task(struct nv_rs_pci *pci, struct task_struct *task);
void nv_rs_pci_pm_runtime_err_schedule(struct nv_rs_pci *pci,
                                       bool (*can_retry)(struct pci_dev *pdev));
void nv_rs_pci_pm_runtime_err_flush(struct nv_rs_pci *pci);
void nv_rs_pci_pm_runtime_err_stop(struct nv_rs_pci *pci);
int nv_rs_pci_negotiate_dma(struct nv_rs_pci *pci, unsigned int bits);
int nv_rs_pci_dma_acquire(struct nv_rs_pci *pci, unsigned int bits);
int nv_rs_pci_widen_dma(struct nv_rs_pci *pci, unsigned int bits);
void nv_rs_pci_dma_release(struct nv_rs_pci *pci);
void nv_rs_pci_abandon_dma_context(struct nv_rs_pci *pci, struct nv_rs_dma_context *ctx,
                                   struct nv_rs_dma_context **next);
void nv_rs_pci_retire_gsp_dma(struct nv_rs_pci *pci);
int nv_rs_pci_retained_dma_register(void);
void nv_rs_pci_retained_dma_unregister(void);
/* Enable returns -EIO only after attempting to set PCI_COMMAND_MASTER. */
int nv_rs_pci_bus_master(struct nv_rs_pci *pci, bool enable);
int nv_rs_pci_aer_restore_bus_master(struct nv_rs_pci *pci);
int nv_rs_pci_aer_enable_mmu_flush(struct nv_rs_pci *pci);
bool nv_rs_pci_aer_quiesce_until(struct nv_rs_pci *pci, bool revoke_dma,
                                 unsigned long deadline);
int nv_rs_pci_bus_master_disable_for_gen(struct nv_rs_pci *pci, u64 expected_gen);
/* Revoke Bus Master enable authority and clear PCI_COMMAND_MASTER under p->access
 * on lost-device PM suspend so no concurrent boot worker can re-enable Bus Master. */
void nv_rs_pci_revoke_bus_master_for_suspend(struct nv_rs_pci *pci);
bool nv_rs_pci_clear_suspend_dma_revoked(struct nv_rs_pci *pci);
bool nv_rs_pci_is_suspend_dma_revoked(struct nv_rs_pci *pci);
void nv_rs_pci_set_aer_recovering(struct nv_rs_pci *pci, bool recovering);
bool nv_rs_pci_is_aer_recovering(struct nv_rs_pci *pci);
u64 nv_rs_pci_suspend_dma_gen(struct nv_rs_pci *pci);
void nv_rs_pci_advance_suspend_dma_gen(struct nv_rs_pci *pci);
/* Process-context metadata lookup only; acquires/releases the target PCI ref.
 * Inputs stay wide until validated, before PCI_DEVFN can truncate them. */
/* Disable bus mastering, verify it in PCI config, and drain pending transactions. */
int nv_rs_pci_quiesce_dma(struct nv_rs_pci *pci);
int nv_rs_pci_quiesce_retained_dma(struct nv_rs_pci *pci);
int nv_rs_pci_save_state_master_disabled(struct pci_dev *pdev);
int nv_rs_pci_flr_unbound(struct pci_dev *pdev);
void nv_rs_pci_retain_devinit_dma(struct nv_rs_pci *pci);
int nv_rs_pci_drain_removed_dma(struct nv_rs_pci *pci);
/* Takes a PCI reference for the deferred LiveEngine DMA handoff. */
void nv_rs_pci_retain_removed_dma(struct nv_rs_pci *pci);
int nv_rs_pci_function_present(struct nv_rs_pci *pci, u32 domain, u32 bus,
                               u32 slot, u32 function, bool *present);
/* Read-only target config access. Missing target is ENOENT, disconnected owner
 * or target ENODEV, PCI read failure EIO. A successful ffffffff is a value. */
int nv_rs_pci_read_config32(struct nv_rs_pci *pci, u32 domain, u32 bus,
                           u32 slot, u32 function, u32 offset, u32 *value);
int nv_rs_pci_bar2_map(struct nv_rs_pci *pci, u64 bytes);
void nv_rs_pci_bar2_unmap(struct nv_rs_pci *pci);
int nv_rs_pci_bar2_read32(struct nv_rs_pci *pci, u64 offset, u32 *value);
int nv_rs_pci_bar2_write32(struct nv_rs_pci *pci, u64 offset, u32 value);
int nv_rs_pci_bar1_bytes(struct nv_rs_pci *pci, u64 *bytes);
int nv_rs_pci_bar1_map(struct nv_rs_pci *pci, u64 offset, u64 bytes);
void nv_rs_pci_bar1_unmap(struct nv_rs_pci *pci);
int nv_rs_pci_bar1_read32(struct nv_rs_pci *pci, u64 offset, u32 *value);
int nv_rs_pci_bar1_write32(struct nv_rs_pci *pci, u64 offset, u32 value);
int nv_rs_pci_bar1_zero_wc(struct nv_rs_pci *pci, u64 offset, u64 bytes);
int nv_rs_pci_bar1_zero(struct nv_rs_pci *pci, u64 offset, u64 bytes);
int nv_rs_pci_bar1_wc_map(struct nv_rs_pci *pci, u64 start, u64 offset, u64 bytes);
int nv_rs_pci_bar2_wc_map(struct nv_rs_pci *pci, u64 start, u64 bytes);
void nv_rs_pci_bar1_wc_unmap(struct nv_rs_pci *pci);
void nv_rs_pci_bar2_wc_unmap(struct nv_rs_pci *pci);
int nv_rs_pci_bar1_wc_read64(struct nv_rs_pci *pci, u64 rel_off, u64 *value);
int nv_rs_pci_bar1_wc_read_block(struct nv_rs_pci *pci, u64 rel_off, u64 *vals, u32 count);
int nv_rs_pci_bar1_wc_write64(struct nv_rs_pci *pci, u64 rel_off, u64 value);
int nv_rs_pci_bar1_wc_write64_batch(struct nv_rs_pci *pci, u64 rel_off,
                                    const u64 *vals, u32 count);
int nv_rs_pci_bar1_wc_zero64_batch(struct nv_rs_pci *pci, u64 rel_off, u32 count);
/* Copies len bytes (multiples of 4) of src to rel_off of the write-combined BAR1/BAR2 mapping. */
int nv_rs_pci_bar1_wc_write_bytes(struct nv_rs_pci *pci, u64 rel_off, const u8 *src, u64 len);
int nv_rs_pci_bar1_wc_write_words(struct nv_rs_pci *pci, u64 rel_off, const u32 *words, u32 count);
int nv_rs_pci_bar1_wc_fill32(struct nv_rs_pci *pci, u64 rel_off, u32 value, u32 count);
int nv_rs_pci_bar1_wc_write_vram_ptes(struct nv_rs_pci *pci, u64 rel_off, u64 phys_start,
                                      u64 step_bytes, u64 flags, u32 count);
int nv_rs_pci_bar1_wc_write_sysmem_ptes(struct nv_rs_pci *pci, u64 rel_off, const u64 *dmas,
                                        u64 flags, u32 count);
int nv_rs_pci_read32(struct nv_rs_pci *pci, u64 offset, u32 *value);
int nv_rs_pci_write32(struct nv_rs_pci *pci, u64 offset, u32 value);
/* Byte access, for the legacy VGA registers behind BAR0. */
int nv_rs_pci_read8(struct nv_rs_pci *pci, u64 offset, u32 *value);
int nv_rs_pci_write8(struct nv_rs_pci *pci, u64 offset, u32 value);
/* Checked BAR0 write with a non-sleeping callback serialized against AER and suspend. */
int nv_rs_pci_write32_boot(struct nv_rs_pci *pci, u64 offset, u32 value,
                           void (*before_write)(void *), void *ctx, u64 deadline_ns);
int nv_rs_pci_write32_pair_boot(struct nv_rs_pci *pci, u64 first, u32 first_value,
                                u64 second, u32 second_value);
int nv_rs_pci_write32_unless_suspend_revoked(struct nv_rs_pci *pci, u64 offset, u32 value);
/* Same as above, running a non-sleeping callback after authorization and before writel. */
int nv_rs_pci_write32_after_unless_suspend_revoked(struct nv_rs_pci *pci, u64 offset, u32 value,
                                                   void (*before_write)(void *), void *ctx);
/* Execute a non-sleeping callback under p->access iff the PCI lease is neither
 * removed (-ENODEV) nor suspend-DMA-revoked (-EIO). */
int nv_rs_pci_call_unless_suspend_revoked(struct nv_rs_pci *pci,
                                          void (*fn)(void *),
                                          void *ctx);
/* Runs the callback with IRQs disabled and serializes it against AER recovery (-EIO). */
int nv_rs_pci_call_while_operational(struct nv_rs_pci *pci, void (*fn)(void *), void *ctx);
/* Perform a release store `*dst = value` under p->access iff the PCI lease is
 * neither removed (-ENODEV) nor suspend-DMA-revoked (-EIO). With reject_aer,
 * a recovering lease returns -EIO without storing. */
int nv_rs_pci_store_queue_word(struct nv_rs_pci *pci, u32 *dst, u32 value, bool reject_aer);
int nv_rs_pci_store_u32_release_unless_suspend_revoked(struct nv_rs_pci *pci,
                                                       u32 *dst,
                                                       u32 value);
/* Publish session state under p->access only for the current live DMA generation. */
int nv_rs_pci_store_u32_release_for_gen(struct nv_rs_pci *pci, u32 *dst,
                                       u32 value, u64 generation);
int nv_rs_pci_bar0_read64(struct nv_rs_pci *pci, u64 offset, u64 *value);
int nv_rs_pci_bar0_write64(struct nv_rs_pci *pci, u64 offset, u64 value);
int nv_rs_pci_bar0_is_zero64(struct nv_rs_pci *pci, u64 offset, u32 count, bool *all_zero);
int nv_rs_pci_bar0_fill32(struct nv_rs_pci *pci, u64 offset, u32 value, u32 count);
int nv_rs_pci_bar0_write_vram_ptes(struct nv_rs_pci *pci, u64 offset, u64 phys_start,
                                   u64 step_bytes, u64 flags, u32 count);
int nv_rs_pci_bar0_write_sysmem_ptes(struct nv_rs_pci *pci, u64 offset, const u64 *dmas,
                                     u64 flags, u32 count);
/* Hardirq callers hold a PCI lease; close/synchronize IRQs before remove.
 * No sleeping or register-RMW serialization is provided by these primitives. */
int nv_rs_pci_read32_irq(struct nv_rs_pci *pci, u64 offset, u32 *value);
int nv_rs_pci_write32_irq(struct nv_rs_pci *pci, u64 offset, u32 value);
int nv_rs_pci_write32_irq_after(struct nv_rs_pci *pci, u64 offset, u32 value,
                                void (*before_write)(void *), void *ctx);
unsigned long nv_rs_pci_timer_irq_lock(struct nv_rs_pci *pci);
void nv_rs_pci_timer_irq_unlock(struct nv_rs_pci *pci, unsigned long flags);
unsigned long nv_rs_pci_fifo_irq_lock(struct nv_rs_pci *pci);
void nv_rs_pci_fifo_irq_unlock(struct nv_rs_pci *pci, unsigned long flags);
unsigned long nv_rs_pci_disp_irq_lock(struct nv_rs_pci *pci);
void nv_rs_pci_disp_irq_unlock(struct nv_rs_pci *pci, unsigned long flags);
void nv_rs_pci_context_wc_flush(void);
unsigned long nv_rs_pci_context_irq_lock(struct nv_rs_pci *pci);
void nv_rs_pci_context_irq_unlock(struct nv_rs_pci *pci, unsigned long flags);
unsigned long nv_rs_pci_pmu_mutex_lock(struct nv_rs_pci *pci);
void nv_rs_pci_pmu_mutex_unlock(struct nv_rs_pci *pci, unsigned long flags);
unsigned long nv_rs_pci_pmu_dmem_lock(struct nv_rs_pci *pci);
void nv_rs_pci_pmu_dmem_unlock(struct nv_rs_pci *pci, unsigned long flags);
void nv_rs_pci_mmu_invalidate_lock(struct nv_rs_pci *pci);
void nv_rs_pci_mmu_invalidate_unlock(struct nv_rs_pci *pci);
int nv_rs_pci_flush32(struct nv_rs_pci *pci, u64 offset, u32 *value);
#endif
