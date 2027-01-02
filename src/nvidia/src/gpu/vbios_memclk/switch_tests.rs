//! Expected steps are what stock 580.178.04's own code built (`switch_vectors.txt`), with the register values that it
//! read. The images are the made ones of the word tests, with the table entries that the boards use put into them.

extern crate std;
use std::collections::BTreeMap;
use std::format;
use std::string::String;
use std::vec::Vec;

use super::super::tests::{Board, Rom, CLOCK, GM107, HEADER, INFO, PASCAL, TWEAK};
use super::*;
use crate::le;

/// The value of 0x17e298 that the GDDR5X cases of stock have.
const FAST_L2: u32 = 0x1551_1554;

#[derive(Clone)]
struct Case {
    mhz: u32,
    name: &'static str,
    state: State,
    regs: BTreeMap<u32, u32>,
    steps: Vec<&'static str>,
}

/// The entries of a used row of the clock table, and its timing entry.
#[derive(Clone)]
struct Row {
    base: Vec<u8>,
    strap: Vec<u8>,
    timing: Vec<u8>,
}

#[derive(Clone)]
struct Recorded {
    name: &'static str,
    chip: u32,
    strap: u32,
    /// The strap entry of a clock row that counts.
    group: usize,
    info_size: usize,
    timing_size: usize,
    info: Vec<u8>,
    clock: Vec<u8>,
    edc: u8,
    gpio: (u8, u8, Vec<Vec<u8>>),
    rows: Vec<Row>,
    cases: Vec<Case>,
}

fn hex(text: &str) -> u32 {
    u32::from_str_radix(text, 16).expect(text)
}

fn bytes(text: &str) -> Vec<u8> {
    let pair = |i| hex(&text[i..i + 2]) as u8;
    (0..text.len()).step_by(2).map(pair).collect()
}

fn boards() -> Vec<Recorded> {
    let mut boards: Vec<Recorded> = Vec::new();
    let lines = include_str!("switch_vectors.txt").lines();
    for line in lines.filter(|line| !line.starts_with('#')) {
        let (key, rest) = line.split_once(' ').expect(line);
        let mut words = rest.split(' ');
        let mut next = || words.next().expect(line);
        if key == "board" {
            let name = next();
            let chip = hex(next());
            let mut number = || next().parse::<u32>().expect(line);
            let (strap, group, info, timing) = (number(), number(), number(), number());
            boards.push(Recorded {
                name,
                chip,
                strap,
                group: group as usize,
                info_size: info as usize,
                timing_size: timing as usize,
                info: Vec::new(),
                clock: Vec::new(),
                edc: 0,
                gpio: (0, 0, Vec::new()),
                rows: Vec::new(),
                cases: Vec::new(),
            });
            continue;
        }
        let board = boards.last_mut().expect(line);
        match key {
            "info" => board.info = bytes(next()),
            "clock" => board.clock = bytes(next()),
            "edc" => board.edc = hex(next()) as u8,
            "gpio" => {
                let version = next().parse().expect(line);
                let size = next().parse().expect(line);
                let entries = words.filter(|w| !w.is_empty()).map(bytes).collect();
                board.gpio = (version, size, entries);
            }
            "row" => {
                let (base, strap, timing) = (bytes(next()), bytes(next()), bytes(next()));
                board.rows.push(Row {
                    base,
                    strap,
                    timing,
                });
            }
            "case" => {
                let mut number = || next().parse::<u32>().expect(line);
                let mhz = number();
                let state = State {
                    trained: number() != 0,
                    fbp_mask: number(),
                    last_train_khz: number(),
                    retrain_once: number() != 0,
                    slot_at_load: number(),
                    load_mhz: number(),
                    train_config_dll: 0,
                    train_config_data: 0,
                    stop_delay_us: 0,
                    fast_l2: FAST_L2,
                };
                let name = rest.splitn(8, ' ').last().expect(line);
                let (regs, steps) = (BTreeMap::new(), Vec::new());
                board.cases.push(Case {
                    mhz,
                    name,
                    state,
                    regs,
                    steps,
                });
            }
            "reg" => {
                let case = board.cases.last_mut().expect(line);
                for word in rest.split(' ') {
                    let (address, value) = word.split_once('=').expect(line);
                    case.regs.insert(hex(address), hex(value));
                }
            }
            "step" => {
                let case = board.cases.last_mut().expect(line);
                case.steps.extend(rest.split(' '));
            }
            _ => panic!("{line}"),
        }
    }
    boards
}

impl Recorded {
    fn image(&self) -> Rom {
        let dummy = Board {
            chip: self.chip,
            strap: self.strap,
            kind: 3,
            info3: 3,
            limit: 0,
            pll: if self.chip < 0x130 { &GM107 } else { &PASCAL },
            scripts: &[],
        };
        let (rows, group) = (self.rows.len(), self.group);
        let mut rom = Rom::new(&dummy, rows, group + 1, group);

        rom.put(INFO, &[0x10, 7, self.info_size as u8, 1, 0x08]);
        rom.put(INFO + 7, &self.info);

        let base = self.rows[0].base.len();
        let stride = base + (group + 1) * 11;
        let header = [
            0x11,
            HEADER as u8,
            base as u8,
            11,
            group as u8 + 1,
            rows as u8,
        ];
        rom.put(CLOCK, &header);
        rom.put(CLOCK + 6, &self.clock);
        let tweak = [0x20, 6, self.timing_size as u8, 12, 1, rows as u8 + 1];
        rom.put(TWEAK, &tweak);
        for (i, row) in self.rows.iter().enumerate() {
            let at = CLOCK + HEADER + i * stride;
            rom.put(at, &row.base);
            rom.put(at + base + group * 11, &row.strap);
            // The timing entry of this row is number i + 1 of the made table.
            rom.put(at + base + group * 11, &[i as u8 + 1]);
            rom.put(TWEAK + 6 + (i + 1) * (self.timing_size + 12), &row.timing);
        }

        // BIT 'i', with byte 0x25.
        rom.put(0x124, &[b'i', 1, 0x30, 0, 0x80, 0x02, 0, 0]);
        rom.put(0x10a, &[4, 0]);
        let sum = rom.bytes[0x100..0x10c].iter();
        let sum = sum.fold(0u8, |a, b| a.wrapping_add(*b));
        rom.put(0x10b, &[0u8.wrapping_sub(sum)]);
        rom.put(0x280 + 0x25, &[self.edc]);

        // A DCB with the GPIO entries of the two memory voltage lines.
        rom.put16(0x36, 0x1c00);
        rom.put(0x1c00, &[0x41, 27, 0, 8, 0, 0, 0xcb, 0xbd, 0xdc, 0x4e]);
        rom.put16(0x1c0a, 0x1c40);
        let (version, size, entries) = &self.gpio;
        rom.put(0x1c40, &[*version, 6, entries.len() as u8, *size, 0, 0]);
        for (i, entry) in entries.iter().enumerate() {
            rom.put(0x1c46 + i * usize::from(*size), entry);
        }
        rom
    }
}

/// A case with its image, for a test to change.
struct Setup {
    board: Recorded,
    case: Case,
}

fn setup(board: &str, case: &str) -> Setup {
    let board = boards().into_iter().find(|b| b.name == board).expect(board);
    let found = board.cases.iter().find(|c| c.name == case).expect(case);
    Setup {
        case: found.clone(),
        board,
    }
}

impl Setup {
    /// The row of the target clock: the one with the lowest maximum that holds it.
    fn target(&mut self) -> &mut Row {
        let mhz = self.case.mhz as u16;
        let max = |row: &Row| le::u16(&row.base, 2) & 0x3fff;
        let rows = self.board.rows.iter_mut().filter(|row| max(row) >= mhz);
        rows.min_by_key(|row| max(row)).expect("row")
    }

    fn reg(&mut self, address: u32) -> &mut u32 {
        self.case.regs.get_mut(&address).expect("register")
    }

    fn run_in(&self, rom: &Rom, room: &mut Room) -> (Result<(), SwitchRefusal>, Vec<Step>) {
        let read = |at: u32| le::get::u32(&rom.bytes, at as usize);
        let mut image = VbiosImage::open(read, false).expect("image");
        let chip = BootId::from_pmc_boot(0, self.board.chip << 20);
        let mut asked = Vec::new();
        let mut registers = |address| {
            assert!(!asked.contains(&address), "{address:#x} asked twice");
            asked.push(address);
            self.case.regs.get(&address).copied()
        };
        let mut steps = Vec::new();
        let result = memory_switch_steps(
            &mut image,
            chip,
            (self.board.strap, self.case.mhz),
            &self.case.state,
            &mut registers,
            room,
            &mut |step| steps.push(step),
        );
        (result, steps)
    }

    fn run(&self) -> (Result<(), SwitchRefusal>, Vec<Step>) {
        self.run_in(&self.board.image(), &mut std::boxed::Box::new(Room::EMPTY))
    }

    /// The refusal, which comes before any step.
    fn refusal(&self) -> SwitchRefusal {
        let (result, steps) = self.run();
        assert_eq!(steps, [], "steps before a refusal");
        result.expect_err("steps")
    }
}

/// The steps in the form of the vectors. Stock sets the value and the address of a poll only when they are not those
/// of the poll before, and any write ends that.
fn text(steps: &[Step]) -> Vec<String> {
    let (mut polled_value, mut polled_address) = (None, None);
    let mut out = Vec::new();
    for &step in steps {
        let last = match step {
            Step::Write { address, value } => {
                (polled_value, polled_address) = (None, None);
                format!("{address:x}={value:x}")
            }
            Step::Delay { ns } => format!("d{ns}"),
            Step::Wait { ns } => format!("w{ns:x}"),
            Step::Poll {
                address,
                mask,
                value,
                timeout_ns,
            } => {
                if polled_value.replace(value) != Some(value) {
                    out.push(format!("v{value:x}"));
                }
                if polled_address.replace(address) != Some(address) {
                    out.push(format!("a{address:x}"));
                }
                format!("p{mask:x},{timeout_ns:x}")
            }
            Step::Op0b(value) => format!("b{value:x}"),
            Step::Op16 => "e0".into(),
            Step::Op20 { stop } => format!("s{}", u32::from(stop)),
            Step::Op22(value) => format!("y{value:x}"),
            Step::Op34(value) => format!("z{value:x}"),
        };
        out.push(last);
    }
    out
}

/// Also with the clock rows in reverse order: stock sorts them before it uses them. For the GTX 1080 Ti, an offline run
/// of stock with the rows of its VBIOS in reverse order gave the same steps.
#[test]
fn the_steps_are_those_of_stock() {
    // One room for all, as a driver may keep it.
    let mut room = std::boxed::Box::new(Room::EMPTY);
    let mut cases = 0;
    let both = boards().into_iter().flat_map(|board| {
        let mut reversed = board.clone();
        reversed.rows.reverse();
        [(board, "sorted"), (reversed, "reversed")]
    });
    for (board, rows) in both {
        let rom = board.image();
        for case in &board.cases {
            let setup = Setup {
                board: board.clone(),
                case: case.clone(),
            };
            let (result, steps) = setup.run_in(&rom, &mut room);
            let name = format!("{} ({rows} rows): {}", board.name, case.name);
            assert_eq!(result, Ok(()), "{name}");
            let text = text(&steps);
            let differs = text.iter().zip(&case.steps).position(|(a, b)| a != b);
            let at = differs.unwrap_or(text.len().min(case.steps.len()));
            assert_eq!(
                text.get(at).map(String::as_str),
                case.steps.get(at).copied(),
                "{name}, step {at}"
            );
            cases += 1;
        }
    }
    assert_eq!(cases, 2 * 12);
}

/// `run_in` checks that no register is asked twice. A register that the reader does not have, early or late in the
/// script, refuses the whole switch.
#[test]
fn a_missing_register_is_refused_before_any_step() {
    for (board, case) in [
        ("p40", "405 from high, patterns old"),
        ("gm107", "2700 from after 405, patterns old"),
        ("g1080ti", "5505 from low, patterns old"),
    ] {
        let full = setup(board, case);
        for &address in full.case.regs.keys() {
            let mut setup = setup(board, case);
            setup.case.regs.remove(&address);
            assert_eq!(setup.refusal(), SwitchRefusal::Register(address), "{board}");
        }
    }
}

/// P40, down from the DRAM PLL to the reference PLL, which gets new settings.
fn down() -> Setup {
    setup("p40", "405 from high, patterns old")
}

/// P40, up to the DRAM PLL.
fn up() -> Setup {
    setup("p40", "3615 from low, patterns loaded")
}

/// The write that ends the self refresh command of 0x..200 is also its value for the later steps, if the register had
/// the command bit at the start.
#[test]
fn the_self_refresh_command_ends_once() {
    let after_entry = |setup: &Setup| {
        let (result, steps) = setup.run();
        assert_eq!(result, Ok(()));
        let entry = |step: &Step| {
            matches!(
                step,
                Step::Write {
                    address: 0x9a_0314,
                    value: 1
                }
            )
        };
        let at = steps.iter().position(entry).expect("self refresh entry");
        steps[at..].to_vec()
    };
    let mut setup = down();
    let plain = after_entry(&setup);
    *setup.reg(0x90_0200) |= 0x8000_0000;
    assert_eq!(after_entry(&setup), plain);
}

#[test]
fn refused_what_the_words_refuse() {
    let mut setup = down();
    setup.board.strap = 3;
    assert_eq!(setup.refusal(), SwitchRefusal::Words(Refusal::NoStrapEntry));
}

#[test]
fn refused_chip() {
    // GM204 has words, but no switch.
    let mut setup = setup("gm107", "405 from after 2700, patterns old");
    setup.board.chip = 0x124;
    assert_eq!(setup.refusal(), SwitchRefusal::Chip);
}

#[test]
fn refused_memory_entries() {
    let setup = down();
    let mut rom = setup.board.image();
    rom.put(INFO + 3, &[2]);
    rom.put(INFO + 7 + setup.board.info_size, &setup.board.info);
    let (result, steps) = setup.run_in(&rom, &mut std::boxed::Box::new(Room::EMPTY));
    assert_eq!(
        (result, steps.len()),
        (Err(SwitchRefusal::MemoryEntries), 0)
    );
}

#[test]
fn refused_board_data() {
    // No clock limit in the entry.
    let mut short = down();
    short.board.info_size = 5;
    short.board.info.truncate(5);
    let version = SwitchRefusal::BoardData(VbiosError::Version);
    assert_eq!(short.refusal(), version);
    // No BIT 'i' token.
    let setup = down();
    let mut rom = setup.board.image();
    rom.put(0x124, b"x");
    let (result, _) = setup.run_in(&rom, &mut std::boxed::Box::new(Room::EMPTY));
    assert!(matches!(result, Err(SwitchRefusal::BoardData(_))));
}

/// No script of a board comes near the room or lacks a word, so the builder is filled by hand.
#[test]
fn refused_word_and_register_room() {
    let setup = down();
    let rom = setup.board.image();
    let read = |at: u32| le::get::u32(&rom.bytes, at as usize);
    let mut image = VbiosImage::open(read, false).expect("image");
    let chip = BootId::from_pmc_boot(0, setup.board.chip << 20);
    let clock = (setup.board.strap, setup.case.mhz);
    let mut room = std::boxed::Box::new(Room::EMPTY);
    let Room {
        words,
        own,
        used,
        registers,
    } = &mut *room;
    let source = words_of(&mut image, chip, clock, (own, used), words).expect("words");
    let mut builder = Builder {
        read: &mut |_| None,
        emit: &mut |_| {},
        live: false,
        refused: None,
        words,
        registers,
        len: 0,
        own,
        used,
        state: &setup.case.state,
        source: &source,
        chip: setup.board.chip,
        mhz: setup.case.mhz,
        flags: 0,
        slots: 0,
        early_348: false,
        pulse: false,
        settle_us: 0,
        from_dram: false,
    };
    for index in 0..MAX_REGISTERS as u32 {
        builder.keep(0x10_0000 + 4 * index, 0);
    }
    assert_eq!(builder.refused, None);
    builder.keep(0x20_0000, 0);
    assert_eq!(builder.refused, Some(SwitchRefusal::RegisterRoom));
    builder.refused = None;
    // No word has this register.
    assert_eq!(builder.value(0x7fc), 0);
    assert_eq!(builder.refused, Some(SwitchRefusal::Word(0x9a_07fc)));
}

#[test]
fn refused_clock_source() {
    let mut setup = down();
    *setup.reg(0x13_73f4) &= !3;
    assert_eq!(setup.refusal(), SwitchRefusal::ClockSource);
}

#[test]
fn refused_partitions() {
    let mut setup = down();
    for mask in [0, 0x1_0000, 0x1_0001] {
        setup.case.state.fbp_mask = mask;
        assert_eq!(setup.refusal(), SwitchRefusal::Partitions, "{mask:#x}");
    }
}

#[test]
fn refused_short_entries() {
    let mut setup = down();
    for row in &mut setup.board.rows {
        row.base.truncate(19);
    }
    assert_eq!(setup.refusal(), SwitchRefusal::ShortEntries);
    let mut setup = down();
    setup.board.timing_size = 51;
    for row in &mut setup.board.rows {
        row.timing.truncate(51);
    }
    assert_eq!(setup.refusal(), SwitchRefusal::ShortEntries);
}

#[test]
fn refused_script_slot() {
    let mut setup = down();
    setup.case.state.slot_at_load = 3;
    assert_eq!(setup.refusal(), SwitchRefusal::ScriptSlot);
    // The second list has two slots.
    let mut setup = down();
    setup.target().base[0x13] = 2;
    assert_eq!(setup.refusal(), SwitchRefusal::ScriptSlot);
}

/// The row of the clock at load has script `script` and no timing entry for the strap, so it is not a used row.
#[test]
fn refused_script_of_an_unused_row() {
    let run = |script: u8| {
        let mut setup = down();
        let mut row = setup.board.rows[0].clone();
        row.base[2..4].copy_from_slice(&[0xff, 0x3f]);
        row.base[17] = row.base[17] & !0xc | script << 2;
        setup.board.rows.push(row);
        setup.case.state.load_mhz = 0;
        let mut rom = setup.board.image();
        let (base, entries) = (setup.board.rows[0].base.len(), setup.board.group + 1);
        let last = CLOCK + HEADER + (setup.board.rows.len() - 1) * (base + entries * 11);
        rom.put(last + base + setup.board.group * 11, &[0xff]);
        setup.run_in(&rom, &mut std::boxed::Box::new(Room::EMPTY))
    };
    assert_eq!(run(2).0, Ok(()));
    assert_eq!(run(3), (Err(SwitchRefusal::ScriptSlot), Vec::new()));
}

#[test]
fn refused_stop_delay() {
    let mut setup = down();
    setup.case.state.stop_delay_us = 1;
    assert_eq!(setup.refusal(), SwitchRefusal::StopDelay);
}

#[test]
fn refused_training_override() {
    for dll in [true, false] {
        let mut setup = down();
        match dll {
            true => setup.case.state.train_config_dll = 1,
            false => setup.case.state.train_config_data = 1,
        }
        assert_eq!(setup.refusal(), SwitchRefusal::TrainingOverride);
    }
}

#[test]
fn refused_vendor_sequence() {
    let mut setup = down();
    setup.board.info[3] |= 0x10;
    assert_eq!(setup.refusal(), SwitchRefusal::VendorSequence);
}

#[test]
fn refused_reference_divider() {
    for (byte, bit) in [(2, 0x40), (7, 0x10)] {
        let mut setup = down();
        setup.target().strap[byte] |= bit;
        assert_eq!(setup.refusal(), SwitchRefusal::ReferenceDivider);
    }
}

#[test]
fn refused_dram_pll_power_up() {
    let mut setup = up();
    *setup.reg(0x13_2000) &= !0x1_0000;
    assert_eq!(setup.refusal(), SwitchRefusal::DramPllPowerUp);
}

#[test]
fn refused_pll_bit_4() {
    let mut setup = down();
    *setup.reg(0x13_2020) |= 0x10;
    assert_eq!(setup.refusal(), SwitchRefusal::PllBit4);
}

#[test]
fn refused_spread_off() {
    let mut setup = down();
    setup.target().base[17] &= !1;
    assert_eq!(setup.refusal(), SwitchRefusal::SpreadOff);
}

#[test]
fn refused_voltage_pulse() {
    // The P40 has no FBVDDQ line that changes.
    let mut setup = down();
    setup.board.clock[0] |= 4;
    assert_eq!(setup.refusal(), SwitchRefusal::VoltagePulse);
}

#[test]
fn refused_settle_default() {
    let mut setup = setup("g1070ti", "4004 from low, patterns old");
    setup.board.clock[1] = 0;
    assert_eq!(setup.refusal(), SwitchRefusal::SettleDefault);
}

#[test]
fn refused_hub_flush() {
    // Only the words of GM107 have bit 2 of 0x100770.
    let mut setup = setup("gm107", "405 from after 2700, patterns old");
    *setup.reg(0x10_0770) ^= 4;
    assert_eq!(setup.refusal(), SwitchRefusal::HubFlush);
}

#[test]
fn refused_mode_register_bits() {
    // A row that uses MR1 bits 1:0.
    let mut setup = down();
    setup.target().timing[47] |= 1;
    assert_eq!(setup.refusal(), SwitchRefusal::ModeRegisterBits);
}

#[test]
fn refused_strap_byte_1() {
    let mut setup = down();
    setup.target().strap[1] |= 0x80;
    assert_eq!(setup.refusal(), SwitchRefusal::StrapByte1);
}

#[test]
fn refused_strap_byte_3() {
    let mut setup = down();
    setup.target().strap[3] &= 0x0f;
    assert_eq!(setup.refusal(), SwitchRefusal::StrapByte3);
}

#[test]
fn refused_edc() {
    let mut setup = setup("g1080ti", "5505 from low, patterns old");
    setup.board.edc |= 0x40;
    assert_eq!(setup.refusal(), SwitchRefusal::Edc);
}

#[test]
fn refused_training_kind() {
    let mut setup = down();
    setup.target().strap[7] |= 0x0c;
    assert_eq!(setup.refusal(), SwitchRefusal::TrainingKind);
}

#[test]
fn refused_extra_training() {
    let mut setup = up();
    let strap = &mut setup.target().strap;
    strap[7] = strap[7] & !0x0c | 0x28;
    setup.case.state.retrain_once = true;
    assert_eq!(setup.refusal(), SwitchRefusal::ExtraTraining);
}

#[test]
fn refused_short_training_patterns() {
    let mut setup = down();
    let row = setup.target();
    row.strap[7] &= !0x0c;
    row.base[8] |= 0x10;
    assert_eq!(setup.refusal(), SwitchRefusal::ShortTrainingPatterns);
}

#[test]
fn refused_no_one_shot() {
    let mut setup = down();
    setup.target().strap[8] |= 0x10;
    assert_eq!(setup.refusal(), SwitchRefusal::NoOneShot);
}

#[test]
fn refused_memory_state() {
    let mut setup = down();
    *setup.reg(0x9a_0978) ^= 0x80_0000;
    assert_eq!(setup.refusal(), SwitchRefusal::MemoryState);
}

#[test]
fn refused_unflagged_bits() {
    // No row of these boards uses bit 12 of 0x..200.
    let mut setup = down();
    *setup.reg(0x90_0200) &= !0x1000;
    assert_eq!(setup.refusal(), SwitchRefusal::UnflaggedBits(0x9a_0200));
}

#[test]
fn refused_unseen_write() {
    let mut setup = down();
    *setup.reg(0x9a_0b00) = 0;
    assert_eq!(setup.refusal(), SwitchRefusal::UnseenWrite(0x9a_0b00));
}
