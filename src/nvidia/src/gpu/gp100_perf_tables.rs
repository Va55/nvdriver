//! GP100 BIT `P` v2 performance tables: P-states (+0x00), base clocks
//! (+0x38), VFE variables and equations (+0x20) with the BIT `V` v1 fuse
//! field tables, and the thermal device (+0x14) and channel (+0x48) tables.
//!
//! Layouts are nvgpu's P-state 5.x (`vbios_pstate_header_5x`, l4t-r28),
//! VFE 3.x, VFIELD 1.0 and thermal 1.x (`include/nvgpu/bios.h`).
//! The base-clock table is version 0x20, which neither nvgpu nor nouveau
//! (version 0x10 only) parses; its records are kept raw.

use super::gp100_vbios_tables::{
    records, table_v10, u16_at, u32_at, Error, Gp100Rom, Result, Table,
};

const MAX_PSTATES: usize = 16;
const PSTATE_CLOCKS: usize = super::gp100_clock_tables::DOMAIN_COUNT;
const PSTATE_BYTES: usize = 3 + PSTATE_CLOCKS * 6;
const BASE_CLOCK_BYTES: usize = 1 + 4 * 10;
const MAX_BASE_CLOCKS: usize = 16;
const MAX_VARIABLES: usize = 16;
const MAX_EQUATIONS: usize = 255;
const VARIABLE_BYTES: usize = 0x19;
const EQUATION_BYTES: usize = 0x18;
const MAX_FIELDS: usize = 32;
const MAX_FIELD_REGISTERS: usize = 16;
const MAX_THERM_DEVICES: usize = 32;
const MAX_THERM_CHANNELS: usize = 32;
const SKIP: u8 = 0xff;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClockBounds {
    pub nominal_mhz: u16,
    pub min_mhz: u16,
    pub max_mhz: u16,
}

impl ClockBounds {
    pub(crate) const fn from_pstate_words(nominal: u16, range: u32) -> Self {
        Self {
            nominal_mhz: Self::pstate_mhz(nominal),
            min_mhz: Self::pstate_mhz(range as u16),
            max_mhz: Self::pstate_mhz((range >> 14) as u16),
        }
    }

    pub(crate) const fn pstate_mhz(word: u16) -> u16 {
        word & 0x3fff
    }
}

/// A P-state 5.x entry; clock bounds follow the clocks-table domain order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pstate {
    /// VBIOS level; P-state number is 15 - level as in `gp107_clock_pstate`.
    pub level: u8,
    pub flags0: u8,
    pub lpwr_entry: u8,
    pub clocks: [ClockBounds; PSTATE_CLOCKS],
}

pub struct Pstates {
    pstates: [Option<Pstate>; MAX_PSTATES],
    rows: u8,
    pub flags0: u8,
    pub initial_level: u8,
    pub cpi: [u8; 2],
}

impl Pstates {
    pub fn from_rom(rom: &Gp100Rom<'_>) -> Result<Self> {
        let table = Table::Pstates;
        let data = rom.perf_table(table, 0x00)?;
        let &[0x50, 10, 3, count, 6, clocks, flags0, initial, cpi0, cpi1, ..] = data else {
            return Err(Error::Header(table));
        };
        if count == 0 || usize::from(count) > MAX_PSTATES || usize::from(clocks) != PSTATE_CLOCKS {
            return Err(Error::Header(table));
        }
        let body = records(table, data, 10, PSTATE_BYTES, usize::from(count))?;
        let mut pstates = [None; MAX_PSTATES];
        let mut levels = 0u16;
        for (index, record) in body.as_chunks::<PSTATE_BYTES>().0.iter().enumerate() {
            let bad = Error::Record(table, index as u8);
            if record[0] == SKIP {
                continue;
            }
            if record[0] > 15 || levels & (1 << record[0]) != 0 {
                return Err(bad);
            }
            levels |= 1 << record[0];
            let mut clocks = [ClockBounds::default(); PSTATE_CLOCKS];
            for (domain, bounds) in clocks.iter_mut().enumerate() {
                let at = 3 + domain * 6;
                let param0 = u16_at(record, at);
                let param1 = u32_at(record, at + 2);
                *bounds = ClockBounds::from_pstate_words(param0, param1);
                if param0 >> 14 != 0
                    || param1 >> 28 != 0
                    || bounds.min_mhz > bounds.nominal_mhz
                    || bounds.nominal_mhz > bounds.max_mhz
                {
                    return Err(bad);
                }
            }
            pstates[index] = Some(Pstate {
                level: record[0],
                flags0: record[1],
                lpwr_entry: record[2],
                clocks,
            });
        }
        if levels & 1u16.checked_shl(u32::from(initial)).unwrap_or(0) == 0 {
            return Err(Error::Header(table));
        }
        Ok(Self {
            pstates,
            rows: count,
            flags0,
            initial_level: initial,
            cpi: [cpi0, cpi1],
        })
    }

    pub fn rows(&self) -> u8 {
        self.rows
    }

    pub fn enabled(&self) -> impl Iterator<Item = &Pstate> {
        self.pstates.iter().flatten()
    }

    pub fn by_level(&self, level: u8) -> Option<&Pstate> {
        self.enabled().find(|p| p.level == level)
    }
}

/// The version 0x20 base-clock table at P+0x38. Header `[0x20, header
/// size, 1, rows, 4, 10, ...]`: one level byte and four ten-byte slots per
/// row (`gp107_clock_pstate` reads the same counts; bytes 3 and 5 are
/// equal on both P100 images, so the nouveau v0x10 order would give the
/// same shape). The header bytes after byte 5 are row indices or 0xff; what
/// each names is not known.
pub struct BaseClocks<'a> {
    pub header_size: u8,
    header: &'a [u8],
    rows: &'a [u8],
}

impl<'a> BaseClocks<'a> {
    pub fn from_rom(rom: &Gp100Rom<'a>, pstates: &Pstates) -> Result<Self> {
        let table = Table::BaseClocks;
        let data = rom.perf_table(table, 0x38)?;
        // 0x10 on 86.00.41.00.06, 0x12 on 86.00.4d.00.01.
        let &[0x20, header_size @ (0x10 | 0x12), 1, count, 4, 10, ..] = data else {
            return Err(Error::Header(table));
        };
        if count == 0 || usize::from(count) > MAX_BASE_CLOCKS {
            return Err(Error::Header(table));
        }
        let Some(header) = data.get(..usize::from(header_size)) else {
            return Err(Error::Truncated(table));
        };
        if header[6..]
            .iter()
            .any(|&index| index != SKIP && index >= count)
        {
            return Err(Error::Header(table));
        }
        let rows = records(
            table,
            data,
            usize::from(header_size),
            BASE_CLOCK_BYTES,
            usize::from(count),
        )?;
        for (index, row) in rows.as_chunks::<BASE_CLOCK_BYTES>().0.iter().enumerate() {
            if row[0] != SKIP && pstates.by_level(row[0]).is_none() {
                return Err(Error::Reference(table, index as u8));
            }
        }
        Ok(Self {
            header_size,
            header,
            rows,
        })
    }

    /// Header bytes 6.., the row indices of unknown meaning.
    pub fn index_bytes(&self) -> &'a [u8] {
        &self.header[6..]
    }

    pub fn rows(&self) -> impl Iterator<Item = &'a [u8; BASE_CLOCK_BYTES]> {
        self.rows.as_chunks::<BASE_CLOCK_BYTES>().0.iter()
    }

    pub fn row_count(&self) -> usize {
        self.rows.len() / BASE_CLOCK_BYTES
    }

    pub fn enabled_rows(&self) -> usize {
        self.rows().filter(|row| row[0] != SKIP).count()
    }
}

/// VFE 3.x variable types (nvgpu `VBIOS_VFE_3X_VAR_ENTRY_TYPE_*`).
pub const VAR_DISABLED: u8 = 0;
pub const VAR_VOLTAGE: u8 = 2;
pub const VAR_SENSED_TEMP: u8 = 3;
pub const VAR_SENSED_FUSE: u8 = 4;
pub const VAR_PRODUCT: u8 = 5;

/// VFE 3.x equation types (nvgpu `VBIOS_VFE_3X_EQU_ENTRY_TYPE_*`).
pub const EQU_DISABLED: u8 = 0;
pub const EQU_QUADRATIC: u8 = 1;
pub const EQU_MINMAX: u8 = 2;
pub const EQU_COMPARE: u8 = 3;
pub const EQU_QUADRATIC_FXP: u8 = 4;

pub type Variable = [u8; VARIABLE_BYTES];
pub type Equation = [u8; EQUATION_BYTES];

/// VFE variables and equations with the BIT `V` fuse field tables.
pub struct Vfe<'a> {
    variables: &'a [Variable],
    equations: &'a [Equation],
    fields: &'a [[u8; 3]],
    field_registers: &'a [[u8; 13]],
    pub polling_period_ms: u8,
}

fn vfield_rows<'a, const N: usize>(
    rom: &Gp100Rom<'a>,
    table: Table,
    pointer: usize,
    max: usize,
) -> Result<&'a [[u8; N]]> {
    let data = rom.virtual_table(table, pointer)?;
    let &[0x10, stride, count, ..] = data else {
        return Err(Error::Header(table));
    };
    if usize::from(stride) != N || count == 0 || usize::from(count) > max {
        return Err(Error::Header(table));
    }
    let body = records(table, data, 3, N, usize::from(count))?;
    Ok(body.as_chunks::<N>().0)
}

impl<'a> Vfe<'a> {
    pub fn from_rom(rom: &Gp100Rom<'a>, thermal: &Thermal<'_>) -> Result<Self> {
        let table = Table::Vfe;
        let data = rom.perf_table(table, 0x20)?;
        let &[0x30, 7, 0x19, nv, 0x18, ne, polling_period_ms, ..] = data else {
            return Err(Error::Header(table));
        };
        let (nv, ne) = (usize::from(nv), usize::from(ne));
        if nv == 0 || nv > MAX_VARIABLES || ne == 0 || ne > MAX_EQUATIONS {
            return Err(Error::Header(table));
        }
        let variables = records(table, data, 7, VARIABLE_BYTES, nv)?
            .as_chunks::<VARIABLE_BYTES>()
            .0;
        let equations = records(table, data, 7 + nv * VARIABLE_BYTES, EQUATION_BYTES, ne)?
            .as_chunks::<EQUATION_BYTES>()
            .0;
        let vfe = Self {
            variables,
            equations,
            fields: vfield_rows(rom, Table::VfieldFields, 0, MAX_FIELDS)?,
            field_registers: vfield_rows(rom, Table::VfieldRegisters, 2, MAX_FIELD_REGISTERS)?,
            polling_period_ms,
        };
        vfe.check_fields()?;
        vfe.check_variables(thermal)?;
        vfe.check_equations()?;
        Ok(vfe)
    }

    fn check_fields(&self) -> Result<()> {
        for (index, register) in self.field_registers.iter().enumerate() {
            // Code REG (bits 7:5 = 1), DWORD size (bits 4:3 = 2), one
            // aligned BAR0 address, no indexed access.
            let address = u32_at(register, 1);
            if register[0] >> 5 != 1
                || (register[0] >> 3) & 3 != 2
                || address == 0
                || address & 3 != 0
                || address >= 0x0100_0000
                || register[5..].iter().any(|&b| b != 0)
            {
                return Err(Error::Record(Table::VfieldRegisters, index as u8));
            }
        }
        let mut ids = [false; 256];
        for (index, field) in self.fields.iter().enumerate() {
            let desc = u16_at(field, 1);
            let (start, stop, register) = (desc & 0x1f, (desc >> 5) & 0x1f, (desc >> 10) & 0xf);
            if desc >> 14 != 0
                || start > stop
                || usize::from(register) >= self.field_registers.len()
                || ids[usize::from(field[0])]
            {
                return Err(Error::Record(Table::VfieldFields, index as u8));
            }
            ids[usize::from(field[0])] = true;
        }
        Ok(())
    }

    fn has_field(&self, id: u8) -> bool {
        self.fields.iter().any(|field| field[0] == id)
    }

    fn check_variables(&self, thermal: &Thermal<'_>) -> Result<()> {
        for (index, variable) in self.variables.iter().enumerate() {
            let bad = Error::Record(Table::Vfe, index as u8);
            let reference = Error::Reference(Table::Vfe, index as u8);
            match variable[0] {
                // Both images: no disabled variables. The voltage variable
                // carries nonzero param0 bytes whose meaning for a voltage
                // variable nvgpu does not define; they are not checked.
                VAR_VOLTAGE => {}
                VAR_SENSED_TEMP => {
                    if !thermal.is_channel(variable[9]) {
                        return Err(reference);
                    }
                }
                VAR_SENSED_FUSE => {
                    // Use-default and signed flags only (param0 bits 25:24).
                    if variable[12] & !3 != 0 {
                        return Err(bad);
                    }
                    if !self.has_field(variable[9]) || !self.has_field(variable[10]) {
                        return Err(reference);
                    }
                }
                VAR_PRODUCT => {
                    // Both operands are earlier, enabled variables.
                    for operand in [variable[9], variable[10]] {
                        let earlier = self.variables[..index].get(usize::from(operand));
                        if earlier.is_none_or(|v| v[0] == VAR_DISABLED) {
                            return Err(reference);
                        }
                    }
                }
                _ => return Err(bad),
            }
        }
        Ok(())
    }

    fn equation_enabled(&self, index: u8) -> bool {
        self.equations
            .get(usize::from(index))
            .is_some_and(|e| e[0] != EQU_DISABLED)
    }

    fn successors(equation: &Equation) -> [u8; 3] {
        match equation[0] {
            EQU_MINMAX => [equation[2], equation[0x0b], equation[0x0c]],
            EQU_COMPARE => [equation[2], equation[0x0f], equation[0x10]],
            _ => [equation[2], SKIP, SKIP],
        }
    }

    fn check_equations(&self) -> Result<()> {
        for (index, equation) in self.equations.iter().enumerate() {
            let bad = Error::Record(Table::Vfe, index as u8);
            let reference = Error::Reference(Table::Vfe, index as u8);
            match equation[0] {
                // Disabled equations are blank: no variable, no successor.
                EQU_DISABLED => {
                    if !crate::le::idx::eq(&equation[1..3], &[SKIP, SKIP])
                        || equation[3..].iter().any(|&b| b != 0)
                    {
                        return Err(bad);
                    }
                    continue;
                }
                EQU_QUADRATIC | EQU_COMPARE | EQU_QUADRATIC_FXP => {
                    let variable = self.variables.get(usize::from(equation[1]));
                    if variable.is_none_or(|v| v[0] == VAR_DISABLED) {
                        return Err(reference);
                    }
                }
                EQU_MINMAX => {}
                _ => return Err(bad),
            }
            // Output type (param3 bits 3:0) unitless..volt delta.
            if equation[0x17] > 4 {
                return Err(bad);
            }
            let [next, first, second] = Self::successors(equation);
            if (next != SKIP && !self.equation_enabled(next))
                || (equation[0] == EQU_MINMAX || equation[0] == EQU_COMPARE)
                    && !(self.equation_enabled(first) && self.equation_enabled(second))
            {
                return Err(reference);
            }
        }
        // No cycles: resolve equations whose successors are resolved.
        let mut resolved = [false; MAX_EQUATIONS];
        loop {
            let mut progress = false;
            let mut pending = false;
            for (index, equation) in self.equations.iter().enumerate() {
                if equation[0] == EQU_DISABLED || resolved[index] {
                    continue;
                }
                let ready = Self::successors(equation)
                    .iter()
                    .all(|&n| n == SKIP || resolved[usize::from(n)]);
                if ready {
                    resolved[index] = true;
                    progress = true;
                } else {
                    pending = true;
                }
            }
            if !pending {
                return Ok(());
            }
            if !progress {
                return Err(Error::Reference(Table::Vfe, u8::MAX));
            }
        }
    }

    /// Check that every equation index another table names is enabled.
    pub fn check_references(&self, table: Table, indices: impl Iterator<Item = u8>) -> Result<()> {
        for index in indices {
            if !self.equation_enabled(index) {
                return Err(Error::Reference(table, index));
            }
        }
        Ok(())
    }

    /// A raw VFE 3.x variable record (nvgpu `vbios_vfe_3x_var_entry_struct`).
    pub fn variable(&self, index: u8) -> Option<&'a Variable> {
        self.variables.get(usize::from(index))
    }

    /// A raw VFE 3.x equation record (nvgpu `vbios_vfe_3x_equ_entry_struct`).
    pub fn equation(&self, index: u8) -> Option<&'a Equation> {
        self.equations.get(usize::from(index))
    }

    /// A VFIELD entry by strap id: (register table index, start bit, stop
    /// bit) as nvgpu `VFIELD_BIT_REG/START/STOP`.
    pub fn field(&self, id: u8) -> Option<(u8, u8, u8)> {
        let field = self.fields.iter().find(|field| field[0] == id)?;
        let desc = u16_at(field, 1);
        Some((
            ((desc >> 10) & 0xf) as u8,
            (desc & 0x1f) as u8,
            ((desc >> 5) & 0x1f) as u8,
        ))
    }

    /// The BAR0 address of a VFIELD register entry (nvgpu `vfield_reg_entry.reg`).
    pub fn field_register(&self, index: u8) -> Option<u32> {
        Some(u32_at(self.field_registers.get(usize::from(index))?, 1))
    }

    pub fn variable_count(&self) -> usize {
        self.variables.len()
    }

    pub fn equation_count(&self) -> usize {
        self.equations.len()
    }

    /// Counts per variable type (index = type).
    pub fn variable_types(&self) -> [u8; 7] {
        let mut out = [0; 7];
        for variable in self.variables {
            out[usize::from(variable[0])] += 1;
        }
        out
    }

    /// Counts per equation type (index = type).
    pub fn equation_types(&self) -> [u8; 6] {
        let mut out = [0; 6];
        for equation in self.equations {
            out[usize::from(equation[0])] += 1;
        }
        out
    }

    pub fn field_count(&self) -> usize {
        self.fields.len()
    }

    pub fn field_register_count(&self) -> usize {
        self.field_registers.len()
    }
}

/// nvgpu thermal device classes.
pub const THERM_DEVICE_INVALID: u8 = 0;
pub const THERM_DEVICE_GPU: u8 = 1;
/// nvgpu thermal channel class.
pub const THERM_CHANNEL_DEVICE: u8 = 1;

/// The thermal device and channel tables.
pub struct Thermal<'a> {
    devices: &'a [[u8; 3]],
    channels: &'a [[u8; 5]],
    /// Channel header bytes 4..9: GPU average, GPU max, board, memory and
    /// power-supply primary channel indices (nvgpu `therm_channel_1x_header`).
    pub channel_header: [u8; 5],
}

impl<'a> Thermal<'a> {
    pub fn from_rom(rom: &Gp100Rom<'a>) -> Result<Self> {
        let data = rom.perf_table(Table::ThermDevices, 0x14)?;
        let (_, body, _) = table_v10(Table::ThermDevices, data, 4, &[3], MAX_THERM_DEVICES as u8)?;
        let devices = body.as_chunks::<3>().0;
        for (index, device) in devices.iter().enumerate() {
            if !matches!(device[0], THERM_DEVICE_INVALID | THERM_DEVICE_GPU) {
                return Err(Error::Record(Table::ThermDevices, index as u8));
            }
        }
        if !devices.iter().any(|d| d[0] == THERM_DEVICE_GPU) {
            return Err(Error::Header(Table::ThermDevices));
        }
        let data = rom.perf_table(Table::ThermChannels, 0x48)?;
        let (header, body, _) = table_v10(
            Table::ThermChannels,
            data,
            9,
            &[5],
            MAX_THERM_CHANNELS as u8,
        )?;
        let channels = body.as_chunks::<5>().0;
        for (index, channel) in channels.iter().enumerate() {
            let enabled_device = devices
                .get(usize::from(channel[1]))
                .is_some_and(|d| d[0] != THERM_DEVICE_INVALID);
            match channel[0] {
                0 => {}
                THERM_CHANNEL_DEVICE if enabled_device => {}
                THERM_CHANNEL_DEVICE => {
                    return Err(Error::Reference(Table::ThermChannels, index as u8))
                }
                _ => return Err(Error::Record(Table::ThermChannels, index as u8)),
            }
        }
        let thermal = Self {
            devices,
            channels,
            channel_header: header[4..9].try_into().unwrap_or([0; 5]),
        };
        if thermal
            .channel_header
            .iter()
            .any(|&index| index != SKIP && !thermal.is_channel(index))
        {
            return Err(Error::Header(Table::ThermChannels));
        }
        Ok(thermal)
    }

    pub fn is_channel(&self, index: u8) -> bool {
        self.channels
            .get(usize::from(index))
            .is_some_and(|c| c[0] == THERM_CHANNEL_DEVICE)
    }

    pub fn gpu_devices(&self) -> usize {
        self.devices
            .iter()
            .filter(|d| d[0] == THERM_DEVICE_GPU)
            .count()
    }

    pub fn device_rows(&self) -> usize {
        self.devices.len()
    }

    pub fn enabled_channels(&self) -> usize {
        self.channels.iter().filter(|c| c[0] != 0).count()
    }

    pub fn channel_rows(&self) -> usize {
        self.channels.len()
    }
}

#[cfg(test)]
pub(super) mod tests {
    extern crate std;
    use super::super::gp100_vbios_tables::fixture::{table, Image};
    use super::*;
    use std::vec::Vec;

    fn pstate(level: u8, mhz: u16) -> [u8; PSTATE_BYTES] {
        let mut r = [0u8; PSTATE_BYTES];
        r[0] = level;
        r[2] = 1;
        if level != SKIP {
            for domain in 0..PSTATE_CLOCKS {
                let at = 3 + domain * 6;
                r[at..at + 2].copy_from_slice(&mhz.to_le_bytes());
                let limits = u32::from(mhz / 2) | u32::from(mhz) << 14;
                r[at + 2..at + 6].copy_from_slice(&limits.to_le_bytes());
            }
        }
        r
    }

    fn variable(kind: u8, p: [u8; 4]) -> [u8; VARIABLE_BYTES] {
        let mut r = [0u8; VARIABLE_BYTES];
        r[0] = kind;
        r[9..13].copy_from_slice(&p);
        r
    }

    fn equation(
        kind: u8,
        var: u8,
        next: u8,
        branches: [u8; 2],
        output: u8,
    ) -> [u8; EQUATION_BYTES] {
        let mut r = [0u8; EQUATION_BYTES];
        r[..3].copy_from_slice(&[kind, var, next]);
        match kind {
            EQU_MINMAX => r[0x0b..0x0d].copy_from_slice(&branches),
            EQU_COMPARE => r[0x0f..0x11].copy_from_slice(&branches),
            _ => {}
        }
        r[0x17] = output;
        r
    }

    /// P100-shaped P v2 and V v1 tables. `base_header` is 0x10 or 0x12.
    pub fn install(image: &mut Image, base_header: u8) {
        let rows = [pstate(SKIP, 0), pstate(SKIP, 0), pstate(15, 1328)];
        let refs: Vec<&[u8]> = rows.iter().map(|r| &r[..]).collect();
        let at = image.put(&table(&[0x50, 10, 3, 3, 6, 10, 0, 15, 0, 1], &refs));
        image.perf_pointer(0x00, at);

        let mut header = std::vec![0x20, base_header, 1, 3, 4, 10, 0, 2, 1];
        header.resize(usize::from(base_header), SKIP);
        let mut row = [0u8; BASE_CLOCK_BYTES];
        row[0] = 15;
        row[3] = 0x4b;
        let mut skip = [0u8; BASE_CLOCK_BYTES];
        skip[0] = SKIP;
        let at = image.put(&table(&header, &[&row, &row, &skip]));
        image.perf_pointer(0x38, at);

        let devices: [&[u8]; 2] = [&[1, 0, 0], &[0, 0x0b, 0]];
        let at = image.put(&table(&[0x10, 4, 3, 2], &devices));
        image.perf_pointer(0x14, at);
        let channels: [&[u8]; 3] = [&[1, 0, 0, 0, 0xc1], &[1, 0, 1, 1, 1], &[0; 5]];
        let at = image.put(&table(&[0x10, 9, 5, 3, 0, 1, 0xff, 0xff, 0], &channels));
        image.perf_pointer(0x48, at);

        let variables = [
            variable(VAR_SENSED_FUSE, [7, 8, 1, 0]),
            variable(VAR_SENSED_TEMP, [0, 0x40, 0x40, 0]),
            variable(VAR_VOLTAGE, [0; 4]),
            variable(VAR_PRODUCT, [0, 2, 0, 0]),
        ];
        let equations = [
            equation(EQU_QUADRATIC, 3, SKIP, [0; 2], 1),
            equation(EQU_QUADRATIC_FXP, 0, SKIP, [0; 2], 2),
            equation(EQU_MINMAX, 0, SKIP, [0, 1], 2),
            equation(EQU_COMPARE, 1, 0, [1, 2], 2),
            equation(EQU_DISABLED, SKIP, SKIP, [0; 2], 0),
        ];
        let mut vfe = std::vec![0x30, 7, 0x19, 4, 0x18, 5, 200];
        for v in &variables {
            vfe.extend_from_slice(v);
        }
        for e in &equations {
            vfe.extend_from_slice(e);
        }
        let at = image.put(&vfe);
        image.perf_pointer(0x20, at);

        let fields: [&[u8]; 2] = [&[7, 0x60, 0x01], &[8, 0x40, 0x04]];
        let at = image.put(&table(&[0x10, 3, 2], &fields));
        image.virtual_pointer(0, at);
        let mut register = [0u8; 13];
        register[0] = 0x34;
        register[1..5].copy_from_slice(&0x0002_1650u32.to_le_bytes());
        let mut register2 = register;
        register2[1] = 0x54;
        let at = image.put(&table(&[0x10, 13, 2], &[&register, &register2]));
        image.virtual_pointer(2, at);
    }

    struct Parsed {
        pstates: u8,
        base_rows: usize,
        variables: usize,
        equations: [u8; 6],
    }

    fn parse(image: &Image) -> Result<Parsed> {
        let rom = Gp100Rom::new(&image.rom)?;
        let pstates = Pstates::from_rom(&rom)?;
        let base = BaseClocks::from_rom(&rom, &pstates)?;
        let thermal = Thermal::from_rom(&rom)?;
        let vfe = Vfe::from_rom(&rom, &thermal)?;
        vfe.check_references(Table::ClockPrograms, [0, 3].into_iter())?;
        Ok(Parsed {
            pstates: pstates.enabled().count() as u8,
            base_rows: base.enabled_rows(),
            variables: vfe.variable_count(),
            equations: vfe.equation_types(),
        })
    }

    #[test]
    fn gp100_perf_tables_fixture_both_base_clock_headers() {
        for header in [0x10u8, 0x12] {
            let mut image = Image::new();
            install(&mut image, header);
            let parsed = parse(&image).unwrap();
            assert_eq!(
                (parsed.pstates, parsed.base_rows, parsed.variables),
                (1, 2, 4)
            );
            assert_eq!(parsed.equations, [1, 1, 1, 1, 1, 0]);
            let rom = Gp100Rom::new(&image.rom).unwrap();
            let pstates = Pstates::from_rom(&rom).unwrap();
            let p0 = pstates.by_level(15).unwrap();
            assert_eq!(
                p0.clocks[9],
                ClockBounds {
                    nominal_mhz: 1328,
                    min_mhz: 664,
                    max_mhz: 1328
                }
            );
            let base = BaseClocks::from_rom(&rom, &pstates).unwrap();
            assert_eq!(base.index_bytes().len(), usize::from(header) - 6);
            let thermal = Thermal::from_rom(&rom).unwrap();
            assert_eq!((thermal.gpu_devices(), thermal.enabled_channels()), (1, 2));
        }
    }

    #[test]
    fn gp100_perf_tables_truncated_base_clock_header_does_not_panic() {
        let mut image = Image::new();
        install(&mut image, 0x10);
        let at = image.rom.len() - 6;
        image.rom[at..].copy_from_slice(&[0x20, 0x10, 1, 1, 4, 10]);
        image.perf_pointer(0x38, at);
        let rom = Gp100Rom::new(&image.rom).unwrap();
        let pstates = Pstates::from_rom(&rom).unwrap();
        assert_eq!(
            BaseClocks::from_rom(&rom, &pstates).err(),
            Some(Error::Truncated(Table::BaseClocks))
        );
    }

    fn pointer(image: &Image, at: usize) -> usize {
        let p = super::super::gp100_vbios_tables::fixture::PERF + at;
        u32::from_le_bytes(image.rom[p..p + 4].try_into().unwrap()) as usize
    }

    /// Offset of the equations in the fixture's VFE table (four variables).
    const EQUATIONS: usize = 7 + 4 * VARIABLE_BYTES;
    const FUSE_REGISTERS: usize = usize::MAX;

    #[test]
    fn gp100_perf_tables_reject_other_shapes() {
        // (BIT P pointer or FUSE_REGISTERS, offset in that table, new byte, error)
        let cases: [(usize, usize, u8, Error); 12] = [
            // GP107's nine P-state clock entries.
            (0, 5, 9, Error::Header(Table::Pstates)),
            // Initial P-state not enabled.
            (0, 7, 8, Error::Header(Table::Pstates)),
            // Minimum above nominal.
            (
                0,
                10 + 2 * PSTATE_BYTES + 4,
                0,
                Error::Record(Table::Pstates, 2),
            ),
            // Base-clock header 0x14.
            (0x38, 1, 0x14, Error::Header(Table::BaseClocks)),
            // Base-clock row for a missing P-state level.
            (0x38, 0x10, 7, Error::Reference(Table::BaseClocks, 0)),
            // VFE variable type 1 (frequency), absent on P100.
            (
                0x20,
                7 + 2 * VARIABLE_BYTES,
                1,
                Error::Record(Table::Vfe, 2),
            ),
            // A product of a later variable.
            (
                0x20,
                7 + 3 * VARIABLE_BYTES + 10,
                3,
                Error::Reference(Table::Vfe, 3),
            ),
            // An equation chain into a disabled equation.
            (0x20, EQUATIONS + 2, 4, Error::Reference(Table::Vfe, 0)),
            // A cycle: 0 -> 3 -> 0.
            (
                0x20,
                EQUATIONS + 2,
                3,
                Error::Reference(Table::Vfe, u8::MAX),
            ),
            // A disabled variable.
            (
                0x20,
                7 + 2 * VARIABLE_BYTES,
                0,
                Error::Record(Table::Vfe, 2),
            ),
            // A disabled equation with a successor.
            (
                0x20,
                EQUATIONS + 4 * EQUATION_BYTES + 2,
                0,
                Error::Record(Table::Vfe, 4),
            ),
            // Fuse register descriptor with an index register.
            (
                FUSE_REGISTERS,
                3,
                0x54,
                Error::Record(Table::VfieldRegisters, 0),
            ),
        ];
        for (table, offset, value, error) in cases {
            let mut image = Image::new();
            install(&mut image, 0x10);
            let base = if table == FUSE_REGISTERS {
                let at = super::super::gp100_vbios_tables::fixture::VIRT + 2;
                usize::from(u16::from_le_bytes([image.rom[at], image.rom[at + 1]]))
            } else {
                pointer(&image, table)
            };
            image.rom[base + offset] = value;
            assert_eq!(parse(&image).err(), Some(error));
        }
    }
}
