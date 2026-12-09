//! GP107 CLK frequency-controller descriptors from the VBIOS.

use super::{
    gp107_clock_domains::ClockDomains, gp107_voltage, pmu_pmgr::write_boardobjgrp_e32_header,
    rom_bit,
};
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
    if out.len() != GROUP_BYTES {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let bit = rom_bit::locate(rom, 0).map_err(|_| NvStatus::INVALID_ARGUMENT)?;
    if bit.status != NvStatus::OK {
        return Err(bit.status);
    }
    let clock = gp107_voltage::token_v2(rom, bit.offset, rom_bit::BitTokenId::Clock)?;
    // nvgpu@1ae0167 bios.h:38,969-989 defines 34-byte vbios_fct_1x_entry; GP107 uses 42-byte.
    let (header, records, stride) = gp107_voltage::table_v10(rom, clock, 0x18, 6, 34)?;
    if header.len() != 6 || !matches!(stride, 34 | 42) {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let zero = core::hint::black_box(0);
    for byte in out.iter_mut() {
        *byte = core::hint::black_box(zero);
    }
    let mut mask = 0u32;
    let mut controller_ids = 0u32;
    for (index, record) in records.chunks_exact(stride).enumerate() {
        if record[0] == 0 {
            continue;
        }
        if record[0] != 1
            || record[3] != 1
            || record[5] != 1
            || record.iter().enumerate().any(|(offset, value)| {
                *value != 0
                    && !matches!(offset, 0 | 1 | 2 | 3 | 5 | 0x1a | 0x1b | 0x22 | 0x26)
                    // 34-byte vbios_fct_1x_entry param2..param6 (bytes 6..26).
                    && !(stride == 34 && (6..26).contains(&offset))
            })
        {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let id = 1u32
            .checked_shl(u32::from(record[2]))
            .filter(|id| controller_ids & id == 0)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        controller_ids |= id;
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
        row[6] = record[3];
        for (byte, value) in row[8..12].iter_mut().zip(domain.api_mask.to_le_bytes()) {
            *byte = core::hint::black_box(value);
        }
        row[0xc] = record[0x1a];
        row[0xd] = record[0x1b];
        row[0x39] = record[5];
        if stride == 34 {
            // Stock row layout for 34-byte records (P40 capture): proportional
            // gain +0x24, integral gain/decay +0x28/+0x2c (bios.h order,
            // unconfirmed: zero on P40), voltage delta min/max +0x30/+0x34,
            // and 0xff at +0x3a/+0x3e.
            for (dst, src) in [(0x24, 6), (0x28, 10), (0x2c, 14), (0x30, 18), (0x34, 22)] {
                row[dst..dst + 4].copy_from_slice(&record[src..src + 4]);
            }
            row[0x3a] = u8::MAX;
            row[0x3e] = u8::MAX;
        } else {
            row[0x3a] = record[0x22];
            row[0x3e] = record[0x26];
        }
        mask |= 1 << index;
    }
    if mask == 0 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    write_boardobjgrp_e32_header(out, 6, (32 - mask.leading_zeros()) as u8, mask);
    out[1] = u8::MAX;
    out[0xc] = header[4];
    out[0xd] = header[5];
    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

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
            let mut rom = std::vec![0u8; 0x600];
            let bit = 0x100usize;
            rom[bit..bit + 6].copy_from_slice(b"\xff\xb8BIT\x00");
            rom[bit + 6..bit + 8].copy_from_slice(&0x0100u16.to_le_bytes());
            rom[bit + 8] = 12;
            rom[bit + 9] = 6;
            rom[bit + 10] = 1;
            let sum = rom[bit..bit + 11]
                .iter()
                .fold(0u8, |acc, &b| acc.wrapping_add(b));
            rom[bit + 11] = 0u8.wrapping_sub(sum);
            let tok = bit + 12;
            rom[tok] = b'C';
            rom[tok + 1] = 2;
            rom[tok + 2..tok + 4].copy_from_slice(&0x20u16.to_le_bytes());
            rom[tok + 4..tok + 6].copy_from_slice(&0x0200u16.to_le_bytes());
            // Clocks table @ 0x300, FreqCtrl table @ 0x400.
            rom[0x208..0x20c].copy_from_slice(&0x0300u32.to_le_bytes());
            rom[0x218..0x21c].copy_from_slice(&0x0400u32.to_le_bytes());

            // Clocks table: ver=0x10, hsz=7, esz=9, cnt=9, hal=2, sample=200ms.
            rom[0x300..0x307].copy_from_slice(&[0x10, 7, 9, 9, 2, 0xc8, 0x00]);
            let usages = [1u8, 2, 1, 2, 2, 0, 0, 1, 2];
            for (idx, usage) in usages.into_iter().enumerate() {
                let off = 0x307 + idx * 9;
                rom[off] = usage;
                if usage != 0 {
                    rom[off + 1] = 0;
                    rom[off + 2] = 1;
                }
            }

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
        assert_eq!(out34[HEADER_BYTES + 0x3a], 0xff);
        assert_eq!(out34[HEADER_BYTES + 0x3e], 0xff);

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

    #[test]
    fn freq_controller_34_byte_record_forwards_pi_gains_and_voltage_deltas() {
        let build = |tweak: &dyn Fn(&mut [u8])| {
            let mut rom = std::vec![0u8; 0x600];
            let bit = 0x100usize;
            rom[bit..bit + 6].copy_from_slice(b"\xff\xb8BIT\x00");
            rom[bit + 6..bit + 8].copy_from_slice(&0x0100u16.to_le_bytes());
            rom[bit + 8] = 12;
            rom[bit + 9] = 6;
            rom[bit + 10] = 1;
            let sum = rom[bit..bit + 11]
                .iter()
                .fold(0u8, |a, &b| a.wrapping_add(b));
            rom[bit + 11] = 0u8.wrapping_sub(sum);
            let tok = bit + 12;
            rom[tok] = b'C';
            rom[tok + 1] = 2;
            rom[tok + 2..tok + 4].copy_from_slice(&0x20u16.to_le_bytes());
            rom[tok + 4..tok + 6].copy_from_slice(&0x0200u16.to_le_bytes());
            rom[0x208..0x20c].copy_from_slice(&0x0300u32.to_le_bytes());
            rom[0x218..0x21c].copy_from_slice(&0x0400u32.to_le_bytes());
            rom[0x300..0x307].copy_from_slice(&[0x10, 7, 9, 9, 2, 0xc8, 0x00]);
            let usages = [1u8, 2, 1, 2, 2, 0, 0, 1, 2];
            for (idx, usage) in usages.into_iter().enumerate() {
                let off = 0x307 + idx * 9;
                rom[off] = usage;
                if usage != 0 {
                    rom[off + 2] = 1;
                }
            }
            rom[0x400..0x406].copy_from_slice(&[0x10, 6, 34, 1, 0x0a, 0x00]);
            let rec = &mut rom[0x406..0x406 + 34];
            rec[..6].copy_from_slice(&[1, 0, 3, 1, 0, 1]);
            rec[0x1a] = 0x4c;
            rec[6..10].copy_from_slice(&0x000f7000u32.to_le_bytes());
            rec[18..22].copy_from_slice(&0xfffe7960u32.to_le_bytes());
            rec[22..26].copy_from_slice(&0x000186a0u32.to_le_bytes());
            tweak(rec);
            rom
        };
        let run = |rom: &[u8]| {
            let domains = ClockDomains::from_rom(rom).unwrap();
            let mut out = [0u8; GROUP_BYTES];
            let status = serialize_group(rom, &domains, &mut out);
            (status, out)
        };
        let (status, out) = run(&build(&|_| {}));
        assert_eq!(status, Ok(()));
        let row = &out[HEADER_BYTES..HEADER_BYTES + RECORD_BYTES];
        assert_eq!(row[0x24..0x28], 0x000f7000u32.to_le_bytes());
        assert_eq!(row[0x28..0x2c], [0; 4]);
        assert_eq!(row[0x2c..0x30], [0; 4]);
        assert_eq!(row[0x30..0x34], 0xfffe7960u32.to_le_bytes());
        assert_eq!(row[0x34..0x38], 0x000186a0u32.to_le_bytes());
        assert_eq!(row[0x3a], 0xff);
        assert_eq!(row[0x3e], 0xff);
        // Integral gain/decay forward to +0x28/+0x2c.
        let (status, out) = run(&build(&|r| {
            r[10..14].copy_from_slice(&1u32.to_le_bytes());
            r[14..18].copy_from_slice(&2u32.to_le_bytes());
        }));
        assert_eq!(status, Ok(()));
        let row = &out[HEADER_BYTES..HEADER_BYTES + RECORD_BYTES];
        assert_eq!(row[0x28..0x2c], 1u32.to_le_bytes());
        assert_eq!(row[0x2c..0x30], 2u32.to_le_bytes());
        // Unknown non-zero bytes are still refused.
        let (status, _) = run(&build(&|r| r[4] = 1));
        assert_eq!(status, Err(NvStatus::NOT_SUPPORTED));
        let (status, _) = run(&build(&|r| r[0x1c] = 1));
        assert_eq!(status, Err(NvStatus::NOT_SUPPORTED));
        let (status, _) = run(&build(&|r| r[0x20] = 1));
        assert_eq!(status, Err(NvStatus::NOT_SUPPORTED));
    }

    #[test]
    #[ignore = "requires the P40 board ROM (P40_BOARD_ROM); captures default to captures/p40-stock-groups"]
    fn p40_frequency_controllers_match_stock() {
        let Some(rom_path) = std::env::var_os("P40_BOARD_ROM") else {
            std::eprintln!("skipping: P40_BOARD_ROM not set");
            return;
        };
        let captures = std::env::var_os("P40_STOCK_BOARD_GROUPS")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../captures/p40-stock-groups")
            });
        let rom = std::fs::read(rom_path).unwrap();
        let stock = std::fs::read(captures.join("group_0d_06_07cfa0.bin")).unwrap();
        let domains = ClockDomains::from_rom(&rom).unwrap();
        let mut actual = [0u8; GROUP_BYTES];
        assert_eq!(serialize_group(&rom, &domains, &mut actual), Ok(()));
        assert_eq!(actual.len(), stock.len());
        for (offset, (actual, stock)) in actual.into_iter().zip(stock).enumerate() {
            assert_eq!(actual, stock, "Controller at {offset:#x}");
        }
    }
}
