//! GP102 engine interrupts for the Pascal runtime on an MSI vector of the GPU's own.
//!
//! Between `activate_legacy_runtime` and `deactivate_runtime` in `adapter_start.rs` (GP102 only):
//! - allocates one MSI vector (`nv_rs_irq_prepare`);
//! - enables PMC non-stall bits for GR and CE0..3 (`0x164`) and, with `gp102_events` bit 1,
//!   GR's PMC stall bit (`0x160`);
//! - top half clears non-stall sources, masks GR's stall bit and foreign enabled stall bits,
//!   and re-arms MSI (`0x88704 = 0`) unless BAR0 failed;
//! - `stop` closes the vector; the slot itself is freed by `release_stopped`, which
//!   `deactivate_runtime` calls under `nv_rs_rmapi_lock` (the lock `retry` runs under);
//! - IRQ thread services GR stall via `nv_rs_rmapi_service_interrupts_for_gpu` under a tried
//!   RM API node lock, re-enables GR's stall bit once clear, and posts non-stall slots via
//!   `nv_rs_rmapi_engine_events`.
//!
//! Lock hierarchy: `gp102_events_lock` (`spin_lock_irqsave`) is a strict leaf lock
//! (`nv_rs_rm_api_lock -> nv_rs_rmapi_lock -> irq->transition -> irq->top_lock -> gp102_events_lock`).
//! Never call `nv_rs_irq_*`, `nv_rs_rmapi_*`, `sleep_us`, `ga10x_gsp::{note,error}`, or
//! `nv_rs_bringup_note` while holding `EventsLock`.

use core::cell::UnsafeCell;
use core::ffi::c_void;

use crate::ga10x_gsp;
use crate::irq::{IrqCallbacks, HANDLED, MSI, NONE, WAKE_THREAD};
use crate::rmapi_node::RmapiNodeLockGuard;
use nv_rs_core::gpu::gp102_nonstall::{self as ns, flags, mode, note, Bar0, PtopError, Routing};
use nv_rs_core::gpu::intr_routing::{errno_note, sat};

unsafe extern "C" {
    fn nv_rs_irq_prepare(
        pci: *mut c_void,
        allowed: u32,
        max_vectors: u32,
        ops: *const IrqCallbacks,
        ctx: *mut c_void,
        out: *mut *mut c_void,
    ) -> i32;
    fn nv_rs_irq_arm(irq: *mut c_void) -> i32;
    fn nv_rs_irq_close(irq: *mut c_void) -> i32;
    fn nv_rs_irq_close_lost(irq: *mut c_void) -> i32;
    fn nv_rs_pci_read32_irq(pci: *mut c_void, offset: u64, value: *mut u32) -> i32;
    fn nv_rs_pci_write32_irq(pci: *mut c_void, offset: u64, value: u32) -> i32;
    fn nv_rs_pci_gpu_id(pci: *mut c_void) -> u32;
    fn nv_rs_rmapi_engine_events(gpu: u32, mask: u32) -> i32;
    fn nv_rs_rmapi_engine_events_later();
    fn nv_rs_bringup_note(pci: *mut c_void, code: u32, value: u32);
    fn nv_rs_gp102_events() -> u32;
    fn nv_rs_gp102_events_lock() -> usize;
    fn nv_rs_gp102_events_unlock(flags: usize);
}

const EIO: i32 = -5;
const EBUSY: i32 = -16;
const ENODEV: i32 = -19;
const LOCK_TRIES: u32 = 2000;
const MAX_GP102: usize = 8;

struct Io {
    pci: *mut c_void,
    /// An access was refused (the device is gone). Reads then return all ones.
    failed: bool,
}

impl Io {
    fn new(pci: *mut c_void) -> Self {
        Self { pci, failed: false }
    }
}

impl Bar0 for Io {
    fn rd(&mut self, offset: u32) -> u32 {
        if self.failed {
            return u32::MAX;
        }
        let mut v = u32::MAX;
        // SAFETY: `self.pci` is a live PCI adapter handle valid for IRQ-safe BAR0 reads.
        self.failed |= unsafe { nv_rs_pci_read32_irq(self.pci, u64::from(offset), &mut v) } != 0;
        v
    }
    fn wr(&mut self, offset: u32, value: u32) {
        if self.failed {
            return;
        }
        // SAFETY: `self.pci` is a live PCI adapter handle valid for IRQ-safe BAR0 writes.
        self.failed |= unsafe { nv_rs_pci_write32_irq(self.pci, u64::from(offset), value) } != 0;
    }
    fn failed(&self) -> bool {
        self.failed
    }
}

/// Leaf `spin_lock_irqsave` guard serializing all `GP102` table and `Entry` state transitions
/// across hard-IRQ top half, IRQ thread, deferred `retry`, `recheck_parked_stall`, and `start`/`stop`.
struct EventsLock(usize);

impl EventsLock {
    fn acquire() -> Self {
        // SAFETY: `nv_rs_gp102_events_lock` acquires the leaf `gp102_events_lock` via
        // `spin_lock_irqsave` and returns saved IRQ flags for the matching unlock in `Drop`.
        Self(unsafe { nv_rs_gp102_events_lock() })
    }
}

impl Drop for EventsLock {
    fn drop(&mut self) {
        // SAFETY: `self.0` holds the IRQ flags returned by `nv_rs_gp102_events_lock`.
        unsafe { nv_rs_gp102_events_unlock(self.0) };
    }
}

/// One GP102's interrupt state. Every field is accessed exclusively while holding [`EventsLock`].
struct Entry {
    pci: *mut c_void,
    irq: *mut c_void,
    gpu: u32,
    routing: Routing,
    owned_nonstall: u32,
    owned_stall: u32,
    nonstall: u32,
    on: bool,
    lost: bool,
    /// Teardown has begun; prevents `gp102_unmask` from reactivating the entry.
    stopping: bool,
    /// An `nv_rs_irq_close*` call is currently in progress outside `EventsLock`.
    closing: bool,
    /// Stopped with its interrupt closed; the slot is freed by `release_stopped`.
    closed: bool,
    close_failed: bool,
    pending: u32,
    stall_pending: bool,
    stall_deferred: bool,
    stall_in_flight: bool,
    stall_parked: bool,
    stall_requeues: u32,
    stall_recheck_ns: Option<u64>,
    stall_off: bool,
    stall_win_start: u64,
    stall_win_count: u32,
    tripped: bool,
    trip_logged: bool,
    first_logged: bool,
    win_start: u64,
    win_count: u32,
    stuck: u32,
    foreign: u32,
    flags: u32,
    seen: u32,
    registered: u32,
    irqs: u64,
    posts: u64,
    stall_serviced: u64,
}

impl Entry {
    const fn empty() -> Self {
        Self {
            pci: core::ptr::null_mut(),
            irq: core::ptr::null_mut(),
            gpu: 0,
            routing: Routing::NONE,
            owned_nonstall: 0,
            owned_stall: 0,
            nonstall: 0,
            on: false,
            lost: false,
            stopping: false,
            closing: false,
            closed: false,
            close_failed: false,
            pending: 0,
            stall_pending: false,
            stall_deferred: false,
            stall_in_flight: false,
            stall_parked: false,
            stall_requeues: 0,
            stall_recheck_ns: None,
            stall_off: false,
            stall_win_start: 0,
            stall_win_count: 0,
            tripped: false,
            trip_logged: false,
            first_logged: false,
            win_start: 0,
            win_count: 0,
            stuck: 0,
            foreign: 0,
            flags: 0,
            seen: 0,
            registered: 0,
            irqs: 0,
            posts: 0,
            stall_serviced: 0,
        }
    }

    /// Resets all runtime fields in-place without constructing a temporary `Entry` on the stack.
    fn reset_fields(&mut self) {
        self.irq = core::ptr::null_mut();
        self.gpu = 0;
        self.routing = Routing::NONE;
        self.owned_nonstall = 0;
        self.owned_stall = 0;
        self.nonstall = 0;
        self.on = false;
        self.lost = false;
        self.stopping = false;
        self.closing = false;
        self.closed = false;
        self.close_failed = false;
        self.pending = 0;
        self.stall_pending = false;
        self.stall_deferred = false;
        self.stall_in_flight = false;
        self.stall_parked = false;
        self.stall_requeues = 0;
        self.stall_recheck_ns = None;
        self.stall_off = false;
        self.stall_win_start = 0;
        self.stall_win_count = 0;
        self.tripped = false;
        self.trip_logged = false;
        self.first_logged = false;
        self.win_start = 0;
        self.win_count = 0;
        self.stuck = 0;
        self.foreign = 0;
        self.flags = 0;
        self.seen = 0;
        self.registered = 0;
        self.irqs = 0;
        self.posts = 0;
        self.stall_serviced = 0;
    }

    fn release_locked(&mut self) {
        self.reset_fields();
        self.pci = core::ptr::null_mut();
    }

    fn rearm_state(&self) -> ns::RearmState {
        ns::RearmState {
            on: self.on,
            tripped: self.tripped,
            lost: self.lost,
        }
    }

    fn parked_stall_state(&self) -> ns::ParkedStallState {
        ns::ParkedStallState {
            rearm: self.rearm_state(),
            parked: self.stall_parked,
            deferred: self.stall_deferred || self.stall_in_flight,
            pending: self.stall_pending,
            stall_off: self.stall_off,
        }
    }

    fn stall_serviceable(&self) -> bool {
        self.on && !self.lost && !self.tripped && !self.stall_off
    }

    fn clear_owned(&self, io: &mut Io) {
        ns::clear_owned(io, self.owned_nonstall, self.owned_stall);
    }

    /// Records the outcome of `close_irq_handle` under `EventsLock`. On failure the unfreed IRQ
    /// handle is restored so a subsequent `stop()` can retry rather than leaking the owner.
    fn finish_close_locked(&mut self, irq: *mut c_void, closed: i32) {
        self.closing = false;
        if closed == 0 {
            self.closed = true;
            self.close_failed = false;
        } else {
            self.irq = irq;
            self.closed = false;
            self.close_failed = true;
        }
    }

    /// Advances the GR stall service rate limiter under `EventsLock`. Returns `true` if the rate
    /// limit tripped, disabling GR stall servicing and masking the owned GR stall PMC bit.
    fn tick_stall_rate_locked(&mut self) -> bool {
        let (start, count, trip) =
            ns::stall_tick(self.stall_win_start, self.stall_win_count, ga10x_gsp::now_ns());
        self.stall_win_start = start;
        self.stall_win_count = count;
        if trip {
            self.stall_in_flight = false;
            self.stall_deferred = false;
            self.stall_off = true;
            self.stall_parked = true;
            self.flags |= flags::STALL_STORM;
            if !self.lost && !self.pci.is_null() {
                let mut io = Io::new(self.pci);
                io.wr(ns::PMC_INTR_EN_CLEAR_STALL, self.owned_stall);
                if io.failed {
                    self.lost = true;
                }
            }
        }
        trip
    }

    /// Re-enables a parked GR stall bit under `EventsLock` only once its PMC stall bit is clear.
    /// Returns `true` when the bit is not left pending-parked.
    fn rearm_stall_locked(&mut self) -> bool {
        if !self.stall_parked || self.stall_off || self.stall_deferred {
            return true;
        }
        let mut io = Io::new(self.pci);
        match ns::rearm_stall(
            &mut io,
            self.owned_stall,
            self.rearm_state(),
            &mut self.stall_parked,
        ) {
            ns::RearmOutcome::Rearmed => {
                self.stall_requeues = 0;
                self.stall_recheck_ns = None;
                true
            }
            ns::RearmOutcome::Skipped => true,
            ns::RearmOutcome::StillPending => {
                if io.failed {
                    self.lost = true;
                }
                false
            }
        }
    }

    /// After a service pass: re-enable the GR stall bit, or, while it is still pending, request
    /// another deferred pass (`retry`). Returns `true` if the caller should schedule `events_later`.
    fn settle_stall_locked(&mut self) -> bool {
        if self.rearm_stall_locked() {
            return false;
        }
        match ns::stall_requeue(self.stall_requeues) {
            Some(count) => {
                self.stall_requeues = count;
                self.stall_deferred = true;
                true
            }
            None => {
                self.flags |= flags::STALL_PARKED;
                false
            }
        }
    }
}

struct Table([UnsafeCell<Entry>; MAX_GP102]);
// SAFETY: Every access to an `Entry` in `GP102` is serialized by `EventsLock` (`spin_lock_irqsave`).
unsafe impl Sync for Table {}

static GP102: Table = Table([const { UnsafeCell::new(Entry::empty()) }; MAX_GP102]);

/// Closes an owned `nv_rs_irq` handle outside `EventsLock`.
///
/// # Safety
/// Caller holds exclusive ownership of `irq` (taken out of `Entry::irq`) and is outside
/// `EventsLock`.
unsafe fn close_irq_handle(irq: *mut c_void, hardware_lost: bool) -> i32 {
    if irq.is_null() {
        return 0;
    }
    if hardware_lost {
        // SAFETY: Caller transferred ownership of `irq` outside `EventsLock` and hardware is
        // lost/abandoned, so `nv_rs_irq_close_lost` drains handlers without touching BAR0.
        unsafe { nv_rs_irq_close_lost(irq) }
    } else {
        // SAFETY: Caller transferred ownership of `irq` outside `EventsLock`; `nv_rs_irq_close`
        // masks and drains any running top half or IRQ thread before freeing `irq`.
        unsafe { nv_rs_irq_close(irq) }
    }
}

/// # Safety
/// Caller holds `EventsLock` and `idx < MAX_GP102`.
unsafe fn entry_mut(_lock: &EventsLock, idx: usize) -> &mut Entry {
    // SAFETY: Caller guarantees `EventsLock` is held and `idx < MAX_GP102`, ensuring exclusive
    // mutable access to `GP102.0[idx]`.
    unsafe { &mut *GP102.0[idx].get() }
}

/// # Safety
/// Caller holds `EventsLock` and `ctx` points to an element of `GP102.0`.
unsafe fn ctx_entry_mut(_lock: &EventsLock, ctx: *mut c_void) -> &mut Entry {
    // SAFETY: `ctx` was created from `GP102.0[idx].get()` and `EventsLock` serializes access.
    unsafe { &mut *ctx.cast::<Entry>() }
}

fn find_idx_locked(lock: &EventsLock, pci: *mut c_void) -> Option<usize> {
    for idx in 0..MAX_GP102 {
        // SAFETY: `lock` is held and `idx < MAX_GP102`.
        let e = unsafe { entry_mut(lock, idx) };
        if e.pci == pci {
            return Some(idx);
        }
    }
    None
}

enum ClaimResult {
    Claimed(usize),
    Duplicate,
    Full,
}

fn claim_idx_locked(lock: &EventsLock, pci: *mut c_void) -> ClaimResult {
    let mut free = None;
    for idx in 0..MAX_GP102 {
        // SAFETY: `lock` is held and `idx < MAX_GP102`.
        let e = unsafe { entry_mut(lock, idx) };
        if e.pci == pci {
            return ClaimResult::Duplicate;
        }
        if free.is_none() && e.pci.is_null() {
            free = Some(idx);
        }
    }
    match free {
        Some(idx) => {
            // SAFETY: `lock` is held and `idx < MAX_GP102`.
            let e = unsafe { entry_mut(lock, idx) };
            e.reset_fields();
            e.pci = pci;
            ClaimResult::Claimed(idx)
        }
        None => ClaimResult::Full,
    }
}

fn log_stall_storm(pci: *mut c_void, gpu: u32) {
    ga10x_gsp::error(
        pci,
        b"gp102 events: GR stall service rate limit, off (GPU, limit, window ns, 0)\0",
        u64::from(gpu),
        u64::from(ns::STALL_LIMIT),
        ns::STORM_WINDOW_NS,
        0,
    );
}

fn service_stall(ctx: *mut c_void) {
    for _ in 0..ns::MAX_STALL_RETRIES {
        let (pci, gpu, storm_tripped) = {
            let lock = EventsLock::acquire();
            // SAFETY: `ctx` is a live `GP102` entry pointer and `lock` is held.
            let e = unsafe { ctx_entry_mut(&lock, ctx) };
            if !e.stall_serviceable() {
                e.stall_in_flight = false;
                return;
            }
            let trip = e.tick_stall_rate_locked();
            (e.pci, e.gpu, trip)
        };
        if storm_tripped {
            log_stall_storm(pci, gpu);
            return;
        }

        let mut tries = 0u32;
        loop {
            {
                let lock = EventsLock::acquire();
                // SAFETY: `ctx` is a live `GP102` entry pointer and `lock` is held.
                let e = unsafe { ctx_entry_mut(&lock, ctx) };
                if !e.stall_serviceable() {
                    e.stall_in_flight = false;
                    return;
                }
            }
            // SAFETY: Non-blocking RMAPI node lock acquisition in IRQ thread context (outside
            // `EventsLock`), released on guard drop.
            if let Some(_node_guard) = unsafe { RmapiNodeLockGuard::try_acquire() } {
                // Revalidate under leaf `EventsLock` while holding `nv_rs_rmapi_node_lock` so an
                // abandoned/stopping teardown that raced ahead of trylock cannot be followed by a
                // hardware stall service.
                let still_active = {
                    let lock = EventsLock::acquire();
                    // SAFETY: `ctx` is a live `GP102` entry pointer and `lock` is held.
                    let e = unsafe { ctx_entry_mut(&lock, ctx) };
                    if e.stall_serviceable() {
                        true
                    } else {
                        e.stall_in_flight = false;
                        false
                    }
                };
                if !still_active {
                    return;
                }
                // SAFETY: `_node_guard` holds `nv_rs_rmapi_lock` and the entry is still active.
                unsafe { crate::rmapi_node::nv_rs_rmapi_service_interrupts_for_gpu(gpu) };
                break;
            }
            tries += 1;
            if tries > LOCK_TRIES {
                let schedule_later = {
                    let lock = EventsLock::acquire();
                    // SAFETY: `ctx` is a live `GP102` entry pointer and `lock` is held.
                    let e = unsafe { ctx_entry_mut(&lock, ctx) };
                    e.stall_in_flight = false;
                    if e.stall_serviceable() {
                        e.flags |= flags::STALL_LOCK_BUSY;
                        e.stall_parked = true;
                        e.stall_deferred = true;
                        true
                    } else {
                        false
                    }
                };
                if schedule_later {
                    // SAFETY: Deferred retry workqueue kick called outside `EventsLock`.
                    unsafe { nv_rs_rmapi_engine_events_later() };
                }
                return;
            }
            ga10x_gsp::sleep_us(75);
        }

        let done = {
            let lock = EventsLock::acquire();
            // SAFETY: `ctx` is a live `GP102` entry pointer and `lock` is held.
            let e = unsafe { ctx_entry_mut(&lock, ctx) };
            e.stall_serviced += 1;
            e.stall_parked = true;
            let done = e.rearm_stall_locked();
            if done {
                e.stall_in_flight = false;
            }
            done
        };
        if done {
            return;
        }
    }

    let schedule_later = {
        let lock = EventsLock::acquire();
        // SAFETY: `ctx` is a live `GP102` entry pointer and `lock` is held.
        let e = unsafe { ctx_entry_mut(&lock, ctx) };
        e.stall_in_flight = false;
        e.settle_stall_locked()
    };
    if schedule_later {
        // SAFETY: Deferred retry workqueue kick called outside `EventsLock`.
        unsafe { nv_rs_rmapi_engine_events_later() };
    }
}

fn post(ctx: *mut c_void) {
    let mut tries = 0u32;
    loop {
        let (pci, gpu, p) = {
            let lock = EventsLock::acquire();
            // SAFETY: `ctx` is a live `GP102` entry pointer and `lock` is held.
            let e = unsafe { ctx_entry_mut(&lock, ctx) };
            if !e.on {
                return;
            }
            let p = core::mem::take(&mut e.pending);
            if p == 0 {
                return;
            }
            (e.pci, e.gpu, p)
        };

        // SAFETY: Called outside `EventsLock` in IRQ thread context.
        let n = unsafe { nv_rs_rmapi_engine_events(gpu, p) };
        if n >= 0 {
            let first_log = {
                let lock = EventsLock::acquire();
                // SAFETY: `ctx` is a live `GP102` entry pointer and `lock` is held.
                let e = unsafe { ctx_entry_mut(&lock, ctx) };
                e.posts += 1;
                if (n as u32) > e.registered {
                    e.registered = n as u32;
                }
                if !e.first_logged {
                    e.first_logged = true;
                    Some(e.irqs)
                } else {
                    None
                }
            };
            if let Some(irqs) = first_log {
                ga10x_gsp::note(
                    pci,
                    b"gp102 events: first post (GPU, slots, registered, interrupts)\0",
                    u64::from(gpu),
                    u64::from(p),
                    n as u64,
                    irqs,
                );
            }
            continue;
        }

        tries += 1;
        let (keep_going, defer) = {
            let lock = EventsLock::acquire();
            // SAFETY: `ctx` is a live `GP102` entry pointer and `lock` is held.
            let e = unsafe { ctx_entry_mut(&lock, ctx) };
            e.pending |= p;
            if !e.on {
                (false, false)
            } else if tries > LOCK_TRIES {
                e.flags |= flags::POST_DEFERRED;
                (false, true)
            } else {
                (true, false)
            }
        };
        if defer {
            // SAFETY: Deferred retry workqueue kick called outside `EventsLock`.
            unsafe { nv_rs_rmapi_engine_events_later() };
            return;
        }
        if !keep_going {
            return;
        }
        ga10x_gsp::sleep_us(75);
    }
}

unsafe extern "C" fn gp102_mask(ctx: *mut c_void) -> i32 {
    if ctx.is_null() {
        return ENODEV;
    }
    let lock = EventsLock::acquire();
    // SAFETY: `ctx` is the `GP102` entry pointer registered with `nv_rs_irq_prepare`, and `lock`
    // serializes all entry mutations.
    let e = unsafe { ctx_entry_mut(&lock, ctx) };
    e.on = false;
    if !e.lost && !e.pci.is_null() {
        let mut io = Io::new(e.pci);
        e.clear_owned(&mut io);
        if io.failed {
            e.lost = true;
        }
    }
    0
}

unsafe extern "C" fn gp102_unmask(ctx: *mut c_void) -> i32 {
    if ctx.is_null() {
        return ENODEV;
    }
    let lock = EventsLock::acquire();
    // SAFETY: `ctx` is the `GP102` entry pointer registered with `nv_rs_irq_prepare`, and `lock`
    // serializes all entry mutations.
    let e = unsafe { ctx_entry_mut(&lock, ctx) };
    if e.pci.is_null()
        || e.stopping
        || e.closed
        || e.close_failed
        || e.tripped
        || e.lost
        || (e.nonstall | e.owned_stall) == 0
    {
        return ENODEV;
    }
    e.on = true;
    let mut io = Io::new(e.pci);
    io.wr(ns::MSI_REARM, 0);
    if e.nonstall != 0 {
        io.wr(ns::PMC_INTR_EN_SET_NONSTALL, e.nonstall);
    }
    let stall_active = e.parked_stall_state().stall_masks(e.owned_stall).active;
    if stall_active != 0 {
        io.wr(ns::PMC_INTR_EN_SET_STALL, stall_active);
    }
    if io.failed {
        // Nothing was enabled on a device that went away; `nv_rs_irq_arm` masks and disarms.
        e.on = false;
        e.lost = true;
        return ENODEV;
    }
    0
}

unsafe extern "C" fn gp102_top(ctx: *mut c_void, _vector: u32) -> u32 {
    if ctx.is_null() {
        return NONE;
    }
    let lock = EventsLock::acquire();
    // SAFETY: `ctx` is the `GP102` entry pointer registered with `nv_rs_irq_prepare`, and `lock`
    // serializes all entry mutations.
    let e = unsafe { ctx_entry_mut(&lock, ctx) };
    if e.pci.is_null() || !e.on || e.lost {
        return NONE;
    }
    let mut io = Io::new(e.pci);
    e.irqs += 1;
    let (start, count, trip) = ns::storm_tick(e.win_start, e.win_count, ga10x_gsp::now_ns());
    e.win_start = start;
    e.win_count = count;
    if trip && !e.tripped {
        e.tripped = true;
        e.clear_owned(&mut io);
        e.nonstall = 0;
        e.flags |= flags::TRIPPED;
    }
    let (nonstall, stall) = if e.tripped {
        (0, ns::StallMasks::NONE)
    } else {
        (
            e.nonstall,
            e.parked_stall_state().stall_masks(e.owned_stall),
        )
    };
    let log_trip = e.tripped && !e.trip_logged;
    let (t, action) = ns::top_irq(&mut io, &e.routing, nonstall, stall, log_trip);
    if t.stuck != 0 {
        e.nonstall &= !t.stuck;
        e.stuck |= t.stuck;
    }
    if t.foreign != 0 {
        e.foreign |= t.foreign;
    }
    if t.slots != 0 {
        e.pending |= t.slots;
        e.seen |= t.slots;
    }
    if t.stall {
        e.stall_pending = true;
    }
    if t.bar0_failed {
        e.lost = true;
    }
    match action {
        ns::IrqResult::WakeThread => WAKE_THREAD,
        ns::IrqResult::Handled => HANDLED,
        ns::IrqResult::None => NONE,
    }
}

unsafe extern "C" fn gp102_thread(ctx: *mut c_void, _vector: u32) {
    if ctx.is_null() {
        return;
    }
    let trip_info = {
        let lock = EventsLock::acquire();
        // SAFETY: `ctx` is a live `GP102` entry pointer and `lock` is held.
        let e = unsafe { ctx_entry_mut(&lock, ctx) };
        if e.tripped {
            if !e.trip_logged {
                e.trip_logged = true;
                Some((e.pci, e.gpu, e.irqs))
            } else {
                Some((core::ptr::null_mut(), 0, 0))
            }
        } else {
            None
        }
    };
    if let Some((pci, gpu, irqs)) = trip_info {
        if !pci.is_null() {
            ga10x_gsp::error(
                pci,
                b"gp102 events: storm guard tripped, all off (GPU, interrupts, limit, window ns)\0",
                u64::from(gpu),
                irqs,
                u64::from(ns::STORM_LIMIT),
                ns::STORM_WINDOW_NS,
            );
        }
        // Drain any non-stall slots already latched before the storm tripped.
        post(ctx);
        return;
    }

    let do_stall = {
        let lock = EventsLock::acquire();
        // SAFETY: `ctx` is a live `GP102` entry pointer and `lock` is held.
        let e = unsafe { ctx_entry_mut(&lock, ctx) };
        if !e.stall_in_flight && core::mem::take(&mut e.stall_pending) {
            e.stall_parked = true;
            e.stall_in_flight = true;
            true
        } else {
            false
        }
    };
    if do_stall {
        service_stall(ctx);
    }

    post(ctx);
}

static GP102_OPS: IrqCallbacks = IrqCallbacks {
    mask: gp102_mask,
    unmask: gp102_unmask,
    top: gp102_top,
    thread: gp102_thread,
};

#[inline(never)]
pub(crate) fn start(pci: *mut c_void, with_node_lock: &mut dyn FnMut(&mut dyn FnMut())) {
    if pci.is_null() {
        return;
    }
    // SAFETY: `nv_rs_gp102_events` reads the read-only `gp102_events` module parameter.
    let want = unsafe { nv_rs_gp102_events() };
    if want & (mode::NONSTALL | mode::GR_STALL) == 0 {
        // SAFETY: `pci` is a live PCI adapter handle.
        unsafe { nv_rs_bringup_note(pci, note::START, 1) };
        return;
    }
    // SAFETY: `pci` is a live PCI adapter handle.
    let gpu = unsafe { nv_rs_pci_gpu_id(pci) };
    if gpu == u32::MAX {
        // SAFETY: `pci` is a live PCI adapter handle.
        unsafe { nv_rs_bringup_note(pci, note::START, errno_note(ENODEV)) };
        return;
    }

    let mut io = Io::new(pci);
    let routing = match Routing::from_ptop(
        |i| {
            if io.failed() {
                return None;
            }
            let value = io.rd(ns::PTOP_DEVICE_INFO + i * 4);
            if io.failed() { None } else { Some(value) }
        },
        ns::GP102_CE_PRESENT,
    ) {
        Ok(r) => r,
        Err(PtopError::Bar0Failed) => {
            // SAFETY: `pci` is a live PCI adapter handle.
            unsafe { nv_rs_bringup_note(pci, note::START, errno_note(EIO)) };
            return;
        }
        Err(PtopError::IncompleteChain) => {
            // SAFETY: `pci` is a live PCI adapter handle.
            unsafe { nv_rs_bringup_note(pci, note::START, errno_note(ENODEV)) };
            return;
        }
    };
    let owned_nonstall = if want & mode::NONSTALL != 0 {
        routing.nonstall_mask()
    } else {
        0
    };
    let owned_stall = if want & mode::GR_STALL != 0 {
        routing.gr_stall_mask()
    } else {
        0
    };
    let ce = [0u32, 1, 2, 3].map(|i| io.rd(ns::CE_INTR_ENABLE + ns::CE_STRIDE * i));
    let en0 = io.rd(ns::PMC_INTR_EN_STALL);
    let en_nonstall_before = io.rd(ns::PMC_INTR_EN_NONSTALL);
    let gr_nonstall_en = io.rd(ns::GR_NONSTALL_ENABLE);
    // SAFETY: `pci` is a live PCI adapter handle.
    unsafe {
        nv_rs_bringup_note(pci, note::NONSTALL_MASK, owned_nonstall);
        nv_rs_bringup_note(pci, note::STALL_MASK, owned_stall);
        nv_rs_bringup_note(pci, note::EN_STALL_BEFORE, en0);
        nv_rs_bringup_note(pci, note::EN_NONSTALL_BEFORE, en_nonstall_before);
        nv_rs_bringup_note(
            pci,
            note::SOURCE_ENABLES,
            ns::pack_source_enables(gr_nonstall_en, ce),
        );
    }
    if io.failed {
        // SAFETY: `pci` is a live PCI adapter handle.
        unsafe { nv_rs_bringup_note(pci, note::START, errno_note(EIO)) };
        return;
    }
    if owned_nonstall | owned_stall == 0 {
        // SAFETY: `pci` is a live PCI adapter handle.
        unsafe { nv_rs_bringup_note(pci, note::START, 2) };
        return;
    }

    let (slot_idx, ctx) = {
        let lock = EventsLock::acquire();
        match claim_idx_locked(&lock, pci) {
            ClaimResult::Duplicate => return,
            ClaimResult::Full => {
                drop(lock);
                // SAFETY: `pci` is a live PCI adapter handle.
                unsafe { nv_rs_bringup_note(pci, note::START, 3) };
                return;
            }
            ClaimResult::Claimed(idx) => {
                // SAFETY: `lock` is held and `idx < MAX_GP102`.
                let e = unsafe { entry_mut(&lock, idx) };
                e.gpu = gpu;
                e.routing = routing;
                e.owned_nonstall = owned_nonstall;
                e.owned_stall = owned_stall;
                e.nonstall = owned_nonstall;
                (idx, GP102.0[idx].get().cast::<c_void>())
            }
        }
    };

    let mut irq = core::ptr::null_mut();
    // SAFETY: `pci` is a live PCI adapter handle, `GP102_OPS` is `'static`, and `ctx` points to
    // the claimed `'static` `GP102.0[slot_idx]` entry. Called outside `EventsLock`.
    let rc = unsafe { nv_rs_irq_prepare(pci, MSI, 1, &GP102_OPS, ctx, &mut irq) };
    if rc != 0 || irq.is_null() {
        let rc = if rc != 0 { rc } else { ENODEV };
        {
            let lock = EventsLock::acquire();
            // SAFETY: `lock` is held and `slot_idx < MAX_GP102`.
            unsafe { entry_mut(&lock, slot_idx) }.release_locked();
        }
        // SAFETY: `pci` is a live PCI adapter handle.
        unsafe { nv_rs_bringup_note(pci, note::START, errno_note(rc)) };
        return;
    }
    {
        let lock = EventsLock::acquire();
        // SAFETY: `lock` is held and `slot_idx < MAX_GP102`.
        unsafe { entry_mut(&lock, slot_idx) }.irq = irq;
    }

    // SAFETY: `irq` was returned by `nv_rs_irq_prepare` and `EventsLock` is not held.
    let rc = unsafe { nv_rs_irq_arm(irq) };
    if rc != 0 {
        let _ = close_slot(pci, false, false, with_node_lock);
        // SAFETY: `pci` is a live PCI adapter handle.
        unsafe { nv_rs_bringup_note(pci, note::START, errno_note(rc)) };
        return;
    }

    // SAFETY: `pci` is a live PCI adapter handle.
    unsafe { nv_rs_bringup_note(pci, note::START, 0) };
    ga10x_gsp::note(
        pci,
        b"gp102 events: on (GPU, non-stall mask, GR stall mask, PMC_INTR_EN(0) before)\0",
        u64::from(gpu),
        u64::from(owned_nonstall),
        u64::from(owned_stall),
        u64::from(en0),
    );
}

struct CloseStats {
    closed: i32,
    irqs: u64,
    posts: u64,
    seen: u32,
    registered: u32,
    stall_serviced: u64,
    flags: u32,
    stuck: u32,
    foreign: u32,
    skip_bar0: bool,
    en_ns: u32,
    en_st: u32,
}

/// Shared teardown sequence for both `start()` arm-failure and `stop()`.
///
/// Runs the `e.stopping = true; e.on = false; e.lost |= abandoned` state transition inside
/// `with_node_lock` (`nv_rs_rmapi_node_lock` -> leaf `EventsLock`), closes the IRQ vector outside
/// the node lock, clears owned PMC bits on live hardware (persisting any BAR0 failure into
/// `e.lost`), and finishes close bookkeeping via `Entry::finish_close_locked`.
fn close_slot(
    pci: *mut c_void,
    abandoned: bool,
    read_after: bool,
    with_node_lock: &mut dyn FnMut(&mut dyn FnMut()),
) -> Result<Option<CloseStats>, i32> {
    let mut begin: Result<Option<(usize, *mut c_void, bool)>, i32> = Ok(None);
    with_node_lock(&mut || {
        let lock = EventsLock::acquire();
        let Some(idx) = find_idx_locked(&lock, pci) else {
            return;
        };
        // SAFETY: `lock` is held and `idx < MAX_GP102`.
        let e = unsafe { entry_mut(&lock, idx) };
        if e.closed {
            return;
        }
        if e.closing {
            begin = Err(EBUSY);
            return;
        }
        e.stopping = true;
        e.closing = true;
        e.lost |= abandoned;
        e.on = false;
        let irq = core::mem::replace(&mut e.irq, core::ptr::null_mut());
        begin = Ok(Some((idx, irq, e.lost)));
    });
    let Some((slot_idx, irq, hardware_lost)) = begin? else {
        return Ok(None);
    };

    // SAFETY: `irq` was taken from `e.irq` above and `EventsLock` is not held.
    let closed = unsafe { close_irq_handle(irq, hardware_lost) };

    let stats = {
        let lock = EventsLock::acquire();
        // SAFETY: `lock` is held and `slot_idx < MAX_GP102`.
        let e = unsafe { entry_mut(&lock, slot_idx) };
        let (en_ns, en_st) = if !e.lost {
            let mut io = Io::new(pci);
            e.clear_owned(&mut io);
            let after = if read_after {
                (
                    io.rd(ns::PMC_INTR_EN_NONSTALL),
                    io.rd(ns::PMC_INTR_EN_STALL),
                )
            } else {
                (0, 0)
            };
            if io.failed {
                e.lost = true;
            }
            after
        } else {
            (0, 0)
        };
        let skip_bar0 = e.lost;
        let mut fl = e.flags;
        if e.stall_parked {
            fl |= flags::STALL_PARKED;
        }
        e.finish_close_locked(irq, closed);
        CloseStats {
            closed,
            irqs: e.irqs,
            posts: e.posts,
            seen: e.seen,
            registered: e.registered,
            stall_serviced: e.stall_serviced,
            flags: fl,
            stuck: e.stuck,
            foreign: e.foreign,
            skip_bar0,
            en_ns,
            en_st,
        }
    };
    Ok(Some(stats))
}

/// Stops GP102 interrupt delivery for `pci`.
///
/// Returns `Err(rc)` when `nv_rs_irq_close*` fails so runtime teardown quarantines the GPU and
/// retains its PCI lease.
#[inline(never)]
pub(crate) fn stop(
    pci: *mut c_void,
    abandoned: bool,
    with_node_lock: &mut dyn FnMut(&mut dyn FnMut()),
) -> Result<(), i32> {
    if pci.is_null() {
        return Ok(());
    }
    let Some(stats) = close_slot(pci, abandoned, true, with_node_lock)? else {
        return Ok(());
    };

    // SAFETY: `pci` is a live PCI adapter handle; notes are emitted outside `EventsLock`.
    unsafe {
        nv_rs_bringup_note(pci, note::IRQS, sat(stats.irqs));
        nv_rs_bringup_note(pci, note::POSTS, sat(stats.posts));
        nv_rs_bringup_note(pci, note::SEEN, ns::pack_seen(stats.seen, stats.registered));
        nv_rs_bringup_note(pci, note::STALL_SERVICED, sat(stats.stall_serviced));
        nv_rs_bringup_note(pci, note::FLAGS, stats.flags);
        nv_rs_bringup_note(pci, note::STUCK, stats.stuck);
        nv_rs_bringup_note(pci, note::FOREIGN, stats.foreign);
        if !stats.skip_bar0 {
            nv_rs_bringup_note(pci, note::EN_NONSTALL_AFTER, stats.en_ns);
            nv_rs_bringup_note(pci, note::EN_STALL_AFTER, stats.en_st);
        }
    }
    ga10x_gsp::note(
        pci,
        b"gp102 events: off (close rc, interrupts, posts, GR stall services)\0",
        stats.closed as u64,
        stats.irqs,
        stats.posts,
        stats.stall_serviced,
    );
    if stats.closed == 0 {
        Ok(())
    } else {
        Err(stats.closed)
    }
}

/// Frees the slot of a GP102 whose events were stopped. The caller holds `nv_rs_rmapi_lock`,
/// the lock `retry` runs under, so the deferred worker is never reading a slot while it is
/// reset or after another GPU has claimed it. A slot whose interrupt could not be closed stays
/// claimed: its handler may still run.
pub(crate) fn release_stopped(pci: *mut c_void) {
    if pci.is_null() {
        return;
    }
    let lock = EventsLock::acquire();
    if let Some(idx) = find_idx_locked(&lock, pci) {
        // SAFETY: `lock` is held and `idx < MAX_GP102`.
        let e = unsafe { entry_mut(&lock, idx) };
        if e.closed {
            e.release_locked();
        }
    }
}

/// Whether `release_stopped` has a slot to free for this GPU.
pub(crate) fn awaits_release(pci: *mut c_void) -> bool {
    if pci.is_null() {
        return false;
    }
    let lock = EventsLock::acquire();
    let Some(idx) = find_idx_locked(&lock, pci) else {
        return false;
    };
    // SAFETY: `lock` is held and `idx < MAX_GP102`.
    unsafe { entry_mut(&lock, idx) }.closed
}

/// Whether the PMC interrupt enables of this GPU belong to this module: from `start` until
/// `release_stopped`. A recovery then leaves them alone.
pub(crate) fn owns_enables(pci: *mut c_void) -> bool {
    !pci.is_null() && find_idx_locked(&EventsLock::acquire(), pci).is_some()
}

/// Claims or frees the slot of `pci` for a test of the recovery, without an interrupt.
#[cfg(test)]
pub(crate) fn own_enables_for_test(pci: *mut c_void, own: bool) {
    let lock = EventsLock::acquire();
    if own {
        assert!(matches!(claim_idx_locked(&lock, pci), ClaimResult::Claimed(_)));
    } else if let Some(idx) = find_idx_locked(&lock, pci) {
        // SAFETY: `lock` is held and `idx < MAX_GP102`.
        unsafe { entry_mut(&lock, idx) }.release_locked();
    }
}

#[cfg(test)]
unsafe extern "C" {
    fn fixture_gsp_regs(on: bool);
    fn fixture_gsp_regs_of_mark(mark: *mut c_void);
}

/// Runs the interrupt thread for a graphics interrupt of `pci`, whose slot [`own_enables_for_test`] claimed.
#[cfg(test)]
pub(crate) fn run_stall_thread_for_test(pci: *mut c_void, gpu: u32) {
    let idx = {
        let lock = EventsLock::acquire();
        let idx = find_idx_locked(&lock, pci).unwrap();
        // SAFETY: `lock` is held and `idx < MAX_GP102`.
        let e = unsafe { entry_mut(&lock, idx) };
        (e.gpu, e.on, e.stall_pending, e.owned_stall) = (gpu, true, true, 1 << 12);
        idx
    };
    // SAFETY: the fixture calls only switch the register window of the test; the slot is claimed and static.
    unsafe {
        fixture_gsp_regs(true);
        fixture_gsp_regs_of_mark(pci);
        gp102_thread(GP102.0[idx].get().cast(), 0);
        fixture_gsp_regs_of_mark(core::ptr::null_mut());
        fixture_gsp_regs(false);
    }
}

/// Rate-limited recheck of a parked GR stall source, called from the runtime kthread wake loop
/// (`adapter_start.rs`). In stall-only mode no unrelated interrupt wakes `gp102_thread`, so a
/// source parked after exhausted deferred retries would otherwise stay masked after clearing.
pub(crate) fn recheck_parked_stall(pci: *mut c_void) {
    if pci.is_null() {
        return;
    }
    let lock = EventsLock::acquire();
    let Some(idx) = find_idx_locked(&lock, pci) else {
        return;
    };
    // SAFETY: `lock` is held and `idx < MAX_GP102`.
    let e = unsafe { entry_mut(&lock, idx) };
    if !e.stall_parked {
        return;
    }
    let mut state = e.parked_stall_state();
    let mut io = Io::new(e.pci);
    let outcome = ns::recheck_parked_stall(
        &mut io,
        e.owned_stall,
        &mut e.stall_recheck_ns,
        ga10x_gsp::now_ns(),
        &mut state,
    );
    e.stall_parked = state.parked;
    if outcome == ns::ParkedRecheck::Rearmed {
        e.stall_requeues = 0;
    } else if io.failed {
        e.lost = true;
    }
}

/// Deferred retry called under `nv_rs_rmapi_lock` from `ga10x_events::retry`.
///
/// Because the caller (`nv_rs_gpu_events_retry`) already holds `nv_rs_rmapi_lock`, `post_now`
/// dispatches directly into `gpu_events` without trylock failure (matching `GA10X` and `GV100`
/// in `ga10x_events::retry`), and semaphore-waiter overflow re-arms `nv_rs_rmapi_engine_events_later`
/// internally. `deactivate_runtime` acquires the same `nv_rs_rmapi_lock` before freeing a stopped
/// slot or retiring the GPU's runtime engine.
pub(crate) fn retry(post_now: &mut dyn FnMut(u32, u32)) {
    for idx in 0..MAX_GP102 {
        let (slot_pci, gpu, do_stall, stall_storm_tripped, pending) = {
            let lock = EventsLock::acquire();
            // SAFETY: `lock` is held and `idx < MAX_GP102`.
            let e = unsafe { entry_mut(&lock, idx) };
            if e.pci.is_null() || !e.on || e.closed {
                continue;
            }
            let (do_stall, stall_storm_tripped) = if e.stall_serviceable()
                && !e.stall_in_flight
                && e.stall_deferred
            {
                e.stall_deferred = false;
                if e.tick_stall_rate_locked() {
                    (false, true)
                } else {
                    e.stall_in_flight = true;
                    (true, false)
                }
            } else {
                (false, false)
            };
            let pending = core::mem::take(&mut e.pending);
            (e.pci, e.gpu, do_stall, stall_storm_tripped, pending)
        };
        if stall_storm_tripped {
            log_stall_storm(slot_pci, gpu);
        }
        if do_stall {
            // SAFETY: `retry` is called under `nv_rs_rmapi_lock` (and outside `EventsLock`).
            unsafe { crate::rmapi_node::nv_rs_rmapi_service_interrupts_for_gpu(gpu) };
            let schedule_later = {
                let lock = EventsLock::acquire();
                // SAFETY: `lock` is held and `idx < MAX_GP102`.
                let e = unsafe { entry_mut(&lock, idx) };
                if e.pci == slot_pci {
                    e.stall_in_flight = false;
                    if e.stall_serviceable() && !e.closed {
                        e.stall_serviced += 1;
                        e.settle_stall_locked()
                    } else {
                        false
                    }
                } else {
                    false
                }
            };
            if schedule_later {
                // SAFETY: Deferred retry workqueue kick called outside `EventsLock`.
                unsafe { nv_rs_rmapi_engine_events_later() };
            }
        }
        if pending != 0 {
            post_now(gpu, pending);
            let lock = EventsLock::acquire();
            // SAFETY: `lock` is held and `idx < MAX_GP102`.
            let e = unsafe { entry_mut(&lock, idx) };
            if e.pci == slot_pci && !e.closed {
                e.posts += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" {
        fn fixture_pci_create() -> *mut c_void;
        fn fixture_pci_close(pci: *mut c_void) -> i32;
        fn fixture_gsp_regs_of(pci: *mut c_void);
        fn fixture_gsp_read_fails_once(offset: u64, rc: i32);
        fn fixture_clock_advance(ns: u64);
        safe fn nv_rs_test_pci_gpu_id_set(gpu_id: u32);
        fn fixture_gp102_events_set(mask: u32);
        fn fixture_gp102_irq_mock(enable: bool, prepare_rc: i32, arm_rc: i32, close_rc: i32);
        fn fixture_gp102_irq_close_rc_set(close_rc: i32);
        fn fixture_gp102_irq_counts(prepares: *mut u32, arms: *mut u32, closes: *mut u32);
        fn fixture_gp102_irq_callback_counts(unmasks: *mut u32, masks: *mut u32);
        fn fixture_gp102_irq_prepare_params(allowed: *mut u32, max_vectors: *mut u32);
        fn fixture_gp102_irq_close_lost_count() -> u32;
        fn fixture_gp102_irq_last_ctx() -> *mut c_void;
        fn fixture_gp102_engine_events_set(rc: i32);
        fn fixture_gp102_engine_events_counts(
            posts: *mut u32,
            last_mask: *mut u32,
            later: *mut u32,
        );
        fn fixture_ga10x_errors() -> core::ffi::c_ulong;
    }

    fn reset_all_slots() {
        let lock = EventsLock::acquire();
        for idx in 0..MAX_GP102 {
            // SAFETY: `lock` is held and `idx < MAX_GP102`.
            unsafe { entry_mut(&lock, idx) }.release_locked();
        }
    }

    struct TestFixture {
        pci: *mut c_void,
    }

    impl TestFixture {
        fn new(gpu_id: u32, mask: u32, prepare_rc: i32, arm_rc: i32, close_rc: i32) -> Self {
            reset_all_slots();
            crate::rmapi_node::test_locks::TRYLOCK_BUSY.set(false);
            crate::rmapi_node::test_locks::TRYLOCK_BUSY_COUNT.set(0);
            crate::rmapi_node::test_locks::AFTER_TRYLOCK.set(None);
            // SAFETY: Single-threaded host test fixture initialization.
            let pci = unsafe {
                let pci = fixture_pci_create();
                assert!(!pci.is_null());
                fixture_gsp_read_fails_once(0, 0);
                fixture_gsp_regs(true);
                fixture_gsp_regs_of(pci);
                fixture_gp102_events_set(mask);
                fixture_gp102_irq_mock(true, prepare_rc, arm_rc, close_rc);
                fixture_gp102_engine_events_set(1);
                pci
            };
            nv_rs_test_pci_gpu_id_set(gpu_id);
            Self { pci }
        }
    }

    impl Drop for TestFixture {
        fn drop(&mut self) {
            reset_all_slots();
            crate::rmapi_node::test_locks::TRYLOCK_BUSY.set(false);
            crate::rmapi_node::test_locks::TRYLOCK_BUSY_COUNT.set(0);
            crate::rmapi_node::test_locks::AFTER_TRYLOCK.set(None);
            // SAFETY: Restores all global host fixture state even if a test panics.
            unsafe {
                fixture_gp102_engine_events_set(0);
                fixture_gp102_irq_mock(false, 0, 0, 0);
                fixture_gp102_events_set(0);
                fixture_gsp_read_fails_once(0, 0);
                fixture_gsp_regs(false);
                assert_eq!(fixture_pci_close(self.pci), 0);
            }
        }
    }

    /// Programs a valid GP102 PTOP table: GR0 at intr bit 12 and LCE0 at intr bit 22.
    fn program_valid_ptop(pci: *mut c_void) {
        const CHAIN: u32 = 0x8000_0000;
        let engine_type = |kind: u32| (kind << 2) | 3 | CHAIN;
        let data = |inst: u32| (inst << 26) | 1 | CHAIN;
        let enum_intr = |intr: u32| (intr << 15) | 8 | 2;
        let mut io = Io::new(pci);
        // Chain 0: GR0 (type 0x00, inst 0) -> intr 12
        io.wr(ns::PTOP_DEVICE_INFO, engine_type(0x00));
        io.wr(ns::PTOP_DEVICE_INFO + 4, data(0));
        io.wr(ns::PTOP_DEVICE_INFO + 8, enum_intr(12));
        // Chain 1: LCE0 (type 0x13, inst 0) -> intr 22
        io.wr(ns::PTOP_DEVICE_INFO + 12, engine_type(0x13));
        io.wr(ns::PTOP_DEVICE_INFO + 16, data(0));
        io.wr(ns::PTOP_DEVICE_INFO + 20, enum_intr(22));
        io.wr(ns::PTOP_DEVICE_INFO + 24, 0);
        assert!(!io.failed);
    }

    #[test]
    fn gp102_events_full_lifecycle_and_nonstall_dispatch() {
        let f = TestFixture::new(7, mode::NONSTALL | mode::GR_STALL, 0, 0, 0);
        program_valid_ptop(f.pci);

        start(f.pci, &mut |op| op());

        let mut prepares = 0;
        let mut arms = 0;
        let mut closes = 0;
        // SAFETY: Host test fixture query.
        let ctx = unsafe {
            fixture_gp102_irq_counts(&mut prepares, &mut arms, &mut closes);
            fixture_gp102_irq_last_ctx()
        };
        let mut allowed = 0;
        let mut max_vectors = 0;
        // SAFETY: Host test fixture query.
        unsafe {
            fixture_gp102_irq_prepare_params(&mut allowed, &mut max_vectors);
        }
        assert_eq!((prepares, arms, closes), (1, 1, 0));
        assert_eq!(
            (allowed, max_vectors),
            (MSI, 1),
            "GP102 events must request MSI-only single-vector allocation"
        );
        assert!(!ctx.is_null());

        // `nv_rs_irq_arm` invoked the registered `ops->unmask` callback during `start()`.
        let mut unmasks = 0;
        let mut masks = 0;
        // SAFETY: Host test fixture query.
        unsafe {
            fixture_gp102_irq_callback_counts(&mut unmasks, &mut masks);
        }
        assert_eq!((unmasks, masks), (1, 0));
        assert_eq!(
            Io::new(f.pci).rd(ns::PMC_INTR_EN_SET_NONSTALL),
            (1 << 12) | (1 << 22)
        );
        assert_eq!(Io::new(f.pci).rd(ns::PMC_INTR_EN_SET_STALL), 1 << 12);
        Io::new(f.pci).wr(ns::PMC_INTR_NONSTALL, 1 << 12);
        Io::new(f.pci).wr(ns::GR_NONSTALL_STATUS, ns::NONSTALL_BIT);
        // SAFETY: Callback invocation on active `ctx`.
        unsafe {
            assert_eq!(gp102_top(ctx, 0), WAKE_THREAD);
            gp102_thread(ctx, 0);
        }

        let mut posts = 0;
        let mut last_mask = 0;
        let mut later = 0;
        // SAFETY: Host test fixture query.
        unsafe {
            fixture_gp102_engine_events_counts(&mut posts, &mut last_mask, &mut later);
        }
        assert_eq!(posts, 1);
        assert_eq!(last_mask, 1 << ns::SLOT_GR0);
        assert_eq!(later, 0);

        assert_eq!(stop(f.pci, false, &mut |op| op()), Ok(()));
        assert!(awaits_release(f.pci));
        release_stopped(f.pci);
        assert!(!awaits_release(f.pci));

        // SAFETY: Host test fixture query.
        let closes_lost = unsafe {
            fixture_gp102_irq_counts(&mut prepares, &mut arms, &mut closes);
            fixture_gp102_irq_callback_counts(&mut unmasks, &mut masks);
            fixture_gp102_irq_close_lost_count()
        };
        assert_eq!((closes, closes_lost, unmasks, masks), (1, 0, 1, 1));
    }

    #[test]
    fn gp102_events_ptop_failure_fails_closed_before_irq_prepare() {
        let f = TestFixture::new(3, mode::NONSTALL | mode::GR_STALL, 0, 0, 0);
        // Valid GR0 chain followed by an unterminated chain (CHAIN bit set, no terminating word)
        // so `from_ptop` genuinely returns `PtopError::IncompleteChain` despite a valid prior GR0.
        const CHAIN: u32 = 0x8000_0000;
        let mut io = Io::new(f.pci);
        io.wr(ns::PTOP_DEVICE_INFO, 3 | CHAIN);
        io.wr(ns::PTOP_DEVICE_INFO + 4, 1 | CHAIN);
        io.wr(ns::PTOP_DEVICE_INFO + 8, (12 << 15) | 8 | 2);
        io.wr(ns::PTOP_DEVICE_INFO + 12, (0x13 << 2) | 3 | CHAIN);

        start(f.pci, &mut |op| op());

        let mut prepares = 0;
        let mut arms = 0;
        let mut closes = 0;
        // SAFETY: Host test fixture query.
        unsafe {
            fixture_gp102_irq_counts(&mut prepares, &mut arms, &mut closes);
        }
        assert_eq!((prepares, arms, closes), (0, 0, 0));
        assert!(!awaits_release(f.pci));
    }

    #[test]
    fn gp102_events_arm_failure_closes_and_awaits_release() {
        let f = TestFixture::new(5, mode::NONSTALL | mode::GR_STALL, 0, ENODEV, 0);
        program_valid_ptop(f.pci);

        start(f.pci, &mut |op| op());

        let mut prepares = 0;
        let mut arms = 0;
        let mut closes = 0;
        // SAFETY: Host test fixture query.
        unsafe {
            fixture_gp102_irq_counts(&mut prepares, &mut arms, &mut closes);
        }
        assert_eq!((prepares, arms, closes), (1, 1, 1));
        assert!(awaits_release(f.pci));
        release_stopped(f.pci);
        assert!(!awaits_release(f.pci));
    }

    #[test]
    fn gp102_events_parked_stall_stays_owned_and_rearms_on_recheck() {
        let f = TestFixture::new(9, mode::GR_STALL, 0, 0, 0);
        program_valid_ptop(f.pci);

        start(f.pci, &mut |op| op());
        // SAFETY: Host test fixture query.
        let ctx = unsafe { fixture_gp102_irq_last_ctx() };
        assert!(!ctx.is_null());

        {
            let lock = EventsLock::acquire();
            // SAFETY: `ctx` is live and `lock` is held.
            let e = unsafe { ctx_entry_mut(&lock, ctx) };
            e.on = true;
            e.stall_parked = true;
        }

        // Unmask while parked must NOT re-enable PMC_INTR_EN_SET_STALL, and top_irq must treat
        // the parked GR stall bit as owned (not foreign).
        Io::new(f.pci).wr(ns::PMC_INTR_EN_SET_STALL, 0);
        // SAFETY: Callback invocation on active `ctx`.
        unsafe {
            assert_eq!(gp102_unmask(ctx), 0);
        }
        assert_eq!(Io::new(f.pci).rd(ns::PMC_INTR_EN_SET_STALL), 0);

        // Parked GR stall alone is owned (not foreign) and not dispatched -> NONE.
        Io::new(f.pci).wr(ns::PMC_INTR_STALL, 1 << 12);
        Io::new(f.pci).wr(ns::PMC_INTR_EN_STALL, 1 << 12);
        // SAFETY: Callback invocation on active `ctx`.
        unsafe {
            assert_eq!(gp102_top(ctx, 0), NONE);
        }
        // An unrelated enabled stall bit (bit 5) IS masked as foreign while parked bit 12 stays owned.
        Io::new(f.pci).wr(ns::PMC_INTR_STALL, (1 << 12) | (1 << 5));
        Io::new(f.pci).wr(ns::PMC_INTR_EN_STALL, (1 << 12) | (1 << 5));
        // SAFETY: Callback invocation on active `ctx`.
        unsafe {
            assert_eq!(gp102_top(ctx, 0), HANDLED);
        }
        {
            let lock = EventsLock::acquire();
            // SAFETY: `ctx` is live and `lock` is held.
            let e = unsafe { ctx_entry_mut(&lock, ctx) };
            assert_eq!(
                e.foreign,
                1 << 5,
                "parked GR stall bit must remain owned while unrelated stall bits are foreign"
            );
            assert!(!e.stall_pending, "parked GR stall bit must not dispatch while parked");
        }

        // While a deferred or threaded stall service is in flight, recheck_parked_stall must NOT
        // re-enable GR stall even if PMC_INTR_STALL already cleared.
        Io::new(f.pci).wr(ns::PMC_INTR_STALL, 0);
        Io::new(f.pci).wr(ns::PMC_INTR_EN_SET_STALL, 0);
        {
            let lock = EventsLock::acquire();
            // SAFETY: `ctx` is live and `lock` is held.
            let e = unsafe { ctx_entry_mut(&lock, ctx) };
            e.stall_in_flight = true;
        }
        // SAFETY: Host test fixture clock advance.
        unsafe {
            fixture_clock_advance(ns::STALL_RECHECK_INTERVAL_NS);
        }
        recheck_parked_stall(f.pci);
        assert_eq!(
            Io::new(f.pci).rd(ns::PMC_INTR_EN_SET_STALL),
            0,
            "recheck_parked_stall must not rearm while stall service is in flight"
        );
        {
            let lock = EventsLock::acquire();
            // SAFETY: `ctx` is live and `lock` is held.
            let e = unsafe { ctx_entry_mut(&lock, ctx) };
            assert!(e.stall_parked);
            e.stall_in_flight = false;
        }

        // Once stall_in_flight clears and PMC_INTR_STALL is 0, recheck_parked_stall re-enables GR stall.
        // SAFETY: Host test fixture clock advance.
        unsafe {
            fixture_clock_advance(ns::STALL_RECHECK_INTERVAL_NS);
        }
        recheck_parked_stall(f.pci);

        {
            let lock = EventsLock::acquire();
            // SAFETY: `ctx` is live and `lock` is held.
            let e = unsafe { ctx_entry_mut(&lock, ctx) };
            assert!(!e.stall_parked);
        }
        assert_eq!(Io::new(f.pci).rd(ns::PMC_INTR_EN_SET_STALL), 1 << 12);

        // Abandoned stop calls nv_rs_irq_close_lost (not nv_rs_irq_close) without touching BAR0.
        // SAFETY: Host test fixture BAR0 fault injection to prove stop(abandoned=true) skips BAR0.
        unsafe {
            fixture_gsp_read_fails_once(u64::from(ns::PMC_INTR_EN_NONSTALL), -5);
        }
        assert_eq!(stop(f.pci, true, &mut |op| op()), Ok(()));
        release_stopped(f.pci);
        let mut prepares = 0;
        let mut arms = 0;
        let mut closes = 0;
        let mut unmasks = 0;
        let mut masks = 0;
        // SAFETY: Host test fixture query.
        let closes_lost = unsafe {
            fixture_gp102_irq_counts(&mut prepares, &mut arms, &mut closes);
            fixture_gp102_irq_callback_counts(&mut unmasks, &mut masks);
            fixture_gp102_irq_close_lost_count()
        };
        assert_eq!((closes, closes_lost, masks), (0, 1, 0));
        // The armed read fault must still be unconsumed because stop(abandoned=true) skipped BAR0.
        let mut check_io = Io::new(f.pci);
        let _ = check_io.rd(ns::PMC_INTR_EN_NONSTALL);
        assert!(check_io.failed);
    }

    #[test]
    fn gp102_events_storm_guard_trips_disables_owned_and_logs_once() {
        let f = TestFixture::new(10, mode::NONSTALL | mode::GR_STALL, 0, 0, 0);
        program_valid_ptop(f.pci);

        start(f.pci, &mut |op| op());
        // SAFETY: Host test fixture query.
        let ctx = unsafe { fixture_gp102_irq_last_ctx() };
        assert!(!ctx.is_null());
        {
            let lock = EventsLock::acquire();
            // SAFETY: `ctx` is live and `lock` is held.
            let e = unsafe { ctx_entry_mut(&lock, ctx) };
            e.win_start = ga10x_gsp::now_ns();
            e.win_count = ns::STORM_LIMIT;
            // Pre-latched non-stall completion from before the storm trip must still be delivered.
            e.pending = 1 << ns::SLOT_GR0;
        }
        // SAFETY: Host test fixture query.
        let err_before = unsafe { fixture_ga10x_errors() };
        // SAFETY: Callback invocation on active `ctx`.
        unsafe {
            assert_eq!(gp102_top(ctx, 0), WAKE_THREAD);
            gp102_thread(ctx, 0);
            gp102_thread(ctx, 0);
            assert_eq!(gp102_unmask(ctx), ENODEV);
        }
        let mut posts = 0;
        let mut last_mask = 0;
        let mut later = 0;
        // SAFETY: Host test fixture query.
        unsafe {
            fixture_gp102_engine_events_counts(&mut posts, &mut last_mask, &mut later);
        }
        assert_eq!(posts, 1);
        assert_eq!(last_mask, 1 << ns::SLOT_GR0);
        // SAFETY: Host test fixture query.
        assert_eq!(unsafe { fixture_ga10x_errors() }, err_before + 1);
        assert_eq!(
            Io::new(f.pci).rd(ns::PMC_INTR_EN_CLEAR_NONSTALL),
            (1 << 12) | (1 << 22)
        );
        assert_eq!(Io::new(f.pci).rd(ns::PMC_INTR_EN_CLEAR_STALL), 1 << 12);

        assert_eq!(stop(f.pci, false, &mut |op| op()), Ok(()));
        release_stopped(f.pci);
    }

    #[test]
    fn gp102_events_retry_posts_deferred_slots_and_skips_stopped() {
        let f = TestFixture::new(11, mode::NONSTALL, 0, 0, 0);
        program_valid_ptop(f.pci);

        start(f.pci, &mut |op| op());
        // SAFETY: Host test fixture query.
        let ctx = unsafe { fixture_gp102_irq_last_ctx() };
        assert!(!ctx.is_null());

        // Inject a persistent negative return from `nv_rs_rmapi_engine_events` so `post()`
        // exhausts `LOCK_TRIES`, restores `e.pending`, sets `POST_DEFERRED`, and kicks `later`.
        // SAFETY: Host test fixture configuration.
        unsafe {
            fixture_gp102_engine_events_set(EBUSY);
        }
        Io::new(f.pci).wr(ns::PMC_INTR_NONSTALL, 1 << 12);
        Io::new(f.pci).wr(ns::GR_NONSTALL_STATUS, ns::NONSTALL_BIT);
        // SAFETY: Callback invocation on active `ctx`.
        unsafe {
            assert_eq!(gp102_top(ctx, 0), WAKE_THREAD);
            gp102_thread(ctx, 0);
        }
        let mut posts = 0;
        let mut last_mask = 0;
        let mut later = 0;
        // SAFETY: Host test fixture query.
        unsafe {
            fixture_gp102_engine_events_counts(&mut posts, &mut last_mask, &mut later);
        }
        assert_eq!(later, 1);
        {
            let lock = EventsLock::acquire();
            // SAFETY: `ctx` is live and `lock` is held.
            let e = unsafe { ctx_entry_mut(&lock, ctx) };
            assert_ne!(e.flags & flags::POST_DEFERRED, 0);
            assert_eq!(e.pending, 1 << ns::SLOT_GR0);
        }

        // `retry()` delivers the deferred slot mask exactly once.
        let mut deliveries = 0u32;
        let mut posted = (0u32, 0u32);
        retry(&mut |gpu, mask| {
            deliveries += 1;
            posted = (gpu, mask);
        });
        assert_eq!(deliveries, 1);
        assert_eq!(posted, (11, 1 << ns::SLOT_GR0));
        retry(&mut |_, _| deliveries += 1);
        assert_eq!(deliveries, 1);

        // After stop(), retry must skip the slot completely.
        assert_eq!(stop(f.pci, false, &mut |op| op()), Ok(()));
        {
            let lock = EventsLock::acquire();
            // SAFETY: `ctx` is live and `lock` is held.
            let e = unsafe { ctx_entry_mut(&lock, ctx) };
            e.pending = 1 << ns::SLOT_GR0;
        }
        let mut posted_after = false;
        retry(&mut |_, _| posted_after = true);
        assert!(!posted_after);

        release_stopped(f.pci);
    }

    #[test]
    fn gp102_events_stall_lock_busy_defers_and_retry_services_and_rearms() {
        let f = TestFixture::new(11, mode::NONSTALL | mode::GR_STALL, 0, 0, 0);
        program_valid_ptop(f.pci);

        start(f.pci, &mut |op| op());
        // SAFETY: Host test fixture query.
        let ctx = unsafe { fixture_gp102_irq_last_ctx() };
        assert!(!ctx.is_null());

        // First verify a single busy trylock succeeds on the retry attempt inside `service_stall`.
        Io::new(f.pci).wr(ns::PMC_INTR_STALL, 1 << 12);
        Io::new(f.pci).wr(ns::PMC_INTR_EN_STALL, 1 << 12);
        // SAFETY: Callback invocation on active `ctx`.
        unsafe {
            assert_eq!(gp102_top(ctx, 0), WAKE_THREAD);
        }
        crate::rmapi_node::test_locks::TRYLOCK_BUSY.set(true);
        Io::new(f.pci).wr(ns::PMC_INTR_STALL, 0);
        // SAFETY: Callback invocation on active `ctx`.
        unsafe {
            gp102_thread(ctx, 0);
        }
        {
            let lock = EventsLock::acquire();
            // SAFETY: `ctx` is live and `lock` is held.
            let e = unsafe { ctx_entry_mut(&lock, ctx) };
            assert_eq!(e.stall_serviced, 1);
            assert!(!e.stall_parked);
            assert!(!e.stall_deferred);
            assert!(!e.stall_in_flight);
        }

        // Now exhaust all `LOCK_TRIES + 1` trylock attempts in `service_stall` so it records
        // `STALL_LOCK_BUSY`, sets `stall_parked` + `stall_deferred`, and schedules `events_later`.
        Io::new(f.pci).wr(ns::PMC_INTR_STALL, 1 << 12);
        Io::new(f.pci).wr(ns::PMC_INTR_EN_STALL, 1 << 12);
        // SAFETY: Callback invocation on active `ctx`.
        unsafe {
            assert_eq!(gp102_top(ctx, 0), WAKE_THREAD);
        }
        crate::rmapi_node::test_locks::TRYLOCK_BUSY_COUNT.set(LOCK_TRIES + 1);
        Io::new(f.pci).wr(ns::PMC_INTR_STALL, 0);
        Io::new(f.pci).wr(ns::PMC_INTR_EN_SET_STALL, 0);
        // SAFETY: Callback invocation on active `ctx`.
        unsafe {
            gp102_thread(ctx, 0);
        }
        {
            let lock = EventsLock::acquire();
            // SAFETY: `ctx` is live and `lock` is held.
            let e = unsafe { ctx_entry_mut(&lock, ctx) };
            assert_ne!(e.flags & flags::STALL_LOCK_BUSY, 0);
            assert!(e.stall_parked);
            assert!(e.stall_deferred);
            assert!(!e.stall_in_flight);
        }
        let mut posts = 0;
        let mut last_mask = 0;
        let mut later = 0;
        // SAFETY: Host test fixture query.
        unsafe {
            fixture_gp102_engine_events_counts(&mut posts, &mut last_mask, &mut later);
        }
        assert_eq!(later, 1);

        // A non-stall wakeup must not prematurely clear `stall_deferred` or rearm stall; `retry()`
        // services and rearms once `PMC_INTR_STALL` clears.
        Io::new(f.pci).wr(ns::PMC_INTR_NONSTALL, 1 << 12);
        Io::new(f.pci).wr(ns::GR_NONSTALL_STATUS, ns::NONSTALL_BIT);
        // SAFETY: Callback invocation on active `ctx`.
        unsafe {
            assert_eq!(gp102_top(ctx, 0), WAKE_THREAD);
            gp102_thread(ctx, 0);
        }
        assert_eq!(
            Io::new(f.pci).rd(ns::PMC_INTR_EN_SET_STALL),
            0,
            "non-stall thread wakeup must not rearm a deferred stall"
        );
        {
            let lock = EventsLock::acquire();
            // SAFETY: `ctx` is live and `lock` is held.
            let e = unsafe { ctx_entry_mut(&lock, ctx) };
            assert!(e.stall_deferred);
            assert!(e.stall_parked);
        }

        let mut posted = 0u32;
        retry(&mut |_gpu, mask| posted |= mask);
        assert_eq!(posted, 0);
        {
            let lock = EventsLock::acquire();
            // SAFETY: `ctx` is live and `lock` is held.
            let e = unsafe { ctx_entry_mut(&lock, ctx) };
            assert_eq!(e.stall_serviced, 2);
            assert!(!e.stall_deferred);
            assert!(!e.stall_parked);
        }
        assert_eq!(Io::new(f.pci).rd(ns::PMC_INTR_EN_SET_STALL), 1 << 12);

        assert_eq!(stop(f.pci, false, &mut |op| op()), Ok(()));
        release_stopped(f.pci);
    }

    #[test]
    fn gp102_events_arm_failure_with_close_error_keeps_slot_pinned() {
        let f = TestFixture::new(12, mode::NONSTALL | mode::GR_STALL, 0, ENODEV, -16);
        program_valid_ptop(f.pci);

        start(f.pci, &mut |op| op());
        assert!(
            !awaits_release(f.pci),
            "failed irq close must not mark slot releasable"
        );

        // A late unmask or top-half interrupt after failed close must be refused without touching BAR0.
        // SAFETY: Host test fixture query and BAR0 fault injection.
        let ctx = unsafe {
            fixture_gsp_read_fails_once(u64::from(ns::PMC_INTR_NONSTALL), -5);
            fixture_gp102_irq_last_ctx()
        };
        assert!(!ctx.is_null());
        // SAFETY: Callback invocation on pinned `ctx`.
        unsafe {
            assert_eq!(gp102_unmask(ctx), ENODEV);
            assert_eq!(gp102_top(ctx, 0), NONE);
        }
        let mut check_io = Io::new(f.pci);
        let _ = check_io.rd(ns::PMC_INTR_NONSTALL);
        assert!(
            check_io.failed,
            "gp102_top with !e.on must not touch BAR0"
        );

        // A retry `stop(false)` while close still fails returns Err(-16), retries `nv_rs_irq_close`
        // with the preserved handle, and keeps the slot pinned.
        assert_eq!(stop(f.pci, false, &mut |op| op()), Err(-16));
        assert!(!awaits_release(f.pci));
        release_stopped(f.pci);
        {
            let lock = EventsLock::acquire();
            let idx = find_idx_locked(&lock, f.pci)
                .expect("slot with failed irq close must stay pinned");
            // SAFETY: `lock` is held and `idx < MAX_GP102`.
            let e = unsafe { entry_mut(&lock, idx) };
            assert_eq!(e.irqs, 0);
            assert!(!e.irq.is_null(), "unfreed irq handle must be preserved for retry");
        }
        let mut prepares = 0;
        let mut arms = 0;
        let mut closes = 0;
        // SAFETY: Host test fixture query.
        unsafe {
            fixture_gp102_irq_counts(&mut prepares, &mut arms, &mut closes);
        }
        assert_eq!(closes, 2);

        // Once close can succeed (e.g. device removal via `stop(true)`), the preserved handle is
        // closed via `nv_rs_irq_close_lost` and `release_stopped` frees the slot cleanly.
        // SAFETY: Host test fixture control.
        unsafe {
            fixture_gp102_irq_close_rc_set(0);
        }
        assert_eq!(stop(f.pci, true, &mut |op| op()), Ok(()));
        assert!(awaits_release(f.pci));
        release_stopped(f.pci);
        assert!(!awaits_release(f.pci));
        // SAFETY: Host test fixture query.
        assert_eq!(unsafe { fixture_gp102_irq_close_lost_count() }, 1);
    }

    #[test]
    fn gp102_events_normal_stop_close_failure_returns_error_and_recovers() {
        let f = TestFixture::new(14, mode::NONSTALL | mode::GR_STALL, 0, 0, -16);
        program_valid_ptop(f.pci);

        // Normal start succeeds and arms the vector via `ops->unmask`.
        start(f.pci, &mut |op| op());
        // SAFETY: Host test fixture query.
        let ctx = unsafe { fixture_gp102_irq_last_ctx() };
        assert!(!ctx.is_null());

        // Active non-stall dispatch works before teardown.
        Io::new(f.pci).wr(ns::PMC_INTR_NONSTALL, 1 << 12);
        Io::new(f.pci).wr(ns::GR_NONSTALL_STATUS, ns::NONSTALL_BIT);
        // SAFETY: Callback invocation on active `ctx`.
        unsafe {
            assert_eq!(gp102_top(ctx, 0), WAKE_THREAD);
            gp102_thread(ctx, 0);
        }

        // Normal teardown with a failing `nv_rs_irq_close` AND a BAR0 fault during post-close
        // register readback propagates Err(-16), persists `e.lost = true`, leaves the slot pinned,
        // and rejects late callbacks.
        // SAFETY: Host test fixture BAR0 fault injection.
        unsafe {
            fixture_gsp_read_fails_once(u64::from(ns::PMC_INTR_EN_NONSTALL), EIO);
        }
        assert_eq!(stop(f.pci, false, &mut |op| op()), Err(-16));
        assert!(!awaits_release(f.pci));
        release_stopped(f.pci);
        // SAFETY: Callback invocation on pinned `ctx`.
        unsafe {
            assert_eq!(gp102_unmask(ctx), ENODEV);
            assert_eq!(gp102_top(ctx, 0), NONE);
        }
        {
            let lock = EventsLock::acquire();
            let idx = find_idx_locked(&lock, f.pci)
                .expect("slot must stay pinned while irq close fails");
            // SAFETY: `lock` is held and `idx < MAX_GP102`.
            let e = unsafe { entry_mut(&lock, idx) };
            assert!(e.lost, "BAR0 failure during teardown must persist in e.lost");
            assert!(!e.irq.is_null(), "irq handle must remain retained for retry");
        }

        // Once close succeeds, even `stop(false)` must automatically use `nv_rs_irq_close_lost`
        // because `e.lost` was persisted above, and `release_stopped` reclaims the slot.
        // SAFETY: Host test fixture control.
        unsafe {
            fixture_gp102_irq_close_rc_set(0);
        }
        assert_eq!(stop(f.pci, false, &mut |op| op()), Ok(()));
        assert!(awaits_release(f.pci));
        release_stopped(f.pci);
        assert!(!awaits_release(f.pci));
        // SAFETY: Host test fixture query.
        assert_eq!(unsafe { fixture_gp102_irq_close_lost_count() }, 1);
    }

    #[test]
    fn gp102_events_abandoned_stop_quiesces_retry_before_irq_close() {
        let f = TestFixture::new(15, mode::GR_STALL, 0, 0, 0);
        program_valid_ptop(f.pci);

        start(f.pci, &mut |op| op());
        // SAFETY: Host test fixture query.
        let ctx = unsafe { fixture_gp102_irq_last_ctx() };
        assert!(!ctx.is_null());
        {
            let lock = EventsLock::acquire();
            // SAFETY: `ctx` is live and `lock` is held.
            let e = unsafe { ctx_entry_mut(&lock, ctx) };
            e.stall_parked = true;
            e.stall_deferred = true;
        }

        // `with_node_lock` must execute `stop`'s `e.on = false` / `e.lost = true` transition
        // under `nv_rs_rmapi_node_lock` before `nv_rs_irq_close_lost` closes the vector, so any
        // `retry()` that runs once the node lock is released observes the entry already inactive
        // and abandoned.
        let mut node_lock_ran = false;
        let res = stop(f.pci, true, &mut |op| {
            node_lock_ran = true;
            op();
            // SAFETY: Host test fixture query.
            assert_eq!(
                unsafe { fixture_gp102_irq_close_lost_count() },
                0,
                "node-lock state transition must complete before IRQ closure"
            );
            retry(&mut |_, _| panic!("abandoned slot must not post after node-lock transition"));
        });
        assert_eq!(res, Ok(()));
        assert!(node_lock_ran);
        // SAFETY: Host test fixture query.
        assert_eq!(unsafe { fixture_gp102_irq_close_lost_count() }, 1);
        {
            let lock = EventsLock::acquire();
            // SAFETY: `ctx` is live and `lock` is held.
            let e = unsafe { ctx_entry_mut(&lock, ctx) };
            assert_eq!(e.stall_serviced, 0);
        }

        release_stopped(f.pci);
    }

    #[test]
    fn gp102_events_irq_thread_revalidates_after_trylock_and_skips_abandoned_service() {
        use core::sync::atomic::{AtomicPtr, Ordering};
        static INTERLEAVE_CTX: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());

        fn mark_abandoned_during_trylock() {
            let ctx = INTERLEAVE_CTX.load(Ordering::Acquire);
            assert!(!ctx.is_null());
            let lock = EventsLock::acquire();
            // SAFETY: `ctx` points to the live `GP102` entry under test and `lock` is held.
            let e = unsafe { ctx_entry_mut(&lock, ctx) };
            e.stopping = true;
            e.lost = true;
            e.on = false;
        }

        let f = TestFixture::new(16, mode::GR_STALL, 0, 0, 0);
        program_valid_ptop(f.pci);
        start(f.pci, &mut |op| op());
        // SAFETY: Host test fixture query.
        let ctx = unsafe { fixture_gp102_irq_last_ctx() };
        assert!(!ctx.is_null());

        Io::new(f.pci).wr(ns::PMC_INTR_STALL, 1 << 12);
        Io::new(f.pci).wr(ns::PMC_INTR_EN_STALL, 1 << 12);
        // SAFETY: Callback invocation on active `ctx`.
        unsafe {
            assert_eq!(gp102_top(ctx, 0), WAKE_THREAD);
        }

        // Simulate teardown marking the entry abandoned after `service_stall` passes its
        // pre-trylock check and before it finishes acquiring `RmapiNodeLockGuard`.
        INTERLEAVE_CTX.store(ctx, Ordering::Release);
        crate::rmapi_node::test_locks::AFTER_TRYLOCK.set(Some(mark_abandoned_during_trylock));
        // SAFETY: Callback invocation on `ctx`.
        unsafe {
            gp102_thread(ctx, 0);
        }
        INTERLEAVE_CTX.store(core::ptr::null_mut(), Ordering::Release);

        {
            let lock = EventsLock::acquire();
            // SAFETY: `ctx` is live and `lock` is held.
            let e = unsafe { ctx_entry_mut(&lock, ctx) };
            assert_eq!(
                e.stall_serviced, 0,
                "post-trylock revalidation must skip stall service after abandoned teardown"
            );
            assert!(!e.stall_in_flight);
        }

        assert_eq!(stop(f.pci, true, &mut |op| op()), Ok(()));
        release_stopped(f.pci);
    }

    #[test]
    fn gp102_events_deferred_retry_enforces_stall_rate_limit() {
        let f = TestFixture::new(13, mode::GR_STALL, 0, 0, 0);
        program_valid_ptop(f.pci);

        start(f.pci, &mut |op| op());
        // SAFETY: Host test fixture query.
        let ctx = unsafe { fixture_gp102_irq_last_ctx() };
        assert!(!ctx.is_null());

        {
            let lock = EventsLock::acquire();
            // SAFETY: `ctx` is live and `lock` is held.
            let e = unsafe { ctx_entry_mut(&lock, ctx) };
            e.stall_win_start = ga10x_gsp::now_ns();
            e.stall_win_count = ns::STALL_LIMIT;
            e.stall_parked = true;
            e.stall_deferred = true;
        }
        Io::new(f.pci).wr(ns::PMC_INTR_EN_CLEAR_STALL, 0);
        // SAFETY: Host test fixture query.
        let err_before = unsafe { fixture_ga10x_errors() };

        retry(&mut |_, _| {});

        // SAFETY: Host test fixture query.
        assert_eq!(unsafe { fixture_ga10x_errors() }, err_before + 1);
        assert_eq!(Io::new(f.pci).rd(ns::PMC_INTR_EN_CLEAR_STALL), 1 << 12);
        {
            let lock = EventsLock::acquire();
            // SAFETY: `ctx` is live and `lock` is held.
            let e = unsafe { ctx_entry_mut(&lock, ctx) };
            assert!(e.stall_off);
            assert!(e.stall_parked);
            assert!(!e.stall_deferred);
            assert!(!e.stall_in_flight);
            assert_eq!(e.stall_serviced, 0);
            assert_ne!(e.flags & flags::STALL_STORM, 0);
        }

        assert_eq!(stop(f.pci, false, &mut |op| op()), Ok(()));
        release_stopped(f.pci);
    }
}
