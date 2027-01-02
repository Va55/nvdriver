//! The voltage that stock 580.178.04 asks of the core rail of a Kepler or Maxwell board, from the
//! VBIOS alone. No register is read or written.
//!
//! * `_nv051013rm`: the clock step of the P-state is the first one at or above the wish minus
//!   0.5 MHz, else the last one. Its byte 4 names a voltage map entry (`_nv000249rm`).
//! * `_nv000258rm`: the minimum of the P-state names a second entry.
//! * `_nv060789rm`: the higher voltage counts. `_nv060793rm`: it is rounded up to a level of the
//!   regulator.
//! * `_nv060909rm`, `_nv060910rm`: corrections of map entries on three boards.
//!
//! The arithmetic of an entry is in [`super::vbios_voltage_map_eval`].
//!
//! Not applied: the voltage limits of the map (they are returned), power and thermal limits and
//! offsets. For Kepler the choice of the requests is taken from the Maxwell code of stock.

use crate::gpu::maxwell_cstep_boost::{cstep10, gpc_row};
use crate::gpu::pstate40_table::{pstate40, pstate40_min_entry};
use crate::gpu::rom_bit::BitTokenId;
use crate::gpu::vbios_image::{if_present, Token, VbiosError, VbiosImage};
use crate::gpu::vbios_vdt50::{vdt50, vdt50_round_up};
use crate::gpu::vbios_voltage_map::{
    voltage_map20_entry, voltage_map20_header, VoltageMapEntry, VoltageMapHeader, VoltageMapMode,
};
use crate::gpu::vbios_voltage_map_eval::{Temperature, VoltageMap, VoltageMapCalibration};
use crate::rmapi::nvml_ctrl::bit_board_listed;

/// BIT `'P'` slot of the voltage map.
const MAP_SLOT: u32 = 0x20;
/// `_nv000249rm` refuses a CSTEP table with more range rows.
const MAX_RANGES: u8 = 0x50;
/// `_nv051013rm` lowers the wish by this much.
const STEP_TOLERANCE_KHZ: u32 = 500;

/// What the rail is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RailRequest {
    /// P-state byte of the VBIOS tables: 15 is P0, 7 is P8.
    pub pstate: u8,
    /// The wished GPC2CLK, twice the GPC clock.
    pub gpc2_khz: u32,
    /// Speed fuse: VBIOS fields 7 and 8.
    pub speedo: u32,
    pub speedo_version: u32,
    pub temperature: Temperature,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rail {
    pub rail_uv: u32,
    /// GPC2CLK of the chosen clock step.
    pub step_mhz: u16,
    /// max0, max1 and max2: the voltages of the entries that map header bytes 7, 8 and 12 name,
    /// not rounded. `None` where the header names no entry.
    pub limits_uv: [Option<u32>; 3],
}

/// Boards with corrections, by project and board SKU in BIT `'i'`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Board {
    Other,
    /// 2010-0050 and 2010-0051, both GM107.
    Gm107,
    /// G600-0000, GM200.
    Gm200,
}

/// Whether the map has the entries that stock corrects on this board. Stock fails to load the map
/// when `_nv060909rm` does not find one of its two.
fn has_corrected(board: Board, header: &VoltageMapHeader) -> bool {
    match (board, header.byte7, header.byte12.unwrap_or(0xff)) {
        (Board::Other, ..) | (Board::Gm107, 0xff, _) | (Board::Gm107, _, 0xff) => true,
        (Board::Gm107, first, last) => first.max(last) < header.entry_count,
        (Board::Gm200, ..) => header.entry_count > 2,
    }
}

/// The entry as stock uses it on this board. For a map that [`has_corrected`].
fn correct(
    board: Board,
    header: &VoltageMapHeader,
    index: u8,
    mut entry: VoltageMapEntry,
) -> VoltageMapEntry {
    match board {
        // `_nv060909rm`: two old values of the entries that header bytes 7 and 12 name.
        Board::Gm107 => {
            let named = header.byte12.filter(|&last| last != 0xff);
            let named = named
                .filter(|&last| header.byte7 != 0xff && (index == header.byte7 || index == last));
            if let (Some(_), VoltageMapMode::Mode1(c)) = (named, &mut entry.mode) {
                c[0] = match (c[0], c[2]) {
                    (0x0152_de00, -0x61) => 0x014f_7500,
                    (0x0177_aa33, -0x9c) => 0x0172_2e33,
                    _ => c[0],
                };
            }
        }
        // `_nv060910rm`: entries 1 and 2.
        Board::Gm200 => {
            let values = match index {
                1 => Some((0x11_3113, 0x11_ebc6, 0x0146_1525)),
                2 => Some((0x12_29cd, 0x12_eb1e, 0x0157_d4b8)),
                _ => None,
            };
            if let Some((min, max, value)) = values {
                (entry.min, entry.max) = (min, max);
                if let VoltageMapMode::Mode0([first, ..])
                | VoltageMapMode::Mode1([first, ..])
                | VoltageMapMode::Mode2([first, ..]) = &mut entry.mode
                {
                    *first = value;
                }
            }
        }
        Board::Other => {}
    }
    entry
}

#[inline(never)]
fn board(image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>) -> Result<Board, VbiosError> {
    if if_present(image.token(BitTokenId::InternalUse, 0..=2, 0))?.is_none() {
        return Ok(Board::Other);
    }
    // No build number limits these corrections.
    const GM107: [(&[u8], u32); 2] = [(b"20100050", u32::MAX), (b"20100051", u32::MAX)];
    if bit_board_listed(image, &GM107)? {
        Ok(Board::Gm107)
    } else if bit_board_listed(image, &[(b"G6000000", u32::MAX)])? {
        Ok(Board::Gm200)
    } else {
        Ok(Board::Other)
    }
}

/// The MHz and the map entry of the clock step. The range of the P-state must be inside the table,
/// and each of its steps must name an entry that the map has. A step of 0 MHz is none.
#[inline(never)]
fn clock_step(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    perf: &Token,
    request: &RailRequest,
    entries: u8,
) -> Result<(u16, u8), VbiosError> {
    let cstep = cstep10(image, perf)?;
    if cstep.ranges.count > MAX_RANGES {
        return Err(VbiosError::Bounds);
    }
    let steps = cstep.steps.whole()?;
    let range = gpc_row(image, cstep.ranges, request.pstate)?;
    let [first, last] = image.bytes(range + 2)?;
    let wish = request.gpc2_khz.saturating_sub(STEP_TOLERANCE_KHZ);
    let (mut chosen, mut found) = (None, false);
    for index in first..=last {
        let at = steps.entry(index).ok_or(VbiosError::Bounds)?;
        let mhz = image.u16(at)?;
        if mhz == 0 {
            continue;
        }
        let entry = image.u8(at + 4)?;
        if entry >= entries {
            return Err(VbiosError::Bounds);
        }
        if !found {
            (chosen, found) = (Some((mhz, entry)), u32::from(mhz) * 1000 >= wish);
        }
    }
    chosen.ok_or(VbiosError::Absent)
}

/// The map entry of the minimum of the P-state.
#[inline(never)]
fn pstate_minimum(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    perf: &Token,
    pstate: u8,
) -> Result<Option<u8>, VbiosError> {
    let table = pstate40(image, perf)?.whole()?;
    // Stock's error branch for header byte 6 (`_nv000258rm` 0x280e88).
    if table.header_size < 7 || image.u8(table.at + 6)? & 0x70 == 0x20 {
        return Err(VbiosError::Version);
    }
    let row = image.find(table, pstate)?;
    pstate40_min_entry(image, table, row)
}

/// A byte for the voltage map reader. A failed read is noted in `unread`.
fn map_byte(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    at: u32,
    unread: &mut bool,
) -> Option<u8> {
    image
        .u8(at)
        .map_err(|error| *unread |= error == VbiosError::Unread)
        .ok()
}

/// The voltage that the two entries ask for, and the limits.
#[inline(never)]
fn asked(
    map: &mut VoltageMap<impl FnMut(u8) -> Option<VoltageMapEntry>>,
    header: &VoltageMapHeader,
    [step, floor]: [Option<u8>; 2],
    temperature: Temperature,
) -> Option<(u32, [Option<u32>; 3])> {
    let mut uv = 0;
    for entry in [step, floor].into_iter().flatten() {
        uv = uv.max(map.chain_uv(entry, temperature)?);
    }
    let mut limits = [None; 3];
    let named = [Some(header.byte7), Some(header.byte8), header.byte12];
    for (limit, entry) in limits.iter_mut().zip(named) {
        if let Some(entry) = entry.filter(|&entry| entry < header.entry_count) {
            *limit = Some(map.chain_uv(entry, temperature)?);
        }
    }
    Some((uv, limits))
}

/// The rail voltage for `request`. Open the image with the PRI filter, so that a PRI error is a
/// failed read.
///
/// An error for a table that is missing, cut off or unknown, and for a P-state without clock
/// steps. [`VbiosError::Version`] also for a minimum in the number form (bit 11 clear, bits 9:0
/// not 0), and when the state of the mode 2 entries, which stock switches at run time, changes the
/// result (stock divergence SD-5199).
#[inline(never)]
pub fn core_rail(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    request: &RailRequest,
) -> Result<Rail, VbiosError> {
    let perf = image.token(BitTokenId::Perf, 2..=2, (MAP_SLOT + 4) as u16)?;
    let board = board(image)?;
    let at = image.pointer(&perf, MAP_SLOT)?;
    let mut unread = false;
    let header = voltage_map20_header(at, |at| map_byte(image, at, &mut unread));
    let header = header.ok_or(if unread {
        VbiosError::Unread
    } else {
        VbiosError::Version
    })?;
    if !has_corrected(board, &header) {
        return Err(VbiosError::Bounds);
    }
    let (step_mhz, step) = clock_step(image, &perf, request, header.entry_count)?;
    let floor = pstate_minimum(image, &perf, request.pstate)?;
    if floor.is_some_and(|floor| floor >= header.entry_count) {
        return Err(VbiosError::Bounds);
    }

    let calibration = VoltageMapCalibration::new(&header, request.speedo, request.speedo_version);
    let rows = |index| {
        voltage_map20_entry(at, &header, index, |at| map_byte(image, at, &mut unread))
            .map(|entry| correct(board, &header, index, entry))
    };
    // The result must be the same with the mode 2 entries off and on.
    let results = VoltageMap::new(&header, calibration, false, rows).and_then(|mut map| {
        let entries = [Some(step), floor];
        let off = asked(&mut map, &header, entries, request.temperature)?;
        map.set_mode2_enabled(true);
        Some([off, asked(&mut map, &header, entries, request.temperature)?])
    });
    if unread {
        return Err(VbiosError::Unread);
    }
    // Else stock refuses the map, or an entry nests too deep.
    let [(off, limits_uv), (on, limits_on)] = results.ok_or(VbiosError::Bounds)?;

    let regulator = vdt50(image, &perf)?;
    let rail_uv = vdt50_round_up(image, regulator, off)?;
    if limits_on != limits_uv || vdt50_round_up(image, regulator, on)? != rail_uv {
        return Err(VbiosError::Version);
    }
    Ok(Rail {
        rail_uv,
        step_mhz,
        limits_uv,
    })
}

#[cfg(test)]
#[path = "maxwell_rail_tests.rs"]
pub(crate) mod tests;
