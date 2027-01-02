//! Read-only parser of the VBIOS table that BIT `'P'` version 2 data dword 8 points at (public
//! name: voltage map table), version `0x20`.
//!
//! The layout rules are those of the 580.178.04 parser `_nv000274rm`
//! (`reports/vbios-voltage-map-rea/parser.md`): which header fields exist for which header
//! size, which entry sizes are accepted, the 5-bit mode, the 22-bit signed limits, and which
//! coefficients each mode takes. A table that fails one of those checks is rejected here.
//!
//! The bytes come from a byte reader, which returns `None` for a byte it does not have. Only the
//! bytes that are read are checked, not the whole span the header declares. The rule by which
//! stock's format reader refuses a read is not derived, so no equality with stock is claimed for
//! a table that runs past the end of an image.
//!
//! This module does not evaluate an entry; [`super::vbios_voltage_map_eval`] does, with stock's
//! arithmetic. The fields keep positional names. Version `0x10` tables are not decoded.

use crate::le::get;

/// The header byte stock requires for this layout.
const VERSION: u8 = 0x20;
/// Stock rejects a smaller header or entry.
const MIN_HEADER_SIZE: u8 = 9;
const MIN_ENTRY_SIZE: u8 = 0x22;

/// Header of a version `0x20` table. A field that the header is too small to hold is `None`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VoltageMapHeader {
    pub header_size: u8,
    pub entry_size: u8,
    pub entry_count: u8,
    /// Byte 4. Stock keeps bits 2:0 only.
    pub byte4: u8,
    /// Bytes 5 and 6.
    pub word5: u16,
    pub byte7: u8,
    pub byte8: u8,
    /// Byte 9, in a header of 10 bytes or more.
    pub byte9: Option<u8>,
    /// Bytes 10 and 11, in a header of 12 bytes or more.
    pub word10: Option<u16>,
    /// Byte 12, in a header of 13 bytes or more.
    pub byte12: Option<u8>,
    /// Bytes 13 and 14, in a header of 15 bytes or more.
    pub word13: Option<u16>,
}

/// The coefficients of one entry, by mode (entry byte 0, bits 4:0). Table order: the first
/// coefficient is the dword that follows the two limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoltageMapMode {
    Mode0([i32; 3]),
    Mode1([i32; 6]),
    Mode2([i32; 3]),
    /// The low 16 bits of the first coefficient dword.
    Mode3(u16),
}

/// One entry. `min` and `max` are the first two dwords, each sign-extended from 22 bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VoltageMapEntry {
    pub mode: VoltageMapMode,
    /// Entry byte 1; stock passes it on unchanged.
    pub byte1: u8,
    pub min: i32,
    pub max: i32,
}

/// Bits 21:0 of `raw` as a signed value (`and 0x3fffff`, then the sign from bit 21).
const fn limit(raw: u32) -> i32 {
    let low = raw & 0x3f_ffff;
    if low & 0x20_0000 != 0 {
        (low | 0xffc0_0000) as i32
    } else {
        low as i32
    }
}

/// The longest header and entry formats stock reads.
const MAX_HEADER_READ: usize = 15;
const MAX_ENTRY_READ: usize = 38;

/// Fills `out` from offset `at` on, or `None` when a byte is not available.
fn read_window(out: &mut [u8], at: u32, byte: &mut impl FnMut(u32) -> Option<u8>) -> Option<()> {
    let mut at = at;
    for slot in out {
        *slot = byte(at)?;
        at = at.checked_add(1)?;
    }
    Some(())
}

fn header_fields(raw: &[u8; MAX_HEADER_READ]) -> Option<VoltageMapHeader> {
    let [version, header_size, entry_size, entry_count, byte4, _, _, byte7, byte8, byte9, _, _, byte12, ..] =
        *raw;
    if version != VERSION || header_size < MIN_HEADER_SIZE || entry_size < MIN_ENTRY_SIZE {
        return None;
    }
    Some(VoltageMapHeader {
        header_size,
        entry_size,
        entry_count,
        byte4,
        word5: get::u16(raw, 5)?,
        byte7,
        byte8,
        byte9: (header_size >= 10).then_some(byte9),
        word10: if header_size >= 12 {
            get::u16(raw, 10)
        } else {
            None
        },
        byte12: (header_size >= 13).then_some(byte12),
        word13: if header_size >= 15 {
            get::u16(raw, 13)
        } else {
            None
        },
    })
}

/// Stock reads two bytes and eight dwords, or nine dwords when the entry has room for them. It
/// uses none of the ninth, but the read has to be inside the image.
const fn entry_read_len(header: &VoltageMapHeader) -> usize {
    if header.entry_size >= 0x26 {
        MAX_ENTRY_READ
    } else {
        34
    }
}

/// One entry from its first [`entry_read_len`] bytes.
fn entry_fields(entry: &[u8]) -> Option<VoltageMapEntry> {
    let [mode, byte1] = get::array(entry, 0)?;
    let dword = |n: usize| get::u32(entry, 2 + 4 * n);
    let signed = |n: usize| dword(n).map(|value| value as i32);
    let mode = match mode & 0x1f {
        0 => VoltageMapMode::Mode0([signed(2)?, signed(3)?, signed(4)?]),
        1 => VoltageMapMode::Mode1([
            signed(2)?,
            signed(3)?,
            signed(4)?,
            signed(5)?,
            signed(6)?,
            signed(7)?,
        ]),
        2 => VoltageMapMode::Mode2([signed(2)?, signed(3)?, signed(4)?]),
        3 => VoltageMapMode::Mode3(dword(2)? as u16),
        _ => return None,
    };
    Some(VoltageMapEntry {
        mode,
        byte1,
        min: limit(dword(0)?),
        max: limit(dword(1)?),
    })
}

/// The header of the version `0x20` table at `table`, over `byte`.
///
/// `None` for a table that fails one of the stock parser's layout checks: a pointer of 0 or
/// `0xffff_ffff`, a first byte other than `0x20`, a header smaller than 9 bytes, an entry
/// smaller than `0x22` bytes, or any of the `entry_count` entries with a mode above 3.
///
/// Also `None` when a byte this function reads is not available. It reads the bytes of the
/// header format for the header size (9, 10, 12, 13 or 15) and, for each entry, the 34 or 38
/// bytes of the entry format. It does **not** check the rest of a larger header or entry: a
/// `Some` result does not mean that the whole declared table is inside the image.
pub fn voltage_map20_header(
    table: u32,
    mut byte: impl FnMut(u32) -> Option<u8>,
) -> Option<VoltageMapHeader> {
    if table == 0 || table == u32::MAX {
        return None;
    }
    let mut raw = [0u8; MAX_HEADER_READ];
    read_window(&mut raw[..2], table, &mut byte)?;
    // Stock reads one of five formats, chosen by the header size.
    let read = match raw[1] {
        0..MIN_HEADER_SIZE => return None,
        9 => 9,
        10 | 11 => 10,
        12 => 12,
        13 | 14 => 13,
        _ => MAX_HEADER_READ,
    };
    read_window(&mut raw[2..read], table.checked_add(2)?, &mut byte)?;
    let header = header_fields(&raw)?;
    for index in 0..header.entry_count {
        voltage_map20_entry(table, &header, index, &mut byte)?;
    }
    Some(header)
}

/// Entry `index` of the table; `None` for an index at or above the entry count.
///
/// `header` must be the value [`voltage_map20_header`] returned for the same bytes and the same
/// `table` offset. The function does not check that, and with another header it reads at
/// positions that belong to no entry.
#[inline(never)]
pub fn voltage_map20_entry(
    table: u32,
    header: &VoltageMapHeader,
    index: u8,
    mut byte: impl FnMut(u32) -> Option<u8>,
) -> Option<VoltageMapEntry> {
    if index >= header.entry_count {
        return None;
    }
    // A header, and at most 255 entries of 255 bytes: no overflow.
    let at = u32::from(header.header_size) + u32::from(header.entry_size) * u32::from(index);
    let mut raw = [0u8; MAX_ENTRY_READ];
    let raw = &mut raw[..entry_read_len(header)];
    read_window(raw, table.checked_add(at)?, &mut byte)?;
    entry_fields(raw)
}

#[cfg(test)]
#[path = "vbios_voltage_map_tests.rs"]
mod tests;
