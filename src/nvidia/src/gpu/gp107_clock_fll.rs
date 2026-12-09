//! GP107 PMU frequency-locked loop descriptors from BIT C v2.

use super::{
    gp107_clock_domains::ClockDomains, gp107_voltage, pmu_pmgr::write_boardobjgrp_e32_header,
    rom_bit,
};
use nv_rs_abi::NvStatus;

const HEADER_BYTES: usize = 0x30;
const RECORD_BYTES: usize = 0x40;
pub const GROUP_BYTES: usize = HEADER_BYTES + 32 * RECORD_BYTES;
// GP107 _nv020616rm initializes a 450 mV LUT and uses the chip's 10 mV step.
pub const LUT_MIN_UV: u32 = 450_000;
pub const LUT_STEP_UV: u32 = 10_000;
pub const LUT_POINTS: u8 = (800_000 / LUT_STEP_UV) as u8;
const MAX_COEFFICIENT: u16 = 0x1ff;
pub const FLL_LOCK_ENABLED: u32 = 0x0001_0001;

// Inactive baselines match verbatim; active ones allow DEVINIT->PMU mode/flag shifts if ndiv and mode (1|3) stay valid.
pub fn fll_request_matches(expected: u32, actual: u32) -> bool {
    if expected == actual {
        return true;
    }
    let expected_ndiv = (expected >> 4) & 0x1ff;
    let actual_ndiv = (actual >> 4) & 0x1ff;
    let expected_mode = (expected >> 2) & 3;
    let actual_mode = (actual >> 2) & 3;
    expected_ndiv != 0
        && actual_ndiv == expected_ndiv
        && matches!(expected_mode, 1 | 3)
        && matches!(actual_mode, 1 | 3)
}

pub fn clock_state_matches(expected: &[u32; 18], observed: &[u32; 18], gp102: bool) -> bool {
    if observed[0] != expected[0] || observed[1] != expected[1] {
        return false;
    }
    let required = if gp102 { 1 } else { FLL_LOCK_ENABLED };
    let pairs = if gp102 { 8 } else { 4 };
    for index in 0..pairs {
        let ctrl_index = 2 + index * 2;
        let expected_ctrl = expected[ctrl_index];
        let actual_ctrl = observed[ctrl_index];
        if actual_ctrl != expected_ctrl {
            return false;
        }
        let expected_req = expected[ctrl_index + 1];
        let actual_req = observed[ctrl_index + 1];
        if expected_ctrl & required == required {
            if !fll_request_matches(expected_req, actual_req) {
                return false;
            }
        } else if actual_req != expected_req {
            return false;
        }
    }
    true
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
}

/// Decode a raw NAFLL request/status word (`+0x58`) into 1x clock kHz.
/// GP10x (`boot0_arch == 0x130 && boot0_impl != 0`) uses 405 MHz / 16 (2x)
/// -> 405 MHz / 32 per ndiv step (live GP102/GP107 VBIOS FLL tables;
/// `nvgpu@1ae0167 bios.h:96-114`); GP100/GV100 retain 7.5 MHz per step.
pub fn decode_nafll_khz(boot0: u32, raw_reg: u32) -> Option<u32> {
    if (raw_reg >> 20) == 0xbad || raw_reg == u32::MAX {
        return None;
    }
    let ndiv = (raw_reg >> 4) & 0x1ff;
    if !(40..=300).contains(&ndiv) {
        return None;
    }
    let boot_id = super::chip_arch::BootId::decode(boot0, 0);
    if boot_id.boot0_arch == 0x130 && boot_id.boot0_impl != 0x0 {
        Some((ndiv * 405_000) / 32)
    } else {
        Some(ndiv * 7_500)
    }
}

pub fn frequency_scale(
    group: &[u8],
    domain: u32,
    controller: Option<u8>,
) -> Result<FllScale, NvStatus> {
    if group.len() != GROUP_BYTES || group[..3] != [1, 1, 4] {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let mut scale = None;
    for row in group[HEADER_BYTES..].as_chunks::<RECORD_BYTES>().0 {
        let mask = u32::from_le_bytes([row[0x10], row[0x11], row[0x12], row[0x13]]);
        if row[0] != 1 || mask != domain || controller.is_some_and(|id| row[4] != id) {
            continue;
        }
        // Falcon 0x216d7 populates the operands read by the FLL frequency
        // converters at 0x23811 and 0x238bb.
        let reference_mhz = u32::from(u16::from_le_bytes([row[0xa], row[0xb]]));
        let divisor = u32::from(row[5]) * u32::from(u16::from_le_bytes([row[0xc], row[0xd]]));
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
    for (target, source) in out[offset..offset + bytes.len()].iter_mut().zip(bytes) {
        *target = core::hint::black_box(*source);
    }
}

/// Serialize the Pascal FLL controller table. Two GPCs share their
/// LUT through the first matching controller in the domain.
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
    let (header, records, stride) = gp107_voltage::table_v10(rom, clock, 0x10, 6, 15)?;
    if header.len() != 6 || stride != 15 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let max_min_freq_mhz = u16::from_le_bytes([header[4], header[5]]);
    let zero = core::hint::black_box(0);
    for byte in out.iter_mut() {
        *byte = core::hint::black_box(zero);
    }
    let mut mask = 0u32;
    let mut masters = 0u32;
    let mut skip_pldiv = 0u32;
    let mut controller_ids = 0u32;
    let mut domain_master = [u8::MAX; 32];
    let mut broadcast = [0u32; 32];
    for (index, record) in records.chunks_exact(stride).enumerate() {
        if record[0] == 0 {
            continue;
        }
        let fll_params = u16::from_le_bytes([record[7], record[8]]);
        let mdiv = (fll_params & 0x1f) as u8;
        let skip_pldiv_below_dvco_min = ((fll_params >> 5) & 1) as u8;
        if record[0] != 1
            || record[5] == u8::MAX
            || record[6] == u8::MAX
            || mdiv == 0
            || record[11..13] == [0, 0]
        {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let domain_index = record[1] & 0x1f;
        // These are the GP107 GPC2CLK, XBAR2CLK and SYS2CLK FLLs.
        if !matches!(domain_index, 0 | 1 | 3) {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let domain = domains
            .domains()
            .find(|d| d.index == domain_index)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        let id_bit = 1u32
            .checked_shl(u32::from(record[2]))
            .filter(|id| controller_ids & id == 0)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        controller_ids |= id_bit;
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
        row[5] = mdiv;
        row[6] = record[5];
        row[7] = record[6];
        write(row, 0xa, &record[11..13]);
        row[0xc] = 1;
        write(row, 0x10, &domain.api_mask.to_le_bytes());
        row[0x14] = record[3] & 3;
        row[0x16] = (record[3] >> 2) & 0xf;
        row[0x1c] = 1; // Fixed-frequency regime until firmware activation.
        write(row, 0x1e, &record[13..15]);
        row[0x20] = record[9];
        row[0x22] = record[10];
        row[0x23] = skip_pldiv_below_dvco_min;
        row[0x24] = 1;
        skip_pldiv |= u32::from(row[0x23]) << index;
    }
    if mask == 0 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    // Header dvco_1x mask: skip-PLDIV controllers that drive their DVCO alone.
    // A controller whose LUT is broadcast to slave controllers (the P40's six
    // GPC FLLs) is excluded, as is every slave. Stock P40 writes 0xc0 (SYS and
    // XBAR only) while GP107 and the 1080 Ti, with one controller per domain,
    // write the plain skip mask. No public source defines this header word, so
    // the rule is inferred from those captures only.
    let mut dvco_1x = 0u32;
    for (index, attached) in broadcast.into_iter().enumerate() {
        if attached != 0 && attached == 1 << index {
            dvco_1x |= skip_pldiv & attached;
        }
    }
    for (index, attached) in broadcast.into_iter().enumerate() {
        if attached != 0 {
            write(
                out,
                HEADER_BYTES + index * RECORD_BYTES + 0x28,
                &attached.to_le_bytes(),
            );
        }
    }
    write_boardobjgrp_e32_header(out, 4, (32 - mask.leading_zeros()) as u8, mask);
    out[1] = 1;
    write(out, 0xc, &masters.to_le_bytes());
    write(out, 0x10, &LUT_STEP_UV.to_le_bytes());
    write(out, 0x14, &LUT_MIN_UV.to_le_bytes());
    out[0x18] = LUT_POINTS;
    // `nvgpu@1ae0167` `gpmuifclk.h:248-255`: `u16 max_min_freq_mhz` follows `u8 lut_num_entries`
    // with 1-byte natural alignment padding at 0x19.
    write(out, 0x1a, &max_min_freq_mhz.to_le_bytes());
    write(out, 0x1c, &mask.to_le_bytes());
    write(out, 0x20, &dvco_1x.to_le_bytes());
    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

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
    #[ignore = "requires the board ROM and the NVIDIA FLL group"]
    fn gp107_fll_group_matches_stock() {
        let rom = std::fs::read(std::env::var("GP107_BOARD_ROM").unwrap()).unwrap();
        let captures =
            std::path::PathBuf::from(std::env::var_os("GP107_STOCK_BOARD_GROUPS").unwrap());
        let stock = std::fs::read(captures.join("group_0d_04_07ebc0.bin")).unwrap();
        let domains = ClockDomains::from_rom(&rom).unwrap();
        let mut actual = [0u8; GROUP_BYTES];
        assert_eq!(serialize_group(&rom, &domains, &mut actual), Ok(()));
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

    #[test]
    fn decode_nafll_khz_scales_gp10x_and_preserves_gp100_gv100() {
        let gp102_boot0 = 0x1320_00a1;
        let gp107_boot0 = 0x1370_00a1;
        let gp100_boot0 = 0x1300_00a1;
        let gv100_boot0 = 0x1400_00a1;

        assert_eq!(decode_nafll_khz(gp102_boot0, 48 << 4), Some(607_500));
        assert_eq!(decode_nafll_khz(gp102_boot0, 118 << 4), Some(1_493_437));
        assert_eq!(decode_nafll_khz(gp102_boot0, 125 << 4), Some(1_582_031));
        assert_eq!(decode_nafll_khz(gp107_boot0, 96 << 4), Some(1_215_000));
        assert_eq!(decode_nafll_khz(gp100_boot0, 100 << 4), Some(750_000));
        assert_eq!(decode_nafll_khz(gv100_boot0, 100 << 4), Some(750_000));

        assert_eq!(decode_nafll_khz(gp102_boot0, 39 << 4), None);
        assert_eq!(decode_nafll_khz(gp102_boot0, 301 << 4), None);
        assert_eq!(decode_nafll_khz(gp102_boot0, 0xbadf_1100), None);
        assert_eq!(decode_nafll_khz(gp102_boot0, u32::MAX), None);
    }

    #[test]
    fn fll_request_matches_devinit_to_pmu_restore_and_rejects_drift() {
        // Observed GP102 DEVINIT -> first PMU restore (ndiv=0x30, mode 3 -> 1, bit 29 1 -> 0, bit 0 0 -> 1).
        assert!(fll_request_matches(0x3020_030c, 0x1020_0305));
        assert!(fll_request_matches(0x1020_0305, 0x1020_0305));
        assert!(fll_request_matches(0x3020_030c, 0x3020_030c));

        // Left-behind boosted clock (ndiv=0x7d vs 0x30) or off-by-one ndiv must fail.
        assert!(!fll_request_matches(0x3020_030c, 0x1020_07d5));
        assert!(!fll_request_matches(0x3020_030c, 0x1020_0315));

        // Invalid/disabled FLL mode (0 or 2) must fail even with matching ndiv.
        assert!(!fll_request_matches(0x3020_030c, 0x1020_0301));
        assert!(!fll_request_matches(0x3020_030c, 0x1020_0309));

        // Uninitialized baseline (ndiv=0 or non-active mode) must match verbatim.
        assert!(fll_request_matches(0x0000_0000, 0x0000_0000));
        assert!(!fll_request_matches(0x0000_0000, 0x0000_0005));
        assert!(fll_request_matches(0x0000_0300, 0x0000_0300));
        assert!(!fll_request_matches(0x0000_0300, 0x0000_0305));
    }

    #[test]
    fn clock_state_matches_preserves_gp107_strictness_and_accepts_gp102_restore() {
        let mut baseline = [0u32; 18];
        baseline[0] = 0x0000_00a0;
        baseline[1] = 0x0000_0040;
        for i in 0..8 {
            baseline[2 + i * 2] = 0x0000_0001;
            baseline[2 + i * 2 + 1] = 0x3020_030c;
        }
        let mut restored = baseline;
        for i in 0..8 {
            restored[2 + i * 2 + 1] = 0x1020_0305;
        }
        assert!(clock_state_matches(&baseline, &restored, true));

        // Any single GP102 FLL left at a higher ndiv (including GPC5 at index 7) must fail.
        let mut left_boosted = restored;
        left_boosted[2 + 7 * 2 + 1] = 0x1020_07d5;
        assert!(!clock_state_matches(&baseline, &left_boosted, true));

        // VID period or duty mismatch must fail.
        let mut bad_vid = restored;
        bad_vid[1] = 0x0000_0041;
        assert!(!clock_state_matches(&baseline, &bad_vid, true));

        // Control register mismatch must fail.
        let mut bad_ctrl = restored;
        bad_ctrl[2] = 0x0000_0000;
        assert!(!clock_state_matches(&baseline, &bad_ctrl, true));

        // GP107 requires FLL_LOCK_ENABLED (0x0001_0001) to treat a controller as active.
        let mut gp107_base = [0u32; 18];
        gp107_base[0] = 0x0000_00a0;
        gp107_base[1] = 0x0000_0040;
        for i in 0..4 {
            gp107_base[2 + i * 2] = FLL_LOCK_ENABLED;
            gp107_base[2 + i * 2 + 1] = 0x3020_030c;
        }
        let mut gp107_restored = gp107_base;
        for i in 0..4 {
            gp107_restored[2 + i * 2 + 1] = 0x1020_0305;
        }
        assert!(clock_state_matches(&gp107_base, &gp107_restored, false));

        // On GP107, if lock bit is absent at baseline, raw request must match verbatim.
        let mut gp107_unlocked = gp107_base;
        gp107_unlocked[2] = 0x0000_0001;
        let mut gp107_unlocked_restored = gp107_restored;
        gp107_unlocked_restored[2] = 0x0000_0001;
        assert!(!clock_state_matches(
            &gp107_unlocked,
            &gp107_unlocked_restored,
            false
        ));

        // On GP107, losing lock bit at teardown fails even when ndiv matches.
        let mut gp107_lost_lock = gp107_restored;
        gp107_lost_lock[2] = 0x0000_0001;
        assert!(!clock_state_matches(&gp107_base, &gp107_lost_lock, false));
    }

    fn make_fll_rom(fll_header: [u8; 6], fll_entries: &[[u8; 15]]) -> std::vec::Vec<u8> {
        let mut rom = std::vec![0u8; 0x600];
        let bit = 0x20usize;
        let hdr = &mut rom[bit..bit + 12];
        hdr.copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 1, 12, 6, 1, 0]);
        hdr[11] = 0u8.wrapping_sub(hdr.iter().fold(0u8, |sum, &b| sum.wrapping_add(b)));
        rom[bit + 12..bit + 18].copy_from_slice(&[b'C', 2, 0x14, 0, 0x50, 0]);
        // BIT 'C' +0x08 -> ClockDomains @ 0x80, +0x10 -> FLL table @ 0x120.
        rom[0x58..0x5c].copy_from_slice(&0x80u32.to_le_bytes());
        rom[0x60..0x64].copy_from_slice(&0x120u32.to_le_bytes());

        rom[0x80..0x87].copy_from_slice(&[0x10, 7, 9, 9, 2, 0xe8, 0x03]);
        for (record, (usage, first, last, master)) in
            rom[0x87..0xd8].as_chunks_mut::<9>().0.iter_mut().zip([
                (1u8, 0u8, 0u8, 0u8), // 0 GPC2
                (2, 1, 1, 0),         // 1 XBAR2
                (1, 3, 3, 0),         // 2 MCLK
                (2, 2, 2, 0),         // 3 SYS2
                (2, 4, 4, 7),         // 4
                (0, 0, 0, 0),         // 5
                (0, 0, 0, 0),         // 6
                (1, 5, 5, 0),         // 7
                (2, 4, 4, 2),         // 8
            ])
        {
            record[0] = usage;
            record[1] = first;
            record[2] = last;
            record[3] = master;
        }

        rom[0x120..0x126].copy_from_slice(&fll_header);
        for (idx, entry) in fll_entries.iter().enumerate() {
            let off = 0x126 + idx * 15;
            rom[off..off + 15].copy_from_slice(entry);
        }
        rom
    }

    #[test]
    fn p40_fll_table_serializes_max_min_freq_and_ignores_high_fll_params_bits() {
        let p40_header = [0x10, 0x06, 0x0f, 0x09, 0x40, 0x04];
        let p40_entries: [[u8; 15]; 9] = [
            [
                0x01, 0x00, 0x03, 0x29, 0x00, 0x00, 0x06, 0xf0, 0xff, 0x04, 0x00, 0x95, 0x01, 0x2a,
                0x03,
            ],
            [
                0x01, 0x00, 0x04, 0x29, 0x00, 0x01, 0x06, 0xf0, 0xff, 0x04, 0x01, 0x95, 0x01, 0x2a,
                0x03,
            ],
            [
                0x01, 0x00, 0x05, 0x29, 0x00, 0x02, 0x06, 0xf0, 0xff, 0x04, 0x02, 0x95, 0x01, 0x2a,
                0x03,
            ],
            [
                0x01, 0x00, 0x06, 0x29, 0x00, 0x03, 0x06, 0xf0, 0xff, 0x04, 0x03, 0x95, 0x01, 0x2a,
                0x03,
            ],
            [
                0x01, 0x00, 0x07, 0x29, 0x00, 0x04, 0x06, 0xf0, 0xff, 0x04, 0x04, 0x95, 0x01, 0x2a,
                0x03,
            ],
            [
                0x01, 0x00, 0x08, 0x29, 0x00, 0x05, 0x06, 0xf0, 0xff, 0x04, 0x05, 0x95, 0x01, 0x2a,
                0x03,
            ],
            [
                0x01, 0x03, 0x00, 0x29, 0x00, 0x07, 0x06, 0xf0, 0xff, 0x04, 0x06, 0x95, 0x01, 0x2a,
                0x03,
            ],
            [
                0x01, 0x01, 0x02, 0x29, 0x00, 0x07, 0x06, 0xf0, 0xff, 0x04, 0x07, 0x95, 0x01, 0x2a,
                0x03,
            ],
            [
                0x00, 0x00, 0xff, 0x00, 0x00, 0xff, 0xff, 0xe0, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00,
                0x00,
            ],
        ];
        let rom = make_fll_rom(p40_header, &p40_entries);
        let domains = ClockDomains::from_rom(&rom).unwrap();
        let mut out = [0u8; GROUP_BYTES];
        assert_eq!(serialize_group(&rom, &domains, &mut out), Ok(()));

        // Set header: E32 super (0x00..0x0c), masters (0x0c), lut params (0x10..0x19),
        // pad (0x19), max_min_freq_mhz=1088 (0x1a..0x1c), mask (0x1c), dvco_1x (0x20, 0xc0:
        // the six broadcast GPC controllers have skip_pldiv set but are not 1x).
        assert_eq!(&out[0..4], &[1, 1, 4, 0]);
        assert_eq!(u16::from_le_bytes([out[4], out[5]]), 8);
        assert_eq!(u32::from_le_bytes([out[8], out[9], out[10], out[11]]), 0xff);
        assert_eq!(
            u32::from_le_bytes([out[0x0c], out[0x0d], out[0x0e], out[0x0f]]),
            0xc1
        );
        assert_eq!(
            u32::from_le_bytes([out[0x10], out[0x11], out[0x12], out[0x13]]),
            LUT_STEP_UV
        );
        assert_eq!(
            u32::from_le_bytes([out[0x14], out[0x15], out[0x16], out[0x17]]),
            LUT_MIN_UV
        );
        assert_eq!(out[0x18], LUT_POINTS);
        assert_eq!(out[0x19], 0);
        assert_eq!(u16::from_le_bytes([out[0x1a], out[0x1b]]), 1088);
        assert_eq!(
            u32::from_le_bytes([out[0x1c], out[0x1d], out[0x1e], out[0x1f]]),
            0xff
        );
        assert_eq!(
            u32::from_le_bytes([out[0x20], out[0x21], out[0x22], out[0x23]]),
            0xc0 // stock P40: only the lone SYS (6) and XBAR (7) controllers
        );
        assert!(out[0x24..HEADER_BYTES].iter().all(|&b| b == 0));

        // Verify all 8 enabled records and that disabled entry 8 remains zeroed.
        let expected_slots: [(u8, u32, u8, u8, u32); 8] = [
            (3, 0x1000, 0, 0, 0x3f),
            (4, 0x1000, 1, 1, 0),
            (5, 0x1000, 2, 2, 0),
            (6, 0x1000, 3, 3, 0),
            (7, 0x1000, 4, 4, 0),
            (8, 0x1000, 5, 5, 0),
            (0, 0x8000, 7, 6, 0x40),
            (2, 0x4000, 7, 7, 0x80),
        ];
        for (slot, (id, dom_mask, vin_logic, ctrl_idx, broadcast)) in
            expected_slots.into_iter().enumerate()
        {
            let row =
                &out[HEADER_BYTES + slot * RECORD_BYTES..HEADER_BYTES + (slot + 1) * RECORD_BYTES];
            assert_eq!(row[0], 1);
            assert_eq!(row[4], id);
            assert_eq!(row[5], 16);
            assert_eq!(row[6], vin_logic);
            assert_eq!(row[7], 6);
            assert_eq!(u16::from_le_bytes([row[0x0a], row[0x0b]]), 405);
            assert_eq!(u16::from_le_bytes([row[0x0c], row[0x0d]]), 1);
            assert_eq!(
                u32::from_le_bytes([row[0x10], row[0x11], row[0x12], row[0x13]]),
                dom_mask
            );
            assert_eq!(row[0x14], 1);
            assert_eq!(row[0x16], 10);
            assert_eq!(row[0x1c], 1);
            assert_eq!(u16::from_le_bytes([row[0x1e], row[0x1f]]), 810);
            assert_eq!(row[0x20], 4);
            assert_eq!(row[0x22], ctrl_idx);
            assert_eq!(row[0x23], 1);
            assert_eq!(row[0x24], 1);
            assert_eq!(
                u32::from_le_bytes([row[0x28], row[0x29], row[0x2a], row[0x2b]]),
                broadcast
            );
        }
        assert!(
            out[HEADER_BYTES + 8 * RECORD_BYTES..HEADER_BYTES + 9 * RECORD_BYTES]
                .iter()
                .all(|&b| b == 0)
        );

        // Verify FLL grid scale and 20-point P40 ladder bound (2604..=3062 MHz GPC2).
        let gpc_scale = frequency_scale(&out, 0x1000, None).unwrap();
        assert_eq!(gpc_scale.reference_mhz, 405);
        assert_eq!(gpc_scale.divisor, 16);
        assert!(frequency_scale(&out, 0x4000, Some(2)) == Ok(gpc_scale));
        assert!(frequency_scale(&out, 0x8000, Some(0)) == Ok(gpc_scale));
        let mut prev = gpc_scale.round_down(2604);
        let mut points = 1usize;
        for mhz in 2605..=3062u16 {
            let rounded = gpc_scale.round_down(mhz);
            if rounded > prev {
                prev = rounded;
                points += 1;
            }
        }
        assert_eq!(points, 20);
    }

    #[test]
    fn zero_max_min_freq_matches_1080ti_and_high_fll_params_bits_do_not_change_payload() {
        let base_header = [0x10, 0x06, 0x0f, 0x03, 0x00, 0x00];
        let base_entries: [[u8; 15]; 3] = [
            [
                0x01, 0x00, 0x03, 0x29, 0x00, 0x00, 0x06, 0x30, 0x00, 0x04, 0x00, 0x95, 0x01, 0x2a,
                0x03,
            ],
            [
                0x01, 0x03, 0x00, 0x29, 0x00, 0x07, 0x06, 0x10, 0x00, 0x04, 0x06, 0x95, 0x01, 0x2a,
                0x03,
            ],
            [
                0x01, 0x01, 0x02, 0x29, 0x00, 0x07, 0x06, 0x10, 0x00, 0x04, 0x07, 0x95, 0x01, 0x2a,
                0x03,
            ],
        ];
        let rom_zero = make_fll_rom(base_header, &base_entries);
        let domains_zero = ClockDomains::from_rom(&rom_zero).unwrap();
        let mut out_zero = [0u8; GROUP_BYTES];
        assert_eq!(
            serialize_group(&rom_zero, &domains_zero, &mut out_zero),
            Ok(())
        );
        assert_eq!(&out_zero[0x18..0x1c], &[LUT_POINTS, 0, 0, 0]);
        assert_eq!(
            u32::from_le_bytes([
                out_zero[0x20],
                out_zero[0x21],
                out_zero[0x22],
                out_zero[0x23]
            ]),
            0x01
        );

        // Setting unused fll_params bits 6..15 must keep the serialized payload byte-identical.
        let mut high_entries = base_entries;
        for entry in &mut high_entries {
            entry[7] |= 0xc0;
            entry[8] = 0xff;
        }
        let rom_high = make_fll_rom(base_header, &high_entries);
        let domains_high = ClockDomains::from_rom(&rom_high).unwrap();
        let mut out_high = [0u8; GROUP_BYTES];
        assert_eq!(
            serialize_group(&rom_high, &domains_high, &mut out_high),
            Ok(())
        );
        assert_eq!(out_zero, out_high);

        // Zero MDIV must still be rejected even when high fll_params bits are set.
        let mut zero_mdiv = base_entries;
        zero_mdiv[0][7] = 0xe0;
        zero_mdiv[0][8] = 0xff;
        let rom_bad = make_fll_rom(base_header, &zero_mdiv);
        let domains_bad = ClockDomains::from_rom(&rom_bad).unwrap();
        let mut out_bad = [0u8; GROUP_BYTES];
        assert_eq!(
            serialize_group(&rom_bad, &domains_bad, &mut out_bad),
            Err(NvStatus::NOT_SUPPORTED)
        );
    }
}
