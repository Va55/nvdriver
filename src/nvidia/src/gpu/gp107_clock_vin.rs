//! GP107 CLK VIN group. The voltage-sense calibration comes from the
//! VBIOS and the matching on-board fuse revision.

use super::{gp107_clock_fll, gp107_voltage, rom_bit};
use crate::le;
use nv_rs_abi::NvStatus;

const HEADER_BYTES: usize = 0x30;
const RECORD_BYTES: usize = 0x40;
pub const GROUP_BYTES: usize = HEADER_BYTES + 32 * RECORD_BYTES;

/// The read-only Pascal VIN fuse words, captured under the card's lease.
pub struct Fuses {
    pub revision: u32,
    pub gpc0: u32,
    pub gpc1: u32,
    pub gpc2: u32,
    pub gpc3: u32,
    pub gpc4: u32,
    pub gpc5: u32,
    pub shared: u32,
    pub sram: u32,
}

impl Fuses {
    fn calibration(&self, id: u8) -> Result<(u32, u32), NvStatus> {
        // nvgpu@1ae0167 ctrlclkavfs.h:30-40, fuse_gp106.c:63-99.
        let delta = match id {
            0 => self.shared,
            3 => 0,
            4 => self.gpc1,
            5 => self.gpc2,
            6 => self.gpc3,
            7 => self.gpc4,
            8 => self.gpc5,
            10 => self.sram,
            _ => return Err(NvStatus::NOT_SUPPORTED),
        };
        if super::gr_golden::is_pri_error(self.gpc0) || super::gr_golden::is_pri_error(delta) {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let slope = (self.gpc0 & 0x3fff) * 1000 / 1024;
        let intercept = ((self.gpc0 >> 14) & 0x3fff) * 250;
        let slope_delta = (delta & 0x7ff) * 1000 / 1024;
        let intercept_delta = if id == 10 {
            ((delta >> 12) & 0x3ff) * 500
        } else {
            ((delta >> 12) & 0x3ff) * 250
        };
        let apply = |base: u32, amount: u32, negative: bool| {
            (if negative {
                base.checked_sub(amount)
            } else {
                base.checked_add(amount)
            })
            .filter(|value| *value != 0)
            .ok_or(NvStatus::INVALID_ARGUMENT)
        };
        Ok((
            apply(slope, slope_delta, delta & (1 << 11) != 0)?,
            apply(intercept, intercept_delta, delta & (1 << 22) != 0)?,
        ))
    }
}

/// Serialize the board's VIN sensors and the FLL sharing masks. The
/// supported version uses calibrated logic-rail VIN sensors and a
/// single FLL descriptor table. Unsupported revisions fail before use.
pub fn serialize_group(rom: &[u8], fuses: &Fuses, out: &mut [u8]) -> Result<(), NvStatus> {
    serialize_group_with_policy(rom, fuses, out, false)
}

/// Pascal VIN serializer admitting Tesla P40 boards with an absent SRAM ADC (`record[6] == 0xff`).
pub fn serialize_group_p40(rom: &[u8], fuses: &Fuses, out: &mut [u8]) -> Result<(), NvStatus> {
    serialize_group_with_policy(rom, fuses, out, true)
}

pub(super) fn vin_table(rom: &[u8]) -> Result<(&[u8], &[u8], usize), NvStatus> {
    let clock = gp107_voltage::locate_token_v2(rom, rom_bit::BitTokenId::Clock)?;
    let (header, vin, stride) = gp107_voltage::table_v10(rom, clock, 0x14, 9, 3)?;
    if stride != 3 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    Ok((header, vin, stride))
}

/// Validate a FLL descriptor's logic and optional SRAM ADC indices against the board's VIN table.
///
/// `logic_adc` (`record[5]`) is mandatory and must address an active VIN slot (`kind != 0`).
/// `sram_adc` (`record[6]`) may be `0xff` only under `lenient_p40` (single-rail Tesla P40);
/// any other value must likewise address an active VIN slot.
fn is_supported_vin_record(record: &[u8]) -> bool {
    record.len() >= 2 && record[0] == 1 && record[1] == 0
}

pub(super) fn validate_fll_adc_refs(
    vin: &[u8],
    vin_stride: usize,
    logic_adc: u8,
    sram_adc: u8,
    lenient_p40: bool,
) -> Result<(usize, Option<usize>), NvStatus> {
    let check_slot = |idx: u8| -> Result<usize, NvStatus> {
        let slot = usize::from(idx);
        let off = slot
            .checked_mul(vin_stride)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        let Some(record) = vin.get(off..off.saturating_add(vin_stride)) else {
            return Err(NvStatus::INVALID_ARGUMENT);
        };
        if record[0] == 0 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        if !is_supported_vin_record(record) {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        Ok(slot)
    };
    let logic = check_slot(logic_adc)?;
    let sram = if sram_adc == u8::MAX {
        if !lenient_p40 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        None
    } else {
        Some(check_slot(sram_adc)?)
    };
    Ok((logic, sram))
}

fn serialize_group_with_policy(
    rom: &[u8],
    fuses: &Fuses,
    out: &mut [u8],
    lenient_p40: bool,
) -> Result<(), NvStatus> {
    if out.len() != GROUP_BYTES || super::gr_golden::is_pri_error(fuses.revision) {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let (vin_header, vin, vin_stride) = vin_table(rom)?;
    let (fll, fll_stride) = gp107_clock_fll::fll_table(rom, lenient_p40)?;
    // Match the full 3-bit [2:0] ADC calibration fuse revision against VBIOS header bits [2:0]
    // (consistent with _nv019800rm on 0x02_164c in gv100_adc_fuses.rs).
    if u32::from(vin_header[4] & 7) != fuses.revision & 7 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    le::idx::zero(out);
    let mut shared = [0u32; 32];
    let mut fll_ids = 0u32;
    for record in fll.chunks_exact(fll_stride) {
        if !gp107_clock_fll::validate_fll_record_kind(record[0])? {
            continue;
        }
        let bit = gp107_voltage::claim_unique_bit(&mut fll_ids, record[2])?;
        let (logic_slot, sram_slot) =
            validate_fll_adc_refs(vin, vin_stride, record[5], record[6], lenient_p40)?;
        shared[logic_slot] |= bit;
        if let Some(sram) = sram_slot {
            shared[sram] |= bit;
        }
    }
    let mut vin_ids = 0u32;
    let mut mask = 0u32;
    for (index, record) in vin.chunks_exact(vin_stride).enumerate() {
        if record[0] == 0 {
            continue;
        }
        if !is_supported_vin_record(record) {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let _ = gp107_voltage::claim_unique_bit(&mut vin_ids, record[2])?;
        let (slope, intercept) = fuses.calibration(record[2])?;
        let start = HEADER_BYTES + index * RECORD_BYTES;
        let row = &mut out[start..start + RECORD_BYTES];
        row[0] = 1;
        row[4] = record[2];
        row[7] = 1;
        le::idx::put_u32(row, 8, shared[index]);
        le::idx::put_u32(row, 0x18, slope);
        le::idx::put_u32(row, 0x1c, intercept);
        mask |= 1 << index;
    }
    gp107_voltage::finalize_e32_header(out, 3, 3, mask, NvStatus::NOT_SUPPORTED)?;
    out[0xc] = (vin_header[4] >> 3) & 1;
    out[0xd] = 1;
    le::idx::put_u32(out, 0x10, mask);
    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    #[test]
    #[ignore = "requires the board ROM, VIN fuse snapshot and a PMU capture from NVIDIA's driver"]
    fn gp107_vin_group_matches_stock() {
        let mut rom = std::fs::read(std::env::var("GP107_BOARD_ROM").unwrap()).unwrap();
        let captures =
            std::path::PathBuf::from(std::env::var_os("GP107_STOCK_BOARD_GROUPS").unwrap());
        let capture = std::fs::read(captures.join("group_0d_03_079500.bin")).unwrap();
        let fuses = Fuses {
            revision: 1,
            gpc0: 0x01a3_6747,
            gpc1: 0x0001_a835,
            gpc2: 0,
            gpc3: 0,
            gpc4: 0,
            gpc5: 0,
            shared: 0x0001_9823,
            sram: 0x0042_300a,
        };
        let mut output = [0u8; GROUP_BYTES];
        assert_eq!(serialize_group(&rom, &fuses, &mut output), Ok(()));
        assert_eq!(output.len(), capture.len());
        for (offset, (actual, stock)) in output.into_iter().zip(capture).enumerate() {
            assert_eq!(actual, stock, "VIN at {offset:#x}");
        }

        let clock = gp107_voltage::locate_token_v2(&rom, rom_bit::BitTokenId::Clock).unwrap();
        let vin = le::idx::u32(clock, 0x14) as usize;
        rom[vin + 4] = (rom[vin + 4] & !7) | 3;
        let mut fuses = Fuses {
            revision: 3,
            ..fuses
        };
        assert_eq!(serialize_group(&rom, &fuses, &mut output), Ok(()));
        fuses.revision = u32::MAX;
        assert_eq!(
            serialize_group(&rom, &fuses, &mut output),
            Err(NvStatus::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn gp102_six_gpc_vin_fuse_calibration() {
        let fuses = Fuses {
            revision: 1,
            gpc0: 0x01d3_6917,
            gpc1: 0x0000_988f,
            gpc2: 0x0046_f88f,
            gpc3: 0x0044_98ba,
            gpc4: 0x0042_0890,
            gpc5: 0x0042_5843,
            shared: 0x0044_f87b,
            sram: 0x0043_5986,
        };
        assert_eq!(fuses.calibration(3), Ok((10_272, 467_250)));
        assert_eq!(fuses.calibration(4), Ok((10_133, 469_500)));
        assert_eq!(fuses.calibration(5), Ok((10_133, 439_500)));
        assert_eq!(fuses.calibration(6), Ok((10_091, 449_000)));
        assert_eq!(fuses.calibration(7), Ok((10_132, 459_250)));
        assert_eq!(fuses.calibration(8), Ok((10_207, 458_000)));
        assert_eq!(fuses.calibration(0), Ok((10_152, 447_500)));
        assert_eq!(fuses.calibration(10), Ok((9_892, 440_750)));
        assert_eq!(fuses.calibration(9), Err(NvStatus::NOT_SUPPORTED));
    }

    #[test]
    fn vin_revision_compares_full_three_bit_field() {
        let mut rom = gp107_voltage::test_rom::synthetic_pascal_clock_rom();
        // Strict 6-byte FLL header @ 0x400 (Clock token + 0x10), 15-byte stride, 1 entry.
        rom[0x210..0x214].copy_from_slice(&0x0400u32.to_le_bytes());
        rom[0x400..0x406].copy_from_slice(&[0x10, 6, 15, 1, 0, 0]);
        let fll_rec = &mut rom[0x406..0x406 + 15];
        fll_rec[0] = 1; // NAFLL_10
        fll_rec[1] = 0; // GPC2CLK
        fll_rec[2] = 0; // FLL ID 0
        fll_rec[5] = 0; // logic ADC index 0
        fll_rec[6] = 0; // SRAM ADC index 0
        fll_rec[7] = 1;
        fll_rec[8] = 0x05;
        fll_rec[11..13].copy_from_slice(&135u16.to_le_bytes());

        // VIN v1.0 header @ 0x480 (Clock token + 0x14): header[4] bits [2:0] = rev.
        rom[0x214..0x218].copy_from_slice(&0x0480u32.to_le_bytes());
        rom[0x480..0x489].copy_from_slice(&[0x10, 9, 3, 1, 0x01, 0, 0, 0, 0]);
        rom[0x489..0x48c].copy_from_slice(&[1, 0, 3]); // kind=1, rail=0, id=3 (GPC0)

        let base_fuses = Fuses {
            revision: 1,
            gpc0: 0x01d3_6917,
            gpc1: 0,
            gpc2: 0,
            gpc3: 0,
            gpc4: 0,
            gpc5: 0,
            shared: 0,
            sram: 0,
        };
        let mut out = [0u8; GROUP_BYTES];

        // Baseline rev 1 == 1 succeeds; reserved bit 3 in fuse word is ignored (9 & 7 == 1).
        assert_eq!(serialize_group(&rom, &base_fuses, &mut out), Ok(()));
        let rev9 = Fuses {
            revision: 9,
            ..base_fuses
        };
        assert_eq!(serialize_group(&rom, &rev9, &mut out), Ok(()));

        // Bit 2 mismatch: ROM rev 1 vs fuse rev 5 must be rejected.
        let rev5 = Fuses {
            revision: 5,
            ..base_fuses
        };
        assert_eq!(
            serialize_group(&rom, &rev5, &mut out),
            Err(NvStatus::NOT_SUPPORTED)
        );

        // Bit 2 match: ROM rev 5 vs fuse rev 5 must succeed, while ROM rev 5 vs fuse rev 1 fails.
        rom[0x484] = 0x05;
        assert_eq!(serialize_group(&rom, &rev5, &mut out), Ok(()));
        assert_eq!(
            serialize_group(&rom, &base_fuses, &mut out),
            Err(NvStatus::NOT_SUPPORTED)
        );
    }
}
