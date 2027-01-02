// SPDX-License-Identifier: LicenseRef-MITNC-1.1
//! Read-only Tesla P4 (GP104 GDDR5) memory-clock check for `gp104_mclk_p0=1`.
//!
//! Stock 580.196.11 runs the P4 GDDR5 at 405 MHz in P8 and 2999.7 MHz (3003 MHz
//! nominal) in P0 under load; nvidia_rs keeps the clock the card was left at
//! (1251 MHz in nvdriver #897). This module wires the master libraries
//! [`super::gp104_mclk`] (VBIOS Memory Clock Table 1.1, P8/P0 PLL targets, live-route
//! classification), [`super::gp104_mclk_latch`] (4-FBP FBPA `0x50` rank encoding)
//! and [`super::gm107_clock`] (live PLL decode) into one snapshot and verdict.
//!
//! No register is written. The verdict says which precondition of a P8/boot -> P0
//! switch holds and which does not. It ends in [`Refusal::NoTracedScript`] when
//! every precondition holds: the switch itself is a PMU sequencer (`RM_PMU_UNIT_SEQ`)
//! script that runs with the frame buffer stopped (`FB_STOP`), and every GDDR5 board
//! that switches today (P106-090 #2191, Tesla P40 #3840, GTX 1070 Ti #1483) got its
//! script from a stock mmiotrace of that board. No Tesla P4 trace exists yet, and
//! the board-specific words of those scripts (FBVDDQ GPIO `0xd638`, FBPA `0x200`,
//! pad and training words) are not in the VBIOS tables this driver decodes, so none
//! is guessed (stock divergence SD-5489).
//!
//! The teardown half compares a second snapshot with the first, so a run can show
//! that nothing changed the memory clock while nvidia_rs held the card.

use super::bar0_poll::is_pri_fault_word;
use super::gm107_clock::{self, MemoryClockState};
use super::gp104_mclk::{
    classify_tesla_p4_mclk_state, fbpa_050_reg, fbpa_training_status_reg, Gp104ClockTable,
    Gp104MclkOperatingPoint, FBP_COUNT, MCLK_P0_NOMINAL_KHZ, PCI_ID_TESLA_P4,
};
use super::gp104_mclk_latch::{FBPA_RANK_FIELD_MASK, FBPA_RANK_P0_VALUE, FBPA_RANK_SAFE_VALUE};
use super::gp106_mclk::LATCH_SUBSTATE_88A20;
use super::registers::RegisterIo;
use nv_rs_abi::NvStatus;

/// BAR0 mirror of PCI config word 0 (`device << 16 | vendor`).
pub const PCI_ID_MIRROR: u32 = 0x0008_8000;
/// PLL lock word that the GP10x SEQ scripts poll (bit 1 DRAMPLL, bit 17 REFMPLL;
/// [`super::gp10x_mclk_p0::PLL_STATUS_DRAMPLL_LOCK`]).
pub const PLL_LOCK_STATUS: u32 = 0x0013_7390;
/// Memory clock mux word that [`super::gp10x_mclk_p0::live_mclk_khz`] reads with the route.
pub const MEMORY_MUX: u32 = 0x0013_73f0;
/// Training status bits per FBP that the GP104 GDDR5 scripts poll clear (`0x0f`, #1483).
pub const TRAINING_BUSY_MASK: u32 = 0x0000_000f;
/// Stock P0 target in MHz, the VBIOS Memory Clock Table row the switch would use.
pub const P0_TARGET_MHZ: u16 = (MCLK_P0_NOMINAL_KHZ / 1000) as u16;

/// Registers of the memory clock route, in snapshot order. The first nine are the
/// ones [`gm107_clock::live_mclk_state`] reads; `0x132034` (reference PLL SDM) and
/// the mux/lock words complete the PLL state a switch programs.
pub const CLOCK_REGS: [u32; 12] = [
    0x0010_1000,
    0x0013_73f4,
    0x0013_7320,
    0x0013_2020,
    0x0013_2024,
    0x0013_202c,
    0x0013_2030,
    0x0013_2000,
    0x0013_2004,
    0x0013_2034,
    MEMORY_MUX,
    PLL_LOCK_STATUS,
];

/// One read-only sample of the P4 memory clock, FBPA training and rank state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub pci_id: u32,
    pub clock: [u32; CLOCK_REGS.len()],
    pub training: [u32; FBP_COUNT],
    pub fbpa_050: [u32; FBP_COUNT],
    pub substate_ctrl: u32,
}

impl Snapshot {
    /// Reads every word once. A failed read fails the whole snapshot; PRI-fault words
    /// are kept as read and refused later by [`preflight`].
    pub fn read<R: RegisterIo>(io: &mut R) -> Result<Self, NvStatus> {
        let mut snap = Self {
            pci_id: io.read32(PCI_ID_MIRROR)?,
            clock: [0; CLOCK_REGS.len()],
            training: [0; FBP_COUNT],
            fbpa_050: [0; FBP_COUNT],
            substate_ctrl: 0,
        };
        for (slot, &reg) in snap.clock.iter_mut().zip(CLOCK_REGS.iter()) {
            *slot = io.read32(reg)?;
        }
        for fbp in 0..FBP_COUNT {
            // `fbp < FBP_COUNT`, so both helpers return `Some`.
            let (st, rank) = match (fbpa_training_status_reg(fbp), fbpa_050_reg(fbp)) {
                (Some(st), Some(rank)) => (st, rank),
                _ => return Err(NvStatus::INVALID_ARGUMENT),
            };
            snap.training[fbp] = io.read32(st)?;
            snap.fbpa_050[fbp] = io.read32(rank)?;
        }
        snap.substate_ctrl = io.read32(LATCH_SUBSTATE_88A20)?;
        Ok(snap)
    }

    fn clock_reg(&self, reg: u32) -> Option<u32> {
        CLOCK_REGS
            .iter()
            .position(|&r| r == reg)
            .map(|i| self.clock[i])
    }

    /// The live decode of the captured words ([`gm107_clock::live_mclk_state`]). The
    /// decoder does not read the mux and PLL lock words, so a PRI-fault or bus-loss value
    /// in either one refuses the sample here.
    pub fn clock_state(&self) -> Option<MemoryClockState> {
        if [MEMORY_MUX, PLL_LOCK_STATUS]
            .iter()
            .any(|&reg| self.clock_reg(reg).is_none_or(is_pri_fault_word))
        {
            return None;
        }
        gm107_clock::live_mclk_state(|reg| self.clock_reg(reg))
    }

    /// Bit `n` set: FBP `n` reports training complete (readable, no busy bit).
    pub fn training_clean_mask(&self) -> u8 {
        self.training
            .iter()
            .enumerate()
            .filter(|&(_, &st)| !is_pri_fault_word(st) && st & TRAINING_BUSY_MASK == 0)
            .fold(0u8, |m, (fbp, _)| m | (1 << fbp))
    }

    /// The FBPA `0x50` rank field `[12:8]` shared by all four FBPs.
    pub fn rank(&self) -> RankState {
        if self.fbpa_050.iter().any(|&w| is_pri_fault_word(w)) {
            return RankState::Unreadable;
        }
        let first = self.fbpa_050[0] & FBPA_RANK_FIELD_MASK;
        if self.fbpa_050[1..]
            .iter()
            .any(|&w| w & FBPA_RANK_FIELD_MASK != first)
        {
            return RankState::Mixed;
        }
        match first {
            FBPA_RANK_SAFE_VALUE => RankState::Safe,
            FBPA_RANK_P0_VALUE => RankState::P0,
            _ => RankState::Other,
        }
    }

    /// The first word that differs from `before`, as an index into
    /// `[pci_id, CLOCK_REGS.., training.., fbpa_050.., substate_ctrl]`.
    pub fn first_difference(&self, before: &Self) -> Option<usize> {
        let words = |s: &Self| {
            let mut w = [0u32; WORDS];
            w[0] = s.pci_id;
            let mut at = 1;
            for &v in s
                .clock
                .iter()
                .chain(s.training.iter())
                .chain(s.fbpa_050.iter())
            {
                w[at] = v;
                at += 1;
            }
            w[at] = s.substate_ctrl;
            w
        };
        let (a, b) = (words(before), words(self));
        (0..WORDS).find(|&i| a[i] != b[i])
    }
}

/// Words in a [`Snapshot`], the index space of [`Snapshot::first_difference`].
pub const WORDS: usize = 1 + CLOCK_REGS.len() + 2 * FBP_COUNT + 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RankState {
    /// `0x0400`: safe/P8 (`_nv045532rm`).
    Safe,
    /// `0x1000`: P0.
    P0,
    Mixed,
    Other,
    Unreadable,
}

impl RankState {
    const fn code(self) -> u32 {
        match self {
            Self::Safe => 0,
            Self::P0 => 1,
            Self::Mixed => 2,
            Self::Other => 3,
            Self::Unreadable => 4,
        }
    }
}

/// Why the memory stays where it is, in check order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    NotTeslaP4,
    /// No decodable route: unlocked PLL, unknown source, or a PRI-fault word.
    ClockUndecodable,
    TrainingNotClean,
    RankUnexpected,
    /// The rank field does not belong to the decoded operating point.
    RankMismatch,
    /// `0x88a20[0]` is set: a substate handshake is in flight.
    SubstateBusy,
    ClockTable(NvStatus),
    /// No VBIOS Memory Clock Table row with a delay script covers 3003 MHz.
    NoP0Range,
    /// Every precondition holds; no Tesla P4 SEQ script is available (SD-5489).
    NoTracedScript,
}

impl Refusal {
    const fn code(self) -> u32 {
        match self {
            Self::NotTeslaP4 => 1,
            Self::ClockUndecodable => 2,
            Self::TrainingNotClean => 3,
            Self::RankUnexpected => 4,
            Self::RankMismatch => 5,
            Self::SubstateBusy => 6,
            Self::ClockTable(_) => 7,
            Self::NoP0Range => 8,
            Self::NoTracedScript => 9,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Preflight {
    pub point: Option<Gp104MclkOperatingPoint>,
    pub mclk_khz: u32,
    pub training_clean: u8,
    pub rank: RankState,
    /// `(min_mhz, max_mhz)` of the VBIOS row that covers 3003 MHz.
    pub p0_range: Option<(u16, u16)>,
    /// `None`: the card already runs stock P0, nothing to switch.
    pub refusal: Option<Refusal>,
}

impl Preflight {
    /// Packs the verdict for one `bringup note` word:
    /// `[31:28]` refusal code (0 none), `[27:25]` point (0 none, 1 P8, 2 P0, 3 other),
    /// `[24:22]` rank state, `[21:18]` training-clean mask, `[17:16]` 0, `[15:0]` MHz.
    pub const fn note_word(&self) -> u32 {
        let refusal = match self.refusal {
            Some(r) => r.code(),
            None => 0,
        };
        let point = match self.point {
            None => 0,
            Some(Gp104MclkOperatingPoint::IdleP8) => 1,
            Some(Gp104MclkOperatingPoint::LoadP0) => 2,
            Some(Gp104MclkOperatingPoint::Intermediate) => 3,
        };
        let mhz = self.mclk_khz / 1000;
        (refusal << 28)
            | (point << 25)
            | (self.rank.code() << 22)
            | ((self.training_clean as u32 & 0xf) << 18)
            | if mhz > 0xffff { 0xffff } else { mhz }
    }
}

const FULL_TRAINING: u8 = (1 << FBP_COUNT) - 1;

/// Decides whether a switch to stock P0 could start from `snap`. `table` is the
/// parsed VBIOS Memory Clock Table, or the status its parse failed with.
pub fn preflight(snap: &Snapshot, table: Result<&Gp104ClockTable, NvStatus>) -> Preflight {
    let state = snap.clock_state();
    let mut out = Preflight {
        point: state.as_ref().map(classify_tesla_p4_mclk_state),
        mclk_khz: state.map_or(0, |s| s.mclk_khz),
        training_clean: snap.training_clean_mask(),
        rank: snap.rank(),
        p0_range: None,
        refusal: None,
    };
    if let Ok(t) = table {
        out.p0_range = t
            .range_for_mhz(P0_TARGET_MHZ)
            .map(|r| (r.min_mhz, r.max_mhz));
    }
    out.refusal = refusal(snap, &out, table);
    out
}

fn refusal(
    snap: &Snapshot,
    p: &Preflight,
    table: Result<&Gp104ClockTable, NvStatus>,
) -> Option<Refusal> {
    if snap.pci_id != PCI_ID_TESLA_P4 {
        return Some(Refusal::NotTeslaP4);
    }
    let point = match p.point {
        Some(point) => point,
        None => return Some(Refusal::ClockUndecodable),
    };
    if p.training_clean != FULL_TRAINING {
        return Some(Refusal::TrainingNotClean);
    }
    match (point, p.rank) {
        (_, RankState::Mixed | RankState::Other | RankState::Unreadable) => {
            return Some(Refusal::RankUnexpected)
        }
        (Gp104MclkOperatingPoint::LoadP0, RankState::P0) => return None,
        (Gp104MclkOperatingPoint::LoadP0, _) | (Gp104MclkOperatingPoint::IdleP8, RankState::P0) => {
            return Some(Refusal::RankMismatch)
        }
        _ => {}
    }
    if is_pri_fault_word(snap.substate_ctrl) || snap.substate_ctrl & 1 != 0 {
        return Some(Refusal::SubstateBusy);
    }
    let table = match table {
        Ok(t) => t,
        Err(status) => return Some(Refusal::ClockTable(status)),
    };
    match table.range_for_mhz(P0_TARGET_MHZ) {
        Some(r) if r.delay_priv_index.is_some() => Some(Refusal::NoTracedScript),
        _ => Some(Refusal::NoP0Range),
    }
}

/// `gp104_mclk_p0` module parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Off,
    /// Read-only snapshot and verdict at start and teardown.
    Check,
}

impl Mode {
    /// `0` off, `1` check. Any other value is off, and `Err` carries it for a note.
    pub const fn from_param(value: u32) -> Result<Self, u32> {
        match value {
            0 => Ok(Self::Off),
            1 => Ok(Self::Check),
            other => Err(other),
        }
    }
}

/// Teardown note word: `0` unchanged, `0x8000_0000 | index` for the first changed
/// word ([`Snapshot::first_difference`]), `0xffff_ffff` when the second read failed.
pub fn teardown_note(start: &Snapshot, end: Result<Snapshot, NvStatus>) -> u32 {
    match end {
        Ok(end) => end
            .first_difference(start)
            .map_or(0, |i| 0x8000_0000 | i as u32),
        Err(_) => u32::MAX,
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::gpu::gp104_mclk::{
        Gp104MclkPllTarget, Gp104MemClockRange, TESLA_P4_P0_PLL, TESLA_P4_P8_PLL,
    };
    use std::collections::BTreeMap;
    use std::vec::Vec;

    struct Io {
        regs: BTreeMap<u32, u32>,
        writes: Vec<(u32, u32)>,
        fail: Option<u32>,
    }

    impl RegisterIo for Io {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if self.fail == Some(offset) {
                return Err(NvStatus(0xffff));
            }
            Ok(*self.regs.get(&offset).unwrap_or(&0))
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.writes.push((offset, value));
            Ok(())
        }
    }

    /// The stock P8/P0 words of [`gm107_clock`]'s P4 captures, with clean training and
    /// the rank value of that state on all four FBPs.
    fn card(pll: Gp104MclkPllTarget, rank: u32) -> Io {
        let mut regs = BTreeMap::from([
            (PCI_ID_MIRROR, PCI_ID_TESLA_P4),
            (0x10_1000, pll.crystal_strap),
            (0x13_73f4, pll.memory_source),
            (0x13_7320, pll.reference_source),
            (0x13_2020, pll.reference_pll_control),
            (0x13_2024, pll.reference_pll_coeff),
            (0x13_202c, pll.reference_pll_mode),
            (0x13_2030, pll.reference_pll_fraction),
            (0x13_2000, pll.memory_pll_control.unwrap_or(0x9801_0002)),
            (0x13_2004, pll.memory_pll_coeff.unwrap_or(0x0001_0b01)),
            (LATCH_SUBSTATE_88A20, 0x0000_0600),
        ]);
        for fbp in 0..FBP_COUNT {
            regs.insert(fbpa_training_status_reg(fbp).unwrap(), 0x0000_0030);
            regs.insert(fbpa_050_reg(fbp).unwrap(), 0xff00_00e3 | rank);
        }
        Io {
            regs,
            writes: Vec::new(),
            fail: None,
        }
    }

    fn table(delay: Option<u8>) -> Gp104ClockTable {
        let mut t = Gp104ClockTable::EMPTY;
        t.ranges[0] = Gp104MemClockRange {
            min_mhz: 2801,
            max_mhz: 3200,
            delay_script_ptr: 0x2d9c8,
            cmd_script_ptr: 0,
            delay_priv_index: delay,
            cmd_priv_index: None,
        };
        t.range_count = 1;
        t
    }

    fn check(io: &mut Io, t: Result<&Gp104ClockTable, NvStatus>) -> Preflight {
        let snap = Snapshot::read(io).unwrap();
        preflight(&snap, t)
    }

    #[test]
    fn stock_p8_passes_every_precondition_and_stops_at_the_missing_script() {
        let mut io = card(TESLA_P4_P8_PLL, FBPA_RANK_SAFE_VALUE);
        let t = table(Some(2));
        let p = check(&mut io, Ok(&t));
        assert_eq!(p.point, Some(Gp104MclkOperatingPoint::IdleP8));
        assert_eq!(
            (p.mclk_khz, p.training_clean, p.rank),
            (405_000, 0xf, RankState::Safe)
        );
        assert_eq!(p.p0_range, Some((2801, 3200)));
        assert_eq!(p.refusal, Some(Refusal::NoTracedScript));
        assert_eq!(p.note_word(), 0x9000_0000 | 1 << 25 | 0xf << 18 | 405);
        assert!(io.writes.is_empty(), "the check writes nothing");
    }

    #[test]
    fn stock_p0_needs_no_switch() {
        let mut io = card(TESLA_P4_P0_PLL, FBPA_RANK_P0_VALUE);
        let p = check(&mut io, Err(NvStatus(0xffff)));
        assert_eq!(
            (p.point, p.mclk_khz),
            (Some(Gp104MclkOperatingPoint::LoadP0), 2_999_700)
        );
        assert_eq!((p.refusal, p.note_word() & 0xffff), (None, 2999));
        assert_eq!(p.note_word() >> 22, 2 << 3 | 1);
    }

    #[test]
    fn a_boot_clock_between_p8_and_p0_is_intermediate() {
        // 27 MHz * 0x2e / 1 with the fraction off: 1242 MHz on the reference route.
        let mut io = card(TESLA_P4_P8_PLL, FBPA_RANK_SAFE_VALUE);
        io.regs.insert(0x13_2024, 0x0000_2e01);
        io.regs.insert(0x13_202c, 0);
        let t = table(Some(0));
        let p = check(&mut io, Ok(&t));
        assert_eq!(
            (p.point, p.mclk_khz),
            (Some(Gp104MclkOperatingPoint::Intermediate), 1_242_000)
        );
        assert_eq!(p.refusal, Some(Refusal::NoTracedScript));
    }

    #[test]
    fn refusals_come_in_check_order() {
        let t = table(Some(2));
        let rank_p0 = 0xff00_10e3;
        let cases = [
            (&[(PCI_ID_MIRROR, 0x1b80_10de)][..], Refusal::NotTeslaP4),
            (&[(0x13_2020, 0x2003_0000)], Refusal::ClockUndecodable),
            (&[(0x13_73f4, 0xbadf_1100)], Refusal::ClockUndecodable),
            (&[(MEMORY_MUX, 0xbadf_1100)], Refusal::ClockUndecodable),
            (&[(PLL_LOCK_STATUS, u32::MAX)], Refusal::ClockUndecodable),
            (&[(0x90_4974, 0x31)], Refusal::TrainingNotClean),
            (&[(0x90_8974, 0xbad0_0100)], Refusal::TrainingNotClean),
            (&[(0x90_c050, rank_p0)], Refusal::RankUnexpected),
            (&[(0x90_c050, 0xbad0_0100)], Refusal::RankUnexpected),
            (
                &[
                    (0x90_0050, rank_p0),
                    (0x90_4050, rank_p0),
                    (0x90_8050, rank_p0),
                    (0x90_c050, rank_p0),
                ],
                Refusal::RankMismatch,
            ),
            (&[(LATCH_SUBSTATE_88A20, 0x601)], Refusal::SubstateBusy),
            (
                &[(LATCH_SUBSTATE_88A20, 0xbadf_5040)],
                Refusal::SubstateBusy,
            ),
        ];
        for (edits, want) in cases {
            let mut io = card(TESLA_P4_P8_PLL, FBPA_RANK_SAFE_VALUE);
            io.regs.extend(edits.iter().copied());
            assert_eq!(check(&mut io, Ok(&t)).refusal, Some(want), "{edits:x?}");
        }
        let mut io = card(TESLA_P4_P0_PLL, FBPA_RANK_SAFE_VALUE);
        assert_eq!(check(&mut io, Ok(&t)).refusal, Some(Refusal::RankMismatch));
        // At P0 too, an unreadable mux or lock word is no clear "already at P0".
        for (reg, bad) in [(MEMORY_MUX, 0xbadf_1100), (PLL_LOCK_STATUS, u32::MAX)] {
            let mut io = card(TESLA_P4_P0_PLL, FBPA_RANK_P0_VALUE);
            io.regs.insert(reg, bad);
            let p = check(&mut io, Ok(&t));
            assert_eq!(
                (p.point, p.refusal),
                (None, Some(Refusal::ClockUndecodable))
            );
        }
    }

    #[test]
    fn the_vbios_table_must_cover_3003_mhz_with_a_delay_script() {
        let mut io = card(TESLA_P4_P8_PLL, FBPA_RANK_SAFE_VALUE);
        let unread = NvStatus(0xffff);
        assert_eq!(
            check(&mut io, Err(unread)).refusal,
            Some(Refusal::ClockTable(unread))
        );
        let no_script = table(None);
        assert_eq!(
            check(&mut io, Ok(&no_script)).refusal,
            Some(Refusal::NoP0Range)
        );
        let mut low = table(Some(1));
        low.ranges[0].max_mhz = 2800;
        let p = check(&mut io, Ok(&low));
        assert_eq!((p.refusal, p.p0_range), (Some(Refusal::NoP0Range), None));
        assert_eq!(p.note_word() >> 28, 8);
        // No table (e.g. no memory for it): an earlier failed precondition still comes first.
        io.regs.insert(0x90_4974, 0x31);
        let p = check(&mut io, Err(NvStatus::INSUFFICIENT_RESOURCES));
        assert_eq!(
            (p.refusal, p.mclk_khz),
            (Some(Refusal::TrainingNotClean), 405_000)
        );
    }

    #[test]
    fn a_failed_read_fails_the_snapshot() {
        for reg in [
            PCI_ID_MIRROR,
            0x13_2034,
            0x90_c974,
            0x90_8050,
            LATCH_SUBSTATE_88A20,
        ] {
            let mut io = card(TESLA_P4_P8_PLL, FBPA_RANK_SAFE_VALUE);
            io.fail = Some(reg);
            assert!(Snapshot::read(&mut io).is_err(), "{reg:#x}");
        }
    }

    #[test]
    fn teardown_reports_the_first_changed_word() {
        let mut io = card(TESLA_P4_P8_PLL, FBPA_RANK_SAFE_VALUE);
        let start = Snapshot::read(&mut io).unwrap();
        assert_eq!(teardown_note(&start, Snapshot::read(&mut io)), 0);
        io.regs.insert(0x13_2004, 0x0001_0c01); // memory PLL coefficient: index 1 + 8
        io.regs.insert(0x90_4050, 0xff00_10e3); // FBP 1 rank: later index
        assert_eq!(teardown_note(&start, Snapshot::read(&mut io)), 0x8000_0009);
        io.fail = Some(0x13_73f4);
        assert_eq!(teardown_note(&start, Snapshot::read(&mut io)), u32::MAX);
        let mut end = start;
        end.substate_ctrl ^= 0x100;
        assert_eq!(end.first_difference(&start), Some(WORDS - 1));
    }

    #[test]
    fn mode_parameter() {
        assert_eq!(Mode::from_param(0), Ok(Mode::Off));
        assert_eq!(Mode::from_param(1), Ok(Mode::Check));
        assert_eq!(Mode::from_param(2), Err(2));
    }
}
