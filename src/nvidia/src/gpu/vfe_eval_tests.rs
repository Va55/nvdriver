extern crate std;
use super::*;
use std::vec::Vec;

const ANY: [f32; 2] = [f32::MIN, f32::MAX];
const END: u8 = NO_EQUATION;

// Made-up rows. The numbers of this file are not from a card.
struct Table {
    variables: Vec<Variable>,
    equations: Vec<Equation>,
}

impl Rows for Table {
    fn variable(&self, index: u8) -> Option<&Variable> {
        self.variables.get(usize::from(index))
    }
    fn equation(&self, index: u8) -> Option<&Equation> {
        self.equations.get(usize::from(index))
    }
}

fn put(row: &mut [u8], at: usize, words: &[u32]) {
    for (i, word) in words.iter().enumerate() {
        row[at + 4 * i..at + 4 * i + 4].copy_from_slice(&word.to_le_bytes());
    }
}

fn variable(kind: u8, range: [f32; 2], args: [u8; 2]) -> Variable {
    let mut row = [0; 25];
    row[0] = kind;
    put(&mut row, 1, &range.map(f32::to_bits));
    row[9..11].copy_from_slice(&args);
    row
}

fn fuse(range: [f32; 2], signed: bool, [default, scale, offset]: [i32; 3]) -> Variable {
    let mut row = variable(VAR_SENSED_FUSE, range, [7, 8]);
    row[12] = u8::from(signed) << 1;
    put(&mut row, 13, &[default as u32, scale as u32, offset as u32]);
    row
}

fn equation(kind: u8, variable: u8, next: u8, range: [f32; 2]) -> Equation {
    let mut row = [0; 24];
    row[..3].copy_from_slice(&[kind, variable, next]);
    put(&mut row, 3, &range.map(f32::to_bits));
    row
}

fn quadratic(variable: u8, c: [f32; 3], next: u8, range: [f32; 2]) -> Equation {
    let mut row = equation(EQU_QUADRATIC, variable, next, range);
    put(&mut row, 11, &c.map(f32::to_bits));
    row
}

fn min_max(args: [u8; 3], next: u8, range: [f32; 2]) -> Equation {
    let mut row = equation(EQU_MINMAX, 0, next, range);
    row[11..14].copy_from_slice(&args);
    row
}

fn compare(variable: u8, threshold: f32, args: [u8; 3]) -> Equation {
    let mut row = equation(EQU_COMPARE, variable, END, ANY);
    put(&mut row, 11, &[threshold.to_bits()]);
    row[15..18].copy_from_slice(&args);
    row
}

fn table() -> Table {
    Table {
        variables: std::vec![
            fuse([1700.5, 2200.25], false, [1716, 4096, 0]),
            variable(VAR_SENSED_TEMP, [10.0, 105.0], [0; 2]),
            variable(VAR_VOLTAGE, [450_000.0, 1_175_000.0], [0; 2]),
            variable(VAR_PRODUCT, ANY, [0, 1]),
            variable(VAR_SUM, ANY, [3, 2]),
            variable(VAR_VOLTAGE, [7.5, 7.5], [0; 2]),
            fuse(ANY, true, [-100, 6000, -40]),
            variable(VAR_PRODUCT, [0.0, 2e7], [2, 1]),
        ],
        equations: std::vec![
            quadratic(0, [-9250.3, 5.17, -0.00091], 1, ANY),
            quadratic(1, [0.0, 6.1, -0.0051], 2, ANY),
            quadratic(2, [0.0, 0.0105, -4e-9], 3, ANY),
            quadratic(4, [0.0, -1e-5, 0.0], END, ANY),
            min_max([0, 5, 0], 6, [0.0, 1900.0]),
            quadratic(6, [1500.0, 1.3, 0.0], END, ANY),
            quadratic(7, [0.0, -3.3e-6, 0.0], END, [-40.0, 0.0]),
            compare(2, 700_000.0, [4, 5, 1]),
            compare(1, 30.0, [5, 4, 0]),
            compare(1, 30.0, [5, 4, 2]),
            quadratic(5, [1.0, 2.5, 0.1], END, ANY),
            min_max([0, 5, 1], END, ANY),
        ],
    }
}

fn run(table: &Table, root: u8, uv: u32, temp_c: i32, fuses: [i32; 2]) -> Result<i32, Refusal> {
    let fuse = |index, row: &Variable| {
        let raw = match index {
            0 => fuses[0],
            6 => fuses[1],
            _ => return Err(Refusal::MissingFuse(index)),
        };
        Ok(fuse_value(row, raw as u32))
    };
    evaluate(table, root, &mut Point { uv, temp_c, fuse })
}

fn simple(table: &Table, root: u8) -> Result<i32, Refusal> {
    run(table, root, 800_000, 40, [1900, 0])
}

/// The answers of NVIDIA's own PMU program (GV100, 580.178.04), run offline on this table.
#[test]
fn answers_are_those_of_the_pmu_program() {
    let table = table();
    for (root, uv, temp_c, fuses, expected) in [
        // Adding the chain from its end gives another number.
        (0, 506_250, -10, [1981, 14], 1765),
        (0, 850_000, 83, [1868, 146], 3727),
        (1, 1_025_000, 81, [1715, -88], 7008),
        (1, 1_206_250, 49, [1847, -107], 7089),
        // Exact arithmetic gives another number.
        (0, 600_000, 63, [1944, 33], 2578),
        (1, 1_087_500, 30, [2256, -258], 6855),
        (2, 887_500, 66, [1894, -48], 6158),
        (4, 468_750, 100, [2063, 144], 1681),
        (5, 468_750, 100, [2063, 144], 1721),
        (6, 1_000_000, -10, [1682, 81], -33),
        (11, 443_750, 47, [1794, 96], 1630),
        (0, 975_000, 12, [2053, -35], 4025),
        (2, 1_087_500, 23, [1733, -369], 6676),
        (3, 975_000, 12, [2053, -35], -9),
        (4, 975_000, 12, [2053, -35], 1341),
        (4, 1_087_500, 23, [1733, -369], 704),
        (5, 1_087_500, 23, [1733, -369], 744),
        (6, 1_087_500, 23, [1733, -369], -40),
        (7, 468_750, 100, [2063, 144], 1721),
        (7, 975_000, 12, [2053, -35], 1341),
        (8, 468_750, 100, [2063, 144], 1681),
        (9, 468_750, 100, [2063, 144], 1721),
        (9, 975_000, 12, [2053, -35], 1341),
        (10, 975_000, 12, [2053, -35], 25),
        (11, 975_000, 12, [2053, -35], 4025),
    ] {
        let got = run(&table, root, uv, temp_c, fuses);
        assert_eq!(got, Ok(expected), "{root} {uv} {temp_c} {fuses:?}");
    }
}

/// NVIDIA's start program of a GP100 VBIOS (BIT 'p' application 4), run offline on these rows.
#[test]
fn boot_voltage_is_the_one_of_the_start_program() {
    let row = |words: [i32; 5]| {
        let mut row = equation(EQU_QUADRATIC_FXP, 0, END, [0.0; 2]);
        put(&mut row, 3, &words.map(|word| word as u32));
        row
    };
    let boot = |words, x: i64| {
        let mut table = table();
        put(
            &mut table.variables[0],
            1,
            &[0.0f32, 4095.0].map(f32::to_bits),
        );
        table.equations[0] = row(words);
        boot_uv(&table, 0, |_, _| Ok(x))
    };
    let usual = [10_000_000, 12_000_000, 19_000_000, -4300, 0];
    for (x, words, expected) in [
        (1700, usual, 730_625),
        (2000, usual, 650_000),
        (2199, usual, 625_000),
        (1999, [usual[0], usual[1], usual[2], -4300, 57], 705_877),
        (1999, [usual[0], usual[1], usual[2], -4300, -57], 625_000),
        (1900, [10_400_000, 10_400_000, usual[2], -4300, 0], 650_000),
    ] {
        assert_eq!(boot(words, x), Ok(expected), "{x} {words:?}");
    }
    assert_eq!(boot([2, 1, 0, 0, 0], 1), Err(Refusal::Range(0)));
    assert_eq!(boot([-16, 16, 0, 0, 0], 1), Err(Refusal::Range(0)));
    assert_eq!(boot([0, 16, i32::MAX, 1, 0], 1), Err(Refusal::Overflow));

    // The fuse is limited to the whole part of its range: 1700 and 2200 here.
    let mut table = table();
    table.equations[0] = row(usual);
    let at = |x| boot_uv(&table, 0, |_, _| Ok(x));
    assert_eq!((at(0), at(1700)), (Ok(730_625), Ok(730_625)));
    assert_eq!((at(9999), at(2200)), (Ok(625_000), Ok(625_000)));
    // It is no part of a curve, and other types are no boot voltage.
    assert_eq!(simple(&table, 0), Err(Refusal::QuadraticFxp(0)));
    let other = boot_uv(&table, 1, |_, _| Ok(0));
    assert_eq!(other, Err(Refusal::EquationType(EQU_QUADRATIC)));
    table.equations[0][2] = 1;
    let chained = boot_uv(&table, 0, |_, _| Ok(0));
    assert_eq!(chained, Err(Refusal::QuadraticFxp(0)));
}

#[test]
fn a_variable_range_outside_i32_is_no_whole_number_range() {
    let limit = 2_147_483_648.0_f32;
    for (range, good) in [
        ([-limit, 2_147_483_520.0], true),
        ([0.0, limit], false),
        ([(-limit).next_down(), 0.0], false),
        ([-limit * 2.0, 0.0], false),
        ([f32::NEG_INFINITY, 0.0], false),
        ([0.0, f32::INFINITY], false),
    ] {
        let mut table = table();
        table.variables[0] = fuse(range, false, [0, 1, 0]);
        table.equations[0] = equation(EQU_QUADRATIC_FXP, 0, END, [0.0; 2]);
        let refused = |equation| (!good).then_some(Refusal::Range(equation));
        let used = fuse_in_range(&table.variables[0], 0);
        assert_eq!(used.err(), refused(END), "{range:?}");
        let boot = boot_uv(&table, 0, |_, _| Ok(0));
        assert_eq!(boot.err(), refused(0), "{range:?}");
    }
}

#[test]
fn a_fuse_has_a_sign_a_scale_and_an_offset() {
    let signed = fuse(ANY, true, [-100, 6000, -40]);
    let plain = fuse(ANY, false, [1716, 2048, 7]);
    assert_eq!(fuse_value(&signed, default_raw(&signed)), -187);
    assert_eq!(fuse_value(&signed, 3), -36);
    assert_eq!(fuse_value(&plain, default_raw(&plain)), 865);
    // All 32 bits of the default count.
    let wide = fuse(ANY, false, [0x12345, 4096, -7]);
    assert_eq!(fuse_value(&wide, default_raw(&wide)), 74_558);
    assert_eq!(fuse_value(&plain, u32::MAX), i64::from(u32::MAX / 2) + 7);
}

#[test]
fn what_the_pmu_program_does_not_calculate_is_refused() {
    let changed = |change: &dyn Fn(&mut Table), root| {
        let mut table = table();
        change(&mut table);
        simple(&table, root)
    };
    let bits = f32::to_bits;
    for (change, root, refusal) in [
        (
            &(|t: &mut Table| t.equations[1][0] = 7) as &dyn Fn(&mut Table),
            0,
            Refusal::EquationType(7),
        ),
        (&|t| t.equations[1][0] = 0, 0, Refusal::Equation(1)),
        (&|t| t.equations[3][2] = 99, 0, Refusal::Equation(99)),
        (&|t| t.equations[3][2] = 0, 0, Refusal::Work),
        (&|t| t.equations[0][1] = 12, 0, Refusal::Variable(12)),
        (&|t| t.variables[2][0] = 1, 0, Refusal::VariableType(1)),
        (&|t| t.variables[3][9] = 3, 3, Refusal::Work),
        (&|t| t.variables[4][0] = 4, 3, Refusal::MissingFuse(4)),
        (&|t| t.equations[7][17] = 3, 7, Refusal::Compare(3)),
        (
            &|t| put(&mut t.equations[2], 15, &[bits(f32::NAN)]),
            0,
            Refusal::Range(2),
        ),
        (
            &|t| put(&mut t.equations[6], 3, &[bits(1.0), bits(0.0)]),
            6,
            Refusal::Range(6),
        ),
        (
            &|t| put(&mut t.variables[1], 5, &[bits(9.0)]),
            1,
            Refusal::Range(1),
        ),
        (
            &|t| put(&mut t.equations[5], 11, &[bits(3e9)]),
            5,
            Refusal::Overflow,
        ),
        (
            &|t| put(&mut t.equations[5], 15, &[bits(f32::MAX)]),
            5,
            Refusal::Overflow,
        ),
    ] {
        assert_eq!(changed(change, root), Err(refusal));
    }
}

/// The answers of NVIDIA's PMU program for values that only the range of the equation makes small.
#[test]
fn large_values_are_limited_by_the_range() {
    let mut table = table();
    for (c, range, answer) in [
        ([2_199_023_255_552.0, 0.0, 0.0], [0.0, 0.0], 0),
        ([1.2e12, 1.3, 0.0], [0.0, 1900.0], 1900),
        ([-1e30, 1e24, 0.0], [-5.0, 1900.0], -5),
        ([2_147_483_000.0, 0.0, 0.0], ANY, 2_147_483_008),
    ] {
        table.equations[0] = quadratic(2, c, END, range);
        assert_eq!(simple(&table, 0), Ok(answer));
    }
}

/// The PMU program calculates eight levels and stops at the ninth. A chain is one level.
#[test]
fn levels_are_those_of_the_pmu_program() {
    let mut table = table();
    table.equations = std::vec![quadratic(2, [5.0, 1.0, 0.0], END, ANY)];
    for below in 0..8 {
        table.equations.push(min_max([below, 0, 1], END, ANY));
    }
    assert_eq!(simple(&table, 7), Ok(800_005));
    assert_eq!(simple(&table, 8), Err(Refusal::Work));
    table.equations = (1..32)
        .map(|next| quadratic(2, [1.0, 0.0, 0.0], if next < 31 { next } else { END }, ANY))
        .collect();
    assert_eq!(simple(&table, 0), Ok(31));
}
