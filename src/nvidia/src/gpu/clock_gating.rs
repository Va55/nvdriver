//! GV100 and GP104 clock-gating table loads. The Graphics PreInitLocked body
//! _nv033667rm calls _nv033505rm, which writes two families of per-engine
//! register tables kept in the original object's data:
//!
//! - (register, value) pairs found through GPU+740 (GV100 `_nv030423rm`, GP104
//!   `_nv030421rm`), written by `_nv030976rm` and zeroed by `_nv030310rm`,
//!   governed by feature 7;
//! - (register, first, second) triples found through GPU+748 (GV100
//!   `_nv030728rm`, GP104 `_nv030726rm`), written by the function at GPU+5c8
//!   (`_nv030977rm`), governed by feature 0x13. Their registers are the dwords
//!   after those of the first family.
//!
//! The binary carries no names. The first family is called BLCG and the second
//! SLCG here after the usual names of such register pairs; that naming is an
//! inference.
//!
//! Also implemented: the Graphics functions at +d10 (`_nv033245rm`), +1478
//! (`_nv033738rm`) and +1480 (`_nv033764rm`), and the GPU-object functions at
//! +750 (GV100 `_nv030519rm`, GP104 `_nv030518rm`), +758 (GV100 `_nv030891rm`,
//! GP104 `_nv030890rm`), +760 (GV100 `_nv030902rm`, GP104 `_nv030901rm`) and
//! +768 (`_nv030894rm`).
//!
//! GM200's HAL 0x1a table data is retained only in the `#[cfg(test)]`
//! `clock_gating_gm200_tables` module and checked against the stock-loader
//! vectors. It is intentionally not connected to these production loaders;
//! a later change must wire a chip-gated selector through every load and
//! teardown path before GM200 table execution is enabled.
use super::clock_gating_gp104_tables;
use super::clock_gating_tables::{Table, BLCG, ENGINE_DESCRIPTORS, SLCG};
use crate::gpu::registers::RegisterIo;
use nv_rs_abi::NvStatus;

pub const PMC_ENABLE: u32 = 0x200;
/// PMC enable bit _nv033245rm tests before any table is written.
pub const PMC_ENABLE_GRAPHICS: u32 = 0x1000;
/// Feature numbers passed to _nv031034rm and _nv031133rm.
pub const FEATURE_BLCG: u32 = 7;
pub const FEATURE_SLCG: u32 = 0x13;
/// Tables _nv030894rm reports as Graphics tables. They are written through
/// the Graphics register object and use `GRAPHICS_DESCRIPTOR`.
pub const GRAPHICS_TABLES: [u32; 4] = [0x40_0000, 0x40_0001, 0x40_0002, 0x40_0003];
pub const GRAPHICS_DESCRIPTOR: u32 = 0xd334_df00;
/// _nv030519rm's result for a table it does not list.
pub const UNLISTED_DESCRIPTOR: u32 = 0xb33b_1500;
/// The table _nv033505rm loads between the two Graphics passes.
pub const TABLE_13B000: u32 = 0x13_b000;
/// The table _nv030891rm (GPU+758) singles out.
pub const TABLE_9A0000: u32 = 0x9a_0000;
/// The table _nv030902rm (GPU+760) singles out.
pub const TABLE_240000: u32 = 0x24_0000;

/// The object at +11d8 of the GPU+22c8 object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Child11d8 {
    /// Set: _nv030976rm writes nothing.
    pub byte_183: bool,
    /// Set: _nv030977rm writes nothing.
    pub byte_184: bool,
    pub byte_189: bool,
    pub byte_18b: bool,
}

/// The object at GPU+22c8.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Object22c8 {
    /// Whether the pointer at +11c0 is set.
    pub ptr_11c0: bool,
    pub byte_269: bool,
    pub byte_280: bool,
    pub child_11d8: Option<Child11d8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inputs {
    pub gpu_22c8: Option<Object22c8>,
    pub gpu_6d41: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GraphicsInputs {
    pub gr_160c: bool,
    pub gr_1596: bool,
}

pub trait Services: RegisterIo {
    /// _nv031034rm(gpu, feature, descriptor). Only the value 1 is tested.
    fn feature_state(&mut self, feature: u32, descriptor: u32) -> Result<u32, NvStatus>;
    /// _nv031133rm(gpu, feature, descriptor, flag).
    fn record_feature(&mut self, feature: u32, descriptor: u32, flag: bool)
        -> Result<(), NvStatus>;
    /// _nv000333rm(gpu): the Graphics object whose +17a8 register object
    /// `graphics_write32` uses. Called once per table before its writes.
    fn graphics_select(&mut self) -> Result<(), NvStatus>;
    /// The function at +40 of the vtable of that +17a8 object.
    fn graphics_write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus>;
    /// _nv042890rm(gpu, pointer at +11c0 of the GPU+22c8 object, 0).
    fn nv042890(&mut self) -> Result<bool, NvStatus>;
    /// _nv042924rm(gpu, the same pointer, 0, 0).
    fn nv042924(&mut self) -> Result<(), NvStatus>;
    /// _nv042925rm(gpu, the same pointer, 0, 0).
    fn nv042925(&mut self) -> Result<(), NvStatus>;
    /// The function at +118 of the +11d8 object, called instead of the writes.
    fn child_slot_118(&mut self, flag: bool) -> Result<(), NvStatus>;
    /// The function at +178 of the +11d8 object; true makes the value zero.
    fn child_slot_178(&mut self, offset: u32) -> Result<bool, NvStatus>;
    /// The Graphics function at +c78 (GV100 _nv032989rm).
    fn graphics_slot_c78(&mut self) -> Result<u32, NvStatus>;
    /// The Graphics function at +1038 (GV100 _nv031785rm). Its result is
    /// discarded.
    fn graphics_slot_1038(&mut self) -> Result<(), NvStatus>;
}

/// Chip HAL clock-gating table set selected by `_nv005982rm`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChipTable {
    /// GV100 (`chip HAL 0x23`): `_nv030423rm`/`_nv030728rm`/`_nv030519rm`/`_nv030891rm`/`_nv030902rm`.
    Gv100,
    /// GP104 (`chip HAL 0x1f`): `_nv030421rm`/`_nv030726rm`/`_nv030518rm`/`_nv030890rm`/`_nv030901rm`.
    Gp104,
}

impl ChipTable {
    const fn blcg_tables(self) -> &'static [Table<(u32, u32)>] {
        match self {
            Self::Gv100 => BLCG,
            Self::Gp104 => clock_gating_gp104_tables::BLCG,
        }
    }

    const fn slcg_tables(self) -> &'static [Table<(u32, u32, u32)>] {
        match self {
            Self::Gv100 => SLCG,
            Self::Gp104 => clock_gating_gp104_tables::SLCG,
        }
    }

    const fn engine_descriptors(self) -> &'static [(u32, u32)] {
        match self {
            Self::Gv100 => ENGINE_DESCRIPTORS,
            Self::Gp104 => clock_gating_gp104_tables::ENGINE_DESCRIPTORS,
        }
    }

    /// `GPU+0x758`: `_nv030891rm` (`table == 0x9a0000`) on GV100, `_nv030890rm` (`false`) on GP104.
    const fn matches_slot_758(self, table: u32) -> bool {
        match self {
            Self::Gv100 => table == TABLE_9A0000,
            Self::Gp104 => false,
        }
    }

    /// `GPU+0x760`: `_nv030902rm` (`table == 0x240000`) on GV100, `_nv030901rm` (`false`) on GP104.
    const fn matches_slot_760(self, table: u32) -> bool {
        match self {
            Self::Gv100 => table == TABLE_240000,
            Self::Gp104 => false,
        }
    }
}

/// `GPU+0x740` with `_nv030556rm` for `chip`: the first listed BLCG table, or none.
pub fn blcg_table_for(chip: ChipTable, table: u32) -> &'static [(u32, u32)] {
    chip.blcg_tables()
        .iter()
        .find(|entry| entry.0 == table)
        .map_or(&[], |entry| entry.1)
}

/// _nv030423rm with _nv030556rm: the first listed table, or none.
pub fn blcg_table(table: u32) -> &'static [(u32, u32)] {
    blcg_table_for(ChipTable::Gv100, table)
}

/// `GPU+0x748` with `_nv030732rm` for `chip`: the first listed SLCG table, or none.
pub fn slcg_table_for(chip: ChipTable, table: u32) -> &'static [(u32, u32, u32)] {
    chip.slcg_tables()
        .iter()
        .find(|entry| entry.0 == table)
        .map_or(&[], |entry| entry.1)
}

/// _nv030728rm with _nv030732rm: the first listed table, or none.
pub fn slcg_table(table: u32) -> &'static [(u32, u32, u32)] {
    slcg_table_for(ChipTable::Gv100, table)
}

/// _nv030894rm.
pub const fn is_graphics_table(table: u32) -> bool {
    table.wrapping_sub(GRAPHICS_TABLES[0]) <= 3
}

/// `GPU+0x750` for `chip` (`_nv030519rm` on GV100, `_nv030518rm` on GP104).
pub fn engine_descriptor_for(chip: ChipTable, table: u32) -> u32 {
    chip.engine_descriptors()
        .iter()
        .find(|entry| entry.0 == table)
        .map_or(UNLISTED_DESCRIPTOR, |entry| entry.1)
}

/// _nv030519rm.
pub fn engine_descriptor(table: u32) -> u32 {
    engine_descriptor_for(ChipTable::Gv100, table)
}

/// Chip-gated `_nv030976rm(gpu, table)` for `chip`.
///
/// For table 0x400002 the original reads byte 280 of the GPU+22c8 object and,
/// with that byte set, calls through the +11d8 object without testing either
/// pointer. It faults when one is missing; this returns `INVALID_ARGUMENT` at
/// that point instead.
pub fn load_blcg_for<S: Services>(
    services: &mut S,
    chip: ChipTable,
    inputs: Inputs,
    table: u32,
) -> Result<(), NvStatus> {
    let child = inputs.gpu_22c8.and_then(|object| object.child_11d8);
    if child.is_some_and(|child| child.byte_183) {
        return Ok(());
    }
    let entries = blcg_table_for(chip, table);
    if entries.is_empty() {
        return Ok(());
    }
    if !is_graphics_table(table) {
        let descriptor = engine_descriptor_for(chip, table);
        let enabled = services.feature_state(FEATURE_BLCG, descriptor)? != 1;
        services.record_feature(FEATURE_BLCG, descriptor, enabled)?;
        for &(offset, value) in entries {
            services.write32(offset, if enabled { value } else { 0 })?;
        }
        return Ok(());
    }
    let state = services.feature_state(FEATURE_BLCG, GRAPHICS_DESCRIPTOR)?;
    let enabled = !inputs.gpu_6d41 && state != 1;
    services.record_feature(FEATURE_BLCG, GRAPHICS_DESCRIPTOR, enabled)?;
    services.graphics_select()?;
    for &(offset, value) in entries {
        let mut write = enabled;
        if table == GRAPHICS_TABLES[2] {
            let object = inputs.gpu_22c8.ok_or(NvStatus::INVALID_ARGUMENT)?;
            if object.byte_280 {
                child.ok_or(NvStatus::INVALID_ARGUMENT)?;
                write = !services.child_slot_178(offset)? && enabled;
            }
        }
        services.graphics_write32(offset, if write { value } else { 0 })?;
    }
    Ok(())
}

/// _nv030976rm(gpu, table) on GV100.
pub fn load_blcg<S: Services>(
    services: &mut S,
    inputs: Inputs,
    table: u32,
) -> Result<(), NvStatus> {
    load_blcg_for(services, ChipTable::Gv100, inputs, table)
}

/// Chip-gated `_nv030310rm(gpu, table)`: writes zero to every register of `table`.
pub fn clear_blcg_for<S: Services>(
    services: &mut S,
    chip: ChipTable,
    table: u32,
) -> Result<(), NvStatus> {
    let entries = blcg_table_for(chip, table);
    if entries.is_empty() {
        return Ok(());
    }
    if is_graphics_table(table) {
        services.graphics_select()?;
        for &(offset, _) in entries {
            services.graphics_write32(offset, 0)?;
        }
    } else {
        for &(offset, _) in entries {
            services.write32(offset, 0)?;
        }
    }
    Ok(())
}

/// _nv030310rm(gpu, table): writes zero to every register of the table on GV100.
pub fn clear_blcg<S: Services>(services: &mut S, table: u32) -> Result<(), NvStatus> {
    clear_blcg_for(services, ChipTable::Gv100, table)
}

/// Chip-gated `GPU+0x5c8`, `_nv030977rm(gpu, table)` for `chip`.
pub fn load_slcg_for<S: Services>(
    services: &mut S,
    chip: ChipTable,
    inputs: Inputs,
    table: u32,
) -> Result<(), NvStatus> {
    let child = inputs.gpu_22c8.and_then(|object| object.child_11d8);
    if child.is_some_and(|child| child.byte_184) {
        return Ok(());
    }
    let entries = slcg_table_for(chip, table);
    if entries.is_empty() {
        return Ok(());
    }
    let graphics = is_graphics_table(table);
    let descriptor = if graphics {
        GRAPHICS_DESCRIPTOR
    } else {
        engine_descriptor_for(chip, table)
    };
    let mut first = false;
    if services.feature_state(FEATURE_SLCG, descriptor)? != 1 {
        services.record_feature(FEATURE_SLCG, descriptor, true)?;
        first = true;
    }
    let gated = inputs
        .gpu_22c8
        .is_some_and(|object| object.ptr_11c0 && object.byte_269);
    if child.is_some_and(|child| child.byte_189) && chip.matches_slot_758(table) {
        first = false;
    }
    let bracketed = chip.matches_slot_760(table);
    if gated && services.nv042890()? && bracketed {
        services.nv042924()?;
    }
    if child.is_some_and(|child| child.byte_18b) && bracketed {
        services.child_slot_118(first)?;
    } else if graphics {
        services.graphics_select()?;
        for &(offset, value, other) in entries {
            services.graphics_write32(offset, if first { value } else { other })?;
        }
    } else {
        for &(offset, value, other) in entries {
            services.write32(offset, if first { value } else { other })?;
        }
    }
    if gated && services.nv042890()? && bracketed {
        services.nv042925()?;
    }
    Ok(())
}

/// The function at GPU+5c8, _nv030977rm(gpu, table) on GV100.
pub fn load_slcg<S: Services>(
    services: &mut S,
    inputs: Inputs,
    table: u32,
) -> Result<(), NvStatus> {
    load_slcg_for(services, ChipTable::Gv100, inputs, table)
}

/// Chip-gated Graphics function at `+0x1478`, `_nv033738rm(gpu, graphics, load)`.
pub fn graphics_blcg_for<S: Services>(
    services: &mut S,
    chip: ChipTable,
    inputs: Inputs,
    graphics: GraphicsInputs,
    load: bool,
) -> Result<NvStatus, NvStatus> {
    let table = |services: &mut S, table| {
        if load {
            load_blcg_for(services, chip, inputs, table)
        } else {
            clear_blcg_for(services, chip, table)
        }
    };
    table(services, GRAPHICS_TABLES[0])?;
    if graphics.gr_160c {
        table(services, GRAPHICS_TABLES[1])?;
    }
    if services.graphics_slot_c78()? != 0 {
        table(services, GRAPHICS_TABLES[2])?;
        if graphics.gr_160c {
            table(services, GRAPHICS_TABLES[3])?;
        }
    }
    Ok(NvStatus::OK)
}

/// The Graphics function at +1478, _nv033738rm(gpu, graphics, load): the four
/// Graphics tables are loaded, or zeroed when `load` is false. Returns the
/// executed original status, which is always success.
pub fn graphics_blcg<S: Services>(
    services: &mut S,
    inputs: Inputs,
    graphics: GraphicsInputs,
    load: bool,
) -> Result<NvStatus, NvStatus> {
    graphics_blcg_for(services, ChipTable::Gv100, inputs, graphics, load)
}

/// Chip-gated Graphics function at `+0x1480`, `_nv033764rm(gpu, graphics)`.
pub fn graphics_slcg_for<S: Services>(
    services: &mut S,
    chip: ChipTable,
    inputs: Inputs,
    graphics: GraphicsInputs,
) -> Result<(), NvStatus> {
    load_slcg_for(services, chip, inputs, GRAPHICS_TABLES[0])?;
    if graphics.gr_160c {
        load_slcg_for(services, chip, inputs, GRAPHICS_TABLES[1])?;
    }
    if services.graphics_slot_c78()? != 0 {
        load_slcg_for(services, chip, inputs, GRAPHICS_TABLES[2])?;
        if graphics.gr_160c {
            load_slcg_for(services, chip, inputs, GRAPHICS_TABLES[3])?;
        }
    }
    Ok(())
}

/// The Graphics function at +1480, _nv033764rm(gpu, graphics).
pub fn graphics_slcg<S: Services>(
    services: &mut S,
    inputs: Inputs,
    graphics: GraphicsInputs,
) -> Result<(), NvStatus> {
    graphics_slcg_for(services, ChipTable::Gv100, inputs, graphics)
}

/// Chip-gated `_nv033505rm(gpu, graphics)`.
pub fn graphics_clock_gating_for<S: Services>(
    services: &mut S,
    chip: ChipTable,
    inputs: Inputs,
    graphics: GraphicsInputs,
) -> Result<NvStatus, NvStatus> {
    // _nv033245rm, the Graphics function at +d10.
    if services.read32(PMC_ENABLE)? & PMC_ENABLE_GRAPHICS == 0 {
        return Ok(NvStatus::OK);
    }
    graphics_blcg_for(services, chip, inputs, graphics, true)?;
    load_blcg_for(services, chip, inputs, TABLE_13B000)?;
    if graphics.gr_1596 {
        services.graphics_slot_1038()?;
    }
    graphics_slcg_for(services, chip, inputs, graphics)?;
    Ok(NvStatus::OK)
}

/// _nv033505rm(gpu, graphics). Returns the executed original status, which is
/// always success. A provider failure is the outer error.
pub fn graphics_clock_gating<S: Services>(
    services: &mut S,
    inputs: Inputs,
    graphics: GraphicsInputs,
) -> Result<NvStatus, NvStatus> {
    graphics_clock_gating_for(services, ChipTable::Gv100, inputs, graphics)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::{format, string::String, vec::Vec};

    #[derive(Default)]
    struct Model {
        reads: Vec<u32>,
        trace: Vec<String>,
        feature_7: u32,
        feature_13: u32,
        gate: [bool; 2],
        gate_calls: usize,
        skip: u32,
        c78: u32,
        fail_graphics: bool,
    }
    impl RegisterIo for Model {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            let value = self.reads.remove(0);
            self.trace.push(format!("r:{offset:x}:{value:x}"));
            Ok(value)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.trace.push(format!("w:{offset:x}:{value:x}"));
            Ok(())
        }
    }
    impl Services for Model {
        fn feature_state(&mut self, feature: u32, descriptor: u32) -> Result<u32, NvStatus> {
            let value = match feature {
                FEATURE_BLCG => self.feature_7,
                FEATURE_SLCG => self.feature_13,
                _ => panic!("feature {feature:x}"),
            };
            self.trace
                .push(format!("q:{feature:x}:{descriptor:x}:{value:x}"));
            Ok(value)
        }
        fn record_feature(
            &mut self,
            feature: u32,
            descriptor: u32,
            flag: bool,
        ) -> Result<(), NvStatus> {
            self.trace.push(format!(
                "s:{feature:x}:{descriptor:x}:{:x}",
                u32::from(flag)
            ));
            Ok(())
        }
        fn graphics_select(&mut self) -> Result<(), NvStatus> {
            if self.fail_graphics {
                return Err(NvStatus::NOT_SUPPORTED);
            }
            self.trace.push("k".into());
            Ok(())
        }
        fn graphics_write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.trace.push(format!("g:{offset:x}:{value:x}"));
            Ok(())
        }
        fn nv042890(&mut self) -> Result<bool, NvStatus> {
            // The two fixture values alternate from call to call.
            let value = self.gate[self.gate_calls % 2];
            self.gate_calls += 1;
            self.trace.push(format!("p:{:x}", u32::from(value)));
            Ok(value)
        }
        fn nv042924(&mut self) -> Result<(), NvStatus> {
            self.trace.push("p+".into());
            Ok(())
        }
        fn nv042925(&mut self) -> Result<(), NvStatus> {
            self.trace.push("p-".into());
            Ok(())
        }
        fn child_slot_118(&mut self, flag: bool) -> Result<(), NvStatus> {
            self.trace.push(format!("f118:{:x}", u32::from(flag)));
            Ok(())
        }
        fn child_slot_178(&mut self, offset: u32) -> Result<bool, NvStatus> {
            let value = [0, 1, offset >> 4 & 1][self.skip as usize];
            self.trace.push(format!("f178:{offset:x}:{value:x}"));
            Ok(value != 0)
        }
        fn graphics_slot_c78(&mut self) -> Result<u32, NvStatus> {
            self.trace.push(format!("c78:{:x}", self.c78));
            Ok(self.c78)
        }
        fn graphics_slot_1038(&mut self) -> Result<(), NvStatus> {
            self.trace.push("x1038".into());
            Ok(())
        }
    }

    const PLAIN_OBJECT: Object22c8 = Object22c8 {
        ptr_11c0: false,
        byte_269: false,
        byte_280: false,
        child_11d8: None,
    };
    const PRESENT: Inputs = Inputs {
        gpu_22c8: Some(PLAIN_OBJECT),
        gpu_6d41: false,
    };
    const BOTH: GraphicsInputs = GraphicsInputs {
        gr_160c: true,
        gr_1596: false,
    };

    /// Lines 37610 to 37712 of the register transcript of the original driver
    /// initializing a physical V100: 54 writes, then 49.
    const PHYSICAL_WRITES: [(u32, u32); 103] = [
        (0x4041f0, 0xc646),
        (0x409890, 0x7f),
        (0x4098b0, 0x7f),
        (0x407000, 0x4000c242),
        (0x405bf0, 0xc444),
        (0x4078c0, 0x4242),
        (0x406000, 0xc444),
        (0x405860, 0xc242),
        (0x40590c, 0xc444),
        (0x408040, 0x404),
        (0x408810, 0xc242),
        (0x408a80, 0xc242),
        (0x4089a8, 0xc242),
        (0x41a890, 0x427f),
        (0x41a8b0, 0x7f),
        (0x418c70, 0xc444),
        (0x418cf0, 0xc444),
        (0x419020, 0xc242),
        (0x419038, 0x42),
        (0x418898, 0x4242),
        (0x419c70, 0xc444),
        (0x419c80, 0x4048),
        (0x419c88, 0x48),
        (0x419c90, 0xa),
        (0x419c98, 0x42),
        (0x419ca0, 0x43),
        (0x419ca8, 0x3),
        (0x419cb0, 0x2),
        (0x419a40, 0x545),
        (0x419a48, 0x4545),
        (0x419a50, 0x4545),
        (0x419a58, 0x4545),
        (0x419a60, 0x505),
        (0x419a68, 0x505),
        (0x419a78, 0x505),
        (0x419a80, 0x4545),
        (0x418500, 0xc244),
        (0x418608, 0xc242),
        (0x418688, 0xc242),
        (0x418718, 0x42),
        (0x418828, 0x8444),
        (0x418bbc, 0xc242),
        (0x418970, 0xc242),
        (0x418d70, 0xc444),
        (0x418f0c, 0xc444),
        (0x418e0c, 0xc444),
        (0x419868, 0x8243),
        (0x41be28, 0x8242),
        (0x41bfe8, 0xc444),
        (0x41bed0, 0xc444),
        (0x13c820, 0x1004a),
        (0x13dc04, 0x1004a),
        (0x13c920, 0x4a),
        (0x13cbe0, 0x42),
        (0x4041f4, 0x0),
        (0x40917c, 0x20008),
        (0x409894, 0x0),
        (0x407004, 0x0),
        (0x405bf4, 0x0),
        (0x4078c4, 0x0),
        (0x406004, 0x200),
        (0x405864, 0x0),
        (0x405910, 0xfffffff0),
        (0x408044, 0x0),
        (0x408814, 0x0),
        (0x408a84, 0x0),
        (0x4089ac, 0x0),
        (0x408a24, 0x0),
        (0x41a17c, 0x20008),
        (0x41a894, 0x0),
        (0x418c74, 0xffffff80),
        (0x418cf4, 0xfffffff8),
        (0x419024, 0x1fe),
        (0x41889c, 0x0),
        (0x419d24, 0x0),
        (0x419c74, 0x1e),
        (0x419c84, 0x3fffe),
        (0x419c8c, 0xffffff84),
        (0x419c94, 0x240),
        (0x419ca4, 0x3ffe),
        (0x419cac, 0x1fffe),
        (0x419a44, 0x8),
        (0x419a4c, 0x1f8),
        (0x419a54, 0x3c),
        (0x419a5c, 0xc),
        (0x419a64, 0x186),
        (0x419a7c, 0x3c),
        (0x419a84, 0xc),
        (0x418504, 0x0),
        (0x41860c, 0x0),
        (0x41868c, 0x0),
        (0x41871c, 0x0),
        (0x418388, 0x0),
        (0x41882c, 0x0),
        (0x418bc0, 0x0),
        (0x418974, 0x0),
        (0x418d74, 0xffffffe0),
        (0x418f10, 0xffffffe0),
        (0x418e10, 0xfffffffe),
        (0x41986c, 0x104),
        (0x41be2c, 0x4115fc0),
        (0x41bfec, 0xfffffff0),
        (0x41bed4, 0xfffffff8),
    ];

    #[test]
    fn first_open_reproduces_the_physical_register_sequence() {
        // The PMC enable value is the one traced on the V100 (line 37609).
        let mut model = Model {
            reads: [0x1fec_dff1].into(),
            c78: 1,
            ..Model::default()
        };
        assert_eq!(
            graphics_clock_gating(&mut model, PRESENT, BOTH),
            Ok(NvStatus::OK)
        );
        // Writes through the Graphics register object are BAR0 writes in the
        // transcript, so both kinds are compared as writes, in order.
        let accesses: Vec<String> = model
            .trace
            .iter()
            .filter(|entry| entry.starts_with(['r', 'w', 'g']))
            .map(|entry| entry.replacen('g', "w", 1))
            .collect();
        let mut expected = std::vec![String::from("r:200:1fecdff1")];
        expected.extend(
            PHYSICAL_WRITES
                .iter()
                .map(|(offset, value)| format!("w:{offset:x}:{value:x}")),
        );
        assert_eq!(accesses, expected);
        // Only table 0x13b000 goes straight to the register interface.
        let direct = model.trace.iter().filter(|e| e.starts_with('w')).count();
        assert_eq!(direct, 4);
        assert_eq!(model.trace.iter().filter(|e| *e == "k").count(), 8);
    }

    #[test]
    fn graphics_held_in_reset_writes_nothing() {
        let mut model = Model {
            reads: [0x1fec_cff1].into(),
            c78: 1,
            ..Model::default()
        };
        assert_eq!(
            graphics_clock_gating(&mut model, PRESENT, BOTH),
            Ok(NvStatus::OK)
        );
        assert_eq!(model.trace, ["r:200:1feccff1"]);
    }

    #[test]
    fn feature_state_one_selects_zero_and_the_second_column() {
        let mut model = Model {
            feature_7: 1,
            feature_13: 1,
            ..Model::default()
        };
        load_blcg(&mut model, PRESENT, TABLE_13B000).unwrap();
        load_slcg(&mut model, PRESENT, TABLE_13B000).unwrap();
        assert_eq!(
            model.trace,
            [
                "q:7:174e2100:1",
                "s:7:174e2100:0",
                "w:13c820:0",
                "w:13dc04:0",
                "w:13c920:0",
                "w:13cbe0:0",
                "q:13:174e2100:1",
                "w:13c824:7ffffffe",
                "w:13dc08:fffffffe",
                "w:13c924:7ffffffe",
                "w:13cbe4:1ffffffe"
            ]
        );
    }

    #[test]
    fn table_400002_without_the_gpu_22c8_object_is_refused_before_its_writes() {
        let absent = Inputs {
            gpu_22c8: None,
            gpu_6d41: false,
        };
        let mut model = Model::default();
        assert_eq!(
            load_blcg(&mut model, absent, GRAPHICS_TABLES[2]),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(model.trace, ["q:7:d334df00:0", "s:7:d334df00:1", "k"]);
    }

    #[test]
    fn unavailable_graphics_register_object_stops_before_any_write() {
        let mut model = Model {
            reads: [0x1fec_dff1].into(),
            c78: 1,
            fail_graphics: true,
            ..Model::default()
        };
        assert_eq!(
            graphics_clock_gating(&mut model, PRESENT, BOTH),
            Err(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!(
            model.trace,
            ["r:200:1fecdff1", "q:7:d334df00:0", "s:7:d334df00:1"]
        );
    }

    #[test]
    fn gp104_tables_video_engines_and_slot_758_760_semantics() {
        assert_eq!(clock_gating_gp104_tables::BLCG.len(), 18);
        assert_eq!(clock_gating_gp104_tables::SLCG.len(), 21);
        assert_eq!(clock_gating_gp104_tables::ENGINE_DESCRIPTORS.len(), 18);
        let blcg_regs: usize = clock_gating_gp104_tables::BLCG
            .iter()
            .map(|(_, rows)| rows.len())
            .sum();
        let slcg_regs: usize = clock_gating_gp104_tables::SLCG
            .iter()
            .map(|(_, rows)| rows.len())
            .sum();
        assert_eq!((blcg_regs, slcg_regs), (77, 107));

        // Stock GP104 _nv030518rm maps NVDEC0 and NVENC0..2; NVENC2 has no BLCG/SLCG rows on GP104.
        assert_eq!(
            engine_descriptor_for(ChipTable::Gp104, 0x8_4000),
            0x8f99_e100
        );
        assert_eq!(
            engine_descriptor_for(ChipTable::Gp104, 0x1c_8000),
            0xe97b_6c00
        );
        assert_eq!(
            engine_descriptor_for(ChipTable::Gp104, 0x1c_c000),
            0xe97b_6c00
        );
        assert_eq!(
            engine_descriptor_for(ChipTable::Gp104, 0x1d_0000),
            0xe97b_6c00
        );
        assert_eq!(
            engine_descriptor_for(ChipTable::Gp104, 0x24_0000),
            UNLISTED_DESCRIPTOR
        );
        assert!(blcg_table_for(ChipTable::Gp104, 0x1d_0000).is_empty());
        assert!(slcg_table_for(ChipTable::Gp104, 0x1d_0000).is_empty());

        // GP104 NVENC0/NVENC1 BLCG differs from GV100 (0xc042 vs 0xc242); SLCG writes 6 GP104 regs.
        assert_eq!(
            blcg_table_for(ChipTable::Gp104, 0x1c_8000),
            &[(0x1c_8f20, 0xc042)]
        );
        assert_eq!(
            blcg_table_for(ChipTable::Gp104, 0x1c_c000),
            &[(0x1c_cf20, 0xc042)]
        );
        assert_eq!(
            blcg_table_for(ChipTable::Gp104, 0x8_4000),
            &[(0x8_5320, 0x42)]
        );
        let mut model = Model::default();
        load_blcg_for(&mut model, ChipTable::Gp104, PRESENT, 0x1c_8000).unwrap();
        load_slcg_for(&mut model, ChipTable::Gp104, PRESENT, 0x1c_8000).unwrap();
        clear_blcg_for(&mut model, ChipTable::Gp104, 0x1c_8000).unwrap();
        assert_eq!(
            model.trace,
            [
                "q:7:e97b6c00:0",
                "s:7:e97b6c00:1",
                "w:1c8f20:c042",
                "q:13:e97b6c00:0",
                "s:13:e97b6c00:1",
                "w:1c8134:20008",
                "w:1c8874:0",
                "w:1c8f24:0",
                "w:1c9200:ffffffff",
                "w:1c9204:ffffffff",
                "w:1c9208:ffffffff",
                "w:1c8f20:0",
            ]
        );
        let mut enc1 = Model::default();
        load_blcg_for(&mut enc1, ChipTable::Gp104, PRESENT, 0x1c_c000).unwrap();
        load_slcg_for(&mut enc1, ChipTable::Gp104, PRESENT, 0x1c_c000).unwrap();
        clear_blcg_for(&mut enc1, ChipTable::Gp104, 0x1c_c000).unwrap();
        assert_eq!(
            enc1.trace,
            [
                "q:7:e97b6c00:0",
                "s:7:e97b6c00:1",
                "w:1ccf20:c042",
                "q:13:e97b6c00:0",
                "s:13:e97b6c00:1",
                "w:1cc134:20008",
                "w:1cc874:0",
                "w:1ccf24:0",
                "w:1cd200:ffffffff",
                "w:1cd204:ffffffff",
                "w:1cd208:ffffffff",
                "w:1ccf20:0",
            ]
        );

        // Disabled feature state (1) selects zero for BLCG and second column for SLCG.
        let mut disabled = Model {
            feature_7: 1,
            feature_13: 1,
            ..Model::default()
        };
        load_blcg_for(&mut disabled, ChipTable::Gp104, PRESENT, 0x8_4000).unwrap();
        load_slcg_for(&mut disabled, ChipTable::Gp104, PRESENT, 0x8_4000).unwrap();
        assert_eq!(
            disabled.trace,
            [
                "q:7:8f99e100:1",
                "s:7:8f99e100:0",
                "w:85320:0",
                "q:13:8f99e100:1",
                "w:84134:3fffe",
                "w:85324:2",
                "w:85328:ffffffff",
                "w:8532c:ffffffff",
                "w:85330:ffffffff",
                "w:84674:f",
            ]
        );

        // GP104 binds _nv030890rm (false) at GPU+0x758 and _nv030901rm (false) at GPU+0x760:
        // child.byte_189 never flips 0x9a0000, and TABLE_240000 never invokes p+/f118/p-.
        assert!(!ChipTable::Gp104.matches_slot_758(TABLE_9A0000));
        assert!(ChipTable::Gv100.matches_slot_758(TABLE_9A0000));
        assert!(!ChipTable::Gp104.matches_slot_760(TABLE_240000));
        assert!(ChipTable::Gv100.matches_slot_760(TABLE_240000));
        let byte_189_inputs = Inputs {
            gpu_22c8: Some(Object22c8 {
                ptr_11c0: true,
                byte_269: true,
                byte_280: false,
                child_11d8: Some(Child11d8 {
                    byte_183: false,
                    byte_184: false,
                    byte_189: true,
                    byte_18b: true,
                }),
            }),
            gpu_6d41: false,
        };
        let mut gp104_9a = Model {
            gate: [true, true],
            ..Model::default()
        };
        load_slcg_for(
            &mut gp104_9a,
            ChipTable::Gp104,
            byte_189_inputs,
            TABLE_9A0000,
        )
        .unwrap();
        assert_eq!(
            gp104_9a.trace,
            [
                "q:13:174e2100:0",
                "s:13:174e2100:1",
                "p:1",
                "w:9a0280:0",
                "p:1"
            ]
        );
        let mut gv100_9a = Model {
            gate: [true, true],
            ..Model::default()
        };
        load_slcg_for(
            &mut gv100_9a,
            ChipTable::Gv100,
            byte_189_inputs,
            TABLE_9A0000,
        )
        .unwrap();
        assert_eq!(
            gv100_9a.trace,
            [
                "q:13:174e2100:0",
                "s:13:174e2100:1",
                "p:1",
                "w:9a0280:ffffffff",
                "p:1"
            ]
        );
        let mut gp104_24 = Model {
            gate: [true, true],
            ..Model::default()
        };
        load_slcg_for(
            &mut gp104_24,
            ChipTable::Gp104,
            byte_189_inputs,
            TABLE_240000,
        )
        .unwrap();
        assert!(gp104_24.trace.is_empty());
        let mut gv100_24 = Model {
            gate: [true, true],
            ..Model::default()
        };
        load_slcg_for(
            &mut gv100_24,
            ChipTable::Gv100,
            byte_189_inputs,
            TABLE_240000,
        )
        .unwrap();
        assert_eq!(
            gv100_24.trace,
            [
                "q:13:ed0b6500:0",
                "s:13:ed0b6500:1",
                "p:1",
                "p+",
                "f118:1",
                "p:1",
                "p-"
            ]
        );
        let suppressed = Inputs {
            gpu_22c8: Some(Object22c8 {
                child_11d8: Some(Child11d8 {
                    byte_183: true,
                    byte_184: true,
                    byte_189: false,
                    byte_18b: false,
                }),
                ..PLAIN_OBJECT
            }),
            gpu_6d41: false,
        };
        let mut noop = Model::default();
        load_blcg_for(&mut noop, ChipTable::Gp104, suppressed, 0x1c_8000).unwrap();
        load_slcg_for(&mut noop, ChipTable::Gp104, suppressed, 0x1c_8000).unwrap();
        assert!(noop.trace.is_empty());
    }

    #[test]
    fn gp104_graphics_clock_gating_load_clear_and_reset_guard() {
        let mut reset = Model {
            reads: [0x1fec_cff1].into(),
            c78: 1,
            ..Model::default()
        };
        assert_eq!(
            graphics_clock_gating_for(&mut reset, ChipTable::Gp104, PRESENT, BOTH),
            Ok(NvStatus::OK)
        );
        assert_eq!(reset.trace, ["r:200:1feccff1"]);

        let mut model = Model {
            reads: [0x1fec_dff1].into(),
            c78: 1,
            ..Model::default()
        };
        let with_1038 = GraphicsInputs {
            gr_160c: true,
            gr_1596: true,
        };
        assert_eq!(
            graphics_clock_gating_for(&mut model, ChipTable::Gp104, PRESENT, with_1038),
            Ok(NvStatus::OK)
        );
        let gr_blcg_count: usize = GRAPHICS_TABLES
            .iter()
            .map(|&t| blcg_table_for(ChipTable::Gp104, t).len())
            .sum();
        let gr_slcg_count: usize = GRAPHICS_TABLES
            .iter()
            .map(|&t| slcg_table_for(ChipTable::Gp104, t).len())
            .sum();
        assert_eq!((gr_blcg_count, gr_slcg_count), (53, 52));
        let has_prefix = |e: &&String, ch: u8| e.as_bytes().first() == Some(&ch);
        assert_eq!(
            model.trace.iter().filter(|e| has_prefix(e, b'g')).count(),
            gr_blcg_count + gr_slcg_count
        );
        assert_eq!(
            model.trace.iter().filter(|e| has_prefix(e, b'w')).count(),
            4
        );
        assert!(model.trace.iter().any(|e| e.as_bytes() == b"x1038"));

        // GP104 table 0x400002 rejects missing gpu_22c8 and fail_graphics stops before any write.
        let mut missing_22c8 = Model::default();
        assert_eq!(
            load_blcg_for(
                &mut missing_22c8,
                ChipTable::Gp104,
                Inputs {
                    gpu_22c8: None,
                    gpu_6d41: false
                },
                GRAPHICS_TABLES[2],
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            missing_22c8.trace,
            ["q:7:d334df00:0", "s:7:d334df00:1", "k"]
        );
        let mut fail_gr = Model {
            reads: [0x1fec_dff1].into(),
            c78: 1,
            fail_graphics: true,
            ..Model::default()
        };
        assert_eq!(
            graphics_clock_gating_for(&mut fail_gr, ChipTable::Gp104, PRESENT, BOTH),
            Err(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!(
            fail_gr.trace,
            ["r:200:1fecdff1", "q:7:d334df00:0", "s:7:d334df00:1"]
        );

        // graphics_blcg_for(..., load=false) zeroes all 53 GP104 GR BLCG registers.
        let mut clear = Model {
            c78: 1,
            ..Model::default()
        };
        assert_eq!(
            graphics_blcg_for(&mut clear, ChipTable::Gp104, PRESENT, BOTH, false),
            Ok(NvStatus::OK)
        );
        let cleared: Vec<&String> = clear.trace.iter().filter(|e| has_prefix(e, b'g')).collect();
        assert_eq!(cleared.len(), 53);
        assert!(cleared.iter().all(|e| e.ends_with(":0")));
    }

    #[test]
    #[ignore = "requires the hash-pinned original clock-gating oracle"]
    fn compare_original_clock_gating() {
        let path =
            std::env::var_os("NV_RS_CLOCK_GATING_ORACLE").expect("generate the oracle first");
        let fixture = std::fs::read_to_string(path).unwrap();
        let hex = |word: &str| u32::from_str_radix(word, 16).unwrap();
        let (mut tables, mut count, mut by_entry) = ([0usize; 3], 0, [0usize; 6]);
        for line in fixture.lines() {
            let fields: Vec<&str> = line.split(';').collect();
            if fields[0] == "T" {
                // The table data the original instructions read.
                let [_, kind, table, words] = fields.as_slice() else {
                    panic!("malformed clock-gating oracle");
                };
                let words: Vec<u32> = words.split_whitespace().map(hex).collect();
                let index = match *kind {
                    "B" => {
                        let (ident, entries) = BLCG[tables[0]];
                        let flat: Vec<u32> = entries.iter().flat_map(|e| [e.0, e.1]).collect();
                        assert_eq!((ident, flat), (hex(table), words), "{line}");
                        0
                    }
                    "S" => {
                        let (ident, entries) = SLCG[tables[1]];
                        let flat: Vec<u32> = entries.iter().flat_map(|e| [e.0, e.1, e.2]).collect();
                        assert_eq!((ident, flat), (hex(table), words), "{line}");
                        1
                    }
                    "E" => {
                        let (ident, descriptor) = ENGINE_DESCRIPTORS[tables[2]];
                        assert_eq!(std::vec![ident, descriptor], [hex(table), words[0]]);
                        2
                    }
                    _ => panic!("malformed clock-gating oracle"),
                };
                tables[index] += 1;
                continue;
            }
            let [inputs, reads, status, expected] = fields.as_slice() else {
                panic!("malformed clock-gating oracle");
            };
            let words: Vec<u32> = inputs.split_whitespace().map(hex).collect();
            let [entry, table, flag, owner, context, byte_269, byte_280, child, byte_183, byte_184, byte_189, byte_18b, gpu_6d41, gr_160c, gr_1596, feature_7, feature_13, gate_first, gate_second, skip, c78] =
                words.as_slice()
            else {
                panic!("malformed clock-gating oracle");
            };
            let mut model = Model {
                reads: reads.split_whitespace().map(hex).collect(),
                feature_7: *feature_7,
                feature_13: *feature_13,
                gate: [*gate_first != 0, *gate_second != 0],
                skip: *skip,
                c78: *c78,
                ..Model::default()
            };
            let inputs = Inputs {
                gpu_22c8: (*owner != 0).then_some(Object22c8 {
                    ptr_11c0: *context != 0,
                    byte_269: *byte_269 != 0,
                    byte_280: *byte_280 != 0,
                    child_11d8: (*child != 0).then_some(Child11d8 {
                        byte_183: *byte_183 != 0,
                        byte_184: *byte_184 != 0,
                        byte_189: *byte_189 != 0,
                        byte_18b: *byte_18b != 0,
                    }),
                }),
                gpu_6d41: *gpu_6d41 != 0,
            };
            let graphics = GraphicsInputs {
                gr_160c: *gr_160c != 0,
                gr_1596: *gr_1596 != 0,
            };
            let outcome = match entry {
                0 => load_blcg(&mut model, inputs, *table).map(|()| None),
                1 => clear_blcg(&mut model, *table).map(|()| None),
                2 => load_slcg(&mut model, inputs, *table).map(|()| None),
                3 => graphics_blcg(&mut model, inputs, graphics, *flag != 0).map(Some),
                4 => graphics_slcg(&mut model, inputs, graphics).map(|()| None),
                5 => graphics_clock_gating(&mut model, inputs, graphics).map(Some),
                _ => panic!("malformed clock-gating oracle"),
            }
            .unwrap();
            let actual = outcome.map_or(String::from("-"), |status| format!("{:x}", status.0));
            assert_eq!(actual, *status, "{line}");
            assert!(model.reads.is_empty(), "{line}");
            assert_eq!(model.trace.join(" "), *expected, "{line}");
            by_entry[*entry as usize] += 1;
            count += 1;
        }
        assert_eq!(tables, [BLCG.len(), SLCG.len(), ENGINE_DESCRIPTORS.len()]);
        assert_eq!(tables, [0x15, 0x1e, 0x12]);
        assert_eq!((count, by_entry), (7249, [2168, 68, 4196, 144, 96, 577]));
    }
}
