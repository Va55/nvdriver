//! The CSTEP table 1.0 (BIT `'P'` + 0x34) and the BOOST table 1.1 (+ 0x30) of the Kepler and
//! Maxwell VBIOS. Stock parses them in `_nv000249rm` (header reader `_nv013094rm`) and
//! `_nv000243rm`; evidence in `reports/maxwell-cstep-boost-rea/`.

use crate::gpu::vbios_image::{Shape, Table, Token, VbiosError, VbiosImage};

/// The two kinds of rows of the CSTEP table. A range row is read as `1w2b`: P-state and domain,
/// first and last step. A step row is read as `1w3b`: MHz, two step bytes and the voltage map
/// entry.
#[derive(Clone, Copy, Debug)]
pub struct Cstep {
    pub ranges: Table,
    pub steps: Table,
}

pub fn cstep10(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    perf: &Token,
) -> Result<Cstep, VbiosError> {
    let at = image.pointer(perf, 0x34)?;
    let ranges = image.header(at, Shape::Plain, |v| (v == 0x10).then_some((6, 4)))?;
    let steps = image.second_rows(ranges)?;
    if steps.entry_size < 5 {
        return Err(VbiosError::Version);
    }
    Ok(Cstep { ranges, steps })
}

/// The header of the BOOST table. Its rows have sub-entries, one for each slave domain.
/// Stock also reads version 1.0 (stock divergence SD-5199).
pub fn boost11(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    perf: &Token,
) -> Result<Table, VbiosError> {
    let at = image.pointer(perf, 0x30)?;
    image.header(at, Shape::CountLast, |v| (v == 0x11).then_some((6, 6)))
}

/// The only BOOST or CSTEP range row for the graphics clock (domain 0) of the P-state with this
/// byte.
pub fn gpc_row(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    table: Table,
    pstate: u8,
) -> Result<u32, VbiosError> {
    let mut only = None;
    for row in table.entries() {
        if image.u16(row)? & 0x3ff == u16::from(pstate) << 5 && only.replace(row).is_some() {
            return Err(VbiosError::Version);
        }
    }
    only.ok_or(VbiosError::Absent)
}

#[cfg(test)]
#[path = "maxwell_cstep_boost_tests.rs"]
mod tests;
