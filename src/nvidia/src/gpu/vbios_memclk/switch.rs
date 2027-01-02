//! The steps of a memory clock switch of a GM107, GP102, GP104, GP106 or GP107 board, in the order in which stock
//! 580.178.04 builds them: register writes, waits, polls and a few operations of its script. The rules are those of
//! `memorder.py` of vbios-lab, and the tests expect what stock built. This is a calculator: it writes no register.
//! The caller gives the register values that the card has before the switch.
//!
//! Only the parts that a compared script of stock runs are here. A board or a card that needs another part is refused.
//! The values that come from the VBIOS are the words of [`memory_clock_words`](super::memory_clock_words).

use super::super::chip_arch::BootId;
use super::super::rom_bit::BitTokenId;
use super::super::vbios_image::{VbiosError, VbiosImage};
use super::control::{Entries, Used};
use super::{clock_row, words_of, MemClockWords, Refusal, Source, Word};
use SwitchRefusal as No;

/// Room for the registers that one switch reads or computes.
const MAX_REGISTERS: usize = 160;

/// Bits of the board flags (stock `_nv045275rm`) that the switch tests.
const MR4_VENDOR: u32 = 0x400;
const EDC: u32 = 0x8000;
const EDC_REPLAY: u32 = 0x1_0000;
const MR4_ALWAYS: u32 = 0x4_0000;
const COMMANDS_BEFORE_START: u32 = 0x40_0000;
const TRAINING_VENDOR: u32 = 0x80_2000;
const COMMANDS_AFTER_START: u32 = 0x500_0000;
const COMMANDS_LONG: u32 = 0x400_0000;

/// The delay taps of 0x..824. Strap byte 3 bits 7:4 each turn one of four off (stock `_nv020539rm`).
const TAPS: u32 = 0x8008_07e0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Write {
        address: u32,
        value: u32,
    },
    Delay {
        ns: u32,
    },
    /// Stock `op13`.
    Wait {
        ns: u32,
    },
    /// Until `register & mask == value`.
    Poll {
        address: u32,
        mask: u32,
        value: u32,
        timeout_ns: u32,
    },
    Op0b(u32),
    Op16,
    /// Stock `op20`: stops the frame buffer, or starts it.
    Op20 {
        stop: bool,
    },
    Op22(u32),
    Op34(u32),
}

/// What the driver knows that is not in the VBIOS and not in a register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct State {
    /// The frame buffer partitions that are on.
    pub fbp_mask: u32,
    /// The training patterns were loaded since the last switch.
    pub trained: bool,
    /// The clock of the last load of training patterns.
    pub last_train_khz: u32,
    /// An extra training round is not done yet.
    pub retrain_once: bool,
    /// Bits 7:4 of 0x..65c and the memory clock when the driver filled the script slots. A clock of 0: it was not read.
    /// The slots of the second script list (0x..8e0) do not depend on the state at load.
    pub slot_at_load: u32,
    pub load_mhz: u32,
    /// The registry values `RMFBTrainingCMOS`, `RMFBTrainingCML` and `RmIsoHubMCLKSwitch`.
    pub train_config_dll: u32,
    pub train_config_data: u32,
    pub stop_delay_us: u32,
    /// The value of 0x17e298 in the mode with four data bits per clock (GDDR5X).
    pub fast_l2: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchRefusal {
    Words(Refusal), // `memory_clock_words` refuses
    Chip,
    MemoryEntries,         // not one Memory Information Table entry for the strap
    BoardData(VbiosError), // no BIT 'i' token, or a field of the memory entry is missing
    ShortEntries, // the clock row, its strap entry or its timing entry is shorter than on the compared boards
    Word(u32),    // the words have no value for this register
    Register(u32), // the reader does not have this register
    RegisterRoom,
    ClockSource, // 0x1373f4 names no PLL
    Partitions,  // the mask of partitions is empty, or has a partition that is not one of 0 to 15
    ScriptSlot,  // no script slot for the clock row

    // stock divergence SD-5505: what follows is in stock, but no compared script of stock shows it.
    StopDelay,
    TrainingOverride,
    VendorSequence,
    ReferenceDivider, // in 0x132040
    DramPllPowerUp,
    PllBit4, // bit 4 of 0x132020
    SpreadOff,
    VoltagePulse, // header byte 6 bit 2 without an FBVDDQ line that changes, or the line alone
    SettleDefault, // a settle time of 0 in the clock table header
    HubFlush,
    ModeRegisterBits, // MR1 bits 5:4 or 3:2 not in use, or bits 1:0 in use
    StrapByte1,
    StrapByte3,
    Edc, // EDC or four data bits per clock on a board type that no script shows with it
    TrainingKind,
    ExtraTraining,
    ShortTrainingPatterns,
    NoOneShot,          // bit 4 of strap byte 8 without the DRAM PLL
    MemoryState,        // bit 23 of 0x..978 or bit 22 of 0x..200
    UnflaggedBits(u32), // no row uses the field, and the register does not hold what stock writes
    UnseenWrite(u32),   // a write that no script of stock shows
}

impl From<Refusal> for SwitchRefusal {
    fn from(refusal: Refusal) -> Self {
        Self::Words(refusal)
    }
}

#[derive(Clone, Copy)]
struct Register {
    address: u32,
    /// What the card has, and what the script has computed.
    old: Option<u32>,
    now: Option<u32>,
}

/// The room of one call. The caller owns it, so that no copy or fill of it becomes `memcpy` or `memset` here.
pub struct Room {
    words: MemClockWords,
    own: Entries,
    used: Used,
    registers: [Register; MAX_REGISTERS],
}

impl Room {
    pub const EMPTY: Self = Self {
        words: MemClockWords::EMPTY,
        own: Entries::EMPTY,
        used: Used::EMPTY,
        registers: [Register {
            address: 0,
            old: None,
            now: None,
        }; MAX_REGISTERS],
    };
}

/// Stock `_nv045275rm`, the bits that the switch tests. `d0`, `b4` and `w5` are bytes 0 to 6 of the memory entry,
/// `edc` is byte 0x25 of BIT 'i'.
fn board_flags(d0: u32, b4: u8, w5: u16, edc: u8) -> u32 {
    let vendor = d0 >> 12 & 0xf;
    let mut flags = 0;
    let mut set = |condition, flag| {
        if condition {
            flags |= flag;
        }
    };
    set(d0 >> 28 & 1 != 0, MR4_VENDOR);
    if vendor == 6 {
        set(d0 >> 27 & 1 != 0, 0x2000);
        set(d0 >> 30 & 1 != 0, COMMANDS_BEFORE_START);
        set(d0 >> 31 != 0, 0x80_0000);
        let code = d0 >> 20 & 0xf == 4;
        set(code && w5 >> 13 & 1 != 0, 0x100_0000);
        set(code && b4 >> 5 & 1 != 0, COMMANDS_LONG);
    }
    set(edc & 0x40 != 0, EDC);
    set(edc & 0xc0 == 0xc0, EDC_REPLAY);
    set(matches!(vendor, 2 | 3 | 8 | 15), MR4_ALWAYS);
    flags
}

/// One pass over the script. The first pass drops the steps and finds each refusal.
///
/// A register number below 0x2000 is an offset from the FBPA broadcast base, another one is an address.
struct Builder<'a> {
    read: &'a mut dyn FnMut(u32) -> Option<u32>,
    emit: &'a mut dyn FnMut(Step),
    live: bool,
    refused: Option<SwitchRefusal>,
    words: &'a MemClockWords,
    registers: &'a mut [Register; MAX_REGISTERS],
    /// The number of registers in use.
    len: usize,
    own: &'a Entries,
    used: &'a Used,
    state: &'a State,
    source: &'a Source,
    chip: u32,
    mhz: u32,
    flags: u32,
    /// Bits 7:0 of 0x..65c.
    slots: u32,
    /// Micron GDDR5 on Pascal with 5 in bits 23:20 of the memory entry (stock `_nv045277rm`).
    early_348: bool,
    /// Clock table header: byte 6 bit 2 is the pulse of 0x100750, byte 7 the voltage settle time.
    pulse: bool,
    settle_us: u32,
    /// The DRAM PLL gives the present clock.
    from_dram: bool,
}

/// Gives the steps of the switch to `mhz` for a board whose strap field holds `strap`, in order, to `emit`.
/// `registers` gives the value that a register has before the switch; it is asked once for each one. A refusal comes
/// before the first step.
pub fn memory_switch_steps<R: FnMut(u32) -> Option<u32>>(
    image: &mut VbiosImage<R>,
    chip: BootId,
    (strap, mhz): (u32, u32),
    state: &State,
    registers: &mut dyn FnMut(u32) -> Option<u32>,
    room: &mut Room,
    emit: &mut dyn FnMut(Step),
) -> Result<(), SwitchRefusal> {
    if !matches!(chip.chip_id, 0x117 | 0x132 | 0x134 | 0x136 | 0x137) {
        return Err(No::Chip);
    }
    let Room {
        words,
        own,
        used,
        registers: room,
    } = room;
    own.clear();
    used.clear();
    let source = words_of(image, chip, (strap, mhz), (own, used), words)?;
    // The words leave out a field that the entry does not have, and the steps would then keep the value of the card.
    let sizes = match chip.chip_id {
        0x117 => (19, 11, 51),
        _ => (20, 11, 64),
    };
    if !own.hold(sizes) {
        return Err(No::ShortEntries);
    }

    let info = source.config.info.ok_or(No::MemoryEntries)?;
    if info.more {
        return Err(No::MemoryEntries);
    }
    if info.limit.is_none() {
        return Err(No::BoardData(VbiosError::Version));
    }
    let d0 = image.u32(info.at).map_err(Refusal::Image)?;
    let b4 = image.u8(info.at + 4).map_err(Refusal::Image)?;
    let w5 = image.u16(info.at + 5).map_err(Refusal::Image)?;
    let token = image.token(BitTokenId::InternalUse, 1..=2, 0x26);
    let token = token.map_err(No::BoardData)?;
    let edc = image.u8(token.at + 0x25).map_err(Refusal::Image)?;
    let header6 = image.u8(source.clock.at + 6).map_err(Refusal::Image)?;
    let header7 = image.u8(source.clock.at + 7).map_err(Refusal::Image)?;

    // The script of the clock at load keeps its slot. Above all rows is the row that a clock of 0 ends at.
    let load = match state.load_mhz {
        0 => u32::MAX,
        load => load,
    };
    let row = clock_row(image, source.clock, load)?;
    let first = image.u8(row + 0x11).map_err(Refusal::Image)? >> 2 & 3;
    let script = u32::from(own.row[17] >> 2 & 3);
    let slot = used.scripts[0].slot_from(script, 3, (first, state.slot_at_load));
    let slot = slot.ok_or(No::ScriptSlot)?;

    let pascal_micron = chip.chip_id != 0x117 && d0 >> 12 & 0xf == 15;
    let mut builder = Builder {
        read: registers,
        emit,
        live: false,
        refused: None,
        words,
        registers: room,
        len: 0,
        own,
        used,
        state,
        source: &source,
        chip: chip.chip_id,
        mhz,
        flags: board_flags(d0, b4, w5, edc),
        slots: slot * 0x11,
        early_348: pascal_micron && !source.config.gddr5x && d0 >> 20 & 0xf == 5,
        pulse: header6 & 4 != 0,
        settle_us: header7.into(),
        from_dram: false,
    };
    builder.not_recorded(info.mr1_high_shift());
    // The first pass drops the steps, the second one gives them.
    for live in [false, true] {
        if let Some(refusal) = builder.refused {
            return Err(refusal);
        }
        for register in builder.registers.iter_mut() {
            register.now = None;
        }
        builder.live = live;
        builder.script();
    }
    Ok(())
}

impl Builder<'_> {
    fn refuse_if(&mut self, condition: bool, refusal: SwitchRefusal) {
        if condition {
            self.refused.get_or_insert(refusal);
        }
    }

    fn maxwell(&self) -> bool {
        self.chip == 0x117
    }

    fn gddr5x(&self) -> bool {
        self.source.config.gddr5x
    }

    /// The DRAM PLL gives the target clock.
    fn dram(&self) -> bool {
        self.source.dram
    }

    /// Bits 3:2 of strap byte 7: 2 is training with data.
    fn kind(&self) -> u8 {
        self.own.strap[7] >> 2 & 3
    }

    /// Bit 7 of row byte 17: four data bits per clock.
    fn fast(&self) -> bool {
        self.own.row[17] & 0x80 != 0
    }

    /// What the image and the driver state already show to be a part that no script of stock shows.
    /// `mr1_high` is the shift of the MR1 bits 5:4 in timing byte 46.
    fn not_recorded(&mut self, mr1_high: u32) {
        let (strap, any) = (&self.own.strap, &self.used.set);
        let has = |flag| self.flags & flag != 0;
        let (maxwell, gddr5x, dram) = (self.maxwell(), self.gddr5x(), self.dram());
        let training = self.flags & TRAINING_VENDOR;
        let overrides = self.state.train_config_dll | self.state.train_config_data;
        let vendor = has(MR4_VENDOR | COMMANDS_BEFORE_START)
            || training != 0 && training != TRAINING_VENDOR
            || !gddr5x && self.mhz > 2499 && has(COMMANDS_AFTER_START) && has(COMMANDS_LONG);
        let divider = !dram && (strap[2] & 0x40 != 0 || strap[7] & 0x10 != 0);
        let pulse = self.pulse != self.source.lines[0].is_some();
        // MR1 bits 5:4 and 3:2 are in use on each board, bits 1:0 on none. Stock `_nv000298rm` keeps bits 2:0 of byte
        // 46, and `_nv045883rm` tests all three for the use flag. Only the lower two go to MR1.
        let mr1 = any.timing[46];
        let mode = mr1 >> mr1_high & 3 == 0 || mr1 & 7 == 0 || any.timing[47] & 3 != 0;
        let edc = has(EDC) && (gddr5x || maxwell || !has(EDC_REPLAY))
            || gddr5x && maxwell
            || self.fast() && !gddr5x;
        let byte1 = any.strap[1] & 0x83 != 0;
        let byte3 = strap[3] >> 4 == 0;
        let extra = self.kind() == 2 && strap[7] & 0x20 != 0 && self.state.retrain_once;
        let patterns = self.kind() != 2 && self.own.row[8] & 0x10 != 0;
        let one_shot = strap[8] & 0x10 != 0 && !dram;
        let kind = self.kind() == 3;

        self.refuse_if(self.state.stop_delay_us != 0, No::StopDelay);
        self.refuse_if(overrides != 0, No::TrainingOverride);
        self.refuse_if(vendor, No::VendorSequence);
        self.refuse_if(divider, No::ReferenceDivider);
        self.refuse_if(pulse, No::VoltagePulse);
        self.refuse_if(mode, No::ModeRegisterBits);
        self.refuse_if(byte1, No::StrapByte1);
        self.refuse_if(byte3, No::StrapByte3);
        self.refuse_if(edc, No::Edc);
        self.refuse_if(kind, No::TrainingKind);
        self.refuse_if(extra, No::ExtraTraining);
        self.refuse_if(patterns, No::ShortTrainingPatterns);
        self.refuse_if(one_shot, No::NoOneShot);
    }

    fn at(&self, register: u32) -> u32 {
        match register {
            0..0x2000 if self.maxwell() => 0x10_f000 + register,
            0..0x2000 => 0x9a_0000 + register,
            _ => register,
        }
    }

    /// A register of one partition.
    fn partition(&self, index: u32, offset: u32) -> u32 {
        match self.maxwell() {
            true => 0x11_0000 + index * 0x1000 + offset,
            false => 0x90_0000 + index * 0x4000 + offset,
        }
    }

    /// The entry of a register, a new one if there is none.
    fn entry(&mut self, register: u32) -> Option<&mut Register> {
        let (address, len) = (self.at(register), self.len);
        let mut known = self.registers.iter().take(len);
        let index = known.position(|entry| entry.address == address);
        if index.is_none() {
            self.refuse_if(len == MAX_REGISTERS, No::RegisterRoom);
            let new = self.registers.get_mut(len)?;
            (new.address, new.old, new.now) = (address, None, None);
            self.len = len + 1;
        }
        self.registers.get_mut(index.unwrap_or(len))
    }

    /// The value that the card has. Stock reads 0x..200, 300, 330 and 338 from the first partition.
    fn old(&mut self, register: u32) -> u32 {
        if let Some(value) = self.entry(register).and_then(|entry| entry.old) {
            return value;
        }
        if self.refused.is_some() {
            return 0;
        }
        let from = match register {
            0x200 | 0x300 | 0x330 | 0x338 => self.partition(0, register),
            _ => self.at(register),
        };
        let value = (self.read)(from);
        self.refuse_if(value.is_none(), No::Register(from));
        if let Some(entry) = self.entry(register) {
            entry.old = value;
        }
        value.unwrap_or(0)
    }

    /// The value that the script has computed, else the one of the card.
    fn now(&mut self, register: u32) -> u32 {
        let computed = self.entry(register).and_then(|entry| entry.now);
        computed.unwrap_or_else(|| self.old(register))
    }

    fn keep(&mut self, register: u32, value: u32) {
        if let Some(entry) = self.entry(register) {
            entry.now = Some(value);
        }
    }

    fn word(&self, register: u32) -> Option<Word> {
        let address = self.at(register);
        let mut words = self.words.words().iter();
        words.find(|word| word.address == address).copied()
    }

    /// `value` with the bits of `mask` that the words give for the register.
    fn apply(&self, value: u32, register: u32, mask: u32) -> u32 {
        self.word(register).map_or(value, |word| {
            value & !(word.mask & mask) | word.value & mask
        })
    }

    /// The present value with the bits of `mask` of the word.
    fn applied(&mut self, register: u32, mask: u32) -> u32 {
        let value = self.now(register);
        self.apply(value, register, mask)
    }

    /// The value of a word. A register without a word is a refusal.
    fn value(&mut self, register: u32) -> u32 {
        let word = self.word(register);
        self.refuse_if(word.is_none(), No::Word(self.at(register)));
        word.map_or(0, |word| word.value)
    }

    /// Bits that the words give only if a row of the board uses the field. No compared script shows a board without
    /// such a row, so it is refused if its register does not already hold `stock`, the value of an unused field.
    fn unflagged(&mut self, register: u32, mask: u32, stock: u32) {
        let word = self.word(register);
        let flagged = word.is_some_and(|word| word.mask & mask != 0);
        let differs = self.now(register) & mask != stock;
        self.refuse_if(!flagged && differs, No::UnflaggedBits(self.at(register)));
    }

    // ---- steps

    fn step(&mut self, step: Step) {
        if self.live {
            (self.emit)(step);
        }
    }

    fn steps(&mut self, steps: &[Step]) {
        for &step in steps {
            self.step(step);
        }
    }

    /// A write that the later steps do not see.
    fn put(&mut self, register: u32, value: u32) {
        let address = self.at(register);
        self.step(Step::Write { address, value });
    }

    fn write(&mut self, register: u32, value: u32) {
        self.put(register, value);
        self.keep(register, value);
    }

    fn writes(&mut self, writes: &[(u32, u32)]) {
        for &(register, value) in writes {
            self.write(register, value);
        }
    }

    /// Stock writes the value only if it differs from `old`.
    fn update_from(&mut self, register: u32, value: u32, old: u32) {
        if value != old {
            self.put(register, value);
        }
        self.keep(register, value);
    }

    fn update(&mut self, register: u32, value: u32) {
        let old = self.now(register);
        self.update_from(register, value, old);
    }

    /// Updates the present value: the bits of `clear` off, then those of `set` on.
    fn change(&mut self, register: u32, clear: u32, set: u32) {
        let value = self.now(register) & !clear | set;
        self.update(register, value);
    }

    /// As [`change`](Self::change), but writes in any case.
    fn rewrite(&mut self, register: u32, clear: u32, set: u32) {
        let value = self.now(register) & !clear | set;
        self.write(register, value);
    }

    /// Updates the present value with the bits of `mask` of the word, for each of these.
    fn edits(&mut self, edits: &[(u32, u32)]) {
        for &(register, mask) in edits {
            let value = self.applied(register, mask);
            self.update(register, value);
        }
    }

    /// As [`edits`](Self::edits) for one register, but writes in any case.
    fn load(&mut self, register: u32, mask: u32) {
        let value = self.applied(register, mask);
        self.write(register, value);
    }

    /// Updates each of these registers to its whole word.
    fn copies(&mut self, registers: &[u32]) {
        for &register in registers {
            let value = self.value(register);
            self.update(register, value);
        }
    }

    fn poll(&mut self, address: u32, mask: u32, value: u32, timeout_us: u32) {
        let timeout_ns = timeout_us * 1000;
        self.step(Step::Poll {
            address,
            mask,
            value,
            timeout_ns,
        });
    }

    /// A poll for each partition that is on.
    fn poll_training(&mut self) {
        let mask = self.state.fbp_mask;
        self.refuse_if(mask == 0 || mask >> 16 != 0, No::Partitions);
        for index in 0..16 {
            if mask >> index & 1 != 0 {
                self.poll(self.partition(index, 0x974), 0xf, 0, 500);
            }
        }
    }

    /// 0x..910 and 0x..914, the training control.
    fn training_control(&mut self, value: u32) {
        self.writes(&[(0x910, value), (0x914, value)]);
    }

    fn script(&mut self) {
        let mux = self.old(0x13_73f4) & 3;
        self.refuse_if(mux != 1 && mux != 2, No::ClockSource);
        self.from_dram = mux == 2;
        // Each script of a Pascal board has bit 23 of 0x..978 set, each one of a GM107 has it clear.
        let memory = self.old(0x978) & 0x80_0000 != 0;
        self.refuse_if(memory == self.maxwell(), No::MemoryState);
        // Stock `_nv020814rm` sets this bit outside the script, before the first step.
        let value = self.old(0x808);
        self.keep(0x808, value | 0x4000_0000);

        let bit11 = self.stop_framebuffer();
        self.self_refresh_in();
        self.prepare_clock();
        self.switch_clock();
        self.after_clock();
        self.timing();
        self.self_refresh_out();
        self.after_refresh();
        self.mode_registers();
        self.restore();
        self.training();
        self.start_framebuffer(bit11);
    }

    /// A memory voltage line. `true` if it changes.
    fn line(&mut self, line: Option<Word>, settle_ns: u32) -> bool {
        let Some(line) = line else {
            return false;
        };
        let old = self.now(line.address);
        let value = old & !line.mask | line.value;
        if value != old {
            self.put(line.address, value);
            // Applies the GPIO change.
            self.write(0x00_d604, 1);
            if settle_ns != 0 {
                self.step(Step::Delay { ns: settle_ns });
            }
        }
        self.keep(line.address, value);
        value != old
    }

    /// The two MR1 values of stock `_nv044286rm`: the one before self refresh and the final one. Also the present one.
    fn mode_register_1(&mut self) -> (u32, u32, u32) {
        let current = self.old(0x330) | 0x10_0000;
        let bits = self.value(0x330);
        let (high, mid) = (bits & 0x30, bits & 0xc);
        let mut first = current;
        if high != 0x30 {
            first = first & !0x30 | high;
        }
        if mid != 0 {
            first = first & !0xc | mid;
        }
        // Bit 7: GDDR5 can turn it off early, but not on.
        if !self.gddr5x() {
            first &= self.apply(first, 0x330, 0x80) | !0x80;
        }
        let last = self.apply(current & !0x3c | high | mid, 0x330, 0x80);
        (current, first, last)
    }

    /// Stops the frame buffer. Gives bit 11 of 0x..200 for the start.
    fn stop_framebuffer(&mut self) -> u32 {
        use Step::{Op0b, Op20, Op22, Op34};
        self.steps(match self.maxwell() {
            true => &[
                Op0b(0x62_c040),
                Op22(0xa),
                Op0b(0x61_6340),
                Op22(0xb),
                Op34(0xc),
            ],
            false => &[Op34(0xa)],
        });
        self.step(Op20 { stop: true });

        let (current, first, _) = self.mode_register_1();
        self.update_from(0x330, first, current);
        if self.own.strap[2] & 8 == 0 {
            self.line(self.source.lines[1], 20_000);
        }
        let value = self.now(0x200);
        let bit11 = self.apply(value, 0x200, 0x800) & 0x800;
        self.keep(0x200, value);
        self.change(0x200, 0x800, 0);
        // EDC replay off.
        self.change(0x200, 0x2000_0000, 0);
        // Periodic training off.
        let value = self.old(0x914) & 0x3e9c_ffff | 0xc_0000;
        self.training_control(value);
        bit11
    }

    fn self_refresh_in(&mut self) {
        self.write(0x210, 0); // refresh off
        self.step(Step::Delay { ns: 1000 });
        self.write(0x310, 1);
        self.step(Step::Delay { ns: 1000 });

        let before = self.old(0x348);
        let off = self.own.strap[1] & 0x40 == 0 && self.used.set.strap[1] & 0x40 != 0;
        let start = if self.early_348 && off {
            before & !8
        } else {
            before
        };
        let value = self.apply(start & !0x200, 0x348, 0x100);
        self.keep(0x348, start);
        if value != before {
            self.put(0x348, value);
        }

        // Self refresh entry.
        let value = self.now(0x200);
        self.put(0x200, value | 0x8000_0000);
        self.write(0x314, 1);
        self.write(0x200, value & !0x8000_0000);
        self.writes(&[(0x90, 0x61), (0x90, 0xc000_007f)]);
        self.step(Step::Delay { ns: 1000 });
        self.writes(&[(0x698, 0), (0x69c, 0)]);
    }

    /// The bits of 0x..824 that depend on the kind of training (stock `_nv045937rm`, `_nv045936rm` on GM107).
    /// `second` is the step after the delay taps, `arrival` the one at the new clock.
    fn merge_824(&mut self, mut value: u32, second: bool, arrival: bool) -> u32 {
        let word = self.value(0x824);
        // The bits that the training kind and the strap give, those of the strap alone, and of the kind alone.
        let (all, strap, short) = if self.maxwell() {
            (0x7700_6003, 0x0300_6003, 0x3400_0000)
        } else {
            value = value & !2 | if arrival { word & 2 } else { 2 };
            (0x7700_0000, 0x0300_0000, 0x7400_0000)
        };
        if !second {
            return value | word & all;
        }
        value &= word | !strap;
        if self.kind() != 2 {
            value &= !short;
        }
        value
    }

    /// Row byte 17 bits 4 and 5 (stock `_nv045908rm`).
    fn byte_delays(&mut self) {
        self.load(0x1f38, 0x1_0000);
        self.load(0x1f34, 0x1_0000);
        self.load(0xd34, 0x8800_0000);
    }

    fn prepare_clock(&mut self) {
        let mut value = self.old(0x824);
        self.keep(0x824, value);
        if self.maxwell() {
            let tapped = self.apply(value | 0x3_0000, 0x824, TAPS);
            let value = self.merge_824(tapped, true, false);
            self.edits(&[(0xd40, 0x20)]);
            self.update(0x824, value & !8);
            return;
        }
        // Delay line setup from row byte 17 bits 4 and 5, inverted for the reference PLL.
        let bits = u32::from(self.own.row[17] >> 4 & 3);
        value |= (if self.dram() { bits } else { bits ^ 3 }) << 16;
        self.update(0x824, value);
        if !self.dram() {
            self.byte_delays();
        }
        // All delay taps on.
        value = self.merge_824(value | 0x8008_07e0, false, false);
        self.update(0x824, value);
        if !self.dram() {
            value = self.apply(value, 0x824, TAPS);
        }
        value = self.merge_824(value, true, false);
        self.edits(&[(0xd40, 0x20)]);
        self.update(0x824, value & !8 | 0x4_0000);
    }

    fn switch_clock(&mut self) {
        let dram = self.dram();
        if self.from_dram {
            if !dram {
                self.leave_dram_pll();
            }
            if self.used.fbvddq_differs() {
                self.voltage();
            }
            if dram {
                self.stay_dram_pll();
            }
        } else {
            if !dram {
                self.pll_source();
                self.reference_mux(false);
            }
            self.voltage();
            if dram {
                self.enter_dram_pll();
            }
        }
    }

    fn voltage(&mut self) {
        if self.line(self.source.lines[0], 0) {
            self.refuse_if(self.settle_us == 0, No::SettleDefault);
            let ns = self.settle_us * 1000;
            self.step(Step::Delay { ns });
        }
        if self.pulse {
            // Stock `_nv045557rm`.
            let value = self.old(0x10_0750);
            self.writes(&[(0x10_0750, value | 8), (0x10_0750, value & !8)]);
        }
    }

    /// Stock `_nv012780rm`: moves the memory clock mux (0x1373f4) away and programs the PLLs.
    fn pll_source(&mut self) {
        const MUX: u32 = 0x13_73f4;
        let mut start = self.now(MUX);
        let bypass = if self.from_dram {
            self.change(MUX, 0, 0x1100);
            start |= 0x1100;
            start
        } else {
            start | 0x1_0000
        };
        self.update_from(MUX, bypass | 0x10, start);
        self.change(MUX, 3, 0x10);
        let away = bypass & 0xffff_ffec;
        self.write(MUX, away);
        let (before, new) = if self.dram() {
            self.reference_pll_if_needed();
            let ready = bypass & 0xfffe_ffec;
            self.update_from(MUX, ready, away);
            self.dram_pll();
            (ready, ready | 0x1100)
        } else {
            self.dram_pll_off();
            self.reference_pll_if_needed();
            (away, away | 0x1_0100)
        };
        self.update_from(MUX, new, before);
        self.change(MUX, 0, 0x10);
    }

    /// GM107 turns the DRAM PLL off by bit 0 of 0x132000, Pascal by bit 1 (stock `_nv020714rm`).
    fn dram_pll_off(&mut self) {
        let value = self.old(0x13_2000);
        if self.maxwell() {
            if value & 1 != 0 {
                self.write(0x13_2000, value & !1);
            }
        } else if value & 2 == 0 {
            self.writes(&[(0x13_2000, value & !1), (0x13_2000, value & !1 | 2)]);
        }
    }

    /// Stock `_nv012781rm`: the mux runs from the new PLL, then the bypass goes off.
    fn mux_done(&mut self) {
        let value = self.now(0x13_73f4);
        let (select, keep) = if self.dram() {
            (2, 0xffff_eefc)
        } else {
            (1, 0xfffe_fffc)
        };
        self.writes(&[
            (0x13_73f4, value & !3 | select),
            (0x13_73f4, value & keep | select),
        ]);
    }

    /// Stock leaves the reference PLL as it is if it has the target settings, which it reads at 0x131c24 to 0x131c34
    /// (`_nv020072rm`).
    fn reference_pll_if_needed(&mut self) {
        let mut same = true;
        for (at, register) in [
            (0x13_1c24, 0x13_2024),
            (0x13_1c30, 0x13_2030),
            (0x13_1c34, 0x13_2034),
        ] {
            let value = self.value(register);
            same &= self.old(at) == value;
        }
        // Bit 9 is the spread switch. GM107 has no word for it, as it has no 0x13202c.
        same &= self.old(0x13_1c2c) & 0x200 == u32::from(self.own.row[17] & 1) << 9;
        if !same {
            self.reference_pll();
        }
    }

    /// Stock `_nv020853rm`.
    fn reference_pll(&mut self) {
        let control = self.old(0x13_2020);
        let lock = self.old(0x13_2028);
        let off = control & !5;
        self.update_from(0x13_2020, off, control);
        self.write(0x13_7320, 0);
        self.edits(&[(0x13_2030, !0), (0x13_2034, !0), (0x13_2024, !0)]);
        // Pascal has the spread switch in 0x13202c.
        let mut spread_off = 0;
        if !self.maxwell() {
            let old = self.old(0x13_202c);
            spread_off = (old | 0x100) & !0x200;
            self.update_from(0x13_202c, spread_off, old);
        }
        let detector = lock & 0xfff3_ffff | 0x8_0000;
        self.write(0x13_2028, detector);
        let on = off | 1;
        self.write(0x13_2020, on);
        self.refuse_if(on & 0x10 != 0, No::PllBit4);
        self.poll(0x13_7390, 0x2_0000, 0x2_0000, 64);
        if !self.maxwell() {
            self.refuse_if(self.own.row[17] & 1 == 0, No::SpreadOff);
            self.write(0x13_202c, spread_off | 0x200);
        }
        self.write(0x13_2028, detector & !0xc_0000 | lock & 0xc_0000);
    }

    /// Stock `_nv020830rm`.
    fn dram_pll(&mut self) {
        let mut value = self.old(0x13_2000) | 0x8000_0000;
        if !self.from_dram {
            // Stock clears this bit with a CPU write while it builds the script.
            value &= !2;
        }
        self.refuse_if(value & 0x1_0000 == 0, No::DramPllPowerUp);
        value &= !1;
        self.write(0x13_2000, value);
        let old = self.old(0x13_2004);
        let coefficient = self.apply(old, 0x13_2004, 0x103f_ffff) | 0x1_0000;
        self.update_from(0x13_2004, coefficient, old);
        self.write(0x13_2000, value | 1);
        self.poll(0x13_7390, 2, 2, 64);
    }

    /// The divider of strap byte 3 bits 5:4 in 0x1373ec, if the rows of the board differ in bits 7:4.
    fn divider(&mut self, changed_only: bool) {
        if !self.used.divider_differs() {
            return;
        }
        let value = self.applied(0x13_73ec, 0x3_0000);
        if changed_only {
            self.update(0x13_73ec, value);
        } else {
            self.write(0x13_73ec, value);
        }
    }

    /// 0x1373ec, the clock mux and 0x..800 of a switch to the reference PLL.
    fn reference_mux(&mut self, from_dram_pll: bool) {
        self.divider(from_dram_pll);
        self.mux_done();
        let value = self.applied(0x800, 0x30);
        self.update(0x800, if from_dram_pll { value | 4 } else { value });
    }

    /// Base byte 8 bits 3:2 (stock `_nv021171rm`).
    fn pll_830(&self, value: u32) -> u32 {
        value & !0x3_0000 | u32::from(self.own.row[8] >> 2 & 3) << 16
    }

    fn leave_dram_pll(&mut self) {
        self.change(0x808, 0x8_0000, 0);
        self.change(0x200, 0x3800_0000, 0x80_8000);
        self.change(0x800, 0, 4);
        // The clock tree before the PLL change and after it.
        let start = self.now(0x830);
        let value = self.pll_830(start & 0xf0ef_ffff | 0x104_0010) & !0x8000;
        self.update_from(0x830, value, start);
        self.write(0x830, value & 0xf0ff_ffff);
        self.pll_source();
        self.change(0x13_73f0, 2, 1);
        self.reference_mux(true);
        let start = self.now(0x830);
        let value = self.pll_830(start & 0xdf3f_ffff | 0x24_0001) & 0xf0ff_ffff;
        self.update_from(0x830, value, start);
    }

    /// The end of a change with the DRAM PLL as the target: the mux and 0x..800.
    fn run_from_dram_pll(&mut self) {
        self.mux_done();
        let value = self.applied(0x800, 0x30) & 0xffff_ffcb;
        self.update(0x800, value);
    }

    /// The Pascal block after a change to the DRAM PLL.
    fn arrive(&mut self) {
        if self.maxwell() {
            return;
        }
        let old = self.now(0x824);
        let value = self.merge_824(old, false, true);
        self.update(0x824, value);
        self.change(0x808, 0x3f0_0000, 0x2a0_0000);
        self.edits(&[(0x824, TAPS)]);
        self.byte_delays();
        self.step(Step::Wait { ns: 300 });
    }

    fn stay_dram_pll(&mut self) {
        self.rewrite(0x800, 4, 0);
        self.pll_source();
        self.divider(false);
        self.run_from_dram_pll();
        self.arrive();
    }

    fn enter_dram_pll(&mut self) {
        if self.flags & EDC != 0 {
            self.rewrite(0x200, 0, 0x1800_0000);
        }
        self.rewrite(0x800, 4, 0);
        self.rewrite(0x13_73f0, 0, 2);
        self.rewrite(0x830, 0x80_0001, 0x40_8010);
        self.pll_source();
        self.divider(false);
        self.rewrite(0x13_73f0, 1, 2);
        self.run_from_dram_pll();
        self.rewrite(0x808, 0, 0x8_0000);
        self.rewrite(0x200, 0x8000, 0x80_0000);
        self.arrive();
    }

    fn after_clock(&mut self) {
        let strap = &self.own.strap;
        let (dram, maxwell) = (self.dram(), self.maxwell());
        let row_670 = strap[2] >> 7 != 0 && strap[7] & 0x40 != 0;
        let value = self.old(0x65c);
        self.write(0x65c, value & !0xff | self.slots);
        if row_670 {
            let value = self.old(0x670);
            self.write(0x670, value | 0x8000_0000);
        }
        let old = self.old(0x60c);
        if self.kind() != 2 {
            let value = self.value(0x698);
            self.writes(&[(0x698, value), (0x69c, value)]);
        }
        let mut value = old & !0x80;
        if dram {
            value |= u32::from(strap[8] >> 4 & 1) << 7;
        } else {
            self.load(0x694, 0xff00_ff00);
        }
        self.update_from(0x60c, value, old);

        let mut value = self.now(0x824);
        if !dram || maxwell {
            value = self.merge_824(value, false, false);
        }
        value &= !0x3_0000;
        if !maxwell {
            value &= !0x4_0000;
        }
        self.update(0x824, value);
        if !maxwell {
            let ns = if self.chip == 0x137 { 500 } else { 300 };
            self.step(Step::Wait { ns });
        }
        if row_670 {
            self.step(Step::Delay { ns: 10_000 });
            let value = self.old(0x670);
            self.write(0x670, value & !0x8000_0000);
        }
    }

    /// Stock `_nv045800rm`.
    fn timing(&mut self) {
        let maxwell = self.maxwell();
        // 0x..590 is the quad data rate select of GDDR5X. Four data bits per clock set it after the timing.
        let select = self.gddr5x() && !self.fast();
        if select {
            self.edits(&[(0x590, 1 << 17)]);
        }
        self.edits(&[(0x82c, 0x10_0000), (0x830, 0x7000)]);

        let start808 = self.now(0x808);
        let mut n808 = self.apply(start808 & !0x3f0_0000, 0x808, 0x2a0_0000);
        if self.own.row[8] >> 2 & 3 != 0 {
            n808 = self.apply(n808 & !4 | 0x800_0000, 0x808, 0x20);
        }
        if maxwell {
            n808 = self.apply(n808, 0x808, 0x3000_0000);
        }
        let n770 = self.applied(0x10_0770, 0x7);
        let n778 = self.applied(0x10_0778, 0x777);
        let n604 = self.applied(0x604, 0x300);
        let n614 = self.applied(0x614, !0);
        let n610 = self.applied(0x610, !0);

        self.copies(&[0x248, 0x290, 0x294, 0x298, 0x29c]);
        self.copies(&[0x2a0, 0x2a4, 0x2a8, 0x2ac, 0x2cc, 0x2e8]);
        // Stock `_nv045735rm`. The mode of GDDR5X is in bits 0 and 19.
        self.unflagged(0x200, 0x1000, 0x1000);
        let mut value = self.applied(0x200, 0x108_1001);
        if self.gddr5x() {
            value |= 2;
        }
        self.update(0x200, value);
        self.update(0x604, n604);
        self.update(0x614, n614);
        self.update(0x610, n610);
        self.update_from(0x808, n808, start808);
        if let Some(word) = self.word(0x870) {
            self.write(0x870, word.value);
        }
        let flush = (n770 ^ self.old(0x10_0770)) & 4 != 0;
        self.refuse_if(flush, No::HubFlush);
        self.update(0x10_0770, n770);
        self.update(0x10_0778, n778);

        self.unflagged(0x250, 0x3f0, 0);
        self.edits(&[(0x250, 0x3f0), (0x24c, 0x7f00_0000)]);
        self.unflagged(0x224, 0x1f_0000, 0);
        self.edits(&[(0x224, 0x1f_0000)]);
        if !maxwell {
            self.edits(&[(0x1f30, 0xe00), (0xec8, 0x20)]);
        }
        if self.gddr5x() && self.fast() {
            self.edits(&[(0x590, 1 << 17)]);
        }
        self.timing_tail();
    }

    /// Stock `_nv045801rm` after `_nv045800rm`.
    fn timing_tail(&mut self) {
        if !self.maxwell() {
            self.refuse_if(self.word(0x8e0).is_none(), No::ScriptSlot);
            self.load(0x8e0, 0xff);
            // Bit 0 of 0x..390 goes on after self refresh.
            let value = self.value(0x390) & !1;
            self.update(0x390, value);
            self.copies(&[0x394, 0x508]);
            // Each script finds this constant in 0x..b00 already.
            let old = self.old(0xb00);
            let differs = old & 0x8080_ffff | 0x2222_0000 != old;
            self.refuse_if(differs, No::UnseenWrite(self.at(0xb00)));
        }
        if self.flags & EDC != 0 {
            self.edits(&[(0x250, 0xf)]);
        }
        if !self.maxwell() {
            // 0 for a timing entry without dword 16.
            let value = self.word(0x2f4).map_or(0, |word| word.value);
            self.update(0x2f4, value);
        }
        if !self.gddr5x() {
            return;
        }
        // The pads of the data rate.
        let mut value = self.applied(0x82c, 0x8000);
        if !self.fast() {
            value &= !0x20_0000;
        }
        self.update(0x82c, value);
        let old04 = self.old(0xb04);
        self.edits(&[(0xb04, 0xffff_0000)]);
        // Stock compares this one with the value of b04.
        let value = self.applied(0xb14, 0xffff_0000);
        self.update_from(0xb14, value, old04);
        self.edits(&[(0xb08, 0xffff_0000), (0xb18, 0xffff_0000)]);
        self.edits(&[(0x8d0, 0x00ff_00ff)]);
    }

    fn self_refresh_out(&mut self) {
        self.write(0x90, 0x4000_007e);
        self.step(Step::Delay { ns: 2000 });
        // The last one turns refresh on.
        self.writes(&[(0x314, 1), (0x310, 1), (0x210, 0x8000_0000)]);
        if !self.maxwell() {
            // Stock compares with the value before the switch.
            let old = self.old(0x390);
            let value = self.value(0x390);
            self.update_from(0x390, value, old);
        }
    }

    fn after_refresh(&mut self) {
        let old = self.old(0x338);
        let mut value = old & !0xc00;
        if self.dram() {
            if self.own.strap[8] & 0x10 != 0 && self.state.trained {
                self.load_patterns();
            }
            // The words have bits 11:10 set above the clock limit of the memory.
            value = value & !0x20 | self.value(0x338) & 0xc00;
        } else {
            value |= 0x20;
        }
        if !self.maxwell() {
            value = self.apply(value & !0x300, 0x338, 0x100);
        } else if self.dram() {
            // Stock `_nv045941rm`.
            value = value & !0x300 | 0x100;
            let drop = self.now(0x200) & 0x40_0000 != 0;
            self.refuse_if(drop, No::MemoryState);
        }
        self.update_from(0x338, value, old);
        if self.flags & EDC != 0 {
            self.edc_timing();
        }
    }

    /// The first switch after a load of training patterns (stock `_nv044393rm`, `_nv044264rm`).
    fn load_patterns(&mut self) {
        let above = u64::from(self.state.last_train_khz) * 101 / 100;
        if u64::from(self.mhz) * 1000 <= above {
            return;
        }
        self.refuse_if(self.kind() != 2, No::TrainingKind);
        let value = self.now(0x914) & 0x86f1_ffff | 0xa401_0000;
        let timing = self.value(0x294);
        self.put(0x294, timing & 0x3ff_ffff | 0x2400_0000);
        self.training_control(value);
        self.poll_training();
        self.step(Step::Delay { ns: 1000 });
        self.put(0x294, timing);
        self.keep(0x914, value);
    }

    /// Stock `_nv045548rm`.
    fn edc_timing(&mut self) {
        let old = self.old(0x33c);
        let value = self.apply(old, 0x33c, 0x1f0);
        self.update(0x33c, value);
        if self.from_dram {
            if !self.dram() {
                self.update_from(0x33c, value | 0x600, value);
            }
        } else if self.dram() {
            self.refuse_if(old & 0x600 == 0, No::UnseenWrite(self.at(0x33c)));
            self.write(0x33c, value & !0x600);
        }
    }

    /// Stock `_nv045776rm`.
    fn mode_registers(&mut self) {
        let value = self.value(0x300);
        self.write(0x300, value);
        self.edits(&[(0x354, 0x223)]);
        self.step(Step::Delay { ns: 1000 });
        let (_, first, last) = self.mode_register_1();
        if last != first {
            self.put(0x330, last);
            if self.gddr5x() && last & 0x80 != 0 {
                self.step(Step::Wait { ns: 2000 });
            }
        }
        if self.gddr5x() || self.flags & MR4_ALWAYS != 0 {
            // MR4 bits of timing dword 0.
            let field = self.value(0x290) >> 17 & 0x3f;
            self.change(0x340, 0xfc0, field << 6);
        }
        // MR6 / MR7 from strap byte 6, which is a field of GDDR5.
        if !self.gddr5x() && self.used.set.strap[6] != 0 {
            self.edits(&[(0x344, 0xff0)]);
        }
        let old = self.old(0x348);
        let value = self.apply(old & !0x200, 0x348, 0x1cc);
        self.update_from(0x348, value, old);
    }

    fn restore(&mut self) {
        if self.own.strap[2] & 8 != 0 {
            self.line(self.source.lines[1], 20_000);
        }
        // Stock `_nv044698rm`: the end of self refresh.
        let value = self.now(0x200);
        self.put(0x200, value | 0x8000_0000);
        self.writes(&[(0x318, 1), (0x200, value & !0x8000_0000)]);
        self.step(Step::Delay { ns: 1000 });
    }

    /// Stock `_nv044269rm`: the training round after the switch.
    fn training(&mut self) {
        let old = self.old(0x978);
        let mut value = self.apply(old & !0x4_618f, 0x978, 0x4_600f);
        // The quad data rate bit of GM107.
        if self.maxwell() {
            value = self.apply(value, 0x978, 0x40);
        }
        self.write(0x978, value);
        if self.kind() == 2 {
            self.data_training();
        } else {
            self.short_training();
        }
    }

    fn data_training(&mut self) {
        let base = self.now(0x914) & 0x86f0_ffff;
        let mut value = base | 0xa402_0000;
        if self.flags & TRAINING_VENDOR != 0 {
            // Bits 11:10 of 0x..348 are set for the vendor steps.
            self.rewrite(0x348, 0xc00, 0x800);
            self.step(Step::Delay { ns: 1000 });
            self.training_control(value);
            self.poll_training();
            self.rewrite(0x348, 0xc00, 0x400);
            self.step(Step::Delay { ns: 2000 });
            self.rewrite(0x348, 0xc00, 0xc00);
            value = base | 0xa400_0000;
        }
        self.training_control(value | 0xc_0000);
        self.poll_training();
        self.step(Step::Delay { ns: 1000 });
    }

    fn short_training(&mut self) {
        let control = self.now(0x914);
        self.rewrite(0x830, 0, 1);
        if self.flags & TRAINING_VENDOR != 0 {
            self.rewrite(0x348, 0xc00, 0);
            self.step(Step::Delay { ns: 1000 });
        }
        let pair = if self.kind() == 1 {
            0x9800_0000
        } else {
            0x8800_0000
        };
        self.training_control(control & 0x8af0_ffff | pair | 0xa_0000);
        self.poll_training();
    }

    fn start_framebuffer(&mut self, bit11: u32) {
        if self.flags & EDC != 0 && self.dram() {
            self.rewrite(0x200, 0, 0x2000_0000); // EDC replay on
        } else {
            self.change(0x800, 0, 4);
        }
        if !self.dram() {
            let value = self.now(0x830);
            self.put(0x830, value & 0xf0ff_ffff | 0x100_0000);
            self.write(0x830, value);
        }
        // Periodic training.
        if self.own.strap[7] & 2 != 0 {
            let mut value = self.now(0x914) & 0xfffc_ffff;
            if self.kind() == 1 {
                value &= 0xfff8_ffff;
            } else {
                value |= 0x4_0000;
            }
            self.training_control(value & 0x3f9f_ffff | 0x108_0000);
        }
        self.step(Step::Op20 { stop: false });
        if self.maxwell() {
            self.step(Step::Op34(0xd));
            self.write(0x62_c000, 0x0f0f_0f00);
        } else {
            self.step(Step::Op34(0xb));
        }
        self.change(0x200, 0x800, bit11);
        if self.gddr5x() {
            let old = self.old(0x17_e298);
            let fast = self.fast();
            let value = if fast { self.state.fast_l2 } else { 0 };
            self.update_from(0x17_e298, value, old);
        } else if self.mhz > 2499 && self.flags & COMMANDS_AFTER_START != 0 {
            // Stock `_nv045550rm`.
            for value in [0x5e7, 0x580, 0x5b4, 0x5a3, 0x581] {
                self.write(0x324, value);
            }
            self.step(Step::Wait { ns: 4 });
            for value in [0x5eb, 0x5cf, 0x6bc, 0x5a3, 0x581] {
                self.write(0x324, value);
            }
        }
        self.step(Step::Op16);
    }
}

#[cfg(test)]
#[path = "switch_tests.rs"]
mod tests;
