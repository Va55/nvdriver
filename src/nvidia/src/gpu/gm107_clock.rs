//! Live memory clock readback for Maxwell (`GM107`–`GM206`) and GP102–GP108.
//!
//! In stock 580.178.04 `nv-kernel.o_binary`, `_nv005865rm+0x1387` (`0xb401f7`,
//! chip-tag bitmask `0x1f00_0000` = `0x18..=0x1c`) wires all five Maxwell chips
//! (`GM107`, `GM108`, `GM200`, `GM204`, `GM206`) to the same MCLK PLL register
//! lookup `_nv020507rm` (`0x132000`/`0x132004`, `0x132020`/`0x132024`).
//! `_nv012829rm` computes the clock from these registers.
//!
//! GP102, GP104, GP106, GP107 and GP108 share that crystal/reference/memory PLL block:
//! [O] on a P106-090 (`10de:1c09`, VBIOS `86.06.5B.00.0A`) under stock
//! 580.196.07 the same registers decode to `nvidia-smi`'s idle P8 `405 MHz` and
//! P0 `4006 MHz` memory reads, on a Tesla P40 (`10de:1b38`, VBIOS
//! `86.02.23.00.01`) under stock 580.178.04 to `405 MHz` in P8 and `3615 MHz`
//! in P0 (vectors in the tests below; the P40 pair was sampled through a
//! read-only BAR0 mapping and reported in #1186), and on a Tesla P4 (`10de:1bb3`,
//! VBIOS `86.04.55.00.01`) under stock 580.178.04 in a VFIO KVM guest to
//! `405 000 kHz` (`405 MHz`) on the reference route in idle P8 and
//! `2 999 700 kHz` (`2999 MHz`) on the cascaded route in P0 under CUDA load.
//! GP107 joins on the strength of a Quadro P620
//! (`10de:1cb6`, desktop GP107GL) read-only BAR0 capture in #332 (issuecomment
//! 7955698936): the same nine registers decode to `405000 kHz` on the reference
//! route and `2504988 kHz` (nvidia-smi `2504 MHz`) on the cascaded route, both
//! reproduced as vectors below. That capture is stock 580.196.07, not the
//! AGENTS.md section 1 580.178.04 baseline; the decode depends only on the
//! captured register words, which are driver-version independent. A mobile GP107M
//! (`10de:1c8c`, subsystem `1025:1260`) tuple has since been captured bare metal
//! under stock 580.178.04 (three rows in the tests below): it reads memory-source
//! `0x1373f4 = 0x12` on the cascaded route at `3 504 000 kHz`, exactly matching
//! contemporaneous nvidia-smi, and `0x1111` on the reference route at
//! `405 000 kHz`; unbound in D3cold every word reads `0xffffffff` and the decoder
//! refuses the sample. `0x1373f4 = 0` was never observed on this board, so the
//! route-0 refusal is pinned only as a labelled-synthetic guard test. One of the
//! three captured rows decodes to `2 504 988 kHz` while nvidia-smi reported
//! 3504 MHz; its words are published untouched and that mismatch stays unresolved.
//! GP108 joins on the strength of an MSI GeForce GT 1030 DDR4 (`10de:1d01`,
//! `BOOT_0 = 0x1380_00a1`) sampled bare metal under stock 580.178.04 (vectors in
//! the tests below): both idle P8 (`405 000 kHz`) and CUDA-load P0 (`1 050 000 kHz`)
//! run on the fractional reference route (`0x1373f4 = 0x11`, 27 MHz crystal).

use super::legacy_hal::chip::ChipId;

/// Chips whose pre-GSP live memory clock is read through the crystal-fed PLL
/// registers decoded by [`live_mclk_khz`].
pub const fn uses_pll_mclk_readback(chip: ChipId) -> bool {
    matches!(
        chip,
        ChipId::Gm107
            | ChipId::Gm108
            | ChipId::Gm200
            | ChipId::Gm204
            | ChipId::Gm206
            | ChipId::Gp102
            | ChipId::Gp104
            | ChipId::Gp106
            | ChipId::Gp107
            | ChipId::Gp108
    )
}

const CRYSTAL_STRAP: u32 = 0x10_1000;
const MEMORY_SOURCE: u32 = 0x13_73f4;
const REFERENCE_SOURCE: u32 = 0x13_7320;
const REFERENCE_PLL_CONTROL: u32 = 0x13_2020;
const REFERENCE_PLL_COEFF: u32 = 0x13_2024;
const REFERENCE_PLL_MODE: u32 = 0x13_202c;
const REFERENCE_PLL_FRACTION: u32 = 0x13_2030;
const MEMORY_PLL_CONTROL: u32 = 0x13_2000;
const MEMORY_PLL_COEFF: u32 = 0x13_2004;
const PLL_ENABLED_LOCKED: u32 = 0x0002_0001;
const FRACTION_SCALE: i32 = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryClockRoute {
    /// `MEMORY_SOURCE[3:0] == 1`: MCLK is the reference PLL output.
    ReferencePll,
    /// `MEMORY_SOURCE[3:0] == 2`: the reference PLL feeds the memory PLL.
    CascadedMemoryPll,
}

/// Read-only snapshot of the crystal-fed GM107–GM206 memory clock registers.
///
/// The raw fields are the prior state observed by `_nv012829rm`; this type
/// carries no transition order, timing-table values or write policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryClockState {
    pub route: MemoryClockRoute,
    pub crystal_strap: u32,
    pub memory_source: u32,
    pub reference_source: u32,
    pub reference_pll_control: u32,
    pub reference_pll_coeff: u32,
    pub reference_pll_mode: u32,
    /// Raw fraction word when `reference_pll_mode & 0x100` selects fractional mode.
    pub reference_pll_fraction: Option<u32>,
    pub memory_pll_control: Option<u32>,
    pub memory_pll_coeff: Option<u32>,
    pub crystal_khz: u32,
    pub reference_khz: u32,
    pub mclk_khz: u32,
}

/// Samples the selected memory clock route and the raw registers behind it.
/// An unreadable register, unlocked PLL, unsupported source or changed route
/// yields no sample.
pub fn live_mclk_state(mut read: impl FnMut(u32) -> Option<u32>) -> Option<MemoryClockState> {
    live_mclk_state_status(|reg| {
        read(reg).ok_or(super::telemetry_validity::ReadFailure::Unreadable)
    })
    .ok()
    .flatten()
}

/// Distinguishes unreadable BAR0 data from readable but unsupported clock routes.
pub fn live_mclk_state_status(
    mut read: impl FnMut(u32) -> Result<u32, super::telemetry_validity::ReadFailure>,
) -> Result<Option<MemoryClockState>, super::telemetry_validity::ReadFailure> {
    let mut read = |reg| {
        let value = read(reg)?;
        if super::hbm_clock::is_bus_error(value) {
            Err(super::telemetry_validity::ReadFailure::Unreadable)
        } else {
            Ok(value)
        }
    };
    let memory_source = read(MEMORY_SOURCE)?;
    let route = match memory_source & 0xf {
        1 => MemoryClockRoute::ReferencePll,
        2 => MemoryClockRoute::CascadedMemoryPll,
        _ => return Ok(None),
    };
    let reference_source = read(REFERENCE_SOURCE)?;
    if reference_source & 0x0003_0003 != 0 {
        return Ok(None);
    }
    let crystal_strap = read(CRYSTAL_STRAP)?;
    let crystal_khz = match crystal_strap & 0x0040_0040 {
        0x0000_0000 => 13_500,
        0x0000_0040 => 14_318,
        0x0040_0000 => 27_000,
        _ => 25_000,
    };

    let reference_pll_control = read(REFERENCE_PLL_CONTROL)?;
    if reference_pll_control & PLL_ENABLED_LOCKED != PLL_ENABLED_LOCKED {
        return Ok(None);
    }
    let reference_pll_coeff = read(REFERENCE_PLL_COEFF)?;
    let post_divider = ((reference_pll_coeff >> 16) & 0x3f).max(1);
    let reference_pll_mode = read(REFERENCE_PLL_MODE)?;
    let reference_pll_fraction = if reference_pll_mode & 0x100 != 0 {
        Some(read(REFERENCE_PLL_FRACTION)?)
    } else {
        None
    };
    // The reference PLL numerator combines an integer coefficient with a
    // signed fraction in units of 1/8192 and a fixed half-step offset.
    let fraction = reference_pll_fraction
        .map(|raw| i32::from((raw >> 16) as i16) + FRACTION_SCALE / 2)
        .unwrap_or(0);
    let Some(reference_khz) = pll_khz(crystal_khz, reference_pll_coeff, post_divider, fraction)
    else {
        return Ok(None);
    };
    let (memory_pll_control, memory_pll_coeff, mclk_khz) =
        if route == MemoryClockRoute::CascadedMemoryPll {
            let control = read(MEMORY_PLL_CONTROL)?;
            if control & PLL_ENABLED_LOCKED != PLL_ENABLED_LOCKED {
                return Ok(None);
            }
            let coeff = read(MEMORY_PLL_COEFF)?;
            let post_divider = if coeff & (1 << 28) != 0 {
                2
            } else {
                ((coeff >> 16) & 0x3f).max(1)
            };
            (
                Some(control),
                Some(coeff),
                match pll_khz(reference_khz, coeff, post_divider, 0) {
                    Some(khz) => khz,
                    None => return Ok(None),
                },
            )
        } else {
            (None, None, reference_khz)
        };

    // Discard a sample if the active route changed between selector reads.
    if read(MEMORY_SOURCE)? & 0xf != memory_source & 0xf {
        return Ok(None);
    }
    Ok(Some(MemoryClockState {
        route,
        crystal_strap,
        memory_source,
        reference_source,
        reference_pll_control,
        reference_pll_coeff,
        reference_pll_mode,
        reference_pll_fraction,
        memory_pll_control,
        memory_pll_coeff,
        crystal_khz,
        reference_khz,
        mclk_khz,
    }))
}

/// Returns the selected memory clock in kHz for the crystal-fed PLL routes.
/// An unreadable register, unlocked PLL or unsupported source yields no sample.
pub fn live_mclk_khz(read: impl FnMut(u32) -> Option<u32>) -> Option<u32> {
    live_mclk_state(read).map(|state| state.mclk_khz)
}

/// Live MCLK readback status: `Err` means a BAR0/bus read failed; `Ok(None)`
/// means the registers were readable but the current route was not decodable.
pub fn live_mclk_khz_status(
    read: impl FnMut(u32) -> Result<u32, super::telemetry_validity::ReadFailure>,
) -> Result<Option<u32>, super::telemetry_validity::ReadFailure> {
    live_mclk_state_status(read).map(|state| state.map(|state| state.mclk_khz))
}

fn pll_khz(input_khz: u32, coeff: u32, post_divider: u32, fraction: i32) -> Option<u32> {
    let divider = (coeff & 0xff) * post_divider;
    let multiplier = ((coeff >> 8) & 0xff) as i32 * FRACTION_SCALE + fraction;
    if divider == 0 || multiplier <= 0 {
        return None;
    }
    let khz =
        u64::from(input_khz) * multiplier as u64 / (u64::from(divider) * FRACTION_SCALE as u64);
    u32::try_from(khz).ok().filter(|&khz| khz != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GTX_750_TI_REFERENCE: [(u32, u32); 7] = [
        (CRYSTAL_STRAP, 0x8040_009a),
        (MEMORY_SOURCE, 0x1111),
        (REFERENCE_SOURCE, 0),
        (REFERENCE_PLL_CONTROL, 0x2003_0001),
        (REFERENCE_PLL_COEFF, 0x0003_2c01),
        (REFERENCE_PLL_MODE, 0x300),
        (REFERENCE_PLL_FRACTION, 0x1000_1009),
    ];

    fn sample(regs: &[(u32, u32)]) -> Option<u32> {
        live_mclk_khz(|off| regs.iter().find(|&&(reg, _)| reg == off).map(|&(_, v)| v))
    }

    fn state(regs: &[(u32, u32)]) -> Option<MemoryClockState> {
        live_mclk_state(|off| regs.iter().find(|&&(reg, _)| reg == off).map(|&(_, v)| v))
    }

    #[test]
    fn gtx_750_ti_reference_pll_route() {
        assert_eq!(sample(&GTX_750_TI_REFERENCE), Some(405_000));
    }

    #[test]
    fn gtx_750_ti_cascaded_pll_route() {
        // Stock trace carries the second PLL coefficient forward from before
        // the selector switch. There is no intervening BAR write to it.
        let regs = [
            (CRYSTAL_STRAP, 0x8040_009a),
            (MEMORY_SOURCE, 0x12),
            (REFERENCE_SOURCE, 0),
            (REFERENCE_PLL_CONTROL, 0x2003_0001),
            (REFERENCE_PLL_COEFF, 0x000e_3701),
            (REFERENCE_PLL_MODE, 0x300),
            (REFERENCE_PLL_FRACTION, 0x1000_1009),
            (MEMORY_PLL_CONTROL, 0x9803_0001),
            (MEMORY_PLL_COEFF, 0x0001_1901),
        ];
        assert_eq!(sample(&regs), Some(2_700_000));
    }

    #[test]
    fn reference_route_state_preserves_raw_registers() {
        assert_eq!(
            state(&GTX_750_TI_REFERENCE),
            Some(MemoryClockState {
                route: MemoryClockRoute::ReferencePll,
                crystal_strap: 0x8040_009a,
                memory_source: 0x1111,
                reference_source: 0,
                reference_pll_control: 0x2003_0001,
                reference_pll_coeff: 0x0003_2c01,
                reference_pll_mode: 0x300,
                reference_pll_fraction: Some(0x1000_1009),
                memory_pll_control: None,
                memory_pll_coeff: None,
                crystal_khz: 27_000,
                reference_khz: 405_000,
                mclk_khz: 405_000,
            })
        );
    }

    #[test]
    fn cascaded_route_state_preserves_raw_registers() {
        let regs = [
            (CRYSTAL_STRAP, 0x8040_009a),
            (MEMORY_SOURCE, 0x12),
            (REFERENCE_SOURCE, 0),
            (REFERENCE_PLL_CONTROL, 0x2003_0001),
            (REFERENCE_PLL_COEFF, 0x000e_3701),
            (REFERENCE_PLL_MODE, 0x300),
            (REFERENCE_PLL_FRACTION, 0x1000_1009),
            (MEMORY_PLL_CONTROL, 0x9803_0001),
            (MEMORY_PLL_COEFF, 0x0001_1901),
        ];
        assert_eq!(
            state(&regs),
            Some(MemoryClockState {
                route: MemoryClockRoute::CascadedMemoryPll,
                crystal_strap: 0x8040_009a,
                memory_source: 0x12,
                reference_source: 0,
                reference_pll_control: 0x2003_0001,
                reference_pll_coeff: 0x000e_3701,
                reference_pll_mode: 0x300,
                reference_pll_fraction: Some(0x1000_1009),
                memory_pll_control: Some(0x9803_0001),
                memory_pll_coeff: Some(0x0001_1901),
                crystal_khz: 27_000,
                reference_khz: 108_000,
                mclk_khz: 2_700_000,
            })
        );
    }

    #[test]
    fn gtx_850m_reference_pll_states() {
        // GTX 850M (10de:1391, DDR3), read with the 580.178.04 driver, where
        // `nvidia-smi` reported 405, 800 and 900 MHz in P8, P5 and P0.
        for (coeff, fraction, khz) in [
            (0x0003_2c01, 0x1000_1017, 405_000),
            (0x0002_3a01, 0x184c_000f, 800_000),
            (0x0001_2001, 0x1aab_1011, 900_001),
        ] {
            let regs = [
                (CRYSTAL_STRAP, 0x8040_00ae),
                (MEMORY_SOURCE, 0x11),
                (REFERENCE_SOURCE, 0),
                (REFERENCE_PLL_CONTROL, 0x2003_0001),
                (REFERENCE_PLL_COEFF, coeff),
                (REFERENCE_PLL_MODE, 0x300),
                (REFERENCE_PLL_FRACTION, fraction),
            ];
            assert_eq!(sample(&regs), Some(khz));
        }
    }

    #[test]
    fn gm200_gtx_980_ti_reference_pll_route() {
        // Physical MSI GeForce GTX 980 Ti (GM200, 10de:17c8 / 1462:3232, VBIOS
        // 84.00.36.00.07) read-only BAR0 snapshot at boot P8 (405 MHz MCLK in
        // VBIOS P-state Table 4.0).
        let regs = [
            (CRYSTAL_STRAP, 0x8040_008a),
            (MEMORY_SOURCE, 0x0000_0011),
            (REFERENCE_SOURCE, 0),
            (REFERENCE_PLL_CONTROL, 0x2003_0001),
            (REFERENCE_PLL_COEFF, 0x0002_1d01),
            (REFERENCE_PLL_MODE, 0x0000_0300),
            (REFERENCE_PLL_FRACTION, 0x1000_0003),
        ];
        assert_eq!(sample(&regs), Some(405_000));
    }

    /// The clocks that the executed original computes on each Maxwell chip
    /// (`tools/generate_maxwell_mclk_oracle.py`), with the 3004 and 3505 MHz PLL words of a Tesla M40.
    #[test]
    fn maxwell_clocks_match_the_original() {
        let mut clocks = 0;
        for line in include_str!("gm107_clock_vectors.txt")
            .lines()
            .filter(|line| !line.starts_with('#'))
        {
            let (words, khz) = line.split_once(" = ").unwrap();
            let mut words = words
                .split(' ')
                .map(|word| u32::from_str_radix(word, 16).unwrap());
            // Keep the fixture's stock offsets independent of the decoder.
            let regs = [
                0x13_73f4, 0x13_2020, 0x13_2024, 0x13_202c, 0x13_2030, 0x13_2000, 0x13_2004,
            ]
            .map(|reg| (reg, words.next().unwrap()));
            let read = |off| match off {
                0x10_1000 => Some(0x8040_008a),
                0x13_7320 => Some(0),
                _ => regs
                    .iter()
                    .find(|&&(reg, _)| reg == off)
                    .map(|&(_, word)| word),
            };
            let expected = khz.parse::<u32>().unwrap();
            assert_eq!(live_mclk_khz(read), Some(expected), "{line}");
            clocks += 1;
        }
        assert_eq!(clocks, 10);
    }

    // [O] P106-090 (GP106, 10de:1c09, VBIOS 86.06.5B.00.0A), stock 580.196.07
    // BAR0 reads at idle P8 (nvidia-smi: 139 MHz graphics / 405 MHz memory) and
    // while a CUDA context holds P0 (nvidia-smi memory samples 4006 MHz).
    const P106_090_STOCK_P8: [(u32, u32); 9] = [
        (CRYSTAL_STRAP, 0x0040_0080),
        (MEMORY_SOURCE, 0x1111),
        (REFERENCE_SOURCE, 0),
        (REFERENCE_PLL_CONTROL, 0x2003_0001),
        (REFERENCE_PLL_COEFF, 0x0004_3b01),
        (REFERENCE_PLL_MODE, 0x300),
        (REFERENCE_PLL_FRACTION, 0x1000_0006),
        (MEMORY_PLL_CONTROL, 0x9801_0002),
        (MEMORY_PLL_COEFF, 0x0001_0e01),
    ];
    const P106_090_STOCK_P0: [(u32, u32); 9] = [
        (CRYSTAL_STRAP, 0x0040_0080),
        (MEMORY_SOURCE, 0x12),
        (REFERENCE_SOURCE, 0),
        (REFERENCE_PLL_CONTROL, 0x2003_0001),
        (REFERENCE_PLL_COEFF, 0x0005_3401),
        (REFERENCE_PLL_MODE, 0x300),
        (REFERENCE_PLL_FRACTION, 0x1000_0004),
        (MEMORY_PLL_CONTROL, 0x9803_0001),
        (MEMORY_PLL_COEFF, 0x0001_0e01),
    ];

    #[test]
    fn p106_090_stock_idle_p8_reference_route_reports_405_mhz() {
        assert_eq!(sample(&P106_090_STOCK_P8), Some(405_000));
        assert_eq!(
            state(&P106_090_STOCK_P8),
            Some(MemoryClockState {
                route: MemoryClockRoute::ReferencePll,
                crystal_strap: 0x0040_0080,
                memory_source: 0x1111,
                reference_source: 0,
                reference_pll_control: 0x2003_0001,
                reference_pll_coeff: 0x0004_3b01,
                reference_pll_mode: 0x300,
                reference_pll_fraction: Some(0x1000_0006),
                memory_pll_control: None,
                memory_pll_coeff: None,
                crystal_khz: 27_000,
                reference_khz: 405_000,
                mclk_khz: 405_000,
            })
        );
    }

    #[test]
    fn p106_090_stock_p0_cascaded_route_reports_4006_mhz() {
        assert_eq!(sample(&P106_090_STOCK_P0), Some(4_006_800));
        assert_eq!(
            state(&P106_090_STOCK_P0),
            Some(MemoryClockState {
                route: MemoryClockRoute::CascadedMemoryPll,
                crystal_strap: 0x0040_0080,
                memory_source: 0x12,
                reference_source: 0,
                reference_pll_control: 0x2003_0001,
                reference_pll_coeff: 0x0005_3401,
                reference_pll_mode: 0x300,
                reference_pll_fraction: Some(0x1000_0004),
                memory_pll_control: Some(0x9803_0001),
                memory_pll_coeff: Some(0x0001_0e01),
                crystal_khz: 27_000,
                reference_khz: 286_200,
                mclk_khz: 4_006_800,
            })
        );
    }

    // [O] Tesla P40 (GP102, 10de:1b38, VBIOS 86.02.23.00.01), stock 580.178.04,
    // KVM passthrough, read-only BAR0 mapping, two passes per state bracketed by
    // nvidia-smi: idle P8 reported 405 MHz memory, P0 under cuBLAS SGEMM 3615 MHz.
    // Sample reported in issue #1186 (nine words read in live_mclk_state order,
    // with the closing 0x1373f4 selector re-read matching).
    const P40_STOCK_P8: [(u32, u32); 9] = [
        (CRYSTAL_STRAP, 0x0040_0080),
        (MEMORY_SOURCE, 0x1111),
        (REFERENCE_SOURCE, 0),
        (REFERENCE_PLL_CONTROL, 0x2003_0001),
        (REFERENCE_PLL_COEFF, 0x0004_3b01),
        (REFERENCE_PLL_MODE, 0x300),
        (REFERENCE_PLL_FRACTION, 0x1000_0006),
        (MEMORY_PLL_CONTROL, 0x9801_0002),
        (MEMORY_PLL_COEFF, 0x0001_0d01),
    ];
    const P40_STOCK_P0: [(u32, u32); 9] = [
        (CRYSTAL_STRAP, 0x0040_0080),
        (MEMORY_SOURCE, 0x12),
        (REFERENCE_SOURCE, 0),
        (REFERENCE_PLL_CONTROL, 0x2003_0001),
        (REFERENCE_PLL_COEFF, 0x0005_3301),
        (REFERENCE_PLL_MODE, 0x300),
        (REFERENCE_PLL_FRACTION, 0x0000_0004),
        (MEMORY_PLL_CONTROL, 0x9803_0001),
        (MEMORY_PLL_COEFF, 0x0001_0d01),
    ];

    #[test]
    fn p40_stock_idle_p8_reference_route_reports_405_mhz() {
        assert_eq!(sample(&P40_STOCK_P8), Some(405_000));
    }

    #[test]
    fn p40_stock_p0_cascaded_route_reports_3615_mhz() {
        // P0 fraction word 0x0000_0004 has a zero upper half, so the numerator
        // is integer 51 plus the fixed half-step only: 27 000 * 51.5 / 5 =
        // 278 100 kHz reference; the memory PLL multiplies by 13.
        assert_eq!(sample(&P40_STOCK_P0), Some(3_615_300));
        assert_eq!(
            state(&P40_STOCK_P0),
            Some(MemoryClockState {
                route: MemoryClockRoute::CascadedMemoryPll,
                crystal_strap: 0x0040_0080,
                memory_source: 0x12,
                reference_source: 0,
                reference_pll_control: 0x2003_0001,
                reference_pll_coeff: 0x0005_3301,
                reference_pll_mode: 0x300,
                reference_pll_fraction: Some(0x0000_0004),
                memory_pll_control: Some(0x9803_0001),
                memory_pll_coeff: Some(0x0001_0d01),
                crystal_khz: 27_000,
                reference_khz: 278_100,
                mclk_khz: 3_615_300,
            })
        );
    }

    // Mixed evidence classes, tagged per word (AGENTS.md section 1 keeps [O]
    // observed original behaviour strictly apart from [A] inferred values), from a
    // Quadro P620 (desktop GP107GL, `10de:1cb6`) read-only BAR0 capture in #332
    // issuecomment 7955698936, decoded with a Python port of live_mclk_state and
    // cross-checked against nvidia-smi.
    //
    // [O] words the capture prints: crystal strap `0x101000 = 0x00400080` (27 MHz),
    // and in its 888-of-934 stock row `0x1373f4 = 0x12`, `0x132024 = 0x00053301`,
    // `0x132030 = 0x01610004`, `0x132000 = 0x98030001`, `0x132004 = 0x00010901`; in
    // its 46-sample row `0x1373f4 = 0x1111`, `0x132024 = 0x00043b01`,
    // `0x132030 = 0x10000006`, `0x132000 = 0x98010002`.
    // [A] words the capture never prints: `0x137320`, `0x132020`, `0x13202c`. They
    // are pinned to the exact states the decoder guards demand - clean source
    // (`0x137320 = 0`, line 116), enabled+locked (`0x132020 = 0x20030001`, line 128)
    // and fractional mode (`0x13202c = 0x300`, line 134) - which is the code path
    // the capture demonstrably decoded through. `0x132000` is NOT one of them: the
    // capture prints it for both rows, and only the cascaded vector needs it, as
    // the gated (`0x132000 & 0x00020001`, line 151) but arithmetically inert memory
    // PLL control word; the reference vector does not read it at all.
    //
    // Two of the three inferred words are arithmetically inert - `pll_khz` never
    // sees `0x137320` or `0x132020`, so they can only change which branch runs.
    // `0x13202c` is not: bit 0x100 decides whether `0x132030` is read at all (line
    // 134), so the pinned `0x300` is itself an arithmetic assumption. Pin it to 0
    // and the fraction drops out, giving 398250 kHz on the reference route
    // (27000 * 59 / 4) and 2478600 kHz on the cascaded one, instead of 405000 and
    // 2504988 (both measured by running this decoder on the pinned vectors). Nothing in the capture shows which mode the board was in; 0x300
    // is assumed because the captured `0x132030` words carry a signed numerator in
    // their upper half, which is only meaningful in fractional mode, and because
    // 405 MHz is this VBIOS's own P8 memory entry. The same bit is what the
    // `reference_pll_integer_mode` test pins on the GTX 750 Ti vector above, so the
    // arithmetic sensitivity is exercised here - but on this board's word it stays
    // an assumption, not an observation.
    //
    // Cross-chip corroboration, deliberately NOT a relabel: the three words tagged
    // [A] above have since been observed directly on a different GP107 board - the
    // mobile GP107M `10de:1c8c` (subsystem `1025:1260`) bare metal under stock
    // 580.178.04, vectors further below - at exactly the pinned values
    // (`0x137320 = 0`, `0x132020 = 0x20030001`, `0x13202c = 0x300`). That is
    // independent support for the assumptions, but this P620 fixture stays [A]:
    // that capture never printed those three words.
    //
    // The 46 reference-route samples are [O] register reads, so they are genuine
    // route-1 samples and not a mis-decode: `0x1373f4 = 0x1111` is the idle P8
    // selector word also carried by the P106-090 P8 vector above, and its low
    // nibble selects `MemoryClockRoute::ReferencePll` (lines 110-111). Why
    // nvidia-smi still showed 2504 MHz is a HYPOTHESIS, not stock-proven: that it
    // publishes the committed P-state target on a <=1 Hz poll while the ~20 ms
    // capture loop caught brief reference-route windows. No 580.x REA or hardware
    // evidence backs the poll-rate claim, and the capture author records the same
    // open question, so treat this explanation as unverified.
    const P620_STOCK_REFERENCE: [(u32, u32); 7] = [
        (CRYSTAL_STRAP, 0x0040_0080),
        (MEMORY_SOURCE, 0x1111),
        (REFERENCE_SOURCE, 0),
        (REFERENCE_PLL_CONTROL, 0x2003_0001),
        (REFERENCE_PLL_COEFF, 0x0004_3b01),
        (REFERENCE_PLL_MODE, 0x300),
        (REFERENCE_PLL_FRACTION, 0x1000_0006),
    ];
    const P620_STOCK_CASCADED: [(u32, u32); 9] = [
        (CRYSTAL_STRAP, 0x0040_0080),
        (MEMORY_SOURCE, 0x12),
        (REFERENCE_SOURCE, 0),
        (REFERENCE_PLL_CONTROL, 0x2003_0001),
        (REFERENCE_PLL_COEFF, 0x0005_3301),
        (REFERENCE_PLL_MODE, 0x300),
        (REFERENCE_PLL_FRACTION, 0x0161_0004),
        (MEMORY_PLL_CONTROL, 0x9803_0001),
        (MEMORY_PLL_COEFF, 0x0001_0901),
    ];

    // [O] GeForce GTX 1050 Ti Mobile (GP107M, `10de:1c8c`, subsystem `1025:1260`,
    // VBIOS 86.07.4F.00.1D) under stock 580.178.04, captured on an Acer Aspire
    // A715-72G - bare metal, not a VFIO guest, with the Intel UHD 630 driving the
    // desktop (kernel 7.2.15-76070215-generic). The stock driver was bound at
    // runtime (`/sys/module/nvidia/version` = 580.178.04) with no display on it
    // (`nvidia-drm: Cannot find any crtc or sizes`), and the nine words were read
    // through a read-only BAR0 mapping in live_mclk_state order, two passes per
    // state bracketed by nvidia-smi, with the closing 0x1373f4 re-read matching the
    // first. Nothing below was merged across rows or edited; each row is one set of
    // words exactly as captured. Three rows are kept separate because they are three
    // genuinely different register states, not three samples of one state.
    //
    // Row A (3 captures: stock-idle, stock-p0, stock-p0b at uptime 144296.86,
    // 144302.14, 144307.27) is the parity row: the cascaded route decodes to
    // 3 504 000 kHz against a contemporaneous nvidia-smi 3504 MHz (8 of 8 samples in
    // the session), which is this board's maximum memory clock rather than an
    // intermediate bin.
    const GP107M_1C8C_STOCK_P0: [(u32, u32); 9] = [
        (CRYSTAL_STRAP, 0x0040_0080),
        (MEMORY_SOURCE, 0x12),
        (REFERENCE_SOURCE, 0),
        (REFERENCE_PLL_CONTROL, 0x2003_0001),
        (REFERENCE_PLL_COEFF, 0x0005_3601),
        (REFERENCE_PLL_MODE, 0x300),
        (REFERENCE_PLL_FRACTION, 0xf25f_1009),
        (MEMORY_PLL_CONTROL, 0x9803_0001),
        (MEMORY_PLL_COEFF, 0x0001_0c01),
    ];

    // Row B (4 captures: post-unload-t0/t3/t8/t15, bit-identical across 15.1 s) is
    // NOT a parity row and is not presented as one. The rmmod in that session failed
    // (`Module nvidia is in use by: nvidia_drm nvidia_modeset`, three nvidia* modules
    // still resident, device still in D0), so this is the stock driver still bound
    // after a CUDA burst, not a deep-idle snapshot with the driver off, and the
    // nearest nvidia-smi sample ends about 7.6 s before the first capture. It is
    // pinned anyway because the reference route with the 0x1111 selector word
    // reproduces on a second GP107 board, and because the very same nvidia-smi
    // invocation that reads 3504 MHz records 405 MHz as the session minimum (4
    // samples, max 3504, min 405, avg 1831) - so 405 000 kHz is not this decoder
    // inventing a state.
    const GP107M_1C8C_STOCK_POSTCUDA: [(u32, u32); 9] = [
        (CRYSTAL_STRAP, 0x0040_0080),
        (MEMORY_SOURCE, 0x1111),
        (REFERENCE_SOURCE, 0),
        (REFERENCE_PLL_CONTROL, 0x2003_0001),
        (REFERENCE_PLL_COEFF, 0x0004_3b01),
        (REFERENCE_PLL_MODE, 0x300),
        (REFERENCE_PLL_FRACTION, 0x1000_000f),
        (MEMORY_PLL_CONTROL, 0x9801_0002),
        (MEMORY_PLL_COEFF, 0x0001_0901),
    ];

    // Row C (1 capture: stock-idle-after at uptime 144310.35, 3.1 s after the last
    // row-A capture) is a real MISMATCH, published untouched rather than reconciled:
    // the cascaded route decodes to 2 504 988 kHz while every memory-clock sample in
    // that session says 3504 MHz. Three words genuinely changed from row A in that
    // window (0x132024, 0x132030, 0x132004), so either the board reprogrammed to a
    // ~2505 MHz state or the decode does not track what nvidia-smi reports in it; we
    // have not determined which, and we are not picking the convenient one. It is
    // also bit-identical to the P620_STOCK_CASCADED fixture above, asserted below so
    // neither row can drift without failing.
    const GP107M_1C8C_STOCK_IDLE_AFTER: [(u32, u32); 9] = [
        (CRYSTAL_STRAP, 0x0040_0080),
        (MEMORY_SOURCE, 0x12),
        (REFERENCE_SOURCE, 0),
        (REFERENCE_PLL_CONTROL, 0x2003_0001),
        (REFERENCE_PLL_COEFF, 0x0005_3301),
        (REFERENCE_PLL_MODE, 0x300),
        (REFERENCE_PLL_FRACTION, 0x0161_0004),
        (MEMORY_PLL_CONTROL, 0x9803_0001),
        (MEMORY_PLL_COEFF, 0x0001_0901),
    ];

    #[test]
    fn gp107_p620_reference_route_reports_405_mhz() {
        assert_eq!(sample(&P620_STOCK_REFERENCE), Some(405_000));
        assert_eq!(
            state(&P620_STOCK_REFERENCE),
            Some(MemoryClockState {
                route: MemoryClockRoute::ReferencePll,
                crystal_strap: 0x0040_0080,
                memory_source: 0x1111,
                reference_source: 0,
                reference_pll_control: 0x2003_0001,
                reference_pll_coeff: 0x0004_3b01,
                reference_pll_mode: 0x300,
                reference_pll_fraction: Some(0x1000_0006),
                memory_pll_control: None,
                memory_pll_coeff: None,
                crystal_khz: 27_000,
                reference_khz: 405_000,
                mclk_khz: 405_000,
            })
        );
    }

    #[test]
    fn gp107_p620_cascaded_route_reports_2505_mhz() {
        // Reference PLL 27 000 -> 278 332 kHz, then the memory PLL multiplies by 9
        // (coeff 0x00010901: numerator 9, post-divider 1) -> 2 504 988 kHz,
        // matching nvidia-smi's 2504 MHz on this board.
        assert_eq!(sample(&P620_STOCK_CASCADED), Some(2_504_988));
        assert_eq!(
            state(&P620_STOCK_CASCADED),
            Some(MemoryClockState {
                route: MemoryClockRoute::CascadedMemoryPll,
                crystal_strap: 0x0040_0080,
                memory_source: 0x12,
                reference_source: 0,
                reference_pll_control: 0x2003_0001,
                reference_pll_coeff: 0x0005_3301,
                reference_pll_mode: 0x300,
                reference_pll_fraction: Some(0x0161_0004),
                memory_pll_control: Some(0x9803_0001),
                memory_pll_coeff: Some(0x0001_0901),
                crystal_khz: 27_000,
                reference_khz: 278_332,
                mclk_khz: 2_504_988,
            })
        );
    }

    #[test]
    fn gp107m_1c8c_stock_p0_matches_nvidia_smi() {
        // Reference PLL 27 000 -> 292 000 kHz, then the memory PLL multiplies by 12
        // (coeff 0x00010c01: numerator 12, post-divider 1) -> 3 504 000 kHz, exactly
        // the contemporaneous nvidia-smi reading on this board.
        assert_eq!(sample(&GP107M_1C8C_STOCK_P0), Some(3_504_000));
        assert_eq!(
            state(&GP107M_1C8C_STOCK_P0),
            Some(MemoryClockState {
                route: MemoryClockRoute::CascadedMemoryPll,
                crystal_strap: 0x0040_0080,
                memory_source: 0x12,
                reference_source: 0,
                reference_pll_control: 0x2003_0001,
                reference_pll_coeff: 0x0005_3601,
                reference_pll_mode: 0x300,
                reference_pll_fraction: Some(0xf25f_1009),
                memory_pll_control: Some(0x9803_0001),
                memory_pll_coeff: Some(0x0001_0c01),
                crystal_khz: 27_000,
                reference_khz: 292_000,
                mclk_khz: 3_504_000,
            })
        );
    }

    #[test]
    fn gp107m_1c8c_stock_postcuda_decodes_the_reference_route() {
        // 405 000 kHz on route 1. Deliberately asserted without an nvidia-smi parity
        // claim: this row is not a clean unloaded state (see its vector comment).
        // The memory PLL words are carried because they were captured, but the
        // reference route never reads them, so the state reports them as None.
        assert_eq!(sample(&GP107M_1C8C_STOCK_POSTCUDA), Some(405_000));
        assert_eq!(
            state(&GP107M_1C8C_STOCK_POSTCUDA),
            Some(MemoryClockState {
                route: MemoryClockRoute::ReferencePll,
                crystal_strap: 0x0040_0080,
                memory_source: 0x1111,
                reference_source: 0,
                reference_pll_control: 0x2003_0001,
                reference_pll_coeff: 0x0004_3b01,
                reference_pll_mode: 0x300,
                reference_pll_fraction: Some(0x1000_000f),
                memory_pll_control: None,
                memory_pll_coeff: None,
                crystal_khz: 27_000,
                reference_khz: 405_000,
                mclk_khz: 405_000,
            })
        );
    }

    #[test]
    fn gp107m_1c8c_stock_idle_after_keeps_the_unresolved_mismatch() {
        // This row decodes to 2 504 988 kHz while nvidia-smi said 3504 MHz. Pinning
        // the mismatch means a future decode change that silently "fixes" this row
        // fails here instead of hiding the discrepancy.
        assert_eq!(sample(&GP107M_1C8C_STOCK_IDLE_AFTER), Some(2_504_988));
        // The coincidence with the desktop P620 capture is a fact worth pinning: the
        // nine words are identical, not merely similar.
        assert_eq!(GP107M_1C8C_STOCK_IDLE_AFTER, P620_STOCK_CASCADED);
    }

    #[test]
    fn gp107m_1c8c_rows_are_three_distinct_register_states() {
        // Guards the claim in the vector comments: the rows differ, so keeping them
        // separate is not duplication. Only 0x132024, 0x132030 and 0x132004 move
        // between rows A and C; row B additionally moves the selector to route 1.
        assert_ne!(GP107M_1C8C_STOCK_P0, GP107M_1C8C_STOCK_IDLE_AFTER);
        assert_ne!(GP107M_1C8C_STOCK_P0, GP107M_1C8C_STOCK_POSTCUDA);
        assert_ne!(GP107M_1C8C_STOCK_POSTCUDA, GP107M_1C8C_STOCK_IDLE_AFTER);
    }

    #[test]
    fn synthetic_route_zero_refuses_decode() {
        // SYNTHETIC, not a capture: route 0 was never observed on this GP107M board,
        // which reads 0x12 and 0x1111 under stock 580.178.04 and 0xffffffff when
        // unbound in D3cold. The guard is pinned because any selector outside
        // {1, 2} returns no sample (line 113), and the reviewer asked for the
        // 0 -> None case to be kept labelled as synthetic rather than implied.
        let mut regs = GP107M_1C8C_STOCK_P0;
        regs[1].1 = 0;
        assert_eq!(sample(&regs), None);
        assert_eq!(state(&regs), None);
    }

    #[test]
    fn gp107m_1c8c_bus_error_reads_are_refused() {
        // The unbound D3cold baseline of the same capture session: every word reads
        // 0xffffffff, which is_bus_error rejects, so no sample is offered. Row D is
        // published as a refusal, not as a decoded clock.
        let regs: [(u32, u32); 9] = [
            (CRYSTAL_STRAP, 0xffff_ffff),
            (MEMORY_SOURCE, 0xffff_ffff),
            (REFERENCE_SOURCE, 0xffff_ffff),
            (REFERENCE_PLL_CONTROL, 0xffff_ffff),
            (REFERENCE_PLL_COEFF, 0xffff_ffff),
            (REFERENCE_PLL_MODE, 0xffff_ffff),
            (REFERENCE_PLL_FRACTION, 0xffff_ffff),
            (MEMORY_PLL_CONTROL, 0xffff_ffff),
            (MEMORY_PLL_COEFF, 0xffff_ffff),
        ];
        assert_eq!(sample(&regs), None);
        assert_eq!(state(&regs), None);
    }

    // [O] Tesla P4 (GP104, 10de:1bb3, VBIOS 86.04.55.00.01), stock 580.178.04,
    // 5.15 VFIO KVM guest with persistence mode enabled, read-only BAR0 mapping,
    // two identical passes per state bracketed by nvidia-smi (with closing
    // 0x1373f4 re-read matching): idle P8 reported 405 MHz memory, P0 under CUDA
    // load reported 2999 MHz.
    const TESLA_P4_STOCK_P8: [(u32, u32); 9] = [
        (CRYSTAL_STRAP, 0x0040_0080),
        (MEMORY_SOURCE, 0x1111),
        (REFERENCE_SOURCE, 0),
        (REFERENCE_PLL_CONTROL, 0x2003_0001),
        (REFERENCE_PLL_COEFF, 0x0004_3b01),
        (REFERENCE_PLL_MODE, 0x300),
        (REFERENCE_PLL_FRACTION, 0x1000_0006),
        (MEMORY_PLL_CONTROL, 0x9801_0002),
        (MEMORY_PLL_COEFF, 0x0001_0b01),
    ];
    const TESLA_P4_STOCK_P0: [(u32, u32); 9] = [
        (CRYSTAL_STRAP, 0x0040_0080),
        (MEMORY_SOURCE, 0x12),
        (REFERENCE_SOURCE, 0),
        (REFERENCE_PLL_CONTROL, 0x2003_0001),
        (REFERENCE_PLL_COEFF, 0x0005_3201),
        (REFERENCE_PLL_MODE, 0x300),
        (REFERENCE_PLL_FRACTION, 0x0000_0004),
        (MEMORY_PLL_CONTROL, 0x9803_0001),
        (MEMORY_PLL_COEFF, 0x0001_0b01),
    ];

    #[test]
    fn tesla_p4_stock_idle_p8_reference_route_reports_405_mhz() {
        assert_eq!(sample(&TESLA_P4_STOCK_P8), Some(405_000));
        assert_eq!(
            state(&TESLA_P4_STOCK_P8),
            Some(MemoryClockState {
                route: MemoryClockRoute::ReferencePll,
                crystal_strap: 0x0040_0080,
                memory_source: 0x1111,
                reference_source: 0,
                reference_pll_control: 0x2003_0001,
                reference_pll_coeff: 0x0004_3b01,
                reference_pll_mode: 0x300,
                reference_pll_fraction: Some(0x1000_0006),
                memory_pll_control: None,
                memory_pll_coeff: None,
                crystal_khz: 27_000,
                reference_khz: 405_000,
                mclk_khz: 405_000,
            })
        );
    }

    #[test]
    fn tesla_p4_stock_p0_cascaded_route_reports_2999_mhz() {
        assert_eq!(sample(&TESLA_P4_STOCK_P0), Some(2_999_700));
        assert_eq!(
            state(&TESLA_P4_STOCK_P0),
            Some(MemoryClockState {
                route: MemoryClockRoute::CascadedMemoryPll,
                crystal_strap: 0x0040_0080,
                memory_source: 0x12,
                reference_source: 0,
                reference_pll_control: 0x2003_0001,
                reference_pll_coeff: 0x0005_3201,
                reference_pll_mode: 0x300,
                reference_pll_fraction: Some(0x0000_0004),
                memory_pll_control: Some(0x9803_0001),
                memory_pll_coeff: Some(0x0001_0b01),
                crystal_khz: 27_000,
                reference_khz: 272_700,
                mclk_khz: 2_999_700,
            })
        );
    }

    #[test]
    fn pll_readback_covers_gm10x_and_gp102_to_gp108() {
        for chip in [
            ChipId::Gm107,
            ChipId::Gm108,
            ChipId::Gm200,
            ChipId::Gm204,
            ChipId::Gm206,
            ChipId::Gp102,
            ChipId::Gp104,
            ChipId::Gp106,
            ChipId::Gp107,
            ChipId::Gp108,
        ] {
            assert!(uses_pll_mclk_readback(chip), "{chip:?}");
        }
        assert!(!uses_pll_mclk_readback(ChipId::Gp100));
    }

    #[test]
    fn gt_1030_ddr4_gp108_bare_metal_vectors() {
        // [O] MSI GeForce GT 1030 DDR4 (10de:1d01, BOOT_0 = 0x1380_00a1), stock 580.178.04.
        let idle_p8 = [
            (CRYSTAL_STRAP, 0x0040_0080),
            (MEMORY_SOURCE, 0x0000_0011),
            (REFERENCE_SOURCE, 0x0000_0000),
            (REFERENCE_PLL_CONTROL, 0x2003_0001),
            (REFERENCE_PLL_COEFF, 0x0004_3b01),
            (REFERENCE_PLL_MODE, 0x0000_0300),
            (REFERENCE_PLL_FRACTION, 0x1000_000f),
        ];
        assert_eq!(
            state(&idle_p8),
            Some(MemoryClockState {
                route: MemoryClockRoute::ReferencePll,
                crystal_strap: 0x0040_0080,
                memory_source: 0x0000_0011,
                reference_source: 0x0000_0000,
                reference_pll_control: 0x2003_0001,
                reference_pll_coeff: 0x0004_3b01,
                reference_pll_mode: 0x0000_0300,
                reference_pll_fraction: Some(0x1000_000f),
                memory_pll_control: None,
                memory_pll_coeff: None,
                crystal_khz: 27_000,
                reference_khz: 405_000,
                mclk_khz: 405_000,
            })
        );

        let load_p0 = [
            (CRYSTAL_STRAP, 0x0040_0080),
            (MEMORY_SOURCE, 0x0000_0011),
            (REFERENCE_SOURCE, 0x0000_0000),
            (REFERENCE_PLL_CONTROL, 0x2003_0001),
            (REFERENCE_PLL_COEFF, 0x0001_2601),
            (REFERENCE_PLL_MODE, 0x0000_0300),
            (REFERENCE_PLL_FRACTION, 0x0c72_0003),
        ];
        assert_eq!(
            state(&load_p0),
            Some(MemoryClockState {
                route: MemoryClockRoute::ReferencePll,
                crystal_strap: 0x0040_0080,
                memory_source: 0x0000_0011,
                reference_source: 0x0000_0000,
                reference_pll_control: 0x2003_0001,
                reference_pll_coeff: 0x0001_2601,
                reference_pll_mode: 0x0000_0300,
                reference_pll_fraction: Some(0x0c72_0003),
                memory_pll_control: None,
                memory_pll_coeff: None,
                crystal_khz: 27_000,
                reference_khz: 1_050_000,
                mclk_khz: 1_050_000,
            })
        );
    }

    #[test]
    fn reference_pll_integer_mode() {
        let mut regs = GTX_750_TI_REFERENCE;
        regs[5].1 = 0;
        assert_eq!(sample(&regs[..6]), Some(396_000));
    }

    #[test]
    fn unavailable_sample() {
        assert_eq!(sample(&[]), None);
        for (index, value) in [
            (1, 0),
            (2, 2),
            (3, 0x2001_0001),
            (4, 0x0003_2c00),
            (6, 0xbad0_da00),
        ] {
            let mut regs = GTX_750_TI_REFERENCE;
            regs[index].1 = value;
            assert_eq!(sample(&regs), None);
        }
    }

    #[test]
    fn status_separates_read_failure_from_undecodable_route() {
        assert_eq!(
            live_mclk_khz_status(|_| Err(crate::gpu::telemetry_validity::ReadFailure::Unreadable)),
            Err(crate::gpu::telemetry_validity::ReadFailure::Unreadable)
        );
        let mut regs = GTX_750_TI_REFERENCE;
        regs[1].1 = 3;
        assert_eq!(
            live_mclk_khz_status(|off| {
                regs.iter()
                    .find(|&&(reg, _)| reg == off)
                    .map(|&(_, value)| value)
                    .ok_or(crate::gpu::telemetry_validity::ReadFailure::Unreadable)
            }),
            Ok(None)
        );
        regs = GTX_750_TI_REFERENCE;
        regs[3].1 = 0;
        assert_eq!(
            live_mclk_khz_status(|off| {
                regs.iter()
                    .find(|&&(reg, _)| reg == off)
                    .map(|&(_, value)| value)
                    .ok_or(crate::gpu::telemetry_validity::ReadFailure::Unreadable)
            }),
            Ok(None)
        );
    }

    #[test]
    fn selector_changes_during_sample() {
        let mut selector_reads = 0;
        let result = live_mclk_khz(|off| {
            if off == MEMORY_SOURCE {
                selector_reads += 1;
                if selector_reads == 2 {
                    return Some(0x12);
                }
            }
            GTX_750_TI_REFERENCE
                .iter()
                .find(|&&(reg, _)| reg == off)
                .map(|&(_, v)| v)
        });
        assert_eq!(result, None);
    }
}
