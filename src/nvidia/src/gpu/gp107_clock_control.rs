//! GP107 CLK frequency-controller descriptors from the VBIOS.

use super::{gp107_clock_domains::ClockDomains, gp107_voltage, rom_bit};
use crate::le;
use nv_rs_abi::NvStatus;

const HEADER_BYTES: usize = 0x20;
const RECORD_BYTES: usize = 0xe0;
pub const GROUP_BYTES: usize = HEADER_BYTES + 32 * RECORD_BYTES;

/// Serialize the legacy one-rail frequency-controller table parsed by
/// _nv000184rm and uploaded by _nv019994rm. Additional controller modes
/// and nonzero optional gains are outside this table format.
pub fn serialize_group(
    rom: &[u8],
    domains: &ClockDomains<'_>,
    out: &mut [u8],
) -> Result<(), NvStatus> {
    serialize_group_with_policy(rom, domains, out, false)
}

/// Pascal frequency-controller serializer supporting full PI gains, hysteresis,
/// slowdown percentage, and 6- or 7-byte headers as present on Tesla P40 VBIOS.
pub fn serialize_group_p40(
    rom: &[u8],
    domains: &ClockDomains<'_>,
    out: &mut [u8],
) -> Result<(), NvStatus> {
    serialize_group_with_policy(rom, domains, out, true)
}

fn serialize_group_with_policy(
    rom: &[u8],
    domains: &ClockDomains<'_>,
    out: &mut [u8],
    lenient_p40: bool,
) -> Result<(), NvStatus> {
    if out.len() != GROUP_BYTES {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let clock = gp107_voltage::locate_token_v2(rom, rom_bit::BitTokenId::Clock)?;
    // nvgpu@1ae0167 bios.h:38,969-989 defines 34-byte vbios_fct_1x_entry; GP107 uses 42-byte.
    let (header, records, stride) = gp107_voltage::table_v10(rom, clock, 0x18, 6, 34)?;
    if (!lenient_p40 && header.len() != 6)
        || (lenient_p40 && !(6..=7).contains(&header.len()))
        || !matches!(stride, 34 | 42)
    {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    le::idx::zero(out);
    let mut mask = 0u32;
    let mut controller_ids = 0u32;
    for (index, record) in records.chunks_exact(stride).enumerate() {
        if record[0] == 0 {
            continue;
        }
        if !lenient_p40 {
            if record[0] != 1
                || record[3] != 1
                || record[5] != 1
                || record.iter().enumerate().any(|(offset, value)| {
                    *value != 0 && !matches!(offset, 0 | 1 | 2 | 3 | 5 | 0x1a | 0x1b | 0x22 | 0x26)
                })
            {
                return Err(NvStatus::NOT_SUPPORTED);
            }
        } else if record[0] != 1 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let _ = gp107_voltage::claim_unique_bit(&mut controller_ids, record[2])?;
        let domain = domains
            .domains()
            .find(|domain| domain.index == record[1])
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        if domain.program_range.is_none() {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let base = HEADER_BYTES + index * RECORD_BYTES;
        let row = &mut out[base..base + RECORD_BYTES];
        row[0] = 1;
        row[5] = record[2];
        row[6] = record[3] & 3;
        le::idx::put_u32(row, 8, domain.api_mask);
        row[0x39] = record[5] & 1;
        if lenient_p40 {
            le::idx::copy(&mut row[0x0c..0x14], &record[0x1a..0x22]);
            le::idx::copy(&mut row[0x24..0x38], &record[0x06..0x1a]);
            row[0x38] = record[4];
            if stride >= 42 {
                row[0x3a] = record[0x22];
                le::idx::copy(&mut row[0x3c..0x3e], &record[0x23..0x25]);
                row[0x3e] = record[0x26];
                le::idx::copy(&mut row[0x40..0x42], &record[0x27..0x29]);
            }
        } else {
            row[0xc] = record[0x1a];
            row[0xd] = record[0x1b];
            row[0x3a] = record.get(0x22).copied().unwrap_or(0);
            row[0x3e] = record.get(0x26).copied().unwrap_or(0);
        }
        mask |= 1 << index;
    }
    gp107_voltage::finalize_e32_header(out, 6, u8::MAX, mask, NvStatus::NOT_SUPPORTED)?;
    out[0xc] = header[4];
    out[0xd] = header[5];
    if lenient_p40 && header.len() >= 7 {
        out[0x11] = header[6] & 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    #[test]
    fn serialize_group_p40_accepts_7byte_header_and_pi_gains() {
        let mut rom = gp107_voltage::test_rom::synthetic_pascal_clock_rom();
        // FreqController table @ 0x400 (Clock token + 0x18): 7-byte header, 42-byte stride.
        rom[0x218..0x21c].copy_from_slice(&0x0400u32.to_le_bytes());
        rom[0x400..0x407].copy_from_slice(&[0x10, 7, 42, 1, 10, 0, 1]);
        let rec = &mut rom[0x407..0x407 + 42];
        rec[0] = 1;
        rec[1] = 0;
        rec[2] = 0;
        rec[3] = 1;
        rec[4] = 0x19;
        rec[5] = 1;
        let gains_06_1a: [u8; 20] = core::array::from_fn(|i| 0x20 + i as u8);
        let gains_1a_22: [u8; 8] = core::array::from_fn(|i| 0x80 + i as u8);
        rec[0x06..0x1a].copy_from_slice(&gains_06_1a);
        rec[0x1a..0x22].copy_from_slice(&gains_1a_22);
        rec[0x22] = 0x0a;
        rec[0x23..0x25].copy_from_slice(&[0xc1, 0xc2]);
        rec[0x26] = 0x0b;
        rec[0x27..0x29].copy_from_slice(&[0xd1, 0xd2]);

        let domains = ClockDomains::from_rom(&rom).expect("synthetic ClockDomains");
        let mut out = [0u8; GROUP_BYTES];
        assert_eq!(
            serialize_group(&rom, &domains, &mut out),
            Err(NvStatus::NOT_SUPPORTED)
        );
        serialize_group_p40(&rom, &domains, &mut out).expect("P40 FreqController accepted");
        assert_eq!(out[0x0c], 10);
        assert_eq!(out[0x11], 1);
        assert_eq!(&out[HEADER_BYTES + 0x0c..HEADER_BYTES + 0x14], &gains_1a_22);
        assert_eq!(&out[HEADER_BYTES + 0x24..HEADER_BYTES + 0x38], &gains_06_1a);
        assert_eq!(out[HEADER_BYTES + 0x38], 0x19);
        assert_eq!(out[HEADER_BYTES + 0x39], 1);
        assert_eq!(out[HEADER_BYTES + 0x3a], 0x0a);
        assert_eq!(
            &out[HEADER_BYTES + 0x3c..HEADER_BYTES + 0x3e],
            &[0xc1, 0xc2]
        );
        assert_eq!(out[HEADER_BYTES + 0x3e], 0x0b);
        assert_eq!(
            &out[HEADER_BYTES + 0x40..HEADER_BYTES + 0x42],
            &[0xd1, 0xd2]
        );

        rom[0x400..0x407].copy_from_slice(&[0x10, 7, 34, 1, 10, 0, 1]);
        let domains = ClockDomains::from_rom(&rom).expect("synthetic ClockDomains");
        out.fill(0xee);
        serialize_group_p40(&rom, &domains, &mut out).expect("P40 34-byte FreqController accepted");
        assert_eq!(&out[HEADER_BYTES + 0x0c..HEADER_BYTES + 0x14], &gains_1a_22);
        assert_eq!(&out[HEADER_BYTES + 0x24..HEADER_BYTES + 0x38], &gains_06_1a);
        assert_eq!(out[HEADER_BYTES + 0x3a], 0);
        assert_eq!(&out[HEADER_BYTES + 0x3c..HEADER_BYTES + 0x3e], &[0, 0]);
        assert_eq!(out[HEADER_BYTES + 0x3e], 0);
        assert_eq!(&out[HEADER_BYTES + 0x40..HEADER_BYTES + 0x42], &[0, 0]);
    }

    #[test]
    fn strict_freq_controller_rejects_p40_pi_gains_independently_on_6byte_header() {
        let mut rom = gp107_voltage::test_rom::synthetic_pascal_clock_rom();
        rom[0x218..0x21c].copy_from_slice(&0x0400u32.to_le_bytes());
        rom[0x400..0x406].copy_from_slice(&[0x10, 6, 42, 1, 10, 0]);
        let rec = &mut rom[0x406..0x406 + 42];
        rec[0] = 1;
        rec[1] = 0;
        rec[2] = 0;
        rec[3] = 1;
        rec[4] = 0;
        rec[5] = 1;
        let domains = ClockDomains::from_rom(&rom).unwrap();
        let mut out = [0u8; GROUP_BYTES];
        assert_eq!(serialize_group(&rom, &domains, &mut out), Ok(()));
        // Non-zero PI gain alone on a 6-byte header must fail strict and pass P40.
        let mut rom_p40 = rom.clone();
        rom_p40[0x406 + 0x06..0x406 + 0x0a].copy_from_slice(&0x1122_3344u32.to_le_bytes());
        let domains_p40 = ClockDomains::from_rom(&rom_p40).unwrap();
        assert_eq!(
            serialize_group(&rom_p40, &domains_p40, &mut out),
            Err(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!(
            serialize_group_p40(&rom_p40, &domains_p40, &mut out),
            Ok(())
        );
    }

    #[test]
    #[ignore = "requires the board ROM and the NVIDIA PMU controller group"]
    fn gp107_frequency_controllers_match_stock() {
        let rom = std::fs::read(std::env::var("GP107_BOARD_ROM").unwrap()).unwrap();
        let captures =
            std::path::PathBuf::from(std::env::var_os("GP107_STOCK_BOARD_GROUPS").unwrap());
        let stock = std::fs::read(captures.join("group_0d_06_07cfa0.bin")).unwrap();
        let domains = ClockDomains::from_rom(&rom).unwrap();
        let mut actual = [0u8; GROUP_BYTES];
        assert_eq!(serialize_group(&rom, &domains, &mut actual), Ok(()));
        assert_eq!(actual.len(), stock.len());
        for (offset, (actual, stock)) in actual.into_iter().zip(stock).enumerate() {
            assert_eq!(actual, stock, "Controller at {offset:#x}");
        }
    }

    #[test]
    fn freq_controller_accepts_34_and_42_byte_records_and_rejects_other_strides() {
        let make_rom = |stride: u8, extra_22: u8, extra_26: u8| {
            let mut rom = gp107_voltage::test_rom::synthetic_pascal_clock_rom();
            rom[0x218..0x21c].copy_from_slice(&0x0400u32.to_le_bytes());
            // FreqCtrl table: ver=0x10, hsz=6, esz=stride, cnt=1, period=0x000a.
            rom[0x400..0x406].copy_from_slice(&[0x10, 6, stride, 1, 0x0a, 0x00]);
            let rec = 0x406usize;
            rom[rec] = 1; // PI controller
            rom[rec + 1] = 0; // GPC domain
            rom[rec + 2] = 3; // GPC0 controller ID
            rom[rec + 3] = 1; // freq mode
            rom[rec + 5] = 1; // poison
            rom[rec + 0x1a] = 0x4c;
            if usize::from(stride) >= 42 {
                rom[rec + 0x22] = extra_22;
                rom[rec + 0x26] = extra_26;
            }
            rom
        };

        let rom34 = make_rom(34, 0, 0);
        let domains34 = ClockDomains::from_rom(&rom34).unwrap();
        let mut out34 = [0u8; GROUP_BYTES];
        assert_eq!(serialize_group(&rom34, &domains34, &mut out34), Ok(()));
        assert_eq!(out34[HEADER_BYTES], 1);
        assert_eq!(out34[HEADER_BYTES + 5], 3);
        assert_eq!(out34[HEADER_BYTES + 0xc], 0x4c);
        assert_eq!(out34[HEADER_BYTES + 0x3a], 0);
        assert_eq!(out34[HEADER_BYTES + 0x3e], 0);

        let rom42 = make_rom(42, 0x12, 0x34);
        let domains42 = ClockDomains::from_rom(&rom42).unwrap();
        let mut out42 = [0u8; GROUP_BYTES];
        assert_eq!(serialize_group(&rom42, &domains42, &mut out42), Ok(()));
        assert_eq!(out42[HEADER_BYTES + 0x3a], 0x12);
        assert_eq!(out42[HEADER_BYTES + 0x3e], 0x34);

        let rom36 = make_rom(36, 0, 0);
        let domains36 = ClockDomains::from_rom(&rom36).unwrap();
        let mut out36 = [0u8; GROUP_BYTES];
        assert_eq!(
            serialize_group(&rom36, &domains36, &mut out36),
            Err(NvStatus::NOT_SUPPORTED)
        );
    }
}
