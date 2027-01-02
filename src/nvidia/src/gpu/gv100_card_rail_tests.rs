extern crate std;
use super::*;
use crate::gpu::gv100_pmu_tables as tables;
use crate::gpu::pmu_clk_groups::tests as clocks;
use crate::gpu::pmu_volt::target_volt_uv_for_ndiv;
use std::vec::Vec;

// Made-up tables in the shape of a GV100 VBIOS: a guard, clock limits, and a sum of quadratics over the speed
// fuse, the temperature, the voltage and their products. The numbers of this file are not from a card.
const VFE: usize = 0x700;
const EQUATIONS: usize = VFE + 7 + 10 * 25;

fn put(rom: &mut [u8], at: usize, floats: &[f32]) {
    for (i, value) in floats.iter().enumerate() {
        rom[at + 4 * i..at + 4 * i + 4].copy_from_slice(&value.to_le_bytes());
    }
}

fn rom() -> Vec<u8> {
    const ANY: [f32; 2] = [f32::MIN, f32::MAX];
    // The clock tables, whose GPC program is number 0: it gets equation 3. Then a BIT 'P' token.
    let mut rom = clocks::rom();
    rom.resize(0x1000, 0);
    rom[clocks::PROG + 8 + 25] = 3;
    rom[10] = 2;
    rom[11] = rom[..11].iter().fold(0u8, |sum, b| sum.wrapping_sub(*b));
    rom[18..24].copy_from_slice(&[b'P', 2, 0x74, 0, 0x60, 6]);
    // VFE variables. Fuse 14 with one possible value stands for a correction that is not used.
    rom[0x660 + 0x20..0x660 + 0x22].copy_from_slice(&(VFE as u16).to_le_bytes());
    rom[VFE..VFE + 7].copy_from_slice(&[0x30, 7, 25, 10, 24, 18, 200]);
    let mut variable = |index: usize, kind: u8, range: [f32; 2], args: [u8; 3]| {
        let at = VFE + 7 + index * 25;
        rom[at] = kind;
        put(&mut rom, at + 1, &range);
        rom[at + 9..at + 12].copy_from_slice(&args);
        if kind == 4 {
            rom[at + 13..at + 17].copy_from_slice(&1700u32.to_le_bytes());
            rom[at + 17..at + 21].copy_from_slice(&4096u32.to_le_bytes());
        }
    };
    variable(0, 4, [1700.0, 2200.0], [7, 8, 1]);
    variable(1, 4, [60.0, 60.0], [14, 15, 0]);
    variable(2, 4, [0.0, 0.0], [14, 15, 0]);
    variable(3, 5, ANY, [1, 2, 0]);
    variable(4, 6, ANY, [0, 3, 0]);
    variable(5, 3, [0.0, 105.0], [0; 3]);
    variable(6, 2, [450_000.0, 1_175_000.0], [0; 3]);
    variable(7, 5, ANY, [4, 5, 0]);
    variable(8, 5, ANY, [5, 6, 0]);
    variable(9, 5, ANY, [4, 6, 0]);
    let mut equation =
        |index: usize, head: [u8; 3], range: [f32; 2], floats: &[f32], tail: &[u8]| {
            let at = EQUATIONS + index * 24;
            rom[at..at + 3].copy_from_slice(&head);
            put(&mut rom, at + 3, &range);
            put(&mut rom, at + 11, floats);
            let tail_at = at + 11 + 4 * floats.len();
            rom[tail_at..tail_at + tail.len()].copy_from_slice(tail);
        };
    let end = 0xff;
    for unused in 0..3 {
        equation(unused, [1, 0, end], ANY, &[1.0, 0.0, 0.0], &[]);
    }
    equation(3, [3, 6, end], ANY, &[500_000.0], &[5, 4, 1]);
    equation(4, [1, 6, end], ANY, &[405.0, 0.0, 0.0], &[]);
    equation(5, [2, 0, end], ANY, &[], &[6, 7, 1]);
    equation(6, [1, 0, end], ANY, &[405.0, 0.0, 0.0], &[]);
    equation(7, [2, 0, end], ANY, &[], &[8, 9, 0]);
    equation(8, [1, 0, end], ANY, &[1900.0, 0.0, 0.0], &[]);
    equation(9, [1, 4, 10], ANY, &[-9250.0, 5.0, -0.0009], &[]);
    equation(10, [1, 5, 11], ANY, &[0.0, 6.0, -0.005], &[]);
    equation(11, [1, 6, 12], ANY, &[0.0, 0.0105, -4e-9], &[]);
    equation(12, [1, 7, 13], ANY, &[0.0, -0.001, 0.0], &[]);
    equation(13, [1, 8, 14], ANY, &[0.0, -5e-6, 0.0], &[]);
    equation(14, [1, 9, 15], ANY, &[0.0, -1e-6, 0.0], &[]);
    equation(15, [3, 6, end], ANY, &[700_000.0], &[16, 17, 2]);
    equation(16, [1, 5, end], [0.0, 0.0], &[0.0, 0.0, 0.0], &[]);
    equation(17, [1, 6, end], [-200.0, 0.0], &[-630.0, 0.0009, 0.0], &[]);
    rom
}

/// The curve with `speed` as the PMU's value of the fuse, which is variable 0.
fn card_of(rom: &[u8], speed: Option<u32>) -> Option<CardRail> {
    let vb = Vbios::new(rom, 0, rom.len() as u32, 0).unwrap();
    let mut card = CardRail::BLANK;
    card.read(&vb, |index| {
        assert_eq!(index, 0, "not the fuse variable");
        speed
    })?;
    Some(card)
}

fn card(speed: u32) -> CardRail {
    card_of(&rom(), Some(speed)).unwrap()
}

/// From the Python evaluator of vbios-lab 0.9.5 with the same tables: the highest first step in uV over each
/// degree from 0 to 81 C. That evaluator reproduces the 14 points of stock in #534 with a fitted fuse value for each card.
#[test]
fn curve_follows_the_speed_fuse_and_the_worst_temperature() {
    for (speed, expected) in [
        (1700, [718_750, 843_750, 912_500, 0, 0, 0]),
        (1800, [687_500, 793_750, 843_750, 918_750, 975_000, 0]),
        (1949, [656_250, 737_500, 781_250, 837_500, 868_750, 0]),
        (2100, [650_000, 700_000, 743_750, 793_750, 818_750, 918_750]),
        (2200, [650_000, 693_750, 725_000, 775_000, 806_250, 900_000]),
    ] {
        let card = card(speed);
        assert_eq!(u32::from(card.speed), speed);
        let curve = [120, 160, 172, 184, 190, 204].map(|ndiv| card.curve_uv(ndiv).unwrap_or(0));
        assert_eq!(curve, expected, "{speed}");
    }
}

#[test]
fn a_fuse_that_can_not_be_used_counts_as_the_slowest_die() {
    let slow = card(1700);
    // No answer, no value, and one below the range of the VBIOS.
    for speed in [None, Some(0), Some(1500)] {
        assert_eq!(card_of(&rom(), speed), Some(slow), "{speed:x?}");
    }
    // Above the range: its upper end.
    assert_eq!(
        card_of(&rom(), Some(u32::MAX)),
        card_of(&rom(), Some(0xffff))
    );
}

/// The PMU reads the value for a card without the fuse as 32 bits (`0x1b918`), so the table it gets must
/// hold all of them.
#[test]
fn the_value_without_a_fuse_is_sent_whole() {
    let mut rom = rom();
    let at = VFE + 7 + 13;
    rom[at..at + 4].copy_from_slice(&0x0102_0304u32.to_le_bytes());
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    let variables = tables::GROUPS.iter().position(|g| g.class == 0x19).unwrap();
    let mut sent = [0u8; 4];
    tables::emit(&vb, variables, &mut |at, byte| {
        if let Some(slot) = (at as usize)
            .checked_sub(0x30 + 0x148)
            .and_then(|i| sent.get_mut(i))
        {
            *slot = byte;
        }
    })
    .unwrap();
    assert_eq!(sent, [4, 3, 2, 1]);
}

#[test]
fn swapped_or_unknown_tables_are_noticed() {
    let changed = |at: usize, value: u8| {
        let mut rom = rom();
        assert_ne!(rom[at], value);
        rom[at] = value;
        card_of(&rom, Some(1949))
    };
    let equation = |index: usize| EQUATIONS + index * 24;
    let variable = |index: usize| VFE + 7 + index * 25;
    let good = Some(card(1949));
    // Voltage x temperature in the place of voltage x speed, a constant in the place of the temperature, min for max.
    for (at, value) in [
        (equation(14) + 1, 8),
        (equation(10) + 1, 1),
        (equation(5) + 13, 0),
    ] {
        let other = changed(at, value);
        assert!(other.is_some() && other != good, "{at:#x}");
    }
    for (at, value) in [
        (equation(17) + 2, 9),         // the chain never ends
        (equation(9) + 2, 18),         // an equation after the last one
        (equation(9), 4),              // an equation type that is not known
        (equation(3) + 17, 3),         // a compare that is not known
        (variable(0) + 12, 2),         // a signed fuse
        (variable(3) + 9, 3),          // a variable of itself
        (variable(5) + 8, 0xc2),       // a temperature range from 0 to -105
        (clocks::PROG + 8 + 25, 0xff), // the GPC program names no equation
        (clocks::DOMAIN + 7, 2),       // a GPC domain without its own programs
        (equation(17) + 6, 0x43),      // an equation range from 200 to 0
        (VFE + 2, 22),                 // variables without a fuse scale
    ] {
        assert_eq!(changed(at, value), None, "{at:#x}");
    }
}

/// Also limits far above every clock and voltage count, and their order.
#[test]
fn an_upside_down_range_of_large_or_equal_limits_is_noticed() {
    // The ranges of the temperature x voltage variable and of the equation of the guard.
    for at in [VFE + 7 + 8 * 25 + 1, EQUATIONS + 3 * 24 + 3] {
        for (range, good) in [
            ([f32::MIN, 3e10], true),
            ([-3e10, 2e10], true),
            ([3e10, 2e10], false),
            ([-2e10, -3e10], false),
            ([f32::MAX, f32::MIN], false),
            ([1e9, 1e9], true),
            ([0.0, -0.0], true),
            ([-0.0, 0.0], true),
            ([1e-9, 0.0], false),
        ] {
            let mut rom = rom();
            put(&mut rom, at, &range);
            let card = card_of(&rom, Some(1949));
            assert_eq!(card.is_some(), good, "{at:#x} {range:?}");
        }
    }
}

/// Two programs use the same clock source. The one of the GPC domain counts, not the first one.
#[test]
fn the_curve_is_the_one_of_the_gpc_domain() {
    use clocks::{DOMAIN, PROG};
    let mut rom = rom();
    let good = card(1949);
    rom.copy_within(PROG + 8..PROG + 8 + 5 * 27, PROG + 8 + 27);
    rom[PROG + 8 + 25] = 4;
    for domain in [0, 2, 7] {
        let row = DOMAIN + 7 + 9 * domain;
        rom[row + 1] += 1;
        rom[row + 2] += 1;
    }
    assert_eq!(card_of(&rom, Some(1949)), Some(good));
}

/// A curve that is low at one temperature only, 40 C.
#[test]
fn each_degree_counts() {
    let mut rom = rom();
    let at = EQUATIONS + 8 * 24;
    rom.copy_within(at..at + 24, EQUATIONS + 2 * 24);
    rom[at..at + 2].copy_from_slice(&[3, 5]);
    put(&mut rom, at + 11, &[40.0]);
    rom[at + 15..at + 18].copy_from_slice(&[4, 2, 0]);
    let low = card_of(&rom, Some(1949)).unwrap();
    assert_eq!((low.curve_uv(54), low.curve_uv(120)), (Some(650_000), None));
    put(&mut rom, at + 11, &[82.0]);
    assert_eq!(card_of(&rom, Some(1949)), Some(card(1949)));
}

/// Each equation asks for the next one two times.
#[test]
fn tables_with_too_much_work_are_refused() {
    let mut rom = rom();
    for index in 10..18 {
        let at = EQUATIONS + index * 24;
        let next = if index < 17 { index as u8 + 1 } else { 0 };
        rom[at] = 2;
        rom[at + 2] = 0xff;
        rom[at + 11..at + 14].copy_from_slice(&[next, next, 1]);
        put(&mut rom, at + 3, &[f32::MIN, f32::MAX]);
    }
    for (first, used) in [(17, true), (12, true), (11, false)] {
        rom[clocks::PROG + 8 + 25] = first;
        assert_eq!(card_of(&rom, Some(1949)).is_some(), used, "{first}");
    }
}

/// Both `ClkTables::parse` and `parse_clk_prog_master_ratio` must select the same last valid BIT 'C' v2 token.
#[test]
fn card_rail_uses_last_valid_bit_c_v2_token() {
    use clocks::{DOMAIN, PROG};
    const C2: usize = 0xa00;
    const DOMAIN2: usize = 0xa40;
    const PROG2: usize = 0xac0;
    let good = card(1949);
    let mut rom = rom();
    // Build a second complete BIT 'C' v2 table set whose GPC program is index 1 (equation 3),
    // while row 0 in both tables carries the wrong equation (4 = flat 405 MHz).
    rom.copy_within(0x20..0x3c, C2);
    rom[C2 + 8..C2 + 12].copy_from_slice(&(DOMAIN2 as u32).to_le_bytes());
    rom[C2 + 12..C2 + 16].copy_from_slice(&(PROG2 as u32).to_le_bytes());
    rom.copy_within(DOMAIN..DOMAIN + 7 + 9 * 10, DOMAIN2);
    for domain in [0, 2, 7] {
        let row = DOMAIN2 + 7 + 9 * domain;
        rom[row + 1] += 1;
        rom[row + 2] += 1;
    }
    rom.copy_within(PROG..PROG + 8 + 5 * 27, PROG2);
    rom.copy_within(PROG2 + 8..PROG2 + 8 + 5 * 27, PROG2 + 8 + 27);
    rom[PROG2 + 8 + 25] = 4;
    rom[PROG + 8 + 25] = 4;
    let c1_tok = [b'C', 2, 0x1c, 0, 0x20, 0];
    let c2_tok = [b'C', 2, 0x1c, 0, C2 as u8, (C2 >> 8) as u8];
    let p_tok = [b'P', 2, 0x74, 0, 0x60, 6];
    let set_dir = |rom: &mut [u8], t0: [u8; 6], t1: [u8; 6]| {
        rom[10] = 3;
        rom[11] = rom[..11].iter().fold(0u8, |sum, b| sum.wrapping_sub(*b));
        rom[12..18].copy_from_slice(&t0);
        rom[18..24].copy_from_slice(&t1);
        rom[24..30].copy_from_slice(&p_tok);
    };
    // Two complete BIT 'C' v2 tokens: first has GPC program 0, last has GPC program 1.
    set_dir(&mut rom, c1_tok, c2_tok);
    assert_eq!(card_of(&rom, Some(1949)), Some(good));
    // A BIT 'C' v1 token before the valid v2 token must not drop the curve.
    set_dir(&mut rom, [b'C', 1, 0x10, 0, 0x20, 0], c2_tok);
    assert_eq!(card_of(&rom, Some(1949)), Some(good));
    // Trailing v1 or short v2 (< 0x18 bytes) tokens after the valid v2 token are ignored.
    for trailing in [[b'C', 1, 0x10, 0, 0x20, 0], [b'C', 2, 0x17, 0, 0x20, 0]] {
        set_dir(&mut rom, c2_tok, trailing);
        assert_eq!(card_of(&rom, Some(1949)), Some(good));
    }
}

/// The clocks and rails in mV of the table that was made from VBIOS images of real cards: 1290, 1380, 1425, 1485
/// and 1530 MHz. Where the table's rail is above the fixed line, the curve is that rail less the margin. At
/// 1290 MHz every card has the fixed line.
#[test]
fn the_rail_of_a_request_is_the_higher_of_the_line_and_the_curve() {
    const NDIV: [u16; 5] = [172, 184, 190, 198, 204];
    // Name, the curve in uV at those clocks, and the rail of the table. 0: above 1,050 mV.
    for (name, curve, rail) in [
        (
            "Quadro GV100, 1935",
            [731_250, 762_500, 793_750, 831_250, 856_250],
            [750_000, 806_250, 837_500, 875_000, 900_000],
        ),
        (
            "Quadro GV100, 1885",
            [750_000, 781_250, 793_750, 831_250, 856_250],
            [750_000, 825_000, 837_500, 875_000, 900_000],
        ),
        (
            "V100 PCIe, 1959",
            [750_000, 781_250, 800_000, 837_500, 862_500],
            [750_000, 825_000, 843_750, 881_250, 906_250],
        ),
        (
            "slowest die",
            [850_000, 906_250, 937_500, 1_000_000, 1_012_500],
            [750_000, 950_000, 981_250, 1_043_750, 0],
        ),
    ] {
        let mut card = CardRail::BLANK;
        // Each clock from the first voltage step that the list names for it.
        card.set_reach(|uv| {
            let reached = NDIV.iter().zip(curve).filter(|&(_, at)| uv >= at);
            reached.map(|(&ndiv, _)| ndiv as u8).max().unwrap_or(0)
        });
        for (ndiv, expected) in NDIV.into_iter().zip(rail) {
            let line = target_volt_uv_for_ndiv(ndiv);
            let got = line.max(CardRail::floor_uv(Some(&card), ndiv));
            assert_eq!(
                if got > MAX_SAFE_VOLT_UV { 0 } else { got },
                expected,
                "{name} {ndiv}"
            );
        }
    }
}

#[test]
fn only_a_clock_above_1290_mhz_needs_the_curve() {
    let card = card(1949);
    let floors = |card| [74, 172, 190, 204].map(|ndiv| CardRail::floor_uv(card, ndiv));
    assert_eq!(floors(Some(&card)), [0, 0, 912_500, u32::MAX]);
    assert_eq!(floors(None), [0; 4]);
    let cap = |ndiv, uv| CardRail::cap(Some(&card), ndiv, uv);
    assert_eq!(cap(190, 912_500), 190);
    assert!(cap(190, 912_499) < 190);
    assert_eq!((cap(204, 0), cap(172, 0), cap(100, 0)), (172, 172, 100));
}

#[test]
fn only_the_value_of_the_pmu_in_the_vbios_range_counts() {
    let real = |speed| {
        let rom = rom();
        let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
        let mut card = CardRail::BLANK;
        card.read(&vb, |_| speed)
    };
    for (speed, expected) in [
        (None, false),
        (Some(0), false),
        (Some(1699), false),
        (Some(1700), true),
        (Some(2200), true),
        (Some(2201), false),
    ] {
        assert_eq!(real(speed), Some(expected), "{speed:?}");
    }
}
