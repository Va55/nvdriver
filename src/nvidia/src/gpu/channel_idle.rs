//! Whether a program uses the GPU, from what its channels show (stock divergence SD-243: only idle programs lose memory).
//!
//! `GP_PUT` shows submissions, but not a kernel that still runs: the GPU has fetched its entry by then. The busy bit of
//! the channel status shows that kernel, also while the channel waits for its turn, but not a program that computes on
//! the CPU between two short kernels. Both measured on an RTX 2080 with CUDA.
//!
//! shortcut: work that ends between two samples and adds whole laps of the ring to `GP_PUT` is not seen (measured with
//! equal rounds of copies). If a real program does that at every sample for [`IDLE_NS`], sample more often.

use crate::mmu::gv100_channel::channel_status_flags;

/// What a channel's status register says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    /// The channel runs or has work that waits.
    pub busy: bool,
    /// It is on a PBDMA or an engine.
    pub loaded: bool,
    /// It can get onto the hardware.
    pub enabled: bool,
}

impl Status {
    /// The channel does no work and cannot start any. A hung kernel's channel stays busy for good after GSP-RM took it
    /// off the hardware and disabled it (measured on an RTX 2080 with 580.178.04 and 620.85.02 firmware).
    pub const fn ended(self) -> bool {
        !self.enabled && !(self.busy && self.loaded)
    }
}

/// `NV_PCCSR_CHANNEL` (`0x800004 + 8 * ChID`), up to Turing. Its `STATUS` is idle (0), one of four pending states, or
/// from `ON_PBDMA` (5) on one on the hardware (open-gpu-doc, manuals/turing/tu104/dev_fifo.ref.txt).
pub fn ccsr_status(word: u32) -> Status {
    let flags = channel_status_flags(word);
    Status {
        busy: flags & 2 != 0,
        loaded: word >> 24 & 15 >= 5,
        enabled: flags & 1 != 0,
    }
}

/// `NV_CHRAM_CHANNEL`, its `ENABLE`, `BUSY`, `ON_PBDMA` and `ON_ENG` (hwref/ampere/ga100/dev_runlist.h). `ENG_BUSY`
/// (bit 11) is clear while the channel waits for its turn: measured on GA103 with two CUDA programs, each kept `BUSY` set
/// all the time and `ENG_BUSY` half of it.
pub const fn chram_status(word: u32) -> Status {
    Status {
        busy: word >> 3 & 1 != 0,
        loaded: word >> 6 & 3 != 0,
        enabled: word >> 1 & 1 != 0,
    }
}

/// A program that sent no work for this long, with none unfinished, is idle.
pub const IDLE_NS: u64 = 5_000_000_000;

/// What [`Activity::sample`] saw of one channel. Valid all-zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Activity {
    put: u32,
    active_ns: u64,
    idle: bool,
    in_use: bool,
}

impl Activity {
    /// A channel made at `now_ns`: not idle before [`IDLE_NS`] have passed.
    pub const fn new(now_ns: u64) -> Self {
        Self {
            put: 0,
            active_ns: now_ns,
            idle: false,
            in_use: false,
        }
    }

    /// `put`: the channel's `GP_PUT`; `busy`: the busy bit of its status ([`Status::busy`]). `None`, not
    /// readable, is neither idle nor seen in use: its memory stays where it is.
    pub fn sample(&mut self, now_ns: u64, put: Option<u32>, busy: Option<bool>) {
        if busy == Some(true) {
            self.active_ns = now_ns;
        }
        let (Some(put), Some(_)) = (put, busy) else {
            (self.idle, self.in_use) = (false, false);
            return;
        };
        if put != self.put {
            self.put = put;
            self.active_ns = now_ns;
        }
        self.idle = now_ns.saturating_sub(self.active_ns) >= IDLE_NS;
        self.in_use = !self.idle;
    }

    pub const fn is_idle(&self) -> bool {
        self.idle
    }

    pub const fn is_in_use(&self) -> bool {
        self.in_use
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUSY: Option<bool> = Some(true);
    const QUIET: Option<bool> = Some(false);

    /// Status words recorded on an RTX 2080 and an RTX 3080 Ti Laptop.
    #[test]
    fn a_channel_that_runs_or_waits_is_busy() {
        for (word, busy) in [
            (0x1700_0003, true), // runs
            (0x1a00_0003, true), // waits for the engine
            (0x0000_0003, false),
        ] {
            let status = ccsr_status(word);
            assert_eq!((status.busy, status.enabled), (busy, true), "{word:#x}");
        }
        for (word, busy) in [
            (0x88a, true),  // runs
            (0x64e, true),  // waits for its turn, ENG_BUSY clear
            (0x0c6, false), // done, still loaded
            (0x002, false), // enabled only
        ] {
            let status = chram_status(word);
            assert_eq!((status.busy, status.enabled), (busy, true), "{word:#x}");
        }
    }

    #[test]
    fn a_channel_has_ended_when_it_is_disabled_and_does_not_run() {
        // Recorded on an RTX 2080 after GSP-RM ended a hung kernel: busy, but only pending.
        assert!(ccsr_status(0x1200_0000).ended());
        // Not recorded: the words above without their enable bit, and the last pending and the first loaded state.
        for (word, ended) in [
            (0x0000_0002, true),
            (0x1400_0000, true),
            (0x1500_0000, false),
            (0x1700_0002, false),
        ] {
            assert_eq!(ccsr_status(word).ended(), ended, "{word:#x}");
        }
        for (word, ended) in [(0x0c4, true), (0x108, true), (0x888, false), (0x64c, false)] {
            assert_eq!(chram_status(word).ended(), ended, "{word:#x}");
        }
        assert!(!ccsr_status(0x0000_0003).ended(), "idle but enabled");
        assert!(!chram_status(0x002).ended(), "idle but enabled");
    }

    fn idle_after(steps: &[(u64, Option<u32>, Option<bool>)]) -> bool {
        let mut channel = Activity::new(0);
        for &(at, put, status) in steps {
            channel.sample(at, put, status);
        }
        channel.is_idle()
    }

    #[test]
    fn a_channel_is_idle_only_after_a_quiet_time() {
        assert!(!idle_after(&[(IDLE_NS - 1, Some(0), QUIET)]));
        assert!(idle_after(&[(IDLE_NS, Some(0), QUIET)]));
        // Busy, but its GP_PUT cannot be read: that counts too.
        assert!(!idle_after(&[
            (IDLE_NS - 1, None, BUSY),
            (IDLE_NS, Some(0), QUIET)
        ]));
        // Samples may be far apart: a change counts from when it was seen.
        assert!(!idle_after(&[(9 * IDLE_NS, Some(7), QUIET)]));
        assert!(idle_after(&[
            (IDLE_NS, Some(7), QUIET),
            (2 * IDLE_NS, Some(7), QUIET)
        ]));
    }

    #[test]
    fn a_running_or_waiting_kernel_keeps_the_channel_in_use() {
        // One long kernel: GP_PUT stands still.
        assert!(!idle_after(&[
            (1, Some(7), BUSY),
            (9 * IDLE_NS, Some(7), BUSY)
        ]));
        // The quiet time starts at its end.
        assert!(!idle_after(&[
            (IDLE_NS, Some(7), BUSY),
            (2 * IDLE_NS - 1, Some(7), QUIET)
        ]));
        assert!(idle_after(&[
            (IDLE_NS, Some(7), BUSY),
            (2 * IDLE_NS, Some(7), QUIET)
        ]));
    }

    #[test]
    fn short_kernels_with_pauses_keep_the_channel_in_use() {
        assert!(!idle_after(&[
            (IDLE_NS, Some(1), QUIET),
            (2 * IDLE_NS - 1, Some(2), QUIET),
            (3 * IDLE_NS - 2, Some(2), QUIET)
        ]));
    }

    #[test]
    fn a_channel_is_in_use_only_when_it_was_seen_so() {
        let mut channel = Activity::new(0);
        assert!(!channel.is_in_use(), "not looked at yet");
        for (at, put, status, in_use) in [
            (1, Some(1), QUIET, true),
            (2, Some(2), None, false),
            (3, None, QUIET, false),
            (4, Some(2), QUIET, true),
            (4 + IDLE_NS, Some(2), QUIET, false),
        ] {
            channel.sample(at, put, status);
            assert_eq!(channel.is_in_use(), in_use, "at {at}");
        }
    }

    #[test]
    fn an_unreadable_channel_is_not_idle() {
        assert!(!idle_after(&[
            (IDLE_NS, Some(0), QUIET),
            (IDLE_NS + 1, None, QUIET)
        ]));
        assert!(!idle_after(&[
            (IDLE_NS, Some(0), QUIET),
            (IDLE_NS + 1, Some(0), None)
        ]));
        assert!(idle_after(&[
            (IDLE_NS, Some(0), None),
            (IDLE_NS + 1, Some(0), QUIET)
        ]));
    }
}
