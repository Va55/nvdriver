//! FIFO queue state, pump scheduling, and result classification for `NV_MEMORY_MAPPER` (`0x00fe`).

#![forbid(unsafe_code)]

use super::slab::{DynVec, RmAlloc};
use super::status;
use nv_rs_abi::NvStatus;

/// Maximum consecutive `Ok(false)` deferrals allowed for a blocked `MAP` operation at the
/// head of a `MemMapperQueue` before failing terminally with `INVALID_STATE`. Prevents
/// unbounded per-millisecond `fb_flush` + `tlb_invalidate` cleanup retries under
/// `nv_rs_rmapi_lock` when an overlapping unconfirmed cleanup cannot retire.
pub const MAX_BLOCKED_MAP_RETRIES: u16 = 16;

/// Sentinel object identity recorded on a [`MemMapperNode`] when the referenced handle did not
/// exist at enqueue time, guaranteeing replay fails with `OBJECT_NOT_FOUND` even if a new
/// object is later allocated under the same handle value.
pub const MM_OBJ_ID_MISSING: u64 = u64::MAX;

/// Stores handle generations by slab slot, outside the entry values copied by RMAPI.
pub(super) struct ObjectIdentities<A: RmAlloc> {
    slots: DynVec<u64, A>,
    next: u64,
}

impl<A: RmAlloc> ObjectIdentities<A> {
    pub(super) const fn new() -> Self {
        Self {
            slots: DynVec::new(),
            next: 1,
        }
    }

    #[inline(never)]
    pub(super) fn assign(&mut self, slot: usize) -> Result<(), NvStatus> {
        let next = self
            .next
            .checked_add(1)
            .filter(|&id| id != MM_OBJ_ID_MISSING)
            .ok_or(status::INSUFFICIENT_RESOURCES)?;
        while self.slots.len() <= slot {
            if !self.slots.try_push(0) {
                return Err(status::INSUFFICIENT_RESOURCES);
            }
        }
        self.slots[slot] = self.next;
        self.next = next;
        Ok(())
    }

    pub(super) fn get(&self, slot: usize) -> u64 {
        self.slots[slot]
    }
}

/// One queued operation node in the `NV_MEMORY_MAPPER` FIFO pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemMapperNode {
    pub used: bool,
    pub op_type: u8,
    pub next: u32,
    pub h_virt: u32,
    pub h_phys: u32,
    pub dma_flags: u32,
    pub kind_override: u32,
    pub virt_off: u64,
    pub phys_off: u64,
    pub size: u64,
    /// Monotonic memory-object identity of `h_virt` captured at submission time
    /// (`0` = unchecked, `MM_OBJ_ID_MISSING` = absent at submission).
    pub virt_obj_id: u64,
    /// Monotonic memory-object identity of the resolved physical backing for `h_phys`
    /// captured at submission time (`0` = unchecked, `MM_OBJ_ID_MISSING` = absent at submission).
    pub phys_obj_id: u64,
    /// Monotonic entry identity when `h_phys` resolved through a `Kind::ContextDma`
    /// alias at submission time (`0` when `h_phys` named a memory object directly).
    pub ctxdma_obj_id: u64,
    /// Monotonic entry identity of the bound `Kind::SemaphoreSurface` handle captured at
    /// submission time for `SEMAPHORE_WAIT` (`3`) and `SEMAPHORE_SIGNAL` (`4`) operations
    /// (`0` = unchecked, `MM_OBJ_ID_MISSING` = absent at submission).
    pub semsurf_obj_id: u64,
}

impl MemMapperNode {
    pub const EMPTY: Self = Self {
        used: false,
        op_type: 0,
        next: 0,
        h_virt: 0,
        h_phys: 0,
        dma_flags: 0,
        kind_override: 0,
        virt_off: 0,
        phys_off: 0,
        size: 0,
        virt_obj_id: 0,
        phys_obj_id: 0,
        ctxdma_obj_id: 0,
        semsurf_obj_id: 0,
    };
}

/// A ring's bookkeeping: the nodes in use, and where a search for a free one starts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemMapperPoolState {
    pub pending: u32,
    /// No slot below this index is free: `push` searches from it and moves it past the slot it
    /// takes, `pop` lowers it to the slot it frees, so a push never walks the same used slots twice.
    pub first_free: u32,
}

/// Per-instance FIFO queue metadata for `NV_MEMORY_MAPPER`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemMapperQueue {
    pub max_queue_size: u32,
    /// Number of currently queued pending operations for this mapper.
    pub q_len: u32,
    /// Latched asynchronous failure status from a queued operation (0 = ok).
    pub failed_status: u32,
    /// Pending FIFO queue head/tail (`0` = empty, else `pool_index + 1`).
    pub q_head: u32,
    pub q_tail: u32,
    /// Number of consecutive `Ok(false)` deferrals observed for the current head `MAP` op.
    pub head_retries: u16,
    /// Set when the head `MAP` op returned `Ok(false)` (`BUSY_RETRY`); intended for follow-up
    /// scheduler wiring so rapid burst drain passes can skip already-deferred mappers without
    /// exhausting this mapper's retry budget (not yet read by `gsp_route` in this slice).
    pub retry_deferred: bool,
}

impl MemMapperQueue {
    pub const EMPTY: Self = Self {
        max_queue_size: 0,
        q_len: 0,
        failed_status: 0,
        q_head: 0,
        q_tail: 0,
        head_retries: 0,
        retry_deferred: false,
    };

    pub const fn with_max_size(max_queue_size: u32) -> Self {
        Self {
            max_queue_size,
            ..Self::EMPTY
        }
    }

    /// Enqueues `node` at the tail of this mapper's FIFO using a free slot from `pool`.
    pub fn push(
        &mut self,
        pool: &mut [MemMapperNode],
        state: &mut MemMapperPoolState,
        node: MemMapperNode,
    ) -> bool {
        if self.q_len >= self.max_queue_size {
            return false;
        }
        let len = pool.len();
        let start = (state.first_free as usize).min(len);
        let Some(pi) = (start..len).find(|&i| !pool[i].used) else {
            return false;
        };
        let Ok(handle) = u32::try_from(pi + 1) else {
            return false;
        };
        state.first_free = handle;
        pool[pi] = MemMapperNode {
            used: true,
            next: 0,
            ..node
        };
        if self.q_tail != 0 {
            pool[(self.q_tail - 1) as usize].next = handle;
        } else {
            self.q_head = handle;
        }
        self.q_tail = handle;
        self.q_len = self.q_len.saturating_add(1);
        state.pending = state.pending.saturating_add(1);
        true
    }

    /// Returns a reference to the current FIFO head operation, if any.
    #[inline]
    pub fn peek<'a>(&self, pool: &'a [MemMapperNode]) -> Option<&'a MemMapperNode> {
        if self.q_head == 0 {
            return None;
        }
        pool.get((self.q_head - 1) as usize)
    }

    /// Pops and returns the FIFO head operation, freeing its pool slot.
    pub fn pop(
        &mut self,
        pool: &mut [MemMapperNode],
        state: &mut MemMapperPoolState,
    ) -> Option<MemMapperNode> {
        if self.q_head == 0 {
            return None;
        }
        let pi = (self.q_head - 1) as usize;
        let n = pool[pi];
        self.q_head = n.next;
        if self.q_head == 0 {
            self.q_tail = 0;
        }
        self.q_len = self.q_len.saturating_sub(1);
        self.head_retries = 0;
        self.retry_deferred = false;
        pool[pi] = MemMapperNode::EMPTY;
        state.pending = state.pending.saturating_sub(1);
        state.first_free = state.first_free.min(pi as u32);
        Some(n)
    }

    /// Drops all queued operations on this mapper.
    pub fn clear(&mut self, pool: &mut [MemMapperNode], state: &mut MemMapperPoolState) {
        while self.pop(pool, state).is_some() {}
        self.head_retries = 0;
        self.retry_deferred = false;
    }

    /// Applies one `exec_mm_op` outcome to this queue. Returns `true` to continue pumping.
    #[inline]
    pub fn apply_op_outcome(
        &mut self,
        pool: &mut [MemMapperNode],
        state: &mut MemMapperPoolState,
        outcome: Result<bool, u32>,
    ) -> bool {
        self.apply_op_outcome_with_budget(pool, state, outcome, true)
    }

    /// Applies one `exec_mm_op` outcome to this queue. When `consume_retry_budget` is `false`
    /// (for follow-up DMA-unmap wake probes before a scheduled retry deadline), a `MAP` op that
    /// still returns `Ok(false)` (`BUSY_RETRY`) sets `retry_deferred` without spending one of
    /// its [`MAX_BLOCKED_MAP_RETRIES`] scheduled attempts. Returns `true` to continue pumping.
    /// Scheduler integration in `gsp_route` is deferred to the follow-up slice.
    #[inline]
    pub fn apply_op_outcome_with_budget(
        &mut self,
        pool: &mut [MemMapperNode],
        state: &mut MemMapperPoolState,
        outcome: Result<bool, u32>,
        consume_retry_budget: bool,
    ) -> bool {
        match outcome {
            Ok(true) => {
                let _ = self.pop(pool, state);
                true
            }
            Ok(false) => {
                if self.peek(pool).is_some_and(|op| op.op_type == 1) {
                    if consume_retry_budget {
                        self.head_retries = self.head_retries.saturating_add(1);
                        if self.head_retries >= MAX_BLOCKED_MAP_RETRIES {
                            self.failed_status = status::INVALID_STATE.0;
                            self.clear(pool, state);
                        } else {
                            self.retry_deferred = true;
                        }
                    } else {
                        self.retry_deferred = true;
                    }
                }
                false
            }
            Err(st) => {
                // Latch the failure and abort remaining queued ops (including any following
                // SEMAPHORE_SIGNAL) so waiters are never released past a failed op.
                self.failed_status = st;
                self.clear(pool, state);
                false
            }
        }
    }
}

/// Verifies that the memory/ContextDma/semaphore-surface handles referenced by a queued or
/// retrying `MAP` (`1`), `UNMAP` (`2`), `SEMAPHORE_WAIT` (`3`), or `SEMAPHORE_SIGNAL` (`4`)
/// operation still resolve to the exact monotonic object identities captured at submission time.
/// Prevents freeing and reusing a handle from binding a replacement object.
#[inline]
pub fn verify_mm_op_identities(
    op: &MemMapperNode,
    cur_virt_id: Option<u64>,
    cur_phys_id: Option<u64>,
    cur_ctxdma_id: Option<u64>,
    cur_semsurf_id: Option<u64>,
) -> Result<(), u32> {
    match op.op_type {
        1 => {
            if op.virt_obj_id != 0 && cur_virt_id != Some(op.virt_obj_id) {
                return Err(status::OBJECT_NOT_FOUND.0);
            }
            if op.ctxdma_obj_id != 0 {
                if cur_ctxdma_id != Some(op.ctxdma_obj_id) {
                    return Err(status::OBJECT_NOT_FOUND.0);
                }
            } else if op.phys_obj_id != 0 && cur_ctxdma_id.is_some() {
                return Err(status::OBJECT_NOT_FOUND.0);
            }
            if op.phys_obj_id != 0 && cur_phys_id != Some(op.phys_obj_id) {
                return Err(status::OBJECT_NOT_FOUND.0);
            }
            Ok(())
        }
        2 => {
            if op.virt_obj_id != 0 && cur_virt_id != Some(op.virt_obj_id) {
                return Err(status::OBJECT_NOT_FOUND.0);
            }
            Ok(())
        }
        3 | 4 => {
            if op.semsurf_obj_id != 0 && cur_semsurf_id != Some(op.semsurf_obj_id) {
                return Err(status::OBJECT_NOT_FOUND.0);
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Visits each slot once, resuming the next pass after the last slot that spent budget.
pub fn pump_mapper_slots(
    next_slot: &mut usize,
    slots: usize,
    remaining: &mut usize,
    mut pump: impl FnMut(usize, &mut usize) -> (bool, bool),
) -> (bool, bool) {
    let mut signaled_any = false;
    let mut any_pending = false;
    let start = *next_slot;
    for offset in 0..slots {
        let slot = (start + offset) % slots;
        let before = *remaining;
        let (signaled, pending) = pump(slot, remaining);
        signaled_any |= signaled;
        any_pending |= pending;
        if *remaining < before {
            *next_slot = (slot + 1) % slots;
        }
    }
    (signaled_any, any_pending)
}

/// Classifies a checked `MAP` outcome for `exec_mm_op`:
/// - `Ok(())` -> `Ok(true)` (map completed, advance FIFO)
/// - `Err((BUSY_RETRY, true))` -> `Ok(false)` (transient DMA teardown guard with any partial
///   PTE writes confirmed rolled back; keep queued and retry)
/// - `Err((BUSY_RETRY, false))` -> `Err(INVALID_STATE)` (rollback unconfirmed; terminal)
/// - any other error `Err((st, _))` -> `Err(st.0)` (terminal; latch failure and abort FIFO)
#[inline]
pub fn classify_mm_map_result(res: Result<(), (NvStatus, bool)>) -> Result<bool, u32> {
    match res {
        Ok(()) => Ok(true),
        Err((st, true)) if st == status::BUSY_RETRY => Ok(false),
        Err((st, false)) if st == status::BUSY_RETRY => Err(status::INVALID_STATE.0),
        Err((st, _)) => Err(st.0),
    }
}

/// Advances the FIFO after a successful `SEMAPHORE_SIGNAL` and defers on `BUSY_RETRY`
/// or a synthetic `NO_MEMORY` input. `write_semsurf_value_in` preserves `BUSY_RETRY`
/// from OS accesses and reports other failures as terminal `INVALID_STATE`.
#[inline]
pub fn classify_mm_signal_result(res: Result<(), NvStatus>) -> Result<bool, u32> {
    match res {
        Ok(()) => Ok(true),
        Err(st) if st == status::BUSY_RETRY || st == status::NO_MEMORY => Ok(false),
        Err(_) => Err(status::INVALID_STATE.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapper_pump_gives_ready_slot_a_turn_after_budget_exhaustion() {
        let mut next_slot = 0;
        for expected_signal in [false, true] {
            let mut remaining = 2;
            let result = pump_mapper_slots(&mut next_slot, 3, &mut remaining, |slot, remaining| {
                let cost = [1, 2, 1][slot];
                let spent = cost.min(*remaining);
                *remaining -= spent;
                (slot == 2 && spent != 0, slot != 2 || spent == 0)
            });
            assert_eq!(result, (expected_signal, true));
            assert_eq!(remaining, 0);
        }
        assert_eq!(next_slot, 1);
    }

    #[test]
    fn queue_push_finds_freed_low_slots_without_rescanning() {
        let mut pool = [MemMapperNode::EMPTY; 8];
        let mut state = MemMapperPoolState::default();
        let mut low = MemMapperQueue::with_max_size(8);
        let mut high = MemMapperQueue::with_max_size(8);
        for _ in 0..3 {
            assert!(low.push(&mut pool, &mut state, MemMapperNode::EMPTY));
        }
        for _ in 0..2 {
            assert!(high.push(&mut pool, &mut state, MemMapperNode::EMPTY));
        }
        assert_eq!(
            state,
            MemMapperPoolState {
                pending: 5,
                first_free: 5
            }
        );

        // The low slots come free while the high ones stay taken.
        assert!(low.pop(&mut pool, &mut state).is_some());
        assert!(low.pop(&mut pool, &mut state).is_some());
        assert_eq!(state.first_free, 0);

        // Each push takes the lowest free slot and leaves the search past it.
        for (slot, first_free) in [(1u32, 1u32), (2, 2), (6, 6), (7, 7)] {
            assert!(high.push(&mut pool, &mut state, MemMapperNode::EMPTY));
            assert_eq!((high.q_tail, state.first_free), (slot, first_free));
        }
        assert_eq!(state.pending, 7);
        assert!(high.push(&mut pool, &mut state, MemMapperNode::EMPTY));
        assert!(!high.push(&mut pool, &mut state, MemMapperNode::EMPTY));
        assert_eq!(
            state,
            MemMapperPoolState {
                pending: 8,
                first_free: 8
            }
        );
    }

    #[test]
    fn queue_links_pool_slots_past_u16() {
        // Sparse binds queue tens of thousands of ops behind one semaphore wait.
        let limit = usize::from(u16::MAX);
        extern crate alloc;
        let mut pool = alloc::vec![
            MemMapperNode {
                used: true,
                ..MemMapperNode::EMPTY
            };
            limit + 1
        ];
        pool[limit - 1] = MemMapperNode::EMPTY;
        pool[limit] = MemMapperNode::EMPTY;
        let mut queue = MemMapperQueue::with_max_size(2);
        let mut pending = MemMapperPoolState::default();

        assert!(queue.push(&mut pool, &mut pending, MemMapperNode::EMPTY));
        assert!(queue.push(&mut pool, &mut pending, MemMapperNode::EMPTY));
        assert_eq!(queue.q_tail, u32::from(u16::MAX) + 1);
        assert_eq!(pending.pending, 2);
        assert!(queue.pop(&mut pool, &mut pending).is_some());
        assert!(queue.pop(&mut pool, &mut pending).is_some());
        assert_eq!(pending.pending, 0);
    }

    #[test]
    fn mem_mapper_signal_retries_transient_no_memory_without_latching_error() {
        assert_eq!(classify_mm_signal_result(Ok(())), Ok(true));
        assert_eq!(
            classify_mm_signal_result(Err(status::BUSY_RETRY)),
            Ok(false)
        );
        assert_eq!(classify_mm_signal_result(Err(status::NO_MEMORY)), Ok(false));
        assert_eq!(
            classify_mm_signal_result(Err(status::INVALID_STATE)),
            Err(status::INVALID_STATE.0)
        );
        assert_eq!(
            classify_mm_signal_result(Err(status::OBJECT_NOT_FOUND)),
            Err(status::INVALID_STATE.0)
        );

        let mut pool = [MemMapperNode::EMPTY; 8];
        let mut pending = MemMapperPoolState::default();
        let mut q = MemMapperQueue::with_max_size(8);

        let sig_op = MemMapperNode {
            op_type: 4,
            h_virt: 0,
            virt_off: 42,
            ..MemMapperNode::EMPTY
        };
        let follow_op = MemMapperNode {
            op_type: 4,
            h_virt: 1,
            virt_off: 99,
            ..MemMapperNode::EMPTY
        };
        assert!(q.push(&mut pool, &mut pending, sig_op));
        assert!(q.push(&mut pool, &mut pending, follow_op));
        assert_eq!(q.q_len, 2);
        assert_eq!(pending.pending, 2);
        assert_eq!(
            q.peek(&pool).map(|n| (n.op_type, n.h_virt, n.virt_off)),
            Some((4, 0, 42))
        );

        // Transient NO_MEMORY before write preserves BOTH the queue length AND the exact
        // original head operation without latching `failed_status`.
        assert!(!q.apply_op_outcome(
            &mut pool,
            &mut pending,
            classify_mm_signal_result(Err(status::NO_MEMORY))
        ));
        assert_eq!(q.failed_status, 0);
        assert_eq!(q.q_len, 2);
        assert_eq!(pending.pending, 2);
        assert_eq!(
            q.peek(&pool).map(|n| (n.op_type, n.h_virt, n.virt_off)),
            Some((4, 0, 42)),
            "NO_MEMORY must preserve the original queue head"
        );

        // Transient BUSY_RETRY likewise keeps the original head intact.
        assert!(!q.apply_op_outcome(
            &mut pool,
            &mut pending,
            classify_mm_signal_result(Err(status::BUSY_RETRY))
        ));
        assert_eq!(q.failed_status, 0);
        assert_eq!(q.q_len, 2);
        assert_eq!(pending.pending, 2);
        assert_eq!(
            q.peek(&pool).map(|n| (n.op_type, n.h_virt, n.virt_off)),
            Some((4, 0, 42))
        );

        // Once memory pressure clears, the original head completes first, advancing to `follow_op`.
        assert!(q.apply_op_outcome(&mut pool, &mut pending, classify_mm_signal_result(Ok(()))));
        assert_eq!(q.q_len, 1);
        assert_eq!(pending.pending, 1);
        assert_eq!(
            q.peek(&pool).map(|n| (n.op_type, n.h_virt, n.virt_off)),
            Some((4, 1, 99)),
            "second queued op must become the head after the original head completes"
        );
        assert!(q.apply_op_outcome(&mut pool, &mut pending, classify_mm_signal_result(Ok(()))));
        assert_eq!(q.q_len, 0);
        assert_eq!(pending.pending, 0);
        assert_eq!(q.peek(&pool), None);
        assert_eq!(q.failed_status, 0);

        // A terminal error (e.g. INVALID_STATE) still latches INVALID_STATE and drops later ops.
        assert!(q.push(&mut pool, &mut pending, sig_op));
        assert!(q.push(&mut pool, &mut pending, follow_op));
        assert!(!q.apply_op_outcome(
            &mut pool,
            &mut pending,
            classify_mm_signal_result(Err(status::INVALID_STATE))
        ));
        assert_eq!(q.failed_status, status::INVALID_STATE.0);
        assert_eq!(q.q_len, 0);
        assert_eq!(pending.pending, 0);
        assert_eq!(q.peek(&pool), None);
    }

    #[test]
    fn mem_mapper_map_retries_busy_retry_only_with_confirmed_rollback() {
        assert_eq!(classify_mm_map_result(Ok(())), Ok(true));
        assert_eq!(
            classify_mm_map_result(Err((status::BUSY_RETRY, true))),
            Ok(false)
        );
        assert_eq!(
            classify_mm_map_result(Err((status::BUSY_RETRY, false))),
            Err(status::INVALID_STATE.0)
        );
        assert_eq!(
            classify_mm_map_result(Err((status::NO_MEMORY, true))),
            Err(status::NO_MEMORY.0)
        );
        assert_eq!(
            classify_mm_map_result(Err((status::INVALID_STATE, true))),
            Err(status::INVALID_STATE.0)
        );

        let mut pool = [MemMapperNode::EMPTY; 8];
        let mut pending = MemMapperPoolState::default();
        let mut q = MemMapperQueue::with_max_size(8);

        let map_op = MemMapperNode {
            op_type: 1,
            h_virt: 0x100,
            h_phys: 0x200,
            virt_off: 0x1000,
            phys_off: 0,
            size: 0x2000,
            ..MemMapperNode::EMPTY
        };
        let sig_op = MemMapperNode {
            op_type: 4,
            h_virt: 0,
            virt_off: 77,
            ..MemMapperNode::EMPTY
        };
        assert!(q.push(&mut pool, &mut pending, map_op));
        assert!(q.push(&mut pool, &mut pending, sig_op));

        // Confirmed-rollback BUSY_RETRY during DMA teardown retains the MAP op at FIFO head
        // without latching `failed_status` or discarding the following SEMAPHORE_SIGNAL.
        assert!(!q.apply_op_outcome(
            &mut pool,
            &mut pending,
            classify_mm_map_result(Err((status::BUSY_RETRY, true)))
        ));
        assert_eq!(q.failed_status, 0);
        assert_eq!(q.q_len, 2);
        assert_eq!(pending.pending, 2);
        assert_eq!(
            q.peek(&pool).map(|n| (n.op_type, n.h_virt, n.h_phys)),
            Some((1, 0x100, 0x200))
        );

        // Once DMA teardown finishes, MAP completes cleanly and the following signal advances.
        assert!(q.apply_op_outcome(&mut pool, &mut pending, classify_mm_map_result(Ok(()))));
        assert_eq!(q.q_len, 1);
        assert_eq!(pending.pending, 1);
        assert_eq!(
            q.peek(&pool).map(|n| (n.op_type, n.h_virt, n.virt_off)),
            Some((4, 0, 77))
        );
        assert!(q.apply_op_outcome(&mut pool, &mut pending, classify_mm_signal_result(Ok(()))));
        assert_eq!(q.q_len, 0);
        assert_eq!(pending.pending, 0);
        assert_eq!(q.failed_status, 0);

        // Unconfirmed rollback on BUSY_RETRY remains terminal: latches INVALID_STATE and aborts FIFO.
        assert!(q.push(&mut pool, &mut pending, map_op));
        assert!(q.push(&mut pool, &mut pending, sig_op));
        assert!(!q.apply_op_outcome(
            &mut pool,
            &mut pending,
            classify_mm_map_result(Err((status::BUSY_RETRY, false)))
        ));
        assert_eq!(q.failed_status, status::INVALID_STATE.0);
        assert_eq!(q.q_len, 0);
        assert_eq!(pending.pending, 0);
        assert_eq!(q.peek(&pool), None);
    }

    #[test]
    fn mem_mapper_signal_retry_preserves_fifo_order() {
        let mut pool = [MemMapperNode::EMPTY; 8];
        let mut pending = MemMapperPoolState::default();
        let mut q = MemMapperQueue::with_max_size(8);

        let split_sig = MemMapperNode {
            op_type: 4,
            h_virt: 2,
            virt_off: 0x1_0000_0077,
            ..MemMapperNode::EMPTY
        };
        let trailing_sig = MemMapperNode {
            op_type: 4,
            h_virt: 3,
            virt_off: 0x1_0000_0088,
            ..MemMapperNode::EMPTY
        };
        assert!(q.push(&mut pool, &mut pending, split_sig));
        assert!(q.push(&mut pool, &mut pending, trailing_sig));

        for transient in [status::BUSY_RETRY, status::NO_MEMORY] {
            assert!(!q.apply_op_outcome(
                &mut pool,
                &mut pending,
                classify_mm_signal_result(Err(transient))
            ));
            assert_eq!(q.failed_status, 0);
            assert_eq!(q.q_len, 2);
            assert_eq!(pending.pending, 2);
            assert_eq!(
                q.peek(&pool).map(|n| (n.op_type, n.h_virt, n.virt_off)),
                Some((4, 2, 0x1_0000_0077))
            );
        }

        assert!(q.apply_op_outcome(&mut pool, &mut pending, classify_mm_signal_result(Ok(()))));
        assert_eq!(q.q_len, 1);
        assert_eq!(
            q.peek(&pool).map(|n| (n.op_type, n.h_virt, n.virt_off)),
            Some((4, 3, 0x1_0000_0088))
        );
        assert!(q.apply_op_outcome(&mut pool, &mut pending, classify_mm_signal_result(Ok(()))));
        assert_eq!(q.q_len, 0);
        assert_eq!(pending.pending, 0);
        assert_eq!(q.failed_status, 0);
    }

    #[test]
    fn mem_mapper_blocked_map_retries_are_bounded_and_reset_on_pop() {
        let mut pool = [MemMapperNode::EMPTY; 8];
        let mut pending = MemMapperPoolState::default();
        let mut q = MemMapperQueue::with_max_size(8);

        let map1 = MemMapperNode {
            op_type: 1,
            h_virt: 0x100,
            h_phys: 0x200,
            size: 0x1000,
            ..MemMapperNode::EMPTY
        };
        let map2 = MemMapperNode {
            op_type: 1,
            h_virt: 0x100,
            h_phys: 0x201,
            virt_off: 0x1000,
            size: 0x1000,
            ..MemMapperNode::EMPTY
        };
        let trailing_sig = MemMapperNode {
            op_type: 4,
            h_virt: 0,
            virt_off: 55,
            ..MemMapperNode::EMPTY
        };
        assert!(q.push(&mut pool, &mut pending, map1));
        assert!(q.push(&mut pool, &mut pending, map2));
        assert!(q.push(&mut pool, &mut pending, trailing_sig));

        // Up to MAX_BLOCKED_MAP_RETRIES - 1 consecutive blocked deferrals keep `map1` queued.
        for attempt in 1..MAX_BLOCKED_MAP_RETRIES {
            assert!(!q.apply_op_outcome(
                &mut pool,
                &mut pending,
                classify_mm_map_result(Err((status::BUSY_RETRY, true)))
            ));
            assert_eq!(q.head_retries, attempt);
            assert_eq!(q.failed_status, 0);
            assert_eq!(q.q_len, 3);
            assert_eq!(pending.pending, 3);
        }

        // Completing `map1` pops it and resets `head_retries` to 0 so `map2` gets a full budget.
        assert!(q.apply_op_outcome(&mut pool, &mut pending, classify_mm_map_result(Ok(()))));
        assert_eq!(q.head_retries, 0);
        assert_eq!(q.q_len, 2);
        assert_eq!(pending.pending, 2);
        assert_eq!(q.peek(&pool).map(|n| n.h_phys), Some(0x201));

        // Exhausting MAX_BLOCKED_MAP_RETRIES on `map2` terminates cleanly with INVALID_STATE,
        // latches `failed_status`, resets `head_retries`, and drops trailing ops.
        for attempt in 1..MAX_BLOCKED_MAP_RETRIES {
            assert!(!q.apply_op_outcome(
                &mut pool,
                &mut pending,
                classify_mm_map_result(Err((status::BUSY_RETRY, true)))
            ));
            assert_eq!(q.head_retries, attempt);
            assert_eq!(q.failed_status, 0);
            assert_eq!(q.q_len, 2);
        }
        assert!(!q.apply_op_outcome(
            &mut pool,
            &mut pending,
            classify_mm_map_result(Err((status::BUSY_RETRY, true)))
        ));
        assert_eq!(q.failed_status, status::INVALID_STATE.0);
        assert_eq!(q.q_len, 0);
        assert_eq!(pending.pending, 0);
        assert_eq!(q.head_retries, 0);
        assert_eq!(q.peek(&pool), None);

        // SEMAPHORE_WAIT (op_type == 3) is NOT bounded by MAX_BLOCKED_MAP_RETRIES.
        q.failed_status = 0;
        let wait_op = MemMapperNode {
            op_type: 3,
            h_virt: 0,
            virt_off: 100,
            ..MemMapperNode::EMPTY
        };
        assert!(q.push(&mut pool, &mut pending, wait_op));
        for _ in 0..(MAX_BLOCKED_MAP_RETRIES * 3) {
            assert!(!q.apply_op_outcome(&mut pool, &mut pending, Ok(false)));
        }
        assert_eq!(q.failed_status, 0);
        assert_eq!(q.q_len, 1);
        assert_eq!(q.head_retries, 0);
    }

    #[test]
    fn mem_mapper_verify_op_identities_rejects_freed_or_reused_handles() {
        let map_op = MemMapperNode {
            op_type: 1,
            h_virt: 0x10,
            h_phys: 0x20,
            virt_obj_id: 10,
            phys_obj_id: 20,
            ctxdma_obj_id: 0,
            ..MemMapperNode::EMPTY
        };
        assert_eq!(
            verify_mm_op_identities(&map_op, Some(10), Some(20), None, None),
            Ok(())
        );
        // Freed or reused h_phys rejects with OBJECT_NOT_FOUND.
        assert_eq!(
            verify_mm_op_identities(&map_op, Some(10), None, None, None),
            Err(status::OBJECT_NOT_FOUND.0)
        );
        assert_eq!(
            verify_mm_op_identities(&map_op, Some(10), Some(21), None, None),
            Err(status::OBJECT_NOT_FOUND.0)
        );
        // Replacing a direct memory handle with a ContextDma pointing at the same backing rejects.
        assert_eq!(
            verify_mm_op_identities(&map_op, Some(10), Some(20), Some(99), None),
            Err(status::OBJECT_NOT_FOUND.0)
        );
        // ContextDma alias requires both ctxdma_obj_id and phys_obj_id to match.
        let ctx_map_op = MemMapperNode {
            ctxdma_obj_id: 50,
            ..map_op
        };
        assert_eq!(
            verify_mm_op_identities(&ctx_map_op, Some(10), Some(20), Some(50), None),
            Ok(())
        );
        assert_eq!(
            verify_mm_op_identities(&ctx_map_op, Some(10), Some(20), Some(51), None),
            Err(status::OBJECT_NOT_FOUND.0)
        );
        // Handle missing at submission time never matches a newly created object.
        let missing_op = MemMapperNode {
            phys_obj_id: MM_OBJ_ID_MISSING,
            ..map_op
        };
        assert_eq!(
            verify_mm_op_identities(&missing_op, Some(10), Some(20), None, None),
            Err(status::OBJECT_NOT_FOUND.0)
        );
        // UNMAP checks virt_obj_id.
        let unmap_op = MemMapperNode {
            op_type: 2,
            h_virt: 0x10,
            virt_obj_id: 10,
            ..MemMapperNode::EMPTY
        };
        assert_eq!(
            verify_mm_op_identities(&unmap_op, Some(10), None, None, None),
            Ok(())
        );
        assert_eq!(
            verify_mm_op_identities(&unmap_op, Some(11), None, None, None),
            Err(status::OBJECT_NOT_FOUND.0)
        );
        // SEMAPHORE_WAIT (3) and SEMAPHORE_SIGNAL (4) check semsurf_obj_id.
        for op_type in [3u8, 4u8] {
            let sem_op = MemMapperNode {
                op_type,
                h_virt: 0,
                virt_off: 42,
                semsurf_obj_id: 77,
                ..MemMapperNode::EMPTY
            };
            assert_eq!(
                verify_mm_op_identities(&sem_op, None, None, None, Some(77)),
                Ok(())
            );
            assert_eq!(
                verify_mm_op_identities(&sem_op, None, None, None, None),
                Err(status::OBJECT_NOT_FOUND.0)
            );
            assert_eq!(
                verify_mm_op_identities(&sem_op, None, None, None, Some(78)),
                Err(status::OBJECT_NOT_FOUND.0)
            );
            let missing_sem_op = MemMapperNode {
                semsurf_obj_id: MM_OBJ_ID_MISSING,
                ..sem_op
            };
            assert_eq!(
                verify_mm_op_identities(&missing_sem_op, None, None, None, Some(77)),
                Err(status::OBJECT_NOT_FOUND.0)
            );
        }
    }

    #[test]
    fn unmap_probe_redefers_without_consuming_retry_budget() {
        let mut pool = [MemMapperNode::EMPTY; 4];
        let mut pending = MemMapperPoolState::default();
        let mut q = MemMapperQueue::with_max_size(4);
        assert!(q.push(
            &mut pool,
            &mut pending,
            MemMapperNode {
                op_type: 1,
                ..MemMapperNode::EMPTY
            }
        ));
        assert!(q.push(
            &mut pool,
            &mut pending,
            MemMapperNode {
                op_type: 4,
                ..MemMapperNode::EMPTY
            }
        ));

        // >16 unrelated DMA-unmap probes returning BUSY_RETRY must neither spend head_retries
        // nor abort the FIFO.
        for _ in 0..32 {
            q.retry_deferred = false;
            assert!(!q.apply_op_outcome_with_budget(&mut pool, &mut pending, Ok(false), false));
            assert_eq!(q.head_retries, 0);
            assert!(q.retry_deferred);
            assert_eq!(q.failed_status, 0);
            assert_eq!(q.q_len, 2);
        }

        // Scheduled backoff tick consumes budget normally.
        q.retry_deferred = false;
        assert!(!q.apply_op_outcome_with_budget(&mut pool, &mut pending, Ok(false), true));
        assert_eq!(q.head_retries, 1);
        assert!(q.retry_deferred);
        assert_eq!(q.failed_status, 0);

        // Clearing the real blocker succeeds immediately on an unmap probe.
        q.retry_deferred = false;
        assert!(q.apply_op_outcome_with_budget(&mut pool, &mut pending, Ok(true), false));
        assert_eq!(q.head_retries, 0);
        assert!(!q.retry_deferred);
        assert_eq!(q.q_len, 1);
    }
}
