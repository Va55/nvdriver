//! Decoupled foundation for GSP-RM retired mirror trees and pending client roots.
//!
//! When a GSP-RM `FREE` of a device tree or client root does not receive a confirmed
//! completion (or a root `ALLOC` reply is ambiguous), the handles may be reused by a
//! subsequent client before firmware finishes cleaning up the old state. This module
//! provides the pure, lock-free-of-globals data structures used to track:
//! - [`RetiredTree`]: a `(gpu, generation)` token identifying a retired device subtree
//!   independently of its numeric RM handles.
//! - [`PendingRoot`] and [`PendingRootTable`]: a bounded per-GPU table of unconfirmed
//!   client roots awaiting a confirmed firmware `FREE`.
//! - [`pending_root_free_confirmed`]: the RM status predicate that determines whether a
//!   `FREE` reply confirms a client root is absent in GSP-RM.
//!
//! Wired into `gsp_route.rs` by follow-up slice `1280-0b`.

#![cfg_attr(not(test), allow(dead_code))]

use core::sync::atomic::{AtomicU64, Ordering};

const ST_OBJECT_NOT_FOUND: u32 = nv_rs_core::rmapi::status::OBJECT_NOT_FOUND.0;
const ST_INVALID_CLIENT: u32 = nv_rs_core::rmapi::status::INVALID_CLIENT.0;

/// Maximum number of tracked pending client roots per GPU.
pub(crate) const MAX_PENDING_ROOTS_PER_GPU: usize = 64;

/// Total static capacity of [`PendingRootTable`] across all supported GPUs.
pub(crate) const PENDING_ROOTS_CAP: usize = MAX_PENDING_ROOTS_PER_GPU * crate::ga10x::MAX_GPUS;

/// A device tree whose GSP-RM `FREE` is unconfirmed: the GPU whose session holds it and
/// the non-zero generation of the `FREE` that left it.
///
/// Its handles can name other objects again, in a reassigned client and on any GPU, so
/// its mirrors are matched by this identity and never by handle alone.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct RetiredTree {
    pub(crate) gpu: u32,
    pub(crate) generation: u64,
}

static RETIRED_GENERATION: AtomicU64 = AtomicU64::new(1);

fn next_generation(counter: &AtomicU64) -> u64 {
    loop {
        let current = counter.load(Ordering::Relaxed);
        let generation = if current == 0 { 1 } else { current };
        let next = generation.wrapping_add(1);
        let next = if next == 0 { 1 } else { next };
        if counter
            .compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            return generation;
        }
    }
}

impl RetiredTree {
    /// Allocates the next monotonic, non-zero retired-tree identity for `gpu`.
    pub(crate) fn next(gpu: u32) -> Self {
        Self::next_from(&RETIRED_GENERATION, gpu)
    }

    fn next_from(counter: &AtomicU64, gpu: u32) -> Self {
        Self {
            gpu,
            generation: next_generation(counter),
        }
    }
}

/// A client root whose GSP-RM `ALLOC` reply was ambiguous (e.g., short reply or
/// post-publish timeout) or whose `free_client` `FREE` was not confirmed.
///
/// Never authorizes live device use (`find_root` never returns it), but reserves the
/// handle and keeps the root reachable from `ensure_client`, `free_client`, `close`,
/// and `sync_gpu` until a confirmed `FREE` or a complete successful `ALLOC` clears it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct PendingRoot {
    pub(crate) used: bool,
    pub(crate) gpu: u32,
    pub(crate) client: u32,
    pub(crate) owner: u64,
    pub(crate) orphaned: bool,
    /// `true` when recorded from an unconfirmed `free_client` (the caller asked to free
    /// this root and any retired device trees on `(gpu, client)` belong to the same
    /// client); `false` when recorded from an ambiguous `ensure_client` `ALLOC` (where
    /// retired trees may belong to an earlier client).
    pub(crate) from_free: bool,
    /// Number of deferred retry attempts made for this orphaned pending root.
    pub(crate) deferred_retries: u8,
}

/// Sentinel empty slot for [`PendingRootTable`].
pub(crate) const EMPTY_PENDING_ROOT: PendingRoot = PendingRoot {
    used: false,
    gpu: 0,
    client: 0,
    owner: 0,
    orphaned: false,
    from_free: false,
    deferred_retries: 0,
};

enum SlotLookup {
    Existing(usize),
    Fresh(usize),
    Full,
}

/// Fixed-capacity table of [`PendingRoot`] entries bounded per GPU by
/// [`MAX_PENDING_ROOTS_PER_GPU`].
pub(crate) struct PendingRootTable {
    entries: [PendingRoot; PENDING_ROOTS_CAP],
}

impl PendingRootTable {
    /// Creates an empty pending-root table suitable for `static` initialization.
    pub(crate) const fn new() -> Self {
        Self {
            entries: [EMPTY_PENDING_ROOT; PENDING_ROOTS_CAP],
        }
    }

    /// Returns a shared slice of all table slots.
    pub(crate) fn entries(&self) -> &[PendingRoot; PENDING_ROOTS_CAP] {
        &self.entries
    }

    /// Returns a mutable slice of all table slots.
    pub(crate) fn entries_mut(&mut self) -> &mut [PendingRoot; PENDING_ROOTS_CAP] {
        &mut self.entries
    }

    /// Returns the slot at `idx`, if in bounds.
    pub(crate) fn get(&self, idx: usize) -> Option<&PendingRoot> {
        self.entries.get(idx)
    }

    /// Returns a mutable reference to the slot at `idx`, if in bounds.
    pub(crate) fn get_mut(&mut self, idx: usize) -> Option<&mut PendingRoot> {
        self.entries.get_mut(idx)
    }

    /// Finds the slot index of an active pending root for `(gpu, client)`.
    pub(crate) fn find(&self, gpu: u32, client: u32) -> Option<usize> {
        self.entries
            .iter()
            .position(|e| e.used && e.gpu == gpu && e.client == client)
    }

    /// Finds the first non-orphaned pending root matching `(client, owner)` on any GPU.
    pub(crate) fn find_owned_any(&self, client: u32, owner: u64) -> Option<usize> {
        self.entries
            .iter()
            .position(|e| e.used && !e.orphaned && e.client == client && e.owner == owner)
    }

    /// Shared per-GPU occupancy and free-slot scan for `has_slot`, `has_fresh_slot`, and `record`.
    fn lookup_slot(&self, gpu: u32, client: Option<u32>) -> SlotLookup {
        let mut gpu_used = 0usize;
        let mut free_idx = None;
        for (idx, e) in self.entries.iter().enumerate() {
            if e.used {
                if e.gpu == gpu {
                    if client == Some(e.client) {
                        return SlotLookup::Existing(idx);
                    }
                    gpu_used += 1;
                }
            } else if free_idx.is_none() {
                free_idx = Some(idx);
            }
        }
        match free_idx {
            Some(idx) if gpu_used < MAX_PENDING_ROOTS_PER_GPU => SlotLookup::Fresh(idx),
            _ => SlotLookup::Full,
        }
    }

    /// Returns `true` if `(gpu, client)` already has an entry or `gpu` has capacity for a
    /// new pending-root slot.
    pub(crate) fn has_slot(&self, gpu: u32, client: u32) -> bool {
        !matches!(self.lookup_slot(gpu, Some(client)), SlotLookup::Full)
    }

    /// Returns `true` if `gpu` has capacity for a brand-new pending-root entry.
    pub(crate) fn has_fresh_slot(&self, gpu: u32) -> bool {
        matches!(self.lookup_slot(gpu, None), SlotLookup::Fresh(_))
    }

    /// Records or updates a pending root for `(gpu, client)`.
    ///
    /// On duplicate `(gpu, client)`, refreshes `owner`, clears `orphaned` and
    /// `deferred_retries`, and preserves `from_free` once set (`entry.from_free |= from_free`).
    /// Returns `false` if the per-GPU or global table capacity is exhausted.
    pub(crate) fn record(&mut self, gpu: u32, client: u32, owner: u64, from_free: bool) -> bool {
        match self.lookup_slot(gpu, Some(client)) {
            SlotLookup::Existing(idx) => {
                let e = &mut self.entries[idx];
                e.owner = owner;
                e.orphaned = false;
                e.from_free |= from_free;
                e.deferred_retries = 0;
                true
            }
            SlotLookup::Fresh(idx) => {
                self.entries[idx] = PendingRoot {
                    used: true,
                    gpu,
                    client,
                    owner,
                    orphaned: false,
                    from_free,
                    deferred_retries: 0,
                };
                true
            }
            SlotLookup::Full => false,
        }
    }

    /// Clears a single slot by index (no-op if out of bounds).
    pub(crate) fn clear(&mut self, idx: usize) {
        if let Some(slot) = self.entries.get_mut(idx) {
            *slot = EMPTY_PENDING_ROOT;
        }
    }

    /// Clears the pending-root entry for `(gpu, client)`, returning `true` if one existed.
    pub(crate) fn clear_for(&mut self, gpu: u32, client: u32) -> bool {
        if let Some(idx) = self.find(gpu, client) {
            self.clear(idx);
            return true;
        }
        false
    }

    /// Clears all pending-root entries belonging to `gpu`.
    pub(crate) fn clear_gpu(&mut self, gpu: u32) {
        for e in self.entries.iter_mut() {
            if e.used && e.gpu == gpu {
                *e = EMPTY_PENDING_ROOT;
            }
        }
    }
}

/// A client-root `FREE` reply that confirms the root is absent in GSP-RM: `OK`,
/// `OBJECT_NOT_FOUND`, or `INVALID_CLIENT` (never created or already gone).
///
/// Timeouts and all other unconfirmed statuses keep the pending root for later retry.
#[inline]
pub(crate) fn pending_root_free_confirmed(r: Result<u32, i32>) -> bool {
    matches!(r, Ok(0 | ST_OBJECT_NOT_FOUND | ST_INVALID_CLIENT))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retired_tree_next_is_monotonic_and_nonzero() {
        let a = RetiredTree::next(0);
        let b = RetiredTree::next(0);
        let c = RetiredTree::next(3);

        assert_eq!(a.gpu, 0);
        assert_eq!(b.gpu, 0);
        assert_eq!(c.gpu, 3);
        assert_ne!(a.generation, 0);
        assert_ne!(b.generation, 0);
        assert_ne!(c.generation, 0);
        assert_ne!(a, b);
        assert_ne!(b, c);
        assert!(b.generation > a.generation || a.generation == u64::MAX);
    }

    #[test]
    fn retired_tree_generation_skips_zero_on_init_and_wrap() {
        let zero_init = AtomicU64::new(0);
        let first = RetiredTree::next_from(&zero_init, 1);
        let second = RetiredTree::next_from(&zero_init, 1);
        assert_eq!(
            first,
            RetiredTree {
                gpu: 1,
                generation: 1
            }
        );
        assert_eq!(
            second,
            RetiredTree {
                gpu: 1,
                generation: 2
            }
        );

        let near_wrap = AtomicU64::new(u64::MAX - 1);
        let t1 = RetiredTree::next_from(&near_wrap, 2);
        let t2 = RetiredTree::next_from(&near_wrap, 2);
        let t3 = RetiredTree::next_from(&near_wrap, 2);
        let t4 = RetiredTree::next_from(&near_wrap, 2);
        assert_eq!(
            t1,
            RetiredTree {
                gpu: 2,
                generation: u64::MAX - 1,
            }
        );
        assert_eq!(
            t2,
            RetiredTree {
                gpu: 2,
                generation: u64::MAX,
            }
        );
        assert_eq!(
            t3,
            RetiredTree {
                gpu: 2,
                generation: 1
            }
        );
        assert_eq!(
            t4,
            RetiredTree {
                gpu: 2,
                generation: 2
            }
        );
    }

    #[test]
    fn pending_root_record_duplicate_updates_and_preserves_from_free() {
        let mut tbl = PendingRootTable::new();
        let (gpu, client) = (1, 0xc1d0_0001);

        assert!(tbl.record(gpu, client, 10, false));
        let idx = tbl.find(gpu, client).expect("entry recorded");
        let e = tbl.get(idx).unwrap();
        assert!(e.used);
        assert_eq!(e.owner, 10);
        assert!(!e.from_free);
        assert!(!e.orphaned);
        assert_eq!(e.deferred_retries, 0);

        // Mark orphaned with retries, then update with from_free=true.
        let slot = tbl.get_mut(idx).unwrap();
        slot.orphaned = true;
        slot.deferred_retries = 4;

        assert!(tbl.record(gpu, client, 20, true));
        assert_eq!(tbl.find(gpu, client), Some(idx));
        let e = tbl.get(idx).unwrap();
        assert_eq!(e.owner, 20);
        assert!(e.from_free);
        assert!(!e.orphaned);
        assert_eq!(e.deferred_retries, 0);

        // Subsequent duplicate update with from_free=false preserves from_free=true.
        let slot = tbl.get_mut(idx).unwrap();
        slot.orphaned = true;
        slot.deferred_retries = 2;

        assert!(tbl.record(gpu, client, 30, false));
        assert_eq!(tbl.find(gpu, client), Some(idx));
        let e = tbl.get(idx).unwrap();
        assert_eq!(e.owner, 30);
        assert!(e.from_free);
        assert!(!e.orphaned);
        assert_eq!(e.deferred_retries, 0);
    }

    #[test]
    fn pending_root_per_gpu_capacity_and_slot_queries() {
        let mut tbl = PendingRootTable::new();
        let (gpu_a, gpu_b, owner) = (0, 1, 7);

        for i in 0..MAX_PENDING_ROOTS_PER_GPU {
            assert!(tbl.has_fresh_slot(gpu_a));
            assert!(tbl.record(gpu_a, 0xc1d0_1000 + i as u32, owner, false));
        }

        // Per-GPU cap reached on gpu_a, but existing client still has a slot and updates succeed.
        assert!(!tbl.has_fresh_slot(gpu_a));
        assert!(tbl.has_slot(gpu_a, 0xc1d0_1000));
        assert!(!tbl.has_slot(gpu_a, 0xc1d0_9999));
        assert!(tbl.record(gpu_a, 0xc1d0_1000, owner + 1, true));
        assert!(!tbl.record(gpu_a, 0xc1d0_9999, owner, false));
        assert!(tbl.find(gpu_a, 0xc1d0_9999).is_none());

        // Another GPU still has full fresh capacity.
        assert!(tbl.has_fresh_slot(gpu_b));
        assert!(tbl.has_slot(gpu_b, 0xc1d0_9999));
        assert!(tbl.record(gpu_b, 0xc1d0_9999, owner, false));
        assert!(tbl.find(gpu_b, 0xc1d0_9999).is_some());

        // Freeing one slot on gpu_a restores fresh capacity.
        assert!(tbl.clear_for(gpu_a, 0xc1d0_1000));
        assert!(!tbl.clear_for(gpu_a, 0xc1d0_1000));
        assert!(tbl.has_fresh_slot(gpu_a));
        assert!(tbl.record(gpu_a, 0xc1d0_9999, owner, false));
    }

    #[test]
    fn pending_root_find_owned_any_and_clear_operations() {
        let mut tbl = PendingRootTable::new();
        let (client_a, client_b) = (0xc1d0_0010, 0xc1d0_0020);

        assert!(tbl.record(0, client_a, 100, false));
        assert!(tbl.record(1, client_a, 200, false));
        assert!(tbl.record(1, client_b, 100, true));

        let idx_0a = tbl.find(0, client_a).unwrap();
        let idx_1a = tbl.find(1, client_a).unwrap();
        let idx_1b = tbl.find(1, client_b).unwrap();

        assert_eq!(tbl.find_owned_any(client_a, 100), Some(idx_0a));
        assert_eq!(tbl.find_owned_any(client_a, 200), Some(idx_1a));
        assert_eq!(tbl.find_owned_any(client_b, 100), Some(idx_1b));
        assert_eq!(tbl.find_owned_any(client_a, 999), None);

        // Orphaned entries are skipped by find_owned_any but still visible to find.
        tbl.get_mut(idx_0a).unwrap().orphaned = true;
        assert_eq!(tbl.find_owned_any(client_a, 100), None);
        assert_eq!(tbl.find(0, client_a), Some(idx_0a));

        // Out-of-bounds clear is a safe no-op; in-bounds clear resets the slot.
        tbl.clear(PENDING_ROOTS_CAP);
        assert!(tbl.find(0, client_a).is_some());
        tbl.clear(idx_0a);
        assert_eq!(tbl.find(0, client_a), None);

        // clear_gpu removes all entries on GPU 1 without touching other GPUs.
        assert!(tbl.record(2, client_b, 300, false));
        for e in tbl.entries_mut().iter_mut() {
            if e.used && e.gpu == 2 {
                e.deferred_retries = 1;
            }
        }
        assert_eq!(
            tbl.get(tbl.find(2, client_b).unwrap())
                .unwrap()
                .deferred_retries,
            1
        );
        tbl.clear_gpu(1);
        assert_eq!(tbl.find(1, client_a), None);
        assert_eq!(tbl.find(1, client_b), None);
        assert!(tbl.find(2, client_b).is_some());
        assert_eq!(tbl.entries().iter().filter(|e| e.used).count(), 1);
    }

    #[test]
    fn pending_root_free_confirmed_matches_expected_statuses() {
        assert!(pending_root_free_confirmed(Ok(0)));
        assert!(pending_root_free_confirmed(Ok(ST_OBJECT_NOT_FOUND)));
        assert!(pending_root_free_confirmed(Ok(ST_INVALID_CLIENT)));

        assert!(!pending_root_free_confirmed(Ok(
            nv_rs_core::rmapi::status::TIMEOUT.0
        )));
        assert!(!pending_root_free_confirmed(Ok(
            nv_rs_core::rmapi::status::INVALID_STATE.0
        )));
        assert!(!pending_root_free_confirmed(Ok(0x0000_00ff)));
        assert!(!pending_root_free_confirmed(Err(-110)));
        assert!(!pending_root_free_confirmed(Err(-5)));
    }
}
