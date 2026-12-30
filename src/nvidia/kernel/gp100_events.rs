//! Tesla P100 (GP100) engine interrupts for the Pascal runtime, on an MSI vector of the GPU's own.
//!
//! The Pascal runtime takes no interrupts: stall interrupts are serviced only when libcuda calls
//! `MC_SERVICE_INTERRUPTS` (`0x20801702`), and the engines' non-stall interrupts never become the
//! RM events libcuda waits on, so every blocking wait ran to libcuda's poll timeout (8 x 1 s at
//! context creation on the P100). This module, between `activate_legacy_runtime` and the
//! runtime's deactivation (`adapter_start.rs` `serve_gp107_runtime`, GP100 only):
//! - takes one MSI vector (`nv_rs_irq_prepare`, as the GA10x event code does);
//! - enables the PMC non-stall bits of GR and LCE0..2 (`0x164`) and, with `gp100_events` bit 1,
//!   the PMC stall bits of GR and PFIFO (`0x160`);
//! - in hard IRQ clears the non-stall sources and masks the owned stall bits
//!   (`gp100_nonstall::top`), then re-arms the MSI (`0x88704 = 0`);
//! - in the IRQ thread services the stall bank (PGRAPH and PFIFO/PBDMA) with the same code `MC_SERVICE_INTERRUPTS`
//!   runs (`rmapi_node::service_gpu_interrupts`, RM API node lock only tried), enables the stall
//!   bit again, and posts the non-stall slots as RM events (`nv_rs_rmapi_engine_events` ->
//!   `gsp_route.rs` `nv_rs_gpu_events`, the GV100 / GA10x path: every OS-event file registered
//!   with `NV01_EVENT_NONSTALL_INTR` for GR0 `0x0c` or CE0..2 `0x17..0x19` on the GPU's subdevice
//!   is posted, and its poll returns readable).
//!
//! The stall bit is enabled again only when it is not pending (`gp100_nonstall::service_and_rearm`:
//! a trap that arrives between the service and the enable is serviced too). One that is still
//! left masked (busy lock, round limit) is enabled again by the next `MC_SERVICE_INTERRUPTS`
//! ([`kick_parked`]). Before that, one such race turned the stall service off until unload and
//! every later CUDA start on the GPU waited 8 x 1 s (report 34).
//!
//! At stop every enable this module set is cleared again and the vector is freed before the
//! runtime is deactivated and the ACR restore runs. A storm guard turns everything off for the
//! session (one error line) above `STORM_LIMIT` of our own interrupts per `STORM_WINDOW_NS`;
//! foreign-only interrupts (an enabled stall source that is not ours, left for its owner) are
//! not counted, do not re-arm the MSI and return `NONE`.
//!
//! Lock hierarchy: `gp100_events_lock` (`spin_lock_irqsave`) is a strict leaf lock
//! (`nv_rs_rm_api_lock -> nv_rs_rmapi_lock -> irq->transition -> irq->top_lock -> gp100_events_lock`).
//! Never call `nv_rs_irq_*`, `nv_rs_rmapi_*`, `sleep_us`, `ga10x_gsp::{note,error}`, or
//! `nv_rs_bringup_note` while holding `EventsLock`. All lifecycle, `pending`, `generation` and
//! `on` transitions are serialized by it: pending-word consumption never pairs a word with
//! another activation and never restores an old-generation word.

use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};

use crate::ga10x_gsp;
use crate::irq::{IrqCallbacks, HANDLED, MSI, NONE, WAKE_THREAD};
use crate::rmapi_node::RmapiNodeLockGuard;
use nv_rs_core::gpu::gp100_cold_post::PCI_ID;
use nv_rs_core::gpu::gp100_nonstall::{self as ns, flags, mode, note, Bar0, Routing};
use nv_rs_core::gpu::intr_routing::{errno_note, sat};
use nv_rs_core::gpu::{gv100::load::access::PciAddress, msix};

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
    fn nv_rs_pci_read32_irq(pci: *mut c_void, offset: u64, value: *mut u32) -> i32;
    fn nv_rs_pci_write32_irq(pci: *mut c_void, offset: u64, value: u32) -> i32;
    fn nv_rs_pci_gpu_id(pci: *mut c_void) -> u32;
    fn nv_rs_rmapi_engine_events(gpu: u32, mask: u32) -> i32;
    fn nv_rs_rmapi_engine_events_later();
    fn nv_rs_bringup_note(pci: *mut c_void, code: u32, value: u32);
    fn nv_rs_pci_bdf(
        pci: *mut c_void,
        domain: *mut u16,
        bus: *mut u8,
        dev: *mut u8,
        func: *mut u8,
    ) -> bool;
    fn nv_rs_gp100_events() -> u32;
    fn nv_rs_gp100_events_lock() -> usize;
    fn nv_rs_gp100_events_unlock(flags: usize);
}

const ENODEV: i32 = -19;
const EIO: i32 = -5;
/// Tries of the RM API node lock from the IRQ thread, about 75 us apart (about 150-200 ms).
const LOCK_TRIES: u32 = 2000;
/// One slot per live GPU, like the other live-engine tables (`MAX_LIVE_GPUS` = 8).
/// Fixed at 4 before 2026-12-23: a host with 5+ P100s left the extra cards without
/// events (bring-up note `4c4703e0 3`, then 8 x 1 s per context create).
const MAX_GP100: usize = crate::rmapi_engine::MAX_LIVE_GPUS;
/// `note::PARK` and `note::KICK` lines taken this module load (`ns::EVERY_NOTE_CAP` each, all
/// GPUs together; not reset per activation).
static PARK_NOTES: AtomicU32 = AtomicU32::new(0);
static KICK_NOTES: AtomicU32 = AtomicU32::new(0);

/// Leaf `spin_lock_irqsave` guard serializing all `GP100` table and `Entry` state transitions
/// across hard-IRQ top half, IRQ thread, deferred `retry`, `kick_parked`, and `start`/`stop`.
/// The GV100 table in `ga10x_events` uses the same leaf lock for its binding, owner close,
/// and deferred consumption/restore.
pub(crate) struct EventsLock(usize);

impl EventsLock {
    pub(crate) fn acquire() -> Self {
        // SAFETY: `nv_rs_gp100_events_lock` acquires the leaf `gp100_events_lock` via
        // `spin_lock_irqsave` and returns saved IRQ flags for the matching unlock in `Drop`.
        Self(unsafe { nv_rs_gp100_events_lock() })
    }
}

impl Drop for EventsLock {
    fn drop(&mut self) {
        // SAFETY: `self.0` holds the IRQ flags returned by `nv_rs_gp100_events_lock`.
        unsafe { nv_rs_gp100_events_unlock(self.0) };
    }
}

struct Io(*mut c_void);

impl Bar0 for Io {
    fn rd(&mut self, offset: u32) -> u32 {
        let mut v = u32::MAX;
        // SAFETY: `self.0` is a live PCI device pointer owned by an active entry; `v` is a live
        // out-pointer for the 32-bit read.
        unsafe { nv_rs_pci_read32_irq(self.0, u64::from(offset), &mut v) };
        v
    }
    fn wr(&mut self, offset: u32, value: u32) {
        // SAFETY: `self.0` is a live PCI device pointer owned by an active entry.
        unsafe { nv_rs_pci_write32_irq(self.0, u64::from(offset), value) };
    }
}

/// One P100's interrupts. Valid all-zero. The routing bits and the `owned_*` masks are written
/// in [`start`] before the vector exists (and cleared in [`reset`] when the slot is free).
/// Every field is atomic so the table is only ever accessed through shared references, including
/// from the IRQ callbacks and deferred readers that run alongside [`stop`] and [`find`].
struct Entry {
    pci: AtomicPtr<c_void>,
    irq: AtomicPtr<c_void>,
    gpu: AtomicU32,
    routing_gr_bit: AtomicU32,
    routing_ce_bit: [AtomicU32; ns::MAX_LCE],
    /// Every enable bit this entry may set, cleared again at mask and at stop.
    owned_nonstall: AtomicU32,
    owned_stall: AtomicU32,
    /// Non-stall bits enabled now (stuck bits leave it).
    nonstall: AtomicU32,
    on: AtomicBool,
    pending: AtomicU32,
    /// Incremented on every [`start`] and [`stop`] lifecycle transition of this slot, so a
    /// deferred snapshot can tell that the slot was reused or torn down around its `pending` swap.
    generation: AtomicU32,
    stall_pending: AtomicBool,
    stall_parked: AtomicBool,
    /// The stall service hit its own rate limit: off for the session.
    stall_off: AtomicBool,
    stall_win_start: AtomicU64,
    stall_win_count: AtomicU32,
    tripped: AtomicBool,
    trip_logged: AtomicBool,
    first_logged: AtomicBool,
    win_start: AtomicU64,
    win_count: AtomicU32,
    stuck: AtomicU32,
    foreign: AtomicU32,
    flags: AtomicU32,
    seen: AtomicU32,
    registered: AtomicU32,
    irqs: AtomicU64,
    posts: AtomicU64,
    stall_serviced: AtomicU64,
    /// A stall interrupt pending again right after a service or the enable, serviced again.
    stall_races: AtomicU64,
    /// The stall bit left masked (round limit or busy lock).
    stall_parks: AtomicU64,
    /// `now_ns` when the stall bit went from enabled to parked, for `note::KICK`.
    park_since_ns: AtomicU64,
    /// `MC_SERVICE_INTERRUPTS` enabled a masked stall bit again.
    stall_kicks: AtomicU64,
    race_logged: AtomicBool,
    park_noted: AtomicBool,
    kick_logged: AtomicBool,
    /// PFIFO/PBDMA source registers saved by [`start`] before `enable_pfifo_interrupts`;
    /// `pfifo_saved` is true while they are owed a restore at `stop` or on a failed arm.
    pfifo_saved: AtomicBool,
    pfifo_scheduler: AtomicU32,
    pfifo_intr_en: AtomicU32,
    pfifo_pbdmas: AtomicU32,
    pfifo_pbdma_rmw: [AtomicU32; ns::PFIFO_MAX_PBDMAS as usize],
    pfifo_pbdma_en0: [AtomicU32; ns::PFIFO_MAX_PBDMAS as usize],
    pfifo_pbdma_en1: [AtomicU32; ns::PFIFO_MAX_PBDMAS as usize],
}

struct Table([Entry; MAX_GP100]);

#[allow(clippy::declare_interior_mutable_const)]
const EMPTY: Entry = Entry {
    pci: AtomicPtr::new(core::ptr::null_mut()),
    irq: AtomicPtr::new(core::ptr::null_mut()),
    gpu: AtomicU32::new(0),
    routing_gr_bit: AtomicU32::new(u32::MAX),
    routing_ce_bit: [const { AtomicU32::new(u32::MAX) }; ns::MAX_LCE],
    owned_nonstall: AtomicU32::new(0),
    owned_stall: AtomicU32::new(0),
    nonstall: AtomicU32::new(0),
    on: AtomicBool::new(false),
    pending: AtomicU32::new(0),
    generation: AtomicU32::new(0),
    stall_pending: AtomicBool::new(false),
    stall_parked: AtomicBool::new(false),
    stall_off: AtomicBool::new(false),
    stall_win_start: AtomicU64::new(0),
    stall_win_count: AtomicU32::new(0),
    tripped: AtomicBool::new(false),
    trip_logged: AtomicBool::new(false),
    first_logged: AtomicBool::new(false),
    win_start: AtomicU64::new(0),
    win_count: AtomicU32::new(0),
    stuck: AtomicU32::new(0),
    foreign: AtomicU32::new(0),
    flags: AtomicU32::new(0),
    seen: AtomicU32::new(0),
    registered: AtomicU32::new(0),
    irqs: AtomicU64::new(0),
    posts: AtomicU64::new(0),
    stall_serviced: AtomicU64::new(0),
    stall_races: AtomicU64::new(0),
    stall_parks: AtomicU64::new(0),
    park_since_ns: AtomicU64::new(0),
    stall_kicks: AtomicU64::new(0),
    race_logged: AtomicBool::new(false),
    park_noted: AtomicBool::new(false),
    kick_logged: AtomicBool::new(false),
    pfifo_saved: AtomicBool::new(false),
    pfifo_scheduler: AtomicU32::new(0),
    pfifo_intr_en: AtomicU32::new(0),
    pfifo_pbdmas: AtomicU32::new(0),
    pfifo_pbdma_rmw: [const { AtomicU32::new(0) }; ns::PFIFO_MAX_PBDMAS as usize],
    pfifo_pbdma_en0: [const { AtomicU32::new(0) }; ns::PFIFO_MAX_PBDMAS as usize],
    pfifo_pbdma_en1: [const { AtomicU32::new(0) }; ns::PFIFO_MAX_PBDMAS as usize],
};
static GP100: Table = Table([EMPTY; MAX_GP100]);

impl Entry {
    fn pci(&self) -> *mut c_void {
        self.pci.load(Ordering::Acquire)
    }

    fn routing(&self) -> Routing {
        let mut routing = Routing::NONE;
        routing.gr_bit = self.routing_gr_bit.load(Ordering::Acquire);
        for (dst, src) in routing.ce_bit.iter_mut().zip(self.routing_ce_bit.iter()) {
            *dst = src.load(Ordering::Acquire);
        }
        routing
    }

    fn set_routing(&self, routing: Routing) {
        self.routing_gr_bit
            .store(routing.gr_bit, Ordering::Release);
        for (dst, src) in self.routing_ce_bit.iter().zip(routing.ce_bit.iter()) {
            dst.store(*src, Ordering::Release);
        }
    }

    fn owned_nonstall_mask(&self) -> u32 {
        self.owned_nonstall.load(Ordering::Acquire)
    }

    fn owned_stall_mask(&self) -> u32 {
        self.owned_stall.load(Ordering::Acquire)
    }

    fn clear_owned(&self, io: &mut Io) {
        let owned_nonstall = self.owned_nonstall_mask();
        if owned_nonstall != 0 {
            io.wr(ns::PMC_INTR_EN_CLEAR_NONSTALL, owned_nonstall);
        }
        let owned_stall = self.owned_stall_mask();
        if owned_stall != 0 {
            io.wr(ns::PMC_INTR_EN_CLEAR_STALL, owned_stall);
        }
    }

    fn store_pfifo_saved(&self, saved: &ns::PfifoInterrupts) {
        self.pfifo_scheduler.store(saved.scheduler, Ordering::Relaxed);
        self.pfifo_intr_en.store(saved.intr_en, Ordering::Relaxed);
        self.pfifo_pbdmas.store(u32::from(saved.pbdmas), Ordering::Relaxed);
        for i in 0..usize::from(saved.pbdmas) {
            self.pfifo_pbdma_rmw[i].store(saved.pbdma_rmw[i], Ordering::Relaxed);
            self.pfifo_pbdma_en0[i].store(saved.pbdma_en0[i], Ordering::Relaxed);
            self.pfifo_pbdma_en1[i].store(saved.pbdma_en1[i], Ordering::Relaxed);
        }
        self.pfifo_saved.store(true, Ordering::Release);
    }

    /// Fills `saved` from the entry when a restore is owed and returns true. The caller's
    /// `pfifo_saved` marker is the validity of the record, so an all-zero saved configuration is
    /// still restored.
    fn take_pfifo_saved(&self, saved: &mut ns::PfifoInterrupts) -> bool {
        if !self.pfifo_saved.swap(false, Ordering::AcqRel) {
            return false;
        }
        let pbdmas = self.pfifo_pbdmas.load(Ordering::Acquire) as u8;
        saved.scheduler = self.pfifo_scheduler.load(Ordering::Acquire);
        saved.intr_en = self.pfifo_intr_en.load(Ordering::Acquire);
        saved.pbdmas = pbdmas.min(ns::PFIFO_MAX_PBDMAS);
        for i in 0..usize::from(saved.pbdmas) {
            saved.pbdma_rmw[i] = self.pfifo_pbdma_rmw[i].load(Ordering::Acquire);
            saved.pbdma_en0[i] = self.pfifo_pbdma_en0[i].load(Ordering::Acquire);
            saved.pbdma_en1[i] = self.pfifo_pbdma_en1[i].load(Ordering::Acquire);
        }
        true
    }

    fn stall_blocked(&self) -> bool {
        !self.on.load(Ordering::Acquire)
            || self.tripped.load(Ordering::Acquire)
            || self.stall_off.load(Ordering::Acquire)
    }

    /// Thread: a stall-bank interrupt (PGRAPH or PFIFO) fired and is masked. The RM API node lock
    /// is only tried. With it held, [`Entry::service_and_rearm`] runs the service
    /// `MC_SERVICE_INTERRUPTS` runs and enables the bit again, servicing again a trap that
    /// arrived meanwhile. A bit that stays masked (busy lock, round limit) is parked; libcuda's
    /// `MC_SERVICE_INTERRUPTS` services it and [`kick_parked`] enables it again there.
    fn service_stall(&self) {
        let tripped = {
            let _lock = EventsLock::acquire();
            let pci = self.pci();
            if pci.is_null() || self.stall_off.load(Ordering::Acquire) {
                return;
            }
            let (start, count, trip) = ns::stall_tick(
                self.stall_win_start.load(Ordering::Relaxed),
                self.stall_win_count.load(Ordering::Relaxed),
                ga10x_gsp::now_ns(),
            );
            self.stall_win_start.store(start, Ordering::Relaxed);
            self.stall_win_count.store(count, Ordering::Relaxed);
            if trip {
                // the bit is masked (top half) and stays masked; MC_SERVICE_INTERRUPTS still works
                self.stall_off.store(true, Ordering::Release);
                self.stall_parked.store(true, Ordering::Release);
                self.flags.fetch_or(flags::STALL_STORM, Ordering::Relaxed);
                Io(pci).wr(ns::PMC_INTR_EN_CLEAR_STALL, self.owned_stall_mask());
                Some((pci, self.gpu.load(Ordering::Acquire)))
            } else {
                None
            }
        };
        if let Some((pci, gpu)) = tripped {
            ga10x_gsp::error(
                pci,
                b"gp100 events: GR stall service rate limit, off (GPU, limit, window ns, 0)\0",
                u64::from(gpu),
                u64::from(ns::STALL_LIMIT),
                ns::STORM_WINDOW_NS,
                0,
            );
            return;
        }
        let mut tries = 0u32;
        loop {
            let active = {
                let _lock = EventsLock::acquire();
                !self.pci().is_null() && !self.stall_blocked()
            };
            if !active {
                return;
            }
            // SAFETY: Non-blocking RMAPI node lock acquisition in IRQ thread context (outside
            // `EventsLock`), released on guard drop.
            if let Some(_node_guard) = unsafe { RmapiNodeLockGuard::try_acquire() } {
                // SAFETY: `_node_guard` holds `nv_rs_rmapi_lock`; `EventsLock` is not held.
                unsafe { self.service_and_rearm() };
                return;
            }
            tries += 1;
            if tries > LOCK_TRIES {
                self.park(true);
                return;
            }
            ga10x_gsp::sleep_us(75);
        }
    }

    /// The stall bit stays masked and pending: counted, flagged, the first one noted, and each
    /// one noted up to `ns::EVERY_NOTE_CAP` (diagnostic). A park of a bit that was not parked
    /// yet takes the time for `note::KICK`.
    fn park(&self, lock_busy: bool) {
        let (pci, serviced, note_first) = {
            let _lock = EventsLock::acquire();
            if !self.stall_parked.swap(true, Ordering::AcqRel) {
                self.park_since_ns.store(ga10x_gsp::now_ns(), Ordering::Relaxed);
            }
            self.stall_parks.fetch_add(1, Ordering::Relaxed);
            self.flags.fetch_or(
                if lock_busy {
                    flags::STALL_LOCK_BUSY
                } else {
                    flags::STALL_PARKED
                },
                Ordering::Relaxed,
            );
            (
                self.pci(),
                self.stall_serviced.load(Ordering::Relaxed),
                !self.park_noted.swap(true, Ordering::AcqRel),
            )
        };
        if pci.is_null() {
            return;
        }
        if note_first {
            // SAFETY: `pci` is a live PCI adapter handle; notes are emitted outside `EventsLock`.
            unsafe {
                nv_rs_bringup_note(pci, note::FIRST_PARK, ns::pack_first_park(serviced, lock_busy))
            };
        }
        if PARK_NOTES
            .try_update(Ordering::Relaxed, Ordering::Relaxed, ns::note_take)
            .is_ok()
        {
            // SAFETY: `pci` is a live PCI adapter handle; notes are emitted outside `EventsLock`.
            unsafe {
                nv_rs_bringup_note(pci, note::PARK, ns::pack_first_park(serviced, lock_busy));
            };
        }
    }

    /// Counts `delta` new stall races under `EventsLock` and reports whether this call must log
    /// the first race (`None` when nothing new, or when the line was logged before).
    fn record_stall_races_locked(&self, delta: u32) -> bool {
        if delta == 0 {
            return false;
        }
        self.stall_races.fetch_add(u64::from(delta), Ordering::Relaxed);
        !self.race_logged.swap(true, Ordering::AcqRel)
    }

    /// Runs the stall service and re-arms the owned stall bit(s) (`ns::service_and_rearm_after_service`
    /// step by step), with the RM API node lock held (`nv_rs_rmapi_lock`) and outside `EventsLock`.
    /// The service itself and the notes run without the leaf lock; only the register step and the
    /// entry updates are under it. Returns whether the bit was enabled.
    ///
    /// # Safety
    /// Caller holds the RM API node lock (`nv_rs_rmapi_lock`), not `EventsLock`.
    unsafe fn service_and_rearm(&self) -> bool {
        let (pci, gpu, owned_stall, blocked, gen0) = {
            let _lock = EventsLock::acquire();
            let owned_stall = self.owned_stall_mask();
            (
                self.pci(),
                self.gpu.load(Ordering::Acquire),
                owned_stall,
                self.stall_blocked() || owned_stall == 0,
                self.generation.load(Ordering::Acquire),
            )
        };
        if pci.is_null() {
            return false;
        }
        if blocked {
            // SAFETY: Caller holds `nv_rs_rmapi_lock`; `EventsLock` is not held.
            unsafe { crate::rmapi_node::service_gpu_interrupts(gpu) };
            let _lock = EventsLock::acquire();
            if self.pci() != pci || self.generation.load(Ordering::Acquire) != gen0 {
                return false;
            }
            self.stall_serviced.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let mut r = ns::Rearm::default();
        while !r.enabled && r.services < ns::STALL_REARM_ROUNDS {
            // SAFETY: Caller holds `nv_rs_rmapi_lock`; `EventsLock` is not held.
            unsafe { crate::rmapi_node::service_gpu_interrupts(gpu) };
            let (stop, race_log) = {
                let _lock = EventsLock::acquire();
                if self.pci() != pci || self.generation.load(Ordering::Acquire) != gen0 {
                    return false;
                }
                let blocked = self.stall_blocked();
                let prev_races = r.races;
                let mut io = Io(pci);
                ns::service_and_rearm_after_service(&mut io, owned_stall, &mut r);
                self.stall_serviced.fetch_add(1, Ordering::Relaxed);
                let log = self.record_stall_races_locked(r.races.saturating_sub(prev_races));
                let stop = blocked && !r.enabled;
                if stop {
                    // the storm guard or the stop ran meanwhile: their masking wins
                    self.clear_owned(&mut io);
                }
                (stop, log)
            };
            if race_log {
                let info = {
                    let _lock = EventsLock::acquire();
                    (self.pci() == pci && self.generation.load(Ordering::Acquire) == gen0).then(
                        || {
                            (
                                pci,
                                self.stall_races.load(Ordering::Relaxed),
                                self.stall_serviced.load(Ordering::Relaxed),
                                self.irqs.load(Ordering::Relaxed),
                            )
                        },
                    )
                };
                if let Some((pci, races, serviced, irqs)) = info {
                    ga10x_gsp::note(
                        pci,
                        b"gp100 events: stall raced re-enable (GPU, races, services, interrupts)\0",
                        u64::from(gpu),
                        races,
                        serviced,
                        irqs,
                    );
                }
            }
            if stop {
                return false;
            }
        }
        let (enabled, parked) = {
            let _lock = EventsLock::acquire();
            if self.pci() != pci || self.generation.load(Ordering::Acquire) != gen0 {
                return false;
            }
            let blocked = self.stall_blocked();
            if blocked {
                let mut io = Io(pci);
                self.clear_owned(&mut io);
                (false, false)
            } else if r.enabled {
                self.stall_parked.store(false, Ordering::Release);
                (true, false)
            } else {
                (false, true)
            }
        };
        if parked {
            self.park(false);
        }
        enabled
    }

    /// Thread: posts the pending slots; the node lock is only tried (as `ga10x_events.rs` `post`),
    /// and what stays pending goes to the deferred retry ([`retry`]).
    fn post(&self) {
        let mut tries = 0u32;
        loop {
            let (pci, gpu, p, gen0) = {
                let _lock = EventsLock::acquire();
                if self.pci().is_null() || !self.on.load(Ordering::Acquire) {
                    return;
                }
                let p = self.pending.swap(0, Ordering::AcqRel);
                if p == 0 {
                    return;
                }
                (
                    self.pci(),
                    self.gpu.load(Ordering::Acquire),
                    p,
                    self.generation.load(Ordering::Acquire),
                )
            };
            // SAFETY: Called outside `EventsLock` in IRQ thread context.
            let n = unsafe { nv_rs_rmapi_engine_events(gpu, p) };
            if n >= 0 {
                let first_log = {
                    let _lock = EventsLock::acquire();
                    let same = self.pci() == pci
                        && !pci.is_null()
                        && self.generation.load(Ordering::Acquire) == gen0;
                    if same {
                        self.posts.fetch_add(1, Ordering::Relaxed);
                        self.registered.fetch_max(n as u32, Ordering::Relaxed);
                        if !self.first_logged.swap(true, Ordering::AcqRel) {
                            Some(self.irqs.load(Ordering::Relaxed))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };
                if let Some(irqs) = first_log {
                    ga10x_gsp::note(
                        pci,
                        b"gp100 events: first post (GPU, slots, registered, interrupts)\0",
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
                let _lock = EventsLock::acquire();
                self.post_failed_locked(pci, gen0, p, tries)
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

    /// Under `EventsLock`: gives the word of a failed post back, but only to the activation
    /// that took it. A slot stopped, released or started again (PCI token or `generation`
    /// changed) drops the word: an old activation's bits are never combined with or restored
    /// into a new one. Returns `(keep_going, defer_later)`.
    fn post_failed_locked(&self, pci: *mut c_void, gen0: u32, p: u32, tries: u32) -> (bool, bool) {
        if pci.is_null()
            || self.pci() != pci
            || self.generation.load(Ordering::Acquire) != gen0
        {
            return (false, false);
        }
        // Same activation: a paused (masked) owner keeps the word for its next post.
        self.pending.fetch_or(p, Ordering::AcqRel);
        if !self.on.load(Ordering::Acquire) {
            return (false, false);
        }
        if tries > LOCK_TRIES {
            self.flags.fetch_or(flags::POST_DEFERRED, Ordering::Relaxed);
            (false, true)
        } else {
            (true, false)
        }
    }
}

unsafe extern "C" fn gp100_mask(ctx: *mut c_void) -> i32 {
    if ctx.is_null() {
        return ENODEV;
    }
    let _lock = EventsLock::acquire();
    // SAFETY: `ctx` is the `Entry` pointer registered with `nv_rs_irq_prepare`, and `EventsLock`
    // serializes all entry mutations.
    let e = unsafe { &*ctx.cast::<Entry>() };
    e.on.store(false, Ordering::Release);
    e.clear_owned(&mut Io(e.pci()));
    0
}

unsafe extern "C" fn gp100_unmask(ctx: *mut c_void) -> i32 {
    if ctx.is_null() {
        return ENODEV;
    }
    let _lock = EventsLock::acquire();
    // SAFETY: `ctx` is the `Entry` pointer registered with `nv_rs_irq_prepare`, and `EventsLock`
    // serializes all entry mutations.
    let e = unsafe { &*ctx.cast::<Entry>() };
    let pci = e.pci();
    let m = e.nonstall.load(Ordering::Acquire);
    let owned_stall = e.owned_stall_mask();
    if pci.is_null() || e.tripped.load(Ordering::Acquire) || m | owned_stall == 0 {
        return ENODEV;
    }
    e.on.store(true, Ordering::Release);
    let mut io = Io(pci);
    io.wr(ns::MSI_REARM, 0);
    if m != 0 {
        io.wr(ns::PMC_INTR_EN_SET_NONSTALL, m);
    }
    if owned_stall != 0
        && !e.stall_parked.load(Ordering::Acquire)
        && !e.stall_off.load(Ordering::Acquire)
    {
        io.wr(ns::PMC_INTR_EN_SET_STALL, owned_stall);
    }
    0
}

unsafe extern "C" fn gp100_top(ctx: *mut c_void, _vector: u32) -> u32 {
    if ctx.is_null() {
        return NONE;
    }
    let _lock = EventsLock::acquire();
    // SAFETY: `ctx` is the `Entry` pointer registered with `nv_rs_irq_prepare`, and `EventsLock`
    // serializes all entry mutations.
    let e = unsafe { &*ctx.cast::<Entry>() };
    let pci = e.pci();
    if pci.is_null() {
        return NONE;
    }
    let mut io = Io(pci);
    let owned_stall = e.owned_stall_mask();
    let (nonstall, stall) = if e.tripped.load(Ordering::Acquire) {
        (0, 0) // owned sources are off; foreign stall bits stay for their owner
    } else if e.stall_off.load(Ordering::Acquire) {
        (e.nonstall.load(Ordering::Acquire), 0)
    } else {
        (e.nonstall.load(Ordering::Acquire), owned_stall)
    };
    let routing = e.routing();
    let t = ns::top(&mut io, &routing, nonstall, stall);
    if t.foreign != 0 {
        e.foreign.fetch_or(t.foreign, Ordering::Relaxed);
    }
    if !t.claimed {
        // foreign-only: nothing of ours fired. Do not count it in the storm budget, do not
        // re-arm the shared MSI for it and leave its enable for its owner; `NONE` so the
        // caller does not wake the thread. A spurious interrupt (nothing pending at all) is
        // still re-armed like GP102's healthy pass.
        if t.foreign == 0 {
            io.wr(ns::MSI_REARM, 0);
        }
        return NONE;
    }
    e.irqs.fetch_add(1, Ordering::Relaxed);
    let (start, count, trip) = ns::storm_tick(
        e.win_start.load(Ordering::Relaxed),
        e.win_count.load(Ordering::Relaxed),
        ga10x_gsp::now_ns(),
    );
    e.win_start.store(start, Ordering::Relaxed);
    e.win_count.store(count, Ordering::Relaxed);
    if trip && !e.tripped.swap(true, Ordering::AcqRel) {
        e.clear_owned(&mut io);
        e.nonstall.store(0, Ordering::Release);
        e.flags.fetch_or(flags::TRIPPED, Ordering::Relaxed);
    }
    if t.stuck != 0 {
        e.nonstall.fetch_and(!t.stuck, Ordering::AcqRel);
        e.stuck.fetch_or(t.stuck, Ordering::Relaxed);
    }
    if t.slots != 0 {
        e.pending.fetch_or(t.slots, Ordering::AcqRel);
        e.seen.fetch_or(t.slots, Ordering::Relaxed);
    }
    if t.stall {
        e.stall_pending.store(true, Ordering::Release);
    }
    io.wr(ns::MSI_REARM, 0);
    let log_trip = e.tripped.load(Ordering::Acquire) && !e.trip_logged.load(Ordering::Acquire);
    if t.slots != 0 || t.stall || log_trip {
        WAKE_THREAD
    } else {
        HANDLED
    }
}

unsafe extern "C" fn gp100_thread(ctx: *mut c_void, _vector: u32) {
    if ctx.is_null() {
        return;
    }
    // SAFETY: `ctx` is the `Entry` pointer registered with `nv_rs_irq_prepare`; the lock is not
    // held across any of the slow calls below.
    let e = unsafe { &*ctx.cast::<Entry>() };
    let (tripped, do_stall, do_post, trip_info) = {
        let _lock = EventsLock::acquire();
        if e.pci().is_null() {
            return;
        }
        if e.tripped.load(Ordering::Acquire) {
            let log = !e.trip_logged.swap(true, Ordering::AcqRel);
            let info = log.then(|| {
                (
                    e.pci(),
                    e.gpu.load(Ordering::Relaxed),
                    e.irqs.load(Ordering::Relaxed),
                )
            });
            (true, false, false, info)
        } else {
            // a parked bit is retried on any thread run
            let do_stall = e.stall_pending.swap(false, Ordering::AcqRel)
                | e.stall_parked.load(Ordering::Acquire);
            let do_post = e.on.load(Ordering::Acquire);
            (false, do_stall, do_post, None)
        }
    };
    if let Some((pci, gpu, irqs)) = trip_info {
        ga10x_gsp::error(
            pci,
            b"gp100 events: storm guard tripped, all off (GPU, interrupts, limit, window ns)\0",
            u64::from(gpu),
            irqs,
            u64::from(ns::STORM_LIMIT),
            ns::STORM_WINDOW_NS,
        );
    }
    if tripped {
        return;
    }
    if do_stall {
        e.service_stall();
    }
    if do_post {
        e.post();
    }
}

static GP100_OPS: IrqCallbacks = IrqCallbacks {
    mask: gp100_mask,
    unmask: gp100_unmask,
    top: gp100_top,
    thread: gp100_thread,
};

fn find(pci: *mut c_void) -> Option<&'static Entry> {
    GP100
        .0
        .iter()
        .find(|e| e.pci.load(Ordering::Acquire) == pci)
}

fn claim(pci: *mut c_void) -> Option<&'static Entry> {
    for e in GP100.0.iter() {
        if e.pci
            .compare_exchange(
                core::ptr::null_mut(),
                pci,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            return Some(e);
        }
    }
    None
}

/// Clears a slot that is not servicing interrupts: either just claimed by [`start`] before the
/// vector exists, or after [`stop`] closed and synchronized the IRQ. Only atomics are touched,
/// so a concurrent reader holding `&Entry` never aliases a `&mut Entry`. `generation` is kept:
/// [`start`] and [`stop`] bump it so snapshots cannot match across a reused slot.
fn reset(e: &Entry) {
    e.irq.store(core::ptr::null_mut(), Ordering::Release);
    e.gpu.store(0, Ordering::Release);
    e.set_routing(Routing::NONE);
    e.owned_nonstall.store(0, Ordering::Release);
    e.owned_stall.store(0, Ordering::Release);
    e.nonstall.store(0, Ordering::Relaxed);
    e.on.store(false, Ordering::Release);
    e.pending.store(0, Ordering::Relaxed);
    e.stall_pending.store(false, Ordering::Relaxed);
    e.stall_parked.store(false, Ordering::Relaxed);
    e.stall_off.store(false, Ordering::Relaxed);
    e.stall_win_start.store(0, Ordering::Relaxed);
    e.stall_win_count.store(0, Ordering::Relaxed);
    e.tripped.store(false, Ordering::Relaxed);
    e.trip_logged.store(false, Ordering::Relaxed);
    e.first_logged.store(false, Ordering::Relaxed);
    e.win_start.store(0, Ordering::Relaxed);
    e.win_count.store(0, Ordering::Relaxed);
    e.stuck.store(0, Ordering::Relaxed);
    e.foreign.store(0, Ordering::Relaxed);
    e.flags.store(0, Ordering::Relaxed);
    e.seen.store(0, Ordering::Relaxed);
    e.registered.store(0, Ordering::Relaxed);
    e.irqs.store(0, Ordering::Relaxed);
    e.posts.store(0, Ordering::Relaxed);
    e.stall_serviced.store(0, Ordering::Relaxed);
    e.stall_races.store(0, Ordering::Relaxed);
    e.stall_parks.store(0, Ordering::Relaxed);
    e.park_since_ns.store(0, Ordering::Relaxed);
    e.stall_kicks.store(0, Ordering::Relaxed);
    e.race_logged.store(false, Ordering::Relaxed);
    e.park_noted.store(false, Ordering::Relaxed);
    e.kick_logged.store(false, Ordering::Relaxed);
    e.pfifo_saved.store(false, Ordering::Release);
    e.pfifo_pbdmas.store(0, Ordering::Relaxed);
}

fn release(e: &Entry) {
    reset(e);
    e.pci.store(core::ptr::null_mut(), Ordering::Release);
}

/// The effective `NVreg_EnableMSI` policy of this PCI function: module parameter, global
/// `NVreg_RegistryDwords` and the matching per-device entry, as `ColdPciPolicy::resolve` applies
/// it before admitting MSI or MSI-X. The GP100 runtime vector is an MSI and is requested only
/// when the same decision is `1`.
#[inline(never)]
fn effective_msi_config(pci: *mut c_void) -> u32 {
    let (parameter, global, per_device) = crate::irq::module_registry_options();
    let (mut domain, mut bus, mut dev, mut func) = (0u16, 0u8, 0u8, 0u8);
    // SAFETY: `pci` is a live PCI adapter handle; the out-pointers are live locals.
    if !unsafe { nv_rs_pci_bdf(pci, &mut domain, &mut bus, &mut dev, &mut func) } {
        // Without the PCI address the per-device entries cannot be matched: apply the module
        // parameter and the global registry only.
        return msix::startup_msi(
            parameter,
            global,
            &[],
            PciAddress {
                domain: 0,
                bus: 0,
                slot: 0,
                function: 0,
            },
        );
    }
    msix::startup_msi(
        parameter,
        global,
        per_device,
        PciAddress {
            domain: u32::from(domain),
            bus,
            slot: dev,
            function: func,
        },
    )
}

/// Re-enables the PMC bits that [`gp100_mask`] cleared out of the enables [`start`] read before
/// the vector existed: only the intersection with this activation's `owned_*` masks belongs to
/// this attempt, so an already running cold Pascal handler keeps its interrupt-driven service
/// when the vector preparation or arm fails.
#[inline(never)]
fn restore_prior_enables(
    pci: *mut c_void,
    en_stall_before: u32,
    en_nonstall_before: u32,
    owned_stall: u32,
    owned_nonstall: u32,
) {
    let stall = en_stall_before & owned_stall;
    let nonstall = en_nonstall_before & owned_nonstall;
    if stall | nonstall == 0 {
        return;
    }
    let mut io = Io(pci);
    if nonstall != 0 {
        io.wr(ns::PMC_INTR_EN_SET_NONSTALL, nonstall);
    }
    if stall != 0 {
        io.wr(ns::PMC_INTR_EN_SET_STALL, stall);
    }
}

/// After the GP100 runtime's live engine is active: the vector, the handlers and the enables.
/// Any failure leaves the runtime as it was before (the enables the cold owner had are restored,
/// no GP100 interrupts, libcuda's poll fallback).
#[inline(never)]
pub(crate) fn start(pci: *mut c_void) {
    if pci.is_null() {
        return;
    }
    // SAFETY: `nv_rs_gp100_events` reads the read-only `gp100_events` module parameter.
    let want = unsafe { nv_rs_gp100_events() };
    if want & (mode::NONSTALL | mode::GR_STALL) == 0 {
        // SAFETY: `pci` is a live PCI adapter handle.
        unsafe { nv_rs_bringup_note(pci, note::START, 1) };
        return;
    }
    if effective_msi_config(pci) != 1 {
        // The effective `NVreg_EnableMSI`/`NVreg_RegistryDwords` decision excludes MSI for this
        // function: leave the cold Pascal handler's enables and libcuda's poll fallback alone.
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
    if find(pci).is_some() {
        return; // already on
    }
    let mut io = Io(pci);
    let present = ns::pci_present_mask(io.rd(PCI_ID));
    let routing = match Routing::from_ptop(
        |i| Some(io.rd(ns::PTOP_DEVICE_INFO + 4 * i)),
        present,
    ) {
        Ok(routing) => routing,
        Err(ns::PtopError::Bar0Failed) => {
            // SAFETY: `pci` is a live PCI adapter handle.
            unsafe { nv_rs_bringup_note(pci, note::START, errno_note(EIO)) };
            return;
        }
        Err(ns::PtopError::IncompleteChain) => {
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
        routing.stall_mask()
    } else {
        0
    };
    let ce = [0u32, 1, 2].map(|i| io.rd(ns::CE_INTR_ENABLE + ns::CE_STRIDE * i));
    let en0 = io.rd(ns::PMC_INTR_EN_STALL);
    let en_nonstall_before = io.rd(ns::PMC_INTR_EN_NONSTALL);
    let gr_nonstall_en = io.rd(ns::GR_NONSTALL_ENABLE);
    // SAFETY: `pci` is a live PCI adapter handle; notes are emitted outside `EventsLock`.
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
    if owned_nonstall | owned_stall == 0 {
        // SAFETY: `pci` is a live PCI adapter handle.
        unsafe { nv_rs_bringup_note(pci, note::START, 2) };
        return;
    }
    let Some(e) = claim_started(pci, gpu, routing, owned_nonstall, owned_stall) else {
        // SAFETY: `pci` is a live PCI adapter handle.
        unsafe { nv_rs_bringup_note(pci, note::START, 3) };
        return;
    };
    // The vector is prepared before any FIFO/PBDMA source register changes: `nv_rs_irq_prepare`
    // runs `gp100_mask` (which clears the PMC enables in `owned_*`) and allocates the vector.
    // `gp100_mask` also clears bits an already running cold Pascal owner had enabled, so a
    // failed prepare hands those bits back before releasing the slot. `EventsLock` is not held
    // across any of these calls.
    let mut irq = core::ptr::null_mut();
    let ctx = (e as *const Entry).cast_mut().cast::<c_void>();
    // SAFETY: `pci` is a live PCI adapter handle, `GP100_OPS` is `'static`, and `ctx` points to
    // the claimed `'static` `GP100.0` entry. Called outside `EventsLock`.
    let rc = unsafe { nv_rs_irq_prepare(pci, MSI, 1, &GP100_OPS, ctx, &mut irq) };
    if rc != 0 || irq.is_null() {
        let rc = if rc != 0 { rc } else { ENODEV };
        restore_prior_enables(pci, en0, en_nonstall_before, owned_stall, owned_nonstall);
        release_claimed(e);
        // SAFETY: `pci` is a live PCI adapter handle.
        unsafe { nv_rs_bringup_note(pci, note::START, errno_note(rc)) };
        return;
    }
    {
        let _lock = EventsLock::acquire();
        e.irq.store(irq, Ordering::Release);
    }
    // The signed Pascal runtime does not run the RM FIFO StateLoad: enable the PFIFO and PBDMA
    // interrupt sources here so `NV_PFIFO_INTR_0` can raise `NV_PMC_INTR_0_PFIFO` (bit 8). The
    // saved configuration is restored at `stop` or on a failed arm; pending status stays.
    let mut saved = ns::PfifoInterrupts::zeroed();
    let mut pfifo_saved = false;
    if owned_stall & ns::PFIFO_STALL_BIT != 0 {
        let (pfifo_after, pbdma_before) = ns::enable_pfifo_interrupts(&mut io, &mut saved);
        // SAFETY: `pci` is a live PCI adapter handle; notes are emitted outside `EventsLock`.
        unsafe {
            nv_rs_bringup_note(pci, note::PFIFO_INTR_EN_BEFORE, saved.intr_en);
            nv_rs_bringup_note(pci, note::PFIFO_INTR_EN_AFTER, pfifo_after);
            nv_rs_bringup_note(pci, note::PBDMA0_INTR_EN_BEFORE, pbdma_before);
        }
        {
            let _lock = EventsLock::acquire();
            e.store_pfifo_saved(&saved);
        }
        pfifo_saved = true;
    }
    // SAFETY: `irq` was returned by `nv_rs_irq_prepare` and `EventsLock` is not held.
    let rc = unsafe { nv_rs_irq_arm(irq) };
    if rc != 0 {
        {
            let _lock = EventsLock::acquire();
            e.irq.store(core::ptr::null_mut(), Ordering::Release);
            e.clear_owned(&mut io);
            if pfifo_saved {
                e.pfifo_saved.store(false, Ordering::Release);
            }
        }
        // SAFETY: `irq` was returned by `nv_rs_irq_prepare` and `EventsLock` is not held; it is
        // not stored in the entry any more.
        let closed = unsafe { nv_rs_irq_close(irq) };
        if pfifo_saved {
            ns::restore_pfifo_interrupts(&mut io, &saved);
        }
        restore_prior_enables(pci, en0, en_nonstall_before, owned_stall, owned_nonstall);
        // SAFETY: `pci` is a live PCI adapter handle.
        unsafe { nv_rs_bringup_note(pci, note::START, errno_note(rc)) };
        if closed == 0 {
            release_claimed(e);
        }
        return;
    }
    // SAFETY: `pci` is a live PCI adapter handle.
    unsafe { nv_rs_bringup_note(pci, note::START, 0) };
    ga10x_gsp::note(
        pci,
        b"gp100 events: on (GPU, non-stall mask, stall mask, PMC_INTR_EN(0) before)\0",
        u64::from(gpu),
        u64::from(owned_nonstall),
        u64::from(owned_stall),
        u64::from(en0),
    );
}

/// Claims a slot under `EventsLock`, resets it and publishes the new lifecycle (GPU, routing,
/// owned masks, generation) before the vector exists, so no deferred reader pairs a word with
/// another activation.
fn claim_started(
    pci: *mut c_void,
    gpu: u32,
    routing: Routing,
    owned_nonstall: u32,
    owned_stall: u32,
) -> Option<&'static Entry> {
    let _lock = EventsLock::acquire();
    let e = claim(pci)?;
    reset(e);
    e.gpu.store(gpu, Ordering::Release);
    e.set_routing(routing);
    e.owned_nonstall.store(owned_nonstall, Ordering::Release);
    e.owned_stall.store(owned_stall, Ordering::Release);
    e.nonstall.store(owned_nonstall, Ordering::Release);
    // Publish the new lifecycle before the IRQ can set `pending`.
    e.generation.fetch_add(1, Ordering::AcqRel);
    Some(e)
}

/// Releases a slot claimed by [`start`] under `EventsLock`, bumping `generation` first so any
/// deferred word of this failed activation is dropped rather than posted later.
fn release_claimed(e: &Entry) {
    let _lock = EventsLock::acquire();
    e.generation.fetch_add(1, Ordering::AcqRel);
    release(e);
}

/// Before the GP100 runtime is deactivated: everything [`start`] enabled off, the vector freed,
/// the counters noted. Nothing happens for a GPU [`start`] did not arm.
#[inline(never)]
pub(crate) fn stop(pci: *mut c_void) {
    if pci.is_null() {
        return;
    }
    let Some(e) = find(pci) else {
        return;
    };
    let mut io = Io(pci);
    let mut saved = ns::PfifoInterrupts::zeroed();
    let (irq, pfifo_saved) = {
        let _lock = EventsLock::acquire();
        e.on.store(false, Ordering::Release);
        // Invalidate any deferred snapshot taken around the stop/release, before the slot can be
        // claimed and started again.
        e.generation.fetch_add(1, Ordering::AcqRel);
        let irq = e.irq.swap(core::ptr::null_mut(), Ordering::AcqRel);
        e.clear_owned(&mut io);
        let pfifo_saved = e.take_pfifo_saved(&mut saved);
        (irq, pfifo_saved)
    };
    let closed = if irq.is_null() {
        0
    } else {
        // SAFETY: `irq` was taken out of the entry under `EventsLock` and is owned here; the
        // lock is not held, so `nv_rs_irq_close` can run `gp100_mask`.
        unsafe { nv_rs_irq_close(irq) }
    };
    if pfifo_saved {
        ns::restore_pfifo_interrupts(&mut io, &saved);
    }
    let (fl, irqs, posts, seen, registered, stall_serviced, races, parks, kicks, stuck, foreign, en_ns, en_st) = {
        let _lock = EventsLock::acquire();
        let mut fl = e.flags.load(Ordering::Relaxed);
        if e.stall_parked.load(Ordering::Relaxed) {
            fl |= flags::STALL_PARKED;
        }
        (
            fl,
            e.irqs.load(Ordering::Relaxed),
            e.posts.load(Ordering::Relaxed),
            e.seen.load(Ordering::Relaxed),
            e.registered.load(Ordering::Relaxed),
            e.stall_serviced.load(Ordering::Relaxed),
            e.stall_races.load(Ordering::Relaxed),
            e.stall_parks.load(Ordering::Relaxed),
            e.stall_kicks.load(Ordering::Relaxed),
            e.stuck.load(Ordering::Relaxed),
            e.foreign.load(Ordering::Relaxed),
            io.rd(ns::PMC_INTR_EN_NONSTALL),
            io.rd(ns::PMC_INTR_EN_STALL),
        )
    };
    // SAFETY: `pci` is a live PCI adapter handle; notes are emitted outside `EventsLock`.
    unsafe {
        nv_rs_bringup_note(pci, note::IRQS, sat(irqs));
        nv_rs_bringup_note(pci, note::POSTS, sat(posts));
        nv_rs_bringup_note(pci, note::SEEN, ns::pack_seen(seen, registered));
        nv_rs_bringup_note(pci, note::STALL_SERVICED, sat(stall_serviced));
        nv_rs_bringup_note(pci, note::FLAGS, fl);
        nv_rs_bringup_note(pci, note::STALL_RACES, sat(races));
        nv_rs_bringup_note(pci, note::STALL_PARKS, sat(parks));
        nv_rs_bringup_note(pci, note::STALL_KICKS, sat(kicks));
        nv_rs_bringup_note(pci, note::STUCK, stuck);
        nv_rs_bringup_note(pci, note::FOREIGN, foreign);
        nv_rs_bringup_note(pci, note::EN_NONSTALL_AFTER, en_ns);
        nv_rs_bringup_note(pci, note::EN_STALL_AFTER, en_st);
    }
    ga10x_gsp::note(
        pci,
        b"gp100 events: off (close rc, interrupts, posts, GR stall services)\0",
        closed as u64,
        irqs,
        posts,
        stall_serviced,
    );
    if closed == 0 {
        let _lock = EventsLock::acquire();
        release(e);
    }
    // a failed close keeps the entry claimed: the handlers may still point at it
}

/// `MC_SERVICE_INTERRUPTS` (`rmapi_node.rs`), right after its service, with the RM API node lock
/// held: a GP100 stall bit that was left masked (busy lock, round limit) is serviced and enabled
/// again. Without this, a parked bit stayed masked until the module was unloaded, and every later
/// software-method trap on that GPU waited for libcuda's 1 s timeout (report 34). Only the GPU
/// `gid` the request resolved to is touched.
///
/// # Safety
/// Caller holds the RM API node lock (`nv_rs_rmapi_lock`).
pub(crate) unsafe fn kick_parked(gid: u32) {
    for e in GP100.0.iter() {
        let eligible = {
            let _lock = EventsLock::acquire();
            !e.pci().is_null()
                && e.gpu.load(Ordering::Acquire) == gid
                && e.owned_stall_mask() != 0
                && e.stall_parked.load(Ordering::Acquire)
                && e.on.load(Ordering::Acquire)
                && !e.tripped.load(Ordering::Acquire)
                && !e.stall_off.load(Ordering::Acquire)
        };
        if !eligible {
            continue;
        }
        // SAFETY: Caller holds `nv_rs_rmapi_lock`; `EventsLock` is not held.
        if unsafe { e.service_and_rearm() } {
            let (pci, gpu, parks, serviced, irqs, note, ms) = {
                let _lock = EventsLock::acquire();
                e.stall_kicks.fetch_add(1, Ordering::Relaxed);
                let note = KICK_NOTES
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, ns::note_take)
                    .is_ok();
                let ms = ns::parked_ms(e.park_since_ns.load(Ordering::Relaxed), ga10x_gsp::now_ns());
                let log = !e.kick_logged.swap(true, Ordering::AcqRel);
                (
                    e.pci(),
                    e.gpu.load(Ordering::Relaxed),
                    e.stall_parks.load(Ordering::Relaxed),
                    e.stall_serviced.load(Ordering::Relaxed),
                    e.irqs.load(Ordering::Relaxed),
                    note && log,
                    ms,
                )
            };
            if pci.is_null() {
                continue;
            }
            if note {
                // SAFETY: `pci` is a live PCI adapter handle; notes are emitted outside `EventsLock`.
                unsafe { nv_rs_bringup_note(pci, note::KICK, ms) };
            }
            if note {
                ga10x_gsp::note(
                    pci,
                    b"gp100 events: stall bit re-enabled by MC_SERVICE (GPU, parks, services, irqs)\0",
                    u64::from(gpu),
                    parks,
                    serviced,
                    irqs,
                );
            }
        }
    }
}

/// The deferred retry (`ga10x_events::retry`, under the RM API node's lock): slots the IRQ thread
/// could not post are posted now. Pending-word consumption is serialized with every activation
/// change by `EventsLock`; the word is given up only when the same activation is still on after
/// the post, and a stopped/reused slot (`pci` or `generation` changed) never receives it back.
///
/// `post_now` runs unlocked (it is a blocking RM call, so `EventsLock` cannot span it): a `stop`
/// or `retry` racing in that window still receives one event for the GPU captured in the
/// snapshot, never for a slot reused by another GPU. The post is a spurious non-stall RM event
/// for a GPU that is stopping, and the post-swap check only withholds the `posts` increment.
pub(crate) fn retry(post_now: &mut dyn FnMut(u32, u32)) {
    for e in GP100.0.iter() {
        let (pci, gpu, p, gen0) = {
            let _lock = EventsLock::acquire();
            let pci = e.pci();
            if pci.is_null() || !e.on.load(Ordering::Acquire) {
                continue;
            }
            let p = e.pending.swap(0, Ordering::AcqRel);
            if p == 0 {
                continue;
            }
            (
                pci,
                e.gpu.load(Ordering::Acquire),
                p,
                e.generation.load(Ordering::Acquire),
            )
        };
        post_now(gpu, p);
        let _lock = EventsLock::acquire();
        if e.pci() == pci
            && !pci.is_null()
            && e.generation.load(Ordering::Acquire) == gen0
            && e.on.load(Ordering::Acquire)
        {
            e.posts.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Generation-aware snapshot for a GV100 slot in `ga10x_events`: the GPU and the pending word
/// are returned only when the same `generation` is still on; a word taken from a slot whose
/// activation changed (stopped or started again) is dropped, never restored.
pub(crate) fn take_pending_generation(
    gpu: &AtomicU32,
    on: &AtomicBool,
    pending: &AtomicU32,
    generation: &AtomicU32,
) -> Option<(u32, u32)> {
    take_pending_generation_with(gpu, on, pending, generation, || {})
}

/// [`take_pending_generation`] with a hook between the generation load and the `pending` swap,
/// so tests can exercise a concurrent activation change in that window.
pub(crate) fn take_pending_generation_with(
    gpu: &AtomicU32,
    on: &AtomicBool,
    pending: &AtomicU32,
    generation: &AtomicU32,
    between: impl FnOnce(),
) -> Option<(u32, u32)> {
    take_pending_generation_with_hooks(gpu, on, pending, generation, between, || {})
}

/// [`take_pending_generation_with`] plus a hook between the post-swap `on` check and the
/// paused-owner restore, so tests can exercise an owner close or slot reuse in that window.
pub(crate) fn take_pending_generation_with_hooks(
    gpu: &AtomicU32,
    on: &AtomicBool,
    pending: &AtomicU32,
    generation: &AtomicU32,
    between: impl FnOnce(),
    before_restore: impl FnOnce(),
) -> Option<(u32, u32)> {
    take_pending_generation_with_restore_hook(
        gpu,
        on,
        pending,
        generation,
        between,
        before_restore,
        || {},
    )
}

/// [`take_pending_generation_with_hooks`] plus a hook between the paused-owner restore and the
/// resume check inside [`restore_paused_word`], so tests can exercise an unmask that stored `on`
/// and read `pending` as 0 just before the restore landed.
pub(crate) fn take_pending_generation_with_restore_hook(
    gpu: &AtomicU32,
    on: &AtomicBool,
    pending: &AtomicU32,
    generation: &AtomicU32,
    between: impl FnOnce(),
    before_restore: impl FnOnce(),
    after_restore: impl FnOnce(),
) -> Option<(u32, u32)> {
    let gen0 = generation.load(Ordering::Acquire);
    if !on.load(Ordering::Acquire) {
        return None;
    }
    between();
    let p = pending.swap(0, Ordering::AcqRel);
    if p == 0 {
        return None;
    }
    // Once the generation changed, the swapped word may mix old and new activation bits; it
    // cannot be split, so drop it instead of restoring it into the new activation.
    if generation.load(Ordering::Acquire) != gen0 {
        return None;
    }
    if on.load(Ordering::Acquire) {
        return Some((gpu.load(Ordering::Acquire), p));
    }
    before_restore();
    // Re-check after the hook: the production path holds `EventsLock`, so an owner close or
    // slot rebind (`gv100_owner_closed` / `gv100_entry` in `ga10x_events`) cannot run here
    // either; the unlocked helper still drops a word when a hook changed the activation.
    if generation.load(Ordering::Acquire) != gen0 {
        return None;
    }
    if on.load(Ordering::Acquire) {
        return Some((gpu.load(Ordering::Acquire), p));
    }
    // Paused (masked) owner with the same activation: keep the word for its next post.
    restore_paused_word(on, pending, p, after_restore);
    None
}

/// Puts `p` back for a paused (masked) owner and, if the owner resumed meanwhile, schedules the
/// deferred pass for it. The GV100 unmask path (`ga10x_events` `unmask_hw`) stores `on` and
/// reads `pending` without taking `EventsLock`, so it can observe `pending == 0` just before
/// this restore; the SeqCst fence pairs with the fence in that unmask, so either it sees the
/// restored word or the `on` check here sees its store and schedules the pass that posts it.
#[inline(never)]
fn restore_paused_word(on: &AtomicBool, pending: &AtomicU32, p: u32, after_restore: impl FnOnce()) {
    pending.fetch_or(p, Ordering::AcqRel);
    after_restore();
    core::sync::atomic::fence(Ordering::SeqCst);
    if on.load(Ordering::Acquire) {
        // SAFETY: only schedules a work item; `schedule_delayed_work` is callable under the
        // leaf `spin_lock_irqsave` that `EventsLock` holds in the locked caller.
        unsafe { nv_rs_rmapi_engine_events_later() };
    }
}

/// [`take_pending_generation`] under `EventsLock`: the generation/`on` checks, the `pending`
/// swap and the paused-owner restore are one atomic step with respect to `gv100_entry` (slot
/// bind/reuse), `gv100_owner_closed` and the other GV100 event transitions that take the
/// same lock. Also returns the activation generation captured with the word, so a post made
/// after the lock is released is accounted only to the activation it was taken from.
pub(crate) fn take_pending_generation_locked(
    gpu: &AtomicU32,
    on: &AtomicBool,
    pending: &AtomicU32,
    generation: &AtomicU32,
) -> Option<(u32, u32, u32)> {
    let _lock = EventsLock::acquire();
    let gen0 = generation.load(Ordering::Acquire);
    take_pending_generation_with_hooks(gpu, on, pending, generation, || {}, || {})
        .map(|(gpu, p)| (gpu, p, gen0))
}

/// [`take_pending_generation_locked`] with the test hooks of
/// [`take_pending_generation_with_hooks`]; still holds `EventsLock` across the hooks.
pub(crate) fn take_pending_generation_locked_with_hooks(
    gpu: &AtomicU32,
    on: &AtomicBool,
    pending: &AtomicU32,
    generation: &AtomicU32,
    between: impl FnOnce(),
    before_restore: impl FnOnce(),
) -> Option<(u32, u32)> {
    let _lock = EventsLock::acquire();
    take_pending_generation_with_hooks(gpu, on, pending, generation, between, before_restore)
}

#[cfg(test)]
#[path = "gp100_events_tests.rs"]
mod tests;
