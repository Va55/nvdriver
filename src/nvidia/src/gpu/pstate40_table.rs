//! The P-state table 4.0 (BIT `'P'` + 0x00, version `0x40`) of the Kepler and Maxwell VBIOS.
//! An entry is a P-state byte and base fields, then one clock entry for each domain. Stock:
//! `_nv000258rm`, `_nv000301rm`.

use crate::gpu::vbios_image::{Shape, Table, Token, VbiosError, VbiosImage};

/// The header of the table: the sizes of the base part and of the clock entries.
pub fn pstate40(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    perf: &Token,
) -> Result<Table, VbiosError> {
    let at = image.pointer(perf, 0)?;
    image.header(at, Shape::CountLast, |v| (v == 0x40).then_some((6, 1)))
}

/// The voltage map entry of the minimum voltage of the P-state at `row`: with bit 11 set, the
/// word at byte 2 names it (`_nv000258rm`). Without bit 11, bits 9:0 are a number in a form that
/// is not derived; only 0, no minimum, is taken.
pub fn pstate40_min_entry(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    table: Table,
    row: u32,
) -> Result<Option<u8>, VbiosError> {
    if table.entry_size < 4 {
        return Err(VbiosError::Version);
    }
    let word = image.u16(row + 2)?;
    if word & 0x0800 != 0 {
        Ok(Some(word as u8))
    } else if word & 0x3ff == 0 {
        Ok(None)
    } else {
        Err(VbiosError::Version)
    }
}

#[cfg(test)]
#[path = "pstate40_table_tests.rs"]
mod tests;
