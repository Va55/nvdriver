//! Stops GPU work on a GV100 after a power-balancing or PMU fault.
//!
//! Nothing here talks to the PMU or takes a lock; the caller lowers the clock and sets the
//! runlist fault hold before calling [`stop_runlists`].

use super::{
    bar0_poll::is_pri_fault_word,
    ctxsw_dump::NV_PGRAPH_STATUS,
    hbm_clock::{pause_gv100_runlists, RunlistPause},
    registers::RegisterIo,
};
use crate::fifo::{load::SCHEDULING_DISABLE, preempt::PREEMPT};

/// Result of [`stop_runlists`].
pub struct Stopped {
    pub pause: RunlistPause,
    /// Bitmask of runlists due for preemption in this call.
    pub due: u32,
    /// Bitmask of runlists for which a `NV_PFIFO_PREEMPT` (`0x2638`) write succeeded.
    pub preempted: u32,
}

/// Pauses every runlist of the card (`NV_PFIFO_SCHED_DISABLE` `0x2630`) and preempts what runs
/// on them (`NV_PFIFO_PREEMPT` `0x2638`), one runlist per write, with graphics runlist 0 last.
/// Called on every tick while the fault holds so any runlist re-enabled elsewhere is paused and
/// preempted again. Start each fault with `pending = None` to include already paused runlists.
/// Keep it across ticks to retry refused writes, including across an unreadable device table.
/// stock divergence SD-322.
pub fn stop_runlists(io: &mut impl RegisterIo, pending: &mut Option<u32>) -> Stopped {
    let pause = pause_gv100_runlists(io);
    // Without the card's device table nothing is known to be a runlist: no write.
    let runlists = pause.runlists.unwrap_or(0);
    let due = (pending.unwrap_or(runlists) & runlists) | pause.added.unwrap_or(runlists);
    let mut preempted = 0;
    for runlist in (0..u32::BITS).rev() {
        let bit = 1 << runlist;
        if due & bit != 0 && io.write32(PREEMPT, bit).is_ok() {
            preempted |= bit;
        }
    }
    if pause.runlists.is_some() {
        *pending = Some(due & !preempted);
    }
    Stopped {
        pause,
        due,
        preempted,
    }
}

/// Releases a confirmed fault pause after runtime retirement, keeping other owners' holds.
/// An unconfirmed release refuses startup even if the original mask can be restored.
pub fn release_runlists(io: &mut impl RegisterIo, keep: u32) -> bool {
    let pause = pause_gv100_runlists(io);
    let Some(original) = pause.readback.filter(|_| pause.paused) else {
        return false;
    };
    if original == keep {
        return true;
    }
    if set_sched_mask(io, keep) {
        return true;
    }
    // A refused or unconfirmed release may already have changed the mask.
    let _ = (0..3).any(|_| set_sched_mask(io, original));
    false
}

fn set_sched_mask(io: &mut impl RegisterIo, mask: u32) -> bool {
    io.write32(SCHEDULING_DISABLE, mask).is_ok() && io.read32(SCHEDULING_DISABLE).ok() == Some(mask)
}

/// Result of [`wait_quiet`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Quiet {
    /// Timestamp when `NV_PGRAPH_STATUS` read 0, or `None` if it stayed busy or hit a PRI fault.
    pub at_ns: Option<u64>,
    pub status: u32,
    pub looks: u32,
}

/// Polls `NV_PGRAPH_STATUS` (`0x400700`) until the graphics engine is idle, `now_ns()` reaches
/// `end_ns`, or a PRI/bus fault occurs. Calls `pause` between busy looks.
pub fn wait_quiet<I: RegisterIo>(
    io: &mut I,
    end_ns: u64,
    mut now_ns: impl FnMut() -> u64,
    mut pause: impl FnMut(&mut I),
) -> Quiet {
    let mut looks = 0u32;
    loop {
        let status = io.read32(NV_PGRAPH_STATUS).unwrap_or(u32::MAX);
        let now = now_ns();
        looks = looks.saturating_add(1);
        if status == 0 {
            return Quiet {
                at_ns: Some(now),
                status,
                looks,
            };
        }
        if now >= end_ns || is_pri_fault_word(status) {
            return Quiet {
                at_ns: None,
                status,
                looks,
            };
        }
        pause(io);
    }
}

#[cfg(test)]
#[path = "fault_stop_tests.rs"]
mod tests;
