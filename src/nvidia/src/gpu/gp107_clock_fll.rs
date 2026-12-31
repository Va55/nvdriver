//! GP107 PMU frequency-locked loop descriptors from BIT C v2.

use super::{
    gp107_clock_domains::ClockDomains, gp107_clock_vfe::ClockVfe, gp107_clock_vin, gp107_voltage,
    rom_bit,
};
use crate::le;
use nv_rs_abi::NvStatus;

const HEADER_BYTES: usize = 0x30;
const RECORD_BYTES: usize = 0x40;
pub const GROUP_BYTES: usize = HEADER_BYTES + 32 * RECORD_BYTES;
// GP107 _nv020616rm initializes a 450 mV LUT and uses the chip's 10 mV step.
pub const LUT_MIN_UV: u32 = 450_000;
pub const LUT_STEP_UV: u32 = 10_000;
pub const LUT_POINTS: u8 = (800_000 / LUT_STEP_UV) as u8;
const MAX_COEFFICIENT: u16 = 0x1ff;

/// FUSE_STATUS_OPT_GPC: one bit per physical GPC, set when it is fused off.
pub const GPC_DISABLE_FUSE: u32 = 0x2_1c1c;
/// GP107 has two physical GPCs (GP102 carries up to six, handled by `controller_present`).
pub const GPC_MASK: u32 = 0b11;

/// Whether the controller exists on this board. Controllers 3 and 4 belong to
/// physical GPC0 and GPC1; a fused-off GPC answers reads with a PRI error.
pub fn controller_present(id: u8, disabled_gpcs: u32) -> bool {
    match id {
        3..=8 => disabled_gpcs & (1 << (id - 3)) == 0,
        _ => true,
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub struct FllScale {
    reference_mhz: u32,
    divisor: u32,
}

impl FllScale {
    pub fn coefficient_mhz(self, coefficient: u16) -> u32 {
        (u64::from(coefficient) * u64::from(self.reference_mhz) / u64::from(self.divisor)) as u32
    }

    /// Largest FLL output that does not exceed the requested whole MHz.
    pub fn round_down(self, target_mhz: u16) -> u32 {
        let divisor = u64::from(self.divisor);
        let reference = u64::from(self.reference_mhz);
        let limit = (u64::from(target_mhz) + 1) * divisor;
        // Truncating the quotient permits any numerator strictly below limit.
        let coefficient = ((limit - 1) / reference).min(u64::from(MAX_COEFFICIENT));
        self.coefficient_mhz(coefficient as u16)
    }

    /// Smallest FLL output that is at least `min_mhz` whole MHz, if representable.
    pub fn round_up(self, min_mhz: u16) -> Option<u32> {
        let divisor = u64::from(self.divisor);
        let reference = u64::from(self.reference_mhz);
        let coefficient = (u64::from(min_mhz) * divisor).div_ceil(reference);
        if coefficient == 0 || coefficient > u64::from(MAX_COEFFICIENT) {
            return None;
        }
        Some(self.coefficient_mhz(coefficient as u16))
    }
}

/// Bit 0 of a GP10x FLL request word (`+0x58`), outside the mode (`[3:2]`) and
/// coefficient (`[12:4]`) fields. On a GP102 (EVGA FTW3, `#483`) the PMU firmware
/// sets it in all eight controllers while the board-object groups load, with no
/// clock transition requested, and it stays set after the PMU is reset. No CPU
/// code in 580.178.04 `nv-kernel.o_binary` reads or writes the GP10x GPC request
/// words (`0x1e0258`...), and its only `0x136458`/`0x136e58` accesses are in the
/// GV100-layout functions that also address `0x132a58` (`_nv020630rm`..
/// `_nv020637rm`, `_nv060155rm`), so stock never restores it.
pub const REQUEST_FIRMWARE_BIT: u32 = 1;

/// Whether word `index` of the pre-PMU clock snapshot reads back unchanged at
/// teardown. Layout: 0-1 VID period and duty, then one `(control & lock-enable,
/// request)` pair per FLL controller. Every bit is compared except
/// [`REQUEST_FIRMWARE_BIT`] of the request words.
pub fn clock_snapshot_word_matches(index: usize, observed: u32, baseline: u32) -> bool {
    let ignored = if index >= 2 && index % 2 == 1 {
        REQUEST_FIRMWARE_BIT
    } else {
        0
    };
    (observed ^ baseline) & !ignored == 0
}
pub fn frequency_scale(
    group: &[u8],
    domain: u32,
    controller: Option<u8>,
) -> Result<FllScale, NvStatus> {
    if group.len() != GROUP_BYTES || !le::idx::eq(&group[..3], &[1, 1, 4]) {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let slots = usize::from(le::idx::u16(group, 4));
    if slots == 0 || slots > 32 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let enabled_mask = le::idx::u32(group, 8);
    let valid_mask = if slots == 32 {
        u32::MAX
    } else {
        (1u32 << slots) - 1
    };
    if enabled_mask & !valid_mask != 0 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let mut scale = None;
    for (index, row) in group[HEADER_BYTES..]
        .as_chunks::<RECORD_BYTES>()
        .0
        .iter()
        .take(slots)
        .enumerate()
    {
        if enabled_mask & (1u32 << index) == 0 {
            continue;
        }
        let mask = le::idx::u32(row, 0x10);
        if row[0] != 1 || mask != domain || controller.is_some_and(|id| row[4] != id) {
            continue;
        }
        // Falcon 0x216d7 populates the operands read by the FLL frequency
        // converters at 0x23811 and 0x238bb.
        let reference_mhz = u32::from(le::idx::u16(row, 0xa));
        let divisor = u32::from(row[5]) * u32::from(le::idx::u16(row, 0xc));
        if reference_mhz == 0 || divisor == 0 || row[0x25] != 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let value = FllScale {
            reference_mhz,
            divisor,
        };
        if scale.is_some_and(|other| other != value) {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        scale = Some(value);
    }
    scale.ok_or(NvStatus::NOT_SUPPORTED)
}

fn write(out: &mut [u8], offset: usize, bytes: &[u8]) {
    le::idx::copy(&mut out[offset..offset + bytes.len()], bytes);
}

/// Serialize the Pascal FLL controller table. Two GPCs share their
/// LUT through the first matching controller in the domain.
pub fn serialize_group(
    rom: &[u8],
    domains: &ClockDomains<'_>,
    vfe: &ClockVfe<'_>,
    out: &mut [u8],
) -> Result<(), NvStatus> {
    serialize_group_with_policy(rom, domains, vfe, out, false)
}

/// Pascal FLL serializer admitting Tesla P40 VBIOS variations (optional SRAM ADC
/// `0xff`, 6- or 7-byte header, non-zero `record[8]`, `0xffff` absent DVCO VFE index).
pub fn serialize_group_p40(
    rom: &[u8],
    domains: &ClockDomains<'_>,
    vfe: &ClockVfe<'_>,
    out: &mut [u8],
) -> Result<(), NvStatus> {
    serialize_group_with_policy(rom, domains, vfe, out, true)
}

/// Validate a VBIOS NAFLL descriptor's `kind` byte (`record[0]`):
/// returns `Ok(false)` for disabled slots (`0`), `Ok(true)` for supported `NAFLL_10` (`1`),
/// and `Err(NOT_SUPPORTED)` for any other record type.
pub(super) fn validate_fll_record_kind(kind: u8) -> Result<bool, NvStatus> {
    match kind {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(NvStatus::NOT_SUPPORTED),
    }
}

pub(super) fn fll_table(rom: &[u8], lenient_p40: bool) -> Result<(&[u8], usize), NvStatus> {
    let clock = gp107_voltage::locate_token_v2(rom, rom_bit::BitTokenId::Clock)?;
    let (header, records, stride) = gp107_voltage::table_v10(rom, clock, 0x10, 6, 15)?;
    if (!lenient_p40 && (header.len() != 6 || !le::idx::eq(&header[4..6], &[0, 0])))
        || (lenient_p40 && !(6..=7).contains(&header.len()))
        || stride != 15
    {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    Ok((records, stride))
}

fn serialize_group_with_policy(
    rom: &[u8],
    domains: &ClockDomains<'_>,
    vfe: &ClockVfe<'_>,
    out: &mut [u8],
    lenient_p40: bool,
) -> Result<(), NvStatus> {
    if out.len() != GROUP_BYTES {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let (_, vin, vin_stride) = gp107_clock_vin::vin_table(rom)?;
    let (records, stride) = fll_table(rom, lenient_p40)?;
    le::idx::zero(out);
    let mut mask = 0u32;
    let mut masters = 0u32;
    let mut dvco_1x = 0u32;
    let mut controller_ids = 0u32;
    let mut domain_master = [u8::MAX; 32];
    let mut broadcast = [0u32; 32];
    for (index, record) in records.chunks_exact(stride).enumerate() {
        if !validate_fll_record_kind(record[0])? {
            continue;
        }
        if (!lenient_p40 && (record[8] != 0 || record[9] == u8::MAX))
            || (record[9] != u8::MAX && !vfe.has_equation(record[9]))
            || record[7] & 0x1f == 0
            || le::idx::eq(&record[11..13], &[0, 0])
        {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let _ = gp107_clock_vin::validate_fll_adc_refs(
            vin,
            vin_stride,
            record[5],
            record[6],
            lenient_p40,
        )?;
        let domain_index = record[1] & 0x1f;
        // These are the GP107 GPC2CLK, XBAR2CLK and SYS2CLK FLLs.
        if !matches!(domain_index, 0 | 1 | 3) {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let domain = domains
            .domains()
            .find(|d| d.index == domain_index)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        let _ = gp107_voltage::claim_unique_bit(&mut controller_ids, record[2])?;
        let bit = 1 << index;
        mask |= bit;
        let master = &mut domain_master[usize::from(domain_index)];
        if *master == u8::MAX {
            *master = index as u8;
            masters |= bit;
        }
        broadcast[usize::from(*master)] |= bit;

        let base = HEADER_BYTES + index * RECORD_BYTES;
        let row = &mut out[base..base + RECORD_BYTES];
        row[0] = 1;
        row[4] = record[2];
        row[5] = record[7] & 0x1f;
        row[6] = record[5];
        row[7] = record[6];
        write(row, 0xa, &record[11..13]);
        row[0xc] = 1;
        le::idx::put_u32(row, 0x10, domain.api_mask);
        row[0x14] = record[3] & 3;
        row[0x16] = (record[3] >> 2) & 0xf;
        row[0x1c] = 1; // Fixed-frequency regime until firmware activation.
        write(row, 0x1e, &record[13..15]);
        row[0x20] = record[9];
        if record[9] == u8::MAX {
            row[0x21] = u8::MAX;
        }
        row[0x22] = record[10];
        row[0x23] = (record[7] >> 5) & 1;
        row[0x24] = 1;
        dvco_1x |= u32::from(row[0x23]) << index;
    }
    gp107_voltage::finalize_e32_header(out, 4, 1, mask, NvStatus::NOT_SUPPORTED)?;
    for (index, attached) in broadcast.into_iter().enumerate() {
        if attached != 0 {
            le::idx::put_u32(out, HEADER_BYTES + index * RECORD_BYTES + 0x28, attached);
        }
    }
    le::idx::put_u32(out, 0xc, masters);
    le::idx::put_u32(out, 0x10, LUT_STEP_UV);
    le::idx::put_u32(out, 0x14, LUT_MIN_UV);
    out[0x18] = LUT_POINTS;
    le::idx::put_u32(out, 0x1c, mask);
    le::idx::put_u32(out, 0x20, dvco_1x);
    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    #[test]
    fn only_controllers_of_fused_off_gpcs_are_absent() {
        // (OPT_GPC fuse, absent controller IDs). 0b01 is a Quadro P400; GP102 has 6 GPCs (IDs 3..=8).
        for (fuse, absent) in [(0b00, &[][..]), (0b01, &[3][..]), (0b10, &[4][..])] {
            for id in [3, 4, 2, 0] {
                assert_eq!(
                    controller_present(id, fuse),
                    !absent.contains(&id),
                    "{fuse:#b} {id}"
                );
            }
        }
        for gpc in 0..6u8 {
            let fuse = 1u32 << gpc;
            let absent_id = 3 + gpc;
            for id in 0..=9u8 {
                assert_eq!(
                    controller_present(id, fuse),
                    id != absent_id,
                    "gpc={gpc} fuse={fuse:#b} id={id}"
                );
            }
        }
    }

    #[test]
    fn fll_round_down_respects_the_frequency_grid() {
        let scale = FllScale {
            reference_mhz: 405,
            divisor: 16,
        };
        assert_eq!(scale.round_down(6), 0);
        assert_eq!(scale.round_down(25), 25);
        assert_eq!(scale.round_down(50), 50);

        let scale = FllScale {
            reference_mhz: 20,
            divisor: 30,
        };
        // The first excluded coefficient (9) gives 6 MHz.
        assert_eq!(scale.round_down(5), 5);
    }

    #[test]
    fn fll_round_down_stays_within_the_readback_field() {
        let scale = FllScale {
            reference_mhz: 20,
            divisor: 10,
        };
        assert_eq!(scale.round_down(1020), 1020);
        assert_eq!(scale.round_down(1022), 1022);
        assert_eq!(scale.round_down(1024), 1022);
        assert_eq!(scale.round_down(u16::MAX), 1022);
    }

    #[test]
    fn serialize_group_p40_accepts_7byte_header_absent_sram_adc_and_dvco_sentinel() {
        let mut rom = gp107_voltage::test_rom::synthetic_pascal_clock_rom();
        // NAFLL table @ 0x400 (Clock token + 0x10): 7-byte header, 15-byte stride, 1 entry.
        rom[0x210..0x214].copy_from_slice(&0x0400u32.to_le_bytes());
        rom[0x400..0x407].copy_from_slice(&[0x10, 7, 15, 1, 0, 0, 0]);
        let rec = &mut rom[0x407..0x407 + 15];
        rec[0] = 1; // NAFLL_10
        rec[1] = 0; // GPC2CLK
        rec[2] = 0; // controller id 0
        rec[5] = 0; // logic ADC index 0
        rec[6] = 0xff; // absent SRAM ADC (P40)
        rec[7] = 1; // min freq divisor != 0
        rec[8] = 0x05; // non-zero on P40
        rec[9] = 0xff; // absent DVCO VFE sentinel
        rec[11..13].copy_from_slice(&135u16.to_le_bytes());

        let vfe_rom = gp107_voltage::test_rom::synthetic_vfe_rom(4, &[0, 2]);
        let vfe = ClockVfe::from_rom(&vfe_rom).unwrap();
        let domains = ClockDomains::from_rom(&rom).expect("synthetic ClockDomains");
        let mut out = [0u8; GROUP_BYTES];
        assert_eq!(
            serialize_group(&rom, &domains, &vfe, &mut out),
            Err(NvStatus::NOT_SUPPORTED)
        );
        serialize_group_p40(&rom, &domains, &vfe, &mut out).expect("P40 NAFLL format accepted");
        assert_eq!(out[HEADER_BYTES + 6], 0);
        assert_eq!(out[HEADER_BYTES + 7], 0xff);
        assert_eq!(out[HEADER_BYTES + 0x20], 0xff);
        assert_eq!(out[HEADER_BYTES + 0x21], 0xff);
    }

    #[test]
    fn strict_fll_rejects_each_p40_relaxation_independently_on_6byte_header() {
        let make_6byte = |sram_adc: u8, rec8: u8, dvco: u8| {
            let mut rom = gp107_voltage::test_rom::synthetic_pascal_clock_rom();
            rom[0x210..0x214].copy_from_slice(&0x0400u32.to_le_bytes());
            rom[0x400..0x406].copy_from_slice(&[0x10, 6, 15, 1, 0, 0]);
            let rec = &mut rom[0x406..0x406 + 15];
            rec[0] = 1;
            rec[1] = 0;
            rec[2] = 0;
            rec[5] = 0;
            rec[6] = sram_adc;
            rec[7] = 1;
            rec[8] = rec8;
            rec[9] = dvco;
            rec[11..13].copy_from_slice(&135u16.to_le_bytes());
            rom
        };
        let vfe_rom = gp107_voltage::test_rom::synthetic_vfe_rom(4, &[0, 2]);
        let vfe = ClockVfe::from_rom(&vfe_rom).unwrap();
        let baseline = make_6byte(0, 0, 2);
        let domains = ClockDomains::from_rom(&baseline).unwrap();
        let mut out = [0u8; GROUP_BYTES];
        assert_eq!(serialize_group(&baseline, &domains, &vfe, &mut out), Ok(()));
        // Each strict-rejected P40 field alone must fail strict and pass P40.
        for (sram, r8) in [(0xff, 0), (0, 0x05)] {
            let rom = make_6byte(sram, r8, 2);
            assert_eq!(
                serialize_group(&rom, &domains, &vfe, &mut out),
                Err(NvStatus::NOT_SUPPORTED)
            );
            assert_eq!(serialize_group_p40(&rom, &domains, &vfe, &mut out), Ok(()));
        }
        // Absent DVCO sentinel (0xff): rejected by strict path, widened to 0xffff by P40 path.
        let rom_dvco = make_6byte(0, 0, 0xff);
        assert_eq!(
            serialize_group(&rom_dvco, &domains, &vfe, &mut out),
            Err(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!(
            serialize_group_p40(&rom_dvco, &domains, &vfe, &mut out),
            Ok(())
        );
        assert_eq!(out[HEADER_BYTES + 0x20], 0xff);
        assert_eq!(out[HEADER_BYTES + 0x21], 0xff);
        // Out-of-range (0xfe) and disabled (1) DVCO VFE indices fail closed on both paths.
        for bad_dvco in [0xfeu8, 1] {
            let rom_bad = make_6byte(0, 0, bad_dvco);
            assert_eq!(
                serialize_group(&rom_bad, &domains, &vfe, &mut out),
                Err(NvStatus::NOT_SUPPORTED),
                "strict FLL must reject invalid DVCO VFE index {bad_dvco}"
            );
            assert_eq!(
                serialize_group_p40(&rom_bad, &domains, &vfe, &mut out),
                Err(NvStatus::NOT_SUPPORTED),
                "P40 FLL must reject invalid DVCO VFE index {bad_dvco}"
            );
        }
    }

    #[test]
    fn tesla_p40_joint_fll_and_vin_accepts_absent_sram_adc_and_rejects_missing_logic_adc() {
        use super::super::gp107_clock_vin;
        let mut rom = gp107_voltage::test_rom::synthetic_pascal_clock_rom();
        // P40 NAFLL table @ 0x400 (Clock token + 0x10): 7-byte header, 15-byte stride, 1 entry.
        rom[0x210..0x214].copy_from_slice(&0x0400u32.to_le_bytes());
        rom[0x400..0x407].copy_from_slice(&[0x10, 7, 15, 1, 0, 0, 0]);
        let fll_rec = &mut rom[0x407..0x407 + 15];
        fll_rec[0] = 1; // NAFLL_10
        fll_rec[1] = 0; // GPC2CLK
        fll_rec[2] = 0; // FLL ID 0
        fll_rec[5] = 0; // logic ADC index 0 (present)
        fll_rec[6] = 0xff; // SRAM ADC absent on Tesla P40
        fll_rec[7] = 1; // min freq divisor
        fll_rec[8] = 0x05;
        fll_rec[9] = 0xff; // absent DVCO VFE sentinel
        fll_rec[11..13].copy_from_slice(&135u16.to_le_bytes());

        // VIN table @ 0x480 (Clock token + 0x14): v1.0, hdr=9, rec=3, count=1.
        rom[0x214..0x218].copy_from_slice(&0x0480u32.to_le_bytes());
        rom[0x480..0x489].copy_from_slice(&[0x10, 9, 3, 1, 1, 0, 0, 0, 0]);
        rom[0x489..0x48c].copy_from_slice(&[1, 0, 0]); // type=1, rail=0, vin_id=0

        let vfe_rom = gp107_voltage::test_rom::synthetic_vfe_rom(4, &[0, 2]);
        let vfe = ClockVfe::from_rom(&vfe_rom).unwrap();
        let domains = ClockDomains::from_rom(&rom).unwrap();
        let mut fll_out = [0u8; GROUP_BYTES];
        serialize_group_p40(&rom, &domains, &vfe, &mut fll_out).expect("P40 FLL group");
        assert_eq!(fll_out[HEADER_BYTES + 6], 0);
        assert_eq!(fll_out[HEADER_BYTES + 7], 0xff);

        let fuses = gp107_clock_vin::Fuses {
            revision: 1,
            gpc0: (0x0800 << 14) | 0x0400,
            gpc1: 0,
            gpc2: 0,
            gpc3: 0,
            gpc4: 0,
            gpc5: 0,
            shared: 0,
            sram: 0,
        };
        let mut vin_out = [0u8; gp107_clock_vin::GROUP_BYTES];
        assert_eq!(
            gp107_clock_vin::serialize_group(&rom, &fuses, &mut vin_out),
            Err(NvStatus::NOT_SUPPORTED)
        );
        gp107_clock_vin::serialize_group_p40(&rom, &fuses, &mut vin_out)
            .expect("P40 VIN skips absent 0xff SRAM ADC");
        let shared = u32::from_le_bytes(vin_out[0x30 + 8..0x30 + 12].try_into().unwrap());
        assert_eq!(shared, 1);

        let check_both_invalid = |r: &[u8]| {
            let doms = ClockDomains::from_rom(r).unwrap();
            let mut fll_buf = [0u8; GROUP_BYTES];
            let mut vin_buf = [0u8; gp107_clock_vin::GROUP_BYTES];
            assert_eq!(
                serialize_group_p40(r, &doms, &vfe, &mut fll_buf),
                Err(NvStatus::INVALID_ARGUMENT)
            );
            assert_eq!(
                gp107_clock_vin::serialize_group_p40(r, &fuses, &mut vin_buf),
                Err(NvStatus::INVALID_ARGUMENT)
            );
        };

        // Mandatory logic ADC (record[5]) == 0xff must still fail closed on both paths.
        rom[0x407 + 5] = 0xff;
        check_both_invalid(&rom);

        // Out-of-range ADC index (32, beyond 32-slot VIN group) fails closed on both FLL and VIN.
        rom[0x407 + 5] = 32;
        check_both_invalid(&rom);

        // In-range disabled VIN slot (slot 1 at 0x48c with kind == 0) fails closed on both FLL and VIN.
        rom[0x483] = 2; // 2 VIN entries at 0x480: slot 0 active, slot 1 disabled (kind == 0)
        rom[0x48c..0x48f].copy_from_slice(&[0, 0, 3]);
        rom[0x407 + 5] = 1;
        check_both_invalid(&rom);
        rom[0x407 + 5] = 0;
        rom[0x407 + 6] = 1;
        check_both_invalid(&rom);

        // Positive control: enabling slot 1 (kind == 1, vin_id == 3) makes both paths succeed.
        rom[0x48c..0x48f].copy_from_slice(&[1, 0, 3]);
        let doms_ok = ClockDomains::from_rom(&rom).unwrap();
        let mut fll_ok = [0u8; GROUP_BYTES];
        let mut vin_ok = [0u8; gp107_clock_vin::GROUP_BYTES];
        assert_eq!(
            serialize_group_p40(&rom, &doms_ok, &vfe, &mut fll_ok),
            Ok(())
        );
        assert_eq!(
            gp107_clock_vin::serialize_group_p40(&rom, &fuses, &mut vin_ok),
            Ok(())
        );
        assert_eq!(
            u32::from_le_bytes(
                vin_ok[0x30 + 0x40 + 8..0x30 + 0x40 + 12]
                    .try_into()
                    .unwrap()
            ),
            1
        );
        // Unsupported VIN type ([2, 0, 3]) or unsupported rail ([1, 1, 3]) fails closed on BOTH FLL and VIN.
        for bad_vin in [[2u8, 0, 3], [1, 1, 3]] {
            rom[0x48c..0x48f].copy_from_slice(&bad_vin);
            let doms_bad = ClockDomains::from_rom(&rom).unwrap();
            let mut fll_bad = [0u8; GROUP_BYTES];
            let mut vin_bad = [0u8; gp107_clock_vin::GROUP_BYTES];
            assert_eq!(
                serialize_group_p40(&rom, &doms_bad, &vfe, &mut fll_bad),
                Err(NvStatus::NOT_SUPPORTED),
                "FLL must reject unsupported VIN record {bad_vin:?}"
            );
            assert_eq!(
                gp107_clock_vin::serialize_group_p40(&rom, &fuses, &mut vin_bad),
                Err(NvStatus::NOT_SUPPORTED),
                "VIN must reject unsupported VIN record {bad_vin:?}"
            );
        }

        // Unsupported FLL record type (record[0] == 2) fails closed on BOTH FLL and VIN
        // across both strict (6-byte header) and P40 (7-byte header) paths.
        rom[0x48c..0x48f].copy_from_slice(&[1, 0, 3]); // restore valid VIN slot 1
        rom[0x407] = 2; // unsupported FLL type 2 on P40 7-byte table
        let doms_bad_fll = ClockDomains::from_rom(&rom).unwrap();
        let mut fll_bad = [0u8; GROUP_BYTES];
        let mut vin_bad = [0u8; gp107_clock_vin::GROUP_BYTES];
        assert_eq!(
            serialize_group_p40(&rom, &doms_bad_fll, &vfe, &mut fll_bad),
            Err(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!(
            gp107_clock_vin::serialize_group_p40(&rom, &fuses, &mut vin_bad),
            Err(NvStatus::NOT_SUPPORTED)
        );
        // Strict 6-byte table with unsupported FLL type 2 also fails closed on both strict FLL and VIN.
        let mut strict_rom = gp107_voltage::test_rom::synthetic_pascal_clock_rom();
        strict_rom[0x210..0x214].copy_from_slice(&0x0400u32.to_le_bytes());
        strict_rom[0x400..0x406].copy_from_slice(&[0x10, 6, 15, 1, 0, 0]);
        let srec = &mut strict_rom[0x406..0x406 + 15];
        srec[0] = 2; // unsupported FLL type
        srec[1] = 0;
        srec[2] = 0;
        srec[5] = 0;
        srec[6] = 0;
        srec[7] = 1;
        srec[9] = 2;
        srec[11..13].copy_from_slice(&135u16.to_le_bytes());
        strict_rom[0x3b4] = 1; // match fuses.revision = 1
        let sdoms = ClockDomains::from_rom(&strict_rom).unwrap();
        assert_eq!(
            serialize_group(&strict_rom, &sdoms, &vfe, &mut fll_bad),
            Err(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!(
            gp107_clock_vin::serialize_group(&strict_rom, &fuses, &mut vin_bad),
            Err(NvStatus::NOT_SUPPORTED)
        );
    }

    #[test]
    #[ignore = "requires the board ROM and the NVIDIA FLL group"]
    fn gp107_fll_group_matches_stock() {
        let rom = std::fs::read(std::env::var("GP107_BOARD_ROM").unwrap()).unwrap();
        let captures =
            std::path::PathBuf::from(std::env::var_os("GP107_STOCK_BOARD_GROUPS").unwrap());
        let stock = std::fs::read(captures.join("group_0d_04_07ebc0.bin")).unwrap();
        let domains = ClockDomains::from_rom(&rom).unwrap();
        let vfe = ClockVfe::from_rom(&rom).unwrap();
        let mut actual = [0u8; GROUP_BYTES];
        assert_eq!(serialize_group(&rom, &domains, &vfe, &mut actual), Ok(()));
        assert_eq!(actual.len(), stock.len());
        for (offset, (actual, stock)) in actual.into_iter().zip(stock).enumerate() {
            assert_eq!(actual, stock, "FLL at {offset:#x}");
        }
        for (mask, id, coefficient, mhz) in [
            (0x1000, 3, 96, 2430),
            (0x1000, 4, 96, 2430),
            (0x4000, 2, 94, 2379),
            (0x8000, 0, 86, 2176),
        ] {
            let scale = frequency_scale(&actual, mask, Some(id)).unwrap();
            assert_eq!(scale.coefficient_mhz(coefficient), mhz);
        }
    }

    fn snapshot_matches(observed: &[u32; 18], baseline: &[u32; 18]) -> bool {
        observed
            .iter()
            .zip(baseline)
            .enumerate()
            .all(|(index, (&observed, &baseline))| {
                clock_snapshot_word_matches(index, observed, baseline)
            })
    }

    /// The GP102 snapshot the FTW3 reported in #483: VID period/duty, then eight
    /// FLL `(control & 0x0001_0001, +0x58)` pairs.
    fn ftw3_baseline() -> [u32; 18] {
        let mut words = [0x0000_0001; 18];
        words[0] = 0x0000_00a0;
        words[1] = 0x0000_0043;
        for request in words[2..].iter_mut().skip(1).step_by(2) {
            *request = 0x3020_030c;
        }
        words
    }

    #[test]
    fn clock_snapshot_accepts_the_ftw3_firmware_request_bit() {
        let baseline = ftw3_baseline();
        let mut observed = baseline;
        for request in observed[2..].iter_mut().skip(1).step_by(2) {
            *request = 0x3020_030d;
        }
        assert!(snapshot_matches(&observed, &baseline));
        // The bit is not restored by stock, so a later session's baseline may carry it.
        assert!(snapshot_matches(&baseline, &observed));
    }

    #[test]
    fn clock_snapshot_fails_closed_on_every_other_bit() {
        let baseline = ftw3_baseline();
        for index in 0..18 {
            for bit in 0..32 {
                let mut observed = baseline;
                observed[index] ^= 1 << bit;
                let expected = index >= 2 && index % 2 == 1 && bit == 0;
                assert_eq!(
                    snapshot_matches(&observed, &baseline),
                    expected,
                    "word {index} bit {bit}"
                );
                if expected {
                    continue;
                }
                // The FTW3 firmware bit on every request word does not hide a real change.
                for request in observed[2..].iter_mut().skip(1).step_by(2) {
                    *request |= REQUEST_FIRMWARE_BIT;
                }
                assert!(
                    !snapshot_matches(&observed, &baseline),
                    "word {index} bit {bit} with bit 0 set"
                );
            }
        }
    }

    #[test]
    fn frequency_scale_ignores_stale_descriptors_in_disabled_slots() {
        let mut rom = gp107_voltage::test_rom::synthetic_pascal_clock_rom();
        rom[0x210..0x214].copy_from_slice(&0x0400u32.to_le_bytes());
        rom[0x400..0x406].copy_from_slice(&[0x10, 6, 15, 1, 0, 0]);
        let rec = &mut rom[0x406..0x406 + 15];
        rec[0] = 1;
        rec[1] = 0; // GPC2CLK
        rec[2] = 0;
        rec[5] = 0;
        rec[6] = 0;
        rec[7] = 1;
        rec[9] = 2;
        rec[11..13].copy_from_slice(&135u16.to_le_bytes());
        let vfe_rom = gp107_voltage::test_rom::synthetic_vfe_rom(4, &[0, 2]);
        let vfe = ClockVfe::from_rom(&vfe_rom).unwrap();
        let domains = ClockDomains::from_rom(&rom).unwrap();
        let mut group = [0u8; GROUP_BYTES];
        serialize_group(&rom, &domains, &vfe, &mut group).unwrap();
        // Inject a conflicting type-1 GPC descriptor into disabled slot 5 (outside obj_slots and obj_mask).
        let stale = &mut group[HEADER_BYTES + 5 * RECORD_BYTES..HEADER_BYTES + 6 * RECORD_BYTES];
        stale[0] = 1;
        stale[4] = 9;
        stale[5] = 2;
        stale[0xa..0xc].copy_from_slice(&270u16.to_le_bytes());
        stale[0xc] = 1;
        stale[0x10..0x14].copy_from_slice(&0x1000u32.to_le_bytes());
        // Valid enabled slot 0 still resolves cleanly; disabled controller 9 is not found.
        let scale = frequency_scale(&group, 0x1000, None).expect("enabled slot 0 only");
        assert_eq!(scale.reference_mhz, 135);
        assert_eq!(
            frequency_scale(&group, 0x1000, Some(9)).err(),
            Some(NvStatus::NOT_SUPPORTED)
        );
        // Also place stale slot 5 INSIDE obj_slots (slots = 6) with bit 5 clear in obj_mask (1):
        // enabled_mask alone must still skip the disabled slot.
        group[4..6].copy_from_slice(&6u16.to_le_bytes());
        let scale = frequency_scale(&group, 0x1000, None).expect("enabled mask skips slot 5");
        assert_eq!(scale.reference_mhz, 135);
        assert_eq!(
            frequency_scale(&group, 0x1000, Some(9)).err(),
            Some(NvStatus::NOT_SUPPORTED)
        );
        // Full E32 slot count (slots == 32, highest index 31) must handle bit 31 cleanly without shift overflow.
        group[4..6].copy_from_slice(&32u16.to_le_bytes());
        group[8..12].copy_from_slice(&((1u32 << 31) | 1u32).to_le_bytes());
        let last_off = HEADER_BYTES + 31 * RECORD_BYTES;
        group[last_off] = 1;
        group[last_off + 4] = 31;
        group[last_off + 5] = 2;
        group[last_off + 0xa..last_off + 0xc].copy_from_slice(&135u16.to_le_bytes());
        group[last_off + 0xc] = 1;
        group[last_off + 0x10..last_off + 0x14].copy_from_slice(&0x1000u32.to_le_bytes());
        assert_eq!(
            frequency_scale(&group, 0x1000, Some(31))
                .unwrap()
                .reference_mhz,
            135
        );
        // Oversized E32 slot count (33 > 32) must be rejected even when slot 0 is valid.
        group[4..6].copy_from_slice(&33u16.to_le_bytes());
        assert_eq!(
            frequency_scale(&group, 0x1000, None).err(),
            Some(NvStatus::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn frequency_scale_rejects_enabled_mask_bits_beyond_declared_slots() {
        let mut group = [0u8; GROUP_BYTES];
        group[..3].copy_from_slice(&[1, 1, 4]);
        group[4..6].copy_from_slice(&1u16.to_le_bytes()); // 1 slot declared
        group[8..12].copy_from_slice(&0x3u32.to_le_bytes()); // bits 0 and 1 set (> 1 slot)
        let row0 = &mut group[HEADER_BYTES..HEADER_BYTES + RECORD_BYTES];
        row0[0] = 1;
        row0[5] = 1;
        row0[0xa..0xc].copy_from_slice(&135u16.to_le_bytes());
        row0[0xc..0xe].copy_from_slice(&1u16.to_le_bytes());
        row0[0x10..0x14].copy_from_slice(&0x1000u32.to_le_bytes());
        assert_eq!(
            frequency_scale(&group, 0x1000, None).err(),
            Some(NvStatus::INVALID_ARGUMENT)
        );
    }
}
