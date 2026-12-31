//! GP107 voltage-frequency equations and variables for the legacy PERF unit.

use super::{gp107_clock_thermal::ClockThermal, gp107_voltage, rom_bit};
use crate::le;
use nv_rs_abi::NvStatus;

const VFE_HEADER_BYTES: usize = 7;
const VBIOS_VARIABLE_BYTES: usize = 0x19;
const VBIOS_EQUATION_BYTES: usize = 0x18;
// Bit 15 of the u16 dependency mask is RESOLVED, leaving 15 variable slots
// (nvgpu@1ae0167 vfe_var.c:75 allows up to 32; GP102 VBIOS uses 10).
const MAX_VARIABLES: usize = 15;
const MAX_EQUATIONS: usize = 0x96;
const CVB_POINTER: usize = 0x20;

const VARIABLE_HEADER_BYTES: usize = 0x30;
const VARIABLE_BYTES: usize = 0x1e0;
pub const VARIABLE_GROUP_BYTES: usize = VARIABLE_HEADER_BYTES + 255 * VARIABLE_BYTES;
const EQUATION_HEADER_BYTES: usize = 0x110;
const EQUATION_BYTES: usize = 0x90;
pub const EQUATION_GROUP_BYTES: usize = EQUATION_HEADER_BYTES + 2048 * EQUATION_BYTES;

const DISABLED: u8 = 0;
const FREQUENCY: u8 = 1;
const VOLTAGE: u8 = 2;
const TEMPERATURE: u8 = 3;
const FUSE: u8 = 4;
const PRODUCT: u8 = 5;
const SUM: u8 = 6;

const QUADRATIC: u8 = 1;
const MINMAX: u8 = 2;
const COMPARE: u8 = 3;
const INVALID_INDEX: u8 = u8::MAX;
const RESOLVED: u16 = 1 << 15;

type Variable = [u8; VBIOS_VARIABLE_BYTES];
type Equation = [u8; VBIOS_EQUATION_BYTES];

pub struct ClockVfe<'a> {
    variables: &'a [Variable],
    equations: &'a [Equation],
    fields: &'a [[u8; 3]],
    field_registers: &'a [[u8; 13]],
    polling_period_ms: u8,
}

fn unsupported() -> NvStatus {
    NvStatus::NOT_SUPPORTED
}

fn field_rows<const ROW_BYTES: usize>(
    rom: &[u8],
    address: u16,
) -> Result<&[[u8; ROW_BYTES]], NvStatus> {
    let table = super::gp107_voltage::rom_slice_at(rom, usize::from(address))?;
    let &[0x10, stride, count, ..] = table else {
        return Err(unsupported());
    };
    if usize::from(stride) != ROW_BYTES {
        return Err(unsupported());
    }
    let end = 3 + usize::from(count) * ROW_BYTES;
    Ok(table
        .get(3..end)
        .ok_or(NvStatus::INVALID_ARGUMENT)?
        .as_chunks::<ROW_BYTES>()
        .0)
}

fn equation_active(equation: &Equation) -> bool {
    matches!(equation[0], QUADRATIC | MINMAX | COMPARE)
}

fn has_active_equation(equations: &[Equation], index: u8) -> bool {
    equations
        .get(usize::from(index))
        .is_some_and(equation_active)
}

fn branch_equations(equation: &Equation) -> Option<[u8; 2]> {
    match equation[0] {
        MINMAX => Some([equation[0x0b], equation[0x0c]]),
        COMPARE => Some([equation[0x0f], equation[0x10]]),
        _ => None,
    }
}

impl<'a> ClockVfe<'a> {
    pub fn from_rom(rom: &'a [u8]) -> Result<Self, NvStatus> {
        let performance = gp107_voltage::locate_token_v2(rom, rom_bit::BitTokenId::Perf)?;
        let table = gp107_voltage::table_slice(rom, performance, CVB_POINTER)?;
        let &[0x30, 7, 0x19, variables, 0x18, equations, polling_period_ms, ..] = table else {
            return Err(unsupported());
        };
        let variables = usize::from(variables);
        let equations = usize::from(equations);
        if variables == 0
            || variables > MAX_VARIABLES
            || equations == 0
            || equations > MAX_EQUATIONS
        {
            return Err(unsupported());
        }
        let equation_start = VFE_HEADER_BYTES + variables * VBIOS_VARIABLE_BYTES;
        let end = equation_start + equations * VBIOS_EQUATION_BYTES;
        let variables = table
            .get(VFE_HEADER_BYTES..equation_start)
            .ok_or(NvStatus::INVALID_ARGUMENT)?
            .as_chunks::<VBIOS_VARIABLE_BYTES>()
            .0;
        let equations = table
            .get(equation_start..end)
            .ok_or(NvStatus::INVALID_ARGUMENT)?
            .as_chunks::<VBIOS_EQUATION_BYTES>()
            .0;
        if variables.iter().any(|row| row[0] > SUM) || equations.iter().any(|row| row[0] > 5) {
            return Err(unsupported());
        }
        let virtual_tables =
            gp107_voltage::locate_token_bytes(rom, rom_bit::BitTokenId::Virtual, 1)?;
        if virtual_tables.len() < 4 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let vfe = Self {
            variables,
            equations,
            fields: field_rows(rom, le::idx::u16(virtual_tables, 0))?,
            field_registers: field_rows(rom, le::idx::u16(virtual_tables, 2))?,
            polling_period_ms,
        };
        if vfe.variables.iter().any(|row| row[0] == TEMPERATURE) {
            let thermal = ClockThermal::from_rom(rom)?;
            for row in vfe.variables.iter().filter(|row| row[0] == TEMPERATURE) {
                if !thermal.has_channel(row[9]) {
                    return Err(unsupported());
                }
            }
        }
        vfe.validate_graph()?;
        Ok(vfe)
    }

    pub(super) fn has_equation(&self, index: u8) -> bool {
        has_active_equation(self.equations, index)
    }

    pub fn serialize_equations(&self, out: &mut [u8]) -> Result<(), NvStatus> {
        if out.len() != EQUATION_GROUP_BYTES {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let slots = self
            .equations
            .iter()
            .rposition(equation_active)
            .ok_or_else(unsupported)?
            + 1;
        gp107_voltage::init_boardobj_header(out, 5, u8::MAX, 0x1a, slots as u16);
        for (index, equation) in self.equations.iter().enumerate() {
            let kind = match equation[0] {
                QUADRATIC => 3,
                MINMAX => 2,
                COMPARE => 1,
                _ => continue,
            };
            out[8 + index / 8] |= 1 << (index % 8);
            let start = EQUATION_HEADER_BYTES + index * EQUATION_BYTES;
            let row = &mut out[start..start + EQUATION_BYTES];
            row[0] = kind;
            row[4] = equation[1];
            row[6] = equation[2];
            row[7] = if equation[2] == INVALID_INDEX {
                u8::MAX
            } else {
                0
            };
            row[8] = equation[0x17] & 0xf;
            le::idx::copy(&mut row[0x0c..0x14], &equation[3..0x0b]);
            if let Some([first, second]) = branch_equations(equation) {
                row[0x1a] = first;
                row[0x1c] = second;
                if equation[0] == MINMAX {
                    row[0x18] = equation[0x0d] & 1;
                } else {
                    row[0x18] = equation[0x11] & 7;
                    le::idx::copy(&mut row[0x20..0x24], &equation[0x0b..0x0f]);
                }
            } else {
                le::idx::copy(&mut row[0x18..0x24], &equation[0x0b..0x17]);
            }
        }
        Ok(())
    }

    pub fn serialize_variables(&self, out: &mut [u8]) -> Result<(), NvStatus> {
        if out.len() != VARIABLE_GROUP_BYTES {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let slots = self
            .variables
            .iter()
            .rposition(|row| row[0] != DISABLED)
            .ok_or_else(unsupported)?
            + 1;
        gp107_voltage::init_boardobj_header(out, 2, u8::MAX, 0x19, slots as u16);
        out[0x28] = self.polling_period_ms;
        for (index, variable) in self.variables.iter().enumerate() {
            let kind = match variable[0] {
                FREQUENCY => 5,
                VOLTAGE => 9,
                TEMPERATURE => 8,
                FUSE => 7,
                PRODUCT => 2,
                SUM => 3,
                _ => continue,
            };
            out[8 + index / 8] |= 1 << (index % 8);
            let row = variable_row(out, index);
            row[0] = kind;
            le::idx::copy(&mut row[4..12], &variable[1..9]);
            match variable[0] {
                TEMPERATURE => {
                    row[0x13c] = variable[9];
                    let hysteresis_positive = u32::from(variable[10]) << 5;
                    let hysteresis_negative = u32::from(variable[11]) << 5;
                    le::idx::put_u32(row, 0x140, hysteresis_positive);
                    le::idx::put_u32(row, 0x144, hysteresis_negative);
                    le::idx::put_u32(row, 0x14c, 0x9600);
                }
                FUSE => self.serialize_fuse(variable, row)?,
                PRODUCT | SUM => {
                    row[0x130] = variable[9];
                    row[0x131] = variable[10];
                }
                _ => {}
            }
        }
        self.write_dependency_masks(out)
    }

    fn serialize_fuse(&self, variable: &Variable, row: &mut [u8]) -> Result<(), NvStatus> {
        let field_id = variable[9];
        let version_id = variable[10];
        let flags = variable[12];
        if field_id == version_id || flags & !7 != 0 || matches!(version_id, 0 | u8::MAX) {
            return Err(unsupported());
        }
        // The PMU reads these fuse descriptors itself and applies the ROM's
        // scale and offset after checking the fuse version.
        row[0x14c] = (flags >> 1) & 1;
        row[0x144] = row[0x14c]; // Default value signedness.
        row[0x14d] = variable[11];
        row[0x14e] = (flags >> 2) & 1;
        row[0x14f] = 1; // Version check enabled.
        row[0x151] = flags & 1;
        le::idx::copy(&mut row[0x148..0x14c], &variable[0x0d..0x11]);
        le::idx::copy(&mut row[0x154..0x15c], &variable[0x11..0x19]);
        row[0x15c] = field_id;
        row[0x15d] = version_id;
        self.serialize_field(field_id, row, 0x160)?;
        self.serialize_field(version_id, row, 0x1a0)
    }

    fn serialize_field(&self, id: u8, row: &mut [u8], offset: usize) -> Result<(), NvStatus> {
        let mut segments = self.fields.iter().filter(|field| field[0] == id);
        let field = segments.next().ok_or_else(unsupported)?;
        if segments.next().is_some() {
            return Err(unsupported());
        }
        let bits = le::idx::u16(field, 1);
        let register_index = usize::from((bits >> 10) & 0xf);
        let register = self
            .field_registers
            .get(register_index)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        let low = (bits & 0x1f) as u8;
        let high = ((bits >> 5) & 0x1f) as u8;
        // This GP107 BIOS uses one direct dword register segment per field.
        if register[0] >> 3 != 6 || low > high {
            return Err(unsupported());
        }
        row[offset] = 1; // Segment count.
        row[offset + 4] = 1; // Direct register descriptor.
        row[offset + 8] = low;
        row[offset + 9] = high;
        le::idx::copy(&mut row[offset + 0x0c..offset + 0x10], &register[1..5]);
        Ok(())
    }

    #[inline(never)]
    fn resolve_graph(&self) -> Result<([u16; MAX_VARIABLES], [u16; MAX_EQUATIONS]), NvStatus> {
        let mut leaves = [0u16; MAX_VARIABLES];
        for (index, variable) in self.variables.iter().enumerate() {
            let mask = match variable[0] {
                DISABLED => continue,
                PRODUCT | SUM => {
                    let earlier = &leaves[..index];
                    let first = *earlier
                        .get(usize::from(variable[9]))
                        .ok_or_else(unsupported)?;
                    let second = *earlier
                        .get(usize::from(variable[10]))
                        .ok_or_else(unsupported)?;
                    if first == 0 || second == 0 {
                        return Err(unsupported());
                    }
                    first | second
                }
                _ => 1 << index,
            };
            leaves[index] = mask;
        }

        // Resolve each complete equation chain before using it as a branch.
        // A pass with pending nodes and no changes indicates a bad reference
        // or a cycle. The ROM table limits keep this storage off the heap.
        let mut chains = [0u16; MAX_EQUATIONS];
        loop {
            let mut pending = false;
            let mut progress = false;
            for (index, equation) in self.equations.iter().enumerate() {
                if !equation_active(equation) || chains[index] != 0 {
                    continue;
                }
                if let Some(mut mask) =
                    equation_dependencies(equation, self.equations, &leaves, &chains)?
                {
                    if equation[2] != INVALID_INDEX {
                        if !self.has_equation(equation[2]) {
                            return Err(unsupported());
                        }
                        let next = chains[usize::from(equation[2])];
                        if next == 0 {
                            pending = true;
                            continue;
                        }
                        mask |= next;
                    }
                    chains[index] = mask | RESOLVED;
                    progress = true;
                } else {
                    pending = true;
                }
            }
            if !pending {
                break;
            }
            if !progress {
                return Err(unsupported());
            }
        }
        Ok((leaves, chains))
    }

    fn validate_graph(&self) -> Result<(), NvStatus> {
        self.resolve_graph().map(|_| ())
    }

    #[inline(never)]
    fn write_dependency_masks(&self, out: &mut [u8]) -> Result<(), NvStatus> {
        let (leaves, chains) = self.resolve_graph()?;
        for (index, variable) in self.variables.iter().enumerate() {
            if variable[0] == DISABLED {
                continue;
            }
            let mask = leaves[index];
            for leaf in 0..self.variables.len() {
                if mask & (1 << leaf) != 0 {
                    variable_row(out, leaf)[0x0c + index / 8] |= 1 << (index % 8);
                }
            }
        }
        for (index, equation) in self.equations.iter().enumerate() {
            if !equation_active(equation) {
                continue;
            }
            // The root's next equation tracks its own dependencies. Compare
            // and min/max nodes include complete chains for both branches.
            let mask = equation_dependencies(equation, self.equations, &leaves, &chains)?
                .ok_or_else(unsupported)?;
            for leaf in 0..self.variables.len() {
                if mask & (1 << leaf) != 0 {
                    variable_row(out, leaf)[0x2c + index / 8] |= 1 << (index % 8);
                }
            }
        }
        Ok(())
    }
}

fn equation_dependencies(
    equation: &Equation,
    equations: &[Equation],
    leaves: &[u16; MAX_VARIABLES],
    chains: &[u16; MAX_EQUATIONS],
) -> Result<Option<u16>, NvStatus> {
    if equation[2] != INVALID_INDEX && usize::from(equation[2]) >= equations.len() {
        return Err(unsupported());
    }
    let mut mask = 0;
    if equation[0] != MINMAX {
        mask = *leaves
            .get(usize::from(equation[1]))
            .ok_or_else(unsupported)?;
        if mask == 0 {
            return Err(unsupported());
        }
    }
    if let Some([first, second]) = branch_equations(equation) {
        if [first, second]
            .into_iter()
            .any(|branch| !has_active_equation(equations, branch))
        {
            return Err(unsupported());
        }
        let first = chains[usize::from(first)];
        let second = chains[usize::from(second)];
        if first == 0 || second == 0 {
            return Ok(None);
        }
        mask |= first | second;
    }
    Ok(Some(mask & !RESOLVED))
}

fn variable_row(out: &mut [u8], index: usize) -> &mut [u8] {
    let start = VARIABLE_HEADER_BYTES + index * VARIABLE_BYTES;
    &mut out[start..start + VARIABLE_BYTES]
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use crate::gpu::gp107_clock_programs::ClockPrograms;

    #[test]
    #[ignore = "requires the GP107 board ROM and a PMU capture from NVIDIA's drivers"]
    fn gp107_clock_vfe_matches_stock() {
        let mut rom = std::fs::read(std::env::var_os("GP107_BOARD_ROM").unwrap()).unwrap();
        let dir = std::path::PathBuf::from(std::env::var_os("GP107_STOCK_BOARD_GROUPS").unwrap());
        let vfe = ClockVfe::from_rom(&rom).unwrap();
        let programs = ClockPrograms::from_rom(&rom).unwrap();
        assert_eq!(programs.validate_vfe(&vfe), Ok(()));
        let mut equations = std::vec![0u8; EQUATION_GROUP_BYTES];
        let mut variables = std::vec![0u8; VARIABLE_GROUP_BYTES];
        vfe.serialize_equations(&mut equations).unwrap();
        vfe.serialize_variables(&mut variables).unwrap();
        for (class, output, file) in [
            (0x19, variables, "group_13_19_1a23b0.bin"),
            (0x1a, equations, "group_13_1a_15a2a0.bin"),
        ] {
            let capture = std::fs::read(dir.join(file)).unwrap();
            assert_eq!(output.len(), capture.len());
            for (offset, (actual, stock)) in output.into_iter().zip(capture).enumerate() {
                assert_eq!(actual, stock, "PERF class {class:#x} offset {offset:#x}");
            }
        }

        let bit = rom_bit::locate(&rom, 0).unwrap();
        let perf =
            gp107_voltage::token_bytes(&rom, bit.offset, rom_bit::BitTokenId::Perf, 2).unwrap();
        let cvb = le::idx::u32(perf, CVB_POINTER) as usize;
        let equations = cvb + VFE_HEADER_BYTES + usize::from(rom[cvb + 3]) * VBIOS_VARIABLE_BYTES;
        // The P2000's boost clock program uses equation 8. Kind 4 is omitted.
        rom[equations + 8 * VBIOS_EQUATION_BYTES] = 4;
        let vfe = ClockVfe::from_rom(&rom).unwrap();
        let programs = ClockPrograms::from_rom(&rom).unwrap();
        assert!(vfe.has_equation(9));
        assert_eq!(programs.validate_vfe(&vfe), Err(NvStatus::NOT_SUPPORTED));
    }

    #[test]
    fn vfe_3x_accepts_ten_variables_and_rejects_sixteen() {
        let make_rom = |var_count: u8| {
            let mut rom = super::super::gp107_voltage::test_rom::synthetic_bit_rom(
                0x800,
                0x100,
                &[(b'P', 2, 0x30, 0x0200), (b'V', 1, 4, 0x0240)],
            );

            // Perf +0x20 -> VFE 3.0 @ 0x300
            rom[0x220..0x224].copy_from_slice(&0x0300u32.to_le_bytes());
            // Virtual field/reg tables @ 0x260, 0x280 (empty 0-count v0x10 tables)
            rom[0x240..0x242].copy_from_slice(&0x0260u16.to_le_bytes());
            rom[0x242..0x244].copy_from_slice(&0x0280u16.to_le_bytes());
            rom[0x260..0x263].copy_from_slice(&[0x10, 3, 0]);
            rom[0x280..0x283].copy_from_slice(&[0x10, 13, 0]);

            // VFE 3.0 header @ 0x300
            rom[0x300..0x307].copy_from_slice(&[0x30, 7, 0x19, var_count, 0x18, 1, 200]);
            for i in 0..usize::from(var_count) {
                let off = 0x307 + i * VBIOS_VARIABLE_BYTES;
                rom[off] = if i == usize::from(var_count) - 1 {
                    SUM
                } else {
                    FREQUENCY
                };
                if rom[off] == SUM {
                    rom[off + 9] = 0;
                    rom[off + 10] = 1;
                }
            }
            let eq = 0x307 + usize::from(var_count) * VBIOS_VARIABLE_BYTES;
            rom[eq] = QUADRATIC;
            rom[eq + 1] = var_count - 1;
            rom[eq + 2] = INVALID_INDEX;
            rom
        };

        let rom10 = make_rom(10);
        let vfe = ClockVfe::from_rom(&rom10).unwrap();
        let mut vars = std::vec![0u8; VARIABLE_GROUP_BYTES];
        let mut eqs = std::vec![0u8; EQUATION_GROUP_BYTES];
        assert_eq!(vfe.serialize_variables(&mut vars), Ok(()));
        assert_eq!(vfe.serialize_equations(&mut eqs), Ok(()));
        // Leaf variables 0 and 1 both feed derived SUM variable 9 (byte 0x0d bit 1) and eq 0.
        assert_ne!(vars[VARIABLE_HEADER_BYTES + 0x0d] & (1 << 1), 0);
        assert_ne!(vars[VARIABLE_HEADER_BYTES + 0x2c] & 1, 0);

        let rom16 = make_rom(16);
        assert!(matches!(
            ClockVfe::from_rom(&rom16),
            Err(NvStatus::NOT_SUPPORTED)
        ));
    }

    #[test]
    fn vfe_rejects_dangling_equation_reference_and_cycle_before_serialization() {
        let build_vfe_rom = |eqs: &[[u8; VBIOS_EQUATION_BYTES]]| {
            let mut rom = super::super::gp107_voltage::test_rom::synthetic_bit_rom(
                0x800,
                0x100,
                &[(b'P', 2, 0x40, 0x0200), (b'V', 1, 4, 0x0280)],
            );
            rom[0x280..0x282].copy_from_slice(&0x0300u16.to_le_bytes());
            rom[0x282..0x284].copy_from_slice(&0x0320u16.to_le_bytes());
            rom[0x300..0x303].copy_from_slice(&[0x10, 3, 0]);
            rom[0x320..0x323].copy_from_slice(&[0x10, 13, 0]);
            rom[0x220..0x224].copy_from_slice(&0x0400u32.to_le_bytes());
            rom[0x400..0x407].copy_from_slice(&[0x30, 7, 0x19, 1, 0x18, eqs.len() as u8, 50]);
            rom[0x407] = FREQUENCY;
            let eq_base = 0x407 + VBIOS_VARIABLE_BYTES;
            for (i, eq) in eqs.iter().enumerate() {
                rom[eq_base + i * VBIOS_EQUATION_BYTES..eq_base + (i + 1) * VBIOS_EQUATION_BYTES]
                    .copy_from_slice(eq);
            }
            rom
        };
        let mut valid_eq = [0u8; VBIOS_EQUATION_BYTES];
        valid_eq[0] = QUADRATIC;
        valid_eq[1] = 0;
        valid_eq[2] = INVALID_INDEX;
        let rom_ok = build_vfe_rom(&[valid_eq]);
        let vfe = ClockVfe::from_rom(&rom_ok).expect("valid single-equation VFE");
        let mut eq_out = std::vec![0u8; EQUATION_GROUP_BYTES];
        assert_eq!(vfe.serialize_equations(&mut eq_out), Ok(()));

        let mut dangling = valid_eq;
        dangling[2] = 1;
        assert_eq!(
            ClockVfe::from_rom(&build_vfe_rom(&[dangling])).err(),
            Some(NvStatus::NOT_SUPPORTED)
        );

        let mut eq0 = valid_eq;
        let mut eq1 = valid_eq;
        eq0[2] = 1;
        eq1[2] = 0;
        assert_eq!(
            ClockVfe::from_rom(&build_vfe_rom(&[eq0, eq1])).err(),
            Some(NvStatus::NOT_SUPPORTED)
        );
    }

    #[test]
    fn vfe_validates_temperature_channel_and_branch_equation_dependencies() {
        let build_rom = |var_rows: &[[u8; VBIOS_VARIABLE_BYTES]],
                         eqs: &[[u8; VBIOS_EQUATION_BYTES]],
                         thermal_channels: Option<&[[u8; 5]]>| {
            let mut rom = super::super::gp107_voltage::test_rom::synthetic_bit_rom(
                0x900,
                0x100,
                &[(b'P', 2, 0x50, 0x0200), (b'V', 1, 4, 0x0280)],
            );
            rom[0x280..0x282].copy_from_slice(&0x0300u16.to_le_bytes());
            rom[0x282..0x284].copy_from_slice(&0x0320u16.to_le_bytes());
            rom[0x300..0x303].copy_from_slice(&[0x10, 3, 0]);
            rom[0x320..0x323].copy_from_slice(&[0x10, 13, 0]);
            if let Some(chans) = thermal_channels {
                // Perf token +0x14 (devices @ 0x340) and +0x48 (channels @ 0x360)
                rom[0x214..0x218].copy_from_slice(&0x0340u32.to_le_bytes());
                rom[0x248..0x24c].copy_from_slice(&0x0360u32.to_le_bytes());
                rom[0x340..0x347].copy_from_slice(&[0x10, 4, 3, 1, 1, 0, 0]);
                rom[0x360..0x369].copy_from_slice(&[0x10, 9, 5, chans.len() as u8, 0, 0, 0, 0, 0]);
                for (i, ch) in chans.iter().enumerate() {
                    rom[0x369 + i * 5..0x369 + (i + 1) * 5].copy_from_slice(ch);
                }
            }
            rom[0x220..0x224].copy_from_slice(&0x0400u32.to_le_bytes());
            rom[0x400..0x407].copy_from_slice(&[
                0x30,
                7,
                0x19,
                var_rows.len() as u8,
                0x18,
                eqs.len() as u8,
                50,
            ]);
            for (i, v) in var_rows.iter().enumerate() {
                rom[0x407 + i * VBIOS_VARIABLE_BYTES..0x407 + (i + 1) * VBIOS_VARIABLE_BYTES]
                    .copy_from_slice(v);
            }
            let eq_base = 0x407 + var_rows.len() * VBIOS_VARIABLE_BYTES;
            for (i, eq) in eqs.iter().enumerate() {
                rom[eq_base + i * VBIOS_EQUATION_BYTES..eq_base + (i + 1) * VBIOS_EQUATION_BYTES]
                    .copy_from_slice(eq);
            }
            rom
        };

        let mut freq = [0u8; VBIOS_VARIABLE_BYTES];
        freq[0] = FREQUENCY;
        let mut temp0 = [0u8; VBIOS_VARIABLE_BYTES];
        temp0[0] = TEMPERATURE;
        temp0[9] = 0; // channel 0
        let mut temp1 = temp0;
        temp1[9] = 1; // channel 1

        let mut q0 = [0u8; VBIOS_EQUATION_BYTES];
        q0[0] = QUADRATIC;
        q0[1] = 0;
        q0[2] = INVALID_INDEX;
        let mut q1 = q0;
        q1[1] = 1;

        // Missing thermal table fails closed for TEMPERATURE variable.
        assert_eq!(
            ClockVfe::from_rom(&build_rom(&[freq, temp0], &[q0], None)).err(),
            Some(NvStatus::INVALID_ARGUMENT)
        );
        // Channel 0 enabled, channel 1 disabled: temp0 passes, temp1 fails closed.
        let chans = [[1u8, 0, 0, 0, 1], [0, 0, 0, 0, 0]];
        assert!(ClockVfe::from_rom(&build_rom(&[freq, temp0], &[q0, q1], Some(&chans))).is_ok());
        assert_eq!(
            ClockVfe::from_rom(&build_rom(&[freq, temp1], &[q0, q1], Some(&chans))).err(),
            Some(NvStatus::NOT_SUPPORTED)
        );
        // Out-of-range channel index (5) also fails closed.
        let mut temp5 = temp0;
        temp5[9] = 5;
        assert_eq!(
            ClockVfe::from_rom(&build_rom(&[freq, temp5], &[q0, q1], Some(&chans))).err(),
            Some(NvStatus::NOT_SUPPORTED)
        );

        // MINMAX (eq 2 -> branches eq 0 & eq 1) and COMPARE (eq 3 -> branches eq 2 & eq 0):
        // verify serialized dependency masks for both variables (var 0 -> eqs 0,2,3; var 1 -> eqs 1,2,3).
        let mut mm = [0u8; VBIOS_EQUATION_BYTES];
        mm[0] = MINMAX;
        mm[1] = 0;
        mm[2] = INVALID_INDEX;
        mm[0x0b] = 0;
        mm[0x0c] = 1;
        let mut cmp = [0u8; VBIOS_EQUATION_BYTES];
        cmp[0] = COMPARE;
        cmp[1] = 0;
        cmp[2] = INVALID_INDEX;
        cmp[0x0f] = 2;
        cmp[0x10] = 0;
        let rom_branch = build_rom(&[freq, temp0], &[q0, q1, mm, cmp], Some(&chans));
        let vfe = ClockVfe::from_rom(&rom_branch).expect("valid MINMAX/COMPARE VFE graph");
        let mut var_out = std::vec![0u8; VARIABLE_GROUP_BYTES];
        vfe.serialize_variables(&mut var_out).unwrap();
        // Variable 0 feeds eq 0 (bit 0), eq 2 (bit 2), eq 3 (bit 3) => 0b1101 = 0x0d.
        assert_eq!(var_out[VARIABLE_HEADER_BYTES + 0x2c], 0x0d);
        // Variable 1 feeds eq 1 (bit 1), eq 2 (bit 2), eq 3 (bit 3) => 0b1110 = 0x0e.
        assert_eq!(var_out[VARIABLE_HEADER_BYTES + VARIABLE_BYTES + 0x2c], 0x0e);

        // Cycle through MINMAX / COMPARE branches must be rejected.
        let mut mm_cyc = mm;
        mm_cyc[0x0b] = 3; // eq 2 -> eq 3 -> eq 2 cycle
        assert_eq!(
            ClockVfe::from_rom(&build_rom(
                &[freq, temp0],
                &[q0, q1, mm_cyc, cmp],
                Some(&chans)
            ))
            .err(),
            Some(NvStatus::NOT_SUPPORTED)
        );
    }

    #[test]
    fn from_rom_rejects_truncated_vfe_table_without_panicking() {
        let mut short_rom =
            super::super::gp107_voltage::test_rom::synthetic_pascal_clock_and_perf_rom(0x28);
        short_rom[0x240 + 0x20..0x240 + 0x24].copy_from_slice(&0x05f0u32.to_le_bytes());
        short_rom[0x5f0..0x5f7].copy_from_slice(&[0x30, 7, 0x19, 2, 0x18, 1, 5]);
        assert_eq!(
            ClockVfe::from_rom(&short_rom).err(),
            Some(NvStatus::INVALID_ARGUMENT)
        );
    }
}
