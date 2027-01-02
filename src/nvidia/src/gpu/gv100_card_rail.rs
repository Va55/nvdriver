//! The LOGIC rail voltage that a GV100's own VBIOS asks for at a GPC clock.
//!
//! Stock gets a clock's voltage from the VBIOS V/F curve: a chain of VFE equations (PERF table `0x20`) that
//! the GPC program of the Clock Programming table names. The curve depends on the voltage, the temperature
//! and a speed fuse of the die. The PMU evaluates it in stock; here the CPU does, with the same rules
//! (`vfe_eval`). For a clock above 1290 MHz the result is the lowest rail ([`CardRail::floor_uv`], stock divergence
//! SD-5031).
//!
//! [O] The rules reproduce 14 curve points that stock reported on two Tesla V100 PCIe (#534), with one fitted fuse
//! value for each card. Anything that the evaluator refuses gives `None`.

use super::{parse_clk_prog_master_ratio, vfe, Vbios, Vfe};
use crate::gpu::gv100_p0_boost::{AUTO_OPEN_LOOP_MAX_GPC_NDIV, TEMP_HOT_ENTER_C};
use crate::gpu::pmu_clk_groups::ClkTables;
use crate::gpu::pmu_volt::{MAX_SAFE_VOLT_UV, MIN_SAFE_VOLT_UV, VOLT_STEP_UV};
use crate::gpu::vfe_eval::{self, Point, Refusal, Rows};
use crate::gpu::vfe_table::{Equation, Variable};
use crate::le::idx::u32 as word;

/// Added to the curve: stock lowers the clock in hardware when the rail droops, and a fixed clock can't.
pub const MARGIN_UV: u32 = 43_750;

const POINTS: usize = ((MAX_SAFE_VOLT_UV - MIN_SAFE_VOLT_UV) / VOLT_STEP_UV) as usize + 1;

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
    pub fn read(
        &mut self,
        vb: &Vbios<'_>,
        mut fuse: impl FnMut(usize) -> Option<u32>,
    ) -> Option<bool> {
        let (bit, base, expansion) = (vb.directory.offset as u32, vb.base, vb.expansion);
        let program = ClkTables::parse(vb.rom, bit, base, expansion)?.gpc_program();
        let program = parse_clk_prog_master_ratio(vb.rom, bit, base, expansion, program)?;
        let root = program.vf_equation?;
        let rows = CardRows { vb, vfe: vfe(vb)? };
        // The one fuse variable that the curve uses: its index, its value, and whether the PMU gave it. The CPU
        // can't read the fuse (`0x214a8` answers with a bus error). Without the PMU's value it is the VBIOS default,
        // which is the slow end of the range.
        let mut speed = None;
        let mut point = Point {
            uv: 0,
            temp_c: 0,
            fuse: |index, row: &Variable| {
                let (known, value, _) = match speed {
                    Some(seen) => seen,
                    // Signed or inverted fields and an offset are not used by any known GV100 image.
                    None if row[12] != 0 || word(row, 21) != 0 => {
                        return Err(Refusal::VariableType(row[0]))
                    }
                    None => {
                        let pmu = fuse(usize::from(index)).filter(|&value| value != 0);
                        let default = || vfe_eval::fuse_value(row, vfe_eval::default_raw(row));
                        let value = pmu.map_or_else(default, i64::from);
                        *speed.insert((index, value, pmu.is_some()))
                    }
                };
                if known == index {
                    Ok(value)
                } else {
                    Err(Refusal::MissingFuse(index))
                }
            },
        };
        for (step, ndiv) in self.reach.iter_mut().enumerate() {
            point.uv = MIN_SAFE_VOLT_UV + step as u32 * VOLT_STEP_UV;
            let mut mhz = i32::MAX;
            // Above this the thermal guard allows 1200 MHz at most, where the cold end needs the higher voltage.
            for temp_c in 0..=TEMP_HOT_ENTER_C {
                point.temp_c = temp_c as i32;
                mhz = mhz.min(vfe_eval::evaluate(&rows, root, &mut point).ok()?);
            }
            // The highest NDIV whose clock (7.5 MHz each, in whole MHz) the curve reaches.
            *ndiv = ((2 * i64::from(mhz.max(0)) + 1) / 15).min(255) as u8;
        }
        let (index, value, from_pmu) = speed?;
        let (unchanged, used) = vfe_eval::fuse_in_range(rows.variable(index)?, value).ok()?;
        self.speed = used as u16;
        Some(from_pmu && unchanged)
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

/// The VFE rows of one VBIOS.
struct CardRows<'v, 'a> {
    vb: &'v Vbios<'a>,
    vfe: Vfe,
}

impl Rows for CardRows<'_, '_> {
    fn variable(&self, index: u8) -> Option<&Variable> {
        let index = usize::from(index);
        let whole = index < self.vfe.var_n && self.vfe.var_sz >= core::mem::size_of::<Variable>();
        whole.then(|| self.vb.rom.get(self.vfe.var(index)..)?.first_chunk())?
    }
    fn equation(&self, index: u8) -> Option<&Equation> {
        let index = usize::from(index);
        (index < self.vfe.ne).then(|| self.vb.rom.get(self.vfe.equ(index)..)?.first_chunk())?
    }
}

#[cfg(test)]
#[path = "gv100_card_rail_tests.rs"]
mod tests;
