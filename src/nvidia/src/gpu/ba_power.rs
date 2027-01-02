//! Board power of a Maxwell card without a sensor chip.
//!
//! The GPU counts the activity of its blocks and turns it into milliwatts (`NV_THERM`, power device
//! type 6 of `0x2080a610`, BA12HW). Software gives it two values, and has to write them again when
//! the core voltage or the temperature changes:
//! - a factor: energy per activity at this voltage (power equation of class 2, "BA fit");
//! - the leakage: power of the chip without activity (class 1). It needs the leakage current of
//!   this one chip, which NVIDIA measured and stored in a fuse.
//!
//! In 580.178.04 the PMU does this. The code addresses below are of its GM107 image.
//! The arithmetic is the PMU's own, in 20.12 fixed point: the results are the same words.

use crate::gpu::gr_golden::is_pri_error;
use crate::gpu::registers::RegisterIo;
use crate::gpu::thermal_power::{NvTemp, NV_THERM_TEMP1_SENSOR_TSENSE_0};
use crate::rmapi::nvml_ctrl::{VbiosPwrDevices, VbiosPwrEquations, VbiosVoltPwmV50};
use crate::rmapi::status;
use nv_rs_abi::NvStatus;

/// Selects the counted blocks and starts the counter (`_nv059271rm`, `0x10013`).
const CONFIG: u32 = 0x02_0154;
/// Bits 7:0 the factor, 12:8 its shift.
const FACTOR: u32 = 0x02_02e8;
const FACTOR_MASK: u32 = 0xff;
const SHIFT_MASK: u32 = 0x1f00;
const LEAKAGE: u32 = 0x02_02f4;
const POWER: u32 = 0x02_0330;
/// Bits 19:0 of [`LEAKAGE`] and [`POWER`], in milliwatts.
const VALUE_MASK: u32 = 0xf_ffff;
const ENABLE: u32 = 0x02_0050;
const ENABLE_BIT: u32 = 1 << 20;
/// Two words that the PMU sets to the same constant (`0x10057`).
const WINDOWS: [u32; 2] = [0x02_0270, 0x02_02b0];
const WINDOW: u32 = 0x0060_0000;
/// Four limits that can slow the clocks down. 0 is off (`0x10079`).
const LIMITS: [u32; 4] = [0x02_0170, 0x02_0190, 0x02_01c0, 0x02_01f0];

const DEVICE_BA12HW: u8 = 0x06;
const EQUATION_LEAKAGE: u8 = 0x01;
const EQUATION_BA_FIT: u8 = 0x02;
/// The PMU picks the shift for this voltage (`_nv015562rm`), in uV.
const SHIFT_AT_UV: u32 = 1_300_000;

const ONE: u32 = 0x1000;

/// `a * b` in 20.12, rounded to nearest (`0x14651`).
fn mul(a: u32, b: u32) -> u32 {
    let product = (u64::from(a) * u64::from(b) + 0x800) >> 12;
    if product > u64::from(u32::MAX) {
        u32::MAX
    } else {
        product as u32
    }
}

/// [`mul`] with the sign apart (`0x14620`), so that it rounds away from 0.
fn mul_signed(a: i32, b: i32) -> i32 {
    let product = mul(a.unsigned_abs(), b.unsigned_abs()) as i32;
    if (a < 0) != (b < 0) {
        product.wrapping_neg()
    } else {
        product
    }
}

/// `a / b`, rounded to nearest, a half down.
fn div_round(a: u32, b: u32) -> u32 {
    a / b + u32::from(a % b > b / 2)
}

fn milli(value: u32) -> u32 {
    value.saturating_add(500) / 1000
}

/// Natural logarithm of a value that is not 0 (`0x14776`).
fn ln(mut x: u32) -> i32 {
    let mut octave = 0i32;
    while x < ONE {
        x *= 2;
        octave -= 1;
    }
    while x > 2 * ONE {
        x /= 2;
        octave += 1;
    }
    let base = if x > 0x183f {
        x = mul(x, 0x930);
        0x8de
    } else if x > 0x1260 {
        x = mul(x, 0xc20);
        0x46f
    } else {
        0
    };
    let x = x as i32;
    let t = ((x - ONE as i32) << 12) / (x + ONE as i32);
    let square = mul_signed(t, t);
    let above = mul_signed(2 * t, mul_signed(-0x444, square) + ONE as i32) << 12;
    base + above / (mul_signed(-0x99a, square) + ONE as i32) + octave * 0xb17
}

/// `e` to the power of `x` (`0x146fe`).
fn exp(x: i32) -> u32 {
    const WHOLE: [u32; 14] = [
        0x1000, 0x2b7e, 0x763a, 0x1415e, 0x36992, 0x9469c, 0x1936dc, 0x448a21, 0xba4f54, 0x1fa7158,
        0x560a774, 0xe9e2244, 0x27bc2caa, 0x6c02d646,
    ];
    let size = x.unsigned_abs().min(0xddce);
    let part = size & 0xfff;
    let mut sum = ONE;
    if part != 0 {
        for n in (1..=8).rev() {
            sum = mul(sum, part / n) + ONE;
        }
    }
    let value = mul(
        WHOLE
            .get((size >> 12) as usize)
            .copied()
            .unwrap_or(u32::MAX),
        sum,
    );
    if x < 0 {
        reciprocal(value)
    } else {
        value
    }
}

fn reciprocal(x: u32) -> u32 {
    if x == 0 {
        u32::MAX
    } else {
        div_round(1 << 24, x)
    }
}

/// `x` to the power of `y` (`0x14838`).
fn pow(x: u32, y: i32) -> u32 {
    if x == 0 || y == ONE as i32 {
        return x;
    }
    if y == 0 {
        return ONE;
    }
    let value = exp(mul_signed(y.saturating_abs(), ln(x)));
    if y < 0 {
        reciprocal(value)
    } else {
        value
    }
}

/// `IDDQ * (V / v0)^a * b^(T + t0) * efficiency`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Leakage {
    iddq_ma: u32,
    v0_mv: u32,
    voltage_exponent: i32,
    temperature_base: u32,
    temperature_offset: i32,
    efficiency: u16,
}

impl Leakage {
    /// In mA (`0x1493f`, `0x14893`).
    fn milliamps(&self, uv: u32, temperature: NvTemp) -> u32 {
        let voltage = pow(
            div_round(milli(uv) << 12, self.v0_mv),
            self.voltage_exponent,
        );
        let kelvin = temperature.0.wrapping_add(self.temperature_offset) << 4;
        let grown = mul(voltage, pow(self.temperature_base, kelvin));
        mul(mul(grown, self.iddq_ma), u32::from(self.efficiency))
    }
}

/// The two words that follow the voltage and the temperature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Levels {
    factor: u32,
    leakage: u32,
}

/// The power counter of one card, from its VBIOS tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BaPower {
    /// Offset of the registers of this counter.
    at: u32,
    config: u32,
    /// The counter gives mA instead of mW.
    current: bool,
    /// Milliwatts per V^2, 20.12.
    fit: u32,
    shift: u32,
    leakage: Leakage,
}

impl BaPower {
    /// The first power device that is this counter. `None` when the VBIOS has none, or describes it
    /// in a way that stock refuses.
    pub fn new(
        devices: &VbiosPwrDevices,
        equations: &VbiosPwrEquations,
        iddq_ma: u32,
    ) -> Option<Self> {
        use crate::le::idx::{u16, u32};
        let device = devices
            .entries
            .iter()
            .enumerate()
            .find_map(|(slot, entry)| {
                (devices.dev_mask >> slot & 1 != 0 && entry[0] == DEVICE_BA12HW).then_some(entry)
            })?;
        let equation = |slot: u8, class| {
            let entry = equations.entries.get(usize::from(slot))?;
            (equations.eq_mask >> slot & 1 != 0 && entry[0] == class).then_some(entry)
        };
        let fit = equation(device[8], EQUATION_BA_FIT)?;
        let leak = equation(device[9], EQUATION_LEAKAGE)?;

        // `_nv059271rm`: two counters, and window codes 6 to 27.
        let (instance, window) = (device[10], device[12].checked_sub(6)?);
        if instance > 1 || window > 0x15 {
            return None;
        }
        let config = 1 << 31
            | u32::from(device[6] != 0) << 29
            | u32::from(device[7] != 0) << 28
            | u32::from(window);

        let leakage = Leakage {
            iddq_ma,
            v0_mv: u32(leak, 0x0c),
            voltage_exponent: u32(leak, 0x10) as i32,
            temperature_base: u32(leak, 0x14),
            temperature_offset: u32(leak, 0x18) as i32,
            efficiency: u16(leak, 0x06),
        };
        // Stock goes on when the version of the fuse is not the one of the table, but not without a
        // value (`_nv051669rm`).
        if leakage.v0_mv == 0 || iddq_ma == 0 {
            return None;
        }
        let mut counter = Self {
            at: u32::from(instance) * 4,
            config,
            current: device[5] != 0,
            fit: per_square_volt(u32(fit, 8), u32(fit, 0xc), u32(fit, 0x10), u32(fit, 0x14))?,
            shift: 0,
            leakage,
        };
        // `0x12185`: more than 19 bits stop the PMU.
        let bits = counter.scale(SHIFT_AT_UV).checked_ilog2().unwrap_or(0);
        counter.shift = 19u32.checked_sub(bits.max(11))?;
        Some(counter)
    }

    const fn register(&self, first: u32) -> u32 {
        if first == ENABLE {
            first
        } else {
            first + self.at
        }
    }

    /// Energy per activity at this voltage, 20.12 (`0x12138`).
    fn scale(&self, uv: u32) -> u32 {
        let volts = div_round(milli(uv) << 12, 1000);
        let scale = mul(self.fit, volts);
        if self.current {
            scale
        } else {
            mul(scale, volts)
        }
    }

    /// The words for this voltage and temperature (`0x1457f`).
    pub fn levels(&self, uv: u32, temperature: NvTemp) -> Levels {
        let ma = self.leakage.milliamps(uv, temperature);
        let leakage = if self.current {
            ma
        } else {
            milli(ma.saturating_mul(milli(uv)))
        };
        Levels {
            factor: self.scale(uv) << self.shift >> 12 & FACTOR_MASK,
            leakage: leakage & VALUE_MASK,
        }
    }

    /// Starts the counter, with its limits off, in the order of the PMU (`0x10013`, `0x10079`).
    /// `change` gets a register, the bits to change and their value. Write [`Self::levels`] next.
    pub fn start<E>(
        &self,
        mut change: impl FnMut(u32, u32, u32) -> Result<(), E>,
    ) -> Result<(), E> {
        change(self.register(CONFIG), u32::MAX, self.config)?;
        change(self.register(FACTOR), SHIFT_MASK, self.shift << 8)?;
        change(ENABLE, ENABLE_BIT, ENABLE_BIT)?;
        for register in WINDOWS {
            change(self.register(register), u32::MAX, WINDOW)?;
        }
        for register in LIMITS {
            change(self.register(register), u32::MAX, 0)?;
        }
        Ok(())
    }

    /// Gives the counter the words for a new voltage or temperature.
    pub fn set_levels<E>(
        &self,
        levels: Levels,
        mut change: impl FnMut(u32, u32, u32) -> Result<(), E>,
    ) -> Result<(), E> {
        change(self.register(FACTOR), FACTOR_MASK, levels.factor)?;
        change(self.register(LEAKAGE), u32::MAX, levels.leakage)
    }

    /// The register of the board power, and its value in mW at this voltage (`0x1441a`, `0x13ace`).
    pub const fn power_register(&self) -> u32 {
        self.register(POWER)
    }

    pub fn milliwatts(&self, raw: u32, uv: u32) -> u32 {
        let value = raw & VALUE_MASK;
        if self.current {
            value.saturating_mul(milli(uv)) / 1000
        } else {
            value
        }
    }
}

/// The registers that [`BaPower::start`] and [`BaPower::set_levels`] change, each with its counter's
/// offset. `ENABLE` is the one that both counters share.
const CHANGED: [u32; 10] = [
    CONFIG, FACTOR, ENABLE, WINDOWS[0], WINDOWS[1], LIMITS[0], LIMITS[1], LIMITS[2], LIMITS[3],
    LEAKAGE,
];

fn read(io: &mut impl RegisterIo, register: u32) -> Result<u32, NvStatus> {
    match io.read32(register)? {
        raw if is_pri_error(raw) || raw == u32::MAX => Err(status::INVALID_STATE),
        raw => Ok(raw),
    }
}

fn change(io: &mut impl RegisterIo, register: u32, mask: u32, value: u32) -> Result<(), NvStatus> {
    let keep = if mask == u32::MAX {
        0
    } else {
        read(io, register)? & !mask
    };
    io.write32(register, keep | value)
}

/// A power counter that runs. The CPU does what the PMU does in stock (stock divergence SD-5352).
#[derive(Clone, Copy, Debug)]
pub struct Meter {
    counter: BaPower,
    rail: VbiosVoltPwmV50,
    /// What the registers of [`CHANGED`] held before the start.
    before: [u32; CHANGED.len()],
    /// The voltage in uV and the words that the counter has.
    now: Option<(u32, Levels)>,
}

impl Meter {
    /// Starts the counter. After an error the registers are as before, if the GPU still answers.
    pub fn start(
        io: &mut impl RegisterIo,
        counter: BaPower,
        rail: VbiosVoltPwmV50,
    ) -> Result<Self, NvStatus> {
        let mut before = [0; CHANGED.len()];
        for (register, value) in CHANGED.into_iter().zip(&mut before) {
            *value = read(io, counter.register(register))?;
        }
        let meter = Self {
            counter,
            rail,
            before,
            now: None,
        };
        let started = counter
            .start(|register, mask, value| change(io, register, mask, value))
            .and_then(|()| read(io, counter.register(CONFIG)));
        match started {
            Ok(config) if config == counter.config => Ok(meter),
            // The GPU takes no writes from the CPU here.
            Ok(_) => {
                let _ = meter.stop(io);
                Err(status::NOT_SUPPORTED)
            }
            Err(error) => {
                let _ = meter.stop(io);
                Err(error)
            }
        }
    }

    /// The board power in mW. First gives the counter the words for the present voltage and
    /// temperature, if they changed. `None` when the GPU does not answer, or before the first time
    /// that both are known.
    pub fn poll(&mut self, io: &mut impl RegisterIo) -> Option<u32> {
        let temperature = read(io, NV_THERM_TEMP1_SENSOR_TSENSE_0)
            .ok()
            .and_then(|raw| NvTemp::decode_tsense_0x200f8(0, raw).ok());
        // 0 while the voltage changes: the counter keeps its words until the next poll.
        let uv = self
            .rail
            .live_volt_uv(|register| io.read32(register as u32).unwrap_or(u32::MAX))
            .filter(|&uv| uv != 0);
        if let (Some(uv), Some(temperature)) = (uv, temperature) {
            let levels = self.counter.levels(uv, temperature);
            if self.now.is_none_or(|(_, now)| now != levels) {
                self.now = None;
                self.counter
                    .set_levels(levels, |register, mask, value| {
                        change(io, register, mask, value)
                    })
                    .ok()?;
            }
            self.now = Some((uv, levels));
        }
        let (uv, _) = self.now?;
        let raw = read(io, self.counter.power_register()).ok()?;
        Some(self.counter.milliwatts(raw, uv))
    }

    /// Puts back what the registers held before the start, the last one first.
    pub fn stop(&self, io: &mut impl RegisterIo) -> Result<(), NvStatus> {
        let mut result = Ok(());
        for (register, &value) in CHANGED.iter().zip(&self.before).rev() {
            result = result.and(io.write32(self.counter.register(*register), value));
        }
        result
    }
}

/// `_nv015562rm`: mW per V^2 in 20.12, from the reference voltage in uV, the milliwatts per activity
/// (20.12) and the two clocks in MHz at which they were measured. `None` for a table whose result
/// does not fit.
fn per_square_volt(v0_uv: u32, ba_to_mw: u32, gpc_mhz: u32, counter_mhz: u32) -> Option<u32> {
    if v0_uv == 0 || gpc_mhz == 0 {
        return None;
    }
    let nearest = |a: u64, b: u32| Some(a.checked_add(u64::from(b / 2))? / u64::from(b));
    let activity = u64::from(ba_to_mw) * u64::from(counter_mhz);
    let power = nearest(activity.checked_mul(1_000_000)?, gpc_mhz)?;
    let per_volt = nearest(power, v0_uv)?.checked_mul(1_000_000)?;
    u32::try_from(nearest(per_volt, v0_uv)?).ok()
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use crate::gpu::stage::GPU_IS_LOST;
    use crate::le::idx::{put_u16, put_u32};

    /// Reference voltage in uV, milliwatts per activity, and the two clocks in MHz.
    type Fit = (u32, u32, u32, u32);
    /// Reference voltage in mV, voltage exponent, temperature base and offset, efficiency.
    type Leak = (u32, i32, u32, i32, u16);

    /// The entries of the GTX 750 Ti, as stock 580.178.04 gives them (`0x2080a610`, `0x2080a616`).
    const FIT: Fit = (980_000, 0x409f, 833, 108);
    const LEAK: Leak = (913, 0x3e58, 0x1068, -0x59ca, 0x1000);

    fn tables(fit: Fit, leak: Leak, current: bool) -> (VbiosPwrDevices, VbiosPwrEquations) {
        let mut devices = VbiosPwrDevices::EMPTY;
        (devices.read, devices.dev_mask) = (true, 1);
        devices.entries[0][..13].copy_from_slice(&[6, 0, 0, 0, 0, 0, 1, 1, 1, 0, 0, 0, 20]);
        devices.entries[0][5] = u8::from(current);
        let mut equations = VbiosPwrEquations::EMPTY;
        (equations.read, equations.eq_mask) = (true, 3);
        let [leakage, energy, ..] = &mut equations.entries;
        leakage[0] = EQUATION_LEAKAGE;
        put_u16(leakage, 0x06, leak.4);
        put_u32(leakage, 0x0c, leak.0);
        put_u32(leakage, 0x10, leak.1 as u32);
        put_u32(leakage, 0x14, leak.2);
        put_u32(leakage, 0x18, leak.3 as u32);
        energy[0] = EQUATION_BA_FIT;
        put_u32(energy, 0x08, fit.0);
        put_u32(energy, 0x0c, fit.1);
        put_u32(energy, 0x10, fit.2);
        put_u32(energy, 0x14, fit.3);
        (devices, equations)
    }

    fn counter(fit: Fit, leak: Leak, current: bool, iddq_ma: u32) -> BaPower {
        let (devices, equations) = tables(fit, leak, current);
        BaPower::new(&devices, &equations, iddq_ma).unwrap()
    }

    /// The PMU's own functions `0x12185` and `0x12138`, run offline [E]. The first row is the
    /// GTX 750 Ti: under stock its registers held shift 8, and 127, 153 and 201 [O].
    #[test]
    fn the_factor_is_the_word_of_the_pmu() {
        for (fit, current, shift, factors) in [
            ((980000, 16543, 833, 108), false, 8, [100, 127, 153, 201]),
            ((980000, 16543, 833, 108), true, 8, [118, 133, 146, 167]),
            ((900000, 8448, 1000, 108), false, 8, [50, 64, 77, 101]),
            ((1050000, 73728, 1100, 108), false, 6, [74, 93, 113, 147]),
            ((1000000, 1024, 900, 108), false, 8, [5, 7, 8, 11]),
        ] {
            let counter = counter(fit, LEAK, current, 1500);
            assert_eq!(counter.shift, shift, "{fit:?}");
            for (uv, factor) in [850_000, 956_250, 1_050_000, 1_200_000]
                .into_iter()
                .zip(factors)
            {
                let levels = counter.levels(uv, NvTemp::from_celsius(40));
                assert_eq!(levels.factor, factor, "{fit:?} {uv}");
            }
        }
    }

    /// The PMU's own leakage functions `0x1490b` and `0x148eb`, run offline [E] with leakage currents
    /// that are made up. Rows 4 and 5 give an efficiency below 1, and exponents below 0.
    #[test]
    fn the_leakage_is_the_word_of_the_pmu() {
        for (leak, iddq_ma, values) in [
            (
                (913, 15960, 4200, -22986, 4096),
                1500,
                [359, 903, 4090, 3408, 80],
            ),
            (
                (913, 15960, 4200, -22986, 4096),
                4000,
                [958, 2409, 10907, 9089, 213],
            ),
            (
                (1000, 10240, 4160, -20480, 4608),
                2750,
                [1184, 2176, 5857, 4881, 449],
            ),
            (
                (1000, 4096, 4096, 0, 3686),
                2000,
                [1645, 1985, 2592, 2160, 1301],
            ),
            (
                (1000, -8192, 4032, -20480, 4096),
                1234,
                [3036, 2049, 1028, 857, 6193],
            ),
        ] {
            let at = [
                (956_250, 27 << 8, false),
                (1_050_000, 0x2d90, false),
                (1_200_000, 80 << 8, false),
                (1_200_000, 80 << 8, true),
                (850_000, -10 * 256, false),
            ];
            for ((uv, temperature, current), leakage) in at.into_iter().zip(values) {
                let levels = counter(FIT, leak, current, iddq_ma).levels(uv, NvTemp(temperature));
                assert_eq!(levels.leakage, leakage, "{leak:?} {uv} {temperature}");
            }
        }
    }

    /// The setup writes of the PMU code [D]. `_nv059271rm` run offline gives the first word [E].
    #[test]
    fn the_counter_starts_with_its_limits_off() {
        let counter = counter(FIT, LEAK, false, 1500);
        let mut writes = std::vec::Vec::new();
        let mut change = |register, mask, value| {
            writes.push((register, mask, value));
            Ok::<_, ()>(())
        };
        counter.start(&mut change).unwrap();
        counter
            .set_levels(counter.levels(1_050_000, NvTemp(0x2d90)), &mut change)
            .unwrap();
        let all = u32::MAX;
        assert_eq!(
            writes,
            [
                (0x2_0154, all, 0xb000_000e),
                (0x2_02e8, 0x1f00, 0x800),
                (0x2_0050, 0x10_0000, 0x10_0000),
                (0x2_0270, all, 0x60_0000),
                (0x2_02b0, all, 0x60_0000),
                (0x2_0170, all, 0),
                (0x2_0190, all, 0),
                (0x2_01c0, all, 0),
                (0x2_01f0, all, 0),
                (0x2_02e8, 0xff, 153),
                (0x2_02f4, all, 903),
            ]
        );
    }

    /// Stock read 33.33 W on the counter when nvidia-smi said 33.34 W [O].
    #[test]
    fn the_reading_is_in_milliwatts_or_milliamps() {
        let power = counter(FIT, LEAK, false, 1500);
        assert_eq!(power.power_register(), 0x2_0330);
        assert_eq!(power.milliwatts(0xfff0_0000 | 33_330, 1_150_000), 33_330);
        let current = counter(FIT, LEAK, true, 1500);
        assert_eq!(current.milliwatts(20_000, 1_150_000), 23_000);
    }

    #[test]
    fn a_table_that_stock_refuses_gives_no_counter() {
        let (devices, equations) = tables(FIT, LEAK, false);
        let new = |devices: &_, equations: &_| BaPower::new(devices, equations, 1500);
        assert!(new(&devices, &equations).is_some());
        assert_eq!(BaPower::new(&devices, &equations, 0), None);
        // Another device type, a third counter, window codes outside 6 to 27, a missing equation
        // and an equation of another class.
        for (byte, value) in [
            (0, 7),
            (10, 2),
            (12, 5),
            (12, 28),
            (8, 2),
            (8, 0xff),
            (9, 1),
        ] {
            let mut devices = devices;
            devices.entries[0][byte] = value;
            assert_eq!(new(&devices, &equations), None, "{byte} {value}");
        }
        let mut second = devices;
        second.entries[0][10] = 1;
        assert_eq!(new(&second, &equations).unwrap().power_register(), 0x2_0334);
    }

    /// A VBIOS can hold any words: they give no counter or some value, never an overflow.
    #[test]
    fn no_table_overflows_the_arithmetic() {
        const WORDS: [u32; 7] = [0, 1, 0xfff, 0x1001, 0x7fff_ffff, 0x8000_0000, u32::MAX];
        let mut counters = 0;
        for class in [0usize, 1] {
            for case in 0..WORDS.len().pow(4) {
                let word = |at: u32| WORDS[case / WORDS.len().pow(at) % WORDS.len()];
                let (devices, mut equations) = tables(FIT, LEAK, case % 2 == 0);
                let entry = usize::from(devices.entries[0][8 + class]);
                for at in 0..4 {
                    let offset = 8 + 4 * class + 4 * at;
                    put_u32(&mut equations.entries[entry], offset, word(at as u32));
                }
                let Some(counter) = BaPower::new(&devices, &equations, u32::MAX) else {
                    continue;
                };
                counters += 1;
                for uv in [0, 600_000, 1_500_000, u32::MAX] {
                    for temperature in [i32::MIN, -1, 0, 100 << 8, i32::MAX] {
                        counter.levels(uv, NvTemp(temperature));
                    }
                    counter.milliwatts(u32::MAX, uv);
                }
            }
        }
        assert!(counters > 1000, "{counters}");
    }

    /// The registers of the GTX 750 Ti in P0, and all writes. `fixed` takes no write.
    struct Card {
        registers: std::collections::BTreeMap<u32, u32>,
        writes: std::vec::Vec<(u32, u32)>,
        fixed: Option<u32>,
        silent: bool,
    }

    impl RegisterIo for Card {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if self.silent {
                return Err(GPU_IS_LOST);
            }
            Ok(self.registers.get(&offset).copied().unwrap_or(0xbadf_5040))
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            assert!(self.registers.contains_key(&offset), "{offset:#x}");
            self.writes.push((offset, value));
            if self.fixed != Some(offset) {
                self.registers.insert(offset, value);
            }
            Ok(())
        }
    }

    const RAIL: VbiosVoltPwmV50 = VbiosVoltPwmV50 {
        min_uv: 600_000,
        max_uv: 1_200_000,
        base_uv: 600_000,
        offset_scale_uv: 600_000,
    };

    fn card() -> Card {
        let registers = [
            (0x2_0050, 0x1),
            (0x2_00f8, 0x2000_2d90),
            (0x2_0154, 0),
            (0x2_0170, 0x8000_1234),
            (0x2_0190, 0),
            (0x2_01c0, 0),
            (0x2_01f0, 0),
            (0x2_0270, 0x10),
            (0x2_02b0, 0),
            (0x2_02e8, 0x4000_0000),
            (0x2_02f4, 0),
            (0x2_0330, 0),
            (0x2_0340, 0x60),
            (0x2_0344, 0x48),
        ];
        Card {
            registers: registers.into(),
            writes: std::vec::Vec::new(),
            fixed: None,
            silent: false,
        }
    }

    #[test]
    fn a_poll_follows_the_voltage_and_the_temperature() {
        let mut card = card();
        let before = card.registers.clone();
        let mut meter = Meter::start(&mut card, counter(FIT, LEAK, false, 1500), RAIL).unwrap();
        assert_eq!(card.registers[&0x2_0154], 0xb000_000e);
        assert_eq!(card.registers[&0x2_0050], 0x10_0001);

        // 1.05 V and 45.56 C.
        card.registers.insert(0x2_0330, 33_330);
        assert_eq!(meter.poll(&mut card), Some(33_330));
        assert_eq!(card.registers[&0x2_02e8], 0x4000_0800 | 153);
        assert_eq!(card.registers[&0x2_02f4], 903);
        // Nothing changed: no write.
        card.writes.clear();
        assert_eq!(meter.poll(&mut card), Some(33_330));
        // The rail goes to 1.2 V: the words wait until it is there.
        card.registers.insert(0x2_0344, 0x8000_0060);
        card.registers.insert(0x2_00f8, 0x2000_5000);
        assert_eq!(meter.poll(&mut card), Some(33_330));
        assert_eq!(card.writes, []);
        card.registers.insert(0x2_0344, 0x60);
        assert_eq!(meter.poll(&mut card), Some(33_330));
        assert_eq!(
            card.writes,
            [(0x2_02e8, 0x4000_0800 | 201), (0x2_02f4, 4090)]
        );

        meter.stop(&mut card).unwrap();
        for (register, value) in before {
            if ![0x2_00f8, 0x2_0330, 0x2_0344].contains(&register) {
                assert_eq!(card.registers[&register], value, "{register:#x}");
            }
        }
    }

    #[test]
    fn no_power_is_given_without_an_answer_or_a_known_state() {
        let counter = counter(FIT, LEAK, false, 1500);
        // A temperature that is not valid, as at the start: no value yet.
        let mut card = card();
        card.registers.insert(0x2_0330, 500);
        card.registers.insert(0x2_00f8, 0x2d90);
        let mut meter = Meter::start(&mut card, counter, RAIL).unwrap();
        assert_eq!(meter.poll(&mut card), None);
        card.registers.insert(0x2_00f8, 0x2000_2d90);
        assert_eq!(meter.poll(&mut card), Some(500));
        card.registers.insert(0x2_0330, 0xbadf_5040);
        assert_eq!(meter.poll(&mut card), None);
        card.silent = true;
        assert_eq!(meter.poll(&mut card), None);
        assert_eq!(
            Meter::start(&mut card, counter, RAIL).unwrap_err(),
            GPU_IS_LOST
        );
    }

    #[test]
    fn a_counter_that_takes_no_write_is_left_as_it_was() {
        let mut card = card();
        card.fixed = Some(0x2_0154);
        let before = card.registers.clone();
        let started = Meter::start(&mut card, counter(FIT, LEAK, false, 1500), RAIL);
        assert_eq!(started.unwrap_err(), status::NOT_SUPPORTED);
        assert_eq!(card.registers, before);
    }
}
