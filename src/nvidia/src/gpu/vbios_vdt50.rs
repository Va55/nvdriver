//! Voltage Descriptor Table 5.0 (BIT `'P'` + 0x0c, version `0x50`) of the Kepler and Maxwell VBIOS:
//! the regulator of the core rail and its levels. Stock 580.178.04 reads the table and builds the
//! levels of modes 0 to 3 in `_nv000251rm` (header `6b5d1b1w`).

use crate::gpu::gv100_pmu_tables::sign_extend_volt_22;
use crate::gpu::vbios_image::{Shape, Table, Token, VbiosError, VbiosImage};
use crate::gpu::vbios_voltage_map_eval::round_up_to_level;
use crate::rmapi::nvml_ctrl::VbiosVoltPwmV50;

const BIT_P_SLOT: u32 = 0x0c;
/// Clock of the PWM unit.
const PWM_CLOCK_HZ: u32 = 108_000_000;
/// The period register of the PWM has 12 bits (`_nv059252rm`).
const PWM_MAX_PERIOD: u32 = 0x0fff;

/// The table. Its rows are the VID entries of mode 0.
pub fn vdt50(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    perf: &Token,
) -> Result<Table, VbiosError> {
    let at = image.pointer(perf, BIT_P_SLOT)?;
    image.header(at, Shape::Plain, |v| (v == 0x50).then_some((26, 0)))
}

/// Byte 4, bits 3:0: the kind of regulator.
pub fn vdt50_mode(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    table: Table,
) -> Result<u8, VbiosError> {
    Ok(image.u8(table.at + 4)? & 0x0f)
}

/// The voltage fields of a PWM regulator (mode 3).
pub fn vdt50_pwm(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    table: Table,
) -> Result<VbiosVoltPwmV50, VbiosError> {
    let min_uv = image.u32(table.at + 10)? & 0x001f_ffff;
    let max_uv = image.u32(table.at + 14)? & 0x001f_ffff;
    let base_uv = sign_extend_volt_22(image.u32(table.at + 18)?);
    let offset_scale_uv = sign_extend_volt_22(image.u32(table.at + 22)?);
    if min_uv < 400_000 || max_uv > 1_600_000 || min_uv > max_uv || offset_scale_uv == 0 {
        return Err(VbiosError::Bounds);
    }
    Ok(VbiosVoltPwmV50 {
        min_uv,
        max_uv,
        base_uv,
        offset_scale_uv,
    })
}

/// Levels `base + vid * step / period` in microvolts, those inside `limits`. The VIDs are
/// `first`, each `stride`th one after it, and `last`.
struct Levels {
    first: u32,
    last: u32,
    stride: u32,
    /// Bits that each VID has set, and bits that none has.
    set: u32,
    clear: u32,
    base: i64,
    step: i64,
    period: i64,
    limits: [i64; 2],
}

impl Levels {
    fn microvolts(&self) -> impl Iterator<Item = u32> + '_ {
        (self.first..=self.last)
            .step_by(self.stride as usize)
            .chain([self.last])
            .filter(|vid| vid & self.set == self.set && vid & self.clear == 0)
            .map(|vid| self.base + i64::from(vid) * self.step / self.period)
            .filter(|level| (self.limits[0]..=self.limits[1]).contains(level))
            .filter_map(|level| u32::try_from(level).ok())
    }
}

/// Mode 2: GPIOs set the VID bits of the mask in byte 6, and byte 7 has the bits that are always
/// set. The VIDs are those of the voltage limits and all between them.
#[inline(never)]
fn gpio_levels(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    table: Table,
) -> Result<Levels, VbiosError> {
    let at = table.at;
    let [mask, set] = image.bytes(at + 6)?;
    let min = i64::from(image.u32(at + 10)? & 0x001f_ffff);
    let max = i64::from(image.u32(at + 14)? & 0x001f_ffff);
    let base = i64::from(sign_extend_volt_22(image.u32(at + 18)?));
    let step = i64::from(sign_extend_volt_22(image.u32(at + 22)?));
    // The mask is one run of bits, and no bit of it is always set.
    let run = u32::from(mask)
        .checked_shr(mask.trailing_zeros())
        .unwrap_or(0);
    if step == 0 || mask == 0 || run & (run + 1) != 0 || mask & set != 0 {
        return Err(VbiosError::Bounds);
    }
    // Stock keeps the low byte of each quotient.
    let [low, high] = [min, max].map(|uv| ((uv - base) / step) as u8);
    let (first, last) = (low.min(high), low.max(high));
    let clear = !(mask | set);
    let possible = |vid: u8| vid & set == set && vid & clear == 0;
    let negative = |vid: u8| base + i64::from(vid) * step < 0;
    if ![first, last].into_iter().all(possible) || negative(first) || negative(last) {
        return Err(VbiosError::Bounds);
    }
    Ok(Levels {
        first: first.into(),
        last: last.into(),
        stride: 1,
        set: set.into(),
        clear: clear.into(),
        base,
        step,
        period: 1,
        limits: [0, i64::MAX],
    })
}

/// Mode 3: a PWM. Byte 21 is the stride of the duties, 0 for 1. The full duty is always a level.
#[inline(never)]
fn pwm_levels(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    table: Table,
) -> Result<Levels, VbiosError> {
    let pwm = vdt50_pwm(image, table)?;
    let hz = image.u32(table.at + 6)? & 0x00ff_ffff;
    let period = PWM_CLOCK_HZ
        .checked_div(hz)
        .filter(|period| (1..=PWM_MAX_PERIOD).contains(period))
        .ok_or(VbiosError::Bounds)?;
    Ok(Levels {
        first: 0,
        last: period,
        stride: u32::from(image.u8(table.at + 21)?).max(1),
        set: 0,
        clear: 0,
        base: i64::from(pwm.base_uv),
        step: i64::from(pwm.offset_scale_uv),
        period: i64::from(period),
        limits: [pwm.min_uv, pwm.max_uv].map(i64::from),
    })
}

/// [`round_up_to_level`], but a regulator without a level is an error.
fn to_level(uv: u32, levels: impl Iterator<Item = u32>) -> Result<u32, VbiosError> {
    let mut any = false;
    let level = round_up_to_level(uv, levels.inspect(|_| any = true), true);
    any.then_some(level).ok_or(VbiosError::Absent)
}

/// `uv` rounded up to a level of the regulator (`_nv060793rm`). [`VbiosError::Version`] for
/// mode 1, whose levels stock takes from the voltage map (stock divergence SD-5199).
#[inline(never)]
pub fn vdt50_round_up(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    table: Table,
    uv: u32,
) -> Result<u32, VbiosError> {
    match vdt50_mode(image, table)? {
        0 => {}
        2 => return to_level(uv, gpio_levels(image, table)?.microvolts()),
        3 => return to_level(uv, pwm_levels(image, table)?.microvolts()),
        _ => return Err(VbiosError::Version),
    }
    // Mode 0: one entry for each VID. Bit 31 marks a used one, bits 20:0 are its voltage.
    if table.entry_size < 4 {
        return Err(VbiosError::Version);
    }
    let table = table.whole()?;
    let mut read = Ok(());
    let used = table.entries().filter_map(|at| match image.u32(at) {
        Ok(word) => Some(word).filter(|word| word >> 31 != 0 && word & 0x001f_ffff != 0),
        Err(error) => {
            read = Err(error);
            None
        }
    });
    let level = to_level(uv, used.map(|word| word & 0x001f_ffff));
    read?;
    level
}
