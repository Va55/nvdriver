//! The LOGIC rail voltage that a GV100's own VBIOS asks for at a GPC clock.
//!
//! Stock gets a clock's voltage from the VBIOS V/F curve: a chain of VFE equations (PERF table `0x20`) that
//! the GPC program of the Clock Programming table names. The curve depends on the voltage, the temperature
//! and a speed fuse of the die. The PMU evaluates it in stock; here the CPU does, with integers. For a clock
//! above 1290 MHz the result is the lowest rail ([`CardRail::floor_uv`], stock divergence SD-5031).
//!
//! [O] An equation is clamped to its own range, then its `next` equation is added. These rules
//! reproduce 14 curve points that stock reported on two Tesla V100 PCIe (#534), with one fitted fuse value for each
//! card. Anything else in the tables gives `None`.

use super::{parse_clk_prog_master_ratio, vfe, Vbios, Vfe};
use crate::gpu::gv100_p0_boost::{AUTO_OPEN_LOOP_MAX_GPC_NDIV, TEMP_HOT_ENTER_C};
use crate::gpu::pmu_clk_groups::ClkTables;
use crate::gpu::pmu_volt::{MAX_SAFE_VOLT_UV, MIN_SAFE_VOLT_UV, VOLT_STEP_UV};

/// Added to the curve: stock lowers the clock in hardware when the rail droops, and a fixed clock can't.
pub const MARGIN_UV: u32 = 43_750;

const POINTS: usize = ((MAX_SAFE_VOLT_UV - MIN_SAFE_VOLT_UV) / VOLT_STEP_UV) as usize + 1;
const MAX_DEPTH: u32 = 8;
/// Equations and variables that one point of the curve may use. The images of nine cards need 42.
const MAX_WORK: u32 = 256;

/// Values are signed with 16 fraction bits, limited to this. An unlimited range of the VBIOS is `f32::MAX`.
const ONE: i64 = 1 << 16;
const LIMIT: i64 = 1 << 50;

/// The clock that one card's curve reaches at each voltage step, for its worst temperature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CardRail {
    /// GPC NDIV at `MIN_SAFE_VOLT_UV + index * VOLT_STEP_UV`.
    reach: [u8; POINTS],
    /// The speed fuse as the curve uses it, rounded down.
    pub speed: u16,
}

impl CardRail {
    pub const BLANK: Self = Self {
        reach: [0; POINTS],
        speed: 0,
    };

    /// Reads the curve of one card. `fuse` gives the PMU's value of a fuse variable. `None`: do not use `self`.
    /// `Some(true)`: the curve uses that value as it is, not the VBIOS default or an end of the VBIOS range.
    /// In place, because the kernel object can't copy more than 64 bytes without `memcpy`.
    #[inline(never)]
    pub fn read(&mut self, vb: &Vbios<'_>, fuse: impl FnMut(usize) -> Option<u32>) -> Option<bool> {
        let (bit, base, expansion) = (vb.directory.offset as u32, vb.base, vb.expansion);
        let program = ClkTables::parse(vb.rom, bit, base, expansion)?.gpc_program();
        let program = parse_clk_prog_master_ratio(vb.rom, bit, base, expansion, program)?;
        let root = usize::from(program.vf_equation?);
        let mut curve = Curve {
            vb,
            vfe: vfe(vb)?,
            fuse,
            speed: None,
            real: false,
            temp_c: 0,
            uv: 0,
            work: 0,
        };
        if curve.vfe.var_sz < 25 {
            return None;
        }
        for (step, ndiv) in self.reach.iter_mut().enumerate() {
            curve.uv = i64::from(MIN_SAFE_VOLT_UV) + step as i64 * i64::from(VOLT_STEP_UV);
            let mut mhz = i64::MAX;
            // Above this the thermal guard allows 1200 MHz at most, where the cold end needs the higher voltage.
            for temp_c in 0..=TEMP_HOT_ENTER_C {
                curve.temp_c = i64::from(temp_c);
                curve.work = MAX_WORK;
                mhz = mhz.min(curve.equation(root, 0)? / ONE);
            }
            // The highest NDIV whose clock (7.5 MHz each, in whole MHz) the curve reaches.
            *ndiv = ((2 * mhz.max(0) + 1) / 15).min(255) as u8;
        }
        self.speed = (curve.speed?.1 / ONE) as u16;
        Some(curve.real)
    }

    /// A made-up curve: the NDIV that it reaches at each voltage.
    #[cfg(test)]
    pub(crate) fn set_reach(&mut self, reach: impl Fn(u32) -> u8) {
        for (step, ndiv) in self.reach.iter_mut().enumerate() {
            *ndiv = reach(MIN_SAFE_VOLT_UV + step as u32 * VOLT_STEP_UV);
        }
    }

    /// The curve's voltage for `ndiv`: the first step that reaches it, as stock takes it.
    pub fn curve_uv(&self, ndiv: u16) -> Option<u32> {
        let reached = |&reach: &u8| u16::from(reach) >= ndiv;
        let step = self.reach.iter().position(reached)?;
        Some(MIN_SAFE_VOLT_UV + step as u32 * VOLT_STEP_UV)
    }

    /// The lowest rail in uV that `card` may have at `ndiv`. 0: the curve adds nothing, also for every clock up
    /// to the automatic one. `u32::MAX`: no rail up to 1,050 mV is enough.
    pub fn floor_uv(card: Option<&Self>, ndiv: u16) -> u32 {
        let Some(card) = card.filter(|_| ndiv > AUTO_OPEN_LOOP_MAX_GPC_NDIV) else {
            return 0;
        };
        card.curve_uv(ndiv)
            .map(|uv| uv + MARGIN_UV)
            .filter(|&uv| uv <= MAX_SAFE_VOLT_UV)
            .unwrap_or(u32::MAX)
    }

    /// The highest clock up to `ndiv` that `rail_uv` carries by the curve. It does not go below the automatic one.
    pub fn cap(card: Option<&Self>, mut ndiv: u16, rail_uv: u32) -> u16 {
        while Self::floor_uv(card, ndiv) > rail_uv {
            ndiv -= 1;
        }
        ndiv
    }
}

impl Default for CardRail {
    fn default() -> Self {
        Self::BLANK
    }
}

/// `f32 * value / 2^shift`, rounded down. `value` is below `2^101`, so the product fits.
fn scale(float: u32, value: i128, shift: i32) -> i64 {
    let exponent = ((float >> 23) & 0xff) as i32;
    let mantissa = i128::from(float & 0x7f_ffff) | (i128::from(exponent != 0) << 23);
    let product = if float >> 31 != 0 {
        -mantissa
    } else {
        mantissa
    } * value;
    let left = exponent.max(1) - 150 - shift;
    let result = if left <= 0 {
        product >> (-left).min(127)
    } else if product.unsigned_abs().leading_zeros() as i32 > left + 1 {
        product << left
    } else {
        product.signum() << 100
    };
    result.clamp(-i128::from(LIMIT), i128::from(LIMIT)) as i64
}

/// One evaluation point of the VFE tables.
struct Curve<'v, 'a, F> {
    vb: &'v Vbios<'a>,
    vfe: Vfe,
    fuse: F,
    /// The fuse variable that the curve uses, and its value.
    speed: Option<(usize, i64)>,
    /// `speed` is the PMU's value, unchanged.
    real: bool,
    temp_c: i64,
    uv: i64,
    /// Equations and variables that this point may still use.
    work: u32,
}

impl<F: FnMut(usize) -> Option<u32>> Curve<'_, '_, F> {
    fn float(&self, at: usize) -> Option<i64> {
        Some(scale(self.vb.u32(at)?, i128::from(ONE), 0))
    }

    /// The range that the two `f32` at `at` give. One that is upside down is refused (`clamp` panics on it), by
    /// the size in the bits: two limits above [`LIMIT`] give the same value.
    fn range(&self, at: usize) -> Option<(i64, i64)> {
        let order = |float: u32| {
            let size = (float & 0x7fff_ffff) as i32;
            if float >> 31 != 0 {
                -size
            } else {
                size
            }
        };
        (order(self.vb.u32(at)?) <= order(self.vb.u32(at + 4)?))
            .then_some((self.float(at)?, self.float(at + 4)?))
    }

    /// Limits `value` to the range at `at`.
    fn within(&self, at: usize, value: i64) -> Option<i64> {
        let (low, high) = self.range(at)?;
        Some(value.clamp(low, high))
    }

    /// Counts one equation or variable.
    fn count(&mut self) -> Option<()> {
        self.work = self.work.checked_sub(1)?;
        Some(())
    }

    /// The die's speed fuse, in the PMU's whole numbers. The CPU can't read it (`0x214a8` answers with a bus
    /// error). Without the PMU's value it is the VBIOS default, which is the slow end of the range.
    fn fuse_value(&mut self, index: usize, at: usize) -> Option<i64> {
        if let Some((known, value)) = self.speed {
            return (known == index).then_some(value);
        }
        // Signed or inverted fields and an offset are not used by any known GV100 image.
        if self.vb.b(at + 12)? != 0 || self.vb.u32(at + 21)? != 0 {
            return None;
        }
        let pmu = (self.fuse)(index).filter(|&value| value != 0);
        let value = match pmu {
            Some(value) => i64::from(value),
            // The scale has 12 fraction bits.
            None => {
                let default = i64::from(self.vb.u32(at + 13)? & 0xffff);
                (default * i64::from(self.vb.u32(at + 17)? & 0xff_ffff)) >> 12
            }
        };
        let raw = value * ONE;
        let value = self.within(at + 1, raw)?;
        self.real = pmu.is_some() && value == raw;
        self.speed = Some((index, value));
        Some(value)
    }

    fn variable(&mut self, index: u8, depth: u32) -> Option<i64> {
        self.count()?;
        let index = usize::from(index);
        if index >= self.vfe.var_n || depth > MAX_DEPTH {
            return None;
        }
        let at = self.vfe.var(index);
        let (low, high) = self.range(at + 1)?;
        // Equal limits fix the value.
        if low == high {
            return Some(low);
        }
        let value = match self.vb.b(at)? {
            2 => self.uv * ONE,
            3 => self.temp_c * ONE,
            4 => return self.fuse_value(index, at),
            kind @ (5 | 6) => {
                let a = self.variable(self.vb.b(at + 9)?, depth + 1)?;
                let b = self.variable(self.vb.b(at + 10)?, depth + 1)?;
                if kind == 5 {
                    ((i128::from(a) * i128::from(b)) >> 16)
                        .clamp(-i128::from(LIMIT), i128::from(LIMIT)) as i64
                } else {
                    a + b
                }
            }
            _ => return None,
        };
        Some(value.clamp(low, high))
    }

    /// Equation `index` in whole MHz * [`ONE`], with the equations that its `next` byte adds.
    fn equation(&mut self, index: usize, depth: u32) -> Option<i64> {
        let mut sum = 0i64;
        let mut next = index;
        loop {
            self.count()?;
            if next >= self.vfe.ne || depth > MAX_DEPTH {
                return None;
            }
            let at = self.vfe.equ(next);
            let value = match self.vb.b(at)? {
                1 => {
                    let x = i128::from(self.variable(self.vb.b(at + 1)?, depth + 1)?);
                    self.float(at + 11)?
                        + scale(self.vb.u32(at + 15)?, x, 0)
                        + scale(self.vb.u32(at + 19)?, x * x, 16)
                }
                2 => {
                    let a = self.equation(usize::from(self.vb.b(at + 11)?), depth + 1)?;
                    let b = self.equation(usize::from(self.vb.b(at + 12)?), depth + 1)?;
                    if self.vb.b(at + 13)? & 1 != 0 {
                        a.max(b)
                    } else {
                        a.min(b)
                    }
                }
                3 => {
                    let x = self.variable(self.vb.b(at + 1)?, depth + 1)?;
                    let limit = self.float(at + 11)?;
                    let holds = match self.vb.b(at + 17)? {
                        0 => x == limit,
                        1 => x >= limit,
                        2 => x > limit,
                        _ => return None,
                    };
                    self.equation(
                        usize::from(self.vb.b(at + if holds { 15 } else { 16 })?),
                        depth + 1,
                    )?
                }
                _ => return None,
            };
            sum = (sum + self.within(at + 3, value)?).clamp(-LIMIT, LIMIT);
            match self.vb.b(at + 2)? {
                0xff => return Some(sum),
                chained => next = usize::from(chained),
            }
        }
    }
}

#[cfg(test)]
#[path = "gv100_card_rail_tests.rs"]
mod tests;
