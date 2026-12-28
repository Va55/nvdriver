//! Shared RM API node-lock guard and lock-free native GSP DMA quarantine state.
//!
//! Kept separate from `gsp_bringup` so GA10x, UVM, and RM modules can coordinate node
//! locking and DMA quarantine without depending on the unified GSP bring-up module.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Maximum distinct GPUs tracked simultaneously in [`DmaQuarantineSet`] and DMA retirement slots.
pub(crate) const MAX_QUARANTINED_GPUS: usize = 16;

/// PM/AER DMA quarantine levels shared with `kernel-open/nvidia/pci_driver.c`.
pub(crate) const PM_QUARANTINE_NONE: u32 = 0;
pub(crate) const PM_QUARANTINE_PERMANENT: u32 = 2;
#[cfg(not(nv_rs_edu_guest))]
pub(crate) const PM_QUARANTINE_BOOT_IN_PROGRESS: u32 = 3;

#[cfg(not(test))]
unsafe extern "C" {
    fn nv_rs_rmapi_node_lock();
    fn nv_rs_rmapi_node_unlock();
}

#[cfg(not(test))]
pub(crate) struct NodeLockGuard;

#[cfg(not(test))]
impl NodeLockGuard {
    #[inline]
    pub(crate) fn acquire() -> Self {
        // SAFETY: `nv_rs_rmapi_node_lock` is provided by the C shim and paired with `Drop::drop`.
        unsafe { nv_rs_rmapi_node_lock() };
        Self
    }
}

#[cfg(not(test))]
impl Drop for NodeLockGuard {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: `self` was returned by `NodeLockGuard::acquire`, which holds the node lock.
        unsafe { nv_rs_rmapi_node_unlock() };
    }
}

/// Lock-free, fail-closed per-GPU unresolved DMA quarantine set.
///
/// Each occupied slot stores `u64::from(gpu_id) + 1` (`0` = empty) so `gpu_id == 0` is a
/// valid tracked GPU. If more than [`MAX_QUARANTINED_GPUS`] distinct GPUs ever enter
/// unresolved quarantine simultaneously, `overflow` latches `true` so queries fail closed
/// rather than silently dropping a quarantined GPU.
struct DmaQuarantineSet {
    entries: [AtomicU64; MAX_QUARANTINED_GPUS],
    overflow: AtomicBool,
}

impl DmaQuarantineSet {
    const fn new() -> Self {
        Self {
            entries: [const { AtomicU64::new(0) }; MAX_QUARANTINED_GPUS],
            overflow: AtomicBool::new(false),
        }
    }

    #[inline(never)]
    fn record(&self, gpu_id: u32) {
        let key = u64::from(gpu_id) + 1;
        for e in self.entries.iter() {
            let cur = e.load(Ordering::Acquire);
            if cur == key {
                return;
            }
            if cur == 0 {
                match e.compare_exchange(0, key, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => return,
                    Err(actual) if actual == key => return,
                    Err(_) => {}
                }
            }
        }
        self.overflow.store(true, Ordering::Release);
    }

    #[inline(never)]
    fn is_quarantined(&self, gpu_id: u32) -> bool {
        if self.overflow.load(Ordering::Acquire) {
            return true;
        }
        let key = u64::from(gpu_id) + 1;
        self.entries
            .iter()
            .any(|e| e.load(Ordering::Acquire) == key)
    }

    #[cfg(not(nv_rs_edu_guest))]
    fn any_matching(&self, matches: impl Fn(u32) -> bool) -> bool {
        self.overflow.load(Ordering::Acquire)
            || self.entries.iter().any(|entry| {
                let key = entry.load(Ordering::Acquire);
                key != 0 && matches((key - 1) as u32)
            })
    }

    #[cfg(test)]
    fn reset_for_test(&self) {
        self.overflow.store(false, Ordering::Release);
        for e in self.entries.iter() {
            e.store(0, Ordering::Release);
        }
    }
}

static NATIVE_DMA_QUARANTINE: DmaQuarantineSet = DmaQuarantineSet::new();

/// Returns `true` if `gpu_id` (or the fail-closed overflow latch) has unresolved native/skipped
/// GSP DMA quarantine.
#[inline(never)]
pub(crate) fn native_dma_quarantined(gpu_id: u32) -> bool {
    NATIVE_DMA_QUARANTINE.is_quarantined(gpu_id)
}

/// Records `gpu_id` as having unresolved native/skipped GSP DMA quarantine.
pub(crate) fn record_native_dma_quarantine(gpu_id: u32) {
    NATIVE_DMA_QUARANTINE.record(gpu_id);
}

/// Returns `true` when the overflow latch is set or any quarantined native GPU ID satisfies `matches`.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn any_native_dma_quarantine(matches: impl Fn(u32) -> bool) -> bool {
    NATIVE_DMA_QUARANTINE.any_matching(matches)
}

#[cfg(test)]
pub(crate) fn reset_native_quarantine_for_test() {
    NATIVE_DMA_QUARANTINE.reset_for_test();
}

#[cfg(test)]
pub(crate) fn test_quarantine_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dma_quarantine_set_tracks_gpu_zero_and_fails_closed_on_overflow() {
        let set = DmaQuarantineSet::new();
        assert!(!set.is_quarantined(0));
        assert!(!set.is_quarantined(0x100));

        set.record(0);
        set.record(0); // duplicate must not consume a second slot
        assert!(set.is_quarantined(0));
        assert!(!set.is_quarantined(1));

        for i in 1..MAX_QUARANTINED_GPUS as u32 {
            set.record(i);
            assert!(set.is_quarantined(i));
        }
        // Full without overflow: untracked GPU is still clean.
        assert!(!set.is_quarantined(0xdead_beef));

        // Recording a (MAX_QUARANTINED_GPUS + 1)-th distinct GPU latches fail-closed overflow.
        set.record(0x1234_5678);
        assert!(set.is_quarantined(0x1234_5678));
        assert!(set.is_quarantined(0xdead_beef));
    }
}
