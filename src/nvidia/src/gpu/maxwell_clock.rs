//! Live core clock readback (GPC, XBAR, SYS, NVD) for Maxwell (`GM10x` / `GM20x`).
//!
//! Maxwell GPUs predate Pascal's NAFLL (`0x132a58`..`0x136658`) and drive
//! `GPC2CLK`, `XBAR2CLK`, and `SYS2CLK` through either the OneSrc bypass tree
//! (`SPPLL0`/`SPPLL1`/`XTAL` -> LDIV) or each domain's dedicated PLL+PLDIV,
//! selected by `NV_PTRIM_SYS_SEL_VCO` (`0x137100`). `NVDCLK` is OneSrc-only.
//!
//! Register addresses, mux bitmasks, LDIV half-step arithmetic, and PLL/SDM
//! formulas match 580.178.04 `nv-kernel.o_binary` (`_nv020150rm` / `_nv020152rm`,
//! `_nv020439rm`, `_nv020461rm`, `_nv021061rm`, `_nv021064rm`, `_nv021065rm`,
//! `_nv021066rm`).

use super::hbm_clock::is_bus_error;
use super::pmu_level::{
    CLOCK_MUX_TABLE, CLOCK_PLL_COEFFICIENT as SPPLL0_COEFF, CLOCK_PLL_CONFIG as SPPLL0_CFG,
};
use crate::rmapi::nvml_ctrl::VbiosVoltPwmV50;

const CRYSTAL_STRAP: u32 = 0x10_1000;
const SEL_VCO: u32 = 0x13_7100;

const SPPLL1_CFG: u32 = 0x00_e820;
const SPPLL1_COEFF: u32 = 0x00_e824;

const MUX_INPUT_XTAL: usize = 8;
const MUX_INPUT_XTAL4X: usize = 11;
const MUX_INPUT_SPPLL0: usize = 12;
const MUX_INPUT_SPPLL1: usize = 13;

/// `NV_PTRIM_SYS_SYS2CLK_OUT_SWITCH` (`0x13717c`) bit 30 selects `SYSPLL` (`0x1370e0`)
/// instead of `SPPLL1` (`0xe820`) on OneSrc mux input 13 (580.178.04 `_nv020150rm`,
/// `.rodata+0x4c47c70`).
const SYS2CLK_ALT_SRC_PLL_BIT: u32 = 1 << 30;
const PLL_CFG_ENABLE: u32 = 1 << 0;
const PLL_CFG_BYPASS: u32 = 1 << 1;
const PLL_CFG_LOCKED: u32 = 1 << 17;
const PLL_CFG2_EN_SDM: u32 = 1 << 8;
/// `NV_PTRIM_SYS_GPCPLL_DVFS1` (`0x137014`) bit 29 (`_nv021016rm` `r12d == 13`): `EN_SDM`.
const GPCPLL_DVFS1_EN_SDM: u32 = 1 << 29;
/// `NV_PTRIM_SYS_GPCPLL_DVFS0` (`0x137010`): bits `[6:0]` are the DFS coefficient.
const GPCPLL_DVFS0: u32 = 0x13_7010;
/// Calibration fuse of the GPC PLL's voltage detector (`_nv019849rm`).
const GPCPLL_CAL_FUSE: u32 = 0x02_12ac;
const FRACTION_SCALE: i32 = 8192;

#[derive(Clone, Copy)]
enum PllSdmRegs {
    /// Maxwell `GPCPLL` (`0x137000`): `EN_SDM` in `DVFS1` (`0x137014`) bit 29,
    /// committed signed 8-bit `SDM_DIN << 8` in `CFG2` (`0x13700c`) bits `[7:0]`
    /// (`_nv021016rm` `0x23bd1f`/`0x23bd30`, matching `gm107_p0_boost`).
    GpcNaPll { cfg2: u32, dvfs1: u32 },
    /// Standard `ClkSdmVco` (`_nv021065rm` `0x1fe2f8..0x1fe312`): `EN_SDM` in
    /// `CFG2` bit 8, signed 16-bit `SDM_DIN` in `SSD0` bits `[31:16]`.
    SdmVco { cfg2: u32, ssd0: u32 },
}

#[derive(Clone, Copy)]
struct TwoXDomainRegs {
    sel_vco_bit: u32,
    has_alt_pll_submux: bool,
    alt_src: u32,
    alt_ldiv: u32,
    ref_src: u32,
    ref_ldiv: u32,
    pll_cfg: u32,
    pll_coeff: u32,
    sdm: PllSdmRegs,
}

const GPC2CLK: TwoXDomainRegs = TwoXDomainRegs {
    sel_vco_bit: 1 << 0,
    has_alt_pll_submux: false,
    alt_src: 0x13_7160,
    alt_ldiv: 0x13_71d0,
    ref_src: 0x13_7120,
    ref_ldiv: 0x13_7140,
    pll_cfg: 0x13_7000,
    pll_coeff: 0x13_7004,
    sdm: PllSdmRegs::GpcNaPll {
        cfg2: 0x13_700c,
        dvfs1: 0x13_7014,
    },
};

const XBAR2CLK: TwoXDomainRegs = TwoXDomainRegs {
    sel_vco_bit: 1 << 2,
    has_alt_pll_submux: false,
    alt_src: 0x13_7168,
    alt_ldiv: 0x13_71d8,
    ref_src: 0x13_7128,
    ref_ldiv: 0x13_7148,
    pll_cfg: 0x13_7040,
    pll_coeff: 0x13_7044,
    sdm: PllSdmRegs::SdmVco {
        cfg2: 0x13_704c,
        ssd0: 0x13_7050,
    },
};

const SYS2CLK: TwoXDomainRegs = TwoXDomainRegs {
    sel_vco_bit: 1 << 7,
    has_alt_pll_submux: true,
    alt_src: 0x13_717c,
    alt_ldiv: 0x13_726c,
    ref_src: 0x13_713c,
    ref_ldiv: 0x13_715c,
    pll_cfg: 0x13_70e0,
    pll_coeff: 0x13_70e4,
    sdm: PllSdmRegs::SdmVco {
        cfg2: 0x13_70ec,
        ssd0: 0x13_70f0,
    },
};

const NVDCLK_SRC: u32 = 0x13_7180;
const NVDCLK_LDIV: u32 = 0x13_7270;
const VIDEO_CLOCK_SOURCE: u64 = 0x13_7198;

/// Whether this is a GM107 whose public video clock is SYS2CLK: bit 27 of `0x137198`. Stock
/// reads it once, when its ClockManager loads (`_nv020572rm`, `_nv021154rm`), and then names
/// SYS2CLK at 50 % in `0x20809064` (`_nv020516rm`). nvdriver keeps the video domain of its
/// clock tables (stock divergence SD-140). `false` when the word cannot be read.
pub fn gm107_video_is_sys2clk(arch: [u32; 3], read: impl FnOnce(u64) -> Option<u32>) -> bool {
    matches!(arch, [0x110, 7, _])
        && read(VIDEO_CLOCK_SOURCE).is_some_and(|v| !is_bus_error(v) && v & (1 << 27) != 0)
}

/// Live 1x core clock frequencies in kHz sampled from Maxwell PTRIM registers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MaxwellCoreClocks {
    pub gpc_khz: Option<u32>,
    pub xbar_khz: Option<u32>,
    pub sys_khz: Option<u32>,
    pub nvd_khz: Option<u32>,
}

/// The part of the GPC PLL that follows the voltage: only a GM107 has it, when its VBIOS flag is on.
/// `Unknown`: the flag or the voltage table could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpcVoltagePart {
    Off,
    On(VbiosVoltPwmV50),
    Unknown,
}

/// Reads the live 1x `GPC`, `XBAR`, `SYS`, and `NVD` clock frequencies in kHz
/// on `GM10x` / `GM20x`. Unreadable registers, unlocked PLLs, or unsupported
/// sources yield `None` per domain without affecting the others. An unknown
/// GM107 voltage part yields no GPC sample while SDM is on.
pub fn live_core_clocks_khz(
    mut read: impl FnMut(u32) -> Option<u32>,
    gm107_volt: GpcVoltagePart,
) -> MaxwellCoreClocks {
    let mut rd = |reg: u32| read(reg).filter(|&v| !is_bus_error(v));
    let Some(crystal_khz) = read_crystal_khz(&mut rd) else {
        return MaxwellCoreClocks::default();
    };
    let sppll0_khz = read_sppll_khz(&mut rd, crystal_khz, SPPLL0_CFG, SPPLL0_COEFF);
    let sppll1_khz = read_sppll_khz(&mut rd, crystal_khz, SPPLL1_CFG, SPPLL1_COEFF);
    MaxwellCoreClocks {
        gpc_khz: read_2x_domain_khz(
            &mut rd,
            crystal_khz,
            sppll0_khz,
            sppll1_khz,
            GPC2CLK,
            gm107_volt,
        ),
        xbar_khz: read_2x_domain_khz(
            &mut rd,
            crystal_khz,
            sppll0_khz,
            sppll1_khz,
            XBAR2CLK,
            GpcVoltagePart::Off,
        ),
        sys_khz: read_2x_domain_khz(
            &mut rd,
            crystal_khz,
            sppll0_khz,
            sppll1_khz,
            SYS2CLK,
            GpcVoltagePart::Off,
        ),
        nvd_khz: read_onesrc_khz(
            &mut rd,
            crystal_khz,
            sppll0_khz,
            sppll1_khz,
            NVDCLK_SRC,
            NVDCLK_LDIV,
        ),
    }
}

fn read_crystal_khz(rd: &mut impl FnMut(u32) -> Option<u32>) -> Option<u32> {
    Some(match rd(CRYSTAL_STRAP)? & 0x0040_0040 {
        0x0000_0000 => 13_500,
        0x0000_0040 => 14_318,
        0x0040_0000 => 27_000,
        _ => 25_000,
    })
}

/// Reads an `SPPLL` (`0xe800`/`0xe804` or `0xe820`/`0xe824`) matching `_nv021066rm`:
/// `CFG` bit 0 enabled, bit 1 clear, bit 17 locked, `out = crystal_khz * N / M`.
fn read_sppll_khz(
    rd: &mut impl FnMut(u32) -> Option<u32>,
    crystal_khz: u32,
    cfg_reg: u32,
    coeff_reg: u32,
) -> Option<u32> {
    let cfg = rd(cfg_reg)?;
    if cfg & (PLL_CFG_ENABLE | PLL_CFG_LOCKED) != (PLL_CFG_ENABLE | PLL_CFG_LOCKED)
        || cfg & PLL_CFG_BYPASS != 0
    {
        return None;
    }
    let coeff = rd(coeff_reg)?;
    let m = u64::from(coeff & 0xff);
    let n = u64::from((coeff >> 8) & 0xff);
    if m == 0 || n == 0 {
        return None;
    }
    u32::try_from(u64::from(crystal_khz).checked_mul(n)? / m)
        .ok()
        .filter(|&khz| khz != 0)
}

fn decode_clock_mux_input(word: u32) -> Option<usize> {
    CLOCK_MUX_TABLE
        .iter()
        .position(|&(mask, value)| word & mask == value)
}

/// Evaluates a OneSrc mux + LDIV pair matching `_nv021062rm` (`CLOCK_MUX_TABLE`)
/// and `_nv021061rm` (`out = input * 2 / ((field & 0x3f) + 2)`).
fn read_onesrc_khz(
    rd: &mut impl FnMut(u32) -> Option<u32>,
    crystal_khz: u32,
    sppll0_khz: Option<u32>,
    sppll1_khz: Option<u32>,
    src_reg: u32,
    ldiv_reg: u32,
) -> Option<u32> {
    let word = rd(src_reg)?;
    let input = decode_clock_mux_input(word)?;
    read_onesrc_from_word_khz(
        rd,
        crystal_khz,
        sppll0_khz,
        sppll1_khz,
        src_reg,
        ldiv_reg,
        word,
        input,
    )
}

#[allow(clippy::too_many_arguments)]
fn read_onesrc_from_word_khz(
    rd: &mut impl FnMut(u32) -> Option<u32>,
    crystal_khz: u32,
    sppll0_khz: Option<u32>,
    sppll1_khz: Option<u32>,
    src_reg: u32,
    ldiv_reg: u32,
    word: u32,
    input: usize,
) -> Option<u32> {
    let (input_khz, byte_shift) = match input {
        MUX_INPUT_XTAL => return Some(crystal_khz),
        MUX_INPUT_XTAL4X => return crystal_khz.checked_mul(4),
        MUX_INPUT_SPPLL0 => (sppll0_khz?, 0u32),
        MUX_INPUT_SPPLL1 => (sppll1_khz?, 8u32),
        _ => return None,
    };
    read_ldiv_khz(rd, src_reg, ldiv_reg, word, input_khz, byte_shift)
}

fn read_ldiv_khz(
    rd: &mut impl FnMut(u32) -> Option<u32>,
    src_reg: u32,
    ldiv_reg: u32,
    word: u32,
    input_khz: u32,
    byte_shift: u32,
) -> Option<u32> {
    let ldiv = rd(ldiv_reg)?;
    let steps = u64::from(((ldiv >> byte_shift) & 0x3f) + 2);
    let khz = u32::try_from(u64::from(input_khz).checked_mul(2)? / steps)
        .ok()
        .filter(|&khz| khz != 0)?;
    // Discard the sample if the mux changed between reads.
    (rd(src_reg)? == word).then_some(khz)
}

/// The part of the GPC PLL's multiplier that follows the voltage, in 1/8192 (`_nv020663rm`): the
/// DFS coefficient times the voltage in detector steps (`_nv020454rm`, `_nv020518rm`) times 128.
/// Stock adds it in noise-aware mode, which a VBIOS flag turns on; there SDM is on too.
/// `None` without a settled voltage or a calibration. In 64 bits, because a small slope in the fuse
/// gives more steps than 32 bits hold after the multiplication.
fn gm107_dfs_term(
    rd: &mut impl FnMut(u32) -> Option<u32>,
    dvfs1: u32,
    volt: VbiosVoltPwmV50,
) -> Option<i64> {
    let coefficient = i64::from(rd(GPCPLL_DVFS0)? & 0x7f);
    // `_nv019849rm`: slope and offset of the detector, in uV.
    let fuse = rd(GPCPLL_CAL_FUSE)?;
    let slope = i64::from(((fuse >> 14) & 0x3ff) + ((fuse >> 24) & 0x3f) * 1000);
    if slope == 0 {
        return None;
    }
    let mut offset = i64::from(((fuse >> 4) & 0x3ff) * 1000 + (fuse & 0xf) * 100)
        + slope * i64::from((dvfs1 >> 8) & 0x7f);
    if fuse >> 30 == 1 {
        offset += 11_000; // the default of the registry value `RmNapllCalVoltOffset`
    }
    let uv = volt
        .live_volt_uv(|at| rd(at as u32).unwrap_or(u32::MAX))
        .filter(|&uv| uv != 0)?;
    let above = i64::from(uv) - offset;
    let steps = (above + if above < 0 { -(slope / 2) } else { slope / 2 }) / slope;
    Some(coefficient * steps * 128)
}

/// Reads the dedicated 2x PLL (`GPCPLL`, `XBARPLL`, `SYSPLL`) output in kHz.
fn read_2x_pll_khz(
    rd: &mut impl FnMut(u32) -> Option<u32>,
    crystal_khz: u32,
    sppll0_khz: Option<u32>,
    sppll1_khz: Option<u32>,
    dom: TwoXDomainRegs,
    gm107_volt: GpcVoltagePart,
) -> Option<u32> {
    let ref_khz = read_onesrc_khz(
        rd,
        crystal_khz,
        sppll0_khz,
        sppll1_khz,
        dom.ref_src,
        dom.ref_ldiv,
    )?;
    let cfg = rd(dom.pll_cfg)?;
    if cfg & (PLL_CFG_ENABLE | PLL_CFG_LOCKED) != (PLL_CFG_ENABLE | PLL_CFG_LOCKED)
        || cfg & PLL_CFG_BYPASS != 0
    {
        return None;
    }
    let coeff = rd(dom.pll_coeff)?;
    let m = u64::from(coeff & 0xff);
    let n = i32::from(((coeff >> 8) & 0xff) as u8);
    let pl = u64::from((coeff >> 16) & 0x3f);
    if m == 0 || n == 0 || pl == 0 {
        return None;
    }
    let mut dfs = 0;
    let sdm_din = match dom.sdm {
        PllSdmRegs::GpcNaPll { cfg2, dvfs1 } => {
            let dvfs1 = rd(dvfs1)?;
            if dvfs1 & GPCPLL_DVFS1_EN_SDM != 0 {
                match gm107_volt {
                    GpcVoltagePart::On(volt) => dfs = gm107_dfs_term(rd, dvfs1, volt)?,
                    GpcVoltagePart::Unknown => return None,
                    GpcVoltagePart::Off => {}
                }
                // `_nv021016rm` `0x23bd1f`: committed signed 8-bit SDM in `0x13700c[7:0] << 8`.
                Some(i32::from((rd(cfg2)? & 0xff) as i8) << 8)
            } else {
                None
            }
        }
        PllSdmRegs::SdmVco { cfg2, ssd0 } => {
            if (rd(cfg2)? & PLL_CFG2_EN_SDM) != 0 {
                Some(i32::from((rd(ssd0)? >> 16) as i16))
            } else {
                None
            }
        }
    };
    let vco_khz = if let Some(sdm_din) = sdm_din {
        if !(-4096..=4096).contains(&sdm_din) {
            return None;
        }
        let num = i64::from(n * FRACTION_SCALE + sdm_din + FRACTION_SCALE / 2) + dfs;
        if num <= 0 {
            return None;
        }
        u64::from(ref_khz).checked_mul(num.unsigned_abs())? / (m * FRACTION_SCALE as u64)
    } else {
        u64::from(ref_khz).checked_mul(n as u64)? / m
    };
    u32::try_from(vco_khz / pl).ok().filter(|&khz| khz != 0)
}

/// Reads a 2x domain (`GPC2CLK`, `XBAR2CLK`, `SYS2CLK`) and returns the 1x clock in kHz.
fn read_2x_domain_khz(
    rd: &mut impl FnMut(u32) -> Option<u32>,
    crystal_khz: u32,
    sppll0_khz: Option<u32>,
    sppll1_khz: Option<u32>,
    dom: TwoXDomainRegs,
    gm107_volt: GpcVoltagePart,
) -> Option<u32> {
    let sel_vco = rd(SEL_VCO)?;
    let use_vco = (sel_vco & dom.sel_vco_bit) != 0;
    let out_2x_khz = if !use_vco {
        let word = rd(dom.alt_src)?;
        let input = decode_clock_mux_input(word)?;
        if dom.has_alt_pll_submux
            && input == MUX_INPUT_SPPLL1
            && (word & SYS2CLK_ALT_SRC_PLL_BIT) != 0
        {
            let pll_khz =
                read_2x_pll_khz(rd, crystal_khz, sppll0_khz, sppll1_khz, dom, gm107_volt)?;
            read_ldiv_khz(rd, dom.alt_src, dom.alt_ldiv, word, pll_khz, 8)?
        } else {
            read_onesrc_from_word_khz(
                rd,
                crystal_khz,
                sppll0_khz,
                sppll1_khz,
                dom.alt_src,
                dom.alt_ldiv,
                word,
                input,
            )?
        }
    } else {
        read_2x_pll_khz(rd, crystal_khz, sppll0_khz, sppll1_khz, dom, gm107_volt)?
    };
    let khz = out_2x_khz / 2;
    if khz == 0 {
        return None;
    }
    ((rd(SEL_VCO)? & dom.sel_vco_bit != 0) == use_vco).then_some(khz)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live_core_clocks_khz(read: impl FnMut(u32) -> Option<u32>) -> MaxwellCoreClocks {
        super::live_core_clocks_khz(read, GpcVoltagePart::Off)
    }

    /// EVGA GTX 750 Ti (GM107, 10de:1380) with stock 580.178.04: the PLL registers and the voltage PWM
    /// duty of eight steady states, and the SM clock that NVML showed in each [O]. Two sessions
    /// (#1410): the decoder agrees with NVML to its rounding of 1 MHz.
    #[test]
    fn gm107_gpc_clock_follows_the_voltage_like_nvml() {
        let volt = VbiosVoltPwmV50 {
            min_uv: 600_000,
            max_uv: 1_200_000,
            base_uv: 600_000,
            offset_scale_uv: 600_000,
        };
        let clock_with_fuse = |fuse, coeff, cfg2, dvfs0, duty, voltage_state: GpcVoltagePart| {
            let regs = [
                (CRYSTAL_STRAP, 0x8040_009a),
                (SEL_VCO, 5),
                (SPPLL0_CFG, 0x0103_0005),
                (SPPLL0_COEFF, 0x0506_3c01),
                (GPC2CLK.ref_src, 3),
                (GPC2CLK.ref_ldiv, 0x8710_0606),
                (GPC2CLK.pll_cfg, 0x0003_0025),
                (GPC2CLK.pll_coeff, coeff),
                (0x13_700c, cfg2),
                (0x13_7010, dvfs0),
                (0x13_7014, 0xe600_1e00),
                (0x02_12ac, fuse),
                (0x02_0340, 0x60),
                (0x02_0344, duty),
            ];
            super::live_core_clocks_khz(|reg| lookup(&regs, reg), voltage_state).gpc_khz
        };
        let clock = |coeff, cfg2, dvfs0, duty, voltage_state| {
            clock_with_fuse(0x89bc_a991, coeff, cfg2, dvfs0, duty, voltage_state)
        };
        for (coeff, cfg2, dvfs0, duty, nvml_mhz) in [
            (0x1_2208, 0x0200_f3f3, 0x0720, 0x3c, 888),
            (0x1_2208, 0x0200_f7f7, 0x091f, 0x3f, 915),
            (0x1_2208, 0x0200_0d0d, 0x0a1d, 0x41, 941),
            (0x1_2408, 0x0200_0808, 0x0e19, 0x48, 1019),
            (0x1_2408, 0x0200_0505, 0x1018, 0x4a, 1032),
            (0x1_2508, 0x0200_fbfb, 0x1216, 0x4d, 1058),
            (0x1_2708, 0x0200_fdfd, 0x1910, 0x58, 1124),
            (0x1_2908, 0x0200_f4f4, 0x1e0b, 0x60, 1150),
        ] {
            let khz = clock(coeff, cfg2, dvfs0, duty, GpcVoltagePart::On(volt)).unwrap();
            assert_eq!((khz + 500) / 1000, nvml_mhz, "{khz} kHz");
        }
        // While a new voltage is pending, or with no valid PWM, there is no sample.
        for duty in [0x8000_0060, 0x61, 0xbadf_5040] {
            assert_eq!(
                clock(
                    0x1_2908,
                    0x0200_f4f4,
                    0x1e0b,
                    duty,
                    GpcVoltagePart::On(volt)
                ),
                None
            );
        }
        // The VBIOS flag being off leaves the voltage part out.
        assert_eq!(
            clock(0x1_2908, 0x0200_f4f4, 0x1e0b, 0x60, GpcVoltagePart::Off),
            Some(1_040_976)
        );
        assert_eq!(
            clock(0x1_2908, 0x0200_f4f4, 0x1e0b, 0x60, GpcVoltagePart::Unknown),
            None
        );
        // Other fuses and a low voltage, with the steps that stock's `_nv019849rm` and
        // `_nv020454rm` give for them offline: 25, 24 (fuse mode 1), -26 and -28.
        for (fuse, duty, khz) in [
            (0x89bc_a991, 0x60, 1_149_741),
            (0x49bc_a991, 0x60, 1_145_390),
            (0x89bc_a991, 0x10, 927_861),
            (0x49bc_a991, 0x10, 919_160),
        ] {
            assert_eq!(
                clock_with_fuse(
                    fuse,
                    0x1_2908,
                    0x0200_f4f4,
                    0x1e0b,
                    duty,
                    GpcVoltagePart::On(volt)
                ),
                Some(khz),
                "{fuse:#x} {duty:#x}"
            );
        }
        // No slope in the fuse: no sample. With a slope of 1 (1,199,970 steps) or 9 (133,303 steps)
        // the voltage part is past the signed 32-bit range; with the last fuse only the sum is.
        for (fuse, dvfs0, duty) in [
            (0x8000_2991, 0x1e0b, 0x60),
            (0x0000_4000, 0x1e20, 0x60),
            (0x0002_4000, 0x1e7f, 0x60),
            (0x0002_4047, 0x1e7f, 0x5f),
        ] {
            assert_eq!(
                clock_with_fuse(
                    fuse,
                    0x1_2908,
                    0x0200_f4f4,
                    dvfs0,
                    duty,
                    GpcVoltagePart::On(volt)
                ),
                None,
                "{fuse:#x}"
            );
        }
    }

    /// Physical MSI GeForce GTX 980 Ti (GM200, 10de:17c8 / 1462:3232, VBIOS 84.00.36.00.07)
    /// idle P8 BAR0 register snapshot: all 2x domains on SPPLL0 (1620 MHz) / 2 = 810 MHz (405 MHz 1x),
    /// NVDCLK on SPPLL0 / 2.5 = 648 MHz.
    const GM200_980TI_IDLE_P8: [(u32, u32); 14] = [
        (CRYSTAL_STRAP, 0x8040_008a),
        (SEL_VCO, 0x0000_0000),
        (SPPLL0_CFG, 0x0103_0005),
        (SPPLL0_COEFF, 0x0506_3c01),
        (SPPLL1_CFG, 0x0103_0005),
        (SPPLL1_COEFF, 0x0506_3c01),
        (GPC2CLK.alt_src, 0x0000_0003),
        (GPC2CLK.alt_ldiv, 0x8710_0002),
        (XBAR2CLK.alt_src, 0x0000_0003),
        (XBAR2CLK.alt_ldiv, 0x8710_0002),
        (SYS2CLK.alt_src, 0x0000_0003),
        (SYS2CLK.alt_ldiv, 0x8710_0002),
        (NVDCLK_SRC, 0x2000_0003),
        (NVDCLK_LDIV, 0x8710_0003),
    ];

    fn lookup(table: &[(u32, u32)], reg: u32) -> Option<u32> {
        table.iter().find(|&&(r, _)| r == reg).map(|&(_, v)| v)
    }

    #[test]
    fn reads_physical_gm200_980ti_idle_p8_clocks() {
        let clocks = live_core_clocks_khz(|reg| lookup(&GM200_980TI_IDLE_P8, reg));
        assert_eq!(
            clocks,
            MaxwellCoreClocks {
                gpc_khz: Some(405_000),
                xbar_khz: Some(405_000),
                sys_khz: Some(405_000),
                nvd_khz: Some(648_000),
            }
        );
    }

    #[test]
    fn reads_vco_pll_and_sdm_boost_path() {
        // GPC2CLK on GPCPLL: ref = SPPLL0 (1620 MHz) / 4 (ldiv=6) = 405 MHz;
        // M = 6, N = 35, PL = 1, SDM disabled -> 405 * 35 / 6 = 2362.5 MHz 2x -> 1181.25 MHz 1x.
        // XBAR2CLK on XBARPLL with SDM enabled (+2048 -> +0.25 + 0.5 = +0.75):
        // ref = 405 MHz, M = 6, N = 30, PL = 1 -> 405 * 30.75 / 6 = 2075.625 MHz 2x -> 1037.812 MHz 1x.
        // SYS2CLK on SPPLL1 (1620 MHz) via byte-1 LDIV=0x04 (div 3.0) -> 540 MHz 2x -> 270 MHz 1x.
        // NVDCLK on XTAL4X (108 MHz).
        let regs = [
            (CRYSTAL_STRAP, 0x8040_008a),
            (SEL_VCO, GPC2CLK.sel_vco_bit | XBAR2CLK.sel_vco_bit),
            (SPPLL0_CFG, 0x0103_0005),
            (SPPLL0_COEFF, 0x0506_3c01),
            (SPPLL1_CFG, 0x0103_0005),
            (SPPLL1_COEFF, 0x0506_3c01),
            (GPC2CLK.ref_src, 0x0000_0003),
            (GPC2CLK.ref_ldiv, 0x8710_0606),
            (GPC2CLK.pll_cfg, 0x0003_0005),
            (GPC2CLK.pll_coeff, 0x0001_2306),
            (0x13_700c, 0x0200_0000),
            (0x13_7014, 0x0000_0000),
            (XBAR2CLK.ref_src, 0x0000_0003),
            (XBAR2CLK.ref_ldiv, 0x8710_0606),
            (XBAR2CLK.pll_cfg, 0x0003_0005),
            (XBAR2CLK.pll_coeff, 0x0001_1e06),
            (0x13_704c, PLL_CFG2_EN_SDM),
            (0x13_7050, 0x0800_0000),
            (SYS2CLK.alt_src, 0x0000_0103),
            (SYS2CLK.alt_ldiv, 0x8710_0402),
            (NVDCLK_SRC, 0x0003_0000),
            (NVDCLK_LDIV, 0x8710_0000),
        ];
        let clocks = live_core_clocks_khz(|reg| lookup(&regs, reg));
        assert_eq!(clocks.gpc_khz, Some(1_181_250));
        assert_eq!(clocks.xbar_khz, Some(1_037_812));
        assert_eq!(clocks.sys_khz, Some(270_000));
        assert_eq!(clocks.nvd_khz, Some(108_000));
    }

    #[test]
    fn reads_gm107_p0_boost_gpcpll_sdm_state() {
        // Matches `gm107_p0_boost` stock replay (`0x137004 = 0x12408`, `0x13700c = 0x0200_0808`,
        // `0x137014 = 0xe600_1e00` with `EN_SDM` bit 29 set and committed SDM byte `0x08` -> +2048).
        // With SPPLL0 = 1620 MHz / 4 = 405 MHz, M=8, N=36, P=1, SDM=+2048 -> N_eff = 36.75 ->
        // 405_000 * 36.75 / 8 = 1_860_468 kHz (2x) -> 930_234 kHz (1x).
        let regs = [
            (CRYSTAL_STRAP, 0x8040_008a),
            (SEL_VCO, GPC2CLK.sel_vco_bit),
            (SPPLL0_CFG, 0x0103_0005),
            (SPPLL0_COEFF, 0x0506_3c01),
            (GPC2CLK.ref_src, 0x0000_0003),
            (GPC2CLK.ref_ldiv, 0x8710_0606),
            (GPC2CLK.pll_cfg, 0x0003_0025),
            (GPC2CLK.pll_coeff, 0x0001_2408),
            (0x13_700c, 0x0200_0808),
            (0x13_7014, 0xe600_1e00),
        ];
        let clocks = live_core_clocks_khz(|reg| lookup(&regs, reg));
        assert_eq!(clocks.gpc_khz, Some(930_234));

        // EVGA GTX 750 Ti (GM107, 10de:1380) stock 580.178.04 State B with negative signed SDM
        // (`0x137004 = 0x12908`, `0x13700c = 0x0200_f4f4`, `0x137014 = 0xe600_1e00`, `0x137100 = 5`):
        // M=8, N=41, P=1, SDM=-12<<8=-3072 -> N_eff = 41 + 0.5 - 0.375 = 41.125 ->
        // 405_000 * 41.125 / 8 = 2_081_953 kHz (2x) -> 1_040_976 kHz (1x) base PLL+SDM frequency
        // without the part that follows the voltage (`gm107_dfs_term`).
        let state_b = [
            (CRYSTAL_STRAP, 0x8040_009a),
            (SEL_VCO, 0x0000_0005),
            (SPPLL0_CFG, 0x0103_0005),
            (SPPLL0_COEFF, 0x0506_3c01),
            (GPC2CLK.ref_src, 0x0000_0003),
            (GPC2CLK.ref_ldiv, 0x8710_0606),
            (GPC2CLK.pll_cfg, 0x0003_0025),
            (GPC2CLK.pll_coeff, 0x0001_2908),
            (0x13_700c, 0x0200_f4f4),
            (0x13_7014, 0xe600_1e00),
        ];
        assert_eq!(
            live_core_clocks_khz(|reg| lookup(&state_b, reg)).gpc_khz,
            Some(1_040_976)
        );
    }

    #[test]
    fn reads_gm107_sys2clk_alt_submux_syspll() {
        // Quadro K2200 (GM107, 10de:13ba / 10de:1097) P0: SEL_VCO bit 7 clear,
        // 0x13717c = 0x6000_0103 (input 13 + bit 30 selects SYSPLL, not SPPLL1).
        let base = |alt_src: u32, alt_ldiv: u32, pll_coeff: u32| {
            [
                (CRYSTAL_STRAP, 0x8040_008a),
                (SEL_VCO, 0x0000_0005),
                (SPPLL0_CFG, 0x0103_0005),
                (SPPLL0_COEFF, 0x0506_3c01),
                (SPPLL1_CFG, 0x0103_0005),
                (SPPLL1_COEFF, 0x0506_3c01),
                (SYS2CLK.alt_src, alt_src),
                (SYS2CLK.alt_ldiv, alt_ldiv),
                (SYS2CLK.ref_src, 0x0000_0003),
                (SYS2CLK.ref_ldiv, 0x8120_0202),
                (SYS2CLK.pll_cfg, 0x0003_0005),
                (SYS2CLK.pll_coeff, pll_coeff),
                (0x13_70ec, 0x0000_0000),
            ]
        };
        let k2200_p0 = base(0x6000_0103, 0x8120_0002, 0x0001_481f);
        assert_eq!(
            live_core_clocks_khz(|reg| lookup(&k2200_p0, reg)).sys_khz,
            Some(940_645)
        );
        let gtx750ti_p0 = base(0x6000_0103, 0x8120_0002, 0x0001_220f);
        assert_eq!(
            live_core_clocks_khz(|reg| lookup(&gtx750ti_p0, reg)).sys_khz,
            Some(918_000)
        );
        let boot_sppll0 = base(0x6000_0003, 0x8120_0002, 0x0001_481f);
        assert_eq!(
            live_core_clocks_khz(|reg| lookup(&boot_sppll0, reg)).sys_khz,
            Some(405_000)
        );
        let div2_syspll = base(0x6000_0103, 0x8120_0202, 0x0001_220f);
        assert_eq!(
            live_core_clocks_khz(|reg| lookup(&div2_syspll, reg)).sys_khz,
            Some(459_000)
        );
        // Unlocked SYSPLL (bit 17 clear) must yield None.
        assert_eq!(
            live_core_clocks_khz(|reg| {
                if reg == SYS2CLK.pll_cfg {
                    Some(0x0001_0005)
                } else {
                    lookup(&k2200_p0, reg)
                }
            })
            .sys_khz,
            None
        );
        // Bypassed SYSPLL (bit 1 set) must yield None.
        assert_eq!(
            live_core_clocks_khz(|reg| {
                if reg == SYS2CLK.pll_cfg {
                    Some(0x0003_0007)
                } else {
                    lookup(&k2200_p0, reg)
                }
            })
            .sys_khz,
            None
        );
        // Mid-read switch on SYS2CLK alt_src must yield None.
        let mut alt_reads = 0usize;
        assert_eq!(
            live_core_clocks_khz(|reg| {
                if reg == SYS2CLK.alt_src {
                    alt_reads += 1;
                    Some(if alt_reads >= 2 {
                        0x6000_0003
                    } else {
                        0x6000_0103
                    })
                } else {
                    lookup(&k2200_p0, reg)
                }
            })
            .sys_khz,
            None
        );
    }

    #[test]
    fn rejects_pri_errors_unlocked_pll_and_mid_read_switch() {
        let mut sel_reads = 0usize;
        let clocks = live_core_clocks_khz(|reg| {
            if reg == SEL_VCO {
                sel_reads += 1;
                // Flip GPC VCO bit on the confirmation read so GPC is discarded.
                return Some(if sel_reads == 2 { 1 } else { 0 });
            }
            if reg == XBAR2CLK.alt_ldiv {
                return Some(0xbadf_5000);
            }
            lookup(&GM200_980TI_IDLE_P8, reg)
        });
        assert_eq!(clocks.gpc_khz, None);
        assert_eq!(clocks.xbar_khz, None);
        assert_eq!(clocks.sys_khz, Some(405_000));
        assert_eq!(clocks.nvd_khz, Some(648_000));
    }

    #[test]
    fn sys2clk_input13_bit30_clear_stays_on_sppll1() {
        let state = [
            (CRYSTAL_STRAP, 0x8040_008a),
            (SEL_VCO, 0x0000_0000),
            (SPPLL0_CFG, 0x0103_0005),
            (SPPLL0_COEFF, 0x0506_3c01),
            (SPPLL1_CFG, 0x0103_0005),
            (SPPLL1_COEFF, 0x0506_3c01),
            // Input 13 (0x103) with bit 30 CLEAR (0x2000_0103) must stay on SPPLL1 (810 MHz),
            // NOT SYSPLL (940.645 MHz).
            (SYS2CLK.alt_src, 0x2000_0103),
            (SYS2CLK.alt_ldiv, 0x8120_0002),
            (SYS2CLK.ref_src, 0x0000_0003),
            (SYS2CLK.ref_ldiv, 0x8120_0202),
            (SYS2CLK.pll_cfg, 0x0003_0005),
            (SYS2CLK.pll_coeff, 0x0001_481f),
            (0x13_70ec, 0x0000_0000),
        ];
        assert_eq!(
            live_core_clocks_khz(|reg| lookup(&state, reg)).sys_khz,
            Some(810_000)
        );
    }

    #[test]
    fn gpc2clk_and_xbar2clk_input13_bit30_set_stay_on_sppll1() {
        let state = [
            (CRYSTAL_STRAP, 0x8040_008a),
            (SEL_VCO, 0x0000_0000),
            (SPPLL0_CFG, 0x0103_0005),
            (SPPLL0_COEFF, 0x0506_3c01),
            (SPPLL1_CFG, 0x0103_0005),
            (SPPLL1_COEFF, 0x0506_3c01),
            // Input 13 (0x103) with bit 30 SET (0x6000_0103) must stay on SPPLL1 (810 MHz)
            // for GPC2CLK and XBAR2CLK because only SYS2CLK has the bit-30 SYSPLL sub-mux.
            (GPC2CLK.alt_src, 0x6000_0103),
            (GPC2CLK.alt_ldiv, 0x8710_0002),
            (GPC2CLK.ref_src, 0x0000_0003),
            (GPC2CLK.ref_ldiv, 0x8710_0606),
            (GPC2CLK.pll_cfg, 0x0003_0025),
            (GPC2CLK.pll_coeff, 0x0001_2908),
            (0x13_700c, 0x0200_f4f4),
            (0x13_7014, 0xe600_1e00),
            (XBAR2CLK.alt_src, 0x6000_0103),
            (XBAR2CLK.alt_ldiv, 0x8120_0002),
            (XBAR2CLK.ref_src, 0x0000_0003),
            (XBAR2CLK.ref_ldiv, 0x8120_0202),
            (XBAR2CLK.pll_cfg, 0x0003_0005),
            (XBAR2CLK.pll_coeff, 0x0001_4a1d),
            (0x13_704c, 0x0000_0000),
        ];
        let clocks = live_core_clocks_khz(|reg| lookup(&state, reg));
        assert_eq!(clocks.gpc_khz, Some(810_000));
        assert_eq!(clocks.xbar_khz, Some(810_000));
    }
}
