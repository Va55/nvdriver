//! GK104 pixel clock (VPLL) programming from the VBIOS PLL limits table.
//!
//! Offline clean-room module — nothing calls it yet, and Kepler runtime
//! admission remains fail-closed (`-EOPNOTSUPP`).
//!
//! Register layout (`PLL_COEFF` `+0x04`, `PLL_CONTROL` `+0x0c` bit 8 SDM enable,
//! `PLL_FRACTION` `+0x10` bits `31:16` signed 16-bit `sdm_din`) and the
//! fractional VCO equation `refclk * (N * 8192 + 4096 + sdm_din) / (M * 8192)`
//! match the 580.178.04 SDM PLL layout REA-verified in `gpu::maxwell_clock`
//! (`_nv021016rm` / `_nv021066rm`). Kepler R470 (`470.256.02`) VPLL programming
//! REA has not yet been performed; the VBIOS table parsing and programming
//! sequence here follow MIT-licensed `nouveau` (`subdev/bios/pll.c`,
//! `subdev/clk/pllgt215.c`, `subdev/devinit/gf100.c`).

use nv_rs_abi::NvStatus;

use crate::le;

use super::bar0_poll::read32_checked;
use super::registers::RegisterIo;
use super::rom_bit::{self, BitClockPtrs, BitTokenId};

/// PLL table type of VPLL0; head `n` is `+ n`.
const PLL_TYPE_VPLL0: u8 = 0x41;
const PLL_TABLE_VERSION: u8 = 0x40;
const PLL_TABLE_MIN_HEADER: usize = 4;
const PLL_TABLE_MIN_ENTRY: usize = 11;
const PLL_LIMITS_BYTES: usize = 14;
const VPLL_HEADS: u8 = 4;
const PLL_COEFF: u32 = 0x04;
const PLL_CONTROL: u32 = 0x0c;
const PLL_CONTROL_SDM_ENABLE: u32 = 0x0000_0100;
const PLL_FRACTION: u32 = 0x10;

/// Limits of one VPLL, frequencies in kHz.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VpllLimits {
    pub reg: u32,
    pub refclk: u32,
    pub vco_min: u32,
    pub vco_max: u32,
    pub input_min: u32,
    pub input_max: u32,
    pub m: (u8, u8),
    pub n: (u8, u8),
    pub p: (u8, u8),
}

/// `out = refclk * (N + 0.5 + fraction / 8192) / M / P`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VpllCoefficients {
    pub m: u8,
    pub n: u8,
    pub p: u8,
    /// Signed 16-bit fraction, two's complement.
    pub fraction: u16,
}

/// The VPLL limits of `head`, or `None` when the board's BIT/PLL table has none
/// or is malformed/truncated.
pub fn vpll_limits(rom: &[u8], head: u8) -> Option<VpllLimits> {
    if head >= VPLL_HEADS {
        return None;
    }
    let bit = u32::try_from(rom_bit::locate_validated(rom)?).ok()?;
    let token = rom_bit::find_bit_token(rom, bit, BitTokenId::Clock).ok()??;
    let table = match rom_bit::parse_bit_clock_ptrs(rom, &token).ok()? {
        BitClockPtrs::V1 { pll_info_ptr, .. } => usize::from(pll_info_ptr),
        BitClockPtrs::V2 { pll_info_ptr, .. } => usize::try_from(pll_info_ptr).ok()?,
    };
    if table == 0 || *rom.get(table)? != PLL_TABLE_VERSION {
        return None;
    }
    let header = usize::from(*rom.get(table.checked_add(1)?)?);
    let size = usize::from(*rom.get(table.checked_add(2)?)?);
    let count = usize::from(*rom.get(table.checked_add(3)?)?);
    if header < PLL_TABLE_MIN_HEADER || size < PLL_TABLE_MIN_ENTRY {
        return None;
    }
    let want_type = PLL_TYPE_VPLL0 + head;
    let mut entry = None;
    for idx in 0..count {
        let off = rom_bit::table_entry_offset(rom.len(), table, header, size, count, idx)?;
        if rom.get(off) == Some(&want_type) {
            entry = Some(off);
            break;
        }
    }
    let entry = entry?;
    let limits_off = usize::from(le::get::u16(rom, entry.checked_add(1)?)?);
    if limits_off == 0 || limits_off.checked_add(PLL_LIMITS_BYTES)? > rom.len() {
        return None;
    }
    let reg = le::get::u32(rom, entry.checked_add(3)?)?;
    if reg == 0 || reg.checked_add(PLL_FRACTION).is_none() {
        return None;
    }
    let mhz_to_khz = |at| le::get::u16(rom, at).map(|v| u32::from(v) * 1000);
    let byte = |at: usize| rom.get(limits_off + at).copied();
    Some(VpllLimits {
        reg,
        refclk: mhz_to_khz(entry.checked_add(9)?)?,
        vco_min: mhz_to_khz(limits_off)?,
        vco_max: mhz_to_khz(limits_off + 2)?,
        input_min: mhz_to_khz(limits_off + 4)?,
        input_max: mhz_to_khz(limits_off + 6)?,
        m: (byte(8)?, byte(9)?),
        n: (byte(10)?, byte(11)?),
        p: (byte(12)?, byte(13)?),
    })
}

/// Calculates fractional SDM VPLL coefficients within `limits`, searching
/// permissible post-dividers `p` from highest down to lowest so higher VCOs are
/// preferred while still finding valid solutions when a larger `p` exceeds
/// `limits.n.1` or post-rounding `vco_max`. Returns `None` if no in-range
/// `(m, n, p, fraction)` satisfies both input-clock and post-rounding VCO bounds.
pub fn calculate(limits: &VpllLimits, khz: u32) -> Option<VpllCoefficients> {
    let refclk = u64::from(limits.refclk);
    let input_min = u64::from(limits.input_min);
    let input_max = u64::from(limits.input_max);
    if khz == 0 || refclk == 0 || input_min == 0 || input_max == 0 {
        return None;
    }
    if limits.vco_min > limits.vco_max
        || limits.input_min > limits.input_max
        || limits.m.0 > limits.m.1
        || limits.n.0 > limits.n.1
        || limits.p.0 > limits.p.1
    {
        return None;
    }
    // `input_min <= refclk / m <= input_max` requires
    // `ceil(refclk / input_max) <= m <= floor(refclk / input_min)`.
    let m_high = (refclk / input_min).min(u64::from(limits.m.1));
    let m_min = u64::from(limits.m.0).max(1);
    let m_low = refclk.div_ceil(input_max).max(m_min);
    if m_low > m_high {
        return None;
    }
    let p_high = (limits.vco_max / khz).min(u32::from(limits.p.1));
    let p_min = u32::from(limits.p.0).max(1);
    let p_low = limits.vco_min.div_ceil(khz).max(p_min);
    if p_low > p_high {
        return None;
    }
    for p in (p_low..=p_high).rev() {
        let vco = u64::from(khz).checked_mul(u64::from(p))?;
        for m in m_low..=m_high {
            let product = vco.checked_mul(m)?;
            let q = product / refclk;
            let rem = product % refclk;
            let mut n = if rem < refclk / 2 {
                q.saturating_sub(1)
            } else {
                q
            };
            if n < u64::from(limits.n.0) {
                // If decrementing `q` pushed `n` below `n.0`, try the equivalent
                // negative-fraction encoding `(q, fraction - 8192)` when in range.
                if rem < refclk / 2 && q >= u64::from(limits.n.0) && q <= u64::from(limits.n.1) {
                    n = q;
                } else {
                    continue;
                }
            }
            if n > u64::from(limits.n.1) {
                break;
            }
            let remainder = product - n * refclk;
            let scaled_num = (u128::from(remainder) << 13) + u128::from(refclk / 2);
            let scaled = scaled_num / u128::from(refclk);
            // Verify the exact post-rounding encoded VCO against `[vco_min, vco_max]`:
            // `vco_min <= refclk * (n * 8192 + scaled) / (m * 8192) <= vco_max`.
            let denom = u128::from(m) * 8192;
            let vco_num = u128::from(refclk) * (u128::from(n) * 8192 + scaled);
            let vco_min_num = u128::from(limits.vco_min) * denom;
            let vco_max_num = u128::from(limits.vco_max) * denom;
            if vco_num < vco_min_num || vco_num > vco_max_num {
                continue;
            }
            return Some(VpllCoefficients {
                m: m as u8,
                n: n as u8,
                p: p as u8,
                fraction: (scaled as u16).wrapping_sub(4096),
            });
        }
    }
    None
}

/// Programs a GK104 VPLL (`nouveau` `gf100_devinit_pll_set`), validating register
/// bounds and calculating coefficients before any MMIO access.
pub fn program(
    io: &mut impl RegisterIo,
    limits: &VpllLimits,
    khz: u32,
) -> Result<VpllCoefficients, NvStatus> {
    let inv = NvStatus::INVALID_ARGUMENT;
    if limits.reg == 0 {
        return Err(inv);
    }
    let coeff_reg = limits.reg.checked_add(PLL_COEFF).ok_or(inv)?;
    let ctrl_reg = limits.reg.checked_add(PLL_CONTROL).ok_or(inv)?;
    let frac_reg = limits.reg.checked_add(PLL_FRACTION).ok_or(inv)?;
    let c = calculate(limits, khz).ok_or(inv)?;
    let ctrl = read32_checked(io, ctrl_reg)?;
    io.write32(ctrl_reg, ctrl | PLL_CONTROL_SDM_ENABLE)?;
    let coefficients = (u32::from(c.p) << 16) | (u32::from(c.n) << 8) | u32::from(c.m);
    io.write32(coeff_reg, coefficients)?;
    io.write32(frac_reg, u32::from(c.fraction) << 16)?;
    Ok(c)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rmapi::status::INVALID_STATE;

    /// The VPLL0 limits of the Quadro K4200.
    const K4200: VpllLimits = VpllLimits {
        reg: 0xe800,
        refclk: 27_000,
        vco_min: 800_000,
        vco_max: 1_620_000,
        input_min: 25_000,
        input_max: 75_000,
        m: (1, 255),
        n: (8, 255),
        p: (1, 63),
    };

    /// Output frequency the coefficients produce, in kHz.
    fn output(c: VpllCoefficients) -> u64 {
        let fraction = i64::from(c.fraction as i16);
        let n = (i64::from(c.n) * 8192 + 4096 + fraction) as u64;
        27_000 * n / 8192 / u64::from(c.m) / u64::from(c.p)
    }

    struct MockIo {
        read_val: u32,
        writes: [(u32, u32); 4],
        count: usize,
    }

    impl MockIo {
        fn new(read_val: u32) -> Self {
            Self {
                read_val,
                writes: [(0, 0); 4],
                count: 0,
            }
        }

        fn written(&self) -> &[(u32, u32)] {
            &self.writes[..self.count]
        }
    }

    impl RegisterIo for MockIo {
        fn read32(&mut self, _: u32) -> Result<u32, NvStatus> {
            Ok(self.read_val)
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.writes[self.count] = (offset, value);
            self.count += 1;
            Ok(())
        }
    }

    /// Builds a minimal checksum-valid BIT + Clock V1 + PLL v0x40 ROM carrying
    /// K4200 VPLL0 (`0xe800`) and VPLL1 (`0xe820`) entries.
    fn synthetic_k4200_rom() -> [u8; 0x80] {
        let mut rom = [0u8; 0x80];
        // BIT header at 0x00 (12 bytes, 1 token of 6 bytes).
        rom[0..6].copy_from_slice(b"\xff\xb8BIT\0");
        rom[6] = 0x00;
        rom[7] = 0x01;
        rom[8] = 12;
        rom[9] = 6;
        rom[10] = 1;
        let sum = rom[0..11].iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
        rom[11] = 0u8.wrapping_sub(sum);

        // BIT 'C' (Clock) v1 token at 0x0c pointing to 14-byte payload at 0x20.
        rom[0x0c] = b'C';
        rom[0x0d] = 1;
        rom[0x0e..0x10].copy_from_slice(&14u16.to_le_bytes());
        rom[0x10..0x12].copy_from_slice(&0x20u16.to_le_bytes());

        // Clock v1 payload at 0x20: pll_info_ptr at +8 points to 0x40.
        rom[0x28..0x2a].copy_from_slice(&0x40u16.to_le_bytes());

        // PLL table v0x40 at 0x40: header=4, entry_size=11, count=2.
        rom[0x40] = PLL_TABLE_VERSION;
        rom[0x41] = 4;
        rom[0x42] = 11;
        rom[0x43] = 2;

        // Entry 0 (VPLL0): type 0x41, limits @ 0x60, reg 0xe800, refclk 27 MHz.
        rom[0x44] = PLL_TYPE_VPLL0;
        rom[0x45..0x47].copy_from_slice(&0x60u16.to_le_bytes());
        rom[0x47..0x4b].copy_from_slice(&0xe800u32.to_le_bytes());
        rom[0x4d..0x4f].copy_from_slice(&27u16.to_le_bytes());

        // Entry 1 (VPLL1): type 0x42, limits @ 0x60, reg 0xe820, refclk 27 MHz.
        rom[0x4f] = PLL_TYPE_VPLL0 + 1;
        rom[0x50..0x52].copy_from_slice(&0x60u16.to_le_bytes());
        rom[0x52..0x56].copy_from_slice(&0xe820u32.to_le_bytes());
        rom[0x58..0x5a].copy_from_slice(&27u16.to_le_bytes());

        // Limits block at 0x60 (14 bytes).
        rom[0x60..0x62].copy_from_slice(&800u16.to_le_bytes());
        rom[0x62..0x64].copy_from_slice(&1620u16.to_le_bytes());
        rom[0x64..0x66].copy_from_slice(&25u16.to_le_bytes());
        rom[0x66..0x68].copy_from_slice(&75u16.to_le_bytes());
        rom[0x68] = 1;
        rom[0x69] = 255;
        rom[0x6a] = 8;
        rom[0x6b] = 255;
        rom[0x6c] = 1;
        rom[0x6d] = 63;
        rom
    }

    #[test]
    fn common_pixel_clocks_are_hit_within_limits() {
        assert_eq!(
            calculate(&K4200, 154_000),
            Some(VpllCoefficients {
                m: 1,
                n: 56,
                p: 10,
                fraction: 4399,
            })
        );
        for khz in [25_175, 74_250, 108_000, 148_500, 154_000, 241_500, 533_250] {
            let c = calculate(&K4200, khz).expect("solution");
            assert!(output(c).abs_diff(u64::from(khz)) <= 1, "{khz}: {c:?}");
        }
        assert_eq!(calculate(&K4200, 0), None);
        assert_eq!(calculate(&K4200, 1_000), None); // VCO below range even at P = 63
        assert_eq!(calculate(&K4200, 2_000_000), None);
    }

    #[test]
    fn smaller_p_is_searched_when_largest_p_exceeds_n_max() {
        let tight_n = VpllLimits {
            n: (8, 40),
            ..K4200
        };
        let c = calculate(&tight_n, 108_000).expect("P=10 solution");
        assert_eq!(
            c,
            VpllCoefficients {
                m: 1,
                n: 39,
                p: 10,
                fraction: 4096,
            }
        );
        assert_eq!(output(c), 108_000);

        // When `q - 1` falls below `n.0`, the equivalent negative-fraction
        // encoding `(q, -4096)` hits 81_000 kHz exactly within `n=(30, 30)`.
        let exact_n = VpllLimits {
            m: (1, 1),
            n: (30, 30),
            p: (10, 10),
            ..K4200
        };
        let c = calculate(&exact_n, 81_000).expect("N=30 signed-fraction solution");
        assert_eq!(
            c,
            VpllCoefficients {
                m: 1,
                n: 30,
                p: 10,
                fraction: 0xf000,
            }
        );
        assert_eq!(output(c), 81_000);
    }

    #[test]
    fn post_rounding_vco_bounds_are_enforced_exactly() {
        // At khz=800_000 and P=2, khz*P == 1_600_000 == vco_max, but rounding
        // scaled up yields 1_600_000.488 kHz > vco_max.
        let p2_only = VpllLimits {
            vco_min: 1_000_000,
            vco_max: 1_600_000,
            m: (1, 1),
            p: (2, 2),
            ..K4200
        };
        assert_eq!(calculate(&p2_only, 800_000), None);

        // When P=1 is also allowed, calculate() falls back from P=2 to P=1
        // (encoded VCO = 800_000.244 kHz, strictly inside [800_000, 1_600_000]).
        let capped_max = VpllLimits {
            vco_max: 1_600_000,
            ..K4200
        };
        let c = calculate(&capped_max, 800_000).expect("P=1 fallback");
        assert_eq!(c.p, 1);
        let frac = i64::from(c.fraction as i16);
        let vco_num = u128::from(capped_max.refclk) * (i64::from(c.n) * 8192 + 4096 + frac) as u128;
        let denom = u128::from(c.m) * 8192;
        assert!(vco_num >= u128::from(capped_max.vco_min) * denom);
        assert!(vco_num <= u128::from(capped_max.vco_max) * denom);

        // At khz=801_000 and P=1, khz*P == vco_min, but rounding scaled down
        // yields 800_998.901 kHz < vco_min and must be refused.
        let p1_min = VpllLimits {
            vco_min: 801_000,
            vco_max: 1_600_000,
            m: (1, 1),
            p: (1, 1),
            ..K4200
        };
        assert_eq!(calculate(&p1_min, 801_000), None);
    }

    #[test]
    fn invalid_or_impossible_limits_are_refused_without_overflow() {
        // m=2 gives refclk/m = 13_500 kHz < input_min (25_000 kHz) and must be refused.
        let m_below_input_min = VpllLimits {
            m: (2, 255),
            ..K4200
        };
        assert_eq!(calculate(&m_below_input_min, 154_000), None);

        // refclk == input_max == 27_000 kHz at m=1 lies on the inclusive upper bound.
        let at_input_max = VpllLimits {
            input_max: 27_000,
            m: (1, 1),
            ..K4200
        };
        assert_eq!(calculate(&at_input_max, 154_000).map(|c| c.m), Some(1));

        let min_m_above_high = VpllLimits {
            m: (10, 20),
            ..K4200
        };
        assert_eq!(calculate(&min_m_above_high, 154_000), None);

        let inverted_vco = VpllLimits {
            vco_min: 1_620_000,
            vco_max: 800_000,
            ..K4200
        };
        assert_eq!(calculate(&inverted_vco, 154_000), None);

        let large_ref = VpllLimits {
            refclk: u32::MAX,
            input_min: u32::MAX,
            input_max: u32::MAX,
            ..K4200
        };
        assert_eq!(calculate(&large_ref, 154_000), None);
    }

    #[test]
    fn programming_enables_the_fraction_then_writes_both_words() {
        let mut io = MockIo::new(0x0000_0011);
        program(&mut io, &K4200, 154_000).unwrap();
        assert_eq!(
            io.written(),
            [
                (0xe80c, 0x0000_0111),
                (0xe804, 0x000a_3801),
                (0xe810, 4399 << 16),
            ]
        );
    }

    #[test]
    fn programming_refuses_bad_registers_and_pri_faults_before_writing() {
        for bad_reg in [0, u32::MAX] {
            let bad = VpllLimits {
                reg: bad_reg,
                ..K4200
            };
            let mut io = MockIo::new(0);
            assert_eq!(
                program(&mut io, &bad, 154_000),
                Err(NvStatus::INVALID_ARGUMENT)
            );
            assert!(io.written().is_empty());
        }

        for pri in [u32::MAX, 0xbadf_1100] {
            let mut io = MockIo::new(pri);
            assert_eq!(program(&mut io, &K4200, 154_000), Err(INVALID_STATE));
            assert!(io.written().is_empty());
        }
    }

    #[test]
    fn synthetic_rom_vpll_limits_parse_and_reject_malformed_tables() {
        let rom = synthetic_k4200_rom();
        assert_eq!(vpll_limits(&rom, 0), Some(K4200));
        assert_eq!(
            vpll_limits(&rom, 1),
            Some(VpllLimits {
                reg: 0xe820,
                ..K4200
            })
        );
        assert_eq!(vpll_limits(&rom, 2), None);
        assert_eq!(vpll_limits(&rom, VPLL_HEADS), None);

        // Short entry size (< 11 bytes) is rejected.
        let mut short_entry = rom;
        short_entry[0x42] = 10;
        assert_eq!(vpll_limits(&short_entry, 0), None);

        // Truncated limits block is rejected.
        assert_eq!(vpll_limits(&rom[..0x65], 0), None);

        // Zero register base is rejected.
        let mut zero_reg = rom;
        zero_reg[0x47..0x4b].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(vpll_limits(&zero_reg, 0), None);
    }
}
