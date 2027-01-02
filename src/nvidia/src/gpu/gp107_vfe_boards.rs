//! Boards whose VFE equations stock changes after it reads the VBIOS.
//!
//! [D] `_nv051030rm` (GP107) and `_nv051029rm` (GP104, GP106) of 580.178.04. Each looks for the board in a list
//! (`_nv060129rm`: project, SKU, chip SKU, and a VBIOS build number below a limit) and then writes constants over the
//! equations that it made from the VBIOS. Here the same change is made before the equations go to the PMU.

use super::{
    rom_bit::{self, BitDirHeader, BitTokenId},
    vfe_table::{Equation, EQUATION_BYTES, EQU_COMPARE, EQU_QUADRATIC, NO_EQUATION},
};
use crate::le;
use crate::rmapi::nvml_ctrl::board_listed_fields;
use nv_rs_abi::NvStatus;

/// The output type of a voltage in uV.
const OUTPUT_UV: u8 = 2;

// Where the numbers of an equation are in its VBIOS row.
const LOW: usize = 3;
const HIGH: usize = 7;
const C0: usize = 11;
const C1: usize = 15;
const C2: usize = 19;

/// The new numbers of some equations, as the bits of `f32`.
struct Change {
    equations: &'static [u8],
    low: u32,
    high: u32,
    c0: u32,
    /// `None`: the one of the VBIOS stays.
    c2: Option<u32>,
}

const fn change(equations: &'static [u8], [low, high, c0]: [u32; 3], c2: Option<u32>) -> Change {
    Change {
        equations,
        low,
        high,
        c0,
        c2,
    }
}

/// GTX 1050 and 1050 Ti. Equation 0 is the reliability limit: 1025 to 1056.25 mV.
const GP107_DESKTOP: [Change; 7] = [
    change(&[0], [0x497a_3e80, 0x4980_efd0, 0x4986_4700], None),
    change(
        &[0x17, 0x43, 0x47],
        [0x490d_de59, 0x491b_bb05, 0x4947_6ab6],
        Some(0xac15_0274),
    ),
    change(
        &[0x1b, 0x1f, 0x3f],
        [0x490e_aa8f, 0x491c_ef6b, 0x4949_e772],
        Some(0xac16_0456),
    ),
    change(
        &[0x23, 0x3b],
        [0x4919_a01b, 0x492a_f56a, 0x4961_95aa],
        Some(0xac73_d4fd),
    ),
    change(
        &[0x27, 0x37],
        [0x4923_fa02, 0x4936_a178, 0x4971_6b68],
        Some(0xacad_9618),
    ),
    change(
        &[0x2b],
        [0x4926_433b, 0x4942_148c, 0x498c_dfbd],
        Some(0xac87_71d7),
    ),
    change(
        &[0x2f],
        [0x4939_7f35, 0x4956_bf14, 0x4999_769c],
        Some(0xacfa_b4bf),
    ),
];

/// Notebook boards with GP107. Equations 2 and 7 are limits: 1056.25 to 1075 mV.
const GP107_NOTEBOOK: [Change; 4] = [
    change(&[2, 7], [0x4980_efd0, 0x4983_39c0, 0x4986_6e10], None),
    change(
        &[0x39, 0x55, 0x6d, 0x85],
        [0x491a_1d1b, 0x492b_726a, 0x4962_12aa],
        None,
    ),
    change(
        &[0x3d, 0x59, 0x69, 0x81],
        [0x4924_7702, 0x4937_1e78, 0x4971_e868],
        None,
    ),
    change(&[0x41, 0x5d], [0x4926_c03b, 0x4942_918c, 0x498d_1e3d], None),
];

/// Notebook boards with GP104 or GP106: this equation is new, and the two others get it as their next one.
const ADDED: u8 = 0x94;
const ADDED_TO: [u8; 2] = [0x7a, 0x92];

/// The change that stock makes for a board.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BoardEquations {
    /// None: the equations of the VBIOS.
    Vbios,
    Gp107Desktop,
    Gp107Notebook,
    /// More voltage for a slow die: 377.5 mV less 0.18125 mV for each unit of the speed fuse, from 12.5 to 68.75 mV.
    Gp104Notebook,
}

impl BoardEquations {
    /// The change for the board of this VBIOS with these `equations`. `None`: a listed board whose equations are not
    /// the ones that stock changes. No known VBIOS has this.
    /// Stock divergence SD-5581: stock makes the changes up to the missing one.
    pub(super) fn of(rom: &[u8], equations: &[Equation]) -> Option<Self> {
        let board = Self::listed(rom);
        let quadratic = |index: &u8| {
            equations
                .get(usize::from(*index))
                .is_some_and(|row| row[0] == EQU_QUADRATIC)
        };
        let known = match board {
            Self::Vbios => true,
            Self::Gp107Desktop | Self::Gp107Notebook => board
                .changes()
                .iter()
                .all(|change| change.equations.iter().all(quadratic)),
            Self::Gp104Notebook => match equations.get(usize::from(ADDED))?[0] {
                // Stock can't add an equation that is there, and then changes nothing.
                // It makes none for the types 0, 4 and 5.
                EQU_QUADRATIC..=EQU_COMPARE => return Some(Self::Vbios),
                _ => ADDED_TO.iter().all(quadratic),
            },
        };
        known.then_some(board)
    }

    fn listed(rom: &[u8]) -> Self {
        // Project, SKU, chip SKU; `?` is any.
        const GP107_DESKTOP: [(&[u8], u32); 2] =
            [(b"G2100000", 0x0145_5edf), (b"G2100001", 0x0145_5edf)];
        const GP107_NOTEBOOK: [(&[u8], u32); 2] =
            [(b"2904????725", 0x0144_a476), (b"2904????750", 0x0144_a461)];
        const GP104_NOTEBOOK: [(&[u8], u32); 6] = [
            (b"29140010725", 0x014b_e4b2),
            (b"29140030750", 0x014b_e4b2),
            (b"29150010750", 0x014b_e4b2),
            (b"G4180501950", 0x014b_e4b2),
            (b"G4180502975", 0x014b_e4b2),
            (b"G4180532985", 0x014b_e4b2),
        ];
        // The last 'i' token counts. Stock clears the names of one that is not version 2 or has 0x40 bytes or less
        // (`_nv037435rm`), so such a board is on no list.
        let read = &mut |at: usize| rom.get(at).copied();
        let token = rom_bit::locate(rom, 0)
            .ok()
            .filter(|bit| bit.status == NvStatus::OK)
            .and_then(|bit| BitDirHeader::read_dimensions(read, bit.offset as usize))
            .and_then(|bit| {
                bit.find_token_of(read, rom.len(), (BitTokenId::InternalUse, 0..=2), 0)
            });
        let Some((2, at, size @ 0x41..)) = token else {
            return Self::Vbios;
        };
        let info = &rom[at..at + size];
        let build = le::idx::u32(info, 7);
        let on = |boards| {
            board_listed_fields(0, build, boards, |at| info.get(at as usize).copied()) == Some(true)
        };
        if on(&GP107_DESKTOP) {
            Self::Gp107Desktop
        } else if on(&GP107_NOTEBOOK) {
            Self::Gp107Notebook
        } else if on(&GP104_NOTEBOOK) {
            Self::Gp104Notebook
        } else {
            Self::Vbios
        }
    }

    fn changes(self) -> &'static [Change] {
        match self {
            Self::Gp107Desktop => &GP107_DESKTOP,
            Self::Gp107Notebook => &GP107_NOTEBOOK,
            Self::Vbios | Self::Gp104Notebook => &[],
        }
    }

    /// Makes the change in `row`, the VBIOS row of equation `index`.
    pub(super) fn apply(self, index: u8, row: &mut Equation) {
        for change in self.changes() {
            if change.equations.contains(&index) {
                le::idx::put_u32(row, LOW, change.low);
                le::idx::put_u32(row, HIGH, change.high);
                le::idx::put_u32(row, C0, change.c0);
                if let Some(c2) = change.c2 {
                    le::idx::put_u32(row, C2, c2);
                }
            }
        }
        if self != Self::Gp104Notebook {
            return;
        }
        if ADDED_TO.contains(&index) {
            row[2] = ADDED;
        } else if index == ADDED {
            *row = [0; EQUATION_BYTES];
            // Variable 0 is the speed fuse.
            row[0] = EQU_QUADRATIC;
            row[2] = NO_EQUATION;
            le::idx::put_u32(row, LOW, 0x4643_5000); // 12500
            le::idx::put_u32(row, HIGH, 0x4786_4700); // 68750
            le::idx::put_u32(row, C0, 0x48b8_5380); // 377500
            le::idx::put_u32(row, C1, 0xc335_4000); // -181.25
                                                    // Stock divergence SD-5581: 0 is our choice. Stock never writes this number: its PMU gets what the
                                                    // memory held before.
            le::idx::put_u32(row, C2, 0);
            row[0x17] = OUTPUT_UV;
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use super::super::gp107_clock_vfe::ClockVfe;
    use super::super::gp107_clock_vfe::{EQUATION_GROUP_BYTES, VARIABLE_GROUP_BYTES};
    use super::super::gp107_voltage::test_rom::{synthetic_bit_rom, synthetic_vfe_rom};
    use super::*;

    const EQUATIONS: usize = 0x420;
    const INFO: [usize; 2] = [0x330, 0x380];

    /// A BIT `'i'` token: version, size, the board name (project, SKU, chip SKU) and the VBIOS build number.
    type Info<'a> = (u8, u16, &'a [u8; 11], u32);

    /// 150 quadratic equations without `missing`, on the board `name`.
    fn rom(name: &[u8; 11], build: u32, missing: &[u8]) -> Vec<u8> {
        rom_with(&[(2, 0x42, name, build)], missing)
    }

    fn rom_with(infos: &[Info<'_>], missing: &[u8]) -> Vec<u8> {
        let active: Vec<u8> = (0..150).filter(|index| !missing.contains(index)).collect();
        let tables = synthetic_vfe_rom(150, &active);
        let mut tokens = std::vec![(b'P', 2, 0x40, 0x0200), (b'V', 1, 4, 0x0280)];
        for (&(version, size, ..), at) in infos.iter().zip(INFO) {
            tokens.push((b'i', version, size, at as u16));
        }
        let mut rom = synthetic_bit_rom(tables.len(), 0x100, &tokens);
        rom[0x200..].copy_from_slice(&tables[0x200..]);
        for index in active {
            let row = EQUATIONS + usize::from(index) * EQUATION_BYTES;
            for (at, value) in [(LOW, 1.0), (HIGH, 2.0), (C0, 3.0), (C1, 4.0), (C2, 5.0_f32)] {
                le::idx::put_u32(&mut rom, row + at, value.to_bits());
            }
        }
        for (&(_, _, name, build), at) in infos.iter().zip(INFO) {
            le::idx::put_u32(&mut rom, at + 7, build);
            rom[at + 0x34..at + 0x3c].copy_from_slice(&name[..8]);
            rom[at + 0x30..at + 0x33].copy_from_slice(&name[8..]);
        }
        rom
    }

    // The equations in the group for the PMU.
    const SENT: usize = 0x110;
    const SENT_BYTES: usize = 0x90;

    /// Next equation, low end, high end, c0, c1, c2 of what the PMU gets.
    type Sent = (u8, [f32; 5]);

    fn sent(rom: &[u8]) -> Vec<Option<Sent>> {
        let mut group = std::vec![0; EQUATION_GROUP_BYTES];
        ClockVfe::from_rom(rom)
            .unwrap()
            .serialize_equations(&mut group)
            .unwrap();
        (0..150)
            .map(|index| {
                let row = &group[SENT + index * SENT_BYTES..][..SENT_BYTES];
                (group[8 + index / 8] & 1 << (index % 8) != 0).then(|| {
                    let number = |at| f32::from_bits(le::idx::u32(row, at));
                    (row[6], [0x0c, 0x10, 0x18, 0x1c, 0x20].map(number))
                })
            })
            .collect()
    }

    const PLAIN: Sent = (NO_EQUATION, [1.0, 2.0, 3.0, 4.0, 5.0]);

    #[test]
    fn a_gp107_board_gets_the_equations_of_stock() {
        type Row = (usize, f32, f32, f32, Option<f32>);
        // _nv051030rm, first list.
        let desktop: &[Row] = &[
            (0x00, 1_025_000.0, 1_056_250.0, 1_100_000.0, None),
            (0x17, 581_093.56, 637_872.3, 816_811.4, Some(-2.1175535e-12)),
            (0x1b, 584_360.94, 642_806.7, 826_999.1, Some(-2.131869e-12)),
            (0x1f, 584_360.94, 642_806.7, 826_999.1, Some(-2.131869e-12)),
            (0x23, 629_249.7, 700_246.6, 923_994.6, Some(-3.465061e-12)),
            (0x27, 671_648.1, 748_055.5, 988_854.5, Some(-4.9336195e-12)),
            (
                0x2b,
                681_011.7,
                794_952.75,
                1_154_039.6,
                Some(-3.8495695e-12),
            ),
            (
                0x2f,
                759_795.3,
                879_601.25,
                1_257_171.5,
                Some(-7.125494e-12),
            ),
            (0x37, 671_648.1, 748_055.5, 988_854.5, Some(-4.9336195e-12)),
            (0x3b, 629_249.7, 700_246.6, 923_994.6, Some(-3.465061e-12)),
            (0x3f, 584_360.94, 642_806.7, 826_999.1, Some(-2.131869e-12)),
            (0x43, 581_093.56, 637_872.3, 816_811.4, Some(-2.1175535e-12)),
            (0x47, 581_093.56, 637_872.3, 816_811.4, Some(-2.1175535e-12)),
        ];
        // Its second list.
        let notebook: &[Row] = &[
            (0x02, 1_056_250.0, 1_075_000.0, 1_101_250.0, None),
            (0x07, 1_056_250.0, 1_075_000.0, 1_101_250.0, None),
            (0x39, 631_249.7, 702_246.6, 925_994.6, None),
            (0x3d, 673_648.1, 750_055.5, 990_854.5, None),
            (0x41, 683_011.7, 796_952.75, 1_156_039.6, None),
            (0x55, 631_249.7, 702_246.6, 925_994.6, None),
            (0x59, 673_648.1, 750_055.5, 990_854.5, None),
            (0x5d, 683_011.7, 796_952.75, 1_156_039.6, None),
            (0x69, 673_648.1, 750_055.5, 990_854.5, None),
            (0x6d, 631_249.7, 702_246.6, 925_994.6, None),
            (0x81, 673_648.1, 750_055.5, 990_854.5, None),
            (0x85, 631_249.7, 702_246.6, 925_994.6, None),
        ];
        for (name, build, rows) in [
            (b"G2100000400", 0x0145_5ede, desktop),
            (b"G2100001300", 0x0145_5ede, desktop),
            (b"29040001725", 0x0144_a475, notebook),
            (b"29040020750", 0x0144_a460, notebook),
        ] {
            let mut expected = std::vec![Some(PLAIN); 150];
            for &(index, low, high, c0, c2) in rows {
                expected[index] = Some((NO_EQUATION, [low, high, c0, 4.0, c2.unwrap_or(5.0)]));
            }
            assert_eq!(sent(&rom(name, build, &[])), expected, "{name:?}");
            // A newer VBIOS has the right equations.
            assert_eq!(
                sent(&rom(name, build + 1, &[])),
                std::vec![Some(PLAIN); 150]
            );
        }
    }

    #[test]
    fn a_gp104_notebook_board_gets_one_more_equation() {
        let none = || {
            let mut rows = std::vec![Some(PLAIN); 150];
            rows[0x94] = None;
            rows
        };
        // _nv051029rm. The last number is our choice: see SD-5581.
        let mut expected = none();
        expected[0x94] = Some((NO_EQUATION, [12_500.0, 68_750.0, 377_500.0, -181.25, 0.0]));
        for index in [0x7a, 0x92] {
            expected[index] = Some((0x94, PLAIN.1));
        }
        for name in [
            b"29140010725",
            b"29140030750",
            b"29150010750",
            b"G4180501950",
            b"G4180502975",
            b"G4180532985",
        ] {
            assert_eq!(sent(&rom(name, 0x014b_e4b1, &[0x94])), expected, "{name:?}");
            assert_eq!(sent(&rom(name, 0x014b_e4b2, &[0x94])), none());
            // With an equation in its place stock changes nothing.
            assert_eq!(
                sent(&rom(name, 0x014b_e4b1, &[])),
                std::vec![Some(PLAIN); 150]
            );
            // A type that stock makes no equation for does not take its place.
            let mut type_4 = rom(name, 0x014b_e4b1, &[]);
            type_4[EQUATIONS + 0x94 * EQUATION_BYTES] = 4;
            assert_eq!(sent(&type_4), expected);
        }

        // Its output is in uV, and a change of variable 0 makes the PMU calculate it again.
        let rom = rom(b"29140010725", 0, &[0x94]);
        let vfe = ClockVfe::from_rom(&rom).unwrap();
        let mut group = std::vec![0; EQUATION_GROUP_BYTES];
        vfe.serialize_equations(&mut group).unwrap();
        assert_eq!(group[SENT + 0x94 * SENT_BYTES + 8], 2);
        let mut group = std::vec![0; VARIABLE_GROUP_BYTES];
        vfe.serialize_variables(&mut group).unwrap();
        // The mask in the row of variable 0 with the equations that need it.
        assert_ne!(group[0x30 + 0x2c + 0x94 / 8] & 1 << (0x94 % 8), 0);
    }

    #[test]
    fn other_boards_keep_the_equations_of_the_vbios() {
        for name in [
            b"G2100002400", // another SKU
            b"29040001700", // another chip SKU
            b"29140010750", // the chip SKU of another board of the list
            b"G4110000000",
        ] {
            assert_eq!(sent(&rom(name, 0, &[])), std::vec![Some(PLAIN); 150]);
        }
    }

    #[test]
    fn the_name_is_the_one_that_stock_has() {
        let listed = b"G2100000400";
        let other = b"G4110000000";
        let plain = std::vec![Some(PLAIN); 150];
        // _nv037435rm takes each 'i' token in turn, so the last one stays.
        assert_ne!(
            sent(&rom_with(&[(2, 0x42, other, 0), (2, 0x42, listed, 0)], &[])),
            plain
        );
        assert_eq!(
            sent(&rom_with(&[(2, 0x42, listed, 0), (2, 0x42, other, 0)], &[])),
            plain
        );
        // It clears the names for version 1 and for 0x40 bytes or less.
        assert_eq!(
            sent(&rom_with(
                &[(2, 0x42, listed, 0), (1, 0x42, listed, 0)],
                &[]
            )),
            plain
        );
        assert_eq!(sent(&rom_with(&[(2, 0x40, listed, 0)], &[])), plain);
        assert_ne!(sent(&rom_with(&[(2, 0x41, listed, 0)], &[])), plain);
    }

    #[test]
    fn a_listed_board_without_the_equations_is_refused() {
        for (name, missing) in [
            (b"G2100000400", 0x2f),
            (b"29040001725", 0x85),
            (b"29140010725", 0x7a),
        ] {
            let rom = rom(name, 0, &[missing, 0x94]);
            assert_eq!(
                ClockVfe::from_rom(&rom).err(),
                Some(NvStatus::NOT_SUPPORTED)
            );
        }
    }
}
