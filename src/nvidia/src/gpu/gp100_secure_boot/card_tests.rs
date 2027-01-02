// SPDX-License-Identifier: LicenseRef-MITNC-1.1
//! A P100 as far as [`start`] and [`stop`] reach, for the tests.
extern crate std;
use super::{
    memory::{CODE_BYTES, CODE_VA, SURFACE_VA, TABLE_BYTES},
    voltage::{Voltage, REGISTERS},
    *,
};
use crate::{
    gpu::{
        gp100_acr::{
            tests::{bootloader, early_release, Records},
            AcrFirmware, BOOT_DESCRIPTOR_WORDS,
        },
        gr_golden::FECS_METHOD_PUSH,
        legacy_hal::pre_gsp_boot::NV_PMC_ENABLE_PMU_BIT,
        pmu_fbq::{
            tests::{init_message, message_element},
            Transport, COMMAND_ELEMENT, LPQ_OFFSET, MESSAGE_ELEMENT, MSGQ_HEAD, MSGQ_OFFSET,
            REQUEST_OFFSET,
        },
        pmu_irq_service::{BIT_HALT, BIT_MESSAGE, IRQSTAT},
    },
    le,
};
use std::{collections::BTreeMap, vec, vec::Vec};

pub const VRAM: u64 = 16 << 30;
/// `Layout::new(VRAM, &[]).shadow()`.
const MEMORY: u64 = 0x3_fe00_0000;
/// What video memory holds before anything is written.
const UNTOUCHED: u32 = 0xdead_dead;
const PRAMIN_WINDOW: u32 = 0x1700;
const DEVICE_TABLE: u32 = 0x2_2700;
pub const PMC: u32 = 0x4c00_312d;
/// The bits of `NV_PMC_ENABLE` that keep a one. All ones would read as a dead card.
pub const PMC_BITS: u32 = 0x7fff_ffff;
/// The bit of GR in the device table.
const GRAPHICS: u32 = 1 << 12;
const WINDOW: u32 = 0x0003_fff0;
const RELEASED: [u32; 4] = [0x0fff_ff00, 0, 0, 0];
pub const FB_MMU_CTRL: u32 = 0x10_0c80;
pub const FB_MMU_BUFFER_SIZE: u32 = 0x10_0cc4;
pub const FB_MMU_WRITE: u32 = 0x10_0cc8;
pub const FB_MMU_READ: u32 = 0x10_0ccc;
/// From each of these registers to its copy.
pub const MMU_COPY: u32 = 0xf_a000;
const MMU: [(u32, u32); 8] = [
    (FB_MMU_CTRL, 0x0100_8063),
    (FB_MMU_BUFFER_SIZE, 0x0002_0011),
    (FB_MMU_WRITE, 0x0123_4500),
    (FB_MMU_READ, 0x0123_6500),
    // Not the same words, to see that each goes back to its place.
    (0x1f_ac80, 0),
    (0x1f_acc4, 0x0000_0011),
    (0x1f_acc8, 0x0123_8500),
    (0x1f_accc, 0x0123_a500),
];
pub const PMU: u32 = 0x10_a000;
pub const FECS: u32 = 0x40_9000;
pub const GPCCS: u32 = 0x41_a000;
/// The voltage words of a Tesla P100 at rest: both regulators at 668.75 mV.
pub const VOLTAGE_AT_REST: Voltage = [
    0xa0, 0x50, 0xa0, 0x3b, 0x3000, 0x2000, 0x3000, 0x2000, 0x3000, 0x2000, 0x3000,
];
pub const BOOT_VECTOR: u32 = 0x100;

/// What the PMU's firmware does wrong.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Wrong {
    #[default]
    Nothing,
    /// The ACR leaves the PMU without its light-secure mode.
    NotHandedOver,
    Silent,
    /// The first message is no INIT message.
    Garbage,
    /// INIT with a firmware error.
    BadStatus,
    /// No answer to request `.0`.
    NoReply(usize),
    /// A refused unit-0 message follows the answer to request `.0`.
    TrailingRefused(usize),
    /// An error in the answer to request `.0`.
    Refuses(usize),
    /// The answer to request `.0` is a short one, which has no status.
    Short(usize),
    /// An event comes instead of the answer to request `.0`.
    Event(usize),
    /// The PMU halts at request `.0`.
    Halts(usize),
    /// The voltage moves `.0` ms after the start.
    Voltage(u64),
    /// A voltage register does not read `.1` times, `.0` ms after the start.
    Unreadable(u64, usize),
    /// The voltage moves with request `.0`.
    VoltageAt(usize),
    /// The voltage moves as FECS starts.
    VoltageWithFecs,
    /// One word of the arguments does not reach the PMU's memory.
    Arguments,
}

/// Video memory behind the PRAMIN window, the indexed region register, a PMU that runs whatever its
/// bound page tables map at `CODE_VA` and then its own firmware, FECS.
#[derive(Clone)]
pub struct Card {
    pub regs: BTreeMap<u32, u32>,
    /// Every register write outside of video memory.
    pub writes: Vec<(u32, u32)>,
    pub notes: Vec<(u32, u32)>,
    /// Words of video memory from `MEMORY` on.
    memory: Vec<u32>,
    /// Where video memory was written.
    pub stores: Vec<u64>,
    /// Raw words of region 1 and 2 start and limit, `address >> 8`.
    pub regions: [u32; 4],
    /// This register write fails.
    pub refused: Option<(u32, u32)>,
    /// A register, what it answers instead of its value, and how many more times.
    pub bad_reads: Option<(u32, u32, usize)>,
    /// The register write that sets `bad_reads`.
    pub bad_after: Option<((u32, u32), (u32, u32, usize))>,
    data_port: usize,
    data: [u32; 32],
    clock: u64,
    /// The card takes no write any more, and every register reads as all ones.
    pub gone: bool,
    /// The register write that makes it so.
    pub goes_with: Option<(u32, u32)>,
    pub load_mailbox: u32,
    /// What the unload answers, one entry for each run and 0 after them.
    pub unload_mailboxes: Vec<u32>,
    /// The first register the PMU's reset reads is hidden while `pmu_live`.
    pub pmu_hides: bool,
    /// The PMU's bit of `NV_PMC_ENABLE` cannot be cleared.
    pub pmu_stays_on: bool,
    /// The same for single resets, the next one in bit 0.
    pub bad_resets: u32,
    /// GR's bit of `NV_PMC_ENABLE` cannot be cleared.
    pub graphics_stays_on: bool,
    /// The unload answers 0 and releases nothing.
    pub unload_does_nothing: bool,
    /// The unload releases nothing and never halts.
    pub unload_hangs: bool,
    /// The load protects the region and then never halts.
    pub load_hangs: bool,
    /// PMU registers the load leaves at 0.
    pub forgotten: &'static [u32],
    /// The PMU was started and not reset since.
    pub pmu_live: bool,
    /// What must not happen, whatever fails.
    broken: Vec<&'static str>,
    /// Added to the limit the load sets.
    pub limit_error: u32,
    pub fecs_answers: bool,
    /// The size of FECS's main image.
    pub main_image: u32,
    /// A video memory word that does not keep writes.
    pub stuck: Option<u64>,
    pub wrong: Wrong,
    /// How many ns the bus flush and FECS take to answer.
    pub answers_after: u64,
    answers_at: u64,
    /// The voltage changes with this register write and is back after so many ns.
    pub blip: Option<((u32, u32), u64)>,
    back_at: Option<u64>,
    /// Unit, function and the first parameter of every request to the PMU's firmware, and its reset
    /// flag.
    pub requests: Vec<(u8, u8, u32, u8)>,
    messages: u32,
    firmware_started_at: u64,
}

impl Card {
    pub fn new() -> Self {
        let mut regs = BTreeMap::from([
            (0, 0x1300_00a1),
            (PMC_ENABLE, PMC),
            (PRAMIN_WINDOW, WINDOW),
            // 16 KiB of instruction and of data memory.
            (PMU + 0x108, 0x40 | 0x40 << 9),
            // A copy engine with reset bit 6 on runlist 2, then graphics with bit 12 on runlist 0.
            (DEVICE_TABLE, 0x8000_0001),
            (DEVICE_TABLE + 4, 0x8000_0002 | 2 << 21 | 0x10 | 6 << 9 | 4),
            (DEVICE_TABLE + 8, 3 | 1 << 2),
            (DEVICE_TABLE + 16, 0x8000_0002 | 0x10 | 12 << 9 | 4),
            (DEVICE_TABLE + 20, 3),
            (FECS + 0x100, 0x40),
            (GPCCS + 0x100, 0x40),
        ]);
        regs.extend(MMU);
        let registers = REGISTERS.map(|(register, _)| register);
        regs.extend(registers.into_iter().zip(VOLTAGE_AT_REST));
        Self {
            regs,
            writes: Vec::new(),
            notes: Vec::new(),
            memory: vec![UNTOUCHED; 0x48_0000 / 4],
            stores: Vec::new(),
            // As a released region reads: the limit below the start.
            regions: RELEASED,
            refused: None,
            bad_reads: None,
            bad_after: None,
            data_port: 0,
            data: [0; 32],
            clock: 0,
            gone: false,
            goes_with: None,
            load_mailbox: 0,
            unload_mailboxes: Vec::new(),
            pmu_hides: false,
            pmu_stays_on: false,
            bad_resets: 0,
            graphics_stays_on: false,
            unload_does_nothing: false,
            unload_hangs: false,
            load_hangs: false,
            forgotten: &[],
            pmu_live: false,
            broken: Vec::new(),
            limit_error: 0,
            fecs_answers: true,
            main_image: 0x15_c600,
            stuck: None,
            wrong: Wrong::Nothing,
            answers_after: 0,
            answers_at: 0,
            blip: None,
            back_at: None,
            requests: Vec::new(),
            messages: 0,
            firmware_started_at: 0,
        }
    }

    pub fn with(wrong: Wrong) -> Self {
        Self {
            wrong,
            ..Self::new()
        }
    }

    pub fn set(&mut self, register: u32, value: u32) {
        self.regs.insert(register, value);
    }

    pub fn get(&self, register: u32) -> u32 {
        self.regs.get(&register).copied().unwrap_or(0)
    }

    fn window(&self, register: u32) -> u64 {
        (u64::from(self.get(PRAMIN_WINDOW)) << 16) + u64::from(register - 0x70_0000)
    }

    pub fn word(&self, address: u64) -> u32 {
        self.memory[((address - MEMORY) / 4) as usize]
    }

    pub fn put(&mut self, address: u64, bytes: &[u8]) {
        for (at, word) in (address..).step_by(4).zip(bytes.as_chunks::<4>().0) {
            self.memory[((at - MEMORY) / 4) as usize] = le::u32(word, 0);
        }
    }

    pub fn holds(&self, address: u64, bytes: &[u8]) -> bool {
        let words = bytes.as_chunks::<4>().0.iter();
        let mut held = (address..).step_by(4).zip(words);
        held.all(|(at, word)| self.word(at) == le::u32(word, 0))
    }

    fn entry(&self, address: u64) -> u64 {
        u64::from(self.word(address)) | u64::from(self.word(address + 4)) << 32
    }

    /// Walks the page tables of the bound instance block, as the PMU's memory interface does.
    pub fn translate(&self, va: u64) -> u64 {
        let instance = u64::from(self.get(PMU + 0x480) & 0x0fff_ffff) << 12;
        let directory = |entry: u64| {
            assert_eq!(entry & 0xf, 2, "a video memory directory");
            (entry >> 8) << 12
        };
        let mut table = self.entry(instance + 0x200) & !0xfff;
        for shift in [47, 38, 29] {
            table = directory(self.entry(table + (va >> shift & 0x1ff) * 8));
        }
        table = directory(self.entry(table + (va >> 21 & 0xff) * 16 + 8));
        let entry = self.entry(table + (va >> 12 & 0x1ff) * 8);
        assert_eq!(entry & 0xff, 1, "a valid video memory page");
        ((entry >> 8) << 12) + (va & 0xfff)
    }

    /// The staged bootloader and its descriptor name an image. The region descriptor of its data
    /// shows whether it is the load or the unload image.
    fn run_acr(&mut self) {
        assert_eq!(self.get(PMU + 0x104), 0xfd00);
        assert_eq!((self.data[8], self.data[9]), (1, CODE_VA as u32));
        let descriptor = self.translate(u64::from(self.data[16]));
        let load = self.word(descriptor + 0x21c) == 2;
        self.rule(!self.pmu_live, "an image starts without a reset before it");
        let fecs_off = self.get(PMC_ENABLE) & GRAPHICS == 0;
        self.rule(load || fecs_off, "the unload image starts with FECS on");
        self.pmu_live = true;
        let mailbox = if load {
            self.protect(descriptor)
        } else {
            assert_eq!(self.data_port, BOOT_DESCRIPTOR_WORDS);
            let mailbox = match self.unload_mailboxes.is_empty() {
                true => 0,
                false => self.unload_mailboxes.remove(0),
            };
            if mailbox == 0 && !self.unload_does_nothing && !self.unload_hangs {
                self.regions = RELEASED;
            }
            mailbox
        };
        self.set(PMU + 0x040, mailbox);
        let halted = !(load && self.load_hangs || !load && self.unload_hangs);
        self.set(PMU + 0x100, if halted { 0x50 } else { 0 });
    }

    /// Protects the region of the descriptor and leaves the PMU ready for its firmware.
    fn protect(&mut self, descriptor: u64) -> u32 {
        assert_eq!(self.data_port, BOOT_DESCRIPTOR_WORDS + 2);
        assert_eq!(self.data[BOOT_DESCRIPTOR_WORDS..][..2], [0, 0]);
        let fields = [0x210, 0x228, 0x22c, 0x230, 0x234].map(|at| self.word(descriptor + at));
        assert_eq!(fields, [1, 1, 0xc, 0xc, 2]);
        let [start, end, shadow] = [0x220, 0x224, 0x238].map(|at| self.word(descriptor + at));
        assert_eq!((end - start, start - shadow), (0x1000, 0x1000));
        if self.load_mailbox == 0 {
            self.regions[..2].copy_from_slice(&[start, end - 0x200 + self.limit_error]);
            let handed_over = self.wrong != Wrong::NotHandedOver;
            self.set(PMU + 0x240, if handed_over { 0x7021 } else { 0x3000 });
            for register in self.forgotten {
                self.set(*register, 0);
            }
        }
        self.load_mailbox
    }

    fn surface_put(&mut self, offset: u32, bytes: &[u8]) {
        let at = self.translate(SURFACE_VA + u64::from(offset));
        self.put(at, bytes);
    }

    fn surface_get(&self, offset: u32) -> u32 {
        self.word(self.translate(SURFACE_VA + u64::from(offset)))
    }

    pub fn change_voltage(&mut self) {
        self.set(REGISTERS[3].0, VOLTAGE_AT_REST[3] + 1);
    }

    fn pass(&mut self, ns: u64) {
        self.clock += ns;
        if self.back_at.take_if(|at| *at <= self.clock).is_some() {
            self.set(REGISTERS[3].0, VOLTAGE_AT_REST[3]);
        }
    }

    fn post(&mut self, message: &[u8]) {
        let index = self.messages;
        self.messages += 1;
        self.surface_put(MSGQ_OFFSET + index * MESSAGE_ELEMENT, message);
        self.set(MSGQ_HEAD, index + 1);
        self.set(IRQSTAT, BIT_MESSAGE);
    }

    /// The PMU's CPU starts at the boot vector of the region image.
    fn run_firmware(&mut self) {
        assert!(self.protected(), "the firmware starts inside the region");
        self.pmu_live = true;
        self.set(PMU + 0x100, 0x40);
        let surface = self.translate(SURFACE_VA);
        assert_eq!(u64::from(self.surface_get(0x1_0600)), surface & 0xffff_ffff);
        assert_eq!(u64::from(self.surface_get(0x1_0604)), surface >> 32);
        assert_eq!(self.data[0], 27_000_000);
        assert_eq!(self.data[7..12], [0x400_0000, 0, 0x2020_7a00, 4, 0]);
        self.firmware_started_at = self.clock;
        let message = match self.wrong {
            Wrong::Silent => return,
            Wrong::Garbage => [7; 64],
            Wrong::BadStatus => init_message(&[("status".into(), 1)].into()),
            _ => init_message(&BTreeMap::new()),
        };
        self.post(&message);
    }

    /// A command queue's head moved: take the command and answer it.
    fn take_command(&mut self, head: u32) {
        let element = LPQ_OFFSET + (head - 1) * COMMAND_ELEMENT;
        let sequence = (self.surface_get(element + 8) >> 24) as u8;
        let request = element + REQUEST_OFFSET;
        let word = self.surface_get(request);
        let parameter = self.surface_get(request + 0x10);
        let flag = self.surface_get(request + 0x14) as u8;
        assert_eq!(self.get(0x7_0000), 1, "flushed first");
        let index = self.requests.len();
        let call = ((word >> 8) as u8, (word >> 16) as u8, parameter, flag);
        self.requests.push(call);
        let number = index as u16 + 1;
        let flags = if self.wrong == Wrong::Short(index) {
            2
        } else {
            0
        };
        let answer = message_element(0x0f, 0x18, 0x14, 0x0f, 4, sequence, flags, number, 0);
        match self.wrong {
            Wrong::NoReply(at) if at == index => return,
            Wrong::Halts(at) if at == index => return self.set(IRQSTAT, BIT_HALT),
            Wrong::Event(at) if at == index => {
                let event = message_element(0x0a, 0x18, 0x14, 0x0a, 3, 0, 0, number, 0);
                return self.post(&event);
            }
            Wrong::Refuses(at) if at == index => {
                let status = self.surface_get(request + 4) | 1 << 8;
                self.surface_put(request + 4, &status.to_le_bytes());
            }
            Wrong::VoltageAt(at) if at == index => self.change_voltage(),
            _ => {}
        }
        self.post(&answer);
        if self.wrong == Wrong::TrailingRefused(index) {
            let trailing = message_element(0, 0x18, 0x14, 0, 4, sequence, 0, number + 1, 0);
            self.post(&trailing);
        }
    }

    pub fn protected(&self) -> bool {
        self.regions[1] >= self.regions[0]
    }

    pub fn note_values(&self, code: u32) -> Vec<u32> {
        let notes = self.notes.iter().filter(|note| note.0 == code);
        notes.map(|note| note.1).collect()
    }

    pub fn position(&self, write: (u32, u32)) -> usize {
        self.writes.iter().position(|&seen| seen == write).unwrap()
    }

    pub fn writes_to(&self, registers: core::ops::Range<u32>) -> usize {
        let writes = self.writes.iter();
        writes.filter(|write| registers.contains(&write.0)).count()
    }

    fn rule(&mut self, kept: bool, broken: &'static str) {
        if !kept {
            self.broken.push(broken);
        }
    }

    pub fn assert_rules_kept(&self) {
        assert!(self.broken.is_empty(), "{:?}", self.broken);
    }

    /// Only the index of the region register was written, and that is back.
    pub fn assert_left_alone(&self) {
        assert!(self.writes.iter().all(|write| write.0 == WPR_INFO));
        assert!(self.stores.is_empty());
    }

    /// The registers are as before the start.
    pub fn assert_registers_restored(&self) {
        self.assert_rules_kept();
        assert_eq!(self.get(PMC_ENABLE), PMC);
        assert_eq!(self.get(PRAMIN_WINDOW), WINDOW);
        for (register, value) in MMU {
            assert_eq!(self.get(register), value, "{register:#x}");
        }
    }

    pub fn assert_restored(&self) {
        assert!(!self.protected() && !self.pmu_live);
        self.assert_registers_restored();
    }
}

impl RegisterIo for Card {
    fn read32(&mut self, register: u32) -> Result<u32, NvStatus> {
        if self.gone {
            return Ok(u32::MAX);
        }
        if let Wrong::Voltage(ms) | Wrong::Unreadable(ms, _) = self.wrong {
            let due = self.clock - self.firmware_started_at >= ms * 1_000_000;
            let posted = self.pmu_live && self.get(MSGQ_HEAD) != 0;
            if due && posted && register == REGISTERS[0].0 {
                if let Wrong::Unreadable(_, times) = self.wrong {
                    self.bad_reads = Some((REGISTERS[3].0, 0xbadf_1100, times));
                    self.wrong = Wrong::Nothing;
                } else {
                    self.change_voltage();
                }
            }
        }
        match &mut self.bad_reads {
            Some((bad, answer, times)) if *bad == register && *times > 0 => {
                *times -= 1;
                return Ok(*answer);
            }
            _ => {}
        }
        Ok(match register {
            WPR_INFO => {
                let index = self.get(WPR_INFO) & 0xf;
                let bound = self.regions.get(index.wrapping_sub(2) as usize);
                bound.copied().unwrap_or(0) & 0xffff_ff00 | index
            }
            0x70_0000..0x80_0000 => self.word(self.window(register)),
            0x7_0000 => u32::from(self.clock < self.answers_at),
            FECS_MAILBOX0 if self.clock < self.answers_at => 0,
            0x10_a1c4 => {
                self.data_port += 1;
                self.data[self.data_port - 1]
            }
            0x10_a048 if self.pmu_hides && self.pmu_live => 0xbadf_1100,
            _ => self.get(register),
        })
    }

    fn write32(&mut self, register: u32, value: u32) -> Result<(), NvStatus> {
        self.gone |= self.goes_with == Some((register, value));
        if self.gone {
            return Ok(());
        }
        if self.refused == Some((register, value)) {
            return Err(crate::gpu::stage::GPU_IS_LOST);
        }
        if (0x70_0000..0x80_0000).contains(&register) {
            let address = self.window(register);
            let code = Layout::new(VRAM, &[]).unwrap().code();
            if (code..code + CODE_BYTES as u64).contains(&address) {
                self.rule(!self.pmu_live, "the code page changes under the PMU");
            }
            self.stores.push(address);
            if self.stuck != Some(address) {
                self.memory[((address - MEMORY) / 4) as usize] = value;
            }
            return Ok(());
        }
        self.writes.push((register, value));
        if MMU.iter().any(|(buffers, _)| *buffers == register) {
            self.rule(!self.pmu_live, "the MMU's buffers change under the PMU");
            // The start sets other values, after a cycle of GR.
            let back = MMU.contains(&(register, value));
            let off = self.get(PMC_ENABLE) & GRAPHICS == 0;
            self.rule(!back || off, "the MMU's buffers go back with GR on");
        }
        let value = match register {
            PMC_ENABLE if self.graphics_stays_on => value | self.get(PMC_ENABLE) & GRAPHICS,
            _ => value,
        };
        self.set(register, value);
        let due = |after: &mut (_, _)| after.0 == (register, value);
        if let Some((_, bad)) = self.bad_after.take_if(due) {
            self.bad_reads = Some(bad);
        }
        if let Some((_, ns)) = self.blip.take_if(|blip| blip.0 == (register, value)) {
            self.change_voltage();
            self.back_at = Some(self.clock + ns);
        }
        if [0x7_0000, FECS + 0x130, FECS_METHOD_PUSH].contains(&register) {
            self.answers_at = self.clock + self.answers_after;
        }
        match register {
            PMC_ENABLE if value & !PMC_BITS != 0 => self.set(PMC_ENABLE, value & PMC_BITS),
            PMC_ENABLE if value & NV_PMC_ENABLE_PMU_BIT == 0 => {
                let bad = self.pmu_stays_on || self.bad_resets & 1 != 0;
                self.bad_resets >>= 1;
                if bad {
                    self.set(PMC_ENABLE, value | NV_PMC_ENABLE_PMU_BIT);
                    return Ok(());
                }
                for register in [PMU + 0x20c, PMU + 0x100, PMU + 0x240, IRQSTAT] {
                    self.set(register, 0);
                }
                self.pmu_live = false;
            }
            // It does not keep every bit.
            0x1f_ac80 => self.set(register, value & 1),
            // The bind trigger, then its acknowledge.
            0x10_a480 => self.set(PMU + 0x20c, 5 << 12),
            0x10_a058 => self.set(PMU + 0x20c, 0),
            0x10_a1c0 => self.data_port = 0,
            0x10_a1c4 => {
                let ready = self.get(PMU + 0x240) & 3 == 1;
                let lost = self.wrong == Wrong::Arguments && ready && self.data_port == 7;
                self.data[self.data_port] = if lost { 0 } else { value };
                self.data_port += 1;
            }
            0x10_a100 if value == 2 => self.run_acr(),
            0x10_a130 if value == 2 => self.run_firmware(),
            0x10_a004 => self.set(IRQSTAT, 0),
            0x10_a4a4 => self.take_command(value),
            0x40_9130 if self.fecs_answers => {
                if self.wrong == Wrong::VoltageWithFecs {
                    self.change_voltage();
                }
                self.set(FECS_MAILBOX0, 1);
            }
            FECS_METHOD_PUSH => {
                let size = match value {
                    0x10 => self.main_image,
                    0x16 => 0xf_0c00,
                    0x25 => 0x5400,
                    _ => 0,
                };
                self.set(FECS_MAILBOX0, size);
            }
            _ => {}
        }
        Ok(())
    }
}

impl Host for Card {
    fn delay_us(&mut self, microseconds: u32) {
        self.pass(u64::from(microseconds) * 1000);
    }
    fn monotonic_ns(&mut self) -> u64 {
        self.clock
    }
    fn tick(&mut self) {
        self.pass(4_000_000);
    }
    fn note(&mut self, code: u32, value: u32) {
        self.notes.push((code, value));
    }
}

/// Images for `Layout::new(VRAM, &[])`, made from the ACR tests' files.
pub fn with_images<T>(run: impl FnOnce(Layout, &Images<'_>) -> T) -> T {
    let (records, ucode, boot) = (Records::new(), early_release(), bootloader());
    let load_firmware = AcrFirmware::from_records(&records.get(), &boot).unwrap();
    let unload_firmware = AcrFirmware::parse(&ucode, &boot).unwrap();
    let layout = Layout::new(VRAM, &[]).unwrap();
    let (shadow, wpr) = (layout.shadow(), layout.wpr());
    let mut load = vec![0; load_firmware.image_size()];
    load_firmware
        .load_image_with_shadow(shadow, wpr, memory::REGION_BYTES, false, &mut load)
        .unwrap();
    let mut unload = vec![0; unload_firmware.image_size()];
    unload_firmware.unload_image(false, &mut unload).unwrap();
    let mut tables = vec![0xee; TABLE_BYTES];
    layout.page_tables(&mut tables).unwrap();
    let region: Vec<u8> = (0..memory::REGION_BYTES)
        .map(|at| (at >> 8) as u8)
        .collect();
    let images = Images {
        region: &region,
        tables: &tables,
        load: AcrImage {
            bytes: &load,
            firmware: &load_firmware,
        },
        unload: AcrImage {
            bytes: &unload,
            firmware: &unload_firmware,
        },
    };
    run(layout, &images)
}

/// Runs `start`, then `then`.
pub fn with_start_after(
    card: &mut Card,
    init: impl FnOnce(&mut Card) -> Result<(), Error>,
    then: impl FnOnce(&mut Card, &mut Session, AcrImage<'_>, Result<ContextSizes, Error>),
) {
    let mut session = Session::default();
    with_start_in(card, &mut session, init, then);
}

/// The same with a session that may have a past.
pub fn with_start_in(
    card: &mut Card,
    session: &mut Session,
    init: impl FnOnce(&mut Card) -> Result<(), Error>,
    then: impl FnOnce(&mut Card, &mut Session, AcrImage<'_>, Result<ContextSizes, Error>),
) {
    with_images(|layout, images| {
        let mut transport = Transport::default();
        let firmware = PmuFirmware {
            boot_vector: BOOT_VECTOR,
            transport: &mut transport,
        };
        let result = start(card, session, layout, images, firmware, init);
        assert!(!transport.is_ready());
        then(card, session, images.unload, result);
    });
}

pub fn with_start(
    card: &mut Card,
    then: impl FnOnce(&mut Card, &mut Session, AcrImage<'_>, Result<ContextSizes, Error>),
) {
    with_start_after(card, |_| Ok(()), then);
}
