//! The register words of a memory clock of a GDDR5 / GDDR5X board (Maxwell, Pascal), computed from its VBIOS for
//! a strap value and a target clock. The rules are those of `memprog.py` and `memory.py` of vbios-lab; the tests
//! expect what scripts of stock 580.178.04 wrote. No register is read or written, and the words say nothing about
//! order or polls: [`switch`] has those. A mask has the bits that come from the VBIOS; the others keep the value of
//! the card or belong to the sequence.

use core::ops::RangeInclusive;

use super::chip_arch::BootId;
use super::gp10x_mclk_p0::{drampll_khz, refpll_khz};
use super::rom_bit::BitTokenId;
use super::vbios_image::{Shape, Table, VbiosError, VbiosImage};
use crate::le::idx::{u16 as le16, u32 as le32};

mod control;
pub mod switch;
use control::{Entries, Kind, Used};

/// 15 timing words, 7 mode and flag words, 4 PLL words, 38 other control registers, 2 voltage lines.
pub const MAX_WORDS: usize = 66;

/// Values of N and of the DRAM PLL's M after which the DRAM PLL search gives up. The work is bounded by this plus
/// the at most 255 * 255 pairs of P and M in each of the two searches. Over the local Maxwell and Pascal images,
/// at every MHz up to 20000, the search took at most 14,718 steps. Stock has no such end (stock divergence SD-5226).
pub const SEARCH_LIMIT: u32 = 1 << 20;

/// The FBPA registers of timing dwords 0 to 10.
const TIMING: [u32; 11] = [
    0x290, 0x294, 0x298, 0x29c, 0x2a0, 0x2a4, 0x2a8, 0x2ac, 0x2cc, 0x2e8, 0x248,
];
/// PLL ids of the PLL Info Table.
const REFMPLL: u8 = 0x0c;
const DRAMPLL: u8 = 0x04;
/// The highest output of the reference PLL that feeds the DRAM PLL (stock `_nv019852rm`).
const FEED_MAX_KHZ: u64 = 600_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// A read failed or left the image.
    Image(VbiosError),
    /// A chip without [`family`].
    Chip,
    StrapRange,
    ClockRange,
    MemoryToken(VbiosError),
    InfoTable(VbiosError),
    /// The Memory Information Table does not select by strap.
    SelectionMode,
    NoStrapEntry,
    /// Entries of one strap and slot name different groups (stock `_nv000180rm`, error 0x4a).
    StrapGroups,
    /// The strap translation table has 16 entries.
    StrapBeyondTable,
    MemoryType,
    ClockTable(VbiosError),
    TweakTable(VbiosError),
    /// The strap entries of the Memory Clock Table are too short or too few.
    StrapIndex,
    NoClockRow,
    /// The clock row names no timing entry for this strap, or an empty one.
    NoTiming,
    TimingIndex,
    GpioTable(VbiosError),
    PllPointer(VbiosError),
    PllTable(VbiosError),
    PllEntry(u8),
    NoReferenceClock(u8),
    /// The clock row asks for the integer-only reference PLL, a path that no capture shows.
    IntegerPll,
    BetweenPlls,
    NoDramSetting,
    NoReferenceSetting,
    PllDivider,
    SearchLimit,
}

impl From<VbiosError> for Refusal {
    fn from(error: VbiosError) -> Self {
        Self::Image(error)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Family {
    /// The base of the FBPA broadcast registers.
    pub fbpa: u32,
    /// The board's strap is `(register >> shift) & mask` of this register.
    pub strap_register: u32,
    pub strap_shift: u32,
    pub strap_mask: u32,
}

/// GM107, GM108, GM200, GM204, GM206, GP102, GP104, GP106, GP107 and GP108, which the rules were read for. The
/// strap getter is that of stock `_nv006018rm`.
pub const fn family(chip: BootId) -> Option<Family> {
    let (fbpa, strap_register, strap_shift, strap_mask) = match chip.chip_id {
        0x117 | 0x118 | 0x120 | 0x124 | 0x126 => (0x10_f000, 0x10_1000, 2, 0xf),
        0x132 | 0x134 | 0x136..=0x138 => (0x9a_0000, 0x10_ebb0, 0, 0x1f),
        _ => return None,
    };
    Some(Family {
        fbpa,
        strap_register,
        strap_shift,
        strap_mask,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Word {
    pub address: u32,
    pub mask: u32,
    pub value: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemClockWords {
    words: [Word; MAX_WORDS],
    len: usize,
    /// The clock that the PLL words give.
    pub memory_khz: u32,
    /// GDDR5: the first switch to this clock after a cold start trains the link once more before the usual round.
    /// Not known for GDDR5X, where this is false.
    pub extra_training: bool,
}

impl MemClockWords {
    /// No words: the room that [`memory_clock_words`] fills.
    pub const EMPTY: Self = Self {
        words: [Word {
            address: 0,
            mask: 0,
            value: 0,
        }; MAX_WORDS],
        len: 0,
        memory_khz: 0,
        extra_training: false,
    };

    pub fn words(&self) -> &[Word] {
        &self.words[..self.len]
    }

    /// Adds bits to the word of `address`. No two rules give the same bit.
    fn push(&mut self, address: u32, mask: u32, value: u32) {
        let value = value & mask;
        let mut known = self.words[..self.len].iter_mut();
        if let Some(word) = known.find(|word| word.address == address) {
            word.mask |= mask;
            word.value |= value;
            return;
        }
        // MAX_WORDS counts every address, so this is in bounds.
        self.words[self.len] = Word {
            address,
            mask,
            value,
        };
        self.len += 1;
    }
}

/// What the strap selects.
struct Config {
    /// Of the per-strap entries of the Memory Clock Table.
    index: u8,
    gddr5x: bool,
    info: Option<Info>,
}

/// The Memory Information Table entry that the strap selects.
#[derive(Clone, Copy)]
struct Info {
    at: u32,
    byte3: u8,
    /// The clock limit in MHz, if the entry holds one.
    limit: Option<u16>,
    /// More than one entry is for the strap.
    more: bool,
}

impl Info {
    /// The place of MR1 bits 5:4 in byte 46 of the timing entry (stock `_nv000298rm`).
    fn mr1_high_shift(&self) -> u32 {
        if self.byte3 & 7 == 2 {
            6
        } else {
            4
        }
    }
}

/// The rule of `memory.py`: the Memory Information Table of BIT 'M', else the strap translation table, else the
/// strap itself. Without an information table the memory counts as GDDR5.
fn configuration<R: FnMut(u32) -> Option<u32>>(
    image: &mut VbiosImage<R>,
    strap: u32,
) -> Result<Config, Refusal> {
    let token = image
        .token(BitTokenId::Memory, 1..=2, 5)
        .map_err(Refusal::MemoryToken)?;
    let (xlat, info) = match token.version {
        1 => (image.u16(token.at + 3)?, 0),
        _ if token.size >= 13 => (image.u16(token.at + 1)?, image.u16(token.at + 3)?),
        _ => return Err(Refusal::MemoryToken(VbiosError::Version)),
    };
    if info != 0 {
        return information(image, info, strap);
    }
    let index = match xlat {
        0 => strap as u8,
        _ if strap < 16 => image.u8(image.relocate(xlat.into())? + strap)?,
        _ => return Err(Refusal::StrapBeyondTable),
    };
    Ok(Config {
        index,
        gddr5x: false,
        info: None,
    })
}

/// Memory Information Table 0x10: of the entries of the strap, the first one of the lowest slot gives the group.
fn information<R: FnMut(u32) -> Option<u32>>(
    image: &mut VbiosImage<R>,
    pointer: u16,
    strap: u32,
) -> Result<Config, Refusal> {
    let at = image.relocate(pointer.into()).map_err(Refusal::InfoTable)?;
    let table = image
        .header(at, Shape::Plain, |v| (v == 0x10).then_some((5, 4)))
        .and_then(Table::whole)
        .map_err(Refusal::InfoTable)?;
    // The entry sizes that stock `_nv000180rm` has a format for.
    if table.count == 0 || !matches!(table.entry_size, 4 | 5 | 7..=12 | 14 | 22..) {
        return Err(Refusal::InfoTable(VbiosError::Version));
    }
    if image.u8(at + 4)? & 7 != 0 {
        return Err(Refusal::SelectionMode);
    }
    let (mut first, mut groups_differ, mut other_type, mut gddr5x, mut entries) =
        (None::<(u8, u32, u8)>, false, false, false, 0u32);
    for row in table.entries() {
        let [head, group] = image.bytes(row)?;
        let extra = if table.entry_size >= 5 {
            image.u8(row + 4)?
        } else {
            0
        };
        let kind = head & 15;
        if kind == 15 || u32::from(head >> 4 | extra & 0x10) != strap {
            continue;
        }
        let (slot, group) = (extra & 15, group & 15 | (extra & 0x40) >> 2);
        entries += 1;
        match first {
            Some((lowest, ..)) if slot > lowest => {}
            Some((lowest, _, other)) if slot == lowest => groups_differ |= group != other,
            _ => (first, groups_differ) = (Some((slot, row, group)), false),
        }
        gddr5x |= kind == 8;
        other_type |= !matches!(kind, 3 | 8);
    }
    let (_, row, index) = first.ok_or(Refusal::NoStrapEntry)?;
    if groups_differ {
        return Err(Refusal::StrapGroups);
    }
    if other_type {
        return Err(Refusal::MemoryType);
    }
    let limit = if table.entry_size >= 7 {
        Some(image.u16(row + 5)? & 0x1fff)
    } else {
        None
    };
    Ok(Config {
        index,
        gddr5x,
        info: Some(Info {
            at: row,
            byte3: image.u8(row + 3)?,
            limit,
            more: entries > 1,
        }),
    })
}

/// A table behind BIT 'P' whose rows have sub-entries.
fn perf_rows<R: FnMut(u32) -> Option<u32>>(
    image: &mut VbiosImage<R>,
    slot: u32,
    sizes: fn(u8) -> Option<(u8, u8)>,
) -> Result<Table, VbiosError> {
    let token = image.token(BitTokenId::Perf, 2..=2, 12)?;
    let at = image.pointer(&token, slot)?;
    image.header(at, Shape::CountLast, sizes)?.whole()
}

/// The Memory Clock Table row for `mhz`. Stock `_nv045096rm`: of the used rows the lowest maximum that is not below
/// the clock, else the highest one; the minimum does not count. Of equal maxima the first row counts, above the
/// table the last one.
fn clock_row<R: FnMut(u32) -> Option<u32>>(
    image: &mut VbiosImage<R>,
    table: Table,
    mhz: u32,
) -> Result<u32, Refusal> {
    let mut best: Option<(u32, u32)> = None;
    for row in table.entries() {
        let raw = image.u16(row + 2)?;
        let max = u32::from(raw & 0x3fff);
        let better = best.is_none_or(|(old, _)| match old < mhz {
            true => max >= old,
            false => (mhz..old).contains(&max),
        });
        if raw != 0 && better {
            best = Some((max, row));
        }
    }
    best.map(|(_, row)| row).ok_or(Refusal::NoClockRow)
}

/// One limit record of the PLL Info Table, clocks in kHz.
struct Limits {
    reference: u64,
    vco: RangeInclusive<u64>,
    input: RangeInclusive<u64>,
    m: RangeInclusive<u64>,
    n: RangeInclusive<u64>,
    p: RangeInclusive<u64>,
}

impl Limits {
    /// The input dividers M that keep `clock / M` inside the input limits. All of them are at least 1.
    fn dividers(&self, clock: u64) -> RangeInclusive<u64> {
        let low = clock / (self.input.end() + 1) + 1;
        let high = clock.checked_div(*self.input.start()).unwrap_or(u64::MAX);
        low.max(*self.m.start())..=high.min(*self.m.end())
    }
}

/// The PLL Info Table 0x40 behind BIT 'C'.
fn pll_table<R: FnMut(u32) -> Option<u32>>(image: &mut VbiosImage<R>) -> Result<Table, Refusal> {
    let token = image
        .token(BitTokenId::Clock, 1..=2, 14)
        .map_err(Refusal::PllPointer)?;
    let pointer = match token.version {
        1 => image.u16(token.at + 8)?.into(),
        _ if token.size >= 24 => image.u32(token.at)?,
        _ => return Err(Refusal::PllPointer(VbiosError::Version)),
    };
    let at = image.relocate(pointer).map_err(Refusal::PllPointer)?;
    image
        .header(at, Shape::Plain, |v| (v == 0x40).then_some((5, 11)))
        .and_then(Table::whole)
        .map_err(Refusal::PllTable)
}

/// The first limit record of the first entry of this PLL.
fn pll_limits<R: FnMut(u32) -> Option<u32>>(
    image: &mut VbiosImage<R>,
    table: Table,
    id: u8,
) -> Result<Limits, Refusal> {
    let row = image.find(table, id).map_err(|error| match error {
        VbiosError::Absent => Refusal::PllEntry(id),
        error => error.into(),
    })?;
    let record = image.u16(row + 1)?;
    let record = image.relocate(record.into())?;
    let record: [u8; 14] = image.bytes(record)?;
    let reference = u64::from(image.u16(row + 9)?) * 1000;
    if reference == 0 {
        return Err(Refusal::NoReferenceClock(id));
    }
    let clocks = |at| u64::from(le16(&record, at)) * 1000..=u64::from(le16(&record, at + 2)) * 1000;
    let factors = |at: usize| u64::from(record[at])..=u64::from(record[at + 1]);
    Ok(Limits {
        reference,
        vco: clocks(0),
        input: clocks(4),
        m: factors(8),
        n: factors(10),
        p: factors(12),
    })
}

/// Stock `_nv019852rm`: the reference PLL (`r`) and the DRAM PLL (`d`) for `t` kHz. Gives the reference PLL's
/// output, then the DRAM PLL's M and N. The first smallest error wins; P goes from high to low, the others from
/// low to high. The DRAM PLL's P is 1: for GDDR5 and GDDR5X (`MemorySystem+0x4384` = 8, 0x10) stock sets both its P
/// limits to 1 and does not use those of the VBIOS.
fn dram_search(t: u64, r: &Limits, d: &Limits) -> Result<(u64, u64, u64), Refusal> {
    let top = (*d.vco.end()).max(t + t / 50);
    let mut best: Option<(u64, (u64, u64, u64))> = None;
    let mut steps = 0..SEARCH_LIMIT;
    let mut step = || steps.next().ok_or(Refusal::SearchLimit);
    for p in (*r.p.start().max(&1)..=*r.p.end()).rev() {
        for m in r.dividers(r.reference) {
            for n in r.n.clone() {
                step()?;
                let vco = r.reference * n / m;
                let feed = vco / p;
                if feed > FEED_MAX_KHZ {
                    break;
                }
                if feed == 0 || !r.vco.contains(&vco) {
                    continue;
                }
                for md in d.dividers(feed) {
                    step()?;
                    for nd in t * md / feed..=(t * md).div_ceil(feed) {
                        let f = nd * feed / md;
                        if !d.n.contains(&nd) || f < *d.vco.start() || f > top {
                            continue;
                        }
                        let error = f.abs_diff(t);
                        if best.is_none_or(|(least, _)| error < least) {
                            best = Some((error, (feed, md, nd)));
                        }
                        if error == 0 {
                            return Ok((feed, md, nd));
                        }
                    }
                }
            }
        }
    }
    best.map(|(_, setting)| setting)
        .ok_or(Refusal::NoDramSetting)
}

#[derive(Clone, Copy)]
struct Setting {
    m: u64,
    n: u64,
    p: u64,
    /// `(N << 13) + 0x1000 + SDM`: the output is `reference * q / (M * P << 13)`.
    q: u64,
}

/// Stock `_nv019859rm`: the reference PLL with sigma-delta for `t` kHz. `first_fit` (ahead of the DRAM PLL) takes
/// the first result within `t / 218`, else the best one counts.
fn reference_search(t: u64, r: &Limits, first_fit: bool) -> Option<Setting> {
    // Without this check the range below would name a P outside the limits.
    if r.p.is_empty() {
        return None;
    }
    let above = t + t / 50;
    let top = (*r.vco.end()).max(above).max(2 * r.vco.start());
    let clamp = |p: u64| p.min(*r.p.end()).max(*r.p.start());
    let mut best: Option<(u64, Setting)> = None;
    for p in (clamp(r.vco.start() / above).max(1)..=clamp(top.div_ceil(above))).rev() {
        for m in r.dividers(r.reference) {
            let scaled = t * p * m;
            let Some(n) = scaled
                .checked_sub(r.reference / 2)
                .map(|x| x / r.reference)
                .filter(|n| r.n.contains(n))
            else {
                continue;
            };
            let q = ((scaled << 13) + r.reference / 2) / r.reference;
            let vco = q * r.reference / (m << 13);
            if vco < *r.vco.start() || vco > top {
                continue;
            }
            let error = ((vco + p / 2) / p).abs_diff(t);
            if best.is_none_or(|(least, _)| error < least) {
                best = Some((error, Setting { m, n, p, q }));
            }
            if error == 0 || first_fit && t / error > 218 {
                return best.map(|(_, setting)| setting);
            }
        }
    }
    best.map(|(_, setting)| setting)
}

/// The low half of 0x132030 and the word 0x132034 for a spread of `amount` * 0.01 %, down or centred.
fn spread(setting: Setting, sdm: u32, amount: u8, down: bool, reference: u64) -> (u32, u32) {
    let deviation = setting.q * u64::from(amount) / 10_000;
    let upper = if down {
        sdm
    } else {
        sdm.wrapping_add(deviation as u32)
    };
    let lower = sdm.wrapping_sub(deviation as u32);
    let x = if down { deviation } else { 2 * deviation } * setting.m;
    let k = x * 66;
    let (low, step) = if x == 0 {
        (1, 0) // stock 0x23558f, 0x2355d1
    } else if reference >= k {
        (1, (k / 2 + reference) / k - 1)
    } else {
        match (reference / 2 + x * 132) / reference {
            odd if odd & 1 == 1 => (odd, 1),
            even => (even / 2, 0),
        }
    };
    let low = (step << 12 & 0xf000 | low & 0xfff) as u32;
    (low, lower << 16 | upper & 0xffff)
}

/// The values of 0x132024, 0x132030, 0x132034 and, when the DRAM PLL is used, 0x132004, and their clock.
struct Pll {
    coefficient: u32,
    sdm_step: u32,
    ends: u32,
    dram: Option<u32>,
    khz: u32,
}

/// The PLL words. `row` is the Memory Clock Table row: byte 8 bit 6 allows the sigma-delta PLL, byte 17
/// bits 0 and 1 are spread on and down, byte 18 the spread amount. Ahead of the DRAM PLL, stock `_nv019854rm` (GP107,
/// GP108: `gp107`) sets the reference PLL to the target divided by the factor of the DRAM PLL, and
/// `_nv019853rm` (the other chips) to the output that the search found without sigma-delta. `_nv019854rm` does not
/// compare the new output with the input limits of the DRAM PLL again, so neither does this.
fn pll_words<R: FnMut(u32) -> Option<u32>>(
    image: &mut VbiosImage<R>,
    row: &[u8; 20],
    mhz: u32,
    gp107: bool,
) -> Result<Pll, Refusal> {
    let table = pll_table(image)?;
    let r = pll_limits(image, table, REFMPLL)?;
    let d = pll_limits(image, table, DRAMPLL)?;
    if row[8] & 0x40 == 0 {
        return Err(Refusal::IntegerPll);
    }
    let target = u64::from(mhz) * 1000;
    let cascade = if target > *r.vco.end() {
        if target < *d.vco.start() {
            return Err(Refusal::BetweenPlls);
        }
        Some(dram_search(target, &r, &d)?)
    } else {
        None
    };
    let feed = match cascade {
        None => target,
        // N is at least 1: `dram_search` gives no clock of 0.
        Some((_, md, nd)) if gp107 => target * md / nd,
        Some((feed, ..)) => feed,
    };
    let setting =
        reference_search(feed, &r, cascade.is_some()).ok_or(Refusal::NoReferenceSetting)?;
    let Setting { m, mut n, p, q } = setting;
    if p > 0x3f {
        return Err(Refusal::PllDivider);
    }
    let mut sdm = q.wrapping_sub((n << 13) + 0x1000) as u32;
    // Stock `_nv021119rm`: the same factor with the nearest N.
    if gp107 && sdm > 0x1000 && n < *r.n.end() {
        n += 1;
        sdm = sdm.wrapping_sub(0x2000);
    }
    let (low, ends) = if row[17] & 1 != 0 {
        spread(setting, sdm, row[18], row[17] & 2 != 0, r.reference)
    } else {
        (0, 0)
    };
    let coefficient = (p << 16 | n << 8 | m) as u32;
    // The reference is a 16-bit count of MHz.
    let mut khz =
        refpll_khz(r.reference as u32, coefficient, sdm).ok_or(Refusal::NoReferenceSetting)?;
    let dram = cascade.map(|(_, md, nd)| 0x1_0000 | (nd << 8 | md) as u32);
    if let Some(dram) = dram {
        khz = drampll_khz(khz, dram).ok_or(Refusal::NoDramSetting)?;
    }
    Ok(Pll {
        coefficient,
        sdm_step: sdm << 16 | low,
        ends,
        dram,
        khz,
    })
}

/// Fills `out` with the words of `mhz` for a board whose strap field holds `strap`. A refusal leaves `out` as it
/// was. The caller owns the room, so that no copy or fill of it becomes `memcpy` or `memset` here.
///
/// On GDDR5, stock writes bits 3:0 of 0x..250 and bits 8:4 of 0x..33c only on a board with EDC. The words have them on
/// each board; the steps of [`switch`] follow stock.
pub fn memory_clock_words<R: FnMut(u32) -> Option<u32>>(
    image: &mut VbiosImage<R>,
    chip: BootId,
    strap: u32,
    mhz: u32,
    out: &mut MemClockWords,
) -> Result<(), Refusal> {
    let mut entries = Entries::EMPTY;
    let mut used = Used::EMPTY;
    words_of(image, chip, (strap, mhz), (&mut entries, &mut used), out).map(drop)
}

/// What the words were made from, for [`switch`].
struct Source {
    config: Config,
    /// The Memory Clock Table.
    clock: Table,
    /// The DRAM PLL gives the clock.
    dram: bool,
    /// The FBVDDQ and the FBVREF line.
    lines: [Option<Word>; 2],
}

/// [`memory_clock_words`], with the entries of the clock row and of the used rows in the caller's room.
fn words_of<R: FnMut(u32) -> Option<u32>>(
    image: &mut VbiosImage<R>,
    chip: BootId,
    (strap, mhz): (u32, u32),
    (entries, used): (&mut Entries, &mut Used),
    out: &mut MemClockWords,
) -> Result<Source, Refusal> {
    let family = family(chip).ok_or(Refusal::Chip)?;
    if strap > family.strap_mask {
        return Err(Refusal::StrapRange);
    }
    if mhz == 0 {
        return Err(Refusal::ClockRange);
    }
    let config = configuration(image, strap)?;
    let clock =
        perf_rows(image, 4, |v| (v == 0x11).then_some((0x10, 19))).map_err(Refusal::ClockTable)?;
    let tweak =
        perf_rows(image, 8, |v| (v == 0x20).then_some((6, 0x33))).map_err(Refusal::TweakTable)?;
    // The sizes that the reference has formats for.
    if !matches!(clock.header_size, 0x10 | 0x15 | 0x1a | 0x1b | 0x1c..) {
        return Err(Refusal::ClockTable(VbiosError::Version));
    }
    if !matches!(tweak.entry_size, 0x33 | 0x40 | 0x44 | 0x45..)
        || tweak.sub_count != 0 && tweak.sub_size < 12
    {
        return Err(Refusal::TweakTable(VbiosError::Version));
    }
    if clock.sub_size < 9 || config.index >= clock.sub_count {
        return Err(Refusal::StrapIndex);
    }
    let row = clock_row(image, clock, mhz)?;
    if image.u8(clock.sub(row, config.index)?)? == 0xff {
        return Err(Refusal::NoTiming);
    }
    let tables = (clock, tweak);
    if !entries.read(image, tables, row, config.index)? {
        return Err(Refusal::TimingIndex);
    }
    // stock divergence SD-5463: some boards have an empty timing entry. Stock `_nv045776rm` stops the switch when the row
    // has no CL but another row of the strap has one. Timings of zero are of no use on a strap without any CL, so that
    // is refused too, which is stricter than stock.
    if entries.timing[4] & 0x7f == 0 {
        return Err(Refusal::NoTiming);
    }
    used.read(image, tables, config.index, entries)?;
    let pll = pll_words(
        image,
        &entries.row,
        mhz,
        matches!(chip.chip_id, 0x137 | 0x138),
    )?;
    let kind = match (family.fbpa, config.gddr5x) {
        (0x10_f000, _) => Kind::Maxwell,
        (_, false) => Kind::PascalGddr5,
        (_, true) => Kind::PascalGddr5x,
    };
    let lines = control::voltage_lines(image, entries, used, kind).map_err(Refusal::GpioTable)?;

    let base = family.fbpa;
    out.len = 0;
    out.memory_khz = pll.khz;
    out.extra_training = kind != Kind::PascalGddr5x && entries.strap[8] & 0x10 != 0;
    let timing = &entries.timing;
    let dword = |i| le32(timing, 4 * i);
    // Stock `_nv044294rm`. Bit 7 of row byte 17 is the GDDR5X mode with four data bits per clock, in which three
    // fields have fixed values.
    let quad = entries.row[17] & 0x80 != 0;
    // Stock `_nv044290rm` (GM107, GM108) and `_nv044291rm`, called by `_nv044293rm` above 500 MHz: up to the clock limit
    // of the memory, bits 31:24 of this word are fixed.
    let limit = config.info.and_then(|info| info.limit);
    let limited = matches!(limit, Some(limit) if mhz > 500 && mhz <= u32::from(limit));
    let top = if matches!(chip.chip_id, 0x117 | 0x118) {
        0x22
    } else {
        0
    };
    for (i, offset) in TIMING.into_iter().enumerate() {
        let (fixed, value) = match (kind, offset, quad) {
            (Kind::PascalGddr5x, 0x2a0, true) => (0xf800_0000, 13 << 27),
            (Kind::PascalGddr5x, 0x2a0, false) => (0xf800_0000, 26 << 27),
            (Kind::PascalGddr5x, 0x2a8, true) => (0xc000_8000, 1 << 30),
            (Kind::PascalGddr5x, 0x2a8, false) => (0xc000_8000, 1 << 15),
            (_, 0x29c, _) if limited => (0xff00_0000, top << 24),
            _ => (0, 0),
        };
        out.push(base + offset, u32::MAX, dword(i) & !fixed | value);
    }
    if kind != Kind::Maxwell {
        for (i, offset) in [(13, 0x390), (14, 0x394), (15, 0x508), (16, 0x2f4)] {
            if let Some(value) = entries.dword(i) {
                out.push(base + offset, u32::MAX, value);
            }
        }
    }
    let (cl, wl, wr) = (dword(1) & 0x7f, dword(1) >> 7 & 0x7f, dword(2) >> 16 & 0x7f);
    // Stock `_nv044286rm`.
    let recovery = if config.gddr5x && wr > 19 {
        (wr - 20) / 2
    } else {
        wr.wrapping_sub(4)
    };
    let mr0 = wl & 7 | (cl.wrapping_sub(5) << 3) & 0x78 | (recovery << 8) & 0xf00;
    out.push(base + 0x300, 0xfff, mr0);
    if config.gddr5x {
        out.push(base + 0x340, 0xfc0, dword(0) >> 17 << 6);
    }
    let mr8 = u32::from(cl > 20) | u32::from(wr > 19) << 1;
    out.push(base + 0x354, 3, mr8);
    if used.set.strap[6] != 0 {
        out.push(base + 0x344, 0xff0, u32::from(entries.strap[6]) << 4);
    }
    out.push(
        base + 0xd40,
        0x20,
        u32::from(entries.strap[8] >> 6 & 1) << 5,
    );
    // MR1, stock `_nv000298rm`. Bits 5:4 need byte 3 of the information entry.
    let low = u32::from((timing[46] & 3) << 2 | timing[47] & 3);
    if let Some(info) = config.info {
        let high = u32::from(timing[46] >> info.mr1_high_shift() & 3);
        out.push(base + 0x330, 0x3f, high << 4 | low);
        // Stock `_nv000180rm` keeps the limit, `_nv020814rm` compares it with the target clock.
        if let Some(limit) = info.limit {
            let above = limit != 0 && u32::from(limit) < mhz;
            out.push(base + 0x338, 0xc00, if above { 0xc00 } else { 0 });
        }
    } else {
        out.push(base + 0x330, 0xf, low);
    }
    control::control_words(entries, used, base, kind, pll.dram.is_some(), out);
    for line in lines.into_iter().flatten() {
        out.push(line.address, line.mask, line.value);
    }
    out.push(0x13_2024, u32::MAX, pll.coefficient);
    out.push(0x13_2030, u32::MAX, pll.sdm_step);
    out.push(0x13_2034, u32::MAX, pll.ends);
    if let Some(dram) = pll.dram {
        out.push(0x13_2004, 0x103f_ffff, dram);
    }
    Ok(Source {
        config,
        clock,
        dram: pll.dram.is_some(),
        lines,
    })
}

#[cfg(test)]
#[path = "vbios_memclk_tests.rs"]
mod tests;
