//! GP102 (Tesla P40 / GTX 1080 Ti) and GP10x engine interrupts for the Pascal runtime: the engines' non-stall interrupts
//! as RM events, and prompt service of the PGRAPH stall interrupt. Pure decision logic over
//! [`Bar0`]; the kernel side (`kernel/gp102_events.rs`) owns the MSI vector, RM event posting,
//! locks, and bring-up notes.
//!
//! Adapted from the repo's GP100/GV100 interrupt path (`ga10x_events::Gv100`, `gv100_irq_service`)
//! and stock 580.178.04 `nv-kernel.o` REA register paths shared across GP10x:
//! - `NV_PMC_INTR(0)` `0x100` stall, `NV_PMC_INTR(1)` `0x104` non-stall; enables read back at
//!   `0x140`/`0x144`, set at `0x160`/`0x164`, cleared at `0x180`/`0x184` (stock 580.178.04
//!   `_nv040696rm` / `_nv040684rm`, matching `legacy_hal::NV_PMC_INTR_EN_SET_0` and
//!   `gv100_irq_service`).
//! - One PMC bit per engine from `NV_PTOP_DEVICE_INFO` `0x22700` via the repo's verified
//!   `mmu::engine_discovery::Chains` decoder (stock 580.178.04 `_nv027812rm` / `_nv028098rm` /
//!   `_nv028142rm`: GR type 0, LCE type `0x13`, `DATA_TYPE` bit 30 == 0 carrying `INST_ID` in
//!   bits 29:26).
//! - GR non-stall status `0x400120` bit 1 (W1C), enabled by `0x400124 = 2` in `gp107_gr.rs`,
//!   alongside PGRAPH stall service (`_nv032696rm` -> `_nv031677rm`, `gv100_irq_service`).
//! - LCE `i` status `0x104410 + 0x80 * i`, bit 1 `NONBLOCKPIPE` (W1C); enable
//!   `0x10440c + 0x80 * i` (matching `ga10x_events::Gv100`).
//! - Pre-Hopper MSI EOI re-arm `NV_XVE` `0x88704 = 0` (`chip_arch.rs`, `gv100_irq_service::XVE_EOI`).

pub const PMC_INTR_STALL: u32 = 0x100;
pub const PMC_INTR_NONSTALL: u32 = 0x104;
pub const PMC_INTR_EN_STALL: u32 = 0x140;
pub const PMC_INTR_EN_NONSTALL: u32 = 0x144;
pub const PMC_INTR_EN_SET_STALL: u32 = 0x160;
pub const PMC_INTR_EN_SET_NONSTALL: u32 = 0x164;
pub const PMC_INTR_EN_CLEAR_STALL: u32 = 0x180;
pub const PMC_INTR_EN_CLEAR_NONSTALL: u32 = 0x184;
pub const MSI_REARM: u32 = 0x8_8704;
pub const PTOP_DEVICE_INFO: u32 = 0x2_2700;
pub const GR_NONSTALL_STATUS: u32 = 0x40_0120;
pub const GR_NONSTALL_ENABLE: u32 = 0x40_0124;
pub const CE_INTR_ENABLE: u32 = 0x10_440c;
pub const CE_INTR_STATUS: u32 = 0x10_4410;
pub const CE_STRIDE: u32 = 0x80;
pub const NONSTALL_BIT: u32 = 2;
pub use crate::gpu::intr_routing::MAX_LCE;
/// GP102 exposes CE0..CE3 (2 shared GRCEs + 2 async CEs, matching `kernel_ce::default_for_arch`).
pub const GP102_CE_PRESENT: u32 = 0x0f;

pub const SLOT_GR0: u32 = 0;
pub const fn slot_of_lce(lce: usize) -> u32 {
    1 + lce as u32
}

pub const STORM_WINDOW_NS: u64 = 100_000_000;
pub const STORM_LIMIT: u32 = 20_000;
pub const STALL_LIMIT: u32 = 500;
/// Bounded back-to-back GR stall re-service passes before parking a stubborn bit.
pub const MAX_STALL_RETRIES: u32 = 4;

/// A GR stall bit that is still pending after a service pass stays masked. The deferred worker
/// then services it again, at most [`MAX_STALL_RETRIES`] times in a row: `Some(count)` is the
/// new count for one more queued pass, `None` leaves the bit parked until the next interrupt.
/// The count restarts when the bit is re-enabled.
pub const fn stall_requeue(requeues: u32) -> Option<u32> {
    if requeues < MAX_STALL_RETRIES {
        Some(requeues + 1)
    } else {
        None
    }
}

pub mod mode {
    pub const NONSTALL: u32 = 1;
    pub const GR_STALL: u32 = 2;
}

/// Bring-up notes `0x4c47_03d0..0x4c47_03df` (separate from GP100's `0x4c47_03e0..0x4c47_03f0`).
pub mod note {
    pub const START: u32 = 0x4c47_03d0;
    pub const NONSTALL_MASK: u32 = 0x4c47_03d1;
    pub const STALL_MASK: u32 = 0x4c47_03d2;
    pub const EN_STALL_BEFORE: u32 = 0x4c47_03d3;
    pub const EN_NONSTALL_BEFORE: u32 = 0x4c47_03d4;
    pub const SOURCE_ENABLES: u32 = 0x4c47_03d5;
    pub const IRQS: u32 = 0x4c47_03d7;
    pub const POSTS: u32 = 0x4c47_03d8;
    pub const SEEN: u32 = 0x4c47_03d9;
    pub const STALL_SERVICED: u32 = 0x4c47_03da;
    pub const FLAGS: u32 = 0x4c47_03db;
    pub const STUCK: u32 = 0x4c47_03dc;
    pub const FOREIGN: u32 = 0x4c47_03dd;
    pub const EN_NONSTALL_AFTER: u32 = 0x4c47_03de;
    pub const EN_STALL_AFTER: u32 = 0x4c47_03df;
}

pub use crate::gpu::intr_routing::{flags, pack_seen, rate_tick, PtopError, Routing};

pub trait Bar0 {
    fn rd(&mut self, offset: u32) -> u32;
    fn wr(&mut self, offset: u32, value: u32);
    fn failed(&self) -> bool {
        false
    }
}

/// Separates GR stall ownership from current service eligibility in [`top`] / [`top_irq`].
///
/// - `owned`: GR stall bit(s) owned by this handler (excluded from `Top::foreign` even while
///   parked or in flight).
/// - `active`: subset of `owned` currently armed for top-half dispatch (must be `0` while parked,
///   in flight, or storm-disabled; build via [`ParkedStallState::stall_masks`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StallMasks {
    pub owned: u32,
    pub active: u32,
}

impl StallMasks {
    /// No GR stall interrupts owned or serviced (any enabled stall bit is treated as foreign).
    pub const NONE: Self = Self {
        owned: 0,
        active: 0,
    };

    /// Owns `mask` and currently accepts it for top-half dispatch.
    pub const fn armed(mask: u32) -> Self {
        Self {
            owned: mask,
            active: mask,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Top {
    pub claimed: bool,
    pub slots: u32,
    pub stuck: u32,
    pub stall: bool,
    pub foreign: u32,
    /// `true` if any BAR0 read/write failed or returned a PRI fault word (`0xbadf*` / `u32::MAX`)
    /// during this top-half pass (including `MSI_REARM`), so callers can distinguish a faulted
    /// pass that skipped `MSI_REARM` from a healthy spurious interrupt.
    pub bar0_failed: bool,
}

impl Top {
    /// Returns `true` when at least one BAR0 clear/mask write has already succeeded and been
    /// recorded in this snapshot (`slots`, `stall`, `foreign`, or `stuck`).
    pub const fn has_committed_work(self) -> bool {
        self.slots != 0 || self.stall || self.foreign != 0 || self.stuck != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IrqResult {
    None,
    Handled,
    WakeThread,
}

const fn bit_pending(mask: u32, bit: u32) -> bool {
    bit < 32 && mask & (1 << bit) != 0
}

fn rd_checked(io: &mut impl Bar0, offset: u32) -> Option<u32> {
    if io.failed() {
        return None;
    }
    let value = io.rd(offset);
    if io.failed() || super::gr_golden::is_pri_error(value) {
        return None;
    }
    Some(value)
}

fn mask_stall_bits(io: &mut impl Bar0, mask: u32, t: &mut Top) -> bool {
    if mask == 0 || io.failed() {
        return false;
    }
    io.wr(PMC_INTR_EN_CLEAR_STALL, mask);
    if io.failed() {
        return false;
    }
    t.claimed = true;
    true
}

fn ack_nonstall_source(
    io: &mut impl Bar0,
    status: u32,
    reg: u32,
    slot: u32,
    intr_bit: u32,
    t: &mut Top,
) {
    if status & NONSTALL_BIT != 0 {
        io.wr(reg, NONSTALL_BIT);
        if !io.failed() {
            t.slots |= 1 << slot;
        }
    } else {
        t.stuck |= 1 << intr_bit;
    }
}

fn top_inner(
    io: &mut impl Bar0,
    routing: &Routing,
    nonstall_mask: u32,
    stall_masks: StallMasks,
) -> (Top, bool) {
    let mut t = Top::default();
    let Some(stall) = rd_checked(io, PMC_INTR_STALL) else {
        return (t, true);
    };
    let Some(en0) = rd_checked(io, PMC_INTR_EN_STALL) else {
        return (t, true);
    };
    let Some(raw) = rd_checked(io, PMC_INTR_NONSTALL) else {
        return (t, true);
    };
    let owned_stall = stall_masks.owned & routing.gr_stall_mask();
    let active_stall = stall_masks.active & owned_stall;
    let p = raw & nonstall_mask & routing.nonstall_mask();
    let gr_pending = bit_pending(p, routing.gr_bit);
    let gr_status = if gr_pending {
        let Some(s) = rd_checked(io, GR_NONSTALL_STATUS) else {
            return (t, true);
        };
        s
    } else {
        0
    };
    let mut ce_status = [0u32; MAX_LCE];
    for (i, &b) in routing.ce_bit.iter().enumerate() {
        if bit_pending(p, b) {
            let Some(s) = rd_checked(io, CE_INTR_STATUS + CE_STRIDE * i as u32) else {
                return (t, true);
            };
            ce_status[i] = s;
        }
    }
    if active_stall != 0 && stall & active_stall != 0 && mask_stall_bits(io, active_stall, &mut t) {
        t.stall = true;
    }
    let foreign = stall & en0 & !owned_stall;
    if mask_stall_bits(io, foreign, &mut t) {
        t.foreign = foreign;
    }
    if p == 0 || io.failed() {
        return (t, io.failed());
    }
    t.claimed = true;
    if gr_pending {
        ack_nonstall_source(
            io,
            gr_status,
            GR_NONSTALL_STATUS,
            SLOT_GR0,
            routing.gr_bit,
            &mut t,
        );
    }
    for (i, &b) in routing.ce_bit.iter().enumerate() {
        if !bit_pending(p, b) || io.failed() {
            continue;
        }
        let r = CE_INTR_STATUS + CE_STRIDE * i as u32;
        ack_nonstall_source(io, ce_status[i], r, slot_of_lce(i), b, &mut t);
    }
    let cleared = routing.bits_for_slots(t.slots);
    let stuck = t.stuck & !cleared;
    t.stuck = 0;
    if stuck != 0 && !io.failed() {
        io.wr(PMC_INTR_EN_CLEAR_NONSTALL, stuck);
        if !io.failed() {
            t.stuck = stuck;
        }
    }
    (t, io.failed())
}

/// Low-level hard-IRQ top-half decoder without MSI re-arming: reads both PMC trees, clears
/// non-stall sources in `nonstall_mask`, masks stuck non-stall bits, masks our GR stall bit for
/// the thread, and masks foreign enabled stall bits.
///
/// Callers owning GR stall service should build `stall_masks` with
/// [`ParkedStallState::stall_masks`] (passing `StallMasks::NONE` when GR stall service is not
/// owned so any enabled GR stall bit is masked as foreign) because `NV_PMC_INTR_EN_0` readback is
/// not relied on for the active GR bit on GP10x.
///
/// MSI callers must use [`top_irq`] instead of calling `top` followed by an unconditional
/// `MSI_REARM` write, because [`top_irq`] suppresses `MSI_REARM` on checked-read/PRI errors and
/// BAR0 transport failures. On partial BAR0 failure after at least one clear/mask write has
/// already succeeded (`Top::has_committed_work`), the committed acknowledgements/masks are
/// preserved so callers do not drop hardware state transitions.
pub fn top(
    io: &mut impl Bar0,
    routing: &Routing,
    nonstall_mask: u32,
    stall_masks: StallMasks,
) -> Top {
    let (mut t, failed) = top_inner(io, routing, nonstall_mask, stall_masks);
    if failed && !t.has_committed_work() {
        Top {
            bar0_failed: true,
            ..Top::default()
        }
    } else {
        t.bar0_failed = failed;
        t
    }
}

/// Full top-half decision for `gp102_top`: services pending sources, re-arms MSI
/// (`MSI_REARM = 0`) only when BAR0 access succeeded without PRI/bus-loss errors, and returns
/// the decoded [`Top`] together with the IRQ outcome. Any failed or PRI-error read before
/// acknowledging hardware events returns `IrqResult::None` with `bar0_failed == true` without
/// writing `MSI_REARM` (distinguishing a faulted pass from a healthy spurious interrupt where
/// `bar0_failed == false` and `MSI_REARM` ran); if a later write (including `MSI_REARM`) fails
/// after hardware W1C already cleared GR/CE sources or masked a GR/foreign/stuck bit, those
/// committed events are preserved alongside `bar0_failed == true` (`IrqResult::WakeThread` for
/// `slots`/`stall`, `IrqResult::Handled` for `foreign`/`stuck`).
pub fn top_irq(
    io: &mut impl Bar0,
    routing: &Routing,
    nonstall_mask: u32,
    stall_masks: StallMasks,
    log_trip: bool,
) -> (Top, IrqResult) {
    let (mut t, mut failed) = top_inner(io, routing, nonstall_mask, stall_masks);
    if !failed {
        io.wr(MSI_REARM, 0);
        failed = io.failed();
    }
    t.bar0_failed = failed;
    if t.slots != 0 || t.stall || (!failed && log_trip) {
        (t, IrqResult::WakeThread)
    } else if t.has_committed_work() || (!failed && t.claimed) {
        (t, IrqResult::Handled)
    } else {
        (
            Top {
                bar0_failed: failed,
                ..Top::default()
            },
            IrqResult::None,
        )
    }
}

/// One interrupt counted against the storm window ([`STORM_LIMIT`] per [`STORM_WINDOW_NS`]).
pub fn storm_tick(start: u64, count: u32, now: u64) -> (u64, u32, bool) {
    rate_tick(start, count, now, STORM_WINDOW_NS, STORM_LIMIT)
}

pub fn stall_tick(start: u64, count: u32, now: u64) -> (u64, u32, bool) {
    rate_tick(start, count, now, STORM_WINDOW_NS, STALL_LIMIT)
}

/// Packs GR `0x400124` and CE0..3 `0x10440c`, 6 bits each (5:0 GR, 11:6 CE0, 17:12 CE1, 23:18 CE2, 29:24 CE3).
pub fn pack_source_enables(gr: u32, ce: [u32; 4]) -> u32 {
    (gr & 0x3f)
        | (ce[0] & 0x3f) << 6
        | (ce[1] & 0x3f) << 12
        | (ce[2] & 0x3f) << 18
        | (ce[3] & 0x3f) << 24
}

/// Clears the PMC enable bits owned by this driver.
pub fn clear_owned(io: &mut impl Bar0, nonstall: u32, stall: u32) {
    if nonstall != 0 && !io.failed() {
        io.wr(PMC_INTR_EN_CLEAR_NONSTALL, nonstall);
    }
    if stall != 0 && !io.failed() {
        io.wr(PMC_INTR_EN_CLEAR_STALL, stall);
    }
}

/// Live interrupt-vector state checked before enabling the parked GR stall bit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RearmState {
    pub on: bool,
    pub tripped: bool,
    pub lost: bool,
}

impl RearmState {
    /// Returns `true` when the interrupt vector is active and permitted to enable GR stall.
    pub const fn can_enable(self) -> bool {
        self.on && !self.tripped && !self.lost
    }
}

/// Outcome of a serialized [`rearm_stall`] attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RearmOutcome {
    /// Not eligible to unpark (inactive, tripped, lost, or zero mask). No BAR0 I/O occurred.
    Skipped,
    /// `PMC_INTR_STALL` is still pending, read a PRI fault, or `PMC_INTR_EN_SET_STALL` failed on
    /// BAR0; hardware was not enabled and `parked` stays unchanged.
    StillPending,
    /// `PMC_INTR_STALL` was clear and `PMC_INTR_EN_SET_STALL` succeeded; `parked` was cleared.
    Rearmed,
}

/// Re-enables a parked GR stall bit only once its PMC stall bit is clear.
///
/// The caller must serialize this against `top_irq`, worker completion, and `stop` (for example
/// under an `irqsave` spinlock in the kernel adapter) so no concurrent state transition can
/// interleave between the `PMC_INTR_STALL` read, `PMC_INTR_EN_SET_STALL` write, and `parked`
/// update. `*parked` is cleared to `false` only after `PMC_INTR_EN_SET_STALL` succeeds.
pub fn rearm_stall(
    io: &mut impl Bar0,
    owned_stall: u32,
    state: RearmState,
    parked: &mut bool,
) -> RearmOutcome {
    if owned_stall == 0 || !*parked || !state.can_enable() {
        return RearmOutcome::Skipped;
    }
    let Some(pending) = rd_checked(io, PMC_INTR_STALL) else {
        return RearmOutcome::StillPending;
    };
    if pending & owned_stall != 0 {
        return RearmOutcome::StillPending;
    }
    io.wr(PMC_INTR_EN_SET_STALL, owned_stall);
    if io.failed() {
        return RearmOutcome::StillPending;
    }
    *parked = false;
    RearmOutcome::Rearmed
}

/// Minimum interval between parked GR stall rechecks (`100 ms`, matching `STORM_WINDOW_NS`).
pub const STALL_RECHECK_INTERVAL_NS: u64 = STORM_WINDOW_NS;

/// Live parked-stall state passed to [`recheck_parked_stall`] under the caller's interrupt-state
/// lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParkedStallState {
    pub rearm: RearmState,
    pub parked: bool,
    pub deferred: bool,
    pub pending: bool,
    pub stall_off: bool,
}

impl ParkedStallState {
    const fn stall_service_ready(self) -> bool {
        !self.deferred && !self.pending && !self.stall_off && self.rearm.can_enable()
    }

    /// Returns `true` when the parked GR stall source is eligible to attempt re-arming.
    pub const fn can_rearm(self) -> bool {
        self.parked && self.stall_service_ready()
    }

    /// Builds the [`StallMasks`] for [`top`] / [`top_irq`]: always keeps `owned_stall` in
    /// `owned` (so parked or in-flight owned GR bits are never misclassified as foreign), and
    /// sets `active` to `owned_stall` only when GR stall is currently armed in software.
    pub const fn stall_masks(self, owned_stall: u32) -> StallMasks {
        StallMasks {
            owned: owned_stall,
            active: if !self.parked && self.stall_service_ready() {
                owned_stall
            } else {
                0
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParkedRecheck {
    /// Not eligible (not parked, active/deferred service in flight, stopped, lost, storm-tripped,
    /// GR stall disabled, or zero mask).
    Skipped,
    /// Parked, but within [`STALL_RECHECK_INTERVAL_NS`] of the previous recheck.
    RateLimited,
    /// Checked `PMC_INTR_STALL` and the bit is still pending (or BAR0 read / enable write failed);
    /// stays parked.
    StillPending,
    /// Checked `PMC_INTR_STALL`, found the bit clear, re-enabled it, and cleared `state.parked`.
    Rearmed,
}

/// Returns `true` when enough monotonic time has elapsed since `last_ns` to re-check a parked GR
/// stall source (or when no check has run yet, or if `now_ns` moved backwards).
pub const fn stall_recheck_due(last_ns: Option<u64>, now_ns: u64, interval_ns: u64) -> bool {
    match last_ns {
        None => true,
        Some(prev) => match now_ns.checked_sub(prev) {
            Some(elapsed) => elapsed >= interval_ns,
            None => true,
        },
    }
}

/// Rate-limited recheck of a parked GR stall source.
///
/// The caller must hold the interrupt-state lock (serializing against `top_irq`, worker
/// completion, and `stop`). When eligible and [`STALL_RECHECK_INTERVAL_NS`] has elapsed:
/// - records `now_ns` in `*last_check_ns` before touching BAR0 so a pending stall or faulted bus
///   (PRI/transport error) is rate-limited to one attempt per [`STALL_RECHECK_INTERVAL_NS`] rather
///   than spinning on BAR0;
/// - delegates the `PMC_INTR_STALL` check, `PMC_INTR_EN_SET_STALL` write, and `state.parked`
///   update to [`rearm_stall`].
pub fn recheck_parked_stall(
    io: &mut impl Bar0,
    owned_stall: u32,
    last_check_ns: &mut Option<u64>,
    now_ns: u64,
    state: &mut ParkedStallState,
) -> ParkedRecheck {
    if owned_stall == 0 || !state.can_rearm() {
        return ParkedRecheck::Skipped;
    }
    if !stall_recheck_due(*last_check_ns, now_ns, STALL_RECHECK_INTERVAL_NS) {
        return ParkedRecheck::RateLimited;
    }
    *last_check_ns = Some(now_ns);
    match rearm_stall(io, owned_stall, state.rearm, &mut state.parked) {
        RearmOutcome::Skipped => ParkedRecheck::Skipped,
        RearmOutcome::StillPending => ParkedRecheck::StillPending,
        RearmOutcome::Rearmed => ParkedRecheck::Rearmed,
    }
}

#[cfg(test)]
#[path = "gp102_nonstall_tests.rs"]
mod tests;
