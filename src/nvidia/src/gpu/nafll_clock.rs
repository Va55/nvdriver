//! Live NAFLL clock decode for pre-GSP GPUs.
//!
//! GP10x, including GP100 (`boot0` architecture `0x130`), uses a 405 MHz
//! reference divided by 32 for its FLL output (`405 MHz / 32` per NDIV step);
//! GV100 (`0x140`) uses the 7.5 MHz step. Raw request/status words come from
//! the four NAFLL domains (`GPC` `0x13_2a58`, `XBAR` `0x13_6458`, `SYS`
//! `0x13_6e58`, `NVD` `0x13_6658`).
//!
//! The raw word is the NAFLL `SW_FREQ_REQ` request, not the realized clock: on
//! GP102 at P0 it reads one NDIV step above the clock `nvidia-smi` reports
//! (`[O]` Tesla P40 `0x13_2a58` = `0x1020_07a5`, ndiv 122 -> 1 544 062 kHz).
//! On a Tesla P100 the GPC word is NDIV 32 at 405 MHz idle and NDIV 84 at
//! 1063 MHz load [O], which is the same `405 MHz / 32` step.
use super::chip_arch::BootId;

/// The highest NDIV that is taken for a clock; a word with more was not read correctly.
pub const MAX_NAFLL_NDIV: u16 = 300;

/// The 1x clock in kHz of a GP10x NAFLL multiplier: 405 MHz / 32 per step.
pub const fn gp10x_khz(ndiv: u16) -> u32 {
    ndiv as u32 * 405_000 / 32
}

/// Decode a raw NAFLL request/status word (`+0x58`) into 1x clock kHz.
pub fn decode_nafll_khz(boot0: u32, raw_reg: u32) -> Option<u32> {
    if super::bar0_poll::is_pri_fault_word(raw_reg) {
        return None;
    }
    let ndiv = (raw_reg >> 4) & 0x1ff;
    if ndiv == 0 || ndiv > u32::from(MAX_NAFLL_NDIV) {
        return None;
    }
    let boot_id = BootId::decode(boot0, 0);
    if boot_id.boot0_arch == 0x130 {
        // The VBIOS FLL table has a 405 MHz reference and MDIV 16 [D], so one step
        // of the 1x clock is 405 MHz / 32 [I].
        // `ndiv` is at most MAX_NAFLL_NDIV here.
        Some(gp10x_khz(ndiv as u16))
    } else if ndiv >= 40 {
        Some(ndiv.saturating_mul(7_500))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GP100: u32 = 0x1300_00a1;
    const GP102: u32 = 0x1320_00a1;
    const GP104: u32 = 0x1340_00a1;
    const GP106: u32 = 0x1360_00a1;
    const GP107: u32 = 0x1370_00a1;
    const GV100: u32 = 0x1400_00a1;

    #[test]
    fn decodes_gp10x_and_gv100_steps() {
        assert_eq!(decode_nafll_khz(GP102, 48 << 4), Some(607_500));
        assert_eq!(decode_nafll_khz(GP102, 118 << 4), Some(1_493_437));
        assert_eq!(decode_nafll_khz(GP102, 125 << 4), Some(1_582_031));
        assert_eq!(decode_nafll_khz(GP107, 96 << 4), Some(1_215_000));
        // GV100 keeps the 7.5 MHz step.
        assert_eq!(decode_nafll_khz(GV100, 100 << 4), Some(750_000));
    }

    #[test]
    fn p100_captured_words_decode_with_the_gp10x_step() {
        // [O] Tesla P100-PCIE-16GB (GP100) under stock 580.178.04, words read
        // while nvidia-smi ran (issue #141 capture by apollo-mg). nvidia-smi
        // showed 405 MHz at idle and 1063 MHz at load, both P0. Each raw word
        // is NDIV * 405 000 / 32.
        // Idle: 0x13_2a58 = 0x00f00204 (NDIV 32), 0x13_6458 = 0x00f003d4
        // (61), 0x13_6e58 = 0x00f00424 (66).
        assert_eq!(decode_nafll_khz(GP100, 0x00f0_0204), Some(405_000));
        assert_eq!(decode_nafll_khz(GP100, 0x00f0_03d4), Some(772_031));
        assert_eq!(decode_nafll_khz(GP100, 0x00f0_0424), Some(835_312));
        // Load: 0x13_2a58 = 0x00f00544 or 0x00f00554 (84 or 85),
        // 0x13_6458 = 0x00f00534/544/554, 0x13_6e58 = 0x00f004b4/4c4/4d4.
        assert_eq!(decode_nafll_khz(GP100, 0x00f0_0544), Some(1_063_125));
        assert_eq!(decode_nafll_khz(GP100, 0x00f0_0554), Some(1_075_781));
        assert_eq!(decode_nafll_khz(GP100, 0x00f0_0534), Some(1_050_468));
        assert_eq!(decode_nafll_khz(GP100, 0x00f0_04b4), Some(949_218));
        assert_eq!(decode_nafll_khz(GP100, 0x00f0_04c4), Some(961_875));
        assert_eq!(decode_nafll_khz(GP100, 0x00f0_04d4), Some(974_531));
    }

    #[test]
    fn rejects_bad_and_out_of_range_registers() {
        assert_eq!(decode_nafll_khz(GP102, 0 << 4), None);
        assert_eq!(decode_nafll_khz(GP102, 301 << 4), None);
        assert_eq!(decode_nafll_khz(GP102, 0xbadf_1100), None);
        assert_eq!(decode_nafll_khz(GP102, u32::MAX), None);
        assert_eq!(decode_nafll_khz(GP100, 0 << 4), None);
        assert_eq!(decode_nafll_khz(GP100, 301 << 4), None);
    }

    #[test]
    fn p106_090_idle_gpc_word_decodes_to_139_mhz() {
        // Stock P106-090 at P8 (idle): 0x13_2a58 = 0x3020_00bd -> ndiv 11.
        assert_eq!(decode_nafll_khz(GP106, 0x3020_00bd), Some(139_218));
    }

    #[test]
    fn p40_gp102_idle_and_p0_gpc_words_decode() {
        // [O] Tesla P40 (GP102) at P8 idle: 0x13_2a58 = 0x1020_02b5 -> ndiv 43.
        assert_eq!(decode_nafll_khz(GP102, 0x1020_02b5), Some(544_218));
        // [O] Tesla P40 (GP102) at P0: 0x13_2a58 = 0x1020_07a5 -> ndiv 122, one
        // NDIV step above the clock nvidia-smi reports (SW_FREQ_REQ word).
        assert_eq!(decode_nafll_khz(GP102, 0x1020_07a5), Some(1_544_062));
    }

    #[test]
    fn p4_gp104_idle_and_p0_gpc_words_decode_and_classify() {
        use crate::rmapi::gpu::GpuFacts;
        // [O] Tesla P4 (GP104, 10de:1bb3): P8 idle 442 MHz (NDIV 35 -> 442,968 kHz),
        // P0 base 885 MHz (NDIV 70), boost 1113 MHz (NDIV 88), max 1531 MHz (NDIV 121).
        let p4_p8 = decode_nafll_khz(GP104, 35 << 4).unwrap();
        let p4_boost = decode_nafll_khz(GP104, 88 << 4).unwrap();
        let p4_max = decode_nafll_khz(GP104, 121 << 4).unwrap();
        assert_eq!((p4_p8, p4_boost, p4_max), (442_968, 1_113_750, 1_531_406));
        assert_eq!(GpuFacts::p8_ceiling_khz(GP104), 936_562);
        assert_eq!(GpuFacts::pstate_index_for(false, p4_p8, GP104), 8);
        assert_eq!(GpuFacts::pstate_index_for(false, p4_boost, GP104), 0);
        assert_eq!(GpuFacts::pstate_index_for(false, p4_max, GP104), 0);
    }

    #[test]
    fn p8_p0_classification_uses_ndiv_74_ceiling_for_gp10x() {
        use crate::rmapi::gpu::GpuFacts;

        assert_eq!(GpuFacts::p8_ceiling_khz(GP102), 936_562);
        assert_eq!(GpuFacts::p8_ceiling_khz(GP107), 936_562);
        assert_eq!(GpuFacts::p8_ceiling_khz(GP100), 0);
        assert_eq!(GpuFacts::p8_ceiling_khz(GV100), 555_000);

        // [E] idle desktop GP107 in P8: GP107 SW_FREQ_REQ ndiv 48 -> 607.5 MHz.
        let gp107_idle = decode_nafll_khz(GP107, 48 << 4).unwrap();
        assert_eq!(gp107_idle, 607_500);
        assert_eq!(GpuFacts::pstate_index_for(false, gp107_idle, GP107), 8);

        // [O] Tesla P40 P8 ndiv 43 stays P8, P0 ndiv 122 is P0.
        let p40_p8 = decode_nafll_khz(GP102, 0x1020_02b5).unwrap();
        assert_eq!(GpuFacts::pstate_index_for(false, p40_p8, GP102), 8);
        let p40_p0 = decode_nafll_khz(GP102, 0x1020_07a5).unwrap();
        assert_eq!(GpuFacts::pstate_index_for(false, p40_p0, GP102), 0);

        // [O] P106-090 P8 ndiv 11 stays P8.
        let p106_p8 = decode_nafll_khz(GP106, 0x3020_00bd).unwrap();
        assert_eq!(GpuFacts::pstate_index_for(false, p106_p8, GP106), 8);

        // Non-GP10x keeps the 555 MHz cutoff (GV100 ndiv 74 = 555 MHz is P0).
        assert_eq!(GpuFacts::pstate_index_for(false, 555_000, GV100), 0);
        assert_eq!(GpuFacts::pstate_index_for(true, 1_500_000, GV100), 8);
    }

    #[test]
    fn p100_reports_p0_at_idle_and_load() {
        use crate::rmapi::gpu::GpuFacts;
        // [O] The P100 VBIOS has one performance level (P0) and nvidia-smi
        // showed P0 at 405 MHz idle and 1063 MHz load. GP100 has no P8 clock
        // ceiling, so every decoded clock stays P0, even when the idle
        // low-power flag is set.
        for low_power in [false, true] {
            for khz in [
                0, 405_000, 772_031, 835_312, 1_050_468, 1_063_125, 1_075_781,
            ] {
                assert_eq!(
                    GpuFacts::pstate_index_for(low_power, khz, GP100),
                    0,
                    "{low_power} {khz}"
                );
            }
        }
    }
}
