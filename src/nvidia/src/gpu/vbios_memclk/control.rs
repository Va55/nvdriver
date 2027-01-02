//! The bits of the memory control registers that come from the clock row, its strap entry and its timing entry, and
//! the two memory voltage lines. The rules are those of `memprog.py` of vbios-lab: each table bit was changed in the
//! tables of stock 580.178.04, and stock built the switch again. Every word has the mask of its known bits only.
//! Three rules differ from `memprog.py`, as the whole scripts of stock show: bit 21 of 0x..808 has no use flag, bit 5
//! of 0x..808 has no word if bits 3:2 of row byte 8 are 0, and 0x..694 has a word for a strap byte 4 of 0 on the
//! reference PLL.

use super::super::rom_dcb::{self, DcbGpioEntry};
use super::super::vbios_image::{if_present, Table, VbiosError, VbiosImage};
use super::{MemClockWords, Word};
use crate::le::idx;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Maxwell,
    PascalGddr5,
    PascalGddr5x,
}

/// The first bytes of a clock row, of its strap entry and of its timing entry. A byte past the end of an entry is no
/// field. Filled in place: a copy of this size becomes a call of memcpy, which the kernel module must not have.
pub(super) struct Entries {
    pub row: [u8; 20],
    row_len: u8,
    pub strap: [u8; 11],
    strap_len: u8,
    pub timing: [u8; 0x44],
    timing_len: u8,
}

/// A bit field that starts in byte `at` of an entry and can go on in the next byte.
fn field(entry: &[u8], at: usize, low: u32, width: u32) -> Option<u32> {
    let first = u32::from(*entry.get(at)?);
    let next = entry.get(at + 1).map_or(0, |&byte| u32::from(byte));
    Some((first | next << 8) >> low & ((1 << width) - 1))
}

impl Entries {
    pub(super) const EMPTY: Self = Self {
        row: [0; 20],
        row_len: 0,
        strap: [0; 11],
        strap_len: 0,
        timing: [0; 0x44],
        timing_len: 0,
    };

    /// Empties the room of a former call. A copy of [`EMPTY`](Self::EMPTY) would become a call of memset.
    pub(super) fn clear(&mut self) {
        idx::zero(&mut self.row);
        idx::zero(&mut self.strap);
        idx::zero(&mut self.timing);
        (self.row_len, self.strap_len, self.timing_len) = (0, 0, 0);
    }

    /// The entries of the clock row at `row` for strap index `index`. `false` if the row names no timing entry.
    pub(super) fn read<R: FnMut(u32) -> Option<u32>>(
        &mut self,
        image: &mut VbiosImage<R>,
        (clock, tweak): (Table, Table),
        row: u32,
        index: u8,
    ) -> Result<bool, VbiosError> {
        let strap = clock.sub(row, index)?;
        let Some(timing) = tweak.entry(image.u8(strap)?) else {
            return Ok(false);
        };
        self.row_len = clock.entry_size.min(20);
        self.strap_len = clock.sub_size.min(11);
        self.timing_len = tweak.entry_size.min(0x44);
        for (to, len, at) in [
            (&mut self.row[..], self.row_len, row),
            (&mut self.strap[..], self.strap_len, strap),
            (&mut self.timing[..], self.timing_len, timing),
        ] {
            for (to, at) in to.iter_mut().zip(at..at + u32::from(len)) {
                *to = image.u8(at)?;
            }
        }
        Ok(true)
    }

    /// Each entry has at least this size: the clock row, its strap entry, its timing entry.
    pub(super) fn hold(&self, (row, strap, timing): (u8, u8, u8)) -> bool {
        self.row_len >= row && self.strap_len >= strap && self.timing_len >= timing
    }

    fn field(&self, part: Part, at: usize, low: u32, width: u32) -> Option<u32> {
        let entry = match part {
            Row => &self.row[..self.row_len.into()],
            Strap => &self.strap[..self.strap_len.into()],
            Timing => &self.timing[..self.timing_len.into()],
        };
        field(entry, at, low, width)
    }
    /// A dword of the timing entry, if the entry holds all of it.
    pub(super) fn dword(&self, index: usize) -> Option<u32> {
        let bytes = self.timing[..self.timing_len.into()].get(4 * index..4 * index + 4)?;
        Some(idx::u32(bytes, 0))
    }
}

/// The values of a 2-bit script index that the rows of the board use, in the order of the clock. Stock `_nv045883rm`
/// sorts the rows by clock before it gives the slots, so their order in the VBIOS does not count.
#[derive(Clone, Copy)]
pub(super) struct Scripts {
    /// The lowest clock of a row with the script, and the script.
    order: [(u32, u8); 4],
    len: u8,
}

impl Scripts {
    pub(super) const EMPTY: Self = Self {
        order: [(0, 0); 4],
        len: 0,
    };

    fn add(&mut self, clock: u32, value: Option<u32>) {
        let Some(value) = value.map(|value| value as u8) else {
            return;
        };
        let len = usize::from(self.len);
        let known = self.order[..len]
            .iter()
            .position(|&(_, script)| script == value);
        let mut at = known.unwrap_or(len);
        let Some(entry) = self.order.get_mut(at) else {
            return;
        };
        if known.is_some() && entry.0 <= clock {
            return;
        }
        *entry = (clock, value);
        if known.is_none() {
            self.len += 1;
        }
        while at > 0 && self.order[at - 1].0 > clock {
            self.order.swap(at - 1, at);
            at -= 1;
        }
    }

    /// The slot of a card that loaded the driver at the lowest clock. For the second list (0x..8e0) this is the slot
    /// on each card: stock `_nv045446rm` gives these slots in the order of the clock and does not look at the script
    /// that is in use. It only puts the slot in use back into the register at the end.
    fn slot(&self, value: u32, slots: u8) -> Option<u32> {
        let (_, lowest) = *self.order[..self.len.into()].first()?;
        self.slot_from(value, slots, (lowest, 0))
    }

    /// Stock `_nv045445rm` gives the slots of the first list (0x..65c) when the driver loads: the script of the clock of
    /// that time, `first`, keeps the slot `at` that is in use then, and the others take the free ones in the order of the
    /// clock. The index counts in a list of the VBIOS that has one script for each slot (3 and 2 in every image that we
    /// have). `None` if `first`, a used script index or `at` is not below `slots`, or the value has no slot.
    pub(super) fn slot_from(&self, value: u32, slots: u8, (first, at): (u8, u32)) -> Option<u32> {
        let order = &self.order[..self.len.into()];
        let mut scripts = order.iter().map(|&(_, script)| script).chain([first]);
        if scripts.any(|script| script >= slots) || at >= u32::from(slots) {
            return None;
        }
        if u32::from(first) == value {
            return Some(at);
        }
        let nth = order
            .iter()
            .filter(|&&(_, script)| script != first)
            .position(|&(_, script)| u32::from(script) == value)? as u32;
        Some(if nth < at { nth } else { nth + 1 })
    }
}

/// The bits that a used row of the board has set. Stock `_nv045883rm` keeps a flag for some fields: if no row uses
/// such a field, the register keeps its bits.
pub(super) struct Used {
    pub(super) set: Entries,
    /// The bits of strap bytes 0 to 3 that are not the same in all rows.
    pub(super) differs: [u8; 4],
    pub(super) scripts: [Scripts; 2],
}

impl Used {
    pub(super) const EMPTY: Self = Self {
        set: Entries::EMPTY,
        differs: [0; 4],
        scripts: [Scripts::EMPTY; 2],
    };

    /// The rows differ in the FBVDDQ bit. If not, stock leaves the line alone.
    pub(super) fn fbvddq_differs(&self) -> bool {
        self.differs[2] & 4 != 0
    }

    /// The rows differ in bits 7:4 of strap byte 3. If not, stock leaves the divider in 0x1373ec alone.
    pub(super) fn divider_differs(&self) -> bool {
        self.differs[3] >> 4 != 0
    }

    /// As [`Entries::clear`].
    pub(super) fn clear(&mut self) {
        self.set.clear();
        idx::zero(&mut self.differs);
        for scripts in &mut self.scripts {
            scripts.len = 0;
        }
    }

    /// Fills an [`EMPTY`](Self::EMPTY) one.
    pub(super) fn read<R: FnMut(u32) -> Option<u32>>(
        &mut self,
        image: &mut VbiosImage<R>,
        tables: (Table, Table),
        index: u8,
        own: &Entries,
    ) -> Result<(), VbiosError> {
        self.set.row_len = own.row_len;
        self.set.strap_len = own.strap_len;
        self.set.timing_len = own.timing_len;
        let mut entries = Entries::EMPTY;
        for row in tables.0.entries() {
            let raw = image.u16(row + 2)?;
            if raw == 0 {
                continue;
            }
            if !entries.read(image, tables, row, index)? {
                continue;
            }
            let clock = u32::from(raw & 0x3fff);
            self.scripts[0].add(clock, entries.field(Row, 0x11, 2, 2));
            self.scripts[1].add(clock, entries.field(Row, 0x13, 0, 2));
            for (differs, (a, b)) in self
                .differs
                .iter_mut()
                .zip(entries.strap.iter().zip(&own.strap))
            {
                *differs |= a ^ b;
            }
            for (set, from) in [
                (&mut self.set.row[..], &entries.row[..]),
                (&mut self.set.strap[..], &entries.strap[..]),
                (&mut self.set.timing[..], &entries.timing[..]),
            ] {
                for (set, &byte) in set.iter_mut().zip(from) {
                    *set |= byte;
                }
            }
        }
        Ok(())
    }
}

/// All `bits` set but the one that `value` counts to.
fn all_but(bits: [u32; 4], value: u32) -> u32 {
    let mut word = 0;
    for (i, bit) in bits.into_iter().enumerate() {
        if i as u32 != value {
            word |= 1 << bit;
        }
    }
    word
}

#[derive(Clone, Copy)]
enum Part {
    Row,
    Strap,
    Timing,
}
use Part::{Row, Strap, Timing};

/// The chips and memory types of a rule.
const M: u8 = 1 << Kind::Maxwell as u8;
const G5: u8 = 1 << Kind::PascalGddr5 as u8;
const X: u8 = 1 << Kind::PascalGddr5x as u8;
const PASCAL: u8 = G5 | X;
const ALL: u8 = M | PASCAL;

/// The fields that go to a register as they are (`Keep`) or with all bits inverted (`Invert`): chips, entry, byte,
/// lowest bit, width, if the field has a flag of [`Used`], register, lowest bit there.
type Copied = (u8, Part, usize, u32, u32, bool, Sense, u32, u32);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sense {
    Keep,
    Invert,
}
use Sense::{Invert, Keep};

#[rustfmt::skip]
static COPIED: [Copied; 38] = [
    (ALL,    Row,    0x08, 0, 1, true,  Keep,   0x200, 11),
    (X,      Row,    0x08, 7, 1, false, Keep,   0x348, 2),
    (PASCAL, Row,    0x11, 0, 1, false, Keep,   0x13_202c, 9),
    (PASCAL, Row,    0x11, 4, 1, false, Keep,   0xd34, 27),
    (PASCAL, Row,    0x11, 4, 1, false, Invert, 0x1f34, 16),
    (PASCAL, Row,    0x11, 5, 1, false, Keep,   0xd34, 31),
    (PASCAL, Row,    0x11, 5, 1, false, Invert, 0x1f38, 16),
    (PASCAL, Row,    0x11, 6, 1, false, Keep,   0x338, 8),
    (G5,     Row,    0x11, 7, 1, false, Keep,   0x978, 7),
    (ALL,    Strap,  0x01, 0, 1, true,  Keep,   0x614, 8),
    (ALL,    Strap,  0x01, 1, 1, true,  Keep,   0x610, 8),
    (ALL,    Strap,  0x01, 2, 1, false, Invert, 0x808, 21),
    (M,      Strap,  0x01, 2, 1, true,  Invert, 0x808, 29),
    (ALL,    Strap,  0x01, 3, 1, true,  Invert, 0x200, 12),
    (ALL,    Strap,  0x01, 4, 1, true,  Keep,   0x10_0770, 2),
    (ALL,    Strap,  0x01, 5, 1, true,  Invert, 0x330, 7),
    (ALL,    Strap,  0x01, 6, 1, true,  Keep,   0x348, 3),
    (ALL,    Strap,  0x01, 7, 1, true,  Keep,   0x344, 0),
    (ALL,    Strap,  0x02, 0, 2, true,  Keep,   0x604, 8),
    (M,      Strap,  0x02, 0, 2, true,  Keep,   0x10_0770, 0),
    (ALL,    Strap,  0x02, 4, 1, true,  Keep,   0x348, 7),
    (M,      Strap,  0x02, 6, 1, false, Invert, 0x824, 13),
    (M,      Strap,  0x07, 4, 1, false, Invert, 0x824, 14),
    (ALL,    Strap,  0x08, 0, 1, false, Keep,   0x82c, 20),
    (ALL,    Strap,  0x08, 1, 1, false, Keep,   0x830, 14),
    (ALL,    Strap,  0x08, 2, 2, false, Keep,   0x830, 12),
    (ALL,    Strap,  0x08, 5, 1, true,  Keep,   0x200, 24),
    (ALL,    Strap,  0x08, 7, 1, false, Invert, 0x348, 8),
    (X,      Strap,  0x0a, 3, 1, false, Keep,   0x354, 5),
    (X,      Strap,  0x0a, 6, 1, false, Keep,   0x348, 6),
    (ALL,    Timing, 0x2c, 0, 6, true,  Keep,   0x250, 4),
    (ALL,    Timing, 0x30, 3, 5, true,  Keep,   0x224, 16),
    (M,      Timing, 0x32, 4, 3, false, Keep,   0xec8, 0),
    (PASCAL, Timing, 0x32, 4, 3, false, Keep,   0x1f30, 9),
    (ALL,    Timing, 0x32, 7, 1, false, Keep,   0xec8, 5),
    (G5,     Timing, 0x33, 0, 4, false, Keep,   0x250, 0),
    (G5,     Timing, 0x33, 0, 2, false, Keep,   0x33c, 7),
    (ALL,    Timing, 0x30, 0, 3, true,  Keep,   0x10_0778, 8),
];

/// Adds the control register bits of the row `own`. `dram` is true if the DRAM PLL gives the clock.
pub(super) fn control_words(
    own: &Entries,
    used: &Used,
    base: u32,
    kind: Kind,
    dram: bool,
    out: &mut MemClockWords,
) {
    let pascal = kind != Kind::Maxwell;
    let mut set = |offset: u32, mask, value| {
        let address = if offset > 0xffff {
            offset
        } else {
            base + offset
        };
        out.push(address, mask, value);
    };
    for &(kinds, part, at, low, width, flag, sense, offset, shift) in &COPIED {
        let value = own.field(part, at, low, width);
        let on = !flag || used.set.field(part, at, low, width) != Some(0);
        if let Some(value) = value.filter(|_| on && kinds >> kind as u8 & 1 != 0) {
            let mask = (1 << width) - 1;
            let flip = if sense == Invert { mask } else { 0 };
            set(offset, mask << shift, (value ^ flip) << shift);
        }
    }
    let row = |at, low, width| own.field(Row, at, low, width);
    let strap = |at, low, width| own.field(Strap, at, low, width);
    let timing = |at, low, width| own.field(Timing, at, low, width);
    let timing_if_set = |at, low, width| {
        timing(at, low, width).filter(|_| used.set.field(Timing, at, low, width) != Some(0))
    };

    // The flag of this field is that of the same bits on Maxwell.
    if let Some(v) = strap(0x0a, 4, 2).filter(|_| pascal && used.set.strap[2] & 3 != 0) {
        set(0x10_0770, 3, v);
    }
    if let Some(v) = strap(2, 7, 1) {
        set(0x824, 3 << 24, (v ^ 1) * (3 << 24));
    }
    if let Some(v) = strap(3, 0, 4).filter(|_| used.set.strap[3] & 15 != 0) {
        set(0x870, u32::MAX, v * 0x1111_1111);
    }
    if let (Some(a), Some(b)) = (strap(3, 4, 2), strap(3, 6, 2)) {
        set(0x824, 0x8_02a0, all_but([9, 19, 7, 5], a));
        set(0x824, 0x8000_0540, all_but([10, 31, 8, 6], b));
        set(0x800, 3 << 4, (a ^ b) << 4);
        if used.divider_differs() {
            set(0x13_73ec, 3 << 16, a << 16);
        }
    }
    if let Some(v) = strap(7, 1, 1) {
        let value = if v != 0 { 0x0100_0000 } else { 0x8002_0000 };
        set(0x910, 0x8102_0000, value);
        set(0x914, 0x8102_0000, value);
    }
    if let (Some(v), Some(mode)) = (strap(7, 7, 1), row(8, 2, 2)) {
        let bits = if pascal { 5 << 23 } else { 5 << 23 | 1 << 28 };
        set(0x808, bits, (v ^ 1) * bits);
        // With a mode of 0 stock leaves bit 5 as it is.
        if mode != 0 {
            set(0x808, 1 << 5, v << 5);
        }
    }
    if let Some(v) = timing_if_set(0x2f, 2, 6) {
        for offset in [0x610, 0x614] {
            set(offset, 0x7_7000, (v & 7) << 12 | v >> 3 << 16);
        }
        set(0x10_0778, 0x77, v & 7 | v >> 3 << 4);
    }
    if let Some(v) = timing_if_set(0x30, 0, 3) {
        for offset in [0x610, 0x614] {
            set(offset, 7 << 28, v << 28);
        }
    }
    let width = if pascal { 6 } else { 5 };
    if let (Some(a), Some(b)) = (timing(0x2c, 6, 7), timing(0x2b, 0, width)) {
        set(0x24c, 0x7f << 24, a.max(b) << 24);
    }
    match kind {
        Kind::Maxwell => {
            if let Some(v) = timing(0x31, 0, 12) {
                let high = (v >> 7 & 15) << 17 | v >> 11 << 26;
                set(0xec4, 0x041e_0f07, high | (v >> 3 & 15) << 8 | v & 7);
            }
        }
        Kind::PascalGddr5 => {
            if let Some(v) = timing(0x14, 4, 3) {
                set(0x33c, 7 << 4, ((v + 1) & 7) << 4);
            }
        }
        Kind::PascalGddr5x => {
            // The mode with four data bits per clock.
            if let Some(v) = row(0x11, 7, 1) {
                let pick = |on, off| if v != 0 { on } else { off };
                set(0x200, 0x8_0001, pick(1, 1 << 19));
                set(0x354, 1 << 9, v << 9);
                set(0x590, 1 << 17, v << 17);
                set(0x82c, 1 << 15, v << 15);
                set(0x8d0, u32::MAX, pick(0x000f_000f, 0x0033_0033));
                for offset in [0xb04, 0xb08, 0xb14, 0xb18] {
                    set(offset, 0xffff_0000, pick(0x3333_0000, 0x5555_0000));
                }
            }
        }
    }

    // Bits 3:2 of strap byte 7 are the kind of training: 2 = with data. 3 acts as 0, but without the delay.
    if let (Some(mode), Some(delay)) = (strap(7, 2, 2), strap(4, 0, 8)) {
        let data = mode == 2;
        if dram
            && data
            && let Some(v) = strap(7, 5, 1)
        {
            set(0x978, 1 << 8, v << 8);
        }
        let value = if mode == 0 { delay * 0x0101_0101 } else { 0 };
        set(0x698, u32::MAX, value);
        set(0x69c, u32::MAX, value);
        // With 0 stock writes these bytes for the reference PLL only.
        if delay != 0 || !dram {
            set(0x694, 0xff00_ff00, delay * 0x0100_0100);
        }
        // Without data training boards differ in bit 30, so it has no rule.
        if data {
            set(0x824, 0x7400_0000, 0x7400_0000);
        } else {
            set(0x824, 0x3400_0000, 0);
        }
        let low = u32::from(!(data && dram));
        if pascal {
            set(0x824, 2, low << 1);
        } else {
            set(0x824, 3, if data { 0 } else { 3 });
            set(0x978, 1 << 6, u32::from(data) << 6);
        }
        set(0x830, 1, low);
        let (word, pair) = match mode {
            2 => (0x4_000f, 0x2404_0000),
            1 => (0xb, 0x1800_0000),
            _ => (0x200f, 0x0800_0000),
        };
        set(0x978, 0x4_600f, word);
        set(0x910, 0x3c04_0000, pair);
        set(0x914, 0x3c04_0000, pair);
    }

    for (offset, value, scripts, slots) in [
        (0x65c, row(0x11, 2, 2), &used.scripts[0], 3),
        (0x8e0, row(0x13, 0, 2), &used.scripts[1], 2),
    ] {
        if let Some(slot) = value.and_then(|value| scripts.slot(value, slots)) {
            set(offset, 0xff, slot * 0x11);
        }
    }
}

/// The two memory voltage lines of the GPIO table: FBVDDQ (function 0x18, strap byte 2 bit 2) and FBVREF (0x2e,
/// bit 3). A set bit selects the "off" state of the line. Stock leaves FBVDDQ alone if all used rows have the same
/// bit, and FBVREF if no row has the bit set. Only Pascal copies the FBVDDQ bit to the setting that the switch uses
/// (`_nv044294rm`): on Maxwell this setting stays 0 and each switch selects "on". The level in volts is not in the VBIOS.
/// A board without a line gets no word for it.
pub(super) fn voltage_lines<R: FnMut(u32) -> Option<u32>>(
    image: &mut VbiosImage<R>,
    own: &Entries,
    used: &Used,
    kind: Kind,
) -> Result<[Option<Word>; 2], VbiosError> {
    let mut lines = [None; 2];
    let wanted = [
        (0x18, 2, used.fbvddq_differs()),
        (0x2e, 3, used.set.strap[2] & 8 != 0),
    ];
    if !wanted.iter().any(|line| line.2) {
        return Ok(lines);
    }
    let dcb = image.u16(0x36)?;
    if dcb == 0 {
        return Ok(lines);
    }
    let dcb = image.relocate(dcb.into())?;
    if !matches!(image.u8(dcb)?, 0x40 | 0x41)
        || image.u8(dcb + 1)? < 23
        || image.u32(dcb + 6)? != rom_dcb::DCB_SIGNATURE
    {
        return Err(VbiosError::Version);
    }
    let pointer = image.u16(dcb + 10)?;
    let Some(table) = (match pointer {
        0 => None,
        _ => if_present(image.relocate(pointer.into()))?,
    }) else {
        return Ok(lines);
    };
    let [version, header_size, count, entry_size]: [u8; 4] = image.bytes(table)?;
    let fits = match version {
        0x40 => entry_size >= 4,
        0x41 => entry_size >= 5,
        _ => false,
    };
    if header_size < 4 || !fits {
        return Err(VbiosError::Version);
    }
    for index in 0..u32::from(count) {
        let at = table + u32::from(header_size) + index * u32::from(entry_size);
        let word = image.u32(at)?;
        let entry = match version {
            0x40 => DcbGpioEntry::decode_v40(word),
            _ => DcbGpioEntry::decode_v41(word, image.u8(at + 4)?.into()),
        };
        let Some(entry) = entry.filter(|entry| entry.pin != u8::MAX) else {
            continue;
        };
        for (line, (function, bit, switches)) in lines.iter_mut().zip(wanted) {
            if !switches || line.is_some() || entry.function != function {
                continue;
            }
            let fixed = function == 0x18 && matches!(kind, Kind::Maxwell);
            let (data, enable) = match own.strap[2] >> bit & 1 {
                1 if !fixed => (entry.off_data, entry.off_enable),
                _ => (entry.on_data, entry.on_enable),
            };
            *line = Some(Word {
                address: 0xd610 + 4 * u32::from(entry.pin),
                mask: 0x3000,
                value: u32::from(enable ^ 1) << 13 | u32::from(data) << 12,
            });
        }
    }
    Ok(lines)
}

#[cfg(test)]
#[path = "control_tests.rs"]
mod tests;
