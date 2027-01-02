extern crate std;

use super::*;
use nv_rs_abi::NvStatus;
use std::vec::Vec;

// ------------------------------------------------------------------ a VBIOS image with the tables

/// Builds an image with BIT `P` v2 and the DCB, CCB, external device, power sensor and topology
/// tables in the P100 shape (from the decoded fields of report 35, zero elsewhere).
struct Image {
    rom: Vec<u8>,
}

const PERF: usize = 0x100;
const DCB: usize = 0x200;
const CCB: usize = 0x240;
const EXT: usize = 0x280;
const SENSORS: usize = 0x300;
const TOPOLOGY: usize = 0x400;

impl Image {
    fn p100() -> Self {
        let mut rom = std::vec![0u8; 0x800];
        // BIT at 0x40: header 12, token 6, one token P v2, size 0x9c, data at PERF.
        rom[0x40..0x46].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0]);
        rom[0x48] = 12;
        rom[0x49] = 6;
        rom[0x4a] = 1;
        rom[0x4c..0x52].copy_from_slice(&[b'P', 2, 0x9c, 0, PERF as u8, (PERF >> 8) as u8]);
        rom[0x36..0x38].copy_from_slice(&(DCB as u16).to_le_bytes());
        // DCB 4.1 with signature; CCB at +4, external devices at +18.
        rom[DCB] = 0x41;
        rom[DCB + 1] = 35;
        rom[DCB + 6..DCB + 10].copy_from_slice(&[0xcb, 0xbd, 0xdc, 0x4e]);
        rom[DCB + 4..DCB + 6].copy_from_slice(&(CCB as u16).to_le_bytes());
        rom[DCB + 18..DCB + 20].copy_from_slice(&(EXT as u16).to_le_bytes());
        // CCB v4.1, header 6, 15 entries of 4; primary entry 2, secondary 0; entry i = port i.
        rom[CCB..CCB + 6].copy_from_slice(&[0x41, 6, 15, 4, 0x02, 0x01]);
        for i in 0..15usize {
            let port: u32 = if i < 10 { i as u32 } else { 0x1f };
            rom[CCB + 6 + 4 * i..CCB + 10 + 4 * i].copy_from_slice(&port.to_le_bytes());
        }
        // External devices v4.0: INA3221 at 0x80 and 0x82 (primary bus), one other device.
        rom[EXT..EXT + 5].copy_from_slice(&[0x40, 5, 3, 4, 0]);
        rom[EXT + 5..EXT + 9].copy_from_slice(&[0x4e, 0x80, 0, 0]);
        rom[EXT + 9..EXT + 13].copy_from_slice(&[0x4e, 0x82, 0, 0]);
        rom[EXT + 13..EXT + 17].copy_from_slice(&[0x44, 0x40, 0, 0]);
        // Power sensor table v2.0 at P+0x28: header 8, entries of 21, 3 entries.
        rom[PERF + 0x28..PERF + 0x2c].copy_from_slice(&(SENSORS as u32).to_le_bytes());
        rom[SENSORS..SENSORS + 4].copy_from_slice(&[0x20, 8, 21, 3]);
        let mut img = Self { rom };
        img.rail(0, 1, 0, [0x0200, 0x0200, 0x0200]);
        img.rail(1, 1, 1, [0x0100, 0x0100, 0x0066]);
        // Topology v2.0 at P+0x3c: header 6, entries of 22, 8 entries.
        img.rom[PERF + 0x3c..PERF + 0x40].copy_from_slice(&(TOPOLOGY as u32).to_le_bytes());
        img.rom[TOPOLOGY..TOPOLOGY + 4].copy_from_slice(&[0x20, 6, 22, 8]);
        img.channel(0, 2, 0, 1);
        img.rom[TOPOLOGY + 6 + 10..TOPOLOGY + 6 + 12].copy_from_slice(&400u16.to_le_bytes());
        img.channel(3, 1, 0, 0);
        img.channel(4, 1, 0, 2);
        img
    }

    fn rail(&mut self, i: usize, ty: u8, extdev: u8, shunts: [u16; 3]) {
        let e = SENSORS + 8 + 21 * i;
        self.rom[e] = ty;
        self.rom[e + 1] = extdev;
        for (c, s) in shunts.iter().enumerate() {
            self.rom[e + 5 + 2 * c..e + 7 + 2 * c].copy_from_slice(&s.to_le_bytes());
        }
        self.rom[e + 11..e + 13].copy_from_slice(&0x7407u16.to_le_bytes());
    }

    fn channel(&mut self, i: usize, ty: u8, a: u8, b: u8) {
        let e = TOPOLOGY + 6 + 22 * i;
        self.rom[e] = ty;
        self.rom[e + 14] = a;
        self.rom[e + 15] = b;
    }

    fn parse(&self) -> Result<Layout, Refusal> {
        let rom = &self.rom;
        parse_layout(&mut |off: u32| rom.get(off as usize).copied())
    }
}

fn p100_layout() -> Layout {
    Image::p100().parse().unwrap()
}

/// The PROM-window reader sees the same little-endian bytes as 32-bit words.
#[test]
fn prom_window_reader_gives_the_same_layout() {
    let img = Image::p100();
    let word = |off: u32| -> Option<u32> {
        let a = (off & !3) as usize;
        let mut b = [0u8; 4];
        for (i, slot) in b.iter_mut().enumerate() {
            *slot = img.rom.get(a + i).copied()?;
        }
        Some(u32::from_le_bytes(b))
    };
    assert_eq!(parse_layout_from_prom(word), Ok(p100_layout()));
    // A dead word (the GPU is gone) is unreadable, not silently zero.
    let dead = |off: u32| -> Option<u32> {
        if off < 0x100 {
            Some(0xbadf_1201)
        } else {
            word(off)
        }
    };
    assert_eq!(parse_layout_from_prom(dead), Err(Refusal::Unreadable));
    let past_window = |off: u32| -> Option<u32> {
        if off >= 0x10_0000 {
            None
        } else {
            word(off)
        }
    };
    assert_eq!(parse_layout_from_prom(past_window), Ok(p100_layout()));
}

/// The P100 VBIOS dumps (`card0-prom.bin` / `card1-prom.bin`, 270336 B each, 86.00.41.00.06)
/// give the same port, sensors, shunts, board inputs and 400 mA offset as the recorded shape.
/// Set `NV_RS_P100_VBIOS_ORACLE` to the directory holding the two dumps.
#[test]
#[ignore = "set NV_RS_P100_VBIOS_ORACLE to the directory holding the two P100 VBIOS dumps"]
fn p100_vbios_dumps_give_the_recorded_layout() {
    let dir = std::env::var("NV_RS_P100_VBIOS_ORACLE").expect("set NV_RS_P100_VBIOS_ORACLE");
    for name in ["card0-prom.bin", "card1-prom.bin"] {
        let bytes = std::fs::read(std::path::Path::new(&dir).join(name))
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let layout = parse_layout_from_prom(|off| {
            let a = off as usize;
            if a >= bytes.len() {
                return None;
            }
            let mut b = [0u8; 4];
            for (i, slot) in b.iter_mut().enumerate() {
                if let Some(v) = bytes.get(a + i) {
                    *slot = *v;
                }
            }
            Some(u32::from_le_bytes(b))
        })
        .unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(layout, p100_layout(), "{name}");
    }
}

#[test]
fn the_p100_tables_give_port_2_two_sensors_and_the_board_inputs() {
    let l = p100_layout();
    assert_eq!(l.port, 2);
    let [s0, s1] = l.sensors;
    assert_eq!((s0.addr, s0.shunt_q8), (0x40, [0x200; 3]));
    assert_eq!((s1.addr, s1.shunt_q8), (0x41, [0x100, 0x100, 0x66]));
    let board = l.board.map(|i| (i.sensor, i.input));
    assert_eq!(board, [(0, 0), (0, 2)]);
    assert_eq!(l.board_offset_ma, 400);
}

#[test]
fn layouts_that_are_not_the_recorded_one_are_refused() {
    let refused = |f: &dyn Fn(&mut Image)| {
        let mut img = Image::p100();
        f(&mut img);
        img.parse().err().unwrap()
    };
    assert_eq!(refused(&|i| i.rom[0x4d] = 1), Refusal::Bit);
    assert_eq!(refused(&|i| i.rom[DCB] = 0x40), Refusal::Dcb);
    assert_eq!(refused(&|i| i.rom[CCB] = 0x42), Refusal::Ccb);
    // The primary CCB entry has no I2C port.
    assert_eq!(refused(&|i| i.rom[CCB + 6 + 8] = 0x1f), Refusal::Ccb);
    assert_eq!(refused(&|i| i.rom[EXT] = 0x30), Refusal::Extdev);
    assert_eq!(refused(&|i| i.rom[SENSORS] = 0x10), Refusal::SensorTable);
    // A third I2C sensor, or only one.
    assert_eq!(refused(&|i| i.rail(2, 1, 2, [0x100, 0, 0])), Refusal::Rails);
    assert_eq!(refused(&|i| i.rail(1, 2, 1, [0x100, 0, 0])), Refusal::Rails);
    // A sensor pointing at the type-0x44 device.
    let other = refused(&|i| i.rail(1, 1, 2, [0x100, 0, 0]));
    assert_eq!(other, Refusal::NotIna3221);
    // Same address twice, an address outside 0x40..=0x43, sensors on different buses.
    assert_eq!(refused(&|i| i.rom[EXT + 10] = 0x80), Refusal::Address);
    assert_eq!(refused(&|i| i.rom[EXT + 10] = 0x90), Refusal::Address);
    assert_eq!(refused(&|i| i.rom[EXT + 11] = 0x10), Refusal::Address);
    // Topology: channel 0 not derived, a board channel not a sensor input, or naming a missing one.
    assert_eq!(refused(&|i| i.channel(0, 1, 0, 1)), Refusal::Topology);
    assert_eq!(refused(&|i| i.channel(3, 2, 0, 0)), Refusal::Topology);
    assert_eq!(refused(&|i| i.channel(4, 1, 2, 2)), Refusal::Topology);
    assert_eq!(refused(&|i| i.channel(4, 1, 0, 0)), Refusal::Topology);
    // A board input without a shunt.
    let no_shunt = refused(&|i| i.rail(0, 1, 0, [0x200, 0x200, 0]));
    assert_eq!(no_shunt, Refusal::Shunt);
    // An unreadable byte.
    let img = Image::p100();
    let rom = &img.rom;
    let mut holed = |off: u32| {
        if off == SENSORS as u32 {
            None
        } else {
            rom.get(off as usize).copied()
        }
    };
    assert_eq!(parse_layout(&mut holed), Err(Refusal::Unreadable));
}

#[test]
fn a_table_that_runs_past_32_bits_is_refused() {
    let mut img = Image::p100();
    let top = 0xffff_fff0u32;
    img.rom[PERF + 0x28..PERF + 0x2c].copy_from_slice(&top.to_le_bytes());
    // The power sensor table's header sits at the top of the address space; nothing past it reads.
    let head = [0x20u8, 8, 21, 3];
    let rom = &img.rom;
    let mut read = |off: u32| -> Option<u8> {
        if off >= top {
            head.get((off - top) as usize).copied()
        } else {
            rom.get(off as usize).copied()
        }
    };
    assert_eq!(parse_layout(&mut read), Err(Refusal::Overflow));
}

/// A table pointer whose 4-byte header would run past 0xffff_ffff is refused, not a panic.
#[test]
fn table_pointers_at_the_top_of_the_address_space_are_refused() {
    for top in [0xffff_fffeu32, 0xffff_fffd] {
        let rom_with = |perf_off: usize| {
            let mut img = Image::p100();
            img.rom[perf_off..perf_off + 4].copy_from_slice(&top.to_le_bytes());
            img.rom
        };
        // Power sensor table pointer (BIT P +0x28).
        let rom = rom_with(PERF + 0x28);
        let mut read = |off: u32| rom.get(off as usize).copied();
        assert_eq!(
            parse_layout(&mut read),
            Err(Refusal::Overflow),
            "power sensor at {top:#x}"
        );
        // Topology table pointer (BIT P +0x3c).
        let rom = rom_with(PERF + 0x3c);
        let mut read = |off: u32| rom.get(off as usize).copied();
        assert_eq!(
            parse_layout(&mut read),
            Err(Refusal::Overflow),
            "topology at {top:#x}"
        );
    }
}

// ------------------------------------------------------------------ the arithmetic

/// Register words for a current through 2 mΩ and a bus voltage.
fn reading(ma: u32, mv: u32, q8: u16) -> Reading {
    let steps = ma * u32::from(q8) / 256 / 40;
    raw((steps << 3) as u16, ((mv / 8) << 3) as u16)
}

fn raw(shunt_raw: u16, bus_raw: u16) -> Reading {
    Reading { shunt_raw, bus_raw }
}

#[test]
fn the_conversions_follow_the_ina3221_steps() {
    let r = raw(108 << 3, 1541 << 3);
    assert_eq!(r.shunt_uv(), 4320);
    assert_eq!(r.bus_mv(), 12_328);
    assert_eq!(r.current_ma(0x200), 2160);
    assert_eq!(r.current_ma(0x100), 4320);
    assert_eq!(r.power_mw(0x200), 26_628);
    // Negative shunt voltage and a negative bus word read as 0; an unused input gives 0.
    let neg = raw((-5i16 << 3) as u16, 0x8000);
    assert_eq!((neg.current_ma(0x200), neg.bus_mv()), (0, 0));
    assert_eq!(r.current_ma(0), 0);
}

/// Board power for (mA, mV) on the two board inputs, through 2 mΩ.
fn board(l: &Layout, slot: (u32, u32), pin8: (u32, u32)) -> Option<u32> {
    let r = |(ma, mv)| reading(ma, mv, 0x200);
    board_mw(l, [r(slot), r(pin8)])
}

#[test]
fn board_power_matches_nvidias_channel_0_idle_and_under_load() {
    let l = p100_layout();
    // Card 0a idle (NVIDIA: channel 0 34025 mW): slot 200 mA at 12.336 V, 8-pin 2160 mA at 12.328 V.
    let idle = board(&l, (200, 12_336), (2160, 12_328)).unwrap();
    assert!(idle.abs_diff(34_025) <= 2, "{idle}");
    // Card 09 under load (NVIDIA: 143664 mW): 2520 mA at 12.304 V, 8780 mA at 12.272 V.
    let load = board(&l, (2520, 12_304), (8780, 12_272)).unwrap();
    assert!(load.abs_diff(143_664) <= 3, "{load}");
    // No current: the offset at the 8-pin input's voltage.
    assert_eq!(board(&l, (0, 12_000), (0, 12_000)), Some(4800));
}

#[test]
fn board_power_needs_12_volts_and_a_believable_total() {
    let l = p100_layout();
    assert_eq!(board(&l, (200, 3_300), (2000, 12_300)), None);
    assert_eq!(board(&l, (200, 12_300), (2000, 0)), None);
    // 40 A on the 8-pin input is past 350 W.
    let big = raw(0x7ff8, 1540 << 3);
    assert_eq!(board_mw(&l, [reading(200, 12_300, 0x200), big]), None);
}

#[test]
fn only_the_listed_pointers_and_a_converting_configuration_pass() {
    for reg in 0u8..=255 {
        assert_eq!(allowed_pointer(reg), reg <= 6 || reg >= 0xfe, "{reg:#x}");
    }
    // Power-on default and NVIDIA's VBIOS value convert on all inputs.
    for cfg in [0x7127u16, 0x7407] {
        assert!((0..3).all(|i| config_converts(cfg, i)));
    }
    assert!(!config_converts(0x7120, 0)); // power-down mode
    assert!(!config_converts(0x7125, 0)); // shunt only, continuous
    assert!(!config_converts(0x3127, 0)); // input 1 off
    assert!(config_converts(0x3127, 2));
}

// ------------------------------------------------------------------ a fake bus with INA3221s

#[derive(Clone, Debug, PartialEq, Eq)]
struct Txn {
    addr: u8,
    acked: bool,
    written: Vec<u8>,
    read: usize,
}

fn txn(addr: u8, acked: bool, written: &[u8], read: usize) -> Txn {
    Txn {
        addr,
        acked,
        written: written.to_vec(),
        read,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ph {
    Idle,
    Recv { addr: bool },
    AckWait { ack: bool, addr: bool },
    AckHold { addr: bool, rose: bool },
    Send,
    MasterAck,
    SendNext,
    Ignore,
}

struct Ina {
    addr: u8,
    regs: [u16; 256],
    pointer: u8,
}

impl Ina {
    fn new(addr: u8) -> Self {
        let mut regs = [0u16; 256];
        regs[0x00] = 0x7127;
        regs[0xfe] = MFG_ID_TI;
        regs[0xff] = DIE_ID_INA3221;
        Self {
            addr,
            regs,
            pointer: 0,
        }
    }
}

/// One PMGR port's override and CNTL registers, the bus lines, and INA3221 slaves that decode
/// the waveform. Every check that must never fail is collected in `violations`.
struct Fake {
    port: u8,
    cntl: u32,
    found: u32,
    extra: u32,
    drop_writes: bool,
    en: bool,
    scl_o: bool,
    sda_o: bool,
    devs: Vec<Ina>,
    ph: Ph,
    shift: u8,
    bits: u8,
    reading: bool,
    sel: Option<usize>,
    out: [u8; 2],
    out_i: usize,
    slave_low: bool,
    rises: usize,
    other_low_from_rise: Option<usize>,
    scl_stuck_from_rise: Option<usize>,
    txns: Vec<Txn>,
    cur: Option<Txn>,
    writes: Vec<(u32, u32)>,
    reads: usize,
    violations: Vec<std::string::String>,
}

impl Fake {
    fn new(port: u8, addrs: &[u8]) -> Self {
        Self {
            port,
            cntl: 0,
            found: 0,
            extra: 0,
            drop_writes: false,
            en: false,
            scl_o: false,
            sda_o: false,
            devs: addrs.iter().map(|&a| Ina::new(a)).collect(),
            ph: Ph::Idle,
            shift: 0,
            bits: 0,
            reading: false,
            sel: None,
            out: [0; 2],
            out_i: 0,
            slave_low: false,
            rises: 0,
            other_low_from_rise: None,
            scl_stuck_from_rise: None,
            txns: Vec::new(),
            cur: None,
            writes: Vec::new(),
            reads: 0,
            violations: Vec::new(),
        }
    }

    fn other_low(&self) -> bool {
        self.other_low_from_rise.is_some_and(|n| self.rises >= n)
    }

    fn scl(&self) -> bool {
        (!self.en || self.scl_o) && !self.scl_stuck_from_rise.is_some_and(|n| self.rises >= n)
    }

    fn sda(&self) -> bool {
        (!self.en || self.sda_o) && !self.slave_low && !self.other_low()
    }

    fn close(&mut self) {
        if let Some(t) = self.cur.take() {
            self.txns.push(t);
        }
    }

    fn start(&mut self) {
        self.close();
        self.cur = Some(txn(0, false, &[], 0));
        self.ph = Ph::Recv { addr: true };
        self.shift = 0;
        self.bits = 0;
        self.slave_low = false;
        self.sel = None;
    }

    fn stop(&mut self) {
        self.close();
        self.ph = Ph::Idle;
        self.slave_low = false;
    }

    fn drive_bit(&mut self) {
        let byte = self.out[self.out_i.min(1)];
        self.slave_low = byte >> (7 - self.bits) & 1 == 0;
    }

    fn rise(&mut self, sda: bool) {
        self.rises += 1;
        match self.ph {
            Ph::Recv { addr } => {
                self.shift = self.shift << 1 | u8::from(sda);
                self.bits += 1;
                if self.bits == 8 {
                    let byte = self.shift;
                    let ack = if addr {
                        self.sel = self.devs.iter().position(|d| d.addr == byte >> 1);
                        self.reading = byte & 1 != 0;
                        let t = self.cur.as_mut().unwrap();
                        t.addr = byte;
                        t.acked = self.sel.is_some();
                        self.sel.is_some()
                    } else {
                        let t = self.cur.as_mut().unwrap();
                        if t.written.is_empty() {
                            self.devs[self.sel.unwrap()].pointer = byte;
                        }
                        t.written.push(byte);
                        true
                    };
                    self.ph = Ph::AckWait { ack, addr };
                }
            }
            Ph::AckHold { addr, .. } => self.ph = Ph::AckHold { addr, rose: true },
            Ph::Send => self.bits += 1,
            Ph::MasterAck => {
                self.cur.as_mut().unwrap().read += 1;
                self.ph = if sda { Ph::Ignore } else { Ph::SendNext };
            }
            _ => {}
        }
    }

    fn fall(&mut self) {
        match self.ph {
            Ph::AckWait { ack, addr } => {
                if ack {
                    self.slave_low = true;
                    self.ph = Ph::AckHold { addr, rose: false };
                } else {
                    self.ph = Ph::Ignore;
                }
            }
            Ph::AckHold { addr, rose: true } => {
                self.slave_low = false;
                self.bits = 0;
                self.shift = 0;
                if addr && self.reading {
                    let d = &self.devs[self.sel.unwrap()];
                    self.out = d.regs[usize::from(d.pointer)].to_be_bytes();
                    self.out_i = 0;
                    self.drive_bit();
                    self.ph = Ph::Send;
                } else {
                    self.ph = Ph::Recv { addr: false };
                }
            }
            Ph::Send => {
                if self.bits == 8 {
                    self.slave_low = false;
                    self.ph = Ph::MasterAck;
                } else {
                    self.drive_bit();
                }
            }
            Ph::SendNext => {
                self.out_i += 1;
                self.bits = 0;
                self.drive_bit();
                self.ph = Ph::Send;
            }
            _ => {}
        }
    }

    /// The bus rule: a write-direction transaction carries at most one byte, a listed pointer,
    /// and nothing reaches a device that did not acknowledge its address.
    fn check_transactions(&self) {
        for t in &self.txns {
            if t.addr & 1 == 0 {
                assert!(t.written.len() <= 1, "data byte written: {t:?}");
                if let Some(&p) = t.written.first() {
                    assert!(allowed_pointer(p), "pointer {p:#x} not allowed");
                }
            } else {
                assert!(t.written.is_empty(), "{t:?}");
            }
            if !t.acked {
                assert!(t.written.is_empty() && t.read == 0, "{t:?}");
            }
        }
        assert!(self.violations.is_empty(), "{:?}", self.violations);
    }

    fn violation(&mut self, what: std::string::String) {
        self.violations.push(what);
    }

    fn idle_high(&self) -> bool {
        self.scl() && self.sda() && self.ph == Ph::Idle
    }
}

impl RegisterIo for Fake {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.reads += 1;
        if offset == cntl_reg(self.port) {
            return Ok(self.cntl);
        }
        if offset == override_reg(self.port) {
            let out = if self.en {
                ENABLE | u32::from(self.sda_o) << 1 | u32::from(self.scl_o)
            } else {
                self.found & 7
            };
            let lines = u32::from(self.scl()) << 4 | u32::from(self.sda()) << 5;
            return Ok(out | lines | self.extra);
        }
        self.violation(std::format!("read of {offset:#x}"));
        Ok(0)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.writes.push((offset, value));
        if self.drop_writes {
            return Ok(());
        }
        if offset != override_reg(self.port) {
            self.violation(std::format!("write {value:#x} to {offset:#x}"));
            return Ok(());
        }
        if value & !7 != 0 {
            self.violation(std::format!("override write {value:#x}"));
        }
        let (old_scl, old_sda) = (self.scl(), self.sda());
        let (new_en, new_scl_o, new_sda_o) = (value & ENABLE != 0, value & 1 != 0, value & 2 != 0);
        if self.en && new_en && new_scl_o != self.scl_o && new_sda_o != self.sda_o {
            self.violation(std::format!("both lines changed in one write ({value:#x})"));
        }
        self.en = new_en;
        self.scl_o = new_scl_o;
        self.sda_o = new_sda_o;
        let scl = self.scl();
        if old_scl && !scl {
            self.fall();
        }
        let sda = self.sda();
        if old_scl && scl && old_sda != sda {
            if sda {
                self.stop();
            } else {
                self.start();
            }
        }
        if !old_scl && scl {
            self.rise(sda);
        }
        Ok(())
    }
}

fn fake() -> Fake {
    Fake::new(2, &[0x40, 0x41])
}

/// One register read on port 2 with no waiting.
fn rd(f: &mut impl RegisterIo, addr: u8, reg: u8) -> Result<u16, BusError> {
    read_reg(f, 2, addr, reg, &mut |_| {})
}

#[test]
fn a_register_read_is_address_pointer_then_two_bytes_in() {
    let mut f = fake();
    f.devs[0].regs[0x03] = 0x1234;
    let v = rd(&mut f, 0x40, 0x03).unwrap();
    assert_eq!(v, 0x1234);
    f.check_transactions();
    assert_eq!(
        f.txns,
        [txn(0x80, true, &[0x03], 0), txn(0x81, true, &[], 2)]
    );
    // Only the override register is written, and it ends at the value found; the bus is idle.
    assert!(f.writes.iter().all(|&(o, _)| o == 0xd054));
    assert_eq!(f.writes.first(), Some(&(0xd054, 7)));
    assert_eq!(f.writes.last(), Some(&(0xd054, 0)));
    assert!(f.idle_high());
    // The second device answers its own address; the 0x40 one is untouched.
    f.devs[1].regs[0xfe] = 0x5449;
    assert_eq!(rd(&mut f, 0x41, 0xfe), Ok(0x5449));
    assert_eq!(f.devs[0].pointer, 0x03);
    f.check_transactions();
}

#[test]
fn the_override_value_found_is_put_back() {
    for found in [0u32, 3, 7] {
        let mut f = fake();
        f.found = found;
        rd(&mut f, 0x40, 0xff).unwrap();
        assert_eq!(f.writes.last(), Some(&(0xd054, found)));
        f.check_transactions();
    }
}

#[test]
fn pointers_addresses_and_ports_outside_the_lists_put_nothing_on_the_bus() {
    let mut f = fake();
    for (port, addr, reg) in [
        (2, 0x40, 0x07),
        (2, 0x40, 0x0f),
        (2, 0x40, 0x80),
        (2, 0x20, 0x01),
        (2, 0x50, 0xfe),
        (10, 0x40, 0x01),
    ] {
        let result = read_reg(&mut f, port, addr, reg, &mut |_| {});
        assert_eq!(result, Err(BusError::Refused));
    }
    assert!(f.writes.is_empty() && f.reads == 0);
}

#[test]
fn a_busy_or_unknown_or_low_port_is_left_alone() {
    let mut f = fake();
    f.cntl = 0x2000_0000;
    assert_eq!(rd(&mut f, 0x40, 0x01), Err(BusError::Busy(0x2000_0000)));
    let mut f = fake();
    f.extra = 1 << 3;
    assert!(matches!(rd(&mut f, 0x40, 0x01), Err(BusError::Unknown(_))));
    let mut f = fake();
    f.other_low_from_rise = Some(0);
    assert!(matches!(rd(&mut f, 0x40, 0x01), Err(BusError::NotIdle(_))));
    let mut f = fake();
    f.scl_stuck_from_rise = Some(0);
    assert!(matches!(rd(&mut f, 0x40, 0x01), Err(BusError::NotIdle(_))));
    // A dead GPU reads all ones.
    struct Dead;
    impl RegisterIo for Dead {
        fn read32(&mut self, _: u32) -> Result<u32, NvStatus> {
            Ok(u32::MAX)
        }
        fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
            panic!("write to a dead GPU");
        }
    }
    assert_eq!(rd(&mut Dead, 0x40, 0x01), Err(BusError::Io));
}

#[test]
fn no_device_ends_with_a_stop_after_the_address() {
    let mut f = Fake::new(2, &[0x41]);
    assert_eq!(rd(&mut f, 0x40, 0xfe), Err(BusError::NoAck(0)));
    assert_eq!(f.txns, [txn(0x80, false, &[], 0)]);
    assert!(f.idle_high());
    assert_eq!(f.writes.last(), Some(&(0xd054, 0)));
    f.check_transactions();
}

#[test]
fn another_master_on_the_bus_stops_us_without_a_data_byte() {
    // SDA pulled low by someone else from the second address bit on. Our zeros match it, so
    // the loss shows at the pointer's last bit (a 1): the slave has clocked in what the other
    // side put there (0x00 here), and we clock nothing more: 8 + 1 + 8 rising edges in all.
    let mut f = fake();
    f.other_low_from_rise = Some(2);
    assert_eq!(rd(&mut f, 0x40, 0x01), Err(BusError::Arbitration));
    f.close();
    f.check_transactions();
    assert_eq!(f.rises, 17);
    assert_eq!(f.txns[0].written, [0x00]);
    assert_eq!(f.writes.last(), Some(&(0xd054, 0)));
}

#[test]
fn a_port_that_drops_our_writes_says_what_it_read_back() {
    // As seen on both cards at rest: override 0x33 (lines released, enable clear).
    let mut f = fake();
    f.found = 3;
    f.drop_writes = true;
    let enable = 0x33;
    let start = 0x33;
    let expected = BusError::NoControl { enable, start };
    assert_eq!(rd(&mut f, 0x40, 0xfe), Err(expected));
    assert_eq!(BusError::NoControl { enable, start }.code(), 6);
    assert_eq!(f.writes.first(), Some(&(0xd054, 7)));
    assert_eq!(f.writes.get(1), Some(&(0xd054, 5)));
    assert_eq!(f.writes.last(), Some(&(0xd054, 3)));
    assert!(f.txns.is_empty() && f.cur.is_none());
    f.check_transactions();
}

#[test]
fn a_clock_held_low_times_out() {
    let mut f = fake();
    f.scl_stuck_from_rise = Some(5);
    let mut waited = 0u32;
    let result = read_reg(&mut f, 2, 0x40, 0x01, &mut |us| waited += us);
    assert_eq!(result, Err(BusError::Stretch));
    // About 1 ms of waiting, not forever.
    assert!((1000..3000).contains(&waited), "{waited}");
    f.check_transactions();
}

#[test]
fn every_write_changes_one_line_and_the_timing_is_100_khz() {
    let mut f = fake();
    let mut waited = 0u32;
    read_reg(&mut f, 2, 0x40, 0x02, &mut |us| waited += us).unwrap();
    f.check_transactions();
    // 9 clocks per byte, five bytes, three writes per clock at most, 5 us each.
    assert!(f.writes.len() < 160, "{}", f.writes.len());
    assert_eq!(waited, (f.writes.len() as u32 - 1) * HALF_PERIOD_US);
}

#[test]
fn the_probe_reads_ids_first_and_the_poll_four_registers() {
    let l = p100_layout();
    let mut f = fake();
    // Card 0a idle: slot 200 mA / 12.336 V on input 1, 8-pin 2160 mA / 12.328 V on input 3.
    let slot = reading(200, 12_336, 0x200);
    let pin8 = reading(2160, 12_328, 0x200);
    f.devs[0].regs[1] = slot.shunt_raw;
    f.devs[0].regs[2] = slot.bus_raw;
    f.devs[0].regs[5] = pin8.shunt_raw;
    f.devs[0].regs[6] = pin8.bus_raw;
    let p = probe(&mut f, &l, &mut |_| {});
    f.check_transactions();
    assert!(p.sensors[0].identified() && p.sensors[1].identified());
    assert_eq!(p.sensors[0].config, 0x7127);
    assert_eq!(p.sensors[0].inputs[0], slot);
    assert!(p.board_mw.unwrap().abs_diff(34_025) <= 2);
    assert_eq!(poll_refusal(&l, &p), None);
    // IDs, configuration, then shunt/bus pairs: 2 + 1 + 6 per sensor.
    let pointers: Vec<u8> = f
        .txns
        .iter()
        .filter(|t| t.addr == 0x80)
        .map(|t| t.written[0])
        .collect();
    assert_eq!(pointers, [0xfe, 0xff, 0x00, 1, 2, 3, 4, 5, 6]);
    assert_eq!(f.txns.len(), 2 * 18);

    let mut f2 = fake();
    f2.devs = std::mem::take(&mut f.devs);
    let mw = poll(&mut f2, &l, &mut |_| {}).unwrap().unwrap();
    assert!(mw.abs_diff(34_025) <= 2, "{mw}");
    let pointers: Vec<(u8, u8)> = f2
        .txns
        .iter()
        .filter(|t| t.addr & 1 == 0)
        .map(|t| (t.addr, t.written[0]))
        .collect();
    assert_eq!(pointers, [(0x80, 1), (0x80, 2), (0x80, 5), (0x80, 6)]);
    f2.check_transactions();
}

#[test]
fn a_sensor_with_other_ids_gets_nothing_but_the_id_reads() {
    let l = p100_layout();
    let mut f = fake();
    f.devs[0].regs[0xff] = 0x2260; // an INA226
    let p = probe(&mut f, &l, &mut |_| {});
    f.check_transactions();
    let to_first: Vec<u8> = f
        .txns
        .iter()
        .filter(|t| t.addr == 0x80)
        .map(|t| t.written[0])
        .collect();
    assert_eq!(to_first, [0xfe, 0xff]);
    assert_eq!(poll_refusal(&l, &p), Some(PollRefusal::NotIdentified(0)));
}

#[test]
fn a_configuration_that_does_not_convert_refuses_polling_without_a_write() {
    let l = p100_layout();
    let mut f = fake();
    f.devs[0].regs[0] = 0x7120; // power-down
    let p = probe(&mut f, &l, &mut |_| {});
    f.check_transactions();
    assert_eq!(poll_refusal(&l, &p), Some(PollRefusal::Config(0)));
    // Converting but the voltages read 0: not believable.
    let mut f = fake();
    let p = probe(&mut f, &l, &mut |_| {});
    assert_eq!(poll_refusal(&l, &p), Some(PollRefusal::Implausible));
}

#[test]
fn a_missing_sensor_ends_the_probe() {
    let l = p100_layout();
    let mut f = Fake::new(2, &[0x41]);
    let p = probe(&mut f, &l, &mut |_| {});
    assert_eq!(p.sensors[0].error, Some(BusError::NoAck(0)));
    assert_eq!(f.txns.len(), 1);
    assert_eq!(poll_refusal(&l, &p), Some(PollRefusal::NotIdentified(0)));
    f.check_transactions();
}

#[test]
fn the_watch_sees_a_quiet_port_and_any_activity() {
    let mut f = fake();
    let mut gaps = 0;
    let w = watch(&mut f, 2, 4, 10, || gaps += 1).unwrap();
    assert_eq!((w.samples, w.active, gaps), (40, 0, 3));
    assert!(w.quiet());
    assert!(f.writes.is_empty());
    let mut f = fake();
    f.cntl = 0x4000_0000;
    assert!(!watch(&mut f, 2, 1, 5, || {}).unwrap().quiet());
    let mut f = fake();
    f.other_low_from_rise = Some(0);
    assert!(!watch(&mut f, 2, 1, 5, || {}).unwrap().quiet());
    let mut f = fake();
    f.extra = 1 << 8;
    assert!(!watch(&mut f, 2, 1, 5, || {}).unwrap().quiet());
}

#[test]
fn polling_stops_on_contention_at_once_and_after_three_failures() {
    let mut p = Poller::default();
    assert_eq!(p.book(Ok(Some(30_000))), Some(30_000));
    assert_eq!(p.book(Err(BusError::NoAck(0))), None);
    assert_eq!(p.book(Ok(None)), None);
    assert_eq!(p.stopped, None);
    assert_eq!(p.book(Err(BusError::Stretch)), None);
    assert_eq!(p.stopped, Some(7));
    assert_eq!(p.book(Ok(Some(30_000))), None);
    assert_eq!(p.samples_word(), 1 << 16 | 3);

    let mut p = Poller::default();
    p.book(Err(BusError::Busy(0x2000_0000)));
    assert_eq!(p.stopped, Some(4));
    let mut p = Poller::default();
    p.book(Err(BusError::Arbitration));
    assert_eq!(p.stopped, Some(8));
    // The port may still be driven: no further poll.
    let mut p = Poller::default();
    p.book(Err(BusError::Unrestored));
    assert_eq!(p.stopped, Some(9));
    assert_eq!(p.book(Ok(Some(30_000))), None);
    // A good sample in between resets the run.
    let mut p = Poller::default();
    for _ in 0..10 {
        p.book(Ok(None));
        p.book(Ok(None));
        p.book(Ok(Some(1)));
    }
    assert_eq!(p.stopped, None);
}

/// Forwards to a fake port, but refuses the restore: the write of 0 to the override register
/// (the value found, which the fake port reports as 0).
struct FailRestore(Fake);

impl RegisterIo for FailRestore {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.0.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        if offset == override_reg(2) && value == 0 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        self.0.write32(offset, value)
    }
}

#[test]
fn a_failed_restore_of_the_override_is_an_error_even_after_a_good_transfer() {
    let mut f = FailRestore(fake());
    f.0.devs[0].regs[3] = 0x1234;
    assert_eq!(rd(&mut f, 0x40, 0x03), Err(BusError::Unrestored));
}

#[test]
fn a_failed_restore_outranks_a_failed_transfer() {
    // No device at 0x40: the transfer fails with NoAck, and the restore fails too.
    let mut f = FailRestore(Fake::new(2, &[0x41]));
    assert_eq!(rd(&mut f, 0x40, 0x01), Err(BusError::Unrestored));
    f.0.check_transactions();
}

#[test]
fn a_failed_stop_after_a_good_read_is_an_error() {
    // SCL is held low from the rise that follows the NACK on the last byte, so the STOP's
    // clock cannot go high.
    let mut f = fake();
    f.devs[0].regs[3] = 0x1234;
    f.scl_stuck_from_rise = Some(47);
    assert_eq!(rd(&mut f, 0x40, 0x03), Err(BusError::Stretch));
    f.check_transactions();
}

#[test]
fn another_master_holding_sda_on_the_final_nack_is_arbitration() {
    // The 46th rising edge is the NACK after the last data byte: SDA is low for it from there.
    let mut f = fake();
    f.other_low_from_rise = Some(46);
    assert_eq!(rd(&mut f, 0x40, 0x01), Err(BusError::Arbitration));
    f.close();
    f.check_transactions();
    assert_eq!(f.writes.last(), Some(&(0xd054, 0)));
}

/// Idle when first looked at; after our enable write another master holds SCL low.
struct LowAfterEnable {
    writes: Vec<u32>,
}

impl RegisterIo for LowAfterEnable {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        if offset == cntl_reg(2) {
            return Ok(0);
        }
        Ok(if self.writes.is_empty() {
            SCL_IN | SDA_IN
        } else {
            SDA_IN
        })
    }
    fn write32(&mut self, _offset: u32, value: u32) -> Result<(), NvStatus> {
        self.writes.push(value);
        Ok(())
    }
}

#[test]
fn a_line_held_low_after_our_enable_is_released_without_clocking() {
    let mut f = LowAfterEnable { writes: Vec::new() };
    assert_eq!(rd(&mut f, 0x40, 0x01), Err(BusError::NotIdle(SDA_IN)));
    // The enable write, then the restore of the value found (0): no START, no SCL edge.
    assert_eq!(f.writes, [ENABLE | SCL_OUT | SDA_OUT, 0]);
}

#[test]
fn a_bus_error_on_the_second_sensor_refuses_polling() {
    let mut l = p100_layout();
    // Both board inputs on sensor 0; sensor 1 is the one with the error.
    l.board = [
        Input {
            sensor: 0,
            input: 0,
        },
        Input {
            sensor: 0,
            input: 2,
        },
    ];
    let good = SensorProbe {
        mfg: MFG_ID_TI,
        die: DIE_ID_INA3221,
        config: 0x7127,
        inputs: [Reading::default(); 3],
        error: None,
    };
    let mut p = Probe {
        sensors: [
            good,
            SensorProbe {
                error: Some(BusError::Busy(0x2000_0000)),
                ..good
            },
        ],
        board_mw: Some(30_000),
    };
    assert_eq!(poll_refusal(&l, &p), Some(PollRefusal::NotIdentified(1)));
    p.sensors[1].error = None;
    assert_eq!(poll_refusal(&l, &p), None);
}
