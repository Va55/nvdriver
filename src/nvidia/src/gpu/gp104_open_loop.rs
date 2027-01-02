// SPDX-License-Identifier: MIT
//! The core clock of a Tesla P4 (GP104, `10de:1bb3`) in open loop, without a clock request to its PMU.
//!
//! The VBIOS leaves the GPC, XBAR and SYS frequency lock loops at their P8 multipliers (NDIV 36,
//! or 35 on some boards, 455.6 MHz) in the fixed mode of `SW_FREQ_REQ` (bits 3:2 = 3), and on
//! this driver nothing moves them
//! after that: CUDA runs at about 457 MHz, where stock runs about 1075 MHz under load. The registers
//! and the 405/32 MHz step are those of `nafll_clock`.
//!
//! This raises the multipliers and leaves both voltage rails alone: it never writes a voltage. It
//! refuses to start, and once started it puts the words it found back and stops for good, on any
//! state it did not make:
//! - a chip that is not GP104 or a board that is not a Tesla P4;
//! - a request that is not in the fixed mode when it is found, a core clock that is not at NDIV 35
//!   or 36, or an XBAR or SYS clock above it;
//! - a request that does not hold the word this driver last wrote and read back;
//! - a rail PWM word (`0x20340`..`0x2034c`) that differs from the one found at the start, or that
//!   does not read;
//! - a write or readback that fails.
//!
//! The clocks go back to the VBIOS's at [`HOT_C`] or without a temperature, and rise again at
//! [`COOL_C`]. With an idle limit they go back after that many samples without load and rise at
//! the first sample with load.
//!
//! Moving these clocks without the PMU is stock divergence SD-5499.
use super::bar0_poll::is_pri_fault_word;
use super::registers::RegisterIo;
use nv_rs_abi::NvStatus;

/// The multiplier the VBIOS leaves on all three loops of most boards: P8's 911 MHz GPC2CLK,
/// XBAR2CLK and SYS2CLK (`0x2080a0a7`, capture C in `tests/oracles/gp104-p4-clock-tables.txt`
/// [O]), 455.6 MHz at 1x.
pub const BOOT_NDIV: u16 = 36;
/// The other core multiplier a P4 VBIOS may leave (455.6 MHz at 1x is 36; this one is 35). It is
/// accepted at start and is the floor of that card's clock, in place of [`BOOT_NDIV`].
pub const BOOT_NDIV_LOW: u16 = 35;
/// 1113.75 MHz, the highest core clock this driver asks for.
///
/// The P4's VBIOS puts the boost virtual P-state (`0x2080a026` vP-state `0x400`, GPC2CLK 2227000 kHz)
/// at 1113.5 MHz, and stock reports 1113 MHz under load on this card (#897). Stock reaches it with
/// its own voltage. This driver keeps the boot voltage, so the clock it can hold there is found on
/// the hardware with a known-answer check at each step; this is only the ceiling.
pub const MAX_NDIV: u16 = 88;
/// At this temperature of the chip the clocks go back to those of the VBIOS.
pub const HOT_C: i32 = 80;
/// At this one they rise again.
pub const COOL_C: i32 = 70;
/// The voltage rail PWM words (period and duty of VID PWM 0 and 1). Read at the start and at
/// every [`settle`](OpenLoop::settle); never written.
pub const RAIL: [u32; 4] = [0x0002_0340, 0x0002_0344, 0x0002_0348, 0x0002_034c];

const BOOT_0: u32 = 0;
/// Bits 31:20 of `BOOT_0` on GP104.
const GP104: u32 = 0x134;
/// The PCI vendor and device word in the config mirror.
const PCI_ID: u32 = 0x0008_8000;
/// Tesla P4.
const TESLA_P4: u32 = 0x1bb3_10de;
const NDIV: u32 = 0x1ff << 4;
/// `SW_FREQ_REQ` bits 3:2: the fixed (software override) mode.
const FIXED: u32 = 0b11 << 2;
/// How far one move takes the core clock.
const STEP: u16 = 4;
/// Between two moves. A frequency lock loop settles within this time (`gv100_p0_boost`).
const SETTLE_US: u32 = 1000;

/// One of the frequency lock loops.
struct Clock {
    /// `SW_FREQ_REQ` of the loop.
    request: u32,
    /// Its share of the core clock. The P0 maxima of the P-state table are GPC2CLK 3062000,
    /// XBAR2CLK 2986000 and SYS2CLK 2759000 kHz (capture C [O]): 97.5 and 90.1 % of the core.
    percent: u32,
}

/// The core clock (GPC) first, then XBAR and SYS.
const CLOCKS: [Clock; 3] = [
    Clock {
        request: 0x0013_2a58,
        percent: 100,
    },
    Clock {
        request: 0x0013_6458,
        percent: 97,
    },
    Clock {
        request: 0x0013_6e58,
        percent: 90,
    },
];

/// The `SW_FREQ_REQ` registers this module writes, core first.
pub const REQUESTS: [u32; 3] = [CLOCKS[0].request, CLOCKS[1].request, CLOCKS[2].request];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Register(NvStatus),
    /// Not a GP104: `BOOT_0`.
    Chip(u32),
    /// Not a Tesla P4: the PCI identity word.
    Board(u32),
    /// A request that this driver did not find or leave like this: its register and its word.
    Request(u32, u32),
    /// A rail word that changed since the start: its register and its word.
    Rail(u32, u32),
    /// An earlier error stopped the clocks; they stay at the VBIOS's.
    Halted,
}

impl From<NvStatus> for Error {
    fn from(status: NvStatus) -> Self {
        Self::Register(status)
    }
}

/// What the caller sees before one [`settle`](OpenLoop::settle).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    /// The chip temperature, `None` when the sensor gave none.
    pub celsius: Option<i32>,
    /// The card had work since the last sample.
    pub busy: bool,
    /// The core multiplier asked for. At or below the boot multiplier it is the VBIOS's, above
    /// [`MAX_NDIV`] it is [`MAX_NDIV`].
    pub wanted: u16,
    /// Samples without load after which the clocks go back to the VBIOS's. `None`: never.
    pub idle_after: Option<u32>,
}

const fn ndiv(word: u32) -> u16 {
    ((word & NDIV) >> 4) as u16
}

/// A word that is no reading: a PRI fault or a lost bus.
const fn unreadable(word: u32) -> bool {
    is_pri_fault_word(word) || word == u32::MAX
}

/// The clocks of one Tesla P4 that this driver moves.
#[derive(Debug, PartialEq, Eq)]
pub struct OpenLoop {
    /// The requests as the VBIOS left them.
    boot: [u32; 3],
    /// The core multiplier the VBIOS left: the floor of the core clock ([`BOOT_NDIV`] or
    /// [`BOOT_NDIV_LOW`]).
    floor: u16,
    /// The rail words at the start.
    rail: [u32; 4],
    /// The word each request held at its last readback.
    held: [u32; 3],
    /// A write whose readback did not confirm it: the request may hold this word instead.
    attempted: [Option<u32>; 3],
    /// The chip was hot, or without a temperature, and has not been cool since.
    hot: bool,
    /// Samples without load in a row, saturating.
    idle: u32,
    /// An error stopped the clocks; only [`stop`](Self::stop) writes after it.
    halted: bool,
    /// The latest [`restore`](Self::restore) returned no error. A foreign word at a request is an
    /// error even when the request's own word is the VBIOS's.
    clean: bool,
}

/// Whether two request arrays hold the same words. A loop, not `==`: kernel-object code has no
/// array or slice compare (AGENTS §4).
fn same(a: &[u32; 3], b: &[u32; 3]) -> bool {
    let mut index = 0;
    while index < a.len() {
        if a[index] != b[index] {
            return false;
        }
        index += 1;
    }
    true
}

/// What a restore that did not finish needs to finish later: the VBIOS's words, the word each
/// request held at its last readback, and a write whose readback did not confirm it (0: none; a
/// request word always has the fixed-mode bits, so it is never 0). Kept by the caller past the
/// controller, so that a later start restores the clocks before it reads them as boot clocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Retained {
    pub boot: [u32; 3],
    pub held: [u32; 3],
    pub attempted: [u32; 3],
}

impl OpenLoop {
    /// Reads what the VBIOS left and refuses any other state. Writes nothing.
    pub fn find<I: RegisterIo>(io: &mut I) -> Result<Self, Error> {
        let chip = io.read32(BOOT_0)?;
        if unreadable(chip) || chip >> 20 != GP104 {
            return Err(Error::Chip(chip));
        }
        let board = io.read32(PCI_ID)?;
        if board != TESLA_P4 {
            return Err(Error::Board(board));
        }
        let mut boot = [0; 3];
        for (index, (word, &request)) in boot.iter_mut().zip(&REQUESTS).enumerate() {
            *word = io.read32(request)?;
            // A clock that something else moves, or that an earlier driver left elevated. The core
            // is at the P8 multiplier (35 or 36); a follower is not above 36 (P8 has all three at
            // 911 MHz 2x, but only the core clock was measured on this driver).
            let multiplier = ndiv(*word);
            let expected = if index == 0 {
                multiplier == BOOT_NDIV || multiplier == BOOT_NDIV_LOW
            } else {
                (1..=BOOT_NDIV).contains(&multiplier)
            };
            if unreadable(*word) || *word & FIXED != FIXED || !expected {
                return Err(Error::Request(request, *word));
            }
        }
        let mut rail = [0; 4];
        for (word, &register) in rail.iter_mut().zip(&RAIL) {
            *word = io.read32(register)?;
            if unreadable(*word) {
                return Err(Error::Rail(register, *word));
            }
        }
        Ok(Self {
            boot,
            floor: ndiv(boot[0]),
            rail,
            held: boot,
            attempted: [None; 3],
            hot: false,
            // Idle until the first sample with load: a start without work does not raise the clocks.
            idle: u32::MAX,
            halted: false,
            clean: true,
        })
    }

    /// The state a later [`resume`](Self::resume) needs, while [`restored`](Self::restored) is
    /// false.
    pub fn retained(&self) -> Retained {
        Retained {
            boot: self.boot,
            held: self.held,
            attempted: self.attempted.map(|word| word.unwrap_or(0)),
        }
    }

    /// A halted controller that only finishes the restore of `retained`, with its ownership of
    /// words: [`stop`](Self::stop) puts back the VBIOS's words where this driver's are, and leaves
    /// any other word. Reads the chip and the rail, writes nothing.
    pub fn resume<I: RegisterIo>(io: &mut I, retained: Retained) -> Result<Self, Error> {
        let chip = io.read32(BOOT_0)?;
        if unreadable(chip) || chip >> 20 != GP104 {
            return Err(Error::Chip(chip));
        }
        let mut rail = [0; 4];
        for (word, &register) in rail.iter_mut().zip(&RAIL) {
            *word = io.read32(register)?;
        }
        Ok(Self {
            boot: retained.boot,
            floor: ndiv(retained.boot[0]),
            rail,
            held: retained.held,
            attempted: retained.attempted.map(|word| (word != 0).then_some(word)),
            hot: true,
            idle: u32::MAX,
            halted: true,
            clean: false,
        })
    }

    /// The multiplier of the core clock at its last readback.
    pub fn ndiv(&self) -> u16 {
        ndiv(self.held[0])
    }

    /// The rail words found at the start, in the order of [`RAIL`].
    pub fn rail(&self) -> [u32; 4] {
        self.rail
    }

    /// Whether an error has stopped the clocks.
    pub fn halted(&self) -> bool {
        self.halted
    }

    /// Whether every request holds the word the VBIOS left, by its last readback, and the latest
    /// restore completed without error.
    pub fn restored(&self) -> bool {
        self.clean && same(&self.held, &self.boot) && self.attempted.iter().all(Option::is_none)
    }

    /// The request of clock `index` for a core multiplier: never below what the VBIOS left, and
    /// the VBIOS's word itself at the boot multiplier.
    fn word(&self, index: usize, core: u16) -> u32 {
        let boot = self.boot[index];
        if core <= self.floor {
            return boot;
        }
        let share = (u32::from(core) * CLOCKS[index].percent / 100) as u16;
        boot & !NDIV | u32::from(share.max(ndiv(boot))) << 4
    }

    /// The request of clock `index` for a core multiplier on the way down: [`word`](Self::word),
    /// but never a higher multiplier than the request holds, so a descent cannot raise a clock.
    fn lower(&self, index: usize, core: u16) -> u32 {
        let word = self.word(index, core);
        if ndiv(word) > ndiv(self.held[index]) {
            self.held[index]
        } else {
            word
        }
    }

    /// Where the core clock belongs for this sample.
    fn target(&mut self, sample: Sample) -> u16 {
        self.hot |= sample.celsius.is_none_or(|celsius| celsius >= HOT_C);
        if sample.celsius.is_some_and(|celsius| celsius <= COOL_C) {
            self.hot = false;
        }
        self.idle = if sample.busy {
            0
        } else {
            self.idle.saturating_add(1)
        };
        let idle = sample.idle_after.is_some_and(|limit| self.idle >= limit);
        // `hot` stays set from HOT_C until COOL_C, so between the two a hot card stays down and a
        // card that has not been hot may rise.
        if self.hot || idle {
            self.floor
        } else {
            sample.wanted.clamp(self.floor, MAX_NDIV)
        }
    }

    /// Moves the clocks to where they belong for `sample`. Any error puts the VBIOS's words back
    /// where this driver's words are, and stops the clocks for good: the error is returned.
    pub fn settle<I: RegisterIo>(
        &mut self,
        io: &mut I,
        sample: Sample,
        mut delay_us: impl FnMut(u32),
    ) -> Result<(), Error> {
        if self.halted {
            // No clock rises again, but a restore that did not finish is tried at every sample
            // until it reads back.
            if self.restored() {
                return Err(Error::Halted);
            }
            return self.restore(io, &mut delay_us).and(Err(Error::Halted));
        }
        let core = self.target(sample);
        let result = self
            .check_rail(io)
            .and_then(|()| self.go(io, core, &mut delay_us));
        if result.is_err() {
            self.halted = true;
            // An incomplete restore stays pending (`restored()` is false) for the next sample.
            let _ = self.restore(io, &mut delay_us);
        }
        result
    }

    /// Puts the VBIOS's words back. A request that holds a word of somebody else is not written and
    /// is an error; the others are still put back. Nothing raises the clocks after this.
    pub fn stop<I: RegisterIo>(
        &mut self,
        io: &mut I,
        mut delay_us: impl FnMut(u32),
    ) -> Result<(), Error> {
        self.halted = true;
        self.restore(io, &mut delay_us)
    }

    /// Refuses a rail word that is not the one found at the start.
    fn check_rail<I: RegisterIo>(&self, io: &mut I) -> Result<(), Error> {
        for (&register, &word) in RAIL.iter().zip(&self.rail) {
            let found = io.read32(register)?;
            if found != word {
                return Err(Error::Rail(register, found));
            }
        }
        Ok(())
    }

    /// Steps from the core clock now to `core`, [`STEP`] multipliers at a time. Before each step the
    /// requests are read back, so a target is never picked from a multiplier the card no longer holds.
    fn go<I: RegisterIo>(
        &mut self,
        io: &mut I,
        core: u16,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<(), Error> {
        loop {
            // A write that landed with a failed readback is adopted here, before `now` is read, so
            // a descent never raises a clock over a boot word that was already written.
            for index in 0..CLOCKS.len() {
                self.expect(io, index)?;
            }
            let now = self.ndiv();
            if now == core {
                return Ok(());
            }
            let next = if core > now {
                core.min(now + STEP)
            } else {
                core.max(now.saturating_sub(STEP))
            };
            let result = self.step(io, next);
            // Also after an error: some of the clocks may have moved.
            delay_us(SETTLE_US);
            result?;
        }
    }

    /// Reads request `index` and refuses any word but the one it held last. A write whose readback
    /// failed is taken as landed when the request holds its word.
    fn expect<I: RegisterIo>(&mut self, io: &mut I, index: usize) -> Result<(), Error> {
        let request = CLOCKS[index].request;
        let found = io.read32(request)?;
        if found == self.held[index] {
            self.attempted[index] = None;
            return Ok(());
        }
        if self.attempted[index] == Some(found) {
            self.held[index] = found;
            self.attempted[index] = None;
            return Ok(());
        }
        Err(Error::Request(request, found))
    }

    /// Writes `word` to request `index` and reads it back.
    fn write<I: RegisterIo>(&mut self, io: &mut I, index: usize, word: u32) -> Result<(), Error> {
        let request = CLOCKS[index].request;
        self.expect(io, index)?;
        if self.held[index] == word {
            return Ok(());
        }
        // Recorded before the write goes out: if it lands and its readback fails, the request
        // holds this word and the restore must take it for this driver's own.
        self.attempted[index] = Some(word);
        io.write32(request, word)?;
        let kept = io.read32(request)?;
        if kept != word {
            return Err(Error::Request(request, kept));
        }
        self.held[index] = word;
        self.attempted[index] = None;
        Ok(())
    }

    /// One move of all three clocks to core multiplier `core`: the followers rise before the core
    /// clock and fall after it. A follower never rises on the way down.
    fn step<I: RegisterIo>(&mut self, io: &mut I, core: u16) -> Result<(), Error> {
        let up = core > self.ndiv();
        for n in 0..CLOCKS.len() {
            let index = if up { CLOCKS.len() - 1 - n } else { n };
            let word = if up {
                self.word(index, core)
            } else {
                self.lower(index, core)
            };
            self.write(io, index, word)?;
        }
        Ok(())
    }

    /// Puts the VBIOS's words back: first in steps down, and if a step fails, each request that
    /// holds a word of this driver in one write, core clock first. A word of somebody else stays.
    fn restore<I: RegisterIo>(
        &mut self,
        io: &mut I,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<(), Error> {
        let stepped = self.go(io, self.floor, delay_us);
        let mut result = Ok(());
        for index in 0..CLOCKS.len() {
            let request = CLOCKS[index].request;
            let found = match io.read32(request) {
                Ok(found) => found,
                Err(status) => {
                    result = result.and(Err(Error::Register(status)));
                    continue;
                }
            };
            if found == self.boot[index] {
                self.held[index] = found;
                self.attempted[index] = None;
                continue;
            }
            if found != self.held[index] && self.attempted[index] != Some(found) {
                result = result.and(Err(Error::Request(request, found)));
                continue;
            }
            self.held[index] = found;
            let boot = self.boot[index];
            self.attempted[index] = Some(boot);
            let written = io.write32(request, boot);
            delay_us(SETTLE_US);
            let kept = written
                .map_err(Error::Register)
                .and_then(|()| io.read32(request).map_err(Error::Register));
            match kept {
                Ok(kept) if kept == boot => {
                    self.held[index] = boot;
                    self.attempted[index] = None;
                }
                Ok(kept) => result = result.and(Err(Error::Request(request, kept))),
                Err(error) => result = result.and(Err(error)),
            }
        }
        // The stepped descent's error is only reported when the direct restore did not fix it.
        let outcome = result.and(if same(&self.held, &self.boot) {
            Ok(())
        } else {
            stepped
        });
        self.clean = outcome.is_ok();
        outcome
    }
}

#[cfg(test)]
#[path = "gp104_open_loop_tests.rs"]
mod tests;
