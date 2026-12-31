//! GP107 CLK voltage/frequency point input and status groups.

use super::{
    gp107_clock_domains::ClockDomains,
    gp107_clock_fll::LUT_POINTS,
    gp107_clock_programs::{ClockPrograms, VfSource},
};
use crate::le;
use nv_rs_abi::NvStatus;

const HEADER_BYTES: usize = 0x110;
pub(super) const VF_POINT_CAPACITY: usize = 2048;
const RECORD_BYTES: usize = 0x20;
pub const GROUP_BYTES: usize = HEADER_BYTES + VF_POINT_CAPACITY * RECORD_BYTES;
const STATUS_RECORD_BYTES: usize = 0xa0;
pub const STATUS_BYTES: usize = HEADER_BYTES + VF_POINT_CAPACITY * STATUS_RECORD_BYTES;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VfPair {
    pub frequency_mhz: u16,
    pub voltage_uv: u32,
}

/// Build the first class-05 surface from the same program ranges the
/// class-02 group references. The Pascal firmware evaluates these inputs.
pub fn serialize_group(
    programs: &ClockPrograms<'_>,
    domains: &ClockDomains<'_>,
    out: &mut [u8],
) -> Result<(), NvStatus> {
    if out.len() != GROUP_BYTES {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    le::idx::zero(out);
    let mut count = 0u16;
    programs.visit_vf_programs(domains, LUT_POINTS, |program| {
        if program.first != count
            || program.last < program.first
            || usize::from(program.last) >= VF_POINT_CAPACITY
        {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        for index in program.first..=program.last {
            let position = HEADER_BYTES + usize::from(index) * RECORD_BYTES;
            let row = &mut out[position..position + RECORD_BYTES];
            match program.source {
                VfSource::FllVoltage => {
                    let value = program
                        .expected_voltage_uv(index)?
                        .ok_or(NvStatus::INVALID_ARGUMENT)?;
                    row[0] = 3;
                    le::idx::put_u32(row, 8, value);
                }
                VfSource::Frequency { .. } => {
                    let frequency = program
                        .expected_frequency_mhz(index)?
                        .ok_or(NvStatus::INVALID_ARGUMENT)?;
                    row[0] = 2;
                    le::idx::put_u16(row, 6, frequency);
                }
            }
            out[8 + usize::from(index / 8)] |= 1 << (index % 8);
        }
        count = program.last + 1;
        Ok(())
    })?;
    if count == 0 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    super::gp107_voltage::write_boardobj_header(out, 5, u8::MAX, 5, count);
    Ok(())
}

/// Initialize the separate class-05 surface used to read computed points.
/// The firmware receives the same object mask and fills the status rows.
pub fn serialize_status(request: &[u8], out: &mut [u8]) -> Result<(), NvStatus> {
    if request.len() != GROUP_BYTES
        || out.len() != STATUS_BYTES
        || !le::idx::eq(&request[..3], &[5, 0xff, 5])
    {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let slots = usize::from(le::idx::u16(request, 4));
    if slots == 0 || slots > VF_POINT_CAPACITY {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let mut highest_set = None;
    for byte_idx in 0..(VF_POINT_CAPACITY / 8) {
        let mask_byte = request[8 + byte_idx];
        if mask_byte != 0 {
            let top_bit = 7 - mask_byte.leading_zeros() as usize;
            highest_set = Some(byte_idx * 8 + top_bit);
        }
    }
    if highest_set.is_none_or(|idx| idx >= slots) {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    le::idx::zero(out);
    le::idx::copy(&mut out[..HEADER_BYTES], &request[..HEADER_BYTES]);
    Ok(())
}

/// Read an enabled point from the separate PMU status surface.
pub fn evaluated_point(status: &[u8], index: usize) -> Result<VfPair, NvStatus> {
    evaluated_point_with_kind(status, index, None)
}

pub(super) fn evaluated_point_with_kind(
    status: &[u8],
    index: usize,
    expected_kind: Option<u8>,
) -> Result<VfPair, NvStatus> {
    if status.len() != STATUS_BYTES || !le::idx::eq(&status[..3], &[5, 0xff, 5]) {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let slots = usize::from(le::idx::u16(status, 4));
    if slots == 0 || slots > VF_POINT_CAPACITY || index >= slots {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    if status[8 + index / 8] & (1 << (index % 8)) == 0 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let start = HEADER_BYTES + index * STATUS_RECORD_BYTES;
    let row = &status[start..start + STATUS_RECORD_BYTES];
    // Both Pascal VF point types return the same pair (Falcon 0x2ada7): 2 = Frequency, 3 = FLL.
    let valid_kind = match expected_kind {
        Some(kind) => row[0] == kind,
        None => matches!(row[0], 2 | 3),
    };
    if !valid_kind {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let frequency_mhz = le::idx::u16(row, 12);
    let voltage_uv = le::idx::u32(row, 16);
    if frequency_mhz == 0 || voltage_uv == 0 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    Ok(VfPair {
        frequency_mhz,
        voltage_uv,
    })
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    #[test]
    #[ignore = "requires the board ROM and the NVIDIA voltage-frequency groups"]
    fn gp107_vf_groups_match_stock() {
        let rom = std::fs::read(std::env::var("GP107_BOARD_ROM").unwrap()).unwrap();
        let captures =
            std::path::PathBuf::from(std::env::var_os("GP107_STOCK_BOARD_GROUPS").unwrap());
        let domains = ClockDomains::from_rom(&rom).unwrap();
        let programs = ClockPrograms::from_rom(&rom).unwrap();
        let mut command = std::vec![0u8; GROUP_BYTES];
        let mut status = std::vec![0u8; STATUS_BYTES];
        assert_eq!(serialize_group(&programs, &domains, &mut command), Ok(()));
        assert_eq!(serialize_status(&command, &mut status), Ok(()));
        for (name, actual) in [
            ("group_0d_05_08a370.bin", command),
            ("group_0d_05_0b8c50.bin", status),
        ] {
            let stock = std::fs::read(captures.join(name)).unwrap();
            assert_eq!(actual.len(), stock.len());
            for (offset, (actual, stock)) in actual.into_iter().zip(stock).enumerate() {
                assert_eq!(actual, stock, "{name} at {offset:#x}");
            }
        }
    }

    #[test]
    #[ignore = "requires the NVIDIA evaluated voltage-frequency surface"]
    fn gp107_vf_status_matches_stock() {
        let path = std::env::var_os("GP107_STOCK_VF_STATUS").unwrap();
        let status = std::fs::read(path).unwrap();
        for (index, frequency_mhz, voltage_uv) in [
            (0, 607, 450_000),
            (30, 2480, 750_000),
            (79, 3619, 1_243_750),
            (80, 405, 600_000),
            (91, 1325, 793_750),
        ] {
            assert_eq!(
                evaluated_point(&status, index),
                Ok(VfPair {
                    frequency_mhz,
                    voltage_uv,
                })
            );
        }
        assert_eq!(
            evaluated_point(&status, 92),
            Err(NvStatus::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn evaluated_point_rejects_index_at_or_above_declared_slots() {
        let mut status = std::vec![0u8; STATUS_BYTES];
        status[..3].copy_from_slice(&[5, 0xff, 5]);
        status[4..6].copy_from_slice(&1u16.to_le_bytes());
        status[8] = 0b11;
        for idx in 0..2usize {
            let off = HEADER_BYTES + idx * STATUS_RECORD_BYTES;
            status[off] = 3;
            status[off + 12..off + 14].copy_from_slice(&(1200u16 + idx as u16 * 100).to_le_bytes());
            status[off + 16..off + 20].copy_from_slice(&900_000u32.to_le_bytes());
        }
        assert_eq!(
            evaluated_point(&status, 0),
            Ok(VfPair {
                frequency_mhz: 1200,
                voltage_uv: 900_000,
            })
        );
        assert_eq!(evaluated_point(&status, 1), Err(NvStatus::INVALID_ARGUMENT));
    }

    #[test]
    fn serialize_status_rejects_oversized_slot_counts_and_out_of_range_mask_bits() {
        let mut req = std::vec![0u8; GROUP_BYTES];
        req[0..3].copy_from_slice(&[5, 0xff, 5]);
        let mut status = std::vec![0u8; STATUS_BYTES];

        // Oversized slot count (2049 > 2048 capacity) fails closed.
        req[4..6].copy_from_slice(&((VF_POINT_CAPACITY as u16) + 1).to_le_bytes());
        req[8] = 1;
        assert_eq!(
            serialize_status(&req, &mut status),
            Err(NvStatus::INVALID_ARGUMENT)
        );

        // Zero slot count or empty enabled mask fails closed.
        req[4..6].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(
            serialize_status(&req, &mut status),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        req[4..6].copy_from_slice(&4u16.to_le_bytes());
        req[8] = 0;
        assert_eq!(
            serialize_status(&req, &mut status),
            Err(NvStatus::INVALID_ARGUMENT)
        );

        // Enabled bit at index >= declared slots (bit 4 with slots = 4) fails closed.
        req[8] = 1 << 4;
        assert_eq!(
            serialize_status(&req, &mut status),
            Err(NvStatus::INVALID_ARGUMENT)
        );

        // Consistent slots = 4 with bit 3 set succeeds.
        req[8] = 1 << 3;
        assert_eq!(serialize_status(&req, &mut status), Ok(()));

        // evaluated_point must likewise reject a status surface claiming 2049 slots even when
        // slot 0 is enabled and carries a valid VF pair.
        status[4..6].copy_from_slice(&((VF_POINT_CAPACITY as u16) + 1).to_le_bytes());
        status[8] = 1;
        let row0 = HEADER_BYTES;
        status[row0] = 3;
        status[row0 + 12..row0 + 14].copy_from_slice(&1500u16.to_le_bytes());
        status[row0 + 16..row0 + 20].copy_from_slice(&900_000u32.to_le_bytes());
        assert_eq!(evaluated_point(&status, 0), Err(NvStatus::INVALID_ARGUMENT));
        status[4..6].copy_from_slice(&1u16.to_le_bytes());
        assert!(evaluated_point(&status, 0).is_ok());
    }
}
