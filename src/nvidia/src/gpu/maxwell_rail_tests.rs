//! Expected values: the cases of the Python reference (`test_mapvolt.py` of vbios-lab), voltages
//! measured under stock and bytes of real images.

use super::*;
use crate::gpu::vbios_vdt50::{vdt50, vdt50_round_up};
extern crate std;
use std::{vec, vec::Vec};

/// Offsets of the tables in [`Rom`].
pub(crate) const PSTATES: usize = 0x400;
pub(crate) const CSTEP: usize = 0x600;
const BOOST: usize = 0x800;
const REGULATOR: usize = 0x900;
const MAP: usize = 0x1000;
/// Data of the BIT `'P'` and `'i'` tokens.
const PERF: usize = 0x200;
const INFO: usize = 0x300;

/// A VBIOS image with a BIT directory, tokens `'P'` and `'i'`, and pointers to the tables.
pub(crate) struct Rom(pub(crate) Vec<u8>);

impl Rom {
    pub(crate) fn new() -> Self {
        let mut rom = Self(vec![0; 0x2000]);
        rom.put(0x100, b"\xff\xb8BIT\0\x00\x01\x0c\x06\x02");
        rom.put(0x10c, &[b'P', 2, 0x38, 0, 0x00, 0x02]);
        rom.put(0x112, &[b'i', 2, 0x50, 0, 0x00, 0x03]);
        let sum = rom.0[0x100..0x10c]
            .iter()
            .fold(0u8, |a, b| a.wrapping_add(*b));
        rom.0[0x10b] = 0u8.wrapping_sub(sum);
        for (slot, table) in [
            (0x00, PSTATES),
            (0x0c, REGULATOR),
            (0x20, MAP),
            (0x30, BOOST),
            (0x34, CSTEP),
        ] {
            rom.put32(PERF + slot, table as u32);
        }
        rom
    }

    pub(crate) fn put(&mut self, at: usize, bytes: &[u8]) {
        self.0[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn put16(&mut self, at: usize, value: u16) {
        self.put(at, &value.to_le_bytes());
    }

    fn put32(&mut self, at: usize, value: u32) {
        self.put(at, &value.to_le_bytes());
    }

    pub(crate) fn image(&self) -> VbiosImage<impl FnMut(u32) -> Option<u32> + '_> {
        VbiosImage::open(|at| crate::le::get::u32(&self.0, at as usize), true).unwrap()
    }

    /// Project and board SKU in BIT `'i'`.
    fn project(&mut self, name: &[u8; 8]) {
        self.put(INFO + 0x34, name);
    }

    /// P-state table 4.0 with four clock entries, from P-state bytes and words at byte 2.
    fn pstates(&mut self, rows: &[(u8, u16)]) {
        self.put(PSTATES, &[0x40, 8, 4, 4, 4, rows.len() as u8, 0x80, 0]);
        for (i, &(pstate, word)) in rows.iter().enumerate() {
            let at = PSTATES + 8 + 20 * i;
            self.0[at] = pstate;
            self.put16(at + 2, word);
        }
    }

    /// CSTEP table from range rows (level and domain word, first, last) and steps (MHz, entry).
    pub(crate) fn cstep(&mut self, ranges: &[(u16, u8, u8)], steps: &[(u16, u8)]) {
        let header = [0x10, 7, 4, ranges.len() as u8, 5, steps.len() as u8, 0];
        self.put(CSTEP, &header);
        for (i, &(word, first, last)) in ranges.iter().enumerate() {
            let at = CSTEP + 7 + 4 * i;
            self.put16(at, word);
            self.put(at + 2, &[first, last]);
        }
        for (i, &(mhz, entry)) in steps.iter().enumerate() {
            let at = CSTEP + 7 + 4 * ranges.len() + 5 * i;
            self.put16(at, mhz);
            self.0[at + 4] = entry;
        }
    }

    /// Voltage Descriptor Table 5.0: the mode, the dword at 6 and the four dwords from 10 on.
    fn regulator(&mut self, mode: u8, word6: u32, dwords: [u32; 4]) {
        self.put(REGULATOR, &[0x50, 29, 4, 0, mode]);
        self.put32(REGULATOR + 6, word6);
        for (i, dword) in dwords.into_iter().enumerate() {
            self.put32(REGULATOR + 10 + 4 * i, dword);
        }
    }

    /// The PWM regulator of a GTX 750 Ti and of a Quadro K2200: 600 to 1200 mV in 96 steps.
    fn pwm_regulator(&mut self) {
        self.regulator(3, 1_125_000, [600_000, 1_200_000, 600_000, 600_000]);
    }

    /// Voltage map with header bytes 7, 8 and 12 and word 10.
    fn map(&mut self, [byte7, byte8, byte12]: [u8; 3], word10: u16, rows: &[Row]) {
        let count = rows.len() as u8;
        self.put(MAP, &[0x20, 13, 34, count, 1, 0, 0, byte7, byte8, 0]);
        self.put16(MAP + 10, word10);
        self.0[MAP + 12] = byte12;
        for (i, row) in rows.iter().enumerate() {
            let at = MAP + 13 + 34 * i;
            self.put(at, &[row.mode, row.link]);
            self.put32(at + 2, row.min as u32 & 0x3f_ffff);
            self.put32(at + 6, row.max as u32 & 0x3f_ffff);
            for (k, value) in row.c.into_iter().enumerate() {
                self.put32(at + 10 + 4 * k, value as u32);
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Row {
    mode: u8,
    link: u8,
    min: i32,
    max: i32,
    c: [i32; 6],
}

fn row(mode: u8, link: u8, [min, max]: [i32; 2], c: &[i32]) -> Row {
    let mut all = [0; 6];
    all[..c.len()].copy_from_slice(c);
    Row {
        mode,
        link,
        min,
        max,
        c: all,
    }
}

const UNUSED: Row = Row {
    mode: 0,
    link: 0xff,
    min: 0,
    max: 0,
    c: [0; 6],
};

/// `flat` of the reference: `uv` microvolts plus `slope` per 10 units of speedo.
fn flat(uv: i32, slope: i32) -> Row {
    row(0, 0xff, [600_000, 1_300_000], &[uv * 10, slope])
}

/// `board()` of the reference: three clock steps on the entries 3 to 5 and the P-state minimum on
/// entry 6.
fn board_rows() -> [Row; 7] {
    [
        flat(1_250_000, 0),
        flat(1_200_000, 0),
        flat(1_300_000, 0),
        flat(700_000, 0),
        flat(806_000, 100),
        flat(1_010_000, 0),
        flat(750_000, 0),
    ]
}

/// A signed voltage of 22 bits, as the regulator table has it.
fn volt22(uv: i32) -> u32 {
    uv as u32 & 0x3f_ffff
}

fn board_rom(rows: &[Row], word10: u16) -> Rom {
    let mut rom = Rom::new();
    rom.pstates(&[(15, 0x0806), (0xff, 0)]);
    rom.cstep(
        &[(15 << 5, 0, 2), (16 << 5 | 16, 0, 0)],
        &[(1000, 3), (1500, 4), (2000, 5)],
    );
    // Mode 2: 1212.5 mV and 63 steps of 12.5 mV below it.
    rom.regulator(2, 0x3f, [425_000, 1_212_500, 1_212_500, volt22(-12_500)]);
    rom.map([0, 1, 2], word10, rows);
    rom
}

fn request(pstate: u8, gpc2_khz: u32, speedo: u32, celsius: i32) -> RailRequest {
    RailRequest {
        pstate,
        gpc2_khz,
        speedo,
        speedo_version: 1,
        temperature: Temperature::Reading(celsius * 256),
    }
}

fn rail(rom: &Rom, request: RailRequest) -> Result<Rail, VbiosError> {
    core_rail(&mut rom.image(), &request)
}

/// The rail of [`board_rom`] in P0 at `gpc2_khz`, speedo 1000, 40 degrees.
fn p0(rom: &Rom, gpc2_khz: u32) -> Result<Rail, VbiosError> {
    rail(rom, request(15, gpc2_khz, 1000, 40))
}

#[test]
fn step_choice_and_rounding() {
    let rom = board_rom(&board_rows(), 0);
    for (khz, step_mhz, rail_uv) in [
        (900_000, 1000, 750_000),
        (1_000_500, 1000, 750_000),
        (1_000_600, 1500, 825_000),
        (1_500_000, 1500, 825_000),
        (2_000_000, 2000, 1_012_500),
        // Above the top step: the top step.
        (2_100_000, 2000, 1_012_500),
        (0, 1000, 750_000),
        (u32::MAX, 2000, 1_012_500),
    ] {
        let got = p0(&rom, khz).map(|r| (r.step_mhz, r.rail_uv));
        assert_eq!(got, Ok((step_mhz, rail_uv)), "{khz}");
    }
}

#[test]
fn a_range_that_names_a_missing_step_is_refused() {
    let mut rom = board_rom(&board_rows(), 0);
    let steps = [(1000, 3), (1500, 4), (2000, 5)];
    rom.cstep(&[(15 << 5, 0, 3), (16 << 5 | 16, 0, 0)], &steps);
    for khz in [900_000, 2_000_000, 2_100_000] {
        assert_eq!(p0(&rom, khz), Err(VbiosError::Bounds), "{khz}");
    }
}

#[test]
fn limits_are_returned_and_do_not_lower_the_rail() {
    let mut rows = board_rows();
    rows[6] = flat(1_200_000, 0);
    rows[0] = flat(1_000_000, 0);
    let got = p0(&board_rom(&rows, 0), 1_500_000).unwrap();
    assert_eq!(got.rail_uv, 1_200_000);
    assert_eq!(
        got.limits_uv,
        [Some(1_000_000), Some(1_200_000), Some(1_300_000)]
    );
    // Header bytes that name no entry give no limit.
    let mut rom = board_rom(&rows, 0);
    rom.map([0xff, 7, 2], 0, &rows);
    let got = p0(&rom, 1_500_000).unwrap();
    assert_eq!(got.limits_uv, [None, None, Some(1_300_000)]);
}

#[test]
fn a_speed_fuse_without_effect() {
    let rom = board_rom(&board_rows(), 0);
    let other_version = RailRequest {
        speedo_version: 2,
        ..request(15, 1_500_000, 1000, 40)
    };
    // The middle of 600 and 1300 mV.
    assert_eq!(rail(&rom, other_version).map(|r| r.rail_uv), Ok(950_000));
    // Word 10 of the map is the speedo, whatever the fuses say.
    let rom = board_rom(&board_rows(), 1000);
    let fused = RailRequest {
        speedo_version: 0,
        ..request(15, 1_500_000, 1, 40)
    };
    assert_eq!(rail(&rom, fused).map(|r| r.rail_uv), Ok(825_000));
}

#[test]
fn a_mode_2_entry_that_changes_the_result_gives_none() {
    let mut rows = board_rows();
    rows[4] = row(2, 0xff, [800_000, 950_000], &[8_060_000, 100]);
    let rom = board_rom(&rows, 0);
    // Off it asks its lower limit, 800 mV, on it asks 816 mV.
    assert_eq!(p0(&rom, 1_500_000), Err(VbiosError::Version));
    assert_eq!(p0(&rom, 2_000_000).map(|r| r.rail_uv), Ok(1_012_500));
    // Off 814 mV, on 816 mV: both are 825 mV after the rounding.
    rows[4] = row(2, 0xff, [814_000, 950_000], &[8_060_000, 100]);
    let rail_uv = p0(&board_rom(&rows, 0), 1_500_000).map(|r| r.rail_uv);
    assert_eq!(rail_uv, Ok(825_000));
    // The rail stays, but a limit changes: entry 0, 1000 mV off and 1100 mV on.
    let mut rows = board_rows();
    rows[0] = row(2, 0xff, [1_000_000, 1_300_000], &[11_000_000, 0]);
    assert_eq!(
        p0(&board_rom(&rows, 0), 1_500_000),
        Err(VbiosError::Version)
    );
}

/// `_nv060909rm` returns an error when one of its two entries does not exist, and `_nv060910rm`
/// writes to the entries 1 and 2 without a check.
#[test]
fn a_corrected_board_without_the_entries_is_refused() {
    let rows = board_rows();
    for (name, named, count, good) in [
        (b"20100050", [0, 1, 2], 7, true),
        (b"20100050", [7, 1, 2], 7, false),
        (b"20100050", [0, 1, 7], 7, false),
        (b"20100050", [0xff, 1, 7], 7, true),
        (b"20100050", [7, 1, 0xff], 7, true),
        (b"20100052", [7, 1, 7], 7, true),
        (b"G6000000", [0, 1, 2], 7, true),
        (b"G6000000", [0, 1, 1], 2, false),
    ] {
        let mut rom = board_rom(&rows, 0);
        rom.map(named, 0, &rows[..count]);
        if count == 2 {
            rom.cstep(&[(15 << 5, 0, 0)], &[(1500, 1)]);
            rom.pstates(&[(15, 0)]);
        }
        rom.project(name);
        let expected = if good {
            Ok(())
        } else {
            Err(VbiosError::Bounds)
        };
        assert_eq!(p0(&rom, 1_500_000).map(|_| ()), expected, "{named:?}");
        // On another board the same map has a voltage.
        rom.project(b"20100500");
        assert!(p0(&rom, 1_500_000).is_ok(), "{named:?}");
    }
}

#[test]
fn a_combined_entry_gives_what_its_parts_give() {
    let mut rows = board_rows().to_vec();
    rows.push(rows[4]);
    rows[4] = row(3, 0xff, [600_000, 1_500_000], &[3 | 7 << 8]);
    let rom = board_rom(&rows, 0);
    for (speedo, rail_uv) in [(1, 812_500), (4095, 850_000)] {
        let got = rail(&rom, request(15, 1_500_000, speedo, 40));
        assert_eq!(got.map(|r| r.rail_uv), Ok(rail_uv), "{speedo}");
    }
}

#[test]
fn tables_that_are_missing_or_unknown_give_an_error() {
    let cases: &[(&str, VbiosError, &dyn Fn(&mut Rom))] = &[
        ("no map", VbiosError::Absent, &|r| r.put32(PERF + 0x20, 0)),
        ("no steps", VbiosError::Absent, &|r| r.put32(PERF + 0x34, 0)),
        ("no P-states", VbiosError::Absent, &|r| r.put32(PERF, 0)),
        ("no regulator", VbiosError::Absent, &|r| {
            r.put32(PERF + 0x0c, 0)
        }),
        ("map version", VbiosError::Version, &|r| r.0[MAP] = 0x10),
        ("map mode", VbiosError::Version, &|r| r.0[MAP + 13] = 4),
        ("map chain", VbiosError::Bounds, &|r| r.0[MAP + 14] = 0),
        ("CSTEP version", VbiosError::Version, &|r| r.0[CSTEP] = 0x11),
        ("CSTEP entry size", VbiosError::Version, &|r| {
            r.0[CSTEP + 4] = 4
        }),
        ("too many ranges", VbiosError::Bounds, &|r| {
            r.0[CSTEP + 3] = 0x51
        }),
        ("no range", VbiosError::Absent, &|r| r.cstep(&[], &[])),
        ("two ranges", VbiosError::Version, &|r| {
            r.cstep(&[(15 << 5, 0, 0), (15 << 5, 0, 0)], &[(1000, 3)])
        }),
        ("empty range", VbiosError::Absent, &|r| {
            r.cstep(&[(15 << 5, 1, 0)], &[(1000, 3)])
        }),
        ("step entry outside", VbiosError::Bounds, &|r| {
            r.cstep(&[(15 << 5, 0, 1)], &[(1000, 9), (1500, 4)])
        }),
        ("P-state version", VbiosError::Version, &|r| {
            r.0[PSTATES] = 0x50
        }),
        ("P-state byte 6", VbiosError::Version, &|r| {
            r.0[PSTATES + 6] = 0xa0
        }),
        ("no P-state entry", VbiosError::Absent, &|r| {
            r.pstates(&[(7, 0x0806)])
        }),
        ("minimum as a number", VbiosError::Version, &|r| {
            r.pstates(&[(15, 50)])
        }),
        ("minimum outside", VbiosError::Bounds, &|r| {
            r.pstates(&[(15, 0x0809)])
        }),
        ("regulator version", VbiosError::Version, &|r| {
            r.0[REGULATOR] = 0x40
        }),
        ("regulator header", VbiosError::Version, &|r| {
            r.0[REGULATOR + 1] = 25
        }),
        ("regulator mode", VbiosError::Version, &|r| {
            r.0[REGULATOR + 4] = 5
        }),
        ("regulator mode 1", VbiosError::Version, &|r| {
            r.0[REGULATOR + 4] = 1
        }),
        ("no level", VbiosError::Absent, &|r| {
            // 600 mV and 96 steps of 6.25 mV: none between 601 and 602 mV.
            r.regulator(3, 1_125_000, [601_000, 602_000, 600_000, 600_000])
        }),
        ("no PWM frequency", VbiosError::Bounds, &|r| {
            r.regulator(3, 0, [600_000, 1_200_000, 600_000, 600_000])
        }),
        ("PWM period above 12 bits", VbiosError::Bounds, &|r| {
            r.regulator(3, 1000, [600_000, 1_200_000, 600_000, 600_000])
        }),
    ];
    for (name, error, change) in cases {
        let mut rom = board_rom(&board_rows(), 0);
        change(&mut rom);
        assert_eq!(p0(&rom, 1_500_000), Err(*error), "{name}");
    }
    // A P-state without a minimum asks for its step only: 816 mV.
    let mut rom = board_rom(&board_rows(), 0);
    rom.pstates(&[(15, 0)]);
    assert_eq!(p0(&rom, 1_500_000).map(|r| r.rail_uv), Ok(825_000));
    // A step of 0 MHz is none.
    rom.cstep(&[(15 << 5, 0, 1)], &[(0, 9), (1500, 4)]);
    assert_eq!(p0(&rom, 0).map(|r| r.step_mhz), Ok(1500));
}

#[test]
fn a_failed_read_or_a_pri_error_is_no_answer() {
    let mut rom = board_rom(&board_rows(), 0);
    rom.project(b"20100051");
    let read = |at| crate::le::get::u32(&rom.0, at as usize);
    let mut used = std::collections::BTreeSet::new();
    let good = {
        let mut image = VbiosImage::open(
            |at| {
                used.insert(at);
                read(at)
            },
            true,
        )
        .unwrap();
        core_rail(&mut image, &request(15, 1_500_000, 1000, 40))
    };
    assert!(good.is_ok());
    // The words before the BIT header are only searched.
    for &bad in used.iter().filter(|&&at| at >= 0x100) {
        for word in [None, Some(0xbadf_5040)] {
            let image = VbiosImage::open(|at| if at == bad { word } else { read(at) }, true);
            let got = image
                .and_then(|mut image| core_rail(&mut image, &request(15, 1_500_000, 1000, 40)));
            // A PRI error in the 12 bytes of the BIT header reads as no header at all
            // (`VbiosImage::open` searches without the filter).
            let expected = if word.is_some() && bad < 0x10c {
                VbiosError::Absent
            } else {
                VbiosError::Unread
            };
            assert_eq!(got, Err(expected), "{bad:#x} {word:?}");
        }
    }
    // An image that ends inside a table.
    for end in [PSTATES + 12, CSTEP + 12, REGULATOR + 12, MAP + 40] {
        let cut = Rom(rom.0[..end].to_vec());
        assert!(p0(&cut, 1_500_000).is_err(), "{end:#x}");
    }
}

/// The voltage map of an EVGA GTX 750 Ti, see `vbios_voltage_map_tests.rs`. Which entry a step
/// and a P-state name is as in `gm107_750ti_reproduces_observed_stock_duties`; the clocks and the
/// PWM duties are those stock set on the card.
#[test]
fn gtx_750_ti_duties_under_stock() {
    let mut rom = Rom::new();
    rom.put(
        MAP,
        include_bytes!("../../tests/fixtures/gm107-750ti-voltage-map.bin"),
    );
    rom.pstates(&[(7, 0x0810), (15, 0x0807)]);
    rom.cstep(
        &[(7 << 5, 0, 0), (15 << 5, 1, 3)],
        &[(810, 18), (2039, 55), (2248, 63), (2300, 65)],
    );
    rom.pwm_regulator();
    for celsius in 28..=32 {
        for (pstate, mhz, duty) in [(7, 810, 58), (15, 2039, 72), (15, 2248, 88), (15, 2300, 96)] {
            let got = rail(&rom, request(pstate, mhz * 1000, 1609, celsius));
            assert_eq!(
                got.map(|r| r.rail_uv),
                Ok(600_000 + 6_250 * duty),
                "{celsius} {mhz}"
            );
        }
    }
}

/// The entries that P0 and the limits of a Quadro K2200 (VBIOS `82.07.5A.00.0A`) use, as the
/// image has them. Under stock the card asks 1131.25 mV at 1124 MHz GPC with speedo 1645.
#[test]
fn quadro_k2200_at_1124_mhz() {
    let mut rows = [UNUSED; 82];
    for (index, entry) in [
        (0, row(0, 0xff, [1_212_500, 1_212_500], &[12_125_000])),
        (
            1,
            row(1, 0xff, [1_156_250, 1_181_250], &[21_904_836, 0, -100]),
        ),
        (3, row(0, 0xff, [0, 0], &[])),
        (4, row(0, 3, [0, 0], &[])),
        (8, row(3, 0xff, [600_000, 1_500_000], &[2316])),
        (9, row(3, 0xff, [600_000, 1_500_000], &[4110])),
        (12, row(0, 13, [793_750, 900_000], &[12_397_103, -2355])),
        (13, row(1, 0xff, [0, 37_500], &[611_658, 0, -35])),
        (14, row(0, 15, [743_750, 812_500], &[10_444_486, -1592])),
        (15, row(1, 0xff, [0, 50_000], &[777_970, 0, -44])),
        (16, row(0, 17, [893_750, 956_250], &[11_694_752, -1476])),
        (17, row(1, 0xff, [0, 50_000], &[777_970, 0, -44])),
        (
            63,
            row(
                0,
                81,
                [1_025_000, 1_287_500],
                &[50_839_107, -41_161, 104_060],
            ),
        ),
        (81, row(1, 4, [0, 0], &[])),
    ] {
        rows[index] = entry;
    }
    let mut rom = Rom::new();
    rom.project(b"20100500");
    rom.pstates(&[(7, 0x0810), (15, 0x0808)]);
    rom.cstep(&[(7 << 5, 0, 0), (15 << 5, 1, 1)], &[(810, 3), (2248, 63)]);
    rom.pwm_regulator();
    rom.map([1, 0, 0xff], 0, &rows);
    assert_eq!(
        rail(&rom, request(15, 2_248_000, 1645, 30)),
        Ok(Rail {
            rail_uv: 1_131_250,
            step_mhz: 2248,
            limits_uv: [Some(1_181_250), Some(1_212_500), None],
        })
    );
}

/// `test_regulator_levels` of the reference.
#[test]
fn regulator_levels_of_each_mode() {
    let level = |rom: &Rom, uv| {
        let mut image = rom.image();
        let perf = image.token(BitTokenId::Perf, 2..=2, 4).unwrap();
        let table = vdt50(&mut image, &perf)?;
        vdt50_round_up(&mut image, table, uv)
    };
    let mut rom = Rom::new();
    // PWM: 97 levels from 600 mV, number 58 is 962.5 mV.
    rom.pwm_regulator();
    for (uv, expected) in [
        (0, 600_000),
        (956_251, 962_500),
        (962_500, 962_500),
        (962_501, 968_750),
        (u32::MAX, 1_200_000),
    ] {
        assert_eq!(level(&rom, uv), Ok(expected), "PWM {uv}");
    }
    // A PWM that falls: 1200 mV at 0 of 96, 600 mV at 96.
    let falls = [600_000, 1_200_000, 1_200_000, volt22(-600_000)];
    rom.regulator(3, 1_125_000, falls);
    for (uv, expected) in [(0, 600_000), (956_251, 962_500), (u32::MAX, 1_200_000)] {
        assert_eq!(level(&rom, uv), Ok(expected), "falling PWM {uv}");
    }
    // Each 10th duty, and the full one: 0, 10, ... 90 and 96.
    rom.pwm_regulator();
    rom.0[REGULATOR + 21] = 10;
    for (uv, expected) in [
        (600_001, 662_500),
        (1_162_500, 1_162_500),
        (1_162_501, 1_200_000),
    ] {
        assert_eq!(level(&rom, uv), Ok(expected), "PWM stride {uv}");
    }
    // One entry for each VID; bit 31 marks a used one. A level of 0 V is not used.
    rom.regulator(0, 0, [0; 4]);
    rom.0[REGULATOR + 3] = 4;
    for (i, word) in [1 << 31 | 900_000, 1 << 31 | 800_000, 700_000, 1 << 31]
        .into_iter()
        .enumerate()
    {
        rom.put32(REGULATOR + 29 + 4 * i, word);
    }
    for (uv, expected) in [(0, 800_000), (800_001, 900_000), (1_000_000, 900_000)] {
        assert_eq!(level(&rom, uv), Ok(expected), "entries {uv}");
    }
    rom.0[REGULATOR + 3] = 0;
    assert_eq!(level(&rom, 0), Err(VbiosError::Absent));
}

/// Mode 2 as `_nv000251rm` builds it.
#[test]
fn gpio_regulator_levels() {
    let level = |word6: u32, dwords, uv| {
        let mut rom = Rom::new();
        rom.regulator(2, word6, dwords);
        let mut image = rom.image();
        let perf = image.token(BitTokenId::Perf, 2..=2, 4).unwrap();
        let table = vdt50(&mut image, &perf)?;
        vdt50_round_up(&mut image, table, uv)
    };
    // Five GPIOs, 825 to 1212.5 mV: VID 31 to 0 of 1212.5 mV minus 12.5 mV.
    let falls = [825_000, 1_212_500, 1_212_500, volt22(-12_500)];
    for (uv, expected) in [(0, 825_000), (825_001, 837_500), (u32::MAX, 1_212_500)] {
        assert_eq!(level(0x1f, falls, uv), Ok(expected), "falls {uv}");
    }
    // Limits inside the range of the VIDs: 1500 mV minus 30 to 55 steps.
    let inside = [812_500, 1_125_000, 1_500_000, volt22(-12_500)];
    for (uv, expected) in [(0, 812_500), (u32::MAX, 1_125_000)] {
        assert_eq!(level(0x3f, inside, uv), Ok(expected), "inside {uv}");
    }
    // Bit 0 is always set, the GPIOs set bits 1 and 2: VID 1, 3, 5 and 7.
    let odd = [612_500, 687_500, 600_000, 12_500];
    for (uv, expected) in [
        (0, 612_500),
        (612_501, 637_500),
        (637_501, 662_500),
        (662_501, 687_500),
    ] {
        assert_eq!(level(0x0106, odd, uv), Ok(expected), "odd {uv}");
    }
    for (name, word6, dwords) in [
        ("no mask", 0x00, falls),
        ("mask with a gap", 0x1b, falls),
        ("a mask bit that is always set", 0x011f, falls),
        ("no step", 0x1f, [825_000, 1_212_500, 1_212_500, 0]),
        (
            "a limit without the set bit",
            0x0106,
            [600_000, 687_500, 600_000, 12_500],
        ),
        ("a limit outside the mask", 0x0f, falls),
        (
            "a negative level",
            0xff,
            [0, 100_000, 100_000, volt22(-12_500 * 4)],
        ),
    ] {
        let expected = if name == "a negative level" {
            Ok(0)
        } else {
            Err(VbiosError::Bounds)
        };
        assert_eq!(level(word6, dwords, 0), expected, "{name}");
    }
}

/// `test_board_corrections` of the reference.
#[test]
fn board_corrections() {
    let header = VoltageMapHeader {
        header_size: 13,
        entry_size: 34,
        entry_count: 3,
        byte4: 1,
        word5: 0,
        byte7: 1,
        byte8: 0,
        byte9: None,
        word10: None,
        byte12: Some(2),
        word13: None,
    };
    let entry = |c0, c2| VoltageMapEntry {
        mode: VoltageMapMode::Mode1([c0, 0, c2, 0, 0, 0]),
        byte1: 0xff,
        min: 1,
        max: 2,
    };
    let rows = [entry(1, 1), entry(22_208_000, -97), entry(24_619_571, -156)];
    for (i, new) in [(0, 1), (1, 0x014f_7500), (2, 0x0172_2e33)] {
        let i8 = i as u8;
        let got = correct(Board::Gm107, &header, i8, rows[i]);
        assert_eq!(got, entry(new, [1, -97, -156][i]), "{i}");
        assert_eq!(correct(Board::Other, &header, i8, rows[i]), rows[i]);
    }
    // Both header bytes must name an entry.
    let one = VoltageMapHeader {
        byte12: None,
        ..header
    };
    assert_eq!(correct(Board::Gm107, &one, 1, rows[1]), rows[1]);
    for (i, limits) in [(1u8, (1_126_675, 1_174_470)), (2, (1_190_349, 1_239_838))] {
        let got = correct(Board::Gm200, &header, i, rows[usize::from(i)]);
        assert_eq!((got.min, got.max), limits, "{i}");
    }
    assert_eq!(correct(Board::Gm200, &header, 0, rows[0]), rows[0]);
}

#[test]
fn boards_are_named_by_bit_i() {
    for (name, expected) in [
        (b"20100050", Board::Gm107),
        (b"20100051", Board::Gm107),
        (b"20100052", Board::Other),
        (b"20100500", Board::Other),
        (b"G6000000", Board::Gm200),
        (b"G6000010", Board::Other),
    ] {
        let mut rom = Rom::new();
        rom.project(name);
        assert_eq!(board(&mut rom.image()), Ok(expected), "{name:?}");
    }
    // Without an 'i' token there is no board name.
    let mut rom = Rom::new();
    rom.project(b"20100050");
    rom.0[0x112] = b'x';
    assert_eq!(board(&mut rom.image()), Ok(Board::Other));
}
